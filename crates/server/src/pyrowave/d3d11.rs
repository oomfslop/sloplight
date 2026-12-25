//! Converts captured images to planes, on a D3D11 device of its own

use std::mem;
use std::os::windows::io::OwnedHandle;
use std::path::{Path, PathBuf};

use log::warn;
use windows::Win32::Foundation::{GENERIC_ALL, S_OK, WAIT_ABANDONED, WAIT_TIMEOUT};
use windows::Win32::Graphics::Direct3D::Fxc::{
    D3DCOMPILE_ENABLE_STRICTNESS, D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompileFromFile,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, D3D_SHADER_MACRO,
    ID3DInclude,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS,
    D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER, D3D11_FENCE_FLAG_SHARED,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FLOAT32_MAX, D3D11_RESOURCE_MISC_SHARED,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11CreateDevice, ID3D11Buffer, ID3D11ComputeShader, ID3D11Device5, ID3D11DeviceContext4,
    ID3D11Fence, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11UnorderedAccessView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R16_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIAdapter, IDXGIDevice,
    IDXGIKeyedMutex, IDXGIResource1,
};
use windows::core::{HSTRING, Interface as _, PCSTR, PCWSTR, s};

use crate::video::backend::PyrowaveParams;
use crate::win::own;

/// How the values of an image become the encoded RGB of the stream
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Transfer {
    None,
    /// From linear to the sRGB curve
    Srgb,
    /// From linear to PQ
    Pq,
    /// From sRGB to PQ, with SDR white at that many nits
    SdrToPq(f32),
    /// From linear to PQ, multiplied by the scale
    ScaledPq(f32),
}

/// An image opened on the device of the converter
#[derive(Clone)]
pub struct Input {
    pub view: ID3D11ShaderResourceView,
    pub mutex: IDXGIKeyedMutex,
}

pub struct Picture {
    pub input: Input,
    /// Before the rotation
    pub width: u32,
    pub height: u32,
    pub transfer: Transfer,
}

/// Processes a private copy of an image: gives another view of it if it's not to be read itself
pub type Transform<'a> = dyn FnMut(
        &ID3D11Device5,
        &ID3D11Texture2D,
        Transfer,
    ) -> (Option<ID3D11ShaderResourceView>, Transfer)
    + 'a;

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq)]
struct ShaderParams {
    size: [u32; 2],
    content_offset: [f32; 2],
    content_scale: [f32; 2],
    is_blank: u32,
    rotation: i32,
}

struct HeldMutex<'a>(&'a IDXGIKeyedMutex);

impl HeldMutex<'_> {
    fn release(self) -> windows::core::Result<()> {
        let result = unsafe { self.0.ReleaseSync(0) };
        mem::forget(self);
        result
    }
}

impl Drop for HeldMutex<'_> {
    fn drop(&mut self) {
        let _ = unsafe { self.0.ReleaseSync(0) };
    }
}

pub struct Converter {
    device: ID3D11Device5,
    context: ID3D11DeviceContext4,
    shader_path: PathBuf,
    shaders: [Option<ID3D11ComputeShader>; 5],
    planes: Vec<(ID3D11Texture2D, Option<ID3D11UnorderedAccessView>)>,
    sampler: Option<ID3D11SamplerState>,
    matrix_buffer: Option<ID3D11Buffer>,
    transfer_buffer: Option<ID3D11Buffer>,
    transfer_value: f32,
    params_buffer: Option<ID3D11Buffer>,
    params: Option<ShaderParams>,
    snapshot: Option<(ID3D11Texture2D, ID3D11ShaderResourceView)>,
    fence: ID3D11Fence,
    /// Signalled once the planes have the last image
    pub fence_value: u64,
    width: u32,
    height: u32,
    is_yuv444: bool,
    /// Quarter turns
    rotation: i32,
    capture_wait_ms: u32,
}

