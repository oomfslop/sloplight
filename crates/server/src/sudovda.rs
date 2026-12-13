//! SudoVDA virtual displays: creation with exact identity waits, removal, in-process ownership,
//! recovery monitors and HDR profiles

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString, c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::OwnedHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{mem, ptr};

use log::{debug, error, info, warn};
use parking_lot::ReentrantMutex;
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO, GetDisplayConfigBufferSizes,
    QDC_ALL_PATHS, QDC_DATABASE_CURRENT, QDC_ONLY_ACTIVE_PATHS, QDC_VIRTUAL_MODE_AWARE,
};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND,
    ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS,
    GetLastError, LUID,
};
use windows::Win32::Graphics::Gdi::{
    DISPLAYCONFIG_PATH_MODE_IDX_INVALID, GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFOEXW,
    MonitorFromPoint,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_ENUMERATE_SUB_KEYS, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD,
    REG_SAM_FLAGS, RRF_RT_REG_DWORD, RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
    RegSetValueExW,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::ColorSystem::InstallColorProfileW;
use windows::core::{GUID, PCWSTR, PWSTR, w};

use crate::vdisplay::{
    self, Device, enter_mutation, get_file_name, get_source_name, get_target_name, is_active,
    normalize_display_name, query_paths, to_utf8, wait_mutation,
};
use crate::vdriver::{self, AddedDisplay, Cancel, Stop};
use crate::win::{get_user_token, impersonate, is_running_as_system};

const TEARDOWN_COOLDOWN: Duration = Duration::from_millis(250);
const STABILITY_RECHECK_DELAY: Duration = Duration::from_millis(125);
const IDENTITY_TIMEOUT: Duration = Duration::from_secs(2);
const IDENTITY_POLL_INTERVAL: Duration = Duration::from_millis(50);
const CREATION_ATTEMPTS: u32 = 3;
const RECOVERY_STABLE_REQUIREMENT: Duration = Duration::from_secs(2);
const RECOVERY_CHECK_INTERVAL: Duration = Duration::from_millis(150);
const RECOVERY_RETRY_DELAY: Duration = Duration::from_millis(350);
const RECOVERY_MISSING_GRACE: Duration = Duration::from_millis(500);
const RECOVERY_INACTIVE_GRACE: Duration = Duration::from_secs(1);
const RECOVERY_NO_ACTIVE_GRACE: Duration = Duration::from_secs(10);
const RECOVERY_POST_SUCCESS_GRACE: Duration = Duration::from_secs(3);
const RECOVERY_MAX_ATTEMPTS_BACKOFF: Duration = Duration::from_secs(5);
const RECOVERY_MAX_BACKOFF: Duration = Duration::from_secs(60);
const RECOVERY_MAX_BACKOFF_CYCLES: u32 = 5;

const STATUS_OK: i32 = 0;
const STATUS_UNKNOWN: i32 = 1;
const SELECTION_UNKNOWN: i32 = 0;
const SELECTION_SUDOVDA: i32 = 2;

/// What the C++ side provides: the process-wide driver status, the configured render adapter
/// and scale, and the state file
#[repr(C)]
pub struct Host {
    set_driver_status: extern "C" fn(status: i32, selection: i32),
    get_driver_status: extern "C" fn() -> i32,
    apply_render_adapter: extern "C" fn(context: *const c_char) -> bool,
    get_scale_percent: extern "C" fn(width: u32, height: u32) -> u32,
    save_guid: extern "C" fn(guid: *const c_char),
}

static HOST: OnceLock<Host> = OnceLock::new();

pub fn init(host: Host) {
    let _ = HOST.set(host);
}

fn host() -> &'static Host {
    HOST.get().expect("sudovda::init wasn't called")
}

/// A C++ std::function, released when dropped
#[repr(C)]
pub struct Callback {
    context: *mut c_void,
    call: unsafe extern "C" fn(context: *mut c_void),
    release: unsafe extern "C" fn(context: *mut c_void),
}

// The C++ side only stores callbacks that may run on any thread
unsafe impl Send for Callback {}
unsafe impl Sync for Callback {}

impl Drop for Callback {
    fn drop(&mut self) {
        unsafe { (self.release)(self.context) };
    }
}

/// A created display as C++ sees it; null strings are absent
#[repr(C)]
pub struct RawDisplay {
    display_name: *const c_char,
    device_id: *const c_char,
    client_name: *const c_char,
    monitor_path: *const c_char,
    reused_existing: bool,
}

#[derive(Clone, Default)]
pub struct Created {
    display_name: Option<String>,
    device_id: Option<String>,
    client_name: Option<String>,
    monitor_path: Option<String>,
    reused_existing: bool,
}

fn to_c_string(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap()
}

impl Created {
    pub fn with_raw<R>(&self, f: impl FnOnce(&RawDisplay) -> R) -> R {
        let strings = [
            &self.display_name,
            &self.device_id,
            &self.client_name,
            &self.monitor_path,
        ]
        .map(|s| s.as_deref().map(to_c_string));
        let get = |index: usize| strings[index].as_ref().map_or(ptr::null(), |s| s.as_ptr());
        f(&RawDisplay {
            display_name: get(0),
            device_id: get(1),
            client_name: get(2),
            monitor_path: get(3),
            reused_existing: self.reused_existing,
        })
    }
}

/// Raw bytes in memory order, like uuid_t::string
pub fn format_guid(guid: &GUID) -> String {
    let bytes: [u8; 16] = unsafe { mem::transmute(*guid) };
    format!("{:X}", uuid::Uuid::from_bytes(bytes).hyphenated())
}

/// Workers keyed by name: a start replaces the running worker of its key
struct Registry {
    state: Mutex<RegistryState>,
    changed: Condvar,
    scheduling: Mutex<()>,
    shutdown: AtomicBool,
}

#[derive(Default)]
struct RegistryState {
    entries: BTreeMap<String, Worker>,
    transitions: BTreeSet<String>,
}

struct Worker {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Registry {
    const fn new() -> Self {
        Self {
            state: Mutex::new(RegistryState {
                entries: BTreeMap::new(),
                transitions: BTreeSet::new(),
            }),
            changed: Condvar::new(),
            scheduling: Mutex::new(()),
            shutdown: AtomicBool::new(false),
        }
    }

    fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    fn start(&self, key: String, worker: impl FnOnce(Stop) + Send + 'static) -> bool {
        let mut worker = Some(worker);
        loop {
            {
                let state = self.state.lock().unwrap();
                let _state = self
                    .changed
                    .wait_while(state, |state| {
                        !self.is_shutdown() && state.transitions.contains(&key)
                    })
                    .unwrap();
                if self.is_shutdown() {
                    return false;
                }
            }
            let replaced = {
                let _scheduling = self.scheduling.lock().unwrap();
                if self.is_shutdown() {
                    return false;
                }
                let mut state = self.state.lock().unwrap();
                if state.transitions.contains(&key) {
                    continue;
                }
                if let Some(existing) = state.entries.get(&key) {
                    existing.stop.store(true, Ordering::Release);
                    if existing.thread.thread().id() == thread::current().id() {
                        return false;
                    }
                    let existing = state.entries.remove(&key).unwrap();
                    state.transitions.insert(key.clone());
                    self.changed.notify_all();
                    existing
                } else {
                    let stop = Arc::new(AtomicBool::new(false));
                    let worker = worker.take().unwrap();
                    let flag = stop.clone();
                    let Ok(thread) = thread::Builder::new()
                        .spawn(move || worker(Stop::new(move || flag.load(Ordering::Acquire))))
                    else {
                        return false;
                    };
                    state.entries.insert(key, Worker { stop, thread });
                    return true;
                }
            };
            let _ = replaced.thread.join();
            self.state.lock().unwrap().transitions.remove(&key);
            self.changed.notify_all();
        }
    }

    fn request_stop(&self, key: &str) {
        let state = self.state.lock().unwrap();
        if let Some(worker) = state.entries.get(key) {
            worker.stop.store(true, Ordering::Release);
        }
        self.changed.notify_all();
    }

    fn request_stop_all(&self) {
        let state = self.state.lock().unwrap();
        for worker in state.entries.values() {
            worker.stop.store(true, Ordering::Release);
        }
        self.changed.notify_all();
    }

    fn request_shutdown(&self) {
        let _scheduling = self.scheduling.lock().unwrap();
        self.shutdown.store(true, Ordering::Release);
        self.request_stop_all();
    }

    fn join_all(&self) {
        self.request_shutdown();
        let current = thread::current().id();
        let state = self.state.lock().unwrap();
        if state
            .entries
            .values()
            .any(|worker| worker.thread.thread().id() == current)
        {
            return;
        }
        let mut state = self
            .changed
            .wait_while(state, |state| !state.transitions.is_empty())
            .unwrap();
        while let Some((_, worker)) = state.entries.pop_first() {
            worker.stop.store(true, Ordering::Release);
            drop(state);
            let _ = worker.thread.join();
            state = self.state.lock().unwrap();
        }
    }
}

static RECOVERY_MONITORS: Registry = Registry::new();
static WATCHDOG_FAILURE_CALLBACKS: Registry = Registry::new();
/// Recovery can recreate a display before Windows publishes its monitor path: its deferred
/// HDR work is owned so shutdown can cancel and join it
static DEFERRED_HDR_PROFILES: Registry = Registry::new();

/// Keyed by GUID::to_u128
struct Owned {
    /// The handle generation and adapter of the render-adapter request a display was created with
    provenance: BTreeMap<u128, (u64, LUID)>,
    /// The exact device IDs of published displays
    identities: BTreeMap<u128, String>,
}

/// Recovery, stream teardown and watchdog failure handling all touch the same driver handle:
/// serialized, while cancellation can be requested before a remover waits for it
static OPERATION: ReentrantMutex<RefCell<Owned>> = ReentrantMutex::new(RefCell::new(Owned {
    provenance: BTreeMap::new(),
    identities: BTreeMap::new(),
}));
static TRACKED: Mutex<Vec<GUID>> = Mutex::new(Vec::new());
static LAST_TEARDOWN: Mutex<Option<Instant>> = Mutex::new(None);
static WATCHDOG_FAILED: Mutex<Option<Arc<Callback>>> = Mutex::new(None);
static WATCHDOG_FAILURE_PENDING: AtomicBool = AtomicBool::new(false);
static PHYSICAL_PROFILES: Mutex<Vec<(String, Option<String>)>> = Mutex::new(Vec::new());

fn open_with_status(stop: &Stop, allow_reinstall: bool, allow_recovery: bool) -> i32 {
    let Some(_scope) = enter_mutation() else {
        return -1;
    };
    (host().set_driver_status)(STATUS_UNKNOWN, SELECTION_UNKNOWN);
    let status = {
        let _operation = OPERATION.lock();
        vdriver::open_sudovda(stop, allow_reinstall, allow_recovery)
    };
    (host().set_driver_status)(status, SELECTION_SUDOVDA);
    status
}

pub fn open() -> i32 {
    open_with_status(&Stop::default(), true, true)
}

pub fn close() {
    let Some(_scope) = enter_mutation() else {
        return;
    };
    let _operation = OPERATION.lock();
    vdriver::close_sudovda();
}

fn ensure_ready_with(wait_cooldown: bool, stop: &Stop, allow_reinstall: bool) -> bool {
    let _operation = OPERATION.lock();
    vdriver::ensure_sudovda_ready(wait_cooldown, stop, allow_reinstall)
}

pub fn ensure_ready() -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    ensure_ready_with(false, &Stop::default(), true)
}

