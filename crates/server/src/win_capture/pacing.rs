//! The capture loop

use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use log::{debug, info, warn};
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, SetThreadExecutionState};

use super::monitor::Monitor;
use super::{Backend, Base};
use crate::settings;
use crate::value_tracker::Tracker;
use crate::video::backend::{CaptureEnd, FrameSink, Rational};
use crate::video::get_pace;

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

fn get_time(rate: Rational, frames: u64) -> Duration {
    let ns = u128::from(frames) * rate.denominator as u128 * 1_000_000_000 / rate.numerator as u128;
    Duration::from_nanos(ns as u64)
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
    /// None for no limit
    rate: Option<Rational>,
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
        let slot = group.start + get_time(rate, group.frames);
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
            let interval = get_time(rate, 1);
            let mut is_kept = false;
            if let Some(late) = at.checked_duration_since(last)
                && !interval.is_zero()
            {
                let slots = ((late + interval / 2).as_nanos() / interval.as_nanos()) as u64;
                let slot = last + get_time(rate, slots);
                let error = slot.max(at) - slot.min(at);
                self.phase_error.collect(error.as_secs_f64() * 1000.0);
                is_kept = is_smoothing
                    && error <= Duration::from_millis(2).min(interval / 4)
                    && get_time(rate, slots + 1) <= Duration::from_millis(200);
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
    let rate = get_pace(&base.config, Some(base.refresh_rate));
    if rate != get_pace(&base.config, None) {
        info!(
            "Adjusted capture rate to {}fps to better match display",
            f64::from(rate.numerator) / f64::from(rate.denominator)
        );
    }
    let mut pacer = Pacer {
        rate: Some(rate).filter(|rate| rate.numerator > 0),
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
            f64::from(rate.numerator) / f64::from(rate.denominator)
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
                    let interval = get_time(rate, 1);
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
