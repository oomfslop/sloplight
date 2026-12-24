use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::mem::offset_of;
use std::ptr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::{self, JoinHandle};

use log::{debug, info};
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_INVALID_PARAMETER, GetLastError, WIN32_ERROR,
};
use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
use windows::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW, EVENT_CONTROL_CODE_ENABLE_PROVIDER,
    EVENT_HEADER_FLAG_32_BIT_HEADER, EVENT_RECORD, EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW,
    EVENT_TRACE_PROPERTIES, EVENT_TRACE_REAL_TIME_MODE, EnableTraceEx2, OpenTraceW,
    PROCESS_TRACE_MODE_EVENT_RECORD, PROCESS_TRACE_MODE_RAW_TIMESTAMP,
    PROCESS_TRACE_MODE_REAL_TIME, PROCESSTRACE_HANDLE, ProcessTrace, StartTraceW,
    TRACE_LEVEL_INFORMATION, WNODE_FLAG_TRACED_GUID,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows::core::{GUID, PCWSTR, PWSTR, w};

/// Microsoft-Windows-DXGI
const DXGI_PROVIDER: GUID = GUID::from_u128(0xCA11C036_0102_4A2D_A6AD_F03CFED5D3C9);
const SESSION_NAME: PCWSTR = w!("VibeshinePresentTiming");

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn query_frequency() -> i64 {
    let mut frequency = 0;
    let _ = unsafe { QueryPerformanceFrequency(&mut frequency) };
    frequency
}

#[repr(C)]
struct Properties {
    header: EVENT_TRACE_PROPERTIES,
    logger_name: [u16; 64],
}

fn make_properties(millisecond_flush: bool) -> Properties {
    const EVENT_TRACE_USE_MS_FLUSH_TIMER: u32 = 0x10;
    let mut header = EVENT_TRACE_PROPERTIES::default();
    header.Wnode.BufferSize = size_of::<Properties>() as u32;
    header.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
    // Raw QPC event timestamps
    header.Wnode.ClientContext = 1;
    header.Wnode.Guid = GUID::from_u128(0x6E2E1F0C_6A5B_4F5B_9C3D_3B0E9A7C1D42);
    header.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
    header.FlushTimer = 1;
    if millisecond_flush {
        // A present is only useful if its event has already been delivered
        header.LogFileMode |= EVENT_TRACE_USE_MS_FLUSH_TIMER;
        header.FlushTimer = 2;
    }
    header.BufferSize = 16;
    header.MinimumBuffers = 4;
    header.MaximumBuffers = 32;
    header.LoggerNameOffset = offset_of!(Properties, logger_name) as u32;
    Properties {
        header,
        logger_name: [0; 64],
    }
}

fn start_session(millisecond_flush: bool) -> Result<CONTROLTRACE_HANDLE, WIN32_ERROR> {
    let mut properties = make_properties(millisecond_flush);
    let mut session = CONTROLTRACE_HANDLE::default();
    let status = unsafe {
        StartTraceW(
            &mut session,
            SESSION_NAME,
            (&raw mut properties).cast::<EVENT_TRACE_PROPERTIES>(),
        )
    };
    if status.is_ok() {
        Ok(session)
    } else {
        Err(status)
    }
}

fn stop_session(session: CONTROLTRACE_HANDLE, name: PCWSTR) {
    let mut properties = make_properties(false);
    let _ = unsafe {
        ControlTraceW(
            session,
            name,
            (&raw mut properties).cast::<EVENT_TRACE_PROPERTIES>(),
            EVENT_TRACE_CONTROL_STOP,
        )
    };
}

struct Present {
    qpc: i64,
    swapchain: u64,
    pid: u32,
}

struct Presents {
    events: Mutex<VecDeque<Present>>,
    retention: i64,
}

