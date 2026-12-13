//! Lossless Scaling: finds its executable, and while an app streams, applies a "Vibeshine"
//! profile for the game to its settings, (re)launches it and sends its scaling hotkey

use std::collections::{HashMap, HashSet};
use std::ffi::{OsString, c_void};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::thread::{self, JoinHandle, sleep};
use std::time::{Duration, Instant};
use std::{fs, mem};

use log::{debug, error, info, warn};
use quick_xml::events::Event;
use serde::Deserialize;
use serde_json::{Value, json};
use windows::Win32::Foundation::{
    CloseHandle, FILETIME, GetLastError, HANDLE, HWND, LPARAM, POINT, RECT, SetLastError,
    WAIT_TIMEOUT, WIN32_ERROR, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromRect};
use windows::Win32::Security::{
    CheckTokenMembership, CreateWellKnownSid, ImpersonateLoggedOnUser, PSID, RevertToSelf,
    WinLocalSystemSid,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Diagnostics::Debug::DebugBreak;
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::ProcessStatus::{
    EnumProcesses, GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::SystemInformation::{GetSystemInfo, GetWindowsDirectoryW, SYSTEM_INFO};
use windows::Win32::System::Threading::{
    AttachThreadInput, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, CreateProcessW,
    GetCurrentThreadId, GetProcessTimes, OpenProcess, PROCESS_INFORMATION, PROCESS_NAME_WIN32,
    PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE, PROCESS_VM_READ, QueryFullProcessImageNameW, STARTF_USESHOWWINDOW,
    STARTUPINFOW, TerminateProcess, WaitForInputIdle, WaitForSingleObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, KNOWN_FOLDER_FLAG, SHGetKnownFolderPath};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GetCursorPos, GetForegroundWindow, GetWindow, GetWindowRect,
    GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOPMOST, IsIconic, IsWindowVisible,
    PostMessageW, SW_RESTORE, SW_SHOWMINNOACTIVE, SW_SHOWNORMAL, SWP_NOMOVE, SWP_NOSIZE,
    SetCursorPos, SetForegroundWindow, SetWindowPos, ShowWindow, ShowWindowAsync, WM_CLOSE,
};
use windows::core::{BOOL, HSTRING, PCWSTR, PWSTR};

use crate::config::get_setting;
use crate::win::{borrow, find_process_ids, get_env_path, get_user_token, own};

const PROFILE_TITLE: &str = "Vibeshine";
const NAMES: [&str; 2] = ["LosslessScaling.exe", "Lossless Scaling.exe"];
const MAX_EXECUTABLES: usize = 256;
const OBSERVATION: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const DEFAULT_PATH: &str =
    r"C:\Program Files (x86)\Steam\steamapps\common\Lossless Scaling\LosslessScaling.exe";

static STOP: AtomicBool = AtomicBool::new(false);
static BASELINE: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static RUNTIME: LazyLock<Mutex<Runtime>> = LazyLock::new(Mutex::default);

#[derive(Default)]
struct Runtime {
    thread: Option<JoinHandle<()>>,
    /// The profile settings to restore
    backup: Option<Backup>,
}

/// What the app asks of Lossless Scaling, made by the server when it launches the app
#[derive(Deserialize, Default, Clone)]
#[serde(default)]
pub struct Options {
    enabled: bool,
    target_fps: Option<i32>,
    configured_path: Option<String>,
    capture_api: Option<String>,
    queue_target: Option<i32>,
    hdr_enabled: Option<bool>,
    flow_scale: Option<i32>,
    performance_mode: Option<bool>,
    resolution_scale_factor: Option<f64>,
    frame_generation_mode: Option<String>,
    lsfg3_mode: Option<String>,
    scaling_type: Option<String>,
    sharpness: Option<i32>,
    ls1_sharpness: Option<i32>,
    anime4k_type: Option<String>,
    anime4k_vrs: Option<bool>,
    launch_delay_seconds: i32,
    legacy_auto_detect: bool,
}

/// Like printf's %.{precision}g, which C++ streams use for doubles
pub fn format_double(value: f64, precision: usize) -> String {
    if value == 0.0 || !value.is_finite() {
        return if value == 0.0 {
            "0".into()
        } else {
            value.to_string()
        };
    }
    let precision = precision.max(1);
    let scientific = format!("{value:.*e}", precision - 1);
    let (mantissa, exponent) = scientific.split_once('e').unwrap();
    let exponent: i32 = exponent.parse().unwrap();
    let strip = |text: &str| {
        if text.contains('.') {
            text.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            text.to_owned()
        }
    };
    if exponent < -4 || exponent >= precision as i32 {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", strip(mantissa), exponent.abs())
    } else {
        strip(&format!(
            "{value:.*}",
            (precision as i32 - 1 - exponent) as usize
        ))
    }
}

/// A boost::property_tree node as its XML parser makes them
#[derive(Clone, Default)]
struct Node {
    data: String,
    children: Vec<(String, Node)>,
}

#[derive(Clone, Copy)]
enum Kind {
    Text,
    Int,
    Bool,
    Double,
}

#[derive(Clone, PartialEq)]
enum Typed {
    Text(String),
    Int(i32),
    Bool(bool),
    Double(f64),
}

impl Typed {
    fn parse(text: &str, kind: Kind) -> Option<Typed> {
        let trimmed = text.trim_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
        match kind {
            Kind::Text => Some(Typed::Text(text.into())),
            Kind::Int => trimmed.parse().ok().map(Typed::Int),
            Kind::Bool => match trimmed {
                "true" => Some(Typed::Bool(true)),
                "false" => Some(Typed::Bool(false)),
                _ => match trimmed.parse::<i64>() {
                    Ok(0) => Some(Typed::Bool(false)),
                    Ok(1) => Some(Typed::Bool(true)),
                    _ => None,
                },
            },
            Kind::Double => trimmed
                .chars()
                .all(|c| c.is_ascii_digit() || "+-.eE".contains(c))
                .then(|| trimmed.parse().ok())
                .flatten()
                .map(Typed::Double),
        }
    }

    fn format(&self) -> String {
        match self {
            Typed::Text(text) => text.clone(),
            Typed::Int(value) => value.to_string(),
            Typed::Bool(value) => value.to_string(),
            Typed::Double(value) => format_double(*value, 17),
        }
    }
}

impl Node {
    fn get(&self, key: &str) -> Option<&Node> {
        self.children
            .iter()
            .find_map(|(name, child)| (name == key).then_some(child))
    }

    fn get_mut(&mut self, key: &str) -> Option<&mut Node> {
        self.children
            .iter_mut()
            .find_map(|(name, child)| (name == key).then_some(child))
    }

    fn get_text(&self, key: &str) -> Option<&str> {
        self.get(key).map(|child| child.data.as_str())
    }

    fn get_typed(&self, key: &str, kind: Kind) -> Option<Typed> {
        Typed::parse(self.get_text(key)?, kind)
    }

    fn put(&mut self, key: &str, value: impl Into<String>) {
        let value = value.into();
        match self.get_mut(key) {
            Some(child) => child.data = value,
            None => self.children.push((
                key.into(),
                Node {
                    data: value,
                    children: Vec::new(),
                },
            )),
        }
    }

    fn erase(&mut self, key: &str) {
        self.children.retain(|(name, _)| name != key);
    }
}

/// Decodes the entities rapidxml translates, leaving others as they are
fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let decoded = rest.find(';').and_then(|end| {
            let name = &rest[1..end];
            let c = match name {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => name
                    .strip_prefix("#x")
                    .map(|hex| u32::from_str_radix(hex, 16))
                    .or_else(|| name.strip_prefix('#').map(str::parse))
                    .and_then(Result::ok)
                    .and_then(char::from_u32),
            };
            c.map(|c| (c, end + 1))
        });
        match decoded {
            Some((c, length)) => {
                out.push(c);
                rest = &rest[length..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Like boost's read_xml with no flags: an element's text, whitespace between its children
/// included, is its data; comments are kept
fn parse_xml(text: &str) -> Result<Node, quick_xml::Error> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut reader = quick_xml::Reader::from_str(text);
    reader.config_mut().check_end_names = false;
    let mut stack: Vec<(String, Node)> = vec![(String::new(), Node::default())];
    let mut pending = String::new();
    // Outside the root, rapidxml skips whitespace and rejects other text
    let flush = |stack: &mut Vec<(String, Node)>, pending: &mut String| {
        if stack.len() > 1
            || !pending
                .chars()
                .all(|c| matches!(c, ' ' | '\t' | '\r' | '\n'))
        {
            let decoded = decode_entities(pending);
            stack.last_mut().unwrap().1.data.push_str(&decoded);
        }
        pending.clear();
    };
    let to_string = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let open = |start: &quick_xml::events::BytesStart| -> Result<(String, Node), quick_xml::Error> {
        let mut node = Node::default();
        let mut attributes = Node::default();
        for attribute in start.attributes().with_checks(false) {
            let attribute = attribute?;
            attributes.children.push((
                to_string(attribute.key.as_ref()),
                Node {
                    data: decode_entities(&to_string(&attribute.value)),
                    children: Vec::new(),
                },
            ));
        }
        if !attributes.children.is_empty() {
            node.children.push(("<xmlattr>".into(), attributes));
        }
        Ok((to_string(start.name().as_ref()), node))
    };
    loop {
        match reader.read_event()? {
            Event::Text(t) => pending.push_str(&to_string(&t)),
            Event::GeneralRef(r) => {
                pending.push('&');
                pending.push_str(&to_string(&r));
                pending.push(';');
            }
            Event::CData(c) => {
                flush(&mut stack, &mut pending);
                stack.last_mut().unwrap().1.data.push_str(&to_string(&c));
            }
            Event::Comment(c) => {
                flush(&mut stack, &mut pending);
                let comment = Node {
                    data: to_string(&c),
                    children: Vec::new(),
                };
                stack
                    .last_mut()
                    .unwrap()
                    .1
                    .children
                    .push(("<xmlcomment>".into(), comment));
            }
            Event::Start(start) => {
                flush(&mut stack, &mut pending);
                stack.push(open(&start)?);
            }
            Event::Empty(start) => {
                flush(&mut stack, &mut pending);
                let element = open(&start)?;
                stack.last_mut().unwrap().1.children.push(element);
            }
            Event::End(_) => {
                flush(&mut stack, &mut pending);
                let element = stack.pop().unwrap();
                let Some(parent) = stack.last_mut() else {
                    return Err(quick_xml::Error::Syntax(
                        quick_xml::errors::SyntaxError::UnclosedTag,
                    ));
                };
                parent.1.children.push(element);
            }
            Event::Eof => {
                flush(&mut stack, &mut pending);
                let (_, root) = stack.pop().unwrap();
                if !stack.is_empty() || !root.data.is_empty() {
                    return Err(quick_xml::Error::Syntax(
                        quick_xml::errors::SyntaxError::UnclosedTag,
                    ));
                }
                return Ok(root);
            }
            Event::Decl(_) | Event::PI(_) | Event::DocType(_) => {}
        }
    }
}

fn encode_entities(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    // To round-trip spaces, boost encodes the first one if the text has only spaces.
    if text.chars().all(|c| c == ' ') {
        return format!("&#32;{}", &text[1..]);
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// Like boost's write_xml with two-space indentation
fn write_element(out: &mut String, key: &str, node: &Node, indent: i32) {
    let pad = |out: &mut String, indent: i32| out.push_str(&" ".repeat(indent as usize * 2));
    let has_elements = node
        .children
        .iter()
        .any(|(name, _)| name != "<xmlattr>" && name != "<xmltext>");
    let attributes_only =
        node.data.is_empty() && node.children.iter().all(|(name, _)| name == "<xmlattr>");
    if node.data.is_empty() && node.children.is_empty() {
        if indent >= 0 {
            pad(out, indent);
            out.push_str(&format!("<{key}/>\n"));
        }
        return;
    }
    if indent >= 0 {
        pad(out, indent);
        out.push('<');
        out.push_str(key);
        if let Some(attributes) = node.get("<xmlattr>") {
            for (name, value) in &attributes.children {
                out.push_str(&format!(" {name}=\"{}\"", encode_entities(&value.data)));
            }
        }
        out.push_str(if attributes_only { "/>\n" } else { ">" });
        if has_elements && !attributes_only {
            out.push('\n');
        }
    }
    let write_text = |out: &mut String, text: &str| {
        if has_elements {
            pad(out, indent + 1);
        }
        out.push_str(&encode_entities(text));
        if has_elements {
            out.push('\n');
        }
    };
    if !node.data.is_empty() {
        write_text(out, &node.data);
    }
    for (name, child) in &node.children {
        match name.as_str() {
            "<xmlattr>" => {}
            "<xmlcomment>" => {
                pad(out, indent + 1);
                out.push_str(&format!("<!--{}-->\n", child.data));
            }
            "<xmltext>" => write_text(out, &child.data),
            _ => write_element(out, name, child, indent + 1),
        }
    }
    if indent >= 0 && !attributes_only {
        if has_elements {
            pad(out, indent);
        }
        out.push_str(&format!("</{key}>\n"));
    }
}

fn is_running_as_system() -> bool {
    let mut sid = [0u8; 68];
    let mut size = sid.len() as u32;
    let psid = PSID(sid.as_mut_ptr().cast());
    if unsafe { CreateWellKnownSid(WinLocalSystemSid, None, Some(psid), &mut size) }.is_err() {
        return false;
    }
    let mut member = BOOL(0);
    unsafe { CheckTokenMembership(None, psid, &mut member) }.is_ok() && member.as_bool()
}

/// Runs the function as the console user when we're the system service
fn run_as_user<R>(function: impl FnOnce() -> R) -> R {
    if !is_running_as_system() {
        return function();
    }
    let Some(token) = get_user_token(false) else {
        debug!("Lossless Scaling: no active user token, using service context");
        return function();
    };
    if unsafe { ImpersonateLoggedOnUser(borrow(&token)) }.is_err() {
        warn!(
            "Lossless Scaling: impersonation failed, error={}",
            unsafe { GetLastError() }.0
        );
        return function();
    }
    let result = function();
    for attempt in 1..=3 {
        if unsafe { RevertToSelf() }.is_ok() {
            return result;
        }
        error!(
            "Lossless Scaling: RevertToSelf attempt {attempt} failed, error={}",
            unsafe { GetLastError() }.0
        );
        sleep(Duration::from_millis(50));
    }
    error!("Lossless Scaling: giving up after repeated RevertToSelf failures");
    result
}

fn get_settings_for(token: Option<HANDLE>) -> Option<PathBuf> {
    let local =
        unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, KNOWN_FOLDER_FLAG(0), token) }
            .ok()?;
    let path = PathBuf::from(OsString::from_wide(unsafe { local.as_wide() }));
    unsafe { CoTaskMemFree(Some(local.0 as *const c_void)) };
    Some(path.join("Lossless Scaling").join("settings.xml"))
}

fn get_settings_path() -> Option<PathBuf> {
    if is_running_as_system()
        && let Some(token) = get_user_token(false)
    {
        if let Some(path) = get_settings_for(Some(borrow(&token))) {
            return Some(path);
        }
        debug!("Lossless Scaling: failed to resolve LocalAppData via user token, falling back");
    }
    get_settings_for(None)
}

/// The settings file's tree, read like a text-mode stream
fn read_settings(path: &Path) -> Option<Node> {
    let content = fs::read_to_string(path).ok()?;
    parse_xml(&content.replace("\r\n", "\n")).ok()
}

fn write_settings(tree: &Node, path: &Path) -> bool {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    write_element(&mut out, "", tree, -1);
    if fs::write(path, out.replace('\n', "\r\n")).is_err() {
        warn!("Lossless Scaling: failed to write settings");
        return false;
    }
    true
}

fn is_lossless_executable(path: &Path) -> bool {
    path.is_file()
        && path.file_name().is_some_and(|name| {
            NAMES
                .iter()
                .any(|expected| name.to_string_lossy().eq_ignore_ascii_case(expected))
        })
}

/// Like std::filesystem's lexically_normal
fn normalize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return std::path::absolute(path).unwrap_or_else(|_| path.into());
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir
                if out
                    .components()
                    .next_back()
                    .is_some_and(|last| matches!(last, Component::Normal(_))) =>
            {
                out.pop();
            }
            component => out.push(component),
        }
    }
    out
}

