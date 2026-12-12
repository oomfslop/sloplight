use std::ffi::{c_int, c_void};
use std::fmt::Write as _;
#[cfg(unix)]
use std::io;
use std::io::IoSlice;
use std::net::IpAddr;
use std::sync::atomic::{AtomicI32, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};
use std::{mem, ptr, slice, thread};

use aes_gcm::{AeadInPlace, Aes128Gcm};
use log::{debug, error, info, trace, warn};
use socket2::{MsgHdr, SockAddr, Socket};

use super::{
    ControlBuffer, Session, VIDEO, reed_solomon_encode_fn, reed_solomon_new_fn,
    reed_solomon_release_fn, write_control,
};
use crate::WriteBytes;
use crate::http::RawStr;

const RTP_HEADER: usize = 16;
const PACKET_HEADER: usize = 32;
const FRAME_HEADER: usize = 8;
const ENCRYPTION_PREFIX: usize = 32;
const MAX_FEC_BLOCKS: usize = 4;
const MAX_REED_SOLOMON_SHARDS: usize = 255;
const MAX_FEC_BLOCK_SHARDS: usize = 1023;
const MAX_DETAIL_FEC_PERCENTAGE: i32 = 50;
const FLAG_CONTAINS_PIC_DATA: u8 = 0x1;
const FLAG_EOF: u8 = 0x2;
const FLAG_SOF: u8 = 0x4;
const EXTRA_FLAG_RECORD_START: u8 = 0x80;
const PADDING_MAGIC: u32 = 0xffff_ffff;
const FEC_REPORT_WINDOW: u32 = 1024;

#[repr(C)]
pub struct RawReplacement {
    old: RawStr,
    replacement: RawStr,
}

#[repr(C)]
pub struct RawFrame {
    data: *const u8,
    length: usize,
    replacements: *const RawReplacement,
    replacement_count: usize,
    index: i64,
    idr: bool,
    after_ref_frame_invalidation: bool,
    bitrate_kbps: c_int,
    pyrowave_critical_bytes: usize,
    pyrowave_detail_fec_percentage: c_int,
    pyrowave_frame_wire_budget: usize,
    now: i64,
    epoch: i64,
    enqueued: i64,
    captured: i64,
    processed: i64,
}

type Route = unsafe extern "C" fn(
    session: *mut c_void,
    interface_id: *mut u64,
    context: *mut c_void,
    write_alias: WriteBytes,
) -> u64;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RawVideoConfig {
    packet_size: c_int,
    min_required_fec_packets: c_int,
    framerate: c_int,
    pyrowave: bool,
    fec_percentage: c_int,
    pyrowave_critical_fec_percentage: c_int,
    max_batch_size_kb: c_int,
    pacing_batch_demand_limit: bool,
    pub(super) adaptive_pacing: bool,
    pyrowave_peer_link_bps: u64,
    pyrowave_peer_pace_bps: u64,
    route: Option<Route>,
    trace: Option<unsafe extern "C" fn(record: *const u8, length: usize)>,
}

#[repr(C)]
pub struct RawVideoStats {
    frames_sent: u64,
    packets_sent: u64,
    bytes_sent: u64,
    encode_latency_us10: u32,
    last_frame_index: i64,
}

pub struct Video {
    sequence: u32,
    iv_counter: u64,
    cipher: Option<Aes128Gcm>,
    previous: Option<WireFrame>,
    window_started: Option<Instant>,
    lines: u32,
    suppressed: u32,
    logged_pacing: Option<(u64, u64)>,
    last_pacing_log: Option<Instant>,
    last_route_check: Option<Instant>,
    link_bps: u64,
    interface_id: u64,
    link_alias: String,
}

impl Video {
    pub fn new(cipher: Option<Aes128Gcm>) -> Self {
        Video {
            sequence: 0,
            iv_counter: 0,
            cipher,
            previous: None,
            window_started: None,
            lines: 0,
            suppressed: 0,
            logged_pacing: None,
            last_pacing_log: None,
            last_route_check: None,
            link_bps: 0,
            interface_id: 0,
            link_alias: String::new(),
        }
    }
}

#[derive(Clone, Copy)]
struct WireFrame {
    index: i64,
    rtp: u32,
    captured: Instant,
    processed: Option<Instant>,
    enqueued: Instant,
    popped: Instant,
    sent: Instant,
}

pub struct VideoStats {
    frames_sent: AtomicU64,
    packets_sent: AtomicU64,
    bytes_sent: AtomicU64,
    encode_latency_us10: AtomicU32,
    last_frame_index: AtomicI64,
    wire_frame_index: AtomicI64,
    send_failures: AtomicU64,
    bitrate_kbps: AtomicI32,
}

impl Default for VideoStats {
    fn default() -> Self {
        VideoStats {
            frames_sent: AtomicU64::new(0),
            packets_sent: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            encode_latency_us10: AtomicU32::new(0),
            last_frame_index: AtomicI64::new(0),
            wire_frame_index: AtomicI64::new(-1),
            send_failures: AtomicU64::new(0),
            bitrate_kbps: AtomicI32::new(0),
        }
    }
}

struct Tracker {
    message: &'static str,
    units: &'static str,
    min: f64,
    max: f64,
    total: f64,
    calls: u32,
    since: Instant,
}

impl Tracker {
    fn new(message: &'static str, units: &'static str) -> Self {
        Tracker {
            message,
            units,
            min: f64::MAX,
            max: f64::MIN,
            total: 0.0,
            calls: 0,
            since: Instant::now(),
        }
    }

    fn collect(&mut self, value: f64) {
        if !log::log_enabled!(log::Level::Debug) {
            return;
        }
        let now = Instant::now();
        if self.calls == 0 {
            self.since = now;
        } else if now > self.since + Duration::from_secs(20) {
            let units = self.units;
            debug!(
                "{} (min/max/avg): {:.2}{units}/{:.2}{units}/{:.2}{units}",
                self.message,
                self.min,
                self.max,
                self.total / f64::from(self.calls)
            );
            *self = Tracker::new(self.message, units);
        }
        self.min = self.min.min(value);
        self.max = self.max.max(value);
        self.total += value;
        self.calls += 1;
    }
}

struct Trackers {
    processing_latency: Tracker,
    capture_interval: Tracker,
    queue_latency: Tracker,
    sleep: Tracker,
    late: Tracker,
    frame_packets: Tracker,
    batch_packets: Tracker,
    batch_latency: Tracker,
    fec_latency: Tracker,
    network_latency: Tracker,
    burst: Tracker,
    burst_rate: Tracker,
    detail_coverage: Tracker,
}

pub struct Sender {
    link: Link,
    trackers: Trackers,
    next_frame_start: Instant,
    last_capture: Option<Instant>,
    next_burst_log: Instant,
    next_failure_log: Option<Instant>,
    failed_frames: u64,
    replaced: Vec<u8>,
    block: Vec<u8>,
    shards: Vec<*mut u8>,
    plan: Vec<(usize, i32)>,
    record_starts: Vec<bool>,
    trace: String,
}

impl Sender {
    pub fn new() -> Self {
        let now = Instant::now();
        Sender {
            link: Link::new(),
            trackers: Trackers {
                processing_latency: Tracker::new("Frame processing latency", "ms"),
                capture_interval: Tracker::new("Frame capture interval", "ms"),
                queue_latency: Tracker::new("Video packet queue latency", "ms"),
                sleep: Tracker::new("Network: rate control sleep", "ms"),
                late: Tracker::new("Network: rate control late", "ms"),
                frame_packets: Tracker::new("Network: frame packets sent", "packets"),
                batch_packets: Tracker::new("Network: send_batch packet count", "packets"),
                batch_latency: Tracker::new("Network: each send_batch() latency", "ms"),
                fec_latency: Tracker::new("Network: each FEC block latency", "ms"),
                network_latency: Tracker::new("Network: frame's overall network latency", "ms"),
                burst: Tracker::new("Network: frame send burst", "ms"),
                burst_rate: Tracker::new("Network: frame send burst rate (100+ packets)", "Mbps"),
                detail_coverage: Tracker::new("PyroWave: detail packets protected", "%"),
            },
            next_frame_start: now,
            last_capture: None,
            next_burst_log: now,
            next_failure_log: None,
            failed_frames: 0,
            replaced: Vec::new(),
            block: Vec::new(),
            shards: Vec::new(),
            plan: Vec::new(),
            record_starts: Vec::new(),
            trace: String::new(),
        }
    }
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn shift(instant: Instant, ns: i64) -> Instant {
    if ns >= 0 {
        instant + Duration::from_nanos(ns as u64)
    } else {
        instant
            .checked_sub(Duration::from_nanos(ns.unsigned_abs()))
            .unwrap_or(instant)
    }
}

#[derive(Clone, Copy)]
struct Pace {
    packets_per_ms: usize,
    rate_bps: u64,
    wire_bytes: usize,
}

impl Pace {
    fn fixed(packets_per_ms: usize) -> Self {
        Pace {
            packets_per_ms: packets_per_ms.max(1),
            rate_bps: 0,
            wire_bytes: 0,
        }
    }

