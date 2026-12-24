//! The request to shut down, the exit code, and how long the teardown may take

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use log::error;

#[cfg(unix)]
use crate::platform as system;
#[cfg(windows)]
use crate::win as system;

static REQUESTED: Mutex<bool> = Mutex::new(false);
static WAKE: Condvar = Condvar::new();
static EXIT_CODE: AtomicI32 = AtomicI32::new(0);
/// What the teardown is doing, for the log
static PHASE: Mutex<&str> = Mutex::new("early-exit-cleanup");
static TEARDOWN: Mutex<Teardown> = Mutex::new(Teardown::Waiting);
static TEARDOWN_CHANGED: Condvar = Condvar::new();

#[derive(PartialEq)]
enum Teardown {
    Waiting,
    Started,
    Done,
}

fn lock<T>(mutex: &'static Mutex<T>) -> MutexGuard<'static, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn request() {
    *lock(&REQUESTED) = true;
    WAKE.notify_all();
}

/// Requests the shutdown, with the exit code of the first call that has one
pub fn exit(code: i32) {
    let _ = EXIT_CODE.compare_exchange(0, code, Ordering::Relaxed, Ordering::Relaxed);
    request();
}

pub fn restart() {
    system::restart_on_exit();
    exit(0);
}

pub fn get_exit_code() -> i32 {
    EXIT_CODE.load(Ordering::Relaxed)
}

pub fn is_requested() -> bool {
    *lock(&REQUESTED)
}

pub fn wait() {
    drop(WAKE.wait_while(lock(&REQUESTED), |requested| !*requested));
}

/// False if it wasn't requested in time
pub fn wait_for(timeout: Duration) -> bool {
    *WAKE
        .wait_timeout_while(lock(&REQUESTED), timeout, |requested| !*requested)
        .unwrap_or_else(PoisonError::into_inner)
        .0
}

pub fn set_phase(phase: &'static str) {
    *lock(&PHASE) = phase;
}

pub fn log_fatal(text: &str) {
    server_log::write(5, text.into());
}

/// Ends the process if the teardown takes too long, until it's dropped
pub struct Deadline(Option<JoinHandle<()>>);

impl Deadline {
    pub fn new(is_machine_host: bool) -> Self {
        let thread = thread::Builder::new()
            .name("shutdown".into())
            .spawn(move || watch_teardown(is_machine_host))
            .inspect_err(|e| error!("Unable to create the shutdown deadline watchdog: {e}"));
        Self(thread.ok())
    }
}

impl Drop for Deadline {
    fn drop(&mut self) {
        *lock(&TEARDOWN) = Teardown::Done;
        TEARDOWN_CHANGED.notify_one();
        if let Some(thread) = self.0.take() {
            let _ = thread.join();
        }
    }
}

/// Starts the deadline
pub fn start_teardown() {
    let mut teardown = lock(&TEARDOWN);
    if *teardown == Teardown::Waiting {
        *teardown = Teardown::Started;
        TEARDOWN_CHANGED.notify_one();
    }
}

fn watch_teardown(is_machine_host: bool) {
    let teardown = TEARDOWN_CHANGED
        .wait_while(lock(&TEARDOWN), |teardown| *teardown == Teardown::Waiting)
        .unwrap_or_else(PoisonError::into_inner);
    // The machine host's unit allows 20 seconds for a stop; leave a margin so
    // the forced exit lands before systemd gives up on the unit.
    let limit = Duration::from_secs(if is_machine_host { 15 } else { 10 });
    let (teardown, result) = TEARDOWN_CHANGED
        .wait_timeout_while(teardown, limit, |teardown| *teardown == Teardown::Started)
        .unwrap_or_else(PoisonError::into_inner);
    drop(teardown);
    if !result.timed_out() {
        return;
    }
    log_fatal(&format!(
        "{} seconds passed, yet Sunshine's still running: Forcing shutdown; active shutdown phase: {}",
        limit.as_secs(),
        lock(&PHASE)
    ));
    if is_machine_host {
        // The machine host runs under systemd with SendSIGKILL=no so that the
        // display topology survives a stop. A trap would leave the process (and
        // its ports) behind for systemd, which blocks every upgrade and restart
        // until someone kills it by hand. The preserve request was already made
        // when the signal arrived, so nothing is lost.
        server_log::flush();
        unsafe { libc::_exit(get_exit_code()) };
    }
    #[cfg(windows)]
    unsafe {
        windows::Win32::System::Diagnostics::Debug::DebugBreak();
    }
    #[cfg(unix)]
    unsafe {
        libc::raise(libc::SIGTRAP);
    }
}
