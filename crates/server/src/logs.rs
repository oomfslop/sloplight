//! Log exports, sanitized of user names and addresses, and on Windows the crash dumps

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Datelike, Local, Timelike, Utc};
use regex::bytes::Regex;
use serde_json::{Value, json};
use zip::write::SimpleFileOptions;

use crate::api::{get_folders, get_log_files};
use crate::apps_api::get_str;
use crate::auth;
use crate::http::RawRequest;
use crate::webui::{Reply, authenticate, parse_body, platform, reply_error, reply_json};

const READ_LIMIT: usize = 64 << 20;

/// Replaces user names, addresses and emails with numbered placeholders, the same value always
/// with the same one
#[derive(Default)]
struct Sanitizer {
    placeholders: HashMap<String, String>,
}

/// Pattern, capture, priority, kind, which values to replace
type Pattern = (Regex, usize, u8, &'static str, fn(&str) -> bool);

static PATTERNS: LazyLock<[Pattern; 8]> = LazyLock::new(|| {
    let compile = |pattern: &str| Regex::new(pattern).unwrap();
    let any: fn(&str) -> bool = |_| true;
    let user: fn(&str) -> bool = |value| !is_service_identity(value);
    [
        (
            compile(r#"(?i)(?:[A-Za-z]:[\\/]+Users[\\/]+)([^\\/,:;"'<>()\[\]{}|]+)"#),
            1,
            10,
            "USER",
            any,
        ),
        (
            compile(r#"(?i)(?:^|[^A-Za-z0-9_])/(?:home|Users)/([^/\s:,;"'<>()\[\]{}|]+)"#),
            1,
            10,
            "USER",
            any,
        ),
        (
            compile(r#"(?i)(?-u:\b)(?:username|user_name|user)(?-u:\b)\s*[:=]\s*["']([^"']+)["']"#),
            1,
            0,
            "USER",
            user,
        ),
        (
            compile(r"(?i)(?-u:\b)(?:username|user_name|user)(?-u:\b)\s*[:=]\s*([A-Za-z0-9._-]+)"),
            1,
            0,
            "USER",
            user,
        ),
        (
            compile(
                r"(?:^|[^0-9A-Za-z])((?:25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])(?:\.(?:25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])){3})(?:[^0-9A-Za-z]|$)",
            ),
            1,
            20,
            "IP",
            any,
        ),
        (
            compile(r"(?:^|[^0-9A-Za-z:.])([0-9A-Fa-f:.]{2,})(?:[^0-9A-Za-z:.]|$)"),
            1,
            20,
            "IP",
            is_ipv6,
        ),
        (
            compile(
                r"(?-u:\b)([0-9A-Fa-f]{2}(?::[0-9A-Fa-f]{2}){5}|[0-9A-Fa-f]{2}(?:-[0-9A-Fa-f]{2}){5})(?-u:\b)",
            ),
            1,
            30,
            "MAC",
            any,
        ),
        (
            compile(
                r"(?-u:\b)[A-Za-z0-9.!#$%&'*+/=?^_`{|}~-]+@[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?(?:\.[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?)+(?-u:\b)",
            ),
            0,
            40,
            "EMAIL",
            any,
        ),
    ]
});

impl Sanitizer {
    fn sanitize(&mut self, input: &[u8]) -> Vec<u8> {
        let mut replacements = Vec::new();
        for (pattern, capture, priority, kind, accept) in PATTERNS.iter() {
            let mut start = 0;
            // Each search starts where the last value ended, as its own haystack: boundary
            // patterns consume punctuation the next value in a list needs
            while start <= input.len() {
                let Some(found) = pattern
                    .captures(&input[start..])
                    .and_then(|captures| captures.get(*capture))
                else {
                    break;
                };
                let value = String::from_utf8_lossy(found.as_bytes()).into_owned();
                let (begin, end) = (start + found.start(), start + found.end());
                start += found.end().max(found.start() + 1);
                if accept(&value) {
                    replacements.push((begin, end, *priority, self.get_placeholder(kind, &value)));
                }
            }
        }
        replacements.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
        let mut output = Vec::with_capacity(input.len());
        let mut cursor = 0;
        for (begin, end, _, value) in replacements {
            if begin < cursor || end > input.len() {
                continue;
            }
            output.extend_from_slice(&input[cursor..begin]);
            output.extend_from_slice(value.as_bytes());
            cursor = end;
        }
        output.extend_from_slice(&input[cursor..]);
        output
    }

    fn get_placeholder(&mut self, kind: &str, value: &str) -> String {
        let mut key = format!("{kind}:{value}");
        if kind != "USER" {
            key.make_ascii_lowercase();
        }
        let next = self.placeholders.len() + 1;
        self.placeholders
            .entry(key)
            .or_insert_with(|| format!("<{kind}_{next}>"))
            .clone()
    }
}

fn is_service_identity(value: &str) -> bool {
    let normalized: String = value
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "system"
            | "localsystem"
            | "root"
            | "daemon"
            | "unknown"
            | "nobody"
            | "networkservice"
            | "localservice"
            | "www-data"
    )
}

fn is_ipv6(value: &str) -> bool {
    (value.matches(':').count() >= 6 || value.contains("::"))
        && value.parse::<std::net::Ipv6Addr>().is_ok()
}

struct Entry {
    name: String,
    data: Vec<u8>,
    modified: Option<SystemTime>,
}

fn get_zip_time(time: Option<SystemTime>) -> zip::DateTime {
    let local: DateTime<Local> = time.unwrap_or_else(SystemTime::now).into();
    zip::DateTime::from_date_and_time(
        local.year().clamp(1980, 2107) as u16,
        local.month() as u8,
        local.day() as u8,
        local.hour() as u8,
        local.minute() as u8,
        local.second() as u8,
    )
    .unwrap_or_default()
}

/// The entries, then the files with their sizes, each deflated
fn build_zip(entries: &[Entry], files: &[(&Path, SystemTime, u64)]) -> Result<Vec<u8>, String> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let mut add = |name: &str, data: &[u8], modified| -> zip::result::ZipResult<()> {
        let options = SimpleFileOptions::default().last_modified_time(get_zip_time(modified));
        zip.start_file(name, options)?;
        zip.write_all(data)?;
        Ok(())
    };
    for entry in entries {
        add(&entry.name, &entry.data, entry.modified).map_err(|e| e.to_string())?;
    }
    for &(path, modified, size) in files {
        if !path.is_file() {
            return Err("Crash dump no longer exists".into());
        }
        let mut data = Vec::new();
        fs::File::open(path)
            .and_then(|file| file.take(size).read_to_end(&mut data))
            .map_err(|_| "Failed to read crash dump".to_owned())?;
        if data.len() as u64 != size {
            return Err("Failed to read crash dump".into());
        }
        add(&get_file_name(path), &data, Some(modified))
            .map_err(|_| "Failed writing ZIP entry".to_owned())?;
    }
    Ok(zip.finish().map_err(|e| e.to_string())?.into_inner())
}

fn reply_zip(zip: Vec<u8>, filename: &str, no_store: bool) -> Reply {
    let mut headers = vec![
        ("Content-Type", "application/zip".into()),
        (
            "Content-Disposition",
            format!("attachment; filename=\"{filename}\""),
        ),
    ];
    if no_store {
        headers.push(("Cache-Control", "no-store".into()));
    }
    headers.push(("X-Frame-Options", "DENY".into()));
    headers.push(("Content-Security-Policy", "frame-ancestors 'none';".into()));
    Reply {
        status: 200,
        headers,
        body: zip,
    }
}

fn get_file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn get_modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

pub fn export(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    if cfg!(windows) {
        export_support_logs()
    } else {
        export_session_logs()
    }
}

/// The newest of the retained session logs, sanitized
fn export_session_logs() -> Option<Reply> {
    let files = crate::api::get_log_files(true);
    let mut candidates: Vec<(PathBuf, SystemTime)> = files["recent"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|path| Some((PathBuf::from(path), get_modified(Path::new(path))?)))
        .collect();
    candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut sanitizer = Sanitizer::default();
    let mut entries = Vec::new();
    let mut bytes = 0;
    for (path, modified) in candidates {
        if entries.len() >= 32 || bytes >= READ_LIMIT {
            break;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_file() || metadata.len() > (READ_LIMIT - bytes) as u64 {
            continue;
        }
        let mut data = Vec::new();
        let Ok(file) = fs::File::open(&path) else {
            continue;
        };
        let _ = file.take(metadata.len()).read_to_end(&mut data);
        bytes += data.len();
        entries.push(Entry {
            name: get_file_name(&path),
            data: sanitizer.sanitize(&data),
            modified: Some(modified),
        });
    }
    if entries.is_empty() {
        return Some(reply_error(400, "No retained log files are available"));
    }
    Some(match build_zip(&entries, &[]) {
        Ok(zip) => reply_zip(zip, "vibeshine_logs.zip", true),
        Err(e) => reply_error(400, &e),
    })
}

const DUMP_TARGETS: [&str; 3] = [
    "sunshine.exe",
    "sunshine_display_helper.exe",
    "sunshine_wgc_capture.exe",
];
const MAX_DUMP_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_BUNDLE_SIZE: u64 = 30 << 20;

static SUPPORT_LOGS: Mutex<Option<(Instant, Arc<Vec<Entry>>)>> = Mutex::new(None);

fn get_folder(folders: &Value, key: &str) -> Option<PathBuf> {
    folders[key]
        .as_str()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// Newest first
fn list_files(dir: &Path, accept: impl Fn(&str) -> bool) -> Vec<(PathBuf, SystemTime)> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map_while(Result::ok)
        .filter(|entry| fs::metadata(entry.path()).is_ok_and(|m| m.is_file()))
        .filter(|entry| accept(&entry.file_name().to_string_lossy()))
        .filter_map(|entry| Some((entry.path(), get_modified(&entry.path())?)))
        .collect();
    files.sort_by_key(|file| std::cmp::Reverse(file.1));
    files
}

pub fn read_helper_log(source: &str) -> Vec<u8> {
    let base = if source == "wgc" {
        "sunshine_wgc_helper"
    } else {
        "sunshine_display_helper"
    };
    let folders = get_folders();
    let mut candidates = Vec::new();
    let mut add_root = |root: PathBuf, include_temp: bool| {
        let mut add = |dir: PathBuf| {
            candidates.extend(list_files(&dir.join("logs"), |name| {
                name.starts_with(&format!("{base}-"))
            }));
            let single = dir.join(format!("{base}.log"));
            if let Some(modified) = get_modified(&single).filter(|_| !single.is_dir()) {
                candidates.push((single, modified));
            }
        };
        add(root.join("Sunshine"));
        if include_temp {
            candidates.extend(list_files(&root.join("Temp/Sunshine/logs"), |name| {
                name.starts_with(&format!("{base}-"))
            }));
            let single = root.join("Temp").join(format!("{base}.log"));
            if let Some(modified) = get_modified(&single).filter(|_| !single.is_dir()) {
                candidates.push((single, modified));
            }
        }
    };
    for key in ["user_roaming", "user_local", "appdata", "local_appdata"] {
        if let Some(root) = get_folder(&folders, key) {
            add_root(root, true);
        }
    }
    if let Some(temp) = get_folder(&folders, "temp") {
        add_root(temp, false);
    }
    let newest =
        candidates.iter().fold(
            None::<&(PathBuf, SystemTime)>,
            |newest, candidate| match newest {
                Some(newest) if newest.1 >= candidate.1 => Some(newest),
                _ => Some(candidate),
            },
        );
    newest
        .and_then(|(path, _)| fs::read(path).ok())
        .unwrap_or_default()
}

/// Up to the shared read limit of the newest complete lines of each file, once per name
struct SupportLogs {
    remaining: usize,
    names: HashSet<String>,
    sanitizer: Sanitizer,
    entries: Vec<Entry>,
}

impl SupportLogs {
    fn add(&mut self, path: &Path, name: String) -> bool {
        if !fs::metadata(path).is_ok_and(|m| m.is_file()) {
            return false;
        }
        let modified = get_modified(path);
        let Ok(mut file) = fs::File::open(path) else {
            return false;
        };
        if self.names.contains(&name) {
            return true;
        }
        let Ok(end) = file.seek(SeekFrom::End(0)) else {
            return false;
        };
        let count = end.min(self.remaining as u64);
        let start = end - count;
        if file.seek(SeekFrom::Start(start)).is_err() {
            return false;
        }
        let mut data = Vec::new();
        let _ = (&mut file).take(count).read_to_end(&mut data);
        let read = data.len();
        let changed = file.seek(SeekFrom::End(0)).ok() != Some(end) || read as u64 != count;
        let truncated = (read as u64) < end;
        if start > 0 {
            let newline = data.iter().position(|&c| c == b'\n');
            data.drain(..newline.map_or(data.len(), |n| n + 1));
        }
        if (truncated || changed) && data.last().is_some_and(|&c| c != b'\n') {
            let newline = data.iter().rposition(|&c| c == b'\n');
            data.truncate(newline.map_or(0, |n| n + 1));
        }
        self.remaining -= read;
        let mut notice = String::new();
        if truncated {
            notice = format!(
                "[Log export truncated: read {read} of {end} snapshot bytes; only complete recent lines are retained.]\n"
            );
            if self.remaining == 0 {
                notice += "[The shared log export read limit was reached; later files may contain omission notices only.]\n";
            }
        }
        if changed {
            notice +=
                "[Log export: file changed while reading; this export may omit later writes.]\n";
        }
        let mut content = notice.into_bytes();
        content.extend_from_slice(&data);
        self.entries.push(Entry {
            data: self.sanitizer.sanitize(&content),
            name: name.clone(),
            modified,
        });
        self.names.insert(name);
        true
    }

    fn add_newest(&mut self, files: &[(PathBuf, SystemTime)], limit: usize, prefix: &str) {
        for (path, _) in files.iter().take(limit) {
            self.add(path, format!("{prefix}{}", get_file_name(path)));
        }
    }
}

fn collect_support_logs() -> Vec<Entry> {
    let mut logs = SupportLogs {
        remaining: READ_LIMIT,
        names: HashSet::new(),
        sanitizer: Sanitizer::default(),
        entries: Vec::new(),
    };
    let files = get_log_files(true);
    let mut collected = 0;
    if let Some(dir) = files["directory"].as_str() {
        for (path, _) in list_files(Path::new(dir), |_| true) {
            if collected >= 32 {
                break;
            }
            if logs.add(&path, get_file_name(&path)) {
                collected += 1;
            }
        }
    }
    if collected == 0
        && let Some(current) = files["current"].as_str().filter(|path| !path.is_empty())
    {
        logs.add(Path::new(current), get_file_name(Path::new(current)));
    }
    let folders = get_folders();
    let mut visited = HashSet::new();
    for key in ["user_roaming", "user_local", "appdata", "local_appdata"] {
        let Some(base) = get_folder(&folders, key).map(|root| root.join("Sunshine")) else {
            continue;
        };
        let canonical = fs::canonicalize(&base).unwrap_or_else(|_| base.clone());
        if !visited.insert(canonical.to_string_lossy().to_lowercase()) {
            continue;
        }
        for name in ["sunshine_display_helper.log", "sunshine_wgc_helper.log"] {
            logs.add(&base.join(name), name.into());
        }
        let mut by_prefix: BTreeMap<&str, Vec<(PathBuf, SystemTime)>> = BTreeMap::new();
        for file in list_files(&base.join("logs"), |_| true) {
            let name = get_file_name(&file.0);
            if let Some(prefix) = ["sunshine_display_helper-", "sunshine_wgc_helper-"]
                .into_iter()
                .find(|prefix| name.starts_with(prefix))
            {
                by_prefix.entry(prefix).or_default().push(file);
            }
        }
        for files in by_prefix.values() {
            logs.add_newest(files, 6, "");
        }
    }
    let appdata = String::from_utf8_lossy(unsafe { platform().appdata.as_bytes() }).into_owned();
    let installer = list_files(&Path::new(&appdata).join("logs/installer"), |name| {
        name.starts_with("vibeshine_") && name.ends_with(".log")
    });
    logs.add_newest(&installer, 12, "installer/");
    if let Some(temp) = get_folder(&folders, "temp") {
        for (prefix, limit) in [
            ("vibeshine_install_", 8),
            ("vibeshine_preinstall_remove_", 8),
            ("vibeshine_uninstall_", 4),
            ("vibeshine_uninstall_remove_", 4),
            ("vibeshine_cli", 4),
        ] {
            let files = list_files(&temp, |name| {
                name.starts_with(prefix) && name.ends_with(".log")
            });
            logs.add_newest(&files, limit, "installer/temp/");
        }
    }
    logs.entries
}

/// The support logs, reused for two minutes so a bundle's parts share them
fn collect_support_logs_cached() -> Arc<Vec<Entry>> {
    let mut cache = SUPPORT_LOGS.lock().unwrap();
    match &*cache {
        Some((at, entries)) if at.elapsed() < Duration::from_secs(120) => entries.clone(),
        _ => {
            let entries = Arc::new(collect_support_logs());
            *cache = Some((Instant::now(), entries.clone()));
            entries
        }
    }
}

/// The server's, helpers' and installer's logs, sanitized
fn export_support_logs() -> Option<Reply> {
    let entries = collect_support_logs();
    let zip = build_zip(&entries, &[]);
    let filename = Local::now()
        .format("vibeshine_logs-%Y%m%d-%H%M%S.zip")
        .to_string();
    Some(match zip {
        Ok(zip) => reply_zip(zip, &filename, false),
        Err(e) => reply_error(400, &e),
    })
}

struct Dump {
    process: &'static str,
    path: PathBuf,
    modified: SystemTime,
    size: u64,
}

fn has_dump_extension(path: &Path) -> bool {
    let extension = path.extension().map(|e| e.to_string_lossy().to_lowercase());
    matches!(extension.as_deref(), Some("dmp" | "mdmp" | "hdmp"))
}

/// The target a file like "sunshine.exe.1234.dmp" or "sunshine.exe(2).dmp" belongs to
fn match_dump_file(name: &str) -> Option<&'static str> {
    let name = name.to_lowercase();
    DUMP_TARGETS.into_iter().find(|target| {
        name.starts_with(&format!("{target}."))
            || name
                .strip_prefix(&format!("{target}("))
                .is_some_and(|rest| {
                    rest.find(')').is_some_and(|close| {
                        close > 0
                            && rest[..close].chars().all(|c| c.is_ascii_digit())
                            && rest[close + 1..].starts_with('.')
                    })
                })
    })
}

/// A process name or path, without a trailing "(n)", matched with or without ".exe"
fn match_process(value: &str) -> Option<&'static str> {
    let value = trim_quotes(value);
    let name = value
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut name = name.as_str();
    if let (Some(open), Some(close)) = (name.rfind('('), name.rfind(')'))
        && close > open + 1
        && close == name.len() - 1
        && name[open + 1..close].chars().all(|c| c.is_ascii_digit())
    {
        name = &name[..open];
    }
    if name.is_empty() {
        return None;
    }
    let stem = name.strip_suffix(".exe");
    DUMP_TARGETS.into_iter().find(|target| {
        name == *target
            || match stem {
                None => format!("{name}.exe") == *target,
                Some(stem) => !stem.is_empty() && Some(stem) == target.strip_suffix(".exe"),
            }
    })
}

fn trim_quotes(value: &str) -> &str {
    let value = value.trim_matches(|c: char| c.is_ascii_whitespace());
    value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value)
}

