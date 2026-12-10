use std::{
    ffi::{CStr, CString, c_char, c_int, c_uint},
    io::Write,
    iter,
    mem::{self, MaybeUninit},
    ptr, slice,
    sync::atomic::Ordering,
};

#[cfg(not(windows))]
use libc::{ECONNREFUSED, EMSGSIZE, ETIMEDOUT};
#[cfg(windows)]
use windows_sys::Win32::Networking::WinSock::{
    WSAECONNREFUSED as ECONNREFUSED, WSAEMSGSIZE as EMSGSIZE, WSAETIMEDOUT as ETIMEDOUT,
};

use crate::{
    audio_stream::notifyAudioPortNegotiationComplete,
    connection::{
        AddrLen, AppVersionQuad, AudioCallbacks, AudioEncryptionEnabled, AudioPingPayload,
        AudioPortNumber, ConnectionInterrupted, ControlConnectData, ControlPortNumber,
        EncryptionFeaturesEnabled, EncryptionFeaturesRequested, EncryptionFeaturesSupported,
        HighQualityOpusConfig, HighQualitySurroundSupported, NegotiatedVideoFormat,
        NormalQualityOpusConfig, ReferenceFrameInvalidationSupported, RemoteAddr, RtspPortNumber,
        StreamConfig, SunshineFeatureFlags, VideoPingPayload, VideoPortNumber,
    },
    enet::{
        ENET_EVENT_TYPE_CONNECT, ENET_EVENT_TYPE_RECEIVE, ENET_PACKET_FLAG_RELIABLE, ENetAddress,
        ENetEvent, ENetHost, ENetPeer, enet_address_set_address, enet_address_set_port,
        enet_host_connect, enet_host_create, enet_host_destroy, enet_host_flush,
        enet_packet_create, enet_packet_destroy, enet_peer_disconnect_now, enet_peer_reset,
        enet_peer_send,
    },
    limelight::{
        AUDIO_CONFIGURATION_MAX_CHANNEL_COUNT, CAPABILITY_SLOW_OPUS_DECODER,
        OpusMultistreamConfiguration, PYROWAVE_BITSTREAM_ID, SCM_AV1_HIGH8_444, SCM_AV1_HIGH10_444,
        SCM_AV1_MAIN10, SCM_H264_HIGH8_444, SCM_HEVC_MAIN10, SCM_HEVC_REXT8_444,
        SCM_HEVC_REXT10_444, SCM_PYROWAVE, SCM_PYROWAVE_444, SCM_PYROWAVE_HDR10,
        SCM_PYROWAVE_HDR10_444, STREAM_CFG_AUTO, STREAM_CFG_REMOTE, ServerInformation,
        VIDEO_FORMAT_AV1_HIGH8_444, VIDEO_FORMAT_AV1_HIGH10_444, VIDEO_FORMAT_AV1_MAIN8,
        VIDEO_FORMAT_AV1_MAIN10, VIDEO_FORMAT_H264, VIDEO_FORMAT_H264_HIGH8_444, VIDEO_FORMAT_H265,
        VIDEO_FORMAT_H265_MAIN10, VIDEO_FORMAT_H265_REXT8_444, VIDEO_FORMAT_H265_REXT10_444,
        VIDEO_FORMAT_MASK_AV1, VIDEO_FORMAT_MASK_H265, VIDEO_FORMAT_MASK_PYROWAVE,
        VIDEO_FORMAT_PYROWAVE, VIDEO_FORMAT_PYROWAVE_444, VIDEO_FORMAT_PYROWAVE_HDR10,
        VIDEO_FORMAT_PYROWAVE_HDR10_444, get_channel_count_from_audio_configuration,
    },
    limelight_internal::{HIGH_AUDIO_BITRATE_THRESHOLD, is_app_version_at_least},
    misc::serviceEnetHost,
    platform::limelog,
    platform_crypto::{
        ALGORITHM_AES_GCM, CryptoContext, PltCreateCryptoContext, PltDecryptMessage,
    },
    platform_sockets::{
        INVALID_SOCKET, POLLIN, SOCKET_ERROR, Socket, URLSAFESTRING_LEN, addrToUrlSafeString,
        closeSocket, connectTcpSocket, enableNoDelay, get_last_socket_error, get_last_socket_fail,
        pollSockets, pollfd, sendMtuSafe,
    },
    platform_threads::PltSleepMs,
    rtsp::{RTSP_ERROR_SUCCESS, RtspMessage, freeMessage, getOptionContent, parseRtspMessage},
    sdp_generator::getSdpPayloadForStreamConfig,
    video::SsPing,
};

const RTSP_CONNECT_TIMEOUT_SEC: c_int = 10;
const MAX_RTSP_RESPONSE_SIZE: usize = 1024 * 1024;

static mut HOST_PYROWAVE_BITSTREAM_ID: [u8; 32] = [0; 32];

struct RtspResponse(RtspMessage);

impl RtspResponse {
    fn parse(message: &[u8]) -> Option<Self> {
        let mut response = MaybeUninit::uninit();
        let err = unsafe {
            parseRtspMessage(
                response.as_mut_ptr(),
                message.as_ptr().cast_mut().cast(),
                message.len() as c_int,
            )
        };
        if err != RTSP_ERROR_SUCCESS {
            limelog!(c"Failed to parse RTSP response\n");
            return None;
        }
        Some(Self(unsafe { response.assume_init() }))
    }

    fn get_status_code(&self) -> c_int {
        unsafe { self.0.message.response.status_code }
    }

