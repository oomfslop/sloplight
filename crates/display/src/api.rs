//! libdisplaydevice's WinApiLayer and win_utils: CCD queries and changes with its retries and
//! display stack recovery, device IDs, HDR, supported modes

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DICS_FLAG_GLOBAL, DIGCF_DEVICEINTERFACE, DIREG_DEV, HDEVINFO, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW,
    SetupDiGetDeviceInterfaceDetailW, SetupDiOpenDevRegKey,
};
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_GEN_FAILURE, ERROR_INSUFFICIENT_BUFFER,
    ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_ITEMS, ERROR_NOT_SUPPORTED,
    ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, GetLastError, LPARAM, LUID, RECT, WIN32_ERROR,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_MODE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ENUM_MODES_INTERLACED, DXGI_ENUM_MODES_SCALING, DXGI_ERROR_NOT_FOUND,
    IDXGIFactory1, IDXGIOutput,
};
use windows::Win32::Graphics::Gdi::{
    CDS_RESET, CDS_TEST, ChangeDisplaySettingsExA, ChangeDisplaySettingsExW, DEVMODEW,
    DISP_CHANGE_SUCCESSFUL, DISPLAYCONFIG_PATH_ACTIVE, DM_BITSPERPEL, DM_DISPLAYFREQUENCY,
    DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
    ENUM_DISPLAY_SETTINGS_MODE, EnumDisplayMonitors, EnumDisplaySettingsExW, GetMonitorInfoA, HDC,
    HMONITOR, MONITORINFO, MONITORINFOEXA,
};
use windows::Win32::System::Registry::{KEY_READ, RegCloseKey, RegQueryValueExW};
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::core::{BOOL, GUID, PCWSTR, w};

use crate::types::{DisplayMode, HdrState, Rational, Resolution};

pub type Paths = Vec<DISPLAYCONFIG_PATH_INFO>;
pub type Modes = Vec<DISPLAYCONFIG_MODE_INFO>;

pub const SDC_TOPOLOGY_INTERNAL: u32 = 0x1;
pub const SDC_TOPOLOGY_CLONE: u32 = 0x2;
pub const SDC_TOPOLOGY_EXTEND: u32 = 0x4;
pub const SDC_TOPOLOGY_EXTERNAL: u32 = 0x8;
pub const SDC_TOPOLOGY_SUPPLIED: u32 = 0x10;
pub const SDC_USE_DATABASE_CURRENT: u32 = 0xf;
pub const SDC_USE_SUPPLIED_DISPLAY_CONFIG: u32 = 0x20;
pub const SDC_VALIDATE: u32 = 0x40;
pub const SDC_APPLY: u32 = 0x80;
pub const SDC_NO_OPTIMIZATION: u32 = 0x100;
pub const SDC_SAVE_TO_DATABASE: u32 = 0x200;
pub const SDC_ALLOW_CHANGES: u32 = 0x400;
pub const SDC_ALLOW_PATH_ORDER_CHANGES: u32 = 0x2000;
pub const SDC_FORCE_MODE_ENUMERATION: u32 = 0x1000;
pub const SDC_VIRTUAL_MODE_AWARE: u32 = 0x8000;

const MONITOR_INTERFACE: GUID = GUID::from_u128(0xe6f07b5f_ee97_4a90_b076_33f57bf4eaa7);

thread_local! {
    static SKIP_RECOVERY: Cell<bool> = const { Cell::new(false) };
    static OBSERVER: RefCell<Option<Observation>> = const { RefCell::new(None) };
}

/// Disables the query sleeps and display stack recovery of this thread until dropped
pub struct SkipRecovery(bool);

pub fn skip_recovery() -> SkipRecovery {
    SkipRecovery(SKIP_RECOVERY.replace(true))
}

impl Drop for SkipRecovery {
    fn drop(&mut self) {
        SKIP_RECOVERY.set(self.0);
    }
}

fn recovery_skipped() -> bool {
    SKIP_RECOVERY.get()
}

type PathKey = (i32, u32, u32, i32, u32, u32);

#[derive(Default)]
struct PathObservation {
    monitor_path: String,
    device_id: String,
    monitor_path_observed: bool,
    device_id_observed: bool,
    display_name_observed: bool,
}

/// What an enumeration saw, to tell a failed or partial observation from an empty one
#[derive(Default)]
struct Observation {
    query_available: bool,
    query_has_available_paths: bool,
    incomplete: bool,
    paths: BTreeMap<PathKey, PathObservation>,
    available: Vec<DISPLAYCONFIG_PATH_INFO>,
}

fn path_key(path: &DISPLAYCONFIG_PATH_INFO) -> PathKey {
    (
        path.sourceInfo.adapterId.HighPart,
        path.sourceInfo.adapterId.LowPart,
        path.sourceInfo.id,
        path.targetInfo.adapterId.HighPart,
        path.targetInfo.adapterId.LowPart,
        path.targetInfo.id,
    )
}

fn observe(f: impl FnOnce(&mut Observation)) {
    OBSERVER.with_borrow_mut(|observation| {
        if let Some(observation) = observation {
            f(observation);
        }
    });
}

/// Runs `enumerate` and reports whether every available path mapped to an enumerated device
pub fn observe_enumeration<T>(
    enumerate: impl FnOnce() -> T,
    ids: impl Fn(&T) -> Vec<String>,
) -> Option<T> {
    OBSERVER.set(Some(Observation::default()));
    let result = enumerate();
    let mut observation = OBSERVER.take().unwrap_or_default();
    let enumerated = ids(&result);
    for path in &observation.available {
        let Some(seen) = observation.paths.get(&path_key(path)) else {
            observation.incomplete = true;
            continue;
        };
        if !(seen.monitor_path_observed && seen.device_id_observed && seen.display_name_observed) {
            observation.incomplete = true;
            continue;
        }
        let id = seen.device_id.clone();
        let monitor_path = seen.monitor_path.clone();
        if id.is_empty() || !enumerated.iter().any(|e| e.eq_ignore_ascii_case(&id)) {
            observation.incomplete = true;
        }
        let after = to_utf8(&get_monitor_device_path_wide(path));
        observation.incomplete |= after.is_empty() || after != monitor_path;
    }
    (observation.query_available
        && !observation.incomplete
        && !(observation.query_has_available_paths && enumerated.is_empty()))
    .then_some(result)
}

/// Runs `enumerate`, none if its last display config query failed
pub fn observe_query<T>(enumerate: impl FnOnce() -> T) -> Option<T> {
    OBSERVER.set(Some(Observation::default()));
    let result = enumerate();
    OBSERVER
        .take()
        .is_some_and(|observation| observation.query_available)
        .then_some(result)
}

