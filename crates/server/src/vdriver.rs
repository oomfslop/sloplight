//! The virtual display drivers' device nodes (re-enable, restart, SudoVDA's reinstall) and
//! SudoVDA's control device (IOCTLs, watchdog feeding, render-adapter requests)

use std::ffi::{CStr, c_void};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::OwnedHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle, sleep};
use std::time::{Duration, Instant};
use std::{ptr, slice};

use log::{debug, error, info, warn};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_DEVNODE_STATUS_FLAGS, CM_Get_DevNode_Status, CM_LOCATE_DEVNODE_NORMAL,
    CM_LOCATE_DEVNODE_PHANTOM, CM_Locate_DevNodeW, CM_PROB, CM_PROB_DISABLED, CR_SUCCESS,
    DICS_DISABLE, DICS_ENABLE, DICS_FLAG_GLOBAL, DIF_PROPERTYCHANGE, DIGCF_ALLCLASSES,
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, DN_HAS_PROBLEM, GUID_DEVCLASS_DISPLAY, HDEVINFO,
    SETUP_DI_REGISTRY_PROPERTY, SETUP_DI_STATE_CHANGE, SP_CLASSINSTALL_HEADER,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA,
    SP_PROPCHANGE_PARAMS, SPDRP_FRIENDLYNAME, SPDRP_HARDWAREID, SetupDiCallClassInstaller,
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceInterfaceDetailW,
    SetupDiGetDeviceRegistryPropertyW, SetupDiOpenDeviceInfoW, SetupDiSetClassInstallParamsW,
};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DisplayConfigGetDeviceInfo, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_ITEMS,
    ERROR_NOT_DISABLEABLE, ERROR_SUCCESS, GENERIC_READ, GENERIC_WRITE, GetHandleInformation,
    GetLastError, LUID, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED,
    FILE_FLAG_WRITE_THROUGH, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY, KEY_WRITE, REG_DWORD, REG_EXPAND_SZ, REG_MULTI_SZ,
    REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegSetValueExW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessW, GetExitCodeProcess, PROCESS_INFORMATION,
    STARTF_USESHOWWINDOW, STARTUPINFOW, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{GUID, PCWSTR, PWSTR, w};

use crate::vdisplay::{enter_mutation, query_paths};
use crate::win::{borrow, own};

const RESTART_ATTEMPTS: u32 = 3;
const RESTART_TIMEOUT: Duration = Duration::from_secs(5);
const RESTART_POLL_INTERVAL: Duration = Duration::from_millis(500);
const RESTART_FAILURE_COOLDOWN: Duration = Duration::from_secs(3);
const SETTLE_DELAY: Duration = Duration::from_millis(200);
const WARMUP_DELAY: Duration = Duration::from_millis(500);
const WATCHDOG_GRACE: Duration = Duration::from_secs(30);

/// A C++ std::stop_token, released when dropped; a null one never stops
#[repr(C)]
pub struct StopToken {
    token: *mut c_void,
    stopped: Option<unsafe extern "C" fn(token: *mut c_void) -> bool>,
    release: Option<unsafe extern "C" fn(token: *mut c_void)>,
}

// std::stop_token is thread-safe
unsafe impl Send for StopToken {}
unsafe impl Sync for StopToken {}

impl Drop for StopToken {
    fn drop(&mut self) {
        if let Some(release) = self.release {
            unsafe { release(self.token) };
        }
    }
}

/// A stop request polled through a closure; the default never stops
#[derive(Clone, Default)]
pub struct Stop(Option<Arc<dyn Fn() -> bool + Send + Sync>>);

impl From<StopToken> for Stop {
    fn from(token: StopToken) -> Self {
        let Some(stopped) = token.stopped else {
            return Self::default();
        };
        Self::new(move || {
            let token = &token;
            unsafe { stopped(token.token) }
        })
    }
}

impl Stop {
    pub fn new(stopped: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(stopped)))
    }

    /// Like std::stop_token::stop_possible
    pub fn is_possible(&self) -> bool {
        self.0.is_some()
    }

    pub fn is_stopped(&self) -> bool {
        self.0.as_ref().is_some_and(|stopped| stopped())
    }

    /// Whether it stopped before the duration passed
    pub fn wait(&self, duration: Duration) -> bool {
        wait_unless(duration, || self.is_stopped())
    }
}

/// A Stop lent to C++ for one call; no cancelled callback when it never stops
#[repr(C)]
pub struct Cancel {
    context: *const c_void,
    cancelled: Option<unsafe extern "C" fn(context: *const c_void) -> bool>,
}

impl Cancel {
    pub fn of(stop: &Stop) -> Self {
        unsafe extern "C" fn cancelled(context: *const c_void) -> bool {
            unsafe { &*context.cast::<Stop>() }.is_stopped()
        }
        Self {
            context: ptr::from_ref(stop).cast(),
            cancelled: stop.is_possible().then_some(cancelled as _),
        }
    }
}

