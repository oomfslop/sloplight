//! What the C++ server gives the desk and asks of it

use super::state;

#[unsafe(no_mangle)]
extern "C" fn rust_desk_rescue_windows() {
    state::rescue_stranded_windows();
}

#[unsafe(no_mangle)]
extern "C" fn rust_desk_release_work_areas() {
    state::release_work_areas();
}
