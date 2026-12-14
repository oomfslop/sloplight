use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::ffi::c_int;
use std::fs::File;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::{Component, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};

use log::{error, warn};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

#[cfg(target_os = "linux")]
use crate::http::RawStr;
use crate::remote_session;
use crate::state::{self, Load, Paths, get_children, get_flag, get_integer, text};

#[repr(C)]
pub struct Platform {
    /// Locks or unlocks the apps file for this thread, recursively
    pub lock_file: unsafe extern "C" fn(lock: bool),
    /// platf::linux_security::open_readonly_beneath, for kernels without openat2
    #[cfg(target_os = "linux")]
    open_beneath: unsafe extern "C" fn(
        root: c_int,
        relative: RawStr,
        device: u64,
        owner: u32,
        private: bool,
    ) -> c_int,
}

static PLATFORM: OnceLock<Platform> = OnceLock::new();
static ASSETS: OnceLock<String> = OnceLock::new();

pub fn init(platform: Platform, assets: String) {
    let _ = PLATFORM.set(platform);
    let _ = ASSETS.set(assets);
}

pub fn try_platform() -> Option<&'static Platform> {
    PLATFORM.get()
}

fn get_assets() -> &'static str {
    ASSETS.get().map_or("", String::as_str)
}

const PNG_SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
const MAXIMUM_IMAGE_BYTES: u64 = 16 * 1024 * 1024;

/// The machine host serves only the immutable assets and its private covers
fn is_machine_host() -> bool {
    cfg!(target_os = "linux")
        && std::env::var_os("VIBESHINE_MACHINE_HOST").is_some_and(|value| value == "1")
}

/// The relative path below root, none if it isn't strictly below it
#[cfg(target_os = "linux")]
fn get_confined_path(path: &Path, root: &Path) -> Option<PathBuf> {
    let normalize = |path: &Path| {
        let mut normal = PathBuf::new();
        for component in path.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir
                    if matches!(normal.components().next_back(), Some(Component::Normal(_))) =>
                {
                    normal.pop();
                }
                component => normal.push(component),
            }
        }
        normal
    };
    let (path, root) = (normalize(path), normalize(root));
    if !path.is_absolute() || !root.is_absolute() {
        return None;
    }
    let relative = path.strip_prefix(&root).ok()?;
    (relative.components().next().is_some()
        && relative
            .components()
            .all(|component| matches!(component, Component::Normal(_))))
    .then(|| relative.to_path_buf())
}

#[cfg(target_os = "linux")]
fn read_machine_image(path: &str, complete: bool) -> Option<Vec<u8>> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let candidate = Path::new(path);
    let assets = Path::new(get_assets());
    let covers = Path::new(&crate::config::get_appdata()).join("covers");
    if !candidate.is_absolute() {
        return None;
    }
    let (relative, root, immutable) = match get_confined_path(candidate, assets) {
        Some(relative) => (relative, assets.to_path_buf(), true),
        None => (get_confined_path(candidate, &covers)?, covers, false),
    };
    let (directory_mode, file_mode, owner) = if immutable {
        (0o755, 0o644, 0)
    } else {
        (0o700, 0o600, unsafe { libc::geteuid() })
    };
    let open = |path: &Path, flags| {
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let fd = unsafe { libc::open(path.as_ptr(), flags) };
        (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
    };
    let stat = |fd: &OwnedFd| {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        (unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) } == 0).then_some(stat)
    };
    let root_fd = open(
        &root,
        libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
    )?;
    let root_stat = stat(&root_fd)?;
    if root_stat.st_mode & libc::S_IFMT != libc::S_IFDIR
        || root_stat.st_mode & 0o7777 != directory_mode
        || root_stat.st_uid != owner
    {
        return None;
    }
    let relative_c = std::ffi::CString::new(relative.as_os_str().as_bytes()).ok()?;
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW) as u64;
    how.resolve = libc::RESOLVE_BENEATH
        | libc::RESOLVE_NO_MAGICLINKS
        | libc::RESOLVE_NO_SYMLINKS
        | libc::RESOLVE_NO_XDEV;
    let mut fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root_fd.as_raw_fd(),
            relative_c.as_ptr(),
            &raw const how,
            size_of_val(&how),
        )
    } as c_int;
    if fd < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOSYS) {
        let relative = relative.to_string_lossy();
        fd = unsafe {
            (PLATFORM.get()?.open_beneath)(
                root_fd.as_raw_fd(),
                relative.as_ref().into(),
                root_stat.st_dev,
                owner,
                !immutable,
            )
        };
    }
    drop(root_fd);
    if fd < 0 {
        return None;
    }
    let file = unsafe { OwnedFd::from_raw_fd(fd) };
    let before = stat(&file)?;
    if before.st_mode & libc::S_IFMT != libc::S_IFREG
        || before.st_size < 8
        || before.st_size as u64 > MAXIMUM_IMAGE_BYTES
        || before.st_mode & 0o7777 != file_mode
        || before.st_uid != owner
    {
        return None;
    }
    let mut bytes = vec![0; if complete { before.st_size as usize } else { 8 }];
    std::io::Read::read_exact(&mut File::from(file.try_clone().ok()?), &mut bytes).ok()?;
    let after = stat(&file)?;
    let same = |a: &libc::stat, b: &libc::stat| {
        (a.st_dev, a.st_ino, a.st_mode, a.st_uid, a.st_gid, a.st_size)
            == (b.st_dev, b.st_ino, b.st_mode, b.st_uid, b.st_gid, b.st_size)
            && (a.st_mtime, a.st_mtime_nsec, a.st_ctime, a.st_ctime_nsec)
                == (b.st_mtime, b.st_mtime_nsec, b.st_ctime, b.st_ctime_nsec)
    };
    (same(&before, &after) && bytes.starts_with(&PNG_SIGNATURE)).then_some(bytes)
}