pub fn wait_unless(duration: Duration, stopped: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + duration;
    while !stopped() {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        sleep(
            (deadline - now)
                .max(Duration::from_millis(1))
                .min(Duration::from_millis(50)),
        );
    }
    true
}

pub fn get_last_error() -> u32 {
    unsafe { GetLastError() }.0
}

pub fn to_string(wide: &[u16]) -> String {
    String::from_utf16_lossy(&wide[..wide.iter().position(|&c| c == 0).unwrap_or(wide.len())])
}

pub struct DevInfo(pub HDEVINFO);

impl Drop for DevInfo {
    fn drop(&mut self) {
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

fn get_property(
    info: &DevInfo,
    data: &SP_DEVINFO_DATA,
    property: SETUP_DI_REGISTRY_PROPERTY,
) -> Option<(REG_VALUE_TYPE, Vec<u16>)> {
    let mut required = 0;
    if unsafe {
        SetupDiGetDeviceRegistryPropertyW(info.0, data, property, None, None, Some(&mut required))
    }
    .is_err()
        && unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER
    {
        return None;
    }
    if required == 0 {
        return None;
    }
    let mut buffer = vec![0u16; required as usize / 2 + 1];
    let mut kind = 0;
    let bytes = unsafe { slice::from_raw_parts_mut(buffer.as_mut_ptr().cast(), buffer.len() * 2) };
    unsafe {
        SetupDiGetDeviceRegistryPropertyW(
            info.0,
            data,
            property,
            Some(&mut kind),
            Some(bytes),
            Some(&mut required),
        )
    }
    .ok()?;
    Some((REG_VALUE_TYPE(kind), buffer))
}

/// NUL-terminated
pub fn get_instance_id(info: &DevInfo, data: &SP_DEVINFO_DATA) -> Option<Vec<u16>> {
    let mut required = 0;
    if unsafe { SetupDiGetDeviceInstanceIdW(info.0, data, None, Some(&mut required)) }.is_err()
        && unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER
    {
        return None;
    }
    if required == 0 {
        return None;
    }
    let mut id = vec![0u16; required as usize];
    unsafe { SetupDiGetDeviceInstanceIdW(info.0, data, Some(&mut id), None) }.ok()?;
    let length = id.iter().position(|&c| c == 0).unwrap_or(id.len());
    id.truncate(length);
    if id.is_empty() {
        return None;
    }
    id.push(0);
    Some(id)
}

fn is_disabled(id: &[u16]) -> bool {
    let mut node = 0;
    if unsafe { CM_Locate_DevNodeW(&mut node, PCWSTR(id.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) }
        != CR_SUCCESS
        // A disabled device may only be found as a phantom
        && unsafe { CM_Locate_DevNodeW(&mut node, PCWSTR(id.as_ptr()), CM_LOCATE_DEVNODE_PHANTOM) }
            != CR_SUCCESS
    {
        return false;
    }
    let (mut status, mut problem) = (CM_DEVNODE_STATUS_FLAGS(0), CM_PROB(0));
    let result = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, node, 0) };
    result == CR_SUCCESS && status.0 & DN_HAS_PROBLEM.0 != 0 && problem == CM_PROB_DISABLED
}

enum Reinstall {
    Unsupported,
    Refused,
    Allowed,
}

pub struct Driver {
    label: &'static str,
    hardware_id: &'static str,
    friendly_name: &'static str,
    last_restart_failure: Mutex<Option<Instant>>,
}

pub static SUNSHINE: Driver = Driver {
    label: "Sunshine virtual display",
    hardware_id: r"root\sunshinevirtualdisplay",
    friendly_name: "Sunshine Virtual Display Driver",
    last_restart_failure: Mutex::new(None),
};

static SUDOVDA: Driver = Driver {
    label: "SudoVDA",
    hardware_id: r"root\sudomaker\sudovda",
    friendly_name: "SudoMaker Virtual Display Adapter",
    last_restart_failure: Mutex::new(None),
};

impl Driver {
    fn matches(&self, info: &DevInfo, data: &SP_DEVINFO_DATA) -> bool {
        let hardware_ids = get_property(info, data, SPDRP_HARDWAREID)
            .filter(|(kind, _)| *kind == REG_MULTI_SZ)
            .is_some_and(|(_, ids)| {
                ids.split(|&c| c == 0)
                    .take_while(|id| !id.is_empty())
                    .any(|id| String::from_utf16_lossy(id).eq_ignore_ascii_case(self.hardware_id))
            });
        hardware_ids
            || get_property(info, data, SPDRP_FRIENDLYNAME)
                .filter(|(kind, _)| *kind == REG_SZ || *kind == REG_EXPAND_SZ)
                .is_some_and(|(_, name)| to_string(&name).eq_ignore_ascii_case(self.friendly_name))
    }

