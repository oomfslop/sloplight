//! Windows scale and color profiles of displays, found by monitor device path

use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::sleep;
use std::time::Duration;

use log::{debug, error, warn};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DICS_FLAG_GLOBAL, DIGCF_DEVICEINTERFACE, DIREG_DEV, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW, SetupDiOpenDevRegKey,
};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_DEVICE_INFO_TYPE, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo, DisplayConfigSetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS, QDC_VIRTUAL_MODE_AWARE,
    QUERY_DISPLAY_CONFIG_FLAGS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{
    E_NOTIMPL, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_GEN_FAILURE,
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_DATA, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_ITEMS,
    ERROR_NOT_FOUND, ERROR_NOT_SUPPORTED, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, GetLastError,
    HLOCAL, LUID, LocalFree, WIN32_ERROR,
};
use windows::Win32::Graphics::Gdi::DISPLAYCONFIG_PATH_ACTIVE;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_CREATE_SUB_KEY, KEY_QUERY_VALUE, KEY_READ, KEY_SET_VALUE,
    KEY_WRITE, REG_DWORD, REG_MULTI_SZ, REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_SZ,
    REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenCurrentUser,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::core::{BOOL, GUID, HRESULT, PCWSTR, PWSTR, s, w};

use crate::vdriver::{Cancel, DevInfo, Stop, get_instance_id, to_string};

const SCALE_PERCENTAGES: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

/// Enters the display mutation scope shared with the display helper; null when it's closed.
/// Mode 0 waits only inside the helper's process, 1 waits until cancelled, 2 never waits
pub type EnterMutation = unsafe extern "C" fn(mode: i32, cancel: Cancel) -> *mut c_void;
pub type LeaveMutation = unsafe extern "C" fn(scope: *mut c_void);

static MUTATION: OnceLock<(EnterMutation, LeaveMutation)> = OnceLock::new();

pub fn init(enter: EnterMutation, leave: LeaveMutation) {
    let _ = MUTATION.set((enter, leave));
}

pub struct MutationScope(*mut c_void);

impl Drop for MutationScope {
    fn drop(&mut self) {
        unsafe { (MUTATION.get().expect("vdisplay::init wasn't called").1)(self.0) };
    }
}

fn enter(mode: i32, cancel: Cancel) -> Option<MutationScope> {
    let scope = unsafe { (MUTATION.get().expect("vdisplay::init wasn't called").0)(mode, cancel) };
    (!scope.is_null()).then_some(MutationScope(scope))
}

pub fn enter_mutation() -> Option<MutationScope> {
    enter(0, Cancel::of(&Stop::default()))
}

/// Fails when the display helper holds the scope
pub fn try_mutation() -> Option<MutationScope> {
    enter(2, Cancel::of(&Stop::default()))
}

/// Waits for the scope even while the display helper holds it
pub fn wait_mutation(stop: &Stop) -> Option<MutationScope> {
    enter(1, Cancel::of(stop))
}

#[repr(C)]
pub struct ScaleResult {
    pub target_found: bool,
    pub queried: bool,
    pub applied: bool,
    pub requested_percent: u32,
    pub recommended_percent: u32,
    pub previous_percent: u32,
    pub current_percent: u32,
    /// The largest scale Windows offers for the display
    pub max_percent: u32,
    pub status: i32,
}

impl Default for ScaleResult {
    fn default() -> Self {
        Self {
            target_found: false,
            queried: false,
            applied: false,
            requested_percent: 0,
            recommended_percent: 0,
            previous_percent: 0,
            current_percent: 0,
            max_percent: 0,
            status: ERROR_NOT_SUPPORTED.0 as i32,
        }
    }
}

#[repr(C)]
pub struct ColorProfileResult {
    pub api_available: bool,
    pub target_found: bool,
    pub attempted: bool,
    pub success: bool,
    pub association_status: HRESULT,
    /// The association's outcome as a Win32 error
    pub status: i32,
}

impl Default for ColorProfileResult {
    fn default() -> Self {
        Self {
            api_available: false,
            target_found: false,
            attempted: false,
            success: false,
            association_status: E_NOTIMPL,
            status: 0,
        }
    }
}

/// Whether the monitor path is one of our virtual displays; only these may get a Windows DPI
pub fn is_virtual_display_monitor_path(path: &[u16]) -> bool {
    let path = String::from_utf16_lossy(path);
    let lowercase = path.to_ascii_lowercase();
    if [
        "sunshinevirtualdisplay",
        "sunshine virtual display",
        "sudovda",
        "sudomaker",
    ]
    .iter()
    .any(|needle| lowercase.contains(needle))
    {
        return true;
    }
    // Windows monitor paths normally expose the device hardware ID as
    // DISPLAY#<hardware-id>#.... SDD4/SDD5 are Sunshine's synthetic EDIDs;
    // SMK is SudoVDA's synthetic manufacturer ID.
    let Some((_, rest)) = path.split_once("DISPLAY#") else {
        return false;
    };
    let Some((hardware_id, _)) = rest.split_once('#') else {
        return false;
    };
    let hardware_id = hardware_id.to_ascii_lowercase();
    ["smk", "sdd4", "sdd5"]
        .iter()
        .any(|prefix| hardware_id.starts_with(prefix))
}