pub fn set_render_adapter(luid: LUID, name: &str, dedicated: u64, shared: u64) -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    let _operation = OPERATION.lock();
    vdriver::set_sudovda_render_adapter(luid, name, dedicated, shared)
}

pub fn duplicate_handle() -> Result<Option<OwnedHandle>, ()> {
    let _operation = OPERATION.lock();
    vdriver::duplicate_sudovda_handle()
}

pub fn is_installed() -> bool {
    let _operation = OPERATION.lock();
    vdriver::is_sudovda_installed()
}

fn dispatch_watchdog_failure() {
    let Some(failed) = WATCHDOG_FAILED.lock().unwrap().clone() else {
        return;
    };
    // A callback already closing the driver may be joining the watchdog
    if WATCHDOG_FAILURE_PENDING.swap(true, Ordering::AcqRel) {
        return;
    }
    let started = WATCHDOG_FAILURE_CALLBACKS.start("watchdog-failure".into(), move |stop| {
        if !stop.is_stopped()
            && let Some(_scope) = wait_mutation(&stop)
        {
            unsafe { (failed.call)(failed.context) };
        }
        WATCHDOG_FAILURE_PENDING.store(false, Ordering::Release);
    });
    if !started {
        WATCHDOG_FAILURE_PENDING.store(false, Ordering::Release);
        error!("SudoVDA watchdog: failed to queue failure callback.");
    }
}

fn start_watchdog_with(failed: Arc<Callback>, stop: &Stop) -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    let _operation = OPERATION.lock();
    if stop.is_stopped() {
        return false;
    }
    vdriver::stop_sudovda_watchdog();
    if stop.is_stopped() {
        return false;
    }
    // Kept so recovery can restart the watchdog with it
    *WATCHDOG_FAILED.lock().unwrap() = Some(failed);
    vdriver::start_sudovda_watchdog(dispatch_watchdog_failure, stop.clone())
}

pub fn start_watchdog(failed: Callback) -> bool {
    start_watchdog_with(Arc::new(failed), &Stop::default())
}

fn get_render_adapter() -> Option<(u64, LUID)> {
    let _operation = OPERATION.lock();
    vdriver::get_sudovda_render_adapter()
}

fn record_provenance(guid: GUID, request: (u64, LUID)) -> bool {
    let operation = OPERATION.lock();
    if get_render_adapter() != Some(request) {
        error!(
            "Cannot record SudoVDA render-adapter request provenance for guid={} because the creation-time request is no longer current.",
            format_guid(&guid)
        );
        return false;
    }
    operation
        .borrow_mut()
        .provenance
        .insert(guid.to_u128(), request);
    true
}

fn has_provenance(guid: GUID) -> bool {
    OPERATION
        .lock()
        .borrow()
        .provenance
        .contains_key(&guid.to_u128())
}

fn get_provenance_guids() -> Vec<GUID> {
    OPERATION
        .lock()
        .borrow()
        .provenance
        .keys()
        .map(|&key| GUID::from_u128(key))
        .collect()
}

fn get_identity(guid: GUID) -> Option<String> {
    OPERATION
        .lock()
        .borrow()
        .identities
        .get(&guid.to_u128())
        .cloned()
}

fn does_provenance_match(guid: GUID, context: &str) -> bool {
    let operation = OPERATION.lock();
    let provenance = operation.borrow().provenance.get(&guid.to_u128()).copied();
    let matches = provenance.is_some() && get_render_adapter() == provenance;
    if !matches {
        error!(
            "SudoVDA render-adapter request provenance is absent or stale for {context} (guid={}); this records accepted requests, not the adapter observed by AssignSwapChain.",
            format_guid(&guid)
        );
    }
    matches
}

/// Whether the display was created with the requested adapter on the open handle
pub fn does_render_adapter_match(guid: GUID, requested: LUID, context: &str) -> bool {
    let operation = OPERATION.lock();
    let provenance = operation.borrow().provenance.get(&guid.to_u128()).copied();
    let current = get_render_adapter();
    let matches = current.is_some_and(|(_, luid)| luid == requested)
        && provenance.is_some_and(|(generation, luid)| {
            current.is_some_and(|(current, _)| current == generation) && luid == requested
        });
    if !matches {
        error!(
            "SudoVDA render-adapter request provenance does not match the configured request for {context} (guid={}); this comparison does not observe AssignSwapChain.",
            format_guid(&guid)
        );
    }
    matches
}

fn track_created(guid: GUID, created: &Created) -> bool {
    let operation = OPERATION.lock();
    if !does_provenance_match(guid, "SudoVDA virtual display publication") {
        return false;
    }
    let Some(device_id) = created.device_id.clone().filter(|id| !id.is_empty()) else {
        error!(
            "Cannot publish SudoVDA virtual display ownership for guid={} because no exact device identity was resolved.",
            format_guid(&guid)
        );
        return false;
    };
    operation
        .borrow_mut()
        .identities
        .insert(guid.to_u128(), device_id);
    let mut tracked = TRACKED.lock().unwrap();
    if !tracked.contains(&guid) {
        tracked.push(guid);
    }
    true
}

fn track_removed(guid: GUID) {
    TRACKED.lock().unwrap().retain(|entry| *entry != guid);
    let operation = OPERATION.lock();
    let mut owned = operation.borrow_mut();
    owned.provenance.remove(&guid.to_u128());
    owned.identities.remove(&guid.to_u128());
}

pub fn is_tracked(guid: GUID) -> bool {
    TRACKED.lock().unwrap().contains(&guid)
}

fn get_owned_guids(except: Option<GUID>) -> Vec<GUID> {
    let mut guids: Vec<GUID> = TRACKED
        .lock()
        .unwrap()
        .iter()
        .copied()
        .filter(|guid| Some(*guid) != except)
        .collect();
    for guid in get_provenance_guids() {
        if Some(guid) != except && !guids.contains(&guid) {
            guids.push(guid);
        }
    }
    guids
}

fn is_sudovda_device(device: &Device) -> bool {
    let path = device.monitor_path.to_ascii_uppercase();
    (!path.is_empty() && (path.contains("SUDOVDA") || path.contains("SUDOMAKER")))
        || device
            .friendly_name
            .eq_ignore_ascii_case("SudoMaker Virtual Display Adapter")
        || device
            .edid_manufacturer
            .as_ref()
            .is_some_and(|id| id.eq_ignore_ascii_case("SMK"))
}

fn enumerate_sudovda() -> impl Iterator<Item = Device> {
    vdisplay::enumerate_devices()
        .into_iter()
        .filter(is_sudovda_device)
}

fn is_usable(device: &Device) -> bool {
    device.resolution.is_some() && !device.display_name.is_empty()
}

fn note_teardown() {
    *LAST_TEARDOWN.lock().unwrap() = Some(Instant::now());
}

fn wait_teardown_cooldown(stop: &Stop) -> bool {
    let last = *LAST_TEARDOWN.lock().unwrap();
    if let Some(remaining) = last
        .map(|at| (at + TEARDOWN_COOLDOWN).saturating_duration_since(Instant::now()))
        .filter(|remaining| !remaining.is_zero())
    {
        debug!(
            "Delaying virtual display creation for {} ms to let teardown settle.",
            remaining.as_millis()
        );
        if stop.wait(remaining) {
            return false;
        }
    }
    !stop.is_stopped()
}

/// Runs as the console user when there is one; the C++ server's QueryDisplayConfig needs the
/// user's session when it runs as SYSTEM
fn run_as_user<R>(function: impl FnOnce() -> R) -> Option<R> {
    impersonate(&get_user_token(true)?, function)
}

struct Identity {
    source_name: Option<String>,
    monitor_path: Option<String>,
}

fn query_identity_once(added: &AddedDisplay) -> Option<Identity> {
    // QDC_DATABASE_CURRENT without a topology ID fails, so this never finds the path
    let (paths, _) = query_paths(QDC_VIRTUAL_MODE_AWARE | QDC_DATABASE_CURRENT).ok()?;
    let path = paths.iter().find(|path| {
        path.targetInfo.adapterId == added.adapter_luid && path.targetInfo.id == added.target_id
    })?;
    let non_empty = |s: String| Some(s).filter(|s| !s.is_empty());
    Some(Identity {
        source_name: get_source_name(path).and_then(non_empty),
        monitor_path: get_target_name(path)
            .and_then(|target| non_empty(to_utf8(&target.monitorDevicePath))),
    })
}

fn query_identity(added: &AddedDisplay) -> Option<Identity> {
    if let Some(identity) = query_identity_once(added) {
        return Some(identity);
    }
    let Some(token) = get_user_token(true) else {
        debug!("query_display_config_identity: unable to retrieve user token");
        return None;
    };
    let result = impersonate(&token, || query_identity_once(added));
    if result.is_none() {
        debug!("query_display_config_identity: impersonation failed");
    }
    result.flatten()
}

fn to_created(device: &Device) -> Created {
    Created {
        display_name: Some(device.display_name.clone()),
        device_id: Some(device.device_id.clone()),
        monitor_path: Some(device.monitor_path.clone()).filter(|path| !path.is_empty()),
        ..Default::default()
    }
}

fn has_resolution(device: &Device, width: u32, height: u32) -> bool {
    is_usable(device) && device.resolution == Some((width, height))
}

fn wait_for_exact_device(device_id: &str, width: u32, height: u32, stop: &Stop) -> Option<Created> {
    if device_id.is_empty() {
        return None;
    }
    let deadline = Instant::now() + IDENTITY_TIMEOUT;
    while !stop.is_stopped() && Instant::now() < deadline {
        let mut exact = None;
        for device in enumerate_sudovda() {
            if device.device_id.is_empty() || !device.device_id.eq_ignore_ascii_case(device_id) {
                continue;
            }
            if exact.is_some() {
                error!("Exact SudoVDA device identity is ambiguous: device_id='{device_id}'.");
                return None;
            }
            exact = Some(device);
        }
        if let Some(device) = exact.filter(|device| has_resolution(device, width, height)) {
            return Some(to_created(&device));
        }
        if stop.wait(IDENTITY_POLL_INTERVAL) {
            return None;
        }
    }
    None
}

