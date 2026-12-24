use std::ffi::{OsString, c_void};
use std::net::IpAddr;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};

use log::{debug, error, info, warn};
use serde_json::{Map, Value};
use windows::Win32::Foundation::GENERIC_ALL;
use windows::Win32::Foundation::{
    ERROR_BUFFER_OVERFLOW, ERROR_FILE_NOT_FOUND, ERROR_INVALID_ACL, ERROR_INVALID_NAME, ERROR_NO_MORE_FILES, ERROR_NO_TOKEN,
    ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, GetLastError, HANDLE, HLOCAL, LocalFree, SetLastError,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, EXPLICIT_ACCESS_W, GetNamedSecurityInfoW, SE_FILE_OBJECT, SET_ACCESS,
    SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_GROUP, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN,
    TRUSTEE_IS_USER, TRUSTEE_TYPE, TRUSTEE_W,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_FLAGS, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
    AdjustTokenPrivileges, CONTAINER_INHERIT_ACE, CheckTokenMembership, CopySid,
    CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation,
    GetSecurityDescriptorControl, GetTokenInformation, ImpersonateLoggedOnUser, ImpersonateSelf, IsValidSid,
    LookupPrivilegeValueW, NO_INHERITANCE, OBJECT_INHERIT_ACE, OBJECT_SECURITY_INFORMATION,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    RevertToSelf, SE_DACL_PROTECTED, SE_PRIVILEGE_ENABLED, SECURITY_MAX_SID_SIZE, SecurityImpersonation,
    SUB_CONTAINERS_AND_OBJECTS_INHERIT, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION_TYPE,
    TOKEN_LINKED_TOKEN, TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_USER, TokenElevationType,
    TokenElevationTypeDefault, TokenElevationTypeLimited, TokenLinkedToken, TokenUser,
    UNPROTECTED_DACL_SECURITY_INFORMATION, WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid,
    WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ALL_ACCESS, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAGS_AND_ATTRIBUTES, GetFileAttributesW, INVALID_FILE_ATTRIBUTES, SetFileAttributesW,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
    GetThreadDesktop, GetUserObjectInformationW, HDESK, OpenInputDesktop, UOI_NAME,
};
use windows::Win32::System::SystemInformation::{
    ComputerNameDnsHostname, GetComputerNameExW, OSVERSIONINFOW,
};
use windows::Win32::NetworkManagement::IpHelper::{
    GET_ADAPTERS_ADDRESSES_FLAGS, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6,
};
use windows::Win32::System::Console::GetConsoleWindow;
use windows::Win32::System::Environment::GetCommandLineW;
use windows::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, GetCurrentProcess, GetCurrentThread,
    GetCurrentThreadId, OpenProcessToken, OpenThreadToken, PROCESS_INFORMATION, STARTUPINFOW,
    SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_HIGHEST,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use crate::WriteBytes;

pub fn own(handle: HANDLE) -> OwnedHandle {
    unsafe { OwnedHandle::from_raw_handle(handle.0) }
}

pub fn borrow(handle: &OwnedHandle) -> HANDLE {
    HANDLE(std::os::windows::io::AsRawHandle::as_raw_handle(handle))
}

/// Like GetEnvironmentVariableW: none for an unset or empty variable
pub fn get_env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// The non-elevated token of the active console session's user
pub fn get_user_token(log: bool) -> Option<OwnedHandle> {
    query_user_token(log).map(|(token, _)| token)
}

