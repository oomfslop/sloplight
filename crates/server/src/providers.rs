//! What the Steam and Lutris catalog providers share: exclusions, apps.json updates, the
//! auto-sync worker and path helpers

use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Component, Path, PathBuf};
use std::sync::{Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, UNIX_EPOCH};

use log::warn;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::apps_api::{self, FileLock};

#[derive(Deserialize, Serialize, Clone, Default)]
pub struct Exclusion {
    pub id: String,
    pub name: String,
}

pub fn is_excluded(id: &str, name: &str, exclusions: &[Exclusion]) -> bool {
    exclusions.iter().any(|entry| {
        (!entry.id.is_empty() && entry.id == id)
            || (!entry.name.is_empty() && entry.name.eq_ignore_ascii_case(name))
    })
}

/// Like std::filesystem::path::generic_string
pub fn generic(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.into_owned()
    }
}

/// Like std::filesystem::path::lexically_normal
pub fn lexically_normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir
                if matches!(out.components().next_back(), Some(Component::Normal(_))) =>
            {
                out.pop();
            }
            Component::ParentDir if out.has_root() => {}
            other => out.push(other),
        }
    }
    out
}

/// Like libstdc++'s std::filesystem::weakly_canonical, which doesn't resolve links on Windows
pub fn weakly_canonical(path: &Path) -> Option<PathBuf> {
    if cfg!(windows) {
        return std::path::absolute(path).ok();
    }
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        if let Ok(canonical) = fs::canonicalize(existing) {
            return Some(lexically_normal(
                &rest
                    .iter()
                    .rev()
                    .fold(canonical, |path, name| path.join(name)),
            ));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                existing = parent;
            }
            _ => return Some(lexically_normal(path)),
        }
    }
}

/// The count of the native std::filesystem::file_time_type: nanoseconds since 1970 with libc++,
/// since 2174 with libstdc++, which has whole seconds on Windows
pub fn get_file_time(path: &Path) -> Option<String> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let mut nanos = match modified.duration_since(UNIX_EPOCH) {
        Ok(since) => since.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    };
    if cfg!(windows) {
        nanos = nanos.div_euclid(1_000_000_000) * 1_000_000_000;
    }
    if !cfg!(target_os = "macos") {
        nanos -= 6_437_664_000 * 1_000_000_000;
    }
    Some(nanos.to_string())
}

pub fn hash_path(hasher: &mut impl Hasher, path: &Path) {
    path.hash(hasher);
    if path.as_os_str().is_empty() {
        return;
    }
    fs::metadata(path).map(|m| m.len()).ok().hash(hasher);
    get_file_time(path).hash(hasher);
}

pub fn is_machine_host() -> bool {
    cfg!(target_os = "linux")
        && std::env::var_os("VIBESHINE_MACHINE_HOST").is_some_and(|value| !value.is_empty())
}

/// What `scan` returned within the last 2 s
#[cfg(target_os = "linux")]
pub fn get_cached<T: Clone>(cache: &Mutex<Option<(Instant, T)>>, scan: impl FnOnce() -> T) -> T {
    let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
    match &*cache {
        Some((refreshed, value)) if refreshed.elapsed() < Duration::from_secs(2) => value.clone(),
        _ => cache.insert((Instant::now(), scan())).1.clone(),
    }
}

#[cfg(target_os = "linux")]
pub fn is_executable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap_or_default();
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

/// Runs a program outside this process tree, so a long-lived opener isn't our child. Returns
/// whether it was executed.
#[cfg(unix)]
pub fn spawn_detached(program: &str, args: &[&str], new_session: bool) -> bool {
    use std::os::unix::process::CommandExt;
    let mut command = std::process::Command::new(program);
    command.args(args);
    crate::spawn::reset_signal_mask(&mut command);
    // The intermediate child exits at once. Its exec error pipe stays open in the
    // grandchild until it execs, so spawning still reports a failed exec.
    unsafe {
        command.pre_exec(move || {
            match libc::fork() {
                -1 => return Err(std::io::Error::last_os_error()),
                0 => {}
                _ => libc::_exit(0),
            }
            if new_session {
                libc::setsid();
            }
            Ok(())
        })
    };
    command
        .spawn()
        .and_then(|mut child| child.wait())
        .is_ok_and(|status| status.success())
}

