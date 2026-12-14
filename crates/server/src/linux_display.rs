//! Linux session displays: private streaming outputs (managed VKMS connectors configured
//! through KScreen) with guarded restore of the physical desktop, and the Hyprland KMS and
//! Gamescope backends that capture an existing scene.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, c_char, c_void};
use std::fs;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{panic, ptr, slice};

use log::{debug, error, info, warn};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::WriteBytes;
use crate::config;
use crate::display_request::{Mode, Parsed, parse_configuration};
use crate::display_power::{self, Dpms, Hold, Observation};

const OUTPUT_PUBLICATION_TIMEOUT: Duration = Duration::from_secs(3);
const OUTPUT_VERIFICATION_TIMEOUT: Duration = Duration::from_secs(3);
const HELPER_REPLY_TIMEOUT: Duration = Duration::from_secs(10);
const RESTORE_OPERATION_TIMEOUT: Duration = Duration::from_secs(30);
const CONTROL_SOCKET: &str = "/run/vibeshine/vkms-control.sock";
const DRM_CLASS: &str = "/sys/class/drm";
const MANAGED_DEVICE: &str = "/devices/faux/vibeshine/";

#[repr(C)]
pub struct Host {
    /// A display_target lease mutation, null when borrowers hold the outputs
    begin_mutation: extern "C" fn() -> *mut c_void,
    end_mutation: extern "C" fn(mutation: *mut c_void),
    set_mutation_unknown: extern "C" fn(mutation: *mut c_void),
    fence_unknown_release: extern "C" fn(),
    /// Writes the outputs the capture backend can enumerate without opening a session
    get_capture_outputs: unsafe extern "C" fn(
        timeout_ms: u64,
        allowed: extern "C" fn() -> bool,
        context: *mut c_void,
        write: WriteBytes,
    ),
    get_display_names: unsafe extern "C" fn(context: *mut c_void, write: WriteBytes),
    load_snapshot: unsafe extern "C" fn(context: *mut c_void, write: WriteBytes) -> bool,
    save_snapshot: unsafe extern "C" fn(snapshot: *const c_char) -> bool,
    load_scale: unsafe extern "C" fn(identity: *const c_char, scale: *mut f64) -> bool,
    save_scale: unsafe extern "C" fn(identity: *const c_char, scale: f64),
    clear_scales: extern "C" fn(),
    is_app_running: extern "C" fn() -> bool,
    has_capture_owner: extern "C" fn() -> bool,
    has_remote_monitor: extern "C" fn() -> bool,
    /// Capture, a running app, a managed client identity, a Remote Monitor or a remote role
    has_recovery_owner: extern "C" fn() -> bool,
    try_lock_lifecycle: extern "C" fn() -> bool,
    unlock_lifecycle: extern "C" fn(),
    reserve_cleanup: extern "C" fn() -> *mut c_void,
    release_cleanup: extern "C" fn(reservation: *mut c_void),
    complete_restored_cleanup: extern "C" fn(),
    shutdown_topology: extern "C" fn(),
    is_gamescope_selected: extern "C" fn() -> bool,
}

static HOST: OnceLock<Host> = OnceLock::new();

pub fn init(host: Host) {
    let _ = HOST.set(host);
}

fn host() -> &'static Host {
    HOST.get().expect("linux_display::init wasn't called")
}

unsafe extern "C" fn push_string(context: *mut c_void, data: *const u8, length: usize) {
    let strings = unsafe { &mut *context.cast::<Vec<String>>() };
    let bytes = if length == 0 { &[][..] } else { unsafe { slice::from_raw_parts(data, length) } };
    strings.push(String::from_utf8_lossy(bytes).into_owned());
}

fn to_cstring(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap()
}

pub struct Mutation(*mut c_void);

impl Mutation {
    pub fn begin() -> Option<Self> {
        let mutation = (host().begin_mutation)();
        (!mutation.is_null()).then_some(Self(mutation))
    }

    fn set_unknown(&self) {
        (host().set_mutation_unknown)(self.0);
    }
}

impl Drop for Mutation {
    fn drop(&mut self) {
        (host().end_mutation)(self.0);
    }
}

pub fn fence_unknown_release() {
    (host().fence_unknown_release)();
}

struct CleanupReservation(*mut c_void);

impl CleanupReservation {
    fn new() -> Self {
        Self((host().reserve_cleanup)())
    }
}

impl Drop for CleanupReservation {
    fn drop(&mut self) {
        (host().release_cleanup)(self.0);
    }
}

struct LifecycleLock;

impl Drop for LifecycleLock {
    fn drop(&mut self) {
        (host().unlock_lifecycle)();
    }
}

pub fn is_hyprland_kms_session() -> bool {
    std::env::var_os("VIBESHINE_MACHINE_HOST").is_some_and(|value| value == "1")
        && std::env::var_os("VIBESHINE_SESSION_BACKEND").is_some_and(|value| value == "hyprland-kms")
}

fn get_dd_setting(name: &str) -> Value {
    config::get_setting("video", "dd")[name].clone()
}

fn get_scale_percent() -> i64 {
    get_dd_setting("virtual_display_scale_percent").as_i64().unwrap_or(0)
}

fn outputs(configuration: &Value) -> &[Value] {
    configuration["outputs"].as_array().map_or(&[], Vec::as_slice)
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn flag(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn number(value: &Value, key: &str, default: f64) -> f64 {
    value.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn integer(value: &Value, key: &str, default: i64) -> i64 {
    value
        .get(key)
        .and_then(|value| value.as_i64().or_else(|| value.as_f64().map(|number| number as i64)))
        .unwrap_or(default)
}

fn object<'a>(value: &'a Value, key: &str) -> &'a Value {
    static EMPTY: LazyLock<Value> = LazyLock::new(|| json!({}));
    value.get(key).unwrap_or(&EMPTY)
}

fn name(output: &Value) -> &str {
    text(output, "name")
}

fn connected(output: &Value) -> bool {
    flag(output, "connected")
}

fn enabled(output: &Value) -> bool {
    flag(output, "enabled")
}

fn is_active(output: &Value) -> bool {
    connected(output) && enabled(output)
}

fn find_output<'a>(configuration: &'a Value, output: &str) -> Option<&'a Value> {
    outputs(configuration).iter().find(|present| name(present) == output)
}

fn format_float(value: f64) -> String {
    format!("{value:.6}")
}

/// Our VKMS driver's connector names
fn is_managed_connector_name(name: &str) -> bool {
    name.strip_prefix("Virtual-").is_some_and(|suffix| {
        (1..=10).contains(&suffix.len())
            && (b'1'..=b'9').contains(&suffix.as_bytes()[0])
            && suffix.bytes().all(|c| c.is_ascii_digit())
            && suffix.parse::<u32>().is_ok_and(|id| id <= i32::MAX as u32)
    })
}

fn is_physical_active(configuration: &Value) -> bool {
    outputs(configuration)
        .iter()
        .any(|output| is_active(output) && !is_managed_connector_name(name(output)))
}

static PRESERVE_FOR_SHUTDOWN: AtomicBool = AtomicBool::new(false);
static HELPER_COMPLETION_UNKNOWN: AtomicBool = AtomicBool::new(false);
static TOPOLOGY_MUTATION_GATE: RwLock<()> = RwLock::new(());

/// Shutdown fences compositor and connector mutations; safe from the signal wait path
pub fn request_shutdown_preserve() {
    PRESERVE_FOR_SHUTDOWN.store(true, Ordering::Release);
    // Drains only the bounded admission sections: helpers already spawned drain outside the
    // gate up to their own deadline
    drop(TOPOLOGY_MUTATION_GATE.write());
}

pub fn is_preserving_for_shutdown() -> bool {
    PRESERVE_FOR_SHUTDOWN.load(Ordering::Acquire)
}

struct RestoreContext {
    deadline: std::cell::Cell<Instant>,
    valid: Box<dyn Fn() -> bool>,
}

thread_local! {
    static RESTORE_CONTEXT: RefCell<Option<Rc<RestoreContext>>> = const { RefCell::new(None) };
}

struct RestoreContextGuard(Rc<RestoreContext>);

impl RestoreContextGuard {
    fn enter(deadline: Instant, valid: impl Fn() -> bool + 'static) -> Self {
        let context = Rc::new(RestoreContext {
            deadline: std::cell::Cell::new(deadline),
            valid: Box::new(valid),
        });
        RESTORE_CONTEXT.with(|current| *current.borrow_mut() = Some(context.clone()));
        Self(context)
    }
}

impl Drop for RestoreContextGuard {
    fn drop(&mut self) {
        RESTORE_CONTEXT.with(|current| *current.borrow_mut() = None);
    }
}

fn get_restore_context() -> Option<Rc<RestoreContext>> {
    RESTORE_CONTEXT.with(|current| current.borrow().clone())
}

fn is_restore_allowed() -> bool {
    !HELPER_COMPLETION_UNKNOWN.load(Ordering::Acquire)
        && get_restore_context()
            .is_none_or(|context| Instant::now() < context.deadline.get() && (context.valid)())
}

fn is_mutation_allowed() -> bool {
    !is_preserving_for_shutdown() && is_restore_allowed()
}

fn has_helper_budget(budget: Duration) -> bool {
    is_restore_allowed()
        && get_restore_context().is_none_or(|context| {
            context.deadline.get().saturating_duration_since(Instant::now()) >= budget
        })
}

extern "C" fn is_capture_query_allowed() -> bool {
    is_mutation_allowed()
}

fn get_capture_outputs() -> Vec<String> {
    let mut deadline = Instant::now() + OUTPUT_VERIFICATION_TIMEOUT;
    if let Some(context) = get_restore_context() {
        deadline = deadline.min(context.deadline.get());
    }
    let timeout = deadline.saturating_duration_since(Instant::now()).as_millis() as u64;
    let mut names = Vec::<String>::new();
    unsafe {
        (host().get_capture_outputs)(
            timeout,
            is_capture_query_allowed,
            (&raw mut names).cast(),
            push_string,
        )
    };
    names
}

#[derive(Default)]
struct State {
    snapshot: Option<Value>,
    snapshot_loaded: bool,
    legacy_record: bool,
    greeter_handoff: bool,
    physical_identities: BTreeMap<String, String>,
    /// identity -> connector
    reservations: BTreeMap<String, String>,
    retained_scales: BTreeMap<String, f64>,
    newly_connected: BTreeSet<String>,
    /// KDE's idle screen-off reconfigures every GPU. On NVIDIA it wedged GSP while only a
    /// retained private output was lit and no client remained, so a layout without lit
    /// physical screens keeps this until restore.
    retained_screen_hold: Option<Hold>,
}

impl State {
    fn clear_ownership(&mut self) {
        self.reservations.clear();
        self.newly_connected.clear();
    }

    fn forget_snapshot(&mut self) {
        self.snapshot = None;
        self.greeter_handoff = false;
        self.physical_identities.clear();
        self.clear_ownership();
        self.retained_screen_hold = None;
    }
}

struct Display {
    state: Mutex<State>,
    cleanup_generation: AtomicU64,
    reset_generation: AtomicU64,
    dispatcher: Dispatcher,
    monitor: Mutex<Monitor>,
}

#[derive(Default)]
struct Monitor {
    worker: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
    stopping: bool,
}

static DISPLAY: LazyLock<Display> = LazyLock::new(|| Display {
    state: Mutex::new(State::default()),
    cleanup_generation: AtomicU64::new(0),
    reset_generation: AtomicU64::new(0),
    dispatcher: Dispatcher::default(),
    monitor: Mutex::new(Monitor::default()),
});

fn lock_state() -> MutexGuard<'static, State> {
    DISPLAY.state.lock().unwrap_or_else(|e| e.into_inner())
}

fn advance_cleanup_generation() -> u64 {
    DISPLAY.cleanup_generation.fetch_add(1, Ordering::AcqRel) + 1
}

type Task = Box<dyn FnOnce(&AtomicBool) + Send>;

struct Request {
    generation: u64,
    due: Instant,
    task: Task,
}

#[derive(Default)]
struct DispatcherState {
    pending: Option<Request>,
    last_generation: u64,
    stopping: bool,
    executing: bool,
    worker: Option<JoinHandle<()>>,
}

/// Serialized, cancellable restore work: a newer generation supersedes the pending one
#[derive(Default)]
struct Dispatcher {
    state: Mutex<DispatcherState>,
    changed: Condvar,
    stop: AtomicBool,
}

impl Dispatcher {
    fn lock(&self) -> MutexGuard<'_, DispatcherState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn submit(&'static self, generation: u64, task: Task, delay: Duration) -> bool {
        let mut state = self.lock();
        if state.stopping || generation <= state.last_generation {
            return false;
        }
        if state.worker.is_none() {
            match thread::Builder::new()
                .name("linux-display-restore".into())
                .spawn(move || self.run())
            {
                Ok(worker) => state.worker = Some(worker),
                Err(_) => return false,
            }
        }
        state.last_generation = generation;
        state.pending = Some(Request { generation, due: Instant::now() + delay, task });
        self.changed.notify_all();
        true
    }

    fn cancel(&self, generation: u64) {
        let mut state = self.lock();
        state.last_generation = state.last_generation.max(generation);
        if state.pending.as_ref().is_some_and(|pending| pending.generation <= generation) {
            state.pending = None;
        }
        self.changed.notify_all();
    }

    fn drain(&self) {
        let state = self.lock();
        drop(
            self.changed
                .wait_while(state, |state| state.pending.is_some() || state.executing)
                .unwrap_or_else(|e| e.into_inner()),
        );
    }

    /// Called after mutation admission closed: an in-flight helper transaction drains to its
    /// deadline first
    fn stop(&self) {
        let worker = {
            let mut state = self.lock();
            state.stopping = true;
            state.pending = None;
            self.stop.store(true, Ordering::Release);
            state.worker.take()
        };
        self.changed.notify_all();
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }

    fn run(&self) {
        let mut state = self.lock();
        while !self.stop.load(Ordering::Acquire) {
            state = self
                .changed
                .wait_while(state, |state| {
                    !self.stop.load(Ordering::Acquire) && state.pending.is_none()
                })
                .unwrap_or_else(|e| e.into_inner());
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            let pending = state.pending.as_ref().unwrap();
            let (generation, due) = (pending.generation, pending.due);
            let is_superseded = |state: &DispatcherState| {
                self.stop.load(Ordering::Acquire)
                    || state.pending.as_ref().is_none_or(|pending| pending.generation != generation)
            };
            state = self
                .changed
                .wait_timeout_while(state, due.saturating_duration_since(Instant::now()), |state| {
                    !is_superseded(state)
                })
                .unwrap_or_else(|e| e.into_inner())
                .0;
            if is_superseded(&state) {
                continue;
            }
            let task = state.pending.take().unwrap().task;
            state.executing = true;
            drop(state);
            if panic::catch_unwind(panic::AssertUnwindSafe(|| task(&self.stop))).is_err() {
                error!("Linux display helper: asynchronous restore failed with an exception.");
            }
            state = self.lock();
            state.executing = false;
            self.changed.notify_all();
        }
    }
}

fn get_doctor_path() -> Option<PathBuf> {
    which::which("kscreen-doctor").ok()
}

fn run_doctor(arguments: &[String], mutating: bool) -> display_power::Reply {
    let failure = |message: &str| display_power::Reply {
        stderr: message.into(),
        ..Default::default()
    };
    let mutation = if mutating {
        match Mutation::begin() {
            Some(mutation) => Some(mutation),
            None => return failure("Exact target borrowers still hold display leases."),
        }
    } else {
        None
    };
    if is_hyprland_kms_session() {
        return failure("KScreen operations are unsupported by the Hyprland KMS backend");
    }
    if !has_helper_budget(HELPER_REPLY_TIMEOUT) {
        return failure("display helper fenced, restore superseded, or insufficient reply budget");
    }
    let Some(executable) = get_doctor_path() else {
        return failure("kscreen-doctor was not found in PATH");
    };
    let brokered = display_power::is_machine_host();
    let executable = executable.to_string_lossy().into_owned();
    let mut argv = if brokered {
        let query = arguments.len() == 1 && arguments[0] == "-j";
        vec![
            "/usr/libexec/vibeshine/vibeshine-session-exec",
            if query { "display-query" } else { "display-apply" },
        ]
    } else {
        vec![executable.as_str()]
    };
    if !brokered || argv[1] == "display-apply" {
        argv.extend(arguments.iter().map(String::as_str));
    }

    let succeeded = || display_power::Reply {
        success: true,
        ..Default::default()
    };
    let mut admission = None;
    if mutating {
        if is_preserving_for_shutdown() {
            return succeeded();
        }
        admission = Some(TOPOLOGY_MUTATION_GATE.read().unwrap_or_else(|e| e.into_inner()));
        if is_preserving_for_shutdown() {
            return succeeded();
        }
    }
    // A concurrent mutation may have fenced helper completion, or the queued restore was
    // superseded, while this one waited for admission
    if !has_helper_budget(HELPER_REPLY_TIMEOUT) {
        return failure("display helper admission superseded or fenced");
    }
    let child = match display_power::spawn(&argv, true) {
        Ok(child) => child,
        Err(e) => return failure(&e.to_string()),
    };
    // Admission closes once the helper exists: shutdown fences later mutations without
    // cancelling this one, which drains up to the reply deadline
    drop(admission);
    let reply = display_power::communicate(child, Instant::now() + HELPER_REPLY_TIMEOUT, brokered);
    if let Some(mutation) = mutation.filter(|_| reply.completion_unknown) {
        mutation.set_unknown();
        HELPER_COMPLETION_UNKNOWN.store(true, Ordering::Release);
        // Published before waiting for admitted work to drain, so new local helpers reject
        // at their final admission check
        drop(TOPOLOGY_MUTATION_GATE.write());
        error!(
            "Linux display helper: completion could not be confirmed; refusing further display mutations until host restart."
        );
    }
    reply
}

fn query_configuration() -> Option<Value> {
    let reply = run_doctor(&["-j".into()], false);
    if !reply.success {
        warn!("Linux private display: unable to query KScreen: {}", reply.stderr);
        return None;
    }
    match serde_json::from_str::<Value>(&reply.stdout) {
        Ok(value) if value["outputs"].is_array() => Some(value),
        Ok(_) => {
            warn!("Linux private display: invalid KScreen JSON: KScreen response has no outputs array");
            None
        }
        Err(e) => {
            warn!("Linux private display: invalid KScreen JSON: {e}");
            None
        }
    }
}

/// KScreen can publish the requested HDR bit before KWin committed the matching output color
/// pipeline: stability requires three consecutive matching observations
fn wait_for_configuration(mut predicate: impl FnMut(&Value) -> bool, require_stability: bool) -> bool {
    let deadline = Instant::now() + OUTPUT_VERIFICATION_TIMEOUT;
    let mut matching = 0;
    loop {
        if !is_restore_allowed() {
            return false;
        }
        let matches = query_configuration().is_some_and(|configuration| predicate(&configuration));
        matching = if matches { matching + 1 } else { 0 };
        if matches && (!require_stability || matching >= 3) {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
        if Instant::now() >= deadline {
            return false;
        }
    }
}

fn get_physical_signature(configuration: &Value) -> Value {
    let Some(values) = configuration["outputs"].as_array() else {
        return Value::Null;
    };
    let mut physical: Vec<&Value> = values
        .iter()
        .filter(|output| {
            output.is_object() && !name(output).is_empty() && !is_managed_connector_name(name(output))
        })
        .collect();
    physical.sort_by_key(|output| name(output));
    Value::Array(physical.into_iter().cloned().collect())
}

fn is_managed_path(path: &Path) -> bool {
    path.to_string_lossy().contains(MANAGED_DEVICE)
}

fn list_drm_entries() -> Vec<(String, PathBuf)> {
    fs::read_dir(DRM_CLASS)
        .map(|entries| {
            entries
                .map_while(Result::ok)
                .map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry.path()))
                .collect()
        })
        .unwrap_or_default()
}

fn discover_managed_outputs() -> Vec<String> {
    let mut result: Vec<String> = list_drm_entries()
        .into_iter()
        .filter(|(file, path)| {
            file.starts_with("card")
                && file.find('-').is_some_and(|separator| separator + 1 < file.len())
                && fs::canonicalize(path).is_ok_and(|resolved| is_managed_path(&resolved))
        })
        .map(|(file, _)| file[file.find('-').unwrap() + 1..].to_owned())
        .collect();
    result.sort();
    result.dedup();
    result
}

fn get_configured_outputs() -> Vec<String> {
    if is_hyprland_kms_session() {
        return Vec::new();
    }
    let configured: Vec<String> =
        serde_json::from_value(get_dd_setting("virtual_display_outputs")).unwrap_or_default();
    if configured.is_empty() { discover_managed_outputs() } else { configured }
}

fn get_private_outputs() -> BTreeSet<String> {
    get_configured_outputs().into_iter().collect()
}

pub fn is_kernel_output(output: &str) -> bool {
    discover_managed_outputs().iter().any(|name| name == output)
}

pub fn is_private_output(output: &str) -> bool {
    get_private_outputs().contains(output)
}

