//! The streaming session behind a capture

use std::ffi::c_int;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use parking_lot::Mutex;

use super::backend::{HdrMetadata, StreamConfig};
use super::ffmpeg;
use super::source::OpenDisplay;
use crate::http::RawStr;
use crate::session::InputLink;
use crate::stream::Frames;

pub enum PacketData {
    Ffmpeg(ffmpeg::Packet),
    Bytes(Vec<u8>),
}

/// Bytes of an IDR frame to send others for
pub struct Replacement {
    pub old: Vec<u8>,
    pub new: Vec<u8>,
}

/// An encoded frame
pub struct Packet {
    pub data: PacketData,
    pub frame: i64,
    pub is_idr: bool,
    pub is_after_invalidation: bool,
    pub replacements: Arc<[Replacement]>,
    pub captured_at: Option<Instant>,
    pub processed_at: Option<Instant>,
    /// What parity protects, 0 if unknown
    pub critical_bytes: usize,
    pub detail_fec_percentage: i32,
    pub wire_budget: usize,
}

impl Packet {
    pub fn get_data(&self) -> &[u8] {
        match &self.data {
            PacketData::Ffmpeg(packet) => packet.get_data(),
            PacketData::Bytes(bytes) => bytes,
        }
    }

    pub fn new(data: Vec<u8>, frame: i64, is_idr: bool) -> Self {
        Self {
            data: PacketData::Bytes(data),
            frame,
            is_idr,
            is_after_invalidation: false,
            replacements: Arc::default(),
            captured_at: None,
            processed_at: None,
            critical_bytes: 0,
            detail_fec_percentage: 0,
            wire_budget: 0,
        }
    }
}

/// input::touch_port_t
#[repr(C)]
pub struct RawTouchPort {
    offset_x: c_int,
    offset_y: c_int,
    width: c_int,
    height: c_int,
    env_width: c_int,
    env_height: c_int,
    client_offset_x: f32,
    client_offset_y: f32,
    inverse_scale: f32,
    logical_scale: f32,
    env_logical_width: c_int,
    env_logical_height: c_int,
    generation: u64,
    sequence: u64,
    is_valid: bool,
    output: RawStr,
}

/// What was asked for and not taken yet
#[derive(Default)]
struct Requests {
    /// The first and the last lost frame
    invalidation: Option<(i64, i64)>,
    bitrate: Option<i32>,
    size: Option<(i32, i32)>,
}

/// The session a capture streams to
pub struct Client {
    channel: usize,
    frames: Arc<Frames>,
    link: Arc<InputLink>,
    is_shut_down: AtomicBool,
    needs_idr: AtomicBool,
    requests: Mutex<Requests>,
    /// None in it turns HDR off
    hdr_mode: Mutex<Option<Option<HdrMetadata>>>,
    /// The version of the last touch port published
    touch_port: Mutex<Option<(u64, u64, bool)>>,
}

impl Client {
    /// Sends to the channel of the frames
    pub fn new(channel: usize, frames: Arc<Frames>, link: Arc<InputLink>) -> Arc<Self> {
        Arc::new(Self {
            channel,
            frames,
            link,
            is_shut_down: AtomicBool::new(false),
            needs_idr: AtomicBool::new(false),
            requests: Mutex::default(),
            hdr_mode: Mutex::default(),
            touch_port: Mutex::default(),
        })
    }

    pub fn is_shut_down(&self) -> bool {
        self.is_shut_down.load(Ordering::Acquire)
    }

    pub fn shut_down(&self) {
        self.is_shut_down.store(true, Ordering::Release);
    }

    pub fn request_idr(&self) {
        self.needs_idr.store(true, Ordering::Release);
    }

    pub fn take_idr_request(&self) -> bool {
        self.needs_idr.swap(false, Ordering::AcqRel)
    }

    pub fn invalidate_references(&self, first: i64, last: i64) {
        self.requests.lock().invalidation = Some((first, last));
    }

