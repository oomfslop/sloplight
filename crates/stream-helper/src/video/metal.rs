use std::collections::{HashMap, HashSet};
use std::ffi::{c_int, c_void};
use std::ptr::{NonNull, null, null_mut};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, Weak};
use std::time::Duration;

use block2::RcBlock;
use deskwm::{CLayer, GEO_MAX, Geo, PIECE_MAX};
use dispatch2::DispatchQueue;
use ffmpeg_sys_next::*;
use moonlight_common::*;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, available, define_class, msg_send};
use objc2_core_foundation::{CFData, CFDictionary, CFNumber, CFRetained, CFType};
use objc2_core_graphics::{CGColorSpace, kCGColorSpaceITUR_709, kCGColorSpaceITUR_2020, kCGColorSpaceITUR_2100_PQ, kCGColorSpaceSRGB};
use objc2_core_video::*;
use objc2_core_image::{CIContext, CIImage, kCIFormatRGBA8};
use objc2_foundation::{NSData, NSDictionary, NSRunLoop, NSRunLoopCommonModes, NSString, NSURL};
use objc2_metal::*;
use objc2_quartz_core::{
    CACurrentMediaTime, CAEDRMetadata, CAFrameRateRange, CAMetalDisplayLink, CAMetalDisplayLinkDelegate,
    CAMetalDisplayLinkUpdate, CAMetalDrawable, CAMetalLayer,
};
use sdl3_sys::everything::*;

use super::vt::{HdrMetadata, check_decoder_capabilities, is_apple_silicon};
use crate::overlay::{self, OverlayType};
use super::*;

const MAX_VIDEO_PLANES: usize = 3;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Vertex {
    position: [f32; 4],
    tex_coord: [f32; 2],
}

/// A desk window's quad vertex: see vt_renderer.metal (VertexAW)
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct DeskVertex {
    position: [f32; 4],
    tex_coord: [f32; 2],
    local: [f32; 2],
    rect: [f32; 4],
    white_offset: [f32; 2],
}

#[derive(Clone, Copy, PartialEq, Default)]
struct FrameFormat {
    width: c_int,
    height: c_int,
    format: Option<AVPixelFormat>,
    color_range: Option<AVColorRange>,
    color_primaries: Option<AVColorPrimaries>,
    color_trc: Option<AVColorTransferCharacteristic>,
    colorspace: Option<AVColorSpace>,
    chroma_location: Option<AVChromaLocation>,
}

#[derive(Default)]
struct RenderState {
    format: FrameFormat,
    hdr: HdrMetadata,
    hdr_changed: bool,
    csc_params: Option<Retained<ProtocolObject<dyn MTLBuffer>>>,
    video_pipeline: Option<Retained<ProtocolObject<dyn MTLRenderPipelineState>>>,
    overlay_pipeline: Option<Retained<ProtocolObject<dyn MTLRenderPipelineState>>>,
    vertex_buffer: Option<Retained<ProtocolObject<dyn MTLBuffer>>>,
    vertex_count: usize,
    last_frame_size: (c_int, c_int),
    last_drawable_size: (c_int, c_int),
    sw_textures: [Option<Retained<ProtocolObject<dyn MTLTexture>>>; MAX_VIDEO_PLANES],
    display_link: Option<(Retained<CAMetalDisplayLink>, Retained<DisplayLinkDelegate>)>,
}

pub struct MetalRenderer {
    this: Weak<MetalRenderer>,
    hw_accel: bool,
    window: *mut SDL_Window,
    hw_context: *mut AVBufferRef,
    frame_pacing: bool,
    frame_rate: i32,
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    texture_cache: CFRetained<CVMetalTextureCache>,
    library: Retained<ProtocolObject<dyn MTLLibrary>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    view: SDL_MetalView,
    layer: Option<Retained<CAMetalLayer>>,
    state: Mutex<RenderState>,
    latest_unrendered_frame: Mutex<Option<Frame>>,
    frame_ready: Condvar,
    /// Indexed by `OverlayType`
    overlays: Mutex<[Option<Retained<ProtocolObject<dyn MTLTexture>>>; 3]>,
    /// Desk session: nothing is drawn in the (hidden) SDL window; the desk
    /// windows' layers get the frame
    desk: bool,
    /// Taken after the render lock (`state`)
    desk_state: Mutex<DeskState>,
}

#[derive(Clone, Copy, PartialEq)]
enum DeskResult {
    Drawn,
    /// Its layout has not come yet
    HeldForLayout,
    Unreadable,
}

#[derive(Default)]
struct DeskState {
    /// The last frame drawn, for redraws between frames
    last_frame: Option<Frame>,
    /// A frame waiting for its layout
    held_frame: Option<Frame>,
    /// Frames in a row whose layout number could not be read
    unreadable: u32,
    /// Per window: the last frame it was painted in at its size, for while its app redraws after a resize
    good: HashMap<u64, (Frame, Geo)>,
    inflight: HashMap<u64, Arc<Inflight>>,
}

#[derive(Default)]
struct Inflight {
    count: AtomicI32,
    /// CACurrentMediaTime() bits
    last_presented: AtomicU64,
}

/// The renderer of the desk session, for redraws asked for from the main thread (live resizes)
static DESK_RENDERER: Mutex<Option<Weak<MetalRenderer>>> = Mutex::new(None);
/// Test hook: the next desk frame (the whole atlas, as decoded) goes to a PNG here
static DUMP_DESK_FRAME: Mutex<Option<String>> = Mutex::new(None);
static DEBUG_RESIZE: LazyLock<bool> = LazyLock::new(|| std::env::var_os("DESKWM_DEBUG_RESIZE").is_some());

pub fn dump_next_desk_frame(path: &str) {
    *DUMP_DESK_FRAME.lock().unwrap() = Some(path.into());
}

/// Main thread: draws one desk window again from the latest frame, presented
/// with the current Core Animation transaction (its new size). 0: every
/// window, from a frame held back for its layout if that has come now.
pub fn redraw_desk_window(hwnd: u64) {
    let renderer = DESK_RENDERER.lock().unwrap().as_ref().and_then(Weak::upgrade);
    if let Some(renderer) = renderer {
        renderer.redraw_desk_window(hwnd);
    }
}

// SAFETY: Metal devices, queues and resources are thread safe, and the layer is only
// changed under the render lock (as the C++ renderer does from its render thread)
unsafe impl Send for MetalRenderer {}
unsafe impl Sync for MetalRenderer {}

fn get_metal_device() -> Option<Retained<ProtocolObject<dyn MTLDevice>>> {
    if std::env::var("VT_FORCE_METAL").as_deref() == Ok("0") {
        info!("Avoiding Metal renderer due to VT_FORCE_METAL=0 override.");
        return None;
    }
    let devices = MTLCopyAllDevices();
    if devices.is_empty() {
        error!("No Metal device found!");
        return None;
    }
    // First, try to find a low power (Intel) or unified memory (Apple Silicon) GPU
    // Next, we'll just try to pick something internal to the system
    // Use the system-default device
    devices
        .iter()
        .find(|d| d.isLowPower() || d.hasUnifiedMemory())
        .or_else(|| devices.iter().find(|d| !d.isRemovable()))
        .or_else(|| MTLCreateSystemDefaultDevice())
}

