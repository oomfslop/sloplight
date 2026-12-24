//! Applies and restores the RTSS frame limit around streams, through RTSSHooks and the
//! RTSS Global profile, with a durable snapshot of the original values for crash recovery

use std::ffi::{OsString, c_char, c_void};
use std::fs;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::OwnedHandle;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::Duration;

use log::{error, info, warn};
use serde_json::{Value, json};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION,
    FreeLibrary, GENERIC_READ, GetLastError, HANDLE, HMODULE, HWND, LPARAM, LocalFree,
    STILL_ACTIVE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use windows::Win32::Security::Cryptography::{
    CERT_SHA256_HASH_PROP_ID, CertGetCertificateContextProperty,
};
use windows::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
    WTD_CHOICE_FILE, WTD_DISABLE_MD2_MD4, WTD_REVOCATION_CHECK_NONE, WTD_REVOKE_NONE,
    WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTHelperGetProvSignerFromChain,
    WTHelperProvDataFromStateData, WinVerifyTrust,
};
use windows::Win32::Security::{
    AccessCheck, DACL_SECURITY_INFORMATION, DuplicateToken, GENERIC_MAPPING,
    GROUP_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PRIVILEGE_SET, PSECURITY_DESCRIPTOR,
    SecurityIdentification,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, DELETE, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY,
    FILE_ALL_ACCESS, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_DELETE_CHILD,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_WRITE_THROUGH,
    FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_NAME_NORMALIZED,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA, FileAttributeTagInfo,
    GETFINALPATHNAMEBYHANDLE_FLAGS, GetFileAttributesW, GetFileInformationByHandle,
    GetFileInformationByHandleEx, GetFileVersionInfoSizeW, GetFileVersionInfoW,
    GetFinalPathNameByHandleW, INVALID_FILE_ATTRIBUTES, MOVEFILE_REPLACE_EXISTING,
    MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_EXISTING, READ_CONTROL, VOLUME_NAME_DOS,
    VS_FIXEDFILEINFO, VerQueryValueW, WRITE_DAC, WRITE_OWNER,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetExitCodeProcess, GetProcessId, OpenProcess, PROCESS_QUERY_INFORMATION,
    PROCESS_SYNCHRONIZE, TerminateProcess, WaitForInputIdle, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, SendNotifyMessageW, WM_CLOSE,
};
use windows::core::{BOOL, HSTRING, PCSTR, PCWSTR, s};

use crate::config::get_setting;
use crate::http::RawStr;
use crate::win::{borrow, find_process_ids, get_env_path, get_user_token, own};

type LoadProfile = unsafe extern "C" fn(name: *const c_char);
type GetProperty =
    unsafe extern "C" fn(name: *const c_char, buffer: *mut c_void, size: u32) -> BOOL;
type UpdateProfiles = unsafe extern "C" fn();
type GetFlags = unsafe extern "C" fn() -> u32;
type SetFlags = unsafe extern "C" fn(and_mask: u32, xor_mask: u32) -> u32;
/// Launches the command as the console user, hidden and outside our job; null on failure
pub type Launch = unsafe extern "C" fn(cmd: RawStr, working_dir: RawStr) -> *mut c_void;

const FLAG_LIMITER_DISABLED: u32 = 4;
const LIMIT_KEY: &str = "Limit";
const DENOMINATOR_KEY: &str = "LimitDenominator";
const SYNC_LIMITER_KEY: &str = "SyncLimiter";
const PROCESS_NAMES: [&str; 2] = ["RTSS.exe", "RTSS64.exe"];
const READY_TIMEOUT_MS: u32 = 3000;

pub const SAFE_TO_FALLBACK: u8 = 0;
pub const APPLIED: u8 = 1;
pub const RETAINED_EXCLUSIVE: u8 = 2;

static LAUNCH: OnceLock<Launch> = OnceLock::new();
/// RTSSHooks calls that are still running, including ones abandoned after the deadline
static ACTIVE_CALLS: AtomicUsize = AtomicUsize::new(0);
static STATE: Mutex<State> = Mutex::new(State {
    hooks: None,
    hooks_failed: false,
    last_apply_result: SAFE_TO_FALLBACK,
    recovery_file_owned: false,
    flags_modified: false,
    denominator_modified: false,
    limit_modified: false,
    sync_limiter_modified: false,
    original_limit: None,
    original_denominator: None,
    original_sync_limiter: None,
    original_flags: None,
    root: PathBuf::new(),
    process: None,
    ready_pid: None,
});

#[derive(Clone, Copy)]
struct Hooks {
    module: HMODULE,
    load_profile: LoadProfile,
    save_profile: Option<LoadProfile>,
    get_property: Option<GetProperty>,
    set_property: Option<GetProperty>,
    update_profiles: UpdateProfiles,
    get_flags: GetFlags,
    set_flags: SetFlags,
}

struct State {
    hooks: Option<Hooks>,
    hooks_failed: bool,
    last_apply_result: u8,
    recovery_file_owned: bool,
    flags_modified: bool,
    denominator_modified: bool,
    limit_modified: bool,
    sync_limiter_modified: bool,
    original_limit: Option<i32>,
    original_denominator: Option<i32>,
    original_sync_limiter: Option<i32>,
    original_flags: Option<u32>,
    /// The RTSS installation folder
    root: PathBuf,
    /// The RTSS we started, and its ID
    process: Option<(OwnedHandle, u32)>,
    /// The RTSS instance known to pump messages, which RTSSHooks calls need
    ready_pid: Option<u32>,
}

unsafe impl Send for State {}

#[derive(Default)]
struct Snapshot {
    flags_modified: bool,
    original_flags: Option<u32>,
    denominator_modified: bool,
    original_denominator: Option<i32>,
    limit_modified: bool,
    original_limit: Option<i32>,
    sync_limiter_modified: bool,
    original_sync_limiter: Option<i32>,
}

impl Snapshot {
    fn has_changes(&self) -> bool {
        self.flags_modified
            || self.denominator_modified
            || self.limit_modified
            || self.sync_limiter_modified
    }
}

#[derive(PartialEq)]
enum Recovery {
    /// Nothing was left over, or the persisted mutation was undone.
    Resolved,
    /// RTSS is provably not limiting anything: its install root is gone, or it is not running
    /// and could not be started.
    RtssAbsent,
    /// The persisted state could not be resolved and live RTSS state is uncertain.
    Unresolved,
}

pub struct Status {
    pub resolved_path: String,
    pub path_exists: bool,
    pub hooks_found: bool,
    pub trust_valid: bool,
    pub profile_found: bool,
    pub can_bootstrap_profile: bool,
    pub process_running: bool,
}

impl Status {
    pub fn is_configured(&self) -> bool {
        self.path_exists && self.hooks_found && self.trust_valid
    }
}

pub fn init(launch: Launch) {
    let _ = LAUNCH.set(launch);
}

fn lock_state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn get_install_path() -> String {
    get_setting("rtss", "install_path")
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn wide(path: &Path) -> HSTRING {
    HSTRING::from(path.as_os_str())
}

fn get_last_error() -> u32 {
    unsafe { GetLastError() }.0
}

/// Lowercase, with forward slashes and without trailing ones
fn get_path_key(path: &Path) -> String {
    let mut key = path.to_string_lossy().replace('\\', "/").to_lowercase();
    while key.len() > 1 && key.ends_with('/') {
        key.pop();
    }
    key
}

fn is_strict_descendant(candidate: &Path, root: &Path) -> bool {
    let candidate = get_path_key(candidate);
    let root = get_path_key(root) + "/";
    candidate.len() > root.len() && candidate.starts_with(&root)
}

fn has_reparse_component(path: &Path) -> bool {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        if !matches!(component, Component::Normal(_)) {
            continue;
        }
        let attributes = unsafe { GetFileAttributesW(&wide(&current)) };
        if attributes == INVALID_FILE_ATTRIBUTES {
            let error = unsafe { GetLastError() };
            if error == ERROR_FILE_NOT_FOUND || error == ERROR_PATH_NOT_FOUND {
                return false;
            }
            warn!("RTSS trust check could not inspect: {}", current.display());
            return true;
        }
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            warn!(
                "RTSS trust check rejected a reparse point: {}",
                current.display()
            );
            return true;
        }
    }
    false
}

/// What libstdc++'s weakly_canonical gives on Windows: the absolute, lexically normal path
fn make_canonical(path: &Path) -> Option<PathBuf> {
    std::path::absolute(path)
        .ok()
        .filter(|path| !path.as_os_str().is_empty())
}

fn get_trusted_program_files() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for name in ["PROGRAMFILES", "PROGRAMFILES(X86)", "PROGRAMW6432"] {
        let Some(configured) = get_env_path(name) else {
            continue;
        };
        let Some(canonical) = make_canonical(&configured) else {
            continue;
        };
        if has_reparse_component(&canonical) {
            continue;
        }
        let key = get_path_key(&canonical);
        if roots.iter().all(|existing| get_path_key(existing) != key) {
            roots.push(canonical);
        }
    }
    roots
}