unsafe extern "system" fn record_event(record: *mut EVENT_RECORD) {
    const PRESENT_START: u16 = 42;
    const PRESENT_MULTIPLANE_OVERLAY_START: u16 = 55;
    const DXGI_PRESENT_TEST: u32 = 1;

    let record = unsafe { &*record };
    let header = &record.EventHeader;
    if record.UserContext.is_null()
        || header.ProviderId != DXGI_PROVIDER
        || ![PRESENT_START, PRESENT_MULTIPLANE_OVERLAY_START].contains(&header.EventDescriptor.Id)
    {
        return;
    }
    // The payload is pIDXGISwapChain (pointer), Flags (UInt32), SyncInterval (Int32)
    let pointer_size = if u32::from(header.Flags) & EVENT_HEADER_FLAG_32_BIT_HEADER != 0 {
        4
    } else {
        8
    };
    if record.UserData.is_null() || usize::from(record.UserDataLength) < pointer_size + 4 {
        return;
    }
    let data =
        unsafe { std::slice::from_raw_parts(record.UserData.cast::<u8>(), pointer_size + 4) };
    let mut swapchain = [0; 8];
    swapchain[..pointer_size].copy_from_slice(&data[..pointer_size]);
    let flags = u32::from_le_bytes(data[pointer_size..].try_into().unwrap_or_default());
    if flags & DXGI_PRESENT_TEST != 0 {
        return;
    }

    let presents = unsafe { &*record.UserContext.cast::<Presents>() };
    let qpc = header.TimeStamp;
    let mut events = lock(&presents.events);
    events.push_back(Present {
        qpc,
        swapchain: u64::from_le_bytes(swapchain),
        pid: header.ProcessId,
    });
    while events.len() > 16384
        || events
            .front()
            .is_some_and(|event| event.qpc < qpc - presents.retention)
    {
        events.pop_front();
    }
}

/// A real-time ETW session collecting the DXGI present times of every process
struct Tracker {
    session: CONTROLTRACE_HANDLE,
    consumer: Option<(PROCESSTRACE_HANDLE, JoinHandle<()>)>,
    presents: Box<Presents>,
}

impl Tracker {
    fn start(frequency: i64) -> Option<Tracker> {
        let mut millisecond_flush = true;
        let mut session = start_session(millisecond_flush);
        if session == Err(ERROR_ALREADY_EXISTS) {
            // A crashed or killed instance leaves its session running
            stop_session(CONTROLTRACE_HANDLE::default(), SESSION_NAME);
            session = start_session(millisecond_flush);
        }
        if session == Err(ERROR_INVALID_PARAMETER) {
            millisecond_flush = false;
            session = start_session(millisecond_flush);
        }
        let session = session
            .inspect_err(|e| {
                info!(
                    "Present-time frame stamping unavailable: StartTrace failed ({})",
                    e.0
                );
            })
            .ok()?;
        let mut tracker = Tracker {
            session,
            consumer: None,
            presents: Box::new(Presents {
                events: Mutex::default(),
                retention: frequency * 2,
            }),
        };

        let status = unsafe {
            EnableTraceEx2(
                session,
                &DXGI_PROVIDER,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                TRACE_LEVEL_INFORMATION as u8,
                u64::MAX,
                0,
                0,
                None,
            )
        };
        if status.is_err() {
            info!(
                "Present-time frame stamping unavailable: enabling the DXGI provider failed ({})",
                status.0
            );
            return None;
        }

        let mut logfile = EVENT_TRACE_LOGFILEW {
            LoggerName: PWSTR(SESSION_NAME.0.cast_mut()),
            Context: ptr::from_ref(&*tracker.presents).cast_mut().cast(),
            ..Default::default()
        };
        logfile.Anonymous1.ProcessTraceMode = PROCESS_TRACE_MODE_REAL_TIME
            | PROCESS_TRACE_MODE_EVENT_RECORD
            | PROCESS_TRACE_MODE_RAW_TIMESTAMP;
        logfile.Anonymous2.EventRecordCallback = Some(record_event);
        let consumer = unsafe { OpenTraceW(&mut logfile) };
        if consumer.Value == u64::MAX {
            info!(
                "Present-time frame stamping unavailable: OpenTrace failed ({})",
                unsafe { GetLastError() }.0
            );
            return None;
        }
        let thread = thread::spawn(move || {
            let _ = unsafe { ProcessTrace(&[consumer], None, None) };
        });
        tracker.consumer = Some((consumer, thread));
        if !millisecond_flush {
            info!(
                "Present-time frame stamping: millisecond ETW flush unsupported; most frames will keep their composition time"
            );
        }
        Some(tracker)
    }

