#![cfg(target_os = "linux")]

use std::fs::File;
use std::io::{BufRead, BufReader, PipeWriter, Read};
use std::os::fd::AsRawFd;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

struct Supervisor {
    process: Child,
    watchdog: PipeWriter,
    output: BufReader<ChildStdout>,
}

fn start(script: &str) -> Supervisor {
    let (input, watchdog) = std::io::pipe().unwrap();
    let mut process = Command::new(env!("CARGO_BIN_EXE_vibeshine-app-supervisor"))
        .args(["--", "/bin/sh", "-c", script])
        .stdin(input)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let output = BufReader::new(process.stdout.take().unwrap());
    Supervisor {
        process,
        watchdog,
        output,
    }
}

fn is_running(pid: &str) -> bool {
    File::open(format!("/proc/{}/stat", pid.trim())).is_ok()
}

#[test]
fn an_application_gets_nothing_of_the_supervisor() {
    let secret = File::open("/dev/null").unwrap();
    // SAFETY: only clears close-on-exec of an open descriptor
    unsafe { libc::fcntl(secret.as_raw_fd(), libc::F_SETFD, 0) };
    let mut supervisor = start(
        "readlink /proc/$$/fd/0; ls /proc/$$/fd | wc -w; grep -E 'NoNewPrivs|CapEff|CapPrm' /proc/$$/status; exit 7",
    );
    let mut output = String::new();
    supervisor.output.read_to_string(&mut output).unwrap();
    assert_eq!(
        output.split_whitespace().collect::<Vec<_>>(),
        [
            "/dev/null",
            "3",
            "CapPrm:",
            "0000000000000000",
            "CapEff:",
            "0000000000000000",
            "NoNewPrivs:",
            "1"
        ]
    );
    assert_eq!(supervisor.process.wait().unwrap().code(), Some(7));
}

#[test]
fn a_stubborn_application_ends_with_its_broker() {
    let script = "trap '' TERM; (trap '' TERM; echo $$; while :; do sleep 1; done) & wait";
    let mut by_watchdog = start(script);
    let mut by_signal = start(script);
    let mut pids = [String::new(), String::new()];
    by_watchdog.output.read_line(&mut pids[0]).unwrap();
    by_signal.output.read_line(&mut pids[1]).unwrap();
    assert!(pids.iter().all(|pid| is_running(pid)));
    let started = Instant::now();
    drop(by_watchdog.watchdog);
    // SAFETY: the process isn't reaped yet
    unsafe { libc::kill(by_signal.process.id() as i32, libc::SIGTERM) };
    for mut process in [by_watchdog.process, by_signal.process] {
        assert_eq!(process.wait().unwrap().code(), Some(128 + libc::SIGTERM));
    }
    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(!pids.iter().any(|pid| is_running(pid)));
}

#[test]
fn nothing_starts_without_a_broker() {
    let (input, watchdog) = std::io::pipe().unwrap();
    drop(watchdog);
    let output = Command::new(env!("CARGO_BIN_EXE_vibeshine-app-supervisor"))
        .args(["--", "/bin/echo", "started"])
        .stdin(input)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(128 + libc::SIGTERM));
    assert!(output.stdout.is_empty());
}
