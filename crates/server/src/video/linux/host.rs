//! What the capture needs from the system besides displays

use log::{debug, warn};

use super::{cuda, rtx_hdr};
use crate::linux_capture::capability::{Capability, RaiseError, Raised};
use crate::video::backend::AdapterId;

pub use super::sources::{get_display_names, open_display, open_synthetic_display};

/// Displays are configured by the names of the capture
pub fn map_output_name(name: &str) -> String {
    name.into()
}

pub fn is_output_active(_name: &str) -> bool {
    true
}

#[cfg(feature = "pyrowave")]
pub fn probe_pyrowave(_adapter: Option<AdapterId>) -> Result<(), String> {
    super::pyrowave::find_problem().map_or(Ok(()), Err)
}

#[cfg(not(feature = "pyrowave"))]
pub fn probe_pyrowave(_adapter: Option<AdapterId>) -> Result<(), String> {
    Err("this build has PyroWave disabled (SUNSHINE_ENABLE_PYROWAVE=OFF)".into())
}

/// The cursor is captured without a mouse too
pub fn enable_mouse_keys() {}

/// The peak brightness RTX HDR converts to, in nits, and which change it's from; 0 for none
pub fn get_rtx_hdr_peak() -> (u32, i32) {
    let settings = rtx_hdr::get_settings();
    (settings.generation, settings.tuning.peak as i32)
}

pub fn has_cuda() -> bool {
    cuda::IS_AVAILABLE
}

pub fn has_vulkan() -> bool {
    cfg!(feature = "vulkan")
}

/// Critical for a capture, else high
pub fn set_thread_priority(is_critical: bool) {
    let nice = if is_critical { -15 } else { -10 };
    let thread = unsafe { libc::gettid() };
    let result = zbus::blocking::Connection::system().and_then(|connection| {
        let service = "org.freedesktop.RealtimeKit1";
        connection.call_method(
            Some(service),
            "/org/freedesktop/RealtimeKit1",
            Some(service),
            "MakeThreadHighPriority",
            &(thread as u64, nice),
        )
    });
    let Err(e) = result else {
        debug!("RTKit: Successfully set priority to {nice}");
        return;
    };
    debug!("RTKit: Could not set priority: {e}");

    let set = || {
        if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) } == 0 {
            debug!("setpriority success for nice {nice}");
        } else {
            let e = std::io::Error::last_os_error();
            warn!("setpriority failed for nice {nice}: {e}");
        }
    };
    // It's also -1 for errors, which is above both
    if unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) } <= nice {
        return set();
    }
    match Raised::raise(Capability::SysNice) {
        Ok(_raised) => set(),
        Err(e) => {
            let reason = match e {
                RaiseError::Unavailable => "is not permitted",
                RaiseError::Failed => "could not be raised safely",
            };
            warn!("Cannot raise thread priority to nice {nice} because CAP_SYS_NICE {reason}");
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn rust_linux_set_thread_priority(is_critical: bool) {
    let _ = std::panic::catch_unwind(|| set_thread_priority(is_critical));
}
