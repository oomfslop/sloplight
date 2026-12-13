//! Our virtual display driver's displays: driver leases and their feeding, secure reclaim
//! through a protected recovery journal, requested-resolution catalogs, exact-target activation,
//! HDR, DPI and scale, render-adapter request provenance and recovery monitors

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::OwnedHandle;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{mem, ptr};

use log::{debug, error, info, warn};
use parking_lot::{ReentrantMutex, ReentrantMutexGuard};
use rand::RngCore;
use serde_json::{Map, Value, json};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA,
    SetupDiCreateDeviceInfoList, SetupDiGetDeviceInterfaceDetailW, SetupDiGetDevicePropertyW,
    SetupDiOpenDeviceInterfaceW,
};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE, DISPLAYCONFIG_DEVICE_INFO_TYPE,
    DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_MODE_INFO_TYPE_TARGET,
    DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_PIXELFORMAT_32BPP, DISPLAYCONFIG_RATIONAL,
    DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE, DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE,
    DISPLAYCONFIG_TOPOLOGY_ID, DISPLAYCONFIG_VIDEO_SIGNAL_INFO, DisplayConfigGetDeviceInfo,
    DisplayConfigSetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ALL_PATHS, QDC_DATABASE_CURRENT,
    QDC_ONLY_ACTIVE_PATHS, QDC_VIRTUAL_MODE_AWARE, QUERY_DISPLAY_CONFIG_FLAGS, QueryDisplayConfig,
    SDC_ALLOW_CHANGES, SDC_APPLY, SDC_USE_SUPPLIED_DISPLAY_CONFIG, SDC_VIRTUAL_MODE_AWARE,
    SET_DISPLAY_CONFIG_FLAGS, SetDisplayConfig,
};
use windows::Win32::Devices::Properties::{DEVPKEY_Device_ContainerId, DEVPROP_TYPE_GUID};
use windows::Win32::Foundation::{
    ERROR_BUSY, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_DATA,
    ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NO_SYSTEM_RESOURCES,
    ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_FOUND, ERROR_NOT_SUPPORTED, ERROR_PATH_NOT_FOUND,
    ERROR_RETRY, ERROR_SUCCESS, GENERIC_READ, GENERIC_WRITE, HLOCAL, LUID, LocalFree, POINTL, TRUE,
};
use windows::Win32::Graphics::Gdi::{
    DISPLAYCONFIG_PATH_ACTIVE, DISPLAYCONFIG_PATH_MODE_IDX_INVALID,
};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, DeleteFileW, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_FLAG_WRITE_THROUGH, FILE_SHARE_MODE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FlushFileBuffers, GetFileSizeEx, LOCKFILE_EXCLUSIVE_LOCK,
    LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    MoveFileExW, OPEN_ALWAYS, OPEN_EXISTING, ReadFile, WriteFile,
};
use windows::Win32::System::IO::OVERLAPPED;
use windows::Win32::System::Registry::{
    HKEY, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_SAM_FLAGS, RRF_RT_REG_DWORD, RegCloseKey,
    RegGetValueW, RegOpenKeyExW, RegSetValueExW,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::core::{GUID, PCWSTR, PWSTR, w};

use crate::vdbackend::{
    self, Callback, Created, Driver, RawRecovery, RecoveryCallbacks, Registry, find_monitor_path,
    format_guid, matches_name, retry_as_user,
};
use crate::vdcontrol::{
    self, CreateOwnedRequest, CreateRequest, FrameTransportTarget, FrameTransportTargetRequest,
    KIND_TEMPORARY, LeaseDisplayRequest, LeaseRequest, Message, OwnerCapability, ReclaimRequest,
    Status, Transport,
};
use crate::vdisplay::{
    self, Device, enter_mutation, eq_ignore_case_wide, get_source_name, get_target_name,
    normalize_display_name, to_utf8, try_mutation, wait_mutation,
};
use crate::vdriver::{self, DevInfo, Stop, get_last_error};
use crate::win::{borrow, get_user_token, impersonate, own};

const WATCHDOG_GRACE: Duration = Duration::from_secs(30);
const LEASE_TIMEOUT_MS: u32 = 30_000;
const SECURE_RECLAIM_MINOR: u16 = 7;
const CREATION_ATTEMPTS: u32 = 3;
const ENUMERATION_TIMEOUT: Duration = Duration::from_secs(2);
const READINESS_POLL_INTERVAL: Duration = Duration::from_millis(50);
const HDR_ACTIVATION_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_PATHS: u32 = 8192;
const MAX_MODES: u32 = 32768;
const JOURNAL_MAX_BYTES: i64 = 128 * 1024;
const JOURNAL_ENTROPY: &[u8] = b"Vibeshine virtual display owner capability v1";
const RECOVERY_STABLE_REQUIREMENT: Duration = Duration::from_secs(2);
const RECOVERY_CHECK_INTERVAL: Duration = Duration::from_millis(150);
const RECOVERY_RETRY_DELAY: Duration = Duration::from_millis(350);
const RECOVERY_MISSING_GRACE: Duration = Duration::from_millis(500);
/// The display helper's own apply/verify ladder runs out to 5.5 s: an inactive target is only
/// treated as driver loss well past it
const RECOVERY_INACTIVE_GRACE: Duration = Duration::from_secs(12);
const RECOVERY_INITIAL_SETTLE_GRACE: Duration = Duration::from_secs(6);
const RECOVERY_POST_SUCCESS_GRACE: Duration = Duration::from_secs(3);
const RECOVERY_MAX_ATTEMPTS_BACKOFF: Duration = Duration::from_secs(5);
const RECOVERY_MAX_BACKOFF: Duration = Duration::from_secs(60);
const RECOVERY_MAX_BACKOFF_CYCLES: u32 = 5;
const REACTIVATION_INTERVAL: Duration = Duration::from_millis(750);
const REACTIVATION_ATTEMPTS: u32 = 3;

const STATUS_OK: i32 = 0;
const STATUS_UNKNOWN: i32 = 1;
const STATUS_FAILED: i32 = -1;
const STATUS_VERSION_INCOMPATIBLE: i32 = -2;
const SELECTION_UNKNOWN: i32 = 0;
const SELECTION_VIBESHINE: i32 = 1;

/// The configuration the C++ side reads for each request
#[repr(C)]
pub struct Config {
    permanent_count_configured: bool,
    /// Clamped to the driver's maximum
    permanent_count: u32,
    /// As configured: 0 keeps Windows' cached DPI
    scale_percent: i32,
    /// Clamped to 400-2000
    hdr_peak_nits: u32,
}

/// What the C++ side provides
#[repr(C)]
pub struct Host {
    set_driver_status: extern "C" fn(status: i32, selection: i32),
    /// VDISPLAY::applyConfiguredRenderAdapterPreference
    apply_render_adapter: extern "C" fn(context: *const c_char) -> bool,
    get_config: extern "C" fn() -> Config,
    get_scale_percent: extern "C" fn(width: u32, height: u32) -> u32,
    /// The secured private state directory, false when unavailable
    get_private_directory:
        unsafe extern "C" fn(context: *mut c_void, write: crate::WriteBytes) -> bool,
    /// The refresh rates Windows lists for the device; false when it isn't enumerated
    get_refresh_rates: unsafe extern "C" fn(
        device_id: *const c_char,
        context: *mut c_void,
        write: unsafe extern "C" fn(context: *mut c_void, numerator: u32, denominator: u32),
    ) -> bool,
    /// display_helper_integration::reactivate_owned_virtual_display
    reactivate: unsafe extern "C" fn(
        device_id: *const c_char,
        context: *mut c_void,
        validate: unsafe extern "C" fn(context: *mut c_void) -> bool,
        cancelled: unsafe extern "C" fn(context: *mut c_void) -> bool,
    ) -> bool,
    /// A capture observation of the device's next fresh frame
    watch_capture: unsafe extern "C" fn(device_id: *const c_char) -> *mut c_void,
    is_capture_observed: unsafe extern "C" fn(observation: *mut c_void) -> bool,
    release_capture: unsafe extern "C" fn(observation: *mut c_void),
    /// Raises mail::switch_display
    switch_display: extern "C" fn(),
}

/// With the encoder-probe display's GUID
static HOST: OnceLock<(Host, GUID)> = OnceLock::new();

pub fn init(host: Host, probe_guid: GUID) {
    let _ = HOST.set((host, probe_guid));
}

fn host() -> &'static Host {
    &HOST.get().expect("sunshine_vd::init wasn't called").0
}

fn apply_render_adapter(context: &str) -> bool {
    (host().apply_render_adapter)(vdbackend::to_c_string(context).as_ptr())
}

fn set_driver_status(status: i32, selection: i32) {
    (host().set_driver_status)(status, selection);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Recovery {
    TransportOnly,
    RecoverDriver,
}

#[derive(Clone)]
struct Lease {
    display_id: u64,
    lease_id: u64,
    display_name: Option<String>,
    device_id: Option<String>,
    monitor_path: Option<String>,
    owner: Option<OwnerCapability>,
}

type FailCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Watchdog {
    thread: Option<JoinHandle<()>>,
    transport: Option<Arc<Transport>>,
    failed: Option<FailCallback>,
}

struct Wake {
    stop: bool,
    feed: bool,
    generation: u64,
    grace_deadline: Option<Instant>,
}

struct RenderAdapter {
    current: Weak<Transport>,
    luid: LUID,
    /// The request each display was created under
    provenance: HashMap<u128, (Weak<Transport>, LUID)>,
}

/// Opening, closing and the lease feed's lifetime; the flag marks a lease feed start
static LIFECYCLE: ReentrantMutex<Cell<bool>> = ReentrantMutex::new(Cell::new(false));
static WATCHDOG: Mutex<Watchdog> = Mutex::new(Watchdog {
    thread: None,
    transport: None,
    failed: None,
});
static WAKE: Mutex<Wake> = Mutex::new(Wake {
    stop: false,
    feed: false,
    generation: 0,
    grace_deadline: None,
});
static WAKE_CHANGED: Condvar = Condvar::new();
static WATCHDOG_FAILURE_PENDING: AtomicBool = AtomicBool::new(false);
static LAST_TEARDOWN: Mutex<Option<Instant>> = Mutex::new(None);
/// Recovery, stream teardown and watchdog failure handling all touch the same leases:
/// serialized, while cancellation can be requested before a remover waits for it
static OPERATION: ReentrantMutex<()> = ReentrantMutex::new(());
static ENSURE_ACQUIRE: Mutex<()> = Mutex::new(());
static TRACKED: Mutex<Vec<GUID>> = Mutex::new(Vec::new());
static LEASES: Mutex<BTreeMap<u128, Lease>> = Mutex::new(BTreeMap::new());
static TRANSPORT: Mutex<Option<Arc<Transport>>> = Mutex::new(None);
static RENDER_ADAPTER: Mutex<Option<RenderAdapter>> = Mutex::new(None);
static PROCESS_LOCK: Mutex<Option<OwnedHandle>> = Mutex::new(None);
static RECOVERY_MONITORS: Registry = Registry::new();
static WATCHDOG_FAILURE_CALLBACKS: Registry = Registry::new();
/// A scale can only be written once the display helper's APPLY activates the target, after
/// creation returned: keyed by GUID and stopped with the recovery monitors
static DEFERRED_SCALES: Registry = Registry::new();

fn get_leases() -> MutexGuard<'static, BTreeMap<u128, Lease>> {
    LEASES.lock().unwrap()
}

fn get_lease(guid: GUID) -> Option<Lease> {
    get_leases().get(&guid.to_u128()).cloned()
}

fn get_render_adapter() -> MutexGuard<'static, Option<RenderAdapter>> {
    RENDER_ADAPTER.lock().unwrap()
}

fn get_transport() -> Option<Arc<Transport>> {
    TRANSPORT.lock().unwrap().clone()
}

fn is_same(weak: &Weak<Transport>, transport: &Arc<Transport>) -> bool {
    weak.upgrade()
        .is_some_and(|current| Arc::ptr_eq(&current, transport))
}

/// The FNV-1a hash of the GUID's bytes our driver identifies its display by
pub fn get_display_id(guid: GUID) -> u64 {
    let bytes: [u8; 16] = unsafe { mem::transmute(guid) };
    let hash = bytes
        .iter()
        .fold(14_695_981_039_346_656_037u64, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(1_099_511_628_211)
        });
    hash.max(1)
}

fn get_product_code(display_id: u64) -> u16 {
    0x5000 | (display_id & 0x0fff) as u16
}

fn get_serial_number(display_id: u64) -> u32 {
    let folded = display_id as u32 ^ (display_id >> 32) as u32;
    if folded == 0 { 1 } else { folded }
}

fn matches_display_edid(device: &Device, display_id: u64) -> bool {
    device.edid.as_ref().is_some_and(|edid| {
        edid.manufacturer.eq_ignore_ascii_case("SDD")
            && edid.product_code == get_product_code(display_id)
            && edid.serial == get_serial_number(display_id)
    })
}

fn get_monitor_container_id(monitor_path: &str) -> Option<GUID> {
    if monitor_path.is_empty() {
        return None;
    }
    let info = DevInfo(unsafe { SetupDiCreateDeviceInfoList(None, None) }.ok()?);
    let wide: Vec<u16> = monitor_path.encode_utf16().chain([0]).collect();
    let mut interface = SP_DEVICE_INTERFACE_DATA {
        cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
        ..Default::default()
    };
    unsafe { SetupDiOpenDeviceInterfaceW(info.0, PCWSTR(wide.as_ptr()), 0, Some(&mut interface)) }
        .ok()?;
    let mut data = SP_DEVINFO_DATA {
        cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
        ..Default::default()
    };
    let mut size = 0;
    if unsafe {
        SetupDiGetDeviceInterfaceDetailW(
            info.0,
            &interface,
            None,
            0,
            Some(&mut size),
            Some(&mut data),
        )
    }
    .is_ok()
        || get_last_error() != ERROR_INSUFFICIENT_BUFFER.0
        || size == 0
    {
        return None;
    }
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    let detail = buffer
        .as_mut_ptr()
        .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
    unsafe { (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32 };
    unsafe {
        SetupDiGetDeviceInterfaceDetailW(
            info.0,
            &interface,
            Some(detail),
            size,
            None,
            Some(&mut data),
        )
    }
    .ok()?;
    let path = PCWSTR(unsafe { ptr::addr_of!((*detail).DevicePath) }.cast());
    if !eq_ignore_case_wide(unsafe { path.as_wide() }, &wide[..wide.len() - 1]) {
        return None;
    }
    let mut container = GUID::zeroed();
    let (mut kind, mut size) = (Default::default(), 0);
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(ptr::from_mut(&mut container).cast(), size_of::<GUID>())
    };
    unsafe {
        SetupDiGetDevicePropertyW(
            info.0,
            &data,
            &DEVPKEY_Device_ContainerId,
            &mut kind,
            Some(bytes),
            Some(&mut size),
            0,
        )
    }
    .ok()?;
    (kind == DEVPROP_TYPE_GUID && size as usize == size_of::<GUID>()).then_some(container)
}

/// The EDID product and serial are lossy: the driver-assigned ContainerID proves the display ID
fn matches_display_identity(device: &Device, display_id: u64) -> bool {
    matches_display_edid(device, display_id)
        && !device.monitor_path.is_empty()
        && get_monitor_container_id(&device.monitor_path)
            == Some(vdcontrol::get_container_id(display_id))
}

fn is_sunshine_device(device: &Device) -> bool {
    Driver::Sunshine.owns(device)
}

fn enumerate_sunshine() -> impl Iterator<Item = Device> {
    Driver::Sunshine.enumerate()
}

fn note_teardown() {
    vdbackend::note_teardown(&LAST_TEARDOWN);
}

fn log_control_failure(operation: &str, status: Status, native_error: u32) {
    debug!(
        "{operation} failed: status={} native_error={native_error}.",
        status.as_str()
    );
}

fn log_version_failure(reply: &vdcontrol::Reply<vdcontrol::ProtocolVersion>) {
    if reply.status == Status::ProtocolIncompatible && !reply.value.has_valid_namespace() {
        warn!("Sunshine virtual display control protocol namespace mismatch.");
    } else if reply.status == Status::ProtocolIncompatible {
        warn!(
            "Sunshine virtual display control protocol version {}.{}.{} is incompatible; require {}.{}+.",
            reply.value.major,
            reply.value.minor,
            reply.value.patch,
            vdcontrol::PROTOCOL_MAJOR,
            vdcontrol::MINIMUM_COMPATIBLE_MINOR
        );
    } else {
        log_control_failure(
            "Sunshine virtual display protocol query",
            reply.status,
            reply.native_error,
        );
    }
}

fn is_protocol_compatible(transport: &Transport) -> bool {
    let version = transport.query_protocol_version();
    if !version.is_ok() {
        log_version_failure(&version);
    }
    version.is_ok()
}

fn query_driver(transport: &Transport) -> bool {
    let result = transport.query_permanent_count();
    if !result.is_ok() {
        debug!(
            "Sunshine virtual display permanent count query failed during readiness probe (status={}, native_error={}).",
            result.status.as_str(),
            result.native_error
        );
    }
    result.is_ok()
}

fn set_permanent_display_count(transport: &Transport, count: u32, accept_matching: bool) -> bool {
    let result = transport.set_permanent_count(count);
    if !result.is_ok() {
        let after = transport.query_permanent_count();
        if accept_matching && after.is_ok() && after.value.current == count {
            warn!(
                "Sunshine virtual display permanent count changed to {count} at runtime, but the driver reported failure while persisting it (status={}, native_error={}).",
                result.status.as_str(),
                result.native_error
            );
            return true;
        }
        warn!(
            "Failed to set Sunshine virtual display permanent count to {count} (status={}, native_error={}).",
            result.status.as_str(),
            result.native_error
        );
        return false;
    }
    if result.value.current != count {
        warn!(
            "Sunshine virtual display permanent count update returned {} after requesting {count}.",
            result.value.current
        );
        return false;
    }
    debug!(
        "Sunshine virtual display permanent count set to {} (max={}, temporary={}).",
        result.value.current, result.value.max, result.value.temporary
    );
    true
}

fn apply_configured_permanent_count(transport: &Transport, warning: &str) {
    let config = (host().get_config)();
    if config.permanent_count_configured
        && !set_permanent_display_count(transport, config.permanent_count, true)
    {
        warn!("{warning}");
    }
}

fn is_responsive(transport: Option<&Transport>) -> bool {
    transport.is_some_and(|transport| is_protocol_compatible(transport) && query_driver(transport))
}

fn probe_driver_once() -> bool {
    vdcontrol::open_first().is_ok_and(|(transport, _)| is_responsive(Some(&transport)))
}

fn generate_lease_id() -> Option<u64> {
    let mut bytes = [0u8; 8];
    if rand::rngs::OsRng.try_fill_bytes(&mut bytes).is_err() {
        error!("Unable to generate a cryptographic virtual display lease identifier.");
        return None;
    }
    let id = u64::from_ne_bytes(bytes);
    Some(if id < vdcontrol::MIN_OPAQUE_LEASE_ID {
        id | vdcontrol::MIN_OPAQUE_LEASE_ID
    } else {
        id
    })
}

fn generate_owner_capability() -> Option<OwnerCapability> {
    let mut capability = [0u8; 32];
    if rand::rngs::OsRng.try_fill_bytes(&mut capability).is_err() {
        error!("Unable to generate a cryptographic virtual display owner capability.");
        return None;
    }
    Some(capability)
}

// The watchdog: a thread feeding every owned lease while leases exist, feeding was requested
// or its start's grace period lasts

fn set_watchdog_stop(stop: bool) {
    let mut wake = WAKE.lock().unwrap();
    wake.stop = stop;
    wake.generation += 1;
    drop(wake);
    WAKE_CHANGED.notify_all();
}

fn set_watchdog_feed(feed: bool, reset_grace: bool) {
    let mut wake = WAKE.lock().unwrap();
    if reset_grace {
        wake.grace_deadline = Some(Instant::now() + WATCHDOG_GRACE);
    }
    wake.feed = feed;
    wake.generation += 1;
    drop(wake);
    WAKE_CHANGED.notify_all();
}

