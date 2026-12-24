//! NVIDIA's RTX HDR: the settings for the app on the captured display, and the conversion

mod ffi;
mod profile;
mod truehdr;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use log::{debug, warn};
use parking_lot::Mutex;
use windows::Win32::Foundation::RECT;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};

use crate::activity;
use crate::settings;
use profile::Profiles;
pub use truehdr::{Error, TrueHdr};

/// Where the dials come from
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    None,
    Application,
    Global,
    Config,
}

impl Source {
    pub fn get_name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Application => "profile",
            Self::Global => "global",
            Self::Config => "config",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Values {
    pub is_enabled: bool,
    /// 0 to 200, like the saturation
    pub contrast: i32,
    pub saturation: i32,
    /// 10 to 100
    pub middle_gray: i32,
    /// Where SDR white is in images that aren't converted
    pub sdr_white_nits: f32,
    /// 400 to 2000 nits
    pub peak_brightness: i32,
    pub source: Source,
}

impl Default for Values {
    fn default() -> Self {
        Self {
            is_enabled: false,
            contrast: 100,
            saturation: 100,
            middle_gray: 50,
            sdr_white_nits: 100.0,
            peak_brightness: 1000,
            source: Source::None,
        }
    }
}

/// `profiles` is None unless the running app is on the display
fn resolve_values(profiles: Option<&Profiles>) -> Values {
    if !settings::is_override_enabled("rtx_hdr") {
        return Values::default();
    }
    let config = settings::get().video.rtx_hdr;
    if !config.enabled {
        return Values {
            source: profiles.map_or(Source::None, |_| Source::Config),
            ..Values::default()
        };
    }
    let sdr_white_nits = 100.0 + config.sdr_brightness.clamp(0, 100) as f32;
    let Some(profiles) = profiles else {
        return Values {
            sdr_white_nits,
            peak_brightness: config.peak_brightness,
            source: Source::Config,
            ..Values::default()
        };
    };
    let Profiles {
        application,
        global,
    } = profiles;

    let mut has_override = false;
    let mut pick = |key, configured, application: Option<i32>, global| {
        if settings::has_override(key) {
            has_override = true;
            return configured;
        }
        application.or(global).unwrap_or(configured)
    };
    Values {
        is_enabled: true,
        contrast: pick(
            "rtx_hdr_contrast",
            (config.contrast + 100).clamp(0, 200),
            application.contrast,
            global.contrast,
        ),
        saturation: pick(
            "rtx_hdr_saturation",
            (config.saturation + 100).clamp(0, 200),
            application.saturation,
            global.saturation,
        ),
        middle_gray: pick(
            "rtx_hdr_middle_gray",
            config.middle_gray,
            application.middle_gray,
            global.middle_gray,
        ),
        peak_brightness: pick(
            "rtx_hdr_peak_brightness",
            config.peak_brightness,
            application.peak_brightness,
            global.peak_brightness,
        ),
        sdr_white_nits,
        source: if has_override {
            Source::Config
        } else if application.is_any_set() {
            Source::Application
        } else if global.is_any_set() {
            Source::Global
        } else {
            Source::Config
        },
    }
}

/// How often the peak changed in the high half, the peak in the low one
static LIVE_PEAK: AtomicU64 = AtomicU64::new(0);

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LivePeak {
    /// 0 until the settings were first resolved for an image
    pub generation: u32,
    pub nits: i32,
}

/// The peak brightness the images are converted with, for the metadata sent to clients
pub fn get_live_peak() -> LivePeak {
    let state = LIVE_PEAK.load(Ordering::Acquire);
    LivePeak {
        generation: (state >> 32) as u32,
        nits: state as u32 as i32,
    }
}

const LOOKUP_INTERVAL: Duration = Duration::from_secs(5);

/// The app on the display. Its settings are looked up again when any of it changes.
#[derive(Clone, PartialEq)]
struct App {
    running_exe: String,
    running_name: String,
    visible_exe: String,
    source: &'static str,
}

struct State {
    display: RECT,
    /// Whether the display was looked at yet
    is_sampled: bool,
    source: &'static str,
    is_app_visible: bool,
    app: Option<App>,
    /// Of `app`, the last the driver could tell
    profiles: Option<Profiles>,
    is_looking_up: bool,
    next_lookup: Instant,
    lookup_interval: Duration,
}

fn look_up_profiles(state: &Mutex<State>, app: &App) {
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    let executable = if app.running_exe.is_empty() {
        &app.visible_exe
    } else {
        &app.running_exe
    };
    let start = Instant::now();
    let profiles = profile::look_up(executable);
    let elapsed = start.elapsed();

    let mut state = state.lock();
    state.is_looking_up = false;
    if state.app.as_ref() != Some(app) {
        return;
    }
    let is_slow = elapsed > Duration::from_millis(100);
    if is_slow {
        warn!(
            "RTX HDR: NVIDIA profile lookup for '{executable}' took {} ms",
            elapsed.as_millis()
        );
    }
    state.lookup_interval = match state.lookup_interval {
        _ if !is_slow && profiles.is_some() => LOOKUP_INTERVAL,
        interval if interval < Duration::from_secs(15) => Duration::from_secs(15),
        _ => Duration::from_secs(30),
    };
    state.next_lookup = Instant::now() + state.lookup_interval;
    if profiles.is_some() {
        state.profiles = profiles;
    }
}

fn sample_display(shared: &Arc<Mutex<State>>) {
    let display = shared.lock().display;
    let foreground = activity::get_foreground(Some(display));
    let now = Instant::now();

    let mut state = shared.lock();
    if foreground.source != state.source || foreground.matches_active_app != state.is_app_visible {
        debug!(
            "RTX HDR: foreground '{}' matches={} fg_exe='{}' active='{}' active_exe='{}' fullscreen={}",
            foreground.source,
            u8::from(foreground.matches_active_app),
            foreground.exe,
            foreground.app_name,
            foreground.app_exe,
            u8::from(foreground.fullscreen)
        );
    }
    state.is_sampled = true;
    state.source = foreground.source;
    state.is_app_visible = foreground.matches_active_app;
    if !foreground.has_active_app || !foreground.matches_active_app {
        state.next_lookup = now;
        if !foreground.has_active_app {
            state.app = None;
            state.profiles = None;
        }
        return;
    }

    let app = App {
        running_exe: foreground.app_exe,
        running_name: foreground.app_name,
        visible_exe: foreground.exe,
        source: foreground.source,
    };
    if state.app.as_ref() != Some(&app) {
        state.profiles = None;
        state.lookup_interval = LOOKUP_INTERVAL;
        state.next_lookup = now;
    }
    if now >= state.next_lookup && !state.is_looking_up {
        state.is_looking_up = true;
        let shared = shared.clone();
        let app = app.clone();
        thread::spawn(move || look_up_profiles(&shared, &app));
    }
    state.app = Some(app);
}

fn watch_display(state: &Arc<Mutex<State>>, stop: &Receiver<()>) {
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    loop {
        sample_display(state);
        if stop.recv_timeout(Duration::from_millis(100)) != Err(RecvTimeoutError::Timeout) {
            return;
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FrameState {
    pub values: Values,
    /// What is on the display, empty until that's known
    pub foreground: &'static str,
    pub is_app_visible: bool,
}

/// Finds the settings for the images of a display. The app on it and its NVIDIA profile are
/// watched on threads of their own, as the driver can be slow.
pub struct Runtime {
    state: Arc<Mutex<State>>,
    /// Stops the watching when dropped, once it has started
    stop: Option<Sender<()>>,
}

impl Runtime {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                display: RECT::default(),
                is_sampled: false,
                source: "",
                is_app_visible: false,
                app: None,
                profiles: None,
                is_looking_up: false,
                next_lookup: Instant::now(),
                lookup_interval: LOOKUP_INTERVAL,
            })),
            stop: None,
        }
    }

    /// Called for each image that may be converted, with the display's place on the desktop
    pub fn update(&mut self, display: RECT) -> FrameState {
        let mut state = self.state.lock();
        state.display = display;
        let values = if state.is_sampled {
            let profiles = (state.is_app_visible && state.app.is_some())
                .then(|| state.profiles.unwrap_or_default());
            resolve_values(profiles.as_ref())
        } else {
            Values::default()
        };
        let frame = FrameState {
            values,
            foreground: state.source,
            is_app_visible: state.is_app_visible,
        };
        drop(state);

        let nits = values.peak_brightness.clamp(400, 2000) as u64;
        let _ = LIVE_PEAK.try_update(Ordering::AcqRel, Ordering::Acquire, |live| {
            let generation = (live >> 32) as u32;
            (live as u32 as u64 != nits).then(|| u64::from(generation.wrapping_add(1)) << 32 | nits)
        });

        if self.stop.is_none() {
            let (stop, stopped) = mpsc::channel();
            let state = self.state.clone();
            thread::spawn(move || watch_display(&state, &stopped));
            self.stop = Some(stop);
        }
        frame
    }
}