/// The console user's token, its linked administrator token when UAC limits it
pub fn get_elevated_user_token() -> Option<OwnedHandle> {
    let (token, elevation) = query_user_token(true)?;
    if elevation == TokenElevationTypeDefault && !is_admin(&token) {
        warn!(
            "This command requires elevation and the current user account logged in does not have administrator rights. For security reasons Sunshine will retain the same access level as the current user and will not elevate it."
        );
    }
    if elevation != TokenElevationTypeLimited {
        return Some(token);
    }
    let mut linked = TOKEN_LINKED_TOKEN::default();
    let mut size = 0;
    if unsafe {
        GetTokenInformation(
            borrow(&token),
            TokenLinkedToken,
            Some((&raw mut linked).cast()),
            size_of::<TOKEN_LINKED_TOKEN>() as u32,
            &mut size,
        )
    }
    .is_err()
    {
        error!(
            "Retrieving linked token information failed: {}",
            unsafe { GetLastError() }.0
        );
        return None;
    }
    Some(own(linked.LinkedToken))
}

/// The SID of the token's user as a string
pub fn get_token_user_sid(token: &OwnedHandle) -> windows::core::Result<String> {
    let mut buffer = [0u64; (SECURITY_MAX_SID_SIZE as usize + size_of::<TOKEN_USER>()) / 8 + 2];
    let mut length = 0;
    let mut text = PWSTR::null();
    unsafe {
        GetTokenInformation(
            borrow(token),
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(&buffer) as u32,
            &mut length,
        )?;
        let user = (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        ConvertSidToStringSidW(user, &mut text)?;
        let sid = text.to_string();
        LocalFree(Some(HLOCAL(text.0.cast())));
        Ok(sid?)
    }
}

fn is_admin(token: &OwnedHandle) -> bool {
    let mut sid = [0u8; 68];
    let mut size = sid.len() as u32;
    let psid = PSID(sid.as_mut_ptr().cast());
    if let Err(e) =
        unsafe { CreateWellKnownSid(WinBuiltinAdministratorsSid, None, Some(psid), &mut size) }
    {
        error!(
            "Unable to allocate SID to check administrative access: {}",
            e.code().0 & 0xFFFF
        );
        return false;
    }
    let mut member = windows::core::BOOL(0);
    if let Err(e) = unsafe { CheckTokenMembership(Some(borrow(token)), psid, &mut member) } {
        error!(
            "Failed to verify token membership for administrative access: {}",
            e.code().0 & 0xFFFF
        );
        return false;
    }
    member.as_bool()
}

pub fn has_active_console_session() -> bool {
    (unsafe { WTSGetActiveConsoleSessionId() }) != 0xFFFF_FFFF
}

fn query_user_token(log: bool) -> Option<(OwnedHandle, TOKEN_ELEVATION_TYPE)> {
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    if session == 0xFFFF_FFFF {
        if log {
            warn!(
                "There isn't an active user session, therefore it is not possible to execute commands under the users profile."
            );
        }
        return None;
    }
    let mut token = HANDLE::default();
    if unsafe { WTSQueryUserToken(session, &mut token) }.is_err() {
        if log {
            debug!(
                "QueryUserToken failed, this would prevent commands from launching under the users profile."
            );
        }
        return None;
    }
    let token = own(token);
    let mut elevation = TOKEN_ELEVATION_TYPE::default();
    let mut size = 0;
    if let Err(e) = unsafe {
        GetTokenInformation(
            borrow(&token),
            TokenElevationType,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION_TYPE>() as u32,
            &mut size,
        )
    } {
        if log {
            debug!(
                "Retrieving token information failed: {}",
                e.code().0 & 0xFFFF
            );
        }
        return None;
    }
    Some((token, elevation))
}

pub fn is_running_as_system() -> bool {
    let mut sid = [0u8; 68];
    let mut size = sid.len() as u32;
    let psid = PSID(sid.as_mut_ptr().cast());
    if unsafe { CreateWellKnownSid(WinLocalSystemSid, None, Some(psid), &mut size) }.is_err() {
        return false;
    }
    let mut member = windows::core::BOOL(0);
    unsafe { CheckTokenMembership(None, psid, &mut member) }.is_ok() && member.as_bool()
}

/// Runs the function as the token's user on this thread; none if impersonation failed
pub fn impersonate<R>(token: &OwnedHandle, function: impl FnOnce() -> R) -> Option<R> {
    if unsafe { ImpersonateLoggedOnUser(borrow(token)) }.is_err() {
        error!(
            "Failed to impersonate user: {}",
            unsafe { GetLastError() }.0
        );
        return None;
    }
    let result = function();
    // Running on with an unknown token is unsafe
    if unsafe { RevertToSelf() }.is_err() {
        error!(
            "Failed to revert to self after impersonation: {}",
            unsafe { GetLastError() }.0
        );
        std::process::abort();
    }
    Some(result)
}

/// The IDs of the processes with one of the executable names, in snapshot order, and whether
/// the snapshot was read to its end
pub fn find_process_ids(names: &[&str]) -> (Vec<u32>, bool) {
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return (Vec::new(), false);
    };
    let snapshot = own(snapshot);
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut ids = Vec::new();
    let mut next = unsafe { Process32FirstW(borrow(&snapshot), &mut entry) };
    while next.is_ok() {
        let length = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(260);
        let name = OsString::from_wide(&entry.szExeFile[..length]);
        if names
            .iter()
            .any(|expected| name.to_string_lossy().eq_ignore_ascii_case(expected))
        {
            ids.push(entry.th32ProcessID);
        }
        next = unsafe { Process32NextW(borrow(&snapshot), &mut entry) };
    }
    (ids, unsafe { GetLastError() } == ERROR_NO_MORE_FILES)
}

