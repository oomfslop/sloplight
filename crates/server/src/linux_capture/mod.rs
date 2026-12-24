//! Screen capture on Linux

use std::ffi::{c_char, c_int, c_void};
use std::time::{Duration, Instant};
use std::{panic, ptr, thread};

use log::{Level, debug, log_enabled};

use crate::{WriteBytes, to_str};

mod x11;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    Reinit,
    Timeout,
    Interrupted,
    Error,
}

#[repr(C)]
#[allow(dead_code, reason = "C++ constructs them")]
pub enum Source {
    X11,
}

#[repr(C)]
pub struct RawConfig {
    display_name: *const c_char,
    rate_numerator: c_int,
    rate_denominator: c_int,
}

pub struct Config {
    display_name: String,
    rate: (i32, i32),
}

impl Config {
    fn new(raw: &RawConfig) -> Self {
        Self {
            display_name: to_str(raw.display_name).into_owned(),
            rate: (raw.rate_numerator, raw.rate_denominator),
        }
    }

    /// None for an invalid rate
    fn get_interval(&self) -> Option<Duration> {
        let (numerator, denominator) = self.rate;
        (numerator > 0 && denominator > 0)
            .then(|| Duration::from_nanos(denominator as u64 * 1_000_000_000 / numerator as u64))
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Geometry {
    offset_x: c_int,
    offset_y: c_int,
    env_width: c_int,
    env_height: c_int,
    env_logical_width: c_int,
    env_logical_height: c_int,
    width: c_int,
    height: c_int,
    logical_width: c_int,
    logical_height: c_int,
}

/// Valid while its display is
#[repr(C)]
pub struct RawInfo {
    geometry: Geometry,
}

pub struct Display {
    info: Info,
    source: Box<dyn Capture>,
}

#[derive(Default)]
struct Info {
    geometry: Geometry,
}

trait Capture: Send + Sync {
    fn run(&self, frames: &Frames) -> Status;
}

/// Pixels the encoder's image takes over; swapping keeps their allocations in use
#[derive(Default)]
pub struct Pixels(Vec<u8>);

#[repr(C)]
struct RawFrame {
    /// The image's previous ones after the call
    pixels: *mut Pixels,
    data: *const u8,
    row_pitch: c_int,
    timestamp_ns: u64,
}

#[repr(C)]
pub struct RawFrames {
    context: *mut c_void,
    has_cursor: unsafe extern "C" fn(context: *mut c_void) -> bool,
    pull: unsafe extern "C" fn(context: *mut c_void) -> bool,
    fill: unsafe extern "C" fn(context: *mut c_void, frame: *mut RawFrame) -> Status,
    push: unsafe extern "C" fn(context: *mut c_void, is_captured: bool) -> bool,
}

/// The images of the capture that runs
struct Frames<'a>(&'a RawFrames);

impl Frames<'_> {
    fn has_cursor(&self) -> bool {
        unsafe { (self.0.has_cursor)(self.0.context) }
    }

    /// Takes a free image, false once the capture has to end
    fn pull(&self) -> bool {
        unsafe { (self.0.pull)(self.0.context) }
    }

    /// Passes the pulled image on, or that there is no new frame; false once the capture has to end
    fn push(&self, is_captured: bool) -> bool {
        unsafe { (self.0.push)(self.0.context, is_captured) }
    }

    /// Fills the pulled image, and leaves the previous pixels of the image in `pixels`
    fn fill_pixels(&self, pixels: &mut Box<Pixels>, row_pitch: usize, timestamp_ns: u64) -> Status {
        let data = pixels.0.as_ptr();
        let mut frame = RawFrame {
            pixels: Box::into_raw(std::mem::take(pixels)),
            data,
            row_pitch: row_pitch as c_int,
            timestamp_ns,
        };
        let status = unsafe { (self.0.fill)(self.0.context, &mut frame) };
        *pixels = unsafe { Box::from_raw(frame.pixels) };
        status
    }
}

/// `steady_clock` of the C++ code
fn get_now_ns() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

/// Logs the range of an interval every 20 seconds
struct IntervalLogger {
    message: &'static str,
    since: Instant,
    min: f64,
    max: f64,
    total: f64,
    count: u32,
}

impl IntervalLogger {
    fn new(message: &'static str) -> Self {
        Self {
            message,
            since: Instant::now(),
            min: f64::MAX,
            max: f64::MIN,
            total: 0.0,
            count: 0,
        }
    }

