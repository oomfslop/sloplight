//! Launches the signed-in user's Start menu apps and commands

use std::collections::HashMap;
use std::ffi::c_char;
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine;
use log::{info, warn};
use serde::Deserialize;
use serde_json::{Value, json};
use windows::Win32::Foundation::MAX_PATH;
use windows::Win32::System::SystemInformation::{GetSystemDirectoryW, GetSystemWindowsDirectoryW};
use windows::Win32::UI::Shell::GetUserProfileDirectoryW;
use windows::core::PWSTR;

use crate::{spawn, win};

#[derive(Default)]
struct Cache {
    /// {apps, commands, status} and when it was listed
    list: Option<(Value, Instant)>,
    icons: HashMap<String, Vec<u8>>,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);

fn lock_cache() -> MutexGuard<'static, Cache> {
    CACHE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn get_user_home() -> Option<PathBuf> {
    let token = win::get_user_token(false)?;
    let mut path = [0u16; MAX_PATH as usize];
    let mut size = MAX_PATH;
    unsafe {
        GetUserProfileDirectoryW(
            win::borrow(&token),
            Some(PWSTR(path.as_mut_ptr())),
            &mut size,
        )
    }
    .ok()?;
    let length = path.iter().position(|&c| c == 0)?;
    Some(String::from_utf16_lossy(&path[..length]).into())
}