fn get_connector_path(output: &str) -> Option<PathBuf> {
    let suffix = format!("-{output}");
    let mut matching = Vec::new();
    for (file, path) in list_drm_entries() {
        let Some(card) = file.strip_suffix(&suffix) else { continue };
        if !card.strip_prefix("card").is_some_and(|index| {
            !index.is_empty() && index.bytes().all(|c| c.is_ascii_digit())
        }) {
            continue;
        }
        if fs::canonicalize(&path).is_ok_and(|resolved| is_managed_path(&resolved)) {
            return Some(path);
        }
        matching.push(path);
    }
    // A unique physical connector needs no broker ownership check. The broker only knows our
    // Virtual-N pool: asking it about HDMI/DP fails and hides an already active physical
    // output from restore verification
    (matching.len() == 1 && !output.starts_with("Virtual-")).then(|| matching.remove(0))
}

fn read_word(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()?.split_whitespace().next().map(str::to_owned)
}

fn is_connector_connected(output: &str) -> bool {
    get_connector_path(output)
        .and_then(|path| read_word(&path.join("status")))
        .is_some_and(|status| status == "connected")
}

#[derive(Clone, Copy, Default, PartialEq)]
struct ConnectorState {
    known: bool,
    connected: bool,
    dpms_known: bool,
    dpms_on: bool,
}

fn get_connector_state(output: &str, dpms: &BTreeMap<String, Dpms>) -> ConnectorState {
    let Some(path) = get_connector_path(output).filter(|_| !is_kernel_output(output)) else {
        return ConnectorState::default();
    };
    let mut state = ConnectorState::default();
    match read_word(&path.join("status")).as_deref() {
        Some("connected") => state.connected = true,
        Some("disconnected") => {}
        _ => return state,
    }
    state.known = true;
    if let Some(power) = dpms.get(output).filter(|power| power.known) {
        state.dpms_known = true;
        state.dpms_on = power.on;
    } else {
        // Some drivers expose the connector's legacy DPMS state here: a fallback observation,
        // while enabled alone never fabricates a wake
        match read_word(&path.join("dpms")).as_deref() {
            Some("On") => (state.dpms_known, state.dpms_on) = (true, true),
            Some("Off" | "Standby" | "Suspend") => state.dpms_known = true,
            _ => {}
        }
    }
    state
}

fn get_managed_identities() -> BTreeMap<String, String> {
    discover_managed_outputs()
        .into_iter()
        .filter_map(|output| {
            let resolved = fs::canonicalize(get_connector_path(&output)?).ok()?;
            is_managed_path(&resolved).then(|| (output, resolved.to_string_lossy().into_owned()))
        })
        .collect()
}

fn is_managed_identity(output: &str, identity: &str) -> bool {
    get_connector_path(output)
        .and_then(|path| fs::canonicalize(path).ok())
        .is_some_and(|resolved| resolved.to_string_lossy() == identity && is_managed_path(&resolved))
}

fn is_managed_connector_retired(output: &str, identity: &str) -> bool {
    let suffix = format!("-{output}");
    let mut exact = None;
    for (file, path) in list_drm_entries() {
        if !file.starts_with("card") || !file.ends_with(&suffix) {
            continue;
        }
        let Ok(resolved) = fs::canonicalize(&path) else {
            return false;
        };
        if resolved.to_string_lossy() == identity && is_managed_path(&resolved) {
            exact = Some(path);
            break;
        }
    }
    let Some(node) = exact else {
        return true;
    };
    let kernel_disconnected = match read_word(&node.join("status")).as_deref() {
        Some("connected") => false,
        Some("disconnected") => true,
        _ => return false,
    };
    let Some(configuration) = query_configuration() else {
        return false;
    };
    kernel_disconnected && find_output(&configuration, output).is_none_or(|present| !connected(present))
}

/// Whether an EDID advertises PQ and static metadata type 1
fn supports_hdr10(edid: &[u8]) -> bool {
    const BLOCK: usize = 128;
    let is_checksum_valid = |block: &[u8]| block.iter().fold(0u8, |sum, &value| sum.wrapping_add(value)) == 0;
    if edid.len() < BLOCK
        || edid[..8] != [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]
        || !is_checksum_valid(&edid[..BLOCK])
    {
        return false;
    }
    let extensions = (edid[126] as usize).min(edid.len() / BLOCK - 1);
    for extension in 1..=extensions {
        let block = &edid[BLOCK * extension..BLOCK * (extension + 1)];
        if block[0] != 0x02 || !is_checksum_valid(block) {
            continue;
        }
        let end = if block[2] == 0 { 127 } else { (block[2] as usize).min(127) };
        let mut cursor = 4;
        while cursor < end {
            let length = (block[cursor] & 0x1f) as usize;
            let next = cursor + 1 + length;
            if next > end {
                break;
            }
            if block[cursor] >> 5 == 0x07
                && length >= 3
                && block[cursor + 1] == 0x06
                && block[cursor + 2] & (1 << 2) != 0
                && block[cursor + 3] & 1 != 0
            {
                return true;
            }
            cursor = next;
        }
    }
    false
}

fn is_hdr_capable(output: &str) -> bool {
    let Some(path) = get_connector_path(output) else {
        return false;
    };
    if supports_hdr10(&fs::read(path.join("edid")).unwrap_or_default()) {
        return true;
    }
    // Our DRM device has a fixed HDR10 EDID, but exposes no EDID bytes while deliberately
    // disconnected
    fs::canonicalize(path).is_ok_and(|resolved| is_managed_path(&resolved))
}

fn is_broker_socket_ready() -> bool {
    fs::symlink_metadata(CONTROL_SOCKET).is_ok_and(|metadata| {
        metadata.file_type().is_socket() && metadata.uid() == 0 && metadata.mode() & 0o007 == 0
    })
}

fn get_peer_uid(stream: &UnixStream) -> Option<u32> {
    let mut peer: libc::ucred = unsafe { std::mem::zeroed() };
    let mut size = size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut peer).cast(),
            &mut size,
        )
    };
    (result == 0 && size as usize == size_of::<libc::ucred>()).then_some(peer.uid)
}

/// One request line to the root-owned connector broker, answering its reply line. The client
/// waits longer than the broker's five second runtime and one second stop limit, so no timed
/// out mutation outlives the caller's fence.
fn request_broker(request: &str, require_root_peer: bool) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(8);
    let remaining = || {
        Some(deadline.saturating_duration_since(Instant::now()))
            .filter(|left| !left.is_zero())
            .ok_or_else(|| "broker request timed out".to_owned())
    };
    let stream = UnixStream::connect(CONTROL_SOCKET).map_err(|e| e.to_string())?;
    if require_root_peer && get_peer_uid(&stream) != Some(0) {
        return Err("requested-mode broker has an unexpected peer identity".into());
    }
    let mut sent = 0;
    while sent < request.len() {
        stream.set_write_timeout(Some(remaining()?)).map_err(|e| e.to_string())?;
        let count = unsafe {
            libc::send(
                stream.as_raw_fd(),
                request[sent..].as_ptr().cast(),
                request.len() - sent,
                libc::MSG_NOSIGNAL,
            )
        };
        if count > 0 {
            sent += count as usize;
        } else if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return Err(format!("broker request could not be written: {}", std::io::Error::last_os_error()));
        }
    }
    let mut reply = Vec::new();
    while reply.len() <= 128 {
        stream.set_read_timeout(Some(remaining()?)).map_err(|e| e.to_string())?;
        let mut buffer = [0u8; 64];
        match (&stream).read(&mut buffer) {
            Ok(0) => return Err("broker closed without a complete response".into()),
            Ok(count) => reply.extend_from_slice(&buffer[..count]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("broker response was not received: {e}")),
        }
        if let Some(newline) = reply.iter().position(|&c| c == b'\n') {
            if newline + 1 != reply.len() || reply.contains(&b'\r') {
                return Err("malformed broker response".into());
            }
            return Ok(String::from_utf8_lossy(&reply[..newline]).into_owned());
        }
    }
    Err("broker response is too large".into())
}

fn set_connector(output: &str, connect: bool) -> Result<(), String> {
    if !is_managed_connector_name(output) {
        return Err("invalid broker request".into());
    }
    let verb = if connect { "connect" } else { "disconnect" };
    let reply = request_broker(&format!("{verb} {output}\n"), false)?;
    let state = match reply.split_once(' ') {
        Some(("STATUS" | "OK", rest)) if rest == format!("connected {output}") => true,
        Some(("STATUS" | "OK", rest)) if rest == format!("disconnected {output}") => false,
        _ => return Err(format!("protocol_error ({reply})")),
    };
    if state != connect {
        return Err("protocol_error (broker acknowledged the wrong connector state)".into());
    }
    Ok(())
}

fn request_managed_mode(output: &str, width: u32, height: u32, millihz: u32) -> Result<(), String> {
    if !is_managed_connector_name(output)
        || !(64..=8192).contains(&width)
        || !(64..=8192).contains(&height)
        || !(1000..=1_000_000).contains(&millihz)
    {
        return Err("requested mode is outside the managed display limits".into());
    }
    if !is_broker_socket_ready() {
        return Err("root-owned requested-mode broker socket is unavailable".into());
    }
    let payload = format!("{output} {width} {height} {millihz}");
    let reply = request_broker(&format!("mode {payload}\n"), true)?;
    if reply == format!("OK mode {payload}") {
        Ok(())
    } else {
        Err(format!("requested-mode admission rejected: {reply}"))
    }
}

fn set_broker_connected(output: &str, connect: bool) -> bool {
    let Some(mutation) = Mutation::begin() else {
        return false;
    };
    if is_hyprland_kms_session() {
        return false;
    }
    // The control client waits longer than the broker's mutation and stop bound: reserve that
    // whole interval rather than shortening its drain
    if !has_helper_budget(Duration::from_secs(8)) {
        return false;
    }
    let Some(producer) = display_power::acquire_broker_mutation() else {
        return false;
    };
    match set_connector(output, connect) {
        Ok(()) => true,
        Err(detail) => {
            mutation.set_unknown();
            display_power::set_broker_mutation_unknown(&producer);
            error!(
                "Linux private display: broker rejected {} for {output}: {detail}",
                if connect { "connect" } else { "disconnect" }
            );
            false
        }
    }
}

fn connect_managed_output(output: &str) -> bool {
    if is_preserving_for_shutdown() {
        return false;
    }
    let _admission = TOPOLOGY_MUTATION_GATE.read().unwrap_or_else(|e| e.into_inner());
    !is_preserving_for_shutdown() && set_broker_connected(output, true)
}

fn disconnect_managed_output(output: &str) -> bool {
    if is_preserving_for_shutdown() {
        return true;
    }
    let _admission = TOPOLOGY_MUTATION_GATE.read().unwrap_or_else(|e| e.into_inner());
    is_preserving_for_shutdown() || !is_kernel_output(output) || set_broker_connected(output, false)
}

fn execute_configuration(arguments: &[String], operation: &str) -> bool {
    if arguments.is_empty() {
        return true;
    }
    let reply = run_doctor(arguments, true);
    // kscreen-doctor can report a parse or apply failure and still exit successfully
    let reported_failure = |output: &str| {
        ["applying config failed", "Unable to parse arguments:", "Invalid config."]
            .iter()
            .any(|marker| output.contains(marker))
    };
    if !reply.success || reported_failure(&reply.stdout) || reported_failure(&reply.stderr) {
        error!(
            "Linux private display: KScreen {operation} failed: {}{}",
            reply.stdout, reply.stderr
        );
        return false;
    }
    true
}

fn get_modes(output: &Value) -> &[Value] {
    outputs_of(output, "modes")
}

fn outputs_of<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn find_mode<'a>(output: &'a Value, id: &str) -> Option<&'a Value> {
    get_modes(output).iter().find(|mode| text(mode, "id") == id)
}

fn get_mode_refresh(output: &Value, id: &str) -> Option<f64> {
    if id.is_empty() {
        return None;
    }
    let mode = get_modes(output)
        .iter()
        .find(|mode| mode.is_object() && mode.get("id").and_then(Value::as_str) == Some(id))?;
    mode.get("refreshRate")
        .and_then(Value::as_f64)
        .filter(|hz| hz.is_finite() && *hz > 0.0)
}

fn get_current_refresh(output: &Value) -> f64 {
    find_mode(output, text(output, "currentModeId")).map_or(0.0, |mode| number(mode, "refreshRate", 0.0))
}

fn get_size(value: &Value) -> (u32, u32) {
    let size = object(value, "size");
    (integer(size, "width", 0) as u32, integer(size, "height", 0) as u32)
}

fn select_mode(output: &Value, resolution: Option<(u32, u32)>, refresh: Option<f64>) -> String {
    let prefer_highest = refresh.is_some_and(|hz| hz >= 9999.0);
    let mut best = String::new();
    let mut best_score = f64::MAX;
    for mode in get_modes(output) {
        if resolution.is_some_and(|resolution| get_size(mode) != resolution) {
            continue;
        }
        let hz = number(mode, "refreshRate", 0.0);
        let score = match refresh {
            _ if prefer_highest => -hz,
            Some(refresh) => (hz - refresh).abs(),
            None => 0.0,
        };
        if score < best_score {
            best_score = score;
            best = text(mode, "id").to_owned();
        }
    }
    best
}

fn get_mode_size(output: &Value, id: &str) -> (u32, u32) {
    find_mode(output, id).map_or_else(|| get_size(output), get_size)
}

/// Fractional forms of one nominal refresh match; a nearest mode that visibly changes stream
/// pacing doesn't
fn is_refresh_match(available: f64, requested: f64) -> bool {
    available.is_finite() && requested.is_finite() && (available - requested).abs() < 0.2
}

fn is_mode_refresh(output: &Value, id: &str, refresh: f64) -> bool {
    find_mode(output, id).is_some_and(|mode| is_refresh_match(number(mode, "refreshRate", 0.0), refresh))
}

fn admit_requested_mode(
    configuration: &mut Value,
    output: &str,
    resolution: (u32, u32),
    refresh: f64,
) -> bool {
    if !refresh.is_finite() || !(1.0..=1000.0).contains(&refresh) {
        error!("Linux private display: requested refresh is outside the managed display limits: {refresh}");
        return false;
    }
    let (width, height) = resolution;
    let millihz = (refresh * 1000.0).round() as u32;
    info!("Linux private display: requesting {width}x{height}@{millihz} mHz on {output}.");
    {
        let _admission = TOPOLOGY_MUTATION_GATE.read().unwrap_or_else(|e| e.into_inner());
        if !is_mutation_allowed() {
            return false;
        }
        if let Err(detail) = request_managed_mode(output, width, height, millihz) {
            error!("Linux private display: {detail}");
            return false;
        }
    }
    // KWin publishes a mode catalog hotplug asynchronously: a nearby preset or a stale mode id
    // mustn't be selected while the exact request is publishing
    let deadline = Instant::now() + OUTPUT_PUBLICATION_TIMEOUT;
    loop {
        if is_preserving_for_shutdown() {
            return false;
        }
        if let Some(current) = query_configuration()
            && let Some(present) = find_output(&current, output).filter(|present| connected(present))
        {
            let candidate = select_mode(present, Some(resolution), Some(refresh));
            if !candidate.is_empty() && is_mode_refresh(present, &candidate, refresh) {
                *configuration = current;
                return true;
            }
        }
        thread::sleep(Duration::from_millis(50));
        if Instant::now() >= deadline {
            break;
        }
    }
    error!(
        "Linux private display: KScreen did not publish the admitted {width}x{height}@{millihz} mHz mode on {output}."
    );
    false
}

fn get_logical_size(output: &Value) -> (i64, i64) {
    let (width, height) = get_size(output);
    let scale = number(output, "scale", 1.0).max(0.25);
    ((width as f64 / scale).ceil() as i64, (height as f64 / scale).ceil() as i64)
}

fn is_safe_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

/// A persisted or observed topology this code may act on
fn is_valid_topology(snapshot: &Value) -> bool {
    let is_integer_or_absent = |value: &Value, key: &str| value.get(key).is_none_or(Value::is_i64);
    let is_number_or_absent = |value: &Value, key: &str| value.get(key).is_none_or(Value::is_number);
    let is_string_or_absent = |value: &Value, key: &str| value.get(key).is_none_or(Value::is_string);
    let is_size_valid = |value: &Value| {
        value.get("size").is_none_or(Value::is_object)
            && ["width", "height"].iter().all(|key| {
                let size = object(value, "size");
                is_integer_or_absent(size, key) && (0..=65536).contains(&integer(size, key, 0))
            })
    };
    let Some(outputs) = snapshot.get("outputs").and_then(Value::as_array) else {
        return false;
    };
    if outputs.len() > 64 {
        return false;
    }
    let mut names = BTreeSet::new();
    outputs.iter().all(|output| {
        let modes = output.get("modes");
        output.is_object()
            && output.get("enabled").is_some_and(Value::is_boolean)
            && output.get("connected").is_some_and(Value::is_boolean)
            && is_string_or_absent(output, "name")
            && is_safe_identifier(name(output))
            && names.insert(name(output))
            && output.get("hdr").is_none_or(Value::is_boolean)
            && is_number_or_absent(output, "scale")
            && (0.25..=5.0).contains(&number(output, "scale", 1.0))
            && is_number_or_absent(output, "rotation")
            && [1, 2, 4, 8, 16, 32, 64, 128].contains(&integer(output, "rotation", 1))
            && is_number_or_absent(output, "priority")
            && (0..=64).contains(&integer(output, "priority", 0))
            && output.get("pos").is_none_or(Value::is_object)
            && ["x", "y"].iter().all(|key| {
                let position = object(output, "pos");
                is_integer_or_absent(position, key) && (-1_000_000..=1_000_000).contains(&integer(position, key, 0))
            })
            && is_string_or_absent(output, "currentModeId")
            && (text(output, "currentModeId").is_empty() || is_safe_identifier(text(output, "currentModeId")))
            && modes.is_none_or(|modes| modes.as_array().is_some_and(|modes| modes.len() <= 1024))
            && get_modes(output).iter().all(|mode| {
                mode.is_object()
                    && is_string_or_absent(mode, "id")
                    && is_safe_identifier(text(mode, "id"))
                    && is_number_or_absent(mode, "refreshRate")
                    && (0.0..=10000.0).contains(&number(mode, "refreshRate", 0.0))
                    && is_size_valid(mode)
            })
            && is_size_valid(output)
    })
}

/// Streaming connectors never belong to the physical desktop restore contract
fn get_physical_topology(mut configuration: Value) -> Value {
    if let Some(outputs) = configuration["outputs"].as_array_mut() {
        outputs.retain(|output| !is_managed_connector_name(name(output)));
    }
    configuration
}

fn get_baseline(configuration: Value) -> Value {
    let mut configuration = get_physical_topology(configuration);
    if let Some(outputs) = configuration["outputs"].as_array_mut() {
        for output in outputs.iter_mut().filter(|output| !connected(output)) {
            output["enabled"] = json!(false);
        }
    }
    configuration
}

struct Decoded {
    topology: Value,
    restore_pending: bool,
    legacy_record: bool,
}

fn decode_snapshot(contents: &str, owner: &str) -> Option<Decoded> {
    if contents.len() > 1024 * 1024 {
        return None;
    }
    let saved: Value = serde_json::from_str(contents).ok()?;
    if saved.get("version").and_then(Value::as_i64) != Some(1)
        || saved.get("owner").and_then(Value::as_str) != Some(owner)
        || !is_valid_topology(&saved["topology"])
        || saved.get("restore_pending").is_some_and(|pending| !pending.is_boolean())
    {
        return None;
    }
    // Records predating the intent flag may describe an orphan stream: they keep their
    // recovery behavior until an idle refresh replaces them. Virtual outputs captured by them
    // are dropped, never becoming restore targets.
    Some(Decoded {
        topology: get_physical_topology(saved["topology"].clone()),
        restore_pending: saved.get("restore_pending").is_none_or(|pending| pending == true),
        legacy_record: saved.get("restore_pending").is_none(),
    })
}

fn is_idle(configuration: &Value, private_outputs: &BTreeSet<String>, reserved: bool) -> bool {
    !reserved
        && !outputs(configuration)
            .iter()
            .any(|output| connected(output) && private_outputs.contains(name(output)))
}

/// Refreshes an idle baseline before snapshot gating, so an old failed restore can't freeze
/// idle preferences
fn capture_snapshot(
    snapshot: &mut Option<Value>,
    current: &Value,
    private_outputs: &BTreeSet<String>,
    reserved: bool,
    persist: impl FnOnce(&Value) -> bool,
) -> bool {
    if snapshot.is_some() && !is_idle(current, private_outputs, reserved) {
        return true;
    }
    if !is_valid_topology(current) {
        return false;
    }
    let replacement = get_baseline(current.clone());
    if !is_valid_topology(&replacement) || !persist(&replacement) {
        return false;
    }
    *snapshot = Some(replacement);
    true
}

fn get_live_fallback(current: &Value) -> Option<Value> {
    (is_valid_topology(current) && is_physical_active(current)).then(|| get_baseline(current.clone()))
}

