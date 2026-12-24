//! Xbox 360 and DualShock 4 controllers on ViGEmBus

use std::os::windows::io::OwnedHandle;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use log::{debug, error, info, trace, warn};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE,
    WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED,
    FILE_FLAG_WRITE_THROUGH, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::{GUID, Result as WindowsResult};

use super::device::{READ_ACCESS, WRITE_ACCESS, list_interfaces, make_control_code};
use super::feedback::{Message, Queue};
use super::gamepad::{self, MotionKind, Touch, buttons};
use super::injector::with_injector;
use super::{GAMEPADS, GamepadState, TOKENS, TOUCH_CANCEL_ALL, schedule};
use crate::win::{borrow, own};

const BUS_NOT_FOUND: u32 = 0xE000_0001;
const NO_FREE_SLOT: u32 = 0xE000_0002;
const INVALID_TARGET: u32 = 0xE000_0003;
const REMOVAL_FAILED: u32 = 0xE000_0004;
const BUS_VERSION_MISMATCH: u32 = 0xE000_0008;
const BUS_ACCESS_FAILED: u32 = 0xE000_0009;
const NOT_SUPPORTED: u32 = 0xE000_0016;

const PLUG_IN: u32 = 0x801;
const UNPLUG: u32 = 0x802;
const CHECK_VERSION: u32 = 0x803;
const WAIT_READY: u32 = 0x804;
const XBOX_NOTIFY: u32 = 0xA01;
const XBOX_SUBMIT: u32 = 0xA02;
const DS4_SUBMIT: u32 = 0xA03;
const DS4_NOTIFY: u32 = 0xA04;

const KEEPALIVE_INTERVAL: Duration = Duration::from_millis(100);
const EARTH_GRAVITY: f32 = 9.80665;

struct Bus(OwnedHandle);

impl Bus {
    fn connect() -> Result<Bus, u32> {
        let mut error = BUS_NOT_FOUND;
        for path in list_interfaces(&GUID::from_u128(0x96E42B22_F5E9_42F8_B043_ED0F932F014F)) {
            let device = unsafe {
                CreateFileW(
                    &path,
                    (GENERIC_READ | GENERIC_WRITE).0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL
                        | FILE_FLAG_NO_BUFFERING
                        | FILE_FLAG_WRITE_THROUGH
                        | FILE_FLAG_OVERLAPPED,
                    None,
                )
            };
            let Ok(device) = device else {
                error = BUS_ACCESS_FAILED;
                continue;
            };
            let bus = Bus(own(device));
            if bus.control(CHECK_VERSION, 1, &mut []).is_ok() {
                return Ok(bus);
            }
            error = BUS_VERSION_MISMATCH;
        }
        Err(error)
    }

    /// Sends the size, the serial number and the payload, which a notification request overwrites
    fn control(&self, function: u32, serial: u32, payload: &mut [u8]) -> WindowsResult<()> {
        self.control_until(function, serial, payload, None)
    }

    /// Cancels the request once the event is set
    fn control_until(
        &self,
        function: u32,
        serial: u32,
        payload: &mut [u8],
        canceled: Option<&OwnedHandle>,
    ) -> WindowsResult<()> {
        const FILE_DEVICE_BUS_EXTENDER: u32 = 0x2A;
        let access = if function == XBOX_NOTIFY {
            READ_ACCESS | WRITE_ACCESS
        } else {
            WRITE_ACCESS
        };
        let size = 8 + payload.len() as u32;
        let mut buffer = [&size.to_le_bytes()[..], &serial.to_le_bytes(), payload].concat();
        let is_notification = matches!(function, XBOX_NOTIFY | DS4_NOTIFY);
        let event = own(unsafe { CreateEventW(None, true, false, None) }?);
        let mut overlapped = OVERLAPPED {
            hEvent: borrow(&event),
            ..Default::default()
        };
        let mut transferred = 0;
        let data = buffer.as_mut_ptr();
        unsafe {
            DeviceIoControl(
                borrow(&self.0),
                make_control_code(FILE_DEVICE_BUS_EXTENDER, function, access),
                Some(data.cast_const().cast()),
                size,
                is_notification.then_some(data.cast()),
                if is_notification { size } else { 0 },
                Some(&mut transferred),
                Some(&mut overlapped),
            )
            .or_else(|e| {
                if e.code() == ERROR_IO_PENDING.to_hresult() {
                    Ok(())
                } else {
                    Err(e)
                }
            })?;
            if let Some(canceled) = canceled {
                let events = [borrow(&event), borrow(canceled)];
                if WaitForMultipleObjects(&events, false, INFINITE) != WAIT_OBJECT_0 {
                    let _ = CancelIoEx(borrow(&self.0), Some(&overlapped));
                }
            }
            GetOverlappedResult(borrow(&self.0), &overlapped, &mut transferred, true)?;
        }
        payload.copy_from_slice(&buffer[8..]);
        Ok(())
    }
}

