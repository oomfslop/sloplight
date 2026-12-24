//! FFmpeg's log lines in ours

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::atomic::AtomicI32;

use log::{debug, error, info, trace, warn};

/// A va_list is a pointer or passed as one by the C ABIs of every platform we build for
type Arguments = *mut c_void;
type Callback = unsafe extern "C" fn(*mut c_void, c_int, *const c_char, Arguments);

unsafe extern "C" {
    fn av_log_set_level(level: c_int);
    fn av_log_set_callback(callback: Option<Callback>);
    fn av_log_format_line(
        context: *mut c_void,
        level: c_int,
        format: *const c_char,
        arguments: Arguments,
        line: *mut c_char,
        size: c_int,
        prints_prefix: *mut c_int,
    );
}

const QUIET: c_int = -8;
const ERROR: c_int = 16;
const WARNING: c_int = 24;
const INFO: c_int = 32;
const VERBOSE: c_int = 40;
const DEBUG: c_int = 48;

unsafe extern "C" fn write(
    context: *mut c_void,
    level: c_int,
    format: *const c_char,
    arguments: Arguments,
) {
    static PRINTS_PREFIX: AtomicI32 = AtomicI32::new(1);
    let mut line = [0; 1024];
    let line = unsafe {
        av_log_format_line(
            context,
            level,
            format,
            arguments,
            line.as_mut_ptr(),
            line.len() as c_int,
            PRINTS_PREFIX.as_ptr(),
        );
        CStr::from_ptr(line.as_ptr())
    }
    .to_string_lossy();
    // FFmpeg's fatal errors include expected ones, like an unsupported codec
    if level <= ERROR {
        error!("{line}");
    } else if level <= WARNING {
        warn!("{line}");
    } else if level <= INFO {
        info!("{line}");
    } else if level <= VERBOSE {
        debug!("{line}");
    } else {
        trace!("{line}");
    }
}

pub fn init(min_log_level: i32) {
    unsafe {
        av_log_set_level(if min_log_level >= 1 { QUIET } else { DEBUG });
        av_log_set_callback(Some(write));
    }
}