impl MetalRenderer {
    pub fn new(hw_accel: bool, params: &DecoderParams) -> Result<Arc<MetalRenderer>, InitFailure> {
        autoreleasepool(|_| {
            let device = get_metal_device().ok_or(InitFailure::NoSoftwareSupport)?;
            info!("Selected Metal device: {}", device.name());
            if hw_accel && !check_decoder_capabilities(&device, params.video_format) {
                return Err(InitFailure::Unknown);
            }

            let mut hw_context = null_mut();
            let err = unsafe {
                av_hwdevice_ctx_create(&mut hw_context, AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX, null(), null_mut(), 0)
            };
            if err < 0 {
                warn!("av_hwdevice_ctx_create() failed for VT decoder: {err}");
                return Err(InitFailure::NoSoftwareSupport);
            }
            let free_hw_context = |mut ctx| unsafe { av_buffer_unref(&mut ctx) };

            // NB: kCVMetalTextureUsage is documented as if it's a key used in the
            // cacheAttributes dictionary, but it is actually for textureAttributes
            // (as confirmed by Metal Validation failures for incorrect usages).
            let usage = CFNumber::new_i64(MTLTextureUsage::ShaderRead.0 as i64);
            let texture_attributes = CFDictionary::<CFType, CFType>::from_slices(
                &[unsafe { kCVMetalTextureUsage }.as_ref()],
                &[usage.as_ref()],
            );
            let mut texture_cache = null_mut();
            let err = unsafe {
                CVMetalTextureCache::create(
                    None,
                    None,
                    &device,
                    Some(texture_attributes.as_opaque()),
                    NonNull::from(&mut texture_cache),
                )
            };
            let Some(texture_cache) = NonNull::new(texture_cache).filter(|_| err == kCVReturnSuccess) else {
                error!("CVMetalTextureCacheCreate() failed: {err}");
                free_hw_context(hw_context);
                return Err(InitFailure::Unknown);
            };
            let texture_cache = unsafe { CFRetained::from_raw(texture_cache) };

            let source = NSString::from_str(include_str!("vt_renderer.metal"));
            let Ok(library) = device.newLibraryWithSource_options_error(&source, None) else {
                error!("Failed to compile shaders");
                free_hw_context(hw_context);
                return Err(InitFailure::Unknown);
            };
            let Some(queue) = device.newCommandQueue() else {
                error!("Failed to create the Metal command queue");
                free_hw_context(hw_context);
                return Err(InitFailure::Unknown);
            };

            // Add the Metal view to the window if we're not in test-only mode
            //
            // NB: Test-only renderers may be created on a non-main thread, so
            // we don't want to touch the view hierarchy in that context.
            let (mut view, mut layer) = (null_mut(), None);
            let desk = !params.test_only && crate::app_window::DESK_ACTIVE.load(Ordering::Relaxed);
            if !params.test_only {
                view = unsafe { SDL_Metal_CreateView(params.window) };
                if view.is_null() {
                    error!("SDL_Metal_CreateView() failed: {}", crate::session::get_sdl_error());
                    free_hw_context(hw_context);
                    return Err(InitFailure::Unknown);
                }
                let metal_layer = unsafe { Retained::retain(SDL_Metal_GetLayer(view).cast::<CAMetalLayer>()) }
                    .expect("SDL Metal views have a layer");
                metal_layer.setDevice(Some(&device));
                // Desk mode: the SDL window is the hidden key window and shows
                // nothing; the desk windows' layers composite with alpha
                if desk {
                    metal_layer.setOpaque(false);
                }
                // Allow EDR content if we're streaming in a 10-bit format
                metal_layer.setWantsExtendedDynamicRangeContent(params.video_format & VIDEO_FORMAT_MASK_10BIT != 0);
                // Allow tearing if V-Sync is off (also requires direct display path)
                metal_layer.setDisplaySyncEnabled(params.enable_vsync);
                // Three drawables (the default): with two, full-screen compositing
                // holds a drawable long enough to block nextDrawable, and the
                // render thread then drops ~3 of every 120 frames (measured);
                // the queued latency is the same because V-Sync is off and the
                // GPU is never waited on. MOONLIGHT_METAL_DRAWABLES=2|3 overrides.
                let drawables = std::env::var("MOONLIGHT_METAL_DRAWABLES")
                    .ok()
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|v| (2..=3).contains(v))
                    .unwrap_or(3);
                metal_layer.setMaximumDrawableCount(drawables);
                info!("Metal layer drawables: {drawables}");
                layer = Some(metal_layer);
            }

            let renderer = Arc::new_cyclic(|this| MetalRenderer {
                this: this.clone(),
                hw_accel,
                window: params.window,
                hw_context,
                frame_pacing: params.enable_frame_pacing,
                frame_rate: params.frame_rate,
                device,
                texture_cache,
                library,
                queue,
                view,
                layer,
                state: Default::default(),
                latest_unrendered_frame: Mutex::new(None),
                frame_ready: Condvar::new(),
                overlays: Default::default(),
                desk,
                desk_state: Default::default(),
            });
            if desk {
                *DESK_RENDERER.lock().unwrap() = Some(Arc::downgrade(&renderer));
            }
            Ok(renderer)
        })
    }

    fn get_function(&self, name: &str) -> Option<Retained<ProtocolObject<dyn MTLFunction>>> {
        self.library.newFunctionWithName(&NSString::from_str(name))
    }

    fn update_color_space_for_frame(&self, st: &mut RenderState, layer: &CAMetalLayer, frame: &AVFrame) -> bool {
        let format = FrameFormat {
            width: frame.width,
            height: frame.height,
            format: Some(get_frame_sw_pixel_format(frame)),
            color_range: Some(frame.color_range),
            color_primaries: Some(frame.color_primaries),
            color_trc: Some(frame.color_trc),
            colorspace: Some(frame.colorspace),
            chroma_location: Some(frame.chroma_location),
        };
        if format == st.format && !st.hdr_changed {
            return true;
        }
        st.format = format;

        // Stop the display link before changing the Metal layer
        self.stop_display_link(st);

        let pq = frame.color_trc == AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084;
        let (name, pixel_format) = match get_frame_colorspace(frame, COLORSPACE_REC_601) {
            COLORSPACE_REC_709 => (unsafe { kCGColorSpaceITUR_709 }, MTLPixelFormat::BGRA8Unorm),
            // https://developer.apple.com/documentation/metal/hdr_content/using_color_spaces_to_display_hdr_content
            COLORSPACE_REC_2020 if pq => (unsafe { kCGColorSpaceITUR_2100_PQ }, MTLPixelFormat::BGR10A2Unorm),
            COLORSPACE_REC_2020 => (unsafe { kCGColorSpaceITUR_2020 }, MTLPixelFormat::BGR10A2Unorm),
            _ => (unsafe { kCGColorSpaceSRGB }, MTLPixelFormat::BGRA8Unorm),
        };
        layer.setColorspace(CGColorSpace::with_name(Some(name)).as_deref());
        layer.setPixelFormat(pixel_format);

        let (matrix, offsets) = get_frame_premultiplied_csc_constants(frame);
        let chroma_offset = get_frame_chroma_cositing_offsets(frame);

        // Set the EDR metadata for HDR10 to enable OS tonemapping
        let edr = match &st.hdr.mastering_display_color_volume {
            Some(mdcv) if pq => {
                // SAFETY: CFData is toll-free bridged with NSData
                let as_ns_data = |data: &CFData| unsafe { &*(data as *const CFData).cast::<NSData>() };
                Some(CAEDRMetadata::HDR10MetadataWithDisplayInfo_contentInfo_opticalOutputScale(
                    Some(as_ns_data(mdcv)),
                    st.hdr.content_light_level_info.as_deref().map(as_ns_data),
                    203.0,
                ))
            }
            _ => None,
        };
        layer.setEDRMetadata(edr.as_deref());
        info!(
            "Metal color space: {name}, {} bpc, {} range, EDR metadata {}",
            if pixel_format == MTLPixelFormat::BGR10A2Unorm { 10 } else { 8 },
            if is_frame_full_range(frame) { "full" } else { "limited" },
            if edr.is_some() { "set" } else { "unset" }
        );

        // The fragment shader's CscParams: half3x3 matrix (columns), half3 offsets,
        // half2 chromaOffset, half bitnessScaleFactor, in Metal's alignment
        let mut params = [0u16; 20];
        for column in 0..3 {
            for row in 0..3 {
                params[column * 4 + row] = half::f16::from_f32(matrix[row * 3 + column]).to_bits();
            }
        }
        for (i, offset) in offsets.iter().enumerate() {
            params[12 + i] = half::f16::from_f32(*offset).to_bits();
        }
        params[16] = half::f16::from_f32(chroma_offset[0]).to_bits();
        params[17] = half::f16::from_f32(chroma_offset[1]).to_bits();
        params[18] = half::f16::from_f32(get_bitness_scale_factor(frame)).to_bits();
        st.csc_params = self.create_buffer(params.as_ptr().cast(), size_of_val(&params));
        if st.csc_params.is_none() {
            error!("Failed to create CSC parameters buffer");
            return false;
        }

        let planes = get_frame_plane_count(frame);
        let desc = MTLRenderPipelineDescriptor::new();
        let attachment = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
        if self.desk {
            // Desk windows: rounded, premultiplied output over a transparent
            // window, transparent outside the frame
            desc.setVertexFunction(self.get_function("vs_draw_aw").as_deref());
            desc.setFragmentFunction(self.get_function(if planes == 2 { "ps_draw_biplanar_desk" } else { "ps_draw_triplanar_desk" }).as_deref());
            attachment.setBlendingEnabled(true);
            attachment.setRgbBlendOperation(MTLBlendOperation::Add);
            attachment.setAlphaBlendOperation(MTLBlendOperation::Add);
            attachment.setSourceRGBBlendFactor(MTLBlendFactor::One);
            attachment.setSourceAlphaBlendFactor(MTLBlendFactor::One);
            attachment.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
            attachment.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
        } else {
            desc.setVertexFunction(self.get_function("vs_draw").as_deref());
            desc.setFragmentFunction(self.get_function(if planes == 2 { "ps_draw_biplanar" } else { "ps_draw_triplanar" }).as_deref());
        }
        attachment.setPixelFormat(pixel_format);
        st.video_pipeline = self.device.newRenderPipelineStateWithDescriptor_error(&desc).ok();
        if st.video_pipeline.is_none() {
            error!("Failed to create video pipeline state");
            return false;
        }

        let desc = MTLRenderPipelineDescriptor::new();
        desc.setVertexFunction(self.get_function("vs_draw").as_deref());
        desc.setFragmentFunction(self.get_function("ps_draw_rgb").as_deref());
        let attachment = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setPixelFormat(pixel_format);
        attachment.setBlendingEnabled(true);
        attachment.setRgbBlendOperation(MTLBlendOperation::Add);
        attachment.setAlphaBlendOperation(MTLBlendOperation::Add);
        attachment.setSourceRGBBlendFactor(MTLBlendFactor::SourceAlpha);
        attachment.setSourceAlphaBlendFactor(MTLBlendFactor::SourceAlpha);
        attachment.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
        attachment.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
        st.overlay_pipeline = self.device.newRenderPipelineStateWithDescriptor_error(&desc).ok();
        if st.overlay_pipeline.is_none() {
            error!("Failed to create overlay pipeline state");
            return false;
        }

        st.hdr_changed = false;
        true
    }

    fn create_buffer(&self, bytes: *const c_void, length: usize) -> Option<Retained<ProtocolObject<dyn MTLBuffer>>> {
        let options = MTLResourceOptions::CPUCacheModeWriteCombined | MTLResourceOptions::StorageModeManaged;
        unsafe { self.device.newBufferWithBytes_length_options(NonNull::new(bytes.cast_mut())?, length, options) }
    }

    fn update_video_region_size_for_frame(&self, st: &mut RenderState, frame: &AVFrame) -> bool {
        let (mut drawable_width, mut drawable_height) = (0, 0);
        unsafe { SDL_GetWindowSizeInPixels(self.window, &mut drawable_width, &mut drawable_height) };

        // Check if anything has changed since the last vertex buffer upload
        if st.vertex_buffer.is_some()
            && st.last_frame_size == (frame.width, frame.height)
            && st.last_drawable_size == (drawable_width, drawable_height)
        {
            return true;
        }

        // Determine the correct scaled size for the video region
        let mut dst = SDL_Rect { x: 0, y: 0, w: drawable_width, h: drawable_height };
        let dst_h = (dst.w as f32 * frame.height as f32 / frame.width as f32).ceil() as c_int;
        let dst_w = (dst.h as f32 * frame.width as f32 / frame.height as f32).ceil() as c_int;
        if dst_h > dst.h {
            dst.x += (dst.w - dst_w) / 2;
            dst.w = dst_w;
        } else {
            dst.y += (dst.h - dst_h) / 2;
            dst.h = dst_h;
        }

        let (mut window_width, mut window_height) = (0, 0);
        unsafe { SDL_GetWindowSize(self.window, &mut window_width, &mut window_height) };
        info!(
            "Metal video region: frame {}x{}, drawable {drawable_width}x{drawable_height}, window {window_width}x{window_height}, video rect ({},{}) {}x{}",
            frame.width, frame.height, dst.x, dst.y, dst.w, dst.h
        );

        // Convert screen space to normalized device coordinates
        let x = dst.x as f32 / (drawable_width as f32 / 2.0) - 1.0;
        let y = dst.y as f32 / (drawable_height as f32 / 2.0) - 1.0;
        let w = dst.w as f32 / (drawable_width as f32 / 2.0);
        let h = dst.h as f32 / (drawable_height as f32 / 2.0);
        let verts = get_quad(x, y, w, h);
        st.vertex_count = verts.len();
        st.vertex_buffer = self.create_buffer(verts.as_ptr().cast(), size_of_val(&verts));
        if st.vertex_buffer.is_none() {
            error!("Failed to create video vertex buffer");
            return false;
        }

        st.last_frame_size = (frame.width, frame.height);
        st.last_drawable_size = (drawable_width, drawable_height);
        true
    }

    fn map_plane_for_software_frame(&self, st: &mut RenderState, frame: &AVFrame, plane: usize) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
        let desc = unsafe { av_pix_fmt_desc_get(get_frame_sw_pixel_format(frame)).as_ref() }?;
        let shift = |size: c_int, log2: u8| if plane == 0 { size } else { -((-size) >> log2) };
        let width = shift(frame.width, desc.log2_chroma_w) as usize;
        let height = shift(frame.height, desc.log2_chroma_h) as usize;

        // Recreate the texture if the plane size changes
        let slot = st.sw_textures.get_mut(plane)?;
        if slot.as_ref().is_some_and(|t| t.width() != width || t.height() != height) {
            *slot = None;
        }
        if slot.is_none() {
            let format = match desc.comp[plane].step {
                1 => MTLPixelFormat::R8Unorm,
                2 => MTLPixelFormat::R16Unorm,
                step => {
                    error!("Unhandled plane step: {step} (plane: {plane})");
                    return None;
                }
            };
            let tex_desc =
                unsafe { MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(format, width, height, false) };
            tex_desc.setCpuCacheMode(MTLCPUCacheMode::WriteCombined);
            tex_desc.setStorageMode(MTLStorageMode::Managed);
            tex_desc.setUsage(MTLTextureUsage::ShaderRead);
            *slot = self.device.newTextureWithDescriptor(&tex_desc);
            if slot.is_none() {
                error!("Failed to allocate software frame texture");
                return None;
            }
        }
        let texture = slot.clone()?;
        let region = MTLRegion { origin: MTLOrigin { x: 0, y: 0, z: 0 }, size: MTLSize { width, height, depth: 1 } };
        unsafe {
            texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                region,
                0,
                NonNull::new(frame.data[plane].cast())?,
                frame.linesize[plane] as usize,
            )
        };
        Some(texture)
    }

    fn create_textures_from_frame(&self, frame: &AVFrame) -> Option<Vec<CFRetained<CVMetalTexture>>> {
        let pix_buf = get_pixel_buffer(frame);
        (0..CVPixelBufferGetPlaneCount(pix_buf))
            .map(|i| {
                let pixel_format = CVPixelBufferGetPixelFormatType(pix_buf);
                let format = if [
                    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                    kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange,
                    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                    kCVPixelFormatType_444YpCbCr8BiPlanarFullRange,
                ]
                .contains(&pixel_format)
                {
                    if i == 0 { MTLPixelFormat::R8Unorm } else { MTLPixelFormat::RG8Unorm }
                } else if [
                    kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
                    kCVPixelFormatType_444YpCbCr10BiPlanarFullRange,
                    kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
                    kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange,
                ]
                .contains(&pixel_format)
                {
                    if i == 0 { MTLPixelFormat::R16Unorm } else { MTLPixelFormat::RG16Unorm }
                } else if pixel_format == kCVPixelFormatType_420YpCbCr8Planar {
                    MTLPixelFormat::R8Unorm
                } else {
                    error!("Unknown pixel format: {pixel_format:x}");
                    return None;
                };
                let mut texture = null_mut();
                let err = unsafe {
                    CVMetalTextureCache::create_texture_from_image(
                        None,
                        &self.texture_cache,
                        pix_buf,
                        None,
                        format,
                        CVPixelBufferGetWidthOfPlane(pix_buf, i),
                        CVPixelBufferGetHeightOfPlane(pix_buf, i),
                        i,
                        NonNull::from(&mut texture),
                    )
                };
                match NonNull::new(texture) {
                    Some(texture) if err == kCVReturnSuccess => Some(unsafe { CFRetained::from_raw(texture) }),
                    _ => {
                        error!("CVMetalTextureCacheCreateTextureFromImage() failed: {err}");
                        None
                    }
                }
            })
            .collect()
    }

    /// The frame's planes as textures, alive until `command_buffer` completes
    fn get_frame_textures(
        &self,
        st: &mut RenderState,
        frame: &AVFrame,
        command_buffer: &ProtocolObject<dyn MTLCommandBuffer>,
    ) -> Option<Vec<Retained<ProtocolObject<dyn MTLTexture>>>> {
        if frame.format == AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as c_int {
            self.get_videotoolbox_textures(frame, command_buffer)
        } else {
            (0..get_frame_plane_count(frame)).map(|plane| self.map_plane_for_software_frame(st, frame, plane)).collect()
        }
    }

    fn get_videotoolbox_textures(
        &self,
        frame: &AVFrame,
        command_buffer: &ProtocolObject<dyn MTLCommandBuffer>,
    ) -> Option<Vec<Retained<ProtocolObject<dyn MTLTexture>>>> {
        let cv_textures = self.create_textures_from_frame(frame)?;
        let textures = cv_textures.iter().filter_map(|t| CVMetalTextureGetTexture(t)).collect();
        // Free textures after completion of rendering per CVMetalTextureCache requirements,
        // and keep the decoded pixel buffer alive until the GPU has read it, since
        // we don't block on command buffer completion.
        let pix_buf = unsafe { CFRetained::retain(NonNull::from(get_pixel_buffer(frame))) };
        let keep = (cv_textures, pix_buf);
        let handler = RcBlock::new(move |_: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
            let _ = &keep;
        });
        unsafe { command_buffer.addCompletedHandler(RcBlock::as_ptr(&handler)) };
        Some(textures)
    }

    fn render_frame_into_drawable(&self, st: &mut RenderState, frame: &AVFrame, drawable: &ProtocolObject<dyn CAMetalDrawable>) {
        let Some(command_buffer) = self.queue.commandBuffer() else { return };
        let Some(textures) = self.get_frame_textures(st, frame, &command_buffer) else { return };

        // Prepare a render pass to render into the next drawable
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setTexture(Some(&drawable.texture()));
        attachment.setLoadAction(MTLLoadAction::Clear);
        attachment.setClearColor(MTLClearColor { red: 0.0, green: 0.0, blue: 0.0, alpha: 0.0 });
        attachment.setStoreAction(MTLStoreAction::Store);
        let Some(encoder) = command_buffer.renderCommandEncoderWithDescriptor(&pass) else { return };

        // Bind textures and buffers then draw the video region
        if let (Some(pipeline), Some(vertex_buffer)) = (&st.video_pipeline, &st.vertex_buffer) {
            encoder.setRenderPipelineState(pipeline);
            for (i, texture) in textures.iter().enumerate() {
                unsafe { encoder.setFragmentTexture_atIndex(Some(texture), i) };
            }
            unsafe {
                encoder.setFragmentBuffer_offset_atIndex(st.csc_params.as_deref(), 0, 0);
                encoder.setVertexBuffer_offset_atIndex(Some(vertex_buffer), 0, 0);
                encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, st.vertex_count);
            }
        }

        // Now draw any overlays that are enabled
        let overlays = self.overlays.lock().unwrap().clone();
        let (drawable_width, drawable_height) = (st.last_drawable_size.0 as f32, st.last_drawable_size.1 as f32);
        for (i, texture) in overlays.iter().enumerate() {
            let (Some(texture), Some(pipeline)) = (texture, &st.overlay_pipeline) else { continue };
            let (w, h) = (texture.width() as f32, texture.height() as f32);
            let (x, y) = match i {
                // Top left
                0 => (0.0, drawable_height - h),
                // Bottom left
                1 => (0.0, 0.0),
                // Centered
                // Whole pixels, or the texture is sampled between texels and blurs
                _ => (((drawable_width - w) / 2.0).floor(), ((drawable_height - h) / 2.0).floor()),
            };
            // Convert screen space to normalized device coordinates
            let verts = get_quad(
                x / (drawable_width / 2.0) - 1.0,
                y / (drawable_height / 2.0) - 1.0,
                w / (drawable_width / 2.0),
                h / (drawable_height / 2.0),
            );
            encoder.setRenderPipelineState(pipeline);
            unsafe {
                encoder.setFragmentTexture_atIndex(Some(texture), 0);
                encoder.setVertexBytes_length_atIndex(NonNull::from(&verts).cast(), size_of_val(&verts), 0);
                encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, verts.len());
            }
        }
        encoder.endEncoding();

        // Flip to the newly rendered buffer
        command_buffer.presentDrawable(drawable.as_ref());
        command_buffer.commit();

        // Don't wait for the GPU here: the completion handler above releases the
        // texture cache references and the pixel buffer, so blocking would only
        // delay the next frame by the GPU time of this one.
    }

    fn start_display_link(&self, st: &mut RenderState, layer: &CAMetalLayer) {
        // The display link paces frames but holds each one for a display-link
        // callback and a frame of latency; V-Sync alone only needs the
        // present to land on a vblank, which displaySyncEnabled does
        if !available!(macos = 14.0)
            || st.display_link.is_some()
            || !self.frame_pacing
            || !layer.displaySyncEnabled()
            || !is_apple_silicon()
        {
            return;
        }
        let link = CAMetalDisplayLink::initWithMetalLayer(CAMetalDisplayLink::alloc(), layer);
        link.setPreferredFrameLatency(1.0);
        let fps = self.frame_rate as f32;
        link.setPreferredFrameRateRange(CAFrameRateRange::new(fps, fps, fps));
        let delegate = DisplayLinkDelegate::new(self.this.clone());
        link.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        unsafe { link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes) };
        info!("CAMetalDisplayLink started at {fps} FPS");
        st.display_link = Some((link, delegate));
    }

    fn stop_display_link(&self, st: &mut RenderState) {
        if let Some((link, _)) = st.display_link.take() {
            link.invalidate();
        }
    }

    fn render_latest_frame_on_drawable(&self, drawable: &ProtocolObject<dyn CAMetalDrawable>, target_timestamp: f64) {
        // Determine how long we can wait depending on how long our CAMetalDisplayLink
        // says we have until the next frame needs to be rendered. We will wait up to
        // half the per-frame interval for a new frame to become available.
        let wait_ms = ((target_timestamp - CACurrentMediaTime()) * 1000.0) as i64 / 2;
        if wait_ms < 0 {
            return;
        }

        // Wait for a new frame to be ready
        let latest = self.latest_unrendered_frame.lock().unwrap();
        let (mut latest, _) =
            self.frame_ready.wait_timeout_while(latest, Duration::from_millis(wait_ms as u64), |f| f.is_none()).unwrap();
        let frame = latest.take();
        drop(latest);

        // Render a frame if we got one in time
        if let Some(frame) = frame {
            // The pacer's render takes this lock; display-link frames don't go through it
            let mut st = self.state.lock().unwrap();
            autoreleasepool(|_| {
                if self.desk {
                    self.render_desk_frame(&mut st, &frame);
                } else {
                    self.render_frame_into_drawable(&mut st, &frame, drawable);
                }
            });
        }
    }
}

