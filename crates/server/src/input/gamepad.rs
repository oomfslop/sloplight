//! What the virtual gamepad backends share

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub mod buttons {
    pub const DPAD_UP: u32 = 0x0001;
    pub const DPAD_DOWN: u32 = 0x0002;
    pub const DPAD_LEFT: u32 = 0x0004;
    pub const DPAD_RIGHT: u32 = 0x0008;
    pub const START: u32 = 0x0010;
    pub const BACK: u32 = 0x0020;
    pub const LEFT_STICK: u32 = 0x0040;
    pub const RIGHT_STICK: u32 = 0x0080;
    pub const LEFT_SHOULDER: u32 = 0x0100;
    pub const RIGHT_SHOULDER: u32 = 0x0200;
    pub const HOME: u32 = 0x0400;
    pub const A: u32 = 0x1000;
    pub const B: u32 = 0x2000;
    pub const X: u32 = 0x4000;
    pub const Y: u32 = 0x8000;
    pub const TOUCHPAD: u32 = 0x10_0000;
    pub const MISC: u32 = 0x20_0000;
}

/// Everything but the unused 0x0800 and the two highest bits
pub const SUPPORTED_BUTTONS: u32 = 0x3FFF_F7FF;

pub const TYPE_XBOX: u8 = 1;
pub const TYPE_PLAYSTATION: u8 = 2;
pub const TYPE_NINTENDO: u8 = 3;
pub const TYPE_STEAM: u8 = 4;

pub mod capabilities {
    pub const TOUCHPAD: u16 = 0x0008;
    pub const ACCELEROMETER: u16 = 0x0010;
    pub const GYROSCOPE: u16 = 0x0020;
    pub const RGB_LED: u16 = 0x0080;
    pub const DUAL_TOUCHPAD: u16 = 0x0100;
    pub const GRIP_SENSE: u16 = 0x0200;
    pub const STEAM_HAPTIC: u16 = 0x0800;
    pub const SC26_BUTTONS: u16 = 0x1000;
    pub const STEAM_SETTINGS: u16 = 0x2000;
    /// Of Steam Controllers
    pub const STEAM_ATTRIBUTES: u16 = 0x4000;
    /// Of PlayStation controllers, the same bit
    pub const SPEAKER_PCM: u16 = 0x4000;
    pub const HAPTICS_PCM: u16 = 0x8000;
}

/// A controller the client announced
pub struct Arrival {
    /// The client's number of the controller
    pub controller: u16,
    pub kind: u8,
    pub capabilities: u16,
    pub persist: bool,
    pub speaker_owner: u64,
}

pub const MOTION_ACCELEROMETER: u8 = 1;
pub const MOTION_GYROSCOPE: u8 = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MotionKind {
    Accelerometer = MOTION_ACCELEROMETER as isize,
    Gyroscope = MOTION_GYROSCOPE as isize,
}

impl MotionKind {
    pub fn parse(kind: u8) -> Option<MotionKind> {
        match kind {
            MOTION_ACCELEROMETER => Some(MotionKind::Accelerometer),
            MOTION_GYROSCOPE => Some(MotionKind::Gyroscope),
            _ => None,
        }
    }
}

pub const BATTERY_NOT_PRESENT: u8 = 1;
pub const BATTERY_DISCHARGING: u8 = 2;
pub const BATTERY_CHARGING: u8 = 3;
pub const BATTERY_NOT_CHARGING: u8 = 4;
pub const BATTERY_FULL: u8 = 5;
pub const BATTERY_PERCENTAGE_UNKNOWN: u8 = 0xFF;

pub const TOUCH_HOVER: u8 = 0;
pub const TOUCH_DOWN: u8 = 1;
pub const TOUCH_UP: u8 = 2;
pub const TOUCH_MOVE: u8 = 3;
pub const TOUCH_CANCEL: u8 = 4;
/// Differs from the client's value
pub const TOUCH_CANCEL_ALL: u8 = 5;

/// A touch from the client
pub struct Touch {
    pub touchpad: u8,
    pub event_type: u8,
    pub pointer_id: u32,
    pub x: f32,
    pub y: f32,
    pub pressure: f32,
}

/// A touch as the virtual gamepad drivers take it
pub struct PadTouch {
    pub contact: u8,
    pub event: u8,
    pub x: u16,
    pub y: u16,
    pub pressure: u16,
}

/// None for an event pads have no equivalent of
pub fn get_pad_event(event_type: u8) -> Option<u8> {
    match event_type {
        super::TOUCH_CANCEL_ALL => Some(TOUCH_CANCEL_ALL),
        TOUCH_HOVER..=TOUCH_CANCEL => Some(event_type),
        _ => None,
    }
}

pub fn normalize_touch(value: f32) -> u16 {
    (value.clamp(0.0, 1.0) * 65535.0) as u16
}

pub fn to_milli(value: f32) -> i32 {
    ((value * 1000.0) as i32).clamp(-2_147_483_000, 2_147_483_000)
}

/// The two contacts of a touchpad by the client's pointer. A moved touch stays on the contact it
/// went down on.
#[derive(Default)]
pub struct Contacts(BTreeMap<(u8, u32), u8>);

impl Contacts {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// The contact of the touch, none for a third finger or a pointer that never went down
    pub fn assign(&mut self, touch: &Touch, event: u8) -> Option<u8> {
        let free = (0..2).find(|contact| !self.0.values().any(|taken| taken == contact));
        self.assign_to(touch, event, free)
    }

    /// Two single-touch pads sent as the halves of one touchpad: a pointer keeps the half it went
    /// down on
    pub fn assign_half(&mut self, touch: &Touch, event: u8) -> Option<u8> {
        let half = u8::from(touch.x >= 0.5);
        let free =
            (touch.x.is_finite() && !self.0.values().any(|taken| *taken == half)).then_some(half);
        self.assign_to(touch, event, free)
    }

    fn assign_to(&mut self, touch: &Touch, event: u8, free: Option<u8>) -> Option<u8> {
        let key = (touch.touchpad, touch.pointer_id);
        match event {
            TOUCH_CANCEL_ALL => {
                self.0.clear();
                Some(0)
            }
            TOUCH_DOWN if !self.0.contains_key(&key) => {
                let contact = free?;
                self.0.insert(key, contact);
                Some(contact)
            }
            TOUCH_UP | TOUCH_CANCEL => self.0.remove(&key),
            _ => self.0.get(&key).copied(),
        }
    }
}

/// 5 ms of 48 kHz S16LE stereo
const PCM_BLOCK: usize = 960;
const PCM_GAP: Duration = Duration::from_millis(50);

/// Collects whole blocks, and drops what is left of one before a gap
#[derive(Default)]
pub struct Packetizer {
    samples: Vec<u8>,
    last: Option<Instant>,
}

impl Packetizer {
    pub fn push(&mut self, samples: &[u8]) -> Vec<[u8; PCM_BLOCK]> {
        if !samples.len().is_multiple_of(4) {
            *self = Packetizer::default();
            return Vec::new();
        }
        if self.has_gap() {
            self.samples.clear();
        }
        self.last = Some(Instant::now());
        self.samples.extend_from_slice(samples);
        let (blocks, rest) = self.samples.as_chunks();
        let blocks = blocks.to_vec();
        self.samples = rest.to_vec();
        blocks
    }

    pub fn has_gap(&self) -> bool {
        self.last.is_some_and(|last| last.elapsed() > PCM_GAP)
    }
}
