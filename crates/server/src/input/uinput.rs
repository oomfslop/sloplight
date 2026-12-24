//! Virtual devices on uinput

use std::collections::HashMap;
use std::ffi::c_int;
use std::io::{self, PipeReader};
use std::mem;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use evdev::uinput::{VirtualDevice, VirtualDeviceBuilder};
use evdev::{
    AbsInfo, AbsoluteAxisCode as Axis, AttributeSet, BusType, EventSummary, EventType,
    FFEffectCode, InputEvent, InputId, KeyCode, MiscCode, PropType, RelativeAxisCode as Relative,
    UInputCode, UinputAbsSetup,
};
use log::{debug, warn};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::ioctl::{Setter, Updater, ioctl, opcode};

use super::feedback::{Message, Queue};
use super::gamepad::buttons;
use super::linux::{Worker, name_device};
use super::{Contact, GamepadState, TOUCH_DOWN, TOUCH_MOVE};

const SCREEN_WIDTH: i32 = 19200;
const SCREEN_HEIGHT: i32 = 10800;
/// Missing in the evdev crate
const BTN_STYLUS3: KeyCode = KeyCode(0x149);

fn start_device<'a>(name: &'a str) -> io::Result<VirtualDeviceBuilder<'a>> {
    // The evdev crate panics on longer ones
    let name = &name[..name.floor_char_boundary(78)];
    Ok(VirtualDevice::builder()?.name(name).input_id(InputId::new(
        BusType::BUS_USB,
        0xBEEF,
        0xDEAD,
        0x111,
    )))
}

fn add_axes<'a>(
    mut device: VirtualDeviceBuilder<'a>,
    axes: &[(Axis, AbsInfo)],
) -> io::Result<VirtualDeviceBuilder<'a>> {
    for (axis, info) in axes {
        device = device.with_absolute_axis(&UinputAbsSetup::new(*axis, *info))?;
    }
    Ok(device)
}

fn key(code: KeyCode, value: impl Into<i32>) -> InputEvent {
    InputEvent::new(EventType::KEY.0, code.0, value.into())
}

fn axis(code: Axis, value: impl Into<i32>) -> InputEvent {
    InputEvent::new(EventType::ABSOLUTE.0, code.0, value.into())
}

fn relative(code: Relative, value: i32) -> InputEvent {
    InputEvent::new(EventType::RELATIVE.0, code.0, value)
}

fn emit(device: &mut VirtualDevice, events: &[InputEvent]) {
    if let Err(e) = device.emit(events) {
        debug!("Couldn't send input to a virtual device: {e}");
    }
}

pub struct Mouse {
    relative: VirtualDevice,
    absolute: VirtualDevice,
    is_absolute: bool,
    /// The buttons that were pressed on the absolute device
    absolute_buttons: u8,
}

impl Mouse {
    pub fn create() -> io::Result<Mouse> {
        let keys = AttributeSet::from_iter([
            KeyCode::BTN_LEFT,
            KeyCode::BTN_RIGHT,
            KeyCode::BTN_MIDDLE,
            KeyCode::BTN_SIDE,
            KeyCode::BTN_EXTRA,
            KeyCode::BTN_FORWARD,
            KeyCode::BTN_BACK,
            KeyCode::BTN_TASK,
        ]);
        let wheels = [
            Relative::REL_WHEEL,
            Relative::REL_WHEEL_HI_RES,
            Relative::REL_HWHEEL,
            Relative::REL_HWHEEL_HI_RES,
        ];
        let misc = AttributeSet::from_iter([MiscCode::MSC_SCAN]);
        let name = name_device("Mouse passthrough");
        let absolute_name = format!("{name} (absolute)");
        let size = |maximum| AbsInfo::new(0, 0, maximum, 1, 0, 28);
        Ok(Mouse {
            relative: start_device(&name)?
                .with_keys(&keys)?
                .with_relative_axes(&AttributeSet::from_iter(
                    [Relative::REL_X, Relative::REL_Y].into_iter().chain(wheels),
                ))?
                .with_msc(&misc)?
                .build()?,
            absolute: add_axes(
                start_device(&absolute_name)?
                    .with_properties(&AttributeSet::from_iter([PropType::POINTER]))?
                    .with_keys(&keys)?
                    .with_relative_axes(&AttributeSet::from_iter(wheels))?
                    .with_msc(&misc)?,
                &[(Axis::ABS_X, size(19200)), (Axis::ABS_Y, size(12000))],
            )?
            .build()?,
            is_absolute: false,
            absolute_buttons: 0,
        })
    }