pub fn error_string(code: i32) -> String {
    let name = match WIN32_ERROR(code as u32) {
        ERROR_INVALID_PARAMETER => "ERROR_INVALID_PARAMETER".to_owned(),
        ERROR_NOT_SUPPORTED => "ERROR_NOT_SUPPORTED".to_owned(),
        ERROR_ACCESS_DENIED => "ERROR_ACCESS_DENIED".to_owned(),
        ERROR_INSUFFICIENT_BUFFER => "ERROR_INSUFFICIENT_BUFFER".to_owned(),
        ERROR_GEN_FAILURE => "ERROR_GEN_FAILURE".to_owned(),
        ERROR_SUCCESS => "ERROR_SUCCESS".to_owned(),
        _ => code.to_string(),
    };
    let message = windows::core::HRESULT::from_win32(code as u32).message();
    format!("[code: {name}, message: {}]", message.trim_end_matches('.'))
}

pub fn to_utf8(wide: &[u16]) -> String {
    let wide = &wide[..wide.iter().position(|&c| c == 0).unwrap_or(wide.len())];
    String::from_utf16(wide).unwrap_or_else(|_| {
        error!("failed to convert string to UTF-8.");
        String::new()
    })
}

pub fn to_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

pub fn is_available(path: &DISPLAYCONFIG_PATH_INFO) -> bool {
    path.targetInfo.targetAvailable.as_bool()
}

pub fn is_active(path: &DISPLAYCONFIG_PATH_INFO) -> bool {
    path.flags & DISPLAYCONFIG_PATH_ACTIVE != 0
}

pub fn set_active(path: &mut DISPLAYCONFIG_PATH_INFO, active: bool) {
    if active {
        path.flags |= DISPLAYCONFIG_PATH_ACTIVE;
    } else {
        path.flags &= !DISPLAYCONFIG_PATH_ACTIVE;
    }
}

pub fn is_primary(mode: &DISPLAYCONFIG_SOURCE_MODE) -> bool {
    mode.position.x == 0 && mode.position.y == 0
}

// The virtual-mode-aware index unions are used even without DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE,
// as long as QDC_VIRTUAL_MODE_AWARE was used to query
fn source_bits(path: &DISPLAYCONFIG_PATH_INFO) -> u32 {
    unsafe { path.sourceInfo.Anonymous.modeInfoIdx }
}

fn target_bits(path: &DISPLAYCONFIG_PATH_INFO) -> u32 {
    unsafe { path.targetInfo.Anonymous.modeInfoIdx }
}

pub fn get_source_index(
    path: &DISPLAYCONFIG_PATH_INFO,
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> Option<usize> {
    let index = (source_bits(path) >> 16) as usize;
    if index == 0xffff {
        return None;
    }
    if index >= modes.len() {
        error!("Source index {index} is out of range {}", modes.len());
        return None;
    }
    Some(index)
}

pub fn set_source_index(path: &mut DISPLAYCONFIG_PATH_INFO, index: Option<u32>) {
    let bits = source_bits(path);
    path.sourceInfo.Anonymous.modeInfoIdx = (bits & 0xffff) | (index.unwrap_or(0xffff) << 16);
}

pub fn set_clone_group_id(path: &mut DISPLAYCONFIG_PATH_INFO, id: Option<u32>) {
    let bits = source_bits(path);
    path.sourceInfo.Anonymous.modeInfoIdx = (bits & 0xffff_0000) | (id.unwrap_or(0xffff) & 0xffff);
}

pub fn set_target_index(path: &mut DISPLAYCONFIG_PATH_INFO, index: Option<u32>) {
    let bits = target_bits(path);
    path.targetInfo.Anonymous.modeInfoIdx = (bits & 0xffff) | (index.unwrap_or(0xffff) << 16);
}

pub fn set_desktop_index(path: &mut DISPLAYCONFIG_PATH_INFO, index: Option<u32>) {
    let bits = target_bits(path);
    path.targetInfo.Anonymous.modeInfoIdx =
        (bits & 0xffff_0000) | (index.unwrap_or(0xffff) & 0xffff);
}

pub fn get_source_mode(
    index: Option<usize>,
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> Option<DISPLAYCONFIG_SOURCE_MODE> {
    let index = index?;
    let Some(mode) = modes.get(index) else {
        error!("Source index {index} is out of range {}", modes.len());
        return None;
    };
    if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
        error!("Mode at index {index} is not source mode!");
        return None;
    }
    Some(unsafe { mode.Anonymous.sourceMode })
}

pub fn source_mode_mut(
    index: usize,
    modes: &mut [DISPLAYCONFIG_MODE_INFO],
) -> &mut DISPLAYCONFIG_SOURCE_MODE {
    unsafe { &mut modes[index].Anonymous.sourceMode }
}

/// Like GetDisplayConfigBufferSizes and QueryDisplayConfig with the virtual mode aware flag, falling
/// back to the compatible query, and retrying while the topology changes
pub fn query_display_config(all: bool) -> Option<(Paths, Modes)> {
    let result = query_display_config_once(all);
    note_query(result.as_ref());
    result
}

fn query_display_config_once(all: bool) -> Option<(Paths, Modes)> {
    let skipped = recovery_skipped();
    let cooldown = || {
        if !skipped {
            sleep(Duration::from_millis(250));
        }
    };
    for virtual_aware in [true, false] {
        let mut flags = if all {
            QDC_ALL_PATHS
        } else {
            QDC_ONLY_ACTIVE_PATHS
        };
        if virtual_aware {
            flags |= QDC_VIRTUAL_MODE_AWARE;
        }
        let (mut path_count, mut mode_count) = (0, 0);
        let result =
            unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) };
        if result != ERROR_SUCCESS {
            if virtual_aware && matches!(result, ERROR_NOT_SUPPORTED | ERROR_INVALID_PARAMETER) {
                debug!(
                    "{} getting buffer sizes with QDC_VIRTUAL_MODE_AWARE; retrying without it.",
                    error_string(result.0 as i32)
                );
                continue;
            }
            error!(
                "{} failed 'to get display buffer size's!",
                error_string(result.0 as i32)
            );
            cooldown();
            continue;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        let max_tries = if skipped { 3 } else { 9 };
        let (mut failures, mut last_error) = (0, 0);
        let flush = |failures: &mut i32, last_error: i32| {
            if *failures > 0 {
                error!(
                    "{} failed to query display paths and modes ({} attempt{}).",
                    error_string(last_error),
                    failures,
                    if *failures == 1 { "" } else { "s" }
                );
                *failures = 0;
            }
        };
        for tries in 0..max_tries {
            let (mut pc, mut mc) = (paths.len() as u32, modes.len() as u32);
            let result = unsafe {
                QueryDisplayConfig(
                    flags,
                    &mut pc,
                    paths.as_mut_ptr(),
                    &mut mc,
                    modes.as_mut_ptr(),
                    None,
                )
            };
            if result == ERROR_SUCCESS {
                flush(&mut failures, last_error);
                paths.truncate(pc as usize);
                modes.truncate(mc as usize);
                return Some((paths, modes));
            }
            if result == ERROR_INSUFFICIENT_BUFFER {
                let mut grew = false;
                if pc as usize > paths.len() {
                    paths.resize(pc as usize, Default::default());
                    grew = true;
                }
                if mc as usize > modes.len() {
                    modes.resize(mc as usize, Default::default());
                    grew = true;
                }
                if !grew {
                    if unsafe {
                        GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count)
                    } != ERROR_SUCCESS
                    {
                        break;
                    }
                    if path_count as usize > paths.len() {
                        paths.resize(path_count as usize, Default::default());
                    }
                    if mode_count as usize > modes.len() {
                        modes.resize(mode_count as usize, Default::default());
                    }
                }
                if !skipped {
                    sleep(Duration::from_millis((25u64 << tries).min(500)));
                }
                continue;
            }
            last_error = result.0 as i32;
            failures += 1;
            cooldown();
            if virtual_aware && matches!(result, ERROR_NOT_SUPPORTED | ERROR_INVALID_PARAMETER) {
                debug!(
                    "{} querying with QDC_VIRTUAL_MODE_AWARE; retrying without it.",
                    error_string(result.0 as i32)
                );
                break;
            }
        }
        flush(&mut failures, last_error);
        if virtual_aware {
            continue;
        }
        error!("Giving up after retries while querying display config.");
        return None;
    }
    None
}

