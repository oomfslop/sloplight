mod clipboard;
pub mod gamepad;
mod keyboard;
mod keyboard_language;
mod mappings;
mod mouse;
mod quick_menu;
mod touch;

pub use mouse::on_host_cursor;

use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_void};
use std::sync::atomic::AtomicBool;

use moonlight_common::*;
use sdl3_sys::everything::*;

use gamestream::http::NvHttp;

use crate::config::HelperConfig;
use crate::session::{self, UserEvent};

const CSK_OFF: i32 = 0;
const CSK_FULLSCREEN: i32 = 1;
const CSK_ALWAYS: i32 = 2;

/// What other threads hand the input handler through the SDL event queue
pub enum InputEvent {
    Timer(SDL_TimerID),
    Rumble { controller: u16, low_freq_motor: u16, high_freq_motor: u16 },
    RumbleTriggers { controller: u16, left: u16, right: u16 },
    MotionEventState { controller: u16, motion_type: u8, report_rate_hz: u16 },
    ControllerLed { controller: u16, r: u8, g: u8, b: u8 },
    AdaptiveTriggers { controller: u16, report: [u8; gamepad::DUALSENSE_OUTPUT_REPORT_SIZE] },
    HostCursor { cursor: HostCursor, pixels: Vec<u8> },
    ClipboardSynced(clipboard::SyncResult),
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    KeyboardLanguageChanged,
}

pub fn push_input_event(event: InputEvent) {
    let event = Box::into_raw(Box::new(event));
    if !session::push_user_event(UserEvent::Input, event.cast()) {
        drop(unsafe { Box::from_raw(event) });
    }
}

unsafe extern "C" fn push_timer_event(repeat: *mut c_void, timer: SDL_TimerID, interval: u32) -> u32 {
    push_input_event(InputEvent::Timer(timer));
    if repeat.is_null() { 0 } else { interval }
}

/// Timers fire on SDL's timer thread; their work happens on the main thread
/// when `Input::handle_input_event` gets `InputEvent::Timer` with their ID
fn add_timer(ms: u32, repeat: bool) -> SDL_TimerID {
    unsafe { SDL_AddTimer(ms, Some(push_timer_event), if repeat { 1 as *mut c_void } else { std::ptr::null_mut() }) }
}

fn get_env_int(name: &str) -> Option<i64> {
    std::env::var(name).ok()?.trim().parse().ok()
}

pub fn is_running_desktop_environment() -> bool {
    get_env_int("HAS_DESKTOP_ENVIRONMENT").is_none_or(|v| v != 0)
}

pub struct Input {
    window: *mut SDL_Window,
    stream_width: i32,
    stream_height: i32,

    multi_controller: bool,
    gamepad_mouse: bool,
    swap_mouse_buttons: bool,
    reverse_scroll_direction: bool,
    swap_face_buttons: bool,
    mouse_sensitivity: (f64, f64),
    /// Sub-pixel motion not sent yet
    mouse_remainder: (f64, f64),
    absolute_mouse_mode: bool,
    absolute_touch_mode: bool,

    mouse_was_in_video_region: bool,
    pending_mouse_buttons_all_up_on_video_region_leave: bool,
    pointer_region_lock_active: bool,
    pointer_region_lock_toggled_by_user: bool,
    fake_mouse_capture_active: bool,
    cursor_visible_while_captured: bool,
    /// Read by the trackpad monitor while the session waits for events
    trackpad_active: Box<AtomicBool>,
    #[cfg(target_os = "macos")]
    trackpad_watch: *mut c_void,
    host_cursor: Option<HostCursor>,
    /// Most recent first
    host_cursor_images: Vec<mouse::HostCursorImage>,
    host_sdl_cursor: *mut SDL_Cursor,