    pub fn move_by(&mut self, dx: i32, dy: i32) {
        self.is_absolute = false;
        emit(
            &mut self.relative,
            &[relative(Relative::REL_X, dx), relative(Relative::REL_Y, dy)],
        );
    }

    /// To a position on a desktop of the given size
    pub fn move_to(&mut self, x: f32, y: f32, width: i32, height: i32) {
        self.is_absolute = true;
        let scale = |value: f32, size: i32, range: f64| {
            (range / f64::from(size) * value.trunc() as f64).round() as i32
        };
        emit(
            &mut self.absolute,
            &[
                axis(Axis::ABS_X, scale(x, width, 19200.0)),
                axis(Axis::ABS_Y, scale(y, height, 12000.0)),
            ],
        );
    }

    pub fn press(&mut self, button: c_int, release: bool) {
        let (code, scan) = match button {
            1 => (KeyCode::BTN_LEFT, 90001),
            2 => (KeyCode::BTN_MIDDLE, 90003),
            3 => (KeyCode::BTN_RIGHT, 90002),
            4 => (KeyCode::BTN_SIDE, 90004),
            5 => (KeyCode::BTN_EXTRA, 90005),
            _ => return,
        };
        let mask = 1 << button;
        // The mouse may have moved on the other device since the press
        let is_absolute = if release {
            self.absolute_buttons & mask != 0
        } else {
            self.is_absolute
        };
        if is_absolute && !release {
            self.absolute_buttons |= mask;
        } else {
            self.absolute_buttons &= !mask;
        }
        let events = [
            InputEvent::new(EventType::MISC.0, MiscCode::MSC_SCAN.0, scan),
            key(code, !release),
        ];
        emit(self.select_device(is_absolute), &events);
    }

    /// In 120ths of a detent
    pub fn scroll(&mut self, distance: i32, horizontal: bool) {
        let (wheel, precise_wheel) = if horizontal {
            (Relative::REL_HWHEEL, Relative::REL_HWHEEL_HI_RES)
        } else {
            (Relative::REL_WHEEL, Relative::REL_WHEEL_HI_RES)
        };
        let events = [
            relative(wheel, distance / 120),
            relative(precise_wheel, distance),
        ];
        emit(self.select_device(self.is_absolute), &events);
    }

    fn select_device(&mut self, absolute: bool) -> &mut VirtualDevice {
        if absolute {
            &mut self.absolute
        } else {
            &mut self.relative
        }
    }
}

