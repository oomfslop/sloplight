//! The log of the server and its Windows helpers: stdout and a session file, written by a thread
//! so that logging never waits for the disk

mod file;

use std::ffi::{CStr, c_char, c_int};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::{slice, thread};

use chrono::Local;
use log::LevelFilter;

pub use file::SessionFile;

enum Message {
    Record { severity: i32, text: Vec<u8> },
    Flush(SyncSender<()>),
}

struct Log {
    queue: Sender<Message>,
    root: PathBuf,
    base: String,
    current: PathBuf,
}

static LOG: Mutex<Option<Log>> = Mutex::new(None);
static MIN_SEVERITY: AtomicI32 = AtomicI32::new(0);

fn lock_log() -> MutexGuard<'static, Option<Log>> {
    LOG.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn format_line(severity: i32, text: &[u8]) -> Vec<u8> {
    let prefix = match severity {
        0 => "Verbose",
        1 => "Debug",
        2 => "Info",
        3 => "Warning",
        4 => "Error",
        5 => "Fatal",
        _ => "Log",
    };
    let time = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    let mut line = format!("[{time}]: {prefix}: ").into_bytes();
    line.extend_from_slice(text);
    if !line.ends_with(b"\n") {
        line.push(b'\n');
    }
    line
}

/// Windows consoles reject text that isn't UTF-8
fn print_line(line: &[u8]) {
    let _ = std::io::stdout().write_all(String::from_utf8_lossy(line).as_bytes());
}

fn write_records(records: &Receiver<Message>, mut file: SessionFile) {
    for message in records {
        match message {
            Message::Record { severity, text } => {
                let line = format_line(severity, &text);
                print_line(&line);
                let _ = file.write_all(&line);
            }
            Message::Flush(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// Logs to stdout and a new session file next to `log_file`. Until then, and after `stop`, to
/// stdout only.
pub fn init(min_severity: i32, log_file: &Path) {
    set_min_severity(min_severity);
    let file = SessionFile::create(log_file);
    let (queue, records) = channel();
    let log = Log {
        queue,
        root: file.root().to_owned(),
        base: file.base().to_owned(),
        current: file.path().to_owned(),
    };
    match thread::Builder::new()
        .name("log".into())
        .spawn(move || write_records(&records, file))
    {
        Ok(_) => *lock_log() = Some(log),
        Err(e) => write(4, format!("Couldn't start the log thread: {e}").into()),
    }
}

/// Writes out what was logged and closes the file
pub fn stop() {
    flush();
    lock_log().take();
}

pub fn flush() {
    let (done, written) = sync_channel(1);
    let sent = lock_log()
        .as_ref()
        .is_some_and(|log| log.queue.send(Message::Flush(done)).is_ok());
    if sent {
        let _ = written.recv();
    }
}

pub fn set_min_severity(min_severity: i32) {
    MIN_SEVERITY.store(min_severity, Ordering::Relaxed);
    log::set_max_level(match min_severity {
        ..=0 => LevelFilter::Trace,
        1 => LevelFilter::Debug,
        2 => LevelFilter::Info,
        3 => LevelFilter::Warn,
        4 | 5 => LevelFilter::Error,
        _ => LevelFilter::Off,
    });
}

pub fn is_enabled(severity: i32) -> bool {
    severity >= MIN_SEVERITY.load(Ordering::Relaxed)
}

/// Severities are 0 verbose, 1 debug, 2 info, 3 warning, 4 error and 5 fatal
pub fn write(severity: i32, text: Vec<u8>) {
    if !is_enabled(severity) {
        return;
    }
    let log = lock_log();
    if let Some(log) = &*log {
        let _ = log.queue.send(Message::Record { severity, text });
    } else {
        drop(log);
        print_line(&format_line(severity, &text));
    }
}

pub fn get_current_file() -> PathBuf {
    lock_log()
        .as_ref()
        .map(|log| log.current.clone())
        .unwrap_or_default()
}

pub fn get_directory() -> Option<PathBuf> {
    lock_log().as_ref().map(|log| log.root.clone())
}

/// The files of the kept sessions, oldest first
pub fn list_session_files() -> Vec<PathBuf> {
    let Some((root, base)) = lock_log()
        .as_ref()
        .map(|log| (log.root.clone(), log.base.clone()))
    else {
        return Vec::new();
    };
    file::list_files(&root, &base)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_log_init(min_severity: c_int, log_file: *const c_char) {
    let log_file = unsafe { CStr::from_ptr(log_file) }.to_string_lossy();
    init(min_severity, Path::new(&*log_file));
}

#[unsafe(no_mangle)]
extern "C" fn rust_log_stop() {
    stop();
}

#[unsafe(no_mangle)]
extern "C" fn rust_log_flush() {
    flush();
}

#[unsafe(no_mangle)]
extern "C" fn rust_set_log_level(min_severity: c_int) {
    set_min_severity(min_severity);
}

#[unsafe(no_mangle)]
extern "C" fn rust_log_is_enabled(severity: c_int) -> bool {
    is_enabled(severity)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_log_write(severity: c_int, text: *const u8, length: usize) {
    let text = if length == 0 {
        Vec::new()
    } else {
        unsafe { slice::from_raw_parts(text, length) }.to_vec()
    };
    write(severity, text);
}
