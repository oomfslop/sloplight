//! What the C++ side calls and provides

use std::ffi::{c_char, c_int, c_void};
use std::path::Path;
use std::sync::OnceLock;

use super::d3d::compile_shaders;
use super::output;
use crate::apps_api::write_bytes;
use crate::http::RawStr;
use crate::settings::Text;
use crate::video::backend::AdapterId;
use crate::{WriteBytes, to_str};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Host {
    /// Writes the description. The status if it's not a unique one, else null.
    resolve_adapter: unsafe extern "C" fn(
        name: RawStr,
        pnp_id: RawStr,
        id: *mut AdapterId,
        context: *mut c_void,
        write: WriteBytes,
    ) -> *const c_char,
}

static HOST: OnceLock<Host> = OnceLock::new();

pub fn host() -> &'static Host {
    HOST.get().expect("registered at startup")
}

impl Host {
    /// The adapter and its description, or why there is none
    pub fn resolve_adapter(&self, name: Text, pnp_id: Text) -> Result<(AdapterId, String), String> {
        let mut id = AdapterId::default();
        let mut description = Vec::new();
        let status = unsafe {
            (self.resolve_adapter)(
                name.to_bytes().into(),
                pnp_id.to_bytes().into(),
                &mut id,
                (&raw mut description).cast(),
                write_bytes,
            )
        };
        if status.is_null() {
            Ok((id, String::from_utf8_lossy(&description).into_owned()))
        } else {
            Err(to_str(status).into_owned())
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_win_capture_init(host: *const Host, shaders: *const c_char) -> bool {
    let _ = HOST.set(unsafe { *host });
    compile_shaders(Path::new(&*to_str(shaders)))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_win_capture_find_output(
    required: *const AdapterId,
    adapter: *mut AdapterId,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let required = unsafe { required.as_ref() }.copied();
    let outputs = output::enumerate_capture_outputs(false, true, required);
    let Some(output) = outputs.first() else {
        return false;
    };
    unsafe {
        adapter.write(output.adapter);
        write(context, output.name.as_ptr(), output.name.len());
    }
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_win_capture_list_outputs(context: *mut c_void, write: WriteBytes) {
    for name in super::get_display_names() {
        unsafe { write(context, name.as_ptr(), name.len()) };
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_win_capture_is_output_hdr(output: *const c_char) -> c_int {
    output::is_output_hdr(&to_str(output)).map_or(-1, c_int::from)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_win_capture_get_last_wgc_adapter(
    adapter: *mut AdapterId,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let Some((last, output)) = output::get_last_wgc_adapter() else {
        return false;
    };
    unsafe {
        adapter.write(last);
        write(context, output.as_ptr(), output.len());
    }
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_win_capture_get_adapter_name(context: *mut c_void, write: WriteBytes) {
    let name = output::get_capture_adapter_name();
    unsafe { write(context, name.as_ptr(), name.len()) };
}

#[unsafe(no_mangle)]
extern "C" fn rust_win_capture_have_adapters_changed() -> bool {
    output::have_adapters_changed()
}

#[unsafe(no_mangle)]
extern "C" fn rust_win_capture_uses_wgc_by_default() -> bool {
    super::is_wgc_default()
}
