use std::ffi::{CStr, c_char};
use std::sync::atomic::{AtomicI32, Ordering};

use moonlight_common::*;
use sdl3_sys::everything::*;

use super::{Input, InputEvent, add_timer, get_env_int, push_input_event};
use crate::config::Settings;
use crate::session::{get_sdl_error, request_quit};

// activeGamepadMask is a short, so we're bounded by the number of mask bits
pub const MAX_GAMEPADS: usize = 16;

pub const DUALSENSE_OUTPUT_REPORT_SIZE: usize = 47;

// How long the Start button must be pressed to toggle mouse emulation
const MOUSE_EMULATION_LONG_PRESS_TIME: u64 = 750;

const BUTTON_MAP: [i32; 21] = [
    A_FLAG, B_FLAG, X_FLAG, Y_FLAG,
    BACK_FLAG, SPECIAL_FLAG, PLAY_FLAG,
    LS_CLK_FLAG, RS_CLK_FLAG,
    LB_FLAG, RB_FLAG,
    UP_FLAG, DOWN_FLAG, LEFT_FLAG, RIGHT_FLAG,
    MISC_FLAG,
    PADDLE1_FLAG, PADDLE2_FLAG, PADDLE3_FLAG, PADDLE4_FLAG,
    TOUCHPAD_FLAG,
];

/// Gamepads in mouse emulation mode, which owns the status overlay meanwhile
static MOUSE_EMULATION_COUNT: AtomicI32 = AtomicI32::new(0);

pub fn is_mouse_emulation_active() -> bool {
    MOUSE_EMULATION_COUNT.load(Ordering::Relaxed) > 0
}

fn notify_mouse_emulation_mode(enabled: bool) {
    let count = MOUSE_EMULATION_COUNT.fetch_add(if enabled { 1 } else { -1 }, Ordering::Relaxed) + if enabled { 1 } else { -1 };
    // We re-use the status update overlay for mouse mode notification
    crate::overlay::show_status_update((count > 0).then_some("Gamepad mouse mode active\nLong press Start to deactivate"));
}

pub struct GamepadState {
    gamepad: *mut SDL_Gamepad,
    id: SDL_JoystickID,
    index: i16,
    mouse_emulation_timer: SDL_TimerID,
    last_start_down_time: u64,
    clickpad_button_emulation_enabled: bool,
    emulated_clickpad_button_down: bool,
    gyro_report_period_ms: u32,
    last_gyro_event_data: [f32; 3],
    last_gyro_event_time: u32,
    accel_report_period_ms: u32,
    last_accel_event_data: [f32; 3],
    last_accel_event_time: u32,
    buttons: i32,
    ls_x: i16,
    ls_y: i16,
    rs_x: i16,
    rs_y: i16,
    lt: u8,
    rt: u8,
}

impl GamepadState {
    pub const EMPTY: GamepadState = GamepadState {
        gamepad: std::ptr::null_mut(),
        id: SDL_JoystickID(0),
        index: 0,
        mouse_emulation_timer: SDL_TimerID(0),
        last_start_down_time: 0,
        clickpad_button_emulation_enabled: false,
        emulated_clickpad_button_down: false,
        gyro_report_period_ms: 0,
        last_gyro_event_data: [0.0; 3],
        last_gyro_event_time: 0,
        accel_report_period_ms: 0,
        last_accel_event_data: [0.0; 3],
        last_accel_event_time: 0,
        buttons: 0,
        ls_x: 0,
        ls_y: 0,
        rs_x: 0,
        rs_y: 0,
        lt: 0,
        rt: 0,
    };
}

pub unsafe extern "C" fn on_rumble(controller: u16, low_freq_motor: u16, high_freq_motor: u16) {
    // We push an event for the main thread to handle in order to properly synchronize
    // with the removal of game controllers that could result in our game controller
    // going away during this callback.
    push_input_event(InputEvent::Rumble { controller, low_freq_motor, high_freq_motor });
}

pub unsafe extern "C" fn on_rumble_triggers(controller: u16, left: u16, right: u16) {
    push_input_event(InputEvent::RumbleTriggers { controller, left, right });
}

pub unsafe extern "C" fn on_set_motion_event_state(controller: u16, motion_type: u8, report_rate_hz: u16) {
    push_input_event(InputEvent::MotionEventState { controller, motion_type, report_rate_hz });
}

pub unsafe extern "C" fn on_set_controller_led(controller: u16, r: u8, g: u8, b: u8) {
    push_input_event(InputEvent::ControllerLed { controller, r, g, b });
}

pub unsafe extern "C" fn on_set_adaptive_triggers(controller: u16, event_flags: u8, type_left: u8, type_right: u8, left: *mut u8, right: *mut u8) {
    // The DualSense output report, based on the following SDL code:
    // https://github.com/libsdl-org/SDL/blob/120c76c84bbce4c1bfed4e9eb74e10678bd83120/test/testgamecontroller.c#L286-L307
    let mut report = [0u8; DUALSENSE_OUTPUT_REPORT_SIZE];
    report[0] = event_flags & (DS_EFFECT_RIGHT_TRIGGER | DS_EFFECT_LEFT_TRIGGER);
    report[10] = type_right;
    report[11..21].copy_from_slice(unsafe { std::slice::from_raw_parts(right, DS_EFFECT_PAYLOAD_SIZE) });
    report[21] = type_left;
    report[22..32].copy_from_slice(unsafe { std::slice::from_raw_parts(left, DS_EFFECT_PAYLOAD_SIZE) });
    push_input_event(InputEvent::AdaptiveTriggers { controller, report });
}