fn wait_for_added_identity(
    added: &AddedDisplay,
    width: u32,
    height: u32,
    stop: &Stop,
) -> Option<Created> {
    let deadline = Instant::now() + IDENTITY_TIMEOUT;
    let mut identity: Option<Identity> = None;
    let mut added_name = None;
    let describe = || {
        format!(
            "adapter_luid={}:{}, target_id={}",
            added.adapter_luid.HighPart, added.adapter_luid.LowPart, added.target_id
        )
    };
    while !stop.is_stopped() && Instant::now() < deadline {
        if let Some(current) = query_identity(added) {
            identity = Some(current);
        }
        if let Some(name) = vdriver::get_sudovda_added_name(added).filter(|name| !name.is_empty()) {
            added_name = Some(String::from_utf16_lossy(&name));
        }
        let monitor_path = identity
            .as_ref()
            .and_then(|identity| identity.monitor_path.clone());
        let mut gdi_names = Vec::new();
        if let Some(name) = identity
            .as_ref()
            .and_then(|identity| identity.source_name.as_ref())
        {
            gdi_names.push(normalize_display_name(name));
        }
        if let Some(name) = &added_name {
            let name = normalize_display_name(name);
            if !gdi_names.contains(&name) {
                gdi_names.push(name);
            }
        }
        if monitor_path.is_some() || !gdi_names.is_empty() {
            let mut exact: Option<Device> = None;
            for device in enumerate_sudovda() {
                if device.device_id.is_empty() {
                    continue;
                }
                let path_matches = monitor_path.as_ref().is_some_and(|path| {
                    !device.monitor_path.is_empty()
                        && device.monitor_path.eq_ignore_ascii_case(path)
                });
                let name_matches = monitor_path.is_none()
                    && !device.display_name.is_empty()
                    && gdi_names.contains(&normalize_display_name(&device.display_name));
                if !path_matches && !name_matches {
                    continue;
                }
                if exact
                    .as_ref()
                    .is_some_and(|exact| !exact.device_id.eq_ignore_ascii_case(&device.device_id))
                {
                    error!(
                        "AddVirtualDisplay output-bound identity matched multiple SudoVDA devices ({}).",
                        describe()
                    );
                    return None;
                }
                exact = Some(device);
            }
            if let Some(device) = exact.filter(|device| has_resolution(device, width, height)) {
                return Some(to_created(&device));
            }
        }
        if stop.wait(IDENTITY_POLL_INTERVAL) {
            return None;
        }
    }
    error!(
        "Timed out resolving an exact active SudoVDA device identity from AddVirtualDisplay output ({}).",
        describe()
    );
    None
}

fn matches_name(device: &Device, normalized: &str) -> bool {
    [&device.display_name, &device.friendly_name]
        .iter()
        .any(|name| {
            let name = normalize_display_name(name);
            !name.is_empty() && name == normalized
        })
}

fn is_present(display_name: Option<&str>, device_id: Option<&str>) -> bool {
    let normalized = display_name
        .filter(|name| !name.is_empty())
        .map(normalize_display_name);
    let device_id = device_id.filter(|id| !id.is_empty());
    enumerate_sudovda().any(|device| match device_id {
        Some(id) => !device.device_id.is_empty() && device.device_id.eq_ignore_ascii_case(id),
        None => normalized
            .as_ref()
            .is_none_or(|normalized| matches_name(&device, normalized)),
    })
}

fn confirm_persistence(created: &Created, stop: &Stop) -> bool {
    let name = created.display_name.as_deref().unwrap_or("(pending)");
    let device_id = created.device_id.as_deref().unwrap_or("(unknown)");
    let delay = STABILITY_RECHECK_DELAY.as_millis();
    let present = || {
        is_present(
            created.display_name.as_deref(),
            created.device_id.as_deref(),
        )
    };
    if stop.is_stopped() {
        return false;
    }
    if !present() {
        warn!(
            "Virtual display '{name}' device_id='{device_id}' missing immediately after creation."
        );
        return false;
    }
    if stop.wait(STABILITY_RECHECK_DELAY) || stop.is_stopped() {
        return false;
    }
    if !present() {
        warn!(
            "Virtual display '{name}' device_id='{device_id}' disappeared within {delay}ms of confirmation."
        );
        return false;
    }
    debug!(
        "Virtual display '{name}' device_id='{device_id}' remained present after {delay}ms stability recheck."
    );
    true
}

fn wait_for_teardown(display_name: &str, timeout: Duration, stop: &Stop) -> bool {
    let normalized = normalize_display_name(display_name);
    if normalized.is_empty() {
        return true;
    }
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if stop.is_stopped() {
            return false;
        }
        if !enumerate_sudovda().any(|device| matches_name(&device, &normalized)) {
            return true;
        }
        if stop.wait(Duration::from_millis(100)) {
            return false;
        }
    }
    false
}

fn resolve_monitor_path_once(
    display_name: Option<&str>,
    device_id: Option<&str>,
    client_name: Option<&str>,
) -> Option<String> {
    let normalize = |s: Option<&str>| s.filter(|s| !s.is_empty()).map(normalize_display_name);
    let (target, device_id, client_name) = (
        normalize(display_name),
        normalize(device_id),
        normalize(client_name),
    );
    let (mut path_count, mut mode_count) = (0, 0);
    let flags =
        if unsafe { GetDisplayConfigBufferSizes(QDC_ALL_PATHS, &mut path_count, &mut mode_count) }
            == ERROR_SUCCESS
        {
            QDC_ALL_PATHS
        } else {
            QDC_ONLY_ACTIVE_PATHS
        };
    let (paths, modes) = query_paths(flags).ok()?;
    let get_monitor_path = |path: &DISPLAYCONFIG_PATH_INFO| {
        get_target_name(path)
            .map(|target| to_utf8(&target.monitorDevicePath))
            .filter(|path| !path.is_empty())
    };
    // Without identifiers (an unset physical output): the primary display
    if target.is_none() && device_id.is_none() && client_name.is_none() {
        let is_primary = |path: &DISPLAYCONFIG_PATH_INFO| {
            let index = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
            is_active(path)
                && index != DISPLAYCONFIG_PATH_MODE_IDX_INVALID
                && modes.get(index as usize).is_some_and(|mode| {
                    let position = unsafe { mode.Anonymous.sourceMode.position };
                    mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                        && position.x == 0
                        && position.y == 0
                })
        };
        return paths
            .iter()
            .filter(|path| is_primary(path))
            .chain(paths.iter().filter(|path| is_active(path)))
            .chain(&paths)
            .find_map(get_monitor_path);
    }
    let matches = |name: &Option<String>| {
        name.as_ref()
            .is_some_and(|name| Some(name) == target.as_ref() || Some(name) == device_id.as_ref())
    };
    for path in &paths {
        let Some(name) = get_target_name(path) else {
            continue;
        };
        let monitor_path = to_utf8(&name.monitorDevicePath);
        if monitor_path.is_empty() {
            continue;
        }
        let friendly = Some(to_utf8(&name.monitorFriendlyDeviceName))
            .filter(|name| !name.is_empty())
            .map(|name| normalize_display_name(&name));
        // Virtual displays are named after their client
        if friendly.is_some() && friendly == client_name {
            return Some(monitor_path);
        }
        if matches(&friendly) {
            return Some(monitor_path);
        }
        let Some(source) = get_source_name(path) else {
            continue;
        };
        let source = Some(source)
            .filter(|name| !name.is_empty())
            .map(|name| normalize_display_name(&name));
        if matches(&source) {
            return Some(monitor_path);
        }
    }
    None
}

fn resolve_monitor_path(
    display_name: Option<&str>,
    device_id: Option<&str>,
    attempts: u32,
    delay: Duration,
    client_name: Option<&str>,
    stop: &Stop,
) -> Option<String> {
    let retry = || {
        for attempt in 0..attempts {
            if stop.is_stopped() {
                return None;
            }
            if let Some(path) = resolve_monitor_path_once(display_name, device_id, client_name) {
                return Some(path);
            }
            if attempt + 1 < attempts && stop.wait(delay) {
                return None;
            }
        }
        None
    };
    if let Some(path) = retry() {
        return Some(path);
    }
    if stop.is_stopped() {
        return None;
    }
    run_as_user(retry).flatten()
}

fn resolve_any_name() -> Option<String> {
    enumerate_sudovda().find_map(|device| {
        [device.display_name, device.device_id]
            .into_iter()
            .find(|name| !name.is_empty())
    })
}

fn get_primary_gdi_name() -> Option<String> {
    let monitor = unsafe { MonitorFromPoint(Default::default(), MONITOR_DEFAULTTOPRIMARY) };
    if monitor.is_invalid() {
        return None;
    }
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }
        .as_bool()
        .then(|| to_utf8(&info.szDevice))
        .filter(|name| !name.is_empty())
}

fn get_session_id() -> u32 {
    let mut session = 0;
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }.is_err() {
        return 0;
    }
    session
}

struct HdrProfile {
    display_name: Option<String>,
    device_id: Option<String>,
    monitor_path: Option<String>,
    client_name: String,
    profile: Option<std::path::PathBuf>,
    is_virtual: bool,
    /// Recovery work is bound to one GUID: if that display disappears, it must not fall back
    /// to another one, which may belong to a newer session
    allow_fallback: bool,
}

impl HdrProfile {
    fn resolve_monitor_path(&self, stop: &Stop) -> Option<String> {
        if let Some(path) = self.monitor_path.clone().filter(|path| !path.is_empty()) {
            return Some(path);
        }
        let resolve = |name: Option<&str>, id: Option<&str>| {
            resolve_monitor_path(name, id, 50, Duration::from_millis(100), None, stop)
        };
        if !self.is_virtual {
            let has_identifiers = self.display_name.as_ref().is_some_and(|n| !n.is_empty())
                || self.device_id.as_ref().is_some_and(|id| !id.is_empty());
            let display_name = if has_identifiers {
                debug!(
                    "HDR profile: applying to physical display for client '{}' display_name='{}' device_id='{}'.",
                    self.client_name,
                    self.display_name.as_deref().unwrap_or("(none)"),
                    self.device_id.as_deref().unwrap_or("(none)")
                );
                self.display_name.clone()
            } else {
                let name = get_primary_gdi_name();
                debug!(
                    "HDR profile: applying to primary physical display for client '{}'.",
                    self.client_name
                );
                name
            };
            return resolve(display_name.as_deref(), self.device_id.as_deref());
        }
        // The client name may be stale: the explicit identifiers, else the active virtual display
        let path = resolve(self.display_name.as_deref(), self.device_id.as_deref());
        if !self.allow_fallback || stop.is_stopped() || path.as_ref().is_some_and(|p| !p.is_empty())
        {
            return path;
        }
        let (name, id) = (resolve_any_name(), resolve_any_device_id());
        if name.is_none() && id.is_none() {
            return path;
        }
        debug!(
            "HDR profile: virtual display monitor path unresolved; falling back to active virtual display. active_name='{}' active_device_id='{}'.",
            name.as_deref().unwrap_or("(none)"),
            id.as_deref().unwrap_or("(none)")
        );
        resolve(name.as_deref(), id.as_deref())
    }

