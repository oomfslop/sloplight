//! The display helper process and the display changes run through it: APPLY with its deferral,
//! REVERT with the failed-restore observer, DISARM, the helper watchdog and virtual display cleanup

use std::collections::{BTreeSet, HashSet};
use std::ffi::{c_char, c_void};
use std::os::windows::io::OwnedHandle;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock};
use std::thread::{self, JoinHandle, ThreadId, sleep};
use std::time::{Duration, Instant};

use display::types::{EnumeratedDevice, SingleDisplayConfiguration};
use log::{debug, error, info, warn};
use parking_lot::{Mutex as TimedMutex, MutexGuard};
use serde::Deserialize;
use serde_json::{Value, json};
use windows::Win32::Foundation::{
    GetLastError, HANDLE, HLOCAL, LocalFree, WAIT_EVENT, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    DuplicateTokenEx, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, SecurityImpersonation,
    SetTokenInformation, TOKEN_ACCESS_MASK, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY,
    TOKEN_DUPLICATE, TOKEN_QUERY, TokenPrimary, TokenSessionId,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::SystemServices::MAXIMUM_ALLOWED;
use windows::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
    CreateProcessW, GetCurrentProcess, GetCurrentProcessId, GetExitCodeProcess, GetProcessId,
    OpenProcess, OpenProcessToken, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
    PROCESS_QUERY_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, STARTUPINFOW,
    TerminateProcess, WaitForSingleObject,
};
use windows::core::{GUID, PCWSTR, PWSTR, w};

use crate::dhclient::{self, Deadline};
use crate::vdbackend::{self, Driver};
use crate::win::{self, borrow, own};
use crate::{WriteBytes, config, displays, sudovda, sunshine_vd, vdisplay};

#[repr(C)]
pub struct Host {
    /// No stream, launch, startup, teardown, capture, app, remote role or managed client owns a
    /// display; called under the stream lifecycle lock
    are_owners_clear: extern "C" fn() -> bool,
    /// nvhttp::stream_lifecycle_mutex
    try_lock_lifecycle: extern "C" fn() -> bool,
    unlock_lifecycle: extern "C" fn(),
    /// stream::session::running_sessions != 0
    is_streaming: extern "C" fn() -> bool,
    /// RTSP sessions, without reaping the stopping ones
    has_sessions: extern "C" fn() -> bool,
    is_app_running: extern "C" fn() -> bool,
    /// remote_display_topology: generic virtual display cleanup allowed
    is_cleanup_allowed: extern "C" fn() -> bool,
    is_physical_restore_allowed: extern "C" fn() -> bool,
    defer_revert: extern "C" fn(),
    clear_deferred_revert: extern "C" fn(),
    is_lock_screen_active: extern "C" fn() -> bool,
    remember_virtual_display: unsafe extern "C" fn(device_id: *const c_char),
    /// The remembered virtual display device IDs, one write each
    get_virtual_displays: unsafe extern "C" fn(context: *mut c_void, write: WriteBytes),
}

static HOST: OnceLock<Host> = OnceLock::new();

pub fn init(host: Host) {
    let _ = HOST.set(host);
}

fn host() -> &'static Host {
    HOST.get().expect("dhhost::init wasn't called")
}

const APPLY_BUDGET: Duration = Duration::from_secs(15);
/// Clients abandon an RTSP session after ~10 s without video
pub const STREAM_START_APPLY_BUDGET: Duration = Duration::from_secs(8);
const TOPOLOGY_WAIT: Duration = Duration::from_secs(6);
const IPC_READY_TIMEOUT: Duration = Duration::from_millis(5000);
const DISARM_BUDGET_MS: i32 = 150;
const STREAM_START_DISARM_RECONNECT: Duration = Duration::from_millis(750);
const DISARM_THROTTLE: Duration = Duration::from_millis(150);
const DEFERRED_APPLY_DELAY: Duration = Duration::from_millis(2000);
const MAX_DEFERRED_APPLY_ATTEMPTS: u32 = 6;
const PING_TIMEOUT_MS: i32 = 5000;
const SHUTDOWN_PING_TIMEOUT_MS: i32 = 250;
const FORCE_KILL_WAIT_MS: u32 = 2000;
const HELPER_EXE: &str = "sunshine_display_helper.exe";

type Cancel<'a> = Option<&'a dyn Fn() -> bool>;

fn is_cancelled(cancel: Cancel) -> bool {
    cancel.is_some_and(|cancel| cancel())
}

fn is_expired(deadline: Deadline) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

fn is_stopped(cancel: Cancel, deadline: Deadline) -> bool {
    is_cancelled(cancel) || is_expired(deadline)
}

fn get_slice(requested: Duration, deadline: Deadline) -> Duration {
    deadline.map_or(requested, |deadline| {
        requested.min(deadline.saturating_duration_since(Instant::now()))
    })
}

/// False once cancelled or past the deadline
fn sleep_cancellable(duration: Duration, cancel: Cancel, deadline: Deadline) -> bool {
    let end = Instant::now() + duration;
    loop {
        if is_stopped(cancel, deadline) {
            return false;
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        let wait = get_slice(left.min(Duration::from_millis(50)), deadline);
        if wait.is_zero() {
            return false;
        }
        sleep(wait);
    }
}

/// Blocks without a cancel or deadline, else polls in 25 ms slices
fn lock_cancellable<'a, T>(
    mutex: &'a TimedMutex<T>,
    cancel: Cancel,
    deadline: Deadline,
) -> Option<MutexGuard<'a, T>> {
    if cancel.is_none() && deadline.is_none() {
        return Some(mutex.lock());
    }
    loop {
        if let Some(guard) = mutex.try_lock() {
            return (!is_stopped(cancel, deadline)).then_some(guard);
        }
        if !sleep_cancellable(Duration::from_millis(25), cancel, deadline) {
            return None;
        }
    }
}

static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Microseconds since the epoch, never 0 so that 0 marks an unset stamp
fn now_us() -> u64 {
    EPOCH.elapsed().as_micros() as u64 + 1
}

fn is_recent(stamp: &AtomicU64, now: u64, window: Duration) -> bool {
    let stamp = stamp.load(Ordering::Relaxed);
    stamp != 0 && now.saturating_sub(stamp) < window.as_micros() as u64
}

fn reset_connection() {
    dhclient::reset_connection_cancellable(&|| false, None);
}

fn get_dd() -> Value {
    config::get_setting("video", "dd")
}

fn get_log_level() -> i64 {
    config::get_setting("sunshine", "min_log_level")
        .as_i64()
        .unwrap_or(2)
        .clamp(0, 6)
}

pub fn uses_sunshine_driver() -> bool {
    get_dd()["use_sunshine_virtual_display_driver"]
        .as_bool()
        .unwrap_or(true)
}

/// Whether display automation is configured or the active session streams a virtual display
fn is_feature_enabled() -> bool {
    get_dd()["configuration_option"].as_u64().unwrap_or(0) != 0
        || matches!(
            config::get_setting("video", "virtual_display_mode").as_u64(),
            Some(1 | 2)
        )
        || SESSION
            .lock()
            .unwrap()
            .active
            .as_ref()
            .is_some_and(|active| active.virtual_display)
}

fn is_user_session_ready() -> bool {
    win::get_user_token(false).is_some()
}

fn remember_virtual_display(device_id: &str) {
    if device_id.is_empty() {
        return;
    }
    let id = vdbackend::to_c_string(device_id);
    unsafe { (host().remember_virtual_display)(id.as_ptr()) };
}

/// The configured exclusions and every virtual display we've managed: a baseline taken with
/// one active "restores" the physical monitors away (vibeshine#223)
fn get_snapshot_exclusions() -> Vec<String> {
    unsafe extern "C" fn write(context: *mut c_void, data: *const u8, length: usize) {
        let ids = unsafe { &mut *context.cast::<Vec<String>>() };
        let id = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(data, length) });
        if !ids
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&id))
        {
            ids.push(id.into_owned());
        }
    }
    let mut ids: Vec<String> =
        serde_json::from_value(get_dd()["snapshot_exclude_devices"].clone()).unwrap_or_default();
    unsafe { (host().get_virtual_displays)((&raw mut ids).cast(), write) };
    ids
}

// Virtual displays of the configured driver

fn enumerate_virtual_displays() -> Vec<vdbackend::DisplayInfo> {
    if uses_sunshine_driver() {
        sunshine_vd::enumerate_displays()
    } else {
        vdbackend::enumerate_displays(Driver::Sudovda)
    }
}

pub fn is_virtual_display_output(id: &str) -> bool {
    if uses_sunshine_driver() {
        vdbackend::classify_output(Driver::Sunshine, id) == Some(true)
    } else {
        !id.is_empty() && vdbackend::classify_output(Driver::Sudovda, id) == Some(true)
    }
}

fn set_feeding(enable: bool) {
    let Some(_scope) = vdisplay::enter_mutation() else {
        return;
    };
    if uses_sunshine_driver() {
        sunshine_vd::set_feeding(enable);
    } else {
        crate::vdriver::set_sudovda_feeding(enable);
    }
}

/// A retained display may come from either driver after a configuration change
fn cancel_recovery_monitors(guid: Option<GUID>) {
    match guid {
        Some(guid) => {
            sunshine_vd::cancel_recovery_monitor(guid);
            sudovda::cancel_recovery_monitor(guid);
        }
        None => {
            sunshine_vd::cancel_all_recovery_monitors();
            sudovda::cancel_all_recovery_monitors();
        }
    }
}

#[derive(Clone)]
struct CleanupTarget {
    sunshine: bool,
    guid: GUID,
    device_id: String,
}

impl CleanupTarget {
    fn get_all() -> Vec<Self> {
        let of = |sunshine, targets: Vec<(GUID, String)>| {
            targets.into_iter().map(move |(guid, device_id)| Self {
                sunshine,
                guid,
                device_id,
            })
        };
        of(true, sunshine_vd::get_cleanup_targets())
            .chain(of(false, sudovda::get_cleanup_targets()))
            .collect()
    }

    fn get_key(&self) -> String {
        format!(
            "{}:{}:{:?}",
            if self.sunshine { 1 } else { 2 },
            self.device_id,
            self.guid
        )
    }

    fn is_tracked(&self) -> bool {
        if self.sunshine {
            sunshine_vd::does_cleanup_target_match(self.guid, &self.device_id)
        } else {
            sudovda::does_cleanup_target_match(self.guid, &self.device_id)
        }
    }

    fn remove(&self) -> bool {
        if self.sunshine {
            sunshine_vd::remove_cleanup_target(self.guid, &self.device_id)
        } else {
            sudovda::remove_cleanup_target(self.guid, &self.device_id)
        }
    }
}

// The helper process

/// ProcessHandler's process: kept after it exits until replaced or waited for
static HELPER: TimedMutex<Option<OwnedHandle>> = TimedMutex::new(None);

static RESTORE_EXPECTED: AtomicBool = AtomicBool::new(false);
static RESTORE_GENERATION: AtomicU64 = AtomicU64::new(0);
static FINAL_CLEANUP_GENERATION: AtomicU64 = AtomicU64::new(0);
static DISARMED_GENERATION: AtomicU64 = AtomicU64::new(0);
static LAST_REVERT: AtomicU64 = AtomicU64::new(0);
static LAST_DISARM_ATTEMPT: AtomicU64 = AtomicU64::new(0);
static LAST_DISARM_SUCCESS: AtomicU64 = AtomicU64::new(0);
static LAST_START_FAILURE: AtomicU64 = AtomicU64::new(0);
/// A single failure right after a helper served fine is usually one lost race: it costs one
/// free retry before the cooldown, which would leave a live stream without display control
static START_FAILURES: AtomicUsize = AtomicUsize::new(0);
/// For the capture's stabilization delay after topology changes
static LAST_APPLY: Mutex<Option<Instant>> = Mutex::new(None);
static APPLY_GENERATION: AtomicU64 = AtomicU64::new(0);

