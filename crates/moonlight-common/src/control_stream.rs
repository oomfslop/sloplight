use std::{
    ffi::{c_int, c_uchar, c_uint, c_void},
    mem, ptr, slice,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering},
    },
};

use crate::{
    connection::{
        AddrLen, AppVersionQuad, ConnectionInterrupted, ControlConnectData, ControlPortNumber,
        EncryptionFeaturesEnabled, ListenerCallbacks, LocalAddr, RemoteAddr, StreamConfig,
    },
    enet::{
        ENET_EVENT_TYPE_CONNECT, ENET_EVENT_TYPE_DISCONNECT, ENET_EVENT_TYPE_NONE,
        ENET_EVENT_TYPE_RECEIVE, ENET_HOST_DEFAULT_MTU, ENET_PACKET_FLAG_RELIABLE,
        ENET_PACKET_FLAG_UNSEQUENCED, ENET_PEER_PACKET_LOSS_SCALE, ENET_PEER_STATE_CONNECTED,
        ENET_PROTOCOL_COMMAND_DISCONNECT, ENET_PROTOCOL_COMMAND_MASK,
        ENET_PROTOCOL_HEADER_FLAG_MASK, ENET_PROTOCOL_HEADER_FLAG_SENT_TIME,
        ENET_PROTOCOL_HEADER_SESSION_MASK, ENET_PROTOCOL_HEADER_SESSION_SHIFT,
        ENET_SOCKET_WAIT_RECEIVE, ENET_SOCKOPT_QOS, ENetAddress, ENetEvent, ENetHost,
        ENetOutgoingCommand, ENetPacket, ENetPeer, enet_address_equal, enet_address_set_address,
        enet_address_set_port, enet_host_connect, enet_host_create, enet_host_destroy,
        enet_host_flush, enet_host_service, enet_packet_create, enet_packet_destroy,
        enet_peer_disconnect_now, enet_peer_reset, enet_peer_send, enet_peer_timeout,
        enet_socket_set_option, enet_socket_wait, get_enet_time_difference, is_enet_time_less,
    },
    limelight::{
        CONN_STATUS_OKAY, CONN_STATUS_POOR, DS_EFFECT_PAYLOAD_SIZE, HostCursor,
        ML_ERROR_FRAME_CONVERSION, ML_ERROR_GRACEFUL_TERMINATION, ML_ERROR_PROTECTED_CONTENT,
        ML_ERROR_UNEXPECTED_EARLY_TERMINATION, SsHdrChromaticity, SsHdrMetadata,
    },
    limelight_internal::{
        CTRL_CHANNEL_COUNT, CTRL_CHANNEL_GENERIC, CTRL_CHANNEL_SERVERCTL, CTRL_CHANNEL_URGENT,
        SS_ENC_CONTROL_V2, is_app_version_at_least, is_before32, is_sunshine,
    },
    linked_blocking_queue::{
        LBQ_SUCCESS, LbqDestroyLinkedBlockingQueue, LbqFlushQueueItems, LbqGetItemCount,
        LbqInitializeLinkedBlockingQueue, LbqOfferQueueItem, LbqPeekQueueElement,
        LbqPollQueueElement, LbqSignalQueueDrain, LbqSignalQueueShutdown, LbqWaitForQueueElement,
        LinkedBlockingQueue, LinkedBlockingQueueEntry,
    },
    misc::{gracefullyDisconnectEnetPeer, isReferenceFrameInvalidationEnabled, serviceEnetHost},
    platform::{PltGetMillis, limelog},
    platform_crypto::{
        ALGORITHM_AES_GCM, CIPHER_FLAG_NO_REPLAY_CHECK, CryptoContext, PltCreateCryptoContext,
    },
    platform_sockets::{
        INVALID_SOCKET, Socket, closeSocket, connectTcpSocket, enableNoDelay,
        get_last_socket_error, get_last_socket_fail, shutdownTcpSocket,
    },
    platform_threads::{
        PltClearEvent, PltCloseEvent, PltCreateEvent, PltCreateThread, PltEvent,
        PltInterruptThread, PltIsThreadInterrupted, PltJoinThread, PltSetEvent, PltSleepMs,
        PltSleepMsInterruptible, PltThread, PltWaitForEvent,
    },
    video::{SS_FRAME_FEC_PTYPE, SS_LTR_FRAME_ACK_PTYPE, SsFrameFecStatus},
};

const AES_GCM_TAG_LENGTH: usize = 16;

const CONN_STATUS_SAMPLE_PERIOD: u64 = 3000;

struct ControlProtocol {
    // Also the IDR frame request on generations that support one
    start_a: u16,
    start_b: u16,
    start_b_payload: &'static [u8],
    invalidate_reference_frames: u16,
    loss_stats: u16,
    input_data: u16,
    rumble_data: Option<u16>,
    termination: Option<u16>,
    hdr_info: Option<u16>,
    rumble_trigger_data: Option<u16>,
    set_motion_event: Option<u16>,
    set_rgb_led: Option<u16>,
    ds_adaptive_triggers: Option<u16>,
    exec_server_cmd: Option<u16>,
    supports_idr_frame_request: bool,
}

#[derive(Clone, Copy)]
enum ReferenceFrameControl {
    Invalidate { start_frame: u32, end_frame: u32 },
    AcknowledgeLtr(u32),
}

#[derive(Clone, Copy)]
enum AsyncCallback {
    Rumble {
        controller_number: u16,
        low_freq_rumble: u16,
        high_freq_rumble: u16,
    },
    RumbleTriggers {
        controller_number: u16,
        left_trigger_motor: u16,
        right_trigger_motor: u16,
    },
    SetMotionEventState {
        controller_number: u16,
        report_rate_hz: u16,
        motion_type: u8,
    },
    SetControllerLed {
        controller_number: u16,
        r: u8,
        g: u8,
        b: u8,
    },
    HdrMode,
    SetAdaptiveTriggers {
        controller_number: u16,
        event_flags: u8,
        type_left: u8,
        type_right: u8,
        left: [u8; DS_EFFECT_PAYLOAD_SIZE],
        right: [u8; DS_EFFECT_PAYLOAD_SIZE],
    },
}

impl AsyncCallback {
    fn is_batchable_with(&self, next: &AsyncCallback) -> bool {
        use AsyncCallback::*;
        match (self, next) {
            (
                Rumble {
                    controller_number: a,
                    ..
                },
                Rumble {
                    controller_number: b,
                    ..
                },
            )
            | (
                RumbleTriggers {
                    controller_number: a,
                    ..
                },
                RumbleTriggers {
                    controller_number: b,
                    ..
                },
            )
            | (
                SetControllerLed {
                    controller_number: a,
                    ..
                },
                SetControllerLed {
                    controller_number: b,
                    ..
                },
            ) => a == b,
            (HdrMode, HdrMode) => true,
            _ => false,
        }
    }
}

#[repr(C)]
struct QueueItem<T> {
    value: T,
    entry: LinkedBlockingQueueEntry,
}

struct EnetSender {
    sequence_number: u32,
    crypto: Option<CryptoContext>,
}

struct FrameStats {
    interval_good_frame_count: c_int,
    interval_total_frame_count: c_int,
    interval_start_time_ms: u64,
    last_interval_loss_percentage: c_int,
    last_connection_status_update: c_int,
    first_frame_time_ms: u64,
}

struct Reader<'a> {
    data: &'a [u8],
    position: usize,
}

impl Reader<'_> {
    fn read<const N: usize>(&mut self) -> Option<[u8; N]> {
        let bytes = self.data.get(self.position..self.position + N)?;
        self.position += N;
        bytes.try_into().ok()
    }

    fn read_u8(&mut self) -> Option<u8> {
        self.read().map(u8::from_le_bytes)
    }

    fn read_u16(&mut self) -> Option<u16> {
        self.read().map(u16::from_le_bytes)
    }
}

static mut CTL_SOCK: Socket = INVALID_SOCKET;
static CLIENT: AtomicPtr<ENetHost> = AtomicPtr::new(ptr::null_mut());
static PEER: AtomicPtr<ENetPeer> = AtomicPtr::new(ptr::null_mut());
// Serializes all ENet calls, the sequence number and the cipher used for outgoing messages
static ENET: Mutex<EnetSender> = Mutex::new(EnetSender {
    sequence_number: 0,
    crypto: None,
});

static mut LOSS_STATS_THREAD: PltThread = unsafe { mem::zeroed() };
static mut INVALIDATE_REF_FRAMES_THREAD: PltThread = unsafe { mem::zeroed() };
static mut REQUEST_IDR_FRAME_THREAD: PltThread = unsafe { mem::zeroed() };
static mut CONTROL_RECEIVE_THREAD: PltThread = unsafe { mem::zeroed() };
static mut ASYNC_CALLBACK_THREAD: PltThread = unsafe { mem::zeroed() };

static LAST_GOOD_FRAME: AtomicU32 = AtomicU32::new(0);
static LAST_SEEN_FRAME: AtomicU32 = AtomicU32::new(0);
static STOPPING: AtomicBool = AtomicBool::new(false);
static DISCONNECT_PENDING: AtomicBool = AtomicBool::new(false);
static HDR_ENABLED: AtomicBool = AtomicBool::new(false);
static HDR_METADATA: Mutex<SsHdrMetadata> = Mutex::new(unsafe { mem::zeroed() });
static FRAME_STATS: Mutex<FrameStats> = Mutex::new(FrameStats {
    interval_good_frame_count: 0,
    interval_total_frame_count: 0,
    interval_start_time_ms: 0,
    last_interval_loss_percentage: 0,
    last_connection_status_update: CONN_STATUS_OKAY,
    first_frame_time_ms: 0,
});

static LAST_ENET_RTT: AtomicU32 = AtomicU32::new(0);
static LAST_ENET_RTT_VARIANCE: AtomicU32 = AtomicU32::new(0);

