use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use log::{debug, info, warn};
use serde_json::{Value, json};
use windows::Win32::Foundation::WAIT_TIMEOUT;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::core::PWSTR;

use crate::nvapi::{
    Api, BASE_PROFILE_LOCATION, CURRENT_PROFILE_LOCATION, Error, GLOBAL_PROFILE_LOCATION, Profile,
    Session,
};
use crate::win::{borrow, get_env_path, own};

const FRL_FPS: u32 = 0x1083_5002;
const VSYNCMODE: u32 = 0x00A8_79CF;
const PRERENDERLIMIT: u32 = 0x007B_A09E;
const ULL_CPL_STATE: u32 = 0x0005_F543;
const ULL_ENABLED: u32 = 0x1083_5000;
const SMOOTH_MOTION: u32 = 0xB0D3_84C0;
const SMOOTH_MOTION_MASK: u32 = 0xB0CC_0875;

/// A setting's state before the stream
#[derive(Default, Clone, Copy)]
struct Saved {
    applied: bool,
    had_override: bool,
    value: Option<u32>,
    fallback: Option<u32>,
}

#[derive(Default, Clone, Copy)]
struct Overrides {
    frame_limit: Saved,
    vsync: Saved,
    low_latency: Saved,
    ull_cpl: Saved,
    ull_enabled: Saved,
    smooth_motion: Saved,
    smooth_motion_mask: Saved,
    profile_is_global: Option<bool>,
}

impl Overrides {
    fn get_sections(&mut self) -> [(&'static str, &mut Saved); 7] {
        [
            ("frame_limit", &mut self.frame_limit),
            ("vsync", &mut self.vsync),
            ("low_latency", &mut self.low_latency),
            ("ultra_low_latency_cpl", &mut self.ull_cpl),
            ("ultra_low_latency_enabled", &mut self.ull_enabled),
            ("smooth_motion", &mut self.smooth_motion),
            ("smooth_motion_mask", &mut self.smooth_motion_mask),
        ]
    }

    fn is_applied(mut self) -> bool {
        self.get_sections().iter().any(|(_, saved)| saved.applied)
    }
}

struct Active {
    session: Session,
    profile: Profile,
    is_global: bool,
    driver_version: u32,
}

struct State {
    active: Option<Active>,
    overrides: Option<Overrides>,
    owns_recovery_file: bool,
}

static STATE: Mutex<State> = Mutex::new(State {
    active: None,
    overrides: None,
    owns_recovery_file: false,
});

fn lock_state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn log_failure(error: &Error, label: &str) {
    warn!("NvAPI {label} failed: {error}");
}

fn log_step<T>(result: Result<T, Error>, label: &str) -> Option<T> {
    result.inspect_err(|e| log_failure(e, label)).ok()
}

fn get_recovery_path() -> Option<PathBuf> {
    get_env_path("ProgramData")
        .filter(|path| path.exists())
        .map(|path| path.join("Sunshine").join("nvcp_overrides.json"))
}

fn write_recovery_file(mut overrides: Overrides) -> bool {
    let Some(path) = get_recovery_path() else {
        warn!(
            "NVIDIA Control Panel overrides: unable to resolve ProgramData path for crash recovery"
        );
        return false;
    };
    if let Some(dir) = path.parent()
        && let Err(e) = fs::create_dir_all(dir)
    {
        warn!("NVIDIA Control Panel overrides: failed to create recovery directory: {e}");
        return false;
    }
    let scope = overrides
        .profile_is_global
        .map(|is_global| if is_global { "global" } else { "base" });
    let mut data = json!({"profile_scope": scope, "owner_pid": std::process::id()});
    for (key, saved) in overrides.get_sections() {
        data[key] = json!({
            "applied": saved.applied,
            "had_override": saved.had_override,
            "value": saved.value,
        });
        if let Some(fallback) = saved.fallback {
            data[key]["fallback"] = fallback.into();
        }
    }
    if let Err(e) = fs::write(path, data.to_string()) {
        warn!("NVIDIA Control Panel overrides: failed to write recovery file: {e}");
        return false;
    }
    true
}

fn read_recovery_file(path: &Path) -> Option<(Overrides, Option<u32>)> {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => {
            warn!("NVIDIA Control Panel overrides: unable to open recovery file for read");
            return None;
        }
    };
    let data: Value = serde_json::from_slice(&data)
        .inspect_err(|e| {
            warn!("NVIDIA Control Panel overrides: failed to parse recovery file: {e}");
        })
        .ok()?;
    let read_u32 = |value: &Value| value.as_u64().and_then(|value| value.try_into().ok());
    let mut overrides = Overrides::default();
    for (key, saved) in overrides.get_sections() {
        let section = &data[key];
        let value = read_u32(&section["value"]);
        *saved = Saved {
            applied: section["applied"].as_bool().unwrap_or(false),
            had_override: section["had_override"].as_bool().unwrap_or(value.is_some()),
            value,
            fallback: read_u32(&section["fallback"]),
        };
    }
    overrides.profile_is_global = match data["profile_scope"].as_str() {
        Some("global") => Some(true),
        Some("base") => Some(false),
        Some(_) => None,
        None => data["profile_is_global"].as_bool(),
    };
    overrides
        .is_applied()
        .then(|| (overrides, read_u32(&data["owner_pid"])))
}