fn terminate_helper(process: &Option<OwnedHandle>) {
    dhclient::set_expected_process_id(0);
    dhclient::clear_endpoint();
    if let Some(process) = process
        && unsafe { TerminateProcess(borrow(process), 1) }.is_err()
    {
        warn!(
            "TerminateProcess failed, error={}",
            unsafe { GetLastError() }.0
        );
    }
}

fn is_alive(process: &OwnedHandle) -> bool {
    (unsafe { WaitForSingleObject(borrow(process), 0) }) == WAIT_TIMEOUT
}

fn get_exit_code(process: &OwnedHandle) -> u32 {
    let mut code = 0;
    let _ = unsafe { GetExitCodeProcess(borrow(process), &mut code) };
    code
}

/// None when cancelled
fn wait_process(
    process: HANDLE,
    timeout_ms: u32,
    cancel: Cancel,
    deadline: Deadline,
) -> Option<WAIT_EVENT> {
    let end = Instant::now() + Duration::from_millis(timeout_ms.into());
    let end = deadline.map_or(end, |deadline| deadline.min(end));
    loop {
        if is_cancelled(cancel) {
            return None;
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Some(WAIT_TIMEOUT);
        }
        let result = unsafe { WaitForSingleObject(process, left.as_millis().min(50) as u32) };
        if result != WAIT_TIMEOUT {
            return Some(result);
        }
    }
}

fn is_helper_running(cancel: Cancel, deadline: Deadline) -> bool {
    let Some(helper) = lock_cancellable(&HELPER, Some(&|| is_cancelled(cancel)), deadline) else {
        return false;
    };
    helper.as_ref().is_some_and(is_alive)
}

fn is_start_cooldown_active() -> bool {
    let last = LAST_START_FAILURE.load(Ordering::Relaxed);
    let cooldown = Duration::from_secs(30).as_micros() as u64;
    let elapsed = now_us().saturating_sub(last);
    if last == 0 || elapsed >= cooldown {
        return false;
    }
    warn!(
        "Display helper: skipping helper start during failure cooldown ({}ms remaining).",
        (cooldown - elapsed) / 1000
    );
    true
}

fn note_start_failure(reason: &str) {
    let failures = START_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
    if failures < 2 {
        warn!("Display helper: start failed after {reason}; retrying without a cooldown.");
        return;
    }
    LAST_START_FAILURE.store(now_us(), Ordering::Relaxed);
    warn!(
        "Display helper: helper start failure cooldown armed after {reason} ({failures} consecutive failures)."
    );
}

fn kill_helper_processes(helper: &Option<OwnedHandle>, cancel: Cancel, deadline: Deadline) -> bool {
    if is_stopped(cancel, deadline) {
        return false;
    }
    terminate_helper(helper);
    if is_cancelled(cancel) {
        return false;
    }
    let (ids, complete) = win::find_process_ids(&[HELPER_EXE]);
    if !complete {
        warn!("Display helper: process enumeration failed during cleanup.");
    }
    let current = unsafe { GetCurrentProcessId() };
    for pid in ids.into_iter().filter(|&pid| pid != current) {
        if is_stopped(cancel, deadline) {
            return false;
        }
        let Ok(process) = (unsafe {
            OpenProcess(
                PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_INFORMATION,
                false,
                pid,
            )
        }) else {
            warn!(
                "Display helper: unable to open external instance (pid={pid}, winerr={}) for termination.",
                unsafe { GetLastError() }.0
            );
            continue;
        };
        let process = own(process);
        if !is_alive(&process) {
            continue;
        }
        warn!("Display helper: terminating external instance (pid={pid}).");
        if unsafe { TerminateProcess(borrow(&process), 1) }.is_err() {
            error!(
                "Display helper: TerminateProcess failed for pid={pid} (winerr={}).",
                unsafe { GetLastError() }.0
            );
            continue;
        }
        match wait_process(borrow(&process), FORCE_KILL_WAIT_MS, cancel, deadline) {
            None => return false,
            Some(WAIT_OBJECT_0) => {}
            Some(_) => warn!(
                "Display helper: external instance pid={pid} did not exit within {FORCE_KILL_WAIT_MS} ms."
            ),
        }
    }
    !is_stopped(cancel, deadline)
}

/// Windows argv quoting, trailing backslashes included
fn quote_argument(argument: &str) -> String {
    let mut quoted = String::from('"');
    let mut backslashes = 0;
    for ch in argument.chars() {
        if ch == '\\' {
            backslashes += 1;
            continue;
        }
        let count = if ch == '"' {
            backslashes * 2 + 1
        } else {
            backslashes
        };
        quoted.extend(std::iter::repeat_n('\\', count));
        quoted.push(ch);
        backslashes = 0;
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}

fn launch_as_system_in_console(
    command: &mut [u16],
    directory: PCWSTR,
    flags: PROCESS_CREATION_FLAGS,
    attributes: Option<*const SECURITY_ATTRIBUTES>,
    info: &mut PROCESS_INFORMATION,
) -> bool {
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    if session == 0xFFFF_FFFF {
        debug!(
            "Active console session id unavailable; cannot launch SYSTEM child in active session."
        );
        return false;
    }
    let mut token = HANDLE::default();
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_QUERY | TOKEN_ADJUST_SESSIONID,
            &mut token,
        )
    }
    .is_err()
    {
        debug!(
            "OpenProcessToken failed while launching SYSTEM child in active session, winerr={}",
            unsafe { GetLastError() }.0
        );
        return false;
    }
    let token = own(token);
    let mut primary = HANDLE::default();
    if unsafe {
        DuplicateTokenEx(
            borrow(&token),
            TOKEN_ACCESS_MASK(MAXIMUM_ALLOWED),
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        )
    }
    .is_err()
    {
        debug!(
            "DuplicateTokenEx failed while launching SYSTEM child in active session, winerr={}",
            unsafe { GetLastError() }.0
        );
        return false;
    }
    let primary = own(primary);
    if unsafe {
        SetTokenInformation(
            borrow(&primary),
            TokenSessionId,
            (&raw const session).cast(),
            size_of::<u32>() as u32,
        )
    }
    .is_err()
    {
        debug!(
            "SetTokenInformation(TokenSessionId={session}) failed while launching SYSTEM child in active session, winerr={}",
            unsafe { GetLastError() }.0
        );
        return false;
    }
    let mut environment: *mut c_void = std::ptr::null_mut();
    if unsafe { CreateEnvironmentBlock(&mut environment, Some(borrow(&primary)), false) }.is_err() {
        debug!(
            "CreateEnvironmentBlock failed while launching SYSTEM child in active session, winerr={}",
            unsafe { GetLastError() }.0
        );
        environment = std::ptr::null_mut();
    }
    // The default desktop, else Winlogon's on the lock or login screen
    let mut launched = None;
    for (desktop, label) in [
        (w!("winsta0\\default"), "default"),
        (w!("winsta0\\winlogon"), "winlogon"),
    ] {
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_ptr().cast_mut()),
            ..Default::default()
        };
        if unsafe {
            CreateProcessAsUserW(
                Some(borrow(&primary)),
                PCWSTR::null(),
                Some(PWSTR(command.as_mut_ptr())),
                attributes,
                attributes,
                false,
                flags,
                (!environment.is_null()).then_some(environment.cast_const()),
                directory,
                &startup,
                info,
            )
        }
        .is_ok()
        {
            launched = Some(label);
            break;
        }
    }
    if !environment.is_null() {
        let _ = unsafe { DestroyEnvironmentBlock(environment) };
    }
    match launched {
        Some(desktop) => info!(
            "Launched SYSTEM child in active console session (session_id={session}, pid={}, desktop={desktop}).",
            info.dwProcessId
        ),
        None => debug!(
            "CreateProcessAsUserW failed while launching SYSTEM child in active session (session_id={session}), winerr={}",
            unsafe { GetLastError() }.0
        ),
    }
    launched.is_some()
}

/// Launches the helper hidden and outside our job, as the console user when we run as SYSTEM.
/// Its process object grants only SYSTEM and Administrators access: it takes privileged commands
/// with the user's token. Refuses while the previous helper still runs.
fn start_helper(
    helper: &mut Option<OwnedHandle>,
    path: &Path,
    arguments: &str,
    allow_system_fallback: bool,
) -> bool {
    if helper.as_ref().is_some_and(is_alive) {
        return false;
    }
    *helper = None;
    let label = path.display();
    debug!("Launching process: {label} with arguments (hidden, detached)");
    let mut command: Vec<u16> = format!("\"{label}\" {arguments}")
        .encode_utf16()
        .chain([0])
        .collect();
    let directory: Vec<u16> = path
        .parent()
        .map(|dir| {
            dir.as_os_str()
                .to_string_lossy()
                .encode_utf16()
                .chain([0])
                .collect()
        })
        .unwrap_or_default();
    let directory = if directory.is_empty() {
        PCWSTR::null()
    } else {
        PCWSTR(directory.as_ptr())
    };
    let system = win::is_running_as_system();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    if system
        && unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("O:SYG:SYD:P(A;;GA;;;SY)(A;;GA;;;BA)"),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .is_err()
    {
        error!(
            "Unable to build restricted child process security descriptor, error={}",
            unsafe { GetLastError() }.0
        );
        return false;
    }
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let attributes = system.then_some(&raw const security);
    let flags = CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB;
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    let create = |command: &mut [u16], info: &mut PROCESS_INFORMATION| {
        unsafe {
            CreateProcessW(
                PCWSTR::null(),
                Some(PWSTR(command.as_mut_ptr())),
                attributes,
                attributes,
                false,
                flags,
                None,
                directory,
                &startup,
                info,
            )
        }
        .is_ok()
    };
    let launched = if !system {
        create(&mut command, &mut info)
    } else if let Some(token) = win::get_user_token(false) {
        let mut environment: *mut c_void = std::ptr::null_mut();
        if unsafe { CreateEnvironmentBlock(&mut environment, Some(borrow(&token)), false) }.is_err()
        {
            error!(
                "CreateEnvironmentBlock failed, error: {}",
                unsafe { GetLastError() }.0
            );
            environment = std::ptr::null_mut();
        }
        let launched = unsafe {
            CreateProcessAsUserW(
                Some(borrow(&token)),
                PCWSTR::null(),
                Some(PWSTR(command.as_mut_ptr())),
                attributes,
                attributes,
                false,
                flags,
                (!environment.is_null()).then_some(environment.cast_const()),
                directory,
                &startup,
                &mut info,
            )
        }
        .is_ok();
        if !environment.is_null() {
            let _ = unsafe { DestroyEnvironmentBlock(environment) };
        }
        launched
    } else if allow_system_fallback {
        warn!("No user session available; launching as SYSTEM: {label}");
        // Display APIs like SetDisplayConfig work better from the active console session
        launch_as_system_in_console(&mut command, directory, flags, attributes, &mut info)
            || create(&mut command, &mut info)
    } else {
        error!("Failed to retrieve user token while launching: {label}");
        if !descriptor.0.is_null() {
            unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
        }
        return false;
    };
    let launch_error = unsafe { GetLastError() }.0;
    if !descriptor.0.is_null() {
        unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    }
    if !launched {
        error!("Failed to launch process: {label}, error: {launch_error}");
        return false;
    }
    drop(own(info.hThread));
    debug!("Process started successfully (pid={})", info.dwProcessId);
    *helper = Some(own(info.hProcess));
    true
}

