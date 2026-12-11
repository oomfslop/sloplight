use std::cell::Cell;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

#[cfg(not(all(unix, target_arch = "x86_64")))]
use ffmpeg_sys_next::va_list as VaList;
use ffmpeg_sys_next::{av_log_format_line, av_log_get_level, av_log_set_callback};
use sdl3_sys::everything::*;

macro_rules! info {
    ($($arg:tt)*) => { $crate::log::log_message(sdl3_sys::everything::SDL_LOG_PRIORITY_INFO, &format!($($arg)*)) };
}

macro_rules! warn {
    ($($arg:tt)*) => { $crate::log::log_message(sdl3_sys::everything::SDL_LOG_PRIORITY_WARN, &format!($($arg)*)) };
}

macro_rules! error {
    ($($arg:tt)*) => { $crate::log::log_message(sdl3_sys::everything::SDL_LOG_PRIORITY_ERROR, &format!($($arg)*)) };
}

struct Sink {
    out: Box<dyn Write + Send>,
    budget: Option<usize>,
}

static SINK: OnceLock<Mutex<Sink>> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();

pub fn init() {
    START.get_or_init(Instant::now);
    let sink = match open_log_file() {
        Some((file, path)) => {
            eprintln!("Redirecting log output to {path}");
            Sink { out: Box::new(file), budget: Some(10 * 1024 * 1024) }
        }
        None => Sink { out: Box::new(std::io::stderr()), budget: None },
    };
    let _ = SINK.set(Mutex::new(sink));
    let _ = ::log::set_logger(&LogBridge);
    ::log::set_max_level(::log::LevelFilter::Debug);
    unsafe {
        SDL_SetLogOutputFunction(Some(write_sdl_message), std::ptr::null_mut());
        av_log_set_callback(Some(write_ffmpeg_message));
    }
}

struct LogBridge;

impl ::log::Log for LogBridge {
    fn enabled(&self, metadata: &::log::Metadata) -> bool {
        metadata.level() <= ::log::Level::Info || (metadata.level() == ::log::Level::Debug && metadata.target().starts_with("gamestream"))
    }

    fn log(&self, record: &::log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let priority = match record.level() {
            ::log::Level::Error => SDL_LOG_PRIORITY_ERROR,
            ::log::Level::Warn => SDL_LOG_PRIORITY_WARN,
            _ => SDL_LOG_PRIORITY_INFO,
        };
        log_message(priority, &record.args().to_string());
    }

    fn flush(&self) {}
}

fn open_log_file() -> Option<(std::fs::File, String)> {
    if !cfg!(any(target_os = "macos", windows)) || cfg!(debug_assertions) {
        return None;
    }
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let dir = get_log_dir();
    let path = dir.join(format!("Moonlight-{secs}.log"));
    let mut options = std::fs::OpenOptions::new();
    // /tmp is shared with other users: never open what someone else planted there
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(&path).ok()?;
    prune_old_logs(&dir);
    Some((file, path.display().to_string()))
}

pub fn get_log_dir() -> PathBuf {
    // On macOS, $TMPDIR is some random folder under /var/folders/ that nobody can easily find
    if cfg!(windows) { std::env::temp_dir() } else { "/tmp".into() }
}

fn prune_old_logs(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut logs: Vec<_> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with("Moonlight-") && n.ends_with(".log")))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    logs.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, path) in logs.into_iter().skip(10) {
        let _ = std::fs::remove_file(path);
    }
}

fn get_timestamp() -> String {
    let secs = START.get().map(|s| s.elapsed().as_secs()).unwrap_or(0);
    format!("{:02}:{:02}:{:02}", secs / 3600 % 24, secs / 60 % 60, secs % 60)
}

// Strip session encryption keys, IVs, and client certificate from the logs
fn redact_secrets(text: &str) -> String {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let is_number = |c: char| c.is_ascii_digit() || c == '-';
    let secrets: [(&str, &dyn Fn(char) -> bool); 3] = [("&rikey=", &is_word), ("&rikeyid=", &is_number), ("&clientcert=", &is_word)];
    let mut redacted = String::with_capacity(text.len());
    let mut rest = text;
    'scan: while let Some(c) = rest.chars().next() {
        for (key, is_value) in secrets {
            if let Some(value) = rest.strip_prefix(key) {
                let len = value.find(|c| !is_value(c)).unwrap_or(value.len());
                if len > 0 {
                    redacted.push_str(key);
                    redacted.push_str("REDACTED");
                    rest = &value[len..];
                    continue 'scan;
                }
            }
        }
        redacted.push(c);
        rest = &rest[c.len_utf8()..];
    }
    redacted
}

fn write_line(text: &str) {
    let text = &redact_secrets(text);
    let Some(sink) = SINK.get() else {
        eprint!("{text}");
        return;
    };
    let mut sink = sink.lock().unwrap_or_else(|e| e.into_inner());
    let text = match sink.budget {
        Some(0) => return,
        Some(left) if left <= text.len() => {
            sink.budget = Some(0);
            "Log size limit reached!\n"
        }
        Some(left) => {
            sink.budget = Some(left - text.len());
            text
        }
        None => text,
    };
    let _ = sink.out.write_all(text.as_bytes());
    let _ = sink.out.flush();
}

pub fn log_message(priority: SDL_LogPriority, text: &str) {
    let text = CString::new(text.replace('\0', " ")).unwrap_or_default();
    unsafe { SDL_LogMessage(SDL_LOG_CATEGORY_APPLICATION.0, priority, c"%s".as_ptr(), text.as_ptr()) };
}

unsafe extern "C" fn write_sdl_message(_: *mut c_void, category: c_int, priority: SDL_LogPriority, message: *const c_char) {
    let priority = match priority {
        SDL_LOG_PRIORITY_TRACE | SDL_LOG_PRIORITY_VERBOSE => "Verbose",
        SDL_LOG_PRIORITY_DEBUG => "Debug",
        SDL_LOG_PRIORITY_INFO => "Info",
        SDL_LOG_PRIORITY_WARN => "Warn",
        SDL_LOG_PRIORITY_ERROR => "Error",
        SDL_LOG_PRIORITY_CRITICAL => "Critical",
        _ => "Unknown",
    };
    let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    write_line(&format!("{} - SDL {priority} ({category}): {message}\n", get_timestamp()));
}

/// va_list is an array in this ABI, which C passes as a pointer
#[cfg(all(unix, target_arch = "x86_64"))]
type VaList = *mut ffmpeg_sys_next::__va_list_tag;

unsafe extern "C" fn write_ffmpeg_message(ptr: *mut c_void, level: c_int, fmt: *const c_char, args: VaList) {
    thread_local!(static PRINT_PREFIX: Cell<c_int> = const { Cell::new(1) });
    if level & 0xFF > unsafe { av_log_get_level() } {
        return;
    }
    let mut line = [0 as c_char; 1024];
    let mut print_prefix = PRINT_PREFIX.get();
    // av_log_format_line() tells whether the *next* line needs the prefix
    let prefix_this_line = print_prefix != 0;
    unsafe { av_log_format_line(ptr, level, fmt, args, line.as_mut_ptr(), line.len() as c_int, &mut print_prefix) };
    PRINT_PREFIX.set(print_prefix);
    let text = unsafe { CStr::from_ptr(line.as_ptr()) }.to_string_lossy();
    if prefix_this_line {
        write_line(&format!("{} - FFmpeg: {text}", get_timestamp()));
    } else {
        write_line(&text);
    }
}
