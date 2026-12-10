use sdl3_sys::everything::*;

pub fn get_attached_gamepad_mask(multi_controller: bool) -> i32 {
    if !multi_controller {
        // Player 1 is always present in non-MC mode
        return 0x1;
    }
    let mut count = 0;
    let gamepads = unsafe { SDL_GetGamepads(&mut count) };
    unsafe { SDL_free(gamepads.cast()) };
    (0..count.min(16)).fold(0, |mask, i| mask | 1 << i)
}
