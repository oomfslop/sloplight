//! Input packets of the control stream: decoded on the control thread, then mapped and
//! injected through the platform on the server's task pool thread. That one thread also runs
//! the platform backends' own input timers, which rely on being serialized with this.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, PI};
use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::Duration;
use std::{mem, ptr, thread};

use log::{debug, error, trace, warn};
use serde::Deserialize;
use serde_json::Value;

use crate::http::RawStr;

#[cfg(windows)]
mod device;
#[cfg(any(windows, target_os = "linux"))]
mod dualsense;
#[cfg(any(windows, target_os = "linux"))]
#[cfg_attr(target_os = "linux", allow(dead_code))]
mod feedback;
#[cfg(any(windows, target_os = "linux"))]
#[cfg_attr(target_os = "linux", allow(dead_code))]
mod gamepad;
#[cfg(any(windows, target_os = "linux"))]
mod injector;
#[cfg(windows)]
mod keys;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod playstation;
#[cfg(windows)]
mod pointer;
#[cfg(target_os = "linux")]
mod touch;
#[cfg(target_os = "linux")]
mod uinput;
#[cfg(windows)]
pub mod usbip;
#[cfg(windows)]
mod usbip_session;
#[cfg(windows)]
mod usbip_transport;
#[cfg(windows)]
mod vhf;
#[cfg(windows)]
mod vhf_client;
#[cfg(windows)]
mod vhf_protocol;
#[cfg(windows)]
mod vigem;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use windows::has_gamepad_driver;

const KEY_DOWN: u32 = 0x03;
const KEY_UP: u32 = 0x04;
const MOUSE_MOVE_ABS: u32 = 0x05;
const MOUSE_MOVE_REL: u32 = 0x07;
const MOUSE_BUTTON_DOWN: u32 = 0x08;
const MOUSE_BUTTON_UP: u32 = 0x09;
const SCROLL: u32 = 0x0A;
const MULTI_CONTROLLER: u32 = 0x0C;
const ENABLE_HAPTICS: u32 = 0x0D;
const UTF8_TEXT: u32 = 0x17;
const HSCROLL: u32 = 0x5500_0001;
const TOUCH: u32 = 0x5500_0002;
const PEN: u32 = 0x5500_0003;
const CONTROLLER_ARRIVAL: u32 = 0x5500_0004;
const CONTROLLER_TOUCH: u32 = 0x5500_0005;
const CONTROLLER_MOTION: u32 = 0x5500_0006;
const CONTROLLER_BATTERY: u32 = 0x5500_0007;
const STEAM_ATTRIBUTES: u32 = 0x5500_0008;
const SPEAKER_BINDING: u32 = 0x5500_0009;
const TRACKPAD: u32 = 0x5600_0001;

const TOUCH_HOVER: u8 = 0x00;
const TOUCH_DOWN: u8 = 0x01;
const TOUCH_UP: u8 = 0x02;
const TOUCH_MOVE: u8 = 0x03;
const TOUCH_CANCEL: u8 = 0x04;
const TOUCH_CANCEL_ALL: u8 = 0x07;
const ROTATION_UNKNOWN: u16 = 0xFFFF;

const BUTTON_LEFT: usize = 1;
const BUTTON_RIGHT: usize = 3;
const MOUSE_BUTTONS: usize = 6;

const GAMEPADS: usize = 16;
const GAMEPAD_BACK: u32 = 0x0020;
const GAMEPAD_HOME: u32 = 0x0400;
const CONTROLLER_TYPE_STEAM: u8 = 0x04;
const CAPABILITY_STEAM_ATTRIBUTES: u16 = 0x4000;

const MODIFIER_SHIFT: u8 = 0x01;
const MODIFIER_CTRL: u8 = 0x02;
const MODIFIER_ALT: u8 = 0x04;
const SHORTCUT: u8 = MODIFIER_SHIFT | MODIFIER_CTRL | MODIFIER_ALT;
/// The modifier bit and its generic, left and right virtual keys
const MODIFIERS: [(u8, u16, u16, u16); 3] = [
    (MODIFIER_SHIFT, 0x10, 0xA0, 0xA1),
    (MODIFIER_CTRL, 0x11, 0xA2, 0xA3),
    (MODIFIER_ALT, 0x12, 0xA4, 0xA5),
];
/// This key down repeats a held key
const KEY_FLAG_REPEAT: u8 = 0x02;
/// The client sends this key's repeats itself
const KEY_FLAG_CLIENT_REPEATS: u8 = 0x04;

#[repr(C)]
pub struct Platform {
    run: unsafe extern "C" fn(
        task: unsafe extern "C" fn(*mut c_void),
        context: *mut c_void,
        delay_us: i64,
    ),
    move_mouse: unsafe extern "C" fn(delta_x: c_int, delta_y: c_int),
    move_mouse_to: unsafe extern "C" fn(viewport: *const Viewport, x: f32, y: f32),
    press_mouse: unsafe extern "C" fn(button: c_int, release: bool),
    scroll: unsafe extern "C" fn(distance: c_int, horizontal: bool),
    requires_scroll_ticks: unsafe extern "C" fn() -> bool,
    press_key: unsafe extern "C" fn(key: u16, release: bool, flags: u8),
    repeats_key_natively: unsafe extern "C" fn(key: u16) -> bool,
    type_text: unsafe extern "C" fn(text: *const u8, length: usize),
    switch_display: unsafe extern "C" fn(index: c_int),
    toggle_cursor: unsafe extern "C" fn(),
    create_gamepad: unsafe extern "C" fn(
        context: *mut c_void,
        id: c_int,
        controller: u8,
        kind: u8,
        capabilities: u16,
        supported_buttons: u32,
        persist: bool,
        speaker_owner: u64,
    ) -> bool,
    update_gamepad: unsafe extern "C" fn(id: c_int, state: *const GamepadState),
    remove_gamepad: unsafe extern "C" fn(id: c_int),
    touch_gamepad: unsafe extern "C" fn(
        id: c_int,
        controller: u8,
        event_type: u8,
        pointer_id: u32,
        x: f32,
        y: f32,
        pressure: f32,
        touchpad: u8,
    ),
    move_gamepad:
        unsafe extern "C" fn(id: c_int, controller: u8, motion_type: u8, x: f32, y: f32, z: f32),
    report_gamepad_battery:
        unsafe extern "C" fn(id: c_int, controller: u8, state: u8, percentage: u8),
    set_gamepad_attributes: unsafe extern "C" fn(attributes: *const SteamAttributes),
    touch: unsafe extern "C" fn(
        context: *mut c_void,
        pen: bool,
        viewport: *const Viewport,
        contact: *const Contact,
    ),
    trackpad: unsafe extern "C" fn(context: *mut c_void, trackpad: *const Trackpad),
    view_geometry:
        unsafe extern "C" fn(context: *mut c_void, generation: *mut u64) -> *const Geometry,
    free_context: unsafe extern "C" fn(context: *mut c_void),
}

