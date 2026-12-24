//! Takes frames from Windows Graphics Capture and publishes the newest one

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{JoinHandle, sleep};
use std::time::{Duration, Instant};

use helper_ipc::wgc::{Config, FLAG_ALLOW_BUFFER_DECREASE, FLAG_DRAIN_TO_LATEST, acquire_mutex};
use log::{debug, error, info, warn};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{S_OK, WAIT_ABANDONED, WAIT_TIMEOUT};
use windows::Win32::Graphics::Direct3D11::{ID3D11DeviceContext, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT;
use windows::Win32::System::Performance::QueryPerformanceFrequency;
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::core::{HRESULT, Interface, Result};

use crate::admission::Admission;
use crate::connection::Control;
use crate::device::{Device, Output, Size, create_texture};

const SCRATCH_TEXTURES: usize = 3;

/// Totals since the start
#[derive(Default)]
struct Stats {
    captured: AtomicU64,
    published: AtomicU64,
    published_directly: AtomicU64,
    empty: AtomicU64,
    drained: AtomicU64,
    replaced: AtomicU64,
    scratch_dropped: AtomicU64,
    rate_limited: AtomicU64,
    slow_context: AtomicU64,
    slow_mutex: AtomicU64,
    slow_hold: AtomicU64,
}

fn count(counter: &AtomicU64) -> u64 {
    counter.fetch_add(1, Ordering::Relaxed) + 1
}

/// The first few, then every 120th
fn is_logged(count: u64) -> bool {
    count <= 5 || count.is_multiple_of(120)
}

fn get_ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// Frames wait here for the delivery thread while the server holds the shared texture, so that
/// Windows Graphics Capture's own buffers never wait for it
struct Scratch {
    textures: [Option<ID3D11Texture2D>; SCRATCH_TEXTURES],
    free: [bool; SCRATCH_TEXTURES],
    /// The index and QPC timestamp of the newest frame
    pending: Option<(usize, u64)>,
    delivering: bool,
}

/// The frame pool's size, and what decides it
struct Pool {
    admission: Admission,
    admission_generation: u32,
    buffers: u32,
    drops: VecDeque<Instant>,
    last_pressure: Option<Instant>,
    quiet_since: Instant,
    last_check: Instant,
    last_drain_log: Option<Instant>,
    last_report: Instant,
    reported: [u64; 11],
}

struct Capturer {
    config: Config,
    control: Arc<Control>,
    device: Device,
    size: Size,
    output: Output,
    frame_pool: Direct3D11CaptureFramePool,
    qpc_frequency: i64,
    min_buffers: u32,
    max_buffers: u32,
    stats: Stats,
    stopping: AtomicBool,
    running_callbacks: AtomicI32,
    peak_callbacks: AtomicI32,
    delivered: AtomicU64,
    pool: Mutex<Pool>,
    scratch: Mutex<Scratch>,
    scratch_changed: Condvar,
    /// Held for every use of the immediate context
    context: Mutex<ID3D11DeviceContext>,
}

// The D3D11 device and textures are free-threaded and the frame pool is agile
unsafe impl Send for Capturer {}
unsafe impl Sync for Capturer {}

fn get_pixel_format(size: Size) -> DirectXPixelFormat {
    if size.format == DXGI_FORMAT_R16G16B16A16_FLOAT {
        DirectXPixelFormat::R16G16B16A16Float
    } else {
        DirectXPixelFormat::B8G8R8A8UIntNormalized
    }
}

fn get_size(size: Size) -> SizeInt32 {
    SizeInt32 {
        Width: size.width as i32,
        Height: size.height as i32,
    }
}

impl Capturer {
    fn on_frame_arrived(&self) {
        let running = self.running_callbacks.fetch_add(1, Ordering::SeqCst) + 1;
        if !self.stopping.load(Ordering::SeqCst) {
            self.peak_callbacks.fetch_max(running, Ordering::Relaxed);
            self.process_frame();
        }
        self.running_callbacks.fetch_sub(1, Ordering::SeqCst);
    }

    fn process_frame(&self) {
        let mut frame = None;
        let mut drained = 0;
        loop {
            match self.frame_pool.TryGetNextFrame() {
                Ok(next) => {
                    if frame.replace(next).is_some() {
                        drained += 1;
                    }
                }
                // No frame isn't a failure
                Err(e) if e.code().is_ok() => break,
                Err(e) => {
                    error!("WinRT error retrieving WGC frame: {e}");
                    return;
                }
            }
            if self.config.flags & FLAG_DRAIN_TO_LATEST == 0 {
                break;
            }
        }
        match frame {
            Some(frame) => {
                self.note_arrival(drained);
                if let Err(e) = self.queue_frame(frame) {
                    error!("WinRT error in frame processing: {e}");
                }
            }
            None => {
                let now = Instant::now();
                let mut pool = self.pool.lock().unwrap();
                pool.drops.push_back(now);
                pool.last_pressure = Some(now);
                let total = count(&self.stats.empty);
                if is_logged(total) {
                    info!(
                        "WGC frame pool returned no frame (recent drops in 5s window={}, total={total})",
                        pool.drops.len()
                    );
                }
            }
        }
        self.adjust_pool();
    }

    fn note_arrival(&self, drained: u64) {
        if count(&self.stats.captured) == 1 {
            info!("First FrameArrived callback invoked");
        }
        if drained == 0 {
            return;
        }
        let now = Instant::now();
        let total = self.stats.drained.fetch_add(drained, Ordering::Relaxed) + drained;
        let mut pool = self.pool.lock().unwrap();
        pool.last_pressure = Some(now);
        if pool
            .last_drain_log
            .is_none_or(|last| now - last >= Duration::from_secs(5))
        {
            pool.last_drain_log = Some(now);
            info!(
                "WGC drained {drained} queued frame(s) from frame pool (total_drained={total}, buffer={}/{}, approx_extra_pool_latency_ms={:.3})",
                pool.buffers,
                self.max_buffers,
                self.estimate_pool_latency_ms(pool.buffers)
            );
        }
    }

    fn estimate_pool_latency_ms(&self, buffers: u32) -> f64 {
        let frame_ms = 1000.0 / f64::from(self.config.target_fps.max(1));
        f64::from(buffers.saturating_sub(self.min_buffers)) * frame_ms
    }

    fn admit(&self, source: i64) -> bool {
        let generation = self.control.admission_generation.load(Ordering::Acquire);
        let fps = self.control.admission_fps.load(Ordering::Acquire);
        let mut pool = self.pool.lock().unwrap();
        if pool.admission_generation != generation {
            pool.admission_generation = generation;
            pool.admission = Admission::default();
        }
        pool.admission.admit(fps, source, Instant::now())
    }

    fn queue_frame(&self, frame: Direct3D11CaptureFrame) -> Result<()> {
        // In 100 ns units on the QPC timebase, not QPC ticks
        let source = frame.SystemRelativeTime()?.Duration;
        if !self.admit(source) {
            count(&self.stats.rate_limited);
            return Ok(());
        }
        let qpc = i128::from(source.max(0)) * i128::from(self.qpc_frequency) / 10_000_000;
        let qpc = qpc as u64;
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }?;
        if self.try_publish_directly(&texture, qpc) {
            return Ok(());
        }
        let Some((index, scratch)) = self.reserve_scratch() else {
            return Ok(());
        };
        let scratch = match scratch.map_or_else(
            || create_texture(&self.device.device, self.size, 0),
            Result::Ok,
        ) {
            Ok(scratch) => scratch,
            Err(e) => {
                error!("Failed to create WGC scratch texture: {e}");
                self.scratch.lock().unwrap().free[index] = true;
                return Ok(());
            }
        };
        unsafe {
            self.context
                .lock()
                .unwrap()
                .CopyResource(&scratch, &texture)
        };
        let mut state = self.scratch.lock().unwrap();
        state.textures[index] = Some(scratch);
        if let Some((older, _)) = state.pending.replace((index, qpc)) {
            state.free[older] = true;
            self.note_replaced();
        }
        self.scratch_changed.notify_one();
        Ok(())
    }

    fn note_replaced(&self) {
        let total = count(&self.stats.replaced);
        if is_logged(total) {
            debug!("WGC delivery replaced stale queued scratch frame (count={total})");
        }
    }

    /// Saves the copy into a scratch texture when no older frame and nobody else is in the way
    fn try_publish_directly(&self, frame: &ID3D11Texture2D, qpc: u64) -> bool {
        let scratch = self.scratch.lock().unwrap();
        if scratch.pending.is_some() || scratch.delivering || self.stopping.load(Ordering::Acquire)
        {
            return false;
        }
        let Ok(context) = self.context.try_lock() else {
            return false;
        };
        let result = acquire_mutex(&self.output.mutex, 0, 0);
        if result == HRESULT(WAIT_ABANDONED.0 as i32) {
            error!("Keyed mutex was abandoned; continuing with lock held");
        } else if result != S_OK {
            return false;
        }
        let published = self.output.publish(&context, frame, qpc);
        drop(context);
        drop(scratch);
        if published {
            self.output.signal();
            count(&self.stats.published);
            count(&self.stats.published_directly);
        }
        true
    }

    /// A free scratch texture, else the one of the frame waiting for delivery
    fn reserve_scratch(&self) -> Option<(usize, Option<ID3D11Texture2D>)> {
        let mut scratch = self.scratch.lock().unwrap();
        if self.stopping.load(Ordering::Acquire) {
            return None;
        }
        let index = if let Some(index) = scratch.free.iter().position(|&free| free) {
            scratch.free[index] = false;
            index
        } else if let Some((index, _)) = scratch.pending.take() {
            self.note_replaced();
            index
        } else {
            let total = count(&self.stats.scratch_dropped);
            if is_logged(total) {
                debug!("WGC scratch handoff had no free texture; dropping frame (count={total})");
            }
            return None;
        };
        Some((index, scratch.textures[index].clone()))
    }

    fn deliver_frames(&self) {
        crate::session::raise_thread_priority();
        let mut scratch = self.scratch.lock().unwrap();
        loop {
            if self.stopping.load(Ordering::Acquire) {
                return;
            }
            let Some((index, qpc)) = scratch.pending.take() else {
                scratch = self.scratch_changed.wait(scratch).unwrap();
                continue;
            };
            scratch.delivering = true;
            let texture = scratch.textures[index].clone();
            drop(scratch);
            if let Some(texture) = texture {
                self.deliver(&texture, qpc);
            }
            scratch = self.scratch.lock().unwrap();
            scratch.free[index] = true;
            scratch.delivering = false;
        }
    }

    /// Waits for the shared texture without the context, which callbacks need, and never holds
    /// it while waiting for the context, so the server doesn't wait for us either
    fn deliver(&self, frame: &ID3D11Texture2D, qpc: u64) {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(200);
        let mut context_wait = Duration::ZERO;
        let (result, context) = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break (HRESULT(WAIT_TIMEOUT.0 as i32), None);
            }
            let result = acquire_mutex(&self.output.mutex, 0, remaining.as_millis() as u32 + 1);
            if result != S_OK && result != HRESULT(WAIT_ABANDONED.0 as i32) {
                break (result, None);
            }
            if let Ok(context) = self.context.try_lock() {
                break (result, Some(context));
            }
            if !self.output.unlock() {
                return;
            }
            let wait_start = Instant::now();
            drop(self.context.lock().unwrap());
            context_wait += wait_start.elapsed();
        };
        let mutex_wait = start.elapsed().saturating_sub(context_wait);
        let Some(context) = context else {
            if result == HRESULT(WAIT_TIMEOUT.0 as i32) {
                let total = count(&self.stats.slow_mutex);
                if is_logged(total) {
                    debug!(
                        "Timed out acquiring keyed mutex for WGC frame copy; dropping frame (count={total})"
                    );
                }
            } else {
                error!("Failed to acquire mutex key 0: {result}");
            }
            return;
        };
        if result != S_OK {
            error!("Keyed mutex was abandoned; continuing with lock held");
        }
        let hold_start = Instant::now();
        let published = self.output.publish(&context, frame, qpc);
        let hold = hold_start.elapsed();
        drop(context);
        if !published {
            return;
        }
        self.output.signal();
        count(&self.stats.published);

        let slow = Duration::from_millis(1);
        let logged = [
            (context_wait, &self.stats.slow_context),
            (mutex_wait, &self.stats.slow_mutex),
            (hold, &self.stats.slow_hold),
        ]
        .into_iter()
        .filter(|&(wait, counter)| wait > slow && is_logged(count(counter)))
        .count()
            > 0;
        if logged {
            debug!(
                "WGC helper copy timing: context_wait_ms={:.3} mutex_wait_ms={:.3} shared_mutex_hold_ms={:.3} slow_context_count={} slow_mutex_count={} slow_shared_hold_count={}",
                get_ms(context_wait),
                get_ms(mutex_wait),
                get_ms(hold),
                self.stats.slow_context.load(Ordering::Relaxed),
                self.stats.slow_mutex.load(Ordering::Relaxed),
                self.stats.slow_hold.load(Ordering::Relaxed),
            );
        }
        let total = count(&self.delivered);
        if total == 1 || total == 100 {
            info!("Published frame {total} to main process");
        }
    }

    fn resize_pool(&self, pool: &mut Pool, buffers: u32) {
        match self.frame_pool.Recreate(
            &self.device.winrt,
            get_pixel_format(self.size),
            buffers as i32,
            get_size(self.size),
        ) {
            Ok(()) => {
                pool.buffers = buffers;
                info!("Frame pool recreated with buffer size: {buffers}");
            }
            Err(e) => error!("Failed to recreate frame pool: {e}"),
        }
        self.peak_callbacks.store(0, Ordering::Relaxed);
        pool.quiet_since = Instant::now();
    }

    /// Each second: a second buffer after drops, back to one after 30 quiet seconds
    fn adjust_pool(&self) {
        let now = Instant::now();
        let pool = &mut *self.pool.lock().unwrap();
        if now - pool.last_check < Duration::from_secs(1) {
            return;
        }
        pool.last_check = now;
        while pool
            .drops
            .pop_front_if(|&mut drop| now - drop > Duration::from_secs(5))
            .is_some()
        {}
        let quiet_period = Duration::from_secs(30);
        let peak = self.peak_callbacks.load(Ordering::Relaxed);
        if pool.drops.len() >= 2 && pool.buffers < self.max_buffers {
            let buffers = pool.buffers + 1;
            info!(
                "Detected {} frame drops in 5s window, increasing buffer from {} to {buffers} (approx_extra_pool_latency_ms={:.3})",
                pool.drops.len(),
                pool.buffers,
                self.estimate_pool_latency_ms(buffers)
            );
            self.resize_pool(pool, buffers);
            pool.drops.clear();
        } else if self.config.flags & FLAG_ALLOW_BUFFER_DECREASE != 0 {
            let quiet = pool.drops.is_empty()
                && pool
                    .last_pressure
                    .is_none_or(|last| now - last >= quiet_period)
                && peak < pool.buffers as i32;
            if !quiet {
                pool.quiet_since = now;
            } else if now - pool.quiet_since >= quiet_period && pool.buffers > self.min_buffers {
                let buffers = pool.buffers - 1;
                info!(
                    "Sustained quiet period (30s) with peak occupancy {peak} <= {buffers}, decreasing buffer from {} to {buffers} (approx_extra_pool_latency_ms={:.3})",
                    pool.buffers,
                    self.estimate_pool_latency_ms(buffers)
                );
                self.resize_pool(pool, buffers);
            }
        }
        if now - pool.last_report >= Duration::from_secs(15) {
            self.report(pool, now);
        }
    }

    fn report(&self, pool: &mut Pool, now: Instant) {
        let interval = (now - pool.last_report).as_secs_f64();
        let stats = &self.stats;
        let totals = [
            &stats.captured,
            &stats.published,
            &stats.published_directly,
            &stats.drained,
            &stats.rate_limited,
            &stats.empty,
            &stats.replaced,
            &stats.scratch_dropped,
            &stats.slow_context,
            &stats.slow_mutex,
            &stats.slow_hold,
        ]
        .map(|counter| counter.load(Ordering::Relaxed));
        let changes: [u64; 11] = std::array::from_fn(|i| totals[i] - pool.reported[i]);
        let [
            captured,
            published,
            direct,
            drained,
            rate_limited,
            empty,
            replaced,
            scratch_dropped,
            slow_context,
            slow_mutex,
            slow_hold,
        ] = changes;
        info!(
            "WGC capture diagnostics: interval_s={interval:.3} buffer={}/{} approx_extra_pool_latency_ms={:.3} capture_fps={:.3} publish_fps={:.3} direct_published={direct} drained={drained} activity_rate_limited={rate_limited} empty_drops={empty} delivery_replaced={replaced} scratch_dropped={scratch_dropped} slow_context={slow_context} slow_mutex={slow_mutex} slow_shared_hold={slow_hold}",
            pool.buffers,
            self.max_buffers,
            self.estimate_pool_latency_ms(pool.buffers),
            captured as f64 / interval,
            published as f64 / interval,
        );
        pool.last_report = now;
        pool.reported = totals;
    }
}

