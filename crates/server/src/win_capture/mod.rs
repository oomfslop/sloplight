//! Capturing the screen on Windows and converting it for the encoders

pub mod adapter;
mod convert;
mod cursor;
mod d3d;
mod duplication;
mod encode;
pub mod image;
mod monitor;
mod output;
mod pacing;
mod priority;
mod pushed;
mod synthetic;
mod wgc;

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use helper_ipc::desktop::is_secure;
use log::{debug, info, warn};
use parking_lot::Mutex;
use windows::Win32::Foundation::{E_INVALIDARG, RECT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_FLAG, D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
    DXGI_COLOR_SPACE_TYPE, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_FORMAT_UNKNOWN, DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_ROTATE90,
    DXGI_MODE_ROTATION_ROTATE270,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ADAPTER_DESC1, DXGI_OUTPUT_DESC, DXGI_OUTPUT_DESC1, IDXGIAdapter1, IDXGIDevice1,
    IDXGIOutput, IDXGIOutput6,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use windows::core::{Interface as _, PCSTR, PCWSTR, s, w};

use crate::desk::{self, EnteredDesktop, enter_input_desktop};
use crate::video::backend::{
    AdapterId, AmfInput, AvcodecInput, CaptureEnd, Display, EncodeParams, Frame, FrameSink,
    Geometry, HdrMetadata, Image, InputGeometry, Memory, NvencInput, Rational, StreamConfig,
};
use crate::win::get_build_number;
use crate::{ipc, settings, sunshine_vd, vdbackend};
#[cfg(feature = "pyrowave")]
use crate::{
    pyrowave,
    video::backend::{PyrowaveEncoder, PyrowaveParams},
};
use encode::{AmdInput, FfmpegInput, NvidiaInput};
use image::{D3dImage, MemoryImage};
use monitor::{Desktop, Monitor, Target};
use output::to_string;
pub use d3d::compile_shaders;
pub use output::{
    find_capture_output, get_capture_adapter_name, get_last_wgc_adapter, is_output_hdr, note_wgc_adapter};
use priority::Boost;
use pushed::Pushed;
pub use synthetic::open_synthetic_display;
use wgc::Wgc;

/// Puts this thread on the desktop that gets the input until the next call, as only its picture
/// can be captured
pub fn sync_thread_desktop() -> bool {
    thread_local! {
        static DESKTOP: RefCell<Option<EnteredDesktop>> = const { RefCell::new(None) };
    }
    DESKTOP.with_borrow_mut(|desktop| {
        *desktop = None;
        *desktop = enter_input_desktop();
        desktop.is_some()
    })
}

/// When the performance counter had the value
fn to_instant(counter: i64) -> Option<Instant> {
    let (mut frequency, mut now) = (0, 0);
    unsafe {
        QueryPerformanceFrequency(&mut frequency).ok()?;
        QueryPerformanceCounter(&mut now).ok()?;
    }
    let ago = Duration::from_nanos(
        (u128::from(now.abs_diff(counter)) * 1_000_000_000 / frequency as u128) as u64,
    );
    if counter > now {
        Some(Instant::now() + ago)
    } else {
        Instant::now().checked_sub(ago)
    }
}

fn describe_format(format: DXGI_FORMAT) -> String {
    match format {
        DXGI_FORMAT_R16G16B16A16_FLOAT => "R16G16B16A16_FLOAT".into(),
        DXGI_FORMAT_R10G10B10A2_UNORM => "R10G10B10A2_UNORM".into(),
        DXGI_FORMAT_R8G8B8A8_UNORM => "R8G8B8A8_UNORM".into(),
        DXGI_FORMAT_B8G8R8A8_UNORM => "B8G8R8A8_UNORM".into(),
        DXGI_FORMAT_B8G8R8X8_UNORM => "B8G8R8X8_UNORM".into(),
        DXGI_FORMAT(other) => format!("DXGI_FORMAT {other}"),
    }
}

fn describe_color_space(space: DXGI_COLOR_SPACE_TYPE) -> String {
    match space {
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709 => "RGB_FULL_G22_NONE_P709".into(),
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 => "RGB_FULL_G2084_NONE_P2020".into(),
        DXGI_COLOR_SPACE_TYPE(other) => format!("DXGI_COLOR_SPACE_TYPE {other}"),
    }
}

/// What encoder inputs need of the display. They hold it instead of the display.
pub struct Source {
    pub adapter: IDXGIAdapter1,
    pub adapter_description: DXGI_ADAPTER_DESC1,
    /// On the virtual desktop, whose top left corner is 0, 0
    pub rect: RECT,
    pub rotation: DXGI_MODE_ROTATION,
    pub width: u32,
    pub height: u32,
    /// Keeps the picture at its size at the top left of the encoded one, instead of scaling it
    pub is_padded: bool,
}

impl Source {
    /// The size of the images
    fn get_unrotated_size(&self) -> (u32, u32) {
        if matches!(
            self.rotation,
            DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270
        ) {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }
}

/// The captured output and the device its images are on
struct Base {
    source: Arc<Source>,
    memory: Memory,
    device: ID3D11Device,
    /// Only for the thread of the capture
    context: ID3D11DeviceContext,
    output: IDXGIOutput,
    output_description: DXGI_OUTPUT_DESC,
    /// None on old versions of Windows
    color: Option<DXGI_OUTPUT_DESC1>,
    desktop: Desktop,
    config: StreamConfig,
    /// 0/1 if it's not known
    refresh_rate: Rational,
    /// Unknown until the first frame. Threads of encoders read it for their placeholders.
    format: AtomicI32,
    /// Restored after the device is gone
    _priority: Option<Boost>,
}

// The monitor handle is only compared and passed on
unsafe impl Send for Base {}
unsafe impl Sync for Base {}

unsafe extern "C" {
    fn MH_Initialize() -> i32;
    fn MH_CreateHookApi(
        module: PCWSTR,
        name: PCSTR,
        detour: *const c_void,
        original: *mut *mut c_void,
    ) -> i32;
    fn MH_EnableHook(target: *mut c_void) -> i32;
}

/// Tells DXGI that no GPU is preferred. Else it looks at the registry, the power settings and the
/// hybrid adapter's driver to bind the process to a GPU, and moves outputs from the GPU they are
/// on to that one, which breaks desktop duplication.
unsafe extern "system" fn get_cached_hybrid_query_value(preference: *mut u32) -> i32 {
    const D3DKMT_GPU_PREFERENCE_STATE_UNSPECIFIED: u32 = 3;
    if preference.is_null() {
        return E_INVALIDARG.0;
    }
    unsafe { *preference = D3DKMT_GPU_PREFERENCE_STATE_UNSPECIFIED };
    0
}

fn prepare_process() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        MH_Initialize();
        MH_CreateHookApi(
            w!("win32u.dll"),
            s!("NtGdiDdDDIGetCachedHybridQueryValue"),
            get_cached_hybrid_query_value as *const c_void,
            std::ptr::null_mut(),
        );
        // MH_ALL_HOOKS
        MH_EnableHook(std::ptr::null_mut());
    });
}

