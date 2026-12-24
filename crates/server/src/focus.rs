//! Brings the windows of a launched app to the front as they appear

#[cfg(windows)]
mod windows;

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::mpsc::{self, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::settings;

#[cfg(windows)]
pub use windows::{find_game_windows, start};

/// Discovery and focus have separate bounds. Wait for eligible windows for at most
/// max(180s, timeout); a newly observed one arms the configured focus window without
/// moving that hard cap or replenishing confirmations.
/// Adapted from Jonathan Malmaud's Vibepollo PR573 (026775b930ce).
pub struct Budget<W> {
    attempts: i32,
    timeout: Duration,
    exit_on_first: bool,
    hard_deadline: Instant,
    seen: HashMap<W, Instant>,
    successes: i32,
}

impl<W: Eq + Hash> Budget<W> {
    pub fn from_settings() -> Option<Self> {
        let settings = settings::get().app_focus;
        if settings.attempts <= 0 || settings.timeout_secs <= 0 {
            return None;
        }
        let timeout = Duration::from_secs(settings.timeout_secs as u64);
        Some(Self {
            attempts: settings.attempts,
            timeout,
            exit_on_first: settings.exit_on_first,
            hard_deadline: Instant::now() + timeout.max(Duration::from_secs(180)),
            seen: HashMap::new(),
            successes: 0,
        })
    }

    // Continue cheap discovery after a focus window expires: a replacement game
    // window may still appear. No stale window may be activated during that wait.
    fn is_active(&self) -> bool {
        self.successes < self.attempts && Instant::now() < self.hard_deadline
    }

    pub fn can_focus(&self, window: &W) -> bool {
        self.is_active()
            && self
                .seen
                .get(window)
                .is_some_and(|deadline| Instant::now() < *deadline)
    }

    pub fn observe(&mut self, window: W) {
        if self.is_active() {
            let deadline = (Instant::now() + self.timeout).min(self.hard_deadline);
            self.seen.entry(window).or_insert(deadline);
        }
    }

    pub fn confirm(&mut self) {
        self.successes += if self.exit_on_first { self.attempts } else { 1 };
    }
}

/// Until dropped
pub struct Focus {
    stop: Option<Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl Focus {
    /// Tries every second, while the budget lasts
    pub fn start<W: Eq + Hash + Send + 'static>(
        mut budget: Budget<W>,
        mut try_focus: impl FnMut(&mut Budget<W>, &dyn Fn() -> bool) + Send + 'static,
    ) -> Self {
        let (stop, stopped) = mpsc::channel();
        let worker = thread::spawn(move || {
            let is_stopped = || !matches!(stopped.try_recv(), Err(TryRecvError::Empty));
            while !is_stopped() && budget.is_active() {
                try_focus(&mut budget, &is_stopped);
                let _ = stopped.recv_timeout(Duration::from_secs(1));
            }
        });
        Self {
            stop: Some(stop),
            worker: Some(worker),
        }
    }
}

impl Drop for Focus {
    fn drop(&mut self) {
        self.stop = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
