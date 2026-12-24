//! System services of Linux and macOS

use std::ffi::c_int;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::{env, io};

use log::{error, info, warn};

#[cfg(target_os = "linux")]
#[path = "platform/linux.rs"]
mod system;
#[cfg(target_os = "macos")]
use crate::macos as system;

#[cfg(target_os = "macos")]
pub use crate::focus::Focus;
#[cfg(target_os = "linux")]
pub use system::Focus;
#[cfg(target_os = "macos")]
pub use system::focus::start as start_focus;
#[cfg(target_os = "linux")]
pub use system::start_focus;
pub use system::{get_appdata, get_mac_address, init};

/// The computer's name, or a placeholder if it has none
pub fn get_host_name() -> String {
    let mut buffer = [0u8; 256];
    if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len() - 1) } != 0 {
        error!("Failed to get hostname: {}", io::Error::last_os_error());
        buffer[0] = 0;
    }
    let length = buffer.iter().position(|byte| *byte == 0).unwrap_or(0);
    if length == 0 {
        return "Vibeshine".into();
    }
    String::from_utf8_lossy(&buffer[..length]).into_owned()
}

pub fn open_url(url: &str) {
    match system::open_url(url) {
        Ok(()) => info!("Opened url [{url}]"),
        Err(e) => warn!("Couldn't open url [{url}]: {e}"),
    }
}

/// Replaces this process with a new one of the same arguments, as an exit handler
extern "C" fn exec_again() {
    let executable = match env::current_exe() {
        Ok(executable) => executable,
        Err(e) => {
            error!("Couldn't get the executable's path: {e}");
            return;
        }
    };
    // Not every socket is opened with O_CLOEXEC
    unsafe {
        for fd in libc::STDERR_FILENO + 1..libc::sysconf(libc::_SC_OPEN_MAX) as c_int {
            libc::close(fd);
        }
    }
    let mut args = env::args_os();
    let mut command = Command::new(executable);
    if let Some(name) = args.next() {
        command.arg0(name);
    }
    error!("execv() failed: {}", command.args(args).exec());
}

/// Makes the process start again once it exits
pub fn restart_on_exit() {
    // The machine-service wrapper owns readiness and the controller owns
    // restart authority. Re-execing this private child would bypass the
    // wrapper's KMS/encoder gate and could leave a failed second startup
    // reported as the already-ready systemd service.
    if env::var_os("VIBESHINE_MACHINE_HOST").is_some_and(|value| value == "1") {
        return;
    }
    unsafe { libc::atexit(exec_again) };
}
