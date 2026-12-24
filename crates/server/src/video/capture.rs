//! The capture of a display, which one or more sessions encode

use std::mem;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use log::{debug, error};
use parking_lot::{Condvar, Mutex};

use super::backend::{
    CaptureEnd, Display, Frame, FrameSink, FreeImage, Image, ImagePool, Memory, Rational,
};
use super::client::Client;
use super::cpp;
#[cfg(windows)]
use super::recovery;
use super::request::{Demand, Request, Source};
use super::source::{OpenDisplay, Retry, Selector};

/// Held while an encoder or images it opened on its device are destroyed. NVIDIA's driver crashes
/// when two devices that opened the same images are destroyed at the same time.
pub static TEARDOWN: Mutex<()> = Mutex::new(());

static SHOWS_CURSOR: AtomicBool = AtomicBool::new(true);
/// The sessions that draw their own cursor
static CURSOR_HIDE_REQUESTS: AtomicI32 = AtomicI32::new(0);

#[unsafe(no_mangle)]
extern "C" fn rust_video_toggle_cursor() {
    SHOWS_CURSOR.fetch_not(Ordering::AcqRel);
}

#[unsafe(no_mangle)]
extern "C" fn rust_video_add_cursor_hide_request(delta: i32) {
    CURSOR_HIDE_REQUESTS.fetch_add(delta, Ordering::AcqRel);
}

pub fn is_cursor_shown() -> bool {
    SHOWS_CURSOR.load(Ordering::Acquire) && CURSOR_HIDE_REQUESTS.load(Ordering::Acquire) <= 0
}

/// The last frame a session didn't take yet
#[derive(Default)]
pub struct Frames {
    state: Mutex<FramesState>,
    changed: Condvar,
}

#[derive(Default)]
struct FramesState {
    frame: Option<Frame>,
    is_stopped: bool,
}

impl Frames {
    fn push(&self, frame: Frame) {
        let mut state = self.state.lock();
        if !state.is_stopped {
            let replaced = state.frame.replace(frame);
            drop(state);
            drop(replaced);
            self.changed.notify_all();
        }
    }

    /// Waits for a frame, None if there was none or it's stopped
    pub fn take(&self, timeout: Duration) -> Option<Frame> {
        let mut state = self.state.lock();
        if !timeout.is_zero() {
            self.changed.wait_while_for(
                &mut state,
                |state| state.frame.is_none() && !state.is_stopped,
                timeout,
            );
        }
        if state.is_stopped {
            return None;
        }
        state.frame.take()
    }

    pub fn is_ready(&self) -> bool {
        self.state.lock().frame.is_some()
    }

    pub fn is_running(&self) -> bool {
        !self.state.lock().is_stopped
    }

    pub fn stop(&self) {
        let mut state = self.state.lock();
        state.is_stopped = true;
        let frame = state.frame.take();
        drop(state);
        drop(frame);
        self.changed.notify_all();
    }
}

struct Consumer {
    frames: Arc<Frames>,
    request: Request,
    client: Arc<Client>,
}

#[derive(Default)]
struct Joining {
    consumers: Vec<Consumer>,
    is_stopped: bool,
}

/// What the capture thread and the encode threads share
#[derive(Default)]
struct Shared {
    joining: Mutex<Joining>,
    joined: Condvar,
    is_reopening: AtomicBool,
    /// None while the encoders have to let go of it. The bool is [`OpenDisplay::is_unscaled`].
    display: Mutex<Option<(Weak<dyn Display>, bool)>>,
    opened: Condvar,
}

impl Shared {
    fn is_running(&self) -> bool {
        !self.joining.lock().is_stopped
    }

    fn take_joining(&self) -> Vec<Consumer> {
        mem::take(&mut self.joining.lock().consumers)
    }

    fn publish(&self, opened: Option<&OpenDisplay>) {
        *self.display.lock() =
            opened.map(|opened| (Arc::downgrade(&opened.display), opened.is_unscaled));
        self.opened.notify_all();
    }

    fn get_display(&self) -> Option<OpenDisplay> {
        let display = self.display.lock();
        let (display, is_unscaled) = display.as_ref()?;
        Some(OpenDisplay {
            display: display.upgrade()?,
            is_unscaled: *is_unscaled,
        })
    }

    fn stop(&self) {
        self.joining.lock().is_stopped = true;
        self.joined.notify_all();
        // The capture may wait for something else than its sink
        if let Some(opened) = self.get_display() {
            opened.display.request_stop();
        }
    }
}