    fn at_rate(rate_bps: u64, wire_bytes: usize) -> Self {
        let packets_per_ms = if wire_bytes == 0 {
            1
        } else {
            (rate_bps / 8 / 1000 / wire_bytes as u64).max(1) as usize
        };
        if rate_bps == 0 || wire_bytes == 0 {
            return Pace::fixed(packets_per_ms);
        }
        Pace {
            packets_per_ms,
            rate_bps,
            wire_bytes,
        }
    }

    fn offset(&self, packets: usize) -> Duration {
        if self.rate_bps == 0 {
            return Duration::from_nanos((1_000_000 * packets / self.packets_per_ms) as u64);
        }
        let bits = (packets * self.wire_bytes * 8) as u64;
        let whole = bits / self.rate_bps;
        let fraction = (bits % self.rate_bps) as f64 * 1e9 / self.rate_bps as f64;
        Duration::from_nanos(whole * 1_000_000_000 + fraction as u64)
    }
}

fn fec_expanded_packets(data: usize, percentage: i32, min_parity: usize) -> usize {
    let mut parity = (data * percentage.max(0) as usize).div_ceil(100);
    if percentage > 0 && parity < min_parity {
        parity = min_parity;
    }
    data + parity
}

fn parity_shards(data: usize, percentage: i32, min_parity: usize) -> usize {
    if percentage <= 0 {
        return 0;
    }
    (data * percentage as usize).div_ceil(100).max(min_parity)
}

fn packets_per_ms(
    link_bps: u64,
    bitrate_kbps: c_int,
    payload_bytes: usize,
    wire_bytes: usize,
    frame_packets: usize,
    framerate: c_int,
    calibrated_pace_bps: u64,
) -> usize {
    if payload_bytes == 0 || wire_bytes == 0 {
        return 1;
    }
    let wire_bytes = wire_bytes as u64;
    let frame_allowance = (frame_packets as u64 * framerate.max(0) as u64).div_ceil(1000);
    let bitrate_allowance = (bitrate_kbps.max(0) as u64).div_ceil(8 * payload_bytes as u64);
    let demand = frame_allowance.max(bitrate_allowance);
    let calibrated = calibrated_pace_bps / 8 / 1000 / wire_bytes;
    if link_bps == 0 {
        return calibrated.max(demand).max(1) as usize;
    }
    let link = link_bps / 8 / 1000 / wire_bytes;
    let target = if calibrated_pace_bps != 0 {
        calibrated
    } else {
        link_bps * 80 / 100 / 8 / 1000 / wire_bytes
    };
    link.min(target.max(demand)).max(1) as usize
}

fn nominal_wire_demand_bps(
    bitrate_kbps: c_int,
    framerate: c_int,
    payload_blocksize: usize,
    wire_bytes: usize,
    fec_percentage: i32,
    min_parity: usize,
) -> u64 {
    if bitrate_kbps <= 0 || framerate <= 0 || payload_blocksize == 0 {
        return 0;
    }
    let frame_bytes = (bitrate_kbps as u64 * 125).div_ceil(framerate as u64) as usize;
    let total = (frame_bytes + FRAME_HEADER).div_ceil(payload_blocksize);
    let percentage = fec_percentage.max(0);
    let max_data = (MAX_REED_SOLOMON_SHARDS * 100 / (100 + percentage as usize)).max(1);
    let needed = total.div_ceil(max_data).max(1);
    let fec_off = needed > MAX_FEC_BLOCKS;
    let blocks = needed.min(MAX_FEC_BLOCKS);
    let per_block = total.div_ceil(blocks);
    let mut packets = 0;
    let mut remaining = total;
    for block in 0..blocks {
        if remaining == 0 {
            break;
        }
        let data = if block + 1 == blocks {
            remaining
        } else {
            per_block.min(remaining)
        };
        packets += if fec_off {
            data
        } else {
            fec_expanded_packets(data, percentage, min_parity)
        };
        remaining -= data;
    }
    (packets as f64 * wire_bytes as f64 * 8.0 * f64::from(framerate)).ceil() as u64
}

fn plan_pyrowave_blocks(
    plan: &mut Vec<(usize, i32)>,
    total: usize,
    critical: usize,
    critical_percentage: i32,
    min_parity: usize,
    detail_percentage: i32,
    extra_parity_budget: usize,
) {
    plan.clear();
    if total == 0 {
        return;
    }
    let split = |plan: &mut Vec<(usize, i32)>, shards: usize, max_blocks: usize| {
        let count = shards
            .div_ceil(MAX_REED_SOLOMON_SHARDS)
            .clamp(1, max_blocks);
        let per_block = shards.div_ceil(count);
        for i in 0..count {
            plan.push((
                if i + 1 < count {
                    per_block
                } else {
                    shards - per_block * (count - 1)
                },
                0,
            ));
        }
    };
    let critical = critical.min(total);
    let protect = critical != 0
        && critical_percentage > 0
        && critical + parity_shards(critical, critical_percentage, min_parity)
            <= MAX_REED_SOLOMON_SHARDS;
    if !protect {
        split(plan, total, MAX_FEC_BLOCKS);
        return;
    }

    plan.push((critical, critical_percentage));
    let detail_percentage = detail_percentage.clamp(0, MAX_DETAIL_FEC_PERCENTAGE);
    if detail_percentage == 0 || extra_parity_budget == 0 || total <= critical {
        if total > critical {
            split(plan, total - critical, MAX_FEC_BLOCKS - 1);
        }
        return;
    }
    let fine = total - critical;
    let mut budget = extra_parity_budget.min(parity_shards(fine, detail_percentage, 0));
    let capacity = |percentage: i32| {
        let mut data = MAX_REED_SOLOMON_SHARDS;
        while data > 0
            && data + parity_shards(data, percentage, min_parity) > MAX_REED_SOLOMON_SHARDS
        {
            data -= 1;
        }
        data
    };

    for percentage in (1..=detail_percentage).rev() {
        let cap = capacity(percentage);
        if cap == 0 {
            continue;
        }
        let count = fine.div_ceil(cap);
        if count > MAX_FEC_BLOCKS - 1 {
            continue;
        }
        let data = |i: usize| fine / count + usize::from(i < fine % count);
        let parity: usize = (0..count)
            .map(|i| parity_shards(data(i), percentage, min_parity))
            .sum();
        if parity <= budget {
            plan.extend((0..count).map(|i| (data(i), percentage)));
            return;
        }
    }

    let base_parity = parity_shards(critical, critical_percentage, min_parity);
    let mut leading = critical;
    let leading_cap = total.min(capacity(critical_percentage));
    while leading < leading_cap
        && parity_shards(leading + 1, critical_percentage, min_parity) - base_parity <= budget
    {
        leading += 1;
    }
    plan[0].0 = leading;
    budget -= parity_shards(leading, critical_percentage, min_parity) - base_parity;
    let mut remaining = total - leading;
    let cap = capacity(detail_percentage);
    while remaining > 0 && plan.len() < MAX_FEC_BLOCKS && cap > 0 {
        let mut data = remaining.min(cap);
        while data > 0 && parity_shards(data, detail_percentage, min_parity) > budget {
            data -= 1;
        }
        let slots_after = MAX_FEC_BLOCKS - plan.len() - 1;
        if data == 0 || remaining - data > slots_after * MAX_FEC_BLOCK_SHARDS {
            break;
        }
        plan.push((data, detail_percentage));
        budget -= parity_shards(data, detail_percentage, min_parity);
        remaining -= data;
    }
    if remaining > 0 {
        split(plan, remaining, MAX_FEC_BLOCKS - plan.len());
    }
}

fn find_record_starts(frame: &[u8], shard_payload: usize, starts: &mut Vec<bool>) {
    starts.clear();
    if shard_payload == 0 || frame.is_empty() {
        return;
    }
    starts.resize((frame.len() + FRAME_HEADER).div_ceil(shard_payload), false);
    let word =
        |position: usize| u32::from_le_bytes(frame[position..position + 4].try_into().unwrap());
    let mut position = 0;
    while position < frame.len() {
        if frame.len() - position < 8 {
            starts.clear();
            return;
        }
        if (position + FRAME_HEADER).is_multiple_of(shard_payload) || position == 0 {
            starts[(position + FRAME_HEADER) / shard_payload] = true;
        }
        let first = word(position);
        let bytes = if first == PADDING_MAGIC {
            8 + word(position + 4) as usize * 4
        } else if first >> 31 != 0 {
            8
        } else {
            ((first >> 16) & 0xfff) as usize * 4
        };
        if bytes < 8 || bytes > frame.len() - position {
            starts.clear();
            return;
        }
        position += bytes;
    }
}

fn round_to_rtp(duration_ns: i128) -> u32 {
    let numerator = duration_ns * 9;
    let floor = numerator.div_euclid(100_000);
    let remainder = numerator.rem_euclid(100_000);
    let ticks = if remainder * 2 > 100_000 || (remainder * 2 == 100_000 && floor % 2 != 0) {
        floor + 1
    } else {
        floor
    };
    ticks as u32
}

struct Failure {
    cancelled: bool,
    block: usize,
    accepted: usize,
}

impl Session {
    pub fn video_stats(&self) -> RawVideoStats {
        let stats = &self.video_stats;
        RawVideoStats {
            frames_sent: stats.frames_sent.load(Ordering::Relaxed),
            packets_sent: stats.packets_sent.load(Ordering::Relaxed),
            bytes_sent: stats.bytes_sent.load(Ordering::Relaxed),
            encode_latency_us10: stats.encode_latency_us10.load(Ordering::Relaxed),
            last_frame_index: stats.last_frame_index.load(Ordering::Relaxed),
        }
    }