fn get_target_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<DISPLAYCONFIG_TARGET_DEVICE_NAME> {
    let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
    name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
    name.header.size = size_of_val(&name) as u32;
    name.header.adapterId = path.targetInfo.adapterId;
    name.header.id = path.targetInfo.id;
    let result = unsafe { DisplayConfigGetDeviceInfo(&mut name.header) };
    if result != 0 {
        error!("{} failed to get target device name!", error_string(result));
        return None;
    }
    Some(name)
}

fn get_monitor_device_path_wide(path: &DISPLAYCONFIG_PATH_INFO) -> Vec<u16> {
    get_target_name(path).map_or_else(Vec::new, |name| {
        let wide = name.monitorDevicePath;
        wide[..wide.iter().position(|&c| c == 0).unwrap_or(wide.len())].to_vec()
    })
}

pub fn get_monitor_device_path(path: &DISPLAYCONFIG_PATH_INFO) -> String {
    let value = to_utf8(&get_monitor_device_path_wide(path));
    if is_available(path) {
        observe(
            |observation| match observation.paths.get_mut(&path_key(path)) {
                Some(seen) => {
                    seen.monitor_path_observed = true;
                    seen.monitor_path.clone_from(&value);
                    observation.incomplete |= value.is_empty();
                }
                None => observation.incomplete = true,
            },
        );
    }
    value
}

pub fn get_friendly_name(path: &DISPLAYCONFIG_PATH_INFO) -> String {
    get_target_name(path)
        .filter(|name| unsafe { name.flags.Anonymous.value } & 1 != 0)
        .map(|name| to_utf8(&name.monitorFriendlyDeviceName))
        .unwrap_or_default()
}

pub fn get_display_name(path: &DISPLAYCONFIG_PATH_INFO) -> String {
    let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
    name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
    name.header.size = size_of_val(&name) as u32;
    name.header.adapterId = path.sourceInfo.adapterId;
    name.header.id = path.sourceInfo.id;
    let result = unsafe { DisplayConfigGetDeviceInfo(&mut name.header) };
    let value = if result == 0 {
        to_utf8(&name.viewGdiDeviceName)
    } else {
        error!("{} failed to get display name!", error_string(result));
        String::new()
    };
    if is_available(path) {
        observe(
            |observation| match observation.paths.get_mut(&path_key(path)) {
                Some(seen) => {
                    seen.display_name_observed = true;
                    observation.incomplete |= value.is_empty();
                }
                None => observation.incomplete = true,
            },
        );
    }
    value
}

struct DevInfo(HDEVINFO);

impl Drop for DevInfo {
    fn drop(&mut self) {
        if unsafe { SetupDiDestroyDeviceInfoList(self.0) }.is_err() {
            error!("\"SetupDiDestroyDeviceInfoList\" failed.");
        }
    }
}

fn read_edid(info: &DevInfo, data: &SP_DEVINFO_DATA) -> Vec<u8> {
    let Ok(key) = (unsafe {
        SetupDiOpenDevRegKey(info.0, data, DICS_FLAG_GLOBAL.0, 0, DIREG_DEV, KEY_READ.0)
    }) else {
        warn!("\"SetupDiOpenDevRegKey\" failed; proceeding without EDID.");
        return Vec::new();
    };
    let mut size = 0;
    let mut edid = Vec::new();
    let status = unsafe { RegQueryValueExW(key, w!("EDID"), None, None, None, Some(&mut size)) };
    if status == ERROR_SUCCESS && size != 0 {
        edid.resize(size as usize, 0);
        let status = unsafe {
            RegQueryValueExW(
                key,
                w!("EDID"),
                None,
                None,
                Some(edid.as_mut_ptr()),
                Some(&mut size),
            )
        };
        if status != ERROR_SUCCESS {
            if !matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
                warn!(
                    "{} \"RegQueryValueExW\" failed when getting data; proceeding without EDID.",
                    error_string(status.0 as i32)
                );
            }
            edid.clear();
        }
    } else if status != ERROR_SUCCESS
        && !matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND)
    {
        warn!(
            "{} \"RegQueryValueExW\" failed when getting size; proceeding without EDID.",
            error_string(status.0 as i32)
        );
    }
    let _ = unsafe { RegCloseKey(key) };
    edid
}

