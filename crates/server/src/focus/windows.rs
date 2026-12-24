use std::cmp::Reverse;
use std::thread::sleep;
use std::time::Duration;

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use super::{Budget, Focus};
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

/// Of the window and its process, as window handles are reused
type Identity = (u32, usize);

fn get_identity(window: HWND) -> Identity {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    (pid, window.0 as usize)
}

/// Whether the window is in the foreground and can show the game
fn is_foreground(window: HWND) -> bool {
    is_eligible_window(window) && unsafe { GetForegroundWindow() == window }
}

fn activate(window: HWND, is_cancelled: impl Fn() -> bool) -> bool {
    let (pid, _) = get_identity(window);
    if is_cancelled() || !is_candidate_window(window, pid) || !is_eligible_window(window) {
        return false;
    }
    if unsafe { GetForegroundWindow() } != window {
        if !try_focus(window) {
            return false;
        }
        sleep(Duration::from_millis(100));
    }
    !is_cancelled() && is_foreground(window)
}

fn focus_game(dirs: &[String], budget: &mut Budget<Identity>, is_stopped: &dyn Fn() -> bool) {
    let windows: Vec<HWND> = dirs.iter().flat_map(|dir| find_game_windows(dir)).collect();
    for &window in &windows {
        budget.observe(get_identity(window));
    }
    if is_stopped() {
        return;
    }
    // A window that has the focus keeps it, also once its time is over
    if windows.iter().any(|&window| is_foreground(window)) {
        budget.confirm();
        return;
    }
    for window in windows {
        let identity = get_identity(window);
        if activate(window, || is_stopped() || !budget.can_focus(&identity)) {
            budget.confirm();
            return;
        }
    }
}

/// Focuses the windows of programs under the directories, if the settings want it
pub fn start(dirs: Vec<String>) -> Option<Focus> {
    let budget = Budget::from_settings().filter(|_| !dirs.is_empty())?;
    Some(Focus::start(budget, move |budget, is_stopped| {
        focus_game(&dirs, budget, is_stopped);
    }))
}
