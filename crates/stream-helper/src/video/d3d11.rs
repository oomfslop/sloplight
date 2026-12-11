use std::ffi::{c_int, c_void};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};

use ffmpeg_sys_next::*;
use moonlight_common::*;
use sdl3_sys::everything::*;
use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
// The FFmpeg bindings have these too
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoDevice};
use windows::Win32::Graphics::Dwm::DwmEnableMMCSS;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{BOOL, Error, GUID, Interface, PCWSTR, Result, s};

use super::color::*;
use super::*;
use crate::overlay::{self, OverlayType};
use crate::session::get_sdl_error;

// Standard DXVA GUIDs for the HEVC RExt profiles, which SDKs before Windows 11 24H2 lack
const DECODER_PROFILE_HEVC_VLD_MAIN_444: GUID = GUID::from_u128(0x4008018f_f537_4b36_98cf_61af8a2c1a33);
const DECODER_PROFILE_HEVC_VLD_MAIN10_444: GUID = GUID::from_u128(0x0dabeffa_4458_4602_bc03_0795659d617c);

const VENDOR_AMD: u32 = 0x1002;
const VENDOR_NVIDIA: u32 = 0x10de;
const VENDOR_NVIDIA_WOA: u32 = u32::from_be_bytes(*b"ADVN");
const VENDOR_INTEL: u32 = 0x8086;

/// Where the frames to render come from
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FrameSource {
    /// Decoded into textures of our device
    D3d11va,
    /// Decoded by a D3D9 device and read back
    Dxva2,
    Software,
}

impl FrameSource {
    pub fn get_renderer_type(self) -> RendererType {
        match self {
            FrameSource::D3d11va => RendererType::D3d11va,
            FrameSource::Dxva2 => RendererType::Dxva2,
            FrameSource::Software => RendererType::D3d11,
        }
    }
}

#[repr(C)]
struct Vertex {
    position: [f32; 2],
    tex_coord: [f32; 2],
}

#[repr(C)]
struct CscConstants {
    // Column-major, each column padded to 16 bytes
    matrix: [[f32; 4]; 3],
    offsets: [f32; 3],
    padding: f32,
    chroma_offset: [f32; 2],
    // Max UV coordinates to avoid sampling alignment padding
    chroma_uv_max: [f32; 2],
}

/// Protects the decoding device's context, which FFmpeg uses from the decoder thread
struct ContextLock(*mut SDL_Mutex);

impl ContextLock {
    fn lock(&self) -> ContextLockGuard<'_> {
        unsafe { SDL_LockMutex(self.0) };
        ContextLockGuard(self)
    }
}

impl Drop for ContextLock {
    fn drop(&mut self) {
        unsafe { SDL_DestroyMutex(self.0) };
    }
}

struct ContextLockGuard<'a>(&'a ContextLock);

impl Drop for ContextLockGuard<'_> {
    fn drop(&mut self) {
        unsafe { SDL_UnlockMutex(self.0.0) };
    }
}

unsafe extern "C" fn lock_context(mutex: *mut c_void) {
    unsafe { SDL_LockMutex(mutex.cast()) };
}

unsafe extern "C" fn unlock_context(mutex: *mut c_void) {
    unsafe { SDL_UnlockMutex(mutex.cast()) };
}

struct SharedFence {
    decode: ID3D11Fence,
    render: ID3D11Fence,
    value: u64,
}

/// A device of its own for decoding, whose textures the rendering device opens
struct DecodeDevice {
    device: ID3D11Device5,
    context: ID3D11DeviceContext4,
    decode_to_render: SharedFence,
    render_to_decode: SharedFence,
}

struct Device {
    render_device: ID3D11Device5,
    render_context: ID3D11DeviceContext4,
    /// None if the rendering device decodes too
    decode: Option<DecodeDevice>,
    binds_decoder_textures: bool,
}

type TextureViews = [Option<ID3D11ShaderResourceView>; 2];

struct VideoTextures {
    width: c_int,
    height: c_int,
    /// FFmpeg's texture array, opened on the rendering device
    decoder_textures: Option<ID3D11Texture2D>,
    /// What frames are copied or uploaded to; none if the decoder's textures are bound
    planes: Vec<ID3D11Texture2D>,
    /// For each texture of the decoder's array if they are bound, otherwise one for `planes`
    views: Vec<TextureViews>,
}

struct OverlayTexture {
    view: ID3D11ShaderResourceView,
    width: i32,
    height: i32,
    vertices: Option<ID3D11Buffer>,
}

struct SwapChain {
    chain: IDXGISwapChain4,
    target: Option<ID3D11RenderTargetView>,
    width: i32,
    height: i32,
    color_trc: Option<AVColorTransferCharacteristic>,
    allows_tearing: bool,
}

struct RenderState {
    device: Device,
    /// None in test decoders
    swap_chain: Option<SwapChain>,
    video: Option<VideoTextures>,
    format: FrameFormat,
    video_vertices: Option<ID3D11Buffer>,
    csc_constants: Option<ID3D11Buffer>,
    converter: *mut SwsContext,
}

struct Pipeline {
    video_shader: ID3D11PixelShader,
    overlay_shader: ID3D11PixelShader,
    video_blend: ID3D11BlendState,
    overlay_blend: ID3D11BlendState,
}

pub struct D3d11Renderer {
    source: FrameSource,
    video_format: i32,
    window: *mut SDL_Window,
    factory: IDXGIFactory5,
    /// The adapter of the window's display
    display_adapter: c_int,
    render_device: ID3D11Device5,
    pipeline: Pipeline,
    hw_context: *mut AVBufferRef,
    context_lock: ContextLock,
    state: Mutex<RenderState>,
    /// Indexed by `OverlayType`
    overlays: Mutex<[Option<OverlayTexture>; 3]>,
}

// SAFETY: D3D11 devices are free-threaded, their immediate contexts and the swap chain
// are only used under the state and context locks
unsafe impl Send for D3d11Renderer {}
unsafe impl Sync for D3d11Renderer {}

fn get_display_adapter(display: SDL_DisplayID) -> Option<c_int> {
    let (mut adapter, mut output) = (0, 0);
    if !unsafe { SDL_GetDXGIOutputInfo(display, &mut adapter, &mut output) } {
        error!("SDL_GetDXGIOutputInfo() failed: {}", get_sdl_error());
        return None;
    }
    Some(adapter)
}

fn create_device(adapter: &IDXGIAdapter1, flags: D3D11_CREATE_DEVICE_FLAG) -> Result<(ID3D11Device5, ID3D11DeviceContext4, D3D_FEATURE_LEVEL)> {
    let (mut device, mut context, mut feature_level) = (None, None, D3D_FEATURE_LEVEL::default());
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            flags,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut feature_level),
            Some(&mut context),
        )?
    };
    let (device, context): (ID3D11Device, ID3D11DeviceContext) = (device.unwrap(), context.unwrap());
    Ok((device.cast()?, context.cast()?, feature_level))
}

