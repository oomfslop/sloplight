//! Screen capture on Linux

use std::cell::RefCell;
use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};
use std::{env, panic, path::Path, ptr, thread};

use log::{Level, debug, info, log_enabled};

use crate::settings;
use crate::video::backend::{Frame, FrameSink, FreeImage, Memory, StreamConfig};
pub use crate::video::backend::{Geometry, HdrMetadata};
use crate::video::get_pace;
use crate::video::linux::{Content, LinuxImage};

mod black;
pub mod capability;
mod gamescope;
mod kms;
mod kwin;
mod nvfbc;
mod pipewire;
mod portal;
pub mod timing_trace;
mod wayland;
mod wlr;
mod x11;

pub use wayland::Bound;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    Reinit,
    Timeout,
    Interrupted,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    X11,
    Wlr,
    Kms,
    Portal,
    Kwin,
    Gamescope,
    Nvfbc,
    /// Black frames, for a client that has nothing to show or to probe encoders
    Black,
    Probe,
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
}

pub struct Config {
    memory: Memory,
    display_name: String,
    /// The GPU that allocates buffers for the compositor
    render_device: String,
    /// What the client asked for
    width: i32,
    height: i32,
    rate: (i32, i32),
    wants_hdr: bool,
    /// Whether the process has capabilities it may drop later
    is_elevated: bool,
    kms: KmsConfig,
}

/// Without XWayland
pub fn is_x11_session() -> bool {
    env::var_os("WAYLAND_DISPLAY").is_none() && env::var_os("DISPLAY").is_some()
}

impl Config {
    /// To look for displays
    pub fn new(memory: Memory) -> Self {
        let video = settings::get().video;
        Self {
            memory,
            display_name: String::new(),
            render_device: String::new(),
            width: 0,
            height: 0,
            rate: (0, 0),
            wants_hdr: false,
            is_elevated: capability::is_permitted(&capability::ALL),
            kms: KmsConfig {
                active_output: settings::get_active_output().to_str(),
                needs_cuda_import: memory == Memory::Cuda,
                is_nvenc_forced: matches!(video.encoder.to_bytes(), b"nvenc" | b"nvenc_legacy"),
                skips_nvidia: memory == Memory::Vaapi,
                avoids_non_atomic: is_x11_session() && video.capture.to_bytes() != b"kms",
                is_sandboxed: env::var_os("APPIMAGE").is_some()
                    || Path::new("/.flatpak-info").exists(),
            },
        }
    }

