use std::collections::{HashSet, VecDeque};
use std::ffi::{CStr, CString, c_int, c_uint, c_void};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use ffmpeg_sys_next::*;
use moonlight_common::*;
use sdl3_sys::everything::*;

use super::pacer::{PACER_MAX_OUTSTANDING_FRAMES, Pacer};
use super::*;
use crate::config::{Settings, VDS_FORCE_HARDWARE, VDS_FORCE_SOFTWARE};
use crate::overlay::{self, OverlayType};
use crate::stats::{VIDEO_STATS, VideoStats};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    None,
    Software,
    Hardware,
}

pub struct DecoderProperties {
    pub capabilities: c_int,
    pub color_space: c_int,
    pub color_range: c_int,
}

const MAX_SLICES: c_int = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TestMode {
    // No test frame and prepare for rendering
    NoTesting,
    // Submit only the test frame and do not prepare for rendering
    TestFrameOnly,
    // Submit the test frame and prepare for rendering
    TestFrame,
}

// The stream's decoder: created, replaced and destroyed on the main thread
pub(super) static DECODER: Mutex<Option<VideoDecoder>> = Mutex::new(None);
// Format, width, height and frame rate from the connection's video setup
pub(super) static ACTIVE_VIDEO: Mutex<(i32, i32, i32, i32)> = Mutex::new((0, 0, 0, 0));

pub fn get_availability(vds: i32, video_format: i32, width: i32, height: i32, frame_rate: i32) -> Availability {
    let params = DecoderParams {
        window: null_mut(),
        vds,
        renderer: RS_PROBE_ONLY,
        video_format,
        width,
        height,
        frame_rate,
        enable_vsync: false,
        enable_frame_pacing: false,
        test_only: true,
    };
    match choose_decoder(&params) {
        None => Availability::None,
        Some(decoder) if decoder.is_hardware_accelerated() => Availability::Hardware,
        Some(_) => Availability::Software,
    }
}

pub fn get_decoder_properties(settings: &Settings, video_format: i32, width: i32, height: i32, frame_rate: i32) -> Option<DecoderProperties> {
    // NB: We pass the real renderer selection rather than RS_PROBE_ONLY
    // here because this is the renderer the stream will use.
    let decoder = choose_decoder(&DecoderParams {
        window: null_mut(),
        vds: settings.video_decoder_selection,
        renderer: settings.renderer_selection,
        video_format,
        width,
        height,
        frame_rate,
        enable_vsync: false,
        enable_frame_pacing: false,
        test_only: true,
    })?;
    let color_space = match get_env_override("COLOR_SPACE_OVERRIDE") {
        Some(value) => {
            warn!("Using colorspace override: {value}");
            value
        }
        None => decoder.renderer.get_decoder_colorspace(),
    };
    let color_range = match get_env_override("COLOR_RANGE_OVERRIDE") {
        Some(value) => {
            warn!("Using color range override: {value}");
            value
        }
        None => decoder.renderer.get_decoder_color_range(),
    };
    Some(DecoderProperties { capabilities: decoder.get_decoder_capabilities(), color_space, color_range })
}

pub fn create_callbacks(capabilities: c_int) -> DecoderRendererCallbacks {
    let mut callbacks = unsafe { std::mem::zeroed::<DecoderRendererCallbacks>() };
    unsafe { LiInitializeVideoCallbacks(&mut callbacks) };
    callbacks.setup = Some(setup);
    // We pull decode units from our own decoder thread
    callbacks.capabilities = capabilities;
    callbacks
}

unsafe extern "C" fn setup(video_format: c_int, width: c_int, height: c_int, frame_rate: c_int, _: *mut c_void, _: c_int) -> c_int {
    *ACTIVE_VIDEO.lock().unwrap() = (video_format, width, height, frame_rate);
    // Defer decoder setup until we've started streaming (the window shows)
    info!("Video stream is {width}x{height}x{frame_rate} (format 0x{video_format:x})");
    0
}

pub unsafe extern "C" fn set_hdr_mode(enabled: bool) {
    // If we're in the process of recreating our decoder when we get
    // this callback, we'll drop it. The main thread will make the
    // callback when it finishes creating the new decoder.
    if let Ok(decoder) = DECODER.try_lock()
        && let Some(decoder) = decoder.as_ref()
    {
        decoder.renderer.set_hdr_mode(enabled);
    }
}

pub fn destroy_decoder() {
    let decoder = DECODER.lock().unwrap().take();
    drop(decoder);
}

pub(super) fn choose_decoder(params: &DecoderParams) -> Option<VideoDecoder> {
    info!("V-sync {}", if params.enable_vsync { "enabled" } else { "disabled" });
    let decoder = VideoDecoder::initialize(params);
    match decoder {
        Some(_) => info!("FFmpeg-based video decoder chosen"),
        None => error!("Unable to load FFmpeg decoder"),
    }
    decoder
}

#[derive(Clone, Copy)]
enum RendererChoice {
    #[cfg(target_os = "macos")]
    Metal { hw_accel: bool },
    #[cfg(target_os = "macos")]
    SampleLayer,
    #[cfg(windows)]
    D3d11(super::d3d11::FrameSource),
    #[cfg(not(target_os = "macos"))]
    Vulkan(super::vulkan::FrameSource),
}

impl RendererChoice {
    #[cfg(target_os = "macos")]
    const SOFTWARE: RendererChoice = RendererChoice::Metal { hw_accel: false };
    #[cfg(windows)]
    const SOFTWARE: RendererChoice = RendererChoice::D3d11(super::d3d11::FrameSource::Software);
    #[cfg(target_os = "linux")]
    const SOFTWARE: RendererChoice = RendererChoice::Vulkan(super::vulkan::FrameSource::Software);

    fn get_type(self) -> RendererType {
        match self {
            #[cfg(target_os = "macos")]
            RendererChoice::Metal { .. } => RendererType::VtMetal,
            #[cfg(target_os = "macos")]
            RendererChoice::SampleLayer => RendererType::VtSampleLayer,
            #[cfg(windows)]
            RendererChoice::D3d11(source) => source.get_renderer_type(),
            #[cfg(not(target_os = "macos"))]
            RendererChoice::Vulkan(source) => source.get_renderer_type(),
        }
    }

    fn create(self, params: &DecoderParams) -> Result<Arc<dyn Renderer>, InitFailure> {
        match self {
            #[cfg(target_os = "macos")]
            RendererChoice::Metal { hw_accel } => Ok(super::metal::MetalRenderer::new(hw_accel, params)?),
            #[cfg(target_os = "macos")]
            RendererChoice::SampleLayer => Ok(super::sample_layer::SampleLayerRenderer::new(params)?),
            #[cfg(windows)]
            RendererChoice::D3d11(source) => Ok(super::d3d11::D3d11Renderer::new(source, params)?),
            #[cfg(not(target_os = "macos"))]
            RendererChoice::Vulkan(source) => Ok(super::vulkan::VulkanRenderer::new(source, params)?),
        }
    }
}

fn get_codec_name(codec: *const AVCodec) -> String {
    unsafe { CStr::from_ptr((*codec).name) }.to_string_lossy().into_owned()
}

