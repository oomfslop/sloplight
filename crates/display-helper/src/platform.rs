//! Windows services the state machine uses: heartbeat, the logon restore task, the virtual
//! display identity, shell refresh and display notifications

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use display::types::EnumeratedDevice;
use log::{debug, error, info};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, HANDLE, HLOCAL, HWND, LPARAM, LRESULT,
    LocalFree, WPARAM,
};
use windows::Win32::Graphics::Gdi::{BITSPIXEL, GetDC, GetDeviceCaps, PLANES, ReleaseDC};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{
    GetTokenInformation, LookupAccountNameW, PSID, SID_NAME_USE, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Power::{
    RegisterPowerSettingNotification, UnregisterPowerSettingNotification,
};
use windows::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTSDomainName, WTSFreeMemory, WTSGetActiveConsoleSessionId,
    WTSQuerySessionInformationW, WTSQueryUserToken, WTSUserName,
};
use windows::Win32::System::SystemServices::GUID_MONITOR_POWER_ON;
use windows::Win32::System::TaskScheduler::{
    IExecAction, ILogonTrigger, ITaskFolder, ITaskService, TASK_ACTION_EXEC, TASK_CREATE_OR_UPDATE,
    TASK_LOGON_GROUP, TASK_LOGON_INTERACTIVE_TOKEN, TASK_RUNLEVEL_LUA, TASK_TRIGGER_LOGON,
    TaskScheduler,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::System::WindowsProgramming::GetUserNameW;
use windows::Win32::UI::Shell::{
    SHCNE_ASSOCCHANGED, SHCNF_FLUSHNOWAIT, SHCNF_IDLIST, SHChangeNotify,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BSTR, Interface, PCWSTR, PWSTR, w};

use crate::model::DisplayEvent;

/// Liveness of the server while a session is verified: 30 s optional, then 30 s without a ping
/// opens a 2 minute recovery window
#[derive(Default)]
pub struct Heartbeat(Mutex<HeartbeatState>);

#[derive(Default)]
struct HeartbeatState {
    armed: bool,
    last_ping: Option<Instant>,
    optional_until: Option<Instant>,
    recovery_deadline: Option<Instant>,
}

impl Heartbeat {
    pub fn arm(&self) {
        let now = Instant::now();
        *self.0.lock().unwrap() = HeartbeatState {
            armed: true,
            last_ping: Some(now),
            optional_until: Some(now + Duration::from_secs(30)),
            recovery_deadline: None,
        };
    }

    pub fn disarm(&self) {
        let mut state = self.0.lock().unwrap();
        state.armed = false;
        state.optional_until = None;
        state.recovery_deadline = None;
    }

    pub fn record_ping(&self) {
        let mut state = self.0.lock().unwrap();
        if state.armed {
            state.last_ping = Some(Instant::now());
            state.recovery_deadline = None;
        }
    }

    pub fn record_liveness_ping(&self) {
        let mut state = self.0.lock().unwrap();
        if state.armed {
            state.last_ping = Some(Instant::now());
        }
    }

    pub fn check_timeout(&self) -> bool {
        let mut state = self.0.lock().unwrap();
        let now = Instant::now();
        if !state.armed || state.optional_until.is_some_and(|until| now < until) {
            return false;
        }
        match state.recovery_deadline {
            None => {
                if state
                    .last_ping
                    .is_some_and(|ping| now - ping >= Duration::from_secs(30))
                {
                    state.recovery_deadline = Some(now + Duration::from_secs(120));
                }
                false
            }
            Some(deadline) if now >= deadline => {
                state.disarm_locked();
                true
            }
            Some(_) => false,
        }
    }
}

impl HeartbeatState {
    fn disarm_locked(&mut self) {
        self.armed = false;
        self.optional_until = None;
        self.recovery_deadline = None;
    }
}

fn sid_to_string(sid: PSID) -> Option<String> {
    let mut text = PWSTR::null();
    unsafe { ConvertSidToStringSidW(sid, &mut text) }.ok()?;
    let value = unsafe { text.to_string() }.ok();
    unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
    value
}

fn query_token_user_sid(token: HANDLE) -> Option<String> {
    let mut size = 0;
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut size) };
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    if size == 0
        || unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buffer.as_mut_ptr().cast()),
                size,
                &mut size,
            )
        }
        .is_err()
    {
        return None;
    }
    sid_to_string(unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid })
}