/// A capture thread. Ends it when dropped, so nothing may hold its display or images then.
struct Capture {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    fn start(memory: Memory) -> Option<Self> {
        let shared = Arc::<Shared>::default();
        let thread = {
            let shared = shared.clone();
            thread::Builder::new()
                .name("video::capture".into())
                .spawn(move || run(&shared, memory))
        };
        match thread {
            Ok(thread) => Some(Self {
                shared,
                thread: Some(thread),
            }),
            Err(e) => {
                error!("Couldn't start the capture thread: {e}");
                None
            }
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.shared.stop();
        if self
            .thread
            .take()
            .is_some_and(|thread| thread.join().is_err())
        {
            error!("The capture thread panicked");
        }
    }
}

/// The capture of [`Source::ActiveOutput`] and its number of sessions. The others have their own.
static ACTIVE_OUTPUT: Mutex<Option<(Capture, usize)>> = Mutex::new(None);

/// A session's part of a capture, which goes on until its last one is dropped. The session has to
/// drop what it has of the display before.
pub struct Subscription {
    pub frames: Arc<Frames>,
    shared: Arc<Shared>,
    /// None for a shared one
    own: Option<Capture>,
}

impl Subscription {
    pub fn start(request: &Request, client: &Arc<Client>, memory: Memory) -> Option<Self> {
        let frames = Arc::<Frames>::default();
        let subscription = if request.source == Source::ActiveOutput {
            let mut active = ACTIVE_OUTPUT.lock();
            if active.is_none() {
                *active = Some((Capture::start(memory)?, 0));
            }
            let (capture, sessions) = active.as_mut()?;
            *sessions += 1;
            Self {
                frames: frames.clone(),
                shared: capture.shared.clone(),
                own: None,
            }
        } else {
            let capture = Capture::start(memory)?;
            Self {
                frames: frames.clone(),
                shared: capture.shared.clone(),
                own: Some(capture),
            }
        };
        let mut joining = subscription.shared.joining.lock();
        if joining.is_stopped || joining.consumers.len() >= 30 {
            drop(joining);
            error!("Shared capture session queue is full or stopped; rejecting the session.");
            return None;
        }
        joining.consumers.push(Consumer {
            frames,
            request: request.clone(),
            client: client.clone(),
        });
        drop(joining);
        subscription.shared.joined.notify_all();
        Some(subscription)
    }

    /// Whether the display is about to be opened again, once all sessions let go of it
    pub fn is_reopening(&self) -> bool {
        self.shared.is_reopening.load(Ordering::Acquire)
    }

    /// Waits up to 20 ms for the display
    pub fn wait_for_display(&self) -> Option<OpenDisplay> {
        let mut display = self.shared.display.lock();
        if display.is_none() {
            self.shared
                .opened
                .wait_for(&mut display, Duration::from_millis(20));
        }
        drop(display);
        let opened = self.shared.get_display();
        if opened.is_none() {
            thread::sleep(Duration::from_millis(1));
        }
        opened
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.frames.stop();
        if self.own.is_some() {
            return;
        }
        // Joins the thread with the lock held: a new session starts another capture after it
        let mut active = ACTIVE_OUTPUT.lock();
        if let Some((_, sessions)) = active.as_mut() {
            *sessions -= 1;
            if *sessions == 0 {
                *active = None;
            }
        }
    }
}

/// Ends the sessions of a capture that ended, whatever ended it
struct StopGuard<'a>(&'a Shared);

impl Drop for StopGuard<'_> {
    fn drop(&mut self) {
        let mut joining = self.0.joining.lock();
        joining.is_stopped = true;
        for consumer in joining.consumers.drain(..) {
            consumer.frames.stop();
        }
    }
}

impl Drop for Consumer {
    fn drop(&mut self) {
        self.frames.stop();
    }
}

/// Captures one display
struct Worker<'a> {
    shared: &'a Shared,
    consumers: &'a mut Vec<Consumer>,
    selector: &'a mut Selector,
    demand: Demand,
    is_event_driven: bool,
    #[cfg(windows)]
    recovery_instance: u64,
    has_to_reopen: bool,

    pool: ImagePool,
    /// When this many images were last used at once
    used_at: Vec<Option<Instant>>,
    pool_waits: u64,
    opened: OpenDisplay,
}

