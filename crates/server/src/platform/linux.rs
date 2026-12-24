use std::ffi::{CStr, OsStr, OsString};
use std::net::IpAddr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::{env, fs, io};

use log::warn;

use crate::{settings, spawn, video};

pub fn init() -> bool {
    // Nothing else changes the environment, which other threads may read
    unsafe {
        // enable low latency mode for AMD
        // https://gitlab.freedesktop.org/mesa/mesa/-/merge_requests/30039
        env::set_var("AMD_DEBUG", "lowlatencyenc");
        // enable Vulkan video extensions for AMD RADV
        env::set_var("RADV_PERFTEST", "video_encode");
    }
    video::linux::select_capture()
}

fn get_variable(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn get_home() -> PathBuf {
    get_variable("HOME").unwrap_or_else(|| {
        let user = unsafe { libc::getpwuid(libc::geteuid()).as_ref() };
        let home = user.map(|user| unsafe { CStr::from_ptr(user.pw_dir) });
        OsStr::from_bytes(home.unwrap_or_default().to_bytes()).into()
    })
}

/// Links are copied as links, and special files are an error
fn copy_directory(from: &Path, to: &Path) -> io::Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, target)?;
        } else if kind.is_dir() {
            fs::create_dir(&target)?;
            fs::set_permissions(&target, entry.metadata()?.permissions())?;
            copy_directory(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), target)?;
        } else {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
    }
    Ok(())
}

/// Called before the log is open. Returns the directory to use.
fn migrate_config(old: PathBuf, new: PathBuf) -> PathBuf {
    if old == new || !old.exists() {
        return new;
    }
    if new.exists() {
        eprintln!("Config exists in both {old:?} and {new:?}. Using {new:?} for config");
        eprintln!("It is recommended to remove {old:?}");
        return new;
    }
    println!("Migrating config from {old:?} to {new:?}");
    // Not a rename, for it to work across volumes
    if let Err(e) = fs::create_dir_all(&new).and_then(|()| copy_directory(&old, &new)) {
        eprintln!("Migration failed: {e}");
        return old;
    }
    if let Err(e) = fs::remove_dir_all(&old) {
        eprintln!("Failed to clean up old config directory: {e}");
    }
    new
}

/// Where the config is, after moving it there the first time if asked to
pub fn get_appdata() -> PathBuf {
    static APPDATA: OnceLock<PathBuf> = OnceLock::new();
    APPDATA
        .get_or_init(|| {
            let default = get_home().join(".config/vibeshine");
            // The first is set by a systemd service with ConfigurationDirectory=
            let Some(directory) =
                get_variable("CONFIGURATION_DIRECTORY").or_else(|| get_variable("XDG_CONFIG_HOME"))
            else {
                return default;
            };
            let directory = directory.join("vibeshine");
            if env::var_os("VIBESHINE_MIGRATE_CONFIG").is_some_and(|value| value == "1") {
                migrate_config(default, directory)
            } else {
                directory
            }
        })
        .clone()
}

/// Of the interface with this address, in colon-separated hexadecimal
pub fn get_mac_address(address: &IpAddr) -> Option<String> {
    let interfaces = if_addrs::get_if_addrs().ok()?;
    interfaces
        .iter()
        .filter(|interface| interface.ip() == *address)
        .find_map(|interface| {
            let path = Path::new("/sys/class/net")
                .join(&interface.name)
                .join("address");
            Some(fs::read_to_string(path).ok()?.lines().next()?.to_owned())
        })
}

/// In the desktop session, also when this is the machine host
pub fn open_url(url: &str) -> io::Result<()> {
    let home = env::var("HOME").unwrap_or_default();
    let environment: Vec<_> = env::vars_os()
        .map(|variable| {
            let to_string = |text: OsString| text.to_string_lossy().into_owned();
            (to_string(variable.0), to_string(variable.1))
        })
        .collect();
    spawn::spawn(
        &format!("xdg-open \"{url}\""),
        &home,
        &environment,
        None,
        None,
    )?
    .detach();
    Ok(())
}

/// The helper that brings the windows of a launched app to the front as they appear
pub struct Focus(Child);

/// None if the settings don't want it
pub fn start_focus(provider: &str, id: &str, _dirs: &[&str]) -> Option<Focus> {
    let options = settings::get().app_focus;
    if options.attempts <= 0 || options.timeout_secs <= 0 {
        return None;
    }
    let (helper, mode) = if env::var_os("VIBESHINE_MACHINE_HOST").is_some() {
        ("vibeshine-session-exec", "managed-focus")
    } else {
        ("vibeshine-app-focus", "--managed")
    };
    let mut command = Command::new(Path::new("/usr/libexec/vibeshine").join(helper));
    command
        .args([mode, provider, id])
        .args([options.attempts, options.timeout_secs].map(|value| value.to_string()))
        .arg(if options.exit_on_first { "1" } else { "0" })
        .stdin(Stdio::null());
    spawn::reset_signal_mask(&mut command);
    command
        .spawn()
        .inspect_err(|e| warn!("Managed application focus could not start: {e}"))
        .ok()
        .map(Focus)
}

impl Drop for Focus {
    /// Killing the client closes its generation-bound broker connection;
    /// the broker cancels the desktop helper and its transient user scope.
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