fn get_guid_string(id: SDL_JoystickID) -> String {
    let mut guid = [0 as c_char; 33];
    unsafe { SDL_GUIDToString(SDL_GetJoystickGUIDForID(id), guid.as_mut_ptr(), guid.len() as i32) };
    unsafe { CStr::from_ptr(guid.as_ptr()) }.to_string_lossy().into_owned()
}

fn get_string(s: *const c_char) -> String {
    if s.is_null() { "<null>".into() } else { unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned() }
}

/// STREAM_IGNORE_DEVICE_GUIDS allows to specify additional devices to be ignored when starting
/// the stream in case the scope of STREAM_GAMECONTROLLER_IGNORE_DEVICES is too broad. One such
/// case is "Steam Virtual Gamepad" where everything is under the same VID/PID, but different GUIDs.
/// Multiple GUIDs can be provided, but need to be separated by commas:
///
///     <GUID>,<GUID>,<GUID>,...
fn is_ignored_device(guid: &str) -> bool {
    std::env::var("STREAM_IGNORE_DEVICE_GUIDS").unwrap_or_default().split(',').any(|g| !g.is_empty() && g.eq_ignore_ascii_case(guid))
}

fn get_joysticks() -> Vec<SDL_JoystickID> {
    let mut count = 0;
    let ids = unsafe { SDL_GetJoysticks(&mut count) };
    if ids.is_null() {
        return Vec::new();
    }
    let list = unsafe { std::slice::from_raw_parts(ids, count.max(0) as usize) }.to_vec();
    unsafe { SDL_free(ids.cast()) };
    list
}

fn apply_mappings() {
    let db = include_bytes!("../../../../client/app/SDL_GameControllerDB/gamecontrollerdb.txt");
    let new_mappings = unsafe { SDL_AddGamepadMappingsFromIO(SDL_IOFromConstMem(db.as_ptr().cast(), db.len()), true) };
    match new_mappings {
        n if n > 0 => info!("Loaded {n} new gamepad mappings"),
        0 => warn!("0 new mappings found in gamecontrollerdb.txt. Is it corrupt?"),
        _ => error!("Error loading gamepad mappings: {}", get_sdl_error()),
    }
}

/// Before the stream starts: the gamepads attached now are on the host from
/// the start (see `get_attached_gamepad_mask`)
pub fn init_subsystems(settings: &Settings) {
    let set_hint = |name: *const c_char, value: &str| {
        let value = std::ffi::CString::new(value).unwrap_or_default();
        unsafe { SDL_SetHint(name, value.as_ptr()) };
    };
    // Allow gamepad input when the app doesn't have focus if requested
    set_hint(SDL_HINT_JOYSTICK_ALLOW_BACKGROUND_EVENTS, if settings.background_gamepad { "1" } else { "0" });
    // Enabling extended input reports allows rumble to function on Bluetooth PS4/PS5
    // controllers, but breaks DirectInput applications. We will enable it because
    // it's likely that working rumble is what the user is expecting. If they don't
    // want this behavior, they can override it with the environment variable.
    set_hint(SDL_HINT_JOYSTICK_ENHANCED_REPORTS, "1");

    // For SDL_HINT_GAMECONTROLLER_IGNORE_DEVICES, we use the union of SDL_GAMECONTROLLER_IGNORE_DEVICES
    // and STREAM_GAMECONTROLLER_IGNORE_DEVICES while streaming. STREAM_GAMECONTROLLER_IGNORE_DEVICES_EXCEPT
    // overrides SDL_GAMECONTROLLER_IGNORE_DEVICES_EXCEPT while streaming.
    let old_ignore_devices = unsafe { SDL_GetHint(SDL_HINT_GAMECONTROLLER_IGNORE_DEVICES) };
    let mut ignore_devices = std::env::var("STREAM_GAMECONTROLLER_IGNORE_DEVICES").unwrap_or_default();
    if !ignore_devices.is_empty() && !ignore_devices.ends_with(',') {
        ignore_devices.push(',');
    }
    if !old_ignore_devices.is_null() {
        ignore_devices += &unsafe { CStr::from_ptr(old_ignore_devices) }.to_string_lossy();
    }
    set_hint(SDL_HINT_GAMECONTROLLER_IGNORE_DEVICES, &ignore_devices);
    set_hint(
        SDL_HINT_GAMECONTROLLER_IGNORE_DEVICES_EXCEPT,
        &std::env::var("STREAM_GAMECONTROLLER_IGNORE_DEVICES_EXCEPT").unwrap_or_default(),
    );

    // We must initialize joystick explicitly before gamecontroller in order
    // to ensure we receive gamecontroller attach events for gamepads where
    // SDL doesn't have a built-in mapping. By starting joystick first, we
    // can allow mapping manager to update the mappings before GC attach
    // events are generated.
    if !unsafe { SDL_InitSubSystem(SDL_INIT_JOYSTICK) } {
        error!("SDL_InitSubSystem(SDL_INIT_JOYSTICK) failed: {}", get_sdl_error());
    }
    apply_mappings();
    // Flush gamepad arrival and departure events which may be queued before
    // starting the gamecontroller subsystem again. This prevents us from
    // receiving duplicate arrival and departure events for the same gamepad.
    unsafe {
        SDL_FlushEvent(SDL_EVENT_GAMEPAD_ADDED.0);
        SDL_FlushEvent(SDL_EVENT_GAMEPAD_REMOVED.0);
    }
    // We need to reinit this each time, since you only get
    // an initial set of gamepad arrival events once per init.
    if !unsafe { SDL_InitSubSystem(SDL_INIT_GAMEPAD) } {
        error!("SDL_InitSubSystem(SDL_INIT_GAMEPAD) failed: {}", get_sdl_error());
    }
}