/// Whether stopping was requested
fn wait_watchdog_change(duration: Duration, observed: &mut u64) -> bool {
    let wake = WAKE.lock().unwrap();
    let (wake, _) = WAKE_CHANGED
        .wait_timeout_while(wake, duration, |wake| {
            !wake.stop && wake.generation == *observed
        })
        .unwrap();
    *observed = wake.generation;
    wake.stop
}

fn stop_watchdog() {
    let _lifecycle = LIFECYCLE.lock();
    set_watchdog_stop(true);
    let (thread, transport) = {
        let mut watchdog = WATCHDOG.lock().unwrap();
        let Some(running) = &watchdog.thread else {
            if let Some(transport) = watchdog.transport.take() {
                transport.cancel_pending_io();
            }
            return;
        };
        // A worker can't join itself; the next external lifecycle call reaps it
        if running.thread().id() == thread::current().id() {
            return;
        }
        (watchdog.thread.take(), watchdog.transport.take())
    };
    if let Some(transport) = transport {
        transport.cancel_pending_io();
    }
    if let Some(thread) = thread {
        let _ = thread.join();
    }
}

fn is_watchdog_running() -> bool {
    WATCHDOG.lock().unwrap().thread.is_some()
}

fn ensure_watchdog_for_lease(stop: &Stop, recovery: Recovery) -> bool {
    if stop.is_stopped() {
        return false;
    }
    if is_watchdog_running() {
        return true;
    }
    let failed = WATCHDOG.lock().unwrap().failed.clone();
    let failed = failed.unwrap_or_else(|| {
        warn!(
            "Sunshine virtual display lease-feed thread is not running and no failure callback is registered; using driver transport reset fallback."
        );
        Arc::new(|| {
            error!(
                "Sunshine virtual display lease-feed failed without a registered process callback; closing driver transport."
            );
            close();
        })
    });
    if !start_watchdog_with(failed, stop, recovery) {
        warn!(
            "Sunshine virtual display lease-feed thread could not be started for an active temporary display."
        );
        return false;
    }
    true
}

fn dispatch_watchdog_failure(failed: FailCallback) {
    // A callback already closing the driver may be joining the watchdog
    if WATCHDOG_FAILURE_PENDING.swap(true, Ordering::AcqRel) {
        return;
    }
    let started = WATCHDOG_FAILURE_CALLBACKS.start("watchdog-failure".into(), move |stop| {
        if !stop.is_stopped()
            && let Some(_scope) = wait_mutation(&stop)
        {
            failed();
        }
        WATCHDOG_FAILURE_PENDING.store(false, Ordering::Release);
    });
    if !started {
        WATCHDOG_FAILURE_PENDING.store(false, Ordering::Release);
        error!("Sunshine virtual display lease-feed: failed to queue failure callback.");
    }
}

fn run_watchdog(transport: Arc<Transport>, failed: FailCallback) {
    let interval = Duration::from_millis(u64::from(LEASE_TIMEOUT_MS / 3));
    let mut failures = 0;
    let mut observed = WAKE.lock().unwrap().generation;
    loop {
        let (stop, feed, grace) = {
            let wake = WAKE.lock().unwrap();
            (wake.stop, wake.feed, wake.grace_deadline)
        };
        if stop {
            return;
        }
        let leases: Vec<Lease> = get_leases().values().cloned().collect();
        let should_feed =
            !leases.is_empty() || feed || grace.is_some_and(|deadline| Instant::now() < deadline);
        if !should_feed {
            if wait_watchdog_change(interval, &mut observed) {
                return;
            }
            continue;
        }
        let fed = leases.iter().all(|lease| {
            let fed = transport.feed_lease(&LeaseRequest::of(lease.lease_id, LEASE_TIMEOUT_MS));
            if !fed.is_ok() {
                log_control_failure(
                    "Sunshine virtual display lease feed",
                    fed.status,
                    fed.native_error,
                );
            }
            fed.is_ok()
        });
        if fed {
            failures = 0;
        } else {
            failures += 1;
            if failures > 3 {
                error!(
                    "Sunshine virtual display lease feed failed repeatedly; dispatching failure recovery."
                );
                dispatch_watchdog_failure(failed);
                return;
            }
        }
        if wait_watchdog_change(interval, &mut observed) {
            return;
        }
    }
}

fn start_watchdog_with(failed: FailCallback, stop: &Stop, recovery: Recovery) -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    let lifecycle = LIFECYCLE.lock();
    if stop.is_stopped() {
        return false;
    }
    if lifecycle.get() {
        return is_watchdog_running();
    }
    lifecycle.set(true);
    struct Reset<'a>(&'a Cell<bool>);
    impl Drop for Reset<'_> {
        fn drop(&mut self) {
            self.0.set(false);
        }
    }
    let _reset = Reset(&lifecycle);
    stop_watchdog();
    // Kept so recovery can restart the lease feed with it
    WATCHDOG.lock().unwrap().failed = Some(failed.clone());
    if !ensure_transport_responsive("Sunshine virtual display lease feed", stop, recovery) {
        return false;
    }
    let transport = match vdcontrol::open_first() {
        Ok((transport, _)) => transport,
        Err(error) => {
            println!(
                "[SunshineVirtualDisplay] Lease feed: failed to open control device (status=transport_failed, error={error})."
            );
            return false;
        }
    };
    if stop.is_stopped() || !is_protocol_compatible(&transport) {
        return false;
    }
    let transport = Arc::new(transport);
    {
        let mut wake = WAKE.lock().unwrap();
        wake.stop = false;
        wake.grace_deadline = Some(Instant::now() + WATCHDOG_GRACE);
        wake.generation += 1;
    }
    WAKE_CHANGED.notify_all();
    let feeding = transport.clone();
    let thread = thread::spawn(move || run_watchdog(feeding, failed));
    let mut watchdog = WATCHDOG.lock().unwrap();
    watchdog.transport = Some(transport);
    watchdog.thread = Some(thread);
    true
}

pub fn start_watchdog(failed: Callback) -> bool {
    start_watchdog_with(
        Arc::new(move || failed.call()),
        &Stop::default(),
        Recovery::RecoverDriver,
    )
}

pub fn set_feeding(enable: bool) {
    let Some(_scope) = enter_mutation() else {
        return;
    };
    let _lifecycle = LIFECYCLE.lock();
    set_watchdog_feed(enable, enable);
    if !enable {
        return;
    }
    if !ensure_transport_responsive(
        "Sunshine virtual display watchdog feed",
        &Stop::default(),
        Recovery::RecoverDriver,
    ) {
        warn!(
            "Sunshine virtual display watchdog feed requested but driver transport is unavailable."
        );
        return;
    }
    // A stale transport reopen performs a full close, which clears the request
    set_watchdog_feed(true, true);
    ensure_watchdog_for_lease(&Stop::default(), Recovery::RecoverDriver);
}

// The shared control transport

fn replace_transport(transport: Transport) -> Arc<Transport> {
    let transport = Arc::new(transport);
    let previous = TRANSPORT.lock().unwrap().replace(transport.clone());
    if let Some(previous) = previous {
        previous.cancel_pending_io();
    }
    transport
}

fn clear_transport() {
    let Some(_scope) = enter_mutation() else {
        return;
    };
    let previous = TRANSPORT.lock().unwrap().take();
    if let Some(previous) = previous {
        previous.cancel_pending_io();
    }
}

pub fn close() {
    let Some(_scope) = enter_mutation() else {
        return;
    };
    let _lifecycle = LIFECYCLE.lock();
    stop_watchdog();
    set_watchdog_feed(false, false);
    WAKE.lock().unwrap().grace_deadline = None;
    clear_transport();
}

/// The transport, kept open while borrowed
pub fn retain_transport() -> Option<Arc<Transport>> {
    get_transport()
}

fn ensure_transport_responsive(operation: &str, stop: &Stop, recovery: Recovery) -> bool {
    let _lifecycle = LIFECYCLE.lock();
    if stop.is_stopped() {
        return false;
    }
    let transport = get_transport();
    if is_responsive(transport.as_deref()) {
        return true;
    }
    if transport.is_some() {
        debug!(
            "{operation}: cached Sunshine virtual display driver transport is not responsive; reopening."
        );
        close();
    }
    let status = open_with_status(stop, recovery);
    if status != STATUS_OK {
        warn!(
            "{operation}: failed to open Sunshine virtual display driver transport (status={status})."
        );
        return false;
    }
    if !is_responsive(get_transport().as_deref()) {
        warn!("{operation}: opened Sunshine virtual display driver transport is not responsive.");
        close();
        return false;
    }
    true
}

fn open_impl(stop: &Stop, recovery: Recovery) -> i32 {
    let lifecycle = LIFECYCLE.lock();
    let mut retry_interval = 20;
    let mut attempted_recovery = false;
    let transport = loop {
        if stop.is_stopped() {
            return STATUS_FAILED;
        }
        match vdcontrol::open_first() {
            Ok((transport, _)) => break replace_transport(transport),
            Err(error) => {
                if retry_interval > 320 {
                    if recovery == Recovery::RecoverDriver && !attempted_recovery {
                        attempted_recovery = true;
                        if ensure_ready_with(true, stop) {
                            retry_interval = 20;
                            continue;
                        }
                    }
                    println!(
                        "[SunshineVirtualDisplay] Open control device failed (status=transport_failed, error={error})!"
                    );
                    return STATUS_FAILED;
                }
                retry_interval *= 2;
                if stop.wait(Duration::from_millis(retry_interval)) {
                    return STATUS_FAILED;
                }
            }
        }
    };
    let version = transport.query_protocol_version();
    if !version.is_ok() {
        log_version_failure(&version);
        println!(
            "[SunshineVirtualDisplay] Control protocol query failed (status={}, error={})!",
            version.status.as_str(),
            version.native_error
        );
        close();
        return if version.status == Status::ProtocolIncompatible {
            STATUS_VERSION_INCOMPATIBLE
        } else {
            STATUS_FAILED
        };
    }
    if !query_driver(&transport) {
        println!("[SunshineVirtualDisplay] Control query failed!");
        close();
        return STATUS_FAILED;
    }
    apply_configured_permanent_count(
        &transport,
        "Unable to apply configured Sunshine virtual display permanent count; temporary display creation will still be attempted.",
    );
    if !lifecycle.get() && !get_leases().is_empty() {
        ensure_watchdog_for_lease(stop, recovery);
    }
    STATUS_OK
}

fn open_with_status(stop: &Stop, recovery: Recovery) -> i32 {
    let Some(_scope) = enter_mutation() else {
        return STATUS_FAILED;
    };
    set_driver_status(STATUS_UNKNOWN, SELECTION_UNKNOWN);
    let status = open_impl(stop, recovery);
    set_driver_status(status, SELECTION_VIBESHINE);
    status
}

/// Opens the transport only: the process' driver initialization has just probed the adapter
pub fn open() -> i32 {
    let Some(_scope) = enter_mutation() else {
        return STATUS_FAILED;
    };
    open_with_status(&Stop::default(), Recovery::TransportOnly)
}

fn ensure_ready_with(wait_cooldown: bool, stop: &Stop) -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    let _lifecycle = LIFECYCLE.lock();
    if stop.is_stopped() {
        return false;
    }
    let transport = get_transport();
    if is_responsive(transport.as_deref()) {
        return true;
    }
    if transport.is_some() {
        close();
    }
    vdriver::recover_sunshine(probe_driver_once, wait_cooldown, stop)
}

pub fn ensure_ready() -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    ensure_ready_with(false, &Stop::default())
}

/// Never repairs a missing device node
pub fn is_installed() -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    is_responsive(get_transport().as_deref()) || probe_driver_once() || vdriver::has_sunshine_node()
}

// Render-adapter request provenance: the driver keeps the SetRenderAdapter request per transport
// in memory only. It records accepted requests, not the adapter IddCx later uses

fn is_render_adapter_current(transport: &Arc<Transport>, luid: LUID) -> bool {
    get_render_adapter()
        .as_ref()
        .is_some_and(|state| is_same(&state.current, transport) && state.luid == luid)
}

fn get_render_adapter_request() -> Option<(Arc<Transport>, LUID)> {
    let transport = get_transport()?;
    let state = get_render_adapter();
    let state = state.as_ref()?;
    is_same(&state.current, &transport).then_some((transport, state.luid))
}

fn does_render_adapter_request_match(expected: &(Arc<Transport>, LUID)) -> bool {
    get_render_adapter_request()
        .is_some_and(|(transport, luid)| Arc::ptr_eq(&transport, &expected.0) && luid == expected.1)
}

fn record_provenance(guid: GUID, request: &(Arc<Transport>, LUID)) -> bool {
    let mut state = get_render_adapter();
    let Some(state) = state
        .as_mut()
        .filter(|state| is_same(&state.current, &request.0) && state.luid == request.1)
    else {
        error!(
            "Cannot record Sunshine virtual display render-adapter request provenance for guid={} because the creation-time request is no longer current.",
            format_guid(&guid)
        );
        return false;
    };
    state
        .provenance
        .insert(guid.to_u128(), (Arc::downgrade(&request.0), request.1));
    true
}

fn does_provenance_match(guid: GUID, context: &str) -> bool {
    let transport = get_transport();
    let state = get_render_adapter();
    let matches = transport.as_ref().is_some_and(|transport| {
        state.as_ref().is_some_and(|state| {
            is_same(&state.current, transport)
                && state
                    .provenance
                    .get(&guid.to_u128())
                    .is_some_and(|(owner, luid)| is_same(owner, transport) && *luid == state.luid)
        })
    });
    if !matches {
        error!(
            "Sunshine virtual display render-adapter request provenance is absent or stale for {context} (guid={}).",
            format_guid(&guid)
        );
    }
    matches
}

/// Whether the display was created under the requested adapter on the open transport
pub fn does_render_adapter_match(guid: GUID, requested: LUID, context: &str) -> bool {
    let transport = get_transport();
    let state = get_render_adapter();
    let matches = transport.as_ref().is_some_and(|transport| {
        state.as_ref().is_some_and(|state| {
            is_same(&state.current, transport)
                && state.luid == requested
                && state
                    .provenance
                    .get(&guid.to_u128())
                    .is_some_and(|(owner, luid)| is_same(owner, transport) && *luid == requested)
        })
    });
    if !matches {
        error!(
            "Sunshine virtual display render-adapter request provenance does not match the requested LUID for {context} (guid={}). SetRenderAdapter acceptance does not observe AssignSwapChain.",
            format_guid(&guid)
        );
    }
    matches
}

pub fn set_render_adapter(luid: LUID, name: &str, dedicated: u64, shared: u64) -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    let _operation = OPERATION.lock();
    let Some(transport) = get_transport() else {
        return false;
    };
    if is_render_adapter_current(&transport, luid) {
        debug!(
            "Sunshine virtual display render-adapter request for '{name}' is already current on this driver transport."
        );
        return true;
    }
    // A failed or timed-out request isn't transactional: the driver may have changed its
    // adapter before reporting failure
    if let Some(state) = get_render_adapter().as_mut() {
        state.current = Weak::new();
        state.luid = LUID::default();
    }
    let result = transport.set_render_adapter(luid);
    if !result.is_ok() {
        warn!(
            "Sunshine virtual display SetRenderAdapter request failed for '{name}' (status={}, native_error={}).",
            result.status.as_str(),
            result.native_error
        );
        return false;
    }
    {
        let mut state = get_render_adapter();
        let state = state.get_or_insert_with(|| RenderAdapter {
            current: Weak::new(),
            luid: LUID::default(),
            provenance: HashMap::new(),
        });
        state.current = Arc::downgrade(&transport);
        state.luid = luid;
    }
    info!(
        "Sunshine virtual display SetRenderAdapter request accepted for '{name}' (dedicated={} MiB, shared={} MiB); this does not identify the adapter later used by AssignSwapChain.",
        dedicated / (1024 * 1024),
        shared / (1024 * 1024)
    );
    true
}

// In-process ownership

fn track_created(guid: GUID) -> bool {
    if !does_provenance_match(guid, "Sunshine virtual display publication") {
        return false;
    }
    let mut tracked = TRACKED.lock().unwrap();
    if !tracked.contains(&guid) {
        tracked.push(guid);
    }
    true
}

fn track_removed(guid: GUID) {
    get_leases().remove(&guid.to_u128());
    TRACKED.lock().unwrap().retain(|entry| *entry != guid);
    if let Some(state) = get_render_adapter().as_mut() {
        state.provenance.remove(&guid.to_u128());
    }
    if !clear_journal_entry(guid) {
        warn!(
            "Unable to clear protected virtual display recovery state for guid={}.",
            format_guid(&guid)
        );
    }
}

pub fn is_tracked(guid: GUID) -> bool {
    TRACKED.lock().unwrap().contains(&guid)
}

pub fn has_owned_displays() -> bool {
    !get_leases().is_empty()
}

fn update_lease_identity(guid: GUID, created: &Created) {
    if let Some(lease) = get_leases().get_mut(&guid.to_u128()) {
        lease.display_name = created.display_name.clone();
        lease.device_id = created.device_id.clone();
        lease.monitor_path = created.monitor_path.clone();
    }
}

/// Tracked displays with their exact lease device IDs
pub fn get_cleanup_targets() -> Vec<(GUID, String)> {
    let tracked = TRACKED.lock().unwrap().clone();
    tracked
        .into_iter()
        .filter_map(|guid| {
            get_lease(guid)
                .and_then(|lease| lease.device_id)
                .filter(|id| !id.is_empty())
                .map(|id| (guid, id))
        })
        .collect()
}

pub fn does_cleanup_target_match(guid: GUID, device_id: &str) -> bool {
    !device_id.is_empty()
        && is_tracked(guid)
        && get_lease(guid)
            .and_then(|lease| lease.device_id)
            .is_some_and(|id| id.eq_ignore_ascii_case(device_id))
}

pub fn remove_cleanup_target(guid: GUID, device_id: &str) -> bool {
    if device_id.is_empty() {
        return false;
    }
    let _operation = OPERATION.lock();
    does_cleanup_target_match(guid, device_id) && remove(guid)
}

fn adopt_existing_lease(
    transport: &Transport,
    guid: GUID,
    display_id: u64,
    created: &Created,
) -> bool {
    let guid_text = format_guid(&guid);
    if let Some(tracked) = get_lease(guid).filter(|lease| lease.display_id == display_id) {
        let fed = transport.feed_lease(&LeaseRequest::of(tracked.lease_id, LEASE_TIMEOUT_MS));
        if !fed.is_ok() {
            log_control_failure(
                "Sunshine virtual display lease feed during reuse",
                fed.status,
                fed.native_error,
            );
            return false;
        }
        update_lease_identity(guid, created);
        ensure_watchdog_for_lease(&Stop::default(), Recovery::RecoverDriver);
        info!(
            "Reused securely tracked Sunshine virtual display for guid={guid_text} display_id={display_id}."
        );
        return true;
    }
    let state = transport.query_display_state();
    if !state.is_ok() {
        log_control_failure(
            "Sunshine virtual display state query",
            state.status,
            state.native_error,
        );
        return false;
    }
    let Some(entry) = state
        .value
        .get_entries()
        .iter()
        .find(|entry| entry.kind == KIND_TEMPORARY && entry.display_id == display_id)
    else {
        warn!(
            "Sunshine virtual display reuse could not find display_id={display_id} in driver state."
        );
        return false;
    };
    if entry.lease_id == 0 {
        warn!(
            "Sunshine virtual display reuse found display_id={display_id} but no securely reclaimable ownership was available."
        );
        return false;
    }
    let lease = LeaseRequest::of(entry.lease_id, LEASE_TIMEOUT_MS);
    let query = transport.query_lease(&lease);
    if !query.is_ok() || query.value.lease_exists == 0 {
        if !query.is_ok() {
            log_control_failure(
                "Sunshine virtual display lease query",
                query.status,
                query.native_error,
            );
        }
        warn!(
            "Sunshine virtual display reuse found display_id={display_id} with an unavailable legacy lease."
        );
        return false;
    }
    let fed = transport.feed_lease(&lease);
    if !fed.is_ok() {
        log_control_failure(
            "Sunshine virtual display lease feed during reuse",
            fed.status,
            fed.native_error,
        );
        return false;
    }
    get_leases().insert(
        guid.to_u128(),
        Lease {
            display_id: entry.display_id,
            lease_id: entry.lease_id,
            display_name: created.display_name.clone(),
            device_id: created.device_id.clone(),
            monitor_path: created.monitor_path.clone(),
            owner: None,
        },
    );
    ensure_watchdog_for_lease(&Stop::default(), Recovery::RecoverDriver);
    info!(
        "Adopted existing Sunshine virtual display lease for guid={guid_text} display_id={}.",
        entry.display_id
    );
    true
}

