//! Session helper processes on Linux: the machine broker's wake and inhibit leases, its
//! display borrow protocol and DPMS observation.

use std::collections::BTreeMap;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use log::error;

use crate::linux_display::{self, Mutation};

const SESSION_EXEC: &str = "/usr/libexec/vibeshine/vibeshine-session-exec";
const OBSERVER: &str = "/usr/libexec/vibeshine/vibeshine-display-observer";
const COMPLETION_UNKNOWN: i32 = 125;

pub fn is_machine_host() -> bool {
    std::env::var_os("VIBESHINE_MACHINE_HOST").is_some()
}

#[derive(Default)]
pub struct Reply {
    pub success: bool,
    pub completion_unknown: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Descriptors opened by C++ code (e.g. Boost.Asio sockets) lack CLOEXEC
pub fn prevent_descriptor_inheritance(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            libc::close_range(3, u32::MAX, libc::CLOSE_RANGE_CLOEXEC as i32);
            Ok(())
        })
    };
}

pub fn spawn(argv: &[&str], stderr: bool) -> std::io::Result<Child> {
    let mut command = Command::new(argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if stderr { Stdio::piped() } else { Stdio::null() });
    prevent_descriptor_inheritance(&mut command);
    command.spawn()
}

/// Collects the output and exit of a helper; past the deadline it's killed and its completion
/// is unknown. A brokered helper reports unknown completion with exit status 125.
pub fn communicate(mut child: Child, deadline: Instant, brokered: bool) -> Reply {
    let (send, receive) = mpsc::channel();
    for (index, pipe) in [
        child.stdout.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
        child.stderr.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .enumerate()
    {
        let send = send.clone();
        thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            let _ = send.send((index, bytes));
        });
    }
    let mut reply = Reply::default();
    let mut status = None;
    let mut pending = 2;
    while pending > 0 {
        let Ok((index, bytes)) =
            receive.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        else {
            break;
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if index == 0 {
            reply.stdout = text;
        } else {
            reply.stderr = text;
        }
        pending -= 1;
    }
    while pending == 0 && Instant::now() < deadline {
        match child.try_wait() {
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Ok(Some(exited)) => {
                status = Some(exited);
                break;
            }
            Err(_) => break,
        }
    }
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        if !reply.stderr.is_empty() {
            reply.stderr.push_str(": ");
        }
        reply.stderr.push_str("Operation was cancelled (display helper reply timed out)");
        reply.completion_unknown = true;
        return reply;
    };
    reply.completion_unknown =
        status.code().is_none() || (brokered && status.code() == Some(COMPLETION_UNKNOWN));
    reply.success = status.success();
    reply
}

fn poll_fd(fd: RawFd, events: i16, timeout_ms: i32) -> Option<i16> {
    let mut watched = libc::pollfd { fd, events, revents: 0 };
    match unsafe { libc::poll(&mut watched, 1, timeout_ms) } {
        result if result > 0 => Some(watched.revents),
        0 => Some(0),
        _ if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => Some(0),
        _ => None,
    }
}

/// A session helper owning its wake/inhibit for as long as it runs: after its READY byte it
/// writes nothing more, so readable stdout means its generation or bus went away.
pub struct HelperLease(Mutex<Child>);

impl HelperLease {
    fn alive(&self) -> bool {
        let child = self.0.lock().unwrap();
        let fd = child.stdout.as_ref().unwrap().as_raw_fd();
        poll_fd(fd, libc::POLLIN, 0) == Some(0)
    }
}