fn create_shared_fence(decode_device: &ID3D11Device5, render_device: &ID3D11Device5, flags: D3D11_FENCE_FLAG) -> Result<SharedFence> {
    unsafe {
        let mut decode: Option<ID3D11Fence> = None;
        decode_device.CreateFence(0, flags, &mut decode)?;
        let decode = decode.unwrap();
        let handle = decode.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null())?;
        let mut render: Option<ID3D11Fence> = None;
        let opened = render_device.OpenSharedFence(handle, &mut render);
        let _ = CloseHandle(handle);
        opened?;
        Ok(SharedFence { decode, render: render.unwrap(), value: 1 })
    }
}

fn create_decode_device(
    adapter: &IDXGIAdapter1,
    flags: D3D11_CREATE_DEVICE_FLAG,
    render_device: &ID3D11Device5,
    fence_flags: D3D11_FENCE_FLAG,
) -> Result<DecodeDevice> {
    let (device, context, _) = create_device(adapter, flags)?;
    Ok(DecodeDevice {
        decode_to_render: create_shared_fence(&device, render_device, fence_flags)?,
        render_to_decode: create_shared_fence(&device, render_device, fence_flags)?,
        device,
        context,
    })
}

/// None if the GPU has neither kind of fence
fn get_shared_fence_flags(adapter: &IDXGIAdapter1) -> Option<D3D11_FENCE_FLAG> {
    let flags = unsafe { adapter.cast::<IDXGIAdapter4>().and_then(|a| a.GetDesc3()) }.ok()?.Flags;
    if flags.contains(DXGI_ADAPTER_FLAG3_SUPPORT_MONITORED_FENCES) {
        // Monitored fences must be used when they are supported
        Some(D3D11_FENCE_FLAG_SHARED)
    } else if flags.contains(DXGI_ADAPTER_FLAG3_SUPPORT_NON_MONITORED_FENCES) {
        // Non-monitored fences must only be used when monitored fences are unsupported
        Some(D3D11_FENCE_FLAG_SHARED | D3D11_FENCE_FLAG_NON_MONITORED)
    } else {
        None
    }
}

fn query_feature<T: Default>(device: &ID3D11Device5, feature: D3D11_FEATURE) -> T {
    let mut data = T::default();
    match unsafe { device.CheckFeatureSupport(feature, (&raw mut data).cast(), size_of::<T>() as u32) } {
        Ok(()) => data,
        Err(_) => T::default(),
    }
}

fn is_separate_decode_device_useful(device: &ID3D11Device5, vendor: u32, driver_major: u16) -> bool {
    // Check if cross-device sharing works for YUV textures
    let options: D3D11_FEATURE_DATA_D3D11_OPTIONS = query_feature(device, D3D11_FEATURE_D3D11_OPTIONS);
    if !options.ExtendedResourceSharing.as_bool() {
        return false;
    }
    // This texture array sharing codepath is quite prone to driver bugs.
    //
    // Broken GPU vendors/cards/drivers include:
    // - Moore Threads (texture is all zero/green)
    // - Qualcomm (decoding is unstable/slow on QC710)
    // - AMD prior to Vega (Polaris cards display corrupt output - see #2003,
    //                      HD 5570 drivers deadlock with shared texture arrays)
    // - Nvidia drivers prior to ~471.11 (Earlier drivers display all zero/green,
    //                                    We approximate by requiring WDDM 3.0+)
    //
    // Due to all these issues, we will only use this path for Intel/AMD and NVIDIA where we know it
    // provides tangible benefits (performance for the former and VRR support for the latter).
    match vendor {
        VENDOR_INTEL | VENDOR_NVIDIA_WOA => true,
        VENDOR_NVIDIA => driver_major >= 30,
        VENDOR_AMD => {
            // Use minimum precision support to differentiate Vega and later from Polaris and earlier
            let precision: D3D11_FEATURE_DATA_SHADER_MIN_PRECISION_SUPPORT =
                query_feature(device, D3D11_FEATURE_SHADER_MIN_PRECISION_SUPPORT);
            precision.PixelShaderMinPrecision & D3D11_SHADER_MIN_PRECISION_16_BIT.0 as u32 != 0
        }
        _ => false,
    }
}

/// Whether the GPU claims hardware decoding that is really done in part by shaders, and performs badly
fn is_format_hybrid_decoded(video_format: i32, vendor: u32, device: u32) -> bool {
    let is_hevc = video_format & VIDEO_FORMAT_MASK_H265 != 0;
    match vendor {
        // Intel seems to encode the series in the high byte of the device ID
        VENDOR_INTEL => match device & 0xff00 {
            // Haswell, Broadwell, Cherry Trail and Braswell
            0x0400 | 0x0a00 | 0x0d00 | 0x1600 | 0x2200 => is_hevc,
            // Skylake
            0x1900 => video_format == VIDEO_FORMAT_H265_MAIN10,
            _ => false,
        },
        // Feature Set E and Kepler GPUs
        // https://en.wikipedia.org/wiki/Nvidia_PureVideo
        // https://bluesky23.yukishigure.com/en/dxvac/deviceInfo/decoder.html
        VENDOR_NVIDIA => {
            is_hevc
                && matches!(
                    device,
                    0x1180..=0x11bf // GK104
                        | 0x11c0..=0x11ff // GK106
                        | 0x0fc0..=0x0fff // GK107
                        | 0x1000..=0x103f // GK110/GK110B
                        | 0x1280..=0x12bf // GK208
                        | 0x1340..=0x137f // GM108
                        | 0x1380..=0x13bf // GM107
                        | 0x13c0..=0x13ff | 0x1617..=0x161a | 0x1667 // GM204
                        | 0x17c0..=0x17ff // GM200
                )
        }
        _ => false,
    }
}

fn is_decoding_supported(device: &ID3D11Device5, desc: &DXGI_ADAPTER_DESC1, video_format: i32) -> bool {
    let (profile, format) = match video_format {
        VIDEO_FORMAT_H264 => (D3D11_DECODER_PROFILE_H264_VLD_NOFGT, DXGI_FORMAT_NV12),
        VIDEO_FORMAT_H265 => (D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, DXGI_FORMAT_NV12),
        VIDEO_FORMAT_H265_MAIN10 => (D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10, DXGI_FORMAT_P010),
        VIDEO_FORMAT_H265_REXT8_444 => (DECODER_PROFILE_HEVC_VLD_MAIN_444, DXGI_FORMAT_AYUV),
        VIDEO_FORMAT_H265_REXT10_444 => (DECODER_PROFILE_HEVC_VLD_MAIN10_444, DXGI_FORMAT_Y410),
        VIDEO_FORMAT_AV1_MAIN8 => (D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0, DXGI_FORMAT_NV12),
        VIDEO_FORMAT_AV1_MAIN10 => (D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0, DXGI_FORMAT_P010),
        VIDEO_FORMAT_AV1_HIGH8_444 => (D3D11_DECODER_PROFILE_AV1_VLD_PROFILE1, DXGI_FORMAT_AYUV),
        VIDEO_FORMAT_AV1_HIGH10_444 => (D3D11_DECODER_PROFILE_AV1_VLD_PROFILE1, DXGI_FORMAT_Y410),
        // H.264 4:4:4 is unsupported by DXVA
        _ => return false,
    };
    let supported = device.cast::<ID3D11VideoDevice>().and_then(|d| unsafe { d.CheckVideoDecoderFormat(&profile, format) });
    if !supported.is_ok_and(|s| s.as_bool()) {
        error!("GPU doesn't support decoding video format 0x{video_format:x}");
        return false;
    }
    if is_format_hybrid_decoded(video_format, desc.VendorId, desc.DeviceId) {
        info!("GPU decoding for format {video_format:x} is blocked due to hardware limitations");
        return false;
    }
    true
}

