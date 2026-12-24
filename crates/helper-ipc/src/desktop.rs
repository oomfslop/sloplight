use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, GetLastError, HANDLE};
use windows::Win32::Security::{IsWellKnownSid, PSID, SECURITY_MAX_SID_SIZE, WinLocalSystemSid};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
    DESKTOP_SWITCHDESKTOP, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME, UOI_USER_SID,
};

/// Whether a UAC prompt, the lock screen or the logon screen has the input
pub fn is_secure() -> bool {
    let access = DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0 | DESKTOP_SWITCHDESKTOP.0);
    let Ok(desktop) = (unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) }) else {
        // Secure desktops deny access to processes with the interactive user's token
        return (unsafe { GetLastError() }) == ERROR_ACCESS_DENIED;
    };
    let handle = HANDLE(desktop.0);
    let mut name = [0u16; 256];
    let named = unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            None,
        )
    }
    .is_ok();
    let length = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    let name = String::from_utf16_lossy(&name[..length]);
    let mut sid = [0u32; SECURITY_MAX_SID_SIZE as usize / 4];
    let mut size = 0;
    let owned = unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_USER_SID,
            Some(sid.as_mut_ptr().cast()),
            size_of_val(&sid) as u32,
            Some(&mut size),
        )
    }
    .is_ok()
        && size != 0;
    let secure = (named
        && (name.eq_ignore_ascii_case("Winlogon") || name.eq_ignore_ascii_case("SAD")))
        || (owned
            && unsafe { IsWellKnownSid(PSID(sid.as_mut_ptr().cast()), WinLocalSystemSid) }
                .as_bool());
    let _ = unsafe { CloseDesktop(desktop) };
    secure
}