fn wait_ipc_ready(cancel: Cancel, deadline: Deadline, shutdown_class: bool) -> bool {
    let end = Instant::now() + IPC_READY_TIMEOUT;
    let end = deadline.map_or(end, |deadline| deadline.min(end));
    let cancelled = || is_cancelled(cancel);
    let reset = || dhclient::reset_connection_cancellable(&cancelled, Some(end));
    if is_cancelled(cancel) || Instant::now() >= end || !reset() {
        return false;
    }
    let mut attempts = 0;
    while Instant::now() < end {
        if dhclient::is_shutdown_requested() || is_cancelled(cancel) {
            return false;
        }
        let ping = if cancel.is_some() {
            let timeout = if shutdown_class {
                SHUTDOWN_PING_TIMEOUT_MS
            } else {
                PING_TIMEOUT_MS
            };
            dhclient::send_ping_cancellable(timeout, &cancelled, Some(end))
        } else {
            dhclient::send_ping()
        };
        if ping {
            if attempts > 0 {
                debug!("Display helper IPC became reachable after {attempts} retries.");
            }
            return true;
        }
        attempts += 1;
        if !sleep_cancellable(Duration::from_millis(100), cancel, Some(end)) || !reset() {
            return false;
        }
    }
    warn!(
        "Display helper IPC did not respond within {} ms of helper start.",
        IPC_READY_TIMEOUT.as_millis()
    );
    false
}

fn ensure_helper_started(
    force_restart: bool,
    force_enable: bool,
    cancel: Cancel,
    deadline: Deadline,
    shutdown_class: bool,
) -> bool {
    if !force_enable && !is_feature_enabled() {
        return false;
    }
    let shutting_down = dhclient::is_shutdown_requested();
    let Some(mut helper) = lock_cancellable(&HELPER, cancel, deadline) else {
        return false;
    };
    let cancelled = || is_cancelled(cancel);
    let reset = || dhclient::reset_connection_cancellable(&cancelled, deadline);
    if let Some(process) = helper.as_ref() {
        debug!("Display helper: checking existing process handle...");
        if is_alive(process) {
            let pid = unsafe { GetProcessId(borrow(process)) };
            dhclient::set_expected_process_id(pid);
            debug!("Display helper already running (pid={pid})");
            if !force_restart {
                for _ in 0..2 {
                    if is_stopped(cancel, deadline) {
                        return false;
                    }
                    let ping = if cancel.is_some() {
                        let timeout = if shutdown_class {
                            SHUTDOWN_PING_TIMEOUT_MS
                        } else {
                            PING_TIMEOUT_MS
                        };
                        dhclient::send_ping_cancellable(timeout, &cancelled, deadline)
                    } else {
                        dhclient::send_ping()
                    };
                    if ping {
                        return true;
                    }
                    if !sleep_cancellable(Duration::from_millis(200), cancel, deadline) {
                        return false;
                    }
                }
                if !reset() {
                    return false;
                }
                warn!(
                    "Display helper process ping failed; keeping existing instance and deferring restart."
                );
                note_start_failure("failed ping");
                return false;
            }
            if dhclient::send_ping_fast(100, deadline) {
                debug!(
                    "Display helper hard restart skipped because existing helper accepted a fast ping."
                );
                return true;
            }
            if !reset() {
                return false;
            }
            warn!(
                "Display helper hard restart requested because existing helper did not accept a fast ping."
            );
            warn!(
                "Display helper: hard restart requested; terminating existing instance (pid={pid}) with no grace period."
            );
            if !reset() {
                return false;
            }
            terminate_helper(&helper);
            let process = helper.as_ref().unwrap();
            match wait_process(borrow(process), FORCE_KILL_WAIT_MS, cancel, deadline) {
                None => return false,
                Some(WAIT_OBJECT_0) => info!(
                    "Display helper exited after forced termination (code={}).",
                    get_exit_code(process)
                ),
                Some(WAIT_TIMEOUT) => warn!(
                    "Display helper: process did not exit within {FORCE_KILL_WAIT_MS} ms after termination request; continuing with cleanup."
                ),
                Some(_) => warn!(
                    "Display helper: wait after termination failed (winerr={}); continuing with cleanup.",
                    unsafe { GetLastError() }.0
                ),
            }
            // Fewer named pipe and mutex conflicts on a rapid restart
            if !sleep_cancellable(Duration::from_millis(100), cancel, deadline) {
                return false;
            }
        } else {
            dhclient::set_expected_process_id(0);
            dhclient::clear_endpoint();
            debug!(
                "Display helper process detected as exited (code={}); preparing restart.",
                get_exit_code(process)
            );
        }
    }
    if shutting_down || is_stopped(cancel, deadline) || is_start_cooldown_active() {
        return false;
    }
    if !kill_helper_processes(&helper, cancel, deadline) {
        return false;
    }
    let Some(path) = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("tools").join(HELPER_EXE)))
    else {
        error!("Failed to resolve Sunshine module path; cannot launch display helper.");
        return false;
    };
    if !path.exists() {
        warn!(
            "Display helper not found at: {}. Ensure the tools subdirectory is present and contains {HELPER_EXE}.",
            path.display()
        );
        return false;
    }
    let pipe = format!("sunshine_display_helper_{}", uuid::Uuid::new_v4());
    if !dhclient::create_endpoint(&pipe) {
        error!("Failed to preclaim a private display-helper IPC endpoint.");
        note_start_failure("private IPC endpoint creation failure");
        return false;
    }
    let allow_system_fallback = win::is_running_as_system() && !is_user_session_ready();
    let state_file = config::get_setting("nvhttp", "vibeshine_file_state");
    let arguments = format!(
        "--log-level={} {} --ipc-pipe={pipe} --ipc-parent={}",
        get_log_level(),
        quote_argument(&format!(
            "--restore-state-file={}",
            state_file.as_str().unwrap_or_default()
        )),
        unsafe { GetCurrentProcessId() }
    );
    debug!("Starting display helper: {} {arguments}", path.display());
    if is_stopped(cancel, deadline) {
        dhclient::clear_endpoint();
        return false;
    }
    let mut started = start_helper(&mut helper, &path, &arguments, allow_system_fallback);
    // A hard restart tolerates the old instance still tearing down
    for _ in 0..5 {
        if started || !force_restart {
            break;
        }
        if !sleep_cancellable(Duration::from_millis(150), cancel, deadline) {
            dhclient::clear_endpoint();
            return false;
        }
        started = start_helper(&mut helper, &path, &arguments, allow_system_fallback);
    }
    if !started {
        dhclient::clear_endpoint();
        error!("Failed to start display helper: {}", path.display());
        note_start_failure("process launch failure");
        return false;
    }
    let authorize = |helper: &Option<OwnedHandle>| {
        let process = helper.as_ref().unwrap();
        dhclient::authorize_client(borrow(process))
            .then(|| unsafe { GetProcessId(borrow(process)) })
    };
    let Some(pid) = authorize(&helper) else {
        terminate_helper(&helper);
        dhclient::clear_endpoint();
        note_start_failure("private IPC account authorization failure");
        return false;
    };
    dhclient::set_expected_process_id(pid);
    info!("Display helper successfully started (pid={pid})");
    // The helper connects to its endpoint, or exits before accepting IPC
    for _ in 0..6 {
        if is_stopped(cancel, deadline) {
            return false;
        }
        let wait = get_slice(Duration::from_millis(50), deadline);
        if wait.is_zero() {
            return false;
        }
        let process = helper.as_ref().unwrap();
        if unsafe { WaitForSingleObject(borrow(process), wait.as_millis() as u32) } != WAIT_OBJECT_0
        {
            continue;
        }
        let code = get_exit_code(process);
        if code != 3 {
            dhclient::set_expected_process_id(0);
            dhclient::clear_endpoint();
            error!("Display helper exited unexpectedly with code {code}");
            note_start_failure("unexpected process exit");
            return false;
        }
        warn!(
            "Display helper exited immediately with code 3 (singleton conflict). Retrying after extended cleanup delay..."
        );
        if !sleep_cancellable(Duration::from_millis(1000), cancel, deadline) {
            dhclient::set_expected_process_id(0);
            dhclient::clear_endpoint();
            return false;
        }
        if !start_helper(&mut helper, &path, &arguments, allow_system_fallback) {
            dhclient::set_expected_process_id(0);
            dhclient::clear_endpoint();
            error!("Display helper retry start failed");
            note_start_failure("singleton retry launch failure");
            return false;
        }
        let Some(pid) = authorize(&helper) else {
            terminate_helper(&helper);
            dhclient::clear_endpoint();
            return false;
        };
        dhclient::set_expected_process_id(pid);
        info!("Display helper retry succeeded (pid={pid})");
        if !sleep_cancellable(Duration::from_millis(300), cancel, deadline) {
            return false;
        }
        break;
    }
    // The pipe server's initialization
    if !sleep_cancellable(Duration::from_millis(200), cancel, deadline) {
        return false;
    }
    let ready = wait_ipc_ready(cancel, deadline, shutdown_class);
    if ready {
        START_FAILURES.store(0, Ordering::Relaxed);
        LAST_START_FAILURE.store(0, Ordering::Relaxed);
    } else {
        note_start_failure("IPC readiness timeout");
    }
    if ready && cancel.is_none() {
        dhclient::send_log_level(get_log_level() as i32);
    }
    ready
}

/// An interrupted liveness probe can't prove that restoration stopped
fn is_restore_expected_with_live_helper(cancel: Cancel, deadline: Deadline) -> bool {
    if !RESTORE_EXPECTED.load(Ordering::Relaxed) {
        return false;
    }
    let running = is_helper_running(cancel, deadline);
    if dhclient::is_shutdown_requested() || is_stopped(cancel, deadline) || running {
        return true;
    }
    RESTORE_EXPECTED.store(false, Ordering::Relaxed);
    false
}

fn disarm_if_running(cancel: Cancel, deadline: Deadline, reconnect_for_stream_start: bool) -> bool {
    let stopped = || dhclient::is_shutdown_requested() || is_stopped(cancel, deadline);
    if stopped() {
        return false;
    }
    let running = is_helper_running(cancel, deadline);
    if stopped() {
        return false;
    }
    if !running {
        RESTORE_EXPECTED.store(false, Ordering::Relaxed);
        return false;
    }
    let restore_expected = RESTORE_EXPECTED.load(Ordering::Relaxed);
    let now = now_us();
    // DISARM frames share the helper's queues with APPLY and REVERT
    if !reconnect_for_stream_start && is_recent(&LAST_DISARM_ATTEMPT, now, DISARM_THROTTLE) {
        return is_recent(&LAST_DISARM_SUCCESS, now, DISARM_THROTTLE);
    }
    // One DISARM per restore generation, unless it failed and the throttle allows a retry
    let generation = RESTORE_GENERATION.load(Ordering::Relaxed);
    if restore_expected && DISARMED_GENERATION.load(Ordering::Relaxed) >= generation {
        return is_recent(&LAST_DISARM_SUCCESS, now, DISARM_THROTTLE);
    }
    LAST_DISARM_ATTEMPT.store(now, Ordering::Relaxed);
    // Adapted from AR / whoisarpit, Vibepollo PR #572 (5ad0ae88).
    // Background recovery stays cache-only. Admission may reconnect once when
    // a live helper owns an unconfirmed restore and its cached pipe is stale.
    let mut disarm_deadline = deadline;
    let mut ok = dhclient::send_disarm_fast(DISARM_BUDGET_MS, deadline);
    if !ok && reconnect_for_stream_start && restore_expected && !stopped() {
        info!("Display helper: reconnecting restore IPC before virtual display startup.");
        let reconnect = Instant::now() + STREAM_START_DISARM_RECONNECT;
        let reconnect = Some(deadline.map_or(reconnect, |deadline| deadline.min(reconnect)));
        disarm_deadline = reconnect;
        if dhclient::reset_connection_cancellable(&stopped, reconnect)
            && dhclient::send_ping_cancellable(
                STREAM_START_DISARM_RECONNECT.as_millis() as i32,
                &stopped,
                reconnect,
            )
            && !stopped()
            && !is_expired(reconnect)
        {
            ok = dhclient::send_disarm_fast(DISARM_BUDGET_MS, reconnect);
        }
    }
    if stopped() || is_expired(disarm_deadline) {
        return false;
    }
    if ok {
        LAST_DISARM_SUCCESS.store(now, Ordering::Relaxed);
        DISARMED_GENERATION.store(generation, Ordering::Relaxed);
        RESTORE_EXPECTED.store(false, Ordering::Relaxed);
        info!("Display helper: DISARM dispatched (fast).");
        return true;
    }
    // A failed admission dispatch isn't evidence that restoration stopped
    if reconnect_for_stream_start {
        return false;
    }
    // A recent restore that DISARM couldn't reach quickly stops with the helper, which prevents
    // virtual display crash loops
    if is_recent(&LAST_REVERT, now, Duration::from_secs(30)) {
        warn!(
            "Display helper: DISARM could not be delivered within {DISARM_BUDGET_MS}ms; terminating helper to stop restore activity."
        );
        let Some(helper) = lock_cancellable(&HELPER, Some(&|| is_cancelled(cancel)), deadline)
        else {
            return false;
        };
        terminate_helper(&helper);
        drop(helper);
        RESTORE_EXPECTED.store(false, Ordering::Relaxed);
    }
    false
}

