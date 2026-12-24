use std::io::{Write, stdout};
use std::path::Path;
use std::thread;
use std::time::Duration;

use log::{error, info, warn};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SUCCESS,
    WIN32_ERROR,
};
use windows::Win32::NetworkManagement::IpHelper::{
    GetTcpTable, MIB_TCP_STATE_LISTEN, MIB_TCPROW_LH, MIB_TCPTABLE,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, COINIT_SPEED_OVER_MEMORY, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_HANDLE,
    SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START,
    SERVICE_START_PENDING, SERVICE_STATUS, StartServiceW,
};
use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};
use windows::Win32::UI::Shell::{
    SEE_MASK_NO_CONSOLE, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    SetCurrentProcessExplicitAppUserModelID, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_NORMAL;
use windows::core::{HSTRING, PCWSTR, w};

use crate::network::{self, WEB_UI_PORT, map_port};
use crate::shutdown::{self, log_fatal};
use crate::{audio, build_info, launcher, settings, tray, win_capture};

/// Avoid searching the PATH in case a user has configured their system insecurely
/// by placing a user-writable directory in the system-wide PATH variable.
pub fn restrict_dll_search() {
    let _ = unsafe {
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)
    };
}

/// Leaves time to read it in the console
pub fn warn_about_manual_launch() {
    log_fatal(
        "To relaunch Sunshine successfully, use the shortcut in the Start Menu. Do not run Sunshine.exe manually.",
    );
    thread::sleep(Duration::from_secs(10));
}

pub fn set_app_user_model_id() {
    let id = HSTRING::from(build_info::APP_USER_MODEL_ID);
    if unsafe { SetCurrentProcessExplicitAppUserModelID(&id) }.is_err() {
        warn!(
            "Failed to set explicit AppUserModelID; Windows may reuse legacy notification branding"
        );
    }
}

pub fn is_gamestream_enabled() -> bool {
    let mut enabled = 0u32;
    let mut size = size_of_val(&enabled) as u32;
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\NVIDIA Corporation\\NvStream"),
            w!("EnableStreaming"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut enabled).cast()),
            Some(&mut size),
        )
    };
    result == ERROR_SUCCESS && enabled != 0
}

extern "C" fn handle_signal(signal: i32) {
    shutdown::start_teardown();
    info!(
        "{} handler called",
        if signal == libc::SIGINT {
            "Interrupt"
        } else {
            "Terminate"
        }
    );
    shutdown::request();
    if settings::get().sunshine.system_tray {
        tray::stop();
    }
}

/// The C runtime calls it for Ctrl+C on a thread of its own
pub fn handle_signals() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        unsafe { libc::signal(signal, handle_signal as *const () as libc::sighandler_t) };
    }
}

pub struct Platform(());

impl Platform {
    pub fn start() -> Option<Self> {
        if !win_capture::compile_shaders(&Path::new(build_info::ASSETS).join("shaders/directx")) {
            return None;
        }
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED | COINIT_SPEED_OVER_MEMORY) };
        audio::recover();
        Some(Self(()))
    }
}

impl Drop for Platform {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct Service {
    manager: SC_HANDLE,
    service: SC_HANDLE,
}

impl Service {
    fn open(access: u32) -> Option<Self> {
        let manager = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
            .inspect_err(|e| error!("OpenSCManager() failed: {e}"))
            .ok()?;
        match unsafe { OpenServiceW(manager, w!("SunshineService"), access) } {
            Ok(service) => Some(Self { manager, service }),
            Err(e) => {
                error!("OpenService() failed: {e}");
                let _ = unsafe { CloseServiceHandle(manager) };
                None
            }
        }
    }

    fn get_status(&self) -> Option<SERVICE_STATUS> {
        let mut status = SERVICE_STATUS::default();
        unsafe { QueryServiceStatus(self.service, &mut status) }
            .inspect_err(|e| error!("QueryServiceStatus() failed: {e}"))
            .ok()
            .map(|()| status)
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        for handle in [self.service, self.manager] {
            let _ = unsafe { CloseServiceHandle(handle) };
        }
    }
}

fn print(text: &str) {
    print!("{text}");
    let _ = stdout().flush();
}

pub fn start_service() {
    let service = Service::open(SERVICE_QUERY_STATUS | SERVICE_START);
    print("Starting Sunshine...");
    let Some(service) = service else {
        return;
    };
    if let Err(e) = unsafe { StartServiceW(service.service, None) }
        && e.code() != ERROR_SERVICE_ALREADY_RUNNING.to_hresult()
    {
        error!("StartService() failed: {e}");
        return;
    }
    let status = loop {
        thread::sleep(Duration::from_secs(1));
        print(".");
        let Some(status) = service.get_status() else {
            return;
        };
        if status.dwCurrentState != SERVICE_START_PENDING {
            break status;
        }
    };
    if status.dwCurrentState == SERVICE_RUNNING {
        println!();
    } else {
        error!("Sunshine failed to start: {}", status.dwWin32ExitCode);
    }
}

fn is_listening(port: u16) -> Result<bool, WIN32_ERROR> {
    let mut size = 0;
    let mut buffer: Vec<u32> = Vec::new();
    loop {
        let table = buffer.as_mut_ptr().cast::<MIB_TCPTABLE>();
        let table = (!buffer.is_empty()).then_some(table);
        match WIN32_ERROR(unsafe { GetTcpTable(table, &mut size, false) }) {
            ERROR_SUCCESS => break,
            ERROR_INSUFFICIENT_BUFFER => buffer.resize((size as usize).div_ceil(4), 0),
            error => return Err(error),
        }
    }
    let table = buffer.as_ptr().cast::<MIB_TCPTABLE>();
    let rows: &[MIB_TCPROW_LH] = unsafe {
        std::slice::from_raw_parts((&raw const (*table).table).cast(), buffer[0] as usize)
    };
    Ok(rows.iter().any(|row| {
        row.dwLocalPort == u32::from(port.to_be())
            && unsafe { row.Anonymous.State } == MIB_TCP_STATE_LISTEN
    }))
}

fn wait_for_ui() {
    print("Waiting for configuration API to be ready...");
    for _ in 0..30 {
        match is_listening(map_port(WEB_UI_PORT)) {
            Ok(true) => {
                println!();
                return;
            }
            Ok(false) => {}
            Err(e) => {
                error!("Failed to query TCP table: {}", e.0);
                return;
            }
        }
        thread::sleep(Duration::from_secs(1));
        print(".");
    }
    println!("timed out");
}

/// Opens the web UI, after starting the service if it doesn't run
pub fn open_ui() {
    let status = Service::open(SERVICE_QUERY_STATUS).and_then(|service| service.get_status());
    if status.is_none_or(|status| status.dwCurrentState != SERVICE_RUNNING) {
        let executable = HSTRING::from(std::env::current_exe().unwrap_or_default().as_path());
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOASYNC | SEE_MASK_NO_CONSOLE | SEE_MASK_NOCLOSEPROCESS,
            lpVerb: w!("runas"),
            lpFile: PCWSTR(executable.as_ptr()),
            lpParameters: w!("--shortcut-admin"),
            nShow: SW_NORMAL.0,
            ..Default::default()
        };
        if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
            error!("Failed executing shell command: {e}");
            return;
        }
        unsafe {
            WaitForSingleObject(info.hProcess, INFINITE);
            let _ = CloseHandle(info.hProcess);
        }
        wait_for_ui();
    }
    launcher::open_url(&network::get_web_ui_url(""));
}
