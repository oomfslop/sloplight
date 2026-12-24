//! The C++ a session needs: the video capture and what the platform has no Rust for

use std::ffi::c_void;
use std::sync::OnceLock;

use super::Session;
use crate::http::RawStr;
use crate::stream::Frame;
#[cfg(windows)]
use crate::{WriteBytes, apps_api::write_bytes};

/// video::capture_source_e
pub const ACTIVE_OUTPUT: u8 = 0;
pub const EXACT_OUTPUT: u8 = 1;
pub const SYNTHETIC_BLACK: u8 = 2;

#[repr(C)]
struct RawConfig {
    width: i32,
    height: i32,
    framerate: i32,
    encoding_framerate: i32,
    framerate_x100: i32,
    bitrate: i32,
    client_requested_bitrate: i32,
    slices_per_frame: i32,
    num_ref_frames: i32,
    encoder_csc_mode: i32,
    video_format: i32,
    dynamic_range: i32,
    chroma_sampling_type: i32,
    enable_intra_refresh: i32,
    rtx_hdr_peak_nits: i32,
    packet_size: i32,
    pyrowave_min_parity_shards: usize,
    pyrowave_peer_link_bps: u64,
    pyrowave_peer_pace_bps: u64,
    /// Empty without one
    capture_output: RawStr,
    desk_client: RawStr,
    capture_source: u8,
    pyrowave_length_prefixed: bool,
    prefer_sdr_10bit: bool,
    force_sdr: bool,
    rtx_hdr_active: bool,
    input_only: bool,
    hide_cursor: bool,
    efficient: bool,
    quiet_idle: bool,
    vrr_low_latency: bool,
}

#[repr(C)]
pub struct RawCaps {
    pub hevc_mode: i32,
    pub av1_mode: i32,
    pub pyrowave_mode: i32,
    pub ref_frame_invalidation: bool,
    /// RTX HDR was built in
    pub truehdr: bool,
    pub features: u32,
}

#[repr(C)]
pub struct RawFeedback {
    pub kind: i32,
    pub controller: u16,
    pub from_vigem: bool,
    speaker_epoch: *mut c_void,
    data: *const u8,
    length: usize,
}

impl RawFeedback {
    /// Valid during the callback
    pub unsafe fn data(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.data, self.length) }
    }
}

#[repr(C)]
pub struct RawCursor {
    pub visible: bool,
    pub x: i32,
    pub y: i32,
    pub display_width: i32,
    pub display_height: i32,
    pub image_id: u64,
    pub system_cursor: i32,
    pub hot_x: i32,
    pub hot_y: i32,
    pub width: i32,
    pub height: i32,
    pub bgra: *const u8,
    pub length: usize,
}

type SendFrame =
    unsafe extern "C" fn(context: *mut c_void, channel: usize, frame: *const Frame) -> bool;

#[repr(C)]
pub struct Platform {
    open_capture: extern "C" fn() -> *mut c_void,
    close_capture: unsafe extern "C" fn(capture: *mut c_void),
    open_input: unsafe extern "C" fn(capture: *mut c_void) -> *mut c_void,
    run_capture: unsafe extern "C" fn(*mut c_void, config: *const RawConfig, channel: usize),
    shut_down_capture: unsafe extern "C" fn(capture: *mut c_void),
    request_idr: unsafe extern "C" fn(capture: *mut c_void),
    invalidate_ref_frames: unsafe extern "C" fn(capture: *mut c_void, first: i64, last: i64),
    set_bitrate: unsafe extern "C" fn(capture: *mut c_void, kbps: i32),
    #[cfg_attr(not(windows), allow(dead_code))]
    resize: unsafe extern "C" fn(capture: *mut c_void, width: i32, height: i32),
    take_hdr_mode: unsafe extern "C" fn(*mut c_void, enabled: *mut bool, metadata: *mut u8) -> bool,
    drain_feedback: unsafe extern "C" fn(
        capture: *mut c_void,
        context: *mut c_void,
        send: unsafe extern "C" fn(context: *mut c_void, message: *const RawFeedback) -> bool,
    ),
    pub open_frames: extern "C" fn() -> *mut c_void,
    pub close_frames: unsafe extern "C" fn(frames: *mut c_void),
    pub run_frames: unsafe extern "C" fn(
        frames: *mut c_void,
        context: *mut c_void,
        send: SendFrame,
    ),
    pub stop_frames: unsafe extern "C" fn(frames: *mut c_void),
    pub get_video_caps: extern "C" fn() -> RawCaps,
    pub add_cursor_hide_request: extern "C" fn(delta: i32),
    pub watch_cursor: unsafe extern "C" fn(
        context: *mut c_void,
        on_change: unsafe extern "C" fn(context: *mut c_void, cursor: *const RawCursor),
    ) -> *mut c_void,
    pub unwatch_cursor: unsafe extern "C" fn(watcher: *mut c_void),
    pub set_thread_priority: extern "C" fn(critical: bool),
    #[cfg(windows)]
    get_adapter_name: unsafe extern "C" fn(context: *mut c_void, write: WriteBytes),
    #[cfg(windows)]
    pub prepare_streaming: extern "C" fn(),
    #[cfg(windows)]
    pub finish_streaming: extern "C" fn(),
    #[cfg(target_os = "linux")]
    trace_timing: unsafe extern "C" fn(record: *const u8, length: usize),
}