type Drawables = Vec<Retained<ProtocolObject<dyn CAMetalDrawable>>>;

impl MetalRenderer {
    fn render_desk_frame(&self, st: &mut RenderState, frame: &AVFrame) {
        // One draw at a time: main-thread redraws use the same state
        let mut desk = self.desk_state.lock().unwrap();
        let dump = DUMP_DESK_FRAME.lock().unwrap().take();
        if let Some(path) = dump
            && frame.format == AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as c_int
        {
            dump_frame(frame, &path);
        }
        let Some(command_buffer) = self.queue.commandBuffer() else { return };
        let Some(textures) = self.get_frame_textures(st, frame, &command_buffer) else { return };
        let result = self.render_child_windows(st, &mut desk, frame, &command_buffer, &textures, 0, None);
        command_buffer.commit();
        // Redraws use the last frame drawn; a frame held for its layout is
        // drawn when the layout comes; an unreadable one never
        match result {
            DeskResult::Drawn => {
                desk.last_frame = ref_frame(frame);
                desk.held_frame = None;
            }
            DeskResult::HeldForLayout => desk.held_frame = ref_frame(frame),
            DeskResult::Unreadable => {}
        }
    }

    fn redraw_desk_window(&self, hwnd: u64) {
        autoreleasepool(|_| {
            let mut st = self.state.lock().unwrap();
            let mut desk = self.desk_state.lock().unwrap();
            // 0: the held frame, if its layout has come now (asked under the
            // lock, so a hold decided while the layout came is not missed);
            // a window: the last drawn
            let source = if hwnd == 0 {
                let Some(held) = &desk.held_frame else { return };
                let (held_seq, layout_seq) = (read_desk_marker(held), deskwm::deskwm_layout_seq());
                let ahead = (held_seq - layout_seq) & 0xfff;
                if held_seq < 0 || layout_seq < 0 || (ahead != 0 && ahead < 2048) {
                    return;
                }
                held
            } else {
                let Some(last) = &desk.last_frame else { return };
                last
            };
            if source.format != AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as c_int {
                return;
            }
            let Some(frame) = ref_frame(source) else { return };
            let Some(command_buffer) = self.queue.commandBuffer() else { return };
            let Some(textures) = self.get_videotoolbox_textures(&frame, &command_buffer) else { return };
            let mut deferred = Vec::new();
            let result = self.render_child_windows(&mut st, &mut desk, &frame, &command_buffer, &textures, hwnd, Some(&mut deferred));
            command_buffer.commit();
            if hwnd == 0 && result == DeskResult::Drawn {
                desk.last_frame = desk.held_frame.take();
            }
            command_buffer.waitUntilScheduled();
            for drawable in deferred {
                drawable.present();
            }
        });
    }

