//! The mouse pointer desktop duplication reports apart from the picture

use std::slice;

use log::{error, warn};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_IMMUTABLE, D3D11_VIEWPORT, ID3D11BlendState, ID3D11Device, ID3D11PixelShader,
    ID3D11RenderTargetView, ID3D11ShaderResourceView, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_ROTATE90,
    DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_OUTDUPL_POINTER_POSITION, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, IDXGIOutputDuplication,
};

use super::Base;
use super::d3d::{self, Blend, create_blend, create_buffer};

const TRANSPARENT: u32 = 0;
const BLACK: u32 = 0xff00_0000;
const WHITE: u32 = 0xffff_ffff;

/// What to do to a pixel of the screen, in BGRA
#[derive(Clone, Copy)]
pub enum Pixel {
    Keep,
    /// Puts the color over it, as opaque as its alpha
    Cover(u32),
    /// Inverts the bits set in the color
    Invert(u32),
}

pub struct Shape {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<Pixel>,
}

impl Shape {
    /// The shape reported with the acquired frame
    pub fn read(duplication: &IDXGIOutputDuplication, length: u32) -> Option<Self> {
        let mut data = vec![0u8; length as usize];
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        let mut required = 0;
        unsafe {
            duplication.GetFramePointerShape(
                length,
                data.as_mut_ptr().cast(),
                &mut required,
                &mut info,
            )
        }
        .inspect_err(|e| error!("Failed to get new pointer shape: {e}"))
        .ok()?;
        Some(Self::parse(&data, &info))
    }

    fn parse(data: &[u8], info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO) -> Self {
        let kind = info.Type as i32;
        let is_monochrome = kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0;
        let width = info.Width as usize;
        let pitch = info.Pitch as usize;
        // The mask to AND with is above the one to XOR with
        let height = info.Height as usize / if is_monochrome { 2 } else { 1 };
        let mut pixels = Vec::with_capacity(width * height);
        let mut has_illegal_alpha = false;
        for y in 0..height {
            for x in 0..width {
                pixels.push(if is_monochrome {
                    let is_set = |row: usize| {
                        data.get(row * pitch + x / 8)
                            .is_some_and(|byte| byte & (0x80 >> (x % 8)) != 0)
                    };
                    match (is_set(y), is_set(y + height)) {
                        (false, false) => Pixel::Cover(BLACK),
                        (false, true) => Pixel::Cover(WHITE),
                        (true, false) => Pixel::Keep,
                        (true, true) => Pixel::Invert(WHITE),
                    }
                } else {
                    let start = y * pitch + x * 4;
                    let color = data.get(start..start + 4).map_or(TRANSPARENT, |bytes| {
                        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
                    });
                    match color >> 24 {
                        _ if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 => Pixel::Cover(color),
                        0xff => Pixel::Invert(color),
                        alpha => {
                            has_illegal_alpha |= alpha != 0;
                            Pixel::Cover(color | BLACK)
                        }
                    }
                });
            }
        }
        if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 && has_illegal_alpha {
            warn!("Illegal alpha values in masked color cursor");
        } else if !is_monochrome && kind != DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 {
            error!("Invalid cursor shape type: {kind}");
            pixels.fill(Pixel::Keep);
        }
        Self {
            width,
            height,
            pixels,
        }
    }
}

fn create_view(
    device: &ID3D11Device,
    shape: &Shape,
    get_color: impl Fn(Pixel) -> u32,
) -> Result<Option<ID3D11ShaderResourceView>, ()> {
    let pixels: Vec<u32> = shape.pixels.iter().copied().map(get_color).collect();
    if pixels.iter().all(|&pixel| pixel == TRANSPARENT) {
        return Ok(None);
    }
    let description = D3D11_TEXTURE2D_DESC {
        Width: shape.width as u32,
        Height: shape.height as u32,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr().cast(),
        SysMemPitch: 4 * shape.width as u32,
        SysMemSlicePitch: 0,
    };
    let create = || unsafe {
        let mut texture = None;
        device.CreateTexture2D(&description, Some(&data), Some(&mut texture))?;
        let mut view = None;
        device.CreateShaderResourceView(
            &texture.ok_or_else(windows::core::Error::empty)?,
            None,
            Some(&mut view),
        )?;
        windows::core::Result::Ok(view)
    };
    create().map_err(|e| error!("Failed to create mouse texture: {e}"))
}

/// Draws the pointer into images in video memory
pub struct Cursor {
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    replace: ID3D11BlendState,
    alpha: ID3D11BlendState,
    invert: ID3D11BlendState,
    cover_view: Option<ID3D11ShaderResourceView>,
    invert_view: Option<ID3D11ShaderResourceView>,
    size: (f32, f32),
    position: DXGI_OUTDUPL_POINTER_POSITION,
}