// The active session and the deferred APPLY

#[derive(Clone, Deserialize)]
struct RequestSession {
    id: u32,
    unique_id: String,
    client_uuid: String,
    virtual_display: bool,
    virtual_display_device_id: String,
    /// virtual_display_ready_since is set
    ready: bool,
    /// After the request's overrides
    active_virtual_display: bool,
    active_device_id: String,
}

/// DisplayApplyRequest
#[derive(Clone, Deserialize)]
pub struct Request {
    /// 0 skip, 1 apply, 2 revert
    action: u8,
    /// libdisplaydevice's SingleDisplayConfiguration JSON
    configuration: Option<serde_json::Map<String, Value>>,
    /// {topology, monitor_positions: {id: {x, y}}, primary_device, refresh_settings_baseline,
    /// device_refresh_rate_overrides: {id: {num, den}}}
    topology: Value,
    hdr_toggle: bool,
    layout: Option<String>,
    watchdog: bool,
    session: Option<RequestSession>,
}

struct Active {
    generation: u64,
    id: u32,
    unique_id: String,
    client_uuid: String,
    virtual_display: bool,
}

#[derive(Default)]
struct Sessions {
    active: Option<Active>,
    next_generation: u64,
}

static SESSION: Mutex<Sessions> = Mutex::new(Sessions {
    active: None,
    next_generation: 0,
});

fn is_same_session(active: &Active, session: &RequestSession) -> bool {
    active.id == session.id
        && active.unique_id == session.unique_id
        && active.client_uuid == session.client_uuid
}

fn set_active_session(session: &RequestSession) {
    let mut sessions = SESSION.lock().unwrap();
    let generation = match &sessions.active {
        Some(active) if is_same_session(active, session) => active.generation,
        _ => {
            sessions.next_generation += 1;
            sessions.next_generation
        }
    };
    sessions.active = Some(Active {
        generation,
        id: session.id,
        unique_id: session.unique_id.clone(),
        client_uuid: session.client_uuid.clone(),
        virtual_display: session.active_virtual_display,
    });
    // The helper, the boot-time restore task included, excludes it from baselines even when its
    // EDID isn't classifiable
    remember_virtual_display(&session.active_device_id);
}

fn get_active_generation() -> Option<u64> {
    SESSION
        .lock()
        .unwrap()
        .active
        .as_ref()
        .map(|active| active.generation)
}

fn clear_active_session() {
    SESSION.lock().unwrap().active = None;
}

struct Pending {
    request: Request,
    attempts: u32,
    ready_since: Option<Instant>,
    next_attempt: Instant,
}

static PENDING: Mutex<Option<Pending>> = Mutex::new(None);
/// Serializes APPLY, REVERT and DISARM with their IPC work
static EXECUTION: TimedMutex<()> = TimedMutex::new(());
static COLD_START_DEFERRAL_ARMED: AtomicBool = AtomicBool::new(true);

fn queue_deferred_apply(request: &Request) {
    let id = request.session.as_ref().map_or(0, |session| session.id);
    *PENDING.lock().unwrap() = Some(Pending {
        request: request.clone(),
        attempts: 0,
        ready_since: None,
        next_attempt: Instant::now(),
    });
    info!("Display helper: deferring resolution apply for session {id}.");
}

fn has_resolution(request: &Request) -> bool {
    request.session.is_some()
        && request.configuration.as_ref().is_some_and(|config| {
            config
                .get("resolution")
                .is_some_and(|value| !value.is_null())
        })
}

/// Once, for a cold start as SYSTEM before the user session
fn maybe_defer_resolution_apply(request: &Request, allowed: bool) {
    if allowed
        && has_resolution(request)
        && win::is_running_as_system()
        && !is_user_session_ready()
        && COLD_START_DEFERRAL_ARMED.swap(false, Ordering::AcqRel)
    {
        queue_deferred_apply(request);
    }
}

// APPLY

fn device_is_active(id: &str) -> bool {
    !id.is_empty()
        && displays::enumerate_devices(false)
            .iter()
            .any(|device| device.info.is_some() && device.device_id.eq_ignore_ascii_case(id))
}

fn any_virtual_display_active() -> bool {
    enumerate_virtual_displays()
        .iter()
        .any(|display| display.is_active)
}

fn wait_until(timeout: Duration, condition: impl Fn() -> bool) -> bool {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if condition() {
            return true;
        }
        sleep(Duration::from_millis(100));
    }
    false
}

fn verify_topology(session: &RequestSession, device_id: &str) -> bool {
    if !device_id.is_empty() {
        let hinted = session.virtual_display
            && session.ready
            && !session.virtual_display_device_id.is_empty()
            && device_id.eq_ignore_ascii_case(&session.virtual_display_device_id);
        if hinted && device_is_active(device_id) {
            debug!(
                "Display helper: device_id {device_id} already active; skipping activation wait."
            );
            return true;
        }
        if !wait_until(TOPOLOGY_WAIT, || device_is_active(device_id)) {
            error!("Display helper: device_id {device_id} did not become active after APPLY.");
            return false;
        }
        return true;
    }
    if session.virtual_display {
        // The hint is a past observation
        if session.ready && any_virtual_display_active() {
            debug!(
                "Display helper: virtual display ready hint satisfied. Skipping activation wait."
            );
            return true;
        }
        if !wait_until(TOPOLOGY_WAIT, any_virtual_display_active) {
            error!("Display helper: virtual display topology did not become active after APPLY.");
            return false;
        }
    }
    true
}

fn apply_topology(topology: &Value, label: &str) -> bool {
    let Some(_scope) = vdisplay::enter_mutation() else {
        return false;
    };
    let is_empty = |key: &str| {
        topology[key].as_array().is_none_or(Vec::is_empty)
            && topology[key]
                .as_object()
                .is_none_or(serde_json::Map::is_empty)
    };
    if is_empty("topology") && is_empty("monitor_positions") {
        return true;
    }
    serde_json::from_value(topology.clone())
        .is_ok_and(|definition| displays::apply_topology(&definition, label))
}

fn build_apply_payload(request: &Request) -> Option<String> {
    let Some(mut payload) = request.configuration.clone() else {
        error!("Display helper: no configuration provided for APPLY payload.");
        return None;
    };
    let topology = &request.topology;
    if request.hdr_toggle {
        payload.insert("wa_hdr_toggle".into(), true.into());
    }
    if let Some(layout) = &request.layout {
        payload.insert("sunshine_virtual_layout".into(), layout.as_str().into());
    }
    if topology["topology"]
        .as_array()
        .is_some_and(|groups| !groups.is_empty())
    {
        payload.insert("sunshine_topology".into(), topology["topology"].clone());
        if topology["refresh_settings_baseline"] == true {
            payload.insert("sunshine_refresh_settings_baseline".into(), true.into());
        }
    }
    for (key, name) in [
        ("monitor_positions", "sunshine_monitor_positions"),
        (
            "device_refresh_rate_overrides",
            "sunshine_device_refresh_rate_overrides",
        ),
    ] {
        if topology[key].as_object().is_some_and(|map| !map.is_empty()) {
            payload.insert(name.into(), topology[key].clone());
        }
    }
    let dd = get_dd();
    if dd["always_restore_from_golden"] == true {
        payload.insert("sunshine_always_restore_from_golden".into(), true.into());
    }
    payload.insert(
        "sunshine_restore_on_disconnect".into(),
        dd["config_revert_on_disconnect"].clone(),
    );
    // A hard-restarted helper has no SNAPSHOT_CURRENT context and would capture virtual
    // displays into its pre-apply baseline
    payload.insert(
        "sunshine_snapshot_exclude_devices".into(),
        get_snapshot_exclusions().into(),
    );
    Some(Value::Object(payload).to_string())
}

struct Ticket {
    generation: u64,
    sent: dhclient::SentApply,
    deadline: Instant,
}

fn enable_session_watchdog(request: &Request) {
    if request.watchdog {
        set_feeding(true);
    }
}

