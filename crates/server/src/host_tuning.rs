//! Tunes Windows while something streams, and puts it back

use std::ffi::c_void;
use std::sync::{LazyLock, Mutex};

use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library, Symbol};
use log::{debug, error, info, warn};
use windows::Wdk::System::SystemInformation::NtQueryTimerResolution;
use windows::Win32::Foundation::{ERROR_SUCCESS, GetLastError, HANDLE, NTSTATUS};
use windows::Win32::Graphics::Dwm::DwmEnableMMCSS;
use windows::Win32::Media::{TIMERR_NOERROR, timeBeginPeriod, timeEndPeriod};
use windows::Win32::NetworkManagement::WiFi::{
    WLAN_INTERFACE_INFO_LIST, WLAN_INTF_OPCODE, wlan_interface_state_connected,
    wlan_intf_opcode_media_streaming_mode,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetPriorityClass, HIGH_PRIORITY_CLASS, PROCESS_CREATION_FLAGS,
    SetPriorityClass,
};
use windows::Win32::UI::Accessibility::MOUSEKEYS;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, MKF_AVAILABLE, MKF_MOUSEKEYSON, SM_MOUSEPRESENT, SPI_GETMOUSEKEYS,
    SPI_SETMOUSEKEYS, SYSTEM_PARAMETERS_INFO_ACTION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SystemParametersInfoW,
};
use windows::core::{BOOL, GUID};

use crate::{dhhost, nvprefs, process};

windows::core::link!("ntdll.dll" "system" fn NtSetTimerResolution(resolution: u32, set: bool, current: *mut u32) -> NTSTATUS);

/// What was changed is kept until it could be put back, which a later stop retries
struct Scheduling {
    users: usize,
    /// The native request, in 100 ns
    timer_resolution: Option<u32>,
    has_timer_period: bool,
    previous_priority: Option<u32>,
}

static SCHEDULING: Mutex<Scheduling> = Mutex::new(Scheduling {
    users: 0,
    timer_resolution: None,
    has_timer_period: false,
    previous_priority: None,
});

impl Scheduling {
    fn acquire(&mut self) {
        self.users += 1;
        if self.users > 1 {
            return;
        }
        if self.timer_resolution.is_none() && !self.has_timer_period {
            self.timer_resolution = request_timer_resolution();
            if let Some(resolution) = self.timer_resolution {
                info!(
                    "Stream scheduling acquired native timer resolution request {resolution} (100-ns units)"
                );
            } else {
                error!("NtSetTimerResolution() failed, falling back to timeBeginPeriod()");
                let result = unsafe { timeBeginPeriod(1) };
                self.has_timer_period = result == TIMERR_NOERROR;
                if self.has_timer_period {
                    info!("Stream scheduling acquired WinMM 1 ms timer period");
                } else {
                    warn!("Unable to begin timer period: {result}");
                }
            }
        }
        if self.previous_priority.is_some() {
            return;
        }
        // Only raised when the previous one can be restored
        let process = unsafe { GetCurrentProcess() };
        let priority = unsafe { GetPriorityClass(process) };
        if priority == 0 {
            warn!("Unable to get process priority class: {}", get_last_error());
        } else if priority == HIGH_PRIORITY_CLASS.0 {
            info!("Stream scheduling kept the preexisting HIGH_PRIORITY_CLASS unchanged");
        } else if unsafe { SetPriorityClass(process, HIGH_PRIORITY_CLASS) }.is_ok() {
            self.previous_priority = Some(priority);
            info!(
                "Stream scheduling raised process priority from {priority} to HIGH_PRIORITY_CLASS"
            );
        } else {
            warn!(
                "Unable to raise process priority class: {}",
                get_last_error()
            );
        }
    }

