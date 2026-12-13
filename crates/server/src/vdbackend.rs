//! What both virtual display drivers' backends share: creation results, worker registries,
//! recovery callbacks and lookups of their displays

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{mem, ptr};

use log::debug;
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO, GetDisplayConfigBufferSizes,
    QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::{ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
use windows::Win32::Graphics::Gdi::DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_ENUMERATE_SUB_KEYS, REG_SAM_FLAGS, RegEnumKeyExW, RegOpenKeyExW,
};
use windows::core::{GUID, PCWSTR, PWSTR, w};

use crate::vdisplay::{
    self, Device, get_source_name, get_target_name, is_active, normalize_display_name, query_paths,
    to_utf8,
};
use crate::vdriver::{Cancel, Stop};
use crate::win::{get_user_token, impersonate};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Driver {
    Sunshine,
    Sudovda,
}

impl Driver {
    pub fn of(sunshine: bool) -> Self {
        if sunshine {
            Self::Sunshine
        } else {
            Self::Sudovda
        }
    }

    pub fn owns(self, device: &Device) -> bool {
        match self {
            Self::Sunshine => is_sunshine_identity(
                &device.monitor_path,
                &device.friendly_name,
                device.edid.as_ref(),
            ),
            Self::Sudovda => {
                let path = device.monitor_path.to_ascii_uppercase();
                (!path.is_empty() && (path.contains("SUDOVDA") || path.contains("SUDOMAKER")))
                    || device
                        .friendly_name
                        .eq_ignore_ascii_case("SudoMaker Virtual Display Adapter")
                    || device
                        .edid
                        .as_ref()
                        .is_some_and(|edid| edid.manufacturer.eq_ignore_ascii_case("SMK"))
            }
        }
    }

    pub fn enumerate(self) -> impl Iterator<Item = Device> {
        vdisplay::enumerate_devices()
            .into_iter()
            .filter(move |device| self.owns(device))
    }
}

/// Our driver's monitors: its device path, its adapter's name or its synthetic EDIDs (SDD4xxx
/// for permanent displays, SDD5xxx for temporary ones)
pub fn is_sunshine_identity(
    path: &str,
    friendly_name: &str,
    edid: Option<&vdisplay::Edid>,
) -> bool {
    let path = path.to_ascii_lowercase();
    path.contains("sunshinevirtualdisplay")
        || path.contains("sunshine virtual display")
        || friendly_name.eq_ignore_ascii_case("Sunshine Virtual Display Driver")
        || edid.is_some_and(|edid| {
            edid.manufacturer.eq_ignore_ascii_case("SDD")
                && matches!(edid.product_code >> 12, 4 | 5)
        })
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

impl Callback {
    pub fn call(&self) {
        unsafe { (self.call)(self.context) };
    }
}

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
    confirmed_active: bool,
    /// -1 when direct HDR handling didn't confirm the state
    hdr_enabled: i8,
    /// How long ago it was observed active; -1 when it wasn't
    ready_age_ns: i64,
}

#[derive(Clone, Default)]
pub struct Created {
    pub display_name: Option<String>,
    pub device_id: Option<String>,
    pub client_name: Option<String>,
    pub monitor_path: Option<String>,
    pub reused_existing: bool,
    pub confirmed_active: bool,
    pub hdr_enabled: Option<bool>,
    pub ready_since: Option<Instant>,
}

pub fn to_c_string(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap()
}

pub fn to_option(s: *const c_char) -> Option<String> {
    (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned())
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
            confirmed_active: self.confirmed_active,
            hdr_enabled: self.hdr_enabled.map_or(-1, i8::from),
            ready_age_ns: self
                .ready_since
                .map_or(-1, |since| since.elapsed().as_nanos() as i64),
        })
    }
}

/// Raw bytes in memory order, like uuid_t::string
pub fn format_guid(guid: &GUID) -> String {
    let bytes: [u8; 16] = unsafe { mem::transmute(*guid) };
    format!("{:X}", uuid::Uuid::from_bytes(bytes).hyphenated())
}

