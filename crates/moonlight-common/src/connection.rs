use std::{
    ffi::{CStr, c_char, c_int, c_uint, c_void},
    mem, ptr,
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
};

use crate::{
    audio_stream::{destroyAudioStream, initializeAudioStream, startAudioStream, stopAudioStream},
    control_stream::{
        destroyControlStream, initializeControlStream, startControlStream, stopControlStream,
    },
    fake_callbacks::fixupMissingCallbacks,
    input_stream::{
        LiSendMouseMoveEvent, destroyInputStream, initializeInputStream, startInputStream,
        stopInputStream,
    },
    limelight::{
        AUDIO_CONFIGURATION_MAX_CHANNEL_COUNT, AudioRendererCallbacks, CAPABILITY_DIRECT_SUBMIT,
        CAPABILITY_PULL_RENDERER, CAPABILITY_REFERENCE_FRAME_INVALIDATION_AVC,
        ConnectionListenerCallbacks, DecoderRendererCallbacks, OpusMultistreamConfiguration,
        STAGE_AUDIO_STREAM_INIT, STAGE_AUDIO_STREAM_START, STAGE_CONTROL_STREAM_INIT,
        STAGE_CONTROL_STREAM_START, STAGE_INPUT_STREAM_INIT, STAGE_INPUT_STREAM_START, STAGE_MAX,
        STAGE_NAME_RESOLUTION, STAGE_NONE, STAGE_PLATFORM_INIT, STAGE_RTSP_HANDSHAKE,
        STAGE_VIDEO_STREAM_INIT, STAGE_VIDEO_STREAM_START, STREAM_CFG_AUTO, STREAM_CFG_LOCAL,
        STREAM_CFG_REMOTE, ServerInformation, StreamConfiguration, VIDEO_FORMAT_MASK_H264,
        get_channel_count_from_audio_configuration,
    },
    limelight_internal::{get_magic_byte_from_audio_config, is_sunshine},
    misc::extractVersionQuadFromString,
    platform::{cleanupPlatform, initializePlatform, limelog},
    platform_sockets::{
        AF_INET, AF_UNSPEC, SockaddrLen, getLocalAddressByUdpConnect, isNat64SynthesizedAddress,
        isPrivateNetworkAddress, resolveHostName, sockaddr_storage,
    },
    platform_threads::{PltCreateThread, PltDetachThread, PltSleepMs, PltThread},
    rtsp_connection::performRtspHandshake,
    video::SsPing,
    video_stream::{destroyVideoStream, initializeVideoStream, startVideoStream, stopVideoStream},
};

