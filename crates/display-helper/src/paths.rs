//! Snapshot, state and log locations, the private SYSTEM snapshot directory and the singleton;
//! compatible with what older releases saved

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread::sleep;
use std::time::Duration;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
    ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, GetLastError, HANDLE, HLOCAL, LocalFree, WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
    SE_FILE_OBJECT, SE_OBJECT_TYPE, SE_REGISTRY_KEY,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
    CONTAINER_INHERIT_ACE, CheckTokenMembership, CreateWellKnownSid, DACL_SECURITY_INFORMATION,
    EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorControl, IsValidAcl,
    OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateFileW, DeleteFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FileAttributeTagInfo, GetFileAttributesW, GetFileInformationByHandleEx,
    INVALID_FILE_ATTRIBUTES, OPEN_EXISTING, READ_CONTROL, RemoveDirectoryW,
};
use windows::Win32::System::Com::{CoCreateGuid, StringFromGUID2};
use windows::Win32::System::Console::GetConsoleWindow;
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_ALL_ACCESS, KEY_CREATE_SUB_KEY, KEY_QUERY_VALUE, KEY_SET_VALUE,
    KEY_WOW64_64KEY, REG_CREATED_NEW_KEY, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_OPTION_VOLATILE,
    REG_QWORD, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, GetCurrentProcessId, GetProcessTimes, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{CSIDL_APPDATA, CSIDL_COMMON_APPDATA, SHGetFolderPathW};
use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};
use windows::core::{PCWSTR, w};

use display::api::to_wide;

pub fn is_running_as_system() -> bool {
    let mut sid = [0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut size = sid.len() as u32;
    let sid = PSID(sid.as_mut_ptr().cast());
    if unsafe { CreateWellKnownSid(WinLocalSystemSid, None, Some(sid), &mut size) }.is_err() {
        return false;
    }
    let mut member = false.into();
    unsafe { CheckTokenMembership(None, sid, &mut member) }.is_ok() && member.as_bool()
}

struct WellKnownSids {
    system: [u8; SECURITY_MAX_SID_SIZE as usize],
    administrators: [u8; SECURITY_MAX_SID_SIZE as usize],
}

impl WellKnownSids {
    fn create() -> Option<Self> {
        let mut sids = Self {
            system: [0; SECURITY_MAX_SID_SIZE as usize],
            administrators: [0; SECURITY_MAX_SID_SIZE as usize],
        };
        let (mut a, mut b) = (sids.system.len() as u32, sids.administrators.len() as u32);
        unsafe {
            CreateWellKnownSid(
                WinLocalSystemSid,
                None,
                Some(PSID(sids.system.as_mut_ptr().cast())),
                &mut a,
            )
            .ok()?;
            CreateWellKnownSid(
                WinBuiltinAdministratorsSid,
                None,
                Some(PSID(sids.administrators.as_mut_ptr().cast())),
                &mut b,
            )
            .ok()?;
        }
        Some(sids)
    }

    fn system(&self) -> PSID {
        PSID(self.system.as_ptr().cast_mut().cast())
    }

    fn administrators(&self) -> PSID {
        PSID(self.administrators.as_ptr().cast_mut().cast())
    }
}

/// Only allow-ACEs granting full access to SYSTEM and Administrators, both present
fn is_private_system_dacl(
    dacl: *mut ACL,
    sids: &WellKnownSids,
    required_access: u32,
    require_inheritance: bool,
) -> bool {
    if dacl.is_null() || !unsafe { IsValidAcl(dacl) }.as_bool() {
        return false;
    }
    let mut info = ACL_SIZE_INFORMATION::default();
    if unsafe {
        GetAclInformation(
            dacl,
            (&raw mut info).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    }
    .is_err()
    {
        return false;
    }
    let (mut system, mut administrators) = (false, false);
    for index in 0..info.AceCount {
        let mut ace: *mut c_void = std::ptr::null_mut();
        if unsafe { GetAce(dacl, index, &mut ace) }.is_err() || ace.is_null() {
            return false;
        }
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        // ACCESS_ALLOWED_ACE_TYPE
        if header.AceType != 0 {
            return false;
        }
        let allowed = ace.cast::<ACCESS_ALLOWED_ACE>();
        let mask = unsafe { (*allowed).Mask };
        let sid = PSID(unsafe { &raw mut (*allowed).SidStart }.cast());
        let inherit = (OBJECT_INHERIT_ACE.0 | CONTAINER_INHERIT_ACE.0) as u8;
        if mask & required_access != required_access
            || (require_inheritance && header.AceFlags & inherit != inherit)
        {
            return false;
        }
        if unsafe { EqualSid(sid, sids.system()) }.is_ok() {
            system = true;
        } else if unsafe { EqualSid(sid, sids.administrators()) }.is_ok() {
            administrators = true;
        } else {
            return false;
        }
    }
    system && administrators
}

/// Owned by SYSTEM or Administrators with a private DACL, protected when asked
fn is_trusted_security(
    handle: HANDLE,
    kind: SE_OBJECT_TYPE,
    require_protected: bool,
    access: u32,
    inheritance: bool,
) -> bool {
    let mut owner = PSID::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let status = unsafe {
        GetSecurityInfo(
            handle,
            kind,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            Some(&mut descriptor),
        )
    };
    let trusted = (|| {
        if status != ERROR_SUCCESS || owner.is_invalid() || descriptor.is_invalid() {
            return false;
        }
        let Some(sids) = WellKnownSids::create() else {
            return false;
        };
        if unsafe { EqualSid(owner, sids.system()) }.is_err()
            && unsafe { EqualSid(owner, sids.administrators()) }.is_err()
        {
            return false;
        }
        if require_protected {
            let (mut control, mut revision) = (0, 0);
            if unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) }
                .is_err()
                || control & SE_DACL_PROTECTED.0 == 0
            {
                return false;
            }
        }
        is_private_system_dacl(dacl, &sids, access, inheritance)
    })();
    if !descriptor.is_invalid() {
        unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    }
    trusted
}

