// The launcher has no console, so a console app would open one for every stream
#![cfg_attr(windows, windows_subsystem = "windows")]

#[macro_use]
mod log;
#[cfg(target_os = "macos")]
mod app_window;
mod audio;
mod config;
#[cfg(target_os = "macos")]
mod connecting;
mod contract;
mod display;
mod input;
mod network;
mod overlay;
mod session;
mod stats;
mod video;
#[cfg(windows)]
mod windows_setup;

use std::process::ExitCode;

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() != Some("stream-helper") {
        eprintln!("Usage: {} stream-helper < config.json", std::env::args().next().unwrap_or_default());
        return ExitCode::FAILURE;
    }
    #[cfg(unix)]
    session::block_termination_signals();
    log::init();
    #[cfg(windows)]
    windows_setup::run();
    // A panicked worker thread would leave the stream frozen. Not abort(): the launcher
    // only reports a crash that has an exit code
    let report_panic = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        report_panic(info);
        unsafe { libc::_exit(101) };
    }));
    contract::run()
}
