use std::{
    ffi::{c_int, c_void},
    mem, ptr,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    connection::{
        AddrLen, AppVersionQuad, EncryptionFeaturesEnabled, ListenerCallbacks, LocalAddr,
        NegotiatedVideoFormat, RemoteAddr, StreamConfig, VideoCallbacks, VideoPingPayload,
        VideoPortNumber,
    },
    limelight::{
        CAPABILITY_DIRECT_SUBMIT, CAPABILITY_PULL_RENDERER, ML_ERROR_NO_VIDEO_FRAME,
        ML_ERROR_NO_VIDEO_TRAFFIC, RtpVideoStats, VIDEO_FORMAT_MASK_PYROWAVE,
    },
    limelight_internal::{SS_ENC_VIDEO, UDP_RECV_POLL_TIMEOUT_MS},
    platform::{PltGetMicroseconds, PltGetMillis, limelog},
    platform_crypto::{
        ALGORITHM_AES_GCM, CIPHER_FLAG_NO_REPLAY_CHECK, CryptoContext, PltDecryptMessage,
    },
    platform_sockets::{
        INVALID_SOCKET, SO_RCVBUF, SOCK_QOS_TYPE_VIDEO, SOL_SOCKET, SockaddrLen, Socket,
        bindUdpSocket, closeSocket, connectTcpSocket, get_last_socket_error, get_last_socket_fail,
        getsockopt, recvUdpSocket, recvUdpSocketWithTimeout, sendto, set_port,
        setNonFatalRecvTimeoutMs, setSocketNonBlocking, shutdownTcpSocket,
    },
    platform_threads::{
        PltCreateThread, PltInterruptThread, PltIsThreadInterrupted, PltJoinThread,
        PltSleepMsInterruptible, PltThread,
    },
    rtp_video_queue::{
        RTPF_RET_QUEUED, RtpVideoQueue, RtpvAddPacket, RtpvCleanupQueue, RtpvExpirePendingFrame,
        RtpvGetCurrentFrameNumber, RtpvGetPendingFrameDeadlineUs, RtpvGetStats,
        RtpvInitializeQueue, RtpvPendingFrameDeadlineIsPrecise, RtpvQueueEntry,
    },
    video::{EncVideoHeader, MAX_RTP_HEADER_SIZE, RtpPacket, SsPing},
    video_depacketizer::{
        LiCompleteVideoFrame, LiWaitForNextVideoFrame, destroyVideoDepacketizer,
        initializeVideoDepacketizer, stopVideoDepacketizer,
    },
};

const FIRST_FRAME_TIMEOUT_SEC: c_int = 10;

static mut RTP_QUEUE: RtpVideoQueue = unsafe { mem::zeroed() };

static mut RTP_SOCKET: Socket = INVALID_SOCKET;
static mut FIRST_FRAME_SOCKET: Socket = INVALID_SOCKET;

static mut UDP_PING_THREAD: PltThread = unsafe { mem::zeroed() };
static mut RECEIVE_THREAD: PltThread = unsafe { mem::zeroed() };
static mut DECODER_THREAD: PltThread = unsafe { mem::zeroed() };

static RECEIVED_DATA_FROM_PEER: AtomicBool = AtomicBool::new(false);
static RECEIVED_FULL_FRAME: AtomicBool = AtomicBool::new(false);

fn uses_decoder_thread() -> bool {
    unsafe {
        VideoCallbacks.capabilities & (CAPABILITY_DIRECT_SUBMIT | CAPABILITY_PULL_RENDERER) == 0
    }
}

fn is_pyrowave() -> bool {
    unsafe { NegotiatedVideoFormat & VIDEO_FORMAT_MASK_PYROWAVE != 0 }
}

fn terminate_connection(error_code: c_int) {
    unsafe { ListenerCallbacks.connection_terminated.unwrap()(error_code) };
}

#[unsafe(no_mangle)]
pub extern "C" fn initializeVideoStream() {
    unsafe {
        initializeVideoDepacketizer(StreamConfig.packet_size);
        RtpvInitializeQueue(&raw mut RTP_QUEUE);
    }
    RECEIVED_DATA_FROM_PEER.store(false, Ordering::Relaxed);
    RECEIVED_FULL_FRAME.store(false, Ordering::Relaxed);
}