static PLATFORM: OnceLock<Platform> = OnceLock::new();

pub fn platform() -> &'static Platform {
    PLATFORM.get().expect("rust_stream_init wasn't called")
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_init(platform: *const Platform) {
    let _ = PLATFORM.set(unsafe { std::ptr::read(platform) });
}

/// The adapter that renders the captured display, empty if unknown
pub fn get_adapter_name() -> String {
    #[cfg(windows)]
    {
        let mut name = Vec::new();
        unsafe { (platform().get_adapter_name)((&raw mut name).cast(), write_bytes) };
        return String::from_utf8_lossy(&name).into_owned();
    }
    #[cfg(not(windows))]
    String::new()
}

#[cfg(target_os = "linux")]
pub fn trace_timing(record: &str) {
    unsafe { (platform().trace_timing)(record.as_ptr(), record.len()) };
}

/// A session's video capture, whose requests any thread can make
pub struct Capture(*mut c_void);

unsafe impl Send for Capture {}
unsafe impl Sync for Capture {}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe { (platform().close_capture)(self.0) };
    }
}

impl Capture {
    pub fn new() -> Self {
        Capture((platform().open_capture)())
    }

    pub fn open_input(&self) -> *mut c_void {
        unsafe { (platform().open_input)(self.0) }
    }

    /// Captures and encodes until shut down
    pub fn run(&self, session: &Session, channel: usize, source: u8, output: Option<&str>) {
        let config = &session.config;
        let announce = &config.announce;
        let options = &session.launch.session;
        let raw = RawConfig {
            width: announce.width,
            height: announce.height,
            framerate: announce.framerate,
            encoding_framerate: announce.encoding_framerate,
            framerate_x100: announce.framerate_x100,
            bitrate: announce.bitrate,
            client_requested_bitrate: config.requested_bitrate,
            slices_per_frame: announce.slices_per_frame,
            num_ref_frames: announce.num_ref_frames,
            encoder_csc_mode: announce.encoder_csc_mode,
            video_format: announce.video_format,
            dynamic_range: announce.dynamic_range,
            chroma_sampling_type: announce.chroma_sampling_type,
            enable_intra_refresh: announce.enable_intra_refresh,
            rtx_hdr_peak_nits: config.rtx_hdr_peak_nits,
            packet_size: if config.is_pyrowave() {
                announce.packet_size
            } else {
                0
            },
            pyrowave_min_parity_shards: announce.min_required_fec_packets.max(2) as usize,
            pyrowave_peer_link_bps: announce.pyrowave_peer_link_bps,
            pyrowave_peer_pace_bps: announce.pyrowave_peer_pace_bps,
            capture_output: output.unwrap_or_default().into(),
            desk_client: if session.is_desk {
                options.client_uuid.as_str()
            } else {
                ""
            }
            .into(),
            capture_source: source,
            pyrowave_length_prefixed: config.is_pyrowave_length_prefixed,
            prefer_sdr_10bit: config.prefers_sdr_10bit,
            force_sdr: config.forces_sdr,
            rtx_hdr_active: config.is_rtx_hdr_active,
            input_only: session.is_input_only,
            hide_cursor: session.is_desk,
            efficient: options.efficient_encoding,
            quiet_idle: options.quiet_idle,
            vrr_low_latency: options.client_vrr_requested,
        };
        unsafe { (platform().run_capture)(self.0, &raw, channel) };
    }

    pub fn shut_down(&self) {
        unsafe { (platform().shut_down_capture)(self.0) };
    }

    pub fn request_idr(&self) {
        unsafe { (platform().request_idr)(self.0) };
    }

    pub fn invalidate_ref_frames(&self, first: i64, last: i64) {
        unsafe { (platform().invalidate_ref_frames)(self.0, first, last) };
    }

    pub fn set_bitrate(&self, kbps: i32) {
        unsafe { (platform().set_bitrate)(self.0, kbps) };
    }

    #[cfg(windows)]
    pub fn resize(&self, width: i32, height: i32) {
        unsafe { (platform().resize)(self.0, width, height) };
    }

    /// The new HDR mode with its SS_HDR_METADATA, once
    pub fn take_hdr_mode(&self) -> Option<(bool, [u8; 26])> {
        let (mut enabled, mut metadata) = (false, [0; 26]);
        unsafe { (platform().take_hdr_mode)(self.0, &mut enabled, metadata.as_mut_ptr()) }
            .then_some((enabled, metadata))
    }

    /// Passes the pending controller messages to `send`, which returns whether a message was sent
    /// or dropped on purpose
    pub fn drain_feedback(&self, mut send: impl FnMut(&RawFeedback) -> bool) {
        unsafe extern "C" fn call<F: FnMut(&RawFeedback) -> bool>(
            context: *mut c_void,
            message: *const RawFeedback,
        ) -> bool {
            unsafe { (*context.cast::<F>())(&*message) }
        }
        fn to_callback<F: FnMut(&RawFeedback) -> bool>(
            _: &F,
        ) -> unsafe extern "C" fn(*mut c_void, *const RawFeedback) -> bool {
            call::<F>
        }
        let callback = to_callback(&send);
        unsafe { (platform().drain_feedback)(self.0, (&raw mut send).cast(), callback) };
    }
}
