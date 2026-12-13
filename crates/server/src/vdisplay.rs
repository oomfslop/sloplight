//! Windows scale and color profiles of displays, found by monitor device path

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::sleep;
use std::time::Duration;

use log::warn;
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_DEVICE_INFO_TYPE, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
    DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    DisplayConfigSetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
    QDC_VIRTUAL_MODE_AWARE, QUERY_DISPLAY_CONFIG_FLAGS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{
    E_NOTIMPL, ERROR_GEN_FAILURE, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_DATA,
    ERROR_INVALID_PARAMETER, ERROR_NOT_FOUND, ERROR_NOT_SUPPORTED, ERROR_SUCCESS, HLOCAL, LUID,
    LocalFree, WIN32_ERROR,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::core::{BOOL, HRESULT, PCWSTR, PWSTR, s, w};

const SCALE_PERCENTAGES: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

/// Enters the display mutation scope shared with the display helper; null when it's closed
pub type EnterMutation = unsafe extern "C" fn() -> *mut c_void;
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

pub fn enter_mutation() -> Option<MutationScope> {
    let scope = unsafe { (MUTATION.get().expect("vdisplay::init wasn't called").0)() };
    (!scope.is_null()).then_some(MutationScope(scope))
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

fn find_hdr_profile(selection: &str) -> Option<PathBuf> {
    let name = selection.rsplit(['/', '\\']).next()?;
    let name = match name.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => &name[2..],
        _ => name,
    };
    if name.is_empty() {
        return None;
    }
    let mut system = [0u16; 260];
    let length = unsafe { GetSystemDirectoryW(Some(&mut system)) } as usize;
    if length == 0 || length >= system.len() {
        return None;
    }
    let directory = PathBuf::from(String::from_utf16_lossy(&system[..length]))
        .join("spool")
        .join("drivers")
        .join("color");
    let mut candidates = vec![name.to_owned()];
    if std::path::Path::new(name).extension().is_none() {
        candidates.extend([format!("{name}.icm"), format!("{name}.icc")]);
    }
    candidates
        .into_iter()
        .map(|candidate| directory.join(candidate))
        .find(|candidate| candidate.is_file())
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
