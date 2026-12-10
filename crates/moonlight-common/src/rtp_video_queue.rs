use std::{
    ffi::{CStr, c_int, c_uint},
    ptr,
    sync::atomic::{AtomicU32, Ordering},
};

use crate::{
    connection::{AppVersionQuad, NegotiatedVideoFormat, StreamConfig},
    control_stream::{connectionSawFrame, connectionSendFrameFecStatus},
    limelight::{RtpVideoStats, VIDEO_FORMAT_MASK_PYROWAVE},
    limelight_internal::{is_app_version_at_least, is_before16, is_before32},
    misc::isReferenceFrameInvalidationEnabled,
    nanors::{reed_solomon_decode, reed_solomon_init, reed_solomon_new, reed_solomon_release},
    platform::{PltGetMicroseconds, limelog},
    video::{
        FLAG_CONTAINS_PIC_DATA, FLAG_EOF, FLAG_EXTENSION, FLAG_SOF, MAX_RTP_HEADER_SIZE,
        NV_VIDEO_PACKET_EXTRA_FLAG_PYROWAVE_RECORD_START, NvVideoPacket, RtpPacket,
        SsFrameFecStatus,
    },
    video_depacketizer::{notifyFrameLost, queueRtpPacket},
};

// Don't try speculative RFI for 5 minutes after seeing
// an out of order packet or incorrect prediction
const SPECULATIVE_RFI_COOLDOWN_PERIOD_US: u64 = 300000000;

// After the final data packet of an unprotected PyroWave block arrives, give
// interior holes a short reorder interval before delivering the usable frame.
const PYROWAVE_PACKET_SILENCE_US: u64 = 1000;

// Once the block's final data packet has arrived and the client's on-time
// deadline has passed, shorten the reorder allowance for interior holes.
const PYROWAVE_LATE_PACKET_SILENCE_US: u64 = 250;

// PyroWave loss must cost detail, not timing. A receiver that drops whole USB
// transfers loses runs of 12-16 packets, often including the frame's final
// packets; waiting for the next frame then delivers this one 5+ ms late and
// stutters. Without the final packet, silence is the only evidence the host has
// finished, so the allowance must exceed a host pacing gap: Vibeshine sends 1 ms
// groups, with timer overshoot measured up to ~1.1 ms. Release after this much
// silence, or at the on-time deadline but never sooner than the late allowance.
const PYROWAVE_TAIL_SILENCE_US: u64 = 3000;
const PYROWAVE_LATE_TAIL_SILENCE_US: u64 = 1200;

#[repr(C)]
pub struct RtpvQueueEntry {
    pub next: *mut RtpvQueueEntry,
    pub prev: *mut RtpvQueueEntry,
    pub packet: *mut RtpPacket,
    pub receive_time_us: u64,
    pub presentation_time_us: u64,
    pub rtp_timestamp: u32,
    pub length: c_int,
    pub is_parity: bool,
    // Zero-filled stand-in for a data packet that never arrived (PyroWave only)
    pub is_lost: bool,
}

#[repr(C)]
pub struct RtpvQueueList {
    pub head: *mut RtpvQueueEntry,
    pub tail: *mut RtpvQueueEntry,
    pub count: u32,
}

#[repr(C)]
pub struct RtpVideoQueueStats {
    pub packet_count_video: AtomicU32,
    pub packet_count_fec: AtomicU32,
    pub packet_count_fec_recovered: AtomicU32,
    pub packet_count_fec_failed: AtomicU32,
    pub packet_count_oos: AtomicU32,
    pub packet_count_invalid: AtomicU32,
    pub packet_count_fec_invalid: AtomicU32,
}

#[repr(C)]
pub struct RtpVideoQueue {
    pub pending_fec_block_list: RtpvQueueList,
    pub completed_fec_block_list: RtpvQueueList,

    pub buffer_first_recv_time_us: u64,
    // Only a PyroWave final block without parity whose final data packet has
    // arrived may have a silence deadline; an absent tail waits for a boundary.
    pub pending_frame_deadline_us: u64,
    // The client's on-time reassembly bound for the current frame (0 = none),
    // queried once per final block. A precise deadline is governed by it.
    pub on_time_deadline_us: u64,
    pub on_time_deadline_queried: bool,
    pub pending_frame_deadline_precise: bool,
    pub buffer_lowest_sequence_number: u32,
    pub buffer_highest_sequence_number: u32,
    pub buffer_first_parity_sequence_number: u32,
    pub buffer_data_packets: u32,
    pub buffer_parity_packets: u32,
    pub received_data_packets: u32,
    pub received_parity_packets: u32,
    pub received_highest_sequence_number: u32,
    pub fec_percentage: u32,
    pub next_contiguous_sequence_number: u32,
    pub missing_packets: u32,
    pub use_fast_queue_path: bool,
    pub reported_lost_frame: bool,

    pub current_frame_number: u32,

    pub multi_fec_capable: bool,
    pub multi_fec_current_block_number: u8,
    pub multi_fec_last_block_number: u8,

    pub last_oos_frame_presentation_timestamp: u64,
    pub received_oos_data: bool,

    pub stats: RtpVideoQueueStats,
}

pub const RTPF_RET_QUEUED: c_int = 0;
pub const RTPF_RET_REJECTED: c_int = 1;

