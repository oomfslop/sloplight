//! The main process of an application's unit. Its broker holds the other end of the watchdog pipe
//! on standard input, and the application ends with it.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::thread::sleep;
use std::time::{Duration, Instant};

use nix::sys::signal::{SigHandler, SigSet, SigmaskHow, Signal, pthread_sigmask};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use rustix::fs::{FileType, OFlags, fcntl_getfl, fcntl_setfl, fstat};
use rustix::io::Errno;
use rustix::pipe::{PipeFlags, pipe_with};
use rustix::process::{self, DumpableBehavior, Pid, WaitOptions, kill_process, kill_process_group};
use rustix::stdio::stdin;

use crate::capabilities;
use crate::process::{
    describe_error, execute, fork, get_arguments, get_execute_failure_code, get_exit_code, poll,
    print_error, set_signal_handlers, watch_input,
};

const SIGNALS: [Signal; 5] = [
    Signal::SIGTERM,
    Signal::SIGINT,
    Signal::SIGHUP,
    Signal::SIGCHLD,
    Signal::SIGPIPE,
];

fn harden() -> io::Result<()> {
    capabilities::drop_all()?;
    capabilities::clear_ambient()?;
    capabilities::require_empty_ambient()?;
    capabilities::set_no_new_privileges()?;
    process::set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    process::set_child_subreaper(Some(Pid::INIT))?;
    if process::dumpable_behavior()? != DumpableBehavior::NotDumpable
        || process::child_subreaper()?.is_none()
    {
        return Err(Errno::PERM.into());
    }
    Ok(())
}

/// The application and its arguments, after the separator
fn get_application(arguments: &[CString]) -> Option<&[CString]> {
    let [_, separator, application @ ..] = arguments else {
        return None;
    };
    let is_safe = separator.as_c_str() == c"--"
        && application.len() <= 64
        && application.first()?.as_bytes().starts_with(b"/")
        && application
            .iter()
            .all(|argument| argument.as_bytes().len() <= 65535)
        && application
            .iter()
            .map(|argument| argument.as_bytes_with_nul().len())
            .sum::<usize>()
            <= 1024 * 1024;
    is_safe.then_some(application)
}

fn prepare_watchdog(watchdog: BorrowedFd) -> io::Result<()> {
    let flags = fcntl_getfl(watchdog)?;
    let kind = FileType::from_raw_mode(fstat(watchdog)?.st_mode);
    if flags & OFlags::ACCMODE != OFlags::RDONLY || kind != FileType::Fifo {
        return Err(Errno::INVAL.into());
    }
    Ok(fcntl_setfl(watchdog, flags | OFlags::NONBLOCK)?)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Watchdog {
    Open,
    Closed,
    Broken,
}

/// The watchdog is deliberately a one-way liveness token.  Data is not part of its protocol, so
/// fail closed if a compromised writer attempts to turn it into an input channel.
fn consume_watchdog(watchdog: BorrowedFd, events: i16) -> Watchdog {
    let mut has_data = false;
    loop {
        match rustix::io::read(watchdog, &mut [0; 64]) {
            Ok(0) => return Watchdog::Closed,
            Ok(_) => has_data = true,
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) => break,
            Err(_) => return Watchdog::Broken,
        }
    }
    if has_data || events & (libc::POLLERR | libc::POLLNVAL) != 0 {
        Watchdog::Broken
    } else if events & libc::POLLHUP != 0 {
        Watchdog::Closed
    } else {
        Watchdog::Open
    }
}

fn inspect_watchdog(watchdog: BorrowedFd) -> Watchdog {
    let mut watched = [watch_input(Some(watchdog.as_raw_fd()))];
    match poll(&mut watched, 0) {
        Ok(0) => Watchdog::Open,
        Ok(_) => consume_watchdog(watchdog, watched[0].revents),
        Err(_) => Watchdog::Broken,
    }
}

fn run_application(application: &[CString], start: BorrowedFd) -> io::Result<i32> {
    process::setpgid(None, None)?;
    let mut byte = [0];
    if rustix::io::retry_on_intr(|| rustix::io::read(start, &mut byte)) != Ok(1) || byte != [1] {
        return Ok(126);
    }
    // Close the last launch race: if the worker disappeared while this child was held behind the
    // supervisor's start gate, never execute the app.
    let mut watched = [watch_input(Some(libc::STDIN_FILENO))];
    if poll(&mut watched, 0)? > 0 {
        return Ok(126);
    }
    pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&SigSet::empty()), None)?;
    set_signal_handlers(&SIGNALS, SigHandler::SigDfl)?;
    let null = rustix::fs::open(
        "/dev/null",
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOCTTY,
        rustix::fs::Mode::empty(),
    )?;
    rustix::stdio::dup2_stdin(&null)?;
    // SAFETY: only the program that replaces this one runs after it
    if unsafe { libc::close_range(3, libc::c_uint::MAX, 0) } != 0 {
        return Ok(126);
    }
    std::mem::forget(null);
    Ok(get_execute_failure_code(&execute(
        &application[0],
        application,
    )))
}

struct Application {
    pid: Pid,
    status: Option<ExitStatus>,
}

impl Application {
    /// Whether any child is left
    fn reap_available(&mut self) -> bool {
        loop {
            match process::wait(WaitOptions::NOHANG) {
                Ok(Some((pid, status))) if pid == self.pid => {
                    self.status
                        .get_or_insert(ExitStatus::from_raw(status.as_raw()));
                }
                Ok(Some(_)) | Err(Errno::INTR) => {}
                Err(Errno::CHILD) => return false,
                Ok(None) | Err(_) => return true,
            }
        }
    }

