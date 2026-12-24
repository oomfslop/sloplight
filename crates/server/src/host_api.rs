//! The host's state and its maintenance behind the web UI

use serde_json::{Value, json};

#[cfg(windows)]
pub use platform::*;

use crate::rtsp::launches;
use crate::webui::platform;
use crate::{monitor, process};

pub fn close_app(_: &[u8]) -> Result<Value, String> {
    process::terminate(false, false, false, false);
    Ok(json!({ "status": true }))
}

/// Status polling mustn't clean up sessions: that can join capture threads or end an exited app,
/// blocking every request while a stream's teardown waits. The RTSP and control loops do it.
pub fn get_session_status(_: &[u8]) -> Result<Value, String> {
    let active = launches::count_sessions();
    let app_running = process::get_app_id() > 0;
    let app_name = if app_running {
        process::get_last_app_name()
    } else {
        String::new()
    };
    Ok(json!({
        "activeSessions": active,
        "appRunning": app_running,
        "appName": app_name,
        "paused": app_running && active == 0,
        "lastEncoderProbeFailed": (platform().has_encoder_probe_failed)(),
        "status": true,
    }))
}

pub fn list_display_devices(input: &[u8]) -> Result<Value, String> {
    let query: Value = serde_json::from_slice(input).map_err(|e| e.to_string())?;
    let is_one_of = |value: &Value, accepted: &[&str]| {
        let value = value.as_str().unwrap_or_default();
        accepted
            .iter()
            .any(|accepted| value.eq_ignore_ascii_case(accepted))
    };
    let full = match query.get("detail") {
        Some(detail) => is_one_of(detail, &["full"]),
        None => is_one_of(&query["full"], &["1", "true", "yes"]),
    };
    Ok(monitor::describe_devices(full))
}

pub fn reset_display_persistence(_: &[u8]) -> Result<Value, String> {
    #[cfg(windows)]
    if !crate::dhhost::is_maintenance_available() {
        return Ok(refuse_maintenance());
    }
    #[cfg(windows)]
    let reset = crate::dhhost::reset_persistence();
    #[cfg(target_os = "linux")]
    let reset = crate::linux_display::reset_persistence();
    #[cfg(not(any(windows, target_os = "linux")))]
    let reset = false;
    Ok(json!({ "status": reset }))
}

pub fn terminate_virtual_display() -> Value {
    #[cfg(windows)]
    let (removed, mut output) = {
        let result = crate::dhhost::terminate_all("maintenance_api");
        let output = json!({
            "driver_watchdog_stopped": true,
            "recovery_disengaged": true,
            "restore_dispatched": result.helper_revert_dispatched,
            "database_restore_applied": result.database_restore_applied,
            "physical_display_recovered": result.physical_display_recovered,
            "watchdogs_stopped": true,
        });
        (result.virtual_displays_removed, output)
    };
    #[cfg(target_os = "linux")]
    let (removed, mut output) = {
        let result = crate::linux_display::terminate_all();
        let output = json!({
            "topology_restored": result.topology_restored,
            "physical_display_recovered": result.physical_display_recovered,
        });
        (result.virtual_displays_removed, output)
    };
    #[cfg(not(any(windows, target_os = "linux")))]
    let (removed, mut output) = (false, json!({}));
    output["status"] = removed.into();
    output["virtual_displays_removed"] = removed.into();
    if !removed {
        output["error"] = "One or more managed virtual displays could not be removed.".into();
    }
    output
}

#[cfg(windows)]
fn refuse_maintenance() -> Value {
    json!({
        "status": false,
        "error": "Display maintenance requires display automation or an active virtual display.",
    })
}

#[cfg(windows)]
mod platform {
    use std::path::{Path, PathBuf};