    fn add(&mut self, interval: Duration) {
        if !log_enabled!(Level::Debug) {
            return;
        }
        if self.count > 0 && self.since.elapsed() > Duration::from_secs(20) {
            debug!(
                "{} (min/max/avg): {:.2}ms/{:.2}ms/{:.2}ms",
                self.message,
                self.min,
                self.max,
                self.total / f64::from(self.count)
            );
            *self = Self::new(self.message);
        }
        let interval = interval.as_secs_f64() * 1000.0;
        self.min = self.min.min(interval);
        self.max = self.max.max(interval);
        self.total += interval;
        self.count += 1;
    }
}

fn create_overshoot_logger() -> IntervalLogger {
    IntervalLogger::new("Frame capture sleep overshoot")
}

fn run_at_rate(interval: Duration, frames: &Frames, mut capture: impl FnMut() -> Status) -> Status {
    let mut overshoot = create_overshoot_logger();
    let mut next = Instant::now();
    loop {
        let now = Instant::now();
        if next > now {
            thread::sleep(next - now);
            overshoot.add(next.elapsed());
        }
        next += interval;
        if next < now {
            next = now + interval;
        }
        let is_captured = match capture() {
            Status::Ok => true,
            Status::Timeout => false,
            status => return status,
        };
        if !frames.push(is_captured) {
            return Status::Ok;
        }
    }
}

/// 32 bit pixels
struct Bitmap<P> {
    pixels: P,
    width: usize,
    height: usize,
    row_pitch: usize,
}

/// Blends a tightly packed premultiplied ARGB cursor
fn blend_cursor(image: &mut Bitmap<&mut [u8]>, cursor: &Bitmap<&[u8]>, x: i32, y: i32) {
    let left = x.max(0) as usize;
    let top = y.max(0) as usize;
    let skipped_x = left as i64 - i64::from(x);
    let skipped_y = top as i64 - i64::from(y);
    let width = (cursor.width as i64 - skipped_x).min(image.width as i64 - left as i64);
    let height = (cursor.height as i64 - skipped_y).min(image.height as i64 - top as i64);
    if width <= 0 || height <= 0 {
        return;
    }
    let (width, height) = (width as usize, height as usize);
    for row in 0..height {
        let from = (row + skipped_y as usize) * cursor.row_pitch + skipped_x as usize * 4;
        let to = (row + top) * image.row_pitch + left * 4;
        let source = cursor.pixels[from..from + width * 4].chunks_exact(4);
        let target = image.pixels[to..to + width * 4].chunks_exact_mut(4);
        for (source, target) in source.zip(target) {
            let alpha = u32::from_ne_bytes(source.try_into().unwrap()) >> 24;
            if alpha == 255 {
                target.copy_from_slice(source);
                continue;
            }
            for (source, target) in source.iter().zip(target).take(3) {
                let behind = (u32::from(*target) * (255 - alpha) + 255 / 2) / 255;
                *target = source.wrapping_add(behind as u8);
            }
        }
    }
}

fn catch<T>(run: impl FnOnce() -> T) -> Option<T> {
    panic::catch_unwind(panic::AssertUnwindSafe(run)).ok()
}

/// Passes every name separately
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_capture_names(
    source: Source,
    context: *mut c_void,
    write: WriteBytes,
) {
    let names = catch(|| match source {
        Source::X11 => x11::get_names(),
    });
    for name in names.unwrap_or_default() {
        unsafe { write(context, name.as_ptr(), name.len()) };
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_capture_open(
    source: Source,
    config: *const RawConfig,
    info: *mut RawInfo,
) -> *mut Display {
    let config = Config::new(unsafe { &*config });
    let display = catch(|| match source {
        Source::X11 => x11::open(&config),
    });
    let Some(display) = display.flatten() else {
        return ptr::null_mut();
    };
    unsafe {
        *info = RawInfo {
            geometry: display.info.geometry,
        };
    }
    Box::into_raw(Box::new(display))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_capture_free(display: *mut Display) {
    catch(|| drop(unsafe { Box::from_raw(display) }));
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_capture_run(
    display: *const Display,
    frames: *const RawFrames,
) -> Status {
    let display = unsafe { &*display };
    catch(|| display.source.run(&Frames(unsafe { &*frames }))).unwrap_or(Status::Error)
}

#[unsafe(no_mangle)]
extern "C" fn rust_linux_pixels_new() -> *mut Pixels {
    Box::into_raw(Box::default())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_pixels_free(pixels: *mut Pixels) {
    drop(unsafe { Box::from_raw(pixels) });
}