    fn wait_for_all_children(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while self.reap_available() {
            if Instant::now() >= deadline {
                return false;
            }
            sleep(Duration::from_millis(20));
        }
        true
    }

    fn terminate(&mut self) -> bool {
        for (signal, grace) in [(process::Signal::TERM, 2), (process::Signal::KILL, 1)] {
            if !matches!(
                kill_process_group(self.pid, signal),
                Ok(()) | Err(Errno::SRCH)
            ) {
                return false;
            }
            if self.wait_for_all_children(Duration::from_secs(grace)) {
                return true;
            }
        }
        false
    }
}

/// The signal to stop for, None if something else has happened
fn read_signals(signals: &SignalFd) -> io::Result<Option<i32>> {
    let mut stop = None;
    while let Some(info) = signals.read_signal()? {
        let signal = info.ssi_signo as i32;
        if matches!(signal, libc::SIGTERM | libc::SIGINT | libc::SIGHUP) {
            stop = Some(signal);
        }
    }
    Ok(stop)
}

/// The signal that ended a running application, None if it exited
fn watch(
    application: &mut Application,
    watchdog: BorrowedFd,
    signals: &SignalFd,
) -> io::Result<Option<i32>> {
    loop {
        let has_children = application.reap_available();
        if application.status.is_some() {
            return Ok(None);
        }
        if !has_children {
            return Err(Errno::CHILD.into());
        }
        let mut watched = [
            watch_input(Some(watchdog.as_raw_fd())),
            watch_input(Some(signals.as_fd().as_raw_fd())),
        ];
        poll(&mut watched, -1)?;
        let [watchdog_events, signal_events] = watched.map(|watched| watched.revents);
        let mut stop = None;
        if watchdog_events != 0 {
            match consume_watchdog(watchdog, watchdog_events) {
                Watchdog::Open => {}
                Watchdog::Closed => stop = Some(libc::SIGTERM),
                Watchdog::Broken => return Err(Errno::IO.into()),
            }
        }
        if signal_events & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(Errno::IO.into());
        }
        if signal_events & libc::POLLIN != 0 {
            stop = read_signals(signals)?.or(stop);
        }
        if stop.is_some() {
            return Ok(stop);
        }
    }
}

fn start_application(
    application: &[CString],
    application_start: BorrowedFd,
    start: BorrowedFd,
) -> io::Result<Pid> {
    let run = || run_application(application, application_start).unwrap_or(126);
    // SAFETY: the supervisor has one thread
    let pid = unsafe { fork(&[start], run) }?;
    let is_set = matches!(
        process::setpgid(Some(pid), Some(pid)),
        Ok(()) | Err(Errno::ACCESS | Errno::SRCH)
    );
    if !is_set || process::getpgid(Some(pid)) != Ok(pid) {
        let _ = kill_process(pid, process::Signal::KILL);
        let _ = process::waitpid(Some(pid), WaitOptions::empty());
        return Err(Errno::PERM.into());
    }
    Ok(pid)
}

fn supervise(application: &[CString], watchdog: BorrowedFd, signals: &SignalFd) -> i32 {
    match inspect_watchdog(watchdog) {
        Watchdog::Open => {}
        Watchdog::Closed => return 128 + libc::SIGTERM,
        Watchdog::Broken => return 126,
    }
    let Ok((application_start, start)) = pipe_with(PipeFlags::CLOEXEC) else {
        return 126;
    };
    let Ok(pid) = start_application(application, application_start.as_fd(), start.as_fd()) else {
        return 126;
    };
    drop(application_start);
    let mut application = Application { pid, status: None };
    let result = match inspect_watchdog(watchdog) {
        Watchdog::Open => {
            let is_started = rustix::io::retry_on_intr(|| rustix::io::write(&start, &[1])) == Ok(1);
            drop(start);
            if is_started {
                watch(&mut application, watchdog, signals)
            } else {
                Err(Errno::PIPE.into())
            }
        }
        Watchdog::Closed => {
            drop(start);
            Ok(Some(libc::SIGTERM))
        }
        Watchdog::Broken => {
            drop(start);
            Err(Errno::IO.into())
        }
    };
    let is_cleaned = application.terminate();
    match (result, application.status) {
        (Ok(Some(signal)), Some(_)) if is_cleaned => 128 + signal,
        (Ok(None), Some(status)) if is_cleaned => get_exit_code(status),
        _ => 126,
    }
}

pub fn run() -> i32 {
    if let Err(error) = harden() {
        print_error(format!("vibeshine-app-supervisor: {}\n", describe_error(&error)).as_bytes());
        return 126;
    }
    let arguments = get_arguments();
    let Some(application) = get_application(&arguments) else {
        return 2;
    };
    let watchdog = stdin();
    if prepare_watchdog(watchdog).is_err() {
        return 126;
    }
    let mask = SigSet::from_iter(SIGNALS);
    let signals = mask
        .thread_block()
        .and_then(|()| SignalFd::with_flags(&mask, SfdFlags::SFD_CLOEXEC | SfdFlags::SFD_NONBLOCK));
    let Ok(signals) = signals else {
        return 126;
    };
    supervise(application, watchdog, &signals)
}