/// The monitor's instance ID including its terminating NULs, and its EDID (empty when it has none)
fn get_instance_id_and_edid(device_path: &[u16]) -> Option<(Vec<u16>, Vec<u8>)> {
    let Ok(handle) = (unsafe {
        SetupDiGetClassDevsW(
            Some(&MONITOR_INTERFACE),
            PCWSTR::null(),
            None,
            DIGCF_DEVICEINTERFACE,
        )
    }) else {
        warn!("\"SetupDiGetClassDevsW\" failed.");
        return None;
    };
    let info = DevInfo(handle);
    let lower = |c: u16| u8::try_from(c).map_or(c, |c| u16::from(c.to_ascii_lowercase()));
    for index in 0.. {
        let mut interface = SP_DEVICE_INTERFACE_DATA {
            cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        if unsafe {
            SetupDiEnumDeviceInterfaces(info.0, None, &MONITOR_INTERFACE, index, &mut interface)
        }
        .is_err()
        {
            if unsafe { GetLastError() } == ERROR_NO_MORE_ITEMS {
                break;
            }
            warn!("\"SetupDiEnumDeviceInterfaces\" failed.");
            continue;
        }
        let mut size = 0;
        let _ = unsafe {
            SetupDiGetDeviceInterfaceDetailW(info.0, &interface, None, 0, Some(&mut size), None)
        };
        if size == 0 {
            warn!("\"SetupDiGetDeviceInterfaceDetailW\" failed while getting size.");
            continue;
        }
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let detail = buffer
            .as_mut_ptr()
            .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        unsafe { (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32 };
        let mut data = SP_DEVINFO_DATA {
            cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        if unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                info.0,
                &interface,
                Some(detail),
                size,
                None,
                Some(&mut data),
            )
        }
        .is_err()
        {
            warn!("\"SetupDiGetDeviceInterfaceDetailW\" failed.");
            continue;
        }
        let interface_path = PCWSTR(unsafe { &raw const (*detail).DevicePath }.cast());
        let interface_path = unsafe { interface_path.as_wide() };
        if interface_path.is_empty()
            || interface_path.len() != device_path.len()
            || !interface_path
                .iter()
                .zip(device_path)
                .all(|(&a, &b)| lower(a) == lower(b))
        {
            continue;
        }
        let mut required = 0;
        let _ = unsafe { SetupDiGetDeviceInstanceIdW(info.0, &data, None, Some(&mut required)) };
        if required == 0 {
            warn!("\"SetupDiGetDeviceInstanceIdW\" failed while getting size.");
            break;
        }
        let mut instance_id = vec![0u16; required as usize];
        if unsafe { SetupDiGetDeviceInstanceIdW(info.0, &data, Some(&mut instance_id), None) }
            .is_err()
        {
            warn!("\"SetupDiGetDeviceInstanceIdW\" failed.");
            break;
        }
        return Some((instance_id, read_edid(&info, &data)));
    }
    None
}

fn hash_device_id(data: &[u8]) -> String {
    format!("{{{}}}", uuid::Uuid::new_v5(&uuid::Uuid::nil(), data))
}

/// The ID a path's monitor gets when SetupAPI can't identify it
pub fn path_fallback_device_id(monitor_path: &[u16]) -> String {
    if monitor_path.is_empty() {
        return String::new();
    }
    hash_device_id(
        &monitor_path
            .iter()
            .flat_map(|c| c.to_le_bytes())
            .collect::<Vec<_>>(),
    )
}

/// A nil-namespace UUIDv5 of the EDID and the stable parts of the instance ID, else of the
/// monitor path
pub fn create_device_id(device_path: &[u16], instance: Option<&(Vec<u16>, Vec<u8>)>) -> String {
    let mut data = Vec::new();
    if let Some((id, edid)) = instance {
        let find = |from: usize| {
            id.get(from..)
                .and_then(|rest| rest.iter().position(|&c| c == u16::from(b'&')))
                .map(|at| from + at)
        };
        match find(0).and_then(|first| find(first + 1)) {
            None => error!(
                "Failed to split off the stable part from instance id string {}",
                to_utf8(id)
            ),
            Some(unstable) => match find(unstable + 1) {
                None => error!(
                    "Failed to split off the semi-stable part from instance id string {}",
                    to_utf8(id)
                ),
                Some(semi_stable) => {
                    data.extend_from_slice(edid);
                    data.extend(id[..unstable].iter().flat_map(|c| c.to_le_bytes()));
                    data.extend(id[semi_stable..].iter().flat_map(|c| c.to_le_bytes()));
                }
            },
        }
    }
    if data.is_empty() {
        return path_fallback_device_id(device_path);
    }
    hash_device_id(&data)
}

pub fn get_device_id(path: &DISPLAYCONFIG_PATH_INFO) -> String {
    let device_path = get_monitor_device_path_wide(path);
    let value = if device_path.is_empty() {
        String::new()
    } else {
        create_device_id(
            &device_path,
            get_instance_id_and_edid(&device_path).as_ref(),
        )
    };
    if is_available(path) {
        observe(|observation| {
            observation.incomplete |= value.is_empty();
            match observation.paths.get_mut(&path_key(path)) {
                Some(seen) => {
                    seen.device_id_observed = true;
                    seen.device_id.clone_from(&value);
                    let utf16 = seen.monitor_path.encode_utf16().collect::<Vec<_>>();
                    observation.incomplete |= seen.monitor_path.is_empty()
                        || (!value.is_empty() && value == path_fallback_device_id(&utf16));
                    let after = to_utf8(&get_monitor_device_path_wide(path));
                    observation.incomplete |= after.is_empty() || after != seen.monitor_path;
                }
                None => observation.incomplete = true,
            }
        });
    }
    value
}

pub fn get_edid(path: &DISPLAYCONFIG_PATH_INFO) -> Vec<u8> {
    let device_path = get_monitor_device_path_wide(path);
    if device_path.is_empty() {
        return Vec::new();
    }
    get_instance_id_and_edid(&device_path)
        .map(|(_, edid)| edid)
        .unwrap_or_default()
}

fn note_query(result: Option<&(Paths, Modes)>) {
    observe(|observation| {
        observation.query_available = result.is_some();
        observation.query_has_available_paths = false;
        observation.incomplete = false;
        observation.paths.clear();
        observation.available.clear();
        let Some((paths, _)) = result else {
            return;
        };
        observation.query_has_available_paths = paths.iter().any(is_available);
        for path in paths {
            if is_available(path) {
                if observation
                    .paths
                    .insert(path_key(path), PathObservation::default())
                    .is_some()
                {
                    observation.incomplete = true;
                }
                observation.available.push(*path);
            } else if is_active(path) {
                observation.incomplete = true;
            }
        }
    });
}

pub fn make_validate_flags(apply_flags: u32) -> u32 {
    // These are only valid with SDC_APPLY, and validating saves nothing
    let apply_only =
        SDC_APPLY | SDC_NO_OPTIMIZATION | SDC_FORCE_MODE_ENUMERATION | SDC_SAVE_TO_DATABASE;
    (apply_flags & !apply_only) | SDC_VALIDATE
}

fn call_set_display_config(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO],
    flags: u32,
    reason: &str,
) -> i32 {
    let invoke = |flags: u32| unsafe {
        SetDisplayConfig(
            (!paths.is_empty()).then_some(paths),
            (!modes.is_empty()).then_some(modes),
            SET_DISPLAY_CONFIG_FLAGS(flags),
        )
    };
    let mut result = invoke(flags);
    if (result == ERROR_NOT_SUPPORTED.0 as i32 || result == ERROR_INVALID_PARAMETER.0 as i32)
        && flags & SDC_VIRTUAL_MODE_AWARE != 0
    {
        warn!(
            "{} while applying with SDC_VIRTUAL_MODE_AWARE during {reason}; retrying without it.",
            error_string(result)
        );
        result = invoke(flags & !SDC_VIRTUAL_MODE_AWARE);
    }
    if result != 0 {
        warn!("{} while executing {reason}.", error_string(result));
    }
    result
}

