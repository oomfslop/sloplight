//! Spends the bitrate slow frames leave unused on protecting their details

use std::collections::HashMap;
use std::time::Instant;

const PADDING: u32 = 0xffff_ffff;

/// Watches the encoded frames, not the GPU: quantization changes count as picture changes. Asks
/// for parity after 250 ms of similar frames that come slower than negotiated.
pub struct DetailFec {
    nominal_interval: f64,
    blocks: HashMap<u32, u64>,
    record_bytes: usize,
    format: u64,
    last: Option<Instant>,
    interval: f64,
    stable_seconds: f64,
}

#[derive(Default)]
pub struct Parity {
    pub percentage: i32,
    /// What the frame may take with all its parity and headers, in bytes
    pub wire_budget: usize,
}

struct Scan {
    format: u64,
    /// The hash of each block, by its number
    blocks: HashMap<u32, u64>,
    record_bytes: usize,
    unchanged_bytes: usize,
}

fn read_u32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.first_chunk()?))
}

impl DetailFec {
    pub fn new(framerate: i32) -> Self {
        Self {
            nominal_interval: 1.0 / f64::from(framerate.max(1)),
            blocks: HashMap::new(),
            record_bytes: 0,
            format: 0,
            last: None,
            interval: 0.0,
            stable_seconds: 0.0,
        }
    }

    pub fn observe(&mut self, frame: &[u8], at: Instant, bitrate_kbps: i32) -> Parity {
        let elapsed = self
            .last
            .map_or(0.0, |last| at.saturating_duration_since(last).as_secs_f64());
        let limit = self.nominal_interval * 1.01;
        if elapsed > 0.0 && elapsed <= limit {
            // Nothing to spare at the negotiated rate, so no need to look at the frame
            self.blocks.clear();
            self.record_bytes = 0;
            self.last = Some(at);
            self.interval = elapsed;
            self.stable_seconds = 0.0;
            return Parity::default();
        }
        let Some(scan) = self.scan(frame) else {
            self.blocks.clear();
            self.record_bytes = 0;
            self.last = None;
            self.interval = 0.0;
            self.stable_seconds = 0.0;
            return Parity::default();
        };
        let is_similar =
            scan.unchanged_bytes as f64 >= 0.75 * scan.record_bytes.max(self.record_bytes) as f64;
        self.blocks = scan.blocks;
        self.record_bytes = scan.record_bytes;
        self.format = scan.format;
        self.last = Some(at);
        if elapsed <= 0.0 || elapsed > 0.25 {
            self.interval = 0.0;
            self.stable_seconds = 0.0;
            return Parity::default();
        }
        if self.interval > 0.0 {
            self.interval += elapsed / (0.25 + elapsed) * (elapsed - self.interval);
        } else {
            self.interval = elapsed;
        }
        // One late frame doesn't turn it on, one in time turns it off
        let cadence = self.interval.min(elapsed);
        if is_similar && cadence > limit {
            self.stable_seconds += elapsed.min(0.05);
        } else {
            self.stable_seconds = 0.0;
        }
        if self.stable_seconds < 0.25 {
            return Parity::default();
        }
        Parity {
            percentage: (100.0 * (cadence / self.nominal_interval - 1.0)).clamp(0.0, 50.0) as i32,
            // Of one frame: a stall doesn't save up for a burst
            wire_budget: (f64::from(bitrate_kbps.max(0)) * 125.0 * cadence.min(0.05)) as usize,
        }
    }

    /// None if it's no frame in records
    fn scan(&self, frame: &[u8]) -> Option<Scan> {
        let first = read_u32(frame)?;
        let second = read_u32(frame.get(4..)?)?;
        let count = (second & 0xff_ffff) as usize;
        if first >> 31 == 0
            || first == PADDING
            || second >> 24 & 3 != 0
            || count == 0
            || count > (frame.len() - 8) / 8
        {
            return None;
        }
        let mut scan = Scan {
            // Without the sequence number and the block count
            format: u64::from(first & 0x8fff_ffff) << 32 | u64::from(second & 0xff00_0000),
            blocks: HashMap::with_capacity(count),
            record_bytes: 0,
            unchanged_bytes: 0,
        };
        let mut rest = &frame[8..];
        while !rest.is_empty() {
            let header = read_u32(rest)?;
            let index = read_u32(rest.get(4..)?)?;
            let is_padding = header == PADDING;
            let length = if is_padding {
                8 + index as usize * 4
            } else {
                (header >> 16 & 0xfff) as usize * 4
            };
            if length < 8 || length > rest.len() || !is_padding && header >> 31 != 0 {
                return None;
            }
            let record;
            (record, rest) = rest.split_at(length);
            if is_padding {
                continue;
            }
            let mut hash = 0xcbf2_9ce4_8422_2325_u64;
            for (position, &byte) in record.iter().enumerate() {
                // Without the sequence number
                hash ^= u64::from(if position == 3 { byte & 0x8f } else { byte });
                hash = hash.wrapping_mul(0x100_0000_01b3);
            }
            if scan.blocks.insert(index >> 8, hash).is_some() {
                return None;
            }
            if scan.format == self.format && self.blocks.get(&(index >> 8)) == Some(&hash) {
                scan.unchanged_bytes += length;
            }
            scan.record_bytes += length;
        }
        (scan.blocks.len() == count).then_some(scan)
    }
}
