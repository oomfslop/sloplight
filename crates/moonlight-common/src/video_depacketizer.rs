use std::{
    ffi::{c_char, c_int, c_uint, c_void},
    mem, ptr, slice,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{
    connection::{NegotiatedVideoFormat, StreamConfig, VideoCallbacks},
    control_stream::{LiGetCurrentHostDisplayHdrMode, LiRequestIdrFrame},
    control_stream::{connectionDetectedFrameLoss, connectionReceivedCompleteFrame},
    limelight::{
        BUFFER_TYPE_LOST, BUFFER_TYPE_PICDATA, BUFFER_TYPE_PPS, BUFFER_TYPE_RECORD_START,
        BUFFER_TYPE_SPS, BUFFER_TYPE_VPS, CAPABILITY_DIRECT_SUBMIT, COLORSPACE_REC_2020,
        DR_NEED_IDR, DR_OK, DecodeUnit, FRAME_TYPE_IDR, FRAME_TYPE_PFRAME, Lentry,
        VIDEO_FORMAT_MASK_H264, VIDEO_FORMAT_MASK_H265, VIDEO_FORMAT_MASK_PYROWAVE,
    },
    limelight_internal::{is_app_version_at_least, is_before24, is_before32, is_sunshine},
    linked_blocking_queue::{
        LBQ_BOUND_EXCEEDED, LBQ_INTERRUPTED, LBQ_SUCCESS, LbqDestroyLinkedBlockingQueue,
        LbqFlushQueueItems, LbqGetItemCount, LbqInitializeLinkedBlockingQueue, LbqOfferQueueItem,
        LbqPollQueueElement, LbqSignalQueueShutdown, LbqSignalQueueUserWake,
        LbqWaitForQueueElement, LinkedBlockingQueue, LinkedBlockingQueueEntry,
    },
    misc::isReferenceFrameInvalidationEnabled,
    platform::{PltGetMicroseconds, limelog},
    rtp_video_queue::RtpvQueueEntry,
    video::{
        FLAG_CONTAINS_PIC_DATA, FLAG_EOF, FLAG_EXTENSION, FLAG_SOF,
        NV_VIDEO_PACKET_EXTRA_FLAG_LTR_FRAME, NV_VIDEO_PACKET_EXTRA_FLAG_PYROWAVE_RECORD_START,
        NvVideoPacket, QueuedDecodeUnit, RtpPacket,
    },
    video_stream::notifyKeyFrameReceived,
};

#[repr(C)]
struct LentryInternal {
    entry: Lentry,
    alloc_ptr: *mut c_void,
}

struct State {
    nal_chain_head: *mut Lentry,
    nal_chain_tail: *mut Lentry,
    nal_chain_data_length: c_int,
    nal_chain_fragment_count: c_uint,
    next_frame_number: u32,
    start_frame_number: u32,
    waiting_for_next_successful_frame: bool,
    waiting_for_idr_frame: bool,
    waiting_for_ref_inval_frame: bool,
    last_packet_in_stream: u32,
    decoding_frame: bool,
    frame_type: c_int,
    last_packet_payload_length: u16,
    strict_idr_frame_wait: bool,
    synthetic_pts_base_us: u64,
    frame_host_processing_latency: u16,
    first_packet_receive_time_us: u64,
    first_packet_presentation_time: u64,
    first_packet_rtp_timestamp: u32,
    drop_state_pending: bool,
    pyrowave_critical_packets: u16,
    consecutive_frame_drops: c_uint,
}

unsafe impl Send for State {}

struct DirectSubmission {
    qdu: QueuedDecodeUnit,
    frame_number: c_int,
    frame_is_ltr: bool,
}

static STATE: Mutex<State> = Mutex::new(State {
    nal_chain_head: ptr::null_mut(),
    nal_chain_tail: ptr::null_mut(),
    nal_chain_data_length: 0,
    nal_chain_fragment_count: 0,
    next_frame_number: 0,
    start_frame_number: 0,
    waiting_for_next_successful_frame: false,
    waiting_for_idr_frame: false,
    waiting_for_ref_inval_frame: false,
    last_packet_in_stream: 0,
    decoding_frame: false,
    frame_type: 0,
    last_packet_payload_length: 0,
    strict_idr_frame_wait: false,
    synthetic_pts_base_us: 0,
    frame_host_processing_latency: 0,
    first_packet_receive_time_us: 0,
    first_packet_presentation_time: 0,
    first_packet_rtp_timestamp: 0,
    drop_state_pending: false,
    pyrowave_critical_packets: 0,
    consecutive_frame_drops: 0,
});
static IDR_FRAME_PROCESSED: AtomicBool = AtomicBool::new(false);
static mut DECODE_UNIT_QUEUE: LinkedBlockingQueue = unsafe { mem::zeroed() };

fn lock_state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap()
}

fn get_video_format() -> c_int {
    unsafe { NegotiatedVideoFormat }
}

fn is_annex_b_format() -> bool {
    get_video_format() & (VIDEO_FORMAT_MASK_H264 | VIDEO_FORMAT_MASK_H265) != 0
}