#[cfg(not(target_os = "linux"))]
fn read_machine_image(_: &str, _: bool) -> Option<Vec<u8>> {
    None
}

fn read_image_header(path: &str) -> Option<Vec<u8>> {
    if is_machine_host() {
        return read_machine_image(path, false);
    }
    let mut header = vec![0; 8];
    std::io::Read::read_exact(&mut File::open(path).ok()?, &mut header).ok()?;
    Some(header)
}

/// The path a configured image is served from, none for the default image
pub fn validate_image(path: &str) -> Option<String> {
    let is_png =
        |path: &str| read_image_header(path).is_some_and(|bytes| bytes.starts_with(&PNG_SIGNATURE));
    if !Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("png"))
    {
        return None;
    }
    let asset = Path::new(get_assets())
        .join(path)
        .to_string_lossy()
        .into_owned();
    if let Some(bytes) = read_image_header(&asset) {
        return bytes.starts_with(&PNG_SIGNATURE).then_some(asset);
    }
    if path == "./assets/steam.png" {
        return Some(
            Path::new(get_assets())
                .join("steam.png")
                .to_string_lossy()
                .into_owned(),
        );
    }
    is_png(path).then(|| path.to_owned())
}

/// The SHA-256 of an image file in hex
fn hash_image(path: &str) -> Option<String> {
    let bytes = if is_machine_host() {
        read_machine_image(path, true)?
    } else {
        std::fs::read(path).unwrap_or_default()
    };
    Some(hex::encode(ring::digest::digest(
        &ring::digest::SHA256,
        &bytes,
    )))
}

/// The key the web UI caches a configured image under
pub fn get_image_version(path: &str, art_version: &str) -> String {
    let validated = validate_image(path);
    let identity = validated.as_deref().unwrap_or(path);
    let mut crc = crc32fast::Hasher::new();
    crc.update(art_version.as_bytes());
    crc.update(&[0]);
    crc.update(identity.as_bytes());
    let stamp = validated
        .and_then(|path| std::fs::metadata(path).ok())
        .and_then(|metadata| {
            let modified = metadata
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?;
            Some(format!("{}-{}", modified.as_nanos(), metadata.len()))
        });
    format!(
        "{}-{}",
        crc.finalize(),
        stamp.as_deref().unwrap_or("unavailable")
    )
}

/// A configured image, none if it isn't a readable PNG
pub fn read_image(path: &str) -> Option<Vec<u8>> {
    let path = validate_image(path)?;
    let bytes = if is_machine_host() {
        read_machine_image(&path, true)?
    } else {
        let bytes = std::fs::read(&path).ok()?;
        if bytes.len() < 8 || bytes.len() as u64 > MAXIMUM_IMAGE_BYTES {
            return None;
        }
        bytes
    };
    bytes.starts_with(&PNG_SIGNATURE).then_some(bytes)
}

#[derive(Default)]
struct Published {
    path: String,
    apps: Arc<Vec<App>>,
}

static PUBLISHED: LazyLock<Mutex<Published>> = LazyLock::new(Default::default);

pub fn get_path() -> String {
    PUBLISHED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .path
        .clone()
}

pub fn get_published() -> Arc<Vec<App>> {
    PUBLISHED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .apps
        .clone()
}

