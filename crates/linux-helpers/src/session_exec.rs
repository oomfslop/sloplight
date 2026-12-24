//! The unprivileged client of the session broker: sends its arguments, relays the output and
//! exits with the status of the request

use std::ffi::CString;
use std::io::{self, IoSliceMut};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::sys::signal::{SigHandler, Signal};
use nix::sys::socket::{getsockopt, sockopt};
use rustix::io::Errno;
use rustix::net::{
    self, AddressFamily, RecvAncillaryBuffer, RecvFlags, ReturnFlags, SendFlags, SocketAddrUnix,
    SocketFlags, SocketType,
};

use crate::capabilities;
use crate::process::{
    describe_error, get_arguments, print_error, set_signal_handlers, unblock_signals,
};
use crate::protocol::{
    BROKER_SOCKET, COMPLETION_UNKNOWN, EXIT, Header, MAX_ARGUMENTS, MAX_MESSAGE, OUTPUT_CHUNK,
    REQUEST, STDERR, STDOUT,
};

fn fail(message: &str, error: Option<io::Error>) -> i32 {
    let reason = error.map_or(String::new(), |error| {
        format!(": {}", describe_error(&error))
    });
    print_error(format!("vibeshine-session-exec: {message}{reason}\n").as_bytes());
    126
}

fn drop_capabilities() -> io::Result<()> {
    capabilities::clear_ambient()?;
    capabilities::drop_all()?;
    capabilities::set_no_new_privileges()
}

/// The host blocks SIGINT/SIGTERM for its sigwait() thread. The mask and ignored shell
/// dispositions survive exec, but this client has no signal monitor. Restore ordinary termination
/// before any blocking broker I/O so stopping the host closes this connection and lets the broker
/// drain its app.
fn restore_termination_signals() -> io::Result<()> {
    let signals = [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP];
    set_signal_handlers(&signals, SigHandler::SigDfl)?;
    unblock_signals(&signals)
}

fn parse_generation(value: &str) -> Option<u64> {
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|generation| *generation != 0)
}

fn connect_to_broker(path: &str) -> io::Result<OwnedFd> {
    let socket = net::socket_with(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )?;
    net::connect(&socket, &SocketAddrUnix::new(path)?)?;
    let peer = getsockopt(&socket, sockopt::PeerCredentials)?;
    if peer.pid() <= 0 || peer.uid() != 0 || peer.gid() != 0 {
        return Err(Errno::PERM.into());
    }
    Ok(socket)
}

fn send_request(socket: BorrowedFd, arguments: &[CString], generation: u64) -> io::Result<()> {
    if arguments.is_empty() || arguments.len() > MAX_ARGUMENTS {
        return Err(Errno::TOOBIG.into());
    }
    let payload_length: usize = arguments
        .iter()
        .map(|argument| argument.as_bytes_with_nul().len())
        .sum();
    if Header::SIZE + payload_length > MAX_MESSAGE {
        return Err(Errno::TOOBIG.into());
    }
    let header = Header {
        kind: REQUEST,
        payload_length: payload_length as u32,
        argument_count: arguments.len() as u32,
        generation,
        ..Header::default()
    };
    let mut message = header.encode().to_vec();
    for argument in arguments {
        message.extend_from_slice(argument.as_bytes_with_nul());
    }
    let sent = rustix::io::retry_on_intr(|| net::send(socket, &message, SendFlags::NOSIGNAL))?;
    if sent != message.len() {
        return Err(Errno::IO.into());
    }
    Ok(())
}