pub fn open_dpi_settings(access: REG_SAM_FLAGS) -> Option<HKEY> {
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

/// The per-monitor DPI keys of monitors whose hardware ID starts with the prefix, until the visit
/// returns true
pub fn for_each_dpi_key(root: HKEY, prefix: &str, mut visit: impl FnMut(PCWSTR) -> bool) {
    let prefix: Vec<u16> = prefix.encode_utf16().collect();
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
        if status != ERROR_SUCCESS || !name[..length as usize].starts_with(&prefix) {
            continue;
        }
        if visit(PCWSTR(name.as_ptr())) {
            break;
        }
    }
}

/// Workers keyed by name: a start replaces the running worker of its key
pub struct Registry {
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
    pub const fn new() -> Self {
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

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    pub fn start(&self, key: String, worker: impl FnOnce(Stop) + Send + 'static) -> bool {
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

    pub fn request_stop(&self, key: &str) {
        let state = self.state.lock().unwrap();
        if let Some(worker) = state.entries.get(key) {
            worker.stop.store(true, Ordering::Release);
        }
        self.changed.notify_all();
    }

    pub fn request_stop_all(&self) {
        let state = self.state.lock().unwrap();
        for worker in state.entries.values() {
            worker.stop.store(true, Ordering::Release);
        }
        self.changed.notify_all();
    }

    pub fn request_shutdown(&self) {
        let _scheduling = self.scheduling.lock().unwrap();
        self.shutdown.store(true, Ordering::Release);
        self.request_stop_all();
    }

    pub fn join_all(&self) {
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

/// A recovery monitor's parameters; the callbacks are C++'s
#[repr(C)]
pub struct RawRecovery {
    pub guid: *const GUID,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub refresh_millihz: u32,
    /// Our driver's mode descriptor rate
    pub descriptor_millihz: u32,
    /// -1 leaves HDR alone
    pub hdr_requested: i8,
    pub requested_resolution_only: bool,
    pub confirmed_active: bool,
    pub client_uid: *const c_char,
    pub client_name: *const c_char,
    pub hdr_profile: *const c_char,
    pub display_name: *const c_char,
    pub device_id: *const c_char,
    pub monitor_path: *const c_char,
    pub max_attempts: u32,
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

pub struct RecoveryCallbacks {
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

impl RawRecovery {
    pub fn take_callbacks(&self) -> RecoveryCallbacks {
        RecoveryCallbacks {
            context: self.context,
            should_abort: self.should_abort,
            on_success: self.on_success,
            finish_rollback: self.finish_rollback,
            release: self.release,
        }
    }
}

impl RecoveryCallbacks {
    pub fn should_abort(&self) -> bool {
        unsafe { (self.should_abort)(self.context) }
    }

    /// Publishes the recreation and rolls it back when aborted() says so; false if aborted
    /// or the publication threw
    pub fn publish(
        &self,
        created: &Created,
        stop: &Stop,
        target: &str,
        aborted: impl FnOnce() -> bool,
    ) -> bool {
        let target_c = to_c_string(target);
        let mut rollback = ptr::null_mut();
        let published = created.with_raw(|raw| unsafe {
            (self.on_success)(
                self.context,
                raw,
                Cancel::of(stop),
                target_c.as_ptr(),
                &mut rollback,
            )
        });
        if !published {
            return false;
        }
        let aborted = aborted();
        if aborted {
            debug!("Virtual display recovery aborted after callback for {target}");
        }
        unsafe { (self.finish_rollback)(rollback, aborted, target_c.as_ptr()) };
        !aborted
    }
}

pub fn is_usable(device: &Device) -> bool {
    device.resolution.is_some() && !device.display_name.is_empty()
}

pub fn matches_name(device: &Device, normalized: &str) -> bool {
    [&device.display_name, &device.friendly_name]
        .iter()
        .any(|name| {
            let name = normalize_display_name(name);
            !name.is_empty() && name == normalized
        })
}

pub fn note_teardown(last: &Mutex<Option<Instant>>) {
    *last.lock().unwrap() = Some(Instant::now());
}

/// Lets a recent removal settle; false when stopped
pub fn wait_teardown_cooldown(last: &Mutex<Option<Instant>>, stop: &Stop) -> bool {
    const COOLDOWN: Duration = Duration::from_millis(250);
    let last = *last.lock().unwrap();
    if let Some(remaining) = last
        .map(|at| (at + COOLDOWN).saturating_duration_since(Instant::now()))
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

/// Whether the display left Windows' enumeration in time
pub fn wait_for_teardown(
    driver: Driver,
    display_name: &str,
    timeout: Duration,
    stop: &Stop,
) -> bool {
    let normalized = normalize_display_name(display_name);
    if normalized.is_empty() {
        return true;
    }
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if stop.is_stopped() {
            return false;
        }
        if !driver
            .enumerate()
            .any(|device| matches_name(&device, &normalized))
        {
            return true;
        }
        if stop.wait(Duration::from_millis(100)) {
            return false;
        }
    }
    false
}

/// Runs as the console user when there is one; QueryDisplayConfig needs the user's session when
/// the server runs as SYSTEM
pub fn run_as_user<R>(function: impl FnOnce() -> R) -> Option<R> {
    impersonate(&get_user_token(true)?, function)
}

/// The monitor path of a display named like the GDI name, device ID or client name; the primary
/// display's without any
pub fn find_monitor_path(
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

/// Retries the lookup, then retries it as the console user
pub fn retry_as_user(
    attempts: u32,
    delay: Duration,
    stop: &Stop,
    find: impl Fn() -> Option<String>,
) -> Option<String> {
    let retry = || {
        for attempt in 0..attempts {
            if stop.is_stopped() {
                return None;
            }
            if let Some(path) = find() {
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

pub fn resolve_device_id(driver: Driver, display_name: &str) -> Option<String> {
    if display_name.is_empty() {
        return resolve_any_device_id(driver);
    }
    let target = normalize_display_name(display_name);
    if target.is_empty() {
        return None;
    }
    driver
        .enumerate()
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

pub fn resolve_device_id_for_client(driver: Driver, client_name: &str) -> Option<String> {
    if client_name.is_empty() {
        return None;
    }
    find_preferring_active(driver.enumerate().filter(|device| {
        !device.friendly_name.is_empty() && device.friendly_name.eq_ignore_ascii_case(client_name)
    }))
}

pub fn resolve_any_device_id(driver: Driver) -> Option<String> {
    find_preferring_active(driver.enumerate())
}

pub fn resolve_active_device_id(
    driver: Driver,
    preferred_output: &str,
    client_name: &str,
    allow_any: bool,
) -> Option<String> {
    debug!(
        "Resolving active virtual display device_id from preferred_output='{preferred_output}' client_name='{client_name}'."
    );
    // Our driver's own selection only; SudoVDA's takes its alias too
    let selections: &[&str] = match driver {
        Driver::Sunshine => &["sunshine:virtual_display"],
        Driver::Sudovda => &[
            "sunshine:virtual_display",
            "sunshine:sudovda_virtual_display",
        ],
    };
    let is_selection = selections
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
    for device in driver
        .enumerate()
        .filter(|device| !device.device_id.is_empty())
    {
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

/// None when the identifier matches no display, or only ones without the identity proving
/// they're physical
pub fn classify_output(driver: Driver, output: &str) -> Option<bool> {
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
        if driver.owns(&device) {
            return Some(true);
        }
        if device.monitor_path.is_empty()
            || device.friendly_name.is_empty()
            || device.edid.is_none()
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

pub fn enumerate_displays(driver: Driver) -> Vec<DisplayInfo> {
    driver
        .enumerate()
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

/// The GDI names of the active displays that aren't the driver's
pub fn get_physical_display_names(driver: Driver) -> Vec<String> {
    let devices = vdisplay::enumerate_devices();
    debug!("Enumerated devices count: {}", devices.len());
    devices
        .into_iter()
        .filter(|device| !driver.owns(device))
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
