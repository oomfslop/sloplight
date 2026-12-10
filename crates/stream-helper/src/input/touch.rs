use sdl3_sys::everything::*;

pub fn handle_finger_event(event: &SDL_TouchFingerEvent) {
    // Trackpads report touches too; they go the mouse path
    if unsafe { SDL_GetTouchDeviceType(event.touchID) } != SDL_TOUCH_DEVICE_DIRECT {
        return;
    }
    // ponytail: touchscreen input is dropped until absolute/relative touch is ported
}
