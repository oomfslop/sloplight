use std::{
    ffi::{c_char, c_int, c_uint, c_void},
    mem::{self, offset_of},
    ptr, slice,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU16, AtomicU32, Ordering::Relaxed},
};

use crate::{
    connection::{
        AddrLen, AudioCallbacks, AudioEncryptionEnabled, AudioPacketDuration, AudioPingPayload,
        AudioPortNumber, HighQualityOpusConfig, HighQualitySurroundEnabled,
        HighQualitySurroundSupported, ListenerCallbacks, LocalAddr, NormalQualityOpusConfig,
        RemoteAddr, StreamConfig,
    },
    limelight::{CAPABILITY_DIRECT_SUBMIT, RtpAudioStats},
    limelight_internal::{UDP_RECV_POLL_TIMEOUT_MS, is_sunshine},
    linked_blocking_queue::{
        LBQ_BOUND_EXCEEDED, LBQ_SUCCESS, LbqDestroyLinkedBlockingQueue, LbqFlushQueueItems,
        LbqGetItemCount, LbqInitializeLinkedBlockingQueue, LbqOfferQueueItem,
        LbqSignalQueueShutdown, LbqWaitForQueueElement, LinkedBlockingQueue,
        LinkedBlockingQueueEntry,
    },
    platform::limelog,
    platform_crypto::{
        ALGORITHM_AES_CBC, CIPHER_FLAG_FINISH, CIPHER_FLAG_RESET_IV, CryptoContext,
        PltCreateCryptoContext, PltDecryptMessage, PltDestroyCryptoContext,
    },
    platform_sockets::{
        INVALID_SOCKET, SOCK_QOS_TYPE_AUDIO, Socket, bindUdpSocket, closeSocket,
        get_last_socket_error, get_last_socket_fail, recvUdpSocket, sendto, set_port,
        setNonFatalRecvTimeoutMs,
    },
    platform_threads::{
        PltCreateThread, PltInterruptThread, PltIsThreadInterrupted, PltJoinThread,
        PltSleepMsInterruptible, PltThread,
    },
    rtp_audio_queue::{
        RTPQ_RET_HANDLE_NOW, RTPQ_RET_PACKET_READY, RtpAudioQueue, RtpaAddPacket, RtpaCleanupQueue,
        RtpaGetQueuedPacket, RtpaGetStats, RtpaInitializeQueue,
    },
    video::{RtpPacket, SsPing},
};

const MAX_PACKET_SIZE: usize = 1400;

#[repr(C)]
struct QueuedAudioPacket {
    lentry: LinkedBlockingQueueEntry,
    size: c_int,
    data: [u8; MAX_PACKET_SIZE],
}

static mut RTP_SOCKET: Socket = INVALID_SOCKET;
static mut PACKET_QUEUE: LinkedBlockingQueue = unsafe { mem::zeroed() };
static mut RTP_AUDIO_QUEUE: RtpAudioQueue = unsafe { mem::zeroed() };
static mut UDP_PING_THREAD: PltThread = unsafe { mem::zeroed() };
static mut RECEIVE_THREAD: PltThread = unsafe { mem::zeroed() };
static mut DECODER_THREAD: PltThread = unsafe { mem::zeroed() };

static AUDIO_DECRYPTION_CTX: AtomicPtr<CryptoContext> = AtomicPtr::new(ptr::null_mut());
static AV_RI_KEY_ID: AtomicU32 = AtomicU32::new(0);
static LAST_SEQ: AtomicU16 = AtomicU16::new(0);
static PING_THREAD_STARTED: AtomicBool = AtomicBool::new(false);
static RECEIVED_DATA_FROM_PEER: AtomicBool = AtomicBool::new(false);
static OPUS_HEADER_BYTE: AtomicU8 = AtomicU8::new(0);

fn is_direct_submit() -> bool {
    (unsafe { AudioCallbacks.capabilities } & CAPABILITY_DIRECT_SUBMIT) != 0
}

fn play_sample(data: *mut c_char, length: c_int) {
    unsafe { AudioCallbacks.decode_and_play_sample.unwrap()(data, length) };
}