fn to_wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn get_attributes(path: &[u16]) -> Option<u32> {
    let attributes = unsafe { GetFileAttributesW(PCWSTR(path.as_ptr())) };
    (attributes != INVALID_FILE_ATTRIBUTES).then_some(attributes)
}

/// A read-only attribute blocks atomic replaces whatever the DACL is
fn clear_readonly(path: &Path) {
    let wide = to_wide(path);
    let Some(attributes) = get_attributes(&wide).filter(|a| a & FILE_ATTRIBUTE_READONLY.0 != 0)
    else {
        return;
    };
    let cleared = FILE_FLAGS_AND_ATTRIBUTES(attributes & !FILE_ATTRIBUTE_READONLY.0);
    match unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), cleared) } {
        Ok(()) => debug!(
            "statefile: cleared read-only attribute on {}",
            path.display()
        ),
        Err(e) => warn!(
            "statefile: failed to clear read-only attribute on {} (error={})",
            path.display(),
            e.code().0 & 0xFFFF
        ),
    }
}

fn set_privilege(name: PCWSTR, enable: bool) -> bool {
    let mut token = HANDLE::default();
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    }
    .is_err()
    {
        return false;
    }
    let token = own(token);
    let mut privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        ..Default::default()
    };
    if unsafe { LookupPrivilegeValueW(None, name, &mut privileges.Privileges[0].Luid) }.is_err() {
        return false;
    }
    if enable {
        privileges.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
    }
    unsafe { AdjustTokenPrivileges(borrow(&token), false, Some(&privileges), 0, None, None) }
        .is_ok()
        && unsafe { GetLastError() } == ERROR_SUCCESS
}

pub fn create_sid(kind: WELL_KNOWN_SID_TYPE) -> Option<Sid> {
    let mut sid = [0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut size = sid.len() as u32;
    unsafe { CreateWellKnownSid(kind, None, Some(PSID(sid.as_mut_ptr().cast())), &mut size) }
        .ok()
        .map(|()| sid)
}

fn set_security(
    path: &Path,
    info: OBJECT_SECURITY_INFORMATION,
    owner: Option<PSID>,
    dacl: Option<*const ACL>,
) -> u32 {
    let wide = to_wide(path);
    unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(wide.as_ptr()),
            SE_FILE_OBJECT,
            info,
            owner,
            None,
            dacl,
            None,
        )
    }
    .0
}

