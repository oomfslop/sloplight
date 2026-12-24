//! Relays the output of a worker to the client, and ends the worker with the client, the session
//! or its deadline

use std::io::{IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::process::ExitStatus;
use std::thread::sleep;
use std::time::{Duration, Instant};

use nix::sys::socket::{getsockopt, sockopt};
use rustix::fs::{FileType, fstat};
use rustix::io::Errno;
use rustix::net::{
    self, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags,
};
use rustix::process::{Pid, Signal, kill_process, kill_process_group};

use super::identity::SessionIdentity;
use super::request::Request;
use crate::capabilities::{CapabilitySet, set_effective};
use crate::display_fence::{clear_uncertainty, encode_identity, poison};
use crate::process::{get_exit_code, poll, reap_until, try_reap, watch_input};
use crate::protocol::{
    BORROW_ACKNOWLEDGED, BORROW_RELEASE, BORROW_RELEASED, COMPLETION_UNKNOWN, EXIT, Header,
    OUTPUT_CHUNK, STDERR, STDOUT,
};

pub struct Worker {
    pub pid: Pid,
    pub output: OwnedFd,
    pub error_output: OwnedFd,
    /// Gets a byte if the worker ends without executing anything
    pub refusal: OwnedFd,
}

/// The connection of a client, whose session has to stay the current one
pub struct Client<'a> {
    pub socket: BorrowedFd<'a>,
    pub identity: &'a SessionIdentity,
    pub service_gid: u32,
}

/// Whether the client took the frame. One that doesn't read is waited for only while it's wanted.
pub fn send_frame(
    socket: BorrowedFd,
    kind: u16,
    generation: u64,
    status: i32,
    payload: &[u8],
    is_wanted: impl Fn() -> bool,
) -> bool {
    if payload.len() > OUTPUT_CHUNK {
        return false;
    }
    let header = Header {
        kind,
        payload_length: payload.len() as u32,
        generation,
        status,
        ..Header::default()
    }
    .encode();
    loop {
        let sent = net::sendmsg(
            socket,
            &[IoSlice::new(&header), IoSlice::new(payload)],
            &mut SendAncillaryBuffer::default(),
            SendFlags::NOSIGNAL | SendFlags::DONTWAIT,
        );
        match sent {
            Ok(length) => return length == header.len() + payload.len(),
            Err(Errno::INTR) => continue,
            Err(Errno::AGAIN) if is_wanted() => {}
            Err(_) => return false,
        }
        let mut watched = [libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLOUT | libc::POLLRDHUP,
            revents: 0,
        }];
        let closed = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL | libc::POLLRDHUP;
        if poll(&mut watched, 200).is_err() || watched[0].revents & closed != 0 {
            return false;
        }
    }
}

/// How long the client may take to read a frame that nothing else bounds
pub fn start_send_deadline() -> impl Fn() -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    move || Instant::now() < deadline
}

fn signal_worker(worker: Pid, is_group: bool, signal: Signal) -> bool {
    if set_effective(CapabilitySet::KILL).is_err() {
        return false;
    }
    let result = if is_group {
        kill_process_group(worker, signal)
    } else {
        kill_process(worker, signal)
    };
    set_effective(CapabilitySet::empty()).is_ok() && matches!(result, Ok(()) | Err(Errno::SRCH))
}

fn kill_worker(worker: Pid) -> Option<ExitStatus> {
    signal_worker(worker, true, Signal::KILL);
    signal_worker(worker, false, Signal::KILL);
    reap_until(worker, Instant::now() + Duration::from_secs(1))
}

/// The worker has already changed to the selected session UID. CAP_KILL is therefore the broker
/// supervisor's only capability beyond SETUID/SETGID, and is required solely to cancel this direct
/// descendant on disconnect or generation change. The worker never keeps it.
fn terminate_worker(worker: Pid) -> Option<ExitStatus> {
    if !signal_worker(worker, false, Signal::TERM) {
        return None;
    }
    for _ in 0..240 {
        match try_reap(worker) {
            Ok(Some(status)) => return Some(status),
            Ok(None) => sleep(Duration::from_millis(50)),
            Err(_) => break,
        }
    }
    kill_worker(worker)
}