fn find_in_directory(directory: &Path) -> Option<PathBuf> {
    if !directory.is_dir() {
        return None;
    }
    if let Some(found) = NAMES
        .iter()
        .map(|name| normalize(&directory.join(name)))
        .find(|candidate| is_lossless_executable(candidate))
    {
        return Some(found);
    }
    fs::read_dir(directory)
        .ok()?
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .find_map(|entry| {
            NAMES
                .iter()
                .map(|name| normalize(&entry.path().join(name)))
                .find(|candidate| is_lossless_executable(candidate))
        })
}

/// The Lossless Scaling executable the path is, or is in
fn resolve_candidate(candidate: &Path) -> Option<PathBuf> {
    if candidate.as_os_str().is_empty() {
        None
    } else if candidate.is_file() {
        is_lossless_executable(candidate).then(|| normalize(candidate))
    } else if candidate.is_dir() {
        find_in_directory(candidate)
    } else {
        None
    }
}

/// Plausible executables: the hints first, then the common install roots
fn discover_candidates(
    configured: Option<&Path>,
    override_candidate: Option<&Path>,
    default_path: Option<&Path>,
) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut collect = |hint: &Path| {
        if hint.as_os_str().is_empty() {
            return;
        }
        for candidate in [
            resolve_candidate(hint),
            hint.parent().and_then(resolve_candidate),
        ] {
            if let Some(candidate) = candidate.map(|candidate| normalize(&candidate))
                && seen.insert(candidate.to_string_lossy().to_lowercase())
            {
                found.push(candidate);
            }
        }
    };
    for hint in [override_candidate, configured, default_path]
        .into_iter()
        .flatten()
    {
        collect(hint);
    }
    if let Some(parent) = default_path.and_then(Path::parent)
        && !parent.as_os_str().is_empty()
    {
        collect(parent);
        if parent.is_dir() {
            collect(&parent.join("Lossless Scaling"));
            collect(&parent.join(r"Steam\steamapps\common\Lossless Scaling"));
        }
    }
    for name in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        let Some(value) = std::env::var_os(name).filter(|value| !value.is_empty()) else {
            continue;
        };
        if value.len() >= 260 {
            continue;
        }
        let mut value = value.to_string_lossy().into_owned();
        if value.len() == 2 && value.ends_with(':') {
            value.push('\\');
        }
        let root = PathBuf::from(value);
        collect(&root.join("Lossless Scaling"));
        collect(&root.join(r"Steam\steamapps\common\Lossless Scaling"));
    }
    for drive in 'C'..='Z' {
        let root = PathBuf::from(format!("{drive}:\\"));
        collect(&root.join(r"SteamLibrary\steamapps\common\Lossless Scaling"));
        collect(&root.join(r"Steam\steamapps\common\Lossless Scaling"));
    }
    found
}

