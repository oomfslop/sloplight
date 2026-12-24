use std::time::{Duration, Instant};

use log::debug;

/// Logs the range and average of a value about every 20 seconds, for debugging
pub struct Tracker {
    message: &'static str,
    units: &'static str,
    min: f64,
    max: f64,
    total: f64,
    calls: u32,
    since: Instant,
}

impl Tracker {
    pub fn new(message: &'static str, units: &'static str) -> Self {
        Tracker {
            message,
            units,
            min: f64::MAX,
            max: f64::MIN,
            total: 0.0,
            calls: 0,
            since: Instant::now(),
        }
    }

    pub fn collect(&mut self, value: f64) {
        if !log::log_enabled!(log::Level::Debug) {
            return;
        }
        let now = Instant::now();
        if self.calls == 0 {
            self.since = now;
        } else if now > self.since + Duration::from_secs(20) {
            let units = self.units;
            debug!(
                "{} (min/max/avg): {:.2}{units}/{:.2}{units}/{:.2}{units}",
                self.message,
                self.min,
                self.max,
                self.total / f64::from(self.calls)
            );
            *self = Tracker::new(self.message, units);
        }
        self.min = self.min.min(value);
        self.max = self.max.max(value);
        self.total += value;
        self.calls += 1;
    }
}
