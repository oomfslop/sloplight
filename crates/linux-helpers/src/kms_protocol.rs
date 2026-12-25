//! What the host and the capture helper exchange, and the interface of vibeshine_drm that it wraps

pub const HELPER_SOCKET: i32 = 3;
pub const MAGIC: u32 = 0x564b_4350;
pub const VERSION: u16 = 1;
pub const MAX_FDS: usize = 8;

pub const OPEN: u16 = 1;
pub const FRAMEBUFFER: u16 = 2;
pub const WAIT: u16 = 3;
pub const FRAME: u16 = 4;

pub const ABI_VERSION: u32 = 1;
pub const MAX_TIMEOUT_MS: u32 = 1000;

pub const PRESENT_CHANGED: u32 = 1 << 0;
pub const PRESENT_TIMEOUT: u32 = 1 << 1;
pub const PRESENT_PENDING: u32 = 1 << 2;

pub const FRAME_READY: u32 = 1 << 0;
pub const FRAME_EMPTY: u32 = 1 << 1;

/// Waits until the sequence of a CRTC's presentations is newer
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WaitPresent {
    pub abi_version: u32,
    pub crtc_id: u32,
    pub sequence: u64,
    pub timestamp_ns: u64,
    pub timeout_ms: u32,
    pub flags: u32,
    pub reserved: [u64; 2],
}

/// Exports the latest completed framebuffer of a CRTC. The caller owns the descriptors
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Frame {
    pub abi_version: u32,
    pub crtc_id: u32,
    pub sequence: u64,
    pub timestamp_ns: u64,
    pub flags: u32,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub plane_count: u32,
    pub dma_buf_fds: [i32; 4],
    pub pitches: [u32; 4],
    pub offsets: [u32; 4],
    pub sync_file_fds: [i32; 4],
    pub reserved_u32: u32,
    pub reserved: [u64; 4],
}

/// Every unused field must be zero. `OPEN` binds one immutable device
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Request {
    pub magic: u32,
    pub version: u16,
    pub operation: u16,
    pub card_major: u32,
    pub card_minor: u32,
    pub crtc_id: u32,
    pub plane_id: u32,
    pub fb_id: u32,
    pub timeout_ms: u32,
    pub sequence: u64,
    pub reserved: [u64; 2],
}

/// The descriptors of the frame are indices of the received ones. An error has no payload
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Response {
    pub magic: u32,
    pub version: u16,
    pub operation: u16,
    pub error: i32,
    pub fd_count: u32,
    pub frame: Frame,
    pub presentation: WaitPresent,
}

// The sums of their fields: there is no padding
const _: () = assert!(size_of::<WaitPresent>() == 48);
const _: () = assert!(size_of::<Frame>() == 152);
const _: () = assert!(size_of::<Request>() == 56);
const _: () = assert!(size_of::<Response>() == 216);