fn validate_and_set(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO],
    flags: u32,
    reason: &str,
) -> i32 {
    if flags & SDC_APPLY != 0 {
        let result = call_set_display_config(
            paths,
            modes,
            make_validate_flags(flags),
            &format!("{reason} validation"),
        );
        if result != 0 {
            return result;
        }
    }
    call_set_display_config(paths, modes, flags, reason)
}

const FORCE_ENUMERATION_FLAGS: u32 = SDC_APPLY
    | SDC_USE_SUPPLIED_DISPLAY_CONFIG
    | SDC_FORCE_MODE_ENUMERATION
    | SDC_VIRTUAL_MODE_AWARE;

/// SetDisplayConfig, validated first when applying; a failed apply forces mode enumeration and,
/// for topology changes when allowed, recovers the display stack and retries
pub fn set_display_config(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO],
    flags: u32,
) -> i32 {
    let started = Instant::now();
    if flags & SDC_APPLY != 0 {
        MODE_CACHE.lock().unwrap().clear();
    }
    let topology_apply = flags & SDC_TOPOLOGY_SUPPLIED != 0
        || (flags & SDC_USE_SUPPLIED_DISPLAY_CONFIG != 0 && !paths.is_empty() && modes.is_empty());
    let mut result = validate_and_set(paths, modes, flags, "initial setDisplayConfig");
    if flags & SDC_APPLY != 0 && result != 0 {
        let mut force_enumeration = |all: bool, label: &str| {
            let Some((all_paths, all_modes)) =
                query_display_config(all).filter(|(p, _)| !p.is_empty())
            else {
                return false;
            };
            let enumerated =
                validate_and_set(&all_paths, &all_modes, FORCE_ENUMERATION_FLAGS, label);
            result = if enumerated == 0 {
                validate_and_set(paths, modes, flags, "post-force-enumeration apply")
            } else {
                enumerated
            };
            true
        };
        if !force_enumeration(true, "forced mode enumeration") {
            force_enumeration(false, "forced mode enumeration (active-only)");
        }
        if result != 0 {
            if recovery_skipped() {
                debug!(
                    "SetDisplayConfig failure; skipping display stack recovery (behavior=skip)."
                );
            } else if !topology_apply {
                debug!(
                    "SetDisplayConfig failure; skipping display stack recovery (non-topology apply)."
                );
            } else {
                recover_display_stack();
                result = validate_and_set(paths, modes, flags, "post-recovery setDisplayConfig");
            }
        }
    }
    debug!(
        "WinApiLayer::setDisplayConfig (paths={} modes={} flags=0x{flags:x}) completed in {} ms",
        paths.len(),
        modes.len(),
        started.elapsed().as_millis()
    );
    result
}

pub fn recover_display_stack() {
    info!("SetDisplayConfig detected failure; attempting display stack recovery.");
    let log_result = |result: i32, label: &str| {
        if result == 0 {
            info!("{label} succeeded.");
        } else {
            warn!("{} while executing {label}.", error_string(result));
        }
    };
    let apply = |flags: u32| unsafe {
        SetDisplayConfig(None, None, SET_DISPLAY_CONFIG_FLAGS(SDC_APPLY | flags))
    };
    log_result(
        apply(SDC_USE_DATABASE_CURRENT),
        "SetDisplayConfig(SDC_USE_DATABASE_CURRENT)",
    );
    for flag in [
        SDC_TOPOLOGY_INTERNAL,
        SDC_TOPOLOGY_EXTERNAL,
        SDC_TOPOLOGY_EXTEND,
        SDC_TOPOLOGY_CLONE,
    ] {
        let result = apply(flag);
        log_result(result, "SetDisplayConfig(topology jog)");
        if result == 0 {
            break;
        }
    }
    let reset = unsafe { ChangeDisplaySettingsExA(None, None, None, CDS_RESET, None) };
    if reset == DISP_CHANGE_SUCCESSFUL {
        info!("ChangeDisplaySettingsExA with CDS_RESET succeeded.");
    } else {
        warn!(
            "ChangeDisplaySettingsExA with CDS_RESET failed: {}",
            reset.0
        );
    }
    if let Some((paths, modes)) = query_display_config(true).filter(|(p, _)| !p.is_empty()) {
        validate_and_set(
            &paths,
            &modes,
            FORCE_ENUMERATION_FLAGS,
            "post-recovery forced mode enumeration",
        );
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

fn create_header<T>(kind: i32, path: &DISPLAYCONFIG_PATH_INFO) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(kind),
        size: size_of::<T>() as u32,
        adapterId: path.targetInfo.adapterId,
        id: path.targetInfo.id,
    }
}

fn advanced_color_v2_unavailable(result: i32) -> bool {
    [
        ERROR_INVALID_FUNCTION,
        ERROR_INVALID_PARAMETER,
        ERROR_NOT_SUPPORTED,
    ]
    .iter()
    .any(|e| e.0 as i32 == result)
}

/// DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO_2's flags: bit 4 HDR supported, bit 5 HDR enabled
fn query_advanced_color2(path: &DISPLAYCONFIG_PATH_INFO) -> Result<u32, i32> {
    // DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO_2
    let mut info = AdvancedColorInfo2 {
        header: create_header::<AdvancedColorInfo2>(15, path),
        value: 0,
        color_encoding: 0,
        bits_per_color_channel: 0,
        active_color_mode: 0,
    };
    match unsafe { DisplayConfigGetDeviceInfo(&mut info.header) } {
        0 => Ok(info.value),
        result => Err(result),
    }
}

/// DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO's flags: bit 0 supported, bit 1 enabled
pub fn query_advanced_color(path: &DISPLAYCONFIG_PATH_INFO) -> Result<u32, i32> {
    let mut legacy = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
        header: create_header::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>(
            DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO.0,
            path,
        ),
        ..Default::default()
    };
    match unsafe { DisplayConfigGetDeviceInfo(&mut legacy.header) } {
        0 => Ok(unsafe { legacy.Anonymous.value }),
        result => Err(result),
    }
}