fn apply_internal(
    request: &Request,
    allow_deferral: bool,
    ticket: Option<&mut Ticket>,
    cancel: Cancel,
    stream_start: bool,
    deadline: Instant,
    shutdown_class: bool,
) -> bool {
    let startup_cancelled = || is_cancelled(cancel) || (stream_start && Instant::now() >= deadline);
    let startup_cancel: Cancel = Some(&startup_cancelled);
    if startup_cancelled() {
        return false;
    }
    match request.action {
        0 => {
            info!("Display helper: configuration parse failed; not dispatching.");
            return false;
        }
        2 => {
            // A configuration-disabled request also restores: stop old recovery before dispatch
            // so it can't follow this REVERT with DISARM or APPLY
            cancel_recovery_monitors(None);
            APPLY_GENERATION.fetch_add(1, Ordering::AcqRel);
            if !ensure_helper_started(false, true, startup_cancel, Some(deadline), shutdown_class) {
                warn!("Display helper: REVERT skipped (helper not reachable).");
                clear_active_session();
                return false;
            }
            info!("Display helper: sending REVERT request (builder).");
            let ok = if stream_start {
                dhclient::send_revert_within("", deadline, &startup_cancelled)
            } else {
                dhclient::send_revert("").is_some()
            };
            info!("Display helper: REVERT dispatch result={ok}");
            clear_active_session();
            return ok;
        }
        1 => {}
        _ => return false,
    }
    // Revokes an older APPLY's verification while this topology change is in flight
    let generation = APPLY_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    // In-process display APIs often fail with ERROR_ACCESS_DENIED as SYSTEM without a user session
    let system_without_user = win::is_running_as_system() && !is_user_session_ready();
    if system_without_user {
        debug!("Display helper: SYSTEM context without user session; preferring helper dispatch.");
    }
    // Stream starts hard-restart a running helper rather than risk apply timeouts and wedged
    // restore loops, except one with a recent unconfirmed restore: killing it can strand the host
    // in a partially restored mode while a monitor input is switched away, so APPLY supersedes it
    let restore_expected = is_restore_expected_with_live_helper(startup_cancel, Some(deadline));
    let hard_restart = request.session.is_some() && !restore_expected;
    if request.session.is_some() && restore_expected {
        info!(
            "Display helper: reusing existing helper because an unconfirmed restore is pending; APPLY will supersede it."
        );
    }
    let start = |force_restart| {
        ensure_helper_started(
            force_restart,
            true,
            startup_cancel,
            Some(deadline),
            shutdown_class,
        )
    };
    let mut ready = start(hard_restart);
    if !ready && hard_restart {
        if startup_cancelled() {
            return false;
        }
        warn!(
            "Display helper: hard restart path unavailable; retrying helper start without restart."
        );
        ready = start(false);
    }
    if !ready {
        if startup_cancelled() {
            return false;
        }
        ready = start(hard_restart);
    }
    if startup_cancelled() {
        return false;
    }
    if ready {
        let Some(payload) = build_apply_payload(request) else {
            error!("Display helper: failed to build APPLY payload for helper dispatch.");
            return false;
        };
        info!("Display helper: sending APPLY request via helper.");
        let budget = deadline.saturating_duration_since(Instant::now());
        if budget.is_zero() {
            warn!("Display helper: APPLY budget expired before dispatch.");
            return false;
        }
        let sent = dhclient::send_apply(
            &payload,
            &startup_cancelled,
            budget.as_millis().min(i32::MAX as u128) as i32,
            shutdown_class,
        )
        .filter(|sent| sent.request_id != 0);
        let ok = sent.is_some();
        info!("Display helper: APPLY dispatch result={ok}");
        if ok && startup_cancelled() {
            debug!(
                "Display helper: APPLY completion was cancelled before its session state was published."
            );
            return false;
        }
        if let (Some(ticket), Some(sent)) = (ticket, sent) {
            *ticket = Ticket {
                generation,
                sent,
                deadline,
            };
        }
        if ok && let Some(session) = &request.session {
            RESTORE_EXPECTED.store(false, Ordering::Relaxed);
            *LAST_APPLY.lock().unwrap() = Some(Instant::now());
            set_active_session(session);
            enable_session_watchdog(request);
        }
        if !ok && startup_cancelled() {
            return false;
        }
        if !ok && allow_deferral && request.session.is_some() && (host().is_lock_screen_active)() {
            info!(
                "Display helper: APPLY failed during lock screen; queuing deferred apply for retry after unlock."
            );
            queue_deferred_apply(request);
        }
        return ok;
    }
    if system_without_user {
        warn!(
            "Display helper: helper unavailable in SYSTEM context without user session; skipping in-process APPLY fallback."
        );
        maybe_defer_resolution_apply(request, allow_deferral);
        return false;
    }
    if cancel.is_some() {
        debug!(
            "Display helper: recovery APPLY will not fall back to synchronous in-process display APIs."
        );
        return false;
    }
    if stream_start {
        warn!(
            "Display helper: bounded stream-start APPLY will not enter the unbounded in-process fallback."
        );
        return false;
    }
    warn!("Display helper: helper unavailable; falling back to in-process APPLY.");
    let Some(session) = &request.session else {
        error!("Display helper: missing session context for in-process APPLY.");
        return false;
    };
    let Some(configuration) = &request.configuration else {
        error!("Display helper (in-process): no configuration provided for APPLY request.");
        return false;
    };
    let result = vdisplay::enter_mutation().and_then(|_scope| {
        let config: SingleDisplayConfiguration =
            serde_json::from_value(Value::Object(configuration.clone())).ok()?;
        let topology = serde_json::from_value(request.topology.clone()).ok()?;
        Some(displays::apply_in_process(&config, &topology))
    });
    if result != Some(display::settings::ApplyResult::Ok) {
        if result == Some(display::settings::ApplyResult::ApiTemporarilyUnavailable)
            && has_resolution(request)
        {
            queue_deferred_apply(request);
            info!(
                "Display helper: API unavailable; queued deferred resolution apply for session {}.",
                session.id
            );
        }
        warn!("Display helper: in-process APPLY failed.");
        return false;
    }
    let device_id = configuration
        .get("device_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !verify_topology(session, device_id) {
        warn!("Display helper: topology verification failed after in-process APPLY.");
    }
    apply_topology(&request.topology, "in-process");
    *LAST_APPLY.lock().unwrap() = Some(Instant::now());
    set_active_session(session);
    enable_session_watchdog(request);
    maybe_defer_resolution_apply(request, allow_deferral);
    true
}

/// Verified only while no newer APPLY superseded the ticket's
fn is_verified(ticket: &Ticket, timeout: Duration) -> bool {
    let remaining = ticket.deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        warn!(
            "Display helper: verification skipped because the shared stream-start budget expired."
        );
        return false;
    }
    let superseded = || APPLY_GENERATION.load(Ordering::Acquire) != ticket.generation;
    let verified = dhclient::wait_for_verification(
        timeout.min(remaining).as_millis() as i32,
        &superseded,
        ticket.sent.request_id,
        ticket.sent.wait_generation,
        ticket.sent.connection_generation,
    );
    match verified {
        None if superseded() => {
            debug!("Display helper: verification gate superseded by a newer APPLY.");
            false
        }
        None => {
            warn!("Display helper: verification result unavailable.");
            false
        }
        Some(verified) => verified && !superseded(),
    }
}

/// Stream starts return once the display setup is verified; other callers once the helper
/// accepted. A cancel also rules out the blocking in-process fallback.
pub fn apply(
    request: &Request,
    cancel: Cancel,
    stream_start: bool,
    deadline: Option<Instant>,
    shutdown_class: bool,
) -> bool {
    let Some(_scope) = vdisplay::enter_mutation() else {
        return false;
    };
    let timeout = if stream_start {
        STREAM_START_APPLY_BUDGET
    } else {
        APPLY_BUDGET
    };
    let deadline = deadline.unwrap_or_else(|| Instant::now() + timeout);
    let startup_cancelled = || is_cancelled(cancel) || (stream_start && Instant::now() >= deadline);
    if startup_cancelled() {
        return false;
    }
    let Some(_execution) = lock_cancellable(&EXECUTION, Some(&startup_cancelled), Some(deadline))
    else {
        return false;
    };
    *PENDING.lock().unwrap() = None;
    // The helper excludes it from the pre-apply baseline it may capture
    if let Some(session) = &request.session {
        remember_virtual_display(&session.active_device_id);
    }
    let mut ticket = None;
    let mut capture = Ticket {
        generation: 0,
        sent: dhclient::SentApply::default(),
        deadline,
    };
    if stream_start {
        ticket = Some(&mut capture);
    }
    if !apply_internal(
        request,
        true,
        ticket,
        cancel,
        stream_start,
        deadline,
        shutdown_class,
    ) {
        return false;
    }
    if stream_start {
        if capture.generation == 0 || !is_verified(&capture, timeout) {
            warn!("Display helper: display setup was not verified before stream startup.");
            return false;
        }
        if startup_cancelled() {
            return false;
        }
    }
    true
}