fn get_trusted_root(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return None;
    }
    if path.as_os_str().encode_wide().take(2).eq([b'\\' as u16; 2]) {
        return None;
    }
    let absolute = make_canonical(path)?;
    if has_reparse_component(&absolute) {
        return None;
    }
    let canonical = make_canonical(&absolute)?;
    if has_reparse_component(&canonical) {
        return None;
    }
    // Require both the configured spelling and resolved target to remain below the same
    // trusted root. The first condition rejects an outside-root path that happens to
    // traverse a junction into Program Files; the second rejects a Program Files junction
    // that escapes it.
    get_trusted_program_files()
        .iter()
        .any(|root| is_strict_descendant(&absolute, root) && is_strict_descendant(&canonical, root))
        .then_some(canonical)
}

fn get_final_path(handle: HANDLE) -> Option<PathBuf> {
    let flags = GETFINALPATHNAMEBYHANDLE_FLAGS(FILE_NAME_NORMALIZED.0 | VOLUME_NAME_DOS.0);
    let required = unsafe { GetFinalPathNameByHandleW(handle, &mut [], flags) };
    if required == 0 {
        return None;
    }
    let mut buffer = vec![0u16; required as usize];
    let written = unsafe { GetFinalPathNameByHandleW(handle, &mut buffer, flags) };
    if written == 0 || written >= required {
        return None;
    }
    buffer.truncate(written as usize);
    if buffer.starts_with(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16]) {
        buffer.drain(..4);
    }
    Some(PathBuf::from(OsString::from_wide(&buffer)))
}

fn is_mutable_by_console_user(object: HANDLE, mutation_mask: u32) -> bool {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let result = unsafe {
        GetSecurityInfo(
            object,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            None,
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    };
    let free = |descriptor: PSECURITY_DESCRIPTOR| {
        if !descriptor.0.is_null() {
            unsafe { LocalFree(Some(windows::Win32::Foundation::HLOCAL(descriptor.0))) };
        }
    };
    if result.is_err() || descriptor.0.is_null() {
        free(descriptor);
        return true;
    }
    let Some(primary) = get_user_token(true) else {
        free(descriptor);
        return true;
    };
    let mut impersonation = HANDLE::default();
    let duplicated =
        unsafe { DuplicateToken(borrow(&primary), SecurityIdentification, &mut impersonation) };
    drop(primary);
    if duplicated.is_err() || impersonation.is_invalid() {
        free(descriptor);
        return true;
    }
    let impersonation = own(impersonation);
    let mapping = GENERIC_MAPPING {
        GenericRead: FILE_GENERIC_READ.0,
        GenericWrite: FILE_GENERIC_WRITE.0,
        GenericExecute: FILE_GENERIC_EXECUTE.0,
        GenericAll: FILE_ALL_ACCESS.0,
    };
    let mut privileges = [0u8; 1024];
    let mut privileges_size = privileges.len() as u32;
    let mut granted = 0;
    let mut status = BOOL(0);
    let checked = unsafe {
        AccessCheck(
            descriptor,
            borrow(&impersonation),
            windows::Win32::System::SystemServices::MAXIMUM_ALLOWED,
            &mapping,
            Some(privileges.as_mut_ptr().cast::<PRIVILEGE_SET>()),
            &mut privileges_size,
            &mut granted,
            &mut status,
        )
    };
    free(descriptor);
    if checked.is_err() || !status.as_bool() {
        return true;
    }
    granted & mutation_mask != 0
}

fn get_tag_attributes(handle: HANDLE) -> Option<u32> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    }
    .ok()?;
    Some(info.FileAttributes)
}