impl Converter {
    pub fn create(
        adapter: &IDXGIAdapter,
        params: &PyrowaveParams,
        rotation: i32,
        shader_path: PathBuf,
    ) -> Result<Self, String> {
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                Default::default(),
                Default::default(),
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;
        let (device, context) = device.zip(context).ok_or("D3D11CreateDevice failed")?;
        let (Ok(device), Ok(context)) = (
            device.cast::<ID3D11Device5>(),
            context.cast::<ID3D11DeviceContext4>(),
        ) else {
            return Err("the conversion device lacks ID3D11Device5/ID3D11DeviceContext4 (Windows 10 1703 or later is required)".into());
        };
        if let Ok(device) = device.cast::<IDXGIDevice>() {
            // Only works elevated
            let _ = unsafe { device.SetGPUThreadPriority(7) };
        }

        let (width, height) = (params.width as u32, params.height as u32);
        let mut planes = Vec::new();
        for plane in 0..3 {
            let divisor = if plane == 0 || params.is_yuv444 { 1 } else { 2 };
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width / divisor,
                Height: height / divisor,
                MipLevels: 1,
                ArraySize: 1,
                Format: if params.color.bit_depth > 8 {
                    DXGI_FORMAT_R16_UNORM
                } else {
                    DXGI_FORMAT_R8_UNORM
                },
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0)
                    as u32,
                ..Default::default()
            };
            let (mut texture, mut view) = (None, None);
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
                .map_err(|e| format!("plane texture creation failed: {e}"))?;
            let texture = texture.ok_or("plane texture creation failed")?;
            unsafe { device.CreateUnorderedAccessView(&texture, None, Some(&mut view)) }
                .map_err(|e| format!("plane UAV creation failed: {e}"))?;
            planes.push((texture, view));
        }

        let fence = unsafe {
            let mut fence: Option<ID3D11Fence> = None;
            device
                .CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence)
                .map_err(|e| format!("shared fence creation failed: {e}"))?;
            fence.ok_or("shared fence creation failed")?
        };

        let [y, u, v] = params.color.get_matrix(true);
        // The last row scales and offsets the results
        let matrix = [y, u, v, [1.0, 0.0, 1.0, 0.0]];
        let transfer_value = 100.0;
        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: D3D11_FLOAT32_MAX,
            ..Default::default()
        };
        let mut sampler = None;
        unsafe { device.CreateSamplerState(&sampler_desc, Some(&mut sampler)) }
            .map_err(|e| format!("sampler creation failed: {e}"))?;

        let mut converter = Self {
            matrix_buffer: Self::create_buffer(&device, &matrix)?,
            transfer_buffer: Self::create_buffer(&device, &[transfer_value, 0.0, 0.0, 0.0])?,
            params_buffer: Self::create_buffer(&device, &ShaderParams::default())?,
            device,
            context,
            shader_path,
            shaders: Default::default(),
            planes,
            sampler,
            transfer_value,
            params: None,
            snapshot: None,
            fence,
            fence_value: 0,
            width,
            height,
            is_yuv444: params.is_yuv444,
            rotation,
            capture_wait_ms: 1000_u32.div_ceil(params.framerate as u32),
        };
        // Else a broken shader would only show with the first image
        converter.get_shader(Transfer::None)?;
        Ok(converter)
    }

    pub fn get_device(&self) -> &ID3D11Device5 {
        &self.device
    }

    fn create_buffer<T>(device: &ID3D11Device5, data: &T) -> Result<Option<ID3D11Buffer>, String> {
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: size_of::<T>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: (&raw const *data).cast(),
            ..Default::default()
        };
        let mut buffer = None;
        unsafe { device.CreateBuffer(&desc, Some(&data), Some(&mut buffer)) }
            .map_err(|e| format!("constant buffer creation failed: {e}"))?;
        Ok(buffer)
    }

    /// NT handles of the planes
    pub fn share_planes(&self) -> Result<Vec<OwnedHandle>, String> {
        let access = DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE;
        self.planes
            .iter()
            .enumerate()
            .map(|(index, (plane, _))| {
                plane
                    .cast::<IDXGIResource1>()
                    .and_then(|resource| unsafe {
                        resource.CreateSharedHandle(None, access.0, PCWSTR::null())
                    })
                    .map(own)
                    .map_err(|e| format!("sharing plane {index} failed: {e}"))
            })
            .collect()
    }

    pub fn share_fence(&self) -> Result<OwnedHandle, String> {
        unsafe {
            self.fence
                .CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null())
        }
        .map(own)
        .map_err(|e| format!("sharing the fence failed: {e}"))
    }

    fn get_shader(&mut self, transfer: Transfer) -> Result<ID3D11ComputeShader, String> {
        let index = match transfer {
            Transfer::None => 0,
            Transfer::Srgb => 1,
            Transfer::Pq => 2,
            Transfer::SdrToPq(_) => 3,
            Transfer::ScaledPq(_) => 4,
        };
        if let Some(shader) = &self.shaders[index] {
            return Ok(shader.clone());
        }
        let code = compile_shader(&self.shader_path, SHADER_DEFINES[index], self.is_yuv444)?;
        let mut shader = None;
        unsafe {
            self.device
                .CreateComputeShader(&code, None, Some(&mut shader))
        }
        .map_err(|e| format!("CreateComputeShader failed: {e}"))?;
        let shader = shader.ok_or("CreateComputeShader failed")?;
        self.shaders[index] = Some(shader.clone());
        Ok(shader)
    }

    /// Letterboxes the picture in the stream, black without one
    fn update_params(&mut self, picture: Option<&Picture>) {
        let mut params = ShaderParams {
            size: [self.width, self.height],
            is_blank: u32::from(picture.is_none()),
            ..Default::default()
        };
        if let Some(picture) = picture {
            let (mut width, mut height) = (picture.width as f32, picture.height as f32);
            if self.rotation & 1 != 0 {
                mem::swap(&mut width, &mut height);
            }
            let size = params.size.map(|extent| extent as f32);
            let scale = (size[0] / width).min(size[1] / height);
            let content = [width * scale, height * scale];
            params.rotation = self.rotation;
            params.content_offset = [0, 1].map(|axis| (size[axis] - content[axis]) * 0.5);
            params.content_scale = content.map(|extent| 1.0 / extent);
        }
        if self.params != Some(params)
            && let Some(buffer) = &self.params_buffer
        {
            unsafe {
                self.context
                    .UpdateSubresource(buffer, 0, None, (&raw const params).cast(), 0, 0);
            }
            self.params = Some(params);
        }
    }

    fn update_transfer(&mut self, transfer: Transfer) {
        let (Transfer::SdrToPq(value) | Transfer::ScaledPq(value)) = transfer else {
            return;
        };
        if value != self.transfer_value
            && let Some(buffer) = &self.transfer_buffer
        {
            let data = [value, 0.0, 0.0, 0.0];
            unsafe {
                self.context
                    .UpdateSubresource(buffer, 0, None, data.as_ptr().cast(), 0, 0);
            }
            self.transfer_value = value;
        }
    }

    fn copy_to_snapshot(
        &mut self,
        view: &ID3D11ShaderResourceView,
    ) -> windows::core::Result<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
        let texture: ID3D11Texture2D = unsafe { view.GetResource() }?.cast()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        desc.Usage = D3D11_USAGE_DEFAULT;
        desc.CPUAccessFlags = 0;
        desc.MiscFlags = 0;
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE.0 as u32;
        let is_reusable = self.snapshot.as_ref().is_some_and(|(snapshot, _)| {
            let mut previous = D3D11_TEXTURE2D_DESC::default();
            unsafe { snapshot.GetDesc(&mut previous) };
            previous == desc
        });
        if !is_reusable {
            self.snapshot = None;
            let (mut snapshot, mut view) = (None, None);
            unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut snapshot))?;
                if let Some(snapshot) = &snapshot {
                    self.device
                        .CreateShaderResourceView(snapshot, None, Some(&mut view))?;
                }
            }
            self.snapshot = snapshot.zip(view);
        }
        let (snapshot, view) = self
            .snapshot
            .clone()
            .ok_or_else(windows::core::Error::empty)?;
        unsafe { self.context.CopyResource(&snapshot, &texture) };
        Ok((snapshot, view))
    }

    /// Black without a picture. False to skip it: the capture kept it for too long.
    pub fn convert(
        &mut self,
        picture: Option<&Picture>,
        transform: Option<&mut Transform>,
    ) -> Result<bool, String> {
        let mut transfer = picture.map_or(Transfer::None, |picture| picture.transfer);
        self.get_shader(transfer)?;
        self.update_params(picture);

        let mut view = picture.map(|picture| picture.input.view.clone());
        let mut held = None;
        if let Some(picture) = picture {
            let mutex = &picture.input.mutex;
            // The binding takes a timeout and an abandoned mutex for success
            let status =
                unsafe { (mutex.vtable().AcquireSync)(mutex.as_raw(), 0, self.capture_wait_ms) };
            if status == S_OK {
                held = Some(HeldMutex(mutex));
            } else if status.0 == WAIT_ABANDONED.0 as i32 {
                return Err(
                    "the capture mutex was abandoned; its texture must be recreated".into(),
                );
            } else {
                if status.0 == WAIT_TIMEOUT.0 as i32 {
                    warn!("PyroWave: timed out acquiring the capture mutex; skipping the frame");
                } else {
                    warn!(
                        "PyroWave: acquiring the capture mutex failed [{:#010X}]; skipping the frame",
                        status.0
                    );
                }
                return Ok(false);
            }

            if let Some(transform) = transform {
                let (snapshot, snapshot_view) = self
                    .copy_to_snapshot(&picture.input.view)
                    .map_err(|e| format!("private RGB snapshot creation failed: {e}"))?;
                // The copy is ordered before the release, so NVIDIA's code never runs while the
                // capture waits for the image
                if let Some(held) = held.take() {
                    held.release()
                        .map_err(|e| format!("releasing the capture mutex failed: {e}"))?;
                }
                let (transformed, new_transfer) = transform(&self.device, &snapshot, transfer);
                view = Some(transformed.unwrap_or(snapshot_view));
                transfer = new_transfer;
            }
        }
        let shader = self.get_shader(transfer)?;
        self.update_transfer(transfer);

        let views = [0, 1, 2].map(|plane| self.planes[plane].1.clone());
        let divisor = if self.is_yuv444 { 1 } else { 2 };
        unsafe {
            let context = &self.context;
            context.CSSetShader(&shader, None);
            context.CSSetConstantBuffers(
                0,
                Some(&[
                    self.matrix_buffer.clone(),
                    self.transfer_buffer.clone(),
                    self.params_buffer.clone(),
                ]),
            );
            context.CSSetShaderResources(0, Some(&[view]));
            context.CSSetSamplers(0, Some(std::slice::from_ref(&self.sampler)));
            context.CSSetUnorderedAccessViews(0, 3, Some(views.as_ptr()), None);
            context.Dispatch(
                (self.width / divisor).div_ceil(8),
                (self.height / divisor).div_ceil(8),
                1,
            );
            context.CSSetShaderResources(0, Some(&[None]));
            context.CSSetUnorderedAccessViews(0, 3, Some([None, None, None].as_ptr()), None);
        }
        drop(held);

        self.fence_value += 1;
        unsafe {
            self.context
                .Signal(&self.fence, self.fence_value)
                .map_err(|e| format!("signalling the conversion fence failed: {e}"))?;
            self.context.Flush();
        }
        Ok(true)
    }
}

