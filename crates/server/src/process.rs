use std::collections::HashSet;
use std::ffi::{c_int, c_void};
use std::fs::File;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering::Relaxed};
use std::sync::{LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};
use serde_json::{Map, Value, json};

use crate::WriteBytes;
use crate::apps::{self, App, Env};
use crate::config::{self, Vars};
use crate::http::RawStr;
use crate::launch::{self, LaunchSession};
use crate::spawn::{self, Child, Group};
use crate::{audio, nvhttp, settings, state};
#[cfg(windows)]
use crate::{dhhost, lossless, rtss, win};

/// The C++ the app's processes need
#[repr(C)]
pub struct Platform {
    /// Captures the processes before the game, or its launcher, starts in its directories
    begin_tracking: unsafe extern "C" fn(
        launcher: bool,
        dirs: *const RawStr,
        count: usize,
        adopt_existing: bool,
    ) -> bool,
    /// One of ASSOCIATED, 1 and UNAVAILABLE; writes the tracked PIDs, 4 bytes each
    finish_tracking:
        unsafe extern "C" fn(launcher: bool, context: *mut c_void, write: WriteBytes) -> c_int,
    tracked_alive: extern "C" fn(launcher: bool) -> bool,
    clear_tracking: extern "C" fn(launcher: bool),
    /// False if no game process is tracked
    stop_tracked: unsafe extern "C" fn(grace_ms: u64, result: *mut StopResult) -> bool,
    path_is_within: unsafe extern "C" fn(path: RawStr, directory: RawStr) -> bool,
    shows_windows: unsafe extern "C" fn(directory: RawStr) -> bool,
    start_focus: unsafe extern "C" fn(kind: RawStr, id: RawStr, dirs: *const RawStr, count: usize),
    stop_focus: extern "C" fn(),
    shutdown_requested: extern "C" fn() -> bool,
    /// Collects the C++ side's detached children that exited
    reap_detached: extern "C" fn(),
    /// host_stream_control's epoch a start is admitted for, taken when it's requested
    get_start_ticket: extern "C" fn() -> u64,
    /// host_stream_control's admission of a new start, null when refused
    enter_start: extern "C" fn(ticket: u64) -> *mut c_void,
    leave_start: unsafe extern "C" fn(admission: *mut c_void),
    /// null while host end-stream cleanup runs
    enter_activity: extern "C" fn() -> *mut c_void,
    leave_activity: unsafe extern "C" fn(activity: *mut c_void),
    lock_lifecycle: extern "C" fn(),
    try_lock_lifecycle: extern "C" fn() -> bool,
    unlock_lifecycle: extern "C" fn(),
    /// The lifecycle and apps file gates, null when one is busy
    enter_refresh: extern "C" fn() -> *mut c_void,
    leave_refresh: unsafe extern "C" fn(gates: *mut c_void),
    has_capture_owner: extern "C" fn() -> bool,
    has_shared_owner: extern "C" fn() -> bool,
    reserve_cleanup: extern "C" fn() -> *mut c_void,
    release_cleanup: unsafe extern "C" fn(reservation: *mut c_void),
    show_stopped: unsafe extern "C" fn(name: RawStr),
    /// The app no longer owns the Linux frame limiter's Proton hook
    stop_frame_limiter: extern "C" fn(),
    remove_limiter_state: unsafe extern "C" fn(steam_id: RawStr),
    set_application_active: extern "C" fn(active: bool),
    get_session_count: extern "C" fn() -> c_int,
    /// Prepares the frame limiter for {frame_generation_enabled, gen1_framegen_fix,
    /// gen2_framegen_fix, lossless_scaling_framegen, frame_generation_provider, virtual_screen,
    /// virtual_display_mode_override, output_name_override}; true to wait for RTSS
    prepare_deferred_launch: unsafe extern "C" fn(app: RawStr, rtss_limit: c_int) -> bool,
}

const ASSOCIATED: c_int = 0;
const UNAVAILABLE: c_int = 2;

const RUNNING: c_int = 0;
const ENDED: c_int = 1;

#[repr(C)]
#[derive(Default)]
pub struct StopResult {
    terminate_sent: usize,
    kill_sent: usize,
    skipped: usize,
    complete: bool,
}

static PLATFORM: OnceLock<Platform> = OnceLock::new();

fn platform() -> &'static Platform {
    PLATFORM.get().expect("rust_process_init was not called")
}

pub fn init(platform: Platform) {
    let _ = PLATFORM.set(platform);
    LazyLock::force(&EPOCH);
}

/// A C++ guard held until dropped
pub struct Guard(*mut c_void, unsafe extern "C" fn(*mut c_void));

unsafe impl Send for Guard {}

impl Guard {
    fn new(guard: *mut c_void, leave: unsafe extern "C" fn(*mut c_void)) -> Option<Guard> {
        (!guard.is_null()).then_some(Guard(guard, leave))
    }

    fn enter(
        enter: extern "C" fn() -> *mut c_void,
        leave: unsafe extern "C" fn(*mut c_void),
    ) -> Option<Guard> {
        Self::new(enter(), leave)
    }
}

pub fn get_start_ticket() -> u64 {
    (platform().get_start_ticket)()
}

/// host_stream_control's admission of a start requested at the ticket, none once the host
/// end-stream shortcut dropped it
pub fn enter_start(ticket: u64) -> Option<Guard> {
    Guard::new((platform().enter_start)(ticket), platform().leave_start)
}

/// None while host end-stream cleanup runs
pub fn enter_activity() -> Option<Guard> {
    Guard::enter(platform().enter_activity, platform().leave_activity)
}

pub fn reserve_cleanup() -> Guard {
    Guard((platform().reserve_cleanup)(), platform().release_cleanup)
}

pub fn get_session_count() -> c_int {
    (platform().get_session_count)()
}

impl Drop for Guard {
    fn drop(&mut self) {
        unsafe { (self.1)(self.0) };
    }
}

/// The stream lifecycle gate
pub struct Lifecycle;