// Last-resort recovery: a botched upgrade can leave a config/state file owned by
// a foreign account with a DACL the service cannot rewrite. The streaming host
// runs as LocalSystem, so granting it ownership lets the inheritance reset retry
// succeed. Best-effort and scoped to our own config paths. The required privileges
// are enabled only for the duration of the ownership change, not process-wide.
fn take_ownership(path: &Path) -> bool {
    let privileges = [w!("SeRestorePrivilege"), w!("SeTakeOwnershipPrivilege")];
    let enabled = privileges.map(|name| set_privilege(name, true));
    let taken = enabled.contains(&true)
        && create_sid(WinLocalSystemSid).is_some_and(|mut system| {
            let status = set_security(
                path,
                OWNER_SECURITY_INFORMATION,
                Some(PSID(system.as_mut_ptr().cast())),
                None,
            );
            if status != 0 {
                warn!(
                    "statefile: failed to take ownership of {} (error={status})",
                    path.display()
                );
                return false;
            }
            info!(
                "statefile: took ownership of {} to repair permissions",
                path.display()
            );
            true
        });
    for (name, enabled) in privileges.into_iter().zip(enabled) {
        if enabled {
            set_privilege(name, false);
        }
    }
    taken
}

fn enable_inheritance_once(path: &Path) -> bool {
    let wide = to_wide(path);
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut status = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(wide.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut dacl),
            None,
            &mut descriptor,
        )
    }
    .0;
    if status == 0 && !dacl.is_null() {
        status = set_security(
            path,
            DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION,
            None,
            Some(dacl),
        );
    }
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    if status == 0 && !dacl.is_null() {
        debug!("statefile: restored inherited ACLs for {}", path.display());
        return true;
    }
    if !dacl.is_null() {
        warn!(
            "statefile: failed to restore inherited ACLs for {} (error={status})",
            path.display()
        );
        return false;
    }
    if status == 0 {
        status = ERROR_INVALID_ACL.0;
    }
    // If the current DACL cannot be read, do not pass a null DACL together
    // with DACL_SECURITY_INFORMATION. Only try to clear the protected-DACL
    // bit; this avoids accidentally granting Everyone full access.
    let unprotect_status = set_security(path, UNPROTECTED_DACL_SECURITY_INFORMATION, None, None);
    if unprotect_status == 0 {
        debug!("statefile: restored inherited ACLs for {}", path.display());
        return true;
    }
    warn!(
        "statefile: failed to inspect/restore inherited ACLs for {} (get_error={status}, set_error={unprotect_status})",
        path.display()
    );
    false
}

pub fn enable_inheritance(path: &Path) {
    let wide = to_wide(path);
    // Access-denied and sharing failures are exactly the cases this repair path is meant to
    // address. Try the ACL API anyway.
    if get_attributes(&wide).is_none()
        && matches!(
            unsafe { GetLastError() },
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_INVALID_NAME
        )
    {
        return;
    }
    clear_readonly(path);
    if !enable_inheritance_once(path) && take_ownership(path) && enable_inheritance_once(path) {
        info!(
            "statefile: repaired ACLs for {} after taking ownership",
            path.display()
        );
    }
}