struct OpenOptions<'a> {
    memory: Memory,
    name: &'a str,
    config: &'a StreamConfig,
    required_adapter: Option<AdapterId>,
    /// The one WGC captured on before the switch to duplication
    wgc_adapter: Option<AdapterId>,
    is_duplicated: bool,
    is_padded: bool,
}

impl Base {
    fn open(options: &OpenOptions) -> Option<Self> {
        prepare_process();
        let desktop = Desktop::get();
        let selected = output::select(
            options.name,
            options.required_adapter,
            options.wgc_adapter,
            options.is_duplicated,
        )?;
        let description = selected.output_description;
        let rect = description.DesktopCoordinates;
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
        let (left, top) = (
            rect.left - unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) },
            rect.top - unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) },
        );

        let (device, context, level) =
            output::create_device(&selected.adapter, D3D11_CREATE_DEVICE_FLAG::default())
                .inspect_err(|e| log::error!("Failed to create D3D11 device: {e}"))
                .ok()?;
        let adapter = selected.adapter_description;
        info!(
            "\nDevice Description : {}\n\
             Device Vendor ID   : 0x{:08X}\n\
             Device Device ID   : 0x{:08X}\n\
             Device Video Mem   : {} MiB\n\
             Device Sys Mem     : {} MiB\n\
             Share Sys Mem      : {} MiB\n\
             Feature Level      : 0x{:08X}\n\
             Capture size       : {width}x{height}\n\
             Offset             : {left}x{top}\n\
             Virtual Desktop    : {}x{}",
            to_string(&adapter.Description),
            adapter.VendorId,
            adapter.DeviceId,
            adapter.DedicatedVideoMemory / 1_048_576,
            adapter.DedicatedSystemMemory / 1_048_576,
            adapter.SharedSystemMemory / 1_048_576,
            level.0,
            desktop.width,
            desktop.height
        );

        let priority = priority::boost(&adapter);
        let dxgi: IDXGIDevice1 = device
            .cast()
            .inspect_err(|e| log::error!("Failed to query DXGI interface from device: {e}"))
            .ok()?;
        if unsafe { dxgi.SetGPUThreadPriority(7) }.is_err() {
            warn!(
                "Failed to increase capture GPU thread priority. Please run application as administrator for optimal performance."
            );
        }
        if let Err(e) = unsafe { dxgi.SetMaximumFrameLatency(1) } {
            warn!("Failed to set maximum frame latency: {e}");
        }

        let color = match selected.output.cast::<IDXGIOutput6>() {
            Ok(output) => Some(unsafe { output.GetDesc1() }.ok()?),
            Err(_) => None,
        };
        if let Some(color) = &color {
            info!(
                "\nColorspace         : {}\n\
                 Bits Per Color     : {}\n\
                 Red Primary        : {:?}\n\
                 Green Primary      : {:?}\n\
                 Blue Primary       : {:?}\n\
                 White Point        : {:?}\n\
                 Min Luminance      : {} nits\n\
                 Max Luminance      : {} nits\n\
                 Max Full Luminance : {} nits",
                describe_color_space(color.ColorSpace),
                color.BitsPerColor,
                color.RedPrimary,
                color.GreenPrimary,
                color.BluePrimary,
                color.WhitePoint,
                color.MinLuminance,
                color.MaxLuminance,
                color.MaxFullFrameLuminance
            );
        }

        Some(Self {
            source: Arc::new(Source {
                adapter: selected.adapter,
                adapter_description: adapter,
                rect: RECT {
                    left,
                    top,
                    right: left + width,
                    bottom: top + height,
                },
                rotation: description.Rotation,
                width: width as u32,
                height: height as u32,
                is_padded: options.is_padded,
            }),
            memory: options.memory,
            device,
            context,
            output: selected.output,
            output_description: description,
            color,
            desktop,
            config: options.config.clone(),
            refresh_rate: Rational {
                numerator: 0,
                denominator: 1,
            },
            format: AtomicI32::new(DXGI_FORMAT_UNKNOWN.0),
            _priority: priority,
        })
    }

    fn is_hdr(&self) -> bool {
        self.color
            .is_some_and(|color| color.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
    }

    fn get_format(&self) -> DXGI_FORMAT {
        DXGI_FORMAT(self.format.load(Ordering::Acquire))
    }

    /// The first captured texture decides the format. A mode can change between opening the
    /// output and capturing it, or while it's captured, so another one needs a new capture.
    fn check_texture(
        &self,
        description: &D3D11_TEXTURE2D_DESC,
        (width, height): (u32, u32),
    ) -> Result<(), CaptureEnd> {
        if (description.Width, description.Height) != (width, height) {
            info!(
                "Capture size changed [{width}x{height} -> {}x{}]",
                description.Width, description.Height
            );
            return Err(CaptureEnd::Reinit);
        }
        let format = self.get_format();
        if format == DXGI_FORMAT_UNKNOWN {
            info!("Capture format [{}]", describe_format(description.Format));
            self.format.store(description.Format.0, Ordering::Release);
        } else if format != description.Format {
            info!(
                "Capture format changed [{} -> {}]",
                describe_format(format),
                describe_format(description.Format)
            );
            return Err(CaptureEnd::Reinit);
        }
        Ok(())
    }

    /// Keeps parts of a desk's atlas at earlier pixels
    fn hold_desk_frame(&self, texture: &ID3D11Texture2D) {
        // The virtual desktop can have moved since the capture was opened
        let rect = self.source.rect;
        desk::hold_frame(
            &self.device,
            &self.context,
            texture,
            [
                rect.left + unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) },
                rect.top + unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) },
                self.source.width as i32,
                self.source.height as i32,
            ],
            self.config.framerate,
        );
    }
}

