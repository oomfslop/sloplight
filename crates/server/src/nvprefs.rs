use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use log::{error, info};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GRANT_ACCESS, GetSecurityInfo, SE_FILE_OBJECT, SetEntriesInAclW,
    SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_W,
};
use windows::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE, PSECURITY_DESCRIPTOR, WinBuiltinUsersSid,
};
use windows::Win32::Storage::FileSystem::{
    DELETE, FILE_DISPOSITION_INFO, FileDispositionInfo, STANDARD_RIGHTS_ALL,
    SetFileInformationByHandle,
};
use windows::core::PWSTR;

use crate::nvapi::{Api, CURRENT_PROFILE_LOCATION, Error, Session};
use crate::win;

const OGL_CPL_PREFER_DXPRESENT: u32 = 0x20D6_90F8;
const PREFER_ENABLED: u32 = 1;

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Swapchain {
    our_value: u32,
    undo_value: Option<u32>,
}

#[derive(Default, Serialize, Deserialize)]
struct UndoData {
    opengl_swapchain: Option<Swapchain>,
}

struct Prefs {
    session: Option<Session>,
    undo_data: Option<Swapchain>,
    /// Open without sharing for as long as the global profile holds our settings
    undo_file: Option<File>,
    shut_down: bool,
}

static PREFS: Mutex<Prefs> = Mutex::new(Prefs {
    session: None,
    undo_data: None,
    undo_file: None,
    shut_down: false,
});

fn lock_prefs() -> MutexGuard<'static, Prefs> {
    PREFS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn log_failure(error: &Error, call: &str) {
    error!("nvprefs: NvAPI error: {error}");
    error!("nvprefs: {call} failed");
}

fn get_undo_path() -> Option<PathBuf> {
    let folder = win::get_env_path("ProgramData").filter(|path| path.is_dir());
    if folder.is_none() {
        error!("nvprefs: Missing or malformed %ProgramData% environment variable");
    }
    Some(folder?.join("Sunshine").join("nvprefs_undo.json"))
}

fn relax_permissions(file: &File) -> bool {
    let handle = HANDLE(file.as_raw_handle());
    let Some(mut users) = win::create_sid(WinBuiltinUsersSid) else {
        return false;
    };
    let access = EXPLICIT_ACCESS_W {
        grfAccessPermissions: GENERIC_READ.0 | GENERIC_WRITE.0 | DELETE.0,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: NO_INHERITANCE,
        Trustee: TRUSTEE_W {
            TrusteeForm: TRUSTEE_IS_SID,
            ptstrName: PWSTR(users.as_mut_ptr().cast()),
            ..Default::default()
        },
    };
    let mut old: *mut ACL = std::ptr::null_mut();
    let mut new: *mut ACL = std::ptr::null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        let relaxed = GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut old),
            None,
            Some(&mut descriptor),
        )
        .is_ok()
            && SetEntriesInAclW(Some(&[access]), Some(old), &mut new).is_ok()
            && SetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(new),
                None,
            )
            .is_ok();
        LocalFree(Some(HLOCAL(new.cast())));
        LocalFree(Some(HLOCAL(descriptor.0)));
        relaxed
    }
}

fn delete_file(file: &File) -> bool {
    let disposition = FILE_DISPOSITION_INFO {
        DeleteFile: true.into(),
    };
    let deleted = unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&raw const disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    }
    .is_ok();
    if !deleted {
        error!("nvprefs: Couldn't delete undo file");
    }
    deleted
}

fn read_undo_data(file: &mut File) -> Option<UndoData> {
    match file.metadata() {
        Err(_) => {
            error!("nvprefs: Couldn't get undo file size");
            return None;
        }
        Ok(metadata) if metadata.len() > 1024 => {
            error!("nvprefs: Undo file size is unexpectedly large, aborting");
            return None;
        }
        Ok(_) => {}
    }
    let mut data = Vec::new();
    if file.read_to_end(&mut data).is_err() {
        error!("nvprefs: Couldn't read undo file");
        return None;
    }
    Some(serde_json::from_slice(&data).unwrap_or_else(|e| {
        error!("nvprefs: failed to parse json data: {e}");
        UndoData::default()
    }))
}

