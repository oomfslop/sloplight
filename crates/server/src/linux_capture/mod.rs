//! Screen capture on Linux

use std::ffi::{CString, c_char, c_int, c_void};
use std::fmt;
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};
use std::{panic, ptr, slice, thread};

use log::{Level, debug, info, log_enabled};

use crate::{WriteBytes, settings, to_str};

#[cfg(target_os = "linux")]
mod capability;
#[cfg(target_os = "linux")]
mod gamescope;
#[cfg(target_os = "linux")]
mod kms;
#[cfg(target_os = "linux")]
mod kwin;
mod pipewire;
mod portal;
mod wayland;
mod wlr;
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
    Wlr,
    Kms,
    Portal,
    Kwin,
    Gamescope,
}

type WriteTrace = unsafe extern "C" fn(record: *const u8, length: usize) -> bool;

/// Diagnostic records of the video timing
#[derive(Clone, Copy)]
struct Trace(WriteTrace);

impl Trace {
    /// False if they can't be written
    fn write(self, record: fmt::Arguments) -> bool {
        let record = record.to_string();
        unsafe { (self.0)(record.as_ptr(), record.len()) }
    }
}

#[repr(C)]
pub struct RawKmsConfig {
    needs_cuda_import: bool,
    skips_nvidia: bool,
    is_x11_session: bool,
    is_sandboxed: bool,
    trace: WriteTrace,
}

struct KmsConfig {
    active_output: String,
    needs_cuda_import: bool,
    is_nvenc_forced: bool,
    skips_nvidia: bool,
    /// Another capture works better for drivers without atomic mode-setting
    avoids_non_atomic: bool,
    /// AppImage and Flatpak can't have the capability
    is_sandboxed: bool,
    trace: Trace,
}

/// Adds a format that can be imported with these modifiers
type AddDmabuf =
    unsafe extern "C" fn(formats: *mut c_void, fourcc: u32, modifiers: *const u64, count: usize);

/// Finds which of the formats the encoder can import from a compositor, false without EGL
type QueryDmabufs = unsafe extern "C" fn(
    context: *mut c_void,
    wayland_display: *mut c_void,
    fourccs: *const u32,
    count: usize,
    formats: *mut c_void,
    add: AddDmabuf,
) -> bool;

#[repr(C)]
pub struct RawConfig {
    display_name: *const c_char,
    /// The GPU that allocates buffers for the compositor
    render_device: *const c_char,
    width: c_int,
    height: c_int,
    rate_numerator: c_int,
    rate_denominator: c_int,
    wants_hdr: bool,
    is_elevated: bool,
    application_id: *const c_char,
    context: *mut c_void,
    query_dmabufs: QueryDmabufs,
    kms: RawKmsConfig,
}

pub struct Config {
    display_name: String,
    render_device: String,
    /// What the client asked for
    width: i32,
    height: i32,
    rate: (i32, i32),
    wants_hdr: bool,
    /// Whether the process has capabilities it may drop later
    is_elevated: bool,
    application_id: String,
    context: *mut c_void,
    query_dmabufs: QueryDmabufs,
    kms: KmsConfig,
}

impl Config {
    fn new(raw: &RawConfig) -> Self {
        let video = settings::get().video;
        Self {
            display_name: to_str(raw.display_name).into_owned(),
            render_device: to_str(raw.render_device).into_owned(),
            width: raw.width,
            height: raw.height,
            rate: (raw.rate_numerator, raw.rate_denominator),
            wants_hdr: raw.wants_hdr,
            is_elevated: raw.is_elevated,
            application_id: to_str(raw.application_id).into_owned(),
            context: raw.context,
            query_dmabufs: raw.query_dmabufs,
            kms: KmsConfig {
                active_output: settings::get_active_output().to_str(),
                needs_cuda_import: raw.kms.needs_cuda_import,
                is_nvenc_forced: matches!(video.encoder.to_bytes(), b"nvenc" | b"nvenc_legacy"),
                skips_nvidia: raw.kms.skips_nvidia,
                avoids_non_atomic: raw.kms.is_x11_session && video.capture.to_bytes() != b"kms",
                is_sandboxed: raw.kms.is_sandboxed,
                trace: Trace(raw.kms.trace),
            },
        }
    }

    /// None for an invalid rate
    fn get_interval(&self) -> Option<Duration> {
        let (numerator, denominator) = self.rate;
        (numerator > 0 && denominator > 0)
            .then(|| Duration::from_nanos(denominator as u64 * 1_000_000_000 / numerator as u64))
    }

