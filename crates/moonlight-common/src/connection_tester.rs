use std::{
    ffi::{CStr, c_char, c_int, c_uint, c_ushort},
    mem, ptr,
};

use crate::{
    limelight::{
        ML_ERROR_NO_VIDEO_TRAFFIC, ML_PORT_FLAG_TCP_47984, ML_PORT_FLAG_TCP_47989,
        ML_PORT_FLAG_TCP_48010, ML_PORT_FLAG_UDP_47998, ML_PORT_FLAG_UDP_47999,
        ML_PORT_FLAG_UDP_48000, ML_PORT_FLAG_UDP_48010, ML_PORT_INDEX_TCP_47984,
        ML_PORT_INDEX_TCP_47989, ML_PORT_INDEX_TCP_48010, ML_PORT_INDEX_UDP_47998,
        ML_PORT_INDEX_UDP_47999, ML_PORT_INDEX_UDP_48000, ML_PORT_INDEX_UDP_48010,
        ML_TEST_RESULT_INCONCLUSIVE, STAGE_CONTROL_STREAM_START, STAGE_RTSP_HANDSHAKE,
    },
    platform::limelog,
    platform_sockets::{
        AF_UNSPEC, EAGAIN, EINPROGRESS, EWOULDBLOCK, INVALID_SOCKET, IPPROTO_TCP, IPPROTO_UDP,
        POLLERR, POLLIN, POLLOUT, SO_ERROR, SOCK_DGRAM, SOCK_STREAM, SOL_SOCKET, SockaddrLen,
        Socket, TCP_PORT_FLAG_ALWAYS_TEST, cleanupPlatformSockets, closeSocket, connect,
        createSocket, get_last_socket_error, get_last_socket_fail, getsockopt,
        initializePlatformSockets, pollSockets, pollfd, recvfrom, resolveHostName, sendto,
        set_port, sockaddr_storage,
    },
    platform_threads::PltSleepMs,
};

const PORT_FLAGS_MAX_COUNT: usize = 32;
const MTU_TEST_SIZE: usize = 1040;