#[unsafe(no_mangle)]
pub extern "C" fn destroyVideoStream() {
    destroyVideoDepacketizer();
    unsafe { RtpvCleanupQueue(&raw mut RTP_QUEUE) };
}

unsafe extern "C" fn video_ping_thread_proc(_context: *mut c_void) {
    let legacy_ping_data = *b"PING";

    unsafe {
        debug_assert!(VideoPortNumber != 0);

        let mut saddr = RemoteAddr;
        set_port(&mut saddr, VideoPortNumber);

        // We do not check for errors here. Socket errors will be handled
        // on the read-side in the receive thread. This avoids potential
        // issues related to receiving ICMP port unreachable messages due
        // to sending a packet prior to the host PC binding to that port.
        let mut ping_count: u32 = 0;
        while !PltIsThreadInterrupted(&raw mut UDP_PING_THREAD) {
            let (data, length) = if VideoPingPayload.payload[0] != 0 {
                ping_count = ping_count.wrapping_add(1);
                VideoPingPayload.sequence_number = ping_count.to_be();
                (
                    (&raw const VideoPingPayload).cast::<u8>(),
                    mem::size_of::<SsPing>(),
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

fn get_receive_timeout_ms() -> c_int {
    let deadline_us = unsafe { RtpvGetPendingFrameDeadlineUs(&raw mut RTP_QUEUE) };
    if deadline_us == 0 {
        return UDP_RECV_POLL_TIMEOUT_MS;
    }
    let remaining_us = deadline_us.saturating_sub(unsafe { PltGetMicroseconds() });
    let timeout_ms = if unsafe { RtpvPendingFrameDeadlineIsPrecise(&raw mut RTP_QUEUE) } {
        // A poll can overshoot its millisecond timeout. Wake at
        // least a millisecond early and poll without blocking for
        // the remainder, so the frame still makes its slot.
        if remaining_us >= 2000 {
            (remaining_us - 1000) / 1000
        } else {
            0
        }
    } else {
        remaining_us.div_ceil(1000)
    };
    timeout_ms.min(UDP_RECV_POLL_TIMEOUT_MS as u64) as c_int
}

unsafe extern "C" fn video_receive_thread_proc(_context: *mut c_void) {
    unsafe {
        let encrypted = EncryptionFeaturesEnabled & SS_ENC_VIDEO != 0;
        let enc_header_size = if encrypted {
            mem::size_of::<EncVideoHeader>()
        } else {
            0
        };
        let decrypted_size = StreamConfig.packet_size as usize + MAX_RTP_HEADER_SIZE;
        let min_size = (mem::size_of::<RtpPacket>() + enc_header_size) as c_int;
        let receive_size = (decrypted_size + enc_header_size) as c_int;
        let buffer_size = decrypted_size + mem::size_of::<RtpvQueueEntry>();
        let mut buffer: *mut u8 = ptr::null_mut();
        let mut encrypted_buffer = vec![0u8; if encrypted { receive_size as usize } else { 0 }];
        let mut decryption_ctx = CryptoContext::default();
        let aes_key = StreamConfig.remote_input_aes_key;
        let mut first_data_time_ms = 0;

        let use_partial_frame_timeout =
            is_pyrowave() && setSocketNonBlocking(RTP_SOCKET, true) == 0;
        // The nonblocking helper polls only after draining a burst.
        // Otherwise, if SO_RCVTIMEO failed, use select() to wait.
        let use_select = !use_partial_frame_timeout
            && setNonFatalRecvTimeoutMs(RTP_SOCKET, UDP_RECV_POLL_TIMEOUT_MS) < 0;

        let mut waiting_for_video_ms: c_int = 0;
        while !PltIsThreadInterrupted(&raw mut RECEIVE_THREAD) {
            if buffer.is_null() {
                buffer = libc::malloc(buffer_size).cast();
                if buffer.is_null() {
                    limelog!(c"Video Receive: malloc() failed\n");
                    terminate_connection(-1);
                    break;
                }
            }

            let receive_buffer = if encrypted {
                encrypted_buffer.as_mut_ptr()
            } else {
                buffer
            };
            let mut err = if use_partial_frame_timeout {
                recvUdpSocketWithTimeout(
                    RTP_SOCKET,
                    receive_buffer.cast(),
                    receive_size,
                    get_receive_timeout_ms(),
                )
            } else {
                recvUdpSocket(
                    RTP_SOCKET,
                    receive_buffer.cast(),
                    receive_size,
                    use_select,
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            if err < 0 {
                limelog!(
                    c"Video Receive: recvUdpSocket() failed: %d\n",
                    get_last_socket_error()
                );
                terminate_connection(get_last_socket_fail());
                break;
            } else if err == 0 {
                if use_partial_frame_timeout {
                    RtpvExpirePendingFrame(&raw mut RTP_QUEUE, PltGetMicroseconds());
                }
                if !RECEIVED_DATA_FROM_PEER.load(Ordering::Relaxed) {
                    // If we wait many seconds without ever receiving a video packet,
                    // assume something is broken and terminate the connection.
                    waiting_for_video_ms += UDP_RECV_POLL_TIMEOUT_MS;
                    if waiting_for_video_ms >= FIRST_FRAME_TIMEOUT_SEC * 1000 {
                        limelog!(c"Terminating connection due to lack of video traffic\n");
                        terminate_connection(ML_ERROR_NO_VIDEO_TRAFFIC);
                        break;
                    }
                }

                continue;
            }

            if !RECEIVED_DATA_FROM_PEER.swap(true, Ordering::Relaxed) {
                limelog!(
                    c"Received first video packet after %d ms\n",
                    waiting_for_video_ms
                );

                first_data_time_ms = PltGetMillis();
            }

            if !RECEIVED_FULL_FRAME.load(Ordering::Relaxed)
                && PltGetMillis().wrapping_sub(first_data_time_ms)
                    >= FIRST_FRAME_TIMEOUT_SEC as u64 * 1000
            {
                limelog!(c"Terminating connection due to lack of a successful video frame\n");
                terminate_connection(ML_ERROR_NO_VIDEO_FRAME);
                break;
            }

            if err < min_size {
                continue;
            }

            if encrypted {
                let enc_header = encrypted_buffer
                    .as_ptr()
                    .cast::<EncVideoHeader>()
                    .read_unaligned();

                // If this frame is below our current frame number, discard it before decryption
                // to save CPU cycles decrypting FEC shards for a frame we already reassembled.
                //
                // Since this is happening _before_ decryption, this packet is not trusted yet.
                // It's imperative that we do not mutate any state based on this packet until
                // after it has been decrypted successfully!
                //
                // It's possible for an attacker to inject a fake packet that has any value of
                // header fields they want, however this provides them no benefit because we will
                // simply drop said packet here (if it's below the current frame number) or it
                // will pass this check and be dropped during decryption (if contents is tampered)
                // or after decryption in the RTP queue (if it's a replay of a previous authentic
                // packet from the host).
                //
                // In short, an attacker spoofing this value via MITM or sending malicious values
                // impersonating the host from off-link doesn't gain them anything. If they have
                // a true MITM, they can DoS our connection by just dropping all our traffic, so
                // tampering with packets to fail this check doesn't accomplish anything they
                // couldn't already do. If they're not on-link, we just throw their malicious
                // traffic away (as mentioned in the paragraph above) and continue accepting
                // legitmate video traffic.
                if enc_header.frame_number != 0
                    && u32::from_le(enc_header.frame_number)
                        < RtpvGetCurrentFrameNumber(&raw mut RTP_QUEUE)
                {
                    continue;
                }

                // Replay detection is handled by the check above and in the RTP queue
                if !PltDecryptMessage(
                    &mut decryption_ctx,
                    ALGORITHM_AES_GCM,
                    CIPHER_FLAG_NO_REPLAY_CHECK,
                    0,
                    0,
                    aes_key.as_ptr().cast(),
                    aes_key.len() as c_int,
                    enc_header.iv.as_ptr(),
                    enc_header.iv.len() as c_int,
                    enc_header.tag.as_ptr(),
                    enc_header.tag.len() as c_int,
                    encrypted_buffer.as_ptr().add(enc_header_size),
                    err - enc_header_size as c_int,
                    buffer,
                    &mut err,
                ) {
                    limelog!(c"Failed to decrypt video packet!\n");
                    continue;
                }
            }

            let packet = buffer.cast::<RtpPacket>();
            (*packet).sequence_number = u16::from_be((*packet).sequence_number);
            (*packet).timestamp = u32::from_be((*packet).timestamp);
            (*packet).ssrc = u32::from_be((*packet).ssrc);

            if RtpvAddPacket(
                &raw mut RTP_QUEUE,
                packet,
                err,
                buffer.add(decrypted_size).cast(),
            ) == RTPF_RET_QUEUED
            {
                buffer = ptr::null_mut();
            }
        }

        libc::free(buffer.cast());
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn notifyKeyFrameReceived() {
    RECEIVED_FULL_FRAME.store(true, Ordering::Relaxed);
}

unsafe extern "C" fn video_decoder_thread_proc(_context: *mut c_void) {
    unsafe {
        while !PltIsThreadInterrupted(&raw mut DECODER_THREAD) {
            let mut frame_handle = ptr::null_mut();
            let mut decode_unit = ptr::null_mut();
            if !LiWaitForNextVideoFrame(&mut frame_handle, &mut decode_unit) {
                return;
            }

            LiCompleteVideoFrame(
                frame_handle,
                VideoCallbacks.submit_decode_unit.unwrap()(decode_unit),
            );
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn stopVideoStream() {
    if !RECEIVED_DATA_FROM_PEER.load(Ordering::Relaxed) {
        limelog!(c"No video traffic was ever received from the host!\n");
    }

    unsafe {
        VideoCallbacks.stop.unwrap()();

        // Wake up client code that may be waiting on the decode unit queue
        stopVideoDepacketizer();

        PltInterruptThread(&raw mut UDP_PING_THREAD);
        PltInterruptThread(&raw mut RECEIVE_THREAD);
        if uses_decoder_thread() {
            PltInterruptThread(&raw mut DECODER_THREAD);
        }

        if FIRST_FRAME_SOCKET != INVALID_SOCKET {
            shutdownTcpSocket(FIRST_FRAME_SOCKET);
        }

        PltJoinThread(&raw mut UDP_PING_THREAD);
        PltJoinThread(&raw mut RECEIVE_THREAD);
        if uses_decoder_thread() {
            PltJoinThread(&raw mut DECODER_THREAD);
        }

        if FIRST_FRAME_SOCKET != INVALID_SOCKET {
            closeSocket(FIRST_FRAME_SOCKET);
            FIRST_FRAME_SOCKET = INVALID_SOCKET;
        }
        if RTP_SOCKET != INVALID_SOCKET {
            closeSocket(RTP_SOCKET);
            RTP_SOCKET = INVALID_SOCKET;
        }

        VideoCallbacks.cleanup.unwrap()();
    }
}

unsafe fn stop_receive_and_decoder_threads() {
    unsafe {
        VideoCallbacks.stop.unwrap()();
        stopVideoDepacketizer();
        PltInterruptThread(&raw mut RECEIVE_THREAD);
        if uses_decoder_thread() {
            PltInterruptThread(&raw mut DECODER_THREAD);
        }
        PltJoinThread(&raw mut RECEIVE_THREAD);
        if uses_decoder_thread() {
            PltJoinThread(&raw mut DECODER_THREAD);
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn startVideoStream(renderer_context: *mut c_void, dr_flags: c_int) -> c_int {
    unsafe {
        FIRST_FRAME_SOCKET = INVALID_SOCKET;

        // This must be called before the decoder thread starts submitting
        // decode units
        debug_assert!(NegotiatedVideoFormat != 0);
        let err = VideoCallbacks.setup.unwrap()(
            NegotiatedVideoFormat,
            StreamConfig.width,
            StreamConfig.height,
            StreamConfig.fps,
            renderer_context,
            dr_flags,
        );
        if err != 0 {
            return err;
        }

        // PyroWave frames are intra-coded at hundreds of Mbps; a 1080p120 or 4K60 frame
        // alone can approach 2048 packets, so keep several frames of headroom. Otherwise
        // 2048 packets should be large enough for all reasonable frame sizes (probably 2
        // or 3 frames) without using too much kernel memory with larger packet sizes.
        let requested_buffer_size = if is_pyrowave() { 8192 } else { 2048 }
            * (StreamConfig.packet_size + MAX_RTP_HEADER_SIZE as c_int);
        RTP_SOCKET = bindUdpSocket(
            RemoteAddr.ss_family.into(),
            &raw mut LocalAddr,
            AddrLen,
            requested_buffer_size,
            SOCK_QOS_TYPE_VIDEO,
        );
        if RTP_SOCKET == INVALID_SOCKET {
            VideoCallbacks.cleanup.unwrap()();
            return get_last_socket_error();
        }

        if is_pyrowave() {
            // A PyroWave frame can be hundreds of packets arriving at line rate.
            // Linux silently clamps SO_RCVBUF to net.core.rmem_max, and packets
            // beyond the clamped buffer are dropped by the kernel.
            let mut actual_buffer_size: c_int = 0;
            let mut len = mem::size_of::<c_int>() as SockaddrLen;
            if getsockopt(
                RTP_SOCKET,
                SOL_SOCKET,
                SO_RCVBUF,
                (&raw mut actual_buffer_size).cast(),
                &mut len,
            ) == 0
            {
                // Linux reports double the usable size to account for its overhead
                if cfg!(any(target_os = "linux", target_os = "android")) {
                    actual_buffer_size /= 2;
                }
                if actual_buffer_size < requested_buffer_size {
                    limelog!(
                        c"WARNING: video receive buffer is %d KB of %d KB requested; PyroWave frames may lose packets (on Linux, raise net.core.rmem_max)\n",
                        actual_buffer_size / 1024,
                        requested_buffer_size / 1024
                    );
                }
            }
        }

        VideoCallbacks.start.unwrap()();

        let err = PltCreateThread(
            c"VideoRecv".as_ptr(),
            video_receive_thread_proc,
            ptr::null_mut(),
            &raw mut RECEIVE_THREAD,
        );
        if err != 0 {
            VideoCallbacks.stop.unwrap()();
            closeSocket(RTP_SOCKET);
            VideoCallbacks.cleanup.unwrap()();
            return err;
        }

        if uses_decoder_thread() {
            let err = PltCreateThread(
                c"VideoDec".as_ptr(),
                video_decoder_thread_proc,
                ptr::null_mut(),
                &raw mut DECODER_THREAD,
            );
            if err != 0 {
                VideoCallbacks.stop.unwrap()();
                PltInterruptThread(&raw mut RECEIVE_THREAD);
                PltJoinThread(&raw mut RECEIVE_THREAD);
                closeSocket(RTP_SOCKET);
                VideoCallbacks.cleanup.unwrap()();
                return err;
            }
        }

        if AppVersionQuad[0] == 3 {
            // Connect this socket to open port 47998 for our ping thread
            FIRST_FRAME_SOCKET =
                connectTcpSocket(&raw mut RemoteAddr, AddrLen, 47996, FIRST_FRAME_TIMEOUT_SEC);
            if FIRST_FRAME_SOCKET == INVALID_SOCKET {
                stop_receive_and_decoder_threads();
                closeSocket(RTP_SOCKET);
                VideoCallbacks.cleanup.unwrap()();
                return get_last_socket_error();
            }
        }

        // Start pinging before reading the first frame so GFE knows where
        // to send UDP data
        let err = PltCreateThread(
            c"VideoPing".as_ptr(),
            video_ping_thread_proc,
            ptr::null_mut(),
            &raw mut UDP_PING_THREAD,
        );
        if err != 0 {
            stop_receive_and_decoder_threads();
            closeSocket(RTP_SOCKET);
            if FIRST_FRAME_SOCKET != INVALID_SOCKET {
                closeSocket(FIRST_FRAME_SOCKET);
                FIRST_FRAME_SOCKET = INVALID_SOCKET;
            }
            VideoCallbacks.cleanup.unwrap()();
            return err;
        }

        if AppVersionQuad[0] == 3 {
            // All that matters is that we close this socket.
            // This starts the flow of video on Gen 3 servers.
            closeSocket(FIRST_FRAME_SOCKET);
            FIRST_FRAME_SOCKET = INVALID_SOCKET;
        }

        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiGetRTPVideoStats(stats: *mut RtpVideoStats) {
    unsafe { RtpvGetStats(&raw mut RTP_QUEUE, stats) };
}