/// By virtual key
#[rustfmt::skip]
const KEYS: [(u16, KeyCode); 129] = [
    (0x08, KeyCode::KEY_BACKSPACE), (0x09, KeyCode::KEY_TAB), (0x0C, KeyCode::KEY_CLEAR),
    (0x0D, KeyCode::KEY_ENTER), (0x10, KeyCode::KEY_LEFTSHIFT), (0x11, KeyCode::KEY_LEFTCTRL),
    (0x12, KeyCode::KEY_LEFTALT), (0x13, KeyCode::KEY_PAUSE), (0x14, KeyCode::KEY_CAPSLOCK),
    (0x15, KeyCode::KEY_KATAKANAHIRAGANA), (0x16, KeyCode::KEY_HANGEUL),
    (0x17, KeyCode::KEY_HANJA), (0x19, KeyCode::KEY_KATAKANA), (0x1B, KeyCode::KEY_ESC),
    (0x20, KeyCode::KEY_SPACE), (0x21, KeyCode::KEY_PAGEUP), (0x22, KeyCode::KEY_PAGEDOWN),
    (0x23, KeyCode::KEY_END), (0x24, KeyCode::KEY_HOME), (0x25, KeyCode::KEY_LEFT),
    (0x26, KeyCode::KEY_UP), (0x27, KeyCode::KEY_RIGHT), (0x28, KeyCode::KEY_DOWN),
    (0x29, KeyCode::KEY_SELECT), (0x2A, KeyCode::KEY_PRINT), (0x2C, KeyCode::KEY_SYSRQ),
    (0x2D, KeyCode::KEY_INSERT), (0x2E, KeyCode::KEY_DELETE), (0x2F, KeyCode::KEY_HELP),
    (0x30, KeyCode::KEY_0), (0x31, KeyCode::KEY_1), (0x32, KeyCode::KEY_2),
    (0x33, KeyCode::KEY_3), (0x34, KeyCode::KEY_4), (0x35, KeyCode::KEY_5),
    (0x36, KeyCode::KEY_6), (0x37, KeyCode::KEY_7), (0x38, KeyCode::KEY_8),
    (0x39, KeyCode::KEY_9), (0x41, KeyCode::KEY_A), (0x42, KeyCode::KEY_B),
    (0x43, KeyCode::KEY_C), (0x44, KeyCode::KEY_D), (0x45, KeyCode::KEY_E),
    (0x46, KeyCode::KEY_F), (0x47, KeyCode::KEY_G), (0x48, KeyCode::KEY_H),
    (0x49, KeyCode::KEY_I), (0x4A, KeyCode::KEY_J), (0x4B, KeyCode::KEY_K),
    (0x4C, KeyCode::KEY_L), (0x4D, KeyCode::KEY_M), (0x4E, KeyCode::KEY_N),
    (0x4F, KeyCode::KEY_O), (0x50, KeyCode::KEY_P), (0x51, KeyCode::KEY_Q),
    (0x52, KeyCode::KEY_R), (0x53, KeyCode::KEY_S), (0x54, KeyCode::KEY_T),
    (0x55, KeyCode::KEY_U), (0x56, KeyCode::KEY_V), (0x57, KeyCode::KEY_W),
    (0x58, KeyCode::KEY_X), (0x59, KeyCode::KEY_Y), (0x5A, KeyCode::KEY_Z),
    (0x5B, KeyCode::KEY_LEFTMETA), (0x5C, KeyCode::KEY_RIGHTMETA), (0x5D, KeyCode::KEY_COMPOSE),
    (0x5F, KeyCode::KEY_SLEEP), (0x60, KeyCode::KEY_KP0), (0x61, KeyCode::KEY_KP1),
    (0x62, KeyCode::KEY_KP2), (0x63, KeyCode::KEY_KP3), (0x64, KeyCode::KEY_KP4),
    (0x65, KeyCode::KEY_KP5), (0x66, KeyCode::KEY_KP6), (0x67, KeyCode::KEY_KP7),
    (0x68, KeyCode::KEY_KP8), (0x69, KeyCode::KEY_KP9), (0x6A, KeyCode::KEY_KPASTERISK),
    (0x6B, KeyCode::KEY_KPPLUS), (0x6C, KeyCode::KEY_KPCOMMA), (0x6D, KeyCode::KEY_KPMINUS),
    (0x6E, KeyCode::KEY_KPDOT), (0x6F, KeyCode::KEY_KPSLASH), (0x70, KeyCode::KEY_F1),
    (0x71, KeyCode::KEY_F2), (0x72, KeyCode::KEY_F3), (0x73, KeyCode::KEY_F4),
    (0x74, KeyCode::KEY_F5), (0x75, KeyCode::KEY_F6), (0x76, KeyCode::KEY_F7),
    (0x77, KeyCode::KEY_F8), (0x78, KeyCode::KEY_F9), (0x79, KeyCode::KEY_F10),
    (0x7A, KeyCode::KEY_F11), (0x7B, KeyCode::KEY_F12), (0x7C, KeyCode::KEY_F13),
    (0x7D, KeyCode::KEY_F14), (0x7E, KeyCode::KEY_F15), (0x7F, KeyCode::KEY_F16),
    (0x80, KeyCode::KEY_F17), (0x81, KeyCode::KEY_F18), (0x82, KeyCode::KEY_F19),
    (0x83, KeyCode::KEY_F20), (0x84, KeyCode::KEY_F21), (0x85, KeyCode::KEY_F22),
    (0x86, KeyCode::KEY_F23), (0x87, KeyCode::KEY_F24), (0x90, KeyCode::KEY_NUMLOCK),
    (0x91, KeyCode::KEY_SCROLLLOCK), (0xA0, KeyCode::KEY_LEFTSHIFT),
    (0xA1, KeyCode::KEY_RIGHTSHIFT), (0xA2, KeyCode::KEY_LEFTCTRL),
    (0xA3, KeyCode::KEY_RIGHTCTRL), (0xA4, KeyCode::KEY_LEFTALT), (0xA5, KeyCode::KEY_RIGHTALT),
    (0xBA, KeyCode::KEY_SEMICOLON), (0xBB, KeyCode::KEY_EQUAL), (0xBC, KeyCode::KEY_COMMA),
    (0xBD, KeyCode::KEY_MINUS), (0xBE, KeyCode::KEY_DOT), (0xBF, KeyCode::KEY_SLASH),
    (0xC0, KeyCode::KEY_GRAVE), (0xDB, KeyCode::KEY_LEFTBRACE), (0xDC, KeyCode::KEY_BACKSLASH),
    (0xDD, KeyCode::KEY_RIGHTBRACE), (0xDE, KeyCode::KEY_APOSTROPHE), (0xE2, KeyCode::KEY_102ND),
];

