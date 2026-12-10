use std::ffi::CStr;
use std::sync::OnceLock;

use sdl3_sys::everything::*;

use crate::session::get_sdl_error;

#[derive(Clone, Copy)]
struct Mode {
    w: i32,
    h: i32,
    pixel_density: f32,
    refresh_rate: f32,
}

impl Mode {
    fn from_sdl(mode: &SDL_DisplayMode) -> Mode {
        Mode { w: mode.w, h: mode.h, pixel_density: mode.pixel_density, refresh_rate: mode.refresh_rate }
    }

    fn get_refresh_rate(&self) -> i32 {
        self.refresh_rate.round() as i32
    }
}

fn get_fullscreen_display_modes(display: SDL_DisplayID) -> Vec<Mode> {
    let mut count = 0;
    let modes = unsafe { SDL_GetFullscreenDisplayModes(display, &mut count) };
    if modes.is_null() {
        return Vec::new();
    }
    let list = (0..count.max(0) as usize).filter_map(|i| unsafe { (*modes.add(i)).as_ref() }.map(Mode::from_sdl)).collect();
    unsafe { SDL_free(modes.cast()) };
    list
}

pub fn is_exclusive_fullscreen(window: *mut SDL_Window) -> bool {
    unsafe { SDL_GetWindowFlags(window) & SDL_WINDOW_FULLSCREEN != 0 && !SDL_GetWindowFullscreenMode(window).is_null() }
}

pub fn get_display_refresh_rate(window: *mut SDL_Window) -> i32 {
    let mut display = unsafe { SDL_GetDisplayForWindow(window) };
    if display.0 == 0 {
        error!("Failed to get current display: {}", get_sdl_error());
        display = unsafe { SDL_GetPrimaryDisplay() };
    }
    // The window's display mode in full-screen exclusive mode, the current one for windowed and borderless
    let mode = if is_exclusive_fullscreen(window) {
        unsafe { SDL_GetWindowFullscreenMode(window) }
    } else {
        unsafe { SDL_GetCurrentDisplayMode(display) }
    };
    let Some(mode) = (unsafe { mode.as_ref() }) else {
        error!("SDL_GetCurrentDisplayMode() failed: {}", get_sdl_error());
        return 60;
    };
    match Mode::from_sdl(mode).get_refresh_rate() {
        0 => {
            warn!("Refresh rate unknown; assuming 60 Hz");
            60
        }
        rate => rate,
    }
}

/// Whether the window manager reports usable display bounds (any display's differ from its full bounds)
pub fn has_display_usable_bounds() -> bool {
    static HAS_USABLE_BOUNDS: OnceLock<bool> = OnceLock::new();
    *HAS_USABLE_BOUNDS.get_or_init(|| {
        let mut count = 0;
        let displays = unsafe { SDL_GetDisplays(&mut count) };
        let found = (0..count.max(0) as usize).any(|i| {
            let display = unsafe { *displays.add(i) };
            let (mut bounds, mut usable) = (SDL_Rect::default(), SDL_Rect::default());
            if !unsafe { SDL_GetDisplayBounds(display, &mut bounds) } {
                warn!("SDL_GetDisplayBounds({}) failed: {}", display.0, get_sdl_error());
                return false;
            }
            if !unsafe { SDL_GetDisplayUsableBounds(display, &mut usable) } {
                warn!("SDL_GetDisplayUsableBounds({}) failed: {}", display.0, get_sdl_error());
                return false;
            }
            (bounds.x, bounds.y, bounds.w, bounds.h) != (usable.x, usable.y, usable.w, usable.h)
        });
        unsafe { SDL_free(displays.cast()) };
        found
    })
}

/// The display's native (unscaled) resolution
#[cfg(target_os = "macos")]
fn get_native_desktop_mode(display: SDL_DisplayID, desktop: Mode) -> Option<Mode> {
    use objc2_core_graphics::{CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyAllDisplayModes, CGDisplayMode, CGGetActiveDisplayList};

    // kDisplayModeNativeFlag (IOKit/graphics/IOGraphicsTypes.h)
    const NATIVE_FLAG: u32 = 0x0200_0000;
    let mut bounds = SDL_Rect::default();
    unsafe { SDL_GetDisplayBounds(display, &mut bounds) };
    let mut ids: [CGDirectDisplayID; 16] = [0; 16];
    let mut count = 0;
    unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    let id = ids[..count as usize].iter().copied().find(|&id| {
        let origin = CGDisplayBounds(id).origin;
        (origin.x as i32, origin.y as i32) == (bounds.x, bounds.y)
    })?;

    // Retina displays have non-native resolutions both below and above (!) their
    // native resolution, so it's impossible for us to figure out what's actually
    // native on macOS using the SDL API alone. We'll talk to CoreGraphics to
    // find the correct resolution and match it in our SDL list.
    let Some(cg_modes) = (unsafe { CGDisplayCopyAllDisplayModes(id, None) }) else {
        error!("CGDisplayCopyAllDisplayModes() returned NULL for display {}", display.0);
        return None;
    };
    let (mut w, mut h) = (0, 0);
    for i in 0..cg_modes.count() {
        let cg_mode = unsafe { cg_modes.value_at_index(i).cast::<CGDisplayMode>().as_ref() };
        if CGDisplayMode::io_flags(cg_mode) & NATIVE_FLAG != 0 {
            (w, h) = (CGDisplayMode::width(cg_mode) as i32, CGDisplayMode::height(cg_mode) as i32);
            break;
        }
    }
    Some(get_fullscreen_display_modes(display).into_iter().find(|m| (m.w, m.h) == (w, h)).unwrap_or(Mode {
        w,
        h,
        refresh_rate: 0.0,
        ..desktop
    }))
}