pub fn query_paths(
    flags: QUERY_DISPLAY_CONFIG_FLAGS,
) -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>), WIN32_ERROR> {
    let (mut path_count, mut mode_count) = (0, 0);
    let status = unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) };
    if status != ERROR_SUCCESS {
        return Err(status);
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    let status = unsafe {
        QueryDisplayConfig(
            flags,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(status);
    }
    paths.truncate(path_count as usize);
    modes.truncate(mode_count as usize);
    Ok((paths, modes))
}

fn get_monitor_path(path: &DISPLAYCONFIG_PATH_INFO) -> Option<Vec<u16>> {
    let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
    name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
    name.header.size = size_of_val(&name) as u32;
    name.header.adapterId = path.targetInfo.adapterId;
    name.header.id = path.targetInfo.id;
    if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } != 0 {
        return None;
    }
    let length = name
        .monitorDevicePath
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(128);
    Some(name.monitorDevicePath[..length].to_vec())
}

#[derive(Clone, Copy)]
struct Target {
    target_adapter: LUID,
    source_adapter: LUID,
    source_id: u32,
}

impl Target {
    fn of(path: &DISPLAYCONFIG_PATH_INFO) -> Self {
        Self {
            target_adapter: path.targetInfo.adapterId,
            source_adapter: path.sourceInfo.adapterId,
            source_id: path.sourceInfo.id,
        }
    }
}

fn find_target(monitor_path: &[u16]) -> Option<Target> {
    if monitor_path.is_empty() {
        return None;
    }
    for attempt in 0..3 {
        let paths = match query_paths(QDC_ONLY_ACTIVE_PATHS | QDC_VIRTUAL_MODE_AWARE) {
            Ok((paths, _)) => paths,
            Err(ERROR_INSUFFICIENT_BUFFER) => continue,
            Err(_) => return None,
        };
        let found = paths.iter().find(|path| {
            get_monitor_path(path).is_some_and(|name| {
                !name.is_empty()
                    && String::from_utf16_lossy(&name)
                        .eq_ignore_ascii_case(&String::from_utf16_lossy(monitor_path))
            })
        });
        if let Some(path) = found {
            return Some(Target::of(path));
        }
        if attempt < 2 {
            sleep(Duration::from_millis(100));
        }
    }
    None
}

// The undocumented DisplayConfig packets behind the Settings app's scale picker: indices are
// relative to the recommended scale
#[repr(C)]
#[derive(Default)]
struct GetDpiScale {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    min_relative: i32,
    current_relative: i32,
    max_relative: i32,
}

#[repr(C)]
#[derive(Default)]
struct SetDpiScale {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    relative: i32,
}

fn create_dpi_header(target: Target, kind: i32, size: usize) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(kind),
        size: size as u32,
        adapterId: target.source_adapter,
        id: target.source_id,
    }
}

fn get_dpi_scale(target: Target) -> Result<GetDpiScale, i32> {
    let mut get = GetDpiScale {
        header: create_dpi_header(target, -3, size_of::<GetDpiScale>()),
        ..Default::default()
    };
    match unsafe { DisplayConfigGetDeviceInfo(&mut get.header) } {
        0 => Ok(get),
        status => Err(status),
    }
}

fn get_scale_percent(index: i64) -> Option<u32> {
    usize::try_from(index)
        .ok()
        .and_then(|index| SCALE_PERCENTAGES.get(index).copied())
}

impl GetDpiScale {
    fn recommended_index(&self) -> i64 {
        -i64::from(self.min_relative)
    }

    fn current_index(&self) -> i64 {
        self.recommended_index() + i64::from(self.current_relative)
    }
}

static LAST_PHYSICAL_SCALE: AtomicU32 = AtomicU32::new(0);