static mut REASSEMBLY_DEADLINE_CALLBACK: Option<unsafe extern "C" fn(rtp_timestamp: u32) -> u64> =
    None;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiSetVideoReassemblyDeadlineCallback(
    callback: Option<unsafe extern "C" fn(rtp_timestamp: u32) -> u64>,
) {
    unsafe { REASSEMBLY_DEADLINE_CALLBACK = callback };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn RtpvInitializeQueue(queue: *mut RtpVideoQueue) {
    unsafe {
        reed_solomon_init();
        queue.write_bytes(0, 1);

        (*queue).current_frame_number = 1;
        (*queue).multi_fec_capable = is_app_version_at_least(7, 1, 431);
    }
}

unsafe fn purge_list_entries(list: &mut RtpvQueueList) {
    while !list.head.is_null() {
        unsafe {
            let entry = list.head;
            list.head = (*entry).next;
            libc::free((*entry).packet.cast());
        }
    }

    list.tail = ptr::null_mut();
    list.count = 0;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn RtpvCleanupQueue(queue: *mut RtpVideoQueue) {
    unsafe {
        let queue = &mut *queue;
        purge_list_entries(&mut queue.pending_fec_block_list);
        purge_list_entries(&mut queue.completed_fec_block_list);
        queue.pending_frame_deadline_us = 0;
        queue.pending_frame_deadline_precise = false;
        queue.on_time_deadline_queried = false;
    }
}

unsafe fn insert_entry_into_list(list: &mut RtpvQueueList, entry: *mut RtpvQueueEntry) {
    unsafe {
        debug_assert!((*entry).prev.is_null());
        debug_assert!((*entry).next.is_null());

        if list.head.is_null() {
            debug_assert!(list.count == 0);
            debug_assert!(list.tail.is_null());
            list.head = entry;
            list.tail = entry;
        } else {
            debug_assert!(list.count != 0);
            let old_tail = list.tail;
            (*entry).prev = old_tail;
            debug_assert!((*old_tail).next.is_null());
            (*old_tail).next = entry;
            list.tail = entry;
        }

        list.count += 1;
    }
}

unsafe fn remove_entry_from_list(list: &mut RtpvQueueList, entry: *mut RtpvQueueEntry) {
    unsafe {
        debug_assert!(!entry.is_null());
        debug_assert!(list.count != 0);
        debug_assert!(!list.head.is_null());
        debug_assert!(!list.tail.is_null());

        if list.head == entry {
            list.head = (*entry).next;
        }
        if list.tail == entry {
            list.tail = (*entry).prev;
        }

        if !(*entry).prev.is_null() {
            debug_assert!((*(*entry).prev).next == entry);
            (*(*entry).prev).next = (*entry).next;
        }
        if !(*entry).next.is_null() {
            debug_assert!((*(*entry).next).prev == entry);
            (*(*entry).next).prev = (*entry).prev;
        }

        (*entry).next = ptr::null_mut();
        (*entry).prev = ptr::null_mut();

        list.count -= 1;
    }
}

fn report_final_frame_fec_status(queue: &RtpVideoQueue) {
    let mut fec_status = SsFrameFecStatus {
        frame_index: queue.current_frame_number.to_be(),
        highest_received_sequence_number: (queue.received_highest_sequence_number as u16).to_be(),
        next_contiguous_sequence_number: (queue.next_contiguous_sequence_number as u16).to_be(),
        missing_packets_before_highest_received: (queue.missing_packets as u16).to_be(),
        total_data_packets: (queue.buffer_data_packets as u16).to_be(),
        total_parity_packets: (queue.buffer_parity_packets as u16).to_be(),
        received_data_packets: (queue.received_data_packets as u16).to_be(),
        received_parity_packets: (queue.received_parity_packets as u16).to_be(),
        fec_percentage: queue.fec_percentage as u8,
        multi_fec_block_index: queue.multi_fec_current_block_number,
        multi_fec_block_count: queue.multi_fec_last_block_number.wrapping_add(1),
    };

    unsafe { connectionSendFrameFecStatus(&mut fec_status) };
}

unsafe fn get_data_offset(packet: *const RtpPacket) -> usize {
    size_of::<RtpPacket>()
        + if unsafe { (*packet).header } & FLAG_EXTENSION != 0 {
            4
        } else {
            0
        }
}

unsafe fn get_nv_packet(packet: *mut RtpPacket, data_offset: usize) -> *mut NvVideoPacket {
    unsafe { packet.cast::<u8>().add(data_offset).cast() }
}

fn get_sequence_index(sequence_number: u16, lowest_sequence_number: u32) -> usize {
    usize::from(sequence_number.wrapping_sub(lowest_sequence_number as u16))
}

// newEntry is contained within the packet buffer so we free the whole entry by freeing entry->packet
unsafe fn queue_packet(
    queue: &mut RtpVideoQueue,
    new_entry: *mut RtpvQueueEntry,
    packet: *mut RtpPacket,
    length: c_int,
    is_parity: bool,
    is_fec_recovery: bool,
) -> bool {
    unsafe {
        let sequence_number = (*packet).sequence_number;
        debug_assert!(!(is_fec_recovery && is_parity));
        debug_assert!(!is_before16(
            sequence_number,
            queue.next_contiguous_sequence_number as u16
        ));

        // If the packet is in order, we can take the fast path and avoid having
        // to loop through the whole list. If we get an out of order or missing
        // packet, the fast path will stop working and we'll use the loop instead.
        //
        // NB: It's not enough to just check next contiguous sequence number because
        // it's possible that we hit the OOS path earlier which doesn't update the
        // next contiguous sequence number. If that happens, we need to use the slow
        // path for this entire frame to avoid possibly mishandling a duplicate packet.
        let mut out_of_sequence = false;
        if queue.use_fast_queue_path
            && u32::from(sequence_number) == queue.next_contiguous_sequence_number
        {
            queue.next_contiguous_sequence_number = u32::from(sequence_number.wrapping_add(1));
        } else {
            let mut entry = queue.pending_fec_block_list.head;
            while !entry.is_null() {
                let entry_sequence_number = (*(*entry).packet).sequence_number;
                if sequence_number == entry_sequence_number {
                    return false;
                } else if is_before16(sequence_number, entry_sequence_number) {
                    out_of_sequence = true;
                }

                entry = (*entry).next;
            }

            // If we make it here, we cannot use the fast queue path for this frame because
            // we're about to queue a non-duplicate packet out of order. This will not update
            // nextContiguousSequenceNumber which the fast path relies on.
            queue.use_fast_queue_path = false;
        }

        (*new_entry).packet = packet;
        (*new_entry).length = length;
        (*new_entry).is_parity = is_parity;
        (*new_entry).is_lost = false;
        (*new_entry).prev = ptr::null_mut();
        (*new_entry).next = ptr::null_mut();
        // RTP packets use a 90 KHz presentation timestamp clock
        (*new_entry).presentation_time_us = u64::from((*packet).timestamp) * 1000 / 90;
        (*new_entry).rtp_timestamp = (*packet).timestamp;

        // FEC recovery packets are synthesized by us, so don't use them to determine OOS data
        if !is_fec_recovery {
            if out_of_sequence {
                // This packet was received after a higher sequence number packet, so note that we
                // received an out of order packet to disable our speculative RFI recovery logic.
                queue.last_oos_frame_presentation_timestamp = (*new_entry).presentation_time_us;
                if !queue.received_oos_data {
                    limelog!(
                        c"Leaving speculative RFI mode after OOS video data at frame %u\n",
                        queue.current_frame_number
                    );
                    queue.received_oos_data = true;
                }
            } else if queue.received_oos_data
                && (*new_entry).presentation_time_us
                    > queue
                        .last_oos_frame_presentation_timestamp
                        .wrapping_add(SPECULATIVE_RFI_COOLDOWN_PERIOD_US)
            {
                limelog!(
                    c"Entering speculative RFI mode after sequenced video data at frame %u\n",
                    queue.current_frame_number
                );
                queue.received_oos_data = false;
            }
        }

        insert_entry_into_list(&mut queue.pending_fec_block_list, new_entry);

        true
    }
}

// Returns 0 if the frame is completely constructed
unsafe fn reconstruct_frame(queue: &mut RtpVideoQueue) -> c_int {
    unsafe {
        let data_packets = queue.buffer_data_packets;
        let total_packets = data_packets + queue.buffer_parity_packets;
        let needed_packets = data_packets;

        debug_assert!(
            total_packets
                == u32::from(
                    (queue.buffer_highest_sequence_number as u16)
                        .wrapping_sub(queue.buffer_lowest_sequence_number as u16)
                ) + 1
        );
        debug_assert!(total_packets - needed_packets <= queue.buffer_parity_packets);

        if queue.pending_fec_block_list.count < needed_packets {
            // If we've never received OOS data from this host, we can predict whether this frame will be recoverable
            // based on the packets we've received (or not) so far. If the number of missing shards exceeds the total
            // needed shards, there is no hope of recovering the data. The only way we could recover this frame is by
            // receiving OOS data, which is unlikely because we've not seen any recently from this host.
            // PyroWave frames are delivered with holes, so an unrecoverable block is not a lost frame there.
            if isReferenceFrameInvalidationEnabled()
                && !queue.reported_lost_frame
                && !queue.received_oos_data
                && NegotiatedVideoFormat & VIDEO_FORMAT_MASK_PYROWAVE == 0
            {
                if queue.missing_packets > total_packets - needed_packets {
                    notifyFrameLost(queue.current_frame_number, true);
                    queue.reported_lost_frame = true;
                } else {
                    debug_assert!(
                        needed_packets - queue.pending_fec_block_list.count
                            <= u32::from(
                                (queue.buffer_highest_sequence_number as u16)
                                    .wrapping_sub(queue.received_highest_sequence_number as u16)
                            )
                    );
                }
            }

            // Not enough data to recover yet
            return -1;
        }

        // If we make it here and reported a lost frame, we lied to the host. This can happen if we happen to get
        // unlucky and this particular frame happens to be the one with OOS data, but it should almost never happen.
        debug_assert!(queue.missing_packets <= queue.buffer_parity_packets);
        debug_assert!(!queue.reported_lost_frame || queue.received_oos_data);
        if queue.reported_lost_frame && !queue.received_oos_data {
            // If it turns out that we lied to the host, stop further speculative RFI requests for a while.
            queue.received_oos_data = true;
            queue.last_oos_frame_presentation_timestamp =
                (*queue.pending_fec_block_list.head).presentation_time_us;
            limelog!(
                c"Leaving speculative RFI mode due to incorrect loss prediction of frame %u\n",
                queue.current_frame_number
            );
        }

        if queue.received_data_packets == data_packets {
            // We've received a full frame with no need for FEC.
            return 0;
        }

        if AppVersionQuad[0] < 5 {
            // Our FEC recovery code doesn't work properly until Gen 5
            limelog!(
                c"FEC recovery not supported on Gen %d servers\n",
                AppVersionQuad[0]
            );
            return -1;
        }

        let rs = reed_solomon_new(data_packets as c_int, queue.buffer_parity_packets as c_int);

        // This could happen in an OOM condition, but it could also mean the FEC data
        // that we fed to reed_solomon_new() is bogus, so we'll assert to get a better look.
        debug_assert!(!rs.is_null());
        if rs.is_null() {
            return -3;
        }

        let mut packets = vec![ptr::null_mut::<u8>(); total_packets as usize];
        let mut marks = vec![1u8; total_packets as usize];

        let receive_size = StreamConfig.packet_size + MAX_RTP_HEADER_SIZE as c_int;
        let packet_buffer_size = receive_size as usize + size_of::<RtpvQueueEntry>();

        let mut entry = queue.pending_fec_block_list.head;
        while !entry.is_null() {
            let index = get_sequence_index(
                (*(*entry).packet).sequence_number,
                queue.buffer_lowest_sequence_number,
            );

            // We should never have duplicate packets enqueued
            debug_assert!(packets[index].is_null());
            debug_assert!(marks[index] != 0);

            packets[index] = (*entry).packet.cast();
            marks[index] = 0;

            if (*entry).length < receive_size {
                packets[index]
                    .add((*entry).length as usize)
                    .write_bytes(0, (receive_size - (*entry).length) as usize);
            }

            entry = (*entry).next;
        }

        let mut ret = 0;
        for (packet, &mark) in packets.iter_mut().zip(&marks) {
            if mark != 0 {
                *packet = libc::malloc(packet_buffer_size).cast();
                if packet.is_null() {
                    ret = -4;
                    break;
                }
            }
        }

        if ret == 0 {
            ret = reed_solomon_decode(
                rs,
                packets.as_mut_ptr(),
                marks.as_mut_ptr(),
                total_packets as c_int,
                receive_size,
            );

            // We should always provide enough parity to recover the missing data successfully.
            // If this fails, something is probably wrong with our FEC state.
            debug_assert!(ret == 0);

            if data_packets != queue.received_data_packets {
                if cfg!(debug_assertions) {
                    limelog!(
                        c"Recovered %d video data shards from frame %d\n",
                        data_packets - queue.received_data_packets,
                        queue.current_frame_number
                    );
                }

                // Report the final FEC status if we needed to perform a recovery
                report_final_frame_fec_status(queue);
            }
        }

        for (i, (&packet, &mark)) in packets.iter().zip(&marks).enumerate() {
            if mark == 0 {
                continue;
            }
            let i = i as u32;
            // Only submit frame data, not FEC packets
            if ret != 0 || i >= data_packets {
                if !packet.is_null() {
                    libc::free(packet.cast());
                }
                continue;
            }

            let queue_entry = packet.add(receive_size as usize).cast::<RtpvQueueEntry>();
            let rtp_packet = packet.cast::<RtpPacket>();
            let head_packet = (*queue.pending_fec_block_list.head).packet;
            (*rtp_packet).sequence_number =
                (i.wrapping_add(queue.buffer_lowest_sequence_number)) as u16;
            (*rtp_packet).header = (*head_packet).header;
            (*rtp_packet).timestamp = (*head_packet).timestamp;
            (*rtp_packet).ssrc = (*head_packet).ssrc;

            let data_offset = get_data_offset(rtp_packet);
            let nv_packet = get_nv_packet(rtp_packet, data_offset);
            (*nv_packet).frame_index = queue.current_frame_number;
            (*nv_packet).multi_fec_blocks = ((u32::from(queue.multi_fec_last_block_number) << 2
                | u32::from(queue.multi_fec_current_block_number))
                << 4) as u8;

            // Do some rudamentary checks to see that the recovered packet is sane.
            // In some cases (4K 30 FPS 80 Mbps), we seem to get some odd failures
            // here in rare cases where FEC recovery is required. I'm unsure if it
            // is our bug, NVIDIA's, or something else, but we don't want the corrupt
            // packet to by ingested by our depacketizer (or worse, the decoder).
            let flags = (*nv_packet).flags;
            if (i == 0 && flags & FLAG_SOF == 0)
                || (i == data_packets - 1 && flags & FLAG_EOF == 0)
                || (i > 0 && i < data_packets - 1 && flags & FLAG_CONTAINS_PIC_DATA == 0)
                || flags & !(FLAG_SOF | FLAG_EOF | FLAG_CONTAINS_PIC_DATA) != 0
            {
                ret = -1;
                limelog!(
                    c"FEC recovery returned corrupt packet %d (frame %d)",
                    c_int::from((*rtp_packet).sequence_number),
                    queue.current_frame_number
                );
                libc::free(packet.cast());
                continue;
            }

            // FEC recovered frames may have extra zero padding at the end. This is
            // fine per H.264 Annex B which states trailing zero bytes must be
            // discarded by decoders. It's not safe to strip all zero padding because
            // it may be a legitimate part of the H.264 bytestream.

            debug_assert!(is_before16(
                (*rtp_packet).sequence_number,
                queue.buffer_first_parity_sequence_number as u16
            ));
            queue_packet(
                queue,
                queue_entry,
                rtp_packet,
                StreamConfig.packet_size + data_offset as c_int,
                false,
                true,
            );
        }

        reed_solomon_release(rs);

        ret
    }
}

unsafe fn stage_complete_fec_block(queue: &mut RtpVideoQueue) {
    unsafe {
        let mut next_sequence_number = queue.buffer_lowest_sequence_number as u16;

        while queue.pending_fec_block_list.count > 0 {
            let mut entry = queue.pending_fec_block_list.head;

            let mut lowest_rtp_sequence_number = (*(*entry).packet).sequence_number;

            while !entry.is_null() {
                let sequence_number = (*(*entry).packet).sequence_number;

                // We should never encounter a packet that's lower than our next seq num
                debug_assert!(!is_before16(sequence_number, next_sequence_number));

                // Never return parity packets
                if (*entry).is_parity {
                    let parity_entry = entry;
                    entry = (*parity_entry).next;
                    remove_entry_from_list(&mut queue.pending_fec_block_list, parity_entry);
                    libc::free((*parity_entry).packet.cast());
                    continue;
                }

                // Check for the next packet in sequence. This will be O(1) for non-reordered packet streams.
                if sequence_number == next_sequence_number {
                    remove_entry_from_list(&mut queue.pending_fec_block_list, entry);

                    // To avoid having to sample the system time for each packet, we cheat
                    // and use the first packet's receive time for all packets. This ends up
                    // actually being better for the measurements that the depacketizer does,
                    // since it properly handles out of order packets.
                    debug_assert!(queue.buffer_first_recv_time_us != 0);
                    (*entry).receive_time_us = queue.buffer_first_recv_time_us;

                    insert_entry_into_list(&mut queue.completed_fec_block_list, entry);
                    break;
                } else if is_before16(sequence_number, lowest_rtp_sequence_number) {
                    lowest_rtp_sequence_number = sequence_number;
                }

                entry = (*entry).next;
            }

            next_sequence_number = if entry.is_null() {
                // Start at the lowest we found last enumeration
                lowest_rtp_sequence_number
            } else {
                next_sequence_number.wrapping_add(1)
            };
        }
    }
}

unsafe fn submit_completed_frame(queue: &mut RtpVideoQueue) {
    while queue.completed_fec_block_list.count > 0 {
        unsafe {
            let entry = queue.completed_fec_block_list.head;

            // Parity packets should have been removed by stageCompleteFecBlock()
            debug_assert!(!(*entry).is_parity);

            // Submit this packet for decoding. It will own freeing the entry now.
            remove_entry_from_list(&mut queue.completed_fec_block_list, entry);
            queueRtpPacket(entry);
        }
    }
}

// PyroWave frames are intra-only and the decoder can reconstruct a frame from the
// records that arrived, so an FEC block that can no longer complete is delivered
// anyway: every missing data packet is replaced by a zero-filled packet that the
// depacketizer passes on as BUFFER_TYPE_LOST. Returns false when that isn't
// possible (other codecs, the frame's first packet with the frame header and
// PyroWave sequence header is missing, or out of memory); the caller then drops
// the block as before.
unsafe fn complete_block_with_lost_packets(queue: &mut RtpVideoQueue, reason: &CStr) -> bool {
    unsafe {
        if NegotiatedVideoFormat & VIDEO_FORMAT_MASK_PYROWAVE == 0 {
            return false;
        }

        let mut present = vec![false; queue.buffer_data_packets as usize];
        let mut reference: *mut RtpvQueueEntry = ptr::null_mut();
        let mut entry = queue.pending_fec_block_list.head;
        while !entry.is_null() {
            if !(*entry).is_parity {
                present[get_sequence_index(
                    (*(*entry).packet).sequence_number,
                    queue.buffer_lowest_sequence_number,
                )] = true;
                reference = entry;
            }
            entry = (*entry).next;
        }

        if reference.is_null() || (queue.multi_fec_current_block_number == 0 && !present[0]) {
            return false;
        }

        let reference_packet = (*reference).packet;
        let data_offset = get_data_offset(reference_packet);

        // Stream packet indices count up with the sequence numbers within a block
        let reference_nv_packet = get_nv_packet(reference_packet, data_offset);
        let reference_index = get_sequence_index(
            (*reference_packet).sequence_number,
            queue.buffer_lowest_sequence_number,
        ) as u32;
        let first_stream_packet_index =
            ((*reference_nv_packet).stream_packet_index >> 8).wrapping_sub(reference_index);

        let receive_size = (StreamConfig.packet_size + MAX_RTP_HEADER_SIZE as c_int) as usize;
        let packet_buffer_size = receive_size + size_of::<RtpvQueueEntry>();
        let mut lost_packets: c_uint = 0;

        for (i, _) in present.iter().enumerate().filter(|(_, present)| !**present) {
            let i = i as u32;
            let buffer = libc::calloc(1, packet_buffer_size).cast::<u8>();
            if buffer.is_null() {
                // The zero-filled packets already queued stay with the block and are
                // purged with it.
                return false;
            }

            let rtp_packet = buffer.cast::<RtpPacket>();
            (*rtp_packet).header = (*reference_packet).header;
            (*rtp_packet).packet_type = (*reference_packet).packet_type;
            (*rtp_packet).sequence_number =
                queue.buffer_lowest_sequence_number.wrapping_add(i) as u16;
            (*rtp_packet).timestamp = (*reference_packet).timestamp;
            (*rtp_packet).ssrc = (*reference_packet).ssrc;

            let nv_packet = get_nv_packet(rtp_packet, data_offset);
            (*nv_packet).stream_packet_index =
                (first_stream_packet_index.wrapping_add(i) & 0xFFFFFF) << 8;
            (*nv_packet).frame_index = queue.current_frame_number;
            // Sunshine marks the first and last packet of every FEC block
            let mut flags = FLAG_CONTAINS_PIC_DATA;
            if i == 0 {
                flags |= FLAG_SOF;
            }
            if i == queue.buffer_data_packets - 1 {
                flags |= FLAG_EOF;
            }
            (*nv_packet).flags = flags;
            (*nv_packet).multi_fec_flags = (*reference_nv_packet).multi_fec_flags;
            (*nv_packet).multi_fec_blocks = (*reference_nv_packet).multi_fec_blocks;
            (*nv_packet).fec_info = (*reference_nv_packet).fec_info;

            let lost_entry = buffer.add(receive_size).cast::<RtpvQueueEntry>();
            (*lost_entry).packet = rtp_packet;
            (*lost_entry).length = StreamConfig.packet_size + data_offset as c_int;
            (*lost_entry).is_parity = false;
            (*lost_entry).is_lost = true;
            (*lost_entry).prev = ptr::null_mut();
            (*lost_entry).next = ptr::null_mut();
            (*lost_entry).presentation_time_us = (*reference).presentation_time_us;
            (*lost_entry).rtp_timestamp = (*reference).rtp_timestamp;
            insert_entry_into_list(&mut queue.pending_fec_block_list, lost_entry);
            lost_packets += 1;
        }

        limelog!(
            c"Delivering frame %u (block %d of %d) without %u of %u data packets (%s)\n",
            queue.current_frame_number,
            c_int::from(queue.multi_fec_current_block_number) + 1,
            c_int::from(queue.multi_fec_last_block_number) + 1,
            lost_packets,
            queue.buffer_data_packets,
            reason.as_ptr()
        );

        stage_complete_fec_block(queue);
        debug_assert!(queue.pending_fec_block_list.count == 0);
        true
    }
}

// Never shorten critical-data recovery. The record-framing header announces
// the exact leading packet count required by the decoder. Earlier blocks are
// staged in order; the pending final block can still contain reordered packets.
unsafe fn has_complete_pyrowave_critical_data(queue: &RtpVideoQueue) -> bool {
    unsafe {
        let mut first = queue.completed_fec_block_list.head;
        if first.is_null() {
            if queue.multi_fec_current_block_number != 0 {
                return false;
            }
            let mut entry = queue.pending_fec_block_list.head;
            while !entry.is_null() {
                if !(*entry).is_parity
                    && u32::from((*(*entry).packet).sequence_number)
                        == queue.buffer_lowest_sequence_number
                {
                    first = entry;
                    break;
                }
                entry = (*entry).next;
            }
        }
        if first.is_null() || (*first).is_lost {
            return false;
        }

        let data_offset = get_data_offset((*first).packet);
        if (*first).length < (data_offset + size_of::<NvVideoPacket>() + 8) as c_int {
            return false;
        }
        let video_packet = get_nv_packet((*first).packet, data_offset);
        let header = video_packet.add(1).cast::<u8>();
        if (*video_packet).extra_flags & NV_VIDEO_PACKET_EXTRA_FLAG_PYROWAVE_RECORD_START == 0
            || *header != 0x01
        {
            return false;
        }
        let critical_packets = u32::from(*header.add(6)) | u32::from(*header.add(7)) << 8;
        if critical_packets == 0 {
            return false;
        }

        let mut remaining = critical_packets;
        let mut entry = queue.completed_fec_block_list.head;
        while !entry.is_null() {
            if (*entry).is_lost {
                return false;
            }
            remaining -= 1;
            if remaining == 0 {
                return true;
            }
            entry = (*entry).next;
        }
        if remaining > queue.buffer_data_packets {
            return false;
        }
        let mut received = 0;
        let mut entry = queue.pending_fec_block_list.head;
        while !entry.is_null() {
            if !(*entry).is_parity
                && !(*entry).is_lost
                && (get_sequence_index(
                    (*(*entry).packet).sequence_number,
                    queue.buffer_lowest_sequence_number,
                ) as u32)
                    < remaining
            {
                received += 1;
            }
            entry = (*entry).next;
        }
        // queuePacket() rejects duplicates, so every required prefix index is
        // present when the count matches, regardless of arrival order.
        received == remaining
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn RtpvGetPendingFrameDeadlineUs(queue: *mut RtpVideoQueue) -> u64 {
    unsafe { (*queue).pending_frame_deadline_us }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn RtpvPendingFrameDeadlineIsPrecise(queue: *mut RtpVideoQueue) -> bool {
    unsafe { (*queue).pending_frame_deadline_us != 0 && (*queue).pending_frame_deadline_precise }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn RtpvExpirePendingFrame(queue: *mut RtpVideoQueue, now_us: u64) -> bool {
    unsafe {
        let queue = &mut *queue;
        if queue.pending_frame_deadline_us == 0 || now_us < queue.pending_frame_deadline_us {
            return false;
        }
        // An unsafe/unknown critical prefix falls back to boundary-based delivery.
        // A subsequently received unique packet will arm another silence interval.
        queue.pending_frame_deadline_us = 0;
        if NegotiatedVideoFormat & VIDEO_FORMAT_MASK_PYROWAVE == 0
            || queue.pending_fec_block_list.count == 0
            || queue.buffer_parity_packets != 0
            || queue.multi_fec_current_block_number != queue.multi_fec_last_block_number
            || !has_complete_pyrowave_critical_data(queue)
        {
            return false;
        }

        let tail_lost =
            queue.received_highest_sequence_number != queue.buffer_highest_sequence_number;
        report_final_frame_fec_status(queue);
        let reason = match (queue.pending_frame_deadline_precise, tail_lost) {
            (true, true) => c"on-time deadline, tail lost",
            (true, false) => c"on-time deadline",
            (false, true) => c"tail silence",
            (false, false) => c"packet silence",
        };
        if !complete_block_with_lost_packets(queue, reason) {
            return false;
        }
        submit_completed_frame(queue);
        queue.current_frame_number = queue.current_frame_number.wrapping_add(1);
        queue.multi_fec_current_block_number = 0;
        true
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn RtpvGetCurrentFrameNumber(queue: *mut RtpVideoQueue) -> u32 {
    unsafe { (*queue).current_frame_number }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn RtpvAddPacket(
    queue: *mut RtpVideoQueue,
    packet: *mut RtpPacket,
    length: c_int,
    packet_entry: *mut RtpvQueueEntry,
) -> c_int {
    unsafe {
        let queue = &mut *queue;
        let sequence_number = (*packet).sequence_number;
        if is_before16(
            sequence_number,
            queue.next_contiguous_sequence_number as u16,
        ) {
            // Reject packets behind our current buffer window
            return RTPF_RET_REJECTED;
        }

        // FLAG_EXTENSION is required for all supported versions of GFE.
        debug_assert!((*packet).header & FLAG_EXTENSION != 0);

        let data_offset = get_data_offset(packet);
        if length < (data_offset + size_of::<NvVideoPacket>()) as c_int {
            // Reject packets that are too small to fit a NV_VIDEO_PACKET header
            return RTPF_RET_REJECTED;
        }

        let nv_packet = get_nv_packet(packet, data_offset);

        (*nv_packet).stream_packet_index = u32::from_le((*nv_packet).stream_packet_index);
        (*nv_packet).frame_index = u32::from_le((*nv_packet).frame_index);
        (*nv_packet).fec_info = u32::from_le((*nv_packet).fec_info);

        // For legacy servers, we'll fixup the reserved data so that it looks like
        // it's a single FEC frame from a multi-FEC capable server. This allows us
        // to make our parsing logic simpler.
        if !queue.multi_fec_capable {
            (*nv_packet).multi_fec_flags = 0x10;
            (*nv_packet).multi_fec_blocks = 0x00;
        }

        let frame_index = (*nv_packet).frame_index;
        let fec_info = (*nv_packet).fec_info;
        let multi_fec_blocks = (*nv_packet).multi_fec_blocks;

        if is_before32(frame_index, queue.current_frame_number) {
            // Reject frames behind our current frame number
            return RTPF_RET_REJECTED;
        }

        let fec_index = (fec_info & 0x3FF000) >> 12;
        let fec_current_block_number = (multi_fec_blocks >> 4) & 0x3;

        if frame_index == queue.current_frame_number
            && fec_current_block_number < queue.multi_fec_current_block_number
        {
            // Reject FEC blocks behind our current block number
            return RTPF_RET_REJECTED;
        }

        // Reinitialize the queue if it's empty after a frame delivery or
        // if we can't finish a frame before receiving the next one.
        if queue.pending_fec_block_list.count == 0
            || queue.current_frame_number != frame_index
            || queue.multi_fec_current_block_number != fec_current_block_number
        {
            queue.pending_frame_deadline_us = 0;
            queue.on_time_deadline_queried = false;
            if queue.pending_fec_block_list.count != 0 {
                // Report the final status of the FEC queue before dropping this frame
                report_final_frame_fec_status(queue);

                // PyroWave: once the next block of this frame or the next frame starts, the
                // incomplete block is delivered with its missing packets zero-filled. That
                // only works for the frame's last block when the next frame starts, since a
                // block that never arrived at all has no packet count to fill.
                let next_block_of_frame = queue.current_frame_number == frame_index
                    && u32::from(fec_current_block_number)
                        == u32::from(queue.multi_fec_current_block_number) + 1;
                let last_block_of_frame = queue.current_frame_number != frame_index
                    && queue.multi_fec_current_block_number == queue.multi_fec_last_block_number;
                if (next_block_of_frame || last_block_of_frame)
                    && complete_block_with_lost_packets(queue, c"next boundary")
                {
                    if next_block_of_frame {
                        queue.multi_fec_current_block_number =
                            queue.multi_fec_current_block_number.wrapping_add(1);
                    } else {
                        submit_completed_frame(queue);
                        debug_assert!(queue.completed_fec_block_list.count == 0);
                        queue.current_frame_number = queue.current_frame_number.wrapping_add(1);
                        queue.multi_fec_current_block_number = 0;
                    }
                } else if queue.multi_fec_last_block_number != 0 {
                    limelog!(
                        c"Unrecoverable frame %d (block %d of %d): %d+%d=%d received < %d needed\n",
                        queue.current_frame_number,
                        c_int::from(queue.multi_fec_current_block_number) + 1,
                        c_int::from(queue.multi_fec_last_block_number) + 1,
                        queue.received_data_packets,
                        queue.received_parity_packets,
                        queue.pending_fec_block_list.count,
                        queue.buffer_data_packets
                    );

                    // If we just missed a block of this frame rather than the whole thing,
                    // we must manually advance the queue to the next frame. Parsing this
                    // frame further is not possible.
                    if queue.current_frame_number == frame_index {
                        // Discard any unsubmitted buffers from the previous frame
                        purge_list_entries(&mut queue.pending_fec_block_list);
                        purge_list_entries(&mut queue.completed_fec_block_list);

                        // Notify the host of the loss of this frame
                        if !queue.reported_lost_frame {
                            notifyFrameLost(queue.current_frame_number, false);
                        }

                        // NB: We reset reportedLostFrame here because we don't want to suppress
                        // the reporting of the _next_ frame if it's lost.
                        queue.current_frame_number = queue.current_frame_number.wrapping_add(1);
                        queue.multi_fec_current_block_number = 0;
                        queue.reported_lost_frame = false;
                        return RTPF_RET_REJECTED;
                    }
                } else {
                    limelog!(
                        c"Unrecoverable frame %d: %d+%d=%d received < %d needed\n",
                        queue.current_frame_number,
                        queue.received_data_packets,
                        queue.received_parity_packets,
                        queue.pending_fec_block_list.count,
                        queue.buffer_data_packets
                    );
                }
            }

            // We must either start on the current FEC block number for the current frame,
            // or block 0 of a new frame.
            let expected_fec_block_number = if queue.current_frame_number == frame_index {
                queue.multi_fec_current_block_number
            } else {
                0
            };
            if fec_current_block_number != expected_fec_block_number {
                // Report the final status of the FEC queue before dropping this frame
                report_final_frame_fec_status(queue);

                limelog!(
                    c"Unrecoverable frame %d: lost FEC blocks %d to %d\n",
                    frame_index,
                    c_int::from(expected_fec_block_number) + 1,
                    c_int::from(fec_current_block_number)
                );

                // Discard any unsubmitted buffers from the previous frame
                purge_list_entries(&mut queue.pending_fec_block_list);
                purge_list_entries(&mut queue.completed_fec_block_list);

                // Notify the host of the loss of this frame
                if !queue.reported_lost_frame {
                    notifyFrameLost(frame_index, false);
                }

                // We dropped a block of this frame, so we must skip to the next one.
                //
                // NB: We reset reportedLostFrame here because we don't want to suppress
                // the reporting of the _next_ frame if it's lost.
                queue.current_frame_number = frame_index.wrapping_add(1);
                queue.multi_fec_current_block_number = 0;
                queue.reported_lost_frame = false;
                return RTPF_RET_REJECTED;
            }

            // Discard any pending buffers from the previous FEC block
            purge_list_entries(&mut queue.pending_fec_block_list);

            // Discard any completed FEC blocks from the previous frame
            if queue.current_frame_number != frame_index {
                purge_list_entries(&mut queue.completed_fec_block_list);
            }

            // If the frame numbers are not contiguous, the network dropped an entire frame.
            // The check here looks weird, but that's because we increment the frame number
            // after successfully processing a frame.
            if queue.current_frame_number != frame_index {
                debug_assert!(queue.current_frame_number < frame_index);

                // If the frame immediately preceding this one was lost, we may have already
                // reported it using our speculative RFI logic. Don't report it again.
                if queue.current_frame_number.wrapping_add(1) != frame_index
                    || !queue.reported_lost_frame
                {
                    // NB: We only have to notify for the most recent lost frame, since
                    // the depacketizer will report the RFI range starting at the last
                    // frame it saw.
                    notifyFrameLost(frame_index.wrapping_sub(1), false);
                }
            }

            queue.current_frame_number = frame_index;

            // Tell the control stream logic about this frame, even if we don't end up
            // being able to reconstruct a full frame from it.
            connectionSawFrame(queue.current_frame_number);

            queue.buffer_first_recv_time_us = PltGetMicroseconds();
            queue.buffer_lowest_sequence_number =
                u32::from(sequence_number.wrapping_sub(fec_index as u16));
            queue.next_contiguous_sequence_number = queue.buffer_lowest_sequence_number;
            queue.received_data_packets = 0;
            queue.received_parity_packets = 0;
            queue.received_highest_sequence_number = 0;
            queue.missing_packets = 0;
            queue.use_fast_queue_path = true;
            queue.reported_lost_frame = false;
            queue.buffer_data_packets = (fec_info & 0xFFC00000) >> 22;
            queue.fec_percentage = (fec_info & 0xFF0) >> 4;
            queue.buffer_parity_packets =
                (queue.buffer_data_packets * queue.fec_percentage + 99) / 100;
            queue.buffer_first_parity_sequence_number =
                u32::from((queue.buffer_lowest_sequence_number + queue.buffer_data_packets) as u16);
            queue.buffer_highest_sequence_number = u32::from(
                (queue.buffer_first_parity_sequence_number + queue.buffer_parity_packets)
                    .wrapping_sub(1) as u16,
            );
            queue.multi_fec_current_block_number = fec_current_block_number;
            queue.multi_fec_last_block_number = (multi_fec_blocks >> 6) & 0x3;

            queue
                .stats
                .packet_count_video
                .fetch_add(queue.buffer_data_packets, Ordering::Relaxed);
            queue
                .stats
                .packet_count_fec
                .fetch_add(queue.buffer_parity_packets, Ordering::Relaxed);
        }

        // Reject packets above our FEC queue valid sequence number range
        if is_before16(queue.buffer_highest_sequence_number as u16, sequence_number) {
            return RTPF_RET_REJECTED;
        }

        debug_assert!(
            queue.fec_percentage == 0
                || u32::from(sequence_number.wrapping_sub(fec_index as u16))
                    == queue.buffer_lowest_sequence_number
        );
        debug_assert!((fec_info & 0xFF0) >> 4 == queue.fec_percentage);
        debug_assert!((fec_info & 0xFFC00000) >> 22 == queue.buffer_data_packets);

        // Verify that the legacy non-multi-FEC compatibility code works
        debug_assert!(queue.multi_fec_capable || fec_current_block_number == 0);
        debug_assert!(queue.multi_fec_capable || queue.multi_fec_last_block_number == 0);

        // Multi-block FEC details must remain the same within a single frame
        debug_assert!(fec_current_block_number == queue.multi_fec_current_block_number);
        debug_assert!((multi_fec_blocks >> 6) & 0x3 == queue.multi_fec_last_block_number);

        debug_assert!(
            (*nv_packet).flags & FLAG_EOF != 0
                || length - data_offset as c_int == StreamConfig.packet_size
        );
        let is_parity = !is_before16(
            sequence_number,
            queue.buffer_first_parity_sequence_number as u16,
        );
        if !queue_packet(queue, packet_entry, packet, length, is_parity, false) {
            return RTPF_RET_REJECTED;
        }

        // Update total missing packet count
        if queue.pending_fec_block_list.count == 1 {
            // Initialize counts and highest seqnum on the first packet
            debug_assert!(queue.missing_packets == 0);
            debug_assert!(queue.received_highest_sequence_number == 0);
            queue.missing_packets +=
                get_sequence_index(sequence_number, queue.buffer_lowest_sequence_number) as u32;
            queue.received_highest_sequence_number = u32::from(sequence_number);
        } else if is_before16(
            queue.received_highest_sequence_number as u16,
            sequence_number,
        ) {
            // If we receive a packet above the highest sequence number,
            // adjust our missing packets count based on that new sequence number.
            queue.missing_packets += u32::from(
                sequence_number
                    .wrapping_sub(queue.received_highest_sequence_number as u16)
                    .wrapping_sub(1),
            );
            queue.received_highest_sequence_number = u32::from(sequence_number);
        } else {
            // If we receive a packet behind the highest sequence number, but
            // queuePacket() accepted it, we must have received a missing packet.
            debug_assert!(queue.missing_packets > 0);
            queue.missing_packets = queue.missing_packets.wrapping_sub(1);
        }

        // We explicitly assert less-than because we know we received at least one packet (this one)
        debug_assert!(
            queue.missing_packets < queue.buffer_data_packets + queue.buffer_parity_packets
        );

        if is_parity {
            queue.received_parity_packets += 1;
            debug_assert!(queue.received_parity_packets <= queue.buffer_parity_packets);
        } else {
            queue.received_data_packets += 1;
            debug_assert!(queue.received_data_packets <= queue.buffer_data_packets);
        }

        if NegotiatedVideoFormat & VIDEO_FORMAT_MASK_PYROWAVE != 0
            && queue.buffer_parity_packets == 0
            && queue.multi_fec_current_block_number == queue.multi_fec_last_block_number
        {
            // With no parity, the highest valid sequence is the last data packet.
            // Once that actual packet (not just an EOF flag) has arrived, any
            // hole is interior and gets a short reorder interval. Until then
            // the tail may still be in flight, so wait out a host pacing gap.
            // This also handles reordering and 16-bit sequence wrap without
            // another state flag. Only accepted unique packets extend the
            // grace. Do not expire it here: a paused receive thread may still
            // have reordered data in the kernel socket queue to drain first.
            let final_arrived =
                queue.received_highest_sequence_number == queue.buffer_highest_sequence_number;
            let now_us = PltGetMicroseconds();
            if !queue.on_time_deadline_queried {
                queue.on_time_deadline_queried = true;
                queue.on_time_deadline_us = match REASSEMBLY_DEADLINE_CALLBACK {
                    Some(callback) => callback((*packet).timestamp),
                    None => 0,
                };
            }
            queue.pending_frame_deadline_us = now_us.wrapping_add(if final_arrived {
                PYROWAVE_PACKET_SILENCE_US
            } else {
                PYROWAVE_TAIL_SILENCE_US
            });
            queue.pending_frame_deadline_precise = false;
            if queue.on_time_deadline_us != 0 {
                let late_deadline_us = now_us
                    .wrapping_add(if final_arrived {
                        PYROWAVE_LATE_PACKET_SILENCE_US
                    } else {
                        PYROWAVE_LATE_TAIL_SILENCE_US
                    })
                    .max(queue.on_time_deadline_us);
                if late_deadline_us < queue.pending_frame_deadline_us {
                    queue.pending_frame_deadline_us = late_deadline_us;
                    queue.pending_frame_deadline_precise = true;
                }
            }
        }

        // Try to submit this frame. If we haven't received enough packets,
        // this will fail and we'll keep waiting.
        if reconstruct_frame(queue) == 0 {
            queue.pending_frame_deadline_us = 0;
            stage_complete_fec_block(queue);

            debug_assert!(queue.pending_fec_block_list.head.is_null());
            debug_assert!(queue.pending_fec_block_list.tail.is_null());
            debug_assert!(queue.pending_fec_block_list.count == 0);

            if queue.multi_fec_current_block_number < queue.multi_fec_last_block_number {
                queue.multi_fec_current_block_number += 1;
            } else {
                submit_completed_frame(queue);

                debug_assert!(queue.completed_fec_block_list.head.is_null());
                debug_assert!(queue.completed_fec_block_list.tail.is_null());
                debug_assert!(queue.completed_fec_block_list.count == 0);

                queue.current_frame_number = queue.current_frame_number.wrapping_add(1);
                queue.multi_fec_current_block_number = 0;
            }
        }

        RTPF_RET_QUEUED
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn RtpvGetStats(queue: *mut RtpVideoQueue, stats: *mut RtpVideoStats) {
    if stats.is_null() {
        return;
    }

    unsafe {
        let queue_stats = &(*queue).stats;
        *stats = RtpVideoStats {
            packet_count_video: queue_stats.packet_count_video.load(Ordering::Relaxed),
            packet_count_fec: queue_stats.packet_count_fec.load(Ordering::Relaxed),
            packet_count_fec_recovered: queue_stats
                .packet_count_fec_recovered
                .load(Ordering::Relaxed),
            packet_count_fec_failed: queue_stats.packet_count_fec_failed.load(Ordering::Relaxed),
            packet_count_oos: queue_stats.packet_count_oos.load(Ordering::Relaxed),
            packet_count_invalid: queue_stats.packet_count_invalid.load(Ordering::Relaxed),
            packet_count_fec_invalid: queue_stats.packet_count_fec_invalid.load(Ordering::Relaxed),
        };
    }
}
