#[cfg(target_os = "macos")]
use std::ffi::c_void;
use std::sync::atomic::Ordering;

use moonlight_common::*;
use sdl3_sys::everything::*;

use super::{Input, InputEvent, push_input_event};

pub struct HostCursorImage {
    id: u64,
    hot_x: u16,
    hot_y: u16,
    width: u16,
    height: u16,
    scale_shift: u8,
    bgra: Vec<u8>,
}

pub unsafe extern "C" fn on_host_cursor(cursor: *const HostCursor) {
    let mut cursor = unsafe { *cursor };
    let pixels = if cursor.bgra.is_null() {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(cursor.bgra, cursor.width as usize * cursor.height as usize * 4) }.to_vec()
    };
    cursor.bgra = std::ptr::null();
    push_input_event(InputEvent::HostCursor { cursor, pixels });
}

#[cfg(target_os = "macos")]
extern "C" fn is_trackpad_active(active: *mut c_void) -> bool {
    unsafe { &*active.cast::<std::sync::atomic::AtomicBool>() }.load(Ordering::Relaxed)
}

impl Input {
    pub(super) fn show_cursor(&self, visible: bool) {
        unsafe {
            if visible {
                SDL_ShowCursor();
            } else {
                SDL_HideCursor();
            }
        }
    }

    /// The part of the window the video fills, letterboxed to the stream's aspect ratio
    pub(super) fn get_video_region(&self) -> SDL_Rect {
        let (mut w, mut h) = (0, 0);
        unsafe { SDL_GetWindowSize(self.window, &mut w, &mut h) };
        get_video_region(self.stream_width, self.stream_height, w, h)
    }

    pub(super) fn is_mouse_in_video_region(&self, x: i32, y: i32) -> bool {
        let dst = self.get_video_region();
        (dst.x..=dst.x + dst.w).contains(&x) && (dst.y..=dst.y + dst.h).contains(&y)
    }

    pub(super) fn handle_mouse_button_event(&mut self, event: &SDL_MouseButtonEvent) {
        let (x, y) = (event.x.round() as i32, event.y.round() as i32);
        if event.which == SDL_TOUCH_MOUSEID {
            // Ignore synthetic mouse events
            return;
        } else if !self.is_capture_active() {
            if event.button as i32 == SDL_BUTTON_LEFT && !event.down && self.is_mouse_in_video_region(x, y) {
                // Capture the mouse again if clicked when unbound.
                // We start capture on left button released instead of
                // pressed to avoid sending an errant mouse button released
                // event to the host when clicking into our window (since
                // the pressed event was consumed by this code).
                self.set_capture_active(true);
            }
            // Not capturing
            return;
        } else if self.absolute_mouse_mode && !self.is_mouse_in_video_region(x, y) && event.down {
            // Ignore button presses outside the video region, but allow button releases
            return;
        }

        let button = match event.button as i32 {
            SDL_BUTTON_LEFT if self.swap_mouse_buttons => BUTTON_RIGHT,
            SDL_BUTTON_LEFT => BUTTON_LEFT,
            SDL_BUTTON_MIDDLE => BUTTON_MIDDLE,
            SDL_BUTTON_RIGHT if self.swap_mouse_buttons => BUTTON_LEFT,
            SDL_BUTTON_RIGHT => BUTTON_RIGHT,
            SDL_BUTTON_X1 => BUTTON_X1,
            SDL_BUTTON_X2 => BUTTON_X2,
            button => {
                info!("Unhandled button event: {button}");
                return;
            }
        };
        LiSendMouseButtonEvent(if event.down { BUTTON_ACTION_PRESS } else { BUTTON_ACTION_RELEASE }, button);
    }