fn is_regular_exe(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
        && path.is_file()
}

fn resolve_explicit(path: Option<&Path>) -> Option<PathBuf> {
    let path = path?;
    resolve_candidate(path).or_else(|| is_regular_exe(path).then(|| normalize(path)))
}

fn get_configured_path() -> String {
    get_setting("lossless_scaling", "exe_path")
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn as_path(text: &str) -> Option<&Path> {
    (!text.is_empty()).then(|| Path::new(text))
}

/// The executable to tell the app about: the configured one, else the first found
pub fn resolve_executable(configured: &str) -> Option<PathBuf> {
    if let Some(path) = as_path(configured) {
        let resolved = resolve_explicit(Some(path));
        if resolved.is_none() {
            warn!(
                "Lossless Scaling: configured executable path is invalid, not falling back to default: {configured}"
            );
        }
        return resolved;
    }
    discover_candidates(None, None, Some(Path::new(DEFAULT_PATH)))
        .into_iter()
        .next()
}

/// Where Lossless Scaling is, checking input's path instead of the configured one if given
pub fn get_status(input: &Value) -> Value {
    let configured = get_configured_path();
    let override_path = input["path"].as_str().unwrap_or_default();
    let checked = if override_path.is_empty() {
        configured.as_str()
    } else {
        override_path
    };
    let configured_path = as_path(&configured);
    let checked_path = as_path(checked);
    let default_path = Path::new(DEFAULT_PATH);
    let explicit = !checked.is_empty();
    let resolved_configured = resolve_explicit(configured_path);
    let resolved_checked = resolve_explicit(checked_path);
    let resolved_default = resolve_candidate(default_path);
    let is_dir = |path: Option<&Path>| path.is_some_and(Path::is_dir);
    let text = |path: &Path| path.to_string_lossy().into_owned();

    let suggested = if !configured.is_empty() {
        resolved_configured
            .as_deref()
            .map_or(configured.clone(), text)
    } else {
        resolved_default
            .as_deref()
            .map_or(DEFAULT_PATH.into(), text)
    };
    let candidates = discover_candidates(
        configured_path,
        checked_path,
        (!explicit).then_some(default_path),
    );
    let status = if resolved_checked.is_some()
        || (!explicit && (resolved_default.is_some() || !candidates.is_empty()))
    {
        "detected"
    } else if checked.is_empty() {
        "not-configured"
    } else if is_dir(checked_path) {
        "path-is-directory"
    } else {
        "path-not-found"
    };
    let mut out = json!({
        "configured_path": configured,
        "checked_path": checked,
        "configured_exists": resolved_configured.is_some(),
        "checked_exists": resolved_checked.is_some(),
        "configured_is_directory": is_dir(configured_path),
        "checked_is_directory": is_dir(checked_path),
        "default_path": DEFAULT_PATH,
        "default_exists": resolved_default.is_some() || default_path.exists(),
        "default_is_directory": default_path.is_dir(),
        "using_configured_path": explicit,
        "suggested_path": suggested,
        "status": status,
    });
    if let Some(resolved) = resolved_checked {
        out["resolved_path"] = text(&resolved).into();
    }
    if !candidates.is_empty() {
        out["candidates"] = candidates.iter().map(|path| text(path)).collect();
    }
    out
}

fn to_wide(text: &str) -> Vec<u16> {
    std::ffi::OsStr::new(text).encode_wide().collect()
}

/// Lowercase, with backslashes
fn normalize_text(text: &[u16]) -> String {
    String::from_utf16_lossy(text)
        .replace('/', "\\")
        .to_lowercase()
}

fn get_image_path(pid: u32, capacity: usize) -> Option<Vec<u16>> {
    let process = own(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    let mut buffer = vec![0u16; capacity];
    let mut size = buffer.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            borrow(&process),
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut size,
        )
    }
    .ok()?;
    buffer.truncate(size as usize);
    Some(buffer)
}

/// What focus_utils' get_process_image_path gives: none beyond MAX_PATH
fn get_short_image_path(pid: u32) -> Option<String> {
    get_image_path(pid, 260).map(|path| String::from_utf16_lossy(&path))
}

fn is_candidate_window(window: HWND, pid: u32) -> bool {
    let mut owner = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) };
    owner == pid
        && unsafe { IsWindowVisible(window) }.as_bool()
        && unsafe { GetWindow(window, GW_OWNER) }.is_err()
}

/// Calls visit with each top-level window until it returns false
fn enum_windows(mut visit: impl FnMut(HWND) -> bool) {
    unsafe extern "system" fn callback(window: HWND, context: LPARAM) -> BOOL {
        let visit = unsafe { &mut *(context.0 as *mut &mut dyn FnMut(HWND) -> bool) };
        BOOL(visit(window).into())
    }
    let mut visit: &mut dyn FnMut(HWND) -> bool = &mut visit;
    let _ = unsafe { EnumWindows(Some(callback), LPARAM((&raw mut visit) as isize)) };
}

fn find_main_window(pid: u32) -> Option<HWND> {
    let mut found = None;
    enum_windows(|window| {
        if is_candidate_window(window, pid) {
            found = Some(window);
        }
        found.is_none()
    });
    found.or_else(|| {
        let window = HWND(pid as usize as *mut c_void);
        is_candidate_window(window, pid).then_some(window)
    })
}

fn try_focus(window: HWND) -> bool {
    let foreground = unsafe { GetForegroundWindow() };
    let foreground_thread = if foreground.is_invalid() {
        0
    } else {
        unsafe { GetWindowThreadProcessId(foreground, None) }
    };
    let current = unsafe { GetCurrentThreadId() };
    let attach = !foreground.is_invalid() && foreground_thread != 0 && foreground_thread != current;
    if attach {
        let _ = unsafe { AttachThreadInput(current, foreground_thread, true) };
    }
    let _ = unsafe { ShowWindow(window, SW_RESTORE) };
    let flags = SWP_NOMOVE | SWP_NOSIZE;
    let _ = unsafe { SetWindowPos(window, Some(HWND_TOPMOST), 0, 0, 0, 0, flags) };
    let focused = unsafe { SetForegroundWindow(window) }.as_bool();
    let _ = unsafe { SetWindowPos(window, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags) };
    if attach {
        let _ = unsafe { AttachThreadInput(current, foreground_thread, false) };
    }
    focused
}

fn get_window_rect(window: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(window, &mut rect) }.ok()?;
    Some(rect)
}

/// Whether the foreground window is a visible, uncloaked one of the process on a monitor
fn is_foreground(pid: u32) -> bool {
    let window = unsafe { GetForegroundWindow() };
    if pid == 0
        || window.is_invalid()
        || !unsafe { IsWindowVisible(window) }.as_bool()
        || unsafe { IsIconic(window) }.as_bool()
        || unsafe { GetWindow(window, GW_OWNER) }.is_ok()
    {
        return false;
    }
    let mut cloaked = 0u32;
    if unsafe { DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4) }.is_ok()
        && cloaked != 0
    {
        return false;
    }
    let Some(rect) = get_window_rect(window) else {
        return false;
    };
    if rect.right <= rect.left
        || rect.bottom <= rect.top
        || unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONULL) }.is_invalid()
    {
        return false;
    }
    let mut owner = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) };
    owner == pid
}

/// Focuses the process's main window, else any visible one
fn focus_window(pid: u32) -> Option<HWND> {
    if pid == 0 {
        return None;
    }
    if let Some(window) = find_main_window(pid)
        && try_focus(window)
    {
        return Some(window);
    }
    let mut focused = None;
    enum_windows(|window| {
        let mut owner = 0;
        unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) };
        if owner == pid && unsafe { IsWindowVisible(window) }.as_bool() && try_focus(window) {
            focused = Some(window);
        }
        focused.is_none()
    });
    focused
}

