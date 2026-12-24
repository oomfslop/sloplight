// Copyright (c) 2026 Chase Payne
// SPDX-License-Identifier: MIT

//! Reports of a USB DualSense

use super::GamepadState;
use super::feedback::TriggerEffect;
use super::gamepad::{self, MotionKind, PadTouch, buttons};

#[rustfmt::skip]
pub const REPORT_DESCRIPTOR: [u8; 272] = [
    0x05, 0x01, 0x09, 0x05, 0xa1, 0x01, 0x85, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x32, 0x09, 0x35,
    0x09, 0x33, 0x09, 0x34, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x06, 0x81, 0x02, 0x06,
    0x00, 0xff, 0x09, 0x20, 0x95, 0x01, 0x81, 0x02, 0x05, 0x01, 0x09, 0x39, 0x15, 0x00, 0x25, 0x07,
    0x35, 0x00, 0x46, 0x3b, 0x01, 0x65, 0x14, 0x75, 0x04, 0x95, 0x01, 0x81, 0x42, 0x65, 0x00, 0x05,
    0x09, 0x19, 0x01, 0x29, 0x0f, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x0f, 0x81, 0x02, 0x06,
    0x00, 0xff, 0x09, 0x21, 0x75, 0x01, 0x95, 0x0d, 0x81, 0x02, 0x09, 0x22, 0x15, 0x00, 0x26, 0xff,
    0x00, 0x75, 0x08, 0x95, 0x34, 0x81, 0x02, 0x85, 0x02, 0x09, 0x23, 0x95, 0x2f, 0x91, 0x02, 0x85,
    0x05, 0x09, 0x33, 0x95, 0x28, 0xb1, 0x02, 0x85, 0x08, 0x09, 0x34, 0x95, 0x2f, 0xb1, 0x02, 0x85,
    0x09, 0x09, 0x24, 0x95, 0x13, 0xb1, 0x02, 0x85, 0x0a, 0x09, 0x25, 0x95, 0x1a, 0xb1, 0x02, 0x85,
    0x20, 0x09, 0x26, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0x21, 0x09, 0x27, 0x95, 0x04, 0xb1, 0x02, 0x85,
    0x22, 0x09, 0x40, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0x80, 0x09, 0x28, 0x95, 0x3f, 0xb1, 0x02, 0x85,
    0x81, 0x09, 0x29, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0x82, 0x09, 0x2a, 0x95, 0x09, 0xb1, 0x02, 0x85,
    0x83, 0x09, 0x2b, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0x84, 0x09, 0x2c, 0x95, 0x3f, 0xb1, 0x02, 0x85,
    0x85, 0x09, 0x2d, 0x95, 0x02, 0xb1, 0x02, 0x85, 0xa0, 0x09, 0x2e, 0x95, 0x01, 0xb1, 0x02, 0x85,
    0xe0, 0x09, 0x2f, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xf0, 0x09, 0x30, 0x95, 0x3f, 0xb1, 0x02, 0x85,
    0xf1, 0x09, 0x31, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xf2, 0x09, 0x32, 0x95, 0x0f, 0xb1, 0x02, 0x85,
    0xf4, 0x09, 0x35, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xf5, 0x09, 0x36, 0x95, 0x03, 0xb1, 0x02, 0xc0,
];

/// Zero biases; +/-8192 raw gyro counts at +/-512 degrees/s yields 16 counts/(degree/s),
/// acceleration is 8192 counts/g
const CALIBRATION: [u8; 41] = [
    5, 0, 0, 0, 0, 0, 0, 0, 0x20, 0, 0xe0, 0, 0x20, 0, 0xe0, 0, 0x20, 0, 0xe0, 0, 2, 0, 2, 0, 0x20,
    0, 0xe0, 0, 0x20, 0, 0xe0, 0, 0x20, 0, 0xe0, 0, 0, 0, 0, 0, 0,
];

/// The build date, FwType, SwSeries, HardwareInfo, FirmwareVersion (LE32 at 28) and UpdateVersion
/// (LE16 at 44). Native hosts select calibration usage 33 when FirmwareVersion is at least
/// 0x0001003e, take a zeroed date as uninitialized, and libScePad and Steam request a firmware
/// update when UpdateVersion is below 0x0390 and 0x0630.
const FIRMWARE: [u8; 64] = *b"\x20Jun 19 202314:47:34\
    \x03\x00\x44\x00\x08\x02\x00\x01\x3e\x00\x00\x01\
    \xC1\xC8\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\
    \x30\x06\x00\x00\x14\x00\x00\x00\x0B\x00\x01\x00\x06\x00\x00\x00\x00\x00\x00\x00";

/// The address is the client's MAC, least significant octet first
pub fn get_feature(id: u8, address: &[u8; 6]) -> Option<Vec<u8>> {
    match id {
        0x05 => Some(CALIBRATION.to_vec()),
        0x09 => {
            let mut pairing = vec![0; 20];
            pairing[0] = 0x09;
            pairing[1..7].copy_from_slice(address);
            // Real hardware always returns these
            pairing[7..10].copy_from_slice(&[0x08, 0x25, 0x00]);
            Some(pairing)
        }
        0x20 => Some(FIRMWARE.to_vec()),
        0x85 => Some(vec![0x85, 0, 0]),
        _ => None,
    }
}

