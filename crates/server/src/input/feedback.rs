//! The session's queue of messages for the client's controllers, which the control stream drains

use std::ffi::{c_int, c_void};
use std::ptr;

use super::injector::host;

#[repr(C)]
pub struct Host {
    open: unsafe extern "C" fn(context: *mut c_void) -> *mut c_void,
    close: unsafe extern "C" fn(queue: *mut c_void),
    raise: unsafe extern "C" fn(
        queue: *mut c_void,
        message: *const RawMessage,
        admission: Admission,
    ) -> bool,
    discard: unsafe extern "C" fn(queue: *mut c_void, controller: u16, kind: c_int),
    create_speaker_epoch: extern "C" fn() -> *mut c_void,
    reset_speaker_epoch: unsafe extern "C" fn(epoch: *mut c_void, generation: u32),
    free_speaker_epoch: unsafe extern "C" fn(epoch: *mut c_void),
}

#[repr(C)]
struct RawMessage {
    kind: c_int,
    controller: u16,
    from_vigem: bool,
    speaker_epoch: *mut c_void,
    data: *const u8,
    length: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub enum Admission {
    /// Replaces the same state, evicts ordinary events when full
    Coalesce,
    /// Replaces the controller's pending message of the kind in place
    ReplaceKind,
    /// Only if there is room
    Append,
}

pub const HAPTICS_PCM: c_int = 5;
pub const SPEAKER_PCM: c_int = 8;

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

impl Message {
    fn encode(&self) -> (c_int, Vec<u8>) {
        match self {
            Message::Rumble { low, high } => (0, [low.to_ne_bytes(), high.to_ne_bytes()].concat()),
            Message::TriggerRumble { left, right } => {
                (1, [left.to_ne_bytes(), right.to_ne_bytes()].concat())
            }
            Message::RequestMotion { kind, rate } => {
                (2, [&rate.to_ne_bytes()[..], &[*kind]].concat())
            }
            Message::Led(color) => (3, color.to_vec()),
            Message::TriggerEffects { flags, left, right } => (
                4,
                [
                    &[0, 0, *flags, left.mode, right.mode][..],
                    &left.parameters,
                    &right.parameters,
                ]
                .concat(),
            ),
            Message::HapticsPcm { sequence, samples } => {
                (HAPTICS_PCM, [&sequence.to_ne_bytes()[..], samples].concat())
            }
            Message::SteamHaptic { length, report } => (6, [&[*length][..], report].concat()),
            Message::SteamSettings {
                command,
                count,
                triples,
            } => (7, [&[*command, *count][..], triples].concat()),
            Message::SpeakerPcm {
                owner,
                generation,
                sequence,
                position,
                samples,
            } => (
                SPEAKER_PCM,
                [
                    &owner.to_ne_bytes()[..],
                    &generation.to_ne_bytes(),
                    &sequence.to_ne_bytes(),
                    &position.to_ne_bytes(),
                    &u16::from(*position == 0).to_ne_bytes(),
                    samples,
                ]
                .concat(),
            ),
        }
    }
}

/// Outlives the session: a stopped queue rejects messages
pub struct Queue(*mut c_void);

unsafe impl Send for Queue {}
unsafe impl Sync for Queue {}

impl Queue {
    pub fn open(context: *mut c_void) -> Queue {
        Queue(unsafe { (host().feedback.open)(context) })
    }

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
        speaker_epoch: Option<&SpeakerEpoch>,
    ) -> bool {
        let (kind, data) = message.encode();
        let message = RawMessage {
            kind,
            controller,
            from_vigem,
            speaker_epoch: speaker_epoch.map_or(ptr::null_mut(), |epoch| epoch.0),
            data: data.as_ptr(),
            length: data.len(),
        };
        unsafe { (host().feedback.raise)(self.0, &message, admission) }
    }

    /// Drops the controller's pending messages, of one kind or of all
    pub fn discard(&self, controller: u16, kind: Option<c_int>) {
        unsafe { (host().feedback.discard)(self.0, controller, kind.unwrap_or(-1)) };
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        unsafe { (host().feedback.close)(self.0) };
    }
}

/// Invalidates speaker messages of older generations, even ones already taken from the queue
pub struct SpeakerEpoch(*mut c_void);

unsafe impl Send for SpeakerEpoch {}

impl SpeakerEpoch {
    pub fn new() -> SpeakerEpoch {
        SpeakerEpoch((host().feedback.create_speaker_epoch)())
    }

    pub fn reset(&self, generation: u32) {
        unsafe { (host().feedback.reset_speaker_epoch)(self.0, generation) };
    }
}

impl Drop for SpeakerEpoch {
    fn drop(&mut self) {
        unsafe { (host().feedback.free_speaker_epoch)(self.0) };
    }
}