fn minimize_if_visible(window: HWND) -> bool {
    if window.is_invalid() || !unsafe { IsWindowVisible(window) }.as_bool() {
        return false;
    }
    unsafe { IsIconic(window) }.as_bool()
        || unsafe { ShowWindowAsync(window, SW_SHOWMINNOACTIVE) }.as_bool()
}

fn minimize_window(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if find_main_window(pid).is_some_and(minimize_if_visible) {
        return true;
    }
    let mut minimized = false;
    enum_windows(|window| {
        let mut owner = 0;
        unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) };
        minimized = owner == pid && minimize_if_visible(window);
        !minimized
    });
    minimized
}

fn click_center(window: HWND) -> bool {
    let Some(rect) = get_window_rect(window) else {
        return false;
    };
    if rect.right - rect.left <= 1 || rect.bottom - rect.top <= 1 {
        return false;
    }
    let mut original = POINT::default();
    let _ = unsafe { GetCursorPos(&mut original) };
    let _ = unsafe {
        SetCursorPos(
            rect.left + (rect.right - rect.left) / 2,
            rect.top + (rect.bottom - rect.top) / 2,
        )
    };
    let click = |flags| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    let sent = unsafe {
        SendInput(
            &[click(MOUSEEVENTF_LEFTDOWN), click(MOUSEEVENTF_LEFTUP)],
            size_of::<INPUT>() as i32,
        )
    };
    let _ = unsafe { SetCursorPos(original.x, original.y) };
    sent == 2
}

struct Hotkey {
    key: u16,
    modifiers: Vec<u16>,
}

/// Like std::stoi: the leading integer, after whitespace
fn parse_int_prefix(text: &str) -> Option<i32> {
    let text = text.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let sign = text.starts_with(['+', '-']) as usize;
    let digits = text[sign..].bytes().take_while(u8::is_ascii_digit).count();
    text[..sign + digits].parse().ok()
}

fn parse_hotkey_key(value: &str) -> Option<u16> {
    let text = value.trim().to_ascii_uppercase();
    let bytes = text.as_bytes();
    if bytes.len() == 1 && (bytes[0].is_ascii_uppercase() || bytes[0].is_ascii_digit()) {
        return Some(bytes[0].into());
    }
    if bytes.len() > 1
        && bytes[0] == b'F'
        && let Some(number) = parse_int_prefix(&text[1..])
        && (1..=24).contains(&number)
    {
        return Some(0x70 + number as u16 - 1);
    }
    let named = [
        ("SPACE", 0x20),
        ("TAB", 0x09),
        ("ESC", 0x1B),
        ("ESCAPE", 0x1B),
        ("ENTER", 0x0D),
        ("RETURN", 0x0D),
        ("BACK", 0x08),
        ("BACKSPACE", 0x08),
        ("INSERT", 0x2D),
        ("DELETE", 0x2E),
        ("HOME", 0x24),
        ("END", 0x23),
        ("PAGEUP", 0x21),
        ("PGUP", 0x21),
        ("PAGEDOWN", 0x22),
        ("PGDN", 0x22),
        ("UP", 0x26),
        ("DOWN", 0x28),
        ("LEFT", 0x25),
        ("RIGHT", 0x27),
    ];
    if let Some((_, key)) = named.iter().find(|(name, _)| *name == text) {
        return Some(*key);
    }
    if text.len() == 7 && text.starts_with("NUMPAD") && bytes[6].is_ascii_digit() {
        return Some(0x60 + u16::from(bytes[6] - b'0'));
    }
    None
}

fn parse_hotkey_modifiers(value: &str) -> Vec<u16> {
    const CONTROL: u16 = 0x11;
    const MENU: u16 = 0x12;
    const SHIFT: u16 = 0x10;
    const LWIN: u16 = 0x5B;
    let modifiers: HashSet<u16> = value
        .split(|c: char| c.is_ascii_whitespace() || "+,;|".contains(c))
        .filter_map(|token| match token.to_ascii_lowercase().as_str() {
            "alt" | "menu" => Some(MENU),
            "control" | "ctrl" => Some(CONTROL),
            "shift" => Some(SHIFT),
            "win" | "windows" | "logo" => Some(LWIN),
            _ => None,
        })
        .collect();
    [CONTROL, MENU, SHIFT, LWIN]
        .into_iter()
        .filter(|key| modifiers.contains(key))
        .collect()
}

fn read_hotkey() -> Option<Hotkey> {
    run_as_user(|| {
        let tree = read_settings(&get_settings_path()?)?;
        let settings = tree.get("Settings")?;
        let text = settings
            .get_text("Hotkey")
            .filter(|text| !text.is_empty())?;
        let Some(key) = parse_hotkey_key(text) else {
            warn!("Lossless Scaling: unrecognized hotkey '{text}'");
            return None;
        };
        Some(Hotkey {
            key,
            modifiers: settings
                .get_text("HotkeyModifierKeys")
                .map(parse_hotkey_modifiers)
                .unwrap_or_default(),
        })
    })
}

fn send_hotkey(hotkey: &Hotkey) -> bool {
    if hotkey.key == 0 {
        return false;
    }
    let is_extended = |key: u16| {
        matches!(
            key,
            0x5B | 0x5C
                | 0xA5
                | 0xA3
                | 0x2D
                | 0x2E
                | 0x24
                | 0x23
                | 0x21
                | 0x22
                | 0x26
                | 0x28
                | 0x25
                | 0x27
                | 0x6F
                | 0x5D
        )
    };
    let key = |key: u16, up: bool| {
        let mut flags = if up {
            KEYEVENTF_KEYUP
        } else {
            Default::default()
        };
        if is_extended(key) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(key),
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        }
    };
    let mut inputs: Vec<INPUT> = hotkey.modifiers.iter().map(|&m| key(m, false)).collect();
    inputs.push(key(hotkey.key, false));
    inputs.push(key(hotkey.key, true));
    inputs.extend(hotkey.modifiers.iter().rev().map(|&m| key(m, true)));
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        warn!(
            "Lossless Scaling: SendInput sent {sent} of {}",
            inputs.len()
        );
        return false;
    }
    true
}

fn apply_hotkey(hotkey: &Hotkey, pid: u32, click_before_send: bool, attempts: u32) -> bool {
    for attempt in 1..=attempts {
        if pid != 0
            && let Some(window) = focus_window(pid)
        {
            sleep(Duration::from_millis(75));
            if click_before_send {
                click_center(window);
            }
            sleep(Duration::from_millis(50));
        }
        let sent = send_hotkey(hotkey);
        if pid != 0 {
            info!(
                "Lossless Scaling: hotkey attempt {attempt}/{attempts} pid={pid} focused={} sent={sent}",
                is_foreground(pid)
            );
        } else {
            info!("Lossless Scaling: hotkey attempt {attempt}/{attempts} pid=none sent={sent}");
        }
        if sent {
            return true;
        }
        sleep(Duration::from_millis(150));
    }
    false
}

fn get_process_ids() -> Vec<u32> {
    let mut ids = vec![0u32; 1024];
    loop {
        let size = (ids.len() * 4) as u32;
        let mut needed = 0;
        if unsafe { EnumProcesses(ids.as_mut_ptr(), size, &mut needed) }.is_err() {
            return Vec::new();
        }
        if needed < size {
            ids.truncate(needed as usize / 4);
            return ids;
        }
        ids.resize(ids.len() * 2, 0);
    }
}