pub fn get_hdr_state(path: &DISPLAYCONFIG_PATH_INFO) -> Option<HdrState> {
    let state = |enabled: bool| {
        if enabled {
            HdrState::Enabled
        } else {
            HdrState::Disabled
        }
    };
    let result = match query_advanced_color2(path) {
        Ok(value) => return (value & (1 << 4) != 0).then(|| state(value & (1 << 5) != 0)),
        Err(result) => result,
    };
    if !advanced_color_v2_unavailable(result) {
        error!(
            "{} failed to get advanced color info 2!",
            error_string(result)
        );
        return None;
    }
    debug!(
        "{} while probing advanced color info 2; falling back to the legacy API.",
        error_string(result)
    );
    match query_advanced_color(path) {
        Ok(value) => (value & 1 != 0).then(|| state(value & 2 != 0)),
        Err(result) => {
            error!(
                "{} failed to get advanced color info!",
                error_string(result)
            );
            None
        }
    }
}

/// Unlike `get_hdr_state`, tells an SDR-only display from a failed query
pub fn is_hdr_supported(path: &DISPLAYCONFIG_PATH_INFO) -> Option<bool> {
    match query_advanced_color2(path) {
        Ok(value) => Some(value & (1 << 4) != 0),
        Err(result) if advanced_color_v2_unavailable(result) => {
            query_advanced_color(path).ok().map(|value| value & 1 != 0)
        }
        Err(_) => None,
    }
}

pub fn set_hdr_state(path: &DISPLAYCONFIG_PATH_INFO, state: HdrState) -> bool {
    let enable = u32::from(state == HdrState::Enabled);
    // DISPLAYCONFIG_DEVICE_INFO_SET_HDR_STATE
    let hdr = SetHdrState {
        header: create_header::<SetHdrState>(16, path),
        value: enable,
    };
    let result = unsafe { DisplayConfigSetDeviceInfo(&hdr.header) };
    if result == 0 {
        return true;
    }
    if !advanced_color_v2_unavailable(result) {
        error!("{} failed to set HDR state!", error_string(result));
        return false;
    }
    debug!(
        "{} while setting HDR state; falling back to the legacy Advanced Color API.",
        error_string(result)
    );
    let mut color = DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE {
        header: create_header::<DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE>(
            DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE.0,
            path,
        ),
        ..Default::default()
    };
    color.Anonymous.value = enable;
    let result = unsafe { DisplayConfigSetDeviceInfo(&color.header) };
    if result != 0 {
        error!(
            "{} failed to set advanced color info!",
            error_string(result)
        );
        return false;
    }
    true
}

pub fn get_preferred_resolution(path: &DISPLAYCONFIG_PATH_INFO) -> Option<Resolution> {
    let mut preferred = DISPLAYCONFIG_TARGET_PREFERRED_MODE {
        header: create_header::<DISPLAYCONFIG_TARGET_PREFERRED_MODE>(
            DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE.0,
            path,
        ),
        ..Default::default()
    };
    let result = unsafe { DisplayConfigGetDeviceInfo(&mut preferred.header) };
    if result != 0 {
        error!(
            "{} failed to get preferred target mode!",
            error_string(result)
        );
        return None;
    }
    let active = preferred.targetMode.targetVideoSignalInfo.activeSize;
    if active.cx == 0 || active.cy == 0 {
        debug!("Preferred mode returned zero size.");
        return None;
    }
    Some(Resolution {
        width: active.cx,
        height: active.cy,
    })
}

/// Lowercased, without a leading \\.\ or anything after the next backslash
fn normalize_display_name(name: &str) -> String {
    let name = name.to_lowercase();
    let name = name.strip_prefix(r"\\.\").unwrap_or(&name);
    name.split('\\').next().unwrap_or_default().to_owned()
}

fn enumerate_monitors(mut visit: impl FnMut(HMONITOR, &MONITORINFOEXA) -> bool) {
    unsafe extern "system" fn callback(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let visit =
            unsafe { &mut *(data.0 as *mut &mut dyn FnMut(HMONITOR, &MONITORINFOEXA) -> bool) };
        let mut info = MONITORINFOEXA::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXA>() as u32;
        if !unsafe { GetMonitorInfoA(monitor, (&raw mut info).cast::<MONITORINFO>()) }.as_bool() {
            return true.into();
        }
        visit(monitor, &info).into()
    }
    let mut visit: &mut dyn FnMut(HMONITOR, &MONITORINFOEXA) -> bool = &mut visit;
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(callback),
            LPARAM((&raw mut visit) as isize),
        )
    };
}

fn monitor_device_name(info: &MONITORINFOEXA) -> String {
    let bytes = info.szDevice.map(|c| c as u8);
    String::from_utf8_lossy(&bytes[..bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len())])
        .into_owned()
}

static MODE_CACHE: LazyLock<Mutex<HashMap<String, Vec<DisplayMode>>>> =
    LazyLock::new(Default::default);

