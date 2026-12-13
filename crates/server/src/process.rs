use std::ffi::{c_int, c_void};
use std::mem;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::sleep;
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};
use serde::Deserialize;
use serde_json::Value;

use crate::WriteBytes;
use crate::apps::{PrepCmd, get_string, write_string};
use crate::http::RawStr;
#[cfg(windows)]
use crate::lossless;

/// Called with the stream lifecycle lock held. A child is a bp::child the platform made.
#[repr(C)]
pub struct Platform {
    find_working_directory:
        unsafe extern "C" fn(cmd: RawStr, context: *mut c_void, write: WriteBytes) -> bool,
    /// Returns the child also when it couldn't start: then error is 1 for a denied permission, else 2
    spawn: unsafe extern "C" fn(
        cmd: RawStr,
        working_dir: RawStr,
        elevated: bool,
        app: bool,
        error: *mut c_int,
        context: *mut c_void,
        write_error: WriteBytes,
    ) -> *mut c_void,
    wait: unsafe extern "C" fn(
        child: *mut c_void,
        exit_code: *mut c_int,
        context: *mut c_void,
        write_error: WriteBytes,
    ) -> bool,
    running: unsafe extern "C" fn(child: *mut c_void) -> bool,
    native_exit_code: unsafe extern "C" fn(child: *mut c_void) -> i64,
    /// 0 for a child that didn't start
    pid: unsafe extern "C" fn(child: *mut c_void) -> u32,
    release: unsafe extern "C" fn(child: *mut c_void, detach: bool),
    group_running: unsafe extern "C" fn() -> bool,
    request_group_exit: unsafe extern "C" fn() -> bool,
    terminate_group: unsafe extern "C" fn(),
    reset_group: unsafe extern "C" fn(keep_processes: bool),
    begin_tracking: unsafe extern "C" fn(
        launcher: bool,
        dirs: *const RawStr,
        count: usize,
        adopt_existing: bool,
    ) -> bool,
    /// One of ASSOCIATED, 1 and UNAVAILABLE
    finish_tracking: unsafe extern "C" fn(launcher: bool, processes: *mut usize) -> c_int,
    tracked_alive: unsafe extern "C" fn(launcher: bool) -> bool,
    clear_tracking: unsafe extern "C" fn(launcher: bool),
    /// False if no game process is tracked
    stop_tracked: unsafe extern "C" fn(grace_ms: u64, result: *mut StopResult) -> bool,
    path_is_within: unsafe extern "C" fn(path: RawStr, directory: RawStr) -> bool,
    shows_windows: unsafe extern "C" fn(directory: RawStr) -> bool,
    start_focus: unsafe extern "C" fn(kind: RawStr, id: RawStr, dirs: *const RawStr, count: usize),
    shutdown_requested: unsafe extern "C" fn() -> bool,
}

const ASSOCIATED: c_int = 0;
const UNAVAILABLE: c_int = 2;

pub const RUNNING: c_int = 0;
pub const ENDED: c_int = 1;
pub const STOPPED: c_int = 2;

#[repr(C)]
#[derive(Default)]
pub struct StopResult {
    terminate_sent: usize,
    kill_sent: usize,
    skipped: usize,
    complete: bool,
}

#[repr(C)]
pub struct State {
    placebo: bool,
    tracked: bool,
    pid: u32,
}

static PLATFORM: OnceLock<Platform> = OnceLock::new();

fn platform() -> &'static Platform {
    PLATFORM.get().expect("rust_process_init was not called")
}

