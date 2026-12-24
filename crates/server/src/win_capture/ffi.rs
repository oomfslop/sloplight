//! For the C++ side

use std::ffi::{c_char, c_void};
use std::path::Path;

use super::d3d::compile_shaders;
use crate::{WriteBytes, to_str};

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_win_capture_init(shaders: *const c_char) -> bool {
    compile_shaders(Path::new(&*to_str(shaders)))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_win_capture_list_outputs(context: *mut c_void, write: WriteBytes) {
    for name in super::get_display_names() {
        unsafe { write(context, name.as_ptr(), name.len()) };
    }
}