    fn last_sent_frame(&self) -> Option<u32> {
        let index = self.video_stats.wire_frame_index.load(Ordering::Relaxed);
        (index >= 0).then_some(index as u32)
    }

    fn frame_period(&self) -> Duration {
        Duration::from_nanos(1_000_000_000 / self.video_config.framerate.max(1) as u64)
    }

    fn is_sending_cancelled(&self) -> bool {
        self.stop.load(Ordering::Acquire) != 0 || self.stream.stopping.load(Ordering::Acquire)
    }

    pub fn observe_ping(&self, payload: &[u8]) {
        if let Some(pacer) = self.pacer.lock().unwrap().as_mut()
            && payload.len() == 8
            && payload[..4] == [4, 0, 0, 0]
        {
            pacer.last_ping = Some(Instant::now());
        }
    }

    pub fn observe_fec_status(&self, payload: &[u8]) {
        let mut pacer = self.pacer.lock().unwrap();
        let Some(pacer) = pacer.as_mut() else {
            debug!("type [Unknown] {{ 5502 }}\n---data---\n{payload:02x?}\n---end data---");
            return;
        };
        let last_sent = self.last_sent_frame();
        if let Some(last_sent) = last_sent
            && let Some((frame, block)) = pacer.record_fec_report(payload, last_sent)
        {
            pacer.observe_block(frame, last_sent, self.frame_period(), block);
        }
    }

    pub fn tick_pacing(&self, now: Instant) {
        let mut pacer = self.pacer.lock().unwrap();
        let Some(pacer) = pacer.as_mut() else {
            return;
        };
        let stats = &self.video_stats;
        let traffic = Traffic {
            frames: stats.frames_sent.load(Ordering::Relaxed),
            bytes: stats.bytes_sent.load(Ordering::Relaxed),
            packets: stats.packets_sent.load(Ordering::Relaxed),
            send_losses: stats.send_failures.load(Ordering::Relaxed),
        };
        let encoder_kbps = stats.bitrate_kbps.load(Ordering::Relaxed).max(0) as u32;
        let rtt = Duration::from_millis(self.round_trip_time().into());
        let change = pacer.tick(
            now,
            traffic,
            self.last_sent_frame(),
            self.frame_period(),
            encoder_kbps,
            rtt,
        );
        let mut events = mem::take(&mut pacer.events);
        events.cut &= change.is_some();
        log_pacing(&events, pacer, change.map_or(0, |(old, _)| old));
    }

