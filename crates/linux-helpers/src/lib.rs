//! None of these programs may start a thread: they fork, and change only their own thread's
//! credentials and capabilities
#![cfg(target_os = "linux")]

pub mod app_supervisor;
pub mod capabilities;
pub mod display_fence;
pub mod kms_capture;
pub mod kms_protocol;
pub mod kwin_session_environment;
pub mod process;
pub mod profile_import;
pub mod protocol;
pub mod session_broker;
pub mod session_exec;
mod socket;
pub mod touch_policy;

/// Skips the runtime of std, which ignores SIGPIPE and installs signal handlers before `main`
#[macro_export]
macro_rules! define_main {
    ($run:path) => {
        #[unsafe(no_mangle)]
        extern "C" fn main() -> std::ffi::c_int {
            $run()
        }
    };
}
