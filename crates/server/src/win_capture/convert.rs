//! Converts images to the textures of an encoder, on a device of its own

use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use log::{error, info, warn};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_RENDER_TARGET_VIEW_DESC,
    D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT,
    ID3D11Buffer, ID3D11Device, ID3D11Device1, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11PixelShader, ID3D11RenderTargetView, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UINT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UINT,
    DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16_UINT, DXGI_FORMAT_R16_UNORM,
    DXGI_FORMAT_R16G16_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIKeyedMutex};
use windows::core::Interface as _;

use super::d3d::{create_buffer, create_pixel_shader, create_vertex_shader, set_common_state};
use super::image::{D3dImage, Surface, TextureLock};
use super::output::create_device;
use super::{Source, describe_format, to_instant};
use crate::rtx_hdr::{self, Error, FrameState, Runtime, TrueHdr};
use crate::video::backend::{Color, Colorspace, Converted, Image, PixelFormat};
use crate::win::borrow;

/// How the values of an image are encoded, as an index of the shaders for them. The last two are
/// only for HDR outputs.
#[derive(Clone, Copy, PartialEq)]
enum Input {
    Srgb,
    /// scRGB
    Linear,
    /// sRGB that is shown at the brightness of the parameter
    SrgbToPq,
    /// scRGB to multiply by the parameter
    Scaled,
}

/// Draws one texture view of the target
struct Pass {
    view_format: DXGI_FORMAT,
    /// None if black has to be drawn
    clear_color: Option<[f32; 4]>,
    vertex_shader: ID3D11VertexShader,
    pixel_shaders: Vec<ID3D11PixelShader>,
    /// The vertex shader draws a triangle for each
    viewports: Vec<D3D11_VIEWPORT>,
    full_viewports: Vec<D3D11_VIEWPORT>,
}

struct Target {
    texture: ID3D11Texture2D,
    views: Vec<Option<ID3D11RenderTargetView>>,
    /// Around the picture, if its aspect ratio is another one
    is_cleared: bool,
}

/// A surface of an image on this device
struct Opened {
    surface: Weak<Surface>,
    mutex: IDXGIKeyedMutex,
    view: Option<ID3D11ShaderResourceView>,
}

/// Makes HDR pictures of SDR images
struct RtxHdr {
    runtime: Runtime,
    engine: TrueHdr,
    /// A copy of the image, without its lock
    input: Option<(ID3D11Texture2D, ID3D11ShaderResourceView, DXGI_FORMAT)>,
    parameter: Option<(f32, ID3D11Buffer)>,
    logged: Option<(rtx_hdr::Source, bool, &'static str)>,
    has_failed: bool,
    has_logged_format: bool,
}

impl RtxHdr {
    fn new() -> Self {
        Self {
            runtime: Runtime::new(),
            engine: TrueHdr::new(),
            input: None,
            parameter: None,
            logged: None,
            has_failed: false,
            has_logged_format: false,
        }
    }

    fn log_change(&mut self, frame: &FrameState) {
        let values = &frame.values;
        let state = (values.source, values.is_enabled, frame.foreground);
        if self.logged.replace(state) == Some(state) {
            return;
        }
        if values.is_enabled {
            info!(
                "RTX HDR: applying {} TrueHDR conversion (contrast={}, saturation={}, middleGray={}, peak={} nits, foreground={}).",
                values.source.get_name(),
                values.contrast,
                values.saturation,
                values.middle_gray,
                values.peak_brightness,
                frame.foreground
            );
            return;
        }
        let reason = match frame.foreground {
            _ if frame.is_app_visible => "RTX HDR is disabled for the visible app/runtime override",
            "desktop-visible" => "desktop or unrelated UI is visible above the fullscreen game",
            "visibility-unknown" => "no unobscured fullscreen game surface could be confirmed",
            _ => "the visible content does not match the streamed app",
        };
        info!(
            "RTX HDR: bypassing TrueHDR conversion because {reason}. Encoding through neutral SDR-to-PQ path (SDR white={} nits).",
            values.sdr_white_nits
        );
    }