/// Gives full control of a directory holding private key material to LocalSystem, Administrators
/// and this process's user only, inheritance disabled, so no %ProgramFiles% "Users:(RX)" ACE can
/// cascade in and expose the TLS private key. Returns whether it was applied and verified.
pub fn secure_private_directory(path: &Path) -> bool {
    let wide = to_wide(path);
    let Some(attributes) = get_attributes(&wide).filter(|_| path.is_dir()) else {
        return false;
    };
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return false;
    }
    clear_readonly(path);
    let (Some(mut system), Some(mut administrators)) = (
        create_sid(WinLocalSystemSid),
        create_sid(WinBuiltinAdministratorsSid),
    ) else {
        return false;
    };
    let system = PSID(system.as_mut_ptr().cast());
    let administrators = PSID(administrators.as_mut_ptr().cast());
    // The running host never loses access to its own credentials, as when run directly as a
    // non-admin user; as the LocalSystem service no other principal is added
    let Some(mut user) = get_process_user() else {
        return false;
    };
    let user = PSID(user.as_mut_ptr().cast());
    let mut sids = vec![
        (system, TRUSTEE_IS_USER),
        (administrators, TRUSTEE_IS_GROUP),
    ];
    if unsafe { EqualSid(user, system) }.is_err() {
        sids.push((user, TRUSTEE_IS_UNKNOWN));
    }
    let Ok(dacl) = create_dacl(&sids, FILE_ALL_ACCESS.0, SUB_CONTAINERS_AND_OBJECTS_INHERIT) else {
        return false;
    };
    let info = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
    let mut status = set_security(path, info, None, Some(dacl));
    if status != 0 && take_ownership(path) {
        status = set_security(path, info, None, Some(dacl));
    }
    unsafe { LocalFree(Some(HLOCAL(dacl.cast()))) };
    if status != 0 {
        warn!(
            "statefile: failed to harden private directory {} (error={status})",
            path.display()
        );
        return false;
    }
    let (status, verified) = is_dacl_exact(&wide, &sids);
    if !verified {
        warn!(
            "statefile: private directory ACL verification failed for {} (error={status})",
            path.display()
        );
        return false;
    }
    debug!("statefile: hardened private directory {}", path.display());
    true
}

/// Whether the DACL is protected and has exactly one inheritable full-control allow-ACE per SID
fn is_dacl_exact(path: &[u16], sids: &[(PSID, TRUSTEE_TYPE)]) -> (u32, bool) {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let status = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(path.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut dacl),
            None,
            &mut descriptor,
        )
    }
    .0;
    let verified = status == 0 && !descriptor.is_invalid() && !dacl.is_null() && {
        let (mut control, mut revision) = (0, 0);
        let mut info = ACL_SIZE_INFORMATION::default();
        unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) }.is_ok()
            && control & SE_DACL_PROTECTED.0 != 0
            && unsafe {
                GetAclInformation(
                    dacl,
                    (&raw mut info).cast(),
                    size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                )
            }
            .is_ok()
            && info.AceCount as usize == sids.len()
            && {
                let mut matched = vec![false; sids.len()];
                let flags = (CONTAINER_INHERIT_ACE.0 | OBJECT_INHERIT_ACE.0) as u8;
                (0..info.AceCount).all(|index| {
                    let mut ace = std::ptr::null_mut();
                    if unsafe { GetAce(dacl, index, &mut ace) }.is_err() || ace.is_null() {
                        return false;
                    }
                    let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
                    let header = unsafe { (*ace).Header };
                    let sid = PSID(unsafe { &raw mut (*ace).SidStart }.cast());
                    // ACCESS_ALLOWED_ACE_TYPE
                    header.AceType == 0
                        && header.AceFlags == flags
                        && unsafe { (*ace).Mask } == FILE_ALL_ACCESS.0
                        && unsafe { IsValidSid(sid) }.as_bool()
                        && sids
                            .iter()
                            .zip(&mut matched)
                            .find(|((expected, _), matched)| {
                                !**matched && unsafe { EqualSid(sid, *expected) }.is_ok()
                            })
                            .map(|(_, matched)| *matched = true)
                            .is_some()
                })
            }
    };
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    (status, verified)
}

type Sid = [u8; SECURITY_MAX_SID_SIZE as usize];

/// The SID of this process's user
fn get_process_user() -> Option<Sid> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.ok()?;
    let token = own(token);
    let mut buffer = [0u64; (SECURITY_MAX_SID_SIZE as usize + size_of::<TOKEN_USER>()) / 8 + 2];
    let mut length = 0;
    unsafe {
        GetTokenInformation(
            borrow(&token),
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(&buffer) as u32,
            &mut length,
        )
    }
    .ok()?;
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() }.User.Sid;
    if user.is_invalid() || !unsafe { IsValidSid(user) }.as_bool() {
        return None;
    }
    let mut sid = [0u8; SECURITY_MAX_SID_SIZE as usize];
    unsafe { CopySid(sid.len() as u32, PSID(sid.as_mut_ptr().cast()), user) }.ok()?;
    Some(sid)
}

