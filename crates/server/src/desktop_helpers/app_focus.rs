//! Brings the windows of a Steam or Lutris game to the front in KWin

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::sleep;
use std::time::{Duration, Instant};
use std::{env, fs, io};

use linux_helpers::process::set_signal_handlers;
use nix::sys::signal::{SigHandler, Signal};
use serde::Deserialize;
use serde_json::Value;
use zbus::blocking::Connection;
use zbus::blocking::connection::Builder;
use zbus::zvariant::DynamicType;

use super::get_arguments;
use crate::focus::{Budget, is_enabled, parse_attempts, parse_timeout};
use crate::lutris;
use crate::tracker::session::{find_processes, has_steam_id};

static IS_CANCELLED: AtomicBool = AtomicBool::new(false);

extern "C" fn cancel(_: libc::c_int) {
    IS_CANCELLED.store(true, Ordering::Relaxed);
}

fn is_cancelled() -> bool {
    IS_CANCELLED.load(Ordering::Relaxed)
}

#[derive(Deserialize)]
struct Observation {
    windows: Vec<String>,
    focused: bool,
    /// KWin has -1 for a window without a surface
    #[serde(default)]
    foreground_pid: Value,
}

struct ResultReceiver(Sender<Observation>);

#[zbus::interface(name = "dev.vibeshine.Focus")]
impl ResultReceiver {
    fn result(&self, result: &str) {
        if let Ok(observation) = serde_json::from_str(result) {
            let _ = self.0.send(observation);
        }
    }
}

/// Every focus attempt is a short-lived script. Even abrupt worker teardown
/// cannot leave a compositor timer that keeps stealing focus.
struct KwinFocus {
    bus: Connection,
    results: Receiver<Observation>,
    timeout: Duration,
}

impl KwinFocus {
    fn connect(timeout: Duration) -> zbus::Result<Self> {
        let (sender, results) = mpsc::channel();
        let bus = Builder::session()?
            .method_timeout(timeout)
            .serve_at("/Focus", ResultReceiver(sender))?
            .build()?;
        Ok(Self {
            bus,
            results,
            timeout,
        })
    }

    fn call(
        &self,
        path: &str,
        interface: &str,
        method: &str,
        arguments: &(impl serde::Serialize + DynamicType),
    ) -> Option<zbus::Message> {
        self.bus
            .call_method(
                Some("org.kde.KWin"),
                path,
                Some(interface),
                method,
                arguments,
            )
            .inspect_err(|error| eprintln!("Managed focus: {error}"))
            .ok()
    }

    fn apply(&self, pids: &[u32], activate: &[String]) -> Option<Observation> {
        if pids.is_empty() || is_cancelled() {
            return None;
        }
        let mut file = tempfile::Builder::new()
            .prefix("vibeshine-focus-")
            .tempfile_in(env::var_os("XDG_RUNTIME_DIR")?)
            .ok()?;
        write!(
            file,
            "var pids={};var activate={};var destination={};\n{}",
            serde_json::to_string(pids).ok()?,
            serde_json::to_string(activate).ok()?,
            serde_json::to_string(self.bus.unique_name()?.as_str()).ok()?,
            include_str!("app_focus.js")
        )
        .ok()?;

        let scripting = ("/Scripting", "org.kde.kwin.Scripting");
        let name = format!("vibeshine-focus-{}", std::process::id());
        let id: i32 = self
            .call(
                scripting.0,
                scripting.1,
                "loadScript",
                &(file.path().to_str()?, &name),
            )?
            .body()
            .deserialize()
            .ok()
            .filter(|id| *id >= 0)?;
        let object = format!("/Scripting/Script{id}");
        let result = self
            .call(&object, "org.kde.kwin.Script", "run", &())
            .and_then(|_| self.wait_for_result());
        self.call(scripting.0, scripting.1, "unloadScript", &(&name,));
        result
    }

