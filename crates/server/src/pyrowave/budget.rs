use std::time::Instant;

use super::framing::{FRAME_HEADER_BYTES, SHARD_OVERHEAD_BYTES};
use crate::video::backend::PyrowaveParams;

/// The most bytes a frame can have, from the packet size and the fields of the video header
pub fn get_max_frame_bytes(packet_size: i32, has_critical_fec: bool) -> usize {
    if packet_size <= SHARD_OVERHEAD_BYTES {
        return 0;
    }
    // The header has two bits for the FEC block and ten for the shards in it
    let shards = if has_critical_fec { 3000 } else { 4000 };
    shards * (packet_size - SHARD_OVERHEAD_BYTES) as usize - FRAME_HEADER_BYTES
}

/// The most bytes of an image that fit into that many on the wire, with the headers and the
/// parity of the largest critical block
fn get_image_bytes(wire_bytes: usize, params: &PyrowaveParams) -> usize {
    // Ethernet with preamble, gap and checksum, IPv6, UDP, RTP and the encrypted video header
    const WIRE_OVERHEAD_BYTES: usize = 134;

    let packets = wire_bytes / (params.packet_size as usize + WIRE_OVERHEAD_BYTES);
    let parity = if params.critical_fec_percentage <= 0 {
        0
    } else {
        (1..=packets.min(255))
            .filter_map(|critical| {
                let parity = (critical * params.critical_fec_percentage as usize)
                    .div_ceil(100)
                    .max(params.min_parity_shards);
                (critical + parity <= 255).then_some(parity)
            })
            .max()
            .unwrap_or(0)
    };
    let payload = (params.packet_size - SHARD_OVERHEAD_BYTES) as usize;
    (packets.saturating_sub(parity) * payload).saturating_sub(FRAME_HEADER_BYTES) & !3
}

/// The bytes each frame can have. A frame earns what the bitrate allows since the last one, also
/// if it repeats that. With parity a frame never gets more than at the negotiated rate, and what
/// a slower one leaves pays for more parity.
pub struct Budget {
    params: PyrowaveParams,
    capacity: usize,
    nominal_interval: f64,
    interval: f64,
    last_frame: Option<Instant>,
    bytes: usize,
}

impl Budget {
    /// None if the parameters can't give any frame
    pub fn new(params: &PyrowaveParams) -> Option<Self> {
        if params.framerate <= 0
            || params.bitrate_kbps <= 0
            || params.packet_size <= SHARD_OVERHEAD_BYTES
        {
            return None;
        }
        let mut capacity =
            get_max_frame_bytes(params.packet_size, params.critical_fec_percentage > 0);
        if params.is_length_prefixed {
            // At worst each 8-byte block header is a packet of its own, with a length
            capacity = capacity.saturating_sub(4) / 12 * 8;
        }
        let interval = 1.0 / f64::from(params.framerate);
        let mut budget = Self {
            params: *params,
            capacity: capacity & !3,
            nominal_interval: interval,
            interval,
            last_frame: None,
            bytes: 0,
        };
        budget.update();
        Some(budget)
    }

    pub fn set_bitrate(&mut self, bitrate_kbps: i32) {
        self.params.bitrate_kbps = bitrate_kbps;
        self.update();
    }

    pub fn start_frame(&mut self, at: Instant) {
        if let Some(last) = self.last_frame {
            if at <= last {
                self.bytes = 0;
                return;
            }
            self.interval = (at - last).as_secs_f64();
        }
        self.last_frame = Some(at);
        self.update();
    }

    /// In whole 32-bit words, 0 to skip this frame
    pub fn get_bytes(&self) -> usize {
        self.bytes
    }

    pub fn get_frame_rate(&self) -> f64 {
        1.0 / self.interval
    }

    fn update(&mut self) {
        let is_stable = self.params.critical_fec_percentage > 0 && !self.params.is_length_prefixed;
        let interval = if is_stable {
            self.interval.min(self.nominal_interval)
        } else {
            self.interval
        };
        let earned = f64::from(self.params.bitrate_kbps) * 1000.0 * interval / 8.0;
        let earned = earned.clamp(0.0, f64::from(u32::MAX)) as usize;
        let bytes = if self.params.is_length_prefixed {
            earned
        } else {
            get_image_bytes(earned, &self.params)
        };
        self.bytes = bytes.min(self.capacity) & !3;
        // A sequence and a block header
        if self.bytes < 16 {
            self.bytes = 0;
        }
    }
}