pub fn get_text(app: &Value, key: &str) -> String {
    app.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .into()
}

pub fn set_or_erase(app: &mut Value, key: &str, value: &str) {
    let object = app.as_object_mut().unwrap();
    if value.is_empty() {
        object.remove(key);
    } else {
        object.insert(key.into(), value.into());
    }
}

/// Reconciles the apps of apps.json and saves them if that changed them. Returns whether it
/// did, or None for an empty file when `skip_empty`.
pub fn update_apps(
    skip_empty: bool,
    reconcile: impl FnOnce(&mut Vec<Value>) -> bool,
) -> Result<Option<bool>, String> {
    let _lock = FileLock::acquire();
    let path = crate::config::get_setting("stream", "file_apps");
    let text = fs::read(path.as_str().unwrap_or_default()).unwrap_or_default();
    if skip_empty && text.is_empty() {
        return Ok(None);
    }
    let mut root: Value = serde_json::from_slice(&text).map_err(|e| e.to_string())?;
    let root_object = root.as_object_mut().ok_or("apps.json isn't an object")?;
    if !root_object.get("apps").is_some_and(Value::is_array) {
        root_object.insert("apps".into(), Value::Array(Vec::new()));
    }
    let changed = reconcile(root_object["apps"].as_array_mut().unwrap());
    if changed {
        apps_api::save(&mut root)?;
    }
    Ok(Some(changed))
}

/// When the catalog was last synced, so an unchanged one is only resynced for its artwork
pub struct Tracker {
    fingerprint: Option<u64>,
    artwork_retry: Instant,
}

impl Tracker {
    pub fn is_due(&self, fingerprint: u64) -> bool {
        self.fingerprint != Some(fingerprint) || Instant::now() >= self.artwork_retry
    }

    pub fn finish(&mut self, fingerprint: u64) {
        self.fingerprint = Some(fingerprint);
        self.artwork_retry = Instant::now() + Duration::from_secs(5 * 60);
    }
}

/// Polls a provider every 30 s, and at once when the settings change
pub struct AutoSync {
    /// The settings' epoch and whether it's stopping
    state: Mutex<(u64, bool)>,
    changed: Condvar,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl AutoSync {
    pub const fn new() -> Self {
        AutoSync {
            state: Mutex::new((0, false)),
            changed: Condvar::new(),
            worker: Mutex::new(None),
        }
    }

    pub fn configure(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).0 += 1;
        self.changed.notify_all();
    }

    pub fn start(&'static self, name: &'static str, sync: fn(&mut Tracker) -> Result<(), String>) {
        let mut worker = self.worker.lock().unwrap_or_else(PoisonError::into_inner);
        if worker.is_some() {
            return;
        }
        self.state.lock().unwrap_or_else(PoisonError::into_inner).1 = false;
        *worker = Some(thread::spawn(move || self.run(name, sync)));
    }

    pub fn stop(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).1 = true;
        self.changed.notify_all();
        if let Some(worker) = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = worker.join();
        }
    }

    fn run(&self, name: &str, sync: fn(&mut Tracker) -> Result<(), String>) {
        let mut tracker = Tracker {
            fingerprint: None,
            artwork_retry: Instant::now(),
        };
        let mut observed_epoch = 0;
        loop {
            let (epoch, stopping) = *self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if stopping {
                return;
            }
            if epoch != observed_epoch {
                observed_epoch = epoch;
                // A provider-policy change (exclusions/include-tools/removal)
                // must reconcile even when the provider's files did not change.
                tracker.fingerprint = None;
            }
            if let Err(e) = sync(&mut tracker) {
                warn!("{name} auto-sync failed: {e}");
            }
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let wake_epoch = state.0;
            let (state, _) = self
                .changed
                .wait_timeout_while(state, Duration::from_secs(30), |(current, stopping)| {
                    !*stopping && *current == wake_epoch
                })
                .unwrap_or_else(PoisonError::into_inner);
            if state.1 {
                return;
            }
        }
    }
}