pub fn get_attached_gamepad_mask(multi_controller: bool) -> i32 {
    if !multi_controller {
        // Player 1 is always present in non-MC mode
        return 0x1;
    }
    let gamepads = get_joysticks().into_iter().filter(|&id| unsafe { SDL_IsGamepad(id) } && !is_ignored_device(&get_guid_string(id)));
    gamepads.take(MAX_GAMEPADS).enumerate().fold(0, |mask, (i, _)| mask | 1 << i)
}

/// The names of the attached joysticks that look like gamepads SDL has no mapping for
pub fn get_unmapped_gamepads() -> String {
    if !unsafe { SDL_InitSubSystem(SDL_INIT_GAMEPAD) } {
        error!("SDL_InitSubSystem(SDL_INIT_GAMEPAD) failed: {}", get_sdl_error());
    }
    apply_mappings();

    let mut names = Vec::new();
    for id in get_joysticks() {
        if unsafe { SDL_IsGamepad(id) } {
            continue;
        }
        let name = get_string(unsafe { SDL_GetJoystickNameForID(id) });
        info!("Unmapped joystick: {name} {}", get_guid_string(id));
        let joystick = unsafe { SDL_OpenJoystick(id) };
        if joystick.is_null() {
            warn!("Unable to open joystick for query: {}", get_sdl_error());
            continue;
        }
        let (buttons, hats, axes) = unsafe { (SDL_GetNumJoystickButtons(joystick), SDL_GetNumJoystickHats(joystick), SDL_GetNumJoystickAxes(joystick)) };
        info!("Number of axes: {axes} | Number of buttons: {buttons} | Number of hats: {hats}");
        if (4..=8).contains(&axes) && buttons >= 8 && hats <= 1 {
            warn!("Joystick likely to be an unmapped game controller");
            names.push(name);
        }
        unsafe { SDL_CloseJoystick(joystick) };
    }

    unsafe {
        SDL_QuitSubSystem(SDL_INIT_GAMEPAD);
        // Flush stale events so they aren't processed by the main session event loop
        SDL_FlushEvents(SDL_EVENT_JOYSTICK_ADDED.0, SDL_EVENT_JOYSTICK_REMOVED.0);
        SDL_FlushEvents(SDL_EVENT_GAMEPAD_ADDED.0, SDL_EVENT_GAMEPAD_REMAPPED.0);
    }
    names.join(", ")
}

pub fn handle_joystick_arrival(id: SDL_JoystickID) {
    if unsafe { SDL_IsGamepad(id) } {
        return;
    }
    let name = unsafe { SDL_GetJoystickNameForID(id) };
    let name = if name.is_null() { "<UNKNOWN>".into() } else { get_string(name) };
    warn!("Joystick discovered with no mapping: {name} {}", get_guid_string(id));
    let joystick = unsafe { SDL_OpenJoystick(id) };
    if joystick.is_null() {
        warn!("Unable to open joystick for query: {}", get_sdl_error());
        return;
    }
    unsafe {
        warn!(
            "Number of axes: {} | Number of buttons: {} | Number of hats: {}",
            SDL_GetNumJoystickAxes(joystick),
            SDL_GetNumJoystickButtons(joystick),
            SDL_GetNumJoystickHats(joystick)
        );
        SDL_CloseJoystick(joystick);
    }
}

/// The battery as discharging at SDL2's coarse levels, which the host got before SDL3
fn get_discharging_battery(percent: i32) -> (u8, u8) {
    let percent = match percent {
        p if p > 70 => 90,
        p if p > 20 => 50,
        p if p > 5 => 20,
        _ => 5,
    };
    (LI_BATTERY_STATE_DISCHARGING, percent)
}

/// What `SDL_Gamepad*` binds `output` (an axis or button) to, if anything
fn get_binding_input_type(gamepad: *mut SDL_Gamepad, output_type: SDL_GamepadBindingType, output: i32) -> SDL_GamepadBindingType {
    let mut count = 0;
    let bindings = unsafe { SDL_GetGamepadBindings(gamepad, &mut count) };
    if bindings.is_null() {
        return SDL_GAMEPAD_BINDTYPE_NONE;
    }
    let input_type = unsafe { std::slice::from_raw_parts(bindings, count.max(0) as usize) }
        .iter()
        .map(|&b| unsafe { &*b })
        .find(|b| {
            b.output_type == output_type
                && output
                    == if output_type == SDL_GAMEPAD_BINDTYPE_AXIS { unsafe { b.output.axis.axis.0 } } else { unsafe { b.output.button.0 } }
        })
        .map_or(SDL_GAMEPAD_BINDTYPE_NONE, |b| b.input_type);
    unsafe { SDL_free(bindings.cast()) };
    input_type
}

impl Input {
    fn find_gamepad(&mut self, id: SDL_JoystickID) -> Option<usize> {
        // We can get a spurious removal event if the device is removed
        // before or during SDL_OpenGamepad(). This is fine to ignore.
        self.gamepads.iter().position(|g| g.id == id)
    }

    fn get_gamepad(&self, controller: u16) -> Option<*mut SDL_Gamepad> {
        // Make sure the controller number is within our supported count
        self.gamepads.get(controller as usize).map(|g| g.gamepad).filter(|g| !g.is_null())
    }

