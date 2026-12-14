//! The nvhttp stream mutations: their worker and admission, /launch, /resume, /cancel, the
//! hardware metrics, and the end of a paired client's access

use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use log::{debug, error, info};
use serde_json::{Map, Value, json};

use crate::http::{Callback, HttpRequest, OwnedRequest, RawRequest};
use crate::nvhttp::{
    get_identity, log_request, platform, put_status, reply_unavailable, send_json, send_xml,
};
use crate::process::{self, Lifecycle};
use crate::remote_session::{self, Role};
use crate::{config, launch, topology};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Start,
    Cancel,
    Other,
}

/// The launch and resume route trace
#[derive(Clone, Copy)]
struct Trace {
    id: u64,
    label: &'static str,
}

impl Trace {
    fn log(trace: Option<Trace>, stage: &str, elapsed: Duration) {
        if let Some(Trace { id, label }) = trace {
            info!(
                "NVHTTP {label} trace #{id} {stage} elapsed_ms={}",
                elapsed.as_millis()
            );
        }
    }
}

/// Takes the trace ID of a start, 0 for the rest
pub type Handler = Box<dyn FnOnce(&RawRequest, Box<HttpRequest>, u64) + Send>;

struct Job {
    operation: &'static str,
    info: OwnedRequest,
    request: Box<HttpRequest>,
    handler: Handler,
    started: Instant,
    trace: Option<Trace>,
    /// The host end-stream epoch a Windows start was requested in
    ticket: Option<u64>,
}

impl Job {
    fn reply_busy(mut self) {
        reply_unavailable(
            &mut self.request,
            self.operation,
            "Another stream operation is still running. Retry after it completes; if this persists, check the host GPU and system-sleep logs.",
        );
        Trace::log(
            self.trace,
            "busy-503-response-write-returned",
            self.started.elapsed(),
        );
    }

    /// Answers a start that waited behind a cancel and didn't run
    fn end_waiting(mut self, reason: End) {
        let message = match reason {
            End::Expired => Some("Timed out waiting for the previous app to close."),
            End::Stopping => Some("The host is stopping before the app could start."),
            End::Disconnected => None,
        };
        if let Some(message) = message {
            reply_unavailable(&mut self.request, self.operation, message);
        }
        let stage = match reason {
            End::Expired => "handoff-expired",
            _ => "handoff-disconnected",
        };
        Trace::log(self.trace, stage, self.started.elapsed());
    }

    fn run(self) {
        let Job {
            operation,
            info,
            mut request,
            handler,
            started,
            trace,
            ticket,
        } = self;
        let task_started = Instant::now();
        Trace::log(trace, "worker-started", task_started - started);
        let completed = panic::catch_unwind(AssertUnwindSafe(|| {
            let admission = ticket.map(process::enter_start);
            if let Some(None) = admission {
                reply_unavailable(
                    &mut request,
                    operation,
                    "Stream request canceled by the host end-stream shortcut. Submit a new request.",
                );
                let stage = "host-start-canceled-503-response-write-returned";
                return Trace::log(trace, stage, started.elapsed());
            }
            handler(&info, request, trace.map_or(0, |trace| trace.id));
        }));
        if let Err(panic) = completed {
            let message = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("an unknown panic");
            error!("Blocking NVHTTP handler failed: {message}");
            return Trace::log(trace, "worker-failed", task_started.elapsed());
        }
        Trace::log(trace, "worker-completed", task_started.elapsed());
    }
}

#[derive(Clone, Copy)]
enum End {
    Disconnected,
    Expired,
    Stopping,
}

struct Waiting {
    id: u64,
    deadline: Instant,
    job: Job,
}

type Task = Box<dyn FnOnce() + Send>;

/// One mutation runs or is queued at a time. A Linux start may wait for a cancel to finish, as
/// long as its client stays connected.
#[derive(Default)]
struct Admission {
    active: u64,
    active_kind: Option<Kind>,
    next_id: u64,
    pending: Option<Waiting>,
    reserved: Option<Waiting>,
    stopping: bool,
    worker: Option<(Sender<Task>, JoinHandle<()>)>,
}