#[derive(Clone, Copy, Default)]
struct Contact {
    active: bool,
    tracking_id: u8,
    x: u16,
    y: u16,
}

/// What the input report carries besides the buttons and axes
pub struct Sensors {
    sequence: u8,
    timestamp: u32,
    battery_level: u8,
    cable_connected: bool,
    battery_full: bool,
    gyro: [i16; 3],
    accel: [i16; 3],
    next_tracking_id: u8,
    contacts: [Contact; 2],
}

impl Default for Sensors {
    fn default() -> Self {
        Sensors {
            sequence: 0,
            timestamp: 0,
            battery_level: 5,
            cable_connected: false,
            battery_full: false,
            gyro: [0; 3],
            accel: [0, 8192, 0],
            next_tracking_id: 1,
            contacts: [Contact::default(); 2],
        }
    }
}

impl Sensors {
    pub fn encode_input(&mut self, state: &GamepadState) -> [u8; 64] {
        let pressed = state.buttons & gamepad::SUPPORTED_BUTTONS;
        let to_stick = |value: i16| ((i32::from(value) + 32768) >> 8) as u8;
        // The device's vertical axes are positive-down. Negating around 32768 keeps a centred
        // stick on exactly 128, which games treat as the rest position.
        let to_inverted_stick = |value: i16| ((32768 - i32::from(value)) >> 8).min(255) as u8;
        let collect = |bits: &[(u32, u8)]| {
            bits.iter()
                .filter(|(button, _)| pressed & button != 0)
                .fold(0, |byte, (_, bit)| byte | bit)
        };

        let mut report = [0; 64];
        report[0] = 1;
        report[1] = to_stick(state.left_stick_x);
        report[2] = to_inverted_stick(state.left_stick_y);
        report[3] = to_stick(state.right_stick_x);
        report[4] = to_inverted_stick(state.right_stick_y);
        report[5] = state.left_trigger;
        report[6] = state.right_trigger;
        self.sequence = self.sequence.wrapping_add(1);
        report[7] = self.sequence;
        report[8] = encode_hat(pressed)
            | collect(&[
                (buttons::X, 0x10),
                (buttons::A, 0x20),
                (buttons::B, 0x40),
                (buttons::Y, 0x80),
            ]);
        report[9] = collect(&[
            (buttons::LEFT_SHOULDER, 0x01),
            (buttons::RIGHT_SHOULDER, 0x02),
            (buttons::BACK, 0x10),
            (buttons::START, 0x20),
            (buttons::LEFT_STICK, 0x40),
            (buttons::RIGHT_STICK, 0x80),
        ]) | u8::from(state.left_trigger > 0) << 2
            | u8::from(state.right_trigger > 0) << 3;
        report[10] = collect(&[
            (buttons::HOME, 0x01),
            (buttons::TOUCHPAD, 0x02),
            (buttons::MISC, 0x04),
        ]);
        for (i, value) in self.gyro.iter().chain(&self.accel).enumerate() {
            report[16 + i * 2..18 + i * 2].copy_from_slice(&value.to_le_bytes());
        }
        // The sensor clock runs at 0.33 us ticks
        self.timestamp = self.timestamp.wrapping_add(1333);
        report[28..32].copy_from_slice(&self.timestamp.to_le_bytes());
        for (contact, point) in self.contacts.iter().zip(report[33..41].chunks_exact_mut(4)) {
            let scale = |value: u16, size: u32| (u32::from(value) * (size - 1) / 65535) as u16;
            let (x, y) = (scale(contact.x, 1920), scale(contact.y, 1080));
            point.copy_from_slice(&[
                if contact.active { 0 } else { 0x80 } | contact.tracking_id & 0x7F,
                x as u8,
                (x >> 8) as u8 & 0x0F | (y << 4) as u8,
                (y >> 4) as u8,
            ]);
        }
        report[53] = if self.battery_full {
            0x2A
        } else {
            self.battery_level & 0x0F | u8::from(self.cable_connected) << 4
        };
        report
    }

    pub fn touch(&mut self, touch: &PadTouch) -> bool {
        if touch.event == gamepad::TOUCH_CANCEL_ALL {
            self.contacts.iter_mut().for_each(|c| c.active = false);
            return true;
        }
        let index = usize::from(touch.contact);
        let Some(&other) = self.contacts.get(index ^ 1) else {
            return false;
        };
        let contact = &mut self.contacts[index];
        match touch.event {
            gamepad::TOUCH_DOWN => {
                if !contact.active {
                    // The other finger can remain held while this one wraps the 7-bit counter
                    loop {
                        contact.tracking_id = self.next_tracking_id;
                        self.next_tracking_id = ((self.next_tracking_id + 1) & 0x7F).max(1);
                        if !other.active || contact.tracking_id != other.tracking_id {
                            break;
                        }
                    }
                }
                contact.active = true;
            }
            gamepad::TOUCH_MOVE | gamepad::TOUCH_HOVER if contact.active => {}
            gamepad::TOUCH_UP | gamepad::TOUCH_CANCEL => {
                contact.active = false;
                return true;
            }
            _ => return false,
        }
        (contact.x, contact.y) = (touch.x, touch.y);
        true
    }