    pub(super) fn release_all_gamepad_buttons(&mut self) {
        for slot in 0..MAX_GAMEPADS {
            let state = &mut self.gamepads[slot];
            if !state.gamepad.is_null() && state.buttons != 0 {
                state.buttons = 0;
                if state.mouse_emulation_timer.0 == 0 {
                    self.send_gamepad_state(slot);
                }
            }
        }
    }

    fn send_gamepad_state(&mut self, slot: usize) {
        let state = &mut self.gamepads[slot];
        // Handle Select+PS as the clickpad button on PS4/5 controllers without a clickpad mapping
        let mut buttons = state.buttons;
        if state.clickpad_button_emulation_enabled {
            if state.buttons == BACK_FLAG | SPECIAL_FLAG {
                buttons = MISC_FLAG;
                state.emulated_clickpad_button_down = true;
            } else if state.emulated_clickpad_button_down {
                buttons &= !MISC_FLAG;
                state.emulated_clickpad_button_down = false;
            }
        }

        let state = &self.gamepads[slot];
        let (mut lt, mut rt) = (state.lt, state.rt);
        let (mut ls_x, mut ls_y, mut rs_x, mut rs_y) = (state.ls_x, state.ls_y, state.rs_x, state.rs_y);
        // When in single controller mode, merge all gamepad state together
        if !self.multi_controller {
            for other in self.gamepads.iter().filter(|g| g.index == state.index) {
                buttons |= other.buttons;
                lt = lt.max(other.lt);
                rt = rt.max(other.rt);
                // Widened to i32 to correctly handle abs(-32768), which is not representable in an i16
                let abs = |v: i16| (v as i32).abs();
                if abs(ls_x) < abs(other.ls_x) || abs(ls_y) < abs(other.ls_y) {
                    (ls_x, ls_y) = (other.ls_x, other.ls_y);
                }
                if abs(rs_x) < abs(other.rs_x) || abs(rs_y) < abs(other.rs_y) {
                    (rs_x, rs_y) = (other.rs_x, other.rs_y);
                }
            }
        }
        LiSendMultiControllerEvent(state.index as u8, self.gamepad_mask as u16, buttons, lt, rt, ls_x, ls_y, rs_x, rs_y);
    }

    pub(super) fn handle_mouse_emulation_timer(&mut self, timer: SDL_TimerID) {
        let Some(gamepad) = self.gamepads.iter().find(|g| g.mouse_emulation_timer == timer) else {
            return;
        };
        // Determines how fast the mouse will move each interval
        const MOUSE_EMULATION_MOTION_MULTIPLIER: f32 = 4.0;
        // Determines the maximum motion amount before allowing movement
        const MOUSE_EMULATION_DEADZONE: f32 = 2.0;

        // Determine which analog stick is currently receiving the strongest input
        let abs = |v: i16| (v as i32).abs();
        let (raw_x, raw_y) = if abs(gamepad.ls_x) + abs(gamepad.ls_y) > abs(gamepad.rs_x) + abs(gamepad.rs_y) {
            (gamepad.ls_x as i32, -(gamepad.ls_y as i32))
        } else {
            (gamepad.rs_x as i32, -(gamepad.rs_y as i32))
        };

        // Produce a base vector for mouse movement with increased speed as we deviate further from center
        let delta = |raw: i32| {
            let delta = (raw as f32 / 32766.0 * MOUSE_EMULATION_MOTION_MULTIPLIER).powi(3);
            // Enforce deadzones
            if delta.abs() > MOUSE_EMULATION_DEADZONE { delta - MOUSE_EMULATION_DEADZONE } else { 0.0 }
        };
        let (delta_x, delta_y) = (delta(raw_x), delta(raw_y));
        if delta_x != 0.0 || delta_y != 0.0 {
            LiSendMouseMoveEvent(delta_x as i16, delta_y as i16);
        }
    }

    pub(super) fn handle_gamepad_axis_event(&mut self, event: &SDL_GamepadAxisEvent) {
        let id = event.which;
        let Some(slot) = self.find_gamepad(id) else {
            return;
        };

        // Batch all pending axis motion events for this gamepad to save CPU time
        let mut event = *event;
        let mut dirty = false;
        loop {
            let state = &mut self.gamepads[slot];
            // Signed values have one more negative value than
            // positive value, so inverting the sign on -32768
            // could actually cause the value to overflow and
            // wrap around to be negative again. Avoid that by
            // capping the value at 32767.
            let inverted = -event.value.max(-32767);
            let trigger = (event.value.max(0) as u32 * 255 / 32767) as u8;
            match SDL_GamepadAxis(event.axis as i32) {
                SDL_GAMEPAD_AXIS_LEFTX => dirty |= std::mem::replace(&mut state.ls_x, event.value) != event.value,
                SDL_GAMEPAD_AXIS_LEFTY => dirty |= std::mem::replace(&mut state.ls_y, inverted) != inverted,
                SDL_GAMEPAD_AXIS_RIGHTX => dirty |= std::mem::replace(&mut state.rs_x, event.value) != event.value,
                SDL_GAMEPAD_AXIS_RIGHTY => dirty |= std::mem::replace(&mut state.rs_y, inverted) != inverted,
                SDL_GAMEPAD_AXIS_LEFT_TRIGGER => dirty |= std::mem::replace(&mut state.lt, trigger) != trigger,
                SDL_GAMEPAD_AXIS_RIGHT_TRIGGER => dirty |= std::mem::replace(&mut state.rt, trigger) != trigger,
                _ => {
                    info!("Unhandled controller axis: {}", event.axis);
                    return;
                }
            }

            // Check for another event to batch with
            let mut next: SDL_Event = unsafe { std::mem::zeroed() };
            let axis_motion = SDL_EVENT_GAMEPAD_AXIS_MOTION.0;
            if unsafe { SDL_PeepEvents(&mut next, 1, SDL_PEEKEVENT, axis_motion, axis_motion) } <= 0 {
                break;
            }
            event = unsafe { next.gaxis };
            if event.which != id {
                // Stop batching if a different gamepad interrupts us
                break;
            }
            // Remove the next event to batch
            unsafe { SDL_PeepEvents(&mut next, 1, SDL_GETEVENT, axis_motion, axis_motion) };
        }

        // Only send the gamepad state to the host if it's not in mouse emulation mode
        if self.gamepads[slot].mouse_emulation_timer.0 == 0 && dirty {
            self.send_gamepad_state(slot);
        }
    }