enum Report {
    /// XUSB_REPORT
    Xbox([u8; 12]),
    Ds4(Box<Ds4>),
}

struct Ds4 {
    /// DS4_REPORT_EX, the USB input report without its ID
    report: [u8; 63],
    contacts: [Option<u32>; 2],
    last_sent: Instant,
    last_gyro: Instant,
    motion_requested: Instant,
    keepalive_scheduled: bool,
}

struct Target {
    /// Tells a later controller in the slot from this one
    token: u64,
    serial: u32,
    controller: u16,
    queue: Queue,
    report: Report,
    /// An event, set on removal
    removed: Arc<OwnedHandle>,
    has_rumbled: bool,
    last_rumble: Option<Message>,
    last_led: Option<Message>,
}

pub struct Vigem {
    pub available: bool,
    bus: Option<Arc<Bus>>,
    targets: [Option<Target>; GAMEPADS],
}

impl Vigem {
    pub fn new(has_other_driver: bool) -> Vigem {
        let available = Bus::connect().is_ok();
        if !available {
            if has_other_driver {
                info!(
                    "ViGEmBus is not installed; the Vibeshine virtual gamepad driver is available."
                );
            } else {
                warn!(
                    "ViGEmBus is not installed or running; gamepad emulation will be unavailable until installed."
                );
            }
        }
        Vigem {
            available,
            bus: None,
            targets: Default::default(),
        }
    }

    pub fn create_gamepad(
        &mut self,
        id: usize,
        controller: u16,
        is_ds4: bool,
        queue: Queue,
    ) -> bool {
        let bus = if let Some(bus) = &self.bus {
            bus.clone()
        } else {
            debug!("Connecting to ViGEmBus driver");
            match Bus::connect() {
                Ok(bus) => self.bus.insert(Arc::new(bus)).clone(),
                Err(e) => {
                    warn!("Couldn't setup connection to ViGEm for gamepad support [{e:08X}]");
                    return false;
                }
            }
        };
        let removed = match unsafe { CreateEventW(None, true, false, None) } {
            Ok(event) => event,
            Err(e) => {
                error!("Couldn't add Gamepad to ViGEm connection: {e}");
                self.disconnect_unused();
                return false;
            }
        };
        let report = if is_ds4 {
            request_motion(&queue, controller);
            Report::Ds4(Box::new(Ds4::new()))
        } else {
            Report::Xbox([0; 12])
        };

        let (kind, vendor, product) = if is_ds4 {
            (2u32, 0x054Cu16, 0x05C4u16)
        } else {
            (0, 0x045E, 0x028E)
        };
        let mut request = [0; 8];
        request[..4].copy_from_slice(&kind.to_le_bytes());
        request[4..6].copy_from_slice(&vendor.to_le_bytes());
        request[6..].copy_from_slice(&product.to_le_bytes());
        let Some(serial) =
            (1..=0xFFFF).find(|serial| bus.control(PLUG_IN, *serial, &mut request).is_ok())
        else {
            error!("Couldn't add Gamepad to ViGEm connection [{NO_FREE_SLOT:08X}]");
            self.disconnect_unused();
            return false;
        };
        // Drivers before 1.17 don't know the request, and a slow device still comes up later
        let _ = bus.control(WAIT_READY, serial, &mut []);

        let target = Target {
            token: TOKENS.fetch_add(1, Ordering::Relaxed),
            serial,
            controller,
            queue,
            report,
            removed: Arc::new(own(removed)),
            has_rumbled: false,
            last_rumble: None,
            last_led: None,
        };
        let (token, removed) = (target.token, target.removed.clone());
        thread::spawn(move || receive_feedback(&bus, serial, is_ds4, id, token, &removed));
        self.targets[id] = Some(target);
        true
    }

