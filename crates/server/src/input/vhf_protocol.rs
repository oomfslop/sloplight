// Copyright (c) 2026 Chase Payne
// SPDX-License-Identifier: MIT

//! Requests and feedback of the Vibeshine virtual gamepad driver, protocol 2 with its
//! keyboard/mouse extension 1

use chrono::DateTime;

use super::feedback::TriggerEffect;
use super::gamepad::{self, MotionKind, PadTouch, capabilities};
use super::{GamepadState, SteamAttributes};

pub const VERSION: u16 = 2;
pub const KEYBOARD_MOUSE_VERSION: u16 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum Profile {
    XboxOne = 3,
    XboxSeries = 4,
    DualShock4 = 5,
    DualSense = 6,
    SwitchPro = 7,
    SteamController = 9,
}

impl Profile {
    /// Of the driver's profile mask
    pub fn bit(self) -> u32 {
        1 << (self as u16 - 1)
    }

    pub fn has_touch(self) -> bool {
        matches!(
            self,
            Profile::DualShock4 | Profile::DualSense | Profile::SteamController
        )
    }

    pub fn has_motion(self) -> bool {
        self.has_touch() || self == Profile::SwitchPro
    }

    pub fn describe(self) -> &'static str {
        match self {
            Profile::XboxSeries => "an Xbox Series controller on the XInput path",
            Profile::XboxOne => "an Xbox One controller on the XInput path",
            Profile::DualSense => "a DualSense controller",
            Profile::DualShock4 => "a DualShock 4 controller",
            Profile::SwitchPro => "a Switch Pro Controller",
            Profile::SteamController => "a Steam Controller (2026)",
        }
    }
}

/// The type alone is not enough: a Steam Deck's built-in controls arrive with it and none of
/// these capabilities
pub fn is_steam_controller(kind: u8, client_capabilities: u16) -> bool {
    kind == gamepad::TYPE_STEAM
        && client_capabilities
            & (capabilities::GRIP_SENSE | capabilities::STEAM_HAPTIC | capabilities::SC26_BUTTONS)
            != 0
}

/// The profile for the gamepad setting and the client's controller, none for the driver's
/// automatic choice
pub fn select_profile(
    setting: &str,
    kind: u8,
    client_capabilities: u16,
    motion_as_ds4: bool,
    touchpad_as_ds4: bool,
) -> Option<Profile> {
    match setting {
        "vhf_ds5" => return Some(Profile::DualSense),
        "vhf_ds4" => return Some(Profile::DualShock4),
        "vhf_xbox" => return Some(Profile::XboxSeries),
        "vhf_xbox_one" => return Some(Profile::XboxOne),
        "vhf_switch" => return Some(Profile::SwitchPro),
        _ => {}
    }
    let has = |capability| client_capabilities & capability != 0;
    match kind {
        _ if is_steam_controller(kind, client_capabilities) => Some(Profile::SteamController),
        gamepad::TYPE_PLAYSTATION => Some(Profile::DualSense),
        gamepad::TYPE_XBOX => None,
        gamepad::TYPE_NINTENDO => Some(Profile::SwitchPro),
        _ => ((motion_as_ds4 && has(capabilities::ACCELEROMETER | capabilities::GYROSCOPE))
            || (touchpad_as_ds4 && has(capabilities::TOUCHPAD)))
        .then_some(Profile::DualSense),
    }
}

/// A request with its size and version header
pub fn encode_request(version: u16, fields: &[&[u8]]) -> Vec<u8> {
    let size = 8 + fields.iter().map(|field| field.len()).sum::<usize>();
    let mut request = Vec::with_capacity(size);
    request.extend_from_slice(&(size as u32).to_le_bytes());
    request.extend_from_slice(&version.to_le_bytes());
    request.extend_from_slice(&[0; 2]);
    for field in fields {
        request.extend_from_slice(field);
    }
    request
}

pub fn has_valid_header(response: &[u8], version: u16) -> bool {
    response[..4] == (response.len() as u32).to_le_bytes()
        && response[4..6] == version.to_le_bytes()
        && response[6..8] == [0; 2]
}