static mut REFERENCE_FRAME_CONTROL_QUEUE: LinkedBlockingQueue = unsafe { mem::zeroed() };
static mut FRAME_FEC_STATUS_QUEUE: LinkedBlockingQueue = unsafe { mem::zeroed() };
static mut ASYNC_CALLBACK_QUEUE: LinkedBlockingQueue = unsafe { mem::zeroed() };
static mut IDR_FRAME_REQUIRED_EVENT: PltEvent = unsafe { mem::zeroed() };

fn get_server_generation() -> c_int {
    unsafe { AppVersionQuad[0] }
}

fn is_control_stream_encrypted() -> bool {
    is_app_version_at_least(7, 1, 431)
}

fn get_control_protocol() -> &'static ControlProtocol {
    match get_server_generation() {
        3 => &ControlProtocol {
            start_a: 0x1407,
            start_b: 0x1410,
            start_b_payload: &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xa, 0, 0, 0],
            invalidate_reference_frames: 0x1404,
            loss_stats: 0x140c,
            input_data: 0xffff,
            rumble_data: None,
            termination: None,
            hdr_info: None,
            rumble_trigger_data: None,
            set_motion_event: None,
            set_rgb_led: None,
            ds_adaptive_triggers: None,
            exec_server_cmd: None,
            supports_idr_frame_request: true,
        },
        4 => &ControlProtocol {
            start_a: 0x0606,
            start_b: 0x0609,
            start_b_payload: &[0],
            invalidate_reference_frames: 0x0604,
            loss_stats: 0x060a,
            input_data: 0xffff,
            rumble_data: None,
            termination: None,
            hdr_info: None,
            rumble_trigger_data: None,
            set_motion_event: None,
            set_rgb_led: None,
            ds_adaptive_triggers: None,
            exec_server_cmd: None,
            supports_idr_frame_request: true,
        },
        5 => &ControlProtocol {
            start_a: 0x0305,
            start_b: 0x0307,
            start_b_payload: &[0],
            invalidate_reference_frames: 0x0301,
            loss_stats: 0x0201,
            input_data: 0x0207,
            rumble_data: None,
            termination: None,
            hdr_info: None,
            rumble_trigger_data: None,
            set_motion_event: None,
            set_rgb_led: None,
            ds_adaptive_triggers: None,
            exec_server_cmd: None,
            supports_idr_frame_request: false,
        },
        _ if is_control_stream_encrypted() => &ControlProtocol {
            start_a: 0x0302,
            start_b: 0x0307,
            start_b_payload: &[0],
            invalidate_reference_frames: 0x0301,
            loss_stats: 0x0201,
            input_data: 0x0206,
            rumble_data: Some(0x010b),
            termination: Some(0x0109),
            hdr_info: Some(0x010e),
            rumble_trigger_data: Some(0x5500),
            set_motion_event: Some(0x5501),
            set_rgb_led: Some(0x5502),
            ds_adaptive_triggers: Some(0x5503),
            exec_server_cmd: Some(0x3000),
            supports_idr_frame_request: true,
        },
        _ => &ControlProtocol {
            start_a: 0x0305,
            start_b: 0x0307,
            start_b_payload: &[0],
            invalidate_reference_frames: 0x0301,
            loss_stats: 0x0201,
            input_data: 0x0206,
            rumble_data: Some(0x010b),
            termination: Some(0x0100),
            hdr_info: Some(0x010e),
            rumble_trigger_data: None,
            set_motion_event: None,
            set_rgb_led: None,
            ds_adaptive_triggers: None,
            exec_server_cmd: None,
            supports_idr_frame_request: false,
        },
    }
}

fn lock_enet() -> MutexGuard<'static, EnetSender> {
    ENET.lock().unwrap()
}

fn terminate_connection(error_code: c_int) {
    if let Some(connection_terminated) = unsafe { ListenerCallbacks.connection_terminated } {
        unsafe { connection_terminated(error_code) };
    }
}

fn offer_queue_item<T>(queue: *mut LinkedBlockingQueue, value: T) -> c_int {
    let item = Box::into_raw(Box::new(QueueItem {
        value,
        entry: unsafe { mem::zeroed() },
    }));
    let err = unsafe { LbqOfferQueueItem(queue, item.cast(), &raw mut (*item).entry) };
    if err != LBQ_SUCCESS {
        drop(unsafe { Box::from_raw(item) });
    }
    err
}

fn take_queue_item<T>(
    take: unsafe extern "C" fn(*mut LinkedBlockingQueue, *mut *mut c_void) -> c_int,
    queue: *mut LinkedBlockingQueue,
) -> Option<T> {
    let mut item: *mut QueueItem<T> = ptr::null_mut();
    (unsafe { take(queue, (&raw mut item).cast()) } == LBQ_SUCCESS)
        .then(|| unsafe { Box::from_raw(item) }.value)
}

fn free_queue_items<T>(mut entry: *mut LinkedBlockingQueueEntry) {
    while !entry.is_null() {
        let item = unsafe { Box::from_raw((*entry).data.cast::<QueueItem<T>>()) };
        entry = item.entry.flink;
    }
}

fn get_iv(sequence_number: u32, origin: u8) -> ([u8; 16], usize) {
    let mut iv = [0; 16];
    if unsafe { EncryptionFeaturesEnabled } & SS_ENC_CONTROL_V2 != 0 {
        iv[..4].copy_from_slice(&sequence_number.to_le_bytes());

        // Set high bytes to something unique to ensure no IV collisions
        iv[10] = origin;
        iv[11] = b'C';

        (iv, 12)
    } else {
        // This is a truncating cast, but it's what Nvidia does, so we have to mimic it.
        // Nvidia's old style encryption uses a 16-byte IV.
        iv[0] = sequence_number as u8;
        (iv, 16)
    }
}

fn get_remote_input_aes_key() -> [u8; 16] {
    unsafe { StreamConfig.remote_input_aes_key }.map(|byte| byte as u8)
}

fn decrypt_control_message(
    crypto: &mut CryptoContext,
    channel_id: u8,
    data: &[u8],
    jumbo: bool,
) -> Option<Vec<u8>> {
    let (header_length, length) = if jumbo {
        (
            10,
            u32::from_le_bytes(data[2..6].try_into().unwrap()) as usize,
        )
    } else {
        (
            8,
            u16::from_le_bytes(data[2..4].try_into().unwrap()) as usize,
        )
    };
    let sequence_number =
        u32::from_le_bytes(data[header_length - 4..header_length].try_into().unwrap());

    // Make sure the host isn't lying to us about the packet length
    let expected_length = length.saturating_add(header_length - 4);
    debug_assert!(data.len() == expected_length);
    if data.len() < expected_length {
        if jumbo {
            limelog!(
                c"Length exceeds packet boundary (needed %zu, got %d)\n",
                expected_length,
                data.len() as c_int
            );
        } else {
            limelog!(
                c"Length exceeds packet boundary (needed %d, got %d)\n",
                expected_length as c_int,
                data.len() as c_int
            );
        }
        return None;
    }

    // Check length first so we don't underflow
    if length < 4 + AES_GCM_TAG_LENGTH + if jumbo { 2 } else { 4 } {
        if jumbo {
            limelog!(
                c"Received runt jumbo packet (%u). Unable to decrypt.\n",
                length as c_uint
            );
        } else {
            limelog!(
                c"Received runt packet (%d). Unable to decrypt.\n",
                length as c_int
            );
        }
        return None;
    }

    let (iv, iv_length) = get_iv(sequence_number, b'H');
    let cipher_flags = if iv_length == 12 {
        0
    } else {
        CIPHER_FLAG_NO_REPLAY_CHECK
    };
    let tag_end = header_length + AES_GCM_TAG_LENGTH;
    let mut plaintext_length = 0;
    if !crypto.decrypt_message(
        ALGORITHM_AES_GCM,
        cipher_flags,
        channel_id,
        sequence_number,
        &get_remote_input_aes_key(),
        &iv[..iv_length],
        &data[header_length..tag_end],
        &data[tag_end..tag_end + length - 4 - AES_GCM_TAG_LENGTH],
        &mut plaintext_length,
    ) {
        return None;
    }

    let mut message = mem::take(&mut crypto.output);
    if !jumbo {
        // In-place V2 to V1 header conversion: eliminate the new length field in V2
        message.drain(2..4);
    }
    Some(message)
}

unsafe extern "C" fn mark_enet_packet_freed(packet: *mut ENetPacket) {
    let packet_freed = unsafe { (*packet).user_data.cast::<AtomicBool>() };
    if !packet_freed.is_null() {
        unsafe { (*packet_freed).store(true, Ordering::Relaxed) };
    }
}

// Must be called with the ENet mutex held
fn is_packet_sent_waiting_for_ack(peer: *mut ENetPeer, packet: *mut ENetPacket) -> bool {
    unsafe {
        let end = &raw mut (*peer).sent_reliable_commands.sentinel;
        let mut command = (*end).next;
        while command != end {
            if (*command.cast::<ENetOutgoingCommand>()).packet == packet {
                return true;
            }
            command = (*command).next;
        }
    }
    false
}