impl Drop for HelperLease {
    fn drop(&mut self) {
        let child = self.0.get_mut().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn start_ready(operation: &str) -> Option<HelperLease> {
    let lease = match spawn(&[SESSION_EXEC, operation], false) {
        Ok(child) => HelperLease(Mutex::new(child)),
        Err(e) => {
            error!("Linux display power: {e}");
            return None;
        }
    };
    let deadline = Instant::now() + Duration::from_secs(8);
    {
        let mut child = lease.0.lock().unwrap();
        let stdout = child.stdout.as_mut().unwrap();
        while Instant::now() < deadline {
            match poll_fd(stdout.as_raw_fd(), libc::POLLIN, 100) {
                None => break,
                Some(0) => continue,
                Some(revents) => {
                    let mut token = [0];
                    if revents & libc::POLLIN != 0
                        && matches!(stdout.read(&mut token), Ok(1))
                        && token[0] == b'R'
                    {
                        drop(child);
                        return Some(lease);
                    }
                    break;
                }
            }
        }
    }
    error!("Linux display power: session wake/inhibition did not become ready.");
    None
}

pub enum Hold {
    Noop,
    Helper(#[allow(dead_code)] Arc<HelperLease>),
    Borrow(Arc<BorrowLease>),
}

static SHARED_LEASE: Mutex<Weak<HelperLease>> = Mutex::new(Weak::new());

/// The wake and session inhibitor a pending launch carries into its capture; one broker
/// connection is shared by every owner, and each new launch wakes the outputs again.
pub fn acquire() -> Option<Hold> {
    // Admission is serialized before the display mutation gate, which refuses concurrent
    // callers rather than waiting for the first one to start the shared worker
    let mut shared = SHARED_LEASE.lock().unwrap();
    let _mutation = Mutation::begin()?;
    if !is_machine_host() {
        return Some(Hold::Noop);
    }
    if let Some(lease) = shared.upgrade() {
        if !lease.alive() {
            let replacement = start_ready("display-power")?;
            // Already active streams keep this owner, so the worker is swapped inside it
            std::mem::swap(
                &mut *lease.0.lock().unwrap(),
                &mut *replacement.0.lock().unwrap(),
            );
            return Some(Hold::Helper(lease));
        }
        start_ready("display-wake")?;
        return Some(Hold::Helper(lease));
    }
    let lease = start_ready("display-power").map(Arc::new);
    *shared = lease.as_ref().map_or_else(Weak::new, Arc::downgrade);
    lease.map(Hold::Helper)
}

/// Blocks idle screen-off, without waking outputs or inhibiting suspend, while a private
/// topology outlives its stream
pub fn retain_screen() -> Option<Hold> {
    if !is_machine_host() {
        return Some(Hold::Noop);
    }
    start_ready("display-retain").map(|lease| Hold::Helper(Arc::new(lease)))
}

pub fn acquire_broker_mutation() -> Option<Hold> {
    if !is_machine_host() {
        return Some(Hold::Noop);
    }
    BorrowLease::connect(true).map(Hold::Borrow)
}

pub fn set_broker_mutation_unknown(hold: &Hold) {
    if let Hold::Borrow(lease) = hold {
        lease.release_status.store(COMPLETION_UNKNOWN, Ordering::Release);
    }
}

pub fn acquire_borrow_inhibit() -> Option<Hold> {
    if !is_machine_host() {
        return Some(Hold::Noop);
    }
    static CURRENT: Mutex<Weak<BorrowLease>> = Mutex::new(Weak::new());
    let mut current = CURRENT.lock().unwrap();
    if let Some(lease) = current.upgrade() {
        return lease.alive().then_some(Hold::Borrow(lease));
    }
    let lease = BorrowLease::connect(false);
    *current = lease.as_ref().map_or_else(Weak::new, Arc::downgrade);
    lease.map(Hold::Borrow)
}

#[derive(Clone, Copy, Default, PartialEq)]
pub struct Dpms {
    pub known: bool,
    pub on: bool,
}

fn parse_output_name(name: &str) -> Option<&str> {
    (!name.is_empty()
        && name.len() <= 127
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-')))
    .then_some(name)
}

fn parse_dpms(fields: &str) -> Option<Dpms> {
    let (supported, mode) = fields.split_once('\t')?;
    let (supported, mode) = (supported.parse::<u32>().ok()?, mode.parse::<u32>().ok()?);
    (supported <= 1 && mode <= 3).then_some(Dpms {
        known: supported != 0,
        on: supported != 0 && mode == 0,
    })
}

fn get_observer_argv(watch: bool) -> Vec<&'static str> {
    match (is_machine_host(), watch) {
        (true, false) => vec![SESSION_EXEC, "display-observe"],
        (true, true) => vec![SESSION_EXEC, "display-observe-events"],
        (false, false) => vec![OBSERVER],
        (false, true) => vec![OBSERVER, "--watch"],
    }
}

/// The session compositor's DPMS states, without requesting a change
pub fn query_dpms(deadline: Instant) -> Option<BTreeMap<String, Dpms>> {
    let deadline = deadline.min(Instant::now() + Duration::from_secs(4));
    if deadline <= Instant::now() {
        return None;
    }
    let child = spawn(&get_observer_argv(false), false).ok()?;
    let reply = communicate(child, deadline, is_machine_host());
    if !reply.success || reply.stdout.len() > 12 * 1024 {
        return None;
    }
    let mut result = BTreeMap::new();
    for line in reply.stdout.lines() {
        let (name, fields) = line.split_once('\t')?;
        if result.len() >= 64 {
            return None;
        }
        result.insert(parse_output_name(name)?.to_owned(), parse_dpms(fields)?);
    }
    Some(result)
}

pub enum Observation {
    BaselineReady,
    Power(String, Dpms),
    Topology(String),
}

/// Subscribes once to the session's compositor events: the initial samples, READY, then
/// changes, until a callback or keep_running returns false
pub fn observe_events(
    mut on_event: impl FnMut(Observation) -> bool,
    keep_running: impl Fn() -> bool,
) {
    let Ok(child) = spawn(&get_observer_argv(true), false) else {
        return;
    };
    let subscription = HelperLease(Mutex::new(child));
    let mut child = subscription.0.lock().unwrap();
    let stdout = child.stdout.as_mut().unwrap();
    let startup_deadline = Instant::now() + Duration::from_secs(8);
    let mut ready = false;
    let mut pending = Vec::new();
    while keep_running() {
        if !ready && Instant::now() >= startup_deadline {
            return;
        }
        match poll_fd(stdout.as_raw_fd(), libc::POLLIN, 100) {
            None => return,
            Some(0) => continue,
            Some(revents) if revents & (libc::POLLERR | libc::POLLNVAL) != 0 => return,
            Some(_) => {}
        }
        let mut bytes = [0; 4096];
        let count = match stdout.read(&mut bytes) {
            Ok(0) => return,
            Ok(count) => count,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        pending.extend_from_slice(&bytes[..count]);
        while let Some(newline) = pending.iter().position(|&c| c == b'\n') {
            let line: Vec<u8> = pending.drain(..=newline).collect();
            let line = String::from_utf8_lossy(&line[..newline]).into_owned();
            let event = if line == "READY" {
                if ready {
                    return;
                }
                ready = true;
                Observation::BaselineReady
            } else {
                let Some((kind, rest)) = line.split_once('\t').filter(|(kind, rest)| {
                    kind.len() == 1 && !rest.is_empty()
                }) else {
                    return;
                };
                let (name, fields) = match rest.split_once('\t') {
                    Some((name, fields)) => (name, Some(fields)),
                    None => (rest, None),
                };
                let Some(name) = parse_output_name(name).map(str::to_owned) else {
                    return;
                };
                match (kind, fields) {
                    ("T", None) => Observation::Topology(name),
                    ("S", Some(fields)) => match parse_dpms(fields) {
                        Some(power) => Observation::Power(name, power),
                        None => return,
                    },
                    _ => return,
                }
            };
            if !on_event(event) {
                return;
            }
        }
        if pending.len() > 256 {
            return;
        }
    }
}

const PROTOCOL_MAGIC: u32 = 0x5653_4252;
const PROTOCOL_VERSION: u16 = 1;
const OUTPUT_CHUNK: usize = 16384;
const REQUEST: u16 = 1;
const STDERR: u16 = 3;
const EXIT: u16 = 4;
const BORROW_VERSION: u32 = 2;
const BORROW_ACK: u16 = 50;
const BORROW_RELEASE: u16 = 51;
const BORROW_RELEASED: u16 = 52;
const HEADER_SIZE: usize = 32;
const TOKEN_SIZE: usize = 40;

struct Header {
    magic: u32,
    version: u16,
    kind: u16,
    payload_length: u32,
    argument_count: u32,
    generation: u64,
    status: i32,
    reserved: u32,
}

impl Header {
    fn new(kind: u16, payload_length: usize, argument_count: u32, generation: u64, status: i32) -> Self {
        Self {
            magic: PROTOCOL_MAGIC,
            version: PROTOCOL_VERSION,
            kind,
            payload_length: payload_length as u32,
            argument_count,
            generation,
            status,
            reserved: 0,
        }
    }

    fn encode(&self) -> Vec<u8> {
        [
            &self.magic.to_ne_bytes()[..],
            &self.version.to_ne_bytes(),
            &self.kind.to_ne_bytes(),
            &self.payload_length.to_ne_bytes(),
            &self.argument_count.to_ne_bytes(),
            &self.generation.to_ne_bytes(),
            &self.status.to_ne_bytes(),
            &self.reserved.to_ne_bytes(),
        ]
        .concat()
    }

    fn decode(bytes: &[u8]) -> Self {
        let u32_at = |at: usize| u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
        let u16_at = |at: usize| u16::from_ne_bytes(bytes[at..at + 2].try_into().unwrap());
        Self {
            magic: u32_at(0),
            version: u16_at(4),
            kind: u16_at(6),
            payload_length: u32_at(8),
            argument_count: u32_at(12),
            generation: u64::from_ne_bytes(bytes[16..24].try_into().unwrap()),
            status: u32_at(24) as i32,
            reserved: u32_at(28),
        }
    }
}

fn wait_ready(fd: RawFd, events: i16, deadline: Instant) -> bool {
    while Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now()).as_millis().min(100) as i32;
        let mut watched = libc::pollfd { fd, events, revents: 0 };
        let result = unsafe { libc::poll(&mut watched, 1, left) };
        if result > 0 {
            return watched.revents & events != 0;
        }
        if result < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
    }
    false
}

fn would_block() -> bool {
    std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock
}

/// A generation-bound display borrow (inhibit) or mutation admission from the root session
/// broker. Its ACK carries the locked mutation marker (and the native inhibitor's health
/// channel for a borrow); an unconfirmed release fences display mutations for good.
pub struct BorrowLease {
    fd: OwnedFd,
    kernel_fd: AtomicI32,
    native_fd: AtomicI32,
    generation: u64,
    token: [u8; TOKEN_SIZE],
    mutation: bool,
    acknowledged: bool,
    release_status: AtomicI32,
}

impl BorrowLease {
    fn set_uncertain(&self) {
        // SCM_RIGHTS shares the exact locked open file description: a dead producer or an
        // unconfirmed RELEASE must not drop that kernel protection, so the descriptors are
        // deliberately kept until the process dies
        self.kernel_fd.store(-1, Ordering::Release);
        self.native_fd.store(-1, Ordering::Release);
        linux_display::fence_unknown_release();
    }

    fn send_frame(&self, kind: u16) -> bool {
        let mut frame = Header::new(
            kind,
            TOKEN_SIZE,
            0,
            self.generation,
            self.release_status.load(Ordering::Acquire),
        )
        .encode();
        frame.extend_from_slice(&self.token);
        let sent = unsafe {
            libc::send(
                self.fd.as_raw_fd(),
                frame.as_ptr().cast(),
                frame.len(),
                libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
            )
        };
        sent == frame.len() as isize
    }

    fn adopt_ack_descriptors(&mut self, descriptors: &mut Vec<RawFd>) {
        let is_marker = |fd: RawFd| {
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            (unsafe { libc::fstat(fd, &mut stat) }) == 0
                && stat.st_mode & libc::S_IFMT == libc::S_IFREG
                && stat.st_uid == 0
                && stat.st_nlink == 1
                && stat.st_mode & 0o777 == 0o600
        };
        let is_socket = |fd: RawFd| {
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            (unsafe { libc::fstat(fd, &mut stat) }) == 0 && stat.st_mode & libc::S_IFMT == libc::S_IFSOCK
        };
        if is_marker(descriptors[0]) && (self.mutation || is_socket(descriptors[1])) {
            self.kernel_fd.store(descriptors[0], Ordering::Release);
            if !self.mutation {
                self.native_fd.store(descriptors[1], Ordering::Release);
            }
            descriptors.clear();
        }
    }

    /// 1: the exact correlated reply, 0: an old or unsupported producer rejected the request
    /// before admission, -1: timeout, disconnect, malformed or unconfirmed completion
    fn receive(&mut self, kind: u16, deadline: Instant) -> i32 {
        let fd = self.fd.as_raw_fd();
        for _ in 0..32 {
            if !wait_ready(fd, libc::POLLIN, deadline) {
                break;
            }
            let mut buffer = vec![0u8; HEADER_SIZE + OUTPUT_CHUNK];
            let mut control = [0u64; 8];
            let mut vector = libc::iovec {
                iov_base: buffer.as_mut_ptr().cast(),
                iov_len: buffer.len(),
            };
            let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
            message.msg_iov = &mut vector;
            message.msg_iovlen = 1;
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen = std::mem::size_of_val(&control) as _;
            let n = unsafe {
                libc::recvmsg(fd, &mut message, libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC)
            };
            let mut descriptors = Vec::new();
            let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&message) };
            while !cmsg.is_null() {
                let header = unsafe { &*cmsg };
                if header.cmsg_level == libc::SOL_SOCKET && header.cmsg_type == libc::SCM_RIGHTS {
                    let data_length = header.cmsg_len as usize - unsafe { libc::CMSG_LEN(0) } as usize;
                    let data = unsafe { libc::CMSG_DATA(cmsg) }.cast::<RawFd>();
                    for i in 0..data_length / size_of::<RawFd>() {
                        descriptors.push(unsafe { data.add(i).read_unaligned() });
                    }
                }
                cmsg = unsafe { libc::CMSG_NXTHDR(&message, cmsg) };
            }
            let truncated = message.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0;
            let length = usize::try_from(n).unwrap_or(0);
            let header = (length >= HEADER_SIZE).then(|| Header::decode(&buffer));
            if kind == BORROW_ACK
                && header.as_ref().is_some_and(|header| header.kind == BORROW_ACK)
                && descriptors.len() == if self.mutation { 1 } else { 2 }
                && !truncated
            {
                self.adopt_ack_descriptors(&mut descriptors);
            }
            for &descriptor in &descriptors {
                unsafe { libc::close(descriptor) };
            }
            if kind == BORROW_ACK
                && self.kernel_fd.load(Ordering::Acquire) < 0
                && header.as_ref().is_some_and(|header| header.kind != EXIT && header.kind != STDERR)
            {
                return -1;
            }
            if !descriptors.is_empty() {
                return -1;
            }
            let Some(header) = header.filter(|_| !truncated) else {
                return -1;
            };
            let payload = length - HEADER_SIZE;
            if header.magic != PROTOCOL_MAGIC
                || header.version != PROTOCOL_VERSION
                || header.generation != self.generation
                || header.reserved != 0
                || header.argument_count != 0
                || header.payload_length as usize != payload
            {
                return -1;
            }
            if header.kind == STDERR && payload > 0 && header.status == 0 {
                continue;
            }
            if !self.acknowledged && header.kind == EXIT && payload == 0 && header.status == 126 {
                return 0;
            }
            if header.kind != kind || header.status != 0 || payload != TOKEN_SIZE {
                return -1;
            }
            let token = &buffer[HEADER_SIZE..HEADER_SIZE + TOKEN_SIZE];
            let version = |token: &[u8]| u32::from_ne_bytes(token[0..4].try_into().unwrap());
            let reserved = |token: &[u8]| u32::from_ne_bytes(token[4..8].try_into().unwrap());
            let matches = version(token) == BORROW_VERSION
                && version(&self.token) == BORROW_VERSION
                && reserved(token) == 0
                && reserved(&self.token) == 0
                && token[8..] == self.token[8..];
            return if matches { 1 } else { -1 };
        }
        -1
    }