#[derive(Default)]
struct DeviceSearch {
    /// Non-software devices with feature level 11.0 or later (Fermi, Terascale 2, or Ivy Bridge and later)
    with_feature_level_11: u32,
    with_codec_support: u32,
}

impl DeviceSearch {
    /// Ok(None) if the adapter can't be used, an error if there is no such adapter
    fn create_device_by_adapter_index(
        &mut self,
        factory: &IDXGIFactory5,
        index: u32,
        source: FrameSource,
        video_format: i32,
    ) -> Result<Option<Device>> {
        let adapter = unsafe { factory.EnumAdapters1(index) }?;
        let device = self.try_create_device(&adapter, index, source, video_format);
        Ok(device.inspect_err(|e| error!("Creating a D3D11 device on GPU {index} failed: {e}")).ok().flatten())
    }

    fn try_create_device(&mut self, adapter: &IDXGIAdapter1, index: u32, source: FrameSource, video_format: i32) -> Result<Option<Device>> {
        let desc = unsafe { adapter.GetDesc1() }?;
        let decodes = source == FrameSource::D3d11va;
        if decodes && DXGI_ADAPTER_FLAG(desc.Flags as i32).contains(DXGI_ADAPTER_FLAG_SOFTWARE) {
            // Skip the WARP device. We know it will fail.
            return Ok(None);
        }
        let name = String::from_utf16_lossy(&desc.Description);
        let driver = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }.unwrap_or(0) as u64;
        let driver: [u16; 4] = std::array::from_fn(|i| (driver >> (48 - i * 16)) as u16);
        info!(
            "Detected GPU {index}: {} ({:x}:{:x}) (driver: {}.{}.{}.{})",
            name.trim_end_matches('\0'),
            desc.VendorId,
            desc.DeviceId,
            driver[0],
            driver[1],
            driver[2],
            driver[3]
        );

        let mut flags = if decodes { D3D11_CREATE_DEVICE_VIDEO_SUPPORT } else { D3D11_CREATE_DEVICE_FLAG(0) };
        if get_env_override("D3D11VA_DEBUG_LAYER").is_some_and(|v| v != 0) {
            warn!("Using the D3D11 debug layer, which the 'Graphics Tools' optional feature installs");
            flags |= D3D11_CREATE_DEVICE_DEBUG;
        }
        let (render_device, render_context, feature_level) = create_device(adapter, flags)?;
        if !decodes {
            return Ok(Some(Device { render_device, render_context, decode: None, binds_decoder_textures: false }));
        }
        if desc.VendorId == VENDOR_INTEL && feature_level == D3D_FEATURE_LEVEL_11_0 && get_env_override("D3D11VA_ENABLED").unwrap_or(0) == 0 {
            warn!("Avoiding D3D11VA on old pre-FL11.1 Intel GPU. Set D3D11VA_ENABLED=1 to override.");
            return Ok(None);
        }
        self.with_feature_level_11 += 1;

        let is_separate = match get_env_override("D3D11VA_FORCE_SEPARATE_DEVICES") {
            Some(value) => {
                warn!("Using D3D11VA_FORCE_SEPARATE_DEVICES to override default logic");
                value != 0
            }
            None => is_separate_decode_device_useful(&render_device, desc.VendorId, driver[0]),
        };
        // We don't support cross-device sharing without fences
        let decode = get_shared_fence_flags(adapter).filter(|_| is_separate).and_then(|fence_flags| {
            create_decode_device(adapter, flags, &render_device, fence_flags)
                .inspect_err(|e| error!("Creating a separate decoding device failed: {e}"))
                .ok()
        });
        let binds_decoder_textures = match get_env_override("D3D11VA_FORCE_BIND") {
            Some(value) => {
                warn!("Using D3D11VA_FORCE_BIND to override default bind/copy logic");
                value != 0
            }
            // Skip copying to our own internal texture on Intel GPUs due to
            // significant performance impact of the extra copy. See:
            // https://github.com/moonlight-stream/moonlight-qt/issues/1304
            //
            // Also bind SRVs when using separate decoding and rendering
            // devices as this improves render times by about 2x on
            // a Ryzen 3300U system.
            None => desc.VendorId == VENDOR_INTEL || decode.is_some(),
        };
        info!("Decoder texture access: {}", if binds_decoder_textures { "bind" } else { "copy" });
        info!("Using {} device for decoding and rendering", if decode.is_some() { "separate" } else { "shared" });

        if !is_decoding_supported(&render_device, &desc, video_format) {
            return Ok(None);
        }
        self.with_codec_support += 1;
        Ok(Some(Device { render_device, render_context, decode, binds_decoder_textures }))
    }

    fn find_device(&mut self, factory: &IDXGIFactory5, first: u32, source: FrameSource, video_format: i32) -> Option<Device> {
        // First try the adapter corresponding to the display where our window resides.
        // This will let us avoid a copy if the display GPU has the required decoder.
        if let Ok(Some(device)) = self.create_device_by_adapter_index(factory, first, source, video_format) {
            return Some(device);
        }
        // If that didn't work, we'll try all GPUs in order until we find one
        // or run out of GPUs (DXGI_ERROR_NOT_FOUND from EnumAdapters1())
        for index in (0..).filter(|&i| i != first) {
            match self.create_device_by_adapter_index(factory, index, source, video_format) {
                Ok(Some(device)) => return Some(device),
                Ok(None) => {}
                Err(_) => return None,
            }
        }
        None
    }
}

fn create_immutable_buffer<T>(device: &ID3D11Device5, data: &[T], bind: D3D11_BIND_FLAG) -> Result<ID3D11Buffer> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: size_of_val(data) as u32,
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: bind.0 as u32,
        ..Default::default()
    };
    let init = D3D11_SUBRESOURCE_DATA { pSysMem: data.as_ptr().cast(), ..Default::default() };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, Some(&init), Some(&mut buffer)) }?;
    Ok(buffer.unwrap())
}

/// `rect` is in pixels, from the bottom left
fn create_quad(device: &ID3D11Device5, rect: SDL_Rect, window: (i32, i32), u_max: f32, v_max: f32) -> Result<ID3D11Buffer> {
    let [half_width, half_height] = [window.0, window.1].map(|size| size as f32 / 2.0);
    let (left, bottom) = (rect.x as f32 / half_width - 1.0, rect.y as f32 / half_height - 1.0);
    let (right, top) = (left + rect.w as f32 / half_width, bottom + rect.h as f32 / half_height);
    let vertices = [
        Vertex { position: [left, bottom], tex_coord: [0.0, v_max] },
        Vertex { position: [left, top], tex_coord: [0.0, 0.0] },
        Vertex { position: [right, bottom], tex_coord: [u_max, v_max] },
        Vertex { position: [right, top], tex_coord: [u_max, 0.0] },
    ];
    create_immutable_buffer(device, &vertices, D3D11_BIND_VERTEX_BUFFER)
}

