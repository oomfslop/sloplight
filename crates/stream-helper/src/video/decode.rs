use std::collections::VecDeque;
use std::ffi::{c_int, c_void};
use std::ops::Deref;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, Ordering};

use ffmpeg_sys_next::*;
use moonlight_common::*;

use crate::config::{VDS_FORCE_HARDWARE, VDS_FORCE_SOFTWARE};
use crate::contract::{Event, emit};
use crate::session::{UserEvent, push_user_event, request_quit};
use crate::stats::VIDEO_STATS;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    None,
    Software,
    Hardware,
}

pub struct Frame(*mut AVFrame);

// SAFETY: an AVFrame is plain refcounted data with no thread affinity
unsafe impl Send for Frame {}

impl Deref for Frame {
    type Target = AVFrame;

    fn deref(&self) -> &AVFrame {
        unsafe { &*self.0 }
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe { av_frame_free(&mut self.0) };
    }
}

static DECODER: Mutex<Option<Decoder>> = Mutex::new(None);
static NEXT_FRAME: Mutex<Option<Frame>> = Mutex::new(None);
static DECODER_SELECTION: AtomicI32 = AtomicI32::new(0);

/// The newest decoded frame not yet presented (sent with `UserEvent::FrameReady`)
pub fn take_frame() -> Option<Frame> {
    NEXT_FRAME.lock().unwrap().take()
}

/// Ends decoding (logging the stream's stats); later decode units are ignored
pub fn destroy_decoder() {
    DECODER.lock().unwrap().take();
    NEXT_FRAME.lock().unwrap().take();
}

pub fn get_availability(decoder_selection: i32, video_format: i32) -> Availability {
    if decoder_selection != VDS_FORCE_SOFTWARE && find_hardware_decoder(video_format).is_some() {
        Availability::Hardware
    } else if decoder_selection != VDS_FORCE_HARDWARE && find_software_decoder(video_format).is_some() {
        Availability::Software
    } else {
        Availability::None
    }
}

pub fn get_capabilities(decoder_selection: i32, video_format: i32) -> Option<c_int> {
    match get_availability(decoder_selection, video_format) {
        Availability::None => None,
        Availability::Hardware => Some(CAPABILITY_REFERENCE_FRAME_INVALIDATION_HEVC | CAPABILITY_REFERENCE_FRAME_INVALIDATION_AV1),
        Availability::Software => {
            // Slice up to 4 times for parallel CPU decoding, once slice per core
            let slices = get_cpu_count().min(4);
            info!("Encoder configured for {slices} slices per frame");
            Some(
                capability_slices_per_frame(slices as u8)
                    | CAPABILITY_REFERENCE_FRAME_INVALIDATION_HEVC
                    | CAPABILITY_REFERENCE_FRAME_INVALIDATION_AV1,
            )
        }
    }
}

pub fn create_callbacks(decoder_selection: i32, capabilities: c_int) -> DecoderRendererCallbacks {
    DECODER_SELECTION.store(decoder_selection, Ordering::Relaxed);
    let mut callbacks = unsafe { std::mem::zeroed::<DecoderRendererCallbacks>() };
    unsafe { LiInitializeVideoCallbacks(&mut callbacks) };
    callbacks.setup = Some(setup);
    callbacks.cleanup = Some(destroy_decoder_callback);
    callbacks.submit_decode_unit = Some(submit_decode_unit);
    callbacks.capabilities = capabilities;
    callbacks
}

fn get_cpu_count() -> c_int {
    unsafe { sdl3_sys::everything::SDL_GetNumLogicalCPUCores() }
}

fn get_codec_id(video_format: i32) -> Option<AVCodecID> {
    if video_format & VIDEO_FORMAT_MASK_H264 != 0 {
        Some(AVCodecID::AV_CODEC_ID_H264)
    } else if video_format & VIDEO_FORMAT_MASK_H265 != 0 {
        Some(AVCodecID::AV_CODEC_ID_HEVC)
    } else if video_format & VIDEO_FORMAT_MASK_AV1 != 0 {
        Some(AVCodecID::AV_CODEC_ID_AV1)
    } else {
        None
    }
}

fn find_software_decoder(video_format: i32) -> Option<*const AVCodec> {
    let codec = match get_codec_id(video_format)? {
        // FFmpeg's own AV1 decoder only works with a hwaccel
        AVCodecID::AV_CODEC_ID_AV1 => unsafe { avcodec_find_decoder_by_name(c"libdav1d".as_ptr()) },
        id => unsafe { avcodec_find_decoder(id) },
    };
    (!codec.is_null()).then_some(codec)
}