pub fn init(platform: Platform) {
    let _ = PLATFORM.set(platform);
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct App {
    name: String,
    cmd: String,
    working_dir: String,
    elevated: bool,
    auto_detach: bool,
    wait_all: bool,
    exit_timeout: i64,
    prep_cmds: Vec<PrepCmd>,
    detached: Vec<String>,
    game_paths: Vec<String>,
    steam_id: String,
    steam_install_dir: String,
    lutris_id: String,
    lutris_directory: String,
    /// Lossless Scaling's options, null without it
    lossless: Value,
}

struct Child(*mut c_void);

unsafe impl Send for Child {}

impl Child {
    /// The error comes with whether the permission was denied
    fn spawn(
        cmd: &str,
        working_dir: &str,
        elevated: bool,
        app: bool,
    ) -> (Child, Option<(String, bool)>) {
        let mut error = 0;
        let mut message = String::new();
        let child = unsafe {
            (platform().spawn)(
                cmd.into(),
                working_dir.into(),
                elevated,
                app,
                &mut error,
                (&raw mut message).cast(),
                write_string,
            )
        };
        (Child(child), (error != 0).then_some((message, error == 1)))
    }

    fn wait(&self) -> Result<c_int, String> {
        let mut code = 0;
        let mut message = String::new();
        if unsafe { (platform().wait)(self.0, &mut code, (&raw mut message).cast(), write_string) }
        {
            Ok(code)
        } else {
            Err(message)
        }
    }

    fn is_running(&self) -> bool {
        unsafe { (platform().running)(self.0) }
    }

    fn get_exit_code(&self) -> i64 {
        unsafe { (platform().native_exit_code)(self.0) }
    }

    fn get_pid(&self) -> u32 {
        unsafe { (platform().pid)(self.0) }
    }

    fn detach(self) {
        unsafe { (platform().release)(self.0, true) };
        mem::forget(self);
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        unsafe { (platform().release)(self.0, false) };
    }
}

#[derive(Default)]
struct Session {
    app: App,
    /// How many prep commands have run, and so need undoing
    prepared: usize,
    main: Option<Child>,
    launched: Option<Instant>,
    tracking: bool,
    tracking_deadline: Option<Instant>,
    last_poll: Option<Instant>,
    launcher_tracking: bool,
    launcher_associated: bool,
}

static SESSION: LazyLock<Mutex<Session>> = LazyLock::new(Default::default);
static PLACEBO: AtomicBool = AtomicBool::new(false);
static TRACKED: AtomicBool = AtomicBool::new(false);
static PID: AtomicU32 = AtomicU32::new(0);

fn lock_session() -> MutexGuard<'static, Session> {
    SESSION.lock().unwrap_or_else(PoisonError::into_inner)
}

fn to_raw(strings: &[impl AsRef<str>]) -> Vec<RawStr> {
    strings.iter().map(|s| s.as_ref().into()).collect()
}

fn find_working_directory(cmd: &str) -> String {
    get_string(platform().find_working_directory, cmd).unwrap_or_default()
}

fn begin_tracking(launcher: bool, dirs: &[impl AsRef<str>], adopt_existing: bool) -> bool {
    let dirs = to_raw(dirs);
    unsafe { (platform().begin_tracking)(launcher, dirs.as_ptr(), dirs.len(), adopt_existing) }
}

fn finish_tracking(launcher: bool) -> (c_int, usize) {
    let mut processes = 0;
    let outcome = unsafe { (platform().finish_tracking)(launcher, &mut processes) };
    (outcome, processes)
}

fn clear_tracking(launcher: bool) {
    unsafe { (platform().clear_tracking)(launcher) }
}

fn is_group_running() -> bool {
    unsafe { (platform().group_running)() }
}

fn start_focus(kind: &str, id: &str, dirs: &[impl AsRef<str>]) {
    let dirs = to_raw(dirs);
    unsafe { (platform().start_focus)(kind.into(), id.into(), dirs.as_ptr(), dirs.len()) }
}

fn is_shutdown_requested() -> bool {
    unsafe { (platform().shutdown_requested)() }
}

/// How boost::filesystem::path prints
fn quote(path: &str) -> String {
    format!("\"{}\"", path.replace('&', "&&").replace('"', "&\""))
}

impl Session {
    fn get_working_directory(&self, cmd: &str) -> String {
        if self.app.working_dir.is_empty() {
            find_working_directory(cmd)
        } else {
            self.app.working_dir.clone()
        }
    }