/// Resolves a saved mode against the current catalog without trusting a reused identifier
fn select_restore_mode(saved: &Value, present: Option<&Value>) -> Option<String> {
    let saved_id = text(saved, "currentModeId");
    let present = present?;
    if saved_id.is_empty() {
        return None;
    }
    let current_modes = present.get("modes")?.as_array()?;
    let get_pixels = |value: &Value| {
        let size = value.get("size").filter(|size| size.is_object())?;
        let (width, height) = (integer(size, "width", 0), integer(size, "height", 0));
        (width > 0 && height > 0).then_some((width, height))
    };
    let get_rate = |mode: &Value| {
        let rate = number(mode, "refreshRate", 0.0);
        (rate.is_finite() && rate > 0.0).then_some(rate)
    };
    let mut saved_size = get_pixels(saved);
    let mut saved_refresh = None;
    if let Some(mode) = get_modes(saved).iter().find(|mode| text(mode, "id") == saved_id) {
        // Output geometry can be rotated or scaled; the catalog has the pixel dimensions
        if let Some(pixels) = get_pixels(mode) {
            saved_size = Some(pixels);
        }
        saved_refresh = get_rate(mode);
    }
    let matches = |mode: &Value| {
        saved_size.is_none_or(|size| get_pixels(mode) == Some(size))
            && saved_refresh.is_none_or(|saved| get_rate(mode).is_some_and(|rate| (rate - saved).abs() < 0.2))
    };
    if current_modes.iter().any(|mode| text(mode, "id") == saved_id && matches(mode)) {
        return Some(saved_id.to_owned());
    }
    // A different identifier needs complete semantic evidence
    if saved_size.is_none() || saved_refresh.is_none() {
        return None;
    }
    current_modes
        .iter()
        .find(|mode| !text(mode, "id").is_empty() && matches(mode))
        .map(|mode| text(mode, "id").to_owned())
}

/// Only a desired output published by both KScreen and capture can survive retirement
fn select_capture_ready_guard(
    current: &Value,
    desired: &BTreeSet<String>,
    capture_outputs: &[String],
) -> Option<String> {
    outputs(current)
        .iter()
        .find(|output| {
            desired.contains(name(output))
                && is_active(output)
                && capture_outputs.iter().any(|capture| capture == name(output))
        })
        .map(|output| name(output).to_owned())
}

/// Revalidates a published survivor right before disabling an active scanout
fn retire_with_capture_guard(
    retiring_active_scanout: bool,
    find_guard: impl FnOnce() -> Option<String>,
    is_guard_active: impl FnOnce(&str) -> bool,
    retire: impl FnOnce() -> bool,
) -> bool {
    if !is_mutation_allowed() {
        return false;
    }
    if retiring_active_scanout {
        let Some(guard) = find_guard() else {
            return false;
        };
        if !is_mutation_allowed() || !is_guard_active(&guard) {
            return false;
        }
    }
    is_mutation_allowed() && retire()
}

/// Activation checks allow retiring outputs: KWin renumbers priorities while a retiring
/// private output still holds a slot, so saved priorities and disables are only enforced once
/// the output set settled
fn is_snapshot_match(snapshot: &Value, current: &Value, is_final: bool) -> bool {
    outputs(snapshot).iter().all(|saved| {
        let output = outputs(current).iter().find(|present| name(present) == name(saved));
        let active = output.is_some_and(is_active);
        if !enabled(saved) {
            return !is_final || !active;
        }
        let Some(output) = output.filter(|_| active) else {
            return false;
        };
        let saved_mode = text(saved, "currentModeId");
        let saved_size = object(saved, "size");
        let known_size =
            saved_size.is_object() && integer(saved_size, "width", 0) > 0 && integer(saved_size, "height", 0) > 0;
        let saved_refresh = get_current_refresh(saved);
        let current_refresh = get_current_refresh(output);
        let known_refresh = saved_refresh.is_finite() && saved_refresh > 0.0;
        let size_matches = !known_size || saved_size == object(output, "size");
        let refresh_matches = !known_refresh
            || (current_refresh.is_finite()
                && current_refresh > 0.0
                && (saved_refresh - current_refresh).abs() < 0.2);
        let exact_mode = !saved_mode.is_empty() && text(output, "currentModeId") == saved_mode;
        let equivalent_mode = known_size && known_refresh && size_matches && refresh_matches;
        // Equal identifiers can't bypass saved semantic evidence
        (exact_mode || equivalent_mode)
            && size_matches
            && refresh_matches
            && (number(saved, "scale", 1.0) - number(output, "scale", 1.0)).abs() < 0.01
            && object(saved, "pos") == object(output, "pos")
            && integer(saved, "rotation", 1) == integer(output, "rotation", 1)
            && (!is_final || integer(saved, "priority", 0) == integer(output, "priority", 0))
            && (saved.get("hdr").is_none() || flag(saved, "hdr") == flag(output, "hdr"))
    })
}

#[derive(Default)]
struct Phased {
    activate: Vec<String>,
    deactivate: Vec<String>,
    guard_activate: Vec<String>,
    guard_output: Option<String>,
}

fn get_activation_arguments(saved: &Value, present: Option<&Value>, output: &str) -> Vec<String> {
    let Some(mode) = select_restore_mode(saved, present) else {
        warn!(
            "Linux private display: no current mode can verify the saved configuration for {output}; retaining the saved output for later recovery."
        );
        return Vec::new();
    };
    let prefix = format!("output.{output}.");
    let mut arguments = vec![format!("{prefix}enable"), format!("{prefix}mode.{mode}")];
    // KScreen serializes Output::Rotation as flags, while the doctor takes names
    let rotation = match integer(saved, "rotation", 1) {
        1 => Some("none"),
        2 => Some("left"),
        4 => Some("inverted"),
        8 => Some("right"),
        16 => Some("flipped"),
        32 => Some("flipped90"),
        64 => Some("flipped180"),
        128 => Some("flipped270"),
        _ => None,
    };
    if let Some(rotation) = rotation {
        arguments.push(format!("{prefix}rotation.{rotation}"));
    }
    arguments.push(format!("{prefix}scale.{}", format_float(number(saved, "scale", 1.0))));
    let pos = object(saved, "pos");
    arguments.push(format!("{prefix}position.{},{}", integer(pos, "x", 0), integer(pos, "y", 0)));
    let priority = integer(saved, "priority", 0);
    if priority > 0 {
        arguments.push(format!("{prefix}priority.{priority}"));
    }
    if saved.get("hdr").is_some() && is_hdr_capable(output) {
        let state = if flag(saved, "hdr") { "enable" } else { "disable" };
        arguments.push(format!("{prefix}hdr.{state}"));
    }
    arguments
}

fn plan_restore(snapshot: &Value, current: &Value, retiring: &BTreeSet<String>) -> Phased {
    let private_outputs = get_private_outputs();
    let mut phased = Phased::default();
    let mut snapshot_names = BTreeSet::new();
    for saved in outputs(snapshot) {
        let output = name(saved);
        if output.is_empty() {
            continue;
        }
        snapshot_names.insert(output);
        if is_managed_connector_name(output) {
            continue;
        }
        let Some(present) = find_output(current, output).filter(|present| connected(present)) else {
            continue;
        };
        if !enabled(saved) {
            phased.deactivate.push(format!("output.{output}.disable"));
            continue;
        }
        let activation = get_activation_arguments(saved, Some(present), output);
        if activation.is_empty() {
            continue;
        }
        // Only a physical desktop output can guard baseline restoration
        if phased.guard_output.is_none() && !retiring.contains(output) {
            phased.guard_output = Some(output.to_owned());
            phased.guard_activate = activation.clone();
        }
        phased.activate.extend(activation);
    }
    if !phased.activate.is_empty() {
        for output in private_outputs.iter().filter(|output| !snapshot_names.contains(output.as_str())) {
            if find_output(current, output).is_some_and(connected) {
                phased.deactivate.push(format!("output.{output}.disable"));
            }
        }
    }
    phased
}

fn wait_for_snapshot(snapshot: &Value, is_final: bool) -> bool {
    wait_for_configuration(|current| is_snapshot_match(snapshot, current, is_final), is_final)
}