#[cfg(target_os = "macos")]
fn find_hardware_decoder(video_format: i32) -> Option<*const AVCodec> {
    #[link(name = "VideoToolbox", kind = "framework")]
    unsafe extern "C" {
        fn VTIsHardwareDecodeSupported(codec_type: u32) -> u8;
    }
    if video_format & VIDEO_FORMAT_MASK_YUV444 != 0 {
        return None;
    }
    let codec_id = get_codec_id(video_format)?;
    let codec_type = match codec_id {
        AVCodecID::AV_CODEC_ID_H264 => u32::from_be_bytes(*b"avc1"),
        AVCodecID::AV_CODEC_ID_HEVC => u32::from_be_bytes(*b"hvc1"),
        _ => u32::from_be_bytes(*b"av01"),
    };
    if unsafe { VTIsHardwareDecodeSupported(codec_type) } == 0 {
        return None;
    }
    let codec = unsafe { avcodec_find_decoder(codec_id) };
    let codec = if codec_id == AVCodecID::AV_CODEC_ID_AV1 { unsafe { avcodec_find_decoder_by_name(c"av1".as_ptr()) } } else { codec };
    (!codec.is_null() && has_hw_config(codec, AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX)).then_some(codec)
}

#[cfg(not(target_os = "macos"))]
fn find_hardware_decoder(_: i32) -> Option<*const AVCodec> {
    None
}

fn has_hw_config(codec: *const AVCodec, device_type: AVHWDeviceType) -> bool {
    (0..)
        .map_while(|i| unsafe { avcodec_get_hw_config(codec, i).as_ref() })
        .any(|c| c.device_type == device_type && c.methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as c_int != 0)
}

unsafe extern "C" fn get_hw_format(ctx: *mut AVCodecContext, formats: *const AVPixelFormat) -> AVPixelFormat {
    let mut f = formats;
    while unsafe { *f } != AVPixelFormat::AV_PIX_FMT_NONE {
        if unsafe { *f } == AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX {
            return unsafe { *f };
        }
        f = unsafe { f.add(1) };
    }
    unsafe { avcodec_default_get_format(ctx, formats) }
}

struct Decoder {
    ctx: *mut AVCodecContext,
    packet: *mut AVPacket,
    video_format: i32,
    buffer: Vec<u8>,
    enqueue_times_us: VecDeque<u64>,
    frames_in: u32,
    last_frame_number: i32,
    consecutive_failed_decodes: u32,
}

// SAFETY: the codec context is only used under the DECODER lock
unsafe impl Send for Decoder {}

impl Decoder {
    fn new(video_format: i32, width: i32, height: i32) -> Option<Decoder> {
        let selection = DECODER_SELECTION.load(Ordering::Relaxed);
        let hardware = (selection != VDS_FORCE_SOFTWARE).then(|| find_hardware_decoder(video_format)).flatten();
        let software = (selection != VDS_FORCE_HARDWARE).then(|| find_software_decoder(video_format)).flatten();
        let ctx = hardware
            .and_then(|codec| open_codec(codec, width, height, true))
            .or_else(|| software.and_then(|codec| open_codec(codec, width, height, false)))?;
        let packet = unsafe { av_packet_alloc() };
        if packet.is_null() {
            unsafe { avcodec_free_context(&mut { ctx }) };
            return None;
        }
        Some(Decoder {
            ctx,
            packet,
            video_format,
            buffer: Vec::new(),
            enqueue_times_us: VecDeque::new(),
            frames_in: 0,
            last_frame_number: 0,
            consecutive_failed_decodes: 0,
        })
    }