    /// NUL-terminated
    fn find_instance_id(&self) -> Option<Vec<u16>> {
        let Ok(info) = (unsafe {
            SetupDiGetClassDevsW(
                Some(&GUID_DEVCLASS_DISPLAY),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT,
            )
        }) else {
            warn!(
                "Failed to acquire display device info set for {} lookup (error={})",
                self.label,
                get_last_error()
            );
            return None;
        };
        let info = DevInfo(info);
        for index in 0.. {
            let mut data = SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            if unsafe { SetupDiEnumDeviceInfo(info.0, index, &mut data) }.is_err() {
                let error = unsafe { GetLastError() };
                if error != ERROR_NO_MORE_ITEMS {
                    warn!(
                        "SetupDiEnumDeviceInfo failed while scanning for {} device (error={})",
                        self.label, error.0
                    );
                }
                break;
            }
            if self.matches(&info, &data)
                && let Some(id) = get_instance_id(&info, &data)
            {
                return Some(id);
            }
        }
        None
    }

    fn change_state(
        &self,
        info: &DevInfo,
        data: &SP_DEVINFO_DATA,
        change: SETUP_DI_STATE_CHANGE,
    ) -> bool {
        let Some(_scope) = enter_mutation() else {
            return false;
        };
        let params = SP_PROPCHANGE_PARAMS {
            ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                InstallFunction: DIF_PROPERTYCHANGE,
            },
            StateChange: change,
            Scope: DICS_FLAG_GLOBAL,
            HwProfile: 0,
        };
        if unsafe {
            SetupDiSetClassInstallParamsW(
                info.0,
                Some(data),
                Some(&params.ClassInstallHeader),
                size_of_val(&params) as u32,
            )
        }
        .is_err()
        {
            warn!(
                "Failed to stage property change for {} device (state={}, error={})",
                self.label,
                change.0,
                get_last_error()
            );
            return false;
        }
        let invoked = unsafe { SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, info.0, Some(data)) };
        let error = if invoked.is_ok() {
            ERROR_SUCCESS
        } else {
            unsafe { GetLastError() }
        };
        let _ = unsafe { SetupDiSetClassInstallParamsW(info.0, Some(data), None, 0) };
        if invoked.is_ok() {
            return true;
        }
        if change == DICS_DISABLE && error == ERROR_NOT_DISABLEABLE {
            info!(
                "{} device is not disableable (error={}); continuing with enable.",
                self.label, error.0
            );
            return true;
        }
        warn!(
            "Property change request rejected for {} device (state={}, error={})",
            self.label, change.0, error.0
        );
        false
    }

    /// Enables a device stuck disabled by a restart whose enable failed
    fn reenable(&self, id: &[u16], stop: &Stop) -> bool {
        if stop.is_stopped() {
            return false;
        }
        warn!(
            "{} device is stuck disabled (CM_PROB_DISABLED); attempting re-enable.",
            self.label
        );
        let Ok(info) =
            (unsafe { SetupDiGetClassDevsW(None, PCWSTR::null(), None, DIGCF_ALLCLASSES) })
        else {
            return false;
        };
        let info = DevInfo(info);
        let mut data = SP_DEVINFO_DATA {
            cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        if unsafe { SetupDiOpenDeviceInfoW(info.0, PCWSTR(id.as_ptr()), None, 0, Some(&mut data)) }
            .is_err()
        {
            return false;
        }
        if !self.change_state(&info, &data, DICS_ENABLE) {
            error!(
                "Failed to re-enable disabled {} device. A reboot may be required.",
                self.label
            );
            return false;
        }
        if stop.wait(SETTLE_DELAY * 2) {
            return false;
        }
        if is_disabled(id) {
            error!(
                "{} device still disabled after re-enable attempt. A reboot may be required.",
                self.label
            );
            return false;
        }
        info!(
            "{} device successfully re-enabled from disabled state.",
            self.label
        );
        true
    }

    fn restart(&self, id: &[u16]) -> bool {
        let Ok(info) =
            (unsafe { SetupDiGetClassDevsW(None, PCWSTR::null(), None, DIGCF_ALLCLASSES) })
        else {
            warn!(
                "Failed to acquire global device info set for {} restart (error={})",
                self.label,
                get_last_error()
            );
            return false;
        };
        let info = DevInfo(info);
        let mut data = SP_DEVINFO_DATA {
            cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        if unsafe { SetupDiOpenDeviceInfoW(info.0, PCWSTR(id.as_ptr()), None, 0, Some(&mut data)) }
            .is_err()
        {
            warn!(
                "Failed to open {} instance {} (error={})",
                self.label,
                to_string(id),
                get_last_error()
            );
            return false;
        }
        if !self.change_state(&info, &data, DICS_DISABLE) {
            return false;
        }
        sleep(SETTLE_DELAY);
        // Retried so the device isn't left disabled
        for retry in 0..3 {
            if self.change_state(&info, &data, DICS_ENABLE) {
                return true;
            }
            if retry < 2 {
                warn!(
                    "DICS_ENABLE failed (attempt {}/3); retrying after settle delay.",
                    retry + 1
                );
                sleep(SETTLE_DELAY);
            }
        }
        error!("All DICS_ENABLE attempts failed after disable; device may be stuck disabled.");
        false
    }

    fn note_restart_failure(&self) {
        *self.last_restart_failure.lock().unwrap() = Some(Instant::now());
    }

    /// Brings an unresponsive driver back: re-enables a disabled device, else restarts it
    fn recover(
        &self,
        probe: impl Fn() -> bool,
        wait_cooldown: bool,
        stop: &Stop,
        reinstall: Reinstall,
    ) -> bool {
        if probe() {
            return true;
        }
        // A restart cycle would make a disabled device worse
        if let Some(id) = self.find_instance_id()
            && is_disabled(&id)
            && self.reenable(&id, stop)
        {
            if stop.is_stopped() {
                return false;
            }
            if probe() {
                info!(
                    "{} driver responded after re-enabling disabled device.",
                    self.label
                );
                return !stop.wait(WARMUP_DELAY);
            }
        }
        for attempt in 1..=RESTART_ATTEMPTS {
            if stop.is_stopped() {
                return false;
            }
            let cooldown = self
                .last_restart_failure
                .lock()
                .unwrap()
                .map(|at| (at + RESTART_FAILURE_COOLDOWN).saturating_duration_since(Instant::now()))
                .filter(|remaining| !remaining.is_zero());
            if let Some(cooldown) = cooldown {
                if !wait_cooldown {
                    warn!(
                        "Skipping {} restart attempt due to recent failure (cooldown {} ms remaining).",
                        self.label,
                        cooldown.as_millis()
                    );
                    return false;
                }
                info!(
                    "Delaying {} restart attempt for {} ms due to restart cooldown.",
                    self.label,
                    cooldown.as_millis()
                );
                if stop.wait(cooldown) {
                    return false;
                }
                if probe() {
                    return true;
                }
            }
            let id = match self.find_instance_id() {
                Some(id) => Some(id),
                None => match reinstall {
                    Reinstall::Refused => {
                        warn!(
                            "{} device node is missing during cancellation-aware recovery; refusing to reinstall it automatically.",
                            self.label
                        );
                        return false;
                    }
                    Reinstall::Allowed if reinstall_sudovda() => {
                        info!("SudoVDA device node restored via reinstall; retrying recovery.");
                        self.find_instance_id()
                    }
                    _ => None,
                },
            };
            let Some(id) = id else {
                error!(
                    "Unable to locate {} adapter for recovery; streaming will continue with the active display. A reboot may be required.",
                    self.label
                );
                self.note_restart_failure();
                return false;
            };
            info!(
                "Attempting to restart {} adapter {} (attempt {attempt}/{RESTART_ATTEMPTS}).",
                self.label,
                to_string(&id)
            );
            if stop.is_stopped() {
                return false;
            }
            if !self.restart(&id) {
                error!(
                    "{} adapter restart failed; streaming will continue with the active display. A reboot may be required.",
                    self.label
                );
                self.note_restart_failure();
                continue;
            }
            // A started restart completes its enable, but stops right after
            if stop.is_stopped() {
                return false;
            }
            let deadline = Instant::now() + RESTART_TIMEOUT;
            while Instant::now() < deadline {
                if stop.is_stopped() {
                    return false;
                }
                if probe() {
                    info!("{} driver responded after restart.", self.label);
                    return !stop.wait(WARMUP_DELAY);
                }
                if stop.wait(RESTART_POLL_INTERVAL) {
                    return false;
                }
            }
            error!(
                "{} driver did not respond within the restart timeout; streaming will continue with the active display. A reboot may be required.",
                self.label
            );
            self.note_restart_failure();
        }
        false
    }
}

/// Recovers our driver whose control transport didn't respond
pub fn recover_sunshine(probe: impl Fn() -> bool, wait_cooldown: bool, stop: &Stop) -> bool {
    SUNSHINE.recover(probe, wait_cooldown, stop, Reinstall::Unsupported)
}

pub fn has_sunshine_node() -> bool {
    SUNSHINE.find_instance_id().is_some()
}

static REINSTALL_ATTEMPTED: AtomicBool = AtomicBool::new(false);

/// The last resort for a device node removed by an upgrade and not recreated; once per process
fn reinstall_sudovda() -> bool {
    if REINSTALL_ATTEMPTED.swap(true, Ordering::AcqRel) {
        return false;
    }
    let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(ToOwned::to_owned))
    else {
        warn!("SudoVDA reinstall: cannot resolve module path.");
        return false;
    };
    let script = dir.join(r"drivers\sudovda\install.ps1");
    if !script.exists() {
        warn!(
            "SudoVDA reinstall: installer script not found at {}",
            script.display()
        );
        return false;
    }
    info!(
        "SudoVDA device node missing; attempting driver reinstall via {}",
        script.display()
    );
    let mut command: Vec<u16> = "powershell.exe -NoLogo -NonInteractive -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File \""
        .encode_utf16()
        .chain(script.as_os_str().encode_wide())
        .chain("\"\0".encode_utf16())
        .collect();
    let dir_wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: SW_HIDE.0 as u16,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    if unsafe {
        CreateProcessW(
            None,
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW,
            None,
            PCWSTR(dir_wide.as_ptr()),
            &startup,
            &mut process,
        )
    }
    .is_err()
    {
        warn!(
            "SudoVDA reinstall: failed to launch installer (error={}).",
            get_last_error()
        );
        return false;
    }
    let (process_handle, _thread) = (own(process.hProcess), own(process.hThread));
    let waited = unsafe { WaitForSingleObject(borrow(&process_handle), 30000) };
    let mut exit_code = 1;
    if waited == WAIT_OBJECT_0 {
        let _ = unsafe { GetExitCodeProcess(borrow(&process_handle), &mut exit_code) };
    }
    if waited != WAIT_OBJECT_0 || exit_code != 0 {
        warn!("SudoVDA reinstall: installer exited with code {exit_code}");
        return false;
    }
    info!("SudoVDA reinstall: installer completed successfully; waiting for device enumeration.");
    sleep(Duration::from_secs(2));
    SUDOVDA.find_instance_id().is_some()
}