fn wait_for_capture(output: &str) -> bool {
    let deadline = Instant::now() + OUTPUT_VERIFICATION_TIMEOUT;
    loop {
        if !is_restore_allowed() {
            return false;
        }
        if get_capture_outputs().iter().any(|name| name == output) {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
        if Instant::now() >= deadline {
            return false;
        }
    }
}

fn get_client_identity(client: &str) -> String {
    format!("client:{client}")
}

fn get_retained_scale(state: &mut State, identity: &str) -> Option<f64> {
    if let Some(&scale) = state.retained_scales.get(identity) {
        return Some(scale);
    }
    let mut scale = 0.0;
    let identity_text = to_cstring(identity);
    if !unsafe { (host().load_scale)(identity_text.as_ptr(), &mut scale) } {
        return None;
    }
    state.retained_scales.insert(identity.to_owned(), scale);
    Some(scale)
}

fn remember_scale(state: &mut State, identity: &str, output: Option<&Value>) {
    let Some(output) = output.filter(|output| is_active(output)) else {
        return;
    };
    let scale = number(output, "scale", 0.0);
    if !scale.is_finite() || !(0.25..=5.0).contains(&scale) {
        return;
    }
    state.retained_scales.insert(identity.to_owned(), scale);
    let identity = to_cstring(identity);
    unsafe { (host().save_scale)(identity.as_ptr(), scale) };
}

fn remember_reserved_scales(state: &mut State, configuration: &Value) {
    let reservations: Vec<(String, String)> = state.reservations.clone().into_iter().collect();
    for (identity, output) in reservations {
        remember_scale(state, &identity, find_output(configuration, &output));
    }
}

fn get_snapshot_owner() -> String {
    let uid = std::env::var("VIBESHINE_SESSION_UID")
        .unwrap_or_else(|_| unsafe { libc::getuid() }.to_string());
    let role = std::env::var("VIBESHINE_SESSION_ROLE").unwrap_or_else(|_| "standalone".into());
    format!("{uid}:{role}")
}

#[derive(Default)]
struct HandoffContext {
    machine_host: bool,
    boot_id: String,
    role: String,
    generation: u64,
}

fn get_handoff_context() -> HandoffContext {
    let mut context = HandoffContext {
        machine_host: std::env::var_os("VIBESHINE_MACHINE_HOST").is_some_and(|value| value == "1"),
        role: std::env::var("VIBESHINE_SESSION_ROLE").unwrap_or_default(),
        ..Default::default()
    };
    let Some(generation) = std::env::var("VIBESHINE_SESSION_GENERATION").ok().filter(|_| context.machine_host)
    else {
        return context;
    };
    context.generation = generation
        .bytes()
        .all(|c| c.is_ascii_digit())
        .then(|| generation.parse().ok())
        .flatten()
        .unwrap_or(0);
    context.boot_id = read_word(Path::new("/proc/sys/kernel/random/boot_id")).unwrap_or_default();
    context
}

fn get_physical_identities(configuration: &Value) -> BTreeMap<String, String> {
    outputs(configuration)
        .iter()
        .filter(|output| connected(output) && !is_managed_connector_name(name(output)))
        .filter_map(|output| {
            let path = get_connector_path(name(output))?;
            let resolved = fs::canonicalize(&path).ok()?;
            let edid = fs::read(path.join("edid")).ok()?;
            (128..=4096).contains(&edid.len()).then(|| {
                (name(output).to_owned(), format!("{}:{}", resolved.to_string_lossy(), hex::encode(edid)))
            })
        })
        .collect()
}

fn persist_snapshot(
    snapshot: &Value,
    restore_pending: bool,
    greeter_handoff: bool,
    identities: Option<&BTreeMap<String, String>>,
) -> bool {
    let mut record = json!({
        "version": 1,
        "owner": get_snapshot_owner(),
        "restore_pending": restore_pending,
        "topology": snapshot,
    });
    let context = get_handoff_context();
    if context.machine_host && context.generation != 0 && !context.boot_id.is_empty() {
        let identities = identities.cloned().unwrap_or_else(|| get_physical_identities(snapshot));
        record["machine_handoff"] = json!({
            "boot_id": context.boot_id,
            "generation": context.generation,
            "role": context.role,
            "physical_identities": identities,
        });
    }
    if greeter_handoff {
        record["greeter_handoff"] = json!(true);
    }
    save_snapshot_record(Some(&record.to_string()))
}

fn save_snapshot_record(record: Option<&str>) -> bool {
    let record = record.map(to_cstring);
    unsafe { (host().save_snapshot)(record.as_ref().map_or(ptr::null(), |record| record.as_ptr())) }
}

fn load_snapshot_record() -> Option<String> {
    let mut strings = Vec::<String>::new();
    unsafe { (host().load_snapshot)((&raw mut strings).cast(), push_string) }
        .then(|| strings.concat())
}

fn get_handoff_identities(record: &Value) -> Option<BTreeMap<String, String>> {
    BTreeMap::deserialize(&record["machine_handoff"]["physical_identities"]).ok()
}

fn get_handoff_generation(record: &Value, context: &HandoffContext) -> Option<()> {
    let handoff = record.get("machine_handoff").filter(|handoff| handoff.is_object())?;
    let previous = handoff.get("generation")?.as_u64()?;
    (text(handoff, "role") == "greeter"
        && text(handoff, "boot_id") == context.boot_id
        && previous != 0
        && previous != u64::MAX
        && previous + 1 == context.generation)
        .then_some(())
}

/// Saved enabled physical outputs keep the identities their pending intent was captured with
fn are_physical_identities_matching(
    snapshot: &Value,
    current: &Value,
    saved: &BTreeMap<String, String>,
    observed: &BTreeMap<String, String>,
) -> bool {
    let mut guard = false;
    for output in outputs(snapshot) {
        let output_name = name(output);
        if !enabled(output) || is_managed_connector_name(output_name) {
            continue;
        }
        let Some(present) = outputs(current)
            .iter()
            .find(|present| name(present) == output_name && connected(present))
        else {
            continue;
        };
        match (saved.get(output_name), observed.get(output_name)) {
            (Some(expected), Some(actual))
                if !expected.is_empty()
                    && expected == actual
                    && select_restore_mode(output, Some(present)).is_some() => {}
            _ => return false,
        }
        guard = true;
    }
    guard
}

/// A controller rebind to the same greeter advances its pending record by exactly one
/// generation, without replacing the pre-mutation identities
fn refresh_greeter_generation(
    contents: &str,
    owner: &str,
    context: &HandoffContext,
    current: &Value,
    identities: &BTreeMap<String, String>,
) -> Option<Value> {
    if !context.machine_host
        || context.role != "greeter"
        || !owner.ends_with(":greeter")
        || context.boot_id.is_empty()
        || context.generation == 0
        || !is_valid_topology(current)
    {
        return None;
    }
    let decoded = decode_snapshot(contents, owner).filter(|decoded| decoded.restore_pending)?;
    let mut record: Value = serde_json::from_str(contents).ok()?;
    get_handoff_generation(&record, context)?;
    let saved = get_handoff_identities(&record)?;
    if !are_physical_identities_matching(&decoded.topology, current, &saved, identities) {
        return None;
    }
    record["machine_handoff"]["generation"] = json!(context.generation);
    Some(record)
}

/// Owner decoding stays strict: only the immediately succeeding machine desktop adopts a
/// greeter's unfinished, same-boot mutation
fn adopt_greeter_snapshot(
    contents: &str,
    owner: &str,
    context: &HandoffContext,
    current: &Value,
    managed: &BTreeSet<String>,
    identities: &BTreeMap<String, String>,
) -> Option<Value> {
    if !context.machine_host
        || context.role != "desktop"
        || context.boot_id.is_empty()
        || context.generation == 0
        || !is_valid_topology(current)
        || contents.len() > 1024 * 1024
    {
        return None;
    }
    let record: Value = serde_json::from_str(contents).ok()?;
    let previous_owner = record.get("owner").and_then(Value::as_str)?;
    if previous_owner == owner
        || !owner.ends_with(":desktop")
        || !previous_owner.ends_with(":greeter")
        || record.get("restore_pending") != Some(&json!(true))
    {
        return None;
    }
    let decoded = decode_snapshot(contents, previous_owner).filter(|decoded| decoded.restore_pending)?;
    get_handoff_generation(&record, context)?;
    let mut orphan = false;
    for output in outputs(current).iter().filter(|output| connected(output)) {
        let output_name = name(output);
        if !is_managed_connector_name(output_name) && enabled(output) {
            return None;
        }
        orphan |= managed.contains(output_name) && is_managed_connector_name(output_name);
    }
    let saved = get_handoff_identities(&record)?;
    (orphan && are_physical_identities_matching(&decoded.topology, current, &saved, identities))
        .then_some(decoded.topology)
}

fn load_snapshot_if_needed(state: &mut State) -> bool {
    if state.snapshot_loaded {
        return true;
    }
    state.snapshot_loaded = true;
    let Some(saved) = load_snapshot_record() else {
        return true;
    };
    let owner = get_snapshot_owner();
    let Some(decoded) = decode_snapshot(&saved, &owner) else {
        let adopted = query_configuration().and_then(|current| {
            adopt_greeter_snapshot(
                &saved,
                &owner,
                &get_handoff_context(),
                &current,
                &discover_managed_outputs().into_iter().collect(),
                &get_physical_identities(&current),
            )
        });
        let Some(snapshot) = adopted else {
            warn!("Linux private display: ignoring unusable or different-session saved topology.");
            return true;
        };
        let record: Value = serde_json::from_str(&saved).unwrap_or_default();
        let identities = get_handoff_identities(&record).unwrap_or_default();
        // Durable intent is rebound before a new session can acquire outputs, with the
        // identities validated above: a fresh EDID read mustn't bless a replacement monitor
        // with the greeter's layout
        if !persist_snapshot(&snapshot, true, true, Some(&identities)) {
            state.snapshot_loaded = false;
            error!("Linux private display: cannot persist the greeter topology handoff; refusing display acquisition.");
            return false;
        }
        state.snapshot = Some(snapshot);
        state.greeter_handoff = true;
        state.physical_identities = identities;
        info!("Linux private display: adopted pending physical topology from the preceding machine greeter.");
        return true;
    };
    state.legacy_record = decoded.legacy_record;
    if !decoded.restore_pending {
        return true;
    }
    let context = get_handoff_context();
    if context.machine_host && context.role == "greeter" {
        let refreshed = query_configuration().and_then(|current| {
            refresh_greeter_generation(&saved, &owner, &context, &current, &get_physical_identities(&current))
        });
        if refreshed.is_some_and(|record| !save_snapshot_record(Some(&record.to_string()))) {
            state.snapshot_loaded = false;
            error!("Linux private display: cannot persist the rebound greeter generation; refusing display acquisition.");
            return false;
        }
    }
    let record: Value = serde_json::from_str(&saved).unwrap_or_default();
    let greeter_handoff = record.get("greeter_handoff") == Some(&json!(true));
    let mut identities = BTreeMap::new();
    if greeter_handoff {
        let Some(saved_identities) = get_handoff_identities(&record) else {
            state.snapshot_loaded = false;
            error!("Linux private display: invalid persisted greeter handoff identities; refusing display acquisition.");
            return false;
        };
        identities = saved_identities;
    }
    state.snapshot = Some(decoded.topology);
    state.greeter_handoff = greeter_handoff;
    state.physical_identities = identities;
    true
}

fn snapshot_configuration_if_needed(state: &mut State, configuration: &Value) -> bool {
    if !load_snapshot_if_needed(state) {
        return false;
    }
    // Connector retirement isn't restoration: an adopted pending baseline survives an
    // all-disabled desktop even after its orphan vanished
    if state.greeter_handoff
        && state.snapshot.is_some()
        && (!is_valid_topology(configuration) || !is_physical_active(configuration))
    {
        if is_valid_topology(configuration) {
            return true;
        }
        error!("Linux private display: cannot persist the desktop before changing outputs.");
        return false;
    }
    let mut refreshed = false;
    let reserved = !state.reservations.is_empty();
    if !capture_snapshot(&mut state.snapshot, configuration, &get_private_outputs(), reserved, |snapshot| {
        refreshed = persist_snapshot(snapshot, true, false, None);
        refreshed
    }) {
        error!("Linux private display: cannot persist the desktop before changing outputs.");
        return false;
    }
    if refreshed {
        state.greeter_handoff = false;
        state.physical_identities.clear();
    }
    true
}

fn restore_after_failed_preparation() {
    let dd = config::get_setting("video", "dd");
    let paused_secs = dd["paused_virtual_display_timeout_secs"].as_i64().unwrap_or(0);
    let delay = if (host().is_app_running)() && dd["config_revert_on_disconnect"] != true {
        if paused_secs <= 0 {
            return;
        }
        Duration::from_secs(paused_secs as u64)
    } else {
        Duration::from_millis(dd["config_revert_delay"].as_u64().unwrap_or(0))
    };
    schedule_revert(delay, "failed display preparation".into());
}

enum Connection {
    Failed,
    Published,
    PublicationFailed,
}

fn connect_reserved(state: &mut State, output: &str) -> Connection {
    // Idle preferences are refreshed and ownership persisted before the hotplug, which can
    // itself change the desktop
    if query_configuration()
        .is_none_or(|configuration| !snapshot_configuration_if_needed(state, &configuration))
    {
        error!("Linux private display: cannot save the desktop before connecting {output}.");
        return Connection::Failed;
    }
    if state.snapshot.is_none() || !connect_managed_output(output) {
        return Connection::Failed;
    }
    let published = {
        let deadline = Instant::now() + OUTPUT_PUBLICATION_TIMEOUT;
        loop {
            if query_configuration()
                .is_some_and(|configuration| find_output(&configuration, output).is_some_and(connected))
            {
                break true;
            }
            thread::sleep(Duration::from_millis(50));
            if Instant::now() >= deadline {
                break false;
            }
        }
    };
    if published {
        return Connection::Published;
    }
    // After an acknowledged hotplug the compositor may already use the connector as the only
    // live scanout: it and the snapshot stay for guarded restoration, never an unverified
    // rollback disconnect
    error!(
        "Linux private display: {output} did not publish in KScreen after broker connection; preserving the admitted connector and saved topology for guarded restoration."
    );
    Connection::PublicationFailed
}

fn reserve_output(
    state: &mut State,
    identity: &str,
    no_active_sessions: bool,
    reuse_active_reservation: bool,
) -> Option<String> {
    if let Some(existing) = state.reservations.get(identity).cloned() {
        if query_configuration()
            .is_some_and(|configuration| find_output(&configuration, &existing).is_some_and(connected))
        {
            return Some(existing);
        }
        if is_kernel_output(&existing) {
            match connect_reserved(state, &existing) {
                Connection::Failed => {}
                connection => {
                    state.newly_connected.insert(identity.to_owned());
                    // The acknowledged hotplug may already be the only live scanout: ownership
                    // stays for guarded recovery and no other connector is tried
                    return matches!(connection, Connection::Published).then_some(existing);
                }
            }
        }
        state.reservations.remove(identity);
    }

    // A Linux compositor owns one global desktop topology: while another stream is active
    // its private desktop is captured rather than modesetting a second connector, which would
    // break the first stream's exclusive layout
    if reuse_active_reservation
        && !no_active_sessions
        && let Some(active) = state.reservations.values().next().cloned()
        && query_configuration()
            .is_some_and(|configuration| find_output(&configuration, &active).is_some_and(is_active))
    {
        state.reservations.insert(identity.to_owned(), active.clone());
        return Some(active);
    }

    let used: BTreeSet<String> = state.reservations.values().cloned().collect();
    for candidate in get_configured_outputs().into_iter().filter(|candidate| !used.contains(candidate)) {
        if is_kernel_output(&candidate) {
            match connect_reserved(state, &candidate) {
                Connection::Failed => continue,
                connection => {
                    state.reservations.insert(identity.to_owned(), candidate.clone());
                    state.newly_connected.insert(identity.to_owned());
                    return matches!(connection, Connection::Published).then_some(candidate);
                }
            }
        }
        if query_configuration()
            .is_some_and(|configuration| find_output(&configuration, &candidate).is_some_and(connected))
        {
            state.reservations.insert(identity.to_owned(), candidate.clone());
            return Some(candidate);
        }
    }
    None
}

fn get_physical_active_names(configuration: &Value, private_outputs: &BTreeSet<String>) -> BTreeSet<String> {
    outputs(configuration)
        .iter()
        .filter(|output| is_active(output) && !private_outputs.contains(name(output)))
        .map(|output| name(output).to_owned())
        .collect()
}

fn is_output_active(output: &str) -> bool {
    query_configuration().is_some_and(|current| find_output(&current, output).is_some_and(is_active))
}

/// Disables private outputs left enabled after a compositor or service crash
fn initialize_desktop() -> bool {
    let Some(_mutation) = Mutation::begin() else {
        return false;
    };
    if is_preserving_for_shutdown() {
        return false;
    }
    let private_outputs = get_private_outputs();
    if private_outputs.is_empty() {
        info!("Linux private display: no managed or explicitly reserved outputs are provisioned.");
        return false;
    }
    let Some(configuration) = query_configuration() else {
        return false;
    };
    let mut state = lock_state();
    if !load_snapshot_if_needed(&mut state) {
        return false;
    }
    // Fieldless records mixed idle preferences and restore intent: they keep their prior
    // active-private recovery condition, while an explicit pending marker survives every
    // connector retirement stage
    if state.legacy_record
        && state.snapshot.is_some()
        && !outputs(&configuration)
            .iter()
            .any(|output| is_active(output) && private_outputs.contains(name(output)))
    {
        state.snapshot = None;
    }
    if state.snapshot.is_some() {
        // Hot-unplug can precede KWin's final baseline reapply: the durable marker owns that
        // unfinished restore even after every private output disconnected
        drop(state);
        schedule_revert(Duration::ZERO, "recover saved topology after host restart".into());
        info!("Linux private display: queued saved topology recovery for the current session.");
        return true;
    }
    if is_idle(&configuration, &private_outputs, false)
        && !capture_snapshot(&mut None, &configuration, &private_outputs, false, |snapshot| {
            persist_snapshot(snapshot, false, false, None)
        })
    {
        return false;
    }

    // A normal idle pool is dormant, but a restart may follow a failed compositor handoff:
    // the last framebuffer the capture backend can enumerate is never hot-unplugged
    let managed_outputs = discover_managed_outputs();
    let mut preserved = BTreeSet::new();
    for output in &managed_outputs {
        // Each hotplug may load a different remembered KWin topology
        let Some(configuration) = query_configuration() else {
            return false;
        };
        if !find_output(&configuration, output).is_some_and(connected) {
            continue;
        }
        let capture_outputs = get_capture_outputs();
        let physical = get_physical_active_names(&configuration, &private_outputs);
        let Some(guard) = select_capture_ready_guard(&configuration, &physical, &capture_outputs) else {
            preserved.insert(output.clone());
            warn!(
                "Linux private display: preserving connected {output} during startup because no physical capture output is ready."
            );
            continue;
        };
        if !retire_with_capture_guard(true, || Some(guard), is_output_active, || {
            disconnect_managed_output(output)
        }) {
            error!("Linux private display: could not safely disconnect stale pool output {output}.");
            return false;
        }
        if !wait_for_configuration(|current| find_output(current, output).is_none_or(|present| !connected(present)), true) {
            error!("Linux private display: startup hotplug did not settle for {output}; preserving remaining connectors.");
            return false;
        }
    }

    let Some(configuration) = query_configuration() else {
        return false;
    };
    let physical = get_physical_active_names(&configuration, &private_outputs);
    if !physical.is_empty() {
        // Managed connectors were already hot-unplugged; KScreen can briefly keep a stale
        // object for them, which mustn't get a modeset
        let disable: Vec<String> = private_outputs
            .iter()
            .filter(|output| !preserved.contains(*output) && !managed_outputs.contains(output))
            .filter(|output| find_output(&configuration, output).is_some_and(is_active))
            .map(|output| format!("output.{output}.disable"))
            .collect();
        if !disable.is_empty()
            && !retire_with_capture_guard(
                true,
                || {
                    let current = query_configuration()?;
                    select_capture_ready_guard(&current, &physical, &get_capture_outputs())
                },
                is_output_active,
                || execute_configuration(&disable, "startup cleanup"),
            )
        {
            return false;
        }
    }
    info!("Linux private display: ready with {} private output(s).", private_outputs.len());
    true
}

/// A launch session's display fields, as glue copies them in and back out
#[repr(C)]
pub struct Session {
    pub id: u32,
    pub client_name: *const c_char,
    pub client_uuid: *const c_char,
    pub owner_uuid: *const c_char,
    pub unique_id: *const c_char,
    /// config::video_t::virtual_display_mode_e and virtual_display_layout_e, session overrides applied
    pub mode: u8,
    pub layout: u8,
    /// -1 none
    pub client_virtual_override: i8,
    pub client_requests_virtual: bool,
    /// null without an override
    pub output_name_override: *const c_char,
    /// the override, else output_name
    pub requested_output: *const c_char,
    pub hdr_requested: bool,
    pub hdr_capture_required: bool,
    pub width: i32,
    pub height: i32,
    pub fps: i32,
    /// 0 without a resolution override
    pub override_width: i32,
    pub override_height: i32,
    pub client_display_mode_override: bool,
    pub client_display_refresh_millihz: u32,
    /// 0 none
    pub framegen_refresh_rate: i32,
    pub framegen_refresh_millihz: u32,
    /// proc::display_policy::effective_preparation
    pub preparation: u8,
    pub rtx_hdr: bool,
    pub virtual_display: bool,
    pub virtual_display_failed: bool,
    pub recreated_on_demand: bool,
    pub needs_resume_apply: bool,
    pub force_sdr: bool,
    pub device_id: *const c_char,
    /// -1 none
    pub hdr_enabled: i8,
    /// out: 0 keep, 1 reset, 2 now
    pub ready_since: u8,
    pub has_power_guard: bool,
    /// out: a new rust_display_power hold
    pub power_guard: *mut c_void,
    /// out: the virtual display mode override becomes disabled
    pub disable_mode_override: bool,
    /// out: the output name override becomes the prepared output
    pub set_output_override: bool,
}

const MODE_DISABLED: u8 = 0;
const MODE_SHARED: u8 = 2;

fn get_str<'a>(text: *const c_char) -> std::borrow::Cow<'a, str> {
    if text.is_null() {
        return "".into();
    }
    unsafe { std::ffi::CStr::from_ptr(text) }.to_string_lossy()
}

impl Session {
    fn get_reservation_identity(&self) -> String {
        if self.mode == MODE_SHARED {
            return "shared".into();
        }
        [&self.owner_uuid, &self.client_uuid, &self.unique_id]
            .into_iter()
            .map(|id| get_str(*id))
            .find(|id| !id.is_empty())
            .map_or_else(|| format!("session:{}", self.id), |id| get_client_identity(&id))
    }

    fn clear_virtual_display(&mut self) {
        self.virtual_display = false;
        self.virtual_display_failed = false;
        self.device_id = ptr::null();
        self.ready_since = 1;
        self.hdr_enabled = -1;
        self.recreated_on_demand = false;
        self.needs_resume_apply = false;
    }

    fn publish_hdr(&mut self, current_hdr: bool) {
        if self.hdr_capture_required && !current_hdr {
            self.force_sdr = true;
        }
        self.hdr_enabled = i8::from(self.hdr_requested && current_hdr);
        self.ready_since = 2;
    }
}

pub enum Backend {
    Hyprland,
    Gamescope,
    Desktop,
}

/// Selected from the verified capture backend, fixed for the host session
pub fn get_backend() -> Backend {
    if is_hyprland_kms_session() {
        Backend::Hyprland
    } else if (host().is_gamescope_selected)() {
        Backend::Gamescope
    } else {
        Backend::Desktop
    }
}

pub struct Prepared {
    pub output: String,
    pub error: String,
}

impl Prepared {
    fn failed(error: &str) -> Self {
        Self { output: String::new(), error: error.into() }
    }
}

fn get_display_names() -> Vec<String> {
    let mut names = Vec::<String>::new();
    unsafe { (host().get_display_names)((&raw mut names).cast(), push_string) };
    names
}

/// The Hyprland backend only captures existing physical SDR scanout: no KScreen, connector
/// lease, topology restoration or X11 authority is inferred from a running Hyprland
fn get_hyprland_outputs() -> Vec<String> {
    let configured: Vec<String> =
        serde_json::from_value(get_dd_setting("virtual_display_outputs")).unwrap_or_default();
    get_display_names()
        .into_iter()
        .filter(|output| {
            let connector = output.rsplit(':').next().unwrap();
            !is_kernel_output(connector) && !configured.iter().any(|name| name == connector)
        })
        .collect()
}

pub fn prepare_session(session: &mut Session, no_active_sessions: bool, allow_display_changes: bool) -> Prepared {
    match get_backend() {
        Backend::Hyprland => {
            let virtual_requested = session.virtual_display
                || if session.client_virtual_override >= 0 {
                    session.client_virtual_override == 1
                } else {
                    session.client_requests_virtual
                }
                || session.mode != MODE_DISABLED;
            if virtual_requested || session.hdr_capture_required {
                session.virtual_display_failed = true;
                return Prepared::failed(
                    "Hyprland KMS supports existing physical SDR outputs only; disable private/Remote Monitor and native HDR capture requests",
                );
            }
            let requested = get_str(session.requested_output).into_owned();
            if requested.is_empty() {
                return Prepared::failed(
                    "Hyprland KMS requires an explicit physical SDR connector; set output_name before streaming",
                );
            }
            if !get_hyprland_outputs().contains(&requested) {
                return Prepared::failed(
                    "Hyprland KMS requires an enabled physical output selected by its exact connector name",
                );
            }
            session.clear_virtual_display();
            session.set_output_override = true;
            Prepared { output: requested, error: String::new() }
        }
        Backend::Gamescope => {
            // Desktop monitor preferences are persistent configuration: only this session
            // targets the compositor scene, with no connector lease. HDR negotiation stays
            // with the capture backend.
            session.clear_virtual_display();
            session.disable_mode_override = true;
            session.set_output_override = true;
            info!("Gaming Mode: capturing the existing Gamescope compositor output.");
            Prepared { output: "gamescope".into(), error: String::new() }
        }
        Backend::Desktop => prepare_desktop_session(session, no_active_sessions, allow_display_changes),
    }
}

fn prepare_desktop_session(session: &mut Session, no_active_sessions: bool, allow_display_changes: bool) -> Prepared {
    let Some(_mutation) = Mutation::begin() else {
        return Prepared::failed("Exact target borrowers still hold display leases.");
    };
    if !session.has_power_guard
        && let Some(hold) = display_power::acquire()
    {
        session.power_guard = Box::into_raw(Box::new(hold)).cast();
        session.has_power_guard = true;
    }
    if !session.has_power_guard {
        session.virtual_display_failed = true;
        return Prepared::failed("The desktop display could not be woken for streaming");
    }
    let client_override = (session.client_virtual_override >= 0).then_some(session.client_virtual_override == 1);
    let client_requests_virtual = client_override.unwrap_or(session.client_requests_virtual);
    let explicit_physical = client_override == Some(false);
    let app_requests_virtual = session.virtual_display;
    let mut requested = app_requests_virtual
        || client_requests_virtual
        || (session.mode != MODE_DISABLED && !explicit_physical);
    if !get_str(session.output_name_override).is_empty() && !app_requests_virtual && !client_requests_virtual {
        requested = false;
    }
    session.clear_virtual_display();
    if !requested {
        return Prepared { output: String::new(), error: String::new() };
    }

    cancel_scheduled_revert();
    let shared = session.mode == MODE_SHARED;
    let identity = session.get_reservation_identity();
    let mut prepared = Prepared::failed("");
    {
        let mut state = lock_state();
        match reserve_output(&mut state, &identity, no_active_sessions, shared) {
            None => prepared.error = "No unreserved Linux private display could be connected".into(),
            Some(output) => {
                let configuration = query_configuration();
                match configuration.as_ref().and_then(|configuration| find_output(configuration, &output)) {
                    Some(present) if connected(present) => {
                        session.virtual_display = true;
                        let capture_available = get_capture_outputs().contains(&output);
                        // KScreen can keep enabled=true while scanout is unavailable after suspend
                        session.recreated_on_demand =
                            state.newly_connected.contains(&identity) || !enabled(present) || !capture_available;
                        session.needs_resume_apply = session.recreated_on_demand;
                        if enabled(present) && !capture_available {
                            warn!(
                                "Linux private display: {output} is enabled in KScreen but unavailable to capture; requiring activation before resume."
                            );
                        }
                        if enabled(present) && capture_available && (!allow_display_changes || shared) {
                            session.publish_hdr(is_hdr_capable(&output) && flag(present, "hdr"));
                        }
                        prepared.output = output;
                    }
                    _ => {
                        state.reservations.remove(&identity);
                        state.newly_connected.remove(&identity);
                        // A failed query doesn't allow unplugging a potentially last live
                        // output: guarded restoration finds this released connector
                        prepared.error = "The leased Linux private display was not published by KScreen".into();
                        session.virtual_display_failed = true;
                    }
                }
            }
        }
    }
    if !session.virtual_display {
        restore_after_failed_preparation();
        session.virtual_display_failed = true;
        error!("Linux private display: {}", prepared.error);
    } else {
        info!(
            "Linux private display: reserved {} for client '{}'.",
            prepared.output,
            get_str(session.client_name)
        );
    }
    prepared
}

#[derive(Clone, Copy, PartialEq)]
enum Readback {
    NotObserved,
    Unavailable,
    OutputMissing,
    Disconnected,
    Disabled,
    Incomplete,
    ModeMismatch,
    SizeMismatch,
    RefreshMismatch,
    ScaleMismatch,
    HdrMismatch,
    Matched,
}

impl Readback {
    fn get_name(self) -> &'static str {
        match self {
            Self::NotObserved => "not_observed",
            Self::Unavailable => "unavailable",
            Self::OutputMissing => "output_missing",
            Self::Disconnected => "disconnected",
            Self::Disabled => "disabled",
            Self::Incomplete => "incomplete",
            Self::ModeMismatch => "mode_mismatch",
            Self::SizeMismatch => "size_mismatch",
            Self::RefreshMismatch => "refresh_mismatch",
            Self::ScaleMismatch => "scale_mismatch",
            Self::HdrMismatch => "hdr_mismatch",
            Self::Matched => "matched",
        }
    }
}

fn get_result_name(result: Option<bool>) -> &'static str {
    match result {
        None => "not_attempted",
        Some(true) => "succeeded",
        Some(false) => "failed",
    }
}

/// Stage-specific outcomes of a session apply, logged as one mode_diagnostic line
struct Diagnostic {
    primary: Option<bool>,
    isolated_layout_retry: Option<bool>,
    hdr_activation: Option<bool>,
    readback: Readback,
    pre_fallback_readback: Readback,
    fallback_readback: Readback,
    fallback: &'static str,
    requested_resolution: Option<(u32, u32)>,
    requested_refresh: Option<f64>,
    selected_size: Option<(u32, u32)>,
    selected_refresh: Option<f64>,
    expected_refresh: Option<f64>,
    expected_scale: Option<f64>,
    expected_hdr: Option<bool>,
    refresh_selection: &'static str,
    last_stage: &'static str,
    mode_id: String,
    current_mode_id: String,
    current_size: Option<(u32, u32)>,
    current_refresh: Option<f64>,
    current_scale: Option<f64>,
    current_hdr: Option<bool>,
}

fn get_nonnegative_u32(value: &Value) -> Option<u32> {
    value.as_u64().and_then(|number| u32::try_from(number).ok())
}

fn get_current_mode_size(output: &Value, id: &str) -> Option<(u32, u32)> {
    let read = |size: &Value| {
        Some((
            get_nonnegative_u32(size.as_object()?.get("width")?)?,
            get_nonnegative_u32(size.as_object()?.get("height")?)?,
        ))
    };
    if let Some(mode) = get_modes(output)
        .iter()
        .find(|mode| mode.is_object() && mode.get("id").and_then(Value::as_str) == Some(id))
    {
        return mode.get("size").and_then(read);
    }
    output.get("size").and_then(read)
}

impl Diagnostic {
    fn new() -> Self {
        Self {
            primary: None,
            isolated_layout_retry: None,
            hdr_activation: None,
            readback: Readback::NotObserved,
            pre_fallback_readback: Readback::NotObserved,
            fallback_readback: Readback::NotObserved,
            fallback: "not_used",
            requested_resolution: None,
            requested_refresh: None,
            selected_size: None,
            selected_refresh: None,
            expected_refresh: None,
            expected_scale: None,
            expected_hdr: None,
            refresh_selection: "unresolved",
            last_stage: "not_observed",
            mode_id: String::new(),
            current_mode_id: String::new(),
            current_size: None,
            current_refresh: None,
            current_scale: None,
            current_hdr: None,
        }
    }