fn create_texture(
    device: &ID3D11Device5,
    (width, height): (u32, u32),
    format: DXGI_FORMAT,
    usage: D3D11_USAGE,
    init: Option<&D3D11_SUBRESOURCE_DATA>,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: usage,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: if usage == D3D11_USAGE_DYNAMIC { D3D11_CPU_ACCESS_WRITE.0 as u32 } else { 0 },
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, init.map(|i| i as *const _), Some(&mut texture)) }?;
    Ok(texture.unwrap())
}

fn create_view(device: &ID3D11Device5, texture: &ID3D11Texture2D, desc: Option<&D3D11_SHADER_RESOURCE_VIEW_DESC>) -> Result<ID3D11ShaderResourceView> {
    let mut view = None;
    unsafe { device.CreateShaderResourceView(texture, desc.map(|d| d as *const _), Some(&mut view)) }?;
    Ok(view.unwrap())
}

/// The formats of the luminance and chrominance views
fn get_view_formats(video_format: i32) -> &'static [DXGI_FORMAT] {
    match (video_format & VIDEO_FORMAT_MASK_YUV444 != 0, video_format & VIDEO_FORMAT_MASK_10BIT != 0) {
        // YUV 4:4:4 formats don't use a second view
        (true, true) => &[DXGI_FORMAT_R10G10B10A2_UNORM],
        (true, false) => &[DXGI_FORMAT_R8G8B8A8_UNORM],
        (false, true) => &[DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM],
        (false, false) => &[DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM],
    }
}

/// What software frames are converted to, with planes laid out as `get_view_formats` has them
fn get_upload_format(video_format: i32) -> AVPixelFormat {
    match (video_format & VIDEO_FORMAT_MASK_YUV444 != 0, video_format & VIDEO_FORMAT_MASK_10BIT != 0) {
        (true, true) => AVPixelFormat::AV_PIX_FMT_XV30LE,
        (true, false) => AVPixelFormat::AV_PIX_FMT_VUYX,
        (false, true) => AVPixelFormat::AV_PIX_FMT_P010LE,
        (false, false) => AVPixelFormat::AV_PIX_FMT_NV12,
    }
}

fn create_pipeline(device: &Device, video_format: i32) -> Result<Pipeline> {
    let Device { render_device: device, render_context: context, .. } = device;
    let create_pixel_shader = |bytecode: &[u8]| {
        let mut shader = None;
        unsafe { device.CreatePixelShader(bytecode, None, Some(&mut shader)) }?;
        Ok::<_, Error>(shader.unwrap())
    };
    let create_blend_state = |target: D3D11_RENDER_TARGET_BLEND_DESC| {
        let mut desc = D3D11_BLEND_DESC::default();
        desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC { RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8, ..target };
        let mut state = None;
        unsafe { device.CreateBlendState(&desc, Some(&mut state)) }?;
        Ok::<_, Error>(state.unwrap())
    };
    unsafe {
        context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);

        // We use a common vertex shader for all pixel shaders
        let bytecode = include_bytes!("../../../../client/app/shaders/d3d11_vertex.fxc");
        let mut vertex_shader = None;
        device.CreateVertexShader(bytecode, None, Some(&mut vertex_shader))?;
        context.VSSetShader(vertex_shader.as_ref(), None);
        let get_element = |name, offset| D3D11_INPUT_ELEMENT_DESC {
            SemanticName: name,
            Format: DXGI_FORMAT_R32G32_FLOAT,
            AlignedByteOffset: offset,
            InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
            ..Default::default()
        };
        let mut layout = None;
        device.CreateInputLayout(&[get_element(s!("POSITION"), 0), get_element(s!("TEXCOORD"), 8)], bytecode, Some(&mut layout))?;
        context.IASetInputLayout(layout.as_ref());

        // We use a common sampler for all pixel shaders
        let desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D11_COMPARISON_ALWAYS,
            MaxLOD: D3D11_FLOAT32_MAX,
            ..Default::default()
        };
        let mut sampler = None;
        device.CreateSamplerState(&desc, Some(&mut sampler))?;
        context.PSSetSamplers(0, Some(&[sampler]));

        // We use a common index buffer for all geometry
        let indexes = create_immutable_buffer(device, &[0u32, 1, 2, 3, 2, 1], D3D11_BIND_INDEX_BUFFER)?;
        context.IASetIndexBuffer(&indexes, DXGI_FORMAT_R32_UINT, 0);
    }
    Ok(Pipeline {
        video_shader: create_pixel_shader(match get_view_formats(video_format) {
            [DXGI_FORMAT_R8G8B8A8_UNORM] => include_bytes!("../../../../client/app/shaders/d3d11_ayuv_pixel.fxc"),
            [DXGI_FORMAT_R10G10B10A2_UNORM] => include_bytes!("../../../../client/app/shaders/d3d11_y410_pixel.fxc"),
            _ => include_bytes!("../../../../client/app/shaders/d3d11_yuv420_pixel.fxc"),
        })?,
        overlay_shader: create_pixel_shader(include_bytes!("../../../../client/app/shaders/d3d11_overlay_pixel.fxc"))?,
        video_blend: create_blend_state(Default::default())?,
        overlay_blend: create_blend_state(D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D11_BLEND_SRC_ALPHA,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_ZERO,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            ..Default::default()
        })?,
    })
}

