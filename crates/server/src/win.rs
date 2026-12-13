use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::path::PathBuf;

use log::{debug, error, warn};
use windows::Win32::Foundation::{ERROR_NO_MORE_FILES, GetLastError, HANDLE};
use windows::Win32::Security::{
    CheckTokenMembership, CreateWellKnownSid, GetTokenInformation, ImpersonateLoggedOnUser, PSID,
    RevertToSelf, TOKEN_ELEVATION_TYPE, TOKEN_LINKED_TOKEN, TokenElevationType,
    TokenElevationTypeDefault, TokenElevationTypeLimited, TokenLinkedToken,
    WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};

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
