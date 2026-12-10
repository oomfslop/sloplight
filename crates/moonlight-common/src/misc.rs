use std::{
    ffi::{c_char, c_int, c_void},
    mem,
    sync::atomic::Ordering,
};

use crate::{
    connection::{
        ConnectionInterrupted, NegotiatedVideoFormat, ReferenceFrameInvalidationSupported,
        SunshineFeatureFlags, VideoCallbacks,
    },
    enet::{
        ENET_EVENT_TYPE_DISCONNECT, ENET_EVENT_TYPE_RECEIVE, ENET_PEER_STATE_CONNECTED, ENetEvent,
        ENetHost, ENetPeer, enet_host_service, enet_packet_destroy, enet_peer_disconnect_later,
        enet_peer_disconnect_now,
    },
    limelight::{
        AudioRendererCallbacks, CAPABILITY_REFERENCE_FRAME_INVALIDATION_AV1,
        CAPABILITY_REFERENCE_FRAME_INVALIDATION_AVC, CAPABILITY_REFERENCE_FRAME_INVALIDATION_HEVC,
        ConnectionListenerCallbacks, DecoderRendererCallbacks, ServerInformation,
        StreamConfiguration, VIDEO_FORMAT_MASK_AV1, VIDEO_FORMAT_MASK_H264, VIDEO_FORMAT_MASK_H265,
    },
    platform::{PltGetMicroseconds, PltGetMillis, limelog},
    platform_sockets::{EINTR, get_last_socket_fail, set_last_socket_error},
};

// enet_host_service() must be called repeatedly for retransmissions to happen
fn service_enet_host_internal(
    client: *mut ENetHost,
    event: *mut ENetEvent,
    mut timeout_ms: u32,
    ignore_interrupts: bool,
) -> c_int {
    set_last_socket_error(0);

    loop {
        let selected_timeout = timeout_ms.min(100);

        if !ignore_interrupts && ConnectionInterrupted.load(Ordering::SeqCst) {
            limelog!(c"ENet wait interrupted\n");
            set_last_socket_error(EINTR);
            return -1;
        }

        let ret = unsafe { enet_host_service(client, event, selected_timeout) };
        if ret != 0 || timeout_ms == 0 {
            return ret;
        }

        timeout_ms -= selected_timeout;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn serviceEnetHost(
    client: *mut ENetHost,
    event: *mut ENetEvent,
    timeout_ms: u32,
) -> c_int {
    service_enet_host_internal(client, event, timeout_ms, false)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gracefullyDisconnectEnetPeer(
    host: *mut ENetHost,
    peer: *mut ENetPeer,
    linger_timeout_ms: u32,
) -> c_int {
    // ENet won't deliver another ENET_EVENT_TYPE_DISCONNECT for a dead peer
    if unsafe { (*peer).state } != ENET_PEER_STATE_CONNECTED {
        limelog!(c"ENet peer is already disconnected\n");
        unsafe { enet_peer_disconnect_now(peer, 0) };
        return 0;
    }

    unsafe { enet_peer_disconnect_later(peer, 0) };

    let mut event: ENetEvent = unsafe { mem::zeroed() };
    let err = loop {
        let err = service_enet_host_internal(host, &mut event, linger_timeout_ms, true);
        if err <= 0 {
            break err;
        }
        match event.event_type {
            ENET_EVENT_TYPE_RECEIVE => unsafe { enet_packet_destroy(event.packet) },
            ENET_EVENT_TYPE_DISCONNECT => {
                limelog!(c"ENet peer acknowledged disconnection\n");
                return 0;
            }
            _ => debug_assert!(false),
        }
    };

    if err == 0 {
        limelog!(c"Timed out waiting for ENet peer to acknowledge disconnection\n");
    } else {
        limelog!(
            c"Failed to receive ENet peer disconnection acknowledgement: %d\n",
            get_last_socket_fail(),
        );
    }

    -1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn extractVersionQuadFromString(
    string: *const c_char,
    quad: *mut c_int,
) -> c_int {
    let quad = unsafe { &mut *quad.cast::<[c_int; 4]>() };
    let mut next_number = string.cast_mut();
    for component in quad {
        *component = unsafe { libc::strtol(next_number, &mut next_number, 10) } as c_int;
        if unsafe { *next_number } != 0 {
            next_number = unsafe { next_number.add(1) };
        }
    }

    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn extendBuffer(ptr: *mut c_void, new_size: usize) -> *mut c_void {
    let new_buf = unsafe { libc::realloc(ptr, new_size) };
    if new_buf.is_null() && !ptr.is_null() {
        unsafe { libc::free(ptr) };
    }
    new_buf
}

#[unsafe(no_mangle)]
pub extern "C" fn isReferenceFrameInvalidationSupportedByDecoder() -> bool {
    let format = unsafe { NegotiatedVideoFormat };
    let capabilities = unsafe { VideoCallbacks.capabilities };
    debug_assert!(format != 0);

    (format & VIDEO_FORMAT_MASK_H264 != 0
        && capabilities & CAPABILITY_REFERENCE_FRAME_INVALIDATION_AVC != 0)
        || (format & VIDEO_FORMAT_MASK_H265 != 0
            && capabilities & CAPABILITY_REFERENCE_FRAME_INVALIDATION_HEVC != 0)
        || (format & VIDEO_FORMAT_MASK_AV1 != 0
            && capabilities & CAPABILITY_REFERENCE_FRAME_INVALIDATION_AV1 != 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn isReferenceFrameInvalidationEnabled() -> bool {
    (unsafe { ReferenceFrameInvalidationSupported })
        && isReferenceFrameInvalidationSupportedByDecoder()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiInitializeStreamConfiguration(stream_config: *mut StreamConfiguration) {
    unsafe { stream_config.write_bytes(0, 1) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiInitializeVideoCallbacks(dr_callbacks: *mut DecoderRendererCallbacks) {
    unsafe { dr_callbacks.write_bytes(0, 1) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiInitializeAudioCallbacks(ar_callbacks: *mut AudioRendererCallbacks) {
    unsafe { ar_callbacks.write_bytes(0, 1) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiInitializeConnectionCallbacks(
    cl_callbacks: *mut ConnectionListenerCallbacks,
) {
    unsafe { cl_callbacks.write_bytes(0, 1) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiInitializeServerInformation(server_info: *mut ServerInformation) {
    unsafe { server_info.write_bytes(0, 1) };
}

#[unsafe(no_mangle)]
pub extern "C" fn LiGetMillis() -> u64 {
    unsafe { PltGetMillis() }
}

#[unsafe(no_mangle)]
pub extern "C" fn LiGetMicroseconds() -> u64 {
    unsafe { PltGetMicroseconds() }
}

#[unsafe(no_mangle)]
pub extern "C" fn LiGetHostFeatureFlags() -> u32 {
    unsafe { SunshineFeatureFlags }
}
