mod color;
pub mod decode;
pub mod present;
#[cfg(target_os = "macos")]
mod metal;
#[cfg(target_os = "macos")]
pub use metal::{dump_next_desk_frame, redraw_desk_window};
#[cfg(windows)]
mod d3d11;
mod pacer;
#[cfg(target_os = "macos")]
pub mod pyrowave;
// AVSampleBufferDisplayLayer.status/enqueueSampleBuffer and CVDisplayLink are deprecated
// (macOS 15, 14) but still what this renderer is built on
#[cfg(target_os = "macos")]
#[allow(deprecated)]
mod sample_layer;
mod sps;
#[cfg(not(target_os = "macos"))]
mod vulkan;
#[cfg(windows)]
mod vsync;
#[cfg(target_os = "macos")]
mod vt;

use std::ffi::c_int;
use std::ops::{Deref, DerefMut};

use ffmpeg_sys_next::*;
use moonlight_common::*;
use sdl3_sys::everything::*;

pub const RS_PROBE_ONLY: i32 = -1;
#[cfg(target_os = "macos")]
pub const RS_AVSBDL: i32 = 3;

pub struct DecoderParams {
    pub window: *mut SDL_Window,
    pub vds: i32,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub renderer: i32,
    pub video_format: i32,
    pub width: i32,
    pub height: i32,
    pub frame_rate: i32,
    pub enable_vsync: bool,
    pub enable_frame_pacing: bool,
    pub test_only: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InitFailure {
    Unknown,
    // Only return this reason code if the hardware physically lacks support for
    // the specified codec. If the FFmpeg decoder code sees this value, it will
    // assume trying additional hwaccel renderers will useless and give up.
    #[cfg_attr(not(windows), allow(dead_code))]
    NoHardwareSupport,
    // Only return this reason code if the software or driver does not support
    // the specified decoding/rendering API. If the FFmpeg decoder code sees
    // this value, it will assume trying the same renderer again for any other
    // codec will be useless and skip it. This should never be set if the error
    // could potentially be transient.
    NoSoftwareSupport,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum RendererType {
    #[cfg(target_os = "macos")]
    VtSampleLayer,
    #[cfg(target_os = "macos")]
    VtMetal,
    #[cfg(windows)]
    D3d11va,
    #[cfg(windows)]
    Dxva2,
    #[cfg(windows)]
    D3d11,
    #[cfg(target_os = "linux")]
    Vaapi,
    #[cfg(not(target_os = "macos"))]
    VulkanVideo,
    #[cfg(target_os = "linux")]
    Vulkan,
}

impl RendererType {
    pub fn get_name(self) -> &'static str {
        match self {
            #[cfg(target_os = "macos")]
            RendererType::VtSampleLayer => "VideoToolbox (AVSampleBufferDisplayLayer)",
            #[cfg(target_os = "macos")]
            RendererType::VtMetal => "VideoToolbox (Metal)",
            #[cfg(windows)]
            RendererType::D3d11va => "D3D11VA",
            #[cfg(windows)]
            RendererType::Dxva2 => "DXVA2 (D3D11)",
            #[cfg(windows)]
            RendererType::D3d11 => "D3D11",
            #[cfg(target_os = "linux")]
            RendererType::Vaapi => "VAAPI (Vulkan)",
            #[cfg(not(target_os = "macos"))]
            RendererType::VulkanVideo => "Vulkan Video",
            #[cfg(target_os = "linux")]
            RendererType::Vulkan => "Vulkan",
        }
    }
}

/// A video renderer. Its methods synchronize among themselves
pub trait Renderer: Send + Sync {
    fn get_type(&self) -> RendererType;
    fn prepare_decoder_context(&self, ctx: &mut AVCodecContext) -> bool;
    fn prepare_decoder_context_in_get_format(&self, _ctx: &mut AVCodecContext, _format: AVPixelFormat) -> bool {
        true
    }
    /// The renderer needs frame pacing to synchronize with VBlank
    fn is_pacing_required(&self) -> bool {
        false
    }
    /// The frame may be taken (left empty); the caller frees what remains
    fn render_frame(&self, frame: &mut Frame);
    /// Called on the render thread before latching the next frame
    fn wait_to_render(&self) {}
    /// NB: The test frame may differ in dimensions from the actual video stream
    fn test_render_frame(&self, _frame: &AVFrame) -> bool {
        true
    }
    fn get_decoder_capabilities(&self) -> c_int;
    fn get_decoder_colorspace(&self) -> c_int {
        COLORSPACE_REC_601
    }
    fn get_decoder_color_range(&self) -> c_int {
        COLOR_RANGE_FULL
    }
    fn is_pixel_format_supported(&self, video_format: i32, format: AVPixelFormat) -> bool {
        get_preferred_pixel_format(video_format) == format
    }
    fn set_hdr_mode(&self, enabled: bool);
    /// Whether the renderer follows the window's new pixel size or display without being recreated
    fn notify_window_changed(&self, size: Option<(i32, i32)>, display: Option<SDL_DisplayID>) -> bool;
    /// Called on any thread when an overlay's text or state changes
    fn notify_overlay_updated(&self, _kind: crate::overlay::OverlayType) {}
}

pub fn get_preferred_pixel_format(video_format: i32) -> AVPixelFormat {
    match (video_format & VIDEO_FORMAT_MASK_10BIT != 0, video_format & VIDEO_FORMAT_MASK_YUV444 != 0) {
        (true, true) => AVPixelFormat::AV_PIX_FMT_YUV444P10LE,
        (true, false) => AVPixelFormat::AV_PIX_FMT_P010LE,
        (false, true) => AVPixelFormat::AV_PIX_FMT_YUV444P,
        (false, false) => AVPixelFormat::AV_PIX_FMT_YUV420P,
    }
}

/// Whether a software frame of this format matches the stream's bit depth and chroma subsampling
pub fn is_software_format_supported(video_format: i32, format: AVPixelFormat) -> bool {
    let Some(desc) = (unsafe { av_pix_fmt_desc_get(format).as_ref() }) else { return false };
    let planes = unsafe { av_pix_fmt_count_planes(format) };
    let chroma_shift = if video_format & VIDEO_FORMAT_MASK_YUV444 != 0 { 0 } else { 1 };
    desc.flags & AV_PIX_FMT_FLAG_HWACCEL as u64 == 0
        && (planes == 2 || planes == 3)
        && desc.comp[0].depth == if video_format & VIDEO_FORMAT_MASK_10BIT != 0 { 10 } else { 8 }
        && desc.log2_chroma_w == chroma_shift
        && desc.log2_chroma_h == chroma_shift
}

pub fn get_frame_colorspace(frame: &AVFrame, decoder_colorspace: c_int) -> c_int {
    match frame.colorspace {
        AVColorSpace::AVCOL_SPC_SMPTE170M | AVColorSpace::AVCOL_SPC_BT470BG => COLORSPACE_REC_601,
        AVColorSpace::AVCOL_SPC_BT709 => COLORSPACE_REC_709,
        AVColorSpace::AVCOL_SPC_BT2020_NCL | AVColorSpace::AVCOL_SPC_BT2020_CL => COLORSPACE_REC_2020,
        _ => decoder_colorspace,
    }
}

/// `StreamUtils::scaleSourceToDestinationSurface`: the stream letterboxed into a window
pub fn scale_to_window(stream_width: i32, stream_height: i32, window_width: i32, window_height: i32) -> SDL_Rect {
    let mut dst = SDL_Rect { x: 0, y: 0, w: window_width, h: window_height };
    let dst_h = (window_width as f32 * stream_height as f32 / stream_width as f32).ceil() as i32;
    let dst_w = (window_height as f32 * stream_width as f32 / stream_height as f32).ceil() as i32;
    if dst_h > dst.h {
        dst.x += (dst.w - dst_w) / 2;
        dst.w = dst_w;
    } else {
        dst.y += (dst.h - dst_h) / 2;
        dst.h = dst_h;
    }
    dst
}

/// Qt's qEnvironmentVariableIntValue(): decimal, 0x hexadecimal or 0 octal
pub fn get_env_override(name: &str) -> Option<i32> {
    let value = std::env::var(name).ok()?;
    let value = value.trim();
    let (negative, digits) = match value.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, value.strip_prefix('+').unwrap_or(value)),
    };
    let parsed = if let Some(hex) = digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X")) {
        i64::from_str_radix(hex, 16)
    } else if digits.len() > 1 && digits.starts_with('0') {
        i64::from_str_radix(&digits[1..], 8)
    } else {
        digits.parse()
    };
    let parsed = if negative { -parsed.ok()? } else { parsed.ok()? };
    i32::try_from(parsed).ok()
}