static ADMISSION: Mutex<Option<Admission>> = Mutex::new(None);
static NEXT_TRACE: AtomicU64 = AtomicU64::new(0);
/// Serializes cancel with the host end-stream shortcut
static CANCEL: Mutex<()> = Mutex::new(());
static METRICS: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
static METRICS_BUSY: AtomicBool = AtomicBool::new(false);

fn lock_admission() -> MutexGuard<'static, Option<Admission>> {
    ADMISSION.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Lease(u64);

impl Drop for Lease {
    fn drop(&mut self) {
        finish(self.0);
    }
}

fn enqueue(admission: &mut Admission, task: impl FnOnce() + Send + 'static) {
    let (sender, _) = admission.worker.get_or_insert_with(|| {
        let (sender, receiver) = mpsc::channel::<Task>();
        let worker = thread::Builder::new()
            .name("nvhttp-worker".into())
            .spawn(move || receiver.into_iter().for_each(|task| task()))
            .unwrap();
        (sender, worker)
    });
    let _ = sender.send(Box::new(task));
}

/// Runs the handler on the worker of the stream mutations, answering 503 when another one has it
pub fn submit(
    operation: &'static str,
    info: OwnedRequest,
    request: Box<HttpRequest>,
    handler: Handler,
) {
    let kind = match operation {
        "launch" | "resume" => Kind::Start,
        "cancel" => Kind::Cancel,
        _ => Kind::Other,
    };
    let trace = (kind == Kind::Start).then(|| {
        let id = NEXT_TRACE.fetch_add(1, Relaxed) + 1;
        let label = if operation == "resume" {
            "Resume"
        } else {
            "launch"
        };
        info!("NVHTTP {label} trace #{id} entered GET /{operation} route.");
        Trace { id, label }
    });
    let fenced =
        cfg!(windows) && matches!(operation, "launch" | "resume" | "cancel" | "SleepAccepted");
    let job = Job {
        operation,
        info,
        request,
        handler,
        started: Instant::now(),
        trace,
        ticket: fenced.then(process::get_start_ticket),
    };
    let mut guard = lock_admission();
    let admission = guard.get_or_insert_with(Admission::default);
    if admission.stopping {
        drop(guard);
        return job.reply_busy();
    }
    if admission.active == 0 {
        admission.next_id += 1;
        let id = admission.next_id;
        admission.active = id;
        admission.active_kind = Some(kind);
        let (started, trace) = (job.started, job.trace);
        enqueue(admission, move || {
            let _lease = Lease(id);
            job.run();
        });
        drop(guard);
        return Trace::log(trace, "submit-returned", started.elapsed());
    }
    let waits = cfg!(target_os = "linux")
        && kind == Kind::Start
        && admission.active_kind == Some(Kind::Cancel)
        && admission.pending.is_none()
        && get_identity(&job.info).is_some();
    if !waits {
        drop(guard);
        return job.reply_busy();
    }
    admission.next_id += 1;
    let id = admission.next_id;
    let deadline = job.started + Duration::from_secs(20);
    job.request.watch(
        deadline.saturating_duration_since(Instant::now()),
        Callback::from_fn(move |expired| {
            end_waiting(
                id,
                if expired {
                    End::Expired
                } else {
                    End::Disconnected
                },
            )
        }),
    );
    let (started, trace) = (job.started, job.trace);
    admission.pending = Some(Waiting { id, deadline, job });
    drop(guard);
    Trace::log(trace, "handoff-waiting", started.elapsed());
}

/// A watched waiting start ended: its client left or its deadline passed
fn end_waiting(id: u64, reason: End) {
    let mut guard = lock_admission();
    let Some(admission) = guard.as_mut() else {
        return;
    };
    let waiting = if admission.pending.as_ref().is_some_and(|w| w.id == id) {
        admission.pending.take()
    } else if admission.reserved.as_ref().is_some_and(|w| w.id == id) && admission.active == id {
        admission.active = 0;
        admission.reserved.take()
    } else {
        None
    };
    drop(guard);
    if let Some(waiting) = waiting {
        waiting.job.end_waiting(reason);
    }
}