/// The Windows scale of the primary display (the one at 0,0, else the last physical one
/// listed); our own virtual displays are skipped, falling back to the last physical scale seen
pub fn get_primary_scale_percent() -> Option<u32> {
    let get_last = || Some(LAST_PHYSICAL_SCALE.load(Ordering::Relaxed)).filter(|&p| p != 0);
    let (paths, modes) = query_paths(QDC_ONLY_ACTIVE_PATHS).ok()?;
    let mut chosen = None;
    for path in &paths {
        let mode = modes.get(unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize);
        let Some(mode) = mode.filter(|mode| mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
        else {
            continue;
        };
        if get_monitor_path(path).is_none_or(|name| is_virtual_display_monitor_path(&name)) {
            continue;
        }
        let position = unsafe { mode.Anonymous.sourceMode.position };
        if chosen.is_none() || (position.x == 0 && position.y == 0) {
            chosen = Some(path);
        }
    }
    let Some(path) = chosen else {
        return get_last();
    };
    let get = get_dpi_scale(Target::of(path)).ok()?;
    let Some(percent) = get_scale_percent(get.current_index()) else {
        return get_last();
    };
    LAST_PHYSICAL_SCALE.store(percent, Ordering::Relaxed);
    Some(percent)
}

/// Sets the exact Windows scale of one of our active virtual displays
pub fn set_scale_percent(monitor_path: &[u16], percent: u32) -> ScaleResult {
    let Some(_scope) = enter_mutation() else {
        return ScaleResult::default();
    };
    let mut result = ScaleResult {
        requested_percent: percent,
        ..Default::default()
    };
    let Some(desired_index) = SCALE_PERCENTAGES.iter().position(|&p| p == percent) else {
        result.status = ERROR_INVALID_PARAMETER.0 as i32;
        return result;
    };
    if !is_virtual_display_monitor_path(monitor_path) {
        warn!(
            "Virtual display scale: refusing to write Windows DPI for an unverified monitor path."
        );
        result.status = ERROR_NOT_FOUND.0 as i32;
        return result;
    }
    let Some(target) = find_target(monitor_path) else {
        result.status = ERROR_NOT_FOUND.0 as i32;
        return result;
    };
    result.target_found = true;
    let get = match get_dpi_scale(target) {
        Ok(get) => get,
        Err(status) => {
            result.status = status;
            return result;
        }
    };
    result.queried = true;

    let recommended_index = get.recommended_index();
    let current_index = get.current_index();
    let Some(recommended) = get_scale_percent(recommended_index) else {
        warn!(
            "Virtual display scale: invalid Windows DPI range (min={}, current={}, max={}).",
            get.min_relative, get.current_relative, get.max_relative
        );
        result.status = ERROR_INVALID_DATA.0 as i32;
        return result;
    };
    result.recommended_percent = recommended;
    if let Some(max) = get_scale_percent(recommended_index + i64::from(get.max_relative)) {
        result.max_percent = max;
    }
    // Newly created displays can report an unknown current DPI (1234568).
    // Only the recommendation is needed to calculate the write; leave the
    // previous value unknown and apply the requested scale on this session.
    let current = get_scale_percent(current_index);
    if let Some(current) = current {
        result.previous_percent = current;
        result.current_percent = current;
    }

    let desired_relative = desired_index as i64 - recommended_index;
    if desired_relative < i64::from(get.min_relative)
        || desired_relative > i64::from(get.max_relative)
    {
        result.status = ERROR_NOT_SUPPORTED.0 as i32;
        return result;
    }
    if current.is_some() && current_index == desired_index as i64 {
        result.applied = true;
        result.status = ERROR_SUCCESS.0 as i32;
        return result;
    }

    let set = SetDpiScale {
        header: create_dpi_header(target, -4, size_of::<SetDpiScale>()),
        relative: desired_relative as i32,
    };
    result.status = unsafe { DisplayConfigSetDeviceInfo(&set.header) };
    if result.status != 0 {
        return result;
    }
    result.applied = true;
    result.current_percent = percent;
    for _ in 0..3 {
        sleep(Duration::from_millis(50));
        let Ok(get) = get_dpi_scale(target) else {
            continue;
        };
        if let Some(verified) = get_scale_percent(get.current_index()) {
            result.current_percent = verified;
        }
        if result.current_percent == percent {
            break;
        }
    }
    result
}

type AddAssociation = unsafe extern "system" fn(i32, PCWSTR, LUID, u32, BOOL, BOOL) -> HRESULT;
type RemoveAssociation = unsafe extern "system" fn(i32, PCWSTR, LUID, u32, BOOL) -> HRESULT;
type GetDisplayDefault = unsafe extern "system" fn(i32, LUID, u32, i32, i32, *mut PWSTR) -> HRESULT;

struct ColorApi {
    add: AddAssociation,
    remove: RemoveAssociation,
    get_default: GetDisplayDefault,
}

// Windows HDR calibration profiles are Advanced Color associations (Windows 10 2004+, hence
// loaded at runtime), keyed by the display's CCD adapter/source identity so Windows consumes
// the profile's MHC2 luminance metadata and refreshes the effective HDR capabilities.
fn get_color_api() -> Option<&'static ColorApi> {
    static API: OnceLock<Option<ColorApi>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let module = LoadLibraryExW(w!("Mscms.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        Some(ColorApi {
            add: std::mem::transmute::<unsafe extern "system" fn() -> isize, AddAssociation>(
                GetProcAddress(module, s!("ColorProfileAddDisplayAssociation"))?,
            ),
            remove: std::mem::transmute::<unsafe extern "system" fn() -> isize, RemoveAssociation>(
                GetProcAddress(module, s!("ColorProfileRemoveDisplayAssociation"))?,
            ),
            get_default: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                GetDisplayDefault,
            >(GetProcAddress(
                module,
                s!("ColorProfileGetDisplayDefault"),
            )?),
        })
    })
    .as_ref()
}

fn get_profile_scope(system_wide: bool) -> i32 {
    if system_wide { 0 } else { 1 }
}

pub fn get_color_profile(monitor_path: &[u16], system_wide: bool) -> Option<Vec<u16>> {
    const CPT_ICC: i32 = 0;
    const CPST_EXTENDED_DISPLAY_COLOR_MODE: i32 = 8;
    let target = find_target(monitor_path)?;
    let api = get_color_api()?;
    let mut name = PWSTR::null();
    let status = unsafe {
        (api.get_default)(
            get_profile_scope(system_wide),
            target.target_adapter,
            target.source_id,
            CPT_ICC,
            CPST_EXTENDED_DISPLAY_COLOR_MODE,
            &mut name,
        )
    };
    if name.is_null() {
        return None;
    }
    let profile = unsafe { name.as_wide() }.to_vec();
    unsafe { LocalFree(Some(HLOCAL(name.0.cast()))) };
    (status.is_ok() && !profile.is_empty()).then_some(profile)
}