fn send_message_enet(
    packet_type: u16,
    payload: &[u8],
    mut channel_id: u8,
    mut flags: u32,
    more_data: bool,
) -> bool {
    debug_assert!(get_server_generation() >= 5);

    // Only send reliable packets to GFE
    if !is_sunshine() {
        flags = ENET_PACKET_FLAG_RELIABLE;
    }

    let (enet_packet, mut enet) = if is_control_stream_encrypted() {
        let jumbo = if 4 + AES_GCM_TAG_LENGTH + 4 + payload.len() <= 0xFFFF {
            false
        } else if is_sunshine() && unsafe { EncryptionFeaturesEnabled } & SS_ENC_CONTROL_V2 != 0 {
            true
        } else {
            limelog!(c"Needed a jumbo message to a legacy server!\n");
            return false;
        };
        let (header_length, plaintext_header_length) = if jumbo { (10, 2) } else { (8, 4) };
        let sealed_length = AES_GCM_TAG_LENGTH + plaintext_header_length + payload.len();

        let enet_packet =
            unsafe { enet_packet_create(ptr::null(), header_length + sealed_length, flags) };
        if enet_packet.is_null() {
            return false;
        }

        let mut enet = lock_enet();
        let sequence_number = enet.sequence_number;
        enet.sequence_number = sequence_number.wrapping_add(1);

        let mut plaintext = Vec::with_capacity(plaintext_header_length + payload.len());
        plaintext.extend_from_slice(&packet_type.to_le_bytes());
        if !jumbo {
            plaintext.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        }
        plaintext.extend_from_slice(payload);

        let data =
            unsafe { slice::from_raw_parts_mut((*enet_packet).data, (*enet_packet).data_length) };
        let (header, sealed) = data.split_at_mut(header_length);
        let (tag, ciphertext) = sealed.split_at_mut(AES_GCM_TAG_LENGTH);
        if jumbo {
            header[..2].copy_from_slice(&2u16.to_le_bytes());
            header[2..6].copy_from_slice(&((4 + sealed_length) as u32).to_le_bytes());
        } else {
            header[..2].copy_from_slice(&1u16.to_le_bytes());
            header[2..4].copy_from_slice(&((4 + sealed_length) as u16).to_le_bytes());
        }
        header[header_length - 4..].copy_from_slice(&sequence_number.to_le_bytes());

        let (iv, iv_length) = get_iv(sequence_number, b'C');
        let crypto = enet.crypto.get_or_insert_default();
        let mut encrypted_length = 0;
        if !crypto.encrypt_message(
            ALGORITHM_AES_GCM,
            0,
            &get_remote_input_aes_key(),
            &iv[..iv_length],
            tag,
            &plaintext,
            &mut encrypted_length,
        ) {
            limelog!(c"Failed to encrypt control stream message\n");
            unsafe { enet_packet_destroy(enet_packet) };
            return false;
        }
        ciphertext.copy_from_slice(&crypto.output);

        (enet_packet, enet)
    } else {
        let enet_packet = unsafe { enet_packet_create(ptr::null(), 2 + payload.len(), flags) };
        if enet_packet.is_null() {
            return false;
        }

        let data =
            unsafe { slice::from_raw_parts_mut((*enet_packet).data, (*enet_packet).data_length) };
        data[..2].copy_from_slice(&packet_type.to_le_bytes());
        data[2..].copy_from_slice(payload);

        (enet_packet, lock_enet())
    };

    // Freeing can only happen when the packet is acked or send fails
    let packet_freed = AtomicBool::new(false);
    unsafe {
        (*enet_packet).user_data = ptr::from_ref(&packet_freed).cast_mut().cast();
        (*enet_packet).free_callback = Some(mark_enet_packet_freed);
    }

    let client = CLIENT.load(Ordering::Relaxed);
    let peer = PEER.load(Ordering::Relaxed);

    // Always use channel 0 for GFE and if the requested channel exceeds
    // the peer's supported channel count.
    if !is_sunshine() || channel_id as usize >= unsafe { (*peer).channel_count } {
        channel_id = 0;
    }

    let mut err = unsafe { enet_peer_send(peer, channel_id, enet_packet) };
    let packet_queued = err == 0;

    if !more_data && packet_queued {
        err = unsafe { enet_host_service(client, ptr::null_mut(), 0) };

        // Wait until the packet is actually sent to provide backpressure on senders
        // sending small packets (like the input thread sending mouse/keyboard/gamepad data)
        if payload.len() < ENET_HOST_DEFAULT_MTU - 128 && flags & ENET_PACKET_FLAG_RELIABLE != 0 {
            let is_send_pending = || {
                (unsafe { (*peer).state }) == ENET_PEER_STATE_CONNECTED
                    && !packet_freed.load(Ordering::Relaxed)
                    && !is_packet_sent_waiting_for_ack(peer, enet_packet)
            };

            // Don't wait longer than 10 milliseconds to avoid blocking callers for too long
            let mut attempts = 0;
            while err >= 0 && attempts < 10 {
                if !is_send_pending() {
                    break;
                }

                drop(enet);
                unsafe { PltSleepMs(1) };
                enet = lock_enet();

                err = unsafe { enet_host_service(client, ptr::null_mut(), 0) };
                attempts += 1;
            }

            if err >= 0 && is_send_pending() {
                limelog!(
                    c"Control message took over 10 ms to send (net latency: %u ms | packet loss: %f%%)\n",
                    (*peer).round_trip_time,
                    ((*peer).packet_loss as f32 / ENET_PEER_PACKET_LOSS_SCALE as f32) as f64
                );
            }
        }
    }

    if !packet_freed.load(Ordering::Relaxed) {
        unsafe {
            (*enet_packet).user_data = ptr::null_mut();
            (*enet_packet).free_callback = None;
        }
    }

    drop(enet);

    if err < 0 {
        limelog!(c"Failed to send ENet control packet\n");
        if !packet_queued {
            unsafe { enet_packet_destroy(enet_packet) };
        }
        return false;
    }

    true
}

fn receive_tcp(buffer: &mut [u8]) -> isize {
    #[cfg(not(windows))]
    unsafe {
        libc::recv(CTL_SOCK, buffer.as_mut_ptr().cast(), buffer.len(), 0)
    }
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::Networking::WinSock::recv(
            CTL_SOCK,
            buffer.as_mut_ptr(),
            buffer.len() as c_int,
            0,
        ) as isize
    }
}

fn discard_nvctl_packet_tcp() -> bool {
    let mut header = [0u8; 4];
    if receive_tcp(&mut header) != header.len() as isize {
        return false;
    }

    let mut payload = vec![0u8; u16::from_le_bytes([header[2], header[3]]) as usize];
    payload.is_empty() || receive_tcp(&mut payload) == payload.len() as isize
}

fn send_message_tcp(packet_type: u16, payload: &[u8]) -> bool {
    debug_assert!(get_server_generation() < 5);

    let mut packet = Vec::with_capacity(4 + payload.len());
    packet.extend_from_slice(&packet_type.to_le_bytes());
    packet.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    packet.extend_from_slice(payload);

    #[cfg(not(windows))]
    let sent = unsafe { libc::send(CTL_SOCK, packet.as_ptr().cast(), packet.len(), 0) };
    #[cfg(windows)]
    let sent = unsafe {
        windows_sys::Win32::Networking::WinSock::send(
            CTL_SOCK,
            packet.as_ptr(),
            packet.len() as c_int,
            0,
        ) as isize
    };
    sent == packet.len() as isize
}

fn send_message_and_forget(
    packet_type: u16,
    payload: &[u8],
    channel_id: u8,
    flags: u32,
    more_data: bool,
) -> bool {
    if get_server_generation() >= 5 {
        send_message_enet(packet_type, payload, channel_id, flags, more_data)
    } else {
        send_message_tcp(packet_type, payload)
    }
}

fn send_message_and_discard_reply(
    packet_type: u16,
    payload: &[u8],
    channel_id: u8,
    flags: u32,
    more_data: bool,
) -> bool {
    if get_server_generation() >= 5 {
        send_message_enet(packet_type, payload, channel_id, flags, more_data)
    } else {
        send_message_tcp(packet_type, payload) && discard_nvctl_packet_tcp()
    }
}

// This intercept function drops disconnect events to allow us to process
// pending receives first. It works around what appears to be a bug in ENet
// where pending disconnects can cause loss of unprocessed received data.
unsafe extern "C" fn ignore_disconnect_intercept(
    host: *mut ENetHost,
    event: *mut ENetEvent,
) -> c_int {
    let host = unsafe { &mut *host };
    // sizeof(ENetProtocolCommandHeader)
    if host.received_data_length < 4 {
        return 0;
    }

    let received_data =
        unsafe { slice::from_raw_parts(host.received_data, host.received_data_length) };
    let peer_id = u16::from_be_bytes([received_data[0], received_data[1]]);
    let mut header_length = if peer_id & ENET_PROTOCOL_HEADER_FLAG_SENT_TIME != 0 {
        4
    } else {
        2
    };

    // ENet appends the checksum after the optional sentTime field.
    if host.checksum.is_some() {
        header_length += 4;
    }

    // A disconnect datagram contains exactly one disconnect command.
    if received_data.len() != header_length + 8 {
        return 0;
    }

    let session_id =
        (peer_id & ENET_PROTOCOL_HEADER_SESSION_MASK) >> ENET_PROTOCOL_HEADER_SESSION_SHIFT;
    let peer_id = peer_id & !(ENET_PROTOCOL_HEADER_FLAG_MASK | ENET_PROTOCOL_HEADER_SESSION_MASK);

    // This runs before ENet validates the packet at all, so only act on disconnects
    // that are addressed to our peer and come from the address we're talking to.
    // Anything else is left for ENet's own processing.
    let peer = PEER.load(Ordering::Relaxed);
    if peer.is_null()
        || unsafe {
            peer_id != (*peer).incoming_peer_id
                || session_id != (*peer).incoming_session_id as u16
                || enet_address_equal(&mut host.received_peer_address, &raw mut (*peer).address)
                    == 0
        }
    {
        return 0;
    }

    if received_data[header_length] & ENET_PROTOCOL_COMMAND_MASK != ENET_PROTOCOL_COMMAND_DISCONNECT
    {
        return 0;
    }

    limelog!(c"ENet disconnect event pending\n");
    DISCONNECT_PENDING.store(true, Ordering::Relaxed);
    if !event.is_null() {
        unsafe { (*event).event_type = ENET_EVENT_TYPE_NONE };
    }
    1
}