    pub(super) fn handle_mouse_motion_event(&mut self, event: &SDL_MouseMotionEvent) {
        if !self.is_capture_active() {
            // Not capturing
            return;
        } else if event.which == SDL_TOUCH_MOUSEID {
            // Ignore synthetic mouse events
            return;
        }

        // Batch all pending mouse motion events to save CPU time
        let (mut x, mut y, mut xrel, mut yrel) = (event.x, event.y, event.xrel, event.yrel);
        let mut next: SDL_Event = unsafe { std::mem::zeroed() };
        while unsafe { SDL_PeepEvents(&mut next, 1, SDL_GETEVENT, SDL_EVENT_MOUSE_MOTION.0, SDL_EVENT_MOUSE_MOTION.0) } > 0 {
            let event = unsafe { &next.motion };
            // Ignore synthetic mouse events
            if event.which != SDL_TOUCH_MOUSEID {
                (x, y) = (event.x, event.y);
                xrel += event.xrel;
                yrel += event.yrel;
            }
        }

        if !self.absolute_mouse_mode {
            let dx = xrel as f64 * self.mouse_sensitivity.0 + self.mouse_remainder.0;
            let dy = yrel as f64 * self.mouse_sensitivity.1 + self.mouse_remainder.1;
            self.mouse_remainder = (dx - dx.trunc(), dy - dy.trunc());
            if dx.trunc() != 0.0 || dy.trunc() != 0.0 {
                LiSendMouseMoveEvent(dx.trunc() as i16, dy.trunc() as i16);
            }
            return;
        }

        let (x, y) = (x.round() as i32, y.round() as i32);
        let dst = self.get_video_region();
        let in_video_region = self.is_mouse_in_video_region(x, y);
        // Clamp motion to the video region
        let x = (x - dst.x).max(0).min(dst.w);
        let y = (y - dst.y).max(0).min(dst.h);

        // Send the mouse position update if one of the following is true:
        // a) it is in the video region now
        // b) it just left the video region (to ensure the mouse is clamped to the video boundary)
        // c) a mouse button is still down from before the cursor left the video region (to allow smooth dragging)
        let buttons = unsafe { SDL_GetMouseState(std::ptr::null_mut(), std::ptr::null_mut()) };
        if buttons.0 == 0 {
            self.pending_mouse_buttons_all_up_on_video_region_leave = false;
        }
        if in_video_region || self.mouse_was_in_video_region || self.pending_mouse_buttons_all_up_on_video_region_leave {
            LiSendMousePositionEvent(x as i16, y as i16, dst.w as i16, dst.h as i16);
        }

        // Adjust the cursor visibility if applicable
        if in_video_region != self.mouse_was_in_video_region {
            self.show_cursor(!in_video_region || self.cursor_visible_while_captured);
            if !in_video_region && buttons.0 != 0 {
                // If we still have a button pressed on leave, wait for that to come up
                // before we stop sending mouse position events.
                self.pending_mouse_buttons_all_up_on_video_region_leave = true;
            }
        }
        self.mouse_was_in_video_region = in_video_region;
    }

    pub(super) fn handle_mouse_wheel_event(&mut self, event: &SDL_MouseWheelEvent) {
        if !self.is_capture_active() {
            // Not capturing
            return;
        } else if event.which == SDL_TOUCH_MOUSEID {
            // Ignore synthetic mouse events
            return;
        }

        if self.absolute_mouse_mode {
            let (mut x, mut y) = (0.0, 0.0);
            unsafe { SDL_GetMouseState(&mut x, &mut y) };
            if !self.is_mouse_in_video_region(x as i32, y as i32) {
                // Ignore scroll events outside the video region
                return;
            }
        }

        let reverse = if self.reverse_scroll_direction { -1.0 } else { 1.0 };
        // HACK: Clamp the scroll values on macOS to prevent OS scroll acceleration
        // from generating wild scroll deltas when scrolling quickly.
        let clamp = |v: f32| if cfg!(target_os = "macos") { v.clamp(-1.0, 1.0) } else { v };
        if event.y != 0.0 {
            LiSendHighResScrollEvent((clamp(event.y * reverse) * 120.0) as i16); // WHEEL_DELTA
        }
        if event.x != 0.0 {
            LiSendHighResHScrollEvent((clamp(event.x * reverse) * 120.0) as i16); // WHEEL_DELTA
        }
    }

    pub(super) fn update_pointer_region_lock(&mut self) {
        // Pointer region lock is irrelevant in relative mouse mode
        if unsafe { SDL_GetWindowRelativeMouseMode(self.window) } {
            return;
        }

        // Our pointer lock behavior tracks with the fullscreen mode unless the user has
        // toggled it themselves using the keyboard shortcut. If that's the case, they
        // have full control over it and we don't touch it anymore.
        if !self.pointer_region_lock_toggled_by_user {
            // Lock the pointer in true full-screen mode or in any fullscreen mode when only a single monitor is present
            let full_screen = unsafe { SDL_GetWindowFlags(self.window) } & SDL_WINDOW_FULLSCREEN != 0;
            let exclusive = full_screen && !unsafe { SDL_GetWindowFullscreenMode(self.window) }.is_null();
            let mut displays = 0;
            unsafe { SDL_free(SDL_GetDisplays(&mut displays).cast()) };
            self.pointer_region_lock_active = exclusive || (full_screen && displays == 1);
        }

        // If region lock is enabled, grab the cursor so it can't accidentally leave our window.
        let region = (self.is_capture_active() && self.pointer_region_lock_active).then(|| self.get_video_region());
        unsafe { SDL_SetWindowMouseRect(self.window, region.as_ref().map_or(std::ptr::null(), |r| r)) };
    }

