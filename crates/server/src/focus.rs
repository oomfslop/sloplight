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

fn parse_number(value: &str, default: i32, maximum: i32) -> i32 {
    Some(value)
        .filter(|value| !value.starts_with('+'))
        .and_then(|value| value.parse::<i32>().ok())
        .map_or(default, |value| value.clamp(0, maximum))
}

pub fn parse_attempts(value: &str) -> i32 {
    parse_number(value, 3, 100)
}

pub fn parse_timeout(value: &str) -> i32 {
    parse_number(value, 15, 300)
}

pub fn is_enabled(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "true" | "yes" | "enable" | "enabled" | "on" | "1"
    )
}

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
        Self::new(
            settings.attempts,
            settings.timeout_secs,
            settings.exit_on_first,
        )
    }

    /// None if there is nothing to try
    pub fn new(attempts: i32, timeout_secs: i32, exit_on_first: bool) -> Option<Self> {
        if attempts <= 0 || timeout_secs <= 0 {
            return None;
        }
        let timeout = Duration::from_secs(timeout_secs as u64);
        Some(Self {
            attempts,
            timeout,
            exit_on_first,
            hard_deadline: Instant::now() + timeout.max(Duration::from_secs(180)),
            seen: HashMap::new(),
            successes: 0,
        })
    }

    // Continue cheap discovery after a focus window expires: a replacement game
    // window may still appear. No stale window may be activated during that wait.
    pub fn is_active(&self) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_bound_the_attempts_and_the_time() {
        assert_eq!(
            ["12junk", "9999", "-1", "0"].map(parse_attempts),
            [3, 100, 0, 0]
        );
        assert_eq!(["", "9999", "240"].map(parse_timeout), [15, 300, 240]);
        assert!(Budget::<&str>::new(0, 15, false).is_none());
        assert!(Budget::<&str>::new(3, 0, false).is_none());

        for (timeout, limit) in [(15, 180), (240, 240)] {
            let start = Instant::now();
            let mut budget = Budget::new(3, timeout, true).unwrap();
            let limit = Duration::from_secs(limit);
            assert!((start + limit..=Instant::now() + limit).contains(&budget.hard_deadline));
            budget.observe("game");
            budget.confirm();
            assert!(!budget.is_active());
        }

        let mut late = Budget::new(3, 15, false).unwrap();
        late.hard_deadline = Instant::now() + Duration::from_secs(5);
        late.observe("game");
        assert_eq!(late.seen["game"], late.hard_deadline);
        late.hard_deadline = Instant::now();
        assert!(!late.is_active() && !late.can_focus(&"game"));
    }

    #[test]
    fn a_late_window_gets_its_own_time_but_a_seen_one_does_not() {
        let mut budget = Budget::new(2, 1, false).unwrap();
        budget.observe("splash");
        assert!(budget.can_focus(&"splash"));
        thread::sleep(Duration::from_millis(1100));
        budget.observe("splash");
        assert!(!budget.can_focus(&"splash"));
        budget.observe("game");
        assert!(budget.can_focus(&"game"));
        budget.confirm();
        assert!(budget.can_focus(&"game"));
        budget.confirm();
        assert!(!budget.is_active());
    }
}