    pub fn send_video(&self, frame: &RawFrame) {
        let addresses = *self.addresses.lock().unwrap();
        let Some(peer) = addresses.peers[VIDEO] else {
            return;
        };
        let now = Instant::now();
        let at = |ns: i64| (ns != 0).then(|| shift(now, ns - frame.now));
        let enqueued = shift(now, frame.enqueued - frame.now);
        let epoch = shift(now, frame.epoch - frame.now);
        let captured = at(frame.captured);
        let processed = at(frame.processed);
        let mut sender = self.stream.sender.lock().unwrap();
        let sender = &mut *sender;
        let mut video = self.video.lock().unwrap();
        let video = &mut *video;
        let config = &self.video_config;
        let stats = &self.video_stats;
        stats
            .bitrate_kbps
            .store(frame.bitrate_kbps, Ordering::Relaxed);

        sender
            .trackers
            .queue_latency
            .collect(milliseconds(now.saturating_duration_since(enqueued)));
        if let Some(captured) = captured {
            if let Some(last) = sender.last_capture {
                sender
                    .trackers
                    .capture_interval
                    .collect(milliseconds(captured.saturating_duration_since(last)));
            }
            sender.last_capture = Some(captured);
        }

        let original = unsafe { slice::from_raw_parts(frame.data, frame.length) };
        let mut replaced = mem::take(&mut sender.replaced);
        let payload = if frame.idr && frame.replacement_count > 0 {
            replaced.clear();
            replaced.extend_from_slice(original);
            let replacements =
                unsafe { slice::from_raw_parts(frame.replacements, frame.replacement_count) };
            for replacement in replacements {
                let (old, new) = unsafe {
                    (
                        replacement.old.as_bytes(),
                        replacement.replacement.as_bytes(),
                    )
                };
                let found = if old.is_empty() {
                    Some(0)
                } else {
                    replaced.windows(old.len()).position(|w| w == old)
                };
                if let Some(start) = found {
                    replaced.splice(start..start + old.len(), new.iter().copied());
                }
            }
            &replaced[..]
        } else {
            original
        };

        let packet_size = config.packet_size.max(0) as usize;
        let blocksize = packet_size + RTP_HEADER;
        let payload_blocksize = blocksize.saturating_sub(PACKET_HEADER);
        if payload_blocksize == 0 {
            sender.replaced = replaced;
            return;
        }
        let mut header = [0u8; FRAME_HEADER];
        header[0] = 0x01;
        header[3] = if frame.idr {
            2
        } else if frame.after_ref_frame_invalidation {
            5
        } else {
            1
        };
        let mut last_length = (payload.len() + FRAME_HEADER) % payload_blocksize;
        if last_length == 0 {
            last_length = payload_blocksize;
        }
        header[4..6].copy_from_slice(&(last_length as u16).to_le_bytes());

        let latency = processed.or(captured).map_or(0, |processed| {
            let us = Instant::now()
                .saturating_duration_since(processed)
                .as_micros();
            let latency = ((us + 50) / 100).min(u16::MAX.into()) as u16;
            sender
                .trackers
                .processing_latency
                .collect(f64::from(latency) / 10.0);
            latency
        });
        header[1..3].copy_from_slice(&latency.to_le_bytes());
        stats
            .encode_latency_us10
            .store(latency.into(), Ordering::Relaxed);

        let fec_percentage = if config.pyrowave {
            0
        } else {
            config.fec_percentage.max(0)
        };
        if config.adaptive_pacing {
            stats.wire_frame_index.store(frame.index, Ordering::Relaxed);
        }

        let total_shards = (FRAME_HEADER + payload.len()).div_ceil(payload_blocksize);
        let critical_shards = if config.pyrowave && frame.pyrowave_critical_bytes != 0 {
            total_shards
                .min((FRAME_HEADER + frame.pyrowave_critical_bytes).div_ceil(payload_blocksize))
        } else {
            0
        };
        header[6..8].copy_from_slice(&(critical_shards.min(u16::MAX.into()) as u16).to_le_bytes());

        let min_required = config.min_required_fec_packets.max(0) as usize;
        let min_parity = if config.pyrowave {
            min_required.max(2)
        } else {
            min_required
        };
        let prefix = if video.cipher.is_some() {
            ENCRYPTION_PREFIX
        } else {
            0
        };
        let wire_bytes = blocksize + 38 + if peer.is_ipv6() { 40 } else { 20 } + 8 + prefix;

        let plan = &mut sender.plan;
        if config.pyrowave {
            let critical_percentage = config.pyrowave_critical_fec_percentage;
            plan_pyrowave_blocks(
                plan,
                total_shards,
                critical_shards,
                critical_percentage,
                min_parity,
                0,
                0,
            );
            if frame.pyrowave_detail_fec_percentage > 0 && critical_shards != 0 {
                let baseline = total_shards
                    + plan
                        .iter()
                        .map(|&(data, percentage)| parity_shards(data, percentage, min_parity))
                        .sum::<usize>();
                let budget = frame.pyrowave_frame_wire_budget / wire_bytes;
                if budget > baseline {
                    plan_pyrowave_blocks(
                        plan,
                        total_shards,
                        critical_shards,
                        critical_percentage,
                        min_parity,
                        frame.pyrowave_detail_fec_percentage,
                        budget - baseline,
                    );
                }
            }
            let protected: usize = plan
                .iter()
                .filter(|&&(_, percentage)| percentage > 0)
                .map(|&(data, _)| data)
                .sum();
            sender.trackers.detail_coverage.collect(
                if total_shards > critical_shards && protected >= critical_shards {
                    100.0 * (protected - critical_shards) as f64
                        / (total_shards - critical_shards) as f64
                } else {
                    0.0
                },
            );
            if plan.iter().any(|&(data, _)| data > MAX_FEC_BLOCK_SHARDS) {
                error!("PyroWave frame too large to send ({total_shards} packets)");
            }
        } else {
            let mut percentage = fec_percentage;
            let max_data = MAX_REED_SOLOMON_SHARDS * 100 / (100 + percentage as usize);
            let framed = total_shards * PACKET_HEADER + FRAME_HEADER + payload.len();
            let mut blocks = framed.div_ceil(max_data * blocksize);
            if blocks > MAX_FEC_BLOCKS {
                warn!(
                    "Skipping FEC for abnormally large encoded frame (needed {blocks} FEC blocks)"
                );
                percentage = 0;
                blocks = MAX_FEC_BLOCKS;
            }
            let aligned = (framed / blocks).div_ceil(blocksize);
            if aligned >= 1024 {
                error!(
                    "Encoder produced a frame too large to send! Is the encoder broken? (needed {aligned} packets)"
                );
            }
            plan.clear();
            for block in 0..blocks {
                let data = if block + 1 == blocks {
                    total_shards.saturating_sub(aligned * block)
                } else {
                    aligned
                };
                plan.push((data, percentage));
            }
        }

        let bitrate = frame.bitrate_kbps;
        let framerate = config.framerate;
        let mut packets_in_1ms = 800_000 / blocksize / 8;
        let mut adaptive = None;
        if config.pyrowave {
            self.refresh_route(video, now);
            let link_bps = match (video.link_bps, config.pyrowave_peer_link_bps) {
                (0, receiver) | (receiver, 0) => receiver,
                (host, receiver) => host.min(receiver),
            };
            packets_in_1ms = packets_per_ms(
                link_bps,
                bitrate,
                payload_blocksize,
                wire_bytes,
                (frame.length + FRAME_HEADER).div_ceil(payload_blocksize),
                framerate,
                config.pyrowave_peer_pace_bps,
            );
            let source = (link_bps, video.interface_id);
            if video.logged_pacing != Some(source)
                && video.last_pacing_log.is_none_or(|last| {
                    now.saturating_duration_since(last) >= Duration::from_secs(30)
                })
            {
                video.logged_pacing = Some(source);
                video.last_pacing_log = Some(now);
                let kind = if cfg!(windows) {
                    "LUID"
                } else if cfg!(target_os = "linux") {
                    "ifindex"
                } else {
                    "interface"
                };
                let pace = match config.pyrowave_peer_pace_bps {
                    0 => "default 80% of link".to_owned(),
                    bps => format!("client-calibrated {} Mbps", bps / 1_000_000),
                };
                info!(
                    "PyroWave pacing: {} -> {} via {}, {kind} {}, routed_link_bps {link_bps}{}, {packets_in_1ms} packets/ms at {wire_bytes} wire bytes ({} Mbps), payload {payload_blocksize} bytes, stream {bitrate} kbps at {framerate} fps, pace {pace}",
                    addresses
                        .local
                        .map_or_else(String::new, |ip| ip.to_string()),
                    peer.ip(),
                    video.link_alias,
                    video.interface_id,
                    if link_bps == 0 {
                        " (fallback: frame/bitrate demand)"
                    } else {
                        ""
                    },
                    packets_in_1ms * wire_bytes * 8 / 1000,
                );
            }
        } else if config.adaptive_pacing {
            let ceiling = (packets_in_1ms * wire_bytes * 8000) as u64;
            let needed = nominal_wire_demand_bps(
                bitrate,
                framerate,
                payload_blocksize,
                wire_bytes,
                config.fec_percentage,
                min_parity,
            );
            let mut pacer = self.pacer.lock().unwrap();
            if let Some(pacer) = pacer.as_mut() {
                let rate = pacer.rate(ceiling, needed, bitrate.max(0) as u32);
                let events = mem::take(&mut pacer.events);
                log_pacing(&events, pacer, 0);
                let pace = Pace::at_rate(rate, wire_bytes);
                packets_in_1ms = pace.packets_per_ms;
                adaptive = Some(pace);
            }
        } else if config.pacing_batch_demand_limit {
            let frame_packets = plan
                .iter()
                .map(|&(data, percentage)| fec_expanded_packets(data, percentage, min_parity))
                .sum();
            packets_in_1ms = packets_per_ms(
                0,
                bitrate,
                payload_blocksize,
                wire_bytes,
                frame_packets,
                framerate,
                0,
            );
        }
        let pace = adaptive.unwrap_or_else(|| Pace::fixed(packets_in_1ms));
        let adaptive = adaptive.is_some();

        let datagram = blocksize + prefix;
        let mut max_batch_bytes = 64 * 1024;
        if !config.pyrowave {
            max_batch_bytes = max_batch_bytes.min(config.max_batch_size_kb.max(0) as usize * 1024);
        }
        if config.pyrowave || config.pacing_batch_demand_limit || config.adaptive_pacing {
            max_batch_bytes = max_batch_bytes.min(packets_in_1ms.saturating_mul(datagram));
        }
        let batch_size = if blocksize > max_batch_bytes || prefix > max_batch_bytes - blocksize {
            1
        } else {
            (max_batch_bytes / datagram).clamp(1, 64)
        };

        let frame_start = sender.next_frame_start.max(Instant::now());
        let duplicate = captured.is_none();
        let captured = captured.unwrap_or(sender.next_frame_start);
        let rtp = round_to_rtp(if duplicate {
            captured.saturating_duration_since(epoch).as_nanos() as i128
        } else {
            i128::from(frame.captured) - i128::from(frame.epoch)
        });

        if critical_shards != 0 {
            find_record_starts(original, payload_blocksize, &mut sender.record_starts);
        } else {
            sender.record_starts.clear();
        }

        trace!("Generating {} FEC blocks", sender.plan.len());
        let layout = Layout {
            header,
            blocksize,
            prefix,
            min_parity,
            rtp,
            frame_start,
            pace,
            batch_size,
            duplicate,
            to: SockAddr::from(peer),
            source: addresses.local,
            popped: now,
        };
        let mut accepted = 0;
        let result = self.send_blocks(sender, video, frame, payload, &layout, &mut accepted);
        sender.replaced = replaced;
        stats
            .packets_sent
            .fetch_add(accepted as u64, Ordering::Relaxed);
        stats
            .bytes_sent
            .fetch_add((accepted * datagram) as u64, Ordering::Relaxed);

        let (frame_packets, burst) = match result {
            Ok(sent) => sent,
            Err(failure) => {
                if !failure.cancelled {
                    stats.send_failures.fetch_add(1, Ordering::Relaxed);
                    sender.failed_frames += 1;
                    let now = Instant::now();
                    if sender.next_failure_log.is_none_or(|next| now >= next) {
                        warn!(
                            "Video frame send aborted: frame={}; block={}; packets accepted in failed batch={}; failed frames since previous report={}",
                            frame.index, failure.block, failure.accepted, sender.failed_frames
                        );
                        sender.failed_frames = 0;
                        sender.next_failure_log = Some(now + Duration::from_secs(5));
                    }
                }
                return;
            }
        };

        if let Some(burst) = burst {
            let burst_ms = milliseconds(
                burst
                    .last_return
                    .saturating_duration_since(burst.first_send),
            );
            sender.trackers.burst.collect(burst_ms);
            let bytes = frame_packets * datagram;
            let mbps = if burst_ms > 0.0 {
                bytes as f64 * 8.0 / burst_ms / 1000.0
            } else {
                0.0
            };
            if frame_packets >= 100 {
                sender.trackers.burst_rate.collect(mbps);
                let now = Instant::now();
                if now >= sender.next_burst_log {
                    sender.next_burst_log = now + Duration::from_secs(1);
                    let pacing = if adaptive {
                        let applied = if pace.rate_bps != 0 {
                            pace.rate_bps
                        } else {
                            (pace.packets_per_ms * pace.wire_bytes * 8000) as u64
                        };
                        format!(
                            "{} kbps, bursts up to {packets_in_1ms} packets",
                            applied / 1000
                        )
                    } else {
                        format!("{packets_in_1ms} packets/ms")
                    };
                    debug!(
                        "Network: frame {} send burst {burst_ms} ms for {frame_packets} packets ({bytes} UDP payload bytes, {mbps} Mbps); paced sleep {} ms, in send_batch() {} ms (longest {} ms), fallback batches {}, pacing {pacing}",
                        frame.index,
                        burst.sleep_ms,
                        burst.send_ms,
                        burst.max_send_ms,
                        burst.fallback_batches
                    );
                }
            }
        }

        let sent = Instant::now();
        if let Some(write) = config.trace {
            let to_ns = |instant: Instant| {
                if instant >= now {
                    frame.now + instant.duration_since(now).as_nanos() as i64
                } else {
                    frame.now - now.duration_since(instant).as_nanos() as i64
                }
            };
            let wall_ns = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let line = &mut sender.trace;
            line.clear();
            let _ = write!(line, "kind=rtp frame={}", frame.index);
            let _ = if duplicate {
                write!(
                    line,
                    " timestamp_source=synthetic synthetic_ns={} rtp={rtp}",
                    to_ns(captured)
                )
            } else if let Some(previous) = &video.previous {
                write!(
                    line,
                    " timestamp_source=drm raw_ns={} rtp={rtp} previous_rtp={} delta={}",
                    frame.captured,
                    previous.rtp,
                    rtp.wrapping_sub(previous.rtp)
                )
            } else {
                write!(
                    line,
                    " timestamp_source=drm raw_ns={} rtp={rtp} previous_rtp=none delta=none",
                    frame.captured
                )
            };
            let _ = write!(line, " send_ns={} wall_ns={wall_ns}", to_ns(sent));
            unsafe { write(line.as_ptr(), line.len()) };
        }

        if !duplicate {
            let current = WireFrame {
                index: frame.index,
                rtp,
                captured,
                processed,
                enqueued,
                popped: now,
                sent,
            };
            if video
                .previous
                .is_some_and(|previous| current.index <= previous.index)
            {
                video.previous = None;
                video.window_started = Some(sent);
                video.lines = 0;
                video.suppressed = 0;
            }
            let window_started = *video.window_started.get_or_insert(now);
            if let Some(previous) = video.previous
                && current
                    .captured
                    .saturating_duration_since(previous.captured)
                    >= Duration::from_millis(40)
            {
                if sent.saturating_duration_since(window_started) >= Duration::from_secs(10) {
                    if video.suppressed != 0 {
                        debug!(
                            "Host video gap timeline: suppressed={} events in the previous rate-limit window",
                            video.suppressed
                        );
                    }
                    video.window_started = Some(sent);
                    video.lines = 0;
                    video.suppressed = 0;
                }
                if video.lines < 8 {
                    let elapsed = |end: Instant, start: Instant| {
                        if end >= start {
                            milliseconds(end - start)
                        } else {
                            -milliseconds(start - end)
                        }
                    };
                    let describe = |f: &WireFrame| {
                        format!(
                            "frame={},rtp={},source_to_enqueue={}ms,host_to_enqueue={}ms,queue={}ms,pop_to_send={}ms",
                            f.index,
                            f.rtp,
                            elapsed(f.enqueued, f.captured),
                            f.processed.map_or(-1.0, |p| elapsed(f.enqueued, p)),
                            elapsed(f.popped, f.enqueued),
                            elapsed(f.sent, f.popped)
                        )
                    };
                    debug!(
                        "Host video gap timeline: source_gap={}ms prev={{{}}} curr={{{}}}",
                        elapsed(current.captured, previous.captured),
                        describe(&previous),
                        describe(&current)
                    );
                    video.lines += 1;
                } else {
                    video.suppressed += 1;
                }
            }
            video.previous = Some(current);
        }

        stats.frames_sent.fetch_add(1, Ordering::Relaxed);
        stats.last_frame_index.store(frame.index, Ordering::Relaxed);
    }