    use serde_json::{Map, Value, json};
    use windows::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_DATA,
        ERROR_PATH_NOT_FOUND, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SUCCESS, ERROR_WRITE_FAULT,
        MAX_PATH, WIN32_ERROR,
    };
    use windows::Win32::Storage::FileSystem::{GetLogicalDrives, GetTempPathW};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::System::Services::{
        ChangeServiceConfigW, CloseServiceHandle, ENUM_SERVICE_TYPE, OpenSCManagerW, OpenServiceW,
        QUERY_SERVICE_CONFIGW, QueryServiceConfigW, SC_HANDLE, SC_MANAGER_CONNECT,
        SERVICE_AUTO_START, SERVICE_CHANGE_CONFIG, SERVICE_DEMAND_START, SERVICE_DISABLED,
        SERVICE_ERROR, SERVICE_NO_CHANGE, SERVICE_QUERY_CONFIG, SERVICE_START_TYPE,
    };
    use windows::Win32::System::SystemInformation::{GetSystemDirectoryW, GetSystemWindowsDirectoryW};
    use windows::Win32::System::TaskScheduler::{ITaskService, TaskScheduler};
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Shell::{
        CSIDL_APPDATA, CSIDL_COMMON_APPDATA, CSIDL_LOCAL_APPDATA, FOLDERID_LocalAppData,
        FOLDERID_RoamingAppData, KNOWN_FOLDER_FLAG, SHGFP_TYPE_CURRENT, SHGetFolderPathW,
        SHGetKnownFolderPath,
    };
    use windows::core::{BSTR, HRESULT, PCWSTR, w};

    use super::refuse_maintenance;
    use crate::apps::parse_int_prefix;
    use crate::webui::platform;
    use crate::{dhhost, launcher, rtss, settings, spawn, win};

    fn from_wide(text: &[u16]) -> String {
        let length = text.iter().position(|&c| c == 0).unwrap_or(text.len());
        String::from_utf16_lossy(&text[..length])
    }

    /// {user_roaming, user_local}: the active user's app data, {appdata, local_appdata,
    /// common_appdata}: this process's, {temp, system, windows}: its directories, and drives
    pub fn get_folders() -> Value {
        let mut folders = Map::new();
        let token = win::get_user_token(false);
        for (id, key) in [
            (&FOLDERID_RoamingAppData, "user_roaming"),
            (&FOLDERID_LocalAppData, "user_local"),
        ] {
            let token = token.as_ref().map(win::borrow);
            if let Ok(path) = unsafe { SHGetKnownFolderPath(id, KNOWN_FOLDER_FLAG(0), token) } {
                folders.insert(
                    key.into(),
                    String::from_utf16_lossy(unsafe { path.as_wide() }).into(),
                );
                unsafe { CoTaskMemFree(Some(path.0.cast())) };
            }
        }
        for (csidl, key) in [
            (CSIDL_APPDATA, "appdata"),
            (CSIDL_LOCAL_APPDATA, "local_appdata"),
            (CSIDL_COMMON_APPDATA, "common_appdata"),
        ] {
            let mut path = [0u16; MAX_PATH as usize];
            if unsafe {
                SHGetFolderPathW(None, csidl as i32, None, SHGFP_TYPE_CURRENT.0 as u32, &mut path)
            }
            .is_ok()
            {
                folders.insert(key.into(), from_wide(&path).into());
            }
        }
        let read: [(unsafe fn(Option<&mut [u16]>) -> u32, &str); 3] = [
            (GetTempPathW, "temp"),
            (GetSystemDirectoryW, "system"),
            (GetSystemWindowsDirectoryW, "windows"),
        ];
        for (get, key) in read {
            let mut path = [0u16; MAX_PATH as usize];
            let length = unsafe { get(Some(&mut path)) };
            if length > 0 && length < MAX_PATH {
                folders.insert(key.into(), from_wide(&path).into());
            }
        }
        let mask = unsafe { GetLogicalDrives() };
        let drives: Vec<String> = ('A'..='Z')
            .enumerate()
            .filter(|(index, _)| mask & (1 << index) != 0)
            .map(|(_, letter)| format!("{letter}:\\"))
            .collect();
        folders.insert("drives".into(), drives.into());
        folders.into()
    }

    pub fn export_golden(_: &[u8]) -> Result<Value, String> {
        if !dhhost::is_maintenance_available() {
            return Ok(refuse_maintenance());
        }
        Ok(json!({ "status": dhhost::export_golden() }))
    }

    /// The state of the logon task that restores the displays, left as the user set it
    pub fn get_restore_task_state() -> &'static str {
        struct Com;
        impl Drop for Com {
            fn drop(&mut self) {
                unsafe { CoUninitialize() };
            }
        }
        if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
            return "unavailable";
        }
        let _com = Com;
        let empty = VARIANT::default();
        let query = || unsafe {
            let service: ITaskService =
                CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            service.Connect(&empty, &empty, &empty, &empty)?;
            service.GetFolder(&BSTR::from("\\"))
        };
        let Ok(folder) = query() else {
            return "unavailable";
        };
        match unsafe { folder.GetTask(&BSTR::from("VibeshineDisplayRestore")) } {
            Ok(task) => match unsafe { task.Enabled() } {
                Ok(enabled) if enabled.as_bool() => "enabled",
                Ok(_) => "disabled",
                Err(_) => "unavailable",
            },
            Err(e)
                if [ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND]
                    .map(HRESULT::from)
                    .contains(&e.code()) =>
            {
                "missing"
            }
            Err(_) => "unavailable",
        }
    }

    pub fn get_edid_refresh(input: &[u8]) -> Result<Value, String> {
        let query: Value = serde_json::from_slice(input).map_err(|e| e.to_string())?;
        let whitespace = |c: char| matches!(c, ' ' | '\t'..='\r');
        let hint = ["device_id", "device", "id", "display"]
            .iter()
            .filter_map(|key| query[*key].as_str())
            .map(|hint| hint.trim_matches(whitespace))
            .find(|hint| !hint.is_empty())
            .ok_or("device_id query parameter is required")?;
        let mut targets: Vec<i32> = query["targets"]
            .as_str()
            .unwrap_or_default()
            .split(',')
            .filter_map(parse_int_prefix)
            .filter(|hz| *hz > 0)
            .collect();
        if targets.is_empty() {
            targets = vec![120, 180, 240, 288];
        }
        Ok(dhhost::get_framegen_support(hint, &targets).unwrap_or_else(
            || json!({ "status": false, "error": "Display device not found for EDID refresh validation." }),
        ))
    }

    fn is_gamepad_driver_missing() -> bool {
        platform()
            .is_gamepad_driver_available
            .is_none_or(|is_available| !is_available())
    }

    fn find_vigem_driver() -> Option<std::fs::Metadata> {
        let mut directory = [0u16; MAX_PATH as usize];
        let length = unsafe { GetSystemDirectoryW(Some(&mut directory)) };
        (length > 0 && length < MAX_PATH)
            .then(|| Path::new(&from_wide(&directory)).join("drivers\\ViGEmBus.sys"))
            .and_then(|path| std::fs::metadata(path).ok())
    }

    pub fn is_vigem_installed() -> bool {
        find_vigem_driver().is_some()
    }

    pub fn get_vigem_health(_: &[u8]) -> Result<Value, String> {
        let driver = find_vigem_driver();
        let mut output = json!({
            "installed": driver.is_some(),
            // ViGEmBus is only a requirement when nothing else can provide a virtual controller.
            "required": is_gamepad_driver_missing(),
        });
        if let Some(driver) = driver {
            output["version"] = driver.len().to_string().into();
        }
        Ok(output)
    }

    fn describe_vulkan_hdr_layer() -> Value {
        json!({
            "installed": platform().is_vulkan_hdr_layer_registered.is_some_and(|get| get()),
            "enabled": settings::get().video.dd.vulkan_hdr_layer,
        })
    }

    pub fn get_vulkan_hdr_layer(_: &[u8]) -> Result<Value, String> {
        Ok(describe_vulkan_hdr_layer())
    }

    pub fn register_vulkan_hdr_layer(_: &[u8]) -> Result<Value, String> {
        let registered = platform()
            .set_vulkan_hdr_layer
            .is_some_and(|set| unsafe { set(true) });
        let mut output = describe_vulkan_hdr_layer();
        output["status"] = registered.into();
        Ok(output)
    }

    pub fn get_vigembus(_: &[u8]) -> Result<Value, String> {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let driver = PathBuf::from(root).join("System32\\drivers\\ViGEmBus.sys");
        let version = driver
            .exists()
            .then(|| rtss::get_file_version(&driver))
            .flatten();
        let compatible = version.as_ref().is_some_and(|version| {
            let mut parts = version.split('.').filter_map(|part| part.parse::<u32>().ok());
            matches!((parts.next(), parts.next()), (Some(major), Some(minor)) if (major, minor) >= (1, 17))
        });
        Ok(json!({
            "installed": version.is_some(),
            "version": version.unwrap_or_default(),
            "version_compatible": compatible,
            "packaged_version": String::from_utf8_lossy(unsafe { platform().vigembus_version.as_bytes() }),
            // Drives whether the UI presents a missing ViGEmBus as a problem or as an
            // unused option: Vibeshine's own driver provides controllers without it.
            "required": is_gamepad_driver_missing(),
        }))
    }

    pub fn install_vigembus(_: &[u8]) -> Result<Value, String> {
        let appdata = crate::config::get_appdata();
        let scripts = Path::new(&appdata)
            .parent()
            .unwrap_or(Path::new(""))
            .join("scripts");
        let installer = scripts.join("vigembus_installer.exe");
        if !installer.exists() {
            return Ok(json!({ "status": false, "error": "ViGEmBus installer not found" }));
        }
        let command = format!("\"{}\" /quiet", installer.display());
        let directory = scripts.to_string_lossy();
        let environment = launcher::get_environment();
        let exit = spawn::spawn(&command, &directory, &environment, true, false, None, None)
            .and_then(|mut child| child.wait());
        match exit {
            Ok(0) => Ok(json!({ "status": true, "exit_code": 0 })),
            Ok(code) => Ok(json!({
                "status": false,
                "exit_code": code,
                "error": format!("Installer exited with code {code}"),
            })),
            Err(e) => Ok(json!({
                "status": false,
                "error": format!("Failed to start installer: {}", launcher::describe_error(&e)),
            })),
        }
    }

    struct Startup {
        status: bool,
        installed: bool,
        can_change: bool,
        start_type: SERVICE_START_TYPE,
        error: WIN32_ERROR,
    }

    impl Startup {
        fn describe(&self) -> Value {
            let start_type = match self.start_type {
                SERVICE_AUTO_START => "automatic",
                SERVICE_DEMAND_START => "manual",
                SERVICE_DISABLED => "disabled",
                _ => "unknown",
            };
            let error = match self.error {
                ERROR_SUCCESS => String::new(),
                ERROR_SERVICE_DOES_NOT_EXIST => "The Windows service is not installed. Automatic startup requires an installed service.".into(),
                ERROR_ACCESS_DENIED => "Administrator permissions are required to change Windows service startup. Run the host as its installed service or as administrator.".into(),
                WIN32_ERROR(code) => format!("Unable to read or change Windows service startup (Windows error {code})."),
            };
            json!({
                "status": self.status,
                "installed": self.installed,
                "automatic": self.start_type == SERVICE_AUTO_START,
                "start_type": start_type,
                "can_change": self.can_change,
                "error": error,
                "error_code": self.error.0,
            })
        }
    }

    struct ServiceHandle(SC_HANDLE);

    impl Drop for ServiceHandle {
        fn drop(&mut self) {
            let _ = unsafe { CloseServiceHandle(self.0) };
        }
    }

    fn get_error_code(error: windows::core::Error) -> WIN32_ERROR {
        WIN32_ERROR::from_error(&error).unwrap_or(ERROR_INVALID_DATA)
    }

    /// This API controls only our installed service, never a client-supplied name
    fn open_service(manager: &ServiceHandle, access: u32) -> Result<ServiceHandle, WIN32_ERROR> {
        unsafe { OpenServiceW(manager.0, w!("SunshineService"), access) }
            .map(ServiceHandle)
            .map_err(get_error_code)
    }

    fn read_start_type(service: &ServiceHandle) -> Result<SERVICE_START_TYPE, WIN32_ERROR> {
        let mut size = 0;
        if let Err(e) = unsafe { QueryServiceConfigW(service.0, None, 0, &mut size) } {
            let error = get_error_code(e);
            if error != ERROR_INSUFFICIENT_BUFFER {
                return Err(error);
            }
        }
        if (size as usize) < size_of::<QUERY_SERVICE_CONFIGW>() {
            return Err(ERROR_INVALID_DATA);
        }
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let config = buffer.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
        unsafe { QueryServiceConfigW(service.0, Some(config), size, &mut size) }
            .map_err(get_error_code)?;
        Ok(unsafe { &*config }.dwStartType)
    }

    /// Reads the service's startup, and changes it when asked to. Manual startup keeps the app
    /// launchable: only future startup changes, never the running service, its account or
    /// whether it's enabled.
    fn update_service_startup(automatic: Option<bool>) -> Startup {
        let mut startup = Startup {
            status: false,
            installed: false,
            can_change: false,
            start_type: SERVICE_START_TYPE(SERVICE_NO_CHANGE),
            error: ERROR_SUCCESS,
        };
        let result = (|| {
            let manager = unsafe {
                OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
            }
            .map(ServiceHandle)
            .map_err(get_error_code)?;
            let access = SERVICE_QUERY_CONFIG
                | if automatic.is_some() {
                    SERVICE_CHANGE_CONFIG
                } else {
                    0
                };
            let service = open_service(&manager, access)?;
            startup.installed = true;
            startup.start_type = read_start_type(&service)?;
            startup.status = true;
            let Some(automatic) = automatic else {
                open_service(&manager, SERVICE_CHANGE_CONFIG)?;
                startup.can_change = true;
                return Ok(());
            };
            startup.can_change = true;
            let desired = if automatic {
                SERVICE_AUTO_START
            } else {
                SERVICE_DEMAND_START
            };
            if startup.start_type == desired {
                return Ok(());
            }
            startup.status = false;
            unsafe {
                ChangeServiceConfigW(
                    service.0,
                    ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
                    desired,
                    SERVICE_ERROR(SERVICE_NO_CHANGE),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .map_err(get_error_code)?;
            startup.start_type = read_start_type(&service)?;
            if startup.start_type != desired {
                return Err(ERROR_WRITE_FAULT);
            }
            startup.status = true;
            Ok(())
        })();
        if let Err(error) = result {
            startup.error = error;
        }
        startup
    }

    pub fn get_service_startup(_: &[u8]) -> Result<Value, String> {
        Ok(update_service_startup(None).describe())
    }

    pub fn set_service_startup(input: &[u8]) -> Result<Value, String> {
        let body: Value = serde_json::from_slice(input).map_err(|e| e.to_string())?;
        let automatic = body["automatic"]
            .as_bool()
            .ok_or("automatic must be a boolean")?;
        Ok(update_service_startup(Some(automatic)).describe())
    }
}