#[derive(Clone, Copy)]
struct BufferDesc<'a> {
    data: &'a [u8],
    offset: usize,
    length: usize,
}

impl BufferDesc<'_> {
    // This also ensures an additional byte for the NALU type exists after the start sequence
    fn get_annex_b_start_sequence_length(&self) -> Option<usize> {
        debug_assert!(is_annex_b_format());
        if self.length <= 3 {
            return None;
        }
        match self.data[self.offset..self.offset + 4] {
            [0, 0, 0, 1] if self.length > 4 => Some(4),
            [0, 0, 1, _] => Some(3),
            _ => None,
        }
    }

    fn get_nal_type(&self) -> Option<u8> {
        let header = self.data[self.offset + self.get_annex_b_start_sequence_length()?];
        if get_video_format() & VIDEO_FORMAT_MASK_H264 != 0 {
            Some(header & 0x1F)
        } else if get_video_format() & VIDEO_FORMAT_MASK_H265 != 0 {
            Some((header & 0x7E) >> 1)
        } else {
            debug_assert!(false);
            None
        }
    }

    fn is_nal_type(&self, h264_type: u8, hevc_type: u8) -> bool {
        let expected = if get_video_format() & VIDEO_FORMAT_MASK_H264 != 0 {
            h264_type
        } else {
            hevc_type
        };
        self.get_nal_type() == Some(expected)
    }

    fn is_access_unit_delimiter(&self) -> bool {
        self.is_nal_type(9, 35)
    }

    fn is_sei_nal(&self) -> bool {
        self.is_nal_type(6, 39)
    }

    fn is_seq_reference_frame_start(&self) -> bool {
        match self.get_nal_type() {
            Some(nal_type) if get_video_format() & VIDEO_FORMAT_MASK_H264 != 0 => nal_type == 5,
            Some(nal_type) => (16..=21).contains(&nal_type),
            None => false,
        }
    }

    fn skip_to_next_nal_or_end(&mut self) {
        if let Some(length) = self.get_annex_b_start_sequence_length() {
            self.offset += length;
            self.length -= length;
        }
        while self.get_annex_b_start_sequence_length().is_none() {
            if self.length == 0 {
                return;
            }
            self.offset += 1;
            self.length -= 1;
        }
    }
}

fn get_buffer_flags(data: &[u8]) -> c_int {
    if !is_annex_b_format() {
        return BUFFER_TYPE_PICDATA;
    }
    let buffer = BufferDesc {
        data,
        offset: 0,
        length: data.len(),
    };
    let h264 = get_video_format() & VIDEO_FORMAT_MASK_H264 != 0;
    match (h264, buffer.get_nal_type()) {
        (true, Some(7)) | (false, Some(33)) => BUFFER_TYPE_SPS,
        (true, Some(8)) | (false, Some(34)) => BUFFER_TYPE_PPS,
        (false, Some(32)) => BUFFER_TYPE_VPS,
        _ => BUFFER_TYPE_PICDATA,
    }
}

fn validate_decode_unit_for_playback(decode_unit: &DecodeUnit) {
    debug_assert!(!decode_unit.buffer_list.is_null());
    debug_assert!(decode_unit.full_length != 0);
    if decode_unit.frame_type != FRAME_TYPE_IDR {
        debug_assert!(decode_unit.frame_type == FRAME_TYPE_PFRAME);
        debug_assert!(unsafe { (*decode_unit.buffer_list).buffer_type } == BUFFER_TYPE_PICDATA);
        debug_assert!(IDR_FRAME_PROCESSED.load(Ordering::Acquire));
    }
}

unsafe fn complete_decode_unit_list(mut entry: *mut LinkedBlockingQueueEntry) {
    while !entry.is_null() {
        unsafe {
            let next = (*entry).flink;
            LiCompleteVideoFrame((*entry).data, -1000);
            entry = next;
        }
    }
}

impl State {
    fn cleanup_frame_state(&mut self) {
        while !self.nal_chain_head.is_null() {
            let entry = self.nal_chain_head.cast::<LentryInternal>();
            unsafe {
                self.nal_chain_head = (*entry).entry.next;
                libc::free((*entry).alloc_ptr);
            }
        }
        self.nal_chain_tail = ptr::null_mut();
        self.nal_chain_data_length = 0;
        self.nal_chain_fragment_count = 0;
    }

    fn drop_frame_state(&mut self) {
        debug_assert!(!self.decoding_frame);

        self.drop_state_pending = false;

        if self.strict_idr_frame_wait
            || !IDR_FRAME_PROCESSED.load(Ordering::Acquire)
            || self.waiting_for_idr_frame
            || (!self.nal_chain_head.is_null() && self.frame_type == FRAME_TYPE_IDR)
        {
            self.waiting_for_idr_frame = true;
            self.waiting_for_ref_inval_frame = false;
        } else {
            self.waiting_for_ref_inval_frame = true;
        }

        self.consecutive_frame_drops += 1;
        if self.consecutive_frame_drops == 120 {
            limelog!(c"Reached consecutive drop limit\n");
            self.consecutive_frame_drops = 0;
            self.waiting_for_idr_frame = true;
            self.waiting_for_ref_inval_frame = false;
            LiRequestIdrFrame();
        }

        self.cleanup_frame_state();
    }