    /// The motion in m/s^2 or degrees/s, times 1000
    pub fn set_motion(&mut self, kind: MotionKind, milli: [i32; 3]) {
        let (values, counts, unit) = match kind {
            MotionKind::Accelerometer => (&mut self.accel, 8192, 9807),
            MotionKind::Gyroscope => (&mut self.gyro, 16, 1000),
        };
        *values = milli.map(|milli| {
            (i64::from(milli) * counts / unit).clamp(i16::MIN.into(), i16::MAX.into()) as i16
        });
    }

    pub fn set_battery(&mut self, state: u8, percentage: u8) {
        self.cable_connected = matches!(
            state,
            gamepad::BATTERY_CHARGING | gamepad::BATTERY_FULL | gamepad::BATTERY_NOT_CHARGING
        );
        self.battery_full = state == gamepad::BATTERY_FULL;
        // Hosts decode a level as n*10+5 %, 10 is a full pack
        if percentage <= 100 {
            self.battery_level = percentage / 10;
        }
    }
}

fn encode_hat(pressed: u32) -> u8 {
    let [up, down, left, right] = [
        buttons::DPAD_UP,
        buttons::DPAD_DOWN,
        buttons::DPAD_LEFT,
        buttons::DPAD_RIGHT,
    ]
    .map(|button| pressed & button != 0);
    match (up, down, left, right) {
        (true, true, ..) | (_, _, true, true) => 8,
        (true, _, _, true) => 1,
        (true, _, true, _) => 7,
        (true, ..) => 0,
        (_, true, _, true) => 3,
        (_, true, true, _) => 5,
        (_, true, ..) => 4,
        (_, _, _, true) => 2,
        (_, _, true, _) => 6,
        _ => 8,
    }
}

const FLAG0_VIBRATION: u8 = 0x01;
pub const RIGHT_TRIGGER_EFFECT: u8 = 0x04;
pub const LEFT_TRIGGER_EFFECT: u8 = 0x08;
const FLAG1_LIGHTBAR: u8 = 0x04;
const FLAG2_VIBRATION: u8 = 0x04;

/// The effects the host last set
#[derive(Default)]
pub struct Output {
    pub low: u16,
    pub high: u16,
    pub color: Option<[u8; 3]>,
    pub left: Option<TriggerEffect>,
    pub right: Option<TriggerEffect>,
    has_rumble: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct Change {
    pub rumble: bool,
    /// Whether the report sets the rumble, changed or not
    pub sets_rumble: bool,
    pub color: bool,
    /// Only explicitly enabled trigger programs, `*_TRIGGER_EFFECT`
    pub triggers: u8,
}

impl Output {
    pub fn apply(&mut self, report: &[u8]) -> Option<Change> {
        if report.len() < 48 || report[0] != 2 {
            return None;
        }
        let (flag0, flag1, flag2) = (report[1], report[2], report[39]);
        let (motor_right, motor_left) = (report[3], report[4]);
        let mut change = Change::default();

        // Newer host drivers use vibration-v2 in flag2 instead of flag0's legacy enable bit
        let rumble_valid = flag0 & FLAG0_VIBRATION != 0 || flag2 & FLAG2_VIBRATION != 0;
        // SDL disables emulated rumble with an unflagged zero-motor report. Reports carrying
        // other validity flags can be partial updates, whose unused motor bytes are no stop.
        let rumble_disabled = [flag0, flag1, flag2, motor_left, motor_right] == [0; 5];
        change.sets_rumble = rumble_valid || rumble_disabled;
        if rumble_valid || rumble_disabled && (self.low, self.high) != (0, 0) {
            let rumble = (u16::from(motor_left) << 8, u16::from(motor_right) << 8);
            change.rumble = !self.has_rumble || rumble != (self.low, self.high);
            (self.low, self.high) = rumble;
            self.has_rumble = true;
        }
        if flag1 & FLAG1_LIGHTBAR != 0 {
            let color = Some([report[45], report[46], report[47]]);
            change.color = color != self.color;
            self.color = color;
        }
        for (flag, offset, effect) in [
            (RIGHT_TRIGGER_EFFECT, 11, &mut self.right),
            (LEFT_TRIGGER_EFFECT, 22, &mut self.left),
        ] {
            if flag0 & flag != 0 {
                let mut parameters = [0; 10];
                parameters.copy_from_slice(&report[offset + 1..offset + 11]);
                let program = Some(TriggerEffect {
                    mode: report[offset],
                    parameters,
                });
                if program != *effect {
                    change.triggers |= flag;
                }
                *effect = program;
            }
        }
        Some(change)
    }
}