    fn get_option(&self, option: &CStr) -> Option<&CStr> {
        let content = unsafe { getOptionContent(self.0.options, option.as_ptr().cast_mut()) };
        (!content.is_null()).then(|| unsafe { CStr::from_ptr(content) })
    }

    fn get_payload(&self) -> Option<&CStr> {
        (!self.0.payload.is_null()).then(|| unsafe { CStr::from_ptr(self.0.payload) })
    }
}

impl Drop for RtspResponse {
    fn drop(&mut self) {
        unsafe { freeMessage(&mut self.0) };
    }
}

struct RtspClient {
    current_seq_number: c_int,
    target_url: CString,
    session_id: Option<CString>,
    client_version: c_int,
    url_addr: CString,
    use_enet: bool,
    encrypted: bool,
    encryption_ctx: Box<CryptoContext>,
    decryption_ctx: Box<CryptoContext>,
    encryption_sequence_number: u32,
    client: *mut ENetHost,
    peer: *mut ENetPeer,
}

impl Drop for RtspClient {
    fn drop(&mut self) {
        unsafe {
            if !self.peer.is_null() {
                enet_peer_disconnect_now(self.peer, 0);
            }
            if !self.client.is_null() {
                enet_host_destroy(self.client);
            }
        }
    }
}

impl RtspClient {
    fn seal_message(&mut self, message: Vec<u8>) -> Option<Vec<u8>> {
        if !self.encrypted {
            return Some(message);
        }

        self.encryption_sequence_number = self.encryption_sequence_number.wrapping_add(1);
        let mut iv = [0; 12];
        iv[..4].copy_from_slice(&self.encryption_sequence_number.to_le_bytes());
        // Set high bytes to something unique to ensure no IV collisions
        iv[10] = b'C';
        iv[11] = b'R';

        let mut tag = [0; 16];
        let mut encrypted_length = 0;
        if !self.encryption_ctx.encrypt_message(
            ALGORITHM_AES_GCM,
            0,
            unsafe { &*(&raw const StreamConfig.remote_input_aes_key).cast() },
            &iv,
            &mut tag,
            &message,
            &mut encrypted_length,
        ) {
            return None;
        }

        let mut sealed = (0x8000_0000 | message.len() as u32).to_be_bytes().to_vec();
        sealed.extend_from_slice(&self.encryption_sequence_number.to_be_bytes());
        sealed.extend_from_slice(&tag);
        sealed.extend_from_slice(&self.encryption_ctx.output);
        Some(sealed)
    }

    fn unseal_message(&mut self, message: &[u8]) -> Option<RtspResponse> {
        // If the server just closed the connection without responding with anything,
        // there's no point in proceeding any further trying to parse it.
        if message.is_empty() {
            return None;
        }
        if !self.encrypted {
            return RtspResponse::parse(message);
        }

        let Some((header, ciphertext)) =
            message.split_at_checked(24).filter(|(_, c)| !c.is_empty())
        else {
            limelog!(c"RTSP encrypted header too small\n");
            return None;
        };
        let type_and_length = u32::from_be_bytes(header[..4].try_into().unwrap());
        if type_and_length & 0x8000_0000 == 0 {
            limelog!(c"Rejecting unencrypted RTSP message\n");
            return None;
        }
        let length = (type_and_length & 0x7FFF_FFFF) as usize;
        if length > ciphertext.len() {
            limelog!(c"Rejecting partial encrypted RTSP message\n");
            return None;
        }
        if length < ciphertext.len() {
            limelog!(c"Rejecting encrypted RTSP message with excess data\n");
            return None;
        }

        let seq = u32::from_be_bytes(header[4..8].try_into().unwrap());
        let mut iv = [0; 12];
        iv[..4].copy_from_slice(&seq.to_le_bytes());
        // Set high bytes to something unique to ensure no IV collisions
        iv[10] = b'H';
        iv[11] = b'R';

        let mut decrypted = vec![0; length];
        let mut decrypted_length = length as c_int;
        if !unsafe {
            PltDecryptMessage(
                &mut *self.decryption_ctx,
                ALGORITHM_AES_GCM,
                0,
                0,
                seq,
                (&raw const StreamConfig.remote_input_aes_key).cast(),
                16,
                iv.as_ptr(),
                iv.len() as c_int,
                header[8..].as_ptr(),
                16,
                ciphertext.as_ptr(),
                length as c_int,
                decrypted.as_mut_ptr(),
                &mut decrypted_length,
            )
        } {
            limelog!(c"Failed to decrypt RTSP response\n");
            return None;
        }

        RtspResponse::parse(&decrypted[..decrypted_length as usize])
    }

