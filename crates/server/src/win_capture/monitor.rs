//! Watches the captured output for changes the capture has to end for, and the desktop around it

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use log::{debug, warn};
use parking_lot::{Condvar, Mutex};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Display::{AdvancedColorKind, DisplayInformation};
use windows::System::{DispatcherQueueController, DispatcherQueueHandler};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_OUTPUT_DESC, IDXGIFactory1, IDXGIOutput6,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::{
    CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_DEDICATED,
    DispatcherQueueOptions, RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface as _, Result};

use super::output::{enumerate_adapters, enumerate_outputs};
use crate::video::backend::{AdapterId, InputGeometry};

#[windows::core::interface("7449121c-382b-4705-8da7-a795ba482013")]
unsafe trait IDisplayInformationStaticsInterop: IUnknown {
    // Of IInspectable
    unsafe fn get_iids(&self) -> HRESULT;
    unsafe fn get_runtime_class_name(&self) -> HRESULT;
    unsafe fn get_trust_level(&self) -> HRESULT;

    unsafe fn get_for_window(
        &self,
        window: HWND,
        iid: *const GUID,
        result: *mut *mut c_void,
    ) -> HRESULT;
    unsafe fn get_for_monitor(
        &self,
        monitor: HMONITOR,
        iid: *const GUID,
        result: *mut *mut c_void,
    ) -> HRESULT;
}

/// The virtual desktop
#[derive(Clone, Copy, PartialEq)]
pub struct Desktop {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Desktop {
    /// Without a size on failure, as while the displays change
    pub fn get() -> Self {
        unsafe {
            Self {
                x: GetSystemMetrics(SM_XVIRTUALSCREEN),
                y: GetSystemMetrics(SM_YVIRTUALSCREEN),
                width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
                height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
            }
        }
    }
}

#[derive(Clone, Copy)]
pub struct Target {
    pub adapter: AdapterId,
    pub output: DXGI_OUTPUT_DESC,
    /// None if it's not known
    pub is_hdr: Option<bool>,
}

// The monitor handle is only compared and passed on
unsafe impl Send for Target {}

struct Published {
    geometry: InputGeometry,
    /// The capture ended
    is_final: bool,
}

struct Shared {
    id: u64,
    published: Mutex<Published>,
    needs_reinit: AtomicBool,
    is_stopped: AtomicBool,
    is_dirty: Mutex<bool>,
    changed: Condvar,
}

impl Shared {
    fn request_reinit(&self, reason: std::fmt::Arguments) {
        if !self.needs_reinit.swap(true, Ordering::AcqRel) {
            debug!(
                "Capture restart request: source=output-monitor reason={reason} monitor_id={}",
                self.id
            );
        }
    }

    fn wake(&self) {
        *self.is_dirty.lock() = true;
        self.changed.notify_all();
    }

    fn invalidate(&self) {
        let geometry = &mut self.published.lock().geometry;
        if geometry.is_valid {
            geometry.sequence += 1;
            geometry.is_valid = false;
        }
    }
}

pub struct Monitor {
    shared: Arc<Shared>,
    keeps_capture: bool,
    worker: Option<JoinHandle<()>>,
}

impl Monitor {
    /// `keeps_capture` lets the capture go on when only the desktop around the output changes
    pub fn start(target: Target, desktop: Desktop, keeps_capture: bool) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let geometry = get_geometry(&target, desktop);
        let shared = Arc::new(Shared {
            id,
            published: Mutex::new(Published {
                geometry: InputGeometry {
                    generation: id,
                    sequence: 1,
                    // The first look at the output confirms it
                    is_valid: !keeps_capture,
                    ..geometry
                },
                is_final: false,
            }),
            needs_reinit: AtomicBool::new(false),
            is_stopped: AtomicBool::new(false),
            is_dirty: Mutex::new(true),
            changed: Condvar::new(),
        });
        let watch = Watch {
            shared: shared.clone(),
            target,
            desktop,
            keeps_capture,
            is_geometry_valid: !keeps_capture,
            factory: None,
            failing_since: None,
            next_poll: Instant::now(),
        };
        Self {
            shared,
            keeps_capture,
            worker: Some(thread::spawn(move || watch.run())),
        }
    }