    pub fn remove_gamepad(&mut self, id: usize) {
        if let (Some(bus), Some(target)) = (&self.bus, self.targets[id].take()) {
            let _ = unsafe { SetEvent(borrow(&target.removed)) };
            if bus.control(UNPLUG, target.serial, &mut []).is_err() {
                warn!("Couldn't detach gamepad from ViGEm [{REMOVAL_FAILED:08X}]");
            }
        }
        self.disconnect_unused();
    }

    fn disconnect_unused(&mut self) {
        if self.targets.iter().all(Option::is_none) && self.bus.take().is_some() {
            debug!("Disconnecting from ViGEmBus driver");
        }
    }

    pub fn update_gamepad(&mut self, id: usize, state: &GamepadState, back_is_touchpad: bool) {
        let (Some(bus), Some(target)) = (&self.bus, &mut self.targets[id]) else {
            return;
        };
        match &mut target.report {
            Report::Xbox(report) => {
                *report = encode_xbox(state);
                let sent = bus.control(XBOX_SUBMIT, target.serial, report);
                if sent.is_err_and(|e| e.code() == ERROR_ACCESS_DENIED.to_hresult()) {
                    warn!("Couldn't send gamepad input to ViGEm [{INVALID_TARGET:08X}]");
                }
            }
            Report::Ds4(ds4) => {
                ds4.set_state(state, back_is_touchpad);
                target.send_ds4(bus, id);
            }
        }
    }

    /// Changes and sends the controller's report, if it is a DualShock 4 and the change succeeds
    fn change_ds4(&mut self, id: usize, change: impl FnOnce(&mut Ds4) -> bool) {
        if let (Some(bus), Some(target)) = (&self.bus, &mut self.targets[id])
            && let Report::Ds4(ds4) = &mut target.report
            && change(ds4)
        {
            target.send_ds4(bus, id);
        }
    }

    pub fn touch_gamepad(&mut self, id: usize, touch: &Touch) {
        self.change_ds4(id, |ds4| ds4.touch(touch));
    }

    pub fn move_gamepad(&mut self, id: usize, kind: MotionKind, motion: [f32; 3]) {
        self.change_ds4(id, |ds4| {
            if kind == MotionKind::Gyroscope {
                ds4.last_gyro = Instant::now();
            }
            ds4.set_motion(kind, motion);
            true
        });
    }

    pub fn report_battery(&mut self, id: usize, state: u8, percentage: u8) {
        self.change_ds4(id, |ds4| {
            ds4.set_battery(state, percentage);
            true
        });
    }

    fn keep_alive(&mut self, id: usize, token: u64) {
        let (Some(bus), Some(target)) = (&self.bus, &mut self.targets[id]) else {
            return;
        };
        if target.token != token {
            return;
        }
        let Report::Ds4(ds4) = &mut target.report else {
            return;
        };
        ds4.keepalive_scheduled = false;
        let elapsed = ds4.last_sent.elapsed();
        if elapsed < KEEPALIVE_INTERVAL {
            ds4.schedule_keepalive(id, token, KEEPALIVE_INTERVAL - elapsed);
        } else {
            target.send_ds4(bus, id);
        }
    }

    fn raise_feedback(&mut self, id: usize, token: u64, motors: [u8; 2], color: Option<[u8; 3]>) {
        let Some(target) = self.targets[id].as_mut().filter(|t| t.token == token) else {
            return;
        };
        if !std::mem::replace(&mut target.has_rumbled, true) {
            info!("ViGEm rumble output callback observed for gamepad slot {id}");
        }
        let [low, high] = motors.map(|motor| u16::from(motor) << 8);
        target.queue.raise_changed(
            target.controller,
            Message::Rumble { low, high },
            &mut target.last_rumble,
        );
        if let Some(color) = color {
            target.queue.raise_changed(
                target.controller,
                Message::Led(color),
                &mut target.last_led,
            );
        }
    }
}

impl Drop for Vigem {
    fn drop(&mut self) {
        for id in 0..GAMEPADS {
            if self.targets[id].is_some() {
                self.remove_gamepad(id);
            }
        }
    }
}

