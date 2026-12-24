//! Whether a game is visible on a captured display, polled for the capture's frame rate and
//! shared with RTX HDR

use std::ffi::{c_char, c_void};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use log::{debug, info, warn};
use windows::Win32::Foundation::{RECT, WAIT_TIMEOUT};
use windows::Win32::System::Threading::{
    GetCurrentThread, OpenProcess, PROCESS_SYNCHRONIZE, SetThreadPriority,
    THREAD_PRIORITY_BELOW_NORMAL, WaitForSingleObject,
};

use crate::foreground::{Detection, Foreground, Verdict, detect_fullscreen, take_snapshot};
use crate::http::RawStr;
use crate::to_str;
use crate::win::{borrow, own};

struct Cached {
    display: RECT,
    state: Foreground,
    last_confirmed: Foreground,
    sampled: Instant,
}

static CACHE: Mutex<Vec<Cached>> = Mutex::new(Vec::new());

fn lock_cache() -> MutexGuard<'static, Vec<Cached>> {
    CACHE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn is_confirmed_game(state: &Foreground) -> bool {
    state.fullscreen && !state.is_desktop_or_unknown()
}

fn publish(display: RECT, state: &Foreground, may_confirm: bool) {
    let now = Instant::now();
    let mut cache = lock_cache();
    cache.retain(|entry| now - entry.sampled <= Duration::from_secs(5));
    let index = cache
        .iter()
        .position(|entry| entry.display == display)
        .unwrap_or_else(|| {
            cache.push(Cached {
                display,
                state: Foreground::default(),
                last_confirmed: Foreground::default(),
                sampled: now,
            });
            cache.len() - 1
        });
    let entry = &mut cache[index];
    entry.state = state.clone();
    entry.sampled = now;
    if may_confirm && is_confirmed_game(state) {
        entry.last_confirmed = state.clone();
    }
}

fn is_running(pid: u32) -> bool {
    unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }
        .map(own)
        .is_ok_and(|process| unsafe { WaitForSingleObject(borrow(&process), 0) == WAIT_TIMEOUT })
}

struct Sample {
    raw: Foreground,
    detection: Detection,
    effective: Foreground,
    /// An overlay covers the last confirmed game
    holds_overlay: bool,
}

/// Looks at the display and publishes the result
fn sample_display(display: RECT, last_confirmed: &Foreground) -> Sample {
    let raw = take_snapshot(Some(&display), last_confirmed.pid, &last_confirmed.exe);
    let detection = detect_fullscreen(&raw, &display);
    let is_overlay = detection.provider == "overlay-preserved";
    let holds_overlay = is_overlay
        && raw.matching_game_fullscreen
        && last_confirmed.fullscreen
        && detection.pid != 0
        && detection.pid == last_confirmed.pid
        && is_running(detection.pid);
    let effective = if holds_overlay {
        last_confirmed.clone()
    } else if detection.verdict == Verdict::Desktop {
        let blocker = raw.blocker.as_ref();
        Foreground {
            valid_window: blocker.is_some(),
            fullscreen: false,
            matches_active_app: false,
            pid: blocker
                .map(|blocker| blocker.pid)
                .filter(|&pid| pid != 0)
                .unwrap_or(detection.pid),
            exe: blocker
                .map(|blocker| blocker.exe.clone())
                .unwrap_or_default(),
            source: "desktop-visible",
            ..raw.clone()
        }
    } else {
        raw.clone()
    };
    publish(display, &effective, !is_overlay);
    Sample {
        raw,
        detection,
        effective,
        holds_overlay,
    }
}

fn get_foreground(display: Option<RECT>) -> Foreground {
    let Some(display) = display else {
        return take_snapshot(None, 0, "");
    };
    let mut last_confirmed = Foreground::default();
    if let Some(cached) = lock_cache().iter().find(|entry| entry.display == display) {
        if cached.sampled.elapsed() <= Duration::from_millis(250) {
            return cached.state.clone();
        }
        last_confirmed = cached.last_confirmed.clone();
    }
    sample_display(display, &last_confirmed).effective
}

#[derive(Default, PartialEq)]
struct Activity {
    active: bool,
    source: &'static str,
    pid: u32,
    exe: String,
}

