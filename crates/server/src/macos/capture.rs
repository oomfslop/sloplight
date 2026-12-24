//! Screen capture through AVFoundation

use std::ffi::{c_char, c_int, c_void};
use std::ptr;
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
    CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelBufferHeightKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey, kCVPixelFormatType_32BGRA,
    kCVReturnSuccess,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSObject, NSString, ns_string};

use crate::{WriteBytes, to_str};

/// A captured picture, mapped for reading
#[repr(C)]
pub struct Frame {
    pixels: CFRetained<CVPixelBuffer>,
    data: *mut u8,
    width: c_int,
    height: c_int,
    row_pitch: c_int,
}

impl Frame {
    /// None for a sample without a picture
    fn new(sample: &CMSampleBuffer) -> Option<Frame> {
        let pixels = unsafe { sample.image_buffer() }?;
        if unsafe { CVPixelBufferLockBaseAddress(&pixels, CVPixelBufferLockFlags::ReadOnly) }
            != kCVReturnSuccess
        {
            return None;
        }
        Some(Frame {
            data: CVPixelBufferGetBaseAddress(&pixels).cast(),
            width: CVPixelBufferGetWidth(&pixels) as c_int,
            height: CVPixelBufferGetHeight(&pixels) as c_int,
            row_pitch: CVPixelBufferGetBytesPerRow(&pixels) as c_int,
            pixels,
        })
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe { CVPixelBufferUnlockBaseAddress(&self.pixels, CVPixelBufferLockFlags::ReadOnly) };
    }
}

/// Takes the frame; returns whether it wants more
type OnFrame = unsafe extern "C" fn(context: *mut c_void, frame: *mut Frame) -> bool;

struct FrameSink {
    context: *mut c_void,
    on_frame: OnFrame,
}

unsafe impl Send for FrameSink {}

struct FrameDelegateIvars {
    /// None once it wants no more frames
    sink: Mutex<Option<FrameSink>>,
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
            let mut guard = ivars.sink.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(sink) = &*guard else {
                return;
            };
            let wants_more = autoreleasepool(|_| {
                let Some(frame) = Frame::new(sample) else {
                    return true;
                };
                unsafe { (sink.on_frame)(sink.context, Box::into_raw(Box::new(frame))) }
            });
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

impl Capture {
    fn new(display: CGDirectDisplayID, frame_rate: c_int) -> Option<Capture> {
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
        Some(Capture {
            session: Mutex::new(session),
            format: Mutex::new(Format {
                pixel_format: kCVPixelFormatType_32BGRA,
                width: CGDisplayMode::pixel_width(Some(&mode)) as c_int,
                height: CGDisplayMode::pixel_height(Some(&mode)) as c_int,
            }),
        })
    }

    /// Passes frames until the sink wants no more; returns whether it could capture
    fn run(&self, sink: FrameSink) -> bool {
        let finished = DispatchSemaphore::new(0);
        let delegate = FrameDelegate::alloc().set_ivars(FrameDelegateIvars {
            sink: Mutex::new(Some(sink)),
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
        unsafe {
            session
                .unwrap_or_else(PoisonError::into_inner)
                .stopRunning()
        };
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

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_display_names(context: *mut c_void, write: WriteBytes) {
    for display in get_active_displays() {
        let name = (display as i32).to_string();
        unsafe { write(context, name.as_ptr(), name.len()) };
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_capture_new(
    display_name: *const c_char,
    frame_rate: c_int,
    width: *mut c_int,
    height: *mut c_int,
) -> *mut Capture {
    autoreleasepool(|_| {
        info!("Detecting displays");
        for display in get_active_displays() {
            info!(
                "Detected display: {} (id: {display}) connected: true",
                get_display_name(display)
            );
        }
        let display = find_display(&to_str(display_name));
        info!("Configuring selected display ({display}) to stream");
        let Some(mut capture) = Capture::new(display, frame_rate) else {
            error!("Video setup failed.");
            return ptr::null_mut();
        };
        let format = capture
            .format
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        unsafe {
            *width = format.width;
            *height = format.height;
        }
        Box::into_raw(Box::new(capture))
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_capture_free(capture: *mut Capture) {
    autoreleasepool(|_| drop(unsafe { Box::from_raw(capture) }));
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_capture_set_pixel_format(
    capture: *const Capture,
    pixel_format: u32,
) {
    let mut format = unsafe { &*capture }
        .format
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    format.pixel_format = pixel_format;
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_capture_set_size(
    capture: *const Capture,
    width: c_int,
    height: c_int,
) {
    let mut format = unsafe { &*capture }
        .format
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    format.width = width;
    format.height = height;
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_capture_run(
    capture: *const Capture,
    context: *mut c_void,
    on_frame: OnFrame,
) -> bool {
    autoreleasepool(|_| unsafe { &*capture }.run(FrameSink { context, on_frame }))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_macos_frame_free(frame: *mut Frame) {
    drop(unsafe { Box::from_raw(frame) });
}