/// Axes are positive-up, each profile converts to its own device's convention
pub fn encode_input(
    id: u32,
    state: &GamepadState,
    profile: Profile,
    client_capabilities: u16,
) -> Vec<u8> {
    let mut buttons = state.buttons & gamepad::SUPPORTED_BUTTONS;
    // Says that the client reports clicks and capacitive touch itself
    if profile == Profile::SteamController && client_capabilities & capabilities::SC26_BUTTONS != 0
    {
        buttons |= 0x4000_0000;
    }
    encode_request(
        VERSION,
        &[
            &id.to_le_bytes(),
            &buttons.to_le_bytes(),
            &state.left_stick_x.to_le_bytes(),
            &state.left_stick_y.to_le_bytes(),
            &state.right_stick_x.to_le_bytes(),
            &state.right_stick_y.to_le_bytes(),
            &[state.left_trigger, state.right_trigger, 0, 0],
        ],
    )
}

pub fn encode_touch(id: u32, touch: &PadTouch) -> Vec<u8> {
    encode_request(
        VERSION,
        &[
            &id.to_le_bytes(),
            &[touch.contact, touch.event],
            &touch.x.to_le_bytes(),
            &touch.y.to_le_bytes(),
            &touch.pressure.to_le_bytes(),
            &[0; 2],
        ],
    )
}

pub fn encode_motion(id: u32, kind: MotionKind, milli: [i32; 3]) -> Vec<u8> {
    let [x, y, z] = milli.map(i32::to_le_bytes);
    encode_request(
        VERSION,
        &[&id.to_le_bytes(), &[kind as u8, 0, 0, 0], &x, &y, &z],
    )
}

pub fn encode_battery(id: u32, state: u8, percentage: u8) -> Vec<u8> {
    let state = match state {
        gamepad::BATTERY_NOT_PRESENT | gamepad::BATTERY_DISCHARGING | gamepad::BATTERY_CHARGING => {
            state
        }
        gamepad::BATTERY_FULL => 4,
        gamepad::BATTERY_NOT_CHARGING => 5,
        _ => 0,
    };
    encode_request(VERSION, &[&id.to_le_bytes(), &[percentage, state, 0, 0]])
}

const ATTRIBUTE_FIRMWARE: u8 = 0x01;
const ATTRIBUTE_BOOTLOADER: u8 = 0x02;
const ATTRIBUTE_BOARD_REVISION: u8 = 0x04;
const ATTRIBUTE_CAPABILITIES: u8 = 0x08;
const ATTRIBUTE_RADIO_FIRMWARE: u8 = 0x10;
const ATTRIBUTE_DONGLE_FIRMWARE: u8 = 0x20;
const ATTRIBUTE_BUILD_ID: u8 = 0x40;
const ATTRIBUTE_SERIALS: u8 = 0x80;

/// The virtual device is a wired unit and has no radio or dongle
pub fn encode_attributes(id: u32, attributes: &SteamAttributes) -> Vec<u8> {
    let flags = attributes.valid_mask & !(ATTRIBUTE_RADIO_FIRMWARE | ATTRIBUTE_DONGLE_FIRMWARE);
    let number = |flag, value: u32| if flags & flag != 0 { value } else { 0 }.to_le_bytes();
    let text = |flag, value| if flags & flag != 0 { value } else { [0; 16] };
    encode_request(
        VERSION,
        &[
            &id.to_le_bytes(),
            &u32::from(flags).to_le_bytes(),
            &number(ATTRIBUTE_FIRMWARE, attributes.firmware_build_time),
            &number(ATTRIBUTE_BOOTLOADER, attributes.bootloader_build_time),
            &number(ATTRIBUTE_BOARD_REVISION, attributes.board_revision),
            &number(ATTRIBUTE_CAPABILITIES, attributes.capabilities),
            &text(ATTRIBUTE_BUILD_ID, attributes.build_id),
            &text(ATTRIBUTE_SERIALS, attributes.unit_serial),
            &text(ATTRIBUTE_SERIALS, attributes.board_serial),
        ],
    )
}