    pub(super) fn update_trackpad_active(&self) {
        // Touchpad gestures go where the host pointer is, so only while it follows ours
        self.trackpad_active.store(self.is_capture_active() && self.absolute_mouse_mode, Ordering::Relaxed);
    }

    /// The trackpad's two-finger gestures over the window go to the host as its own touchpad's
    #[cfg(target_os = "macos")]
    pub(super) fn watch_trackpad(&mut self) {
        let props = unsafe { SDL_GetWindowProperties(self.window) };
        let ns_window = unsafe { SDL_GetPointerProperty(props, SDL_PROP_WINDOW_COCOA_WINDOW_POINTER, std::ptr::null_mut()) };
        let active = (&*self.trackpad_active as *const std::sync::atomic::AtomicBool).cast_mut().cast();
        self.trackpad_watch = unsafe { deskwm::deskwm_trackpad_watch(ns_window, Some(is_trackpad_active), active) };
    }

    #[cfg(target_os = "macos")]
    pub(super) fn unwatch_trackpad(&mut self) {
        unsafe { deskwm::deskwm_trackpad_unwatch(self.trackpad_watch) };
        self.trackpad_watch = std::ptr::null_mut();
    }

    /// The host's cursor becomes ours; when the host hides it, the mouse goes relative.
    pub(super) fn set_host_cursor(&mut self, cursor: HostCursor, pixels: Vec<u8>) {
        if cursor.visible && cursor.image_id != 0 {
            let cached = self.host_cursor_images.iter().position(|image| image.id == cursor.image_id);
            let mut image = HostCursorImage {
                id: cursor.image_id,
                hot_x: cursor.hot_x,
                hot_y: cursor.hot_y,
                width: cursor.width,
                height: cursor.height,
                scale_shift: cursor.scale_shift,
                bgra: pixels,
            };
            let cached = cached.map(|i| self.host_cursor_images.remove(i));
            if image.bgra.is_empty() {
                match cached {
                    Some(cached) => image = cached,
                    None => warn!("Host cursor image {:x} isn't cached", cursor.image_id),
                }
            }
            self.host_cursor_images.insert(0, image);
            self.host_cursor_images.truncate(ML_HOST_CURSOR_CACHE_SIZE);
        }
        self.host_cursor = Some(cursor);

        self.update_host_cursor();

        if self.absolute_mouse_mode == cursor.visible {
            return;
        }
        let captured = self.is_capture_active();
        if captured {
            self.set_capture_active(false);
        }
        self.absolute_mouse_mode = cursor.visible;
        if captured {
            if cursor.visible
                && cursor.display_width != 0
                && cursor.display_height != 0
                && unsafe { SDL_GetWindowFlags(self.window) } & SDL_WINDOW_INPUT_FOCUS != 0
            {
                // Put our cursor where the host's is, so capture doesn't move the host's to ours
                let dst = self.get_video_region();
                let x = dst.x + cursor.x as i32 * dst.w / cursor.display_width as i32;
                let y = dst.y + cursor.y as i32 * dst.h / cursor.display_height as i32;
                unsafe { SDL_WarpMouseInWindow(self.window, x as f32, y as f32) };
            }
            self.set_capture_active(true);
        }
    }

    pub(super) fn update_host_cursor(&mut self) {
        let Some(host) = self.host_cursor.filter(|c| c.visible) else {
            return;
        };

        let system_cursor = match host.system_cursor {
            32512 => Some(SDL_SYSTEM_CURSOR_DEFAULT),
            32513 => Some(SDL_SYSTEM_CURSOR_TEXT),
            32514 => Some(SDL_SYSTEM_CURSOR_WAIT),
            32515 => Some(SDL_SYSTEM_CURSOR_CROSSHAIR),
            32642 => Some(SDL_SYSTEM_CURSOR_NWSE_RESIZE),
            32643 => Some(SDL_SYSTEM_CURSOR_NESW_RESIZE),
            32644 => Some(SDL_SYSTEM_CURSOR_EW_RESIZE),
            32645 => Some(SDL_SYSTEM_CURSOR_NS_RESIZE),
            32646 => Some(SDL_SYSTEM_CURSOR_MOVE),
            32648 => Some(SDL_SYSTEM_CURSOR_NOT_ALLOWED),
            32649 => Some(SDL_SYSTEM_CURSOR_POINTER),
            32650 => Some(SDL_SYSTEM_CURSOR_PROGRESS),
            _ => None,
        };
        let mut cursor = system_cursor.map_or(std::ptr::null_mut(), |c| unsafe { SDL_CreateSystemCursor(c) });
        if let Some(image) = self.host_cursor_images.first().filter(|i| {
            cursor.is_null() && host.image_id != 0 && i.id == host.image_id && !i.bgra.is_empty()
        }) {
            cursor = self.create_image_cursor(&host, image);
        }

        unsafe {
            SDL_SetCursor(if cursor.is_null() { SDL_GetDefaultCursor() } else { cursor });
            if !self.host_sdl_cursor.is_null() {
                SDL_DestroyCursor(self.host_sdl_cursor);
            }
        }
        self.host_sdl_cursor = cursor;
    }