fn write_undo_data(file: &mut File, swapchain: Swapchain) -> bool {
    let data = serde_json::json!(UndoData {
        opengl_swapchain: Some(swapchain),
    })
    .to_string();
    if file.rewind().and_then(|()| file.set_len(0)).is_err() {
        error!("nvprefs: Couldn't clear undo file");
        return false;
    }
    if file.write_all(data.as_bytes()).is_err() {
        error!("nvprefs: Couldn't write undo file");
        return false;
    }
    if file.sync_all().is_err() {
        error!("nvprefs: Failed to flush undo file");
    }
    true
}

fn restore_swapchain(session: &Session, swapchain: Swapchain) -> bool {
    let profile = match session.get_base_profile() {
        Ok(profile) => profile,
        Err(e) => {
            log_failure(&e, "NvAPI_DRS_GetBaseProfile()");
            return false;
        }
    };
    let current = match session.get_setting(profile, OGL_CPL_PREFER_DXPRESENT) {
        Ok(current) => current,
        Err(_) => {
            error!("nvprefs: NvAPI_DRS_GetSetting() OGL_CPL_PREFER_DXPRESENT failed");
            return false;
        }
    };
    if !current.is_some_and(|setting| {
        setting.location == CURRENT_PROFILE_LOCATION && setting.value == swapchain.our_value
    }) {
        info!(
            "nvprefs: OGL_CPL_PREFER_DXPRESENT has been changed from our value in base profile, not restoring"
        );
        return true;
    }
    let (result, call) = match swapchain.undo_value {
        Some(value) => (
            session.set_setting(profile, OGL_CPL_PREFER_DXPRESENT, value),
            "NvAPI_DRS_SetSetting()",
        ),
        None => (
            session.delete_setting(profile, OGL_CPL_PREFER_DXPRESENT),
            "NvAPI_DRS_DeleteProfileSetting()",
        ),
    };
    if let Err(e) = result {
        log_failure(&e, &format!("{call} OGL_CPL_PREFER_DXPRESENT"));
        return false;
    }
    info!("nvprefs: Restored OGL_CPL_PREFER_DXPRESENT for base profile");
    true
}

fn save_settings(session: &Session) -> bool {
    session
        .save_settings()
        .inspect_err(|e| log_failure(e, "NvAPI_DRS_SaveSettings()"))
        .is_ok()
}

fn modify_application_profile(session: &Session, high_power_mode: bool) -> Option<bool> {
    const PROFILE: &str = "SunshineStream";
    const EXECUTABLE: &str = "sunshine.exe";
    const PREFERRED_PSTATE: u32 = 0x1057_EB71;
    const PREFER_MAX: u32 = 1;

    let mut modified = false;
    let profile = match session.find_profile(PROFILE) {
        Ok(profile) => profile,
        Err(_) => {
            modified = true;
            session
                .create_profile(PROFILE)
                .inspect_err(|e| log_failure(e, "NvAPI_DRS_CreateProfile()"))
                .ok()?
        }
    };
    if !session.has_application(profile, EXECUTABLE) {
        session
            .create_application(profile, EXECUTABLE)
            .inspect_err(|e| log_failure(e, "NvAPI_DRS_CreateApplication()"))
            .ok()?;
        modified = true;
    }
    let ours = session
        .get_setting(profile, PREFERRED_PSTATE)
        .ok()
        .flatten()
        .filter(|setting| setting.location == CURRENT_PROFILE_LOCATION);
    if high_power_mode {
        if ours.is_none_or(|setting| setting.value != PREFER_MAX) {
            session
                .set_setting(profile, PREFERRED_PSTATE, PREFER_MAX)
                .inspect_err(|e| log_failure(e, "NvAPI_DRS_SetSetting() PREFERRED_PSTATE"))
                .ok()?;
            modified = true;
            info!(
                "nvprefs: Changed PREFERRED_PSTATE to PREFERRED_PSTATE_PREFER_MAX for {EXECUTABLE}"
            );
        }
    } else if ours.is_some() {
        session
            .delete_setting(profile, PREFERRED_PSTATE)
            .inspect_err(|e| log_failure(e, "NvAPI_DRS_DeleteProfileSetting() PREFERRED_PSTATE"))
            .ok()?;
        modified = true;
        info!("nvprefs: Removed PREFERRED_PSTATE for {EXECUTABLE}");
    }
    Some(modified)
}