// Windows' per-monitor DPI cache of the display's EDID identity

struct DpiSnapshot {
    prefix: String,
    sources: BTreeMap<String, u32>,
    value: u32,
}

fn get_dpi_prefix(display_id: u64) -> String {
    format!(
        "SDD{:04X}{}",
        get_product_code(display_id),
        get_serial_number(display_id)
    )
}

fn get_dpi_value(root: HKEY, name: &str) -> Option<u32> {
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let mut key = HKEY::default();
    if unsafe { RegOpenKeyExW(root, PCWSTR(wide.as_ptr()), None, KEY_QUERY_VALUE, &mut key) }
        != ERROR_SUCCESS
    {
        return None;
    }
    let (mut value, mut size) = (0u32, 4u32);
    let status = unsafe {
        RegGetValueW(
            key,
            PCWSTR::null(),
            w!("DpiValue"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    let _ = unsafe { RegCloseKey(key) };
    (status == ERROR_SUCCESS && size == 4).then_some(value)
}

fn get_dpi_keys(root: HKEY, prefix: &str) -> Vec<String> {
    let mut keys = Vec::new();
    vdbackend::for_each_dpi_key(root, prefix, |name| {
        keys.push(String::from_utf16_lossy(unsafe { name.as_wide() }));
        false
    });
    keys
}

fn read_dpi_snapshot(prefix: String) -> Option<DpiSnapshot> {
    let root = vdbackend::open_dpi_settings(REG_SAM_FLAGS(0))?;
    let mut sources = BTreeMap::new();
    let mut value: Option<u32> = None;
    let mut conflicting = false;
    for key in get_dpi_keys(root, &prefix) {
        if let Some(current) = get_dpi_value(root, &key) {
            if value.is_some_and(|value| value != current) {
                conflicting = true;
            } else {
                value = Some(current);
            }
            sources.entry(key).or_insert(current);
        }
    }
    let _ = unsafe { RegCloseKey(root) };
    if conflicting {
        info!(
            "Sunshine virtual display DPI: skipped cached value for {prefix} because matching settings disagree."
        );
        return None;
    }
    let value = value.filter(|_| !sources.is_empty())?;
    Some(DpiSnapshot {
        prefix,
        sources,
        value,
    })
}

fn is_dpi_snapshot_current(root: HKEY, snapshot: &DpiSnapshot) -> bool {
    snapshot
        .sources
        .iter()
        .all(|(key, &value)| get_dpi_value(root, key) == Some(value))
}

fn apply_dpi_snapshot(snapshot: &DpiSnapshot) -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    let Some(root) = vdbackend::open_dpi_settings(KEY_QUERY_VALUE) else {
        return false;
    };
    if !is_dpi_snapshot_current(root, snapshot) {
        let _ = unsafe { RegCloseKey(root) };
        info!(
            "Sunshine virtual display DPI: skipped stale cached value for {} because the source setting changed.",
            snapshot.prefix
        );
        return false;
    }
    let mut applied = false;
    for key in get_dpi_keys(root, &snapshot.prefix) {
        let wide: Vec<u16> = key.encode_utf16().chain([0]).collect();
        let mut subkey = HKEY::default();
        if unsafe {
            RegOpenKeyExW(
                root,
                PCWSTR(wide.as_ptr()),
                None,
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                &mut subkey,
            )
        } != ERROR_SUCCESS
        {
            continue;
        }
        let mut status = ERROR_SUCCESS;
        if get_dpi_value(root, &key) != Some(snapshot.value) {
            if !is_dpi_snapshot_current(root, snapshot) {
                let _ = unsafe { RegCloseKey(subkey) };
                break;
            }
            status = unsafe {
                RegSetValueExW(
                    subkey,
                    w!("DpiValue"),
                    None,
                    REG_DWORD,
                    Some(&snapshot.value.to_ne_bytes()),
                )
            };
        }
        let _ = unsafe { RegCloseKey(subkey) };
        applied |= status == ERROR_SUCCESS;
    }
    let _ = unsafe { RegCloseKey(root) };
    if applied {
        println!(
            "[SunshineVirtualDisplay] Applied cached virtual display DPI value: {} ({})",
            snapshot.value, snapshot.prefix
        );
    }
    applied
}

// DisplayConfig

#[derive(Clone, Copy)]
struct Target {
    adapter: LUID,
    id: u32,
}

impl Target {
    fn is_of(self, path: &DISPLAYCONFIG_PATH_INFO) -> bool {
        path.targetInfo.adapterId == self.adapter && path.targetInfo.id == self.id
    }
}

struct ConfigQuery {
    paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    modes: Vec<DISPLAYCONFIG_MODE_INFO>,
    virtual_mode_aware: bool,
}

fn are_sizes_sane(paths: u32, modes: u32) -> bool {
    paths <= MAX_PATHS && modes <= MAX_MODES
}

static LAST_BUFFER_SIZES: AtomicU64 = AtomicU64::new(u64::MAX);

fn query_display_config(flags: QUERY_DISPLAY_CONFIG_FLAGS) -> Result<ConfigQuery, u32> {
    let (mut path_count, mut mode_count) = (0, 0);
    let status = unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) };
    if status != ERROR_SUCCESS {
        return Err(status.0);
    }
    if !are_sizes_sane(path_count, mode_count) {
        warn!(
            "DisplayConfig reported an implausible buffer size (flags={}, paths={path_count}, modes={mode_count}).",
            flags.0
        );
        return Err(ERROR_INVALID_DATA.0);
    }
    // The activation retry loop queries every 50 ms: only a changed topology size is reported
    let sizes = (u64::from(path_count) << 32) | u64::from(mode_count);
    if LAST_BUFFER_SIZES.swap(sizes, Ordering::Relaxed) != sizes {
        debug!(
            "DisplayConfig query flags={} paths={path_count} modes={mode_count}.",
            flags.0
        );
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    let mut status = ERROR_SUCCESS;
    for _ in 0..4 {
        let (mut queried_paths, mut queried_modes) = (paths.len() as u32, modes.len() as u32);
        let mut topology = DISPLAYCONFIG_TOPOLOGY_ID::default();
        status = unsafe {
            QueryDisplayConfig(
                flags,
                &mut queried_paths,
                if queried_paths == 0 {
                    ptr::null_mut()
                } else {
                    paths.as_mut_ptr()
                },
                &mut queried_modes,
                if queried_modes == 0 {
                    ptr::null_mut()
                } else {
                    modes.as_mut_ptr()
                },
                (flags.0 & QDC_DATABASE_CURRENT.0 != 0).then_some(&raw mut topology),
            )
        };
        if status == ERROR_SUCCESS {
            if !are_sizes_sane(queried_paths, queried_modes) {
                return Err(ERROR_INVALID_DATA.0);
            }
            paths.truncate(queried_paths as usize);
            modes.truncate(queried_modes as usize);
            return Ok(ConfigQuery {
                paths,
                modes,
                virtual_mode_aware: flags.0 & QDC_VIRTUAL_MODE_AWARE.0 != 0,
            });
        }
        if status != ERROR_INSUFFICIENT_BUFFER || !are_sizes_sane(queried_paths, queried_modes) {
            return Err(status.0);
        }
        paths.resize(
            (queried_paths as usize).max(paths.len() + 1),
            DISPLAYCONFIG_PATH_INFO::default(),
        );
        modes.resize(
            (queried_modes as usize).max(modes.len() + 1),
            DISPLAYCONFIG_MODE_INFO::default(),
        );
    }
    Err(status.0)
}

fn query_all_display_config() -> Result<ConfigQuery, u32> {
    query_display_config(QDC_ALL_PATHS | QDC_VIRTUAL_MODE_AWARE)
        .or_else(|_| query_display_config(QDC_ALL_PATHS))
}

fn get_source_mode_index(
    path: &DISPLAYCONFIG_PATH_INFO,
    virtual_mode_aware: bool,
) -> Option<usize> {
    let index = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
    if virtual_mode_aware {
        let index = index >> 16;
        (index != 0xffff).then_some(index as usize)
    } else {
        (index != DISPLAYCONFIG_PATH_MODE_IDX_INVALID).then_some(index as usize)
    }
}

fn get_source_mode<'a>(
    query: &'a ConfigQuery,
    path: &DISPLAYCONFIG_PATH_INFO,
) -> Option<&'a DISPLAYCONFIG_MODE_INFO> {
    get_source_mode_index(path, query.virtual_mode_aware)
        .and_then(|index| query.modes.get(index))
        .filter(|mode| mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
}

fn get_next_extended_position(query: &ConfigQuery) -> POINTL {
    let right_edge = query
        .paths
        .iter()
        .filter(|path| vdisplay::is_active(path))
        .filter_map(|path| get_source_mode(query, path))
        .map(|mode| {
            let mode = unsafe { mode.Anonymous.sourceMode };
            i64::from(mode.position.x) + i64::from(mode.width)
        })
        .fold(0, i64::max);
    POINTL {
        x: right_edge.min(i64::from(i32::MAX)) as i32,
        y: 0,
    }
}

fn get_origin(query: &ConfigQuery, target: Target) -> Option<POINTL> {
    query
        .paths
        .iter()
        .filter(|path| target.is_of(path))
        .find_map(|path| {
            get_source_mode(query, path)
                .filter(|mode| {
                    mode.id == path.sourceInfo.id && mode.adapterId == path.sourceInfo.adapterId
                })
                .map(|mode| unsafe { mode.Anonymous.sourceMode.position })
        })
}

/// QDC_ALL_PATHS can expose temporary state: the target's persisted origin, when Windows saved one
fn get_retained_origin(query: &ConfigQuery, target: Target) -> POINTL {
    query_display_config(QDC_DATABASE_CURRENT | QDC_VIRTUAL_MODE_AWARE)
        .ok()
        .and_then(|saved| get_origin(&saved, target))
        .or_else(|| get_origin(query, target))
        .unwrap_or_else(|| get_next_extended_position(query))
}

enum Activation {
    Retry,
    AlreadyActive,
    Activate(usize),
}

fn get_source_key(path: &DISPLAYCONFIG_PATH_INFO) -> (LUID, u32) {
    (path.sourceInfo.adapterId, path.sourceInfo.id)
}

fn plan_activation(paths: &[DISPLAYCONFIG_PATH_INFO], target: Target) -> Activation {
    if paths
        .iter()
        .any(|path| target.is_of(path) && vdisplay::is_active(path))
    {
        return Activation::AlreadyActive;
    }
    // QDC_ALL_PATHS pairs the target with every source on its adapter: one no retained active
    // path occupies, since a source in two clone groups is rejected outright
    let candidates = paths
        .iter()
        .enumerate()
        .filter(|(_, path)| target.is_of(path) && path.targetInfo.targetAvailable.as_bool());
    let mut first = None;
    for (index, path) in candidates {
        first.get_or_insert(index);
        let in_use = paths.iter().any(|other| {
            vdisplay::is_active(other)
                && !target.is_of(other)
                && get_source_key(other) == get_source_key(path)
        });
        if !in_use {
            return Activation::Activate(index);
        }
    }
    first.map_or(Activation::Retry, Activation::Activate)
}

fn create_signal_info(
    width: u32,
    height: u32,
    refresh_millihz: u32,
) -> DISPLAYCONFIG_VIDEO_SIGNAL_INFO {
    let mut signal = DISPLAYCONFIG_VIDEO_SIGNAL_INFO {
        pixelRate: u64::from(width) * u64::from(height) * u64::from(refresh_millihz) / 1000,
        hSyncFreq: DISPLAYCONFIG_RATIONAL {
            Numerator: (u64::from(refresh_millihz) * u64::from(height)).min(u64::from(u32::MAX))
                as u32,
            Denominator: 1000,
        },
        vSyncFreq: DISPLAYCONFIG_RATIONAL {
            Numerator: refresh_millihz,
            Denominator: 1000,
        },
        scanLineOrdering: DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE,
        ..Default::default()
    };
    signal.activeSize.cx = width;
    signal.activeSize.cy = height;
    signal.totalSize = signal.activeSize;
    // videoStandard 255, vSyncFreqDivider 1
    signal.Anonymous.AdditionalSignalInfo._bitfield = 255 | (1 << 16);
    signal
}

fn activate_once_inner(target: Target, width: u32, height: u32, refresh_millihz: u32) -> u32 {
    if width == 0 || height == 0 || refresh_millihz == 0 {
        return ERROR_INVALID_PARAMETER.0;
    }
    let query = match query_all_display_config() {
        Ok(query) => query,
        Err(error) => return error,
    };
    let Activation::Activate(index) = plan_activation(&query.paths, target) else {
        return match plan_activation(&query.paths, target) {
            Activation::AlreadyActive => ERROR_SUCCESS.0,
            _ => ERROR_NOT_FOUND.0,
        };
    };
    let retained: Vec<DISPLAYCONFIG_PATH_INFO> = query
        .paths
        .iter()
        .filter(|path| !target.is_of(path) && vdisplay::is_active(path))
        .copied()
        .collect();
    let mut requested = query.paths[index];
    requested.flags |= DISPLAYCONFIG_PATH_ACTIVE;
    requested.targetInfo.targetAvailable = TRUE;
    requested.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL {
        Numerator: refresh_millihz,
        Denominator: 1000,
    };
    requested.targetInfo.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
    let mut base_modes = query.modes.clone();
    let source_index = base_modes.len() as u32;
    let mut source_mode = DISPLAYCONFIG_MODE_INFO {
        infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
        id: requested.sourceInfo.id,
        adapterId: requested.sourceInfo.adapterId,
        ..Default::default()
    };
    source_mode.Anonymous.sourceMode.width = width;
    source_mode.Anonymous.sourceMode.height = height;
    source_mode.Anonymous.sourceMode.pixelFormat = DISPLAYCONFIG_PIXELFORMAT_32BPP;
    source_mode.Anonymous.sourceMode.position = get_retained_origin(&query, target);
    base_modes.push(source_mode);
    // A hand-built signal can't match a timing the target advertises: Windows picks the mode
    // first, the synthesized one is the fallback
    let apply = |supply_target_mode: bool| -> u32 {
        let mut paths = retained.clone();
        let mut modes = base_modes.clone();
        let mut path = requested;
        let target_index = modes.len() as u32;
        if supply_target_mode {
            let mut mode = DISPLAYCONFIG_MODE_INFO {
                infoType: DISPLAYCONFIG_MODE_INFO_TYPE_TARGET,
                id: path.targetInfo.id,
                adapterId: path.targetInfo.adapterId,
                ..Default::default()
            };
            mode.Anonymous.targetMode.targetVideoSignalInfo =
                create_signal_info(width, height, refresh_millihz);
            modes.push(mode);
        }
        if query.virtual_mode_aware {
            // The clone group stays DISPLAYCONFIG_PATH_CLONE_GROUP_INVALID: mixing valid IDs with it
            // is ERROR_INVALID_PARAMETER, and the target extends the desktop
            path.sourceInfo.Anonymous.modeInfoIdx = 0xffff | (source_index << 16);
            let target_mode = if supply_target_mode {
                target_index
            } else {
                0xffff
            };
            path.targetInfo.Anonymous.modeInfoIdx = 0xffff | (target_mode << 16);
        } else {
            path.sourceInfo.Anonymous.modeInfoIdx = source_index;
            path.targetInfo.Anonymous.modeInfoIdx = if supply_target_mode {
                target_index
            } else {
                DISPLAYCONFIG_PATH_MODE_IDX_INVALID
            };
        }
        paths.push(path);
        let Some(_scope) = try_mutation() else {
            return ERROR_BUSY.0;
        };
        let flags = SDC_APPLY
            | SDC_USE_SUPPLIED_DISPLAY_CONFIG
            | SDC_ALLOW_CHANGES
            | if query.virtual_mode_aware {
                SDC_VIRTUAL_MODE_AWARE
            } else {
                SET_DISPLAY_CONFIG_FLAGS(0)
            };
        unsafe { SetDisplayConfig(Some(&paths), Some(&modes), flags) as u32 }
    };
    let mut result = apply(false);
    if result != 0 {
        debug!(
            "Exact virtual display activation: OS-selected target timing was refused (error={}); retrying with an explicit mode descriptor.",
            result as i32
        );
        result = apply(true);
    }
    if result != 0 {
        return result;
    }
    match query_all_display_config() {
        Err(error) => error,
        Ok(verified) => match plan_activation(&verified.paths, target) {
            Activation::AlreadyActive => ERROR_SUCCESS.0,
            _ => ERROR_RETRY.0,
        },
    }
}

fn activate_once(target: Target, width: u32, height: u32, refresh_millihz: u32) -> u32 {
    let result = activate_once_inner(target, width, height, refresh_millihz);
    if result == 0 {
        return result;
    }
    let Some(token) = get_user_token(true) else {
        return result;
    };
    impersonate(&token, || {
        activate_once_inner(target, width, height, refresh_millihz)
    })
    .unwrap_or_else(|| {
        debug!("Exact virtual display activation: impersonation failed.");
        result
    })
}

/// Activates the driver's exact target so names and mode data resolve
fn activate(target: Target, width: u32, height: u32, refresh_millihz: u32, stop: &Stop) -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    let deadline = Instant::now() + ENUMERATION_TIMEOUT;
    let mut result;
    loop {
        if stop.is_stopped() {
            return false;
        }
        result = activate_once(target, width, height, refresh_millihz);
        if result == 0 {
            debug!(
                "Activated exact Sunshine virtual display target {} on adapter {}:{}.",
                target.id, target.adapter.HighPart, target.adapter.LowPart
            );
            return true;
        }
        if stop.wait(READINESS_POLL_INTERVAL) {
            return false;
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    error!(
        "Unable to activate exact Sunshine virtual display target {} on adapter {}:{} (error={}).",
        target.id, target.adapter.HighPart, target.adapter.LowPart, result as i32
    );
    false
}

struct AdvancedColor {
    supported: bool,
    active: bool,
    limited_by_policy: bool,
    hdr_supported: bool,
    hdr_enabled: bool,
    color_encoding: i32,
    bits_per_color_channel: u32,
    active_color_mode: u32,
}

impl AdvancedColor {
    fn describe(&self) -> String {
        format!(
            "supported={} active={} limited_by_policy={} hdr_supported={} hdr_enabled={} active_color_mode={} color_encoding={} bits_per_color_channel={}",
            self.supported,
            self.active,
            self.limited_by_policy,
            self.hdr_supported,
            self.hdr_enabled,
            self.active_color_mode,
            self.color_encoding,
            self.bits_per_color_channel
        )
    }
}

#[repr(C)]
struct AdvancedColorInfo2 {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    value: u32,
    color_encoding: i32,
    bits_per_color_channel: u32,
    active_color_mode: u32,
}

#[repr(C)]
struct SetHdrState {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    value: u32,
}

fn create_header<T>(
    kind: DISPLAYCONFIG_DEVICE_INFO_TYPE,
    target: Target,
) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: kind,
        size: size_of::<T>() as u32,
        adapterId: target.adapter,
        id: target.id,
    }
}