/// An ACL of allow entries, freed with LocalFree; the Windows error if it fails
fn create_dacl(
    sids: &[(PSID, TRUSTEE_TYPE)],
    access: u32,
    inheritance: ACE_FLAGS,
) -> Result<*mut ACL, u32> {
    let entries: Vec<EXPLICIT_ACCESS_W> = sids
        .iter()
        .map(|&(sid, kind)| EXPLICIT_ACCESS_W {
            grfAccessPermissions: access,
            grfAccessMode: SET_ACCESS,
            grfInheritance: inheritance,
            Trustee: TRUSTEE_W {
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: kind,
                ptstrName: PWSTR(sid.0.cast()),
                ..Default::default()
            },
        })
        .collect();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    match unsafe { SetEntriesInAclW(Some(&entries), None, &mut dacl) }.0 {
        0 if !dacl.is_null() => Ok(dacl),
        status => Err(status),
    }
}

/// Full control for Administrators, LocalSystem and this process's user only
pub fn restrict_to_administrators(path: &Path, directory: bool) {
    let (Some(mut administrators), Some(mut system)) = (
        create_sid(WinBuiltinAdministratorsSid),
        create_sid(WinLocalSystemSid),
    ) else {
        warn!(
            "session_history: failed to allocate SIDs for {}",
            path.display()
        );
        return;
    };
    let administrators = PSID(administrators.as_mut_ptr().cast());
    let system = PSID(system.as_mut_ptr().cast());
    let mut user = get_process_user();
    let mut sids = vec![
        (administrators, TRUSTEE_IS_GROUP),
        (system, TRUSTEE_IS_USER),
    ];
    if let Some(user) = user.as_mut().map(|user| PSID(user.as_mut_ptr().cast()))
        && unsafe { EqualSid(user, administrators) }.is_err()
        && unsafe { EqualSid(user, system) }.is_err()
    {
        sids.push((user, TRUSTEE_IS_USER));
    }
    let inheritance = if directory {
        SUB_CONTAINERS_AND_OBJECTS_INHERIT
    } else {
        NO_INHERITANCE
    };
    let dacl = match create_dacl(&sids, GENERIC_ALL.0, inheritance) {
        Ok(dacl) => dacl,
        Err(status) => {
            warn!(
                "session_history: SetEntriesInAclW failed for {} (error={status})",
                path.display()
            );
            return;
        }
    };
    let info = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
    let status = set_security(path, info, None, Some(dacl));
    unsafe { LocalFree(Some(HLOCAL(dacl.cast()))) };
    if status != 0 {
        warn!(
            "session_history: SetNamedSecurityInfoW failed for {} (error={status})",
            path.display()
        );
    }
}