/// The active mutation finished: a start waiting behind it runs next
fn finish(id: u64) {
    let mut guard = lock_admission();
    let Some(admission) = guard.as_mut() else {
        return;
    };
    if admission.active != id {
        return;
    }
    admission.active = 0;
    if admission.stopping {
        return;
    }
    let Some(mut next) = admission.pending.take() else {
        return;
    };
    admission.next_id += 1;
    next.id = admission.next_id;
    let reason = if Instant::now() >= next.deadline {
        End::Expired
    } else if !next.job.request.connected() {
        End::Disconnected
    } else {
        let id = next.id;
        admission.active = id;
        admission.active_kind = Some(Kind::Start);
        admission.reserved = Some(next);
        enqueue(admission, move || run_reserved(id));
        return;
    };
    drop(guard);
    next.job.end_waiting(reason);
}

fn run_reserved(id: u64) {
    let mut guard = lock_admission();
    let Some(admission) = guard.as_mut() else {
        return;
    };
    if admission.active != id || admission.reserved.as_ref().is_none_or(|w| w.id != id) {
        return;
    }
    let waiting = admission.reserved.take().unwrap();
    let rejection = if admission.stopping {
        Some(End::Stopping)
    } else if Instant::now() >= waiting.deadline {
        Some(End::Expired)
    } else if !waiting.job.request.connected() {
        Some(if Instant::now() >= waiting.deadline {
            End::Expired
        } else {
            End::Disconnected
        })
    } else {
        None
    };
    if let Some(reason) = rejection {
        admission.active = 0;
        drop(guard);
        return waiting.job.end_waiting(reason);
    }
    drop(guard);
    let _lease = Lease(id);
    waiting.job.run();
}

/// Refuses new mutations and ends the waiting start
pub fn stop_admission() {
    let mut guard = lock_admission();
    let admission = guard.get_or_insert_with(Admission::default);
    admission.stopping = true;
    let pending = admission.pending.take();
    let reserved = admission.reserved.take();
    if reserved.is_some() {
        admission.active = 0;
    }
    drop(guard);
    for waiting in pending.into_iter().chain(reserved) {
        waiting.job.end_waiting(End::Stopping);
    }
}

/// Waits for the running mutation and hardware metrics sample
pub fn join() {
    let worker = lock_admission().as_mut().and_then(|a| {
        a.stopping = true;
        a.worker.take()
    });
    if let Some((sender, worker)) = worker {
        drop(sender);
        let _ = worker.join();
    }
    if let Some(metrics) = METRICS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
    {
        let _ = metrics.join();
    }
}

/// The stream lifecycle gate once no RTSP teardown runs: starts yield it to teardown
pub fn lock_for_start() -> Lifecycle {
    let mut waited = false;
    loop {
        let lifecycle = Lifecycle::lock();
        if !(platform().is_tearing_down)() {
            if waited {
                debug!("Stream start: prior RTSP teardown completed; lifecycle gate acquired.");
            }
            return lifecycle;
        }
        if !waited {
            waited = true;
            debug!("Stream start: yielding lifecycle gate to prior RTSP teardown.");
        }
        drop(lifecycle);
        thread::sleep(Duration::from_millis(1));
    }
}

/// Runs `run` holding the stream lifecycle gate unless streams are active, returning whether it
/// ran. A probe waits for the gate, a power action doesn't.
pub fn run_idle(probe: bool, run: impl FnOnce()) -> bool {
    let _lifecycle = if probe {
        let lifecycle = lock_for_start();
        if launch::has_stream_activity() {
            return false;
        }
        lifecycle
    } else {
        let Some(lifecycle) = Lifecycle::try_lock() else {
            return false;
        };
        // An app retained for Resume counts; its liveness isn't polled while the gate is held
        if process::get_app_id() > 0
            || launch::has_stream_activity()
            || remote_session::has_owners()
        {
            return false;
        }
        lifecycle
    };
    run();
    true
}

pub fn start_stream(resume: bool) -> Handler {
    Box::new(move |info, mut request, trace_id| {
        let label = if resume { "Resume" } else { "launch" };
        process::poll_app();
        let wait_started = Instant::now();
        let _lifecycle = lock_for_start();
        let current_appid = process::get_app_id();
        info!(
            "NVHTTP {label} trace #{trace_id} acquired stream lifecycle gate after {} ms.",
            wait_started.elapsed().as_millis()
        );
        launch::start_stream(&mut request, info, resume, current_appid, trace_id);
    })
}

fn cleanup_idle_display() {
    let Some(_activity) = process::enter_activity() else {
        return;
    };
    let _lifecycle = Lifecycle::lock();
    launch::cleanup_idle_display();
}

