use std::ffi::{CStr, c_char, c_int, c_void};
use std::net::IpAddr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{io, iter, ptr};

use log::{error, info, warn};
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};

use crate::{WriteBytes, providers, to_str};

pub mod audio;
mod capture;
mod focus;
mod input;

static SCREEN_CAPTURE_ALLOWED: AtomicBool = AtomicBool::new(false);

#[unsafe(no_mangle)]
extern "C" fn rust_macos_init() -> bool {
    if !CGPreflightScreenCaptureAccess() {
        error!("No screen capture permission!");
        error!("Please activate it in 'System Preferences' -> 'Privacy' -> 'Screen Recording'");
        CGRequestScreenCaptureAccess();
        return false;
    }
    SCREEN_CAPTURE_ALLOWED.store(true, Ordering::Relaxed);
    true
}

/// Whether the permission was there at startup
#[unsafe(no_mangle)]
extern "C" fn rust_macos_is_screen_capture_allowed() -> bool {
    SCREEN_CAPTURE_ALLOWED.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_get_appdata(context: *mut c_void, write: WriteBytes) {
    let path = std::env::home_dir()
        .unwrap_or_default()
        .join(".config/vibeshine");
    let path = path.as_os_str().as_bytes();
    unsafe { write(context, path.as_ptr(), path.len()) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_get_host_name(context: *mut c_void, write: WriteBytes) {
    let mut buffer = [0u8; 256];
    let failed = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len() - 1) } != 0;
    if failed {
        error!("Failed to get hostname: {}", io::Error::last_os_error());
    }
    let name = CStr::from_bytes_until_nul(&buffer).unwrap_or_default();
    let name = if failed || name.is_empty() {
        b"Vibeshine"
    } else {
        name.to_bytes()
    };
    unsafe { write(context, name.as_ptr(), name.len()) };
}

/// The MAC address of the interface with this address
fn find_mac_address(address: IpAddr) -> Option<String> {
    let mut first = ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut first) } != 0 {
        return None;
    }
    let entries: Vec<&libc::ifaddrs> =
        iter::successors(unsafe { first.as_ref() }, |entry| unsafe {
            entry.ifa_next.as_ref()
        })
        .filter(|entry| !entry.ifa_addr.is_null())
        .collect();
    let get_name = |entry: &libc::ifaddrs| unsafe { CStr::from_ptr(entry.ifa_name) };
    let get_family = |entry: &libc::ifaddrs| c_int::from(unsafe { (*entry.ifa_addr).sa_family });
    let mac = entries
        .iter()
        .find(|entry| match get_family(entry) {
            libc::AF_INET => {
                let socket = unsafe { *entry.ifa_addr.cast::<libc::sockaddr_in>() };
                address == IpAddr::from(socket.sin_addr.s_addr.to_ne_bytes())
            }
            libc::AF_INET6 => {
                let socket = unsafe { *entry.ifa_addr.cast::<libc::sockaddr_in6>() };
                address == IpAddr::from(socket.sin6_addr.s6_addr)
            }
            _ => false,
        })
        .and_then(|found| {
            entries.iter().find(|entry| {
                get_family(entry) == libc::AF_LINK && get_name(entry) == get_name(found)
            })
        })
        .map(|entry| {
            let link = entry.ifa_addr.cast::<libc::sockaddr_dl>();
            let mut mac = [0u8; 6];
            // The address follows the interface's name, possibly past the end of the struct
            unsafe {
                if usize::from((*link).sdl_alen) == mac.len() {
                    let start = (&raw const (*link).sdl_data).cast::<u8>();
                    ptr::copy_nonoverlapping(
                        start.add((*link).sdl_nlen.into()),
                        mac.as_mut_ptr(),
                        mac.len(),
                    );
                }
            }
            mac.iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<Vec<_>>()
                .join(":")
        });
    unsafe { libc::freeifaddrs(first) };
    mac
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_get_mac_address(
    address: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) {
    let address = to_str(address);
    let mac = address
        .parse()
        .ok()
        .and_then(find_mac_address)
        .unwrap_or_else(|| {
            warn!("Unable to find MAC address for {address}");
            "00:00:00:00:00:00".into()
        });
    unsafe { write(context, mac.as_ptr(), mac.len()) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_open_url(url: *const c_char) {
    let url = to_str(url);
    if providers::spawn_detached("open", &[&url], false) {
        info!("Opened url [{url}]");
    } else {
        warn!("Couldn't open url [{url}]");
    }
}

/// Replaces this process with a new one of the same arguments, as an exit handler
#[unsafe(no_mangle)]
extern "C" fn rust_macos_restart() {
    let executable = match std::env::current_exe() {
        Ok(executable) => executable,
        Err(e) => {
            error!("Couldn't get the executable's path: {e}");
            return;
        }
    };
    // Not every socket is opened with O_CLOEXEC
    unsafe {
        for fd in libc::STDERR_FILENO + 1..libc::sysconf(libc::_SC_OPEN_MAX) as c_int {
            libc::close(fd);
        }
    }
    let mut args = std::env::args_os();
    let mut command = Command::new(executable);
    if let Some(name) = args.next() {
        command.arg0(name);
    }
    error!("execv() failed: {}", command.args(args).exec());
}