    /// Every desk window's picture from the frame, one drawable per window, on
    /// the same command buffer. only: just that window; deferred: drawables to
    /// present after the command buffer is scheduled (a layer presenting with
    /// the main thread's transaction, in a live resize), else presented with it
    #[allow(clippy::too_many_arguments)]
    fn render_child_windows(
        &self,
        st: &mut RenderState,
        desk: &mut DeskState,
        frame: &AVFrame,
        command_buffer: &ProtocolObject<dyn MTLCommandBuffer>,
        textures: &[Retained<ProtocolObject<dyn MTLTexture>>],
        only: u64,
        deferred: Option<&mut Drawables>,
    ) -> DeskResult {
        let Some(main_layer) = &self.layer else { return DeskResult::Unreadable };
        // Which layout this frame shows: its geometry is the one to draw it with
        let frame_seq = read_desk_marker(frame);
        let layout_seq = deskwm::deskwm_layout_seq();
        if *DEBUG_RESIZE && deferred.is_none() {
            info!("desk frame#{frame_seq} layout#{layout_seq}");
        }
        // A frame whose number cannot be read (damaged by the encoder) is not
        // guessed at: windows keep what they show (but a host that keeps
        // sending unreadable numbers is drawn anyway, by time)
        if deferred.is_none() && layout_seq >= 0 {
            desk.unreadable = if frame_seq < 0 { desk.unreadable + 1 } else { 0 };
            if frame_seq < 0 && desk.unreadable < 30 {
                return DeskResult::Unreadable;
            }
        }
        if frame_seq >= 0 && layout_seq >= 0 {
            let ahead = (frame_seq - layout_seq) & 0xfff;
            if ahead != 0 && ahead < 2048 {
                // Its layout has not come yet: every window keeps what it
                // shows until it does (then this frame is drawn)
                return DeskResult::HeldForLayout;
            }
        }
        let DeskState { good, inflight, .. } = desk;
        let mut draw = DeskDraw { renderer: self, st, command_buffer, deferred, inflight, shown: Vec::new(), frame_seq, layout_seq };
        // Windows in a live resize are drawn by the main thread, in step with their size
        let mut to_main = Vec::new();
        let mut from_good = Vec::new();
        let mut seen = HashSet::new();
        for_each_desk_layer(|child| {
            let Some(layer) = (unsafe { child.metal_layer.cast::<CAMetalLayer>().as_ref() }) else { return };
            if !child.visible || child.geo_count == 0 {
                return;
            }
            let same_device = layer.device().is_some_and(|d| std::ptr::addr_eq(Retained::as_ptr(&d), Retained::as_ptr(&self.device)));
            if !same_device || layer.pixelFormat() != main_layer.pixelFormat() {
                layer.setDevice(Some(&self.device));
                layer.setPixelFormat(main_layer.pixelFormat());
                layer.setColorspace(main_layer.colorspace().as_deref());
                layer.setDisplaySyncEnabled(main_layer.displaySyncEnabled());
            }
            if only != 0 && child.hwnd != only {
                return;
            }
            // (its last good picture is kept while the main thread draws it)
            seen.insert(child.hwnd);
            if draw.deferred.is_none() && layer.presentsWithTransaction() {
                to_main.push(child.hwnd);
                return;
            }
            let size = layer.drawableSize();
            if size.width < 1.0 || size.height < 1.0 {
                return;
            }
            // The window's picture in this frame: the geometry of the layout
            // the frame shows (its newest change at or before that number);
            // without numbers, the newest geometry stamped at or before the
            // frame's capture time. None yet (a window that has just
            // appeared): nothing to draw.
            let geo = &child.geo[..(child.geo_count as usize).min(GEO_MAX)];
            let mut pick = None;
            let mut numbered = false;
            if frame_seq >= 0 {
                for (i, g) in geo.iter().enumerate().rev() {
                    numbered = numbered || g.seq >= 0;
                    if g.seq >= 0 && ((frame_seq - g.seq) & 0xfff) < 2048 {
                        pick = Some(i);
                        break;
                    }
                }
                if pick.is_none() && numbered {
                    // The window came after this frame
                    return;
                }
            }
            let mut pick = pick.unwrap_or(geo.len() - 1);
            if !numbered && frame.pts != AV_NOPTS_VALUE {
                let pts = frame.pts as u32;
                match geo.iter().rposition(|g| pts.wrapping_sub(g.ts) as i32 >= 0) {
                    Some(i) => pick = i,
                    None => return,
                }
            }
            let g = geo[pick];
            if g.w <= 0 || g.h <= 0 {
                return;
            }
            // An empty picture (DWM handed the thumbnail over blank in this
            // frame; a menu's shadow may still be there, on white only): the
            // window keeps what it shows
            if is_desk_region_blank(frame, g.x, g.y, g.w, g.h) {
                return;
            }
            // Not painted at its size yet (an app redrawing after a resize):
            // the last picture it was painted in
            if g.stable == 0 && good.contains_key(&child.hwnd) {
                from_good.push(child.hwnd);
                return;
            }
            if g.stable != 0 && frame.format == AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as c_int {
                match good.get_mut(&child.hwnd) {
                    Some((good_frame, good_geo)) => {
                        if good_frame.data[3] != frame.data[3]
                            && let Some(f) = ref_frame(frame)
                        {
                            *good_frame = f;
                        }
                        *good_geo = g;
                    }
                    None => {
                        if let Some(f) = ref_frame(frame) {
                            good.insert(child.hwnd, (f, g));
                        }
                    }
                }
            }
            draw.draw_layer(child, layer, &g, frame, textures);
        });
        // Windows waiting for their app to paint: from their own last frame
        for hwnd in from_good {
            let Some((old, geo)) = good.get(&hwnd) else { continue };
            let Some(old_textures) = self.get_videotoolbox_textures(old, command_buffer) else { continue };
            for_each_desk_layer(|child| {
                if child.hwnd == hwnd
                    && let Some(layer) = unsafe { child.metal_layer.cast::<CAMetalLayer>().as_ref() }
                {
                    draw.draw_layer(child, layer, geo, old, &old_textures);
                }
            });
        }
        // Windows gone: their pictures go too
        if only == 0 {
            good.retain(|hwnd, _| seen.contains(hwnd));
        }
        // Picture sizes go back to deskwm after the walk (it holds the layers' lock meanwhile)
        for (hwnd, w, h) in draw.shown {
            deskwm::deskwm_shown(hwnd, w, h);
        }
        for hwnd in to_main {
            DispatchQueue::main().exec_async(move || redraw_desk_window(hwnd));
        }
        DeskResult::Drawn
    }
}

