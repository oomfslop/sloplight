//! Encodes the images of the Windows capture

use std::any::Any;
use std::os::windows::io::{AsRawHandle, IntoRawHandle, OwnedHandle};
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use ash::vk;
use log::{debug, error, info, warn};
use windows::Win32::Foundation::{HANDLE, RECT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, ID3D11Device5, ID3D11ShaderResourceView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_UNSPECIFIED,
};
use windows::Win32::Graphics::Dxgi::IDXGIAdapter;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::core::{s, w};

use super::budget::{Budget, get_max_frame_bytes};
use super::codec::{self, Device, Image, Timeline};
use super::d3d11::{Converter, Input, Picture, Transfer, Transform};
use super::framing::{
    PACKET_BOUNDARY, get_shard_payload, write_length_prefixed_frame, write_record_frame,
};
use super::sys::GpuBuffers;
use crate::build_info;
use crate::rtx_hdr::{self, Runtime, TrueHdr};
use crate::video::backend::{
    self, AdapterId, Colorspace, PyrowaveEncoder, PyrowaveFrame, PyrowaveParams,
};
use crate::win_capture::image::{D3dImage, Surface};

/// Whether the driver can read D3D11 textures and fences. PyroWave's own check also wants kinds
/// of handles that aren't used here and Intel doesn't have.
fn check_import_support(device: &Device, plane_format: vk::Format) -> Result<(), String> {
    let (instance, gpu) = device.get_vulkan_handles();
    let queries = unsafe {
        GetModuleHandleW(w!("vulkan-1.dll"))
            .ok()
            .and_then(|loader| GetProcAddress(loader, s!("vkGetInstanceProcAddr")))
            .and_then(|get| {
                let get = std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    vk::PFN_vkGetInstanceProcAddr,
                >(get);
                let query_image = get(
                    instance,
                    c"vkGetPhysicalDeviceImageFormatProperties2".as_ptr(),
                )?;
                let query_semaphore = get(
                    instance,
                    c"vkGetPhysicalDeviceExternalSemaphoreProperties".as_ptr(),
                )?;
                Some((
                    std::mem::transmute::<
                        unsafe extern "system" fn(),
                        vk::PFN_vkGetPhysicalDeviceImageFormatProperties2,
                    >(query_image),
                    std::mem::transmute::<
                        unsafe extern "system" fn(),
                        vk::PFN_vkGetPhysicalDeviceExternalSemaphoreProperties,
                    >(query_semaphore),
                ))
            })
    };
    let (query_image, query_semaphore) =
        queries.ok_or("cannot query Vulkan D3D11 import capabilities")?;

    let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::D3D11_TEXTURE);
    let image = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(plane_format)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC)
        .push_next(&mut external);
    let mut external_properties = vk::ExternalImageFormatProperties::default();
    let mut properties = vk::ImageFormatProperties2::default().push_next(&mut external_properties);
    let result = unsafe { query_image(gpu, &image, &mut properties) };
    if result != vk::Result::SUCCESS
        || !external_properties
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
    {
        return Err(format!(
            "the Vulkan driver cannot import D3D11 {} plane textures",
            if plane_format == vk::Format::R16_UNORM {
                "R16"
            } else {
                "R8"
            }
        ));
    }

    // Some drivers mishandle a VkSemaphoreTypeCreateInfo for this kind of handle
    let semaphore = vk::PhysicalDeviceExternalSemaphoreInfo::default()
        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::D3D12_FENCE);
    let mut properties = vk::ExternalSemaphoreProperties::default();
    unsafe { query_semaphore(gpu, &semaphore, &mut properties) };
    if !properties
        .external_semaphore_features
        .contains(vk::ExternalSemaphoreFeatureFlags::IMPORTABLE)
    {
        return Err("the Vulkan driver cannot import D3D11 fences".into());
    }
    Ok(())
}

/// Why the GPU can't encode, if so. It makes a device, so it's slow.
pub fn probe(adapter: Option<AdapterId>) -> Result<(), String> {
    let device = Device::create(adapter)?;
    check_import_support(&device, vk::Format::R8_UNORM)?;
    unsafe { codec::Encoder::create(&device, 256, 256, false) }
        .map(drop)
        .map_err(|e| format!("the GPU cannot run the encoder: {e}"))
}

/// Fields are dropped in this order: what is imported before its device, and that before the
/// D3D11 device
struct Core {
    encoder: codec::Encoder,
    images: [Image; 3],
    views: GpuBuffers,
    timeline: Timeline,
    _device: Device,
    converter: Converter,
}