    fn get_label(&self) -> String {
        let app = &self.app;
        if !app.game_paths.is_empty() {
            format!("App '{}' game [{}]", app.name, app.game_paths.join(", "))
        } else if !app.steam_id.is_empty() {
            format!("Steam app {}", app.steam_id)
        } else {
            format!("Lutris app {}", app.lutris_id)
        }
    }

    fn launch(&mut self) -> bool {
        while let Some(cmd) = self.app.prep_cmds.get(self.prepared) {
            if !cmd.do_cmd.is_empty() {
                let working_dir = self.get_working_directory(&cmd.do_cmd);
                info!("Executing Do Cmd: [{}]", cmd.do_cmd);
                let (child, failure) = Child::spawn(&cmd.do_cmd, &working_dir, cmd.elevated, false);
                if let Some((message, permission_denied)) = failure {
                    error!("Couldn't run [{}]: System: {message}", cmd.do_cmd);
                    // We don't want any prep commands failing launch of the desktop.
                    // This is to prevent the issue where users reboot their PC and need to log in with Sunshine.
                    // permission_denied is typically returned when the user impersonation fails, which can happen when user is not signed in yet.
                    if !(self.app.cmd.is_empty() && permission_denied) {
                        return false;
                    }
                }
                match child.wait() {
                    Err(e) => {
                        error!("[{}] wait failed with error code [{e}]", cmd.do_cmd);
                        return false;
                    }
                    Ok(code) if code != 0 => {
                        error!("[{}] exited with code [{code}]", cmd.do_cmd);
                        return false;
                    }
                    Ok(_) => {}
                }
            }
            self.prepared += 1;
        }

        let mut lossless_pending = !self.app.lossless.is_null();
        let mut lossless_dir = String::new();
        if lossless_pending {
            lossless::capture_baseline();
        }

        for cmd in &self.app.detached {
            let working_dir = self.get_working_directory(cmd);
            if lossless_pending && lossless_dir.is_empty() {
                lossless_dir.clone_from(&working_dir);
            }
            info!("Spawning [{cmd}] in [{}]", quote(&working_dir));
            let (child, failure) = Child::spawn(cmd, &working_dir, self.app.elevated, false);
            if let Some((message, _)) = failure {
                warn!("Couldn't spawn [{cmd}]: System: {message}");
                continue;
            }
            let pid = child.get_pid();
            child.detach();
            if lossless_pending {
                lossless::start(&self.app.lossless, &lossless_dir, pid);
                lossless_pending = false;
            }
        }

        let mut focus_dirs = self.app.game_paths.clone();
        if self.app.cmd.is_empty() {
            info!("Executing [Desktop]");
            PLACEBO.store(true, Relaxed);
        } else {
            let working_dir = self.get_working_directory(&self.app.cmd);
            if lossless_pending && lossless_dir.is_empty() {
                lossless_dir.clone_from(&working_dir);
            }
            let app = &self.app;
            let has_game_paths = !app.game_paths.is_empty();
            let provider_id = if app.steam_id.is_empty() {
                &app.lutris_id
            } else {
                &app.steam_id
            };
            let provider_dir = if app.steam_install_dir.is_empty() {
                &app.lutris_directory
            } else {
                &app.steam_install_dir
            };
            let mut game_running = false;
            if has_game_paths || (!provider_id.is_empty() && !provider_dir.is_empty()) {
                let dirs = if has_game_paths {
                    app.game_paths.clone()
                } else {
                    vec![provider_dir.clone()]
                };
                clear_tracking(false);
                self.tracking = begin_tracking(false, &dirs, has_game_paths);
                TRACKED.store(false, Relaxed);
                self.tracking_deadline = Some(Instant::now() + Duration::from_secs(15));
                self.last_poll = None;
                if !self.tracking {
                    warn!(
                        "{} could not capture a process baseline; continuing with untrackable detached behavior.",
                        self.get_label()
                    );
                } else {
                    debug!("{} process baseline captured", self.get_label());
                    game_running = has_game_paths && finish_tracking(false).0 == ASSOCIATED;
                }
            }
            clear_tracking(true);
            self.launcher_tracking = false;
            self.launcher_associated = false;
            let mut launcher_running = false;
            if has_game_paths {
                // Only a launcher that installs the game is tracked: a shared directory
                // such as System32 or a drive root would adopt unrelated processes.
                let launcher_dir = find_working_directory(&self.app.cmd);
                let has_relative_path = Path::new(&launcher_dir)
                    .components()
                    .any(|c| !matches!(c, Component::Prefix(_) | Component::RootDir));
                if has_relative_path
                    && self.app.game_paths.iter().any(|game_path| unsafe {
                        (platform().path_is_within)(
                            game_path.as_str().into(),
                            launcher_dir.as_str().into(),
                        )
                    })
                {
                    self.launcher_tracking = begin_tracking(true, &[&launcher_dir], true);
                    // A launcher hidden in the tray has no window to focus: its command is what shows it.
                    launcher_running = cfg!(windows)
                        && !game_running
                        && self.launcher_tracking
                        && finish_tracking(true).0 == ASSOCIATED
                        && unsafe { (platform().shows_windows)(launcher_dir.as_str().into()) };
                    if launcher_running {
                        focus_dirs = vec![launcher_dir];
                    }
                }
            }
            let app = &self.app;
            if game_running {
                info!(
                    "{} is already running; taking it over instead of executing [{}]",
                    self.get_label(),
                    app.cmd
                );
            } else if launcher_running {
                info!(
                    "App '{}' launcher is already open; taking it over instead of executing [{}]",
                    app.name, app.cmd
                );
            } else {
                info!("Executing: [{}] in [{}]", app.cmd, quote(&working_dir));
                let (child, failure) = Child::spawn(&app.cmd, &working_dir, app.elevated, true);
                PID.store(child.get_pid(), Relaxed);
                self.main = Some(child);
                if let Some((message, _)) = failure {
                    warn!("Couldn't run [{}]: System: {message}", self.app.cmd);
                    return false;
                }
            }
        }

        if lossless_pending {
            if lossless_dir.is_empty() {
                lossless_dir.clone_from(&self.app.working_dir);
            }
            let pid = self.main.as_ref().map_or(0, Child::get_pid);
            lossless::start(&self.app.lossless, &lossless_dir, pid);
        }

        let app = &self.app;
        if !app.game_paths.is_empty() {
            start_focus("game", &app.name, &focus_dirs);
        } else if !app.steam_id.is_empty() {
            start_focus("steam", &app.steam_id, &[&app.steam_install_dir]);
        } else if !app.lutris_id.is_empty() {
            start_focus("lutris", &app.lutris_id, &[&app.lutris_directory]);
        }
        self.launched = Some(Instant::now());
        true
    }

