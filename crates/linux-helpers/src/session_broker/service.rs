//! Runs a program in a transient unit of the session's service manager, for as long as the worker
//! lives

use std::ffi::{CStr, CString};
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use nix::sys::signal::SigHandler;
use rustix::io::Errno;
use rustix::pipe::{PipeFlags, pipe_with};
use rustix::process::{Pid, Signal, kill_process};
use rustix::stdio::{dup2_stderr, dup2_stdin, dup2_stdout};

use super::identity::{SessionIdentity, parse_number};
use super::reset_termination_handlers;
use super::set_termination_handlers;
use crate::process::{
    execute, fork, get_execute_failure_code, get_exit_code, print_error, reap_until, try_reap,
};

static TERMINATION_SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn request_stop(signal: i32) {
    let _ = TERMINATION_SIGNAL.compare_exchange(0, signal, Ordering::Relaxed, Ordering::Relaxed);
}

fn signal_child(child: Pid, signal: rustix::process::Signal) -> bool {
    matches!(kill_process(child, signal), Ok(()) | Err(Errno::SRCH))
}

fn terminate_and_reap(child: Pid, signal: Signal, grace: Duration) -> Option<ExitStatus> {
    if !signal_child(child, signal) {
        return None;
    }
    if let Some(status) = reap_until(child, Instant::now() + grace) {
        return Some(status);
    }
    if !signal_child(child, Signal::KILL) {
        return None;
    }
    reap_until(child, Instant::now() + Duration::from_millis(250))
}

/// The exit code and captured output of systemctl for the user's manager, None if it doesn't
/// finish in time or prints more than 4095 bytes
fn run_systemctl(command: &[&CStr], captures_output: bool) -> Option<(i32, Vec<u8>)> {
    let (output, child_output) = pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).ok()?;
    let arguments = [&[c"systemctl", c"--user", c"--quiet"], command].concat();
    let run_child = || {
        let set_up = || -> io::Result<()> {
            reset_termination_handlers()?;
            let null = OpenOptions::new().write(true).open("/dev/null")?;
            if captures_output {
                dup2_stdout(&child_output)?;
            } else {
                dup2_stdout(&null)?;
            }
            Ok(dup2_stderr(&null)?)
        };
        match set_up() {
            Ok(()) => get_execute_failure_code(&execute(c"/usr/bin/systemctl", &arguments)),
            Err(_) => 126,
        }
    };
    // SAFETY: the broker has one thread
    let child = unsafe { fork(&[output.as_fd()], run_child) }.ok()?;
    drop(child_output);
    let Some(status) = reap_until(child, Instant::now() + Duration::from_millis(250)) else {
        terminate_and_reap(child, Signal::KILL, Duration::from_millis(250));
        return None;
    };
    let mut content = Vec::new();
    // Something the program left behind may still hold the pipe, reading ends with WouldBlock
    let _ = std::fs::File::from(output)
        .take(4096)
        .read_to_end(&mut content);
    (content.len() < 4096).then(|| (get_exit_code(status), content))
}

fn is_cgroup_path_safe(path: &[u8]) -> bool {
    path.len() < libc::PATH_MAX as usize / 2
        && path.strip_prefix(b"/").is_some_and(|components| {
            components.split(|byte| *byte == b'/').all(|component| {
                !matches!(component, b"" | b"." | b"..")
                    && component
                        .iter()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_-.@:\\".contains(byte))
            })
        })
}

fn is_cgroup_unpopulated(cgroup_root: &str, control_group: &str) -> bool {
    if !is_cgroup_path_safe(control_group.as_bytes()) {
        return false;
    }
    let mut events = String::new();
    let is_read = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(format!("{cgroup_root}{control_group}/cgroup.events"))
        .and_then(|file| file.take(4096).read_to_string(&mut events))
        .is_ok();
    let mut populated = events.lines().filter(|line| line.starts_with("populated "));
    is_read
        && events.len() < 4096
        && populated.next() == Some("populated 0")
        && populated.next().is_none()
}

fn is_state_quiescent(state: &[u8], cgroup_root: &str) -> bool {
    let Ok(state) = str::from_utf8(state) else {
        return false;
    };
    let (mut load_state, mut main_pid, mut control_group) = (None, None, None);
    for line in state.lines().filter(|line| !line.is_empty()) {
        let Some((name, value)) = line.split_once('=') else {
            return false;
        };
        let field = match name {
            "LoadState" => &mut load_state,
            "MainPID" => &mut main_pid,
            "ControlGroup" => &mut control_group,
            _ => return false,
        };
        if field.replace(value).is_some() {
            return false;
        }
    }
    let (Some(load_state), Some(main_pid), Some(control_group)) =
        (load_state, main_pid, control_group)
    else {
        return false;
    };
    parse_number(main_pid.as_bytes(), 0, 0).is_some()
        && match load_state {
            "not-found" => control_group.is_empty(),
            "loaded" => is_cgroup_unpopulated(cgroup_root, control_group),
            _ => false,
        }
}

