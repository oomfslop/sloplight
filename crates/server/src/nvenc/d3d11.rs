//! Input from a D3D11 texture, through CUDA for formats D3D11 can't pass to NVENC

use std::ffi::c_void;
use std::ptr;

use log::error;
use windows::Win32::Foundation::{GetLastError, HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_AYUV, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_R16_UINT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface as _, Owned};

use super::sdk::{self, Cuda, CudaCopy, RegisterResource};

pub struct Input {
    device: ID3D11Device,
    event: Option<Owned<HANDLE>>,
    /// Refers to the texture
    interop: Option<Interop>,
    texture: Option<ID3D11Texture2D>,
}

impl Input {
    /// # Safety
    /// `device` is a D3D11 device
    pub unsafe fn new(device: *mut c_void) -> Self {
        let device = unsafe { ID3D11Device::from_raw_borrowed(&device) }.expect("null device");
        Self {
            device: device.clone(),
            event: unsafe { CreateEventW(None, false, false, None).map(|event| Owned::new(event)) }
                .inspect_err(|e| error!("NvEnc: couldn't create the completion event: {e}"))
                .ok(),
            interop: None,
            texture: None,
        }
    }

    /// Only CUDA needs one
    pub fn enter(&self) -> Option<()> {
        Some(())
    }

    pub fn get_device(&self) -> (i32, *mut c_void) {
        match &self.interop {
            Some(interop) => (sdk::DEVICE_CUDA, interop.context),
            None => (sdk::DEVICE_DIRECTX, self.device.as_raw()),
        }
    }

    pub fn open_device(&mut self, format: i32) -> Option<(i32, *mut c_void)> {
        if format == sdk::FORMAT_YUV444_10BIT && self.interop.is_none() {
            self.interop = Some(Interop::open(&self.device)?);
        }
        Some(self.get_device())
    }

    pub fn get_event(&self) -> *mut c_void {
        self.event.as_ref().map_or(ptr::null_mut(), |event| event.0)
    }

    pub fn wait_for_event(&self, timeout_ms: u32) -> bool {
        let Some(event) = &self.event else {
            return false;
        };
        let result = unsafe { WaitForSingleObject(**event, timeout_ms) };
        let (outcome, detail) = match result {
            WAIT_OBJECT_0 => return true,
            WAIT_TIMEOUT => ("timed out", format!(", timeout_ms={timeout_ms}")),
            WAIT_FAILED => {
                let error = unsafe { GetLastError() };
                ("failed", format!(", winerr={}", error.0))
            }
            _ => ("returned an unexpected result", String::new()),
        };
        error!(
            "NvEnc: encode completion wait {outcome} (wait_result={}{detail})",
            result.0
        );
        false
    }

    pub fn create_surface(&mut self, resource: &mut RegisterResource) -> Option<()> {
        let (planes, format) = match resource.format {
            sdk::FORMAT_NV12 => (1, DXGI_FORMAT_NV12),
            sdk::FORMAT_P010 => (1, DXGI_FORMAT_P010),
            sdk::FORMAT_AYUV => (1, DXGI_FORMAT_AYUV),
            _ => (3, DXGI_FORMAT_R16_UINT),
        };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: resource.width,
            Height: resource.height * planes,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut self.texture))
        }
        .inspect_err(|e| error!("NvEnc: couldn't create input texture: {e}"))
        .ok()?;
        let texture = self.texture.as_ref()?;
        let Some(interop) = &mut self.interop else {
            resource.kind = sdk::RESOURCE_DIRECTX;
            resource.resource = texture.as_raw();
            return Some(());
        };
        interop.create_surface(texture, resource)
    }

    pub fn synchronize(&mut self) -> bool {
        self.interop.as_mut().is_none_or(Interop::copy_texture)
    }

    /// Null without an encoder
    pub fn get_texture(&self) -> *mut c_void {
        self.texture
            .as_ref()
            .map_or(ptr::null_mut(), |texture| texture.as_raw())
    }
}

/// A CUDA buffer the texture is copied into, both with a plane below another in 16-bit samples
struct Interop {
    cuda: Cuda,
    context: *mut c_void,
    texture: *mut c_void,
    surface: u64,
    pitch: usize,
    width_in_bytes: usize,
    height: usize,
}

fn check(call: &str, result: i32) -> Option<()> {
    if result != 0 {
        error!("NvEnc: {call}() failed: error {result}");
    }
    (result == 0).then_some(())
}