const SUDOVDA_INTERFACE: GUID = GUID::from_u128(0xe5bcc234_1e0c_418a_a0d4_ef8b7501414d);

struct Device {
    handle: Option<OwnedHandle>,
    generation: u64,
    /// The handle generation and adapter of the last accepted render-adapter request
    render_adapter: Option<(u64, LUID)>,
}

static DEVICE: Mutex<Device> = Mutex::new(Device {
    handle: None,
    generation: 0,
    render_adapter: None,
});

#[repr(C)]
#[derive(Default)]
pub struct AddedDisplay {
    pub adapter_luid: LUID,
    pub target_id: u32,
}

#[repr(C)]
struct AddParams {
    width: u32,
    height: u32,
    refresh_rate: u32,
    guid: GUID,
    name: [u8; 14],
    serial: [u8; 14],
}

#[repr(C)]
#[derive(Default)]
struct WatchdogOut {
    timeout: u32,
    countdown: u32,
}

/// The IOCTL's Win32 error on failure
fn control<I, O>(
    handle: Option<&OwnedHandle>,
    name: &str,
    function: u32,
    input: Option<&I>,
    output: Option<&mut O>,
) -> Result<(), u32> {
    let Some(handle) = handle else {
        return Err(ERROR_INVALID_HANDLE.0);
    };
    let mut returned = 0;
    let output_size = output.as_ref().map_or(0, |_| size_of::<O>() as u32);
    let result = unsafe {
        DeviceIoControl(
            borrow(handle),
            (0x22 << 16) | (function << 2),
            input.map(|input| ptr::from_ref(input).cast()),
            input.map_or(0, |_| size_of::<I>() as u32),
            output.map(|output| ptr::from_mut(output).cast()),
            output_size,
            Some(&mut returned),
            None,
        )
    };
    if result.is_err() {
        let error = get_last_error();
        eprintln!("[SUDOVDA] {name} failed: {error}");
        return Err(error);
    }
    Ok(())
}

