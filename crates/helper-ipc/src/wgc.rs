//! What the server and its Windows Graphics Capture helper send each other. The server creates
//! the control pipe and sends the name of a data pipe, which the helper acknowledges and opens.
//! There the server sends one `Config`, then `Update`s, and the helper its `SharedFrame`, then
//! `DESKTOP_SWITCH` when a secure desktop takes the input.

use std::io;
use std::mem::MaybeUninit;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicI64, Ordering, fence};

use windows::Win32::Foundation::{HANDLE, LUID};
use windows::Win32::Graphics::Dxgi::IDXGIKeyedMutex;
use windows::Win32::System::Memory::{
    FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, UnmapViewOfFile,
};
use windows::core::{HRESULT, Interface};

pub const DESKTOP_SWITCH: u8 = 1;
pub const ACK: u8 = 2;

pub const FLAG_DRAIN_TO_LATEST: u32 = 1;
pub const FLAG_ALLOW_BUFFER_DECREASE: u32 = 2;
pub const FLAG_FORCE_SDR: u32 = 4;
pub const FLAG_HIDE_CURSOR: u32 = 8;

pub const UPDATE_ADMISSION_FPS: u32 = u32::from_be_bytes(*b"WGCA");
pub const UPDATE_CURSOR_VISIBLE: u32 = u32::from_be_bytes(*b"WGCC");

/// # Safety
/// The type must be repr(C), without padding and valid for any bytes
pub unsafe trait Message: Copy {
    fn as_bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts((&raw const *self).cast(), size_of::<Self>()) }
    }

    /// None when there aren't enough bytes
    fn read(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.get(..size_of::<Self>())?;
        Some(unsafe { bytes.as_ptr().cast::<Self>().read_unaligned() })
    }

    fn zeroed() -> Self {
        unsafe { MaybeUninit::zeroed().assume_init() }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Handshake {
    /// The data pipe's, NUL-terminated
    pub pipe_name: [u16; 40],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Config {
    pub dynamic_range: i32,
    pub advanced_color: u32,
    pub log_level: i32,
    /// NUL-terminated; empty captures the primary monitor
    pub display_name: [u16; 32],
    pub adapter_luid: LUID,
    pub padding: u32,
    /// In 100 ns units
    pub min_update_interval: i64,
    pub target_fps: i32,
    pub initial_buffers: u32,
    pub max_buffers: u32,
    pub flags: u32,
    pub admission_fps: i32,
    pub tail_padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Update {
    pub kind: u32,
    pub value: i32,
}

/// Handles of the helper process
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SharedFrame {
    pub texture: u64,
    pub event: u64,
    pub metadata: u64,
    pub width: u32,
    pub height: u32,
}

unsafe impl Message for Handshake {}
unsafe impl Message for Config {}
unsafe impl Message for Update {}
unsafe impl Message for SharedFrame {}

const _: () = {
    assert!(size_of::<Handshake>() == 80);
    assert!(size_of::<Config>() == 120);
    assert!(size_of::<Update>() == 8);
    assert!(size_of::<SharedFrame>() == 32);
};

/// The frame in the shared texture, written under its keyed mutex. The sequence is odd while a
/// write is in progress, so it can be read without the mutex too.
#[repr(C)]
#[derive(Default)]
pub struct FrameMetadata {
    sequence: AtomicI64,
    frame_id: AtomicI64,
    frame_qpc: AtomicI64,
}

/// A view of the shared `FrameMetadata`
pub struct MetadataView(*const FrameMetadata);

unsafe impl Send for MetadataView {}
unsafe impl Sync for MetadataView {}

impl MetadataView {
    /// The mapping must be of at least `FrameMetadata`'s size, else this fails
    pub fn map(mapping: &OwnedHandle, writable: bool) -> io::Result<Self> {
        let access = if writable {
            FILE_MAP_READ | FILE_MAP_WRITE
        } else {
            FILE_MAP_READ
        };
        let mapping = HANDLE(mapping.as_raw_handle());
        let view = unsafe { MapViewOfFile(mapping, access, 0, 0, size_of::<FrameMetadata>()) };
        if view.Value.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(view.Value.cast()))
    }

    /// The frame's ID and QPC timestamp; None if every attempt met a write in progress
    pub fn read(&self) -> Option<(i64, i64)> {
        let metadata = unsafe { &*self.0 };
        for _ in 0..64 {
            let sequence = metadata.sequence.load(Ordering::Acquire);
            if sequence & 1 == 0 {
                let frame = (
                    metadata.frame_id.load(Ordering::Relaxed),
                    metadata.frame_qpc.load(Ordering::Relaxed),
                );
                fence(Ordering::Acquire);
                if metadata.sequence.load(Ordering::Relaxed) == sequence {
                    return Some(frame);
                }
            }
            std::thread::yield_now();
        }
        None
    }

    /// For the only writer, on a writable view
    pub fn publish(&self, frame_qpc: u64) {
        let metadata = unsafe { &*self.0 };
        metadata.sequence.fetch_add(1, Ordering::SeqCst);
        metadata.frame_qpc.store(frame_qpc as i64, Ordering::SeqCst);
        metadata.frame_id.fetch_add(1, Ordering::SeqCst);
        metadata.sequence.fetch_add(1, Ordering::SeqCst);
    }
}

impl Drop for MetadataView {
    fn drop(&mut self) {
        let view = MEMORY_MAPPED_VIEW_ADDRESS {
            Value: self.0.cast_mut().cast(),
        };
        let _ = unsafe { UnmapViewOfFile(view) };
    }
}

/// AcquireSync's result as it is: WAIT_TIMEOUT and WAIT_ABANDONED are success codes
pub fn acquire_mutex(mutex: &IDXGIKeyedMutex, key: u64, timeout_ms: u32) -> HRESULT {
    unsafe { (Interface::vtable(mutex).AcquireSync)(Interface::as_raw(mutex), key, timeout_ms) }
}