    fn refresh_route(&self, video: &mut Video, now: Instant) {
        if video
            .last_route_check
            .is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(2))
        {
            return;
        }
        video.last_route_check = Some(now);
        video.link_bps = 0;
        video.interface_id = 0;
        video.link_alias.clear();
        if let Some(route) = self.video_config.route {
            unsafe extern "C" fn write_alias(context: *mut c_void, data: *const u8, length: usize) {
                let alias = unsafe { &mut *context.cast::<String>() };
                alias.push_str(&String::from_utf8_lossy(unsafe {
                    slice::from_raw_parts(data, length)
                }));
            }
            video.link_bps = unsafe {
                route(
                    self.context,
                    &mut video.interface_id,
                    ptr::from_mut(&mut video.link_alias).cast(),
                    write_alias,
                )
            };
        }
        if video.link_alias.is_empty() {
            video.link_alias.push_str("unavailable");
        }
    }

    fn send_blocks(
        &self,
        sender: &mut Sender,
        video: &mut Video,
        frame: &RawFrame,
        payload: &[u8],
        layout: &Layout,
        accepted: &mut usize,
    ) -> Result<(usize, Option<Burst>), Failure> {
        let &Layout {
            ref header,
            blocksize,
            prefix,
            min_parity,
            rtp,
            frame_start,
            ref pace,
            batch_size,
            duplicate,
            ref to,
            source,
            popped,
        } = layout;
        let socket = &self.stream.sockets[VIDEO];
        let payload_blocksize = blocksize - PACKET_HEADER;
        let stride = blocksize + prefix;
        let blocks = sender.plan.len();
        let mut sequence = video.sequence;
        let mut first_shard = 0;
        let mut frame_sent = 0;
        let mut group_sent = 0;
        let mut burst: Option<Burst> = None;

        for block_index in 0..blocks {
            let (data_shards, mut percentage) = sender.plan[block_index];
            let fec_start = Instant::now();
            let mut parity = (data_shards * percentage as usize).div_ceil(100);
            if parity < min_parity && percentage != 0 {
                parity = min_parity;
                percentage = (100 * parity / data_shards) as i32;
                trace!("Increasing FEC percentage to {percentage} to meet parity shard minimum");
            }
            if percentage == 0 {
                parity = 0;
            }
            let shards = data_shards + parity;
            let multi_fec_blocks = ((block_index << 4) | ((blocks - 1) << 6)) as u8;

            sender.block.resize(shards * stride, 0);
            for i in 0..data_shards {
                let slot = &mut sender.block[i * stride + prefix..(i + 1) * stride];
                let (packet, data) = slot.split_at_mut(PACKET_HEADER);
                packet.fill(0);
                let start = (first_shard + i) * payload_blocksize;
                let end = (start + payload_blocksize).min(FRAME_HEADER + payload.len());
                let copied = end.saturating_sub(start);
                if start == 0 {
                    let head = FRAME_HEADER.min(copied);
                    data[..head].copy_from_slice(&header[..head]);
                    data[head..copied].copy_from_slice(&payload[..copied - head]);
                } else if copied > 0 {
                    data[..copied]
                        .copy_from_slice(&payload[start - FRAME_HEADER..end - FRAME_HEADER]);
                }
                data[copied..].fill(0);

                packet[16..20]
                    .copy_from_slice(&((sequence.wrapping_add(i as u32)) << 8).to_le_bytes());
                packet[20..24].copy_from_slice(&(frame.index as u32).to_le_bytes());
                packet[24] = FLAG_CONTAINS_PIC_DATA
                    | if i == 0 { FLAG_SOF } else { 0 }
                    | if i + 1 == data_shards { FLAG_EOF } else { 0 };
                if sender.record_starts.get(first_shard + i) == Some(&true) {
                    packet[25] |= EXTRA_FLAG_RECORD_START;
                }
                packet[26] = 0x10;
                packet[27] = multi_fec_blocks;
            }

            if parity != 0 {
                let rs =
                    unsafe { reed_solomon_new_fn.unwrap()(data_shards as c_int, parity as c_int) };
                if rs.is_null() {
                    error!("Couldn't create the FEC encoder for {data_shards}+{parity} shards");
                    return Err(Failure {
                        cancelled: false,
                        block: block_index,
                        accepted: 0,
                    });
                }
                let base = sender.block.as_mut_ptr();
                sender.shards.clear();
                sender
                    .shards
                    .extend((0..shards).map(|i| unsafe { base.add(i * stride + prefix) }));
                unsafe {
                    reed_solomon_encode_fn.unwrap()(
                        rs,
                        sender.shards.as_mut_ptr(),
                        shards as c_int,
                        blocksize as c_int,
                    );
                    if let Some(release) = reed_solomon_release_fn {
                        release(rs);
                    }
                }
            }
            sender
                .trackers
                .fec_latency
                .collect(milliseconds(fec_start.elapsed()));

            video.sequence = sequence.wrapping_add(shards as u32);

            let fec_info = ((data_shards << 22) | ((percentage as usize) << 4)) as u32;
            let mut next = 0;
            for x in 0..shards {
                let slot = &mut sender.block[x * stride..(x + 1) * stride];
                let (encryption, packet) = slot.split_at_mut(prefix);
                packet[28..32].copy_from_slice(&(fec_info | (x << 12) as u32).to_le_bytes());
                packet[0] = 0x80 | 0x10;
                packet[2..4]
                    .copy_from_slice(&(sequence.wrapping_add(x as u32) as u16).to_be_bytes());
                packet[4..8].copy_from_slice(&rtp.to_be_bytes());
                packet[27] = multi_fec_blocks;
                packet[20..24].copy_from_slice(&(frame.index as u32).to_le_bytes());

                if let Some(cipher) = &video.cipher {
                    let mut iv = [0u8; 12];
                    iv[..8].copy_from_slice(&video.iv_counter.to_le_bytes());
                    iv[11] = b'V';
                    video.iv_counter = video.iv_counter.wrapping_add(1);
                    let Ok(tag) = cipher.encrypt_in_place_detached(&iv.into(), &[], packet) else {
                        error!("Couldn't encrypt video data");
                        return Err(Failure {
                            cancelled: false,
                            block: block_index,
                            accepted: 0,
                        });
                    };
                    encryption[..12].copy_from_slice(&iv);
                    encryption[12..16].copy_from_slice(&(frame.index as u32).to_le_bytes());
                    encryption[16..].copy_from_slice(&tag);
                }

                if x + 1 - next < batch_size && x + 1 != shards {
                    continue;
                }
                if self.is_sending_cancelled() {
                    return Err(Failure {
                        cancelled: true,
                        block: block_index,
                        accepted: 0,
                    });
                }
                if group_sent >= pace.packets_per_ms || frame_sent == 0 {
                    let due = frame_start + pace.offset(frame_sent);
                    let now = Instant::now();
                    if now < due {
                        sender.trackers.sleep.collect(milliseconds(due - now));
                        sender.link.timer.sleep(due - now);
                        if let Some(burst) = &mut burst {
                            burst.sleep_ms += milliseconds(now.elapsed());
                        }
                    } else {
                        sender.trackers.late.collect(milliseconds(now - due));
                    }
                    group_sent = 0;
                }

                let count = x + 1 - next;
                sender.trackers.batch_packets.collect(count as f64);
                let send_start = Instant::now();
                let burst = burst.get_or_insert(Burst {
                    first_send: send_start,
                    last_return: send_start,
                    sleep_ms: 0.0,
                    send_ms: 0.0,
                    max_send_ms: 0.0,
                    fallback_batches: 0,
                });
                let batch = sender.link.send(
                    socket,
                    to,
                    source,
                    &sender.block[next * stride..(x + 1) * stride],
                    stride,
                    &|| self.is_sending_cancelled(),
                );
                burst.fallback_batches += usize::from(batch.fallback);
                *accepted += batch.accepted;
                group_sent += batch.accepted;
                frame_sent += batch.accepted;
                sender.next_frame_start = frame_start + pace.offset(frame_sent);
                if batch.accepted < count {
                    return Err(Failure {
                        cancelled: self.is_sending_cancelled(),
                        block: block_index,
                        accepted: batch.accepted,
                    });
                }
                burst.last_return = Instant::now();
                let send_ms = milliseconds(burst.last_return - send_start);
                sender.trackers.batch_latency.collect(send_ms);
                burst.send_ms += send_ms;
                burst.max_send_ms = burst.max_send_ms.max(send_ms);
                next = x + 1;
            }

            sender.next_frame_start = frame_start + pace.offset(frame_sent);
            sender.trackers.frame_packets.collect(frame_sent as f64);
            sender
                .trackers
                .network_latency
                .collect(milliseconds(popped.elapsed()));
            trace!(
                "Sent Frame seq [{}] pts [{rtp}] shards [{shards}/{percentage}%]{}{}{}",
                frame.index,
                if duplicate { " Dupe" } else { "" },
                if frame.idr { " Key" } else { "" },
                if frame.after_ref_frame_invalidation {
                    " RFI"
                } else {
                    ""
                }
            );
            first_shard += data_shards;
            sequence = sequence.wrapping_add(shards as u32);
        }
        Ok((frame_sent, burst))
    }
}