    keyboard_capture_active: bool,
    capture_sys_keys_mode: i32,
    /// (key code, extended modifier, flags) of every key the host has down
    keys_down: HashSet<(i16, c_char, c_char)>,
    /// App-window mode: Cmd shortcuts become the host's Ctrl ones
    swallow_command_key: bool,
    /// Ctrl held on the host for a Cmd shortcut
    cmd_ctrl_down: bool,
    /// Scancode -> the key and modifiers sent for it
    cmd_translated: HashMap<SDL_Scancode, (i16, c_char)>,
    special_key_combos: [(keyboard::KeyCombo, SDL_Keycode, SDL_Scancode, bool); 12],

    gamepad_mask: i32,
    gamepads: [gamepad::GamepadState; gamepad::MAX_GAMEPADS],

    touch: touch::TouchState,

    clipboard_sync_enabled: bool,
    clipboard: clipboard::ClipboardSync,
    quick_menu: quick_menu::QuickMenu,
    keyboard_language: keyboard_language::KeyboardLanguageSync,
}

impl Input {
    pub fn new(config: &HelperConfig, http: NvHttp, stream_width: i32, stream_height: i32, window: *mut SDL_Window) -> Input {
        let settings = &config.settings;
        let desktop = is_running_desktop_environment();
        unsafe {
            // Opt-out of SDL's built-in Alt+Tab handling while keyboard grab is enabled
            SDL_SetHint(SDL_HINT_ALLOW_ALT_TAB_WHILE_GRABBED, c"0".as_ptr());
            // Allow clicks to pass through to us when focusing the window. If we're in
            // absolute mouse mode, this will avoid the user having to click twice to
            // trigger a click on the host if the Moonlight window is not focused. In
            // relative mode, the click event will trigger the mouse to be recaptured.
            SDL_SetHint(SDL_HINT_MOUSE_FOCUS_CLICKTHROUGH, c"1".as_ptr());
        }
        let http = Some(http);
        let mut input = Input {
            window,
            stream_width,
            stream_height,
            multi_controller: settings.multi_controller,
            gamepad_mouse: settings.gamepad_mouse,
            swap_mouse_buttons: settings.swap_mouse_buttons,
            reverse_scroll_direction: settings.reverse_scroll_direction,
            swap_face_buttons: settings.swap_face_buttons,
            mouse_sensitivity: (
                if settings.mouse_sensitivity_x > 0.0 { settings.mouse_sensitivity_x } else { 1.0 },
                if settings.mouse_sensitivity_y > 0.0 { settings.mouse_sensitivity_y } else { 1.0 },
            ),
            mouse_remainder: (0.0, 0.0),
            absolute_mouse_mode: settings.absolute_mouse_mode,
            absolute_touch_mode: settings.absolute_touch_mode,
            mouse_was_in_video_region: false,
            pending_mouse_buttons_all_up_on_video_region_leave: false,
            pointer_region_lock_active: false,
            pointer_region_lock_toggled_by_user: false,
            fake_mouse_capture_active: false,
            cursor_visible_while_captured: false,
            trackpad_active: Box::new(AtomicBool::new(false)),
            #[cfg(target_os = "macos")]
            trackpad_watch: std::ptr::null_mut(),
            host_cursor: None,
            host_cursor_images: Vec::new(),
            host_sdl_cursor: std::ptr::null_mut(),
            keyboard_capture_active: false,
            // System keys are always captured when running without a DE
            capture_sys_keys_mode: if desktop { settings.capture_sys_keys_mode } else { CSK_ALWAYS },
            keys_down: HashSet::new(),
            swallow_command_key: config.app_window.is_some(),
            cmd_ctrl_down: false,
            cmd_translated: HashMap::new(),
            special_key_combos: keyboard::get_special_key_combos(desktop),
            // Initialize the gamepad mask with currently attached gamepads to avoid
            // causing gamepads to unexpectedly disappear and reappear on the host
            // during stream startup as we detect currently attached gamepads one at a time.
            gamepad_mask: gamepad::get_attached_gamepad_mask(settings.multi_controller),
            gamepads: [const { gamepad::GamepadState::EMPTY }; gamepad::MAX_GAMEPADS],
            touch: Default::default(),
            clipboard_sync_enabled: settings.clipboard_sync,
            clipboard: clipboard::ClipboardSync::new(&config.host, http.clone()),
            quick_menu: quick_menu::QuickMenu::new(&config.host),
            keyboard_language: keyboard_language::KeyboardLanguageSync::new(http),
        };

        if settings.hide_host_cursor || config.app_window.is_some() {
            // The host leaves its cursor out of the picture; ours stays visible.
            input.cursor_visible_while_captured = true;
            unsafe { SDL_ShowCursor() };
        }
        #[cfg(target_os = "macos")]
        if config.app_window.is_none() && settings.trackpad_gestures {
            input.watch_trackpad();
        }

        // Push our clipboard to the host at the start of the stream if enabled
        if input.clipboard_sync_enabled {
            input.clipboard.sync(clipboard::Direction::ToHost, false);
        }
        // Typing in the language picked here: now, and whenever another is picked
        input.keyboard_language.sync(true);
        input.keyboard_language.watch();
        input
    }

