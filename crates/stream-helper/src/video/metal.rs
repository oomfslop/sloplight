use std::ffi::{c_int, c_void};
use std::ptr::{NonNull, null, null_mut};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

use block2::RcBlock;
use ffmpeg_sys_next::*;
use moonlight_common::*;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, available, define_class, msg_send};
use objc2_core_foundation::{CFData, CFDictionary, CFNumber, CFRetained, CFType};
use objc2_core_graphics::{CGColorSpace, kCGColorSpaceITUR_709, kCGColorSpaceITUR_2020, kCGColorSpaceITUR_2100_PQ, kCGColorSpaceSRGB};
use objc2_core_video::*;
use objc2_foundation::{NSData, NSRunLoop, NSRunLoopCommonModes, NSString};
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
                // ponytail: desk mode (app windows) is ported with deskwm; it makes this layer
                // non-opaque, draws nothing in it and renders the desk windows' own layers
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

            Ok(Arc::new_cyclic(|this| MetalRenderer {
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
            }))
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
        desc.setVertexFunction(self.get_function("vs_draw").as_deref());
        desc.setFragmentFunction(self.get_function(if planes == 2 { "ps_draw_biplanar" } else { "ps_draw_triplanar" }).as_deref());
        let attachment = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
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
        let slot = &mut st.sw_textures[plane];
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

    fn render_frame_into_drawable(&self, st: &mut RenderState, frame: &AVFrame, drawable: &ProtocolObject<dyn CAMetalDrawable>) {
        let planes = get_frame_plane_count(frame);
        let mut textures: Vec<Retained<ProtocolObject<dyn MTLTexture>>> = Vec::with_capacity(planes);
        let Some(command_buffer) = self.queue.commandBuffer() else { return };
        if frame.format == AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as c_int {
            let Some(cv_textures) = self.create_textures_from_frame(frame) else { return };
            textures.extend(cv_textures.iter().filter_map(|t| CVMetalTextureGetTexture(t)));
            // Free textures after completion of rendering per CVMetalTextureCache requirements,
            // and keep the decoded pixel buffer alive until the GPU has read it, since
            // we don't block on command buffer completion below.
            let pix_buf = unsafe { CFRetained::retain(NonNull::from(get_pixel_buffer(frame))) };
            let keep = (cv_textures, pix_buf);
            let handler = RcBlock::new(move |_: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                let _ = &keep;
            });
            unsafe { command_buffer.addCompletedHandler(RcBlock::as_ptr(&handler)) };
        } else {
            for plane in 0..planes {
                let Some(texture) = self.map_plane_for_software_frame(st, frame, plane) else { return };
                textures.push(texture);
            }
        }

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
            autoreleasepool(|_| self.render_frame_into_drawable(&mut st, &frame, drawable));
        }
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
            if !self.update_color_space_for_frame(&mut st, layer, frame) || !self.update_video_region_size_for_frame(&mut st, frame) {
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
