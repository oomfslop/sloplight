//! Converts images to the textures of an encoder, on a device of its own

use std::sync::{Arc, Weak};

use log::{error, warn};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_RENDER_TARGET_VIEW_DESC,
    D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_VIEWPORT, ID3D11Device, ID3D11Device1,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11PixelShader, ID3D11RenderTargetView,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8G8B8A8_UINT,
    DXGI_FORMAT_R10G10B10A2_UINT, DXGI_FORMAT_R16_UINT, DXGI_FORMAT_R16_UNORM,
    DXGI_FORMAT_R16G16_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIKeyedMutex};
use windows::core::Interface as _;

use super::Source;
use super::d3d::{create_buffer, create_pixel_shader, create_vertex_shader, set_common_state};
use super::image::{D3dImage, Surface, TextureLock};
use super::output::create_device;
use crate::video::backend::{Color, Colorspace, Converted, Image, PixelFormat};
use crate::win::borrow;

/// How the values of an image are encoded, as an index of the shaders for them
#[derive(Clone, Copy)]
enum Input {
    Srgb,
    /// scRGB
    Linear,
}

/// Draws one texture view of the target
struct Pass {
    view_format: DXGI_FORMAT,
    /// None if black has to be drawn
    clear_color: Option<[f32; 4]>,
    vertex_shader: ID3D11VertexShader,
    pixel_shaders: [ID3D11PixelShader; 2],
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

pub struct D3dConverter {
    source: Arc<Source>,
    pixels: PixelFormat,
    color: Color,
    passes: Vec<Pass>,
    /// An encoder has only a few textures
    targets: Vec<Target>,
    current: usize,
    opened: Vec<Opened>,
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
    pub fn open(source: &Arc<Source>, pixels: PixelFormat, color: Color) -> Option<Self> {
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
        Some(Self {
            source: source.clone(),
            pixels,
            color,
            passes: Vec::new(),
            targets: Vec::new(),
            current: 0,
            opened: Vec::new(),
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
        let pass = Pass {
            view_format,
            clear_color,
            vertex_shader: create_vertex_shader(device, &format!("{vertex_shader}_vs"))?,
            pixel_shaders: [
                create_pixel_shader(device, &format!("{pixel_shader}_ps"))?,
                create_pixel_shader(device, &format!("{pixel_shader}_ps_{linear}"))?,
            ],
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
        let lock = TextureLock::acquire(&self.opened[index].mutex)?;
        if !self.targets[self.current].is_cleared {
            self.draw(None, Input::Srgb);
        }
        let input = if surface.format == DXGI_FORMAT_R16G16B16A16_FLOAT {
            Input::Linear
        } else {
            Input::Srgb
        };
        self.draw(self.opened[index].view.as_ref(), input);
        self.unbind();
        drop(lock);
        self.targets[self.current].is_cleared = true;
        Some(Converted::default())
    }
}