    fn observe(&mut self, query_available: bool, output: Option<&Value>, during_fallback: bool) {
        self.current_mode_id.clear();
        self.current_size = None;
        self.current_refresh = None;
        self.current_scale = None;
        self.current_hdr = None;
        self.readback = match output {
            _ if !query_available => Readback::Unavailable,
            None => Readback::OutputMissing,
            Some(output) => {
                let connection = output.get("connected").and_then(Value::as_bool);
                let enabled = output.get("enabled").and_then(Value::as_bool);
                let mode_id = output
                    .get("currentModeId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty());
                if let Some(id) = mode_id {
                    self.current_mode_id = id.to_owned();
                    self.current_size = get_current_mode_size(output, id);
                    self.current_refresh = get_mode_refresh(output, id);
                }
                self.current_scale = output.get("scale").and_then(Value::as_f64).filter(|scale| scale.is_finite());
                self.current_hdr = output.get("hdr").and_then(Value::as_bool);
                let refresh_required = self.refresh_selection != "unspecified";
                let size_matches = self.requested_resolution.is_none_or(|requested| self.current_size == Some(requested));
                let refresh_matches = match (self.expected_refresh, self.current_refresh) {
                    (Some(expected), Some(current)) => is_refresh_match(current, expected),
                    _ => true,
                };
                let scale_matches = match (self.expected_scale, self.current_scale) {
                    (Some(expected), Some(current)) => (current - expected).abs() < 0.01,
                    _ => true,
                };
                let hdr_matches = match (self.expected_hdr, self.current_hdr) {
                    (Some(expected), Some(current)) => current == expected,
                    _ => true,
                };
                if connection == Some(false) {
                    Readback::Disconnected
                } else if enabled == Some(false) {
                    Readback::Disabled
                } else if self.mode_id.is_empty() {
                    Readback::NotObserved
                } else if mode_id.is_some() && self.current_mode_id != self.mode_id {
                    Readback::ModeMismatch
                } else if self.requested_resolution.is_some() && self.current_size.is_some() && !size_matches {
                    Readback::SizeMismatch
                } else if refresh_required && !refresh_matches {
                    Readback::RefreshMismatch
                } else if self.expected_scale.is_some() && !scale_matches {
                    Readback::ScaleMismatch
                } else if self.expected_hdr.is_some() && !hdr_matches {
                    Readback::HdrMismatch
                } else if connection.is_none()
                    || enabled.is_none()
                    || mode_id.is_none()
                    || (self.requested_resolution.is_some() && self.current_size.is_none())
                    || (refresh_required && (self.expected_refresh.is_none() || self.current_refresh.is_none()))
                    || (self.expected_scale.is_some() && self.current_scale.is_none())
                    || (self.expected_hdr.is_some() && self.current_hdr.is_none())
                {
                    Readback::Incomplete
                } else {
                    Readback::Matched
                }
            }
        };
        if during_fallback {
            self.fallback_readback = self.readback;
        }
        self.last_stage = if during_fallback { "fallback" } else { "kscreen_readback" };
    }

    fn log(&self, session: &Session, outcome: &str) {
        let size = |size: Option<(u32, u32)>, missing: &str| {
            size.map_or_else(|| missing.to_owned(), |(width, height)| format!("{width}x{height}"))
        };
        let float = |value: Option<f64>, missing: &str| value.map_or_else(|| missing.to_owned(), format_float);
        let boolean = |value: Option<bool>, missing: &'static str| {
            value.map_or(missing, |value| if value { "true" } else { "false" })
        };
        let resolution_override = (session.override_width != 0 || session.override_height != 0)
            .then_some((session.override_width as u32, session.override_height as u32));
        let requested_refresh = if self.refresh_selection == "prefer_highest" {
            "highest".to_owned()
        } else {
            float(self.requested_refresh, "unspecified")
        };
        let or_unavailable = |text: &str| if text.is_empty() { "unavailable".to_owned() } else { text.to_owned() };
        info!(
            "Linux private display [{}]: mode_diagnostic outcome={outcome} output={} rtsp_viewport={}x{} stream_fps={} client_display_mode_override={} client_display_refresh_millihz={} resolution_override={} requested_kscreen_resolution={} selected_mode_resolution={} requested_refresh_hz={requested_refresh} selected_mode_refresh_hz={} expected_readback_refresh_hz={} refresh_selection={} primary_apply={} isolated_layout_retry={} hdr_activation={} pre_fallback_readback={} final_readback={} fallback_readback={} fallback={} requested_mode_id={} last_observed_stage={} last_observed_mode_id={} last_observed_mode_size={} last_observed_refresh_hz={} last_observed_scale={} expected_scale={} last_observed_hdr={} expected_hdr={}.",
            session.id,
            get_str(session.device_id),
            session.width,
            session.height,
            session.fps,
            session.client_display_mode_override,
            session.client_display_refresh_millihz,
            size(resolution_override, "none"),
            size(self.requested_resolution, "unresolved"),
            size(self.selected_size, "unavailable"),
            float(self.selected_refresh, "unavailable"),
            float(self.expected_refresh, "unavailable"),
            self.refresh_selection,
            get_result_name(self.primary),
            get_result_name(self.isolated_layout_retry),
            get_result_name(self.hdr_activation),
            self.pre_fallback_readback.get_name(),
            self.readback.get_name(),
            self.fallback_readback.get_name(),
            self.fallback,
            or_unavailable(&self.mode_id),
            self.last_stage,
            or_unavailable(&self.current_mode_id),
            size(self.current_size, "unavailable"),
            float(self.current_refresh, "unavailable"),
            float(self.current_scale, "unavailable"),
            float(self.expected_scale, "unspecified"),
            boolean(self.current_hdr, "unavailable"),
            boolean(self.expected_hdr, "unspecified"),
        );
    }
}

const LAYOUT_EXCLUSIVE: u8 = 0;
const LAYOUT_EXTENDED_PRIMARY: u8 = 2;
const LAYOUT_EXTENDED_ISOLATED: u8 = 3;
const LAYOUT_EXTENDED_PRIMARY_ISOLATED: u8 = 4;

/// Applies resolution, refresh, HDR, scale, primary output and layout, verified against
/// KScreen and capture
pub fn apply_session(session: &mut Session) -> bool {
    if !matches!(get_backend(), Backend::Desktop) {
        return true;
    }
    let Some(_mutation) = Mutation::begin() else {
        return false;
    };
    let device = get_str(session.device_id).into_owned();
    if !session.virtual_display || device.is_empty() {
        return true;
    }
    let mut diagnostic = Diagnostic::new();
    let session_id = session.id;
    let run_configuration = |diagnostic: &mut Diagnostic, arguments: &[String], operation: &str, slot: fn(&mut Diagnostic) -> &mut Option<bool>| {
        if arguments.is_empty() {
            return true;
        }
        let succeeded = execute_configuration(arguments, operation);
        *slot(diagnostic) = Some(succeeded);
        info!(
            "Linux private display [{session_id}]: KScreen operation={operation} result={}.",
            if succeeded { "succeeded" } else { "failed" }
        );
        succeeded
    };

    // Capture availability is authoritative: a failed KScreen query or preference
    // verification can't veto a still capturable output, and another client's display is no
    // substitute for the leased one
    let use_current_output = |session: &mut Session, diagnostic: &mut Diagnostic| {
        diagnostic.pre_fallback_readback = diagnostic.readback;
        diagnostic.readback = Readback::NotObserved;
        diagnostic.fallback_readback = Readback::NotObserved;
        diagnostic.fallback = "not_used";
        if !wait_for_capture(&device) {
            diagnostic.fallback = "no_capture_output";
            error!("Linux private display: no usable current capture output on {device}.");
            diagnostic.log(session, "no_capture_output");
            return false;
        }
        let current = query_configuration();
        let output = current.as_ref().and_then(|current| find_output(current, &device));
        diagnostic.observe(current.is_some(), output, true);
        diagnostic.fallback = "current_settings";
        if let Some(output) = output {
            let current_hdr = flag(output, "hdr") && is_hdr_capable(&device);
            if session.hdr_capture_required && !current_hdr {
                session.force_sdr = true;
            }
            session.hdr_enabled = i8::from(current_hdr);
        } else {
            // Unknown metadata isn't proof of SDR: capture and encoder probing decide
            session.hdr_enabled = -1;
        }
        session.ready_since = 2;
        session.recreated_on_demand = false;
        session.needs_resume_apply = true;
        warn!(
            "Linux private display: continuing capture on {device} with its current settings after display configuration failed."
        );
        diagnostic.log(session, "current_settings_fallback");
        true
    };

    let Some(mut configuration) = query_configuration() else {
        return use_current_output(session, &mut diagnostic);
    };
    let Some(target_before) = find_output(&configuration, &device).filter(|output| connected(output)) else {
        error!("Linux private display: reserved output disappeared: {device}");
        return use_current_output(session, &mut diagnostic);
    };

    let reserved_outputs: BTreeSet<String>;
    let mut saved_scale = None;
    let identity = session.get_reservation_identity();
    let newly_connected;
    {
        let mut state = lock_state();
        if !snapshot_configuration_if_needed(&mut state, &configuration) {
            diagnostic.observe(true, Some(target_before), false);
            diagnostic.log(session, "snapshot_failed");
            return false;
        }
        reserved_outputs = state.reservations.values().cloned().collect();
        newly_connected = state.newly_connected.contains(&identity);
        if get_scale_percent() == 0 && (newly_connected || !enabled(target_before)) {
            saved_scale = get_retained_scale(&mut state, &identity);
        }
    }

    let mode = Mode {
        width: session.width,
        height: session.height,
        fps: session.fps,
        resolution_override: (session.override_width != 0)
            .then_some((session.override_width, session.override_height)),
        hdr_requested: session.hdr_requested,
        client_display_mode_override: session.client_display_mode_override,
        client_display_refresh_millihz: session.client_display_refresh_millihz,
        framegen_refresh_rate: Some(session.framegen_refresh_rate),
        framegen_refresh_millihz: Some(session.framegen_refresh_millihz),
    };
    let (resolution, refresh, parsed_hdr) =
        match parse_configuration(session.preparation, &device, session.rtx_hdr, &mode) {
            Parsed::Failed => {
                error!("Linux private display: failed to parse the requested display mode.");
                return use_current_output(session, &mut diagnostic);
            }
            Parsed::Configured(request) => (
                request.resolution,
                request.refresh.map(|(numerator, denominator)| {
                    if denominator == 0 {
                        0.0
                    } else {
                        f64::from(numerator) / f64::from(denominator)
                    }
                }),
                request.hdr,
            ),
            Parsed::Disabled => {
                let (width, height) = mode
                    .resolution_override
                    .unwrap_or((mode.width, mode.height));
                (
                    Some((width.max(1) as u32, height.max(1) as u32)),
                    Some(f64::from(mode.fps.max(1))),
                    None,
                )
            }
        };

    diagnostic.requested_resolution = resolution;
    let prefer_highest = refresh.is_some_and(|hz| hz >= 9999.0);
    if !prefer_highest {
        diagnostic.requested_refresh = refresh;
    }
    diagnostic.refresh_selection = match refresh {
        _ if prefer_highest => "prefer_highest",
        Some(_) => "requested",
        None => "unspecified",
    };

    let mut target_before = target_before.clone();
    let mut mode_id = select_mode(&target_before, resolution, refresh);
    if let (Some(resolution), Some(refresh)) = (resolution, refresh)
        && !prefer_highest
        && is_kernel_output(&device)
    {
        if !admit_requested_mode(&mut configuration, &device, resolution, refresh) {
            return use_current_output(session, &mut diagnostic);
        }
        let Some(output) = find_output(&configuration, &device) else {
            return use_current_output(session, &mut diagnostic);
        };
        target_before = output.clone();
        mode_id = select_mode(&target_before, Some(resolution), Some(refresh));
    }
    diagnostic.mode_id = mode_id.clone();
    if !mode_id.is_empty() {
        let (width, height) = get_mode_size(&target_before, &mode_id);
        if width > 0 && height > 0 {
            diagnostic.selected_size = Some((width, height));
        }
        diagnostic.selected_refresh = get_mode_refresh(&target_before, &mode_id);
    }
    diagnostic.expected_refresh = if prefer_highest { diagnostic.selected_refresh } else { diagnostic.requested_refresh };
    if mode_id.is_empty() {
        error!("Linux private display: no compatible mode is available for {device}");
        return use_current_output(session, &mut diagnostic);
    }

    let private_outputs = get_private_outputs();
    // Remote Monitor peers keep their own connectors regardless of the normal game's exclusive
    // preference
    let has_reserved_peer = reserved_outputs.iter().any(|output| *output != device);
    let exclusive = session.layout == LAYOUT_EXCLUSIVE && !has_reserved_peer;
    let primary = matches!(session.layout, LAYOUT_EXTENDED_PRIMARY | LAYOUT_EXTENDED_PRIMARY_ISOLATED);
    let isolated = matches!(session.layout, LAYOUT_EXTENDED_ISOLATED | LAYOUT_EXTENDED_PRIMARY_ISOLATED);
    let target_prefix = format!("output.{device}.");
    let mut arguments = vec![
        format!("{target_prefix}enable"),
        format!("{target_prefix}mode.{mode_id}"),
        format!("{target_prefix}vrrpolicy.always"),
    ];
    let (mode_width, mode_height) = get_mode_size(&target_before, &mode_id);
    let target_scale = get_effective_scale(
        get_scale_percent(),
        mode_width,
        mode_height,
        number(&target_before, "scale", 1.0),
        saved_scale,
    );
    diagnostic.expected_scale = Some(target_scale);
    arguments.push(format!("{target_prefix}scale.{}", format_float(target_scale)));

    let (mut right_edge, mut bottom_edge, mut last_priority) = (0i64, 0i64, 0i64);
    let mut physical_output_lit = false;
    let mut extend_edges = |output: &Value| {
        let pos = object(output, "pos");
        let (width, height) = get_logical_size(output);
        right_edge = right_edge.max(integer(pos, "x", 0) + width);
        bottom_edge = bottom_edge.max(integer(pos, "y", 0) + height);
        last_priority = last_priority.max(integer(output, "priority", 0));
    };
    for output in outputs(&configuration) {
        let output_name = name(output);
        if output_name == device || !connected(output) {
            continue;
        }
        let prefix = format!("output.{output_name}.");
        if private_outputs.contains(output_name) {
            if !reserved_outputs.contains(output_name) {
                arguments.push(format!("{prefix}disable"));
            } else if enabled(output) {
                extend_edges(output);
            }
            continue;
        }
        if exclusive {
            arguments.push(format!("{prefix}disable"));
            continue;
        }
        if enabled(output) {
            physical_output_lit = true;
            extend_edges(output);
            let priority = integer(output, "priority", 0);
            if primary && priority > 0 {
                arguments.push(format!("{prefix}priority.{}", priority + 1));
            }
        }
    }

    if exclusive {
        arguments.push(format!("{target_prefix}position.0,0"));
        arguments.push(format!("{target_prefix}priority.1"));
    } else {
        let (mut x, mut y) = (right_edge, 0);
        if isolated {
            let max_size = object(object(&configuration, "screen"), "maxSize");
            let (width, height) = find_mode(&target_before, &mode_id).map_or((0, 0), get_size);
            x = right_edge.max(integer(max_size, "width", 64000) - (width as f64 / target_scale) as i64);
            y = bottom_edge.max(integer(max_size, "height", 64000) - (height as f64 / target_scale) as i64);
        }
        arguments.push(format!("{target_prefix}position.{x},{y}"));
        let priority = if primary { 1 } else { (last_priority + 1).max(1) };
        arguments.push(format!("{target_prefix}priority.{priority}"));
    }

    let hdr_capable = is_hdr_capable(&device);
    // Without a parsed HDR state (dd_hdr_option=disabled) the output's HDR is left alone
    let hdr_command = parsed_hdr.filter(|_| hdr_capable);
    diagnostic.expected_hdr = hdr_command;
    // Only activation needs its own transaction after the modeset
    let separate_hdr = hdr_command == Some(true);
    if hdr_command.is_some() && !separate_hdr {
        arguments.push(format!("{target_prefix}hdr.disable"));
    }
    let hdr_arguments = if separate_hdr { vec![format!("{target_prefix}hdr.enable")] } else { Vec::new() };
    // A newly published connector may keep a stale true bit from its prior lease
    let require_hdr_stability = newly_connected && separate_hdr;
    if require_hdr_stability {
        arguments.push(format!("{target_prefix}hdr.disable"));
    }
    if hdr_command.is_none() && parsed_hdr == Some(true) && !hdr_capable {
        warn!("Linux private display: {device} does not advertise HDR10; the verified session will use SDR.");
    }

    if !run_configuration(&mut diagnostic, &arguments, "apply", |diagnostic| &mut diagnostic.primary) {
        if !isolated {
            return use_current_output(session, &mut diagnostic);
        }
        warn!("Linux private display: compositor rejected isolated placement; using an adjacent private output.");
        arguments.retain(|argument| !argument.starts_with(&format!("{target_prefix}position.")));
        arguments.push(format!("{target_prefix}position.{right_edge},0"));
        if !run_configuration(&mut diagnostic, &arguments, "isolated-layout fallback", |diagnostic| {
            &mut diagnostic.isolated_layout_retry
        }) {
            return use_current_output(session, &mut diagnostic);
        }
    }

    // A newly enabled output can expose its requested HDR bit before KWin committed the mode
    // and color pipeline: the topology settles first, then HDR gets its own transaction that
    // can't be lost behind the modeset, leaving no unapplied composite transaction for KDE's
    // HDR calibration UI to inherit
    let base_matches = |diagnostic: &mut Diagnostic, current: &Value| {
        let output = find_output(current, &device);
        diagnostic.observe(true, output, false);
        output.is_some_and(|output| {
            is_active(output)
                && text(output, "currentModeId") == mode_id
                && (number(output, "scale", 1.0) - target_scale).abs() < 0.01
        })
    };
    // Mode and scale publication only orders the HDR transaction; the final HDR gate below is
    // the stable one
    if separate_hdr
        && !wait_for_configuration(
            |current| {
                let Some(output) = find_output(current, &device) else {
                    return false;
                };
                let hdr = flag(output, "hdr");
                base_matches(&mut diagnostic, current) && (!require_hdr_stability || !hdr)
            },
            false,
        )
    {
        error!("Linux private display: timed out stabilizing mode/scale state on {device}.");
        return use_current_output(session, &mut diagnostic);
    }
    if !run_configuration(&mut diagnostic, &hdr_arguments, "HDR activation", |diagnostic| {
        &mut diagnostic.hdr_activation
    }) {
        return use_current_output(session, &mut diagnostic);
    }

    let mut verified_hdr = false;
    let verified = wait_for_configuration(
        |current| {
            if !base_matches(&mut diagnostic, current) {
                return false;
            }
            let hdr = find_output(current, &device).is_some_and(|output| flag(output, "hdr"));
            if hdr_command.is_some_and(|command| hdr != command) {
                return false;
            }
            verified_hdr = hdr_capable && hdr;
            true
        },
        require_hdr_stability,
    );
    if !verified || !wait_for_capture(&device) {
        error!("Linux private display: timed out verifying mode/HDR/scale or capture state on {device}.");
        return use_current_output(session, &mut diagnostic);
    }

    if session.hdr_capture_required && !verified_hdr {
        session.force_sdr = true;
    }
    diagnostic.log(session, "verified");
    session.hdr_enabled = i8::from(verified_hdr);
    session.ready_since = 2;
    session.recreated_on_demand = false;
    session.needs_resume_apply = false;
    let needs_screen_hold = {
        let mut state = lock_state();
        state.newly_connected.remove(&identity);
        // A lit physical screen keeps normal idle behavior
        if physical_output_lit {
            state.retained_screen_hold = None;
        }
        !physical_output_lit && state.retained_screen_hold.is_none()
    };
    if needs_screen_hold {
        let hold = display_power::retain_screen();
        let mut state = lock_state();
        // A restore may have completed while the helper became ready
        if hold.is_some() && state.snapshot.is_some() && state.retained_screen_hold.is_none() {
            state.retained_screen_hold = hold;
            info!("Linux private display: blocking idle screen-off until the physical topology is restored.");
        }
    }
    info!(
        "Linux private display: applied private output {device} at {}% scale.",
        (target_scale * 100.0).round() as i64
    );
    true
}

/// The scale factor for a configured percentage: -1 recommends one by resolution, 0 and -2
/// keep the retained or current factor
fn get_effective_scale(percent: i64, width: u32, height: u32, current: f64, retained: Option<f64>) -> f64 {
    if percent == 0 || percent == -2 {
        return retained.unwrap_or(current);
    }
    if percent > 0 {
        return percent as f64 / 100.0;
    }
    // Roughly 864 logical pixels on the short edge, as a scale both Windows and our UI offer
    let ideal = width.min(height) as f64 * 100.0 / 864.0;
    let mut closest = 100;
    for candidate in [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500] {
        if (candidate as f64 - ideal).abs() < (closest as f64 - ideal).abs() {
            closest = candidate;
        }
    }
    closest as f64 / 100.0
}

/// Publishes the verified current HDR and readiness state after a composed apply
pub fn publish_session_state(session: &mut Session) -> bool {
    let device = get_str(session.device_id).into_owned();
    if !session.virtual_display || device.is_empty() {
        return false;
    }
    let configuration = query_configuration();
    let Some(output) = configuration
        .as_ref()
        .and_then(|configuration| find_output(configuration, &device))
        .filter(|output| is_active(output))
    else {
        return false;
    };
    let current_hdr = is_hdr_capable(&device) && flag(output, "hdr");
    session.publish_hdr(current_hdr);
    true
}

/// Reserves or reclaims the stable private connector owned by a paired client
pub fn reserve_remote(client: &str) -> bool {
    let Some(_mutation) = Mutation::begin() else {
        return false;
    };
    if client.is_empty() {
        return false;
    }
    let mut state = lock_state();
    // Remote Monitor bypasses prepare_session: an earlier idle restore is invalidated under
    // the lock which publishes its reservation
    DISPLAY.dispatcher.cancel(advance_cleanup_generation());
    let Some(output) = reserve_output(&mut state, &get_client_identity(client), false, false) else {
        error!("Linux Remote Monitor: no private connector is available for client '{client}'.");
        return false;
    };
    info!("Linux Remote Monitor: client '{client}' owns private connector {output}.");
    true
}

pub fn get_client_output(client: &str) -> Option<String> {
    lock_state().reservations.get(&get_client_identity(client)).cloned()
}

