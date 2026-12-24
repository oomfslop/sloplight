//! Screen capture and encoder inputs on macOS, and what else the capture needs from the system

use std::any::Any;
use std::ffi::c_void;
use std::ops::ControlFlow;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::time::{Duration, Instant};

use log::error;
use objc2_core_foundation::CFRetained;
use objc2_core_video::{
    CVPixelBuffer, kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
};

use super::backend::{
    AdapterId, AvcodecConverter, AvcodecInput, CaptureEnd, Converted, Converter, Display,
    EncodeParams, Frame, FrameSink, Geometry, Image, Memory, PixelFormat, Pixels, StreamConfig,
};
use super::ffmpeg::{self, sys};
use crate::macos::capture::{self, Capture};
use crate::macos::is_screen_capture_allowed;

pub fn get_display_names(_memory: Memory) -> Vec<String> {
    capture::get_display_names()
}

/// Displays are configured by the names of the capture
pub fn map_output_name(name: &str) -> String {
    name.into()
}

pub fn is_output_active(_name: &str) -> bool {
    true
}

pub fn probe_pyrowave(_adapter: Option<AdapterId>) -> Result<(), String> {
    Err(if cfg!(feature = "pyrowave") {
        "PyroWave encoding is not implemented on this platform yet"
    } else {
        "this build has PyroWave disabled (SUNSHINE_ENABLE_PYROWAVE=OFF)"
    }
    .into())
}

/// Critical for a capture, else high
pub fn set_thread_priority(is_critical: bool) {
    let class = if is_critical {
        libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE
    } else {
        libc::qos_class_t::QOS_CLASS_USER_INITIATED
    };
    unsafe { libc::pthread_set_qos_class_self_np(class, 0) };
}

#[derive(Default)]
struct MacImage(Option<capture::Frame>);

impl Image for MacImage {
    fn get_pixels(&self) -> Option<Pixels<'_>> {
        let (data, row_pitch) = self.0.as_ref()?.get_pixels()?;
        Some(Pixels { data, row_pitch })
    }
}

struct MacDisplay {
    capture: Arc<Capture>,
    width: i32,
    height: i32,
}

impl Display for MacDisplay {
    fn get_geometry(&self) -> Geometry {
        Geometry {
            // For absolute mouse coordinates
            env_width: self.width,
            env_height: self.height,
            width: self.width,
            height: self.height,
            ..Geometry::default()
        }
    }

    fn create_image(&self) -> Option<Box<dyn Image>> {
        Some(Box::new(MacImage::default()))
    }