pub fn read_registry(root: HKEY, key: &str, value: &str) -> Option<String> {
    let mut text = [0u16; 256];
    let mut size = size_of_val(&text) as u32;
    let status = unsafe {
        RegGetValueW(
            root,
            &HSTRING::from(key),
            &HSTRING::from(value),
            RRF_RT_REG_SZ,
            None,
            Some(text.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    let length = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    (status == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&text[..length]))
}

fn query_version() -> Option<OSVERSIONINFOW> {
    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    unsafe { RtlGetVersion(&mut version) }
        .is_ok()
        .then_some(version)
}

pub fn get_build_number() -> Option<u32> {
    query_version().map(|version| version.dwBuildNumber)
}

fn read_version_text(value: &str) -> Option<String> {
    let key = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    read_registry(HKEY_LOCAL_MACHINE, key, value).filter(|text| !text.is_empty())
}

/// For the web UI, without what isn't known
pub fn describe_version() -> Map<String, Value> {
    let mut description = Map::new();
    for (name, value) in [
        ("windows_display_version", "DisplayVersion"),
        ("windows_release_id", "ReleaseId"),
        ("windows_product_name", "ProductName"),
    ] {
        if let Some(text) = read_version_text(value) {
            description.insert(name.into(), text.into());
        }
    }
    if let Some(version) = query_version() {
        let build = version.dwBuildNumber;
        description.insert("windows_current_build".into(), build.to_string().into());
        description.insert("windows_build_number".into(), build.into());
        description.insert("windows_major_version".into(), version.dwMajorVersion.into());
        description.insert("windows_minor_version".into(), version.dwMinorVersion.into());
    }
    description
}

#[unsafe(no_mangle)]
extern "C" fn rust_win_log_version() {
    let build = get_build_number();
    info!(
        "Windows version: product={}, display_version={}, build={}",
        read_version_text("ProductName").unwrap_or_default(),
        read_version_text("DisplayVersion").unwrap_or_default(),
        build.map_or_else(String::new, |build| build.to_string())
    );
    if build.is_some_and(|build| build < 22000) {
        warn!("Windows 10 detected; HDR will not work on the Sunshine Virtual Display.");
    }
}

fn get_desktop_name(desktop: HDESK) -> Option<String> {
    let mut name = [0u16; 256];
    let read = unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            None,
        )
    };
    let length = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    read.is_ok()
        .then(|| String::from_utf16_lossy(&name[..length]))
}

pub fn get_thread_desktop_name() -> Option<String> {
    get_desktop_name(unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok()?)
}

/// The desktop that gets the input: Default, Winlogon or a UAC prompt's
pub fn get_input_desktop_name() -> Option<String> {
    let access = DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0);
    let desktop = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) }.ok()?;
    let name = get_desktop_name(desktop);
    let _ = unsafe { CloseDesktop(desktop) };
    name
}

/// The lock or login screen, not a UAC prompt
pub fn is_lock_screen_active() -> bool {
    get_input_desktop_name().is_some_and(|name| name.eq_ignore_ascii_case("Winlogon"))
}

/// Runs it with the privilege on this thread's token only: our process has other threads
pub fn run_privileged<T>(privilege: PCWSTR, run: impl FnOnce() -> T) -> Option<T> {
    struct Reverted;
    impl Drop for Reverted {
        fn drop(&mut self) {
            let _ = unsafe { RevertToSelf() };
        }
    }
    let open_token = || {
        let mut token = HANDLE::default();
        let access = TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY;
        unsafe { OpenThreadToken(GetCurrentThread(), access, true, &mut token) }.map(|()| own(token))
    };
    let mut _impersonation = None;
    let token = match open_token() {
        Err(e) if e.code() == ERROR_NO_TOKEN.to_hresult() => {
            unsafe { ImpersonateSelf(SecurityImpersonation) }.ok()?;
            _impersonation = Some(Reverted);
            open_token()
        }
        token => token,
    }
    .ok()?;
    let mut privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        ..Default::default()
    };
    unsafe { LookupPrivilegeValueW(None, privilege, &mut privileges.Privileges[0].Luid) }.ok()?;
    privileges.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
    let mut previous = TOKEN_PRIVILEGES::default();
    let mut size = size_of_val(&previous) as u32;
    // Succeeds also when the token lacks the privilege, which only the last error tells
    let is_enabled = unsafe {
        SetLastError(ERROR_SUCCESS);
        AdjustTokenPrivileges(
            borrow(&token),
            false,
            Some(&privileges),
            size,
            Some(&mut previous),
            Some(&mut size),
        )
        .is_ok()
            && GetLastError() == ERROR_SUCCESS
    };
    if !is_enabled {
        return None;
    }
    let result = run();
    let _ =
        unsafe { AdjustTokenPrivileges(borrow(&token), false, Some(&previous), 0, None, None) };
    Some(result)
}