    fn create_image_cursor(&self, host: &HostCursor, image: &HostCursorImage) -> *mut SDL_Cursor {
        let (mut window_width, mut window_height, mut pixel_width, mut pixel_height) = (0, 0, 0, 0);
        unsafe {
            SDL_GetWindowSize(self.window, &mut window_width, &mut window_height);
            SDL_GetWindowSizeInPixels(self.window, &mut pixel_width, &mut pixel_height);
        }
        let pixels_per_point = if window_width > 0 { pixel_width as f64 / window_width as f64 } else { 1.0 };
        let points_per_host_pixel = if host.display_width != 0 {
            get_video_region(self.stream_width, self.stream_height, window_width, window_height).w as f64 / host.display_width as f64
        } else {
            1.0 / pixels_per_point
        };

        let host_width = (image.width as i32) << image.scale_shift;
        let host_height = (image.height as i32) << image.scale_shift;
        let scale = |v: i32, factor: f64| ((v as f64 * factor).round() as i32).max(1);
        let (width, height) = (scale(host_width, points_per_host_pixel), scale(host_height, points_per_host_pixel));
        let hi_res_width = scale(host_width, points_per_host_pixel * pixels_per_point);
        let hi_res_height = scale(host_height, points_per_host_pixel * pixels_per_point);
        let hot_x = ((image.hot_x as f64 * points_per_host_pixel).round() as i32).min(width - 1);
        let hot_y = ((image.hot_y as f64 * points_per_host_pixel).round() as i32).min(height - 1);

        let source = unsafe {
            SDL_CreateSurfaceFrom(
                image.width as i32,
                image.height as i32,
                SDL_PIXELFORMAT_ARGB8888,
                image.bgra.as_ptr().cast_mut().cast(),
                image.width as i32 * 4,
            )
        };
        let resize = |w: i32, h: i32| -> *mut SDL_Surface {
            if source.is_null() || (w == unsafe { (*source).w } && h == unsafe { (*source).h }) {
                return source;
            }
            let mut resized = unsafe { SDL_CreateSurface(w, h, SDL_PIXELFORMAT_ARGB8888) };
            if !resized.is_null() && !unsafe { SDL_StretchSurface(source, std::ptr::null(), resized, std::ptr::null(), SDL_SCALEMODE_LINEAR) } {
                unsafe { SDL_DestroySurface(resized) };
                resized = std::ptr::null_mut();
            }
            resized
        };
        let base = resize(width, height);
        let hi_res = if hi_res_width != width { resize(hi_res_width, hi_res_height) } else { std::ptr::null_mut() };

        let mut cursor = std::ptr::null_mut();
        if !base.is_null() {
            // SDL's Cocoa backend makes HiDPI cursors from the alternate image
            if !hi_res.is_null() {
                unsafe { SDL_AddSurfaceAlternateImage(base, hi_res) };
            }
            cursor = unsafe { SDL_CreateColorCursor(base, hot_x, hot_y) };
        }
        info!(
            "Host cursor: {}x{} image ({host_width}x{host_height} host pixels), {width}x{height} points, {hi_res_width}x{hi_res_height} pixels, {}",
            image.width,
            image.height,
            if !hi_res.is_null() && !cursor.is_null() { "HiDPI" } else { "1x" }
        );

        unsafe {
            if hi_res != source {
                SDL_DestroySurface(hi_res);
            }
            if base != source {
                SDL_DestroySurface(base);
            }
            SDL_DestroySurface(source);
        }
        if cursor.is_null() {
            warn!("Failed to create the host cursor: {}", crate::session::get_sdl_error());
        }
        cursor
    }
}

/// `StreamUtils::scaleSourceToDestinationSurface`: the stream letterboxed into a window
fn get_video_region(stream_width: i32, stream_height: i32, window_width: i32, window_height: i32) -> SDL_Rect {
    let mut dst = SDL_Rect { x: 0, y: 0, w: window_width, h: window_height };
    let dst_h = (window_width as f32 * stream_height as f32 / stream_width as f32).ceil() as i32;
    let dst_w = (window_height as f32 * stream_width as f32 / stream_height as f32).ceil() as i32;
    if dst_h > dst.h {
        dst.x += (dst.w - dst_w) / 2;
        dst.w = dst_w;
    } else {
        dst.y += (dst.h - dst_h) / 2;
        dst.h = dst_h;
    }
    dst
}