pub struct Keyboard(VirtualDevice);

impl Keyboard {
    pub fn create() -> io::Result<Keyboard> {
        let keys = KEYS.iter().map(|(_, code)| *code);
        let name = name_device("Keyboard passthrough");
        let device = start_device(&name)?
            .with_keys(&AttributeSet::from_iter(keys))?
            .build()?;
        Ok(Keyboard(device))
    }

    pub fn press(&mut self, virtual_key: u16, release: bool) {
        if let Some((_, code)) = KEYS.iter().find(|(key, _)| *key == virtual_key) {
            emit(&mut self.0, &[key(*code, !release)]);
        }
    }
}

pub struct TouchDevice {
    device: VirtualDevice,
    /// The pointer on each multi-touch slot
    slots: [Option<u32>; 16],
}

impl TouchDevice {
    pub fn create() -> io::Result<TouchDevice> {
        let range = |minimum, maximum| AbsInfo::new(0, minimum, maximum, 0, 0, 0);
        let name = name_device("Touch passthrough");
        let device = start_device(&name)?
            .with_keys(&AttributeSet::from_iter([KeyCode::BTN_TOUCH]))?
            // https://docs.kernel.org/input/event-codes.html#touchscreens
            .with_properties(&AttributeSet::from_iter([PropType::DIRECT]))?;
        let device = add_axes(
            device,
            &[
                (Axis::ABS_MT_SLOT, range(0, 15)),
                (Axis::ABS_X, range(0, SCREEN_WIDTH)),
                (Axis::ABS_MT_POSITION_X, range(0, SCREEN_WIDTH)),
                (Axis::ABS_Y, range(0, SCREEN_HEIGHT)),
                (Axis::ABS_MT_POSITION_Y, range(0, SCREEN_HEIGHT)),
                (Axis::ABS_MT_TRACKING_ID, range(0, 65535)),
                (Axis::ABS_PRESSURE, range(0, 253)),
                (Axis::ABS_MT_PRESSURE, range(0, 253)),
                (Axis::ABS_MT_ORIENTATION, range(-90, 90)),
            ],
        )?
        .build()?;
        Ok(TouchDevice {
            device,
            slots: [None; 16],
        })
    }

    /// The name of the device's node in /dev/input
    pub fn get_node(&mut self) -> Option<String> {
        let path = self.device.enumerate_dev_nodes_blocking().ok()?.next()?;
        Some(path.ok()?.file_name()?.to_str()?.to_owned())
    }

    pub fn place(&mut self, contact: &Contact) {
        let find = |wanted| self.slots.iter().position(|pointer| *pointer == wanted);
        let Some(slot) = find(Some(contact.pointer_id)).or_else(|| find(None)) else {
            return;
        };
        let is_new = self.slots[slot].replace(contact.pointer_id).is_none();

        // From 0..360 to -90..90 relative to the Y axis
        let mut angle = i32::from(contact.rotation);
        if angle > 90 && angle < 270 {
            angle = 180 - angle;
        }
        if angle > 90 {
            angle -= 360;
        } else if angle < -90 {
            angle += 360;
        }
        let x = (SCREEN_WIDTH as f32 * contact.x).round() as i32;
        let y = (SCREEN_HEIGHT as f32 * contact.y).round() as i32;
        let pressure = (contact.pressure * 253.0).round() as i32;

        let mut events = vec![axis(Axis::ABS_MT_SLOT, slot as i32)];
        if is_new {
            events.push(axis(Axis::ABS_MT_TRACKING_ID, slot as i32));
        }
        events.extend([
            axis(Axis::ABS_X, x),
            axis(Axis::ABS_MT_POSITION_X, x),
            axis(Axis::ABS_Y, y),
            axis(Axis::ABS_MT_POSITION_Y, y),
            axis(Axis::ABS_PRESSURE, pressure),
            axis(Axis::ABS_MT_PRESSURE, pressure),
            axis(Axis::ABS_MT_ORIENTATION, angle.clamp(-90, 90)),
        ]);
        emit(&mut self.device, &events);
    }

    pub fn release(&mut self, pointer_id: u32) {
        if let Some(slot) = self.slots.iter().position(|p| *p == Some(pointer_id)) {
            self.slots[slot] = None;
            emit(
                &mut self.device,
                &[
                    axis(Axis::ABS_MT_SLOT, slot as i32),
                    axis(Axis::ABS_MT_TRACKING_ID, -1),
                ],
            );
        }
    }

    pub fn release_all(&mut self) {
        for pointer_id in self.slots.into_iter().flatten() {
            self.release(pointer_id);
        }
    }
}