impl Interop {
    fn open(device: &ID3D11Device) -> Option<Self> {
        let cuda = Cuda::load()?;
        let adapter = device
            .cast::<IDXGIDevice>()
            .and_then(|device| unsafe { device.GetAdapter() })
            .inspect_err(|e| error!("NvEnc: couldn't get DXGI adapter for CUDA interop: {e}"))
            .ok()?;
        let mut interop = Self {
            cuda,
            context: ptr::null_mut(),
            texture: ptr::null_mut(),
            surface: 0,
            pitch: 0,
            width_in_bytes: 0,
            height: 0,
        };
        let cuda = &interop.cuda;
        let mut device = 0;
        unsafe {
            check("cuInit", (cuda.init)(0))?;
            check(
                "cuD3D11GetDevice",
                (cuda.get_d3d11_device)(&mut device, adapter.as_raw()),
            )?;
            // CU_CTX_SCHED_BLOCKING_SYNC
            check(
                "cuCtxCreate",
                (cuda.create_context)(&mut interop.context, 4, device),
            )?;
        }
        interop.leave()?;
        Some(interop)
    }

    /// Successful ones must be followed by [`Self::leave`]
    fn enter(&self) -> Option<()> {
        check("cuCtxPushCurrent", unsafe {
            (self.cuda.push_context)(self.context)
        })
    }

    fn leave(&self) -> Option<()> {
        let mut popped = ptr::null_mut();
        check("cuCtxPopCurrent", unsafe {
            (self.cuda.pop_context)(&mut popped)
        })
    }

    fn create_surface(
        &mut self,
        texture: &ID3D11Texture2D,
        resource: &mut RegisterResource,
    ) -> Option<()> {
        self.width_in_bytes = resource.width as usize * 2;
        self.height = resource.height as usize * 3;
        self.enter()?;
        let result = unsafe {
            check(
                "cuGraphicsD3D11RegisterResource",
                (self.cuda.register_d3d11)(&mut self.texture, texture.as_raw(), 0),
            )
            .and_then(|()| {
                check(
                    "cuMemAllocPitch",
                    (self.cuda.allocate_pitched)(
                        &mut self.surface,
                        &mut self.pitch,
                        self.width_in_bytes,
                        self.height,
                        16,
                    ),
                )
            })
        };
        self.leave();
        result?;
        resource.kind = sdk::RESOURCE_CUDA_POINTER;
        resource.pitch = self.pitch as u32;
        resource.resource = self.surface as *mut c_void;
        Some(())
    }

    fn copy_texture(&mut self) -> bool {
        if self.enter().is_none() {
            return false;
        }
        let result = self.copy_in_context();
        self.leave();
        result.is_some()
    }

    fn copy_in_context(&mut self) -> Option<()> {
        let cuda = &self.cuda;
        let mut array = ptr::null_mut();
        unsafe {
            check(
                "cuGraphicsMapResources",
                (cuda.map_graphics)(1, &mut self.texture, ptr::null_mut()),
            )?;
            let copied = check(
                "cuGraphicsSubResourceGetMappedArray",
                (cuda.get_mapped_array)(&mut array, self.texture, 0, 0),
            )
            .and_then(|()| {
                let mut copy = CudaCopy::new();
                copy.source_type = sdk::CUDA_MEMORY_ARRAY;
                copy.source_array = array;
                copy.destination_type = sdk::CUDA_MEMORY_DEVICE;
                copy.destination_device = self.surface;
                copy.destination_pitch = self.pitch;
                copy.width_in_bytes = self.width_in_bytes;
                copy.height = self.height;
                check("cuMemcpy2D", (cuda.copy_2d)(&copy))
            });
            check(
                "cuGraphicsUnmapResources",
                (cuda.unmap_graphics)(1, &mut self.texture, ptr::null_mut()),
            )
            .and(copied)
        }
    }
}

impl Drop for Interop {
    fn drop(&mut self) {
        if self.context.is_null() {
            return;
        }
        let is_entered = self.enter().is_some();
        unsafe {
            if !self.texture.is_null() {
                check(
                    "cuGraphicsUnregisterResource",
                    (self.cuda.unregister_graphics)(self.texture),
                );
            }
            if self.surface != 0 {
                check("cuMemFree", (self.cuda.free)(self.surface));
            }
            if is_entered {
                self.leave();
            }
            check("cuCtxDestroy", (self.cuda.destroy_context)(self.context));
        }
    }
}