    /// Whether it's associated and whether access was denied
    fn apply_for_scope(
        &self,
        monitor_path: &str,
        system_wide: bool,
        stop: &Stop,
        outcome: &mut HdrOutcome,
    ) -> (bool, bool) {
        if stop.is_stopped() {
            return (false, false);
        }
        let existing = (self.is_virtual || self.profile.is_some())
            .then(|| vdisplay::read_profile_association(monitor_path, system_wide))
            .flatten()
            .filter(|existing| !existing.is_empty());
        // Physical displays get their pre-stream association back when the stream ends
        if !system_wide && !self.is_virtual && self.profile.is_some() {
            let mut restore = PHYSICAL_PROFILES.lock().unwrap();
            if !restore.iter().any(|(path, _)| path == monitor_path) {
                restore.push((monitor_path.to_owned(), existing.clone()));
            }
        }
        let profile_name = self.profile.as_ref().map(|path| {
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
        let is_profile = |name: &str| {
            profile_name
                .as_ref()
                .is_some_and(|profile| get_file_name(name).eq_ignore_ascii_case(profile))
        };
        // Windows can reuse a virtual monitor whose association belongs to an older display
        if self.is_virtual
            && let Some(existing) = &existing
            && !is_profile(existing)
        {
            if stop.is_stopped() {
                return (false, false);
            }
            debug!(
                "HDR profile: clearing mismatched profile '{existing}' from virtual display for client '{}'.",
                self.client_name
            );
            if vdisplay::clear_profile_association(monitor_path, Some(existing), system_wide) {
                outcome.cleared = true;
            } else {
                debug!(
                    "HDR profile: failed to clear mismatched profile association for client '{}' (monitor path: '{monitor_path}').",
                    self.client_name
                );
            }
        }
        let (Some(profile), Some(profile_name)) = (&self.profile, &profile_name) else {
            return (false, false);
        };
        if stop.is_stopped() {
            return (false, false);
        }
        if !outcome.cleared && existing.as_deref().is_some_and(is_profile) {
            let monitor_wide: Vec<u16> = monitor_path.encode_utf16().collect();
            let active = vdisplay::get_color_profile(&monitor_wide, system_wide)
                .map(|active| String::from_utf16_lossy(&active));
            if active.as_deref().is_some_and(is_profile) {
                outcome.already_associated = true;
                return (true, false);
            }
        }
        debug!(
            "HDR profile: applying '{profile_name}' for client '{}'.",
            self.client_name
        );
        let wide: Vec<u16> = profile.as_os_str().encode_wide().chain([0]).collect();
        if !unsafe { InstallColorProfileW(PCWSTR::null(), PCWSTR(wide.as_ptr())) }.as_bool() {
            let error = unsafe { GetLastError() };
            if error != ERROR_ALREADY_EXISTS && error != ERROR_FILE_EXISTS {
                warn!(
                    "HDR profile: InstallColorProfileW failed ({}) for '{profile_name}'; attempting registry association anyway.",
                    error.0
                );
            }
        }
        if stop.is_stopped() {
            return (false, false);
        }
        // Advanced Color associations notify Windows to consume the MHC2 luminance metadata.
        // Keep the registry write only as a compatibility fallback for older systems.
        let (success, status) =
            vdisplay::write_profile_association(monitor_path, profile_name, system_wide);
        if !success {
            warn!(
                "HDR profile: failed to associate '{profile_name}' with monitor '{monitor_path}' for client '{}' (scope={}).",
                self.client_name,
                if system_wide {
                    "system_wide"
                } else {
                    "current_user"
                }
            );
        }
        (success, !success && status == ERROR_ACCESS_DENIED.0)
    }

    fn apply(&self, stop: &Stop) {
        let Some(_scope) = wait_mutation(stop) else {
            return;
        };
        if stop.is_stopped() {
            return;
        }
        let monitor_path = self.resolve_monitor_path(stop);
        if stop.is_stopped() {
            return;
        }
        let Some(monitor_path) = monitor_path.filter(|path| !path.is_empty()) else {
            if self.profile.is_some() {
                warn!(
                    "HDR profile: skipped - monitor device path unavailable for '{}'.",
                    self.client_name
                );
                debug!(
                    "HDR profile: resolve context display_name='{}' device_id='{}'.",
                    self.display_name.as_deref().unwrap_or("(none)"),
                    self.device_id.as_deref().unwrap_or("(none)")
                );
            }
            return;
        };
        let mut outcome = HdrOutcome::default();
        let running_as_system = is_running_as_system();
        let mut apply = || {
            if stop.is_stopped() {
                return;
            }
            let (success, access_denied) =
                self.apply_for_scope(&monitor_path, false, stop, &mut outcome);
            outcome.success = success;
            if !stop.is_stopped()
                && !success
                && self.is_virtual
                && running_as_system
                && access_denied
            {
                debug!(
                    "HDR profile: access denied in current-user scope; retrying system-wide association for monitor '{monitor_path}'."
                );
                outcome.success = self
                    .apply_for_scope(&monitor_path, true, stop, &mut outcome)
                    .0;
            }
        };
        if let Some(token) = get_user_token(true) {
            if impersonate(&token, &mut apply).is_none() {
                debug!(
                    "HDR profile: impersonation failed (ec=13) for '{}'.",
                    self.client_name
                );
            }
        } else {
            if get_session_id() == 0 {
                if self.profile.is_some() {
                    warn!(
                        "HDR profile: skipped - unable to retrieve user token for '{}'.",
                        self.client_name
                    );
                }
                return;
            }
            debug!(
                "HDR profile: no user token; applying in current user context for '{}'.",
                self.client_name
            );
            apply();
        }
        if stop.is_stopped() {
            return;
        }
        let profile_name = self.profile.as_ref().map(|path| {
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
        match profile_name {
            Some(name) if outcome.success && outcome.already_associated => info!(
                "HDR color profile '{name}' already associated for client '{}'.",
                self.client_name
            ),
            Some(name) if outcome.success => info!(
                "Applied HDR color profile '{name}' for client '{}'.",
                self.client_name
            ),
            None if outcome.cleared => info!(
                "Cleared mismatched HDR color profile association for client '{}'.",
                self.client_name
            ),
            _ => {}
        }
    }
}

#[derive(Default)]
struct HdrOutcome {
    success: bool,
    already_associated: bool,
    cleared: bool,
}

fn apply_hdr_profile(
    created: &Created,
    hdr_profile: Option<&str>,
    is_virtual: bool,
    wait: bool,
    stop: &Stop,
    deferred_key: Option<String>,
) {
    if stop.is_stopped() {
        return;
    }
    // Physical outputs are left untouched unless the user explicitly selected a profile; an
    // empty selection must clear a stale association of a virtual one
    let selection = hdr_profile.filter(|profile| !profile.is_empty());
    if selection.is_none() && !is_virtual {
        return;
    }
    let client_name = created
        .client_name
        .clone()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "unknown".into());
    let profile = selection.and_then(vdisplay::find_hdr_profile_by_selection);
    if let Some(selection) = selection
        && profile.is_none()
    {
        warn!(
            "HDR profile: configured profile '{selection}' not found in '{}' for client '{client_name}'.",
            vdisplay::get_color_directory()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| r"C:\Windows\System32\spool\drivers\color".into())
        );
        return;
    }
    let work = HdrProfile {
        display_name: created.display_name.clone(),
        device_id: created.device_id.clone(),
        monitor_path: created.monitor_path.clone(),
        client_name,
        profile,
        is_virtual,
        allow_fallback: deferred_key.is_none(),
    };
    let monitor_path_ready = created
        .monitor_path
        .as_ref()
        .is_some_and(|path| !path.is_empty());
    if wait && monitor_path_ready {
        work.apply(stop);
        return;
    }
    if wait {
        // A new virtual target may have no monitor path until the display helper activates it,
        // which it can't before creation returns
        debug!(
            "HDR profile: deferring virtual display profile work until the pending monitor path becomes available."
        );
    }
    match deferred_key {
        Some(key) => {
            let parent = stop.clone();
            let started = DEFERRED_HDR_PROFILES.start(key, move |worker| {
                work.apply(&Stop::new(move || {
                    parent.is_stopped() || worker.is_stopped()
                }));
            });
            if !started {
                debug!(
                    "HDR profile: deferred recovery work was not started because shutdown is in progress."
                );
            }
        }
        None => drop(thread::spawn(move || work.apply(&Stop::default()))),
    }
}

/// Applies the selected HDR profile to a physical output, restored when the stream ends
pub fn apply_physical_hdr_profile(
    client_name: Option<&str>,
    hdr_profile: Option<&str>,
    device_id: Option<&str>,
) {
    let Some(_scope) = enter_mutation() else {
        return;
    };
    let Some(hdr_profile) = hdr_profile.filter(|profile| !profile.is_empty()) else {
        return;
    };
    let created = Created {
        device_id: device_id.filter(|id| !id.is_empty()).map(Into::into),
        client_name: client_name.filter(|name| !name.is_empty()).map(Into::into),
        ..Default::default()
    };
    apply_hdr_profile(
        &created,
        Some(hdr_profile),
        false,
        false,
        &Stop::default(),
        None,
    );
}

pub fn restore_physical_hdr_profiles() {
    let Some(_scope) = enter_mutation() else {
        return;
    };
    let entries = mem::take(&mut *PHYSICAL_PROFILES.lock().unwrap());
    if entries.is_empty() {
        return;
    }
    thread::spawn(move || {
        let Some(_scope) = wait_mutation(&Stop::default()) else {
            return;
        };
        let restore = || {
            for (monitor_path, previous) in &entries {
                if monitor_path.is_empty() {
                    continue;
                }
                let restored = match previous.as_deref().filter(|p| !p.is_empty()) {
                    Some(previous) => {
                        vdisplay::write_profile_association(
                            monitor_path,
                            get_file_name(previous),
                            false,
                        )
                        .0
                    }
                    None => {
                        let current = vdisplay::read_profile_association(monitor_path, false);
                        vdisplay::clear_profile_association(monitor_path, current.as_deref(), false)
                    }
                };
                if restored {
                    info!(
                        "HDR profile: restored physical display color profile association for '{monitor_path}'."
                    );
                } else {
                    warn!(
                        "HDR profile: failed to restore physical display color profile association for '{monitor_path}'."
                    );
                }
            }
        };
        if let Some(token) = get_user_token(true) {
            let _ = impersonate(&token, restore);
            return;
        }
        if get_session_id() == 0 {
            warn!("HDR profile: unable to restore physical display profiles (no user token).");
            return;
        }
        debug!(
            "HDR profile: no user token; restoring physical display profiles in current user context."
        );
        restore();
    });
}

fn open_dpi_settings(access: REG_SAM_FLAGS) -> Option<HKEY> {
    let mut root = HKEY::default();
    (unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!(r"Control Panel\Desktop\PerMonitorSettings"),
            None,
            KEY_ENUMERATE_SUB_KEYS | access,
            &mut root,
        )
    } == ERROR_SUCCESS)
        .then_some(root)
}