pub struct Pen {
    device: VirtualDevice,
    tool: Option<KeyCode>,
}

impl Pen {
    pub fn create() -> io::Result<Pen> {
        let name = name_device("Pen passthrough");
        let device = start_device(&name)?
            .with_keys(&AttributeSet::from_iter([
                KeyCode::BTN_TOUCH,
                KeyCode::BTN_STYLUS,
                KeyCode::BTN_STYLUS2,
                BTN_STYLUS3,
                KeyCode::BTN_TOOL_PEN,
                KeyCode::BTN_TOOL_RUBBER,
                KeyCode::BTN_TOOL_BRUSH,
                KeyCode::BTN_TOOL_PENCIL,
                KeyCode::BTN_TOOL_AIRBRUSH,
            ]))?
            // https://docs.kernel.org/input/event-codes.html#tablets
            .with_properties(&AttributeSet::from_iter([
                PropType::POINTER,
                PropType::DIRECT,
            ]))?;
        let device = add_axes(
            device,
            &[
                (Axis::ABS_X, AbsInfo::new(0, 0, SCREEN_WIDTH, 1, 0, 28)),
                (Axis::ABS_Y, AbsInfo::new(0, 0, SCREEN_HEIGHT, 1, 0, 28)),
                (Axis::ABS_PRESSURE, AbsInfo::new(0, 0, 4096, 0, 0, 0)),
                (Axis::ABS_DISTANCE, AbsInfo::new(0, 0, 1024, 0, 0, 0)),
                // The resolution is in units per radian
                (Axis::ABS_TILT_X, AbsInfo::new(0, -90, 90, 0, 0, 28)),
                (Axis::ABS_TILT_Y, AbsInfo::new(0, -90, 90, 0, 0, 28)),
            ],
        )?
        .build()?;
        Ok(Pen { device, tool: None })
    }

    pub fn place(&mut self, pen: &Contact) {
        const TILT_UNKNOWN: u8 = 0xFF;
        let is_pressed = |button| pen.pen_buttons & button != 0;
        let mut events = vec![
            key(KeyCode::BTN_STYLUS, is_pressed(1)),
            key(KeyCode::BTN_STYLUS2, is_pressed(2)),
            key(BTN_STYLUS3, is_pressed(4)),
        ];
        let tool = match pen.tool_type {
            1 => Some(KeyCode::BTN_TOOL_PEN),
            2 => Some(KeyCode::BTN_TOOL_RUBBER),
            _ => self.tool,
        };
        if tool != self.tool {
            events.extend(tool.map(|tool| key(tool, true)));
            events.extend(self.tool.map(|tool| key(tool, false)));
            self.tool = tool;
        }

        let scale = |value: f32, size: i32| (size as f32 * value).round() as i32;
        let (pressure, distance) = if matches!(pen.event_type, TOUCH_DOWN | TOUCH_MOVE) {
            (scale(pen.pressure, 4096), 0)
        } else {
            (0, scale(pen.pressure, 1024))
        };
        // From the rotation in the screen's plane and the angle to its normal
        let (tilt_x, tilt_y) =
            if pen.tilt == TILT_UNKNOWN || pen.rotation == super::ROTATION_UNKNOWN {
                (0.0, 0.0)
            } else {
                let rotation = -f32::from(pen.rotation).to_radians();
                let (r, z) = f32::from(pen.tilt).to_radians().sin_cos();
                ((rotation.sin() * r).atan2(z), (rotation.cos() * r).atan2(z))
            };
        let limit_tilt = |tilt: f32| {
            let limit = std::f32::consts::FRAC_PI_2;
            (tilt.clamp(-limit, limit) * 28.0).round() as i32
        };
        events.extend([
            axis(Axis::ABS_X, scale(pen.x, SCREEN_WIDTH)),
            axis(Axis::ABS_Y, scale(pen.y, SCREEN_HEIGHT)),
            axis(Axis::ABS_PRESSURE, pressure),
            axis(Axis::ABS_DISTANCE, distance),
            axis(Axis::ABS_TILT_X, limit_tilt(tilt_x)),
            axis(Axis::ABS_TILT_Y, limit_tilt(tilt_y)),
        ]);
        emit(&mut self.device, &events);
    }
}

/// An Xbox One or a Switch Pro controller
pub struct Joypad {
    device: Arc<Mutex<VirtualDevice>>,
    is_switch: bool,
    _worker: Worker,
}

