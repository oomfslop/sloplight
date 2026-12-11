use std::ffi::CStr;

use moonlight_common::*;
use sdl3_sys::everything::*;

use super::{Input, add_timer};

const MAX_FINGERS: usize = 2;

#[derive(Default)]
pub struct TouchState {
    last_touch_down: SDL_TouchFingerEvent,
    last_touch_up: SDL_TouchFingerEvent,
    long_press_timer: SDL_TimerID,
    touch_down: [SDL_TouchFingerEvent; MAX_FINGERS],
    left_button_release_timer: SDL_TimerID,
    right_button_release_timer: SDL_TimerID,
    drag_timer: SDL_TimerID,
    drag_button: i32,
    num_fingers_down: usize,
}

impl TouchState {
    pub fn remove_timers(&mut self) {
        for timer in [self.long_press_timer, self.left_button_release_timer, self.right_button_release_timer, self.drag_timer] {
            unsafe { SDL_RemoveTimer(timer) };
        }
    }
}

/// SDL2's millisecond event timestamps, which the touch gestures are tuned for
fn get_timestamp_ms(event: &SDL_TouchFingerEvent) -> u32 {
    (event.timestamp / 1_000_000) as u32
}

fn get_distance(a: &SDL_TouchFingerEvent, b: &SDL_TouchFingerEvent) -> f32 {
    ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt()
}

fn get_touch_fingers(touch: SDL_TouchID) -> Vec<SDL_FingerID> {
    let mut count = 0;
    let fingers = unsafe { SDL_GetTouchFingers(touch, &mut count) };
    if fingers.is_null() {
        return Vec::new();
    }
    let ids = (0..count.max(0) as usize).map(|i| unsafe { (**fingers.add(i)).id }).collect();
    unsafe { SDL_free(fingers.cast()) };
    ids
}

/// Qt's qChecksum (CRC-16/X-25)
fn get_checksum(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &byte in data {
        crc ^= byte as u16;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0x8408 } else { crc >> 1 };
        }
    }
    !crc
}

impl Input {
    pub(super) fn handle_touch_finger_event(&mut self, event: &SDL_TouchFingerEvent) {
        if unsafe { SDL_GetTouchDeviceType(event.touchID) } != SDL_TOUCH_DEVICE_DIRECT {
            // Ignore anything that isn't a touchscreen. We may get callbacks
            // for trackpads, but we want to handle those in the mouse path.
            return;
        }
        if self.absolute_touch_mode {
            self.handle_absolute_finger_event(event);
        } else {
            self.handle_relative_finger_event(event);
        }
    }

    /// Is `timer` one of the touch gestures'?
    pub(super) fn handle_touch_timer(&mut self, timer: SDL_TimerID) -> bool {
        let t = &mut self.touch;
        if timer == t.long_press_timer {
            t.long_press_timer = SDL_TimerID(0);
            // Raise the left click and start a right click
            LiSendMouseButtonEvent(BUTTON_ACTION_RELEASE, BUTTON_LEFT);
            LiSendMouseButtonEvent(BUTTON_ACTION_PRESS, BUTTON_RIGHT);
        } else if timer == t.left_button_release_timer {
            t.left_button_release_timer = SDL_TimerID(0);
            LiSendMouseButtonEvent(BUTTON_ACTION_RELEASE, BUTTON_LEFT);
        } else if timer == t.right_button_release_timer {
            t.right_button_release_timer = SDL_TimerID(0);
            LiSendMouseButtonEvent(BUTTON_ACTION_RELEASE, BUTTON_RIGHT);
        } else if timer == t.drag_timer {
            t.drag_timer = SDL_TimerID(0);
            // Check how many fingers are down now to decide
            // which button to hold down
            match t.num_fingers_down {
                2 => t.drag_button = BUTTON_RIGHT,
                1 => t.drag_button = BUTTON_LEFT,
                _ => {}
            }
            LiSendMouseButtonEvent(BUTTON_ACTION_PRESS, t.drag_button);
        } else {
            return false;
        }
        true
    }

