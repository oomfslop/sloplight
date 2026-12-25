use std::io::{self, IoSliceMut};
use std::os::fd::BorrowedFd;

use nix::sys::socket::{getsockopt, sockopt};
use nix::unistd::{Gid, Uid};
use rustix::io::Errno;
use rustix::net::{
    self, AddressFamily, RecvAncillaryBuffer, RecvFlags, ReturnFlags, SocketType,
    sockopt::{socket_domain, socket_type},
};

pub fn is_peer_authorized(socket: BorrowedFd, uid: Uid, gid: Gid) -> bool {
    socket_type(socket) == Ok(SocketType::SEQPACKET)
        && socket_domain(socket) == Ok(AddressFamily::UNIX)
        && getsockopt(&socket, sockopt::PeerCredentials).is_ok_and(|peer| {
            peer.pid() > 0 && peer.uid() == uid.as_raw() && peer.gid() == gid.as_raw()
        })
}

/// The length of the packet, 0 at the end of the connection, and an error if it's longer than the
/// buffer or has any control message
pub fn receive_packet(socket: BorrowedFd, packet: &mut [u8]) -> io::Result<usize> {
    // Without space for control messages the kernel only reports them as truncated, and doesn't
    // open their descriptors
    let message = rustix::io::retry_on_intr(|| {
        net::recvmsg(
            socket,
            &mut [IoSliceMut::new(packet)],
            &mut RecvAncillaryBuffer::default(),
            RecvFlags::empty(),
        )
    })?;
    let is_truncated = message
        .flags
        .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC);
    if message.bytes > 0 && is_truncated {
        return Err(Errno::PROTO.into());
    }
    Ok(message.bytes)
}

#[cfg(test)]
mod tests {
    use std::io::{IoSlice, Read, pipe};
    use std::mem::MaybeUninit;
    use std::os::fd::{AsFd, AsRawFd};

    use rustix::net::{
        SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketFlags,
        sockopt::set_socket_passcred,
    };

    use super::*;

    #[test]
    fn only_the_service_may_send_requests() {
        let connect = |kind| {
            net::socketpair(AddressFamily::UNIX, kind, SocketFlags::CLOEXEC, None)
                .unwrap()
                .0
        };
        let (uid, gid) = (Uid::current(), Gid::current());
        let socket = connect(SocketType::SEQPACKET);
        let is_authorized = |uid, gid| is_peer_authorized(socket.as_fd(), uid, gid);
        assert!(is_authorized(uid, gid));
        assert!(!is_authorized(Uid::from_raw(uid.as_raw() + 1), gid));
        assert!(!is_authorized(uid, Gid::from_raw(gid.as_raw() + 1)));
        let stream = connect(SocketType::STREAM);
        assert!(!is_peer_authorized(stream.as_fd(), uid, gid));
    }

    #[test]
    fn requests_with_control_messages_are_refused() {
        let connect = || {
            let flags = SocketFlags::CLOEXEC;
            net::socketpair(AddressFamily::UNIX, SocketType::SEQPACKET, flags, None).unwrap()
        };
        let receive = |socket: BorrowedFd| {
            receive_packet(socket, &mut [0; 8]).map_err(|error| error.raw_os_error())
        };
        let refused = Err(Some(libc::EPROTO));

        let (client, server) = connect();
        rustix::io::write(&client, b"request").unwrap();
        assert_eq!(receive(server.as_fd()), Ok(7));

        let (mut reader, writer) = pipe().unwrap();
        let descriptors = [writer.as_fd()];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        assert!(control.push(SendAncillaryMessage::ScmRights(&descriptors)));
        let request = [IoSlice::new(b"request")];
        net::sendmsg(&client, &request, &mut control, SendFlags::empty()).unwrap();
        drop(writer);
        assert_eq!(receive(server.as_fd()), refused);
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);

        set_socket_passcred(&server, true).unwrap();
        rustix::io::write(&client, b"request").unwrap();
        assert_eq!(receive(server.as_fd()), refused);

        let (client, server) = connect();
        let enabled = 1i32;
        // SAFETY: the option is an int
        let result = unsafe {
            libc::setsockopt(
                server.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PASSPIDFD,
                (&raw const enabled).cast(),
                size_of::<i32>() as libc::socklen_t,
            )
        };
        if result != 0 {
            // Linux before 6.5
            let error = io::Error::last_os_error().raw_os_error();
            assert_eq!(error, Some(libc::ENOPROTOOPT));
            return;
        }
        rustix::io::write(&client, b"request").unwrap();
        assert_eq!(receive(server.as_fd()), refused);
    }
}
