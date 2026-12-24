//! For the C++ side

use std::ffi::c_char;
use std::path::Path;

use super::d3d::compile_shaders;
use crate::to_str;

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_win_capture_init(shaders: *const c_char) -> bool {
    compile_shaders(Path::new(&*to_str(shaders)))
}