unsafe extern "C" fn async_callback_thread_proc(_context: *mut c_void) {
    let queue = &raw mut ASYNC_CALLBACK_QUEUE;
    while let Some(mut callback) = take_queue_item::<AsyncCallback>(LbqWaitForQueueElement, queue) {
        loop {
            let mut next: *mut QueueItem<AsyncCallback> = ptr::null_mut();
            if unsafe { LbqPeekQueueElement(queue, (&raw mut next).cast()) } != LBQ_SUCCESS
                || !callback.is_batchable_with(unsafe { &(*next).value })
            {
                break;
            }
            match take_queue_item(LbqPollQueueElement, queue) {
                Some(next) => callback = next,
                None => break,
            }
        }

        let callbacks = unsafe { ListenerCallbacks };
        match &mut callback {
            AsyncCallback::Rumble {
                controller_number,
                low_freq_rumble,
                high_freq_rumble,
            } => {
                if let Some(rumble) = callbacks.rumble {
                    unsafe { rumble(*controller_number, *low_freq_rumble, *high_freq_rumble) };
                }
            }
            AsyncCallback::RumbleTriggers {
                controller_number,
                left_trigger_motor,
                right_trigger_motor,
            } => {
                if let Some(rumble_triggers) = callbacks.rumble_triggers {
                    unsafe {
                        rumble_triggers(
                            *controller_number,
                            *left_trigger_motor,
                            *right_trigger_motor,
                        )
                    };
                }
            }
            AsyncCallback::SetControllerLed {
                controller_number,
                r,
                g,
                b,
            } => {
                if let Some(set_controller_led) = callbacks.set_controller_led {
                    unsafe { set_controller_led(*controller_number, *r, *g, *b) };
                }
            }
            AsyncCallback::HdrMode => {
                if let Some(set_hdr_mode) = callbacks.set_hdr_mode {
                    unsafe { set_hdr_mode(LiGetCurrentHostDisplayHdrMode()) };
                }
            }
            AsyncCallback::SetMotionEventState {
                controller_number,
                report_rate_hz,
                motion_type,
            } => {
                if let Some(set_motion_event_state) = callbacks.set_motion_event_state {
                    unsafe {
                        set_motion_event_state(*controller_number, *motion_type, *report_rate_hz)
                    };
                }
            }
            AsyncCallback::SetAdaptiveTriggers {
                controller_number,
                event_flags,
                type_left,
                type_right,
                left,
                right,
            } => {
                if let Some(set_adaptive_triggers) = callbacks.set_adaptive_triggers {
                    unsafe {
                        set_adaptive_triggers(
                            *controller_number,
                            *event_flags,
                            *type_left,
                            *type_right,
                            left.as_mut_ptr(),
                            right.as_mut_ptr(),
                        )
                    };
                }
            }
        }
    }
}

fn parse_async_callback(
    protocol: &ControlProtocol,
    message_type: u16,
    payload: &[u8],
) -> Option<AsyncCallback> {
    let mut reader = Reader {
        data: payload,
        position: 0,
    };
    let message_type = Some(message_type);
    let callback = if message_type == protocol.rumble_data {
        if payload.len() >= 4 {
            reader.position = 4;
        }
        AsyncCallback::Rumble {
            controller_number: reader.read_u16().unwrap_or(0),
            low_freq_rumble: reader.read_u16().unwrap_or(0),
            high_freq_rumble: reader.read_u16().unwrap_or(0),
        }
    } else if message_type == protocol.rumble_trigger_data {
        AsyncCallback::RumbleTriggers {
            controller_number: reader.read_u16().unwrap_or(0),
            left_trigger_motor: reader.read_u16().unwrap_or(0),
            right_trigger_motor: reader.read_u16().unwrap_or(0),
        }
    } else if message_type == protocol.set_motion_event {
        AsyncCallback::SetMotionEventState {
            controller_number: reader.read_u16().unwrap_or(0),
            report_rate_hz: reader.read_u16().unwrap_or(0),
            motion_type: reader.read_u8().unwrap_or(0),
        }
    } else if message_type == protocol.set_rgb_led {
        AsyncCallback::SetControllerLed {
            controller_number: reader.read_u16().unwrap_or(0),
            r: reader.read_u8().unwrap_or(0),
            g: reader.read_u8().unwrap_or(0),
            b: reader.read_u8().unwrap_or(0),
        }
    } else if message_type == protocol.hdr_info {
        AsyncCallback::HdrMode
    } else if message_type == protocol.ds_adaptive_triggers {
        AsyncCallback::SetAdaptiveTriggers {
            controller_number: reader.read_u16().unwrap_or(0),
            event_flags: reader.read_u8().unwrap_or(0),
            type_left: reader.read_u8().unwrap_or(0),
            type_right: reader.read_u8().unwrap_or(0),
            left: reader.read().unwrap_or_default(),
            right: reader.read().unwrap_or_default(),
        }
    } else {
        return None;
    };
    Some(callback)
}

fn update_hdr_state(payload: &[u8]) {
    let mut reader = Reader {
        data: payload,
        position: 0,
    };
    let mut metadata = HDR_METADATA.lock().unwrap();

    let enable = reader.read_u8().unwrap_or(0);
    if is_sunshine() {
        // Sunshine sends HDR metadata in this message too. Fields missing
        // from older servers are zero.
        let mut read_chromaticity = || SsHdrChromaticity {
            x: reader.read_u16().unwrap_or(0),
            y: reader.read_u16().unwrap_or(0),
        };
        let display_primaries = [
            read_chromaticity(),
            read_chromaticity(),
            read_chromaticity(),
        ];
        let white_point = read_chromaticity();
        *metadata = SsHdrMetadata {
            display_primaries,
            white_point,
            max_display_luminance: reader.read_u16().unwrap_or(0),
            min_display_luminance: reader.read_u16().unwrap_or(0),
            max_content_light_level: reader.read_u16().unwrap_or(0),
            max_frame_average_light_level: reader.read_u16().unwrap_or(0),
            max_full_frame_luminance: reader.read_u16().unwrap_or(0),
        };
    }

    HDR_ENABLED.store(enable != 0, Ordering::Release);
}

fn is_valid_haptics_payload(payload: &[u8]) -> bool {
    let read16 = |offset: usize| u16::from_le_bytes([payload[offset], payload[offset + 1]]);
    if payload.len() < 12
        || payload[0] != 1
        || payload[1] != 1
        || read16(2) >= 16
        || read16(10) != 0
    {
        return false;
    }
    let frames = read16(8) as usize;
    frames > 0 && frames <= 240 && payload.len() == 12 + frames * 4
}

fn parse_host_cursor(payload: &[u8]) -> Option<HostCursor> {
    const STATE_SIZE: usize = 20;
    const IMAGE_HEADER_SIZE: usize = 10;

    let mut reader = Reader {
        data: payload,
        position: 0,
    };
    if reader.read_u8()? != 1 {
        return None;
    }
    let flags = reader.read_u8()?;
    let mut cursor = HostCursor {
        visible: flags & 0x01 != 0,
        x: reader.read_u16()?,
        y: reader.read_u16()?,
        display_width: reader.read_u16()?,
        display_height: reader.read_u16()?,
        image_id: reader.read().map(u64::from_le_bytes)?,
        system_cursor: reader.read_u16()?,
        bgra: ptr::null(),
        hot_x: 0,
        hot_y: 0,
        width: 0,
        height: 0,
        scale_shift: 0,
    };
    if flags & 0x02 != 0 {
        cursor.hot_x = reader.read_u16()?;
        cursor.hot_y = reader.read_u16()?;
        cursor.width = reader.read_u16()?;
        cursor.height = reader.read_u16()?;
        cursor.scale_shift = reader.read_u8()?;
        reader.read_u8()?;
        let pixels = cursor.width as usize * cursor.height as usize;
        if pixels == 0
            || pixels > 16000
            || cursor.scale_shift > 8
            || payload.len() != STATE_SIZE + IMAGE_HEADER_SIZE + pixels * 4
        {
            return None;
        }
        cursor.bgra = payload[STATE_SIZE + IMAGE_HEADER_SIZE..].as_ptr();
    } else if payload.len() != STATE_SIZE {
        return None;
    }
    Some(cursor)
}

fn get_termination_error_code(payload: &[u8]) -> c_int {
    let lost_before_first_frame = || {
        if LAST_SEEN_FRAME.load(Ordering::Relaxed) != 0 {
            // Pass error code 0 to notify the client that this was not an error
            ML_ERROR_GRACEFUL_TERMINATION
        } else {
            // We never saw a frame, so this is probably an error that caused
            // NvStreamer to terminate prior to sending any frames.
            ML_ERROR_UNEXPECTED_EARLY_TERMINATION
        }
    };

    if payload.len() >= 4 {
        // This is the extended termination message which contains a full HRESULT
        let error_code = u32::from_be_bytes(payload[..4].try_into().unwrap());
        limelog!(
            c"Server notified termination reason: 0x%08x\n",
            error_code as c_uint
        );

        match error_code {
            // NVST_DISCONN_SERVER_VIDEO_ENCODER_CONVERT_INPUT_FRAME_FAILED
            0x800e9403 => ML_ERROR_FRAME_CONVERSION,
            // NVST_DISCONN_SERVER_VFP_PROTECTED_CONTENT
            0x800e9302 => ML_ERROR_PROTECTED_CONTENT,
            // NVST_DISCONN_SERVER_TERMINATED_CLOSED
            0x80030023 => lost_before_first_frame(),
            _ => error_code as c_int,
        }
    } else {
        // This is the short termination message
        let reason = Reader {
            data: payload,
            position: 0,
        }
        .read_u16()
        .unwrap_or(0);
        limelog!(
            c"Server notified termination reason: 0x%04x\n",
            reason as c_int
        );

        // SERVER_TERMINATED_INTENDED
        if reason == 0x0100 {
            lost_before_first_frame()
        } else {
            reason as c_int
        }
    }
}