    fn discard_corrupt_frame(&mut self, frame_index: u32) {
        self.decoding_frame = false;
        self.next_frame_number = frame_index.wrapping_add(1);
        self.drop_frame_state();
        if self.waiting_for_idr_frame {
            LiRequestIdrFrame();
        } else {
            connectionDetectedFrameLoss(self.start_frame_number, frame_index);
        }
    }

    // As an optimization, the packet buffer is reused as the LENTRY when existing_entry is set,
    // avoiding a malloc() and a memcpy() of the packet data.
    fn queue_fragment(
        &mut self,
        existing_entry: &mut *mut LentryInternal,
        payload: *mut c_char,
        data: &[u8],
        offset: usize,
        length: usize,
        buffer_type: Option<c_int>,
    ) -> bool {
        // Empty fragments carry no data. Avoid allocating one list entry per
        // zero-byte packet, which could bypass a byte-only frame limit.
        if length == 0 {
            return true;
        }
        // A conservative cap on one decoded compressed frame, independent of the
        // negotiated bitrate. Keep below INT_MAX because DECODE_UNIT.fullLength is int.
        // Per-fragment metadata/allocations are bounded too, even for adversarial tiny packets.
        let max_frame_size = 32 * 1024 * 1024;
        let current_length = self.nal_chain_data_length;
        if current_length < 0
            || current_length as usize > max_frame_size
            || length > max_frame_size - current_length as usize
            || self.nal_chain_fragment_count >= 65536
        {
            return false;
        }

        let fragment = &data[offset..offset + length];
        let buffer_type = buffer_type.unwrap_or_else(|| get_buffer_flags(fragment));

        let entry = if existing_entry.is_null() {
            let entry = unsafe { libc::malloc(mem::size_of::<LentryInternal>() + length) }
                .cast::<LentryInternal>();
            if entry.is_null() {
                return false;
            }
            unsafe {
                let copy = entry.add(1).cast::<c_char>();
                ptr::copy_nonoverlapping(fragment.as_ptr().cast(), copy, length);
                entry.write(LentryInternal {
                    entry: Lentry {
                        next: ptr::null_mut(),
                        data: copy,
                        length: length as c_int,
                        buffer_type,
                    },
                    alloc_ptr: entry.cast(),
                });
            }
            entry
        } else {
            let entry = mem::replace(existing_entry, ptr::null_mut());
            debug_assert!(!unsafe { (*entry).alloc_ptr }.is_null());
            unsafe {
                (*entry).entry = Lentry {
                    next: ptr::null_mut(),
                    data: payload.add(offset),
                    length: length as c_int,
                    buffer_type,
                };
            }
            entry
        };

        self.nal_chain_data_length += length as c_int;
        self.nal_chain_fragment_count += 1;

        let entry = entry.cast::<Lentry>();
        if self.nal_chain_tail.is_null() {
            debug_assert!(self.nal_chain_head.is_null());
            self.nal_chain_head = entry;
        } else {
            debug_assert!(!self.nal_chain_head.is_null());
            unsafe { (*self.nal_chain_tail).next = entry };
        }
        self.nal_chain_tail = entry;
        true
    }

    fn process_avc_hevc_rtp_payload_slow(
        &mut self,
        current_pos: &mut BufferDesc,
        payload: *mut c_char,
        existing_entry: &mut *mut LentryInternal,
    ) -> bool {
        debug_assert!(self.nal_chain_head.is_null());
        debug_assert!(self.nal_chain_tail.is_null());

        while current_pos.length != 0 {
            if current_pos.get_annex_b_start_sequence_length().is_none() {
                current_pos.skip_to_next_nal_or_end();
            }

            // Skip any prepended AUD or SEI NALUs. We may have padding between
            // these on IDR frames, so the check in the fast path is not
            // completely sufficient to handle that case.
            while current_pos.is_access_unit_delimiter() || current_pos.is_sei_nal() {
                current_pos.skip_to_next_nal_or_end();
            }

            let start = current_pos.offset;
            let contains_pic_data = current_pos.is_seq_reference_frame_start();
            if contains_pic_data {
                self.waiting_for_idr_frame = false;
                self.waiting_for_ref_inval_frame = false;
                self.waiting_for_next_successful_frame = false;
                self.frame_type = FRAME_TYPE_IDR;
            }

            current_pos.skip_to_next_nal_or_end();

            // The picture data is expected to extend to the end of the packet
            if contains_pic_data {
                while current_pos.length != 0 {
                    current_pos.skip_to_next_nal_or_end();
                }
            }

            // SPS, PPS, and VPS are copied so the packet buffer can be reused
            // for the picture data in the I-frame.
            let mut no_entry = ptr::null_mut();
            if !self.queue_fragment(
                if contains_pic_data {
                    existing_entry
                } else {
                    &mut no_entry
                },
                payload,
                current_pos.data,
                start,
                current_pos.offset - start,
                None,
            ) {
                return false;
            }
        }
        true
    }