pub fn cancel(info: &RawRequest, mut request: Box<HttpRequest>) {
    let _cancel = CANCEL.lock().unwrap_or_else(PoisonError::into_inner);
    log_request(info);
    // Reserved before sampling the session state, through teardown and the final display cleanup
    #[cfg(windows)]
    let _cleanup = process::reserve_cleanup();
    let mut root = Map::new();
    let mut answer = |canceled: bool, code: u16, message: Option<&str>| {
        root.insert("cancel".into(), (canceled as i32).into());
        put_status(&mut root, code, message);
    };
    let Some(client) = get_identity(info) else {
        answer(false, 403, Some("A paired TLS client identity is required"));
        return send_xml(&mut request, root, true);
    };
    let Some(activity) = process::enter_activity() else {
        answer(
            false,
            503,
            Some("Host end-stream cleanup is in progress. Retry after it completes."),
        );
        return send_xml(&mut request, root, true);
    };
    // A natural exit clears the app before the client's final cancel: acknowledge it without
    // touching another client's transports or a newly admitted app
    if process::poll_app() <= 0 {
        answer(true, 200, None);
        drop(activity);
        return send_xml(&mut request, root, true);
    }
    if remote_session::has_owners() && client.uuid != process::get_active_game().client_uuid {
        answer(
            false,
            403,
            Some(
                "Only the configured running-game owner may cancel this game while Remote Input or Remote Monitor is active",
            ),
        );
        drop(activity);
        return send_xml(&mut request, root, true);
    }
    remote_session::clear(&remote_session::APP_REPLACEMENTS, &client.uuid);
    answer(true, 200, None);
    let preserve_deferred_launch =
        cfg!(windows) && process::is_launch_deferred() && process::get_session_count() == 0;
    if preserve_deferred_launch {
        info!(
            "Cancel requested while app launch is deferred; preserving deferred app and virtual display state."
        );
    }
    (platform().terminate_sessions)(preserve_deferred_launch);
    if !preserve_deferred_launch {
        process::terminate(
            false,
            false,
            false,
            info.get_query("keep_app") == Some(b"1"),
        );
        // The config is reverted whether the app ended or not
        #[cfg(windows)]
        cleanup_idle_display();
    }
    drop(activity);
    send_xml(&mut request, root, true);
}

/// The host end-stream shortcut's terminal action, under the cancel lock
pub fn run_exclusive(run: impl FnOnce()) {
    let _cancel = CANCEL.lock().unwrap_or_else(PoisonError::into_inner);
    run();
}

/// Enabled, the authenticated viewer has a running video stream: Ok(the sampling interval)
fn check_metrics_access(info: &RawRequest) -> Result<i64, (u16, &'static str)> {
    let enabled = config::get_setting("sunshine", "hardware_metrics")
        .as_bool()
        .unwrap_or(false);
    let interval = config::get_setting("sunshine", "hardware_metrics_interval")
        .as_i64()
        .unwrap_or(1000);
    if !enabled {
        return Err((403, "Hardware metrics are disabled"));
    }
    let Some(client) = get_identity(info) else {
        return Err((403, "An authenticated viewer is required"));
    };
    if !unsafe { (platform().has_running_video)(client.uuid.as_str().into()) } {
        return Err((409, "An active video stream is required"));
    }
    Ok(interval)
}

pub fn get_hardware_metrics(info: &RawRequest, mut request: Box<HttpRequest>) {
    let reject = |request: &mut HttpRequest, (status, error): (u16, &str)| {
        send_json(request, status, &json!({ "error": error }))
    };
    if let Err(rejection) = check_metrics_access(info) {
        return reject(&mut request, rejection);
    }
    if METRICS_BUSY.swap(true, Relaxed) {
        return reject(&mut request, (503, "Hardware metrics are busy"));
    }
    let info = info.copy();
    let worker = thread::spawn(move || {
        // No configuration gate or client lock is held across the sample, so access is checked again
        let sample = check_metrics_access(&info).map(|interval| {
            let mut sample = Vec::new();
            let sampled = unsafe {
                (platform().sample_metrics)(
                    interval as i32,
                    (&raw mut sample).cast(),
                    crate::apps_api::write_bytes,
                )
            };
            sampled.then_some(sample)
        });
        match sample
            .and_then(|sample| check_metrics_access(&info).map(|interval| (sample, interval)))
        {
            Err(rejection) => reject(&mut request, rejection),
            Ok((None, _)) => reject(&mut request, (503, "Hardware metrics are unavailable")),
            Ok((Some(sample), interval)) => {
                let mut body: Value = serde_json::from_slice(&sample).unwrap_or_default();
                body["interval_ms"] = interval.clamp(500, 10000).into();
                send_json(&mut request, 200, &body);
            }
        }
        METRICS_BUSY.store(false, Relaxed);
    });
    *METRICS.lock().unwrap_or_else(PoisonError::into_inner) = Some(worker);
}

