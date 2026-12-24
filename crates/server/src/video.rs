//! Capturing and encoding the screen

#[cfg(windows)]
mod amd;
mod avcodec;
pub mod backend;
mod capture;
mod cbs;
mod client;
mod color;
#[cfg(not(target_os = "linux"))]
mod cpp;
mod detail_fec;
mod encoder;
pub mod ffmpeg;
#[cfg(target_os = "linux")]
pub mod linux;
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
pub use backend::{StreamConfig, VideoFormat};
pub use capture::add_cursor_hide_request;
pub use client::{Client, Packet, RawTouchPort, Replacement};
pub use cpp::set_thread_priority;
#[cfg(windows)]
pub use probe::{clear_adapter_hint, mark_adapter_hint_ready, set_preferred_adapter_hint};
pub use probe::{
    Modes, get_advertised_modes, get_modes, has_successful_probe, probe_encoders,
};
#[cfg(any(windows, target_os = "linux"))]
pub use request::get_pace;
pub use request::{Request, Source};
#[cfg(windows)]
pub use source::switch_display;
pub use stream::run;

/// The names capture opens the outputs with
pub fn get_display_names() -> Vec<String> {
    cpp::get_display_names(backend::Memory::System)
}