    fn poll(&mut self, app_id: c_int) -> c_int {
        let mut game_exited = false;
        let mut launcher_exited = false;
        if self.tracking {
            let now = Instant::now();
            let tracked = TRACKED.load(Relaxed);
            // A snapshot finds new processes; exits of known ones are seen through
            // their handles on every call, so snapshots can be rare once associated.
            let interval = Duration::from_secs(if tracked { 5 } else { 1 });
            let retained_exited = if tracked {
                !unsafe { (platform().tracked_alive)(false) }
            } else {
                self.launcher_associated && !unsafe { (platform().tracked_alive)(true) }
            };
            let wait = if retained_exited {
                Duration::from_millis(100)
            } else {
                interval
            };
            if self.last_poll.is_none_or(|last| now - last >= wait) {
                self.last_poll = Some(now);
                let (outcome, processes) = finish_tracking(false);
                if outcome == ASSOCIATED {
                    if !TRACKED.load(Relaxed) {
                        info!(
                            "{} associated with {processes} tracked process(es).",
                            self.get_label()
                        );
                    }
                    TRACKED.store(true, Relaxed);
                    PLACEBO.store(false, Relaxed);
                } else if TRACKED.load(Relaxed) && outcome != UNAVAILABLE {
                    // A complete snapshot with no retained PID means the tracked game
                    // tree has exited. Let the normal cleanup path run below.
                    TRACKED.store(false, Relaxed);
                    self.tracking = false;
                    game_exited = true;
                }
                if !TRACKED.load(Relaxed) && self.launcher_tracking {
                    let (outcome, _) = finish_tracking(true);
                    if outcome == ASSOCIATED {
                        self.launcher_associated = true;
                    } else if self.launcher_associated && outcome != UNAVAILABLE {
                        self.launcher_associated = false;
                        self.launcher_tracking = false;
                        self.tracking = false;
                        launcher_exited = !game_exited;
                    }
                }
            }

            if TRACKED.load(Relaxed) {
                return RUNNING;
            }
            if self.tracking
                && (!self.app.game_paths.is_empty()
                    || self
                        .tracking_deadline
                        .is_some_and(|deadline| now < deadline))
            {
                // Keep the stream alive while Steam is still starting the game. This
                // preserves the existing detached/placebo behavior if association
                // eventually fails, without turning polling into a blocking wait.
                return RUNNING;
            }
            if self.tracking {
                warn!(
                    "{} process tree remained untrackable after the 15 second launch window; retaining detached streaming behavior.",
                    self.get_label()
                );
                self.tracking = false;
                PLACEBO.store(true, Relaxed);
                return RUNNING;
            }
        }

        let main = self.main.as_ref();
        if game_exited {
            info!(
                "{} exited; ending the app even if its launcher is still running.",
                self.get_label()
            );
        } else if launcher_exited {
            info!(
                "App '{}' launcher exited before its game started; ending the app.",
                self.app.name
            );
        } else if PLACEBO.load(Relaxed)
            || main.is_some_and(Child::is_running)
            // A launcher may exit before the game processes in its group.
            || (self.app.wait_all && is_group_running())
        {
            return RUNNING;
        } else if self.app.auto_detach
            && main.map_or(0, Child::get_exit_code) == 0
            && self
                .launched
                .is_some_and(|launched| launched.elapsed() < Duration::from_secs(5))
        {
            info!(
                "App exited gracefully within 5 seconds of launch. Treating the app as a detached command."
            );
            info!(
                "Adjust this behavior in the Applications tab or apps.json if this is not what you want."
            );
            PLACEBO.store(true, Relaxed);
            return RUNNING;
        }

        let main = main.filter(|main| main.get_pid() != 0);
        if let Some(main) = main {
            info!(
                "[running] _process.running() is false; calling terminate(). App exited with code [{}] for app '{}' (id={app_id})",
                main.get_exit_code(),
                self.app.name
            );
        }
        if main.is_some() || game_exited || launcher_exited {
            ENDED
        } else {
            STOPPED
        }
    }