impl Cursor {
    /// `is_hdr` for a display and a stream in HDR
    pub fn new(base: &Base, is_hdr: bool) -> Option<Self> {
        let (device, context) = (&base.device, &base.context);
        d3d::set_common_state(device, context)?;
        // The rotation counts clockwise quarter turns, from 1 for none
        let quarters = (base.source.rotation.0 - 1).max(0);
        let rotation = create_buffer(device, &[quarters, 0, 0, 0])?;
        unsafe { context.VSSetConstantBuffers(2, Some(&[Some(rotation)])) };
        let pixel_shader = if is_hdr {
            // Use a 300 nit target for the mouse cursor. We should really get
            // the user's SDR white level in nits, but there is no API that
            // provides that information to Win32 apps.
            let white = create_buffer(device, &[300.0f32 / 80.0, 0.0, 0.0, 0.0])?;
            unsafe { context.PSSetConstantBuffers(1, Some(&[Some(white)])) };
            "cursor_ps_normalize_white"
        } else {
            "cursor_ps"
        };
        Some(Self {
            vertex_shader: d3d::create_vertex_shader(device, "cursor_vs")?,
            pixel_shader: d3d::create_pixel_shader(device, pixel_shader)?,
            replace: create_blend(device, Blend::Replace)?,
            alpha: create_blend(device, Blend::Alpha)?,
            invert: create_blend(device, Blend::Invert)?,
            cover_view: None,
            invert_view: None,
            size: (0.0, 0.0),
            position: DXGI_OUTDUPL_POINTER_POSITION::default(),
        })
    }

    pub fn is_visible(&self) -> bool {
        self.position.Visible.as_bool()
    }

    pub fn set_position(&mut self, position: DXGI_OUTDUPL_POINTER_POSITION) {
        self.position = position;
    }

    pub fn set_shape(&mut self, device: &ID3D11Device, shape: &Shape) -> Result<(), ()> {
        self.cover_view = create_view(device, shape, |pixel| match pixel {
            Pixel::Cover(color) => color,
            _ => TRANSPARENT,
        })?;
        self.invert_view = create_view(device, shape, |pixel| match pixel {
            Pixel::Invert(color) => color,
            _ => TRANSPARENT,
        })?;
        self.size = (shape.width as f32, shape.height as f32);
        Ok(())
    }

    pub fn draw(&self, base: &Base, target: &ID3D11RenderTargetView) {
        let position = self.position.Position;
        let viewport = get_viewport(
            (position.x as f32, position.y as f32),
            self.size,
            (base.source.width as f32, base.source.height as f32),
            base.source.rotation,
        );
        let context = &base.context;
        unsafe {
            context.VSSetShader(&self.vertex_shader, None);
            context.PSSetShader(&self.pixel_shader, None);
            context.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            context.RSSetViewports(Some(&[viewport]));
            // The inverting pass leaves the alpha channel alone
            for (view, blend, mask) in [
                (&self.cover_view, &self.alpha, 0xffff_ffff),
                (&self.invert_view, &self.invert, 0x00ff_ffff),
            ] {
                if view.is_some() {
                    context.OMSetBlendState(blend, None, mask);
                    context.PSSetShaderResources(0, Some(slice::from_ref(view)));
                    context.Draw(3, 0);
                }
            }
            context.OMSetBlendState(&self.replace, None, u32::MAX);
            context.OMSetRenderTargets(Some(&[None]), None);
            context.RSSetViewports(None);
            context.PSSetShaderResources(0, Some(&[None]));
        }
    }
}

/// Where the pointer is in the picture before the display's rotation
fn get_viewport(
    (x, y): (f32, f32),
    (width, height): (f32, f32),
    (display_width, display_height): (f32, f32),
    rotation: DXGI_MODE_ROTATION,
) -> D3D11_VIEWPORT {
    let (left, top, width, height) = match rotation {
        DXGI_MODE_ROTATION_ROTATE90 => (y, display_width - width - x, height, width),
        DXGI_MODE_ROTATION_ROTATE180 => (
            display_width - width - x,
            display_height - height - y,
            width,
            height,
        ),
        DXGI_MODE_ROTATION_ROTATE270 => (display_height - height - y, x, height, width),
        _ => (x, y, width, height),
    };
    D3D11_VIEWPORT {
        TopLeftX: left,
        TopLeftY: top,
        Width: width,
        Height: height,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    }
}
