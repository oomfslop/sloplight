use std::{
    ffi::{c_char, c_int, c_short, c_uchar, c_uint, c_void},
    mem, ptr, slice,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
};

use crate::{
    connection::{
        AddrLen, AppVersionQuad, ListenerCallbacks, RemoteAddr, StreamConfig, SunshineFeatureFlags,
    },
    control_stream::{
        flushInputOnControlStream, isControlDataInTransit, sendInputPacketOnControlStream,
    },
    input::{
        C_HEADER_B, C_TAIL_A, C_TAIL_B, CONTROLLER_MAGIC, ENABLE_HAPTICS_MAGIC, MC_HEADER_B,
        MC_MID_B, MC_TAIL_A, MC_TAIL_B, MOUSE_MOVE_ABS_MAGIC, MOUSE_MOVE_REL_MAGIC,
        MOUSE_MOVE_REL_MAGIC_GEN5, MULTI_CONTROLLER_MAGIC, MULTI_CONTROLLER_MAGIC_GEN5,
        NvAbsMouseMovePacket, NvControllerPacket, NvHapticsPacket, NvInputHeader, NvKeyboardPacket,
        NvMouseButtonPacket, NvMultiControllerPacket, NvRelMouseMovePacket, NvScrollPacket,
        NvUnicodePacket, SCROLL_MAGIC, SCROLL_MAGIC_GEN5, SS_CONTROLLER_ARRIVAL_MAGIC,
        SS_CONTROLLER_BATTERY_MAGIC, SS_CONTROLLER_MOTION_MAGIC, SS_CONTROLLER_TOUCH_MAGIC,
        SS_HSCROLL_MAGIC, SS_PEN_MAGIC, SS_TOUCH_MAGIC, SS_TRACKPAD_MAGIC,
        SS_TRACKPAD_MAX_CONTACTS, SsControllerArrivalPacket, SsControllerBatteryPacket,
        SsControllerMotionPacket, SsControllerTouchPacket, SsHscrollPacket, SsPenPacket,
        SsTouchPacket, SsTrackpadContact, SsTrackpadPacket, UTF8_TEXT_EVENT_MAGIC,
        UTF8_TEXT_EVENT_MAX_COUNT,
    },
    limelight::{
        LI_CCAP_DUAL_TOUCHPAD, LI_CCAP_TOUCHPAD, LI_ERR_UNSUPPORTED, LI_FF_CONTROLLER_TOUCH_EVENTS,
        LI_FF_PEN_TOUCH_EVENTS, LI_FF_TRACKPAD_EVENTS, LI_MOTION_TYPE_GYRO, LI_TOUCH_EVENT_HOVER,
        LI_TOUCH_EVENT_MOVE, LiTrackpadContact, MISC_FLAG, MODIFIER_ALT, MODIFIER_CTRL,
        MODIFIER_EXTENDED, MODIFIER_META, MODIFIER_SHIFT, SPECIAL_FLAG,
    },
    limelight_internal::{
        CTRL_CHANNEL_GAMEPAD_BASE, CTRL_CHANNEL_GENERIC, CTRL_CHANNEL_KEYBOARD, CTRL_CHANNEL_MOUSE,
        CTRL_CHANNEL_PEN, CTRL_CHANNEL_SENSOR_BASE, CTRL_CHANNEL_TOUCH, is_app_version_at_least,
        is_sunshine,
    },
    linked_blocking_queue::{
        LBQ_BOUND_EXCEEDED, LBQ_INTERRUPTED, LBQ_NO_ELEMENT, LBQ_SUCCESS,
        LbqDestroyLinkedBlockingQueue, LbqGetItemCount, LbqInitializeLinkedBlockingQueue,
        LbqOfferQueueItem, LbqPeekQueueElement, LbqPollQueueElement, LbqSignalQueueDrain,
        LbqSignalQueueShutdown, LbqWaitForQueueElement, LinkedBlockingQueue,
        LinkedBlockingQueueEntry,
    },
    platform::{PltGetMillis, limelog},
    platform_crypto::{
        ALGORITHM_AES_CBC, ALGORITHM_AES_GCM, CIPHER_FLAG_PAD_TO_BLOCK_SIZE, CryptoContext,
    },
    platform_sockets::{
        INVALID_SOCKET, Socket, closeSocket, connectTcpSocket, enableNoDelay,
        get_last_socket_error, get_last_socket_fail, shutdownTcpSocket,
    },
    platform_threads::{
        PltCreateThread, PltIsThreadInterrupted, PltJoinThread, PltSleepMs, PltThread,
    },
};

// Limited by number of bits in activeGamepadMask
const MAX_GAMEPADS: usize = 16;

// Accelerometer and gyro
const MAX_MOTION_EVENTS: usize = 2;

// Matches Win32 WHEEL_DELTA definition
const LI_WHEEL_DELTA: c_int = 120;

const ENET_PACKET_FLAG_RELIABLE: u32 = 1 << 0;

// If we try to send more than one stylus or mouse motion event
// per millisecond, we'll wait a little bit to try to batch with
// the next one. This batching wait paradoxically _decreases_
// effective input latency by avoiding packet queuing in ENet.
const BATCHING_INTERVAL_MS: u64 = 1;

#[repr(C)]
#[derive(Clone, Copy)]
union Packet {
    header: NvInputHeader,
    keyboard: NvKeyboardPacket,
    mouse_move_rel: NvRelMouseMovePacket,
    mouse_move_abs: NvAbsMouseMovePacket,
    mouse_button: NvMouseButtonPacket,
    controller: NvControllerPacket,
    multi_controller: NvMultiControllerPacket,
    scroll: NvScrollPacket,
    hscroll: SsHscrollPacket,
    haptics: NvHapticsPacket,
    touch: SsTouchPacket,
    trackpad: SsTrackpadPacket,
    pen: SsPenPacket,
    controller_arrival: SsControllerArrivalPacket,
    controller_touch: SsControllerTouchPacket,
    controller_motion: SsControllerMotionPacket,
    controller_battery: SsControllerBatteryPacket,
    unicode: NvUnicodePacket,
}

#[repr(C)]
struct PacketHolder {
    entry: LinkedBlockingQueueEntry,
    enet_packet_flags: u32,
    channel_id: u8,
    rel_mouse_delta_x: c_int,
    rel_mouse_delta_y: c_int,
    // Must be the last member: UTF-8 text packets store their whole text past the
    // end of NvUnicodePacket and get split before being sent to the host
    packet: Packet,
}

#[derive(Clone, Copy)]
struct SensorState {
    x: f32,
    y: f32,
    z: f32,
    dirty: bool,
}

struct State {
    controller_packets: [*mut PacketHolder; MAX_GAMEPADS],
    relative_mouse_packet: *mut PacketHolder,
    absolute_mouse_packet: *mut PacketHolder,
    sensor_states: [[SensorState; MAX_MOTION_EVENTS]; MAX_GAMEPADS],
    needs_batched_scroll: bool,
    batched_scroll_delta: c_int,
    abs_current_pos_x: f32,
    abs_current_pos_y: f32,
    pen_button_state: u8,
    pen_tool_type: u8,
}

// The packet holders are only touched while the mutex is held or after the input
// send thread took them out of the queue
unsafe impl Send for State {}

