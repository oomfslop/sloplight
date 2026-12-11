use std::ffi::c_int;
use std::ptr::{NonNull, null, null_mut};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use block2::RcBlock;
use ffmpeg_sys_next::*;
use moonlight_common::*;
use objc2::rc::{Retained, autoreleasepool};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send};
use dispatch2::{DispatchQueue, MainThreadBound};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSColor, NSFont, NSTextAlignment, NSTextField, NSView, NSWindow};
use objc2_av_foundation::{
    AVLayerVideoGravityResizeAspect, AVQueuedSampleBufferRenderingStatus, AVSampleBufferDisplayLayer,
};
use objc2_core_foundation::{CFRetained, CFString, CFType, CGPoint};
use objc2_core_graphics::{CGColorSpace, kCGColorSpaceITUR_709, kCGColorSpaceITUR_2020, kCGColorSpaceITUR_2100_PQ, kCGColorSpaceSRGB};
use objc2_core_media::{
    CMClock, CMSampleBuffer, CMSampleTimingInfo, CMVideoFormatDescription,
    CMVideoFormatDescriptionCreateForImageBuffer, CMVideoFormatDescriptionMatchesImageBuffer, kCMTimeInvalid,
};
use objc2_core_video::*;
use objc2_foundation::{NSNumber, NSPoint, NSString};
use objc2_metal::MTLCreateSystemDefaultDevice;
use sdl3_sys::everything::*;

use super::vt::{HdrMetadata, check_decoder_capabilities, is_apple_silicon};
use super::*;
use crate::overlay::{self, OverlayType};

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "SloplightVTView"]
    struct VtView;

    impl VtView {
        #[unsafe(method(hitTest:))]
        fn hit_test(&self, _point: NSPoint) -> *mut NSView {
            null_mut()
        }
    }
);

#[derive(Default)]
struct Vsync {
    passed: Mutex<bool>,
    signal: Condvar,
}

struct LayerState {
    format_desc: Option<CFRetained<CMVideoFormatDescription>>,
    last_colorspace: c_int,
    color_space: Option<CFRetained<CGColorSpace>>,
    hdr: HdrMetadata,
}

pub struct SampleLayerRenderer {
    hw_context: *mut AVBufferRef,
    view: Option<Retained<NSView>>,
    layer: Option<Retained<AVSampleBufferDisplayLayer>>,
    display_link: Option<CFRetained<CVDisplayLink>>,
    vsync: Arc<Vsync>,
    state: Mutex<LayerState>,
    /// Indexed by `OverlayType`
    overlay_text_fields: Option<Arc<MainThreadBound<[Retained<NSTextField>; 3]>>>,
}

// SAFETY: the view is only touched on the main thread (creation and destruction), and
// AVSampleBufferDisplayLayer takes samples from any thread
unsafe impl Send for SampleLayerRenderer {}
unsafe impl Sync for SampleLayerRenderer {}