/// Whether the PID is another running instance of this server, not a process that reused it
fn is_running_server(pid: u32) -> bool {
    let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
    let Ok(process) = (unsafe { OpenProcess(access, false, pid) }).map(own) else {
        return false;
    };
    if unsafe { WaitForSingleObject(borrow(&process), 0) } != WAIT_TIMEOUT {
        return false;
    }
    let mut image = vec![0u16; 32768];
    let mut size = image.len() as u32;
    let queried = unsafe {
        QueryFullProcessImageNameW(
            borrow(&process),
            PROCESS_NAME_WIN32,
            PWSTR(image.as_mut_ptr()),
            &mut size,
        )
    };
    let Ok(ours) = std::env::current_exe() else {
        return true;
    };
    let image = PathBuf::from(String::from_utf16_lossy(&image[..size as usize]));
    queried.is_err()
        || image.file_name().map(|name| name.to_ascii_lowercase())
            == ours.file_name().map(|name| name.to_ascii_lowercase())
}

fn delete_recovery_file() {
    if let Some(path) = get_recovery_path()
        && let Err(e) = fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        warn!("NVIDIA Control Panel overrides: failed to delete recovery file: {e}");
    }
}

fn restore_left_overrides(state: &State) {
    if state.owns_recovery_file {
        return;
    }
    let Some((overrides, owner)) = get_recovery_path().and_then(|path| read_recovery_file(&path))
    else {
        return;
    };
    if let Some(owner) = owner
        && owner != std::process::id()
        && is_running_server(owner)
    {
        debug!(
            "NVIDIA Control Panel overrides: recovery file owned by active process {owner}; skipping restore"
        );
        return;
    }
    info!("NVIDIA Control Panel overrides: pending recovery file detected; attempting restore");
    if restore(overrides).is_some() {
        delete_recovery_file();
    }
}

/// The current global profile if its settings can be read
fn find_global_profile(session: &Session, suffix: &str) -> Result<Option<Profile>, Error> {
    let Some(profile) = session.get_global_profile()? else {
        return Ok(None);
    };
    Ok(log_step(
        session.get_setting(profile, FRL_FPS),
        &format!("DRS_GetSetting(FRL_FPS global{suffix})"),
    )
    .map(|_| profile))
}

fn resolve_profile(session: &Session) -> Option<(Profile, bool)> {
    match find_global_profile(session, "") {
        Ok(Some(profile)) => return Some((profile, true)),
        Ok(None) => {}
        Err(e) if e.is_unimplemented() => {}
        Err(e) => log_failure(&e, "DRS_GetCurrentGlobalProfile"),
    }
    log_step(session.get_base_profile(), "DRS_GetBaseProfile").map(|profile| (profile, false))
}

fn resolve_saved_profile(session: &Session, is_global: bool) -> Option<Profile> {
    let profile = if is_global {
        log_step(
            find_global_profile(session, " restore"),
            "DRS_GetCurrentGlobalProfile(restore)",
        )
        .flatten()
    } else {
        log_step(session.get_base_profile(), "DRS_GetBaseProfile(restore)")
    };
    if profile.is_none() {
        warn!(
            "NVIDIA Control Panel overrides: unable to resolve original {} profile for restore",
            if is_global { "global" } else { "base" }
        );
    }
    profile
}

