use std::{
    ffi::{c_char, c_int, c_uint, c_ushort},
    mem, ptr, slice,
};

use crate::{
    limelight_internal::UDP_RECV_POLL_TIMEOUT_MS,
    platform::limelog,
    platform_crypto::PltGenerateRandomData,
    platform_sockets::{
        AF_INET, AF_INET6, AI_ADDRCONFIG, INVALID_SOCKET, IPPROTO_UDP, SOCK_DGRAM,
        SOCK_QOS_TYPE_BEST_EFFORT, SOCKET_ERROR, SockaddrLen, Socket, addrinfo, bindUdpSocket,
        cleanupPlatformSockets, closeSocket, freeaddrinfo, get_last_socket_fail, getaddrinfo,
        initializePlatformSockets, recvUdpSocket, sendto, sockaddr_storage,
    },
};

const STUN_MESSAGE_COOKIE: u32 = 0x2112a442;
const STUN_HEADER_LENGTH: usize = 20;

unsafe fn validate_stun_response(
    response: &[u8],
    bytes_read: c_int,
    request: &[u8; STUN_HEADER_LENGTH],
    stun_addrs: *const addrinfo,
    remote_addr: &sockaddr_storage,
) -> bool {
    if bytes_read <= 0 {
        return false;
    }

    // sockaddr_in and sockaddr_in6 keep the port at bytes 2..4 and the address
    // at bytes 4..8 and 8..24 on every platform.
    let remote = unsafe { slice::from_raw_parts(ptr::from_ref(remote_addr).cast::<u8>(), 24) };
    let mut remote_addr_match = false;
    let mut current = stun_addrs;
    while !current.is_null() && !remote_addr_match {
        let info = unsafe { &*current };
        current = info.ai_next;
        if info.ai_family != remote_addr.ss_family as c_int {
            continue;
        }
        if info.ai_family == AF_INET as c_int {
            let resolved = unsafe { slice::from_raw_parts(info.ai_addr.cast::<u8>(), 8) };
            remote_addr_match = resolved[2..] == remote[2..8];
        } else if info.ai_family == AF_INET6 as c_int {
            // We don't check scope for link-local addresses, but a STUN server will never be link-local
            let resolved = unsafe { slice::from_raw_parts(info.ai_addr.cast::<u8>(), 24) };
            remote_addr_match = resolved[2..4] == remote[2..4] && resolved[8..] == remote[8..];
        }
    }
    if !remote_addr_match {
        limelog!(c"STUN message received from unexpected address\n");
        return false;
    }

    if (bytes_read as usize) < STUN_HEADER_LENGTH {
        limelog!(c"STUN message truncated: %d\n", bytes_read);
        return false;
    }

    // The message length must be a multiple of 4 per RFC 5389
    let stun_body_len = c_int::from(u16::from_be_bytes([response[2], response[3]]));
    if stun_body_len & 0x3 != 0 {
        limelog!(c"STUN message length is not a multiple of 4\n");
        return false;
    }
    if bytes_read < STUN_HEADER_LENGTH as c_int + stun_body_len {
        limelog!(
            c"STUN message truncated: expected %d bytes, got %d\n",
            STUN_HEADER_LENGTH as c_int + stun_body_len,
            bytes_read
        );
        return false;
    }

    let magic_cookie = u32::from_be_bytes([response[4], response[5], response[6], response[7]]);
    let message_type = u16::from_be_bytes([response[0], response[1]]);
    if magic_cookie != STUN_MESSAGE_COOKIE {
        limelog!(c"Bad STUN cookie value: %x\n", magic_cookie);
        return false;
    }
    if request[8..] != response[8..STUN_HEADER_LENGTH] {
        limelog!(c"STUN transaction ID mismatch\n");
        return false;
    }
    if message_type != 0x0101 {
        limelog!(
            c"STUN message type mismatch: %x\n",
            c_uint::from(message_type)
        );
        return false;
    }

    true
}