/// Serialized with APPLY and REVERT before validating the owner, which must only try-lock
pub fn reactivate(
    device_id: &str,
    validate_owner: &mut dyn FnMut() -> bool,
    cancelled: &dyn Fn() -> bool,
) -> bool {
    let deadline = Instant::now() + Duration::from_millis(2500);
    let Some(_execution) = lock_cancellable(&EXECUTION, Some(cancelled), Some(deadline)) else {
        return false;
    };
    if cancelled() || has_pending_apply() || !validate_owner() || cancelled() {
        return false;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    !remaining.is_zero()
        && dhclient::send_owned_reactivation(device_id, cancelled, remaining.as_millis() as i32)
}

pub fn has_pending_apply() -> bool {
    PENDING.lock().unwrap().is_some()
}

pub fn clear_pending_apply() {
    let _execution = EXECUTION.lock();
    *PENDING.lock().unwrap() = None;
}

/// Retries a deferred APPLY once a user session is available
pub fn apply_pending(cancel: Cancel) -> bool {
    let Some(_scope) = vdisplay::enter_mutation() else {
        return false;
    };
    if is_cancelled(cancel) {
        return false;
    }
    // A deferred APPLY must not outlive a normal APPLY, REVERT or session teardown
    let Some(execution) = lock_cancellable(&EXECUTION, cancel, None) else {
        return false;
    };
    if is_cancelled(cancel)
        || !has_pending_apply()
        || is_cancelled(cancel)
        || (win::is_running_as_system() && !is_user_session_ready())
    {
        return false;
    }
    let now = Instant::now();
    let mut pending = {
        let mut slot = PENDING.lock().unwrap();
        if is_cancelled(cancel) {
            return false;
        }
        let Some(state) = slot.as_mut() else {
            return false;
        };
        if state.ready_since.is_none() {
            state.ready_since = Some(now);
            state.next_attempt = now + DEFERRED_APPLY_DELAY;
            info!(
                "Display helper: user session detected; delaying deferred APPLY for {}ms.",
                DEFERRED_APPLY_DELAY.as_millis()
            );
            return false;
        }
        if now < state.next_attempt {
            return false;
        }
        if state.attempts >= MAX_DEFERRED_APPLY_ATTEMPTS {
            warn!(
                "Display helper: deferred APPLY exceeded retry limit; giving up on session {}.",
                state
                    .request
                    .session
                    .as_ref()
                    .map_or(0, |session| session.id)
            );
            *slot = None;
            return false;
        }
        // The RTSP join path decrements its live-session count before it clears deferred work:
        // leave an orphaned request to teardown rather than publish stale display state
        if !(host().is_streaming)() {
            return false;
        }
        slot.take().unwrap()
    };
    let requeue = |pending: Pending| {
        let mut slot = PENDING.lock().unwrap();
        if slot.is_none() {
            *slot = Some(pending);
            true
        } else {
            false
        }
    };
    if is_cancelled(cancel) {
        requeue(pending);
        return false;
    }
    let session = pending.request.session.clone();
    info!(
        "Display helper: applying deferred configuration for session {}.",
        session.as_ref().map_or(0, |session| session.id)
    );
    // A caller's cancel belongs to an owned shutdown worker
    let ok = apply_internal(
        &pending.request,
        false,
        None,
        cancel,
        false,
        Instant::now() + APPLY_BUDGET,
        cancel.is_some(),
    );
    let mut check_idle_stop = false;
    if ok && let Some(session) = &session {
        let generation = SESSION
            .lock()
            .unwrap()
            .active
            .as_ref()
            .filter(|active| is_same_session(active, session))
            .map(|active| active.generation);
        if let Some(generation) = generation {
            // This retry may complete after start_watchdog saw no active session (the lock
            // screen deferred APPLY): bind the live stream to its generation before teardown
            // drops the liveness count to zero
            adopt_watchdog_generation(generation);
            check_idle_stop = !(host().is_streaming)();
        }
    }
    if !ok {
        if is_cancelled(cancel) {
            requeue(pending);
            return false;
        }
        pending.attempts += 1;
        let delay = Duration::from_millis(500 << (pending.attempts - 1).min(5))
            .min(Duration::from_secs(10));
        pending.next_attempt = Instant::now() + delay;
        let attempts = pending.attempts;
        if requeue(pending) {
            warn!(
                "Display helper: deferred APPLY failed; retrying in {}ms (attempt {attempts}/{MAX_DEFERRED_APPLY_ATTEMPTS}).",
                delay.as_millis()
            );
        } else {
            info!(
                "Display helper: deferred APPLY failed but a newer pending configuration is queued; dropping retry."
            );
        }
    }
    if check_idle_stop {
        // The watchdog's worker may observe session teardown: don't join it holding the gate
        drop(execution);
        if !(host().is_streaming)() && !(host().is_app_running)() {
            stop_watchdog(false);
        }
    }
    ok
}

pub fn get_ms_since_apply() -> i64 {
    LAST_APPLY
        .lock()
        .unwrap()
        .map_or(i64::MAX, |last| last.elapsed().as_millis() as i64)
}

// REVERT and the failed-restore observer

#[derive(Clone, Copy)]
struct RecoveryStatus {
    /// 1 active, 2 failed, 3 restored
    status: u8,
    event_revision: u64,
    parked: bool,
}

fn is_restore_current(ticket: u64) -> bool {
    RESTORE_EXPECTED.load(Ordering::Acquire) && RESTORE_GENERATION.load(Ordering::Acquire) == ticket
}

fn query_recovery(incident: &Incident, park: bool, receive_only: bool) -> Option<RecoveryStatus> {
    if !is_restore_current(incident.ticket) {
        return None;
    }
    let status = dhclient::query_recovery_status(
        incident.ticket,
        incident.connection_generation,
        park,
        Duration::from_millis(250),
        receive_only,
    )?;
    (status.ticket == incident.ticket
        && status.connection_generation == incident.connection_generation
        && is_restore_current(incident.ticket)
        && status.status != 0)
        .then_some(RecoveryStatus {
            status: status.status,
            event_revision: status.event_revision,
            parked: status.parked,
        })
}

struct Incident {
    ticket: u64,
    connection_generation: u64,
    targets: Vec<CleanupTarget>,
    physical_ids: BTreeSet<String>,
    remove_after_restore: bool,
    cleanup_generation: u64,
    control_generation: u64,
}

#[derive(Default)]
struct Observer {
    started: bool,
    stopping: bool,
    incident: Option<Arc<Incident>>,
    revision: u64,
    worker: Option<JoinHandle<()>>,
}

static OBSERVER: Mutex<Observer> = Mutex::new(Observer {
    started: false,
    stopping: false,
    incident: None,
    revision: 0,
    worker: None,
});
static OBSERVER_CHANGED: Condvar = Condvar::new();

fn is_incident_current(revision: u64) -> bool {
    let observer = OBSERVER.lock().unwrap();
    !observer.stopping && observer.incident.is_some() && observer.revision == revision
}

fn pause_incident(revision: u64) {
    let observer = OBSERVER.lock().unwrap();
    let _ = OBSERVER_CHANGED.wait_timeout_while(observer, Duration::from_secs(1), |observer| {
        !observer.stopping && observer.revision == revision
    });
}

struct Lifecycle;

impl Lifecycle {
    fn try_lock() -> Option<Self> {
        (host().try_lock_lifecycle)().then_some(Self)
    }
}

impl Drop for Lifecycle {
    fn drop(&mut self) {
        (host().unlock_lifecycle)();
    }
}

fn are_owners_clear() -> bool {
    (host().are_owners_clear)() && CLEANUPS.load(Ordering::Acquire) == 0 && !has_pending_apply()
}

fn run_incident(incident: &Incident, revision: u64) {
    let pause = Duration::from_secs(1);
    let mut event_hint = false;
    let mut last_event = 0;
    let mut failed = false;
    let mut attempted = HashSet::new();
    let mut restored: Option<RecoveryStatus> = None;
    let is_complete_current = || {
        !incident.remove_after_restore
            || (FINAL_CLEANUP_GENERATION.load(Ordering::Acquire) == incident.cleanup_generation
                && APPLY_GENERATION.load(Ordering::Acquire) == incident.control_generation)
    };
    let is_current = || {
        is_incident_current(revision)
            && is_complete_current()
            && is_restore_current(incident.ticket)
    };
    'incident: while is_incident_current(revision) {
        if !is_complete_current() || !is_restore_current(incident.ticket) {
            return;
        }
        // Waits for the helper's published changes, keeping an exact terminal acknowledgement
        // while stream teardown drains: a successful helper may exit right after sending it
        let Some(status) = restored.or_else(|| query_recovery(incident, false, true)) else {
            pause_incident(revision);
            continue;
        };
        if status.event_revision > last_event {
            last_event = status.event_revision;
            event_hint = true;
        }
        match status.status {
            3 if !incident.remove_after_restore => return,
            3 => restored = Some(status),
            2 => failed = true,
            _ => {}
        }
        // The final-restore path never tears down a failed or pending restore
        if restored.is_none()
            && (incident.remove_after_restore || !event_hint || status.status != 2)
        {
            pause_incident(revision);
            continue;
        }
        // Admission never waits behind lifecycle work: the event hint stays until another
        // update arrives for the same incident
        let Some(lifecycle) = Lifecycle::try_lock() else {
            sleep(pause);
            continue;
        };
        if !is_current() || !are_owners_clear() {
            drop(lifecycle);
            sleep(pause);
            continue;
        }
        // Nonblocking while the lifecycle lock is held avoids lock-order deadlocks
        let Some(execution) = EXECUTION.try_lock() else {
            drop(lifecycle);
            sleep(pause);
            continue;
        };
        // A Failed reply to parking confirms every helper mutation worker and queued retry for
        // this ticket is quiescent
        if restored.is_none() {
            match query_recovery(incident, true, false) {
                Some(parked) if parked.status == 2 && parked.parked => failed = true,
                Some(parked) if parked.status == 3 => return,
                _ => {
                    drop((execution, lifecycle));
                    sleep(pause);
                    continue;
                }
            }
        }
        for target in &incident.targets {
            if !is_current() || !are_owners_clear() {
                return;
            }
            let tracked = target.is_tracked();
            let key = target.get_key();
            let Some(before) = displays::capture_physical().filter(|before| {
                incident.physical_ids.iter().any(|id| {
                    before
                        .modes
                        .keys()
                        .any(|active| active.eq_ignore_ascii_case(id))
                })
            }) else {
                info!(
                    "Wake recovery cleanup: preserving managed displays because fresh physical-output verification is unavailable."
                );
                drop((execution, lifecycle));
                sleep(pause);
                continue 'incident;
            };
            let authorized = status.event_revision != 0
                && status.event_revision == last_event
                && failed
                && are_owners_clear()
                && tracked
                && !attempted.contains(&key);
            if restored.is_none() && !authorized {
                continue;
            }
            if !is_current() || !are_owners_clear() || !target.is_tracked() {
                return;
            }
            if restored.is_none() {
                attempted.insert(key);
            }
            info!(
                "{}: removing one captured managed virtual display after verified physical recovery.",
                if restored.is_some() {
                    "Final restore cleanup"
                } else {
                    "Wake recovery cleanup"
                }
            );
            let removed = target.remove() && !target.is_tracked();
            if !removed {
                warn!(
                    "Wake recovery cleanup: targeted virtual display removal did not verify; preserving remaining targets."
                );
            }
            if displays::capture_physical().is_none_or(|current| current != before) {
                warn!(
                    "Wake recovery cleanup: physical display state changed during targeted removal; restoring the just-verified pre-removal physical layout."
                );
                if !is_current() {
                    warn!(
                        "Wake recovery cleanup: restore ticket changed; not applying the prior physical snapshot."
                    );
                    return;
                }
                if !vdisplay::enter_mutation()
                    .is_some_and(|_scope| displays::restore_physical(&before))
                {
                    error!(
                        "Wake recovery cleanup: unable to reapply and verify the pre-removal physical display state."
                    );
                    return;
                }
            }
            if !removed && restored.is_some() {
                return;
            }
        }
        return;
    }
}

fn run_observer() {
    let mut handled = 0;
    loop {
        let (incident, revision) = {
            let observer = OBSERVER_CHANGED
                .wait_while(OBSERVER.lock().unwrap(), |observer| {
                    !observer.stopping
                        && (observer.incident.is_none() || observer.revision == handled)
                })
                .unwrap();
            if observer.stopping {
                return;
            }
            handled = observer.revision;
            (observer.incident.clone().unwrap(), observer.revision)
        };
        run_incident(&incident, revision);
    }
}

/// Idle until a tracked REVERT publishes an incident
pub fn start_observer() {
    let mut observer = OBSERVER.lock().unwrap();
    if observer.started || observer.stopping {
        return;
    }
    observer.started = true;
    observer.worker = Some(thread::spawn(run_observer));
}

/// Joins the observer before the virtual display and global teardown
pub fn stop_observer() {
    let worker = {
        let mut observer = OBSERVER.lock().unwrap();
        if !observer.started || observer.stopping {
            return;
        }
        observer.stopping = true;
        observer.incident = None;
        OBSERVER_CHANGED.notify_all();
        observer.worker.take()
    };
    if let Some(worker) = worker
        && worker.thread().id() != thread::current().id()
    {
        let _ = worker.join();
    }
}

fn publish_incident(incident: Incident) {
    if incident.ticket == 0
        || incident.connection_generation == 0
        || incident.targets.is_empty()
        || incident.physical_ids.is_empty()
    {
        return;
    }
    let mut observer = OBSERVER.lock().unwrap();
    if !observer.started || observer.stopping {
        return;
    }
    observer.incident = Some(Arc::new(incident));
    observer.revision += 1;
    OBSERVER_CHANGED.notify_all();
}

/// Revokes deferred final-restore removal at launch and resume ingress
pub fn cancel_final_restore_removal() {
    FINAL_CLEANUP_GENERATION.fetch_add(1, Ordering::AcqRel);
}

/// True if the helper accepted the REVERT. Ordinary REVERTs wait until every managed owner
/// released its display; terminal user actions override them. retain_paused_game is only for
/// an idle paused app restoring on disconnect: it keeps normal reservations and never grants
/// display removal. remove_after_restore removes the managed displays after an exact restore.
pub fn revert(
    prefer_golden: bool,
    override_owners: bool,
    allow_disabled: bool,
    retain_paused_game: bool,
    remove_after_restore: bool,
) -> bool {
    let Some(_scope) = vdisplay::enter_mutation() else {
        return false;
    };
    let cleanup_allowed = (host().is_cleanup_allowed)();
    let retained_allowed = retain_paused_game && (host().is_physical_restore_allowed)();
    if !cleanup_allowed && !override_owners && !retained_allowed {
        (host().defer_revert)();
        info!(
            "Display helper: deferring REVERT until all managed client display sessions release ownership."
        );
        return false;
    }
    if !cleanup_allowed && override_owners {
        warn!(
            "Display helper: overriding managed display ownership for terminal user-requested REVERT."
        );
    }
    // Accepted restore intent ends recovery authority now, even if REVERT waits behind an APPLY:
    // a recovery worker waiting for the execution lock leaves instead of superseding the restore
    cancel_recovery_monitors(None);
    debug!("Display helper: recovery monitors cancelled for accepted REVERT.");
    let _execution = EXECUTION.lock();
    APPLY_GENERATION.fetch_add(1, Ordering::AcqRel);
    *PENDING.lock().unwrap() = None;
    // Saving automation as disabled must still finish old recovery, but an always-disabled
    // configuration must not launch the helper and restore a saved golden layout at app end
    if !ensure_helper_started(false, allow_disabled, None, None, false) {
        info!("Display helper unavailable; cannot send revert.");
        return false;
    }
    info!(
        "Display helper: sending REVERT request{}",
        if prefer_golden {
            " (prefer golden if current missing)."
        } else {
            "."
        }
    );
    // Exact driver-owned identities before REVERT alters enumeration: the observer never widens them
    let targets = CleanupTarget::get_all();
    let physical_ids = displays::get_physical_ids();
    let ticket = RESTORE_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let payload = json!({
        "sunshine_prefer_golden_if_current_missing": prefer_golden,
        "sunshine_always_restore_from_golden": get_dd()["always_restore_from_golden"],
        "sunshine_restore_ticket": ticket,
    });
    let sent = dhclient::send_revert(&payload.to_string());
    info!("Display helper: REVERT dispatch result={}", sent.is_some());
    if let Some(connection_generation) = sent {
        RESTORE_EXPECTED.store(true, Ordering::Relaxed);
        LAST_REVERT.store(now_us(), Ordering::Relaxed);
        if connection_generation != 0 && cleanup_allowed && !override_owners {
            publish_incident(Incident {
                ticket,
                connection_generation,
                targets,
                physical_ids,
                remove_after_restore: remove_after_restore && !retain_paused_game,
                cleanup_generation: FINAL_CLEANUP_GENERATION.load(Ordering::Acquire),
                control_generation: APPLY_GENERATION.load(Ordering::Acquire),
            });
        }
    }
    clear_active_session();
    sent.is_some()
}