fn restore(overrides: Overrides) -> Option<()> {
    if !overrides.is_applied() {
        return Some(());
    }
    let api = log_step(Api::load(), "Initialize(restore)")?;
    let session = log_step(Session::create(api), "DRS_CreateSession(restore)")?;
    log_step(session.load_settings(), "DRS_LoadSettings(restore)")?;
    let (profile, is_global) = match overrides.profile_is_global {
        Some(is_global) => (resolve_saved_profile(&session, is_global)?, is_global),
        None => resolve_profile(&session)?,
    };
    debug!(
        "NVIDIA Control Panel overrides: restoring {} profile settings",
        if is_global { "global" } else { "base" }
    );

    // Hidden settings can be stored in either profile
    let mut profiles = vec![profile];
    if is_global {
        let others = [
            session.get_global_profile().ok().flatten(),
            session.get_base_profile().ok(),
        ];
        for other in others.into_iter().flatten() {
            if !profiles.contains(&other) {
                profiles.push(other);
            }
        }
    }
    let set =
        |profile, id, value, label: &str| log_step(session.set_setting(profile, id, value), label);
    let set_everywhere = |id, value, label: &str| {
        profiles
            .iter()
            .filter(|profile| !profile.is_global_placeholder())
            .try_for_each(|&profile| set(profile, id, value, label))
    };
    let restore_default = |profile, id, name: &str| {
        log_step(
            session.restore_default(profile, id),
            &format!("DRS_RestoreProfileDefaultSetting({name})"),
        )
    };
    let delete = |profile, id, name: &str| {
        log_step(
            session.delete_hidden_setting(profile, id),
            &format!("DRS_DeleteProfileSetting({name})"),
        )
    };
    let get_restore_value = |saved: Saved| {
        saved
            .value
            .or(saved.fallback)
            .filter(|_| saved.had_override)
    };

    let returns_to_default = |a: Saved, b: Saved| {
        (a.applied || b.applied)
            && [a, b]
                .iter()
                .any(|saved| !saved.had_override && saved.value.is_none())
    };
    let disable_smooth_motion =
        returns_to_default(overrides.smooth_motion, overrides.smooth_motion_mask);
    let disable_ull = returns_to_default(overrides.ull_cpl, overrides.ull_enabled);
    if disable_smooth_motion {
        set_everywhere(SMOOTH_MOTION, 0, "DRS_SetSetting(SMOOTH_MOTION force_off)")?;
    }
    if disable_ull {
        set_everywhere(ULL_CPL_STATE, 0, "DRS_SetSetting(ULL_CPL force_off)")?;
        set_everywhere(ULL_ENABLED, 0, "DRS_SetSetting(ULL_ENABLED force_off)")?;
    }
    if disable_smooth_motion || disable_ull {
        log_step(session.save_settings(), "DRS_SaveSettings(force_off)")?;
    }

    for (saved, id, name, delete_default) in [
        (overrides.frame_limit, FRL_FPS, "FRL_FPS", false),
        (overrides.vsync, VSYNCMODE, "VSYNCMODE", true),
        (
            overrides.low_latency,
            PRERENDERLIMIT,
            "PRERENDERLIMIT",
            false,
        ),
    ] {
        if !saved.applied {
            continue;
        }
        if let Some(value) = get_restore_value(saved) {
            set(
                profile,
                id,
                value,
                &format!("DRS_SetSetting({name} restore)"),
            )?;
        } else {
            restore_default(profile, id, name)?;
            if delete_default {
                delete(profile, id, name)?;
            }
        }
    }
    for (saved, id, name, title) in [
        (
            overrides.ull_cpl,
            ULL_CPL_STATE,
            "ULL_CPL",
            "Ultra Low Latency CPL state",
        ),
        (
            overrides.ull_enabled,
            ULL_ENABLED,
            "ULL_ENABLED",
            "Ultra Low Latency enable",
        ),
        (
            overrides.smooth_motion,
            SMOOTH_MOTION,
            "SMOOTH_MOTION",
            "Smooth Motion",
        ),
        (
            overrides.smooth_motion_mask,
            SMOOTH_MOTION_MASK,
            "SMOOTH_MOTION_MASK",
            "Smooth Motion API mask",
        ),
    ] {
        if !saved.applied {
            continue;
        }
        if let Some(value) = get_restore_value(saved) {
            set_everywhere(id, value, &format!("DRS_SetSetting({name} restore)"))?;
        } else {
            for &profile in &profiles {
                restore_default(profile, id, name)?;
                delete(profile, id, name)?;
            }
        }
        match saved.value.filter(|_| saved.had_override) {
            Some(value) => info!("NVIDIA {title} restored to value {value}"),
            None => info!("NVIDIA {title} restored to profile default"),
        }
    }
    log_step(session.save_settings(), "DRS_SaveSettings(restore)")?;
    info!("NVIDIA Control Panel overrides restored");
    Some(())
}