    fn submit(&mut self, du: &DecodeUnit) -> c_int {
        // If this is the first frame, reject anything that's not an IDR frame
        if self.frames_in == 0 && du.frame_type != FRAME_TYPE_IDR {
            return DR_NEED_IDR;
        }
        self.count_received_frame(du);

        self.buffer.clear();
        let mut entry = du.buffer_list;
        while let Some(e) = unsafe { entry.as_ref() } {
            self.buffer.extend_from_slice(unsafe { std::slice::from_raw_parts(e.data.cast::<u8>(), e.length as usize) });
            entry = e.next;
        }
        let size = self.buffer.len();
        self.buffer.resize(size + AV_INPUT_BUFFER_PADDING_SIZE as usize, 0);
        unsafe {
            (*self.packet).data = self.buffer.as_mut_ptr();
            (*self.packet).size = size as c_int;
            (*self.packet).flags = if du.frame_type == FRAME_TYPE_IDR { AV_PKT_FLAG_KEY as c_int } else { 0 };
        }

        let submit_start_us = LiGetMicroseconds();
        let err = unsafe { avcodec_send_packet(self.ctx, self.packet) };
        VIDEO_STATS.lock().unwrap().active.total_submit_time_us += LiGetMicroseconds() - submit_start_us;
        if err < 0 {
            warn!("avcodec_send_packet() failed: {} (frame {})", get_error_text(err), du.frame_number);
            self.count_failed_decode();
            return DR_NEED_IDR;
        }
        self.enqueue_times_us.push_back(du.enqueue_time_us);
        self.frames_in += 1;
        self.receive_frames();
        DR_OK
    }

    fn count_received_frame(&mut self, du: &DecodeUnit) {
        let mut stats = VIDEO_STATS.lock().unwrap();
        let now = LiGetMicroseconds();
        if self.last_frame_number == 0 {
            stats.active.measurement_start_us = now;
        } else {
            // Any frame number greater than last + 1 represents a dropped frame
            let dropped = (du.frame_number - (self.last_frame_number + 1)).max(0) as u32;
            stats.active.network_dropped_frames += dropped;
            stats.active.total_frames += dropped;
        }
        self.last_frame_number = du.frame_number;

        // Flip stats windows roughly every second
        if now > stats.active.measurement_start_us + 1_000_000 {
            let active = stats.active;
            active.add_to(&mut stats.global);
            stats.last = active;
            stats.active = Default::default();
            stats.active.measurement_start_us = now;
        }

        let active = &mut stats.active;
        if du.frame_host_processing_latency != 0 {
            active.min_host_processing_latency = match active.min_host_processing_latency {
                0 => du.frame_host_processing_latency,
                min => min.min(du.frame_host_processing_latency),
            };
            active.frames_with_host_processing_latency += 1;
        }
        active.max_host_processing_latency = active.max_host_processing_latency.max(du.frame_host_processing_latency);
        active.total_host_processing_latency += du.frame_host_processing_latency as u32;
        active.received_frames += 1;
        active.total_frames += 1;
        active.total_reassembly_time_us += du.enqueue_time_us - du.receive_time_us;
    }

    fn count_failed_decode(&mut self) {
        self.consecutive_failed_decodes += 1;
        if self.consecutive_failed_decodes == 20 {
            error!("Resetting decoder due to consistent failure");
            let codec = unsafe { (*self.ctx).codec };
            let hardware = unsafe { !(*self.ctx).hw_device_ctx.is_null() };
            let (width, height) = unsafe { ((*self.ctx).width, (*self.ctx).height) };
            if let Some(ctx) = open_codec(codec, width, height, hardware) {
                unsafe { avcodec_free_context(&mut self.ctx) };
                self.ctx = ctx;
                self.frames_in = 0;
                self.enqueue_times_us.clear();
            }
            self.consecutive_failed_decodes = 0;
        }
    }