#[derive(Deserialize)]
pub struct Settings {
    path: String,
    prep_cmds: Vec<PrepCmd>,
    legacy_auto_detect: bool,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct PrepCmd {
    pub do_cmd: String,
    pub undo_cmd: String,
    pub elevated: bool,
}

#[derive(Default, Clone)]
pub struct LosslessOverrides {
    pub performance_mode: Option<bool>,
    pub flow_scale: Option<i32>,
    pub resolution_scale: Option<i32>,
    pub scaling_type: Option<String>,
    pub sharpening: Option<i32>,
    pub anime4k_size: Option<String>,
    pub anime4k_vrs: Option<bool>,
}

/// Enums are their C++ values
#[derive(Clone, Default)]
pub struct App {
    pub configured_index: usize,
    pub uuid: String,
    pub name: String,
    pub cmd: String,
    pub working_dir: String,
    pub output: String,
    pub output_name_override: Option<String>,
    pub image_path: String,
    pub id: String,
    pub art_version: String,
    pub id_aliases: Vec<String>,
    pub prep_cmds: Vec<PrepCmd>,
    pub detached: Vec<String>,
    pub steam_id: String,
    pub steam_install_dir: String,
    pub lutris_id: String,
    pub lutris_directory: String,
    pub game_paths: Vec<String>,
    pub unsupported_playnite_entry: bool,
    pub elevated: bool,
    pub virtual_screen: bool,
    pub remote_monitor_profile: bool,
    pub monitor_target: Option<Value>,
    pub prefer_10bit_sdr: Option<bool>,
    pub virtual_display_mode_override: Option<u8>,
    pub virtual_display_layout_override: Option<u8>,
    pub dd_config_option_override: Option<u8>,
    pub auto_detach: bool,
    pub wait_all: bool,
    pub exit_timeout: i32,
    pub gen1_framegen_fix: bool,
    pub gen2_framegen_fix: bool,
    pub frame_generation_enabled: bool,
    pub frame_generation_provider: String,
    pub lossless_scaling_enabled: bool,
    pub lossless_scaling_framegen: bool,
    pub lossless_scaling_target_fps: Option<i32>,
    pub lossless_scaling_rtss_limit: Option<i32>,
    pub lossless_scaling_profile: String,
    pub lossless_scaling_recommended: LosslessOverrides,
    pub lossless_scaling_custom: LosslessOverrides,
    pub lossless_scaling_launch_delay_seconds: i32,
    pub lossless_scaling_legacy_auto_detect: bool,
    pub config_overrides: Map<String, Value>,
}

/// The environment apps start with, kept in the order of the process environment
#[derive(Default, Clone)]
pub struct Env(pub Vec<(String, String)>);

impl Env {
    fn create(tree: &Value) -> Result<Env, String> {
        let mut env = Env(std::env::vars_os()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect());
        // The machine host daemon keeps its own HOME; apps run in the session account.
        #[cfg(target_os = "linux")]
        if std::env::var_os("VIBESHINE_MACHINE_HOST").is_some()
            && let (Ok(home), Ok(user)) = (
                std::env::var("VIBESHINE_SESSION_HOME"),
                std::env::var("VIBESHINE_SESSION_USER"),
            )
            && !home.is_empty()
            && !user.is_empty()
        {
            *env.get_mut("HOME") = home.clone();
            *env.get_mut("USER") = user.clone();
            *env.get_mut("LOGNAME") = user;
            *env.get_mut("XDG_CONFIG_HOME") = format!("{home}/.config");
            *env.get_mut("XDG_DATA_HOME") = format!("{home}/.local/share");
        }
        for (name, value) in get_children(tree.get("env")) {
            if name.is_empty() || name.contains('=') {
                warn!("Skipping invalid environment variable name [{name}]");
                continue;
            }
            let value = env.expand(&text(value))?;
            *env.get_mut(name) = value;
        }
        Ok(env)
    }

    /// Adds the variable, empty, if it's missing
    pub fn get_mut(&mut self, name: &str) -> &mut String {
        // Windows variable names are case insensitive, which matters for appending to PATH
        let index = match self.0.iter().position(|(existing, _)| {
            if cfg!(windows) {
                existing.eq_ignore_ascii_case(name)
            } else {
                existing == name
            }
        }) {
            Some(index) => index,
            None => {
                self.0.push((name.to_owned(), String::new()));
                self.0.len() - 1
            }
        };
        &mut self.0[index].1
    }

    /// Substitutes `$(NAME)` with the variable and `$$` with `$`
    fn expand(&mut self, value: &str) -> Result<String, String> {
        let mut expanded = String::new();
        let mut start = 0;
        let mut search = 0;
        while let Some(offset) = value[search..].find('$') {
            let dollar = search + offset;
            match value.as_bytes().get(dollar + 1) {
                Some(b'(') => {
                    expanded.push_str(&value[start..dollar]);
                    let mut depth = 0;
                    let end = value
                        .bytes()
                        .enumerate()
                        .skip(dollar + 1)
                        .find_map(|(i, c)| {
                            match c {
                                b'(' => depth += 1,
                                b')' => depth -= 1,
                                _ => {}
                            }
                            (depth == 0).then_some(i)
                        });
                    let end = end.ok_or("Missing closing bracket ')'")?;
                    expanded.push_str(self.get_mut(&value[dollar + 2..end]));
                    start = end + 1;
                    search = end;
                }
                Some(b'$') => {
                    expanded.push_str(&value[start..=dollar]);
                    start = dollar + 2;
                    search = dollar + 2;
                }
                Some(_) => search = dollar + 1,
                None => break,
            }
        }
        expanded.push_str(&value[start..]);
        Ok(expanded)
    }

    fn expand_field(&mut self, app: &Value, key: &str) -> Result<Option<String>, String> {
        app.get(key)
            .map(|value| self.expand(&text(value)))
            .transpose()
    }
}

pub fn is_monitor_profile(app: &Value) -> bool {
    app.get("remote-monitor-profile") == Some(&Value::Bool(true))
}

fn is_monitor_target(target: &Value) -> bool {
    let Some(target) = target.as_object().filter(|target| target.len() == 3) else {
        return false;
    };
    let field = |key| target.get(key).and_then(Value::as_str);
    matches!(field("platform"), Some("linux-drm" | "windows-device"))
        && matches!(field("kind"), Some("physical" | "shared-virtual"))
        && field("id").is_some_and(|id| {
            !id.is_empty() && id.len() <= 4096 && !id.contains(['\r', '\n', '\0'])
        })
}

/// Why a marked Remote Monitor profile is invalid among the configured UUIDs
pub fn get_monitor_profile_error(app: &Value, uuids: &[String]) -> Option<&'static str> {
    if !is_monitor_profile(app) {
        return None;
    }
    if app
        .get("remote-monitor-target")
        .is_some_and(|target| !is_monitor_target(target))
    {
        return Some("Remote Monitor target requires literal platform, kind, and exact id fields.");
    }
    let Some(uuid) = app.get("uuid").and_then(Value::as_str) else {
        return Some("Remote Monitor profile requires a valid literal UUID.");
    };
    get_profile_uuid_error(uuid, uuids)
}