/// The process's CPU time and working set
fn sample_usage(pid: u32) -> Option<(u64, usize)> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid) }
        .or_else(|_| unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
        .ok()?;
    let process = own(process);
    let [mut creation, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
    let times = unsafe {
        GetProcessTimes(
            borrow(&process),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let memory = unsafe {
        GetProcessMemoryInfo(
            borrow(&process),
            (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        )
    };
    times.ok()?;
    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    let working_set = if memory.is_ok() {
        counters.WorkingSetSize
    } else {
        0
    };
    Some((ticks(kernel) + ticks(user), working_set))
}

fn get_cpu_count() -> f64 {
    let mut info = SYSTEM_INFO::default();
    unsafe { GetSystemInfo(&mut info) };
    if info.dwNumberOfProcessors > 0 {
        info.dwNumberOfProcessors.into()
    } else {
        1.0
    }
}

/// The Windows folder, lowercase with a trailing backslash
fn get_windows_prefix() -> String {
    let mut buffer = [0u16; 260];
    let length = unsafe { GetWindowsDirectoryW(Some(&mut buffer)) } as usize;
    if length == 0 || length >= buffer.len() {
        return String::new();
    }
    let mut prefix = String::from_utf16_lossy(&buffer[..length]);
    if !prefix.ends_with('\\') {
        prefix.push('\\');
    }
    prefix.replace('/', "\\").to_lowercase()
}

#[derive(Default)]
struct Observed {
    seen: bool,
    start_cpu: u64,
    last_cpu: u64,
    peak_working_set: usize,
    path: String,
    first_seen: Option<Instant>,
    last_seen: Option<Instant>,
}

struct Score {
    pid: u32,
    path: String,
    cpu_ratio: f64,
    mem_mb: f64,
    preferred: bool,
    exe_match: bool,
}

impl Observed {
    /// None if the process couldn't be sampled, with whether to keep watching it
    fn sample(&mut self, pid: u32, now: Instant) -> Result<(), bool> {
        let Some((cpu, working_set)) = sample_usage(pid) else {
            return Err(self.start_cpu != 0);
        };
        if self.start_cpu == 0 {
            self.start_cpu = cpu;
        }
        self.last_cpu = cpu;
        self.last_seen = Some(now);
        self.peak_working_set = self.peak_working_set.max(working_set);
        Ok(())
    }

    fn get_usage(&self, cpu_count: f64) -> Option<(f64, f64)> {
        let (first, last) = (self.first_seen?, self.last_seen?);
        if self.start_cpu == 0 || self.last_cpu < self.start_cpu || last <= first {
            return None;
        }
        let elapsed = (last - first).as_secs_f64().max(0.1);
        let cpu_seconds = (self.last_cpu - self.start_cpu) as f64 / 10_000_000.0;
        let cpu_ratio = (cpu_seconds / (elapsed * cpu_count)).max(0.0);
        Some((cpu_ratio, self.peak_working_set as f64 / (1024.0 * 1024.0)))
    }
}

/// The likeliest game process: busy, big, matching the hints, and outside the Windows folder
fn pick_best(scores: &[Score], root_pid: Option<u32>) -> Option<&Score> {
    let max_cpu = scores.iter().map(|s| s.cpu_ratio).fold(0.0, f64::max);
    let max_mem = scores.iter().map(|s| s.mem_mb).fold(0.0, f64::max);
    let cpu_weight = if max_cpu < 0.08 { 0.5 } else { 0.7 };
    let windows_prefix = get_windows_prefix();
    let mut best = None;
    let mut best_score = -1.0;
    for score in scores {
        let cpu_norm = if max_cpu > 0.0 {
            score.cpu_ratio / max_cpu
        } else {
            0.0
        };
        let mem_norm = if max_mem > 0.0 {
            score.mem_mb / max_mem
        } else {
            0.0
        };
        let mut combined = cpu_weight * cpu_norm + (1.0 - cpu_weight) * mem_norm;
        if score.preferred {
            combined += 0.2;
        }
        if score.exe_match {
            combined += 0.25;
        }
        if root_pid.is_some_and(|root| root != 0 && root == score.pid) {
            combined += if score.preferred { 0.05 } else { -0.05 };
        }
        combined += score.cpu_ratio.min(1.0) * 0.15;
        if !windows_prefix.is_empty() {
            let system = normalize_text(&to_wide(&score.path)).starts_with(&windows_prefix);
            if system {
                combined -= 0.2;
            }
            if system && score.cpu_ratio < 0.02 && score.mem_mb < 48.0 {
                combined -= 0.05;
            }
        } else if score.cpu_ratio < 0.015 && score.mem_mb < 32.0 {
            combined -= 0.05;
        }
        if combined > best_score {
            best_score = combined;
            best = Some(score);
        }
    }
    best
}

fn is_ignored_process(path: &str) -> bool {
    Path::new(path).file_name().is_some_and(|name| {
        matches!(
            normalize_text(&name.encode_wide().collect::<Vec<_>>()).as_str(),
            "losslessscaling.exe"
                | "lossless scaling.exe"
                | "playnite.fullscreenapp.exe"
                | "playnite.desktopapp.exe"
        )
    })
}

/// The lowercase install folder with a trailing backslash, and executable, to match against
struct Filter {
    install_dir: String,
    exe_path: String,
}

impl Filter {
    fn new(install_dir: &str, exe_path: &str) -> Filter {
        let mut install_dir = normalize_text(&to_wide(install_dir));
        if !install_dir.is_empty() && !install_dir.ends_with('\\') {
            install_dir.push('\\');
        }
        Filter {
            install_dir,
            exe_path: normalize_text(&to_wide(exe_path)),
        }
    }

    fn is_set(&self) -> bool {
        !self.install_dir.is_empty() || !self.exe_path.is_empty()
    }

    fn matches(&self, path: &str) -> bool {
        if path.is_empty() {
            return false;
        }
        let path = normalize_text(&to_wide(path));
        (!self.exe_path.is_empty() && path == self.exe_path)
            || (!self.install_dir.is_empty() && path.starts_with(&self.install_dir))
    }
}

fn match_foreground(filter: &Filter) -> Option<u32> {
    let window = unsafe { GetForegroundWindow() };
    if window.is_invalid() {
        return None;
    }
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }
    let path = get_short_image_path(pid).filter(|path| !is_ignored_process(path))?;
    if filter.is_set() && !filter.matches(&path) {
        return None;
    }
    info!("Lossless Scaling: using foreground PID={pid} exe={path}");
    Some(pid)
}

/// The game process to focus, watching the windowed candidates for a while if there are several
fn select_focus_pid(filter: &Filter, preferred_pid: Option<u32>) -> Option<u32> {
    if !filter.is_set() {
        warn!("Lossless Scaling: PID selection using windowed heuristic (install/exe empty)");
    }
    let initial: Vec<u32> = get_process_ids()
        .into_iter()
        .filter(|&pid| {
            pid != 0
                && get_short_image_path(pid).is_some_and(|path| {
                    !is_ignored_process(&path)
                        && find_main_window(pid).is_some()
                        && (!filter.is_set() || filter.matches(&path))
                })
        })
        .collect();
    match initial[..] {
        [] => return None,
        [pid] => return Some(pid),
        _ => {}
    }
    let mut observed: HashMap<u32, Observed> = HashMap::new();
    let deadline = Instant::now() + OBSERVATION;
    let cpu_count = get_cpu_count();
    while Instant::now() < deadline {
        let now = Instant::now();
        for pid in get_process_ids() {
            if pid == 0 || !initial.contains(&pid) {
                continue;
            }
            let entry = observed.entry(pid).or_default();
            if !entry.seen {
                let Some(path) = get_short_image_path(pid)
                    .filter(|path| !is_ignored_process(path))
                    .filter(|path| !filter.is_set() || filter.matches(path))
                else {
                    observed.remove(&pid);
                    continue;
                };
                *entry = Observed {
                    seen: true,
                    path,
                    first_seen: Some(now),
                    last_seen: Some(now),
                    ..Default::default()
                };
            }
            if entry.sample(pid, now) == Err(false) {
                observed.remove(&pid);
            }
        }
        sleep(POLL_INTERVAL);
    }
    let scores: Vec<Score> = observed
        .into_iter()
        .filter(|(_, candidate)| !candidate.path.is_empty())
        .filter_map(|(pid, candidate)| {
            let (cpu_ratio, mem_mb) = candidate.get_usage(cpu_count)?;
            let normalized = normalize_text(&to_wide(&candidate.path));
            Some(Score {
                pid,
                cpu_ratio,
                mem_mb,
                preferred: !filter.install_dir.is_empty()
                    && normalized.starts_with(&filter.install_dir),
                exe_match: !filter.exe_path.is_empty() && normalized == filter.exe_path,
                path: candidate.path,
            })
        })
        .collect();
    let Some(best) = pick_best(&scores, preferred_pid) else {
        return Some(initial[0]);
    };
    debug!(
        "Lossless Scaling: focus candidate PID={} cpu={} memMB={}",
        best.pid,
        format_double(best.cpu_ratio, 6),
        format_double(best.mem_mb, 6)
    );
    info!(
        "Lossless Scaling: selected focus PID={} exe={}",
        best.pid, best.path
    );
    Some(best.pid)
}

/// The running Lossless Scaling processes
struct Instances {
    pids: Vec<u32>,
    exe_path: Option<PathBuf>,
    previously_running: bool,
    stopped: bool,
}

fn capture_instances() -> Instances {
    let mut pids: Vec<u32> = Vec::new();
    let mut exe_path = None;
    for name in ["Lossless Scaling.exe", "LosslessScaling.exe"] {
        for pid in find_process_ids(&[name]).0 {
            if pids.contains(&pid) {
                continue;
            }
            pids.push(pid);
            if exe_path.is_none() {
                exe_path = get_image_path(pid, 32768)
                    .map(|path| PathBuf::from(OsString::from_wide(&path)));
            }
        }
    }
    Instances {
        previously_running: !pids.is_empty(),
        pids,
        exe_path,
        stopped: false,
    }
}

fn stop_instances(instances: &mut Instances) {
    if instances.pids.is_empty() {
        return;
    }
    enum_windows(|window| {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        if pid != 0 && instances.pids.contains(&pid) {
            let _ = unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        true
    });
    for &pid in &instances.pids {
        let Ok(process) =
            (unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, false, pid) })
        else {
            continue;
        };
        let process = own(process);
        if unsafe { WaitForSingleObject(borrow(&process), 4000) } == WAIT_TIMEOUT {
            let _ = unsafe { TerminateProcess(borrow(&process), 0) };
            unsafe { WaitForSingleObject(borrow(&process), 2000) };
        }
    }
    instances.stopped = true;
}

/// The default profile's settings the Vibeshine one overrides, as found
#[derive(Clone)]
struct Backup(Vec<Option<Typed>>);

const BACKUP_FIELDS: [(&str, Kind); 22] = [
    ("AutoScale", Kind::Text),
    ("AutoScaleDelay", Kind::Int),
    ("LSFG3Target", Kind::Int),
    ("CaptureApi", Kind::Text),
    ("QueueTarget", Kind::Int),
    ("HdrSupport", Kind::Bool),
    ("LSFGFlowScale", Kind::Int),
    ("LSFGSize", Kind::Text),
    ("LSFG3Mode1", Kind::Text),
    ("FrameGeneration", Kind::Text),
    ("ScalingType", Kind::Text),
    ("LS1Type", Kind::Text),
    ("ScalingMode", Kind::Text),
    ("ResizeBeforeScaling", Kind::Bool),
    ("ScalingFitMode", Kind::Text),
    ("ScaleFactor", Kind::Double),
    ("Sharpness", Kind::Int),
    ("LS1Sharpness", Kind::Int),
    ("Anime4kType", Kind::Text),
    ("VRS", Kind::Bool),
    ("SyncMode", Kind::Text),
    ("MaxFrameLatency", Kind::Int),
];

/// The first profile without a path (the defaults), and the first profile
fn find_templates(profiles: &Node) -> (Option<usize>, Option<usize>) {
    let mut first = None;
    for (index, (name, profile)) in profiles.children.iter().enumerate() {
        if name != "Profile" {
            continue;
        }
        first.get_or_insert(index);
        if profile.get_text("Path").is_none_or(str::is_empty) {
            return (Some(index), first);
        }
    }
    (None, first)
}

fn remove_vibeshine_profiles(profiles: &mut Node) -> bool {
    let count = profiles.children.len();
    profiles.children.retain(|(name, profile)| {
        name != "Profile" || profile.get_text("Title").unwrap_or_default() != PROFILE_TITLE
    });
    profiles.children.len() != count
}

fn restore_profile(profile: &mut Node, backup: &Backup) -> bool {
    let mut changed = false;
    for (&(key, kind), value) in BACKUP_FIELDS.iter().zip(&backup.0) {
        let current = profile.get_typed(key, kind);
        match value {
            Some(value) => {
                let differs = match (&current, value) {
                    (Some(Typed::Double(current)), Typed::Double(value)) => {
                        (current - value).abs() > f64::EPSILON
                    }
                    (current, value) => current.as_ref() != Some(value),
                };
                if differs {
                    profile.put(key, value.format());
                    changed = true;
                }
            }
            None if current.is_some() => {
                profile.erase(key);
                changed = true;
            }
            None => {}
        }
    }
    changed
}

fn get_executable_names(base_dir: Option<&Path>, explicit: Option<&Path>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |candidate: &Path| {
        if names.len() >= MAX_EXECUTABLES {
            return false;
        }
        let name = candidate
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        if let Some(name) = name.filter(|_| is_regular_exe(candidate))
            && seen.insert(name.to_lowercase())
        {
            names.push(name);
        }
        names.len() < MAX_EXECUTABLES
    };
    if let Some(explicit) = explicit {
        let within = base_dir.is_none_or(|base| {
            base.as_os_str().is_empty()
                || explicit
                    .strip_prefix(base)
                    .is_ok_and(|rest| !rest.components().any(|c| c == Component::ParentDir))
        });
        if within {
            add(explicit);
        }
    } else if let Some(base) = base_dir.filter(|base| !base.as_os_str().is_empty()) {
        fn visit(directory: &Path, add: &mut dyn FnMut(&Path) -> bool) -> bool {
            let Ok(entries) = fs::read_dir(directory) else {
                return true;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let more = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    visit(&path, add)
                } else {
                    add(&path)
                };
                if !more {
                    return false;
                }
            }
            true
        }
        visit(base, &mut add);
    }
    names.sort_by_key(|name| name.to_lowercase());
    names
}

fn get_existing_dir(path: Option<PathBuf>) -> Option<PathBuf> {
    let path = path.filter(|path| !path.as_os_str().is_empty())?;
    let path = std::path::absolute(&path).unwrap_or(path);
    path.is_dir().then_some(path)
}

fn resolve_base_dir(install_dir: &str, exe_path: &str) -> Option<PathBuf> {
    get_existing_dir(as_path(install_dir).map(Path::to_path_buf))
        .or_else(|| get_existing_dir(as_path(exe_path)?.parent().map(Path::to_path_buf)))
}

fn resolve_explicit_exe(exe_path: &str) -> Option<PathBuf> {
    let path = as_path(exe_path)?;
    let path = std::path::absolute(path).unwrap_or_else(|_| path.into());
    path.is_file().then_some(path)
}

fn make_profile(template: Option<&Node>, options: &Options, filter: &str) -> Node {
    let mut profile = template.cloned().unwrap_or_default();
    profile.put("Title", PROFILE_TITLE);
    profile.put("Path", filter);
    profile.put("Filter", filter);
    profile.put("AutoScale", options.legacy_auto_detect.to_string());
    profile.put("AutoScaleDelay", "0");
    profile.put("SyncMode", "OFF");
    if let Some(capture_api) = &options.capture_api {
        profile.put("CaptureApi", capture_api.to_ascii_uppercase());
    }
    if let Some(queue_target) = options.queue_target {
        profile.put("QueueTarget", queue_target.max(0).to_string());
    }
    if let Some(hdr) = options.hdr_enabled {
        profile.put("HdrSupport", hdr.to_string());
    }
    profile.put(
        "FrameGeneration",
        options
            .frame_generation_mode
            .as_ref()
            .map_or("Off".into(), |mode| mode.to_ascii_uppercase()),
    );
    if let Some(mode) = &options.lsfg3_mode {
        profile.put("LSFG3Mode1", mode.to_ascii_uppercase());
    }
    if let Some(performance) = options.performance_mode {
        let size = if performance {
            "PERFORMANCE"
        } else {
            "BALANCED"
        };
        profile.put("LSFGSize", size);
        if options
            .scaling_type
            .as_ref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("LS1"))
        {
            profile.put("LS1Type", size);
        }
    }
    profile.put("MaxFrameLatency", "1");
    if let Some(flow) = options.flow_scale {
        profile.put("LSFGFlowScale", flow.clamp(0, 100).to_string());
    }
    if let Some(target) = options.target_fps.filter(|&target| target > 0) {
        profile.put("LSFG3Target", target.clamp(1, 480).to_string());
    }
    let scale = options
        .resolution_scale_factor
        .map(|scale| scale.clamp(1.0, 10.0));
    if let Some(scale) = scale {
        profile.put("ScaleFactor", format_double(scale, 17));
    }
    if let Some(kind) = &options.scaling_type {
        profile.put("ScalingType", kind.clone());
    } else if let Some(scale) = scale {
        profile.put(
            "ScalingType",
            if (scale - 1.0).abs() < 0.01 {
                "Off"
            } else {
                "Auto"
            },
        );
    }
    if scale.is_some_and(|scale| (scale - 1.0).abs() > 0.01) {
        profile.put("ScalingMode", "Custom");
        profile.put("ResizeBeforeScaling", "true");
    }
    if let Some(sharpness) = options.sharpness {
        profile.put("Sharpness", sharpness.clamp(1, 10).to_string());
    }
    if let Some(sharpness) = options.ls1_sharpness {
        profile.put("LS1Sharpness", sharpness.clamp(1, 10).to_string());
    }
    if let Some(kind) = &options.anime4k_type {
        profile.put("Anime4kType", kind.to_ascii_uppercase());
    }
    if let Some(vrs) = options.anime4k_vrs {
        profile.put("VRS", vrs.to_string());
    }
    profile
}