/// How a Remote Monitor's HDR request resolves, mirroring display_device::parse_configuration
#[repr(u8)]
pub enum RemoteHdrPolicy {
    /// RTX HDR converts SDR capture
    Off,
    /// dd_wa_dummy_plug_hdr10
    On,
    /// dd_hdr_option disabled: the host state is preserved, not reinterpreted as the client's
    Preserve,
    Requested,
}

/// Downgrades a requested HDR the reserved output can't apply
pub fn resolve_remote_hdr(client: &str, requested: bool, policy: RemoteHdrPolicy) -> bool {
    let output_name = get_client_output(client);
    let configuration = query_configuration();
    let output = output_name
        .as_ref()
        .zip(configuration.as_ref())
        .and_then(|(output_name, configuration)| find_output(configuration, output_name));
    let capable = output_name.as_ref().is_some_and(|output_name| is_hdr_capable(output_name));
    let hdr = match policy {
        RemoteHdrPolicy::Off => false,
        RemoteHdrPolicy::On => true,
        RemoteHdrPolicy::Preserve => return capable && output.is_some_and(|output| flag(output, "hdr")),
        RemoteHdrPolicy::Requested => requested,
    };
    if hdr && !capable {
        warn!(
            "Linux Remote Monitor: the reserved private output for client '{client}' cannot apply HDR; downgrading this stream to SDR."
        );
        return false;
    }
    hdr
}

#[derive(Clone, Deserialize)]
pub struct RemoteMode {
    pub width: i32,
    pub height: i32,
    pub refresh_hz: i32,
    pub hdr: bool,
}

#[derive(Clone, Deserialize)]
pub struct RemoteNode {
    id: String,
    device_id: String,
    preexisting: bool,
    physical: bool,
    primary: bool,
    x: i32,
    y: i32,
    configured_mode: RemoteMode,
}

struct Desired {
    output: String,
    identity: String,
    node: RemoteNode,
    owned_client: bool,
    mode_id: String,
    scale: f64,
}

/// Atomically applies the coordinator's complete physical and client desktop
pub fn apply_remote_topology(nodes: Vec<RemoteNode>) -> bool {
    let Some(_mutation) = Mutation::begin() else {
        return false;
    };
    if is_preserving_for_shutdown() {
        return true;
    }
    // An empty composition is a headless final owner releasing: the saved pre-stream topology
    // is the authoritative way to disable its output
    if nodes.is_empty() {
        return revert();
    }
    let Some(mut configuration) = query_configuration() else {
        return false;
    };
    let mut state = lock_state();
    DISPLAY.dispatcher.cancel(advance_cleanup_generation());
    if !snapshot_configuration_if_needed(&mut state, &configuration) {
        return false;
    }

    let mut desired: Vec<Desired> = Vec::new();
    for node in nodes {
        let owned_client = !node.physical && !node.preexisting;
        let output = if owned_client {
            match state.reservations.get(&get_client_identity(&node.id)) {
                Some(output) => output.clone(),
                None => {
                    error!("Linux Remote Monitor: composed client '{}' has no private connector reservation.", node.id);
                    return false;
                }
            }
        } else if node.device_id.is_empty() {
            node.id.clone()
        } else {
            node.device_id.clone()
        };
        if !find_output(&configuration, &output).is_some_and(connected) {
            error!("Linux Remote Monitor: composed output disappeared: {output}");
            return false;
        }
        let entry = Desired {
            identity: if owned_client { get_client_identity(&node.id) } else { String::new() },
            output,
            node,
            owned_client,
            mode_id: String::new(),
            scale: 1.0,
        };
        // A normal stream and Remote Monitor of one paired client resolve to one connector,
        // whose mode and placement the explicit client node owns
        match desired.iter().position(|existing| existing.output == entry.output) {
            Some(existing) if entry.owned_client || !desired[existing].owned_client => desired[existing] = entry,
            Some(_) => {}
            None => desired.push(entry),
        }
    }

    for entry in desired.iter_mut().filter(|entry| entry.owned_client) {
        if !find_output(&configuration, &entry.output).is_some_and(connected) {
            error!("Linux Remote Monitor: output disappeared during requested-mode admission: {}", entry.output);
            return false;
        }
        let mode = &entry.node.configured_mode;
        let resolution = (mode.width.max(1) as u32, mode.height.max(1) as u32);
        let refresh = mode.refresh_hz.max(1) as f64;
        let output = find_output(&configuration, &entry.output).unwrap();
        entry.mode_id = select_mode(output, Some(resolution), Some(refresh));
        let needs_admission = entry.mode_id.is_empty() || !is_mode_refresh(output, &entry.mode_id, refresh);
        if is_kernel_output(&entry.output) && needs_admission {
            if !admit_requested_mode(&mut configuration, &entry.output, resolution, refresh) {
                return false;
            }
            let Some(output) = find_output(&configuration, &entry.output) else {
                return false;
            };
            entry.mode_id = select_mode(output, Some(resolution), Some(refresh));
        }
    }
    if let Some(entry) = desired.iter().find(|entry| entry.owned_client && entry.mode_id.is_empty()) {
        let mode = &entry.node.configured_mode;
        error!(
            "Linux Remote Monitor: no {}x{}@{} mode is available on {}.",
            mode.width, mode.height, mode.refresh_hz, entry.output
        );
        return false;
    }

    let min_x = desired.iter().map(|entry| entry.node.x).min().unwrap();
    let min_y = desired.iter().map(|entry| entry.node.y).min().unwrap();
    let primary_index = desired
        .iter()
        .position(|entry| entry.node.primary)
        .or_else(|| {
            desired.iter().position(|entry| {
                find_output(&configuration, &entry.output).is_some_and(|output| integer(output, "priority", 0) == 1)
            })
        })
        .unwrap_or(0);

    let scale_percent = get_scale_percent();
    let mut desired_names = BTreeSet::new();
    let mut activate = Vec::new();
    let mut hdr_rearm = Vec::new();
    let mut hdr = Vec::new();
    let mut next_priority = 2;
    for (index, entry) in desired.iter_mut().enumerate() {
        desired_names.insert(entry.output.clone());
        let prefix = format!("output.{}.", entry.output);
        activate.push(format!("{prefix}enable"));
        if entry.owned_client {
            activate.push(format!("{prefix}mode.{}", entry.mode_id));
            activate.push(format!("{prefix}vrrpolicy.always"));
            let output = find_output(&configuration, &entry.output);
            let newly_connected = state.newly_connected.contains(&entry.identity);
            let saved_scale = if scale_percent == 0 && output.is_some_and(|output| newly_connected || !enabled(output)) {
                get_retained_scale(&mut state, &entry.identity)
            } else {
                None
            };
            let mode = &entry.node.configured_mode;
            entry.scale = get_effective_scale(
                scale_percent,
                mode.width.max(1) as u32,
                mode.height.max(1) as u32,
                output.map_or(1.0, |output| number(output, "scale", 1.0)),
                saved_scale,
            );
            activate.push(format!("{prefix}scale.{}", format_float(entry.scale)));
            if is_hdr_capable(&entry.output) {
                if newly_connected && mode.hdr {
                    hdr_rearm.push(format!("{prefix}hdr.disable"));
                }
                if mode.hdr {
                    hdr.push(format!("{prefix}hdr.enable"));
                } else {
                    activate.push(format!("{prefix}hdr.disable"));
                }
            } else if mode.hdr {
                error!("Linux Remote Monitor: {} does not advertise HDR10 capability.", entry.output);
                return false;
            }
        }
        activate.push(format!("{prefix}position.{},{}", entry.node.x - min_x, entry.node.y - min_y));
        let priority = if index == primary_index {
            1
        } else {
            next_priority += 1;
            next_priority - 1
        };
        activate.push(format!("{prefix}priority.{priority}"));
    }
    let deactivate: Vec<String> = outputs(&configuration)
        .iter()
        .filter(|output| connected(output) && !desired_names.contains(name(output)))
        .map(|output| format!("output.{}.disable", name(output)))
        .collect();

    // The destination is activated and verified before retiring previous scanouts: a
    // successful KScreen transaction alone doesn't prove capture readiness
    let rearm_required = !hdr_rearm.is_empty();
    activate.extend(hdr_rearm);
    if !execute_configuration(&activate, "Remote Monitor topology activation") {
        return false;
    }
    let topology_matches = |current: &Value| {
        desired.iter().all(|entry| {
            find_output(current, &entry.output).is_some_and(|output| {
                is_active(output)
                    && (!entry.owned_client
                        || (text(output, "currentModeId") == entry.mode_id
                            && (number(output, "scale", 1.0) - entry.scale).abs() < 0.01))
            })
        })
    };
    // This orders the HDR transaction after the modeset; the final verification is the stable one
    if !hdr.is_empty()
        && !wait_for_configuration(
            |current| {
                topology_matches(current)
                    && desired.iter().all(|entry| {
                        !entry.owned_client
                            || !(state.newly_connected.contains(&entry.identity) && entry.node.configured_mode.hdr)
                            || find_output(current, &entry.output).is_some_and(|output| !flag(output, "hdr"))
                    })
            },
            false,
        )
    {
        error!("Linux Remote Monitor: timed out stabilizing the pre-HDR output state.");
        return false;
    }
    if !execute_configuration(&hdr, "Remote Monitor HDR activation") {
        return false;
    }
    let mut retiring_active_scanout = false;
    let verified = wait_for_configuration(
        |current| {
            // Guard admission uses the post-activation observation: KWin may change a
            // previously disabled output while applying the new topology
            retiring_active_scanout = outputs(current).iter().any(|output| {
                is_active(output) && deactivate.contains(&format!("output.{}.disable", name(output)))
            });
            topology_matches(current)
                && desired.iter().all(|entry| {
                    !entry.owned_client
                        || !is_hdr_capable(&entry.output)
                        || find_output(current, &entry.output)
                            .is_some_and(|output| flag(output, "hdr") == entry.node.configured_mode.hdr)
                })
        },
        rearm_required,
    );
    if !verified {
        error!("Linux Remote Monitor: timed out verifying the composed mode/HDR/scale state.");
        return false;
    }
    let retired = retire_with_capture_guard(
        retiring_active_scanout,
        || {
            let mut guard = None;
            let published = wait_for_configuration(
                |current| {
                    guard = select_capture_ready_guard(current, &desired_names, &get_capture_outputs());
                    guard.is_some()
                },
                false,
            );
            guard.filter(|_| published)
        },
        // Capture publication can take time: KScreen is reread right before retiring the
        // previous scanout rather than trusting the earlier modeset
        is_output_active,
        || execute_configuration(&deactivate, "Remote Monitor topology retirement"),
    );
    if !retired {
        error!(
            "Linux Remote Monitor: capture-ready topology retirement was not confirmed; preserving the previous outputs."
        );
        return false;
    }
    for entry in desired.iter().filter(|entry| entry.owned_client) {
        state.newly_connected.remove(&entry.identity);
    }
    info!("Linux Remote Monitor: applied a {}-output composed desktop.", desired.len());
    true
}

/// The client's exact connector once it has the requested mode and capture enumerates it. KWin's
/// screencast registry can trail KScreen briefly; another connector is never substituted.
pub fn get_remote_capture_output(client: &str, mode: &RemoteMode) -> Option<String> {
    let owned = get_client_output(client)?;
    for attempt in 0..20 {
        if let Some(configuration) = query_configuration()
            && let Some(output) = find_output(&configuration, &owned).filter(|output| is_active(output))
        {
            let (width, height) = get_size(output);
            let mode_matches = width as i32 == mode.width
                && height as i32 == mode.height
                && get_current_refresh(output).round() as i32 == mode.refresh_hz
                && flag(output, "hdr") == mode.hdr;
            if mode_matches && get_capture_outputs().contains(&owned) {
                return Some(owned);
            }
        }
        if attempt + 1 < 20 {
            thread::sleep(Duration::from_millis(50));
        }
    }
    None
}

pub struct Observed {
    pub width: i32,
    pub height: i32,
    pub refresh_millihz: u32,
    pub hdr: bool,
    pub capture_output: String,
    pub hold: Hold,
}

/// An existing output a client borrows: physical, or the shared private one
pub fn observe_target(shared_virtual: bool, exact_id: &str) -> Option<Observed> {
    if HELPER_COMPLETION_UNKNOWN.load(Ordering::Acquire) {
        return None;
    }
    let hold = display_power::acquire_borrow_inhibit()?;
    let configuration = query_configuration()?;
    let captures = get_capture_outputs();
    let state = lock_state();
    let mut found = None;
    for output in outputs(&configuration) {
        let output_name = name(output);
        if output_name.is_empty() || !is_active(output) {
            continue;
        }
        let canonical = get_connector_path(output_name).and_then(|path| fs::canonicalize(path).ok());
        if canonical.is_none_or(|canonical| canonical.to_string_lossy() != exact_id) {
            continue;
        }
        let managed = is_kernel_output(output_name);
        if (!shared_virtual && managed)
            || (shared_virtual && (!managed || state.reservations.get("shared").is_none_or(|shared| shared != output_name)))
        {
            return None;
        }
        if !captures.iter().any(|capture| capture == output_name) || found.is_some() {
            return None;
        }
        let refresh = get_current_refresh(output) * 1000.0;
        if !refresh.is_finite() || refresh <= 0.0 || refresh > 1_000_000.0 {
            return None;
        }
        let (width, height) = get_size(output);
        found = Some((width as i32, height as i32, refresh.round() as u32, flag(output, "hdr"), output_name.to_owned()));
    }
    let (width, height, refresh_millihz, hdr, capture_output) = found?;
    Some(Observed { width, height, refresh_millihz, hdr, capture_output, hold })
}

/// Releases only this client's connector reservation; topology apply does the disable
pub fn remove_remote(client: &str) -> bool {
    let Some(_mutation) = Mutation::begin() else {
        return false;
    };
    if is_preserving_for_shutdown() {
        return true;
    }
    let mut state = lock_state();
    let identity = get_client_identity(client);
    let Some(output) = state.reservations.get(&identity).cloned() else {
        return true;
    };
    if let Some(configuration) = query_configuration() {
        remember_scale(&mut state, &identity, find_output(&configuration, &output));
    }
    let still_reserved = state
        .reservations
        .iter()
        .any(|(other, reserved)| *other != identity && *reserved == output);
    if !still_reserved {
        let configuration = query_configuration();
        let capture_outputs = get_capture_outputs();
        let has_survivor = configuration.as_ref().is_some_and(|configuration| {
            outputs(configuration).iter().any(|present| {
                name(present) != output && is_active(present) && capture_outputs.iter().any(|capture| capture == name(present))
            })
        });
        if !has_survivor {
            warn!(
                "Linux private display: preserving released output {output} because no distinct capture-ready scanout can guard its disconnect."
            );
        } else if !disconnect_managed_output(&output) {
            error!("Linux private display: failed to disconnect released output {output}.");
            return false;
        }
    }
    state.newly_connected.remove(&identity);
    state.reservations.remove(&identity);
    true
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum RestoreResult {
    Restored,
    Cancelled,
    NoGuard,
    GuardConfigurationFailed,
    GuardActivationFailed,
    GuardActivationLost,
    GuardCaptureFailed,
    TopologyConfigurationFailed,
    TopologyActivationFailed,
    GuardCaptureLost,
    ConnectorDisconnectFailed,
    ConnectorDisappearanceFailed,
    SettledQueryFailed,
    GuardRecoveryConfigurationFailed,
    GuardRecoveryActivationFailed,
    GuardRecoveryCaptureFailed,
    FinalConfigurationFailed,
    FinalVerificationFailed,
    FinalGuardCaptureFailed,
}

impl RestoreResult {
    fn get_name(self) -> &'static str {
        match self {
            Self::Restored => "restored",
            Self::Cancelled => "cancelled",
            Self::NoGuard => "no connected saved restore guard",
            Self::GuardConfigurationFailed => "guard configuration failed",
            Self::GuardActivationFailed => "guard activation verification failed",
            Self::GuardActivationLost => "guard activation lost before retirement",
            Self::GuardCaptureFailed => "guard capture publication failed",
            Self::TopologyConfigurationFailed => "pre-retirement output deactivation failed",
            Self::TopologyActivationFailed => "saved topology activation verification failed",
            Self::GuardCaptureLost => "guard capture publication lost before retirement",
            Self::ConnectorDisconnectFailed => "private connector disconnect failed",
            Self::ConnectorDisappearanceFailed => "private connector disappearance verification failed",
            Self::SettledQueryFailed => "post-retirement topology query failed",
            Self::GuardRecoveryConfigurationFailed => "post-retirement guard configuration failed",
            Self::GuardRecoveryActivationFailed => "post-retirement guard activation verification failed",
            Self::GuardRecoveryCaptureFailed => "post-retirement guard capture publication failed",
            Self::FinalConfigurationFailed => "post-retirement topology repair failed",
            Self::FinalVerificationFailed => "complete saved topology verification failed",
            Self::FinalGuardCaptureFailed => "final restored guard capture publication failed",
        }
    }
}

/// How an automatic recovery may retire connectors
#[derive(Default)]
struct Recovery<'a> {
    /// Connectors may only be retired while they keep these identities
    managed_identities: Option<&'a BTreeMap<String, String>>,
    require_dpms_on: bool,
}

struct RestoreOperations<'a> {
    recovery: Option<&'a Recovery<'a>>,
    guard_output: Option<String>,
    failed_retirements: Vec<String>,
    verified_physical: Value,
    deactivation_applied: bool,
}

impl RestoreOperations<'_> {
    fn configure(&mut self, arguments: &[String], phase: &str) -> bool {
        let configured = execute_configuration(arguments, phase);
        if configured && phase == "topology restore deactivation" {
            self.deactivation_applied = true;
        }
        configured
    }

    fn wait_capture(&mut self, output: &str) -> bool {
        if !wait_for_capture(output) {
            return false;
        }
        if self.recovery.is_some() && self.deactivation_applied && self.verified_physical.is_null() {
            let Some(fresh) = query_configuration() else {
                return false;
            };
            self.verified_physical = get_physical_signature(&fresh);
        }
        true
    }

    fn is_physical_unchanged(&self) -> bool {
        query_configuration()
            .is_some_and(|fresh| !self.verified_physical.is_null() && self.verified_physical == get_physical_signature(&fresh))
    }

    fn disconnect(&mut self, output: &str) -> bool {
        if let Some(recovery) = self.recovery {
            if !is_restore_allowed() || !self.is_physical_unchanged() {
                return false;
            }
            let Some(guard) = self.guard_output.clone() else {
                return false;
            };
            if !wait_for_capture(&guard) || !is_restore_allowed() {
                return false;
            }
            let deadline = get_restore_context()
                .map_or_else(|| Instant::now() + HELPER_REPLY_TIMEOUT, |context| context.deadline.get());
            let dpms = display_power::query_dpms(deadline).unwrap_or_default();
            let mut guard_known_on = false;
            for physical in self.verified_physical.as_array().into_iter().flatten() {
                let physical_name = name(physical);
                if !physical.is_object() || !is_active(physical) || physical_name.is_empty() || is_managed_connector_name(physical_name) {
                    continue;
                }
                let state = get_connector_state(physical_name, &dpms);
                if !state.dpms_known {
                    continue;
                }
                if !state.dpms_on {
                    return false;
                }
                guard_known_on |= physical_name == guard;
            }
            if recovery.require_dpms_on && !guard_known_on {
                return false;
            }
            if let Some(identities) = recovery.managed_identities
                && identities.get(output).is_none_or(|identity| !is_managed_identity(output, identity))
            {
                self.failed_retirements.push(output.to_owned());
                return false;
            }
        }
        let disconnected = disconnect_managed_output(output);
        if !disconnected {
            self.failed_retirements.push(output.to_owned());
        }
        disconnected
    }

    fn wait_disconnected(&mut self, output: &str) -> bool {
        let gone = wait_for_configuration(|configuration| find_output(configuration, output).is_none_or(|present| !connected(present)), true);
        if !gone {
            self.failed_retirements.push(output.to_owned());
        }
        gone
    }
}

fn get_guard_snapshot(snapshot: &Value, guard: &str) -> Value {
    let saved: Vec<Value> = outputs(snapshot).iter().find(|saved| name(saved) == guard).cloned().into_iter().collect();
    json!({ "outputs": saved })
}

/// A missing secondary monitor can't block retirement behind a verified guard
fn get_connected_activation_snapshot(snapshot: &Value, current: &Value) -> Value {
    let mut available = snapshot.clone();
    if let Some(outputs) = available["outputs"].as_array_mut() {
        outputs.retain(|saved| {
            !enabled(saved) || find_output(current, name(saved)).is_some_and(connected)
        });
    }
    available
}