fn handle_control_message(message: &[u8]) -> bool {
    let protocol = get_control_protocol();
    let message_type = u16::from_le_bytes([message[0], message[1]]);
    let payload = &message[2..];

    // Process HDR data immediately to update global HDR enabled state and HDR metadata.
    // The actual client callback will be invoked in the async callback thread.
    if Some(message_type) == protocol.hdr_info {
        update_hdr_state(payload);
    }

    // Process client callbacks in a separate thread
    if message_type == 0x5601 {
        let read16 = |offset: usize| u16::from_le_bytes([payload[offset], payload[offset + 1]]);
        if is_valid_haptics_payload(payload)
            && let Some(controller_haptics) = unsafe { ListenerCallbacks.controller_haptics }
        {
            unsafe {
                controller_haptics(
                    read16(2),
                    u32::from_le_bytes(payload[4..8].try_into().unwrap()),
                    payload[12..].as_ptr(),
                    read16(8),
                )
            };
        }
    } else if message_type == 0x5602 {
        if let Some(cursor) = parse_host_cursor(payload)
            && let Some(host_cursor) = unsafe { ListenerCallbacks.host_cursor }
        {
            unsafe { host_cursor(&cursor) };
        }
    } else if let Some(callback) = parse_async_callback(protocol, message_type, payload) {
        let err = offer_queue_item(&raw mut ASYNC_CALLBACK_QUEUE, callback);
        if err != LBQ_SUCCESS {
            limelog!(c"Failed to queue async callback: %d\n", err);
        }
    } else if Some(message_type) == protocol.termination {
        let error_code = get_termination_error_code(payload);

        // We used to wait for a ENET_EVENT_TYPE_DISCONNECT event, but since
        // GFE 3.20.3.63 we don't get one for 10 seconds after we first get
        // this termination message. The termination message should be reliable
        // enough to end the stream now, rather than waiting for an explicit
        // disconnect. The server will also not acknowledge our disconnect
        // message once it sends this message, so we mark the peer as fully
        // disconnected now to avoid delays waiting for an ack that will
        // never arrive.
        {
            let _enet = lock_enet();
            unsafe { enet_peer_disconnect_now(PEER.load(Ordering::Relaxed), 0) };
        }
        terminate_connection(error_code);
        return true;
    }

    false
}

fn read_received_packet(
    decryption: &mut CryptoContext,
    packet: *mut ENetPacket,
    channel_id: u8,
) -> Option<Vec<u8>> {
    let data = unsafe { slice::from_raw_parts((*packet).data, (*packet).data_length) };

    if data.len() < 2 {
        limelog!(
            c"Discarding runt control packet: %d < %d\n",
            data.len() as c_int,
            2 as c_int
        );
        return None;
    }

    if !is_control_stream_encrypted() {
        return Some(data.to_vec());
    }

    // V2 headers can be interpreted as V1 headers for the purpose of examining type,
    // so this check is safe.
    match u16::from_le_bytes([data[0], data[1]]) {
        0x0001 => {
            if data.len() < 8 {
                limelog!(
                    c"Discarding runt encrypted control packet: %d < %d\n",
                    data.len() as c_int,
                    8 as c_int
                );
                return None;
            }
            let message = decrypt_control_message(decryption, channel_id, data, false);
            if message.is_none() {
                limelog!(
                    c"Failed to decrypt control packet of size %d\n",
                    data.len() as c_int
                );
            }
            message
        }
        0x0002 => {
            if data.len() < 10 {
                limelog!(
                    c"Discarding runt jumbo encrypted control packet: %d < %d\n",
                    data.len() as c_int,
                    10 as c_int
                );
                return None;
            }
            let message = decrypt_control_message(decryption, channel_id, data, true);
            if message.is_none() {
                limelog!(
                    c"Failed to decrypt jumbo control packet of size %d\n",
                    data.len() as c_int
                );
            }
            message
        }
        packet_type => {
            debug_assert!(false);
            limelog!(
                c"Discarding unencrypted packet on encrypted control stream: %04x\n",
                packet_type as c_int
            );
            None
        }
    }
}

unsafe extern "C" fn control_receive_thread_proc(_context: *mut c_void) {
    // This is only used for ENet
    if get_server_generation() < 5 {
        return;
    }

    let mut decryption = *unsafe { Box::from_raw(PltCreateCryptoContext(CTRL_CHANNEL_COUNT)) };
    let client = CLIENT.load(Ordering::Relaxed);
    let peer = PEER.load(Ordering::Relaxed);

    while !unsafe { PltIsThreadInterrupted(&raw mut CONTROL_RECEIVE_THREAD) } {
        let mut event: ENetEvent = unsafe { mem::zeroed() };
        let mut wait_time_ms = 0;

        let enet = lock_enet();

        // Poll for new packets and process retransmissions
        let mut err = unsafe { serviceEnetHost(client, &mut event, 0) };

        // Compute the next time we need to wake up to handle
        // the RTO timer or a ping.
        if err == 0 {
            let (peer, service_time) = unsafe { (&*peer, (*client).service_time) };
            wait_time_ms = if is_enet_time_less(peer.next_timeout, service_time) {
                // This can happen when we have no unacked reliable messages
                10
            } else {
                // We add 1 ms just to ensure we're unlikely to undershoot the sleep() and have to
                // do a tiny sleep for another iteration before the timeout is ready to be serviced.
                get_enet_time_difference(peer.next_timeout, service_time) + 1
            };

            // Ensure we don't sleep through a ping
            if peer.last_receive_time != 0 && peer.last_send_time != 0 {
                let time_since_last_comm =
                    get_enet_time_difference(service_time, peer.last_send_time).min(
                        get_enet_time_difference(service_time, peer.last_receive_time),
                    );
                wait_time_ms = if time_since_last_comm >= peer.ping_interval {
                    // Ping is due now for this peer
                    0
                } else {
                    wait_time_ms.min(peer.ping_interval - time_since_last_comm)
                };
            } else {
                wait_time_ms = wait_time_ms.min(peer.ping_interval);
            }
        }

        drop(enet);

        if err == 0 {
            if !DISCONNECT_PENDING.load(Ordering::Relaxed) {
                // No events ready - wait for readability or a local RTO timer to expire
                let mut condition = ENET_SOCKET_WAIT_RECEIVE;
                unsafe { enet_socket_wait((*client).socket, &mut condition, wait_time_ms) };
                continue;
            }

            // Handle a pending disconnect after unsuccessfully polling
            // for new events to handle.
            let enet = lock_enet();
            // Wait 100 ms for pending receives after a disconnect and
            // 1 second for the pending disconnect to be processed after
            // removing the intercept callback.
            let intercepting = unsafe { (*client).intercept.is_some() };
            err = unsafe {
                serviceEnetHost(client, &mut event, if intercepting { 100 } else { 1000 })
            };
            if err == 0 {
                if intercepting {
                    // Now that no pending receive events remain, we can
                    // remove our intercept hook and allow the server's
                    // disconnect to be processed as expected. We will wait
                    // 1 second for this disconnect to be processed before
                    // we tear down the connection anyway.
                    unsafe { (*client).intercept = None };
                    continue;
                }

                // The 1 second timeout has expired with no disconnect event
                // retransmission after the first notification. We can only
                // assume the server died tragically, so go ahead and tear down.
                drop(enet);
                limelog!(c"Disconnect event timeout expired\n");
                terminate_connection(-1);
                return;
            }
        }

        if err < 0 {
            // The error from serviceEnetHost() should be propagated via LastSocketError()
            debug_assert!(err == -1);

            let err = get_last_socket_fail();
            limelog!(c"Control stream connection failed: %d\n", err);
            terminate_connection(err);
            return;
        }

        match event.event_type {
            ENET_EVENT_TYPE_RECEIVE => {
                let message = read_received_packet(&mut decryption, event.packet, event.channel_id);
                unsafe { enet_packet_destroy(event.packet) };
                if let Some(message) = message
                    && handle_control_message(&message)
                {
                    return;
                }
            }
            ENET_EVENT_TYPE_DISCONNECT => {
                limelog!(c"Control stream received unexpected disconnect event\n");
                terminate_connection(-1);
                return;
            }
            _ => {}
        }
    }
}

fn is_loss_stats_thread_interrupted() -> bool {
    unsafe { PltIsThreadInterrupted(&raw mut LOSS_STATS_THREAD) }
}