fn write_all(fd: BorrowedFd, mut buffer: &[u8]) -> io::Result<()> {
    while !buffer.is_empty() {
        match rustix::io::write(fd, buffer) {
            Ok(0) => return Err(Errno::IO.into()),
            Ok(written) => buffer = &buffer[written..],
            Err(Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn relay_responses(socket: BorrowedFd, generation: u64) -> i32 {
    let fail = |message, error: io::Error| {
        fail(message, Some(error));
        COMPLETION_UNKNOWN
    };
    let mut packet = [0; Header::SIZE + OUTPUT_CHUNK];
    loop {
        let message = match rustix::io::retry_on_intr(|| {
            net::recvmsg(
                socket,
                &mut [IoSliceMut::new(&mut packet)],
                &mut RecvAncillaryBuffer::default(),
                RecvFlags::empty(),
            )
        }) {
            Ok(message) => message,
            Err(error) => return fail("could not receive broker response", error.into()),
        };
        if message.bytes == 0 {
            return fail(
                "broker disconnected before reporting completion",
                Errno::CONNRESET.into(),
            );
        }
        let response = Header::split(&packet[..message.bytes]).filter(|(header, _)| {
            !message
                .flags
                .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC)
                && header.generation == generation
                && header.argument_count == 0
        });
        let Some((header, payload)) = response else {
            return fail("invalid broker response", Errno::PROTO.into());
        };
        match header.kind {
            STDOUT | STDERR => {
                if payload.is_empty() || header.status != 0 {
                    return fail("invalid broker output frame", Errno::PROTO.into());
                }
                let output = if header.kind == STDOUT {
                    rustix::stdio::stdout()
                } else {
                    rustix::stdio::stderr()
                };
                if let Err(error) = write_all(output, payload) {
                    return fail("could not forward broker output", error);
                }
            }
            EXIT => {
                if !payload.is_empty() || !(0..=255).contains(&header.status) {
                    return fail("invalid broker exit frame", Errno::PROTO.into());
                }
                return header.status;
            }
            _ => return fail("unknown broker response", Errno::PROTO.into()),
        }
    }
}

pub fn run() -> i32 {
    if let Err(error) = drop_capabilities() {
        return fail("could not discard inherited capabilities", Some(error));
    }
    if let Err(error) = restore_termination_signals() {
        return fail("could not restore termination signals", Some(error));
    }
    let arguments = get_arguments();
    if arguments.len() < 2 {
        return 2;
    }
    let generation = std::env::var("VIBESHINE_SESSION_GENERATION")
        .ok()
        .and_then(|value| parse_generation(&value));
    let Some(generation) = generation else {
        return fail("missing or invalid VIBESHINE_SESSION_GENERATION", None);
    };
    let socket = match connect_to_broker(BROKER_SOCKET) {
        Ok(socket) => socket,
        Err(error) => return fail("could not connect to the session broker", Some(error)),
    };
    if let Err(error) = send_request(socket.as_fd(), &arguments[1..], generation) {
        return fail("could not send request to the session broker", Some(error));
    }
    relay_responses(socket.as_fd(), generation)
}

#[cfg(test)]
mod tests {
    use rustix::thread::{CapabilitySet, capabilities, no_new_privs};

    use super::*;

    fn create_pair() -> (OwnedFd, OwnedFd) {
        net::socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )
        .unwrap()
    }

    #[test]
    fn nothing_privileged_is_kept() {
        drop_capabilities().unwrap();
        let kept = capabilities(None).unwrap();
        assert_eq!(
            kept.effective | kept.permitted | kept.inheritable,
            CapabilitySet::empty()
        );
        assert!(no_new_privs().unwrap());
    }

    #[test]
    fn only_a_broker_of_root_is_trusted() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("broker.sock");
        let broker = net::socket(AddressFamily::UNIX, SocketType::SEQPACKET, None).unwrap();
        net::bind(&broker, &SocketAddrUnix::new(&path).unwrap()).unwrap();
        net::listen(&broker, 1).unwrap();
        let error = connect_to_broker(path.to_str().unwrap()).err();
        let is_root = rustix::process::geteuid().is_root();
        let expected = (!is_root).then_some(libc::EPERM);
        assert_eq!(error.and_then(|error| error.raw_os_error()), expected);
    }

    #[test]
    fn a_request_that_is_too_large_is_not_sent_in_part() {
        let (socket, broker) = create_pair();
        let half = CString::new("A".repeat((MAX_MESSAGE - Header::SIZE) / 2)).unwrap();
        for arguments in [vec![half; 2], vec![c"a".into(); MAX_ARGUMENTS + 1]] {
            let error = send_request(socket.as_fd(), &arguments, 42).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::E2BIG));
            let received = net::recv(&broker, &mut [0; 1], RecvFlags::empty());
            assert_eq!(received.err(), Some(Errno::AGAIN));
        }
    }

    /// The exit code after these packets, which end with a closed connection
    fn relay(packets: &[Vec<u8>]) -> i32 {
        let (socket, broker) = create_pair();
        for packet in packets {
            net::send(&broker, packet, SendFlags::NOSIGNAL).unwrap();
        }
        drop(broker);
        relay_responses(socket.as_fd(), 42)
    }

    #[test]
    fn only_an_exact_exit_frame_reports_completion() {
        let exit = Header {
            kind: EXIT,
            generation: 42,
            status: 7,
            ..Header::default()
        };
        assert_eq!(relay(&[exit.encode().to_vec()]), 7);
        for packet in [
            Vec::new(),
            exit.encode()[..31].to_vec(),
            [&exit.encode()[..], b"x"].concat(),
            Header {
                generation: 41,
                ..exit
            }
            .encode()
            .to_vec(),
            Header {
                status: 256,
                ..exit
            }
            .encode()
            .to_vec(),
            Header { kind: 9, ..exit }.encode().to_vec(),
            Header {
                kind: STDOUT,
                status: 0,
                ..exit
            }
            .encode()
            .to_vec(),
        ] {
            assert_eq!(relay(&[packet]), COMPLETION_UNKNOWN);
        }
        assert_eq!(relay(&[]), COMPLETION_UNKNOWN);
    }
}
