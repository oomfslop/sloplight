//! The encoders and how they are set up

use parking_lot::Mutex;

use super::backend::{Memory, PixelFormat, StreamConfig, VideoFormat};
#[cfg(target_os = "linux")]
use super::cpp;
use super::ffmpeg::sys;
use crate::http::RawStr;
use crate::settings;

/// In the order they are preferred
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoder {
    #[cfg(any(windows, target_os = "linux"))]
    Nvenc,
    #[cfg(target_os = "linux")]
    NvencFfmpeg,
    #[cfg(windows)]
    Quicksync,
    #[cfg(windows)]
    Amd,
    #[cfg(windows)]
    AmdFfmpeg,
    #[cfg(windows)]
    MediaFoundation,
    #[cfg(target_os = "linux")]
    Vulkan,
    #[cfg(target_os = "linux")]
    Vaapi,
    #[cfg(target_os = "macos")]
    VideoToolbox,
    Software,
}

use Encoder::*;

/// What a probe found about a codec of an encoder
#[derive(Clone, Copy, Debug, Default)]
pub struct Capabilities {
    pub is_supported: bool,
    pub has_reference_limit: bool,
    pub has_hdr: bool,
    pub has_yuv444: bool,
    /// Whether it writes the colors to its headers
    pub has_vui: bool,
}

/// By encoder and format
static CAPABILITIES: Mutex<[[Capabilities; 4]; 10]> = Mutex::new(
    [[Capabilities {
        is_supported: false,
        has_reference_limit: false,
        has_hdr: false,
        has_yuv444: false,
        has_vui: false,
    }; 4]; 10],
);

static CHOSEN: Mutex<Option<Encoder>> = Mutex::new(None);

/// The one the last successful probe found
pub fn get_chosen() -> Option<Encoder> {
    *CHOSEN.lock()
}

fn find(name: &RawStr) -> Option<Encoder> {
    let name = unsafe { name.as_bytes() };
    Encoder::get_all()
        .into_iter()
        .find(|encoder| encoder.get_name().as_bytes() == name)
}