    pub fn take_invalidation(&self) -> Option<(i64, i64)> {
        self.requests.lock().invalidation.take()
    }

    pub fn set_bitrate(&self, kbps: i32) {
        self.requests.lock().bitrate = Some(kbps);
    }

    pub fn take_bitrate(&self) -> Option<i32> {
        self.requests.lock().bitrate.take()
    }

    /// The size its desk was turned to
    #[cfg(windows)]
    pub fn resize(&self, width: i32, height: i32) {
        self.requests.lock().size = Some((width, height));
    }

    pub fn take_size(&self) -> Option<(i32, i32)> {
        self.requests.lock().size.take()
    }

    /// None turns HDR off
    pub fn set_hdr_mode(&self, metadata: Option<&HdrMetadata>) {
        *self.hdr_mode.lock() = Some(metadata.copied());
    }

    pub fn take_hdr_mode(&self) -> Option<Option<HdrMetadata>> {
        self.hdr_mode.lock().take()
    }

    /// `replaces_pending` drops the session's frame that wasn't sent yet
    pub fn send(&self, packet: Packet, replaces_pending: bool) {
        self.frames.push(self.channel, packet, replaces_pending);
    }

    /// Maps the client's pointer to the desktop. Without `always` only when the desktop changed
    /// since the last one.
    pub fn publish_touch_port(&self, opened: &OpenDisplay, stream: &StreamConfig, always: bool) {
        let display = &opened.display;
        let input = display.get_input_geometry();
        let version = input.map_or((0, 0, true), |input| {
            (input.generation, input.sequence, input.is_valid)
        });
        let mut published = self.touch_port.lock();
        if !always && *published == Some(version) {
            return;
        }
        if published.is_some_and(|last| (version.0, version.1) < (last.0, last.1)) {
            return;
        }
        *published = Some(version);

        let geometry = display.get_geometry();
        let (width, height) = (geometry.width as f32, geometry.height as f32);
        let scale = if opened.is_unscaled {
            1.0
        } else {
            (stream.width as f32 / width).min(stream.height as f32 / height)
        };
        let get_margin = |stream: i32, scaled: f32| {
            if opened.is_unscaled {
                0.0
            } else {
                (stream as f32 - scaled) * 0.5
            }
        };
        let has_logical_size = geometry.logical_width > 0
            && geometry.logical_height > 0
            && geometry.env_logical_width > 0
            && geometry.env_logical_height > 0;
        let mut port = RawTouchPort {
            offset_x: geometry.offset_x,
            offset_y: geometry.offset_y,
            width: stream.width,
            height: stream.height,
            env_width: geometry.env_width,
            env_height: geometry.env_height,
            client_offset_x: get_margin(stream.width, scale * width),
            client_offset_y: get_margin(stream.height, scale * height),
            inverse_scale: 1.0 / scale,
            logical_scale: if has_logical_size {
                (width / geometry.logical_width as f32).min(height / geometry.logical_height as f32)
            } else {
                1.0
            },
            env_logical_width: if has_logical_size {
                geometry.env_logical_width
            } else {
                0
            },
            env_logical_height: if has_logical_size {
                geometry.env_logical_height
            } else {
                0
            },
            generation: version.0,
            sequence: version.1,
            is_valid: version.2,
            output: display.get_input_output().into(),
        };
        if let Some(input) = input.filter(|input| input.is_valid) {
            port.offset_x = input.offset_x;
            port.offset_y = input.offset_y;
            port.env_width = input.desktop_width;
            port.env_height = input.desktop_height;
        }
        // The picture is the atlas, the windows and so the pointer are on the desk
        #[cfg(windows)]
        if !stream.desk_client.is_empty()
            && let Some((x, y)) = crate::desk::get_input_origin(&stream.desk_client)
        {
            port.offset_x = x;
            port.offset_y = y;
        }
        self.link.publish_touch_port(&port);
    }
}