impl State {
    const fn new(needs_batched_scroll: bool) -> State {
        State {
            controller_packets: [ptr::null_mut(); MAX_GAMEPADS],
            relative_mouse_packet: ptr::null_mut(),
            absolute_mouse_packet: ptr::null_mut(),
            sensor_states: [[SensorState {
                x: 0.0,
                y: 0.0,
                z: 0.0,
                dirty: false,
            }; MAX_MOTION_EVENTS]; MAX_GAMEPADS],
            needs_batched_scroll,
            batched_scroll_delta: 0,
            abs_current_pos_x: 0.5,
            abs_current_pos_y: 0.5,
            pen_button_state: 0,
            pen_tool_type: 0,
        }
    }
}

static STATE: Mutex<State> = Mutex::new(State::new(false));
static INITIALIZED: AtomicBool = AtomicBool::new(false);
static LAST_TRACKPAD_CONTACT_COUNT: AtomicU8 = AtomicU8::new(0);

static mut PACKET_QUEUE: LinkedBlockingQueue = unsafe { mem::zeroed() };
static mut PACKET_HOLDER_FREE_LIST: LinkedBlockingQueue = unsafe { mem::zeroed() };
static mut INPUT_SEND_THREAD: PltThread = unsafe { mem::zeroed() };
static mut INPUT_SOCK: Socket = INVALID_SOCKET;

fn lock_state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap()
}

fn get_server_generation() -> c_int {
    unsafe { AppVersionQuad[0] }
}

fn has_sunshine_feature(flag: u32) -> bool {
    unsafe { SunshineFeatureFlags & flag != 0 }
}

fn is_initialized() -> bool {
    INITIALIZED.load(Ordering::Acquire)
}

fn is_touch_event_batchable(event_type: u8) -> bool {
    event_type == LI_TOUCH_EVENT_HOVER || event_type == LI_TOUCH_EVENT_MOVE
}

fn clamp(value: c_int, min: c_int, max: c_int) -> c_int {
    if value < min {
        min
    } else if value > max {
        max
    } else {
        value
    }
}

fn make_header<T>(magic: u32) -> NvInputHeader {
    NvInputHeader {
        size: ((mem::size_of::<T>() - mem::size_of::<u32>()) as u32).to_be(),
        magic: magic.to_le(),
    }
}

fn get_packet_size(holder: *const PacketHolder) -> usize {
    unsafe { u32::from_be((*holder).packet.header.size) as usize + mem::size_of::<u32>() }
}

fn terminate_connection(error_code: c_int) {
    if let Some(connection_terminated) = unsafe { ListenerCallbacks.connection_terminated } {
        unsafe { connection_terminated(error_code) };
    }
}

fn free_packet_holder(holder: *mut PacketHolder) {
    unsafe {
        debug_assert!((*holder).packet.header.size != 0);

        if get_packet_size(holder) > mem::size_of::<PacketHolder>()
            || LbqOfferQueueItem(
                &raw mut PACKET_HOLDER_FREE_LIST,
                holder.cast(),
                &raw mut (*holder).entry,
            ) != LBQ_SUCCESS
        {
            libc::free(holder.cast());
        }
    }
}

fn allocate_packet_holder(extra_length: c_int) -> *mut PacketHolder {
    unsafe {
        if extra_length > 0 {
            return libc::calloc(1, mem::size_of::<PacketHolder>() + extra_length as usize).cast();
        }

        let mut holder: *mut PacketHolder = ptr::null_mut();
        match LbqPollQueueElement(&raw mut PACKET_HOLDER_FREE_LIST, (&raw mut holder).cast()) {
            LBQ_SUCCESS => holder,
            LBQ_INTERRUPTED => ptr::null_mut(),
            err => {
                debug_assert!(err == LBQ_NO_ELEMENT);
                libc::calloc(1, mem::size_of::<PacketHolder>()).cast()
            }
        }
    }
}

fn offer_packet_holder(holder: *mut PacketHolder) -> c_int {
    let err = unsafe {
        LbqOfferQueueItem(
            &raw mut PACKET_QUEUE,
            holder.cast(),
            &raw mut (*holder).entry,
        )
    };
    if err != LBQ_SUCCESS {
        debug_assert!(err == LBQ_BOUND_EXCEEDED);
        limelog!(c"Input queue reached maximum size limit\n");
    }
    err
}

fn queue_packet(fill: impl FnOnce(&mut PacketHolder)) -> c_int {
    let holder = allocate_packet_holder(0);
    if holder.is_null() {
        return -1;
    }

    fill(unsafe { &mut *holder });

    let err = offer_packet_holder(holder);
    if err != LBQ_SUCCESS {
        free_packet_holder(holder);
    }
    err
}

fn get_utf8_code_point_length(first_byte: u8) -> usize {
    if first_byte & 0x80 == 0x00 {
        1
    } else if first_byte & 0xE0 == 0xC0 {
        2
    } else if first_byte & 0xF0 == 0xE0 {
        3
    } else if first_byte & 0xF8 == 0xF0 {
        4
    } else {
        limelog!(
            c"Invalid unicode code point starting byte: %02x\n",
            first_byte as c_uint
        );
        0
    }
}

fn wait_for_batching_interval(last_packet_time: u64) -> u64 {
    unsafe {
        let now = PltGetMillis();
        if now < last_packet_time + BATCHING_INTERVAL_MS {
            flushInputOnControlStream();
            PltSleepMs((last_packet_time + BATCHING_INTERVAL_MS - now) as u32);
            return PltGetMillis();
        }
        now
    }
}

fn is_input_send_thread_interrupted() -> bool {
    unsafe { PltIsThreadInterrupted(&raw mut INPUT_SEND_THREAD) }
}

struct Sender {
    aes_iv: [u8; 16],
    crypto: CryptoContext,
    encrypted_control_stream: bool,
}

impl Sender {
    fn encrypt_data(&mut self, plaintext: &[u8], ciphertext: &mut [u8]) -> Option<usize> {
        let key = unsafe { StreamConfig.remote_input_aes_key }.map(|byte| byte as u8);
        let mut length = 0;

        // Starting in Gen 7, AES GCM is used for encryption
        if get_server_generation() >= 7 {
            let (tag, body) = ciphertext.split_at_mut(16);
            if !self.crypto.encrypt_message(
                ALGORITHM_AES_GCM,
                0,
                &key,
                &self.aes_iv,
                tag,
                plaintext,
                &mut length,
            ) {
                return None;
            }
            body[..length as usize].copy_from_slice(&self.crypto.output);
            Some(length as usize + 16)
        } else {
            // Prior to Gen 7, 128-bit AES CBC is used for encryption with each message padded
            // to the block size to ensure messages are not delayed within the cipher.
            if !self.crypto.encrypt_message(
                ALGORITHM_AES_CBC,
                CIPHER_FLAG_PAD_TO_BLOCK_SIZE,
                &key,
                &self.aes_iv,
                &mut [],
                plaintext,
                &mut length,
            ) {
                return None;
            }
            ciphertext[..length as usize].copy_from_slice(&self.crypto.output);
            Some(length as usize)
        }
    }