struct Shot {
    frame: Frame,
    /// What the time of the next frames is counted from
    paced_at: Option<Instant>,
}

/// A way to capture an output
trait Backend: Send {
    /// Waits for a new frame, None if there was none in time
    fn take(
        &mut self,
        base: &Base,
        sink: &mut dyn FrameSink,
        timeout: Duration,
    ) -> Result<Option<Shot>, CaptureEnd>;

    /// Called after the frame was passed on
    fn release(&mut self) -> Result<(), CaptureEnd> {
        Ok(())
    }

    /// Ends the capture for good
    fn close(&mut self) {
        let _ = self.release();
    }
}

struct WinDisplay {
    backend: Mutex<Box<dyn Backend>>,
    stop: Option<Box<dyn Fn() + Send + Sync>>,
    monitor: Monitor,
    base: Base,
}

impl WinDisplay {
    fn start(
        base: Base,
        backend: Box<dyn Backend>,
        stop: Option<Box<dyn Fn() + Send + Sync>>,
    ) -> Arc<dyn Display> {
        let target = Target {
            adapter: base.source.adapter_description.AdapterLuid.into(),
            output: base.output_description,
            is_hdr: base.color.is_some().then(|| base.is_hdr()),
        };
        Arc::new(Self {
            backend: Mutex::new(backend),
            // Only duplication has to be opened again for a change of the desktop around it
            monitor: Monitor::start(target, base.desktop, stop.is_some()),
            stop,
            base,
        })
    }
}

