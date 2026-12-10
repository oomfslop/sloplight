use moonlight_common::*;
use sdl3_sys::everything::*;

use crate::config::Settings;

pub struct Mouse {
    window: *mut SDL_Window,
    absolute: bool,
    swap_buttons: bool,
    reverse_scroll: bool,
    sensitivity: (f64, f64),
    /// Sub-pixel motion not sent yet
    remainder: (f64, f64),
    capture_active: bool,
}

impl Mouse {
    pub fn new(settings: &Settings, window: *mut SDL_Window) -> Mouse {
        Mouse {
            window,
            absolute: settings.absolute_mouse_mode,
            swap_buttons: settings.swap_mouse_buttons,
            reverse_scroll: settings.reverse_scroll_direction,
            sensitivity: (settings.mouse_sensitivity_x, settings.mouse_sensitivity_y),
            remainder: (0.0, 0.0),
            capture_active: false,
        }
    }

    pub fn set_capture_active(&mut self, active: bool) {
        self.capture_active = active;
        unsafe { SDL_SetWindowRelativeMouseMode(self.window, active && !self.absolute) };
    }

    pub fn notify_focus_lost(&mut self) {
        // Release mouse cursor when another window is activated (e.g. by using ALT+TAB).
        // This lets user to interact with our window's title bar and with the buttons in it.
        // Doing this while the window is full-screen breaks the transition out of FS
        // (desktop and exclusive), so we must check for that before releasing mouse capture.
        if unsafe { SDL_GetWindowFlags(self.window) } & SDL_WINDOW_FULLSCREEN == 0 && !self.absolute {
            self.set_capture_active(false);
        }
    }

    pub fn handle_motion_event(&mut self, event: &SDL_MouseMotionEvent) {
        if !self.capture_active {
            return;
        }
        if self.absolute {
            let (mut w, mut h) = (0, 0);
            unsafe { SDL_GetWindowSize(self.window, &mut w, &mut h) };
            LiSendMousePositionEvent(event.x as i16, event.y as i16, w as i16, h as i16);
            return;
        }
        let x = self.remainder.0 + event.xrel as f64 * self.sensitivity.0;
        let y = self.remainder.1 + event.yrel as f64 * self.sensitivity.1;
        let (dx, dy) = (x.trunc(), y.trunc());
        self.remainder = (x - dx, y - dy);
        if dx != 0.0 || dy != 0.0 {
            LiSendMouseMoveEvent(dx as i16, dy as i16);
        }
    }

    pub fn handle_button_event(&mut self, event: &SDL_MouseButtonEvent) {
        if !self.capture_active {
            if event.down && event.button as i32 == SDL_BUTTON_LEFT {
                self.set_capture_active(true);
            }
            return;
        }
        let button = match event.button as i32 {
            SDL_BUTTON_LEFT if self.swap_buttons => BUTTON_RIGHT,
            SDL_BUTTON_LEFT => BUTTON_LEFT,
            SDL_BUTTON_MIDDLE => BUTTON_MIDDLE,
            SDL_BUTTON_RIGHT if self.swap_buttons => BUTTON_LEFT,
            SDL_BUTTON_RIGHT => BUTTON_RIGHT,
            SDL_BUTTON_X1 => BUTTON_X1,
            SDL_BUTTON_X2 => BUTTON_X2,
            _ => return,
        };
        LiSendMouseButtonEvent(if event.down { BUTTON_ACTION_PRESS } else { BUTTON_ACTION_RELEASE }, button);
    }

    pub fn handle_wheel_event(&mut self, event: &SDL_MouseWheelEvent) {
        if !self.capture_active {
            return;
        }
        let flip = if (event.direction == SDL_MOUSEWHEEL_FLIPPED) != self.reverse_scroll { -1.0 } else { 1.0 };
        let (x, y) = (event.x * flip * 120.0, event.y * flip * 120.0);
        if y != 0.0 {
            LiSendHighResScrollEvent(y.clamp(i16::MIN as f32, i16::MAX as f32) as i16);
        }
        if x != 0.0 {
            LiSendHighResHScrollEvent(x.clamp(i16::MIN as f32, i16::MAX as f32) as i16);
        }
    }
}