    fn handle_absolute_finger_event(&mut self, event: &SDL_TouchFingerEvent) {
        let (mut window_width, mut window_height) = (0, 0);
        unsafe { SDL_GetWindowSize(self.window, &mut window_width, &mut window_height) };
        let dst = self.get_video_region();

        // Scale window-relative events to be video-relative and clamp to video region
        let vidrelx = ((event.x * window_width as f32) as i32).clamp(dst.x, dst.x + dst.w) - dst.x;
        let vidrely = ((event.y * window_height as f32) as i32).clamp(dst.y, dst.y + dst.h) - dst.y;

        let event_type = match event.r#type {
            SDL_EVENT_FINGER_DOWN => LI_TOUCH_EVENT_DOWN,
            SDL_EVENT_FINGER_MOTION => LI_TOUCH_EVENT_MOVE,
            SDL_EVENT_FINGER_UP => LI_TOUCH_EVENT_UP,
            _ => return,
        };

        // If the pointer ID is larger than we can fit, just CRC it and use that as the ID.
        let pointer_id = u32::try_from(event.fingerID.0).unwrap_or_else(|_| get_checksum(&event.fingerID.0.to_ne_bytes()) as u32);

        // Try to send it as a native pen/touch event, otherwise fall back to our touch emulation
        if LiGetHostFeatureFlags() & LI_FF_PEN_TOUCH_EVENTS == 0 {
            self.emulate_absolute_finger_event(event);
            return;
        }
        // SDL will report "pen" as the name of pen input devices on Windows.
        // https://github.com/libsdl-org/SDL/pull/5926
        let name = unsafe { SDL_GetTouchDeviceName(event.touchID) };
        let is_pen = !name.is_null() && unsafe { CStr::from_ptr(name) } == c"pen";
        let (x, y) = (vidrelx as f32 / dst.w as f32, vidrely as f32 / dst.h as f32);
        if is_pen {
            LiSendPenEvent(event_type, LI_TOOL_TYPE_PEN, 0, x, y, event.pressure, 0.0, 0.0, LI_ROT_UNKNOWN, LI_TILT_UNKNOWN);
        } else {
            LiSendTouchEvent(event_type, pointer_id, x, y, event.pressure, 0.0, 0.0, LI_ROT_UNKNOWN);
        }
        #[cfg(windows)]
        {
            static DISABLE_FEEDBACK: std::sync::Once = std::sync::Once::new();
            DISABLE_FEEDBACK.call_once(|| disable_touch_feedback(self.window));
        }
    }

    fn emulate_absolute_finger_event(&mut self, event: &SDL_TouchFingerEvent) {
        // How long the fingers must be stationary to start a right click
        const LONG_PRESS_ACTIVATION_DELAY: u32 = 650;
        // How far the finger can move before it cancels a right click
        const LONG_PRESS_ACTIVATION_DELTA: f32 = 0.01;
        // How long the double tap deadzone stays in effect between touch up and touch down
        const DOUBLE_TAP_DEAD_ZONE_DELAY: u32 = 250;
        // How far the finger can move before it can override the double tap deadzone
        const DOUBLE_TAP_DEAD_ZONE_DELTA: f32 = 0.025;

        // Observations on Windows 10: x and y appear to be relative to 0,0 of the window client area.
        // Although SDL documentation states they are 0.0 - 1.0 float values, they can actually be higher
        // or lower than those values as touch events continue for touches started within the client area that
        // leave the client area during a drag motion.
        // dx and dy are deltas from the last touch event, not the first touch down.

        let down = event.r#type == SDL_EVENT_FINGER_DOWN;
        // Ignore touch down events with more than one finger
        if down && get_touch_fingers(event.touchID).len() > 1 {
            return;
        }
        // Ignore touch move and touch up events from the non-primary finger
        if !down && event.fingerID != self.touch.last_touch_down.fingerID {
            return;
        }

        let (mut window_width, mut window_height) = (0, 0);
        unsafe { SDL_GetWindowSize(self.window, &mut window_width, &mut window_height) };
        let dst = self.get_video_region();

        let t = &mut self.touch;
        if get_distance(event, &t.last_touch_down) > LONG_PRESS_ACTIVATION_DELTA {
            // Moved too far since touch down. Cancel the long press timer.
            unsafe { SDL_RemoveTimer(t.long_press_timer) };
            t.long_press_timer = SDL_TimerID(0);
        }

        // Don't reposition for finger down events within the deadzone. This makes double-clicking easier.
        if !down
            || get_timestamp_ms(event).wrapping_sub(get_timestamp_ms(&t.last_touch_up)) > DOUBLE_TAP_DEAD_ZONE_DELAY
            || get_distance(event, &t.last_touch_up) > DOUBLE_TAP_DEAD_ZONE_DELTA
        {
            // Scale window-relative events to be video-relative and clamp to video region
            let x = ((event.x * window_width as f32) as i32).clamp(dst.x, dst.x + dst.w);
            let y = ((event.y * window_height as f32) as i32).clamp(dst.y, dst.y + dst.h);
            // Update the cursor position relative to the video region
            LiSendMousePositionEvent((x - dst.x) as i16, (y - dst.y) as i16, dst.w as i16, dst.h as i16);
        }

        match event.r#type {
            SDL_EVENT_FINGER_DOWN => {
                t.last_touch_down = *event;
                // Start/restart the long press timer
                unsafe { SDL_RemoveTimer(t.long_press_timer) };
                t.long_press_timer = add_timer(LONG_PRESS_ACTIVATION_DELAY, false);
                // Left button down on finger down
                LiSendMouseButtonEvent(BUTTON_ACTION_PRESS, BUTTON_LEFT);
            }
            SDL_EVENT_FINGER_UP => {
                t.last_touch_up = *event;
                // Cancel the long press timer
                unsafe { SDL_RemoveTimer(t.long_press_timer) };
                t.long_press_timer = SDL_TimerID(0);
                // Left button up on finger up
                LiSendMouseButtonEvent(BUTTON_ACTION_RELEASE, BUTTON_LEFT);
                // Raise right button too in case we triggered a long press gesture
                LiSendMouseButtonEvent(BUTTON_ACTION_RELEASE, BUTTON_RIGHT);
            }
            _ => {}
        }
    }

    fn handle_relative_finger_event(&mut self, event: &SDL_TouchFingerEvent) {
        // How long the mouse button will be pressed for a tap to click gesture
        const TAP_BUTTON_RELEASE_DELAY: u32 = 100;
        // How long the fingers must be stationary to start a drag
        const DRAG_ACTIVATION_DELAY: u32 = 650;
        // How far the finger can move before it cancels a drag or tap
        const DEAD_ZONE_DELTA: f32 = 0.01;

        // Observations on Windows 10: x and y appear to be relative to 0,0 of the window client area.
        // Although SDL documentation states they are 0.0 - 1.0 float values, they can actually be higher
        // or lower than those values as touch events continue for touches started within the client area that
        // leave the client area during a drag motion.
        // dx and dy are deltas from the last touch event, not the first touch down.

        let kind = event.r#type;
        let (stream_width, stream_height) = (self.stream_width, self.stream_height);
        let t = &mut self.touch;
        // Determine the index of this finger using our list
        // of fingers that are currently active on screen.
        // This is also required to handle finger up which
        // where the finger will not be in SDL_GetTouchFingers()
        // anymore.
        let finger_index = if kind != SDL_EVENT_FINGER_DOWN {
            t.touch_down.iter().position(|e| e.fingerID == event.fingerID)
        } else {
            // Resolve the new finger by determining the ID of each
            // finger on the display.
            get_touch_fingers(event.touchID).iter().position(|&id| id == event.fingerID)
        };
        let Some(finger_index) = finger_index.filter(|&i| i < MAX_FINGERS) else {
            // Too many fingers
            return;
        };

        // Handle cursor motion based on the position of the
        // primary finger on screen
        if finger_index == 0 {
            // The event x and y values are relative to our window width
            // and height. However, we want to scale them to be relative
            // to the host resolution. Fortunately this is easy since we
            // already have normalized values. We'll just multiply them
            // by the stream dimensions to get real X and Y values rather
            // than the client window dimensions.
            let delta_x = (event.dx * stream_width as f32) as i16;
            let delta_y = (event.dy * stream_height as f32) as i16;
            if delta_x != 0 || delta_y != 0 {
                LiSendMouseMoveEvent(delta_x, delta_y);
            }
        }

        // Start a drag timer when primary or secondary
        // fingers go down
        if kind == SDL_EVENT_FINGER_DOWN {
            unsafe { SDL_RemoveTimer(t.drag_timer) };
            t.drag_timer = add_timer(DRAG_ACTIVATION_DELAY, false);
        }

        if kind == SDL_EVENT_FINGER_MOTION {
            // If it's outside the deadzone delta, cancel drags and taps
            if get_distance(event, &t.touch_down[finger_index]) > DEAD_ZONE_DELTA {
                unsafe { SDL_RemoveTimer(t.drag_timer) };
                t.drag_timer = SDL_TimerID(0);
                // This effectively cancels the tap logic below
                t.touch_down[finger_index].timestamp = 0;
            }
        }

        if kind == SDL_EVENT_FINGER_UP {
            // Cancel the drag timer on finger up
            unsafe { SDL_RemoveTimer(t.drag_timer) };
            t.drag_timer = SDL_TimerID(0);

            let now = get_timestamp_ms(event);
            if t.drag_button != 0 {
                // Release any drag
                LiSendMouseButtonEvent(BUTTON_ACTION_RELEASE, t.drag_button);
                t.drag_button = 0;
            } else if now.wrapping_sub(get_timestamp_ms(&t.touch_down[1])) < 250 {
                // 2 finger tap
                // Zero timestamp of the primary finger to ensure we won't
                // generate a left click if the primary finger comes up soon.
                t.touch_down[0].timestamp = 0;
                // Press down the right mouse button
                LiSendMouseButtonEvent(BUTTON_ACTION_PRESS, BUTTON_RIGHT);
                // Queue a timer to release it in 100 ms
                unsafe { SDL_RemoveTimer(t.right_button_release_timer) };
                t.right_button_release_timer = add_timer(TAP_BUTTON_RELEASE_DELAY, false);
            } else if now.wrapping_sub(get_timestamp_ms(&t.touch_down[0])) < 250 {
                // 1 finger tap
                // Press down the left mouse button
                LiSendMouseButtonEvent(BUTTON_ACTION_PRESS, BUTTON_LEFT);
                // Queue a timer to release it in 100 ms
                unsafe { SDL_RemoveTimer(t.left_button_release_timer) };
                t.left_button_release_timer = add_timer(TAP_BUTTON_RELEASE_DELAY, false);
            }
        }

        t.num_fingers_down = get_touch_fingers(event.touchID).len();

        match kind {
            SDL_EVENT_FINGER_DOWN => t.touch_down[finger_index] = *event,
            SDL_EVENT_FINGER_UP => t.touch_down[finger_index] = Default::default(),
            _ => {}
        }
    }
}