    /// Copies the image, so that its lock isn't held during the conversion
    fn copy_input(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        source: &ID3D11ShaderResourceView,
        size: (u32, u32),
        format: DXGI_FORMAT,
    ) -> windows::core::Result<()> {
        if self.input.as_ref().is_none_or(|input| input.2 != format) {
            self.input = None;
            let description = D3D11_TEXTURE2D_DESC {
                Width: size.0,
                Height: size.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let (mut texture, mut view) = (None, None);
            unsafe {
                device.CreateTexture2D(&description, None, Some(&mut texture))?;
                let texture = texture.ok_or_else(windows::core::Error::empty)?;
                device.CreateShaderResourceView(&texture, None, Some(&mut view))?;
                self.input = view.map(|view| (texture, view, format));
            }
        }
        if let Some((texture, ..)) = &self.input {
            unsafe { context.CopyResource(texture, &source.GetResource()?) };
        }
        Ok(())
    }

    fn set_parameter(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        value: f32,
    ) -> Option<()> {
        if self.parameter.as_ref().is_none_or(|(old, _)| *old != value) {
            self.parameter = Some((value, create_buffer(device, &[value, 0.0, 0.0, 0.0])?));
        }
        let buffer = self.parameter.as_ref().map(|(_, buffer)| buffer.clone());
        unsafe { context.PSSetConstantBuffers(1, Some(&[buffer])) };
        Some(())
    }

    /// Releases the lock early if it can. Gives what to draw instead of the image.
    fn convert(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        source: &Source,
        view: &ID3D11ShaderResourceView,
        format: DXGI_FORMAT,
        lock: &mut Option<TextureLock>,
    ) -> Option<(ID3D11ShaderResourceView, Input)> {
        let frame = self.runtime.update(source.rect);
        if !matches!(
            format,
            DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R10G10B10A2_UNORM
        ) {
            if frame.values.is_enabled && !std::mem::replace(&mut self.has_logged_format, true) {
                info!(
                    "RTX HDR: the capture format {} isn't SDR; streaming it unconverted.",
                    describe_format(format)
                );
            }
            return None;
        }
        self.log_change(&frame);
        let values = frame.values;
        if !values.is_enabled {
            self.set_parameter(device, context, values.sdr_white_nits)?;
            return Some((view.clone(), Input::SrgbToPq));
        }

        if let Err(e) = self.copy_input(device, context, view, source.get_unrotated_size(), format)
        {
            if !std::mem::replace(&mut self.has_failed, true) {
                warn!("RTX HDR: failed to copy the image: {e}");
            }
            self.set_parameter(device, context, values.sdr_white_nits)?;
            return Some((view.clone(), Input::SrgbToPq));
        }
        *lock = None;
        let (texture, copy, _) = self.input.as_ref()?;
        let copy = copy.clone();
        let error = match self.engine.convert(device, texture, &values) {
            Ok(converted) => {
                let (view, scale) = (converted.view.clone(), converted.luminance_scale);
                if scale > 1.0 {
                    self.set_parameter(device, context, scale)?;
                    return Some((view, Input::Scaled));
                }
                return Some((view, Input::Linear));
            }
            Err(error) => error,
        };
        if error == Error::Failed && !std::mem::replace(&mut self.has_failed, true) {
            warn!("RTX HDR: TrueHDR conversion failed; streaming it as SDR.");
        }
        self.set_parameter(device, context, values.sdr_white_nits)?;
        Some((copy, Input::SrgbToPq))
    }
}

pub struct D3dConverter {
    source: Arc<Source>,
    pixels: PixelFormat,
    color: Color,
    passes: Vec<Pass>,
    /// An encoder has only a few textures
    targets: Vec<Target>,
    current: usize,
    opened: Vec<Opened>,
    /// Of the helper's texture: the one that was last converted
    last_record: Option<(u64, i64)>,
    warned_of_record_at: Option<Instant>,
    rtx_hdr: Option<RtxHdr>,
    pub context: ID3D11DeviceContext,
    pub device: ID3D11Device,
}

fn get_viewport(left: f32, top: f32, width: f32, height: f32) -> D3D11_VIEWPORT {
    D3D11_VIEWPORT {
        TopLeftX: left,
        TopLeftY: top,
        Width: width,
        Height: height,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    }
}

impl D3dConverter {
    pub fn open(
        source: &Arc<Source>,
        pixels: PixelFormat,
        color: Color,
        has_rtx_hdr: bool,
    ) -> Option<Self> {
        let (device, context, _) =
            create_device(&source.adapter, D3D11_CREATE_DEVICE_VIDEO_SUPPORT)
                .inspect_err(|e| error!("Failed to create encoder D3D11 device: {e}"))
                .ok()?;
        let dxgi: IDXGIDevice = device
            .cast()
            .inspect_err(|e| error!("Failed to query DXGI interface from device: {e}"))
            .ok()?;
        if unsafe { dxgi.SetGPUThreadPriority(7) }.is_err() {
            warn!(
                "Failed to increase encoding GPU thread priority. Please run application as administrator for optimal performance."
            );
        }
        set_common_state(&device, &context)?;

        // The fourth row is unused
        let is_unorm = matches!(pixels, PixelFormat::Nv12 | PixelFormat::P010);
        let [y, u, v] = color.get_matrix(is_unorm);
        let matrix = create_buffer(&device, &[y, u, v, [1.0, 0.0, 1.0, 0.0]])?;
        // The rotation counts clockwise quarter turns, from 1 for none
        let quarters = (source.rotation.0 - 1).max(0);
        let rotation = create_buffer(&device, &[-quarters, 0, 0, 0])?;
        unsafe {
            context.VSSetConstantBuffers(1, Some(&[Some(rotation)]));
            context.VSSetConstantBuffers(3, Some(&[Some(matrix.clone())]));
            context.PSSetConstantBuffers(0, Some(&[Some(matrix)]));
        }
        let is_hdr = color.colorspace == Colorspace::Bt2020
            && !matches!(pixels, PixelFormat::Nv12 | PixelFormat::Ayuv);
        if has_rtx_hdr && !is_hdr {
            info!("RTX HDR: stream is not HDR; TrueHDR conversion inactive.");
        }
        Some(Self {
            source: source.clone(),
            pixels,
            color,
            passes: Vec::new(),
            targets: Vec::new(),
            current: 0,
            opened: Vec::new(),
            last_record: None,
            warned_of_record_at: None,
            rtx_hdr: (has_rtx_hdr && is_hdr).then(RtxHdr::new),
            context,
            device,
        })
    }

