use std::any::Any;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::{panic, ptr, slice};

use log::{Level, LevelFilter, Log, Metadata, Record, error};

#[cfg_attr(windows, path = "discovery/windows.rs")]
#[cfg_attr(target_os = "macos", path = "discovery/macos.rs")]
#[cfg_attr(not(any(windows, target_os = "macos")), path = "discovery/avahi.rs")]
mod discovery;
mod pairing;
mod port_mapping;

const SERVICE_TYPE: &str = "_nvstream._tcp";

type WriteLog = unsafe extern "C" fn(severity: c_int, message: *const c_char, length: usize);

type WriteBytes = unsafe extern "C" fn(context: *mut c_void, data: *const u8, length: usize);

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
    into_handle(discovery::publish(&to_str(name), &to_str(host_name), port))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_map_ports(
    mappings: *const port_mapping::RawMapping,
    count: usize,
    open_ipv6: bool,
) -> *mut Service {
    let mappings = unsafe { slice::from_raw_parts(mappings, count) };
    into_handle(port_mapping::PortMapper::start(
        mappings.iter().map(Into::into).collect(),
        open_ipv6,
    ))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stop_service(service: *mut Service) {
    drop(unsafe { Box::from_raw(service) });
}

fn to_str<'a>(s: *const c_char) -> std::borrow::Cow<'a, str> {
    unsafe { CStr::from_ptr(s) }.to_string_lossy()
}

fn report(
    result: Result<Vec<u8>, &'static CStr>,
    context: *mut c_void,
    write: WriteBytes,
) -> *const c_char {
    match result {
        Ok(bytes) => {
            unsafe { write(context, bytes.as_ptr(), bytes.len()) };
            ptr::null()
        }
        Err(error) => error.as_ptr(),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_create_credentials(
    common_name: *const c_char,
    certificate: *mut c_void,
    key: *mut c_void,
    write: WriteBytes,
) -> bool {
    match gamestream::identity::create_self_signed_certificate(&to_str(common_name)) {
        Ok((cert_pem, key_pem)) => {
            unsafe {
                write(certificate, cert_pem.as_ptr(), cert_pem.len());
                write(key, key_pem.as_ptr(), key_pem.len());
            }
            true
        }
        Err(e) => {
            error!("Couldn't create credentials: {e:#}");
            false
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_pairing_new(
    salt: *const [u8; 16],
    pin: *const c_char,
) -> *mut pairing::Pairing {
    Box::into_raw(Box::new(pairing::Pairing::new(
        unsafe { &*salt },
        &to_str(pin),
    )))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_pairing_free(pairing: *mut pairing::Pairing) {
    drop(unsafe { Box::from_raw(pairing) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_pairing_answer_client_challenge(
    pairing: *mut pairing::Pairing,
    challenge: *const u8,
    length: usize,
    server_cert_pem: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) -> *const c_char {
    let pairing = unsafe { &mut *pairing };
    let challenge = unsafe { slice::from_raw_parts(challenge, length) };
    report(
        pairing.answer_client_challenge(challenge, &to_str(server_cert_pem)),
        context,
        write,
    )
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_pairing_answer_server_challenge_response(
    pairing: *mut pairing::Pairing,
    response: *const u8,
    length: usize,
    server_key_pem: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) -> *const c_char {
    let pairing = unsafe { &mut *pairing };
    let response = unsafe { slice::from_raw_parts(response, length) };
    report(
        pairing.answer_server_challenge_response(response, &to_str(server_key_pem)),
        context,
        write,
    )
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_pairing_check_client_pairing_secret(
    pairing: *mut pairing::Pairing,
    secret: *const u8,
    length: usize,
    client_cert_pem: *const c_char,
    paired: *mut bool,
) -> *const c_char {
    let pairing = unsafe { &mut *pairing };
    let secret = unsafe { slice::from_raw_parts(secret, length) };
    match pairing.check_client_pairing_secret(secret, &to_str(client_cert_pem)) {
        Ok(result) => {
            unsafe { *paired = result };
            ptr::null()
        }
        Err(error) => error.as_ptr(),
    }
}
