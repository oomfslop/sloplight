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

/// Names of attached joysticks that look like gamepads SDL has no mapping for
pub fn get_unmapped_gamepads() -> String {
    if !unsafe { SDL_InitSubSystem(SDL_INIT_GAMEPAD) } {
        error!("SDL_InitSubSystem(SDL_INIT_GAMEPAD) failed: {}", crate::session::get_sdl_error());
    }
    let mut names = Vec::new();
    let mut count = 0;
    let joysticks = unsafe { SDL_GetJoysticks(&mut count) };
    for i in 0..count.max(0) as usize {
        let id = unsafe { *joysticks.add(i) };
        if unsafe { SDL_IsGamepad(id) } {
            continue;
        }
        let mut guid = [0 as std::ffi::c_char; 33];
        unsafe { SDL_GUIDToString(SDL_GetJoystickGUIDForID(id), guid.as_mut_ptr(), guid.len() as i32) };
        let guid = unsafe { std::ffi::CStr::from_ptr(guid.as_ptr()) }.to_string_lossy();
        let name = unsafe { SDL_GetJoystickNameForID(id).as_ref() }
            .map_or("<UNKNOWN>".into(), |n| unsafe { std::ffi::CStr::from_ptr(n) }.to_string_lossy().into_owned());
        info!("Unmapped joystick: {name} {guid}");
        let joystick = unsafe { SDL_OpenJoystick(id) };
        if joystick.is_null() {
            warn!("Unable to open joystick for query: {}", crate::session::get_sdl_error());
            continue;
        }
        let (axes, buttons, hats) =
            unsafe { (SDL_GetNumJoystickAxes(joystick), SDL_GetNumJoystickButtons(joystick), SDL_GetNumJoystickHats(joystick)) };
        info!("Number of axes: {axes} | Number of buttons: {buttons} | Number of hats: {hats}");
        if (4..=8).contains(&axes) && buttons >= 8 && hats <= 1 {
            warn!("Joystick likely to be an unmapped game controller");
            names.push(name);
        }
        unsafe { SDL_CloseJoystick(joystick) };
    }
    unsafe {
        SDL_free(joysticks.cast());
        SDL_QuitSubSystem(SDL_INIT_GAMEPAD);
        // Flush stale events so they aren't processed by the main session event loop
        SDL_FlushEvents(SDL_EVENT_JOYSTICK_ADDED.0, SDL_EVENT_JOYSTICK_REMOVED.0);
        SDL_FlushEvents(SDL_EVENT_GAMEPAD_ADDED.0, SDL_EVENT_GAMEPAD_REMAPPED.0);
    }
    names.join(", ")
}
