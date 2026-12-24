//! The RTX HDR settings of the NVIDIA App. They are only read.

use std::path::{Path, PathBuf};

use log::{debug, warn};
use parking_lot::Mutex;

use crate::nvapi::{
    Api, BASE_PROFILE_LOCATION, CURRENT_PROFILE_LOCATION, GLOBAL_PROFILE_LOCATION, Profile, Session,
};

#[derive(Clone, Copy, Debug, Default)]
pub struct Dials {
    /// 0 to 200, like the saturation
    pub contrast: Option<i32>,
    pub saturation: Option<i32>,
    pub middle_gray: Option<i32>,
    pub peak_brightness: Option<i32>,
}

impl Dials {
    pub fn is_any_set(&self) -> bool {
        self.contrast
            .or(self.saturation)
            .or(self.middle_gray)
            .or(self.peak_brightness)
            .is_some()
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Profiles {
    pub application: Dials,
    pub global: Dials,
}

fn read_dial(
    session: &Session,
    profile: Profile,
    name: &str,
    id: u32,
    range: std::ops::RangeInclusive<u32>,
    is_application: bool,
) -> Option<i32> {
    static WARNED: Mutex<Vec<(String, u32)>> = Mutex::new(Vec::new());

    let setting = session.get_setting(profile, id).ok()??;
    debug!(
        "RTX HDR: GetSetting {id:#x} [{name} app={}] type={} loc={} predef={} u32={}",
        u8::from(is_application),
        setting.kind,
        setting.location,
        setting.is_current_predefined,
        setting.value
    );
    let inherited = if is_application {
        BASE_PROFILE_LOCATION
    } else {
        GLOBAL_PROFILE_LOCATION
    };
    if setting.kind != 0
        || (setting.location != CURRENT_PROFILE_LOCATION && setting.location != inherited)
    {
        return None;
    }
    if !range.contains(&setting.value) {
        let mut warned = WARNED.lock();
        let key = (name.to_owned(), id);
        if !warned.contains(&key) {
            warn!(
                "RTX HDR: ignoring invalid NVIDIA profile setting {id:#x} value {} in profile '{name}': outside {range:?}",
                setting.value
            );
            warned.push(key);
        }
        return None;
    }
    Some(setting.value as i32)
}

fn read_dials(session: &Session, profile: Profile, name: &str, is_application: bool) -> Dials {
    let read = |id, range| read_dial(session, profile, name, id, range, is_application);
    Dials {
        peak_brightness: read(0x00DD_48FC, 400..=2000),
        middle_gray: read(0x00DD_48FD, 10..=100),
        contrast: read(0x00DD_48FE, 0..=200),
        saturation: read(0x00DD_48FF, 0..=200),
    }
}

/// None if the driver can't tell. It can take over 100 ms.
pub fn look_up(executable: &str) -> Option<Profiles> {
    let session = Session::create(Api::load().ok()?).ok()?;
    session.load_settings().ok()?;

    let path = Path::new(executable);
    let application = (!executable.is_empty())
        .then(|| {
            let normalized: PathBuf = path.components().collect();
            session
                .find_application(&normalized.to_string_lossy().replace('\\', "/"))
                .or_else(|| session.find_application(&path.file_name()?.to_string_lossy()))
        })
        .flatten();
    let name = application.map(|profile| {
        session
            .get_profile_name(profile)
            .unwrap_or_else(|| "application".into())
    });
    let profiles = Profiles {
        application: application
            .zip(name.as_deref())
            .map(|(profile, name)| read_dials(&session, profile, name, true))
            .unwrap_or_default(),
        global: session
            .get_base_profile()
            .map(|profile| read_dials(&session, profile, "global", false))
            .unwrap_or_default(),
    };
    debug!(
        "RTX HDR: resolved '{executable}' app_profile='{}' {profiles:?}",
        name.unwrap_or_default()
    );
    Some(profiles)
}