impl SwapChain {
    fn create(factory: &IDXGIFactory5, device: &Device, params: &DecoderParams) -> Result<SwapChain> {
        let hwnd = HWND(unsafe {
            SDL_GetPointerProperty(SDL_GetWindowProperties(params.window), SDL_PROP_WINDOW_WIN32_HWND_POINTER, null_mut())
        });
        let (mut width, mut height) = (0, 0);
        unsafe { SDL_GetWindowSizeInPixels(params.window, &mut width, &mut height) };

        // Use DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING with flip mode for non-vsync case, if possible.
        // NOTE: This is only possible in windowed or borderless windowed mode.
        let mut allows_tearing = BOOL(0);
        if !params.enable_vsync {
            let size = size_of::<BOOL>() as u32;
            let _ = unsafe { factory.CheckFeatureSupport(DXGI_FEATURE_PRESENT_ALLOW_TEARING, (&raw mut allows_tearing).cast(), size) };
            if !allows_tearing.as_bool() {
                warn!("OS/GPU doesn't support DXGI_FEATURE_PRESENT_ALLOW_TEARING");
            }
        }
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width as u32,
            Height: height as u32,
            Format: if params.video_format & VIDEO_FORMAT_MASK_10BIT != 0 { DXGI_FORMAT_R10G10B10A2_UNORM } else { DXGI_FORMAT_R8G8B8A8_UNORM },
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            // 3 front buffers (default GetMaximumFrameLatency() count)
            // + 1 back buffer
            // + 1 extra for DWM to hold on to for DirectFlip
            //
            // Even though we allocate 3 front buffers for pre-rendered frames,
            // they won't actually increase presentation latency because we
            // always use SyncInterval 0 which replaces the last one.
            //
            // IDXGIDevice1 has a SetMaximumFrameLatency() function, but counter-
            // intuitively we must avoid it to reduce latency. If we set our max
            // frame latency to 1 on thedevice, our SyncInterval 0 Present() calls
            // will block on DWM (acting like SyncInterval 1) rather than doing
            // the non-blocking present we expect.
            //
            // NB: 3 total buffers seems sufficient on NVIDIA hardware but
            // causes performance issues (buffer starvation) on AMD GPUs.
            BufferCount: 3 + 1 + 1,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            Flags: if allows_tearing.as_bool() { DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32 } else { 0 },
            ..Default::default()
        };
        // Always use windowed or borderless windowed mode. SDL does mode-setting for us in
        // full-screen exclusive mode, so this actually works out okay.
        let chain = unsafe { factory.CreateSwapChainForHwnd(&device.render_device, hwnd, &desc, None, None) }?.cast()?;
        // Disable Alt+Enter, PrintScreen, and window message snooping. This makes
        // it safe to run the renderer on a separate rendering thread rather than
        // requiring the main (message loop) thread.
        unsafe { factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_WINDOW_CHANGES) }?;

        let mut swap_chain = SwapChain { chain, target: None, width, height, color_trc: None, allows_tearing: allows_tearing.as_bool() };
        swap_chain.create_target(device)?;
        Ok(swap_chain)
    }

    fn create_target(&mut self, device: &Device) -> Result<()> {
        unsafe {
            let back_buffer: ID3D11Texture2D = self.chain.GetBuffer(0)?;
            device.render_device.CreateRenderTargetView(&back_buffer, None, Some(&mut self.target))?;
            // Set a viewport that fills the window
            let viewport = D3D11_VIEWPORT { Width: self.width as f32, Height: self.height as f32, MaxDepth: 1.0, ..Default::default() };
            device.render_context.RSSetViewports(Some(&[viewport]));
        }
        Ok(())
    }

    fn resize(&mut self, device: &Device, width: i32, height: i32) -> Result<()> {
        (self.width, self.height) = (width, height);
        // We must release all references to the back buffer
        self.target = None;
        unsafe {
            device.render_context.OMSetRenderTargets(None, None);
            device.render_context.Flush();
            let flags = DXGI_SWAP_CHAIN_FLAG(self.chain.GetDesc1()?.Flags as i32);
            self.chain.ResizeBuffers(0, width as u32, height as u32, DXGI_FORMAT_UNKNOWN, flags)?;
        }
        self.create_target(device)
    }
}

impl RenderState {
    fn create_decoder_texture_views(&self, texture: &ID3D11Texture2D, count: u32, video_format: i32) -> Result<Vec<TextureViews>> {
        // Create luminance and chrominance SRVs for each texture in the pool
        (0..count)
            .map(|i| {
                let mut views = TextureViews::default();
                for (view, &format) in views.iter_mut().zip(get_view_formats(video_format)) {
                    let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                        Format: format,
                        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2DARRAY,
                        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2DArray: D3D11_TEX2D_ARRAY_SRV { MostDetailedMip: 0, MipLevels: 1, FirstArraySlice: i, ArraySize: 1 },
                        },
                    };
                    *view = Some(create_view(&self.device.render_device, texture, Some(&desc))?);
                }
                Ok(views)
            })
            .collect()
    }

    // NB: This can be called more than once (and with different frame dimensions!)
    fn setup_decoder_textures(&mut self, frames: &AVHWFramesContext, video_format: i32) -> Result<()> {
        let infos = unsafe { &*(*frames.hwctx.cast::<AVD3D11VAFramesContext>()).texture_infos };
        let texture = infos.texture.cast();
        let texture = unsafe { ID3D11Texture2D::from_raw_borrowed(&texture) }.unwrap();
        let device = &self.device.render_device;
        let decoder_textures = if self.device.decode.is_some() {
            // Open the decoder texture array on the renderer device
            unsafe {
                let handle = texture.cast::<IDXGIResource1>()?.CreateSharedHandle(None, DXGI_SHARED_RESOURCE_READ.0, PCWSTR::null())?;
                let opened = device.OpenSharedResource1::<ID3D11Texture2D>(handle);
                let _ = CloseHandle(handle);
                opened?
            }
        } else {
            texture.clone()
        };

        let (planes, views) = if self.device.binds_decoder_textures {
            (Vec::new(), self.create_decoder_texture_views(&decoder_textures, frames.initial_pool_size as u32, video_format)?)
        } else {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { decoder_textures.GetDesc(&mut desc) };
            let copy = create_texture(device, (frames.width as u32, frames.height as u32), desc.Format, D3D11_USAGE_DEFAULT, None)?;
            let mut copy_views = TextureViews::default();
            for (view, &format) in copy_views.iter_mut().zip(get_view_formats(video_format)) {
                let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 } },
                };
                *view = Some(create_view(device, &copy, Some(&desc))?);
            }
            (vec![copy], vec![copy_views])
        };
        self.video = Some(VideoTextures { width: frames.width, height: frames.height, decoder_textures: Some(decoder_textures), planes, views });
        self.format = FrameFormat::default();
        Ok(())
    }

    fn upload_frame(&mut self, frame: &AVFrame, video_format: i32) -> Result<()> {
        let device = &self.device.render_device;
        if !self.video.as_ref().is_some_and(|v| (v.width, v.height) == (frame.width, frame.height)) {
            let sizes = [(frame.width as u32, frame.height as u32), ((frame.width as u32).div_ceil(2), (frame.height as u32).div_ceil(2))];
            let mut planes = Vec::new();
            let mut views = TextureViews::default();
            for ((&format, size), view) in get_view_formats(video_format).iter().zip(sizes).zip(&mut views) {
                let plane = create_texture(device, size, format, D3D11_USAGE_DYNAMIC, None)?;
                *view = Some(create_view(device, &plane, None)?);
                planes.push(plane);
            }
            self.video = Some(VideoTextures { width: frame.width, height: frame.height, decoder_textures: None, planes, views: vec![views] });
        }
        let video = self.video.as_ref().unwrap();
        let context = &self.device.render_context;

        let (mut data, mut pitches) = ([null_mut::<u8>(); 4], [0 as c_int; 4]);
        let mut mapped = Vec::new();
        let mut result = Ok(());
        for (i, plane) in video.planes.iter().enumerate() {
            let mut target = D3D11_MAPPED_SUBRESOURCE::default();
            result = unsafe { context.Map(plane, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut target)) };
            if result.is_err() {
                break;
            }
            (data[i], pitches[i]) = (target.pData.cast(), target.RowPitch as c_int);
            mapped.push(plane);
        }
        if result.is_ok() {
            let upload_format = get_upload_format(video_format);
            if frame.format == upload_format as c_int {
                let src = frame.data.map(|d| d.cast_const());
                unsafe {
                    av_image_copy(data.as_mut_ptr(), pitches.as_ptr(), src.as_ptr(), frame.linesize.as_ptr(), upload_format, frame.width, frame.height)
                };
            } else {
                self.converter = convert_frame(self.converter, frame, upload_format, &data, &pitches);
            }
        }
        for plane in mapped {
            unsafe { context.Unmap(plane, 0) };
        }
        result
    }
}