fn change_color_profile(
    monitor_path: &[u16],
    profile_name: &[u16],
    change: impl FnOnce(&ColorApi, PCWSTR, Target) -> HRESULT,
) -> ColorProfileResult {
    let Some(_scope) = enter_mutation() else {
        return ColorProfileResult::default();
    };
    let api = get_color_api();
    let target = find_target(monitor_path);
    let mut result = ColorProfileResult {
        api_available: api.is_some(),
        target_found: target.is_some(),
        ..Default::default()
    };
    let (Some(api), Some(target)) = (api, target) else {
        return result;
    };
    if profile_name.is_empty() {
        return result;
    }
    let name: Vec<u16> = profile_name.iter().copied().chain([0]).collect();
    result.attempted = true;
    result.association_status = change(api, PCWSTR(name.as_ptr()), target);
    result.success = result.association_status.is_ok();
    result
}

/// Associates the profile with the display and makes it the default
pub fn add_color_profile(
    monitor_path: &[u16],
    profile_name: &[u16],
    system_wide: bool,
) -> ColorProfileResult {
    // add(setAsDefault=TRUE) already activates the profile. A second default
    // assignment duplicates the display notification and can mask add failures.
    let mut result = change_color_profile(monitor_path, profile_name, |api, name, target| unsafe {
        (api.add)(
            get_profile_scope(system_wide),
            name,
            target.target_adapter,
            target.source_id,
            true.into(),
            true.into(),
        )
    });
    let hr = result.association_status.0 as u32;
    result.status = if result.success {
        0
    } else if !result.target_found {
        ERROR_NOT_FOUND.0 as i32
    } else if (hr >> 16) & 0x1fff == 7 {
        (hr & 0xffff) as i32
    } else {
        ERROR_GEN_FAILURE.0 as i32
    };
    if result.api_available && !result.success {
        warn!(
            "HDR profile: Advanced Color activation failed (hr=0x{hr:x}, scope={}); no registry association written.",
            if system_wide {
                "system_wide"
            } else {
                "current_user"
            }
        );
    }
    result
}

pub fn remove_color_profile(
    monitor_path: &[u16],
    profile_name: &[u16],
    system_wide: bool,
) -> ColorProfileResult {
    change_color_profile(monitor_path, profile_name, |api, name, target| unsafe {
        (api.remove)(
            get_profile_scope(system_wide),
            name,
            target.target_adapter,
            target.source_id,
            true.into(),
        )
    })
}

pub fn get_color_directory() -> Option<PathBuf> {
    let mut system = [0u16; 260];
    let length = unsafe { GetSystemDirectoryW(Some(&mut system)) } as usize;
    if length == 0 || length >= system.len() {
        return None;
    }
    Some(
        PathBuf::from(String::from_utf16_lossy(&system[..length]))
            .join("spool")
            .join("drivers")
            .join("color"),
    )
}

fn find_hdr_profile(selection: &str) -> Option<PathBuf> {
    let name = get_file_name(selection);
    if name.is_empty() {
        return None;
    }
    let directory = get_color_directory()?;
    let mut candidates = vec![name.to_owned()];
    if std::path::Path::new(name).extension().is_none() {
        candidates.extend([format!("{name}.icm"), format!("{name}.icc")]);
    }
    candidates
        .into_iter()
        .map(|candidate| directory.join(candidate))
        .find(|candidate| candidate.is_file())
}

/// A profile in the system color directory named by the selection, else whose name or stem
/// matches it case-insensitively
pub fn find_hdr_profile_by_selection(selection: &str) -> Option<PathBuf> {
    let normalize = |name: &str| name.trim().to_uppercase();
    let key = normalize(get_file_name(selection));
    if key.is_empty() {
        return None;
    }
    find_hdr_profile(selection).or_else(|| {
        std::fs::read_dir(get_color_directory()?)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .find(|path| {
                path.is_file()
                    && [path.file_name(), path.file_stem()].iter().any(|name| {
                        name.is_some_and(|name| normalize(&name.to_string_lossy()) == key)
                    })
            })
    })
}