impl Lifecycle {
    pub fn lock() -> Lifecycle {
        (platform().lock_lifecycle)();
        Lifecycle
    }

    pub fn try_lock() -> Option<Lifecycle> {
        (platform().try_lock_lifecycle)().then_some(Lifecycle)
    }
}

impl Drop for Lifecycle {
    fn drop(&mut self) {
        (platform().unlock_lifecycle)();
    }
}

#[derive(Default)]
struct State {
    /// The app last launched, kept once it ends
    app: Option<App>,
    client_uuid: String,
    vdd_token: u64,
    launched: Option<Instant>,
    env: Env,
    /// The catalog's environment, waiting for the running app to end
    pending_env: Option<Env>,
    /// Variables a stream set that apps.json didn't
    stream_keys: HashSet<String>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);
/// The running app's ID, 0 before any and -1 after one ended
static APP_ID: AtomicI32 = AtomicI32::new(0);
/// Waiting for the console user to sign in
static DEFERRED: AtomicBool = AtomicBool::new(false);
/// An app-triggered display revert waiting for the final stream to end
static DEFERRED_REVERT: AtomicBool = AtomicBool::new(false);
static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

fn lock_state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn get_app_id() -> i32 {
    APP_ID.load(Relaxed)
}

pub fn is_launch_deferred() -> bool {
    DEFERRED.load(Relaxed)
}

#[cfg(windows)]
pub fn defer_display_revert() {
    DEFERRED_REVERT.store(true, Relaxed);
}

#[cfg(windows)]
pub fn clear_deferred_display_revert() {
    DEFERRED_REVERT.store(false, Relaxed);
}

pub fn consume_deferred_display_revert() -> bool {
    DEFERRED_REVERT.swap(false, Relaxed)
}

pub struct ActiveGame {
    pub has_active_app: bool,
    /// The launch start in nanoseconds, 0 without an app or before it started
    pub generation: u64,
    pub vdd_token: u64,
    pub client_uuid: String,
}

pub fn get_active_game() -> ActiveGame {
    let state = lock_state();
    let has_active_app = get_app_id() > 0;
    ActiveGame {
        has_active_app,
        generation: state
            .launched
            .filter(|_| has_active_app)
            .map_or(0, |launched| {
                launched.duration_since(*EPOCH).as_nanos().max(1) as u64
            }),
        vdd_token: if has_active_app { state.vdd_token } else { 0 },
        client_uuid: if has_active_app {
            state.client_uuid.clone()
        } else {
            String::new()
        },
    }
}

pub fn get_last_app_name() -> String {
    lock_state()
        .app
        .as_ref()
        .map(|app| app.name.clone())
        .unwrap_or_default()
}

pub fn resolve_app(id: &str, uuid: &str) -> Option<App> {
    nvhttp::resolve(&apps::get_published(), id, uuid).cloned()
}

pub fn resolve_app_id(id: i32) -> Option<App> {
    (id > 0).then(|| resolve_app(&id.to_string(), "")).flatten()
}

/// {id, owner, generation, app?: {id, uuid, title, art_version}}
pub fn get_running_game() -> Value {
    let id = poll_app();
    let game = get_active_game();
    json!({
        "id": id,
        "owner": game.client_uuid,
        "generation": game.generation,
        "app": resolve_app_id(id).map(|app| json!({
            "id": nvhttp::read_digits(app.id.as_bytes()),
            "uuid": app.uuid,
            "title": app.name,
            "art_version": app.art_version,
        })),
    })
}

/// The running app's Steam ID, Lutris ID and command; none while its state is busy
#[cfg(target_os = "linux")]
pub fn get_focus_identity() -> Option<(String, String, String)> {
    // Encode teardown can join a foreground observer while it holds the lifecycle gate
    let _lifecycle = Lifecycle::try_lock()?;
    let state = STATE.try_lock().ok()?;
    let app = state.app.as_ref().filter(|_| get_app_id() > 0)?;
    Some((app.steam_id.clone(), app.lutris_id.clone(), app.cmd.clone()))
}

static TRACKED_PIDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// The running app's name, and whether its processes are known
#[cfg(windows)]
pub fn get_running_app() -> Option<(String, bool)> {
    let name = get_last_app_name();
    (get_app_id() > 0).then(|| (name, !PLACEBO.load(Relaxed)))
}

#[cfg(windows)]
pub fn is_app_process(pid: u32) -> bool {
    if get_app_id() <= 0 || PLACEBO.load(Relaxed) || pid == 0 {
        return false;
    }
    TRACKED_PIDS.lock().unwrap_or_else(PoisonError::into_inner).contains(&pid)
        || PID.load(Relaxed) == pid
        // A launch holds the session while its commands run
        || SESSION
            .try_lock()
            .is_ok_and(|session| session.group.get_pids().is_some_and(|pids| pids.contains(&pid)))
}

fn to_raw(strings: &[impl AsRef<str>]) -> Vec<RawStr> {
    strings.iter().map(|s| s.as_ref().into()).collect()
}

fn begin_tracking(launcher: bool, dirs: &[impl AsRef<str>], adopt_existing: bool) -> bool {
    let dirs = to_raw(dirs);
    unsafe { (platform().begin_tracking)(launcher, dirs.as_ptr(), dirs.len(), adopt_existing) }
}

unsafe extern "C" fn push_pids(context: *mut c_void, data: *const u8, length: usize) {
    let bytes = unsafe { std::slice::from_raw_parts(data, length) };
    unsafe { &mut *context.cast::<Vec<u32>>() }.extend(
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pid| u32::from_ne_bytes(*pid)),
    );
}

/// The outcome and how many processes are tracked
fn finish_tracking(launcher: bool) -> (c_int, usize) {
    let mut pids = Vec::new();
    let outcome =
        unsafe { (platform().finish_tracking)(launcher, (&raw mut pids).cast(), push_pids) };
    let count = pids.len();
    if !launcher {
        *TRACKED_PIDS.lock().unwrap_or_else(PoisonError::into_inner) = pids;
    }
    (outcome, count)
}

