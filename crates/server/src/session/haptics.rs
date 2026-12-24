//! The strength of waveform haptics

use std::time::{Duration, Instant};

/// Boosts one controller's actuators
#[derive(Default)]
pub struct Gain(Option<State>);

struct State {
    lift: f64,
    peak_envelope: f64,
    strength: f64,
    next_sequence: u32,
    last_packet: Instant,
    last_active_packet: Instant,
    peak_time: Instant,
}

fn read(sample: &[u8]) -> f64 {
    f64::from(i16::from_le_bytes([sample[0], sample[1]]))
}

fn write(sample: &mut [u8], value: f64) {
    sample.copy_from_slice(&(value.round() as i16).to_le_bytes());
}

impl Gain {
    /// Measure each actuator's peak over a 5 ms S16LE stereo packet. Add the same amount to both
    /// active peak envelopes, then scale each channel's whole waveform linearly. This preserves the
    /// difference between their peak strengths without adding DC, mixing channels or flattening
    /// peaks.
    pub fn apply(&mut self, samples: &mut [u8], strength: f64, sequence: u32, now: Instant) {
        if samples.is_empty()
            || !samples.len().is_multiple_of(4)
            || !(0.0..=4.0).contains(&strength)
        {
            self.0 = None;
            return;
        }
        if strength <= 1.0 {
            self.0 = None;
            if strength != 1.0 {
                for sample in samples.chunks_exact_mut(2) {
                    write(sample, read(sample) * strength);
                }
            }
            return;
        }

        let mut peaks = [0f64; 2];
        for (index, sample) in samples.chunks_exact(2).enumerate() {
            let sample = read(sample);
            let limit = if sample < 0.0 { 32768.0 } else { 32767.0 };
            peaks[index % 2] = peaks[index % 2].max(sample.abs() / limit);
        }
        let strongest = peaks[0].max(peaks[1]);
        let state = self.0.take().filter(|state| {
            sequence == state.next_sequence
                && strength == state.strength
                && now.saturating_duration_since(state.last_packet) <= Duration::from_millis(50)
        });
        if strongest == 0.0 {
            // Brief silent gaps must not forget the strong effect immediately
            // preceding them. Keep the shared lift without emitting any vibration.
            self.0 = state
                .filter(|state| {
                    now.saturating_duration_since(state.last_active_packet)
                        < Duration::from_millis(100)
                })
                .map(|state| State {
                    next_sequence: sequence.wrapping_add(1),
                    last_packet: now,
                    ..state
                });
            return;
        }
        // A silent actuator stays silent; it must not prevent boosting the other.
        let weakest = match peaks {
            [left, 0.0] => left,
            [0.0, right] => right,
            [left, right] => left.min(right),
        };
        let retain = |seconds: f64| (-((samples.len() / 4) as f64) / (48000.0 * seconds)).exp();
        let (peak_envelope, peak_time) = match &state {
            Some(state) if strongest < state.peak_envelope => {
                let envelope = if now.saturating_duration_since(state.peak_time)
                    > Duration::from_millis(100)
                {
                    // Keep recent strong effects as the headroom reference. Otherwise a
                    // following weak effect would get a bigger lift and lose its contrast.
                    // After the hold, release the reference gradually over 200 ms.
                    strongest + (state.peak_envelope - strongest) * retain(0.200)
                } else {
                    state.peak_envelope
                };
                (envelope, state.peak_time)
            }
            _ => (strongest, now),
        };
        let target = (weakest * (strength - 1.0)).min(1.0 - peak_envelope);
        // Ease increases over 20 ms. Back off immediately when the next
        // packet needs more headroom, so no sample can overflow or hard-clip.
        let lift = state.map_or(target, |state| {
            target.min(target + (state.lift - target) * retain(0.020))
        });
        self.0 = Some(State {
            lift,
            peak_envelope,
            strength,
            next_sequence: sequence.wrapping_add(1),
            last_packet: now,
            last_active_packet: now,
            peak_time,
        });
        let gains = peaks.map(|peak| if peak == 0.0 { 1.0 } else { 1.0 + lift / peak });
        for (index, sample) in samples.chunks_exact_mut(2).enumerate() {
            write(sample, read(sample) * gains[index % 2]);
        }
    }
}