    /// Lets the driver or another thread use the device while images are converted
    pub fn protect_from_threads(&self) -> bool {
        match self.device.cast::<ID3D11Multithread>() {
            Ok(multithread) => {
                let _ = unsafe { multithread.SetMultithreadProtected(true) };
                true
            }
            Err(e) => {
                warn!("Failed to query ID3D11Multithread interface from device: {e}");
                false
            }
        }
    }

    /// Prepares for textures that hold a picture of the size
    pub fn set_size(&mut self, width: i32, height: i32) -> Option<()> {
        let (width, height) = (width as f32, height as f32);
        let (source_width, source_height) = (self.source.width as f32, self.source.height as f32);
        let mut scale = (width / source_width).min(height / source_height);
        // A picture larger than the frame is cut off at its edges. The planes of the planar 4:4:4
        // target are stacked in one texture, where it would reach into the next plane instead.
        let is_planar = self.pixels == PixelFormat::Yuv444p16;
        let is_padded = self.source.is_padded && (scale >= 1.0 || !is_planar);
        if is_padded {
            scale = 1.0;
        }
        let (drawn_width, drawn_height) = (source_width * scale, source_height * scale);
        let (left, top) = if is_padded {
            (0.0, 0.0)
        } else {
            ((width - drawn_width) / 2.0, (height - drawn_height) / 2.0)
        };
        let picture = get_viewport(left, top, drawn_width, drawn_height);
        let full = get_viewport(0.0, 0.0, width, height);

        let subsample_offset = create_buffer(
            &self.device,
            &[1.0 / drawn_width, 1.0 / drawn_height, 0.0, 0.0],
        )?;
        unsafe {
            self.context
                .VSSetConstantBuffers(0, Some(&[Some(subsample_offset)]));
        }

        self.targets.clear();
        self.passes.clear();
        match self.pixels {
            PixelFormat::Nv12 | PixelFormat::P010 => {
                let (luma, chroma) = if self.pixels == PixelFormat::Nv12 {
                    (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM)
                } else {
                    (DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM)
                };
                let halve = |viewport: D3D11_VIEWPORT| {
                    get_viewport(
                        viewport.TopLeftX / 2.0,
                        viewport.TopLeftY / 2.0,
                        viewport.Width / 2.0,
                        viewport.Height / 2.0,
                    )
                };
                let is_downscaled = source_width > width || source_height > height;
                let subsampling = if is_downscaled { "type0s" } else { "type0" };
                let luma_shader = "convert_yuv420_planar_y";
                let chroma_shader = format!("convert_yuv420_packed_uv_{subsampling}");
                self.add_pass(
                    luma,
                    Some([0.0; 4]),
                    [luma_shader; 2],
                    vec![picture],
                    vec![full],
                )?;
                self.add_pass(
                    chroma,
                    Some([0.5; 4]),
                    [&chroma_shader; 2],
                    vec![halve(picture)],
                    vec![halve(full)],
                )?;
            }
            PixelFormat::Yuv444p16 => {
                let stack = |viewport: D3D11_VIEWPORT| {
                    let planes = [0.0, 1.0, 2.0];
                    let shift = |plane| D3D11_VIEWPORT {
                        TopLeftY: viewport.TopLeftY + plane * height,
                        ..viewport
                    };
                    planes.map(shift).to_vec()
                };
                self.add_pass(
                    DXGI_FORMAT_R16_UINT,
                    None,
                    ["convert_yuv444_planar"; 2],
                    stack(picture),
                    stack(full),
                )?;
            }
            PixelFormat::Ayuv | PixelFormat::Y410 => {
                let (view_format, pixel_shader) = if self.pixels == PixelFormat::Ayuv {
                    (DXGI_FORMAT_R8G8B8A8_UINT, "convert_yuv444_packed_ayuv")
                } else {
                    (DXGI_FORMAT_R10G10B10A2_UINT, "convert_yuv444_packed_y410")
                };
                self.add_pass(
                    view_format,
                    None,
                    ["convert_yuv444_packed", pixel_shader],
                    vec![picture],
                    vec![full],
                )?;
            }
            PixelFormat::Yuv420p | PixelFormat::Yuv420p10 => {
                error!("The D3D11 converter doesn't make {:?}", self.pixels);
                return None;
            }
        }
        Some(())
    }