impl Joypad {
    pub fn create(is_switch: bool, controller: u16, queue: Queue) -> io::Result<Joypad> {
        let (name, id) = if is_switch {
            // https://github.com/torvalds/linux/blob/master/drivers/hid/hid-ids.h#L981
            (
                "Sunshine Nintendo (virtual) pad",
                InputId::new(BusType::BUS_USB, 0x057E, 0x2009, 0x8111),
            )
        } else {
            // https://github.com/torvalds/linux/blob/master/drivers/input/joystick/xpad.c#L147
            (
                "Sunshine X-Box One (virtual) pad",
                InputId::new(BusType::BUS_USB, 0x045E, 0x02EA, 0x0408),
            )
        };
        let mut keys = AttributeSet::from_iter([
            KeyCode::BTN_WEST,
            KeyCode::BTN_EAST,
            KeyCode::BTN_NORTH,
            KeyCode::BTN_SOUTH,
            KeyCode::BTN_THUMBL,
            KeyCode::BTN_THUMBR,
            KeyCode::BTN_TR,
            KeyCode::BTN_TL,
            KeyCode::BTN_SELECT,
            KeyCode::BTN_MODE,
            KeyCode::BTN_START,
        ]);
        let hat = AbsInfo::new(0, -1, 1, 0, 0, 0);
        let mut axes = vec![(Axis::ABS_HAT0X, hat), (Axis::ABS_HAT0Y, hat)];
        // https://github.com/games-on-whales/wolf/issues/56
        let (fuzz, flat) = if is_switch { (250, 500) } else { (16, 128) };
        let stick = AbsInfo::new(0, -32768, 32767, fuzz, flat, 0);
        axes.extend([Axis::ABS_X, Axis::ABS_Y, Axis::ABS_RX, Axis::ABS_RY].map(|a| (a, stick)));
        if is_switch {
            for code in [KeyCode::BTN_TL2, KeyCode::BTN_TR2, KeyCode::BTN_Z] {
                keys.insert(code);
            }
        } else {
            let trigger = AbsInfo::new(0, 0, 255, 0, 0, 0);
            axes.extend([(Axis::ABS_Z, trigger), (Axis::ABS_RZ, trigger)]);
        }

        let name = name_device(name);
        let device = start_device(&name)?
            .input_id(id)
            .with_keys(&keys)?
            .with_ff(&AttributeSet::from_iter([
                FFEffectCode::FF_RUMBLE,
                FFEffectCode::FF_CONSTANT,
                FFEffectCode::FF_PERIODIC,
                FFEffectCode::FF_SINE,
                FFEffectCode::FF_RAMP,
                FFEffectCode::FF_GAIN,
            ]))?
            .with_ff_effects_max(10);
        let device = Arc::new(Mutex::new(add_axes(device, &axes)?.build()?));
        let worker = {
            let device = device.clone();
            let readable = device.lock().unwrap().as_fd().try_clone_to_owned()?;
            Worker::spawn(move |stop| {
                receive_rumble(&device, readable.as_fd(), &stop, &queue, controller);
            })?
        };
        Ok(Joypad {
            device,
            is_switch,
            _worker: worker,
        })
    }

    pub fn update(&self, state: &GamepadState) {
        let is_pressed = |button| state.buttons & button != 0;
        let get_direction = |negative, positive| {
            if is_pressed(negative) {
                -1
            } else {
                i32::from(is_pressed(positive))
            }
        };
        // Labels swap places between the controllers, positions are what the kernel names
        let (south, east) = if self.is_switch {
            (buttons::B, buttons::A)
        } else {
            (buttons::A, buttons::B)
        };
        let mut events = vec![
            axis(
                Axis::ABS_HAT0Y,
                get_direction(buttons::DPAD_UP, buttons::DPAD_DOWN),
            ),
            axis(
                Axis::ABS_HAT0X,
                get_direction(buttons::DPAD_LEFT, buttons::DPAD_RIGHT),
            ),
            key(KeyCode::BTN_START, is_pressed(buttons::START)),
            key(KeyCode::BTN_SELECT, is_pressed(buttons::BACK)),
            key(KeyCode::BTN_THUMBL, is_pressed(buttons::LEFT_STICK)),
            key(KeyCode::BTN_THUMBR, is_pressed(buttons::RIGHT_STICK)),
            key(KeyCode::BTN_TL, is_pressed(buttons::LEFT_SHOULDER)),
            key(KeyCode::BTN_TR, is_pressed(buttons::RIGHT_SHOULDER)),
            key(KeyCode::BTN_MODE, is_pressed(buttons::HOME)),
            key(KeyCode::BTN_SOUTH, is_pressed(south)),
            key(KeyCode::BTN_EAST, is_pressed(east)),
            key(KeyCode::BTN_NORTH, is_pressed(buttons::X)),
            key(KeyCode::BTN_WEST, is_pressed(buttons::Y)),
            axis(Axis::ABS_X, state.left_stick_x),
            axis(Axis::ABS_Y, -i32::from(state.left_stick_y)),
            axis(Axis::ABS_RX, state.right_stick_x),
            axis(Axis::ABS_RY, -i32::from(state.right_stick_y)),
        ];
        if self.is_switch {
            events.extend([
                key(KeyCode::BTN_Z, is_pressed(buttons::MISC)),
                key(KeyCode::BTN_TL2, state.left_trigger > 0),
                key(KeyCode::BTN_TR2, state.right_trigger > 0),
            ]);
        } else {
            events.extend([
                axis(Axis::ABS_Z, state.left_trigger),
                axis(Axis::ABS_RZ, state.right_trigger),
            ]);
        }
        emit(&mut self.device.lock().unwrap(), &events);
    }
}

