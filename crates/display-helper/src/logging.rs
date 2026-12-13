//! The server's session log format: logs/<name>-YYYYMMDD-HHMMSS-mmm.log, 2 MiB rollovers, 30
//! sessions kept

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, Ordering};

use chrono::Local;
use log::{Level, LevelFilter, Log, Metadata, Record};

const MAX_SESSIONS: usize = 30;
const ROLLOVER_BYTES: usize = 2 << 20;
const MAX_ROLLOVERS: usize = 4;

static MIN_LEVEL: AtomicI32 = AtomicI32::new(2);

struct SessionFile {
    root: PathBuf,
    label: String,
    file: Option<File>,
    written: usize,
    rollovers: Vec<PathBuf>,
    counter: u64,
}

impl SessionFile {
    fn path(&self) -> PathBuf {
        self.root.join(format!("{}.log", self.label))
    }

    fn open(&mut self) {
        self.file = File::create(self.path()).ok();
        if let Some(file) = &mut self.file {
            let _ = file.write_all(&[0xef, 0xbb, 0xbf]);
        }
        self.written = 0;
    }

    fn rotate(&mut self) {
        self.file = None;
        self.counter += 1;
        let rollover = self
            .root
            .join(format!("{}.log.{}", self.label, self.counter));
        let _ = fs::remove_file(&rollover);
        if fs::rename(self.path(), &rollover).is_err() {
            let _ = fs::copy(self.path(), &rollover);
            let _ = fs::remove_file(self.path());
        }
        self.rollovers.push(rollover);
        if self.rollovers.len() > MAX_ROLLOVERS {
            let _ = fs::remove_file(self.rollovers.remove(0));
        }
        self.open();
    }

    fn write(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            if self.file.is_none() {
                self.open();
                if self.file.is_none() {
                    return;
                }
            }
            if self.written >= ROLLOVER_BYTES {
                self.rotate();
                continue;
            }
            let chunk = bytes.len().min(ROLLOVER_BYTES - self.written);
            if self
                .file
                .as_mut()
                .unwrap()
                .write_all(&bytes[..chunk])
                .is_err()
            {
                return;
            }
            self.written += chunk;
            bytes = &bytes[chunk..];
        }
    }
}

struct Logger(Mutex<SessionFile>);

fn severity(record: &Record) -> i32 {
    // libdisplaydevice's verbose messages were logged as debug
    let display = record.target().starts_with("display::");
    match record.level() {
        Level::Trace if !display => 0,
        Level::Trace | Level::Debug => 1,
        Level::Info => 2,
        Level::Warn => 3,
        Level::Error => 4,
    }
}

impl Log for Logger {
    fn enabled(&self, _: &Metadata) -> bool {
        true
    }

    fn log(&self, record: &Record) {
        let level = severity(record);
        if level < MIN_LEVEL.load(Ordering::Relaxed) {
            return;
        }
        let prefix = [
            "Verbose: ",
            "Debug: ",
            "Info: ",
            "Warning: ",
            "Error: ",
            "Fatal: ",
        ][level as usize];
        let source = if record.target().starts_with("display::") {
            "display_device: "
        } else {
            ""
        };
        let line = format!(
            "[{}]: {prefix}{source}{}\n",
            Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            record.args()
        );
        let _ = std::io::stdout().write_all(line.as_bytes());
        self.0.lock().unwrap().write(line.as_bytes());
    }

    fn flush(&self) {
        if let Some(file) = &mut self.0.lock().unwrap().file {
            let _ = file.flush();
        }
    }
}

fn resolve_root(configured: &Path) -> PathBuf {
    let base = || {
        std::env::current_dir()
            .or_else(|_| Ok::<_, ()>(std::env::temp_dir()))
            .unwrap_or_default()
    };
    if configured.as_os_str().is_empty() {
        return base().join("logs");
    }
    if configured.is_dir() {
        return configured.to_owned();
    }
    if configured.extension().is_some() {
        let parent = configured
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(base, Path::to_owned);
        return parent.join("logs");
    }
    configured.to_owned()
}

fn purge_old_sessions(root: &Path, base: &str) {
    let prefix = format!("{base}-");
    let mut sessions: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(at) = name
            .find(".log")
            .filter(|&at| name.starts_with(&prefix) && at > prefix.len())
        else {
            continue;
        };
        sessions
            .entry(name[..at].to_owned())
            .or_default()
            .push(entry.path());
    }
    while sessions.len() >= MAX_SESSIONS {
        let (_, paths) = sessions.pop_first().unwrap();
        paths.iter().for_each(|path| {
            let _ = fs::remove_file(path);
        });
    }
}

/// Logs to stdout and a new session file next to `log_file`
pub fn init(min_level: i32, log_file: &Path) {
    MIN_LEVEL.store(min_level, Ordering::Relaxed);
    let root = resolve_root(log_file);
    let base = log_file
        .file_stem()
        .filter(|_| log_file.extension().is_some())
        .or_else(|| log_file.file_name())
        .map_or_else(
            || "vibeshine".to_owned(),
            |s| s.to_string_lossy().into_owned(),
        );
    let _ = fs::create_dir_all(&root);
    purge_old_sessions(&root, &base);
    let mut session = SessionFile {
        root,
        label: format!("{base}-{}", Local::now().format("%Y%m%d-%H%M%S-%3f")),
        file: None,
        written: 0,
        rollovers: Vec::new(),
        counter: 0,
    };
    session.open();
    if log::set_boxed_logger(Box::new(Logger(Mutex::new(session)))).is_ok() {
        log::set_max_level(LevelFilter::Trace);
    }
}

pub fn set_min_level(level: i32) {
    MIN_LEVEL.store(level, Ordering::Relaxed);
}

pub fn flush() {
    log::logger().flush();
}