/// Replaces the Vibeshine profile with one for the game. Returns whether the settings were
/// written, and the defaults to restore if the profile was added.
fn apply_profile(options: &Options, install_dir: &str, exe_path: &str) -> (bool, Option<Backup>) {
    run_as_user(|| {
        let Some(path) = get_settings_path() else {
            return (false, None);
        };
        let Some(mut tree) = read_settings(&path) else {
            warn!("Lossless Scaling: failed to read settings");
            return (false, None);
        };
        let Some(profiles) = tree
            .get_mut("Settings")
            .and_then(|settings| settings.get_mut("GameProfiles"))
        else {
            warn!("Lossless Scaling: GameProfiles missing");
            return (false, None);
        };
        let removed = remove_vibeshine_profiles(profiles);
        let (defaults, first) = find_templates(profiles);
        let template = defaults
            .or(first)
            .map(|index| profiles.children[index].1.clone());
        let backup = Backup(
            BACKUP_FIELDS
                .iter()
                .map(|&(key, kind)| template.as_ref()?.get_typed(key, kind))
                .collect(),
        );
        let base_dir = resolve_base_dir(install_dir, exe_path);
        let explicit = resolve_explicit_exe(exe_path);
        let names = if base_dir.is_some() || explicit.is_some() {
            get_executable_names(base_dir.as_deref(), explicit.as_deref())
        } else {
            Vec::new()
        };
        let filter = names
            .iter()
            .map(|name| name.to_lowercase())
            .filter(|name| !name.is_empty())
            .collect::<Vec<_>>()
            .join(";");
        let inserted = !filter.is_empty();
        if inserted {
            let profile = make_profile(template.as_ref(), options, &filter);
            profiles.children.push(("Profile".into(), profile));
        }
        if !removed && !inserted {
            return (false, None);
        }
        (write_settings(&tree, &path), inserted.then_some(backup))
    })
}