const SHADER_DEFINES: [Option<PCSTR>; 5] = [
    None,
    Some(s!("LINEAR")),
    Some(s!("PQ")),
    Some(s!("SDR_TO_PQ")),
    Some(s!("TRUEHDR_PEAK")),
];

fn compile_shader(path: &Path, define: Option<PCSTR>, is_yuv444: bool) -> Result<Vec<u8>, String> {
    let subsample = (!is_yuv444).then_some(s!("SUBSAMPLE_420"));
    let mut macros: Vec<D3D_SHADER_MACRO> = [define, subsample]
        .into_iter()
        .flatten()
        .map(|name| D3D_SHADER_MACRO {
            Name: name,
            Definition: s!("1"),
        })
        .collect();
    macros.push(D3D_SHADER_MACRO {
        Name: PCSTR::null(),
        Definition: PCSTR::null(),
    });
    let (mut code, mut messages) = (None, None);
    // SAFETY: D3D_COMPILE_STANDARD_FILE_INCLUDE is the pointer 1
    let result = unsafe {
        let include = mem::transmute::<usize, ID3DInclude>(1);
        D3DCompileFromFile(
            &HSTRING::from(path),
            Some(macros.as_ptr()),
            &include,
            s!("main_cs"),
            s!("cs_5_0"),
            D3DCOMPILE_ENABLE_STRICTNESS | D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut messages),
        )
    };
    let to_bytes = |blob: &windows::Win32::Graphics::Direct3D::ID3DBlob| unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
            .to_vec()
    };
    result.map_err(|e| {
        let messages = messages.as_ref().map(to_bytes).unwrap_or_default();
        format!(
            "compiling {} failed: {e}: {}",
            path.display(),
            String::from_utf8_lossy(&messages)
        )
    })?;
    Ok(to_bytes(&code.ok_or("compiling a shader gave no code")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiles_every_shader() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(
            "../../server/src_assets/windows/assets/shaders/directx/convert_pyrowave_cs.hlsl",
        );
        for define in SHADER_DEFINES {
            for is_yuv444 in [false, true] {
                compile_shader(&path, define, is_yuv444).unwrap();
            }
        }
    }
}