    pub(super) fn handle_gamepad_button_event(&mut self, event: &SDL_GamepadButtonEvent) {
        let Some(&flag) = BUTTON_MAP.get(event.button as usize) else {
            warn!("No mapping for gamepad button: {}", event.button);
            return;
        };
        let Some(slot) = self.find_gamepad(event.which) else {
            return;
        };

        let mut button = SDL_GamepadButton(event.button as i32);
        let mut flag = flag;
        if self.swap_face_buttons {
            button = match button {
                SDL_GAMEPAD_BUTTON_SOUTH => SDL_GAMEPAD_BUTTON_EAST,
                SDL_GAMEPAD_BUTTON_EAST => SDL_GAMEPAD_BUTTON_SOUTH,
                SDL_GAMEPAD_BUTTON_WEST => SDL_GAMEPAD_BUTTON_NORTH,
                SDL_GAMEPAD_BUTTON_NORTH => SDL_GAMEPAD_BUTTON_WEST,
                b => b,
            };
            flag = BUTTON_MAP[button.0 as usize];
        }

        let gamepad_mouse = self.gamepad_mouse;
        let state = &mut self.gamepads[slot];
        let emulating = state.mouse_emulation_timer.0 != 0;
        let mouse_button = match button {
            SDL_GAMEPAD_BUTTON_SOUTH => Some(BUTTON_LEFT),
            SDL_GAMEPAD_BUTTON_EAST => Some(BUTTON_RIGHT),
            SDL_GAMEPAD_BUTTON_WEST => Some(BUTTON_MIDDLE),
            SDL_GAMEPAD_BUTTON_LEFT_SHOULDER => Some(BUTTON_X1),
            SDL_GAMEPAD_BUTTON_RIGHT_SHOULDER => Some(BUTTON_X2),
            _ => None,
        };
        if event.down {
            state.buttons |= flag;
            if button == SDL_GAMEPAD_BUTTON_START {
                state.last_start_down_time = unsafe { SDL_GetTicks() };
            } else if emulating {
                if let Some(mouse_button) = mouse_button {
                    LiSendMouseButtonEvent(BUTTON_ACTION_PRESS, mouse_button);
                }
                match button {
                    SDL_GAMEPAD_BUTTON_DPAD_UP => LiSendScrollEvent(1),
                    SDL_GAMEPAD_BUTTON_DPAD_DOWN => LiSendScrollEvent(-1),
                    SDL_GAMEPAD_BUTTON_DPAD_RIGHT => LiSendHScrollEvent(1),
                    SDL_GAMEPAD_BUTTON_DPAD_LEFT => LiSendHScrollEvent(-1),
                    _ => 0,
                };
            }
        } else {
            state.buttons &= !flag;
            if button == SDL_GAMEPAD_BUTTON_START {
                if unsafe { SDL_GetTicks() } - state.last_start_down_time > MOUSE_EMULATION_LONG_PRESS_TIME {
                    if emulating {
                        unsafe { SDL_RemoveTimer(state.mouse_emulation_timer) };
                        state.mouse_emulation_timer = SDL_TimerID(0);
                        info!("Mouse emulation deactivated");
                        notify_mouse_emulation_mode(false);
                    } else if gamepad_mouse {
                        // Send the start button up event to the host, since we won't do it below
                        self.send_gamepad_state(slot);
                        // How long between polling the gamepad to send virtual mouse input
                        self.gamepads[slot].mouse_emulation_timer = add_timer(50, true);
                        info!("Mouse emulation active");
                        notify_mouse_emulation_mode(true);
                    }
                }
            } else if emulating && let Some(mouse_button) = mouse_button {
                LiSendMouseButtonEvent(BUTTON_ACTION_RELEASE, mouse_button);
            }
        }

        let state = &mut self.gamepads[slot];
        let (index, buttons) = (state.index as u8, state.buttons);
        // Handle Start+Select+L1+R1 as a gamepad quit combo
        if buttons == PLAY_FLAG | BACK_FLAG | LB_FLAG | RB_FLAG && std::env::var("NO_GAMEPAD_QUIT").as_deref() != Ok("1") {
            info!("Detected quit gamepad button combo");
            request_quit();
            // Clear buttons down on this gamepad
            LiSendMultiControllerEvent(index, self.gamepad_mask as u16, 0, 0, 0, 0, 0, 0, 0);
            return;
        }
        // Handle Select+L1+R1+Y as a gamepad quick menu combo
        if buttons == BACK_FLAG | LB_FLAG | RB_FLAG | Y_FLAG {
            info!("Detected quick menu toggle gamepad combo");
            // Clear buttons down on this gamepad before the menu takes over input
            state.buttons = 0;
            self.send_gamepad_state(slot);
            self.toggle_quick_menu();
            return;
        }
        // Handle Select+L1+R1+X as a gamepad overlay combo
        if buttons == BACK_FLAG | LB_FLAG | RB_FLAG | X_FLAG {
            info!("Detected stats toggle gamepad combo");
            crate::overlay::toggle_performance_overlay();
            // Clear buttons down on this gamepad
            LiSendMultiControllerEvent(index, self.gamepad_mask as u16, 0, 0, 0, 0, 0, 0, 0);
            return;
        }

        // Only send the gamepad state to the host if it's not in mouse emulation mode
        if self.gamepads[slot].mouse_emulation_timer.0 == 0 {
            self.send_gamepad_state(slot);
        }
    }

