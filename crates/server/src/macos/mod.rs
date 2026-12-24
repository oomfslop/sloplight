use std::ffi::{CStr, c_int};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{io, iter, ptr};

use log::error;
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};

use crate::providers;

pub mod audio;
pub mod capture;
pub mod focus;

static SCREEN_CAPTURE_ALLOWED: AtomicBool = AtomicBool::new(false);

pub fn init() -> bool {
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
pub fn is_screen_capture_allowed() -> bool {
    SCREEN_CAPTURE_ALLOWED.load(Ordering::Relaxed)
}

pub fn get_appdata() -> PathBuf {
    std::env::home_dir()
        .unwrap_or_default()
        .join(".config/vibeshine")
}

/// The MAC address of the interface with this address
pub fn get_mac_address(address: &IpAddr) -> Option<String> {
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
                *address == IpAddr::from(socket.sin_addr.s_addr.to_ne_bytes())
            }
            libc::AF_INET6 => {
                let socket = unsafe { *entry.ifa_addr.cast::<libc::sockaddr_in6>() };
                *address == IpAddr::from(socket.sin6_addr.s6_addr)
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

pub fn open_url(url: &str) -> io::Result<()> {
    if providers::spawn_detached("open", &[url], false) {
        Ok(())
    } else {
        Err(io::Error::other("open can't be run"))
    }
}
