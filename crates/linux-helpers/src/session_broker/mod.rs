//! Runs the requests of the unprivileged machine host in the user's session. One process serves
//! one connection: it stays root with CAP_KILL, CAP_SETGID and CAP_SETUID in its permitted set to
//! end its worker, and the worker becomes the session's user for good before it does anything.

mod commands;
mod identity;
mod relay;
mod request;
mod service;

use std::ffi::OsStr;
use std::io::{self, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;

use nix::sys::signal::{SigHandler, Signal};
use nix::sys::socket::{getsockopt, sockopt};
use nix::unistd::{Gid, Uid, User, setgid, setgroups, setuid};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::{Errno, FdFlags, fcntl_setfd};
use rustix::net::{
    self, AddressFamily, RecvAncillaryBuffer, RecvFlags, ReturnFlags, SocketFlags, SocketType,
    sockopt::{socket_domain, socket_type},
};
use rustix::pipe::{PipeFlags, pipe_with};
use rustix::process::setpgid;
use rustix::stdio::{dup2_stderr, dup2_stdin, dup2_stdout, stdin};

use crate::capabilities::{self, CapabilitySet};
use crate::display_fence::{self, LOCK_FD, LOCK_VARIABLE};
use crate::process::{
    describe_error, execute, fork, poll, print_error, set_signal_handlers, unblock_signals,
    watch_input,
};
use crate::protocol::{EXIT, MAX_MESSAGE, STDERR};
use identity::SessionIdentity;
use relay::{Client, Worker, send_frame, start_send_deadline};
use request::{DisplayLock, Launch, Request, plan_request};

const PATH: &[u8] = b"/usr/local/bin:/usr/bin:/bin";

fn set_termination_handlers(handler: SigHandler) -> io::Result<()> {
    let signals = [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP];
    set_signal_handlers(&signals, handler)?;
    set_signal_handlers(&[Signal::SIGCHLD], SigHandler::SigDfl)?;
    unblock_signals(&signals)?;
    unblock_signals(&[Signal::SIGCHLD])
}

fn reset_termination_handlers() -> io::Result<()> {
    set_termination_handlers(SigHandler::SigDfl)
}

fn install_session_environment(identity: &SessionIdentity) {
    let (home, user) = (identity.home.to_bytes(), identity.user.to_bytes());
    let runtime = identity.runtime.to_bytes();
    let variables: [(&str, &[&[u8]]); 14] = [
        ("HOME", &[home]),
        ("USER", &[user]),
        ("LOGNAME", &[user]),
        ("PATH", &[PATH]),
        ("LANG", &[b"C.UTF-8"]),
        ("SHELL", &[b"/bin/sh"]),
        ("XDG_DATA_HOME", &[home, b"/.local/share"]),
        ("XDG_RUNTIME_DIR", &[runtime]),
        ("PIPEWIRE_RUNTIME_DIR", &[runtime]),
        ("XDG_SESSION_TYPE", &[b"wayland"]),
        ("WAYLAND_DISPLAY", &[identity.wayland_display.to_bytes()]),
        (
            "DBUS_SESSION_BUS_ADDRESS",
            &[b"unix:path=", runtime, b"/bus"],
        ),
        ("DISPLAY", &[identity.x_display.to_bytes()]),
        ("XAUTHORITY", &[identity.xauthority.to_bytes()]),
    ];
    // SAFETY: the broker has one thread
    unsafe {
        libc::clearenv();
        for (name, value) in variables {
            let value = value.concat();
            if !value.is_empty() {
                std::env::set_var(name, OsStr::from_bytes(&value));
            }
        }
    }
}

fn drop_to_session(identity: &SessionIdentity) -> io::Result<()> {
    capabilities::set_effective(CapabilitySet::SETGID | CapabilitySet::SETUID)?;
    let groups: Vec<Gid> = identity.groups.iter().copied().map(Gid::from_raw).collect();
    let result = setgroups(&groups)
        .and_then(|()| setgid(Gid::from_raw(identity.gid)))
        .and_then(|()| setuid(Uid::from_raw(identity.uid)));
    if let Err(error) = result {
        let _ = capabilities::set_effective(CapabilitySet::empty());
        return Err(error.into());
    }
    capabilities::drop_all()?;
    capabilities::set_no_new_privileges()?;
    install_session_environment(identity);
    Ok(())
}

/// Lets the display helper inherit the broker's lock
fn pass_display_lock(lock: DisplayLock) -> io::Result<()> {
    let fd = match (lock, display_fence::get_shared_lock()) {
        (DisplayLock::Unused, _) | (DisplayLock::IfHeld, None) => return Ok(()),
        (DisplayLock::Required, None) => return Err(Errno::BADF.into()),
        (_, Some(fd)) => fd,
    };
    fcntl_setfd(fd, FdFlags::empty())?;
    // SAFETY: the broker has one thread
    unsafe { std::env::set_var(LOCK_VARIABLE, LOCK_FD.to_string()) };
    Ok(())
}

fn run_request(request: &Request, identity: &SessionIdentity, service_gid: u32) -> i32 {
    let Some(launch) = plan_request(request, identity, service_gid) else {
        return 126;
    };
    let fail = |error: io::Error| {
        print_error(format!("vibeshine-session-broker: {}\n", describe_error(&error)).as_bytes());
        126
    };
    if let Err(error) = drop_to_session(identity).and_then(|()| identity.validate_endpoints()) {
        return fail(error);
    }
    match launch {
        Launch::Execute {
            path,
            arguments,
            lock,
        } => {
            if pass_display_lock(lock).is_err() {
                return 126;
            }
            fail(execute(path, &arguments))
        }
        Launch::Service {
            arguments,
            directory,
            has_wayland_hdr,
        } => service::run_service(identity, &arguments, &directory, has_wayland_hdr),
    }
}

fn is_peer_authorized(socket: BorrowedFd, uid: Uid, gid: Gid) -> bool {
    socket_type(socket) == Ok(SocketType::SEQPACKET)
        && socket_domain(socket) == Ok(AddressFamily::UNIX)
        && getsockopt(&socket, sockopt::PeerCredentials).is_ok_and(|peer| {
            peer.pid() > 0 && peer.uid() == uid.as_raw() && peer.gid() == gid.as_raw()
        })
}

fn receive_request(socket: BorrowedFd) -> Option<Vec<u8>> {
    let mut watched = [watch_input(Some(socket.as_raw_fd()))];
    poll(&mut watched, 5000).ok()?;
    if watched[0].revents & libc::POLLIN == 0 {
        return None;
    }
    let mut packet = vec![0; MAX_MESSAGE];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let message = rustix::io::retry_on_intr(|| {
        net::recvmsg(
            socket,
            &mut [IoSliceMut::new(&mut packet)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC,
        )
    })
    .ok()?;
    let has_control = control.drain().count() > 0;
    if has_control
        || message
            .flags
            .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC)
    {
        return None;
    }
    packet.truncate(message.bytes);
    Some(packet)
}

fn create_output_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let (output, child_output) = pipe_with(PipeFlags::CLOEXEC)?;
    fcntl_setfl(&output, fcntl_getfl(&output)? | OFlags::NONBLOCK)?;
    Ok((output, child_output))
}