fn is_compatible(handle: Option<&OwnedHandle>) -> bool {
    let mut version = [0u8; 4];
    // Built against SudoVDA protocol 0.2.1: newer minors keep the IOCTLs
    control(
        handle,
        "GetProtocolVersion",
        0x8FF,
        None::<&()>,
        Some(&mut version),
    )
    .is_ok()
        && version[0] == 0
        && version[1] >= 2
}

fn ping(handle: Option<&OwnedHandle>) -> bool {
    let Some(handle) = handle else {
        return false;
    };
    // Narrows the race with the driver resetting the display (e.g. after an HDR toggle)
    let mut flags = 0;
    if unsafe { GetHandleInformation(borrow(handle), &mut flags) }.is_err() {
        eprintln!(
            "[SUDOVDA] PingDriver: handle no longer valid (err={})",
            get_last_error()
        );
        return false;
    }
    control(
        Some(handle),
        "PingDriver",
        0x888,
        None::<&()>,
        None::<&mut ()>,
    )
    .is_ok()
}

fn is_responsive(handle: Option<&OwnedHandle>) -> bool {
    handle.is_some() && is_compatible(handle) && ping(handle)
}

fn open_device() -> Option<OwnedHandle> {
    let info = DevInfo(
        unsafe {
            SetupDiGetClassDevsW(
                Some(&SUDOVDA_INTERFACE),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        }
        .ok()?,
    );
    let mut interface = SP_DEVICE_INTERFACE_DATA {
        cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
        ..Default::default()
    };
    let mut index = 0;
    while unsafe {
        SetupDiEnumDeviceInterfaces(info.0, None, &SUDOVDA_INTERFACE, index, &mut interface)
    }
    .is_ok()
    {
        index += 1;
        let mut size = 0;
        let _ = unsafe {
            SetupDiGetDeviceInterfaceDetailW(info.0, &interface, None, 0, Some(&mut size), None)
        };
        let mut buffer =
            vec![0u64; (size as usize).max(size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>()) / 8 + 1];
        let detail = buffer
            .as_mut_ptr()
            .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        unsafe { (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32 };
        if unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                info.0,
                &interface,
                Some(detail),
                size,
                Some(&mut size),
                None,
            )
        }
        .is_err()
        {
            continue;
        }
        let path = PCWSTR(unsafe { &raw const (*detail).DevicePath }.cast());
        let handle = unsafe {
            CreateFileW(
                path,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL
                    | FILE_FLAG_NO_BUFFERING
                    | FILE_FLAG_OVERLAPPED
                    | FILE_FLAG_WRITE_THROUGH,
                None,
            )
        };
        if let Ok(handle) = handle
            && !handle.is_invalid()
            && !handle.0.is_null()
        {
            return Some(own(handle));
        }
    }
    None
}

