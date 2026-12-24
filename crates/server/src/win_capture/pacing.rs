//! The capture loop

use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use log::{debug, info, warn};
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, SetThreadExecutionState};

use super::monitor::Monitor;
use super::{Backend, Base};
use crate::settings;
use crate::value_tracker::Tracker;
use crate::video::backend::{CaptureEnd, FrameSink, Rational, StreamConfig};

/// Wakes at least this long before the time and spins through the rest
const SPIN: Duration = Duration::from_micros(300);

fn sleep_until(target: Instant) {
    let left = target.saturating_duration_since(Instant::now());
    if left > SPIN {
        std::thread::sleep(left - SPIN);
    }
    loop {
        let left = target.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        if left > Duration::from_micros(100) {
            std::thread::yield_now();
        } else {
            std::hint::spin_loop();
        }
    }
}

/// The exact rate if the client sent one
pub fn get_exact_frame_rate(config: &StreamConfig) -> Option<Rational> {
    let rate = config.framerate_x100;
    let (numerator, denominator) = match rate {
        ..=0 => return None,
        2397 | 2398 => (24000, 1001),
        _ if rate % 2997 == 0 => (rate / 2997 * 30000, 1001),
        _ => {
            let divisor = [100, 50, 25, 20, 10, 5, 4, 2, 1]
                .into_iter()
                .find(|divisor| rate % divisor == 0)
                .unwrap_or(1);
            (rate / divisor, 100 / divisor)
        }
    };
    Some(Rational {
        numerator,
        denominator,
    })
}

#[derive(Clone, Copy)]
struct Rate {
    numerator: u64,
    denominator: u64,
}

impl Rate {
    fn get_time(self, frames: u64) -> Duration {
        let ns = u128::from(frames) * u128::from(self.denominator) * 1_000_000_000
            / u128::from(self.numerator);
        Duration::from_nanos(ns as u64)
    }
}

/// None for no limit
fn get_capture_rate(base: &Base) -> Option<Rate> {
    let client = base.frame_rate;
    if let Some(exact) = base.exact_frame_rate {
        return Some(Rate {
            numerator: exact.numerator as u64,
            denominator: exact.denominator as u64,
        });
    }
    let display = base.refresh_rate;
    if client > 0 && display.numerator > 0 && display.denominator > 1 {
        let mut candidate = display;
        let rounded = (f64::from(display.numerator) / f64::from(display.denominator)).round();
        let rounded = (rounded as i32).max(1);
        if client % rounded == 0 {
            candidate.numerator *= client / rounded;
        } else if rounded % client == 0 {
            candidate.denominator *= rounded / client;
        }
        let rate = f64::from(candidate.numerator) / f64::from(candidate.denominator);
        // Can only decrease requested fps, otherwise client may start accumulating frames and suffer increased latency.
        if f64::from(client) > rate && rate / f64::from(client) > 0.99 {
            info!("Adjusted capture rate to {rate}fps to better match display");
            return Some(Rate {
                numerator: candidate.numerator as u64,
                denominator: candidate.denominator as u64,
            });
        }
    }
    (client > 0).then_some(Rate {
        numerator: client as u64,
        denominator: 1,
    })
}

/// If the display goes to sleep, the capture can only wake it up again, over and over
struct AwakeDisplay;

impl AwakeDisplay {
    fn keep() -> Self {
        unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED) };
        Self
    }
}

impl Drop for AwakeDisplay {
    fn drop(&mut self) {
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
    }
}

/// Frames are taken at the slots of a grid with the client's rate, from the time of a first one
struct Group {
    start: Instant,
    frames: u64,
}

#[derive(Default)]
struct Counts {
    woke_late: u32,
    missed: u32,
    kept_phase: u32,
    lost_phase: u32,
}

struct Pacer {
    rate: Option<Rate>,
    group: Option<Group>,
    /// The slot where the last group ended
    last_slot: Option<Instant>,
    /// Set when frames aren't paced but passed on as they come
    last_immediate: Option<Instant>,
    counts: Counts,
    logged_at: Instant,
    overshoot: Tracker,
    phase_error: Tracker,
}

impl Pacer {
    fn log_counts(&mut self, is_smoothing: bool) {
        if self.logged_at.elapsed() < Duration::from_secs(10) {
            return;
        }
        let counts = std::mem::take(&mut self.counts);
        if counts.woke_late + counts.missed + counts.kept_phase + counts.lost_phase != 0 {
            debug!(
                "WGC pacing bust mix: woke_late(a)={} snapshot_miss(b)={} phase_preserved={} phase_reanchored={} smoothing={}",
                counts.woke_late,
                counts.missed,
                counts.kept_phase,
                counts.lost_phase,
                if is_smoothing { "on" } else { "off" }
            );
        }
        self.logged_at = Instant::now();
    }

    /// Waits for the next slot, None if there is none to wait for
    fn wait_for_slot(&mut self) -> Option<Instant> {
        let (group, rate) = (self.group.as_ref()?, self.rate?);
        let slot = group.start + rate.get_time(group.frames);
        if slot <= Instant::now() {
            self.counts.woke_late += 1;
            self.end_group(slot);
            return None;
        }
        sleep_until(slot);
        self.overshoot
            .collect(slot.elapsed().as_secs_f64() * 1000.0);
        Some(slot)
    }