    pub fn handle_event(&mut self, event: &SDL_Event) {
        unsafe {
            match SDL_EventType(event.r#type) {
                SDL_EVENT_KEY_DOWN | SDL_EVENT_KEY_UP => {
                    if !self.handle_quick_menu_key_event(&event.key) {
                        self.handle_key_event(&event.key);
                    }
                }
                SDL_EVENT_MOUSE_MOTION => self.handle_mouse_motion_event(&event.motion),
                // Don't let clicks reach the host while the quick menu is open
                SDL_EVENT_MOUSE_BUTTON_DOWN | SDL_EVENT_MOUSE_BUTTON_UP if self.quick_menu.is_open() => {}
                SDL_EVENT_MOUSE_BUTTON_DOWN | SDL_EVENT_MOUSE_BUTTON_UP => self.handle_mouse_button_event(&event.button),
                SDL_EVENT_MOUSE_WHEEL => self.handle_mouse_wheel_event(&event.wheel),
                SDL_EVENT_GAMEPAD_AXIS_MOTION => self.handle_gamepad_axis_event(&event.gaxis),
                SDL_EVENT_GAMEPAD_BUTTON_DOWN | SDL_EVENT_GAMEPAD_BUTTON_UP => {
                    if !self.handle_quick_menu_gamepad_button_event(&event.gbutton) {
                        self.handle_gamepad_button_event(&event.gbutton);
                    }
                }
                SDL_EVENT_GAMEPAD_SENSOR_UPDATE => self.handle_gamepad_sensor_event(&event.gsensor),
                SDL_EVENT_GAMEPAD_TOUCHPAD_DOWN | SDL_EVENT_GAMEPAD_TOUCHPAD_UP | SDL_EVENT_GAMEPAD_TOUCHPAD_MOTION => {
                    self.handle_gamepad_touchpad_event(&event.gtouchpad)
                }
                SDL_EVENT_JOYSTICK_BATTERY_UPDATED => self.handle_joystick_battery_event(&event.jbattery),
                SDL_EVENT_GAMEPAD_ADDED => self.handle_gamepad_added(event.gdevice.which),
                SDL_EVENT_GAMEPAD_REMOVED => self.handle_gamepad_removed(event.gdevice.which),
                SDL_EVENT_JOYSTICK_ADDED => gamepad::handle_joystick_arrival(event.jdevice.which),
                SDL_EVENT_DISPLAY_ADDED | SDL_EVENT_DISPLAY_REMOVED => self.update_pointer_region_lock(),
                SDL_EVENT_FINGER_DOWN | SDL_EVENT_FINGER_MOTION | SDL_EVENT_FINGER_UP => self.handle_touch_finger_event(&event.tfinger),
                SDL_EVENT_WINDOW_RESIZED | SDL_EVENT_WINDOW_PIXEL_SIZE_CHANGED | SDL_EVENT_WINDOW_DISPLAY_CHANGED => {
                    self.update_host_cursor();
                    // The video region moved with the window size
                    self.update_pointer_region_lock();
                }
                _ => {}
            }
        }
    }