struct Layout {
    header: [u8; FRAME_HEADER],
    blocksize: usize,
    prefix: usize,
    min_parity: usize,
    rtp: u32,
    frame_start: Instant,
    pace: Pace,
    batch_size: usize,
    duplicate: bool,
    to: SockAddr,
    source: Option<IpAddr>,
    popped: Instant,
}

struct Burst {
    first_send: Instant,
    last_return: Instant,
    sleep_ms: f64,
    send_ms: f64,
    max_send_ms: f64,
    fallback_batches: usize,
}

struct Batch {
    accepted: usize,
    fallback: bool,
}

struct Link {
    timer: Timer,
    #[cfg(windows)]
    failed_batches: u64,
    #[cfg(windows)]
    next_batch_log: Option<Instant>,
    #[cfg(windows)]
    suppressed_sends: u64,
    #[cfg(windows)]
    next_send_log: Option<Instant>,
}

impl Link {
    fn new() -> Self {
        Link {
            timer: Timer::new(),
            #[cfg(windows)]
            failed_batches: 0,
            #[cfg(windows)]
            next_batch_log: None,
            #[cfg(windows)]
            suppressed_sends: 0,
            #[cfg(windows)]
            next_send_log: None,
        }
    }

    #[cfg(target_os = "linux")]
    fn send(
        &mut self,
        socket: &Socket,
        to: &SockAddr,
        source: Option<IpAddr>,
        data: &[u8],
        size: usize,
        _cancelled: &dyn Fn() -> bool,
    ) -> Batch {
        use std::os::fd::AsRawFd;
        let count = data.len() / size;
        let mut sent = 0;
        while sent < count {
            let segments = (count - sent).min(65536 / 1500);
            let mut control = ControlBuffer([0; 64]);
            let length = write_control(&mut control, source, (segments > 1).then_some(size as u16));
            let buffers = [IoSlice::new(&data[sent * size..(sent + segments) * size])];
            let message = MsgHdr::new()
                .with_addr(to)
                .with_buffers(&buffers)
                .with_control(&control.0[..length]);
            match send_blocking(socket, &message) {
                Ok(bytes) => sent += bytes / size,
                Err(e) => {
                    trace!("sendmsg() failed: {e}");
                    break;
                }
            }
        }

        let mut control = ControlBuffer([0; 64]);
        let length = write_control(&mut control, source, None);
        while sent < count {
            let batch = (count - sent).min(64);
            let mut iovecs: [libc::iovec; 64] = unsafe { mem::zeroed() };
            let mut messages: [libc::mmsghdr; 64] = unsafe { mem::zeroed() };
            for i in 0..batch {
                iovecs[i] = libc::iovec {
                    iov_base: data[(sent + i) * size..].as_ptr().cast_mut().cast(),
                    iov_len: size,
                };
                let header = &mut messages[i].msg_hdr;
                header.msg_name = to.as_ptr().cast_mut().cast();
                header.msg_namelen = to.len();
                header.msg_iov = &mut iovecs[i];
                header.msg_iovlen = 1;
                if length != 0 {
                    header.msg_control = control.0.as_mut_ptr().cast();
                    header.msg_controllen = length;
                }
            }
            let result =
                unsafe { libc::sendmmsg(socket.as_raw_fd(), messages.as_mut_ptr(), batch as _, 0) };
            if result < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::WouldBlock && wait_writable(socket) {
                    continue;
                }
                warn!("sendmmsg() failed: {e}");
                break;
            }
            sent += result as usize;
        }
        Batch {
            accepted: sent,
            fallback: false,
        }
    }

    #[cfg(target_os = "macos")]
    fn send(
        &mut self,
        socket: &Socket,
        to: &SockAddr,
        source: Option<IpAddr>,
        data: &[u8],
        size: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> Batch {
        let mut control = ControlBuffer([0; 64]);
        let length = write_control(&mut control, source, None);
        let mut accepted = 0;
        for datagram in data.chunks_exact(size) {
            if cancelled() {
                break;
            }
            let buffers = [IoSlice::new(datagram)];
            let message = MsgHdr::new()
                .with_addr(to)
                .with_buffers(&buffers)
                .with_control(&control.0[..length]);
            if let Err(e) = send_blocking(socket, &message) {
                warn!("sendmsg() failed: {e}");
                break;
            }
            accepted += 1;
        }
        Batch {
            accepted,
            fallback: true,
        }
    }

    #[cfg(windows)]
    fn send(
        &mut self,
        socket: &Socket,
        to: &SockAddr,
        source: Option<IpAddr>,
        data: &[u8],
        size: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> Batch {
        use windows::Win32::Networking::WinSock::{
            WSAEINTR, WSAEINVAL, WSAEMSGSIZE, WSAENOPROTOOPT, WSAEOPNOTSUPP,
        };
        let count = data.len() / size;
        let mut control = ControlBuffer([0; 64]);
        let length = write_control(&mut control, source, (count > 1).then_some(size as u16));
        let buffers = [IoSlice::new(data)];
        let message = MsgHdr::new()
            .with_addr(to)
            .with_buffers(&buffers)
            .with_control(&control.0[..length]);
        let error = match self.send_retrying(socket, &message, cancelled) {
            Ok(()) => {
                return Batch {
                    accepted: count,
                    fallback: false,
                };
            }
            Err(error) => error,
        };
        let ipv6 = to.is_ipv6();
        let fallback = count > 1
            && ([WSAEINVAL.0, WSAEOPNOTSUPP.0, WSAENOPROTOOPT.0].contains(&error)
                || error == WSAEMSGSIZE.0 && size <= if ipv6 { 65527 } else { 65507 });
        if error == WSAEINTR.0 {
            return Batch {
                accepted: 0,
                fallback: false,
            };
        }
        self.failed_batches += 1;
        let now = Instant::now();
        if self.next_batch_log.is_none_or(|next| now >= next) {
            let message = format!(
                "WSASendMsg() batch failed: {error}; packets={count}; bytes={}; failed batches since previous report={}; {}",
                data.len(),
                self.failed_batches,
                if fallback {
                    "falling back to individual sends"
                } else {
                    "batch was not sent"
                }
            );
            if fallback {
                debug!("{message}");
            } else {
                warn!("{message}");
            }
            self.failed_batches = 0;
            self.next_batch_log = Some(now + Duration::from_secs(5));
        }
        if !fallback {
            return Batch {
                accepted: 0,
                fallback: false,
            };
        }

        let length = write_control(&mut control, source, None);
        let mut accepted = 0;
        for datagram in data.chunks_exact(size) {
            let buffers = [IoSlice::new(datagram)];
            let message = MsgHdr::new()
                .with_addr(to)
                .with_buffers(&buffers)
                .with_control(&control.0[..length]);
            match self.send_retrying(socket, &message, cancelled) {
                Ok(()) => accepted += 1,
                Err(error) => {
                    if error != WSAEINTR.0 {
                        let now = Instant::now();
                        if self.next_send_log.is_none_or(|next| now >= next) {
                            let suppressed = mem::take(&mut self.suppressed_sends);
                            if suppressed == 0 {
                                warn!("WSASendMsg() failed: {error}");
                            } else {
                                warn!(
                                    "WSASendMsg() failed: {error} ({suppressed} similar failures suppressed)"
                                );
                            }
                            self.next_send_log = Some(now + Duration::from_secs(5));
                        } else {
                            self.suppressed_sends += 1;
                        }
                    }
                    break;
                }
            }
        }
        Batch {
            accepted,
            fallback: true,
        }
    }

    #[cfg(windows)]
    fn send_retrying(
        &mut self,
        socket: &Socket,
        message: &MsgHdr,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), i32> {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Networking::WinSock::{
            FD_SET, SOCKET, SOCKET_ERROR, TIMEVAL, WSAEINTR, WSAENOBUFS, WSAEWOULDBLOCK,
            WSAGetLastError, select,
        };
        let deadline = Instant::now() + Duration::from_millis(2);
        let mut last_error = None;
        loop {
            if cancelled() {
                return Err(WSAEINTR.0);
            }
            if let Some(error) = last_error
                && Instant::now() >= deadline
            {
                return Err(error);
            }
            let error = match socket.sendmsg(message, 0) {
                Ok(_) => return Ok(()),
                Err(e) => e.raw_os_error().unwrap_or_default(),
            };
            if error != WSAENOBUFS.0 && error != WSAEWOULDBLOCK.0 {
                return Err(error);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(error);
            }
            let remaining = deadline - now;
            let mut writable = FD_SET {
                fd_count: 1,
                ..Default::default()
            };
            writable.fd_array[0] = SOCKET(socket.as_raw_socket() as usize);
            let timeout = TIMEVAL {
                tv_sec: 0,
                tv_usec: remaining.as_micros().clamp(1, 1000) as i32,
            };
            let ready = unsafe { select(0, None, Some(&mut writable), None, Some(&timeout)) };
            if ready == SOCKET_ERROR {
                return Err(unsafe { WSAGetLastError() }.0);
            }
            if ready > 0 && error == WSAENOBUFS.0 {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if !remaining.is_zero() {
                    self.timer.sleep(remaining.min(Duration::from_micros(100)));
                }
            }
            last_error = Some(error);
        }
    }
}

#[cfg(unix)]
fn wait_writable(socket: &Socket) -> bool {
    use std::os::fd::AsRawFd;
    let mut descriptor = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    if unsafe { libc::poll(&mut descriptor, 1, -1) } == 1 {
        return true;
    }
    warn!("poll() failed: {}", io::Error::last_os_error());
    false
}

#[cfg(unix)]
fn send_blocking(socket: &Socket, message: &MsgHdr) -> io::Result<usize> {
    loop {
        match socket.sendmsg(message, 0) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && wait_writable(socket) => {}
            result => return result,
        }
    }
}