/// Marked profiles require a literal, non-nil UUID outside every fixed control
/// identity, unique among all configured rows
pub fn get_profile_uuid_error(uuid: &str, uuids: &[String]) -> Option<&'static str> {
    match uuid::Uuid::try_parse(uuid) {
        Ok(parsed) if uuid.len() == 36 && parsed.is_nil() => {
            Some("Remote Monitor profile requires a non-nil UUID.")
        }
        Ok(_) if uuid.len() == 36 => {
            if remote_session::is_control_uuid(uuid) {
                Some("Remote Monitor profile UUID is reserved for a builtin control.")
            } else if uuids
                .iter()
                .filter(|other| other.eq_ignore_ascii_case(uuid))
                .count()
                > 1
            {
                Some("Remote Monitor profile UUID conflicts with another configured application.")
            } else {
                None
            }
        }
        _ => Some("Remote Monitor profile requires a valid literal UUID."),
    }
}

pub fn parse_file(content: &str) -> Result<Value, String> {
    serde_json::from_str(content.strip_prefix('\u{feff}').unwrap_or(content))
        .map_err(|e| e.to_string())
}

/// The UUIDs apps are configured with: literal for Remote Monitor profiles, expanded otherwise
fn get_configured_uuids(env: &mut Env, apps: &[&Value]) -> Result<Vec<String>, String> {
    apps.iter()
        .map(|app| {
            if is_monitor_profile(app) {
                Ok(app
                    .get("uuid")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned())
            } else {
                Ok(env.expand_field(app, "uuid")?.unwrap_or_default())
            }
        })
        .collect()
}

pub fn get_uuids(tree: &Value) -> Result<Vec<String>, String> {
    let apps: Vec<_> = get_children(tree.get("apps"))
        .into_iter()
        .map(|(_, app)| app)
        .collect();
    Env::create(tree)
        .and_then(|mut env| get_configured_uuids(&mut env, &apps))
        .map_err(|e| {
            error!("Couldn't read the app UUIDs: {e}");
            "Unable to read the configured app UUIDs".into()
        })
}

fn get_int(app: &Value, key: &str) -> Option<i32> {
    app.get(key)
        .and_then(get_integer)
        .and_then(|value| value.try_into().ok())
}

fn get_lenient_int(node: &Value, key: &str) -> Option<i32> {
    parse_int_prefix(&text(node.get(key)?))
}

/// Like std::stoi: leading whitespace, a sign and digits, ignoring what follows
pub fn parse_int_prefix(text: &str) -> Option<i32> {
    let text = text.trim_start();
    let digits = text
        .char_indices()
        .find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && (c == '-' || c == '+'))))
        .map_or(text.len(), |(i, _)| i);
    text[..digits].parse().ok()
}

fn get_lenient_flag(node: &Value, key: &str) -> Option<bool> {
    let value = node.get(key)?;
    get_flag(value).or_else(|| match text(value).to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    })
}

fn parse_lossless_overrides(node: Option<&Value>) -> LosslessOverrides {
    let Some(node) = node else {
        return LosslessOverrides::default();
    };
    LosslessOverrides {
        performance_mode: get_lenient_flag(node, "performance-mode"),
        flow_scale: get_lenient_int(node, "flow-scale"),
        resolution_scale: get_lenient_int(node, "resolution-scale"),
        scaling_type: node.get("scaling-type").map(|v| text(v).to_lowercase()),
        sharpening: get_lenient_int(node, "sharpening"),
        anime4k_size: node.get("anime4k-size").map(|v| text(v).to_uppercase()),
        anime4k_vrs: get_lenient_flag(node, "anime4k-vrs"),
    }
}

fn normalize_framegen_provider(value: &str) -> &'static str {
    let normalized: String = value
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match normalized.as_str() {
        "nvidia" | "smoothmotion" | "nvidiasmoothmotion" => "nvidia-smooth-motion",
        "game" | "gameprovided" | "gameprovider" => "game-provided",
        _ => "lossless-scaling",
    }
}