    fn transact_enet(
        &mut self,
        message: &[u8],
        payload: Option<&[u8]>,
        expecting_payload: bool,
    ) -> Option<RtspResponse> {
        // RTSP encryption is not supported using ENet due to our special handling
        // of the payload below. Modern versions of Sunshine use TCP for RTSP.
        debug_assert!(!self.encrypted);

        for data in iter::once(message).chain(payload) {
            unsafe {
                let packet =
                    enet_packet_create(data.as_ptr().cast(), data.len(), ENET_PACKET_FLAG_RELIABLE);
                if packet.is_null() {
                    return None;
                }
                if enet_peer_send(self.peer, 0, packet) < 0 {
                    enet_packet_destroy(packet);
                    return None;
                }
                enet_host_flush(self.client);
            }
        }

        let mut response = Vec::new();
        let parts = [c"reply", c"reply payload"];
        for part in &parts[..1 + expecting_payload as usize] {
            let mut event: ENetEvent = unsafe { mem::zeroed() };
            if unsafe { serviceEnetHost(self.client, &mut event, 15000) } <= 0
                || event.event_type != ENET_EVENT_TYPE_RECEIVE
            {
                limelog!(
                    c"Failed to receive RTSP %s: %d\n",
                    part.as_ptr(),
                    get_last_socket_fail(),
                );
                return None;
            }

            let packet = unsafe { &*event.packet };
            if response.len() + packet.data_length > MAX_RTSP_RESPONSE_SIZE {
                limelog!(c"RTSP response exceeded maximum allowed size\n");
                unsafe { enet_packet_destroy(event.packet) };
                return None;
            }
            if packet.data_length != 0 {
                response.extend_from_slice(unsafe {
                    slice::from_raw_parts(packet.data, packet.data_length)
                });
            }
            unsafe { enet_packet_destroy(event.packet) };
        }

        RtspResponse::parse(&response)
    }

    fn transact_tcp(&mut self, message: Vec<u8>) -> Result<RtspResponse, c_int> {
        let mut error = -1;

        // Retry up to 10 seconds if we receive ECONNREFUSED errors from the host PC.
        // This can happen with GFE 3.22 when initially launching a session because it
        // returns HTTP 200 OK for the /launch request before the RTSP handshake port
        // is listening.
        let mut connect_retries = 0;
        let sock = loop {
            let sock = unsafe {
                connectTcpSocket(
                    &raw mut RemoteAddr,
                    AddrLen,
                    RtspPortNumber,
                    RTSP_CONNECT_TIMEOUT_SEC,
                )
            };
            if sock != INVALID_SOCKET {
                break sock;
            }
            error = get_last_socket_error();
            if error != ECONNREFUSED {
                return Err(error);
            }
            unsafe { PltSleepMs(500) };

            let retry = connect_retries < RTSP_CONNECT_TIMEOUT_SEC * 1000 / 500
                && !ConnectionInterrupted.load(Ordering::SeqCst);
            connect_retries += 1;
            if !retry {
                return Err(error);
            }
        };

        let result = self.exchange_tcp(sock, message, &mut error);
        unsafe { closeSocket(sock) };
        result.ok_or(error)
    }

    fn exchange_tcp(
        &mut self,
        sock: Socket,
        message: Vec<u8>,
        error: &mut c_int,
    ) -> Option<RtspResponse> {
        let mut message = self.seal_message(message)?;

        // Send our message split into smaller chunks to avoid MTU issues.
        // enableNoDelay() must have been called for sendMtuSafe() to work.
        unsafe { enableNoDelay(sock) };
        if unsafe { sendMtuSafe(sock, message.as_mut_ptr().cast(), message.len() as c_int) }
            == SOCKET_ERROR
        {
            *error = get_last_socket_error();
            limelog!(c"Failed to send RTSP message: %d\n", *error);
            return None;
        }

        // Read the response until the server closes the connection
        let mut response = Vec::new();
        let mut offset = 0;
        loop {
            if offset >= response.len() {
                if offset >= MAX_RTSP_RESPONSE_SIZE {
                    *error = EMSGSIZE;
                    limelog!(c"RTSP response exceeded maximum allowed size\n");
                    return None;
                }
                response.resize(offset + 16384, 0);
            }

            let mut pfd = pollfd {
                fd: sock,
                events: POLLIN,
                revents: 0,
            };
            let err = unsafe { pollSockets(&mut pfd, 1, 15000) };
            if err == 0 {
                *error = ETIMEDOUT;
                limelog!(c"RTSP request timed out\n");
                return None;
            }
            if err < 0 {
                *error = get_last_socket_error();
                limelog!(c"Failed to wait for RTSP response: %d\n", *error);
                return None;
            }

            let buffer = &mut response[offset..];
            #[cfg(not(windows))]
            let received = unsafe { libc::recv(sock, buffer.as_mut_ptr().cast(), buffer.len(), 0) };
            #[cfg(windows)]
            let received = unsafe {
                windows_sys::Win32::Networking::WinSock::recv(
                    sock,
                    buffer.as_mut_ptr(),
                    buffer.len() as c_int,
                    0,
                )
            };
            if received < 0 {
                *error = get_last_socket_error();
                limelog!(c"Failed to read RTSP response: %d\n", *error);
                return None;
            }
            if received == 0 {
                break;
            }
            if offset + received as usize > MAX_RTSP_RESPONSE_SIZE {
                *error = EMSGSIZE;
                limelog!(c"RTSP response exceeded maximum allowed size\n");
                return None;
            }
            offset += received as usize;
        }

        // Decrypt (if necessary) and deserialize the RTSP response
        self.unseal_message(&response[..offset])
    }

    fn send_request(
        &mut self,
        command: &str,
        target: &CStr,
        options: &[(&str, &CStr)],
        payload: Option<&[u8]>,
        expecting_payload: bool,
    ) -> Result<RtspResponse, c_int> {
        let mut message = format!("{command} ").into_bytes();
        message.extend_from_slice(target.to_bytes());
        write!(
            message,
            " RTSP/1.0\r\nCSeq: {}\r\nX-GS-ClientVersion: {}\r\n",
            self.current_seq_number, self.client_version
        )
        .unwrap();
        self.current_seq_number += 1;
        let host = (!self.use_enet).then_some(("Host", self.url_addr.as_c_str()));
        for (option, content) in host.iter().chain(options) {
            write!(message, "{option}: ").unwrap();
            message.extend_from_slice(content.to_bytes());
            message.extend_from_slice(b"\r\n");
        }
        message.extend_from_slice(b"\r\n");

        if ConnectionInterrupted.load(Ordering::SeqCst) {
            return Err(-1);
        }

        if self.use_enet {
            self.transact_enet(&message, payload, expecting_payload)
                .ok_or(-1)
        } else {
            message.extend_from_slice(payload.unwrap_or_default());
            self.transact_tcp(message)
        }
    }

