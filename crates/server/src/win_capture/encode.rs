//! The encoder inputs that convert images in video memory

use std::ffi::c_void;
use std::sync::Arc;

use log::{error, warn};
use windows::Win32::Graphics::Direct3D11::{D3D11_BIND_RENDER_TARGET, ID3D11Texture2D};
use windows::core::Interface as _;

use super::Source;
use super::convert::D3dConverter;
use crate::video::backend::{
    AmfInput, AvcodecConverter, Color, Converted, Converter, EncodeParams, HdrMetadata, Image,
    NvencInput, PixelFormat, StreamConfig, VideoFormat,
};
use crate::video::ffmpeg::{self, describe_error, sys};
use crate::{amf, nvenc};

/// The start of AVD3D11VADeviceContext, which only grew at its end
#[repr(C)]
struct AvDeviceContext {
    /// Released by FFmpeg
    device: *mut c_void,
    device_context: *mut c_void,
    video_device: *mut c_void,
    video_context: *mut c_void,
    lock: Option<unsafe extern "C" fn(context: *mut c_void)>,
    unlock: Option<unsafe extern "C" fn(context: *mut c_void)>,
    lock_context: *mut c_void,
}

/// The start of AVD3D11VAFramesContext
#[repr(C)]
struct AvFramesContext {
    texture: *mut c_void,
    bind_flags: u32,
    misc_flags: u32,
}

pub fn is_codec_supported(source: &Source, codec: &str, config: &StreamConfig) -> bool {
    let make_version =
        |major: u64, minor: u64, release: u64| major << 48 | minor << 32 | release << 16;
    match source.adapter_description.VendorId {
        // AMD
        0x1002 => {
            if !codec.ends_with("_amf") {
                return false;
            }
            let Some(version) = amf::get_runtime_version() else {
                warn!("Detected AMD GPU but AMF failed to load");
                return true;
            };
            let is_av1 = config.format == VideoFormat::Av1;
            let (kind, missing) = if is_av1 && version < make_version(1, 4, 30) {
                // AMF 1.4.30 adds ultra low latency mode for AV1. Don't use AV1 on earlier versions.
                // This corresponds to driver version 23.5.2 (23.10.01.45) or newer.
                ("AV1", "AV1")
            } else if config.is_ten_bit && version < make_version(1, 4, 23) {
                // Older versions of the AMD AMF runtime can crash when fed P010 surfaces.
                // Fail if AMF version is below 1.4.23 where HEVC Main10 encoding was introduced.
                // AMF 1.4.23 corresponds to driver version 21.12.1 (21.40.11.03) or newer.
                ("HDR", "HEVC Main10")
            } else {
                return true;
            };
            let [major, minor, release, build] =
                [48, 32, 16, 0].map(|shift| version >> shift & 0xffff);
            warn!("{kind} encoding is disabled on AMF version {major}.{minor}.{release}.{build}");
            warn!("If your AMD GPU supports {missing} encoding, update your graphics drivers!");
            false
        }
        // Intel, whose encoder takes 4:4:4 only in HEVC
        0x8086 => {
            codec.ends_with("_qsv") && !(config.is_yuv444 && config.format != VideoFormat::Hevc)
        }
        // NVIDIA
        0x10de => codec.ends_with("_nvenc"),
        // Qualcomm
        0x4d4f_4351 | 0x5143 => codec.ends_with("_mf"),
        vendor => {
            warn!("Unknown GPU vendor ID: {vendor:08X}");
            true
        }
    }
}

/// `EncodeParams` to keep
struct Params {
    source: Arc<Source>,
    config: StreamConfig,
    pixels: PixelFormat,
    color: Color,
    hdr_metadata: Option<HdrMetadata>,
}

impl Params {
    fn new(source: &Arc<Source>, params: &EncodeParams) -> Self {
        Self {
            source: source.clone(),
            config: params.config.clone(),
            pixels: params.pixels,
            color: params.color,
            hdr_metadata: params.hdr_metadata,
        }
    }

