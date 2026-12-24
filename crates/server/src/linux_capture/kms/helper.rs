//! Client of the restricted helper that reads framebuffers where the host has no capability

use std::ffi::CStr;
use std::fs;
use std::io::{self, ErrorKind};
use std::mem::{self, MaybeUninit};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{ptr, thread};

use super::super::wayland::poll;
use super::uapi::{self, WaitPresent};

const HELPER: &CStr = c"/opt/vibeshine-private-display/current/bin/vibeshine-kms-capture";
const HELPER_SOCKET: RawFd = 3;
const MAGIC: u32 = 0x564b_4350;
const VERSION: u16 = 1;
const MAX_FDS: usize = 8;

const OPEN: u16 = 1;
const FRAMEBUFFER: u16 = 2;
const WAIT: u16 = 3;
const FRAME: u16 = 4;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Request {
    magic: u32,
    version: u16,
    operation: u16,
    card_major: u32,
    card_minor: u32,
    crtc_id: u32,
    plane_id: u32,
    fb_id: u32,
    timeout_ms: u32,
    sequence: u64,
    reserved: [u64; 2],
}

/// The descriptors of the frame are indices of the received ones
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Response {
    magic: u32,
    version: u16,
    operation: u16,
    error: i32,
    fd_count: u32,
    frame: uapi::Frame,
    presentation: WaitPresent,
}

const _: () = assert!(size_of::<Request>() == 56);
const _: () = assert!(size_of::<Response>() == 216);

/// A framebuffer or presentation, with the descriptors it owns
pub(super) struct ExportedFrame {
    pub(super) frame: uapi::Frame,
    pub(super) dma_bufs: [Option<OwnedFd>; 4],
    pub(super) sync_files: [Option<OwnedFd>; 4],
}

/// Whether the helper is a file only root can replace, with just the capability it needs
fn is_helper_trusted() -> bool {
    let Ok(resolved) = fs::canonicalize(Path::new(std::ffi::OsStr::from_bytes(HELPER.to_bytes())))
    else {
        return false;
    };
    for path in resolved.ancestors() {
        let Ok(metadata) = fs::symlink_metadata(path) else {
            return false;
        };
        let is_expected_type = if path == resolved {
            metadata.is_file()
        } else {
            metadata.is_dir()
        };
        if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 || !is_expected_type {
            return false;
        }
    }
    let Ok(path) = std::ffi::CString::new(resolved.as_os_str().as_bytes()) else {
        return false;
    };
    let mut capabilities = [0u8; 32];
    let length = unsafe {
        libc::getxattr(
            path.as_ptr(),
            c"security.capability".as_ptr(),
            capabilities.as_mut_ptr().cast(),
            capabilities.len(),
        )
    };
    // vfs_cap_data revision 2: permitted CAP_SYS_ADMIN, nothing inheritable or effective
    let expected = [0x0200_0000u32, 1 << 21, 0, 0, 0].map(u32::to_le_bytes);
    usize::try_from(length).is_ok_and(|length| capabilities[..length] == *expected.as_flattened())
}