impl Display for WinDisplay {
    fn get_geometry(&self) -> Geometry {
        let Source {
            rect,
            width,
            height,
            ..
        } = *self.base.source;
        let desktop = self.base.desktop;
        Geometry {
            offset_x: rect.left,
            offset_y: rect.top,
            env_width: desktop.width,
            env_height: desktop.height,
            width: width as i32,
            height: height as i32,
            ..Default::default()
        }
    }

    fn get_input_geometry(&self) -> Option<InputGeometry> {
        Some(self.monitor.get_geometry())
    }

    fn get_refresh_rate(&self) -> Option<Rational> {
        Some(self.base.refresh_rate).filter(|rate| rate.numerator > 0)
    }

    fn get_adapter(&self) -> Option<AdapterId> {
        Some(self.base.source.adapter_description.AdapterLuid.into())
    }

    fn is_hdr(&self) -> bool {
        self.base.is_hdr()
    }

    fn get_hdr_metadata(&self) -> Option<HdrMetadata> {
        let color = self.base.color.filter(|_| self.base.is_hdr())?;
        // The primaries of the output are those of scRGB (Rec. 709), which the shaders convert to
        // Rec. 2020, so those and a D65 white are reported. Clients mostly use the luminances.
        Some(HdrMetadata {
            primaries: [[0.708f32, 0.292], [0.170, 0.797], [0.131, 0.046]]
                .map(|point| point.map(|value| (value * 50000.0) as u16)),
            white: [0.3127f32, 0.3290].map(|value| (value * 50000.0) as u16),
            max_display_luminance: color.MaxLuminance as u16,
            min_display_luminance: (color.MinLuminance * 10000.0) as u16,
            max_full_frame_luminance: color.MaxFullFrameLuminance as u16,
            ..Default::default()
        })
    }