fn get_codec_capabilities(codec: *const AVCodec) -> c_int {
    let caps = unsafe { (*codec).capabilities };
    // There are a bunch of out-of-tree OMX decoder implementations
    // from various SBC manufacturers that all seem to forget to set
    // AV_CODEC_CAP_HARDWARE (probably because the upstream OMX code
    // also doesn't set it). Avoid a false decoder warning on startup
    // by setting it ourselves.
    if get_codec_name(codec).to_lowercase().ends_with("_omx") { caps | AV_CODEC_CAP_HARDWARE as c_int } else { caps }
}

fn is_hardware_codec(codec: *const AVCodec) -> bool {
    get_codec_capabilities(codec) & AV_CODEC_CAP_HARDWARE as c_int != 0
}

fn get_decoders() -> impl Iterator<Item = *const AVCodec> {
    let mut opaque = null_mut();
    std::iter::from_fn(move || {
        let codec = unsafe { av_codec_iterate(&mut opaque) };
        (!codec.is_null()).then_some(codec)
    })
    .filter(|&codec| unsafe { av_codec_is_decoder(codec) } != 0)
}

fn get_hw_configs(codec: *const AVCodec) -> impl Iterator<Item = *const AVCodecHWConfig> {
    (0..).map_while(move |i| {
        let config = unsafe { avcodec_get_hw_config(codec, i) };
        (!config.is_null()).then_some(config)
    })
}

fn get_pixel_formats(codec: *const AVCodec) -> Option<Vec<AVPixelFormat>> {
    let mut formats: *const AVPixelFormat = null();
    let err = unsafe {
        avcodec_get_supported_config(
            null(),
            codec,
            AVCodecConfig::AV_CODEC_CONFIG_PIX_FORMAT,
            0,
            (&raw mut formats).cast(),
            null_mut(),
        )
    };
    if err < 0 || formats.is_null() {
        return None;
    }
    let mut list = Vec::new();
    while unsafe { *formats.add(list.len()) } != AVPixelFormat::AV_PIX_FMT_NONE {
        list.push(unsafe { *formats.add(list.len()) });
    }
    Some(list)
}

fn is_decoder_match_for_params(codec: *const AVCodec, video_format: i32) -> bool {
    let id = unsafe { (*codec).id };
    (video_format & VIDEO_FORMAT_MASK_H264 != 0 && id == AVCodecID::AV_CODEC_ID_H264)
        || (video_format & VIDEO_FORMAT_MASK_H265 != 0 && id == AVCodecID::AV_CODEC_ID_HEVC)
        || (video_format & VIDEO_FORMAT_MASK_AV1 != 0 && id == AVCodecID::AV_CODEC_ID_AV1)
}

fn is_zero_copy_format(format: AVPixelFormat) -> bool {
    unsafe { av_pix_fmt_desc_get(format).as_ref() }.is_some_and(|desc| desc.flags & AV_PIX_FMT_FLAG_HWACCEL as u64 != 0)
}

fn is_separate_test_decoder_required(codec: *const AVCodec) -> bool {
    // We can generally reuse the test decoder for real rendering as long as
    // the decoder can handle a change in surface sizes while streaming.
    // We know v4l2m2m can't handle this, so let's just opt-out all
    // non-hwaccel decoders just to be safe.
    if let Some(value) = get_env_override("SEPARATE_TEST_DECODER") {
        return value != 0;
    }
    // The core AV1 hwaccel decoding code (as of FFmpeg 8.0.1) does
    // not correctly reinitialize the codec context when the frame
    // size changes, so always use a separate test decoder for AV1
    // until this is fixed.
    is_hardware_codec(codec) || get_codec_name(codec) == "av1"
}

fn create_hwaccel_renderer(config: &AVCodecHWConfig, params: &DecoderParams, pass: i32) -> Option<RendererChoice> {
    if config.methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as c_int == 0 {
        return None;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = params;
    match (pass, config.device_type) {
        // First pass using our top-tier hwaccel implementations
        // (Metal explicitly selected and probe-only, since Metal is cheap to instantiate)
        #[cfg(target_os = "macos")]
        (0, AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX) if params.renderer == RS_AVSBDL => Some(RendererChoice::SampleLayer),
        #[cfg(target_os = "macos")]
        (0, AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX) => Some(RendererChoice::Metal { hw_accel: true }),
        // Second pass: use the older AVSampleBufferDisplayLayer if Metal cannot be used
        #[cfg(target_os = "macos")]
        (1, AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX) => Some(RendererChoice::SampleLayer),
        #[cfg(windows)]
        (0, AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA) => Some(RendererChoice::D3d11(super::d3d11::FrameSource::D3d11va)),
        // Some old drivers decode with DXVA2 but not with D3D11VA
        #[cfg(windows)]
        (1, AVHWDeviceType::AV_HWDEVICE_TYPE_DXVA2) => Some(RendererChoice::D3d11(super::d3d11::FrameSource::Dxva2)),
        #[cfg(target_os = "linux")]
        (0, AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI) => Some(RendererChoice::Vulkan(super::vulkan::FrameSource::Vaapi)),
        // Covers NVIDIA on Linux, and what D3D11VA can't decode on Windows
        #[cfg(not(target_os = "macos"))]
        (0, AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN) => Some(RendererChoice::Vulkan(super::vulkan::FrameSource::VulkanVideo)),
        _ => None,
    }
}

struct Initializer<'a> {
    params: &'a DecoderParams,
    failed_renderers: HashSet<RendererType>,
    /// No GPU here decodes these, so other hwaccels aren't worth trying
    unsupported_codecs: HashSet<*const AVCodec>,
}

