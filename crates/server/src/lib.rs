use std::any::Any;
use std::ffi::{CStr, c_char, c_int};
use std::panic;

use log::{Level, LevelFilter, Log, Metadata, Record, error};

#[cfg_attr(windows, path = "discovery/windows.rs")]
#[cfg_attr(target_os = "macos", path = "discovery/macos.rs")]
#[cfg_attr(not(any(windows, target_os = "macos")), path = "discovery/avahi.rs")]
mod discovery;
mod port_mapping;

const SERVICE_TYPE: &str = "_nvstream._tcp";

type WriteLog = unsafe extern "C" fn(severity: c_int, message: *const c_char, length: usize);

struct Logger(WriteLog);

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= Level::Warn || metadata.target().starts_with("sloplight_server")
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let severity = match record.level() {
            Level::Trace => 0,
            Level::Debug => 1,
            Level::Info => 2,
            Level::Warn => 3,
            Level::Error => 4,
        };
        let message = record.args().to_string();
        unsafe { (self.0)(severity, message.as_ptr().cast(), message.len()) };
    }

    fn flush(&self) {}
}

pub struct Service(#[allow(dead_code)] Box<dyn Any>);

fn into_handle(service: impl Any) -> *mut Service {
    Box::into_raw(Box::new(Service(Box::new(service))))
}

#[unsafe(no_mangle)]
extern "C" fn rust_set_logger(write: WriteLog) {
    if log::set_boxed_logger(Box::new(Logger(write))).is_ok() {
        log::set_max_level(LevelFilter::Trace);
        panic::set_hook(Box::new(|info| error!("{info}")));
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_publish_service(
    name: *const c_char,
    host_name: *const c_char,
    port: u16,
) -> *mut Service {
    let [name, host_name] =
        [name, host_name].map(|s| unsafe { CStr::from_ptr(s) }.to_string_lossy());
    into_handle(discovery::publish(&name, &host_name, port))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_map_ports(
    mappings: *const port_mapping::RawMapping,
    count: usize,
    open_ipv6: bool,
) -> *mut Service {
    let mappings = unsafe { std::slice::from_raw_parts(mappings, count) };
    into_handle(port_mapping::PortMapper::start(
        mappings.iter().map(Into::into).collect(),
        open_ipv6,
    ))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stop_service(service: *mut Service) {
    drop(unsafe { Box::from_raw(service) });
}