/// Stops and verifies the owned helper, then runs the native physical recovery while APPLY and
/// REVERT stay fenced
fn run_terminal_recovery(recover: impl FnOnce() -> bool) -> bool {
    let Some(_scope) = vdisplay::enter_mutation() else {
        return false;
    };
    let _execution = EXECUTION.lock();
    APPLY_GENERATION.fetch_add(1, Ordering::AcqRel);
    *PENDING.lock().unwrap() = None;
    {
        let mut helper = HELPER.lock();
        if let Some(process) = helper.as_ref() {
            // The dispatched snapshot restore gets a short chance to finish; a wedged helper
            // must be gone before the native fallback changes the topology
            match unsafe { WaitForSingleObject(borrow(process), 3000) } {
                WAIT_TIMEOUT => {
                    terminate_helper(&helper);
                    let process = helper.as_ref().unwrap();
                    if unsafe { WaitForSingleObject(borrow(process), 5000) } != WAIT_OBJECT_0 {
                        warn!("Process wait timed out after 5000ms");
                        return false;
                    }
                    *helper = None;
                }
                WAIT_OBJECT_0 => {
                    dhclient::set_expected_process_id(0);
                    dhclient::clear_endpoint();
                }
                _ => return false,
            }
        } else if RESTORE_EXPECTED.load(Ordering::Relaxed) {
            // A helper without an owned process can't be quiesced
            return false;
        }
        RESTORE_EXPECTED.store(false, Ordering::Relaxed);
        reset_connection();
    }
    recover()
}

/// True if a DISARM was sent. Stream admission may reconnect once; background recovery stays
/// cache-only
pub fn disarm(cancel: Cancel, deadline: Deadline, reconnect_for_stream_start: bool) -> bool {
    if is_stopped(cancel, deadline) {
        return false;
    }
    // Recovery sends DISARM before APPLY: both are fenced against REVERT so a stale DISARM can't
    // stop a newly queued restore
    let Some(_execution) = lock_cancellable(&EXECUTION, cancel, deadline) else {
        return false;
    };
    APPLY_GENERATION.fetch_add(1, Ordering::AcqRel);
    disarm_if_running(cancel, deadline, reconnect_for_stream_start)
}

/// The outstanding restore guard: shutdown fences mutation, interrupted probes keep a known one
pub fn is_restore_in_progress(cancel: Cancel, deadline: Deadline) -> bool {
    if dhclient::is_shutdown_requested() {
        return true;
    }
    if is_stopped(cancel, deadline) {
        return RESTORE_EXPECTED.load(Ordering::Relaxed);
    }
    let restoring = is_restore_expected_with_live_helper(cancel, deadline);
    dhclient::is_shutdown_requested() || restoring
}

pub fn is_maintenance_available() -> bool {
    is_feature_enabled()
}

pub fn export_golden() -> bool {
    let _execution = EXECUTION.lock();
    if !ensure_helper_started(false, false, None, None, false) {
        info!("Display helper unavailable; cannot export golden snapshot.");
        return false;
    }
    info!("Display helper: sending EXPORT_GOLDEN request.");
    let ok = dhclient::send_export_golden(&json!(get_snapshot_exclusions()).to_string());
    info!("Display helper: EXPORT_GOLDEN dispatch result={ok}");
    ok
}

pub fn reset_persistence() -> bool {
    let _execution = EXECUTION.lock();
    APPLY_GENERATION.fetch_add(1, Ordering::AcqRel);
    if !ensure_helper_started(false, false, None, None, false) {
        info!("Display helper unavailable; cannot reset persistence.");
        return false;
    }
    info!("Display helper: sending RESET request.");
    let ok = dhclient::send_reset();
    info!("Display helper: RESET dispatch result={ok}");
    ok
}

/// Captures the current display state without applying changes
pub fn snapshot(cancel: Cancel, deadline: Deadline) -> bool {
    let Some(_execution) = lock_cancellable(&EXECUTION, cancel, deadline) else {
        return false;
    };
    if is_stopped(cancel, deadline) {
        return false;
    }
    if is_restore_expected_with_live_helper(cancel, deadline) {
        info!("Display helper: skipping SNAPSHOT_CURRENT while an unconfirmed restore is pending.");
        return false;
    }
    if !ensure_helper_started(false, false, cancel, deadline, false) {
        info!("Display helper unavailable; cannot snapshot current display state.");
        return false;
    }
    info!("Display helper: sending SNAPSHOT_CURRENT request.");
    let payload = json!(get_snapshot_exclusions()).to_string();
    // Before the helper answered an APPLY on this connection the snapshot dispatches in pipe
    // order; APPLY falls back to its own pre-apply baseline while it isn't saved
    let (ok, mode) = if let Some(deadline) = deadline {
        let cancelled = || is_cancelled(cancel);
        (
            dhclient::send_snapshot_current_within(&payload, deadline, &cancelled),
            "bounded operation",
        )
    } else if dhclient::has_acknowledged_apply() {
        (
            dhclient::send_snapshot_current_and_wait(&payload, 3000),
            "completion",
        )
    } else {
        (dhclient::send_snapshot_current(&payload), "dispatch")
    };
    info!("Display helper: SNAPSHOT_CURRENT {mode} result={ok}");
    ok
}

// The watchdog: pings the helper during streams and restarts it when it crashed

#[derive(Default, PartialEq)]
enum WatchdogState {
    #[default]
    Stopped,
    Running,
    Stopping,
}

struct Worker {
    thread: JoinHandle<()>,
    stop: Arc<AtomicBool>,
}

/// Start and stop come from many threads and the worker itself: a stopping worker stays owned
/// here until a caller other than the worker joins it
#[derive(Default)]
struct Watchdog {
    state: WatchdogState,
    worker: Option<Worker>,
    worker_id: Option<ThreadId>,
    reaping: bool,
    teardown_done: bool,
    /// The launch whose display state the worker observed: an old stream's stop mustn't erase
    /// a newer launch's applied state
    generation: Option<u64>,
    stop_epoch: u64,
}

static WATCHDOG: LazyLock<Mutex<Watchdog>> = LazyLock::new(Mutex::default);
static WATCHDOG_CHANGED: Condvar = Condvar::new();

fn adopt_watchdog_generation(generation: u64) {
    let mut watchdog = WATCHDOG.lock().unwrap();
    if watchdog.state == WatchdogState::Running && !watchdog.reaping {
        watchdog.generation = Some(generation);
        watchdog.teardown_done = false;
    }
}

/// Holds the session lock through the reset so a newly applied launch isn't cleared by the
/// previous launch's watchdog
fn finish_watchdog_stop(watchdog: &mut Watchdog, expected: Option<u64>) {
    if watchdog.teardown_done {
        return;
    }
    let mut sessions = SESSION.lock().unwrap();
    match &sessions.active {
        Some(active) if expected != Some(active.generation) => debug!(
            "Display helper: skipping stale watchdog cleanup for session generation {}; active generation is {}.",
            expected.map_or("none".to_owned(), |generation| generation.to_string()),
            active.generation
        ),
        _ => {
            if get_dd()["config_revert_on_disconnect"] == true {
                reset_connection();
            }
            sessions.active = None;
        }
    }
    watchdog.teardown_done = true;
}

fn run_watchdog(stop: &AtomicBool) {
    let active = Duration::from_secs(5);
    let sleep_interruptible = |interval: Duration| {
        let end = Instant::now() + interval;
        while Instant::now() < end && !stop.load(Ordering::Acquire) {
            sleep(Duration::from_millis(100));
        }
    };
    let mut ready = false;
    while !stop.load(Ordering::Acquire) {
        if !is_feature_enabled() {
            if ready {
                reset_connection();
                ready = false;
            }
            sleep_interruptible(active);
            continue;
        }
        if !ready {
            ready = ensure_helper_started(false, false, None, None, false);
            if !ready {
                sleep_interruptible(active);
                continue;
            }
            dhclient::send_ping();
        }
        // RTSP's session count reaps stopping sessions, whose join may stop this watchdog
        let suspended = !(host().has_sessions)() && (host().is_app_running)();
        sleep_interruptible(if suspended {
            Duration::from_secs(20)
        } else {
            active
        });
        if stop.load(Ordering::Acquire) {
            break;
        }
        if !dhclient::send_ping() {
            reset_connection();
            ready = ensure_helper_started(false, false, None, None, false);
            if ready {
                // Reconnects only confirm IPC; they don't re-apply
                ready = dhclient::send_ping();
            }
        }
    }
}

fn spawn_watchdog(watchdog: &mut Watchdog) {
    watchdog.generation = get_active_generation();
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = stop.clone();
        thread::spawn(move || run_watchdog(&stop))
    };
    watchdog.worker_id = Some(thread.thread().id());
    watchdog.worker = Some(Worker { thread, stop });
    watchdog.teardown_done = false;
    watchdog.state = WatchdogState::Running;
}

/// Pings the helper during streams and restarts it when it crashed
pub fn start_watchdog() {
    let stop_epoch = WATCHDOG.lock().unwrap().stop_epoch;
    let mut watchdog = WATCHDOG.lock().unwrap();
    loop {
        if watchdog.state == WatchdogState::Running {
            // The worker serves the newly active launch: its cleanup belongs to that launch
            let active = get_active_generation();
            if active.is_some() && watchdog.generation != active {
                watchdog.generation = active;
                watchdog.teardown_done = false;
            }
            return;
        }
        let current = Some(thread::current().id());
        if watchdog.reaping {
            if watchdog.worker_id == current {
                warn!("Display helper: watchdog restart deferred while its worker is stopping.");
                return;
            }
            watchdog = WATCHDOG_CHANGED
                .wait_while(watchdog, |watchdog| watchdog.reaping)
                .unwrap();
            continue;
        }
        let Some(worker) = watchdog.worker.take() else {
            // A stop that raced this start wins
            if watchdog.stop_epoch == stop_epoch {
                spawn_watchdog(&mut watchdog);
            }
            return;
        };
        if Some(worker.thread.thread().id()) == current {
            warn!("Display helper: watchdog restart deferred while its worker is stopping.");
            watchdog.worker = Some(worker);
            return;
        }
        watchdog.state = WatchdogState::Stopping;
        worker.stop.store(true, Ordering::Release);
        let reaped = watchdog.generation;
        watchdog.reaping = true;
        // The worker may stop the watchdog itself, so the lock stays free while joining
        drop(watchdog);
        let _ = worker.thread.join();
        watchdog = WATCHDOG.lock().unwrap();
        watchdog.worker_id = None;
        finish_watchdog_stop(&mut watchdog, reaped);
        watchdog.generation = None;
        if watchdog.stop_epoch != stop_epoch {
            // A later stop belongs to this stale generation too
            watchdog.state = WatchdogState::Stopped;
        } else {
            // Reaping stays asserted through the replacement, so a stop arriving now stops the
            // new worker instead of getting lost
            spawn_watchdog(&mut watchdog);
        }
        watchdog.reaping = false;
        WATCHDOG_CHANGED.notify_all();
        return;
    }
}

/// Forced stops are only for process shutdown or an explicit user-requested restore
pub fn stop_watchdog(force: bool) {
    let mut watchdog = WATCHDOG.lock().unwrap();
    loop {
        if watchdog.state == WatchdogState::Stopped
            && watchdog.worker.is_none()
            && !watchdog.reaping
        {
            return;
        }
        // A newer stream may have started between the caller's last-session check and this stop
        if !force && (host().is_streaming)() {
            debug!("Display helper: deferring watchdog stop while a stream is active or pending.");
            return;
        }
        let active = get_active_generation();
        if !force
            && let Some(active) = active
            && watchdog.generation != Some(active)
        {
            debug!(
                "Display helper: ignoring stale watchdog stop for session generation {}; active generation is {active}.",
                watchdog
                    .generation
                    .map_or("none".to_owned(), |generation| generation.to_string())
            );
            return;
        }
        watchdog.stop_epoch += 1;
        watchdog.state = WatchdogState::Stopping;
        let stopped = if force { None } else { watchdog.generation };
        if let Some(worker) = &watchdog.worker {
            worker.stop.store(true, Ordering::Release);
        }
        if watchdog.worker_id == Some(thread::current().id()) {
            // An external start, stop or main's shutdown joins it: waiting here would deadlock
            finish_watchdog_stop(&mut watchdog, stopped);
            warn!(
                "Display helper: watchdog requested its own stop; deferring join to an external caller."
            );
            return;
        }
        if watchdog.reaping {
            watchdog = WATCHDOG_CHANGED
                .wait_while(watchdog, |watchdog| watchdog.reaping)
                .unwrap();
            if force {
                // A stale reaper may have installed a replacement meanwhile
                continue;
            }
            return;
        }
        let Some(worker) = watchdog.worker.take() else {
            watchdog.worker_id = None;
            watchdog.state = WatchdogState::Stopped;
            finish_watchdog_stop(&mut watchdog, stopped);
            watchdog.generation = None;
            return;
        };
        watchdog.reaping = true;
        drop(watchdog);
        let _ = worker.thread.join();
        let mut watchdog = WATCHDOG.lock().unwrap();
        watchdog.reaping = false;
        watchdog.worker_id = None;
        watchdog.state = WatchdogState::Stopped;
        finish_watchdog_stop(&mut watchdog, stopped);
        watchdog.generation = None;
        WATCHDOG_CHANGED.notify_all();
        return;
    }
}