#[cfg(not(windows))]
struct Timer;

#[cfg(not(windows))]
impl Timer {
    fn new() -> Self {
        Timer
    }

    fn sleep(&self, duration: Duration) {
        thread::sleep(duration);
    }
}

#[cfg(windows)]
struct Timer(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Timer {
    fn new() -> Self {
        use windows::Win32::System::Threading::{
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, TIMER_ALL_ACCESS,
        };
        use windows::core::PCWSTR;
        let create = |flags| unsafe {
            CreateWaitableTimerExW(None, PCWSTR::null(), flags, TIMER_ALL_ACCESS.0)
        };
        Timer(
            create(CREATE_WAITABLE_TIMER_HIGH_RESOLUTION)
                .or_else(|_| create(0))
                .unwrap_or_else(|e| {
                    error!(
                        "Unable to create high_precision_timer, CreateWaitableTimerEx() failed: {e}"
                    );
                    Default::default()
                }),
        )
    }

    fn sleep(&self, duration: Duration) {
        use windows::Win32::System::Threading::{SetWaitableTimer, WaitForSingleObject};
        if self.0.is_invalid() {
            thread::sleep(duration);
            return;
        }
        if duration.is_zero() || duration > Duration::from_secs(5) {
            return;
        }
        let due = -((duration.as_nanos() as i64 + 99) / 100).max(1);
        if let Err(e) = unsafe { SetWaitableTimer(self.0, &due, 0, None, None, false) } {
            error!("Unable to arm high_precision_timer: {e}");
            return;
        }
        let timeout_ms = duration.as_nanos().div_ceil(1_000_000) as u32 + 1;
        unsafe { WaitForSingleObject(self.0, timeout_ms) };
    }
}

#[cfg(windows)]
impl Drop for Timer {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.0) };
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Traffic {
    frames: u64,
    bytes: u64,
    packets: u64,
    send_losses: u64,
}

#[derive(Default)]
struct Events {
    started: bool,
    probe_started: bool,
    probe_accepted: bool,
    probe_rejected: bool,
    probe_retracted: bool,
    cut: bool,
    cut_by_failed_frames: bool,
    ceiling_confirmed: bool,
}

enum Block {
    Clean,
    Recovered(u16),
    Unrecoverable,
}

struct Probe {
    stable: u64,
    started: Instant,
    settle: Duration,
}

pub struct Pacer {
    initialized: bool,
    startup: bool,
    ceiling: u64,
    floor: u64,
    limit: Option<u64>,
    last_sample: Option<(Instant, Traffic)>,
    last_ping: Option<Instant>,
    minimum_rtt: Option<Duration>,
    after_frame: Option<u32>,
    reported_frames: Vec<(u32, bool)>,
    lost_frames: u32,
    failed_frames: u32,
    lost_packets: u64,
    any_loss: bool,
    clean_since: Option<Instant>,
    probe: Option<Probe>,
    awaiting_fence: bool,
    recovery_hold: Duration,
    events: Events,
    reports: Vec<(u32, u8, u8)>,
}

fn startup_feedback_wait(rtt: Duration) -> Duration {
    (rtt * 2 + Duration::from_millis(100)).max(Duration::from_millis(500))
}

impl Pacer {
    pub fn new() -> Self {
        Pacer {
            initialized: false,
            startup: true,
            ceiling: 0,
            floor: 0,
            limit: None,
            last_sample: None,
            last_ping: None,
            minimum_rtt: None,
            after_frame: None,
            reported_frames: Vec::new(),
            lost_frames: 0,
            failed_frames: 0,
            lost_packets: 0,
            any_loss: false,
            clean_since: None,
            probe: None,
            awaiting_fence: false,
            recovery_hold: Duration::from_secs(8),
            events: Events::default(),
            reports: Vec::new(),
        }
    }

    fn current(&self) -> u64 {
        self.limit.unwrap_or(self.ceiling)
    }

    fn rate(&mut self, ceiling: u64, needed: u64, encoder_kbps: u32) -> u64 {
        let previous_rate = self.current();
        let previous_ceiling = self.ceiling;
        let previous_floor = self.floor;
        self.ceiling = ceiling.max(1);
        self.floor = needed
            .saturating_add(needed / 4)
            .max(1_000_000)
            .min(self.ceiling);
        if !self.initialized {
            self.initialized = true;
            self.limit = Some(
                u64::from(encoder_kbps)
                    .saturating_mul(2000)
                    .clamp(self.floor, self.ceiling),
            );
            self.events.started = true;
        } else if self.ceiling != previous_ceiling || self.floor != previous_floor {
            if self.ceiling != previous_ceiling {
                self.last_ping = None;
                self.minimum_rtt = None;
            }
            if self.ceiling > previous_ceiling && self.limit.is_none() {
                self.limit = Some(previous_rate);
                self.startup = !self.any_loss;
            }
            if let Some(probe) = self.probe.take() {
                self.limit = Some(probe.stable);
                self.events.probe_retracted = true;
                if self.any_loss {
                    self.startup = false;
                    self.recovery_hold = (self.recovery_hold * 2).min(Duration::from_secs(60));
                }
            }
            self.clean_since = None;
            self.last_sample = None;
            self.awaiting_fence = true;
        }
        if let Some(limit) = self.limit {
            let next = limit.clamp(self.floor, self.ceiling);
            if next != limit {
                self.probe = None;
                self.clean_since = None;
            }
            self.limit = Some(next);
        }
        self.current()
    }