fn is_service_quiescent(unit: &CStr) -> bool {
    let show = [
        c"show",
        c"--property=LoadState",
        c"--property=MainPID",
        c"--property=ControlGroup",
        unit,
    ];
    if let Some((0, state)) = run_systemctl(&show, true) {
        return is_state_quiescent(&state, "/sys/fs/cgroup");
    }
    // A collected transient unit has no object left for Show().  systemctl's exact-unit status 4
    // is its explicit "unknown/not found" proof.
    run_systemctl(&[c"is-active", unit], false).is_some_and(|(code, _)| code == 4)
}

fn stop_service(unit: &CStr) -> bool {
    let stop = [c"--no-block", c"stop", unit];
    run_systemctl(&stop, false);
    let mut clean_checks = 0;
    for attempt in 0..100 {
        if attempt > 0 {
            sleep(Duration::from_millis(50));
        }
        if is_service_quiescent(unit) {
            clean_checks += 1;
            if clean_checks == 10 {
                return true;
            }
        } else {
            clean_checks = 0;
            // Registration may have completed after an earlier not-found proof. Re-issue the
            // exact stop whenever the unit reappears.
            run_systemctl(&stop, false);
        }
    }
    false
}

fn start_runner(
    runner_watchdog: BorrowedFd,
    watchdog: BorrowedFd,
    arguments: &[CString],
) -> io::Result<Pid> {
    let run_child = || {
        if dup2_stdin(runner_watchdog).is_err() || reset_termination_handlers().is_err() {
            return 126;
        }
        get_execute_failure_code(&execute(c"/usr/bin/systemd-run", arguments))
    };
    // SAFETY: the broker has one thread
    unsafe { fork(&[watchdog], run_child) }
}

fn supervise(unit: &CStr, arguments: &[CString]) -> i32 {
    let handler = SigHandler::Handler(request_stop);
    if set_termination_handlers(handler).is_err() {
        return 126;
    }
    let get_signal = || match TERMINATION_SIGNAL.load(Ordering::Relaxed) {
        0 => None,
        signal => Some(signal),
    };
    if let Some(signal) = get_signal() {
        return 128 + signal;
    }
    let Ok((runner_watchdog, watchdog)) = pipe_with(PipeFlags::CLOEXEC) else {
        return 126;
    };
    let Ok(runner) = start_runner(runner_watchdog.as_fd(), watchdog.as_fd(), arguments) else {
        drop(watchdog);
        stop_service(unit);
        return 126;
    };
    drop(runner_watchdog);

    let mut status = None;
    let mut has_worker_error = false;
    while get_signal().is_none() && status.is_none() && !has_worker_error {
        match try_reap(runner) {
            Ok(Some(exited)) => status = Some(exited),
            Ok(None) => sleep(Duration::from_millis(20)),
            Err(_) => has_worker_error = true,
        }
    }

    // Only this worker ever held the write end.  Closing it requests in-unit cancellation even if
    // the transient-unit control path is unavailable.
    drop(watchdog);

    if status.is_none() {
        // This first stop may race registration.  It is only an acceleration: the authoritative
        // proof is repeated after the runner can no longer create the exact generated unit.
        stop_service(unit);
        status = terminate_and_reap(runner, Signal::TERM, Duration::from_millis(500));
    }
    let is_stopped = status.is_some() && stop_service(unit);
    let Some(status) = status.filter(|_| is_stopped && !has_worker_error) else {
        print_error(
            format!(
                "vibeshine-session-broker: user service {} cleanup failed (runner={}, unit={}, worker={})\n",
                unit.to_string_lossy(),
                if status.is_some() { "exited" } else { "running" },
                if is_stopped { "stopped" } else { "not-stopped" },
                if has_worker_error { "error" } else { "ok" },
            )
            .as_bytes(),
        );
        return 126;
    };
    get_signal().map_or_else(|| get_exit_code(status), |signal| 128 + signal)
}