impl Initializer<'_> {
    fn find_decoder(&mut self) -> Option<VideoDecoder> {
        let video_format = self.params.video_format;

        // First try decoders that the user has manually specified via environment variables.
        for (var, mask, label) in [
            ("H264_DECODER_HINT", VIDEO_FORMAT_MASK_H264, "H.264"),
            ("HEVC_DECODER_HINT", VIDEO_FORMAT_MASK_H265, "HEVC"),
            ("AV1_DECODER_HINT", VIDEO_FORMAT_MASK_AV1, "AV1"),
        ] {
            let Ok(hint) = std::env::var(var) else { continue };
            if hint.is_empty() || video_format & mask == 0 {
                continue;
            }
            let codec = CString::new(hint.clone()).map_or(null(), |name| unsafe { avcodec_find_decoder_by_name(name.as_ptr()) });
            if let Some(decoder) = self.try_initialize_renderer_for_unknown_decoder(codec, true) {
                warn!("Using custom {label} decoder ({var}): {hint}");
                return Some(decoder);
            }
            error!("Custom {label} decoder ({var}) failed to load: {hint}");
        }

        // Look for a hardware decoder first unless software-only
        if self.params.vds != VDS_FORCE_SOFTWARE {
            // Try tier 1 hwaccel decoders first
            if let Some(decoder) = self.try_initialize_hwaccel_decoder(0) {
                return Some(decoder);
            }

            // Iterate through non-hwaccel and non-standard hwaccel hardware decoders that have AV_CODEC_CAP_HARDWARE set.
            //
            // We first try to find decoders with a hwaccel format that can be rendered without CPU copyback.
            // Failing that, we will accept a decoder that only supports copyback (or one with unknown pixfmts).
            for zero_copy in [true, false] {
                if let Some(decoder) = self.try_initialize_non_hwaccel_decoder(zero_copy) {
                    return Some(decoder);
                }
            }

            // Try the remaining tiers of hwaccel decoders
            if let Some(decoder) = self.try_initialize_hwaccel_decoder(1) {
                return Some(decoder);
            }
        }

        // Iterate through all software decoders if allowed
        if self.params.vds != VDS_FORCE_HARDWARE {
            // NB: We can't skip hwaccel decoders here because they can be both
            // hardware and software depending on whether an hwaccel is supplied.
            // Instead, we tell try_initialize_renderer_for_unknown_decoder() not to
            // try hwaccel for this decoder.
            for codec in get_decoders().filter(|&c| is_decoder_match_for_params(c, video_format) && !is_hardware_codec(c)) {
                if let Some(decoder) = self.try_initialize_renderer_for_unknown_decoder(codec, false) {
                    return Some(decoder);
                }
            }
        }

        error!("Unable to find working decoder for format: {video_format:x}");
        None
    }

    fn try_initialize_hwaccel_decoder(&mut self, pass: i32) -> Option<VideoDecoder> {
        let video_format = self.params.video_format;
        let codecs = get_decoders()
            .filter(|&c| is_decoder_match_for_params(c, video_format) && !is_hardware_codec(c));
        for codec in codecs.collect::<Vec<_>>() {
            if self.unsupported_codecs.contains(&codec) {
                continue;
            }
            // Look for the first matching hwaccel hardware decoder
            for config in get_hw_configs(codec) {
                let choice = create_hwaccel_renderer(unsafe { &*config }, self.params, pass);
                match self.try_initialize_renderer(codec, AVPixelFormat::AV_PIX_FMT_NONE, config, choice) {
                    Ok(decoder) => return Some(decoder),
                    Err(InitFailure::NoHardwareSupport) => {
                        info!("Skipping remaining hwaccels due lack of hardware support for specified codec");
                        self.unsupported_codecs.insert(codec);
                        break;
                    }
                    Err(_) => {}
                }
            }
        }
        None
    }

    fn try_initialize_non_hwaccel_decoder(&mut self, zero_copy: bool) -> Option<VideoDecoder> {
        let video_format = self.params.video_format;
        let codecs = get_decoders()
            .filter(|&c| is_decoder_match_for_params(c, video_format) && is_hardware_codec(c))
            .filter(|&c| !zero_copy || get_pixel_formats(c).unwrap_or_default().into_iter().any(is_zero_copy_format));
        for codec in codecs.collect::<Vec<_>>() {
            // Try to initialize this decoder both as hwaccel and non-hwaccel
            if let Some(decoder) = self.try_initialize_renderer_for_unknown_decoder(codec, true) {
                return Some(decoder);
            }
        }
        None
    }

    fn try_initialize_renderer_for_unknown_decoder(&mut self, codec: *const AVCodec, try_hwaccel: bool) -> Option<VideoDecoder> {
        if codec.is_null() {
            return None;
        }

        // This might be a hwaccel decoder, so try any hw configs first
        if try_hwaccel {
            for pass in 0..=1 {
                for config in get_hw_configs(codec) {
                    let choice = create_hwaccel_renderer(unsafe { &*config }, self.params, pass);
                    match self.try_initialize_renderer(codec, AVPixelFormat::AV_PIX_FMT_NONE, config, choice) {
                        Ok(decoder) => return Some(decoder),
                        Err(InitFailure::NoHardwareSupport) => {
                            info!("Skipping remaining hwaccels due lack of hardware support for specified codec");
                            return None;
                        }
                        Err(_) => {}
                    }
                }
            }
        }

        let Some(mut formats) = get_pixel_formats(codec) else {
            // Supported output pixel formats are unknown. We'll just try the renderer and hope it can cope.
            return self.try_initialize_renderer(codec, AVPixelFormat::AV_PIX_FMT_NONE, null(), Some(RendererChoice::SOFTWARE)).ok();
        };
        let video_format = self.params.video_format;
        formats.retain(|&f| is_software_format_supported(video_format, f));
        formats.sort_by_key(|&f| f != get_preferred_pixel_format(video_format));
        for format in formats {
            if let Ok(decoder) = self.try_initialize_renderer(codec, format, null(), Some(RendererChoice::SOFTWARE)) {
                return Some(decoder);
            }
        }
        warn!("No renderer can handle output from decoder: {}", get_codec_name(codec));
        None
    }

    fn initialize_renderer_internal(&mut self, choice: RendererChoice, params: &DecoderParams) -> Result<Arc<dyn Renderer>, InitFailure> {
        let renderer_type = choice.get_type();
        if self.failed_renderers.contains(&renderer_type) {
            info!("Skipping '{}' due to prior failure", renderer_type.get_name());
            return Err(InitFailure::Unknown);
        }
        let renderer = choice.create(params);
        if renderer.as_ref().err() == Some(&InitFailure::NoSoftwareSupport) {
            self.failed_renderers.insert(renderer_type);
            info!("'{}' failed to initialize. It will not be tried again.", renderer_type.get_name());
        }
        renderer
    }

    fn try_initialize_renderer(
        &mut self,
        codec: *const AVCodec,
        required_format: AVPixelFormat,
        hw_config: *const AVCodecHWConfig,
        choice: Option<RendererChoice>,
    ) -> Result<VideoDecoder, InitFailure> {
        let separate_test_decoder = is_separate_test_decoder_required(codec);
        // Setup the test decoder parameters using the dimensions for the test frame. These are
        // used to populate the AVCodecContext fields of the same names.
        let test_params = DecoderParams {
            width: if separate_test_decoder { 1280 } else { self.params.width },
            height: if separate_test_decoder { 720 } else { self.params.height },
            ..*self.params
        };
        let choice = choice.ok_or(InitFailure::Unknown)?;
        let renderer = self.initialize_renderer_internal(choice, &test_params)?;
        let test_mode = if self.params.test_only || separate_test_decoder { TestMode::TestFrameOnly } else { TestMode::TestFrame };
        let decoder = VideoDecoder::complete_initialization(
            codec,
            required_format,
            hw_config,
            renderer,
            &test_params,
            test_mode,
            #[cfg(target_os = "macos")]
            None,
        )
            .ok_or(InitFailure::Unknown)?;
        if self.params.test_only || !separate_test_decoder {
            return Ok(decoder);
        }

        info!("Not reusing test decoder for {}", get_codec_name(codec));
        // The test worked, so now let's initialize it for real
        drop(decoder);
        let decoder = self.initialize_renderer_internal(choice, self.params).and_then(|renderer| {
            VideoDecoder::complete_initialization(
                codec,
                required_format,
                hw_config,
                renderer,
                self.params,
                TestMode::NoTesting,
                #[cfg(target_os = "macos")]
                None,
            )
                .ok_or(InitFailure::Unknown)
        });
        if decoder.is_err() {
            error!("Decoder failed to initialize after successful test");
        }
        decoder
    }
}

struct FormatChoice {
    hw_format: Option<AVPixelFormat>,
    required_format: AVPixelFormat,
    renderer: Arc<dyn Renderer>,
    video_format: i32,
}