    fn borrow(&self) -> EncodeParams<'_> {
        EncodeParams {
            config: &self.config,
            pixels: self.pixels,
            color: self.color,
            hdr_metadata: self.hdr_metadata,
        }
    }

    fn open_converter(&self) -> Option<D3dConverter> {
        D3dConverter::open(
            &self.source,
            self.pixels,
            self.color,
            self.config.has_rtx_hdr,
        )
    }
}

/// For FFmpeg's encoders
pub struct FfmpegInput {
    params: Params,
    frame: Option<ffmpeg::Frame>,
    converter: Option<D3dConverter>,
}

impl FfmpegInput {
    pub fn new(source: &Arc<Source>, params: &EncodeParams) -> Self {
        Self {
            params: Params::new(source, params),
            frame: None,
            converter: None,
        }
    }
}

impl Converter for FfmpegInput {
    fn convert(&mut self, image: &dyn Image) -> Option<Converted> {
        self.converter.as_mut()?.convert(image)
    }
}

impl AvcodecConverter for FfmpegInput {
    fn initialize(&mut self) -> bool {
        if self.converter.is_none() {
            self.converter = self.params.open_converter();
        }
        self.converter.is_some()
    }

    fn is_codec_supported(&self, codec: &str, config: &StreamConfig) -> bool {
        is_codec_supported(&self.params.source, codec, config)
    }

    fn create_device_context(
        &mut self,
        derived: Option<sys::AVHWDeviceType>,
    ) -> Option<ffmpeg::Buffer> {
        /// Only one thread uses the device
        unsafe extern "C" fn do_nothing(_context: *mut c_void) {}

        let converter = self.converter.as_ref()?;
        unsafe {
            let buffer = ffmpeg::Buffer::from_raw(sys::av_hwdevice_ctx_alloc(
                sys::AV_HWDEVICE_TYPE_D3D11VA,
            ))?;
            let context = (*buffer.as_ptr()).data.cast::<sys::AVHWDeviceContext>();
            let context = (*context).hwctx.cast::<AvDeviceContext>();
            (*context).device = converter.device.clone().into_raw();
            // Without functions FFmpeg makes a lock of its own
            (*context).lock = Some(do_nothing);
            (*context).unlock = Some(do_nothing);
            let result = sys::av_hwdevice_ctx_init(buffer.as_ptr());
            if result != 0 {
                error!(
                    "Failed to create FFMpeg hardware device context: {}",
                    describe_error(result)
                );
                return None;
            }
            // QuickSync uses the device on other threads
            if derived == Some(sys::AV_HWDEVICE_TYPE_QSV) && !converter.protect_from_threads() {
                return None;
            }
            Some(buffer)
        }
    }

    fn init_frames_context(&mut self, frames: &mut sys::AVHWFramesContext) {
        // It can also be the one of QuickSync
        if unsafe { (*frames.device_ctx).type_ } == sys::AV_HWDEVICE_TYPE_D3D11VA {
            let context = unsafe { &mut *frames.hwctx.cast::<AvFramesContext>() };
            context.bind_flags = D3D11_BIND_RENDER_TARGET.0 as u32;
            context.misc_flags = 0;
        }
        frames.initial_pool_size = 1;
    }

    fn set_frame(&mut self, frame: ffmpeg::Frame, frames: Option<&ffmpeg::Buffer>) -> bool {
        let Some(converter) = &mut self.converter else {
            return false;
        };
        let frame = self.frame.insert(frame);
        if frame.buf[0].is_null() {
            let frames = frames.map_or(std::ptr::null_mut(), ffmpeg::Buffer::as_ptr);
            let result = unsafe { sys::av_hwframe_get_buffer(frames, &mut **frame, 0) };
            if result != 0 {
                error!("Failed to get hwframe buffer: {}", describe_error(result));
                return false;
            }
        }
        let mut texture = frame.data[0].cast::<c_void>();
        let mapped;
        if frame.format != sys::AV_PIX_FMT_D3D11 {
            // Of a derived context
            let Some(mut direct) = ffmpeg::Frame::new() else {
                return false;
            };
            direct.format = sys::AV_PIX_FMT_D3D11;
            let flags = sys::AV_HWFRAME_MAP_WRITE | sys::AV_HWFRAME_MAP_OVERWRITE;
            let result = unsafe { sys::av_hwframe_map(&mut *direct, &**frame, flags) };
            if result != 0 {
                error!("Failed to map D3D11 frame: {}", describe_error(result));
                return false;
            }
            mapped = direct;
            texture = mapped.data[0].cast();
        }
        let (width, height) = (frame.width, frame.height);
        let Some(texture) = (unsafe { ID3D11Texture2D::from_raw_borrowed(&texture) }) else {
            return false;
        };
        converter
            .set_size(width, height)
            .and_then(|()| converter.set_target(texture))
            .is_some()
    }