/// The MHC2 peak luminance of a Windows HDR calibration profile
pub fn get_hdr_profile_peak_nits(selection: &str) -> Option<u32> {
    let path = find_hdr_profile(selection)?;
    let size = std::fs::metadata(&path).ok()?.len();
    if !(132..=32 * 1024 * 1024).contains(&size) {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let read_u32 = |offset: usize| {
        bytes
            .get(offset..offset + 4)
            .map(|b| u32::from_be_bytes(b.try_into().unwrap()))
    };
    let tag_count = read_u32(128)? as usize;
    if tag_count > bytes.len().checked_sub(132)? / 12 {
        return None;
    }
    let entry = (0..tag_count)
        .map(|index| 132 + index * 12)
        .find(|&entry| &bytes[entry..entry + 4] == b"MHC2")?;
    let offset = read_u32(entry + 4)? as usize;
    let size = read_u32(entry + 8)? as usize;
    if size < 20 || offset > bytes.len() || size > bytes.len() - offset {
        return None;
    }
    if &bytes[offset..offset + 4] != b"MHC2" {
        return None;
    }
    let peak = f64::from(read_u32(offset + 16)? as i32) / 65536.0;
    (peak.is_finite() && peak > 0.0 && peak <= 100_000.0).then(|| peak.round() as u32)
}

/// What libdisplaydevice reads from a valid EDID
#[derive(Clone)]
pub struct Edid {
    pub manufacturer: String,
    pub product_code: u16,
    pub serial: u32,
}

/// A display as libdisplaydevice enumerates it, with its device IDs
pub struct Device {
    pub device_id: String,
    /// The GDI name, empty when inactive
    pub display_name: String,
    /// Empty unless it comes from the EDID
    pub friendly_name: String,
    pub monitor_path: String,
    pub edid: Option<Edid>,
    /// Of the source mode, known when active
    pub resolution: Option<(u32, u32)>,
}

pub fn to_utf8(wide: &[u16]) -> String {
    String::from_utf16(&wide[..wide.iter().position(|&c| c == 0).unwrap_or(wide.len())])
        .unwrap_or_default()
}

pub fn eq_ignore_case_wide(a: &[u16], b: &[u16]) -> bool {
    let lower = |c: u16| u8::try_from(c).map_or(c, |c| u16::from(c.to_ascii_lowercase()));
    a.len() == b.len() && a.iter().zip(b).all(|(&a, &b)| lower(a) == lower(b))
}

/// Trimmed and uppercased, without a leading \\.\
pub fn normalize_display_name(name: &str) -> String {
    let name = name
        .trim_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r'])
        .to_ascii_uppercase();
    name.strip_prefix(r"\\.\")
        .map_or(name.clone(), ToOwned::to_owned)
}

pub fn get_target_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<DISPLAYCONFIG_TARGET_DEVICE_NAME> {
    let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
    name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
    name.header.size = size_of_val(&name) as u32;
    name.header.adapterId = path.targetInfo.adapterId;
    name.header.id = path.targetInfo.id;
    (unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } == 0).then_some(name)
}

/// The GDI name of the path's source
pub fn get_source_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
    name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
    name.header.size = size_of_val(&name) as u32;
    name.header.adapterId = path.sourceInfo.adapterId;
    name.header.id = path.sourceInfo.id;
    (unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } == 0)
        .then(|| to_utf8(&name.viewGdiDeviceName))
}

pub fn is_active(path: &DISPLAYCONFIG_PATH_INFO) -> bool {
    path.flags & DISPLAYCONFIG_PATH_ACTIVE != 0
}

/// libdisplaydevice's query of all paths when it skips display recovery
pub fn query_all_paths() -> Option<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
    for flags in [QDC_ALL_PATHS | QDC_VIRTUAL_MODE_AWARE, QDC_ALL_PATHS] {
        for _ in 0..3 {
            match query_paths(flags) {
                Ok(result) => return Some(result),
                Err(ERROR_INSUFFICIENT_BUFFER) => {}
                Err(ERROR_NOT_SUPPORTED | ERROR_INVALID_PARAMETER)
                    if flags.0 & QDC_VIRTUAL_MODE_AWARE.0 != 0 =>
                {
                    break;
                }
                Err(status) => error!(
                    "failed to query display paths and modes (error={})",
                    status.0
                ),
            }
        }
    }
    error!("Giving up after retries while querying display config.");
    None
}

/// libdisplaydevice's device ID and monitor path of a path's target, empty when it has no
/// monitor
pub fn get_path_identity(path: &DISPLAYCONFIG_PATH_INFO) -> (String, String) {
    let Some(target) = get_target_name(path) else {
        return Default::default();
    };
    let monitor_wide = &target.monitorDevicePath;
    let monitor_wide = &monitor_wide[..monitor_wide.iter().position(|&c| c == 0).unwrap_or(128)];
    if monitor_wide.is_empty() {
        return Default::default();
    }
    let instance = get_instance_id_and_edid(monitor_wide);
    (
        create_device_id(monitor_wide, instance.as_ref()),
        to_utf8(monitor_wide),
    )
}

/// The monitor's instance ID, NUL-terminated, and its EDID, empty when it has none
fn get_instance_id_and_edid(monitor_path: &[u16]) -> Option<(Vec<u16>, Vec<u8>)> {
    const MONITOR_INTERFACE: GUID = GUID::from_u128(0xe6f07b5f_ee97_4a90_b076_33f57bf4eaa7);
    let info = DevInfo(
        unsafe {
            SetupDiGetClassDevsW(
                Some(&MONITOR_INTERFACE),
                PCWSTR::null(),
                None,
                DIGCF_DEVICEINTERFACE,
            )
        }
        .ok()?,
    );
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
            continue;
        }
        let mut size = 0;
        let _ = unsafe {
            SetupDiGetDeviceInterfaceDetailW(info.0, &interface, None, 0, Some(&mut size), None)
        };
        if size == 0 {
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
            continue;
        }
        let path = PCWSTR(unsafe { &raw const (*detail).DevicePath }.cast());
        let path = unsafe { path.as_wide() };
        if path.is_empty() || !eq_ignore_case_wide(path, monitor_path) {
            continue;
        }
        let id = get_instance_id(&info, &data)?;
        return Some((id, read_edid(&info, &data)));
    }
    None
}

fn read_edid(info: &DevInfo, data: &SP_DEVINFO_DATA) -> Vec<u8> {
    let Ok(key) = (unsafe {
        SetupDiOpenDevRegKey(info.0, data, DICS_FLAG_GLOBAL.0, 0, DIREG_DEV, KEY_READ.0)
    }) else {
        return Vec::new();
    };
    let key = RegKey(key);
    let mut size = 0;
    if unsafe { RegQueryValueExW(key.0, w!("EDID"), None, None, None, Some(&mut size)) }
        != ERROR_SUCCESS
    {
        return Vec::new();
    }
    let mut edid = vec![0u8; size as usize];
    if unsafe {
        RegQueryValueExW(
            key.0,
            w!("EDID"),
            None,
            None,
            Some(edid.as_mut_ptr()),
            Some(&mut size),
        )
    } != ERROR_SUCCESS
    {
        return Vec::new();
    }
    edid
}