fn request_motion(queue: &Queue, controller: u16) {
    for kind in [gamepad::MOTION_ACCELEROMETER, gamepad::MOTION_GYROSCOPE] {
        queue.raise(controller, &Message::RequestMotion { kind, rate: 100 });
    }
}

/// Passes on what games set, until the controller is unplugged
fn receive_feedback(
    bus: &Bus,
    serial: u32,
    is_ds4: bool,
    id: usize,
    token: u64,
    removed: &OwnedHandle,
) {
    let function = if is_ds4 { DS4_NOTIFY } else { XBOX_NOTIFY };
    // XUSB_REQUEST_NOTIFICATION or DS4_REQUEST_NOTIFICATION, with their padding
    let mut output = vec![0; if is_ds4 { 8 } else { 4 }];
    loop {
        if let Err(e) = bus.control_until(function, serial, &mut output, Some(removed)) {
            if e.code() == ERROR_ACCESS_DENIED.to_hresult()
                || unsafe { WaitForSingleObject(borrow(removed), 10) } == WAIT_OBJECT_0
            {
                return;
            }
            continue;
        }
        let (motors, color) = if is_ds4 {
            let color = [output[2], output[3], output[4]];
            trace!(
                "largeMotor: {}\nsmallMotor: {}\nLED: {:02X} {:02X} {:02X}\n",
                output[1], output[0], color[0], color[1], color[2]
            );
            ([output[1], output[0]], Some(color))
        } else {
            trace!("largeMotor: {}\nsmallMotor: {}", output[0], output[1]);
            ([output[0], output[1]], None)
        };
        schedule(Duration::ZERO, move || {
            with_injector(|injector| injector.vigem.raise_feedback(id, token, motors, color));
        });
    }
}

impl Target {
    /// Some applications ignore reports without new timestamps
    fn send_ds4(&mut self, bus: &Bus, id: usize) {
        let Report::Ds4(ds4) = &mut self.report else {
            return;
        };
        let now = Instant::now();
        let gyro_age = now - ds4.last_gyro;
        if gyro_age > Duration::from_millis(750) {
            if ds4.report[12..18] != [0; 6] {
                ds4.set_motion(MotionKind::Gyroscope, [0.0; 3]);
            }
            if gyro_age > Duration::from_secs(2)
                && now - ds4.motion_requested > Duration::from_secs(5)
            {
                debug!(
                    "DS4 gyro stale for {}ms; re-requesting motion events from client",
                    gyro_age.as_millis()
                );
                request_motion(&self.queue, self.controller);
                ds4.motion_requested = now;
            }
        }

        // In units of 5.333 us
        let ticks = ((now - ds4.last_sent).as_nanos() / 5333) as u16;
        let timestamp = u16::from_le_bytes([ds4.report[9], ds4.report[10]]).wrapping_add(ticks);
        ds4.report[9..11].copy_from_slice(&timestamp.to_le_bytes());
        if let Err(e) = bus.control(DS4_SUBMIT, self.serial, &mut ds4.report) {
            let status = if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
                Some(INVALID_TARGET)
            } else if e.code() == ERROR_INVALID_PARAMETER.to_hresult() {
                Some(NOT_SUPPORTED)
            } else {
                None
            };
            if let Some(status) = status {
                warn!("Couldn't send gamepad input to ViGEm [{status:08X}]");
                return;
            }
        }
        ds4.last_sent = now;
        if !ds4.keepalive_scheduled {
            ds4.schedule_keepalive(id, self.token, KEEPALIVE_INTERVAL);
        }
    }
}

impl Ds4 {
    fn new() -> Ds4 {
        // https://github.com/ViGEm/ViGEmBus/blob/22835473d17fbf0c4d4bb2f2d42fd692b6e44df4/sys/Ds4Pdo.cpp#L153-L164
        let mut report = [0; 63];
        report[..4].fill(0x80);
        report[4] = 0x08;
        report[11] = 0xFF;
        // Wired and fully charged
        report[29] = 0x1A;
        report[32] = 1;
        for touch in report[33..60].chunks_exact_mut(9) {
            touch[1] = 0x80;
            touch[5] = 0x80;
        }
        let now = Instant::now();
        let mut ds4 = Ds4 {
            report,
            contacts: [None; 2],
            last_sent: now,
            last_gyro: now,
            motion_requested: now,
            keepalive_scheduled: false,
        };
        ds4.set_motion(MotionKind::Accelerometer, [0.0, EARTH_GRAVITY, 0.0]);
        ds4.set_motion(MotionKind::Gyroscope, [0.0; 3]);
        ds4
    }

