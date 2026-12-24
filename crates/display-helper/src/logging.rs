//! The server's session log, written before each call returns

use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, Ordering};

use log::{Level, LevelFilter, Log, Metadata, Record};
use server_log::SessionFile;

static MIN_LEVEL: AtomicI32 = AtomicI32::new(2);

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
        let source = if record.target().starts_with("display::") {
            "display_device: "
        } else {
            ""
        };
        let line = server_log::format_line(level, format!("{source}{}", record.args()).as_bytes());
        let _ = std::io::stdout().write_all(&line);
        let _ = self.0.lock().unwrap().write_all(&line);
    }

    fn flush(&self) {
        let _ = self.0.lock().unwrap().flush();
    }
}

/// Logs to stdout and a new session file next to `log_file`
pub fn init(min_level: i32, log_file: &Path) {
    MIN_LEVEL.store(min_level, Ordering::Relaxed);
    let session = SessionFile::create(log_file);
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
