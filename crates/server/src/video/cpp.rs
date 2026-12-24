//! The capture and encode backends still in C++

use std::ffi::{c_int, c_void};
#[cfg(not(windows))]
use std::ptr;
use std::slice;
#[cfg(windows)]
use std::sync::Arc;
use std::sync::OnceLock;

use super::backend::{AdapterId, StreamConfig, VideoFormat};
#[cfg(windows)]
use super::backend::{Display, Memory};
use crate::WriteBytes;
use crate::http::RawStr;
#[cfg(windows)]
use crate::win_capture;

#[cfg(not(windows))]
mod display;

#[cfg(not(windows))]
pub use display::{get_display_names, open_display, open_synthetic_display};

#[repr(C)]
pub struct RawConfig {
    width: c_int,
    height: c_int,
    framerate: c_int,
    framerate_x100: c_int,
    bitrate_kbps: c_int,
    slices_per_frame: c_int,
    reference_frames: c_int,
    video_format: c_int,
    is_ten_bit: bool,
    is_yuv444: bool,
    forces_sdr: bool,
    prefers_ten_bit_sdr: bool,
    has_rtx_hdr: bool,
    has_intra_refresh: bool,
    is_vrr_low_latency: bool,
    is_efficient: bool,
    needs_stable_images: bool,
    desk_client: RawStr,
}

impl From<&StreamConfig> for RawConfig {
    fn from(config: &StreamConfig) -> Self {
        Self {
            width: config.width,
            height: config.height,
            framerate: config.framerate,
            framerate_x100: config.framerate_x100,
            bitrate_kbps: config.bitrate_kbps,
            slices_per_frame: config.slices_per_frame,
            reference_frames: config.reference_frames,
            video_format: config.format as c_int,
            is_ten_bit: config.is_ten_bit,
            is_yuv444: config.is_yuv444,
            forces_sdr: config.forces_sdr,
            prefers_ten_bit_sdr: config.prefers_ten_bit_sdr,
            has_rtx_hdr: config.has_rtx_hdr,
            has_intra_refresh: config.has_intra_refresh,
            is_vrr_low_latency: config.is_vrr_low_latency,
            is_efficient: config.is_efficient,
            needs_stable_images: config.needs_stable_images,
            desk_client: config.desk_client.as_str().into(),
        }
    }
}

impl RawConfig {
    /// # Safety
    /// The strings are valid.
    pub unsafe fn to_config(&self) -> Option<StreamConfig> {
        Some(StreamConfig {
            width: self.width,
            height: self.height,
            framerate: self.framerate,
            framerate_x100: self.framerate_x100,
            bitrate_kbps: self.bitrate_kbps,
            slices_per_frame: self.slices_per_frame,
            reference_frames: self.reference_frames,
            format: match self.video_format {
                0 => VideoFormat::H264,
                1 => VideoFormat::Hevc,
                2 => VideoFormat::Av1,
                3 => VideoFormat::Pyrowave,
                _ => return None,
            },
            is_ten_bit: self.is_ten_bit,
            is_yuv444: self.is_yuv444,
            forces_sdr: self.forces_sdr,
            prefers_ten_bit_sdr: self.prefers_ten_bit_sdr,
            has_rtx_hdr: self.has_rtx_hdr,
            has_intra_refresh: self.has_intra_refresh,
            is_vrr_low_latency: self.is_vrr_low_latency,
            is_efficient: self.is_efficient,
            needs_stable_images: self.needs_stable_images,
            desk_client: String::from_utf8_lossy(unsafe { self.desk_client.as_bytes() })
                .into_owned(),
        })
    }
}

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
    #[cfg(target_os = "linux")]
    get_rtx_hdr_peak: unsafe extern "C" fn(generation: *mut u32) -> c_int,
    #[cfg(target_os = "linux")]
    has_cuda: bool,
    #[cfg(target_os = "linux")]
    has_vulkan: bool,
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

/// The peak brightness RTX HDR converts to, in nits, and which change it's from; 0 for none
#[cfg(target_os = "linux")]
pub fn get_rtx_hdr_peak() -> (u32, i32) {
    let mut generation = 0;
    let peak = unsafe { (backends().get_rtx_hdr_peak)(&mut generation) };
    (generation, peak)
}

#[cfg(target_os = "linux")]
pub fn has_cuda() -> bool {
    backends().has_cuda
}

#[cfg(target_os = "linux")]
pub fn has_vulkan() -> bool {
    backends().has_vulkan
}

#[cfg(windows)]
pub fn has_active_physical_display() -> bool {
    unsafe { (backends().has_active_physical_display)() }
}