    pub(super) fn handle_gamepad_sensor_event(&mut self, event: &SDL_GamepadSensorEvent) {
        let Some(slot) = self.find_gamepad(event.which) else {
            return;
        };
        let state = &mut self.gamepads[slot];
        // SDL2's millisecond timestamps
        let timestamp = (event.timestamp / 1_000_000) as u32;
        let (period, last_data, last_time) = match SDL_SensorType(event.sensor) {
            SDL_SENSOR_ACCEL => (state.accel_report_period_ms, &mut state.last_accel_event_data, &mut state.last_accel_event_time),
            SDL_SENSOR_GYRO => (state.gyro_report_period_ms, &mut state.last_gyro_event_data, &mut state.last_gyro_event_time),
            _ => return,
        };
        // SDL_TICKS_PASSED(timestamp, last + period), and the data not bit for bit what was sent last
        if period == 0
            || (last_time.wrapping_add(period).wrapping_sub(timestamp) as i32) > 0
            || event.data.map(f32::to_bits) == last_data.map(f32::to_bits)
        {
            return;
        }
        *last_data = event.data;
        *last_time = timestamp;
        let [x, y, z] = event.data;
        if SDL_SensorType(event.sensor) == SDL_SENSOR_ACCEL {
            LiSendControllerMotionEvent(state.index as u8, LI_MOTION_TYPE_ACCEL, x, y, z);
        } else {
            // Convert rad/s to deg/s
            LiSendControllerMotionEvent(state.index as u8, LI_MOTION_TYPE_GYRO, x * 57.2957795, y * 57.2957795, z * 57.2957795);
        }
    }