#[repr(C)]
pub struct Viewport {
    offset_x: c_int,
    offset_y: c_int,
    width: c_int,
    height: c_int,
    output_name: RawStr,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct GamepadState {
    buttons: u32,
    left_trigger: u8,
    right_trigger: u8,
    left_stick_x: i16,
    left_stick_y: i16,
    right_stick_x: i16,
    right_stick_y: i16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Contact {
    event_type: u8,
    tool_type: u8,
    pen_buttons: u8,
    tilt: u8,
    rotation: u16,
    pointer_id: u32,
    x: f32,
    y: f32,
    pressure: f32,
    contact_area_major: f32,
    contact_area_minor: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct TrackpadContact {
    id: u32,
    x: f32,
    y: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Trackpad {
    count: u8,
    contacts: [TrackpadContact; 5],
    width: f32,
    height: f32,
    timestamp: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SteamAttributes {
    id: c_int,
    controller: u8,
    transport: u8,
    valid_mask: u8,
    firmware_build_time: u32,
    bootloader_build_time: u32,
    board_revision: u32,
    capabilities: u32,
    radio_firmware_build_time: u32,
    dongle_firmware_build_time: u32,
    build_id: [u8; 16],
    unit_serial: [u8; 16],
    board_serial: [u8; 16],
}

#[repr(C)]
pub struct Geometry {
    offset_x: c_int,
    offset_y: c_int,
    width: c_int,
    height: c_int,
    env_width: c_int,
    env_height: c_int,
    env_logical_width: c_int,
    env_logical_height: c_int,
    client_offset_x: f32,
    client_offset_y: f32,
    scalar_inv: f32,
    scalar_tpcoords: f32,
    capture_generation: u64,
    geometry_sequence: u64,
    valid: bool,
    /// Valid during the call only
    output_name: RawStr,
}

impl Geometry {
    fn is_valid(&self) -> bool {
        self.valid
            && self.width != 0
            && self.height != 0
            && self.env_width != 0
            && self.env_height != 0
    }
}

static PLATFORM: OnceLock<Platform> = OnceLock::new();

fn platform() -> &'static Platform {
    PLATFORM.get().expect("rust_input_init was not called")
}

pub fn init(platform: Platform) {
    let _ = PLATFORM.set(platform);
}

#[derive(Deserialize)]
struct Settings {
    keybindings: Vec<(i32, i32)>,
    back_button_timeout: i32,
    key_repeat_delay: i32,
    key_repeat_period: f64,
    mouse: bool,
    keyboard: bool,
    controller: bool,
    high_resolution_scrolling: bool,
}

static SETTINGS: RwLock<Settings> = RwLock::new(Settings {
    keybindings: Vec::new(),
    back_button_timeout: -1,
    key_repeat_delay: 0,
    key_repeat_period: 0.0,
    mouse: false,
    keyboard: false,
    controller: false,
    high_resolution_scrolling: false,
});

pub fn configure(settings: &Value) {
    match Settings::deserialize(settings) {
        Ok(settings) => *SETTINGS.write().unwrap() = settings,
        Err(e) => error!("input settings: {e}"),
    }
}

/// Runs the task on the task pool thread
fn schedule(delay: Duration, task: impl FnOnce() + Send + 'static) {
    unsafe extern "C" fn run(task: *mut c_void) {
        let task = unsafe { Box::from_raw(task.cast::<Box<dyn FnOnce() + Send>>()) };
        task();
    }
    let task: Box<Box<dyn FnOnce() + Send>> = Box::new(Box::new(task));
    let delay_us = i64::try_from(delay.as_micros()).unwrap_or(i64::MAX);
    unsafe { (platform().run)(run, Box::into_raw(task).cast(), delay_us) };
}

/// Identifies sessions and timers
static TOKENS: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
enum Packet {
    MouseMove {
        x: i16,
        y: i16,
    },
    MousePosition {
        x: i16,
        y: i16,
        width: i16,
        height: i16,
    },
    MouseButton {
        button: u8,
        release: bool,
    },
    Scroll {
        amount: i16,
        horizontal: bool,
    },
    Key {
        code: u16,
        modifiers: u8,
        flags: u8,
        release: bool,
    },
    Text(Vec<u8>),
    Gamepad {
        controller: i16,
        active: u16,
        state: GamepadState,
    },
    Contact {
        pen: bool,
        contact: Contact,
    },
    GamepadArrival {
        controller: u8,
        kind: u8,
        capabilities: u16,
        supported_buttons: u32,
    },
    GamepadTouch {
        controller: u8,
        event_type: u8,
        touchpad: u8,
        pointer_id: u32,
        x: f32,
        y: f32,
        pressure: f32,
    },
    GamepadMotion {
        controller: u8,
        motion_type: u8,
        x: f32,
        y: f32,
        z: f32,
    },
    GamepadBattery {
        controller: u8,
        state: u8,
        percentage: u8,
    },
    Trackpad(Trackpad),
    SteamAttributes(SteamAttributes),
    SpeakerBinding {
        slot: u16,
        owner: u64,
    },
}

fn parse(data: &[u8]) -> Option<Packet> {
    let Some((size, magic)) = data.get(..8).map(|h| {
        (
            u32::from_be_bytes([h[0], h[1], h[2], h[3]]),
            u32::from_le_bytes([h[4], h[5], h[6], h[7]]),
        )
    }) else {
        warn!("Ignoring short input packet ({} bytes)", data.len());
        return None;
    };
    let total = size as usize + 4;
    if total != data.len() {
        warn!(
            "Ignoring malformed input packet for magic 0x{magic:08x} (declared={total}, actual={})",
            data.len()
        );
        return None;
    }
    let (min, max) = match magic {
        MOUSE_MOVE_REL => (12, 12),
        MOUSE_MOVE_ABS => (18, 18),
        MOUSE_BUTTON_DOWN | MOUSE_BUTTON_UP => (9, 9),
        SCROLL => (14, 14),
        HSCROLL => (10, 10),
        KEY_DOWN | KEY_UP => (14, 14),
        UTF8_TEXT => (8, 40),
        MULTI_CONTROLLER => (34, 34),
        TOUCH | PEN => (36, 36),
        SPEAKER_BINDING => (20, 20),
        CONTROLLER_ARRIVAL => (16, 16),
        CONTROLLER_TOUCH => (28, 28),
        CONTROLLER_MOTION => (24, 24),
        CONTROLLER_BATTERY => (12, 12),
        TRACKPAD => (80, 84),
        STEAM_ATTRIBUTES => (84, 84),
        ENABLE_HAPTICS => return None,
        _ => {
            warn!("Ignoring unknown input packet magic 0x{magic:08x}");
            return None;
        }
    };
    if !(min..=max).contains(&total) {
        let expected = if min == max {
            min.to_string()
        } else {
            format!("{min}-{max}")
        };
        warn!(
            "Ignoring malformed input packet for magic 0x{magic:08x} (size={total}, expected {expected})"
        );
        return None;
    }

    let u16_at = |i: usize| u16::from_le_bytes([data[i], data[i + 1]]);
    let i16_at = |i: usize| i16::from_le_bytes([data[i], data[i + 1]]);
    let i16_be_at = |i: usize| i16::from_be_bytes([data[i], data[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
    let f32_at = |i: usize| f32::from_bits(u32_at(i));
    let string_at = |i: usize| {
        let mut s = [0u8; 16];
        for (d, &c) in s[..15]
            .iter_mut()
            .zip(&data[i..i + 15])
            .take_while(|(_, c)| **c != 0)
        {
            *d = if (0x20..=0x7E).contains(&c) { c } else { b'?' };
        }
        s
    };

    Some(match magic {
        MOUSE_MOVE_REL => Packet::MouseMove {
            x: i16_be_at(8),
            y: i16_be_at(10),
        },
        MOUSE_MOVE_ABS => Packet::MousePosition {
            x: i16_be_at(8),
            y: i16_be_at(10),
            width: i16_be_at(14),
            height: i16_be_at(16),
        },
        MOUSE_BUTTON_DOWN | MOUSE_BUTTON_UP => Packet::MouseButton {
            button: data[8],
            release: magic == MOUSE_BUTTON_UP,
        },
        SCROLL | HSCROLL => Packet::Scroll {
            amount: i16_be_at(8),
            horizontal: magic == HSCROLL,
        },
        KEY_DOWN | KEY_UP => Packet::Key {
            flags: data[8],
            code: u16_at(9),
            modifiers: data[11],
            release: magic == KEY_UP,
        },
        UTF8_TEXT => Packet::Text(data[8..].to_vec()),
        MULTI_CONTROLLER => Packet::Gamepad {
            controller: i16_at(10),
            active: u16_at(12),
            state: GamepadState {
                // The second half of the flags is a short as well and must not sign-extend
                buttons: u32::from(u16_at(16)) | u32::from(u16_at(30)) << 16,
                left_trigger: data[18],
                right_trigger: data[19],
                left_stick_x: i16_at(20),
                left_stick_y: i16_at(22),
                right_stick_x: i16_at(24),
                right_stick_y: i16_at(26),
            },
        },
        TOUCH => Packet::Contact {
            pen: false,
            contact: Contact {
                event_type: data[8],
                rotation: u16_at(10),
                pointer_id: u32_at(12),
                x: f32_at(16),
                y: f32_at(20),
                pressure: f32_at(24),
                contact_area_major: f32_at(28),
                contact_area_minor: f32_at(32),
                ..Contact::default()
            },
        },
        PEN => Packet::Contact {
            pen: true,
            contact: Contact {
                event_type: data[8],
                tool_type: data[9],
                pen_buttons: data[10],
                x: f32_at(12),
                y: f32_at(16),
                pressure: f32_at(20),
                rotation: u16_at(24),
                tilt: data[26],
                contact_area_major: f32_at(28),
                contact_area_minor: f32_at(32),
                pointer_id: 0,
            },
        },
        SPEAKER_BINDING => {
            let slot = u16_at(8);
            let owner = u64::from_le_bytes(data[12..20].try_into().ok()?);
            if slot as usize >= GAMEPADS || u16_at(10) != 1 || owner == 0 {
                return None;
            }
            Packet::SpeakerBinding { slot, owner }
        }
        CONTROLLER_ARRIVAL => Packet::GamepadArrival {
            controller: data[8],
            kind: data[9],
            capabilities: u16_at(10),
            supported_buttons: u32_at(12),
        },
        CONTROLLER_TOUCH => Packet::GamepadTouch {
            controller: data[8],
            event_type: data[9],
            touchpad: data[11],
            pointer_id: u32_at(12),
            x: f32_at(16),
            y: f32_at(20),
            pressure: f32_at(24),
        },
        CONTROLLER_MOTION => Packet::GamepadMotion {
            controller: data[8],
            motion_type: data[9],
            x: f32_at(12),
            y: f32_at(16),
            z: f32_at(20),
        },
        CONTROLLER_BATTERY => Packet::GamepadBattery {
            controller: data[8],
            state: data[9],
            percentage: data[10],
        },
        TRACKPAD => {
            let mut trackpad = Trackpad {
                count: data[8].min(5),
                width: f32_at(12).clamp(1.0, 1000.0),
                height: f32_at(16).clamp(1.0, 1000.0),
                timestamp: if total >= 84 { u32_at(80) } else { 0 },
                ..Trackpad::default()
            };
            for (i, contact) in trackpad.contacts[..trackpad.count as usize]
                .iter_mut()
                .enumerate()
            {
                let at = 20 + i * 12;
                *contact = TrackpadContact {
                    id: u32_at(at),
                    x: f32_at(at + 4).clamp(0.0, 1.0),
                    y: f32_at(at + 8).clamp(0.0, 1.0),
                };
            }
            Packet::Trackpad(trackpad)
        }
        STEAM_ATTRIBUTES => Packet::SteamAttributes(SteamAttributes {
            id: -1,
            controller: data[8],
            transport: data[9],
            valid_mask: data[10],
            firmware_build_time: u32_at(12),
            bootloader_build_time: u32_at(16),
            board_revision: u32_at(20),
            capabilities: u32_at(24),
            radio_firmware_build_time: u32_at(28),
            dongle_firmware_build_time: u32_at(32),
            build_id: string_at(36),
            unit_serial: string_at(52),
            board_serial: string_at(68),
        }),
        _ => unreachable!(),
    })
}

enum Batch {
    Merged,
    Skipped,
    Stop,
}

/// Coalesces src into dest if nothing between them could observe the difference
fn batch(dest: &mut Packet, src: &Packet) -> Batch {
    let moving = |event: u8| event == TOUCH_MOVE || event == TOUCH_HOVER;
    let edges = |trigger: u8| (trigger == 0, trigger >= 0xF0);
    let merged = match (&mut *dest, src) {
        (Packet::MouseMove { x, y }, Packet::MouseMove { x: dx, y: dy }) => {
            let (Some(sum_x), Some(sum_y)) = (x.checked_add(*dx), y.checked_add(*dy)) else {
                return Batch::Stop;
            };
            (*x, *y) = (sum_x, sum_y);
            return Batch::Merged;
        }
        (
            Packet::Scroll { amount, horizontal },
            Packet::Scroll {
                amount: delta,
                horizontal: src_horizontal,
            },
        ) if horizontal == src_horizontal => {
            let Some(sum) = amount.checked_add(*delta) else {
                return Batch::Stop;
            };
            *amount = sum;
            return Batch::Merged;
        }
        (
            Packet::MousePosition { width, height, .. },
            Packet::MousePosition {
                width: w,
                height: h,
                ..
            },
        ) => width == w && height == h,
        (
            Packet::Gamepad {
                controller,
                active,
                state,
            },
            Packet::Gamepad {
                controller: c,
                active: a,
                state: s,
            },
        ) => {
            if active != a {
                return Batch::Stop;
            }
            if controller != c {
                return Batch::Skipped;
            }
            // Trigger press edges and the full pull, where a virtual Steam Controller clicks, must
            // reach the driver even if the packets around them are coalesced
            state.buttons == s.buttons
                && edges(state.left_trigger) == edges(s.left_trigger)
                && edges(state.right_trigger) == edges(s.right_trigger)
        }
        (
            Packet::Contact {
                pen: false,
                contact: d,
            },
            Packet::Contact {
                pen: false,
                contact: s,
            },
        ) => {
            if !moving(d.event_type) || !moving(s.event_type) {
                return Batch::Stop;
            }
            if d.pointer_id != s.pointer_id {
                return Batch::Skipped;
            }
            d.event_type == s.event_type
        }
        (
            Packet::Contact {
                pen: true,
                contact: d,
            },
            Packet::Contact {
                pen: true,
                contact: s,
            },
        ) => {
            moving(d.event_type)
                && d.event_type == s.event_type
                && d.pen_buttons == s.pen_buttons
                && d.tool_type == s.tool_type
        }
        (
            Packet::GamepadTouch {
                controller,
                event_type,
                touchpad,
                pointer_id,
                ..
            },
            Packet::GamepadTouch {
                controller: c,
                event_type: e,
                touchpad: t,
                pointer_id: p,
                ..
            },
        ) => {
            if !moving(*event_type) {
                return Batch::Stop;
            }
            if controller != c {
                return Batch::Skipped;
            }
            if !moving(*e) {
                return Batch::Stop;
            }
            // Each pad of a dual-touchpad controller has its own pointer ids
            if touchpad != t || pointer_id != p {
                return Batch::Skipped;
            }
            event_type == e
        }
        (
            Packet::GamepadMotion {
                controller,
                motion_type,
                ..
            },
            Packet::GamepadMotion {
                controller: c,
                motion_type: m,
                ..
            },
        ) => {
            if controller != c || motion_type != m {
                return Batch::Skipped;
            }
            true
        }
        _ => false,
    };
    if !merged {
        return Batch::Stop;
    }
    *dest = src.clone();
    Batch::Merged
}

#[derive(Clone, Copy)]
struct HeldKey {
    key: u16,
    flags: u8,
    /// Modifiers synthesized around the key
    modifiers: u8,
}

struct HostKey {
    owners: u32,
    key: u16,
    flags: u8,
}

/// Host devices are shared, presses belong to sessions
struct Host {
    keys: BTreeMap<u16, HostKey>,
    mouse_pressed: [bool; MOUSE_BUTTONS],
    /// Kept until the host gets the release, which may come after the logical one
    mouse_owners: [Option<u64>; MOUSE_BUTTONS],
    gamepad_ids: u16,
}

static HOST: Mutex<Host> = Mutex::new(Host {
    keys: BTreeMap::new(),
    mouse_pressed: [false; MOUSE_BUTTONS],
    mouse_owners: [None; MOUSE_BUTTONS],
    gamepad_ids: 0,
});

/// Generic modifiers and their left-hand aliases are the same host key
fn get_host_key(key: u16) -> u16 {
    MODIFIERS.iter().find(|m| m.1 == key).map_or(key, |m| m.2)
}

fn get_modifier(key: u16) -> u8 {
    MODIFIERS
        .iter()
        .find(|m| [m.1, m.2, m.3].contains(&key))
        .map_or(0, |m| m.0)
}

/// Synthetic modifiers are temporary, a real modifier held by any session is never released
fn send_key(host: &Host, held: HeldKey, shortcut: u8) {
    let platform = platform();
    let mut synthetic = 0;
    for (mask, generic, left, right) in MODIFIERS {
        if held.modifiers & mask != 0
            && shortcut & mask == 0
            && !host.keys.contains_key(&left)
            && !host.keys.contains_key(&right)
        {
            synthetic |= mask;
            unsafe { (platform.press_key)(generic, false, held.flags) };
        }
    }
    unsafe { (platform.press_key)(held.key, false, held.flags) };
    for (mask, generic, ..) in MODIFIERS {
        if synthetic & mask != 0 {
            unsafe { (platform.press_key)(generic, true, held.flags) };
        }
    }
}

fn release_key(host: &mut Host, held: &HeldKey) {
    let key = get_host_key(held.key);
    if let Some(host_key) = host.keys.get_mut(&key) {
        host_key.owners -= 1;
        if host_key.owners == 0 {
            unsafe { (platform().press_key)(host_key.key, true, host_key.flags) };
            host.keys.remove(&key);
        }
    }
}

/// The held key as the host pressed it, which may be another session's mapping
fn get_pressed_key(host: &Host, held: &HeldKey) -> Option<HeldKey> {
    host.keys
        .get(&get_host_key(held.key))
        .map(|host_key| HeldKey {
            key: host_key.key,
            flags: host_key.flags,
            modifiers: held.modifiers,
        })
}

#[derive(Default)]
struct Gamepad {
    id: Option<c_int>,
    state: GamepadState,
    guide_key_down: bool,
    back_timer: Option<u64>,
    /// The Back button is held up after the Home emulation until the client releases it too
    back_forced_up: bool,
    alloc_failed: bool,
    arrival_kind: u8,
    arrival_capabilities: u16,
    /// Attributes that came before the arrival said whether they are wanted
    pending_attributes: Option<SteamAttributes>,
}

impl Gamepad {
    fn send(&self) {
        let Some(id) = self.id else { return };
        let mut state = self.state;
        if self.guide_key_down {
            state.buttons |= GAMEPAD_HOME;
        }
        unsafe { (platform().update_gamepad)(id, &state) };
    }

    fn reset(&mut self) {
        if let Some(id) = self.id {
            let platform = platform();
            unsafe {
                (platform.update_gamepad)(id, &GamepadState::default());
                (platform.remove_gamepad)(id);
            }
            HOST.lock().unwrap().gamepad_ids &= !(1 << id);
        }
        *self = Gamepad::default();
    }

    fn forward_attributes(&self, mut attributes: SteamAttributes) {
        let Some(id) = self.id else { return };
        if self.arrival_kind != CONTROLLER_TYPE_STEAM
            || self.arrival_capabilities & CAPABILITY_STEAM_ATTRIBUTES == 0
        {
            debug!(
                "Ignoring Steam Controller attributes for controller [{}]: not announced as a Steam Controller with LI_CCAP_STEAM_ATTRIBUTES",
                attributes.controller
            );
            return;
        }
        attributes.id = id;
        unsafe { (platform().set_gamepad_attributes)(&attributes) };
    }
}

struct State {
    /// The C++ session context, null once released
    context: *mut c_void,
    guide_key: u16,
    guide_controller: usize,
    guide_key_pressed: bool,
    persist_gamepads: bool,
    /// Held modifiers, as MODIFIER_* bits
    shortcut: u8,
    keys: HashMap<u16, HeldKey>,
    repeat: Option<(u16, u64)>,
    gamepads: [Gamepad; GAMEPADS],
    speaker_owners: [u64; GAMEPADS],
    geometry: Option<Geometry>,
    output_name: String,
    geometry_generation: u64,
    /// Contacts down on the current geometry, as (pen, pointer)
    contacts: HashSet<(bool, u32)>,
    /// Contacts down on a previous geometry, whose events are dropped until they lift
    quarantined: HashSet<(bool, u32)>,
    absolute_mouse: bool,
    left_release_pending: bool,
    scroll_remainders: [i32; 2],
}

// The context and the geometry's name are only used on the task pool thread
unsafe impl Send for State {}

struct Queue {
    packets: VecDeque<Packet>,
    scheduled: bool,
    closed: bool,
}

pub struct Input {
    id: u64,
    queue: Mutex<Queue>,
    state: Mutex<State>,
    gamepads: AtomicU32,
}

impl Input {
    pub fn new(
        context: *mut c_void,
        guide_key: c_int,
        guide_controller: c_int,
        persist_gamepads: bool,
    ) -> Arc<Input> {
        let input = Arc::new(Input {
            id: TOKENS.fetch_add(1, Ordering::Relaxed),
            queue: Mutex::new(Queue {
                packets: VecDeque::new(),
                scheduled: false,
                closed: false,
            }),
            state: Mutex::new(State {
                context,
                guide_key: u16::try_from(guide_key).unwrap_or(0),
                guide_controller: usize::try_from(guide_controller).unwrap_or(usize::MAX),
                guide_key_pressed: false,
                persist_gamepads,
                shortcut: 0,
                keys: HashMap::new(),
                repeat: None,
                gamepads: Default::default(),
                speaker_owners: [0; GAMEPADS],
                geometry: None,
                output_name: String::new(),
                geometry_generation: 0,
                contacts: HashSet::new(),
                quarantined: HashSet::new(),
                absolute_mouse: true,
                left_release_pending: false,
                scroll_remainders: [0; 2],
            }),
            gamepads: AtomicU32::new(0),
        });
        #[cfg(target_os = "linux")]
        linux::open_pointers(context);
        refresh_geometry_periodically(Arc::downgrade(&input));
        // Makes the capture produce a frame for the new client
        schedule(Duration::from_millis(100), || {
            let platform = platform();
            unsafe {
                (platform.move_mouse)(1, 1);
                (platform.move_mouse)(-1, -1);
            }
        });
        input
    }

    /// Called on the control thread
    pub fn queue(self: &Arc<Self>, data: &[u8]) {
        let Some(packet) = parse(data) else { return };
        let mut queue = self.queue.lock().unwrap();
        if queue.closed {
            return;
        }
        queue.packets.push_back(packet);
        if !mem::replace(&mut queue.scheduled, true) {
            drop(queue);
            let input = self.clone();
            schedule(Duration::ZERO, move || input.process());
        }
    }

    pub fn has_gamepad(&self) -> bool {
        self.gamepads.load(Ordering::Relaxed) != 0
    }

    /// Stops taking packets and releases everything the session holds
    pub fn reset(self: &Arc<Self>) {
        {
            let mut queue = self.queue.lock().unwrap();
            if mem::replace(&mut queue.closed, true) {
                return;
            }
            queue.packets.clear();
        }
        let input = self.clone();
        schedule(Duration::ZERO, move || input.release());
    }

    fn process(self: Arc<Self>) {
        let mut state = self.state.lock().unwrap();
        state.refresh_geometry();
        let packet = {
            let mut queue = self.queue.lock().unwrap();
            let Some(mut packet) = queue.packets.pop_front() else {
                queue.scheduled = false;
                return;
            };
            let mut i = 0;
            while i < queue.packets.len() {
                match batch(&mut packet, &queue.packets[i]) {
                    Batch::Merged => {
                        queue.packets.remove(i);
                    }
                    Batch::Skipped => i += 1,
                    Batch::Stop => break,
                }
            }
            packet
        };
        trace!("input: {packet:?}");
        state.handle(&self, packet, &SETTINGS.read().unwrap());
        drop(state);

        let mut queue = self.queue.lock().unwrap();
        if queue.packets.is_empty() {
            queue.scheduled = false;
        } else {
            drop(queue);
            schedule(Duration::ZERO, move || self.process());
        }
    }

    fn release(&self) {
        let platform = platform();
        let mut state = self.state.lock().unwrap();
        state.repeat = None;
        state.left_release_pending = false;
        {
            let mut host = HOST.lock().unwrap();
            for button in 1..MOUSE_BUTTONS {
                if host.mouse_owners[button] == Some(self.id) {
                    unsafe { (platform.press_mouse)(button as c_int, true) };
                    host.mouse_pressed[button] = false;
                    host.mouse_owners[button] = None;
                }
            }
            for held in state.keys.values() {
                release_key(&mut host, held);
            }
        }
        state.keys.clear();
        state.shortcut = 0;
        state.guide_key_pressed = false;
        state.gamepads.iter_mut().for_each(Gamepad::reset);
        self.gamepads.store(0, Ordering::Relaxed);
        state.cancel_contacts(&[false, true]);
        let context = mem::replace(&mut state.context, ptr::null_mut());
        if !context.is_null() {
            unsafe { (platform.free_context)(context) };
        }
        state.scroll_remainders = [0; 2];
        debug!("Released disconnected client's keyboard, mouse, controllers, touch and pen input");
    }

    fn repeat_key(self: Arc<Self>, key: u16, token: u64) {
        let state = self.state.lock().unwrap();
        if state.repeat != Some((key, token)) {
            return;
        }
        let host = HOST.lock().unwrap();
        let Some(held) = state
            .keys
            .get(&key)
            .and_then(|held| get_pressed_key(&host, held))
        else {
            return;
        };
        // Windows repeats HID keyboard keys itself
        if !unsafe { (platform().repeats_key_natively)(held.key) } {
            send_key(&host, held, state.shortcut);
        }
        drop((host, state));
        let period = SETTINGS.read().unwrap().key_repeat_period;
        schedule(
            Duration::try_from_secs_f64(period).unwrap_or(Duration::MAX),
            move || self.repeat_key(key, token),
        );
    }

    fn release_left_button(&self) {
        self.state.lock().unwrap().left_release_pending = false;
        let mut host = HOST.lock().unwrap();
        if host.mouse_pressed[BUTTON_LEFT] || host.mouse_owners[BUTTON_LEFT] != Some(self.id) {
            return;
        }
        unsafe { (platform().press_mouse)(BUTTON_LEFT as c_int, true) };
        host.mouse_owners[BUTTON_LEFT] = None;
    }

    fn emulate_home(&self, controller: usize, token: u64) {
        let mut state = self.state.lock().unwrap();
        let gamepad = &mut state.gamepads[controller];
        if gamepad.back_timer != Some(token) {
            return;
        }
        gamepad.back_timer = None;
        gamepad.back_forced_up = true;
        gamepad.state.buttons &= !GAMEPAD_BACK;
        gamepad.send();
        gamepad.state.buttons |= GAMEPAD_HOME;
        gamepad.send();
        // Long enough for games to see the press
        thread::sleep(Duration::from_millis(100));
        gamepad.state.buttons &= !GAMEPAD_HOME;
        gamepad.send();
    }
}

fn refresh_geometry_periodically(input: Weak<Input>) {
    schedule(Duration::from_millis(50), move || {
        let Some(input) = input.upgrade() else { return };
        let mut state = input.state.lock().unwrap();
        if state.context.is_null() {
            return;
        }
        state.refresh_geometry();
        drop(state);
        refresh_geometry_periodically(Arc::downgrade(&input));
    });
}

impl State {
    fn handle(&mut self, input: &Arc<Input>, packet: Packet, settings: &Settings) {
        let platform = platform();
        match packet {
            Packet::MouseMove { x, y } => {
                if settings.mouse {
                    self.absolute_mouse = false;
                    unsafe { (platform.move_mouse)(x.into(), y.into()) };
                }
            }
            Packet::MousePosition {
                x,
                y,
                width,
                height,
            } => {
                if settings.mouse {
                    self.move_mouse_to(x, y, width, height);
                }
            }
            Packet::MouseButton { button, release } => {
                if settings.mouse || release {
                    self.press_mouse(input, button.into(), release);
                }
            }
            Packet::Scroll { amount, horizontal } => {
                if !settings.mouse {
                    return;
                }
                let remainder = &mut self.scroll_remainders[usize::from(horizontal)];
                let distance = if settings.high_resolution_scrolling
                    && !unsafe { (platform.requires_scroll_ticks)() }
                {
                    // A partial detent kept while ticks were required still goes out
                    mem::take(remainder) + i32::from(amount)
                } else {
                    *remainder += i32::from(amount);
                    let ticks = *remainder / 120;
                    *remainder %= 120;
                    ticks * 120
                };
                if distance != 0 {
                    unsafe { (platform.scroll)(distance, horizontal) };
                }
            }
            Packet::Key {
                code,
                modifiers,
                flags,
                release,
            } => self.press_key(input, code & 0xFF, modifiers, flags, release, settings),
            Packet::Text(text) => {
                if settings.keyboard {
                    unsafe { (platform.type_text)(text.as_ptr(), text.len()) };
                }
            }
            Packet::Gamepad {
                controller,
                active,
                state,
            } => self.update_gamepad(input, controller, active, state, settings),
            Packet::Contact { pen, contact } => {
                if settings.mouse {
                    self.touch(pen, contact);
                }
            }
            Packet::Trackpad(trackpad) => {
                if settings.mouse && !self.context.is_null() {
                    unsafe { (platform.trackpad)(self.context, &trackpad) };
                }
            }
            _ if !settings.controller => {}
            Packet::SpeakerBinding { slot, owner } => {
                if self.gamepads[usize::from(slot)].id.is_none() {
                    self.speaker_owners[usize::from(slot)] = owner;
                }
            }
            Packet::GamepadArrival {
                controller,
                kind,
                capabilities,
                supported_buttons,
            } => {
                let n = usize::from(controller);
                if n >= GAMEPADS {
                    warn!("ControllerNumber out of range [{controller}]");
                    return;
                }
                let speaker_owner = mem::take(&mut self.speaker_owners[n]);
                let gamepad = &mut self.gamepads[n];
                if gamepad.id.is_some() {
                    warn!("ControllerNumber already allocated [{controller}]");
                    return;
                }
                gamepad.alloc_failed = false;
                gamepad.arrival_kind = kind;
                gamepad.arrival_capabilities = capabilities;
                if self.create_gamepad(
                    input,
                    n,
                    kind,
                    capabilities,
                    supported_buttons,
                    speaker_owner,
                ) {
                    let gamepad = &mut self.gamepads[n];
                    if let Some(attributes) = gamepad.pending_attributes.take() {
                        gamepad.forward_attributes(attributes);
                    }
                }
            }
            Packet::SteamAttributes(attributes) => {
                let Some(gamepad) = self.gamepads.get_mut(usize::from(attributes.controller))
                else {
                    warn!("ControllerNumber out of range [{}]", attributes.controller);
                    return;
                };
                if gamepad.id.is_some() {
                    gamepad.forward_attributes(attributes);
                } else if !gamepad.alloc_failed {
                    gamepad.pending_attributes = Some(attributes);
                }
            }
            Packet::GamepadTouch {
                controller,
                event_type,
                touchpad,
                pointer_id,
                x,
                y,
                pressure,
            } => {
                if let Some(id) = self.find_gamepad(controller) {
                    let (x, y, pressure) = (
                        x.clamp(0.0, 1.0),
                        y.clamp(0.0, 1.0),
                        pressure.clamp(0.0, 1.0),
                    );
                    unsafe {
                        (platform.touch_gamepad)(
                            id, controller, event_type, pointer_id, x, y, pressure, touchpad,
                        )
                    };
                }
            }
            Packet::GamepadMotion {
                controller,
                motion_type,
                x,
                y,
                z,
            } => {
                if let Some(id) = self.find_gamepad(controller) {
                    unsafe { (platform.move_gamepad)(id, controller, motion_type, x, y, z) };
                }
            }
            Packet::GamepadBattery {
                controller,
                state,
                percentage,
            } => {
                if let Some(id) = self.find_gamepad(controller) {
                    unsafe { (platform.report_gamepad_battery)(id, controller, state, percentage) };
                }
            }
        }
    }

    fn refresh_geometry(&mut self) {
        if self.context.is_null() {
            return;
        }
        let latest =
            unsafe { (platform().view_geometry)(self.context, &mut self.geometry_generation) };
        let Some(latest) = (unsafe { latest.as_ref() }) else {
            return;
        };
        let version = (latest.capture_generation, latest.geometry_sequence);
        if let Some(current) = &self.geometry {
            let current = (current.capture_generation, current.geometry_sequence);
            if version < current {
                return;
            }
            // Contacts down on the old mapping must not continue on the new one
            if version != current {
                self.cancel_contacts(&[false, true]);
                self.quarantined.extend(self.contacts.drain());
            }
        }
        self.output_name =
            String::from_utf8_lossy(unsafe { latest.output_name.as_bytes() }).into_owned();
        self.geometry = Some(unsafe { ptr::read(latest) });
    }

    fn cancel_contacts(&self, pens: &[bool]) {
        if self.context.is_null() {
            return;
        }
        let viewport = Viewport {
            offset_x: 0,
            offset_y: 0,
            width: 0,
            height: 0,
            output_name: RawStr::from(""),
        };
        let cancel = Contact {
            event_type: TOUCH_CANCEL_ALL,
            ..Contact::default()
        };
        for &pen in pens {
            unsafe { (platform().touch)(self.context, pen, &viewport, &cancel) };
        }
    }

    /// Maps a position on a client surface of the given size to the capture's viewport
    fn map_position(
        &self,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    ) -> Option<(&Geometry, f32, f32)> {
        let Some(geometry) = self.geometry.as_ref().filter(|g| g.is_valid()) else {
            trace!("Ignoring absolute input while capture geometry is unavailable");
            return None;
        };
        let (scale_x, scale_y) = (
            geometry.width as f32 / width,
            geometry.height as f32 / height,
        );
        let (offset_x, offset_y) = (geometry.client_offset_x, geometry.client_offset_y);
        let x = (x.clamp(0.0, width) * scale_x)
            .max(offset_x)
            .min(width * scale_x - offset_x);
        let y = (y.clamp(0.0, height) * scale_y)
            .max(offset_y)
            .min(height * scale_y - offset_y);
        let x = (x - offset_x) * geometry.scalar_inv;
        let y = (y - offset_y) * geometry.scalar_inv;
        // Linux coordinates are logical and desktop-relative, Windows and macOS add the
        // monitor offset when injecting
        let scale = geometry.scalar_tpcoords;
        if cfg!(target_os = "linux") {
            Some((
                geometry,
                (x + geometry.offset_x as f32 * scale) / scale,
                (y + geometry.offset_y as f32 * scale) / scale,
            ))
        } else {
            Some((geometry, x / scale, y / scale))
        }
    }

    fn move_mouse_to(&mut self, x: i16, y: i16, width: i16, height: i16) {
        self.absolute_mouse = true;
        if width == 0 || height == 0 {
            warn!("Moonlight passed invalid dimensions");
            return;
        }
        let Some((geometry, x, y)) =
            self.map_position(x.into(), y.into(), width.into(), height.into())
        else {
            return;
        };
        let (width, height) = if geometry.env_logical_width != 0 && geometry.env_logical_height != 0
        {
            (geometry.env_logical_width, geometry.env_logical_height)
        } else {
            (geometry.env_width, geometry.env_height)
        };
        let viewport = Viewport {
            offset_x: geometry.offset_x,
            offset_y: geometry.offset_y,
            width,
            height,
            output_name: RawStr::from(""),
        };
        unsafe { (platform().move_mouse_to)(&viewport, x, y) };
    }

    fn press_mouse(&mut self, input: &Arc<Input>, button: usize, release: bool) {
        if button == 0 || button >= MOUSE_BUTTONS {
            return;
        }
        let platform = platform();
        let mut host = HOST.lock().unwrap();
        // Another client's overlapping press was ignored, so must be its release
        if release && host.mouse_owners[button] != Some(input.id) {
            return;
        }
        if host.mouse_pressed[button] != release {
            return;
        }
        host.mouse_pressed[button] = !release;
        // With absolute input a right click often follows the left release at once, and browsers
        // would click links before opening the menu. Holding the left release back a moment is
        // too slow for games, which use relative input.
        if button == BUTTON_LEFT && release && self.absolute_mouse && !self.left_release_pending {
            self.left_release_pending = true;
            let input = input.clone();
            schedule(Duration::from_millis(10), move || {
                input.release_left_button()
            });
            return;
        }
        if button == BUTTON_RIGHT && !release && self.absolute_mouse && self.left_release_pending {
            unsafe {
                (platform.press_mouse)(BUTTON_RIGHT as c_int, false);
                (platform.press_mouse)(BUTTON_RIGHT as c_int, true);
            }
            host.mouse_pressed[BUTTON_RIGHT] = false;
            host.mouse_owners[BUTTON_RIGHT] = None;
            return;
        }
        unsafe { (platform.press_mouse)(button as c_int, release) };
        host.mouse_owners[button] = (!release).then_some(input.id);
    }

    fn press_key(
        &mut self,
        input: &Arc<Input>,
        key: u16,
        modifiers: u8,
        flags: u8,
        release: bool,
        settings: &Settings,
    ) {
        if self.press_guide_key(key, release, settings) {
            return;
        }
        // Windows marks a down of a key that is down as a repeat
        if !release && flags & KEY_FLAG_REPEAT != 0 {
            let host = HOST.lock().unwrap();
            if let Some(held) = self
                .keys
                .get(&key)
                .and_then(|held| get_pressed_key(&host, held))
                && settings.keyboard
            {
                send_key(&host, held, self.shortcut);
            }
            return;
        }
        if release {
            let Some(held) = self.keys.remove(&key) else {
                return;
            };
            if self.repeat.is_some_and(|(repeating, _)| repeating == key) {
                self.repeat = None;
            }
            release_key(&mut HOST.lock().unwrap(), &held);
            self.refresh_shortcut();
            return;
        }
        if !settings.keyboard || self.keys.contains_key(&key) {
            return;
        }
        if self.shortcut == SHORTCUT && apply_shortcut(key) {
            return;
        }

        let mut consumed = self.shortcut;
        if self.guide_key_pressed {
            consumed |= get_modifier(self.guide_key);
        }
        let synthetic = if get_modifier(key) == 0 {
            modifiers & SHORTCUT & !consumed
        } else {
            0
        };
        // The host key and flags are kept from the key down: mappings may change before the release
        let held = HeldKey {
            key: settings
                .keybindings
                .iter()
                .find(|(from, _)| *from == i32::from(key))
                .map_or(key, |(_, to)| *to as u16),
            flags: flags & !(KEY_FLAG_REPEAT | KEY_FLAG_CLIENT_REPEATS),
            modifiers: synthetic,
        };
        self.keys.insert(key, held);
        let host_key = {
            let mut host = HOST.lock().unwrap();
            let host_key = host.keys.entry(get_host_key(held.key)).or_insert(HostKey {
                owners: 0,
                key: held.key,
                flags: held.flags,
            });
            host_key.owners += 1;
            let (owners, host_key) = (host_key.owners, host_key.key);
            if owners == 1 {
                send_key(&host, held, self.shortcut);
            }
            host_key
        };
        self.refresh_shortcut();
        self.repeat = None;
        // The platform keeps a held key on its first route until released, and Windows repeats
        // HID keyboard keys itself
        if settings.key_repeat_delay > 0
            && flags & KEY_FLAG_CLIENT_REPEATS == 0
            && !unsafe { (platform().repeats_key_natively)(host_key) }
        {
            let token = TOKENS.fetch_add(1, Ordering::Relaxed);
            self.repeat = Some((key, token));
            let input = input.clone();
            schedule(
                Duration::from_millis(settings.key_repeat_delay as u64),
                move || input.repeat_key(key, token),
            );
        }
    }

    /// Consumes the key bound to the guide button, before remapping, shortcuts and injection
    fn press_guide_key(&mut self, key: u16, release: bool, settings: &Settings) -> bool {
        if self.guide_key == 0 || key != self.guide_key {
            return false;
        }
        if self.guide_key_pressed != release {
            return true;
        }
        // Latched even when ignored: repeats must not activate a controller that connects later
        self.guide_key_pressed = !release;
        let Some(gamepad) = self.gamepads.get_mut(self.guide_controller) else {
            return true;
        };
        if release {
            if gamepad.guide_key_down {
                gamepad.guide_key_down = false;
                gamepad.send();
            }
        } else if settings.keyboard && settings.controller && gamepad.id.is_some() {
            gamepad.guide_key_down = true;
            gamepad.send();
        }
        true
    }

    fn refresh_shortcut(&mut self) {
        self.shortcut = self
            .keys
            .keys()
            .fold(0, |flags, &key| flags | get_modifier(key));
    }

    fn update_gamepad(
        &mut self,
        input: &Arc<Input>,
        controller: i16,
        active: u16,
        mut state: GamepadState,
        settings: &Settings,
    ) {
        let Some(n) = usize::try_from(controller).ok().filter(|n| *n < GAMEPADS) else {
            warn!("ControllerNumber out of range [{controller}]");
            return;
        };
        // The mask is the client's whole inventory: a removed controller may never send again
        for (i, gamepad) in self.gamepads.iter_mut().enumerate() {
            if active & (1 << i) == 0
                && (gamepad.id.is_some()
                    || gamepad.back_timer.is_some()
                    || gamepad.alloc_failed
                    || gamepad.pending_attributes.is_some())
            {
                gamepad.reset();
                input.gamepads.fetch_and(!(1 << i), Ordering::Relaxed);
            }
        }
        if !settings.controller {
            return;
        }
        let present = active & (1 << n) != 0;
        // Legacy clients announce controllers with their first state instead of an arrival
        if present && self.gamepads[n].id.is_none() && !self.gamepads[n].alloc_failed {
            self.create_gamepad(input, n, 0, 0, 0, 0);
        }
        let gamepad = &mut self.gamepads[n];
        if gamepad.id.is_none() {
            if !gamepad.alloc_failed && present {
                warn!("ControllerNumber [{controller}] not allocated");
            }
            return;
        }

        if gamepad.back_forced_up {
            if state.buttons & GAMEPAD_BACK == 0 {
                gamepad.back_forced_up = false;
            }
            state.buttons &= !GAMEPAD_BACK;
        }
        if (state.buttons ^ gamepad.state.buttons) & GAMEPAD_BACK != 0 {
            gamepad.back_timer = None;
            if state.buttons & GAMEPAD_BACK != 0 && settings.back_button_timeout >= 0 {
                let token = TOKENS.fetch_add(1, Ordering::Relaxed);
                gamepad.back_timer = Some(token);
                let input = input.clone();
                schedule(
                    Duration::from_millis(settings.back_button_timeout as u64),
                    move || input.emulate_home(n, token),
                );
            }
        }
        gamepad.state = state;
        gamepad.send();
    }

    fn create_gamepad(
        &mut self,
        input: &Input,
        n: usize,
        kind: u8,
        capabilities: u16,
        supported_buttons: u32,
        speaker_owner: u64,
    ) -> bool {
        let id = {
            let mut host = HOST.lock().unwrap();
            let free = (!host.gamepad_ids).trailing_zeros();
            (free < 16).then(|| {
                host.gamepad_ids |= 1 << free;
                free as c_int
            })
        };
        let created = id.filter(|&id| unsafe {
            (platform().create_gamepad)(
                self.context,
                id,
                n as u8,
                kind,
                capabilities,
                supported_buttons,
                self.persist_gamepads,
                speaker_owner,
            )
        });
        let gamepad = &mut self.gamepads[n];
        if let Some(id) = created {
            gamepad.id = Some(id);
            input.gamepads.fetch_or(1 << n, Ordering::Relaxed);
            return true;
        }
        if let Some(id) = id {
            HOST.lock().unwrap().gamepad_ids &= !(1 << id);
        }
        warn!(
            "ControllerNumber [{n}] could not be allocated; ignoring its input until the client removes and re-adds it"
        );
        // Later attributes are not early ones, and a held one must not reach the next attempt
        gamepad.alloc_failed = true;
        gamepad.pending_attributes = None;
        false
    }

    fn find_gamepad(&self, controller: u8) -> Option<c_int> {
        let Some(gamepad) = self.gamepads.get(usize::from(controller)) else {
            warn!("ControllerNumber out of range [{controller}]");
            return None;
        };
        if gamepad.id.is_none() {
            warn!("ControllerNumber [{controller}] not allocated");
        }
        gamepad.id
    }

    /// Tracks contacts so ones that began on an old geometry don't continue on the new one
    fn admit_contact(&mut self, pen: bool, event_type: u8, pointer_id: u32, mapped: bool) -> bool {
        let contact = (pen, pointer_id);
        match event_type {
            TOUCH_DOWN => {
                if mapped {
                    self.quarantined.remove(&contact);
                    self.contacts.insert(contact);
                }
                mapped
            }
            TOUCH_MOVE => {
                mapped && self.contacts.contains(&contact) && !self.quarantined.contains(&contact)
            }
            TOUCH_UP | TOUCH_CANCEL => {
                self.contacts.remove(&contact);
                !self.quarantined.remove(&contact) && mapped
            }
            _ => mapped && !self.quarantined.contains(&contact),
        }
    }

    fn touch(&mut self, pen: bool, contact: Contact) {
        if self.context.is_null() {
            return;
        }
        if contact.event_type == TOUCH_CANCEL_ALL {
            self.contacts.retain(|c| c.0 != pen);
            self.quarantined.retain(|c| c.0 != pen);
            self.cancel_contacts(&[pen]);
            return;
        }
        let mapped = self.geometry.as_ref().is_some_and(Geometry::is_valid);
        if !self.admit_contact(pen, contact.event_type, contact.pointer_id, mapped) {
            return;
        }
        let Some((geometry, x, y)) = self.map_position(
            contact.x.clamp(0.0, 1.0) * 65535.0,
            contact.y.clamp(0.0, 1.0) * 65535.0,
            65535.0,
            65535.0,
        ) else {
            return;
        };
        let width = geometry.width as f32 * geometry.scalar_inv / geometry.scalar_tpcoords;
        let height = geometry.height as f32 * geometry.scalar_inv / geometry.scalar_tpcoords;
        if !(width > 0.0 && height > 0.0) {
            warn!("Ignoring touch/pen input due to invalid logical touch dimensions");
            return;
        }
        let (x, y) = if cfg!(target_os = "linux") {
            (
                (x - geometry.offset_x as f32) / width,
                (y - geometry.offset_y as f32) / height,
            )
        } else {
            (x / width, y / height)
        };
        let viewport = Viewport {
            offset_x: geometry.offset_x,
            offset_y: geometry.offset_y,
            width: width as c_int,
            height: height as c_int,
            output_name: RawStr::from(self.output_name.as_str()),
        };

        let rotation = if contact.rotation == ROTATION_UNKNOWN {
            ROTATION_UNKNOWN
        } else {
            contact.rotation % 360
        };
        // An unknown rotation scales both axes equally
        let angle = if rotation == ROTATION_UNKNOWN {
            FRAC_PI_4
        } else {
            f32::from(rotation) * PI / 180.0
        };
        let (scale_x, scale_y) = (
            viewport.width as f32 / 65535.0,
            viewport.height as f32 / 65535.0,
        );
        let scale =
            |r: f32, angle: f32| (r * angle.cos() * scale_x).hypot(r * angle.sin() * scale_y);
        let major = contact.contact_area_major.clamp(0.0, 1.0) * 65535.0;
        let minor = contact.contact_area_minor.clamp(0.0, 1.0) * 65535.0;
        // Without a minor axis the contact is round
        let minor = if minor != 0.0 { minor } else { major };
        let contact = Contact {
            rotation,
            x,
            y,
            pressure: contact.pressure.clamp(0.0, 1.0),
            contact_area_major: scale(major, angle),
            contact_area_minor: scale(minor, angle + FRAC_PI_2),
            ..contact
        };
        unsafe { (platform().touch)(self.context, pen, &viewport, &contact) };
    }
}

fn apply_shortcut(key: u16) -> bool {
    trace!("Apply Shortcut: 0x{key:02x}");
    let platform = platform();
    match key {
        0x70..=0x7C => unsafe { (platform.switch_display)(c_int::from(key - 0x70)) },
        0x4E => unsafe { (platform.toggle_cursor)() },
        _ => return false,
    }
    true
}