/// Repacks the planes of a software frame; the colors stay as they are.
/// Returns `context` or the one that replaced it.
fn convert_frame(
    context: *mut SwsContext,
    frame: &AVFrame,
    format: AVPixelFormat,
    data: &[*mut u8; 4],
    pitches: &[c_int; 4],
) -> *mut SwsContext {
    unsafe {
        let (width, height) = (frame.width, frame.height);
        let point = SwsFlags::SWS_POINT as c_int;
        let frame_format = get_frame_sw_pixel_format(frame);
        let context = sws_getCachedContext(context, width, height, frame_format, width, height, format, point, null_mut(), null_mut(), null());
        if context.is_null() {
            error!("sws_getCachedContext() failed");
            return context;
        }
        // The same color range on both sides, or swscale would convert between them
        let coefficients = sws_getCoefficients(SWS_CS_DEFAULT as c_int);
        sws_setColorspaceDetails(context, coefficients, 1, coefficients, 1, 0, 1 << 16, 1 << 16);
        let src = frame.data.map(|d| d.cast_const());
        sws_scale(context, src.as_ptr(), frame.linesize.as_ptr(), 0, height, data.as_ptr(), pitches.as_ptr());
        context
    }
}

fn read_back_frame(hw_frame: &AVFrame) -> Option<Frame> {
    let frame = Frame::alloc()?;
    let err = unsafe { av_hwframe_transfer_data(frame.as_ptr(), hw_frame, 0) };
    if err < 0 {
        error!("av_hwframe_transfer_data() failed: {err}");
        return None;
    }
    // av_hwframe_transfer_data() doesn't transfer metadata
    unsafe { av_frame_copy_props(frame.as_ptr(), hw_frame) };
    Some(frame)
}