/// Report.wer, UTF-16 with a byte order mark or else as is
fn read_report(path: &Path) -> Option<String> {
    let raw = fs::read(path).ok()?;
    let units = |be: bool| {
        raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                if be {
                    u16::from_be_bytes([pair[0], pair[1]])
                } else {
                    u16::from_le_bytes([pair[0], pair[1]])
                }
            })
            .collect::<Vec<_>>()
    };
    let text = match raw.get(..2) {
        Some([0xFF, 0xFE]) => String::from_utf16_lossy(&units(false)),
        Some([0xFE, 0xFF]) => String::from_utf16_lossy(&units(true)),
        _ => return Some(String::from_utf8_lossy(&raw).into_owned()),
    };
    Some(text.trim_end_matches('\0').to_owned())
}

fn get_report_process(report: &str) -> Option<&'static str> {
    let (mut path, mut name) = (String::new(), String::new());
    for line in report.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match trim_quotes(key).to_ascii_lowercase().as_str() {
            "apppath" => path = trim_quotes(value).to_owned(),
            "appname" => name = trim_quotes(value).to_owned(),
            _ => {}
        }
    }
    if !path.is_empty() {
        match_process(&path)
    } else if !name.is_empty() {
        match_process(&name)
    } else {
        None
    }
}

