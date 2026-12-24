//! The host clipboard for the clients that may sync it

#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use windows::{get_sequence, read_formats, read_text, run_reader, write_formats, write_text};

#[cfg(not(windows))]
pub fn read_text() -> String {
    String::new()
}

#[cfg(not(windows))]
pub fn read_formats() -> Vec<u8> {
    Vec::new()
}

/// Changes with the clipboard, 0 when it isn't known
#[cfg(not(windows))]
pub fn get_sequence() -> u32 {
    0
}

#[cfg(not(windows))]
pub fn write_text(_: &[u8]) -> bool {
    false
}

#[cfg(not(windows))]
pub fn write_formats(_: &[u8]) -> bool {
    false
}
