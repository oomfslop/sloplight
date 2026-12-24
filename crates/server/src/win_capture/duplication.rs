//! Desktop duplication, which reports the picture without the mouse pointer

use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};
use windows::Win32::Foundation::{S_OK, WAIT_ABANDONED};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_UNKNOWN,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_DENIED, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIOutput1, IDXGIOutput5,
    IDXGIOutputDuplication, IDXGIResource,
};
use windows::core::{HRESULT, Interface, Result as WinResult};

use super::cursor::{Cursor, Pixel, Shape};
use super::image::{D3dImage, MemoryImage, Surface, TextureLock};
use super::{Backend, Base, Shot, describe_format, sync_thread_desktop, to_instant};
use crate::video::backend::{CaptureEnd, Frame, FrameSink, Image, Memory, Rational};
use crate::video::get_pace;

pub struct Duplication {
    duplication: IDXGIOutputDuplication,
    has_frame: bool,
    warned_of_protection_at: Option<Instant>,
}

impl Duplication {
    /// Sets the refresh rate of the display, too
    pub fn open(base: &mut Base) -> Option<Self> {
        let formats: &[DXGI_FORMAT] = if base.memory == Memory::System {
            &[DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM]
        } else {
            // scRGB is what the compositor uses for displays in HDR or with a wide gamut. It would
            // clamp it to give RGB10A2, so that's not asked for. The others are for displays in SDR.
            &[
                DXGI_FORMAT_R16G16B16A16_FLOAT,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_FORMAT_B8G8R8X8_UNORM,
                DXGI_FORMAT_R8G8B8A8_UNORM,
            ]
        };
        let duplicate: Box<dyn Fn() -> WinResult<IDXGIOutputDuplication>> = match base
            .output
            .cast::<IDXGIOutput5>(
        ) {
            Ok(output) => {
                let device = &base.device;
                Box::new(move || unsafe { output.DuplicateOutput1(device, 0, formats) })
            }
            Err(_) => {
                warn!(
                    "IDXGIOutput5 is not supported by your OS. Capture performance may be reduced."
                );
                let output: IDXGIOutput1 = base
                    .output
                    .cast()
                    .inspect_err(|e| error!("Failed to query IDXGIOutput1: {e}"))
                    .ok()?;
                let device = &base.device;
                Box::new(move || unsafe { output.DuplicateOutput(device) })
            }
        };
        // The first try can fail right after another capture ended. DuplicateOutput() is no
        // fallback for DuplicateOutput1(): during a mode change it could succeed, with less.
        sync_thread_desktop();
        let duplication = duplicate()
            .or_else(|_| {
                sleep(Duration::from_millis(200));
                sync_thread_desktop();
                duplicate()
            })
            .inspect_err(|e| error!("Failed to duplicate the output: {e}"))
            .ok()?;
        drop(duplicate);

        let mode = unsafe { duplication.GetDesc() }.ModeDesc;
        info!("Desktop resolution [{}x{}]", mode.Width, mode.Height);
        info!("Desktop format [{}]", describe_format(mode.Format));
        base.refresh_rate = Rational {
            numerator: mode.RefreshRate.Numerator as i32,
            denominator: mode.RefreshRate.Denominator.max(1) as i32,
        };
        info!(
            "Display refresh rate [{}Hz]",
            f64::from(base.refresh_rate.numerator) / f64::from(base.refresh_rate.denominator)
        );
        let rate = get_pace(&base.config, None);
        info!(
            "Requested frame rate [{}fps]",
            f64::from(rate.numerator) / f64::from(rate.denominator)
        );
        Some(Self {
            duplication,
            has_frame: false,
            warned_of_protection_at: None,
        })
    }