pub fn describe_attributes(attributes: &SteamAttributes) -> String {
    let has = |flag| attributes.valid_mask & flag != 0;
    let build_time = |flag, seconds: u32| {
        DateTime::from_timestamp(seconds.into(), 0)
            .filter(|_| has(flag))
            .map_or("unknown".to_owned(), |time| {
                format!("{} (0x{seconds:08x})", time.format("%Y-%m-%d %H:%M:%S UTC"))
            })
    };
    let text = |flag, value: &[u8; 16]| {
        let value = String::from_utf8_lossy(value);
        let value = value.trim_end_matches('\0');
        if has(flag) && !value.is_empty() {
            value.to_owned()
        } else {
            "unknown".to_owned()
        }
    };
    let board_revision = if has(ATTRIBUTE_BOARD_REVISION) {
        attributes.board_revision.to_string()
    } else {
        "unknown".to_owned()
    };
    let transport = match attributes.transport {
        0 => "usb".to_owned(),
        1 => "ble".to_owned(),
        2 => "puck".to_owned(),
        other => format!("transport {other}"),
    };
    let mut description = format!(
        "real controller firmware build {}, bootloader {}, board rev {board_revision}, build id {}, serial {}, via {transport}",
        build_time(ATTRIBUTE_FIRMWARE, attributes.firmware_build_time),
        build_time(ATTRIBUTE_BOOTLOADER, attributes.bootloader_build_time),
        text(ATTRIBUTE_BUILD_ID, &attributes.build_id),
        text(ATTRIBUTE_SERIALS, &attributes.unit_serial),
    );
    for (flag, name, seconds) in [
        (
            ATTRIBUTE_RADIO_FIRMWARE,
            "radio",
            attributes.radio_firmware_build_time,
        ),
        (
            ATTRIBUTE_DONGLE_FIRMWARE,
            "dongle",
            attributes.dongle_firmware_build_time,
        ),
    ] {
        if has(flag) {
            description += &format!(", {name} firmware build {}", build_time(flag, seconds));
        }
    }
    description
}

/// A feedback event as the driver returns it
pub struct Event {
    pub kind: u16,
    pub size: u16,
    payload: [u8; 32],
}

/// What a game set on the controller. A force-feedback effect says nothing about a light, and
/// forwarding a colour would switch off the LED on the client's controller.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Effects {
    pub low: u16,
    pub high: u16,
    pub color: Option<[u8; 3]>,
    pub triggers: Option<[u16; 2]>,
    pub trigger_effects: Option<[TriggerEffect; 2]>,
}

#[derive(Debug, PartialEq)]
pub enum Feedback {
    Effects(Effects),
    /// A haptic output report as the host wrote it, its ID first
    SteamHaptic {
        length: u8,
        report: [u8; 12],
    },
    /// A settings write, of (ID, low, high) triples
    SteamSettings {
        command: u8,
        count: u8,
        triples: [u8; 27],
    },
}

impl Event {
    /// None unless it is a whole event of the controller
    pub fn parse(event: &[u8; 48], id: u32) -> Option<Event> {
        let word = |at: usize| u16::from_le_bytes([event[at], event[at + 1]]);
        let (kind, size) = (word(12), word(14));
        let expected = match kind {
            0 => 0,
            1 | 3 | 4 => 8,
            2 | 6 => 16,
            5 | 7 => 32,
            _ => return None,
        };
        let mut payload = [0; 32];
        payload.copy_from_slice(&event[16..]);
        (has_valid_header(event, VERSION) && event[8..12] == id.to_le_bytes() && size == expected)
            .then_some(Event {
                kind,
                size,
                payload,
            })
    }

