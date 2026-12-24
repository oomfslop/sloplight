//! When to capture the presentations of an event-driven source, in steady clock nanoseconds

use std::thread;
use std::time::Duration;

use super::super::get_now_ns;

/// Sleeps, then yields, then spins
pub(super) fn wait_until(deadline: u64) {
    const SLEEP_GUARD: u64 = 250_000;
    const YIELD_GUARD: u64 = 50_000;
    let remaining = deadline.saturating_sub(get_now_ns());
    if remaining > SLEEP_GUARD {
        thread::sleep(Duration::from_nanos(remaining - SLEEP_GUARD));
    }
    loop {
        let now = get_now_ns();
        if now >= deadline {
            return;
        }
        if deadline - now > YIELD_GUARD {
            thread::yield_now();
        }
    }
}

/// Limits the average rate, but lets a long interval pay for a short one
pub(super) struct RateLimiter {
    pub(super) interval: u64,
    pub(super) credit: u64,
    pub(super) last_delivery: Option<u64>,
}

impl RateLimiter {
    pub(super) fn new(interval: u64) -> Self {
        Self {
            interval,
            credit: 0,
            last_delivery: None,
        }
    }

    pub(super) fn get_available_credit(&self, now: u64) -> u64 {
        self.last_delivery.map_or(0, |last| {
            (self.credit + now.saturating_sub(last)).min(self.interval * 2)
        })
    }

    pub(super) fn get_next_delivery(&self, now: u64) -> u64 {
        if self.last_delivery.is_none() {
            return now;
        }
        now + self.interval.saturating_sub(self.get_available_credit(now))
    }

    pub(super) fn mark_delivered(&mut self, delivery: u64) {
        self.credit = match self.last_delivery {
            // An uneven source may lead with either half of a pair of presentations
            None => self.interval,
            // A gap of two frames is a stall, the resumed frame must not start a burst
            Some(last) if delivery.saturating_sub(last) >= self.interval * 2 => 0,
            Some(_) => self
                .get_available_credit(delivery)
                .saturating_sub(self.interval),
        };
        self.last_delivery = Some(delivery);
    }
}

/// Whether there is something to capture
#[derive(Default)]
pub(super) struct Latch {
    pub(super) is_needed: bool,
    pub(super) generation: u64,
    pending_since: Option<u64>,
}

impl Latch {
    pub(super) fn request(&mut self) {
        self.is_needed = true;
        self.generation += 1;
    }

    /// `is_pending` is about the next submitted commit, the completed framebuffer stays coherent
    pub(super) fn observe(&mut self, is_changed: bool, is_pending: bool) {
        if is_changed {
            self.request();
        }
        if !is_pending {
            self.pending_since = None;
        } else if is_changed || self.pending_since.is_none() {
            self.pending_since = Some(get_now_ns());
        }
    }

    pub(super) fn is_hung(&self) -> bool {
        self.pending_since
            .is_some_and(|since| get_now_ns() - since >= 5_000_000_000)
    }

    pub(super) fn mark_delivered(&mut self, generation: u64) {
        if generation == self.generation {
            self.is_needed = false;
        }
    }
}
