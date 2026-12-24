//! Capturing and encoding the screen

#[cfg(windows)]
mod amd;
mod avcodec;
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub mod backend;
mod capture;
mod cbs;
mod client;
mod color;
#[cfg(windows)]
mod cpp;
mod detail_fec;
mod encoder;
pub mod ffmpeg;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod probe;
mod pyrowave;
#[cfg(windows)]
pub mod recovery;
mod request;
mod session;
mod source;
mod stream;
mod sync;

#[cfg(target_os = "linux")]
use linux::host as cpp;
#[cfg(target_os = "macos")]
use macos as cpp;
pub use backend::{StreamConfig, VideoFormat};
pub use capture::{add_cursor_hide_request, toggle_cursor};
pub use client::{Client, Packet, Replacement};
pub use cpp::set_thread_priority;
#[cfg(windows)]
pub use probe::{
    clear_adapter_hint, mark_adapter_hint_ready, probe_at_startup, set_preferred_adapter_hint,
};
pub use probe::{
    Modes, get_advertised_modes, get_modes, has_attempted_probe, has_failed_probe,
    has_successful_probe, probe_encoders,
};
#[cfg(any(windows, target_os = "linux"))]
pub use request::get_pace;
pub use request::{Request, Source};
pub use source::switch_display;
pub use stream::run;

/// The names capture opens the outputs with
pub fn get_display_names() -> Vec<String> {
    cpp::get_display_names(backend::Memory::System)
}
