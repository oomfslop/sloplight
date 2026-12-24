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
