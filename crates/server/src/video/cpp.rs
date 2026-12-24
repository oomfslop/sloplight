//! The capture and encode backends still in C++

use std::ffi::c_void;
#[cfg(not(windows))]
use std::ptr;
use std::slice;
#[cfg(windows)]
use std::sync::Arc;
use std::sync::OnceLock;

use super::backend::AdapterId;
#[cfg(windows)]
use super::backend::{Display, Memory, StreamConfig};
use crate::WriteBytes;
use crate::http::RawStr;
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

    map_output_name: unsafe extern "C" fn(RawStr, *mut c_void, WriteBytes),
    is_output_active: unsafe extern "C" fn(RawStr) -> bool,
    set_thread_priority: unsafe extern "C" fn(is_critical: bool),
    enable_mouse_keys: unsafe extern "C" fn(),
    #[cfg(windows)]
    has_active_physical_display: unsafe extern "C" fn() -> bool,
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

unsafe extern "C" fn extend_bytes(context: *mut c_void, data: *const u8, length: usize) {
    if length != 0 {
        unsafe { &mut *context.cast::<Vec<u8>>() }
            .extend_from_slice(unsafe { slice::from_raw_parts(data, length) });
    }
}

/// The capture's name of an output configured by its device ID
pub fn map_output_name(name: &str) -> String {
    let mut mapped = Vec::new();
    unsafe { (backends().map_output_name)(name.into(), (&raw mut mapped).cast(), extend_bytes) };
    String::from_utf8_lossy(&mapped).into_owned()
}

pub fn is_output_active(name: &str) -> bool {
    unsafe { (backends().is_output_active)(name.into()) }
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

#[cfg(windows)]
pub fn has_active_physical_display() -> bool {
    unsafe { (backends().has_active_physical_display)() }
}
