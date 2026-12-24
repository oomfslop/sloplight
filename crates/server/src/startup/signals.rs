use std::os::unix::thread::JoinHandleExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::{io, mem, ptr};

use log::{error, info};

use crate::{settings, shutdown, tray};

static STOPPING: AtomicBool = AtomicBool::new(false);

fn check(error: libc::c_int) -> io::Result<()> {
    match error {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

/// Blocks the termination signals for this thread and those that it starts later
pub fn block() -> io::Result<libc::sigset_t> {
    unsafe {
        let mut signals = mem::zeroed();
        libc::sigemptyset(&mut signals);
        libc::sigaddset(&mut signals, libc::SIGINT);
        libc::sigaddset(&mut signals, libc::SIGTERM);
        check(libc::pthread_sigmask(
            libc::SIG_BLOCK,
            &signals,
            ptr::null_mut(),
        ))?;
        Ok(signals)
    }
}

/// Requests the shutdown on the first blocked signal, until it's dropped
pub struct Monitor(Option<JoinHandle<()>>);

impl Monitor {
    pub fn start(signals: libc::sigset_t, is_machine_host: bool) -> io::Result<Self> {
        thread::Builder::new()
            .name("signals".into())
            .spawn(move || wait_for_signal(&signals, is_machine_host))
            .map(|thread| Self(Some(thread)))
    }
}

fn wait_for_signal(signals: &libc::sigset_t, is_machine_host: bool) {
    let mut signal = 0;
    if let Err(e) = check(unsafe { libc::sigwait(signals, &mut signal) }) {
        error!("Termination signal wait failed: {e}");
        shutdown::request();
        return;
    }
    if STOPPING.load(Ordering::Acquire) {
        return;
    }
    shutdown::start_teardown();
    #[cfg(target_os = "linux")]
    if is_machine_host {
        crate::linux_display::request_shutdown_preserve();
    }
    #[cfg(not(target_os = "linux"))]
    let _ = is_machine_host;
    info!(
        "{} handler called",
        if signal == libc::SIGINT {
            "Interrupt"
        } else {
            "Terminate"
        }
    );
    shutdown::request();
    if settings::get().sunshine.system_tray {
        tray::stop();
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let Some(thread) = self.0.take() else {
            return;
        };
        STOPPING.store(true, Ordering::Release);
        if !thread.is_finished() {
            let result = check(unsafe { libc::pthread_kill(thread.as_pthread_t(), libc::SIGTERM) });
            if let Err(e) = result
                && e.raw_os_error() != Some(libc::ESRCH)
            {
                error!("Unable to wake the termination signal monitor: {e}");
            }
        }
        let _ = thread.join();
    }
}