    fn setup_stream(&mut self, target: &CStr) -> Result<RtspResponse, c_int> {
        let transport = if unsafe { AppVersionQuad[0] } >= 6 {
            // It looks like GFE doesn't care what we say our port is but
            // we need to give it some port to successfully complete the
            // handshake process.
            c"unicast;X-GS-ClientPort=50000-50001"
        } else {
            c" "
        };
        let session_id = self.session_id.clone();
        let session = session_id.as_deref().map(|id| ("Session", id));
        let options: Vec<_> = session
            .into_iter()
            .chain([
                ("Transport", transport),
                ("If-Modified-Since", c"Thu, 01 Jan 1970 00:00:00 GMT"),
            ])
            .collect();
        self.send_request("SETUP", target, &options, None, false)
    }

    fn play_stream(&mut self, target: &CStr) -> Result<RtspResponse, c_int> {
        let session_id = self.session_id.clone().unwrap_or_default();
        self.send_request("PLAY", target, &[("Session", &session_id)], None, false)
    }

    fn send_video_announce(&mut self, control_stream_id: &CStr) -> Result<RtspResponse, c_int> {
        let target = if is_app_version_at_least(7, 1, 431) {
            control_stream_id
        } else {
            c"streamid=video"
        };

        let mut payload_length = 0;
        let payload_ptr =
            unsafe { getSdpPayloadForStreamConfig(self.client_version, &mut payload_length) };
        if payload_ptr.is_null() {
            self.current_seq_number += 1;
            return Err(-1);
        }
        let payload =
            unsafe { slice::from_raw_parts(payload_ptr.cast::<u8>(), payload_length as usize) }
                .to_vec();
        unsafe { libc::free(payload_ptr.cast()) };

        let session_id = self.session_id.clone().unwrap_or_default();
        let content_length = CString::new(payload_length.to_string()).unwrap();
        self.send_request(
            "ANNOUNCE",
            target,
            &[
                ("Session", &session_id),
                ("Content-type", c"application/sdp"),
                ("Content-length", &content_length),
            ],
            Some(&payload),
            false,
        )
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn check_response(
    result: Result<RtspResponse, c_int>,
    request: &CStr,
    status_failure: &CStr,
) -> Result<RtspResponse, c_int> {
    let response = result.inspect_err(|&error| {
        limelog!(c"RTSP %s request failed: %d\n", request.as_ptr(), error);
    })?;
    match response.get_status_code() {
        200 => Ok(response),
        status_code => {
            limelog!(c"RTSP %s: %d\n", status_failure.as_ptr(), status_code);
            Err(status_code)
        }
    }
}

fn parse_opus_config_from_param_string(
    params: &[u8],
    channel_count: c_int,
    opus_config: &mut OpusMultistreamConfiguration,
) -> c_int {
    if channel_count > AUDIO_CONFIGURATION_MAX_CHANNEL_COUNT as c_int {
        limelog!(c"Invalid channel count: %d\n", channel_count);
        return -1;
    }

    // Set channel count (included in the prefix, so not parsed below)
    opus_config.channel_count = channel_count;

    let get_char = |index: usize| params.get(index).copied().unwrap_or(0);

    let streams = get_char(0);
    if !streams.is_ascii_digit() {
        limelog!(c"Invalid stream count: %c\n", streams as c_int);
        return -1;
    }
    opus_config.streams = (streams - b'0') as c_int;

    let coupled_streams = get_char(1);
    if !coupled_streams.is_ascii_digit() {
        limelog!(
            c"Invalid coupled stream count: %c\n",
            coupled_streams as c_int
        );
        return -2;
    }
    opus_config.coupled_streams = (coupled_streams - b'0') as c_int;

    for (i, mapping) in opus_config.mapping[..channel_count as usize]
        .iter_mut()
        .enumerate()
    {
        let c = get_char(2 + i);
        if !c.is_ascii_digit() {
            limelog!(c"Invalid mapping value at %d: %c\n", i as c_int, c as c_int);
            return -3;
        }
        *mapping = c - b'0';
    }

    0
}

// Example: unicast;server_port=48000-48001;source=192.168.35.177
fn parse_server_port_from_transport(response: &RtspResponse) -> Option<u16> {
    let transport = response.get_option(c"Transport")?;
    let port_start = find_bytes(transport.to_bytes(), b"server_port=")? + b"server_port=".len();
    let port = unsafe { libc::strtol(transport.as_ptr().add(port_start), ptr::null_mut(), 10) };
    (1..=65535).contains(&port).then_some(port as u16)
}

fn parse_opus_configurations(payload: &[u8]) -> c_int {
    let (normal, high) = unsafe {
        HighQualitySurroundSupported = false;
        (
            &mut *(&raw mut NormalQualityOpusConfig),
            &mut *(&raw mut HighQualityOpusConfig),
        )
    };
    *normal = unsafe { mem::zeroed() };
    *high = unsafe { mem::zeroed() };

    // Sample rate is always 48 KHz
    normal.sample_rate = 48000;
    high.sample_rate = 48000;

    let channel_count =
        get_channel_count_from_audio_configuration(unsafe { StreamConfig.audio_configuration });

    // Stereo doesn't have any surround-params elements in the RTSP data
    if channel_count == 2 {
        normal.channel_count = 2;
        normal.streams = 1;
        normal.coupled_streams = 1;
        normal.mapping[0] = 0;
        normal.mapping[1] = 1;
        return 0;
    }

    let params_prefix = format!("a=fmtp:97 surround-params={channel_count}");
    let Some(param_start) = find_bytes(payload, params_prefix.as_bytes()) else {
        limelog!(
            c"No surround parameters found for channel count: %d\n",
            channel_count
        );

        // It's unknown whether all GFE versions that supported surround sound included these
        // surround sound parameters. In case they didn't, we'll specifically handle 5.1 surround
        // sound using a hardcoded configuration like we used to before this parsing code existed.
        //
        // It is not necessary to provide HighQualityOpusConfig here because high quality mode
        // can only be enabled from seeing the required "surround-params=" value, so there's no
        // chance it could regress from implementing this parser.
        if channel_count != 6 {
            // We don't have a hardcoded fallback mapping, so we have no choice but to fail.
            return -4;
        }
        normal.channel_count = 6;
        normal.streams = 4;
        normal.coupled_streams = 2;
        normal.mapping[..6].copy_from_slice(&[0, 4, 1, 5, 2, 3]);
        return 0;
    };
    let params = &payload[param_start + params_prefix.len()..];

    let err = parse_opus_config_from_param_string(params, channel_count, normal);
    if err != 0 {
        debug_assert!(err == 0);
        return err;
    }

    // GFE's normal-quality channel mapping differs from the one our clients use.
    // They use FL FR C RL RR SL SR LFE, but we use FL FR C LFE RL RR SL SR. We'll need
    // to swap the mappings to match the expected values.
    if channel_count == 6 || channel_count == 8 {
        let channel_count = channel_count as usize;
        let original_mapping = normal.mapping;
        normal.mapping[3] = original_mapping[channel_count - 1];
        normal.mapping[4..channel_count].copy_from_slice(&original_mapping[3..channel_count - 1]);
    }

    // If this configuration is compatible with high quality mode, we may have another
    // matching surround-params value for high quality mode.
    if let Some(param_start) = find_bytes(params, params_prefix.as_bytes()) {
        let err = parse_opus_config_from_param_string(
            &params[param_start + params_prefix.len()..],
            channel_count,
            high,
        );
        if err != 0 {
            debug_assert!(err == 0);
            return err;
        }

        // We can request high quality audio
        unsafe { HighQualitySurroundSupported = true };
    }

    0
}

fn parse_url_addr_from_rtsp_url_string(rtsp_url_string: &CStr) -> Option<&[u8]> {
    let url = rtsp_url_string.to_bytes_with_nul();

    // If we have a v6 address, we want to stop one character after the closing ]
    // If we have a v4 address, we want to stop at the port separator
    let port_separator = url.iter().rposition(|&c| c == b':');
    let v6_escape_end_char = url.iter().position(|&c| c == b']');

    // Count the prefix length to skip past the initial rtsp:// or rtspru:// part
    let mut prefix_len = 2;
    while url[prefix_len - 2] != 0 && (url[prefix_len - 2] != b'/' || url[prefix_len - 1] != b'/') {
        prefix_len += 1;
    }
    if url[prefix_len - 2] == 0 {
        return None;
    }

    // Look for a slash at the end of the host portion of the URL (may not be present)
    let url_path_separator = url[prefix_len..]
        .iter()
        .position(|&c| c == b'/')
        .map(|i| prefix_len + i);

    let end = v6_escape_end_char
        .map(|i| i + 1)
        .or(port_separator)
        .or(url_path_separator)
        .unwrap_or(url.len() - 1);

    let rest = &url[prefix_len..];
    let len = if end >= prefix_len {
        end - prefix_len
    } else {
        rest.iter().position(|&c| c == 0).unwrap()
    };
    Some(&rest[..len])
}

fn find_sdp_attribute_value<'a>(payload: &'a CStr, name: &str) -> Option<&'a CStr> {
    let payload = payload.to_bytes_with_nul();
    let attribute = find_bytes(payload, name.as_bytes())?;
    let value_start = attribute + payload[attribute..].iter().position(|&c| c == b':')? + 1;
    CStr::from_bytes_with_nul(&payload[value_start..]).ok()
}