    fn create_image(&self) -> Option<Box<dyn Image>> {
        if self.base.memory == Memory::System {
            return Some(Box::new(MemoryImage::default()));
        }
        let (width, height) = self.base.source.get_unrotated_size();
        Some(Box::new(D3dImage::new(width, height)))
    }

    fn fill_placeholder(&self, image: &mut dyn Image) -> bool {
        let image: &mut dyn std::any::Any = image;
        if let Some(image) = image.downcast_mut::<MemoryImage>() {
            image.clear(
                self.base.source.width as usize,
                self.base.source.height as usize,
            );
            return true;
        }
        let Some(image) = image.downcast_mut::<D3dImage>() else {
            return false;
        };
        let format = match self.base.get_format() {
            DXGI_FORMAT_UNKNOWN => DXGI_FORMAT_B8G8R8A8_UNORM,
            format => format,
        };
        let is_ready = image.prepare(&self.base.device, format).is_some();
        image.is_blank = true;
        is_ready
    }

    fn capture(&self, sink: &mut dyn FrameSink) -> CaptureEnd {
        let end = pacing::run(
            &self.base,
            &self.monitor,
            self.backend.lock().as_mut(),
            sink,
        );
        self.monitor.finish();
        end.err().unwrap_or(CaptureEnd::Stopped)
    }

    fn request_stop(&self) {
        if let Some(stop) = &self.stop {
            stop();
        }
    }

    fn prepare_for_reinit(&self) {
        self.monitor.finish();
        self.backend.lock().close();
        unsafe {
            self.base.context.ClearState();
            self.base.context.Flush();
        }
    }

    fn is_codec_supported(&self, codec: &str, config: &StreamConfig) -> bool {
        self.base.memory == Memory::System
            || encode::is_codec_supported(&self.base.source, codec, config)
    }

    fn create_avcodec_input(&self, params: &EncodeParams) -> Option<AvcodecInput> {
        if self.base.memory == Memory::System {
            return Some(AvcodecInput::Memory);
        }
        let input = FfmpegInput::new(&self.base.source, params);
        Some(AvcodecInput::Gpu(Box::new(input)))
    }

    fn create_nvenc_input(&self, params: &EncodeParams) -> Option<Box<dyn NvencInput>> {
        if self.base.memory == Memory::System {
            return None;
        }
        Some(Box::new(NvidiaInput::open(&self.base.source, params)?))
    }

    fn create_amf_input(&self, params: &EncodeParams) -> Option<Box<dyn AmfInput>> {
        if self.base.memory == Memory::System {
            return None;
        }
        Some(Box::new(AmdInput::new(&self.base.source, params)))
    }

    #[cfg(feature = "pyrowave")]
    fn create_pyrowave_encoder(&self, params: &PyrowaveParams) -> Option<Box<dyn PyrowaveEncoder>> {
        let source = &self.base.source;
        let encoder =
            pyrowave::Encoder::new(params, &source.adapter, source.rect, source.rotation)?;
        Some(Box::new(encoder))
    }
}

/// Duplication while WGC can't show the secure desktop
struct Interim {
    duplication: Box<dyn Backend>,
    checked_at: Instant,
}

impl Backend for Interim {
    fn take(
        &mut self,
        base: &Base,
        sink: &mut dyn FrameSink,
        timeout: Duration,
    ) -> Result<Option<Shot>, CaptureEnd> {
        if self.checked_at.elapsed() >= Duration::from_secs(2) {
            self.checked_at = Instant::now();
            if !is_secure() && !ipc::is_desktop_switch_recent() {
                debug!("DXGI Capture is no longer necessary, swapping back to WGC!");
                return Err(CaptureEnd::Reinit);
            }
        }
        self.duplication.take(base, sink, timeout)
    }

    fn release(&mut self) -> Result<(), CaptureEnd> {
        self.duplication.release()
    }
}