/// libdisplaydevice's ID: a nil-namespace UUIDv5 of the EDID and the stable parts of the
/// instance ID, else of the monitor path
fn create_device_id(monitor_path: &[u16], instance: Option<&(Vec<u16>, Vec<u8>)>) -> String {
    let mut data = Vec::new();
    if let Some((id, edid)) = instance {
        let find = |from: usize| {
            id.get(from..)
                .and_then(|rest| rest.iter().position(|&c| c == u16::from(b'&')))
                .map(|at| from + at)
        };
        let unstable = find(0).and_then(|first| find(first + 1));
        match unstable.and_then(|unstable| Some((unstable, find(unstable + 1)?))) {
            Some((unstable, semi_stable)) => {
                data.extend_from_slice(edid);
                data.extend(id[..unstable].iter().flat_map(|c| c.to_le_bytes()));
                data.extend(id[semi_stable..].iter().flat_map(|c| c.to_le_bytes()));
            }
            None => error!(
                "Failed to split off the stable parts from instance id string {}",
                to_utf8(id)
            ),
        }
    }
    if data.is_empty() {
        data.extend(monitor_path.iter().flat_map(|c| c.to_le_bytes()));
    }
    format!("{{{}}}", uuid::Uuid::new_v5(&uuid::Uuid::nil(), &data))
}

fn parse_edid(edid: &[u8]) -> Option<Edid> {
    if edid.len() < 128 || edid[..8] != [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0] {
        return None;
    }
    if edid[..128].iter().map(|&b| u32::from(b)).sum::<u32>() % 256 != 0 {
        return None;
    }
    let (a, b) = (edid[8], edid[9]);
    let id = [
        (a & 0x7c) >> 2,
        ((a & 0x03) << 3) + ((b & 0xe0) >> 5),
        b & 0x1f,
    ]
    .map(|c| b'@' + c);
    id.iter().all(u8::is_ascii_uppercase).then(|| Edid {
        manufacturer: String::from_utf8_lossy(&id).into_owned(),
        product_code: u16::from_le_bytes([edid[10], edid[11]]),
        serial: u32::from_le_bytes([edid[12], edid[13], edid[14], edid[15]]),
    })
}

/// The available displays as libdisplaydevice enumerates them, ordered by device ID; empty when
/// the paths are inconsistent
pub fn enumerate_devices() -> Vec<Device> {
    struct Sources {
        paths: BTreeMap<u32, usize>,
        adapter: LUID,
        active: Option<u32>,
    }
    let Some((paths, modes)) = query_all_paths() else {
        return Vec::new();
    };
    let mut instances = HashMap::new();
    let mut get_instance = |monitor_path: &[u16]| {
        instances
            .entry(monitor_path.to_vec())
            .or_insert_with(|| get_instance_id_and_edid(monitor_path))
            .clone()
    };
    let mut ids_by_path: Vec<(String, String)> = Vec::new();
    let mut sources: BTreeMap<String, Sources> = BTreeMap::new();
    for (index, path) in paths.iter().enumerate() {
        if !path.targetInfo.targetAvailable.as_bool() {
            continue;
        }
        let Some(target) = get_target_name(path) else {
            continue;
        };
        let monitor_wide = &target.monitorDevicePath;
        let monitor_wide =
            &monitor_wide[..monitor_wide.iter().position(|&c| c == 0).unwrap_or(128)];
        let monitor_path = to_utf8(monitor_wide);
        if monitor_path.is_empty() {
            continue;
        }
        let device_id = create_device_id(monitor_wide, get_instance(monitor_wide).as_ref());
        if get_source_name(path).is_none_or(|name| name.is_empty()) {
            continue;
        }
        match ids_by_path.iter().find(|(path, _)| *path == monitor_path) {
            Some((_, id)) if *id != device_id => {
                error!(
                    "Duplicate display device id found: {device_id} (device path: {monitor_path})"
                );
                return Vec::new();
            }
            Some(_) => {}
            None => {
                if let Some((other, _)) = ids_by_path.iter().find(|(_, id)| *id == device_id) {
                    error!(
                        "Device id {device_id} is shared between 2 different paths: {other} and {monitor_path}"
                    );
                    return Vec::new();
                }
                ids_by_path.push((monitor_path.clone(), device_id.clone()));
            }
        }
        let source = path.sourceInfo.id;
        match sources.get_mut(&device_id) {
            Some(existing) => {
                if existing.adapter != path.sourceInfo.adapterId {
                    error!("Device path {monitor_path} has different adapters!");
                    return Vec::new();
                }
                if is_active(path) {
                    error!(
                        "Device path {monitor_path} is active, but not the first entry in the list!"
                    );
                    return Vec::new();
                }
                if existing.paths.insert(source, index).is_some() {
                    error!("Device path {monitor_path} has duplicate source ids!");
                    return Vec::new();
                }
            }
            None => {
                sources.insert(
                    device_id,
                    Sources {
                        paths: BTreeMap::from([(source, index)]),
                        adapter: path.sourceInfo.adapterId,
                        active: is_active(path).then_some(source),
                    },
                );
            }
        }
    }
    if sources.is_empty() {
        warn!("Failed to collect path source data or none was available!");
    }
    sources
        .into_iter()
        .map(|(device_id, sources)| {
            let source = sources
                .active
                .unwrap_or_else(|| *sources.paths.keys().next().unwrap());
            let path = &paths[sources.paths[&source]];
            let target = get_target_name(path);
            let monitor_wide = target.as_ref().map_or(&[][..], |target| {
                let path = &target.monitorDevicePath;
                &path[..path.iter().position(|&c| c == 0).unwrap_or(128)]
            });
            let active = is_active(path);
            // libdisplaydevice reads the source index from the virtual-mode-aware union even
            // in its compatibility query
            let mode_index = (unsafe { path.sourceInfo.Anonymous.modeInfoIdx } >> 16) as usize;
            let source_mode = modes
                .get(mode_index)
                .filter(|mode| {
                    active
                        && mode_index != 0xffff
                        && mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                })
                .map(|mode| unsafe { mode.Anonymous.sourceMode });
            if active && source_mode.is_none() {
                warn!("Device {device_id} is missing source mode!");
            }
            Device {
                display_name: if active {
                    get_source_name(path).unwrap_or_default()
                } else {
                    String::new()
                },
                friendly_name: target
                    .filter(|target| unsafe { target.flags.Anonymous.value } & 1 != 0)
                    .map(|target| to_utf8(&target.monitorFriendlyDeviceName))
                    .unwrap_or_default(),
                monitor_path: to_utf8(monitor_wide),
                edid: get_instance(monitor_wide).and_then(|(_, edid)| parse_edid(&edid)),
                resolution: source_mode.map(|mode| (mode.width, mode.height)),
                device_id,
            }
        })
        .collect()
}