impl SampleLayerRenderer {
    pub fn new(params: &DecoderParams) -> Result<Arc<SampleLayerRenderer>, InitFailure> {
        autoreleasepool(|_| {
            let Some(device) = MTLCreateSystemDefaultDevice() else { return Err(InitFailure::Unknown) };
            if !check_decoder_capabilities(&device, params.video_format) {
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
            let mut renderer = SampleLayerRenderer {
                hw_context,
                view: None,
                layer: None,
                display_link: None,
                vsync: Default::default(),
                state: Mutex::new(LayerState { format_desc: None, last_colorspace: -1, color_space: None, hdr: Default::default() }),
                overlay_text_fields: None,
            };
            if !params.test_only && !renderer.create_view(params) {
                return Err(InitFailure::Unknown);
            }
            Ok(Arc::new(renderer))
        })
    }

    fn create_view(&mut self, params: &DecoderParams) -> bool {
        let Some(mtm) = MainThreadMarker::new() else { return false };
        let ns_window = unsafe {
            SDL_GetPointerProperty(SDL_GetWindowProperties(params.window), SDL_PROP_WINDOW_COCOA_WINDOW_POINTER, null_mut())
        };
        let Some(window) = (unsafe { ns_window.cast::<NSWindow>().as_ref() }) else {
            warn!("The window has no NSWindow: {}", crate::session::get_sdl_error());
            return false;
        };

        // SDL adds its own content view to listen for events.
        // We need to add a subview for our display layer.
        let Some(content_view) = window.contentView() else { return false };
        let bounds = content_view.bounds();
        let view: Retained<VtView> = unsafe { msg_send![super(VtView::alloc(mtm).set_ivars(())), initWithFrame: bounds] };
        let view = Retained::into_super(view);
        view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);

        let layer = unsafe { AVSampleBufferDisplayLayer::new() };
        layer.setBounds(view.bounds());
        layer.setPosition(CGPoint { x: view.bounds().size.width / 2.0, y: view.bounds().size.height / 2.0 });
        unsafe { layer.setVideoGravity(AVLayerVideoGravityResizeAspect.unwrap()) };
        layer.setOpaque(true);

        // This workaround prevents the image from going through processing that causes some
        // color artifacts in some cases. HDR seems to be okay without this, so we'll exclude
        // it out of caution. The artifacts seem to be far more significant on M1 Macs and
        // the workaround can cause performance regressions on Intel Macs, so only use this
        // on Apple silicon.
        //
        // https://github.com/moonlight-stream/moonlight-qt/issues/493
        // https://github.com/moonlight-stream/moonlight-qt/issues/722
        if is_apple_silicon() && params.video_format & VIDEO_FORMAT_MASK_10BIT == 0 {
            info!("Using layer rasterization workaround");
            match window.screen() {
                Some(screen) => {
                    layer.setShouldRasterize(true);
                    layer.setRasterizationScale(screen.backingScaleFactor());
                }
                None => warn!("Unable to rasterize layer due to missing NSScreen"),
            }
        }

        // Create a layer-hosted view by setting the layer before wantsLayer
        // This avoids us having to add our AVSampleBufferDisplayLayer as a
        // sublayer of a layer-backed view which leaves a useless layer in
        // the middle.
        view.setLayer(Some(&layer));
        view.setWantsLayer(true);
        content_view.addSubview(&view);

        let text_fields = OverlayType::ALL.map(|kind| {
            let field = NSTextField::initWithFrame(NSTextField::alloc(mtm), view.bounds());
            field.setBezeled(false);
            field.setDrawsBackground(false);
            field.setEditable(false);
            field.setSelectable(false);
            field.setAlignment(match kind {
                OverlayType::Debug => NSTextAlignment::Left,
                OverlayType::StatusUpdate => NSTextAlignment::Right,
                OverlayType::QuickMenu => NSTextAlignment::Center,
            });
            let color = kind.get_color();
            let [r, g, b, a] = [color.r, color.g, color.b, color.a].map(|c| c as f64 / 255.0);
            field.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, a)));
            field.setFont(Some(&NSFont::messageFontOfSize(kind.get_font_size() as f64)));
            field.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
            field.setHidden(true);
            view.addSubview(&field);
            field
        });
        self.overlay_text_fields = Some(Arc::new(MainThreadBound::new(text_fields, mtm)));
        self.view = Some(view);
        self.layer = Some(layer);

        if params.enable_frame_pacing {
            return self.initialize_vsync_callback(window);
        }
        true
    }

    fn initialize_vsync_callback(&mut self, window: &NSWindow) -> bool {
        let mut link = null_mut();
        let status = match window.screen() {
            None => {
                // Window not visible on any display, so use a
                // CVDisplayLink that can work with all active displays.
                // When we become visible, we'll recreate ourselves
                // and associate with the new screen.
                warn!("NSWindow is not visible on any display");
                unsafe { CVDisplayLink::create_with_active_cg_displays(NonNull::from(&mut link)) }
            }
            Some(screen) => {
                let id = screen.deviceDescription().objectForKey(&NSString::from_str("NSScreenNumber"));
                let display_id = id.and_then(|id| id.downcast::<NSNumber>().ok()).map_or(0, |n| n.unsignedIntValue());
                info!("NSWindow on display: {display_id:x}");
                unsafe { CVDisplayLink::create_with_cg_display(display_id, NonNull::from(&mut link)) }
            }
        };
        let Some(link) = NonNull::new(link).filter(|_| status == kCVReturnSuccess) else {
            error!("Failed to create CVDisplayLink: {status}");
            return false;
        };
        let link = unsafe { CFRetained::from_raw(link) };

        let vsync = self.vsync.clone();
        let handler = RcBlock::new(move |_, _, _, _, _| {
            *vsync.passed.lock().unwrap() = true;
            vsync.signal.notify_one();
            kCVReturnSuccess
        });
        let status = unsafe { link.set_output_handler(RcBlock::as_ptr(&handler)) };
        if status != kCVReturnSuccess {
            error!("CVDisplayLinkSetOutputHandler() failed: {status}");
            return false;
        }
        let status = link.start();
        self.display_link = Some(link);
        if status != kCVReturnSuccess {
            error!("CVDisplayLinkStart() failed: {status}");
            return false;
        }
        true
    }
}