    fn send_input_packet(&mut self, holder: &mut PacketHolder, more_data: bool) -> bool {
        let length = get_packet_size(holder);
        debug_assert!(length <= mem::size_of::<Packet>());
        let packet =
            unsafe { slice::from_raw_parts_mut((&raw mut holder.packet).cast::<u8>(), length) };
        let has_more_data = || more_data || unsafe { LbqGetItemCount(&raw mut PACKET_QUEUE) } > 0;

        // On GFE 3.22, the entire control stream is encrypted (and support for separate RI encrypted)
        // has been removed. We send the plaintext packet through and the control stream code will do
        // the encryption.
        if self.encrypted_control_stream {
            let err = unsafe {
                sendInputPacketOnControlStream(
                    packet.as_mut_ptr(),
                    length as c_uint,
                    holder.channel_id,
                    holder.enet_packet_flags,
                    has_more_data(),
                )
            };
            if err < 0 {
                limelog!(c"Input: sendInputPacketOnControlStream() failed: %d\n", err);
                terminate_connection(err);
                return false;
            }
            return true;
        }

        let mut buffer = [0u8; 128];
        let Some(encrypted_size) = self.encrypt_data(packet, &mut buffer[4..]) else {
            limelog!(c"Input: Encryption failed: %d\n", -1);
            terminate_connection(-1);
            return false;
        };
        buffer[..4].copy_from_slice(&(encrypted_size as u32).to_be_bytes());
        let buffer = &mut buffer[..4 + encrypted_size];

        if get_server_generation() < 5 {
            #[cfg(not(windows))]
            let sent =
                unsafe { libc::send(INPUT_SOCK, buffer.as_ptr().cast(), buffer.len(), 0) as c_int };
            #[cfg(windows)]
            let sent = unsafe {
                windows_sys::Win32::Networking::WinSock::send(
                    INPUT_SOCK,
                    buffer.as_ptr(),
                    buffer.len() as c_int,
                    0,
                )
            };
            if sent <= 0 {
                limelog!(c"Input: send() failed: %d\n", get_last_socket_error());
                terminate_connection(get_last_socket_fail());
                return false;
            }
            return true;
        }

        // For reasons that I can't understand, NVIDIA decides to use the last 16
        // bytes of ciphertext in the most recent game controller packet as the IV for
        // future encryption. I think it may be a buffer overrun on their end but we'll have
        // to mimic it to work correctly.
        let iv_length = self.aes_iv.len();
        if get_server_generation() >= 7 && encrypted_size >= 16 + iv_length {
            self.aes_iv
                .copy_from_slice(&buffer[buffer.len() - iv_length..]);
        }

        let err = unsafe {
            sendInputPacketOnControlStream(
                buffer.as_mut_ptr(),
                buffer.len() as c_uint,
                holder.channel_id,
                holder.enet_packet_flags,
                has_more_data(),
            )
        };
        if err < 0 {
            limelog!(c"Input: sendInputPacketOnControlStream() failed: %d\n", err);
            terminate_connection(err);
            return false;
        }
        true
    }

    fn send_relative_mouse_packet(
        &mut self,
        holder: &mut PacketHolder,
        (mut delta_x, mut delta_y): (c_int, c_int),
    ) -> bool {
        let split_delta = |delta: &mut c_int, more: &mut bool| {
            let sent = (*delta).clamp(i16::MIN.into(), i16::MAX.into());
            *delta -= sent;
            *more |= *delta != 0;
            (sent as i16).to_be()
        };

        while delta_x != 0 || delta_y != 0 {
            let mut more = false;
            holder.packet.mouse_move_rel.delta_x = split_delta(&mut delta_x, &mut more);
            holder.packet.mouse_move_rel.delta_y = split_delta(&mut delta_y, &mut more);
            if !self.send_input_packet(holder, more) {
                return false;
            }
        }
        true
    }

    fn send_utf8_text_packet(&mut self, holder: *mut PacketHolder) -> bool {
        let total_length = get_packet_size(holder) - 2 * mem::size_of::<u32>();
        let text = unsafe {
            slice::from_raw_parts(
                (&raw const (*holder).packet.unicode.text).cast::<u8>(),
                total_length,
            )
        };

        if !is_sunshine() {
            // HACK: This is a workaround for the fact that GFE doesn't appear to synchronize keyboard
            // and UTF-8 text events with each other. We need to make sure any previous keyboard events
            // have been processed prior to sending these UTF-8 events to avoid interference between
            // the two (especially with modifier keys).
            unsafe {
                flushInputOnControlStream();
                while !is_input_send_thread_interrupted() && isControlDataInTransit() {
                    PltSleepMs(10);
                }

                // Finally, sleep an additional 50 ms to allow the events to be processed by Windows
                PltSleepMs(50);
            }
        }

        let mut i = 0;
        while i < total_length && !is_input_send_thread_interrupted() {
            let remaining = total_length - i;
            let mut chunk_length = 0;

            if is_sunshine() {
                // Sunshine accepts multiple code points per packet, so we pack as many as
                // fit within the NV_UNICODE_PACKET. Code points are never split across packets.
                while chunk_length < remaining {
                    let code_point_length = get_utf8_code_point_length(text[i + chunk_length]);
                    if code_point_length == 0
                        || chunk_length + code_point_length > UTF8_TEXT_EVENT_MAX_COUNT
                    {
                        break;
                    }
                    chunk_length += code_point_length;
                }
                if chunk_length == 0 {
                    break;
                }
            } else {
                // GFE needs each code point in its own packet, a code point straddling
                // a packet boundary causes a parsing error on the host.
                chunk_length = get_utf8_code_point_length(text[i]);
                if chunk_length == 0 {
                    break;
                }
            }

            let chunk_length = chunk_length.min(remaining);

            let mut split_packet = unsafe { ptr::read(holder) };
            split_packet.packet.unicode.header.size =
                ((mem::size_of::<u32>() + chunk_length) as u32).to_be();
            unsafe { &mut split_packet.packet.unicode.text[..chunk_length] }
                .copy_from_slice(&text[i..i + chunk_length]);

            if !self.send_input_packet(&mut split_packet, i + chunk_length < total_length) {
                return false;
            }

            i += chunk_length;
        }
        true
    }
}

