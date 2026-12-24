//! The conversion from SDR to HDR, in NVIDIA's NGX behind a DLL that's built with its SDK

use std::ffi::{c_int, c_void};
use std::mem::{self, transmute};
use std::ptr::NonNull;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};
use parking_lot::Mutex;
use windows::Win32::Foundation::FreeLibrary;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11ShaderResourceView, ID3D11Texture2D,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
    LoadLibraryExW,
};
use windows::core::{HSTRING, Interface as _, s};

use super::Values;

const CREATE_TIMEOUT: Duration = Duration::from_secs(8);

struct Shim {
    create: unsafe extern "C" fn(device: *mut c_void) -> *mut c_void,
    convert: unsafe extern "C" fn(
        feature: *mut c_void,
        input: *mut c_void,
        contrast: c_int,
        saturation: c_int,
        middle_gray: c_int,
        peak_brightness: c_int,
    ) -> *mut c_void,
    destroy: unsafe extern "C" fn(feature: *mut c_void),
}

static SHIM: OnceLock<Option<Shim>> = OnceLock::new();
/// NGX keeps state of the whole process, so one encoder at a time calls it
static NGX: Mutex<()> = Mutex::new(());
/// A call never returned, so the lock may never be free again
static IS_WEDGED: AtomicBool = AtomicBool::new(false);

impl Shim {
    fn load() -> Option<Self> {
        let path = std::env::current_exe()
            .ok()?
            .with_file_name("vibeshine_truehdr.dll");
        let flags = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS;
        let library = unsafe { LoadLibraryExW(&HSTRING::from(path.as_path()), None, flags) }
            .inspect_err(|e| {
                warn!(
                    "RTX HDR: vibeshine_truehdr.dll not found or failed to load ({e}); RTX HDR disabled."
                );
            })
            .ok()?;
        let shim = unsafe {
            GetProcAddress(library, s!("VBSTrueHDR_Create"))
                .zip(GetProcAddress(library, s!("VBSTrueHDR_Convert")))
                .zip(GetProcAddress(library, s!("VBSTrueHDR_Destroy")))
                .map(|((create, convert), destroy)| Self {
                    create: transmute::<unsafe extern "system" fn() -> isize, _>(create),
                    convert: transmute::<unsafe extern "system" fn() -> isize, _>(convert),
                    destroy: transmute::<unsafe extern "system" fn() -> isize, _>(destroy),
                })
        };
        if shim.is_none() {
            warn!("RTX HDR: vibeshine_truehdr.dll is missing expected exports.");
            let _ = unsafe { FreeLibrary(library) };
        }
        shim
    }
}

struct Feature {
    shim: &'static Shim,
    handle: NonNull<c_void>,
}

// SAFETY: it's made on a helper thread, then only used by its owner
unsafe impl Send for Feature {}

impl Feature {
    fn create(device: &ID3D11Device) -> Option<Self> {
        let _ngx = NGX.lock();
        let shim = SHIM.get_or_init(Shim::load).as_ref()?;
        let handle = NonNull::new(unsafe { (shim.create)(device.as_raw()) })?;
        Some(Self { shim, handle })
    }
}

impl Drop for Feature {
    fn drop(&mut self) {
        unsafe { (self.shim.destroy)(self.handle.as_ptr()) };
    }
}

enum State {
    New,
    Creating {
        feature: Receiver<Option<Feature>>,
        since: Instant,
    },
    Ready(Feature),
    Unavailable,
}

struct Output {
    /// Keeps the texture alive, so that its address isn't reused while it's compared
    view: ID3D11ShaderResourceView,
    texture: NonNull<c_void>,
}

pub struct Converted<'a> {
    /// Linear, with 1 for 80 nits, times the scale
    pub view: &'a ID3D11ShaderResourceView,
    /// To multiply the values by: above 1 for peaks over 1000 nits
    pub luminance_scale: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Still being created, or there is none on this PC
    NotReady,
    /// For this image
    Failed,
}

/// Converts images on one device. It has to be dropped on the thread that uses it.
pub struct TrueHdr {
    output: Option<Output>,
    state: State,
    /// The peak and middle gray last logged
    compensated: Option<(i32, i32)>,
}

// SAFETY: D3D11 resources are free-threaded
unsafe impl Send for TrueHdr {}

impl TrueHdr {
    pub fn new() -> Self {
        Self {
            output: None,
            state: State::New,
            compensated: None,
        }
    }

