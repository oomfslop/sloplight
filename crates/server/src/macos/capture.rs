//! Screen capture through AVFoundation

use std::ffi::c_int;
use std::mem;
use std::slice;
use std::sync::{Mutex, PoisonError};

use dispatch2::{
    DispatchQoS, DispatchQueue, DispatchQueueAttr, DispatchRetained, DispatchSemaphore,
    DispatchTime,
};
use log::{error, info};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, ClassType, DefinedClass, define_class, msg_send};
use objc2_app_kit::NSScreen;
use objc2_av_foundation::{
    AVCaptureConnection, AVCaptureOutput, AVCaptureScreenInput, AVCaptureSession,
    AVCaptureVideoDataOutput, AVCaptureVideoDataOutputSampleBufferDelegate, AVVideoScalingModeKey,
    AVVideoScalingModeResizeAspect,
};
use objc2_core_foundation::{CFRetained, CFString};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayCopyDisplayMode, CGDisplayMode, CGError, CGGetActiveDisplayList,
    CGMainDisplayID,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferIsPlanar, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelBufferHeightKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey, kCVPixelFormatType_32BGRA,
    kCVReturnSuccess,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSObject, NSString, ns_string};

/// A captured picture, mapped for reading
pub struct Frame(CFRetained<CVPixelBuffer>);

unsafe impl Send for Frame {}
unsafe impl Sync for Frame {}

impl Frame {
    /// None for a sample without a picture
    fn new(sample: &CMSampleBuffer) -> Option<Frame> {
        let pixels = unsafe { sample.image_buffer() }?;
        if unsafe { CVPixelBufferLockBaseAddress(&pixels, CVPixelBufferLockFlags::ReadOnly) }
            != kCVReturnSuccess
        {
            return None;
        }
        Some(Frame(pixels))
    }

    pub fn get_pixel_buffer(&self) -> &CFRetained<CVPixelBuffer> {
        &self.0
    }

    /// With the row pitch, None unless all are in one plane
    pub fn get_pixels(&self) -> Option<(&[u8], usize)> {
        let data = CVPixelBufferGetBaseAddress(&self.0).cast::<u8>();
        if data.is_null() || CVPixelBufferIsPlanar(&self.0) {
            return None;
        }
        let row_pitch = CVPixelBufferGetBytesPerRow(&self.0);
        let length = row_pitch * CVPixelBufferGetHeight(&self.0);
        Some((unsafe { slice::from_raw_parts(data, length) }, row_pitch))
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe { CVPixelBufferUnlockBaseAddress(&self.0, CVPixelBufferLockFlags::ReadOnly) };
    }
}

/// Takes a frame; returns whether it wants more
type OnFrame<'a> = Box<dyn FnMut(Frame) -> bool + Send + 'a>;

struct FrameDelegateIvars {
    /// None once it wants no more frames
    on_frame: Mutex<Option<OnFrame<'static>>>,
    finished: DispatchRetained<DispatchSemaphore>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "SloplightFrameDelegate"]
    #[ivars = FrameDelegateIvars]
    struct FrameDelegate;

    unsafe impl NSObjectProtocol for FrameDelegate {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for FrameDelegate {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn capture_output(
            &self,
            _output: &AVCaptureOutput,
            sample: &CMSampleBuffer,
            _connection: &AVCaptureConnection,
        ) {
            let ivars = self.ivars();
            let mut guard = ivars
                .on_frame
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(on_frame) = &mut *guard else {
                return;
            };
            let wants_more = autoreleasepool(|_| Frame::new(sample).is_none_or(&mut *on_frame));
            if !wants_more {
                *guard = None;
                ivars.finished.signal();
            }
        }
    }
);

#[derive(Clone, Copy)]
struct Format {
    pixel_format: u32,
    width: c_int,
    height: c_int,
}

pub struct Capture {
    session: Mutex<Retained<AVCaptureSession>>,
    format: Mutex<Format>,
}

unsafe impl Send for Capture {}
unsafe impl Sync for Capture {}

impl Capture {
    fn new(display: CGDirectDisplayID, frame_rate: c_int) -> Option<(Capture, (c_int, c_int))> {
        let mode = CGDisplayCopyDisplayMode(display)?;
        let session = unsafe {
            let input =
                AVCaptureScreenInput::initWithDisplayID(AVCaptureScreenInput::alloc(), display)?;
            input.setMinFrameDuration(CMTime::new(1, frame_rate));
            let session = AVCaptureSession::new();
            if !session.canAddInput(&input) {
                return None;
            }
            session.addInput(&input);
            session.startRunning();
            session
        };
        let width = CGDisplayMode::pixel_width(Some(&mode)) as c_int;
        let height = CGDisplayMode::pixel_height(Some(&mode)) as c_int;
        let capture = Capture {
            session: Mutex::new(session),
            format: Mutex::new(Format {
                pixel_format: kCVPixelFormatType_32BGRA,
                width,
                height,
            }),
        };
        Some((capture, (width, height)))
    }

    /// Opens the active display with this name, else the main one, and tells its size
    pub fn open(display_name: &str, frame_rate: c_int) -> Option<(Capture, (c_int, c_int))> {
        autoreleasepool(|_| {
            info!("Detecting displays");
            for display in get_active_displays() {
                info!(
                    "Detected display: {} (id: {display}) connected: true",
                    get_display_name(display)
                );
            }
            let display = find_display(display_name);
            info!("Configuring selected display ({display}) to stream");
            let capture = Capture::new(display, frame_rate);
            if capture.is_none() {
                error!("Video setup failed.");
            }
            capture
        })
    }

