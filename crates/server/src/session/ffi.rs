//! What the remaining C++ needs to know of the sessions

use super::runtime::{self, Finalize};
use crate::admission::Lifecycle;
use crate::rtsp::launches;
use crate::{monitor, streams};

#[unsafe(no_mangle)]
extern "C" fn rust_stream_has_activity() -> bool {
    launches::has_activity(true)
}

/// The GameStream and web servers stopped
#[unsafe(no_mangle)]
extern "C" fn rust_stream_shut_down() {
    {
        let _lifecycle = Lifecycle::lock();
        runtime::finalize(
            "shutdown",
            Finalize {
                restores_displays: true,
                ..Default::default()
            },
        );
    }
    launches::terminate_all(false);
    monitor::shutdown();
    streams::cleanup_idle_display();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_stream_try_lock_lifecycle() -> bool {
    Lifecycle::try_lock().map(std::mem::forget).is_some()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_unlock_lifecycle() {
    unsafe { Lifecycle::unlock_forgotten() };
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_stream_is_busy() -> bool {
    // Each writer publishes its successor before it ends, so sampling the cleanups on both sides
    // misses neither handoff: a launch's cleanup reservation to its pending launch, and a teardown
    // to its cleanup reservation
    let is_cleaning_up = || crate::dhhost::is_cleanup_in_progress() || runtime::is_cleaning_up();
    is_cleaning_up() || launches::has_activity(true) || is_cleaning_up()
}