fn parse_app(
    app: &Value,
    configured_index: usize,
    env: &mut Env,
    settings: &Settings,
) -> Result<App, String> {
    let flag = |key| app.get(key).and_then(get_flag);
    let name = app.get("name").ok_or("No such node (name)")?;
    let name = env.expand(&text(name))?;

    let mut config_overrides = Map::new();
    if let Some(Value::Object(overrides)) = app.get("config-overrides") {
        for (key, value) in overrides {
            let encoded = match value {
                Value::Null => continue,
                Value::String(value) => match env.expand(value) {
                    Ok(value) => value,
                    Err(e) => {
                        warn!("Ignoring the remaining config overrides of {name}: {e}");
                        break;
                    }
                },
                value => value.to_string(),
            };
            if !encoded.is_empty() {
                config_overrides.insert(key.clone(), encoded.into());
            }
        }
    }

    let mut prep_cmds = Vec::new();
    if !flag("exclude-global-prep-cmd").unwrap_or(false) {
        for cmd in &settings.prep_cmds {
            prep_cmds.push(PrepCmd {
                do_cmd: env.expand(&cmd.do_cmd)?,
                undo_cmd: env.expand(&cmd.undo_cmd)?,
                elevated: cmd.elevated,
            });
        }
    }
    for (_, cmd) in get_children(app.get("prep-cmd")) {
        prep_cmds.push(PrepCmd {
            do_cmd: env.expand_field(cmd, "do")?.unwrap_or_default(),
            undo_cmd: env.expand_field(cmd, "undo")?.unwrap_or_default(),
            elevated: cmd.get("elevated").and_then(get_flag).unwrap_or(false),
        });
    }
    let detached = get_children(app.get("detached"))
        .into_iter()
        .map(|(_, cmd)| env.expand(&text(cmd)))
        .collect::<Result<_, _>>()?;

    let output = env.expand_field(app, "output")?.unwrap_or_default();
    let output_name_override = env.expand_field(app, "display-output")?;
    let cmd = env.expand_field(app, "cmd")?.unwrap_or_default();
    let unsupported_playnite_entry = cmd.is_empty()
        && (app
            .get("playnite-id")
            .is_some_and(|id| !text(id).is_empty())
            || flag("playnite-fullscreen").unwrap_or(false));
    let mut working_dir = env.expand_field(app, "working-dir")?.unwrap_or_default();
    // Windows paths can't contain quotes, users quote directories with spaces anyway
    if cfg!(windows) {
        working_dir.retain(|c| c != '"');
    }
    let steam_id = env.expand_field(app, "steam-id")?.unwrap_or_default();
    let steam_install_dir = env
        .expand_field(app, "steam-install-dir")?
        .unwrap_or_default();
    let lutris_id = env.expand_field(app, "lutris-id")?.unwrap_or_default();
    let lutris_directory = env
        .expand_field(app, "lutris-directory")?
        .unwrap_or_default();
    let mut game_paths = Vec::new();
    if let Some(node) = app.get("game-path") {
        let children = get_children(Some(node));
        let raw = if children.is_empty() {
            vec![text(node)]
        } else {
            children.into_iter().map(|(_, path)| text(path)).collect()
        };
        for path in raw {
            let path = env.expand(&path)?.replace('"', "");
            let path = path.trim();
            if !path.is_empty() {
                game_paths.push(path.to_owned());
            }
        }
    }
    let image_path = env.expand_field(app, "image-path")?.unwrap_or_default();
    let uuid = env.expand_field(app, "uuid")?.unwrap_or_default();

    let remote_monitor_profile = is_monitor_profile(app);
    let monitor_target = app
        .get("remote-monitor-target")
        .filter(|_| remote_monitor_profile)
        .cloned();

    let virtual_display_mode_override = app.get("virtual-display-mode").and_then(|mode| {
        ["disabled", "per_client", "shared"]
            .iter()
            .position(|&m| text(mode).to_lowercase() == m)
            .map(|i| i as u8)
    });
    let virtual_display_layout_override = app.get("virtual-display-layout").and_then(|layout| {
        [
            "exclusive",
            "extended",
            "extended_primary",
            "extended_isolated",
            "extended_primary_isolated",
        ]
        .iter()
        .position(|&l| text(layout).to_lowercase() == l)
        .map(|i| i as u8)
    });
    let dd_config_option_override = app.get("dd-configuration-option").and_then(|option| {
        [
            "disabled",
            "verify_only",
            "ensure_active",
            "ensure_primary",
            "ensure_only_display",
        ]
        .iter()
        .position(|o| text(option).trim().eq_ignore_ascii_case(o))
        .map(|i| i as u8)
    });

    let gen1 = flag("gen1-framegen-fix").or_else(|| flag("dlss-framegen-capture-fix"));
    let gen2 = flag("gen2-framegen-fix").unwrap_or(false);
    let requested_lossless_framegen = flag("lossless-scaling-framegen").unwrap_or(false);
    let lossless_scaling_enabled =
        flag("lossless-scaling-enabled").unwrap_or(requested_lossless_framegen);
    let mut frame_generation_provider = app
        .get("frame-generation-provider")
        .map_or("lossless-scaling", |provider| {
            normalize_framegen_provider(&text(provider))
        });
    // Well typed apps only take a string mode, others any scalar
    let well_typed = [
        "gen1-framegen-fix",
        "dlss-framegen-capture-fix",
        "gen2-framegen-fix",
        "lossless-scaling-framegen",
    ]
    .iter()
    .all(|key| app.get(key).is_none_or(Value::is_boolean))
        && app
            .get("frame-generation-provider")
            .is_none_or(Value::is_string);
    let mode = match app.get("frame-generation-mode") {
        Some(Value::String(mode)) => Some(mode.trim().to_lowercase()),
        Some(mode) if !well_typed => Some(text(mode).trim().to_lowercase()),
        _ => None,
    };
    let frame_generation_off = matches!(mode.as_deref(), Some("off" | "none" | "disabled"));
    let (frame_generation_enabled, lossless_scaling_framegen) = match &mode {
        Some(_) if frame_generation_off => {
            frame_generation_provider = "lossless-scaling";
            (false, false)
        }
        Some(mode) => {
            frame_generation_provider = normalize_framegen_provider(mode);
            (true, frame_generation_provider == "lossless-scaling")
        }
        None => (
            requested_lossless_framegen
                || frame_generation_provider == "game-provided"
                || frame_generation_provider == "nvidia-smooth-motion"
                || gen1.unwrap_or(false)
                || gen2,
            requested_lossless_framegen,
        ),
    };
    let positive = |key| get_int(app, key).filter(|&v| v > 0 && lossless_scaling_framegen);

    Ok(App {
        configured_index,
        uuid,
        name,
        cmd,
        working_dir,
        output,
        output_name_override,
        image_path,
        id: String::new(),
        art_version: String::new(),
        id_aliases: Vec::new(),
        prep_cmds,
        detached,
        steam_id,
        steam_install_dir,
        lutris_id,
        lutris_directory,
        game_paths,
        unsupported_playnite_entry,
        elevated: flag("elevated").unwrap_or(false),
        virtual_screen: flag("virtual-screen").unwrap_or(false),
        remote_monitor_profile,
        monitor_target,
        prefer_10bit_sdr: flag("prefer-10bit-sdr"),
        virtual_display_mode_override,
        virtual_display_layout_override,
        dd_config_option_override,
        auto_detach: flag("auto-detach").unwrap_or(true),
        wait_all: flag("wait-all").unwrap_or(true),
        exit_timeout: get_int(app, "exit-timeout").unwrap_or(10),
        gen1_framegen_fix: !frame_generation_off && (gen1.unwrap_or(false) || gen2),
        gen2_framegen_fix: false,
        frame_generation_enabled,
        frame_generation_provider: frame_generation_provider.into(),
        lossless_scaling_enabled,
        lossless_scaling_framegen,
        lossless_scaling_target_fps: positive("lossless-scaling-target-fps"),
        lossless_scaling_rtss_limit: positive("lossless-scaling-rtss-limit"),
        lossless_scaling_profile: if app
            .get("lossless-scaling-profile")
            .is_some_and(|p| text(p).eq_ignore_ascii_case("recommended"))
        {
            "recommended".into()
        } else {
            "custom".into()
        },
        lossless_scaling_recommended: parse_lossless_overrides(
            app.get("lossless-scaling-recommended"),
        ),
        lossless_scaling_custom: parse_lossless_overrides(app.get("lossless-scaling-custom")),
        lossless_scaling_launch_delay_seconds: get_int(app, "lossless-scaling-launch-delay")
            .unwrap_or(8)
            .max(0),
        lossless_scaling_legacy_auto_detect: flag("lossless-scaling-legacy-auto-detect")
            .unwrap_or(settings.legacy_auto_detect),
        config_overrides,
    })
}

