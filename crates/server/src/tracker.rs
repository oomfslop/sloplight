//! Which processes belong to a launched game. Launchers don't expose this, so the processes that
//! appear after the launch are matched to the game's directories.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::providers::{lexically_normal, weakly_canonical};

#[derive(Clone, Default)]
struct Process {
    parent: u32,
    executable: PathBuf,
    cwd: PathBuf,
    args: Vec<String>,
    /// Identifies the process when its PID is reused, 0 if unknown
    start_time: u64,
}

impl Process {
    fn is_same(&self, other: &Process) -> bool {
        self.start_time == 0 || other.start_time == 0 || self.start_time == other.start_time
    }
}

struct Snapshot {
    /// False if processes disappeared while they were read, so absence doesn't prove an exit
    is_complete: bool,
    processes: BTreeMap<u32, Process>,
}

#[cfg(target_os = "linux")]
mod platform {
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    use super::{Process, Snapshot};

    /// The parent PID and the start time in ticks since boot
    fn read_stat(pid: u32) -> Option<(u32, u64)> {
        let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
        let stat = String::from_utf8_lossy(&stat);
        // The command name can contain spaces and parentheses
        let mut fields = stat.rsplit_once(')')?.1.split_ascii_whitespace();
        let parent = fields.nth(1)?.parse().ok()?;
        let start_time = fields.nth(17)?.parse().ok()?;
        Some((parent, start_time))
    }