unsafe extern "C" fn loss_stats_thread_proc(_context: *mut c_void) {
    if is_app_version_at_least(7, 1, 415) {
        // Length of payload, then a timestamp?
        let periodic_ping_payload = [4, 0, 0, 0, 0, 0, 0, 0];

        while !is_loss_stats_thread_interrupted() {
            // For Sunshine servers, send the more detailed per-frame FEC messages
            if is_sunshine() {
                // Sunshine should always use ENet for control messages
                debug_assert!(!PEER.load(Ordering::Relaxed).is_null());

                let queue = &raw mut FRAME_FEC_STATUS_QUEUE;
                while let Some(fec_status) =
                    take_queue_item::<SsFrameFecStatus>(LbqPollQueueElement, queue)
                {
                    let fec_status = unsafe {
                        slice::from_raw_parts(
                            ptr::from_ref(&fec_status).cast::<u8>(),
                            mem::size_of::<SsFrameFecStatus>(),
                        )
                    };
                    // Send as an unreliable packet, since it's not a critical message
                    if !send_message_enet(
                        SS_FRAME_FEC_PTYPE,
                        fec_status,
                        CTRL_CHANNEL_GENERIC,
                        ENET_PACKET_FLAG_UNSEQUENCED,
                        unsafe { LbqGetItemCount(queue) } > 0,
                    ) {
                        limelog!(
                            c"Loss Stats: Sending frame FEC status message failed: %d\n",
                            get_last_socket_error()
                        );
                        terminate_connection(get_last_socket_fail());
                        return;
                    }
                }
            }

            // Send the message (and don't expect a response)
            //
            // NB: We send this periodic message as reliable to ensure the RTT is recomputed
            // regularly. This only happens when an ACK is received to a reliable packet.
            // Since the other traffic on this channel is unsequenced, it doesn't really
            // cause any negative HOL blocking side-effects.
            if !send_message_and_forget(
                0x0200,
                &periodic_ping_payload,
                CTRL_CHANNEL_GENERIC,
                ENET_PACKET_FLAG_RELIABLE,
                false,
            ) {
                limelog!(
                    c"Loss Stats: Transaction failed: %d\n",
                    get_last_socket_error()
                );
                terminate_connection(get_last_socket_fail());
                return;
            }

            unsafe { PltSleepMsInterruptible(&raw mut LOSS_STATS_THREAD, 100) };
        }
    } else {
        // Sunshine should use the newer codepath above
        debug_assert!(!is_sunshine());

        let loss_stats = get_control_protocol().loss_stats;
        while !is_loss_stats_thread_interrupted() {
            let mut payload = [0u8; 32];
            payload[4..8].copy_from_slice(&50u32.to_le_bytes());
            payload[8..12].copy_from_slice(&1000u32.to_le_bytes());
            payload[12..20]
                .copy_from_slice(&(LAST_GOOD_FRAME.load(Ordering::Relaxed) as u64).to_le_bytes());
            payload[28..32].copy_from_slice(&0x14u32.to_le_bytes());

            // Send the message (and don't expect a response)
            if !send_message_and_forget(loss_stats, &payload, CTRL_CHANNEL_GENERIC, 0, false) {
                limelog!(
                    c"Loss Stats: Transaction failed: %d\n",
                    get_last_socket_error()
                );
                terminate_connection(get_last_socket_fail());
                return;
            }

            unsafe { PltSleepMsInterruptible(&raw mut LOSS_STATS_THREAD, 50) };
        }
    }
}

fn request_idr_frame() {
    let protocol = get_control_protocol();
    let sent = if protocol.supports_idr_frame_request {
        send_message_and_discard_reply(
            protocol.start_a,
            &[0, 0],
            CTRL_CHANNEL_URGENT,
            ENET_PACKET_FLAG_RELIABLE,
            false,
        )
    } else {
        // If this server does not have a known IDR frame request
        // message, we'll accomplish the same thing by creating a
        // reference frame invalidation request.
        let last_seen_frame = LAST_SEEN_FRAME.load(Ordering::Relaxed);
        let mut payload = [0u8; 24];
        if last_seen_frame >= 0x20 {
            payload[..8].copy_from_slice(&((last_seen_frame - 0x20) as u64).to_le_bytes());
        }
        payload[8..16].copy_from_slice(&(last_seen_frame as u64).to_le_bytes());
        send_message_and_discard_reply(
            protocol.invalidate_reference_frames,
            &payload,
            CTRL_CHANNEL_URGENT,
            ENET_PACKET_FLAG_RELIABLE,
            false,
        )
    };
    if !sent {
        limelog!(
            c"Request IDR Frame: Transaction failed: %d\n",
            get_last_socket_error()
        );
        terminate_connection(get_last_socket_fail());
        return;
    }

    limelog!(c"IDR frame request sent\n");
}

fn request_invalidate_reference_frames(start_frame: u32, end_frame: u32) {
    debug_assert!(start_frame <= end_frame);
    debug_assert!(isReferenceFrameInvalidationEnabled());

    let mut payload = [0u8; 24];
    payload[..4].copy_from_slice(&start_frame.to_le_bytes());
    payload[8..12].copy_from_slice(&end_frame.to_le_bytes());

    if !send_message_and_discard_reply(
        get_control_protocol().invalidate_reference_frames,
        &payload,
        CTRL_CHANNEL_URGENT,
        ENET_PACKET_FLAG_RELIABLE,
        false,
    ) {
        limelog!(
            c"Request Invalidate Reference Frames: Transaction failed: %d\n",
            get_last_socket_error()
        );
        terminate_connection(get_last_socket_fail());
        return;
    }

    limelog!(
        c"Invalidate reference frame request sent (%d to %d)\n",
        start_frame,
        end_frame
    );
}

fn confirm_long_term_reference_frame(frame_index: u32) {
    debug_assert!(isReferenceFrameInvalidationEnabled());

    let mut payload = [0u8; 8];
    payload[..4].copy_from_slice(&frame_index.to_le_bytes());

    if !send_message_and_forget(
        SS_LTR_FRAME_ACK_PTYPE,
        &payload,
        CTRL_CHANNEL_URGENT,
        ENET_PACKET_FLAG_RELIABLE,
        false,
    ) {
        limelog!(
            c"LTR frame ACK: Transaction failed: %d\n",
            get_last_socket_error()
        );
        terminate_connection(get_last_socket_fail());
    }
}

unsafe extern "C" fn reference_frame_control_thread_proc(_context: *mut c_void) {
    debug_assert!(isReferenceFrameInvalidationEnabled());

    let queue = &raw mut REFERENCE_FRAME_CONTROL_QUEUE;
    while !unsafe { PltIsThreadInterrupted(&raw mut INVALIDATE_REF_FRAMES_THREAD) } {
        // Wait for a reference frame control message or a request to shutdown
        let Some(mut control) = take_queue_item(LbqWaitForQueueElement, queue) else {
            return;
        };

        let mut invalidation: Option<(u32, u32)> = None;
        loop {
            match (control, &mut invalidation) {
                (ReferenceFrameControl::AcknowledgeLtr(frame_index), _) => {
                    confirm_long_term_reference_frame(frame_index)
                }
                (
                    ReferenceFrameControl::Invalidate {
                        start_frame,
                        end_frame,
                    },
                    None,
                ) => invalidation = Some((start_frame, end_frame)),
                // Aggregate all lost frames into one range
                (ReferenceFrameControl::Invalidate { end_frame, .. }, Some((_, last_frame))) => {
                    debug_assert!(end_frame >= *last_frame);
                    *last_frame = end_frame;
                }
            }

            match take_queue_item(LbqPollQueueElement, queue) {
                Some(next) => control = next,
                None => break,
            }
        }

        if let Some((start_frame, end_frame)) = invalidation {
            request_invalidate_reference_frames(start_frame, end_frame);
        }
    }
}

