//! The capture and encode backends still in C++

#[cfg(not(windows))]
use std::ffi::c_void;
#[cfg(windows)]
use std::sync::Arc;
use std::sync::OnceLock;
#[cfg(not(windows))]
use std::{ptr, slice};

use super::backend::AdapterId;
#[cfg(windows)]
use super::backend::{Display, Memory, StreamConfig};
#[cfg(not(windows))]
use crate::WriteBytes;
#[cfg(windows)]
use crate::win_capture;

#[cfg(not(windows))]
mod display;

#[cfg(not(windows))]
pub use display::{get_display_names, open_display, open_synthetic_display};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Backends {
    #[cfg(not(windows))]
    displays: display::Displays,
    /// Writes why not
    #[cfg(not(windows))]
    probe_pyrowave: unsafe extern "C" fn(*const AdapterId, *mut c_void, WriteBytes) -> bool,

    set_thread_priority: unsafe extern "C" fn(is_critical: bool),
    enable_mouse_keys: unsafe extern "C" fn(),
}

static BACKENDS: OnceLock<Backends> = OnceLock::new();

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_video_set_backends(backends: *const Backends) {
    let _ = BACKENDS.set(unsafe { *backends });
}

fn backends() -> &'static Backends {
    BACKENDS.get().expect("registered at startup")
}

#[cfg(windows)]
pub fn get_display_names(_: Memory) -> Vec<String> {
    win_capture::get_display_names()
}

#[cfg(windows)]
pub use win_capture::open_display;

/// A display without a screen: black frames for a stream of input alone, or to probe an encoder with
#[cfg(windows)]
pub fn open_synthetic_display(
    memory: Memory,
    config: &StreamConfig,
    adapter: Option<AdapterId>,
    _is_black: bool,
) -> Option<Arc<dyn Display>> {
    win_capture::open_synthetic_display(memory, config, adapter)
}

#[cfg(not(windows))]
unsafe extern "C" fn extend_bytes(context: *mut c_void, data: *const u8, length: usize) {
    if length != 0 {
        unsafe { &mut *context.cast::<Vec<u8>>() }
            .extend_from_slice(unsafe { slice::from_raw_parts(data, length) });
    }
}

#[cfg(windows)]
pub use crate::displays::{is_output_active, map_output_name};

/// The capture's name of an output configured by its device ID
#[cfg(not(windows))]
pub fn map_output_name(name: &str) -> String {
    name.into()
}

#[cfg(not(windows))]
pub fn is_output_active(_: &str) -> bool {
    true
}

#[cfg(all(windows, feature = "pyrowave"))]
pub use crate::pyrowave::probe as probe_pyrowave;

/// Err is why not, empty if it's not built
#[cfg(all(windows, not(feature = "pyrowave")))]
pub fn probe_pyrowave(_: Option<AdapterId>) -> Result<(), String> {
    Err(String::new())
}

/// Err is why not, empty if it's not built
#[cfg(not(windows))]
pub fn probe_pyrowave(adapter: Option<AdapterId>) -> Result<(), String> {
    let mut reason = Vec::new();
    let is_supported = unsafe {
        (backends().probe_pyrowave)(
            adapter.as_ref().map_or(ptr::null(), ptr::from_ref),
            (&raw mut reason).cast(),
            extend_bytes,
        )
    };
    if is_supported {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&reason).into_owned())
    }
}

/// Critical for a capture, else high
pub fn set_thread_priority(is_critical: bool) {
    unsafe { (backends().set_thread_priority)(is_critical) };
}

/// Makes the system draw a cursor also when no mouse is attached, as after a KVM switch
pub fn enable_mouse_keys() {
    unsafe { (backends().enable_mouse_keys)() };
}