/// Keeps retiring scanouts until a distinct saved output is verified and capture-ready.
/// Private outputs are retired before activating the full baseline, which may already occupy
/// every compositor output slot. On failure the caller keeps its baseline and ownership.
fn perform_guarded_restore(
    snapshot: &Value,
    current: &Value,
    retiring: &BTreeSet<String>,
    operations: &mut RestoreOperations,
) -> RestoreResult {
    use RestoreResult::*;
    if !is_mutation_allowed() {
        return Cancelled;
    }
    let plan = plan_restore(snapshot, current, retiring);
    let Some(mut guard) = plan.guard_output.clone() else {
        return NoGuard;
    };
    let mut guard_snapshot = get_guard_snapshot(snapshot, &guard);
    if outputs(&guard_snapshot).is_empty() {
        return NoGuard;
    }
    if !is_mutation_allowed() {
        return Cancelled;
    }
    if !operations.configure(&plan.guard_activate, "topology restore guard activation") {
        return GuardConfigurationFailed;
    }
    if !wait_for_snapshot(&guard_snapshot, false) {
        return GuardActivationFailed;
    }
    if !operations.wait_capture(&guard) {
        return GuardCaptureFailed;
    }
    let mut guard_prefix = format!("output.{guard}.");
    // Unwanted non-retiring outputs are freed while the verified guard and every private
    // scanout stay until the guard is rechecked: enabling the rest of the desktop here can
    // exceed the compositor's active limit
    let deactivate: Vec<String> = plan
        .deactivate
        .iter()
        .filter(|argument| {
            !argument.starts_with(&guard_prefix)
                && !retiring.iter().any(|output| argument.starts_with(&format!("output.{output}.")))
        })
        .cloned()
        .collect();
    if !is_mutation_allowed() {
        return Cancelled;
    }
    if !operations.configure(&deactivate, "topology restore deactivation") {
        return TopologyConfigurationFailed;
    }
    for output in retiring {
        if !wait_for_snapshot(&guard_snapshot, false) {
            return GuardActivationLost;
        }
        if !operations.wait_capture(&guard) {
            return GuardCaptureLost;
        }
        if !is_mutation_allowed() {
            return Cancelled;
        }
        if !operations.disconnect(output) {
            return ConnectorDisconnectFailed;
        }
        // A hotplug can load a different remembered desktop: its removal is observed before
        // checking the guard for the next retirement
        if !operations.wait_disconnected(output) {
            return ConnectorDisappearanceFailed;
        }
    }
    let Some(settled) = query_configuration() else {
        return SettledQueryFailed;
    };
    let final_plan = plan_restore(snapshot, &settled, retiring);
    // KWin can switch to a remembered output set on the last hot-unplug: a disturbed guard is
    // restored and verified before any final transaction can disable an active output
    if !is_snapshot_match(&guard_snapshot, &settled, false) || !operations.wait_capture(&guard) {
        let Some(final_guard) = final_plan.guard_output.clone() else {
            return NoGuard;
        };
        guard = final_guard;
        guard_prefix = format!("output.{guard}.");
        guard_snapshot = get_guard_snapshot(snapshot, &guard);
        if outputs(&guard_snapshot).is_empty() {
            return NoGuard;
        }
        if !is_mutation_allowed() {
            return Cancelled;
        }
        if !operations.configure(&final_plan.guard_activate, "post-disconnect restore guard activation") {
            return GuardRecoveryConfigurationFailed;
        }
        if !wait_for_snapshot(&guard_snapshot, false) {
            return GuardRecoveryActivationFailed;
        }
        if !operations.wait_capture(&guard) {
            return GuardRecoveryCaptureFailed;
        }
    }
    if !is_snapshot_match(snapshot, &settled, true) {
        // The verified guard stays live without retraining its mode or color link; its saved
        // priority is reapplied after the private output slots disappeared
        let final_restore: Vec<String> = final_plan
            .deactivate
            .iter()
            .filter(|argument| !argument.starts_with(&guard_prefix))
            .chain(final_plan.activate.iter().filter(|argument| {
                !argument.starts_with(&guard_prefix) || argument.starts_with(&format!("{guard_prefix}priority."))
            }))
            .cloned()
            .collect();
        if !is_mutation_allowed() {
            return Cancelled;
        }
        if !operations.configure(&final_restore, "post-disconnect topology restore") {
            return FinalConfigurationFailed;
        }
    }
    if !wait_for_snapshot(&get_connected_activation_snapshot(snapshot, &settled), false) {
        return TopologyActivationFailed;
    }
    if !wait_for_snapshot(snapshot, true) {
        return FinalVerificationFailed;
    }
    if !operations.wait_capture(&guard) {
        return FinalGuardCaptureFailed;
    }
    if is_mutation_allowed() { Restored } else { Cancelled }
}

/// What a failed restore leaves for the caller's recovery decision
#[derive(Default)]
struct RevertOutcome {
    failure: Option<RestoreResult>,
    observed: Value,
    failed_retirements: Vec<String>,
    verified_physical: Value,
}

/// Restores the saved physical topology and retires the private connectors, under the
/// display lock. Automatic recovery respects physical choices made while an older snapshot
/// was stranded.
fn revert_locked(state: &mut State, recovery: Option<&Recovery>, outcome: &mut RevertOutcome) -> bool {
    let Some(_mutation) = Mutation::begin() else {
        return false;
    };
    outcome.failure = Some(RestoreResult::Cancelled);
    if is_preserving_for_shutdown() || !is_restore_allowed() {
        return false;
    }
    let private_outputs = get_private_outputs();
    if state.snapshot.is_none() && state.reservations.is_empty() && private_outputs.is_empty() {
        return true;
    }
    let mut reserved: BTreeSet<String> = state.reservations.values().cloned().collect();
    let current = query_configuration();
    if let Some(current) = &current {
        outcome.observed = current.clone();
        remember_reserved_scales(state, current);
    }
    let Some(current) = current.filter(|_| is_restore_allowed()) else {
        return false;
    };
    if !load_snapshot_if_needed(state) {
        return false;
    }
    let mut restore_snapshot = state.snapshot.clone();
    let automatic = recovery.is_some() || state.greeter_handoff;
    let preserve_live_physical = automatic && is_physical_active(&current);
    if preserve_live_physical {
        // The durable intent stays untouched until this live baseline completed the handoff
        restore_snapshot = get_live_fallback(&current);
        if restore_snapshot.is_none() {
            warn!("Linux private display: automatic recovery has no enabled physical baseline; preserving saved topology.");
            return false;
        }
    }
    if state.greeter_handoff
        && !preserve_live_physical
        && restore_snapshot.as_ref().is_some_and(|snapshot| {
            !are_physical_identities_matching(snapshot, &current, &state.physical_identities, &get_physical_identities(&current))
        })
    {
        warn!("Linux private display: physical monitor identity changed after greeter handoff; preserving saved topology.");
        return false;
    }
    let mut managed = discover_managed_outputs();
    if let Some(identities) = recovery.and_then(|recovery| recovery.managed_identities) {
        managed.retain(|output| identities.get(output).is_some_and(|identity| is_managed_identity(output, identity)));
    }
    let managed: BTreeSet<String> = managed.into_iter().collect();
    // An idle baseline alone doesn't authorize a mutation: the user's current idle layout is
    // authoritative when nothing acquired display ownership and no managed orphan remains
    if restore_snapshot.is_none()
        && state.reservations.is_empty()
        && !outputs(&current).iter().any(|output| connected(output) && managed.contains(name(output)))
    {
        return true;
    }
    let use_live_fallback = |state: &mut State| {
        let fallback = get_live_fallback(&current).filter(|fallback| persist_snapshot(fallback, true, false, None))?;
        state.snapshot = Some(fallback.clone());
        info!("Linux private display: recovering with the live enabled physical topology.");
        Some(fallback)
    };
    if restore_snapshot.is_none() {
        restore_snapshot = use_live_fallback(state);
    }
    let Some(mut restore_snapshot) = restore_snapshot else {
        // No historical intent remains: which deliberately disabled physical monitor to enable,
        // or retiring the last image, would be a guess
        warn!(
            "Linux private display: no saved or active physical topology can guard connector release; preserving the current private scanout."
        );
        state.clear_ownership();
        return false;
    };
    // Restart has no process-local reservations, but its orphan connectors still need
    // retirement once a distinct saved guard is capture-ready
    let get_orphans = |snapshot: &Value| -> BTreeSet<String> {
        outputs(&current)
            .iter()
            .filter(|present| managed.contains(name(present)) && connected(present))
            .filter(|present| {
                is_managed_connector_name(name(present))
                    || outputs(snapshot).iter().find(|saved| name(saved) == name(present)).is_none_or(|saved| !enabled(saved))
            })
            .map(|present| name(present).to_owned())
            .collect()
    };
    reserved.extend(get_orphans(&restore_snapshot));
    let mut plan = plan_restore(&restore_snapshot, &current, &reserved);
    if plan.guard_output.is_none()
        && !preserve_live_physical
        && let Some(fallback) = use_live_fallback(state)
    {
        restore_snapshot = fallback;
        reserved.extend(get_orphans(&restore_snapshot));
        plan = plan_restore(&restore_snapshot, &current, &reserved);
    }
    if plan.guard_output.is_none() {
        if !is_restore_allowed() {
            return false;
        }
        outcome.failure = Some(RestoreResult::NoGuard);
        warn!(
            "Linux private display: no distinct connected saved output can guard topology restore; preserving the current private scanout and saved topology."
        );
        state.clear_ownership();
        return false;
    }
    let default_recovery = Recovery::default();
    let mut operations = RestoreOperations {
        recovery: automatic.then_some(recovery.unwrap_or(&default_recovery)),
        guard_output: plan.guard_output,
        failed_retirements: Vec::new(),
        verified_physical: Value::Null,
        deactivation_applied: false,
    };
    let result = perform_guarded_restore(&restore_snapshot, &current, &reserved, &mut operations);
    outcome.failed_retirements = operations.failed_retirements;
    outcome.verified_physical = operations.verified_physical;
    if result != RestoreResult::Restored {
        outcome.failure = Some(result);
        warn!(
            "Linux private display: {}; preserving the saved topology and remaining connector ownership for recovery.",
            result.get_name()
        );
        return false;
    }
    if !is_restore_allowed() || !save_snapshot_record(None) {
        return false;
    }
    state.forget_snapshot();
    info!("Linux private display: restored the pre-stream output topology.");
    true
}

#[derive(PartialEq)]
enum Outcome {
    Superseded,
    Owned,
    Restored,
    Failed,
}

fn try_lock_lifecycle() -> Option<LifecycleLock> {
    (host().try_lock_lifecycle)().then_some(LifecycleLock)
}

/// Ownership is sampled under the lifecycle gate before the display lock, the order
/// coordinator callbacks use. New reservations cancel the old generation under the display
/// lock, so a restore already waiting for it can't retire them.
fn run_delayed_restore(
    expected: u64,
    protected_owner: impl Fn() -> bool,
    restore: impl FnOnce(&mut State) -> bool,
    stop: &AtomicBool,
    deadline: Instant,
    override_owners: bool,
) -> Outcome {
    let generation = &DISPLAY.cleanup_generation;
    let is_cancelled = || {
        stop.load(Ordering::Acquire) || generation.load(Ordering::Acquire) != expected || Instant::now() >= deadline
    };
    let interrupted = || {
        if stop.load(Ordering::Acquire) || generation.load(Ordering::Acquire) != expected {
            Outcome::Superseded
        } else {
            Outcome::Failed
        }
    };
    let lifecycle = loop {
        if let Some(lock) = try_lock_lifecycle() {
            break lock;
        }
        if is_cancelled() {
            return interrupted();
        }
        thread::sleep(Duration::from_millis(10));
    };
    if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
        return interrupted();
    }
    if generation.load(Ordering::Acquire) != expected {
        return Outcome::Superseded;
    }
    if !override_owners && protected_owner() {
        return Outcome::Owned;
    }
    let mut state = loop {
        match DISPLAY.state.try_lock() {
            Ok(state) => break state,
            Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        if is_cancelled() {
            return interrupted();
        }
        thread::sleep(Duration::from_millis(10));
    };
    if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
        return interrupted();
    }
    if generation
        .compare_exchange(expected, expected + 1, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Outcome::Superseded;
    }
    if !restore(&mut state) {
        return Outcome::Failed;
    }
    // Logical ownership is reconciled before a new launch can enter, but outside the display
    // lock, which coordinator callbacks take in the opposite order. A superseding cancellation
    // can't commit this request's ownership cleanup.
    drop(state);
    if !stop.load(Ordering::Acquire) && generation.load(Ordering::Acquire) == expected + 1 {
        if override_owners {
            // Logical owners drop only after verified removal, so compositor callbacks can't
            // recreate a terminated output
            (host().shutdown_topology)();
        } else if !is_preserving_for_shutdown() && !(host().has_capture_owner)() {
            // Only a verified restore retires ended logical roles; live capture and retained
            // Remote Monitors stay protected
            (host().complete_restored_cleanup)();
        }
    }
    drop(lifecycle);
    Outcome::Restored
}