fn probe_sudovda() -> bool {
    is_responsive(open_device().as_ref())
}

static WATCHDOG: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
static WATCHDOG_STOP: AtomicBool = AtomicBool::new(false);
static WATCHDOG_FEED: AtomicBool = AtomicBool::new(false);
static WATCHDOG_GRACE_DEADLINE: Mutex<Option<Instant>> = Mutex::new(None);

pub fn stop_sudovda_watchdog() {
    WATCHDOG_STOP.store(true, Ordering::Release);
    let thread = {
        let mut thread = WATCHDOG.lock().unwrap();
        // The watchdog can't join itself; a later stop joins it
        if thread
            .as_ref()
            .is_none_or(|t| t.thread().id() == thread::current().id())
        {
            return;
        }
        thread.take()
    };
    if let Some(thread) = thread {
        let _ = thread.join();
    }
}

pub fn set_sudovda_feeding(enable: bool) {
    let Some(_scope) = enter_mutation() else {
        return;
    };
    if enable {
        *WATCHDOG_GRACE_DEADLINE.lock().unwrap() = Some(Instant::now() + WATCHDOG_GRACE);
    }
    WATCHDOG_FEED.store(enable, Ordering::Release);
}

/// Feeds the driver's watchdog from a duplicate of the device handle, while fed or within the
/// grace period; failed runs after repeated failed pings
pub fn start_sudovda_watchdog(failed: impl FnOnce() + Send + 'static, stop: Stop) -> bool {
    let handle = match DEVICE
        .lock()
        .unwrap()
        .handle
        .as_ref()
        .map(OwnedHandle::try_clone)
    {
        None => return false,
        Some(Err(_)) => {
            println!("[SUDOVDA] Watchdog: Failed to duplicate driver handle.");
            return false;
        }
        Some(Ok(handle)) => handle,
    };
    if stop.is_stopped() {
        return false;
    }
    let mut watchdog = WatchdogOut::default();
    if control(
        Some(&handle),
        "GetWatchdogTimeout",
        0x803,
        None::<&()>,
        Some(&mut watchdog),
    )
    .is_err()
    {
        println!("[SUDOVDA] Watchdog fetch failed!");
        return false;
    }
    println!(
        "[SUDOVDA] Watchdog: Timeout {}, Countdown {}",
        watchdog.timeout, watchdog.countdown
    );
    if watchdog.timeout == 0 {
        return !stop.is_stopped();
    }
    if stop.is_stopped() {
        return false;
    }
    WATCHDOG_STOP.store(false, Ordering::Release);
    *WATCHDOG_GRACE_DEADLINE.lock().unwrap() = Some(Instant::now() + WATCHDOG_GRACE);
    WATCHDOG_FEED.store(false, Ordering::Release);
    let interval = Duration::from_millis((u64::from(watchdog.timeout) * 1000 / 3).max(100));
    let thread = thread::spawn(move || {
        let stopped = || stop.is_stopped() || WATCHDOG_STOP.load(Ordering::Acquire);
        let mut failures = 0;
        loop {
            if stopped() {
                return;
            }
            let feed = WATCHDOG_FEED.load(Ordering::Acquire)
                || WATCHDOG_GRACE_DEADLINE
                    .lock()
                    .unwrap()
                    .is_some_and(|deadline| Instant::now() < deadline);
            if feed {
                if ping(Some(&handle)) {
                    failures = 0;
                } else {
                    failures += 1;
                    if failures > 3 {
                        drop(handle);
                        if !stop.is_stopped() {
                            error!(
                                "SudoVDA watchdog ping failed repeatedly; dispatching failure recovery."
                            );
                            failed();
                        }
                        return;
                    }
                }
            }
            if wait_unless(interval, stopped) {
                return;
            }
        }
    });
    *WATCHDOG.lock().unwrap() = Some(thread);
    true
}