#[derive(Default)]
struct AliasState {
    current_id: String,
    cover_fingerprint: String,
    aliases: BTreeSet<String>,
}

/// What the ID of an app is derived from
struct Identity<'a> {
    name: &'a str,
    uuid: &'a str,
    legacy_image: String,
    art_version: String,
}

fn hash_id(parts: &[&str], index: Option<usize>) -> String {
    let mut crc = crc32fast::Hasher::new();
    for part in parts {
        crc.update(part.as_bytes());
    }
    if let Some(index) = index {
        crc.update(index.to_string().as_bytes());
    }
    (crc.finalize() as i32).unsigned_abs().to_string()
}

fn calculate_ids(identity: &Identity, index: usize) -> (String, String) {
    let parts: &[&str] = if !identity.uuid.is_empty() {
        &[identity.uuid]
    } else if !identity.legacy_image.is_empty() {
        &[identity.name, &identity.legacy_image]
    } else {
        &[identity.name]
    };
    (hash_id(parts, None), hash_id(parts, Some(index)))
}

fn calculate_versioned_ids(identity: &Identity, index: usize) -> (String, String) {
    let parts = [identity.uuid, "\n", &identity.art_version];
    (hash_id(&parts, None), hash_id(&parts, Some(index)))
}

struct Ids {
    occupied: HashSet<String>,
    persisted: BTreeMap<String, AliasState>,
    active_uuids: HashSet<String>,
    changed: bool,
}

impl Ids {
    fn is_usable(&self, id: &str) -> bool {
        id.parse::<i32>().is_ok_and(|value| {
            value > 0
                && value.to_string() == id
                && remote_session::identify(value, "") == remote_session::Control::None
        })
    }

    fn is_available(&self, id: &str) -> bool {
        self.is_usable(id) && !self.occupied.contains(id)
    }

