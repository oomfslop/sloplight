//! What the build passes in the environment, empty without it

const fn get(value: Option<&'static str>) -> &'static str {
    match value {
        Some(value) => value,
        None => "",
    }
}

pub const NAME: &str = get(option_env!("PROJECT_NAME"));
pub const VERSION: &str = get(option_env!("PROJECT_VERSION"));
pub const PRERELEASE: &str = get(option_env!("PROJECT_VERSION_PRERELEASE"));
pub const COMMIT: &str = get(option_env!("PROJECT_VERSION_COMMIT"));
pub const BRANCH: &str = get(option_env!("PROJECT_VERSION_BRANCH"));
pub const RELEASE_DATE: &str = get(option_env!("PROJECT_RELEASE_DATE"));
pub const PUBLISHER_NAME: &str = get(option_env!("PUBLISHER_NAME"));
pub const PUBLISHER_WEBSITE: &str = get(option_env!("PUBLISHER_WEBSITE"));
pub const PUBLISHER_ISSUE_URL: &str = get(option_env!("PUBLISHER_ISSUE_URL"));
/// Relative to the working directory in some packages
pub const ASSETS: &str = get(option_env!("ASSETS_DIR"));
/// Of the names of the tray icons in the theme, empty without a tray
#[cfg(target_os = "linux")]
pub const TRAY_PREFIX: &str = get(option_env!("TRAY_PREFIX"));
#[cfg(windows)]
pub const APP_USER_MODEL_ID: &str = get(option_env!("APP_USER_MODEL_ID"));
#[cfg(windows)]
pub const VIGEMBUS_VERSION: &str = get(option_env!("VIGEMBUS_PACKAGED_VERSION"));

/// Whether the version has prerelease identifiers, other than of the stable channel
pub fn is_prerelease() -> bool {
    let version = VERSION.strip_prefix(['v', 'V']).unwrap_or(VERSION);
    let version = version.split('+').next().unwrap_or_default();
    let Some((core, prerelease)) = version.split_once('-') else {
        return false;
    };
    core.split('.')
        .take(3)
        .all(|part| part.parse::<u32>().is_ok())
        && prerelease
            .split('.')
            .find(|identifier| !identifier.is_empty())
            .is_some_and(|channel| !channel.eq_ignore_ascii_case("stable"))
}