fn close_sudovda_device(device: &mut Device) {
    WATCHDOG_STOP.store(true, Ordering::Release);
    stop_sudovda_watchdog();
    device.render_adapter = None;
    set_sudovda_feeding(false);
    if device.handle.take().is_some() {
        *WATCHDOG_GRACE_DEADLINE.lock().unwrap() = None;
    }
}

fn close_sudovda_device_scoped(device: &mut Device) {
    if let Some(_scope) = enter_mutation() {
        close_sudovda_device(device);
    }
}

pub fn close_sudovda() {
    close_sudovda_device(&mut DEVICE.lock().unwrap());
}

fn ensure_sudovda_device_ready(
    device: &mut Device,
    wait_cooldown: bool,
    stop: &Stop,
    allow_reinstall: bool,
) -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    if stop.is_stopped() {
        return false;
    }
    if is_responsive(device.handle.as_ref()) {
        return true;
    }
    if device.handle.is_some() {
        close_sudovda_device_scoped(device);
    }
    let reinstall = if allow_reinstall {
        Reinstall::Allowed
    } else {
        Reinstall::Refused
    };
    SUDOVDA.recover(probe_sudovda, wait_cooldown, stop, reinstall)
}

pub fn ensure_sudovda_ready(wait_cooldown: bool, stop: &Stop, allow_reinstall: bool) -> bool {
    ensure_sudovda_device_ready(
        &mut DEVICE.lock().unwrap(),
        wait_cooldown,
        stop,
        allow_reinstall,
    )
}

/// 0, else -1 (failed) or -2 (incompatible protocol)
pub fn open_sudovda(stop: &Stop, allow_reinstall: bool, allow_recovery: bool) -> i32 {
    let device = &mut *DEVICE.lock().unwrap();
    if stop.is_stopped() {
        return -1;
    }
    // Keeps a healthy handle: recovery reopens after making the driver ready
    if device.handle.is_some() {
        if is_responsive(device.handle.as_ref()) {
            return 0;
        }
        close_sudovda_device_scoped(device);
        if stop.is_stopped() {
            return -1;
        }
    }
    let mut retry_interval = 20;
    let mut attempted_recovery = false;
    loop {
        if stop.is_stopped() {
            return -1;
        }
        device.handle = open_device();
        if device.handle.is_some() {
            break;
        }
        if retry_interval > 320 {
            if !attempted_recovery {
                attempted_recovery = true;
                if allow_recovery
                    && ensure_sudovda_device_ready(device, true, stop, allow_reinstall)
                {
                    retry_interval = 20;
                    continue;
                }
            }
            println!("[SUDOVDA] Open device failed!");
            return -1;
        }
        retry_interval *= 2;
        if stop.wait(Duration::from_millis(retry_interval)) {
            return -1;
        }
    }
    if stop.is_stopped() {
        close_sudovda_device_scoped(device);
        return -1;
    }
    if !is_compatible(device.handle.as_ref()) {
        println!("[SUDOVDA] SUDOVDA protocol not compatible with driver!");
        close_sudovda_device_scoped(device);
        return -2;
    }
    device.generation += 1;
    device.render_adapter = None;
    0
}

pub fn is_sudovda_open() -> bool {
    DEVICE.lock().unwrap().handle.is_some()
}

/// Users may remove SudoVDA when they don't use virtual displays: status and enumeration paths
/// never repair a missing device node
pub fn is_sudovda_installed() -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    is_responsive(DEVICE.lock().unwrap().handle.as_ref())
        || probe_sudovda()
        || SUDOVDA.find_instance_id().is_some()
}

/// A duplicate of the device handle, none when closed; Err when it can't be duplicated
pub fn duplicate_sudovda_handle() -> Result<Option<OwnedHandle>, ()> {
    match &DEVICE.lock().unwrap().handle {
        None => Ok(None),
        Some(handle) => handle.try_clone().map(Some).map_err(|_| ()),
    }
}

