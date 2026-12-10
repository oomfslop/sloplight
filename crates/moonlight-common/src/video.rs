use std::ffi::c_char;

use crate::{limelight::DecodeUnit, linked_blocking_queue::LinkedBlockingQueueEntry};

#[repr(C)]
pub struct QueuedDecodeUnit {
    pub decode_unit: DecodeUnit,
    pub entry: LinkedBlockingQueueEntry,
}

// The encrypted video header must be a multiple
// of 16 bytes in size to ensure the block size
// for FEC stays a multiple of 16 too.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct EncVideoHeader {
    pub iv: [u8; 12],
    pub frame_number: u32,
    pub tag: [u8; 16],
}

pub const FLAG_CONTAINS_PIC_DATA: u8 = 0x1;
pub const FLAG_EOF: u8 = 0x2;
pub const FLAG_SOF: u8 = 0x4;

pub const NV_VIDEO_PACKET_EXTRA_FLAG_LTR_FRAME: u8 = 0x1;
pub const NV_VIDEO_PACKET_EXTRA_FLAG_PYROWAVE_RECORD_START: u8 = 0x80;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct NvVideoPacket {
    pub stream_packet_index: u32,
    pub frame_index: u32,
    pub flags: u8,
    pub extra_flags: u8,
    pub multi_fec_flags: u8,
    pub multi_fec_blocks: u8,
    pub fec_info: u32,
}

pub const FLAG_EXTENSION: u8 = 0x10;

pub const MAX_RTP_HEADER_SIZE: usize = 16;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct RtpPacket {
    pub header: u8,
    pub packet_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

// Fields are big-endian
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct SsPing {
    pub payload: [c_char; 16],
    pub sequence_number: u32,
}

pub const SS_FRAME_FEC_PTYPE: u16 = 0x5502;

// Fields are big-endian
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct SsFrameFecStatus {
    pub frame_index: u32,
    pub highest_received_sequence_number: u16,
    pub next_contiguous_sequence_number: u16,
    pub missing_packets_before_highest_received: u16,
    pub total_data_packets: u16,
    pub total_parity_packets: u16,
    pub received_data_packets: u16,
    pub received_parity_packets: u16,
    pub fec_percentage: u8,
    pub multi_fec_block_index: u8,
    pub multi_fec_block_count: u8,
}

pub const SS_LTR_FRAME_ACK_PTYPE: u16 = 0x0350;
