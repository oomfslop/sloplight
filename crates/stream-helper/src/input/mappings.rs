//! Gamepad mappings: the bundled database, a newer downloaded one and the user's own,
//! which Moonlight keeps in its preferences

use std::collections::BTreeMap;
use std::ffi::CString;
use std::path::PathBuf;
use std::sync::{Arc, Once};
use std::time::Duration;

use sdl3_sys::everything::*;

use crate::session::get_sdl_error;

pub fn apply() {
    static FETCH: Once = Once::new();
    FETCH.call_once(|| {
        std::thread::spawn(|| match fetch_database() {
            Ok(true) => info!("Downloaded updated gamepad mappings"),
            Ok(false) => info!("Gamepad mappings are up to date"),
            Err(e) => warn!("Failed to download updated gamepad mappings: {e}"),
        });
    });

    load_database(include_bytes!("../../assets/gamecontrollerdb.txt"));
    if let Some(path) = get_database_cache_path()
        && let Ok(db) = std::fs::read(&path)
        && !load_database(&db)
    {
        // Try deleting the cached mapping list just in case it's corrupt
        let _ = std::fs::remove_file(path);
    }

    for (guid, mapping) in get_user_mappings() {
        let mapping = format!("{guid},{mapping}");
        match unsafe { SDL_AddGamepadMapping(CString::new(mapping.as_str()).unwrap_or_default().as_ptr()) } {
            1 => info!("Loaded saved user mapping: {mapping}"),
            0 => {}
            _ => warn!("Unable to add mapping: {mapping}"),
        }
    }
}

fn load_database(db: &[u8]) -> bool {
    let new_mappings = unsafe { SDL_AddGamepadMappingsFromIO(SDL_IOFromConstMem(db.as_ptr().cast(), db.len()), true) };
    if new_mappings < 0 {
        error!("Error loading gamepad mappings: {}", get_sdl_error());
    } else {
        info!("Loaded {new_mappings} new gamepad mappings");
    }
    new_mappings >= 0
}

fn get_database_cache_path() -> Option<PathBuf> {
    Some(dirs::cache_dir()?.join("sloplight").join("gamecontrollerdb.txt"))
}

/// For the next stream; false if the cached one is from today
fn fetch_database() -> Result<bool, Box<dyn std::error::Error>> {
    let path = get_database_cache_path().ok_or("no cache directory")?;
    let age = std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|modified| modified.elapsed().ok());
    if age.is_some_and(|age| age < Duration::from_secs(24 * 60 * 60)) {
        return Ok(false);
    }
    let tls = ureq::tls::TlsConfig::builder()
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .build();
    let agent = ureq::Agent::config_builder()
        .https_only(true)
        .timeout_global(Some(Duration::from_secs(30)))
        .tls_config(tls)
        .build()
        .new_agent();
    let db = agent.get("https://moonlight-stream.org/SDL_GameControllerDB/gamecontrollerdb.txt").call()?.body_mut().read_to_vec()?;
    if db.is_empty() {
        return Err("empty response".into());
    }
    std::fs::create_dir_all(path.parent().unwrap())?;
    // Another stream may be starting and reading the old one
    let partial = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&partial, db)?;
    std::fs::rename(partial, path)?;
    Ok(true)
}

/// GUID -> the rest of the mapping. What SDL_GAMECONTROLLERCONFIG has is saved,
/// and overrides what was saved before.
fn get_user_mappings() -> BTreeMap<String, String> {
    let saved = preferences::read();
    let mut mappings = saved.clone();
    let hint = unsafe { SDL_GetHint(SDL_HINT_GAMECONTROLLERCONFIG).as_ref() };
    if let Some(hint) = hint.map(|h| unsafe { std::ffi::CStr::from_ptr(h) }.to_string_lossy()) {
        mappings.extend(hint.lines().filter_map(|line| line.split_once(',')).map(|(guid, mapping)| (guid.into(), mapping.into())));
    }
    if mappings != saved {
        preferences::write(&mappings);
    }
    mappings
}

#[cfg(target_os = "macos")]
mod preferences {
    use std::collections::BTreeMap;

    use objc2::AllocAnyThread;
    use objc2::rc::Retained;
    use objc2_foundation::{NSString, NSUserDefaults, ns_string};

    fn open() -> Option<Retained<NSUserDefaults>> {
        NSUserDefaults::initWithSuiteName(NSUserDefaults::alloc(), Some(ns_string!("com.moonlight-stream.Moonlight")))
    }

    pub fn read() -> BTreeMap<String, String> {
        let Some(defaults) = open() else { return BTreeMap::new() };
        let get = |i: isize, key| Some(defaults.stringForKey(&NSString::from_str(&format!("gcmapping.{i}.{key}")))?.to_string());
        (1..=defaults.integerForKey(ns_string!("gcmapping.size"))).filter_map(|i| Some((get(i, "guid")?, get(i, "mapping")?))).collect()
    }

    pub fn write(mappings: &BTreeMap<String, String>) {
        let Some(defaults) = open() else { return };
        for (i, (guid, mapping)) in mappings.iter().enumerate() {
            for (key, value) in [("guid", guid), ("mapping", mapping)] {
                let key = NSString::from_str(&format!("gcmapping.{}.{key}", i + 1));
                unsafe { defaults.setObject_forKey(Some(&NSString::from_str(value)), &key) };
            }
        }
        defaults.setInteger_forKey(mappings.len() as isize, ns_string!("gcmapping.size"));
    }
}

#[cfg(windows)]
mod preferences {
    use std::collections::BTreeMap;

    use windows_registry::CURRENT_USER;

    const KEY: &str = r"Software\Moonlight Game Streaming Project\Moonlight\gcmapping";

    pub fn read() -> BTreeMap<String, String> {
        let Ok(key) = CURRENT_USER.open(KEY) else { return BTreeMap::new() };
        let get = |i: u32| {
            let mapping = key.open(i.to_string()).ok()?;
            Some((mapping.get_string("guid").ok()?, mapping.get_string("mapping").ok()?))
        };
        (1..=key.get_u32("size").unwrap_or(0)).filter_map(get).collect()
    }

    pub fn write(mappings: &BTreeMap<String, String>) {
        let save = || {
            let key = CURRENT_USER.create(KEY)?;
            for (i, (guid, mapping)) in mappings.iter().enumerate() {
                let entry = key.create((i + 1).to_string())?;
                entry.set_string("guid", guid)?;
                entry.set_string("mapping", mapping)?;
            }
            key.set_u32("size", mappings.len() as u32)
        };
        if let Err(e) = save() {
            warn!("Failed to save gamepad mappings: {e}");
        }
    }
}

#[cfg(target_os = "linux")]
mod preferences {
    use std::collections::BTreeMap;

    pub fn read() -> BTreeMap<String, String> {
        let path = dirs::config_dir().unwrap_or_default().join("Moonlight Game Streaming Project/Moonlight.conf");
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let values: BTreeMap<_, _> = text
            .lines()
            .skip_while(|line| *line != "[gcmapping]")
            .skip(1)
            .take_while(|line| !line.starts_with('['))
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key, value.trim_matches('"')))
            .collect();
        (1..)
            .map_while(|i| Some((*values.get(&*format!(r"{i}\guid"))?, *values.get(&*format!(r"{i}\mapping"))?)))
            .map(|(guid, mapping)| (guid.into(), mapping.into()))
            .collect()
    }

    // ponytail: SDL_GAMECONTROLLERCONFIG applies but isn't saved, do so once the launcher can edit mappings
    pub fn write(_: &BTreeMap<String, String>) {}
}