    pub fn decode(&self) -> Option<Feedback> {
        let p = &self.payload;
        let word = |at: usize| u16::from_le_bytes([p[at], p[at + 1]]);
        let mut effects = Effects {
            low: word(0),
            high: word(2),
            ..Effects::default()
        };
        match self.kind {
            // Rumble with a light
            1 => effects.color = Some([p[4], p[5], p[6]]),
            // Rumble alone
            3 => {}
            // The four Xbox motors
            4 => effects.triggers = Some([word(4), word(6)]),
            // A PlayStation output report
            5 => {
                effects.color = (p[7] & 0x01 != 0).then_some([p[4], p[5], p[6]]);
                let get_effect = |at: usize| {
                    let mut parameters = [0; 10];
                    parameters.copy_from_slice(&p[at + 1..at + 11]);
                    TriggerEffect {
                        mode: p[at],
                        parameters,
                    }
                };
                effects.trigger_effects =
                    (p[7] & 0x02 != 0).then(|| [get_effect(10), get_effect(21)]);
            }
            6 => {
                let mut report = [0; 12];
                report.copy_from_slice(&p[4..16]);
                return (2..=12).contains(&p[0]).then_some(Feedback::SteamHaptic {
                    length: p[0],
                    report,
                });
            }
            7 => {
                let (command, count) = (p[0], p[1]);
                let mut triples = [0; 27];
                triples.copy_from_slice(&p[5..]);
                // SET_SETTINGS_VALUES and LOAD_DEFAULT_SETTINGS
                return matches!((command, count), (0x87, 1..=9) | (0x8E, 0)).then_some(
                    Feedback::SteamSettings {
                        command,
                        count,
                        triples,
                    },
                );
            }
            _ => return None,
        }
        Some(Feedback::Effects(effects))
    }
}

/// The rumble that stands in for a Steam Controller haptic report on a client without its pads,
/// per side (left, right): the magnitude, and the milliseconds until it falls silent, 0 for until
/// the side's next report
pub fn synthesize_rumble(length: u8, report: &[u8; 12]) -> [Option<(u16, u32)>; 2] {
    let word = |at: usize| u16::from_le_bytes([report[at], report[at + 1]]);
    // Captured from Steam driving the real unit: 0x81 numbers the right pad 0 and the left 1,
    // 0x82 the other way around, and 2 is both
    let fill = |rumble| match (report[0], report[1]) {
        (_, 2) => [Some(rumble); 2],
        (0x81, 1) | (0x82, 0) => [Some(rumble), None],
        (0x81, 0) | (0x82, 1) => [None, Some(rumble)],
        _ => [None; 2],
    };
    match report[0] {
        // Rumble: type u8, intensity u16, left {speed u16, gain s8}, right {speed u16, gain s8}.
        // Steam re-sends it at least every 50 ms while it rumbles, and the real unit stops
        // without that.
        0x80 if length >= 10 => [Some((word(4), 200)), Some((word(7), 200))],
        // Pulse: side u8, on_us u16, off_us u16, repeat u16. Steam's stop repeats 0 times.
        0x81 if length >= 8 => {
            let (on, off, repeat) = (word(2), word(4), word(6));
            if on == 0 || repeat == 0 {
                return fill((0, 0));
            }
            let period = u64::from(on) + u64::from(off);
            let magnitude = (u64::from(on) * 65535 / period) as u16;
            // Motors need about 50 ms to spin up
            let hold = (u64::from(repeat) * period)
                .div_ceil(1000)
                .clamp(50, 10_000);
            fill((magnitude, hold as u32))
        }
        // Command: side u8, command u8 (0 off, 1 tick, 2 click, 3 tone, 4 rumble, 5 noise,
        // 6 script, 7 sweep), gain_db s8. Steam re-sends a click every 100 ms for as long as it
        // wants the pad to buzz and never sends an off.
        0x82 if length >= 4 => {
            let magnitude = match (report[2], report[3] as i8) {
                (0, _) => 0,
                (_, 0..) => 65535,
                (_, gain) => (65535.0 * 10f64.powf(f64::from(gain) / 20.0)).round() as u16,
            };
            fill((magnitude, if matches!(report[2], 1 | 2) { 150 } else { 0 }))
        }
        _ => [None; 2],
    }
}