    fn reassemble_frame(
        &mut self,
        frame_number: c_int,
        frame_is_ltr: bool,
    ) -> Option<DirectSubmission> {
        if self.nal_chain_head.is_null() {
            return None;
        }

        let direct_submit = unsafe { VideoCallbacks.capabilities } & CAPABILITY_DIRECT_SUBMIT != 0;
        let qdu = if direct_submit {
            ptr::null_mut()
        } else {
            let qdu = unsafe { libc::malloc(mem::size_of::<QueuedDecodeUnit>()) }
                .cast::<QueuedDecodeUnit>();
            if qdu.is_null() {
                // Do not keep this chain attached to the next frame or submit partial data later
                limelog!(c"Unable to allocate video decode unit\n");
                self.drop_frame_state();
                if self.waiting_for_idr_frame {
                    LiRequestIdrFrame();
                } else {
                    connectionDetectedFrameLoss(self.start_frame_number, frame_number as u32);
                }
                return None;
            }
            qdu
        };

        let enqueue_time_us = unsafe { PltGetMicroseconds() };
        // These might be wrong for a few frames during a transition between SDR and HDR,
        // but the effects shouldn't very noticable since that's an infrequent operation.
        let hdr_active = LiGetCurrentHostDisplayHdrMode();
        let colorspace = if hdr_active {
            COLORSPACE_REC_2020
        } else {
            unsafe { StreamConfig.color_space }
        } as u8;
        let frame_type = if unsafe { (*self.nal_chain_head).buffer_type } != BUFFER_TYPE_PICDATA
            || self.frame_type == FRAME_TYPE_IDR
        {
            notifyKeyFrameReceived();
            FRAME_TYPE_IDR
        } else {
            FRAME_TYPE_PFRAME
        };
        let decode_unit = DecodeUnit {
            frame_number,
            frame_type,
            frame_host_processing_latency: self.frame_host_processing_latency,
            receive_time_us: self.first_packet_receive_time_us,
            enqueue_time_us,
            presentation_time_us: self.first_packet_presentation_time,
            rtp_timestamp: self.first_packet_rtp_timestamp,
            full_length: self.nal_chain_data_length,
            buffer_list: self.nal_chain_head,
            hdr_active,
            colorspace,
            pyrowave_critical_packets: self.pyrowave_critical_packets,
        };
        let qdu_value = QueuedDecodeUnit {
            decode_unit,
            entry: LinkedBlockingQueueEntry {
                flink: ptr::null_mut(),
                blink: ptr::null_mut(),
                data: ptr::null_mut(),
            },
        };

        self.nal_chain_head = ptr::null_mut();
        self.nal_chain_tail = ptr::null_mut();
        self.nal_chain_data_length = 0;
        self.nal_chain_fragment_count = 0;

        if direct_submit {
            self.consecutive_frame_drops = 0;
            self.start_frame_number = self.next_frame_number;
            return Some(DirectSubmission {
                qdu: qdu_value,
                frame_number,
                frame_is_ltr,
            });
        }

        let err = unsafe {
            qdu.write(qdu_value);
            LbqOfferQueueItem(
                &raw mut DECODE_UNIT_QUEUE,
                qdu.cast(),
                &raw mut (*qdu).entry,
            )
        };
        if err != LBQ_SUCCESS {
            if err == LBQ_BOUND_EXCEEDED {
                limelog!(c"Video decode unit queue overflow\n");
            } else {
                limelog!(c"Failed to queue video decode unit: %d\n", err);
            }

            // RFI recovery is not supported here
            self.waiting_for_idr_frame = true;

            self.nal_chain_head = decode_unit.buffer_list;
            self.nal_chain_data_length = decode_unit.full_length;
            self.drop_frame_state();

            unsafe {
                libc::free(qdu.cast());
                complete_decode_unit_list(LbqFlushQueueItems(&raw mut DECODE_UNIT_QUEUE));
            }

            if err != LBQ_INTERRUPTED {
                LiRequestIdrFrame();
            }
            return None;
        }

        self.consecutive_frame_drops = 0;
        self.start_frame_number = self.next_frame_number;
        connectionReceivedCompleteFrame(frame_number as u32, frame_is_ltr);
        None
    }