    /// Creates the feature on a helper thread: while a virtual display changes its mode, it can
    /// block in the kernel for as long as that takes
    pub(super) fn poll(&mut self, device: &ID3D11Device) -> bool {
        match &self.state {
            State::Ready(_) => return true,
            State::Unavailable => return false,
            _ if IS_WEDGED.load(Ordering::Acquire) => return false,
            State::New => {
                let (sender, feature) = mpsc::channel();
                let device = device.clone();
                thread::spawn(move || {
                    let created = Feature::create(&device);
                    drop(device);
                    let _ = sender.send(created);
                });
                self.state = State::Creating {
                    feature,
                    since: Instant::now(),
                };
                debug!(
                    "RTX HDR: TrueHDR feature creation started asynchronously; streaming through SDR-to-PQ until it is ready."
                );
                return false;
            }
            State::Creating { feature, since } => match feature.try_recv() {
                Ok(Some(feature)) => self.state = State::Ready(feature),
                Err(TryRecvError::Empty) if since.elapsed() < CREATE_TIMEOUT => return false,
                Err(TryRecvError::Empty) => {
                    IS_WEDGED.store(true, Ordering::Release);
                    self.state = State::Unavailable;
                    error!(
                        "RTX HDR: TrueHDR feature creation did not complete within {}s (display stack likely mid-mode-change); abandoning it and disabling TrueHDR for this process. Streaming continues on the SDR-to-PQ path.",
                        CREATE_TIMEOUT.as_secs()
                    );
                    return false;
                }
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    self.state = State::Unavailable;
                    info!("RTX HDR: TrueHDR unavailable on this GPU/driver/runtime.");
                    return false;
                }
            },
        }
        info!("RTX HDR: TrueHDR feature ready -- SDR->HDR synthesis available.");
        true
    }

    /// Converts a BGRA8, RGBA8 or RGB10A2 texture nothing else uses. Never blocks for long: the
    /// feature is created in the background, over the first calls.
    pub fn convert(
        &mut self,
        device: &ID3D11Device,
        input: &ID3D11Texture2D,
        values: &Values,
    ) -> Result<Converted<'_>, Error> {
        static WARNED_BUSY: AtomicBool = AtomicBool::new(false);

        if !self.poll(device) {
            return Err(Error::NotReady);
        }
        let State::Ready(feature) = &self.state else {
            return Err(Error::NotReady);
        };

        // NGX takes peaks up to 2000 nits, but clips its output near 1000
        let mut peak = values.peak_brightness.clamp(400, 2000);
        let mut middle_gray = values.middle_gray;
        let luminance_scale = (peak as f32 / 1000.0).max(1.0);
        if luminance_scale > 1.0 {
            middle_gray = ((middle_gray as f32 / luminance_scale).round() as i32).clamp(10, 100);
            let compensated = Some((peak, values.middle_gray));
            if self.compensated != compensated {
                info!(
                    "RTX HDR: compensating for the NGX 1000-nit output ceiling (requested peak={peak} nits, NGX middleGray={}->{middle_gray}, post-scale={luminance_scale}x).",
                    values.middle_gray
                );
                self.compensated = compensated;
            }
            peak = 1000;
        } else {
            self.compensated = None;
        }

        if IS_WEDGED.load(Ordering::Acquire) {
            return Err(Error::Failed);
        }
        let Some(ngx) = NGX.try_lock_for(Duration::from_millis(250)) else {
            if !WARNED_BUSY.swap(true, Ordering::AcqRel) {
                warn!(
                    "RTX HDR: TrueHDR is busy in another session; streaming this frame through the SDR-to-PQ path instead of waiting on it."
                );
            }
            return Err(Error::Failed);
        };
        let texture = unsafe {
            (feature.shim.convert)(
                feature.handle.as_ptr(),
                input.as_raw(),
                values.contrast,
                values.saturation,
                middle_gray,
                peak,
            )
        };
        drop(ngx);
        let texture = NonNull::new(texture).ok_or(Error::Failed)?;

        if self.output.as_ref().map(|output| output.texture) != Some(texture) {
            self.output = None;
            let mut view = None;
            let raw = texture.as_ptr();
            unsafe {
                let texture = ID3D11Texture2D::from_raw_borrowed(&raw).ok_or(Error::Failed)?;
                device.CreateShaderResourceView(texture, None, Some(&mut view))
            }
            .inspect_err(|e| error!("RTX HDR: couldn't read the TrueHDR output: {e}"))
            .map_err(|_| Error::Failed)?;
            self.output = view.map(|view| Output { view, texture });
        }
        let output = self.output.as_ref().ok_or(Error::Failed)?;
        Ok(Converted {
            view: &output.view,
            luminance_scale,
        })
    }
}

impl Drop for TrueHdr {
    fn drop(&mut self) {
        let State::Ready(feature) = mem::replace(&mut self.state, State::Unavailable) else {
            return;
        };
        self.output = None;
        let timeout = if IS_WEDGED.load(Ordering::Acquire) {
            Duration::ZERO
        } else {
            Duration::from_secs(5)
        };
        let Some(ngx) = NGX.try_lock_for(timeout) else {
            warn!(
                "RTX HDR: abandoning the TrueHDR feature without destroying it because the shim is wedged."
            );
            mem::forget(feature);
            return;
        };
        // Releasing the device of a virtual display that is changing its mode or being removed
        // can block in the kernel for good, which must not stop other encoders
        drop(ngx);
        drop(feature);
    }
}