/// An uploaded force feedback effect, with times in ms
struct Effect {
    /// None unless it plays
    start: Option<Instant>,
    delay: Duration,
    length: i64,
    /// The levels it starts and ends with, of the weak and the strong motor
    levels: [(i64, i64); 2],
    envelope: Option<libc::ff_envelope>,
}

impl Effect {
    fn new(data: &libc::ff_effect, start: Option<Instant>) -> Effect {
        // They share the union, whose fields take any value
        let parameters = &raw const data.u;
        let repeat =
            |level: i16| [(i64::from(level.unsigned_abs()), level.unsigned_abs().into()); 2];
        let (levels, envelope) = match FFEffectCode(data.type_) {
            FFEffectCode::FF_CONSTANT => {
                let constant = unsafe { parameters.cast::<libc::ff_constant_effect>().read() };
                (repeat(constant.level), Some(constant.envelope))
            }
            FFEffectCode::FF_PERIODIC => {
                let periodic = unsafe { parameters.cast::<libc::ff_periodic_effect>().read() };
                (repeat(periodic.magnitude), Some(periodic.envelope))
            }
            FFEffectCode::FF_RAMP => {
                let ramp = unsafe { parameters.cast::<libc::ff_ramp_effect>().read() };
                let [from, to] =
                    [ramp.start_level, ramp.end_level].map(|l| l.unsigned_abs().into());
                ([(from, to); 2], Some(ramp.envelope))
            }
            FFEffectCode::FF_RUMBLE => {
                let rumble = unsafe { parameters.cast::<libc::ff_rumble_effect>().read() };
                let levels = [rumble.weak_magnitude, rumble.strong_magnitude];
                (levels.map(|m| (m.into(), m.into())), None)
            }
            _ => ([(0, 0); 2], None),
        };
        Effect {
            start,
            // Values above 32767 ms should not be used
            delay: Duration::from_millis(data.replay.delay.min(32767).into()),
            length: data.replay.length.min(32767).into(),
            levels,
            envelope,
        }
    }

    fn is_over(&self, now: Instant) -> bool {
        self.start
            .is_none_or(|start| now >= start + Duration::from_millis(self.length as u64))
    }

    fn get_levels(&self, now: Instant) -> [i64; 2] {
        let Some(elapsed) = self
            .start
            .filter(|_| !self.is_over(now))
            .and_then(|start| now.checked_duration_since(start))
        else {
            return [0; 2];
        };
        let elapsed = elapsed.as_millis() as i64;
        self.levels.map(|(from, to)| {
            let level = from + (to - from) * elapsed / self.length;
            let blend = |target: u16, time: i64, length: u16| {
                let length = i64::from(length);
                (i64::from(target) * time + level * (length - time)) / length
            };
            match self.envelope {
                Some(e) if elapsed < e.attack_length.into() => {
                    blend(e.attack_level, elapsed, e.attack_length)
                }
                Some(e) if self.length - elapsed < e.fade_length.into() => {
                    let time = i64::from(e.fade_length) - (self.length - elapsed);
                    blend(e.fade_level, time, e.fade_length)
                }
                _ => level,
            }
        })
    }
}

/// Lets the game go on, which waits for the answer for up to 30 s
fn accept_upload(device: BorrowedFd, request_id: u32) -> io::Result<libc::ff_effect> {
    const BEGIN: rustix::ioctl::Opcode = opcode::read_write::<libc::uinput_ff_upload>(b'U', 200);
    const END: rustix::ioctl::Opcode = opcode::write::<libc::uinput_ff_upload>(b'U', 201);
    let mut request: libc::uinput_ff_upload = unsafe { mem::zeroed() };
    request.request_id = request_id;
    let begun = unsafe { ioctl(device, Updater::<BEGIN, _>::new(&mut request)) };
    request.retval = begun.map_or_else(|e| -e.raw_os_error(), |()| 0);
    unsafe { ioctl(device, Setter::<END, _>::new(request)) }?;
    begun?;
    Ok(request.effect)
}