/// The trusted root, held open without delete sharing
fn pin_trusted_root(root: &Path) -> Option<(OwnedHandle, PathBuf)> {
    let canonical = get_trusted_root(root)?;
    let handle = unsafe {
        CreateFileW(
            &wide(&canonical),
            FILE_READ_ATTRIBUTES.0 | READ_CONTROL.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .ok()?;
    let handle = own(handle);
    let attributes = get_tag_attributes(borrow(&handle))?;
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || attributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0
    {
        return None;
    }
    let opened = get_final_path(borrow(&handle)).and_then(|path| get_trusted_root(&path));
    if opened.is_none_or(|opened| get_path_key(&opened) != get_path_key(&canonical)) {
        warn!("RTSS trust check detected a changed installation directory while pinning it.");
        return None;
    }
    let mutation = FILE_ADD_FILE.0
        | FILE_ADD_SUBDIRECTORY.0
        | FILE_WRITE_EA.0
        | FILE_WRITE_ATTRIBUTES.0
        | FILE_DELETE_CHILD.0
        | DELETE.0
        | WRITE_DAC.0
        | WRITE_OWNER.0;
    if is_mutable_by_console_user(borrow(&handle), mutation) {
        warn!(
            "RTSS trust check rejected an installation directory mutable by the active console user: {}",
            canonical.display()
        );
        return None;
    }
    Some((handle, canonical))
}

fn verify_signature(path: &Path, file: HANDLE) -> Option<[u8; 32]> {
    let path = wide(path);
    let mut file_info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(path.as_ptr()),
        hFile: file,
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 {
            pFile: &mut file_info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_REVOCATION_CHECK_NONE | WTD_DISABLE_MD2_MD4,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // WinVerifyTrust uses this sentinel to indicate there is no interactive user.
    let no_interactive_user = HWND(-1isize as *mut c_void);
    let result =
        unsafe { WinVerifyTrust(no_interactive_user, &mut action, (&raw mut data).cast()) };
    let mut fingerprint = None;
    if result == 0 {
        let provider = unsafe { WTHelperProvDataFromStateData(data.hWVTStateData) };
        let signer = if provider.is_null() {
            std::ptr::null_mut()
        } else {
            unsafe { WTHelperGetProvSignerFromChain(provider, 0, false, 0) }
        };
        if let Some(signer) = unsafe { signer.as_ref() }
            && signer.csCertChain > 0
            && let Some(chain) = unsafe { signer.pasCertChain.as_ref() }
            && !chain.pCert.is_null()
        {
            let mut value = [0u8; 32];
            let mut size = value.len() as u32;
            if unsafe {
                CertGetCertificateContextProperty(
                    chain.pCert,
                    CERT_SHA256_HASH_PROP_ID,
                    Some(value.as_mut_ptr().cast()),
                    &mut size,
                )
            }
            .is_ok()
                && size == 32
            {
                fingerprint = Some(value);
            }
        }
    }
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    unsafe { WinVerifyTrust(no_interactive_user, &mut action, (&raw mut data).cast()) };
    fingerprint
}

struct CodeFile {
    handle: OwnedHandle,
    path: PathBuf,
    signer: [u8; 32],
}

fn open_verified_code_file(path: &Path, required_signer: Option<[u8; 32]>) -> Option<CodeFile> {
    let parent = get_trusted_root(path.parent()?)?;
    let canonical = make_canonical(path)?;
    if canonical
        .parent()
        .is_none_or(|parent_path| get_path_key(parent_path) != get_path_key(&parent))
        || has_reparse_component(&canonical)
    {
        return None;
    }
    let file = unsafe {
        CreateFileW(
            &wide(&canonical),
            GENERIC_READ.0,
            FILE_SHARE_READ,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .ok()?;
    let file = own(file);
    let attributes = get_tag_attributes(borrow(&file))?;
    if attributes & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        return None;
    }
    let mutation = FILE_WRITE_DATA.0
        | FILE_APPEND_DATA.0
        | FILE_WRITE_EA.0
        | FILE_WRITE_ATTRIBUTES.0
        | DELETE.0
        | WRITE_DAC.0
        | WRITE_OWNER.0;
    if is_mutable_by_console_user(borrow(&file), mutation) {
        warn!(
            "RTSS trust check rejected a code file mutable by the active console user: {}",
            canonical.display()
        );
        return None;
    }
    let signer = verify_signature(&canonical, borrow(&file));
    if signer.is_none() || required_signer.is_some_and(|required| signer != Some(required)) {
        warn!(
            "RTSS trust check rejected an unsigned, untrusted, or mismatched file: {}",
            canonical.display()
        );
        return None;
    }
    Some(CodeFile {
        handle: file,
        path: canonical,
        signer: signer?,
    })
}

fn get_file_identity(handle: HANDLE) -> Option<(u32, u32, u32)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(handle, &mut info) }.ok()?;
    Some((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

fn is_loaded_from(module: HMODULE, verified: &CodeFile) -> bool {
    let mut buffer = vec![0u16; 32768];
    let length = unsafe { GetModuleFileNameW(Some(module), &mut buffer) } as usize;
    if length == 0 || length >= buffer.len() {
        return false;
    }
    buffer.truncate(length);
    let Ok(loaded) = (unsafe {
        CreateFileW(
            &HSTRING::from_wide(&buffer),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }) else {
        return false;
    };
    let loaded = own(loaded);
    let verified = get_file_identity(borrow(&verified.handle));
    verified.is_some() && verified == get_file_identity(borrow(&loaded))
}

fn find_verified_executable(root: &Path) -> Option<CodeFile> {
    let root = get_trusted_root(root)?;
    let found = PROCESS_NAMES
        .iter()
        .find_map(|name| open_verified_code_file(&root.join(name), None));
    if found.is_none() {
        warn!(
            "No trusted RTSS executable was found in: {}",
            root.display()
        );
    }
    found
}

fn is_installation_trusted(root: &Path) -> bool {
    let Some((_pin, root)) = pin_trusted_root(root) else {
        return false;
    };
    let Some(executable) = find_verified_executable(&root) else {
        return false;
    };
    ["RTSSHooks64.dll", "RTSSHooks.dll"].iter().any(|name| {
        let hook = root.join(name);
        hook.exists() && open_verified_code_file(&hook, Some(executable.signer)).is_some()
    })
}

fn get_profile_path(root: &Path) -> PathBuf {
    root.join("Profiles").join("Global")
}

pub fn get_file_version(path: &Path) -> Option<String> {
    let path = wide(path);
    let size = unsafe { GetFileVersionInfoSizeW(&path, None) };
    if size == 0 {
        return None;
    }
    let mut buffer = vec![0u8; size as usize];
    unsafe { GetFileVersionInfoW(&path, None, size, buffer.as_mut_ptr().cast()) }.ok()?;
    let mut info: *mut c_void = std::ptr::null_mut();
    let mut length = 0;
    if !unsafe {
        VerQueryValueW(
            buffer.as_ptr().cast(),
            &HSTRING::from("\\"),
            &mut info,
            &mut length,
        )
    }
    .as_bool()
    {
        return None;
    }
    let info = unsafe { &*info.cast::<VS_FIXEDFILEINFO>() };
    Some(format!(
        "{}.{}.{}.{}",
        info.dwFileVersionMS >> 16,
        info.dwFileVersionMS & 0xFFFF,
        info.dwFileVersionLS >> 16,
        info.dwFileVersionLS & 0xFFFF
    ))
}

fn supports_fractional_limits(root: &Path) -> bool {
    let Some(version) = get_file_version(&root.join("RTSS.exe")) else {
        warn!(
            "Could not determine RTSS version; using the profile file instead of the RTSSHooks profile SDK."
        );
        return false;
    };
    let parts: Vec<Option<u32>> = version.split('.').map(|part| part.parse().ok()).collect();
    let [Some(major), Some(minor), Some(build), Some(revision)] = parts[..] else {
        warn!(
            "Could not parse RTSS version '{version}'; using the profile file instead of the RTSSHooks profile SDK."
        );
        return false;
    };
    // The official RTSS 7.3.7 build 28314 ships RTSS.exe with both its file and product
    // version still stamped 7.3.5.28314. Recognize that exact release without enabling
    // fractional SDK writes on older 7.3.5.
    let stale_737 = (major, minor, build, revision) == (7, 3, 5, 28314);
    let supported =
        stale_737 || major > 7 || (major == 7 && (minor > 3 || (minor == 3 && build >= 7)));
    if !supported {
        info!(
            "RTSS {version} predates fractional profile SDK support in 7.3.7; using the profile file."
        );
    }
    supported
}

fn get_recovery_path() -> Option<PathBuf> {
    static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();
    if let Some(directory) = DIRECTORY.get() {
        return Some(directory.join("rtss_overrides.json"));
    }
    let base = get_env_path("ProgramData").filter(|base| base.exists())?;
    Some(
        DIRECTORY
            .get_or_init(|| base.join("Sunshine"))
            .join("rtss_overrides.json"),
    )
}

fn get_temporary_path(path: &Path) -> PathBuf {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".sunshine.{}.tmp", unsafe {
        GetCurrentProcessId()
    }));
    PathBuf::from(temporary)
}

fn replace_file(from: &Path, to: &Path) -> Result<(), u32> {
    unsafe {
        MoveFileExW(
            &wide(from),
            &wide(to),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|_| get_last_error())
}

fn write_recovery_file(snapshot: &Snapshot) -> bool {
    if !snapshot.has_changes() {
        return true;
    }
    let Some(path) = get_recovery_path() else {
        warn!("RTSS overrides: unable to resolve ProgramData path for crash recovery");
        return false;
    };
    if let Some(directory) = path.parent()
        && !directory.exists()
        && let Err(e) = fs::create_dir_all(directory)
    {
        warn!("RTSS overrides: failed to create recovery directory: {e}");
        return false;
    }
    let encode = |modified: bool, value: Option<i64>| {
        if modified {
            json!({ "modified": true, "value": value })
        } else {
            json!({ "modified": false })
        }
    };
    let tree = json!({
        "flags": encode(snapshot.flags_modified, snapshot.original_flags.map(i64::from)),
        "denominator": encode(snapshot.denominator_modified, snapshot.original_denominator.map(i64::from)),
        "limit": encode(snapshot.limit_modified, snapshot.original_limit.map(i64::from)),
        "sync_limiter": encode(snapshot.sync_limiter_modified, snapshot.original_sync_limiter.map(i64::from)),
    });
    // The recovery snapshot is the commit point for a profile mutation. Never truncate its
    // live copy in place: a power loss between truncate and write would make the pre-stream
    // limit unrecoverable.
    let temporary = get_temporary_path(&path);
    if fs::write(&temporary, crate::webui::dump(&tree)).is_err() {
        warn!("RTSS overrides: failed to open recovery file for write");
        let _ = fs::remove_file(&temporary);
        return false;
    }
    if let Err(error) = replace_file(&temporary, &path) {
        let _ = fs::remove_file(&temporary);
        warn!("RTSS overrides: failed to atomically replace recovery file (winerr={error}).");
        return false;
    }
    true
}

fn read_recovery_file() -> Option<Snapshot> {
    let path = get_recovery_path()?;
    if !path.exists() {
        return None;
    }
    let Ok(content) = fs::read(&path) else {
        warn!("RTSS overrides: unable to open recovery file for read");
        return None;
    };
    let tree: Value = match serde_json::from_slice(&content) {
        Ok(tree) => tree,
        Err(e) => {
            warn!("RTSS overrides: failed to parse recovery file: {e}");
            return None;
        }
    };
    let decode = |key: &str, min: i64, max: i64| -> Option<(bool, Option<i64>)> {
        let Some(node) = tree.get(key) else {
            return Some((false, None));
        };
        let node = node.as_object()?;
        let modified = match node.get("modified") {
            None => false,
            Some(modified) => modified.as_bool()?,
        };
        if !modified {
            return Some((false, None));
        }
        match node.get("value")? {
            Value::Null => Some((true, None)),
            value => {
                let raw = value.as_i64()?;
                (min..=max).contains(&raw).then_some((true, Some(raw)))
            }
        }
    };
    let int = |key| decode(key, i32::MIN.into(), i32::MAX.into());
    let decoded = (|| {
        let (flags_modified, flags) = decode("flags", 0, u32::MAX.into())?;
        let (denominator_modified, denominator) = int("denominator")?;
        let (limit_modified, limit) = int("limit")?;
        let (sync_limiter_modified, sync_limiter) = int("sync_limiter")?;
        let narrow = |value: Option<i64>| value.map(|value| value as i32);
        Some(Snapshot {
            flags_modified,
            original_flags: flags.map(|value| value as u32),
            denominator_modified,
            original_denominator: narrow(denominator),
            limit_modified,
            original_limit: narrow(limit),
            sync_limiter_modified,
            original_sync_limiter: narrow(sync_limiter),
        })
    })();
    let Some(snapshot) = decoded else {
        warn!("RTSS overrides: recovery file contains an invalid original value");
        return None;
    };
    if snapshot.flags_modified && snapshot.original_flags.is_none() {
        warn!("RTSS overrides: recovery file is missing original limiter flags");
        return None;
    }
    snapshot.has_changes().then_some(snapshot)
}

fn delete_recovery_file() -> bool {
    let Some(path) = get_recovery_path() else {
        return false;
    };
    match fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            warn!("RTSS overrides: failed to delete recovery file: {e}");
            false
        }
        _ => true,
    }
}

fn trim_blanks(line: &[u8]) -> &[u8] {
    let blank = |c: &u8| *c == b' ' || *c == b'\t';
    let start = line.iter().position(|c| !blank(c)).unwrap_or(line.len());
    let end = line
        .iter()
        .rposition(|c| !blank(c))
        .map_or(start, |end| end + 1);
    &line[start..end]
}

/// The line starting at pos, without its end
fn get_line(content: &[u8], pos: usize) -> &[u8] {
    let rest = &content[pos..];
    let end = rest
        .iter()
        .position(|&c| c == b'\r' || c == b'\n')
        .unwrap_or(rest.len());
    &rest[..end]
}

/// Where the [Framerate] section's lines start
fn find_framerate_body(content: &[u8]) -> Option<usize> {
    let mut pos = 0;
    while pos <= content.len() {
        let line = get_line(content, pos);
        let end = pos + line.len();
        if trim_blanks(line) == b"[Framerate]" {
            if end == content.len() {
                return Some(content.len());
            }
            return Some(
                content[end..]
                    .iter()
                    .position(|&c| c != b'\r' && c != b'\n')
                    .map_or(content.len(), |offset| end + offset),
            );
        }
        if end == content.len() {
            break;
        }
        pos = end + 1;
    }
    None
}

fn find_framerate_key(content: &[u8], body: Option<usize>, key: &str) -> Option<usize> {
    let prefix = format!("{key}=");
    let mut pos = body?;
    while pos < content.len() {
        let line = get_line(content, pos);
        if line.first() == Some(&b'[') {
            return None;
        }
        if line.starts_with(prefix.as_bytes()) {
            return Some(pos);
        }
        if pos + line.len() == content.len() {
            break;
        }
        pos += line.len() + 1;
    }
    None
}

/// Like std::stoi over everything after the '=', which must all be consumed
fn parse_profile_value(content: &[u8], pos: usize) -> Option<i32> {
    let line = get_line(content, pos);
    let equals = line.iter().position(|&c| c == b'=')?;
    let value = std::str::from_utf8(&line[equals + 1..]).ok()?;
    value
        .trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r'])
        .parse()
        .ok()
}

fn set_framerate_key(content: &mut Vec<u8>, key: &str, value: Option<i32>) -> bool {
    let Some(body) = find_framerate_body(content) else {
        return false;
    };
    let pos = find_framerate_key(content, Some(body), key);
    let Some(value) = value else {
        if let Some(pos) = pos {
            let mut end = pos + get_line(content, pos).len();
            while end < content.len() && (content[end] == b'\r' || content[end] == b'\n') {
                end += 1;
            }
            content.drain(pos..end);
        }
        return true;
    };
    let replacement = format!("{key}={value}");
    if let Some(pos) = pos {
        let end = pos + get_line(content, pos).len();
        content.splice(pos..end, replacement.into_bytes());
    } else {
        let eol: &[u8] = if content.windows(2).any(|pair| pair == b"\r\n") {
            b"\r\n"
        } else {
            b"\n"
        };
        content.splice(body..body, [replacement.as_bytes(), eol].concat());
    }
    true
}

fn ensure_profile_exists(root: &Path) -> bool {
    let path = get_profile_path(root);
    if path.exists() {
        return true;
    }
    if let Some(parent) = path.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        warn!("Failed to ensure RTSS Global profile exists: {e}");
        return false;
    }
    if fs::write(
        &path,
        "[Framerate]\nLimit=0\nLimitDenominator=1\nSyncLimiter=0\n",
    )
    .is_err()
    {
        warn!(
            "Unable to create RTSS Global profile at: {}",
            path.display()
        );
        return false;
    }
    info!("Created default RTSS Global profile");
    true
}

fn write_profile_in_place(path: &Path, content: &[u8]) -> bool {
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .write(true)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags(FILE_FLAG_WRITE_THROUGH.0)
        .open(path);
    let mut file = match file {
        Ok(file) => file,
        Err(e) => {
            warn!(
                "Failed opening RTSS Global profile for in-place update (winerr={}).",
                e.raw_os_error().unwrap_or_default()
            );
            return false;
        }
    };
    let written = file
        .write_all(content)
        .and_then(|()| file.set_len(content.len() as u64))
        .and_then(|()| file.sync_all());
    if let Err(e) = written {
        warn!(
            "Failed writing RTSS Global profile in place (winerr={}).",
            e.raw_os_error().unwrap_or_default()
        );
        return false;
    }
    true
}

fn write_profile_atomically(path: &Path, content: &[u8]) -> bool {
    let temporary = get_temporary_path(path);
    if fs::write(&temporary, content).is_err() {
        return false;
    }
    let Err(error) = replace_file(&temporary, path) else {
        return true;
    };
    let _ = fs::remove_file(&temporary);
    if error == ERROR_ACCESS_DENIED.0 || error == ERROR_SHARING_VIOLATION.0 {
        // RTSS opens the selected profile without delete sharing, which prevents replacing
        // its directory entry while the UI is running. Updating the complete profile in one
        // write is compatible with that lock; RTSS does not consume it until UpdateProfiles.
        if write_profile_in_place(path, content) {
            info!("Updated RTSS Global profile in place because RTSS blocked atomic replacement.");
            return true;
        }
    }
    warn!("Failed atomically replacing RTSS Global profile (winerr={error}).");
    false
}

/// Whether the key's value is known, and the value if the key is present
fn read_profile_value(root: &Path, key: &str) -> Option<Option<i32>> {
    let path = get_profile_path(root);
    match path.try_exists() {
        Err(e) => {
            warn!("Failed checking RTSS Global profile while reading '{key}': {e}");
            return None;
        }
        Ok(false) => return Some(None),
        Ok(true) => {}
    }
    let Ok(content) = fs::read(&path) else {
        warn!("Failed opening RTSS Global profile while reading '{key}'.");
        return None;
    };
    let Some(pos) = find_framerate_key(&content, find_framerate_body(&content), key) else {
        return Some(None);
    };
    let value = parse_profile_value(&content, pos);
    if value.is_none() {
        warn!("RTSS Global profile value '{key}' is invalid.");
        return None;
    }
    Some(value)
}

/// Whether the processes could be listed, and RTSS's ID if it runs
fn probe_process() -> (bool, Option<u32>) {
    let (ids, complete) = find_process_ids(&PROCESS_NAMES);
    let pid = ids.first().copied();
    (pid.is_some() || complete, pid)
}

fn map_sync_limiter(kind: &str) -> Option<i32> {
    match kind.to_ascii_lowercase().as_str() {
        "async" => Some(0),
        "front edge sync" | "front_edge_sync" => Some(1),
        "back edge sync" | "back_edge_sync" => Some(2),
        "nvidia reflex" | "nvidia_reflex" | "reflex" => Some(3),
        _ => None,
    }
}

/// Resolves RTSS only below a canonical, non-reparse Program Files root. A configured
/// portable/custom location is no longer safe for code loaded by the LocalSystem host, so it
/// is rejected for the conventional default.
fn resolve_root() -> PathBuf {
    let below_program_files = |relative: &Path| {
        let mut first = None;
        for name in ["PROGRAMFILES(X86)", "PROGRAMFILES", "PROGRAMW6432"] {
            let Some(base) = get_env_path(name) else {
                continue;
            };
            let Some(trusted) = get_trusted_root(&base.join(relative)) else {
                continue;
            };
            if trusted.exists() {
                return Some(trusted);
            }
            first.get_or_insert(trusted);
        }
        first
    };
    let configured = get_install_path();
    if !configured.is_empty() {
        let configured = Path::new(&configured);
        let trusted = if configured.is_absolute() {
            get_trusted_root(configured)
        } else {
            below_program_files(configured)
        };
        if let Some(trusted) = trusted {
            return trusted;
        }
        warn!(
            "Configured RTSS install path is outside a trusted, non-reparse Program Files directory; using the default installation path instead."
        );
    }
    below_program_files(Path::new("RivaTuner Statistics Server")).unwrap_or_else(|| {
        warn!("No trusted Program Files root is available for RTSS.");
        PathBuf::new()
    })
}

impl State {
    fn hooks_available(&self) -> bool {
        self.hooks.is_some() && !self.hooks_failed && ACTIVE_CALLS.load(SeqCst) == 0
    }

    fn unload_hooks(&mut self) {
        if let Some(hooks) = self.hooks
            && ACTIVE_CALLS.load(SeqCst) == 0
        {
            let _ = unsafe { FreeLibrary(hooks.module) };
            self.hooks = None;
        }
    }

    /// Runs an RTSSHooks call on a thread, abandoning it after a second
    fn call_hooks<R: Send + 'static>(
        &mut self,
        operation: &str,
        call: impl FnOnce() -> R + Send + 'static,
        mark_failed: bool,
        scheduled: Option<&mut bool>,
    ) -> Option<R> {
        let (sender, receiver) = mpsc::channel();
        ACTIVE_CALLS.fetch_add(1, SeqCst);
        let worker = thread::Builder::new().spawn(move || {
            let _ = sender.send(call());
            ACTIVE_CALLS.fetch_sub(1, SeqCst);
        });
        let worker = match worker {
            Ok(worker) => worker,
            Err(e) => {
                ACTIVE_CALLS.fetch_sub(1, SeqCst);
                error!("Unable to start RTSS hooks operation '{operation}': {e}");
                self.hooks_failed |= mark_failed;
                return None;
            }
        };
        if let Some(scheduled) = scheduled {
            *scheduled = true;
        }
        match receiver.recv_timeout(Duration::from_secs(1)) {
            Ok(result) => {
                let _ = worker.join();
                Some(result)
            }
            Err(RecvTimeoutError::Timeout) => {
                self.hooks_failed |= mark_failed;
                error!(
                    "RTSS did not respond to '{operation}' within 1 second and appears to be stalled. Try restarting RTSS to resolve the issue; continuing without RTSS hooks."
                );
                None
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = worker.join();
                error!("RTSS hooks operation '{operation}' failed with an unknown exception");
                self.hooks_failed |= mark_failed;
                None
            }
        }
    }

    fn get_flags(&mut self) -> Option<u32> {
        if !self.hooks_available() {
            return None;
        }
        let get_flags = self.hooks?.get_flags;
        self.call_hooks("GetFlags", move || unsafe { get_flags() }, true, None)
    }

    fn set_flags(
        &mut self,
        and_mask: u32,
        xor_mask: u32,
        mut scheduled: Option<&mut bool>,
        reload_profiles: bool,
    ) -> Option<u32> {
        if let Some(scheduled) = scheduled.as_deref_mut() {
            *scheduled = false;
        }
        if !self.hooks_available() {
            return None;
        }
        let hooks = self.hooks?;
        self.call_hooks(
            if reload_profiles {
                "SetFlags/LoadProfile/UpdateProfiles"
            } else {
                "SetFlags"
            },
            move || unsafe {
                let flags = (hooks.set_flags)(and_mask, xor_mask);
                if reload_profiles {
                    (hooks.load_profile)(s!("").as_ptr().cast());
                    (hooks.update_profiles)();
                }
                flags
            },
            true,
            scheduled,
        )
    }

    fn reload_profiles(&mut self, mark_failed: bool, mut scheduled: Option<&mut bool>) -> bool {
        if let Some(scheduled) = scheduled.as_deref_mut() {
            *scheduled = false;
        }
        if !self.hooks_available() {
            return false;
        }
        let Some(hooks) = self.hooks else {
            return false;
        };
        self.call_hooks(
            "LoadProfile/UpdateProfiles",
            move || unsafe {
                (hooks.load_profile)(s!("").as_ptr().cast());
                (hooks.update_profiles)();
                true
            },
            mark_failed,
            scheduled,
        )
        .unwrap_or(false)
    }

    /// None when the SDK can't take the update
    fn write_framerate_via_hooks(
        &mut self,
        root: &Path,
        limit: Option<Option<i32>>,
        denominator: Option<Option<i32>>,
        sync_limiter: Option<Option<i32>>,
    ) -> Option<bool> {
        // The SDK cannot remove a property. Use the file path for restoration of a profile
        // key that was absent before the stream.
        let hooks = self.hooks?;
        let (Some(save_profile), Some(get_property), Some(set_property)) =
            (hooks.save_profile, hooks.get_property, hooks.set_property)
        else {
            return None;
        };
        if !self.hooks_available()
            || !supports_fractional_limits(root)
            || [limit, denominator, sync_limiter].contains(&Some(None))
        {
            return None;
        }
        let values = [
            (s!("FramerateLimit"), limit.flatten()),
            (s!("FramerateLimitDenominator"), denominator.flatten()),
            (s!("SyncLimiter"), sync_limiter.flatten()),
        ]
        .map(|(name, value): (PCSTR, Option<i32>)| (name.as_ptr() as usize, value));
        self.call_hooks(
            "LoadProfile/SetProfileProperty/SaveProfile/UpdateProfiles",
            move || unsafe {
                (hooks.load_profile)(s!("").as_ptr().cast());
                for (name, value) in values {
                    if let Some(mut value) = value
                        && !set_property(name as *const c_char, (&raw mut value).cast(), 4)
                            .as_bool()
                    {
                        return false;
                    }
                }
                save_profile(s!("").as_ptr().cast());
                (hooks.update_profiles)();
                values.iter().all(|&(name, value)| {
                    let Some(value) = value else {
                        return true;
                    };
                    let mut actual = 0i32;
                    get_property(name as *const c_char, (&raw mut actual).cast(), 4).as_bool()
                        && actual == value
                })
            },
            true,
            None,
        )
    }

    /// Each value is None to leave the key alone, else Some of the value or of None to remove it
    fn write_framerate(
        &mut self,
        root: &Path,
        limit: Option<Option<i32>>,
        denominator: Option<Option<i32>>,
        sync_limiter: Option<Option<i32>>,
    ) -> bool {
        if let Some(written) =
            self.write_framerate_via_hooks(root, limit, denominator, sync_limiter)
        {
            if written {
                info!("Updated RTSS Global profile through RTSSHooks profile SDK.");
                return true;
            }
            warn!(
                "RTSSHooks profile SDK rejected the requested profile update; falling back to the profile file."
            );
        }
        if !ensure_profile_exists(root) {
            return false;
        }
        let path = get_profile_path(root);
        let Ok(mut content) = fs::read(&path) else {
            return false;
        };
        let updates = [
            (LIMIT_KEY, limit),
            (DENOMINATOR_KEY, denominator),
            (SYNC_LIMITER_KEY, sync_limiter),
        ];
        for (key, value) in updates {
            if let Some(value) = value
                && !set_framerate_key(&mut content, key, value)
            {
                warn!("RTSS Global profile has no [Framerate] section.");
                return false;
            }
        }
        write_profile_atomically(&path, &content)
    }

    fn reset_process(&mut self) {
        self.process = None;
        self.ready_pid = None;
    }

    fn wait_until_ready(&mut self) {
        let owned;
        let (handle, pid) = if let Some((process, pid)) = &self.process {
            (borrow(process), *pid)
        } else {
            let Some(pid) = probe_process().1 else {
                return;
            };
            let Ok(handle) = (unsafe {
                OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_SYNCHRONIZE, false, pid)
            }) else {
                return;
            };
            owned = own(handle);
            (borrow(&owned), pid)
        };
        if pid == 0 || self.ready_pid == Some(pid) {
            return;
        }
        let result = unsafe { WaitForInputIdle(handle, READY_TIMEOUT_MS) };
        if result == WAIT_OBJECT_0.0 {
            self.ready_pid = Some(pid);
        } else if result == WAIT_TIMEOUT.0 {
            warn!(
                "RTSS did not finish initializing within {READY_TIMEOUT_MS}ms; continuing without waiting."
            );
        } else if result == WAIT_FAILED.0 {
            warn!(
                "Unable to confirm RTSS input readiness (winerr={}).",
                get_last_error()
            );
        }
    }

    fn ensure_running(&mut self, root: &Path) -> bool {
        // The service host remains LocalSystem while RTSS itself is launched as the console
        // user. Pin the trusted root without delete sharing, then pin a signed executable
        // before consulting or starting the process so a Web UI path cannot swap the
        // directory or select user-controlled code.
        let Some((_pin, root)) = pin_trusted_root(root) else {
            return false;
        };
        let Some(executable) = find_verified_executable(&root) else {
            return false;
        };
        if let Some((process, _)) = &self.process {
            let mut code = 0;
            if unsafe { GetExitCodeProcess(borrow(process), &mut code) }.is_ok()
                && code == STILL_ACTIVE.0 as u32
            {
                self.wait_until_ready();
                return true;
            }
            self.reset_process();
        }
        if probe_process().1.is_some() {
            self.wait_until_ready();
            return true;
        }
        // The verified file handle stays open until the process has opened the image, so
        // the file can't be replaced after its verification.
        let cmd = format!("\"{}\"", executable.path.display());
        let working_dir = root.to_string_lossy();
        let launched = LAUNCH.get().map_or(std::ptr::null_mut(), |launch| unsafe {
            launch(cmd.as_str().into(), working_dir.as_ref().into())
        });
        drop(executable);
        if launched.is_null() {
            self.reset_process();
            return false;
        }
        let process = own(HANDLE(launched));
        let pid = unsafe { GetProcessId(borrow(&process)) };
        self.process = Some((process, pid));
        self.ready_pid = None;
        info!("Launched RTSS for frame limiter support");
        self.wait_until_ready();
        true
    }

    fn stop_process(&mut self) {
        if let Some((process, pid)) = &self.process {
            let mut code = 0;
            let alive = |code: &mut u32| {
                unsafe { GetExitCodeProcess(borrow(process), code) }.is_ok()
                    && *code == STILL_ACTIVE.0 as u32
            };
            if alive(&mut code) {
                if request_close(*pid) {
                    unsafe { WaitForSingleObject(borrow(process), 5000) };
                }
                if alive(&mut code) {
                    let _ = unsafe { TerminateProcess(borrow(process), 0) };
                }
            }
        }
        self.reset_process();
    }

    fn load_hooks(&mut self, root: &Path) -> bool {
        if self.hooks_available() {
            return true;
        }
        if self.hooks.is_some() || ACTIVE_CALLS.load(SeqCst) != 0 || self.hooks_failed {
            return false;
        }
        // There is no LoadLibrary-by-handle API. Hold the verified installation directory
        // without delete sharing for the full verify/load transaction, and hold each verified
        // file without write/delete sharing while the loader opens it by pathname.
        let Some((_pin, pinned)) = pin_trusted_root(root) else {
            return false;
        };
        let Some(executable) = find_verified_executable(&pinned) else {
            return false;
        };
        let load = |name: &str| -> Option<Hooks> {
            let path = pinned.join(name);
            // RTSS' executable and hook DLL must chain to the same trusted signing
            // certificate. Keep the verified DLL handle open without write/delete sharing
            // across LoadLibraryExW to close the pathname replacement race.
            let dll = open_verified_code_file(&path, Some(executable.signer))?;
            // The top-level hook uses its absolute, verified path. Resolve all transitive
            // imports only from System32 so a separately writable auxiliary DLL in the RTSS
            // directory cannot enter the SYSTEM host.
            let module =
                unsafe { LoadLibraryExW(&wide(&path), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()?;
            if !is_loaded_from(module, &dll) {
                error!(
                    "RTSS trust check rejected a loaded module identity mismatch: {}",
                    path.display()
                );
                let _ = unsafe { FreeLibrary(module) };
                return None;
            }
            type Proc = unsafe extern "system" fn() -> isize;
            let get = |name: PCSTR| unsafe { GetProcAddress(module, name) };
            let load =
                |name| get(name).map(|f| unsafe { std::mem::transmute::<Proc, LoadProfile>(f) });
            let property =
                |name| get(name).map(|f| unsafe { std::mem::transmute::<Proc, GetProperty>(f) });
            let hooks = (|| unsafe {
                Some(Hooks {
                    module,
                    load_profile: load(s!("LoadProfile"))?,
                    save_profile: load(s!("SaveProfile")),
                    get_property: property(s!("GetProfileProperty")),
                    set_property: property(s!("SetProfileProperty")),
                    update_profiles: std::mem::transmute::<Proc, UpdateProfiles>(get(s!(
                        "UpdateProfiles"
                    ))?),
                    get_flags: std::mem::transmute::<Proc, GetFlags>(get(s!("GetFlags"))?),
                    set_flags: std::mem::transmute::<Proc, SetFlags>(get(s!("SetFlags"))?),
                })
            })();
            if hooks.is_none() {
                warn!("RTSSHooks DLL missing required exports");
                let _ = unsafe { FreeLibrary(module) };
            }
            hooks
        };
        self.hooks = load("RTSSHooks64.dll").or_else(|| load("RTSSHooks.dll"));
        if self.hooks.is_none() {
            warn!("Failed to load RTSSHooks DLL from: {}", root.display());
        }
        self.hooks.is_some()
    }

    fn restore_snapshot(&mut self, snapshot: &Snapshot) -> Recovery {
        let root = resolve_root();
        if !root.exists() {
            warn!(
                "RTSS overrides: install path not found for recovery: {}",
                root.display()
            );
            return Recovery::RtssAbsent;
        }
        if !self.ensure_running(&root) {
            // Same predicate stream start already falls back on: RTSS was not running and
            // could not be started, so it is enforcing nothing.
            warn!("RTSS overrides: unable to start RTSS for recovery");
            return Recovery::RtssAbsent;
        }
        let mut hooks_loaded = false;
        let mut success = true;
        let pick = |modified: bool, value: Option<i32>| modified.then_some(value);
        let limit = pick(snapshot.limit_modified, snapshot.original_limit);
        let denominator = pick(snapshot.denominator_modified, snapshot.original_denominator);
        let sync_limiter = pick(
            snapshot.sync_limiter_modified,
            snapshot.original_sync_limiter,
        );
        if limit.is_some() || denominator.is_some() || sync_limiter.is_some() {
            if !self.write_framerate(&root, limit, denominator, sync_limiter) {
                success = false;
            } else {
                hooks_loaded = self.load_hooks(&root);
                // Keep the durable recovery file if RTSS could not acknowledge the atomic
                // profile transaction. A later process start can retry.
                if !hooks_loaded || !self.reload_profiles(true, None) {
                    success = false;
                }
            }
        }
        if snapshot.flags_modified
            && let Some(original) = snapshot.original_flags
        {
            hooks_loaded = hooks_loaded || self.load_hooks(&root);
            if hooks_loaded {
                let xor_mask = original & FLAG_LIMITER_DISABLED;
                let updated = self.set_flags(!FLAG_LIMITER_DISABLED, xor_mask, None, false);
                if updated.is_none_or(|flags| flags & FLAG_LIMITER_DISABLED != xor_mask) {
                    warn!("RTSS overrides: limiter flags restore mismatch");
                    success = false;
                }
            } else {
                warn!("RTSS overrides: unable to load hooks to restore limiter flags");
                success = false;
            }
        }
        if hooks_loaded {
            self.unload_hooks();
        }
        if success {
            Recovery::Resolved
        } else {
            Recovery::Unresolved
        }
    }

    /// Resolves any durable recovery state left by an earlier stream. The flag is whether
    /// persisted state describing a real mutation was found and dealt with.
    fn restore_recovery_file(&mut self) -> (Recovery, bool) {
        if self.recovery_file_owned {
            return (Recovery::Unresolved, false);
        }
        let Some(path) = get_recovery_path() else {
            warn!(
                "RTSS overrides: unable to resolve the recovery path; persisted state cannot be ruled out."
            );
            return (Recovery::Unresolved, false);
        };
        match path.try_exists() {
            Err(e) => {
                warn!("RTSS overrides: unable to check recovery file: {e}");
                return (Recovery::Unresolved, false);
            }
            Ok(false) => return (Recovery::Resolved, false),
            Ok(true) => {}
        }
        if ACTIVE_CALLS.load(SeqCst) != 0 {
            warn!("RTSS overrides: a late hooks operation is still active; deferring recovery.");
            return (Recovery::Unresolved, false);
        }
        let Some(snapshot) = read_recovery_file() else {
            // The file cannot describe a restorable mutation. Retaining exclusivity forever
            // would wedge the limiter, so delete it: a successful delete proves the persisted
            // state is gone.
            if !delete_recovery_file() {
                warn!(
                    "RTSS overrides: pending recovery file could not be read or deleted; retaining RTSS provider ownership."
                );
                return (Recovery::Unresolved, false);
            }
            warn!(
                "RTSS overrides: pending recovery file could not be read; discarded it and verified live RTSS instead."
            );
            return (Recovery::Resolved, true);
        };
        info!("RTSS overrides: pending recovery file detected; attempting restore");
        let restored = self.restore_snapshot(&snapshot);
        if restored != Recovery::Resolved {
            // Deliberately keep the recovery file when RTSS is absent. It is the only record
            // of the user's original Global profile values, and a later stream can still undo
            // the mutation once RTSS comes back.
            return (restored, false);
        }
        if !delete_recovery_file() {
            warn!(
                "RTSS overrides: restored the recovery snapshot, but the stale recovery file could not be deleted."
            );
        }
        (Recovery::Resolved, true)
    }

    fn retain_exclusive(&mut self, reason: &str) -> u8 {
        self.last_apply_result = RETAINED_EXCLUSIVE;
        warn!(
            "{reason} RTSS remains the exclusive frame-limiter provider to avoid a second limiter."
        );
        RETAINED_EXCLUSIVE
    }

    fn fall_back(&mut self) -> u8 {
        self.last_apply_result = SAFE_TO_FALLBACK;
        SAFE_TO_FALLBACK
    }

    fn clear_modifications(&mut self) {
        self.flags_modified = false;
        self.denominator_modified = false;
        self.limit_modified = false;
        self.sync_limiter_modified = false;
    }

    fn is_dirty(&self) -> bool {
        self.flags_modified
            || self.limit_modified
            || self.denominator_modified
            || self.sync_limiter_modified
    }

    /// Whether RTSS must stay the only limiter
    fn audit_recovery(&mut self) -> bool {
        if self.recovery_file_owned && self.last_apply_result != SAFE_TO_FALLBACK {
            self.last_apply_result = RETAINED_EXCLUSIVE;
            return true;
        }
        if ACTIVE_CALLS.load(SeqCst) == 0 {
            self.hooks_failed = false;
        }
        let retain = |state: &mut State| {
            state.last_apply_result = RETAINED_EXCLUSIVE;
            true
        };
        let clear = |state: &mut State| {
            state.last_apply_result = SAFE_TO_FALLBACK;
            false
        };
        if !self.recovery_file_owned {
            let (recovery, resolved_mutation) = self.restore_recovery_file();
            if recovery == Recovery::RtssAbsent {
                // An absent RTSS cannot be enforcing the snapshot, so hand the slot over.
                warn!(
                    "RTSS recovery audit found persisted overrides but RTSS is absent; releasing the provider slot."
                );
                return clear(self);
            }
            if recovery != Recovery::Resolved {
                return retain(self);
            }
            if !resolved_mutation {
                // Nothing was owned and nothing needed restoring, so there is no outstanding
                // mutation of our own. Probing the user's live RTSS would hand their own
                // unrelated Global limit the provider slot, and the probe's profile reload
                // would revert their unflushed RTSS edits.
                return clear(self);
            }
        }

        // A successfully restored snapshot can restore an originally active RTSS limit.
        // Before another provider is allowed, prove that the live RTSS process is absent or
        // that its limiter is synchronously confirmed disabled.
        let (known, pid) = probe_process();
        if !known {
            warn!("RTSS recovery audit could not determine whether RTSS is running.");
            return retain(self);
        }
        if pid.is_none() {
            return clear(self);
        }
        let root = resolve_root();
        let already_loaded = self.hooks_available();
        if !self.load_hooks(&root) {
            warn!("RTSS recovery audit could not load hooks to verify limiter flags.");
            return retain(self);
        }
        let unload = |state: &mut State| {
            if !already_loaded {
                state.unload_hooks();
            }
        };
        let Some(initial) = self.get_flags() else {
            unload(self);
            warn!("RTSS recovery audit could not verify limiter flags.");
            return retain(self);
        };
        if initial & FLAG_LIMITER_DISABLED != 0 {
            unload(self);
            return clear(self);
        }
        let mut scheduled = false;
        if !self.reload_profiles(true, Some(&mut scheduled)) {
            unload(self);
            warn!(
                "{}",
                if scheduled {
                    "RTSS recovery audit did not receive acknowledgement for the profile reload."
                } else {
                    "RTSS recovery audit could not schedule the profile reload."
                }
            );
            return retain(self);
        }
        let flags = self.get_flags();
        let limit = read_profile_value(&root, LIMIT_KEY);
        unload(self);
        let Some(flags) = flags else {
            warn!("RTSS recovery audit could not re-verify limiter flags after reload.");
            return retain(self);
        };
        if flags & FLAG_LIMITER_DISABLED != 0 {
            return clear(self);
        }
        let Some(limit) = limit else {
            warn!("RTSS recovery audit could not read the live Global profile limit.");
            return retain(self);
        };
        if limit.is_some_and(|limit| limit < 0) {
            warn!("RTSS recovery audit found an invalid negative Global profile limit.");
            return retain(self);
        }
        // A determined absence means RTSS definitively has no cap, which is as safe to hand
        // off as an explicit zero.
        if limit.is_none_or(|limit| limit == 0) {
            return clear(self);
        }
        warn!(
            "RTSS recovery audit found a positive live Global profile limit with its limiter enabled."
        );
        retain(self)
    }

    fn start(
        &mut self,
        enabled: bool,
        frame_limit_type: &str,
        numerator: i32,
        denominator: i32,
    ) -> u8 {
        if ACTIVE_CALLS.load(SeqCst) == 0 {
            self.hooks_failed = false;
        }
        self.last_apply_result = SAFE_TO_FALLBACK;
        let (recovery, _) = self.restore_recovery_file();
        if recovery == Recovery::Unresolved {
            // Keep the previous stream's modification flags: they still describe live state
            // that a later stop has to undo.
            return self.retain_exclusive(
                "RTSS has unresolved persisted overrides from an earlier stream.",
            );
        }
        self.clear_modifications();
        if recovery == Recovery::RtssAbsent {
            // Retaining exclusivity here would force-disable the driver limiter and leave the
            // stream with no cap at all.
            warn!(
                "RTSS has persisted overrides from an earlier stream but is no longer present; falling back to another limiter."
            );
            return self.fall_back();
        }
        if !enabled || numerator <= 0 || denominator <= 0 {
            return self.fall_back();
        }
        self.root = resolve_root();
        let root = self.root.clone();
        if !root.exists() {
            warn!("RTSS install path not found: {}", root.display());
            return self.fall_back();
        }
        if !self.ensure_running(&root) {
            warn!("RTSS is not running; refusing to report a file-only frame limit as active.");
            return self.fall_back();
        }
        let (Some(limit), Some(original_denominator), Some(sync_limiter)) = (
            read_profile_value(&root, LIMIT_KEY),
            read_profile_value(&root, DENOMINATOR_KEY),
            read_profile_value(&root, SYNC_LIMITER_KEY),
        ) else {
            return self.retain_exclusive(
                "One or more RTSS Global profile values could not be read reliably.",
            );
        };
        self.original_limit = limit;
        self.original_denominator = original_denominator;
        self.original_sync_limiter = sync_limiter;
        let limit_positive = limit.is_some_and(|limit| limit > 0);
        if !self.load_hooks(&root) {
            warn!("RTSSHooks could not be loaded; limiter state cannot be verified.");
            if limit_positive {
                return self.retain_exclusive(
                    "The running RTSS profile contains a positive frame limit whose enabled state is unknown.",
                );
            }
            return self.fall_back();
        }
        self.original_flags = self.get_flags();
        let Some(original_flags) = self.original_flags else {
            warn!(
                "RTSS limiter flags could not be read; refusing to apply an unverified profile-only limit."
            );
            if limit_positive {
                return self.retain_exclusive(
                    "The running RTSS profile contains a positive frame limit whose enabled state could not be read.",
                );
            }
            return self.fall_back();
        };

        let sync_limiter_value = map_sync_limiter(frame_limit_type);
        self.flags_modified = original_flags & FLAG_LIMITER_DISABLED != 0;
        self.limit_modified = limit != Some(numerator);
        self.denominator_modified = original_denominator != Some(denominator);
        self.sync_limiter_modified =
            sync_limiter_value.is_some() && sync_limiter != sync_limiter_value;

        if self.is_dirty() {
            // Do not alter RTSS until the original pair is recoverable after a crash.
            // Numerator and denominator must never be restored separately.
            self.recovery_file_owned = write_recovery_file(&Snapshot {
                flags_modified: self.flags_modified,
                original_flags: self.original_flags,
                denominator_modified: self.denominator_modified,
                original_denominator: self.original_denominator,
                limit_modified: self.limit_modified,
                original_limit: self.original_limit,
                sync_limiter_modified: self.sync_limiter_modified,
                original_sync_limiter: self.original_sync_limiter,
            });
            if !self.recovery_file_owned {
                error!(
                    "RTSS overrides: refusing to apply changes without a durable recovery snapshot."
                );
                let limit_may_be_active = !self.flags_modified && limit_positive;
                self.clear_modifications();
                if limit_may_be_active {
                    return self.retain_exclusive(
                        "RTSS was already limiting, but its original settings could not be persisted for recovery.",
                    );
                }
                return self.fall_back();
            }
        } else {
            self.recovery_file_owned = false;
        }

        let limit_write = self.limit_modified.then_some(Some(numerator));
        let denominator_write = self.denominator_modified.then_some(Some(denominator));
        let sync_write = self.sync_limiter_modified.then_some(sync_limiter_value);
        let writes = limit_write.is_some() || denominator_write.is_some() || sync_write.is_some();

        // Publish the requested rate before enabling the limiter flag. When the flag must
        // change, its hook call also reloads the profile so a timed-out call that completes
        // later activates the intended pair, not the old one.
        if writes && !self.write_framerate(&root, limit_write, denominator_write, sync_write) {
            if self.flags_modified {
                // The original flags still confirm the RTSS limiter is disabled; profile
                // uncertainty alone cannot create a second active limiter.
                warn!(
                    "RTSS Global profile could not be updated while its limiter remained disabled."
                );
                return self.fall_back();
            }
            return self
                .retain_exclusive("RTSS Global profile update failed after mutation began.");
        }

        if self.flags_modified {
            let mut scheduled = false;
            let updated = self.set_flags(!FLAG_LIMITER_DISABLED, 0, Some(&mut scheduled), writes);
            let Some(updated) = updated else {
                if !scheduled {
                    warn!("RTSS limiter enable was not scheduled; allowing another provider.");
                    return self.fall_back();
                }
                return self.retain_exclusive(
                    "RTSS limiter enable could not be confirmed after mutation began.",
                );
            };
            if updated & FLAG_LIMITER_DISABLED != 0 {
                warn!(
                    "RTSS confirmed that its limiter remained disabled; allowing another provider."
                );
                return self.fall_back();
            }
        }

        if writes && !self.flags_modified {
            let mut scheduled = false;
            if !self.reload_profiles(false, Some(&mut scheduled)) {
                return self.retain_exclusive(if scheduled {
                    "RTSS did not acknowledge the requested frame-limit profile reload."
                } else {
                    "The requested RTSS frame-limit profile reload was not scheduled."
                });
            }
        }

        info!(
            "RTSS applied framerate limit={} Hz (raw={numerator}, denominator={denominator})",
            crate::lossless::format_double(f64::from(numerator) / f64::from(denominator), 6)
        );
        if sync_limiter_value.is_some() && !frame_limit_type.is_empty() {
            info!("RTSS SyncLimiter applied ({frame_limit_type})");
        }
        self.last_apply_result = APPLIED;
        APPLIED
    }

    fn stop(&mut self, keep_process_running: bool) {
        let cleanup = |state: &mut State| {
            state.original_limit = None;
            state.original_sync_limiter = None;
            state.original_denominator = None;
            state.original_flags = None;
            state.last_apply_result = SAFE_TO_FALLBACK;
            state.clear_modifications();
            state.unload_hooks();
            if !keep_process_running {
                state.stop_process();
            }
        };
        if !self.is_dirty() {
            if self.recovery_file_owned {
                delete_recovery_file();
                self.recovery_file_owned = false;
            }
            cleanup(self);
            return;
        }
        if ACTIVE_CALLS.load(SeqCst) != 0 {
            // A timed-out SetFlags/reload worker may still complete. Do not race it with an
            // in-memory restore and then delete the only durable snapshot. Hand recovery to
            // the next audit after the late call has exited.
            warn!(
                "RTSS overrides: deferring stream cleanup while a late hooks operation is still active."
            );
            self.recovery_file_owned = false;
            cleanup(self);
            return;
        }

        let mut success = true;
        // Limit and LimitDenominator represent one rate. Restore every changed [Framerate]
        // key in one file replacement and reload once, so a reader never observes the old
        // numerator with the restored denominator (or the reverse). A null original value
        // removes the key rather than inventing a zero that was not present before the stream.
        let limit = self.limit_modified.then_some(self.original_limit);
        let denominator = self
            .denominator_modified
            .then_some(self.original_denominator);
        let sync_limiter = self
            .sync_limiter_modified
            .then_some(self.original_sync_limiter);
        if limit.is_some() || denominator.is_some() || sync_limiter.is_some() {
            let root = self.root.clone();
            if !self.write_framerate(&root, limit, denominator, sync_limiter)
                || !self.reload_profiles(true, None)
            {
                warn!("RTSS did not acknowledge the atomic frame-limit restore.");
                success = false;
            } else {
                info!("RTSS restored frame-limit profile values atomically.");
            }
        }

        if self.flags_modified
            && let Some(original) = self.original_flags
        {
            if self.hooks_available() {
                let xor_mask = original & FLAG_LIMITER_DISABLED;
                let updated = self.set_flags(!FLAG_LIMITER_DISABLED, xor_mask, None, false);
                if updated.is_some_and(|flags| flags & FLAG_LIMITER_DISABLED == xor_mask) {
                    info!("RTSS limiter flags restored");
                } else {
                    warn!("RTSS limiter flags restore mismatch");
                    success = false;
                }
            } else {
                // Flags have no profile-file fallback. Keep the recovery snapshot so a later
                // run can restore them after RTSS begins responding again.
                success = false;
            }
        }

        if success {
            delete_recovery_file();
        } else {
            warn!("RTSS overrides: failed to restore one or more settings");
        }
        self.recovery_file_owned = false;
        cleanup(self);
    }
}

fn request_close(pid: u32) -> bool {
    unsafe extern "system" fn close_window(window: HWND, context: LPARAM) -> BOOL {
        let (pid, signaled) = unsafe { &mut *(context.0 as *mut (u32, bool)) };
        let mut owner = 0;
        if unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) } != 0
            && owner == *pid
            && unsafe { SendNotifyMessageW(window, WM_CLOSE, WPARAM(0), LPARAM(0)) }.is_ok()
        {
            *signaled = true;
        }
        BOOL(1)
    }
    let mut context = (pid, false);
    let _ = unsafe { EnumWindows(Some(close_window), LPARAM((&raw mut context) as isize)) };
    context.1
}