/// Critical for a capture, else high
pub fn set_thread_priority(is_critical: bool) {
    let priority = if is_critical {
        THREAD_PRIORITY_HIGHEST
    } else {
        THREAD_PRIORITY_ABOVE_NORMAL
    };
    if let Err(e) = unsafe { SetThreadPriority(GetCurrentThread(), priority) } {
        warn!("Unable to set thread priority to {}: {e}", priority.0);
    }
}

/// Of the network interface with the address
pub fn get_mac_address(address: &IpAddr) -> Option<String> {
    let mut size = 0;
    let mut buffer: Vec<u64> = Vec::new();
    loop {
        let adapters = buffer.as_mut_ptr().cast();
        match unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC.0.into(),
                GET_ADAPTERS_ADDRESSES_FLAGS(0),
                None,
                Some(adapters).filter(|_| size > 0),
                &mut size,
            )
        } {
            0 => break,
            error if error == ERROR_BUFFER_OVERFLOW.0 => {
                buffer = vec![0; (size as usize).div_ceil(size_of::<u64>())];
            }
            _ => return None,
        }
    }
    let mut adapter = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    if size == 0 {
        return None;
    }
    while let Some(current) = unsafe { adapter.as_ref() } {
        adapter = current.Next;
        let hardware = &current.PhysicalAddress[..current.PhysicalAddressLength as usize];
        let mut unicast = current.FirstUnicastAddress;
        while let Some(entry) = unsafe { unicast.as_ref() } {
            unicast = entry.Next;
            let socket_address = entry.Address.lpSockaddr;
            let entry_address = match unsafe { (*socket_address).sa_family } {
                AF_INET => {
                    let address = unsafe { *socket_address.cast::<SOCKADDR_IN>() };
                    IpAddr::V4(address.sin_addr.into())
                }
                AF_INET6 => {
                    let address = unsafe { *socket_address.cast::<SOCKADDR_IN6>() };
                    IpAddr::V6(address.sin6_addr.into())
                }
                _ => continue,
            };
            if !hardware.is_empty() && entry_address == *address {
                let parts: Vec<_> = hardware.iter().map(|byte| format!("{byte:02x}")).collect();
                return Some(parts.join(":"));
            }
        }
    }
    None
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_win_get_host_name(context: *mut c_void, write: WriteBytes) {
    let mut name = [0; 256];
    let mut length = name.len() as u32;
    let name = match unsafe {
        GetComputerNameExW(
            ComputerNameDnsHostname,
            Some(PWSTR(name.as_mut_ptr())),
            &mut length,
        )
    } {
        Ok(()) => String::from_utf16_lossy(&name[..length as usize]),
        Err(e) => {
            error!("GetComputerNameExW() failed: {e}");
            String::new()
        }
    };
    let name = if name.is_empty() { "Vibeshine" } else { &name };
    unsafe { write(context, name.as_ptr(), name.len()) };
}

/// Starts us again once we exit, unless the service does
#[unsafe(no_mangle)]
extern "C" fn rust_win_restart_on_exit() {
    unsafe extern "C" {
        fn atexit(function: extern "C" fn()) -> i32;
    }
    extern "C" fn restart() {
        let Ok(executable) = std::env::current_exe() else {
            error!("Failed to get Sunshine path");
            return;
        };
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        let started = unsafe {
            CreateProcessW(
                &HSTRING::from(executable.as_path()),
                Some(PWSTR(GetCommandLineW().0.cast_mut())),
                None,
                None,
                false,
                CREATE_UNICODE_ENVIRONMENT,
                None,
                None,
                &startup,
                &mut info,
            )
        };
        match started {
            Ok(()) => drop((own(info.hProcess), own(info.hThread))),
            Err(e) => error!("Unable to restart Sunshine: {e}"),
        }
    }
    if !unsafe { GetConsoleWindow() }.is_invalid() {
        unsafe { atexit(restart) };
    }
}