impl Renderer for SampleLayerRenderer {
    fn get_type(&self) -> RendererType {
        RendererType::VtSampleLayer
    }

    fn prepare_decoder_context(&self, ctx: &mut AVCodecContext) -> bool {
        ctx.hw_device_ctx = unsafe { av_buffer_ref(self.hw_context) };
        info!("Using VideoToolbox AVSampleBufferDisplayLayer renderer");
        true
    }

    fn wait_to_render(&self) {
        if self.display_link.is_none() {
            return;
        }
        // Vsync is enabled, so wait for a swap before returning
        let passed = self.vsync.passed.lock().unwrap();
        let (mut passed, timeout) =
            self.vsync.signal.wait_timeout_while(passed, Duration::from_millis(100), |passed| !*passed).unwrap();
        if timeout.timed_out() {
            warn!("V-sync wait timed out after 100 ms");
        }
        *passed = false;
    }

    fn render_frame(&self, frame: &mut Frame) {
        let Some(layer) = &self.layer else { return };
        autoreleasepool(|_| {
            let mut st = self.state.lock().unwrap();
            if unsafe { layer.status() } == AVQueuedSampleBufferRenderingStatus::Failed {
                warn!("Resetting failed AVSampleBufferDisplay layer");
                // Trigger the main thread to recreate the decoder
                push_render_device_reset();
                return;
            }
            let pix_buf = unsafe { &*frame.data[3].cast::<CVPixelBuffer>() };

            // FFmpeg 5.0+ sets the CVPixelBuffer attachments properly now, so we don't have to
            // fix them up ourselves (except CGColorSpace and PAR attachments).

            // The VideoToolbox decoder attaches pixel aspect ratio information to the CVPixelBuffer
            // which will rescale the video stream in accordance with the host display resolution
            // to preserve the original aspect ratio of the host desktop. This behavior currently
            // differs from the behavior of all other Moonlight Qt renderers, so we will strip
            // these attachments for consistent behavior.
            pix_buf.remove_attachment(unsafe { kCVImageBufferPixelAspectRatioKey });

            // Reset the color space if it changes. This can happen when
            // a game enters HDR mode (Rec 601 -> Rec 2020).
            let colorspace = get_frame_colorspace(frame, self.get_decoder_colorspace());
            if colorspace != st.last_colorspace {
                let name = match colorspace {
                    COLORSPACE_REC_709 => unsafe { kCGColorSpaceITUR_709 },
                    // This is necessary to ensure HDR works properly with external displays on macOS Sonoma.
                    COLORSPACE_REC_2020 if frame.color_trc == AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084 => unsafe {
                        kCGColorSpaceITUR_2100_PQ
                    },
                    COLORSPACE_REC_2020 => unsafe { kCGColorSpaceITUR_2020 },
                    _ => unsafe { kCGColorSpaceSRGB },
                };
                info!("AVSampleBufferDisplayLayer color space: {name}");
                st.color_space = CGColorSpace::with_name(Some(name));
                st.last_colorspace = colorspace;
            }
            let attach = |key: &CFString, value: &CFType| unsafe {
                pix_buf.set_attachment(key, value, CVAttachmentMode::ShouldPropagate)
            };
            if let Some(color_space) = &st.color_space {
                attach(unsafe { kCVImageBufferCGColorSpaceKey }, color_space.as_ref());
            }

            // Attach HDR metadata if it has been provided by the host
            if let Some(mdcv) = &st.hdr.mastering_display_color_volume {
                attach(unsafe { kCVImageBufferMasteringDisplayColorVolumeKey }, mdcv.as_ref());
            }
            if let Some(cll) = &st.hdr.content_light_level_info {
                attach(unsafe { kCVImageBufferContentLightLevelInfoKey }, cll.as_ref());
            }

            // If the format has changed or doesn't exist yet, construct it with the
            // pixel buffer data
            if !st.format_desc.as_ref().is_some_and(|desc| unsafe { CMVideoFormatDescriptionMatchesImageBuffer(desc, pix_buf) }) {
                let mut desc = null();
                let status = unsafe { CMVideoFormatDescriptionCreateForImageBuffer(None, pix_buf, NonNull::from(&mut desc)) };
                let Some(desc) = NonNull::new(desc.cast_mut()).filter(|_| status == 0) else {
                    error!("CMVideoFormatDescriptionCreateForImageBuffer() failed: {status}");
                    return;
                };
                st.format_desc = Some(unsafe { CFRetained::from_raw(desc) });
            }
            let format_desc = st.format_desc.as_ref().unwrap();

            // Queue this sample for the next v-sync
            let mut timing = CMSampleTimingInfo {
                duration: unsafe { kCMTimeInvalid },
                presentationTimeStamp: unsafe { CMClock::make_host_time_from_system_units(mach_absolute_time()) },
                decodeTimeStamp: unsafe { kCMTimeInvalid },
            };
            let mut sample_buffer = null_mut();
            let status = unsafe {
                CMSampleBuffer::create_ready_with_image_buffer(
                    None,
                    pix_buf,
                    format_desc,
                    NonNull::from(&mut timing),
                    NonNull::from(&mut sample_buffer),
                )
            };
            let Some(sample_buffer) = NonNull::new(sample_buffer).filter(|_| status == 0) else {
                error!("CMSampleBufferCreateReadyWithImageBuffer() failed: {status}");
                return;
            };
            let sample_buffer = unsafe { CFRetained::from_raw(sample_buffer) };
            unsafe { layer.enqueueSampleBuffer(&sample_buffer) };
        });
    }