fn restore_settings(backup: &Backup) -> bool {
    run_as_user(|| {
        let Some(path) = get_settings_path() else {
            return false;
        };
        let Some(mut tree) = read_settings(&path) else {
            return false;
        };
        let Some(profiles) = tree
            .get_mut("Settings")
            .and_then(|settings| settings.get_mut("GameProfiles"))
        else {
            return false;
        };
        let mut changed = remove_vibeshine_profiles(profiles);
        if let (Some(defaults), _) = find_templates(profiles) {
            changed |= restore_profile(&mut profiles.children[defaults].1, backup);
        }
        changed && write_settings(&tree, &path)
    })
}

fn get_existing(path: Option<PathBuf>) -> Option<PathBuf> {
    path.filter(|path| path.exists())
}

/// The executable to relaunch: from the environment, the running one, the per-user install,
/// then Program Files
fn find_launch_executable(instances: &Instances) -> Option<PathBuf> {
    get_existing(get_env_path("SUNSHINE_LOSSLESS_SCALING_EXE"))
        .or_else(|| get_existing(instances.exe_path.clone()))
        .or_else(|| {
            let local = get_settings_path()?.parent()?.parent()?.to_path_buf();
            get_existing(Some(
                local
                    .join("Programs")
                    .join("Lossless Scaling")
                    .join("Lossless Scaling.exe"),
            ))
        })
        .or_else(|| {
            ["PROGRAMFILES", "PROGRAMFILES(X86)"]
                .iter()
                .find_map(|name| {
                    let base = get_env_path(name).filter(|base| base.as_os_str().len() < 260)?;
                    get_existing(Some(
                        base.join("Lossless Scaling").join("Lossless Scaling.exe"),
                    ))
                })
        })
}

fn focus_with_retry(pid: u32) -> bool {
    for _ in 0..4 {
        if focus_window(pid).is_some() {
            return true;
        }
        sleep(Duration::from_millis(120));
    }
    false
}