    /// The 16-bit timestamp must not overflow between two reports
    fn schedule_keepalive(&mut self, id: usize, token: u64, delay: Duration) {
        self.keepalive_scheduled = true;
        schedule(delay, move || {
            with_injector(|injector| injector.vigem.keep_alive(id, token));
        });
    }

    fn set_state(&mut self, state: &GamepadState, back_is_touchpad: bool) {
        let is_pressed = |button| state.buttons & button != 0;
        let mut pressed = [
            (buttons::X, 4),
            (buttons::A, 5),
            (buttons::B, 6),
            (buttons::Y, 7),
            (buttons::LEFT_SHOULDER, 8),
            (buttons::RIGHT_SHOULDER, 9),
            (buttons::BACK, 12),
            (buttons::START, 13),
            (buttons::LEFT_STICK, 14),
            (buttons::RIGHT_STICK, 15),
        ]
        .iter()
        .fold(0u16, |all, (button, bit)| {
            all | u16::from(is_pressed(*button)) << bit
        });
        pressed |= u16::from(state.left_trigger > 0) << 10;
        pressed |= u16::from(state.right_trigger > 0) << 11;
        let (left, right) = (
            is_pressed(buttons::DPAD_LEFT),
            is_pressed(buttons::DPAD_RIGHT),
        );
        pressed |= if is_pressed(buttons::DPAD_UP) {
            match (right, left) {
                (true, _) => 1,
                (_, true) => 7,
                _ => 0,
            }
        } else if is_pressed(buttons::DPAD_DOWN) {
            match (right, left) {
                (true, _) => 3,
                (_, true) => 5,
                _ => 4,
            }
        } else {
            match (right, left) {
                (true, _) => 2,
                (_, true) => 6,
                _ => 8,
            }
        };
        // Xbox Series controllers have a share button in place of the touchpad's
        let touchpad = is_pressed(buttons::TOUCHPAD | buttons::MISC)
            || (back_is_touchpad && is_pressed(buttons::BACK));

        let to_horizontal = |value: i16| ((i32::from(value) + 32768) / 257) as u8;
        let to_vertical = |value: i16| match -(32766 + i32::from(value)) / 257 {
            0 => 0xFF,
            value => value as u8,
        };
        self.report[0] = to_horizontal(state.left_stick_x);
        self.report[1] = to_vertical(state.left_stick_y);
        self.report[2] = to_horizontal(state.right_stick_x);
        self.report[3] = to_vertical(state.right_stick_y);
        self.report[4..6].copy_from_slice(&pressed.to_le_bytes());
        self.report[6] = u8::from(is_pressed(buttons::HOME)) | u8::from(touchpad) << 1;
        self.report[7] = state.left_trigger;
        self.report[8] = state.right_trigger;
    }

    fn touch(&mut self, touch: &Touch) -> bool {
        const LIFTED: u8 = 0x80;
        // The touch counter, then per contact its tracking number and position
        let report = &mut self.report[33..42];
        let find = |contacts: &[Option<u32>; 2], wanted| contacts.iter().position(|c| *c == wanted);
        let contact = match touch.event_type {
            gamepad::TOUCH_DOWN => {
                let Some(contact) = find(&self.contacts, Some(touch.pointer_id))
                    .or_else(|| find(&self.contacts, None))
                else {
                    warn!("No more free pointer indices! Did the client miss an touch up event?");
                    return false;
                };
                self.contacts[contact] = Some(touch.pointer_id);
                let tracking = &mut report[1 + contact * 4];
                *tracking = (*tracking & !LIFTED).wrapping_add(1);
                Some(contact)
            }
            TOUCH_CANCEL_ALL => {
                self.contacts = [None; 2];
                report[1] |= LIFTED;
                report[5] |= LIFTED;
                None
            }
            event => {
                let Some(contact) = find(&self.contacts, Some(touch.pointer_id)) else {
                    warn!("Pointer ID not found! Did the client miss a touch down event?");
                    return false;
                };
                match event {
                    gamepad::TOUCH_UP | gamepad::TOUCH_CANCEL => {
                        self.contacts[contact] = None;
                        report[1 + contact * 4] |= LIFTED;
                    }
                    gamepad::TOUCH_MOVE => {}
                    _ => {
                        warn!("Unsupported touch event for gamepad: {event}");
                        return false;
                    }
                }
                Some(contact)
            }
        };
        report[0] = report[0].wrapping_add(1);
        if let Some(contact) = contact {
            // ViGEm's touchpad is 1920x943
            let (x, y) = ((touch.x * 1920.0) as u16, (touch.y * 943.0) as u16);
            report[2 + contact * 4..5 + contact * 4].copy_from_slice(&[
                x as u8,
                (x >> 8) as u8 & 0x0F | (y << 4) as u8,
                (y >> 4) as u8,
            ]);
        }
        true
    }

