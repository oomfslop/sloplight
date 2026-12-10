pub mod gamepad;
mod keyboard;
mod mouse;
mod touch;

use sdl3_sys::everything::*;

use crate::config::Settings;

pub struct Input {
    keyboard: keyboard::Keyboard,
    mouse: mouse::Mouse,
}

impl Input {
    pub fn new(settings: &Settings, window: *mut SDL_Window) -> Input {
        Input { keyboard: Default::default(), mouse: mouse::Mouse::new(settings, window) }
    }

    pub fn handle_event(&mut self, event: &SDL_Event) {
        unsafe {
            match SDL_EventType(event.r#type) {
                SDL_EVENT_KEY_DOWN | SDL_EVENT_KEY_UP => self.keyboard.handle_key_event(&event.key),
                SDL_EVENT_MOUSE_MOTION => self.mouse.handle_motion_event(&event.motion),
                SDL_EVENT_MOUSE_BUTTON_DOWN | SDL_EVENT_MOUSE_BUTTON_UP => self.mouse.handle_button_event(&event.button),
                SDL_EVENT_MOUSE_WHEEL => self.mouse.handle_wheel_event(&event.wheel),
                SDL_EVENT_FINGER_DOWN | SDL_EVENT_FINGER_MOTION | SDL_EVENT_FINGER_UP => touch::handle_finger_event(&event.tfinger),
                _ => {}
            }
        }
    }

    pub fn set_capture_active(&mut self, active: bool) {
        self.mouse.set_capture_active(active);
    }

    pub fn notify_focus_lost(&mut self) {
        self.mouse.notify_focus_lost();
        // Raise all keys that are currently pressed. If we don't do this, certain keys
        // used in shortcuts that cause focus loss (such as Alt+Tab) may get stuck down.
        self.keyboard.raise_all_keys();
    }

    pub fn raise_all_keys(&mut self) {
        self.keyboard.raise_all_keys();
    }
}