    fn get_decoder_capabilities(&self) -> c_int {
        CAPABILITY_REFERENCE_FRAME_INVALIDATION_HEVC | CAPABILITY_REFERENCE_FRAME_INVALIDATION_AV1
    }

    fn get_decoder_color_range(&self) -> c_int {
        COLOR_RANGE_LIMITED
    }

    fn set_hdr_mode(&self, enabled: bool) {
        self.state.lock().unwrap().hdr = HdrMetadata::get(enabled);
    }

    fn notify_window_changed(&self, _: Option<(i32, i32)>, display: Option<SDL_DisplayID>) -> bool {
        // The view resizes with the window, but the display link and rasterization scale are the display's
        display.is_none()
    }

    fn notify_overlay_updated(&self, kind: OverlayType) {
        let Some(text_fields) = self.overlay_text_fields.clone() else { return };
        // We must do the actual UI updates on the main thread
        DispatchQueue::main().exec_async(move || {
            let Some(mtm) = MainThreadMarker::new() else { return };
            let field = &text_fields.get(mtm)[kind as usize];
            let text = overlay::get_text(kind);
            field.setStringValue(&NSString::from_str(text.as_deref().unwrap_or_default()));
            field.setHidden(text.is_none());
        });
    }
}

impl Drop for SampleLayerRenderer {
    fn drop(&mut self) {
        if let Some(link) = self.display_link.take() {
            link.stop();
        }
        unsafe { av_buffer_unref(&mut self.hw_context) };
        if let Some(view) = self.view.take() {
            view.removeFromSuperview();
        }
        if self.layer.take().is_some() {
            // It appears to be necessary to run the event loop after destroying
            // the AVSampleBufferDisplayLayer to avoid issue #973.
            unsafe { SDL_PumpEvents() };
        }
    }
}

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
}

