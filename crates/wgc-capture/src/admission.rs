use std::time::{Duration, Instant};

/// A ceiling on the source's frame rate: a minimum gap, without credits or catching up, so
/// callback jitter can't lower the compositor's rate
#[derive(Default)]
pub struct Admission {
    last_observed_source: i64,
    last_admitted: Option<Instant>,
    /// Of the last admitted frame, if it had a usable one
    source_anchor: Option<i64>,
}

impl Admission {
    /// `source` is the frame's time in 100 ns units
    pub fn admit(&mut self, fps: i32, source: i64, now: Instant) -> bool {
        if fps <= 0 {
            *self = Self::default();
            return true;
        }
        let advancing = source > 0 && source > self.last_observed_source;
        if source > 0 {
            self.last_observed_source = source;
        }
        if !advancing {
            // Such timestamps have no cadence: go by arrival until a fresh one is admitted
            self.source_anchor = None;
        }
        if let Some(last) = self.last_admitted {
            let early = match self.source_anchor {
                // Rounded down, so an exact 60 FPS source's 166666/166667 ticks meet 60 FPS
                Some(anchor) => source - anchor < (10_000_000 / i64::from(fps)).max(1),
                None => now - last < Duration::from_secs(1) / fps as u32,
            };
            if early {
                return false;
            }
        }
        self.last_admitted = Some(now);
        self.source_anchor = advancing.then_some(source);
        true
    }
}