unsafe extern "C" fn get_format(ctx: *mut AVCodecContext, formats: *const AVPixelFormat) -> AVPixelFormat {
    let choice = unsafe { &*(*ctx).opaque.cast::<FormatChoice>() };
    let formats = (0..).map(|i| unsafe { *formats.add(i) }).take_while(|&f| f != AVPixelFormat::AV_PIX_FMT_NONE);
    let desired = choice.hw_format.unwrap_or(if choice.required_format != AVPixelFormat::AV_PIX_FMT_NONE {
        choice.required_format
    } else {
        get_preferred_pixel_format(choice.video_format)
    });
    let prepare_format = |format| {
        if choice.renderer.prepare_decoder_context_in_get_format(unsafe { &mut *ctx }, format) {
            format
        } else {
            AVPixelFormat::AV_PIX_FMT_NONE
        }
    };
    // Only match our hardware decoding codec or preferred SW pixel
    // format (if not using hardware decoding). It's crucial
    // to override the default get_format() which will try
    // to gracefully fall back to software decode and break us.
    if let Some(format) = formats.clone().find(|&f| f == desired) {
        return prepare_format(format);
    }
    // Failed to match the preferred pixel formats. Try non-preferred pixel format options
    // for non-hwaccel decoders if we didn't have a required pixel format to use.
    if choice.hw_format.is_none() && choice.required_format == AVPixelFormat::AV_PIX_FMT_NONE {
        if let Some(format) = formats.clone().find(|&f| choice.renderer.is_pixel_format_supported(choice.video_format, f)) {
            return prepare_format(format);
        }
    }
    AVPixelFormat::AV_PIX_FMT_NONE
}

fn get_test_frame(video_format: i32) -> Option<&'static [u8]> {
    Some(match video_format {
        VIDEO_FORMAT_H264 => include_bytes!("test_frames/h264.bin"),
        VIDEO_FORMAT_H265 => include_bytes!("test_frames/hevc_main.bin"),
        VIDEO_FORMAT_H265_MAIN10 => include_bytes!("test_frames/hevc_main10.bin"),
        VIDEO_FORMAT_AV1_MAIN8 => include_bytes!("test_frames/av1_main8.bin"),
        VIDEO_FORMAT_AV1_MAIN10 => include_bytes!("test_frames/av1_main10.bin"),
        VIDEO_FORMAT_H264_HIGH8_444 => include_bytes!("test_frames/h264_high_444.bin"),
        VIDEO_FORMAT_H265_REXT8_444 => include_bytes!("test_frames/hevc_rext8_444.bin"),
        VIDEO_FORMAT_H265_REXT10_444 => include_bytes!("test_frames/hevc_rext10_444.bin"),
        VIDEO_FORMAT_AV1_HIGH8_444 => include_bytes!("test_frames/av1_high8_444.bin"),
        VIDEO_FORMAT_AV1_HIGH10_444 => include_bytes!("test_frames/av1_high10_444.bin"),
        _ => return None,
    })
}

fn get_cpu_count() -> c_int {
    unsafe { SDL_GetNumLogicalCPUCores() }
}

fn get_error_text(err: c_int) -> String {
    let mut text = [0 as std::ffi::c_char; 512];
    unsafe { av_strerror(err, text.as_mut_ptr(), text.len()) };
    unsafe { CStr::from_ptr(text.as_ptr()) }.to_string_lossy().into_owned()
}

struct FrameInfo {
    frame_number: c_int,
    enqueue_time_us: u64,
    rtp_timestamp: u32,
}

struct DecodeState {
    ctx: *mut AVCodecContext,
    pkt: *mut AVPacket,
    format_choice: *mut FormatChoice,
    buffer: Vec<u8>,
    // Data buffers of the decode units are not valid here
    frame_info: VecDeque<FrameInfo>,
    frames_in: u32,
    frames_out: u32,
    last_frame_number: c_int,
    consecutive_failed_decodes: u32,
    needs_sps_fixup: bool,
    logged_reorder_depth: bool,
    original_width: c_int,
    original_height: c_int,
    decoder_colorspace: c_int,
    decoder_color_range: c_int,
    #[cfg(target_os = "macos")]
    pyrowave: Option<super::pyrowave::PyroWaveDecoder>,
    pyrowave_frame: Option<Frame>,
}

// SAFETY: FFmpeg contexts have no thread affinity; one thread uses them at a time
unsafe impl Send for DecodeState {}

impl Drop for DecodeState {
    fn drop(&mut self) {
        unsafe {
            avcodec_free_context(&mut self.ctx);
            av_packet_free(&mut self.pkt);
            drop(Box::from_raw(self.format_choice));
        }
    }
}