impl Core {
    fn create(
        params: &PyrowaveParams,
        adapter: &IDXGIAdapter,
        rotation: i32,
        shader_path: &Path,
    ) -> Result<Self, String> {
        let desc = unsafe { adapter.GetDesc() }
            .map_err(|e| format!("IDXGIAdapter::GetDesc failed: {e}"))?;
        let is_hdr = params.color.colorspace == Colorspace::Bt2020;
        if params.has_rtx_hdr && (desc.VendorId != 0x10de || !is_hdr || params.color.bit_depth < 10)
        {
            return Err("RTX HDR requires an NVIDIA adapter and a 10-bit HDR stream".into());
        }
        let converter = Converter::create(adapter, params, rotation, shader_path.to_owned())?;

        let plane_format = if params.color.bit_depth > 8 {
            vk::Format::R16_UNORM
        } else {
            vk::Format::R8_UNORM
        };
        let device = Device::create(Some(AdapterId {
            high: desc.AdapterLuid.HighPart,
            low: desc.AdapterLuid.LowPart,
        }))
        .map_err(|e| format!("no Vulkan device matches the capture adapter: {e}"))?;
        check_import_support(&device, plane_format)?;
        device.prefer_compute_queue();
        let encoder = unsafe {
            codec::Encoder::create(&device, params.width, params.height, params.is_yuv444)
        }?;

        let mut images = Vec::new();
        let mut views = GpuBuffers::default();
        for (plane, handle) in converter.share_planes()?.into_iter().enumerate() {
            let divisor = if plane == 0 || params.is_yuv444 { 1 } else { 2 };
            let info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(plane_format)
                .extent(vk::Extent3D {
                    width: params.width as u32 / divisor,
                    height: params.height as u32 / divisor,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC);
            let image = import_handle(handle, |handle| unsafe {
                Image::import(
                    &device,
                    handle,
                    vk::ExternalMemoryHandleTypeFlags::D3D11_TEXTURE,
                    &info,
                )
            })
            .map_err(|e| format!("plane {plane}: {e}"))?;
            views.planes[plane] = image
                .get_view()
                .map_err(|e| format!("plane {plane}: {e}"))?;
            images.push(image);
        }
        // D3D11 fences are D3D12 ones
        let timeline = import_handle(converter.share_fence()?, |handle| unsafe {
            Timeline::import(
                &device,
                handle,
                vk::ExternalSemaphoreHandleTypeFlags::D3D12_FENCE,
            )
        })?;
        Ok(Self {
            encoder,
            images: images
                .try_into()
                .map_err(|_| "there must be three planes")?,
            views,
            timeline,
            _device: device,
            converter,
        })
    }
}

fn import_handle<T>(
    handle: OwnedHandle,
    import: impl FnOnce(usize) -> Result<T, String>,
) -> Result<T, String> {
    let imported = import(handle.as_raw_handle() as usize)?;
    let _ = handle.into_raw_handle();
    Ok(imported)
}

struct RtxHdr {
    runtime: Runtime,
    converter: TrueHdr,
    display: RECT,
    mode: &'static str,
}

impl RtxHdr {
    fn convert(
        &mut self,
        device: &ID3D11Device5,
        image: &ID3D11Texture2D,
        transfer: Transfer,
    ) -> (Option<ID3D11ShaderResourceView>, Transfer) {
        let values = self.runtime.update(self.display).values;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { image.GetDesc(&mut desc) };
        let neutral = match transfer {
            Transfer::SdrToPq(_) => Transfer::SdrToPq(values.sdr_white_nits),
            transfer => transfer,
        };
        let is_sdr = matches!(
            desc.Format,
            DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R10G10B10A2_UNORM
        );
        let (mode, view, transfer) = match (is_sdr, values.is_enabled) {
            (true, true) => match self.converter.convert(device, image, &values) {
                Ok(converted) => (
                    "NGX TrueHDR active",
                    Some(converted.view.clone()),
                    Transfer::ScaledPq(converted.luminance_scale),
                ),
                Err(rtx_hdr::Error::NotReady) => {
                    ("waiting for NGX TrueHDR; neutral SDR-to-PQ", None, neutral)
                }
                Err(rtx_hdr::Error::Failed) => (
                    "NGX unavailable for frame; neutral SDR-to-PQ",
                    None,
                    neutral,
                ),
            },
            (true, false) => ("neutral SDR-to-PQ", None, neutral),
            (false, _) => ("native HDR", None, neutral),
        };
        if self.mode != mode {
            info!("PyroWave RTX HDR: {mode}");
            self.mode = mode;
        }
        (view, transfer)
    }
}

/// Logs the range of a value every 20 seconds
struct Statistic {
    name: &'static str,
    unit: &'static str,
    since: Instant,
    minimum: f64,
    maximum: f64,
    sum: f64,
    count: u32,
}

impl Statistic {
    fn new(name: &'static str, unit: &'static str) -> Self {
        Self {
            name,
            unit,
            since: Instant::now(),
            minimum: f64::INFINITY,
            maximum: f64::NEG_INFINITY,
            sum: 0.0,
            count: 0,
        }
    }