    fn acquire(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<(DXGI_OUTDUPL_FRAME_INFO, Option<IDXGIResource>)>, CaptureEnd> {
        self.release()?;
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // The binding takes any positive code for a success, WAIT_ABANDONED too
        let result = unsafe {
            (Interface::vtable(&self.duplication).AcquireNextFrame)(
                Interface::as_raw(&self.duplication),
                timeout.as_millis() as u32,
                &mut info,
                (&raw mut resource).cast(),
            )
        };
        match result {
            S_OK => {}
            DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            DXGI_ERROR_ACCESS_LOST | DXGI_ERROR_ACCESS_DENIED => return Err(CaptureEnd::Reinit),
            HRESULT(code) if code == WAIT_ABANDONED.0 as i32 => return Err(CaptureEnd::Reinit),
            error => {
                error!("Couldn't acquire next frame: {}", error.message());
                return Err(CaptureEnd::Failed);
            }
        }
        self.has_frame = true;
        // The flag changes back and forth while protected content stays on the screen
        if info.ProtectedContentMaskedOut.as_bool()
            && self
                .warned_of_protection_at
                .is_none_or(|at| at.elapsed() > Duration::from_secs(10))
        {
            warn!(
                "Windows is currently blocking DRM-protected content from capture. You may see black regions where this content would be."
            );
            self.warned_of_protection_at = Some(Instant::now());
        }
        Ok(Some((info, resource)))
    }

    fn release(&mut self) -> Result<(), CaptureEnd> {
        if !std::mem::take(&mut self.has_frame) {
            return Ok(());
        }
        match unsafe { self.duplication.ReleaseFrame() } {
            Ok(()) => Ok(()),
            Err(e) if e.code() == DXGI_ERROR_INVALID_CALL => {
                warn!("Duplication frame already released");
                Ok(())
            }
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => Err(CaptureEnd::Reinit),
            Err(e) => {
                error!("Error while releasing duplication frame: {e}");
                Err(CaptureEnd::Failed)
            }
        }
    }
}

impl Drop for Duplication {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

fn get_texture(
    resource: Option<IDXGIResource>,
) -> Result<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC), CaptureEnd> {
    let texture: ID3D11Texture2D = resource
        .ok_or_else(windows::core::Error::empty)
        .and_then(|resource| resource.cast())
        .map_err(|e| {
            error!("Couldn't query the texture of a frame: {e}");
            CaptureEnd::Failed
        })?;
    let mut description = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut description) };
    Ok((texture, description))
}

/// When the picture or the pointer last changed
fn get_change_time(info: &DXGI_OUTDUPL_FRAME_INFO) -> Option<Instant> {
    match info.LastPresentTime.max(info.LastMouseUpdateTime) {
        0 => None,
        counter => to_instant(counter),
    }
}

pub fn create_texture(
    device: &ID3D11Device,
    (width, height): (u32, u32),
    format: DXGI_FORMAT,
    is_readable: bool,
) -> Option<ID3D11Texture2D> {
    let description = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: if is_readable {
            D3D11_USAGE_STAGING
        } else {
            D3D11_USAGE_DEFAULT
        },
        CPUAccessFlags: if is_readable {
            D3D11_CPU_ACCESS_READ.0 as u32
        } else {
            0
        },
        ..Default::default()
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&description, None, Some(&mut texture)) }
        .inspect_err(|e| error!("Failed to create frame copy texture: {e}"))
        .ok()?;
    texture
}

/// The last picture without the pointer, which can move or appear while the picture stays
enum Last {
    None,
    /// The pointer is being drawn into copies of it
    Texture(ID3D11Texture2D),
    /// Without a visible pointer the image passed on is enough
    Image(Arc<dyn Image>),
}

pub struct VideoMemory {
    duplication: Duplication,
    cursor: Cursor,
    last: Last,
    /// Kept for a while in case the pointer comes back
    spare: Option<(ID3D11Texture2D, Instant)>,
}

impl VideoMemory {
    pub fn open(base: &mut Base, is_stream_hdr: bool) -> Option<Self> {
        let duplication = Duplication::open(base)?;
        Some(Self {
            cursor: Cursor::new(base, is_stream_hdr && base.is_hdr())?,
            duplication,
            last: Last::None,
            spare: None,
        })
    }

    fn take_texture(&mut self, base: &Base) -> Result<ID3D11Texture2D, CaptureEnd> {
        if let Some((texture, _)) = self.spare.take() {
            return Ok(texture);
        }
        create_texture(
            &base.device,
            base.source.get_unrotated_size(),
            base.get_format(),
            false,
        )
        .ok_or(CaptureEnd::Failed)
    }
}

/// Fills a free image with what `draw` does to its surface, which it has locked
pub fn draw_image(
    base: &Base,
    sink: &mut dyn FrameSink,
    format: DXGI_FORMAT,
    draw: impl FnOnce(&Surface),
) -> Result<Arc<dyn Image>, CaptureEnd> {
    let mut image = sink.pull().ok_or(CaptureEnd::Stopped)?;
    let surface = image
        .get_mut::<D3dImage>()
        .and_then(|image| image.prepare(&base.device, format))
        .ok_or(CaptureEnd::Failed)?;
    let lock = TextureLock::acquire(&surface.mutex).ok_or(CaptureEnd::Failed)?;
    draw(&surface);
    drop(lock);
    Ok(image.share())
}