fn open_duplication(options: &OpenOptions, is_interim: bool) -> Option<Arc<dyn Display>> {
    let mut base = Base::open(options)?;
    let mut backend: Box<dyn Backend> = if options.memory == Memory::System {
        Box::new(duplication::SystemMemory::open(&mut base)?)
    } else {
        Box::new(duplication::VideoMemory::open(
            &mut base,
            options.config.is_ten_bit,
        )?)
    };
    if is_interim {
        backend = Box::new(Interim {
            duplication: backend,
            checked_at: Instant::now(),
        });
    }
    Some(WinDisplay::start(base, backend, None))
}

fn open_wgc(options: &OpenOptions) -> Option<Arc<dyn Display>> {
    let (is_secure, is_recent) = (is_secure(), ipc::is_desktop_switch_recent());
    if is_secure || is_recent {
        debug!(
            "Using DXGI fallback for WGC capture (secure desktop: {is_secure}, recent desktop switch: {is_recent})"
        );
        let options = OpenOptions {
            wgc_adapter: output::get_last_wgc_adapter().map(|(adapter, _)| adapter),
            ..*options
        };
        return open_duplication(&options, true);
    }
    let base = Base::open(&OpenOptions {
        is_duplicated: false,
        ..*options
    })?;
    let wgc = Wgc::open(&base, options.name, options.config);
    let session = wgc.get_shared_state();
    let stop = Box::new(move || session.request_stop());
    Some(WinDisplay::start(base, Box::new(wgc), Some(stop)))
}

fn open_pushed(options: &OpenOptions) -> Result<Arc<dyn Display>, &'static str> {
    if !settings::get().video.dd.use_sunshine_virtual_display_driver
        || vdbackend::classify_output(vdbackend::Driver::Sunshine, options.name) != Some(true)
    {
        return Err("the output isn't a Sunshine virtual display");
    }
    if !sunshine_vd::supports_frame_push() {
        return Err("the installed driver doesn't support it");
    }
    let open = || {
        if options.memory == Memory::System {
            return None;
        }
        let base = Base::open(&OpenOptions {
            is_duplicated: false,
            ..*options
        })?;
        let pushed = Pushed::open(&base, options.name)?;
        let is_stopped = pushed.get_stop_flag();
        let stop = Box::new(move || is_stopped.store(true, Ordering::Release));
        Some(WinDisplay::start(base, Box::new(pushed), Some(stop)))
    };
    open().ok_or("no live session could be started")
}

/// Opens the output of the name, or the first one for an empty name. `adapter` limits it to the
/// outputs of a GPU. `pads_output` shows the display 1:1 at the top left instead of scaling it
/// to the stream.
pub fn open_display(
    memory: Memory,
    name: &str,
    config: &StreamConfig,
    adapter: Option<AdapterId>,
    pads_output: bool,
) -> Option<Arc<dyn Display>> {
    let options = OpenOptions {
        memory,
        name,
        config,
        required_adapter: adapter,
        wgc_adapter: None,
        is_duplicated: true,
        is_padded: pads_output,
    };
    let mode = settings::get().video.capture;
    let mode = mode.to_str();
    let is_pushed = mode == "idd-push";
    if is_pushed {
        match open_pushed(&options) {
            Ok(display) => {
                info!("capture=idd-push initialized the live frame-push session.");
                return Some(display);
            }
            Err(reason) => {
                warn!("capture=idd-push requested; {reason}; using WGC fallback.");
            }
        }
    }
    let is_wgc_required = is_pushed || mode.starts_with("wgc");
    // Since Windows 11 23H2
    let is_wgc_default = || get_build_number().is_some_and(|build| build >= 22631);
    if is_wgc_required || mode != "ddx" && is_wgc_default() {
        let display = open_wgc(&options);
        if display.is_some() || is_wgc_required {
            return display;
        }
    }
    open_duplication(&options, false)
}

pub fn get_display_names() -> Vec<String> {
    output::enumerate_capture_outputs(true, false, None)
        .into_iter()
        .map(|output| output.name)
        .collect()
}