fn is_trusted_system_object(path: &Path, require_protected: bool) -> bool {
    let wide = to_wide(&path.to_string_lossy());
    let attributes = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if attributes == INVALID_FILE_ATTRIBUTES {
        return false;
    }
    let directory = attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
    let mut flags = FILE_FLAG_OPEN_REPARSE_POINT;
    if directory {
        flags |= FILE_FLAG_BACKUP_SEMANTICS;
    }
    let Ok(handle) = (unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            READ_CONTROL.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            flags,
            None,
        )
    }) else {
        return false;
    };
    let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
    let reparse = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileAttributeTagInfo,
            (&raw mut tag).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    }
    .is_err()
        || tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
    let trusted = !reparse
        && is_trusted_security(
            handle,
            SE_FILE_OBJECT,
            require_protected,
            FILE_ALL_ACCESS.0,
            directory,
        );
    let _ = unsafe { CloseHandle(handle) };
    trusted
}

struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

impl SecurityDescriptor {
    fn from_sddl(sddl: PCWSTR) -> Option<Self> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl,
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .ok()?;
        Some(Self(descriptor))
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

fn create_private_system_directory(path: &Path) -> Result<(), bool> {
    let descriptor =
        SecurityDescriptor::from_sddl(w!("O:SYG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"))
            .ok_or(false)?;
    let attributes = descriptor.attributes();
    let wide = to_wide(&path.to_string_lossy());
    if let Err(e) = unsafe { CreateDirectoryW(PCWSTR(wide.as_ptr()), Some(&attributes)) } {
        return Err(e.code() == ERROR_ALREADY_EXISTS.to_hresult());
    }
    if is_trusted_system_object(path, true) {
        Ok(())
    } else {
        Err(false)
    }
}

fn remove_untrusted_snapshot_objects(root: &Path) -> bool {
    for name in [
        "display_golden_restore.json",
        "display_golden_restore_status.json",
        "display_session_current.json",
        "display_session_previous.json",
        "vibeshine_state.json",
    ] {
        let path = root.join(name);
        let wide = to_wide(&path.to_string_lossy());
        if unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) } == INVALID_FILE_ATTRIBUTES {
            let error = unsafe { GetLastError() };
            if error == ERROR_FILE_NOT_FOUND || error == ERROR_PATH_NOT_FOUND {
                continue;
            }
            return false;
        }
        if !is_trusted_system_object(&path, false)
            && unsafe { DeleteFileW(PCWSTR(wide.as_ptr())) }.is_err()
        {
            return false;
        }
    }
    true
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn is_trusted_locator_key(key: HKEY) -> bool {
    is_trusted_security(
        HANDLE(key.0),
        SE_REGISTRY_KEY,
        true,
        KEY_ALL_ACCESS.0,
        false,
    )
}