/// Starts the helper with nothing but one end of its socket
fn spawn_helper(socket: BorrowedFd) -> io::Result<libc::pid_t> {
    fn check(result: i32) -> io::Result<()> {
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(result))
        }
    }

    struct Actions(libc::posix_spawn_file_actions_t);
    impl Drop for Actions {
        fn drop(&mut self) {
            unsafe { libc::posix_spawn_file_actions_destroy(&mut self.0) };
        }
    }
    struct Attributes(libc::posix_spawnattr_t);
    impl Drop for Attributes {
        fn drop(&mut self) {
            unsafe { libc::posix_spawnattr_destroy(&mut self.0) };
        }
    }

    unsafe {
        let mut actions = MaybeUninit::uninit();
        check(libc::posix_spawn_file_actions_init(actions.as_mut_ptr()))?;
        let mut actions = Actions(actions.assume_init());
        let mut attributes = MaybeUninit::uninit();
        check(libc::posix_spawnattr_init(attributes.as_mut_ptr()))?;
        let mut attributes = Attributes(attributes.assume_init());

        let actions = &mut actions.0;
        let null = c"/dev/null".as_ptr();
        check(libc::posix_spawn_file_actions_adddup2(
            actions,
            socket.as_raw_fd(),
            HELPER_SOCKET,
        ))?;
        check(libc::posix_spawn_file_actions_addclosefrom_np(
            actions,
            HELPER_SOCKET + 1,
        ))?;
        check(libc::posix_spawn_file_actions_addopen(
            actions,
            0,
            null,
            libc::O_RDONLY,
            0,
        ))?;
        check(libc::posix_spawn_file_actions_addopen(
            actions,
            1,
            null,
            libc::O_WRONLY,
            0,
        ))?;

        let mut mask = MaybeUninit::uninit();
        libc::sigemptyset(mask.as_mut_ptr());
        let mask = mask.assume_init();
        let mut defaults = mask;
        for signal in [
            libc::SIGTERM,
            libc::SIGINT,
            libc::SIGHUP,
            libc::SIGPIPE,
            libc::SIGCHLD,
        ] {
            libc::sigaddset(&mut defaults, signal);
        }
        check(libc::posix_spawnattr_setsigmask(&mut attributes.0, &mask))?;
        check(libc::posix_spawnattr_setsigdefault(
            &mut attributes.0,
            &defaults,
        ))?;
        let flags = libc::POSIX_SPAWN_SETSIGMASK | libc::POSIX_SPAWN_SETSIGDEF;
        check(libc::posix_spawnattr_setflags(
            &mut attributes.0,
            flags as libc::c_short,
        ))?;

        let arguments = [HELPER.as_ptr().cast_mut(), ptr::null_mut()];
        let environment = [
            c"PATH=/usr/bin:/bin".as_ptr().cast_mut(),
            c"LC_ALL=C".as_ptr().cast_mut(),
            ptr::null_mut(),
        ];
        let mut child = -1;
        check(libc::posix_spawn(
            &mut child,
            HELPER.as_ptr(),
            actions,
            &attributes.0,
            arguments.as_ptr(),
            environment.as_ptr(),
        ))?;
        Ok(child)
    }
}

