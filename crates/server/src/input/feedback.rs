//! The session's queue of messages for the client's controllers, which the control stream drains

use std::collections::VecDeque;
use std::mem::{Discriminant, discriminant};
use std::sync::{Arc, Weak};

use parking_lot::Mutex;

#[derive(Clone, Copy)]
pub enum Admission {
    /// Replaces the same state, evicts ordinary events when full
    Coalesce,
    /// Replaces the controller's pending message of the kind in place
    ReplaceKind,
    /// Only if there is room
    Append,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TriggerEffect {
    pub mode: u8,
    pub parameters: [u8; 10],
}

#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Rumble {
        low: u16,
        high: u16,
    },
    TriggerRumble {
        left: u16,
        right: u16,
    },
    RequestMotion {
        kind: u8,
        rate: u16,
    },
    Led([u8; 3]),
    TriggerEffects {
        flags: u8,
        left: TriggerEffect,
        right: TriggerEffect,
    },
    HapticsPcm {
        sequence: u32,
        samples: [u8; 960],
    },
    SteamHaptic {
        length: u8,
        report: [u8; 12],
    },
    SteamSettings {
        command: u8,
        count: u8,
        triples: [u8; 27],
    },
    SpeakerPcm {
        owner: u64,
        generation: u32,
        sequence: u32,
        position: u64,
        samples: [u8; 960],
    },
}

/// What a message waits as when the queue is full
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Never evicted: a newer message replaces it
    State,
    Settings,
    Event,
}

impl Message {
    /// Of the state that a later message with the same key replaces
    fn get_state_key(&self) -> Option<(Discriminant<Message>, u16)> {
        let key = match self {
            Message::Rumble { .. } | Message::TriggerRumble { .. } | Message::Led(_) => 0,
            Message::RequestMotion {
                kind: kind @ 1..=2, ..
            } => (*kind).into(),
            Message::TriggerEffects { flags, .. } if flags & 0x0c != 0 => (flags & 0x0c).into(),
            Message::SteamHaptic { length, report } => match (report[0], length) {
                (0x80, 10..) => 0x80 << 2 | 3,
                // Pulses and commands are events, except those that stop their motors
                (id @ 0x81, 8..) if report[2..4] == [0; 2] || report[6..8] == [0; 2] => {
                    get_stop_key(id, report[1])?
                }
                (id @ 0x82, 4..) if report[2] == 0 => get_stop_key(id, report[1])?,
                _ => return None,
            },
            _ => return None,
        };
        Some((discriminant(self), key))
    }

    fn get_class(&self) -> Class {
        if self.get_state_key().is_some() {
            Class::State
        } else if matches!(self, Message::SteamSettings { .. }) {
            Class::Settings
        } else {
            Class::Event
        }
    }
}

fn is_same_kind(a: &Message, b: &Message) -> bool {
    match (a, b) {
        (Message::RequestMotion { kind: a, .. }, Message::RequestMotion { kind: b, .. }) => a == b,
        _ => discriminant(a) == discriminant(b),
    }
}

/// The report and a bit for each motor
fn get_stop_key(report: u8, motor: u8) -> Option<u16> {
    let motors = match motor {
        0 | 1 => 1 << motor,
        2 => 3,
        _ => return None,
    };
    Some(u16::from(report) << 2 | motors)
}

pub struct Pending {
    pub controller: u16,
    pub message: Message,
    pub from_vigem: bool,
    /// Of speaker samples only
    epoch: Option<Weak<Mutex<u32>>>,
}

/// Outlives the session, whose controllers may stay connected
#[derive(Clone, Default)]
pub struct Queue(Arc<Mutex<VecDeque<Pending>>>);

impl Queue {
    const CAPACITY: usize = 256;

    pub fn raise(&self, controller: u16, message: &Message) -> bool {
        self.send(controller, message, Admission::Coalesce, false, None)
    }

    /// Whether the message is pending or was delivered already
    pub fn raise_changed(
        &self,
        controller: u16,
        message: Message,
        last: &mut Option<Message>,
    ) -> bool {
        if last.as_ref() == Some(&message) {
            return true;
        }
        if !self.send(controller, &message, Admission::Coalesce, true, None) {
            return false;
        }
        *last = Some(message);
        true
    }