    /// In m/s^2 or degrees/s
    fn set_motion(&mut self, kind: MotionKind, motion: [f32; 3]) {
        // The bias and scale of the calibration data that ViGEmBus reports, per axis
        let (offset, limit, calibration) = match kind {
            MotionKind::Accelerometer => (
                18,
                200.0,
                [(-297.0, 1.010796), (-42.0, 1.014614), (-512.0, 1.024768)],
            ),
            MotionKind::Gyroscope => (
                12,
                4000.0,
                [(1.0, 0.977596), (0.0, 0.972370), (0.0, 0.971550)],
            ),
        };
        for (i, (value, (bias, scale))) in motion.into_iter().zip(calibration).enumerate() {
            let value = if value.is_finite() { value } else { 0.0f32 };
            let value = value.clamp(-limit, limit);
            let counts = match kind {
                MotionKind::Accelerometer => value / EARTH_GRAVITY * 8192.0,
                MotionKind::Gyroscope => value * 16.0,
            };
            let raw = ((counts.trunc() + bias) / scale) as i16;
            let offset = offset + i * 2;
            self.report[offset..offset + 2].copy_from_slice(&raw.to_le_bytes());
        }
    }

    /// https://github.com/torvalds/linux/blob/946c6b59c56dc6e7d8364a8959cb36bf6d10bc37/drivers/hid/hid-playstation.c#L2305-L2314
    fn set_battery(&mut self, state: u8, percentage: u8) {
        const PLUGGED_IN: u8 = 0x10;
        let mut status = self.report[29];
        match state {
            gamepad::BATTERY_CHARGING | gamepad::BATTERY_DISCHARGING => {
                if state == gamepad::BATTERY_CHARGING {
                    status |= PLUGGED_IN;
                } else {
                    status &= !PLUGGED_IN;
                }
                // Above 10 are special states. The level is overwritten below if it is known.
                if status & 0x0F > 0x0A {
                    status = status & 0xF0 | 0x05;
                }
            }
            gamepad::BATTERY_FULL => {
                status = 0x1B;
                self.report[11] = 0xFF;
            }
            gamepad::BATTERY_NOT_PRESENT | gamepad::BATTERY_NOT_CHARGING => status = 0x1F,
            _ => {}
        }
        if percentage != gamepad::BATTERY_PERCENTAGE_UNKNOWN {
            self.report[11] = (u32::from(percentage) * 255 / 100) as u8;
            if status & PLUGGED_IN != 0 && status & 0x0F <= 0x0A {
                status = status & 0xF0 | (percentage.saturating_add(5) / 10);
            }
        }
        self.report[29] = status;
    }
}

fn encode_xbox(state: &GamepadState) -> [u8; 12] {
    // The rest of the bits are the same
    let mut pressed = state.buttons as u16 & 0xF7FF;
    if state.buttons & buttons::MISC != 0 {
        pressed |= buttons::HOME as u16;
    }
    let mut report = [0; 12];
    report[..2].copy_from_slice(&pressed.to_le_bytes());
    report[2] = state.left_trigger;
    report[3] = state.right_trigger;
    for (axis, bytes) in [
        state.left_stick_x,
        state.left_stick_y,
        state.right_stick_x,
        state.right_stick_y,
    ]
    .iter()
    .zip(report[4..].chunks_exact_mut(2))
    {
        bytes.copy_from_slice(&axis.to_le_bytes());
    }
    report
}