/// Whether the child is gone
fn reap(child: libc::pid_t, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let waited = unsafe { libc::waitpid(child, ptr::null_mut(), libc::WNOHANG) };
        if waited == child
            || (waited < 0 && io::Error::last_os_error().kind() != ErrorKind::Interrupted)
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

struct Child(libc::pid_t);

impl Drop for Child {
    fn drop(&mut self) {
        let child = self.0;
        if reap(child, Duration::from_millis(100)) {
            return;
        }
        unsafe { libc::kill(child, libc::SIGTERM) };
        if reap(child, Duration::from_millis(100)) {
            return;
        }
        unsafe { libc::kill(child, libc::SIGKILL) };
        if !reap(child, Duration::from_millis(500)) {
            // A wedged driver must not block the capture
            let _ = thread::Builder::new().spawn(move || {
                while unsafe { libc::waitpid(child, ptr::null_mut(), 0) } < 0
                    && io::Error::last_os_error().kind() == ErrorKind::Interrupted
                {}
            });
        }
    }
}

fn is_valid(request: &Request) -> bool {
    match request.operation {
        OPEN => request.card_major != 0,
        FRAMEBUFFER => request.crtc_id != 0 && request.plane_id != 0 && request.fb_id != 0,
        WAIT => request.crtc_id != 0 && request.timeout_ms <= uapi::MAX_TIMEOUT_MS,
        _ => request.crtc_id != 0,
    }
}

fn is_valid_frame(frame: &uapi::Frame, request: &Request) -> bool {
    let is_framebuffer = request.operation == FRAMEBUFFER;
    if frame.abi_version != uapi::ABI_VERSION
        || frame.crtc_id != request.crtc_id
        || frame.reserved_u32 != 0
        || frame.reserved != [0; 4]
    {
        return false;
    }
    match frame.flags {
        uapi::FRAME_EMPTY if !is_framebuffer => {
            if frame.width != 0
                || frame.height != 0
                || frame.fourcc != 0
                || frame.modifier != 0
                || frame.plane_count != 0
            {
                return false;
            }
        }
        uapi::FRAME_READY => {
            if !(1..=32768).contains(&frame.width)
                || !(1..=32768).contains(&frame.height)
                || frame.fourcc == 0
                || !(1..=4).contains(&frame.plane_count)
                || (!is_framebuffer && (frame.sequence == 0 || frame.timestamp_ns == 0))
            {
                return false;
            }
        }
        _ => return false,
    }
    if is_framebuffer && (frame.sequence != 0 || frame.timestamp_ns != 0) {
        return false;
    }
    (0..4).all(|plane| {
        let (dma_buf, sync_file) = (frame.dma_buf_fds[plane], frame.sync_file_fds[plane]);
        if plane < frame.plane_count as usize {
            dma_buf >= 0
                && sync_file >= -1
                && frame.pitches[plane] != 0
                && !(is_framebuffer && sync_file != -1)
        } else {
            dma_buf == -1
                && sync_file == -1
                && frame.pitches[plane] == 0
                && frame.offsets[plane] == 0
        }
    })
}

/// Receives one response with its descriptors
fn receive(socket: &OwnedFd) -> io::Result<(Response, Vec<OwnedFd>)> {
    let protocol_error = || io::Error::from_raw_os_error(libc::EPROTO);
    let mut response = Response::default();
    // u64 for the alignment of cmsghdr
    let mut control =
        [0u64; unsafe { libc::CMSG_SPACE((4 * MAX_FDS) as u32) as usize }.div_ceil(8)];
    let mut data = libc::iovec {
        iov_base: (&raw mut response).cast(),
        iov_len: size_of::<Response>(),
    };
    let mut message: libc::msghdr = unsafe { mem::zeroed() };
    message.msg_iov = &mut data;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = unsafe { libc::CMSG_SPACE((4 * MAX_FDS) as u32) } as _;
    let received = loop {
        let flags = libc::MSG_CMSG_CLOEXEC | libc::MSG_DONTWAIT;
        let received = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut message, flags) };
        if received >= 0 {
            break received as usize;
        }
        let error = io::Error::last_os_error();
        if error.kind() != ErrorKind::Interrupted {
            return Err(error);
        }
    };

    let mut fds = Vec::new();
    let mut is_valid = true;
    let mut header = unsafe { libc::CMSG_FIRSTHDR(&message) };
    while let Some(control) = unsafe { header.as_ref() } {
        let length = (control.cmsg_len as usize)
            .checked_sub(unsafe { libc::CMSG_LEN(0) } as usize)
            .filter(|length| length % size_of::<RawFd>() == 0);
        match (control.cmsg_level, control.cmsg_type, length) {
            (libc::SOL_SOCKET, libc::SCM_RIGHTS, Some(length)) => {
                let received = unsafe { libc::CMSG_DATA(header) }.cast::<RawFd>();
                fds.extend((0..length / size_of::<RawFd>()).map(|index| unsafe {
                    OwnedFd::from_raw_fd(received.add(index).read_unaligned())
                }));
            }
            _ => is_valid = false,
        }
        header = unsafe { libc::CMSG_NXTHDR(&message, header) };
    }
    if !is_valid
        || received != size_of::<Response>()
        || message.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0
        || fds.len() > MAX_FDS
        || fds.len() != response.fd_count as usize
    {
        return Err(protocol_error());
    }
    Ok((response, fds))
}

fn exchange(socket: &OwnedFd, request: &Request) -> io::Result<(Response, Vec<OwnedFd>)> {
    let sent = loop {
        let flags = libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT;
        let data = ptr::from_ref(request).cast();
        let sent = unsafe { libc::send(socket.as_raw_fd(), data, size_of::<Request>(), flags) };
        if sent >= 0 {
            break sent as usize;
        }
        let error = io::Error::last_os_error();
        if error.kind() != ErrorKind::Interrupted {
            return Err(error);
        }
    };
    if sent != size_of::<Request>() {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    let deadline = Instant::now() + Duration::from_millis(u64::from(request.timeout_ms) + 1500);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        let ready = poll(socket, libc::POLLIN, Some(remaining))?;
        if ready & libc::POLLIN != 0 {
            break;
        }
        if ready != 0 {
            return Err(ErrorKind::ConnectionReset.into());
        }
    }
    let (response, fds) = receive(socket)?;
    if response.magic != MAGIC
        || response.version != VERSION
        || response.operation != request.operation
        || !(0..=4095).contains(&response.error)
    {
        return Err(io::Error::from_raw_os_error(libc::EPROTO));
    }
    Ok((response, fds))
}