fn query_session_user_sid(session: u32) -> Option<String> {
    let mut token = HANDLE::default();
    unsafe { WTSQueryUserToken(session, &mut token) }.ok()?;
    let sid = query_token_user_sid(token);
    let _ = unsafe { CloseHandle(token) };
    sid
}

fn query_process_user_sid() -> Option<String> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.ok()?;
    let sid = query_token_user_sid(token);
    let _ = unsafe { CloseHandle(token) };
    sid
}

fn lookup_account_sid(account: &str) -> Option<String> {
    if account.is_empty() {
        return None;
    }
    let account = display::api::to_wide(account);
    let (mut sid_size, mut domain_size) = (0, 0);
    let mut kind = SID_NAME_USE::default();
    let _ = unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(account.as_ptr()),
            None,
            &mut sid_size,
            None,
            &mut domain_size,
            &mut kind,
        )
    };
    if sid_size == 0 {
        return None;
    }
    let mut sid = vec![0u64; (sid_size as usize).div_ceil(8)];
    let mut domain = vec![0u16; domain_size.max(1) as usize];
    unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(account.as_ptr()),
            Some(PSID(sid.as_mut_ptr().cast())),
            &mut sid_size,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_size,
            &mut kind,
        )
    }
    .ok()?;
    sid_to_string(PSID(sid.as_mut_ptr().cast()))
}

fn query_session_string(
    session: u32,
    class: windows::Win32::System::RemoteDesktop::WTS_INFO_CLASS,
) -> String {
    let mut buffer = PWSTR::null();
    let mut bytes = 0;
    if unsafe {
        WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            session,
            class,
            &mut buffer,
            &mut bytes,
        )
    }
    .is_err()
    {
        return String::new();
    }
    let value = unsafe { buffer.to_string() }.unwrap_or_default();
    unsafe { WTSFreeMemory(buffer.0.cast()) };
    value
}

fn resolve_username() -> String {
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    let user = query_session_string(session, WTSUserName);
    if !user.is_empty() {
        let domain = query_session_string(session, WTSDomainName);
        return if domain.is_empty() {
            user
        } else {
            format!("{domain}\\{user}")
        };
    }
    let mut name = [0u16; 257];
    let mut size = name.len() as u32;
    if unsafe { GetUserNameW(Some(PWSTR(name.as_mut_ptr())), &mut size) }.is_ok() {
        return display::api::to_utf8(&name);
    }
    String::new()
}

/// The SID whose logon should trigger the restore: the console session's user (we normally run as
/// SYSTEM), else our own, never a service account
fn resolve_user_sid() -> Option<String> {
    let is_service = |sid: &String| {
        ["S-1-5-18", "S-1-5-19", "S-1-5-20"]
            .iter()
            .any(|s| s.eq_ignore_ascii_case(sid))
    };
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    query_session_user_sid(session)
        .filter(|sid| !is_service(sid))
        .or_else(|| query_process_user_sid().filter(|sid| !is_service(sid)))
        .or_else(|| lookup_account_sid(&resolve_username()).filter(|sid| !is_service(sid)))
}

#[derive(PartialEq, Eq)]
enum TaskState {
    Missing,
    Enabled,
    Disabled,
    Unavailable,
}

const TASK_NAME: &str = "VibeshineDisplayRestore";

fn read_task_state(folder: &ITaskFolder) -> TaskState {
    match unsafe { folder.GetTask(&BSTR::from(TASK_NAME)) } {
        Err(e)
            if e.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                || e.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
        {
            TaskState::Missing
        }
        Err(_) => TaskState::Unavailable,
        Ok(task) => match unsafe { task.Enabled() } {
            Ok(enabled) if enabled.as_bool() => TaskState::Enabled,
            Ok(_) => TaskState::Disabled,
            Err(_) => TaskState::Unavailable,
        },
    }
}

/// The logon task that restores displays after a reboot; a task the user disabled is preserved
#[derive(Default)]
pub struct ScheduledTask;

struct ComScope;

impl Drop for ComScope {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn open_task_folder() -> windows::core::Result<(ComScope, ITaskService, ITaskFolder)> {
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if hr.is_err() {
        error!(
            "Display helper v2: failed to initialize COM for Task Scheduler: 0x{:x}",
            hr.0
        );
        return Err(hr.into());
    }
    let scope = ComScope;
    let service: ITaskService =
        unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER) }?;
    let empty = VARIANT::default();
    unsafe { service.Connect(&empty, &empty, &empty, &empty) }?;
    let folder = unsafe { service.GetFolder(&BSTR::from("\\")) }?;
    Ok((scope, service, folder))
}