    /// Applies to the next run, as does the size
    pub fn set_pixel_format(&self, pixel_format: u32) {
        let mut format = self.format.lock().unwrap_or_else(PoisonError::into_inner);
        format.pixel_format = pixel_format;
    }

    pub fn set_size(&self, width: c_int, height: c_int) {
        let mut format = self.format.lock().unwrap_or_else(PoisonError::into_inner);
        format.width = width;
        format.height = height;
    }

    /// Passes frames on another thread until it wants no more; returns whether it could capture
    pub fn run<'a>(&self, on_frame: impl FnMut(Frame) -> bool + Send + 'a) -> bool {
        autoreleasepool(|_| self.run_boxed(Box::new(on_frame)))
    }

    fn run_boxed(&self, on_frame: OnFrame) -> bool {
        // It's dropped before this returns
        let on_frame = unsafe { mem::transmute::<OnFrame<'_>, OnFrame<'static>>(on_frame) };
        let finished = DispatchSemaphore::new(0);
        let delegate = FrameDelegate::alloc().set_ivars(FrameDelegateIvars {
            on_frame: Mutex::new(Some(on_frame)),
            finished: finished.clone(),
        });
        let delegate: Retained<FrameDelegate> = unsafe { msg_send![super(delegate), init] };
        let queue = DispatchQueue::new(
            "videoCaptureQueue",
            Some(&DispatchQueueAttr::with_qos_class(
                DispatchQueueAttr::SERIAL,
                DispatchQoS::UserInitiated,
                0,
            )),
        );
        let format = *self.format.lock().unwrap_or_else(PoisonError::into_inner);
        let output = unsafe { AVCaptureVideoDataOutput::new() };
        let settings = {
            let to_key = |key: &'static CFString| -> &NSString { key.as_ref() };
            NSDictionary::<NSString, AnyObject>::from_slices(
                &[
                    to_key(unsafe { kCVPixelBufferPixelFormatTypeKey }),
                    to_key(unsafe { kCVPixelBufferWidthKey }),
                    to_key(unsafe { kCVPixelBufferHeightKey }),
                    unsafe { AVVideoScalingModeKey }.unwrap(),
                ],
                &[
                    &NSNumber::new_u32(format.pixel_format),
                    &NSNumber::new_i32(format.width),
                    &NSNumber::new_i32(format.height),
                    unsafe { AVVideoScalingModeResizeAspect }.unwrap(),
                ],
            )
        };
        {
            let session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
            unsafe {
                output.setVideoSettings(Some(&settings));
                output.setSampleBufferDelegate_queue(
                    Some(ProtocolObject::from_ref(&*delegate)),
                    Some(&queue),
                );
                session.stopRunning();
                if !session.canAddOutput(&output) {
                    error!("Can't add a video output to the capture session");
                    output.setSampleBufferDelegate_queue(None, None);
                    let on_frame = &delegate.ivars().on_frame;
                    *on_frame.lock().unwrap_or_else(PoisonError::into_inner) = None;
                    return false;
                }
                session.addOutput(&output);
                session.startRunning();
            }
        }

        // FIXME: We should time out if an image isn't returned for a while
        finished.wait(DispatchTime::FOREVER);

        {
            let session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
            unsafe {
                session.stopRunning();
                session.removeOutput(&output);
                output.setSampleBufferDelegate_queue(None, None);
                session.startRunning();
            }
        }
        queue.exec_sync(|| {});
        true
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let session = self.session.get_mut();
        let session = session.unwrap_or_else(PoisonError::into_inner);
        autoreleasepool(|_| unsafe { session.stopRunning() });
    }
}

fn get_active_displays() -> Vec<CGDirectDisplayID> {
    let mut displays = [0; 32];
    let mut count = 0;
    let error =
        unsafe { CGGetActiveDisplayList(displays.len() as u32, displays.as_mut_ptr(), &mut count) };
    if error != CGError::Success {
        error!("Unable to get active display list, error: {}", error.0);
        return Vec::new();
    }
    displays[..count as usize].to_vec()
}

/// The active display with this id, else the main display
pub fn find_display(id: &str) -> CGDirectDisplayID {
    // An id above i32::MAX is configured as a negative number
    id.trim()
        .parse::<i64>()
        .ok()
        .map(|id| id as CGDirectDisplayID)
        .filter(|id| get_active_displays().contains(id))
        .unwrap_or_else(|| CGMainDisplayID())
}

fn get_display_name(display: CGDirectDisplayID) -> String {
    // The getters work on any thread, though the bindings want the main one
    let screens: Retained<NSArray<NSScreen>> = unsafe { msg_send![NSScreen::class(), screens] };
    screens
        .iter()
        .find(|screen| {
            screen
                .deviceDescription()
                .objectForKey(ns_string!("NSScreenNumber"))
                .and_then(|id| id.downcast::<NSNumber>().ok())
                .is_some_and(|id| id.as_u32() == display)
        })
        .map(|screen| screen.localizedName().to_string())
        .unwrap_or_default()
}

pub fn get_display_names() -> Vec<String> {
    get_active_displays()
        .into_iter()
        .map(|display| (display as i32).to_string())
        .collect()
}