/// SudoVDA's monitors' per-monitor DPI keys
fn for_each_dpi_key(root: HKEY, mut visit: impl FnMut(PCWSTR) -> bool) {
    let mut name = [0u16; 256];
    for index in 0.. {
        let mut length = name.len() as u32;
        let status = unsafe {
            RegEnumKeyExW(
                root,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut length,
                None,
                None,
                None,
                None,
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status != ERROR_SUCCESS || length < 3 || name[..3] != b"SMK".map(u16::from) {
            continue;
        }
        if visit(PCWSTR(name.as_ptr())) {
            break;
        }
    }
}

fn read_dpi_value() -> Option<u32> {
    let root = open_dpi_settings(KEY_QUERY_VALUE)?;
    let mut result = None;
    for_each_dpi_key(root, |name| {
        let mut value = 0u32;
        let mut size = 4;
        let status = unsafe {
            RegGetValueW(
                root,
                name,
                w!("DpiValue"),
                RRF_RT_REG_DWORD,
                None,
                Some((&raw mut value).cast()),
                Some(&mut size),
            )
        };
        if status == ERROR_SUCCESS {
            result = Some(value);
        }
        result.is_some()
    });
    let _ = unsafe { RegCloseKey(root) };
    result
}

fn apply_dpi_value(value: u32) -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    let Some(root) = open_dpi_settings(KEY_SET_VALUE) else {
        return false;
    };
    let mut applied = false;
    for_each_dpi_key(root, |name| {
        let mut key = HKEY::default();
        if unsafe { RegOpenKeyExW(root, name, None, KEY_SET_VALUE, &mut key) } == ERROR_SUCCESS {
            let status = unsafe {
                RegSetValueExW(
                    key,
                    w!("DpiValue"),
                    None,
                    REG_DWORD,
                    Some(&value.to_ne_bytes()),
                )
            };
            let _ = unsafe { RegCloseKey(key) };
            applied |= status == ERROR_SUCCESS;
        }
        false
    });
    let _ = unsafe { RegCloseKey(root) };
    if applied {
        println!("[SUDOVDA] Applied cached virtual display DPI value: {value}");
    }
    applied
}

/// What a display is created for
pub struct Request {
    pub client_uid: Option<String>,
    pub client_name: Option<String>,
    pub hdr_profile: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// The refresh rate requested from the driver
    pub refresh_millihz: u32,
    pub guid: GUID,
    pub replace_existing: bool,
    pub preserve_peers: bool,
}

impl Request {
    fn get_client_name(&self) -> Option<String> {
        self.client_name.clone().filter(|name| !name.is_empty())
    }

    fn apply_hdr_profile(&self, created: &Created, stop: &Stop) {
        let key = stop.is_possible().then(|| format_guid(&self.guid));
        apply_hdr_profile(created, self.hdr_profile.as_deref(), true, true, stop, key);
    }

    fn remove(&self, stop: &Stop, warning: &str) {
        if !remove_with(self.guid, false, stop, true) {
            error!("{warning}");
        }
    }

    /// Reuses a display that already exists with this GUID if this process owns it
    fn reuse(&self, error_code: u32, stop: &Stop) -> Option<Created> {
        let guid_text = format_guid(&self.guid);
        if self.replace_existing && !stop.is_stopped() {
            if !is_tracked(self.guid) && !has_provenance(self.guid) {
                error!(
                    "Refusing to remove a colliding SudoVDA virtual display whose in-process ownership cannot be proven."
                );
                return None;
            }
            info!(
                "Virtual display create collided with existing state for guid={guid_text}; removing it before retry instead of reusing it."
            );
            self.remove(
                stop,
                "Failed to remove the in-process-owned colliding SudoVDA virtual display.",
            );
            return None;
        }
        if stop.is_stopped() {
            return None;
        }
        let tracked = is_tracked(self.guid);
        if !has_provenance(self.guid) {
            if !tracked {
                error!(
                    "Refusing to inspect, reuse, or remove a colliding SudoVDA virtual display whose in-process ownership cannot be proven."
                );
                return None;
            }
            warn!(
                "Removing a tracked SudoVDA virtual display whose render-adapter request provenance is missing."
            );
            self.remove(
                stop,
                "Failed to remove the tracked SudoVDA virtual display with missing provenance.",
            );
            return None;
        }
        let current = does_provenance_match(self.guid, "colliding SudoVDA virtual display");
        if !tracked || !current {
            info!(
                "Removing a colliding in-process-owned SudoVDA virtual display before retry (guid={guid_text}, fully_tracked={tracked}, current_request_provenance={current})."
            );
            self.remove(
                stop,
                "Failed to remove the incomplete or stale-provenance SudoVDA virtual display.",
            );
            return None;
        }
        let Some(device_id) = get_identity(self.guid).filter(|id| !id.is_empty()) else {
            error!(
                "Tracked SudoVDA virtual display is missing its exact GUID-bound device identity; removing it before retry."
            );
            self.remove(
                stop,
                "Failed to remove the SudoVDA virtual display with missing GUID-bound identity.",
            );
            return None;
        };
        debug!(
            "Waiting for exact owned SudoVDA device identity during reuse: device_id='{device_id}'."
        );
        let Some(mut created) = wait_for_exact_device(&device_id, self.width, self.height, stop)
        else {
            warn!(
                "Exact GUID-bound SudoVDA device identity was not active during reuse; removing it before retry."
            );
            self.remove(
                stop,
                "Failed to remove the inactive exact-identity SudoVDA virtual display.",
            );
            return None;
        };
        if !does_provenance_match(self.guid, "exact-identity SudoVDA virtual display reuse") {
            warn!(
                "SudoVDA render-adapter request provenance became stale during exact-identity reuse."
            );
            self.remove(
                stop,
                "Failed to remove the stale-provenance SudoVDA virtual display.",
            );
            return None;
        }
        if let Some(dpi) = read_dpi_value() {
            apply_dpi_value(dpi);
        }
        println!(
            "[SUDOVDA] Reusing existing virtual display (error={error_code}): {}",
            created.display_name.as_deref().unwrap_or_default()
        );
        info!(
            "Reused exact GUID-bound SudoVDA virtual display for guid={guid_text} device_id='{}'.",
            created.device_id.as_deref().unwrap_or_default()
        );
        created.client_name = self.get_client_name();
        created.reused_existing = true;
        self.apply_hdr_profile(&created, stop);
        (!stop.is_stopped()).then_some(created)
    }

    fn create_once(&self, stop: &Stop) -> Option<Created> {
        if stop.is_stopped() || !vdriver::is_sudovda_open() {
            return None;
        }
        let guid_text = format_guid(&self.guid);
        debug!(
            "createVirtualDisplay called: client_uid='{}' client_name='{}' hdr_profile='{}' width={} height={} fps={} guid={guid_text}",
            self.client_uid.as_deref().unwrap_or("(null)"),
            self.client_name.as_deref().unwrap_or("(null)"),
            self.hdr_profile.as_deref().unwrap_or("(null)"),
            self.width,
            self.height,
            self.fps
        );
        if !self.preserve_peers {
            for guid in get_owned_guids(Some(self.guid)) {
                if stop.is_stopped() {
                    return None;
                }
                remove_with(guid, true, stop, true);
            }
            if stop.is_stopped() {
                return None;
            }
            debug!("teardown_conflicting_virtual_displays completed for guid={guid_text}");
        } else {
            debug!("Preserving peer virtual displays while creating guid={guid_text}");
        }
        if !wait_teardown_cooldown(stop) || stop.is_stopped() {
            return None;
        }
        // Conflict removal may have reopened a stale handle; the render-adapter preference
        // belongs to the handle, so it's applied right before the create request
        if !(host().apply_render_adapter)(c"virtual display creation".as_ptr()) {
            return None;
        }
        let Some(request) = get_render_adapter() else {
            error!(
                "SudoVDA render-adapter request state is unavailable immediately before creation."
            );
            return None;
        };
        let mut added = AddedDisplay::default();
        debug!("Calling AddVirtualDisplay (driver handle present).");
        let (name, serial) = (
            self.client_name.as_deref().map(to_c_string),
            self.client_uid.as_deref().map(to_c_string),
        );
        let error_code = vdriver::add_sudovda_display(
            self.width,
            self.height,
            self.refresh_millihz,
            self.guid,
            name.as_deref(),
            serial.as_deref(),
            &mut added,
        );
        if error_code != 0 {
            warn!("AddVirtualDisplay failed: error={error_code} guid={guid_text}");
            return self.reuse(error_code, stop);
        }
        let rollback = || {
            if !remove_with(self.guid, false, stop, true) {
                warn!("Virtual display creation cleanup failed for guid={guid_text}.");
            }
        };
        if stop.is_stopped() {
            rollback();
            return None;
        }
        if get_render_adapter() != Some(request) || !record_provenance(self.guid, request) {
            error!("SudoVDA handle generation or render-adapter request changed during creation.");
            rollback();
            return None;
        }
        let Some(mut created) = wait_for_added_identity(&added, self.width, self.height, stop)
        else {
            if !stop.is_stopped() {
                println!(
                    "[SUDOVDA] Unable to prove the exact active identity of the new virtual display; reverting creation."
                );
            }
            rollback();
            return None;
        };
        if stop.is_stopped() {
            rollback();
            return None;
        }
        println!(
            "[SUDOVDA] Virtual display added successfully: {}",
            created.display_name.as_deref().unwrap_or_default()
        );
        println!(
            "[SUDOVDA] Configuration: W: {}, H: {}, FPS: {}",
            self.width, self.height, self.refresh_millihz
        );
        created.client_name = self.get_client_name();
        self.apply_hdr_profile(&created, stop);
        if stop.is_stopped() {
            rollback();
            return None;
        }
        Some(created)
    }

    fn apply_scale(&self, created: &mut Created, stop: &Stop) {
        let percent = (host().get_scale_percent)(self.width, self.height);
        if percent == 0 {
            return;
        }
        let has_identity = created.display_name.as_ref().is_some_and(|n| !n.is_empty())
            || created.device_id.as_ref().is_some_and(|id| !id.is_empty());
        if created.monitor_path.as_ref().is_none_or(|p| p.is_empty()) && has_identity {
            created.monitor_path = resolve_monitor_path(
                created.display_name.as_deref(),
                created.device_id.as_deref(),
                5,
                Duration::from_millis(100),
                None,
                stop,
            );
        }
        if stop.is_stopped() {
            return;
        }
        match &created.monitor_path {
            path if path.as_ref().is_none_or(|p| p.is_empty()) && !has_identity => warn!(
                "Virtual display scale: virtual target identity was unavailable; Windows scale was not applied."
            ),
            Some(path) => {
                let result =
                    vdisplay::set_scale_percent(&path.encode_utf16().collect::<Vec<_>>(), percent);
                if result.applied {
                    info!(
                        "Virtual display scale: requested {}%, recommended {}%, previous {}%, current {}%.",
                        result.requested_percent,
                        result.recommended_percent,
                        result.previous_percent,
                        result.current_percent
                    );
                } else {
                    warn!(
                        "Virtual display scale: unable to apply {}% (status={}, target_found={}, queried={}).",
                        result.requested_percent,
                        result.status,
                        result.target_found,
                        result.queried
                    );
                }
            }
            None => warn!(
                "Virtual display scale: monitor device path was unavailable; Windows scale was not applied."
            ),
        }
    }

    /// Reopens the driver after recovering it; false when it can't be
    fn recover_driver(&self, allow_reinstall: bool, stop: &Stop, failure: &str) -> bool {
        close();
        if !ensure_ready_with(true, stop, allow_reinstall) {
            warn!("{failure}");
            return false;
        }
        if open_with_status(stop, allow_reinstall, true) != STATUS_OK {
            warn!("Failed to re-open SudoVDA driver after recovery.");
            return false;
        }
        true
    }

    fn create_with(&self, allow_reinstall: bool, stop: &Stop) -> Option<Created> {
        let _scope = enter_mutation()?;
        let _operation = OPERATION.lock();
        if stop.is_stopped() {
            return None;
        }
        let remove_unless_reused = |created: &Created| {
            if !created.reused_existing {
                remove_with(self.guid, false, stop, true);
            }
        };
        for attempt in 1..=CREATION_ATTEMPTS {
            if stop.is_stopped() {
                return None;
            }
            if !vdriver::is_sudovda_open()
                && open_with_status(stop, allow_reinstall, true) != STATUS_OK
            {
                warn!("Unable to open SudoVDA driver handle for virtual display creation.");
                return None;
            }
            let Some(mut created) = self.create_once(stop) else {
                if stop.is_stopped() {
                    return None;
                }
                warn!("Virtual display creation attempt {attempt}/{CREATION_ATTEMPTS} failed.");
                if self.preserve_peers {
                    warn!(
                        "Peer-preserving virtual display creation failed closed without restarting the adapter."
                    );
                    return None;
                }
                if attempt == CREATION_ATTEMPTS {
                    error!(
                        "Virtual display could not be created after {CREATION_ATTEMPTS} attempts."
                    );
                    return None;
                }
                if !self.recover_driver(
                    allow_reinstall,
                    stop,
                    "Driver recovery failed after virtual display creation failure.",
                ) {
                    return None;
                }
                info!(
                    "Retrying SudoVDA virtual display initialization (attempt {}/{CREATION_ATTEMPTS}).",
                    attempt + 1
                );
                continue;
            };
            if confirm_persistence(&created, stop) {
                if !stop.is_stopped() {
                    self.apply_scale(&mut created, stop);
                }
                if stop.is_stopped() {
                    remove_unless_reused(&created);
                    return None;
                }
                (host().save_guid)(to_c_string(&format_guid(&self.guid)).as_ptr());
                if !track_created(self.guid, &created) {
                    error!(
                        "SudoVDA virtual display survived creation but its render-adapter request provenance could not be validated."
                    );
                    remove_with(self.guid, false, stop, true);
                    return None;
                }
                return Some(created);
            }
            if stop.is_stopped() {
                remove_unless_reused(&created);
                return None;
            }
            warn!(
                "Virtual display '{}' vanished after creation attempt {attempt}/{CREATION_ATTEMPTS}; recovering driver.",
                created.display_name.as_deref().unwrap_or("(pending)")
            );
            if attempt == CREATION_ATTEMPTS {
                break;
            }
            if !self.recover_driver(
                allow_reinstall,
                stop,
                "Driver recovery failed after virtual display vanished.",
            ) {
                return None;
            }
            info!(
                "Retrying SudoVDA virtual display initialization (attempt {}/{CREATION_ATTEMPTS}).",
                attempt + 1
            );
        }
        error!("Virtual display could not be stabilized after {CREATION_ATTEMPTS} attempts.");
        None
    }

    pub fn create(&self) -> Option<Created> {
        let _scope = enter_mutation()?;
        self.create_with(true, &Stop::default())
    }
}

fn abort_recovery_monitor(guid: GUID) {
    // Not joined: a caller may be about to take the operation lock the monitor waits for
    let key = format_guid(&guid);
    RECOVERY_MONITORS.request_stop(&key);
    DEFERRED_HDR_PROFILES.request_stop(&key);
}

pub fn cancel_all_recovery_monitors() {
    RECOVERY_MONITORS.request_stop_all();
    DEFERRED_HDR_PROFILES.request_stop_all();
}

pub fn cancel_recovery_monitor(guid: GUID) {
    abort_recovery_monitor(guid);
}

pub fn request_recovery_shutdown() {
    RECOVERY_MONITORS.request_shutdown();
    WATCHDOG_FAILURE_CALLBACKS.request_shutdown();
    DEFERRED_HDR_PROFILES.request_shutdown();
}

pub fn join_recovery_monitors() {
    RECOVERY_MONITORS.join_all();
    WATCHDOG_FAILURE_CALLBACKS.join_all();
    DEFERRED_HDR_PROFILES.join_all();
}

fn remove_with(guid: GUID, cancel_monitor: bool, stop: &Stop, allow_recovery: bool) -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    // A recovery rollback completes even after its monitor stopped: reopening a stale handle
    // solely to remove the display prevents an orphan
    let reopen_stop = if cancel_monitor {
        stop.clone()
    } else {
        Stop::default()
    };
    // The monitor may have completed already, so its stop doesn't end this work
    DEFERRED_HDR_PROFILES.request_stop(&format_guid(&guid));
    if cancel_monitor && stop.is_stopped() {
        return false;
    }
    if cancel_monitor {
        abort_recovery_monitor(guid);
    }
    let _operation = OPERATION.lock();
    // Only this GUID's published identity: another display would make cleanup wait on an
    // unrelated target
    let cached_name = get_identity(guid)
        .filter(|id| !id.is_empty())
        .and_then(|id| {
            vdisplay::enumerate_devices()
                .into_iter()
                .find(|device| {
                    device.device_id.eq_ignore_ascii_case(&id) && !device.display_name.is_empty()
                })
                .map(|device| device.display_name)
        });
    let initially_closed = !vdriver::is_sudovda_open();
    let allow_reinstall = allow_recovery && !stop.is_possible();
    let mut opened = false;
    let reopen = |opened: &mut bool| {
        let ok = open_with_status(&reopen_stop, allow_reinstall, allow_recovery) == STATUS_OK;
        *opened |= ok;
        ok
    };
    if !vdriver::is_sudovda_open()
        && ((cancel_monitor && stop.is_stopped()) || !reopen(&mut opened))
    {
        println!("[SUDOVDA] Failed to open driver while removing virtual display.");
        return false;
    }
    let remove = || {
        let error_code = vdriver::remove_sudovda_display(guid);
        if [
            ERROR_SUCCESS.0,
            ERROR_FILE_NOT_FOUND.0,
            ERROR_INVALID_PARAMETER.0,
        ]
        .contains(&error_code)
        {
            track_removed(guid);
            note_teardown();
        }
        error_code
    };
    let mut error_code = remove();
    if error_code != 0 && !initially_closed && error_code == ERROR_INVALID_HANDLE.0 {
        println!(
            "[SUDOVDA] Driver handle became invalid while removing virtual display; retrying."
        );
        close();
        error_code = if (!cancel_monitor || !stop.is_stopped()) && reopen(&mut opened) {
            remove()
        } else {
            ERROR_INVALID_HANDLE.0
        };
    }
    if opened && initially_closed {
        close();
    }
    if error_code != 0 {
        println!("[SUDOVDA] Failed to remove virtual display (error={error_code}).");
        return false;
    }
    println!("[SUDOVDA] Virtual display removed successfully.");
    if let Some(name) = cached_name {
        if wait_for_teardown(&name, Duration::from_secs(2), stop) {
            debug!("Virtual display '{name}' removed from enumeration after teardown.");
        } else if stop.is_stopped() {
            debug!("Virtual display teardown wait cancelled for '{name}'.");
        } else {
            warn!("Virtual display '{name}' still reported by Windows after teardown wait.");
        }
    }
    true
}