fn list_dumps(dir: &Path) -> impl Iterator<Item = (PathBuf, SystemTime, u64)> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map_while(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_file()))
        .filter(|entry| has_dump_extension(&entry.path()))
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            Some((entry.path(), metadata.modified().ok()?, metadata.len()))
        })
}

/// The newest recent dump of each target, newest first
fn find_dumps() -> Vec<Dump> {
    let folders = get_folders();
    let add_unique = |roots: &mut Vec<PathBuf>, path: PathBuf| {
        let key = path.to_string_lossy().to_lowercase();
        if !roots
            .iter()
            .any(|root| root.to_string_lossy().to_lowercase() == key)
        {
            roots.push(path);
        }
    };
    let mut dump_roots = Vec::new();
    if let Some(system) = get_folder(&folders, "system") {
        add_unique(
            &mut dump_roots,
            system.join("config\\systemprofile\\AppData\\Local\\CrashDumps"),
        );
    }
    let locals: Vec<_> = ["user_local", "local_appdata"]
        .into_iter()
        .filter_map(|key| get_folder(&folders, key))
        .collect();
    for local in &locals {
        add_unique(&mut dump_roots, local.join("CrashDumps"));
    }
    let mut report_roots = Vec::new();
    for local in &locals {
        for queue in ["ReportQueue", "ReportArchive"] {
            add_unique(
                &mut report_roots,
                local.join("Microsoft\\Windows\\WER").join(queue),
            );
        }
    }
    let now = SystemTime::now();
    let mut best: HashMap<&str, Dump> = HashMap::new();
    let mut consider = |process: &'static str,
                        (path, modified, size): (PathBuf, SystemTime, u64)| {
        let recent = modified + MAX_DUMP_AGE >= now;
        let accepted = process != "sunshine.exe" || size >= 10 << 20;
        if recent
            && accepted
            && best
                .get(process)
                .is_none_or(|dump| modified > dump.modified)
        {
            best.insert(
                process,
                Dump {
                    process,
                    path,
                    modified,
                    size,
                },
            );
        }
    };
    for root in &dump_roots {
        for dump in list_dumps(root) {
            if let Some(process) = match_dump_file(&get_file_name(&dump.0)) {
                consider(process, dump);
            }
        }
    }
    for root in &report_roots {
        for report in fs::read_dir(root)
            .into_iter()
            .flatten()
            .map_while(Result::ok)
        {
            if !report.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Some(process) = read_report(&report.path().join("Report.wer"))
                .as_deref()
                .and_then(get_report_process)
            else {
                continue;
            };
            let newest = list_dumps(&report.path()).fold(
                None,
                |newest: Option<(PathBuf, SystemTime, u64)>, dump| match newest {
                    Some(newest) if newest.1 >= dump.1 => Some(newest),
                    _ => Some(dump),
                },
            );
            if let Some(dump) = newest {
                consider(process, dump);
            }
        }
    }
    let mut dumps: Vec<_> = best.into_values().collect();
    dumps.sort_by_key(|dump| std::cmp::Reverse(dump.modified));
    dumps
}