impl ScheduledTask {
    pub fn create(&self) -> bool {
        let user_sid = resolve_user_sid();
        let result = (|| -> windows::core::Result<bool> {
            let (_scope, service, folder) = open_task_folder()?;
            let state = read_task_state(&folder);
            if !matches!(state, TaskState::Missing | TaskState::Enabled) {
                info!(
                    "Display helper v2: preserving restore task state: {}",
                    if state == TaskState::Disabled {
                        "disabled"
                    } else {
                        "unavailable"
                    }
                );
                return Ok(state == TaskState::Disabled);
            }
            let task = unsafe { service.NewTask(0) }?;
            unsafe {
                if let Ok(info) = task.RegistrationInfo() {
                    let _ = info.SetAuthor(&BSTR::from("Sunshine Display Helper"));
                    let _ = info.SetDescription(&BSTR::from(
                        "Automatically restores display settings after reboot",
                    ));
                }
                if let Ok(settings) = task.Settings() {
                    let _ = settings.SetStartWhenAvailable(true.into());
                    let _ = settings.SetDisallowStartIfOnBatteries(false.into());
                    let _ = settings.SetStopIfGoingOnBatteries(false.into());
                    let _ = settings.SetExecutionTimeLimit(&BSTR::from("PT0S"));
                    let _ = settings.SetHidden(true.into());
                }
                let trigger = task.Triggers()?.Create(TASK_TRIGGER_LOGON)?;
                if let Ok(logon) = trigger.cast::<ILogonTrigger>() {
                    let _ = logon.SetId(&BSTR::from("SunshineDisplayHelperLogonTrigger"));
                    let _ = logon.SetEnabled(true.into());
                    if let Some(sid) = &user_sid {
                        let _ = logon.SetUserId(&BSTR::from(sid.as_str()));
                    }
                }
                let action = task
                    .Actions()?
                    .Create(TASK_ACTION_EXEC)?
                    .cast::<IExecAction>()?;
                let exe = std::env::current_exe().map_err(|_| windows::core::Error::empty())?;
                action.SetPath(&BSTR::from(exe.to_string_lossy().as_ref()))?;
                action
                    .SetArguments(&BSTR::from(crate::paths::restore_task_arguments().as_str()))?;
            }
            // Without an interactive token BUILTIN\Users by SID avoids localized account names
            let logon_type = if user_sid.is_some() {
                TASK_LOGON_INTERACTIVE_TOKEN
            } else {
                TASK_LOGON_GROUP
            };
            if let Ok(principal) = unsafe { task.Principal() } {
                unsafe {
                    let _ = match &user_sid {
                        Some(sid) => principal.SetUserId(&BSTR::from(sid.as_str())),
                        None => principal.SetGroupId(&BSTR::from("S-1-5-32-545")),
                    };
                    let _ = principal.SetLogonType(logon_type);
                    let _ = principal.SetRunLevel(TASK_RUNLEVEL_LUA);
                }
            }
            let user = VARIANT::from(user_sid.as_deref().unwrap_or("S-1-5-32-545"));
            let registered = unsafe {
                folder.RegisterTaskDefinition(
                    &BSTR::from(TASK_NAME),
                    &task,
                    TASK_CREATE_OR_UPDATE.0,
                    &user,
                    &VARIANT::default(),
                    logon_type,
                    &VARIANT::from(""),
                )
            };
            if let Err(e) = registered {
                error!(
                    "Display helper v2: failed to register scheduled task: 0x{:x}",
                    e.code().0
                );
                return Ok(false);
            }
            Ok(true)
        })();
        result.unwrap_or(false)
    }

    /// A task the user disabled stays so the next stream can't silently re-enable it
    pub fn delete(&self) -> bool {
        let Ok((_scope, _service, folder)) = open_task_folder() else {
            return false;
        };
        let state = read_task_state(&folder);
        if !matches!(state, TaskState::Missing | TaskState::Enabled) {
            return state == TaskState::Disabled;
        }
        match unsafe { folder.DeleteTask(&BSTR::from(TASK_NAME), 0) } {
            Err(e) => e.code() == ERROR_FILE_NOT_FOUND.to_hresult(),
            Ok(()) => true,
        }
    }
}

/// The identity of the SudoVDA virtual display
#[derive(Default)]
pub struct VirtualDisplayDriver;