pub fn remove(guid: GUID) -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    remove_with(guid, true, &Stop::default(), true)
}

pub fn remove_all() -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    cancel_all_recovery_monitors();
    let _operation = OPERATION.lock();
    let guids = get_owned_guids(None);
    if guids.is_empty() {
        debug!("No active or transactionally owned virtual displays to remove.");
        return true;
    }
    let mut all_removed = true;
    for guid in guids {
        if vdisplay::is_protected(guid) {
            debug!(
                "Keeping protected virtual display with GUID {}",
                format_guid(&guid)
            );
            continue;
        }
        debug!("Removing virtual display with GUID {}", format_guid(&guid));
        all_removed &= remove(guid);
    }
    if all_removed {
        info!("Virtual display devices have been removed successfully.");
    } else {
        warn!("Virtual display devices failed to be removed.");
    }
    all_removed
}

/// Tracked displays with their exact device IDs
pub fn get_cleanup_targets() -> Vec<(GUID, String)> {
    let operation = OPERATION.lock();
    let tracked = TRACKED.lock().unwrap().clone();
    let owned = operation.borrow();
    tracked
        .into_iter()
        .filter_map(|guid| {
            owned
                .identities
                .get(&guid.to_u128())
                .filter(|id| !id.is_empty())
                .map(|id| (guid, id.clone()))
        })
        .collect()
}

pub fn does_cleanup_target_match(guid: GUID, device_id: &str) -> bool {
    if device_id.is_empty() {
        return false;
    }
    let _operation = OPERATION.lock();
    is_tracked(guid) && get_identity(guid).is_some_and(|id| id.eq_ignore_ascii_case(device_id))
}

pub fn remove_cleanup_target(guid: GUID, device_id: &str) -> bool {
    if device_id.is_empty() {
        return false;
    }
    let _operation = OPERATION.lock();
    does_cleanup_target_match(guid, device_id) && remove_with(guid, true, &Stop::default(), false)
}

pub fn resolve_device_id(display_name: &str) -> Option<String> {
    if display_name.is_empty() {
        return resolve_any_device_id();
    }
    let target = normalize_display_name(display_name);
    if target.is_empty() {
        return None;
    }
    enumerate_sudovda()
        .filter(|device| !device.device_id.is_empty())
        .find(|device| {
            normalize_display_name(&device.device_id) == target || matches_name(device, &target)
        })
        .map(|device| device.device_id)
}

/// An active match, else the first one
fn find_preferring_active(devices: impl Iterator<Item = Device>) -> Option<String> {
    let mut any = None;
    for device in devices.filter(|device| !device.device_id.is_empty()) {
        if is_usable(&device) {
            return Some(device.device_id);
        }
        any.get_or_insert(device.device_id);
    }
    any
}

pub fn resolve_device_id_for_client(client_name: &str) -> Option<String> {
    if client_name.is_empty() {
        return None;
    }
    find_preferring_active(enumerate_sudovda().filter(|device| {
        !device.friendly_name.is_empty() && device.friendly_name.eq_ignore_ascii_case(client_name)
    }))
}