fn parse_sdp_attribute_to_uint(payload: &CStr, name: &str) -> Option<u32> {
    let value = find_sdp_attribute_value(payload, name)?;
    Some(unsafe { libc::strtoul(value.as_ptr(), ptr::null_mut(), 0) } as u32)
}

#[unsafe(no_mangle)]
pub extern "C" fn LiGetHostPyroWaveBitstreamId() -> *const c_char {
    (&raw const HOST_PYROWAVE_BITSTREAM_ID).cast()
}

fn negotiate_video_format(
    server_info: &ServerInformation,
    payload: &CStr,
    host_bitstream_id: &CStr,
) {
    let supported_formats = unsafe { StreamConfig.supported_video_formats };
    let server_support = server_info.server_codec_mode_support;
    let payload_bytes = payload.to_bytes();
    let pick = |candidates: &[(c_int, c_int)], fallback: c_int| {
        candidates
            .iter()
            .find(|&&(scm, format)| server_support & scm != 0 && supported_formats & format != 0)
            .map_or(fallback, |&(_, format)| format)
    };

    // PyroWave is only ever requested explicitly by the client, so it takes
    // precedence whenever the host advertises it. The capability bits alone
    // aren't enough: upstream Sunshine reuses them for MPEG-2/H.263+.
    let format = if supported_formats & VIDEO_FORMAT_MASK_PYROWAVE != 0
        && server_support & SCM_PYROWAVE != 0
        && !host_bitstream_id.is_empty()
    {
        let format = pick(
            &[
                (SCM_PYROWAVE_HDR10_444, VIDEO_FORMAT_PYROWAVE_HDR10_444),
                (SCM_PYROWAVE_HDR10, VIDEO_FORMAT_PYROWAVE_HDR10),
                (SCM_PYROWAVE_444, VIDEO_FORMAT_PYROWAVE_444),
            ],
            VIDEO_FORMAT_PYROWAVE,
        );
        if host_bitstream_id != PYROWAVE_BITSTREAM_ID {
            limelog!(
                c"WARNING: PyroWave bitstream revision mismatch (host %s, client %s)\n",
                host_bitstream_id.as_ptr(),
                PYROWAVE_BITSTREAM_ID.as_ptr(),
            );
        }
        format
    } else if supported_formats & VIDEO_FORMAT_MASK_AV1 != 0
        && find_bytes(payload_bytes, b"AV1/90000").is_some()
    {
        pick(
            &[
                (SCM_AV1_HIGH10_444, VIDEO_FORMAT_AV1_HIGH10_444),
                (SCM_AV1_MAIN10, VIDEO_FORMAT_AV1_MAIN10),
                (SCM_AV1_HIGH8_444, VIDEO_FORMAT_AV1_HIGH8_444),
            ],
            VIDEO_FORMAT_AV1_MAIN8,
        )
    } else if supported_formats & VIDEO_FORMAT_MASK_H265 != 0
        && find_bytes(payload_bytes, b"sprop-parameter-sets=AAAAAU").is_some()
    {
        // The RTSP DESCRIBE reply will contain a collection of SDP media attributes that
        // describe the various supported video stream formats and include the SPS, PPS,
        // and VPS (if applicable). We will use this information to determine whether the
        // server can support HEVC. For some reason, they still set the MIME type of the HEVC
        // format to H264, so we can't just look for the HEVC MIME type. What we'll do instead is
        // look for the base 64 encoded VPS NALU prefix that is unique to the HEVC bitstream.
        pick(
            &[
                (SCM_HEVC_REXT10_444, VIDEO_FORMAT_H265_REXT10_444),
                (SCM_HEVC_MAIN10, VIDEO_FORMAT_H265_MAIN10),
                (SCM_HEVC_REXT8_444, VIDEO_FORMAT_H265_REXT8_444),
            ],
            VIDEO_FORMAT_H265,
        )
    } else {
        let format = pick(
            &[(SCM_H264_HIGH8_444, VIDEO_FORMAT_H264_HIGH8_444)],
            VIDEO_FORMAT_H264,
        );

        // Dimensions over 4096 are only supported with HEVC on NVENC
        if unsafe { StreamConfig.width > 4096 || StreamConfig.height > 4096 } {
            limelog!(
                c"WARNING: Host PC doesn't support HEVC. Streaming at resolutions above 4K using H.264 will likely fail!\n"
            );
        }
        format
    };
    unsafe { NegotiatedVideoFormat = format };
}