    fn receive_frames(&mut self) {
        loop {
            let mut frame = Frame(unsafe { av_frame_alloc() });
            if frame.0.is_null() {
                return;
            }
            let err = unsafe { avcodec_receive_frame(self.ctx, frame.0) };
            if err == AVERROR(EAGAIN) || err == AVERROR_EOF {
                return;
            }
            if err < 0 {
                warn!("avcodec_receive_frame() failed: {}", get_error_text(err));
                self.count_failed_decode();
                // Just in case the error resulted in the loss of the frame,
                // request an IDR frame to reset our decoder state.
                LiRequestIdrFrame();
                return;
            }
            if frame.format == AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as c_int {
                let Some(transferred) = transfer_hw_frame(&frame) else {
                    self.count_failed_decode();
                    LiRequestIdrFrame();
                    return;
                };
                frame = transferred;
            }
            self.consecutive_failed_decodes = 0;

            let now = LiGetMicroseconds();
            unsafe { (*frame.0).pkt_dts = now as i64 };
            let mut stats = VIDEO_STATS.lock().unwrap();
            if let Some(enqueue_time_us) = self.enqueue_times_us.pop_front() {
                // Time in the decoder and the decode unit queue is decoding time
                stats.active.total_decode_time_us += now - enqueue_time_us;
            }
            stats.active.decoded_frames += 1;
            if NEXT_FRAME.lock().unwrap().replace(frame).is_some() {
                stats.active.pacer_dropped_frames += 1;
            } else {
                push_user_event(UserEvent::FrameReady, null_mut());
            }
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let (width, height) = unsafe { ((*self.ctx).width, (*self.ctx).height) };
        unsafe {
            av_packet_free(&mut self.packet);
            avcodec_free_context(&mut self.ctx);
        }
        let mut stats = VIDEO_STATS.lock().unwrap();
        stats.global.log("Global video stats", self.video_format, width, height);
        *stats = Default::default();
    }
}

fn open_codec(codec: *const AVCodec, width: i32, height: i32, hardware: bool) -> Option<*mut AVCodecContext> {
    let mut ctx = unsafe { avcodec_alloc_context3(codec) };
    let c = unsafe { ctx.as_mut() }?;
    c.flags |= AV_CODEC_FLAG_LOW_DELAY as c_int;
    // Allow display of corrupt frames and frames missing references
    c.flags |= AV_CODEC_FLAG_OUTPUT_CORRUPT as c_int;
    c.flags2 |= AV_CODEC_FLAG2_SHOW_ALL as c_int;
    // Report decoding errors to allow us to request a key frame
    c.err_recognition = AV_EF_EXPLODE as c_int;
    c.width = width;
    c.height = height;
    c.pkt_timebase = AVRational { num: 1, den: 90000 };
    if hardware {
        c.thread_count = 1;
        c.get_format = Some(get_hw_format);
        let err = unsafe {
            av_hwdevice_ctx_create(&mut c.hw_device_ctx, AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX, null(), null_mut(), 0)
        };
        if err < 0 {
            warn!("Failed to create VideoToolbox device: {}", get_error_text(err));
            unsafe { avcodec_free_context(&mut ctx) };
            return None;
        }
    } else {
        c.thread_type = FF_THREAD_SLICE as c_int;
        c.thread_count = get_cpu_count().min(4);
    }
    let err = unsafe { avcodec_open2(ctx, codec, null_mut()) };
    if err < 0 {
        error!("Unable to open decoder {}: {}", get_codec_name(codec), get_error_text(err));
        unsafe { avcodec_free_context(&mut ctx) };
        return None;
    }
    info!("Using {} decoder {}", if hardware { "VideoToolbox" } else { "software" }, get_codec_name(codec));
    Some(ctx)
}

fn transfer_hw_frame(frame: &Frame) -> Option<Frame> {
    let out = Frame(unsafe { av_frame_alloc() });
    if out.0.is_null() {
        return None;
    }
    let err = unsafe { av_hwframe_transfer_data(out.0, frame.0, 0) };
    if err < 0 {
        warn!("av_hwframe_transfer_data() failed: {}", get_error_text(err));
        return None;
    }
    unsafe { av_frame_copy_props(out.0, frame.0) };
    Some(out)
}

fn get_codec_name(codec: *const AVCodec) -> String {
    unsafe { std::ffi::CStr::from_ptr((*codec).name) }.to_string_lossy().into_owned()
}

fn get_error_text(err: c_int) -> String {
    let mut text = [0 as std::ffi::c_char; 256];
    unsafe { av_strerror(err, text.as_mut_ptr(), text.len()) };
    unsafe { std::ffi::CStr::from_ptr(text.as_ptr()) }.to_string_lossy().into_owned()
}

unsafe extern "C" fn setup(video_format: c_int, width: c_int, height: c_int, fps: c_int, _: *mut c_void, _: c_int) -> c_int {
    info!("Video stream is {width}x{height}x{fps} (format 0x{video_format:x})");
    let decoder = Decoder::new(video_format, width, height);
    if decoder.is_none() {
        error!("Failed to create the video decoder");
        emit(Event::LaunchError {
            text: "Unable to initialize video decoder. Please check your streaming settings and try again.".into(),
        });
        request_quit();
    }
    *DECODER.lock().unwrap() = decoder;
    0
}

unsafe extern "C" fn destroy_decoder_callback() {
    destroy_decoder();
}

unsafe extern "C" fn submit_decode_unit(du: *mut DecodeUnit) -> c_int {
    // The decoder is going away when the lock is taken: ignore anything coming
    // in until the IDR frame request of a new one
    let Ok(mut decoder) = DECODER.try_lock() else { return DR_OK };
    match decoder.as_mut() {
        Some(decoder) => decoder.submit(unsafe { &*du }),
        None => DR_OK,
    }
}
