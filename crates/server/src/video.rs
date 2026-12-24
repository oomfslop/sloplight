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
pub use cpp::set_thread_priority;
#[cfg(windows)]
pub use probe::{clear_adapter_hint, mark_adapter_hint_ready, set_preferred_adapter_hint};
pub use probe::{has_successful_probe, probe_encoders};
#[cfg(any(windows, target_os = "linux"))]
pub use request::get_pace;
#[cfg(windows)]
pub use source::switch_display;