    fn fill_placeholder(&self, image: &mut dyn Image) -> bool {
        // Capturing without the permission gives no frames
        if !is_screen_capture_allowed() {
            return false;
        }
        let image: &mut dyn Any = image;
        let Some(image) = image.downcast_mut::<MacImage>() else {
            return false;
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        self.capture.run(|frame| {
            image.0 = frame;
            if image.0.is_some() || Instant::now() >= deadline {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        image.0.is_some()
    }

    fn capture(&self, sink: &mut dyn FrameSink) -> CaptureEnd {
        self.capture.run(|frame| {
            let Some(frame) = frame else {
                return sink.report_idle();
            };
            let Some(mut image) = sink.pull() else {
                return ControlFlow::Break(());
            };
            let Some(target) = image.get_mut::<MacImage>() else {
                return ControlFlow::Break(());
            };
            target.0 = Some(frame);
            sink.push(Frame {
                image: image.share(),
                captured_at: None,
                processed_at: None,
                is_placeholder: false,
            })
        })
    }

    fn request_stop(&self) {
        self.capture.request_stop();
    }

    fn create_avcodec_input(&self, params: &EncodeParams) -> Option<AvcodecInput> {
        let format = match params.pixels {
            PixelFormat::Yuv420p => {
                self.capture.set_pixel_format(kCVPixelFormatType_32BGRA);
                return Some(AvcodecInput::Memory);
            }
            PixelFormat::Nv12 => kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            PixelFormat::P010 => kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
            _ => {
                error!("Unsupported Pixel Format.");
                return None;
            }
        };
        self.capture.set_pixel_format(format);
        Some(AvcodecInput::Gpu(Box::new(VideoToolboxConverter {
            capture: self.capture.clone(),
            pixel_format: format,
            frame: None,
        })))
    }
}

/// Passes the captured pixel buffers on without a copy
struct VideoToolboxConverter {
    capture: Arc<Capture>,
    pixel_format: u32,
    frame: Option<ffmpeg::Frame>,
}

unsafe extern "C" fn release_pixel_buffer(_opaque: *mut c_void, data: *mut u8) {
    if let Some(pixels) = NonNull::new(data.cast::<CVPixelBuffer>()) {
        drop(unsafe { CFRetained::from_raw(pixels) });
    }
}

impl Converter for VideoToolboxConverter {
    fn convert(&mut self, image: &dyn Image) -> Option<Converted> {
        let image: &dyn Any = image;
        let pixels = image.downcast_ref::<MacImage>()?.0.as_ref()?;
        let frame = self.frame.as_mut()?;
        let format = capture::Format {
            pixel_format: self.pixel_format,
            width: frame.width,
            height: frame.height,
        };
        // From before the capture changed to the format, which it follows with another. Another
        // session of the capture can have asked for its own meanwhile, which VideoToolbox converts.
        if pixels.get_format() != format && self.capture.get_requested_format() == format {
            return Some(Converted {
                is_repeat: true,
                ..Converted::default()
            });
        }
        let pixels = CFRetained::into_raw(pixels.get_pixel_buffer().clone())
            .as_ptr()
            .cast::<u8>();
        // FFmpeg references this buffer instead of copying the picture, which stays alive for it
        unsafe {
            sys::av_buffer_unref(&mut frame.buf[0]);
            frame.buf[0] =
                sys::av_buffer_create(pixels, 0, Some(release_pixel_buffer), ptr::null_mut(), 0);
            if frame.buf[0].is_null() {
                release_pixel_buffer(ptr::null_mut(), pixels);
                return None;
            }
        }
        // Where AV_PIX_FMT_VIDEOTOOLBOX has it
        frame.data[3] = pixels;
        Some(Converted::default())
    }
}

impl AvcodecConverter for VideoToolboxConverter {
    fn create_device_context(
        &mut self,
        _derived: Option<sys::AVHWDeviceType>,
    ) -> Option<ffmpeg::Buffer> {
        let mut context = ptr::null_mut();
        let result = unsafe {
            sys::av_hwdevice_ctx_create(
                &mut context,
                sys::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
                ptr::null(),
                ptr::null_mut(),
                0,
            )
        };
        if result < 0 {
            error!(
                "Failed to create a VideoToolbox device: {}",
                ffmpeg::describe_error(result)
            );
            return None;
        }
        unsafe { ffmpeg::Buffer::from_raw(context) }
    }

    fn set_frame(&mut self, frame: ffmpeg::Frame, _frames: Option<&ffmpeg::Buffer>) -> bool {
        self.capture.set_size(frame.width, frame.height);
        self.frame = Some(frame);
        true
    }

    fn get_frame(&mut self) -> &mut sys::AVFrame {
        self.frame.as_mut().expect("set before")
    }
}

pub fn open_display(
    memory: Memory,
    name: &str,
    config: &StreamConfig,
    _adapter: Option<AdapterId>,
    _pads_output: bool,
) -> Option<Arc<dyn Display>> {
    if !matches!(memory, Memory::System | Memory::VideoToolbox) {
        error!("Could not initialize display with the given hw device type.");
        return None;
    }
    let (capture, (width, height)) = Capture::open(name, config.framerate)?;
    Some(Arc::new(MacDisplay {
        capture: Arc::new(capture),
        width,
        height,
    }))
}

pub fn open_synthetic_display(
    _memory: Memory,
    _config: &StreamConfig,
    _adapter: Option<AdapterId>,
    _is_black: bool,
) -> Option<Arc<dyn Display>> {
    None
}