#[unsafe(no_mangle)]
pub extern "C" fn LiGetPortFlagsFromStage(stage: c_int) -> c_uint {
    match stage {
        // GFE 3.22 requires a successful ping on 48000 to complete RTSP handshake
        STAGE_RTSP_HANDSHAKE => {
            ML_PORT_FLAG_TCP_48010 | ML_PORT_FLAG_UDP_48010 | ML_PORT_FLAG_UDP_48000
        }
        STAGE_CONTROL_STREAM_START => ML_PORT_FLAG_UDP_47999,
        _ => 0,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn LiGetPortFlagsFromTerminationErrorCode(error_code: c_int) -> c_uint {
    match error_code {
        // Video is UDP 47998, but we'll also test UDP 48000 because
        // we don't have an equivalent audio traffic error.
        ML_ERROR_NO_VIDEO_TRAFFIC => ML_PORT_FLAG_UDP_47998 | ML_PORT_FLAG_UDP_48000,
        _ => 0,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn LiGetProtocolFromPortFlagIndex(port_flag_index: c_int) -> c_int {
    // The lower byte is reserved for TCP
    if port_flag_index >= 8 {
        IPPROTO_UDP as c_int
    } else {
        IPPROTO_TCP as c_int
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn LiGetPortFromPortFlagIndex(port_flag_index: c_int) -> c_ushort {
    match port_flag_index {
        ML_PORT_INDEX_TCP_47984 => 47984,
        ML_PORT_INDEX_TCP_47989 => 47989,
        ML_PORT_INDEX_TCP_48010 => 48010,
        ML_PORT_INDEX_UDP_47998 => 47998,
        ML_PORT_INDEX_UDP_47999 => 47999,
        ML_PORT_INDEX_UDP_48000 => 48000,
        ML_PORT_INDEX_UDP_48010 => 48010,
        _ => {
            debug_assert!(false);
            0
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiStringifyPortFlags(
    port_flags: c_uint,
    separator: *const c_char,
    output_buffer: *mut c_char,
    output_buffer_length: c_int,
) {
    unsafe { *output_buffer = 0 };

    let separator = if separator.is_null() {
        c""
    } else {
        unsafe { CStr::from_ptr(separator) }
    };
    let output = (0..PORT_FLAGS_MAX_COUNT as c_int)
        .filter(|i| port_flags & 1 << i != 0)
        .map(|i| {
            let protocol = if LiGetProtocolFromPortFlagIndex(i) == IPPROTO_UDP as c_int {
                "UDP"
            } else {
                "TCP"
            };
            format!("{protocol} {}", LiGetPortFromPortFlagIndex(i)).into_bytes()
        })
        .collect::<Vec<_>>()
        .join(separator.to_bytes());

    let Ok(capacity @ 1..) = usize::try_from(output_buffer_length) else {
        return;
    };
    let length = output.len().min(capacity - 1);
    unsafe {
        ptr::copy_nonoverlapping(output.as_ptr(), output_buffer.cast(), length);
        *output_buffer.add(length) = 0;
    }
}

unsafe fn test_ports(
    test_server: *const c_char,
    reference_port: c_ushort,
    mut test_port_flags: c_uint,
    sockets: &mut [Socket; PORT_FLAGS_MAX_COUNT],
) -> c_uint {
    let mut failing_port_flags = test_port_flags;
    let mut address: sockaddr_storage = unsafe { mem::zeroed() };
    let mut address_length = 0;

    let mut err = unsafe {
        resolveHostName(
            test_server,
            AF_UNSPEC as c_int,
            TCP_PORT_FLAG_ALWAYS_TEST | c_int::from(reference_port),
            &mut address,
            &mut address_length,
        )
    };
    if err != 0 {
        return ML_TEST_RESULT_INCONCLUSIVE;
    }

    for i in 0..PORT_FLAGS_MAX_COUNT {
        if test_port_flags & 1 << i == 0 {
            continue;
        }
        let protocol = LiGetProtocolFromPortFlagIndex(i as c_int);
        let port = LiGetPortFromPortFlagIndex(i as c_int);

        sockets[i] = unsafe {
            createSocket(
                address.ss_family as c_int,
                if protocol == IPPROTO_UDP as c_int {
                    SOCK_DGRAM as c_int
                } else {
                    SOCK_STREAM as c_int
                },
                protocol,
                true,
            )
        };
        if sockets[i] == INVALID_SOCKET {
            limelog!(c"Failed to create socket: %d\n", get_last_socket_fail());
            return ML_TEST_RESULT_INCONCLUSIVE;
        }

        set_port(&mut address, port);
        if protocol == IPPROTO_TCP as c_int {
            err = unsafe { connect(sockets[i], ptr::from_ref(&address).cast(), address_length) };
            if err < 0 {
                err = get_last_socket_error();
                if err != EWOULDBLOCK && err != EAGAIN && err != EINPROGRESS {
                    limelog!(
                        c"Failed to start async connect to TCP %u: %d\n",
                        c_uint::from(port),
                        err
                    );
                    test_port_flags &= !(1 << i);
                }
            }
        } else {
            let mut packet = [0u8; MTU_TEST_SIZE];
            packet[..15].copy_from_slice(b"moonlight-ctest");

            // Send a few packets since UDP is unreliable
            for _ in 0..3 {
                let sent = unsafe {
                    sendto(
                        sockets[i],
                        packet.as_ptr().cast(),
                        packet.len() as _,
                        0,
                        ptr::from_ref(&address).cast(),
                        address_length,
                    )
                };
                if sent < 0 {
                    limelog!(
                        c"Failed to send test packet to UDP %u: %d\n",
                        c_uint::from(port),
                        get_last_socket_error()
                    );
                    test_port_flags &= !(1 << i);
                    break;
                }

                unsafe { PltSleepMs(50) };
            }
        }
    }

    while test_port_flags != 0 {
        let port_indexes: Vec<_> = (0..PORT_FLAGS_MAX_COUNT)
            .filter(|i| test_port_flags & 1 << i != 0)
            .collect();
        let mut poll_fds: Vec<_> = port_indexes
            .iter()
            .map(|&i| pollfd {
                fd: sockets[i],
                events: if LiGetProtocolFromPortFlagIndex(i as c_int) == IPPROTO_UDP as c_int {
                    POLLIN
                } else {
                    POLLOUT
                },
                revents: 0,
            })
            .collect();

        // NB: The timeout resets each time we get a valid response on a port,
        // but that's probably fine.
        err = unsafe { pollSockets(poll_fds.as_mut_ptr(), poll_fds.len() as c_int, 3000) };
        if err < 0 {
            limelog!(c"pollSockets() failed: %d\n", get_last_socket_error());
            return ML_TEST_RESULT_INCONCLUSIVE;
        }
        if err == 0 {
            limelog!(c"Connection timed out after %d seconds\n", 3);
            break;
        }

        for (poll_fd, &port_index) in poll_fds.iter().zip(&port_indexes) {
            if poll_fd.revents == 0 {
                continue;
            }
            let port = c_uint::from(LiGetPortFromPortFlagIndex(port_index as c_int));
            test_port_flags &= !(1 << port_index);

            if LiGetProtocolFromPortFlagIndex(port_index as c_int) == IPPROTO_UDP as c_int {
                // A UDP socket is signalled either by a packet from the test server
                // or by an ICMP error, which recvfrom() reports.
                let mut packet = [0u8; MTU_TEST_SIZE];
                err = unsafe {
                    recvfrom(
                        sockets[port_index],
                        packet.as_mut_ptr().cast(),
                        packet.len() as _,
                        0,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    )
                } as c_int;
                if err >= 0 {
                    failing_port_flags &= !(1 << port_index);
                    limelog!(c"UDP port %u test successful\n", port);
                } else {
                    err = get_last_socket_error();
                    limelog!(c"UDP port %u test failed: %d\n", port, err);
                }
            } else {
                let mut len = size_of::<c_int>() as SockaddrLen;
                unsafe {
                    getsockopt(
                        sockets[port_index],
                        SOL_SOCKET,
                        SO_ERROR,
                        ptr::from_mut(&mut err).cast(),
                        &mut len,
                    )
                };
                if err == 0 && poll_fd.revents & POLLERR != 0 {
                    err = get_last_socket_fail();
                }
                if err == 0 {
                    failing_port_flags &= !(1 << port_index);
                    limelog!(c"TCP port %u test successful\n", port);
                } else {
                    limelog!(c"TCP port %u test failed: %d\n", port, err);
                }
            }
        }
    }

    failing_port_flags
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiTestClientConnectivity(
    test_server: *const c_char,
    reference_port: c_ushort,
    test_port_flags: c_uint,
) -> c_uint {
    let test_port_flags = test_port_flags
        & (ML_PORT_FLAG_TCP_47984
            | ML_PORT_FLAG_TCP_47989
            | ML_PORT_FLAG_TCP_48010
            | ML_PORT_FLAG_UDP_47998
            | ML_PORT_FLAG_UDP_47999
            | ML_PORT_FLAG_UDP_48000
            | ML_PORT_FLAG_UDP_48010);
    if test_port_flags == 0 {
        return 0;
    }

    unsafe {
        let err = initializePlatformSockets();
        if err != 0 {
            limelog!(c"Failed to initialize sockets: %d\n", err);
            return ML_TEST_RESULT_INCONCLUSIVE;
        }

        let mut sockets = [INVALID_SOCKET; PORT_FLAGS_MAX_COUNT];
        let failing_port_flags =
            test_ports(test_server, reference_port, test_port_flags, &mut sockets);
        for socket in sockets {
            if socket != INVALID_SOCKET {
                closeSocket(socket);
            }
        }
        cleanupPlatformSockets();
        failing_port_flags
    }
}