    fn add(&mut self, value: f64) {
        if self.count != 0 && self.since.elapsed() > Duration::from_secs(20) {
            let Self {
                name,
                unit,
                minimum,
                maximum,
                sum,
                count,
                ..
            } = self;
            debug!(
                "PyroWave: {name} (min/max/avg): {minimum:.2}{unit}/{maximum:.2}{unit}/{:.2}{unit}",
                *sum / f64::from(*count)
            );
            *self = Self::new(name, unit);
        }
        self.minimum = self.minimum.min(value);
        self.maximum = self.maximum.max(value);
        self.sum += value;
        self.count += 1;
    }
}

struct Statistics {
    encode: Statistic,
    size: Statistic,
    padding: Statistic,
    critical: Statistic,
    rate: Statistic,
    budget: Statistic,
}

/// It has to be dropped on the thread that encodes with it, for RTX HDR
pub struct Encoder {
    params: PyrowaveParams,
    budget: Budget,
    shard_payload: usize,
    rtx_hdr: Option<RtxHdr>,
    core: Core,
    opened: Vec<(Weak<Surface>, Input)>,
    is_failed: bool,
    has_warned_of_sdr: bool,
    statistics: Statistics,
}

// SAFETY: D3D11 objects are free-threaded, and PyroWave's only need calls not to overlap
unsafe impl Send for Encoder {}

impl Encoder {
    /// `display` is its place on the desktop. Failures are logged.
    pub fn new(
        params: &PyrowaveParams,
        adapter: &IDXGIAdapter,
        display: RECT,
        rotation: DXGI_MODE_ROTATION,
    ) -> Option<Self> {
        let Some(budget) = Budget::new(params) else {
            error!("PyroWave: invalid negotiated frame rate, bitrate or packet size");
            return None;
        };
        let (width, height) = (params.width, params.height);
        if width <= 0 || height <= 0 || (!params.is_yuv444 && (width | height) & 1 != 0) {
            error!("PyroWave: invalid stream size {width}x{height}");
            return None;
        }
        let shard_payload = get_shard_payload(params.packet_size);
        info!(
            "PyroWave encoder session: {width}x{height} {}, {}-bit {}, framing {} (shard payload {shard_payload}), budget {} bytes/frame",
            if params.is_yuv444 { "4:4:4" } else { "4:2:0" },
            params.color.bit_depth,
            if params.color.colorspace == Colorspace::Bt2020 {
                "HDR"
            } else {
                "SDR"
            },
            if params.is_length_prefixed {
                "length-prefixed"
            } else {
                "records"
            },
            budget.get_bytes()
        );

        let rotation = if rotation == DXGI_MODE_ROTATION_UNSPECIFIED {
            0
        } else {
            1 - rotation.0
        };
        let shader_path =
            Path::new(build_info::ASSETS).join("shaders/directx/convert_pyrowave_cs.hlsl");
        let core = Core::create(params, adapter, rotation, &shader_path)
            .inspect_err(|e| error!("PyroWave: encoder initialization failed: {e}"))
            .ok()?;
        info!("PyroWave encoder ready (Vulkan, D3D11 interop)");
        Some(Self {
            params: *params,
            budget,
            shard_payload,
            rtx_hdr: params.has_rtx_hdr.then(|| RtxHdr {
                runtime: Runtime::new(),
                converter: TrueHdr::new(),
                display,
                mode: "",
            }),
            core,
            opened: Vec::new(),
            is_failed: false,
            has_warned_of_sdr: false,
            statistics: Statistics {
                encode: Statistic::new("encode (GPU wait)", "ms"),
                size: Statistic::new("frame size", "KiB"),
                padding: Statistic::new("record padding", "%"),
                critical: Statistic::new("critical (coarsest level) share", "%"),
                rate: Statistic::new("encode rate", "fps"),
                budget: Statistic::new("frame budget", "bytes"),
            },
        })
    }

    fn open_surface(&mut self, surface: &Arc<Surface>) -> Result<Input, String> {
        self.opened.retain(|(opened, _)| opened.strong_count() != 0);
        let known = self
            .opened
            .iter()
            .find(|(opened, _)| std::ptr::eq(opened.as_ptr(), Arc::as_ptr(surface)));
        if let Some((_, input)) = known {
            return Ok(input.clone());
        }
        let device = self.core.converter.get_device();
        let open = || unsafe {
            let handle = HANDLE(surface.handle.as_raw_handle());
            let texture: ID3D11Texture2D = device.OpenSharedResource1(handle)?;
            let mut view = None;
            device.CreateShaderResourceView(&texture, None, Some(&mut view))?;
            Ok(Input {
                view: view.ok_or_else(windows::core::Error::empty)?,
                mutex: windows::core::Interface::cast(&texture)?,
            })
        };
        let input = open()
            .map_err(|e: windows::core::Error| format!("opening the captured frame failed: {e}"))?;
        self.opened.push((Arc::downgrade(surface), input.clone()));
        Ok(input)
    }