/// Whether the client can still receive. None if the output is at its end.
fn forward_output(
    client: &Client,
    output: BorrowedFd,
    kind: u16,
    is_wanted: impl Fn() -> bool,
) -> Option<bool> {
    let mut buffer = [0; OUTPUT_CHUNK];
    match rustix::io::read(output, &mut buffer) {
        Ok(0) => None,
        Ok(length) => Some(send_frame(
            client.socket,
            kind,
            client.identity.generation,
            0,
            &buffer[..length],
            || is_wanted() && client.is_session_current(),
        )),
        Err(error) => Some(matches!(error, Errno::AGAIN | Errno::INTR)),
    }
}

impl Client<'_> {
    fn is_session_current(&self) -> bool {
        SessionIdentity::load(self.service_gid, self.identity.generation).as_ref()
            == Some(self.identity)
    }

    /// `mutation_lock` is that of a mutation of the display that this worker does
    pub fn relay_worker(
        &self,
        worker: Worker,
        request: &Request,
        mutation_lock: Option<BorrowedFd>,
    ) -> i32 {
        let started = Instant::now();
        let has_deadline = request.has_bounded_reply();
        let is_late = || has_deadline && started.elapsed() >= Duration::from_secs(5);
        let mut checked = started;
        let mut outputs = [
            (STDOUT, Some(worker.output)),
            (STDERR, Some(worker.error_output)),
        ];
        let mut status = None;
        let mut cancellation = None;
        let mut is_connected = true;
        while is_connected
            && (status.is_none() || outputs.iter().any(|(_, output)| output.is_some()))
        {
            // KScreen requests are cancelled and reaped by the broker before reporting exit.
            if is_late() {
                cancellation = Some("Vibeshine display helper timed out; request cancelled.\n");
                break;
            }
            if checked.elapsed() >= Duration::from_millis(250) {
                if !self.is_session_current() {
                    cancellation = Some("Vibeshine session changed; request cancelled.\n");
                    break;
                }
                checked = Instant::now();
            }
            let [output, error_output] = &outputs;
            let mut watched = [
                watch_input(Some(self.socket.as_raw_fd())),
                watch_input(output.1.as_ref().map(AsRawFd::as_raw_fd)),
                watch_input(error_output.1.as_ref().map(AsRawFd::as_raw_fd)),
            ];
            if poll(&mut watched, 200).is_err() {
                is_connected = false;
                break;
            }
            let client_events = watched[0].revents;
            let closed = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL | libc::POLLRDHUP;
            // A client has nothing more to say
            if client_events & closed != 0
                || (client_events & libc::POLLIN != 0
                    && !matches!(
                        net::recv(self.socket, &mut [0; 1], RecvFlags::DONTWAIT),
                        Err(Errno::AGAIN | Errno::INTR)
                    ))
            {
                is_connected = false;
                break;
            }
            for ((kind, output), watched) in outputs.iter_mut().zip(&watched[1..]) {
                let is_ready =
                    watched.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0;
                if let Some(pipe) = output.as_ref().filter(|_| is_ready) {
                    match forward_output(self, pipe.as_fd(), *kind, || !is_late()) {
                        Some(true) => {}
                        Some(false) => {
                            is_connected = false;
                            break;
                        }
                        None => *output = None,
                    }
                }
            }
            if is_connected && status.is_none() {
                match try_reap(worker.pid) {
                    Ok(reaped) => status = reaped,
                    Err(_) => is_connected = false,
                }
            }
        }

        if status.is_none() {
            // KScreen has no application teardown to drain. Stop the entire helper group and reap
            // before acknowledging cancellation to the host, which holds the topology
            // serialization fence until that acknowledgement.
            status = if has_deadline {
                kill_worker(worker.pid)
            } else {
                terminate_worker(worker.pid)
            };
        }
        drop(outputs);
        // The display is as it was if the worker refused the request.
        if let Some(lock) = mutation_lock
            && rustix::io::read(&worker.refusal, &mut [0; 1]) == Ok(1)
        {
            clear_uncertainty(lock);
        }
        if !is_connected {
            return 126;
        }
        // A failed reap must never look like completion. Closing the connection makes session-exec
        // report unknown completion and the host fail closed.
        let Some(status) = status else {
            return COMPLETION_UNKNOWN;
        };
        // A killed Wayland/D-Bus client cannot retract a mutation already delivered to KWin.
        // Reaping the client proves only process completion.
        let is_unknown =
            mutation_lock.is_some() && (cancellation.is_some() || status.code().is_none());
        let mut code = if is_unknown {
            COMPLETION_UNKNOWN
        } else if cancellation.is_some() {
            126
        } else {
            get_exit_code(status)
        };
        // The helper's clean result is known before retiring the durable marker. A failed clear is
        // reported as unknown; the on-disk state remains either sticky (safe denial) or empty
        // after a confirmed clean operation.
        if code == 0 && mutation_lock.is_some_and(|lock| !clear_uncertainty(lock)) {
            code = COMPLETION_UNKNOWN;
        }
        let generation = self.identity.generation;
        let is_wanted = start_send_deadline();
        if let Some(reason) = cancellation {
            let reason = reason.as_bytes();
            send_frame(self.socket, STDERR, generation, 0, reason, &is_wanted);
        }
        send_frame(self.socket, EXIT, generation, code, &[], is_wanted);
        code
    }

    fn send_borrow_acknowledgement(&self, token: &[u8; 40], resources: &[BorrowedFd]) -> bool {
        let header = Header {
            kind: BORROW_ACKNOWLEDGED,
            payload_length: token.len() as u32,
            generation: self.identity.generation,
            ..Header::default()
        }
        .encode();
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        control.push(SendAncillaryMessage::ScmRights(resources))
            && net::sendmsg(
                self.socket,
                &[IoSlice::new(&header), IoSlice::new(token)],
                &mut control,
                SendFlags::NOSIGNAL | SendFlags::DONTWAIT,
            ) == Ok(header.len() + token.len())
    }

    /// Whether the display helper has published the connection that owns its inhibition
    fn receive_borrowed_resource(&self, output: BorrowedFd, context: &[u8; 32]) -> Option<OwnedFd> {
        let mut ready = [0; 36];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let message = net::recvmsg(
            output,
            &mut [IoSliceMut::new(&mut ready)],
            &mut control,
            RecvFlags::DONTWAIT | RecvFlags::CMSG_CLOEXEC,
        )
        .ok()?;
        let mut resources: Vec<OwnedFd> = control
            .drain()
            .filter_map(|message| match message {
                RecvAncillaryMessage::ScmRights(resources) => Some(resources),
                _ => None,
            })
            .flatten()
            .collect();
        let resource = resources.pop()?;
        let is_socket = fstat(&resource)
            .is_ok_and(|status| FileType::from_raw_mode(status.st_mode) == FileType::Socket);
        let is_owned = getsockopt(&resource, sockopt::PeerCredentials)
            .is_ok_and(|peer| peer.uid() == self.identity.uid);
        (resources.is_empty()
            && is_socket
            && is_owned
            && message.bytes == ready.len()
            && !message
                .flags
                .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC)
            && ready.strip_prefix(b"B2:") == Some(&[&context[..], b"\n"].concat())
            && self.is_session_current())
        .then_some(resource)
    }

    /// The status of an exact release of this borrow. Stale/foreign context messages never revoke
    /// this live context.
    fn receive_release(&self, token: &[u8; 40]) -> Result<Option<i32>, ()> {
        let mut packet = [0; Header::SIZE + 40];
        let Ok(message) = net::recvmsg(
            self.socket,
            &mut [IoSliceMut::new(&mut packet)],
            &mut RecvAncillaryBuffer::default(),
            RecvFlags::DONTWAIT,
        ) else {
            return Ok(None);
        };
        if message.bytes == 0 {
            return Err(());
        }
        Ok(Header::split(&packet[..message.bytes])
            .filter(|(header, payload)| {
                !message
                    .flags
                    .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC)
                    && header.kind == BORROW_RELEASE
                    && header.generation == self.identity.generation
                    && header.argument_count == 0
                    && payload == token
            })
            .map(|(header, _)| header.status))
    }

    /// One authenticated connection owns exactly one immutable generation/context. No RELEASE can
    /// name another connection. Without a worker the client does a mutation on its own.
    pub fn relay_borrow(
        &self,
        worker: Option<Worker>,
        context: &[u8; 32],
        mutation_lock: BorrowedFd,
    ) -> i32 {
        let token = encode_identity(context);
        let mut resource = None;
        let mut is_acknowledged = worker.is_none();
        if is_acknowledged
            && (!self.is_session_current()
                || !self.send_borrow_acknowledgement(&token, &[mutation_lock]))
        {
            return COMPLETION_UNKNOWN;
        }
        let (pid, output, mut error_output) = match worker {
            Some(worker) => (
                Some(worker.pid),
                Some(worker.output),
                Some(worker.error_output),
            ),
            None => (None, None, None),
        };
        let started = Instant::now();
        let mut checked = started;
        let mut release = None;
        let mut status = None;
        let mut was_published = false;
        while release.is_none() {
            if !is_acknowledged && started.elapsed() > Duration::from_secs(15) {
                break;
            }
            if checked.elapsed() >= Duration::from_millis(250) {
                if !self.is_session_current() {
                    break;
                }
                checked = Instant::now();
            }
            let mut watched = [
                watch_input(Some(self.socket.as_raw_fd())),
                watch_input(output.as_ref().map(AsRawFd::as_raw_fd)),
                watch_input(error_output.as_ref().map(AsRawFd::as_raw_fd)),
            ];
            if poll(&mut watched, 100).is_err() {
                break;
            }
            let [client_events, output_events, error_events] =
                watched.map(|watched| watched.revents);
            if client_events & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                break;
            }
            if client_events & libc::POLLIN != 0 {
                let Ok(received) = self.receive_release(&token) else {
                    break;
                };
                release = received.filter(|status| {
                    *status == 0 || (pid.is_none() && *status == COMPLETION_UNKNOWN)
                });
            }
            let ready = libc::POLLIN | libc::POLLHUP | libc::POLLERR;
            if let Some(pipe) = error_output.as_ref().filter(|_| error_events & ready != 0) {
                match forward_output(self, pipe.as_fd(), STDERR, start_send_deadline()) {
                    Some(true) => {}
                    Some(false) => break,
                    None => error_output = None,
                }
            }
            if let Some(output) = output.as_ref().filter(|_| output_events & ready != 0) {
                if is_acknowledged {
                    break;
                }
                resource = self.receive_borrowed_resource(output.as_fd(), context);
                let Some(resource) = &resource else {
                    break;
                };
                was_published = true;
                if !self.send_borrow_acknowledgement(&token, &[mutation_lock, resource.as_fd()]) {
                    break;
                }
                is_acknowledged = true;
            }
            if let Some(pid) = pid
                && let Ok(Some(reaped)) = try_reap(pid)
            {
                status = Some(reaped);
                break;
            }
        }

        let mut is_clean = is_acknowledged && release == Some(0);
        if let Some(pid) = pid {
            if status.is_none() {
                status = try_reap(pid).ok().flatten();
            }
            if status.is_none() {
                // Only an exact authenticated host RELEASE permits the helper to release its
                // native inhibitor. Unknown completion kills without running cleanup; the host
                // owns the duplicate bus connection through its retained captures.
                is_clean = is_clean
                    && output
                        .as_ref()
                        .is_some_and(|output| rustix::io::write(output, b"R") == Ok(1));
                if is_clean {
                    status = reap_until(pid, Instant::now() + Duration::from_secs(3));
                }
                if status.is_none() {
                    status = kill_worker(pid);
                    is_clean = false;
                }
            }
            is_clean = is_clean && status.and_then(|status| status.code()) == Some(0);
        }
        drop((resource, output, error_output));
        let generation = self.identity.generation;
        if !is_acknowledged
            && !was_published
            && status.and_then(|status| status.code()) == Some(126)
        {
            // The producer confirmed it exited before publishing or ACKing a native resource, so
            // the write-ahead marker can be retired safely.
            clear_uncertainty(mutation_lock);
            send_frame(
                self.socket,
                EXIT,
                generation,
                126,
                &[],
                start_send_deadline(),
            );
            return 126;
        }
        if is_clean {
            // Report uncertainty if retiring the write-ahead record cannot be confirmed, even
            // though the native release itself completed cleanly.
            is_clean = clear_uncertainty(mutation_lock);
        } else if pid.is_some() {
            poison(mutation_lock);
        }
        let code = if is_clean { 0 } else { COMPLETION_UNKNOWN };
        if release.is_some() {
            send_frame(
                self.socket,
                BORROW_RELEASED,
                generation,
                code,
                &token,
                start_send_deadline(),
            );
        }
        code
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use rustix::net::{AddressFamily, SocketFlags, SocketType};

    use super::*;

    #[test]
    fn a_client_that_does_not_read_cannot_hold_the_broker() {
        let (socket, client) = net::socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        let send = |is_wanted: &dyn Fn() -> bool| {
            send_frame(socket.as_fd(), STDERR, 42, 0, &[0; OUTPUT_CHUNK], is_wanted)
        };
        while send(&|| false) {}
        let checks = Cell::new(0);
        assert!(!send(&|| checks.replace(checks.get() + 1) < 2));
        assert_eq!(checks.get(), 3);
        // It gets the frame if it reads in time
        assert!(send(&|| net::recv(
            &client,
            &mut [0; 1],
            RecvFlags::empty()
        )
        .is_ok()));
        drop(client);
        assert!(!send(&|| true));
    }
}