impl DecodeState {
    fn open(
        codec: *const AVCodec,
        required_format: AVPixelFormat,
        hw_config: *const AVCodecHWConfig,
        renderer: &Arc<dyn Renderer>,
        params: &DecoderParams,
        test_mode: TestMode,
        #[cfg(target_os = "macos")] pyrowave: Option<super::pyrowave::PyroWaveDecoder>,
    ) -> Option<DecodeState> {
        let ctx = if codec.is_null() { null_mut() } else { unsafe { avcodec_alloc_context3(codec) } };
        if ctx.is_null() && !codec.is_null() {
            error!("Unable to allocate video decoder context");
            return None;
        }
        let format_choice = Box::into_raw(Box::new(FormatChoice {
            hw_format: unsafe { hw_config.as_ref() }.map(|c| c.pix_fmt),
            required_format,
            renderer: renderer.clone(),
            video_format: params.video_format,
        }));
        let state = DecodeState {
            ctx,
            pkt: unsafe { av_packet_alloc() },
            format_choice,
            buffer: Vec::with_capacity(1024 * 1024),
            frame_info: VecDeque::new(),
            frames_in: 0,
            frames_out: 0,
            last_frame_number: 0,
            consecutive_failed_decodes: 0,
            needs_sps_fixup: false,
            logged_reorder_depth: false,
            original_width: params.width,
            original_height: params.height,
            decoder_colorspace: renderer.get_decoder_colorspace(),
            decoder_color_range: renderer.get_decoder_color_range(),
            #[cfg(target_os = "macos")]
            pyrowave,
            pyrowave_frame: None,
        };
        if state.pkt.is_null() {
            return None;
        }
        if codec.is_null() {
            return Some(state);
        }
        let c = unsafe { &mut *ctx };

        // Always request low delay decoding
        c.flags |= AV_CODEC_FLAG_LOW_DELAY as c_int;

        // Allow display of corrupt frames and frames missing references
        c.flags |= AV_CODEC_FLAG_OUTPUT_CORRUPT as c_int;
        c.flags2 |= AV_CODEC_FLAG2_SHOW_ALL as c_int;

        // Report decoding errors to allow us to request a key frame
        //
        // With HEVC streams, FFmpeg can drop a frame (hwaccel->start_frame() fails)
        // without telling us. Since we have an infinite GOP length, this causes artifacts
        // on screen that persist for a long time. It's easy to cause this condition
        // by using NVDEC and delaying 100 ms randomly in the render path so the decoder
        // runs out of output buffers.
        c.err_recognition = AV_EF_EXPLODE as c_int;

        if hw_config.is_null() && !is_hardware_codec(codec) {
            // Enable slice multi-threading for software decoding
            c.thread_type = FF_THREAD_SLICE as c_int;
            c.thread_count = MAX_SLICES.min(get_cpu_count());
        } else {
            // No threading for HW decode
            c.thread_count = 1;
        }

        // Setup decoding parameters
        c.width = params.width;
        c.height = params.height;
        c.get_format = Some(get_format);
        c.pkt_timebase = AVRational { num: 1, den: 90000 };

        // Allocate enough extra frames for Pacer to avoid stalling the decoder
        c.extra_hw_frames = PACER_MAX_OUTSTANDING_FRAMES;

        // For non-hwaccel decoders, set the pix_fmt to hint to the decoder which
        // format should be used. We do not do this for hwaccel decoders because it
        // causes the AV1 Vulkan video decoder in FFmpeg 7.0-8.0 to incorrectly
        // believe ff_get_format() was called.
        if hw_config.is_null() {
            c.pix_fmt = if required_format != AVPixelFormat::AV_PIX_FMT_NONE {
                required_format
            } else {
                get_preferred_pixel_format(params.video_format)
            };
        }

        // Allow the renderer to attach data to this decoder
        if !renderer.prepare_decoder_context(c) {
            return None;
        }

        let mut options = null_mut();
        let name = get_codec_name(codec);
        if let Ok(value) = std::env::var(format!("{}_AVOPTIONS", name.to_uppercase())) {
            info!("Applying FFmpeg option overrides for {name}: {value}");
            let value = CString::new(value).unwrap_or_default();
            unsafe { av_dict_parse_string(&mut options, value.as_ptr(), c"=".as_ptr(), c":".as_ptr(), 0) };
        }

        c.opaque = format_choice.cast();
        let err = unsafe { avcodec_open2(ctx, codec, &mut options) };
        unsafe { av_dict_free(&mut options) };
        if err < 0 {
            error!("Unable to open decoder for format: {:x}", params.video_format);
            return None;
        }

        // FFMpeg doesn't completely initialize the codec until the codec
        // config data comes in. This would be too late for us to change
        // our minds on the selected video codec, so we'll do a trial run
        // now to see if things will actually work when the video stream
        // comes in.
        if test_mode != TestMode::NoTesting {
            let Some(test_frame) = get_test_frame(params.video_format) else {
                error!("No test frame for format: {:x}", params.video_format);
                return None;
            };
            let frame = Frame::alloc()?;
            unsafe {
                (*state.pkt).data = test_frame.as_ptr().cast_mut();
                (*state.pkt).size = test_frame.len() as c_int;
            }
            let mut err = 0;
            // Some decoders won't output on the first frame, so we'll submit
            // a few test frames if we get an EAGAIN error.
            for _ in 0..5 {
                // Most FFmpeg decoders process input using a "push" model.
                // We'll see those fail here if the format is not supported.
                err = unsafe { avcodec_send_packet(ctx, state.pkt) };
                if err < 0 {
                    warn!("Test decode failed (avcodec_send_packet): {}", get_error_text(err));
                    return None;
                }
                // A few FFmpeg decoders (h264_mmal) process here using a "pull" model.
                // Those decoders will fail here if the format is not supported.
                err = unsafe { avcodec_receive_frame_flags(ctx, frame.as_ptr(), AV_CODEC_RECEIVE_FRAME_FLAG_SYNCHRONOUS as u32) };
                if err != AVERROR(EAGAIN) {
                    break;
                }
                // Wait a little while to let the hardware work
                std::thread::sleep(Duration::from_millis(100));
            }
            unsafe {
                (*state.pkt).data = null_mut();
                (*state.pkt).size = 0;
            }
            if err < 0 {
                warn!("Test decode failed (avcodec_receive_frame): {}", get_error_text(err));
                return None;
            }
            // Allow the renderer to do any validation it wants on this frame
            if !renderer.test_render_frame(&frame) {
                warn!("Test decode failed (testRenderFrame)");
                return None;
            }
            // Flush the codec to prepare for the real stream if we're
            // going to use this decoder instance for streaming later
            if test_mode == TestMode::TestFrame {
                info!("Test decode successful");
                unsafe { avcodec_flush_buffers(ctx) };
            }
        }
        Some(state)
    }

    fn run(mut self, pacer: Arc<Pacer>, quit: Arc<AtomicBool>) -> DecodeState {
        // Keep the decode thread on performance cores: the synchronous
        // VideoToolbox decode and the queue wake latency are both sensitive to
        // scheduling, and a default-QoS thread may be placed on efficiency cores.
        if !unsafe { SDL_SetCurrentThreadPriority(SDL_THREAD_PRIORITY_TIME_CRITICAL) } {
            warn!("Unable to set decoder thread priority: {}", crate::session::get_sdl_error());
        }

        while !quit.load(Ordering::Relaxed) {
            if self.frames_in == self.frames_out {
                // Waiting for input. All output frames have been received.
                // Block until we receive a new frame from the host.
                let (mut handle, mut du) = (null_mut(), null_mut());
                if !unsafe { LiWaitForNextVideoFrame(&mut handle, &mut du) } {
                    // This might be a signal from the main thread to exit
                    continue;
                }
                let status = self.submit_decode_unit(unsafe { &*du }, &quit);
                unsafe { LiCompleteVideoFrame(handle, status) };
            }
            if self.frames_in != self.frames_out {
                self.receive_frame(&pacer, &quit);
            }
        }
        self
    }

    // We have output frames to receive. Let's poll until we get one,
    // and submit new input data if/when we get it.
    fn receive_frame(&mut self, pacer: &Pacer, quit: &AtomicBool) {
        let Some(mut frame) = Frame::alloc() else {
            // Failed to allocate a frame but we did submit,
            // so we can return DR_OK
            warn!("Failed to allocate frame");
            return;
        };
        loop {
            let err = if self.ctx.is_null() {
                match self.pyrowave_frame.take() {
                    Some(pyrowave_frame) => {
                        frame = pyrowave_frame;
                        0
                    }
                    None => AVERROR(EAGAIN),
                }
            } else {
                unsafe { avcodec_receive_frame(self.ctx, frame.as_ptr()) }
            };
            if err == 0 {
                self.frames_out += 1;
                self.prepare_frame(&mut frame);
                // Queue the frame for rendering
                pacer.submit_frame(frame);
                return;
            }
            if err == AVERROR(EAGAIN) {
                // No output data, so let's try to submit more input data,
                // while we're waiting for this to frame to come back.
                let (mut handle, mut du) = (null_mut(), null_mut());
                if unsafe { LiPollNextVideoFrame(&mut handle, &mut du) } {
                    let status = self.submit_decode_unit(unsafe { &*du }, quit);
                    unsafe { LiCompleteVideoFrame(handle, status) };
                } else {
                    // No output data or input data. Let's wait a little bit.
                    std::thread::sleep(Duration::from_millis(2));
                }
                if quit.load(Ordering::Relaxed) {
                    return;
                }
                continue;
            }
            warn!(
                "avcodec_receive_frame() failed: {} (frame {})",
                get_error_text(err),
                self.frame_info.front().map_or(-1, |info| info.frame_number)
            );
            self.count_failed_decode(quit);
            // Just in case the error resulted in the loss of the frame,
            // request an IDR frame to reset our decoder state.
            LiRequestIdrFrame();
            return;
        }
    }