#[unsafe(no_mangle)]
pub static mut RemoteAddrString: *mut c_char = ptr::null_mut();
#[unsafe(no_mangle)]
pub static mut RemoteAddr: sockaddr_storage = unsafe { mem::zeroed() };
#[unsafe(no_mangle)]
pub static mut LocalAddr: sockaddr_storage = unsafe { mem::zeroed() };
#[unsafe(no_mangle)]
pub static mut AddrLen: SockaddrLen = 0;
#[unsafe(no_mangle)]
pub static mut AppVersionQuad: [c_int; 4] = [0; 4];
#[unsafe(no_mangle)]
pub static mut StreamConfig: StreamConfiguration = unsafe { mem::zeroed() };
#[unsafe(no_mangle)]
pub static mut ListenerCallbacks: ConnectionListenerCallbacks = unsafe { mem::zeroed() };
#[unsafe(no_mangle)]
pub static mut VideoCallbacks: DecoderRendererCallbacks = unsafe { mem::zeroed() };
#[unsafe(no_mangle)]
pub static mut AudioCallbacks: AudioRendererCallbacks = unsafe { mem::zeroed() };
#[unsafe(no_mangle)]
pub static mut NegotiatedVideoFormat: c_int = 0;
#[unsafe(no_mangle)]
pub static ConnectionInterrupted: AtomicBool = AtomicBool::new(false);
#[unsafe(no_mangle)]
pub static mut HighQualitySurroundSupported: bool = false;
#[unsafe(no_mangle)]
pub static mut HighQualitySurroundEnabled: bool = false;
#[unsafe(no_mangle)]
pub static mut NormalQualityOpusConfig: OpusMultistreamConfiguration = unsafe { mem::zeroed() };
#[unsafe(no_mangle)]
pub static mut HighQualityOpusConfig: OpusMultistreamConfiguration = unsafe { mem::zeroed() };
#[unsafe(no_mangle)]
pub static mut AudioPacketDuration: c_int = 0;
#[unsafe(no_mangle)]
pub static mut AudioEncryptionEnabled: bool = false;
#[unsafe(no_mangle)]
pub static mut ReferenceFrameInvalidationSupported: bool = false;
#[unsafe(no_mangle)]
pub static mut RtspPortNumber: u16 = 0;
#[unsafe(no_mangle)]
pub static mut ControlPortNumber: u16 = 0;
#[unsafe(no_mangle)]
pub static mut AudioPortNumber: u16 = 0;
#[unsafe(no_mangle)]
pub static mut VideoPortNumber: u16 = 0;
#[unsafe(no_mangle)]
pub static mut AudioPingPayload: SsPing = unsafe { mem::zeroed() };
#[unsafe(no_mangle)]
pub static mut VideoPingPayload: SsPing = unsafe { mem::zeroed() };
#[unsafe(no_mangle)]
pub static mut ControlConnectData: u32 = 0;
#[unsafe(no_mangle)]
pub static mut SunshineFeatureFlags: u32 = 0;
#[unsafe(no_mangle)]
pub static mut EncryptionFeaturesSupported: u32 = 0;
#[unsafe(no_mangle)]
pub static mut EncryptionFeaturesRequested: u32 = 0;
#[unsafe(no_mangle)]
pub static mut EncryptionFeaturesEnabled: u32 = 0;

static STAGE: AtomicI32 = AtomicI32::new(STAGE_NONE);
static mut ORIGINAL_TERMINATION_CALLBACK: Option<unsafe extern "C" fn(error_code: c_int)> = None;
static ALREADY_TERMINATED: AtomicBool = AtomicBool::new(false);

