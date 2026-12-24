//! Brings the windows of a launched app to the front as they appear

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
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

use crate::focus::{Budget, Focus};
use crate::http::RawStr;

/// A window number, or None for the app itself, of a process
type Window = (i32, Option<u32>);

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

fn focus_app(dirs: &[PathBuf], budget: &mut Budget<Window>, is_stopped: &dyn Fn() -> bool) {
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
        let windows: Vec<Window> = match &windows {
            Some(windows) => windows
                .iter()
                .filter(|(owner, _)| *owner == pid)
                .map(|(_, number)| (pid, Some(*number)))
                .collect(),
            // Preserve AppKit-only activation if metadata enumeration
            // fails; do not introduce an Accessibility permission flow.
            None => vec![(pid, None)],
        };
        for window in &windows {
            budget.observe(*window);
        }
        let can_focus = windows.iter().any(|window| budget.can_focus(window));
        #[allow(deprecated)]
        let options = NSApplicationActivationOptions::ActivateIgnoringOtherApps;
        if can_focus && !is_stopped() && app.activateWithOptions(options) && app.isActive() {
            budget.confirm();
            return;
        }
    }
}

/// Null if the settings don't want it
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_focus_start(dirs: *const RawStr, count: usize) -> *mut Focus {
    let dirs: Vec<PathBuf> = unsafe { slice::from_raw_parts(dirs, count) }
        .iter()
        .map(|dir| PathBuf::from(OsStr::from_bytes(unsafe { dir.as_bytes() })))
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| fs::canonicalize(&dir).unwrap_or(dir))
        .collect();
    let Some(budget) = Budget::from_settings().filter(|_| !dirs.is_empty()) else {
        return ptr::null_mut();
    };
    let focus = Focus::start(budget, move |budget, is_stopped| {
        autoreleasepool(|_| focus_app(&dirs, budget, is_stopped));
    });
    Box::into_raw(Box::new(focus))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_focus_stop(focus: *mut Focus) {
    drop(unsafe { Box::from_raw(focus) });
}