/// The host shows its own feedback for the touches we pass on
#[cfg(windows)]
fn disable_touch_feedback(window: *mut SDL_Window) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Controls::*;
    use windows::core::BOOL;

    let hwnd = unsafe { SDL_GetPointerProperty(SDL_GetWindowProperties(window), SDL_PROP_WINDOW_WIN32_HWND_POINTER, std::ptr::null_mut()) };
    for feedback in [
        FEEDBACK_TOUCH_CONTACTVISUALIZATION,
        FEEDBACK_PEN_BARRELVISUALIZATION,
        FEEDBACK_PEN_TAP,
        FEEDBACK_PEN_DOUBLETAP,
        FEEDBACK_PEN_PRESSANDHOLD,
        FEEDBACK_PEN_RIGHTTAP,
        FEEDBACK_TOUCH_TAP,
        FEEDBACK_TOUCH_DOUBLETAP,
        FEEDBACK_TOUCH_PRESSANDHOLD,
        FEEDBACK_TOUCH_RIGHTTAP,
        FEEDBACK_GESTURE_PRESSANDTAP,
    ] {
        let enabled = BOOL(0);
        let _ = unsafe { SetWindowFeedbackSetting(HWND(hwnd), feedback, 0, size_of::<BOOL>() as u32, Some((&raw const enabled).cast())) };
    }
}