    fn log_rate(&self, source: &str) {
        match self.rate {
            (rate, 1) => info!("[{source}] Requested frame rate [{rate}fps]"),
            (numerator, denominator) => info!(
                "[{source}] Requested frame rate [{numerator}/{denominator}, approx. {:.4} fps]",
                f64::from(numerator) / f64::from(denominator)
            ),
        }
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
    /// Of the compositor that fills surfaces
    wayland_display: *mut c_void,
    /// Where the output is in its surfaces
    image_offset: [c_int; 2],
    /// The GPU that encodes, -1 for any
    renderer: RawFd,
    renderer_path: *const c_char,
    output_name: *const c_char,
    refuses_hdr: bool,
}

pub struct Display {
    info: Info,
    source: Box<dyn Capture>,
}

struct Info {
    geometry: Geometry,
    wayland_display: *mut c_void,
    image_offset: (i32, i32),
    renderer: Option<OwnedFd>,
    renderer_path: CString,
    output_name: CString,
    refuses_hdr: bool,
}

impl Default for Info {
    fn default() -> Self {
        Self {
            geometry: Geometry::default(),
            wayland_display: ptr::null_mut(),
            image_offset: (0, 0),
            renderer: None,
            renderer_path: CString::default(),
            output_name: CString::default(),
            refuses_hdr: false,
        }
    }
}

/// SS_HDR_METADATA
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct HdrMetadata {
    display_primaries: [[u16; 2]; 3],
    white_point: [u16; 2],
    max_display_luminance: u16,
    min_display_luminance: u16,
    max_content_light_level: u16,
    max_frame_average_light_level: u16,
    max_full_frame_luminance: u16,
}

trait Capture: Send + Sync {
    fn run(&self, frames: &Frames) -> Status;

    /// Whether frames come when the source has them, not at the rate of the client
    fn is_event_driven(&self) -> bool {
        false
    }

    /// Captures a frame even if nothing changed. Also called from within `run`
    fn request_refresh(&self) {}

    /// Uses the metadata that ended the last run, once its encoders are gone
    fn commit_pending_metadata(&self) -> bool {
        false
    }

    fn is_hdr(&self) -> bool {
        false
    }

    fn get_hdr_metadata(&self) -> Option<HdrMetadata> {
        None
    }
}

/// Pixels the encoder's image takes over; swapping keeps their allocations in use
#[derive(Default)]
pub struct Pixels(Vec<u8>);

#[derive(Default)]
struct Plane {
    fd: Option<OwnedFd>,
    pitch: u32,
    offset: u32,
}

/// A DMA-BUF
#[derive(Default)]
struct Surface {
    width: u32,
    height: u32,
    fourcc: u32,
    modifier: u64,
    planes: [Plane; 4],
    /// Never copy it through the CPU
    requires_direct_import: bool,
}

/// Packed ARGB8888
#[derive(Default)]
struct Cursor {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    source_width: u32,
    source_height: u32,
    /// Of the pixels
    serial: u64,
    pixels: Vec<u8>,
}

#[derive(Default)]
struct GammaLut {
    serial: u64,
    /// Empty for none
    entries: Vec<[u16; 3]>,
}

#[derive(Default)]
struct SurfaceFrame<'a> {
    surface: Surface,
    timestamp_ns: u64,
    host_processing_ns: u64,
    cursor: Option<&'a Cursor>,
    /// Where the image is in the surface, whose coordinates the cursor has
    image_offset: (i32, i32),
    gamma: Option<&'a GammaLut>,
}

#[repr(C)]
struct RawCursor {
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
    source_width: c_int,
    source_height: c_int,
    serial: u64,
    pixels: *const u8,
    length: usize,
}

#[repr(C)]
struct RawFrame {
    /// The image's previous ones after the call
    pixels: *mut Pixels,
    /// Those of the image after a surface was copied there, with its size and row pitch
    data: *mut u8,
    row_pitch: c_int,
    /// The image takes these; -1 for none
    fds: [RawFd; 4],
    pitches: [u32; 4],
    offsets: [u32; 4],
    width: c_int,
    height: c_int,
    fourcc: u32,
    modifier: u64,
    requires_direct_import: bool,
    timestamp_ns: u64,
    /// 0 for none
    host_processing_ns: u64,
    cursor: *const RawCursor,
    gamma: *const [u16; 3],
    gamma_length: usize,
    gamma_serial: u64,
}