    fn record_fec_report(&mut self, payload: &[u8], last_sent: u32) -> Option<(u32, Block)> {
        let payload: &[u8; 21] = payload.try_into().ok()?;
        let word = |offset: usize| u16::from_be_bytes([payload[offset], payload[offset + 1]]);
        let frame = u32::from_be_bytes(payload[..4].try_into().unwrap());
        let (highest, next_contiguous, missing) = (word(4), word(6), word(8));
        let (data, parity, received_data, received_parity) =
            (word(10), word(12), word(14), word(16));
        let (percentage, block, blocks) = (payload[18], payload[19], payload[20]);
        let total = u32::from(data) + u32::from(parity);
        let received = u32::from(received_data) + u32::from(received_parity);
        let valid = (1..=4).contains(&blocks)
            && block < blocks
            && (1..=1023).contains(&data)
            && u32::from(parity) == (u32::from(data) * u32::from(percentage)).div_ceil(100)
            && (parity == 0 || total <= 255)
            && received_data <= data
            && received_parity <= parity
            && u32::from(missing) <= total - received
            && u32::from(highest.wrapping_add(1).wrapping_sub(next_contiguous)) <= total;
        if !valid || last_sent.wrapping_sub(frame) >= FEC_REPORT_WINDOW {
            return None;
        }
        self.reports
            .retain(|&(index, ..)| last_sent.wrapping_sub(index) < FEC_REPORT_WINDOW);
        let entry = match self.reports.iter().position(|&(index, ..)| index == frame) {
            Some(entry) => entry,
            None => {
                self.reports.push((frame, 0, blocks));
                self.reports.len() - 1
            }
        };
        let (_, seen, count) = &mut self.reports[entry];
        let bit = 1u8 << block;
        if *count != blocks || *seen & bit != 0 {
            return None;
        }
        *seen |= bit;
        Some((
            frame,
            if received < u32::from(data) {
                Block::Unrecoverable
            } else if received_data < data {
                Block::Recovered(data - received_data)
            } else {
                Block::Clean
            },
        ))
    }

    fn observe_block(&mut self, frame: u32, last_sent: u32, period: Duration, block: Block) {
        let period_ns = period.as_nanos().max(1);
        let recent = (2_000_000_000 / period_ns).clamp(1, 1024) as u32;
        let newer = |frame: u32, previous: u32| {
            let distance = frame.wrapping_sub(previous);
            distance > 0 && distance < 1 << 31
        };
        if self.awaiting_fence
            || last_sent.wrapping_sub(frame) >= recent
            || self.after_frame.is_some_and(|after| !newer(frame, after))
            || matches!(block, Block::Clean | Block::Recovered(0))
        {
            return;
        }
        self.any_loss = true;
        self.clean_since = None;
        if let Block::Recovered(lost) = block {
            self.lost_packets = self.lost_packets.saturating_add(lost.into());
        }
        self.reported_frames
            .retain(|&(seen, _)| last_sent.wrapping_sub(seen) < recent);
        let failed = matches!(block, Block::Unrecoverable);
        match self
            .reported_frames
            .iter_mut()
            .find(|(seen, _)| *seen == frame)
        {
            Some((_, seen_failed)) => {
                if failed && !*seen_failed {
                    *seen_failed = true;
                    self.failed_frames = self.failed_frames.saturating_add(1);
                }
            }
            None => {
                self.reported_frames.push((frame, failed));
                self.lost_frames = self.lost_frames.saturating_add(1);
                self.failed_frames = self.failed_frames.saturating_add(failed.into());
            }
        }
    }

    fn tick(
        &mut self,
        now: Instant,
        traffic: Traffic,
        last_sent: Option<u32>,
        period: Duration,
        encoder_kbps: u32,
        rtt: Duration,
    ) -> Option<(u64, u64)> {
        if self.ceiling == 0 {
            return None;
        }
        if self.awaiting_fence {
            self.awaiting_fence = false;
            self.after_frame = last_sent;
            self.lost_frames = 0;
            self.failed_frames = 0;
            self.lost_packets = 0;
            self.any_loss = false;
        }
        let Some((previous, before)) = self.last_sample else {
            self.last_sample = Some((now, traffic));
            return None;
        };
        let elapsed = now.saturating_duration_since(previous);
        let probe_loss = self.probe.is_some() && self.any_loss;
        if elapsed < Duration::from_millis(500) && !probe_loss {
            return None;
        }
        self.last_sample = Some((now, traffic));
        let frames = traffic.frames.saturating_sub(before.frames);
        let packets = traffic.packets.saturating_sub(before.packets);
        let loss = mem::take(&mut self.any_loss) || traffic.send_losses > before.send_losses;
        let failed_cut = self.failed_frames >= 2;
        let substantial = failed_cut
            || (self.lost_frames >= 2 && packets > 0 && self.lost_packets >= packets.div_ceil(50));
        self.lost_frames = 0;
        self.failed_frames = 0;
        self.lost_packets = 0;
        let old = self.current();
        let recent = elapsed <= Duration::from_secs(2);
        let ping = self
            .last_ping
            .is_some_and(|ping| now.saturating_duration_since(ping) < Duration::from_secs(2));
        if ping && !rtt.is_zero() {
            self.minimum_rtt = Some(self.minimum_rtt.map_or(rtt, |minimum| minimum.min(rtt)));
        }
        let queued = self
            .minimum_rtt
            .is_some_and(|minimum| rtt > minimum + (minimum / 2).max(Duration::from_millis(8)));
        if (substantial || (self.probe.is_some() && loss)) && recent && (frames > 0 || probe_loss) {
            let next = match self.probe.take() {
                Some(probe) => {
                    self.recovery_hold = (self.recovery_hold * 2).min(Duration::from_secs(60));
                    self.events.probe_rejected = true;
                    probe.stable
                }
                None => {
                    self.events.cut = true;
                    self.events.cut_by_failed_frames = failed_cut;
                    old / 2
                }
            };
            self.limit = Some(next.clamp(self.floor, self.ceiling));
            self.startup = false;
            self.after_frame = last_sent;
            self.clean_since = None;
        } else {
            let seconds = elapsed.as_secs_f64();
            let busy = recent
                && frames as f64 >= seconds / period.as_secs_f64().max(0.001) * 0.6
                && traffic.bytes.saturating_sub(before.bytes) as f64 * 8.0
                    >= f64::from(encoder_kbps) * 1000.0 * seconds * 0.6;
            if loss || !ping || !busy || rtt.is_zero() || queued {
                self.clean_since = None;
            } else if self.limit.is_some() {
                let clean =
                    *self
                        .clean_since
                        .get_or_insert(if self.startup { previous } else { now });
                if let Some(probe) = &self.probe {
                    let settle = if self.startup {
                        probe.settle.max(startup_feedback_wait(rtt))
                    } else {
                        probe.settle
                    };
                    if now.saturating_duration_since(probe.started.max(clean)) >= settle {
                        self.probe = None;
                        self.events.probe_accepted = true;
                        if old == self.ceiling {
                            self.limit = None;
                            self.startup = false;
                            self.events.ceiling_confirmed = true;
                        }
                    }
                }
                let hold = if self.startup {
                    startup_feedback_wait(rtt)
                } else {
                    self.recovery_hold
                };
                if self.probe.is_none() && now.saturating_duration_since(clean) >= hold {
                    if old < self.ceiling {
                        let step = if self.startup {
                            (old / 8).max(1)
                        } else {
                            (old / 20).max(1_000_000)
                        };
                        self.limit = Some(old.saturating_add(step).min(self.ceiling));
                        self.probe = Some(Probe {
                            stable: old,
                            started: now,
                            settle: if self.startup {
                                hold
                            } else {
                                Duration::from_secs(2)
                            },
                        });
                        self.after_frame = last_sent;
                        self.events.probe_started = true;
                    } else if self.startup {
                        self.limit = None;
                        self.startup = false;
                        self.events.ceiling_confirmed = true;
                    }
                }
            }
        }
        let next = self.current();
        (next != old).then_some((old, next))
    }
}

fn log_pacing(events: &Events, pacer: &Pacer, old_bps: u64) {
    let mbps = |bps: u64| (bps / 1000) as f64 / 1000.0;
    let summary = || {
        format!(
            "{} Mbps (wire floor {}, ceiling {})",
            mbps(pacer.current()),
            mbps(pacer.floor),
            mbps(pacer.ceiling)
        )
    };
    if events.started {
        info!("Adaptive video pacing: start rate {}", summary());
    }
    if events.cut {
        info!(
            "Adaptive video pacing: cut from {} to {}{}; encoder bitrate unchanged",
            old_bps as f64 / 1_000_000.0,
            summary(),
            if events.cut_by_failed_frames {
                " after repeated failed frames"
            } else {
                " after recovered frames missing at least 2% of packets"
            }
        );
    }
    if events.probe_rejected {
        info!(
            "Adaptive video pacing: probe rejected after reported loss, restored {}, next probe after {} s",
            summary(),
            pacer.recovery_hold.as_secs()
        );
    }
    if events.probe_retracted {
        info!(
            "Adaptive video pacing: probe withdrawn after the wire budget changed, holding {}",
            summary()
        );
    }
    if events.probe_accepted {
        info!("Adaptive video pacing: probe accepted at {}", summary());
    }
    if events.ceiling_confirmed {
        info!(
            "Adaptive video pacing: ceiling confirmed, no further limit below {} Mbps",
            mbps(pacer.ceiling)
        );
    }
    if events.probe_started {
        debug!("Adaptive video pacing: probing {}", summary());
    }
}