fn parse_ping_payload(response: &RtspResponse) -> SsPing {
    let mut ping = SsPing {
        payload: [0; 16],
        sequence_number: 0,
    };
    if let Some(payload) = response.get_option(c"X-SS-Ping-Payload")
        && payload.count_bytes() == ping.payload.len()
    {
        unsafe { ptr::copy_nonoverlapping(payload.as_ptr(), ping.payload.as_mut_ptr(), 16) };
    }
    ping
}

fn log_port(name: &CStr, port: Option<u16>, default_port: u16) -> u16 {
    match port {
        Some(port) => {
            limelog!(c"%s port: %u\n", name.as_ptr(), port as c_uint);
            port
        }
        None => {
            // Use the well known port if parsing fails
            limelog!(
                c"%s port: %u (RTSP parsing failed)\n",
                name.as_ptr(),
                default_port as c_uint,
            );
            default_port
        }
    }
}

fn perform_handshake(
    client: &mut RtspClient,
    server_info: &ServerInformation,
) -> Result<(), c_int> {
    let generation = unsafe { AppVersionQuad[0] };
    let control_stream_id = if is_app_version_at_least(7, 1, 431) {
        c"streamid=control/13/0"
    } else {
        c"streamid=control/1/0"
    };

    let response = check_response(
        client.send_request("OPTIONS", &client.target_url.clone(), &[], None, false),
        c"OPTIONS",
        c"OPTIONS request failed",
    )?;
    drop(response);

    let response = check_response(
        client.send_request(
            "DESCRIBE",
            &client.target_url.clone(),
            &[
                ("Accept", c"application/sdp"),
                ("If-Modified-Since", c"Thu, 01 Jan 1970 00:00:00 GMT"),
            ],
            None,
            true,
        ),
        c"DESCRIBE",
        c"DESCRIBE request failed",
    )?;
    let Some(payload) = response.get_payload() else {
        limelog!(c"RTSP DESCRIBE no content in response\n");
        return Err(-1);
    };

    let mut bitstream_id = [0; 32];
    if let Some(value) = find_sdp_attribute_value(payload, "x-ss-pyrowave.bitstream") {
        for (dest, &c) in bitstream_id[..31].iter_mut().zip(
            value
                .to_bytes()
                .iter()
                .take_while(|&&c| !matches!(c, b'\r' | b'\n' | b' ')),
        ) {
            *dest = c;
        }
    }
    unsafe { HOST_PYROWAVE_BITSTREAM_ID = bitstream_id };

    negotiate_video_format(
        server_info,
        payload,
        CStr::from_bytes_until_nul(&bitstream_id).unwrap(),
    );

    // Look for the SDP attribute that indicates we're dealing with a server that supports RFI
    let rfi_supported =
        find_bytes(payload.to_bytes(), b"x-nv-video[0].refPicInvalidation").is_some();
    unsafe { ReferenceFrameInvalidationSupported = rfi_supported };
    if !rfi_supported {
        limelog!(c"Reference frame invalidation is not supported by this host\n");
    }

    unsafe {
        SunshineFeatureFlags =
            parse_sdp_attribute_to_uint(payload, "x-ss-general.featureFlags").unwrap_or(0);
        EncryptionFeaturesSupported =
            parse_sdp_attribute_to_uint(payload, "x-ss-general.encryptionSupported").unwrap_or(0);
        EncryptionFeaturesRequested =
            parse_sdp_attribute_to_uint(payload, "x-ss-general.encryptionRequested").unwrap_or(0);
        EncryptionFeaturesEnabled = 0;
    }

    // Parse the Opus surround parameters out of the RTSP DESCRIBE response.
    let err = parse_opus_configurations(payload.to_bytes());
    if err != 0 {
        return Err(err);
    }
    drop(response);

    let target = if generation >= 5 {
        c"streamid=audio/0/0"
    } else {
        c"streamid=audio"
    };
    let response = check_response(
        client.setup_stream(target),
        c"SETUP streamid=audio",
        c"SETUP streamid=audio request failed",
    )?;

    // Parse the audio port out of the RTSP SETUP response
    debug_assert!(unsafe { AudioPortNumber } == 0);
    let port = log_port(c"Audio", parse_server_port_from_transport(&response), 48000);
    unsafe {
        AudioPortNumber = port;

        // Parse the Sunshine ping payload protocol extension if present
        AudioPingPayload = parse_ping_payload(&response);

        // Let the audio stream know the port number is now finalized.
        // NB: This is needed because audio stream init happens before RTSP,
        // which is not the case for the video stream.
        notifyAudioPortNegotiationComplete();
    }

    let Some(session_id) = response.get_option(c"Session") else {
        limelog!(c"RTSP SETUP streamid=audio is missing session attribute\n");
        return Err(-1);
    };

    // Given there is a non-null session id, get the
    // first token of the session until ";", which
    // resolves any 454 session not found errors on
    // standard RTSP server implementations.
    // (i.e - sessionId = "DEADBEEFCAFE;timeout = 90")
    let Some(session_token) = session_id
        .to_bytes()
        .split(|&c| c == b';')
        .find(|token| !token.is_empty())
    else {
        limelog!(c"RTSP SETUP streamid=audio has malformed session attribute\n");
        return Err(-1);
    };
    client.session_id = Some(CString::new(session_token).unwrap());
    drop(response);

    let target = if generation >= 5 {
        c"streamid=video/0/0"
    } else {
        c"streamid=video"
    };
    let response = check_response(
        client.setup_stream(target),
        c"SETUP streamid=video",
        c"SETUP streamid=video request failed",
    )?;

    // Parse the Sunshine ping payload protocol extension if present
    unsafe { VideoPingPayload = parse_ping_payload(&response) };

    // Parse the video port out of the RTSP SETUP response
    debug_assert!(unsafe { VideoPortNumber } == 0);
    let port = log_port(c"Video", parse_server_port_from_transport(&response), 47998);
    unsafe { VideoPortNumber = port };
    drop(response);

    if generation >= 5 {
        let response = check_response(
            client.setup_stream(control_stream_id),
            c"SETUP streamid=control",
            c"SETUP streamid=control request failed",
        )?;

        // Parse the Sunshine control connect data extension if present
        let connect_data = response
            .get_option(c"X-SS-Connect-Data")
            .map_or(0, |data| unsafe {
                libc::strtoul(data.as_ptr(), ptr::null_mut(), 0) as u32
            });
        unsafe { ControlConnectData = connect_data };

        // Parse the control port out of the RTSP SETUP response
        debug_assert!(unsafe { ControlPortNumber } == 0);
        let port = log_port(
            c"Control",
            parse_server_port_from_transport(&response),
            47999,
        );
        unsafe { ControlPortNumber = port };
    }

    check_response(
        client.send_video_announce(control_stream_id),
        c"ANNOUNCE",
        c"ANNOUNCE request failed",
    )?;

    // GFE 3.22 uses a single PLAY message
    if is_app_version_at_least(7, 1, 431) {
        check_response(client.play_stream(c"/"), c"PLAY", c"PLAY failed")?;
    } else {
        check_response(
            client.play_stream(c"streamid=video"),
            c"PLAY streamid=video",
            c"PLAY streamid=video failed",
        )?;
        check_response(
            client.play_stream(c"streamid=audio"),
            c"PLAY streamid=audio",
            c"PLAY streamid=audio failed",
        )?;
    }

    Ok(())
}

