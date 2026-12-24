use std::ffi::{CStr, CString};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::ptr;
use std::thread::sleep;
use std::time::{Duration, Instant};

use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
use rustix::io::Errno;
use rustix::process::{Pid, WaitOptions, waitpid};

pub fn get_arguments() -> Vec<CString> {
    std::env::args_os()
        .map(|argument| CString::new(argument.into_vec()).unwrap())
        .collect()
}

/// In one write, which the broker relays as one frame
pub fn print_error(message: &[u8]) {
    let _ = io::stderr().write_all(message);
}

/// The text of strerror(), without the number that `io::Error` adds
pub fn describe_error(error: &io::Error) -> String {
    let text = error.to_string();
    match text.split_once(" (os error ") {
        Some((description, _)) => description.to_owned(),
        None => text,
    }
}

pub fn set_signal_handlers(signals: &[Signal], handler: SigHandler) -> io::Result<()> {
    let action = SigAction::new(handler, SaFlags::empty(), SigSet::empty());
    for signal in signals {
        unsafe { sigaction(*signal, &action) }?;
    }
    Ok(())
}

pub fn unblock_signals(signals: &[Signal]) -> io::Result<()> {
    Ok(SigSet::from_iter(signals.iter().copied()).thread_unblock()?)
}

/// Restarts with the whole timeout after a signal
pub fn poll(watched: &mut [libc::pollfd], timeout_milliseconds: i32) -> io::Result<usize> {
    loop {
        let ready = unsafe {
            libc::poll(
                watched.as_mut_ptr(),
                watched.len() as libc::nfds_t,
                timeout_milliseconds,
            )
        };
        if ready >= 0 {
            return Ok(ready as usize);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Without a descriptor nothing is reported
pub fn watch_input(fd: Option<RawFd>) -> libc::pollfd {
    libc::pollfd {
        fd: fd.unwrap_or(-1),
        events: libc::POLLIN,
        revents: 0,
    }
}

/// The child has no use for the descriptors of its parent, and holding them would hide its end
///
/// # Safety
/// The process must have a single thread.
pub unsafe fn fork(
    parent_descriptors: &[BorrowedFd],
    run_child: impl FnOnce() -> i32,
) -> io::Result<Pid> {
    match unsafe { libc::fork() } {
        -1 => Err(io::Error::last_os_error()),
        0 => {
            for fd in parent_descriptors {
                unsafe { libc::close(fd.as_raw_fd()) };
            }
            let code = run_child();
            unsafe { libc::_exit(code) }
        }
        child => Ok(Pid::from_raw(child).unwrap()),
    }
}

/// Returns only on failure
pub fn execute(path: &CStr, arguments: &[impl AsRef<CStr>]) -> io::Error {
    let mut pointers: Vec<_> = arguments
        .iter()
        .map(|argument| argument.as_ref().as_ptr())
        .collect();
    pointers.push(ptr::null());
    unsafe { libc::execv(path.as_ptr(), pointers.as_ptr()) };
    io::Error::last_os_error()
}

pub fn get_execute_failure_code(error: &io::Error) -> i32 {
    if error.raw_os_error() == Some(libc::ENOENT) {
        127
    } else {
        126
    }
}

pub fn get_exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(126)
}

/// A child that is already gone counts as exited with 126
pub fn try_reap(child: Pid) -> io::Result<Option<ExitStatus>> {
    match waitpid(Some(child), WaitOptions::NOHANG) {
        Ok(None) | Err(Errno::INTR) => Ok(None),
        Ok(Some((_, status))) => Ok(Some(ExitStatus::from_raw(status.as_raw()))),
        Err(Errno::CHILD) => Ok(Some(ExitStatus::from_raw(126 << 8))),
        Err(error) => Err(error.into()),
    }
}

pub fn reap_until(child: Pid, deadline: Instant) -> Option<ExitStatus> {
    loop {
        match try_reap(child) {
            Ok(Some(status)) => return Some(status),
            Err(_) => return None,
            Ok(None) if Instant::now() >= deadline => return None,
            Ok(None) => sleep(Duration::from_millis(20)),
        }
    }
}
