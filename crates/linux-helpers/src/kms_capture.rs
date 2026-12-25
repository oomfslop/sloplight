//! Restricted capture bridge. Only a root-owned vibeshine_drm device can be opened; no request
//! supplies a pathname, ioctl number, or caller-owned fd.

use std::fs;
use std::io::{self, IoSlice};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use nix::unistd::{Gid, Uid};
use rustix::fs::{Dir, FileType, Mode, OFlags, Stat, fstat, open, openat};
use rustix::io::Errno;
use rustix::net::{self, SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
use rustix::process::{DumpableBehavior, set_dumpable_behavior};

use crate::capabilities::{self, CapabilitySet};
use crate::kms_protocol::{
    ABI_VERSION, FRAME, FRAME_EMPTY, FRAME_READY, FRAMEBUFFER, Frame, HELPER_SOCKET, MAGIC,
    MAX_FDS, MAX_TIMEOUT_MS, OPEN, PRESENT_CHANGED, PRESENT_PENDING, PRESENT_TIMEOUT, Request,
    Response, VERSION, WAIT, WaitPresent,
};
use crate::process::{poll, print_error, watch_input};
use crate::socket::{is_peer_authorized, receive_packet};

fn sanitize_startup() -> io::Result<()> {
    let (uid, gid) = (Uid::current(), Gid::current());
    if uid.is_root() || uid != Uid::effective() || gid != Gid::effective() {
        return Err(Errno::PERM.into());
    }
    capabilities::require_only_permitted(CapabilitySet::SYS_ADMIN)?;
    capabilities::set_no_new_privileges()?;
    Ok(set_dumpable_behavior(DumpableBehavior::NotDumpable)?)
}

/// Never goes on with an uncertain set of capabilities
fn run_as_admin<T>(run: impl FnOnce() -> T) -> T {
    let set = |capabilities| {
        if capabilities::set_effective(capabilities).is_err() {
            unsafe { libc::_exit(126) }
        }
    };
    set(CapabilitySet::SYS_ADMIN);
    let result = run();
    set(CapabilitySet::empty());
    result
}

fn is_valid_request(request: &Request, is_open: bool) -> bool {
    if request.magic != MAGIC || request.version != VERSION || request.reserved != [0; 2] {
        return false;
    }
    let has_no_plane = request.plane_id == 0 && request.fb_id == 0;
    let has_no_sequence = request.timeout_ms == 0 && request.sequence == 0;
    if request.operation == OPEN {
        return !is_open
            && request.card_major != 0
            && request.crtc_id == 0
            && has_no_plane
            && has_no_sequence;
    }
    is_open
        && request.card_major == 0
        && request.card_minor == 0
        && request.crtc_id != 0
        && match request.operation {
            FRAMEBUFFER => request.plane_id != 0 && request.fb_id != 0 && has_no_sequence,
            WAIT => has_no_plane && request.timeout_ms <= MAX_TIMEOUT_MS,
            FRAME => has_no_plane && has_no_sequence,
            _ => false,
        }
}

fn is_card_name(name: &[u8]) -> bool {
    name.len() < 32
        && name
            .strip_prefix(b"card")
            .is_some_and(|number| !number.is_empty() && number.iter().all(u8::is_ascii_digit))
}

fn is_managed_card(name: &Path) -> bool {
    fs::canonicalize(Path::new("/sys/class/drm").join(name)).is_ok_and(|device| {
        device
            .as_os_str()
            .as_bytes()
            .starts_with(b"/sys/devices/faux/vibeshine/")
            && fs::metadata(&device).is_ok_and(|status| status.is_dir() && status.uid() == 0)
    })
}

fn is_card_of_root(status: &Stat, device: u64) -> bool {
    FileType::from_raw_mode(status.st_mode) == FileType::CharacterDevice
        && status.st_uid == 0
        && status.st_rdev == device
}

/// None for a card that isn't the managed one after all
fn open_card(directory: BorrowedFd, name: &Path, device: u64) -> Option<OwnedFd> {
    let flags = OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY;
    let card = openat(directory, name, flags, Mode::empty()).ok()?;
    let fd = card.as_fd();
    let mut driver = Vec::new();
    if !is_card_of_root(&fstat(fd).ok()?, device)
        || !is_managed_card(name)
        || drm_ffi::get_version(fd, Some(&mut driver), None, None).is_err()
        || !driver.iter().map(|byte| *byte as u8).eq(*b"vibeshine_drm")
    {
        return None;
    }
    // Only a master may authenticate a client
    let is_master = !drm_ffi::auth::auth_magic_token(fd, 0)
        .is_err_and(|error| error.raw_os_error() == Some(libc::EACCES));
    if is_master {
        run_as_admin(|| drm_ffi::auth::release_master(fd)).ok()?;
    }
    for capability in [
        drm_ffi::DRM_CLIENT_CAP_UNIVERSAL_PLANES,
        drm_ffi::DRM_CLIENT_CAP_ATOMIC,
    ] {
        drm_ffi::set_capability(fd, capability.into(), true).ok()?;
    }
    Some(card)
}

fn open_managed_card(major: u32, minor: u32) -> io::Result<OwnedFd> {
    let refused = || Errno::ACCESS.into();
    if major != 226 {
        return Err(refused());
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let directory = open("/dev/dri", flags, Mode::empty())?;
    let device = libc::makedev(major, minor);
    for entry in Dir::read_from(&directory)?.map_while(Result::ok) {
        let name = entry.file_name().to_bytes();
        let path = Path::new(std::ffi::OsStr::from_bytes(name));
        if !is_card_name(name) || !is_managed_card(path) {
            continue;
        }
        let status = rustix::fs::statat(&directory, path, rustix::fs::AtFlags::SYMLINK_NOFOLLOW);
        if status.is_ok_and(|status| is_card_of_root(&status, device))
            && let Some(card) = open_card(directory.as_fd(), path, device)
        {
            return Ok(card);
        }
    }
    Err(refused())
}

fn has_crtc(card: BorrowedFd, crtc_id: u32) -> bool {
    let mut crtcs = Vec::new();
    drm_ffi::mode::get_resources(card, None, Some(&mut crtcs), None, None).is_ok()
        && crtcs.contains(&crtc_id)
}

fn is_plane_showing(card: BorrowedFd, request: &Request) -> bool {
    drm_ffi::mode::get_plane(card, request.plane_id, None)
        .is_ok_and(|plane| plane.crtc_id == request.crtc_id && plane.fb_id == request.fb_id)
}

/// A frame, whose descriptors are indices of the owned ones as in a response
#[derive(Default)]
struct ExportedFrame {
    frame: Frame,
    descriptors: Vec<OwnedFd>,
}

impl ExportedFrame {
    /// # Safety
    /// The descriptors of the frame must be the caller's own, or negative
    unsafe fn take(mut frame: Frame, crtc_id: u32) -> io::Result<Self> {
        let is_valid = is_valid_frame(&frame, crtc_id);
        let mut descriptors = Vec::new();
        for plane in 0..4 {
            for fd in [
                &mut frame.dma_buf_fds[plane],
                &mut frame.sync_file_fds[plane],
            ] {
                if *fd >= 0 {
                    descriptors.push(unsafe { OwnedFd::from_raw_fd(*fd) });
                    *fd = descriptors.len() as i32 - 1;
                }
            }
        }
        if !is_valid {
            return Err(Errno::PROTO.into());
        }
        Ok(Self { frame, descriptors })
    }
}

fn is_valid_frame(frame: &Frame, crtc_id: u32) -> bool {
    if frame.abi_version != ABI_VERSION
        || frame.crtc_id != crtc_id
        || frame.reserved_u32 != 0
        || frame.reserved != [0; 4]
    {
        return false;
    }
    let is_valid_size = match frame.flags {
        FRAME_EMPTY => {
            (frame.width, frame.height, frame.fourcc) == (0, 0, 0)
                && frame.modifier == 0
                && frame.plane_count == 0
        }
        FRAME_READY => {
            (1..=32768).contains(&frame.width)
                && (1..=32768).contains(&frame.height)
                && frame.fourcc != 0
                && (1..=4).contains(&frame.plane_count)
        }
        _ => false,
    };
    is_valid_size
        && (0..4).all(|plane| {
            let (dma_buf, sync_file) = (frame.dma_buf_fds[plane], frame.sync_file_fds[plane]);
            if plane < frame.plane_count as usize {
                dma_buf >= 0 && sync_file >= -1 && frame.pitches[plane] != 0
            } else {
                dma_buf == -1
                    && sync_file == -1
                    && frame.pitches[plane] == 0
                    && frame.offsets[plane] == 0
            }
        })
}

fn export_framebuffer(card: BorrowedFd, request: &Request) -> io::Result<ExportedFrame> {
    if !is_plane_showing(card, request) {
        return Err(Errno::STALE.into());
    }
    let framebuffer = run_as_admin(|| drm_ffi::mode::get_framebuffer2(card, request.fb_id))?;
    let mut frame = Frame {
        abi_version: ABI_VERSION,
        crtc_id: request.crtc_id,
        flags: FRAME_READY,
        width: framebuffer.width,
        height: framebuffer.height,
        fourcc: framebuffer.pixel_format,
        modifier: if framebuffer.flags & drm_ffi::DRM_MODE_FB_MODIFIERS != 0 {
            framebuffer.modifier[0]
        } else {
            // DRM_FORMAT_MOD_INVALID
            0x00ff_ffff_ffff_ffff
        },
        dma_buf_fds: [-1; 4],
        sync_file_fds: [-1; 4],
        ..Frame::default()
    };
    let mut result = Ok(());
    for (plane, handle) in framebuffer.handles.into_iter().enumerate() {
        if handle == 0 {
            break;
        }
        match drm_ffi::gem::handle_to_fd(card, handle, libc::O_CLOEXEC as u32) {
            Ok(exported) => frame.dma_buf_fds[plane] = exported.fd,
            Err(error) => {
                result = Err(error);
                break;
            }
        }
        frame.pitches[plane] = framebuffer.pitches[plane];
        frame.offsets[plane] = framebuffer.offsets[plane];
        frame.plane_count += 1;
    }
    for (plane, handle) in framebuffer.handles.into_iter().enumerate() {
        if handle != 0 && !framebuffer.handles[..plane].contains(&handle) {
            let _ = drm_ffi::gem::close(card, handle);
        }
    }
    let plane_count = frame.plane_count;
    // SAFETY: the kernel has just created them for this call
    let exported = unsafe { ExportedFrame::take(frame, request.crtc_id) };
    // Reject a topology race even though the framebuffer stayed on this card.
    if !is_plane_showing(card, request) {
        return Err(Errno::STALE.into());
    }
    result?;
    if plane_count == 0 {
        return Err(Errno::ACCESS.into());
    }
    exported
}

fn call_driver<T>(card: BorrowedFd, command: u32, argument: &mut T) -> io::Result<()> {
    // DRM_COMMAND_BASE
    let request = libc::_IOWR::<T>(b'd'.into(), 0x40 + command);
    run_as_admin(|| {
        if unsafe { libc::ioctl(card.as_raw_fd(), request, argument) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
}

fn wait_for_presentation(card: BorrowedFd, request: &Request) -> io::Result<WaitPresent> {
    let mut wait = WaitPresent {
        abi_version: ABI_VERSION,
        crtc_id: request.crtc_id,
        sequence: request.sequence,
        timeout_ms: request.timeout_ms,
        ..WaitPresent::default()
    };
    call_driver(card, 0, &mut wait)?;
    if wait.abi_version != ABI_VERSION
        || wait.crtc_id != request.crtc_id
        || wait.timeout_ms != request.timeout_ms
        || wait.reserved != [0; 2]
        || wait.flags & !(PRESENT_CHANGED | PRESENT_TIMEOUT | PRESENT_PENDING) != 0
    {
        return Err(Errno::PROTO.into());
    }
    Ok(wait)
}

fn export_frame(card: BorrowedFd, crtc_id: u32) -> io::Result<ExportedFrame> {
    let mut frame = Frame {
        abi_version: ABI_VERSION,
        crtc_id,
        ..Frame::default()
    };
    // A failing ioctl owns no returned fds; the driver closes partial exports.
    call_driver(card, 1, &mut frame)?;
    // SAFETY: the driver has just created them for this call
    unsafe { ExportedFrame::take(frame, crtc_id) }
}

fn perform(
    card: &mut Option<OwnedFd>,
    request: &Request,
) -> io::Result<(ExportedFrame, WaitPresent)> {
    if !is_valid_request(request, card.is_some()) {
        return Err(Errno::INVAL.into());
    }
    let mut exported = ExportedFrame::default();
    let mut presentation = WaitPresent::default();
    let Some(card) = card else {
        *card = Some(open_managed_card(request.card_major, request.card_minor)?);
        return Ok((exported, presentation));
    };
    let card = card.as_fd();
    if !has_crtc(card, request.crtc_id) {
        return Err(Errno::NOENT.into());
    }
    match request.operation {
        FRAMEBUFFER => exported = export_framebuffer(card, request)?,
        WAIT => presentation = wait_for_presentation(card, request)?,
        _ => exported = export_frame(card, request.crtc_id)?,
    }
    Ok((exported, presentation))
}

/// None at the end of the connection, and an error for anything but one request
fn receive_request(socket: BorrowedFd) -> io::Result<Option<Request>> {
    let mut packet = [0; size_of::<Request>()];
    match receive_packet(socket, &mut packet)? {
        0 => Ok(None),
        // SAFETY: a request is as long and has only integers
        length if length == packet.len() => Ok(Some(unsafe {
            packet.as_ptr().cast::<Request>().read_unaligned()
        })),
        _ => Err(Errno::PROTO.into()),
    }
}

fn send_response(socket: BorrowedFd, response: &Response, descriptors: &[OwnedFd]) -> bool {
    let descriptors: Vec<BorrowedFd> = descriptors.iter().map(AsFd::as_fd).collect();
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !descriptors.is_empty() && !control.push(SendAncillaryMessage::ScmRights(&descriptors)) {
        return false;
    }
    // SAFETY: a response has only integers and no padding
    let packet = unsafe {
        std::slice::from_raw_parts((&raw const *response).cast::<u8>(), size_of::<Response>())
    };
    rustix::io::retry_on_intr(|| {
        net::sendmsg(
            socket,
            &[IoSlice::new(packet)],
            &mut control,
            SendFlags::NOSIGNAL,
        )
    }) == Ok(packet.len())
}

fn serve(socket: BorrowedFd) -> i32 {
    let mut card = None;
    loop {
        let request = match receive_request(socket) {
            Ok(Some(request)) => request,
            Ok(None) => return 0,
            Err(_) => return 126,
        };
        let (error, (exported, presentation)) = match perform(&mut card, &request) {
            Ok(result) => (0, result),
            Err(error) => (
                error.raw_os_error().unwrap_or(libc::EIO),
                Default::default(),
            ),
        };
        let response = Response {
            magic: MAGIC,
            version: VERSION,
            operation: request.operation,
            error,
            fd_count: exported.descriptors.len() as u32,
            frame: exported.frame,
            presentation,
        };
        if !send_response(socket, &response, &exported.descriptors)
            || error == libc::EINVAL
            || (request.operation == OPEN && error != 0)
        {
            return 0;
        }
    }
}

pub fn run() -> i32 {
    if sanitize_startup().is_err() {
        print_error(b"vibeshine-kms-capture: unsafe capability context\n");
        return 126;
    }
    // SAFETY: nothing closes it. If it isn't open, the check of the peer fails.
    let socket = unsafe { BorrowedFd::borrow_raw(HELPER_SOCKET) };
    if !is_peer_authorized(socket, Uid::current(), Gid::current()) {
        return 126;
    }
    // SAFETY: no descriptor above the socket belongs to this process yet
    if unsafe { libc::close_range(HELPER_SOCKET as u32 + 1, libc::c_uint::MAX, 0) } != 0 {
        return 126;
    }
    // An abandoned launcher must not leave an unbound helper waiting forever.
    let mut watched = [watch_input(Some(HELPER_SOCKET))];
    if poll(&mut watched, 5000).is_err() || watched[0].revents & libc::POLLIN == 0 {
        return 126;
    }
    serve(socket)
}

#[cfg(test)]
mod tests {
    use std::io::{IoSliceMut, Write};

    use rustix::net::{
        AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SocketFlags,
        SocketType,
    };

    use super::*;

    #[test]
    fn a_request_can_ask_only_for_what_its_operation_needs() {
        let request = Request {
            magic: MAGIC,
            version: VERSION,
            crtc_id: 4,
            ..Request::default()
        };
        let open = Request {
            operation: OPEN,
            card_major: 226,
            crtc_id: 0,
            ..request
        };
        let framebuffer = Request {
            operation: FRAMEBUFFER,
            plane_id: 5,
            fb_id: 6,
            ..request
        };
        let wait = Request {
            operation: WAIT,
            timeout_ms: 1000,
            sequence: 9,
            ..request
        };
        let frame = Request {
            operation: FRAME,
            ..request
        };
        assert!(is_valid_request(&open, false) && !is_valid_request(&open, true));
        for valid in [framebuffer, wait, frame] {
            assert!(is_valid_request(&valid, true) && !is_valid_request(&valid, false));
        }
        for (invalid, is_open) in [
            (Request { crtc_id: 1, ..open }, false),
            (
                Request {
                    timeout_ms: 1001,
                    ..wait
                },
                true,
            ),
            (
                Request {
                    plane_id: 1,
                    ..wait
                },
                true,
            ),
            (
                Request {
                    plane_id: 1,
                    ..frame
                },
                true,
            ),
            (
                Request {
                    sequence: 1,
                    ..frame
                },
                true,
            ),
            (
                Request {
                    sequence: 1,
                    ..framebuffer
                },
                true,
            ),
            (
                Request {
                    fb_id: 0,
                    ..framebuffer
                },
                true,
            ),
            (
                Request {
                    card_major: 226,
                    ..frame
                },
                true,
            ),
            (
                Request {
                    reserved: [0, 1],
                    ..frame
                },
                true,
            ),
            (Request { magic: 0, ..frame }, true),
            (
                Request {
                    version: 2,
                    ..frame
                },
                true,
            ),
            (request, true),
        ] {
            assert!(!is_valid_request(&invalid, is_open), "{invalid:?}");
        }
    }

    #[test]
    fn an_unsafe_capability_context_is_refused() {
        // Tests don't have exactly the one permitted capability
        let error = sanitize_startup().unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    }

    #[test]
    fn other_cards_are_refused() {
        assert!(is_card_name(b"card0"));
        for name in [&b"card"[..], b"renderD128", b"card0/../../renderD128"] {
            assert!(!is_card_name(name));
        }
        assert_eq!(
            open_managed_card(1, 3).unwrap_err().raw_os_error(),
            Some(libc::EACCES)
        );
        for card in fs::read_dir("/dev/dri").into_iter().flatten().flatten() {
            let name = card.file_name();
            if is_card_name(name.as_bytes()) && !is_managed_card(Path::new(&name)) {
                let device = card.metadata().unwrap().rdev();
                let result = open_managed_card(libc::major(device), libc::minor(device));
                assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EACCES));
            }
        }
    }

    fn create_frame(dma_buf: impl Into<OwnedFd>, sync_file: impl Into<OwnedFd>) -> Frame {
        use std::os::fd::IntoRawFd;
        Frame {
            abi_version: ABI_VERSION,
            crtc_id: 4,
            flags: FRAME_READY,
            width: 3840,
            height: 2160,
            fourcc: 1,
            plane_count: 1,
            dma_buf_fds: [dma_buf.into().into_raw_fd(), -1, -1, -1],
            sync_file_fds: [sync_file.into().into_raw_fd(), -1, -1, -1],
            pitches: [3840 * 4, 0, 0, 0],
            ..Frame::default()
        }
    }

    #[test]
    fn descriptors_are_sent_in_order_and_closed_with_an_invalid_frame() {
        let (host, helper) = net::socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        let (first, second) = (io::pipe().unwrap(), io::pipe().unwrap());
        // SAFETY: the frame owns the pipes
        let exported = unsafe { ExportedFrame::take(create_frame(first.1, second.1), 4) }.unwrap();
        assert_eq!(exported.frame.dma_buf_fds, [0, -1, -1, -1]);
        assert_eq!(exported.frame.sync_file_fds, [1, -1, -1, -1]);
        assert!(send_response(
            helper.as_fd(),
            &Response::default(),
            &exported.descriptors
        ));
        drop(exported);
        let mut packet = [0; size_of::<Response>() + 1];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let message = net::recvmsg(
            &host,
            &mut [IoSliceMut::new(&mut packet)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC,
        )
        .unwrap();
        assert_eq!(message.bytes, size_of::<Response>());
        let Some(RecvAncillaryMessage::ScmRights(received)) = control.drain().next() else {
            panic!();
        };
        for (index, descriptor) in received.enumerate() {
            fs::File::from(descriptor)
                .write_all(&[index as u8])
                .unwrap();
        }
        assert_eq!(io::read_to_string(first.0).unwrap(), "\0");
        assert_eq!(io::read_to_string(second.0).unwrap(), "\u{1}");

        let (reader, writer) = io::pipe().unwrap();
        let frame = create_frame(writer.try_clone().unwrap(), writer);
        // SAFETY: the frame owns the pipes
        assert!(unsafe { ExportedFrame::take(frame, 5) }.is_err());
        assert_eq!(io::read_to_string(reader).unwrap(), "");
    }
}