unsafe extern "C" fn audio_ping_thread_proc(_context: *mut c_void) {
    let legacy_ping_data = *b"PING";

    debug_assert!(unsafe { AudioPortNumber } != 0);

    let mut saddr = unsafe { RemoteAddr };
    set_port(&mut saddr, unsafe { AudioPortNumber });

    // We do not check for errors here. Socket errors will be handled
    // on the read-side in ReceiveThreadProc(). This avoids potential
    // issues related to receiving ICMP port unreachable messages due
    // to sending a packet prior to the host PC binding to that port.
    let mut ping_count = 0u32;
    while !unsafe { PltIsThreadInterrupted(&raw mut UDP_PING_THREAD) } {
        unsafe {
            let (data, length) = if AudioPingPayload.payload[0] != 0 {
                ping_count = ping_count.wrapping_add(1);
                AudioPingPayload.sequence_number = ping_count.to_be();
                (
                    (&raw const AudioPingPayload).cast::<u8>(),
                    size_of::<SsPing>(),
                )
            } else {
                (legacy_ping_data.as_ptr(), legacy_ping_data.len())
            };
            sendto(
                RTP_SOCKET,
                data.cast(),
                length as _,
                0,
                (&raw const saddr).cast(),
                AddrLen,
            );

            PltSleepMsInterruptible(&raw mut UDP_PING_THREAD, 500);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn initializeAudioStream() -> c_int {
    unsafe {
        // Wi-Fi stalls deliver 100+ ms of packets in one burst, faster than the
        // decoder thread wakes; the renderer decides what to keep
        LbqInitializeLinkedBlockingQueue(&raw mut PACKET_QUEUE, 100);
        RtpaInitializeQueue(&raw mut RTP_AUDIO_QUEUE);
    }
    LAST_SEQ.store(0, Relaxed);
    RECEIVED_DATA_FROM_PEER.store(false, Relaxed);
    PING_THREAD_STARTED.store(false, Relaxed);
    AUDIO_DECRYPTION_CTX.store(PltCreateCryptoContext(0), Relaxed);
    OPUS_HEADER_BYTE.store(0, Relaxed);

    let iv = unsafe { StreamConfig.remote_input_aes_iv };
    AV_RI_KEY_ID.store(
        u32::from_be_bytes([iv[0] as u8, iv[1] as u8, iv[2] as u8, iv[3] as u8]),
        Relaxed,
    );

    0
}

#[unsafe(no_mangle)]
pub extern "C" fn notifyAudioPortNegotiationComplete() -> c_int {
    debug_assert!(!PING_THREAD_STARTED.load(Relaxed));
    debug_assert!(unsafe { AudioPortNumber } != 0);

    unsafe {
        // For GFE 3.22 compatibility, we must start the audio ping thread before the RTSP handshake.
        // It will not reply to our RTSP PLAY request until the audio ping has been received.
        RTP_SOCKET = bindUdpSocket(
            RemoteAddr.ss_family as c_int,
            &raw mut LocalAddr,
            AddrLen,
            0,
            SOCK_QOS_TYPE_AUDIO,
        );
        if RTP_SOCKET == INVALID_SOCKET {
            return get_last_socket_fail();
        }

        // We may receive audio before our threads are started, but that's okay. We'll
        // drop the first 1 second of audio packets to catch up with the backlog.
        let err = PltCreateThread(
            c"AudioPing".as_ptr(),
            audio_ping_thread_proc,
            ptr::null_mut(),
            &raw mut UDP_PING_THREAD,
        );
        if err != 0 {
            return err;
        }
    }

    PING_THREAD_STARTED.store(true, Relaxed);
    0
}

unsafe fn free_packet_list(mut entry: *mut LinkedBlockingQueueEntry) {
    while !entry.is_null() {
        unsafe {
            let next = (*entry).flink;
            // The entry is stored within the data allocation
            libc::free((*entry).data);
            entry = next;
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn destroyAudioStream() {
    unsafe {
        if RTP_SOCKET != INVALID_SOCKET {
            if PING_THREAD_STARTED.load(Relaxed) {
                PltInterruptThread(&raw mut UDP_PING_THREAD);
                PltJoinThread(&raw mut UDP_PING_THREAD);
            }

            closeSocket(RTP_SOCKET);
            RTP_SOCKET = INVALID_SOCKET;
        }

        PltDestroyCryptoContext(AUDIO_DECRYPTION_CTX.load(Relaxed));
        free_packet_list(LbqDestroyLinkedBlockingQueue(&raw mut PACKET_QUEUE));
        RtpaCleanupQueue(&raw mut RTP_AUDIO_QUEUE);
    }
}

unsafe fn queue_packet_to_lbq(packet: *mut QueuedAudioPacket) -> bool {
    loop {
        let err = unsafe {
            LbqOfferQueueItem(
                &raw mut PACKET_QUEUE,
                packet.cast(),
                &raw mut (*packet).lentry,
            )
        };
        if err != LBQ_BOUND_EXCEEDED {
            return err == LBQ_SUCCESS;
        }
        limelog!(c"Audio packet queue overflow\n");
        unsafe { free_packet_list(LbqFlushQueueItems(&raw mut PACKET_QUEUE)) };
    }
}

fn check_opus_header(first_byte: u8) {
    if cfg!(debug_assertions) {
        match OPUS_HEADER_BYTE.load(Relaxed) {
            0 => {
                OPUS_HEADER_BYTE.store(first_byte, Relaxed);
                debug_assert!(first_byte != 0);
            }
            // Opus header should stay constant for the entire stream.
            // If it doesn't, it may indicate that the RtpAudioQueue
            // incorrectly recovered a data shard or the decryption
            // of the audio packet failed. Sunshine violates this for
            // surround sound in some cases, so just ignore it.
            header => debug_assert!(first_byte == header || is_sunshine()),
        }
    }
}

unsafe fn decode_input_data(packet: *mut QueuedAudioPacket) {
    let size = unsafe { (*packet).size } as usize;

    // If the packet size is zero, this is a placeholder for a missing
    // packet. Trigger packet loss concealment logic in libopus by
    // invoking the decoder with a NULL buffer.
    if size == 0 {
        let last_seq = LAST_SEQ.load(Relaxed);
        if last_seq != 0 {
            LAST_SEQ.store(last_seq.wrapping_add(1), Relaxed);
        }
        play_sample(ptr::null_mut(), 0);
        return;
    }

    let data = unsafe { slice::from_raw_parts_mut((&raw mut (*packet).data).cast::<u8>(), size) };
    let sequence_number = u16::from_ne_bytes([data[2], data[3]]);
    let last_seq = LAST_SEQ.load(Relaxed);
    if last_seq != 0 && last_seq.wrapping_add(1) != sequence_number {
        limelog!(
            c"Network dropped audio data (expected %d, but received %d)\n",
            c_int::from(last_seq) + 1,
            c_int::from(sequence_number)
        );

        // Conceal whole lost FEC blocks and flushed packets too, so the
        // renderer's timeline matches the host's
        let missing = sequence_number.wrapping_sub(last_seq).wrapping_sub(1);
        if c_int::from(missing) <= 500 / unsafe { AudioPacketDuration } {
            for _ in 0..missing {
                play_sample(ptr::null_mut(), 0);
            }
        }
    }
    LAST_SEQ.store(sequence_number, Relaxed);

    let payload = &mut data[size_of::<RtpPacket>()..];
    if unsafe { AudioEncryptionEnabled } {
        // We must have room for the AES padding which may be written to the buffer
        let mut decrypted_opus_data = [0u8; (MAX_PACKET_SIZE / 16 + 1) * 16];
        debug_assert!(payload.len() <= MAX_PACKET_SIZE);

        // The IV is the avkeyid (equivalent to the rikeyid) +
        // the RTP sequence number, in big endian.
        let iv_seq = AV_RI_KEY_ID
            .load(Relaxed)
            .wrapping_add(c_uint::from(sequence_number));
        let mut iv = [0u8; 16];
        iv[..4].copy_from_slice(&iv_seq.to_be_bytes());

        let mut data_length = payload.len() as c_int;
        let key = unsafe { StreamConfig.remote_input_aes_key };
        let decrypted = unsafe {
            PltDecryptMessage(
                AUDIO_DECRYPTION_CTX.load(Relaxed),
                ALGORITHM_AES_CBC,
                CIPHER_FLAG_RESET_IV | CIPHER_FLAG_FINISH,
                0,
                iv_seq.to_be(),
                key.as_ptr().cast(),
                key.len() as c_int,
                iv.as_ptr(),
                iv.len() as c_int,
                ptr::null(),
                0,
                payload.as_ptr(),
                data_length,
                decrypted_opus_data.as_mut_ptr(),
                &mut data_length,
            )
        };
        if !decrypted {
            limelog!(
                c"Failed to decrypt audio packet (sequence number: %u)\n",
                c_uint::from(sequence_number)
            );
            debug_assert!(false);
            return;
        }

        if data_length == 0 {
            debug_assert!(false);
            return;
        }

        check_opus_header(decrypted_opus_data[0]);
        play_sample(decrypted_opus_data.as_mut_ptr().cast(), data_length);
    } else {
        if payload.is_empty() {
            debug_assert!(false);
            return;
        }

        check_opus_header(payload[0]);
        play_sample(payload.as_mut_ptr().cast(), payload.len() as c_int);
    }
}

unsafe extern "C" fn audio_receive_thread_proc(_context: *mut c_void) {
    let packet_duration = unsafe { AudioPacketDuration };
    let direct_submit = is_direct_submit();
    let mut packets_to_drop = (500 / packet_duration) as u32;
    let mut waiting_for_audio_ms: c_int = 0;
    let mut packet: *mut QueuedAudioPacket = ptr::null_mut();

    unsafe {
        let use_select = setNonFatalRecvTimeoutMs(RTP_SOCKET, UDP_RECV_POLL_TIMEOUT_MS) < 0;

        'receive: while !PltIsThreadInterrupted(&raw mut RECEIVE_THREAD) {
            if packet.is_null() {
                packet = libc::malloc(size_of::<QueuedAudioPacket>()).cast();
                if packet.is_null() {
                    limelog!(c"Audio Receive: malloc() failed\n");
                    ListenerCallbacks.connection_terminated.unwrap()(-1);
                    break;
                }
            }

            let size = recvUdpSocket(
                RTP_SOCKET,
                (&raw mut (*packet).data).cast(),
                MAX_PACKET_SIZE as c_int,
                use_select,
                ptr::null_mut(),
                ptr::null_mut(),
            );
            (*packet).size = size;
            if size < 0 {
                limelog!(
                    c"Audio Receive: recvUdpSocket() failed: %d\n",
                    get_last_socket_error()
                );
                ListenerCallbacks.connection_terminated.unwrap()(get_last_socket_fail());
                break;
            } else if size == 0 {
                if !RECEIVED_DATA_FROM_PEER.load(Relaxed) {
                    waiting_for_audio_ms += UDP_RECV_POLL_TIMEOUT_MS;
                } else {
                    // If we hit this path, there are no queued audio packets on the host PC,
                    // so we don't need to drop anything.
                    packets_to_drop = 0;
                }
                continue;
            }

            if size < size_of::<RtpPacket>() as c_int {
                continue;
            }

            let rtp = (&raw mut (*packet).data).cast::<RtpPacket>();

            if !RECEIVED_DATA_FROM_PEER.swap(true, Relaxed) {
                limelog!(
                    c"Received first audio packet after %d ms\n",
                    waiting_for_audio_ms
                );
                limelog!(
                    c"Initial audio resync period: %d milliseconds\n",
                    packets_to_drop.wrapping_mul(packet_duration as u32)
                );
            }

            // GFE accumulates audio samples before we are ready to receive them, so
            // we will drop the ones that arrived before the receive thread was ready.
            if packets_to_drop > 0 {
                // Only count actual audio data (not FEC) in the packets to drop calculation
                if (*rtp).packet_type == 97 {
                    packets_to_drop -= 1;
                }
                continue;
            }

            (*rtp).sequence_number = u16::from_be((*rtp).sequence_number);
            (*rtp).timestamp = u32::from_be((*rtp).timestamp);
            (*rtp).ssrc = u32::from_be((*rtp).ssrc);

            let queue_status = RtpaAddPacket(&raw mut RTP_AUDIO_QUEUE, rtp, size as u16);
            if queue_status == RTPQ_RET_HANDLE_NOW {
                if direct_submit {
                    decode_input_data(packet);
                } else if queue_packet_to_lbq(packet) {
                    packet = ptr::null_mut();
                } else {
                    break;
                }
            } else if queue_status & RTPQ_RET_PACKET_READY != 0 {
                loop {
                    let mut length = 0u16;
                    let queued_packet = RtpaGetQueuedPacket(
                        &raw mut RTP_AUDIO_QUEUE,
                        offset_of!(QueuedAudioPacket, data) as u16,
                        &mut length,
                    )
                    .cast::<QueuedAudioPacket>();
                    if queued_packet.is_null() {
                        break;
                    }
                    (*queued_packet).size = c_int::from(length);

                    if direct_submit {
                        decode_input_data(queued_packet);
                        libc::free(queued_packet.cast());
                    } else if !queue_packet_to_lbq(queued_packet) {
                        libc::free(queued_packet.cast());
                        break 'receive;
                    }
                }
            }
        }

        libc::free(packet.cast());
    }
}

unsafe extern "C" fn audio_decoder_thread_proc(_context: *mut c_void) {
    unsafe {
        while !PltIsThreadInterrupted(&raw mut DECODER_THREAD) {
            let mut packet: *mut QueuedAudioPacket = ptr::null_mut();
            if LbqWaitForQueueElement(&raw mut PACKET_QUEUE, (&raw mut packet).cast())
                != LBQ_SUCCESS
            {
                return;
            }

            decode_input_data(packet);

            libc::free(packet.cast());
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn stopAudioStream() {
    if !RECEIVED_DATA_FROM_PEER.load(Relaxed) {
        limelog!(c"No audio traffic was ever received from the host!\n");
    }

    unsafe {
        AudioCallbacks.stop.unwrap()();

        PltInterruptThread(&raw mut RECEIVE_THREAD);
        if !is_direct_submit() {
            LbqSignalQueueShutdown(&raw mut PACKET_QUEUE);
            PltInterruptThread(&raw mut DECODER_THREAD);
        }

        PltJoinThread(&raw mut RECEIVE_THREAD);
        if !is_direct_submit() {
            PltJoinThread(&raw mut DECODER_THREAD);
        }

        AudioCallbacks.cleanup.unwrap()();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn startAudioStream(audio_context: *mut c_void, ar_flags: c_int) -> c_int {
    unsafe {
        let mut chosen_config = if HighQualitySurroundEnabled {
            debug_assert!(HighQualitySurroundSupported);
            HighQualityOpusConfig
        } else {
            NormalQualityOpusConfig
        };
        debug_assert!(chosen_config.channel_count != 0);
        debug_assert!(chosen_config.streams != 0);

        chosen_config.samples_per_frame = 48 * AudioPacketDuration;

        let err = AudioCallbacks.init.unwrap()(
            StreamConfig.audio_configuration,
            &mut chosen_config,
            audio_context,
            ar_flags,
        );
        if err != 0 {
            return err;
        }

        AudioCallbacks.start.unwrap()();

        let err = PltCreateThread(
            c"AudioRecv".as_ptr(),
            audio_receive_thread_proc,
            ptr::null_mut(),
            &raw mut RECEIVE_THREAD,
        );
        if err != 0 {
            AudioCallbacks.stop.unwrap()();
            AudioCallbacks.cleanup.unwrap()();
            return err;
        }

        if !is_direct_submit() {
            let err = PltCreateThread(
                c"AudioDec".as_ptr(),
                audio_decoder_thread_proc,
                ptr::null_mut(),
                &raw mut DECODER_THREAD,
            );
            if err != 0 {
                AudioCallbacks.stop.unwrap()();
                PltInterruptThread(&raw mut RECEIVE_THREAD);
                PltJoinThread(&raw mut RECEIVE_THREAD);
                AudioCallbacks.cleanup.unwrap()();
                return err;
            }
        }
    }

    0
}

#[unsafe(no_mangle)]
pub extern "C" fn LiGetPendingAudioFrames() -> c_int {
    unsafe { LbqGetItemCount(&raw mut PACKET_QUEUE) }
}

#[unsafe(no_mangle)]
pub extern "C" fn LiGetPendingAudioDuration() -> c_int {
    LiGetPendingAudioFrames() * unsafe { AudioPacketDuration }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiGetRTPAudioStats(stats: *mut RtpAudioStats) {
    unsafe { RtpaGetStats(&raw mut RTP_AUDIO_QUEUE, stats) };
}