    fn alive(&self) -> bool {
        let peek = |fd: RawFd| {
            let mut byte = 0u8;
            unsafe { libc::recv(fd, (&raw mut byte).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) }
        };
        let mut live = peek(self.fd.as_raw_fd()) < 0 && would_block();
        let native = self.native_fd.load(Ordering::Acquire);
        if live && native >= 0 {
            // The authenticated helper is the sole reader of the inhibitor's bus and reports
            // owner or policy loss on this channel; a queued reply isn't a failure
            let peeked = peek(native);
            live = peeked > 0 || (peeked < 0 && would_block());
        }
        if !live {
            self.set_uncertain();
        }
        live
    }

    fn connect(mutation: bool) -> Option<Arc<Self>> {
        let generation = std::env::var("VIBESHINE_SESSION_GENERATION")
            .ok()
            .filter(|text| text.bytes().all(|c| c.is_ascii_digit()))
            .and_then(|text| text.parse::<u64>().ok())
            .filter(|&generation| generation != 0)?;
        let mut entropy = [0u8; 16];
        let filled =
            unsafe { libc::getrandom(entropy.as_mut_ptr().cast(), entropy.len(), libc::GRND_NONBLOCK) };
        if filled != entropy.len() as isize {
            return None;
        }
        let context = hex::encode(entropy);

        let raw = unsafe {
            libc::socket(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                0,
            )
        };
        if raw < 0 {
            return None;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        address.sun_family = libc::AF_UNIX as _;
        for (target, &byte) in address
            .sun_path
            .iter_mut()
            .zip(b"/run/vibeshine/session-broker.sock")
        {
            *target = byte as _;
        }
        let connected = unsafe {
            libc::connect(
                raw,
                (&raw const address).cast(),
                size_of::<libc::sockaddr_un>() as _,
            )
        } == 0;
        if !connected
            && (std::io::Error::last_os_error().raw_os_error() != Some(libc::EINPROGRESS)
                || !wait_ready(raw, libc::POLLOUT, Instant::now() + Duration::from_secs(2)))
        {
            return None;
        }
        let mut socket_error = 0;
        let mut size = size_of::<i32>() as libc::socklen_t;
        let mut peer: libc::ucred = unsafe { std::mem::zeroed() };
        let mut peer_size = size_of::<libc::ucred>() as libc::socklen_t;
        if unsafe {
            libc::getsockopt(raw, libc::SOL_SOCKET, libc::SO_ERROR, (&raw mut socket_error).cast(), &mut size)
        } != 0
            || socket_error != 0
            || unsafe {
                libc::getsockopt(raw, libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut peer).cast(), &mut peer_size)
            } != 0
            || peer_size as usize != size_of::<libc::ucred>()
            || peer.pid <= 0
            || peer.uid != 0
            || peer.gid != 0
        {
            return None;
        }

        let mut token = [0u8; TOKEN_SIZE];
        token[0..4].copy_from_slice(&BORROW_VERSION.to_ne_bytes());
        token[8..].copy_from_slice(context.as_bytes());
        let mut lease = Self {
            fd,
            kernel_fd: AtomicI32::new(-1),
            native_fd: AtomicI32::new(-1),
            generation,
            token,
            mutation,
            acknowledged: false,
            release_status: AtomicI32::new(0),
        };
        let verb = if mutation { "display-mutation-v2" } else { "display-inhibit-v2" };
        let payload = format!("{verb}\0{context}\0");
        let mut frame = Header::new(REQUEST, payload.len(), 2, generation, 0).encode();
        frame.extend_from_slice(payload.as_bytes());
        let sent = unsafe {
            libc::send(raw, frame.as_ptr().cast(), frame.len(), libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT)
        };
        if sent != frame.len() as isize {
            return None;
        }
        match lease.receive(BORROW_ACK, Instant::now() + Duration::from_secs(16)) {
            1 => {
                lease.acknowledged = true;
                Some(Arc::new(lease))
            }
            0 => None,
            _ => {
                lease.set_uncertain();
                None
            }
        }
    }
}

impl Drop for BorrowLease {
    fn drop(&mut self) {
        if self.acknowledged
            && (!self.send_frame(BORROW_RELEASE)
                || self.receive(BORROW_RELEASED, Instant::now() + Duration::from_secs(4)) != 1)
        {
            self.set_uncertain();
        }
        for fd in [&self.native_fd, &self.kernel_fd] {
            let fd = fd.load(Ordering::Acquire);
            if fd >= 0 {
                unsafe { libc::close(fd) };
            }
        }
    }
}