/// One of SAFE_TO_FALLBACK, APPLIED and RETAINED_EXCLUSIVE
pub fn start_streaming(
    enabled: bool,
    frame_limit_type: &str,
    numerator: i32,
    denominator: i32,
) -> u8 {
    lock_state().start(enabled, frame_limit_type, numerator, denominator)
}

/// Restores the settings changed at stream start. Keeping RTSS running suits pause/resume.
pub fn stop_streaming(keep_process_running: bool) {
    lock_state().stop(keep_process_running);
}

/// Resolves any durable recovery snapshot before another limiter is enabled; true if RTSS
/// must remain the only limiter
pub fn audit_pending_recovery() -> bool {
    lock_state().audit_recovery()
}

/// Whether the latest stream start abandoned the hooks after the response deadline
pub fn are_hooks_stalled() -> bool {
    lock_state().hooks_failed
}

/// Starts RTSS ahead of a game launch so its hooks attach before the game starts
pub fn warm_up() -> bool {
    let mut state = lock_state();
    state.root = resolve_root();
    let root = state.root.clone();
    if !root.exists() {
        warn!("RTSS install path not found: {}", root.display());
        return false;
    }
    state.ensure_running(&root)
}

pub fn is_process_running() -> bool {
    probe_process().1.is_some()
}