fn to_iso8601(time: SystemTime) -> String {
    DateTime::<Utc>::from(time)
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

fn get_dismissal() -> Option<Value> {
    let dismissal = auth::load_auth_state()?["root"]["crashdump_dismissal"].clone();
    (dismissal["filename"]
        .as_str()
        .is_some_and(|name| !name.is_empty()))
    .then_some(dismissal)
}

fn save_dismissal(filename: &str, captured_at: &str, dismissed_at: &str) -> bool {
    let dismissal = json!({
        "filename": filename,
        "captured_at": captured_at,
        "dismissed_at": dismissed_at,
    });
    auth::save_auth_state("crashdump_dismissal", dismissal)
}

pub fn get_crash_dump(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let dumps = find_dumps();
    let Some(dump) = dumps.first() else {
        return reply_json(json!({ "available": false, "dismissed": false }));
    };
    let captured_at = to_iso8601(dump.modified);
    let filename = get_file_name(&dump.path);
    let age = match SystemTime::now().duration_since(dump.modified) {
        Ok(age) => age.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    };
    let mut out = json!({
        "available": true,
        "process": dump.process,
        "path": dump.path.to_string_lossy(),
        "filename": filename,
        "size_bytes": dump.size,
        "captured_at": captured_at,
        "age_seconds": age,
        "age_hours": age / 3600,
        "dismissed": false,
    });
    if let Some(dismissal) = get_dismissal() {
        let matches = dismissal["filename"] == filename.as_str();
        out["dismissed"] = matches.into();
        let field = |key: &str| dismissal[key].as_str().unwrap_or_default().to_owned();
        if matches && !field("dismissed_at").is_empty() {
            out["dismissed_at"] = field("dismissed_at").into();
        }
        if matches && field("captured_at").is_empty() {
            save_dismissal(&filename, &captured_at, &field("dismissed_at"));
        }
    }
    reply_json(out)
}

pub fn dismiss_crash_dump(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    if info.body().is_empty() {
        return Some(reply_error(400, "Missing request body"));
    }
    let input = match parse_body(info) {
        Ok(input) => input,
        Err(reply) => return Some(reply),
    };
    let fields = get_str(&input, "filename")
        .and_then(|filename| Ok((filename, get_str(&input, "captured_at")?)));
    let (filename, captured_at) = match fields {
        Ok(fields) => fields,
        Err(e) => return Some(reply_error(400, &e)),
    };
    if filename.is_empty() {
        return Some(reply_error(400, "Missing filename"));
    }
    let dumps = find_dumps();
    let Some(dump) = dumps.first() else {
        return Some(reply_error(
            400,
            "No recent crash dumps found (within last 7 days)",
        ));
    };
    if filename != get_file_name(&dump.path) {
        return Some(reply_error(400, "Crash dump metadata mismatch"));
    }
    let captured_at = if captured_at.is_empty() {
        to_iso8601(dump.modified)
    } else {
        captured_at.to_owned()
    };
    let dismissed_at = to_iso8601(SystemTime::now());
    if !save_dismissal(filename, &captured_at, &dismissed_at) {
        return Some(reply_error(400, "Failed to persist crash dismissal"));
    }
    reply_json(json!({ "status": true, "dismissed_at": dismissed_at }))
}

fn estimate_entry(name: &str, size: u64) -> u64 {
    30 + 46 + name.len() as u64 * 2 + size
}

/// File name, whether it has the logs, dumps and estimated size of each part
fn plan_bundle<'a>(logs: &[Entry], dumps: &'a [Dump]) -> Vec<(String, bool, Vec<&'a Dump>, u64)> {
    let logs_size: u64 = 22
        + logs
            .iter()
            .map(|entry| estimate_entry(&entry.name, entry.data.len() as u64))
            .sum::<u64>();
    let base = Local::now()
        .format("sunshine_crashbundle-%Y%m%d-%H%M%S")
        .to_string();
    let mut parts = vec![(String::new(), true, Vec::new(), logs_size)];
    for dump in dumps {
        let size = estimate_entry(&get_file_name(&dump.path), dump.size);
        let part = parts.last().unwrap();
        let has_payload = if part.1 {
            !logs.is_empty()
        } else {
            !part.2.is_empty()
        };
        if part.3 + size > MAX_BUNDLE_SIZE && has_payload {
            parts.push((String::new(), false, Vec::new(), 22));
        }
        let part = parts.last_mut().unwrap();
        part.2.push(dump);
        part.3 += size;
    }
    let count = parts.len();
    for (index, part) in parts.iter_mut().enumerate() {
        part.0 = if count <= 1 {
            format!("{base}.zip")
        } else {
            format!("{base}-part{}.zip", index + 1)
        };
    }
    parts
}