/// A running capture
pub struct Capture {
    capturer: Arc<Capturer>,
    session: GraphicsCaptureSession,
    frame_arrived: i64,
    delivery: Option<JoinHandle<()>>,
    cursor_visible: Option<bool>,
}

impl Capture {
    pub fn start(
        config: Config,
        control: Arc<Control>,
        device: Device,
        output: Output,
        size: Size,
        item: &GraphicsCaptureItem,
    ) -> Result<Self> {
        let max_buffers = match config.max_buffers {
            0 => 4,
            buffers => buffers.min(4),
        };
        let min_buffers = config.initial_buffers.clamp(1, max_buffers);
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device.winrt,
            get_pixel_format(size),
            min_buffers as i32,
            get_size(size),
        )?;
        info!("Frame pool created with buffer size: {min_buffers}");
        let session = frame_pool.CreateCaptureSession(item)?;
        let mut qpc_frequency = 0;
        unsafe { QueryPerformanceFrequency(&mut qpc_frequency) }?;
        let now = Instant::now();
        let context = device.context.clone();
        let capturer = Arc::new(Capturer {
            config,
            control,
            device,
            size,
            output,
            frame_pool,
            qpc_frequency,
            min_buffers,
            max_buffers,
            stats: Stats::default(),
            stopping: AtomicBool::new(false),
            running_callbacks: AtomicI32::new(0),
            peak_callbacks: AtomicI32::new(0),
            delivered: AtomicU64::new(0),
            pool: Mutex::new(Pool {
                admission: Admission::default(),
                admission_generation: 0,
                buffers: min_buffers,
                drops: VecDeque::new(),
                last_pressure: None,
                quiet_since: now,
                last_check: now,
                last_drain_log: None,
                last_report: now,
                reported: [0; 11],
            }),
            scratch: Mutex::new(Scratch {
                textures: [const { None }; SCRATCH_TEXTURES],
                free: [true; SCRATCH_TEXTURES],
                pending: None,
                delivering: false,
            }),
            scratch_changed: Condvar::new(),
            context: Mutex::new(context),
        });
        let handler = capturer.clone();
        let frame_arrived =
            capturer
                .frame_pool
                .FrameArrived(&TypedEventHandler::new(move |_, _| {
                    handler.on_frame_arrived();
                    Ok(())
                }))?;
        let deliverer = capturer.clone();
        let mut capture = Self {
            capturer,
            session,
            frame_arrived,
            delivery: Some(std::thread::spawn(move || deliverer.deliver_frames())),
            cursor_visible: None,
        };
        capture.update_cursor();
        if let Err(e) = capture.session.SetIsBorderRequired(false) {
            warn!("IsBorderRequired(false) failed (continuing without it): {e}");
        }
        let interval = config.min_update_interval;
        // Before Windows 11 24H2 there is no such property
        if interval > 0
            && capture
                .session
                .SetMinUpdateInterval(TimeSpan { Duration: interval })
                .is_ok()
        {
            info!("WGC MinUpdateInterval set to {interval} ticks");
        }
        capture.session.StartCapture()?;
        info!("Helper process started. Capturing frames using WGC...");
        Ok(capture)
    }

    /// Applies what the server last asked for
    pub fn update_cursor(&mut self) {
        let visible = self.capturer.control.cursor_visible.load(Ordering::Acquire);
        if self.cursor_visible.replace(visible) != Some(visible)
            && let Err(e) = self.session.SetIsCursorCaptureEnabled(visible)
        {
            warn!("IsCursorCaptureEnabled failed (continuing capture): {e}");
        }
    }
}

impl Drop for Capture {
    /// Frames in progress finish first: ending the process inside one would abandon the shared
    /// texture's keyed mutex
    fn drop(&mut self) {
        let capturer = &self.capturer;
        {
            let mut scratch = capturer.scratch.lock().unwrap();
            capturer.stopping.store(true, Ordering::SeqCst);
            scratch.pending = None;
        }
        capturer.scratch_changed.notify_all();
        if let Err(e) = capturer.frame_pool.RemoveFrameArrived(self.frame_arrived) {
            error!("Failed to remove the FrameArrived handler: {e}");
        }
        let mut logged = Instant::now();
        while capturer.running_callbacks.load(Ordering::SeqCst) != 0 {
            if logged.elapsed() >= Duration::from_secs(2) {
                logged = Instant::now();
                warn!("Waiting for in-flight frame(s) to finish before shutdown...");
            }
            sleep(Duration::from_millis(1));
        }
        if let Err(e) = self.session.Close() {
            error!("Failed to close the capture session: {e}");
        }
        if let Err(e) = capturer.frame_pool.Close() {
            error!("Failed to close the frame pool: {e}");
        }
        if let Some(delivery) = self.delivery.take() {
            let _ = delivery.join();
        }
    }
}
