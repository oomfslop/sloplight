//! Prioritizes a session's traffic on the shared video and audio sockets

use std::net::SocketAddr;

use log::{error, warn};
use socket2::Socket;

/// Lasts until dropped; None if nothing could be enabled. `tags_packets` asks for DSCP tagging.
pub fn enable(socket: &Socket, peer: SocketAddr, video: bool, tags_packets: bool) -> Option<Qos> {
    platform::enable(socket, peer, video, tags_packets)
}

pub use platform::Qos;

#[cfg(unix)]
mod platform {
    use std::io;
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use libc::c_int;

    use super::*;

    // The OS doesn't track the options for each destination, so they're reset once all the
    // clients are gone
    static USERS: AtomicUsize = AtomicUsize::new(0);

    pub struct Qos {
        socket: Socket,
        /// Level, option and value to restore
        reset_options: Vec<(c_int, c_int, c_int)>,
    }

    impl Drop for Qos {
        fn drop(&mut self) {
            if USERS.fetch_sub(1, Ordering::Relaxed) == 1 {
                for &(level, option, value) in &self.reset_options {
                    if let Err(e) = set_option(&self.socket, level, option, value) {
                        warn!("Failed to reset option: {e}");
                    }
                }
            }
        }
    }

    fn set_option(socket: &Socket, level: c_int, option: c_int, value: c_int) -> io::Result<()> {
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                level,
                option,
                (&raw const value).cast(),
                size_of::<c_int>() as libc::socklen_t,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn enable(
        socket: &Socket,
        peer: SocketAddr,
        video: bool,
        tags_packets: bool,
    ) -> Option<Qos> {
        let socket = socket
            .try_clone()
            .inspect_err(|e| error!("Couldn't duplicate a socket: {e}"))
            .ok()?;
        let mut reset_options = Vec::new();

        #[cfg(target_os = "macos")]
        {
            const SO_NET_SERVICE_TYPE: c_int = 0x1116;
            // NET_SERVICE_TYPE_VI and _VO
            let service_type = if video { 3 } else { 4 };
            // We can use SO_NET_SERVICE_TYPE to set link-layer prioritization without DSCP tagging
            match set_option(&socket, libc::SOL_SOCKET, SO_NET_SERVICE_TYPE, service_type) {
                // Reset SO_NET_SERVICE_TYPE to best-effort when QoS is disabled
                Ok(()) => reset_options.push((libc::SOL_SOCKET, SO_NET_SERVICE_TYPE, 0)),
                Err(e) => error!("Failed to set SO_NET_SERVICE_TYPE: {e}"),
            }
        }

        if tags_packets {
            // With dual-stack sockets, Linux uses IPV6_TCLASS for IPv6 traffic and IP_TOS for IPv4
            // traffic
            let is_ipv6 = match peer {
                SocketAddr::V6(v6) => {
                    cfg!(target_os = "macos") || v6.ip().to_ipv4_mapped().is_none()
                }
                SocketAddr::V4(_) => false,
            };
            let (level, option) = if is_ipv6 {
                (libc::IPPROTO_IPV6, libc::IPV6_TCLASS)
            } else {
                (libc::IPPROTO_IP, libc::IP_TOS)
            };
            // The specific DSCP values here are chosen to be consistent with Windows,
            // except that we use CS6 instead of CS7 for audio traffic.
            let dscp = if video { 40 } else { 48 };
            // Shift to put the DSCP value in the correct position in the TOS field
            match set_option(&socket, level, option, dscp << 2) {
                // Reset TOS to -1 when QoS is disabled
                Ok(()) => reset_options.push((level, option, -1)),
                Err(e) => error!("Failed to set TOS/TCLASS: {e}"),
            }
        }

        // We can use SO_PRIORITY to set outgoing traffic priority without DSCP tagging.
        //
        // NB: We set this after IP_TOS/IPV6_TCLASS since setting TOS value seems to
        // reset SO_PRIORITY back to 0.
        //
        // 6 is the highest priority that can be used without SYS_CAP_ADMIN.
        #[cfg(target_os = "linux")]
        match set_option(
            &socket,
            libc::SOL_SOCKET,
            libc::SO_PRIORITY,
            if video { 5 } else { 6 },
        ) {
            // Reset SO_PRIORITY to 0 when QoS is disabled
            Ok(()) => reset_options.push((libc::SOL_SOCKET, libc::SO_PRIORITY, 0)),
            Err(e) => error!("Failed to set SO_PRIORITY: {e}"),
        }

        USERS.fetch_add(1, Ordering::Relaxed);
        Some(Qos {
            socket,
            reset_options,
        })
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::net::{Ipv6Addr, SocketAddrV6};
    use std::os::windows::io::AsRawSocket;
    use std::sync::LazyLock;
    use std::{mem, ptr};

    use log::debug;
    use socket2::SockAddr;
    use windows::Win32::Foundation::GetLastError;
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows::core::{PCSTR, s, w};

    use super::*;

    type CreateHandle = unsafe extern "system" fn(version: *const [u16; 2], *mut *mut c_void) -> i32;
    type AddSocket = unsafe extern "system" fn(
        handle: *mut c_void,
        socket: usize,
        destination: *const c_void,
        traffic_type: i32,
        flags: u32,
        flow: *mut u32,
    ) -> i32;
    type RemoveSocket =
        unsafe extern "system" fn(handle: *mut c_void, socket: usize, flow: u32, flags: u32) -> i32;

    struct Qwave {
        handle: *mut c_void,
        add: AddSocket,
        remove: RemoveSocket,
    }

    unsafe impl Send for Qwave {}
    unsafe impl Sync for Qwave {}

    // qWAVE is not installed by default on Windows Server, so we load it dynamically
    static QWAVE: LazyLock<Option<Qwave>> = LazyLock::new(|| {
        let Ok(module) =
            (unsafe { LoadLibraryExW(w!("qwave.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) })
        else {
            debug!("qwave.dll is not available on this OS");
            return None;
        };
        let get = |name: PCSTR| unsafe { GetProcAddress(module, name) };
        let (Some(create), Some(add), Some(remove)) = (
            get(s!("QOSCreateHandle")),
            get(s!("QOSAddSocketToFlow")),
            get(s!("QOSRemoveSocketFromFlow")),
        ) else {
            error!("qwave.dll is missing exports?");
            return None;
        };
        let (create, add, remove) = unsafe {
            (
                mem::transmute::<_, CreateHandle>(create),
                mem::transmute::<_, AddSocket>(add),
                mem::transmute::<_, RemoveSocket>(remove),
            )
        };
        let mut handle = ptr::null_mut();
        if unsafe { create(&[1, 0], &mut handle) } == 0 {
            warn!("QOSCreateHandle() failed: {}", unsafe { GetLastError() }.0);
            return None;
        }
        Some(Qwave {
            handle,
            add,
            remove,
        })
    });

    pub struct Qos {
        qwave: &'static Qwave,
        flow: u32,
    }

    impl Drop for Qos {
        fn drop(&mut self) {
            if unsafe { (self.qwave.remove)(self.qwave.handle, 0, self.flow, 0) } == 0 {
                warn!("QOSRemoveSocketFromFlow() failed: {}", unsafe { GetLastError() }.0);
            }
        }
    }

    pub fn enable(
        socket: &Socket,
        peer: SocketAddr,
        video: bool,
        tags_packets: bool,
    ) -> Option<Qos> {
        // Windows doesn't support any concept of traffic priority without DSCP tagging
        if !tags_packets {
            return None;
        }
        let qwave = QWAVE.as_ref()?;
        let address = SockAddr::from(peer);
        // qWAVE doesn't properly support IPv4-mapped IPv6 addresses, nor does it
        // correctly support IPv4 addresses on a dual-stack socket (despite MSDN's
        // claims to the contrary). To get proper QoS tagging when hosting in dual
        // stack mode, we will temporarily connect() the socket to allow qWAVE to
        // successfully initialize a flow, then disconnect it again so WSASendMsg()
        // works later on.
        let is_mapped = matches!(peer, SocketAddr::V6(v6) if v6.ip().to_ipv4_mapped().is_some());
        let connected = is_mapped
            && match socket.connect(&address) {
                Ok(()) => {
                    debug!("Using qWAVE connect() workaround for QoS tagging");
                    true
                }
                Err(e) => {
                    error!("qWAVE dual-stack workaround failed: {e}");
                    false
                }
            };

        let mut flow = 0;
        // QOSTrafficTypeAudioVideo and QOSTrafficTypeVoice, QOS_NON_ADAPTIVE_FLOW
        let added = unsafe {
            (qwave.add)(
                qwave.handle,
                socket.as_raw_socket() as usize,
                if connected {
                    ptr::null()
                } else {
                    address.as_ptr().cast()
                },
                if video { 3 } else { 4 },
                2,
                &mut flow,
            )
        } != 0;
        let error = unsafe { GetLastError() }.0;
        if connected {
            let nowhere = SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0);
            if let Err(e) = socket.connect(&nowhere.into()) {
                error!("qWAVE dual-stack workaround failed: {e}");
            }
        }
        if !added {
            warn!("QOSAddSocketToFlow() failed: {error}");
            return None;
        }
        Some(Qos { qwave, flow })
    }
}