impl Backend for VideoMemory {
    fn take(
        &mut self,
        base: &Base,
        sink: &mut dyn FrameSink,
        timeout: Duration,
    ) -> Result<Option<Shot>, CaptureEnd> {
        let Some((info, resource)) = self.duplication.acquire(timeout)? else {
            return Ok(None);
        };
        let has_picture = info.LastPresentTime != 0;
        if !has_picture && info.LastMouseUpdateTime == 0 && info.PointerShapeBufferSize == 0 {
            return Ok(None);
        }
        let processed_at = Instant::now();
        let captured_at = get_change_time(&info);

        if info.PointerShapeBufferSize > 0 {
            Shape::read(&self.duplication.duplication, info.PointerShapeBufferSize)
                .and_then(|shape| self.cursor.set_shape(&base.device, &shape).ok())
                .ok_or(CaptureEnd::Failed)?;
        }
        if info.LastMouseUpdateTime != 0 {
            self.cursor.set_position(info.PointerPosition);
        }
        let has_cursor = self.cursor.is_visible() && sink.has_cursor();

        let mut picture = None;
        if has_picture {
            let (texture, description) = get_texture(resource)?;
            base.check_texture(&description, base.source.get_unrotated_size())?;
            picture = Some(texture);
        }

        let context = &base.context;
        let format = base.get_format();
        match (picture, &self.last) {
            (Some(picture), Last::Texture(texture)) if has_cursor => unsafe {
                context.CopyResource(texture, &picture);
            },
            (Some(picture), _) if has_cursor => {
                let texture = self.take_texture(base)?;
                unsafe { context.CopyResource(&texture, &picture) };
                self.last = Last::Texture(texture);
            }
            (Some(picture), _) => {
                self.last = Last::None;
                self.last = Last::Image(draw_image(base, sink, format, |surface| {
                    unsafe { context.CopyResource(&surface.texture, &picture) };
                    base.hold_desk_frame(&surface.texture);
                })?);
            }
            (None, Last::Image(image)) if has_cursor => {
                let image: &dyn std::any::Any = &**image;
                let surface = image
                    .downcast_ref::<D3dImage>()
                    .and_then(|image| image.surface.clone())
                    .ok_or(CaptureEnd::Failed)?;
                let texture = self.take_texture(base)?;
                let lock = TextureLock::acquire(&surface.mutex).ok_or(CaptureEnd::Failed)?;
                unsafe { context.CopyResource(&texture, &surface.texture) };
                drop(lock);
                self.last = Last::Texture(texture);
            }
            (None, Last::Texture(texture)) if !has_cursor => {
                let texture = texture.clone();
                self.last = Last::Image(draw_image(base, sink, format, |surface| unsafe {
                    context.CopyResource(&surface.texture, &texture);
                })?);
                self.spare = Some((texture, Instant::now()));
            }
            _ => {}
        }

        let image = match &self.last {
            Last::Image(image) => image.clone(),
            Last::Texture(texture) => draw_image(base, sink, format, |surface| {
                unsafe { context.CopyResource(&surface.texture, texture) };
                if let Some(target) = &surface.target {
                    self.cursor.draw(base, target);
                }
            })?,
            // Only the pointer is known yet
            Last::None => draw_image(base, sink, DXGI_FORMAT_B8G8R8A8_UNORM, |surface| {
                if let Some(target) = &surface.target {
                    unsafe { context.ClearRenderTargetView(target, &[0.0; 4]) };
                    if has_cursor {
                        self.cursor.draw(base, target);
                    }
                }
            })?,
        };
        self.spare
            .take_if(|(_, at)| at.elapsed() > Duration::from_secs(10));

        Ok(Some(Shot {
            frame: Frame {
                image,
                captured_at,
                processed_at: Some(processed_at),
                is_placeholder: matches!(self.last, Last::None),
            },
            paced_at: captured_at,
        }))
    }

    fn release(&mut self) -> Result<(), CaptureEnd> {
        self.duplication.release()
    }
}

