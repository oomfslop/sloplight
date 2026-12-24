//! The stream's frame limit for the wrapper that Steam's launch options run

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, ffi::CString};

use crate::http::RawStr;

const PRELOAD_LIBRARY: &str = "/usr/$LIB/mangohud/libMangoHud_shim.so";

#[repr(C)]
pub struct RawLimit {
    provider: RawStr,
    millihz: u32,
    preset: RawStr,
    always_show_graph: bool,
    is_early: bool,
}

pub struct Limit<'a> {
    pub provider: &'a str,
    pub millihz: u32,
    pub preset: &'a str,
    pub always_show_graph: bool,
    pub is_early: bool,
}

pub fn format_limit(millihz: u32) -> String {
    let text = format!("{}.{:03}", millihz / 1000, millihz % 1000);
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn is_builtin_preset(preset: &str) -> bool {
    matches!(preset, "1" | "2" | "3" | "4")
}

fn get_overlay_options(preset: &str, always_show_graph: bool, is_shown: bool) -> String {
    let mut options = "read_cfg".to_owned();
    if is_builtin_preset(preset) {
        options += &format!(",preset={preset}");
    }
    if is_shown || is_builtin_preset(preset) || always_show_graph {
        options += ",no_display=0";
    }
    if always_show_graph {
        options += ",frame_timing=1";
    }
    options
}

/// The MANGOHUD_CONFIG that applies the stream's limit over the user's configuration
pub fn get_limit_config(
    limit: &str,
    preset: &str,
    always_show_graph: bool,
    is_early: bool,
) -> String {
    format!(
        "{},fps_limit_method={},fps_limit={limit}",
        get_overlay_options(preset, always_show_graph, false),
        if is_early { "early" } else { "late" },
    )
}

/// The MANGOHUD_CONFIG that only shows the overlay
pub fn get_overlay_config(preset: &str, always_show_graph: bool) -> String {
    get_overlay_options(preset, always_show_graph, true) + ",fps_limit=0"
}

pub fn add_preload(current: &str) -> String {
    if current.is_empty() {
        PRELOAD_LIBRARY.into()
    } else if current.split(':').any(|item| item == PRELOAD_LIBRARY) {
        current.into()
    } else {
        format!("{current}:{PRELOAD_LIBRARY}")
    }
}

pub fn remove_preload(current: &str) -> String {
    current
        .split(':')
        .filter(|item| !item.is_empty() && *item != PRELOAD_LIBRARY)
        .collect::<Vec<_>>()
        .join(":")
}

fn is_app_id(id: &str) -> bool {
    !id.is_empty() && id != "0" && id.bytes().all(|c| c.is_ascii_digit())
}

fn get_state_dir() -> Option<PathBuf> {
    let get = |name| {
        env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    get("VIBESHINE_MANGOHUD_STATE_DIR")
        .or_else(|| Some(get("XDG_RUNTIME_DIR")?.join("vibeshine/mangohud")))
        .or_else(|| Some(get("XDG_CONFIG_HOME")?.join("vibeshine/mangohud-runtime")))
        .or_else(|| Some(get("HOME")?.join(".config/vibeshine/mangohud-runtime")))
}

fn serialize(limit: &Limit) -> String {
    let expires = SystemTime::now() + Duration::from_secs(3600);
    format!(
        "version=2\nprovider={}\nlimit={}\npreset={}\nalways_show_graph={}\nlimiter_method={}\nowner_pid={}\nexpires={}\n",
        limit.provider,
        format_limit(limit.millihz),
        if is_builtin_preset(limit.preset) {
            limit.preset
        } else {
            "custom"
        },
        u8::from(limit.always_show_graph),
        if limit.is_early { "early" } else { "late" },
        std::process::id(),
        expires
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    )
}

fn write_state(id: &str, contents: &str) -> io::Result<()> {
    let dir = get_state_dir().ok_or(io::ErrorKind::NotFound)?;
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
    let mut file = tempfile::Builder::new()
        .prefix(&format!("{id}.state.tmp-"))
        .tempfile_in(&dir)?;
    file.write_all(contents.as_bytes())?;
    file.persist(dir.join(format!("{id}.state")))?;
    Ok(())
}

/// Opens a directory only we can access without following a link
fn open_private_dir(path: &std::path::Path) -> io::Result<File> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = dir.metadata()?;
    if metadata.uid() != unsafe { libc::getuid() } || metadata.mode() & 0o777 != 0o700 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(dir)
}

/// The state directory of the desktop session, reached through descriptors so that no component
/// can be swapped for a link
fn open_session_dir(creates: bool) -> io::Result<File> {
    let runtime = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or(io::ErrorKind::NotFound)?;
    let mut dir = open_private_dir(&runtime)?;
    for name in ["vibeshine", "mangohud"] {
        let path = PathBuf::from(format!("/proc/self/fd/{}/{name}", dir.as_raw_fd()));
        dir = match open_private_dir(&path) {
            Err(e) if creates && e.kind() == io::ErrorKind::NotFound => {
                DirBuilder::new().mode(0o700).create(&path)?;
                open_private_dir(&path)?
            }
            result => result?,
        };
    }
    Ok(dir)
}

fn write_session_state(id: &str, contents: &str) -> io::Result<()> {
    let dir = open_session_dir(true)?;
    let name = CString::new(format!("{id}.state"))?;
    let temporary = CString::new(format!("{id}.state.tmp-{}", uuid::Uuid::new_v4().simple()))?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW;
    let fd = unsafe { libc::openat(dir.as_raw_fd(), temporary.as_ptr(), flags, 0o600) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    let written = file
        .write_all(contents.as_bytes())
        .and_then(|()| file.set_permissions(Permissions::from_mode(0o600)))
        .and_then(|()| file.sync_all())
        .and_then(|()| {
            let renamed = unsafe {
                libc::renameat(
                    dir.as_raw_fd(),
                    temporary.as_ptr(),
                    dir.as_raw_fd(),
                    name.as_ptr(),
                )
            };
            if renamed == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        });
    if written.is_err() {
        unsafe { libc::unlinkat(dir.as_raw_fd(), temporary.as_ptr(), 0) };
    }
    written?;
    let _ = dir.sync_all();
    Ok(())
}

pub fn remove_state(id: &str) {
    if is_app_id(id)
        && let Some(dir) = get_state_dir()
    {
        let _ = fs::remove_file(dir.join(format!("{id}.state")));
    }
}

/// Writes the limit for a Steam app
pub fn write_app_state(id: &str, limit: &Limit) -> bool {
    is_app_id(id) && write_state(id, &serialize(limit)).is_ok()
}

/// Writes the limit from the desktop session, where the helper runs and the directory must be
/// private already
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_mangohud_write_session_state(
    app_id: u32,
    limit: *const RawLimit,
) -> bool {
    let limit = unsafe { &*limit };
    let provider = String::from_utf8_lossy(unsafe { limit.provider.as_bytes() });
    let preset = String::from_utf8_lossy(unsafe { limit.preset.as_bytes() });
    let contents = serialize(&Limit {
        provider: &provider,
        millihz: limit.millihz,
        preset: &preset,
        always_show_graph: limit.always_show_graph,
        is_early: limit.is_early,
    });
    app_id != 0 && write_session_state(&app_id.to_string(), &contents).is_ok()
}

#[unsafe(no_mangle)]
extern "C" fn rust_mangohud_remove_session_state(app_id: u32) {
    if let Ok(dir) = open_session_dir(false)
        && let Ok(name) = CString::new(format!("{app_id}.state"))
    {
        unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
    }
}
