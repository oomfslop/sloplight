//! Brings the windows of a launched app to the front as they appear

use std::collections::HashMap;
use std::ffi::{OsStr, c_int};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{fs, ptr, slice};

use objc2::rc::autoreleasepool;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSApplicationActivationOptions, NSWorkspace};
use objc2_core_foundation::{CFDictionary, CGRect};
use objc2_core_graphics::{
    CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGNullWindowID, kCGWindowBounds, kCGWindowLayer, kCGWindowNumber, kCGWindowOwnerPID,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};

use crate::http::RawStr;

/// Discovery and focus have separate bounds. Wait for eligible windows for at most
/// max(180s, timeout); a newly observed one arms the configured focus window without
/// moving that hard cap or replenishing confirmations.
/// Adapted from Jonathan Malmaud's Vibepollo PR573 (026775b930ce).
struct Budget {
    attempts: c_int,
    timeout: Duration,
    exit_on_first: bool,
    hard_deadline: Instant,
    /// A window number, or None for the app itself, of a process
    seen: HashMap<(i32, Option<u32>), Instant>,
    successes: c_int,
}

impl Budget {
    // Continue cheap discovery after a focus window expires: a replacement game
    // window may still appear. No stale window may be activated during that wait.
    fn is_active(&self) -> bool {
        self.successes < self.attempts && Instant::now() < self.hard_deadline
    }

    /// Whether the window may still be focused
    fn observe(&mut self, window: (i32, Option<u32>)) -> bool {
        if !self.is_active() {
            return false;
        }
        let now = Instant::now();
        let deadline = (now + self.timeout).min(self.hard_deadline);
        now < *self.seen.entry(window).or_insert(deadline)
    }
}

/// The normal windows' processes and numbers, None if the system doesn't tell them.
/// Reads window IDs/PIDs and geometry only; no window titles, images, Accessibility APIs,
/// or permission requests are used.
fn list_windows() -> Option<Vec<(i32, u32)>> {
    let list = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionAll | CGWindowListOption::ExcludeDesktopElements,
        kCGNullWindowID,
    )?;
    let list = unsafe { &*(&raw const *list).cast::<NSArray<NSDictionary<NSString, AnyObject>>>() };
    let windows = list.iter().filter_map(|window| {
        let get_number = |key: &NSString| window.objectForKey(key)?.downcast::<NSNumber>().ok();
        let (pid, number, layer, bounds) = unsafe {
            (
                get_number(kCGWindowOwnerPID.as_ref())?.as_i32(),
                get_number(kCGWindowNumber.as_ref())?.as_u32(),
                get_number(kCGWindowLayer.as_ref()).map_or(0, |layer| layer.as_i32()),
                window
                    .objectForKey(kCGWindowBounds.as_ref())?
                    .downcast::<NSDictionary>()
                    .ok()?,
            )
        };
        let mut rect = CGRect::ZERO;
        let is_valid = unsafe {
            CGRectMakeWithDictionaryRepresentation(
                Some(&*(&raw const *bounds).cast::<CFDictionary>()),
                &mut rect,
            )
        };
        (layer == 0 && is_valid && rect.size.width > 0.0 && rect.size.height > 0.0)
            .then_some((pid, number))
    });
    Some(windows.collect())
}

fn focus_app(dirs: &[PathBuf], budget: &mut Budget, is_stopped: impl Fn() -> bool) {
    let windows = list_windows();
    for app in NSWorkspace::sharedWorkspace().runningApplications() {
        let Some(path) = app.executableURL().and_then(|url| url.to_file_path()) else {
            continue;
        };
        let path = fs::canonicalize(&path).unwrap_or(path);
        if !dirs.iter().any(|dir| path.starts_with(dir)) {
            continue;
        }
        let pid = app.processIdentifier();
        let can_focus = match &windows {
            Some(windows) => {
                let mut can_focus = false;
                for (_, number) in windows.iter().filter(|(owner, _)| *owner == pid) {
                    can_focus |= budget.observe((pid, Some(*number)));
                }
                can_focus
            }
            // Preserve AppKit-only activation if metadata enumeration
            // fails; do not introduce an Accessibility permission flow.
            None => budget.observe((pid, None)),
        };
        #[allow(deprecated)]
        let options = NSApplicationActivationOptions::ActivateIgnoringOtherApps;
        if can_focus && !is_stopped() && app.activateWithOptions(options) && app.isActive() {
            budget.successes += if budget.exit_on_first {
                budget.attempts
            } else {
                1
            };
            return;
        }
    }
}

fn run(dirs: &[PathBuf], mut budget: Budget, stopped: &Receiver<()>) {
    let is_stopped = || !matches!(stopped.try_recv(), Err(TryRecvError::Empty));
    while !is_stopped() && budget.is_active() {
        autoreleasepool(|_| focus_app(dirs, &mut budget, is_stopped));
        let _ = stopped.recv_timeout(Duration::from_secs(1));
    }
}

pub struct Focus {
    stop: Option<Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for Focus {
    fn drop(&mut self) {
        self.stop = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_focus_start(
    dirs: *const RawStr,
    count: usize,
    attempts: c_int,
    timeout_secs: c_int,
    exit_on_first: bool,
) -> *mut Focus {
    if attempts <= 0 || timeout_secs <= 0 || count == 0 {
        return ptr::null_mut();
    }
    let dirs: Vec<PathBuf> = unsafe { slice::from_raw_parts(dirs, count) }
        .iter()
        .map(|dir| PathBuf::from(OsStr::from_bytes(unsafe { dir.as_bytes() })))
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| fs::canonicalize(&dir).unwrap_or(dir))
        .collect();
    let timeout = Duration::from_secs(timeout_secs as u64);
    let budget = Budget {
        attempts,
        timeout,
        exit_on_first,
        hard_deadline: Instant::now() + timeout.max(Duration::from_secs(180)),
        seen: HashMap::new(),
        successes: 0,
    };
    let (stop, stopped) = mpsc::channel();
    Box::into_raw(Box::new(Focus {
        stop: Some(stop),
        worker: Some(thread::spawn(move || run(&dirs, budget, &stopped))),
    }))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_focus_stop(focus: *mut Focus) {
    drop(unsafe { Box::from_raw(focus) });
}
