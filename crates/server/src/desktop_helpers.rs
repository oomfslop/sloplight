//! The packaged programs that run as the user of the desktop session

pub mod app_focus;
pub mod steam_launch;

fn get_arguments() -> Vec<String> {
    std::env::args_os()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect()
}

/// Only executed by the session broker, after it has entered the desktop user's identity and
/// environment
pub fn scan_provider() -> i32 {
    crate::provider_scan::run_scanner(&get_arguments())
}