    pub fn get_id(&self) -> u64 {
        self.shared.id
    }

    pub fn needs_reinit(&self) -> bool {
        self.shared.needs_reinit.load(Ordering::Acquire)
    }

    pub fn get_geometry(&self) -> InputGeometry {
        self.shared.published.lock().geometry
    }

    /// Invalidates the geometry for good
    pub fn finish(&self) {
        self.shared.published.lock().is_final = true;
        self.shared.invalidate();
        self.shared.wake();
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.shared.is_stopped.store(true, Ordering::Release);
        self.shared.wake();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn get_geometry(target: &Target, desktop: Desktop) -> InputGeometry {
    let rect = target.output.DesktopCoordinates;
    InputGeometry {
        offset_x: rect.left.wrapping_sub(desktop.x),
        offset_y: rect.top.wrapping_sub(desktop.y),
        desktop_width: desktop.width,
        desktop_height: desktop.height,
        ..Default::default()
    }
}

struct Watch {
    shared: Arc<Shared>,
    target: Target,
    /// As last published
    desktop: Desktop,
    keeps_capture: bool,
    is_geometry_valid: bool,
    /// Of the last look at the output
    factory: Option<IDXGIFactory1>,
    failing_since: Option<Instant>,
    next_poll: Instant,
}

impl Watch {
    fn run(mut self) {
        let is_initialized = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok();
        let events = ColorEvents::subscribe(&self.shared, &self.target)
            .inspect_err(|e| debug!("No display color events: {e}"))
            .ok();
        debug!(
            "Display color monitoring: {} monitor_id={}",
            if events.is_some() {
                "AdvancedColorInfoChanged events"
            } else {
                "background polling fallback"
            },
            self.shared.id
        );
        let shared = self.shared.clone();
        while !shared.is_stopped.load(Ordering::Acquire)
            && !shared.needs_reinit.load(Ordering::Acquire)
            && !shared.published.lock().is_final
        {
            if !self.check(events.is_some()) {
                break;
            }
            let mut is_dirty = shared.is_dirty.lock();
            if !*is_dirty && !shared.is_stopped.load(Ordering::Acquire) {
                shared
                    .changed
                    .wait_for(&mut is_dirty, Duration::from_millis(100));
            }
        }
        drop(events);
        if is_initialized {
            unsafe { RoUninitialize() };
        }
    }

    /// False once the capture has to end
    fn check(&mut self, has_events: bool) -> bool {
        let is_notified = std::mem::take(&mut *self.shared.is_dirty.lock());
        let is_stale = self
            .factory
            .as_ref()
            .is_some_and(|factory| !unsafe { factory.IsCurrent() }.as_bool());
        let desktop = Desktop::get();
        let is_known = desktop.width > 0 && desktop.height > 0;
        if !self.keeps_capture && is_known && desktop != self.desktop {
            let (from, to) = (self.desktop, desktop);
            self.shared.request_reinit(format_args!(
                "input-geometry captured_desktop={},{},{},{} observed_desktop={},{},{},{}",
                from.x, from.y, from.width, from.height, to.x, to.y, to.width, to.height
            ));
            return false;
        }
        let needs_geometry =
            self.keeps_capture && (!self.is_geometry_valid || desktop != self.desktop);
        let polls = !has_events || self.failing_since.is_some() || self.keeps_capture;
        if !is_notified
            && !is_stale
            && !needs_geometry
            && !(polls && Instant::now() >= self.next_poll)
        {
            return true;
        }

        self.next_poll = Instant::now() + Duration::from_secs(1);
        let Some((factory, observed)) = observe(&self.target) else {
            // The output may have moved within the same desktop
            self.invalidate();
            return self.note_failure(
                "Display output observation unavailable; retrying without capture reinitialization.",
                "Display output observation remained unavailable; requesting capture reinitialization.",
                "observation-timeout",
            );
        };
        let (captured, output) = (self.target.output, observed.output);
        if !output.AttachedToDesktop.as_bool()
            || output.Monitor != captured.Monitor
            || output.DesktopCoordinates != captured.DesktopCoordinates
            || output.Rotation != captured.Rotation
            || observed.is_hdr != self.target.is_hdr
        {
            self.invalidate();
            self.shared.request_reinit(format_args!(
                "output-state attached={} monitor_changed={} rotation={}->{} rect={:?}->{:?} hdr={:?}->{:?}",
                output.AttachedToDesktop.as_bool(),
                output.Monitor != captured.Monitor,
                captured.Rotation.0,
                output.Rotation.0,
                captured.DesktopCoordinates,
                output.DesktopCoordinates,
                self.target.is_hdr,
                observed.is_hdr
            ));
            return false;
        }
        if self.keeps_capture {
            // The desktop can change while the output is looked at
            if !is_known || Desktop::get() != desktop {
                self.invalidate();
                return self.note_failure(
                    "Virtual desktop bounds unavailable or unstable; retrying without capture reinitialization.",
                    "Virtual desktop bounds remained unavailable or unstable; requesting capture reinitialization.",
                    "geometry-observation-timeout",
                );
            }
            if !self.is_geometry_valid || desktop != self.desktop {
                self.desktop = desktop;
                self.publish();
            }
        }
        if self.failing_since.take().is_some() {
            debug!("Display output observation recovered after a transient failure.");
        }
        self.factory = Some(factory);
        true
    }

    fn invalidate(&mut self) {
        if self.keeps_capture {
            self.is_geometry_valid = false;
            self.shared.invalidate();
        }
    }

    fn publish(&mut self) {
        self.is_geometry_valid = true;
        let mut published = self.shared.published.lock();
        if published.is_final {
            return;
        }
        published.geometry = InputGeometry {
            generation: self.shared.id,
            sequence: published.geometry.sequence + 1,
            is_valid: true,
            ..get_geometry(&self.target, self.desktop)
        };
        debug!(
            "Published verified input geometry: {:?}",
            published.geometry
        );
    }

    /// Fails the capture when it went on for too long
    fn note_failure(&mut self, first: &str, last: &str, reason: &str) -> bool {
        let now = Instant::now();
        let since = *self.failing_since.get_or_insert_with(|| {
            debug!("{first}");
            now
        });
        if now - since >= Duration::from_secs(2) {
            warn!("{last}");
            self.shared.request_reinit(format_args!("{reason}"));
            return false;
        }
        self.next_poll = now + Duration::from_millis(100);
        true
    }
}

fn observe(target: &Target) -> Option<(IDXGIFactory1, Target)> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    for adapter in enumerate_adapters(&factory) {
        let adapter = adapter.ok()?;
        let description = unsafe { adapter.GetDesc1() }.ok()?;
        if AdapterId::from(description.AdapterLuid) != target.adapter {
            continue;
        }
        for output in enumerate_outputs(&adapter) {
            let output = output.ok()?;
            let description = unsafe { output.GetDesc() }.ok()?;
            if description.DeviceName != target.output.DeviceName {
                continue;
            }
            let is_hdr = match output.cast::<IDXGIOutput6>() {
                Ok(output) => Some(
                    unsafe { output.GetDesc1() }.ok()?.ColorSpace
                        == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
                ),
                Err(_) => None,
            };
            let observed = Target {
                adapter: target.adapter,
                output: description,
                is_hdr,
            };
            return Some((factory.clone(), observed));
        }
    }
    None
}

fn is_hdr(display: &DisplayInformation) -> Result<bool> {
    let kind = display.GetAdvancedColorInfo()?.CurrentAdvancedColorKind()?;
    Ok(kind == AdvancedColorKind::HighDynamicRange)
}

/// DisplayInformation needs a thread with a dispatcher queue
struct ColorEvents {
    controller: DispatcherQueueController,
    subscription: Arc<Mutex<Option<(DisplayInformation, i64)>>>,
}

impl ColorEvents {
    fn subscribe(shared: &Arc<Shared>, target: &Target) -> Result<Self> {
        let controller = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_DEDICATED,
                apartmentType: DQTAT_COM_STA,
            })
        }?;
        let events = Self {
            controller,
            subscription: Arc::default(),
        };
        let subscription = events.subscription.clone();
        let monitor = target.output.Monitor.0 as usize;
        let was_hdr = target.is_hdr == Some(true);
        let shared = shared.clone();
        let (done, result) = mpsc::channel();
        events
            .controller
            .DispatcherQueue()?
            .TryEnqueue(&DispatcherQueueHandler::new(move || {
                let _ = done.send(subscribe_to_monitor(
                    HMONITOR(monitor as *mut c_void),
                    was_hdr,
                    &shared,
                    &subscription,
                ));
                Ok(())
            }))?;
        result
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|_| Err(windows::core::Error::empty()))?;
        Ok(events)
    }
}