fn query_advanced_color_inner(target: Target) -> Option<AdvancedColor> {
    let mut info = AdvancedColorInfo2 {
        // DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO_2
        header: create_header::<AdvancedColorInfo2>(DISPLAYCONFIG_DEVICE_INFO_TYPE(15), target),
        value: 0,
        color_encoding: 0,
        bits_per_color_channel: 0,
        active_color_mode: 0,
    };
    let result = unsafe { DisplayConfigGetDeviceInfo(&mut info.header) };
    if result == 0 {
        let bit = |index: u32| info.value & (1 << index) != 0;
        return Some(AdvancedColor {
            supported: bit(0),
            active: bit(1),
            limited_by_policy: bit(3),
            hdr_supported: bit(4),
            hdr_enabled: bit(5),
            color_encoding: info.color_encoding,
            bits_per_color_channel: info.bits_per_color_channel,
            active_color_mode: info.active_color_mode,
        });
    }
    debug!(
        "Advanced color v2 query failed for Sunshine virtual display target {} (error={result}); falling back to legacy query.",
        target.id
    );
    let mut legacy = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
        header: create_header::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>(
            DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
            target,
        ),
        ..Default::default()
    };
    let result = unsafe { DisplayConfigGetDeviceInfo(&mut legacy.header) };
    if result != 0 {
        debug!(
            "Advanced color query failed for Sunshine virtual display target {} (error={result}).",
            target.id
        );
        return None;
    }
    let value = unsafe { legacy.Anonymous.value };
    let enabled = value & 2 != 0;
    Some(AdvancedColor {
        supported: value & 1 != 0,
        active: enabled,
        limited_by_policy: value & 8 != 0,
        hdr_supported: false,
        hdr_enabled: enabled,
        color_encoding: legacy.colorEncoding.0,
        bits_per_color_channel: legacy.bitsPerColorChannel,
        active_color_mode: 0,
    })
}

fn set_hdr_state_inner(target: Target, enabled: bool) -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    let state = SetHdrState {
        // DISPLAYCONFIG_DEVICE_INFO_SET_HDR_STATE
        header: create_header::<SetHdrState>(DISPLAYCONFIG_DEVICE_INFO_TYPE(16), target),
        value: u32::from(enabled),
    };
    let result = unsafe { DisplayConfigSetDeviceInfo(&state.header) };
    if result != 0 {
        debug!(
            "HDR set failed for Sunshine virtual display target {} enabled={} (error={result}).",
            target.id, enabled
        );
    }
    result == 0
}

fn set_advanced_color_inner(target: Target, enabled: bool) -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    let mut state = DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE {
        header: create_header::<DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE>(
            DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE,
            target,
        ),
        ..Default::default()
    };
    state.Anonymous.value = u32::from(enabled);
    let result = unsafe { DisplayConfigSetDeviceInfo(&state.header) };
    if result != 0 {
        debug!(
            "Advanced color set failed for Sunshine virtual display target {} enabled={} (error={result}).",
            target.id, enabled
        );
    }
    result == 0
}

/// Retries as the console user: DisplayConfig needs the user's session when running as SYSTEM
fn retry_impersonated<R>(label: &str, failed: R, function: impl Fn() -> R) -> R {
    let Some(token) = get_user_token(true) else {
        debug!("{label}: unable to retrieve user token.");
        return failed;
    };
    impersonate(&token, function).unwrap_or_else(|| {
        debug!("{label}: impersonation failed.");
        failed
    })
}

fn query_advanced_color(target: Target) -> Option<AdvancedColor> {
    query_advanced_color_inner(target).or_else(|| {
        retry_impersonated("Advanced color query", None, || {
            query_advanced_color_inner(target)
        })
    })
}

fn set_advanced_color(target: Target, enabled: bool) -> bool {
    set_advanced_color_inner(target, enabled)
        || retry_impersonated("Advanced color set", false, || {
            set_advanced_color_inner(target, enabled)
        })
}

fn set_hdr_state(target: Target, enabled: bool) -> bool {
    set_hdr_state_inner(target, enabled)
        || retry_impersonated("HDR set", false, || set_hdr_state_inner(target, enabled))
}

