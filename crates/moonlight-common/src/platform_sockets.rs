use std::{
    ffi::{CStr, c_char, c_int, c_uint, c_void},
    io, mem, ptr, slice,
};

#[cfg(not(windows))]
use libc::{
    ECONNREFUSED as PORT_UNREACHABLE_ERROR, ETIMEDOUT, F_GETFL, F_SETFL, O_NONBLOCK, SHUT_RDWR,
    SO_RCVTIMEO, TCP_NODELAY, bind, close, fcntl, getsockname, poll, send, setsockopt, shutdown,
    sockaddr_in, socket,
};
#[cfg(not(windows))]
unsafe extern "C" {
    // The libc crate does not bind these
    fn inet_ntop(
        af: c_int,
        src: *const c_void,
        dst: *mut c_char,
        size: libc::socklen_t,
    ) -> *const c_char;
    fn inet_pton(af: c_int, src: *const c_char, dst: *mut c_void) -> c_int;
}
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{FreeLibrary, HANDLE, HMODULE},
    Media::{timeBeginPeriod, timeEndPeriod},
    NetworkManagement::WiFi::{
        WLAN_INTERFACE_INFO_LIST, wlan_interface_state_connected,
        wlan_intf_opcode_media_streaming_mode,
    },
    Networking::WinSock::{
        FD_SET, FD_SETSIZE, FIONBIO, IP_MTU_DISCOVER, IP_PMTUDISC_DONT, IPPROTO_IP, IPPROTO_IPV6,
        IPV6_MTU_DISCOVER, POLLRDNORM, POLLWRNORM, SD_BOTH as SHUT_RDWR, SIO_UDP_CONNRESET,
        SO_RCVTIMEO, SOCKADDR_IN as sockaddr_in, TCP_NODELAY, TIMEVAL, WSA_IO_PENDING, WSACleanup,
        WSADATA, WSAECONNRESET as PORT_UNREACHABLE_ERROR, WSAETIMEDOUT as ETIMEDOUT, WSAIoctl,
        WSAStartup, bind, closesocket as close, getsockname, inet_ntop, inet_pton, ioctlsocket,
        select, send, setsockopt, shutdown, socket,
    },
    System::LibraryLoader::{GetProcAddress, LoadLibraryA},
};

use crate::{
    limelight_internal::UDP_RECV_POLL_TIMEOUT_MS,
    platform::{PltGetMicroseconds, limelog},
};

#[cfg(not(windows))]
pub use libc::{
    AF_INET, AF_INET6, AF_UNSPEC, AI_ADDRCONFIG, EAGAIN, EINPROGRESS, EINTR, EWOULDBLOCK,
    IPPROTO_TCP, IPPROTO_UDP, POLLERR, POLLIN, POLLOUT, SO_ERROR, SO_RCVBUF, SOCK_DGRAM,
    SOCK_STREAM, SOL_SOCKET, addrinfo, connect, freeaddrinfo, getaddrinfo, getsockopt, pollfd,
    recvfrom, sendto, sockaddr_in6, sockaddr_storage, socklen_t as SockaddrLen,
};
#[cfg(windows)]
pub use windows_sys::Win32::Networking::WinSock::{
    ADDRINFOA as addrinfo, AF_INET, AF_INET6, AF_UNSPEC, AI_ADDRCONFIG, INVALID_SOCKET,
    IPPROTO_TCP, IPPROTO_UDP, POLLERR, POLLIN, POLLOUT, SO_ERROR, SO_RCVBUF, SOCK_DGRAM,
    SOCK_STREAM, SOCKADDR_IN6 as sockaddr_in6, SOCKADDR_STORAGE as sockaddr_storage,
    SOCKET as Socket, SOCKET_ERROR, SOL_SOCKET, WSAEINPROGRESS as EINPROGRESS, WSAEINTR as EINTR,
    WSAEWOULDBLOCK as EAGAIN, WSAEWOULDBLOCK as EWOULDBLOCK, WSAPOLLFD as pollfd, connect,
    freeaddrinfo, getaddrinfo, getsockopt, recvfrom, sendto,
};

#[cfg(windows)]
pub type SockaddrLen = c_int;

#[cfg(not(windows))]
pub type Socket = c_int;
#[cfg(not(windows))]
pub const INVALID_SOCKET: Socket = -1;
#[cfg(not(windows))]
pub const SOCKET_ERROR: c_int = -1;

// INET6_ADDRSTRLEN plus 2 extra characters for URL escaping
#[cfg(not(windows))]
pub const URLSAFESTRING_LEN: usize = 48;
#[cfg(windows)]
pub const URLSAFESTRING_LEN: usize = 67;

pub const SOCK_QOS_TYPE_BEST_EFFORT: c_int = 0;
pub const SOCK_QOS_TYPE_AUDIO: c_int = 1;
pub const SOCK_QOS_TYPE_VIDEO: c_int = 2;

pub const TCP_PORT_MASK: c_int = 0xFFFF;
pub const TCP_PORT_FLAG_ALWAYS_TEST: c_int = 0x10000;

pub fn get_last_socket_error() -> c_int {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

pub fn set_last_socket_error(error: c_int) {
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::Networking::WinSock::WSASetLastError(error)
    };
    #[cfg(target_vendor = "apple")]
    unsafe {
        *libc::__error() = error
    };
    #[cfg(target_os = "android")]
    unsafe {
        *libc::__errno() = error
    };
    #[cfg(target_os = "linux")]
    unsafe {
        *libc::__errno_location() = error
    };
}