const LOCATOR_SDDL: PCWSTR = w!("O:SYG:SYD:P(A;;KA;;;SY)(A;;KA;;;BA)");

fn open_locator_key() -> Option<Key> {
    let descriptor = SecurityDescriptor::from_sddl(LOCATOR_SDDL)?;
    let attributes = descriptor.attributes();
    let mut key = HKEY::default();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Nonary\Vibeshine\DisplayHelper"),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_QUERY_VALUE
                | KEY_SET_VALUE
                | KEY_CREATE_SUB_KEY
                | windows::Win32::System::Registry::REG_SAM_FLAGS(READ_CONTROL.0)
                | KEY_WOW64_64KEY,
            Some(&attributes),
            &mut key,
            None,
        )
    };
    if status != ERROR_SUCCESS || key.is_invalid() {
        return None;
    }
    let key = Key(key);
    is_trusted_locator_key(key.0).then_some(key)
}

fn get_process_creation_time(process: HANDLE) -> Option<u64> {
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;
    Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

/// The volatile Initialization subkey, created only if it didn't exist, holding our PID
fn try_acquire_initialization_lock(locator: &Key) -> Option<Key> {
    let descriptor = SecurityDescriptor::from_sddl(LOCATOR_SDDL)?;
    let attributes = descriptor.attributes();
    let mut key = HKEY::default();
    let mut disposition = Default::default();
    let status = unsafe {
        RegCreateKeyExW(
            locator.0,
            w!("Initialization"),
            None,
            PCWSTR::null(),
            REG_OPTION_VOLATILE,
            KEY_QUERY_VALUE
                | KEY_SET_VALUE
                | windows::Win32::System::Registry::REG_SAM_FLAGS(READ_CONTROL.0)
                | windows::Win32::System::Registry::REG_SAM_FLAGS(
                    windows::Win32::Storage::FileSystem::DELETE.0,
                ),
            Some(&attributes),
            &mut key,
            Some(&mut disposition),
        )
    };
    if status != ERROR_SUCCESS || key.is_invalid() {
        return None;
    }
    let key = Key(key);
    if disposition != REG_CREATED_NEW_KEY || !is_trusted_locator_key(key.0) {
        return None;
    }
    let pid = unsafe { GetCurrentProcessId() };
    let created = get_process_creation_time(unsafe { GetCurrentProcess() });
    let written = created.is_some_and(|created| unsafe {
        RegSetValueExW(
            key.0,
            w!("OwnerPid"),
            None,
            REG_DWORD,
            Some(&pid.to_le_bytes()),
        ) == ERROR_SUCCESS
            && RegSetValueExW(
                key.0,
                w!("OwnerCreationTime"),
                None,
                REG_QWORD,
                Some(&created.to_le_bytes()),
            ) == ERROR_SUCCESS
    });
    if !written {
        drop(key);
        let _ = unsafe { RegDeleteKeyW(locator.0, w!("Initialization")) };
        return None;
    }
    Some(key)
}

fn query_value<const N: usize>(key: HKEY, name: PCWSTR, kind: REG_VALUE_TYPE) -> Option<[u8; N]> {
    let mut value = [0u8; N];
    let mut actual = REG_VALUE_TYPE::default();
    let mut size = N as u32;
    (unsafe {
        RegQueryValueExW(
            key,
            name,
            None,
            Some(&mut actual),
            Some(value.as_mut_ptr()),
            Some(&mut size),
        )
    } == ERROR_SUCCESS
        && actual == kind
        && size as usize == N)
        .then_some(value)
}

/// The open lock key (to delete while still holding it) and whether its owner is alive
fn inspect_initializer(locator: &Key) -> (Option<Key>, bool) {
    let mut key = HKEY::default();
    if unsafe {
        RegOpenKeyExW(
            locator.0,
            w!("Initialization"),
            None,
            KEY_QUERY_VALUE | windows::Win32::System::Registry::REG_SAM_FLAGS(READ_CONTROL.0),
            &mut key,
        )
    } != ERROR_SUCCESS
        || key.is_invalid()
    {
        return (None, false);
    }
    let key = Key(key);
    if !is_trusted_locator_key(key.0) {
        return (Some(key), true);
    }
    let pid = query_value::<4>(key.0, w!("OwnerPid"), REG_DWORD)
        .map(u32::from_le_bytes)
        .filter(|&p| p != 0);
    let created = query_value::<8>(key.0, w!("OwnerCreationTime"), REG_QWORD)
        .map(u64::from_le_bytes)
        .filter(|&t| t != 0);
    let (Some(pid), Some(created)) = (pid, created) else {
        return (Some(key), false);
    };
    let Ok(process) = (unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        )
    }) else {
        let denied = unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
        return (Some(key), denied);
    };
    let running = unsafe { WaitForSingleObject(process, 0) } == WAIT_TIMEOUT;
    let same = get_process_creation_time(process) == Some(created);
    let _ = unsafe { CloseHandle(process) };
    (Some(key), running && same)
}

