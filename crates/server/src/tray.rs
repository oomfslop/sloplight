//! The tray icon and the notifications of streams and pairing

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

use std::ffi::{CString, c_char, c_int};
use std::sync::mpsc::Sender;
#[cfg(any(windows, target_os = "linux"))]
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::thread::{self, JoinHandle, ThreadId};
#[cfg(any(windows, target_os = "linux"))]
use std::time::{Duration, Instant};

use log::info;

use crate::{network, to_str};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Platform {
    open_url: unsafe extern "C" fn(url: *const c_char),
    restart: extern "C" fn(),
    exit: extern "C" fn(code: c_int),
}

#[derive(Clone, Copy, PartialEq)]
#[cfg_attr(target_os = "macos", allow(dead_code))]
enum Icon {
    Idle,
    Locked,
    Playing,
    Pausing,
}

#[derive(Clone)]
#[cfg_attr(target_os = "macos", allow(dead_code))]
struct Toast {
    title: &'static str,
    text: String,
    icon: Icon,
    /// The web UI page a click opens
    page: Option<&'static str>,
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
struct Update {
    icon: Icon,
    tooltip: String,
    toast: Toast,
}

struct Worker {
    thread: JoinHandle<()>,
    id: ThreadId,
}

static PLATFORM: OnceLock<Platform> = OnceLock::new();
/// Dropping it stops the worker
static UPDATES: Mutex<Option<Sender<Update>>> = Mutex::new(None);
static WORKER: Mutex<Option<Worker>> = Mutex::new(None);

const NAME: &str = "Vibeshine";

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn open_page(page: &str) {
    let url = CString::new(network::get_web_ui_url(page)).unwrap_or_default();
    if let Some(platform) = PLATFORM.get() {
        unsafe { (platform.open_url)(url.as_ptr()) };
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn open_ui() {
    info!("Opening UI from system tray");
    open_page("");
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn restart() {
    info!("Restarting from system tray");
    if let Some(platform) = PLATFORM.get() {
        (platform.restart)();
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn quit() {
    info!("Quitting from system tray");
    // The service respawns us unless the status tells it to terminate too
    #[cfg(windows)]
    let code = if std::env::var_os("SUNSHINE_LAUNCHED_BY_SERVICE").is_some() {
        ::windows::Win32::Foundation::ERROR_SHUTDOWN_IN_PROGRESS.0 as c_int
    } else {
        0
    };
    #[cfg(not(windows))]
    let code = 0;
    if let Some(platform) = PLATFORM.get() {
        (platform.exit)(code);
    }
}

/// Drops the updates that come before the tray exists; true once it has to stop
#[cfg(any(windows, target_os = "linux"))]
fn wait_for_stop(updates: &Receiver<Update>, delay: Duration) -> bool {
    let deadline = Instant::now() + delay;
    loop {
        match updates.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => return false,
            Err(RecvTimeoutError::Disconnected) => return true,
        }
    }
}

fn show(update: Update) {
    let updates = UPDATES.lock().unwrap_or_else(PoisonError::into_inner);
    if updates
        .as_ref()
        .is_some_and(|updates| updates.send(update).is_ok())
    {
        #[cfg(windows)]
        windows::wake();
    }
}

fn show_playing(app: &str) {
    let text = format!("Streaming started for {app}");
    show(Update {
        icon: Icon::Playing,
        tooltip: text.clone(),
        toast: Toast {
            title: "Stream Started",
            text,
            icon: Icon::Playing,
            page: None,
        },
    });
}

fn show_pausing(app: &str) {
    let text = format!("Streaming paused for {app}");
    show(Update {
        icon: Icon::Pausing,
        tooltip: text.clone(),
        toast: Toast {
            title: "Stream Paused",
            text,
            icon: Icon::Pausing,
            page: None,
        },
    });
}

pub fn show_stopped(app: &str) {
    show(Update {
        icon: Icon::Idle,
        tooltip: NAME.into(),
        toast: Toast {
            title: "Application Stopped",
            text: format!("Application {app} successfully stopped"),
            icon: Icon::Idle,
            page: None,
        },
    });
}

pub fn show_pin_request() {
    show(Update {
        icon: Icon::Idle,
        tooltip: NAME.into(),
        toast: Toast {
            title: "Incoming Pairing Request",
            text: "Click here to complete the pairing process".into(),
            icon: Icon::Locked,
            page: Some("/pair"),
        },
    });
}

/// icons: the folder of the icons on Windows, the prefix of their theme names on Linux
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_tray_start(platform: *const Platform, icons: *const c_char) {
    let _ = PLATFORM.set(unsafe { *platform });
    #[cfg(target_os = "macos")]
    {
        let _ = to_str(icons);
        info!("system_tray() is not yet implemented for this platform.");
    }
    #[cfg(any(windows, target_os = "linux"))]
    {
        let mut worker = WORKER.lock().unwrap_or_else(PoisonError::into_inner);
        if worker.is_some() {
            return;
        }
        let icons = to_str(icons).into_owned();
        let (sender, updates) = mpsc::channel();
        *UPDATES.lock().unwrap_or_else(PoisonError::into_inner) = Some(sender);
        #[cfg(windows)]
        let run = move || windows::run(&icons, &updates);
        #[cfg(target_os = "linux")]
        let run = move || linux::run(&icons, &updates);
        let thread = thread::spawn(run);
        let id = thread.thread().id();
        *worker = Some(Worker { thread, id });
    }
}

/// Waits for the tray to be gone, unless it's the tray that stops it
#[unsafe(no_mangle)]
extern "C" fn rust_tray_stop() {
    UPDATES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    #[cfg(windows)]
    windows::wake();
    let mut worker = WORKER.lock().unwrap_or_else(PoisonError::into_inner);
    if worker
        .as_ref()
        .is_some_and(|worker| worker.id != thread::current().id())
    {
        let _ = worker.take().unwrap().thread.join();
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_tray_show_playing(app: *const c_char) {
    show_playing(&to_str(app));
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_tray_show_pausing(app: *const c_char) {
    show_pausing(&to_str(app));
}

#[unsafe(no_mangle)]
extern "C" fn rust_tray_show_vigem_missing() {
    show(Update {
        icon: Icon::Idle,
        tooltip: NAME.into(),
        toast: Toast {
            title: "Gamepad Input Unavailable",
            text: "ViGEm is not installed. Click for setup info".into(),
            icon: Icon::Idle,
            page: Some("/"),
        },
    });
}
