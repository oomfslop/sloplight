#[macro_use]
mod log;
mod app_window;
mod audio;
mod config;
mod contract;
mod input;
mod launch;
mod overlay;
mod session;
mod stats;
mod video;

use std::process::ExitCode;

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() != Some("stream-helper") {
        eprintln!("Usage: {} stream-helper < config.json", std::env::args().next().unwrap_or_default());
        return ExitCode::FAILURE;
    }
    #[cfg(unix)]
    session::block_termination_signals();
    log::init();
    contract::run()
}