fn is_snapshot_directory_basename(name: &str) -> bool {
    if name == "Sunshine" {
        return true;
    }
    let Some(guid) = name.strip_prefix("Sunshine-State-") else {
        return false;
    };
    guid.len() == 38
        && guid.chars().enumerate().all(|(index, c)| match index {
            0 => c == '{',
            37 => c == '}',
            9 | 14 | 19 | 24 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

fn read_locator(key: &Key) -> Option<String> {
    let mut kind = REG_VALUE_TYPE::default();
    let mut size = 0u32;
    if unsafe {
        RegQueryValueExW(
            key.0,
            w!("SnapshotDirectory"),
            None,
            Some(&mut kind),
            None,
            Some(&mut size),
        )
    } != ERROR_SUCCESS
        || kind != REG_SZ
        || !(2..=512).contains(&size)
        || !size.is_multiple_of(2)
    {
        return None;
    }
    let mut value = vec![0u16; size as usize / 2];
    if unsafe {
        RegQueryValueExW(
            key.0,
            w!("SnapshotDirectory"),
            None,
            Some(&mut kind),
            Some(value.as_mut_ptr().cast()),
            Some(&mut size),
        )
    } != ERROR_SUCCESS
        || value.last() != Some(&0)
    {
        return None;
    }
    value.pop();
    if value.contains(&0) {
        return None;
    }
    let name = String::from_utf16(&value).ok()?;
    is_snapshot_directory_basename(&name).then_some(name)
}

fn write_locator(key: &Key, name: &str) -> bool {
    if !is_snapshot_directory_basename(name) {
        return false;
    }
    let bytes: Vec<u8> = to_wide(name).iter().flat_map(|c| c.to_le_bytes()).collect();
    unsafe {
        RegSetValueExW(key.0, w!("SnapshotDirectory"), None, REG_SZ, Some(&bytes)) == ERROR_SUCCESS
    }
}

fn validated_locator_path(program_data: &Path, key: &Key) -> Option<PathBuf> {
    let path = program_data.join(read_locator(key)?);
    (is_trusted_system_object(&path, true) && remove_untrusted_snapshot_objects(&path))
        .then_some(path)
}

fn create_random_private_dir(program_data: &Path, key: &Key) -> Option<PathBuf> {
    for _ in 0..32 {
        let guid = unsafe { CoCreateGuid() }.ok()?;
        let mut text = [0u16; 40];
        if unsafe { StringFromGUID2(&guid, &mut text) } != 39 {
            return None;
        }
        let name = format!("Sunshine-State-{}", String::from_utf16_lossy(&text[..38]));
        let path = program_data.join(&name);
        match create_private_system_directory(&path) {
            Err(true) => continue,
            Err(false) => return None,
            Ok(()) => {}
        }
        if !write_locator(key, &name) {
            let wide = to_wide(&path.to_string_lossy());
            let _ = unsafe { RemoveDirectoryW(PCWSTR(wide.as_ptr())) };
            return None;
        }
        // A concurrent initializer may have published another directory
        return validated_locator_path(program_data, key);
    }
    None
}

fn get_folder(csidl: u32) -> Option<PathBuf> {
    let mut buffer = [0u16; 260];
    unsafe { SHGetFolderPathW(None, csidl as i32, None, 0, &mut buffer) }.ok()?;
    let length = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(PathBuf::from(String::from_utf16_lossy(&buffer[..length])))
}

static PRIVATE_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// ProgramData's private SYSTEM snapshot directory, named by a registry locator
fn private_system_snapshot_dir() -> Option<PathBuf> {
    let mut cached = PRIVATE_DIR.lock().unwrap();
    if cached.is_some() {
        return cached.clone();
    }
    let program_data = get_folder(CSIDL_COMMON_APPDATA)?;
    let key = open_locator_key()?;
    *cached = validated_locator_path(&program_data, &key);
    for _ in 0..2 {
        if cached.is_some() {
            break;
        }
        for _ in 0..100 {
            if let Some(lock) = try_acquire_initialization_lock(&key) {
                // A prior initializer may have published just before releasing its lock
                *cached = validated_locator_path(&program_data, &key);
                if cached.is_none() {
                    // Only reuse an exactly private legacy directory, never repair a hostile one
                    let legacy = program_data.join("Sunshine");
                    if is_trusted_system_object(&legacy, true)
                        && remove_untrusted_snapshot_objects(&legacy)
                        && write_locator(&key, "Sunshine")
                    {
                        *cached = validated_locator_path(&program_data, &key);
                    }
                }
                if cached.is_none() {
                    *cached = create_random_private_dir(&program_data, &key);
                }
                drop(lock);
                let _ = unsafe { RegDeleteKeyW(key.0, w!("Initialization")) };
                break;
            }
            sleep(Duration::from_millis(50));
            *cached = validated_locator_path(&program_data, &key);
            if cached.is_some() {
                break;
            }
        }
        if cached.is_some() {
            break;
        }
        let (stale, active) = inspect_initializer(&key);
        if active {
            break;
        }
        // Deleting while the observed key is still open keeps a replacement lock from being
        // deleted through an ABA race
        if stale.is_some() {
            let _ = unsafe { RegDeleteKeyW(key.0, w!("Initialization")) };
        }
    }
    cached.clone()
}

pub fn restore_state_file_from_command_line() -> Option<PathBuf> {
    std::env::args()
        .skip(1)
        .filter_map(|arg| {
            arg.strip_prefix("--restore-state-file=")
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
        })
        .next_back()
}

/// Quoted by the Windows argv rules, trailing backslashes included
fn quote_argument(argument: &str) -> String {
    let mut quoted = String::from("\"");
    let mut backslashes = 0;
    for c in argument.chars() {
        if c == '\\' {
            backslashes += 1;
            continue;
        }
        quoted.push_str(&"\\".repeat(backslashes * if c == '"' { 2 } else { 1 }));
        if c == '"' {
            quoted.push('\\');
        }
        quoted.push(c);
        backslashes = 0;
    }
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    quoted
}

pub fn restore_task_arguments() -> String {
    let mut arguments = String::from("--restore");
    if let Some(state_file) = restore_state_file_from_command_line() {
        arguments.push(' ');
        arguments.push_str(&quote_argument(&format!(
            "--restore-state-file={}",
            state_file.display()
        )));
    }
    arguments
}

/// False when another instance holds the singleton mutex; the handle stays open for our lifetime
pub fn ensure_single_instance() -> bool {
    let create = |name| unsafe { CreateMutexW(None, false, name) };
    let mutex = match create(w!(r"Global\SunshineDisplayHelper")) {
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
            create(w!(r"Local\SunshineDisplayHelper"))
        }
        other => other,
    };
    if mutex.is_err() {
        return true;
    }
    let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    !exists
}

pub fn hide_console_window() {
    let console = unsafe { GetConsoleWindow() };
    if !console.is_invalid() {
        let _ = unsafe { ShowWindow(console, SW_HIDE) };
    }
}

fn create_dir(path: PathBuf) -> PathBuf {
    let _ = std::fs::create_dir_all(&path);
    path
}

/// Roaming AppData's Sunshine directory, or a fallback
pub fn compute_log_dir() -> PathBuf {
    if let Some(appdata) = get_folder(CSIDL_APPDATA) {
        return create_dir(appdata.join("Sunshine"));
    }
    if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
        return create_dir(PathBuf::from(appdata).join("Sunshine"));
    }
    let temp = std::env::temp_dir();
    if !temp.as_os_str().is_empty() {
        return create_dir(temp.join("Sunshine"));
    }
    create_dir(PathBuf::from(".").join("Sunshine"))
}

/// The private ProgramData directory as SYSTEM (empty when unavailable), else the log directory
pub fn compute_snapshot_dir() -> PathBuf {
    if is_running_as_system() {
        return private_system_snapshot_dir().unwrap_or_default();
    }
    compute_log_dir()
}

pub struct SnapshotPaths {
    pub golden: PathBuf,
    pub golden_status: PathBuf,
    pub current: PathBuf,
    pub previous: PathBuf,
}

pub fn make_snapshot_paths(root: &Path) -> SnapshotPaths {
    SnapshotPaths {
        golden: root.join("display_golden_restore.json"),
        golden_status: root.join("display_golden_restore_status.json"),
        current: root.join("display_session_current.json"),
        previous: root.join("display_session_previous.json"),
    }
}

pub fn executable_config_search_roots() -> Vec<PathBuf> {
    let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_owned))
    else {
        return Vec::new();
    };
    let parent = dir.parent().map(Path::to_owned).unwrap_or_default();
    vec![dir.join("config"), parent.join("config"), parent]
}

