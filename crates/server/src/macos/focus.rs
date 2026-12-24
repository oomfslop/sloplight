//! Brings the windows of a launched app to the front as they appear

use std::fs;
use std::path::PathBuf;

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

/// None if the settings don't want it
pub fn start(_provider: &str, _id: &str, dirs: &[&str]) -> Option<Focus> {
    let dirs: Vec<PathBuf> = dirs
        .iter()
        .filter(|dir| !dir.is_empty())
        .map(|dir| fs::canonicalize(dir).unwrap_or_else(|_| dir.into()))
        .collect();
    let budget = Budget::from_settings().filter(|_| !dirs.is_empty())?;
    Some(Focus::start(budget, move |budget, is_stopped| {
        autoreleasepool(|_| focus_app(&dirs, budget, is_stopped));
    }))
}
