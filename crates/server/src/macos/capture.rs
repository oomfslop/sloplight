//! Screen capture through AVFoundation

use std::ffi::c_int;
use std::ops::ControlFlow;
use std::slice;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr};
use log::{error, info, warn};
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
    CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
    CVPixelBufferIsPlanar, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelBufferHeightKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelBufferWidthKey, kCVPixelFormatType_32BGRA, kCVReturnSuccess,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSObject, NSString, ns_string};
use parking_lot::{Condvar, Mutex};

use crate::video::backend::CaptureEnd;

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

    pub fn get_format(&self) -> Format {
        Format {
            pixel_format: CVPixelBufferGetPixelFormatType(&self.0),
            width: CVPixelBufferGetWidth(&self.0) as c_int,
            height: CVPixelBufferGetHeight(&self.0) as c_int,
        }
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe { CVPixelBufferUnlockBaseAddress(&self.0, CVPixelBufferLockFlags::ReadOnly) };
    }
}

/// The last frame that wasn't taken yet
#[derive(Default)]
struct FrameSlot {
    frame: Mutex<Option<Frame>>,
    filled: Condvar,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "SloplightFrameDelegate"]
    #[ivars = Arc<FrameSlot>]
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
            if let Some(frame) = autoreleasepool(|_| Frame::new(sample)) {
                let slot = self.ivars();
                let replaced = slot.frame.lock().replace(frame);
                slot.filled.notify_one();
                drop(replaced);
            }
        }
    }
);

#[derive(Clone, Copy, PartialEq)]
pub struct Format {
    pub pixel_format: u32,
    pub width: c_int,
    pub height: c_int,
}

impl Format {
    fn create_settings(&self) -> Retained<NSDictionary<NSString, AnyObject>> {
        let to_key = |key: &'static CFString| -> &NSString { key.as_ref() };
        NSDictionary::<NSString, AnyObject>::from_slices(
            &[
                to_key(unsafe { kCVPixelBufferPixelFormatTypeKey }),
                to_key(unsafe { kCVPixelBufferWidthKey }),
                to_key(unsafe { kCVPixelBufferHeightKey }),
                unsafe { AVVideoScalingModeKey }.unwrap(),
            ],
            &[
                &NSNumber::new_u32(self.pixel_format),
                &NSNumber::new_i32(self.width),
                &NSNumber::new_i32(self.height),
                unsafe { AVVideoScalingModeResizeAspect }.unwrap(),
            ],
        )
    }
}

pub struct Capture {
    display: CGDirectDisplayID,
    session: Mutex<Retained<AVCaptureSession>>,
    format: Mutex<Format>,
    is_stopped: AtomicBool,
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
            display,
            session: Mutex::new(session),
            format: Mutex::new(Format {
                pixel_format: kCVPixelFormatType_32BGRA,
                width,
                height,
            }),
            is_stopped: AtomicBool::new(false),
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

    /// Also applies to the frames of a capture that runs, as does the size
    pub fn set_pixel_format(&self, pixel_format: u32) {
        self.format.lock().pixel_format = pixel_format;
    }

    pub fn set_size(&self, width: c_int, height: c_int) {
        let mut format = self.format.lock();
        format.width = width;
        format.height = height;
    }

    pub fn get_requested_format(&self) -> Format {
        *self.format.lock()
    }

    /// Ends what runs now or later
    pub fn request_stop(&self) {
        self.is_stopped.store(true, Ordering::Release);
    }

    /// Passes frames on this thread until it breaks, and None now and then without one
    pub fn run(&self, on_frame: impl FnMut(Option<Frame>) -> ControlFlow<()>) -> CaptureEnd {
        autoreleasepool(|_| {
            let slot = Arc::<FrameSlot>::default();
            let delegate = FrameDelegate::alloc().set_ivars(slot.clone());
            let delegate: Retained<FrameDelegate> = unsafe { msg_send![super(delegate), init] };
            let queue = DispatchQueue::new(
                "videoCaptureQueue",
                Some(&DispatchQueueAttr::with_qos_class(
                    DispatchQueueAttr::SERIAL,
                    DispatchQoS::UserInitiated,
                    0,
                )),
            );
            let output = unsafe { AVCaptureVideoDataOutput::new() };
            let format = self.get_requested_format();
            {
                let session = self.session.lock();
                unsafe {
                    output.setVideoSettings(Some(&format.create_settings()));
                    output.setSampleBufferDelegate_queue(
                        Some(ProtocolObject::from_ref(&*delegate)),
                        Some(&queue),
                    );
                    session.stopRunning();
                    if !session.canAddOutput(&output) {
                        error!("Can't add a video output to the capture session");
                        output.setSampleBufferDelegate_queue(None, None);
                        return CaptureEnd::Failed;
                    }
                    session.addOutput(&output);
                    session.startRunning();
                }
            }
            let end = self.pass_frames(&slot, &output, format, on_frame);
            let session = self.session.lock();
            unsafe {
                session.stopRunning();
                session.removeOutput(&output);
                output.setSampleBufferDelegate_queue(None, None);
                session.startRunning();
            }
            queue.exec_sync(|| {});
            end
        })
    }

    fn pass_frames(
        &self,
        slot: &FrameSlot,
        output: &AVCaptureVideoDataOutput,
        mut format: Format,
        mut on_frame: impl FnMut(Option<Frame>) -> ControlFlow<()>,
    ) -> CaptureEnd {
        let mut last_frame_at = Instant::now();
        while !self.is_stopped.load(Ordering::Acquire) {
            let requested = self.get_requested_format();
            if requested != format {
                let session = self.session.lock();
                // Starting gives a frame also when the picture doesn't change
                unsafe {
                    session.stopRunning();
                    output.setVideoSettings(Some(&requested.create_settings()));
                    session.startRunning();
                }
                format = requested;
            }
            let frame = {
                let mut frame = slot.frame.lock();
                if frame.is_none() {
                    slot.filled.wait_for(&mut frame, Duration::from_millis(100));
                }
                frame.take()
            };
            if frame.is_some() {
                last_frame_at = Instant::now();
            } else if last_frame_at.elapsed() >= Duration::from_secs(1) {
                // A picture that doesn't change has no frames either
                last_frame_at = Instant::now();
                if !get_active_displays().contains(&self.display)
                    || !unsafe { self.session.lock().isRunning() }
                {
                    warn!("Display {} is gone, opening it again", self.display);
                    return CaptureEnd::Reinit;
                }
            }
            // Some come in the format from before a change
            if on_frame(frame.filter(|frame| frame.get_format() == format)).is_break() {
                break;
            }
        }
        CaptureEnd::Stopped
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        autoreleasepool(|_| unsafe { self.session.get_mut().stopRunning() });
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