    pub fn for_stream(memory: Memory, display_name: &str, stream: &StreamConfig) -> Self {
        let rate = get_pace(stream, None);
        Self {
            display_name: display_name.to_owned(),
            render_device: crate::video::linux::get_render_device(),
            width: stream.width,
            height: stream.height,
            rate: (rate.numerator, rate.denominator),
            wants_hdr: stream.is_ten_bit && !stream.forces_sdr,
            ..Self::new(memory)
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

pub struct Display {
    pub info: Info,
    pub source: Box<dyn Capture>,
}

#[derive(Default)]
pub struct Info {
    pub geometry: Geometry,
    /// Of the compositor that fills surfaces, valid while the source is
    pub wayland_display: WaylandDisplay,
    /// Where the output is in its surfaces
    pub image_offset: (i32, i32),
    /// The GPU that encodes, None for any
    pub renderer: Option<OwnedFd>,
    pub renderer_path: String,
    pub output_name: String,
    pub refuses_hdr: bool,
    /// Whether the compositor could be asked for surfaces the encoder imports
    pub has_importable_surfaces: bool,
}

pub struct WaylandDisplay(pub *mut std::ffi::c_void);

impl Default for WaylandDisplay {
    fn default() -> Self {
        Self(ptr::null_mut())
    }
}

pub trait Capture: Send + Sync {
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

#[derive(Default)]
pub struct Plane {
    pub fd: Option<OwnedFd>,
    pub pitch: u32,
    pub offset: u32,
}

/// A DMA-BUF
#[derive(Default)]
pub struct Surface {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub planes: [Plane; 4],
    /// Never copy it through the CPU
    pub requires_direct_import: bool,
}

/// Packed ARGB8888
#[derive(Clone, Default)]
pub struct Cursor {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    /// Of the pixels
    pub serial: u64,
    pub pixels: Vec<u8>,
}

#[derive(Clone, Default)]
pub struct GammaLut {
    pub serial: u64,
    /// Empty for none
    pub entries: Vec<[u16; 3]>,
}

#[derive(Default)]
pub struct SurfaceFrame<'a> {
    pub surface: Surface,
    timestamp_ns: u64,
    /// 0 for none
    host_processing_ns: u64,
    pub cursor: Option<&'a Cursor>,
    /// Where the image is in the surface, whose coordinates the cursor has
    pub image_offset: (i32, i32),
    pub gamma: Option<&'a GammaLut>,
}

/// What a display does with the surfaces of its source
pub trait SurfaceTarget {
    /// Whether images take over surfaces instead of copying them
    fn keeps_surfaces(&self) -> bool;

    fn fill(&self, image: &mut LinuxImage, frame: SurfaceFrame) -> Status;
}

/// The images of the capture that runs
pub struct Frames<'a> {
    sink: RefCell<&'a mut dyn FrameSink>,
    target: &'a dyn SurfaceTarget,
    pulled: RefCell<Option<Pulled>>,
}

struct Pulled {
    image: FreeImage,
    captured_at: Option<Instant>,
    processed_at: Option<Instant>,
}

fn get_instant(time_ns: u64) -> Option<Instant> {
    let age = Duration::from_nanos(get_now_ns().saturating_sub(time_ns));
    Instant::now().checked_sub(age).filter(|_| time_ns != 0)
}

impl<'a> Frames<'a> {
    pub fn new(sink: &'a mut dyn FrameSink, target: &'a dyn SurfaceTarget) -> Self {
        Self {
            sink: RefCell::new(sink),
            target,
            pulled: RefCell::default(),
        }
    }

    fn has_cursor(&self) -> bool {
        self.sink.borrow().has_cursor()
    }

    /// Takes a free image, false once the capture has to end
    fn pull(&self) -> bool {
        // Back to the free ones first
        *self.pulled.borrow_mut() = None;
        let pulled = self.sink.borrow_mut().pull().map(|image| Pulled {
            image,
            captured_at: None,
            processed_at: None,
        });
        *self.pulled.borrow_mut() = pulled;
        self.pulled.borrow().is_some()
    }

    /// Passes the pulled image on, or that there is no new frame; false once the capture has to end
    fn push(&self, is_captured: bool) -> bool {
        let pulled = self.pulled.borrow_mut().take().filter(|_| is_captured);
        let mut sink = self.sink.borrow_mut();
        let flow = match pulled {
            Some(pulled) => sink.push(Frame {
                image: pulled.image.share(),
                captured_at: pulled.captured_at,
                processed_at: pulled.processed_at,
                is_placeholder: false,
            }),
            None => sink.report_idle(),
        };
        flow.is_continue()
    }

    fn keeps_surfaces(&self) -> bool {
        self.target.keeps_surfaces()
    }

    fn fill(
        &self,
        captured_ns: u64,
        processed_ns: u64,
        fill: impl FnOnce(&mut LinuxImage) -> Status,
    ) -> Status {
        let mut pulled = self.pulled.borrow_mut();
        let Some(pulled) = &mut *pulled else {
            return Status::Error;
        };
        pulled.captured_at = get_instant(captured_ns);
        pulled.processed_at = get_instant(processed_ns);
        match pulled.image.get_mut::<LinuxImage>() {
            Some(image) => fill(image),
            None => Status::Error,
        }
    }

    /// Fills the pulled image, and leaves the previous pixels of the image in `pixels`, which
    /// keeps their allocations in use
    fn fill_pixels(&self, pixels: &mut Vec<u8>, row_pitch: usize, timestamp_ns: u64) -> Status {
        self.fill(timestamp_ns, 0, |image| {
            let content = Content::Memory {
                data: std::mem::take(pixels),
                row_pitch,
            };
            if let Content::Memory { data, .. } = std::mem::replace(&mut image.content, content) {
                *pixels = data;
            }
            Status::Ok
        })
    }

    /// Hands the surface to the pulled image, or copies it there
    fn fill_surface(&self, frame: SurfaceFrame) -> Status {
        self.fill(frame.timestamp_ns, frame.host_processing_ns, |image| {
            self.target.fill(image, frame)
        })
    }
}

/// The clock of the timestamps from the kernel and compositors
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
pub struct Bitmap<P> {
    pub pixels: P,
    pub width: usize,
    pub height: usize,
    pub row_pitch: usize,
}

/// Blends a tightly packed premultiplied ARGB cursor
pub fn blend_cursor(image: &mut Bitmap<&mut [u8]>, cursor: &Bitmap<&[u8]>, x: i32, y: i32) {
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

/// `bound` limits how long to look, for sources that can take long
pub fn get_names(source: Source, config: &Config, bound: Option<&Bound>) -> Vec<String> {
    catch(|| match source {
        Source::X11 => x11::get_names(),
        Source::Wlr => wlr::get_names(bound),
        Source::Kms => kms::get_names(config),
        Source::Portal => portal::get_names(config),
        Source::Kwin => kwin::get_names(bound),
        Source::Nvfbc => nvfbc::get_names(),
        Source::Gamescope | Source::Black | Source::Probe => Vec::new(),
    })
    .unwrap_or_default()
}

pub use gamescope::import_x11_display;
pub use gamescope::is_available as is_gamescope_available;
pub use kwin::is_available as is_kwin_available;

pub fn open(source: Source, config: &Config) -> Option<Display> {
    catch(|| match source {
        Source::X11 => x11::open(config),
        Source::Wlr => wlr::open(config),
        Source::Kms => kms::open(config),
        Source::Portal => pipewire::open(config, None, || portal::open_stream(config)),
        Source::Kwin => pipewire::open(config, None, || kwin::open_stream(config)),
        Source::Gamescope => gamescope::open(config),
        Source::Nvfbc => nvfbc::open(config),
        Source::Black | Source::Probe => Some(black::open(config, source == Source::Black)),
    })
    .flatten()
}