    pub fn handle_input_event(&mut self, event: InputEvent) {
        match event {
            InputEvent::Timer(timer) => self.handle_timer(timer),
            InputEvent::Rumble { controller, low_freq_motor, high_freq_motor } => self.rumble(controller, low_freq_motor, high_freq_motor),
            InputEvent::RumbleTriggers { controller, left, right } => self.rumble_triggers(controller, left, right),
            InputEvent::MotionEventState { controller, motion_type, report_rate_hz } => {
                self.set_motion_event_state(controller, motion_type, report_rate_hz)
            }
            InputEvent::ControllerLed { controller, r, g, b } => self.set_controller_led(controller, r, g, b),
            InputEvent::AdaptiveTriggers { controller, report } => self.set_adaptive_triggers(controller, &report),
            InputEvent::HostCursor { cursor, pixels } => self.set_host_cursor(cursor, pixels),
            InputEvent::ClipboardSynced(result) => {
                if let Some(toast) = self.clipboard.on_synced(result) {
                    self.show_toast(&toast);
                }
            }
            InputEvent::KeyboardLanguageChanged => self.keyboard_language.sync(false),
        }
    }

    fn handle_timer(&mut self, timer: SDL_TimerID) {
        if !self.handle_toast_timer(timer) && !self.handle_touch_timer(timer) {
            self.handle_mouse_emulation_timer(timer);
        }
    }

    pub fn notify_focus_lost(&mut self) {
        // Release mouse cursor when another window is activated (e.g. by using ALT+TAB).
        // This lets user to interact with our window's title bar and with the buttons in it.
        // Doing this while the window is full-screen breaks the transition out of FS
        // (desktop and exclusive), so we must check for that before releasing mouse capture.
        if unsafe { SDL_GetWindowFlags(self.window) } & SDL_WINDOW_FULLSCREEN == 0 && !self.absolute_mouse_mode {
            self.set_capture_active(false);
        }

        // Raise all keys that are currently pressed. If we don't do this, certain keys
        // used in shortcuts that cause focus loss (such as Alt+Tab) may get stuck down.
        self.raise_all_keys();

        // The user is probably about to use another window on this
        // machine, so grab whatever they copied on the host.
        if self.clipboard_sync_enabled {
            self.clipboard.sync(clipboard::Direction::FromHost, false);
        }
    }

    #[cfg(target_os = "macos")]
    pub fn sync_clipboard(&mut self, to_host: bool) {
        self.clipboard.sync(if to_host { clipboard::Direction::ToHost } else { clipboard::Direction::FromHost }, false);
    }

    pub fn notify_focus_gained(&mut self) {
        // Push anything copied while we were in the background to the host
        if self.clipboard_sync_enabled {
            self.clipboard.sync(clipboard::Direction::ToHost, false);
        }
        // (the host's layout may have been changed there meanwhile)
        self.keyboard_language.sync(true);
    }

    fn is_capture_active(&self) -> bool {
        // Some platforms don't support SDL_SetWindowRelativeMouseMode
        (unsafe { SDL_GetWindowRelativeMouseMode(self.window) }) || self.fake_mouse_capture_active
    }

    /// After entering or leaving full screen
    pub fn update_window_grabs(&mut self) {
        // Input handler might need to start/stop keyboard grab after changing modes
        self.update_keyboard_grab_state();
        // Input handler might need stop/stop mouse grab after changing modes
        self.update_pointer_region_lock();
    }