impl D3d11Renderer {
    pub fn new(source: FrameSource, params: &DecoderParams) -> std::result::Result<Arc<D3d11Renderer>, InitFailure> {
        if source == FrameSource::D3d11va && std::env::var("D3D11VA_ENABLED").is_ok_and(|v| v == "0") {
            info!("D3D11VA is disabled by environment variable");
            return Err(InitFailure::Unknown);
        }
        let display = if params.window.is_null() {
            unsafe { SDL_GetPrimaryDisplay() }
        } else {
            unsafe { SDL_GetDisplayForWindow(params.window) }
        };
        let display_adapter = get_display_adapter(display).ok_or(InitFailure::Unknown)?;
        let log_error = |e: Error| {
            error!("D3D11 renderer setup failed: {e}");
            InitFailure::Unknown
        };
        let factory: IDXGIFactory5 = unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)) }.map_err(log_error)?;
        let mut search = DeviceSearch::default();
        let Some(device) = search.find_device(&factory, display_adapter as u32, source, params.video_format) else {
            // In the specific case where we found at least one D3D11 hardware device but none of the
            // enumerated devices have support for the specified codec, tell the FFmpeg decoder not to
            // bother trying other hwaccels. We don't want to try loading D3D9 if the device doesn't
            // even have hardware support for the codec.
            //
            // NB: We use feature level 11.0 support as a gate here because we want to avoid returning
            // this failure reason in cases where we might have an extremely old GPU with support for
            // DXVA2 on D3D9 but not D3D11VA on D3D11.
            return Err(if search.with_feature_level_11 != 0 && search.with_codec_support == 0 {
                InitFailure::NoHardwareSupport
            } else {
                InitFailure::Unknown
            });
        };
        let pipeline = create_pipeline(&device, params.video_format).map_err(log_error)?;
        let swap_chain = if params.test_only { None } else { Some(SwapChain::create(&factory, &device, params).map_err(log_error)?) };
        let _ = unsafe { DwmEnableMMCSS(true) };
        let mut renderer = D3d11Renderer {
            source,
            video_format: params.video_format,
            window: params.window,
            factory,
            display_adapter,
            render_device: device.render_device.clone(),
            pipeline,
            hw_context: null_mut(),
            context_lock: ContextLock(unsafe { SDL_CreateMutex() }),
            state: Mutex::new(RenderState {
                device,
                swap_chain,
                video: None,
                format: Default::default(),
                video_vertices: None,
                csc_constants: None,
                converter: null_mut(),
            }),
            overlays: Default::default(),
        };
        if !renderer.create_hw_context() {
            return Err(InitFailure::Unknown);
        }
        Ok(Arc::new(renderer))
    }

    fn create_hw_context(&mut self) -> bool {
        let err = match self.source {
            FrameSource::Software => return true,
            FrameSource::Dxva2 => unsafe {
                av_hwdevice_ctx_create(&mut self.hw_context, AVHWDeviceType::AV_HWDEVICE_TYPE_DXVA2, null(), null_mut(), 0)
            },
            FrameSource::D3d11va => unsafe {
                self.hw_context = av_hwdevice_ctx_alloc(AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA);
                if self.hw_context.is_null() {
                    error!("Failed to allocate D3D11VA device context");
                    return false;
                }
                let device = &self.state.get_mut().unwrap().device;
                let (decode_device, decode_context) = match &device.decode {
                    Some(decode) => (&decode.device, &decode.context),
                    None => (&device.render_device, &device.render_context),
                };
                let hwctx = &mut *(*(*self.hw_context).data.cast::<AVHWDeviceContext>()).hwctx.cast::<AVD3D11VADeviceContext>();
                // FFmpeg will take ownership of these pointers
                hwctx.device = decode_device.clone().into_raw().cast();
                hwctx.device_context = decode_context.clone().into_raw().cast();
                // Set lock functions that we will use to synchronize with FFmpeg's usage of our device context
                hwctx.lock = Some(lock_context);
                hwctx.unlock = Some(unlock_context);
                hwctx.lock_ctx = self.context_lock.0.cast();
                av_hwdevice_ctx_init(self.hw_context)
            },
        };
        if err < 0 {
            error!("Failed to initialize the hardware decoding device context: {err}");
        }
        err >= 0
    }

    fn render_video(&self, st: &mut RenderState, frame: &AVFrame) -> Result<()> {
        let RenderState { device, video, .. } = &mut *st;
        // Insert a fence to force the render context to wait for the decode context to finish writing
        if let Some(decode) = &mut device.decode {
            let fence = &mut decode.decode_to_render;
            let _lock = self.context_lock.lock();
            unsafe {
                if decode.context.Signal(&fence.decode, fence.value).is_ok() {
                    let _ = device.render_context.Wait(&fence.render, fence.value);
                    fence.value += 1;
                }
            }
        }

        if self.source != FrameSource::D3d11va {
            st.upload_frame(frame, self.video_format)?;
        } else if let Some(VideoTextures { decoder_textures: Some(decoder_textures), planes, .. }) = video
            && let [copy] = &planes[..]
        {
            unsafe {
                device.render_context.CopySubresourceRegion1(
                    copy,
                    0,
                    0,
                    0,
                    0,
                    &*decoder_textures,
                    frame.data[1] as u32,
                    None,
                    D3D11_COPY_DISCARD.0 as u32,
                )
            };
        }
        let Some(video) = &st.video else { return Ok(()) };
        // FFmpeg's texture index maps directly into the views of the bound decoder textures
        let view_index = if self.source == FrameSource::D3d11va && video.planes.is_empty() { frame.data[1] as usize } else { 0 };
        let Some(views) = video.views.get(view_index) else {
            error!("Unexpected texture index: {view_index}");
            return Ok(());
        };

        let format = FrameFormat::get(frame);
        let format_changed = format != st.format;
        let swap_chain = st.swap_chain.as_ref().unwrap();
        let render_device = &st.device.render_device;
        if format_changed || st.video_vertices.is_none() {
            // Scale video to the window size while preserving aspect ratio
            let rect = scale_to_window(frame.width, frame.height, swap_chain.width, swap_chain.height);
            // Don't sample from the alignment padding area
            let (u_max, v_max) = (frame.width as f32 / video.width as f32, frame.height as f32 / video.height as f32);
            st.video_vertices = Some(create_quad(render_device, rect, (swap_chain.width, swap_chain.height), u_max, v_max)?);
        }
        if format_changed || st.csc_constants.is_none() {
            let (matrix, offsets) = get_frame_premultiplied_csc_constants(frame);
            let [chroma_x, chroma_y] = get_frame_chroma_cositing_offsets(frame);
            // Limit chroma texcoords to avoid sampling from alignment texels
            let get_uv_max = |size: c_int, texture_size: c_int| if size != texture_size { (size - 1) as f32 / texture_size as f32 } else { 1.0 };
            let constants = CscConstants {
                matrix: std::array::from_fn(|i| std::array::from_fn(|j| if j < 3 { matrix[j * 3 + i] } else { 0.0 })),
                offsets,
                padding: 0.0,
                chroma_offset: [chroma_x / video.width as f32, chroma_y / video.height as f32],
                chroma_uv_max: [get_uv_max(frame.width, video.width), get_uv_max(frame.height, video.height)],
            };
            st.csc_constants = Some(create_immutable_buffer(render_device, &[constants], D3D11_BIND_CONSTANT_BUFFER)?);
        }
        st.format = format;

        let context = &st.device.render_context;
        unsafe {
            context.OMSetBlendState(&self.pipeline.video_blend, None, u32::MAX);
            context.PSSetShader(&self.pipeline.video_shader, None);
            context.PSSetConstantBuffers(0, Some(&[st.csc_constants.clone()]));
            context.PSSetShaderResources(0, Some(views));
        }
        draw_quad(context, &st.video_vertices);
        unsafe { context.PSSetShaderResources(0, Some(&[None, None])) };

        // Insert a fence to force the decode context to wait for the render context to finish reading
        if let Some(decode) = &mut st.device.decode {
            let fence = &mut decode.render_to_decode;
            unsafe {
                // Because Pacer keeps a reference to the current frame until the next frame is rendered,
                // we insert a wait for the previous frame's fence value rather than the current one.
                // This means the fence should generally not cause a pipeline bubble for the decoder
                // unless rendering is taking much longer than expected.
                if st.device.render_context.Signal(&fence.render, fence.value).is_ok() {
                    let _lock = self.context_lock.lock();
                    let _ = decode.context.Wait(&fence.decode, fence.value - 1);
                    fence.value += 1;
                }
            }
        }
        Ok(())
    }

    fn render_overlays(&self, st: &RenderState) -> Result<()> {
        // If an overlay is being updated, just skip rendering them this frame
        let Ok(mut overlays) = self.overlays.try_lock() else { return Ok(()) };
        let context = &st.device.render_context;
        let swap_chain = st.swap_chain.as_ref().unwrap();
        for (kind, overlay) in OverlayType::ALL.into_iter().zip(overlays.iter_mut()) {
            let Some(OverlayTexture { view, width, height, vertices }) = overlay else { continue };
            if vertices.is_none() {
                let (x, y) = match kind {
                    OverlayType::StatusUpdate => (0, 0),
                    OverlayType::Debug => (0, swap_chain.height - *height),
                    OverlayType::QuickMenu => ((swap_chain.width - *width) / 2, (swap_chain.height - *height) / 2),
                };
                let rect = SDL_Rect { x, y, w: *width, h: *height };
                *vertices = Some(create_quad(&st.device.render_device, rect, (swap_chain.width, swap_chain.height), 1.0, 1.0)?);
            }
            unsafe {
                context.OMSetBlendState(&self.pipeline.overlay_blend, None, u32::MAX);
                context.PSSetShader(&self.pipeline.overlay_shader, None);
                context.PSSetShaderResources(0, Some(&[Some(view.clone())]));
            }
            draw_quad(context, vertices);
        }
        Ok(())
    }

    fn render(&self, st: &mut RenderState, frame: &AVFrame) -> Result<()> {
        let context = st.device.render_context.clone();
        let target = st.swap_chain.as_ref().and_then(|s| s.target.clone());
        unsafe {
            if let Some(target) = &target {
                context.ClearRenderTargetView(target, &[0.0, 0.0, 0.0, 1.0]);
            }
            // Bind the back buffer. This needs to be done each time,
            // because the render target view will be unbound by Present().
            context.OMSetRenderTargets(Some(&[target]), None);
        }
        self.render_video(st, frame)?;
        self.render_overlays(st)?;

        let swap_chain = st.swap_chain.as_mut().unwrap();
        if swap_chain.color_trc != Some(frame.color_trc) {
            let color_space = if frame.color_trc == AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084 {
                // Switch to Rec 2020 PQ (SMPTE ST 2084) colorspace for HDR10 rendering
                DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
            } else {
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
            };
            if let Err(e) = unsafe { swap_chain.chain.SetColorSpace1(color_space) } {
                error!("IDXGISwapChain::SetColorSpace1({}) failed: {e}", color_space.0);
            }
            swap_chain.color_trc = Some(frame.color_trc);
        }
        // We'll submit as fast as possible and DWM will discard excess frames for us.
        // If frame pacing is also enabled or we're in full-screen, our Vsync source
        // will keep us in sync with VBlank.
        let flags = if swap_chain.allows_tearing { DXGI_PRESENT_ALLOW_TEARING } else { DXGI_PRESENT(0) };
        unsafe { swap_chain.chain.Present(0, flags) }.ok()
    }

    fn create_overlay_texture(&self, surface: &overlay::Surface) -> Result<OverlayTexture> {
        let init = D3D11_SUBRESOURCE_DATA { pSysMem: surface.pixels.as_ptr().cast(), SysMemPitch: surface.pitch as u32, SysMemSlicePitch: 0 };
        let size = (surface.width as u32, surface.height as u32);
        let texture = create_texture(&self.render_device, size, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_USAGE_IMMUTABLE, Some(&init))?;
        let view = create_view(&self.render_device, &texture, None)?;
        Ok(OverlayTexture { view, width: surface.width as i32, height: surface.height as i32, vertices: None })
    }
}