fn run(shared: &Shared, memory: Memory) {
    let _stop = StopGuard(shared);
    cpp::set_thread_priority(true);
    let mut consumers = Vec::new();
    let mut selector = None;
    let mut display_rate = None;
    loop {
        let Some(demand) = await_demand(shared, &mut consumers, display_rate) else {
            return;
        };
        let is_reopening = selector.is_some();
        let selector = selector
            .get_or_insert_with(|| Selector::new(memory, demand.source == Source::ActiveOutput));
        let Some((demand, opened)) = open(
            shared,
            &mut consumers,
            selector,
            demand,
            display_rate,
            is_reopening,
        ) else {
            return;
        };
        let mut worker = Worker {
            shared,
            consumers: &mut consumers,
            selector,
            demand,
            is_event_driven: opened.display.is_event_driven(),
            #[cfg(windows)]
            recovery_instance: recovery::begin_capture(),
            has_to_reopen: false,
            pool: ImagePool::default(),
            used_at: Vec::new(),
            pool_waits: 0,
            opened,
        };
        if !worker.run() {
            worker.release_pool();
            return;
        }
        // Closed before the next one opens: some captures allow one session per display or app
        display_rate = worker.opened.display.get_refresh_rate();
    }
}

impl Worker<'_> {
    /// Captures until the display has to be opened again and no encoder uses it, false to end
    fn run(&mut self) -> bool {
        loop {
            self.shared.publish(Some(&self.opened));
            self.shared.is_reopening.store(false, Ordering::Release);
            let display = self.opened.display.clone();
            let mut end = display.capture(self);
            drop(display);
            if mem::take(&mut self.has_to_reopen) && end != CaptureEnd::Failed {
                debug!("Capture restart: source=explicit-display-switch");
                end = CaptureEnd::Reinit;
            }
            if end == CaptureEnd::Reinit {
                // Before taking the ones that joined meanwhile, so that they don't take the display
                self.shared.is_reopening.store(true, Ordering::Release);
                self.shared.publish(None);
            }
            self.consumers.extend(self.shared.take_joining());
            self.consumers
                .retain(|consumer| consumer.frames.is_running());
            for consumer in self.consumers.iter() {
                consumer
                    .client
                    .publish_touch_port(&self.opened, &consumer.request.stream, false);
            }
            if end != CaptureEnd::Reinit || !self.wait_for_encoders() {
                return false;
            }
            // Encoders read the metadata when they are made
            if !self.opened.display.commit_pending_metadata() {
                return true;
            }
        }
    }

    /// Waits until the encoders let go of the display, false to end
    fn wait_for_encoders(&mut self) -> bool {
        self.opened.display.prepare_for_reinit();
        self.used_at.clear();
        // Freeing these while encoders still have them open can crash the kernel's video memory
        // manager
        let (shared_images, images): (Vec<_>, Vec<_>) = self
            .pool
            .take_all()
            .into_iter()
            .partition(|image| image.is_shared_with_devices());
        drop(images);
        while Arc::strong_count(&self.opened.display) != 1 {
            // An encoder can hang in its driver
            if !self.shared.is_running() {
                release_later(shared_images);
                return false;
            }
            // Here and not by the encoders, which could drop a good frame of the next capture
            self.consumers.retain(|consumer| {
                drop(consumer.frames.take(Duration::ZERO));
                consumer.frames.is_running()
            });
            thread::sleep(Duration::from_millis(20));
        }
        let _teardown = TEARDOWN.lock();
        drop(shared_images);
        true
    }

    fn release_pool(&mut self) {
        let (shared_images, images): (Vec<_>, Vec<_>) = self
            .pool
            .take_all()
            .into_iter()
            .partition(|image| image.is_shared_with_devices());
        drop(images);
        release_later(shared_images);
    }

    fn pass(&mut self, frame: Option<Frame>) -> ControlFlow<()> {
        #[cfg(windows)]
        if frame.is_some()
            && let Some(output) = self.selector.get_output()
        {
            recovery::observe_frame(output, self.recovery_instance);
        }
        if self.is_event_driven {
            let joining = self.shared.take_joining();
            if frame.is_none() && joining.iter().any(|consumer| consumer.frames.is_running()) {
                self.opened.display.request_refresh();
            }
            self.consumers.extend(joining);
        }
        self.consumers.retain(|consumer| {
            if let Some(frame) = &frame {
                consumer.frames.push(frame.clone());
            }
            consumer.frames.is_running()
        });
        drop(frame);
        if !self.shared.is_running() {
            return ControlFlow::Break(());
        }
        if !self.is_event_driven {
            self.consumers.extend(self.shared.take_joining());
        }

        let display_rate = self.opened.display.get_refresh_rate();
        let demand = Demand::combine(get_live_requests(self.consumers), display_rate);
        // Restarting also sets up how the images are handed out
        self.has_to_reopen = demand
            .is_some_and(|demand| !self.demand.covers(&demand, display_rate))
            || self.selector.take_switch();
        if self.has_to_reopen {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }

    /// Drops the images that weren't needed for three seconds, besides the one just taken
    fn trim(&mut self) {
        let (others, used) = self.pool.count();
        let used = used + 1;
        let now = Instant::now();
        if self.used_at.len() <= used {
            self.used_at.resize(used + 1, None);
        }
        self.used_at[used] = Some(now);
        let needed = self
            .used_at
            .iter()
            .rposition(|at| at.is_some_and(|at| now - at < Duration::from_secs(3)))
            .unwrap_or(used)
            .max(used);
        if others + 1 > needed {
            self.pool.trim(others + 1 - needed);
            self.used_at.truncate(needed + 1);
        }
    }
}