impl Default for RawFrame {
    fn default() -> Self {
        Self {
            pixels: ptr::null_mut(),
            data: ptr::null_mut(),
            row_pitch: 0,
            fds: [-1; 4],
            pitches: [0; 4],
            offsets: [0; 4],
            width: 0,
            height: 0,
            fourcc: 0,
            modifier: 0,
            requires_direct_import: false,
            timestamp_ns: 0,
            host_processing_ns: 0,
            cursor: ptr::null(),
            gamma: ptr::null(),
            gamma_length: 0,
            gamma_serial: 0,
        }
    }
}

#[repr(C)]
pub struct RawFrames {
    context: *mut c_void,
    keeps_surfaces: bool,
    has_cursor: unsafe extern "C" fn(context: *mut c_void) -> bool,
    pull: unsafe extern "C" fn(context: *mut c_void) -> bool,
    fill: unsafe extern "C" fn(context: *mut c_void, frame: *mut RawFrame) -> Status,
    push: unsafe extern "C" fn(context: *mut c_void, is_captured: bool, pacing_ns: u64) -> bool,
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
        unsafe { (self.0.push)(self.0.context, is_captured, 0) }
    }

    /// Passes the pulled image on with the time that sets the pace of the encoder
    fn push_paced(&self, pacing_ns: u64) -> bool {
        unsafe { (self.0.push)(self.0.context, true, pacing_ns) }
    }

    /// Whether images take over surfaces instead of copying them
    fn keeps_surfaces(&self) -> bool {
        self.0.keeps_surfaces
    }

    /// Fills the pulled image, and leaves the previous pixels of the image in `pixels`
    fn fill_pixels(&self, pixels: &mut Box<Pixels>, row_pitch: usize, timestamp_ns: u64) -> Status {
        let data = pixels.0.as_mut_ptr();
        let mut frame = RawFrame {
            pixels: Box::into_raw(std::mem::take(pixels)),
            data,
            row_pitch: row_pitch as c_int,
            timestamp_ns,
            ..RawFrame::default()
        };
        let status = unsafe { (self.0.fill)(self.0.context, &mut frame) };
        *pixels = unsafe { Box::from_raw(frame.pixels) };
        status
    }

    /// Hands the surface to the pulled image, or copies it there
    fn fill_surface(&self, frame: SurfaceFrame) -> Status {
        let Surface {
            width,
            height,
            fourcc,
            modifier,
            planes,
            requires_direct_import,
        } = frame.surface;
        let cursor = frame.cursor.map(|cursor| RawCursor {
            x: cursor.x,
            y: cursor.y,
            width: cursor.width as c_int,
            height: cursor.height as c_int,
            source_width: cursor.source_width as c_int,
            source_height: cursor.source_height as c_int,
            serial: cursor.serial,
            pixels: cursor.pixels.as_ptr(),
            length: cursor.pixels.len(),
        });
        let mut raw = RawFrame {
            pitches: planes.each_ref().map(|plane| plane.pitch),
            offsets: planes.each_ref().map(|plane| plane.offset),
            fds: planes.map(|plane| plane.fd.map_or(-1, IntoRawFd::into_raw_fd)),
            width: width as c_int,
            height: height as c_int,
            fourcc,
            modifier,
            requires_direct_import,
            timestamp_ns: frame.timestamp_ns,
            host_processing_ns: frame.host_processing_ns,
            cursor: cursor.as_ref().map_or(ptr::null(), ptr::from_ref),
            ..RawFrame::default()
        };
        if let Some(gamma) = frame.gamma {
            raw.gamma = gamma.entries.as_ptr();
            raw.gamma_length = gamma.entries.len();
            raw.gamma_serial = gamma.serial;
        }
        let status = unsafe { (self.0.fill)(self.0.context, &mut raw) };
        if let Some(cursor) = frame.cursor
            && status == Status::Ok
            && !raw.data.is_null()
        {
            let (height, row_pitch) = (raw.height as usize, raw.row_pitch as usize);
            let mut image = Bitmap {
                pixels: unsafe { slice::from_raw_parts_mut(raw.data, height * row_pitch) },
                width: raw.width as usize,
                height,
                row_pitch,
            };
            let source = Bitmap {
                pixels: &*cursor.pixels,
                width: cursor.source_width as usize,
                height: cursor.source_height as usize,
                row_pitch: cursor.source_width as usize * 4,
            };
            let (x, y) = frame.image_offset;
            blend_cursor(&mut image, &source, cursor.x - x, cursor.y - y);
        }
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

/// Until when to look for outputs
#[repr(C)]
struct RawBound {
    deadline_ns: u64,
    context: *mut c_void,
    is_allowed: unsafe extern "C" fn(context: *mut c_void) -> bool,
}

/// Passes every name separately
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_capture_names(
    source: Source,
    config: *const RawConfig,
    bound: *const RawBound,
    context: *mut c_void,
    write: WriteBytes,
) {
    let config = Config::new(unsafe { &*config });
    let bound = unsafe { bound.as_ref() };
    let is_allowed = || bound.is_none_or(|bound| unsafe { (bound.is_allowed)(bound.context) });
    let bound = bound.map(|bound| wayland::Bound {
        deadline: Instant::now()
            + Duration::from_nanos(bound.deadline_ns.saturating_sub(get_now_ns())),
        is_allowed: &is_allowed,
    });
    let names = catch(|| match source {
        Source::X11 => x11::get_names(),
        Source::Wlr => wlr::get_names(bound.as_ref()),
        #[cfg(target_os = "linux")]
        Source::Kms => kms::get_names(&config),
        #[cfg(target_os = "linux")]
        Source::Kwin => kwin::get_names(&config, bound.as_ref()),
        #[cfg(target_os = "linux")]
        Source::Gamescope => Vec::new(),
        #[cfg(not(target_os = "linux"))]
        Source::Kms | Source::Kwin | Source::Gamescope => Vec::new(),
        Source::Portal => portal::get_names(&config),
    });
    for name in names.unwrap_or_default() {
        unsafe { write(context, name.as_ptr(), name.len()) };
    }
}

/// Whether the compositor of the session is the one of this source
#[unsafe(no_mangle)]
extern "C" fn rust_linux_capture_is_available(source: Source) -> bool {
    catch(|| match source {
        #[cfg(target_os = "linux")]
        Source::Kwin => kwin::is_available(),
        #[cfg(target_os = "linux")]
        Source::Gamescope => gamescope::is_available(),
        _ => false,
    })
    .unwrap_or(false)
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
        Source::Wlr => wlr::open(&config),
        #[cfg(target_os = "linux")]
        Source::Kms => kms::open(&config),
        #[cfg(target_os = "linux")]
        Source::Kwin => pipewire::open(&config, None, || kwin::open_stream(&config)),
        #[cfg(target_os = "linux")]
        Source::Gamescope => gamescope::open(&config),
        #[cfg(not(target_os = "linux"))]
        Source::Kms | Source::Kwin | Source::Gamescope => None,
        Source::Portal => pipewire::open(&config, None, || portal::open_stream(&config)),
    });
    let Some(display) = display.flatten() else {
        return ptr::null_mut();
    };
    let Info {
        geometry,
        wayland_display,
        image_offset,
        renderer,
        renderer_path,
        output_name,
        refuses_hdr,
    } = &display.info;
    unsafe {
        *info = RawInfo {
            geometry: *geometry,
            wayland_display: *wayland_display,
            image_offset: (*image_offset).into(),
            renderer: renderer.as_ref().map_or(-1, AsRawFd::as_raw_fd),
            renderer_path: renderer_path.as_ptr(),
            output_name: output_name.as_ptr(),
            refuses_hdr: *refuses_hdr,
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
unsafe extern "C" fn rust_linux_capture_is_event_driven(display: *const Display) -> bool {
    unsafe { &*display }.source.is_event_driven()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_capture_request_refresh(display: *const Display) {
    unsafe { &*display }.source.request_refresh();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_capture_commit_pending_metadata(display: *const Display) -> bool {
    catch(|| unsafe { &*display }.source.commit_pending_metadata()).unwrap_or(false)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_capture_is_hdr(display: *const Display) -> bool {
    catch(|| unsafe { &*display }.source.is_hdr()).unwrap_or(false)
}

/// False without HDR
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_capture_get_hdr_metadata(
    display: *const Display,
    metadata: *mut HdrMetadata,
) -> bool {
    let found = catch(|| unsafe { &*display }.source.get_hdr_metadata()).flatten();
    if let Some(found) = found {
        unsafe { *metadata = found };
    }
    found.is_some()
}

#[unsafe(no_mangle)]
extern "C" fn rust_linux_pixels_new() -> *mut Pixels {
    Box::into_raw(Box::default())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_pixels_free(pixels: *mut Pixels) {
    drop(unsafe { Box::from_raw(pixels) });
}
