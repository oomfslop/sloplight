#![cfg(windows)]
pub mod audio_info;
pub mod dxgi_info;
pub mod end_stream_hotkey;
pub mod launchables;
pub mod service;

pub fn exit_with(result: windows::core::Result<i32>) -> ! {
    std::process::exit(result.unwrap_or_else(|e| {
        eprintln!("{e}");
        e.code().0
    }))
}