/// Retries confirmed failures without keeping either lock across the backoff. Each attempt
/// rechecks ownership and claims only this request's generation; uncertain helper completion
/// fences retries.
fn run_restore_with_retries(
    mut expected: u64,
    protected_owner: impl Fn() -> bool,
    mut restore: impl FnMut(&mut State, u64, Instant) -> bool,
    retry_delays: &[Duration],
    stop: &AtomicBool,
) -> Outcome {
    let is_retry_allowed =
        || !is_preserving_for_shutdown() && !HELPER_COMPLETION_UNKNOWN.load(Ordering::Acquire);
    for attempt in 0.. {
        let mut claimed = false;
        let deadline = Instant::now() + RESTORE_OPERATION_TIMEOUT;
        let result = run_delayed_restore(
            expected,
            &protected_owner,
            |state| {
                claimed = true;
                restore(state, expected + 1, deadline)
            },
            stop,
            deadline,
            false,
        );
        if result != Outcome::Failed {
            return result;
        }
        if claimed {
            expected += 1;
        }
        let is_cancelled =
            || stop.load(Ordering::Acquire) || DISPLAY.cleanup_generation.load(Ordering::Acquire) != expected;
        if is_cancelled() {
            return Outcome::Superseded;
        }
        let Some(&delay) = retry_delays.get(attempt).filter(|_| is_retry_allowed()) else {
            return Outcome::Failed;
        };
        let due = Instant::now() + delay;
        while Instant::now() < due {
            if is_cancelled() {
                return Outcome::Superseded;
            }
            if !is_retry_allowed() {
                return Outcome::Failed;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if is_cancelled() {
            return Outcome::Superseded;
        }
        if !is_retry_allowed() {
            return Outcome::Failed;
        }
    }
    unreachable!()
}

/// Clears the saved topology and retained scales once a persistence reset's generation was
/// claimed
fn apply_pending_reset(state: &mut State, claimed: u64) -> bool {
    let reset = DISPLAY.reset_generation.load(Ordering::Acquire);
    if reset == 0 || reset > claimed || !is_restore_allowed() {
        return true;
    }
    if !save_snapshot_record(None) {
        return false;
    }
    state.retained_scales.clear();
    (host().clear_scales)();
    let _ = DISPLAY
        .reset_generation
        .compare_exchange(reset, 0, Ordering::AcqRel, Ordering::Acquire);
    true
}

fn enter_claimed_context(stop: &Arc<AtomicBool>, claimed: u64, deadline: Instant) -> RestoreContextGuard {
    let stop = stop.clone();
    RestoreContextGuard::enter(deadline, move || {
        !stop.load(Ordering::Acquire)
            && !is_preserving_for_shutdown()
            && DISPLAY.cleanup_generation.load(Ordering::Acquire) == claimed
    })
}

/// A failed restore whose physical outputs and managed connector identities a passive
/// monitor may recover once, when a monitor wakes or the physical topology changes
#[derive(Clone)]
struct Incident {
    cleanup_generation: u64,
    owner: String,
    snapshot: String,
    managed_identities: BTreeMap<String, String>,
}

fn get_snapshot_identity(state: &State) -> Option<String> {
    state.snapshot.as_ref().map(Value::to_string)
}

fn get_recovery_physical_outputs(snapshot: &Value, observed: &Value) -> Vec<String> {
    let mut result: Vec<String> = outputs(snapshot)
        .iter()
        .filter(|output| output.is_object() && enabled(output))
        .chain(outputs(observed).iter().filter(|output| output.is_object()))
        .map(|output| name(output).to_owned())
        .filter(|output| !output.is_empty() && !is_managed_connector_name(output))
        .collect();
    result.sort();
    result.dedup();
    result
}

fn stop_recovery_monitor() {
    let worker = {
        let mut monitor = DISPLAY.monitor.lock().unwrap_or_else(|e| e.into_inner());
        monitor.stopping = true;
        monitor.worker.take()
    };
    if let Some((stop, worker)) = worker {
        stop.store(true, Ordering::Release);
        let _ = worker.join();
    }
}

enum IncidentCheck {
    Current,
    Busy,
    Stale,
}

fn check_incident(incident: &Incident) -> IncidentCheck {
    if is_preserving_for_shutdown()
        || HELPER_COMPLETION_UNKNOWN.load(Ordering::Acquire)
        || DISPLAY.cleanup_generation.load(Ordering::Acquire) != incident.cleanup_generation
        || get_snapshot_owner() != incident.owner
    {
        return IncidentCheck::Stale;
    }
    match DISPLAY.state.try_lock() {
        Ok(state) if get_snapshot_identity(&state).as_ref() == Some(&incident.snapshot) => IncidentCheck::Current,
        Ok(_) => IncidentCheck::Stale,
        Err(_) => IncidentCheck::Busy,
    }
}

/// The one-shot guarded recovery of an incident: the restore with the failed connector
/// retirements retried while the verified physical layout holds
fn recover_incident(incident: Incident, dpms_wake_observed: bool, stop: &AtomicBool) {
    let _cleanup = CleanupReservation::new();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let generation = incident.cleanup_generation;
    let result = run_restore_with_retries(
        generation,
        || (host().has_recovery_owner)(),
        |state, claimed, deadline| {
            stop_flag.store(stop.load(Ordering::Acquire), Ordering::Release);
            let _context = enter_claimed_context(&stop_flag, claimed, deadline);
            if get_snapshot_owner() != incident.owner || get_snapshot_identity(state).as_ref() != Some(&incident.snapshot) {
                return false;
            }
            let recovery = Recovery {
                managed_identities: Some(&incident.managed_identities),
                require_dpms_on: dpms_wake_observed,
            };
            let mut outcome = RevertOutcome::default();
            if !revert_locked(state, Some(&recovery), &mut outcome)
                && !retire_failed_connectors(state, &incident, dpms_wake_observed, deadline, outcome)
            {
                return false;
            }
            apply_pending_reset(state, claimed)
        },
        &[],
        stop,
    );
    if result == Outcome::Restored {
        info!("Linux display helper: one-shot guarded recovery completed.");
    } else {
        warn!("Linux display helper: one-shot guarded recovery did not complete; preserving the saved topology.");
    }
}

/// The fallback for connectors whose exact retirement failed in the guarded transaction,
/// allowed only while KScreen still reports the same verified physical layout
fn retire_failed_connectors(
    state: &mut State,
    incident: &Incident,
    dpms_wake_observed: bool,
    deadline: Instant,
    outcome: RevertOutcome,
) -> bool {
    let connector_failure = matches!(
        outcome.failure,
        Some(RestoreResult::ConnectorDisconnectFailed | RestoreResult::ConnectorDisappearanceFailed)
    );
    let mut failed = outcome.failed_retirements;
    failed.sort();
    failed.dedup();
    let verified = outcome.verified_physical;
    if !connector_failure
        || failed.is_empty()
        || outcome.observed.get("outputs").is_none()
        || verified.is_null()
        || (host().has_recovery_owner)()
        || !is_restore_allowed()
    {
        return false;
    }
    let is_unchanged = || query_configuration().is_some_and(|fresh| verified == get_physical_signature(&fresh));
    if !is_unchanged() {
        return false;
    }
    let Some(guard) = verified
        .as_array()
        .into_iter()
        .flatten()
        .find(|output| output.is_object() && is_active(output) && !is_managed_connector_name(name(output)))
        .map(|output| name(output).to_owned())
    else {
        return false;
    };
    let is_guard_powered = || {
        let dpms = display_power::query_dpms(deadline).unwrap_or_default();
        let power = get_connector_state(&guard, &dpms);
        !(power.dpms_known && !power.dpms_on) && (!dpms_wake_observed || (power.dpms_known && power.dpms_on))
    };
    if guard.is_empty() || !wait_for_capture(&guard) || !is_restore_allowed() || !is_guard_powered() {
        return false;
    }
    for output in &failed {
        if !is_restore_allowed() || (host().has_recovery_owner)() {
            return false;
        }
        let Some(identity) = incident.managed_identities.get(output).filter(|identity| is_managed_identity(output, identity))
        else {
            return false;
        };
        if !is_unchanged() || !wait_for_capture(&guard) || !is_restore_allowed() || !is_guard_powered() {
            return false;
        }
        if !disconnect_managed_output(output) {
            return false;
        }
        let verify_deadline = Instant::now() + OUTPUT_VERIFICATION_TIMEOUT;
        if !wait_for_configuration(|configuration| find_output(configuration, output).is_none_or(|present| !connected(present)), true)
            || Instant::now() > verify_deadline
            || !is_managed_connector_retired(output, identity)
            || !is_unchanged()
            || !is_restore_allowed()
        {
            return false;
        }
    }
    if failed.iter().any(|output| {
        incident.managed_identities.get(output).is_none_or(|identity| !is_managed_connector_retired(output, identity))
    }) {
        return false;
    }
    if !wait_for_capture(&guard) || !is_restore_allowed() || (host().has_recovery_owner)() || !save_snapshot_record(None) {
        return false;
    }
    state.forget_snapshot();
    true
}

/// Queues the incident's recovery: the lifecycle gate is taken before the display lock, as
/// teardown does, so a later launch acquires the gate before applying its display plan
fn enqueue_recovery(incident: &Incident, dpms_wake_observed: bool) -> IncidentCheck {
    let Some(_lifecycle) = try_lock_lifecycle() else {
        return IncidentCheck::Busy;
    };
    if (host().has_recovery_owner)() {
        return IncidentCheck::Stale;
    }
    let Ok(state) = DISPLAY.state.try_lock() else {
        return IncidentCheck::Busy;
    };
    if get_snapshot_identity(&state).as_ref() != Some(&incident.snapshot)
        || DISPLAY.cleanup_generation.load(Ordering::Acquire) != incident.cleanup_generation
        || get_snapshot_owner() != incident.owner
        || HELPER_COMPLETION_UNKNOWN.load(Ordering::Acquire)
        || is_preserving_for_shutdown()
    {
        return IncidentCheck::Stale;
    }
    let queued = incident.clone();
    let accepted = DISPLAY.dispatcher.submit(
        incident.cleanup_generation,
        Box::new(move |stop| recover_incident(queued, dpms_wake_observed, stop)),
        Duration::ZERO,
    );
    if accepted { IncidentCheck::Current } else { IncidentCheck::Busy }
}

fn monitor_incident(incident: Incident, stop: Arc<AtomicBool>) {
    let keep_running = || {
        !stop.load(Ordering::Acquire)
            && !is_preserving_for_shutdown()
            && DISPLAY.cleanup_generation.load(Ordering::Acquire) == incident.cleanup_generation
    };
    let mut previous: BTreeMap<String, ConnectorState> = BTreeMap::new();
    let mut previous_topology: Option<Value> = None;
    let mut sampled = BTreeMap::new();
    let mut ready = false;
    let mut dpms_wake_observed = false;
    display_power::observe_events(
        |event| {
            let check = check_incident(&incident);
            if matches!(check, IncidentCheck::Stale) {
                return false;
            }
            match &event {
                Observation::Power(output, power) => {
                    sampled.insert(output.clone(), *power);
                    let sample = get_connector_state(output, &sampled);
                    // Enumeration can be incomplete: the first known sample is a baseline and
                    // only an observed edge is evidence; enabled scanout alone isn't a wake
                    if !sample.known {
                        previous.remove(output);
                        return true;
                    }
                    let edge = previous.insert(output.clone(), sample);
                    if !ready {
                        return true;
                    }
                    let Some(edge) = edge else {
                        return true;
                    };
                    let woke = edge.dpms_known && sample.dpms_known && !edge.dpms_on && sample.dpms_on;
                    if edge.connected == sample.connected && !woke {
                        return true;
                    }
                    dpms_wake_observed |= woke;
                }
                Observation::Topology(output) if !ready || is_managed_connector_name(output) => return true,
                _ => {}
            }
            let observed = query_configuration();
            let signature = observed.as_ref().map(get_physical_signature).filter(|signature| !signature.is_null());
            if matches!(event, Observation::BaselineReady) {
                ready = true;
                if signature.is_some() {
                    previous_topology = signature;
                }
                return true;
            }
            let topology_changed = previous_topology.is_some() && signature.is_some() && previous_topology != signature;
            previous_topology = signature;
            if matches!(check, IncidentCheck::Busy) || (!dpms_wake_observed && !topology_changed) {
                return true;
            }
            let _context = RestoreContextGuard::enter(
                Instant::now() + HELPER_REPLY_TIMEOUT + OUTPUT_VERIFICATION_TIMEOUT,
                {
                    let (generation, stop) = (incident.cleanup_generation, stop.clone());
                    move || {
                        !stop.load(Ordering::Acquire)
                            && !is_preserving_for_shutdown()
                            && DISPLAY.cleanup_generation.load(Ordering::Acquire) == generation
                    }
                },
            );
            let Some(current) = observed else {
                return true;
            };
            let physical_target_verified = outputs(&current).iter().any(|output| {
                if !output.is_object() || !connected(output) || is_managed_connector_name(name(output)) {
                    return false;
                }
                let connector = get_connector_state(name(output), &sampled);
                connector.known
                    && connector.connected
                    && !(connector.dpms_known && !connector.dpms_on)
                    && (!dpms_wake_observed || connector.dpms_known)
            });
            !(physical_target_verified
                && matches!(enqueue_recovery(&incident, dpms_wake_observed), IncidentCheck::Current | IncidentCheck::Stale))
        },
        keep_running,
    );
}

fn start_recovery_monitor(incident: Incident) {
    let previous = {
        let mut monitor = DISPLAY.monitor.lock().unwrap_or_else(|e| e.into_inner());
        if monitor.stopping || is_preserving_for_shutdown() {
            return;
        }
        monitor.worker.take()
    };
    if let Some((stop, worker)) = previous {
        stop.store(true, Ordering::Release);
        let _ = worker.join();
    }
    let mut monitor = DISPLAY.monitor.lock().unwrap_or_else(|e| e.into_inner());
    if monitor.stopping || is_preserving_for_shutdown() {
        return;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    let worker = thread::Builder::new().name("linux-display-recovery".into()).spawn(move || {
        if let Err(e) = panic::catch_unwind(panic::AssertUnwindSafe(|| monitor_incident(incident, worker_stop))) {
            let detail = e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|detail| detail.to_string()));
            match detail {
                Some(detail) => error!("Linux display recovery monitor stopped: {detail}; saved topology is retained."),
                None => error!("Linux display recovery monitor stopped after an unknown exception; saved topology is retained."),
            }
        }
    });
    if let Ok(worker) = worker {
        monitor.worker = Some((stop, worker));
    }
}

fn dispatch_restore(delay: Duration, reason: String, reset: bool) -> bool {
    if is_preserving_for_shutdown() {
        return true;
    }
    let generation = advance_cleanup_generation();
    if reset {
        // Coalescing later restores keep an accepted persistence reset
        DISPLAY.reset_generation.fetch_max(generation, Ordering::AcqRel);
    }
    let accepted = DISPLAY.dispatcher.submit(
        generation,
        Box::new(move |stop| {
            let _cleanup = CleanupReservation::new();
            let stop_flag = Arc::new(AtomicBool::new(false));
            let mut attempt = 0;
            let mut incident = None;
            let mut last_claimed = 0;
            let mut last_failure = None;
            let result = run_restore_with_retries(
                generation,
                // Paused apps may reach their display timeout; retained Remote Monitors stay
                // owners without an active transport
                || (host().has_capture_owner)() || (host().has_remote_monitor)(),
                |state, claimed, deadline| {
                    attempt += 1;
                    last_claimed = claimed;
                    last_failure = None;
                    incident = None;
                    stop_flag.store(stop.load(Ordering::Acquire), Ordering::Release);
                    let _context = enter_claimed_context(&stop_flag, claimed, deadline);
                    info!("Linux display helper: restoring outputs (reason={reason}, attempt={attempt}).");
                    let mut outcome = RevertOutcome::default();
                    if !revert_locked(state, None, &mut outcome) {
                        let failure = outcome.failure.filter(|failure| *failure != RestoreResult::Cancelled);
                        if failure.is_some() && !HELPER_COMPLETION_UNKNOWN.load(Ordering::Acquire) {
                            last_failure = failure;
                            let observed = if outcome.observed.get("outputs").is_some() { outcome.observed } else { Value::Null };
                            if let Some(snapshot) = state.snapshot.as_ref().filter(|snapshot| is_valid_topology(snapshot)) {
                                let candidate = Incident {
                                    cleanup_generation: claimed,
                                    owner: get_snapshot_owner(),
                                    snapshot: snapshot.to_string(),
                                    managed_identities: get_managed_identities(),
                                };
                                if !get_recovery_physical_outputs(snapshot, &observed).is_empty()
                                    && !candidate.managed_identities.is_empty()
                                {
                                    incident = Some(candidate);
                                }
                            }
                        } else {
                            last_failure = failure;
                        }
                        return false;
                    }
                    apply_pending_reset(state, claimed)
                },
                &[Duration::from_millis(250), Duration::from_millis(1000)],
                stop,
            );
            match result {
                Outcome::Failed => {
                    error!("Linux display helper: restore failed; preserving saved topology (reason={reason}).");
                    // The incident was bound while the claimed restore held both gates
                    if let Some(incident) = incident.filter(|_| {
                        last_failure.is_some()
                            && last_claimed != 0
                            && last_claimed == DISPLAY.cleanup_generation.load(Ordering::Acquire)
                            && !HELPER_COMPLETION_UNKNOWN.load(Ordering::Acquire)
                            && !is_preserving_for_shutdown()
                    }) {
                        start_recovery_monitor(incident);
                    }
                }
                Outcome::Restored => info!("Linux display helper: restore completed (reason={reason})."),
                _ => debug!("Linux display helper: restore superseded or still owned (reason={reason})."),
            }
        }),
        delay,
    );
    if !accepted {
        warn!("Linux display helper: restore request was not accepted.");
    }
    accepted
}

/// Queues topology restoration; true when accepted
pub fn revert() -> bool {
    !matches!(get_backend(), Backend::Desktop) || dispatch_restore(Duration::ZERO, "immediate restore".into(), false)
}

/// Queues restoration and forgets cached state once it completed
pub fn reset_persistence() -> bool {
    match get_backend() {
        Backend::Hyprland => false,
        Backend::Gamescope => true,
        Backend::Desktop => dispatch_restore(Duration::ZERO, "reset display persistence".into(), true),
    }
}

pub fn initialize() -> bool {
    !matches!(get_backend(), Backend::Desktop) || initialize_desktop()
}

pub fn schedule_revert(delay: Duration, reason: String) {
    if matches!(get_backend(), Backend::Desktop) {
        let _ = dispatch_restore(delay, reason, false);
    }
}

pub fn cancel_scheduled_revert() {
    if matches!(get_backend(), Backend::Desktop) {
        DISPLAY.dispatcher.cancel(advance_cleanup_generation());
    }
}

/// Drains standalone restoration, or cancels pending machine host work, before teardown. A
/// passive recovery waiter never keeps the drain alive.
pub fn shutdown_restore_worker(drain: bool) {
    stop_recovery_monitor();
    if drain {
        DISPLAY.dispatcher.drain();
    }
    DISPLAY.dispatcher.stop();
}

/// The explicit emergency action may activate a disabled monitor, as a temporary usable
/// desktop that leaves the failed saved intent intact
fn recover_emergency_physical_display() -> bool {
    if !is_restore_allowed() {
        return false;
    }
    let Some(current) = query_configuration().filter(|_| is_restore_allowed()) else {
        return false;
    };
    if is_valid_topology(&current) && is_physical_active(&current) {
        return true;
    }
    for candidate in get_emergency_candidates(&current) {
        if !is_restore_allowed() {
            return false;
        }
        let Some(current) = query_configuration().filter(|_| is_restore_allowed()) else {
            return false;
        };
        if is_valid_topology(&current) && is_physical_active(&current) {
            return true;
        }
        let output = name(&candidate).to_owned();
        let Some(present) = find_output(&current, &output).filter(|present| connected(present)) else {
            continue;
        };
        let arguments = get_activation_arguments(&candidate, Some(present), &output);
        if arguments.is_empty() || !execute_configuration(&arguments, "emergency physical recovery") {
            continue;
        }
        if wait_for_snapshot(&json!({ "outputs": [candidate] }), false) {
            info!("Linux private display: emergency recovery activated physical output {output}.");
            return true;
        }
    }
    warn!("Linux private display: emergency recovery could not verify an active physical output.");
    false
}

/// Ordinary restore never enables a disabled monitor by guesswork; only the killswitch may
fn get_emergency_candidates(configuration: &Value) -> Vec<Value> {
    if !is_valid_topology(configuration) || is_physical_active(configuration) {
        return Vec::new();
    }
    let is_usable = |mode: &Value| {
        let (width, height) = get_size(mode);
        let rate = number(mode, "refreshRate", 0.0);
        mode.is_object()
            && is_safe_identifier(text(mode, "id"))
            && (1..=65536).contains(&width)
            && (1..=65536).contains(&height)
            && rate.is_finite()
            && rate > 0.0
    };
    let mut candidates = Vec::new();
    for output in outputs(configuration) {
        if !connected(output) || is_managed_connector_name(name(output)) {
            continue;
        }
        let Some(modes) = output.get("modes").and_then(Value::as_array) else {
            continue;
        };
        // The monitor's advertised native mode first, then its current one
        let preferred = outputs_of(output, "preferredModes")
            .iter()
            .filter_map(Value::as_str)
            .chain([text(output, "currentModeId")]);
        let selected = preferred
            .filter_map(|id| modes.iter().find(|mode| is_usable(mode) && text(mode, "id") == id))
            .next()
            .or_else(|| modes.iter().find(|mode| is_usable(mode)));
        let Some(selected) = selected else {
            continue;
        };
        let mut candidate = output.clone();
        candidate["enabled"] = json!(true);
        candidate["currentModeId"] = json!(text(selected, "id"));
        candidate["size"] = selected["size"].clone();
        candidate["scale"] = json!(1.0);
        candidate["rotation"] = json!(1);
        candidate["pos"] = json!({"x": 0, "y": 0});
        candidate["priority"] = json!(1);
        candidate["hdr"] = json!(false);
        candidates.push(candidate);
    }
    candidates
}

#[repr(C)]
#[derive(Default)]
pub struct Termination {
    pub topology_restored: bool,
    pub virtual_displays_removed: bool,
    pub physical_display_recovered: bool,
}

/// Restores when possible and disconnects every managed kernel output, overriding owners
pub fn terminate_all() -> Termination {
    let Some(_mutation) = Mutation::begin() else {
        return Termination::default();
    };
    if is_hyprland_kms_session() {
        return Termination::default();
    }
    let _cleanup = CleanupReservation::new();
    let generation = advance_cleanup_generation();
    DISPLAY.dispatcher.cancel(generation);
    let mut result = Termination::default();
    let deadline = Instant::now() + Duration::from_secs(90);
    let never_stop = AtomicBool::new(false);
    let outcome = run_delayed_restore(
        generation,
        || true,
        |state| {
            let claimed = generation + 1;
            let context = RestoreContextGuard::enter(
                deadline.min(Instant::now() + RESTORE_OPERATION_TIMEOUT),
                move || !is_preserving_for_shutdown() && DISPLAY.cleanup_generation.load(Ordering::Acquire) == claimed,
            );
            DISPLAY.reset_generation.store(0, Ordering::Release);
            // The entire driver pool, not only configured or reserved slots: physical or other
            // drivers' outputs never get disconnect commands. Unknown helper completion fences
            // further mutation, even for the killswitch.
            let outputs = discover_managed_outputs();
            if !is_mutation_allowed() {
                return false;
            }
            let mut removed = true;
            for output in &outputs {
                if !is_mutation_allowed() {
                    return false;
                }
                removed &= disconnect_managed_output(output);
            }
            if !is_mutation_allowed() {
                return false;
            }
            // Virtual scanout ends before a slow saved restore
            context.0.deadline.set(deadline.min(Instant::now() + RESTORE_OPERATION_TIMEOUT));
            result.topology_restored = revert_locked(state, None, &mut RevertOutcome::default());
            context.0.deadline.set(deadline);
            let verify_deadline = deadline.min(Instant::now() + OUTPUT_VERIFICATION_TIMEOUT);
            let verified = is_mutation_allowed()
                && loop {
                    if !is_restore_allowed() {
                        break false;
                    }
                    if outputs.iter().all(|output| {
                        get_connector_path(output).and_then(|path| read_word(&path.join("status"))).as_deref()
                            == Some("disconnected")
                    }) {
                        break true;
                    }
                    thread::sleep(Duration::from_millis(50));
                    if Instant::now() >= verify_deadline {
                        break false;
                    }
                };
            result.virtual_displays_removed = verified && is_mutation_allowed() && removed;
            if result.virtual_displays_removed {
                result.physical_display_recovered = recover_emergency_physical_display();
                state.clear_ownership();
            }
            result.virtual_displays_removed
        },
        &never_stop,
        deadline,
        true,
    );
    result.virtual_displays_removed = outcome == Outcome::Restored;
    info!(
        "Linux private display: terminal cleanup removed={}, restored={}.",
        result.virtual_displays_removed, result.topology_restored
    );
    result
}

#[repr(C)]
pub struct Capabilities {
    backend_name: *const c_char,
    /// Independent monitors, separate from capture HDR support
    pub independent_outputs: bool,
    pub independent_outputs_ready: bool,
    independent_outputs_hdr: bool,
}

pub fn get_capabilities() -> Capabilities {
    let backend = |name: &'static std::ffi::CStr| Capabilities {
        backend_name: name.as_ptr(),
        independent_outputs: false,
        independent_outputs_ready: false,
        independent_outputs_hdr: false,
    };
    match get_backend() {
        Backend::Hyprland => backend(c"hyprland-kms-physical-sdr"),
        Backend::Gamescope => backend(c"gamescope"),
        Backend::Desktop => {
            let configured = get_configured_outputs();
            let has_doctor = get_doctor_path().is_some();
            // A dormant managed connector is healthy only while its kernel node and the
            // root-owned control endpoint both exist: a passive check, without IPC
            let ready = has_doctor
                && is_broker_socket_ready()
                && configured.iter().any(|output| {
                    if is_kernel_output(output) {
                        get_connector_path(output).is_some()
                    } else {
                        is_connector_connected(output)
                    }
                });
            Capabilities {
                independent_outputs: has_doctor && !configured.is_empty(),
                independent_outputs_ready: ready,
                independent_outputs_hdr: configured.iter().any(|output| is_hdr_capable(output)),
                ..backend(c"kscreen-vkms")
            }
        }
    }
}

pub fn is_kernel_pool_available() -> bool {
    !is_hyprland_kms_session() && !discover_managed_outputs().is_empty()
}

/// Dormant managed outputs and explicitly selected connected outputs are reservable
pub fn get_client_output_capacity() -> usize {
    let managed = discover_managed_outputs();
    get_private_outputs()
        .iter()
        .filter(|output| managed.contains(output) || is_connector_connected(output))
        .count()
}

fn get_basic_device(id: &str, friendly_name: &str) -> Value {
    json!({
        "device_id": id,
        "monitor_device_path": "",
        "display_name": id,
        "friendly_name": friendly_name,
        "edid": null,
        "info": null,
        "supported_refresh_rates": [],
    })
}

/// The devices as display_device JSON, None when KScreen can't be queried
pub fn enumerate_devices(full: bool) -> Option<Value> {
    match get_backend() {
        Backend::Hyprland => {
            Some(get_hyprland_outputs().iter().map(|output| get_basic_device(output, output)).collect())
        }
        Backend::Gamescope => Some(json!([get_basic_device("gamescope", "Gamescope compositor output")])),
        Backend::Desktop => {
            let configuration = query_configuration()?;
            Some(outputs(&configuration).iter().filter(|output| connected(output)).map(|output| {
                let id = name(output);
                let friendly = if is_kernel_output(id) {
                    format!("Vibeshine Private Display ({id})")
                } else {
                    id.to_owned()
                };
                let mut device = get_basic_device(id, &friendly);
                device["monitor_device_path"] =
                    json!(get_connector_path(id).map(|path| path.to_string_lossy().into_owned()).unwrap_or_default());
                if full && enabled(output) {
                    let (width, height) = get_size(output);
                    let pos = object(output, "pos");
                    let hdr_state = is_hdr_capable(id).then(|| if flag(output, "hdr") { "Enabled" } else { "Disabled" });
                    device["info"] = json!({
                        "resolution": {"width": width, "height": height},
                        "resolution_scale": {"type": "double", "value": number(output, "scale", 1.0)},
                        "refresh_rate": {"type": "double", "value": get_current_refresh(output)},
                        "primary": integer(output, "priority", 0) == 1,
                        "origin_point": {"x": integer(pos, "x", 0), "y": integer(pos, "y", 0)},
                        "hdr_state": hdr_state,
                    });
                    let rates: BTreeSet<u32> = get_modes(output)
                        .iter()
                        .map(|mode| (number(mode, "refreshRate", 0.0) * 1000.0).round() as u32)
                        .collect();
                    device["supported_refresh_rates"] = rates
                        .into_iter()
                        .map(|millihz| json!({"type": "rational", "value": {"numerator": millihz, "denominator": 1000}}))
                        .collect();
                }
                device
            }).collect())
        }
    }
}

/// The output capture opens for a requested one
pub fn get_capture_target(requested: &str) -> String {
    match get_backend() {
        Backend::Hyprland => {
            if !requested.is_empty() && get_hyprland_outputs().iter().any(|output| output == requested) {
                requested.to_owned()
            } else {
                // A nonempty unresolvable name makes KMS fail instead of choosing the first
                // output, which could be a preserved connector from a KDE host
                "__unsupported-hyprland-output__".into()
            }
        }
        Backend::Gamescope => "gamescope".into(),
        Backend::Desktop => requested.to_owned(),
    }
}