impl Active {
    fn open() -> Option<Active> {
        let api = log_step(Api::load(), "Initialize")?;
        let driver_version =
            log_step(api.get_driver_version(), "SYS_GetDriverAndBranchVersion").unwrap_or(0);
        let session = log_step(Session::create(api), "DRS_CreateSession")?;
        log_step(session.load_settings(), "DRS_LoadSettings")?;
        let (profile, is_global) = resolve_profile(&session)?;
        Some(Active {
            session,
            profile,
            is_global,
            driver_version,
        })
    }

    /// The value in effect, 0 when it's not found, and the profile's own value to restore
    fn get(&self, id: u32) -> Result<(u32, Option<u32>), Error> {
        let Some(setting) = self.session.get_setting(self.profile, id)? else {
            return Ok((0, None));
        };
        let in_profile = setting.location == CURRENT_PROFILE_LOCATION
            || setting.location
                == if self.is_global {
                    GLOBAL_PROFILE_LOCATION
                } else {
                    BASE_PROFILE_LOCATION
                };
        let own = in_profile && setting.is_current_predefined == 0;
        Ok((setting.value, own.then_some(setting.value)))
    }

    fn read(&self, id: u32, name: &str) -> Option<(u32, Option<u32>)> {
        log_step(self.get(id), &format!("DRS_GetSetting({name})"))
    }

    fn set(&self, id: u32, value: u32, name: &str) -> bool {
        log_step(
            self.session.set_setting(self.profile, id, value),
            &format!("DRS_SetSetting({name})"),
        )
        .is_some()
    }

    fn log_readback(&self) {
        for (id, label) in [
            (FRL_FPS, "FRL_FPS"),
            (VSYNCMODE, "VSYNCMODE"),
            (PRERENDERLIMIT, "PRERENDERLIMIT"),
            (ULL_CPL_STATE, "ULL_CPL_STATE"),
            (ULL_ENABLED, "ULL_ENABLED"),
            (SMOOTH_MOTION, "SMOOTH_MOTION"),
            (SMOOTH_MOTION_MASK, "SMOOTH_MOTION_MASK"),
        ] {
            if let Some((current, own)) = log_step(self.get(id), label) {
                debug!(
                    "NVIDIA Control Panel readback {label}: current={current} profile_override={} stored={}",
                    u8::from(own.is_some()),
                    own.map_or("<default>".into(), |value| value.to_string())
                );
            }
        }
    }