    fn update_keyboard_grab_state(&mut self) {
        let mut should_grab = self.capture_sys_keys_mode != CSK_OFF && self.is_capture_active();
        // Ungrab if it's fullscreen only and we left fullscreen
        if should_grab
            && self.capture_sys_keys_mode == CSK_FULLSCREEN
            && unsafe { SDL_GetWindowFlags(self.window) } & SDL_WINDOW_FULLSCREEN == 0
        {
            should_grab = false;
        }
        unsafe {
            // Don't close the window on Alt+F4 when keyboard grab is enabled
            SDL_SetHint(SDL_HINT_WINDOWS_CLOSE_ON_ALT_F4, if should_grab { c"0" } else { c"1" }.as_ptr());
            SDL_SetWindowKeyboardGrab(self.window, should_grab);
        }
        self.keyboard_capture_active = should_grab;
    }

    fn is_system_key_capture_active(&self) -> bool {
        if self.capture_sys_keys_mode == CSK_OFF || self.window.is_null() {
            return false;
        }
        // NB: We used to check SDL_WINDOW_KEYBOARD_GRABBED here, but this isn't
        // always set when capture "fails" on SDL3, even though the user may have
        // configured the compositor to pass through system keys to us anyway.
        // See issues #1776 and #1900 for details.
        let flags = unsafe { SDL_GetWindowFlags(self.window) };
        if flags & SDL_WINDOW_INPUT_FOCUS == 0 || !self.keyboard_capture_active {
            return false;
        }
        !(self.capture_sys_keys_mode == CSK_FULLSCREEN && flags & SDL_WINDOW_FULLSCREEN == 0)
    }

    pub fn set_capture_active(&mut self, active: bool) {
        if active {
            // If we're in relative mode, try to activate SDL's relative mouse mode
            if self.absolute_mouse_mode || !unsafe { SDL_SetWindowRelativeMouseMode(self.window, true) } {
                // Relative mouse mode didn't work or was disabled, so we'll just hide the cursor
                self.show_cursor(self.cursor_visible_while_captured);
                self.fake_mouse_capture_active = true;
            }

            // Synchronize the client and host cursor when activating absolute capture
            if self.absolute_mouse_mode {
                // We have to use SDL_GetGlobalMouseState() because macOS may not reflect
                // the new position of the mouse when outside the window.
                let (mut mouse_x, mut mouse_y) = (0.0, 0.0);
                let (mut window_x, mut window_y) = (0, 0);
                unsafe {
                    SDL_GetGlobalMouseState(&mut mouse_x, &mut mouse_y);
                    SDL_GetWindowPosition(self.window, &mut window_x, &mut window_y);
                }
                // Convert global mouse state to window-relative
                let (x, y) = (mouse_x as i32 - window_x, mouse_y as i32 - window_y);
                if self.is_mouse_in_video_region(x, y) {
                    // Synthesize a mouse event to synchronize the cursor
                    let mut motion: SDL_MouseMotionEvent = unsafe { std::mem::zeroed() };
                    motion.r#type = SDL_EVENT_MOUSE_MOTION;
                    motion.timestamp = unsafe { SDL_GetTicksNS() };
                    motion.windowID = unsafe { SDL_GetWindowID(self.window) };
                    motion.x = x as f32;
                    motion.y = y as f32;
                    self.handle_mouse_motion_event(&motion);
                }
            }
        } else if self.fake_mouse_capture_active {
            // Display the cursor again
            self.show_cursor(true);
            self.fake_mouse_capture_active = false;
        } else {
            unsafe { SDL_SetWindowRelativeMouseMode(self.window, false) };
        }

        self.update_trackpad_active();
        // Update mouse pointer region constraints
        self.update_pointer_region_lock();
        // Now update the keyboard grab
        self.update_keyboard_grab_state();
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        self.unwatch_trackpad();
        self.keyboard_language.stop_watching();
        self.close_gamepads();
        if !self.host_sdl_cursor.is_null() {
            unsafe { SDL_DestroyCursor(self.host_sdl_cursor) };
        }
        self.touch.remove_timers();
    }
}
