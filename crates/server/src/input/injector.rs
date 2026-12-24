//! Hands input to the platform's injector

use std::ffi::{c_int, c_void};
use std::ptr;
use std::sync::{Mutex, OnceLock};

use super::gamepad::{Arrival, MotionKind, Touch};
#[cfg(target_os = "linux")]
use super::linux::Injector;
#[cfg(target_os = "macos")]
use super::macos::Injector;
#[cfg(windows)]
use super::windows::Injector;
use super::{
    Contact, GamepadState, Geometry, Platform, SteamAttributes, Trackpad, Viewport, feedback,
};

#[repr(C)]
pub struct Host {
    run: unsafe extern "C" fn(
        task: unsafe extern "C" fn(*mut c_void),
        context: *mut c_void,
        delay_us: i64,
    ),
    switch_display: unsafe extern "C" fn(index: c_int),
    toggle_cursor: unsafe extern "C" fn(),
    view_geometry:
        unsafe extern "C" fn(context: *mut c_void, generation: *mut u64) -> *const Geometry,
    free_context: unsafe extern "C" fn(context: *mut c_void),
    pub feedback: feedback::Host,
}

static HOST: OnceLock<Host> = OnceLock::new();

pub fn host() -> &'static Host {
    HOST.get().expect("rust_input_init was not called")
}

/// Used on the task pool thread, which `deinit` comes after
static INJECTOR: Mutex<Option<Injector>> = Mutex::new(None);

pub fn with_injector(run: impl FnOnce(&mut Injector)) {
    if let Some(injector) = INJECTOR.lock().unwrap().as_mut() {
        run(injector);
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_input_init(host: *const Host) {
    let host = HOST.get_or_init(|| unsafe { ptr::read(host) });
    *INJECTOR.lock().unwrap() = Some(Injector::new());
    super::init(Platform {
        run: host.run,
        move_mouse,
        move_mouse_to,
        press_mouse,
        scroll,
        requires_scroll_ticks,
        press_key,
        repeats_key_natively,
        type_text,
        switch_display: host.switch_display,
        toggle_cursor: host.toggle_cursor,
        create_gamepad,
        update_gamepad,
        remove_gamepad,
        touch_gamepad,
        move_gamepad,
        report_gamepad_battery,
        set_gamepad_attributes,
        touch,
        trackpad,
        view_geometry: host.view_geometry,
        free_context,
    });
}

/// Called once the task pool has stopped
#[unsafe(no_mangle)]
extern "C" fn rust_input_deinit() {
    let injector = INJECTOR.lock().unwrap().take();
    drop(injector);
}

extern "C" fn move_mouse(dx: c_int, dy: c_int) {
    with_injector(|injector| injector.move_mouse(dx, dy));
}

unsafe extern "C" fn move_mouse_to(viewport: *const Viewport, x: f32, y: f32) {
    with_injector(|injector| injector.move_mouse_to(unsafe { &*viewport }, x, y));
}

extern "C" fn press_mouse(button: c_int, release: bool) {
    with_injector(|injector| injector.press_mouse(button, release));
}

extern "C" fn scroll(distance: c_int, horizontal: bool) {
    with_injector(|injector| injector.scroll(distance, horizontal));
}

extern "C" fn requires_scroll_ticks() -> bool {
    let mut required = false;
    with_injector(|injector| required = injector.requires_scroll_ticks());
    required
}

extern "C" fn press_key(key: u16, release: bool, flags: u8) {
    with_injector(|injector| injector.press_key(key, release, flags));
}

extern "C" fn repeats_key_natively(key: u16) -> bool {
    let mut repeats = false;
    with_injector(|injector| repeats = injector.repeats_key_natively(key));
    repeats
}

unsafe extern "C" fn type_text(text: *const u8, length: usize) {
    if let Ok(text) = str::from_utf8(unsafe { std::slice::from_raw_parts(text, length) }) {
        with_injector(|injector| injector.type_text(text));
    }
}

unsafe extern "C" fn create_gamepad(
    context: *mut c_void,
    id: c_int,
    controller: u8,
    kind: u8,
    capabilities: u16,
    _supported_buttons: u32,
    persist: bool,
    speaker_owner: u64,
) -> bool {
    let arrival = Arrival {
        controller: controller.into(),
        kind,
        capabilities,
        persist,
        speaker_owner,
    };
    let mut created = false;
    with_injector(|injector| {
        created = injector.create_gamepad(context, id as usize, &arrival);
    });
    created
}

unsafe extern "C" fn update_gamepad(id: c_int, state: *const GamepadState) {
    with_injector(|injector| injector.update_gamepad(id as usize, unsafe { &*state }));
}

extern "C" fn remove_gamepad(id: c_int) {
    with_injector(|injector| injector.remove_gamepad(id as usize));
}

extern "C" fn touch_gamepad(
    id: c_int,
    _controller: u8,
    event_type: u8,
    pointer_id: u32,
    x: f32,
    y: f32,
    pressure: f32,
    touchpad: u8,
) {
    let touch = Touch {
        touchpad,
        event_type,
        pointer_id,
        x,
        y,
        pressure,
    };
    with_injector(|injector| injector.touch_gamepad(id as usize, &touch));
}

extern "C" fn move_gamepad(id: c_int, _controller: u8, motion_type: u8, x: f32, y: f32, z: f32) {
    if let Some(kind) = MotionKind::parse(motion_type) {
        with_injector(|injector| injector.move_gamepad(id as usize, kind, [x, y, z]));
    }
}

extern "C" fn report_gamepad_battery(id: c_int, _controller: u8, state: u8, percentage: u8) {
    with_injector(|injector| injector.report_battery(id as usize, state, percentage));
}

unsafe extern "C" fn set_gamepad_attributes(attributes: *const SteamAttributes) {
    let attributes = unsafe { &*attributes };
    with_injector(|injector| injector.set_attributes(attributes.id as usize, attributes));
}

unsafe extern "C" fn touch(
    context: *mut c_void,
    pen: bool,
    viewport: *const Viewport,
    contact: *const Contact,
) {
    let (viewport, contact) = unsafe { (&*viewport, &*contact) };
    with_injector(|injector| injector.touch(context as usize, pen, viewport, contact));
}

unsafe extern "C" fn trackpad(context: *mut c_void, trackpad: *const Trackpad) {
    with_injector(|injector| injector.trackpad(context as usize, unsafe { &*trackpad }));
}

unsafe extern "C" fn free_context(context: *mut c_void) {
    #[cfg(not(target_os = "macos"))]
    with_injector(|injector| {
        injector.pointers.remove(&(context as usize));
    });
    unsafe { (host().free_context)(context) };
}