static PROTECTED: Mutex<Vec<(GUID, Vec<u16>)>> = Mutex::new(Vec::new());

/// Protected displays outlive streams: only an explicit removal takes them down
pub fn set_protected(guid: GUID, device_name: &[u16], protect: bool) {
    let mut protected = PROTECTED.lock().unwrap();
    let existing = protected.iter().position(|(entry, _)| *entry == guid);
    match (protect, existing) {
        (true, None) => protected.push((guid, device_name.to_vec())),
        (true, Some(index)) => protected[index].1 = device_name.to_vec(),
        (false, Some(index)) => drop(protected.remove(index)),
        (false, None) => {}
    }
}

pub fn is_protected(guid: GUID) -> bool {
    PROTECTED
        .lock()
        .unwrap()
        .iter()
        .any(|(entry, _)| *entry == guid)
}

pub fn is_protected_name(device_name: &[u16]) -> bool {
    PROTECTED
        .lock()
        .unwrap()
        .iter()
        .any(|(_, name)| !name.is_empty() && eq_ignore_case_wide(name, device_name))
}

struct RegKey(HKEY);

impl Drop for RegKey {
    fn drop(&mut self) {
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn to_wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn open_key(root: HKEY, path: &str, access: REG_SAM_FLAGS) -> Result<RegKey, WIN32_ERROR> {
    let mut key = HKEY::default();
    let path = to_wide_z(path);
    match unsafe { RegOpenKeyExW(root, PCWSTR(path.as_ptr()), None, access, &mut key) } {
        ERROR_SUCCESS => Ok(RegKey(key)),
        status => Err(status),
    }
}

/// The ICM association key of the monitor, from its driver key
fn get_profile_registry_path(monitor_path: &str) -> Option<String> {
    let mut parts = monitor_path.splitn(4, '#');
    let (_, device_type, instance) = (parts.next()?, parts.next()?, parts.next()?);
    parts.next()?;
    let key = open_key(
        HKEY_LOCAL_MACHINE,
        &format!(r"SYSTEM\CurrentControlSet\Enum\DISPLAY\{device_type}\{instance}"),
        KEY_READ,
    )
    .ok()?;
    let mut driver = [0u16; 256];
    let mut size = size_of_val(&driver) as u32;
    let mut kind = REG_VALUE_TYPE::default();
    if unsafe {
        RegQueryValueExW(
            key.0,
            w!("Driver"),
            None,
            Some(&mut kind),
            Some(driver.as_mut_ptr().cast()),
            Some(&mut size),
        )
    } != ERROR_SUCCESS
        || kind != REG_SZ
    {
        return None;
    }
    let driver = to_string(&driver);
    let (class, number) = driver.rsplit_once('\\')?;
    Some(format!(
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ICM\ProfileAssociations\Display\{class}\{number}"
    ))
}

fn get_scope_label(system_wide: bool) -> &'static str {
    if system_wide {
        "system_wide"
    } else {
        "current_user"
    }
}

/// HKLM, else the (impersonated) user's hive
fn open_profile_root(system_wide: bool, access: REG_SAM_FLAGS) -> Option<RegKey> {
    if system_wide {
        return Some(RegKey(HKEY_LOCAL_MACHINE));
    }
    let mut key = HKEY::default();
    let status = unsafe { RegOpenCurrentUser(access.0, &mut key) };
    if status != ERROR_SUCCESS || key.is_invalid() {
        debug!(
            "HDR profile: RegOpenCurrentUser failed (status={}).",
            status.0
        );
        return None;
    }
    Some(RegKey(key))
}

fn read_registry_profile(monitor_path: &str, system_wide: bool) -> Option<String> {
    let path = get_profile_registry_path(monitor_path)?;
    let root = open_profile_root(system_wide, KEY_READ)?;
    let key = open_key(root.0, &path, KEY_READ).ok()?;
    let mut profile = [0u16; 512];
    let mut size = size_of_val(&profile) as u32;
    let mut kind = REG_VALUE_TYPE::default();
    if unsafe {
        RegQueryValueExW(
            key.0,
            w!("ICMProfileAC"),
            None,
            Some(&mut kind),
            Some(profile.as_mut_ptr().cast()),
            Some(&mut size),
        )
    } != ERROR_SUCCESS
        || (kind != REG_MULTI_SZ && kind != REG_SZ)
    {
        return None;
    }
    Some(to_string(&profile)).filter(|profile| !profile.is_empty())
}

fn clear_registry_profile(monitor_path: &str, system_wide: bool) -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    let Some(path) = get_profile_registry_path(monitor_path) else {
        return false;
    };
    let Some(root) = open_profile_root(system_wide, KEY_SET_VALUE) else {
        return false;
    };
    let key = match open_key(root.0, &path, KEY_SET_VALUE) {
        Ok(key) => key,
        Err(status) => {
            debug!(
                "HDR profile: failed to open registry key for clearing (scope={}, status={}, path='{path}').",
                get_scope_label(system_wide),
                status.0
            );
            return false;
        }
    };
    let status = unsafe { RegDeleteValueW(key.0, w!("ICMProfileAC")) };
    if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
        debug!(
            "HDR profile: failed to clear registry association (scope={}, status={}, path='{path}').",
            get_scope_label(system_wide),
            status.0
        );
    }
    status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND
}

