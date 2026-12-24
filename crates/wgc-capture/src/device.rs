//! The capture device and the texture shared with the server

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use helper_ipc::wgc::{FrameMetadata, MetadataView, SharedFrame};
use log::{error, info, warn};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Foundation::{HANDLE, HMODULE, INVALID_HANDLE_VALUE, LUID};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_9_1,
    D3D_FEATURE_LEVEL_9_2, D3D_FEATURE_LEVEL_9_3, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_FLAG,
    D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIAdapter1,
    IDXGIDevice, IDXGIFactory1, IDXGIKeyedMutex, IDXGIResource1,
};
use windows::Win32::System::Memory::{CreateFileMappingW, PAGE_READWRITE};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
use windows::core::{Interface, PCWSTR, Result};

pub struct Device {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub winrt: IDirect3DDevice,
}

fn find_adapter(luid: LUID) -> Result<Option<IDXGIAdapter1>> {
    if luid == LUID::default() {
        info!("Using default adapter (no LUID specified)");
        return Ok(None);
    }
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }?;
    for index in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        if let Ok(description) = unsafe { adapter.GetDesc1() }
            && description.AdapterLuid == luid
        {
            let name = &description.Description;
            let length = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            info!(
                "Found matching adapter: {}",
                String::from_utf16_lossy(&name[..length])
            );
            return Ok(Some(adapter));
        }
    }
    warn!(
        "Could not find adapter with LUID {:x}:{:x}, using default adapter",
        luid.HighPart, luid.LowPart
    );
    Ok(None)
}

impl Device {
    pub fn create(luid: LUID) -> Result<Self> {
        let adapter = find_adapter(luid)?;
        let kind = if adapter.is_some() {
            D3D_DRIVER_TYPE_UNKNOWN
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                adapter
                    .map(|adapter| adapter.cast::<windows::Win32::Graphics::Dxgi::IDXGIAdapter>())
                    .transpose()?
                    .as_ref(),
                kind,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                Some(&[
                    D3D_FEATURE_LEVEL_11_1,
                    D3D_FEATURE_LEVEL_11_0,
                    D3D_FEATURE_LEVEL_10_1,
                    D3D_FEATURE_LEVEL_10_0,
                    D3D_FEATURE_LEVEL_9_3,
                    D3D_FEATURE_LEVEL_9_2,
                    D3D_FEATURE_LEVEL_9_1,
                ]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }?;
        let (device, context) = (device.unwrap(), context.unwrap());
        let dxgi: IDXGIDevice = device.cast()?;
        match unsafe { dxgi.SetGPUThreadPriority(7) } {
            Ok(()) => info!("GPU thread priority set to 7 for optimal capture performance"),
            Err(e) => warn!(
                "Failed to set GPU thread priority to 7: {e} (may require administrator privileges for optimal performance)"
            ),
        }
        let winrt = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }?.cast()?;
        Ok(Self {
            device,
            context,
            winrt,
        })
    }
}

#[derive(Clone, Copy)]
pub struct Size {
    pub width: u32,
    pub height: u32,
    pub format: DXGI_FORMAT,
}

pub fn create_texture(
    device: &ID3D11Device,
    size: Size,
    misc_flags: u32,
) -> Result<ID3D11Texture2D> {
    let description = D3D11_TEXTURE2D_DESC {
        Width: size.width,
        Height: size.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: size.format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        MiscFlags: misc_flags,
        ..Default::default()
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&description, None, Some(&mut texture)) }?;
    Ok(texture.unwrap())
}

/// The texture the server reads, and how it learns of new frames in it
pub struct Output {
    pub texture: ID3D11Texture2D,
    pub mutex: IDXGIKeyedMutex,
    handle: OwnedHandle,
    ready: OwnedHandle,
    metadata: OwnedHandle,
    view: MetadataView,
    size: Size,
}

fn own(handle: HANDLE) -> OwnedHandle {
    unsafe { OwnedHandle::from_raw_handle(handle.0) }
}

impl Output {
    pub fn create(device: &ID3D11Device, size: Size) -> Result<Self> {
        let flags = D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0;
        let texture = create_texture(device, size, flags as u32)?;
        let handle = own(unsafe {
            texture.cast::<IDXGIResource1>()?.CreateSharedHandle(
                None,
                (DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE).0,
                PCWSTR::null(),
            )
        }?);
        let ready = own(unsafe { CreateEventW(None, false, false, PCWSTR::null()) }?);
        // Zeroed by the system
        let metadata = own(unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                size_of::<FrameMetadata>() as u32,
                PCWSTR::null(),
            )
        }?);
        Ok(Self {
            mutex: texture.cast()?,
            texture,
            handle,
            ready,
            view: MetadataView::map(&metadata, true)?,
            metadata,
            size,
        })
    }

    pub fn get_shared(&self) -> SharedFrame {
        let get_value = |handle: &OwnedHandle| handle.as_raw_handle() as u64;
        SharedFrame {
            texture: get_value(&self.handle),
            event: get_value(&self.ready),
            metadata: get_value(&self.metadata),
            width: self.size.width,
            height: self.size.height,
        }
    }

    /// Copies the frame into the texture and unlocks its keyed mutex, which the caller locked.
    /// The metadata changes under the mutex too, so nobody reads a newer frame with an older ID.
    pub fn publish(
        &self,
        context: &ID3D11DeviceContext,
        frame: &ID3D11Texture2D,
        qpc: u64,
    ) -> bool {
        unsafe { context.CopyResource(&self.texture, frame) };
        self.view.publish(qpc);
        self.unlock()
    }

    pub fn unlock(&self) -> bool {
        match unsafe { self.mutex.ReleaseSync(0) } {
            Ok(()) => true,
            Err(e) => {
                warn!("Failed to release mutex key 0: {e}");
                false
            }
        }
    }

    /// Once the mutex is unlocked, so the server doesn't wait for it
    pub fn signal(&self) {
        if let Err(e) = unsafe { SetEvent(HANDLE(self.ready.as_raw_handle())) } {
            error!("Failed to signal a frame: {e}");
        }
    }
}