/// Runs until the program exits, and stops it when the worker has to
pub fn run_service(
    identity: &SessionIdentity,
    command: &[CString],
    directory: &CStr,
    has_wayland_hdr: bool,
) -> i32 {
    let to_text = |text: String| CString::new(text).unwrap();
    let unit = to_text(format!(
        "vibeshine-app-{}-{}.service",
        identity.generation,
        std::process::id()
    ));
    let mut arguments: Vec<CString> = [
        c"systemd-run",
        c"--user",
        c"--quiet",
        c"--wait",
        c"--pipe",
        c"--collect",
        c"--service-type=exec",
        c"--expand-environment=no",
        c"--property=ExitType=main",
        c"--property=KillMode=control-group",
        c"--property=TimeoutStopSec=5s",
        c"--property=Restart=no",
        c"--property=RemainAfterExit=no",
    ]
    .map(CString::from)
    .into();
    if identity.is_hyprland() {
        // systemd applies UnsetEnvironment= after --setenv; keep the bound display.
        let unset = if identity.x_display.is_empty() {
            c"--property=UnsetEnvironment=DISPLAY XAUTHORITY"
        } else {
            c"--property=UnsetEnvironment=XAUTHORITY"
        };
        arguments.push(unset.into());
    }
    arguments.extend([c"--unit".into(), unit.clone()]);
    let mut set_environment = |name: &str, value: &[&[u8]]| {
        let variable = [name.as_bytes(), b"=", &value.concat()].concat();
        arguments.extend([c"--setenv".into(), CString::new(variable).unwrap()]);
    };
    let (home, user) = (identity.home.to_bytes(), identity.user.to_bytes());
    let runtime = identity.runtime.to_bytes();
    set_environment("HOME", &[home]);
    set_environment("USER", &[user]);
    set_environment("LOGNAME", &[user]);
    set_environment("PATH", &[super::PATH]);
    set_environment("XDG_RUNTIME_DIR", &[runtime]);
    set_environment("XDG_CONFIG_HOME", &[home, b"/.config"]);
    set_environment("XDG_DATA_HOME", &[home, b"/.local/share"]);
    set_environment("PIPEWIRE_RUNTIME_DIR", &[runtime]);
    set_environment(
        "DBUS_SESSION_BUS_ADDRESS",
        &[b"unix:path=", runtime, b"/bus"],
    );
    set_environment("XDG_SESSION_TYPE", &[b"wayland"]);
    set_environment("WAYLAND_DISPLAY", &[identity.wayland_display.to_bytes()]);
    if has_wayland_hdr {
        // This is a fixed broker policy, never a caller-selected environment value.  The regular
        // APP path remains a clean desktop-session launch.
        set_environment("ENABLE_HDR_WSI", &[b"1"]);
    }
    for (name, value) in [
        ("DISPLAY", &identity.x_display),
        ("XAUTHORITY", &identity.xauthority),
    ] {
        if !value.is_empty() {
            set_environment(name, &[value.to_bytes()]);
        }
    }
    if !directory.is_empty() {
        arguments.extend([c"--working-directory".into(), directory.into()]);
    }
    arguments.extend(
        [
            c"--",
            c"/usr/libexec/vibeshine/vibeshine-app-supervisor",
            c"--",
        ]
        .map(CString::from),
    );
    arguments.extend_from_slice(command);
    supervise(&unit, &arguments)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_unit_is_stopped_only_when_nothing_of_it_runs() {
        let root = tempfile::tempdir().unwrap();
        let cgroup = root.path().join("test.service");
        std::fs::create_dir(&cgroup).unwrap();
        let is_quiescent =
            |state: &str| is_state_quiescent(state.as_bytes(), root.path().to_str().unwrap());
        assert!(is_quiescent(
            "LoadState=not-found\nMainPID=0\nControlGroup=\n"
        ));
        assert!(!is_quiescent(
            "LoadState=not-found\nMainPID=1\nControlGroup=\n"
        ));
        assert!(!is_quiescent("LoadState=not-found\nMainPID=0\n"));
        assert!(!is_quiescent(
            "LoadState=loaded\nMainPID=0\nControlGroup=\n"
        ));
        let loaded = "LoadState=loaded\nMainPID=0\nControlGroup=/test.service\n";
        assert!(!is_quiescent(loaded));
        for (events, expected) in [
            ("populated 0\nfrozen 0\n", true),
            ("populated 1\nfrozen 0\n", false),
            ("populated 0\npopulated 1\n", false),
            ("frozen 0\n", false),
        ] {
            std::fs::write(cgroup.join("cgroup.events"), events).unwrap();
            assert_eq!(is_quiescent(loaded), expected);
            assert!(!is_quiescent(
                "LoadState=loaded\nMainPID=0\nControlGroup=/../test.service\n"
            ));
        }
    }
}