pub fn set_sudovda_render_adapter(luid: LUID, name: &str, dedicated: u64, shared: u64) -> bool {
    let device = &mut *DEVICE.lock().unwrap();
    if device.handle.is_none() {
        return false;
    }
    if device.render_adapter == Some((device.generation, luid)) {
        debug!(
            "SudoVDA render-adapter request for '{name}' is already current for this driver handle generation."
        );
        return true;
    }
    // The driver updates its preference before all its work completes, so a failure leaves
    // the prior request ambiguous
    device.render_adapter = None;
    if control(
        device.handle.as_ref(),
        "SetRenderAdapter",
        0x802,
        Some(&luid),
        None::<&mut ()>,
    )
    .is_err()
    {
        warn!("SudoVDA driver rejected exact render adapter '{name}'.");
        return false;
    }
    device.render_adapter = Some((device.generation, luid));
    info!(
        "SudoVDA virtual display render-adapter request accepted for '{name}' (dedicated={} MiB, shared={} MiB). This confirms the request, not the adapter later observed by AssignSwapChain.",
        dedicated / (1024 * 1024),
        shared / (1024 * 1024)
    );
    true
}

/// The handle generation and adapter of the render-adapter request accepted on the open handle
pub fn get_sudovda_render_adapter() -> Option<(u64, LUID)> {
    let device = DEVICE.lock().unwrap();
    device
        .render_adapter
        .filter(|(generation, _)| device.handle.is_some() && *generation == device.generation)
}

fn copy_truncated(s: &CStr) -> [u8; 14] {
    let mut out = [0; 14];
    let bytes = s.to_bytes();
    let length = bytes.len().min(13);
    out[..length].copy_from_slice(&bytes[..length]);
    out
}

/// The Win32 error, 0 on success
pub fn add_sudovda_display(
    width: u32,
    height: u32,
    refresh_rate: u32,
    guid: GUID,
    name: Option<&CStr>,
    serial: Option<&CStr>,
    added: &mut AddedDisplay,
) -> u32 {
    let device = DEVICE.lock().unwrap();
    if device.handle.is_none() {
        return ERROR_INVALID_HANDLE.0;
    }
    let (Some(name), Some(serial)) = (name, serial) else {
        return ERROR_INVALID_PARAMETER.0;
    };
    let params = AddParams {
        width,
        height,
        refresh_rate,
        guid,
        name: copy_truncated(name),
        serial: copy_truncated(serial),
    };
    control(
        device.handle.as_ref(),
        "AddVirtualDisplay",
        0x800,
        Some(&params),
        Some(added),
    )
    .err()
    .unwrap_or(0)
}

/// The Win32 error, 0 on success
pub fn remove_sudovda_display(guid: GUID) -> u32 {
    let device = DEVICE.lock().unwrap();
    control(
        device.handle.as_ref(),
        "RemoveVirtualDisplay",
        0x801,
        Some(&guid),
        None::<&mut ()>,
    )
    .err()
    .unwrap_or(0)
}

/// The GDI name of the added display's source, matched by target ID alone
pub fn get_sudovda_added_name(added: &AddedDisplay) -> Option<Vec<u16>> {
    let (paths, _) = query_paths(QDC_ONLY_ACTIVE_PATHS).ok()?;
    let path = paths
        .iter()
        .find(|path| path.targetInfo.id == added.target_id)?;
    let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
    name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
    name.header.size = size_of_val(&name) as u32;
    name.header.adapterId = added.adapter_luid;
    name.header.id = path.sourceInfo.id;
    if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } != 0 {
        return None;
    }
    let length = name
        .viewGdiDeviceName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(name.viewGdiDeviceName.len());
    Some(name.viewGdiDeviceName[..length].to_vec())
}

pub fn set_sudovda_registry_defaults() {
    let Some(_scope) = enter_mutation() else {
        return;
    };
    let mut key = HKEY::default();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\SudoMaker\SudoVDA"),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE | KEY_WOW64_64KEY,
            None,
            &mut key,
            None,
        )
    };
    if status != ERROR_SUCCESS {
        warn!(
            "Failed to create SudoVDA registry key (status={})",
            status.0
        );
        return;
    }
    for (name, value) in [(w!("sdrBits"), 10u32), (w!("hdrBits"), 12)] {
        let status =
            unsafe { RegSetValueExW(key, name, None, REG_DWORD, Some(&value.to_ne_bytes())) };
        if status != ERROR_SUCCESS {
            warn!(
                "Failed to set SudoVDA registry value {} (status={})",
                unsafe { name.display() },
                status.0
            );
        }
    }
    let _ = unsafe { RegCloseKey(key) };
}