    /// Keeps the preferred ID unless it's taken, reserved or malformed
    fn get_available(&self, preferred: String, identity: &Identity, index: usize) -> String {
        let mut id = preferred;
        let mut attempt = 0u64;
        while !self.is_available(&id) {
            id = hash_id(
                &[
                    identity.name,
                    "\n",
                    identity.uuid,
                    "\n",
                    &identity.legacy_image,
                    "\n",
                    &identity.art_version,
                    "\ncollision\n",
                    &index.to_string(),
                    "\n",
                    &attempt.to_string(),
                ],
                None,
            );
            attempt += 1;
        }
        id
    }

    fn remember_alias(&self, state: &mut AliasState, alias: &str) {
        if self.is_usable(alias) && alias != state.current_id {
            state.aliases.insert(alias.to_owned());
        }
    }

    fn assign(&mut self, identity: &Identity, index: usize) -> (String, Vec<String>) {
        let legacy = calculate_ids(identity, index);
        if identity.uuid.is_empty() {
            let preferred = if self.is_available(&legacy.0) {
                legacy.0
            } else {
                legacy.1
            };
            let id = self.get_available(preferred, identity, index);
            self.occupied.insert(id.clone());
            return (id, Vec::new());
        }

        self.active_uuids.insert(identity.uuid.to_owned());
        let mut state = self.persisted.remove(identity.uuid).unwrap_or_else(|| {
            self.changed = true;
            AliasState {
                current_id: legacy.0.clone(),
                cover_fingerprint: identity.art_version.clone(),
                aliases: BTreeSet::new(),
            }
        });
        if state.current_id.is_empty() {
            state.current_id = legacy.0.clone();
            self.changed = true;
        }
        if state.cover_fingerprint.is_empty() {
            state.cover_fingerprint = identity.art_version.clone();
            self.changed = true;
        }
        // A UUID-only ID may already be cached with placeholder artwork on a client, including
        // after removal pruned our previous fingerprint. Version first-seen and existing
        // UUID-only entries too, so re-adding an app can't resurrect that stale client cache.
        if state.cover_fingerprint != identity.art_version
            || (!identity.art_version.is_empty() && state.current_id == legacy.0)
        {
            let previous = std::mem::take(&mut state.current_id);
            let versioned = calculate_versioned_ids(identity, index);
            let preferred = if self.is_available(&versioned.0) {
                versioned.0
            } else {
                versioned.1
            };
            state.current_id = self.get_available(preferred, identity, index);
            state.cover_fingerprint = identity.art_version.clone();
            self.remember_alias(&mut state, &previous);
            self.remember_alias(&mut state, &legacy.0);
            self.changed = true;
        }
        if !self.is_available(&state.current_id) {
            let versioned = calculate_versioned_ids(identity, index);
            let preferred = if self.is_available(&versioned.1) {
                versioned.1
            } else {
                legacy.1
            };
            state.current_id = self.get_available(preferred, identity, index);
            self.changed = true;
        }
        let result = (
            state.current_id.clone(),
            state.aliases.iter().cloned().collect(),
        );
        self.occupied.insert(state.current_id.clone());
        self.persisted.insert(identity.uuid.to_owned(), state);
        result
    }

    /// Forgets removed apps and drops aliases that are some app's ID or shared by several apps
    fn prune(&mut self, apps: &mut [App]) {
        let before = self.persisted.len();
        self.persisted
            .retain(|uuid, _| self.active_uuids.contains(uuid));
        self.changed |= self.persisted.len() != before;

        let current: HashSet<String> = apps.iter().map(|app| app.id.clone()).collect();
        let mut counts = HashMap::<String, usize>::new();
        for alias in apps.iter().flat_map(|app| &app.id_aliases) {
            *counts.entry(alias.clone()).or_default() += 1;
        }
        for app in apps.iter_mut().filter(|app| !app.uuid.is_empty()) {
            let mut seen = HashSet::new();
            let before = app.id_aliases.len();
            app.id_aliases.retain(|alias| {
                self.is_usable(alias)
                    && *alias != app.id
                    && seen.insert(alias.clone())
                    && !current.contains(alias)
                    && counts[alias] <= 1
            });
            self.changed |= app.id_aliases.len() != before;
            self.persisted.insert(
                app.uuid.clone(),
                AliasState {
                    current_id: app.id.clone(),
                    cover_fingerprint: app.art_version.clone(),
                    aliases: app.id_aliases.iter().cloned().collect(),
                },
            );
        }
    }
}

fn load_aliases(tree: &Value) -> BTreeMap<String, AliasState> {
    let aliases = tree.get("root").and_then(|root| root.get("app_id_aliases"));
    get_children(aliases)
        .into_iter()
        .filter(|(uuid, _)| !uuid.is_empty())
        .map(|(uuid, node)| {
            let state = AliasState {
                current_id: node.get("current_id").map(text).unwrap_or_default(),
                cover_fingerprint: node.get("cover_fingerprint").map(text).unwrap_or_default(),
                aliases: get_children(node.get("aliases"))
                    .into_iter()
                    .map(|(_, alias)| text(alias).trim().to_owned())
                    .filter(|alias| !alias.is_empty())
                    .collect(),
            };
            (uuid.to_owned(), state)
        })
        .filter(|(_, state)| !state.current_id.is_empty())
        .collect()
}