#[cfg(not(target_os = "macos"))]
fn get_native_desktop_mode(display: SDL_DisplayID, desktop: Mode) -> Option<Mode> {
    // Wayland reports a scaled desktop resolution; its first mode is the native one
    let driver = unsafe { SDL_GetCurrentVideoDriver().as_ref() }.map(|d| unsafe { CStr::from_ptr(d) });
    if driver == Some(c"wayland") {
        get_fullscreen_display_modes(display).first().copied()
    } else {
        Some(desktop)
    }
}

fn get_env_override(name: &str) -> Option<bool> {
    std::env::var(name).ok().and_then(|v| v.parse::<i32>().ok()).map(|v| v != 0)
}

/// GPUs on non-x86 hardware are assumed slow, except on macOS and Windows
pub fn is_gpu_slow() -> bool {
    get_env_override("GL_IS_SLOW").unwrap_or(cfg!(not(any(target_arch = "x86", target_arch = "x86_64", target_os = "macos", windows))))
}

/// Picks the display mode exclusive fullscreen switches to: the highest refresh rate the
/// stream's frame rate divides, at the desktop resolution or the closest to the video's.
/// `exclusive` sessions apply it to the window.
pub fn update_optimal_window_display_mode(window: *mut SDL_Window, exclusive: bool, video: (i32, i32), fps: i32) {
    let display = unsafe { SDL_GetDisplayForWindow(window) };
    let Some(desktop) = (unsafe { SDL_GetDesktopDisplayMode(display).as_ref() }).map(Mode::from_sdl) else {
        warn!("SDL_GetDesktopDisplayMode() failed: {}", get_sdl_error());
        return;
    };
    // If the scaled desktop resolution doesn't fit the video, use the native resolution of the panel
    let desktop = if desktop.w < video.0 || desktop.h < video.1 {
        match get_native_desktop_mode(display, desktop) {
            Some(native) => native,
            None => return,
        }
    } else {
        desktop
    };

    // On devices with slow GPUs, we will try to match the display mode
    // to the video stream to offload the scaling work to the display.
    //
    // We also try to match the video resolution if we're using KMSDRM,
    // because scaling on the display is generally higher quality than
    // scaling performed by drmModeSetPlane().
    let match_video = get_env_override("MATCH_DISPLAY_MODE_TO_VIDEO").unwrap_or_else(|| {
        let driver = unsafe { SDL_GetCurrentVideoDriver().as_ref() }.map(|d| unsafe { CStr::from_ptr(d) });
        is_gpu_slow() || driver == Some(c"KMSDRM")
    });

    let modes = get_fullscreen_display_modes(display);
    let mut best = Mode { refresh_rate: 0.0, ..desktop };
    if !match_video {
        // Start with the native desktop resolution and try to find
        // the highest refresh rate that our stream FPS evenly divides.
        for mode in modes.iter().filter(|m| (m.w, m.h) == (desktop.w, desktop.h) && m.get_refresh_rate() % fps == 0) {
            info!("Found display mode with desktop resolution: {}x{}x{}", mode.w, mode.h, mode.get_refresh_rate());
            if mode.get_refresh_rate() > best.get_refresh_rate() {
                best = *mode;
            }
        }
    }

    // If we didn't find a mode that matched the current resolution and
    // had a high enough refresh rate, start looking for lower resolution
    // modes that can meet the required refresh rate and minimum video
    // resolution. We will also try to pick a display mode that matches
    // aspect ratio closest to the video stream.
    if best.get_refresh_rate() == 0 {
        let mut best_aspect_ratio = 0.0f32;
        let video_aspect_ratio = video.0 as f32 / video.1 as f32;
        for mode in modes.iter().filter(|m| m.w >= video.0 && m.h >= video.1 && m.get_refresh_rate() % fps == 0) {
            let aspect_ratio = mode.w as f32 / mode.h as f32;
            info!("Found display mode with video resolution: {}x{}x{}", mode.w, mode.h, mode.get_refresh_rate());
            if mode.get_refresh_rate() >= best.get_refresh_rate()
                && (best_aspect_ratio == 0.0 || (video_aspect_ratio - aspect_ratio).abs() <= (video_aspect_ratio - best_aspect_ratio).abs())
            {
                best = *mode;
                best_aspect_ratio = aspect_ratio;
            }
        }
    }

    if best.get_refresh_rate() == 0 {
        // We may find no match if the user has moved a 120 FPS
        // stream onto a 60 Hz monitor (since no refresh rate can
        // divide our FPS setting). We'll stick to the default in
        // this case.
        warn!("No matching display mode found; using desktop mode");
        best = desktop;
    }

    if is_exclusive_fullscreen(window) {
        // Only print when the window is actually in full-screen exclusive mode,
        // otherwise we're not actually using the mode we've set here
        info!("Chosen best display mode: {}x{}x{}", best.w, best.h, best.get_refresh_rate());
    }
    // A mode set on a borderless window would turn its fullscreen exclusive
    if !exclusive {
        return;
    }
    let mut mode: SDL_DisplayMode = unsafe { std::mem::zeroed() };
    let found = unsafe { SDL_GetClosestFullscreenDisplayMode(display, best.w, best.h, best.refresh_rate, best.pixel_density > 1.0, &mut mode) };
    if !found || !unsafe { SDL_SetWindowFullscreenMode(window, &mode) } {
        warn!("Setting the fullscreen display mode failed: {}", get_sdl_error());
    }
}

