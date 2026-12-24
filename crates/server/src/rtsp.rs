use std::collections::HashMap;
use std::ffi::c_int;
use std::fmt::Write;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use log::{debug, error, trace, warn};
use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, Tag, UnboundKey};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;

use crate::http;
use crate::network::{
    AUDIO_PORT, CONTROL_PORT, RTSP_PORT, VIDEO_PORT, get_bind_address, get_encryption_mode, map_port,
};
use crate::{audio, session, video};

pub mod launches;

use launches::Launch;

const MAX_MESSAGE: usize = 2048;
const ENCRYPTED_HEADER: usize = 24;
const ENCRYPTED_MESSAGE: u32 = 0x8000_0000;
const SEQ_INVALID: i32 = -1;

const SS_ENC_CONTROL_V2: u32 = 0x01;
const SS_ENC_VIDEO: u32 = 0x02;
const SS_ENC_AUDIO: u32 = 0x04;
const ENCRYPTION_MODE_NEVER: c_int = 0;
const ENCRYPTION_MODE_MANDATORY: c_int = 2;

/// First eight hex digits of the vendored pyrowave commit (server/third-party/pyrowave/VENDOR.txt).
/// The PyroWave bitstream carries no version field, so both ends must match.
const PYROWAVE_BITSTREAM_ID: &str = "186f0393";

pub struct Announce {
    pub audio_channels: c_int,
    pub audio_packet_duration: c_int,
    pub audio_high_quality: bool,
    pub control_protocol_type: c_int,
    pub packet_size: c_int,
    pub min_required_fec_packets: c_int,
    pub ml_feature_flags: c_int,
    pub audio_qos_type: c_int,
    pub video_qos_type: c_int,
    pub encryption_flags: u32,
    pub width: c_int,
    pub height: c_int,
    pub framerate: c_int,
    pub encoding_framerate: c_int,
    pub framerate_x100: c_int,
    pub bitrate: c_int,
    pub slices_per_frame: c_int,
    pub num_ref_frames: c_int,
    pub encoder_csc_mode: c_int,
    pub video_format: c_int,
    pub dynamic_range: c_int,
    pub chroma_sampling_type: c_int,
    pub enable_intra_refresh: c_int,
    pub configured_bitrate_kbps: i64,
    pub audio_codec_accept: String,
    pub pyrowave_features: Option<u32>,
    pub pyrowave_adaptive_fec: bool,
    pub pyrowave_peer_link_bps: u64,
    pub pyrowave_peer_pace_bps: u64,
}