    fn release(&mut self) {
        self.users = self.users.saturating_sub(1);
        if self.users > 0 {
            return;
        }
        if let Some(previous) = self.previous_priority {
            let process = unsafe { GetCurrentProcess() };
            let priority = unsafe { GetPriorityClass(process) };
            if priority == 0 {
                warn!(
                    "Unable to get process priority class for restoration: {}",
                    get_last_error()
                );
            } else if priority != HIGH_PRIORITY_CLASS.0 {
                self.previous_priority = None;
                info!(
                    "Stream scheduling preserved externally changed process priority class {priority}"
                );
            } else if unsafe { SetPriorityClass(process, PROCESS_CREATION_FLAGS(previous)) }.is_ok()
            {
                self.previous_priority = None;
                info!("Stream scheduling restored process priority class {previous}");
            } else {
                warn!(
                    "Unable to restore process priority class: {}",
                    get_last_error()
                );
            }
        }
        if let Some(resolution) = self.timer_resolution {
            let status = unsafe { NtSetTimerResolution(resolution, false, &mut 0) };
            if status.is_ok() {
                self.timer_resolution = None;
                info!("Stream scheduling released native timer resolution request {resolution}");
            } else {
                error!("Unable to release native timer resolution: {}", status.0);
            }
        }
        if self.has_timer_period {
            let result = unsafe { timeEndPeriod(1) };
            if result == TIMERR_NOERROR {
                self.has_timer_period = false;
                info!("Stream scheduling released WinMM 1 ms timer period");
            } else {
                warn!("Unable to end timer period: {result}");
            }
        }
    }
}

fn get_last_error() -> u32 {
    unsafe { GetLastError() }.0
}

/// Asks for the finest one there is
fn request_timer_resolution() -> Option<u32> {
    let (mut coarsest, mut finest, mut current) = (0, 0, 0);
    unsafe {
        NtQueryTimerResolution(&mut coarsest, &mut finest, &mut current)
            .ok()
            .ok()?;
        NtSetTimerResolution(finest, true, &mut current).ok().ok()?;
    }
    Some(finest)
}

/// wlanapi.dll, which Windows Server doesn't install by default
struct WlanApi {
    open: Symbol<unsafe extern "system" fn(u32, *const c_void, *mut u32, *mut HANDLE) -> u32>,
    close: Symbol<unsafe extern "system" fn(HANDLE, *const c_void) -> u32>,
    free: Symbol<unsafe extern "system" fn(*const c_void)>,
    enumerate: Symbol<
        unsafe extern "system" fn(HANDLE, *const c_void, *mut *mut WLAN_INTERFACE_INFO_LIST) -> u32,
    >,
    set: Symbol<
        unsafe extern "system" fn(
            HANDLE,
            *const GUID,
            WLAN_INTF_OPCODE,
            u32,
            *const c_void,
            *const c_void,
        ) -> u32,
    >,
    _library: Library,
}

static WLAN_API: LazyLock<Option<WlanApi>> = LazyLock::new(|| unsafe {
    let library = Library::load_with_flags("wlanapi.dll", LOAD_LIBRARY_SEARCH_SYSTEM32)
        .inspect_err(|_| debug!("wlanapi.dll is not available on this OS"))
        .ok()?;
    let load = || -> Result<WlanApi, libloading::Error> {
        Ok(WlanApi {
            open: library.get(b"WlanOpenHandle\0")?,
            close: library.get(b"WlanCloseHandle\0")?,
            free: library.get(b"WlanFreeMemory\0")?,
            enumerate: library.get(b"WlanEnumInterfaces\0")?,
            set: library.get(b"WlanSetInterface\0")?,
            _library: library,
        })
    };
    load()
        .inspect_err(|_| error!("wlanapi.dll is missing exports?"))
        .ok()
});