fn start_worker(client: &Client, request: &Request, is_borrow: bool) -> io::Result<Worker> {
    let (output, child_output) = if is_borrow {
        net::socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )?
    } else {
        create_output_pipe()?
    };
    let (error_output, child_error_output) = create_output_pipe()?;
    let (refusal, child_refusal) = create_output_pipe()?;
    let run_worker = move || {
        let set_up = move || -> io::Result<()> {
            let _ = setpgid(None, None);
            dup2_stdin(std::fs::File::open("/dev/null")?)?;
            dup2_stdout(child_output)?;
            dup2_stderr(child_error_output)?;
            reset_termination_handlers()
        };
        if set_up().is_err() {
            return 126;
        }
        let code = match SessionIdentity::load(client.service_gid, client.identity.generation) {
            Some(current) if current == *client.identity => {
                run_request(request, &current, client.service_gid)
            }
            _ => 126,
        };
        let _ = rustix::io::write(&child_refusal, &[1]);
        code
    };
    let parent_descriptors = [output.as_fd(), error_output.as_fd(), refusal.as_fd()];
    // SAFETY: the broker has one thread
    let pid = unsafe { fork(&parent_descriptors, run_worker) }?;
    let _ = setpgid(Some(pid), Some(pid));
    Ok(Worker {
        pid,
        output,
        error_output,
        refusal,
    })
}

