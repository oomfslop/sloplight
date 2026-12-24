use std::cmp::Reverse;
use std::ffi::c_void;
use std::thread::sleep;
use std::time::Duration;

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use crate::WriteBytes;
use crate::http::RawStr;
use crate::lossless::{
    enum_windows, get_process_ids, get_short_image_path, is_candidate_window, is_eligible_window,
    sample_usage, try_focus,
};

/// The visible top-level windows of the processes under the directory, the largest process first
pub fn find_game_windows(directory: &str) -> Vec<HWND> {
    let normalize = |path: &str| path.replace('/', "\\").to_lowercase();
    let mut directory = normalize(directory);
    directory.truncate(directory.trim_end_matches('\\').len());
    let is_drive_root = directory.len() == 2 && directory.ends_with(':');
    if directory.is_empty() || is_drive_root {
        return Vec::new();
    }
    directory.push('\\');
    let mut processes: Vec<(u32, Vec<HWND>)> = Vec::new();
    for pid in get_process_ids() {
        if pid != 0
            && get_short_image_path(pid)
                .is_some_and(|path| normalize(&path).starts_with(&directory))
        {
            processes.push((pid, Vec::new()));
        }
    }
    enum_windows(|window| {
        for (pid, windows) in &mut processes {
            if is_candidate_window(window, *pid) {
                windows.push(window);
            }
        }
        true
    });
    processes.retain(|(_, windows)| !windows.is_empty());
    processes
        .sort_by_cached_key(|(pid, _)| Reverse(sample_usage(*pid).map_or(0, |(_, memory)| memory)));
    processes
        .into_iter()
        .flat_map(|(_, windows)| windows)
        .collect()
}

/// Writes the window handles, 8 bytes each
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_focus_find_game_windows(
    directory: RawStr,
    context: *mut c_void,
    write: WriteBytes,
) {
    let directory = String::from_utf8_lossy(unsafe { directory.as_bytes() });
    for window in find_game_windows(&directory) {
        let handle = (window.0 as u64).to_ne_bytes();
        unsafe { write(context, handle.as_ptr(), handle.len()) };
    }
}

/// Whether the window is in the foreground and can show the game
#[unsafe(no_mangle)]
extern "C" fn rust_focus_is_foreground(window: u64) -> bool {
    let window = HWND(window as *mut c_void);
    is_eligible_window(window) && unsafe { GetForegroundWindow() == window }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_focus_activate(
    window: u64,
    context: *mut c_void,
    is_cancelled: unsafe extern "C" fn(context: *mut c_void) -> bool,
) -> bool {
    let window = HWND(window as *mut c_void);
    let is_cancelled = || unsafe { is_cancelled(context) };
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if is_cancelled() || !is_candidate_window(window, pid) || !is_eligible_window(window) {
        return false;
    }
    if unsafe { GetForegroundWindow() } != window {
        if !try_focus(window) {
            return false;
        }
        sleep(Duration::from_millis(100));
    }
    !is_cancelled() && unsafe { GetForegroundWindow() } == window && is_eligible_window(window)
}