/// Keeps the wireless interfaces from scanning in the background, which loses packets, until it's
/// closed
struct WlanStreaming(&'static WlanApi, HANDLE);

unsafe impl Send for WlanStreaming {}

static WLAN_STREAMING: Mutex<Option<WlanStreaming>> = Mutex::new(None);

impl WlanStreaming {
    fn start() -> Option<Self> {
        const CLIENT_VERSION: u32 = 2;
        let api = WLAN_API.as_ref()?;
        let mut handle = HANDLE::default();
        let null = std::ptr::null();
        if unsafe { (api.open)(CLIENT_VERSION, null, &mut 0, &mut handle) } != ERROR_SUCCESS.0 {
            return None;
        }
        let streaming = Self(api, handle);
        let mut list = std::ptr::null_mut();
        if unsafe { (api.enumerate)(handle, null, &mut list) } != ERROR_SUCCESS.0 {
            return None;
        }
        let interfaces = unsafe {
            std::slice::from_raw_parts(
                (&raw const (*list).InterfaceInfo)
                    .cast::<windows::Win32::NetworkManagement::WiFi::WLAN_INTERFACE_INFO>(),
                (*list).dwNumberOfItems as usize,
            )
        };
        for (index, interface) in interfaces.iter().enumerate() {
            let value = BOOL::from(true);
            if interface.isState == wlan_interface_state_connected
                && unsafe {
                    (api.set)(
                        handle,
                        &interface.InterfaceGuid,
                        wlan_intf_opcode_media_streaming_mode,
                        size_of_val(&value) as u32,
                        (&raw const value).cast(),
                        null,
                    )
                } == ERROR_SUCCESS.0
            {
                info!("WLAN interface {index} is now in low latency mode");
            }
        }
        unsafe { (api.free)(list.cast()) };
        Some(streaming)
    }
}

impl Drop for WlanStreaming {
    fn drop(&mut self) {
        unsafe { (self.0.close)(self.1, std::ptr::null()) };
    }
}

/// The settings to put back
static PREVIOUS_MOUSE_KEYS: Mutex<Option<MOUSEKEYS>> = Mutex::new(None);

fn access_mouse_keys(action: SYSTEM_PARAMETERS_INFO_ACTION, state: &mut MOUSEKEYS) -> bool {
    unsafe {
        SystemParametersInfoW(
            action,
            0,
            Some((&raw mut *state).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok()
}

/// Makes the system draw a cursor also when no mouse is attached, as after a KVM switch. The
/// streams check it at every frame.
pub fn enable_mouse_keys() {
    let mut previous = PREVIOUS_MOUSE_KEYS.lock().unwrap();
    if previous.is_some() || unsafe { GetSystemMetrics(SM_MOUSEPRESENT) } != 0 {
        return;
    }
    info!(
        "A mouse was not detected. Sunshine will enable Mouse Keys while streaming to force the mouse cursor to appear."
    );
    let size = size_of::<MOUSEKEYS>() as u32;
    let mut state = MOUSEKEYS {
        cbSize: size,
        ..Default::default()
    };
    if !access_mouse_keys(SPI_GETMOUSEKEYS, &mut state) {
        warn!(
            "Unable to get current state of Mouse Keys: {}",
            get_last_error()
        );
        return;
    }
    let mut enabled = MOUSEKEYS {
        cbSize: size,
        dwFlags: MKF_MOUSEKEYSON | MKF_AVAILABLE,
        iMaxSpeed: 10,
        iTimeToMaxSpeed: 1000,
        ..Default::default()
    };
    if access_mouse_keys(SPI_SETMOUSEKEYS, &mut enabled) {
        *previous = Some(state);
    } else {
        warn!("Unable to enable Mouse Keys: {}", get_last_error());
    }
}

fn restore_mouse_keys() {
    let mut previous = PREVIOUS_MOUSE_KEYS.lock().unwrap();
    if let Some(state) = previous.as_mut() {
        if access_mouse_keys(SPI_SETMOUSEKEYS, state) {
            *previous = None;
        } else {
            warn!(
                "Unable to restore original state of Mouse Keys: {}",
                get_last_error()
            );
        }
    }
}

/// The first stream starts
pub fn start() {
    let _ = unsafe { DwmEnableMMCSS(true) };
    SCHEDULING.lock().unwrap().acquire();
    dhhost::start_watchdog();
    // They may have been changed since we started
    nvprefs::rust_nvprefs_apply();
    *WLAN_STREAMING.lock().unwrap() = WlanStreaming::start();
    enable_mouse_keys();
}

/// The last stream ended
pub fn stop() {
    // The app of a client that disconnected without /cancel can be resumed. Without our pings the
    // display helper would revert its display.
    if process::get_app_id() > 0 {
        debug!(
            "Display helper: keeping watchdog alive while session is paused (awaiting /resume)."
        );
    } else {
        dhhost::stop_watchdog(false);
    }
    SCHEDULING.lock().unwrap().release();
    let _ = unsafe { DwmEnableMMCSS(false) };
    *WLAN_STREAMING.lock().unwrap() = None;
    restore_mouse_keys();
}