/// The lock of the display for a borrow or mutation, also at the descriptor where the display
/// helper expects it. Only a mutation of the broker's own, or one it lends the display for, is
/// marked as uncertain here.
fn acquire_display_lock(is_marked: bool) -> Option<OwnedFd> {
    let lock = display_fence::open_lock()?;
    (!is_marked || display_fence::acquire_lock(lock.as_fd())).then_some(lock)
}

fn serve(socket: BorrowedFd, service_gid: u32) -> i32 {
    let packet = receive_request(socket);
    let Some(request) = packet.as_deref().and_then(Request::decode) else {
        print_error(b"vibeshine-session-broker: rejected malformed request\n");
        return 126;
    };
    let reject = |reason: &str| {
        let (generation, reason) = (request.generation, reason.as_bytes());
        let is_wanted = start_send_deadline();
        send_frame(socket, STDERR, generation, 0, reason, &is_wanted);
        send_frame(socket, EXIT, generation, 126, &[], is_wanted);
        126
    };
    let Some(identity) = SessionIdentity::load(service_gid, request.generation) else {
        return reject("Vibeshine session is unavailable or changed.\n");
    };
    let client = Client {
        socket,
        identity: &identity,
        service_gid,
    };
    let operation = request.get_operation();
    let borrow = request.get_display_context(b"display-inhibit-v2");
    let mutation = request.get_display_context(b"display-mutation-v2");
    let is_marked = borrow.is_some() || mutation.is_some() || operation == b"display-apply";
    let mut display_lock = None;
    if is_marked || matches!(operation, b"display-power" | b"display-wake") {
        let is_allowed = borrow.is_none() || identity.is_desktop();
        display_lock = is_allowed
            .then(|| acquire_display_lock(is_marked))
            .flatten();
        let Some(lock) = &display_lock else {
            return reject("Display mutation/borrow admission unavailable or fenced.\n");
        };
        if unsafe { libc::dup3(lock.as_raw_fd(), LOCK_FD, libc::O_CLOEXEC) } < 0 {
            if is_marked {
                display_fence::clear_uncertainty(lock.as_fd());
            }
            return 126;
        }
    }
    let marked_lock = display_lock.as_ref().filter(|_| is_marked).map(AsFd::as_fd);
    if let (Some(context), Some(lock)) = (mutation, marked_lock) {
        return client.relay_borrow(None, context, lock);
    }
    let Ok(worker) = start_worker(&client, &request, borrow.is_some()) else {
        if let Some(lock) = marked_lock {
            display_fence::clear_uncertainty(lock);
        }
        return reject("Vibeshine could not start the session request.\n");
    };
    if let (Some(context), Some(lock)) = (borrow, marked_lock) {
        return client.relay_borrow(Some(worker), context, lock);
    }
    client.relay_worker(worker, &request, marked_lock)
}

pub fn run() -> i32 {
    // The file capability is permitted-only. Reject any broader, partial, or
    // effective/inheritable entry context rather than normalizing it after the dynamic loader has
    // already run.
    let startup = capabilities::require_only_permitted(
        CapabilitySet::KILL | CapabilitySet::SETGID | CapabilitySet::SETUID,
    )
    .and_then(|()| capabilities::require_empty_ambient())
    .and_then(|()| capabilities::set_no_new_privileges());
    if startup.is_err() {
        return 126;
    }
    if std::env::args_os().len() != 1 {
        return 2;
    }
    if !Uid::current().is_root() || !Uid::effective().is_root() {
        return 126;
    }
    let Ok(Some(service)) = User::from_name("vibeshine") else {
        return 126;
    };
    if !is_peer_authorized(stdin(), service.uid, service.gid) {
        print_error(b"vibeshine-session-broker: rejected unauthorized peer\n");
        return 126;
    }
    if set_signal_handlers(&[Signal::SIGPIPE], SigHandler::SigIgn).is_err() {
        return 126;
    }
    serve(stdin(), service.gid.as_raw())
}

#[cfg(test)]
mod tests {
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
}