    /// The process's dominant swap chain, 0 if it hasn't presented within the window, and its
    /// presents in (since, until], ascending
    fn get_presents(
        &self,
        pid: u32,
        since: i64,
        until: i64,
        window: i64,
        preferred: u64,
    ) -> (u64, Vec<i64>) {
        let matching: Vec<(i64, u64)> = lock(&self.presents.events)
            .iter()
            .filter(|event| event.pid == pid && event.qpc <= until && event.qpc > until - window)
            .map(|event| (event.qpc, event.swapchain))
            .collect();
        // Keep the current swap chain while it still presents, otherwise follow
        // the busiest one (a game window rather than its launcher)
        let selected = if preferred != 0
            && matching
                .iter()
                .any(|&(qpc, swapchain)| swapchain == preferred && qpc > until - window / 4)
        {
            preferred
        } else {
            let mut counts = HashMap::new();
            for (_, swapchain) in &matching {
                *counts.entry(*swapchain).or_insert(0) += 1;
            }
            counts
                .into_iter()
                .max_by_key(|&(_, count)| count)
                .map_or(0, |(swapchain, _)| swapchain)
        };
        let mut presents: Vec<i64> = matching
            .into_iter()
            .filter(|&(qpc, swapchain)| swapchain == selected && qpc > since)
            .map(|(qpc, _)| qpc)
            .collect();
        // Per-processor ETW buffers don't deliver events in time order
        presents.sort_unstable();
        (selected, presents)
    }
}

impl Drop for Tracker {
    fn drop(&mut self) {
        stop_session(self.session, PCWSTR::null());
        if let Some((consumer, thread)) = self.consumer.take() {
            let _ = unsafe { CloseTrace(consumer) };
            let _ = thread.join();
        }
    }
}

fn acquire_tracker(frequency: i64) -> Option<Arc<Tracker>> {
    static SHARED: Mutex<Weak<Tracker>> = Mutex::new(Weak::new());
    let mut shared = lock(&SHARED);
    if let Some(tracker) = shared.upgrade() {
        return Some(tracker);
    }
    let tracker = Arc::new(Tracker::start(frequency)?);
    *shared = Arc::downgrade(&tracker);
    Some(tracker)
}

const LATENCY_WINDOW: usize = 64;
const MIN_LATENCY_SAMPLES: usize = 16;

/// A captured frame's composition time C lies on the captured display's
/// refresh grid: the frame became ready somewhere in (C - grid, C]. On the 4x
/// virtual display a 116 FPS stream composes on a 2.156 ms grid, so stamping C
/// sends clients up to one grid step of jitter they cannot tell apart from
/// real game pacing.
///
/// The refiner matches each composition to the game present it shows, learns
/// the typical present-to-composition latency, and places the stamp at that
/// present plus the latency. The stamp is always clamped into (C - grid, C],
/// so a missing, late or wrong match is never worse than the grid it replaces.
#[derive(Default)]
struct Refiner {
    latencies: VecDeque<i64>,
    consumed: Option<i64>,
    last_stamp: Option<i64>,
    last_composition: Option<i64>,
    grid_violations: u32,
}

struct Refined {
    stamp: i64,
    matched: bool,
    refined: bool,
}