/// The id of the erased effect
fn accept_erase(device: BorrowedFd, request_id: u32) -> io::Result<u32> {
    const BEGIN: rustix::ioctl::Opcode = opcode::read_write::<libc::uinput_ff_erase>(b'U', 202);
    const END: rustix::ioctl::Opcode = opcode::write::<libc::uinput_ff_erase>(b'U', 203);
    let mut request: libc::uinput_ff_erase = unsafe { mem::zeroed() };
    request.request_id = request_id;
    let begun = unsafe { ioctl(device, Updater::<BEGIN, _>::new(&mut request)) };
    request.retval = begun.map_or_else(|e| -e.raw_os_error(), |()| 0);
    unsafe { ioctl(device, Setter::<END, _>::new(request)) }?;
    begun?;
    Ok(request.effect_id)
}

/// Plays the force feedback effects of games on the client's controller
fn receive_rumble(
    device: &Mutex<VirtualDevice>,
    readable: BorrowedFd,
    stop: &PipeReader,
    queue: &Queue,
    controller: u16,
) {
    let mut effects = HashMap::<u16, Effect>::new();
    let mut gain = 0xFFFF;
    let mut last = [0; 2];
    loop {
        let now = Instant::now();
        let is_playing = effects.values().any(|effect| !effect.is_over(now));
        // Effects end and change by themselves
        let timeout = (is_playing || last != [0; 2]).then_some(Timespec {
            tv_sec: 0,
            tv_nsec: 20_000_000,
        });
        let mut fds = [
            PollFd::new(&readable, PollFlags::IN),
            PollFd::new(stop, PollFlags::IN),
        ];
        match poll(&mut fds, timeout.as_ref()) {
            Err(Errno::INTR) => continue,
            Err(e) => {
                warn!("Couldn't wait for a controller's force feedback: {e}");
                return;
            }
            Ok(_) => {}
        }
        if !fds[1].revents().is_empty() {
            return;
        }
        let ready = fds[0].revents();
        if ready.contains(PollFlags::IN) {
            let mut device = device.lock().unwrap();
            let events: Vec<_> = match device.fetch_events() {
                Ok(events) => events.collect(),
                Err(e) => {
                    warn!("Couldn't read a controller's force feedback: {e}");
                    return;
                }
            };
            for event in events {
                match event.destructure() {
                    EventSummary::UInput(_, UInputCode::UI_FF_UPLOAD, request) => {
                        match accept_upload(readable, request as u32) {
                            Ok(data) => {
                                let id = data.id as u16;
                                let now = Instant::now();
                                let start = effects
                                    .get(&id)
                                    .filter(|effect| !effect.is_over(now))
                                    .and_then(|effect| effect.start);
                                effects.insert(id, Effect::new(&data, start));
                            }
                            Err(e) => warn!("Couldn't take a force feedback effect: {e}"),
                        }
                    }
                    EventSummary::UInput(_, UInputCode::UI_FF_ERASE, request) => {
                        match accept_erase(readable, request as u32) {
                            Ok(id) => {
                                effects.remove(&(id as u16));
                            }
                            Err(e) => warn!("Couldn't erase a force feedback effect: {e}"),
                        }
                    }
                    EventSummary::ForceFeedback(_, FFEffectCode::FF_GAIN, value) => {
                        gain = i64::from(value).clamp(0, 0xFFFF);
                    }
                    EventSummary::ForceFeedback(_, FFEffectCode(id), value) => {
                        if let Some(effect) = effects.get_mut(&id) {
                            effect.start = (value != 0).then(|| Instant::now() + effect.delay);
                        }
                    }
                    _ => {}
                }
            }
        } else if !ready.is_empty() {
            return;
        }

        let now = Instant::now();
        let mut levels = [0; 2];
        for effect in effects.values() {
            for (sum, level) in levels.iter_mut().zip(effect.get_levels(now)) {
                *sum += level;
            }
        }
        let levels = levels.map(|level| (level * gain / 0xFFFF).min(0xFFFF) as u16);
        let [weak, strong] = levels;
        let rumble = Message::Rumble {
            low: strong,
            high: weak,
        };
        if levels != last && queue.raise(controller, &rumble) {
            last = levels;
        }
    }
}
