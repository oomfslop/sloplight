//! What the C++ server gives the desk and asks of it

use std::ffi::{c_char, c_int, c_void};
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;

use windows::core::GUID;

use super::{layout, state};
use crate::http::RawStr;

/// Null strings are absent
type TakeCreated = unsafe extern "C" fn(
    context: *mut c_void,
    display_name: *const c_char,
    monitor_path: *const c_char,
);

#[repr(C)]
pub struct Platform {
    /// Now on the frames' RTP clock
    pub get_video_clock: unsafe extern "C" fn() -> u32,
    /// Retunes the client's running desk streams, returns how many
    pub resize_streams: unsafe extern "C" fn(client: RawStr, w: c_int, h: c_int) -> c_int,
    pub sudovda_ready: unsafe extern "C" fn() -> bool,
    /// Whether the Sunshine driver makes displays of any size
    pub supports_any_resolution: unsafe extern "C" fn() -> bool,
    pub ensure_driver_ready: unsafe extern "C" fn() -> bool,
    /// Calls `take` when it created one
    pub create_display: unsafe extern "C" fn(
        sudovda: bool,
        id: *const c_char,
        label: *const c_char,
        width: u32,
        height: u32,
        fps: u32,
        guid: *const GUID,
        any_resolution: bool,
        context: *mut c_void,
        take: TakeCreated,
    ),
    pub remove_display: unsafe extern "C" fn(sudovda: bool, guid: *const GUID) -> bool,
}

#[repr(C)]
struct RawOptions {
    background_qp: c_int,
    efficient: bool,
    quiet_idle: bool,
    direct: bool,
}

static PLATFORM: OnceLock<Platform> = OnceLock::new();

pub fn platform() -> &'static Platform {
    PLATFORM.get().expect("rust_desk_init wasn't called")
}

fn to_client(client: &RawStr) -> String {
    String::from_utf8_lossy(unsafe { client.as_bytes() }).into_owned()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_desk_init(platform: *const Platform) {
    let _ = PLATFORM.set(unsafe { ptr::read(platform) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_desk_get_options(client: RawStr, options: *mut RawOptions) -> bool {
    let desks = state::DESKS.lock();
    let Some(desk) = desks.get(&to_client(&client)) else {
        return false;
    };
    unsafe {
        *options = RawOptions {
            background_qp: desk.options.background_qp,
            efficient: desk.options.efficient,
            quiet_idle: desk.options.quiet_idle,
            direct: desk.options.direct,
        }
    };
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_desk_get_input_origin(
    client: RawStr,
    x: *mut c_int,
    y: *mut c_int,
) -> bool {
    let Some(origin) = state::get_input_origin(&to_client(&client)) else {
        return false;
    };
    unsafe { (*x, *y) = origin };
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_desk_get_pointer_shift(x: *mut c_int, y: *mut c_int) {
    let [shift_x, shift_y] = &state::POINTER_SHIFT;
    unsafe {
        *x = shift_x.load(Ordering::Relaxed);
        *y = shift_y.load(Ordering::Relaxed);
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_desk_is_standing_by(client: RawStr) -> bool {
    layout::is_standing_by(&to_client(&client))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_desk_start_session(client: RawStr) {
    state::start_session(&to_client(&client));
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_desk_end_session(client: RawStr) {
    state::end_session(to_client(&client));
}

#[unsafe(no_mangle)]
extern "C" fn rust_desk_rescue_windows() {
    state::rescue_stranded_windows();
}

#[unsafe(no_mangle)]
extern "C" fn rust_desk_release_work_areas() {
    state::release_work_areas();
}