pub fn resolve_any_device_id() -> Option<String> {
    find_preferring_active(enumerate_sudovda())
}

pub fn resolve_active_device_id(
    preferred_output: &str,
    client_name: &str,
    allow_any: bool,
) -> Option<String> {
    debug!(
        "Resolving active virtual display device_id from preferred_output='{preferred_output}' client_name='{client_name}'."
    );
    let is_selection = [
        "sunshine:virtual_display",
        "sunshine:sudovda_virtual_display",
    ]
    .iter()
    .any(|selection| preferred_output.eq_ignore_ascii_case(selection));
    let normalize = |s: &str| Some(normalize_display_name(s)).filter(|s| !s.is_empty());
    let output = (!preferred_output.is_empty() && !is_selection)
        .then(|| normalize(preferred_output))
        .flatten();
    let client = (!client_name.is_empty())
        .then(|| normalize(client_name))
        .flatten();
    let (mut output_match, mut client_match, mut active_any, mut any) = (None, None, None, None);
    for device in enumerate_sudovda().filter(|device| !device.device_id.is_empty()) {
        let usable = is_usable(&device);
        any.get_or_insert(device.device_id.clone());
        if usable {
            active_any.get_or_insert(device.device_id.clone());
        }
        let display_name = Some(&device.display_name)
            .filter(|n| !n.is_empty())
            .map(|n| normalize_display_name(n));
        let friendly_name = Some(&device.friendly_name)
            .filter(|n| !n.is_empty())
            .map(|n| normalize_display_name(n));
        let matches_output = output.as_ref().is_some_and(|output| {
            device.device_id.eq_ignore_ascii_case(preferred_output)
                || display_name.as_ref() == Some(output)
                || friendly_name.as_ref() == Some(output)
        });
        if matches_output {
            if usable {
                debug!(
                    "Resolved active virtual display by preferred output: device_id='{}'.",
                    device.device_id
                );
                return Some(device.device_id);
            }
            output_match.get_or_insert(device.device_id.clone());
        }
        if client.is_some() && friendly_name == client {
            if usable {
                debug!(
                    "Resolved active virtual display by client name: device_id='{}'.",
                    device.device_id
                );
                return Some(device.device_id);
            }
            client_match.get_or_insert(device.device_id.clone());
        }
    }
    if let Some(id) = output_match {
        debug!("Resolved inactive virtual display fallback by preferred output: device_id='{id}'.");
        return Some(id);
    }
    if let Some(id) = client_match {
        debug!("Resolved inactive virtual display fallback by client name: device_id='{id}'.");
        return Some(id);
    }
    if !allow_any {
        debug!("No exact virtual display match found and generic fallback is disabled.");
        return None;
    }
    if let Some(id) = active_any {
        debug!("Resolved active virtual display fallback: device_id='{id}'.");
        return Some(id);
    }
    if let Some(id) = any {
        debug!("Resolved inactive virtual display fallback: device_id='{id}'.");
        return Some(id);
    }
    debug!(
        "No virtual display device_id could be resolved for preferred_output='{preferred_output}' client_name='{client_name}'."
    );
    None
}

/// The active display this process created for the stable ID's GUID
pub fn resolve_stable_device_id(guid: GUID, stable_id: &str) -> Option<String> {
    let owned = {
        let _operation = OPERATION.lock();
        get_identity(guid)
    };
    let Some(owned) = owned else {
        debug!("No proven SudoVDA device identity is recorded for stable_id='{stable_id}'.");
        return None;
    };
    let found = enumerate_sudovda().find(|device| {
        !device.device_id.is_empty()
            && is_usable(device)
            && device.device_id.eq_ignore_ascii_case(&owned)
    });
    match found {
        Some(device) => {
            debug!(
                "Resolved active SudoVDA virtual display by proven stable GUID identity: device_id='{}'.",
                device.device_id
            );
            Some(device.device_id)
        }
        None => {
            debug!("Proven SudoVDA identity for stable_id='{stable_id}' is not currently active.");
            None
        }
    }
}

/// None when the identifier matches no display, or only ones without the identity proving
/// they're physical
pub fn classify_output(output: &str) -> Option<bool> {
    if output.is_empty() {
        return None;
    }
    let mut matched = false;
    for device in vdisplay::enumerate_devices() {
        let same_id = !device.device_id.is_empty() && device.device_id.eq_ignore_ascii_case(output);
        let same_name =
            !device.display_name.is_empty() && device.display_name.eq_ignore_ascii_case(output);
        if !same_id && !same_name {
            continue;
        }
        matched = true;
        if is_sudovda_device(&device) {
            return Some(true);
        }
        if device.monitor_path.is_empty()
            || device.friendly_name.is_empty()
            || device.edid_manufacturer.is_none()
        {
            return None;
        }
    }
    matched.then_some(false)
}

pub struct DisplayInfo {
    pub device_name: String,
    pub friendly_name: String,
    pub is_active: bool,
    pub width: i32,
    pub height: i32,
}

pub fn enumerate_displays() -> Vec<DisplayInfo> {
    if !is_installed() {
        return Vec::new();
    }
    enumerate_sudovda()
        .map(|device| {
            let device_name = if !device.display_name.is_empty() {
                device.display_name.clone()
            } else if device.device_id.is_empty() {
                device.friendly_name.clone()
            } else {
                device.device_id.clone()
            };
            let (width, height) = device
                .resolution
                .filter(|&(w, h)| w > 0 && h > 0)
                .map_or((0, 0), |(w, h)| (w as i32, h as i32));
            DisplayInfo {
                friendly_name: Some(device.friendly_name.clone())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| device_name.clone()),
                device_name,
                // A blank GDI name is no capture target even with mode information
                is_active: !device.display_name.is_empty(),
                width,
                height,
            }
        })
        .collect()
}

/// The GDI names of the active displays that aren't SudoVDA's
pub fn get_physical_display_names() -> Vec<String> {
    let devices = vdisplay::enumerate_devices();
    debug!("Enumerated devices count: {}", devices.len());
    devices
        .into_iter()
        .filter(|device| !is_sudovda_device(device))
        .filter_map(|device| {
            let active = !device.display_name.is_empty();
            debug!(
                "Physical device: {}, is_active: {active}",
                device.display_name
            );
            active.then_some(device.display_name)
        })
        .collect()
}

/// A recovery monitor's parameters; the callbacks are C++'s
#[repr(C)]
pub struct RawRecovery {
    guid: *const GUID,
    width: u32,
    height: u32,
    fps: u32,
    refresh_millihz: u32,
    client_uid: *const c_char,
    client_name: *const c_char,
    hdr_profile: *const c_char,
    display_name: *const c_char,
    device_id: *const c_char,
    monitor_path: *const c_char,
    max_attempts: u32,
    context: *mut c_void,
    should_abort: unsafe extern "C" fn(context: *mut c_void) -> bool,
    /// Publishes the recreation; false if it threw. The rollback undoes the publication
    on_success: unsafe extern "C" fn(
        context: *mut c_void,
        display: *const RawDisplay,
        cancel: Cancel,
        target: *const c_char,
        rollback: *mut *mut c_void,
    ) -> bool,
    /// Runs the rollback if asked, then releases it
    finish_rollback: unsafe extern "C" fn(rollback: *mut c_void, run: bool, target: *const c_char),
    release: unsafe extern "C" fn(context: *mut c_void),
}

struct RecoveryCallbacks {
    context: *mut c_void,
    should_abort: unsafe extern "C" fn(context: *mut c_void) -> bool,
    on_success: unsafe extern "C" fn(
        *mut c_void,
        *const RawDisplay,
        Cancel,
        *const c_char,
        *mut *mut c_void,
    ) -> bool,
    finish_rollback: unsafe extern "C" fn(*mut c_void, bool, *const c_char),
    release: unsafe extern "C" fn(*mut c_void),
}

// The C++ side builds callbacks that may run on any thread
unsafe impl Send for RecoveryCallbacks {}

impl Drop for RecoveryCallbacks {
    fn drop(&mut self) {
        unsafe { (self.release)(self.context) };
    }
}

fn to_option(s: *const c_char) -> Option<String> {
    (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned())
}

#[derive(Default, Clone)]
struct RecoveryTarget {
    display_name: Option<String>,
    device_id: Option<String>,
    monitor_path: Option<String>,
}

impl RecoveryTarget {
    fn normalize(value: &Option<String>) -> Option<String> {
        value
            .as_ref()
            .filter(|value| !value.is_empty())
            .map(|value| normalize_display_name(value))
    }

    fn describe(&self, guid: &GUID) -> String {
        let mut parts = Vec::new();
        if let Some(id) = self.device_id.as_ref().filter(|id| !id.is_empty()) {
            parts.push(format!("device_id='{id}'"));
        }
        if let Some(path) = self.monitor_path.as_ref().filter(|path| !path.is_empty()) {
            parts.push(format!("monitor_device_path='{path}'"));
        }
        if let Some(name) = self.display_name.as_ref().filter(|name| !name.is_empty()) {
            parts.push(format!("display_name='{name}'"));
        }
        if parts.is_empty() {
            return format!("guid={}", format_guid(guid));
        }
        parts.join(" ")
    }
}

enum Presence {
    Missing,
    Inactive,
    Active,
    Unknown,
}

struct Recovery {
    request: Request,
    max_attempts: u32,
    target: RecoveryTarget,
    callbacks: RecoveryCallbacks,
}

impl Recovery {
    fn should_abort(&self, stop: &Stop) -> bool {
        stop.is_stopped() || unsafe { (self.callbacks.should_abort)(self.callbacks.context) }
    }

    fn describe(&self) -> String {
        self.target.describe(&self.request.guid)
    }

    fn get_presence(&self, target: &mut RecoveryTarget) -> Presence {
        let devices = vdisplay::enumerate_devices();
        // An empty list happens during topology churn: unknown, not missing
        if devices.is_empty() {
            return Presence::Unknown;
        }
        let client_name = self.request.client_name.as_deref().unwrap_or_default();
        let mut inactive = false;
        for device in devices.into_iter().filter(is_sudovda_device) {
            let normalized_path = RecoveryTarget::normalize(&target.monitor_path);
            let normalized_name = RecoveryTarget::normalize(&target.display_name);
            let by_client = !client_name.is_empty()
                && !device.friendly_name.is_empty()
                && device.friendly_name.eq_ignore_ascii_case(client_name);
            let matches = by_client
                || normalized_path.as_ref().is_some_and(|path| {
                    !device.monitor_path.is_empty()
                        && normalize_display_name(&device.monitor_path) == *path
                })
                || target.device_id.as_ref().is_some_and(|id| {
                    !id.is_empty()
                        && !device.device_id.is_empty()
                        && device.device_id.eq_ignore_ascii_case(id)
                })
                || normalized_name
                    .as_ref()
                    .is_some_and(|name| matches_name(&device, name));
            if !matches {
                continue;
            }
            if by_client {
                let adopt = |current: &Option<String>, found: &str| {
                    if found.is_empty() {
                        current.clone()
                    } else {
                        Some(found.to_owned())
                    }
                };
                let adopted = RecoveryTarget {
                    display_name: adopt(&target.display_name, &device.display_name),
                    device_id: adopt(&target.device_id, &device.device_id),
                    monitor_path: adopt(&target.monitor_path, &device.monitor_path),
                };
                if adopted.display_name != target.display_name
                    || adopted.device_id != target.device_id
                    || adopted.monitor_path != target.monitor_path
                {
                    let before = target.describe(&self.request.guid);
                    *target = adopted;
                    debug!(
                        "Virtual display recovery monitor adopted updated identifiers via client_name '{client_name}': {before} -> {}",
                        target.describe(&self.request.guid)
                    );
                }
            }
            if !device.display_name.is_empty() {
                return Presence::Active;
            }
            inactive = true;
        }
        if inactive {
            Presence::Inactive
        } else {
            Presence::Missing
        }
    }

