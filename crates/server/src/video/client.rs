//! The streaming session behind a capture, as it's still in C++

use std::ffi::{c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::Instant;

use log::error;
use parking_lot::Mutex;

use super::backend::{HdrMetadata, StreamConfig, VideoFormat};
use super::ffmpeg;
use super::request::{Request, Source};
use super::source::OpenDisplay;
use super::stream;
use crate::http::RawStr;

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

#[repr(C)]
struct RawReplacement {
    old: RawStr,
    new: RawStr,
}

/// Ages are in nanoseconds, -1 for unknown
#[repr(C)]
struct RawPacket {
    handle: *mut Packet,
    data: *const u8,
    length: usize,
    frame: i64,
    is_idr: bool,
    is_after_invalidation: bool,
    captured_age: i64,
    processed_age: i64,
    critical_bytes: usize,
    detail_fec_percentage: c_int,
    wire_budget: usize,
}

/// input::touch_port_t
#[repr(C)]
struct RawTouchPort {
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

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Callbacks {
    is_shut_down: unsafe extern "C" fn(*mut c_void) -> bool,
    shut_down: unsafe extern "C" fn(*mut c_void),
    is_target_valid: unsafe extern "C" fn(*mut c_void) -> bool,
    take_idr_request: unsafe extern "C" fn(*mut c_void) -> bool,
    take_invalidation: unsafe extern "C" fn(*mut c_void, *mut i64, *mut i64) -> bool,
    take_bitrate: unsafe extern "C" fn(*mut c_void, *mut c_int) -> bool,
    take_size: unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> bool,
    set_hdr_mode: unsafe extern "C" fn(*mut c_void, *const HdrMetadata),
    publish_touch_port: unsafe extern "C" fn(*mut c_void, *const RawTouchPort),
    send: unsafe extern "C" fn(*mut c_void, *const RawPacket, bool),
    free: unsafe extern "C" fn(*mut c_void),
}

/// The session a capture streams to
pub struct Client {
    context: *mut c_void,
    callbacks: Callbacks,
    /// The version of the last touch port published
    touch_port: Mutex<Option<(u64, u64, bool)>>,
}

unsafe impl Send for Client {}
unsafe impl Sync for Client {}

impl Client {
    /// # Safety
    /// The context is valid until `free`.
    pub unsafe fn new(context: *mut c_void, callbacks: Callbacks) -> Arc<Self> {
        Arc::new(Self {
            context,
            callbacks,
            touch_port: Mutex::default(),
        })
    }

    pub fn is_shut_down(&self) -> bool {
        unsafe { (self.callbacks.is_shut_down)(self.context) }
    }

    pub fn shut_down(&self) {
        unsafe { (self.callbacks.shut_down)(self.context) };
    }

    /// Whether the output it was promised is still the same
    pub fn is_target_valid(&self) -> bool {
        unsafe { (self.callbacks.is_target_valid)(self.context) }
    }

    pub fn take_idr_request(&self) -> bool {
        unsafe { (self.callbacks.take_idr_request)(self.context) }
    }

    /// The first and the last lost frame
    pub fn take_invalidation(&self) -> Option<(i64, i64)> {
        let (mut first, mut last) = (0, 0);
        unsafe { (self.callbacks.take_invalidation)(self.context, &mut first, &mut last) }
            .then_some((first, last))
    }

    /// The last one asked for, in kbps
    pub fn take_bitrate(&self) -> Option<i32> {
        let mut bitrate = 0;
        unsafe { (self.callbacks.take_bitrate)(self.context, &mut bitrate) }.then_some(bitrate)
    }

    /// The size its desk was turned to
    pub fn take_size(&self) -> Option<(i32, i32)> {
        let (mut width, mut height) = (0, 0);
        unsafe { (self.callbacks.take_size)(self.context, &mut width, &mut height) }
            .then_some((width, height))
    }

    /// None turns HDR off
    pub fn set_hdr_mode(&self, metadata: Option<&HdrMetadata>) {
        let metadata = metadata.map_or(std::ptr::null(), std::ptr::from_ref);
        unsafe { (self.callbacks.set_hdr_mode)(self.context, metadata) };
    }

    /// `replaces_pending` drops the session's frame that wasn't sent yet
    pub fn send(&self, packet: Packet, replaces_pending: bool) {
        let get_age =
            |time: Option<Instant>| time.map_or(-1, |time| time.elapsed().as_nanos() as i64);
        let packet = Box::new(packet);
        let data = match &packet.data {
            PacketData::Ffmpeg(packet) => packet.get_data(),
            PacketData::Bytes(bytes) => bytes,
        };
        let raw = RawPacket {
            data: data.as_ptr(),
            length: data.len(),
            frame: packet.frame,
            is_idr: packet.is_idr,
            is_after_invalidation: packet.is_after_invalidation,
            captured_age: get_age(packet.captured_at),
            processed_age: get_age(packet.processed_at),
            critical_bytes: packet.critical_bytes,
            detail_fec_percentage: packet.detail_fec_percentage,
            wire_budget: packet.wire_budget,
            handle: Box::into_raw(packet),
        };
        unsafe { (self.callbacks.send)(self.context, &raw, replaces_pending) };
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
        unsafe { (self.callbacks.publish_touch_port)(self.context, &port) };
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        unsafe { (self.callbacks.free)(self.context) };
    }
}

#[repr(C)]
pub struct RawConfig {
    width: c_int,
    height: c_int,
    framerate: c_int,
    framerate_x100: c_int,
    bitrate_kbps: c_int,
    slices_per_frame: c_int,
    reference_frames: c_int,
    video_format: c_int,
    is_ten_bit: bool,
    is_yuv444: bool,
    forces_sdr: bool,
    prefers_ten_bit_sdr: bool,
    has_rtx_hdr: bool,
    has_intra_refresh: bool,
    is_vrr_low_latency: bool,
    is_efficient: bool,
    needs_stable_images: bool,
    desk_client: RawStr,
}

#[cfg(target_os = "macos")]
impl From<&StreamConfig> for RawConfig {
    fn from(config: &StreamConfig) -> Self {
        Self {
            width: config.width,
            height: config.height,
            framerate: config.framerate,
            framerate_x100: config.framerate_x100,
            bitrate_kbps: config.bitrate_kbps,
            slices_per_frame: config.slices_per_frame,
            reference_frames: config.reference_frames,
            video_format: config.format as c_int,
            is_ten_bit: config.is_ten_bit,
            is_yuv444: config.is_yuv444,
            forces_sdr: config.forces_sdr,
            prefers_ten_bit_sdr: config.prefers_ten_bit_sdr,
            has_rtx_hdr: config.has_rtx_hdr,
            has_intra_refresh: config.has_intra_refresh,
            is_vrr_low_latency: config.is_vrr_low_latency,
            is_efficient: config.is_efficient,
            needs_stable_images: config.needs_stable_images,
            desk_client: config.desk_client.as_str().into(),
        }
    }
}

impl RawConfig {
    /// # Safety
    /// The strings are valid.
    pub unsafe fn to_config(&self) -> Option<StreamConfig> {
        Some(StreamConfig {
            width: self.width,
            height: self.height,
            framerate: self.framerate,
            framerate_x100: self.framerate_x100,
            bitrate_kbps: self.bitrate_kbps,
            slices_per_frame: self.slices_per_frame,
            reference_frames: self.reference_frames,
            format: match self.video_format {
                0 => VideoFormat::H264,
                1 => VideoFormat::Hevc,
                2 => VideoFormat::Av1,
                3 => VideoFormat::Pyrowave,
                _ => return None,
            },
            is_ten_bit: self.is_ten_bit,
            is_yuv444: self.is_yuv444,
            forces_sdr: self.forces_sdr,
            prefers_ten_bit_sdr: self.prefers_ten_bit_sdr,
            has_rtx_hdr: self.has_rtx_hdr,
            has_intra_refresh: self.has_intra_refresh,
            is_vrr_low_latency: self.is_vrr_low_latency,
            is_efficient: self.is_efficient,
            needs_stable_images: self.needs_stable_images,
            desk_client: String::from_utf8_lossy(unsafe { self.desk_client.as_bytes() })
                .into_owned(),
        })
    }
}

#[repr(C)]
struct RawRequest {
    stream: RawConfig,
    /// capture_source_e
    source: c_int,
    has_output: bool,
    output: RawStr,
    csc_mode: c_int,
    encoding_framerate: c_int,
    client_bitrate_kbps: c_int,
    rtx_hdr_peak_nits: c_int,
    hides_cursor: bool,
    is_quiet_idle: bool,
    packet_size: c_int,
    is_length_prefixed: bool,
    min_parity_shards: usize,
}

/// Streams until the session shuts down. Doesn't send after it returned, but the capture other
/// sessions use can still ask for the target until it frees the context.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_video_run(
    context: *mut c_void,
    callbacks: *const Callbacks,
    request: *const RawRequest,
) {
    let client = unsafe { Client::new(context, *callbacks) };
    let raw = unsafe { &*request };
    let Some(stream) = (unsafe { raw.stream.to_config() }) else {
        error!("Unknown video format");
        return;
    };
    let request =
        Request {
            stream,
            source: match raw.source {
                0 => Source::ActiveOutput,
                1 => Source::ExactOutput(raw.has_output.then(|| {
                    String::from_utf8_lossy(unsafe { raw.output.as_bytes() }).into_owned()
                })),
                _ => Source::Black,
            },
            csc_mode: raw.csc_mode,
            encoding_framerate: raw.encoding_framerate,
            client_bitrate_kbps: raw.client_bitrate_kbps,
            rtx_hdr_peak_nits: raw.rtx_hdr_peak_nits,
            hides_cursor: raw.hides_cursor,
            is_quiet_idle: raw.is_quiet_idle,
            packet_size: raw.packet_size,
            is_length_prefixed: raw.is_length_prefixed,
            min_parity_shards: raw.min_parity_shards,
        };
    if catch_unwind(AssertUnwindSafe(|| stream::run(client, request))).is_err() {
        error!("Encoding panicked; the stream ended");
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_video_get_replacements(
    packet: *const Packet,
    context: *mut c_void,
    write: unsafe extern "C" fn(context: *mut c_void, replacement: *const RawReplacement),
) {
    for replacement in unsafe { &*packet }.replacements.iter() {
        let raw = RawReplacement {
            old: replacement.old.as_slice().into(),
            new: replacement.new.as_slice().into(),
        };
        unsafe { write(context, &raw) };
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_video_free_packet(packet: *mut Packet) {
    drop(unsafe { Box::from_raw(packet) });
}