impl Refiner {
    fn refine(
        &mut self,
        composition: i64,
        mut grid: i64,
        presents: &[i64],
        minimum_step: i64,
        stale: i64,
    ) -> Refined {
        if grid > 0
            && self
                .last_composition
                .is_some_and(|last| composition > last && composition - last < grid * 3 / 4)
        {
            self.grid_violations += 1;
        }
        self.last_composition = Some(composition);
        if self.is_grid_disabled() {
            grid = 0;
        }

        let mut result = Refined {
            stamp: composition,
            matched: false,
            refined: false,
        };
        if grid > 0 {
            // Without a matching present the unbiased estimate is the middle of
            // the refresh, which keeps matched and unmatched frames in one domain
            result.stamp = composition - grid / 2;
            if let Some(present) = self.select(composition, grid, presents, stale) {
                result.matched = true;
                self.consumed = Some(present);
                let latency = composition - present;
                if (0..=stale).contains(&latency) {
                    if self.latencies.len() == LATENCY_WINDOW {
                        self.latencies.pop_front();
                    }
                    self.latencies.push_back(latency);
                }
                if self.latencies.len() >= MIN_LATENCY_SAMPLES {
                    let ready = present + self.get_latency() - grid / 2;
                    result.stamp = ready.clamp(composition - grid + 1, composition);
                    result.refined = true;
                }
            }
        }
        if let Some(last) = self.last_stamp {
            result.stamp = result.stamp.max(last + minimum_step);
        }
        self.last_stamp = Some(result.stamp);
        result
    }

    fn reset_source(&mut self) {
        self.consumed = None;
        self.latencies.clear();
    }

    /// Compositions this far below the grid mean it doesn't describe the display
    fn is_grid_disabled(&self) -> bool {
        self.grid_violations >= 3
    }

    fn get_latency(&self) -> i64 {
        let mut samples: Vec<i64> = self.latencies.iter().copied().collect();
        if samples.is_empty() {
            return 0;
        }
        let middle = samples.len() / 2;
        *samples.select_nth_unstable(middle).1
    }

    fn select(&self, composition: i64, grid: i64, presents: &[i64], stale: i64) -> Option<i64> {
        let oldest_excluded = self
            .consumed
            .unwrap_or(i64::MIN)
            .max(composition - stale - 1);
        let first = presents.partition_point(|&present| present <= oldest_excluded);
        let last = presents.partition_point(|&present| present <= composition);
        let candidates = presents.get(first..last)?;
        if self.latencies.len() < MIN_LATENCY_SAMPLES {
            return candidates.first().copied();
        }
        // The newest present whose typical ready time falls by this composition.
        // A present issued just before C whose GPU work is still running belongs
        // to a later composition; skipped older presents were never composed.
        let ready_lead = self.get_latency() - grid / 2;
        candidates
            .iter()
            .rev()
            .find(|&&present| present + ready_lead <= composition)
            .or(candidates.first())
            .copied()
    }
}

/// Moves a captured frame's composition time, which is quantized to the display's refresh, to
/// where the foreground game's present cadence places it inside that refresh
struct Stamper {
    tracker: Option<Arc<Tracker>>,
    refiner: Refiner,
    frequency: i64,
    grid: i64,
    foreground_pid: u32,
    next_foreground_poll: i64,
    /// A swap chain pointer is only unique within its process
    source: (u32, u64),
    frames: u64,
    matched: u64,
    refined: u64,
    grid_disabled_logged: bool,
}

impl Stamper {
    fn new(device_name: PCWSTR) -> Stamper {
        let frequency = query_frequency();
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let mut refresh_hz = 0;
        if unsafe { EnumDisplaySettingsW(device_name, ENUM_CURRENT_SETTINGS, &mut mode) }.as_bool()
            && mode.dmDisplayFrequency > 1
        {
            refresh_hz = mode.dmDisplayFrequency;
        }
        let grid = if refresh_hz > 0 {
            frequency / i64::from(refresh_hz)
        } else {
            0
        };
        let tracker = (grid > 0).then(|| acquire_tracker(frequency)).flatten();
        info!(
            "Present-time frame stamping: display refresh {refresh_hz} Hz, DXGI present tracking {}",
            if tracker.is_some() {
                "active"
            } else {
                "unavailable"
            }
        );
        Stamper {
            tracker,
            refiner: Refiner::default(),
            frequency,
            grid,
            foreground_pid: 0,
            next_foreground_poll: 0,
            source: (0, 0),
            frames: 0,
            matched: 0,
            refined: 0,
            grid_disabled_logged: false,
        }
    }

