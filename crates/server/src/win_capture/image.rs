use std::os::windows::io::OwnedHandle;
use std::sync::Arc;

use log::error;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{DXGI_SHARED_RESOURCE_READ, IDXGIKeyedMutex, IDXGIResource1};
use windows::core::{Interface as _, PCWSTR};

use crate::video::backend::Image;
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

// D3D11 resources are free-threaded
unsafe impl Send for Surface {}
unsafe impl Sync for Surface {}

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
}

impl Image for D3dImage {
    fn is_shared_with_devices(&self) -> bool {
        true
    }
}
