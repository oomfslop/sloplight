//! Virtual controllers, a keyboard and a mouse on Vibeshine's own gamepad driver

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};
use windows::Win32::Foundation::{
    ERROR_BUSY, ERROR_DEVICE_REMOVED, ERROR_INVALID_DATA, ERROR_NO_MORE_ITEMS, ERROR_NOT_SUPPORTED,
    ERROR_REVISION_MISMATCH, POINT,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use super::feedback::{Message, Queue};
use super::gamepad::{
    self, Arrival, Contacts, MotionKind, PadTouch, Touch, capabilities, get_pad_event,
    normalize_touch, to_milli,
};
use super::vhf_client::{self, Client};
use super::vhf_protocol::{
    Effects, Event, Feedback, Profile, describe_attributes, encode_attributes, encode_battery,
    encode_input, encode_motion, encode_touch, synthesize_rumble,
};
use super::{GAMEPADS, GamepadState, SteamAttributes};

const RETRY_INTERVAL: Duration = Duration::from_secs(1);

struct Slot {
    controller: u16,
    capabilities: u16,
    profile: Profile,
    queue: Queue,
    /// What the client need not repeat, as last sent, for the replacement of a removed device
    input: Option<Vec<u8>>,
    battery: Option<(u8, Vec<u8>)>,
    /// The last report with a level when the latest has none, with its original charging state
    battery_level: Option<Vec<u8>>,
    attributes: Option<Vec<u8>>,
    contacts: Contacts,
    submit_failed: bool,
    effects: Option<Effects>,
    /// Rumble that stands in for haptics: per side the magnitude, and when it falls silent
    haptics: [(u16, Option<Instant>); 2],
}

/// Limits the log to a line per controller at first, then every five seconds
#[derive(Default)]
struct PollSummary {
    started: Option<Instant>,
    latest: Option<PolledRumble>,
    raised: u32,
    deduplicated: u32,
    errors: u32,
    latest_error: u32,
}

struct PolledRumble {
    kind: u16,
    size: u16,
    controller: u16,
    low: u16,
    high: u16,
    raised: bool,
}

impl PollSummary {
    fn log(&mut self, id: usize) {
        if self
            .started
            .is_some_and(|started| started.elapsed() < Duration::from_secs(5))
        {
            return;
        }
        let observed = self.latest.is_some();
        let latest = self.latest.take().unwrap_or(PolledRumble {
            kind: 0,
            size: 0,
            controller: 0,
            low: 0,
            high: 0,
            raised: false,
        });
        debug!(
            "VHF feedback poll summary: driver_slot={id} has_rumble_observation={observed} event_type={} payload_bytes={} client_index={} low={} high={} outcome={} decoded={} raise_attempts={} deduplicated={} unavailable=0 poll_errors={} last_poll_error_status=[{:08X}]",
            latest.kind,
            latest.size,
            latest.controller,
            latest.low,
            latest.high,
            match (observed, latest.raised) {
                (false, _) => "none",
                (true, true) => "raise_attempted",
                (true, false) => "deduplicated",
            },
            self.raised + self.deduplicated,
            self.raised,
            self.deduplicated,
            self.errors,
            self.latest_error,
        );
        *self = PollSummary {
            started: Some(Instant::now()),
            ..PollSummary::default()
        };
    }
}

/// The driver's keyboard and mouse share the connection with the controllers. A failed event is
/// never sent again: it may have been delivered.
#[derive(Default)]
struct KeyboardMouse {
    owned: bool,
    faulted: bool,
    removal_confirmed: bool,
    /// Once the owning connection is lost, opening and removing a new device proves that the old
    /// one is gone
    needs_probe: bool,
    retry_at: Option<Instant>,
    /// 0 when the driver takes no absolute positions
    absolute_generation: u32,
    has_consumer_keys: bool,
    /// HID buttons whose effect on the desktop was not seen yet, and the pressed ones
    pending_buttons: u8,
    pressed_buttons: u8,
    pending_position: Option<POINT>,
}

struct State {
    client: Option<Client>,
    slots: [Option<Slot>; GAMEPADS],
    summaries: [PollSummary; GAMEPADS],
    keyboard_mouse: KeyboardMouse,
    /// The device was removed: the feedback thread creates it anew
    recovering: bool,
    recovery_retry_at: Option<Instant>,
    recovery_failure_logged: bool,
    stopping: bool,
}

pub struct Vhf {
    state: Arc<(Mutex<State>, Condvar)>,
    feedback_thread: Option<JoinHandle<()>>,
    pub available: bool,
}

impl Vhf {
    pub fn new() -> Vhf {
        Vhf {
            state: Arc::new((
                Mutex::new(State {
                    client: None,
                    slots: Default::default(),
                    summaries: Default::default(),
                    keyboard_mouse: KeyboardMouse::default(),
                    recovering: false,
                    recovery_retry_at: None,
                    recovery_failure_logged: false,
                    stopping: false,
                }),
                Condvar::new(),
            )),
            feedback_thread: None,
            available: probe(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.0.lock().unwrap()
    }

    pub fn open_keyboard_mouse(&self, automatic: bool) -> bool {
        let mut state = self.lock();
        let opened = state.open_keyboard_mouse();
        if let Err(e) = opened {
            if automatic {
                info!(
                    "Automatic keyboard/mouse input selected Windows SendInput; VHF is unavailable [{e:08X}]"
                );
            } else {
                warn!("VHF keyboard/mouse is unavailable [{e:08X}]; using Windows SendInput");
            }
            state.client = None;
            return false;
        }
        info!("VHF keyboard/mouse input enabled");
        true
    }

    /// Whether the keyboard and mouse failed and are removed for certain
    pub fn confirm_keyboard_mouse_removal(&self) -> bool {
        self.lock().confirm_keyboard_mouse_removal()
    }

    /// Sends an event elsewhere, unless the keyboard and mouse may still hold keys or buttons.
    /// Their state can't change meanwhile.
    pub fn send_elsewhere(&self, send: impl FnOnce()) -> bool {
        let state = self.lock();
        let keyboard_mouse = &state.keyboard_mouse;
        if state.recovering || (keyboard_mouse.faulted && !keyboard_mouse.removal_confirmed) {
            return false;
        }
        send();
        true
    }

    pub fn has_consumer_keys(&self) -> bool {
        let state = self.lock();
        state.keyboard_mouse.owned && state.keyboard_mouse.has_consumer_keys
    }

    pub fn press_key(&self, usage: u16, consumer: bool, pressed: bool) {
        let function = if consumer {
            vhf_client::CONSUMER
        } else {
            vhf_client::KEY
        };
        let [low, high] = usage.to_le_bytes();
        self.lock()
            .submit_keyboard_mouse(function, &[low, high, pressed.into(), 0]);
    }

    /// By the HID button: left, right, middle, back and forward are 1 to 5
    pub fn press_button(&self, button: u8, pressed: bool) {
        let mut state = self.lock();
        if !state.settle_mouse(true)
            || !state.submit_keyboard_mouse(vhf_client::BUTTON, &[button, pressed.into(), 0, 0])
        {
            return;
        }
        let mask = 1 << (button - 1);
        state.keyboard_mouse.pending_buttons |= mask;
        if pressed {
            state.keyboard_mouse.pressed_buttons |= mask;
        } else {
            state.keyboard_mouse.pressed_buttons &= !mask;
        }
    }

    /// With the wheels in whole detents
    pub fn move_mouse(&self, mut x: i32, mut y: i32, mut wheel: i32, mut pan: i32) {
        let mut state = self.lock();
        if !state.settle_mouse(true) {
            return;
        }
        while [x, y, wheel, pan] != [0; 4] {
            let part_x = x.clamp(-32768, 32767);
            let part_y = y.clamp(-32768, 32767);
            let part_wheel = wheel.clamp(-127, 127);
            let part_pan = pan.clamp(-127, 127);
            let [x0, x1] = (part_x as i16).to_le_bytes();
            let [y0, y1] = (part_y as i16).to_le_bytes();
            let event = [x0, x1, y0, y1, part_wheel as u8, part_pan as u8, 0, 0];
            if !state.submit_keyboard_mouse(vhf_client::RELATIVE, &event) {
                return;
            }
            x -= part_x;
            y -= part_y;
            wheel -= part_wheel;
            pan -= part_pan;
        }
    }

    /// Takes a position on the virtual desktop, normalized to 0..=65535. False if the working
    /// device can't reach it.
    pub fn move_mouse_to(&self, x: u16, y: u16) -> bool {
        let mut state = self.lock();
        // A failed device may still hold a button
        if state.keyboard_mouse.faulted || state.recovering || !state.settle_mouse(false) {
            return true;
        }
        let generation = state.keyboard_mouse.absolute_generation;
        if generation == 0 {
            return false;
        }
        let measure = |metric| unsafe { GetSystemMetrics(metric) };
        let (width, height) = (measure(SM_CXSCREEN), measure(SM_CYSCREEN));
        let (Some(x), Some(y)) = (
            map_to_primary(
                x,
                measure(SM_XVIRTUALSCREEN),
                measure(SM_CXVIRTUALSCREEN),
                width,
            ),
            map_to_primary(
                y,
                measure(SM_YVIRTUALSCREEN),
                measure(SM_CYVIRTUALSCREEN),
                height,
            ),
        ) else {
            return false;
        };
        let mut event = [0; 8];
        event[..2].copy_from_slice(&x.to_le_bytes());
        event[2..4].copy_from_slice(&y.to_le_bytes());
        event[4..].copy_from_slice(&generation.to_le_bytes());
        if state.submit_keyboard_mouse(vhf_client::ABSOLUTE, &event) {
            let scale = |value: u16, size: i32| (i64::from(value) * i64::from(size) / 65536) as i32;
            state.keyboard_mouse.pending_position = Some(POINT {
                x: scale(x, width),
                y: scale(y, height),
            });
        }
        true
    }

    /// Creates a controller, with the driver's choice of its kind unless given
    pub fn create_gamepad(
        &mut self,
        id: usize,
        arrival: &Arrival,
        desired: Option<Profile>,
        open_queue: impl FnOnce() -> Queue,
    ) -> bool {
        if !self.lock().create_gamepad(id, arrival, desired, open_queue) {
            return false;
        }
        if self.feedback_thread.is_none() {
            let state = self.state.clone();
            self.feedback_thread = Some(thread::spawn(move || poll_feedback(&state)));
        }
        self.state.1.notify_all();
        true
    }

    pub fn remove_gamepad(&self, id: usize) {
        let mut state = self.lock();
        let Some(slot) = state.slots[id].take() else {
            return;
        };
        if !state.recovering
            && let Some(client) = &state.client
        {
            log_counters(client, id, slot.profile);
            if let Err(e) = client.destroy_controller(id as u32) {
                state.recovering |= e == ERROR_DEVICE_REMOVED.0;
                warn!("Couldn't destroy VHF gamepad {id} [{e:08X}]");
            }
        }
        slot.queue.discard(slot.controller, |_| true);
        if state.has_gamepads() {
            return;
        }
        debug!("Disconnecting from the Vibeshine virtual gamepad driver");
        if !state.keyboard_mouse.owned {
            if state.keyboard_mouse.faulted && !state.keyboard_mouse.removal_confirmed {
                state.keyboard_mouse.needs_probe = true;
            }
            state.client = None;
        }
        state.recovering = false;
        state.recovery_retry_at = None;
        state.recovery_failure_logged = false;
    }

    pub fn update_gamepad(&self, id: usize, gamepad: &GamepadState) {
        let mut state = self.lock();
        let Some(slot) = &mut state.slots[id] else {
            return;
        };
        let request = encode_input(id as u32, gamepad, slot.profile, slot.capabilities);
        slot.input = Some(request.clone());
        let Some(result) = state.submit(vhf_client::INPUT, &request) else {
            return;
        };
        if let Some(slot) = &mut state.slots[id] {
            slot.log_failure("input", result);
            slot.submit_failed = result.is_err();
        }
    }

    pub fn touch_gamepad(&self, id: usize, touch: &Touch) {
        let mut state = self.lock();
        if state.recovering {
            return;
        }
        let Some(slot) = &mut state.slots[id] else {
            return;
        };
        if !slot.profile.has_touch() {
            return;
        }
        let Some(event) = get_pad_event(touch.event_type) else {
            debug!(
                "Unsupported touch event for VHF gamepad: {}",
                touch.event_type
            );
            return;
        };
        let mut x = touch.x;
        let contact = if slot.profile != Profile::SteamController {
            let contact = slot.contacts.assign(touch, event);
            if contact.is_none() && event == gamepad::TOUCH_DOWN {
                debug!("VHF gamepad {id} has no free touch contact");
            }
            contact
        } else if slot.capabilities & capabilities::DUAL_TOUCHPAD != 0 {
            // Each pad takes a single finger
            Some(u8::from(touch.touchpad != 0))
        } else {
            let contact = slot.contacts.assign_half(touch, event);
            x = (if contact == Some(1) { x - 0.5 } else { x } * 2.0).clamp(0.0, 1.0);
            contact
        };
        let Some(contact) = contact else { return };
        let request = encode_touch(
            id as u32,
            &PadTouch {
                contact,
                event,
                x: normalize_touch(x),
                y: normalize_touch(touch.y),
                pressure: normalize_touch(touch.pressure),
            },
        );
        if let Some(result) = state.submit(vhf_client::TOUCH, &request)
            && let Some(slot) = &mut state.slots[id]
        {
            slot.log_failure("touch", result);
        }
    }

    pub fn move_gamepad(&self, id: usize, kind: MotionKind, motion: [f32; 3]) {
        let mut state = self.lock();
        if state.slots[id]
            .as_ref()
            .is_some_and(|slot| slot.profile.has_motion())
        {
            let request = encode_motion(id as u32, kind, motion.map(to_milli));
            state.submit(vhf_client::MOTION, &request);
        }
    }

    pub fn report_battery(&self, id: usize, battery: u8, percentage: u8) {
        let mut state = self.lock();
        let Some(slot) = &mut state.slots[id] else {
            return;
        };
        if !slot.profile.has_motion() {
            return;
        }
        let request = encode_battery(id as u32, battery, percentage);
        let previous = slot.battery.replace((percentage, request.clone()));
        if percentage <= 100 {
            slot.battery_level = None;
        } else if let Some((0..=100, report)) = previous {
            slot.battery_level = Some(report);
        }
        state.submit(vhf_client::BATTERY, &request);
    }

    pub fn set_attributes(&self, id: usize, attributes: &SteamAttributes) {
        let mut state = self.lock();
        let Some(slot) = &mut state.slots[id] else {
            return;
        };
        if slot.profile != Profile::SteamController
            || slot.capabilities & capabilities::STEAM_ATTRIBUTES == 0
        {
            debug!(
                "VHF gamepad {id} ignores Steam Controller attributes: not a Steam Controller slot with LI_CCAP_STEAM_ATTRIBUTES"
            );
            return;
        }
        let request = encode_attributes(id as u32, attributes);
        slot.attributes = Some(request.clone());
        if state.recovering {
            return;
        }
        let Some(client) = &state.client else { return };
        let result = client.set_attributes(&request);
        state.observe(result);
        let description = describe_attributes(attributes);
        match result {
            Ok(()) => info!("VHF gamepad {id} (Steam Controller): {description}"),
            Err(e) if e == ERROR_REVISION_MISMATCH.0 => info!(
                "VHF gamepad {id} (Steam Controller): the driver predates firmware attributes; Steam sees the virtual controller's defaults, not the {description}"
            ),
            Err(e) => warn!(
                "VHF gamepad {id} (Steam Controller): couldn't apply the real controller's firmware attributes [{e:08X}]; Steam sees the virtual controller's defaults"
            ),
        }
    }
}

impl Drop for Vhf {
    fn drop(&mut self) {
        self.lock().stopping = true;
        self.state.1.notify_all();
        if let Some(thread) = self.feedback_thread.take() {
            let _ = thread.join();
        }
        let mut state = self.lock();
        let slots = std::mem::take(&mut state.slots);
        let Some(client) = state.client.take() else {
            return;
        };
        if state.keyboard_mouse.owned {
            let mut result = Err(ERROR_BUSY.0);
            for _ in 0..20 {
                result = client.control_keyboard_mouse(vhf_client::CLOSE_KEYBOARD_MOUSE);
                if result != Err(ERROR_BUSY.0) {
                    break;
                }
                thread::sleep(Duration::from_millis(1));
            }
            if result.is_err() {
                let _ = client.control_keyboard_mouse(vhf_client::ABORT_KEYBOARD_MOUSE);
            }
        }
        if state.recovering {
            return;
        }
        for (id, slot) in slots.iter().enumerate() {
            if let Some(slot) = slot {
                log_counters(&client, id, slot.profile);
                let _ = client.destroy_controller(id as u32);
            }
        }
    }
}

fn probe() -> bool {
    let client = match Client::connect() {
        Ok(client) => client,
        Err(e) => {
            info!("Vibeshine virtual gamepad driver is not available [{e:08X}]");
            return false;
        }
    };
    if select_automatic_profile(&client).is_none() {
        warn!("Vibeshine virtual gamepad driver does not expose a usable gamepad profile");
        return false;
    }
    let offered = [
        (Profile::XboxSeries, "Xbox Series"),
        (Profile::XboxOne, "Xbox One"),
        (Profile::DualSense, "DualSense"),
        (Profile::DualShock4, "DualShock 4"),
        (Profile::SwitchPro, "Switch Pro"),
        (Profile::SteamController, "Steam Controller"),
    ]
    .into_iter()
    .filter(|(profile, _)| client.offers(*profile))
    .map(|(_, name)| name)
    .collect::<Vec<_>>()
    .join(", ");
    info!(
        "Vibeshine virtual gamepad driver is available (up to {} controllers; offers {offered})",
        client.maximum_controllers
    );
    true
}

fn select_automatic_profile(client: &Client) -> Option<Profile> {
    [Profile::XboxSeries, Profile::DualSense, Profile::DualShock4]
        .into_iter()
        .find(|profile| client.offers(*profile))
}

/// The normalized position on the primary display of one on the virtual desktop, whose first
/// pixel is at `origin`. None if it is elsewhere.
fn map_to_primary(value: u16, origin: i32, desktop_size: i32, size: i32) -> Option<u16> {
    if desktop_size <= 0 || size <= 1 {
        return None;
    }
    let (last, size) = (i64::from(desktop_size) - 1, i64::from(size));
    let pixel = i64::from(origin) + (i64::from(value) * last + 32767) / 65535;
    (0..size)
        .contains(&pixel)
        .then(|| ((pixel * 65535 + (size - 1) / 2) / (size - 1)) as u16)
}

/// Says when a controller goes what the driver had to discard for it, which nothing else tells
/// from a quiet one
fn log_counters(client: &Client, id: usize, profile: Profile) {
    match client.query_counters(id as u32) {
        Ok([0, 0, 0, 0]) => info!(
            "VHF gamepad {id} ({}) feedback discarded by the driver this session: none",
            profile.describe()
        ),
        Ok(counters) => {
            let [haptics, settings, transitions, unknown] = counters.map(|count| match count {
                u8::MAX => "255+".to_owned(),
                count => count.to_string(),
            });
            warn!(
                "VHF gamepad {id} ({}) feedback the driver discarded this session: haptic_evicted={haptics} settings_evicted={settings} transitions_dropped={transitions} unknown_commands={unknown}",
                profile.describe()
            );
        }
        Err(e) if e == ERROR_REVISION_MISMATCH.0 => {
            debug!("VHF gamepad {id} feedback-drop counters unavailable: the driver predates them");
        }
        Err(e) => debug!("VHF gamepad {id} feedback-drop counters query failed [{e:08X}]"),
    }
}

/// The driver has no notification for feedback
fn poll_feedback((state, wake): &(Mutex<State>, Condvar)) {
    let mut state = state.lock().unwrap();
    loop {
        state = if state.has_gamepads() {
            // Keeps rumble under a frame at 120 fps
            wake.wait_timeout_while(state, Duration::from_millis(8), |state| !state.stopping)
                .unwrap()
                .0
        } else {
            wake.wait_while(state, |state| !state.stopping && !state.has_gamepads())
                .unwrap()
        };
        if state.stopping {
            return;
        }
        if state.recovering {
            state.recover();
            continue;
        }
        for id in 0..GAMEPADS {
            state.poll_gamepad(id);
        }
    }
}

impl State {
    fn has_gamepads(&self) -> bool {
        self.slots.iter().any(Option::is_some)
    }

    fn observe(&mut self, result: Result<(), u32>) {
        self.recovering |= result == Err(ERROR_DEVICE_REMOVED.0);
    }

    /// None while there is no device
    fn submit(&mut self, function: u32, request: &[u8]) -> Option<Result<(), u32>> {
        if self.recovering {
            return None;
        }
        let result = self.client.as_ref()?.send(function, request);
        self.observe(result);
        Some(result)
    }

    fn open_keyboard_mouse(&mut self) -> Result<(), u32> {
        let client = Client::connect()?;
        let info = client.query_keyboard_mouse()?;
        if let Err(e) = client.control_keyboard_mouse(vhf_client::OPEN_KEYBOARD_MOUSE) {
            // The device may exist all the same
            let _ = client.control_keyboard_mouse(vhf_client::ABORT_KEYBOARD_MOUSE);
            return Err(e);
        }
        self.client = Some(client);
        let on_primary = info.capabilities & vhf_client::CAPABILITY_PRIMARY_ABSOLUTE != 0;
        self.keyboard_mouse = KeyboardMouse {
            owned: true,
            absolute_generation: if on_primary {
                info.absolute_generation
            } else {
                0
            },
            has_consumer_keys: info.capabilities & vhf_client::CAPABILITY_CONSUMER != 0,
            ..KeyboardMouse::default()
        };
        Ok(())
    }

    fn submit_keyboard_mouse(&mut self, function: u32, event: &[u8]) -> bool {
        if !self.keyboard_mouse.owned || self.keyboard_mouse.faulted || self.recovering {
            return false;
        }
        let Some(client) = &self.client else {
            return false;
        };
        let Err(e) = client.submit_keyboard_mouse(function, event) else {
            return true;
        };
        let removed = client.control_keyboard_mouse(vhf_client::ABORT_KEYBOARD_MOUSE);
        self.observe(Err(e));
        self.keyboard_mouse.faulted = true;
        if removed.is_ok() {
            self.keyboard_mouse.owned = false;
            self.keyboard_mouse.removal_confirmed = true;
            warn!(
                "VHF keyboard/mouse stopped after driver error [{e:08X}]; using Windows SendInput for subsequent events"
            );
        } else {
            self.keyboard_mouse.retry_at = Some(Instant::now() + RETRY_INTERVAL);
            error!(
                "VHF keyboard/mouse input stopped after driver error [{e:08X}]; retrying device removal"
            );
        }
        false
    }

    /// Windows reads the driver's relative and absolute mice independently. The effect of the
    /// previous event has to be seen before one for the other mouse, or a drag moves before its
    /// press or releases before its move.
    fn settle_mouse(&mut self, with_position: bool) -> bool {
        let mouse = &mut self.keyboard_mouse;
        if !mouse.owned || mouse.faulted || self.recovering {
            return false;
        }
        let started = Instant::now();
        loop {
            let buttons = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2];
            let buttons_settled = buttons.iter().enumerate().all(|(i, key)| {
                let is_down = unsafe { GetAsyncKeyState(key.0.into()) } < 0;
                mouse.pending_buttons & 1 << i == 0
                    || is_down == (mouse.pressed_buttons & 1 << i != 0)
            });
            let position_settled =
                mouse
                    .pending_position
                    .filter(|_| with_position)
                    .is_none_or(|expected| {
                        let mut position = POINT::default();
                        (unsafe { GetCursorPos(&mut position) }).is_ok()
                            && position.x.abs_diff(expected.x) <= 1
                            && position.y.abs_diff(expected.y) <= 1
                    });
            if buttons_settled && position_settled {
                mouse.pending_buttons = 0;
                if with_position {
                    mouse.pending_position = None;
                }
                return true;
            }
            thread::sleep(Duration::from_millis(1));
            if started.elapsed() >= Duration::from_millis(100) {
                break;
            }
        }
        // Whether the event will still arrive is unknown
        mouse.faulted = true;
        self.recovering = true;
        false
    }

    fn confirm_keyboard_mouse_removal(&mut self) -> bool {
        let has_gamepads = self.has_gamepads();
        let keyboard_mouse = &mut self.keyboard_mouse;
        if !keyboard_mouse.faulted || keyboard_mouse.removal_confirmed {
            return keyboard_mouse.faulted;
        }
        if keyboard_mouse
            .retry_at
            .is_some_and(|retry_at| Instant::now() < retry_at)
        {
            return false;
        }
        keyboard_mouse.retry_at = Some(Instant::now() + RETRY_INTERVAL);
        // The feedback thread has to restore the shared connection first
        if has_gamepads && self.recovering {
            return false;
        }

        match &self.client {
            Some(client) if !keyboard_mouse.needs_probe => {
                if client
                    .control_keyboard_mouse(vhf_client::ABORT_KEYBOARD_MOUSE)
                    .is_ok()
                {
                    keyboard_mouse.removal_confirmed = true;
                } else if !has_gamepads {
                    // Lets a removed driver return
                    self.client = None;
                    keyboard_mouse.needs_probe = true;
                }
            }
            Some(_) => {}
            None => keyboard_mouse.needs_probe = true,
        }
        if !keyboard_mouse.removal_confirmed && keyboard_mouse.needs_probe {
            if self.client.is_none() && !has_gamepads {
                self.client = Client::connect().ok();
            }
            let Some(client) = &self.client else {
                return false;
            };
            // The driver only opens a new device once the previous one is absent
            let opened = client.control_keyboard_mouse(vhf_client::OPEN_KEYBOARD_MOUSE);
            if opened.is_ok() {
                keyboard_mouse.owned = true;
                keyboard_mouse.needs_probe = false;
                keyboard_mouse.removal_confirmed = client
                    .control_keyboard_mouse(vhf_client::ABORT_KEYBOARD_MOUSE)
                    .is_ok();
            } else if has_gamepads {
                let _ = client.control_keyboard_mouse(vhf_client::ABORT_KEYBOARD_MOUSE);
            } else {
                self.client = None;
            }
        }
        if !keyboard_mouse.removal_confirmed {
            return false;
        }
        keyboard_mouse.owned = false;
        if !has_gamepads {
            self.client = None;
            self.recovering = false;
            self.recovery_retry_at = None;
        }
        info!(
            "VHF keyboard/mouse removal confirmed; using Windows SendInput for subsequent events"
        );
        true
    }

    fn create_gamepad(
        &mut self,
        id: usize,
        arrival: &Arrival,
        desired: Option<Profile>,
        open_queue: impl FnOnce() -> Queue,
    ) -> bool {
        if self.recovering {
            warn!("VHF controller allocation deferred while recovering a removed device");
            return false;
        }
        let client = match self.client.take().map_or_else(Client::connect, Ok) {
            Ok(client) => client,
            Err(e) => {
                error!("Couldn't connect to the Vibeshine virtual gamepad driver [{e:08X}]");
                return false;
            }
        };
        let profile = match desired {
            None => select_automatic_profile(&client),
            Some(profile) => Some(profile).filter(|profile| client.offers(*profile)),
        };
        let created = match profile {
            Some(profile) => client
                .create_controller(id as u32, profile)
                .map(|()| profile),
            None => Err(ERROR_NOT_SUPPORTED.0),
        };
        let has_gamepads = self.has_gamepads();
        if created.is_ok() || has_gamepads || self.keyboard_mouse.owned {
            self.client = Some(client);
        }
        let profile = match created {
            Ok(profile) => profile,
            Err(e) => {
                if profile.is_none() {
                    error!(
                        "Vibeshine virtual gamepad driver does not offer the requested gamepad profile"
                    );
                } else {
                    if has_gamepads {
                        self.observe(Err(e));
                    }
                    error!("Couldn't create VHF gamepad {id} [{e:08X}]");
                }
                return false;
            }
        };

        let queue = open_queue();
        if profile.has_motion() {
            // Clients only send motion when asked
            let rate = if profile == Profile::SteamController {
                250
            } else {
                100
            };
            for kind in [gamepad::MOTION_ACCELEROMETER, gamepad::MOTION_GYROSCOPE] {
                queue.raise(arrival.controller, &Message::RequestMotion { kind, rate });
            }
        }
        self.slots[id] = Some(Slot {
            controller: arrival.controller,
            capabilities: arrival.capabilities,
            profile,
            queue,
            input: None,
            battery: None,
            battery_level: None,
            attributes: None,
            contacts: Contacts::default(),
            submit_failed: false,
            effects: None,
            haptics: [(0, None); 2],
        });
        info!("VHF gamepad {id} created as {}", profile.describe());
        if profile == Profile::SteamController {
            warn!(
                "VHF gamepad {id} (Steam Controller): Do not start a Steam Controller firmware update from Steam while streaming: the update would target this virtual controller, not the real one. Update with the controller connected directly to a PC."
            );
        }
        true
    }

    fn recover(&mut self) {
        let keyboard_mouse = &mut self.keyboard_mouse;
        if keyboard_mouse.owned {
            // Not opened again: whatever was held or uncertain must not move to a new device
            let removed = self.client.as_ref().is_some_and(|client| {
                client
                    .control_keyboard_mouse(vhf_client::ABORT_KEYBOARD_MOUSE)
                    .is_ok()
            });
            keyboard_mouse.owned = false;
            keyboard_mouse.faulted = true;
            keyboard_mouse.removal_confirmed = removed;
            keyboard_mouse.needs_probe = !removed;
            keyboard_mouse.retry_at = Some(Instant::now() + RETRY_INTERVAL);
            if removed {
                warn!(
                    "VHF keyboard/mouse stopped during driver recovery; using Windows SendInput for subsequent events"
                );
            } else {
                error!(
                    "VHF keyboard/mouse stopped during driver recovery; device removal could not be confirmed"
                );
            }
        }
        if !self.has_gamepads() {
            self.recovering = false;
            self.recovery_retry_at = None;
            return;
        }
        if self
            .recovery_retry_at
            .is_some_and(|retry_at| Instant::now() < retry_at)
        {
            return;
        }
        self.recovery_retry_at = Some(Instant::now() + RETRY_INTERVAL);
        // Closing removes whatever is left of the controllers
        self.client = None;
        for slot in self.slots.iter_mut().flatten() {
            slot.contacts.clear();
            slot.submit_failed = false;
            slot.effects = None;
        }
        match self.recreate_gamepads() {
            Ok(client) => {
                self.client = Some(client);
                self.recovering = false;
                self.recovery_retry_at = None;
                self.recovery_failure_logged = false;
                info!("Recreated owned VHF gamepads after device removal");
            }
            Err(e) if !self.recovery_failure_logged => {
                self.recovery_failure_logged = true;
                warn!("VHF device removal recovery is waiting for the driver [{e:08X}]");
            }
            Err(_) => {}
        }
    }

    /// All or none of the controllers, as they were
    fn recreate_gamepads(&self) -> Result<Client, u32> {
        let client = Client::connect()?;
        for (id, slot) in self.slots.iter().enumerate() {
            let Some(slot) = slot else { continue };
            client.create_controller(id as u32, slot.profile)?;
            if let Some(input) = &slot.input {
                client.send(vhf_client::INPUT, input)?;
            }
            for battery in slot
                .battery_level
                .iter()
                .chain(slot.battery.iter().map(|(_, report)| report))
            {
                client.send(vhf_client::BATTERY, battery)?;
            }
        }
        for (id, slot) in self.slots.iter().enumerate() {
            if let Some(attributes) = slot.as_ref().and_then(|slot| slot.attributes.as_ref())
                && let Err(e) = client.set_attributes(attributes)
                && e != ERROR_REVISION_MISMATCH.0
            {
                warn!(
                    "VHF gamepad {id} (Steam Controller): could not re-apply the real controller's firmware attributes after recovery [{e:08X}]"
                );
            }
        }
        Ok(client)
    }

    fn poll_gamepad(&mut self, id: usize) {
        let (Some(client), Some(slot)) = (&self.client, &mut self.slots[id]) else {
            return;
        };
        if self.recovering {
            return;
        }
        let summary = &mut self.summaries[id];
        let now = Instant::now();
        // Steam's stops of the two sides come 0.7 ms apart
        for _ in 0..4 {
            let event = client
                .poll_feedback(id as u32)
                .and_then(|event| Event::parse(&event, id as u32).ok_or(ERROR_INVALID_DATA.0));
            let event = match event {
                Ok(event) => event,
                Err(e) => {
                    self.recovering |= e == ERROR_DEVICE_REMOVED.0;
                    if e != ERROR_NO_MORE_ITEMS.0 {
                        summary.errors += 1;
                        summary.latest_error = e;
                        summary.log(id);
                    }
                    break;
                }
            };
            match event.decode() {
                Some(Feedback::Effects(effects)) => {
                    slot.raise_effects(id, (event.kind, event.size), effects, summary);
                }
                Some(Feedback::SteamHaptic { length, report }) => {
                    slot.raise_haptic(id, length, report, now, summary);
                }
                Some(Feedback::SteamSettings {
                    command,
                    count,
                    triples,
                }) if slot.capabilities & capabilities::STEAM_SETTINGS != 0 => {
                    let message = Message::SteamSettings {
                        command,
                        count,
                        triples,
                    };
                    if !slot.queue.raise(slot.controller, &message) {
                        warn!(
                            "VHF gamepad {id}: feedback queue full, dropping Steam settings write 0x{command:x} ({count} triples)"
                        );
                    }
                }
                _ => {}
            }
        }
        // After the poll, so a repeated click has started its hold again
        let mut silenced = false;
        for side in &mut slot.haptics {
            if side.1.is_some_and(|until| now >= until) {
                *side = (0, None);
                silenced = true;
            }
        }
        if silenced {
            slot.raise_haptic_rumble(id, summary);
        }
    }
}

impl Slot {
    /// A removed device would fail for every packet
    fn log_failure(&mut self, what: &str, result: Result<(), u32>) {
        if let Err(e) = result
            && !std::mem::replace(&mut self.submit_failed, true)
        {
            warn!("Couldn't send gamepad {what} to the VHF driver [{e:08X}]");
        }
    }

    fn raise_effects(
        &mut self,
        id: usize,
        (kind, size): (u16, u16),
        effects: Effects,
        summary: &mut PollSummary,
    ) {
        let last = self.effects.as_ref();
        let is_rumble_new =
            last.is_none_or(|last| (last.low, last.high) != (effects.low, effects.high));
        summary.latest = Some(PolledRumble {
            kind,
            size,
            controller: self.controller,
            low: effects.low,
            high: effects.high,
            raised: is_rumble_new,
        });
        if is_rumble_new {
            summary.raised += 1;
        } else {
            summary.deduplicated += 1;
        }

        let mut messages = Vec::new();
        if is_rumble_new {
            messages.push(Message::Rumble {
                low: effects.low,
                high: effects.high,
            });
        }
        if let Some(color) = effects.color
            && last.is_none_or(|last| last.color.unwrap_or_default() != color)
        {
            messages.push(Message::Led(color));
        }
        if let Some([left, right]) = effects.trigger_effects
            && last.is_none_or(|last| last.trigger_effects != effects.trigger_effects)
        {
            messages.push(Message::TriggerEffects {
                flags: super::dualsense::LEFT_TRIGGER_EFFECT
                    | super::dualsense::RIGHT_TRIGGER_EFFECT,
                left,
                right,
            });
        }
        if let Some([left, right]) = effects.triggers
            && last.is_none_or(|last| last.triggers.unwrap_or_default() != [left, right])
        {
            messages.push(Message::TriggerRumble { left, right });
        }
        // Rejected ones are tried again with the next event
        let mut admitted = true;
        for message in &messages {
            admitted &= self.queue.raise(self.controller, message);
        }
        if admitted {
            self.effects = Some(effects);
        }
        summary.log(id);
    }

    /// Clients with the pads take the report itself, others get rumble
    fn raise_haptic(
        &mut self,
        id: usize,
        length: u8,
        report: [u8; 12],
        now: Instant,
        summary: &mut PollSummary,
    ) {
        if self.capabilities & capabilities::STEAM_HAPTIC != 0 {
            let message = Message::SteamHaptic { length, report };
            if !self.queue.raise(self.controller, &message) {
                debug!(
                    "VHF gamepad {id}: Steam haptic queue full, dropping report 0x{:x}",
                    report[0]
                );
            }
            return;
        }
        let rumble = synthesize_rumble(length, &report);
        if rumble == [None; 2] {
            return;
        }
        for (side, rumble) in self.haptics.iter_mut().zip(rumble) {
            if let Some((magnitude, hold)) = rumble {
                let until =
                    (magnitude != 0 && hold != 0).then(|| now + Duration::from_millis(hold.into()));
                *side = (magnitude, until);
            }
        }
        self.raise_haptic_rumble(id, summary);
    }

    fn raise_haptic_rumble(&mut self, id: usize, summary: &mut PollSummary) {
        let effects = Effects {
            low: self.haptics[0].0,
            high: self.haptics[1].0,
            ..Effects::default()
        };
        self.raise_effects(id, (0, 0), effects, summary);
    }
}