/// Starts the executable as the console user if we're the system service, then puts its
/// window in front, the game's above it
fn launch(exe: &Path, game_pid: u32, minimize: bool) -> Result<(), u32> {
    unsafe { SetLastError(WIN32_ERROR(0)) };
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: SW_SHOWNORMAL.0 as u16,
        ..Default::default()
    };
    let exe_wide = HSTRING::from(exe.as_os_str());
    let mut cmdline: Vec<u16> = format!("\"{}\"", exe.display()).encode_utf16().collect();
    cmdline.push(0);
    let mut info = PROCESS_INFORMATION::default();
    let mut launched = false;
    if is_running_as_system() {
        if let Some(token) = get_user_token(false) {
            let mut environment: *mut c_void = std::ptr::null_mut();
            if unsafe { CreateEnvironmentBlock(&mut environment, Some(borrow(&token)), false) }
                .is_err()
            {
                environment = std::ptr::null_mut();
            }
            if unsafe { ImpersonateLoggedOnUser(borrow(&token)) }.is_ok() {
                let created = unsafe {
                    CreateProcessAsUserW(
                        Some(borrow(&token)),
                        &exe_wide,
                        Some(PWSTR(cmdline.as_mut_ptr())),
                        None,
                        None,
                        false,
                        CREATE_UNICODE_ENVIRONMENT,
                        (!environment.is_null()).then_some(environment.cast_const()),
                        PCWSTR::null(),
                        &startup,
                        &mut info,
                    )
                };
                if created.is_err() {
                    let error = unsafe { GetLastError() };
                    warn!(
                        "Lossless Scaling: CreateProcessAsUser failed, error={}",
                        error.0
                    );
                    unsafe { SetLastError(error) };
                }
                if unsafe { RevertToSelf() }.is_err() {
                    error!(
                        "Lossless Scaling: failed to revert impersonation after launch, error={}",
                        unsafe { GetLastError() }.0
                    );
                    unsafe { DebugBreak() };
                }
                launched = created.is_ok();
            } else {
                let error = unsafe { GetLastError() };
                warn!(
                    "Lossless Scaling: impersonation failed for CreateProcessAsUser, error={}",
                    error.0
                );
                unsafe { SetLastError(error) };
            }
            if !environment.is_null() {
                let _ = unsafe { DestroyEnvironmentBlock(environment) };
            }
        } else {
            debug!("Lossless Scaling: no user token available for impersonated launch");
        }
    }
    if !launched
        && unsafe {
            CreateProcessW(
                &exe_wide,
                Some(PWSTR(cmdline.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_UNICODE_ENVIRONMENT,
                None,
                PCWSTR::null(),
                &startup,
                &mut info,
            )
        }
        .is_err()
    {
        let error = unsafe { GetLastError() }.0;
        warn!("Lossless Scaling: CreateProcess fallback failed, error={error}");
        return Err(error);
    }
    let _ = unsafe { CloseHandle(info.hThread) };
    let process = own(info.hProcess);
    let pid = info.dwProcessId;
    unsafe { WaitForInputIdle(borrow(&process), 5000) };
    let mut focused = false;
    if game_pid != 0 {
        focus_with_retry(game_pid);
        sleep(Duration::from_millis(150));
        focused |= focus_with_retry(pid);
        sleep(Duration::from_millis(150));
        focus_with_retry(game_pid);
        sleep(Duration::from_millis(150));
        focused |= focus_with_retry(pid);
    } else {
        focused = focus_with_retry(pid);
    }
    let minimized = minimize && minimize_window(pid);
    if !focused {
        focused = focus_window(pid).is_some();
    }
    if game_pid != 0 {
        sleep(Duration::from_millis(150));
        focus_with_retry(game_pid);
    }
    if !focused {
        debug!("Lossless Scaling: launched but could not focus window");
    }
    if minimize && !minimized {
        debug!("Lossless Scaling: launched but could not minimize window");
    }
    Ok(())
}

fn wait_for_executables(names: &[String], timeout_seconds: i32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(timeout_seconds as u64);
    while Instant::now() < deadline {
        if names
            .iter()
            .any(|name| !name.is_empty() && !find_process_ids(&[name.as_str()]).0.is_empty())
        {
            debug!("Lossless Scaling: game executable detected in process list");
            return true;
        }
        sleep(Duration::from_millis(250));
    }
    debug!("Lossless Scaling: timeout waiting for game executable to appear");
    false
}

/// Brings Lossless Scaling up for the game and sends it the scaling hotkey
fn restart_foreground(
    instances: &Instances,
    force_launch: bool,
    install_dir: &str,
    exe_path: &str,
    game_pid: u32,
    legacy_auto_detect: bool,
) {
    if !instances.stopped && instances.previously_running {
        for &pid in &instances.pids {
            focus_window(pid);
            if !legacy_auto_detect {
                minimize_window(pid);
            }
        }
    }
    let should_launch = force_launch || instances.pids.is_empty() || instances.stopped;
    let filter = Filter::new(install_dir, exe_path);
    let select =
        |preferred| select_focus_pid(&filter, preferred).or_else(|| match_foreground(&filter));
    let mut target = game_pid;
    if target == 0 {
        target = select_focus_pid(&filter, None).unwrap_or(0);
    }
    if target == 0 {
        target = match_foreground(&filter).unwrap_or(0);
    }
    if !install_dir.is_empty() || !exe_path.is_empty() {
        let base_dir = resolve_base_dir(install_dir, exe_path);
        let names = get_executable_names(
            base_dir.as_deref(),
            resolve_explicit_exe(exe_path).as_deref(),
        );
        if !names.is_empty() {
            let timeout = std::env::var("SUNSHINE_LOSSLESS_WAIT_TIMEOUT")
                .ok()
                .and_then(|value| parse_int_prefix(&value))
                .filter(|&value| value > 0)
                .map_or(10, |value| value.clamp(1, 60));
            debug!(
                "Lossless Scaling: waiting up to {timeout} seconds for game process to appear (checking {} executables)",
                names.len()
            );
            if wait_for_executables(&names, timeout) {
                info!("Lossless Scaling: game detected");
            }
        }
    }
    if target == 0 {
        target = select(None).unwrap_or(0);
    }
    if should_launch {
        let Some(exe) = find_launch_executable(instances) else {
            debug!("Lossless Scaling: executable path not resolved for relaunch");
            return;
        };
        if let Err(error) = launch(&exe, target, !legacy_auto_detect) {
            warn!("Lossless Scaling: relaunch failed, error={error}");
            return;
        }
        info!("Lossless Scaling: relaunched at {}", exe.display());
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut ready = false;
        while Instant::now() < deadline {
            if !capture_instances().pids.is_empty() {
                ready = true;
                break;
            }
            sleep(Duration::from_millis(150));
        }
        if ready {
            sleep(Duration::from_millis(150));
        } else {
            debug!("Lossless Scaling: hotkey readiness wait timed out");
        }
    }
    let Some(hotkey) = read_hotkey() else {
        warn!("Lossless Scaling: no hotkey configured; skipping activation");
        return;
    };
    let modifiers = if hotkey.modifiers.is_empty() {
        "none".into()
    } else {
        hotkey
            .modifiers
            .iter()
            .map(|modifier| format!("0x{modifier:x}"))
            .collect::<Vec<_>>()
            .join("+")
    };
    debug!(
        "Lossless Scaling: hotkey vk=0x{:x} mods={modifiers}",
        hotkey.key
    );
    if target == 0 {
        target = match_foreground(&filter).unwrap_or(0);
    }
    if legacy_auto_detect {
        for _ in 0..3 {
            if target != 0 {
                break;
            }
            sleep(Duration::from_secs(1));
            target = select(None).unwrap_or(0);
        }
        return;
    }
    let focused = target != 0 && focus_window(target).is_some();
    if !apply_hotkey(&hotkey, target, focused, 3) {
        warn!("Lossless Scaling: failed to send hotkey after retries");
    }
    if target == 0 {
        return;
    }
    for _ in 0..12 {
        sleep(Duration::from_secs(1));
        let Some(next) = select_focus_pid(&filter, Some(target)).filter(|&next| next != target)
        else {
            continue;
        };
        info!("Lossless Scaling: retargeting from PID={target} to PID={next}");
        apply_hotkey(&hotkey, target, true, 2);
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut window = None;
        while Instant::now() < deadline {
            window = find_main_window(next);
            if window.is_some() {
                break;
            }
            sleep(Duration::from_millis(100));
        }
        match window {
            Some(window) => {
                try_focus(window);
            }
            None => {
                focus_window(next);
            }
        }
        apply_hotkey(&hotkey, next, true, 2);
        target = next;
    }
}

struct Selection {
    pid: u32,
    path: String,
    directory: String,
}

/// The new process (since the baseline) likeliest to be the game, watched for a while
fn detect_game(baseline: &[u32], root_pid: u32, preferred: &str) -> Option<Selection> {
    let mut observed: HashMap<u32, Observed> = HashMap::new();
    let deadline = Instant::now() + OBSERVATION;
    let cpu_count = get_cpu_count();
    while Instant::now() < deadline {
        if STOP.load(SeqCst) {
            return None;
        }
        let now = Instant::now();
        for pid in get_process_ids() {
            if pid == 0 || baseline.contains(&pid) {
                continue;
            }
            let entry = observed.entry(pid).or_default();
            if !entry.seen {
                entry.seen = true;
                entry.first_seen = Some(now);
                entry.last_seen = Some(now);
            }
            match entry.sample(pid, now) {
                Err(false) => {
                    observed.remove(&pid);
                    continue;
                }
                Err(true) => continue,
                Ok(()) => {}
            }
            if entry.path.is_empty() {
                entry.path = get_short_image_path(pid).unwrap_or_default();
            }
        }
        sleep(POLL_INTERVAL);
    }
    if STOP.load(SeqCst) || observed.is_empty() {
        return None;
    }
    let is_preferred = |path: &str| {
        let path = normalize_text(&to_wide(path));
        !preferred.is_empty()
            && path.starts_with(preferred)
            && (path.len() == preferred.len() || path[preferred.len()..].starts_with('\\'))
    };
    let scores: Vec<Score> = observed
        .into_iter()
        .filter_map(|(pid, mut candidate)| {
            let (cpu_ratio, mem_mb) = candidate.get_usage(cpu_count)?;
            if candidate.path.is_empty() {
                candidate.path = get_short_image_path(pid).unwrap_or_default();
            }
            if candidate.path.is_empty() {
                return None;
            }
            Some(Score {
                pid,
                cpu_ratio,
                mem_mb,
                preferred: is_preferred(&candidate.path),
                exe_match: false,
                path: candidate.path,
            })
        })
        .collect();
    let best = pick_best(&scores, Some(root_pid))?;
    let directory = Path::new(&best.path)
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default();
    debug!(
        "Lossless Scaling: candidate PID={} exe={} cpu={} memMB={}",
        best.pid,
        best.path,
        format_double(best.cpu_ratio, 6),
        format_double(best.mem_mb, 6)
    );
    Some(Selection {
        pid: best.pid,
        path: best.path.clone(),
        directory,
    })
}

fn lock_runtime() -> std::sync::MutexGuard<'static, Runtime> {
    RUNTIME.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Remembers the running processes, so a later start can tell the game's apart
pub fn capture_baseline() {
    *BASELINE.lock().unwrap_or_else(PoisonError::into_inner) = get_process_ids()
        .into_iter()
        .filter(|&pid| pid != 0)
        .collect();
}

fn run(options: Options, baseline: Vec<u32>, install_dir_hint: String, root_pid: u32) {
    let mut preferred = normalize_text(&to_wide(&install_dir_hint));
    while preferred.ends_with('\\') {
        preferred.pop();
    }
    debug!(
        "Lossless Scaling: monitoring for new processes (baseline={}, root_pid={root_pid})",
        baseline.len()
    );
    let Some(selection) =
        detect_game(&baseline, root_pid, &preferred).filter(|_| !STOP.load(SeqCst))
    else {
        debug!("Lossless Scaling: no candidate detected within bootstrap window");
        return;
    };
    let delay = options.launch_delay_seconds.max(0);
    if delay > 0 {
        info!("Lossless Scaling: delaying launch by {delay} seconds after game start");
        let deadline = Instant::now() + Duration::from_secs(delay as u64);
        while Instant::now() < deadline {
            if STOP.load(SeqCst) {
                return;
            }
            sleep(Duration::from_millis(200));
        }
    }
    if !options.enabled {
        debug!("Lossless Scaling: disabled by configuration, skipping auto launch");
        return;
    }
    let mut instances = capture_instances();
    if instances.exe_path.is_none() {
        instances.exe_path = options.configured_path.as_ref().map(PathBuf::from);
    }
    if STOP.load(SeqCst) {
        return;
    }
    if !instances.pids.is_empty() {
        stop_instances(&mut instances);
    }
    let install_dir = if install_dir_hint.is_empty() {
        selection.directory.clone()
    } else {
        install_dir_hint
    };
    let (changed, backup) = apply_profile(&options, &install_dir, &selection.path);
    lock_runtime().backup = backup;
    if STOP.load(SeqCst) {
        return;
    }
    restart_foreground(
        &instances,
        changed,
        &install_dir,
        &selection.path,
        selection.pid,
        options.legacy_auto_detect,
    );
    info!(
        "Lossless Scaling: launched helper for PID={} ({})",
        selection.pid, selection.path
    );
}

/// Watches for the app's game to start, then brings up Lossless Scaling for it
pub fn start(options: &Value, install_dir_hint: &str, root_pid: u32) {
    stop();
    let options = match Options::deserialize(options) {
        Ok(mut options) => {
            options.flow_scale = options.flow_scale.map(|flow| flow.clamp(0, 100));
            options.resolution_scale_factor = options
                .resolution_scale_factor
                .map(|scale| scale.clamp(1.0, 10.0));
            options.sharpness = options.sharpness.map(|sharpness| sharpness.clamp(1, 10));
            options.ls1_sharpness = options
                .ls1_sharpness
                .map(|sharpness| sharpness.clamp(1, 10));
            options.launch_delay_seconds = options.launch_delay_seconds.max(0);
            options.anime4k_type = options.anime4k_type.map(|kind| kind.to_ascii_uppercase());
            options
        }
        Err(e) => {
            warn!("Lossless Scaling: exception during auto launch: {e}");
            return;
        }
    };
    let baseline = mem::take(&mut *BASELINE.lock().unwrap_or_else(PoisonError::into_inner));
    let install_dir_hint = install_dir_hint.to_owned();
    lock_runtime().thread = Some(thread::spawn(move || {
        run(options, baseline, install_dir_hint, root_pid);
    }));
}

/// Stops watching, and restores the settings and processes the profile changed
pub fn stop() {
    STOP.store(true, SeqCst);
    let thread = lock_runtime().thread.take();
    if let Some(thread) = thread {
        let _ = thread.join();
    }
    STOP.store(false, SeqCst);
    let Some(backup) = lock_runtime().backup.take() else {
        return;
    };
    let mut instances = capture_instances();
    if !instances.pids.is_empty() {
        stop_instances(&mut instances);
    }
    if restore_settings(&backup) {
        info!("Lossless Scaling: restored previous profile");
    }
}
