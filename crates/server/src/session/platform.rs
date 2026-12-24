//! What a session needs from C++

use std::ffi::c_void;
use std::sync::OnceLock;

use crate::video::RawTouchPort;

#[repr(C)]
pub struct Features {
    /// RTX HDR was built in
    pub truehdr: bool,
    /// platf::platform_caps
    pub flags: u32,
}

#[repr(C)]
pub struct RawFeedback {
    pub kind: i32,
    pub controller: u16,
    pub from_vigem: bool,
    speaker_epoch: *mut c_void,
    data: *const u8,
    length: usize,
}

impl RawFeedback {
    /// Valid during the callback
    pub unsafe fn data(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.data, self.length) }
    }
}

#[repr(C)]
pub struct RawCursor {
    pub visible: bool,
    pub x: i32,
    pub y: i32,
    pub display_width: i32,
    pub display_height: i32,
    pub image_id: u64,
    pub system_cursor: i32,
    pub hot_x: i32,
    pub hot_y: i32,
    pub width: i32,
    pub height: i32,
    pub bgra: *const u8,
    pub length: usize,
}

#[repr(C)]
pub struct Platform {
    open_input_link: extern "C" fn() -> *mut c_void,
    close_input_link: unsafe extern "C" fn(link: *mut c_void),
    open_input: unsafe extern "C" fn(link: *mut c_void) -> *mut c_void,
    publish_touch_port: unsafe extern "C" fn(link: *mut c_void, port: *const RawTouchPort),
    drain_feedback: unsafe extern "C" fn(
        link: *mut c_void,
        context: *mut c_void,
        send: unsafe extern "C" fn(context: *mut c_void, message: *const RawFeedback) -> bool,
    ),
    pub get_features: extern "C" fn() -> Features,
    pub watch_cursor: unsafe extern "C" fn(
        context: *mut c_void,
        on_change: unsafe extern "C" fn(context: *mut c_void, cursor: *const RawCursor),
    ) -> *mut c_void,
    pub unwatch_cursor: unsafe extern "C" fn(watcher: *mut c_void),
    #[cfg(windows)]
    pub prepare_streaming: extern "C" fn(),
    #[cfg(windows)]
    pub finish_streaming: extern "C" fn(),
}

static PLATFORM: OnceLock<Platform> = OnceLock::new();

pub fn platform() -> &'static Platform {
    PLATFORM.get().expect("rust_stream_init wasn't called")
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_init(platform: *const Platform) {
    let _ = PLATFORM.set(unsafe { std::ptr::read(platform) });
}

/// The way to a session's input: the captured display's geometry there and the controllers'
/// feedback back
pub struct InputLink(*mut c_void);

unsafe impl Send for InputLink {}
unsafe impl Sync for InputLink {}

impl Drop for InputLink {
    fn drop(&mut self) {
        unsafe { (platform().close_input_link)(self.0) };
    }
}

impl InputLink {
    pub fn new() -> Self {
        InputLink((platform().open_input_link)())
    }

    /// The input's context, which it frees
    pub fn open_input(&self) -> *mut c_void {
        unsafe { (platform().open_input)(self.0) }
    }

    pub fn publish_touch_port(&self, port: &RawTouchPort) {
        unsafe { (platform().publish_touch_port)(self.0, port) };
    }

    /// Passes the pending controller messages to `send`, which returns whether a message was sent
    /// or dropped on purpose
    pub fn drain_feedback(&self, mut send: impl FnMut(&RawFeedback) -> bool) {
        unsafe extern "C" fn call<F: FnMut(&RawFeedback) -> bool>(
            context: *mut c_void,
            message: *const RawFeedback,
        ) -> bool {
            unsafe { (*context.cast::<F>())(&*message) }
        }
        fn to_callback<F: FnMut(&RawFeedback) -> bool>(
            _: &F,
        ) -> unsafe extern "C" fn(*mut c_void, *const RawFeedback) -> bool {
            call::<F>
        }
        let callback = to_callback(&send);
        unsafe { (platform().drain_feedback)(self.0, (&raw mut send).cast(), callback) };
    }
}