// Virtual display cleanup

static CLEANUPS: AtomicUsize = AtomicUsize::new(0);
static TERMINAL_CLEANUP: Mutex<()> = Mutex::new(());

struct CleanupReservation;

impl CleanupReservation {
    fn new() -> Self {
        CLEANUPS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for CleanupReservation {
    fn drop(&mut self) {
        CLEANUPS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[repr(C)]
#[derive(Default)]
pub struct CleanupResult {
    virtual_displays_removed: bool,
    /// REVERT is asynchronous: dispatch doesn't mean the helper restored the desktop
    helper_revert_dispatched: bool,
    /// Only by the synchronous database fallback
    database_restore_applied: bool,
    /// A terminal cleanup saw an active physical output after recovery
    physical_display_recovered: bool,
}

/// Whether a cleanup is removing a virtual display or restoring the topology
pub fn is_cleanup_in_progress() -> bool {
    CLEANUPS.load(Ordering::Acquire) != 0
}

fn count_active_virtual_displays() -> usize {
    enumerate_virtual_displays()
        .iter()
        .filter(|display| {
            display.is_active
                && !vdisplay::is_protected_name(
                    &display.device_name.encode_utf16().collect::<Vec<_>>(),
                )
        })
        .count()
}

/// Removes the virtual displays, then restores the display configuration through the helper,
/// else the Windows display database. disengage cancels recovery before ownership admission, so
/// a deferral can't revive an intentionally idle display; override_owners is the user's
/// killswitch over every managed owner.
pub fn run_cleanup(
    reason: &str,
    enforce_restore: bool,
    guid: Option<GUID>,
    disengage: bool,
    override_owners: bool,
) -> CleanupResult {
    let mut result = CleanupResult::default();
    let Some(_scope) = vdisplay::enter_mutation() else {
        return result;
    };
    let _reservation = CleanupReservation::new();
    let reason = if reason.is_empty() {
        "unspecified"
    } else {
        reason
    };
    let guid = guid.filter(|guid| *guid != GUID::zeroed());
    if disengage {
        cancel_recovery_monitors(guid);
        info!(
            "Virtual display cleanup: recovery monitors disengaged before terminal cleanup admission (reason={reason})."
        );
    }
    let cleanup_allowed = (host().is_cleanup_allowed)();
    if !cleanup_allowed && !override_owners {
        if enforce_restore {
            (host().defer_revert)();
        }
        info!(
            "Virtual display cleanup: deferred (reason={reason}) until the remaining managed client display sessions release ownership."
        );
        return result;
    }
    if !cleanup_allowed {
        warn!(
            "Virtual display cleanup: overriding managed display ownership for terminal user action (reason={reason})."
        );
    }
    info!(
        "Virtual display cleanup: begin (reason={reason}, enforce_db_restore={enforce_restore}, revert_order=remove_before_restore, prefer_golden_if_current_missing=true)"
    );
    let had_active = count_active_virtual_displays() != 0;
    set_feeding(false);
    let sunshine = uses_sunshine_driver();
    let specific_removed = guid.is_none_or(|guid| {
        if sunshine {
            sunshine_vd::remove(guid)
        } else {
            sudovda::remove(guid)
        }
    });
    let all_removed = if sunshine {
        sunshine_vd::remove_all()
    } else {
        sudovda::remove_all()
    };
    result.virtual_displays_removed = specific_removed && all_removed;
    if enforce_restore {
        if had_active {
            let end = Instant::now() + Duration::from_secs(5);
            loop {
                let remaining = count_active_virtual_displays();
                if remaining == 0 {
                    debug!("Virtual display cleanup: teardown settled before restore.");
                    break;
                }
                if Instant::now() >= end {
                    warn!(
                        "Virtual display cleanup: teardown wait expired with {remaining} virtual display(s) still enumerated."
                    );
                    break;
                }
                sleep(Duration::from_millis(100));
            }
        }
        result.helper_revert_dispatched = revert(true, override_owners, false, false, false);
        if !result.helper_revert_dispatched {
            result.database_restore_applied = displays::restore_monitor_settings();
        }
    }
    info!(
        "Virtual display cleanup: finished (reason={reason}, had_active_virtual_display={had_active}, virtual_displays_removed={}, helper_revert_dispatched={}, database_restore_applied={})",
        result.virtual_displays_removed,
        result.helper_revert_dispatched,
        result.database_restore_applied
    );
    result
}

/// The user's killswitch: recovery, restore, display removal and the watchdogs' shutdown over
/// every managed owner
pub fn terminate_all(reason: &str) -> CleanupResult {
    let Some(_scope) = vdisplay::enter_mutation() else {
        return CleanupResult::default();
    };
    let _terminal = TERMINAL_CLEANUP.lock().unwrap();
    let _reservation = CleanupReservation::new();
    // This consumes a restore an ordinary cleanup queued behind the owners it overrides
    (host().clear_deferred_revert)();
    let mut result = run_cleanup(reason, true, None, true, true);
    // Closing the driver transport stops its ping worker; a later session may open it again
    if let Some(_scope) = vdisplay::enter_mutation() {
        sunshine_vd::close();
        sudovda::close();
    }
    stop_watchdog(true);
    if result.virtual_displays_removed {
        let mut database_restored = result.database_restore_applied;
        result.physical_display_recovered = run_terminal_recovery(|| {
            vdisplay::enter_mutation()
                .is_some_and(|_scope| displays::recover_physical(&mut database_restored))
        });
        result.database_restore_applied = database_restored;
    }
    info!(
        "Virtual display cleanup: terminal driver and helper watchdog shutdown completed (reason={}).",
        if reason.is_empty() {
            "unspecified"
        } else {
            reason
        }
    );
    result
}

// Reads for the API and capture

/// The active topology without our virtual displays: capability discovery may keep one that the
/// stream replaces
pub fn get_physical_topology() -> Vec<Vec<String>> {
    let mut removed = 0;
    let topology: Vec<Vec<String>> = displays::get_topology()
        .into_iter()
        .map(|group| {
            group
                .into_iter()
                .filter(|id| {
                    let virtual_display = is_virtual_display_output(id);
                    removed += usize::from(virtual_display);
                    !virtual_display
                })
                .collect::<Vec<_>>()
        })
        .filter(|group| !group.is_empty())
        .collect();
    if removed != 0 {
        info!(
            "Display helper: removed {removed} existing virtual display identity from the stream topology baseline."
        );
    }
    topology
}

pub fn apply_remote_topology(topology: &Value) -> bool {
    apply_topology(topology, "remote-monitor coordinator")
}

#[derive(Default)]
struct EdidRefresh {
    present: bool,
    max_vertical_hz: Option<u32>,
    max_timing_hz: f64,
}

fn parse_descriptor(descriptor: &[u8], out: &mut EdidRefresh) {
    let pixel_clock = u16::from_le_bytes([descriptor[0], descriptor[1]]);
    if pixel_clock == 0 {
        if descriptor[3] == 0xFD {
            let vertical = u32::from(descriptor[6]);
            if vertical > 0 && out.max_vertical_hz.is_none_or(|max| vertical > max) {
                out.max_vertical_hz = Some(vertical);
            }
        }
        return;
    }
    let low_high = |low: u8, high: u8| u32::from(low) | (u32::from(high) << 8);
    let h_total =
        low_high(descriptor[2], descriptor[4] >> 4) + low_high(descriptor[3], descriptor[4] & 0x0F);
    let v_total =
        low_high(descriptor[5], descriptor[7] >> 4) + low_high(descriptor[6], descriptor[7] & 0x0F);
    if h_total == 0 || v_total == 0 {
        return;
    }
    let mut hz = f64::from(pixel_clock) * 10000.0 / (f64::from(h_total) * f64::from(v_total));
    if descriptor[17] & 0x80 != 0 {
        hz *= 2.0;
    }
    if hz.is_finite() && hz > out.max_timing_hz {
        out.max_timing_hz = hz;
    }
}

fn parse_edid_refresh(edid: &[u8]) -> EdidRefresh {
    let mut info = EdidRefresh {
        present: !edid.is_empty(),
        ..Default::default()
    };
    if edid.len() < 128 {
        return info;
    }
    let mut parse_block = |start: usize, end: usize| {
        let mut offset = start;
        while offset + 17 < end {
            parse_descriptor(&edid[offset..offset + 18], &mut info);
            offset += 18;
        }
    };
    parse_block(54, 126);
    let extensions = usize::from(edid[126]).min(edid.len() / 128 - 1);
    for index in 1..=extensions {
        let block = index * 128;
        if block + 128 > edid.len() {
            break;
        }
        let dtd = usize::from(edid[block + 2]);
        if edid[block] == 0x02 && (4..127).contains(&dtd) {
            parse_block(block + dtd, block + 127);
        }
    }
    info
}

/// The API's EDID refresh validation of the framegen targets; none if no device matches the hint
pub fn get_framegen_support(hint: &str, targets: &[i32]) -> Option<Value> {
    let matches = |value: &str| !value.is_empty() && value.eq_ignore_ascii_case(hint);
    let device: EnumeratedDevice =
        displays::enumerate_devices(false)
            .into_iter()
            .find(|device| {
                matches(&device.device_id)
                    || matches(&device.display_name)
                    || matches(&device.friendly_name)
            })?;
    let label = [
        &device.friendly_name,
        &device.display_name,
        &device.device_id,
    ]
    .into_iter()
    .find(|label| !label.is_empty())
    .unwrap_or(&device.device_id);
    let edid = displays::read_edid(&device.device_id);
    let parsed = parse_edid_refresh(&edid);
    let tolerance = 0.5;
    let targets: Vec<Value> = targets
        .iter()
        .map(|&hz| {
            let hz_f = f64::from(hz);
            let range = parsed.max_vertical_hz.map(f64::from);
            let timing = (parsed.max_timing_hz > 0.0).then_some(parsed.max_timing_hz);
            let (supported, method) = if !parsed.present {
                (None, "unknown")
            } else if range.is_some_and(|range| range + tolerance >= hz_f) {
                (Some(true), "range")
            } else if timing.is_some_and(|timing| timing + tolerance >= hz_f) {
                (Some(true), "timing")
            } else if range.is_some() {
                (Some(false), "range")
            } else if timing.is_some() {
                (Some(false), "timing")
            } else {
                (None, "unknown")
            };
            json!({"hz": hz, "supported": supported, "method": method})
        })
        .collect();
    let mut out = json!({
        "status": true,
        "device_id": device.device_id,
        "device_label": label,
        "edid_present": parsed.present,
        "targets": targets,
    });
    if let Some(max) = parsed.max_vertical_hz {
        out["max_vertical_hz"] = max.into();
    }
    if parsed.max_timing_hz > 0.0 {
        out["max_timing_hz"] = parsed.max_timing_hz.into();
    }
    Some(out)
}