    /// Whether Smooth Motion was on already
    fn enable_smooth_motion(&self, overrides: &mut Overrides) -> bool {
        const MIN_DRIVER_VERSION: u32 = 57186;
        const API_MASK: u32 = 7;
        const CPL_STATE_ULTRA: u32 = 2;

        if self.driver_version < MIN_DRIVER_VERSION {
            let format = |version: u32| match version {
                0 => "unknown".into(),
                _ => format!("{}.{:02}", version / 100, version % 100),
            };
            warn!(
                "NVIDIA Smooth Motion requires driver {} or newer; current driver version {}",
                format(MIN_DRIVER_VERSION),
                format(self.driver_version)
            );
            return false;
        }
        // An explicit Off is what an interrupted restore leaves behind
        let save = |current: u32, own: Option<u32>, title: &str, off: &str| {
            if own == Some(0) {
                warn!(
                    "NVIDIA {title} explicit {off} override detected; treating it as poisoned state and restoring to profile default after stream"
                );
            }
            let own = own.filter(|&value| value != 0);
            Saved {
                applied: false,
                had_override: own.is_some(),
                value: own,
                fallback: Some(current),
            }
        };

        let mut already_enabled = false;
        if let Some((current, own)) = self.read(SMOOTH_MOTION, "SMOOTH_MOTION") {
            overrides.smooth_motion = save(current, own, "Smooth Motion", "Off");
            if own == Some(1) {
                already_enabled = true;
                info!("NVIDIA Smooth Motion already enabled globally");
            } else if self.set(SMOOTH_MOTION, 1, "SMOOTH_MOTION") {
                overrides.smooth_motion.applied = true;
                info!("NVIDIA Smooth Motion enabled for stream");
            }
        }
        let Some((current, own)) = self.read(SMOOTH_MOTION_MASK, "SMOOTH_MOTION_MASK") else {
            return already_enabled;
        };
        let mask = &mut overrides.smooth_motion_mask;
        *mask = save(current, own, "Smooth Motion API mask", "0");
        if current == 0 {
            mask.fallback = Some(API_MASK);
        }
        if current != API_MASK && self.set(SMOOTH_MOTION_MASK, API_MASK, "SMOOTH_MOTION_MASK") {
            mask.applied = true;
            info!("NVIDIA Smooth Motion API mask set to DX12|DX11|Vulkan");
        }

        if let Some((current, own)) = self.read(ULL_CPL_STATE, "ULL_CPL_STATE") {
            overrides.ull_cpl = save(current, own, "Ultra Low Latency CPL state", "Off");
            if current != CPL_STATE_ULTRA
                && self.set(ULL_CPL_STATE, CPL_STATE_ULTRA, "ULL_CPL_STATE")
            {
                overrides.ull_cpl.applied = true;
                info!("NVIDIA Ultra Low Latency CPL state set to Ultra");
            }
        }
        if let Some((current, own)) = self.read(ULL_ENABLED, "ULL_ENABLED") {
            overrides.ull_enabled = save(current, own, "Ultra Low Latency enabled", "Off");
            if current != 1 && self.set(ULL_ENABLED, 1, "ULL_ENABLED") {
                overrides.ull_enabled.applied = true;
                info!("NVIDIA Ultra Low Latency enabled");
            }
        }
        already_enabled
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn rust_nvcp_restore_left_overrides() {
    restore_left_overrides(&lock_state());
}

#[unsafe(no_mangle)]
pub extern "C" fn rust_nvcp_is_available() -> bool {
    let state = lock_state();
    restore_left_overrides(&state);
    state.active.is_some()
        || Api::load()
            .and_then(Session::create)
            .and_then(|session| session.load_settings())
            .is_ok()
}

/// Whether any of the requested overrides is in effect
#[unsafe(no_mangle)]
pub extern "C" fn rust_nvcp_streaming_start(
    fps: i32,
    apply_frame_limit: bool,
    disable_frame_limit: bool,
    disable_vsync: bool,
    apply_smooth_motion: bool,
) -> bool {
    const VSYNC_FORCE_OFF: u32 = 0x0841_6747;

    let mut state = lock_state();
    restore_left_overrides(&state);
    state.overrides = None;
    if !apply_frame_limit && !disable_frame_limit && !disable_vsync && !apply_smooth_motion {
        return false;
    }
    let disable_frame_limit = disable_frame_limit && !apply_frame_limit;
    if apply_frame_limit && fps <= 0 {
        warn!("NVIDIA Control Panel limiter requested with non-positive FPS");
    }
    let apply_frame_limit = apply_frame_limit && fps > 0;

    if state.active.is_none() {
        state.active = Active::open();
    }
    let Some(active) = &state.active else {
        return false;
    };
    let mut overrides = Overrides {
        profile_is_global: Some(active.is_global),
        ..Default::default()
    };
    let save = |own: Option<u32>| Saved {
        applied: true,
        had_override: own.is_some(),
        value: own,
        fallback: None,
    };
    if (apply_frame_limit || disable_frame_limit)
        && let Some((current, own)) = active.read(FRL_FPS, "FRL_FPS")
        && (apply_frame_limit || current != 0)
    {
        let limit = if apply_frame_limit {
            fps.clamp(1, 1023) as u32
        } else {
            0
        };
        if active.set(FRL_FPS, limit, "FRL_FPS") {
            overrides.frame_limit = save(own);
            if apply_frame_limit {
                info!("NVIDIA Control Panel frame limiter set to {limit}");
            } else {
                info!("NVIDIA Control Panel frame limiter disabled for stream");
            }
        }
    }
    if disable_vsync
        && let Some((_, own)) = active.read(VSYNCMODE, "VSYNCMODE")
        && active.set(VSYNCMODE, VSYNC_FORCE_OFF, "VSYNCMODE")
    {
        overrides.vsync = save(own);
        info!("NVIDIA Control Panel VSYNC forced off for stream");
    }
    let already_enabled = apply_smooth_motion && active.enable_smooth_motion(&mut overrides);

    let applied = overrides.is_applied();
    let saved =
        applied && log_step(active.session.save_settings(), "DRS_SaveSettings(stream)").is_some();
    if saved {
        active.log_readback();
    }
    state.overrides = Some(overrides);
    if saved && write_recovery_file(overrides) {
        state.owns_recovery_file = true;
    }
    applied || already_enabled
}

#[unsafe(no_mangle)]
pub extern "C" fn rust_nvcp_streaming_stop() {
    let mut state = lock_state();
    let active = state.active.take();
    let overrides = state.overrides.take();
    if active.is_none() {
        return;
    }
    drop(active);
    if overrides.is_none_or(|overrides| restore(overrides).is_some()) {
        delete_recovery_file();
    } else {
        warn!("Failed to restore NVIDIA Control Panel overrides");
    }
    state.owns_recovery_file = false;
}
