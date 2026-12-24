//! What to convert with NVIDIA's RTX HDR and how

use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use super::truehdr::Tuning;
use crate::{display_power, process, settings, spawn};

#[derive(Clone, Copy, PartialEq)]
pub struct Settings {
    /// 0 before the first config
    pub generation: u32,
    pub is_enabled: bool,
    pub sdr_white_nits: f32,
    pub tuning: Tuning,
}

/// From configs that were applied completely
static CURRENT: Mutex<Settings> = Mutex::new(Settings {
    generation: 0,
    is_enabled: false,
    sdr_white_nits: 100.0,
    tuning: Tuning::DEFAULT,
});

pub fn get_settings() -> Settings {
    *CURRENT.lock()
}

/// Has to be called after a config was applied
#[unsafe(no_mangle)]
extern "C" fn rust_linux_rtx_hdr_update_settings() {
    let config = settings::get().video.rtx_hdr;
    let mut current = CURRENT.lock();
    let next = Settings {
        generation: current.generation,
        is_enabled: config.enabled && settings::is_override_enabled("rtx_hdr"),
        sdr_white_nits: 100.0 + config.sdr_brightness.clamp(0, 100) as f32,
        tuning: Tuning {
            contrast: (config.contrast + 100).clamp(0, 200) as u32,
            saturation: (config.saturation + 100).clamp(0, 200) as u32,
            middle_gray: config.middle_gray.clamp(10, 100) as u32,
            peak: config.peak_brightness.clamp(400, 2000) as u32,
        },
    };
    if current.generation == 0 || *current != next {
        *current = Settings {
            generation: current.generation.wrapping_add(1),
            ..next
        };
    }
}

struct Observation {
    app_id: i32,
    is_focused: bool,
    at: Instant,
}

/// Watches whether the running app has the focus
pub struct Foreground {
    observation: Arc<Mutex<Option<Observation>>>,
    /// Ends the watching when dropped
    _stop: Sender<()>,
}

impl Foreground {
    pub fn new() -> Self {
        let (stop, stopped) = mpsc::channel();
        let observation = Arc::new(Mutex::new(None));
        let shared = observation.clone();
        thread::spawn(move || {
            loop {
                observe(&shared);
                let result = stopped.recv_timeout(Duration::from_millis(500));
                if result != Err(RecvTimeoutError::Timeout) {
                    return;
                }
            }
        });
        Self {
            observation,
            _stop: stop,
        }
    }

    pub fn is_running_app(&self) -> bool {
        (self.observation.lock().as_ref()).is_some_and(|observation| {
            observation.is_focused
                && observation.app_id == process::get_app_id()
                && observation.at.elapsed() < Duration::from_secs(2)
        })
    }
}

fn observe(observation: &Mutex<Option<Observation>>) {
    let app_id = process::get_app_id();
    let Some((steam_id, lutris_id, command)) = process::get_focus_identity() else {
        // The app is busy at times, which doesn't mean that it lost the focus
        observation
            .lock()
            .take_if(|observation| app_id <= 0 || observation.app_id != app_id);
        return;
    };
    let (provider, identity) = if !steam_id.is_empty() {
        ("steam", steam_id)
    } else if !lutris_id.is_empty() {
        ("lutris", lutris_id)
    } else {
        let executable = spawn::split_unix(&command).and_then(|parts| parts.into_iter().next());
        ("executable", executable.unwrap_or_default())
    };
    let is_focused = app_id > 0 && !identity.is_empty() && is_focused(provider, &identity);
    *observation.lock() = Some(Observation {
        app_id,
        // It can have been replaced meanwhile
        is_focused: is_focused && process::get_app_id() == app_id,
        at: Instant::now(),
    });
}

fn is_focused(provider: &str, identity: &str) -> bool {
    let is_brokered = display_power::is_machine_host();
    let command = if is_brokered {
        [
            "/usr/libexec/vibeshine/vibeshine-session-exec",
            "rtx-hdr-foreground",
        ]
    } else {
        ["/usr/libexec/vibeshine/vibeshine-app-focus", "--foreground"]
    };
    let [program, action] = command;
    let Ok(child) = display_power::spawn(&[program, action, provider, identity], true) else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_millis(1500);
    let reply = display_power::communicate(child, deadline, is_brokered);
    reply.success && reply.stdout == "1\n"
}