struct DeskDraw<'a> {
    renderer: &'a MetalRenderer,
    st: &'a mut RenderState,
    command_buffer: &'a ProtocolObject<dyn MTLCommandBuffer>,
    deferred: Option<&'a mut Drawables>,
    inflight: &'a mut HashMap<u64, Arc<Inflight>>,
    shown: Vec<(u64, i32, i32)>,
    frame_seq: i32,
    layout_seq: i32,
}

impl DeskDraw<'_> {
    /// One window's picture from a frame (the current one, or the last one its window was painted in)
    fn draw_layer(&mut self, child: &CLayer, layer: &CAMetalLayer, g: &Geo, frame: &AVFrame, textures: &[Retained<ProtocolObject<dyn MTLTexture>>]) {
        // Never wait for a drawable: a window that is not being presented
        // (hidden, mid-animation, in Mission Control) would stall every
        // other window. Two in flight and nothing presented lately: skip.
        let inflight = self.inflight.entry(child.hwnd).or_default().clone();
        if inflight.count.load(Ordering::Relaxed) >= 2 {
            if CACurrentMediaTime() - f64::from_bits(inflight.last_presented.load(Ordering::Relaxed)) < 1.0 {
                return;
            }
            // Give it another try once a second
            inflight.count.store(0, Ordering::Relaxed);
        }
        let Some(drawable) = layer.nextDrawable() else { return };
        inflight.count.fetch_add(1, Ordering::Relaxed);
        let handler = RcBlock::new(move |_: NonNull<ProtocolObject<dyn MTLDrawable>>| {
            inflight.count.fetch_sub(1, Ordering::Relaxed);
            inflight.last_presented.store(CACurrentMediaTime().to_bits(), Ordering::Relaxed);
        });
        unsafe { drawable.addPresentedHandler(RcBlock::as_ptr(&handler)) };

        // The picture in host px (a full atlas may hold it scaled down: the
        // scale then is exactly its size there over its own)
        let atlas_scale = if g.scale > 0.0 { g.scale } else { 1.0 };
        let mut pw = if g.pw > 0 { g.pw } else { (g.w as f32 / atlas_scale).round() as i32 };
        let mut ph = if g.ph > 0 { g.ph } else { (g.h as f32 / atlas_scale).round() as i32 };
        let scale = if g.scale < 1.0 && pw > 0 { g.w as f32 / pw as f32 } else { 1.0 };
        self.shown.push((child.hwnd, pw, ph));
        let alpha = g.ax >= 0 && g.ay >= 0;
        // Mid-resize: never larger than the size last asked of the host
        // (it may already show the window smaller than this layout says)
        if child.cap_w > 0 && child.cap_h > 0 && !alpha {
            pw = pw.min(child.cap_w);
            ph = ph.min(child.cap_h);
        }
        // Drawn 1:1 against the edges it hugs; cut (never scaled) where the
        // window is smaller than the picture
        let (vw, vh) = (child.view_w.max(1), child.view_h.max(1));
        let (dw, dh) = (pw.min(vw), ph.min(vh));
        if *DEBUG_RESIZE && layer.presentsWithTransaction() {
            info!(
                "resize draw {:x} t={:.4} view={vw}x{vh} picture={pw}x{ph} {} frame#{} layout#{}",
                child.hwnd,
                CACurrentMediaTime(),
                if self.deferred.is_some() { "main" } else { "frame" },
                self.frame_seq,
                self.layout_seq
            );
        }
        let sx = g.x as f32 + if child.anchor_right { (pw - dw) as f32 * scale } else { 0.0 };
        let sy = g.y as f32 + if child.anchor_bottom { (ph - dh) as f32 * scale } else { 0.0 };
        let ox = if child.anchor_right { vw - dw } else { 0 };
        let oy = if child.anchor_bottom { vh - dh } else { 0 };
        // Opaque windows get their rounded corners here, at the Mac window's
        // own corners (in a live resize the picture may be smaller or larger
        // than it); a picture with alpha carries its own shape
        let rect = if alpha { [dw as f32, dh as f32, 0.0, 1.0] } else { [vw as f32, vh as f32, child.radius as f32, 0.0] };
        let (fw, fh) = (frame.width as f32, frame.height as f32);
        // The copy on white (alpha_scale times the size): per corner, its
        // texture coordinates minus the picture's
        let alpha_scale = if g.alpha_scale > 0.0 { g.alpha_scale } else { 1.0 };
        let white_at = |tx: f32, ty: f32| {
            if alpha {
                [(g.ax as f32 + (tx - g.x as f32) * alpha_scale - tx) / fw, (g.ay as f32 + (ty - g.y as f32) * alpha_scale - ty) / fh]
            } else {
                [0.0, 0.0]
            }
        };
        let (vwf, vhf) = (vw as f32, vh as f32);
        let mut verts = Vec::new();
        // One quad: drawable px [dx0, dx1) x [dy0, dy1) from frame px (tx0, ty0) to (tx1, ty1)
        let quad = |verts: &mut Vec<DeskVertex>, d: [f32; 4], t: [f32; 4]| {
            let [dx0, dy0, dx1, dy1] = d;
            let [tx0, ty0, tx1, ty1] = t;
            let local = if alpha { [dx0 - ox as f32, dy0 - oy as f32, dx1 - ox as f32, dy1 - oy as f32] } else { d };
            let white = [white_at(tx0, ty0), white_at(tx1, ty0), white_at(tx0, ty1), white_at(tx1, ty1)];
            push_desk_quad(verts, (vwf, vhf), d, [tx0 / fw, ty0 / fh, tx1 / fw, ty1 / fh], local, rect, white);
        };
        if alpha && g.strip_width > 0 && scale == 1.0 {
            // The copy on white only at the edges: there alpha comes from the
            // two copies, the inside is opaque. Popups never resize live: 1:1
            // against their anchors.
            let b = g.strip_width;
            let px0 = if child.anchor_right { pw - dw } else { 0 };
            let py0 = if child.anchor_bottom { ph - dh } else { 0 };
            // Part [x0, x1) x [y0, y1) of the picture; its copy on white starts
            // at (wx, wy) for picture point (rx, ry) (opaque: none)
            let mut band = |x0: i32, y0: i32, x1: i32, y1: i32, opaque: bool, wx: i32, wy: i32, rx: i32, ry: i32| {
                let (x0, x1) = (x0.max(px0), x1.min(px0 + dw));
                let (y0, y1) = (y0.max(py0), y1.min(py0 + dh));
                if x0 >= x1 || y0 >= y1 {
                    return;
                }
                let off = if opaque { [0.0, 0.0] } else { [(wx - rx - g.x) as f32 / fw, (wy - ry - g.y) as f32 / fh] };
                let d = [(ox + x0 - px0) as f32, (oy + y0 - py0) as f32, (ox + x1 - px0) as f32, (oy + y1 - py0) as f32];
                let t = [(g.x + x0) as f32 / fw, (g.y + y0) as f32 / fh, (g.x + x1) as f32 / fw, (g.y + y1) as f32 / fh];
                let local = [d[0] - ox as f32, d[1] - oy as f32, d[2] - ox as f32, d[3] - oy as f32];
                let r = if opaque { [dw as f32, dh as f32, 0.0, 0.0] } else { rect };
                push_desk_quad(&mut verts, (vwf, vhf), d, t, local, r, [off; 4]);
            };
            band(0, 0, pw, b, false, g.strips[0], g.strips[1], 0, 0);
            band(0, ph - b, pw, ph, false, g.strips[2], g.strips[3], 0, ph - b);
            band(0, b, b, ph - b, false, g.strips[4], g.strips[5], 0, b);
            band(pw - b, b, pw, ph - b, false, g.strips[6], g.strips[7], pw - b, b);
            band(b, b, pw - b, ph - b, true, 0, 0, 0, 0);
        } else if alpha {
            // Popups never resize live: 1:1 against their anchors
            let d = [ox as f32, oy as f32, (ox + dw) as f32, (oy + dh) as f32];
            quad(&mut verts, d, [sx, sy, sx + dw as f32 * scale, sy + dh as f32 * scale]);
        } else {
            // Opaque windows: the picture keeps both edges where the window
            // has them. Its last 320 px (caption buttons, scroll bar) stay
            // against the right edge, its last 120 px (status bar) against the
            // bottom; a window smaller than its picture (the host has not drawn
            // the new size yet) loses the difference in the middle, a larger
            // one gets the middle stretched there.
            let (xs, ys) = (get_desk_segments(pw, vw, 320), get_desk_segments(ph, vh, 120));
            // Part [x0, x1) x [y0, y1) of the picture, at (ax, ay) in the frame, sc frame px per picture px
            let mut region = |x0: i32, y0: i32, x1: i32, y1: i32, ax: f32, ay: f32, sc: f32| {
                for gx in &xs {
                    let (a0, a1) = (x0.max(gx.s0), x1.min(gx.s1));
                    if a0 >= a1 {
                        continue;
                    }
                    let stretch_x = gx.s1 - gx.s0 != gx.d1 - gx.d0;
                    let (dx0, dx1) = if stretch_x { (gx.d0, gx.d1) } else { (gx.d0 + (a0 - gx.s0), gx.d0 + (a1 - gx.s0)) };
                    let tx0 = if stretch_x { ax + (a0 as f32 + 0.5 - x0 as f32) * sc } else { ax + (a0 - x0) as f32 * sc };
                    let tx1 = if stretch_x { tx0 } else { ax + (a1 - x0) as f32 * sc };
                    for gy in &ys {
                        let (b0, b1) = (y0.max(gy.s0), y1.min(gy.s1));
                        if b0 >= b1 {
                            continue;
                        }
                        let stretch_y = gy.s1 - gy.s0 != gy.d1 - gy.d0;
                        let (dy0, dy1) = if stretch_y { (gy.d0, gy.d1) } else { (gy.d0 + (b0 - gy.s0), gy.d0 + (b1 - gy.s0)) };
                        let ty0 = if stretch_y { ay + (b0 as f32 + 0.5 - y0 as f32) * sc } else { ay + (b0 - y0) as f32 * sc };
                        let ty1 = if stretch_y { ty0 } else { ay + (b1 - y0) as f32 * sc };
                        quad(&mut verts, [dx0 as f32, dy0 as f32, dx1 as f32, dy1 as f32], [tx0, ty0, tx1, ty1]);
                    }
                }
            };
            region(0, 0, pw, ph, g.x as f32, g.y as f32, scale);
            // The parts the user sees, 1:1 over the smaller picture
            for p in &g.pieces[..(g.piece_count as usize).min(PIECE_MAX)] {
                region(p.x, p.y, p.x + p.w, p.y + p.h, p.ax as f32, p.ay as f32, 1.0);
            }
        }

        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setTexture(Some(&drawable.texture()));
        attachment.setLoadAction(MTLLoadAction::Clear);
        attachment.setClearColor(MTLClearColor { red: 0.0, green: 0.0, blue: 0.0, alpha: 0.0 });
        attachment.setStoreAction(MTLStoreAction::Store);
        let Some(encoder) = self.command_buffer.renderCommandEncoderWithDescriptor(&pass) else { return };
        let vertex_buffer = NonNull::new(verts.as_mut_ptr()).filter(|_| !verts.is_empty()).and_then(|bytes| unsafe {
            self.renderer.device.newBufferWithBytes_length_options(bytes.cast(), size_of_val(verts.as_slice()), MTLResourceOptions::StorageModeShared)
        });
        if let (Some(pipeline), Some(vertex_buffer)) = (&self.st.video_pipeline, &vertex_buffer) {
            encoder.setRenderPipelineState(pipeline);
            for (i, texture) in textures.iter().enumerate() {
                unsafe { encoder.setFragmentTexture_atIndex(Some(texture), i) };
            }
            unsafe {
                encoder.setFragmentBuffer_offset_atIndex(self.st.csc_params.as_deref(), 0, 0);
                encoder.setVertexBuffer_offset_atIndex(Some(vertex_buffer), 0, 0);
                encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, verts.len());
            }
        }
        encoder.endEncoding();
        match &mut self.deferred {
            Some(deferred) if layer.presentsWithTransaction() => deferred.push(drawable),
            _ => self.command_buffer.presentDrawable(drawable.as_ref()),
        }
    }
}