fn enumerate_dxgi_modes(path: &DISPLAYCONFIG_PATH_INFO, display_name: &str) -> Vec<DisplayMode> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |width: u32, height: u32, numerator: u32, denominator: u32| {
        if width == 0 || height == 0 {
            return;
        }
        let denominator = if denominator == 0 { 1 } else { denominator };
        if seen.insert((width, height, numerator, denominator)) {
            result.push(DisplayMode {
                resolution: Resolution { width, height },
                refresh_rate: Rational::new(numerator, denominator),
            });
        }
    };
    let normalized = normalize_display_name(display_name);
    let mut target_monitor = None;
    enumerate_monitors(|monitor, info| {
        if normalize_display_name(&monitor_device_name(info)) == normalized {
            target_monitor = Some(monitor);
            return false;
        }
        true
    });
    let connector = get_target_name(path).map(|name| name.connectorInstance);
    let factory = match unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
        Ok(factory) => factory,
        Err(e) => {
            debug!(
                "CreateDXGIFactory1 failed with HRESULT=0x{:x} while enumerating display modes for {display_name}.",
                e.code().0
            );
            return Vec::new();
        }
    };
    let mut matched = false;
    let mut query = |output: &IDXGIOutput, add: &mut dyn FnMut(u32, u32, u32, u32)| -> bool {
        matched = true;
        for format in [DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM] {
            let flags = DXGI_ENUM_MODES_INTERLACED | DXGI_ENUM_MODES_SCALING;
            let mut count = 0;
            if unsafe { output.GetDisplayModeList(format, flags, &mut count, None) }.is_err()
                || count == 0
            {
                continue;
            }
            let mut modes = vec![DXGI_MODE_DESC::default(); count as usize];
            if unsafe {
                output.GetDisplayModeList(format, flags, &mut count, Some(modes.as_mut_ptr()))
            }
            .is_err()
            {
                continue;
            }
            let mut any = false;
            for mode in &modes[..(count as usize).min(modes.len())] {
                add(
                    mode.Width,
                    mode.Height,
                    mode.RefreshRate.Numerator,
                    mode.RefreshRate.Denominator,
                );
                any = true;
            }
            if any {
                return true;
            }
        }
        false
    };
    let luid: LUID = path.targetInfo.adapterId;
    for adapter_index in 0.. {
        let adapter = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(adapter) => adapter,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(_) => return Vec::new(),
        };
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if desc.AdapterLuid.HighPart != luid.HighPart || desc.AdapterLuid.LowPart != luid.LowPart {
            continue;
        }
        if let Some(connector) = connector {
            match unsafe { adapter.EnumOutputs(connector) } {
                Ok(output) => {
                    if query(&output, &mut add) {
                        return result;
                    }
                }
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => {}
                Err(_) => return Vec::new(),
            }
        }
        for output_index in 0.. {
            let output = match unsafe { adapter.EnumOutputs(output_index) } {
                Ok(output) => output,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => return Vec::new(),
            };
            let Ok(desc) = (unsafe { output.GetDesc() }) else {
                continue;
            };
            let monitor_matches =
                target_monitor.is_some_and(|m| !desc.Monitor.is_invalid() && m == desc.Monitor);
            let name_matches = !normalized.is_empty()
                && normalize_display_name(&to_utf8(&desc.DeviceName)) == normalized;
            if !name_matches && !monitor_matches {
                continue;
            }
            if query(&output, &mut add) {
                return result;
            }
            debug!("DXGI returned no display modes for {display_name}.");
            return Vec::new();
        }
    }
    if !matched {
        debug!("DXGI could not match adapter/output for {display_name}.");
    }
    result
}

fn enumerate_gdi_modes(display_name: &str) -> Vec<DisplayMode> {
    let mut result: Vec<DisplayMode> = Vec::new();
    let wide = to_wide(display_name);
    // A chatty virtual display driver can advertise hundreds of modes, each a driver call
    let deadline = Instant::now() + Duration::from_millis(75);
    for index in 0..64 {
        if Instant::now() >= deadline {
            warn!(
                "GDI display mode enumeration for {display_name} stopped after {index} entries to avoid a long stall."
            );
            break;
        }
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if !unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(wide.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(index),
                &mut mode,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        }
        .as_bool()
        {
            break;
        }
        if mode.dmFields.0 & (DM_PELSWIDTH.0 | DM_PELSHEIGHT.0) == 0 {
            continue;
        }
        let frequency = if mode.dmFields.0 & DM_DISPLAYFREQUENCY.0 != 0 {
            mode.dmDisplayFrequency
        } else {
            0
        };
        let candidate = DisplayMode {
            resolution: Resolution {
                width: mode.dmPelsWidth,
                height: mode.dmPelsHeight,
            },
            refresh_rate: Rational::new(frequency, 1),
        };
        if candidate.resolution.width != 0
            && candidate.resolution.height != 0
            && !result.contains(&candidate)
        {
            result.push(candidate);
        }
    }
    result
}

/// DXGI's modes when it has any, else at most 64 of GDI's, cached until the next applied change
pub fn get_supported_display_modes(path: &DISPLAYCONFIG_PATH_INFO) -> Vec<DisplayMode> {
    let display_name = get_display_name(path);
    if display_name.is_empty() {
        debug!("Display name is empty; cannot enumerate modes for inactive target.");
        return Vec::new();
    }
    if let Some(modes) = MODE_CACHE.lock().unwrap().get(&display_name) {
        return modes.clone();
    }
    let mut modes = enumerate_dxgi_modes(path, &display_name);
    if modes.is_empty() {
        modes = enumerate_gdi_modes(&display_name);
    }
    MODE_CACHE
        .lock()
        .unwrap()
        .insert(display_name, modes.clone());
    modes
}

/// Whether GDI accepts the mode in a CDS_TEST
pub fn probe_gdi_display_mode(path: &DISPLAYCONFIG_PATH_INFO, requested: &DisplayMode) -> bool {
    if requested.resolution.width == 0 || requested.resolution.height == 0 {
        return false;
    }
    let display_name = get_display_name(path);
    if display_name.is_empty() {
        debug!("Display name is empty; cannot probe GDI mode.");
        return false;
    }
    let wide = to_wide(&display_name);
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    if !unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(wide.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    }
    .as_bool()
    {
        mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            dmBitsPerPel: 32,
            ..Default::default()
        };
    }
    mode.dmPelsWidth = requested.resolution.width;
    mode.dmPelsHeight = requested.resolution.height;
    mode.dmFields |= DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL;
    if mode.dmBitsPerPel == 0 {
        mode.dmBitsPerPel = 32;
    }
    let rate = requested.refresh_rate;
    let hz = if rate.denominator == 0 {
        0
    } else {
        ((u64::from(rate.numerator) + u64::from(rate.denominator / 2))
            / u64::from(rate.denominator)) as u32
    };
    if hz > 1 {
        mode.dmDisplayFrequency = hz;
        mode.dmFields |= DM_DISPLAYFREQUENCY;
    }
    let result = unsafe {
        ChangeDisplaySettingsExW(PCWSTR(wide.as_ptr()), Some(&mode), None, CDS_TEST, None)
    };
    if result == DISP_CHANGE_SUCCESSFUL {
        return true;
    }
    debug!(
        "GDI CDS_TEST rejected {}x{} @ {hz}Hz for {display_name} (result={}).",
        requested.resolution.width, requested.resolution.height, result.0
    );
    false
}

pub fn get_display_scale(
    display_name: &str,
    source_mode: &DISPLAYCONFIG_SOURCE_MODE,
) -> Option<Rational> {
    let mut width = None;
    enumerate_monitors(|_, info| {
        if monitor_device_name(info) == display_name {
            width = Some(info.monitorInfo.rcMonitor.right - info.monitorInfo.rcMonitor.left);
            return false;
        }
        true
    });
    let Some(width) = width else {
        debug!("Failed to get monitor info for {display_name}!");
        return None;
    };
    if i64::from(width) * i64::from(source_mode.width) == 0 {
        debug!("Cannot get display scale for {display_name} from a width of 0!");
        return None;
    }
    let ratio = f64::from(width) / f64::from(source_mode.width);
    let dpi = f64::from(unsafe { GetDpiForSystem() });
    Some(Rational::new(
        ((dpi / 96.0 / ratio) * 100.0).round() as u32,
        100,
    ))
}