    fn add_pass(
        &mut self,
        view_format: DXGI_FORMAT,
        clear_color: Option<[f32; 4]>,
        [vertex_shader, pixel_shader]: [&str; 2],
        viewports: Vec<D3D11_VIEWPORT>,
        full_viewports: Vec<D3D11_VIEWPORT>,
    ) -> Option<()> {
        let has_eight_bits = matches!(self.pixels, PixelFormat::Nv12 | PixelFormat::Ayuv);
        let linear = if self.color.colorspace == Colorspace::Bt2020 && !has_eight_bits {
            "perceptual_quantizer"
        } else {
            "linear"
        };
        let device = &self.device;
        let mut pixel_shaders = vec![
            create_pixel_shader(device, &format!("{pixel_shader}_ps"))?,
            create_pixel_shader(device, &format!("{pixel_shader}_ps_{linear}"))?,
        ];
        if self.rtx_hdr.is_some() {
            for kind in ["sdr_to_pq", "truehdr_peak"] {
                let name = format!("{pixel_shader}_ps_{kind}");
                pixel_shaders.push(create_pixel_shader(device, &name)?);
            }
        }
        let pass = Pass {
            view_format,
            clear_color,
            vertex_shader: create_vertex_shader(device, &format!("{vertex_shader}_vs"))?,
            pixel_shaders,
            viewports,
            full_viewports,
        };
        self.passes.push(pass);
        Some(())
    }