    fn wait_for_result(&self) -> Option<Observation> {
        let deadline = Instant::now() + self.timeout.min(Duration::from_millis(500));
        while !is_cancelled() && Instant::now() < deadline {
            if let Ok(result) = self.results.recv_timeout(Duration::from_millis(5)) {
                // The first can be a late one of an earlier script
                return Some(self.results.try_iter().last().unwrap_or(result));
            }
        }
        None
    }
}

fn is_foreground(provider: &str, identity: &str, pid: u32) -> bool {
    match provider {
        "steam" => has_steam_id(pid, identity),
        "executable" => fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|executable| {
            if identity.contains('/') {
                executable == Path::new(identity)
            } else {
                executable.file_name() == Some(identity.as_ref())
            }
        }),
        "lutris" => identity
            .parse::<u64>()
            .ok()
            .filter(|id| id.to_string() == identity)
            .is_some_and(|id| {
                let directory = lutris::get_directory(provider, id);
                find_processes(provider, identity, &directory).contains(&pid)
            }),
        _ => false,
    }
}

/// A read-only query in the selected desktop identity. The dummy candidate cannot activate
/// anything: the script gets no activation list.
fn print_foreground(provider: &str, identity: &str) -> i32 {
    let observed = KwinFocus::connect(Duration::from_millis(250))
        .ok()
        .and_then(|focus| focus.apply(&[1], &[]));
    let is_matching = observed
        .as_ref()
        .and_then(|observed| u32::try_from(observed.foreground_pid.as_u64()?).ok())
        .is_some_and(|pid| pid != 0 && is_foreground(provider, identity, pid));
    let _ = writeln!(io::stdout(), "{}", u8::from(is_matching));
    i32::from(observed.is_none())
}

fn focus_game(provider: &str, id: &str, mut budget: Budget<String>) -> i32 {
    let signals = [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP];
    if set_signal_handlers(&signals, SigHandler::Handler(cancel)).is_err()
        || linux_helpers::process::unblock_signals(&signals).is_err()
    {
        return 1;
    }
    let directory = id
        .parse()
        .map(|id| lutris::get_directory(provider, id))
        .unwrap_or_default();
    if directory.parent().is_none() {
        eprintln!("Managed focus: no installed catalog target for {provider}:{id}");
        return 1;
    }
    let focus = KwinFocus::connect(Duration::from_secs(1)).ok();
    while !is_cancelled() && budget.is_active() {
        if let Some(focus) = &focus {
            let pids = find_processes(provider, id, &directory);
            let mut windows = focus
                .apply(&pids, &[])
                .map_or(Vec::new(), |observed| observed.windows);
            for window in &windows {
                budget.observe(window.clone());
            }
            windows.retain(|window| budget.can_focus(window));
            if !windows.is_empty()
                && focus
                    .apply(&pids, &windows)
                    .is_some_and(|applied| applied.focused)
                && !is_cancelled()
            {
                budget.confirm();
                eprintln!("Managed focus: confirmed {provider}:{id}");
            }
        }
        for _ in 0..10 {
            if !is_cancelled() {
                sleep(Duration::from_millis(100));
            }
        }
    }
    0
}

pub fn run() -> i32 {
    // Discovery is always relative to the session's user, never the machine host's
    unsafe { env::remove_var("VIBESHINE_MACHINE_HOST") };
    let arguments = get_arguments();
    let arguments: Vec<&str> = arguments.iter().skip(1).map(String::as_str).collect();
    match arguments[..] {
        ["--foreground", provider, identity] => print_foreground(provider, identity),
        [
            "--managed",
            provider @ ("steam" | "lutris"),
            id,
            attempts,
            timeout,
            exits,
        ] if id.bytes().all(|digit| digit.is_ascii_digit())
            && id.parse::<u64>().is_ok_and(|id| id != 0) =>
        {
            Budget::new(
                parse_attempts(attempts),
                parse_timeout(timeout),
                is_enabled(exits),
            )
            .map_or(0, |budget| focus_game(provider, id, budget))
        }
        _ => 2,
    }
}