unsafe fn request_external_address(
    sock: Socket,
    stun_addrs: *const addrinfo,
    wan_addr: *mut c_uint,
) -> c_int {
    let mut request = [0; STUN_HEADER_LENGTH];
    request[1] = 0x01;
    request[4..8].copy_from_slice(&STUN_MESSAGE_COOKIE.to_be_bytes());
    unsafe { PltGenerateRandomData(request[8..].as_mut_ptr(), 12) };

    let mut response = [0; 1024];
    let mut remote_addr: sockaddr_storage = unsafe { mem::zeroed() };
    let mut bytes_read = 0;
    let mut valid_response = false;
    let mut receive_response = |bytes_read: &mut c_int| {
        let mut addr_len = size_of::<sockaddr_storage>() as SockaddrLen;
        unsafe {
            *bytes_read = recvUdpSocket(
                sock,
                response.as_mut_ptr().cast(),
                response.len() as c_int,
                true,
                &mut remote_addr,
                &mut addr_len,
            );
            validate_stun_response(&response, *bytes_read, &request, stun_addrs, &remote_addr)
        }
    };

    for i in 0..3000 / UDP_RECV_POLL_TIMEOUT_MS {
        if valid_response {
            break;
        }
        if i % (1000 / UDP_RECV_POLL_TIMEOUT_MS) != 0 {
            valid_response = receive_response(&mut bytes_read);
            continue;
        }

        let mut current = stun_addrs;
        while !current.is_null() && !valid_response {
            let info = unsafe { &*current };
            current = info.ai_next;
            let sent = unsafe {
                sendto(
                    sock,
                    request.as_ptr().cast(),
                    request.len() as _,
                    0,
                    info.ai_addr,
                    info.ai_addrlen as _,
                )
            };
            if sent as c_int == SOCKET_ERROR {
                limelog!(
                    c"Failed to send STUN binding request: %d\n",
                    get_last_socket_fail()
                );
                continue;
            }

            // Wait UDP_RECV_POLL_TIMEOUT_MS before moving on to the next server to
            // avoid having to spam the other STUN servers if we find a working one.
            valid_response = receive_response(&mut bytes_read);
        }
    }

    if bytes_read == 0 {
        limelog!(c"No response from STUN server\n");
        return -2;
    }
    if bytes_read == SOCKET_ERROR {
        let err = get_last_socket_fail();
        limelog!(c"Failed to read STUN binding response: %d\n", err);
        return err;
    }
    if !valid_response {
        return -3;
    }

    let response = &response[..bytes_read as usize];
    let mut attributes = &response[STUN_HEADER_LENGTH..];
    while attributes.len() >= 4 {
        let attr_len = usize::from(u16::from_be_bytes([attributes[2], attributes[3]]));
        if attributes.len() < 4 + attr_len {
            limelog!(c"STUN attribute out of bounds: %d\n", attr_len as c_int);
            return -5;
        }
        // The top bit of the type is the comprehension bit, the rest is XOR-MAPPED-ADDRESS
        if u16::from_be_bytes([attributes[0], attributes[1]]) & 0x7FFF != 0x0020 {
            // Attributes are padded to 4 byte alignment
            let Some(rest) = attributes.get(4 + ((attr_len + 3) & !3)..) else {
                break;
            };
            attributes = rest;
            continue;
        }

        if attr_len != 8 {
            limelog!(c"STUN address length mismatch: %d\n", attr_len as c_int);
            return -5;
        }
        if attributes[5] != 1 {
            limelog!(
                c"STUN address family mismatch: %x\n",
                c_uint::from(attributes[5])
            );
            return -5;
        }

        // The address is XORed with the cookie
        let address = [attributes[8], attributes[9], attributes[10], attributes[11]];
        let cookie = [response[4], response[5], response[6], response[7]];
        unsafe { *wan_addr = u32::from_ne_bytes(address) ^ u32::from_ne_bytes(cookie) };
        return 0;
    }

    limelog!(c"No XOR mapped address found in STUN response!\n");
    -6
}

// This is extremely rudamentary STUN code simply for deriving the WAN IPv4 address when behind a NAT.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn LiFindExternalAddressIP4(
    stun_server: *const c_char,
    stun_port: c_ushort,
    wan_addr: *mut c_uint,
) -> c_int {
    unsafe {
        let mut err = initializePlatformSockets();
        if err != 0 {
            limelog!(c"Failed to initialize sockets: %d\n", err);
            return err;
        }

        let mut hints: addrinfo = mem::zeroed();
        hints.ai_family = AF_INET as c_int;
        hints.ai_socktype = SOCK_DGRAM as c_int;
        hints.ai_protocol = IPPROTO_UDP as c_int;
        hints.ai_flags = AI_ADDRCONFIG as c_int;

        let mut stun_addrs = ptr::null_mut();
        err = getaddrinfo(
            stun_server.cast(),
            format!("{stun_port}\0").as_ptr().cast(),
            &hints,
            &mut stun_addrs,
        );
        if err != 0 || stun_addrs.is_null() {
            limelog!(c"Failed to resolve STUN server: %d\n", err);
            cleanupPlatformSockets();
            return err;
        }

        let sock = bindUdpSocket(
            hints.ai_family,
            ptr::null_mut(),
            0,
            0,
            SOCK_QOS_TYPE_BEST_EFFORT,
        );
        if sock == INVALID_SOCKET {
            err = get_last_socket_fail();
            limelog!(c"Failed to connect to STUN server: %d\n", err);
        } else {
            err = request_external_address(sock, stun_addrs, wan_addr);
            closeSocket(sock);
        }

        freeaddrinfo(stun_addrs);
        cleanupPlatformSockets();
        err
    }
}