    /// Converts into the texture from now on
    pub fn set_target(&mut self, texture: &ID3D11Texture2D) -> Option<()> {
        if let Some(index) = self
            .targets
            .iter()
            .position(|target| target.texture == *texture)
        {
            self.current = index;
            return Some(());
        }
        let mut views = Vec::new();
        let mut is_cleared = true;
        for pass in &self.passes {
            let description = D3D11_RENDER_TARGET_VIEW_DESC {
                Format: pass.view_format,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut view = None;
            unsafe {
                self.device
                    .CreateRenderTargetView(texture, Some(&description), Some(&mut view))
            }
            .inspect_err(|e| error!("Failed to create render target view: {e}"))
            .ok()?;
            match (&view, pass.clear_color) {
                (Some(view), Some(color)) => unsafe {
                    self.context.ClearRenderTargetView(view, &color);
                },
                _ => is_cleared = false,
            }
            views.push(view);
        }
        self.targets.push(Target {
            texture: texture.clone(),
            views,
            is_cleared,
        });
        self.current = self.targets.len() - 1;
        Some(())
    }

    /// Black without a view, as reading none gives zeros
    fn draw(&self, view: Option<&ID3D11ShaderResourceView>, input: Input) {
        let context = &self.context;
        unsafe {
            context.PSSetShaderResources(0, Some(&[view.cloned()]));
            for (pass, target) in self.passes.iter().zip(&self.targets[self.current].views) {
                let viewports = if view.is_some() {
                    &pass.viewports
                } else {
                    &pass.full_viewports
                };
                context.OMSetRenderTargets(Some(std::slice::from_ref(target)), None);
                context.VSSetShader(&pass.vertex_shader, None);
                context.PSSetShader(&pass.pixel_shaders[input as usize], None);
                context.RSSetViewports(Some(viewports));
                context.Draw(3 * viewports.len() as u32, 0);
            }
        }
    }

    fn unbind(&self) {
        unsafe {
            self.context.OMSetRenderTargets(None, None);
            self.context.PSSetShaderResources(0, Some(&[None]));
        }
    }

    fn open_surface(&mut self, surface: &Arc<Surface>) -> Option<usize> {
        self.opened
            .retain(|opened| opened.surface.strong_count() > 0);
        if let Some(index) = self
            .opened
            .iter()
            .position(|opened| opened.surface.as_ptr() == Arc::as_ptr(surface))
        {
            return Some(index);
        }
        let open = || unsafe {
            let texture: ID3D11Texture2D = self
                .device
                .cast::<ID3D11Device1>()?
                .OpenSharedResource1(borrow(&surface.handle))?;
            let mut view = None;
            self.device
                .CreateShaderResourceView(&texture, None, Some(&mut view))?;
            windows::core::Result::Ok(Opened {
                surface: Arc::downgrade(surface),
                mutex: texture.cast()?,
                view,
            })
        };
        let opened = open()
            .inspect_err(|e| error!("Failed to open shared image texture: {e}"))
            .ok()?;
        self.opened.push(opened);
        Some(self.opened.len() - 1)
    }

    pub fn convert(&mut self, image: &dyn Image) -> Option<Converted> {
        let image: &dyn std::any::Any = image;
        let image = image.downcast_ref::<D3dImage>()?;
        if self.current >= self.targets.len() {
            error!("There is no texture to convert into");
            return None;
        }
        let Some(surface) = image.surface.as_ref().filter(|_| !image.is_blank) else {
            self.draw(None, Input::Srgb);
            self.unbind();
            self.targets[self.current].is_cleared = true;
            return Some(Converted::default());
        };
        let index = self.open_surface(surface)?;
        let mut lock = Some(TextureLock::acquire(&self.opened[index].mutex)?);

        let mut converted = Converted::default();
        if let Some((record, claimed)) = &image.record {
            // The lock keeps the picture, but it can be a newer one than was captured
            let Some((id, counter)) = record.read() else {
                if self
                    .warned_of_record_at
                    .is_none_or(|at| at.elapsed() >= Duration::from_secs(1))
                {
                    self.warned_of_record_at = Some(Instant::now());
                    warn!(
                        "Could not read the WGC frame record for a direct encoder image; skipping the frame"
                    );
                }
                converted.is_repeat = true;
                return Some(converted);
            };
            let current = (record.generation, id);
            if self.last_record == Some(current) {
                converted.is_repeat = true;
                return Some(converted);
            }
            self.last_record = Some(current);
            if id != *claimed {
                converted.captured_at = to_instant(counter);
                converted.processed_at = Some(Instant::now());
            }
        }

        if !self.targets[self.current].is_cleared {
            self.draw(None, Input::Srgb);
        }
        let view = self.opened[index].view.clone()?;
        let plain = if surface.format == DXGI_FORMAT_R16G16B16A16_FLOAT {
            Input::Linear
        } else {
            Input::Srgb
        };
        let (view, input) = self
            .rtx_hdr
            .as_mut()
            .and_then(|rtx_hdr| {
                rtx_hdr.convert(
                    &self.device,
                    &self.context,
                    &self.source,
                    &view,
                    surface.format,
                    &mut lock,
                )
            })
            .unwrap_or((view, plain));
        self.draw(Some(&view), input);
        self.unbind();
        drop(lock);
        self.targets[self.current].is_cleared = true;
        Some(converted)
    }
}