fn request_hdr10(target: Target, stop: &Stop) -> bool {
    if stop.is_stopped() {
        return false;
    }
    let hdr_set = set_hdr_state(target, true);
    if !hdr_set {
        debug!(
            "Sunshine virtual display HDR: SET_HDR_STATE was not accepted for target {}; trying Advanced Color state.",
            target.id
        );
    }
    let advanced_set = set_advanced_color(target, true);
    if !advanced_set {
        debug!(
            "Sunshine virtual display HDR: SET_ADVANCED_COLOR_STATE was not accepted for target {}.",
            target.id
        );
    }
    if !hdr_set && !advanced_set {
        warn!(
            "Sunshine virtual display HDR: failed to request HDR/Advanced Color for target {}.",
            target.id
        );
        return false;
    }
    if stop.is_stopped() {
        return false;
    }
    let deadline = Instant::now() + HDR_ACTIVATION_TIMEOUT;
    loop {
        if stop.is_stopped() {
            return false;
        }
        if let Some(info) = query_advanced_color(target) {
            debug!(
                "Sunshine virtual display HDR: target={} {}",
                target.id,
                info.describe()
            );
            if info.supported
                && info.hdr_supported
                && info.hdr_enabled
                && !info.limited_by_policy
                && info.bits_per_color_channel >= 10
            {
                return true;
            }
        }
        if stop.wait(Duration::from_millis(50)) {
            return false;
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    warn!(
        "Sunshine virtual display HDR: Windows did not report HDR support/enabled at 10-bit for target {} after activation request.",
        target.id
    );
    false
}

/// A stable identity can keep Windows' HDR setting from an earlier HDR stream: an SDR stream
/// resets it before the session helper snapshots it
fn reset_hdr_for_sdr(target: Target, hdr_requested: Option<bool>, stop: &Stop) -> bool {
    if hdr_requested != Some(false) || stop.is_stopped() {
        return false;
    }
    if let Some(info) = query_advanced_color(target) {
        debug!(
            "Sunshine virtual display SDR: target={} {}",
            target.id,
            info.describe()
        );
        if !info.hdr_enabled {
            return true;
        }
    }
    let hdr_reset = set_hdr_state(target, false);
    let mut advanced_reset = false;
    if !hdr_reset {
        debug!(
            "Sunshine virtual display SDR: SET_HDR_STATE was not accepted for target {}; trying Advanced Color state.",
            target.id
        );
        advanced_reset = set_advanced_color(target, false);
    }
    if !hdr_reset && !advanced_reset {
        warn!(
            "Sunshine virtual display SDR: failed to reset HDR state for target {}; deferring to the display helper.",
            target.id
        );
        return false;
    }
    if stop.is_stopped() {
        return false;
    }
    let deadline = Instant::now() + HDR_ACTIVATION_TIMEOUT;
    loop {
        if stop.is_stopped() {
            return false;
        }
        if query_advanced_color(target).is_some_and(|info| !info.hdr_enabled) {
            return true;
        }
        if stop.wait(Duration::from_millis(50)) {
            return false;
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    warn!(
        "Sunshine virtual display SDR: Windows still reports HDR enabled for target {} after the reset request; deferring to the display helper.",
        target.id
    );
    false
}

#[derive(Clone, Default)]
struct ConfigIdentity {
    source_name: Option<String>,
    monitor_path: Option<String>,
}

impl ConfigIdentity {
    fn has_name(&self) -> bool {
        self.source_name.is_some() || self.monitor_path.is_some()
    }

    fn get_name(&self) -> Option<String> {
        self.source_name
            .clone()
            .or_else(|| self.monitor_path.clone())
    }
}

fn query_identity_inner(target: Target) -> Option<ConfigIdentity> {
    // QueryDisplayConfig rejects QDC_DATABASE_CURRENT without a topology ID
    let flags = QDC_VIRTUAL_MODE_AWARE | QDC_DATABASE_CURRENT;
    let (mut path_count, mut mode_count) = (0, 0);
    if unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) }
        != ERROR_SUCCESS
    {
        return None;
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    if unsafe {
        QueryDisplayConfig(
            flags,
            &mut path_count,
            if path_count == 0 {
                ptr::null_mut()
            } else {
                paths.as_mut_ptr()
            },
            &mut mode_count,
            if mode_count == 0 {
                ptr::null_mut()
            } else {
                modes.as_mut_ptr()
            },
            None,
        )
    } != ERROR_SUCCESS
    {
        return None;
    }
    let path = paths[..path_count as usize]
        .iter()
        .find(|path| target.is_of(path))?;
    let non_empty = |s: String| Some(s).filter(|s| !s.is_empty());
    let name = get_target_name(path);
    Some(ConfigIdentity {
        source_name: get_source_name(path).and_then(non_empty),
        monitor_path: name.and_then(|name| non_empty(to_utf8(&name.monitorDevicePath))),
    })
}

fn query_identity(target: Target) -> Option<ConfigIdentity> {
    query_identity_inner(target).or_else(|| {
        retry_impersonated("query_display_config_identity", None, || {
            query_identity_inner(target)
        })
    })
}

fn wait_for_identity(target: Target, timeout: Duration, stop: &Stop) -> Option<ConfigIdentity> {
    if stop.is_stopped() {
        return None;
    }
    let deadline = Instant::now() + timeout;
    loop {
        if stop.is_stopped() {
            return None;
        }
        if let Some(identity) = query_identity(target).filter(ConfigIdentity::has_name) {
            return Some(identity);
        }
        if stop.wait(Duration::from_millis(50)) {
            return None;
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    if stop.is_stopped() {
        return None;
    }
    query_identity(target)
}

/// Printable ASCII of the client's name without trailing spaces, else "Vibeshine"
fn create_display_name(client_name: Option<&str>) -> [u8; vdcontrol::DISPLAY_NAME_CHARS] {
    let mut name = [0u8; vdcontrol::DISPLAY_NAME_CHARS];
    let source = client_name
        .filter(|name| !name.is_empty())
        .unwrap_or("Vibeshine");
    let printable = source
        .bytes()
        .filter(|byte| (0x20..=0x7e).contains(byte))
        .take(name.len() - 1);
    let mut length = 0;
    for (slot, byte) in name.iter_mut().zip(printable) {
        *slot = byte;
        length += 1;
    }
    while length > 0 && name[length - 1] == b' ' {
        length -= 1;
        name[length] = 0;
    }
    if length == 0 {
        name[..9].copy_from_slice(b"Vibeshine");
    }
    name
}

fn resolve_monitor_path_for_device_id(device_id: &str) -> Option<String> {
    if device_id.is_empty() {
        return None;
    }
    vdisplay::enumerate_devices()
        .into_iter()
        .find(|device| {
            device.device_id.eq_ignore_ascii_case(device_id) && !device.monitor_path.is_empty()
        })
        .map(|device| device.monitor_path)
}

/// A supplied device ID is authoritative: a GDI name may already belong to a peer
fn resolve_monitor_path_once(
    display_name: Option<&str>,
    device_id: Option<&str>,
    client_name: Option<&str>,
) -> Option<String> {
    match device_id.filter(|id| !id.is_empty()) {
        Some(id) => resolve_monitor_path_for_device_id(id),
        None => find_monitor_path(display_name, None, client_name),
    }
}

pub fn resolve_monitor_path(
    display_name: Option<&str>,
    device_id: Option<&str>,
    attempts: u32,
    delay: Duration,
    stop: &Stop,
) -> Option<String> {
    retry_as_user(attempts, delay, stop, || {
        resolve_monitor_path_once(display_name, device_id, None)
    })
}

fn get_device_name(device: Device) -> Option<String> {
    [device.display_name, device.device_id]
        .into_iter()
        .find(|name| !name.is_empty())
}

fn resolve_name_for_client(client_name: Option<&str>) -> Option<String> {
    let client_name = client_name.filter(|name| !name.is_empty())?;
    let mut fallback = None;
    for device in enumerate_sunshine() {
        if device.friendly_name.is_empty()
            || !device.friendly_name.eq_ignore_ascii_case(client_name)
        {
            continue;
        }
        let active = device.resolution.is_some();
        let name = get_device_name(device);
        if active && name.is_some() {
            return name;
        }
        fallback = fallback.or(name);
    }
    fallback
}

fn resolve_name_for_device_id(device_id: &str) -> Option<String> {
    if device_id.is_empty() {
        return None;
    }
    enumerate_sunshine()
        .find(|device| {
            !device.device_id.is_empty() && device.device_id.eq_ignore_ascii_case(device_id)
        })
        .and_then(get_device_name)
}

fn is_gdi_name(name: &str) -> bool {
    name.starts_with(r"\\.\")
}

// The recovery journal: the owner capabilities of the displays this host created, protected
// with DPAPI, so a restarted process can securely reclaim them

#[derive(Clone)]
struct JournalEntry {
    guid: GUID,
    display_id: u64,
    owner: OwnerCapability,
    active: bool,
}

enum Journal {
    Missing,
    Loaded(Vec<JournalEntry>),
    Failed,
}

fn get_private_directory() -> Option<PathBuf> {
    let mut directory = String::new();
    unsafe {
        (host().get_private_directory)((&raw mut directory).cast(), crate::apps::write_string)
    }
    .then(|| PathBuf::from(directory))
}

fn get_journal_path() -> Option<PathBuf> {
    get_private_directory().map(|directory| directory.join("virtual_display_recovery.dat"))
}

fn to_wide(path: &std::path::Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn create_file(
    path: &[u16],
    access: u32,
    share: FILE_SHARE_MODE,
    disposition: windows::Win32::Storage::FileSystem::FILE_CREATION_DISPOSITION,
    flags: windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES,
) -> Result<OwnedHandle, u32> {
    unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            access,
            share,
            None,
            disposition,
            flags,
            None,
        )
    }
    .map(own)
    .map_err(|_| get_last_error())
}

/// Another process owning the journal must never have its displays touched
fn ensure_process_ownership() -> bool {
    let mut lock = PROCESS_LOCK.lock().unwrap();
    if lock.is_some() {
        return true;
    }
    let Some(directory) = get_private_directory() else {
        return false;
    };
    let file = match create_file(
        &to_wide(&directory.join("virtual_display_recovery.lock")),
        (GENERIC_READ | GENERIC_WRITE).0,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        OPEN_ALWAYS,
        FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED,
    ) {
        Ok(file) => file,
        Err(error) => {
            error!("Unable to open virtual display ownership lock (error={error}).");
            return false;
        }
    };
    let mut overlapped = OVERLAPPED::default();
    if unsafe {
        LockFileEx(
            borrow(&file),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            None,
            1,
            0,
            &mut overlapped,
        )
    }
    .is_err()
    {
        warn!(
            "Another Vibeshine process owns virtual display recovery state (error={}).",
            get_last_error()
        );
        return false;
    }
    *lock = Some(file);
    true
}

fn get_entropy() -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: JOURNAL_ENTROPY.len() as u32,
        pbData: JOURNAL_ENTROPY.as_ptr().cast_mut(),
    }
}

/// Copies and wipes DPAPI's output
fn take_blob(blob: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    let data = unsafe { std::slice::from_raw_parts_mut(blob.pbData, blob.cbData as usize) };
    let copy = data.to_vec();
    data.fill(0);
    let _ = unsafe { LocalFree(Some(HLOCAL(blob.pbData.cast()))) };
    copy
}

fn protect(plaintext: &[u8]) -> Option<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: plaintext.len() as u32,
        pbData: plaintext.as_ptr().cast_mut(),
    };
    let entropy = get_entropy();
    let mut output = CRYPT_INTEGER_BLOB::default();
    if unsafe {
        CryptProtectData(
            &input,
            w!("Vibeshine virtual display recovery"),
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    }
    .is_err()
    {
        error!(
            "DPAPI failed to protect virtual display recovery state (error={}).",
            get_last_error()
        );
        return None;
    }
    Some(take_blob(output))
}

fn unprotect(ciphertext: &[u8]) -> Option<Vec<u8>> {
    if ciphertext.is_empty() {
        return None;
    }
    let input = CRYPT_INTEGER_BLOB {
        cbData: ciphertext.len() as u32,
        pbData: ciphertext.as_ptr().cast_mut(),
    };
    let entropy = get_entropy();
    let mut output = CRYPT_INTEGER_BLOB::default();
    let mut description = PWSTR::null();
    if unsafe {
        CryptUnprotectData(
            &input,
            Some(&mut description),
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    }
    .is_err()
    {
        error!(
            "DPAPI failed to unprotect virtual display recovery state (error={}).",
            get_last_error()
        );
        return None;
    }
    if !description.is_null() {
        let _ = unsafe { LocalFree(Some(HLOCAL(description.0.cast()))) };
    }
    Some(take_blob(output))
}

static JOURNAL_SEQUENCE: AtomicU32 = AtomicU32::new(0);

fn write_atomically(target: &std::path::Path, contents: &[u8]) -> bool {
    let mut temporary = target.as_os_str().to_owned();
    temporary.push(format!(
        ".tmp.{}.{}",
        unsafe { GetCurrentProcessId() },
        JOURNAL_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let temporary = to_wide(std::path::Path::new(&temporary));
    let file = match create_file(
        &temporary,
        GENERIC_WRITE.0,
        FILE_SHARE_MODE(0),
        CREATE_NEW,
        FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED | FILE_FLAG_WRITE_THROUGH,
    ) {
        Ok(file) => file,
        Err(error) => {
            error!("Unable to create temporary virtual display recovery file (error={error}).");
            return false;
        }
    };
    let mut written = 0;
    let wrote = unsafe { WriteFile(borrow(&file), Some(contents), Some(&mut written), None) }
        .is_ok()
        && written as usize == contents.len()
        && unsafe { FlushFileBuffers(borrow(&file)) }.is_ok();
    let write_error = if wrote { 0 } else { get_last_error() };
    drop(file);
    if !wrote {
        let _ = unsafe { DeleteFileW(PCWSTR(temporary.as_ptr())) };
        error!("Unable to durably write virtual display recovery state (error={write_error}).");
        return false;
    }
    let target = to_wide(target);
    if unsafe {
        MoveFileExW(
            PCWSTR(temporary.as_ptr()),
            PCWSTR(target.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .is_err()
    {
        let error = get_last_error();
        let _ = unsafe { DeleteFileW(PCWSTR(temporary.as_ptr())) };
        error!("Unable to atomically replace virtual display recovery state (error={error}).");
        return false;
    }
    true
}

fn save_journal(entries: &[JournalEntry]) -> bool {
    if entries.len() > vdcontrol::MAX_DISPLAY_STATE_ENTRIES {
        error!("Refusing to persist too many virtual display recovery entries.");
        return false;
    }
    let Some(path) = get_journal_path() else {
        return false;
    };
    // The keys in nlohmann::json's sorted order
    let entries: Vec<Value> = entries
        .iter()
        .map(|entry| {
            json!({
                "display_id": entry.display_id.to_string(),
                "guid": format_guid(&entry.guid),
                "owner_capability": hex::encode(entry.owner),
                "phase": if entry.active { "active" } else { "prepared" },
            })
        })
        .collect();
    let mut document = Map::new();
    document.insert("entries".into(), Value::Array(entries));
    document.insert("version".into(), json!(1));
    let mut plaintext = Value::Object(document).to_string().into_bytes();
    let ciphertext = protect(&plaintext);
    plaintext.fill(0);
    ciphertext.is_some_and(|ciphertext| write_atomically(&path, &ciphertext))
}

/// uuid_t::parse_raw: the bytes in memory order
fn parse_raw_guid(text: &str) -> Option<GUID> {
    let bytes = text.as_bytes();
    if bytes.len() != 36 || [8, 13, 18, 23].iter().any(|&index| bytes[index] != b'-') {
        return None;
    }
    let hex: String = text.chars().filter(|&c| c != '-').collect();
    let raw: [u8; 16] = hex::decode(hex).ok()?.try_into().ok()?;
    Some(unsafe { mem::transmute::<[u8; 16], GUID>(raw) })
}

fn parse_entry(entry: &Value) -> Result<(String, JournalEntry), &'static str> {
    let get = |key: &str| entry.get(key).and_then(Value::as_str);
    let (Some(guid_text), Some(display_id), Some(owner), Some(phase)) = (
        get("guid"),
        get("display_id"),
        get("owner_capability"),
        get("phase"),
    ) else {
        return Err("Virtual display recovery entry is malformed.");
    };
    let invalid = "Virtual display recovery entry failed validation.";
    let guid = parse_raw_guid(guid_text).ok_or(invalid)?;
    let display_id = Some(display_id)
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|id| id.parse::<u64>().ok())
        .filter(|&id| id != 0 && id == get_display_id(guid))
        .ok_or(invalid)?;
    let owner: OwnerCapability = Some(owner)
        .filter(|owner| owner.len() == 64)
        .and_then(|owner| hex::decode(owner).ok())
        .and_then(|owner| owner.try_into().ok())
        .filter(|owner: &OwnerCapability| owner.iter().any(|&b| b != 0))
        .ok_or(invalid)?;
    let active = match phase {
        "active" => true,
        "prepared" => false,
        _ => return Err(invalid),
    };
    Ok((
        guid_text.to_owned(),
        JournalEntry {
            guid,
            display_id,
            owner,
            active,
        },
    ))
}

fn load_journal() -> Journal {
    let Some(path) = get_journal_path() else {
        return Journal::Failed;
    };
    let file = match create_file(
        &to_wide(&path),
        GENERIC_READ.0,
        FILE_SHARE_READ,
        OPEN_EXISTING,
        FILE_ATTRIBUTE_NORMAL,
    ) {
        Ok(file) => file,
        Err(error) if error == ERROR_FILE_NOT_FOUND.0 || error == ERROR_PATH_NOT_FOUND.0 => {
            return Journal::Missing;
        }
        Err(error) => {
            error!("Unable to open virtual display recovery state (error={error}).");
            return Journal::Failed;
        }
    };
    let mut size = 0i64;
    if unsafe { GetFileSizeEx(borrow(&file), &mut size) }.is_err()
        || size <= 0
        || size > JOURNAL_MAX_BYTES
    {
        error!(
            "Virtual display recovery state has an invalid size (error={}).",
            get_last_error()
        );
        return Journal::Failed;
    }
    let mut ciphertext = vec![0u8; size as usize];
    let mut read = 0;
    if unsafe { ReadFile(borrow(&file), Some(&mut ciphertext), Some(&mut read), None) }.is_err()
        || read as usize != ciphertext.len()
    {
        error!(
            "Unable to read virtual display recovery state (error={}).",
            get_last_error()
        );
        return Journal::Failed;
    }
    drop(file);
    let Some(mut plaintext) = unprotect(&ciphertext) else {
        return Journal::Failed;
    };
    let document: Option<Value> = serde_json::from_slice(&plaintext).ok();
    plaintext.fill(0);
    let entries = document.as_ref().and_then(|document| {
        let version = document.get("version")?;
        (version.is_i64() || version.is_u64())
            .then_some(())
            .filter(|_| version.as_i64() == Some(1))?;
        document
            .get("entries")?
            .as_array()
            .filter(|entries| entries.len() <= vdcontrol::MAX_DISPLAY_STATE_ENTRIES)
    });
    let Some(serialized) = entries else {
        error!("Virtual display recovery state is malformed.");
        return Journal::Failed;
    };
    let mut entries = Vec::new();
    let mut seen_guids = Vec::new();
    for entry in serialized {
        match parse_entry(entry) {
            Ok((guid_text, entry))
                if !seen_guids.contains(&guid_text)
                    && !entries
                        .iter()
                        .any(|seen: &JournalEntry| seen.display_id == entry.display_id) =>
            {
                seen_guids.push(guid_text);
                entries.push(entry);
            }
            Ok(_) => {
                error!("Virtual display recovery entry failed validation.");
                return Journal::Failed;
            }
            Err(message) => {
                error!("{message}");
                return Journal::Failed;
            }
        }
    }
    Journal::Loaded(entries)
}

fn has_temporary_display(transport: &Transport, display_id: Option<u64>) -> Option<bool> {
    let state = transport.query_display_state();
    if !state.is_ok() {
        log_control_failure(
            "Sunshine virtual display state query",
            state.status,
            state.native_error,
        );
        return None;
    }
    Some(state.value.get_entries().iter().any(|entry| {
        entry.kind == KIND_TEMPORARY && display_id.is_none_or(|id| entry.display_id == id)
    }))
}

/// An unreadable journal is only reset while the driver has no display it could own
fn load_journal_for_driver(transport: &Transport) -> Option<Vec<JournalEntry>> {
    match load_journal() {
        Journal::Missing => return Some(Vec::new()),
        Journal::Loaded(entries) => return Some(entries),
        Journal::Failed => {}
    }
    if has_temporary_display(transport, None) != Some(false) {
        error!(
            "Refusing to replace unreadable virtual display recovery state while a driver display may exist."
        );
        return None;
    }
    warn!(
        "Resetting unreadable virtual display recovery state because the driver has no temporary displays."
    );
    save_journal(&[]).then(Vec::new)
}

fn upsert_journal_entry(entries: &mut Vec<JournalEntry>, entry: JournalEntry) -> bool {
    entries
        .retain(|existing| existing.guid != entry.guid && existing.display_id != entry.display_id);
    entries.push(entry);
    save_journal(entries)
}

fn erase_journal_entry(entries: &mut Vec<JournalEntry>, guid: GUID) -> bool {
    let before = entries.len();
    entries.retain(|entry| entry.guid != guid);
    entries.len() == before || save_journal(entries)
}

fn clear_journal_entry(guid: GUID) -> bool {
    match load_journal() {
        Journal::Missing => true,
        Journal::Loaded(mut entries) => erase_journal_entry(&mut entries, guid),
        Journal::Failed => false,
    }
}

fn supports_secure_reclaim(transport: &Transport) -> Option<bool> {
    let version = transport.query_protocol_version();
    if !version.is_ok() {
        log_control_failure(
            "Sunshine virtual display protocol query",
            version.status,
            version.native_error,
        );
        return None;
    }
    Some(
        version.value.major == vdcontrol::PROTOCOL_MAJOR
            && version.value.minor >= SECURE_RECLAIM_MINOR,
    )
}

enum Reclaim {
    Reclaimed,
    Absent,
    Failed,
}

fn reclaim(transport: &Transport, entries: &mut Vec<JournalEntry>, guid: GUID) -> Reclaim {
    let Some(index) = entries.iter().position(|entry| entry.guid == guid) else {
        return Reclaim::Absent;
    };
    let Some(lease_id) = generate_lease_id() else {
        return Reclaim::Failed;
    };
    let recovery = entries[index].clone();
    let reclaimed = transport.reclaim(&ReclaimRequest::of(
        recovery.display_id,
        lease_id,
        LEASE_TIMEOUT_MS,
        recovery.owner,
    ));
    let guid_text = format_guid(&guid);
    if !reclaimed.is_ok() {
        if has_temporary_display(transport, Some(recovery.display_id)) == Some(false) {
            return if erase_journal_entry(entries, recovery.guid) {
                Reclaim::Absent
            } else {
                Reclaim::Failed
            };
        }
        log_control_failure(
            "Sunshine virtual display secure reclaim",
            reclaimed.status,
            reclaimed.native_error,
        );
        warn!(
            "Secure reclaim failed closed for guid={guid_text} while its driver display may still exist."
        );
        return Reclaim::Failed;
    }
    get_leases().insert(
        guid.to_u128(),
        Lease {
            display_id: reclaimed.value.display_id,
            lease_id: reclaimed.value.lease_id,
            display_name: None,
            device_id: None,
            monitor_path: None,
            owner: Some(recovery.owner),
        },
    );
    entries[index].active = true;
    if !save_journal(entries) {
        warn!(
            "Secure reclaim succeeded but the prepared recovery marker could not be promoted for guid={guid_text}."
        );
    }
    ensure_watchdog_for_lease(&Stop::default(), Recovery::RecoverDriver);
    info!(
        "Securely reclaimed existing Sunshine virtual display for guid={guid_text} display_id={}.",
        reclaimed.value.display_id
    );
    Reclaim::Reclaimed
}

// Requested-resolution catalogs (control 3.8): a private catalog keeps only its requested size

#[derive(PartialEq, Eq)]
enum Inspection {
    Unknown,
    Absent,
    Matches,
    ReplaceOwned,
}

fn inspect_catalog(
    transport: &Transport,
    display_id: u64,
    width: u32,
    height: u32,
    requested_only: bool,
) -> Inspection {
    let version = transport.query_protocol_version();
    if !version.is_ok() {
        return Inspection::Unknown;
    }
    if version.value.major != 3 || version.value.minor < 8 {
        // A producer that can't report the flag can't satisfy an explicit request
        return if requested_only {
            Inspection::Unknown
        } else {
            Inspection::Matches
        };
    }
    let state = transport.query_display_state();
    if !state.is_ok() || state.value.entry_count as usize > vdcontrol::MAX_DISPLAY_STATE_ENTRIES {
        return Inspection::Unknown;
    }
    let mut found = None;
    for entry in state.value.get_entries() {
        if entry.kind != KIND_TEMPORARY || entry.display_id != display_id {
            continue;
        }
        if found.is_some() {
            return Inspection::Unknown;
        }
        found = Some(*entry);
    }
    let Some(found) = found else {
        return Inspection::Absent;
    };
    let actual = found.flags & vdcontrol::STATE_FLAG_REQUESTED_RESOLUTION_ONLY != 0;
    if actual == requested_only && (!actual || (found.width == width && found.height == height)) {
        Inspection::Matches
    } else {
        Inspection::ReplaceOwned
    }
}

/// A normal shared-capture join must not borrow another client's private catalog
fn allows_shared_capture_on(transport: &Transport) -> bool {
    let version = transport.query_protocol_version();
    if !version.is_ok() {
        return false;
    }
    if version.value.minor < 8 {
        return true;
    }
    let state = transport.query_display_state();
    state.is_ok()
        && state.value.entry_count as usize <= vdcontrol::MAX_DISPLAY_STATE_ENTRIES
        && !state.value.get_entries().iter().any(|entry| {
            entry.kind == KIND_TEMPORARY
                && entry.flags & vdcontrol::STATE_FLAG_REQUESTED_RESOLUTION_ONLY != 0
        })
}

/// Never recovers the shared transport merely to inspect a catalog: owned leases use their bound
/// producer, else a unique producer is inspected independently
fn get_catalog_transport() -> Option<Arc<Transport>> {
    if !get_leases().is_empty() {
        return get_transport();
    }
    let (devices, error) = vdcontrol::enumerate_devices();
    if error != 0 || devices.len() != 1 || !devices[0].1 {
        return None;
    }
    let (transport, path) = vdcontrol::open_first().ok()?;
    (path == devices[0].0).then(|| Arc::new(transport))
}

pub fn allows_shared_capture() -> bool {
    get_catalog_transport().is_some_and(|transport| allows_shared_capture_on(&transport))
}

pub fn supports_catalog() -> bool {
    get_catalog_transport().is_some_and(|transport| transport.supports_catalog())
}

/// None while unverified; false requires a session-boundary create
pub fn does_catalog_match(
    guid: GUID,
    width: u32,
    height: u32,
    requested_only: bool,
) -> Option<bool> {
    let transport = get_catalog_transport()?;
    match inspect_catalog(
        &transport,
        get_display_id(guid),
        width,
        height,
        requested_only,
    ) {
        Inspection::Unknown => None,
        state => Some(state == Inspection::Matches),
    }
}

// Lookups of our driver's displays

enum Presence {
    Missing,
    Inactive,
    Active,
}

fn get_existing_presence(display_id: u64) -> Presence {
    match enumerate_sunshine().find(|device| matches_display_identity(device, display_id)) {
        None => Presence::Missing,
        Some(device) if device.resolution.is_some() => Presence::Active,
        Some(_) => Presence::Inactive,
    }
}

fn get_existing_device_id(display_id: u64) -> Option<String> {
    enumerate_sunshine()
        .find(|device| matches_display_identity(device, display_id) && !device.device_id.is_empty())
        .map(|device| device.device_id)
}

/// Windows' refresh rates for the display, else the driver's live descriptor: an inactive target
/// may have no GDI name to enumerate rates with
fn does_existing_support_refresh(
    transport: &Transport,
    display_id: u64,
    width: u32,
    height: u32,
    requested_millihz: u32,
) -> bool {
    if requested_millihz == 0 {
        return false;
    }
    if let Some(device) =
        enumerate_sunshine().find(|device| matches_display_identity(device, display_id))
    {
        let mut rates: Vec<(u32, u32)> = Vec::new();
        unsafe extern "C" fn write(context: *mut c_void, numerator: u32, denominator: u32) {
            unsafe { &mut *context.cast::<Vec<(u32, u32)>>() }.push((numerator, denominator));
        }
        let id = vdbackend::to_c_string(&device.device_id);
        let found =
            unsafe { (host().get_refresh_rates)(id.as_ptr(), (&raw mut rates).cast(), write) };
        if found && !rates.is_empty() {
            return rates.iter().any(|&(numerator, denominator)| {
                if denominator == 0 {
                    return false;
                }
                let rounded = (u64::from(numerator) * 1000 + u64::from(denominator) / 2)
                    / u64::from(denominator);
                u32::try_from(rounded).is_ok_and(|rounded| rounded.abs_diff(requested_millihz) <= 1)
            });
        }
    }
    let state = transport.query_display_state();
    if !state.is_ok() {
        log_control_failure(
            "Sunshine virtual display mode descriptor query",
            state.status,
            state.native_error,
        );
        return false;
    }
    state.value.get_entries().iter().any(|entry| {
        entry.kind == KIND_TEMPORARY
            && entry.display_id == display_id
            && entry.width == width
            && entry.height == height
            && entry.refresh_millihz == requested_millihz
    })
}

/// Without either identifier this can't prove the target survived
fn is_present(display_name: Option<&str>, device_id: Option<&str>) -> bool {
    let normalized = display_name
        .filter(|name| !name.is_empty())
        .map(normalize_display_name);
    let device_id = device_id.filter(|id| !id.is_empty());
    if device_id.is_none() && normalized.is_none() {
        return false;
    }
    enumerate_sunshine().any(|device| match device_id {
        // A reused GDI name can't override a mismatched stable ID
        Some(id) => device.device_id.eq_ignore_ascii_case(id),
        None => normalized
            .as_ref()
            .is_some_and(|normalized| matches_name(&device, normalized)),
    })
}

fn confirm_persistence(created: &Created, stop: &Stop) -> bool {
    const DELAY: Duration = Duration::from_millis(125);
    let name = created.display_name.as_deref().unwrap_or("(pending)");
    let device_id = created.device_id.as_deref().unwrap_or("(unknown)");
    let present = || {
        is_present(
            created.display_name.as_deref(),
            created.device_id.as_deref(),
        )
    };
    if stop.is_stopped() || !present() {
        warn!(
            "Virtual display '{name}' device_id='{device_id}' missing immediately after creation."
        );
        return false;
    }
    if stop.wait(DELAY) {
        return false;
    }
    if stop.is_stopped() || !present() {
        warn!(
            "Virtual display '{name}' device_id='{device_id}' disappeared within {}ms of confirmation.",
            DELAY.as_millis()
        );
        return false;
    }
    debug!(
        "Virtual display '{name}' device_id='{device_id}' remained present after {}ms stability recheck.",
        DELAY.as_millis()
    );
    true
}

/// Waits for Windows to enumerate the display by its stable identity: the EDID product/serial
/// narrow it, the driver-assigned ContainerID proves it. Names and paths can be reassigned while
/// Windows publishes topology changes, so they never select the target. The device ID is
/// adopted from it; whether it's active is the second result
fn wait_until_ready(
    display_name: Option<&str>,
    device_id: &mut Option<String>,
    width: u32,
    height: u32,
    display_id: u64,
    identity: Option<&ConfigIdentity>,
    stop: &Stop,
) -> (bool, bool) {
    if stop.is_stopped() {
        return (false, false);
    }
    let normalized_name = display_name
        .filter(|name| !name.is_empty())
        .map(normalize_display_name);
    let path_hint = identity.and_then(|identity| identity.monitor_path.clone());
    let gdi_hint = identity
        .and_then(|identity| identity.source_name.as_deref())
        .map(normalize_display_name);
    let requested_device_id = device_id.clone().filter(|id| !id.is_empty());
    let start = Instant::now();
    loop {
        if stop.is_stopped() {
            return (false, false);
        }
        if start.elapsed() >= ENUMERATION_TIMEOUT {
            warn!("Timed out waiting for Windows to enumerate virtual display.");
            return (false, false);
        }
        let devices: Vec<Device> = vdisplay::enumerate_devices();
        let matches = |device: &Device| {
            is_sunshine_device(device) && matches_display_identity(device, display_id)
        };
        let matching: Vec<&Device> = devices.iter().filter(|device| matches(device)).collect();
        if let [candidate] = matching[..] {
            let display = Some(&candidate.display_name)
                .filter(|name| !name.is_empty())
                .map(|name| normalize_display_name(name));
            let strong = requested_device_id.as_ref().is_some_and(|id| {
                !candidate.device_id.is_empty() && candidate.device_id.eq_ignore_ascii_case(id)
            }) || path_hint.as_ref().is_some_and(|path| {
                !candidate.monitor_path.is_empty()
                    && candidate.monitor_path.eq_ignore_ascii_case(path)
            }) || (gdi_hint.is_some() && display == gdi_hint)
                || (normalized_name.is_some() && display == normalized_name);
            if !strong {
                info!(
                    "Virtual display candidate {} matched the stable display identity for display_id={display_id}{}; adopting it as the exact target.",
                    if candidate.device_id.is_empty() {
                        &candidate.monitor_path
                    } else {
                        &candidate.device_id
                    },
                    if candidate.resolution.is_some() {
                        " (active)"
                    } else {
                        " (enumerated, not active)"
                    }
                );
            }
            if !candidate.device_id.is_empty()
                && device_id
                    .as_ref()
                    .is_none_or(|id| !candidate.device_id.eq_ignore_ascii_case(id))
            {
                *device_id = Some(candidate.device_id.clone());
            }
            let Some((active_width, active_height)) = candidate.resolution else {
                debug!(
                    "Virtual display target is enumerated but not active yet; continuing immediately so the display helper can activate it."
                );
                return (true, false);
            };
            if candidate.display_name.is_empty() {
                debug!(
                    "Virtual display target is enumerated without a usable GDI name; continuing so the display helper can activate it."
                );
                return (true, false);
            }
            if (active_width, active_height) != (width, height) {
                debug!(
                    "Virtual display target is enumerated and active; continuing immediately so the display helper can apply the requested mode."
                );
            }
            return (true, true);
        }
        if stop.wait(READINESS_POLL_INTERVAL) {
            return (false, false);
        }
    }
}

/// What a display is created for
pub struct Request {
    pub client_uid: Option<String>,
    pub client_name: Option<String>,
    pub hdr_profile: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// The refresh rate the session asks for
    pub refresh_millihz: u32,
    /// The descriptor's rate, which the driver derives its whole mode catalog from
    pub descriptor_millihz: u32,
    pub guid: GUID,
    /// None leaves Windows' HDR setting alone
    pub hdr_requested: Option<bool>,
    pub replace_existing: bool,
    pub preserve_peers: bool,
    pub requested_resolution_only: bool,
}

/// Whether a failed creation may restart the adapter, and whether an owned replacement should
/// be retried
struct Attempt {
    allow_recovery: bool,
    retry_owned_replacement: bool,
}

impl Request {
    fn get_client_name(&self) -> Option<String> {
        self.client_name.clone().filter(|name| !name.is_empty())
    }

    fn remove(&self, stop: &Stop) -> bool {
        remove_with(self.guid, false, stop)
    }

    /// Reuses the display this host already owns: a reclaimed one, or a colliding create
    #[allow(clippy::too_many_arguments)]
    fn reuse(
        &self,
        transport: &Transport,
        display_id: u64,
        reclaimed: bool,
        error_code: u32,
        status: Status,
        dpi: Option<&DpiSnapshot>,
        attempt: &mut Attempt,
        stop: &Stop,
    ) -> Option<Created> {
        let guid_text = format_guid(&self.guid);
        let client_name = self.get_client_name();
        let (reuse_name, mut device_id) = if reclaimed {
            // Ownership is proven by display ID: another display with the client's name must
            // never replace the reclaimed target
            let device_id = get_existing_device_id(display_id);
            let name = device_id.as_deref().and_then(resolve_name_for_device_id);
            (name, device_id)
        } else {
            let name = resolve_name_for_client(client_name.as_deref());
            if let Some(name) = &name {
                let id = vdbackend::resolve_device_id(Driver::Sunshine, name);
                debug!(
                    "resolveVirtualDisplayDeviceId({name}) returned '{}'",
                    id.as_deref().unwrap_or("(none)")
                );
            }
            // An expected stable identity never lets a client-name match stand in for it
            (name, None)
        };
        if let Some(dpi) = dpi {
            apply_dpi_snapshot(dpi);
        }
        if reuse_name.is_some() || device_id.is_some() {
            debug!(
                "Waiting for virtual display ready (reuse). display_name='{}' device_id='{}'",
                reuse_name.as_deref().unwrap_or("(none)"),
                device_id.as_deref().unwrap_or("(none)")
            );
            let (ready, confirmed_active) = wait_until_ready(
                reuse_name.as_deref(),
                &mut device_id,
                self.width,
                self.height,
                display_id,
                None,
                stop,
            );
            if ready {
                // Readiness may have selected the target by its stable identity after the
                // client name pointed at a peer: only the selected device's GDI name is kept
                let display_name = device_id
                    .as_deref()
                    .filter(|id| !id.is_empty())
                    .and_then(resolve_name_for_device_id)
                    .filter(|name| !name.is_empty() && is_gdi_name(name));
                match (&display_name, reclaimed) {
                    (Some(name), true) => {
                        println!(
                            "[SunshineVirtualDisplay] Reusing securely reclaimed virtual display: {name}"
                        );
                    }
                    (Some(name), false) => println!(
                        "[SunshineVirtualDisplay] Reusing existing virtual display (error={error_code}): {name}"
                    ),
                    (None, true) => {
                        println!(
                            "[SunshineVirtualDisplay] Reusing securely reclaimed virtual display."
                        );
                    }
                    (None, false) => println!(
                        "[SunshineVirtualDisplay] Reusing existing virtual display (error={error_code})."
                    ),
                }
                info!(
                    "Reused virtual display for guid={guid_text} display_name='{}' device_id='{}'",
                    display_name.as_deref().unwrap_or("(none)"),
                    device_id.as_deref().unwrap_or("(none)")
                );
                let ready_since = Instant::now();
                let mut created = Created {
                    display_name: display_name.clone(),
                    device_id: device_id.clone().filter(|id| !id.is_empty()),
                    client_name: client_name.clone(),
                    ..Default::default()
                };
                if created
                    .display_name
                    .as_deref()
                    .is_none_or(|name| !is_gdi_name(name))
                    && let Some(name) = created
                        .device_id
                        .as_deref()
                        .and_then(resolve_name_for_device_id)
                        .filter(|name| is_gdi_name(name))
                {
                    debug!("Virtual display: resolved GDI name '{name}' after reuse.");
                    created.display_name = Some(name);
                }
                if !reclaimed
                    || !does_provenance_match(self.guid, "existing Sunshine virtual display reuse")
                {
                    if reclaimed {
                        warn!(
                            "Replacing the securely reclaimed Sunshine virtual display because its in-process render-adapter request provenance became stale."
                        );
                        if !self.remove(stop) {
                            error!(
                                "Failed to remove the securely owned stale-provenance Sunshine virtual display."
                            );
                            attempt.allow_recovery = false;
                        }
                    } else {
                        error!(
                            "Refusing to reuse a Sunshine virtual display without proven ownership and matching in-process render-adapter request provenance."
                        );
                        attempt.allow_recovery = false;
                    }
                    return None;
                }
                if display_name.is_some() || created.device_id.is_some() {
                    created.monitor_path = resolve_monitor_path(
                        display_name.as_deref(),
                        created.device_id.as_deref(),
                        5,
                        Duration::from_millis(100),
                        stop,
                    );
                } else {
                    debug!(
                        "Sunshine virtual display reuse has no target identity; skipping monitor-path resolution to avoid the physical-primary fallback."
                    );
                }
                if stop.is_stopped() {
                    return None;
                }
                created.reused_existing = true;
                created.confirmed_active = confirmed_active;
                created.ready_since = confirmed_active.then_some(ready_since);
                if !adopt_existing_lease(transport, self.guid, display_id, &created) {
                    warn!(
                        "Refusing to reuse existing Sunshine virtual display for guid={guid_text} because its driver lease could not be adopted."
                    );
                    return None;
                }
                if stop.is_stopped() {
                    return None;
                }
                if let Some(dpi) = dpi {
                    apply_dpi_snapshot(dpi);
                }
                // HDR profile retention belongs to the driver; leave its association intact
                return (!stop.is_stopped()).then_some(created);
            }
        }
        println!(
            "[SunshineVirtualDisplay] Failed to add virtual display (status={}, error={error_code}).",
            status.as_str()
        );
        None
    }

    fn create_once(&self, attempt: &mut Attempt, stop: &Stop) -> Option<Created> {
        if stop.is_stopped() {
            return None;
        }
        get_transport()?;
        let guid_text = format_guid(&self.guid);
        debug!(
            "createVirtualDisplay called: client_uid='{}' client_name='{}' hdr_profile='{}' width={} height={} fps={} hdr_requested={} guid={guid_text}",
            self.client_uid.as_deref().unwrap_or("(null)"),
            self.client_name.as_deref().unwrap_or("(null)"),
            self.hdr_profile.as_deref().unwrap_or("(null)"),
            self.width,
            self.height,
            self.fps,
            match self.hdr_requested {
                Some(true) => "enabled",
                Some(false) => "disabled",
                None => "unchanged",
            }
        );
        let (width, height) = (self.width, self.height);
        if !vdcontrol::is_valid_descriptor(width, height, self.descriptor_millihz) {
            error!(
                "Virtual display catalog descriptor failed preflight; preserving the existing target."
            );
            attempt.allow_recovery = false;
            return None;
        }
        if self.requested_resolution_only {
            attempt.allow_recovery = false;
            if !get_transport()?.supports_catalog() {
                error!(
                    "Requested-resolution catalog requires the opened bundled producer control 3.8 or later."
                );
                return None;
            }
        }
        if !self.preserve_peers {
            let peers: Vec<GUID> = TRACKED
                .lock()
                .unwrap()
                .iter()
                .copied()
                .filter(|guid| *guid != self.guid)
                .collect();
            for peer in peers {
                if stop.is_stopped() {
                    return None;
                }
                remove_with(peer, true, stop);
            }
            if stop.is_stopped() {
                return None;
            }
            debug!("teardown_conflicting_virtual_displays completed for guid={guid_text}");
        } else {
            debug!("Preserving peer virtual displays while creating guid={guid_text}");
        }
        if stop.is_stopped() || !vdbackend::wait_teardown_cooldown(&LAST_TEARDOWN, stop) {
            return None;
        }
        // Removing conflicts may have reopened the transport, which starts on the driver's
        // default adapter request
        let transport = get_transport()?;
        if !apply_render_adapter("virtual display creation (post-teardown)") {
            return None;
        }
        let Some(creation_request) =
            get_render_adapter_request().filter(|(current, _)| Arc::ptr_eq(current, &transport))
        else {
            error!("Sunshine virtual display render-adapter request changed before creation.");
            return None;
        };
        if self.requested_resolution_only && !transport.supports_catalog() {
            attempt.allow_recovery = false;
            return None;
        }
        apply_configured_permanent_count(
            &transport,
            "Unable to apply configured Sunshine virtual display permanent count before creating temporary display.",
        );
        let display_id = get_display_id(self.guid);
        if !supports_secure_reclaim(&transport)? {
            error!(
                "Sunshine temporary displays require virtual display control protocol {}.{SECURE_RECLAIM_MINOR}+ so ownership can be recovered safely after restart.",
                vdcontrol::PROTOCOL_MAJOR
            );
            attempt.allow_recovery = false;
            return None;
        }
        let Some(mut entries) = load_journal_for_driver(&transport) else {
            attempt.allow_recovery = false;
            return None;
        };
        let mut owner = None;
        let mut reclaimed = false;
        if let Some(existing) = entries.iter().find(|entry| entry.guid == self.guid) {
            let existing_owner = existing.owner;
            let state = inspect_catalog(
                &transport,
                display_id,
                width,
                height,
                self.requested_resolution_only,
            );
            // No departure is authorized by a display ID alone: inspect, then require a
            // capability-backed reclaim before an exact removal
            let reconciled = if state == Inspection::Unknown
                || (state == Inspection::ReplaceOwned && !self.replace_existing)
            {
                None
            } else {
                match reclaim(&transport, &mut entries, self.guid) {
                    Reclaim::Failed => None,
                    Reclaim::Absent => Some(false),
                    Reclaim::Reclaimed => {
                        match inspect_catalog(
                            &transport,
                            display_id,
                            width,
                            height,
                            self.requested_resolution_only,
                        ) {
                            Inspection::Matches => Some(true),
                            Inspection::ReplaceOwned if self.replace_existing => {
                                if !self.remove(stop) {
                                    None
                                } else {
                                    attempt.allow_recovery = false;
                                    attempt.retry_owned_replacement = true;
                                    return None;
                                }
                            }
                            _ => None,
                        }
                    }
                }
            };
            let Some(reuse) = reconciled else {
                attempt.allow_recovery = false;
                return None;
            };
            if reuse {
                let current =
                    does_provenance_match(self.guid, "securely reclaimed Sunshine virtual display");
                let presence = get_existing_presence(display_id);
                let inactive = matches!(presence, Presence::Inactive);
                // REVERT can leave the retained target inactive: departing and re-arriving the
                // same connector wedges Windows' enumeration, so it's reclaimed in place and the
                // session's APPLY reactivates it
                let refresh_available = (inactive || self.requested_resolution_only)
                    && does_existing_support_refresh(
                        &transport,
                        display_id,
                        width,
                        height,
                        self.refresh_millihz,
                    );
                let resurrect = self.replace_existing && inactive && refresh_available;
                let replace = self.replace_existing
                    && (!self.requested_resolution_only || !refresh_available);
                let can_resurrect = replace && inactive && refresh_available;
                let recreate = (replace && !can_resurrect) || !current;
                if self.replace_existing && inactive && !refresh_available {
                    info!(
                        "Inactive Sunshine virtual display does not advertise the requested {} mHz refresh; recreating its mode descriptor (guid={guid_text}, display_id={display_id}).",
                        self.refresh_millihz
                    );
                }
                if recreate {
                    info!(
                        "Securely releasing the prior owned virtual display before {} (guid={guid_text}).",
                        if self.replace_existing {
                            "replacement"
                        } else {
                            "render-adapter-safe recreation"
                        }
                    );
                    if !self.remove(stop) {
                        attempt.allow_recovery = false;
                        return None;
                    }
                    if self.requested_resolution_only {
                        attempt.allow_recovery = false;
                        attempt.retry_owned_replacement = true;
                    }
                    // Removal may reopen the transport: the outer retry applies the adapter
                    // again right before the replacement
                    return None;
                }
                if resurrect {
                    info!(
                        "Securely reclaimed inactive Sunshine virtual display in place for session reactivation (guid={guid_text}, display_id={display_id})."
                    );
                }
                owner = Some(existing_owner);
                reclaimed = true;
            }
        }
        if !reclaimed {
            if has_temporary_display(&transport, Some(display_id))? {
                warn!(
                    "Refusing to claim existing Sunshine virtual display guid={guid_text} display_id={display_id} because no matching protected owner capability is available."
                );
                attempt.allow_recovery = false;
                return None;
            }
            owner = generate_owner_capability();
            let saved = owner.is_some_and(|owner| {
                upsert_journal_entry(
                    &mut entries,
                    JournalEntry {
                        guid: self.guid,
                        display_id,
                        owner,
                        active: false,
                    },
                )
            });
            if !saved {
                error!(
                    "Refusing to create virtual display without durable protected recovery state for guid={guid_text}."
                );
                attempt.allow_recovery = false;
                return None;
            }
        }
        let Some(lease_id) = generate_lease_id() else {
            attempt.allow_recovery = false;
            return None;
        };
        let config = (host().get_config)();
        let scale = (host().get_scale_percent)(width, height);
        let dpi = (config.scale_percent == 0)
            .then(|| read_dpi_snapshot(get_dpi_prefix(display_id)))
            .flatten();
        // The driver's normal physical size: encoding DPI in it can make Windows treat the
        // display as a handheld. Scale is written after activation
        let mut request = CreateRequest::new();
        request.lease_id = lease_id;
        request.display_id = display_id;
        request.width = width;
        request.height = height;
        request.refresh_millihz = self.descriptor_millihz;
        if self.requested_resolution_only {
            if !vdcontrol::is_valid_descriptor(width, height, self.descriptor_millihz)
                || !transport.supports_catalog()
            {
                attempt.allow_recovery = false;
                return None;
            }
            request.flags |= vdcontrol::CREATE_FLAG_REQUESTED_RESOLUTION_ONLY;
        }
        request.timeout_ms = LEASE_TIMEOUT_MS;
        request.hdr_max_nits = config.hdr_peak_nits;
        request.display_name = create_display_name(self.client_name.as_deref());
        debug!(
            "Calling Sunshine temporary display create (driver transport present, display_id={display_id}, HDR peak={} nits, scale={scale}%, physical=0x0 mm).",
            request.hdr_max_nits
        );
        let result = if reclaimed {
            // Ownership is established in place: a create would collide
            vdcontrol::Reply {
                status: Status::TransportFailed,
                value: vdcontrol::CreateResult::new(),
                native_error: ERROR_SUCCESS.0,
            }
        } else {
            transport.create_owned(&CreateOwnedRequest {
                display: request,
                owner: owner.unwrap(),
            })
        };
        if !result.is_ok() {
            let error_code = result.native_error;
            if !reclaimed
                && [
                    ERROR_BUSY.0,
                    ERROR_INVALID_PARAMETER.0,
                    ERROR_NOT_SUPPORTED.0,
                    ERROR_NOT_ENOUGH_MEMORY.0,
                    ERROR_NO_SYSTEM_RESOURCES.0,
                ]
                .contains(&error_code)
            {
                attempt.allow_recovery = false;
                if !erase_journal_entry(&mut entries, self.guid) {
                    warn!(
                        "Unable to discard unused virtual display recovery marker after a non-retryable create failure for guid={guid_text}."
                    );
                }
            }
            if reclaimed {
                debug!(
                    "Completing securely reclaimed Sunshine virtual display reuse for guid={guid_text} display_id={display_id}."
                );
            } else {
                warn!(
                    "Sunshine temporary display create failed: status={} error={error_code} guid={guid_text} display_id={display_id}",
                    result.status.as_str()
                );
            }
            if self.replace_existing && !reclaimed {
                warn!(
                    "Sunshine temporary display create could not safely replace existing state for guid={guid_text}; no unowned display was evicted."
                );
                return None;
            }
            return self.reuse(
                &transport,
                display_id,
                reclaimed,
                error_code,
                result.status,
                dpi.as_ref(),
                attempt,
                stop,
            );
        }
        // The exact lease is published before any fallible validation, so rollback can prove
        // ownership
        get_leases().insert(
            self.guid.to_u128(),
            Lease {
                display_id: if result.value.display_id != 0 {
                    result.value.display_id
                } else {
                    display_id
                },
                lease_id: if result.value.lease_id != 0 {
                    result.value.lease_id
                } else {
                    lease_id
                },
                display_name: None,
                device_id: None,
                monitor_path: None,
                owner,
            },
        );
        let rollback = || {
            if !self.remove(stop) {
                warn!("Virtual display creation cleanup failed for guid={guid_text}.");
            }
            None
        };
        if stop.is_stopped() {
            return rollback();
        }
        if inspect_catalog(
            &transport,
            display_id,
            width,
            height,
            self.requested_resolution_only,
        ) != Inspection::Matches
        {
            error!(
                "Virtual display producer did not confirm the requested catalog policy and resolution."
            );
            attempt.allow_recovery = false;
            return rollback();
        }
        if !does_render_adapter_request_match(&creation_request) {
            error!(
                "Sunshine virtual display driver transport or render-adapter request changed during creation."
            );
            return rollback();
        }
        if !record_provenance(self.guid, &creation_request) {
            return rollback();
        }
        let target = Target {
            adapter: result.value.adapter_luid,
            id: result.value.target_id,
        };
        if !ensure_watchdog_for_lease(stop, Recovery::RecoverDriver) || stop.is_stopped() {
            return rollback();
        }
        // Activating by the driver's identity lets names and modes resolve; it's best-effort,
        // the display helper's APPLY activates it otherwise
        let mut activated = activate(target, width, height, self.refresh_millihz, stop);
        if !activated && !stop.is_stopped() {
            warn!(
                "Sunshine temporary display did not reach its exact active-topology postcondition; continuing with enumeration-based readiness for guid={guid_text}."
            );
        }
        if stop.is_stopped() {
            return rollback();
        }
        if let Some(entry) = entries.iter_mut().find(|entry| entry.guid == self.guid) {
            entry.active = true;
            if !save_journal(&entries) {
                warn!(
                    "Virtual display was activated with a durable prepared recovery marker, but it could not be promoted for guid={guid_text}."
                );
            }
        }
        let identity = wait_for_identity(target, Duration::from_millis(250), stop);
        if stop.is_stopped() {
            return rollback();
        }
        let display_name = identity.as_ref().and_then(ConfigIdentity::get_name);
        let has_identity = identity.as_ref().is_some_and(ConfigIdentity::has_name);
        if display_name.is_none() && !has_identity {
            debug!(
                "Sunshine temporary display created before Windows exposed a target-specific display identity; waiting for virtual display enumeration."
            );
        }
        let mut device_id = None;
        let (ready, mut confirmed_active) = wait_until_ready(
            display_name.as_deref(),
            &mut device_id,
            width,
            height,
            display_id,
            identity.as_ref().filter(|identity| identity.has_name()),
            stop,
        );
        if !ready {
            if !stop.is_stopped() {
                println!(
                    "[SunshineVirtualDisplay] Timed out waiting for Windows to enumerate the new virtual display; reverting creation."
                );
            }
            return rollback();
        }
        // The published name comes from the device the stable identity selected, not the
        // DisplayConfig alias Windows may have reassigned
        let display_name = device_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .and_then(resolve_name_for_device_id)
            .filter(|name| is_gdi_name(name));
        if !activated {
            activated = activate(target, width, height, self.refresh_millihz, stop);
        }
        confirmed_active |= activated;
        if stop.is_stopped() {
            return rollback();
        }
        let mut hdr_enabled = None;
        if self.hdr_requested == Some(true) {
            let enabled = request_hdr10(target, stop);
            if enabled {
                hdr_enabled = Some(true);
            } else if !stop.is_stopped() {
                if confirmed_active {
                    hdr_enabled = Some(false);
                    warn!(
                        "Sunshine virtual display HDR: requested HDR display did not become HDR-capable; continuing with SDR capture."
                    );
                } else {
                    // The helper's APPLY carries the same HDR request once it activates the target
                    debug!(
                        "Sunshine virtual display HDR: target is not active yet, so the direct HDR request was not applied; deferring to the display helper's APPLY."
                    );
                }
            }
        } else if reset_hdr_for_sdr(target, self.hdr_requested, stop) {
            hdr_enabled = Some(false);
        }
        if stop.is_stopped() {
            return rollback();
        }
        if let Some(dpi) = &dpi {
            apply_dpi_snapshot(dpi);
        }
        match &display_name {
            Some(name) => {
                println!("[SunshineVirtualDisplay] Virtual display added successfully: {name}");
            }
            None => println!(
                "[SunshineVirtualDisplay] Virtual display added; device name pending enumeration (target={}).",
                target.id
            ),
        }
        println!(
            "[SunshineVirtualDisplay] Configuration: W: {width}, H: {height}, FPS: {}, DisplayId: {}",
            self.refresh_millihz as i32,
            if result.value.display_id != 0 {
                result.value.display_id
            } else {
                display_id
            }
        );
        let ready_since = Instant::now();
        let device_id = device_id.filter(|id| !id.is_empty());
        let created = Created {
            display_name,
            monitor_path: device_id
                .as_deref()
                .and_then(resolve_monitor_path_for_device_id),
            device_id,
            client_name: self.get_client_name(),
            reused_existing: false,
            confirmed_active,
            hdr_enabled,
            ready_since: confirmed_active.then_some(ready_since),
        };
        if stop.is_stopped() {
            return rollback();
        }
        update_lease_identity(self.guid, &created);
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
                stop,
            );
        }
        if stop.is_stopped() {
            return;
        }
        if created.monitor_path.as_ref().is_none_or(|p| p.is_empty()) && !has_identity {
            warn!(
                "Virtual display scale: virtual target identity was unavailable; Windows scale was not applied."
            );
            return;
        }
        if created.confirmed_active
            && let Some(path) = &created.monitor_path
        {
            apply_scale_to_path(path, percent, true);
            return;
        }
        // The display helper's APPLY activates the target only after creation returns
        debug!(
            "Virtual display scale: target is not active yet; deferring scale application until the display helper activates it."
        );
        let (display_name, device_id) = (created.display_name.clone(), created.device_id.clone());
        let started = DEFERRED_SCALES.start(format_guid(&self.guid), move |stop| {
            const BUDGET: Duration = Duration::from_secs(15);
            let deadline = Instant::now() + BUDGET;
            if display_name.as_ref().is_none_or(|n| n.is_empty())
                && device_id.as_ref().is_none_or(|id| id.is_empty())
            {
                warn!(
                    "Virtual display scale: deferred application has no virtual target identity; Windows scale was not applied."
                );
                return;
            }
            while !stop.is_stopped() {
                let path = resolve_monitor_path(
                    display_name.as_deref(),
                    device_id.as_deref(),
                    1,
                    Duration::ZERO,
                    &stop,
                );
                // A published monitor path can precede its active source
                if let Some(path) = path.filter(|path| !path.is_empty()) {
                    let result = apply_scale_to_path(&path, percent, false);
                    if result.applied || result.target_found {
                        return;
                    }
                }
                if Instant::now() >= deadline {
                    warn!(
                        "Virtual display scale: monitor target did not become active within {}s; Windows scale was not applied.",
                        BUDGET.as_secs()
                    );
                    return;
                }
                if stop.wait(Duration::from_millis(250)) {
                    break;
                }
            }
            debug!("Virtual display scale: deferred application cancelled.");
        });
        if !started {
            debug!(
                "Virtual display scale: deferred application was not started because shutdown is in progress."
            );
        }
    }

    fn recover_driver(&self, stop: &Stop, failure: &str) -> bool {
        close();
        if !ensure_ready_with(true, stop) {
            warn!("{failure}");
            return false;
        }
        if open_with_status(stop, Recovery::TransportOnly) != STATUS_OK {
            warn!("Failed to re-open Sunshine virtual display driver after recovery.");
            return false;
        }
        true
    }

    fn create_with(&self, stop: &Stop) -> Option<Created> {
        let _scope = enter_mutation()?;
        let _operation = OPERATION.lock();
        if stop.is_stopped() {
            return None;
        }
        if !ensure_process_ownership() {
            error!(
                "Virtual display creation refused because another process owns the recovery journal."
            );
            return None;
        }
        // A private catalog can't authorize destroying another client's monitor
        let preserve_peers = self.preserve_peers || self.requested_resolution_only;
        let request = Request {
            preserve_peers,
            client_uid: self.client_uid.clone(),
            client_name: self.client_name.clone(),
            hdr_profile: self.hdr_profile.clone(),
            ..*self
        };
        let remove_unless_reused = |created: &Created| {
            if !created.reused_existing {
                request.remove(stop);
            }
            None
        };
        for attempt in 1..=CREATION_ATTEMPTS {
            if stop.is_stopped() {
                return None;
            }
            let recovery = if self.requested_resolution_only {
                Recovery::TransportOnly
            } else {
                Recovery::RecoverDriver
            };
            if !ensure_transport_responsive("Sunshine virtual display creation", stop, recovery) {
                warn!(
                    "Unable to open Sunshine virtual display driver transport for virtual display creation."
                );
                return None;
            }
            // A transport opened or recovered here starts on the driver's default request
            if !apply_render_adapter("virtual display creation") {
                return None;
            }
            // Restarting the adapter for one display would tear down the peers' displays
            let mut state = Attempt {
                allow_recovery: !preserve_peers,
                retry_owned_replacement: false,
            };
            let Some(mut created) = request.create_once(&mut state, stop) else {
                if stop.is_stopped() {
                    return None;
                }
                warn!("Virtual display creation attempt {attempt}/{CREATION_ATTEMPTS} failed.");
                if state.retry_owned_replacement && attempt < CREATION_ATTEMPTS {
                    continue;
                }
                if !state.allow_recovery {
                    warn!("Virtual display creation failed closed without restarting the adapter.");
                    return None;
                }
                if attempt == CREATION_ATTEMPTS {
                    error!(
                        "Virtual display could not be created after {CREATION_ATTEMPTS} attempts."
                    );
                    return None;
                }
                if !self.recover_driver(
                    stop,
                    "Driver recovery failed after virtual display creation failure.",
                ) {
                    return None;
                }
                info!(
                    "Retrying Sunshine virtual display initialization (attempt {}/{CREATION_ATTEMPTS}).",
                    attempt + 1
                );
                continue;
            };
            if stop.is_stopped() {
                return remove_unless_reused(&created);
            }
            if confirm_persistence(&created, stop) {
                if stop.is_stopped() {
                    return remove_unless_reused(&created);
                }
                self.apply_scale(&mut created, stop);
                if stop.is_stopped() {
                    return remove_unless_reused(&created);
                }
                if !track_created(self.guid) {
                    error!(
                        "Sunshine virtual display survived creation but its render-adapter request provenance could not be validated."
                    );
                    request.remove(stop);
                    return None;
                }
                return Some(created);
            }
            if stop.is_stopped() {
                return remove_unless_reused(&created);
            }
            warn!(
                "Virtual display '{}' vanished after creation attempt {attempt}/{CREATION_ATTEMPTS}; recovering driver.",
                created.display_name.as_deref().unwrap_or("(pending)")
            );
            if attempt == CREATION_ATTEMPTS {
                break;
            }
            if !self.recover_driver(
                stop,
                "Driver recovery failed after virtual display vanished.",
            ) {
                return None;
            }
            info!(
                "Retrying Sunshine virtual display initialization (attempt {}/{CREATION_ATTEMPTS}).",
                attempt + 1
            );
        }
        error!("Virtual display could not be stabilized after {CREATION_ATTEMPTS} attempts.");
        None
    }

    pub fn create(&self) -> Option<Created> {
        let _scope = enter_mutation()?;
        if self.requested_resolution_only && !supports_catalog() {
            return None;
        }
        if !release_probe_display(self.guid, self.client_uid.as_deref(), &Stop::default()) {
            return None;
        }
        self.create_with(&Stop::default())
    }
}

fn apply_scale_to_path(path: &str, percent: u32, report_missing: bool) -> vdisplay::ScaleResult {
    let result = vdisplay::set_scale_percent(&path.encode_utf16().collect::<Vec<_>>(), percent);
    if result.applied {
        info!(
            "Virtual display scale: requested {}%, recommended {}%, previous {}%, current {}%.",
            result.requested_percent,
            result.recommended_percent,
            result.previous_percent,
            result.current_percent
        );
    } else if result.target_found || report_missing {
        warn!(
            "Virtual display scale: unable to apply {}% (status={}, target_found={}, queried={}).",
            result.requested_percent, result.status, result.target_found, result.queried
        );
    }
    result
}

/// Removes a leftover encoder-probe display before a stream's own
fn release_probe_display(guid: GUID, client_uid: Option<&str>, stop: &Stop) -> bool {
    if stop.is_stopped() {
        return false;
    }
    if client_uid == Some("sunshine-ensure") {
        return true;
    }
    let _acquire = ENSURE_ACQUIRE.lock().unwrap();
    if resolve_name_for_client(Some("Sunshine Temporary")).is_none() {
        return !stop.is_stopped();
    }
    info!(
        "Removing encoder-probe virtual display before creating stream display guid={}.",
        format_guid(&guid)
    );
    if !remove_with(
        HOST.get().expect("sunshine_vd::init wasn't called").1,
        true,
        stop,
    ) {
        if stop.is_stopped() {
            return false;
        }
        warn!("Failed to remove retained encoder-probe virtual display before stream creation.");
    }
    !stop.is_stopped()
}

fn abort_recovery_monitor(guid: GUID) {
    // Not joined: a caller may hold the operation lock the monitor waits for
    let key = format_guid(&guid);
    RECOVERY_MONITORS.request_stop(&key);
    DEFERRED_SCALES.request_stop(&key);
}

pub fn cancel_all_recovery_monitors() {
    RECOVERY_MONITORS.request_stop_all();
    DEFERRED_SCALES.request_stop_all();
}

pub fn cancel_recovery_monitor(guid: GUID) {
    abort_recovery_monitor(guid);
}

pub fn request_recovery_shutdown() {
    RECOVERY_MONITORS.request_shutdown();
    WATCHDOG_FAILURE_CALLBACKS.request_shutdown();
}

pub fn join_recovery_monitors() {
    RECOVERY_MONITORS.join_all();
    WATCHDOG_FAILURE_CALLBACKS.join_all();
}

/// Forgets a display the driver no longer has; one it still has can't be removed without its lease
fn has_no_lease(transport: &Transport, guid: GUID) -> bool {
    let Some(exists) = has_temporary_display(transport, Some(get_display_id(guid))) else {
        return false;
    };
    if !exists {
        track_removed(guid);
        note_teardown();
        return true;
    }
    warn!(
        "Refusing to remove Sunshine virtual display guid={} because exact lease ownership is unavailable.",
        format_guid(&guid)
    );
    false
}

fn remove_with(guid: GUID, cancel_monitor: bool, stop: &Stop) -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    // A recovery rollback completes even after its monitor stopped, so a stale transport can't
    // orphan the display it just created; an external removal may give up before reopening
    let (reopen_stop, recovery) = if cancel_monitor {
        (stop.clone(), Recovery::TransportOnly)
    } else {
        (Stop::default(), Recovery::RecoverDriver)
    };
    if cancel_monitor && stop.is_stopped() {
        return false;
    }
    if cancel_monitor {
        abort_recovery_monitor(guid);
    }
    let _operation = OPERATION.lock();
    if !ensure_process_ownership() {
        error!(
            "Virtual display removal refused because another process owns the recovery journal."
        );
        return false;
    }
    let initially_invalid = !is_responsive(get_transport().as_deref());
    let mut opened = false;
    let reopen = |opened: &mut bool| -> Option<Arc<Transport>> {
        if open_with_status(&reopen_stop, recovery) != STATUS_OK {
            return None;
        }
        *opened = true;
        get_transport()
    };
    let transport = match get_transport().filter(|transport| is_responsive(Some(transport))) {
        Some(transport) => transport,
        None => {
            if cancel_monitor && stop.is_stopped() {
                return false;
            }
            if get_transport().is_some() {
                println!(
                    "[SunshineVirtualDisplay] Cached driver transport is not responsive while removing virtual display; reopening."
                );
                close();
            }
            let Some(transport) = reopen(&mut opened) else {
                println!(
                    "[SunshineVirtualDisplay] Failed to open driver while removing virtual display."
                );
                return false;
            };
            if !is_responsive(Some(&transport)) {
                close();
                return false;
            }
            transport
        }
    };
    let mut lease = get_lease(guid);
    if lease.is_none() {
        let Some(secure) = supports_secure_reclaim(&transport) else {
            return false;
        };
        if !secure {
            return has_no_lease(&transport, guid);
        }
        let Some(mut entries) = load_journal_for_driver(&transport) else {
            return false;
        };
        if matches!(reclaim(&transport, &mut entries, guid), Reclaim::Failed) {
            return false;
        }
        lease = get_lease(guid);
    }
    let Some(lease) = lease else {
        return has_no_lease(&transport, guid);
    };
    // Only a name this exact lease recorded: a probe-owned connector may never get one, and
    // another display's would make the wait block on an unrelated target
    let cached_name = lease.display_name.clone();
    let remove_on = |transport: &Transport| -> (bool, u32) {
        let removed = transport.remove(&LeaseDisplayRequest::of(lease.lease_id, lease.display_id));
        if removed.is_ok() {
            track_removed(guid);
            note_teardown();
            return (true, ERROR_SUCCESS.0);
        }
        let error = removed.native_error;
        if removed.status == Status::TransportFailed
            && (error == ERROR_FILE_NOT_FOUND.0 || error == ERROR_NOT_FOUND.0)
            && has_temporary_display(transport, Some(lease.display_id)) == Some(false)
        {
            track_removed(guid);
            note_teardown();
            return (true, error);
        }
        (false, error)
    };
    let (mut removed, mut error) = remove_on(&transport);
    if !removed && error == ERROR_INVALID_HANDLE.0 {
        println!(
            "[SunshineVirtualDisplay] Driver transport became invalid while removing virtual display; retrying."
        );
        close();
        let retried = (!cancel_monitor || !stop.is_stopped())
            .then(|| reopen(&mut opened))
            .flatten();
        (removed, error) = match retried {
            Some(transport) => remove_on(&transport),
            None => (false, ERROR_INVALID_HANDLE.0),
        };
    }
    if opened && initially_invalid {
        close();
    }
    if !removed {
        println!("[SunshineVirtualDisplay] Failed to remove virtual display (error={error}).");
        return false;
    }
    println!("[SunshineVirtualDisplay] Virtual display removed successfully.");
    if let Some(name) = cached_name {
        if vdbackend::wait_for_teardown(Driver::Sunshine, &name, Duration::from_secs(2), stop) {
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
    remove_with(guid, true, &Stop::default())
}

pub fn remove_all() -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    // Cancelled before taking the operation lock: a monitor may be waiting to take it
    cancel_all_recovery_monitors();
    let _operation = OPERATION.lock();
    if !ensure_process_ownership() {
        error!(
            "Virtual display cleanup refused because another process owns the recovery journal."
        );
        return false;
    }
    let mut guids = TRACKED.lock().unwrap().clone();
    let journal = load_journal();
    // Tracked displays carry live leases and need no journal to remove: leaking them would keep
    // the watchdog feeding them forever (vibepollo#326)
    let readable = !matches!(journal, Journal::Failed);
    if !readable {
        error!(
            "Virtual display cleanup could not read protected recovery state; removing in-process tracked displays anyway."
        );
    }
    if let Journal::Loaded(entries) = journal {
        for entry in entries {
            if !guids.contains(&entry.guid) {
                guids.push(entry.guid);
            }
        }
    }
    if guids.is_empty() {
        debug!("No in-process or securely recoverable virtual display GUIDs to remove.");
        return readable;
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
    all_removed && readable
}

/// The active display of the stable ID's EDID identity, else the inactive one, else a match by
/// output or client name
pub fn resolve_stable_device_id(
    guid: GUID,
    stable_id: &str,
    preferred_output: &str,
    client_name: &str,
    allow_any: bool,
) -> Option<String> {
    let fallback = || {
        vdbackend::resolve_active_device_id(
            Driver::Sunshine,
            preferred_output,
            client_name,
            allow_any,
        )
    };
    if stable_id.is_empty() {
        return fallback();
    }
    let display_id = get_display_id(guid);
    debug!(
        "Resolving active virtual display device_id from stable_id='{stable_id}' display_id={display_id} preferred_output='{preferred_output}' client_name='{client_name}'."
    );
    let mut inactive = None;
    for device in enumerate_sunshine() {
        if device.device_id.is_empty() || !matches_display_identity(&device, display_id) {
            continue;
        }
        if vdbackend::is_usable(&device) {
            debug!(
                "Resolved active virtual display by stable EDID identity: device_id='{}'.",
                device.device_id
            );
            return Some(device.device_id);
        }
        inactive.get_or_insert(device.device_id);
    }
    if let Some(id) = inactive {
        debug!(
            "Resolved inactive virtual display fallback by stable EDID identity: device_id='{id}'."
        );
        return Some(id);
    }
    debug!(
        "No virtual display matched stable EDID identity for stable_id='{stable_id}'; falling back to exact display/client names."
    );
    fallback()
}

pub fn supports_frame_push() -> bool {
    let Ok((transport, _)) = vdcontrol::open_first() else {
        return false;
    };
    let capabilities = transport.query_frame_transport_capabilities();
    capabilities.is_ok()
        && capabilities.value.capabilities & vdcontrol::FRAME_TRANSPORT_KEYED_MUTEX_RING
            == vdcontrol::FRAME_TRANSPORT_KEYED_MUTEX_RING
        && capabilities.value.max_ring_slots == vdcontrol::FRAME_RING_SLOTS
}

/// The owner-authenticated frame-push target of an output, with its control device's path
pub fn get_frame_push_target(
    output: &str,
) -> Option<(FrameTransportTarget, OwnerCapability, Vec<u16>)> {
    if output.is_empty() {
        return None;
    }
    let device_id =
        vdbackend::resolve_device_id(Driver::Sunshine, output).filter(|id| !id.is_empty())?;
    let mut owned: Option<Lease> = None;
    for guid in TRACKED.lock().unwrap().clone() {
        let Some(lease) = get_lease(guid).filter(|lease| {
            lease.owner.is_some()
                && lease
                    .device_id
                    .as_ref()
                    .is_some_and(|id| id.eq_ignore_ascii_case(&device_id))
        }) else {
            continue;
        };
        if owned.is_some() {
            warn!(
                "Frame-push target lookup found more than one owned lease for output '{output}'."
            );
            return None;
        }
        owned = Some(lease);
    }
    let lease = owned?;
    let (transport, path) = vdcontrol::open_first().ok()?;
    let owner = lease.owner?;
    let target = transport.query_frame_transport_target(&FrameTransportTargetRequest::of(
        lease.lease_id,
        lease.display_id,
        owner,
    ));
    target.is_ok().then_some((target.value, owner, path))
}

// Recovery monitors

#[derive(Clone, Default)]
struct RecoveryTarget {
    display_name: Option<String>,
    device_id: Option<String>,
    monitor_path: Option<String>,
}

impl RecoveryTarget {
    fn get_normalized_path(&self) -> Option<String> {
        self.monitor_path
            .as_ref()
            .filter(|path| !path.is_empty())
            .map(|path| normalize_display_name(path))
    }

    fn get_normalized_name(&self) -> Option<String> {
        self.display_name
            .as_ref()
            .filter(|name| !name.is_empty())
            .map(|name| normalize_display_name(name))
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetPresence {
    Missing,
    Inactive,
    Active,
    Unknown,
}

/// A capture observation of a fresh frame after an in-place reactivation; retries capture
/// initialization a bounded number of times
struct Confirmation {
    observation: *mut c_void,
    retry_after: Instant,
    attempts: u32,
}

impl Drop for Confirmation {
    fn drop(&mut self) {
        unsafe { (host().release_capture)(self.observation) };
    }
}

enum CaptureProgress {
    Waiting,
    Retry,
    Stalled,
    Confirmed,
}

/// The lease a capture confirmation watches
struct Watched {
    confirmation: Confirmation,
    lease_id: u64,
    display_id: u64,
    device_id: String,
}

fn has_active_paths() -> Option<bool> {
    for _ in 0..3 {
        let (mut path_count, mut mode_count) = (0, 0);
        if unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        } != ERROR_SUCCESS
        {
            return None;
        }
        // QueryDisplayConfig takes no null buffers, even for an empty topology
        let (mut path_count, mut mode_count) = (path_count.max(1), mode_count.max(1));
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        let result = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if result == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        return (result == ERROR_SUCCESS).then_some(path_count != 0);
    }
    None
}

fn get_ccd_presence(device_id: &str) -> TargetPresence {
    let Some((paths, _)) = vdisplay::query_all_paths() else {
        return TargetPresence::Unknown;
    };
    let (mut matched, mut active, mut available, mut identity_unavailable) =
        (false, false, false, false);
    for path in &paths {
        let (id, monitor_path) = vdisplay::get_path_identity(path);
        if id.is_empty() && monitor_path.is_empty() {
            identity_unavailable = true;
            continue;
        }
        if id.is_empty() || !id.eq_ignore_ascii_case(device_id) {
            continue;
        }
        matched = true;
        active |= vdisplay::is_active(path);
        available |= path.targetInfo.targetAvailable.as_bool();
    }
    match (matched, active, available) {
        (false, ..) if identity_unavailable => TargetPresence::Unknown,
        (false, ..) => TargetPresence::Missing,
        (true, true, _) => TargetPresence::Active,
        // An exact but unavailable target can't be reactivated by the helper
        (true, false, available) => {
            if available {
                TargetPresence::Inactive
            } else {
                TargetPresence::Missing
            }
        }
    }
}

struct Monitor {
    request: Request,
    max_attempts: u32,
    confirmed_active: bool,
    target: RecoveryTarget,
    watched: Option<Watched>,
    callbacks: RecoveryCallbacks,
}

// The C++ side builds callbacks that may run on any thread; the observation is a shared_ptr
unsafe impl Send for Monitor {}

impl Monitor {
    fn should_abort(&self, stop: &Stop) -> bool {
        stop.is_stopped() || self.callbacks.should_abort()
    }

    fn describe(&self) -> String {
        self.target.describe(&self.request.guid)
    }

    /// The exact driver lease's presence: a friendly-name match may have adopted another
    /// output's identifiers
    fn get_driver_presence(&self) -> TargetPresence {
        let (Some(lease), Some(transport)) = (get_lease(self.request.guid), get_transport()) else {
            return TargetPresence::Unknown;
        };
        let state = transport.query_display_state();
        if !state.is_ok() {
            return TargetPresence::Unknown;
        }
        match state
            .value
            .get_entries()
            .iter()
            .find(|entry| entry.display_id == lease.display_id && entry.lease_id == lease.lease_id)
        {
            None => TargetPresence::Missing,
            Some(_) => match lease.device_id.as_deref().filter(|id| !id.is_empty()) {
                None => TargetPresence::Unknown,
                Some(id) => get_ccd_presence(id),
            },
        }
    }

    fn get_presence(&mut self) -> TargetPresence {
        let devices = vdisplay::enumerate_devices();
        if devices.is_empty() {
            // An empty list can be a failed query: the independent CCD query and the driver
            // lease decide before the output counts as inactive
            let Some(any_active) = has_active_paths() else {
                return TargetPresence::Unknown;
            };
            let owned = self.get_driver_presence();
            if owned != TargetPresence::Unknown {
                return owned;
            }
            return if any_active {
                TargetPresence::Unknown
            } else {
                TargetPresence::Missing
            };
        }
        let has_stable_identity = self
            .target
            .device_id
            .as_ref()
            .is_some_and(|id| !id.is_empty())
            || self.target.get_normalized_path().is_some();
        let lease = get_lease(self.request.guid);
        let lease_device_id = lease
            .as_ref()
            .and_then(|lease| lease.device_id.clone())
            .filter(|id| !id.is_empty());
        let is_lease_device = |device: &Device| {
            lease_device_id.as_ref().is_some_and(|id| {
                !device.device_id.is_empty() && device.device_id.eq_ignore_ascii_case(id)
            })
        };
        let client_name = self.request.client_name.clone().unwrap_or_default();
        let mut inactive = false;
        let mut weak: Option<Device> = None;
        let mut weak_conflict = false;
        for device in devices.into_iter().filter(is_sunshine_device) {
            let mut strong = is_lease_device(&device);
            if lease_device_id.is_none() {
                if let Some(path) = self.target.get_normalized_path()
                    && !device.monitor_path.is_empty()
                {
                    let normalized = normalize_display_name(&device.monitor_path);
                    strong = !normalized.is_empty() && normalized == path;
                }
                if !strong
                    && let Some(id) = self.target.device_id.as_ref().filter(|id| !id.is_empty())
                    && !device.device_id.is_empty()
                {
                    strong = device.device_id.eq_ignore_ascii_case(id);
                }
            }
            if strong {
                if !device.display_name.is_empty() {
                    let adopt = |current: &Option<String>, found: &str| {
                        if found.is_empty() {
                            current.clone()
                        } else {
                            Some(found.to_owned())
                        }
                    };
                    self.target = RecoveryTarget {
                        display_name: Some(device.display_name.clone()),
                        device_id: adopt(&self.target.device_id, &device.device_id),
                        monitor_path: adopt(&self.target.monitor_path, &device.monitor_path),
                    };
                    return TargetPresence::Active;
                }
                inactive = true;
                continue;
            }
            if !has_stable_identity {
                let weak_match = (!client_name.is_empty()
                    && !device.friendly_name.is_empty()
                    && device.friendly_name.eq_ignore_ascii_case(&client_name))
                    || (self.target.get_normalized_name().is_some()
                        && !device.friendly_name.is_empty()
                        && {
                            let friendly = normalize_display_name(&device.friendly_name);
                            !friendly.is_empty()
                                && Some(friendly) == self.target.get_normalized_name()
                        });
                // With an owned lease, only its device ID can establish presence
                if weak_match && (lease.is_none() || is_lease_device(&device)) && !weak_conflict {
                    if weak.is_none() {
                        weak = Some(device);
                    } else {
                        weak_conflict = true;
                        weak = None;
                    }
                }
            }
        }
        if inactive {
            return TargetPresence::Inactive;
        }
        if let Some(device) = weak.filter(|_| !weak_conflict) {
            let adopt = |current: &Option<String>, found: &str| {
                if found.is_empty() {
                    current.clone()
                } else {
                    Some(found.to_owned())
                }
            };
            let before = self.describe();
            self.target = RecoveryTarget {
                display_name: adopt(&self.target.display_name, &device.display_name),
                device_id: adopt(&self.target.device_id, &device.device_id),
                monitor_path: adopt(&self.target.monitor_path, &device.monitor_path),
            };
            debug!(
                "Virtual display recovery monitor adopted unique identifiers via client_name '{client_name}': {before} -> {}",
                self.describe()
            );
            return if device.display_name.is_empty() {
                TargetPresence::Inactive
            } else {
                TargetPresence::Active
            };
        }
        self.get_driver_presence()
    }

    fn lock_operation(&self, stop: &Stop) -> Option<ReentrantMutexGuard<'static, ()>> {
        loop {
            if let Some(guard) = OPERATION.try_lock() {
                return (!self.should_abort(stop)).then_some(guard);
            }
            if self.should_abort(stop) || stop.wait(Duration::from_millis(25)) {
                return None;
            }
        }
    }

    /// Reactivates the exact owned output through the display helper, then watches capture for
    /// a fresh frame
    fn reactivate(&mut self, stop: &Stop) -> bool {
        let Some(lease) = get_lease(self.request.guid) else {
            return false;
        };
        let Some(device_id) = lease.device_id.clone().filter(|id| !id.is_empty()) else {
            return false;
        };
        struct Context<'a> {
            monitor: &'a Monitor,
            lease: &'a Lease,
            device_id: &'a str,
            stop: &'a Stop,
            // A generic recovery caller may hold the operation lock while entering helper
            // admission: it's only ever try-locked here, and held until the reactivation returns
            operation: RefCell<Option<ReentrantMutexGuard<'static, ()>>>,
        }
        unsafe extern "C" fn validate(context: *mut c_void) -> bool {
            let context = unsafe { &*context.cast::<Context>() };
            let Some(guard) = OPERATION.try_lock() else {
                return false;
            };
            *context.operation.borrow_mut() = Some(guard);
            let current = get_lease(context.monitor.request.guid);
            let transport = get_transport();
            let owned = current.is_some_and(|current| {
                current.lease_id == context.lease.lease_id
                    && current.display_id == context.lease.display_id
                    && current.device_id.is_some_and(|id| {
                        !id.is_empty() && id.eq_ignore_ascii_case(context.device_id)
                    })
            });
            if !owned
                || !is_responsive(transport.as_deref())
                || !does_provenance_match(context.monitor.request.guid, "live-session reactivation")
                || context.monitor.should_abort(context.stop)
            {
                return false;
            }
            let state = transport.unwrap().query_display_state();
            state.is_ok()
                && state.value.get_entries().iter().any(|entry| {
                    entry.display_id == context.lease.display_id
                        && entry.lease_id == context.lease.lease_id
                })
        }
        unsafe extern "C" fn cancelled(context: *mut c_void) -> bool {
            let context = unsafe { &*context.cast::<Context>() };
            context.monitor.should_abort(context.stop)
        }
        let context = Context {
            monitor: self,
            lease: &lease,
            device_id: &device_id,
            stop,
            operation: RefCell::new(None),
        };
        let id = vdbackend::to_c_string(&device_id);
        let repaired = unsafe {
            (host().reactivate)(
                id.as_ptr(),
                ptr::from_ref(&context).cast_mut().cast(),
                validate,
                cancelled,
            )
        };
        let operation = context.operation.into_inner();
        if !repaired || self.should_abort(stop) || self.get_presence() != TargetPresence::Active {
            return false;
        }
        let observation = unsafe { (host().watch_capture)(id.as_ptr()) };
        self.watched = Some(Watched {
            confirmation: Confirmation {
                observation,
                retry_after: Instant::now() + Duration::from_secs(5),
                attempts: 1,
            },
            lease_id: lease.lease_id,
            display_id: lease.display_id,
            device_id,
        });
        (host().switch_display)();
        // Capture reinitializes outside the operation lock; the observation stays until a frame
        // of the new capture instance arrives
        drop(operation);
        true
    }

    fn poll_confirmation(&mut self, now: Instant) -> CaptureProgress {
        let Some(watched) = &mut self.watched else {
            return CaptureProgress::Waiting;
        };
        let confirmation = &mut watched.confirmation;
        if unsafe { (host().is_capture_observed)(confirmation.observation) } {
            self.watched = None;
            return CaptureProgress::Confirmed;
        }
        if now < confirmation.retry_after || confirmation.attempts > 3 {
            return CaptureProgress::Waiting;
        }
        confirmation.retry_after = now + Duration::from_secs(5);
        confirmation.attempts += 1;
        if confirmation.attempts > 3 {
            CaptureProgress::Stalled
        } else {
            CaptureProgress::Retry
        }
    }

    /// Whether to keep monitoring
    fn check_confirmation(&mut self, now: Instant, stop: &Stop) -> bool {
        let Some(_operation) = OPERATION.try_lock() else {
            return true;
        };
        let lease = get_lease(self.request.guid);
        let matches = lease
            .as_ref()
            .zip(self.watched.as_ref())
            .is_some_and(|(lease, watched)| {
                lease.lease_id == watched.lease_id
                    && lease.display_id == watched.display_id
                    && lease.device_id.as_ref().is_some_and(|id| {
                        !id.is_empty()
                            && !watched.device_id.is_empty()
                            && id.eq_ignore_ascii_case(&watched.device_id)
                    })
            });
        if !matches
            || !does_provenance_match(self.request.guid, "capture reactivation confirmation")
            || self.should_abort(stop)
        {
            return false;
        }
        match self.poll_confirmation(now) {
            CaptureProgress::Confirmed => info!(
                "Reactivated owned virtual display in place and observed a fresh frame for {}",
                self.describe()
            ),
            CaptureProgress::Retry => (host().switch_display)(),
            CaptureProgress::Stalled => error!(
                "Owned monitor is active, but capture has not resumed after three initialization attempts for {}",
                self.describe()
            ),
            CaptureProgress::Waiting => {}
        }
        true
    }

    fn recover(&mut self, stop: &Stop) -> bool {
        // A capability failure isn't a driver-health failure: only the transport is reopened
        if self.request.requested_resolution_only
            && (!ensure_transport_responsive(
                "Virtual display catalog recovery preflight",
                stop,
                Recovery::TransportOnly,
            ) || !supports_catalog())
        {
            return false;
        }
        if !release_probe_display(self.request.guid, self.request.client_uid.as_deref(), stop) {
            return false;
        }
        let Some(_operation) = self.lock_operation(stop) else {
            return false;
        };
        set_driver_status(STATUS_UNKNOWN, SELECTION_UNKNOWN);
        if !ensure_ready_with(false, stop) {
            warn!(
                "Virtual display recovery: driver not ready for {}",
                self.describe()
            );
            return false;
        }
        if self.should_abort(stop) {
            return false;
        }
        // Reopening a healthy transport would invalidate the display's adapter provenance
        if !ensure_transport_responsive("Virtual display recovery", stop, Recovery::TransportOnly) {
            warn!(
                "Virtual display recovery: driver transport unavailable for {}",
                self.describe()
            );
            return false;
        }
        set_driver_status(STATUS_OK, SELECTION_VIBESHINE);
        if self.should_abort(stop) {
            return false;
        }
        // The watchdog's own transport is refreshed even when the shared one stays healthy
        let failed = WATCHDOG.lock().unwrap().failed.clone();
        if let Some(failed) = failed
            && !start_watchdog_with(failed, stop, Recovery::TransportOnly)
        {
            warn!(
                "Virtual display recovery: failed to restart watchdog ping thread for {}",
                self.describe()
            );
        }
        if self.should_abort(stop) {
            return false;
        }
        set_feeding(true);
        let Some(created) = self.request.create_with(stop) else {
            warn!(
                "Virtual display recovery: createVirtualDisplay failed for {}",
                self.describe()
            );
            return false;
        };
        let remove_recreated = |target: &str| {
            debug!("Virtual display recovery cleaning up a recreated display for {target}");
            if !remove_with(self.request.guid, false, stop) {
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
        if !self
            .callbacks
            .publish(&created, stop, &target, || self.should_abort(stop))
        {
            remove_recreated(&target);
            return false;
        }
        true
    }

    fn run(mut self, stop: Stop) {
        let mut attempts = 0;
        let mut reactivations = 0;
        let mut backoff_cycles = 0;
        let mut observed_active = self.confirmed_active;
        let mut active_since = self.confirmed_active.then(Instant::now);
        let mut inactive_since: Option<Instant> = None;
        let mut missing_since: Option<Instant> = None;
        let mut cooldown_until = Instant::now() + RECOVERY_INITIAL_SETTLE_GRACE;
        // No recovery during the initial settle grace, to stay out of the helper's topology
        // work; an initially inactive target still needs observations to establish history
        while Instant::now() < cooldown_until {
            if self.should_abort(&stop) {
                debug!(
                    "Virtual display recovery monitor aborted for {}",
                    self.describe()
                );
                return;
            }
            if !observed_active && self.get_presence() == TargetPresence::Active {
                observed_active = true;
                active_since = Some(Instant::now());
                debug!(
                    "Virtual display recovery monitor observed initial activation for {}.",
                    self.describe()
                );
            }
            let remaining = cooldown_until
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1));
            if stop.wait(RECOVERY_CHECK_INTERVAL.min(remaining)) {
                return;
            }
        }
        loop {
            if self.should_abort(&stop) {
                debug!(
                    "Virtual display recovery monitor aborted for {}",
                    self.describe()
                );
                return;
            }
            let now = Instant::now();
            let presence = self.get_presence();
            if presence == TargetPresence::Unknown {
                if stop.wait(RECOVERY_CHECK_INTERVAL) {
                    return;
                }
                continue;
            }
            if presence == TargetPresence::Active {
                if self.watched.is_some() {
                    active_since = None;
                    if !self.check_confirmation(now, &stop) {
                        return;
                    }
                    if stop.wait(RECOVERY_CHECK_INTERVAL) {
                        return;
                    }
                    continue;
                }
                observed_active = true;
                backoff_cycles = 0;
                missing_since = None;
                inactive_since = None;
                match active_since {
                    None => active_since = Some(now),
                    Some(since) if now - since >= RECOVERY_STABLE_REQUIREMENT => {
                        attempts = 0;
                        reactivations = 0;
                    }
                    Some(_) => {}
                }
                if stop.wait(RECOVERY_CHECK_INTERVAL) {
                    return;
                }
                continue;
            }
            active_since = None;
            self.watched = None;
            // A new target may enumerate before the helper activates it: no identity without
            // active history is ever recovered
            if !observed_active {
                if stop.wait(RECOVERY_CHECK_INTERVAL) {
                    return;
                }
                continue;
            }
            // A grace window after recovery lets the display and helper APPLY settle
            if now < cooldown_until {
                if presence == TargetPresence::Missing {
                    missing_since = None;
                } else {
                    inactive_since = None;
                }
                if stop.wait(RECOVERY_CHECK_INTERVAL) {
                    return;
                }
                continue;
            }
            let (issue_since, grace, label) = if presence == TargetPresence::Missing {
                inactive_since = None;
                (&mut missing_since, RECOVERY_MISSING_GRACE, "missing")
            } else {
                missing_since = None;
                (&mut inactive_since, RECOVERY_INACTIVE_GRACE, "inactive")
            };
            let Some(since) = *issue_since else {
                *issue_since = Some(now);
                if stop.wait(RECOVERY_CHECK_INTERVAL) {
                    return;
                }
                continue;
            };
            let issue_for = now - since;
            if presence == TargetPresence::Inactive
                && reactivations < REACTIVATION_ATTEMPTS
                && issue_for >= REACTIVATION_INTERVAL * (reactivations + 1)
            {
                reactivations += 1;
                if self.reactivate(&stop) {
                    inactive_since = None;
                    cooldown_until = Instant::now() + RECOVERY_POST_SUCCESS_GRACE;
                }
                if stop.wait(REACTIVATION_INTERVAL) {
                    return;
                }
                continue;
            }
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

/// Recreates the display when it disappears and reactivates it when it stays inactive
pub fn schedule_recovery_monitor(raw: &RawRecovery) {
    let to_option = vdbackend::to_option;
    let monitor = Monitor {
        request: Request {
            client_uid: Some(to_option(raw.client_uid).unwrap_or_default()),
            client_name: Some(to_option(raw.client_name).unwrap_or_default()),
            hdr_profile: to_option(raw.hdr_profile),
            width: raw.width,
            height: raw.height,
            fps: raw.fps,
            refresh_millihz: raw.refresh_millihz,
            descriptor_millihz: raw.descriptor_millihz,
            guid: unsafe { *raw.guid },
            hdr_requested: (raw.hdr_requested >= 0).then_some(raw.hdr_requested == 1),
            replace_existing: true,
            preserve_peers: false,
            requested_resolution_only: raw.requested_resolution_only,
        },
        max_attempts: raw.max_attempts,
        confirmed_active: raw.confirmed_active,
        target: RecoveryTarget {
            display_name: to_option(raw.display_name),
            device_id: to_option(raw.device_id),
            monitor_path: to_option(raw.monitor_path),
        },
        watched: None,
        callbacks: raw.take_callbacks(),
    };
    if monitor.max_attempts == 0 {
        return;
    }
    if RECOVERY_MONITORS.is_shutdown() {
        debug!("Virtual display recovery monitor skipped during process shutdown.");
        return;
    }
    let has = |value: &Option<String>| value.as_ref().is_some_and(|value| !value.is_empty());
    if !has(&monitor.target.device_id)
        && !has(&monitor.target.display_name)
        && !has(&monitor.request.client_name)
    {
        debug!("Virtual display recovery monitor skipped: no identifiers available.");
        return;
    }
    if monitor.should_abort(&Stop::default()) {
        debug!(
            "Virtual display recovery monitor skipped for {}: already aborted before scheduling.",
            monitor.describe()
        );
        return;
    }
    debug!(
        "Virtual display recovery monitor scheduled for {} (max_attempts={}{}",
        monitor.describe(),
        monitor.max_attempts,
        if monitor.confirmed_active {
            ", active confirmed)."
        } else {
            ", awaiting first active observation)."
        }
    );
    let key = format_guid(&monitor.request.guid);
    if !RECOVERY_MONITORS.start(key.clone(), move |stop| monitor.run(stop)) {
        warn!("Virtual display recovery monitor could not be started for {key}.");
    }
}

/// Our driver's monitors keep their calibration associations: by the default EDID's hardware ID
/// in the path, else by enumerated identity
pub fn is_own_monitor(monitor_path: &str) -> bool {
    let upper = monitor_path.to_ascii_uppercase();
    let has_hardware_id = upper.match_indices("DISPLAY#SDD").any(|(offset, _)| {
        let product = upper.as_bytes()[offset + 11..]
            .iter()
            .take(5)
            .collect::<Vec<_>>();
        (offset == 0 || upper.as_bytes()[offset - 1] == b'\\')
            && product.len() == 5
            && matches!(product[0], b'4' | b'5')
            && product[1..4].iter().all(|c| c.is_ascii_hexdigit())
            && *product[4] == b'#'
    });
    has_hardware_id
        || vdisplay::enumerate_devices().iter().any(|device| {
            !device.monitor_path.is_empty()
                && device.monitor_path.eq_ignore_ascii_case(monitor_path)
                && is_sunshine_device(device)
        })
}

/// Our driver's displays, none while it's absent
pub fn enumerate_displays() -> Vec<vdbackend::DisplayInfo> {
    if !is_installed() {
        return Vec::new();
    }
    vdbackend::enumerate_displays(Driver::Sunshine)
}