#[unsafe(no_mangle)]
pub extern "C" fn LiGetStageName(stage: c_int) -> *const c_char {
    let names: [&CStr; STAGE_MAX as usize] = [
        c"none",
        c"platform initialization",
        c"name resolution",
        c"audio stream initialization",
        c"RTSP handshake",
        c"control stream initialization",
        c"video stream initialization",
        c"input stream initialization",
        c"control stream establishment",
        c"video stream establishment",
        c"audio stream establishment",
        c"input stream establishment",
    ];
    names[stage as usize].as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn LiInterruptConnection() {
    ConnectionInterrupted.store(true, Ordering::SeqCst);
}

#[unsafe(no_mangle)]
pub extern "C" fn LiStopConnection() {
    ALREADY_TERMINATED.store(true, Ordering::SeqCst);

    LiInterruptConnection();

    loop {
        let stage = STAGE.load(Ordering::Relaxed);
        let logged = match stage {
            STAGE_INPUT_STREAM_START => {
                limelog!(c"Stopping input stream...");
                stopInputStream();
                true
            }
            STAGE_AUDIO_STREAM_START => {
                limelog!(c"Stopping audio stream...");
                stopAudioStream();
                true
            }
            STAGE_VIDEO_STREAM_START => {
                limelog!(c"Stopping video stream...");
                stopVideoStream();
                true
            }
            STAGE_CONTROL_STREAM_START => {
                limelog!(c"Stopping control stream...");
                stopControlStream();
                true
            }
            STAGE_INPUT_STREAM_INIT => {
                limelog!(c"Cleaning up input stream...");
                destroyInputStream();
                true
            }
            STAGE_VIDEO_STREAM_INIT => {
                limelog!(c"Cleaning up video stream...");
                destroyVideoStream();
                true
            }
            STAGE_CONTROL_STREAM_INIT => {
                limelog!(c"Cleaning up control stream...");
                destroyControlStream();
                true
            }
            STAGE_AUDIO_STREAM_INIT => {
                limelog!(c"Cleaning up audio stream...");
                destroyAudioStream();
                true
            }
            STAGE_PLATFORM_INIT => {
                limelog!(c"Cleaning up platform...");
                unsafe { cleanupPlatform() };
                true
            }
            STAGE_RTSP_HANDSHAKE | STAGE_NAME_RESOLUTION => false,
            _ => break,
        };
        STAGE.store(stage - 1, Ordering::Relaxed);
        if logged {
            limelog!(c"done\n");
        }
    }
    debug_assert!(STAGE.load(Ordering::Relaxed) == STAGE_NONE);

    unsafe {
        libc::free(RemoteAddrString.cast());
        RemoteAddrString = ptr::null_mut();
    }
}

unsafe extern "C" fn run_termination_callback(context: *mut c_void) {
    unsafe { ORIGINAL_TERMINATION_CALLBACK.unwrap()(context.addr() as c_int) };
}

// Internal threads invoke this directly, so the client's callback runs on a separate
// thread: a client calling LiStopConnection() from it would otherwise deadlock joining
// the thread it runs on.
unsafe extern "C" fn handle_connection_terminated(error_code: c_int) {
    if ALREADY_TERMINATED.swap(true, Ordering::AcqRel) {
        return;
    }

    if ConnectionInterrupted.load(Ordering::SeqCst) {
        return;
    }

    let mut thread: PltThread = unsafe { mem::zeroed() };
    let err = unsafe {
        PltCreateThread(
            c"AsyncTerm".as_ptr(),
            run_termination_callback,
            ptr::without_provenance_mut(error_code as usize),
            &mut thread,
        )
    };
    if err != 0 {
        limelog!(c"Failed to create termination thread: %d\n", err);
        debug_assert!(err == 0);
    }

    unsafe { PltDetachThread(&mut thread) };
}

fn parse_rtsp_port_from_url(url: *const c_char) -> Option<u16> {
    if url.is_null() {
        return None;
    }

    let colon = unsafe { CStr::from_ptr(url) }
        .to_bytes()
        .iter()
        .rposition(|&b| b == b':')?;
    let port = unsafe { libc::strtol(url.add(colon + 1), ptr::null_mut(), 10) };
    (1..=65535).contains(&port).then_some(port as u16)
}

fn run_stage(
    stage: c_int,
    start_message: &CStr,
    failure_format: &CStr,
    run: impl FnOnce() -> c_int,
) -> Result<(), c_int> {
    limelog!(start_message);
    unsafe { ListenerCallbacks.stage_starting.unwrap()(stage) };
    let err = run();
    if err != 0 {
        limelog!(failure_format, err);
        unsafe { ListenerCallbacks.stage_failed.unwrap()(stage, err) };
        return Err(err);
    }
    STAGE.fetch_add(1, Ordering::Relaxed);
    debug_assert!(STAGE.load(Ordering::Relaxed) == stage);
    unsafe { ListenerCallbacks.stage_complete.unwrap()(stage) };
    limelog!(c"done\n");
    Ok(())
}

fn resolve_remote_address(server_info: &ServerInformation) -> c_int {
    let rtsp_port = unsafe { RtspPortNumber };
    let resolve = |port: u16| unsafe {
        resolveHostName(
            server_info.address,
            AF_UNSPEC as c_int,
            c_int::from(port),
            &raw mut RemoteAddr,
            &raw mut AddrLen,
        )
    };

    debug_assert!(rtsp_port != 0);
    if rtsp_port != 48010 {
        // If we have an alternate RTSP port, use that as our test port. The host probably
        // isn't listening on 47989 or 47984 anyway, since they're using alternate ports.
        let err = resolve(rtsp_port);
        if err == 0 {
            return 0;
        }
        // The host may not be listening on the RTSP port yet, give it some time before retrying.
        unsafe { PltSleepMs(1000) };
        resolve(rtsp_port)
    } else {
        // TCP 48010 is a last resort because it's not always listening (there's a race between
        // listen() on the host and our connect()) and some host versions perform RTSP over ENet
        let mut err = 0;
        for port in [47984, 47989, 48010] {
            err = resolve(port);
            if err == 0 {
                break;
            }
        }
        err
    }
}

unsafe fn start_connection(
    server_info: &ServerInformation,
    stream_config: *const StreamConfiguration,
    mut cl_callbacks: *mut ConnectionListenerCallbacks,
    mut dr_callbacks: *mut DecoderRendererCallbacks,
    mut ar_callbacks: *mut AudioRendererCallbacks,
    render_context: *mut c_void,
    dr_flags: c_int,
    audio_context: *mut c_void,
    ar_flags: c_int,
) -> Result<(), c_int> {
    if let Some(dr) = unsafe { dr_callbacks.as_ref() }
        && dr.capabilities & CAPABILITY_PULL_RENDERER != 0
    {
        if dr.submit_decode_unit.is_some() {
            limelog!(c"CAPABILITY_PULL_RENDERER cannot be set with a submitDecodeUnit callback\n");
            debug_assert!(false);
            return Err(-1);
        }
        if dr.capabilities & CAPABILITY_DIRECT_SUBMIT != 0 {
            limelog!(
                c"CAPABILITY_PULL_RENDERER and CAPABILITY_DIRECT_SUBMIT cannot be set together\n"
            );
            debug_assert!(false);
            return Err(-1);
        }
    }

    if server_info.server_codec_mode_support == 0 {
        limelog!(c"serverCodecModeSupport field in SERVER_INFORMATION must be set!\n");
        debug_assert!(false);
        return Err(-1);
    }

    if unsafe {
        extractVersionQuadFromString(
            server_info.server_info_app_version,
            (&raw mut AppVersionQuad).cast(),
        )
    } < 0
    {
        limelog!(
            c"Invalid appversion string: %s\n",
            server_info.server_info_app_version
        );
        return Err(-1);
    }

    unsafe {
        fixupMissingCallbacks(&mut dr_callbacks, &mut ar_callbacks, &mut cl_callbacks);
        VideoCallbacks = *dr_callbacks;
        AudioCallbacks = *ar_callbacks;

        // ListenerCallbacks must be initialized before anything that could call Limelog()
        ORIGINAL_TERMINATION_CALLBACK = (*cl_callbacks).connection_terminated;
        ListenerCallbacks = *cl_callbacks;
        ListenerCallbacks.connection_terminated = Some(handle_connection_terminated);

        LocalAddr = mem::zeroed();
        NegotiatedVideoFormat = 0;
        StreamConfig = *stream_config;
        RemoteAddrString = libc::strdup(server_info.address);

        VideoPortNumber = 0;
        ControlPortNumber = 0;
        AudioPortNumber = 0;

        match parse_rtsp_port_from_url(server_info.rtsp_session_url) {
            Some(port) => {
                RtspPortNumber = port;
                limelog!(c"RTSP port: %u\n", c_uint::from(RtspPortNumber));
            }
            None => {
                RtspPortNumber = 48010;
                limelog!(
                    c"RTSP port: %u (RTSP URL parsing failed)\n",
                    c_uint::from(RtspPortNumber)
                );
            }
        }
    }

    ALREADY_TERMINATED.store(false, Ordering::SeqCst);
    ConnectionInterrupted.store(false, Ordering::SeqCst);

    let config = unsafe { &mut *&raw mut StreamConfig };
    if get_magic_byte_from_audio_config(config.audio_configuration) != 0xCA
        || get_channel_count_from_audio_configuration(config.audio_configuration)
            > AUDIO_CONFIGURATION_MAX_CHANNEL_COUNT as c_int
    {
        limelog!(c"Invalid audio configuration specified\n");
        return Err(-1);
    }

    // FEC only works in 16 byte chunks, so we must round down
    // the given packet size to the nearest multiple of 16.
    config.packet_size -= config.packet_size % 16;

    if config.packet_size == 0 {
        limelog!(c"Invalid packet size specified\n");
        return Err(-1);
    }

    // Height must not be odd or NVENC will fail to initialize
    if config.height & 0x1 != 0 {
        limelog!(
            c"Encoder height must not be odd. Rounding %d to %d\n",
            config.height,
            config.height & !0x1,
        );
        config.height &= !0x1;
    }

    // Dimensions over 4096 are only supported with HEVC on NVENC
    if config.supported_video_formats & !VIDEO_FORMAT_MASK_H264 == 0
        && (config.width > 4096 || config.height > 4096)
    {
        limelog!(
            c"WARNING: Streaming at resolutions above 4K using H.264 will likely fail! Trying anyway!\n"
        );
    }
    // Dimensions over 8192 aren't supported at all (even on Turing)
    else if config.width > 8192 || config.height > 8192 {
        limelog!(c"WARNING: Streaming at resolutions above 8K will likely fail! Trying anyway!\n");
    }

    // Reference frame invalidation doesn't seem to work with resolutions much
    // higher than 1440p, so exclude 4K from RFI to avoid significant persistent
    // artifacts after frame loss.
    let video_callbacks = unsafe { &mut *&raw mut VideoCallbacks };
    if config.width == 3840
        && config.height == 2160
        && video_callbacks.capabilities & CAPABILITY_REFERENCE_FRAME_INVALIDATION_AVC != 0
        && !is_sunshine()
    {
        limelog!(c"Disabling reference frame invalidation for 4K streaming with GFE\n");
        video_callbacks.capabilities &= !CAPABILITY_REFERENCE_FRAME_INVALIDATION_AVC;
    }

    run_stage(
        STAGE_PLATFORM_INIT,
        c"Initializing platform...",
        c"failed: %d\n",
        || unsafe { initializePlatform() },
    )?;

    limelog!(c"Resolving host name...");
    unsafe { ListenerCallbacks.stage_starting.unwrap()(STAGE_NAME_RESOLUTION) };
    let mut err = resolve_remote_address(server_info);
    if err != 0 {
        limelog!(c"failed: %d\n", err);
    } else {
        let mut local_addr_len: SockaddrLen = 0;
        err = unsafe {
            getLocalAddressByUdpConnect(
                &raw const RemoteAddr,
                AddrLen,
                RtspPortNumber,
                &raw mut LocalAddr,
                &mut local_addr_len,
            )
        };
        if err != 0 {
            limelog!(c"failed to resolve local addr: %d\n", err);
        } else {
            debug_assert!(local_addr_len == unsafe { AddrLen });
        }
    }
    if err != 0 {
        unsafe { ListenerCallbacks.stage_failed.unwrap()(STAGE_NAME_RESOLUTION, err) };
        return Err(err);
    }
    STAGE.fetch_add(1, Ordering::Relaxed);
    debug_assert!(STAGE.load(Ordering::Relaxed) == STAGE_NAME_RESOLUTION);
    unsafe { ListenerCallbacks.stage_complete.unwrap()(STAGE_NAME_RESOLUTION) };
    limelog!(c"done\n");

    if config.streaming_remotely == STREAM_CFG_AUTO {
        let remote_addr = &raw mut RemoteAddr;
        let is_nat64 = unsafe { isNat64SynthesizedAddress(remote_addr) };

        // It's possible to have a NAT64 prefix on a ULA or other private range,
        // so we must exclude NAT64 addresses from our local address checks.
        if !is_nat64 && unsafe { isPrivateNetworkAddress(remote_addr) } {
            config.streaming_remotely = STREAM_CFG_LOCAL;
        } else {
            config.streaming_remotely = STREAM_CFG_REMOTE;

            if unsafe { (*remote_addr).ss_family } as c_int == AF_INET as c_int || is_nat64 {
                // Cap packet size at 1024 for remote IPv4 streaming to avoid fragmentation.
                limelog!(c"Packet size capped at 1024 bytes for remote IPv4 streaming\n");
                config.packet_size = 1024;
            } else {
                // IPv6 guarantees a minimum MTU of 1280 before fragmentation, so use a higher
                // packet size cap for remote IPv6 streaming (when not using NAT64 which isn't
                // end-to-end IPv6 traffic).
                limelog!(c"Packet size capped at 1184 bytes for remote IPv6 streaming\n");
                config.packet_size = 1184;
            }
        }
    }

    run_stage(
        STAGE_AUDIO_STREAM_INIT,
        c"Initializing audio stream...",
        c"failed: %d\n",
        || initializeAudioStream(),
    )?;
    run_stage(
        STAGE_RTSP_HANDSHAKE,
        c"Starting RTSP handshake...",
        c"failed: %d\n",
        || unsafe { performRtspHandshake(ptr::from_ref(server_info).cast_mut()) },
    )?;
    run_stage(
        STAGE_CONTROL_STREAM_INIT,
        c"Initializing control stream...",
        c"failed: %d\n",
        || initializeControlStream(),
    )?;
    run_stage(
        STAGE_VIDEO_STREAM_INIT,
        c"Initializing video stream...",
        c"failed: %d\n",
        || {
            initializeVideoStream();
            0
        },
    )?;
    run_stage(
        STAGE_INPUT_STREAM_INIT,
        c"Initializing input stream...",
        c"failed: %d\n",
        || {
            initializeInputStream();
            0
        },
    )?;
    run_stage(
        STAGE_CONTROL_STREAM_START,
        c"Starting control stream...",
        c"failed: %d\n",
        || startControlStream(),
    )?;
    run_stage(
        STAGE_VIDEO_STREAM_START,
        c"Starting video stream...",
        c"Video stream start failed: %d\n",
        || unsafe { startVideoStream(render_context, dr_flags) },
    )?;
    run_stage(
        STAGE_AUDIO_STREAM_START,
        c"Starting audio stream...",
        c"Audio stream start failed: %d\n",
        || startAudioStream(audio_context, ar_flags),
    )?;
    run_stage(
        STAGE_INPUT_STREAM_START,
        c"Starting input stream...",
        c"Input stream start failed: %d\n",
        || startInputStream(),
    )?;

    // Wiggle the mouse a bit to wake the display up
    LiSendMouseMoveEvent(1, 1);
    unsafe { PltSleepMs(10) };
    LiSendMouseMoveEvent(-1, -1);
    unsafe { PltSleepMs(10) };

    unsafe { ListenerCallbacks.connection_started.unwrap()() };
    Ok(())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiStartConnection(
    server_info: *mut ServerInformation,
    stream_config: *mut StreamConfiguration,
    cl_callbacks: *mut ConnectionListenerCallbacks,
    dr_callbacks: *mut DecoderRendererCallbacks,
    ar_callbacks: *mut AudioRendererCallbacks,
    render_context: *mut c_void,
    dr_flags: c_int,
    audio_context: *mut c_void,
    ar_flags: c_int,
) -> c_int {
    let result = unsafe {
        start_connection(
            &*server_info,
            stream_config,
            cl_callbacks,
            dr_callbacks,
            ar_callbacks,
            render_context,
            dr_flags,
            audio_context,
            ar_flags,
        )
    };
    match result {
        Ok(()) => 0,
        Err(err) => {
            LiStopConnection();
            err
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn LiGetLaunchUrlQueryParameters() -> *const c_char {
    // v0 = Video encryption and control stream encryption v2
    // v1 = RTSP encryption
    c"&corever=1".as_ptr()
}