pub fn get_environment() -> Vec<(String, String)> {
    std::env::vars_os()
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

/// Opens it in the signed-in user's browser
pub fn open_url(url: &str) {
    let command = format!("explorer.exe \"{url}\"");
    match spawn::spawn(&command, "", &get_environment(), false, false, None, None) {
        Ok(child) => {
            info!("Opened url [{url}]");
            child.detach();
        }
        Err(e) => warn!("Couldn't open url [{url}]: System: {}", describe_error(&e)),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_open_url(url: *const c_char) {
    open_url(&crate::to_str(url));
}

pub fn describe_error(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::PermissionDenied => "Permission denied".into(),
        io::ErrorKind::InvalidInput => "Invalid argument".into(),
        io::ErrorKind::OutOfMemory => "Not enough space".into(),
        _ => error.to_string(),
    }
}

/// The JSON of the launchables tool run as the user
fn run_tool() -> Option<String> {
    let tool = std::env::current_exe()
        .ok()?
        .parent()?
        .join("tools")
        .join("sloplight_launchables.exe");
    if !tool.exists() {
        warn!("App launcher: {} is missing", tool.display());
        return None;
    }
    let mut output = spawn::make_inheritable(tempfile::tempfile().ok()?);
    let command = format!("\"{}\"", tool.display());
    match spawn::spawn(&command, "", &get_environment(), false, false, Some(&output), None) {
        Ok(child) => {
            // The shell can hang on a broken shortcut
            if !child.wait_or_terminate(Duration::from_secs(30)) {
                warn!("App launcher: the launchables tool took too long");
            }
        }
        Err(e) => warn!(
            "App launcher: couldn't run the launchables tool: {}",
            describe_error(&e)
        ),
    }
    let mut text = Vec::new();
    output.rewind().ok()?;
    output.read_to_end(&mut text).ok()?;
    Some(String::from_utf8_lossy(&text).into_owned())
}

#[derive(Deserialize)]
struct App {
    #[serde(default)]
    name: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    icon: String,
}

#[derive(Deserialize)]
struct Command {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
}

#[derive(Deserialize)]
struct Launchables {
    apps: Vec<App>,
    commands: Vec<Command>,
}

/// What can be launched, listed again after a while or when asked to
pub fn list(refresh: bool) -> Value {
    let mut cache = lock_cache();
    if let Some((list, listed)) = &cache.list
        && !refresh
        && listed.elapsed() < Duration::from_secs(600)
    {
        return list.clone();
    }
    let launchables: Launchables =
        match serde_json::from_str(&run_tool().unwrap_or_default()) {
            Ok(launchables) => launchables,
            Err(e) => {
                warn!("App launcher: unreadable list from the launchables tool: {e}");
                return cache.list.as_ref().map_or_else(
                    || json!({ "status": false, "apps": [], "commands": [] }),
                    |(list, _)| list.clone(),
                );
            }
        };
    let mut icons = HashMap::new();
    let apps: Vec<Value> = launchables
        .apps
        .into_iter()
        .filter(|app| !app.name.is_empty() && !app.id.is_empty())
        .map(|app| {
            let png = base64::engine::general_purpose::STANDARD
                .decode(&app.icon)
                .unwrap_or_default();
            let mut key = String::new();
            if !png.is_empty() {
                let hash = png.iter().fold(1469598103934665603u64, |hash, byte| {
                    (hash ^ u64::from(*byte)).wrapping_mul(1099511628211)
                });
                key = format!("{hash:016x}");
                icons.insert(key.clone(), png);
            }
            json!({ "name": app.name, "id": app.id, "icon": key })
        })
        .collect();
    let commands: Vec<Value> = launchables
        .commands
        .into_iter()
        .filter(|command| !command.name.is_empty())
        .map(|command| json!({ "name": command.name, "path": command.path }))
        .collect();
    info!(
        "App launcher: {} apps, {} programs on the PATH",
        apps.len(),
        commands.len()
    );
    let list = json!({ "status": true, "apps": apps, "commands": commands });
    cache.icons = icons;
    cache.list = Some((list.clone(), Instant::now()));
    list
}

/// The PNG of an app's icon
pub fn get_icon(key: &str) -> Option<Vec<u8>> {
    lock_cache().icons.get(key).cloned()
}

fn read_directory(read: unsafe fn(Option<&mut [u16]>) -> u32) -> Option<PathBuf> {
    let mut path = [0u16; MAX_PATH as usize];
    let length = unsafe { read(Some(&mut path)) } as usize;
    (length > 0 && length < path.len()).then(|| String::from_utf16_lossy(&path[..length]).into())
}

fn start_as_user(command: &str, console: bool) -> Result<(), String> {
    let home = get_user_home().unwrap_or_default();
    let command = resolve_program(command, &home);
    match spawn::spawn(
        &command,
        &home.to_string_lossy(),
        &get_environment(),
        false,
        console,
        None,
        None,
    ) {
        Ok(_) => {
            info!("App launcher: started [{command}]");
            Ok(())
        }
        Err(e) => {
            let error = describe_error(&e);
            warn!("App launcher: couldn't start [{command}]: {error}");
            Err(error)
        }
    }
}

/// The command with its bare program name's full path. CreateProcess looks in this program's
/// directory, the working directory, the system directories, then on the PATH: the user's
/// home folder goes before the PATH.
fn resolve_program(command: &str, home: &Path) -> String {
    let Some(program) = spawn::split_winmain(command).into_iter().next() else {
        return command.into();
    };
    if program.contains(['\\', '/', ':']) {
        return command.into();
    }
    let mut file = PathBuf::from(&program);
    if file.extension().is_none() {
        file.set_extension("exe");
    }
    let windows = read_directory(GetSystemWindowsDirectoryW);
    let directories = [
        std::env::current_exe().ok().and_then(|path| Some(path.parent()?.into())),
        std::env::current_dir().ok(),
        read_directory(GetSystemDirectoryW),
        windows.as_ref().map(|path| path.join("System")),
        windows,
        Some(home.into()).filter(|path: &PathBuf| !path.as_os_str().is_empty()),
    ];
    let path = directories
        .into_iter()
        .flatten()
        .map(|directory| directory.join(&file))
        .find(|path| path.is_file());
    let arguments = command
        .strip_prefix(&format!("\"{program}\""))
        .or_else(|| command.strip_prefix(&program));
    match (path, arguments) {
        (Some(path), Some(arguments)) => format!("\"{}\"{arguments}", path.display()),
        _ => command.into(),
    }
}

/// Starts an app of the list, else a command line, a console program in its own console
pub fn launch(id: &str, command: &str) -> Result<(), String> {
    if !id.is_empty() {
        if id.contains('"') {
            return Err("invalid app id".into());
        }
        // The shell starts Store and desktop apps alike, as from the Start menu
        let explorer = read_directory(GetSystemWindowsDirectoryW)
            .ok_or("the Windows directory is unknown")?
            .join("explorer.exe");
        let command = format!("\"{}\" \"shell:AppsFolder\\{id}\"", explorer.display());
        return start_as_user(&command, false);
    }
    if command.trim_matches([' ', '\t']).is_empty() {
        return Err("empty command".into());
    }
    start_as_user(command, true)
}