    fn count_failed_decode(&mut self, quit: &AtomicBool) {
        // If we've failed a bunch of decodes in a row, the decoder/renderer is
        // clearly unhealthy, so let's generate a synthetic reset event to trigger
        // the event loop to destroy and recreate the decoder.
        self.consecutive_failed_decodes += 1;
        if self.consecutive_failed_decodes == 20 {
            error!("Resetting decoder due to consistent failure");
            push_render_device_reset();
            // Don't consume any additional data
            quit.store(true, Ordering::Relaxed);
        }
    }

    fn prepare_frame(&mut self, frame: &mut Frame) {
        // Attach HDR metadata to the frame if it's not already present. We will defer to
        // any metadata contained in the bitstream itself since that is guaranteed to be
        // correctly synchronized to each frame, unlike our async HDR metadata message.
        let mut hdr: SsHdrMetadata = unsafe { std::mem::zeroed() };
        if unsafe { LiGetHdrMetadata(&mut hdr) } {
            attach_hdr_metadata(frame, &hdr);
        }

        // Some encoders (like RDNA3's AV1 encoder) include excess padding and expect us
        // to crop it off. If we find our received frame looks close to our requested
        // size (where "close" is arbitrarily defined as "within 64 pixels") then just
        // crop the video to our requested size instead.
        let crop_width = frame.width - self.original_width;
        let crop_height = frame.height - self.original_height;
        if (crop_width != 0 || crop_height != 0) && (0..64).contains(&crop_width) && (0..64).contains(&crop_height) {
            if self.frames_out == 1 {
                warn!(
                    "Cropping incoming frames from ({}, {}) to ({}, {})",
                    frame.width, frame.height, self.original_width, self.original_height
                );
            }
            // We assume that all padding is added to the right and bottom.
            // This is true for the known affected encoders.
            frame.crop_right = crop_width as usize;
            frame.crop_bottom = crop_height as usize;
            unsafe { av_frame_apply_cropping(frame.as_ptr(), 0) };
        }

        // FFmpeg passes color metadata through from the bitstream even when its enums
        // don't define the value, and a Rust enum must never hold such a value
        unsafe {
            let raw = frame.as_ptr();
            let primaries = (&raw mut (*raw).color_primaries).cast::<c_int>();
            if !matches!(*primaries, 0..=12 | 22) {
                *primaries = AVColorPrimaries::AVCOL_PRI_UNSPECIFIED as c_int;
            }
            let trc = (&raw mut (*raw).color_trc).cast::<c_int>();
            if !matches!(*trc, 0..=18) {
                *trc = AVColorTransferCharacteristic::AVCOL_TRC_UNSPECIFIED as c_int;
            }
            let colorspace = (&raw mut (*raw).colorspace).cast::<c_int>();
            if !matches!(*colorspace, 0..=17) {
                *colorspace = AVColorSpace::AVCOL_SPC_UNSPECIFIED as c_int;
            }
        }

        // Some decoders don't propagate color metadata from the bitstream,
        // so we will try to guess it here if it was unset.
        if frame.color_range == AVColorRange::AVCOL_RANGE_UNSPECIFIED {
            frame.color_range = match self.decoder_color_range {
                COLOR_RANGE_LIMITED => AVColorRange::AVCOL_RANGE_MPEG,
                _ => AVColorRange::AVCOL_RANGE_JPEG,
            };
        }
        let hdr_mode = LiGetCurrentHostDisplayHdrMode();
        if frame.colorspace == AVColorSpace::AVCOL_SPC_UNSPECIFIED {
            frame.colorspace = match self.decoder_colorspace {
                // HDR forces BT.2020 regardless of decoder preference
                _ if hdr_mode => AVColorSpace::AVCOL_SPC_BT2020_NCL,
                COLORSPACE_REC_709 => AVColorSpace::AVCOL_SPC_BT709,
                COLORSPACE_REC_2020 => AVColorSpace::AVCOL_SPC_BT2020_NCL,
                _ => AVColorSpace::AVCOL_SPC_SMPTE170M,
            };
        }
        if frame.color_primaries == AVColorPrimaries::AVCOL_PRI_UNSPECIFIED {
            match frame.colorspace {
                AVColorSpace::AVCOL_SPC_BT709 => frame.color_primaries = AVColorPrimaries::AVCOL_PRI_BT709,
                AVColorSpace::AVCOL_SPC_SMPTE170M => frame.color_primaries = AVColorPrimaries::AVCOL_PRI_SMPTE170M,
                AVColorSpace::AVCOL_SPC_BT2020_NCL | AVColorSpace::AVCOL_SPC_BT2020_CL => {
                    frame.color_primaries = AVColorPrimaries::AVCOL_PRI_BT2020
                }
                _ => {}
            }
        }
        if frame.color_trc == AVColorTransferCharacteristic::AVCOL_TRC_UNSPECIFIED {
            match frame.colorspace {
                // HDR forces SMPTE 2084 PQ regardless of decoder preference
                _ if hdr_mode => frame.color_trc = AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084,
                AVColorSpace::AVCOL_SPC_BT709 => frame.color_trc = AVColorTransferCharacteristic::AVCOL_TRC_BT709,
                AVColorSpace::AVCOL_SPC_SMPTE170M => frame.color_trc = AVColorTransferCharacteristic::AVCOL_TRC_SMPTE170M,
                AVColorSpace::AVCOL_SPC_BT2020_NCL | AVColorSpace::AVCOL_SPC_BT2020_CL => {
                    frame.color_trc = AVColorTransferCharacteristic::AVCOL_TRC_BT2020_10
                }
                _ => {}
            }
        }

        // Reset failed decodes count if we reached this far
        self.consecutive_failed_decodes = 0;

        // Restore default log level after a successful decode
        unsafe { av_log_set_level(AV_LOG_INFO) };

        // Capture a frame timestamp to measuring pacing delay
        frame.pkt_dts = LiGetMicroseconds() as i64;

        if !self.logged_reorder_depth && !self.ctx.is_null() {
            self.logged_reorder_depth = true;
            info!("Decoder reorder depth (has_b_frames): {}", unsafe { (*self.ctx).has_b_frames });
        }

        let mut stats = VIDEO_STATS.lock().unwrap();
        if let Some(info) = self.frame_info.pop_front() {
            // Count time in avcodec_send_packet() and avcodec_receive_frame()
            // as time spent decoding. Also count time spent in the decode unit
            // queue because that's directly caused by decoder latency.
            stats.active.total_decode_time_us += LiGetMicroseconds() - info.enqueue_time_us;
            // Store the presentation time (90 kHz timebase)
            frame.pts = info.rtp_timestamp as i64;
        }
        stats.active.decoded_frames += 1;
    }