unsafe extern "C" fn input_send_thread_proc(_context: *mut c_void) {
    let mut sender = Sender {
        aes_iv: unsafe { StreamConfig.remote_input_aes_iv }.map(|byte| byte as u8),
        crypto: CryptoContext::default(),
        encrypted_control_stream: is_app_version_at_least(7, 1, 431),
    };
    let (multi_controller_magic, rel_mouse_magic) = if get_server_generation() >= 5 {
        (MULTI_CONTROLLER_MAGIC_GEN5, MOUSE_MOVE_REL_MAGIC_GEN5)
    } else {
        (MULTI_CONTROLLER_MAGIC, MOUSE_MOVE_REL_MAGIC)
    };
    let mut last_mouse_packet_time = 0;
    let mut last_pen_packet_time = 0;

    while !is_input_send_thread_interrupted() {
        let mut holder: *mut PacketHolder = ptr::null_mut();
        if unsafe { LbqWaitForQueueElement(&raw mut PACKET_QUEUE, (&raw mut holder).cast()) }
            != LBQ_SUCCESS
        {
            return;
        }

        let magic = u32::from_le(unsafe { (*holder).packet.header.magic });

        if magic == multi_controller_magic {
            let controller_number =
                i16::from_le(unsafe { (*holder).packet.multi_controller.controller_number });
            let mut state = lock_state();
            if let Some(current) = state.controller_packets.get_mut(controller_number as usize)
                && *current == holder
            {
                *current = ptr::null_mut();
            }
        } else if magic == rel_mouse_magic {
            let now = wait_for_batching_interval(last_mouse_packet_time);

            let mut state = lock_state();
            if state.relative_mouse_packet == holder {
                state.relative_mouse_packet = ptr::null_mut();
            }
            let deltas = unsafe { ((*holder).rel_mouse_delta_x, (*holder).rel_mouse_delta_y) };
            drop(state);

            let sent = sender.send_relative_mouse_packet(unsafe { &mut *holder }, deltas);
            free_packet_holder(holder);
            if !sent {
                return;
            }
            last_mouse_packet_time = now;
            continue;
        } else if magic == MOUSE_MOVE_ABS_MAGIC {
            let now = wait_for_batching_interval(last_mouse_packet_time);

            let mut state = lock_state();
            if state.absolute_mouse_packet == holder {
                state.absolute_mouse_packet = ptr::null_mut();
            }
            drop(state);

            last_mouse_packet_time = now;
        } else if magic == SS_PEN_MAGIC
            && is_touch_event_batchable(unsafe { (*holder).packet.pen.event_type })
        {
            let now = wait_for_batching_interval(last_pen_packet_time);

            loop {
                let mut next: *mut PacketHolder = ptr::null_mut();
                unsafe {
                    if LbqPeekQueueElement(&raw mut PACKET_QUEUE, (&raw mut next).cast())
                        != LBQ_SUCCESS
                        || u32::from_le((*next).packet.header.magic) != SS_PEN_MAGIC
                    {
                        break;
                    }

                    let (pen, next_pen) = ((*holder).packet.pen, (*next).packet.pen);
                    if pen.pen_buttons != next_pen.pen_buttons
                        || pen.tool_type != next_pen.tool_type
                        || pen.event_type != next_pen.event_type
                    {
                        break;
                    }

                    if LbqPollQueueElement(&raw mut PACKET_QUEUE, (&raw mut next).cast())
                        != LBQ_SUCCESS
                    {
                        break;
                    }

                    (*next).enet_packet_flags |= (*holder).enet_packet_flags;
                }
                free_packet_holder(holder);
                holder = next;
            }

            last_pen_packet_time = now;
        } else if magic == SS_CONTROLLER_MOTION_MAGIC {
            let motion = unsafe { &mut (*holder).packet.controller_motion };
            let mut state = lock_state();
            debug_assert!((motion.controller_number as usize) < MAX_GAMEPADS);
            debug_assert!(motion.motion_type.wrapping_sub(1) < MAX_MOTION_EVENTS as u8);
            let sensor = &mut state.sensor_states[motion.controller_number as usize]
                [motion.motion_type as usize - 1];

            // Motion events are so rapid that we can just drop any events that are lost in transit,
            // but we will treat (0, 0, 0) as a special value for gyro events to allow clients to
            // reliably set the gyro to a null state when sensor events are halted due to focus loss
            // or similar client-side constraints.
            let enet_packet_flags = if motion.motion_type == LI_MOTION_TYPE_GYRO
                && sensor.x == 0.0
                && sensor.y == 0.0
                && sensor.z == 0.0
            {
                ENET_PACKET_FLAG_RELIABLE
            } else {
                0
            };
            motion.x = sensor.x.to_le_bytes();
            motion.y = sensor.y.to_le_bytes();
            motion.z = sensor.z.to_le_bytes();
            sensor.dirty = false;
            unsafe { (*holder).enet_packet_flags = enet_packet_flags };
        } else if magic == UTF8_TEXT_EVENT_MAGIC {
            let sent = sender.send_utf8_text_packet(holder);
            free_packet_holder(holder);
            if !sent {
                return;
            }
            continue;
        }

        let sent = sender.send_input_packet(unsafe { &mut *holder }, false);
        free_packet_holder(holder);
        if !sent {
            return;
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn initializeInputStream() -> c_int {
    unsafe {
        LbqInitializeLinkedBlockingQueue(&raw mut PACKET_QUEUE, 150);
        LbqInitializeLinkedBlockingQueue(&raw mut PACKET_HOLDER_FREE_LIST, 150);
    }

    // GFE 3.13.1.30 is not using NVVHCI for mouse/keyboard (and is confirmed unaffected)
    // GFE 3.15.0.164 seems to be the first release using NVVHCI for mouse/keyboard
    //
    // Sunshine also uses SendInput() so it's not affected either.
    *lock_state() = State::new(is_app_version_at_least(7, 1, 409) && !is_sunshine());

    0
}

#[unsafe(no_mangle)]
pub extern "C" fn destroyInputStream() {
    for queue in [&raw mut PACKET_QUEUE, &raw mut PACKET_HOLDER_FREE_LIST] {
        unsafe {
            let mut entry = LbqDestroyLinkedBlockingQueue(queue);
            while !entry.is_null() {
                let next = (*entry).flink;
                libc::free((*entry).data);
                entry = next;
            }
        }
    }

    let mut state = lock_state();
    state.controller_packets = [ptr::null_mut(); MAX_GAMEPADS];
    state.relative_mouse_packet = ptr::null_mut();
    state.absolute_mouse_packet = ptr::null_mut();
}

#[unsafe(no_mangle)]
pub extern "C" fn startInputStream() -> c_int {
    unsafe {
        // After Gen 5, we send input on the control stream
        if get_server_generation() < 5 {
            INPUT_SOCK = connectTcpSocket(&raw mut RemoteAddr, AddrLen, 35043, 10);
            if INPUT_SOCK == INVALID_SOCKET {
                return get_last_socket_fail();
            }

            enableNoDelay(INPUT_SOCK);
        }

        let err = PltCreateThread(
            c"InputSend".as_ptr(),
            input_send_thread_proc,
            ptr::null_mut(),
            &raw mut INPUT_SEND_THREAD,
        );
        if err != 0 {
            if INPUT_SOCK != INVALID_SOCKET {
                closeSocket(INPUT_SOCK);
                INPUT_SOCK = INVALID_SOCKET;
            }
            return err;
        }

        INITIALIZED.store(true, Ordering::Release);

        // GFE will not send haptics events without this magic packet first. Earlier servers
        // may terminate the connection upon receiving it.
        if is_app_version_at_least(7, 1, 0) {
            queue_packet(|holder| {
                holder.channel_id = CTRL_CHANNEL_GENERIC;
                holder.enet_packet_flags = ENET_PACKET_FLAG_RELIABLE;
                holder.packet.haptics = NvHapticsPacket {
                    header: make_header::<NvHapticsPacket>(ENABLE_HAPTICS_MAGIC),
                    enable: 1u16.to_le(),
                };
            });
        }

        err
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn stopInputStream() -> c_int {
    INITIALIZED.store(false, Ordering::Release);

    unsafe {
        LbqSignalQueueShutdown(&raw mut PACKET_HOLDER_FREE_LIST);

        LbqSignalQueueDrain(&raw mut PACKET_QUEUE);
        PltJoinThread(&raw mut INPUT_SEND_THREAD);

        if INPUT_SOCK != INVALID_SOCKET {
            shutdownTcpSocket(INPUT_SOCK);
            closeSocket(INPUT_SOCK);
            INPUT_SOCK = INVALID_SOCKET;
        }
    }

    0
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendMouseMoveEvent(delta_x: c_short, delta_y: c_short) -> c_int {
    if !is_initialized() {
        return -2;
    }

    if delta_x == 0 && delta_y == 0 {
        return 0;
    }

    let mut state = lock_state();

    state.absolute_mouse_packet = ptr::null_mut();

    let mut holder = state.relative_mouse_packet;
    let enqueue_holder = holder.is_null();
    if enqueue_holder {
        drop(state);

        holder = allocate_packet_holder(0);
        if holder.is_null() {
            return -1;
        }

        let magic = if get_server_generation() >= 5 {
            MOUSE_MOVE_REL_MAGIC_GEN5
        } else {
            MOUSE_MOVE_REL_MAGIC
        };
        unsafe {
            (*holder).channel_id = CTRL_CHANNEL_MOUSE;
            (*holder).enet_packet_flags = ENET_PACKET_FLAG_RELIABLE;
            (*holder).packet.mouse_move_rel.header = make_header::<NvRelMouseMovePacket>(magic);
            (*holder).rel_mouse_delta_x = 0;
            (*holder).rel_mouse_delta_y = 0;
        }

        state = lock_state();
        state.relative_mouse_packet = holder;
    }

    unsafe {
        (*holder).rel_mouse_delta_x = (*holder).rel_mouse_delta_x.wrapping_add(delta_x.into());
        (*holder).rel_mouse_delta_y = (*holder).rel_mouse_delta_y.wrapping_add(delta_y.into());
    }

    drop(state);

    if !enqueue_holder {
        return 0;
    }

    let err = offer_packet_holder(holder);
    if err != LBQ_SUCCESS {
        let mut state = lock_state();
        if state.relative_mouse_packet == holder {
            state.relative_mouse_packet = ptr::null_mut();
        }
        drop(state);
        free_packet_holder(holder);
    }
    err
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendMousePositionEvent(
    x: c_short,
    y: c_short,
    reference_width: c_short,
    reference_height: c_short,
) -> c_int {
    if !is_initialized() {
        return -2;
    }
    if reference_width <= 1 || reference_height <= 1 {
        return -1;
    }

    let mut state = lock_state();

    state.relative_mouse_packet = ptr::null_mut();

    let mut holder = state.absolute_mouse_packet;
    let enqueue_holder = holder.is_null();
    if enqueue_holder {
        drop(state);

        holder = allocate_packet_holder(0);
        if holder.is_null() {
            return -1;
        }

        unsafe {
            (*holder).channel_id = CTRL_CHANNEL_MOUSE;
            (*holder).enet_packet_flags = ENET_PACKET_FLAG_RELIABLE;
            (*holder).packet.mouse_move_abs.header =
                make_header::<NvAbsMouseMovePacket>(MOUSE_MOVE_ABS_MAGIC);
            (*holder).packet.mouse_move_abs.unused = 0;
        }

        state = lock_state();
        state.absolute_mouse_packet = holder;
    }

    unsafe {
        (*holder).packet.mouse_move_abs.x = x.to_be();
        (*holder).packet.mouse_move_abs.y = y.to_be();

        // There appears to be a rounding error in GFE's scaling calculation which prevents
        // the cursor from reaching the far edge of the screen when streaming at smaller
        // resolutions with a higher desktop resolution (like streaming 720p with a desktop
        // resolution of 1080p, or streaming 720p/1080p with a desktop resolution of 4K).
        // Subtracting one from the reference dimensions seems to work around this issue.
        (*holder).packet.mouse_move_abs.width = reference_width.wrapping_sub(1).to_be();
        (*holder).packet.mouse_move_abs.height = reference_height.wrapping_sub(1).to_be();
    }

    let max_x = c_int::from(reference_width) - 1;
    let max_y = c_int::from(reference_height) - 1;
    state.abs_current_pos_x = clamp(x.into(), 0, max_x) as f32 / max_x as f32;
    state.abs_current_pos_y = clamp(y.into(), 0, max_y) as f32 / max_y as f32;

    drop(state);

    if !enqueue_holder {
        return 0;
    }

    let err = offer_packet_holder(holder);
    if err != LBQ_SUCCESS {
        let mut state = lock_state();
        if state.absolute_mouse_packet == holder {
            state.absolute_mouse_packet = ptr::null_mut();
        }
        drop(state);
        free_packet_holder(holder);
    }
    err
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendMouseMoveAsMousePositionEvent(
    delta_x: c_short,
    delta_y: c_short,
    reference_width: c_short,
    reference_height: c_short,
) -> c_int {
    let state = lock_state();
    let old_position_x = (state.abs_current_pos_x * f32::from(reference_width)) as c_short;
    let old_position_y = (state.abs_current_pos_y * f32::from(reference_height)) as c_short;
    drop(state);

    LiSendMousePositionEvent(
        clamp(
            c_int::from(old_position_x) + c_int::from(delta_x),
            0,
            reference_width.into(),
        ) as c_short,
        clamp(
            c_int::from(old_position_y) + c_int::from(delta_y),
            0,
            reference_height.into(),
        ) as c_short,
        reference_width,
        reference_height,
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendMouseButtonEvent(action: c_char, button: c_int) -> c_int {
    if !is_initialized() {
        return -2;
    }

    queue_packet(|holder| {
        holder.channel_id = CTRL_CHANNEL_MOUSE;
        holder.enet_packet_flags = ENET_PACKET_FLAG_RELIABLE;
        let magic = action as u8 as u32 + u32::from(get_server_generation() >= 5);
        holder.packet.mouse_button = NvMouseButtonPacket {
            header: make_header::<NvMouseButtonPacket>(magic),
            button: button as u8,
        };

        // End any current mouse motion batches so that mouse movements that occurred
        // before this button event are sent before it, and mouse movements that occur
        // after this button event are sent after it.
        let mut state = lock_state();
        state.relative_mouse_packet = ptr::null_mut();
        state.absolute_mouse_packet = ptr::null_mut();
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendKeyboardEvent2(
    key_code: c_short,
    key_action: c_char,
    modifiers: c_char,
    flags: c_char,
) -> c_int {
    if !is_initialized() {
        return -2;
    }

    queue_packet(|holder| {
        let mut modifiers = modifiers;

        // For proper behavior, the MODIFIER flag must not be set on the modifier key down event itself
        // for the extended modifiers on the right side of the keyboard. If the MODIFIER flag is set,
        // GFE will synthesize an errant key down event for the non-extended key, causing that key to be
        // stuck down after the extended modifier key is raised. For non-extended keys, we must set the
        // MODIFIER flag for correct behavior.
        if !is_sunshine() {
            match key_code & 0xFF {
                // VK_LWIN, VK_RWIN
                // Any keyboard event with the META modifier flag is dropped by all known GFE versions.
                // This prevents us from sending shortcuts involving the meta key (Win+X, Win+Tab, etc).
                // The catch is that the meta key event itself would actually work if it didn't set its
                // own modifier flag, so we'll clear that here. This should be safe even if a new GFE
                // release comes out that stops dropping events with MODIFIER_META flag.
                0x5B | 0x5C => modifiers &= !MODIFIER_META,
                // VK_LSHIFT, VK_RSHIFT
                0xA0 => modifiers |= MODIFIER_SHIFT,
                0xA1 => modifiers &= !MODIFIER_SHIFT,
                // VK_LCONTROL, VK_RCONTROL
                0xA2 => modifiers |= MODIFIER_CTRL,
                0xA3 => modifiers &= !MODIFIER_CTRL,
                // VK_LMENU, VK_RMENU
                0xA4 => modifiers |= MODIFIER_ALT,
                0xA5 => modifiers &= !MODIFIER_ALT,
                _ => {}
            }

            // MODIFIER_EXTENDED is a Sunshine extension
            modifiers &= !MODIFIER_EXTENDED;
        }

        holder.channel_id = CTRL_CHANNEL_KEYBOARD;
        holder.enet_packet_flags = ENET_PACKET_FLAG_RELIABLE;
        holder.packet.keyboard = NvKeyboardPacket {
            header: make_header::<NvKeyboardPacket>(key_action as u32),
            flags: if is_sunshine() { flags } else { 0 },
            key_code: key_code.to_le(),
            modifiers,
            zero2: 0,
        };
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendKeyboardEvent(
    key_code: c_short,
    key_action: c_char,
    modifiers: c_char,
) -> c_int {
    LiSendKeyboardEvent2(key_code, key_action, modifiers, 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiSendUtf8TextEvent(text: *const c_char, length: c_uint) -> c_int {
    if !is_initialized() {
        return -2;
    }

    let holder = allocate_packet_holder(length as c_int);
    if holder.is_null() {
        return -1;
    }

    unsafe {
        (*holder).channel_id = CTRL_CHANNEL_KEYBOARD;
        (*holder).enet_packet_flags = ENET_PACKET_FLAG_RELIABLE;
        (*holder).packet.unicode.header = NvInputHeader {
            size: (mem::size_of::<u32>() as u32).wrapping_add(length).to_be(),
            magic: UTF8_TEXT_EVENT_MAGIC.to_le(),
        };
        if length > 0 {
            ptr::copy_nonoverlapping(
                text.cast::<u8>(),
                (&raw mut (*holder).packet.unicode.text).cast::<u8>(),
                length as usize,
            );
        }
    }

    let err = offer_packet_holder(holder);
    if err != LBQ_SUCCESS {
        free_packet_holder(holder);
    }
    err
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendMultiControllerEvent(
    controller_number: u8,
    active_gamepad_mask: u16,
    button_flags: c_int,
    left_trigger: c_uchar,
    right_trigger: c_uchar,
    left_stick_x: c_short,
    left_stick_y: c_short,
    right_stick_x: c_short,
    right_stick_y: c_short,
) -> c_int {
    if !is_initialized() {
        return -2;
    }

    // HACK: We previously used a short for the buttonFlags argument, but we switched to an
    // int to support additional buttons with Sunshine. Unfortunately, some clients still pass
    // a short, which gets sign extended to an int. This causes all the new button flags to be
    // set any time the user presses the Y button on their gamepad (since Y is 0x8000). To deal
    // with these clients, we will detect this condition by checking if the sign bit is set.
    // Since we know there's no valid button flag that uses the 31st bit, any case where the
    // input value is negative is an instance of bug so only the botton 16 bits are valid.
    let mut button_flags = if button_flags < 0 {
        button_flags & 0xFFFF
    } else {
        button_flags
    };

    let (controller_number, active_gamepad_mask) = if !is_sunshine() {
        // GFE doesn't support buttons that aren't present on an Xbox 360 controller,
        // so the extended button flags won't even be sent. For convenience, let's
        // map the MISC button to the SPECIAL (Guide) button. Some platforms reserve
        // the Guide button for OS functionality (Game Bar, Home button, etc.), so
        // this allows otherwise unused buttons to activate that functionality.
        if button_flags & MISC_FLAG != 0 {
            button_flags |= SPECIAL_FLAG;
        }

        // GFE only supports a maximum of 4 controllers
        (controller_number % 4, active_gamepad_mask & 0xF)
    } else {
        (controller_number % MAX_GAMEPADS as u8, active_gamepad_mask)
    };
    let button_flags_low = (button_flags as c_short).to_le();
    let button_flags_high = if is_sunshine() {
        ((button_flags >> 16) as c_short).to_le()
    } else {
        0
    };
    let generation = get_server_generation();

    let mut state = lock_state();

    let mut holder = state.controller_packets[controller_number as usize];

    // If this new packet has different button flags, end the batch to ensure the
    // host receives the exact axis values present at the time of the button press.
    if !holder.is_null() {
        debug_assert!(generation > 3);

        let packet = unsafe { (*holder).packet.multi_controller };
        if packet.button_flags != button_flags_low || packet.button_flags2 != button_flags_high {
            holder = ptr::null_mut();
        }
    }

    let enqueue_holder = holder.is_null();
    if enqueue_holder {
        drop(state);

        holder = allocate_packet_holder(0);
        if holder.is_null() {
            return -1;
        }

        unsafe {
            (*holder).channel_id = CTRL_CHANNEL_GAMEPAD_BASE + controller_number;
            (*holder).enet_packet_flags = ENET_PACKET_FLAG_RELIABLE;

            // The input send thread reads the magic and controller number before
            // taking the lock, so constant fields must be set before enqueuing.
            if generation == 3 {
                let packet = &raw mut (*holder).packet.controller;
                (*packet).header = make_header::<NvControllerPacket>(CONTROLLER_MAGIC);
                (*packet).header_b = C_HEADER_B.to_le();
                (*packet).button_flags = button_flags_low;
                (*packet).tail_a = C_TAIL_A.to_le();
                (*packet).tail_b = C_TAIL_B.to_le();
            } else {
                // On Gen 5 servers, the header code is decremented by one
                let magic = if generation >= 5 {
                    MULTI_CONTROLLER_MAGIC_GEN5
                } else {
                    MULTI_CONTROLLER_MAGIC
                };
                let packet = &raw mut (*holder).packet.multi_controller;
                (*packet).header = make_header::<NvMultiControllerPacket>(magic);
                (*packet).header_b = MC_HEADER_B.to_le();
                (*packet).controller_number = c_short::from(controller_number).to_le();
                (*packet).mid_b = MC_MID_B.to_le();
                (*packet).button_flags = button_flags_low;
                (*packet).tail_a = MC_TAIL_A.to_le();
                (*packet).button_flags2 = button_flags_high;
                (*packet).tail_b = MC_TAIL_B.to_le();
            }
        }

        state = lock_state();
    }

    unsafe {
        if generation == 3 {
            // Generation 3 servers don't support multiple controllers so we send
            // the legacy packet
            let packet = &raw mut (*holder).packet.controller;
            (*packet).left_trigger = left_trigger;
            (*packet).right_trigger = right_trigger;
            (*packet).left_stick_x = left_stick_x.to_le();
            (*packet).left_stick_y = left_stick_y.to_le();
            (*packet).right_stick_x = right_stick_x.to_le();
            (*packet).right_stick_y = right_stick_y.to_le();
        } else {
            let packet = &raw mut (*holder).packet.multi_controller;
            (*packet).active_gamepad_mask = (active_gamepad_mask as c_short).to_le();
            (*packet).left_trigger = left_trigger;
            (*packet).right_trigger = right_trigger;
            (*packet).left_stick_x = left_stick_x.to_le();
            (*packet).left_stick_y = left_stick_y.to_le();
            (*packet).right_stick_x = right_stick_x.to_le();
            (*packet).right_stick_y = right_stick_y.to_le();

            if enqueue_holder {
                state.controller_packets[controller_number as usize] = holder;
            }
        }
    }

    drop(state);

    if !enqueue_holder {
        return 0;
    }

    let err = offer_packet_holder(holder);
    if err != LBQ_SUCCESS {
        let mut state = lock_state();
        if state.controller_packets[controller_number as usize] == holder {
            state.controller_packets[controller_number as usize] = ptr::null_mut();
        }
        drop(state);
        free_packet_holder(holder);
    }
    err
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendControllerEvent(
    button_flags: c_int,
    left_trigger: c_uchar,
    right_trigger: c_uchar,
    left_stick_x: c_short,
    left_stick_y: c_short,
    right_stick_x: c_short,
    right_stick_y: c_short,
) -> c_int {
    LiSendMultiControllerEvent(
        0,
        0x1,
        button_flags,
        left_trigger,
        right_trigger,
        left_stick_x,
        left_stick_y,
        right_stick_x,
        right_stick_y,
    )
}

fn queue_scroll_packet(scroll_amount: c_short) -> c_int {
    queue_packet(|holder| {
        let magic = if get_server_generation() >= 5 {
            SCROLL_MAGIC_GEN5
        } else {
            SCROLL_MAGIC
        };
        holder.channel_id = CTRL_CHANNEL_MOUSE;
        holder.enet_packet_flags = ENET_PACKET_FLAG_RELIABLE;
        holder.packet.scroll = NvScrollPacket {
            header: make_header::<NvScrollPacket>(magic),
            scroll_amt1: scroll_amount.to_be(),
            scroll_amt2: scroll_amount.to_be(),
            zero3: 0,
        };
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendHighResScrollEvent(scroll_amount: c_short) -> c_int {
    if !is_initialized() {
        return -2;
    }

    if scroll_amount == 0 {
        return 0;
    }

    let mut state = lock_state();

    // Newer version of GFE that use virtual HID devices have a bug that requires
    // the scroll events to be batched to WHEEL_DELTA. Due to the their HID report
    // descriptor, they don't actually support smooth scrolling. _Any_ scroll gets
    // converted into a full WHEEL_DELTA scroll, even if the actual delta is tiny.
    // Similarly, large scrolls are capped at +/- WHEEL_DELTA too so we'll need to
    // split those up too.
    if !state.needs_batched_scroll {
        drop(state);
        return queue_scroll_packet(scroll_amount);
    }

    if (state.batched_scroll_delta < 0 && scroll_amount > 0)
        || (state.batched_scroll_delta > 0 && scroll_amount < 0)
    {
        state.batched_scroll_delta = 0;
    }

    state.batched_scroll_delta += c_int::from(scroll_amount);

    while state.batched_scroll_delta.abs() >= LI_WHEEL_DELTA {
        let scroll_amount = LI_WHEEL_DELTA * state.batched_scroll_delta.signum();
        let err = queue_scroll_packet(scroll_amount as c_short);
        if err != LBQ_SUCCESS {
            return err;
        }
        state.batched_scroll_delta -= scroll_amount;
    }

    0
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendScrollEvent(scroll_clicks: i8) -> c_int {
    LiSendHighResScrollEvent((c_int::from(scroll_clicks) * LI_WHEEL_DELTA) as c_short)
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendHighResHScrollEvent(scroll_amount: c_short) -> c_int {
    if !is_initialized() {
        return -2;
    }

    // This is a protocol extension only supported with Sunshine
    if !is_sunshine() {
        return LI_ERR_UNSUPPORTED;
    }

    if scroll_amount == 0 {
        return 0;
    }

    queue_packet(|holder| {
        holder.channel_id = CTRL_CHANNEL_MOUSE;
        holder.enet_packet_flags = ENET_PACKET_FLAG_RELIABLE;
        holder.packet.hscroll = SsHscrollPacket {
            header: make_header::<SsHscrollPacket>(SS_HSCROLL_MAGIC),
            scroll_amount: scroll_amount.to_be(),
        };
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendHScrollEvent(scroll_clicks: i8) -> c_int {
    LiSendHighResHScrollEvent((c_int::from(scroll_clicks) * LI_WHEEL_DELTA) as c_short)
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendTouchEvent(
    event_type: u8,
    pointer_id: u32,
    x: f32,
    y: f32,
    pressure_or_distance: f32,
    contact_area_major: f32,
    contact_area_minor: f32,
    rotation: u16,
) -> c_int {
    if !is_initialized() {
        return -2;
    }

    // This is a protocol extension only supported with Sunshine
    if !has_sunshine_feature(LI_FF_PEN_TOUCH_EVENTS) {
        return LI_ERR_UNSUPPORTED;
    }

    queue_packet(|holder| {
        holder.channel_id = CTRL_CHANNEL_TOUCH;

        // Allow move and hover events to be dropped if a newer one arrives, but don't allow
        // state changing events like up/down/leave events to be dropped.
        holder.enet_packet_flags = if is_touch_event_batchable(event_type) {
            0
        } else {
            ENET_PACKET_FLAG_RELIABLE
        };

        holder.packet.touch = SsTouchPacket {
            header: make_header::<SsTouchPacket>(SS_TOUCH_MAGIC),
            event_type,
            zero: [0],
            rotation: rotation.to_le(),
            pointer_id: pointer_id.to_le(),
            x: x.to_le_bytes(),
            y: y.to_le_bytes(),
            pressure_or_distance: pressure_or_distance.to_le_bytes(),
            contact_area_major: contact_area_major.to_le_bytes(),
            contact_area_minor: contact_area_minor.to_le_bytes(),
        };
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiSendTrackpadEvent(
    contact_count: u8,
    contacts: *const LiTrackpadContact,
    width: f32,
    height: f32,
    timestamp_ms: u32,
) -> c_int {
    if !is_initialized() {
        return -2;
    }

    // This is a protocol extension only supported with the Sloplight server
    if !has_sunshine_feature(LI_FF_TRACKPAD_EVENTS) {
        return LI_ERR_UNSUPPORTED;
    }

    let contact_count = contact_count.min(SS_TRACKPAD_MAX_CONTACTS as u8);
    let contacts = if contact_count == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(contacts, contact_count.into()) }
    };

    queue_packet(|holder| {
        holder.channel_id = CTRL_CHANNEL_TOUCH;

        // Frames that only move the same contacts can be dropped for a newer one;
        // contacts arriving or lifting can't
        let last_count = LAST_TRACKPAD_CONTACT_COUNT.swap(contact_count, Ordering::Relaxed);
        holder.enet_packet_flags = if contact_count == last_count && contact_count != 0 {
            0
        } else {
            ENET_PACKET_FLAG_RELIABLE
        };

        let mut packet = SsTrackpadPacket {
            header: make_header::<SsTrackpadPacket>(SS_TRACKPAD_MAGIC),
            contact_count,
            zero: [0; 3],
            width: width.to_le_bytes(),
            height: height.to_le_bytes(),
            contacts: [SsTrackpadContact {
                contact_id: 0,
                x: [0; 4],
                y: [0; 4],
            }; SS_TRACKPAD_MAX_CONTACTS],
            timestamp: timestamp_ms.to_le(),
        };
        for (packet_contact, contact) in packet.contacts.iter_mut().zip(contacts) {
            *packet_contact = SsTrackpadContact {
                contact_id: contact.contact_id.to_le(),
                x: contact.x.to_le_bytes(),
                y: contact.y.to_le_bytes(),
            };
        }
        holder.packet.trackpad = packet;
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendPenEvent(
    event_type: u8,
    tool_type: u8,
    pen_buttons: u8,
    x: f32,
    y: f32,
    pressure_or_distance: f32,
    contact_area_major: f32,
    contact_area_minor: f32,
    rotation: u16,
    tilt: u8,
) -> c_int {
    if !is_initialized() {
        return -2;
    }

    // This is a protocol extension only supported with Sunshine
    if !has_sunshine_feature(LI_FF_PEN_TOUCH_EVENTS) {
        return LI_ERR_UNSUPPORTED;
    }

    queue_packet(|holder| {
        holder.channel_id = CTRL_CHANNEL_PEN;

        // Allow move and hover events to be dropped if a newer one arrives (if no buttons or tool changed),
        // but don't allow state changing events like up/down/leave events to be dropped.
        let mut state = lock_state();
        holder.enet_packet_flags = if is_touch_event_batchable(event_type)
            && pen_buttons == state.pen_button_state
            && tool_type == state.pen_tool_type
        {
            0
        } else {
            ENET_PACKET_FLAG_RELIABLE
        };
        state.pen_button_state = pen_buttons;
        state.pen_tool_type = tool_type;
        drop(state);

        holder.packet.pen = SsPenPacket {
            header: make_header::<SsPenPacket>(SS_PEN_MAGIC),
            event_type,
            tool_type,
            pen_buttons,
            zero: [0],
            x: x.to_le_bytes(),
            y: y.to_le_bytes(),
            pressure_or_distance: pressure_or_distance.to_le_bytes(),
            rotation: rotation.to_le(),
            tilt,
            zero2: [0],
            contact_area_major: contact_area_major.to_le_bytes(),
            contact_area_minor: contact_area_minor.to_le_bytes(),
        };
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendControllerArrivalEvent(
    controller_number: u8,
    active_gamepad_mask: u16,
    r#type: u8,
    supported_button_flags: u32,
    capabilities: u16,
) -> c_int {
    if !is_initialized() {
        return -2;
    }

    // Sunshine supports up to 16 controllers
    let controller_number = controller_number % MAX_GAMEPADS as u8;

    let capabilities = if capabilities & LI_CCAP_DUAL_TOUCHPAD != 0 {
        capabilities | LI_CCAP_TOUCHPAD
    } else {
        capabilities
    };

    // The arrival event is only supported by Sunshine
    if is_sunshine() {
        let err = queue_packet(|holder| {
            holder.channel_id = CTRL_CHANNEL_GAMEPAD_BASE + controller_number;
            holder.enet_packet_flags = ENET_PACKET_FLAG_RELIABLE;
            holder.packet.controller_arrival = SsControllerArrivalPacket {
                header: make_header::<SsControllerArrivalPacket>(SS_CONTROLLER_ARRIVAL_MAGIC),
                controller_number,
                r#type,
                capabilities: capabilities.to_le(),
                supported_button_flags: supported_button_flags.to_le(),
            };
        });
        if err != LBQ_SUCCESS {
            return err;
        }
    }

    // Send a MC event just in case the host software doesn't support arrival events.
    LiSendMultiControllerEvent(controller_number, active_gamepad_mask, 0, 0, 0, 0, 0, 0, 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendControllerTouchEvent2(
    controller_number: u8,
    event_type: u8,
    touchpad_index: u8,
    pointer_id: u32,
    x: f32,
    y: f32,
    pressure: f32,
) -> c_int {
    if !is_initialized() {
        return -2;
    }

    // This is a protocol extension only supported with Sunshine
    if !has_sunshine_feature(LI_FF_CONTROLLER_TOUCH_EVENTS) {
        return LI_ERR_UNSUPPORTED;
    }

    // Sunshine supports up to 16 controllers
    let controller_number = controller_number % MAX_GAMEPADS as u8;

    queue_packet(|holder| {
        holder.channel_id = CTRL_CHANNEL_GAMEPAD_BASE + controller_number;

        // Allow move and hover events to be dropped if a newer one arrives, but don't allow
        // state changing events like up/down/leave events to be dropped.
        holder.enet_packet_flags = if is_touch_event_batchable(event_type) {
            0
        } else {
            ENET_PACKET_FLAG_RELIABLE
        };

        holder.packet.controller_touch = SsControllerTouchPacket {
            header: make_header::<SsControllerTouchPacket>(SS_CONTROLLER_TOUCH_MAGIC),
            controller_number,
            event_type,
            zero: 0,
            touchpad_index,
            pointer_id: pointer_id.to_le(),
            x: x.to_le_bytes(),
            y: y.to_le_bytes(),
            pressure: pressure.to_le_bytes(),
        };
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendControllerTouchEvent(
    controller_number: u8,
    event_type: u8,
    pointer_id: u32,
    x: f32,
    y: f32,
    pressure: f32,
) -> c_int {
    LiSendControllerTouchEvent2(controller_number, event_type, 0, pointer_id, x, y, pressure)
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendControllerMotionEvent(
    controller_number: u8,
    motion_type: u8,
    x: f32,
    y: f32,
    z: f32,
) -> c_int {
    if !is_initialized() {
        return -2;
    }

    if motion_type == 0 || motion_type as usize > MAX_MOTION_EVENTS {
        debug_assert!(false);
        return -3;
    }

    // This is a protocol extension only supported with Sunshine
    if !has_sunshine_feature(LI_FF_CONTROLLER_TOUCH_EVENTS) {
        return LI_ERR_UNSUPPORTED;
    }

    // Sunshine supports up to 16 controllers
    let controller_number = controller_number % MAX_GAMEPADS as u8;
    let sensor_index = (controller_number as usize, motion_type as usize - 1);

    let mut state = lock_state();
    let sensor = &mut state.sensor_states[sensor_index.0][sensor_index.1];
    sensor.x = x;
    sensor.y = y;
    sensor.z = z;

    if sensor.dirty {
        return 0;
    }

    sensor.dirty = true;
    drop(state);

    let err = queue_packet(|holder| {
        holder.channel_id = CTRL_CHANNEL_SENSOR_BASE + controller_number;
        holder.packet.controller_motion = SsControllerMotionPacket {
            header: make_header::<SsControllerMotionPacket>(SS_CONTROLLER_MOTION_MAGIC),
            controller_number,
            motion_type,
            zero: [0; 2],
            x: [0; 4],
            y: [0; 4],
            z: [0; 4],
        };
    });
    if err != LBQ_SUCCESS {
        lock_state().sensor_states[sensor_index.0][sensor_index.1].dirty = false;
    }
    err
}

#[unsafe(no_mangle)]
pub extern "C" fn LiSendControllerBatteryEvent(
    controller_number: u8,
    battery_state: u8,
    battery_percentage: u8,
) -> c_int {
    if !is_initialized() {
        return -2;
    }

    // This is a protocol extension only supported with Sunshine
    if !is_sunshine() {
        return LI_ERR_UNSUPPORTED;
    }

    // Sunshine supports up to 16 controllers
    let controller_number = controller_number % MAX_GAMEPADS as u8;

    queue_packet(|holder| {
        holder.channel_id = CTRL_CHANNEL_GAMEPAD_BASE + controller_number;
        holder.enet_packet_flags = ENET_PACKET_FLAG_RELIABLE;
        holder.packet.controller_battery = SsControllerBatteryPacket {
            header: make_header::<SsControllerBatteryPacket>(SS_CONTROLLER_BATTERY_MAGIC),
            controller_number,
            battery_state,
            battery_percentage,
            zero: [0],
        };
    })
}