    pub fn take_snapshot() -> Option<Snapshot> {
        let user = unsafe { libc::getuid() };
        let mut snapshot = Snapshot {
            is_complete: true,
            processes: BTreeMap::new(),
        };
        for entry in fs::read_dir("/proc").ok()?.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            // Other users' processes can't be games we may stop
            if !entry
                .metadata()
                .is_ok_and(|metadata| metadata.uid() == user)
            {
                continue;
            }
            let Some((parent, start_time)) = read_stat(pid) else {
                snapshot.is_complete = false;
                continue;
            };
            let read_link = |name: &str| fs::read_link(entry.path().join(name)).unwrap_or_default();
            let args = fs::read(entry.path().join("cmdline")).unwrap_or_default();
            snapshot.processes.insert(
                pid,
                Process {
                    parent,
                    executable: read_link("exe"),
                    cwd: read_link("cwd"),
                    args: args
                        .split(|&byte| byte == 0)
                        .filter(|arg| !arg.is_empty())
                        .map(|arg| String::from_utf8_lossy(arg).into_owned())
                        .collect(),
                    start_time,
                },
            );
        }
        Some(snapshot)
    }

    pub struct Watched {
        pid: u32,
        start_time: u64,
    }

    pub fn watch(pid: u32, process: &Process) -> Option<Watched> {
        Some(Watched {
            pid,
            start_time: process.start_time,
        })
    }

    impl Watched {
        pub fn is_running(&self) -> bool {
            read_stat(self.pid).is_some_and(|(_, start_time)| start_time == self.start_time)
        }

        pub fn stop(&self, force: bool) -> bool {
            let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
            unsafe { libc::kill(self.pid as i32, signal) == 0 }
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::OwnedHandle;
    use std::path::PathBuf;

    use windows::Win32::Foundation::{FILETIME, LPARAM, WAIT_TIMEOUT, WPARAM};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess,
        WaitForSingleObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
    };
    use windows::core::PWSTR;

    use super::{Process, Snapshot};
    use crate::lossless::enum_windows;
    use crate::win::{borrow, own};

    fn get_start_time(process: &OwnedHandle) -> Option<u64> {
        let [mut creation, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
        unsafe {
            GetProcessTimes(
                borrow(process),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        }
        .ok()?;
        Some(u64::from(creation.dwHighDateTime) << 32 | u64::from(creation.dwLowDateTime))
    }

    fn get_image_path(process: &OwnedHandle) -> Option<PathBuf> {
        let mut image = vec![0; 32768];
        let mut size = image.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                borrow(process),
                PROCESS_NAME_WIN32,
                PWSTR(image.as_mut_ptr()),
                &mut size,
            )
        }
        .ok()?;
        Some(OsString::from_wide(&image[..size as usize]).into())
    }

    pub fn take_snapshot() -> Option<Snapshot> {
        let snapshot = own(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?);
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        unsafe { Process32FirstW(borrow(&snapshot), &mut entry) }.ok()?;
        let mut processes = BTreeMap::new();
        loop {
            let pid = entry.th32ProcessID;
            if pid != 0 {
                let length = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
                // A process we can't open still counts, or it would look new once we can
                let mut process = Process {
                    parent: entry.th32ParentProcessID,
                    executable: OsString::from_wide(&entry.szExeFile[..length]).into(),
                    ..Default::default()
                };
                if let Ok(handle) =
                    unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.map(own)
                {
                    if let Some(image) = get_image_path(&handle) {
                        process.executable = image;
                    }
                    process.start_time = get_start_time(&handle).unwrap_or(0);
                }
                processes.insert(pid, process);
            }
            if unsafe { Process32NextW(borrow(&snapshot), &mut entry) }.is_err() {
                break;
            }
        }
        Some(Snapshot {
            is_complete: true,
            processes,
        })
    }

    /// The handle keeps the PID from being reused
    pub struct Watched {
        pid: u32,
        handle: OwnedHandle,
    }

    pub fn watch(pid: u32, process: &Process) -> Option<Watched> {
        let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
        let handle = own(unsafe { OpenProcess(access, false, pid) }.ok()?);
        (get_start_time(&handle)? == process.start_time).then_some(Watched { pid, handle })
    }

    impl Watched {
        pub fn is_running(&self) -> bool {
            unsafe { WaitForSingleObject(borrow(&self.handle), 0) == WAIT_TIMEOUT }
        }

        pub fn stop(&self, force: bool) -> bool {
            let mut has_window = false;
            if !force {
                enum_windows(|window| {
                    let mut owner = 0;
                    unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) };
                    if owner == self.pid {
                        has_window = true;
                        let _ =
                            unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
                    }
                    true
                });
            }
            has_window
                || unsafe { OpenProcess(PROCESS_TERMINATE, false, self.pid) }
                    .map(own)
                    .is_ok_and(|process| unsafe { TerminateProcess(borrow(&process), 1) }.is_ok())
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod platform {
    use std::collections::BTreeMap;

    use super::{Process, Snapshot};

    pub fn take_snapshot() -> Option<Snapshot> {
        Some(Snapshot {
            is_complete: true,
            processes: BTreeMap::new(),
        })
    }

    pub struct Watched;

    pub fn watch(_pid: u32, _process: &Process) -> Option<Watched> {
        None
    }

    impl Watched {
        pub fn is_running(&self) -> bool {
            false
        }

        pub fn stop(&self, _force: bool) -> bool {
            false
        }
    }
}

use platform::{Watched, take_snapshot, watch};

/// For comparison only: lowercase on Windows
fn normalize(path: &Path) -> PathBuf {
    let path = lexically_normal(path);
    if cfg!(windows) {
        path.to_string_lossy().to_lowercase().into()
    } else {
        path
    }
}

fn resolve(path: &Path) -> PathBuf {
    normalize(&weakly_canonical(path).unwrap_or_else(|| path.into()))
}

pub fn is_path_within(path: &Path, directory: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !directory.as_os_str().is_empty()
        && resolve(path).starts_with(resolve(directory))
}

fn is_steam(process: &Process) -> bool {
    [
        Some(process.executable.as_path()),
        process.args.first().map(Path::new),
    ]
    .into_iter()
    .flatten()
    .filter_map(Path::file_name)
    .any(|name| {
        matches!(
            name.to_string_lossy().to_ascii_lowercase().as_str(),
            "steam"
                | "steam.exe"
                | "steamwebhelper"
                | "steamwebhelper.exe"
                | "steamservice"
                | "steamservice.exe"
                | "steam-runtime"
                | "steam-runtime-sniper"
                | "steam-launch-wrapper"
        )
    })
}

/// Whether the process runs from, in, or with a path in one of the resolved directories
fn is_from_directories(process: &Process, directories: &[PathBuf]) -> bool {
    // The system reports absolute, resolved paths, so they need no file system access per process
    let reported = [&process.executable, &process.cwd]
        .into_iter()
        .filter(|path| path.is_absolute())
        .map(|path| normalize(path));
    // Wine and Proton get the game as an argument
    let arguments = process
        .args
        .iter()
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .map(resolve);
    reported
        .chain(arguments)
        .any(|path| directories.iter().any(|dir| path.starts_with(dir)))
}

/// The new processes in the directories and their new children, without Steam's own
fn find_game_processes(
    baseline: &BTreeMap<u32, Process>,
    current: &BTreeMap<u32, Process>,
    directories: &[PathBuf],
) -> HashSet<u32> {
    // A PID in the baseline is never attributed to this launch, even if it was reused
    let fresh: Vec<(u32, &Process)> = current
        .iter()
        .filter(|(pid, process)| !baseline.contains_key(pid) && !is_steam(process))
        .map(|(&pid, process)| (pid, process))
        .collect();
    let mut selected: HashSet<u32> = fresh
        .iter()
        .filter(|(_, process)| is_from_directories(process, directories))
        .map(|&(pid, _)| pid)
        .collect();
    // Launchers, wineserver and renderers outside the directories belong to the game too
    loop {
        let children: Vec<u32> = fresh
            .iter()
            .filter(|(pid, process)| !selected.contains(pid) && selected.contains(&process.parent))
            .map(|&(pid, _)| pid)
            .collect();
        if children.is_empty() {
            return selected;
        }
        selected.extend(children);
    }
}

#[derive(Default)]
pub struct Stopped {
    pub terminate_sent: usize,
    pub kill_sent: usize,
    pub skipped: usize,
    pub is_complete: bool,
}

/// Stops the processes, children before their parents
fn stop_processes(processes: &BTreeMap<u32, Process>, grace: Duration) -> Stopped {
    let get_depth = |pid: u32| {
        let mut visited = HashSet::new();
        let mut current = pid;
        while visited.insert(current)
            && let Some(process) = processes.get(&current)
            && processes.contains_key(&process.parent)
        {
            current = process.parent;
        }
        visited.len()
    };
    let mut order: Vec<u32> = processes.keys().copied().collect();
    order.sort_by_cached_key(|&pid| Reverse((get_depth(pid), pid)));

    let signalled: Vec<Watched> = order
        .iter()
        .filter_map(|&pid| watch(pid, &processes[&pid]))
        .filter(|process| process.is_running() && process.stop(false))
        .collect();
    let is_any_running = || signalled.iter().any(Watched::is_running);
    let deadline = Instant::now() + grace;
    while is_any_running() && Instant::now() < deadline {
        sleep(Duration::from_millis(25));
    }
    let kill_sent = signalled
        .iter()
        .filter(|process| process.is_running() && process.stop(true))
        .count();
    Stopped {
        terminate_sent: signalled.len(),
        kill_sent,
        skipped: processes.len() - signalled.len(),
        is_complete: !is_any_running(),
    }
}

#[derive(PartialEq)]
pub enum Outcome {
    Associated,
    Missing,
    /// The processes couldn't be read
    Unavailable,
}

#[derive(Default)]
pub struct Tracker {
    /// None until started
    baseline: Option<BTreeMap<u32, Process>>,
    directories: Vec<PathBuf>,
    processes: BTreeMap<u32, Process>,
    watched: BTreeMap<u32, Watched>,
}

impl Tracker {
    /// Must run right before the launch. Adopting existing processes also tracks those that
    /// already run.
    pub fn start(directories: &[impl AsRef<str>], adopts_existing: bool) -> Option<Tracker> {
        let baseline = take_snapshot()?.processes;
        Some(Tracker {
            baseline: Some(if adopts_existing {
                BTreeMap::new()
            } else {
                baseline
            }),
            directories: directories
                .iter()
                .filter(|dir| !dir.as_ref().is_empty())
                .map(|dir| resolve(Path::new(dir.as_ref())))
                .collect(),
            ..Default::default()
        })
    }

    pub fn get_pids(&self) -> Vec<u32> {
        self.processes.keys().copied().collect()
    }

    pub fn update(&mut self) -> Outcome {
        let Some(baseline) = &self.baseline else {
            return Outcome::Missing;
        };
        if self.directories.is_empty() {
            return Outcome::Unavailable;
        }
        let Some(current) = take_snapshot() else {
            return Outcome::Unavailable;
        };
        let selected = find_game_processes(baseline, &current.processes, &self.directories);
        if selected.is_empty() {
            let is_retained = self.processes.iter().any(|(pid, process)| {
                current
                    .processes
                    .get(pid)
                    .is_some_and(|current| process.is_same(current))
            });
            if !self.processes.is_empty() && (is_retained || !current.is_complete) {
                return Outcome::Associated;
            }
            self.processes.clear();
            self.watched.clear();
            return Outcome::Missing;
        }
        let had_processes = !self.processes.is_empty();
        for (pid, process) in &current.processes {
            // The original game binary can be a short-lived launcher whose renderer appears later
            let is_child = had_processes
                && !self.processes.contains_key(pid)
                && self.processes.contains_key(&process.parent)
                && !is_steam(process);
            let is_reused = self
                .processes
                .get(pid)
                .is_some_and(|known| !known.is_same(process));
            if is_child
                || (selected.contains(pid) && (is_reused || !self.processes.contains_key(pid)))
            {
                self.processes.insert(*pid, process.clone());
                self.watched.remove(pid);
            }
        }
        for (&pid, process) in &self.processes {
            if !self.watched.contains_key(&pid)
                && let Some(watched) = watch(pid, process)
            {
                self.watched.insert(pid, watched);
            }
        }
        Outcome::Associated
    }

    /// Without a snapshot. Processes that can't be watched count as running.
    pub fn is_running(&self) -> bool {
        !self.processes.is_empty()
            && (self.watched.len() != self.processes.len()
                || self.watched.values().any(Watched::is_running))
    }

    /// None if no process is tracked
    pub fn stop(&self, grace: Duration) -> Option<Stopped> {
        (!self.processes.is_empty()).then(|| stop_processes(&self.processes, grace))
    }
}

#[cfg(target_os = "linux")]
mod session {
    //! For the helpers that run in the desktop session

    use std::ffi::{c_char, c_void};
    use std::fs::File;
    use std::io::{BufRead, BufReader, Read};

    use serde_json::{Value, json};

    use super::*;
    use crate::desktop_helpers::{WriteBytes, to_str};
    use crate::http::RawStr;

    /// The process's environment, bounded
    fn read_environment(pid: u32) -> Vec<u8> {
        let mut environment = Vec::new();
        if let Ok(file) = File::open(format!("/proc/{pid}/environ")) {
            let _ = file.take(128 * 1024).read_to_end(&mut environment);
        }
        environment
    }

    fn has_steam_id(pid: u32, id: &str) -> bool {
        File::open(format!("/proc/{pid}/environ")).is_ok_and(|file| {
            BufReader::new(file)
                .split(0)
                .take(8192)
                .map_while(Result::ok)
                .any(|entry| {
                    [&b"SteamAppId="[..], b"SteamGameId="]
                        .iter()
                        .any(|name| entry.strip_prefix(*name) == Some(id.as_bytes()))
                })
        })
    }

    /// The PIDs of an installed Steam or Lutris game, 4 bytes each
    #[unsafe(no_mangle)]
    unsafe extern "C" fn rust_games_find_processes(
        provider: *const c_char,
        id: *const c_char,
        directory: *const c_char,
        context: *mut c_void,
        write: WriteBytes,
    ) {
        let (provider, id) = (to_str(provider), to_str(id));
        let directory = to_str(directory);
        let directory = Path::new(&*directory);
        if directory.parent().is_none() {
            return;
        }
        for (pid, process) in take_snapshot().map_or(BTreeMap::new(), |s| s.processes) {
            let belongs = !is_steam(&process)
                && match &*provider {
                    // Proton wrappers run outside the install directory
                    "steam" => has_steam_id(pid, &id),
                    "lutris" => {
                        is_path_within(&process.executable, directory)
                            || is_path_within(&process.cwd, directory)
                    }
                    _ => false,
                };
            if belongs {
                let pid = pid.to_ne_bytes();
                unsafe { write(context, pid.as_ptr(), pid.len()) };
            }
        }
    }

    fn get_steam_app_id(pid: u32) -> u32 {
        read_environment(pid)
            .split_inclusive(|&byte| byte == 0)
            .find_map(|entry| entry.strip_prefix(b"SteamAppId=")?.strip_suffix(&[0]))
            .and_then(|id| std::str::from_utf8(id).ok()?.parse().ok())
            .unwrap_or(0)
    }

    fn get_boot_ticks() -> Option<u64> {
        let ticks = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
        let mut boot: libc::timespec = unsafe { std::mem::zeroed() };
        if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut boot) } != 0 {
            return None;
        }
        Some(boot.tv_sec as u64 * ticks + boot.tv_nsec as u64 * ticks / 1_000_000_000)
    }

    /// Writes the processes before Big Picture starts, nothing if they can't be told apart later
    #[unsafe(no_mangle)]
    unsafe extern "C" fn rust_games_save_big_picture_baseline(
        context: *mut c_void,
        write: WriteBytes,
    ) {
        let started = get_boot_ticks();
        let Some(snapshot) = take_snapshot().filter(|s| started.is_some() || s.is_complete) else {
            return;
        };
        let pids: Vec<Value> = snapshot
            .processes
            .keys()
            .map(|&pid| json!([pid, get_steam_app_id(pid)]))
            .collect();
        let baseline = json!({
            "version": 2,
            "started_after_ticks": started.unwrap_or(0),
            "pids": pids,
        })
        .to_string();
        unsafe { write(context, baseline.as_ptr(), baseline.len()) };
    }

    #[repr(C)]
    pub struct RawStopped {
        terminate_sent: usize,
        kill_sent: usize,
        skipped: usize,
        is_complete: bool,
    }

    /// Stops the games started since the baseline. False if it's invalid.
    #[unsafe(no_mangle)]
    unsafe extern "C" fn rust_games_stop_big_picture(
        baseline: RawStr,
        result: *mut RawStopped,
    ) -> bool {
        let Some((started_after, pids)) =
            serde_json::from_slice::<Value>(unsafe { baseline.as_bytes() })
                .ok()
                .and_then(|baseline| {
                    let started_after = match baseline["version"].as_u64()? {
                        1 => 0,
                        2 => baseline["started_after_ticks"].as_u64()?,
                        _ => return None,
                    };
                    let pids = baseline["pids"]
                        .as_array()?
                        .iter()
                        .map(|entry| Some((entry[0].as_u64()?, entry[1].as_u64()?)))
                        .collect::<Option<BTreeMap<u64, u64>>>()?;
                    Some((started_after, pids))
                })
        else {
            return false;
        };
        let mut games = take_snapshot().map_or(BTreeMap::new(), |s| s.processes);
        // A game that predates Big Picture owns its later children too. Untagged processes are
        // never selected, including shared runtimes.
        games.retain(|&pid, process| {
            !pids.contains_key(&pid.into())
                && process.start_time > started_after
                && !is_steam(process)
                && match u64::from(get_steam_app_id(pid)) {
                    0 => false,
                    app => !pids.values().any(|&existing| existing == app),
                }
        });
        let stopped = stop_processes(&games, Duration::from_secs(5));
        unsafe {
            *result = RawStopped {
                terminate_sent: stopped.terminate_sent,
                kill_sent: stopped.kill_sent,
                skipped: stopped.skipped,
                is_complete: stopped.is_complete,
            };
        }
        true
    }
}