pub fn get_crash_bundle_manifest(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let dumps = find_dumps();
    if dumps.is_empty() {
        return Some(reply_error(
            400,
            "No recent crash dumps found (within last 7 days)",
        ));
    }
    let logs = collect_support_logs_cached();
    let parts: Vec<_> = plan_bundle(&logs, &dumps)
        .into_iter()
        .enumerate()
        .map(|(index, (filename, _, _, size))| {
            json!({ "index": index + 1, "filename": filename, "estimated_size_bytes": size })
        })
        .collect();
    reply_json(json!({ "parts": parts }))
}

pub fn export_crash_bundle(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let index = match info.get_query("part") {
        None => 1,
        Some(part) => match crate::apps::parse_int_prefix(&String::from_utf8_lossy(part)) {
            Some(index) if index > 0 => index as usize,
            _ => return Some(reply_error(400, "Invalid crash bundle part index")),
        },
    };
    let dumps = find_dumps();
    if dumps.is_empty() {
        return Some(reply_error(
            400,
            "No recent crash dumps found (within last 7 days)",
        ));
    }
    let logs = collect_support_logs_cached();
    let plan = plan_bundle(&logs, &dumps);
    let Some((filename, include_logs, files, _)) = plan.get(index - 1) else {
        return Some(reply_error(400, "Invalid crash bundle part index"));
    };
    let entries = if *include_logs { &logs[..] } else { &[] };
    let files: Vec<_> = files
        .iter()
        .map(|dump| (dump.path.as_path(), dump.modified, dump.size))
        .collect();
    Some(match build_zip(entries, &files) {
        Ok(zip) => reply_zip(zip, filename, false),
        Err(e) => reply_error(400, &e),
    })
}