fn clear_tracking(launcher: bool) {
    (platform().clear_tracking)(launcher);
    if !launcher {
        TRACKED_PIDS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

fn start_focus(kind: &str, id: &str, dirs: &[impl AsRef<str>]) {
    let dirs = to_raw(dirs);
    unsafe { (platform().start_focus)(kind.into(), id.into(), dirs.as_ptr(), dirs.len()) }
}

/// How boost::filesystem::path prints
fn quote(path: &str) -> String {
    format!("\"{}\"", path.replace('&', "&&").replace('"', "&\""))
}

fn find_working_directory(cmd: &str) -> String {
    #[cfg(windows)]
    let parts = spawn::split_winmain(cmd);
    #[cfg(not(windows))]
    let parts = spawn::split_unix(cmd).unwrap_or_default();
    let Some(target) = parts.first() else {
        error!("Unable to parse command: {cmd}");
        return String::new();
    };
    debug!("Parsed target [{target}] from command [{cmd}]");
    if target.contains("://") {
        return String::new();
    }
    let mut path = PathBuf::from(target);
    // CreateProcess resolves an unquoted path with spaces to the first space-delimited prefix that is a file
    #[cfg(windows)]
    if !cmd.starts_with('"') && path.is_absolute() {
        let ends = cmd
            .match_indices(' ')
            .map(|(end, _)| end)
            .chain([cmd.len()]);
        if let Some(prefix) = ends.map(|end| &cmd[..end]).find(|prefix| {
            Path::new(prefix).is_file() || Path::new(&format!("{prefix}.exe")).is_file()
        }) {
            path = prefix.into();
        }
    }
    if !path.is_absolute() {
        match spawn::search_path(target) {
            Some(found) => path = found,
            None => {
                error!("Unable to find executable [{target}]. Is it in your PATH?");
                return String::new();
            }
        }
    }
    debug!(
        "Resolved target [{target}] to path [{}]",
        quote(&path.to_string_lossy())
    );
    path.parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default()
}

static PLACEBO: AtomicBool = AtomicBool::new(false);
static TRACKED: AtomicBool = AtomicBool::new(false);
static PID: AtomicU32 = AtomicU32::new(0);

/// The app's commands, from its prep commands to their undoing
#[derive(Default)]
struct Session {
    app: App,
    env: Vec<(String, String)>,
    output: Option<File>,
    lossless: Value,
    /// How many prep commands have run, and so need undoing
    prepared: usize,
    main: Option<Child>,
    group: Group,
    launched: Option<Instant>,
    tracking: bool,
    tracking_deadline: Option<Instant>,
    last_poll: Option<Instant>,
    launcher_tracking: bool,
    launcher_associated: bool,
}

static SESSION: LazyLock<Mutex<Session>> = LazyLock::new(Default::default);

fn lock_session() -> MutexGuard<'static, Session> {
    SESSION.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Session {
    fn get_working_directory(&self, cmd: &str) -> String {
        if self.app.working_dir.is_empty() {
            find_working_directory(cmd)
        } else {
            self.app.working_dir.clone()
        }
    }

    fn spawn(
        &mut self,
        cmd: &str,
        working_dir: &str,
        elevated: bool,
        app: bool,
    ) -> std::io::Result<Child> {
        let group = app.then_some(&mut self.group);
        #[cfg(windows)]
        return spawn::spawn(
            cmd,
            working_dir,
            &self.env,
            elevated,
            self.output.as_ref(),
            group,
        );
        #[cfg(not(windows))]
        {
            let _ = elevated;
            spawn::spawn(cmd, working_dir, &self.env, self.output.as_ref(), group)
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
        while let Some(cmd) = self.app.prep_cmds.get(self.prepared).cloned() {
            if !cmd.do_cmd.is_empty() {
                let working_dir = self.get_working_directory(&cmd.do_cmd);
                info!("Executing Do Cmd: [{}]", cmd.do_cmd);
                match self.spawn(&cmd.do_cmd, &working_dir, cmd.elevated, false) {
                    Err(e) => {
                        error!("Couldn't run [{}]: System: {e}", cmd.do_cmd);
                        // We don't want any prep commands failing launch of the desktop.
                        // This is to prevent the issue where users reboot their PC and need to log in with Sunshine.
                        // permission_denied is typically returned when the user impersonation fails, which can happen when user is not signed in yet.
                        if !(self.app.cmd.is_empty()
                            && e.kind() == std::io::ErrorKind::PermissionDenied)
                        {
                            return false;
                        }
                    }
                    Ok(mut child) => match child.wait() {
                        Err(e) => {
                            error!("[{}] wait failed with error code [{e}]", cmd.do_cmd);
                            return false;
                        }
                        Ok(code) if code != 0 => {
                            error!("[{}] exited with code [{code}]", cmd.do_cmd);
                            return false;
                        }
                        Ok(_) => {}
                    },
                }
            }
            self.prepared += 1;
        }

        let mut lossless_pending = !self.lossless.is_null();
        let mut lossless_dir = String::new();
        #[cfg(windows)]
        if lossless_pending {
            lossless::capture_baseline();
        }

        for cmd in self.app.detached.clone() {
            let working_dir = self.get_working_directory(&cmd);
            if lossless_pending && lossless_dir.is_empty() {
                lossless_dir.clone_from(&working_dir);
            }
            info!("Spawning [{cmd}] in [{}]", quote(&working_dir));
            let child = match self.spawn(&cmd, &working_dir, self.app.elevated, false) {
                Ok(child) => child,
                Err(e) => {
                    warn!("Couldn't spawn [{cmd}]: System: {e}");
                    continue;
                }
            };
            let pid = child.get_pid();
            child.detach();
            if lossless_pending {
                #[cfg(windows)]
                lossless::start(&self.lossless, &lossless_dir, pid);
                #[cfg(not(windows))]
                let _ = pid;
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
            if game_running {
                info!(
                    "{} is already running; taking it over instead of executing [{}]",
                    self.get_label(),
                    self.app.cmd
                );
            } else if launcher_running {
                info!(
                    "App '{}' launcher is already open; taking it over instead of executing [{}]",
                    self.app.name, self.app.cmd
                );
            } else {
                info!("Executing: [{}] in [{}]", self.app.cmd, quote(&working_dir));
                let cmd = self.app.cmd.clone();
                match self.spawn(&cmd, &working_dir, self.app.elevated, true) {
                    Ok(child) => {
                        PID.store(child.get_pid(), Relaxed);
                        self.main = Some(child);
                    }
                    Err(e) => {
                        PID.store(0, Relaxed);
                        warn!("Couldn't run [{cmd}]: System: {e}");
                        return false;
                    }
                }
            }
        }

        #[cfg(windows)]
        if lossless_pending {
            if lossless_dir.is_empty() {
                lossless_dir.clone_from(&self.app.working_dir);
            }
            let pid = self.main.as_ref().map_or(0, Child::get_pid);
            lossless::start(&self.lossless, &lossless_dir, pid);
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
                !(platform().tracked_alive)(false)
            } else {
                self.launcher_associated && !(platform().tracked_alive)(true)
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

        let main_running = self.main.as_mut().is_some_and(Child::is_running);
        let exit_code = self.main.as_ref().map_or(0, Child::get_exit_code);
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
            || main_running
            // A launcher may exit before the game processes in its group.
            || (self.app.wait_all && self.group.is_running())
        {
            return RUNNING;
        } else if self.app.auto_detach
            && exit_code == 0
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

        if self.main.is_some() {
            info!(
                "[running] _process.running() is false; calling terminate(). App exited with code [{exit_code}] for app '{}' (id={app_id})",
                self.app.name
            );
        }
        if self.main.is_some() || game_exited || launcher_exited {
            ENDED
        } else {
            2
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
        let grace_ms = u64::from(remaining.max(0).unsigned_abs()) * 1000;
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
        } else if self.group.is_running() {
            if remaining <= 0 {
                info!(
                    "No graceful exit timeout was specified for this app. Forcefully terminating the app's processes."
                );
            } else if self.group.request_exit() {
                info!(
                    "Successfully requested the app to exit. Waiting up to {remaining} seconds for it to close."
                );
                while self.group.is_running() {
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
            self.group.terminate();
        }
        if let Some(main) = self.main.take() {
            main.detach();
        }
        PID.store(0, Relaxed);
        self.group.reset(keep_app_running);

        let undo_timeout =
            Duration::from_secs(u64::from(self.app.exit_timeout.max(15).unsigned_abs()));
        while self.prepared > 0 {
            self.prepared -= 1;
            let cmd = self.app.prep_cmds[self.prepared].clone();
            if cmd.undo_cmd.is_empty() {
                continue;
            }
            let working_dir = self.get_working_directory(&cmd.undo_cmd);
            info!("Executing Undo Cmd: [{}]", cmd.undo_cmd);
            let mut child = match self.spawn(&cmd.undo_cmd, &working_dir, cmd.elevated, false) {
                Ok(child) => child,
                Err(e) => {
                    warn!("System: {e}");
                    continue;
                }
            };
            let deadline = Instant::now() + undo_timeout;
            // Undo commands still run during shutdown, but their normal app-stop
            // timeout can outlast the process shutdown watchdog. Leave a running
            // command independent so display/audio teardown can finish in time.
            let is_shutdown_requested = platform().shutdown_requested;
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
        self.output = None;
    }
}

const LOSSLESS_SCALING_MODES: [(&str, &str); 11] = [
    ("off", "Off"),
    ("ls1", "LS1"),
    ("fsr", "FSR"),
    ("nis", "NIS"),
    ("sgsr", "SGSR"),
    ("bcas", "BicubicCAS"),
    ("anime4k", "Anime4k"),
    ("xbr", "XBR"),
    ("sharp-bilinear", "SharpBilinear"),
    ("integer", "Integer"),
    ("nearest", "Nearest"),
];

/// The app's Lossless Scaling profile, by the options lossless::start takes
fn get_lossless_runtime(app: &App, frame_generation: bool) -> Map<String, Value> {
    let recommended = app
        .lossless_scaling_profile
        .eq_ignore_ascii_case("recommended");
    let overrides = if recommended {
        &app.lossless_scaling_recommended
    } else {
        &app.lossless_scaling_custom
    };
    let mut runtime = Map::new();
    runtime.insert(
        "profile".into(),
        (if recommended { "recommended" } else { "custom" }).into(),
    );
    if recommended {
        runtime.insert("capture_api".into(), "WGC".into());
        runtime.insert("queue_target".into(), 0.into());
        runtime.insert("hdr_enabled".into(), true.into());
    }
    if frame_generation {
        runtime.insert("frame_generation_mode".into(), "LSFG3".into());
        if recommended {
            runtime.insert("lsfg3_mode".into(), "ADAPTIVE".into());
        }
    }
    runtime.insert(
        "performance_mode".into(),
        overrides.performance_mode.unwrap_or(recommended).into(),
    );
    runtime.insert(
        "flow_scale".into(),
        overrides.flow_scale.unwrap_or(50).clamp(0, 100).into(),
    );
    let mode = overrides
        .scaling_type
        .as_deref()
        .map(str::to_ascii_lowercase)
        .and_then(|mode| {
            LOSSLESS_SCALING_MODES
                .iter()
                .find(|(name, _)| *name == mode)
        })
        .unwrap_or(&LOSSLESS_SCALING_MODES[0]);
    let factor = if mode.0 == "off" {
        1.0
    } else {
        let scale = overrides.resolution_scale.unwrap_or(100).clamp(10, 100);
        ((100.0 / f64::from(scale)).clamp(1.0, 10.0) * 100.0).round() / 100.0
    };
    runtime.insert("resolution_scale_factor".into(), factor.into());
    runtime.insert("scaling_type".into(), mode.1.into());
    if ["ls1", "fsr", "nis", "sgsr"].contains(&mode.0) {
        let sharpness = overrides.sharpening.unwrap_or(5).clamp(1, 10);
        runtime.insert("sharpness".into(), sharpness.into());
        if mode.0 == "ls1" {
            runtime.insert("ls1_sharpness".into(), sharpness.into());
        }
    }
    if mode.0 == "anime4k" {
        runtime.insert(
            "anime4k_type".into(),
            overrides
                .anime4k_size
                .as_deref()
                .unwrap_or("S")
                .to_ascii_uppercase()
                .into(),
        );
        runtime.insert(
            "anime4k_vrs".into(),
            overrides.anime4k_vrs.unwrap_or(false).into(),
        );
    }
    runtime
}

/// The Lossless Scaling environment variables, by their option
const LOSSLESS_VARIABLES: [(&str, &str); 16] = [
    ("enabled", "ENABLED"),
    ("profile", "ACTIVE_PROFILE"),
    ("capture_api", "CAPTURE_API"),
    ("queue_target", "QUEUE_TARGET"),
    ("hdr_enabled", "HDR"),
    ("flow_scale", "FLOW_SCALE"),
    ("performance_mode", "PERFORMANCE_MODE"),
    ("resolution_scale_factor", "RESOLUTION_SCALE"),
    ("frame_generation_mode", "FRAMEGEN_MODE"),
    ("lsfg3_mode", "LSFG3_MODE"),
    ("scaling_type", "SCALING_TYPE"),
    ("sharpness", "SHARPNESS"),
    ("ls1_sharpness", "LS1_SHARPNESS"),
    ("anime4k_type", "ANIME4K_TYPE"),
    ("anime4k_vrs", "ANIME4K_VRS"),
    ("launch_delay_seconds", "LAUNCH_DELAY"),
];

fn to_env_value(value: Option<&Value>) -> String {
    match value {
        Some(Value::Bool(flag)) => (if *flag { "1" } else { "0" }).into(),
        Some(Value::Number(number)) if number.is_f64() => {
            format!("{:.2}", number.as_f64().unwrap())
        }
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::String(text)) => text.clone(),
        _ => String::new(),
    }
}

/// 0 or an HTTP status. Called with the stream lifecycle gate and the
/// config read gate held.
pub fn execute(app_id: i32, s: &LaunchSession) -> i32 {
    let Some(_admission) = enter_start(get_start_ticket()) else {
        return 503;
    };
    if let Some(app) = resolve_app_id(app_id) {
        // Monitor profiles are admitted only by the authenticated role path
        if app.remote_monitor_profile {
            error!("Remote Monitor profiles require the paired-client Monitor launch path.");
            return 400;
        }
        if app.unsupported_playnite_entry {
            error!(
                "App '{}' was managed by Playnite, which is no longer supported. Set its command or remove it.",
                app.name
            );
            return 400;
        }
    }
    terminate(
        s.display_config_preapplied || s.display_config_preapply_attempted,
        true,
        true,
        false,
    );

    let mut env = {
        let mut state = lock_state();
        if let Some(env) = state.pending_env.take() {
            state.env = env;
            state.stream_keys.clear();
        }
        // The environment outlives launches: remove what the last stream set, never an apps.json value
        for key in std::mem::take(&mut state.stream_keys) {
            state.env.get_mut(&key).clear();
        }
        state.env.clone()
    };
    #[cfg(windows)]
    {
        env.get_mut("VIBESHINE_DUALSENSE_HAPTICS_MAPPING").clear();
        env.get_mut("VIBESHINE_DUALSENSE_HAPTICS_DLL").clear();
    }
    DEFERRED.store(false, Relaxed);

    let Some(mut app) = resolve_app_id(app_id) else {
        error!("Couldn't find app with ID [{app_id}]");
        return 404;
    };
    let id = nvhttp::read_digits(app.id.as_bytes()) as i32;
    APP_ID.store(id, Relaxed);
    {
        let mut state = lock_state();
        state.app = Some(app.clone());
        state.client_uuid.clone_from(&s.client_uuid);
        state.vdd_token = s.normal_vdd_identity_token;
    }
    audio::handle_app_start();
    (platform().set_application_active)(true);
    // A replacement app owns the display configuration: the last app's deferred revert mustn't fire
    #[cfg(windows)]
    clear_deferred_display_revert();

    let (width, height) = s.resolution_override.unwrap_or((s.width, s.height));
    let mut set = |name: &str, value: String| *env.get_mut(name) = value;
    set("SUNSHINE_APP_ID", id.to_string());
    set("SUNSHINE_APP_NAME", app.name.clone());
    set("SUNSHINE_CLIENT_WIDTH", width.to_string());
    set("SUNSHINE_CLIENT_HEIGHT", height.to_string());
    set("SUNSHINE_CLIENT_FPS", s.fps.to_string());
    set("SUNSHINE_CLIENT_HDR", s.is_hdr_requested().to_string());

    let lossless_enabled = app.lossless_scaling_enabled || app.lossless_scaling_framegen;
    let lossless_provider = app.lossless_scaling_framegen
        && app
            .frame_generation_provider
            .eq_ignore_ascii_case("lossless-scaling");
    let launch = launch::prepare_app(
        s,
        &json!({
            "app": {
                "steam_id": app.steam_id,
                "cmd": app.cmd,
                "working_dir": app.working_dir,
                "frame_generation_enabled": app.frame_generation_enabled,
                "frame_generation_provider": app.frame_generation_provider,
                "lossless_scaling_framegen": app.lossless_scaling_framegen,
            },
            "env": env.0,
            "lossless_warmup": lossless_enabled && lossless_provider,
        }),
    );
    if let Some(cmd) = launch["cmd"].as_str() {
        app.cmd = cmd.to_owned();
    }
    if let Some(working_dir) = launch["working_dir"].as_str() {
        app.working_dir = working_dir.to_owned();
    }
    let mut stream_keys = HashSet::new();
    for pair in launch["env"].as_array().into_iter().flatten() {
        if let (Some(name), Some(value)) = (pair[0].as_str(), pair[1].as_str()) {
            *env.get_mut(name) = value.to_owned();
        }
    }
    for key in launch["stream_keys"].as_array().into_iter().flatten() {
        stream_keys.extend(key.as_str().map(str::to_owned));
    }
    if let Some(status) = launch["status"].as_i64().filter(|status| *status != 0) {
        let mut state = lock_state();
        state.env = env;
        state.stream_keys.extend(stream_keys);
        return status as i32;
    }

    let mut set = |name: &str, value: String| *env.get_mut(name) = value;
    set("SUNSHINE_CLIENT_GCMAP", s.gcmap.to_string());
    set("SUNSHINE_CLIENT_HOST_AUDIO", s.host_audio.to_string());
    set("SUNSHINE_CLIENT_ENABLE_SOPS", s.enable_sops.to_string());
    match s.surround_info & 65535 {
        2 => set("SUNSHINE_CLIENT_AUDIO_CONFIGURATION", "2.0".into()),
        6 => set("SUNSHINE_CLIENT_AUDIO_CONFIGURATION", "5.1".into()),
        8 => set("SUNSHINE_CLIENT_AUDIO_CONFIGURATION", "7.1".into()),
        _ => {}
    }
    set(
        "SUNSHINE_CLIENT_AUDIO_SURROUND_PARAMS",
        s.surround_params.clone(),
    );

    let configured_lossless = config::get_setting("lossless_scaling", "exe_path")
        .as_str()
        .unwrap_or_default()
        .to_owned();
    #[cfg(windows)]
    let lossless_path = lossless::resolve_executable(&configured_lossless)
        .map_or(configured_lossless, |path| {
            path.to_string_lossy().into_owned()
        });
    #[cfg(not(windows))]
    let lossless_path = configured_lossless;
    set("SUNSHINE_LOSSLESS_SCALING_EXE", lossless_path.clone());
    set(
        "SUNSHINE_FRAME_GENERATION_PROVIDER",
        if app.frame_generation_enabled {
            app.frame_generation_provider.clone()
        } else {
            String::new()
        },
    );

    let mut lossless = Value::Null;
    let provided = |value: Option<i32>| value.filter(|_| lossless_provider);
    if lossless_enabled {
        set(
            "SUNSHINE_LOSSLESS_SCALING_FRAMEGEN",
            (if app.lossless_scaling_framegen {
                "1"
            } else {
                ""
            })
            .into(),
        );
        set(
            "SUNSHINE_LOSSLESS_SCALING_TARGET_FPS",
            provided(s.lossless_scaling_target_fps)
                .map(|fps| fps.to_string())
                .unwrap_or_default(),
        );
        set(
            "SUNSHINE_LOSSLESS_SCALING_RTSS_LIMIT",
            provided(s.lossless_scaling_rtss_limit)
                .map(|limit| limit.to_string())
                .unwrap_or_default(),
        );
        let mut runtime = get_lossless_runtime(&app, lossless_provider);
        if s.is_hdr_requested() && launch::get_config().rtx_hdr {
            runtime.insert("hdr_enabled".into(), false.into());
            info!("Lossless Scaling: disabling HDR support because RTX HDR conversion is active.");
        }
        runtime.insert("enabled".into(), true.into());
        runtime.insert(
            "launch_delay_seconds".into(),
            app.lossless_scaling_launch_delay_seconds.into(),
        );
        for (option, suffix) in LOSSLESS_VARIABLES {
            set(
                &format!("SUNSHINE_LOSSLESS_SCALING_{suffix}"),
                to_env_value(runtime.get(option)),
            );
        }
        set(
            "SUNSHINE_LOSSLESS_SCALING_LEGACY_AUTO_DETECT",
            (if app.lossless_scaling_legacy_auto_detect {
                "1"
            } else {
                "0"
            })
            .into(),
        );
        if cfg!(windows) && (!app.cmd.is_empty() || !app.detached.is_empty()) {
            runtime.insert(
                "target_fps".into(),
                json!(provided(s.lossless_scaling_target_fps)),
            );
            runtime.insert(
                "rtss_limit".into(),
                json!(provided(s.lossless_scaling_rtss_limit)),
            );
            runtime.insert(
                "configured_path".into(),
                json!((!lossless_path.is_empty()).then_some(&lossless_path)),
            );
            runtime.insert(
                "legacy_auto_detect".into(),
                app.lossless_scaling_legacy_auto_detect.into(),
            );
            runtime.remove("profile");
            lossless = runtime.into();
        }
    } else {
        set("SUNSHINE_LOSSLESS_SCALING_FRAMEGEN", String::new());
        set("SUNSHINE_LOSSLESS_SCALING_TARGET_FPS", String::new());
        set("SUNSHINE_LOSSLESS_SCALING_RTSS_LIMIT", String::new());
        for (_, suffix) in LOSSLESS_VARIABLES {
            set(
                &format!("SUNSHINE_LOSSLESS_SCALING_{suffix}"),
                String::new(),
            );
        }
        set(
            "SUNSHINE_LOSSLESS_SCALING_LEGACY_AUTO_DETECT",
            String::new(),
        );
    }

    let output = (!app.output.is_empty() && app.output != "null")
        .then(|| spawn::open_output(&app.output))
        .flatten();
    #[cfg(windows)]
    let requires_user_session =
        !app.prep_cmds.is_empty() || !app.detached.is_empty() || !app.cmd.is_empty();
    {
        let mut state = lock_state();
        state.env = env.clone();
        state.stream_keys.extend(stream_keys);
        state.app = Some(app.clone());
    }
    {
        let mut session = lock_session();
        session.prepared = 0;
        session.env = env.0;
        session.output = output;
        session.lossless = lossless;
        session.app = app;
    }

    #[cfg(windows)]
    {
        if requires_user_session
            && win::is_running_as_system()
            && win::get_user_token(false).is_none()
        {
            info!("No active user session; deferring app launch until sign-in.");
            DEFERRED.store(true, Relaxed);
            return 0;
        }
    }
    launch_app(true, true)
}

fn launch_app(lifecycle_held: bool, config_gate_held: bool) -> i32 {
    if !lock_session().launch() {
        terminate(false, lifecycle_held, config_gate_held, false);
        return -1;
    }
    lock_state().launched = Some(Instant::now());
    0
}

/// Ends the running app and its session. Unless kept running, its processes are stopped.
pub fn terminate(
    skip_display_revert: bool,
    lifecycle_held: bool,
    config_gate_held: bool,
    keep_app_running: bool,
) {
    let platform = platform();
    let Some(_activity) = Guard::enter(platform.enter_activity, platform.leave_activity) else {
        return;
    };
    // The app's Steam handoff owns this: a later SDR launch mustn't keep its HDR policy
    (platform.stop_frame_limiter)();
    let _lifecycle = (!lifecycle_held).then(Lifecycle::lock);
    (platform.stop_focus)();
    // Before teardown, so a concurrent final audio owner restores directly
    audio::handle_app_termination();
    // App termination can remove a display and keeps encoder probing out of its whole tail
    let _cleanup = Guard::enter(platform.reserve_cleanup, platform.release_cleanup);

    let had_active_app = get_app_id() > 0;
    let (name, steam_id) = {
        let state = lock_state();
        let app = state.app.as_ref();
        (
            app.map(|app| app.name.clone()).unwrap_or_default(),
            app.map(|app| app.steam_id.clone()).unwrap_or_default(),
        )
    };
    if !steam_id.is_empty() {
        unsafe { (platform.remove_limiter_state)(steam_id.as_str().into()) };
    }
    DEFERRED.store(false, Relaxed);
    #[cfg(windows)]
    lossless::stop();
    lock_session().terminate(keep_app_running);

    let should_dispatch_revert = had_active_app && !name.is_empty();
    let (client_uuid, vdd_token) = {
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut state = lock_state();
        #[cfg(windows)]
        {
            state
                .env
                .get_mut("VIBESHINE_DUALSENSE_HAPTICS_MAPPING")
                .clear();
            state.env.get_mut("VIBESHINE_DUALSENSE_HAPTICS_DLL").clear();
        }
        (state.client_uuid.clone(), state.vdd_token)
    };
    // The coordinator keeps the display while capture references drain or a Remote Monitor owns the identity
    if !client_uuid.is_empty() && vdd_token != 0 {
        crate::topology::release_normal_game_identity(&client_uuid, vdd_token);
    }
    // A draining capture or retained Remote Monitor keeps the revert pending until it's released
    let other_streaming_session_active = (platform.has_shared_owner)();
    if should_dispatch_revert {
        unsafe { (platform.show_stopped)(name.as_str().into()) };
    }
    if should_dispatch_revert && skip_display_revert {
        #[cfg(windows)]
        {
            clear_deferred_display_revert();
            info!(
                "Skipping display revert during app replacement because the new session owns startup display setup."
            );
        }
    } else if should_dispatch_revert && !other_streaming_session_active {
        #[cfg(windows)]
        {
            clear_deferred_display_revert();
            if dhhost::revert(true, false, false, false, false)
                && (platform.get_session_count)() == 0
            {
                debug!("Display helper: stopping watchdog after app termination.");
                dhhost::stop_watchdog(false);
            }
        }
        #[cfg(target_os = "linux")]
        {
            crate::linux_display::cancel_scheduled_revert();
            let delay = config::get_setting("video", "dd")["config_revert_delay"]
                .as_u64()
                .unwrap_or(0);
            if delay > 0 {
                crate::linux_display::schedule_revert(
                    Duration::from_millis(delay),
                    "app-end delay".into(),
                );
            } else {
                crate::linux_display::revert();
            }
        }
    } else if should_dispatch_revert && other_streaming_session_active {
        #[cfg(windows)]
        defer_display_revert();
        info!(
            "Deferring display revert after app termination because another streaming session is still active."
        );
    }

    {
        let mut state = lock_state();
        state.client_uuid.clear();
        state.vdd_token = 0;
        state.launched = None;
    }
    APP_ID.store(-1, Relaxed);
    (platform.set_application_active)(false);
    if had_active_app {
        // A failed launch can get here with its caller's config read gate held: applying would deadlock
        settings::set_overrides(&Vars::new());
        if !other_streaming_session_active && !config_gate_held {
            settings::apply_now(None);
        } else {
            settings::mark_deferred_reload();
        }
    }
}

/// The app's ID while it runs, else 0, ending the session of an app that exited
pub fn poll_app() -> i32 {
    observe(false)
}

/// Background observation never advances a deferred launch or polls a session with live,
/// pending or draining capture owners
fn observe(paused_only: bool) -> i32 {
    let platform = platform();
    let Some(_activity) = Guard::enter(platform.enter_activity, platform.leave_activity) else {
        return get_app_id();
    };
    let Some(_lifecycle) = Lifecycle::try_lock() else {
        return get_app_id();
    };
    // Never start a login or controller deferred app without a client
    if paused_only && (get_app_id() <= 0 || is_launch_deferred() || (platform.has_capture_owner)())
    {
        return get_app_id();
    }
    // Detached launchers need collecting, other children keep their own wait status
    spawn::reap_detached();
    (platform.reap_detached)();
    let app_id = get_app_id();
    #[cfg(windows)]
    if DEFERRED.load(Relaxed) {
        if win::is_running_as_system() && win::get_user_token(false).is_none() {
            return app_id;
        }
        let (app, rtss_limit) = {
            let session = lock_session();
            let rtss_limit = session.lossless["rtss_limit"]
                .as_i64()
                .filter(|limit| *limit > 0);
            (session.app.clone(), rtss_limit.unwrap_or(0) as c_int)
        };
        let request = json!({
            "frame_generation_enabled": app.frame_generation_enabled,
            "gen1_framegen_fix": app.gen1_framegen_fix,
            "gen2_framegen_fix": app.gen2_framegen_fix,
            "lossless_scaling_framegen": app.lossless_scaling_framegen,
            "frame_generation_provider": app.frame_generation_provider,
            "virtual_screen": app.virtual_screen,
            "virtual_display_mode_override": app.virtual_display_mode_override,
            "output_name_override": app.output_name_override,
        })
        .to_string();
        if unsafe { (platform.prepare_deferred_launch)(request.as_str().into(), rtss_limit) } {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut running = false;
            while Instant::now() < deadline {
                if rtss::is_process_running() {
                    running = true;
                    break;
                }
                sleep(Duration::from_millis(100));
            }
            info!(
                "RTSS warmup {} after deferred login.",
                if running { "complete" } else { "timeout" }
            );
        }
        info!("Deferred launch is ready; starting app '{}'.", app.name);
        DEFERRED.store(false, Relaxed);
        if launch_app(true, false) != 0 {
            error!("Deferred launch failed; terminating session.");
            return 0;
        }
    }
    let status = lock_session().poll(app_id);
    match status {
        RUNNING => app_id,
        ENDED => {
            terminate(false, true, false, false);
            0
        }
        _ => 0,
    }
}

/// Publishes the loaded catalog: the running app keeps its environment until it ends
pub fn publish(env: Env) {
    let mut state = lock_state();
    if get_app_id() > 0 {
        if let Some(uuid) = state
            .app
            .as_ref()
            .map(|app| app.uuid.clone())
            .filter(|uuid| !uuid.is_empty())
            && let Some(app) = apps::get_published().iter().find(|app| app.uuid == uuid)
        {
            APP_ID.store(nvhttp::read_digits(app.id.as_bytes()) as i32, Relaxed);
        }
        state.pending_env = Some(env);
    } else {
        #[cfg(windows)]
        lossless::stop();
        APP_ID.store(0, Relaxed);
        *state = State {
            env,
            ..State::default()
        };
    }
}

fn load_apps() {
    state::migrate_recent_keys_once();
    let _lock = state::lock();
    match apps::load(&state::get_paths()) {
        Ok(env) => publish(env),
        Err(e) => error!("Couldn't load the apps: {e}"),
    }
}

/// Reloads the apps file, now or once the stream lifecycle allows it
pub fn refresh() {
    let platform = platform();
    // An apply on this thread can hold the lifecycle gate, so the configuration gate goes first
    let gates = settings::try_enter_read_gate().and_then(|gate| {
        Some((
            gate,
            Guard::enter(platform.enter_refresh, platform.leave_refresh)?,
        ))
    });
    if let Some(_gates) = gates {
        load_apps();
        return;
    }
    // Every gate is released before the retry
    thread::spawn(|| {
        sleep(Duration::from_millis(50));
        refresh();
    });
}

/// The RTX HDR settings that a saved app changes while it runs
const RTX_HDR_LIVE_KEYS: [&str; 6] = [
    "rtx_hdr",
    "rtx_hdr_sdr_brightness",
    "rtx_hdr_contrast",
    "rtx_hdr_saturation",
    "rtx_hdr_middle_gray",
    "rtx_hdr_peak_brightness",
];

/// Applies the app's new RTX HDR overrides, the catalog's without any, to the session running it
/// unless the stream changed them since
pub fn update_live_overrides(uuid: &str, overrides: Option<&Map<String, Value>>) -> bool {
    if uuid.is_empty() {
        return false;
    }
    let runtime = {
        let mut state = lock_state();
        let Some(active) = state
            .app
            .as_mut()
            .filter(|app| get_app_id() > 0 && app.uuid == uuid)
        else {
            return false;
        };
        let catalog;
        let overrides = match overrides {
            Some(overrides) => overrides,
            None => {
                let Some(app) = apps::get_published()
                    .iter()
                    .find(|app| app.uuid == uuid)
                    .cloned()
                else {
                    return false;
                };
                catalog = app.config_overrides;
                &catalog
            }
        };
        let mut runtime = launch::get_runtime_overrides();
        let mut changed = false;
        for key in RTX_HDR_LIVE_KEYS {
            let old = active.config_overrides.get(key).cloned();
            let new = overrides.get(key);
            let current = runtime.get(key).cloned();
            let Some(old) = old else {
                if current.is_none()
                    && let Some(new) = new
                {
                    runtime.insert(key.into(), new.clone());
                    active.config_overrides.insert(key.into(), new.clone());
                    changed = true;
                }
                continue;
            };
            if current.as_ref().is_some_and(|current| *current != old) {
                continue;
            }
            match new {
                Some(new) => {
                    if current.as_ref() != Some(new) {
                        runtime.insert(key.into(), new.clone());
                        changed = true;
                    }
                    active.config_overrides.insert(key.into(), new.clone());
                }
                None => {
                    if current.is_some() {
                        runtime.remove(key);
                        changed = true;
                    }
                    active.config_overrides.remove(key);
                }
            }
        }
        if !changed {
            return false;
        }
        runtime
    };
    launch::set_runtime_overrides(&runtime);
    launch::apply_config(None);
    true
}

static MONITOR: Mutex<Option<(std::sync::mpsc::Sender<()>, thread::JoinHandle<()>)>> =
    Mutex::new(None);

/// Starts checking every 3 s whether a paused app still runs
pub fn start() {
    let (stop, stopped) = std::sync::mpsc::channel();
    let monitor = thread::spawn(move || {
        while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
            stopped.recv_timeout(Duration::from_secs(3))
        {
            observe(true);
        }
    });
    *MONITOR.lock().unwrap_or_else(PoisonError::into_inner) = Some((stop, monitor));
}

/// Stops the monitor and ends the app
pub fn stop() {
    if let Some((stop, monitor)) = MONITOR
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
    {
        drop(stop);
        let _ = monitor.join();
    }
    terminate(false, false, false, false);
}