/// The status of an ANNOUNCE and the audio codec it selected; the connection closes without one
pub type Reply = oneshot::Sender<(u16, Option<&'static str>)>;

struct Server {
    video_port: u16,
    audio_port: u16,
    control_port: u16,
    iv_counter: AtomicU32,
}

/// A pending launch the connection may belong to
struct Candidate {
    server: Arc<Server>,
    launch: Arc<Launch>,
    key: Option<LessSafeKey>,
}

struct Request {
    command: String,
    target: String,
    sequence: i32,
    headers: Vec<(String, String)>,
    payload: Vec<u8>,
}

impl Request {
    fn parse(message: &[u8]) -> Option<Self> {
        let (head, payload) = match find_header_end(message) {
            Some(end) => (&message[..end], &message[end + 4..]),
            None => (message, &[][..]),
        };
        let head = String::from_utf8_lossy(head);
        let mut lines = head.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l));
        let mut start = lines.next()?.split([' ', '\t']).filter(|t| !t.is_empty());
        let (command, target) = (start.next()?, start.next()?);
        if start.next()? != "RTSP/1.0" {
            return None;
        }
        let mut headers = Vec::new();
        for line in lines.take_while(|l| !l.is_empty()) {
            let (name, value) = line.split_once(':')?;
            let name = name.trim_matches([' ', '\t']);
            if name.is_empty() {
                return None;
            }
            headers.push((name.to_owned(), value.trim_matches([' ', '\t']).to_owned()));
        }
        let mut request = Request {
            command: command.to_owned(),
            target: target.to_owned(),
            sequence: SEQ_INVALID,
            headers,
            payload: payload.to_vec(),
        };
        request.sequence = request
            .get_header("CSeq")
            .and_then(|s| s.parse().ok())
            .filter(|s| *s >= 0)
            .unwrap_or(SEQ_INVALID);
        Some(request)
    }

    fn get_header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .rev()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn find_header_end(message: &[u8]) -> Option<usize> {
    message.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Ported from Sunshine's util::from_chars, which clients have relied on: no validation, a leading '-' negates
fn parse_int(value: &str) -> i64 {
    let Some((&first, rest)) = value.as_bytes().split_first() else {
        return 0;
    };
    let (mut result, mut multiplier) = (0i64, 1i64);
    for &digit in rest.iter().rev() {
        result = result.wrapping_add((digit as i64 - b'0' as i64).wrapping_mul(multiplier));
        multiplier = multiplier.wrapping_mul(10);
    }
    if first == b'-' {
        result.wrapping_neg()
    } else {
        result.wrapping_add((first as i64 - b'0' as i64).wrapping_mul(multiplier))
    }
}

fn create_iv(sequence: u32, origin: u8) -> Nonce {
    let mut iv = [0; 12];
    iv[..4].copy_from_slice(&sequence.to_le_bytes());
    iv[10] = origin;
    iv[11] = b'R';
    Nonce::assume_unique_for_key(iv)
}

pub fn serve() -> io::Result<http::Server> {
    let server = Arc::new(Server {
        video_port: map_port(VIDEO_PORT),
        audio_port: map_port(AUDIO_PORT),
        control_port: map_port(CONTROL_PORT),
        iv_counter: AtomicU32::new(0),
    });
    http::listen(&get_bind_address(), map_port(RTSP_PORT), "rtsp".into(), move |stream, remote| {
        tokio::spawn(serve_connection(stream, remote, server.clone()));
    })
}

async fn serve_connection(mut stream: TcpStream, remote: SocketAddr, server: Arc<Server>) {
    let address = remote.ip().to_string();
    let launches: Vec<_> = launches::find_candidates(&address)
        .into_iter()
        .filter_map(|launch| {
            let session = &launch.session;
            let key = if session.rtsp_encrypted {
                let key = UnboundKey::new(&AES_128_GCM, &session.gcm_key).ok()?;
                Some(LessSafeKey::new(key))
            } else {
                None
            };
            Some(Candidate {
                server: server.clone(),
                launch,
                key,
            })
        })
        .collect();
    if launches.is_empty() {
        debug!("No pending session for incoming RTSP connection from {address}");
        return;
    }

    let mut message = vec![0; 4];
    if stream.read_exact(&mut message).await.is_err() {
        return;
    }
    let (launch, request) = if message[0] & 0x80 != 0 && launches.iter().any(|l| l.key.is_some()) {
        let Some((launch, plaintext)) = read_encrypted(&mut stream, message, launches).await else {
            return;
        };
        (launch, Request::parse(&plaintext))
    } else {
        let Some(launch) = launches.into_iter().find(|l| l.key.is_none()) else {
            return;
        };
        let Some(request) = read_plaintext(&mut stream, message).await else {
            return;
        };
        (launch, request)
    };
    let Some(request) = request else {
        respond(&mut stream, &launch, 400, None, &[], b"").await;
        return;
    };
    debug!(
        "RTSP REQUEST seq={} command={} target={}",
        request.sequence, request.command, request.target
    );
    trace!(
        "---Begin Payload---\n{}\n---End Payload---",
        String::from_utf8_lossy(&request.payload)
    );
    handle_request(&mut stream, &launch, &request, &address).await;
    let _ = stream.shutdown().await;
}

async fn read_encrypted(
    stream: &mut TcpStream,
    mut message: Vec<u8>,
    launches: Vec<Candidate>,
) -> Option<(Candidate, Vec<u8>)> {
    message.resize(ENCRYPTED_HEADER, 0);
    stream.read_exact(&mut message[4..]).await.ok()?;
    let length =
        (u32::from_be_bytes(message[..4].try_into().unwrap()) & !ENCRYPTED_MESSAGE) as usize;
    if ENCRYPTED_HEADER + length >= MAX_MESSAGE {
        warn!("Rejecting unbound RTSP connection without a valid encrypted header.");
        return None;
    }
    let mut ciphertext = vec![0; length];
    stream.read_exact(&mut ciphertext).await.ok()?;
    let sequence = u32::from_be_bytes(message[4..8].try_into().unwrap());
    let tag: [u8; 16] = message[8..].try_into().unwrap();
    let mut matched = None;
    for launch in launches {
        let Some(key) = &launch.key else { continue };
        let mut plaintext = ciphertext.clone();
        if key
            .open_in_place_separate_tag(
                create_iv(sequence, b'C'),
                Aad::empty(),
                Tag::from(tag),
                &mut plaintext,
                0..,
            )
            .is_err()
        {
            continue;
        }
        if matched.is_some() {
            error!(
                "Encrypted RTSP matched more than one pending launch; rejecting ambiguous transport."
            );
            return None;
        }
        matched = Some((launch, plaintext));
    }
    if matched.is_none() {
        warn!("Encrypted RTSP authentication did not match a pending launch.");
    }
    matched
}

/// None if the connection is gone, Some(None) if the message is malformed or too long
async fn read_plaintext(stream: &mut TcpStream, mut message: Vec<u8>) -> Option<Option<Request>> {
    loop {
        if let Some(end) = find_header_end(&message) {
            let Some(request) = Request::parse(&message) else {
                return Some(None);
            };
            let content_length = request.get_header("Content-length").map_or(0, |value| {
                parse_int(value.trim_start_matches(|c: char| !c.is_ascii_digit()))
            });
            if (message.len() - end - 4) as i64 >= content_length {
                return Some(Some(request));
            }
        }
        if message.len() >= MAX_MESSAGE {
            error!("RTSP: Exceeded maximum rtsp packet size: {MAX_MESSAGE}");
            return Some(None);
        }
        let start = message.len();
        message.resize(MAX_MESSAGE, 0);
        let read = stream.read(&mut message[start..]).await.ok()?;
        if read == 0 {
            return None;
        }
        message.truncate(start + read);
    }
}

async fn handle_request(stream: &mut TcpStream, candidate: &Candidate, request: &Request, address: &str) {
    let sequence = Some(request.sequence);
    match request.command.as_str() {
        "OPTIONS" | "PLAY" => respond(stream, candidate, 200, sequence, &[], b"").await,
        "DESCRIBE" => {
            let sdp = create_description(&candidate.launch, address);
            respond(stream, candidate, 200, sequence, &[], sdp.as_bytes()).await;
        }
        "SETUP" => {
            let server = &candidate.server;
            let kind = request
                .target
                .split_once('=')
                .and_then(|(_, rest)| rest.split('/').next());
            let port = match kind {
                Some("audio") => server.audio_port,
                Some("video") => server.video_port,
                Some("control") => server.control_port,
                _ => return respond(stream, candidate, 404, None, &[], b"").await,
            };
            let transport = format!("server_port={port}");
            let connect_data = candidate.launch.session.control_connect_data.to_string();
            let identifier = if kind == Some("control") {
                ("X-SS-Connect-Data", connect_data.as_str())
            } else {
                ("X-SS-Ping-Payload", candidate.launch.session.av_ping_payload.as_str())
            };
            let headers = [
                ("Session", "DEADBEEFCAFE;timeout = 90"),
                ("Transport", transport.as_str()),
                identifier,
            ];
            respond(stream, candidate, 200, sequence, &headers, b"").await;
        }
        "ANNOUNCE" => {
            let payload = String::from_utf8_lossy(&request.payload).into_owned();
            let Ok(local) = stream.local_addr() else {
                return respond(stream, candidate, 500, sequence, &[], b"").await;
            };
            let local = local.ip();
            let (sender, reply) = oneshot::channel();
            if !announce(&candidate.launch, &payload, request, address, local, sender) {
                return respond(stream, candidate, 400, sequence, &[], b"").await;
            }
            let Ok((status, audio_codec)) = reply.await else {
                return;
            };
            let headers: Vec<_> = audio_codec
                .iter()
                .map(|codec| ("X-SS-Audio-Codec", *codec))
                .collect();
            respond(stream, candidate, status, sequence, &headers, b"").await;
        }
        _ => respond(stream, candidate, 404, None, &[], b"").await,
    }
}

fn create_description(launch: &Launch, address: &str) -> String {
    let modes = video::get_modes();
    let mut sdp = String::new();
    let offer = launch.offer_audio_codec();
    if !offer.is_empty() {
        writeln!(sdp, "a=x-ss-audio-codec-offer:{offer}").unwrap();
    }
    writeln!(
        sdp,
        "a=x-ss-general.featureFlags:{}",
        crate::input::get_capabilities()
    )
    .unwrap();

    let encryption_mode = get_encryption_mode(address);
    let mut supported = SS_ENC_CONTROL_V2 | SS_ENC_AUDIO;
    let mut requested = SS_ENC_CONTROL_V2;
    if encryption_mode != ENCRYPTION_MODE_NEVER {
        supported |= SS_ENC_VIDEO;
        if encryption_mode == ENCRYPTION_MODE_MANDATORY {
            requested |= SS_ENC_VIDEO | SS_ENC_AUDIO;
        }
    }
    writeln!(sdp, "a=x-ss-general.encryptionSupported:{supported}").unwrap();
    writeln!(sdp, "a=x-ss-general.encryptionRequested:{requested}").unwrap();

    if modes.can_invalidate_references {
        sdp.push_str("a=x-nv-video[0].refPicInvalidation:1\n");
    }
    if modes.hevc != 1 {
        sdp.push_str("sprop-parameter-sets=AAAAAU\n");
    }
    if modes.av1 != 1 {
        sdp.push_str("a=rtpmap:98 AV1/90000\n");
    }
    if modes.pyrowave >= 2 {
        sdp.push_str("a=rtpmap:99 PYROWAVE/90000\n");
        writeln!(sdp, "a=x-ss-pyrowave.bitstream:{PYROWAVE_BITSTREAM_ID}").unwrap();
    }

    let surround_params = &launch.session.surround_params;
    if !surround_params.is_empty() {
        for _ in 0..2 {
            writeln!(sdp, "a=fmtp:97 surround-params={surround_params}").unwrap();
        }
    }

    for (index, config) in audio::STREAM_CONFIGS.iter().enumerate() {
        let mut mapping = audio::MAPPING[..config.channels as usize].to_vec();
        // GFE advertises a wrong mapping for the normal quality surround configurations and
        // Moonlight compensates by rotating channels 3.. to the right, so rotate them back
        if index == 2 || index == 4 {
            mapping[3..6].rotate_left(1);
        }
        write!(
            sdp,
            "a=fmtp:97 surround-params={}{}{}",
            config.channels, config.streams, config.coupled_streams
        )
        .unwrap();
        sdp.extend(mapping.iter().map(|digit| (digit + b'0') as char));
        sdp.push('\n');
    }
    sdp
}

fn announce(
    launch: &Arc<Launch>,
    payload: &str,
    request: &Request,
    remote_address: &str,
    local_address: IpAddr,
    reply: Reply,
) -> bool {
    let Some(announce) = parse_announce(payload, request) else {
        return false;
    };
    launches::announce(launch, announce, remote_address, local_address, reply);
    true
}

fn parse_announce(payload: &str, request: &Request) -> Option<Announce> {
    let mut lines: Vec<_> = payload.split(['\r', '\n']).collect();
    lines.pop();
    let mut args = HashMap::new();
    for line in lines {
        if let Some(attribute) = line.strip_prefix("a=") {
            let (name, value) = attribute.split_once(':').unwrap_or((attribute, line));
            args.entry(name)
                .or_insert(value.strip_suffix(' ').unwrap_or(value));
        }
    }
    for (name, value) in [
        ("x-nv-video[0].encoderCscMode", "0"),
        ("x-nv-vqos[0].bitStreamFormat", "0"),
        ("x-nv-video[0].dynamicRangeMode", "0"),
        ("x-nv-aqos.packetDuration", "5"),
        ("x-nv-general.useReliableUdp", "1"),
        ("x-nv-vqos[0].fec.minRequiredFecPackets", "0"),
        ("x-nv-general.featureFlags", "135"),
        ("x-ml-general.featureFlags", "0"),
        ("x-nv-vqos[0].qosTrafficType", "5"),
        ("x-nv-aqos.qosTrafficType", "4"),
        ("x-ml-video.configuredBitrateKbps", "0"),
        ("x-ss-general.encryptionEnabled", "0"),
        ("x-ss-video[0].chromaSamplingType", "0"),
        ("x-ss-video[0].intraRefresh", "0"),
        ("x-nv-video[0].clientRefreshRateX100", "0"),
    ] {
        args.entry(name).or_insert(value);
    }
    let get = |name: &str| args.get(name).map(|value| parse_int(value));

    let requested_framerate = args.get("x-nv-video[0].maxFPS")?;
    let Some((framerate, encoding_framerate)) = requested_framerate
        .parse()
        .ok()
        .and_then(normalize_framerate)
    else {
        warn!("Rejecting invalid client maxFPS [{requested_framerate}]");
        return None;
    };

    let mut announce = Announce {
        audio_channels: get("x-nv-audio.surround.numChannels")? as c_int,
        audio_packet_duration: get("x-nv-aqos.packetDuration")? as c_int,
        audio_high_quality: get("x-nv-audio.surround.AudioQuality")? != 0,
        control_protocol_type: get("x-nv-general.useReliableUdp")? as c_int,
        packet_size: get("x-nv-video[0].packetSize")? as c_int,
        min_required_fec_packets: get("x-nv-vqos[0].fec.minRequiredFecPackets")? as c_int,
        ml_feature_flags: get("x-ml-general.featureFlags")? as c_int,
        audio_qos_type: get("x-nv-aqos.qosTrafficType")? as c_int,
        video_qos_type: get("x-nv-vqos[0].qosTrafficType")? as c_int,
        encryption_flags: get("x-ss-general.encryptionEnabled")? as u32,
        height: get("x-nv-video[0].clientViewportHt")? as c_int,
        width: get("x-nv-video[0].clientViewportWd")? as c_int,
        framerate,
        encoding_framerate,
        framerate_x100: get("x-nv-video[0].clientRefreshRateX100")? as c_int,
        bitrate: get("x-nv-vqos[0].bw.maximumBitrateKbps")? as c_int,
        slices_per_frame: get("x-nv-video[0].videoEncoderSlicesPerFrame")? as c_int,
        num_ref_frames: get("x-nv-video[0].maxNumReferenceFrames")? as c_int,
        encoder_csc_mode: get("x-nv-video[0].encoderCscMode")? as c_int,
        video_format: get("x-nv-vqos[0].bitStreamFormat")? as c_int,
        dynamic_range: get("x-nv-video[0].dynamicRangeMode")? as c_int,
        chroma_sampling_type: get("x-ss-video[0].chromaSamplingType")? as c_int,
        enable_intra_refresh: get("x-ss-video[0].intraRefresh")? as c_int,
        configured_bitrate_kbps: get("x-ml-video.configuredBitrateKbps")?,
        audio_codec_accept: args
            .get("x-ss-audio-codec-accept")
            .copied()
            .unwrap_or_default()
            .into(),
        pyrowave_features: None,
        pyrowave_adaptive_fec: false,
        pyrowave_peer_link_bps: 0,
        pyrowave_peer_pace_bps: 0,
    };
    let is_in_range = (1..=16384).contains(&announce.width)
        && (1..=16384).contains(&announce.height)
        && (64..=16384).contains(&announce.packet_size)
        && (0..=255).contains(&announce.min_required_fec_packets)
        && (0..=255).contains(&announce.slices_per_frame)
        && (0..=16).contains(&announce.num_ref_frames)
        && (0..=i64::from(c_int::MAX)).contains(&announce.configured_bitrate_kbps)
        && announce.bitrate >= 0
        && matches!(announce.audio_channels, 2 | 6 | 8)
        && matches!(announce.audio_packet_duration, 5 | 10 | 20 | 40 | 60);
    if !is_in_range {
        warn!("Rejecting an ANNOUNCE with a value out of range");
        return None;
    }
    // Legacy clients use nvFeatureFlags to indicate support for audio encryption
    if get("x-nv-general.featureFlags")? & 0x20 != 0 {
        announce.encryption_flags |= SS_ENC_AUDIO;
    }

    // Some clients send a stale clientRefreshRateX100 with a higher maxFPS, and it overrides capture pacing
    if announce.framerate_x100 > 0 {
        let fps_from_x100 = (announce.framerate_x100 as f64 / 100.0).round() as c_int;
        if fps_from_x100 != announce.framerate {
            warn!(
                "clientRefreshRateX100 ({} = {fps_from_x100}fps) disagrees with maxFPS ({}); ignoring clientRefreshRateX100",
                announce.framerate_x100, announce.framerate
            );
            announce.framerate_x100 = 0;
        }
    }

    // With stereo, Moonlight asks for low quality audio by sending 0.0.0.0 as the Host
    if announce.audio_channels == 2
        && let Some(host) = request.get_header("Host")
    {
        debug!("Found Host: {host}");
        announce.audio_high_quality = !host.contains("0.0.0.0");
    }

    if announce.video_format == session::PYROWAVE {
        announce.pyrowave_features =
            get("x-ss-video[0].pyrowaveFeatures").map(|features| features as u32);
        announce.pyrowave_adaptive_fec = args.contains_key("x-ss-video[0].pyrowaveAdaptiveFec");
        let get_bps = |name: &str| match get(name) {
            None => Some(0),
            Some(mbps @ 1..=400_000) => Some(mbps as u64 * 1_000_000),
            Some(_) => None,
        };
        announce.pyrowave_peer_link_bps = get_bps("x-ss-video[0].pyrowaveLinkMbps")?;
        announce.pyrowave_peer_pace_bps = get_bps("x-ss-video[0].pyrowavePaceMbps")?;
        // Retired transports must not be negotiated as native framing
        for name in [
            "x-ss-video[0].pyrowaveHybrid",
            "x-ss-video[0].pyrowaveCompression",
        ] {
            if args.get(name).is_some_and(|value| *value != "0") {
                return None;
            }
        }
    }
    Some(announce)
}

/// Values above 4000 are in millihertz
fn normalize_framerate(requested: i64) -> Option<(c_int, c_int)> {
    if requested <= 0 || requested > c_int::MAX as i64 {
        return None;
    }
    let capture = if requested > 4000 {
        (requested + 500) / 1000
    } else {
        requested
    };
    if capture > 4000 {
        return None;
    }
    let encoding = if requested > 1000 {
        requested
    } else {
        requested * 1000
    };
    Some((capture as c_int, encoding as c_int))
}

async fn respond(
    stream: &mut TcpStream,
    candidate: &Candidate,
    status: u16,
    sequence: Option<i32>,
    headers: &[(&str, &str)],
    payload: &[u8],
) {
    let reason = match status {
        200 => "OK",
        400 => "BAD REQUEST",
        403 => "Forbidden",
        404 => "NOT FOUND",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let mut head = format!("RTSP/1.0 {status} {reason}\r\n");
    if let Some(sequence) = sequence {
        write!(head, "CSeq: {sequence}\r\n").unwrap();
    }
    for (name, value) in headers {
        write!(head, "{name}: {value}\r\n").unwrap();
    }
    head.push_str("\r\n");
    debug!(
        "RTSP RESPONSE seq={} status={reason} code={status} payload_len={}",
        sequence.unwrap_or(0),
        payload.len()
    );
    trace!(
        "---Begin Response---\n{head}{}\n---End Response---",
        String::from_utf8_lossy(payload)
    );
    let mut message = head.into_bytes();
    message.extend_from_slice(payload);

    if let Some(key) = &candidate.key {
        let sequence = candidate
            .server
            .iv_counter
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        let tag = key
            .seal_in_place_separate_tag(create_iv(sequence, b'H'), Aad::empty(), &mut message)
            .unwrap();
        let mut sealed = (ENCRYPTED_MESSAGE + message.len() as u32)
            .to_be_bytes()
            .to_vec();
        sealed.extend_from_slice(&sequence.to_be_bytes());
        sealed.extend_from_slice(tag.as_ref());
        sealed.extend_from_slice(&message);
        message = sealed;
    }
    if let Err(e) = stream.write_all(&message).await {
        error!("RTSP: Couldn't send data over tcp socket: {e}");
    }
}