/// The bits are PASSED, REF_FRAMES_RESTRICT, DYNAMIC_RANGE, YUV444 and VUI_PARAMETERS
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_video_set_capabilities(encoder: RawStr, codecs: *const [u32; 3]) {
    let Some(encoder) = find(&encoder) else {
        return;
    };
    let formats = [VideoFormat::H264, VideoFormat::Hevc, VideoFormat::Av1];
    for (format, bits) in formats.into_iter().zip(unsafe { *codecs }) {
        encoder.update_capabilities(format, |capabilities| {
            *capabilities = Capabilities {
                is_supported: bits & 1 != 0,
                has_reference_limit: bits & 2 != 0,
                has_hdr: bits & 4 != 0,
                has_yuv444: bits & 8 != 0,
                has_vui: bits & 16 != 0,
            };
        });
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_video_choose_encoder(encoder: RawStr, _retries_native_amd: bool) {
    #[cfg(windows)]
    super::amd::RETRIES_NATIVE.store(_retries_native_amd, std::sync::atomic::Ordering::Release);
    *CHOSEN.lock() = find(&encoder);
}

/// How FFmpeg gets the frames of an encoder
pub struct FfmpegFormats {
    pub device: sys::AVHWDeviceType,
    /// Made from the device
    pub derived: Option<sys::AVHWDeviceType>,
    /// Of the frames on the device
    pub surface: sys::AVPixelFormat,
    pub yuv420: sys::AVPixelFormat,
    pub yuv420_ten_bit: sys::AVPixelFormat,
    pub yuv444: sys::AVPixelFormat,
    pub yuv444_ten_bit: sys::AVPixelFormat,
}

impl FfmpegFormats {
    pub fn get_pixels(&self, stream: &StreamConfig) -> sys::AVPixelFormat {
        match (stream.is_yuv444, stream.is_ten_bit) {
            (false, false) => self.yuv420,
            (false, true) => self.yuv420_ten_bit,
            (true, false) => self.yuv444,
            (true, true) => self.yuv444_ten_bit,
        }
    }
}

type Options = Vec<(&'static str, String)>;

impl Encoder {
    pub fn get_all() -> Vec<Self> {
        vec![
            #[cfg(windows)]
            Nvenc,
            #[cfg(windows)]
            Quicksync,
            #[cfg(windows)]
            Amd,
            #[cfg(windows)]
            AmdFfmpeg,
            #[cfg(windows)]
            MediaFoundation,
            #[cfg(target_os = "linux")]
            Nvenc,
            #[cfg(target_os = "linux")]
            NvencFfmpeg,
            #[cfg(target_os = "linux")]
            Vulkan,
            #[cfg(target_os = "linux")]
            Vaapi,
            #[cfg(target_os = "macos")]
            VideoToolbox,
            Software,
        ]
        .into_iter()
        .filter(|encoder| encoder.is_built())
        .collect()
    }

    fn is_built(self) -> bool {
        match self {
            #[cfg(target_os = "linux")]
            Nvenc => cpp::has_cuda(),
            #[cfg(target_os = "linux")]
            Vulkan => cpp::has_vulkan(),
            _ => true,
        }
    }

    pub fn get_name(self) -> &'static str {
        match self {
            #[cfg(any(windows, target_os = "linux"))]
            Nvenc => "nvenc",
            #[cfg(target_os = "linux")]
            NvencFfmpeg => "nvenc_legacy",
            #[cfg(windows)]
            Quicksync => "quicksync",
            #[cfg(windows)]
            Amd => "amdvce_experimental",
            #[cfg(windows)]
            AmdFfmpeg => "amdvce_ffmpeg",
            #[cfg(windows)]
            MediaFoundation => "mediafoundation",
            #[cfg(target_os = "linux")]
            Vulkan => "vulkan",
            #[cfg(target_os = "linux")]
            Vaapi => "vaapi",
            #[cfg(target_os = "macos")]
            VideoToolbox => "videotoolbox",
            Software => "software",
        }
    }

    /// The name FFmpeg has for the codec, also for the native encoders. Empty without one.
    pub fn get_codec(self, format: VideoFormat) -> &'static str {
        let [h264, hevc, av1] = match self {
            #[cfg(windows)]
            Nvenc => ["h264_nvenc", "hevc_nvenc", "av1_nvenc"],
            #[cfg(target_os = "linux")]
            Nvenc | NvencFfmpeg => ["h264_nvenc", "hevc_nvenc", "av1_nvenc"],
            #[cfg(windows)]
            Quicksync => ["h264_qsv", "hevc_qsv", "av1_qsv"],
            #[cfg(windows)]
            Amd | AmdFfmpeg => ["h264_amf", "hevc_amf", "av1_amf"],
            #[cfg(windows)]
            MediaFoundation => ["h264_mf", "hevc_mf", "av1_mf"],
            #[cfg(target_os = "linux")]
            Vulkan => ["h264_vulkan", "hevc_vulkan", "av1_vulkan"],
            #[cfg(target_os = "linux")]
            Vaapi => ["h264_vaapi", "hevc_vaapi", "av1_vaapi"],
            #[cfg(target_os = "macos")]
            VideoToolbox => ["h264_videotoolbox", "hevc_videotoolbox", "av1_videotoolbox"],
            // libsvtav1 can't make IDR frames on demand and is too slow
            Software => ["libx264", "libx265", ""],
        };
        match format {
            VideoFormat::H264 | VideoFormat::Pyrowave => h264,
            VideoFormat::Hevc => hevc,
            VideoFormat::Av1 => av1,
        }
    }

    pub fn get_capabilities(self, format: VideoFormat) -> Capabilities {
        CAPABILITIES.lock()[self as usize][format as usize]
    }

    pub fn update_capabilities(self, format: VideoFormat, update: impl FnOnce(&mut Capabilities)) {
        update(&mut CAPABILITIES.lock()[self as usize][format as usize]);
    }

    pub fn get_memory(self) -> Memory {
        match self {
            #[cfg(windows)]
            Nvenc | Quicksync | Amd | AmdFfmpeg | MediaFoundation => Memory::Dxgi,
            #[cfg(target_os = "linux")]
            Nvenc | NvencFfmpeg => Memory::Cuda,
            #[cfg(target_os = "linux")]
            Vulkan => Memory::Vulkan,
            #[cfg(target_os = "linux")]
            Vaapi => Memory::Vaapi,
            #[cfg(target_os = "macos")]
            VideoToolbox => Memory::VideoToolbox,
            Software => Memory::System,
        }
    }

    /// None for the native ones
    pub fn get_ffmpeg_formats(self) -> Option<FfmpegFormats> {
        let (device, surface) = match self {
            #[cfg(any(windows, target_os = "linux"))]
            Nvenc => return None,
            #[cfg(windows)]
            Amd => return None,
            #[cfg(windows)]
            Quicksync => (sys::AV_HWDEVICE_TYPE_D3D11VA, sys::AV_PIX_FMT_QSV),
            #[cfg(windows)]
            AmdFfmpeg | MediaFoundation => (sys::AV_HWDEVICE_TYPE_D3D11VA, sys::AV_PIX_FMT_D3D11),
            #[cfg(target_os = "linux")]
            NvencFfmpeg => (sys::AV_HWDEVICE_TYPE_CUDA, sys::AV_PIX_FMT_CUDA),
            #[cfg(target_os = "linux")]
            Vulkan => (sys::AV_HWDEVICE_TYPE_VULKAN, sys::AV_PIX_FMT_VULKAN),
            #[cfg(target_os = "linux")]
            Vaapi => (sys::AV_HWDEVICE_TYPE_VAAPI, sys::AV_PIX_FMT_VAAPI),
            #[cfg(target_os = "macos")]
            VideoToolbox => (
                sys::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
                sys::AV_PIX_FMT_VIDEOTOOLBOX,
            ),
            Software => (sys::AV_HWDEVICE_TYPE_NONE, sys::AV_PIX_FMT_NONE),
        };
        let mut formats = FfmpegFormats {
            device,
            derived: None,
            surface,
            yuv420: sys::AV_PIX_FMT_NV12,
            yuv420_ten_bit: sys::AV_PIX_FMT_P010LE,
            yuv444: sys::AV_PIX_FMT_NONE,
            yuv444_ten_bit: sys::AV_PIX_FMT_NONE,
        };
        match self {
            #[cfg(windows)]
            Quicksync => {
                formats.derived = Some(sys::AV_HWDEVICE_TYPE_QSV);
                formats.yuv444 = sys::AV_PIX_FMT_VUYX;
                formats.yuv444_ten_bit = sys::AV_PIX_FMT_XV30LE;
            }
            // Qualcomm's only takes 8 bits
            #[cfg(windows)]
            MediaFoundation => formats.yuv420_ten_bit = sys::AV_PIX_FMT_NONE,
            Software => {
                formats.yuv420 = sys::AV_PIX_FMT_YUV420P;
                formats.yuv420_ten_bit = sys::AV_PIX_FMT_YUV420P10LE;
                formats.yuv444 = sys::AV_PIX_FMT_YUV444P;
                formats.yuv444_ten_bit = sys::AV_PIX_FMT_YUV444P10LE;
            }
            _ => {}
        }
        Some(formats)
    }

    /// What the platform converts images to, None if the encoder can't take it
    pub fn get_pixels(self, stream: &StreamConfig) -> Option<PixelFormat> {
        match (self, stream.is_yuv444, stream.is_ten_bit) {
            (Software, false, false) => Some(PixelFormat::Yuv420p),
            (Software, false, true) => Some(PixelFormat::Yuv420p10),
            // Converted without the platform
            (Software, true, _) => Some(PixelFormat::Yuv444p16),
            #[cfg(windows)]
            (MediaFoundation, false, true) => None,
            (_, false, false) => Some(PixelFormat::Nv12),
            (_, false, true) => Some(PixelFormat::P010),
            #[cfg(windows)]
            (Nvenc | Quicksync, true, false) => Some(PixelFormat::Ayuv),
            #[cfg(windows)]
            (Nvenc, true, true) => Some(PixelFormat::Yuv444p16),
            #[cfg(windows)]
            (Quicksync, true, true) => Some(PixelFormat::Y410),
            (_, true, _) => None,
        }
    }

    pub fn can_have_yuv444(self) -> bool {
        match self {
            #[cfg(windows)]
            Nvenc | Quicksync => true,
            Software => true,
            _ => false,
        }
    }

    /// Whether the encoder runs on a thread of its own, not on that of the capture
    pub fn is_parallel(self) -> bool {
        match self {
            #[cfg(target_os = "macos")]
            VideoToolbox => false,
            _ => true,
        }
    }

    pub fn can_invalidate_references(self) -> bool {
        match self {
            #[cfg(any(windows, target_os = "linux"))]
            Nvenc => true,
            #[cfg(windows)]
            Amd => true,
            _ => false,
        }
    }

    /// Whether another thread may destroy it while the stream goes on. NVIDIA's and AMD's can
    /// hang.
    #[cfg(windows)]
    pub fn has_async_teardown(self) -> bool {
        matches!(self, Nvenc | Amd | AmdFfmpeg)
    }

    /// Whether it has to be destroyed on the thread that made it, which has its OpenGL context
    #[cfg(target_os = "linux")]
    pub fn is_bound_to_thread(self) -> bool {
        matches!(self, Nvenc | NvencFfmpeg | Vaapi)
    }

    #[cfg(windows)]
    pub fn is_amd(self) -> bool {
        matches!(self, Amd | AmdFfmpeg)
    }

    /// The GOP size and the least distance of IDR frames, which come on demand if possible
    pub fn get_gop(self) -> (i32, i32) {
        match self {
            #[cfg(windows)]
            MediaFoundation => (120, 120),
            #[cfg(target_os = "linux")]
            Vulkan | Vaapi => (i16::MAX.into(), i32::MAX),
            _ => (i32::MAX, i32::MAX),
        }
    }

    pub fn has_rate_control_buffer(self) -> bool {
        match self {
            #[cfg(windows)]
            Quicksync => false,
            // Set by the platform if it's supported
            #[cfg(target_os = "linux")]
            Vaapi => false,
            _ => true,
        }
    }

    /// Whether variable bitrate has to stand for a constant one, with unofficial settings
    pub fn needs_variable_bitrate(self) -> bool {
        match self {
            #[cfg(windows)]
            Quicksync => true,
            _ => false,
        }
    }

    /// FFmpeg's options for the codec
    pub fn get_options(self, stream: &StreamConfig) -> Options {
        let video = settings::get().video;
        let format = stream.format;
        #[cfg(not(target_os = "macos"))]
        let is_h264 = format == VideoFormat::H264;
        let mut options = Options::new();
        let mut set = |name, value: &dyn ToString| options.push((name, value.to_string()));
        match self {
            #[cfg(any(windows, target_os = "linux"))]
            Nvenc => {}
            #[cfg(windows)]
            Amd => {}
            #[cfg(target_os = "linux")]
            NvencFfmpeg => {
                let nv = &video.nv_legacy;
                set("delay", &0);
                set("forced-idr", &1);
                set("zerolatency", &1);
                set("surfaces", &1);
                set("cbr_padding", &0);
                set("preset", &nv.preset);
                // NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY and NV_ENC_PARAMS_RC_CBR
                set("tune", &3);
                set("rc", &2);
                set("multipass", &nv.multipass);
                set("aq", &nv.aq);
                match format {
                    VideoFormat::Hevc => set("profile", &u8::from(stream.is_ten_bit)),
                    VideoFormat::Av1 => {}
                    _ => {
                        set("coder", &nv.h264_coder);
                        set("profile", &2);
                    }
                }
                if !is_h264 {
                    set("split_encode_mode", &nv.split_encode_mode);
                }
            }
            #[cfg(windows)]
            Quicksync => {
                if let Some(preset) = video.qsv.qsv_preset.get() {
                    set("preset", &preset);
                }
                set("forced_idr", &1);
                set("async_depth", &1);
                set("low_delay_brc", &1);
                set("low_power", &1);
                if format != VideoFormat::Av1 {
                    set("recovery_point_sei", &0);
                    set("pic_timing_sei", &0);
                }
                if is_h264 {
                    if let Some(cavlc) = video.qsv.qsv_cavlc.get() {
                        set("cavlc", &cavlc);
                    }
                    set("vcm", &1);
                    set("max_dec_frame_buffering", &1);
                }
                let profile = match (format, stream.is_yuv444, stream.is_ten_bit) {
                    (VideoFormat::Av1, is_yuv444, _) => 1 + i32::from(is_yuv444),
                    (VideoFormat::Hevc, true, _) => 4,
                    (VideoFormat::Hevc, false, is_ten_bit) => 1 + i32::from(is_ten_bit),
                    (_, true, _) => 244,
                    (_, false, _) => 100,
                };
                set("profile", &profile);
            }
            #[cfg(windows)]
            AmdFfmpeg => {
                let amd = &video.amd;
                let (usage, rate_control, quality) = match format {
                    VideoFormat::Hevc => {
                        (amd.amd_usage_hevc, amd.amd_rc_hevc, amd.amd_quality_hevc)
                    }
                    VideoFormat::Av1 => (amd.amd_usage_av1, amd.amd_rc_av1, amd.amd_quality_av1),
                    _ => (amd.amd_usage_h264, amd.amd_rc_h264, amd.amd_quality_h264),
                };
                let rate_control = rate_control.get();
                set("filler_data", &0);
                set("forced_idr", &1);
                set("async_depth", &1);
                set(
                    if is_h264 {
                        "frame_skipping"
                    } else {
                        "skip_frame"
                    },
                    &0,
                );
                let is_logged = settings::get().sunshine.min_log_level < 2;
                set("log_to_dbg", &u8::from(is_logged));
                // QVBR, HQVBR and HQCBR need it
                let has_preanalysis = rate_control.is_some_and(|mode| (4..=6).contains(&mode))
                    || amd.amd_preanalysis.get().is_some_and(|on| on != 0);
                set("preanalysis", &u8::from(has_preanalysis));
                // Doesn't go with a constant quantizer
                let adaptive_quantization = if rate_control == Some(0) {
                    Some(0)
                } else {
                    amd.amd_vbaq.get()
                };
                if format == VideoFormat::Av1 {
                    set("latency", &"lowest_latency");
                    if let Some(on) = adaptive_quantization {
                        set("aq_mode", &u8::from(on != 0));
                    }
                } else {
                    set("latency", &1);
                    if let Some(on) = adaptive_quantization {
                        set("vbaq", &on);
                    }
                }
                for (name, value) in [
                    ("quality", quality.get()),
                    ("rc", rate_control),
                    ("qvbr_quality_level", amd.amd_qvbr_quality_level.get()),
                    ("usage", usage.get()),
                    ("enforce_hrd", amd.amd_enforce_hrd.get()),
                ] {
                    if let Some(value) = value {
                        set(name, &value);
                    }
                }
                if format == VideoFormat::Hevc {
                    set("gops_per_idr", &1);
                    set("header_insertion_mode", &"idr");
                    // The lower levels that do for up to 4K
                    let size = i64::from(stream.width) * i64::from(stream.height);
                    let rate = size * i64::from(stream.framerate);
                    let level = match size {
                        ..=8_912_896 if rate <= 534_773_760 => "5.1",
                        ..=8_912_896 if rate <= 1_069_547_520 => "5.2",
                        _ => "auto",
                    };
                    set("level", &level);
                }
            }
            #[cfg(windows)]
            MediaFoundation => {
                set("hw_encoding", &1);
                set("rate_control", &"cbr");
                set("scenario", &"display_remoting");
            }
            #[cfg(target_os = "linux")]
            Vulkan => {
                set("idr_interval", &i32::MAX);
                set("tune", &video.vk.tune);
                set("rc_mode", &video.vk.rc_mode);
                set("units", &0);
                set("usage", &"stream");
                set("content", &"rendered");
            }
            #[cfg(target_os = "linux")]
            Vaapi => {
                set("async_depth", &1);
                set("idr_interval", &i32::MAX);
                if format != VideoFormat::Av1 {
                    set("sei", &0);
                }
            }
            #[cfg(target_os = "macos")]
            VideoToolbox => {
                set("allow_sw", &video.vt.vt_allow_sw);
                set("require_sw", &video.vt.vt_require_sw);
                set("realtime", &video.vt.vt_realtime);
                set("prio_speed", &1);
                set("max_ref_frames", &1);
            }
            Software => {
                if format == VideoFormat::Hevc {
                    set("forced-idr", &1);
                    // x265's info SEI moves the picture to the second packet of the frame, which
                    // Moonlight can't parse. It doesn't get gop_size.
                    set("x265-params", &"info=0:keyint=-1");
                }
                for (name, value) in [("preset", video.sw.sw_preset), ("tune", video.sw.sw_tune)] {
                    if !value.to_bytes().is_empty() {
                        set(name, &value.to_str());
                    }
                }
            }
        }
        options
    }

    /// Options to try after the encoder failed to open without them
    pub fn get_fallback_options(
        self,
        _format: VideoFormat,
    ) -> &'static [(&'static str, &'static str)] {
        match (self, _format) {
            // Some older GPUs can't encode with low power
            #[cfg(windows)]
            (Quicksync, VideoFormat::H264) => &[("low_power", "0")],
            #[cfg(windows)]
            (Quicksync, VideoFormat::Hevc) => {
                if settings::get().video.qsv.qsv_slow_hevc {
                    &[("low_power", "0")]
                } else {
                    &[("low_power", "1")]
                }
            }
            // AMF_VIDEO_ENCODER_USAGE_LOW_LATENCY, for
            // https://github.com/GPUOpen-LibrariesAndSDKs/AMF/issues/410
            #[cfg(windows)]
            (AmdFfmpeg, VideoFormat::H264) => &[("usage", "2")],
            #[cfg(target_os = "macos")]
            (VideoToolbox, VideoFormat::H264) => &[("flags", "-low_delay")],
            _ => &[],
        }
    }
}