pub fn snapshot_search_roots() -> Vec<PathBuf> {
    let mut roots = vec![compute_log_dir()];
    if is_running_as_system() {
        roots.extend(private_system_snapshot_dir());
    }
    roots.extend(executable_config_search_roots());
    let mut unique: Vec<PathBuf> = Vec::new();
    for root in roots {
        if !root.as_os_str().is_empty() && !unique.contains(&root) {
            unique.push(root);
        }
    }
    unique
}

/// display_restore_prefer_golden from a state file or its backup; a readable primary is
/// authoritative even without a valid value
fn read_boot_restore_prefer_golden(state_file: &Path) -> Option<bool> {
    let mut backup = state_file.as_os_str().to_owned();
    backup.push(".bak");
    for path in [state_file.to_owned(), PathBuf::from(backup)] {
        let Ok(text) = std::fs::read(&path) else {
            continue;
        };
        let Ok(serde_json::Value::Object(state)) =
            serde_json::from_slice::<serde_json::Value>(&text)
        else {
            continue;
        };
        let Some(serde_json::Value::Object(root)) = state.get("root") else {
            continue;
        };
        return Some(match root.get("display_restore_prefer_golden") {
            Some(serde_json::Value::Bool(value)) => *value,
            Some(serde_json::Value::String(value)) if value == "false" => false,
            _ => true,
        });
    }
    None
}

/// The host's golden-first restore policy, true by default
pub fn load_boot_restore_prefer_golden(snapshot_roots: &[PathBuf]) -> bool {
    if let Some(state_file) = restore_state_file_from_command_line() {
        // A custom state path must never read another host's policy
        return read_boot_restore_prefer_golden(&state_file).unwrap_or(true);
    }
    executable_config_search_roots()
        .iter()
        .chain(snapshot_roots)
        .find_map(|root| read_boot_restore_prefer_golden(&root.join("vibeshine_state.json")))
        .unwrap_or(true)
}
