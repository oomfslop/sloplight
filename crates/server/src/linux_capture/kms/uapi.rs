//! The interface of vibeshine_drm, the driver of the managed virtual displays

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};

pub(super) use linux_helpers::kms_protocol::{
    ABI_VERSION, FRAME_EMPTY, FRAME_READY, Frame, MAX_TIMEOUT_MS, PRESENT_CHANGED,
    PRESENT_PENDING, PRESENT_TIMEOUT, WaitPresent,
};

pub(super) const TRACE_OVERFLOW: u32 = 1 << 0;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct TraceEvent {
    pub(super) sequence: u64,
    pub(super) timestamp_ns: u64,
}

/// The presentations of a CRTC after a sequence
#[repr(C)]
pub(super) struct PresentTrace {
    pub(super) abi_version: u32,
    pub(super) crtc_id: u32,
    pub(super) after_sequence: u64,
    pub(super) newest_sequence: u64,
    pub(super) count: u32,
    pub(super) flags: u32,
    pub(super) events: [TraceEvent; 64],
    pub(super) reserved: [u64; 4],
}

const _: () = assert!(size_of::<PresentTrace>() == 1088);

pub(super) trait Request: Sized {
    const COMMAND: u32;

    fn send(&mut self, card: BorrowedFd) -> io::Result<()> {
        // DRM_COMMAND_BASE
        let request = libc::_IOWR::<Self>(b'd'.into(), 0x40 + Self::COMMAND);
        if unsafe { libc::ioctl(card.as_raw_fd(), request, self) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Request for WaitPresent {
    const COMMAND: u32 = 0;
}

impl Request for Frame {
    const COMMAND: u32 = 1;
}

impl Request for PresentTrace {
    const COMMAND: u32 = 2;
}
