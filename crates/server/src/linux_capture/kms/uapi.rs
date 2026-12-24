//! The interface of vibeshine_drm, the driver of the managed virtual displays

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};

pub(super) const ABI_VERSION: u32 = 1;
pub(super) const MAX_TIMEOUT_MS: u32 = 1000;

pub(super) const PRESENT_CHANGED: u32 = 1 << 0;
pub(super) const PRESENT_TIMEOUT: u32 = 1 << 1;
pub(super) const PRESENT_PENDING: u32 = 1 << 2;

pub(super) const FRAME_READY: u32 = 1 << 0;
pub(super) const FRAME_EMPTY: u32 = 1 << 1;

pub(super) const TRACE_OVERFLOW: u32 = 1 << 0;

/// Waits until the sequence of a CRTC's presentations is newer
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct WaitPresent {
    pub(super) abi_version: u32,
    pub(super) crtc_id: u32,
    pub(super) sequence: u64,
    pub(super) timestamp_ns: u64,
    pub(super) timeout_ms: u32,
    pub(super) flags: u32,
    pub(super) reserved: [u64; 2],
}

/// Exports the latest completed framebuffer of a CRTC. The caller owns the descriptors
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Frame {
    pub(super) abi_version: u32,
    pub(super) crtc_id: u32,
    pub(super) sequence: u64,
    pub(super) timestamp_ns: u64,
    pub(super) flags: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) fourcc: u32,
    pub(super) modifier: u64,
    pub(super) plane_count: u32,
    pub(super) dma_buf_fds: [i32; 4],
    pub(super) pitches: [u32; 4],
    pub(super) offsets: [u32; 4],
    pub(super) sync_file_fds: [i32; 4],
    pub(super) reserved_u32: u32,
    pub(super) reserved: [u64; 4],
}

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

const _: () = assert!(size_of::<WaitPresent>() == 48);
const _: () = assert!(size_of::<Frame>() == 152);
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
