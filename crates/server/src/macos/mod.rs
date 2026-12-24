use std::ffi::{CStr, c_char, c_int, c_void};
use std::net::IpAddr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::{io, iter, mem, ptr};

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

pub struct SocketQos {
    socket: c_int,
    /// Level, option and value to restore
    reset_options: Vec<(c_int, c_int, c_int)>,
}

// We can't track QoS state separately for each destination on this OS,
// so we keep a ref count to only disable QoS options when all clients
// are disconnected.
static QOS_COUNT: AtomicUsize = AtomicUsize::new(0);

fn set_socket_option(socket: c_int, level: c_int, option: c_int, value: c_int) -> io::Result<()> {
    let result = unsafe {
        libc::setsockopt(
            socket,
            level,
            option,
            (&raw const value).cast(),
            mem::size_of::<c_int>() as libc::socklen_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl Drop for SocketQos {
    fn drop(&mut self) {
        if QOS_COUNT.fetch_sub(1, Ordering::Relaxed) == 1 {
            for &(level, option, value) in &self.reset_options {
                if let Err(e) = set_socket_option(self.socket, level, option, value) {
                    warn!("Failed to reset option: {e}");
                }
            }
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn rust_macos_enable_socket_qos(
    socket: c_int,
    is_ipv6: bool,
    is_video: bool,
    dscp_tagging: bool,
) -> *mut SocketQos {
    let mut reset_options = Vec::new();
    const SO_NET_SERVICE_TYPE: c_int = 0x1116;
    // NET_SERVICE_TYPE_VI and _VO
    let service_type = if is_video { 3 } else { 4 };
    // We can use SO_NET_SERVICE_TYPE to set link-layer prioritization without DSCP tagging
    match set_socket_option(socket, libc::SOL_SOCKET, SO_NET_SERVICE_TYPE, service_type) {
        // Reset SO_NET_SERVICE_TYPE to best-effort when QoS is disabled
        Ok(()) => reset_options.push((libc::SOL_SOCKET, SO_NET_SERVICE_TYPE, 0)),
        Err(e) => error!("Failed to set SO_NET_SERVICE_TYPE: {e}"),
    }
    if dscp_tagging {
        let (level, option) = if is_ipv6 {
            (libc::IPPROTO_IPV6, libc::IPV6_TCLASS)
        } else {
            (libc::IPPROTO_IP, libc::IP_TOS)
        };
        // The specific DSCP values here are chosen to be consistent with Windows,
        // except that we use CS6 instead of CS7 for audio traffic.
        let dscp = if is_video { 40 } else { 48 };
        // Shift to put the DSCP value in the correct position in the TOS field
        match set_socket_option(socket, level, option, dscp << 2) {
            // Reset TOS to -1 when QoS is disabled
            Ok(()) => reset_options.push((level, option, -1)),
            Err(e) => error!("Failed to set TOS/TCLASS: {e}"),
        }
    }
    QOS_COUNT.fetch_add(1, Ordering::Relaxed);
    Box::into_raw(Box::new(SocketQos {
        socket,
        reset_options,
    }))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_disable_socket_qos(qos: *mut SocketQos) {
    drop(unsafe { Box::from_raw(qos) });
}