/// The monitor path and device ID of an available (and when asked, active) path whose IDs and
/// display name resolve
pub fn get_device_info_for_valid_path(
    path: &DISPLAYCONFIG_PATH_INFO,
    active_only: bool,
) -> Option<(String, String)> {
    if !is_available(path) || (active_only && !is_active(path)) {
        return None;
    }
    let device_path = get_monitor_device_path(path);
    if device_path.is_empty() {
        return None;
    }
    let device_id = get_device_id(path);
    if device_id.is_empty() || get_display_name(path).is_empty() {
        return None;
    }
    Some((device_path, device_id))
}

pub fn get_active_path(device_id: &str, paths: &[DISPLAYCONFIG_PATH_INFO]) -> Option<usize> {
    paths.iter().position(|path| {
        get_device_info_for_valid_path(path, true).is_some_and(|(_, id)| id == device_id)
    })
}

pub struct SourceData {
    pub source_to_path: BTreeMap<u32, usize>,
    pub adapter: LUID,
    pub active_source: Option<u32>,
}

fn same_luid(a: LUID, b: LUID) -> bool {
    a.HighPart == b.HighPart && a.LowPart == b.LowPart
}

/// Paths per device ID; empty when the paths are inconsistent
pub fn collect_source_data(paths: &[DISPLAYCONFIG_PATH_INFO]) -> BTreeMap<String, SourceData> {
    let mut data: BTreeMap<String, SourceData> = BTreeMap::new();
    let mut ids_by_path: HashMap<String, String> = HashMap::new();
    for (index, path) in paths.iter().enumerate() {
        let Some((device_path, device_id)) = get_device_info_for_valid_path(path, false) else {
            continue;
        };
        match ids_by_path.get(&device_path) {
            Some(id) if *id != device_id => {
                error!(
                    "Duplicate display device id found: {device_id} (device path: {device_path})"
                );
                return BTreeMap::new();
            }
            Some(_) => {}
            None => {
                if let Some((other, _)) = ids_by_path.iter().find(|(_, id)| **id == device_id) {
                    error!(
                        "Device id {device_id} is shared between 2 different paths: {other} and {device_path}"
                    );
                    return BTreeMap::new();
                }
                ids_by_path.insert(device_path.clone(), device_id.clone());
            }
        }
        let source = path.sourceInfo.id;
        match data.get_mut(&device_id) {
            Some(existing) => {
                if !same_luid(existing.adapter, path.sourceInfo.adapterId) {
                    error!("Device path {device_path} has different adapters!");
                    return BTreeMap::new();
                }
                if is_active(path) {
                    error!(
                        "Device path {device_path} is active, but not the first entry in the list!"
                    );
                    return BTreeMap::new();
                }
                if existing.source_to_path.insert(source, index).is_some() {
                    error!("Device path {device_path} has duplicate source ids!");
                    return BTreeMap::new();
                }
            }
            None => {
                data.insert(
                    device_id,
                    SourceData {
                        source_to_path: BTreeMap::from([(source, index)]),
                        adapter: path.sourceInfo.adapterId,
                        active_source: is_active(path).then_some(source),
                    },
                );
            }
        }
    }
    if data.is_empty() {
        warn!("Failed to collect path source data or none was available!");
    }
    data
}

/// The path index of every topology device, picking free source IDs the way Windows would;
/// None when some device can't be placed
fn select_topology_paths(
    topology: &[Vec<String>],
    data: &BTreeMap<String, SourceData>,
    path_count: usize,
) -> Option<Vec<(usize, u32)>> {
    let mut used: HashMap<(i32, u32), HashSet<u32>> = HashMap::new();
    let mut selected = Vec::new();
    for (group_id, group) in topology.iter().enumerate() {
        let mut group_sources: HashMap<(i32, u32), u32> = HashMap::new();
        for device_id in group {
            let Some(source) = data.get(device_id) else {
                warn!("Device {device_id} does not exist in the available path source data!");
                return None;
            };
            let adapter = (source.adapter.HighPart, source.adapter.LowPart);
            let index = if let Some(&source_id) = group_sources.get(&adapter) {
                let Some(&index) = source.source_to_path.get(&source_id) else {
                    error!("Device {device_id} does not have a path with a source id {source_id}!");
                    return None;
                };
                index
            } else {
                let candidate = source
                    .source_to_path
                    .iter()
                    .filter(|(id, _)| !used.get(&adapter).is_some_and(|ids| ids.contains(id)))
                    .min_by_key(|(_, index)| **index);
                let Some((&source_id, &index)) = candidate else {
                    error!(
                        "Device {device_id} cannot be enabled as the adapter has no more free source ids (GPU limitation)!"
                    );
                    return None;
                };
                used.entry(adapter).or_default().insert(source_id);
                group_sources.insert(adapter, source_id);
                index
            };
            if index >= path_count {
                error!("Selected path index {index} is out of range! List size: {path_count}");
                return None;
            }
            selected.push((index, group_id as u32));
        }
    }
    Some(selected)
}

/// The topology's paths alone, active and without mode indexes; empty on failure
pub fn make_paths_for_new_topology(
    topology: &[Vec<String>],
    data: &BTreeMap<String, SourceData>,
    paths: &[DISPLAYCONFIG_PATH_INFO],
) -> Paths {
    let new_paths: Paths = select_topology_paths(topology, data, paths.len())
        .unwrap_or_default()
        .into_iter()
        .map(|(index, group)| {
            let mut path = paths[index];
            set_source_index(&mut path, None);
            set_target_index(&mut path, None);
            set_desktop_index(&mut path, None);
            set_clone_group_id(&mut path, Some(group));
            set_active(&mut path, true);
            path
        })
        .collect();
    if new_paths.is_empty() {
        error!("Failed to make paths for new topology!");
    }
    new_paths
}

/// Every path without mode indexes, only the topology's active; empty on failure
pub fn make_full_paths_for_new_topology(
    topology: &[Vec<String>],
    data: &BTreeMap<String, SourceData>,
    paths: &[DISPLAYCONFIG_PATH_INFO],
) -> Paths {
    let mut full = paths.to_vec();
    for path in &mut full {
        set_source_index(path, None);
        set_target_index(path, None);
        set_desktop_index(path, None);
        set_clone_group_id(path, None);
        set_active(path, false);
    }
    let Some(selected) = select_topology_paths(topology, data, full.len()) else {
        return Paths::new();
    };
    for (index, group) in selected {
        set_clone_group_id(&mut full[index], Some(group));
        set_active(&mut full[index], true);
    }
    if !full.iter().any(is_active) {
        error!("Failed to make full paths for new topology!");
        return Paths::new();
    }
    full
}