/// The Win32 status
fn write_registry_profile(monitor_path: &str, profile: &str, system_wide: bool) -> Option<u32> {
    let _scope = enter_mutation()?;
    let Some(path) = get_profile_registry_path(monitor_path) else {
        return Some(ERROR_PATH_NOT_FOUND.0);
    };
    let Some(root) = open_profile_root(
        system_wide,
        KEY_CREATE_SUB_KEY | KEY_SET_VALUE | KEY_QUERY_VALUE,
    ) else {
        return Some(ERROR_ACCESS_DENIED.0);
    };
    let mut key = HKEY::default();
    let wide_path = to_wide_z(&path);
    let status = unsafe {
        RegCreateKeyExW(
            root.0,
            PCWSTR(wide_path.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut key,
            None,
        )
    };
    if status != ERROR_SUCCESS {
        debug!(
            "HDR profile: failed to open/create registry key (scope={}, status={}, path='{path}').",
            get_scope_label(system_wide),
            status.0
        );
        return Some(status.0);
    }
    let key = RegKey(key);
    let _ = unsafe {
        RegSetValueExW(
            key.0,
            w!("UsePerUserProfiles"),
            None,
            REG_DWORD,
            Some(&1u32.to_ne_bytes()),
        )
    };
    let value: Vec<u8> = profile
        .encode_utf16()
        .chain([0, 0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let status =
        unsafe { RegSetValueExW(key.0, w!("ICMProfileAC"), None, REG_MULTI_SZ, Some(&value)) };
    if status != ERROR_SUCCESS {
        debug!(
            "HDR profile: failed to write registry association (scope={}, status={}, path='{path}').",
            get_scope_label(system_wide),
            status.0
        );
    }
    Some(status.0)
}

/// The Advanced Color association, else the registry one older systems use
pub fn read_profile_association(monitor_path: &str, system_wide: bool) -> Option<String> {
    get_color_profile(
        &monitor_path.encode_utf16().collect::<Vec<_>>(),
        system_wide,
    )
    .map(|profile| String::from_utf16_lossy(&profile))
    .or_else(|| read_registry_profile(monitor_path, system_wide))
}

pub fn clear_profile_association(
    monitor_path: &str,
    profile: Option<&str>,
    system_wide: bool,
) -> bool {
    let Some(_scope) = enter_mutation() else {
        return false;
    };
    let mut api_success = false;
    if let Some(profile) = profile.filter(|profile| !profile.is_empty()) {
        let result = remove_color_profile(
            &monitor_path.encode_utf16().collect::<Vec<_>>(),
            &get_file_name(profile).encode_utf16().collect::<Vec<_>>(),
            system_wide,
        );
        api_success = result.success;
        if result.attempted && !result.success {
            debug!(
                "HDR profile: Advanced Color disassociation failed (hr=0x{:x}, scope={}).",
                result.association_status.0 as u32,
                get_scope_label(system_wide)
            );
        }
    }
    clear_registry_profile(monitor_path, system_wide) || api_success
}

/// Whether it's associated, and the Win32 status
pub fn write_profile_association(
    monitor_path: &str,
    profile: &str,
    system_wide: bool,
) -> (bool, u32) {
    let Some(_scope) = enter_mutation() else {
        return (false, 0);
    };
    let result = add_color_profile(
        &monitor_path.encode_utf16().collect::<Vec<_>>(),
        &profile.encode_utf16().collect::<Vec<_>>(),
        system_wide,
    );
    // A failed supported API must never be replaced by a registry-only association.
    if result.api_available {
        return (result.success, result.status as u32);
    }
    match write_registry_profile(monitor_path, profile, system_wide) {
        Some(status) => (status == ERROR_SUCCESS.0, status),
        None => (false, result.status as u32),
    }
}

/// The last component of a path, like std::filesystem::path::filename on Windows
pub fn get_file_name(path: &str) -> &str {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => &name[2..],
        _ => name,
    }
}
