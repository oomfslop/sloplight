//! Displays without a screen

use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use log::error;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{D3D11_CREATE_DEVICE_VIDEO_SUPPORT, ID3D11Device};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_MODE_ROTATION_IDENTITY,
};
use windows::Win32::Graphics::Dxgi::DXGI_ADAPTER_FLAG_SOFTWARE;

use super::Source;
use super::encode::{AmdInput, FfmpegInput, NvidiaInput, is_codec_supported};
use super::image::{D3dImage, MemoryImage};
use super::output::{create_device, create_factory, enumerate_adapters};
use crate::video::backend::{
    AdapterId, AmfInput, AvcodecInput, CaptureEnd, Display, EncodeParams, Frame, FrameSink,
    Geometry, HdrMetadata, Image, Memory, NvencInput, StreamConfig,
};
#[cfg(feature = "pyrowave")]
use crate::{
    pyrowave,
    video::backend::{PyrowaveEncoder, PyrowaveParams},
};

/// Black frames in the size and at the rate of the stream, for one without video or to probe an
/// encoder
struct Synthetic {
    width: i32,
    height: i32,
    framerate: i32,
    is_hdr: bool,
    adapter: Option<AdapterId>,
    /// None in system memory
    video: Option<(Arc<Source>, ID3D11Device)>,
}

/// Encoder probes capture nothing, so they need no desktop
pub fn open_synthetic_display(
    memory: Memory,
    config: &StreamConfig,
    required_adapter: Option<AdapterId>,
) -> Option<Arc<dyn Display>> {
    let (width, height) = (config.width.max(1), config.height.max(1));
    let mut display = Synthetic {
        width,
        height,
        framerate: config.framerate.max(1),
        is_hdr: config.is_ten_bit && !config.forces_sdr,
        adapter: required_adapter,
        video: None,
    };
    if memory != Memory::System {
        let factory = create_factory()?;
        let (adapter, description) = enumerate_adapters(&factory)
            .map_while(Result::ok)
            .filter_map(|adapter| {
                let description = unsafe { adapter.GetDesc1() }.ok()?;
                Some((adapter, description))
            })
            .find(|(_, description)| {
                description.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0
                    && required_adapter.is_none_or(|id| id == description.AdapterLuid.into())
            })?;
        let (device, ..) = create_device(&adapter, D3D11_CREATE_DEVICE_VIDEO_SUPPORT)
            .inspect_err(|e| error!("Failed to create D3D11 device: {e}"))
            .ok()?;
        display.adapter = Some(description.AdapterLuid.into());
        let source = Source {
            adapter,
            adapter_description: description,
            rect: RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            },
            rotation: DXGI_MODE_ROTATION_IDENTITY,
            width: width as u32,
            height: height as u32,
            is_padded: false,
        };
        display.video = Some((Arc::new(source), device));
    }
    Some(Arc::new(display))
}

impl Display for Synthetic {
    fn get_geometry(&self) -> Geometry {
        Geometry {
            env_width: self.width,
            env_height: self.height,
            env_logical_width: self.width,
            env_logical_height: self.height,
            width: self.width,
            height: self.height,
            logical_width: self.width,
            logical_height: self.height,
            ..Default::default()
        }
    }

    fn get_adapter(&self) -> Option<AdapterId> {
        self.adapter
    }

    fn is_hdr(&self) -> bool {
        self.is_hdr
    }

    fn get_hdr_metadata(&self) -> Option<HdrMetadata> {
        self.is_hdr.then_some(HdrMetadata {
            // Rec. 2020 with a D65 white
            primaries: [[35400, 14600], [8500, 39850], [6550, 2300]],
            white: [15635, 16450],
            max_display_luminance: 1000,
            min_display_luminance: 1,
            max_content_light_level: 1000,
            max_frame_average_light_level: 250,
            max_full_frame_luminance: 400,
        })
    }

    fn create_image(&self) -> Option<Box<dyn Image>> {
        Some(if self.video.is_some() {
            Box::new(D3dImage::new(self.width as u32, self.height as u32))
        } else {
            Box::new(MemoryImage::default())
        })
    }

    fn fill_placeholder(&self, image: &mut dyn Image) -> bool {
        let image: &mut dyn std::any::Any = image;
        if let Some(image) = image.downcast_mut::<MemoryImage>() {
            image.clear(self.width as usize, self.height as usize);
            return true;
        }
        let Some((image, (_, device))) = image.downcast_mut::<D3dImage>().zip(self.video.as_ref())
        else {
            return false;
        };
        let format = if self.is_hdr {
            DXGI_FORMAT_R16G16B16A16_FLOAT
        } else {
            DXGI_FORMAT_B8G8R8A8_UNORM
        };
        let is_ready = image.prepare(device, format).is_some();
        image.is_blank = true;
        is_ready
    }

    fn capture(&self, sink: &mut dyn FrameSink) -> CaptureEnd {
        let interval = Duration::from_secs(1) / self.framerate as u32;
        loop {
            let Some(mut image) = sink.pull() else {
                return CaptureEnd::Stopped;
            };
            let is_filled = if self.video.is_some() {
                image
                    .get_mut::<D3dImage>()
                    .is_some_and(|image| self.fill_placeholder(image))
            } else {
                image
                    .get_mut::<MemoryImage>()
                    .is_some_and(|image| self.fill_placeholder(image))
            };
            if !is_filled {
                return CaptureEnd::Failed;
            }
            let now = Some(Instant::now());
            let frame = Frame {
                image: image.share(),
                captured_at: now,
                processed_at: now,
                is_placeholder: true,
            };
            if sink.push(frame).is_break() {
                return CaptureEnd::Stopped;
            }
            sleep(interval.max(Duration::from_millis(1)));
        }
    }

    fn is_codec_supported(&self, codec: &str, config: &StreamConfig) -> bool {
        self.video
            .as_ref()
            .is_none_or(|(source, _)| is_codec_supported(source, codec, config))
    }

    fn create_avcodec_input(&self, params: &EncodeParams) -> Option<AvcodecInput> {
        Some(match &self.video {
            Some((source, _)) => AvcodecInput::Gpu(Box::new(FfmpegInput::new(source, params))),
            None => AvcodecInput::Memory,
        })
    }

    fn create_nvenc_input(&self, params: &EncodeParams) -> Option<Box<dyn NvencInput>> {
        let (source, _) = self.video.as_ref()?;
        Some(Box::new(NvidiaInput::open(source, params)?))
    }

    fn create_amf_input(&self, params: &EncodeParams) -> Option<Box<dyn AmfInput>> {
        let (source, _) = self.video.as_ref()?;
        Some(Box::new(AmdInput::new(source, params)))
    }

    #[cfg(feature = "pyrowave")]
    fn create_pyrowave_encoder(&self, params: &PyrowaveParams) -> Option<Box<dyn PyrowaveEncoder>> {
        let (source, _) = self.video.as_ref()?;
        let encoder =
            pyrowave::Encoder::new(params, &source.adapter, source.rect, source.rotation)?;
        Some(Box::new(encoder))
    }
}
