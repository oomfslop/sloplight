use std::os::windows::io::OwnedHandle;
use std::sync::Arc;

use helper_ipc::wgc::acquire_mutex;
use log::{error, warn};
use windows::Win32::Foundation::{S_OK, WAIT_ABANDONED};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{DXGI_SHARED_RESOURCE_READ, IDXGIKeyedMutex, IDXGIResource1};
use windows::core::{HRESULT, Interface as _, PCWSTR};

use crate::ipc::FrameRecord;
use crate::video::backend::{Image, Pixels};
use crate::win::own;

/// A texture encoders open on their own devices. Its keyed mutex, with the key 0, orders their
/// reads and the writes of the capture.
pub struct Surface {
    pub texture: ID3D11Texture2D,
    pub mutex: IDXGIKeyedMutex,
    /// None if only another process draws into it
    pub target: Option<ID3D11RenderTargetView>,
    /// To open it with OpenSharedResource1
    pub handle: OwnedHandle,
    pub format: DXGI_FORMAT,
}

impl Surface {
    /// Doesn't use the immediate context, so any thread can call it
    pub fn create(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Option<Self> {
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
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0
                | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0) as u32,
            ..Default::default()
        };
        let create = || unsafe {
            let mut texture = None;
            device.CreateTexture2D(&description, None, Some(&mut texture))?;
            let texture = texture.ok_or_else(windows::core::Error::empty)?;
            let mut target = None;
            device.CreateRenderTargetView(&texture, None, Some(&mut target))?;
            let handle = texture.cast::<IDXGIResource1>()?.CreateSharedHandle(
                None,
                DXGI_SHARED_RESOURCE_READ.0,
                PCWSTR::null(),
            )?;
            windows::core::Result::Ok(Self {
                mutex: texture.cast()?,
                texture,
                target,
                handle: own(handle),
                format,
            })
        };
        create()
            .inspect_err(|e| error!("Failed to create a shared capture texture: {e}"))
            .ok()
    }
}

/// Held until it's dropped
pub struct TextureLock<'a>(&'a IDXGIKeyedMutex);

impl<'a> TextureLock<'a> {
    /// Gives up after a while: during a re-init or once a device is lost the other side may never
    /// let go
    pub fn acquire(mutex: &'a IDXGIKeyedMutex) -> Option<Self> {
        let result = acquire_mutex(mutex, 0, 3000);
        if result == HRESULT(WAIT_ABANDONED.0 as i32) {
            error!("Keyed mutex was abandoned; continuing with lock held");
        } else if result != S_OK {
            error!("Failed to acquire texture mutex [0x{:08x}]", result.0);
            return None;
        }
        Some(Self(mutex))
    }
}

impl Drop for TextureLock<'_> {
    fn drop(&mut self) {
        if let Err(e) = unsafe { self.0.ReleaseSync(0) } {
            warn!("Failed to release texture mutex: {e}");
        }
    }
}

/// An image in video memory
pub struct D3dImage {
    /// Before the rotation of the display
    pub width: u32,
    pub height: u32,
    /// None until the image is first filled. Another one replaces it when the format changes, so
    /// caches are keyed by its `Weak`.
    pub surface: Option<Arc<Surface>>,
    /// Holds neither a desktop nor a pointer
    pub is_blank: bool,
    /// Set if the capture helper draws its frames into the surface, with the ID of the one the
    /// image is for. It can hold a newer one already.
    pub record: Option<(Arc<FrameRecord>, i64)>,
}

impl D3dImage {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            surface: None,
            is_blank: true,
            record: None,
        }
    }

    /// The surface to draw into, with a new one unless it has one of the format. The image isn't
    /// blank after that.
    pub fn prepare(&mut self, device: &ID3D11Device, format: DXGI_FORMAT) -> Option<Arc<Surface>> {
        if self
            .surface
            .as_ref()
            .is_none_or(|surface| surface.format != format || surface.target.is_none())
        {
            self.surface = None;
            self.surface = Some(Arc::new(Surface::create(
                device,
                self.width,
                self.height,
                format,
            )?));
        }
        self.is_blank = false;
        self.record = None;
        self.surface.clone()
    }
}

impl Image for D3dImage {
    fn is_shared_with_devices(&self) -> bool {
        true
    }
}

/// An image in memory
#[derive(Default)]
pub struct MemoryImage {
    pub data: Vec<u8>,
    pub row_pitch: usize,
}

impl MemoryImage {
    /// Makes it black
    pub fn clear(&mut self, width: usize, height: usize) {
        if self.row_pitch == 0 {
            self.row_pitch = width * 4;
        }
        self.data.clear();
        self.data.resize(self.row_pitch * height, 0);
    }
}

impl Image for MemoryImage {
    fn get_pixels(&self) -> Option<Pixels<'_>> {
        Some(Pixels {
            data: &self.data,
            row_pitch: self.row_pitch,
        })
    }
}
