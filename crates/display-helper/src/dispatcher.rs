//! Runs display operations on one serialized worker, each inside the borrow gate, and delays
//! verifications on a separate timer thread so they never block refresh or RESET

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{JoinHandle, sleep};
use std::time::{Duration, Instant};

use display::types::Snapshot;

use crate::borrow::enter_native_scope;
use crate::model::{ApplyOutcome, ApplyRequest, RecoveryOutcome, ResolvedTarget, Token};
use crate::ops::Core;

type Task = Box<dyn FnOnce(&Core) + Send>;

struct Lane<T> {
    tasks: Mutex<VecDeque<T>>,
    pushed: Condvar,
}

impl<T> Default for Lane<T> {
    fn default() -> Self {
        Self {
            tasks: Mutex::default(),
            pushed: Condvar::new(),
        }
    }
}

impl<T> Lane<T> {
    fn push(&self, task: T) {
        self.tasks.lock().unwrap().push_back(task);
        self.pushed.notify_one();
    }

    fn pop(&self, stop: &AtomicBool) -> Option<T> {
        let tasks = self.tasks.lock().unwrap();
        let mut tasks = self
            .pushed
            .wait_while(tasks, |t| t.is_empty() && !stop.load(Ordering::Acquire))
            .unwrap();
        if stop.load(Ordering::Acquire) {
            None
        } else {
            tasks.pop_front()
        }
    }
}

type TimerTask = Box<dyn FnOnce(&Shared) + Send>;

struct Shared {
    core: Arc<Core>,
    worker: Lane<Task>,
    timer: Lane<TimerTask>,
    stop: AtomicBool,
}

pub struct Dispatcher {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

/// Sleeps in slices, false once cancelled before the delay ran out
fn wait_cancellable(delay: Duration, step: Duration, cancelled: &dyn Fn() -> bool) -> bool {
    let end = Instant::now() + delay;
    loop {
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        if cancelled() {
            return false;
        }
        sleep(remaining.min(step));
    }
}

impl Dispatcher {
    pub fn new(core: Arc<Core>) -> Self {
        let shared = Arc::new(Shared {
            core,
            worker: Lane::default(),
            timer: Lane::default(),
            stop: AtomicBool::new(false),
        });
        let worker = shared.clone();
        let timer = shared.clone();
        let threads = vec![
            std::thread::spawn(move || {
                let stopping = || worker.stop.load(Ordering::Acquire);
                while let Some(task) = worker.worker.pop(&worker.stop) {
                    let Some(_scope) = enter_native_scope(true, &stopping) else {
                        if stopping() {
                            break;
                        }
                        worker.worker.tasks.lock().unwrap().push_front(task);
                        continue;
                    };
                    task(&worker.core);
                }
            }),
            std::thread::spawn(move || {
                while let Some(task) = timer.timer.pop(&timer.stop) {
                    task(&timer);
                }
            }),
        ];
        Self { shared, threads }
    }

    pub fn dispatch_apply(
        &self,
        request: ApplyRequest,
        token: Token,
        delay: Duration,
        completion: impl FnOnce(ApplyOutcome) + Send + 'static,
    ) {
        self.shared.worker.push(Box::new(move |core| {
            if !wait_cancellable(delay, Duration::from_millis(100), &|| token.is_cancelled()) {
                completion(ApplyOutcome::default());
                return;
            }
            completion(core.run_apply(&request, &token, false, false));
        }));
    }

    pub fn dispatch_verification(
        &self,
        request: ApplyRequest,
        topology: Option<Vec<Vec<String>>>,
        target: Option<ResolvedTarget>,
        token: Token,
        delay: Duration,
        completion: impl FnOnce(bool) + Send + 'static,
    ) {
        let cancelled = token.clone();
        let verify: Task = Box::new(move |core| {
            completion(core.run_verification(&request, topology.as_ref(), target.as_ref(), &token))
        });
        if delay.is_zero() {
            self.shared.worker.push(verify);
            return;
        }
        self.shared.timer.push(Box::new(move |shared| {
            let stopped = || shared.stop.load(Ordering::Acquire) || cancelled.is_cancelled();
            if wait_cancellable(delay, Duration::from_millis(100), &stopped) && !stopped() {
                shared.worker.push(verify);
            }
        }));
    }

    /// Not cancellable once ordered behind earlier work; a later APPLY observes the reset
    pub fn dispatch_reset(&self, completion: impl FnOnce(bool) + Send + 'static) {
        self.shared.worker.push(Box::new(move |core| {
            completion(core.displays.reset_staged_apply_state())
        }));
    }

    pub fn dispatch_refresh_rate(
        &self,
        device_id: String,
        numerator: u32,
        denominator: u32,
        token: Token,
        completion: impl FnOnce(bool) + Send + 'static,
    ) {
        self.shared.worker.push(Box::new(move |core| {
            completion(
                !token.is_cancelled() && core.set_refresh_rate(&device_id, numerator, denominator),
            );
        }));
    }

    /// The grace period is cancellable so a DISARM or APPLY can take over before any mutation
    pub fn dispatch_recovery(
        &self,
        token: Token,
        delay: Duration,
        completion: impl FnOnce(RecoveryOutcome) + Send + 'static,
    ) {
        self.shared.worker.push(Box::new(move |core| {
            if !wait_cancellable(delay, Duration::from_millis(50), &|| token.is_cancelled()) {
                completion(RecoveryOutcome::default());
                return;
            }
            completion(core.run_recovery(&token));
        }));
    }

    pub fn dispatch_recovery_validation(
        &self,
        snapshot: Snapshot,
        token: Token,
        completion: impl FnOnce(bool) + Send + 'static,
    ) {
        self.shared.worker.push(Box::new(move |core| {
            completion(core.run_recovery_validation(&snapshot, &token))
        }));
    }
}

impl Drop for Dispatcher {
    fn drop(&mut self) {
        {
            let _worker = self.shared.worker.tasks.lock().unwrap();
            let _timer = self.shared.timer.tasks.lock().unwrap();
            self.shared.stop.store(true, Ordering::Release);
        }
        self.shared.worker.pushed.notify_all();
        self.shared.timer.pushed.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}