/// Changes the OpenGL and Vulkan swapchain setting without saving it. None on failure, else how
/// to undo it, if it had to change.
fn modify_global_profile(session: &Session) -> Option<Option<Swapchain>> {
    let profile = session
        .get_base_profile()
        .inspect_err(|e| log_failure(e, "NvAPI_DRS_GetBaseProfile()"))
        .ok()?;
    let current = session
        .get_setting(profile, OGL_CPL_PREFER_DXPRESENT)
        .inspect_err(|e| log_failure(e, "NvAPI_DRS_GetSetting() OGL_CPL_PREFER_DXPRESENT"))
        .ok()?
        .map(|setting| setting.value);
    if current == Some(PREFER_ENABLED) {
        return Some(None);
    }
    session
        .set_setting(profile, OGL_CPL_PREFER_DXPRESENT, PREFER_ENABLED)
        .inspect_err(|e| log_failure(e, "NvAPI_DRS_SetSetting() OGL_CPL_PREFER_DXPRESENT"))
        .ok()?;
    info!(
        "nvprefs: Changed OGL_CPL_PREFER_DXPRESENT to OGL_CPL_PREFER_DXPRESENT_PREFER_ENABLED for base profile"
    );
    Some(Some(Swapchain {
        our_value: PREFER_ENABLED,
        undo_value: current,
    }))
}

impl Prefs {
    /// The driver settings, read again if they aren't loaded
    fn load(&mut self) -> bool {
        if self.shut_down {
            return false;
        }
        if self.session.is_some() {
            return true;
        }
        let Ok(api) = Api::load() else {
            info!("nvprefs: NvAPI_Initialize() failed, ignore if you don't have NVIDIA video card");
            return false;
        };
        let session = match Session::create(api) {
            Ok(session) => session,
            Err(e) => {
                log_failure(&e, "NvAPI_DRS_CreateSession()");
                return false;
            }
        };
        if let Err(e) = session.load_settings() {
            log_failure(&e, "NvAPI_DRS_LoadSettings()");
            return false;
        }
        self.session = Some(session);
        true
    }