pub struct Frame(*mut AVFrame);

// SAFETY: an AVFrame is plain refcounted data with no thread affinity
unsafe impl Send for Frame {}

impl Frame {
    pub fn alloc() -> Option<Frame> {
        let frame = unsafe { av_frame_alloc() };
        (!frame.is_null()).then_some(Frame(frame))
    }

    pub fn as_ptr(&self) -> *mut AVFrame {
        self.0
    }
}

impl Deref for Frame {
    type Target = AVFrame;

    fn deref(&self) -> &AVFrame {
        unsafe { &*self.0 }
    }
}

impl DerefMut for Frame {
    fn deref_mut(&mut self) -> &mut AVFrame {
        unsafe { &mut *self.0 }
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe { av_frame_free(&mut self.0) };
    }
}

/// Copies a hardware frame to a new software one
#[cfg(not(target_os = "macos"))]
pub fn read_back_frame(hw_frame: &AVFrame) -> Option<Frame> {
    let frame = Frame::alloc()?;
    let err = unsafe { av_hwframe_transfer_data(frame.as_ptr(), hw_frame, 0) };
    if err < 0 {
        error!("av_hwframe_transfer_data() failed: {err}");
        return None;
    }
    // av_hwframe_transfer_data() doesn't transfer metadata
    unsafe { av_frame_copy_props(frame.as_ptr(), hw_frame) };
    Some(frame)
}

/// Asks the main thread to recreate the decoder and renderer
pub fn push_render_device_reset() {
    let mut event: SDL_Event = unsafe { std::mem::zeroed() };
    event.r#type = SDL_EVENT_RENDER_DEVICE_RESET.0;
    unsafe { SDL_PushEvent(&mut event) };
}