/// Copies the staging texture into the image
pub fn read_texture(
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    rows: u32,
    image: &mut MemoryImage,
) -> Option<()> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { context.Map(texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .inspect_err(|e| error!("Failed to map texture: {e}"))
        .ok()?;
    image.row_pitch = mapped.RowPitch as usize;
    let length = image.row_pitch * rows as usize;
    image.data.clear();
    image
        .data
        .extend_from_slice(unsafe { std::slice::from_raw_parts(mapped.pData.cast(), length) });
    unsafe { context.Unmap(texture, 0) };
    Some(())
}

pub struct SystemMemory {
    duplication: Duplication,
    texture: Option<ID3D11Texture2D>,
    shape: Option<Shape>,
    position: (i32, i32),
    is_cursor_visible: bool,
}

impl SystemMemory {
    pub fn open(base: &mut Base) -> Option<Self> {
        Some(Self {
            duplication: Duplication::open(base)?,
            texture: None,
            shape: None,
            position: (0, 0),
            is_cursor_visible: false,
        })
    }
}

/// Draws the part of the pointer that is within the image
fn draw_cursor(shape: &Shape, (left, top): (i32, i32), image: &mut MemoryImage, width: usize) {
    for (index, &pixel) in shape.pixels.iter().enumerate() {
        let x = left + (index % shape.width) as i32;
        let y = top + (index / shape.width) as i32;
        if x < 0 || y < 0 || x as usize >= width {
            continue;
        }
        let start = y as usize * image.row_pitch + x as usize * 4;
        let Some(target) = image.data.get_mut(start..start + 4) else {
            continue;
        };
        match pixel {
            Pixel::Keep => {}
            Pixel::Invert(color) => {
                for (target, source) in target.iter_mut().zip(color.to_le_bytes()) {
                    *target ^= source;
                }
            }
            Pixel::Cover(color) => {
                let source = color.to_le_bytes();
                let alpha = u32::from(source[3]);
                for (target, source) in target.iter_mut().zip(source).take(3) {
                    let mixed =
                        u32::from(source) * alpha + u32::from(*target) * (255 - alpha) + 255 / 2;
                    *target = (mixed / 255) as u8;
                }
            }
        }
    }
}

impl Backend for SystemMemory {
    fn take(
        &mut self,
        base: &Base,
        sink: &mut dyn FrameSink,
        timeout: Duration,
    ) -> Result<Option<Shot>, CaptureEnd> {
        let Some((info, resource)) = self.duplication.acquire(timeout)? else {
            return Ok(None);
        };
        let has_picture = info.AccumulatedFrames != 0 || info.LastPresentTime != 0;
        if !has_picture && info.LastMouseUpdateTime == 0 && info.PointerShapeBufferSize == 0 {
            return Ok(None);
        }
        let processed_at = Instant::now();
        let captured_at = get_change_time(&info);

        if info.PointerShapeBufferSize > 0 {
            self.shape = Some(
                Shape::read(&self.duplication.duplication, info.PointerShapeBufferSize)
                    .ok_or(CaptureEnd::Failed)?,
            );
        }
        if info.LastMouseUpdateTime != 0 {
            let position = info.PointerPosition.Position;
            self.position = (position.x, position.y);
            self.is_cursor_visible = info.PointerPosition.Visible.as_bool();
        }

        let size = (base.source.width, base.source.height);
        if has_picture {
            let (picture, description) = get_texture(resource)?;
            base.check_texture(&description, size)?;
            if self.texture.is_none() {
                self.texture = create_texture(&base.device, size, description.Format, true);
            }
            let texture = self.texture.as_ref().ok_or(CaptureEnd::Failed)?;
            unsafe { base.context.CopyResource(texture, &picture) };
        }

        let is_placeholder = base.get_format() == DXGI_FORMAT_UNKNOWN;
        let mut image = sink.pull().ok_or(CaptureEnd::Stopped)?;
        let pixels = image.get_mut::<MemoryImage>().ok_or(CaptureEnd::Failed)?;
        if is_placeholder {
            debug!("Capture format is still unknown. Encoding a blank image");
            pixels.row_pitch = size.0 as usize * 4;
            pixels.data.clear();
            pixels.data.resize(pixels.row_pitch * size.1 as usize, 0);
        } else {
            let texture = self.texture.as_ref().ok_or(CaptureEnd::Failed)?;
            read_texture(&base.context, texture, size.1, pixels).ok_or(CaptureEnd::Failed)?;
        }
        if let Some(shape) = &self.shape
            && self.is_cursor_visible
            && sink.has_cursor()
        {
            draw_cursor(shape, self.position, pixels, size.0 as usize);
        }

        Ok(Some(Shot {
            frame: Frame {
                image: image.share(),
                captured_at,
                processed_at: Some(processed_at),
                is_placeholder,
            },
            paced_at: captured_at,
        }))
    }

    fn release(&mut self) -> Result<(), CaptureEnd> {
        self.duplication.release()
    }
}