    pub fn send(
        &self,
        controller: u16,
        message: &Message,
        admission: Admission,
        from_vigem: bool,
        epoch: Option<&SpeakerEpoch>,
    ) -> bool {
        let pending = Pending {
            controller,
            message: message.clone(),
            from_vigem,
            epoch: epoch.map(|epoch| Arc::downgrade(&epoch.0)),
        };
        let mut queue = self.0.lock();
        match admission {
            Admission::Coalesce => return coalesce(&mut queue, pending),
            Admission::ReplaceKind => {
                if let Some(old) = queue
                    .iter_mut()
                    .find(|old| old.controller == controller && is_same_kind(&old.message, message))
                {
                    *old = pending;
                    return true;
                }
            }
            Admission::Append => {}
        }
        let has_room = queue.len() < Self::CAPACITY;
        if has_room {
            queue.push_back(pending);
        }
        has_room
    }

    pub fn discard(&self, controller: u16, is_dropped: impl Fn(&Message) -> bool) {
        self.0
            .lock()
            .retain(|pending| pending.controller != controller || !is_dropped(&pending.message));
    }

    /// Passes the pending messages to `send`, except outdated speaker samples
    pub fn drain(&self, mut send: impl FnMut(&Pending)) {
        loop {
            let Some(pending) = self.0.lock().pop_front() else {
                return;
            };
            let Message::SpeakerPcm { generation, .. } = pending.message else {
                send(&pending);
                continue;
            };
            let Some(epoch) = pending.epoch.as_ref().and_then(Weak::upgrade) else {
                continue;
            };
            // Held while sending: nothing old goes out once the epoch was reset
            let current = epoch.lock();
            if *current == generation {
                send(&pending);
            }
        }
    }
}

fn coalesce(queue: &mut VecDeque<Pending>, pending: Pending) -> bool {
    let class = pending.message.get_class();
    if let Some(key) = pending.message.get_state_key() {
        queue.retain(|old| {
            old.controller != pending.controller || old.message.get_state_key() != Some(key)
        });
    }
    let find = |class| {
        queue
            .iter()
            .position(|old| old.message.get_class() == class)
    };
    let limit = match class {
        Class::State => usize::MAX,
        Class::Settings => 16,
        Class::Event => 32,
    };
    let count = queue
        .iter()
        .filter(|old| old.message.get_class() == class)
        .count();
    let victim = if count >= limit {
        find(class)
    } else if queue.len() >= Queue::CAPACITY {
        find(Class::Event).or_else(|| (class != Class::Event).then(|| find(Class::Settings))?)
    } else {
        queue.push_back(pending);
        return true;
    };
    let Some(victim) = victim else { return false };
    queue.remove(victim);
    queue.push_back(pending);
    true
}

/// Invalidates speaker messages of older generations, even ones already taken from the queue
#[derive(Default)]
pub struct SpeakerEpoch(Arc<Mutex<u32>>);

impl SpeakerEpoch {
    pub fn reset(&self, generation: u32) {
        *self.0.lock() = generation;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rumble(low: u16) -> Message {
        Message::Rumble { low, high: 0 }
    }

    fn pulse(duration: u8) -> Message {
        let mut report = [0; 12];
        report[0] = 0x81;
        report[2] = duration;
        report[6] = 1;
        Message::SteamHaptic { length: 8, report }
    }

    #[test]
    fn keeps_every_controllers_state_in_a_haptic_burst() {
        let queue = Queue::default();
        for controller in 0..16 {
            assert!(queue.raise(controller, &rumble(1)));
        }
        for _ in 0..1000 {
            assert!(queue.raise(0, &pulse(1)));
        }
        for controller in 0..16 {
            assert!(queue.raise(controller, &pulse(0)));
            assert!(queue.raise(controller, &rumble(0)));
        }

        let (mut pulses, mut stopped) = (0, Vec::new());
        queue.drain(|pending| match &pending.message {
            Message::Rumble { low, .. } => stopped.push((pending.controller, *low)),
            message if *message == pulse(1) => pulses += 1,
            _ => {}
        });
        assert_eq!(pulses, 32);
        assert_eq!(stopped, Vec::from_iter((0..16).map(|id| (id, 0))));
    }

    #[test]
    fn drops_speaker_samples_of_a_replaced_stream() {
        let queue = Queue::default();
        let epoch = SpeakerEpoch::default();
        let send = |generation| {
            let message = Message::SpeakerPcm {
                owner: 1,
                generation,
                sequence: 0,
                position: 0,
                samples: [0; 960],
            };
            queue.send(0, &message, Admission::Append, false, Some(&epoch))
        };
        epoch.reset(1);
        assert!(send(1));
        epoch.reset(2);
        assert!(send(2));

        let mut generations = Vec::new();
        queue.drain(|pending| {
            if let Message::SpeakerPcm { generation, .. } = pending.message {
                generations.push(generation);
            }
        });
        assert_eq!(generations, [2]);
    }
}