    fn terminate(&mut self, keep_app_running: bool) {
        PLACEBO.store(false, Relaxed);
        let mut remaining = self.app.exit_timeout;
        // Provider URI launchers are not the game process and their process group
        // does not own the Proton/Wine tree. Stop only identities retained by the
        // tracker; Steam/Lutris client and runtime PIDs are never inserted.
        if TRACKED.load(Relaxed) && !keep_app_running {
            // Children started since the last snapshot must be stopped with the tree.
            finish_tracking(false);
        }
        let mut stopped = StopResult::default();
        let grace_ms = remaining.max(0).unsigned_abs() * 1000;
        if !keep_app_running && unsafe { (platform().stop_tracked)(grace_ms, &mut stopped) } {
            info!(
                "{} tracked tree termination requested: TERM={}, KILL={}, skipped={}, complete={}",
                self.get_label(),
                stopped.terminate_sent,
                stopped.kill_sent,
                stopped.skipped,
                if stopped.complete { "yes" } else { "no" }
            );
            // The app timeout has been consumed by the Steam-owned tree. The URI
            // launcher/group cleanup below remains best effort and must not extend
            // the configured Steam app timeout a second time.
            remaining = 0;
        }
        clear_tracking(false);
        clear_tracking(true);
        self.tracking = false;
        TRACKED.store(false, Relaxed);
        self.tracking_deadline = None;
        self.last_poll = None;
        self.launcher_tracking = false;
        self.launcher_associated = false;

        if keep_app_running {
            info!("{} keeps running: only the session ends", self.get_label());
        } else if is_group_running() {
            if remaining <= 0 {
                info!(
                    "No graceful exit timeout was specified for this app. Forcefully terminating the app's processes."
                );
            } else if unsafe { (platform().request_group_exit)() } {
                info!(
                    "Successfully requested the app to exit. Waiting up to {remaining} seconds for it to close."
                );
                while is_group_running() {
                    remaining -= 1;
                    if remaining < 0 {
                        break;
                    }
                    sleep(Duration::from_secs(1));
                }
                if remaining < 0 {
                    warn!(
                        "App did not fully exit within the timeout. Terminating the app's remaining processes."
                    );
                } else {
                    info!("All app processes have successfully exited.");
                }
            } else {
                info!(
                    "App did not respond to a graceful termination request. Forcefully terminating the app's processes."
                );
            }
            unsafe { (platform().terminate_group)() };
        }
        if let Some(main) = self.main.take() {
            main.detach();
        }
        PID.store(0, Relaxed);
        unsafe { (platform().reset_group)(keep_app_running) };

        let undo_timeout = Duration::from_secs(self.app.exit_timeout.max(15).unsigned_abs());
        while self.prepared > 0 {
            self.prepared -= 1;
            let cmd = &self.app.prep_cmds[self.prepared];
            if cmd.undo_cmd.is_empty() {
                continue;
            }
            let working_dir = self.get_working_directory(&cmd.undo_cmd);
            info!("Executing Undo Cmd: [{}]", cmd.undo_cmd);
            let (child, failure) = Child::spawn(&cmd.undo_cmd, &working_dir, cmd.elevated, false);
            if let Some((message, _)) = failure {
                warn!("System: {message}");
                continue;
            }
            let deadline = Instant::now() + undo_timeout;
            // Undo commands still run during shutdown, but their normal app-stop
            // timeout can outlast the process shutdown watchdog. Leave a running
            // command independent so display/audio teardown can finish in time.
            while child.is_running() && !is_shutdown_requested() && Instant::now() < deadline {
                sleep(Duration::from_millis(100));
            }
            if child.is_running() {
                if is_shutdown_requested() {
                    info!(
                        "Process shutdown requested; continuing teardown without waiting for undo command completion."
                    );
                } else {
                    warn!(
                        "Undo command timed out after {} seconds; continuing teardown without waiting for completion.",
                        undo_timeout.as_secs()
                    );
                }
                child.detach();
                continue;
            }
            match child.wait() {
                Err(e) => warn!("[{}] wait failed with error code [{e}]", cmd.undo_cmd),
                Ok(code) if code != 0 => warn!("Return code [{code}]"),
                Ok(_) => {}
            }
        }
    }
}

pub fn prepare(app: App) {
    let mut session = lock_session();
    session.app = app;
    session.prepared = 0;
}

pub fn launch() -> bool {
    lock_session().launch()
}

pub fn poll(app_id: c_int) -> c_int {
    lock_session().poll(app_id)
}

pub fn terminate(keep_app_running: bool) {
    lock_session().terminate(keep_app_running);
}

pub fn get_state() -> State {
    State {
        placebo: PLACEBO.load(Relaxed),
        tracked: TRACKED.load(Relaxed),
        pid: PID.load(Relaxed),
    }
}

#[cfg(not(windows))]
mod lossless {
    pub fn capture_baseline() {}

    pub fn start(_: &serde_json::Value, _: &str, _: u32) {}
}