fn subscribe_to_monitor(
    monitor: HMONITOR,
    was_hdr: bool,
    shared: &Arc<Shared>,
    subscription: &Mutex<Option<(DisplayInformation, i64)>>,
) -> Result<()> {
    let factory =
        windows::core::factory::<DisplayInformation, IDisplayInformationStaticsInterop>()?;
    let mut display = None::<DisplayInformation>;
    unsafe {
        factory.get_for_monitor(monitor, &DisplayInformation::IID, (&raw mut display).cast())
    }
    .ok()?;
    let display = display.ok_or_else(windows::core::Error::empty)?;
    // Runtimes without colors fail here, and are polled
    let is_hdr_now = is_hdr(&display)?;
    let watched = shared.clone();
    let token = display.AdvancedColorInfoChanged(&TypedEventHandler::new(
        move |sender: windows::core::Ref<DisplayInformation>, _| {
            if let Some(is_hdr) = sender.as_ref().and_then(|display| is_hdr(display).ok())
                && is_hdr != was_hdr
            {
                watched.request_reinit(format_args!(
                    "winrt-color-event captured_hdr={was_hdr} observed_hdr={is_hdr}"
                ));
            }
            watched.wake();
            Ok(())
        },
    ))?;
    *subscription.lock() = Some((display, token));
    if is_hdr_now != was_hdr {
        shared.request_reinit(format_args!(
            "winrt-initial-color captured_hdr={was_hdr} observed_hdr={is_hdr_now}"
        ));
    }
    Ok(())
}

impl Drop for ColorEvents {
    fn drop(&mut self) {
        let unsubscribe = || -> Result<()> {
            let subscription = self.subscription.clone();
            let (done, revoked) = mpsc::channel();
            self.controller
                .DispatcherQueue()?
                .TryEnqueue(&DispatcherQueueHandler::new(move || {
                    if let Some((display, token)) = subscription.lock().take() {
                        let _ = display.RemoveAdvancedColorInfoChanged(token);
                    }
                    let _ = done.send(());
                    Ok(())
                }))?;
            let _ = revoked.recv_timeout(Duration::from_secs(2));
            let shutdown = self.controller.ShutdownQueueAsync()?;
            let deadline = Instant::now() + Duration::from_secs(2);
            // Started
            while shutdown.Status()?.0 == 0 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if shutdown.Status()?.0 == 0 {
                warn!(
                    "Display color event dispatcher shutdown remains pending; callbacks retain their own state"
                );
            }
            Ok(())
        };
        let _ = unsubscribe();
    }
}