    pub(super) fn handle_gamepad_touchpad_event(&mut self, event: &SDL_GamepadTouchpadEvent) {
        let Some(slot) = self.find_gamepad(event.which) else {
            return;
        };
        let event_type = match event.r#type {
            SDL_EVENT_GAMEPAD_TOUCHPAD_DOWN => LI_TOUCH_EVENT_DOWN,
            SDL_EVENT_GAMEPAD_TOUCHPAD_UP => LI_TOUCH_EVENT_UP,
            SDL_EVENT_GAMEPAD_TOUCHPAD_MOTION => LI_TOUCH_EVENT_MOVE,
            _ => return,
        };
        let index = self.gamepads[slot].index as u8;
        LiSendControllerTouchEvent2(index, event_type, event.touchpad as u8, event.finger as u32, event.x, event.y, event.pressure);
    }

    pub(super) fn handle_joystick_battery_event(&mut self, event: &SDL_JoyBatteryEvent) {
        let Some(slot) = self.find_gamepad(event.which) else {
            return;
        };
        // SDL's battery reporting capabilities are quite limited. Notably, we cannot
        // tell the battery level while charging (or even if a battery is present).
        // We also cannot tell the percentage of charge exactly in any case.
        let (state, percent) = match event.state {
            SDL_POWERSTATE_CHARGING | SDL_POWERSTATE_CHARGED => (LI_BATTERY_STATE_CHARGING, LI_BATTERY_PERCENTAGE_UNKNOWN),
            SDL_POWERSTATE_ON_BATTERY => get_discharging_battery(event.percent),
            _ => (LI_BATTERY_STATE_UNKNOWN, LI_BATTERY_PERCENTAGE_UNKNOWN),
        };
        LiSendControllerBatteryEvent(self.gamepads[slot].index as u8, state, percent);
    }

    pub(super) fn handle_gamepad_added(&mut self, which: SDL_JoystickID) {
        let gamepad = unsafe { SDL_OpenGamepad(which) };
        if gamepad.is_null() {
            error!("Failed to open gamepad: {}", get_sdl_error());
            return;
        }

        // SDL_EVENT_GAMEPAD_ADDED can be reported multiple times for the same
        // gamepad in rare cases
        if self.gamepads.iter().any(|g| g.gamepad == gamepad) {
            warn!("Received duplicate add event for controller: {}", which.0);
            unsafe { SDL_CloseGamepad(gamepad) };
            return;
        }

        // We used to use SDL_GetGamepadPlayerIndex() here but that
        // can lead to strange issues due to bugs in Windows where an Xbox
        // controller will join as player 2, even though no player 1 controller
        // is connected at all. This pretty much screws any attempt to use
        // the gamepad in single player games, so just assign them in order from 0.
        let Some(slot) = self.gamepads.iter().position(|g| g.gamepad.is_null()) else {
            error!("No open gamepad slots found!");
            unsafe { SDL_CloseGamepad(gamepad) };
            return;
        };

        let id = unsafe { SDL_GetGamepadID(gamepad) };
        let guid = get_guid_string(id);
        if is_ignored_device(&guid) {
            info!("Skipping ignored device with GUID: {guid}");
            unsafe { SDL_CloseGamepad(gamepad) };
            return;
        }

        let index = if self.multi_controller {
            // This will change indicators on the controller to show the assigned
            // player index. For Xbox 360 controllers, that means updating the LED
            // ring to light up the corresponding quadrant for this player.
            unsafe { SDL_SetGamepadPlayerIndex(gamepad, slot as i32) };
            slot as i16
        } else {
            // Always player 1 in single controller mode
            0
        };
        self.gamepads[slot] = GamepadState { gamepad, id, index, ..GamepadState::EMPTY };

        let props = unsafe { SDL_GetGamepadProperties(gamepad) };
        let has = |name: *const c_char| unsafe { SDL_GetBooleanProperty(props, name, false) };
        let (rumble, trigger_rumble) = (has(SDL_PROP_GAMEPAD_CAP_RUMBLE_BOOLEAN), has(SDL_PROP_GAMEPAD_CAP_TRIGGER_RUMBLE_BOOLEAN));

        let mapping = unsafe { SDL_GetGamepadMapping(gamepad) };
        let (vendor_id, product_id) = unsafe { (SDL_GetGamepadVendor(gamepad), SDL_GetGamepadProduct(gamepad)) };
        info!(
            "Gamepad {slot} (player {index}) is: {} (VID/PID: 0x{vendor_id:04x}/0x{product_id:04x}) (haptic capabilities: 0x{:x}) (mapping: {guid} -> {})",
            get_string(unsafe { SDL_GetGamepadName(gamepad) }),
            if rumble { 1 << 16 } else { 0 } | if trigger_rumble { 1 << 18 } else { 0 },
            get_string(mapping),
        );
        unsafe { SDL_free(mapping.cast()) };

        // Add this gamepad to the gamepad mask
        if self.multi_controller {
            // NB: Don't assert that it's unset here because we will already
            // have the mask set for initially attached gamepads to avoid confusing
            // apps running on the host.
            self.gamepad_mask |= 1 << index;
        }

        // We can provide enhanced controller information to the host PC
        // for it to use as a hint for the type of controller to emulate.
        let supported_button_flags = (0..BUTTON_MAP.len())
            .filter(|&i| unsafe { SDL_GamepadHasButton(gamepad, SDL_GamepadButton(i as i32)) })
            .fold(0, |flags, i| flags | BUTTON_MAP[i]);

        let mut capabilities = 0;
        // We assume these are analog triggers if the binding is to an axis rather than a button
        if [SDL_GAMEPAD_AXIS_LEFT_TRIGGER, SDL_GAMEPAD_AXIS_RIGHT_TRIGGER]
            .iter()
            .any(|axis| get_binding_input_type(gamepad, SDL_GAMEPAD_BINDTYPE_AXIS, axis.0) == SDL_GAMEPAD_BINDTYPE_AXIS)
        {
            capabilities |= LI_CCAP_ANALOG_TRIGGERS;
        }
        if rumble {
            capabilities |= LI_CCAP_RUMBLE;
        }
        if trigger_rumble {
            capabilities |= LI_CCAP_TRIGGER_RUMBLE;
        }
        let touchpads = unsafe { SDL_GetNumGamepadTouchpads(gamepad) };
        if touchpads > 0 {
            capabilities |= LI_CCAP_TOUCHPAD;
            if touchpads > 1 {
                capabilities |= LI_CCAP_DUAL_TOUCHPAD;
            }
        }
        if unsafe { SDL_GamepadHasSensor(gamepad, SDL_SENSOR_ACCEL) } {
            capabilities |= LI_CCAP_ACCEL;
        }
        if unsafe { SDL_GamepadHasSensor(gamepad, SDL_SENSOR_GYRO) } {
            capabilities |= LI_CCAP_GYRO;
        }
        capabilities |= LI_CCAP_BATTERY_STATE;
        if has(SDL_PROP_GAMEPAD_CAP_RGB_LED_BOOLEAN) {
            capabilities |= LI_CCAP_RGB_LED;
        }

        let controller_type = match unsafe { SDL_GetGamepadType(gamepad) } {
            SDL_GAMEPAD_TYPE_XBOX360 | SDL_GAMEPAD_TYPE_XBOXONE => LI_CTYPE_XBOX,
            SDL_GAMEPAD_TYPE_PS3 | SDL_GAMEPAD_TYPE_PS4 | SDL_GAMEPAD_TYPE_PS5 => LI_CTYPE_PS,
            SDL_GAMEPAD_TYPE_NINTENDO_SWITCH_PRO
            | SDL_GAMEPAD_TYPE_NINTENDO_SWITCH_JOYCON_LEFT
            | SDL_GAMEPAD_TYPE_NINTENDO_SWITCH_JOYCON_RIGHT
            | SDL_GAMEPAD_TYPE_NINTENDO_SWITCH_JOYCON_PAIR => LI_CTYPE_NINTENDO,
            // These Steam Controller VID/PID combos come from SDL's controller_list.h
            // TODO: Use SDL_GAMEPAD_TYPE_STEAM on SDL 3.6+
            _ if vendor_id == 0x28de
                && [0x1101, 0x1102, 0x1105, 0x1106, 0x1142, 0x1201, 0x1202, 0x1205, 0x1302, 0x1303, 0x1304, 0x1305].contains(&product_id) =>
            {
                LI_CTYPE_STEAM
            }
            _ => LI_CTYPE_UNKNOWN,
        };

        // If this is a PlayStation controller that doesn't have a touchpad button mapped,
        // we'll allow the Select+PS button combo to act as the touchpad.
        self.gamepads[slot].clickpad_button_emulation_enabled = controller_type == LI_CTYPE_PS
            && get_binding_input_type(gamepad, SDL_GAMEPAD_BINDTYPE_BUTTON, SDL_GAMEPAD_BUTTON_TOUCHPAD.0) == SDL_GAMEPAD_BINDTYPE_NONE;

        LiSendControllerArrivalEvent(index as u8, self.gamepad_mask as u16, controller_type, supported_button_flags as u32, capabilities);

        // Send a power level if it's known at this time
        let joystick = unsafe { SDL_GetGamepadJoystick(gamepad) };
        let battery = match unsafe { SDL_GetJoystickConnectionState(joystick) } {
            SDL_JOYSTICK_CONNECTION_WIRELESS => {
                let mut percent = -1;
                (unsafe { SDL_GetJoystickPowerInfo(joystick, &mut percent) } == SDL_POWERSTATE_ON_BATTERY)
                    .then(|| get_discharging_battery(percent))
            }
            SDL_JOYSTICK_CONNECTION_WIRED => Some((LI_BATTERY_STATE_CHARGING, LI_BATTERY_PERCENTAGE_UNKNOWN)),
            _ => None,
        };
        if let Some((state, percent)) = battery {
            LiSendControllerBatteryEvent(index as u8, state, percent);
        }
    }

    pub(super) fn handle_gamepad_removed(&mut self, which: SDL_JoystickID) {
        let Some(slot) = self.find_gamepad(which) else {
            return;
        };
        let state = &mut self.gamepads[slot];
        if state.mouse_emulation_timer.0 != 0 {
            notify_mouse_emulation_mode(false);
            unsafe { SDL_RemoveTimer(state.mouse_emulation_timer) };
        }
        unsafe { SDL_CloseGamepad(state.gamepad) };
        let index = state.index;

        // Remove this from the gamepad mask in MC-mode
        if self.multi_controller {
            self.gamepad_mask &= !(1 << index);
        }
        info!("Gamepad {index} is gone");

        // Send a final event to let the PC know this gamepad is gone
        LiSendMultiControllerEvent(index as u8, self.gamepad_mask as u16, 0, 0, 0, 0, 0, 0, 0);

        // Clear all remaining state from this slot
        self.gamepads[slot] = GamepadState::EMPTY;
    }

    pub(super) fn close_gamepads(&mut self) {
        for state in &mut self.gamepads {
            if state.mouse_emulation_timer.0 != 0 {
                notify_mouse_emulation_mode(false);
                unsafe { SDL_RemoveTimer(state.mouse_emulation_timer) };
            }
            if !state.gamepad.is_null() {
                unsafe { SDL_CloseGamepad(state.gamepad) };
            }
            *state = GamepadState::EMPTY;
        }
    }

    pub(super) fn rumble(&mut self, controller: u16, low_freq_motor: u16, high_freq_motor: u16) {
        if let Some(gamepad) = self.get_gamepad(controller) {
            unsafe { SDL_RumbleGamepad(gamepad, low_freq_motor, high_freq_motor, 30000) };
        }
    }

    pub(super) fn rumble_triggers(&mut self, controller: u16, left: u16, right: u16) {
        if let Some(gamepad) = self.get_gamepad(controller) {
            unsafe { SDL_RumbleGamepadTriggers(gamepad, left, right, 30000) };
        }
    }

    pub(super) fn set_motion_event_state(&mut self, controller: u16, motion_type: u8, mut report_rate_hz: u16) {
        if controller as usize >= MAX_GAMEPADS {
            return;
        }
        if let Some(limit) = get_env_int("SENSOR_REPORT_RATE_LIMIT_HZ").map(|l| l as u16)
            && report_rate_hz > limit
        {
            warn!("Sensor report rate limited to {limit} Hz by environment variable");
            report_rate_hz = limit;
        }
        let Some(gamepad) = self.get_gamepad(controller) else {
            return;
        };
        let state = &mut self.gamepads[controller as usize];
        let report_period_ms = if report_rate_hz != 0 { (1000 / report_rate_hz as u32).max(1) } else { 0 };
        let sensor = match motion_type {
            LI_MOTION_TYPE_ACCEL => {
                state.accel_report_period_ms = report_period_ms;
                SDL_SENSOR_ACCEL
            }
            LI_MOTION_TYPE_GYRO => {
                state.gyro_report_period_ms = report_period_ms;
                SDL_SENSOR_GYRO
            }
            _ => return,
        };
        unsafe { SDL_SetGamepadSensorEnabled(gamepad, sensor, report_rate_hz != 0) };
    }

    pub(super) fn set_controller_led(&mut self, controller: u16, r: u8, g: u8, b: u8) {
        if let Some(gamepad) = self.get_gamepad(controller) {
            unsafe { SDL_SetGamepadLED(gamepad, r, g, b) };
        }
    }

    pub(super) fn set_adaptive_triggers(&mut self, controller: u16, report: &[u8; DUALSENSE_OUTPUT_REPORT_SIZE]) {
        if let Some(gamepad) = self.get_gamepad(controller)
            && unsafe { SDL_GetGamepadType(gamepad) } == SDL_GAMEPAD_TYPE_PS5
        {
            unsafe { SDL_SendGamepadEffect(gamepad, report.as_ptr().cast(), report.len() as i32) };
        }
    }
}