    fn process_rtp_payload(
        &mut self,
        video_packet: NvVideoPacket,
        payload: *mut c_char,
        data: &[u8],
        queue_entry: &RtpvQueueEntry,
        existing_entry: &mut *mut LentryInternal,
    ) -> Option<DirectSubmission> {
        let stream_packet_index = (video_packet.stream_packet_index >> 8) & 0xFFFFFF;
        let fec_current_block_number = (video_packet.multi_fec_blocks >> 4) & 0x3;
        let fec_last_block_number = (video_packet.multi_fec_blocks >> 6) & 0x3;
        let frame_index = video_packet.frame_index;
        let flags = video_packet.flags;
        let extra_flags = video_packet.extra_flags;
        let frame_flags = flags & !FLAG_CONTAINS_PIC_DATA;
        let first_packet = (frame_flags == FLAG_SOF | FLAG_EOF || frame_flags == FLAG_SOF)
            && fec_current_block_number == 0;
        let last_packet =
            flags & FLAG_EOF != 0 && fec_current_block_number == fec_last_block_number;
        let mut current_pos = BufferDesc {
            data,
            offset: 0,
            length: data.len(),
        };

        // Drop packets from a previously corrupt frame
        if is_before32(frame_index, self.next_frame_number) {
            return None;
        }

        // The FEC queue can sometimes recover corrupt frames (see comments in RtpFecQueue).
        // It almost always detects them before they get to us, but in case it doesn't
        // the streamPacketIndex not matching correctly should find nearly all of the rest.
        let expected_stream_packet_index = self.last_packet_in_stream.wrapping_add(1) & 0xFFFFFF;
        if is_before24(stream_packet_index, expected_stream_packet_index)
            || (flags & FLAG_SOF == 0 && stream_packet_index != expected_stream_packet_index)
        {
            limelog!(c"Depacketizer detected corrupt frame: %u\n", frame_index);
            self.discard_corrupt_frame(frame_index);
            return None;
        }

        // Continuation packets must belong to a frame whose SOF was already seen.
        // A new SOF while a prior frame is unfinished is likewise invalid.
        let valid_packet = if first_packet {
            !self.decoding_frame
        } else {
            self.decoding_frame && frame_index == self.next_frame_number
        };
        if !valid_packet {
            limelog!(
                c"Depacketizer detected invalid frame start: %u\n",
                frame_index
            );
            self.discard_corrupt_frame(frame_index);
            return None;
        }

        if first_packet {
            if is_before32(self.next_frame_number, frame_index) {
                if self.next_frame_number.wrapping_add(1) == frame_index {
                    limelog!(
                        c"Network dropped 1 frame (frame %d)\n",
                        frame_index.wrapping_sub(1)
                    );
                } else {
                    limelog!(
                        c"Network dropped %d frames (frames %d to %d)\n",
                        frame_index.wrapping_sub(self.next_frame_number),
                        self.next_frame_number,
                        frame_index.wrapping_sub(1),
                    );
                }

                self.next_frame_number = frame_index;

                // Wait until next complete frame
                self.waiting_for_next_successful_frame = true;
                self.drop_frame_state();
            } else {
                debug_assert!(self.next_frame_number == frame_index);
            }

            self.decoding_frame = true;
            self.frame_type = FRAME_TYPE_PFRAME;
            let receive_time_us = queue_entry.receive_time_us;
            self.first_packet_receive_time_us = receive_time_us;

            // Some versions of Sunshine don't send a valid PTS, so we will
            // synthesize one using the receive time as the time base.
            if self.synthetic_pts_base_us == 0 {
                self.synthetic_pts_base_us = receive_time_us;
            }

            self.first_packet_presentation_time =
                if queue_entry.presentation_time_us == 0 && frame_index > 0 {
                    receive_time_us.wrapping_sub(self.synthetic_pts_base_us)
                } else {
                    queue_entry.presentation_time_us
                };

            self.first_packet_rtp_timestamp = queue_entry.rtp_timestamp;
        }

        self.last_packet_in_stream = stream_packet_index;

        let mut frame_header_size = 0;
        if first_packet && !data.is_empty() {
            if is_app_version_at_least(7, 1, 350) && data.len() >= 4 {
                match data[3] {
                    1 => {}
                    frame_kind @ (2 | 4 | 5) => {
                        // For other codecs, we trust the frame header rather than parsing the bitstream
                        // to determine if a given frame is an IDR frame.
                        if frame_kind == 2 && !is_annex_b_format() {
                            self.waiting_for_idr_frame = false;
                            self.waiting_for_next_successful_frame = false;
                            self.frame_type = FRAME_TYPE_IDR;
                        }
                        if self.waiting_for_ref_inval_frame {
                            limelog!(
                                c"Next post-invalidation frame is: %d (%s-frame)\n",
                                frame_index,
                                if frame_kind == 5 { c"P" } else { c"I" }.as_ptr(),
                            );
                            self.waiting_for_ref_inval_frame = false;
                            self.waiting_for_next_successful_frame = false;
                        }
                    }
                    104 => {}
                    frame_kind => {
                        limelog!(
                            c"Unrecognized frame type: %d",
                            frame_kind as c_char as c_int
                        )
                    }
                }
            } else if self.waiting_for_ref_inval_frame {
                // Hope for the best with older servers
                connectionDetectedFrameLoss(self.start_frame_number, frame_index.wrapping_sub(1));
                self.waiting_for_ref_inval_frame = false;
                self.waiting_for_next_successful_frame = false;
            }

            if is_sunshine() && data.len() >= 3 {
                self.frame_host_processing_latency = u16::from_le_bytes([data[1], data[2]]);
            }

            // Codecs like H.264 and HEVC handle the FEC trailing zero padding just fine, but other
            // codecs need the exact length encoded separately.
            if !is_annex_b_format() && data.len() >= 6 {
                self.last_packet_payload_length = u16::from_le_bytes([data[4], data[5]]);
            }

            // Vibeshine announces how many leading packets of a PyroWave frame hold its
            // coarsest wavelet level in the last two bytes of the short frame header
            self.pyrowave_critical_packets = 0;
            if get_video_format() & VIDEO_FORMAT_MASK_PYROWAVE != 0
                && data[0] == 0x01
                && data.len() >= 8
            {
                self.pyrowave_critical_packets = u16::from_le_bytes([data[6], data[7]]);
            }

            // Since 7.1.415, 0x01 as the first byte indicates the short 8 byte header
            let short_header = data[0] == 0x01;
            frame_header_size = if is_app_version_at_least(7, 1, 450) {
                if short_header { 8 } else { 44 }
            } else if is_app_version_at_least(7, 1, 446) {
                if short_header { 8 } else { 41 }
            } else if is_app_version_at_least(7, 1, 415) {
                if short_header { 8 } else { 24 }
            } else if is_app_version_at_least(7, 1, 350) {
                8
            } else if is_app_version_at_least(7, 1, 320) {
                12
            } else if is_app_version_at_least(5, 0, 0) {
                8
            } else {
                0
            };

            if current_pos.length >= frame_header_size {
                current_pos.offset += frame_header_size;
                current_pos.length -= frame_header_size;
            }

            if is_annex_b_format() {
                // If we aren't starting on a start prefix, something went wrong.
                // Try to recover by searching for one like most decoders do.
                if current_pos.get_annex_b_start_sequence_length().is_none() {
                    current_pos.skip_to_next_nal_or_end();
                }

                // Strip a prepended AUD NAL, other parts of this code can't handle it
                if current_pos.is_access_unit_delimiter() {
                    current_pos.skip_to_next_nal_or_end();
                }

                // There may be one or more SEI NAL units prepended to the
                // frame data *after* the (optional) AUD.
                while current_pos.is_sei_nal() {
                    current_pos.skip_to_next_nal_or_end();
                }
            }
        }

        let queued = if is_annex_b_format() {
            if first_packet && current_pos.is_nal_type(7, 32) {
                // SPS and PPS prefix is padded between NALs, so we must decode it with the slow path
                self.process_avc_hevc_rtp_payload_slow(&mut current_pos, payload, existing_entry)
            } else {
                // Intel's H.264 Media Foundation encoder prepends a PPS to each P-frame.
                // Skip it to avoid confusing clients.
                if first_packet && current_pos.is_nal_type(8, 34) {
                    current_pos.skip_to_next_nal_or_end();
                }
                self.queue_fragment(
                    existing_entry,
                    payload,
                    data,
                    current_pos.offset,
                    current_pos.length,
                    None,
                )
            }
        } else {
            // Other codecs may not be tolerant of trailing zero padding like
            // H.264/HEVC Annex B bitstream parsers are.
            if last_packet {
                // The payload length includes the frame header
                let payload_length = self.last_packet_payload_length as usize;
                if payload_length > frame_header_size
                    && payload_length - frame_header_size <= current_pos.length
                {
                    current_pos.length = payload_length - frame_header_size;
                } else {
                    if payload_length <= frame_header_size {
                        limelog!(
                            c"Invalid last payload length for header on frame %u: %u <= %u",
                            frame_index,
                            payload_length as c_uint,
                            frame_header_size as c_uint,
                        );
                    } else {
                        limelog!(
                            c"Invalid last payload length for packet size on frame %u: %u > %u",
                            frame_index,
                            (payload_length - frame_header_size) as c_uint,
                            current_pos.length as c_uint,
                        );
                    }

                    // Skip to the next frame and tell the host we lost this one
                    self.discard_corrupt_frame(frame_index);
                    return None;
                }
            }

            self.queue_fragment(
                existing_entry,
                payload,
                data,
                current_pos.offset,
                current_pos.length,
                if queue_entry.is_lost {
                    Some(BUFFER_TYPE_LOST)
                } else if get_video_format() & VIDEO_FORMAT_MASK_PYROWAVE != 0
                    && extra_flags & NV_VIDEO_PACKET_EXTRA_FLAG_PYROWAVE_RECORD_START != 0
                {
                    Some(BUFFER_TYPE_RECORD_START)
                } else {
                    None
                },
            )
        };
        if !queued {
            limelog!(
                c"Depacketizer rejected oversized or unallocatable frame: %u\n",
                frame_index
            );
            self.discard_corrupt_frame(frame_index);
            return None;
        }

        if !last_packet {
            return None;
        }

        self.decoding_frame = false;
        self.next_frame_number = frame_index.wrapping_add(1);

        // If this completed frame is itself an IDR frame, satisfy any concurrent
        // refresh request rather than discarding this IDR frame.
        if self.drop_state_pending
            && !self.nal_chain_head.is_null()
            && self.frame_type == FRAME_TYPE_IDR
        {
            self.drop_state_pending = false;
            self.waiting_for_idr_frame = false;
            self.waiting_for_ref_inval_frame = false;
        }

        if self.waiting_for_idr_frame || self.waiting_for_ref_inval_frame {
            // IDR wait takes priority over RFI wait (and an IDR frame will satisfy both)
            if self.waiting_for_idr_frame {
                limelog!(c"Waiting for IDR frame\n");

                // We wait for the first fully received frame after a loss to approximate
                // detection of the recovery of the network. Requesting an IDR frame while
                // the network is unstable will just contribute to congestion collapse.
                if self.waiting_for_next_successful_frame {
                    LiRequestIdrFrame();
                }
            } else {
                limelog!(c"Waiting for RFI frame\n");
                connectionDetectedFrameLoss(self.start_frame_number, frame_index);
            }

            self.waiting_for_next_successful_frame = false;
            self.drop_frame_state();
            return None;
        }

        debug_assert!(!self.waiting_for_next_successful_frame);

        // Pending state drops are carried out only at frame boundaries, since dropping
        // mid-frame would make the next non-SOF packet corrupt the depacketizer state.
        if self.drop_state_pending {
            self.drop_frame_state();
            return None;
        }

        self.reassemble_frame(
            frame_index as c_int,
            extra_flags & NV_VIDEO_PACKET_EXTRA_FLAG_LTR_FRAME != 0,
        )
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn initializeVideoDepacketizer(_pkt_size: c_int) {
    unsafe { LbqInitializeLinkedBlockingQueue(&raw mut DECODE_UNIT_QUEUE, 15) };

    let mut state = lock_state();
    state.next_frame_number = 1;
    state.start_frame_number = 0;
    state.waiting_for_next_successful_frame = false;
    state.waiting_for_idr_frame = true;
    state.waiting_for_ref_inval_frame = false;
    state.last_packet_in_stream = u32::MAX;
    state.decoding_frame = false;
    state.synthetic_pts_base_us = 0;
    state.frame_host_processing_latency = 0;
    state.first_packet_receive_time_us = 0;
    state.first_packet_presentation_time = 0;
    state.first_packet_rtp_timestamp = 0;
    state.last_packet_payload_length = 0;
    state.drop_state_pending = false;
    state.consecutive_frame_drops = 0;
    IDR_FRAME_PROCESSED.store(false, Ordering::Relaxed);
    state.pyrowave_critical_packets = 0;
    state.strict_idr_frame_wait = !isReferenceFrameInvalidationEnabled();
}

#[unsafe(no_mangle)]
pub extern "C" fn stopVideoDepacketizer() {
    unsafe { LbqSignalQueueShutdown(&raw mut DECODE_UNIT_QUEUE) };
}

#[unsafe(no_mangle)]
pub extern "C" fn destroyVideoDepacketizer() {
    unsafe { complete_decode_unit_list(LbqDestroyLinkedBlockingQueue(&raw mut DECODE_UNIT_QUEUE)) };
    lock_state().cleanup_frame_state();
}

unsafe fn take_next_video_frame(
    take: unsafe extern "C" fn(*mut LinkedBlockingQueue, *mut *mut c_void) -> c_int,
    frame_handle: *mut *mut c_void,
    decode_unit: *mut *mut DecodeUnit,
) -> bool {
    unsafe {
        let mut qdu = ptr::null_mut();
        if take(&raw mut DECODE_UNIT_QUEUE, &mut qdu) != LBQ_SUCCESS {
            return false;
        }
        let qdu = qdu.cast::<QueuedDecodeUnit>();
        validate_decode_unit_for_playback(&(*qdu).decode_unit);
        *frame_handle = qdu.cast();
        *decode_unit = &raw mut (*qdu).decode_unit;
        true
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiWaitForNextVideoFrame(
    frame_handle: *mut *mut c_void,
    decode_unit: *mut *mut DecodeUnit,
) -> bool {
    unsafe { take_next_video_frame(LbqWaitForQueueElement, frame_handle, decode_unit) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiPollNextVideoFrame(
    frame_handle: *mut *mut c_void,
    decode_unit: *mut *mut DecodeUnit,
) -> bool {
    unsafe { take_next_video_frame(LbqPollQueueElement, frame_handle, decode_unit) }
}

#[unsafe(no_mangle)]
pub extern "C" fn LiWakeWaitForVideoFrame() {
    unsafe { LbqSignalQueueUserWake(&raw mut DECODE_UNIT_QUEUE) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiCompleteVideoFrame(handle: *mut c_void, dr_status: c_int) {
    let qdu = handle.cast::<QueuedDecodeUnit>();
    unsafe {
        if dr_status == DR_NEED_IDR {
            limelog!(c"Requesting IDR frame on behalf of DR\n");
            requestDecoderRefresh();
        } else if dr_status == DR_OK && (*qdu).decode_unit.frame_type == FRAME_TYPE_IDR {
            // Reference frame invalidation is usable once an IDR frame was processed
            IDR_FRAME_PROCESSED.store(true, Ordering::Release);
        }

        while !(*qdu).decode_unit.buffer_list.is_null() {
            let entry = (*qdu).decode_unit.buffer_list.cast::<LentryInternal>();
            (*qdu).decode_unit.buffer_list = (*entry).entry.next;
            libc::free((*entry).alloc_ptr);
        }

        // Direct-submit decode units live on the submitting stack frame
        if VideoCallbacks.capabilities & CAPABILITY_DIRECT_SUBMIT == 0 {
            libc::free(qdu.cast());
        }
    }
}

// Dumps the decode unit queue and ensures the next frame submitted to the decoder will be
// an IDR frame
#[unsafe(no_mangle)]
pub extern "C" fn requestDecoderRefresh() {
    let flushed_entries = {
        let mut state = lock_state();
        state.waiting_for_idr_frame = true;
        state.waiting_for_ref_inval_frame = false;
        let flushed_entries = unsafe { LbqFlushQueueItems(&raw mut DECODE_UNIT_QUEUE) };
        // If the receive thread is currently mid-frame, defer dropping its state
        // until the frame boundary so continuation packets aren't invalidated.
        state.drop_state_pending = state.decoding_frame;
        flushed_entries
    };

    unsafe {
        complete_decode_unit_list(flushed_entries);
        LiRequestIdrFrame();
    }
}

// Called by the video RTP FEC queue to notify us of a lost frame
// if it determines the frame to be unrecoverable. This lets us
// avoid having to wait until the next received frame to determine
// that we lost a frame and submit an RFI request.
#[unsafe(no_mangle)]
pub extern "C" fn notifyFrameLost(frame_number: c_uint, speculative: bool) {
    let mut state = lock_state();

    // We may not invalidate frames that we've already received
    debug_assert!(frame_number >= state.start_frame_number);

    state.drop_frame_state();

    if !state.waiting_for_idr_frame {
        debug_assert!(state.waiting_for_ref_inval_frame);

        if speculative {
            limelog!(
                c"Sending speculative RFI request for predicted loss of frame %d\n",
                frame_number
            );
        } else {
            limelog!(
                c"Sending RFI request for unrecoverable frame %d\n",
                frame_number
            );
        }

        state.next_frame_number = frame_number.wrapping_add(1);
        connectionDetectedFrameLoss(state.start_frame_number, frame_number);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn queueRtpPacket(queue_entry_ptr: *mut RtpvQueueEntry) {
    const { assert!(mem::size_of::<LentryInternal>() <= mem::size_of::<RtpvQueueEntry>()) };

    unsafe {
        let queue_entry = queue_entry_ptr.read();
        debug_assert!(!queue_entry.is_parity);
        debug_assert!(queue_entry.receive_time_us != 0);

        let mut data_offset = mem::size_of::<RtpPacket>();
        if (*queue_entry.packet).header & FLAG_EXTENSION != 0 {
            data_offset += 4;
        }

        // The packet length was validated by the RtpVideoQueue
        debug_assert!(queue_entry.length as usize >= data_offset + mem::size_of::<NvVideoPacket>());

        // The RTPV_QUEUE_ENTRY is no longer needed, so its memory is reused to store
        // the LENTRY_INTERNAL for the packet buffer
        let mut existing_entry = queue_entry_ptr.cast::<LentryInternal>();
        (*existing_entry).alloc_ptr = queue_entry.packet.cast();

        let video_packet = queue_entry.packet.cast::<u8>().add(data_offset);
        let payload = video_packet.add(mem::size_of::<NvVideoPacket>());
        let data = slice::from_raw_parts(
            payload,
            queue_entry.length as usize - data_offset - mem::size_of::<NvVideoPacket>(),
        );

        let mut state = lock_state();
        if let Some(mut submission) = state.process_rtp_payload(
            video_packet.cast::<NvVideoPacket>().read_unaligned(),
            payload.cast(),
            data,
            &queue_entry,
            &mut existing_entry,
        ) {
            // Submit outside the state lock so DR_NEED_IDR -> requestDecoderRefresh() cannot deadlock
            drop(state);
            validate_decode_unit_for_playback(&submission.qdu.decode_unit);
            let dr_status =
                VideoCallbacks.submit_decode_unit.unwrap()(&raw mut submission.qdu.decode_unit);
            LiCompleteVideoFrame((&raw mut submission.qdu).cast(), dr_status);
            state = lock_state();
            connectionReceivedCompleteFrame(
                submission.frame_number as u32,
                submission.frame_is_ltr,
            );
        }
        drop(state);

        if !existing_entry.is_null() {
            libc::free((*existing_entry).alloc_ptr);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn LiGetPendingVideoFrames() -> c_int {
    unsafe { LbqGetItemCount(&raw mut DECODE_UNIT_QUEUE) }
}