    fn stamp(&mut self, composition: i64) -> i64 {
        if composition <= 0 {
            return composition;
        }
        let stale = self.frequency / 10;
        let mut grid = 0;
        let mut presents = Vec::new();
        if let Some(tracker) = &self.tracker {
            grid = self.grid;
            if composition >= self.next_foreground_poll {
                self.next_foreground_poll = composition + self.frequency / 4;
                self.foreground_pid = 0;
                unsafe {
                    GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut self.foreground_pid))
                };
            }
            let pid = self.foreground_pid;
            let mut swapchain = 0;
            if pid != 0 {
                let preferred = if self.source.0 == pid {
                    self.source.1
                } else {
                    0
                };
                (swapchain, presents) = tracker.get_presents(
                    pid,
                    composition - stale,
                    composition,
                    self.frequency,
                    preferred,
                );
            }
            if self.source != (pid, swapchain) {
                self.source = (pid, swapchain);
                self.refiner.reset_source();
            }
        }

        // One 90 kHz RTP tick, so consecutive frames never share a timestamp
        let minimum_step = self.frequency / 90000 + 1;
        let result = self
            .refiner
            .refine(composition, grid, &presents, minimum_step, stale);
        self.frames += 1;
        self.matched += u64::from(result.matched);
        self.refined += u64::from(result.refined);
        if self.refiner.is_grid_disabled() && !self.grid_disabled_logged {
            self.grid_disabled_logged = true;
            info!(
                "Present-time frame stamping disabled: compositions arrive faster than the display refresh"
            );
        }
        if grid > 0 && self.frames.is_multiple_of(1200) {
            debug!(
                "Present-time frame stamping: matched={}% refined={}% present_to_composition_us={} grid_us={}",
                self.matched * 100 / self.frames,
                self.refined * 100 / self.frames,
                self.refiner.get_latency() * 1_000_000 / self.frequency,
                grid * 1_000_000 / self.frequency
            );
        }
        result.stamp
    }
}

static ACTIVE: Mutex<Option<Arc<Mutex<Stamper>>>> = Mutex::new(None);

/// Refines send timestamps for frames captured from the GDI device until stopped
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_present_timing_start(device_name: *const u16) -> *mut c_void {
    let stamper = Arc::new(Mutex::new(Stamper::new(PCWSTR(device_name))));
    let previous = lock(&ACTIVE).replace(stamper.clone());
    drop(previous);
    Arc::into_raw(stamper).cast_mut().cast()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_present_timing_stop(stamper: *mut c_void) {
    let stamper = unsafe { Arc::from_raw(stamper.cast::<Mutex<Stamper>>()) };
    let stopped = lock(&ACTIVE).take_if(|active| Arc::ptr_eq(active, &stamper));
    drop(stopped);
}

/// How many nanoseconds to add to the time of a frame composed that long ago
#[unsafe(no_mangle)]
extern "C" fn rust_present_timing_refine(age_ns: i64) -> i64 {
    let Some(stamper) = lock(&ACTIVE).clone() else {
        return 0;
    };
    let mut stamper = lock(&stamper);
    let mut now = 0;
    let _ = unsafe { QueryPerformanceCounter(&mut now) };
    let frequency = i128::from(stamper.frequency);
    let composition = now - (i128::from(age_ns) * frequency / 1_000_000_000) as i64;
    let delta = stamper.stamp(composition) - composition;
    (i128::from(delta) * 1_000_000_000 / frequency) as i64
}
