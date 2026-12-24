//! The helper's run: sets the process up, starts the capture the server asked for and watches
//! for what ends it

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use helper_ipc::pipe::Pipe;
use helper_ipc::wgc::{Config, DESKTOP_SWITCH, FLAG_FORCE_SDR, Message};
use helper_ipc::{desktop, logging};
use log::{debug, error, info, warn};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::GraphicsCaptureItem;
use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH, D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME,
    D3DKMTSetProcessSchedulingPriorityClass,
};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MONITORINFOEXW,
    MonitorFromWindow,
};
use windows::Win32::System::Threading::{
    AVRT_PRIORITY_HIGH, AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority, GetCurrentProcess,
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_SYSTEM_DESKTOPSWITCH, GetDesktopWindow, MSG, PM_REMOVE, PeekMessageW,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
};
use windows::core::{BOOL, w};

use crate::capture::Capture;
use crate::connection::{connect, start_receiving};
use crate::device::{Device, Output, Size};

/// Above other work, so that games don't delay frames
pub fn raise_thread_priority() -> bool {
    if let Err(e) = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) } {
        error!("Failed to set thread priority: {e}");
        return false;
    }
    let mut index = 0;
    let task = unsafe {
        AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index)
            .or_else(|_| AvSetMmThreadCharacteristicsW(w!("Games"), &mut index))
    };
    match task {
        Ok(task) => {
            if let Err(e) = unsafe { AvSetMmThreadPriority(task, AVRT_PRIORITY_HIGH) } {
                warn!("Failed to set MMCSS thread priority: {e}");
            }
            true
        }
        Err(e) => {
            error!("Failed to set MMCSS characteristics: {e}");
            false
        }
    }
}

fn raise_gpu_priority() {
    for (priority, name) in [
        (D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME, "REALTIME"),
        (D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH, "HIGH"),
    ] {
        let status =
            unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), priority) };
        if status.is_ok() {
            info!("GPU scheduling priority set to {name} for optimal capture performance");
            return;
        }
        // REALTIME needs a privilege the user's token may lack
        warn!(
            "Failed to set GPU scheduling priority to {name}: {}",
            status.0
        );
    }
}

/// The monitor with the config's display name, waited for as it can lag behind a topology
/// change; the primary one without a name. Never another one, which would get the input meant
/// for the missing one.
fn find_monitor(config: &Config) -> Option<HMONITOR> {
    struct Search<'a> {
        name: &'a [u16; 32],
        found: Option<HMONITOR>,
    }
    unsafe extern "system" fn visit(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        search: LPARAM,
    ) -> BOOL {
        let search = unsafe { &mut *(search.0 as *mut Search) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        let until_nul = |name: &[u16; 32]| name.iter().position(|&c| c == 0).unwrap_or(32);
        if unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast()) }.as_bool()
            && info.szDevice[..until_nul(&info.szDevice)] == search.name[..until_nul(search.name)]
        {
            search.found = Some(monitor);
        }
        search.found.is_none().into()
    }
    if config.display_name[0] == 0 {
        let monitor = unsafe { MonitorFromWindow(GetDesktopWindow(), MONITOR_DEFAULTTOPRIMARY) };
        return (!monitor.is_invalid()).then_some(monitor);
    }
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        let mut search = Search {
            name: &config.display_name,
            found: None,
        };
        let context = LPARAM((&raw mut search) as isize);
        let _ = unsafe { EnumDisplayMonitors(None, None, Some(visit), context) };
        if search.found.is_some() || Instant::now() >= deadline {
            return search.found;
        }
        sleep(Duration::from_millis(100));
    }
}

fn create_item(config: &Config, name: &str) -> Option<GraphicsCaptureItem> {
    let attempts = 8;
    for attempt in 0..=attempts {
        if attempt > 0 {
            sleep(Duration::from_millis(250));
        }
        let Some(monitor) = find_monitor(config) else {
            warn!(
                "Could not find requested monitor '{name}'; capture must be reinitialized when the target is available."
            );
            if attempt == 0 {
                return None;
            }
            continue;
        };
        let item = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .and_then(|interop| unsafe { interop.CreateForMonitor(monitor) });
        match item {
            Ok(item) => return Some(item),
            Err(e) => warn!(
                "Failed to create GraphicsCaptureItem for monitor (attempt {attempt}/{attempts}): {e}"
            ),
        }
    }
    error!("Failed to create GraphicsCaptureItem after retries");
    None
}

thread_local! {
    static DESKTOP_SWITCHED: Cell<bool> = const { Cell::new(false) };
}

unsafe extern "system" fn note_desktop_switch(
    _: HWINEVENTHOOK,
    _: u32,
    _: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    DESKTOP_SWITCHED.set(true);
}

/// Tells the server once a UAC prompt or the lock screen takes over, which only it can capture
#[derive(Default)]
struct DesktopWatch {
    is_secure: bool,
    /// The event can come before the switch: until then, it may still turn out a secure one
    check_until: Option<Instant>,
}