impl FrameSink for Worker<'_> {
    fn has_cursor(&self) -> bool {
        !self.demand.hides_cursor && is_cursor_shown()
    }

    fn pull(&mut self) -> Option<FreeImage> {
        let mut waiting_since = None;
        let mut tries = 0;
        while self.shared.is_running() {
            let image = self.pool.take_free().or_else(|| {
                if self.pool.count().0 >= 12 {
                    return None;
                }
                Some(self.pool.add(self.opened.display.create_image()?))
            });
            let Some(image) = image else {
                waiting_since.get_or_insert_with(Instant::now);
                tries += 1;
                thread::sleep(Duration::from_millis(1));
                continue;
            };
            if let Some(since) = waiting_since {
                let waited = since.elapsed().as_secs_f64() * 1000.0;
                self.pool_waits += 1;
                if self.pool_waits <= 5 || waited > 1.5 || self.pool_waits.is_multiple_of(120) {
                    debug!(
                        "Capture image pool waited {waited}ms for a free image iterations={tries} count={}",
                        self.pool_waits
                    );
                }
            }
            if !image.get().is_shared_with_devices() {
                self.trim();
            }
            return Some(image);
        }
        None
    }

    fn push(&mut self, frame: Frame) -> ControlFlow<()> {
        self.pass(Some(frame))
    }

    fn report_idle(&mut self) -> ControlFlow<()> {
        self.pass(None)
    }
}

fn get_live_requests(consumers: &[Consumer]) -> impl Iterator<Item = &Request> {
    consumers
        .iter()
        .filter(|consumer| consumer.frames.is_running())
        .map(|consumer| &consumer.request)
}

/// Waits for a session that runs, None once the capture has to end
fn await_demand(
    shared: &Shared,
    consumers: &mut Vec<Consumer>,
    display_rate: Option<Rational>,
) -> Option<Demand> {
    loop {
        let mut joining = shared.joining.lock();
        consumers.append(&mut joining.consumers);
        if joining.is_stopped {
            return None;
        }
        drop(joining);
        consumers.retain(|consumer| consumer.frames.is_running());
        if let Some(demand) = Demand::combine(get_live_requests(consumers), display_rate) {
            return Some(demand);
        }
        shared
            .joined
            .wait_while(&mut shared.joining.lock(), |joining| {
                joining.consumers.is_empty() && !joining.is_stopped
            });
    }
}

/// Opens the display, waiting for it to come. None once the capture has to end.
fn open(
    shared: &Shared,
    consumers: &mut Vec<Consumer>,
    selector: &mut Selector,
    mut demand: Demand,
    display_rate: Option<Rational>,
    keeps_trying: bool,
) -> Option<(Demand, OpenDisplay)> {
    let mut retry = Retry::default();
    loop {
        if !consumers.first()?.client.is_target_valid() {
            return None;
        }
        if let Some(opened) = selector.open(&demand, retry.is_logged(), keeps_trying) {
            return Some((demand, opened));
        }
        if demand.source == Source::Black {
            error!("Synthetic black capture is unavailable for the selected encoder backend.");
            return None;
        }
        retry.wait();
        demand = await_demand(shared, consumers, display_rate)?;
    }
}

/// Frees images encoders may still have open, on a thread since that can take long
fn release_later(images: Vec<Arc<dyn Image>>) {
    if images.is_empty() {
        return;
    }
    let thread = thread::Builder::new()
        .name("video::d3dRelease".into())
        .spawn(move || {
            let _teardown = TEARDOWN.lock();
            drop(images);
        });
    if let Err(e) = thread {
        log::warn!("Failed to start async D3D image release thread: {e}");
    }
}