pub fn get_last_socket_fail() -> c_int {
    match get_last_socket_error() {
        0 => -1,
        error => error,
    }
}

pub fn set_port(addr: &mut sockaddr_storage, port: u16) {
    unsafe { (*ptr::from_mut(addr).cast::<sockaddr_in6>()).sin6_port = port.to_be() };
}

fn set_socket_option_int(s: Socket, level: c_int, name: c_int, value: c_int) -> c_int {
    unsafe {
        setsockopt(
            s,
            level,
            name,
            ptr::from_ref(&value).cast(),
            size_of_val(&value) as _,
        )
    }
}

// sockaddr_in keeps the IPv4 address at bytes 4..8 and sockaddr_in6 keeps the IPv6
// address at bytes 8..24 on every platform.
unsafe fn get_address_bytes<'a>(address: *const sockaddr_storage) -> &'a [u8] {
    unsafe { slice::from_raw_parts(address.cast::<u8>(), 24) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn addrToUrlSafeString(
    addr: *mut sockaddr_storage,
    string: *mut c_char,
    string_length: usize,
) {
    let mut addrstr = [0u8; URLSAFESTRING_LEN];
    let family = c_int::from(unsafe { (*addr).ss_family });
    let is_v6 = family == AF_INET6 as c_int;
    let source: *const c_void = if is_v6 {
        unsafe { (&raw const (*addr.cast::<sockaddr_in6>()).sin6_addr).cast() }
    } else {
        unsafe { (&raw const (*addr.cast::<sockaddr_in>()).sin_addr).cast() }
    };
    unsafe {
        inet_ntop(
            family,
            source,
            addrstr.as_mut_ptr().cast(),
            URLSAFESTRING_LEN as _,
        )
    };

    let address = CStr::from_bytes_until_nul(&addrstr)
        .unwrap_or_default()
        .to_bytes();
    let formatted = if is_v6 {
        [b"[", address, b"]"].concat()
    } else {
        address.to_vec()
    };
    if string_length > 0 {
        let length = formatted.len().min(string_length - 1);
        unsafe {
            ptr::copy_nonoverlapping(formatted.as_ptr(), string.cast(), length);
            *string.add(length) = 0;
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn shutdownTcpSocket(s: Socket) {
    // Calling shutdown() prior to close wakes up callers
    // blocked in connect(), recv(), and friends.
    unsafe { shutdown(s, SHUT_RDWR) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn setNonFatalRecvTimeoutMs(s: Socket, timeout_ms: c_int) -> c_int {
    // Windows says that SO_RCVTIMEO puts the socket into an indeterminate state
    // when a timeout occurs. That is fine for our UDP sockets.
    #[cfg(windows)]
    let value = timeout_ms;
    #[cfg(not(windows))]
    let value = libc::timeval {
        tv_sec: 0,
        tv_usec: timeout_ms.wrapping_mul(1000) as _,
    };
    unsafe {
        setsockopt(
            s,
            SOL_SOCKET,
            SO_RCVTIMEO,
            ptr::from_ref(&value).cast(),
            size_of_val(&value) as _,
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pollSockets(
    poll_fds: *mut pollfd,
    poll_fds_count: c_int,
    timeout_ms: c_int,
) -> c_int {
    #[cfg(not(windows))]
    {
        unsafe { poll(poll_fds, poll_fds_count as _, timeout_ms) }
    }
    #[cfg(windows)]
    {
        // We could have used WSAPoll() but it has some nasty bugs
        // https://daniel.haxx.se/blog/2012/10/10/wsapoll-is-broken/
        //
        // We'll emulate WSAPoll() with select(). Fortunately, Microsoft's definition
        // of fd_set does not have the same stack corruption hazards that UNIX does.
        let poll_fds: &mut [pollfd] = if poll_fds_count > 0 {
            unsafe { slice::from_raw_parts_mut(poll_fds, poll_fds_count as usize) }
        } else {
            &mut []
        };
        let is_set = |set: &FD_SET, fd| set.fd_array[..set.fd_count as usize].contains(&fd);
        let add = |set: &mut FD_SET, fd| {
            if !is_set(set, fd) && set.fd_count < FD_SETSIZE {
                set.fd_array[set.fd_count as usize] = fd;
                set.fd_count += 1;
            }
        };
        let mut read_fds = FD_SET::default();
        let mut write_fds = FD_SET::default();
        let mut except_fds = FD_SET::default();
        for pfd in poll_fds.iter_mut() {
            pfd.revents = 0;
            if pfd.events & POLLIN != 0 {
                add(&mut read_fds, pfd.fd);
            }
            if pfd.events & POLLOUT != 0 {
                add(&mut write_fds, pfd.fd);
                // Windows signals failed connections as an exception,
                // while Linux signals them as writeable.
                add(&mut except_fds, pfd.fd);
            }
        }

        let tv = TIMEVAL {
            tv_sec: timeout_ms / 1000,
            tv_usec: timeout_ms % 1000 * 1000,
        };
        let err = unsafe {
            select(
                0,
                &mut read_fds,
                &mut write_fds,
                &mut except_fds,
                if timeout_ms >= 0 { &tv } else { ptr::null() },
            )
        };
        if err <= 0 {
            return err;
        }

        for pfd in poll_fds {
            if is_set(&read_fds, pfd.fd) {
                pfd.revents |= POLLRDNORM;
            }
            if is_set(&write_fds, pfd.fd) {
                pfd.revents |= POLLWRNORM;
            }
            if is_set(&except_fds, pfd.fd) {
                pfd.revents |= POLLERR;
            }
        }
        err
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn isSocketReadable(s: Socket) -> bool {
    let mut pfd = pollfd {
        fd: s,
        events: POLLIN,
        revents: 0,
    };
    unsafe { pollSockets(&mut pfd, 1, 0) > 0 }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn recvUdpSocket(
    s: Socket,
    buffer: *mut c_char,
    size: c_int,
    use_select: bool,
    remote_addr: *mut sockaddr_storage,
    addr_len: *mut SockaddrLen,
) -> c_int {
    loop {
        let err;
        if use_select {
            let mut pfd = pollfd {
                fd: s,
                events: POLLIN,
                revents: 0,
            };
            let poll_result = unsafe { pollSockets(&mut pfd, 1, UDP_RECV_POLL_TIMEOUT_MS) };
            if poll_result <= 0 {
                return poll_result;
            }
            err = unsafe {
                recvfrom(s, buffer.cast(), size as _, 0, remote_addr.cast(), addr_len) as c_int
            };
        } else {
            // The caller has already configured a timeout on this socket via SO_RCVTIMEO
            err = unsafe {
                recvfrom(s, buffer.cast(), size as _, 0, remote_addr.cast(), addr_len) as c_int
            };
            let timeout_errors = [
                EWOULDBLOCK,
                EINTR,
                EAGAIN,
                // This error is specific to overlapped I/O which isn't even possible to perform
                // with recvfrom(). It seems to randomly be returned instead of WSAETIMEDOUT on
                // certain systems.
                #[cfg(windows)]
                WSA_IO_PENDING,
                ETIMEDOUT,
            ];
            if err < 0 && timeout_errors.contains(&get_last_socket_error()) {
                return 0;
            }
        }

        // We may receive an error due to a previous ICMP Port Unreachable error received
        // by this socket. We want to ignore those and continue reading. If the remote party
        // is really dead, ENet or TCP connection failures will trigger connection teardown.
        if err >= 0 || get_last_socket_error() != PORT_UNREACHABLE_ERROR {
            return err;
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn recvUdpSocketWithTimeout(
    s: Socket,
    buffer: *mut c_char,
    size: c_int,
    timeout_ms: c_int,
) -> c_int {
    let mut wait_started_us = None;
    let mut timed_out = false;

    debug_assert!(timeout_ms >= 0);
    loop {
        // Avoid a poll syscall for every packet in a high-bitrate burst. More
        // importantly, drain packets queued during a receiver scheduling pause
        // before reporting silence to the partial-frame completion policy.
        let err = unsafe {
            recvfrom(
                s,
                buffer.cast(),
                size as _,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
            ) as c_int
        };
        if err > 0 {
            return err;
        }
        if err == 0 {
            // An empty UDP datagram is not proof that the socket is drained.
            continue;
        }

        let socket_error = get_last_socket_error();
        if socket_error == EINTR || socket_error == PORT_UNREACHABLE_ERROR {
            continue;
        }
        if socket_error != EWOULDBLOCK && socket_error != EAGAIN {
            return err;
        }
        if timed_out {
            return 0;
        }

        let now_us = unsafe { PltGetMicroseconds() };
        let elapsed_us = now_us.saturating_sub(*wait_started_us.get_or_insert(now_us));
        let timeout_us = timeout_ms as u64 * 1000;
        let remaining_ms = if elapsed_us >= timeout_us {
            0
        } else {
            (timeout_us - elapsed_us).div_ceil(1000) as c_int
        };
        let mut pfd = pollfd {
            fd: s,
            events: POLLIN,
            revents: 0,
        };
        let err = unsafe { pollSockets(&mut pfd, 1, remaining_ms) };
        if err == 0 {
            // A packet can arrive as the poll timeout resolves or while this
            // thread is descheduled afterward. Check the socket once more
            // before allowing the caller to synthesize missing packets.
            timed_out = true;
            continue;
        }
        if err < 0 && get_last_socket_error() != EINTR {
            return err;
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn closeSocket(s: Socket) {
    unsafe { close(s) };
}

// These set "safe" host or link-local QoS options that we can unconditionally
// set without having to worry about routers blockholing the traffic.
#[cfg(not(windows))]
fn set_socket_qos(s: Socket, socket_qos_type: c_int) {
    // libc lacks SO_NET_SERVICE_TYPE and NET_SERVICE_TYPE_{BE,VO,VI} from <sys/socket.h>
    #[cfg(target_vendor = "apple")]
    let (option, values) = (0x1116, [0, 4, 3]);
    #[cfg(not(target_vendor = "apple"))]
    let (option, values) = (libc::SO_PRIORITY, [0, 6, 5]);

    let Some(&value) = values.get(socket_qos_type as usize) else {
        limelog!(c"Unknown QoS type: %d\n", socket_qos_type);
        return;
    };
    if set_socket_option_int(s, SOL_SOCKET, option, value) < 0 {
        #[cfg(target_vendor = "apple")]
        limelog!(
            c"setsockopt(SO_NET_SERVICE_TYPE, %d) failed: %d\n",
            value,
            get_last_socket_error()
        );
        #[cfg(not(target_vendor = "apple"))]
        limelog!(
            c"setsockopt(SO_PRIORITY, %d) failed: %d\n",
            value,
            get_last_socket_error()
        );
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bindUdpSocket(
    address_family: c_int,
    local_addr: *mut sockaddr_storage,
    mut addr_len: SockaddrLen,
    buffer_size: c_int,
    socket_qos_type: c_int,
) -> Socket {
    let s = unsafe { createSocket(address_family, SOCK_DGRAM as _, IPPROTO_UDP as _, false) };
    if s == INVALID_SOCKET {
        return INVALID_SOCKET;
    }

    let mut bind_addr: sockaddr_storage = unsafe { mem::zeroed() };
    if !local_addr.is_null() && unsafe { (*local_addr).ss_family } != 0 {
        unsafe {
            ptr::copy_nonoverlapping(
                local_addr.cast::<u8>(),
                (&raw mut bind_addr).cast::<u8>(),
                addr_len as usize,
            )
        };
        set_port(&mut bind_addr, 0);
    } else {
        bind_addr.ss_family = address_family as _;
        debug_assert!(address_family == AF_INET as c_int || address_family == AF_INET6 as c_int);
        addr_len = if address_family == AF_INET as c_int {
            size_of::<sockaddr_in>()
        } else {
            size_of::<sockaddr_in6>()
        } as SockaddrLen;
    }

    if unsafe { bind(s, (&raw const bind_addr).cast(), addr_len) } == SOCKET_ERROR {
        let err = get_last_socket_error();
        limelog!(c"bind() failed: %d\n", err);
        unsafe { closeSocket(s) };
        set_last_socket_error(err);
        return INVALID_SOCKET;
    }

    #[cfg(target_vendor = "apple")]
    set_socket_option_int(s, SOL_SOCKET, libc::SO_NOSIGPIPE, 1);
    #[cfg(windows)]
    {
        let value = 0i32;
        let mut bytes_returned = 0;
        if unsafe {
            WSAIoctl(
                s,
                SIO_UDP_CONNRESET,
                ptr::from_ref(&value).cast(),
                size_of_val(&value) as u32,
                ptr::null_mut(),
                0,
                &mut bytes_returned,
                ptr::null_mut(),
                None,
            )
        } != 0
        {
            limelog!(
                c"WSAIoctl(SIO_UDP_CONNRESET) failed: %d\n",
                get_last_socket_error()
            );
        }
    }

    if socket_qos_type != SOCK_QOS_TYPE_BEST_EFFORT {
        #[cfg(not(windows))]
        set_socket_qos(s, socket_qos_type);
    }

    if buffer_size != 0 {
        const RCV_BUFFER_SIZE_MIN: c_int = 32767;
        const RCV_BUFFER_SIZE_STEP: c_int = 16384;

        // We start at the requested recv buffer value and step down until we find
        // a value that the OS will accept.
        let mut buffer_size = buffer_size;
        let err = loop {
            let err = set_socket_option_int(s, SOL_SOCKET, SO_RCVBUF, buffer_size);
            if err == 0 {
                break err;
            } else if buffer_size <= RCV_BUFFER_SIZE_MIN {
                limelog!(c"Set rcv buffer size failed: %d\n", get_last_socket_error());
                break err;
            } else if buffer_size - RCV_BUFFER_SIZE_STEP <= RCV_BUFFER_SIZE_MIN {
                buffer_size = RCV_BUFFER_SIZE_MIN;
            } else {
                buffer_size -= RCV_BUFFER_SIZE_STEP;
            }
        };

        if cfg!(debug_assertions) {
            if err == 0 {
                limelog!(c"Selected receive buffer size: %d\n", buffer_size);
            } else {
                limelog!(
                    c"Unable to set receive buffer size: %d\n",
                    get_last_socket_error()
                );
            }
            let mut len = size_of_val(&buffer_size) as SockaddrLen;
            if unsafe {
                getsockopt(
                    s,
                    SOL_SOCKET,
                    SO_RCVBUF,
                    (&raw mut buffer_size).cast(),
                    &mut len,
                )
            } == 0
            {
                limelog!(c"Actual receive buffer size: %d\n", buffer_size);
            }
        }
    }

    s
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn setSocketNonBlocking(s: Socket, enabled: bool) -> c_int {
    #[cfg(not(windows))]
    unsafe {
        fcntl(
            s,
            F_SETFL,
            if enabled { O_NONBLOCK } else { 0 } | (fcntl(s, F_GETFL) & !O_NONBLOCK),
        )
    }
    #[cfg(windows)]
    {
        let mut value = u32::from(enabled);
        unsafe { ioctlsocket(s, FIONBIO, &mut value) }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn createSocket(
    address_family: c_int,
    socket_type: c_int,
    protocol: c_int,
    non_blocking: bool,
) -> Socket {
    let s = unsafe { socket(address_family, socket_type, protocol) };
    if s == INVALID_SOCKET {
        limelog!(c"socket() failed: %d\n", get_last_socket_error());
        return INVALID_SOCKET;
    }

    #[cfg(target_vendor = "apple")]
    set_socket_option_int(s, SOL_SOCKET, libc::SO_NOSIGPIPE, 1);

    if non_blocking {
        unsafe { setSocketNonBlocking(s, true) };
    }

    s
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn connectTcpSocket(
    dstaddr: *mut sockaddr_storage,
    addrlen: SockaddrLen,
    port: u16,
    timeout_sec: c_int,
) -> Socket {
    let family = c_int::from(unsafe { (*dstaddr).ss_family });
    let s = unsafe { createSocket(family, SOCK_STREAM as _, IPPROTO_TCP as _, true) };
    if s == INVALID_SOCKET {
        return INVALID_SOCKET;
    }

    // Some broken routers/firewalls (or routes with multiple broken routers) may result in TCP packets
    // being dropped without without us receiving an ICMP Fragmentation Needed packet. For example,
    // a router can elect to drop rather than fragment even without DF set. A misconfigured firewall
    // or router on the path back to us may block the ICMP Fragmentation Needed packet required for
    // PMTUD to work and thus we end up with a black hole route. Some OSes recover from this better
    // than others, but we can avoid the issue altogether by capping our MSS to the value mandated
    // by RFC 879 and RFC 2460.
    //
    // Note: This only changes the max packet size we can *receive* from the host PC.
    // We still must split our own sends into smaller chunks with TCP_NODELAY enabled to
    // avoid MTU issues on the way out to to the target.
    #[cfg(windows)]
    {
        // Windows doesn't support setting TCP_MAXSEG but IP_PMTUDISC_DONT forces the MSS to the protocol
        // minimum which is what we want here. Linux doesn't do this (disabling PMTUD just avoids setting DF).
        if family == AF_INET as c_int {
            if set_socket_option_int(s, IPPROTO_IP, IP_MTU_DISCOVER, IP_PMTUDISC_DONT) < 0 {
                limelog!(
                    c"setsockopt(IP_MTU_DISCOVER, IP_PMTUDISC_DONT) failed: %d\n",
                    get_last_socket_error()
                );
            }
        } else if set_socket_option_int(s, IPPROTO_IPV6, IPV6_MTU_DISCOVER, IP_PMTUDISC_DONT) < 0 {
            limelog!(
                c"setsockopt(IPV6_MTU_DISCOVER, IP_PMTUDISC_DONT) failed: %d\n",
                get_last_socket_error()
            );
        }
    }
    // On BSD-based OSes (including macOS/iOS), TCP_NOOPT seems to be the only way to
    // restrict MSS to the minimum. It strips all options out of the SYN packet which
    // forces the remote party to fall back to the minimum MSS. TCP_MAXSEG doesn't seem
    // to work correctly for outbound connections on macOS/iOS.
    #[cfg(target_vendor = "apple")]
    if set_socket_option_int(s, IPPROTO_TCP, libc::TCP_NOOPT, 1) < 0 {
        limelog!(
            c"setsockopt(TCP_NOOPT, %d) failed: %d\n",
            1,
            get_last_socket_error()
        );
    }
    #[cfg(all(unix, not(target_vendor = "apple")))]
    {
        let value = if family == AF_INET { 536 } else { 1220 };
        if set_socket_option_int(s, IPPROTO_TCP, libc::TCP_MAXSEG, value) < 0 {
            limelog!(
                c"setsockopt(TCP_MAXSEG, %d) failed: %d\n",
                value,
                get_last_socket_error()
            );
        }
    }

    let mut addr: sockaddr_storage = unsafe { mem::zeroed() };
    unsafe {
        ptr::copy_nonoverlapping(
            dstaddr.cast::<u8>(),
            (&raw mut addr).cast::<u8>(),
            addrlen as usize,
        )
    };
    set_port(&mut addr, port);
    let mut err = if unsafe { connect(s, (&raw const addr).cast(), addrlen) } < 0 {
        get_last_socket_error()
    } else {
        0
    };
    if err == 0 || err == EWOULDBLOCK || err == EAGAIN || err == EINPROGRESS {
        let mut pfd = pollfd {
            fd: s,
            events: POLLOUT,
            revents: 0,
        };
        err = unsafe { pollSockets(&mut pfd, 1, timeout_sec.wrapping_mul(1000)) };
        if err < 0 {
            err = get_last_socket_error();
            limelog!(c"pollSockets() failed: %d\n", err);
            unsafe { closeSocket(s) };
            set_last_socket_error(err);
            return INVALID_SOCKET;
        } else if err == 0 {
            limelog!(
                c"Connection timed out after %d seconds (TCP port %u)\n",
                timeout_sec,
                c_uint::from(port)
            );
            unsafe { closeSocket(s) };
            set_last_socket_error(ETIMEDOUT);
            return INVALID_SOCKET;
        }

        let mut len = size_of_val(&err) as SockaddrLen;
        unsafe { getsockopt(s, SOL_SOCKET, SO_ERROR, (&raw mut err).cast(), &mut len) };
        if err == 0 && pfd.revents & POLLERR != 0 {
            err = get_last_socket_fail();
        }

        unsafe { setSocketNonBlocking(s, false) };
    }

    if err != 0 {
        limelog!(c"connect() failed: %d\n", err);
        unsafe { closeSocket(s) };
        set_last_socket_error(err);
        return INVALID_SOCKET;
    }

    s
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn getLocalAddressByUdpConnect(
    target_addr: *const sockaddr_storage,
    target_addr_len: SockaddrLen,
    target_port: u16,
    local_addr: *mut sockaddr_storage,
    local_addr_len: *mut SockaddrLen,
) -> c_int {
    debug_assert!(target_port != 0);

    let udp_socket = unsafe {
        createSocket(
            c_int::from((*target_addr).ss_family),
            SOCK_DGRAM as _,
            IPPROTO_UDP as _,
            false,
        )
    };
    if udp_socket == INVALID_SOCKET {
        return get_last_socket_error();
    }

    let mut conn_addr: sockaddr_storage = unsafe { mem::zeroed() };
    unsafe {
        ptr::copy_nonoverlapping(
            target_addr.cast::<u8>(),
            (&raw mut conn_addr).cast::<u8>(),
            target_addr_len as usize,
        )
    };
    set_port(&mut conn_addr, target_port);

    if unsafe { connect(udp_socket, (&raw const conn_addr).cast(), target_addr_len) } < 0 {
        let err = get_last_socket_error();
        limelog!(c"UDP connect() failed: %d\n", err);
        unsafe { closeSocket(udp_socket) };
        return err;
    }

    unsafe {
        *local_addr_len = size_of::<sockaddr_storage>() as SockaddrLen;
        if getsockname(udp_socket, local_addr.cast(), local_addr_len) < 0 {
            let err = get_last_socket_error();
            limelog!(c"getsockname() failed: %d\n", err);
            closeSocket(udp_socket);
            return err;
        }
        closeSocket(udp_socket);
    }
    0
}

// See TCP_MAXSEG note in connectTcpSocket() above for more information.
// TCP_NODELAY must be enabled on the socket for this function to work!
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sendMtuSafe(s: Socket, buffer: *mut c_char, size: c_int) -> c_int {
    let mut bytes_sent = 0;
    while bytes_sent < size {
        let bytes_to_send = (size - bytes_sent).min(536);
        if unsafe {
            send(
                s,
                buffer.add(bytes_sent as usize).cast(),
                bytes_to_send as _,
                0,
            )
        } < 0
        {
            return -1;
        }
        bytes_sent += bytes_to_send;
    }
    bytes_sent
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn enableNoDelay(s: Socket) -> c_int {
    if set_socket_option_int(s, IPPROTO_TCP as _, TCP_NODELAY as _, 1) == SOCKET_ERROR {
        return get_last_socket_error();
    }
    0
}

fn is_private_network_address_v4(addr: u32, match_cgn: bool) -> bool {
    addr & 0xFF000000 == 0x0A000000
        || addr & 0xFFF00000 == 0xAC100000
        || addr & 0xFFFF0000 == 0xC0A80000
        || addr & 0xFFFF0000 == 0xA9FE0000
        || match_cgn && addr & 0xFFC00000 == 0x64400000
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn resolveHostName(
    host: *const c_char,
    family: c_int,
    tcp_test_port: c_int,
    addr: *mut sockaddr_storage,
    addr_len: *mut SockaddrLen,
) -> c_int {
    let hints = addrinfo {
        ai_family: family,
        ai_flags: AI_ADDRCONFIG as _,
        ai_socktype: SOCK_STREAM as _,
        ai_protocol: IPPROTO_TCP as _,
        ..unsafe { mem::zeroed() }
    };
    let mut res = ptr::null_mut();
    let err = unsafe { getaddrinfo(host.cast(), ptr::null(), &hints, &mut res) };
    if err != 0 {
        limelog!(c"getaddrinfo(%s) failed: %d\n", host, err);
        return err;
    } else if res.is_null() {
        limelog!(
            c"getaddrinfo(%s) returned success without addresses\n",
            host
        );
        return -1;
    }

    let (first_family, has_multiple) = unsafe { ((*res).ai_family, !(*res).ai_next.is_null()) };
    // As a workaround for broken 464XLAT on iOS where the CLAT synthesizes IPv6
    // addresses for on-link IPv4 destinations on other interfaces, we will try
    // again with an IPv4-only resolution if we detect that getaddrinfo() resolved
    // a private IPv4 address to a single IPv6 address and that address didn't work.
    let mut sin4_addr = [0u8; 4];
    let needs_fallback_v4 = family == AF_UNSPEC as c_int
        && first_family == AF_INET6 as c_int
        && !has_multiple
        && unsafe { inet_pton(AF_INET as c_int, host.cast(), sin4_addr.as_mut_ptr().cast()) } == 1
        && is_private_network_address_v4(u32::from_be_bytes(sin4_addr), true);

    let mut current = res;
    while !current.is_null() {
        let info = unsafe { &*current };
        current = info.ai_next;
        // Use the test port to ensure this address is working if:
        // a) We have multiple addresses
        // b) The caller asked us to test even with a single address
        // c) We got an IPv6 address synthesized from an IPv4 address
        if tcp_test_port != 0
            && (has_multiple || tcp_test_port & TCP_PORT_FLAG_ALWAYS_TEST != 0 || needs_fallback_v4)
        {
            let test_socket = unsafe {
                connectTcpSocket(
                    info.ai_addr.cast(),
                    info.ai_addrlen as SockaddrLen,
                    (tcp_test_port & TCP_PORT_MASK) as u16,
                    3,
                )
            };
            if test_socket == INVALID_SOCKET {
                continue;
            }
            unsafe { closeSocket(test_socket) };
        }

        unsafe {
            ptr::copy_nonoverlapping(
                info.ai_addr.cast::<u8>(),
                addr.cast::<u8>(),
                info.ai_addrlen as usize,
            );
            *addr_len = info.ai_addrlen as SockaddrLen;
            freeaddrinfo(res);
        }
        return 0;
    }

    unsafe { freeaddrinfo(res) };

    if needs_fallback_v4 {
        unsafe { resolveHostName(host, AF_INET as c_int, tcp_test_port, addr, addr_len) }
    } else {
        limelog!(c"No working addresses found for host: %s\n", host);
        -1
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn isPrivateNetworkAddress(address: *mut sockaddr_storage) -> bool {
    let family = c_int::from(unsafe { (*address).ss_family });
    let bytes = unsafe { get_address_bytes(address) };
    if family == AF_INET as c_int {
        is_private_network_address_v4(u32::from_be_bytes(bytes[4..8].try_into().unwrap()), false)
    } else if family == AF_INET6 as c_int {
        let is_in_subnet = |subnet: [u8; 2], prefix_length: usize| {
            (0..prefix_length).all(|i| {
                let mask = 0x80 >> (i % 8);
                bytes[8 + i / 8] & mask == subnet[i / 8] & mask
            })
        };
        is_in_subnet([0xfe, 0x80], 10)
            || is_in_subnet([0xfe, 0xc0], 10)
            || is_in_subnet([0xfc, 0x00], 7)
    } else {
        false
    }
}

fn is_in_nat64_prefix(address: &[u8], candidate: &[u8]) -> bool {
    for well_known in [[0xC0, 0x00, 0x00, 0xAA], [0xC0, 0x00, 0x00, 0xAB]] {
        // Search for each well-known IPv4 address at all locations specified by
        // https://datatracker.ietf.org/doc/html/rfc6052#section-2.2
        let mut prefix_lengths = [4, 5, 6, 7, 8, 12].into_iter().filter(|&prefix_length| {
            if prefix_length == 12 {
                candidate[12..] == well_known
            } else {
                candidate[prefix_length..8] == well_known[..8 - prefix_length]
                    && candidate[9..prefix_length + 5] == well_known[8 - prefix_length..]
            }
        });

        // We must find the well-known address exactly once. If we find it zero or multiple
        // times, we must try the second well-known address or other AAAA records.
        let (Some(prefix_length), None) = (prefix_lengths.next(), prefix_lengths.next()) else {
            continue;
        };
        let suffix_start = if prefix_length == 12 {
            16
        } else {
            prefix_length + 5
        };
        return address[..prefix_length] == candidate[..prefix_length]
            && address[suffix_start..] == candidate[suffix_start..];
    }
    false
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn isNat64SynthesizedAddress(address: *mut sockaddr_storage) -> bool {
    if c_int::from(unsafe { (*address).ss_family }) != AF_INET6 as c_int {
        return false;
    }

    let hints = addrinfo {
        ai_family: AF_INET6 as c_int,
        ai_flags: AI_ADDRCONFIG as _,
        ai_socktype: SOCK_STREAM as _,
        ai_protocol: IPPROTO_TCP as _,
        ..unsafe { mem::zeroed() }
    };
    let mut res = ptr::null_mut();
    let err = unsafe {
        getaddrinfo(
            c"ipv4only.arpa.".as_ptr().cast(),
            ptr::null(),
            &hints,
            &mut res,
        )
    };
    if err != 0 {
        limelog!(c"Client is not running in NAT64 environment (%d)\n", err);
        return false;
    } else if res.is_null() {
        limelog!(c"getaddrinfo(ipv4only.arpa.) returned success without addresses\n");
        return false;
    }

    let address = &unsafe { get_address_bytes(address) }[8..];
    let mut found = false;
    let mut current = res;
    while !current.is_null() && !found {
        let info = unsafe { &*current };
        current = info.ai_next;
        let candidate = info.ai_addr.cast::<sockaddr_storage>();
        found = c_int::from(unsafe { (*candidate).ss_family }) == AF_INET6 as c_int
            && is_in_nat64_prefix(address, &unsafe { get_address_bytes(candidate) }[8..]);
    }
    unsafe { freeaddrinfo(res) };
    found
}

#[cfg(windows)]
static mut WLAN_API_LIBRARY: HMODULE = ptr::null_mut();
#[cfg(windows)]
static mut WLAN_HANDLE: HANDLE = ptr::null_mut();
#[cfg(windows)]
static mut WLAN_CLOSE_HANDLE: Option<unsafe extern "system" fn(HANDLE, *const c_void) -> u32> =
    None;

// Enable platform-specific low latency options (best-effort)
#[unsafe(no_mangle)]
pub unsafe extern "C" fn enterLowLatencyMode() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::{
            Win32::{Foundation::ERROR_SUCCESS, NetworkManagement::WiFi::WLAN_INTERFACE_INFO},
            core::GUID,
        };

        // Reduce timer period to increase wait precision
        timeBeginPeriod(1);

        // Load wlanapi.dll dynamically because it will not always be present on Windows Server SKUs.
        let library = LoadLibraryA(c"wlanapi.dll".as_ptr().cast());
        if library.is_null() {
            limelog!(c"WLANAPI is not supported on this OS\n");
            return;
        }
        WLAN_API_LIBRARY = library;

        let get_proc = |name: &CStr| GetProcAddress(library, name.as_ptr().cast());
        let open: Option<
            unsafe extern "system" fn(u32, *const c_void, *mut u32, *mut HANDLE) -> u32,
        > = mem::transmute(get_proc(c"WlanOpenHandle"));
        let close: Option<unsafe extern "system" fn(HANDLE, *const c_void) -> u32> =
            mem::transmute(get_proc(c"WlanCloseHandle"));
        let free_memory: Option<unsafe extern "system" fn(*const c_void)> =
            mem::transmute(get_proc(c"WlanFreeMemory"));
        let enum_interfaces: Option<
            unsafe extern "system" fn(
                HANDLE,
                *const c_void,
                *mut *mut WLAN_INTERFACE_INFO_LIST,
            ) -> u32,
        > = mem::transmute(get_proc(c"WlanEnumInterfaces"));
        let set_interface: Option<
            unsafe extern "system" fn(
                HANDLE,
                *const GUID,
                i32,
                u32,
                *const c_void,
                *const c_void,
            ) -> u32,
        > = mem::transmute(get_proc(c"WlanSetInterface"));
        let (
            Some(open),
            Some(close),
            Some(free_memory),
            Some(enum_interfaces),
            Some(set_interface),
        ) = (open, close, free_memory, enum_interfaces, set_interface)
        else {
            debug_assert!(false);
            // This should never happen since that would mean Microsoft removed a public API, but
            // we'll check and fail gracefully just in case.
            FreeLibrary(library);
            WLAN_API_LIBRARY = ptr::null_mut();
            return;
        };
        WLAN_CLOSE_HANDLE = Some(close);

        debug_assert!(WLAN_HANDLE.is_null());
        let mut negotiated_version = 0;
        // WLAN_API_MAKE_VERSION(2, 0) for the Vista+ WLAN API
        if open(
            2,
            ptr::null(),
            &mut negotiated_version,
            &raw mut WLAN_HANDLE,
        ) != ERROR_SUCCESS
        {
            WLAN_HANDLE = ptr::null_mut();
            return;
        }

        let mut list = ptr::null_mut();
        if enum_interfaces(WLAN_HANDLE, ptr::null(), &mut list) != ERROR_SUCCESS {
            close(WLAN_HANDLE, ptr::null());
            WLAN_HANDLE = ptr::null_mut();
            return;
        }

        let interfaces = slice::from_raw_parts(
            (&raw const (*list).InterfaceInfo).cast::<WLAN_INTERFACE_INFO>(),
            (*list).dwNumberOfItems as usize,
        );
        for (i, interface) in interfaces.iter().enumerate() {
            if interface.isState == wlan_interface_state_connected {
                // Enable media streaming mode for 802.11 wireless interfaces to reduce latency and
                // unneccessary background scanning operations that cause packet loss and jitter.
                //
                // https://docs.microsoft.com/en-us/windows-hardware/drivers/network/oid-wdi-set-connection-quality
                // https://docs.microsoft.com/en-us/previous-versions/windows/hardware/wireless/native-802-11-media-streaming
                let value = 1i32;
                if set_interface(
                    WLAN_HANDLE,
                    &interface.InterfaceGuid,
                    wlan_intf_opcode_media_streaming_mode,
                    size_of_val(&value) as u32,
                    ptr::from_ref(&value).cast(),
                    ptr::null(),
                ) == ERROR_SUCCESS
                {
                    limelog!(
                        c"WLAN interface %d is now in low latency mode\n",
                        i as c_uint
                    );
                }
            }
        }

        free_memory(list.cast());
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn exitLowLatencyMode() {
    #[cfg(windows)]
    unsafe {
        // Closing our WLAN client handle will undo our optimizations
        if let Some(close) = WLAN_CLOSE_HANDLE
            && !WLAN_HANDLE.is_null()
        {
            close(WLAN_HANDLE, ptr::null());
            WLAN_HANDLE = ptr::null_mut();
        }

        if !WLAN_API_LIBRARY.is_null() {
            WLAN_CLOSE_HANDLE = None;
            FreeLibrary(WLAN_API_LIBRARY);
            WLAN_API_LIBRARY = ptr::null_mut();
        }

        // Restore original timer period
        timeEndPeriod(1);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn initializePlatformSockets() -> c_int {
    #[cfg(windows)]
    unsafe {
        let mut data: WSADATA = mem::zeroed();
        WSAStartup(0x0002, &mut data)
    }
    #[cfg(not(windows))]
    unsafe {
        // Disable SIGPIPE signals to avoid us getting
        // killed when a socket gets an EPIPE error
        let mut sa: libc::sigaction = mem::zeroed();
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_sigaction = libc::SIG_IGN;
        if libc::sigaction(libc::SIGPIPE, &sa, ptr::null_mut()) == -1 {
            libc::perror(c"sigaction".as_ptr());
            return -1;
        }
        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cleanupPlatformSockets() {
    #[cfg(windows)]
    unsafe {
        WSACleanup();
    }
}