fn resolve_activity(sample: &Sample) -> Activity {
    let foreground = &sample.effective;
    let source = if sample.detection.verdict == Verdict::Desktop {
        "none"
    } else if !foreground.is_desktop_or_unknown()
        && foreground.matches_active_app
        && matches!(foreground.source, "process" | "process-visible")
    {
        "tracked-process"
    } else if !foreground.is_desktop_or_unknown()
        && foreground.valid_window
        && foreground.fullscreen
    {
        "fullscreen-foreground"
    } else if sample.detection.verdict == Verdict::Fullscreen {
        return Activity {
            active: true,
            source: "shell-fullscreen",
            pid: sample.detection.pid,
            exe: String::new(),
        };
    } else {
        "none"
    };
    if source == "none" {
        return Activity {
            source,
            ..Default::default()
        };
    }
    Activity {
        active: true,
        source,
        pid: foreground.pid,
        exe: foreground.exe.clone(),
    }
}

fn log_visibility(name: &str, sample: &Sample) {
    let raw = &sample.raw;
    let blocker = raw.blocker.clone().unwrap_or_default();
    debug!(
        "Game visibility: display='{name}' classification={} effective={} reason={} overlay_classification={} blocker_pid={} blocker_exe='{}' blocker_class='{}' blocker_title='{}' blocker_opaque={} blocker_framed={} blocker_passive_overlay={} blocker_desktop_ui={} blocker_coverage={}% definite_desktop_blocker={} blocker_rect=[{},{},{},{}] matching_game_window_seen={} matching_game_fullscreen={}",
        raw.source,
        if sample.holds_overlay {
            "game-overlay"
        } else {
            sample.effective.source
        },
        blocker.reason,
        blocker.classification,
        blocker.pid,
        blocker.exe,
        blocker.class,
        blocker.title,
        blocker.opaque,
        blocker.framed,
        blocker.passive_overlay,
        blocker.desktop_ui,
        blocker.coverage,
        raw.definite_desktop_blocker.is_some(),
        blocker.rect.left,
        blocker.rect.top,
        blocker.rect.right,
        blocker.rect.bottom,
        raw.matching_window_seen,
        raw.matching_game_fullscreen
    );
}

type ApplyRate = unsafe extern "C" fn(context: *mut c_void, fps: u32) -> bool;

struct Admission {
    context: *mut c_void,
    apply: ApplyRate,
}

// SAFETY: the C++ side keeps the context usable from any thread until the monitor is stopped
unsafe impl Send for Admission {}

impl Admission {
    fn apply(&self, fps: u32) -> bool {
        unsafe { (self.apply)(self.context, fps) }
    }
}