/// Window px [d0, d1) shows picture px [s0, s1) (one column, stretched, when the sizes differ)
struct DeskSegment {
    d0: i32,
    d1: i32,
    s0: i32,
    s1: i32,
}

/// A picture of `p` px in a window of `v`: the last `most` px stay against the far edge
fn get_desk_segments(p: i32, v: i32, most: i32) -> Vec<DeskSegment> {
    if p == v {
        return vec![DeskSegment { d0: 0, d1: v, s0: 0, s1: p }];
    }
    let s = most.min(p.min(v) / 3).max(0);
    let segments = if v > p {
        vec![
            DeskSegment { d0: 0, d1: p - s, s0: 0, s1: p - s },
            DeskSegment { d0: p - s, d1: v - s, s0: (p - s - 1).max(0), s1: (p - s).max(1) },
            DeskSegment { d0: v - s, d1: v, s0: p - s, s1: p },
        ]
    } else {
        vec![DeskSegment { d0: 0, d1: v - s, s0: 0, s1: v - s }, DeskSegment { d0: v - s, d1: v, s0: p - s, s1: p }]
    };
    segments.into_iter().filter(|g| g.d1 > g.d0 && g.s1 > g.s0).collect()
}

/// Two triangles: drawable px d (x0, y0, x1, y1) in a view of `view` px, texture
/// coordinates uv, local px, the shape rect and the copy on white's offsets
/// at the corners (top left, top right, bottom left, bottom right)
fn push_desk_quad(verts: &mut Vec<DeskVertex>, view: (f32, f32), d: [f32; 4], uv: [f32; 4], local: [f32; 4], rect: [f32; 4], white: [[f32; 2]; 4]) {
    let (xl, xr) = (-1.0 + 2.0 * d[0] / view.0, -1.0 + 2.0 * d[2] / view.0);
    let (yt, yb) = (1.0 - 2.0 * d[1] / view.1, 1.0 - 2.0 * d[3] / view.1);
    let [u0, v0, u1, v1] = uv;
    let [lx0, ly0, lx1, ly1] = local;
    let [w00, w10, w01, w11] = white;
    let vertex = |x, y, u, v, lx, ly, white_offset| DeskVertex { position: [x, y, 0.0, 1.0], tex_coord: [u, v], local: [lx, ly], rect, white_offset };
    let bottom_right = vertex(xr, yb, u1, v1, lx1, ly1, w11);
    let top_left = vertex(xl, yt, u0, v0, lx0, ly0, w00);
    verts.extend([
        vertex(xl, yb, u0, v1, lx0, ly1, w01),
        top_left,
        bottom_right,
        bottom_right,
        top_left,
        vertex(xr, yt, u1, v0, lx1, ly0, w10),
    ]);
}