    fn lock_operation(
        &self,
        stop: &Stop,
    ) -> Option<parking_lot::ReentrantMutexGuard<'static, RefCell<Owned>>> {
        loop {
            if let Some(guard) = OPERATION.try_lock() {
                if self.should_abort(stop) {
                    return None;
                }
                return Some(guard);
            }
            if self.should_abort(stop) || stop.wait(Duration::from_millis(25)) {
                return None;
            }
        }
    }

    fn recover(&mut self, stop: &Stop) -> bool {
        if stop.is_stopped() {
            return false;
        }
        let Some(_operation) = self.lock_operation(stop) else {
            return false;
        };
        (host().set_driver_status)(STATUS_UNKNOWN, SELECTION_UNKNOWN);
        if !ensure_ready_with(false, stop, false) {
            warn!(
                "Virtual display recovery: driver not ready for {}",
                self.describe()
            );
            return false;
        }
        if self.should_abort(stop) {
            return false;
        }
        open_with_status(stop, false, true);
        let status = (host().get_driver_status)();
        if status != STATUS_OK {
            warn!(
                "Virtual display recovery: failed to reopen driver (status={status}) for {}",
                self.describe()
            );
            return false;
        }
        if self.should_abort(stop) {
            return false;
        }
        // The old watchdog still feeds a duplicate of the stale handle
        let failed = WATCHDOG_FAILED.lock().unwrap().clone();
        if let Some(failed) = failed
            && !start_watchdog_with(failed, stop)
        {
            warn!(
                "Virtual display recovery: failed to restart watchdog ping thread for {}",
                self.describe()
            );
        }
        if self.should_abort(stop) {
            return false;
        }
        vdriver::set_sudovda_feeding(true);
        let Some(created) = self.request.create_with(false, stop) else {
            warn!(
                "Virtual display recovery: createVirtualDisplay failed for {}",
                self.describe()
            );
            return false;
        };
        let remove_recreated = |target: &str| {
            debug!("Virtual display recovery cleaning up a recreated display for {target}");
            if !remove_with(self.request.guid, false, stop, true) {
                warn!(
                    "Virtual display recovery could not remove the cancelled recreation for {target}"
                );
            }
        };
        self.target = RecoveryTarget {
            display_name: created.display_name.clone(),
            device_id: created.device_id.clone(),
            monitor_path: created.monitor_path.clone(),
        };
        let target = self.describe();
        if self.should_abort(stop) {
            debug!("Virtual display recovery aborted after recreation for {target}");
            remove_recreated(&target);
            return false;
        }
        let target_c = to_c_string(&target);
        let mut rollback = ptr::null_mut();
        let published = created.with_raw(|raw| unsafe {
            (self.callbacks.on_success)(
                self.callbacks.context,
                raw,
                Cancel::of(stop),
                target_c.as_ptr(),
                &mut rollback,
            )
        });
        if !published {
            remove_recreated(&target);
            return false;
        }
        let aborted = self.should_abort(stop);
        if aborted {
            debug!("Virtual display recovery aborted after callback for {target}");
        }
        unsafe { (self.callbacks.finish_rollback)(rollback, aborted, target_c.as_ptr()) };
        if aborted {
            remove_recreated(&target);
        }
        !aborted
    }

    fn run(mut self, stop: Stop) {
        let mut attempts = 0;
        let mut backoff_cycles = 0;
        let mut observed_active = true;
        let mut active_since = Some(Instant::now());
        let mut inactive_since: Option<Instant> = None;
        let mut missing_since: Option<Instant> = None;
        let mut cooldown_until = Instant::now();
        loop {
            if self.should_abort(&stop) {
                debug!(
                    "Virtual display recovery monitor aborted for {}",
                    self.describe()
                );
                return;
            }
            let now = Instant::now();
            let mut target = mem::take(&mut self.target);
            let presence = self.get_presence(&mut target);
            self.target = target;
            let (issue_since, grace, label) = match presence {
                Presence::Unknown => {
                    if stop.wait(RECOVERY_CHECK_INTERVAL) {
                        return;
                    }
                    continue;
                }
                Presence::Active => {
                    observed_active = true;
                    backoff_cycles = 0;
                    missing_since = None;
                    inactive_since = None;
                    match active_since {
                        None => active_since = Some(now),
                        Some(since) if now - since >= RECOVERY_STABLE_REQUIREMENT => attempts = 0,
                        Some(_) => {}
                    }
                    if stop.wait(RECOVERY_CHECK_INTERVAL) {
                        return;
                    }
                    continue;
                }
                Presence::Missing => {
                    active_since = None;
                    // A grace window after recovery lets the display and helper APPLY settle
                    if now < cooldown_until {
                        missing_since = None;
                        if stop.wait(RECOVERY_CHECK_INTERVAL) {
                            return;
                        }
                        continue;
                    }
                    inactive_since = None;
                    (&mut missing_since, RECOVERY_MISSING_GRACE, "missing")
                }
                Presence::Inactive => {
                    active_since = None;
                    if now < cooldown_until {
                        inactive_since = None;
                        if stop.wait(RECOVERY_CHECK_INTERVAL) {
                            return;
                        }
                        continue;
                    }
                    missing_since = None;
                    let grace = if observed_active {
                        RECOVERY_INACTIVE_GRACE
                    } else {
                        RECOVERY_NO_ACTIVE_GRACE
                    };
                    (&mut inactive_since, grace, "inactive")
                }
            };
            let Some(since) = *issue_since else {
                *issue_since = Some(now);
                if stop.wait(RECOVERY_CHECK_INTERVAL) {
                    return;
                }
                continue;
            };
            let issue_for = now - since;
            if issue_for < grace {
                if stop.wait(RECOVERY_CHECK_INTERVAL) {
                    return;
                }
                continue;
            }
            if attempts >= self.max_attempts {
                if backoff_cycles >= RECOVERY_MAX_BACKOFF_CYCLES {
                    warn!(
                        "Virtual display recovery monitor exhausted retry backoffs for {}; disabling automatic recovery.",
                        self.describe()
                    );
                    return;
                }
                let backoff = (RECOVERY_MAX_ATTEMPTS_BACKOFF * (1 << backoff_cycles.min(4)))
                    .min(RECOVERY_MAX_BACKOFF);
                backoff_cycles += 1;
                warn!(
                    "Virtual display recovery monitor reached max attempts for {}; backing off for {}ms.",
                    self.describe(),
                    backoff.as_millis()
                );
                attempts = 0;
                cooldown_until = Instant::now() + backoff;
                inactive_since = None;
                missing_since = None;
                if stop.wait(backoff) {
                    return;
                }
                continue;
            }
            attempts += 1;
            warn!(
                "Virtual display recovery monitor detected disappearance for {} (attempt {attempts}/{}, {label}_for={}ms).",
                self.describe(),
                self.max_attempts,
                issue_for.as_millis()
            );
            if self.should_abort(&stop) {
                debug!(
                    "Virtual display recovery monitor aborted for {}",
                    self.describe()
                );
                return;
            }
            let recovered = self.recover(&stop);
            inactive_since = None;
            missing_since = None;
            active_since = None;
            if recovered {
                observed_active = false;
                cooldown_until = Instant::now() + RECOVERY_POST_SUCCESS_GRACE;
            } else {
                cooldown_until = Instant::now() + RECOVERY_RETRY_DELAY;
            }
            if stop.wait(RECOVERY_RETRY_DELAY) {
                return;
            }
        }
    }
}

/// Recreates the display when it disappears; only armed when it's active now
pub fn schedule_recovery_monitor(raw: &RawRecovery) {
    let recovery = Recovery {
        request: Request {
            client_uid: to_option(raw.client_uid),
            client_name: to_option(raw.client_name),
            hdr_profile: to_option(raw.hdr_profile),
            width: raw.width,
            height: raw.height,
            fps: raw.fps,
            refresh_millihz: raw.refresh_millihz,
            guid: unsafe { *raw.guid },
            replace_existing: true,
            preserve_peers: false,
        },
        max_attempts: raw.max_attempts,
        target: RecoveryTarget {
            display_name: to_option(raw.display_name),
            device_id: to_option(raw.device_id),
            monitor_path: to_option(raw.monitor_path),
        },
        callbacks: RecoveryCallbacks {
            context: raw.context,
            should_abort: raw.should_abort,
            on_success: raw.on_success,
            finish_rollback: raw.finish_rollback,
            release: raw.release,
        },
    };
    if recovery.max_attempts == 0 {
        return;
    }
    if RECOVERY_MONITORS.is_shutdown() {
        debug!("Virtual display recovery monitor skipped during process shutdown.");
        return;
    }
    let has = |value: &Option<String>| value.as_ref().is_some_and(|value| !value.is_empty());
    if !has(&recovery.target.device_id)
        && !has(&recovery.target.display_name)
        && !has(&recovery.request.client_name)
    {
        debug!("Virtual display recovery monitor skipped: no identifiers available.");
        return;
    }
    if recovery.should_abort(&Stop::default()) {
        debug!(
            "Virtual display recovery monitor skipped for {}: already aborted before scheduling.",
            recovery.describe()
        );
        return;
    }
    let presence = recovery.get_presence(&mut recovery.target.clone());
    if !matches!(presence, Presence::Active) {
        let name = match presence {
            Presence::Missing => "missing",
            Presence::Inactive => "inactive",
            _ => "unknown",
        };
        info!(
            "Virtual display recovery monitor not armed for {}: display was not confirmed active at schedule time (presence={name}).",
            recovery.describe()
        );
        return;
    }
    debug!(
        "Virtual display recovery monitor scheduled for {} (max_attempts={}).",
        recovery.describe(),
        recovery.max_attempts
    );
    let key = format_guid(&recovery.request.guid);
    if !RECOVERY_MONITORS.start(key.clone(), move |stop| recovery.run(stop)) {
        warn!("Virtual display recovery monitor could not be started for {key}.");
    }
}