fn is_sudovda_display(device: &EnumeratedDevice) -> bool {
    device
        .friendly_name
        .eq_ignore_ascii_case("SudoMaker Virtual Display Adapter")
        || device.edid.as_ref().is_some_and(|edid| {
            edid.manufacturer_id.eq_ignore_ascii_case("SMK")
                && edid.product_code.eq_ignore_ascii_case("D1CE")
        })
}

impl VirtualDisplayDriver {
    /// Prefers the primary, then an active display. A display name without a stable ID is an
    /// intermediate observation that would chain applies, so it counts as unavailable.
    pub fn get_device_id(&self) -> String {
        let _skip = display::api::skip_recovery();
        let devices = display::device::enum_available_devices(false);
        let mut best: Option<&EnumeratedDevice> = None;
        for device in devices.iter().filter(|d| is_sudovda_display(d)) {
            if device.info.as_ref().is_some_and(|i| i.primary) {
                best = Some(device);
                break;
            }
            if best.is_none_or(|b| b.info.is_none() && device.info.is_some()) {
                best = Some(device);
            }
        }
        best.map(|d| d.device_id.clone()).unwrap_or_default()
    }
}

fn broadcast_setting_change(area: PCWSTR) {
    let mut result = 0;
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(area.as_ptr() as isize),
            SMTO_ABORTIFHUNG | SMTO_NORMAL,
            100,
            Some(&mut result),
        )
    };
}