    fn submit_decode_unit(&mut self, du: &DecodeUnit, quit: &AtomicBool) -> c_int {
        // If this is the first frame, reject anything that's not an IDR frame
        if self.frames_in == 0 && du.frame_type != FRAME_TYPE_IDR {
            return DR_NEED_IDR;
        }

        let mut overlay_text = None;
        {
            let mut stats = VIDEO_STATS.lock().unwrap();
            if self.last_frame_number == 0 {
                stats.active.measurement_start_us = LiGetMicroseconds();
            } else {
                // Any frame number greater than last + 1 represents a dropped frame
                let dropped = du.frame_number.wrapping_sub(self.last_frame_number + 1) as u32;
                stats.active.network_dropped_frames = stats.active.network_dropped_frames.wrapping_add(dropped);
                stats.active.total_frames = stats.active.total_frames.wrapping_add(dropped);
            }
            self.last_frame_number = du.frame_number;

            // Flip stats windows roughly every second
            if LiGetMicroseconds() > stats.active.measurement_start_us + 1_000_000 {
                // Update overlay stats if it's enabled
                if overlay::is_enabled(OverlayType::Debug) {
                    let mut last_two = VideoStats::default();
                    stats.last.add_to(&mut last_two);
                    stats.active.add_to(&mut last_two);
                    let (width, height) =
                        unsafe { self.ctx.as_ref() }.map_or((self.original_width, self.original_height), |ctx| (ctx.width, ctx.height));
                    overlay_text = Some(last_two.to_text(unsafe { (*self.format_choice).video_format }, width, height));
                }

                // Accumulate these values into the global stats, move this window into
                // the last window slot and clear it for next window
                let active = stats.active;
                active.add_to(&mut stats.global);
                stats.last = active;
                stats.active = Default::default();
                stats.active.measurement_start_us = LiGetMicroseconds();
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
        if let Some(text) = overlay_text {
            overlay::update_text(OverlayType::Debug, &text);
        }

        self.buffer.clear();
        let mut entry = du.buffer_list;
        while let Some(e) = unsafe { entry.as_ref() } {
            let data = unsafe { std::slice::from_raw_parts(e.data.cast::<u8>(), e.length as usize) };
            match (self.needs_sps_fixup && e.buffer_type == BUFFER_TYPE_SPS).then(|| super::sps::fix_sps(data)).flatten() {
                Some(fixed) => self.buffer.extend_from_slice(&fixed),
                None => self.buffer.extend_from_slice(data),
            }
            entry = e.next;
        }
        let size = self.buffer.len();
        self.buffer.resize(size + AV_INPUT_BUFFER_PADDING_SIZE as usize, 0);
        unsafe {
            (*self.pkt).data = self.buffer.as_mut_ptr();
            (*self.pkt).size = size as c_int;
            (*self.pkt).flags = if du.frame_type == FRAME_TYPE_IDR { AV_PKT_FLAG_KEY as c_int } else { 0 };
        }

        #[cfg(target_os = "macos")]
        if let Some(pyrowave) = &mut self.pyrowave {
            let decode_start_us = LiGetMicroseconds();
            let Some(frame) = Frame::alloc().and_then(|mut frame| pyrowave.decode(&self.buffer[..size], du, &mut frame).then_some(frame))
            else {
                // Frames are independent, so the next one simply replaces this one
                warn!("PyroWave dropped frame {}", du.frame_number);
                return DR_OK;
            };
            VIDEO_STATS.lock().unwrap().active.total_submit_time_us += LiGetMicroseconds() - decode_start_us;
            self.pyrowave_frame = Some(frame);
            self.frame_info.push_back(FrameInfo {
                frame_number: du.frame_number,
                enqueue_time_us: du.enqueue_time_us,
                rtp_timestamp: du.rtp_timestamp,
            });
            self.frames_in += 1;
            return DR_OK;
        }

        let submit_start_us = LiGetMicroseconds();
        let err = unsafe { avcodec_send_packet(self.ctx, self.pkt) };
        VIDEO_STATS.lock().unwrap().active.total_submit_time_us += LiGetMicroseconds() - submit_start_us;
        if err < 0 {
            warn!("avcodec_send_packet() failed: {} (frame {})", get_error_text(err), du.frame_number);
            self.count_failed_decode(quit);
            return DR_NEED_IDR;
        }

        self.frame_info.push_back(FrameInfo {
            frame_number: du.frame_number,
            enqueue_time_us: du.enqueue_time_us,
            rtp_timestamp: du.rtp_timestamp,
        });
        self.frames_in += 1;
        DR_OK
    }
}

#[repr(C)]
struct AVMasteringDisplayMetadata {
    display_primaries: [[AVRational; 2]; 3],
    white_point: [AVRational; 2],
    min_luminance: AVRational,
    max_luminance: AVRational,
    has_primaries: c_int,
    has_luminance: c_int,
}

#[repr(C)]
struct AVContentLightMetadata {
    max_cll: c_uint,
    max_fall: c_uint,
}

unsafe extern "C" {
    fn av_mastering_display_metadata_create_side_data(frame: *mut AVFrame) -> *mut AVMasteringDisplayMetadata;
    fn av_content_light_metadata_create_side_data(frame: *mut AVFrame) -> *mut AVContentLightMetadata;
}

fn attach_hdr_metadata(frame: &mut Frame, hdr: &SsHdrMetadata) {
    let q = |num: u32, den: c_int| AVRational { num: num as c_int, den };
    let has_side_data = |kind| unsafe { !av_frame_get_side_data(frame.as_ptr(), kind).is_null() };
    if !has_side_data(AVFrameSideDataType::AV_FRAME_DATA_MASTERING_DISPLAY_METADATA)
        && let Some(mdm) = unsafe { av_mastering_display_metadata_create_side_data(frame.as_ptr()).as_mut() }
    {
        for (i, p) in hdr.display_primaries.iter().enumerate() {
            mdm.display_primaries[i] = [q(p.x as u32, 50000), q(p.y as u32, 50000)];
        }
        mdm.white_point = [q(hdr.white_point.x as u32, 50000), q(hdr.white_point.y as u32, 50000)];
        mdm.min_luminance = q(hdr.min_display_luminance as u32, 10000);
        mdm.max_luminance = q(hdr.max_display_luminance as u32, 1);
        mdm.has_luminance = (hdr.max_display_luminance != 0) as c_int;
        mdm.has_primaries = (hdr.display_primaries[0].x != 0) as c_int;
    }
    if (hdr.max_content_light_level != 0 || hdr.max_frame_average_light_level != 0)
        && !has_side_data(AVFrameSideDataType::AV_FRAME_DATA_CONTENT_LIGHT_LEVEL)
        && let Some(clm) = unsafe { av_content_light_metadata_create_side_data(frame.as_ptr()).as_mut() }
    {
        clm.max_cll = hdr.max_content_light_level as c_uint;
        clm.max_fall = hdr.max_frame_average_light_level as c_uint;
    }
}

pub struct VideoDecoder {
    renderer: Arc<dyn Renderer>,
    codec: *const AVCodec,
    hw_config: *const AVCodecHWConfig,
    video_format: i32,
    width: i32,
    height: i32,
    test_mode: TestMode,
    restores_log_level: bool,
    state: Option<DecodeState>,
    thread: Option<JoinHandle<DecodeState>>,
    quit: Arc<AtomicBool>,
    pacer: Option<Arc<Pacer>>,
}

// SAFETY: the codec and its hardware config are static FFmpeg descriptions
unsafe impl Send for VideoDecoder {}

impl VideoDecoder {
    fn initialize(params: &DecoderParams) -> Option<VideoDecoder> {
        #[cfg(target_os = "macos")]
        if params.video_format & VIDEO_FORMAT_MASK_PYROWAVE != 0 {
            return Self::initialize_pyrowave(params);
        }
        // Increase log level until the first frame is decoded
        unsafe { av_log_set_level(AV_LOG_DEBUG) };
        let decoder = Initializer { params, failed_renderers: HashSet::new(), unsupported_codecs: HashSet::new() }.find_decoder();
        match decoder {
            Some(mut decoder) => {
                decoder.restores_log_level = true;
                Some(decoder)
            }
            None => {
                unsafe { av_log_set_level(AV_LOG_INFO) };
                None
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn initialize_pyrowave(params: &DecoderParams) -> Option<VideoDecoder> {
        let renderer = RendererChoice::SOFTWARE.create(params).ok()?;
        let pyrowave = super::pyrowave::PyroWaveDecoder::new(params.width, params.height)?;
        let test_mode = if params.test_only { TestMode::TestFrameOnly } else { TestMode::NoTesting };
        Self::complete_initialization(null(), AVPixelFormat::AV_PIX_FMT_NONE, null(), renderer, params, test_mode, Some(pyrowave))
    }

    fn complete_initialization(
        codec: *const AVCodec,
        required_format: AVPixelFormat,
        hw_config: *const AVCodecHWConfig,
        renderer: Arc<dyn Renderer>,
        params: &DecoderParams,
        test_mode: TestMode,
        #[cfg(target_os = "macos")] pyrowave: Option<super::pyrowave::PyroWaveDecoder>,
    ) -> Option<VideoDecoder> {
        let mut state = DecodeState::open(
            codec,
            required_format,
            hw_config,
            &renderer,
            params,
            test_mode,
            #[cfg(target_os = "macos")]
            pyrowave,
        )?;
        let mut decoder = VideoDecoder {
            renderer,
            codec,
            hw_config,
            video_format: params.video_format,
            width: params.width,
            height: params.height,
            test_mode,
            restores_log_level: false,
            state: None,
            thread: None,
            quit: Default::default(),
            pacer: None,
        };
        if test_mode == TestMode::TestFrameOnly {
            decoder.state = Some(state);
            return Some(decoder);
        }

        if params.video_format & VIDEO_FORMAT_MASK_H264 != 0
            && decoder.renderer.get_decoder_capabilities() & CAPABILITY_REFERENCE_FRAME_INVALIDATION_AVC == 0
        {
            info!("Using H.264 SPS fixup");
            state.needs_sps_fixup = true;
        }

        let enable_pacing = params.enable_frame_pacing || (params.enable_vsync && decoder.renderer.is_pacing_required());
        decoder.pacer = Some(Arc::new(Pacer::new(decoder.renderer.clone(), params.window, params.frame_rate, enable_pacing)?));

        // Only create the decoder thread when instantiating the decoder for real. It will use APIs from
        // moonlight-common that can only be legally called with an established connection.
        if !decoder.start_decoder_thread(state) {
            return None;
        }
        info!("Renderer '{}' chosen", decoder.renderer.get_type().get_name());
        Some(decoder)
    }

    fn start_decoder_thread(&mut self, state: DecodeState) -> bool {
        let (Some(pacer), quit) = (self.pacer.clone(), self.quit.clone()) else { return false };
        match std::thread::Builder::new().name("FFDecoder".into()).spawn(move || state.run(pacer, quit)) {
            Ok(thread) => {
                self.thread = Some(thread);
                true
            }
            Err(e) => {
                error!("Failed to create decoder thread: {e}");
                false
            }
        }
    }

    fn stop_decoder_thread(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.quit.store(true, Ordering::Relaxed);
            LiWakeWaitForVideoFrame();
            self.state = thread.join().ok();
            self.quit.store(false, Ordering::Relaxed);
        }
    }

    pub(super) fn set_stream_suspended(&mut self, suspended: bool) {
        if suspended {
            self.stop_decoder_thread();
            if let Some(state) = &mut self.state {
                if !state.ctx.is_null() {
                    unsafe { avcodec_flush_buffers(state.ctx) };
                }
                state.frames_in = 0;
                state.frames_out = 0;
                // The new connection numbers its frames from the start again
                state.last_frame_number = 0;
                state.frame_info.clear();
            }
        } else if self.thread.is_none() && !self.state.take().is_some_and(|state| self.start_decoder_thread(state)) {
            push_render_device_reset();
        }
    }

    pub(super) fn set_hdr_mode(&self, enabled: bool) {
        self.renderer.set_hdr_mode(enabled);
    }

    pub(super) fn notify_window_changed(&self, size: Option<(i32, i32)>, display: Option<SDL_DisplayID>) -> bool {
        self.renderer.notify_window_changed(size, display)
    }

    fn is_hardware_accelerated(&self) -> bool {
        self.codec.is_null() || !self.hw_config.is_null() || is_hardware_codec(self.codec)
    }

    fn get_decoder_capabilities(&self) -> c_int {
        let capabilities = match get_env_override("DECODER_CAPS") {
            Some(capabilities) => {
                warn!("Using decoder capability override: 0x{capabilities:x}");
                capabilities
            }
            // Start with the renderer's capabilities
            None if self.is_hardware_accelerated() && self.hw_config.is_null() && !self.codec.is_null() => {
                // A non-hwaccel hardware decoder: Moonlight PC picks capabilities from
                // a table of decoder names (which FFmpeg has only with patches)
                info!("Using capabilities table for decoder: {} -> 0", get_codec_name(self.codec));
                0
            }
            None if self.is_hardware_accelerated() => self.renderer.get_decoder_capabilities(),
            None => {
                // Slice up to 4 times for parallel CPU decoding, once slice per core
                let slices = MAX_SLICES.min(get_cpu_count());
                info!("Encoder configured for {slices} slices per frame");
                // Enable HEVC RFI when using the FFmpeg software decoder and
                // AV1 RFI when using the libdav1d software decoder
                self.renderer.get_decoder_capabilities()
                    | capability_slices_per_frame(slices as u8)
                    | CAPABILITY_REFERENCE_FRAME_INVALIDATION_HEVC
                    | CAPABILITY_REFERENCE_FRAME_INVALIDATION_AV1
            }
        };
        // We use our own decoder thread with the "pull" model. This cannot
        // be overridden using the by the user because it is critical to
        // our operation.
        capabilities | CAPABILITY_PULL_RENDERER
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        // Terminate the decoder thread before doing anything else.
        // It might be touching things we're about to free.
        self.stop_decoder_thread();
        // The pacer may be holding frames from the codec context
        self.pacer.take();
        self.state.take();

        // Set log level back to default.
        // NB: Only once the decoder is done (not between the test decoders of
        // one initialization) to keep the debug level across them.
        if self.restores_log_level {
            unsafe { av_log_set_level(AV_LOG_INFO) };
        }

        if self.test_mode != TestMode::TestFrameOnly {
            let mut stats = VIDEO_STATS.lock().unwrap();
            stats.global.log("Global video stats", self.video_format, self.width, self.height);
            *stats = Default::default();
        }
    }
}