impl DesktopWatch {
    fn poll(&mut self, pipe: &Pipe) {
        let switched = DESKTOP_SWITCHED.replace(false);
        if !switched && self.check_until.is_none() {
            return;
        }
        let is_secure = desktop::is_secure();
        if switched {
            info!(
                "Desktop switch detected! Secure desktop: {}",
                if is_secure { "YES" } else { "NO" }
            );
        }
        if is_secure {
            self.check_until = None;
            if !std::mem::replace(&mut self.is_secure, true) {
                info!("Secure desktop detected - sending notification to main process");
                if !pipe.send(&[DESKTOP_SWITCH], 5000) {
                    warn!("Desktop switch detected, but the main process pipe is not connected");
                }
            }
        } else if switched {
            if std::mem::replace(&mut self.is_secure, false) {
                info!("Returned to normal desktop");
                self.check_until = None;
            } else {
                self.check_until = Some(Instant::now() + Duration::from_secs(1));
            }
        } else if self
            .check_until
            .is_some_and(|until| Instant::now() >= until)
        {
            debug!("Desktop switch settled without entering secure desktop; ignoring reinit");
            self.check_until = None;
        }
    }
}

/// None when the capture didn't start
pub fn run() -> Option<()> {
    let logs = std::env::var_os("APPDATA")
        .map(|data| PathBuf::from(data).join("Sunshine"))
        .unwrap_or_else(std::env::temp_dir);
    logging::init(2, &logs.join("sunshine_wgc_helper.log"));
    let Some(name) = std::env::args().nth(1) else {
        error!("Usage: sunshine_wgc_capture <pipe_name_guid>");
        return None;
    };
    info!("Using pipe name: {name}");

    if let Err(e) =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
    {
        warn!("Failed to set DPI awareness, display scaling issues may occur: {e}");
    }
    raise_gpu_priority();
    if !raise_thread_priority() {
        return None;
    }
    if let Err(e) = unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
        error!("System initialization failed, exiting: {e}");
        return None;
    }

    info!("Starting Windows Graphics Capture helper process...");
    let pipe = Arc::new(connect(&name)?);
    let (control, configs, receiving) = start_receiving(&pipe);
    let Ok(config) = configs.recv_timeout(Duration::from_secs(5)) else {
        error!("Timed out waiting for config data from main process (5000ms)");
        return None;
    };
    logging::set_min_level(config.log_level);
    let length = config.display_name.iter().position(|&c| c == 0);
    let display_name = String::from_utf16_lossy(
        &config.display_name[..length.unwrap_or(config.display_name.len())],
    );
    info!(
        "Received config data: hdr: {}, advanced color: {}, display: '{display_name}', adapter LUID: {:x}:{:x}, target_fps: {}, activity_admission_fps: {}, min_update_interval_100ns: {}, initial_buffers: {}, max_buffers: {}, flags: {:#x}",
        config.dynamic_range,
        config.advanced_color,
        config.adapter_luid.HighPart,
        config.adapter_luid.LowPart,
        config.target_fps,
        config.admission_fps,
        config.min_update_interval,
        config.initial_buffers,
        config.max_buffers,
        config.flags,
    );

    let fail = |what: &str, e: windows::core::Error| error!("{what} failed: {e}");
    let device = Device::create(config.adapter_luid)
        .map_err(|e| fail("D3D11 device initialization", e))
        .ok()?;
    let item = create_item(&config, &display_name)?;
    let item_size = item
        .Size()
        .map_err(|e| fail("Reading the capture size", e))
        .ok()?;
    // Mode changes, DWM restarts and monitor removals end the frames without an error
    let closed = Arc::new(AtomicBool::new(false));
    let is_closed = closed.clone();
    let _ = item.Closed(&TypedEventHandler::new(move |_, _| {
        warn!("GraphicsCaptureItem closed; shutting down so capture can be reinitialized");
        is_closed.store(true, Ordering::Release);
        Ok(())
    }));
    let hdr = (config.dynamic_range != 0 || config.advanced_color != 0)
        && config.flags & FLAG_FORCE_SDR == 0;
    let size = Size {
        width: item_size.Width as u32,
        height: item_size.Height as u32,
        format: if hdr {
            DXGI_FORMAT_R16G16B16A16_FLOAT
        } else {
            DXGI_FORMAT_B8G8R8A8_UNORM
        },
    };
    let output = Output::create(&device.device, size)
        .map_err(|e| fail("Creating the shared texture", e))
        .ok()?;
    if !pipe.send(output.get_shared().as_bytes(), 5000) {
        error!("Failed to send the shared texture to main process");
        return None;
    }
    info!("Duplicated handle data sent successfully to main process");

    // Before the capture, so no switch is missed
    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_DESKTOPSWITCH,
            EVENT_SYSTEM_DESKTOPSWITCH,
            None,
            Some(note_desktop_switch),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook.is_invalid() {
        error!("Failed to set up desktop switch hook");
    }
    let mut capture = Capture::start(config, control, device, output, size, &item)
        .map_err(|e| fail("Starting the capture", e))
        .ok()?;

    let mut desktop = DesktopWatch::default();
    while pipe.is_connected() && !closed.load(Ordering::Acquire) {
        let mut message = MSG::default();
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe { DispatchMessageW(&message) };
        }
        desktop.poll(&pipe);
        capture.update_cursor();
        sleep(Duration::from_millis(1));
    }
    if closed.load(Ordering::Acquire) {
        info!("Capture item closed, shutting down...");
    } else {
        info!("Main process disconnected, shutting down...");
    }
    // The server restarts the capture once the pipe breaks, which closing the client's end does.
    // Before the capture, which can hang in the graphics driver.
    pipe.disconnect();
    let _ = receiving.join();
    drop(pipe);
    drop(capture);
    info!("WGC Helper process terminated");
    logging::flush();
    Some(())
}
