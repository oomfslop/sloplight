//! The thread that injects input and runs the timers of the virtual devices

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::session::spawn_shared;

type Task = Box<dyn FnOnce() + Send>;

/// A task without a time runs before all that wait for theirs
type Request = (Option<Instant>, Task);

static WORKER: Mutex<Option<(Sender<Request>, JoinHandle<()>)>> = Mutex::new(None);

pub fn start() {
    let (sender, receiver) = channel();
    let thread = spawn_shared("input", move || run(&receiver));
    *WORKER.lock().unwrap() = Some((sender, thread));
}

/// Runs what was scheduled without a delay first
pub fn stop() {
    let worker = WORKER.lock().unwrap().take();
    if let Some((sender, thread)) = worker {
        drop(sender);
        let _ = thread.join();
    }
}

pub fn schedule(delay: Duration, task: impl FnOnce() + Send + 'static) {
    let Some(at) = Instant::now().checked_add(delay) else {
        return;
    };
    let at = (!delay.is_zero()).then_some(at);
    if let Some((sender, _)) = &*WORKER.lock().unwrap() {
        let _ = sender.send((at, Box::new(task)));
    }
}

fn run(requests: &Receiver<Request>) {
    let mut timers = BTreeMap::new();
    let mut count = 0u64;
    loop {
        let request = match timers.first_key_value() {
            Some(((at, _), _)) => {
                requests.recv_timeout(Instant::saturating_duration_since(at, Instant::now()))
            }
            None => requests.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match request {
            Ok((None, task)) => task(),
            Ok((Some(at), task)) => {
                count += 1;
                timers.insert((at, count), task);
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some((_, task)) = timers.pop_first() {
                    task();
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}