unsafe extern "C" fn request_idr_frame_thread_proc(_context: *mut c_void) {
    while !unsafe { PltIsThreadInterrupted(&raw mut REQUEST_IDR_FRAME_THREAD) } {
        unsafe {
            PltWaitForEvent(&raw mut IDR_FRAME_REQUIRED_EVENT);
            PltClearEvent(&raw mut IDR_FRAME_REQUIRED_EVENT);
        }

        if STOPPING.load(Ordering::Relaxed) {
            return;
        }

        // Any pending RFI requests and LTR frame ACK messages are now redundant
        free_queue_items::<ReferenceFrameControl>(unsafe {
            LbqFlushQueueItems(&raw mut REFERENCE_FRAME_CONTROL_QUEUE)
        });

        request_idr_frame();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn initializeControlStream() -> c_int {
    STOPPING.store(false, Ordering::Relaxed);
    unsafe {
        PltCreateEvent(&raw mut IDR_FRAME_REQUIRED_EVENT);
        LbqInitializeLinkedBlockingQueue(&raw mut REFERENCE_FRAME_CONTROL_QUEUE, 20);
        // Limits number of frame status reports per periodic ping interval
        LbqInitializeLinkedBlockingQueue(&raw mut FRAME_FEC_STATUS_QUEUE, 8);
        LbqInitializeLinkedBlockingQueue(&raw mut ASYNC_CALLBACK_QUEUE, 30);
    }

    LAST_ENET_RTT.store(0, Ordering::Relaxed);
    LAST_ENET_RTT_VARIANCE.store(0, Ordering::Relaxed);

    LAST_GOOD_FRAME.store(0, Ordering::Relaxed);
    LAST_SEEN_FRAME.store(0, Ordering::Relaxed);
    DISCONNECT_PENDING.store(false, Ordering::Relaxed);
    *FRAME_STATS.lock().unwrap() = FrameStats {
        interval_good_frame_count: 0,
        interval_total_frame_count: 0,
        interval_start_time_ms: 0,
        last_interval_loss_percentage: 0,
        last_connection_status_update: CONN_STATUS_OKAY,
        first_frame_time_ms: 0,
    };
    *lock_enet() = EnetSender {
        sequence_number: 0,
        crypto: Some(CryptoContext::default()),
    };
    HDR_ENABLED.store(false, Ordering::Relaxed);
    *HDR_METADATA.lock().unwrap() = unsafe { mem::zeroed() };

    0
}

#[unsafe(no_mangle)]
pub extern "C" fn destroyControlStream() {
    debug_assert!(STOPPING.load(Ordering::Relaxed));
    lock_enet().crypto = None;
    unsafe {
        PltCloseEvent(&raw mut IDR_FRAME_REQUIRED_EVENT);
        free_queue_items::<ReferenceFrameControl>(LbqDestroyLinkedBlockingQueue(
            &raw mut REFERENCE_FRAME_CONTROL_QUEUE,
        ));
        free_queue_items::<SsFrameFecStatus>(LbqDestroyLinkedBlockingQueue(
            &raw mut FRAME_FEC_STATUS_QUEUE,
        ));
        free_queue_items::<AsyncCallback>(LbqDestroyLinkedBlockingQueue(
            &raw mut ASYNC_CALLBACK_QUEUE,
        ));
    }
}

fn queue_frame_invalidation_tuple(start_frame: u32, end_frame: u32) {
    debug_assert!(start_frame <= end_frame);

    if !isReferenceFrameInvalidationEnabled() {
        LiRequestIdrFrame();
        return;
    }

    let err = offer_queue_item(
        &raw mut REFERENCE_FRAME_CONTROL_QUEUE,
        ReferenceFrameControl::Invalidate {
            start_frame,
            end_frame,
        },
    );
    if err != LBQ_SUCCESS {
        limelog!(c"Failed to queue RFI range: %d\n", err);
        LiRequestIdrFrame();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn LiRequestIdrFrame() {
    // Any reference frame invalidation requests should be dropped now.
    // We require a full IDR frame to recover.
    free_queue_items::<ReferenceFrameControl>(unsafe {
        LbqFlushQueueItems(&raw mut REFERENCE_FRAME_CONTROL_QUEUE)
    });

    unsafe { PltSetEvent(&raw mut IDR_FRAME_REQUIRED_EVENT) };
}

#[unsafe(no_mangle)]
pub extern "C" fn connectionDetectedFrameLoss(start_frame: u32, end_frame: u32) {
    queue_frame_invalidation_tuple(start_frame, end_frame);
}

#[unsafe(no_mangle)]
pub extern "C" fn connectionReceivedCompleteFrame(frame_index: u32, frame_is_ltr: bool) {
    LAST_GOOD_FRAME.store(frame_index, Ordering::Relaxed);
    FRAME_STATS.lock().unwrap().interval_good_frame_count += 1;

    if frame_is_ltr && is_sunshine() && isReferenceFrameInvalidationEnabled() {
        let err = offer_queue_item(
            &raw mut REFERENCE_FRAME_CONTROL_QUEUE,
            ReferenceFrameControl::AcknowledgeLtr(frame_index),
        );
        if err != LBQ_SUCCESS {
            // This shouldn't happen and indicates that something has gone wrong with the queue
            debug_assert!(false);
            limelog!(c"Couldn't queue LTR ACK: %d\n", err);
            LiRequestIdrFrame();
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn connectionSendFrameFecStatus(fec_status: *mut SsFrameFecStatus) {
    // This is a Sunshine protocol extension
    if !is_sunshine() {
        return;
    }

    // This is best-effort only
    offer_queue_item(&raw mut FRAME_FEC_STATUS_QUEUE, unsafe { *fec_status });
}

#[unsafe(no_mangle)]
pub extern "C" fn connectionSawFrame(frame_index: u32) {
    let mut stats = FRAME_STATS.lock().unwrap();
    let last_seen_frame = LAST_SEEN_FRAME.load(Ordering::Relaxed);
    debug_assert!(!is_before32(frame_index, last_seen_frame));

    let now = unsafe { PltGetMillis() };

    // Suppress connection status warnings for the first sampling period
    // to allow the network and host to settle.
    if last_seen_frame == 0 {
        LAST_SEEN_FRAME.store(frame_index, Ordering::Relaxed);
        stats.first_frame_time_ms = now;
        return;
    } else if now.wrapping_sub(stats.first_frame_time_ms) < CONN_STATUS_SAMPLE_PERIOD {
        LAST_SEEN_FRAME.store(frame_index, Ordering::Relaxed);
        return;
    }

    let mut status_update = None;
    if now.wrapping_sub(stats.interval_start_time_ms) >= CONN_STATUS_SAMPLE_PERIOD {
        if stats.interval_total_frame_count != 0 {
            // Notify the client of connection status changes based on frame loss rate
            let frame_loss_percent = 100
                - stats.interval_good_frame_count.wrapping_mul(100)
                    / stats.interval_total_frame_count;
            // We require 2 consecutive intervals above 15% loss or a single
            // interval above 30% loss to notify of a poor connection.
            if stats.last_connection_status_update != CONN_STATUS_POOR
                && (frame_loss_percent >= 30
                    || (frame_loss_percent >= 15 && stats.last_interval_loss_percentage >= 15))
            {
                status_update = Some(CONN_STATUS_POOR);
            } else if frame_loss_percent <= 5
                && stats.last_connection_status_update != CONN_STATUS_OKAY
            {
                status_update = Some(CONN_STATUS_OKAY);
            }
            if let Some(status) = status_update {
                stats.last_connection_status_update = status;
            }

            stats.last_interval_loss_percentage = frame_loss_percent;
        }

        stats.interval_start_time_ms = now;
        stats.interval_good_frame_count = 0;
        stats.interval_total_frame_count = 0;
    }

    stats.interval_total_frame_count = stats
        .interval_total_frame_count
        .wrapping_add(frame_index.wrapping_sub(last_seen_frame) as c_int);
    LAST_SEEN_FRAME.store(frame_index, Ordering::Relaxed);
    drop(stats);

    if let Some(status) = status_update
        && let Some(connection_status_update) =
            unsafe { ListenerCallbacks.connection_status_update }
    {
        unsafe { connection_status_update(status) };
    }
}

fn close_control_connection() {
    unsafe {
        if CTL_SOCK != INVALID_SOCKET {
            closeSocket(CTL_SOCK);
            CTL_SOCK = INVALID_SOCKET;
        } else {
            enet_peer_disconnect_now(PEER.swap(ptr::null_mut(), Ordering::Relaxed), 0);
            enet_host_destroy(CLIENT.swap(ptr::null_mut(), Ordering::Relaxed));
        }
    }
}

fn abort_start(started_threads: &[*mut PltThread]) {
    unsafe {
        if CTL_SOCK != INVALID_SOCKET {
            shutdownTcpSocket(CTL_SOCK);
        } else {
            ConnectionInterrupted.store(true, Ordering::SeqCst);
        }

        for &thread in started_threads {
            PltInterruptThread(thread);
            PltJoinThread(thread);
        }
    }

    close_control_connection();
}

#[unsafe(no_mangle)]
pub extern "C" fn stopControlStream() -> c_int {
    STOPPING.store(true, Ordering::Relaxed);
    unsafe {
        LbqSignalQueueShutdown(&raw mut REFERENCE_FRAME_CONTROL_QUEUE);
        LbqSignalQueueShutdown(&raw mut FRAME_FEC_STATUS_QUEUE);
        LbqSignalQueueDrain(&raw mut ASYNC_CALLBACK_QUEUE);
        PltSetEvent(&raw mut IDR_FRAME_REQUIRED_EVENT);

        // This must be set to stop in a timely manner
        debug_assert!(ConnectionInterrupted.load(Ordering::SeqCst));

        if CTL_SOCK != INVALID_SOCKET {
            shutdownTcpSocket(CTL_SOCK);
        }

        PltInterruptThread(&raw mut LOSS_STATS_THREAD);
        PltInterruptThread(&raw mut REQUEST_IDR_FRAME_THREAD);
        PltInterruptThread(&raw mut CONTROL_RECEIVE_THREAD);
        PltInterruptThread(&raw mut ASYNC_CALLBACK_THREAD);

        PltJoinThread(&raw mut LOSS_STATS_THREAD);
        PltJoinThread(&raw mut REQUEST_IDR_FRAME_THREAD);
        PltJoinThread(&raw mut CONTROL_RECEIVE_THREAD);
        PltJoinThread(&raw mut ASYNC_CALLBACK_THREAD);

        // We will only have an RFI thread if RFI is enabled
        if isReferenceFrameInvalidationEnabled() {
            PltInterruptThread(&raw mut INVALIDATE_REF_FRAMES_THREAD);
            PltJoinThread(&raw mut INVALIDATE_REF_FRAMES_THREAD);
        }

        let client = CLIENT.load(Ordering::Relaxed);
        let peer = PEER.load(Ordering::Relaxed);
        if !peer.is_null() {
            // Gracefully disconnect to ensure the remote host receives all of our final
            // outbound traffic, including any key up events that might be sent.
            gracefullyDisconnectEnetPeer(client, peer, 2000);
            PEER.store(ptr::null_mut(), Ordering::Relaxed);
        }
        if !client.is_null() {
            enet_host_destroy(client);
            CLIENT.store(ptr::null_mut(), Ordering::Relaxed);
        }

        if CTL_SOCK != INVALID_SOCKET {
            closeSocket(CTL_SOCK);
            CTL_SOCK = INVALID_SOCKET;
        }
    }

    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sendInputPacketOnControlStream(
    data: *mut c_uchar,
    length: c_uint,
    channel_id: u8,
    flags: u32,
    more_data: bool,
) -> c_int {
    debug_assert!(get_server_generation() >= 5);

    let data = unsafe { slice::from_raw_parts(data, length as usize) };
    if send_message_and_forget(
        get_control_protocol().input_data,
        data,
        channel_id,
        flags,
        more_data,
    ) {
        0
    } else {
        -1
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn flushInputOnControlStream() {
    if get_server_generation() >= 5 {
        let _enet = lock_enet();
        unsafe { enet_host_flush(CLIENT.load(Ordering::Relaxed)) };
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn isControlDataInTransit() -> bool {
    let _enet = lock_enet();
    let peer = PEER.load(Ordering::Relaxed);
    !peer.is_null()
        && unsafe {
            (*peer).state == ENET_PEER_STATE_CONNECTED && (*peer).reliable_data_in_transit != 0
        }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiGetEstimatedRttInfo(
    estimated_rtt: *mut u32,
    estimated_rtt_variance: *mut u32,
) -> bool {
    // Opportunistically update the cached RTT stats if nobody is using ENet right now
    if let Ok(_enet) = ENET.try_lock() {
        let peer = PEER.load(Ordering::Relaxed);
        let (rtt, rtt_variance) =
            if !peer.is_null() && unsafe { (*peer).state } == ENET_PEER_STATE_CONNECTED {
                unsafe { ((*peer).round_trip_time, (*peer).round_trip_time_variance) }
            } else {
                (0, 0)
            };
        LAST_ENET_RTT_VARIANCE.store(rtt_variance, Ordering::Relaxed);
        LAST_ENET_RTT.store(rtt, Ordering::Release);
    }

    let last_rtt = LAST_ENET_RTT.load(Ordering::Acquire);
    if last_rtt == 0 {
        return false;
    }

    unsafe {
        if !estimated_rtt.is_null() {
            *estimated_rtt = last_rtt;
        }
        if !estimated_rtt_variance.is_null() {
            *estimated_rtt_variance = LAST_ENET_RTT_VARIANCE.load(Ordering::Relaxed);
        }
    }

    true
}

fn start_enet_connection() -> c_int {
    unsafe {
        debug_assert!(ControlPortNumber != 0);

        let mut local_address: ENetAddress = mem::zeroed();
        enet_address_set_address(&mut local_address, &raw mut LocalAddr, AddrLen);
        enet_address_set_port(&mut local_address, 0);

        let mut remote_address: ENetAddress = mem::zeroed();
        enet_address_set_address(&mut remote_address, &raw mut RemoteAddr, AddrLen);
        enet_address_set_port(&mut remote_address, ControlPortNumber);

        let client = enet_host_create(
            RemoteAddr.ss_family as c_int,
            if LocalAddr.ss_family != 0 {
                &local_address
            } else {
                ptr::null()
            },
            1,
            CTRL_CHANNEL_COUNT as usize,
            0,
            0,
        );
        if client.is_null() {
            STOPPING.store(true, Ordering::Relaxed);
            return -1;
        }
        CLIENT.store(client, Ordering::Relaxed);

        (*client).intercept = Some(ignore_disconnect_intercept);

        // Enable high priority QoS marking on control stream traffic
        //
        // NB: It is important to do this before connecting because there's logic in the connect
        // retransmission code to detect QoS-intolerant routes and disable QoS marking for those.
        enet_socket_set_option((*client).socket, ENET_SOCKOPT_QOS, 1);

        let peer = enet_host_connect(
            client,
            &remote_address,
            CTRL_CHANNEL_COUNT as usize,
            ControlConnectData,
        );
        if peer.is_null() {
            STOPPING.store(true, Ordering::Relaxed);
            enet_host_destroy(client);
            CLIENT.store(ptr::null_mut(), Ordering::Relaxed);
            return -1;
        }
        PEER.store(peer, Ordering::Relaxed);

        let mut event: ENetEvent = mem::zeroed();
        let err = serviceEnetHost(client, &mut event, 10 * 1000);
        if err <= 0 || event.event_type != ENET_EVENT_TYPE_CONNECT {
            let port = ControlPortNumber as c_uint;
            if err < 0 {
                limelog!(
                    c"Failed to establish ENet connection on UDP port %u: error %d\n",
                    port,
                    get_last_socket_fail()
                );
            } else if err == 0 {
                limelog!(
                    c"Failed to establish ENet connection on UDP port %u: timed out\n",
                    port
                );
            } else {
                limelog!(
                    c"Failed to establish ENet connection on UDP port %u: unexpected event %d (error: %d)\n",
                    port,
                    event.event_type,
                    get_last_socket_error()
                );
            }

            STOPPING.store(true, Ordering::Relaxed);
            enet_peer_reset(peer);
            PEER.store(ptr::null_mut(), Ordering::Relaxed);
            enet_host_destroy(client);
            CLIENT.store(ptr::null_mut(), Ordering::Relaxed);

            return if err == 0 {
                #[cfg(not(windows))]
                let timed_out = libc::ETIMEDOUT;
                #[cfg(windows)]
                let timed_out = windows_sys::Win32::Networking::WinSock::WSAETIMEDOUT;
                timed_out
            } else if err > 0
                && event.event_type != ENET_EVENT_TYPE_CONNECT
                && get_last_socket_error() == 0
            {
                // If we got an unexpected event type and have no other error to return, return the event type
                debug_assert!(event.event_type != ENET_EVENT_TYPE_NONE);
                if event.event_type != ENET_EVENT_TYPE_NONE {
                    event.event_type
                } else {
                    get_last_socket_fail()
                }
            } else {
                get_last_socket_fail()
            };
        }

        // Ensure the connect verify ACK is sent immediately
        enet_host_flush(client);

        // Set the peer timeout to 10 seconds and limit backoff to 2x RTT
        enet_peer_timeout(peer, 2, 10000, 10000);
    }

    0
}

#[unsafe(no_mangle)]
pub extern "C" fn startControlStream() -> c_int {
    if get_server_generation() >= 5 {
        let err = start_enet_connection();
        if err != 0 {
            return err;
        }
    } else {
        unsafe {
            // NB: Do NOT use ControlPortNumber here. 47995 is correct for these old versions.
            debug_assert!(ControlPortNumber == 0);
            CTL_SOCK = connectTcpSocket(&raw mut RemoteAddr, AddrLen, 47995, 10);
            if CTL_SOCK == INVALID_SOCKET {
                STOPPING.store(true, Ordering::Relaxed);
                return get_last_socket_fail();
            }

            enableNoDelay(CTL_SOCK);
        }
    }

    let err = unsafe {
        PltCreateThread(
            c"ControlRecv".as_ptr(),
            control_receive_thread_proc,
            ptr::null_mut(),
            &raw mut CONTROL_RECEIVE_THREAD,
        )
    };
    if err != 0 {
        STOPPING.store(true, Ordering::Relaxed);
        close_control_connection();
        return err;
    }

    let protocol = get_control_protocol();
    for (is_start_a, packet_type, payload) in [
        (true, protocol.start_a, &[0u8, 0][..]),
        (false, protocol.start_b, protocol.start_b_payload),
    ] {
        if !send_message_and_discard_reply(
            packet_type,
            payload,
            CTRL_CHANNEL_GENERIC,
            ENET_PACKET_FLAG_RELIABLE,
            false,
        ) {
            if is_start_a {
                limelog!(c"Start A failed: %d\n", get_last_socket_error());
            } else {
                limelog!(c"Start B failed: %d\n", get_last_socket_error());
            }
            let err = get_last_socket_fail();
            STOPPING.store(true, Ordering::Relaxed);
            abort_start(&[&raw mut CONTROL_RECEIVE_THREAD]);
            return err;
        }
    }

    let err = unsafe {
        PltCreateThread(
            c"LossStats".as_ptr(),
            loss_stats_thread_proc,
            ptr::null_mut(),
            &raw mut LOSS_STATS_THREAD,
        )
    };
    if err != 0 {
        STOPPING.store(true, Ordering::Relaxed);
        abort_start(&[&raw mut CONTROL_RECEIVE_THREAD]);
        return err;
    }

    let err = unsafe {
        PltCreateThread(
            c"ReqIdrFrame".as_ptr(),
            request_idr_frame_thread_proc,
            ptr::null_mut(),
            &raw mut REQUEST_IDR_FRAME_THREAD,
        )
    };
    if err != 0 {
        STOPPING.store(true, Ordering::Relaxed);
        abort_start(&[&raw mut LOSS_STATS_THREAD, &raw mut CONTROL_RECEIVE_THREAD]);
        return err;
    }

    let err = unsafe {
        PltCreateThread(
            c"CtrlAsyncCb".as_ptr(),
            async_callback_thread_proc,
            ptr::null_mut(),
            &raw mut ASYNC_CALLBACK_THREAD,
        )
    };
    if err != 0 {
        STOPPING.store(true, Ordering::Relaxed);
        unsafe { PltSetEvent(&raw mut IDR_FRAME_REQUIRED_EVENT) };
        abort_start(&[
            &raw mut LOSS_STATS_THREAD,
            &raw mut CONTROL_RECEIVE_THREAD,
            &raw mut REQUEST_IDR_FRAME_THREAD,
        ]);
        return err;
    }

    // Only create the reference frame invalidation thread if RFI is enabled
    if isReferenceFrameInvalidationEnabled() {
        let err = unsafe {
            PltCreateThread(
                c"InvRefFrames".as_ptr(),
                reference_frame_control_thread_proc,
                ptr::null_mut(),
                &raw mut INVALIDATE_REF_FRAMES_THREAD,
            )
        };
        if err != 0 {
            STOPPING.store(true, Ordering::Relaxed);
            unsafe {
                PltSetEvent(&raw mut IDR_FRAME_REQUIRED_EVENT);
                LbqSignalQueueShutdown(&raw mut ASYNC_CALLBACK_QUEUE);
            }
            abort_start(&[
                &raw mut LOSS_STATS_THREAD,
                &raw mut CONTROL_RECEIVE_THREAD,
                &raw mut REQUEST_IDR_FRAME_THREAD,
                &raw mut ASYNC_CALLBACK_THREAD,
            ]);
            return err;
        }
    }

    0
}

#[unsafe(no_mangle)]
pub extern "C" fn LiGetCurrentHostDisplayHdrMode() -> bool {
    HDR_ENABLED.load(Ordering::Acquire)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiGetHdrMetadata(metadata: *mut SsHdrMetadata) -> bool {
    if !is_sunshine() || !HDR_ENABLED.load(Ordering::Acquire) {
        return false;
    }

    let hdr_metadata = HDR_METADATA.lock().unwrap();

    // Check again inside the lock to make sure HDR is still enabled
    if !HDR_ENABLED.load(Ordering::Relaxed) {
        return false;
    }

    unsafe { *metadata = *hdr_metadata };
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendExecServerCmd(cmd_id: u8) -> bool {
    // This is an Apollo protocol extension that only exists on the encrypted control stream
    let Some(exec_server_cmd) = get_control_protocol().exec_server_cmd else {
        return false;
    };
    if !is_sunshine() {
        return false;
    }

    send_message_and_forget(
        exec_server_cmd,
        &[cmd_id, 0, 0, 0],
        CTRL_CHANNEL_SERVERCTL,
        ENET_PACKET_FLAG_RELIABLE,
        false,
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendEmptyPayload() -> bool {
    // Type 0 is no message the host handles: it drops it
    if !is_sunshine() {
        return false;
    }

    send_message_and_forget(
        0x00,
        &[0xAA, 0x55, 0xAA, 0x55],
        CTRL_CHANNEL_SERVERCTL,
        ENET_PACKET_FLAG_RELIABLE,
        false,
    )
}