    fn get_transfer(&mut self, surface: &Surface) -> Transfer {
        let is_hdr = self.params.color.colorspace == Colorspace::Bt2020;
        if surface.format == DXGI_FORMAT_R16G16B16A16_FLOAT {
            return if is_hdr { Transfer::Pq } else { Transfer::Srgb };
        }
        if !is_hdr {
            return Transfer::None;
        }
        if !self.has_warned_of_sdr {
            warn!("PyroWave: HDR stream with an SDR capture format; mapping SDR white to 100 nits");
            self.has_warned_of_sdr = true;
        }
        Transfer::SdrToPq(100.0)
    }

    fn try_encode(
        &mut self,
        image: &D3dImage,
        output: &mut Vec<u8>,
    ) -> Result<PyrowaveFrame, String> {
        let maximum_bytes = self.budget.get_bytes();
        let Some(surface) = image.surface.as_ref().filter(|_| maximum_bytes != 0) else {
            return Ok(PyrowaveFrame::Skipped);
        };
        let picture = if image.is_blank {
            None
        } else {
            Some(Picture {
                input: self.open_surface(surface)?,
                width: image.width,
                height: image.height,
                transfer: self.get_transfer(surface),
            })
        };

        let core = &mut self.core;
        let mut convert = self.rtx_hdr.as_mut().map(|rtx_hdr| {
            |device: &ID3D11Device5, image: &ID3D11Texture2D, transfer| {
                rtx_hdr.convert(device, image, transfer)
            }
        });
        let transform = convert
            .as_mut()
            .map(|convert| -> &mut Transform { convert });
        if !core.converter.convert(picture.as_ref(), transform)? {
            return Ok(PyrowaveFrame::Skipped);
        }

        let start = Instant::now();
        // SAFETY: they were made together, and the converter waits for the end of the encode
        unsafe {
            core.encoder.encode(
                &core.images,
                &core.views,
                &core.timeline,
                core.converter.fence_value,
                maximum_bytes,
            )
        }?;
        let elapsed = start.elapsed();

        let mut critical_bytes = 0;
        if self.params.is_length_prefixed {
            write_length_prefixed_frame(core.encoder.packetize(PACKET_BOUNDARY)?, output);
            let has_critical_fec = self.params.critical_fec_percentage > 0;
            if output.len() > get_max_frame_bytes(self.params.packet_size, has_critical_fec) {
                output.clear();
                warn!(
                    "PyroWave: encoded frame exceeds the negotiated transport capacity; skipping it"
                );
                return Ok(PyrowaveFrame::Skipped);
            }
        } else {
            let mut packets = core.encoder.packetize(u32::MAX as usize)?;
            let (Some(bitstream), None) = (packets.next(), packets.next()) else {
                return Err("packetizing the frame didn't produce one packet".into());
            };
            let frame = write_record_frame(bitstream, self.shard_payload, maximum_bytes, output)
                .ok_or("the encoder produced a malformed bitstream")?;
            critical_bytes = frame.critical_bytes;
            let get_share = |bytes| 100.0 * bytes as f64 / output.len() as f64;
            self.statistics.padding.add(get_share(frame.padding_bytes));
            self.statistics.critical.add(get_share(critical_bytes));
        }
        self.statistics.encode.add(elapsed.as_secs_f64() * 1000.0);
        self.statistics.size.add(output.len() as f64 / 1024.0);
        Ok(PyrowaveFrame::Encoded { critical_bytes })
    }
}

impl PyrowaveEncoder for Encoder {
    fn encode(&mut self, image: &Arc<dyn backend::Image>, output: &mut Vec<u8>) -> PyrowaveFrame {
        output.clear();
        if self.is_failed {
            return PyrowaveFrame::Failed;
        }
        let image: &dyn Any = &**image;
        let result = image
            .downcast_ref()
            .ok_or_else(|| "the selected capture method delivers system-memory frames".into())
            .and_then(|image| self.try_encode(image, output));
        result.unwrap_or_else(|e| {
            error!("PyroWave: {e}");
            self.is_failed = true;
            PyrowaveFrame::Failed
        })
    }

    fn set_bitrate(&mut self, bitrate_kbps: i32) {
        self.budget.set_bitrate(bitrate_kbps);
        info!(
            "PyroWave: bitrate {bitrate_kbps} kbps, budget {} bytes/frame",
            self.budget.get_bytes()
        );
    }

    fn start_frame(&mut self, at: Instant) {
        self.budget.start_frame(at);
        self.statistics.rate.add(self.budget.get_frame_rate());
        self.statistics.budget.add(self.budget.get_bytes() as f64);
    }
}