// Perform RTSP Handshake with the streaming server machine as part of the connection process
#[unsafe(no_mangle)]
pub unsafe extern "C" fn performRtspHandshake(server_info: *mut ServerInformation) -> c_int {
    let server_info = unsafe { &*server_info };
    let quad = unsafe { AppVersionQuad };
    let config = unsafe { StreamConfig };
    debug_assert!(unsafe { RtspPortNumber } != 0);

    let use_enet = (5..=7).contains(&quad[0]) && quad[2] < 404;
    unsafe { AudioEncryptionEnabled = false };
    let session_url = (!server_info.rtsp_session_url.is_null())
        .then(|| unsafe { CStr::from_ptr(server_info.rtsp_session_url) });

    // HACK: In order to get GFE to respect our request for a lower audio bitrate, we must
    // fake our target address so it doesn't match any of the PC's local interfaces. It seems
    // that the only way to get it to give you "low quality" stereo audio nowadays is if it
    // thinks you are remote (target address != any local address).
    //
    // We will enable high quality audio if the following are all true:
    // 1. Video bitrate is higher than 15 Mbps (to ensure most bandwidth is reserved for video)
    // 2. The audio decoder has not declared that it is slow
    // 3. The stream is either local or not surround sound (to prevent MTU issues over the Internet)
    debug_assert!(config.streaming_remotely != STREAM_CFG_AUTO);
    let high_quality_audio = config.bitrate >= HIGH_AUDIO_BITRATE_THRESHOLD
        && unsafe { AudioCallbacks.capabilities } & CAPABILITY_SLOW_OPUS_DECODER == 0
        && (config.streaming_remotely != STREAM_CFG_REMOTE
            || get_channel_count_from_audio_configuration(config.audio_configuration) <= 2);
    // If we have an RTSP URL string and it was successfully parsed and copied, use that string
    let session_url_addr = session_url.filter(|_| high_quality_audio).and_then(|url| {
        let url_addr = parse_url_addr_from_rtsp_url_string(url)?;
        (url_addr.len() < URLSAFESTRING_LEN && url.count_bytes() < 256)
            .then(|| (CString::new(url_addr).unwrap(), url.to_owned()))
    });
    let (url_addr, target_url) = session_url_addr.unwrap_or_else(|| {
        // If an RTSP URL string was not provided or failed to parse, we will construct one now as best we can.
        //
        // NB: If the remote address is not a LAN address, the host will likely not enable high quality
        // audio since it only does that for local streaming normally. We can avoid this limitation,
        // but only if the caller gave us the RTSP session URL that it received from the host during launch.
        let url_addr = if high_quality_audio {
            let mut url_addr = [0 as c_char; URLSAFESTRING_LEN];
            unsafe {
                addrToUrlSafeString(&raw mut RemoteAddr, url_addr.as_mut_ptr(), url_addr.len())
            };
            unsafe { CStr::from_ptr(url_addr.as_ptr()) }.to_owned()
        } else {
            c"0.0.0.0".to_owned()
        };
        let mut target_url = format!("rtsp{}://", if use_enet { "ru" } else { "" }).into_bytes();
        target_url.extend_from_slice(url_addr.to_bytes());
        write!(target_url, ":{}", unsafe { RtspPortNumber }).unwrap();
        (url_addr, CString::new(target_url).unwrap())
    });

    let mut client = RtspClient {
        current_seq_number: 1,
        target_url,
        session_id: None,
        client_version: match quad[0] {
            3 => 10,
            4 => 11,
            5 => 12,
            // Gen 6 has never been seen in the wild
            6 => 13,
            _ => 14,
        },
        url_addr,
        use_enet,
        encrypted: session_url
            .is_some_and(|url| find_bytes(url.to_bytes(), b"rtspenc://").is_some()),
        encryption_ctx: unsafe { Box::from_raw(PltCreateCryptoContext(0)) },
        decryption_ctx: unsafe { Box::from_raw(PltCreateCryptoContext(1)) },
        encryption_sequence_number: 0,
        client: ptr::null_mut(),
        peer: ptr::null_mut(),
    };

    // Setup ENet if required by this GFE version
    if use_enet {
        unsafe {
            let mut address: ENetAddress = mem::zeroed();
            enet_address_set_address(&mut address, &raw mut RemoteAddr, AddrLen);
            enet_address_set_port(&mut address, RtspPortNumber);

            // Create a client that can use 1 outgoing connection and 1 channel
            client.client =
                enet_host_create(RemoteAddr.ss_family as c_int, ptr::null(), 1, 1, 0, 0);
            if client.client.is_null() {
                return -1;
            }

            // Connect to the host
            client.peer = enet_host_connect(client.client, &address, 1, 0);
            if client.peer.is_null() {
                return -1;
            }

            // Wait for the connect to complete
            let mut event: ENetEvent = mem::zeroed();
            if serviceEnetHost(
                client.client,
                &mut event,
                RTSP_CONNECT_TIMEOUT_SEC as u32 * 1000,
            ) <= 0
                || event.event_type != ENET_EVENT_TYPE_CONNECT
            {
                limelog!(
                    c"RTSP: Failed to connect to UDP port %u: error %d\n",
                    RtspPortNumber as c_uint,
                    get_last_socket_fail(),
                );
                enet_peer_reset(client.peer);
                client.peer = ptr::null_mut();
                return -1;
            }

            // Ensure the connect verify ACK is sent immediately
            enet_host_flush(client.client);
        }
    }

    match perform_handshake(&mut client, server_info) {
        Ok(()) => 0,
        Err(err) => err,
    }
}