    fn end_group(&mut self, slot: Instant) {
        self.last_slot = Some(slot);
        self.group = None;
    }

    /// Presents land a little early or late. Starting the grid at each late one would shift its
    /// phase every time, which shows as stutter, so a frame close to the earlier grid keeps it.
    fn start_group(&mut self, at: Instant, is_smoothing: bool) {
        let Some(rate) = self.rate else {
            return;
        };
        let mut start = at;
        if let Some(last) = self.last_slot.take() {
            let interval = rate.get_time(1);
            let mut is_kept = false;
            if let Some(late) = at.checked_duration_since(last)
                && !interval.is_zero()
            {
                let slots = ((late + interval / 2).as_nanos() / interval.as_nanos()) as u64;
                let slot = last + rate.get_time(slots);
                let error = slot.max(at) - slot.min(at);
                self.phase_error.collect(error.as_secs_f64() * 1000.0);
                is_kept = is_smoothing
                    && error <= Duration::from_millis(2).min(interval / 4)
                    && rate.get_time(slots + 1) <= Duration::from_millis(200);
                if is_kept {
                    start = slot;
                }
            }
            if is_kept {
                self.counts.kept_phase += 1;
            } else {
                self.counts.lost_phase += 1;
            }
        }
        self.group = Some(Group { start, frames: 1 });
    }
}

pub fn run(
    base: &Base,
    monitor: &Monitor,
    backend: &mut dyn Backend,
    sink: &mut dyn FrameSink,
) -> Result<(), CaptureEnd> {
    let video = settings::get().video;
    let is_smoothing = video.wgc_pacing_smoothing;
    let mut pacer = Pacer {
        rate: get_capture_rate(base),
        group: None,
        last_slot: None,
        last_immediate: None,
        counts: Counts::default(),
        logged_at: Instant::now(),
        overshoot: Tracker::new("Frame capture sleep overshoot", "ms"),
        phase_error: Tracker::new("WGC pacing re-anchor phase error", "ms"),
    };
    if video.capture_immediate {
        info!(
            "Immediate capture enabled: forwarding frames as they arrive (client {:.3} fps cap)",
            pacer
                .rate
                .map_or(0.0, |rate| rate.numerator as f64 / rate.denominator as f64)
        );
    }
    let _awake = AwakeDisplay::keep();

    loop {
        if monitor.needs_reinit() {
            debug!(
                "Capture restart: source=output-monitor phase=before-snapshot monitor_id={}",
                monitor.get_id()
            );
            return Err(CaptureEnd::Reinit);
        }
        pacer.log_counts(is_smoothing);

        let mut take = || {
            let mut shot = None;
            if video.capture_immediate {
                if let Some((last, rate)) = pacer.last_immediate.zip(pacer.rate) {
                    let interval = rate.get_time(1);
                    sleep_until(last + interval - Duration::from_millis(1).min(interval / 8));
                }
            } else if let Some(slot) = pacer.wait_for_slot() {
                shot = backend.take(base, sink, Duration::ZERO)?;
                match &mut pacer.group {
                    Some(group) if shot.is_some() => group.frames += 1,
                    _ => {
                        pacer.counts.missed += 1;
                        pacer.end_group(slot);
                    }
                }
            }
            if shot.is_none() {
                shot = backend.take(base, sink, Duration::from_millis(200))?;
                match &shot {
                    Some(_) if video.capture_immediate => {
                        pacer.last_immediate = Some(Instant::now());
                    }
                    Some(shot) => {
                        let at = shot.paced_at.unwrap_or_else(|| {
                            warn!("The capture provided an image without pacing timestamp");
                            Instant::now()
                        });
                        pacer.start_group(at, is_smoothing);
                    }
                    // The D3D11 device is protected by an unfair lock that is held the entire time that
                    // IDXGIOutputDuplication::AcquireNextFrame() is running. This is normally harmless,
                    // however sometimes the encoding thread needs to interact with our ID3D11Device to
                    // create dummy images or initialize the shared state that is used to pass textures
                    // between the capture and encoding ID3D11Devices.
                    //
                    // To avoid starving the encoding thread, sleep without the lock held for a little
                    // while each time we reach our max frame timeout. This will only happen when nothing
                    // is updating the display, so no visible stutter should be introduced by the sleep.
                    None => std::thread::sleep(Duration::from_millis(10)),
                }
            }
            Ok(shot)
        };
        let shot = take();

        if monitor.needs_reinit() {
            debug!(
                "Capture restart: source=output-monitor phase=after-snapshot monitor_id={}",
                monitor.get_id()
            );
            let _ = backend.release();
            return Err(CaptureEnd::Reinit);
        }
        let shot = shot.inspect_err(|end| {
            if *end == CaptureEnd::Reinit {
                debug!("Capture restart: source=backend phase=snapshot");
            }
        })?;
        let flow = match shot {
            Some(shot) => sink.push(shot.frame),
            None => sink.report_idle(),
        };
        if flow == ControlFlow::Break(()) {
            return Ok(());
        }
        backend.release().inspect_err(|end| {
            if *end == CaptureEnd::Reinit {
                debug!("Capture restart: source=backend phase=release-snapshot");
            }
        })?;
    }
}