fn run(
    stop: &mpsc::Receiver<()>,
    name: &str,
    display: RECT,
    desktop_fps: u32,
    game_fps: u32,
    admission: &Admission,
) {
    // Long enough to outlast an alt-tab round trip
    const DEMOTION_DELAY: Duration = Duration::from_millis(1500);
    // Once the state has flipped this often inside the window, every further change has to
    // prove itself first
    const FLAP_WINDOW: Duration = Duration::from_secs(30);
    const FLAP_THRESHOLD: u32 = 3;

    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    let mut last_confirmed = Foreground::default();
    let mut last_detection = None;
    let mut last_visibility = None;
    let mut last_activity = Activity {
        source: "none",
        ..Default::default()
    };
    let mut unknown_since = None;
    let mut applied = false;
    let mut candidate = (false, Instant::now());
    let mut retry_after = Instant::now();
    let mut flap_window_start = Instant::now();
    let mut flaps = 0;

    loop {
        let now = Instant::now();
        let sample = sample_display(display, &last_confirmed);
        let detection = sample.detection;
        if last_detection != Some(detection) {
            debug!(
                "Fullscreen detector: display='{name}' verdict={} provider={} pid={}",
                detection.verdict.get_name(),
                detection.provider,
                detection.pid
            );
            last_detection = Some(detection);
        }
        let blocker = sample.raw.blocker.as_ref();
        let visibility = Some((
            sample.raw.source,
            blocker.map(|blocker| {
                (
                    blocker.reason,
                    blocker.pid,
                    blocker.exe.clone(),
                    blocker.classification,
                    blocker.coverage,
                )
            }),
            sample.raw.definite_desktop_blocker.is_some(),
            sample.holds_overlay,
        ));
        if visibility != last_visibility {
            if blocker.is_some() || sample.raw.is_desktop_or_unknown() {
                log_visibility(name, &sample);
            }
            last_visibility = visibility;
        }
        let foreground = &sample.effective;
        let activity = resolve_activity(&sample);
        if activity != last_activity {
            debug!(
                "Game activity: display='{name}' active={} source={} detector={} visibility={} ignored_passive_windows={} pid={} exe='{}'",
                u8::from(activity.active),
                activity.source,
                detection.provider,
                foreground.source,
                foreground.ignored_passive_windows,
                activity.pid,
                activity.exe
            );
        }
        if activity.active
            && detection.provider != "overlay-preserved"
            && is_confirmed_game(foreground)
        {
            last_confirmed = foreground.clone();
        }

        // Briefly bridge indeterminate samples, but don't let them latch the game rate forever
        // after confirmed identity disappears
        let is_ambiguous = if detection.verdict == Verdict::Unknown {
            now - *unknown_since.get_or_insert(now) < Duration::from_secs(5)
        } else {
            unknown_since = None;
            false
        };
        if !is_ambiguous && activity.active != candidate.0 {
            candidate = (activity.active, now);
        }

        if now - flap_window_start > FLAP_WINDOW {
            flap_window_start = now;
            flaps = 0;
        }
        let mut delay = if candidate.0 {
            Duration::from_millis(300)
        } else {
            DEMOTION_DELAY
        };
        if flaps >= FLAP_THRESHOLD {
            delay += Duration::from_secs(4);
        }
        if candidate.0 != applied && now - candidate.1 >= delay && now >= retry_after {
            let fps = if candidate.0 { game_fps } else { desktop_fps };
            if admission.apply(fps) {
                applied = candidate.0;
                flaps += 1;
                info!(
                    "WGC activity admission: display='{name}' source={} detector={} visibility={} rate={fps}/1",
                    activity.source, detection.provider, foreground.source
                );
            } else {
                retry_after = now + Duration::from_secs(2);
                warn!("WGC activity admission: failed to apply {fps}/1");
            }
        }
        last_activity = activity;

        if stop.recv_timeout(Duration::from_millis(100)) != Err(RecvTimeoutError::Timeout) {
            return;
        }
    }
}

struct Monitor {
    stop: Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Calls apply from its own thread, until stopped, when the display starts or stops showing a game
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_activity_start(
    display_name: *const c_char,
    display: *const RECT,
    desktop_fps: u32,
    game_fps: u32,
    context: *mut c_void,
    apply: ApplyRate,
) -> *mut c_void {
    let name = to_str(display_name).into_owned();
    let display = unsafe { *display };
    let admission = Admission { context, apply };
    let (stop, stopped) = mpsc::channel();
    let worker = thread::spawn(move || {
        run(&stopped, &name, display, desktop_fps, game_fps, &admission);
    });
    Box::into_raw(Box::new(Monitor {
        stop,
        worker: Some(worker),
    }))
    .cast()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_activity_stop(monitor: *mut c_void) {
    drop(unsafe { Box::from_raw(monitor.cast::<Monitor>()) });
}

#[repr(C)]
pub struct RawForeground {
    has_active_app: bool,
    matches_active_app: bool,
    fullscreen_on_capture_display: bool,
    foreground_exe: RawStr,
    active_app_exe: RawStr,
    active_app_name: RawStr,
    source: RawStr,
}

/// The foreground app, matched to the running one. The display is null when it isn't known.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_activity_get_foreground(
    display: *const RECT,
    context: *mut c_void,
    write: unsafe extern "C" fn(context: *mut c_void, foreground: *const RawForeground),
) {
    let state = get_foreground(unsafe { display.as_ref() }.copied());
    let raw = RawForeground {
        has_active_app: state.has_active_app,
        matches_active_app: state.matches_active_app,
        fullscreen_on_capture_display: state.fullscreen,
        foreground_exe: state.exe.as_str().into(),
        active_app_exe: state.app_exe.as_str().into(),
        active_app_name: state.app_name.as_str().into(),
        source: state.source.into(),
    };
    unsafe { write(context, &raw) };
}