    /// Restores the global profile from the file an improper termination left behind
    fn restore_left_undo_file(&self) {
        let (Some(session), Some(path)) = (&self.session, get_undo_path()) else {
            return;
        };
        let mut file = match OpenOptions::new()
            .read(true)
            .access_mode(GENERIC_READ.0 | DELETE.0)
            .share_mode(0)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(_) => {
                error!(
                    "nvprefs: Couldn't open undo file from previous improper termination, or confirm that there's no such file"
                );
                return;
            }
        };
        info!("nvprefs: Opened undo file from previous improper termination");
        let Some(data) = read_undo_data(&mut file) else {
            error!("nvprefs: Couldn't read undo file; keeping the file for recovery");
            return;
        };
        if data
            .opengl_swapchain
            .is_none_or(|swapchain| restore_swapchain(session, swapchain))
            && save_settings(session)
        {
            info!("nvprefs: Restored global profile settings from undo file - deleting the file");
            delete_file(&file);
        } else {
            error!(
                "nvprefs: Failed to restore global profile settings from undo file; keeping the file for recovery"
            );
        }
    }

    fn commit_global_profile(&mut self, swapchain: Swapchain) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        let mut file = match self.undo_file.take() {
            Some(file) => file,
            None => {
                let Some(path) = get_undo_path() else {
                    return false;
                };
                if let Some(folder) = path.parent()
                    && fs::create_dir_all(folder).is_err()
                {
                    error!("nvprefs: Couldn't create undo folder");
                    return false;
                }
                let Ok(file) = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .access_mode(GENERIC_WRITE.0 | STANDARD_RIGHTS_ALL.0)
                    .share_mode(0)
                    .open(path)
                else {
                    error!("nvprefs: Couldn't create undo file");
                    return false;
                };
                if !relax_permissions(&file) {
                    error!("nvprefs: Failed to relax permissions on undo file");
                }
                file
            }
        };
        if !write_undo_data(&mut file, swapchain) {
            error!("nvprefs: Couldn't write to undo file - deleting the file");
            if !delete_file(&file) {
                self.undo_file = Some(file);
            }
            return false;
        }
        self.undo_file = Some(file);
        self.undo_data = Some(swapchain);
        if !save_settings(session) {
            error!("nvprefs: Couldn't save global profile settings");
            return false;
        }
        true
    }

    fn restore_global_profile(&mut self) -> bool {
        let (Some(session), Some(swapchain), Some(file)) =
            (&self.session, self.undo_data, &self.undo_file)
        else {
            return false;
        };
        if !restore_swapchain(session, swapchain) || !save_settings(session) {
            error!("nvprefs: Couldn't restore global profile settings");
            return false;
        }
        if !delete_file(file) {
            return false;
        }
        self.undo_data = None;
        self.undo_file = None;
        true
    }
}

#[unsafe(no_mangle)]
extern "C" fn rust_nvprefs_restore_undo() {
    let mut prefs = lock_prefs();
    if prefs.load() {
        prefs.restore_left_undo_file();
    }
    prefs.session = None;
}

/// Applies our driver settings, again when they were changed externally
#[unsafe(no_mangle)]
pub extern "C" fn rust_nvprefs_apply() {
    let video = crate::settings::get().video;
    let mut prefs = lock_prefs();
    if !prefs.load() {
        return;
    }
    if prefs.undo_file.is_none() {
        prefs.restore_left_undo_file();
    }
    let Some(session) = &prefs.session else {
        return;
    };
    match modify_application_profile(session, video.nv_sunshine_high_power_mode) {
        None => error!("nvprefs: Failed to modify application profile settings"),
        Some(false) => info!("nvprefs: No need to modify application profile settings"),
        Some(true) if save_settings(session) => {
            info!("nvprefs: Modified application profile settings");
        }
        Some(true) => error!("nvprefs: Couldn't save application profile settings"),
    }
    let change = if video.nv_opengl_vulkan_on_dxgi {
        modify_global_profile(session)
    } else {
        Some(None)
    };
    match change {
        None => error!("nvprefs: Couldn't modify global profile settings"),
        Some(None) => info!("nvprefs: No need to modify global profile settings"),
        Some(Some(swapchain)) => {
            prefs.commit_global_profile(swapchain);
        }
    }
    prefs.session = None;
}

/// Restores the global profile for good. On failure the undo file stays for the next startup.
#[unsafe(no_mangle)]
extern "C" fn rust_nvprefs_shutdown() {
    let mut prefs = lock_prefs();
    if prefs.shut_down {
        return;
    }
    let restored = prefs.undo_file.is_none() || (prefs.load() && prefs.restore_global_profile());
    prefs.session = None;
    prefs.undo_file = None;
    prefs.shut_down = true;
    if !restored {
        error!(
            "nvprefs: NVIDIA settings cleanup failed; any remaining undo file is preserved for recovery on a later startup."
        );
    }
}