fn draw_quad(context: &ID3D11DeviceContext4, vertices: &Option<ID3D11Buffer>) {
    unsafe {
        context.IASetVertexBuffers(0, 1, Some(vertices), Some(&(size_of::<Vertex>() as u32)), Some(&0));
        context.DrawIndexed(6, 0, 0);
    }
}

impl Renderer for D3d11Renderer {
    fn get_type(&self) -> RendererType {
        self.source.get_renderer_type()
    }

    fn prepare_decoder_context(&self, ctx: &mut AVCodecContext) -> bool {
        if !self.hw_context.is_null() {
            ctx.hw_device_ctx = unsafe { av_buffer_ref(self.hw_context) };
        }
        info!("Using D3D11 renderer with {} decoding", self.get_type().get_name());
        true
    }

    fn prepare_decoder_context_in_get_format(&self, ctx: &mut AVCodecContext, format: AVPixelFormat) -> bool {
        if self.source != FrameSource::D3d11va {
            return true;
        }
        unsafe {
            // Create a new hardware frames context suitable for decoding our specified format
            av_buffer_unref(&mut ctx.hw_frames_ctx);
            let err = avcodec_get_hw_frames_parameters(ctx, self.hw_context, format, &mut ctx.hw_frames_ctx);
            if err < 0 {
                error!("Failed to get hwframes context parameters: {err}");
                return false;
            }
            let mut st = self.state.lock().unwrap();
            let frames = &mut *(*ctx.hw_frames_ctx).data.cast::<AVHWFramesContext>();
            let d3d11_frames = &mut *frames.hwctx.cast::<AVD3D11VAFramesContext>();
            // If we're binding output textures directly, we need to add the SRV bind flag
            if st.device.binds_decoder_textures {
                d3d11_frames.BindFlags |= D3D11_BIND_SHADER_RESOURCE.0 as u32;
            }
            // If we're using separate decode and render devices, we need to create shared textures
            if st.device.decode.is_some() {
                d3d11_frames.MiscFlags |= (D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE).0 as u32;
            }
            // Mimic the logic in ff_decode_get_hw_frames_ctx() which adds an extra 3 frames
            if frames.initial_pool_size != 0 {
                frames.initial_pool_size += 3;
            }
            let err = av_hwframe_ctx_init(ctx.hw_frames_ctx);
            if err < 0 {
                error!("Failed initialize hwframes context: {err}");
                av_buffer_unref(&mut ctx.hw_frames_ctx);
                return false;
            }
            if let Err(e) = st.setup_decoder_textures(frames, self.video_format) {
                error!("Failed to set up the decoder textures: {e}");
                av_buffer_unref(&mut ctx.hw_frames_ctx);
                return false;
            }
        }
        true
    }

    fn is_pacing_required(&self) -> bool {
        // In windowed mode, we will render as fast we can and DWM will grab whatever is latest at the
        // time unless the user opts for pacing. We will use pacing in full-screen mode and normal DWM
        // sequencing in full-screen desktop mode.
        crate::display::is_exclusive_fullscreen(self.window)
    }

    fn render_frame(&self, frame: &mut Frame) {
        let read_back;
        let frame: &AVFrame = if self.source == FrameSource::Dxva2 {
            let Some(frame) = read_back_frame(frame) else { return };
            read_back = frame;
            &read_back
        } else {
            frame
        };
        let mut st = self.state.lock().unwrap();
        if st.swap_chain.is_none() {
            return;
        }
        // Prevent concurrent access from inside FFmpeg's decoding code if it uses the same device
        let _lock = st.device.decode.is_none().then(|| self.context_lock.lock());
        if let Err(e) = self.render(&mut st, frame) {
            error!("Rendering failed: {e}");
            // The card may have been removed or crashed. Reset the decoder.
            push_render_device_reset();
        }
    }

    fn test_render_frame(&self, frame: &AVFrame) -> bool {
        match self.source {
            FrameSource::D3d11va => true,
            FrameSource::Dxva2 => read_back_frame(frame).is_some(),
            FrameSource::Software => is_software_format_supported(self.video_format, get_frame_sw_pixel_format(frame)),
        }
    }

    fn get_decoder_capabilities(&self) -> c_int {
        CAPABILITY_REFERENCE_FRAME_INVALIDATION_HEVC | CAPABILITY_REFERENCE_FRAME_INVALIDATION_AV1
    }

    fn is_pixel_format_supported(&self, video_format: i32, format: AVPixelFormat) -> bool {
        self.source == FrameSource::Software && is_software_format_supported(video_format, format)
    }

    fn set_hdr_mode(&self, _: bool) {}

    fn notify_window_changed(&self, size: Option<(i32, i32)>, display: Option<SDL_DisplayID>) -> bool {
        // If the window moved to a different GPU, recreate the renderer to see if we can use that
        // new GPU for decoding. If an adapter was added or removed, we can't trust that our old
        // indexes are still valid for comparison.
        if let Some(display) = display
            && (get_display_adapter(display) != Some(self.display_adapter) || !unsafe { self.factory.IsCurrent() }.as_bool())
        {
            return false;
        }
        let Some((width, height)) = size else { return true };
        let mut st = self.state.lock().unwrap();
        // Avoid concurrent decoding use
        let _lock = st.device.decode.is_none().then(|| self.context_lock.lock());
        // Upload new vertex buffers after the resize
        st.video_vertices = None;
        for overlay in self.overlays.lock().unwrap().iter_mut().flatten() {
            overlay.vertices = None;
        }
        let RenderState { device, swap_chain: Some(swap_chain), .. } = &mut *st else { return false };
        swap_chain.resize(device, width, height).inspect_err(|e| error!("Resizing the swap chain failed: {e}")).is_ok()
    }

    fn notify_overlay_updated(&self, kind: OverlayType) {
        let texture = overlay::get_surface(kind).and_then(|surface| {
            self.create_overlay_texture(&surface).inspect_err(|e| error!("Creating the overlay texture failed: {e}")).ok()
        });
        self.overlays.lock().unwrap()[kind as usize] = texture;
    }
}

impl Drop for D3d11Renderer {
    fn drop(&mut self) {
        let _ = unsafe { DwmEnableMMCSS(false) };
        let st = self.state.get_mut().unwrap();
        unsafe { sws_freeContext(st.converter) };
        st.video = None;
        unsafe { av_buffer_unref(&mut self.hw_context) };
        st.swap_chain = None;
        // Force destruction of the swapchain immediately
        unsafe {
            st.device.render_context.ClearState();
            st.device.render_context.Flush();
        }
    }
}