pub(super) struct Helper {
    /// None once the helper broke the protocol
    socket: Mutex<Option<OwnedFd>>,
    /// Ends after its socket
    _child: Child,
}

impl Helper {
    /// Binds a helper to the card of an open descriptor
    pub(super) fn open(card: BorrowedFd) -> io::Result<Self> {
        let mut attributes = MaybeUninit::<libc::stat>::uninit();
        if unsafe { libc::fstat(card.as_raw_fd(), attributes.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let attributes = unsafe { attributes.assume_init() };
        if attributes.st_mode & libc::S_IFMT != libc::S_IFCHR {
            return Err(ErrorKind::InvalidInput.into());
        }
        if !is_helper_trusted() {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let mut pair = [-1; 2];
        let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
        if unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, pair.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let [socket, theirs] = pair.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
        // Above the helper's socket, so that the file actions can't overwrite it
        let source =
            unsafe { libc::fcntl(theirs.as_raw_fd(), libc::F_DUPFD_CLOEXEC, HELPER_SOCKET + 1) };
        if source < 0 {
            return Err(io::Error::last_os_error());
        }
        drop(theirs);
        let source = unsafe { OwnedFd::from_raw_fd(source) };
        let child = Child(spawn_helper(unsafe {
            BorrowedFd::borrow_raw(source.as_raw_fd())
        })?);
        drop(source);
        let helper = Self {
            socket: Mutex::new(Some(socket)),
            _child: child,
        };
        helper.transact(Request {
            operation: OPEN,
            card_major: libc::major(attributes.st_rdev),
            card_minor: libc::minor(attributes.st_rdev),
            ..Request::default()
        })?;
        Ok(helper)
    }

    fn transact(&self, request: Request) -> io::Result<(Response, Vec<OwnedFd>)> {
        let request = Request {
            magic: MAGIC,
            version: VERSION,
            ..request
        };
        let mut guard = self.socket.lock().unwrap_or_else(PoisonError::into_inner);
        let socket = guard
            .as_ref()
            .ok_or(io::Error::from(ErrorKind::NotConnected))?;
        if !is_valid(&request) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let result = exchange(socket, &request).and_then(|(response, fds)| {
            let has_frame = response.error == 0 && matches!(request.operation, FRAMEBUFFER | FRAME);
            let has_presentation = response.error == 0 && request.operation == WAIT;
            let presentation = &response.presentation;
            let is_valid = if has_frame {
                is_valid_frame(&response.frame, &request)
            } else {
                fds.is_empty() && response.frame == uapi::Frame::default()
            } && if has_presentation {
                presentation.abi_version == uapi::ABI_VERSION
                    && presentation.crtc_id == request.crtc_id
                    && presentation.timeout_ms == request.timeout_ms
                    && presentation.reserved == [0; 2]
                    && presentation.flags
                        & !(uapi::PRESENT_CHANGED | uapi::PRESENT_TIMEOUT | uapi::PRESENT_PENDING)
                        == 0
            } else {
                *presentation == WaitPresent::default()
            };
            if !is_valid {
                return Err(io::Error::from_raw_os_error(libc::EPROTO));
            }
            Ok((response, fds))
        });
        match result {
            Ok((Response { error: 0, .. }, _)) => result,
            // The helper failed as the protocol has it, it can go on
            Ok((Response { error, .. }, _)) => Err(io::Error::from_raw_os_error(error)),
            Err(e) => {
                *guard = None;
                Err(e)
            }
        }
    }

    fn get_frame(&self, request: Request) -> io::Result<ExportedFrame> {
        let (response, fds) = self.transact(request)?;
        let mut fds: Vec<_> = fds.into_iter().map(Some).collect();
        let frame = response.frame;
        let mut is_valid = true;
        let mut take = |index: i32| {
            // -1 for none
            let index = usize::try_from(index).ok()?;
            let fd = fds.get_mut(index).and_then(Option::take);
            is_valid &= fd.is_some();
            fd
        };
        let mut exported = ExportedFrame {
            frame,
            dma_bufs: [const { None }; 4],
            sync_files: [const { None }; 4],
        };
        for plane in 0..4 {
            exported.dma_bufs[plane] = take(frame.dma_buf_fds[plane]);
            exported.sync_files[plane] = take(frame.sync_file_fds[plane]);
        }
        if !is_valid || fds.iter().any(Option::is_some) {
            *self.socket.lock().unwrap_or_else(PoisonError::into_inner) = None;
            return Err(io::Error::from_raw_os_error(libc::EPROTO));
        }
        Ok(exported)
    }

    pub(super) fn get_framebuffer(
        &self,
        plane_id: u32,
        crtc_id: u32,
        fb_id: u32,
    ) -> io::Result<ExportedFrame> {
        self.get_frame(Request {
            operation: FRAMEBUFFER,
            plane_id,
            crtc_id,
            fb_id,
            ..Request::default()
        })
    }

    pub(super) fn export_frame(&self, crtc_id: u32) -> io::Result<ExportedFrame> {
        self.get_frame(Request {
            operation: FRAME,
            crtc_id,
            ..Request::default()
        })
    }

    pub(super) fn wait(&self, request: &mut WaitPresent) -> io::Result<()> {
        let (response, _) = self.transact(Request {
            operation: WAIT,
            crtc_id: request.crtc_id,
            sequence: request.sequence,
            timeout_ms: request.timeout_ms,
            ..Request::default()
        })?;
        *request = response.presentation;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Read;

    use super::*;

    const CRTC: u32 = 4;

    fn create_response() -> Response {
        let mut frame = uapi::Frame {
            abi_version: uapi::ABI_VERSION,
            crtc_id: CRTC,
            sequence: 7,
            timestamp_ns: 123_456,
            flags: uapi::FRAME_READY,
            width: 3840,
            height: 2160,
            fourcc: u32::from_le_bytes(*b"XR30"),
            plane_count: 1,
            dma_buf_fds: [-1; 4],
            sync_file_fds: [-1; 4],
            ..uapi::Frame::default()
        };
        (frame.dma_buf_fds[0], frame.sync_file_fds[0]) = (0, 1);
        frame.pitches[0] = frame.width * 4;
        Response {
            magic: MAGIC,
            version: VERSION,
            operation: FRAME,
            fd_count: 2,
            frame,
            ..Response::default()
        }
    }

    /// Answers one request with copies of a descriptor, and `size` bytes of payload
    fn answer(socket: &OwnedFd, response: Response, fd: &OwnedFd, fd_count: usize, size: usize) {
        let mut request = Request::default();
        let length = unsafe {
            let data = (&raw mut request).cast();
            libc::recv(socket.as_raw_fd(), data, size_of::<Request>(), 0)
        };
        assert_eq!(length as usize, size_of::<Request>());
        assert_eq!((request.operation, request.crtc_id), (FRAME, CRTC));

        let mut payload = [0u8; size_of::<Response>() + 1];
        let mut control = [0u64; 16];
        unsafe {
            payload
                .as_mut_ptr()
                .cast::<Response>()
                .write_unaligned(response);
            let mut data = libc::iovec {
                iov_base: payload.as_mut_ptr().cast(),
                iov_len: size,
            };
            let mut message: libc::msghdr = mem::zeroed();
            message.msg_iov = &mut data;
            message.msg_iovlen = 1;
            if fd_count > 0 {
                message.msg_control = control.as_mut_ptr().cast();
                message.msg_controllen = libc::CMSG_SPACE(4 * fd_count as u32) as _;
                let header = libc::CMSG_FIRSTHDR(&message);
                (*header).cmsg_level = libc::SOL_SOCKET;
                (*header).cmsg_type = libc::SCM_RIGHTS;
                (*header).cmsg_len = libc::CMSG_LEN(4 * fd_count as u32) as _;
                for index in 0..fd_count {
                    let fds = libc::CMSG_DATA(header).cast::<RawFd>();
                    fds.add(index).write_unaligned(fd.as_raw_fd());
                }
            }
            let sent = libc::sendmsg(socket.as_raw_fd(), &message, libc::MSG_NOSIGNAL);
            assert_eq!(sent as usize, size);
        }
    }

    fn connect() -> (Helper, OwnedFd) {
        let mut pair = [-1; 2];
        let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
        let result = unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, pair.as_mut_ptr()) };
        assert_eq!(result, 0);
        let [socket, peer] = pair.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
        let helper = Helper {
            socket: Mutex::new(Some(socket)),
            // Nobody's child
            _child: Child(libc::pid_t::MAX),
        };
        (helper, peer)
    }

    /// Replies that the helper never sends must not leave their descriptors open
    #[test]
    fn rejects_malformed_replies() {
        type Mutate = fn(&mut Response);
        let size = size_of::<Response>();
        let cases: [(&str, Mutate, usize, usize); 17] = [
            ("magic", |r| r.magic ^= 1, 2, size),
            ("version", |r| r.version += 1, 2, size),
            ("operation", |r| r.operation = WAIT, 2, size),
            ("CRTC", |r| r.frame.crtc_id += 1, 2, size),
            ("width", |r| r.frame.width = 32769, 2, size),
            ("reserved field", |r| r.frame.reserved[0] = 1, 2, size),
            ("repeated index", |r| r.frame.sync_file_fds[0] = 0, 2, size),
            (
                "index out of range",
                |r| r.frame.sync_file_fds[0] = 2,
                2,
                size,
            ),
            ("negative index", |r| r.frame.sync_file_fds[0] = -2, 2, size),
            (
                "unused descriptor",
                |r| r.frame.sync_file_fds[0] = -1,
                2,
                size,
            ),
            ("announced a third", |r| r.fd_count = 3, 2, size),
            ("missing descriptor", |_| {}, 1, size),
            ("extra descriptor", |r| r.fd_count = 3, 3, size),
            ("too many descriptors", |r| r.fd_count = 16, 16, size),
            ("error with a frame", |r| r.error = libc::EIO, 2, size),
            ("short", |_| {}, 2, size - 1),
            ("long", |_| {}, 2, size + 1),
        ];
        for (name, mutate, fd_count, size) in cases {
            let (helper, peer) = connect();
            let (mut reader, writer) = io::pipe().unwrap();
            let mut response = create_response();
            mutate(&mut response);
            let error = thread::scope(|scope| {
                scope.spawn(|| answer(&peer, response, &writer.into(), fd_count, size));
                helper.export_frame(CRTC).err().expect(name)
            });
            assert_eq!(error.raw_os_error(), Some(libc::EPROTO), "{name}");
            let error = helper.export_frame(CRTC).err().expect(name);
            assert_eq!(error.kind(), ErrorKind::NotConnected, "{name}");
            // Ends only once every copy of the writer is closed
            let ready = poll(&reader, libc::POLLIN, Some(Duration::from_secs(1))).unwrap();
            assert_ne!(ready & libc::POLLHUP, 0, "{name}: leaked a descriptor");
            assert_eq!(reader.read(&mut [0]).unwrap(), 0, "{name}");
        }
    }

    #[test]
    fn exports_frames_after_a_recoverable_error() {
        let (helper, peer) = connect();
        let file: OwnedFd = File::open("/dev/null").unwrap().into();
        thread::scope(|scope| {
            scope.spawn(|| {
                let failed = Response {
                    error: libc::EAGAIN,
                    fd_count: 0,
                    frame: uapi::Frame::default(),
                    ..create_response()
                };
                answer(&peer, failed, &file, 0, size_of::<Response>());
                answer(&peer, create_response(), &file, 2, size_of::<Response>());
            });
            let error = helper.export_frame(CRTC).err().unwrap();
            assert_eq!(error.raw_os_error(), Some(libc::EAGAIN));
            let exported = helper.export_frame(CRTC).unwrap();
            assert_eq!(exported.frame, create_response().frame);
            for fds in [&exported.dma_bufs, &exported.sync_files] {
                let fd = fds[0].as_ref().unwrap().as_raw_fd();
                let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
                assert_eq!(flags, libc::FD_CLOEXEC);
                assert!(fds[1..].iter().all(Option::is_none));
            }
        });
    }
}