    fn get_frame(&mut self) -> &mut sys::AVFrame {
        self.frame.as_mut().expect("set before")
    }
}

/// For the native NVIDIA encoder
pub struct NvidiaInput {
    params: Params,
    encoder: nvenc::Encoder,
    converter: D3dConverter,
}

impl NvidiaInput {
    pub fn open(source: &Arc<Source>, params: &EncodeParams) -> Option<Self> {
        let is_supported = matches!(
            params.pixels,
            PixelFormat::Nv12 | PixelFormat::P010 | PixelFormat::Ayuv | PixelFormat::Yuv444p16
        );
        if !is_supported {
            error!("Unexpected pixel format for NvENC [{:?}]", params.pixels);
            return None;
        }
        let params = Params::new(source, params);
        let converter = params.open_converter()?;
        // It may be dropped on another thread
        converter.protect_from_threads();
        Some(Self {
            encoder: nvenc::Encoder::open(&converter.device),
            converter,
            params,
        })
    }
}

impl Converter for NvidiaInput {
    fn convert(&mut self, image: &dyn Image) -> Option<Converted> {
        self.converter.convert(image)
    }
}

impl NvencInput for NvidiaInput {
    fn initialize(&mut self) -> bool {
        let config = &self.params.config;
        self.encoder.start(&self.params.borrow())
            && self
                .converter
                .set_size(config.width, config.height)
                .and_then(|()| self.converter.set_target(self.encoder.get_texture()?))
                .is_some()
    }

    fn get_encoder(&mut self) -> &mut nvenc::Encoder {
        &mut self.encoder
    }
}

/// For the native AMD encoder
pub struct AmdInput {
    params: Params,
    encoder: Option<amf::Encoder>,
    converter: Option<D3dConverter>,
}

impl AmdInput {
    pub fn new(source: &Arc<Source>, params: &EncodeParams) -> Self {
        Self {
            params: Params::new(source, params),
            encoder: None,
            converter: None,
        }
    }
}

impl Converter for AmdInput {
    fn convert(&mut self, image: &dyn Image) -> Option<Converted> {
        let converter = self.converter.as_mut()?;
        let encoder = self.encoder.as_mut()?;
        let converted = encoder
            .acquire_input()
            .and_then(|texture| converter.set_target(texture))
            .and_then(|()| converter.convert(image));
        if converted.is_none_or(|converted| converted.is_repeat) {
            encoder.cancel_input();
        }
        converted
    }
}

impl AmfInput for AmdInput {
    fn initialize(&mut self) -> Result<(), amf::Failure> {
        let mut converter = self
            .params
            .open_converter()
            .ok_or(amf::Failure::DeviceOrCapture)?;
        // It may be dropped on another thread
        converter.protect_from_threads();
        let encoder = amf::Encoder::open(&converter.device, &self.params.borrow())?;
        let config = &self.params.config;
        converter
            .set_size(config.width, config.height)
            .ok_or(amf::Failure::Conversion)?;
        self.encoder = Some(encoder);
        self.converter = Some(converter);
        Ok(())
    }

    fn get_encoder(&mut self) -> &mut amf::Encoder {
        self.encoder.as_mut().expect("initialized before")
    }
}