/// Every desk window's layer, from deskwm, under its lock
fn for_each_desk_layer<F: FnMut(&CLayer)>(mut f: F) {
    extern "C" fn call<F: FnMut(&CLayer)>(ctx: *mut c_void, layer: *const CLayer) {
        unsafe { (*ctx.cast::<F>())(&*layer) }
    }
    unsafe { deskwm::deskwm_for_each_layer(Some(call::<F>), (&mut f as *mut F).cast()) };
}

/// A new reference to the frame's buffers
fn ref_frame(frame: &AVFrame) -> Option<Frame> {
    let new = Frame::alloc()?;
    (unsafe { av_frame_ref(new.as_ptr(), frame) } >= 0).then_some(new)
}

/// The frame's luma plane, locked for reading: (base, bytes per row, width,
/// height, 16-bit samples, full range)
fn with_luma_plane<R>(frame: &AVFrame, f: impl FnOnce(*const u8, usize, i32, i32, bool, bool) -> R) -> Option<R> {
    if frame.format != AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as c_int {
        return None;
    }
    let pix_buf = get_pixel_buffer(frame);
    if !CVPixelBufferIsPlanar(pix_buf) || unsafe { CVPixelBufferLockBaseAddress(pix_buf, CVPixelBufferLockFlags::ReadOnly) } != kCVReturnSuccess {
        return None;
    }
    let format = CVPixelBufferGetPixelFormatType(pix_buf);
    let wide = [kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange, kCVPixelFormatType_420YpCbCr10BiPlanarFullRange].contains(&format);
    let full = [kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, kCVPixelFormatType_420YpCbCr10BiPlanarFullRange].contains(&format);
    let base = CVPixelBufferGetBaseAddressOfPlane(pix_buf, 0).cast::<u8>().cast_const();
    let result = (!base.is_null()).then(|| {
        f(
            base,
            CVPixelBufferGetBytesPerRowOfPlane(pix_buf, 0),
            CVPixelBufferGetWidthOfPlane(pix_buf, 0) as i32,
            CVPixelBufferGetHeightOfPlane(pix_buf, 0) as i32,
            wide,
            full,
        )
    });
    unsafe { CVPixelBufferUnlockBaseAddress(pix_buf, CVPixelBufferLockFlags::ReadOnly) };
    result
}

/// # Safety
/// `row` holds sample `x`
unsafe fn read_luma(row: *const u8, x: usize, wide: bool) -> u32 {
    unsafe { if wide { (row.cast::<u16>().add(x).read_unaligned() >> 8) as u32 } else { *row.add(x) as u32 } }
}

/// A desk frame carries the number of the layout it shows, in the atlas'
/// bottom rows: 16 blocks of 16 px, black or white, 12 bits of sequence and a
/// 4-bit check (its bit count). -1 when it is not there (or not readable).
fn read_desk_marker(frame: &AVFrame) -> i32 {
    if frame.width < 256 || frame.height < 8 {
        return -1;
    }
    let code = with_luma_plane(frame, |base, stride, _, _, wide, _| {
        let row = unsafe { base.add(stride * (frame.height - 4) as usize) };
        (0..16).filter(|i| unsafe { read_luma(row, i * 16 + 8, wide) } > 128).fold(0i32, |code, i| code | 1 << i)
    });
    let Some(code) = code else { return -1 };
    let seq = code & 0xfff;
    // The check is the inverted bit count (blank never reads as a number)
    if (code >> 12) & 0xf == !(seq.count_ones() as i32) & 0xf { seq } else { -1 }
}

/// Is a picture in the frame blank: every sample of (x, y, w, h) black? DWM
/// thumbnails of composition-based apps come out empty for a frame now and
/// then (a menu opening or closing); a real window has a lighter title bar,
/// border, background or text somewhere among the samples.
fn is_desk_region_blank(frame: &AVFrame, x: i32, y: i32, w: i32, h: i32) -> bool {
    if w <= 4 || h <= 4 {
        return false;
    }
    with_luma_plane(frame, |base, stride, fw, fh, wide, full| {
        let black = if full { 4 } else { 20 };
        // A 9x9 grid plus a row through the title bar, inset from the edges
        (0..10).all(|j| {
            (0..9).all(|i| {
                let px = (x + 2 + (w - 4) * i / 8).clamp(0, fw - 1);
                let py = (if j < 9 { y + 2 + (h - 4) * j / 8 } else { y + (h - 1).min(12) }).clamp(0, fh - 1);
                unsafe { read_luma(base.add(stride * py as usize), px as usize, wide) <= black }
            })
        })
    })
    .unwrap_or(false)
}

fn dump_frame(frame: &AVFrame, path: &str) {
    let image = unsafe { CIImage::imageWithCVPixelBuffer(get_pixel_buffer(frame)) };
    let url = NSURL::fileURLWithPath(&NSString::from_str(path));
    let Some(rgb) = CGColorSpace::new_device_rgb() else { return };
    let written = unsafe {
        CIContext::context().writePNGRepresentationOfImage_toURL_format_colorSpace_options_error(&image, &url, kCIFormatRGBA8, &rgb, &NSDictionary::new())
    };
    if let Err(e) = written {
        warn!("Desk frame dump to {path} failed: {}", e.localizedDescription());
    }
}

impl Renderer for MetalRenderer {
    fn get_type(&self) -> RendererType {
        RendererType::VtMetal
    }

    fn prepare_decoder_context(&self, ctx: &mut AVCodecContext) -> bool {
        if self.hw_accel {
            ctx.hw_device_ctx = unsafe { av_buffer_ref(self.hw_context) };
        }
        info!("Using Metal renderer with {} decoding", if self.hw_accel { "hardware" } else { "software" });
        true
    }

    fn render_frame(&self, frame: &mut Frame) {
        let Some(layer) = &self.layer else { return };
        autoreleasepool(|_| {
            let mut st = self.state.lock().unwrap();
            // Handle changes to the frame's colorspace from last time we rendered,
            // and changes to the video size or drawable size
            // Desk mode: the SDL window shows nothing, there is no video region
            if !self.update_color_space_for_frame(&mut st, layer, frame)
                || (!self.desk && !self.update_video_region_size_for_frame(&mut st, frame))
            {
                // Trigger the main thread to recreate the decoder
                push_render_device_reset();
                return;
            }

            // Start the display link if necessary
            self.start_display_link(&mut st, layer);

            if st.display_link.is_some() {
                // Move the buffers into a new AVFrame, replace any existing unrendered
                // frame with this new one and signal the CAMetalDisplayLink callback
                let Some(new_frame) = Frame::alloc() else { return };
                unsafe { av_frame_move_ref(new_frame.as_ptr(), frame.as_ptr()) };
                let old_frame = self.latest_unrendered_frame.lock().unwrap().replace(new_frame);
                self.frame_ready.notify_one();
                drop(old_frame);
            } else if self.desk {
                self.render_desk_frame(&mut st, frame);
            } else if let Some(drawable) = layer.nextDrawable() {
                // Render to the next drawable right now when CAMetalDisplayLink is not in use
                self.render_frame_into_drawable(&mut st, frame, &drawable);
            }
        });
    }

    fn test_render_frame(&self, frame: &AVFrame) -> bool {
        // Test that we can actually create Metal textures from the CVPixelBufferRef;
        // mapping software frames should always work
        frame.format != AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as c_int
            || autoreleasepool(|_| self.create_textures_from_frame(frame).is_some())
    }

    fn get_decoder_capabilities(&self) -> c_int {
        CAPABILITY_REFERENCE_FRAME_INVALIDATION_HEVC | CAPABILITY_REFERENCE_FRAME_INVALIDATION_AV1
    }