/// Crosses the start gate: a launch that read the old pairing state either fails its final
/// recheck or has published the pending session the caller then removes
fn cross_start_gate() {
    drop(lock_for_start());
}

/// Ends the sessions and Remote Monitor of a client whose pairing was disabled or removed
fn revoke(uuid: &str) {
    let Some(_activity) = process::enter_activity() else {
        return;
    };
    cross_start_gate();
    unsafe { (platform().disconnect_sessions)(uuid.into(), false, std::ptr::null_mut(), None) };
    unsafe { (platform().notify_monitor_unpair)(uuid.into()) };
    remote_session::forget_client(uuid);
    cleanup_idle_display();
}

pub fn unpair_client(uuid: &str) -> bool {
    let Some(_activity) = process::enter_activity() else {
        return false;
    };
    if !topology::remove_client(uuid) {
        return false;
    }
    revoke(uuid);
    crate::clients::save_state()
}

/// True only when the cleared pairing state was persisted
pub fn unpair_all_clients() -> bool {
    let Some(_activity) = process::enter_activity() else {
        return false;
    };
    let Some(uuids) = topology::clear_clients() else {
        return false;
    };
    cross_start_gate();
    for uuid in &uuids {
        unsafe {
            (platform().disconnect_sessions)(
                uuid.as_str().into(),
                false,
                std::ptr::null_mut(),
                None,
            )
        };
        unsafe { (platform().notify_monitor_unpair)(uuid.as_str().into()) };
        remote_session::forget_client(uuid);
    }
    cleanup_idle_display();
    crate::clients::save_state()
}

/// Whether it was saved
pub fn set_client_enabled(uuid: &str, enabled: bool) -> bool {
    let Some(_activity) = process::enter_activity() else {
        return false;
    };
    let Some((previously_enabled, saved)) = crate::clients::set(uuid, "enabled", enabled) else {
        return false;
    };
    if !enabled || (!saved && !previously_enabled) {
        revoke(uuid);
    }
    saved
}

/// Whether any of the client's sessions or its Remote Monitor ended
pub fn disconnect_client(uuid: &str) -> bool {
    let Some(_activity) = process::enter_activity() else {
        return false;
    };
    // Taken before the transports stop: joining may retain it for Resume, and a launch admitted
    // after this point mustn't be released
    let monitor_generation =
        config::get_setting("video", "remote_monitor_disconnect_on_client_disconnect")
            .as_bool()
            .unwrap_or(false)
            .then(|| remote_session::get_owner_generation(uuid, Role::Monitor))
            .flatten();
    let mut input_generations = Vec::<u8>::new();
    let disconnected = unsafe {
        (platform().disconnect_sessions)(
            uuid.into(),
            true,
            (&raw mut input_generations).cast(),
            Some(crate::apps_api::write_bytes),
        )
    };
    // The pending launches the disconnect removed, never a newer Input owner admitted since
    for generation in input_generations.as_chunks::<8>().0 {
        remote_session::forget_owner(uuid, Role::Input, u64::from_ne_bytes(*generation));
    }
    let Some(generation) = monitor_generation else {
        return disconnected;
    };
    let _lifecycle = Lifecycle::lock();
    // A joining session may have released this generation already: only retained or pending
    // ownership is released here, never a newer launch's
    if remote_session::get_owner_generation(uuid, Role::Monitor) != Some(generation) {
        return disconnected;
    }
    let released = launch::release_monitor(uuid, generation, "Paired client disconnected");
    if released {
        remote_session::forget_owner(uuid, Role::Monitor, generation);
    }
    launch::cleanup_idle_display();
    disconnected || released
}