/// Shell refresh after display changes. The pointer-bearing WM_SETTINGCHANGE broadcasts wait on
/// every top-level window, so they run on a coalescing worker, never on the capture gate.
pub struct Workarounds {
    pending: Arc<(Mutex<Option<bool>>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl Workarounds {
    pub fn new() -> Self {
        let pending = Arc::new((Mutex::new(Some(false)), Condvar::new()));
        let shared = pending.clone();
        let worker = std::thread::spawn(move || {
            let (lock, changed) = &*shared;
            loop {
                let mut state = changed
                    .wait_while(lock.lock().unwrap(), |s| *s == Some(false))
                    .unwrap();
                if state.is_none() {
                    return;
                }
                *state = Some(false);
                drop(state);
                let Some(_scope) =
                    crate::borrow::enter_native_scope(true, &|| lock.lock().unwrap().is_none())
                else {
                    return;
                };
                broadcast_setting_change(w!("ShellState"));
                broadcast_setting_change(w!("IconMetrics"));
            }
        });
        Self {
            pending,
            worker: Some(worker),
        }
    }

    pub fn refresh_shell(&self) {
        let Some(_scope) = crate::borrow::enter_native_scope(true, &|| false) else {
            return;
        };
        unsafe {
            SHChangeNotify(
                SHCNE_ASSOCCHANGED,
                SHCNF_IDLIST | SHCNF_FLUSHNOWAIT,
                None,
                None,
            );
            // SPIF_SENDCHANGE would broadcast synchronously without any timeout
            let _ = SystemParametersInfoW(
                SPI_SETICONS,
                0,
                None,
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            );
            let dc = GetDC(None);
            let mut bpp = 32;
            if !dc.is_invalid() {
                let (planes, bits) = (
                    GetDeviceCaps(Some(dc), PLANES),
                    GetDeviceCaps(Some(dc), BITSPIXEL),
                );
                if planes > 0 && bits > 0 {
                    bpp = planes * bits;
                }
                ReleaseDC(None, dc);
            }
            let (width, height) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
            let resolution = (width as u32 & 0xffff) | ((height as u32 & 0xffff) << 16);
            // WM_DISPLAYCHANGE carries no pointers, so Windows can deliver it asynchronously
            let _ = SendNotifyMessageW(
                HWND_BROADCAST,
                WM_DISPLAYCHANGE,
                WPARAM(bpp as usize),
                LPARAM(resolution as isize),
            );
        }
        let (lock, changed) = &*self.pending;
        if let Some(pending) = lock.lock().unwrap().as_mut() {
            *pending = true;
        }
        changed.notify_one();
    }
}

impl Drop for Workarounds {
    fn drop(&mut self) {
        *self.pending.0.lock().unwrap() = None;
        self.pending.1.notify_one();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

type EventCallback = Box<dyn Fn(DisplayEvent) + Send + Sync>;

struct PumpState {
    callback: EventCallback,
    /// Last GUID_MONITOR_POWER_ON value, to signal only the off-to-on edge
    monitor_on: Mutex<Option<bool>>,
}

const MONITOR_INTERFACE: windows::core::GUID =
    windows::core::GUID::from_u128(0xe6f07b5f_ee97_4a90_b076_33f57bf4eaa7);

unsafe extern "system" fn handle_window_message(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        let create = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize) };
        return LRESULT(1);
    }
    let state = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const PumpState;
    if let Some(state) = unsafe { state.as_ref() } {
        let signal = |event| (state.callback)(event);
        match message {
            WM_DISPLAYCHANGE => signal(DisplayEvent::DisplayChange),
            WM_DEVICECHANGE => match wparam.0 as u32 {
                DBT_DEVICEARRIVAL => {
                    debug!("Display notification: event=arrival");
                    signal(DisplayEvent::DeviceArrival);
                }
                DBT_DEVICEREMOVECOMPLETE => {
                    debug!("Display notification: event=removal");
                    signal(DisplayEvent::DeviceRemoval);
                }
                DBT_DEVNODES_CHANGED => signal(DisplayEvent::DisplayChange),
                _ => {}
            },
            WM_POWERBROADCAST => match wparam.0 as u32 {
                PBT_APMRESUMEAUTOMATIC => signal(DisplayEvent::PowerResume),
                PBT_POWERSETTINGCHANGE => {
                    let setting = unsafe {
                        (lparam.0 as *const windows::Win32::System::Power::POWERBROADCAST_SETTING)
                            .as_ref()
                    };
                    let mut previous = state.monitor_on.lock().unwrap();
                    match setting
                        .filter(|s| s.PowerSetting == GUID_MONITOR_POWER_ON && s.DataLength == 4)
                    {
                        Some(setting) => {
                            let on =
                                unsafe { setting.Data.as_ptr().cast::<u32>().read_unaligned() }
                                    != 0;
                            let woke = *previous == Some(false) && on;
                            *previous = Some(on);
                            drop(previous);
                            if woke {
                                signal(DisplayEvent::PowerResume);
                            }
                        }
                        None => *previous = None,
                    }
                }
                _ => {}
            },
            WM_DESTROY => unsafe { PostQuitMessage(0) },
            _ => {}
        }
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// Display, device and power notifications from a hidden top-level window: a message-only window
/// doesn't receive the broadcast WM_DISPLAYCHANGE
pub struct EventPump {
    hwnd: Arc<AtomicIsize>,
    worker: Option<JoinHandle<()>>,
}

impl EventPump {
    pub fn start(callback: EventCallback) -> Self {
        let hwnd = Arc::new(AtomicIsize::new(0));
        let published = hwnd.clone();
        let worker = std::thread::spawn(move || {
            let state = Box::new(PumpState {
                callback,
                monitor_on: Mutex::new(None),
            });
            let instance = unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(None) }
                .unwrap_or_default();
            let class = w!("SunshineDisplayEventWindow");
            let window_class = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(handle_window_message),
                hInstance: instance.into(),
                lpszClassName: class,
                ..Default::default()
            };
            unsafe { RegisterClassExW(&window_class) };
            let Ok(window) = (unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    class,
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(instance.into()),
                    Some((&raw const *state).cast()),
                )
            }) else {
                return;
            };
            published.store(window.0 as isize, Ordering::Release);
            let power = unsafe {
                RegisterPowerSettingNotification(
                    HANDLE(window.0),
                    &GUID_MONITOR_POWER_ON,
                    DEVICE_NOTIFY_WINDOW_HANDLE,
                )
            };
            let filter = DEV_BROADCAST_DEVICEINTERFACE_W {
                dbcc_size: size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
                dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0,
                dbcc_classguid: MONITOR_INTERFACE,
                ..Default::default()
            };
            let device = unsafe {
                RegisterDeviceNotificationW(
                    HANDLE(window.0),
                    (&raw const filter).cast(),
                    DEVICE_NOTIFY_WINDOW_HANDLE,
                )
            };
            let mut message = MSG::default();
            while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
                unsafe {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            if let Ok(power) = power {
                let _ = unsafe { UnregisterPowerSettingNotification(power) };
            }
            if let Ok(device) = device {
                let _ = unsafe { UnregisterDeviceNotification(device) };
            }
            let _ = unsafe { DestroyWindow(window) };
            published.store(0, Ordering::Release);
            drop(state);
        });
        Self {
            hwnd,
            worker: Some(worker),
        }
    }
}

impl Drop for EventPump {
    fn drop(&mut self) {
        let hwnd = self.hwnd.load(Ordering::Acquire);
        if hwnd != 0 {
            let _ =
                unsafe { PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