/// Has no side effects
pub fn get_status() -> Status {
    let _state = lock_state();
    let root = resolve_root();
    let path_exists = root.exists();
    let hooks_found = path_exists
        && (root.join("RTSSHooks64.dll").exists() || root.join("RTSSHooks.dll").exists());
    let trust_valid = hooks_found && is_installation_trusted(&root);
    Status {
        resolved_path: root.to_string_lossy().into_owned(),
        path_exists,
        hooks_found,
        trust_valid,
        profile_found: path_exists && get_profile_path(&root).exists(),
        can_bootstrap_profile: trust_valid,
        process_running: is_process_running(),
    }
}

/// The frame limiter's status, with a message hinting at the action it needs. limiter is the
/// platform's: {enabled, configured_provider, active_provider, nvidia_available, nvcp_ready,
/// disable_vsync}.
pub fn describe(mut limiter: Value) -> Value {
    let rtss = get_status();
    let rtss_available = get_status().is_configured();
    let flag = |key: &str| limiter[key].as_bool().unwrap_or(false);
    let enabled = flag("enabled");
    let nvidia_available = flag("nvidia_available");
    let nvcp_ready = flag("nvcp_ready");
    let disable_vsync = flag("disable_vsync");
    let nv_overrides_supported = nvidia_available && nvcp_ready;
    let configured = limiter["configured_provider"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let active = limiter["active_provider"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let prefer_rtss = configured == "rtss" || configured == "auto";

    let mut segments: Vec<String> = Vec::new();
    if enabled {
        if active == "nvidia-control-panel" {
            segments.push("NVIDIA Control Panel frame limiter active (not recommended; it cannot guarantee perfect frame pacing).".into());
        } else if active == "rtss" {
            segments.push("RTSS frame limiter active for this stream.".into());
        } else if configured == "nvidia-control-panel" {
            segments.push(if !nvidia_available {
                "No NVIDIA GPU detected. Switch to RTSS or install NVIDIA drivers.".into()
            } else if !nvcp_ready {
                "NVIDIA Control Panel integration unavailable (NvAPI not ready).".into()
            } else {
                "NVIDIA Control Panel limiter selected (not recommended). Sunshine recommends RTSS for smoother pacing.".into()
            });
        } else if prefer_rtss {
            if !rtss.path_exists {
                segments.push("RTSS not found at the resolved path. Install RTSS for the smoothest streaming experience.".into());
            } else if !rtss.hooks_found {
                segments.push(
                    "RTSSHooks DLL not found. Reinstall RTSS to restore frame limiter support."
                        .into(),
                );
            } else if !rtss.trust_valid {
                segments.push("RTSS is outside a protected Program Files installation, is user-writable, or failed signature validation. Reinstall RTSS under Program Files.".into());
            } else {
                let name = if configured == "rtss" { "RTSS" } else { "Auto" };
                segments.push(format!(
                    "Frame limiter configured for {name}; awaiting next stream."
                ));
                if !rtss.process_running {
                    segments.push(
                        "Sunshine will launch RTSS automatically when streaming starts.".into(),
                    );
                }
                if !rtss.profile_found && rtss.can_bootstrap_profile {
                    segments.push("Sunshine will refresh RTSS configuration automatically on the next stream.".into());
                }
            }
        } else {
            segments.push("Frame limiter enabled but no provider applied.".into());
        }
    } else {
        segments.push("Frame limiter disabled; enable in settings to activate.".into());
    }
    if prefer_rtss {
        segments.push("RTSS provides the smoothest pacing; NVIDIA's limiter is not recommended because it cannot guarantee perfect frame pacing.".into());
    } else if configured == "nvidia-control-panel" {
        segments.push("Sunshine recommends installing RTSS for the smoothest streaming experience; NVIDIA's limiter is not recommended because it cannot guarantee perfect frame pacing.".into());
    }
    if disable_vsync {
        if nv_overrides_supported {
            segments.push(
                "NVIDIA overrides ready: Sunshine will force VSYNC off during streams.".into(),
            );
        } else if nvidia_available && !nvcp_ready {
            segments.push("NvAPI unavailable; Sunshine will fall back to forcing the highest available refresh rate during streams.".into());
        } else if !nvidia_available {
            segments.push("No NVIDIA GPU detected; Sunshine will force the highest available refresh rate during streams as a best-effort VSYNC workaround.".into());
        }
    }

    let fields = [
        ("rtss_available", json!(rtss_available)),
        ("disable_vsync_ullm", json!(disable_vsync)),
        ("nv_overrides_supported", json!(nv_overrides_supported)),
        ("configured_path", json!(get_install_path())),
        ("path_configured", json!(!get_install_path().is_empty())),
        ("resolved_path", json!(rtss.resolved_path)),
        ("path_exists", json!(rtss.path_exists)),
        ("hooks_found", json!(rtss.hooks_found)),
        ("trust_valid", json!(rtss.trust_valid)),
        ("profile_found", json!(rtss.profile_found)),
        ("can_bootstrap_profile", json!(rtss.can_bootstrap_profile)),
        ("process_running", json!(rtss.process_running)),
        ("message", json!(segments.join(" "))),
    ];
    for (key, value) in fields {
        limiter[key] = value;
    }
    limiter
}
