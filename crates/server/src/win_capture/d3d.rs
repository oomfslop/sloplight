//! Shaders and the other state of a D3D11 pipeline

use std::collections::HashMap;
use std::mem::{ManuallyDrop, transmute};
use std::path::Path;
use std::sync::OnceLock;
use std::{ptr, slice};

use log::{error, info, warn};
use windows::Win32::Graphics::Direct3D::Fxc::{
    D3DCOMPILE_DEBUG, D3DCOMPILE_ENABLE_STRICTNESS, D3DCOMPILE_SKIP_OPTIMIZATION,
    D3DCompileFromFile,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob, ID3DInclude,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BLEND, D3D11_BLEND_DESC, D3D11_BLEND_INV_DEST_COLOR,
    D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_INV_SRC_COLOR, D3D11_BLEND_OP_ADD,
    D3D11_BLEND_SRC_ALPHA, D3D11_BLEND_ZERO, D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL,
    D3D11_COMPARISON_NEVER, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FLOAT32_MAX,
    D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC, D3D11_SUBRESOURCE_DATA,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE_ADDRESS_WRAP, D3D11_USAGE_IMMUTABLE,
    ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
    ID3D11VertexShader,
};
use windows::core::{HSTRING, PCSTR, s};

static SHADERS: OnceLock<HashMap<String, Vec<u8>>> = OnceLock::new();

fn compile_shader(path: &Path, is_vertex: bool) -> Option<Vec<u8>> {
    // D3D_COMPILE_STANDARD_FILE_INCLUDE: not an object, so it must never be released
    let standard_include = ManuallyDrop::new(unsafe { transmute::<usize, ID3DInclude>(1) });
    let mut flags = D3DCOMPILE_ENABLE_STRICTNESS;
    if cfg!(debug_assertions) {
        flags |= D3DCOMPILE_DEBUG | D3DCOMPILE_SKIP_OPTIMIZATION;
    }
    let (entry, model): (PCSTR, PCSTR) = if is_vertex {
        (s!("main_vs"), s!("vs_5_0"))
    } else {
        (s!("main_ps"), s!("ps_5_0"))
    };
    let mut code = None;
    let mut messages = None;
    let result = unsafe {
        D3DCompileFromFile(
            &HSTRING::from(path),
            None,
            &*standard_include,
            entry,
            model,
            flags,
            0,
            &mut code,
            Some(&mut messages),
        )
    };
    let to_bytes = |blob: ID3DBlob| unsafe {
        slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()).to_vec()
    };
    if let Some(messages) = messages.map(to_bytes) {
        let text = String::from_utf8_lossy(&messages);
        warn!("{}", text.trim_end_matches('\0'));
    }
    if let Err(e) = result {
        error!("Couldn't compile [{}]: {e}", path.display());
        return None;
    }
    code.map(to_bytes)
}

/// Compiles the shaders of the folder, once
pub fn compile_shaders(folder: &Path) -> bool {
    info!("Compiling shaders...");
    let compile = || {
        let mut shaders = HashMap::new();
        let entries = std::fs::read_dir(folder)
            .inspect_err(|e| error!("Couldn't list the shaders in {}: {e}", folder.display()))
            .ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(name) = name.strip_suffix(".hlsl") else {
                continue;
            };
            let is_vertex = name.ends_with("_vs");
            // PyroWave has its own compute shader
            if is_vertex || name.contains("_ps") {
                shaders.insert(name.to_owned(), compile_shader(&path, is_vertex)?);
            }
        }
        Some(shaders)
    };
    let Some(shaders) = compile() else {
        return false;
    };
    info!("Compiled shaders");
    let _ = SHADERS.set(shaders);
    true
}

fn get_shader(name: &str) -> Option<&'static [u8]> {
    let shader = SHADERS.get().and_then(|shaders| shaders.get(name));
    if shader.is_none() {
        error!("Cannot create the shader {name}: its bytecode is missing");
    }
    shader.map(Vec::as_slice)
}

pub fn create_vertex_shader(device: &ID3D11Device, name: &str) -> Option<ID3D11VertexShader> {
    let mut shader = None;
    unsafe { device.CreateVertexShader(get_shader(name)?, None, Some(&mut shader)) }
        .inspect_err(|e| error!("Failed to create vertex shader {name}: {e}"))
        .ok()?;
    shader
}

pub fn create_pixel_shader(device: &ID3D11Device, name: &str) -> Option<ID3D11PixelShader> {
    let mut shader = None;
    unsafe { device.CreatePixelShader(get_shader(name)?, None, Some(&mut shader)) }
        .inspect_err(|e| error!("Failed to create pixel shader {name}: {e}"))
        .ok()?;
    shader
}

/// An immutable constant buffer. Their sizes are multiples of 16 bytes.
pub fn create_buffer<T: Copy>(device: &ID3D11Device, contents: &T) -> Option<ID3D11Buffer> {
    let description = D3D11_BUFFER_DESC {
        ByteWidth: size_of::<T>() as u32,
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        ..Default::default()
    };
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: ptr::from_ref(contents).cast(),
        ..Default::default()
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&description, Some(&data), Some(&mut buffer)) }
        .inspect_err(|e| error!("Failed to create buffer: {e}"))
        .ok()?;
    buffer
}

#[derive(Clone, Copy, PartialEq)]
pub enum Blend {
    Replace,
    Alpha,
    /// Inverts the target where the source is white
    Invert,
}

pub fn create_blend(device: &ID3D11Device, blend: Blend) -> Option<ID3D11BlendState> {
    let (source, target) = match blend {
        Blend::Replace => (D3D11_BLEND::default(), D3D11_BLEND::default()),
        Blend::Alpha => (D3D11_BLEND_SRC_ALPHA, D3D11_BLEND_INV_SRC_ALPHA),
        Blend::Invert => (D3D11_BLEND_INV_DEST_COLOR, D3D11_BLEND_INV_SRC_COLOR),
    };
    let mut description = D3D11_BLEND_DESC::default();
    description.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
        RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        ..Default::default()
    };
    if blend != Blend::Replace {
        description.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: source,
            DestBlend: target,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ZERO,
            DestBlendAlpha: D3D11_BLEND_ZERO,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            ..description.RenderTarget[0]
        };
    }
    let mut state = None;
    unsafe { device.CreateBlendState(&description, Some(&mut state)) }
        .inspect_err(|e| error!("Failed to create blend state: {e}"))
        .ok()?;
    state
}

/// The state all passes share: no blending, linear sampling, and triangles the vertex shaders
/// make from the vertex's number
pub fn set_common_state(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Option<()> {
    let description = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_WRAP,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        MaxLOD: D3D11_FLOAT32_MAX,
        ..Default::default()
    };
    let mut sampler = None;
    unsafe { device.CreateSamplerState(&description, Some(&mut sampler)) }
        .inspect_err(|e| error!("Failed to create sampler state: {e}"))
        .ok()?;
    let blend = create_blend(device, Blend::Replace)?;
    unsafe {
        context.OMSetBlendState(&blend, None, u32::MAX);
        context.PSSetSamplers(0, Some(&[sampler]));
        context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    }
    Some(())
}