    fn is_pixel_format_supported(&self, video_format: i32, format: AVPixelFormat) -> bool {
        if format == AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX {
            // VideoToolbox frames are always supported
            return true;
        }
        if self.hw_accel {
            return false;
        }
        // Otherwise it's supported if we can map it
        let Some(desc) = (unsafe { av_pix_fmt_desc_get(format).as_ref() }) else { return false };
        let planes = unsafe { av_pix_fmt_count_planes(format) };
        let chroma_shift = if video_format & VIDEO_FORMAT_MASK_YUV444 != 0 { 0 } else { 1 };
        (planes == 2 || planes == 3)
            && desc.comp[0].depth == if video_format & VIDEO_FORMAT_MASK_10BIT != 0 { 10 } else { 8 }
            && desc.log2_chroma_w == chroma_shift
            && desc.log2_chroma_h == chroma_shift
    }

    fn set_hdr_mode(&self, enabled: bool) {
        let mut st = self.state.lock().unwrap();
        st.hdr = HdrMetadata::get(enabled);
        st.hdr_changed = true;
    }

    fn notify_overlay_updated(&self, kind: OverlayType) {
        let texture = overlay::get_surface(kind).and_then(|surface| {
            autoreleasepool(|_| {
                // Create a texture to hold our pixel data
                let desc = unsafe {
                    MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                        MTLPixelFormat::BGRA8Unorm,
                        surface.width,
                        surface.height,
                        false,
                    )
                };
                desc.setCpuCacheMode(MTLCPUCacheMode::WriteCombined);
                desc.setStorageMode(MTLStorageMode::Managed);
                desc.setUsage(MTLTextureUsage::ShaderRead);
                let texture = self.device.newTextureWithDescriptor(&desc)?;
                // Load the pixel data into the new texture
                let region = MTLRegion {
                    origin: MTLOrigin { x: 0, y: 0, z: 0 },
                    size: MTLSize { width: surface.width, height: surface.height, depth: 1 },
                };
                let pixels = NonNull::new(surface.pixels.as_ptr().cast_mut())?;
                unsafe { texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, pixels.cast(), surface.pitch) };
                Some(texture)
            })
        });
        self.overlays.lock().unwrap()[kind as usize] = texture;
    }
}

impl Drop for MetalRenderer {
    fn drop(&mut self) {
        let st = self.state.get_mut().unwrap();
        if let Some((link, _)) = st.display_link.take() {
            link.invalidate();
        }
        unsafe {
            av_buffer_unref(&mut self.hw_context);
            if !self.view.is_null() {
                SDL_Metal_DestroyView(self.view);
            }
        }
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "SloplightDisplayLinkDelegate"]
    #[ivars = Weak<MetalRenderer>]
    struct DisplayLinkDelegate;

    unsafe impl NSObjectProtocol for DisplayLinkDelegate {}

    unsafe impl CAMetalDisplayLinkDelegate for DisplayLinkDelegate {
        #[unsafe(method(metalDisplayLink:needsUpdate:))]
        fn metal_display_link_needs_update(&self, _link: &CAMetalDisplayLink, update: &CAMetalDisplayLinkUpdate) {
            if let Some(renderer) = self.ivars().upgrade() {
                renderer.render_latest_frame_on_drawable(&update.drawable(), update.targetTimestamp());
            }
        }
    }
);

impl DisplayLinkDelegate {
    fn new(renderer: Weak<MetalRenderer>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(renderer);
        unsafe { msg_send![super(this), init] }
    }
}

fn get_quad(x: f32, y: f32, w: f32, h: f32) -> [Vertex; 4] {
    [
        Vertex { position: [x, y, 0.0, 1.0], tex_coord: [0.0, 1.0] },
        Vertex { position: [x, y + h, 0.0, 1.0], tex_coord: [0.0, 0.0] },
        Vertex { position: [x + w, y, 0.0, 1.0], tex_coord: [1.0, 1.0] },
        Vertex { position: [x + w, y + h, 0.0, 1.0], tex_coord: [1.0, 0.0] },
    ]
}

fn get_pixel_buffer(frame: &AVFrame) -> &CVPixelBuffer {
    unsafe { &*frame.data[3].cast::<CVPixelBuffer>() }
}

fn get_frame_plane_count(frame: &AVFrame) -> usize {
    if frame.format == AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as c_int {
        CVPixelBufferGetPlaneCount(get_pixel_buffer(frame))
    } else {
        unsafe { av_pix_fmt_count_planes(std::mem::transmute::<c_int, AVPixelFormat>(frame.format)) }.max(0) as usize
    }
}

fn get_frame_sw_pixel_format(frame: &AVFrame) -> AVPixelFormat {
    // For hwaccel formats, we want to get the real underlying format
    match unsafe { frame.hw_frames_ctx.as_ref() } {
        Some(ctx) => unsafe { (*(*ctx).data.cast::<AVHWFramesContext>()).sw_format },
        None => unsafe { std::mem::transmute::<c_int, AVPixelFormat>(frame.format) },
    }
}

fn get_frame_bits_per_channel(frame: &AVFrame) -> c_int {
    // This assumes plane 0 is exclusively the Y component
    unsafe { av_pix_fmt_desc_get(get_frame_sw_pixel_format(frame)).as_ref() }.map_or(8, |d| d.comp[0].depth)
}

fn get_bitness_scale_factor(frame: &AVFrame) -> f32 {
    // VideoToolbox frames never require scaling
    if frame.format == AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as c_int {
        return 1.0;
    }
    // This assumes plane 0 is exclusively the Y component
    unsafe { av_pix_fmt_desc_get(get_frame_sw_pixel_format(frame)).as_ref() }
        .map_or(1.0, |d| 2f32.powi(d.comp[0].step * 8 - d.comp[0].depth))
}

fn is_frame_full_range(frame: &AVFrame) -> bool {
    match frame.color_range {
        AVColorRange::AVCOL_RANGE_JPEG => true,
        AVColorRange::AVCOL_RANGE_MPEG => false,
        // If the color range is not populated, assume the encoder
        // is sending the color range that we requested.
        _ => true,
    }
}

fn get_frame_premultiplied_csc_constants(frame: &AVFrame) -> ([f32; 9], [f32; 3]) {
    let full_range = is_frame_full_range(frame);
    let bits = get_frame_bits_per_channel(frame);
    let channel_range = (1 << bits) as f64;
    let y_min = if full_range { 0.0 } else { (16 << (bits - 8)) as f64 };
    let y_max = if full_range { channel_range - 1.0 } else { (235 << (bits - 8)) as f64 };
    let y_scale = (channel_range - 1.0) / (y_max - y_min);
    let uv_min = if full_range { 0.0 } else { (16 << (bits - 8)) as f64 };
    let uv_max = if full_range { channel_range - 1.0 } else { (240 << (bits - 8)) as f64 };
    let uv_scale = (channel_range - 1.0) / (uv_max - uv_min);

    let offsets = [
        (y_min / (channel_range - 1.0)) as f32,
        (channel_range / 2.0 / (channel_range - 1.0)) as f32,
        (channel_range / 2.0 / (channel_range - 1.0)) as f32,
    ];

    // Start with the standard full range color matrix
    let mut matrix = match get_frame_colorspace(frame, COLORSPACE_REC_601) {
        COLORSPACE_REC_709 => [1.0, 1.0, 1.0, 0.0, -0.1873, 1.8556, 1.5748, -0.4681, 0.0],
        COLORSPACE_REC_2020 => [1.0, 1.0, 1.0, 0.0, -0.1646, 1.8814, 1.4746, -0.5714, 0.0],
        _ => [1.0, 1.0, 1.0, 0.0, -0.3441, 1.7720, 1.4020, -0.7141, 0.0],
    };

    // Scale the color matrix according to the color range
    for (i, value) in matrix.iter_mut().enumerate() {
        *value = (*value as f64 * if i < 3 { y_scale } else { uv_scale }) as f32;
    }
    (matrix, offsets)
}

fn get_frame_chroma_cositing_offsets(frame: &AVFrame) -> [f32; 2] {
    let Some(desc) = (unsafe { av_pix_fmt_desc_get(get_frame_sw_pixel_format(frame)).as_ref() }) else {
        return [0.0, 0.0];
    };
    let [x, y] = match frame.chroma_location {
        AVChromaLocation::AVCHROMA_LOC_CENTER => [0.0, 0.0],
        AVChromaLocation::AVCHROMA_LOC_TOPLEFT => [0.5, 0.5],
        AVChromaLocation::AVCHROMA_LOC_TOP => [0.0, 0.5],
        AVChromaLocation::AVCHROMA_LOC_BOTTOMLEFT => [0.5, -0.5],
        AVChromaLocation::AVCHROMA_LOC_BOTTOM => [0.0, -0.5],
        _ => [0.5, 0.0],
    };
    // Force the offsets to 0 if chroma is not subsampled in that dimension
    [if desc.log2_chroma_w == 0 { 0.0 } else { x }, if desc.log2_chroma_h == 0 { 0.0 } else { y }]
}