fn save_aliases(paths: &Paths, mut tree: Value, persisted: &BTreeMap<String, AliasState>) {
    let aliases: Map<String, Value> = persisted
        .iter()
        .filter(|(uuid, state)| !uuid.is_empty() && !state.current_id.is_empty())
        .map(|(uuid, state)| {
            let aliases: Vec<_> = state
                .aliases
                .iter()
                .filter(|a| **a != state.current_id)
                .collect();
            let node = json!({
                "current_id": state.current_id,
                "cover_fingerprint": state.cover_fingerprint,
                "aliases": aliases,
            });
            (uuid.clone(), node)
        })
        .collect();
    state::get_root(&mut tree).insert("app_id_aliases".into(), aliases.into());
    if let Err(e) = state::write(paths, &paths.vibeshine, &tree) {
        warn!("Failed to persist app ID aliases: {}", e.to_string_lossy());
    }
}

#[cfg(windows)]
pub unsafe extern "C" fn write_string(
    context: *mut std::ffi::c_void,
    data: *const u8,
    length: usize,
) {
    let bytes = if length == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(data, length) }
    };
    *unsafe { &mut *context.cast::<String>() } = String::from_utf8_lossy(bytes).into_owned();
}

/// Publishes the apps, passing their environment. Callers hold statefile::state_mutex() after
/// migrating the recent state keys.
pub fn load(paths: &Paths) -> Result<Env, String> {
    let settings = &serde_json::from_value::<Settings>(json!({
        "path": crate::config::get_setting("stream", "file_apps"),
        "prep_cmds": crate::config::get_setting("sunshine", "prep_cmds"),
        "legacy_auto_detect": crate::config::get_setting("lossless_scaling", "legacy_auto_detect"),
    }))
    .map_err(|e| e.to_string())?;
    PUBLISHED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .path = settings.path.clone();
    let content = std::fs::read_to_string(&settings.path)
        .map_err(|e| format!("Unable to open apps file: {}: {e}", settings.path))?;
    let tree = parse_file(&content)?;
    let apps_node = tree.get("apps").ok_or("No such node (apps)")?;
    tree.get("env").ok_or("No such node (env)")?;
    let mut env = Env::create(&tree)?;
    let apps: Vec<_> = get_children(Some(apps_node))
        .into_iter()
        .map(|(_, app)| app)
        .collect();
    let uuids = get_configured_uuids(&mut env, &apps)?;

    let (status, state_tree) = if paths.vibeshine.is_empty() {
        (Load::Failed, Value::Null)
    } else {
        state::load(paths, &paths.vibeshine, true)
    };
    if status == Load::Failed && !paths.vibeshine.is_empty() {
        warn!(
            "Unable to load state file for app ID aliases; using in-memory app IDs for this refresh."
        );
    }
    let mut ids = Ids {
        occupied: HashSet::new(),
        persisted: if status == Load::Failed {
            BTreeMap::new()
        } else {
            load_aliases(&state_tree)
        },
        active_uuids: HashSet::new(),
        changed: false,
    };

    let mut parsed = Vec::new();
    for (index, app) in apps.into_iter().enumerate() {
        if let Some(error) = get_monitor_profile_error(app, &uuids) {
            warn!("Skipping configured Remote Monitor profile at JSON index {index}: {error}");
            continue;
        }
        let mut app = parse_app(app, index, &mut env, settings)?;
        let validated = validate_image(&app.image_path);
        let hash = validated.as_deref().and_then(hash_image);
        let mut identity = Identity {
            name: &app.name,
            uuid: &app.uuid,
            legacy_image: String::new(),
            art_version: String::new(),
        };
        match (validated, hash) {
            (Some(_), Some(hash)) if app.uuid.is_empty() => identity.legacy_image = hash,
            (Some(path), None) if app.uuid.is_empty() => identity.legacy_image = path,
            _ if app.uuid.is_empty() => {}
            (None, _) => identity.art_version = "default".into(),
            (Some(_), Some(hash)) => identity.art_version = format!("sha256:{hash}"),
            (Some(path), None) => {
                warn!(
                    "Failed to compute SHA256 for image [{path}], falling back to path for app art version"
                );
                identity.art_version = format!("path:{path}");
            }
        }
        let (id, aliases) = ids.assign(&identity, index);
        app.art_version = identity.art_version;
        app.id = id;
        app.id_aliases = aliases;
        parsed.push(app);
    }

    ids.prune(&mut parsed);
    if ids.changed && status != Load::Failed {
        save_aliases(paths, state_tree, &ids.persisted);
    } else if ids.changed && !paths.vibeshine.is_empty() {
        warn!("Unable to update state file with app ID aliases.");
    }
    PUBLISHED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .apps = Arc::new(parsed);
    Ok(env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_the_ids_clients_cached() {
        for (id, uuid) in [
            (2147483601, "02113232-3321-4330-8110-000000000000"),
            (2147483602, "31332122-3011-4022-8100-000000000000"),
            (2147483605, "20202022-3223-4333-8000-000000000000"),
        ] {
            let identity = Identity {
                name: "Custom profile",
                uuid,
                legacy_image: String::new(),
                art_version: "default".into(),
            };
            assert_eq!(calculate_versioned_ids(&identity, 0).0, id.to_string());
        }
    }
}
