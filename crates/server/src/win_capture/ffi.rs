//! For the C++ side

use std::ffi::{c_char, c_int, c_void};
use std::path::Path;

use super::adapter::{self, Adapter, Unresolved};
use super::d3d::compile_shaders;
use super::output;
use crate::http::RawStr;
use crate::video::backend::AdapterId;
use crate::{WriteBytes, to_str};

#[repr(C)]
struct RawAdapter {
    id: AdapterId,
    description: RawStr,
    pnp_id: RawStr,
    vendor_id: u32,
    device_id: u32,
    dedicated_video_memory: u64,
    shared_system_memory: u64,
}

type WriteAdapter = unsafe extern "C" fn(context: *mut c_void, adapter: *const RawAdapter);

impl Adapter {
    fn pass(&self, context: *mut c_void, write: WriteAdapter) {
        let raw = RawAdapter {
            id: self.id,
            description: self.description.as_str().into(),
            pnp_id: self.pnp_id.as_str().into(),
            vendor_id: self.details.VendorId,
            device_id: self.details.DeviceId,
            dedicated_video_memory: self.details.DedicatedVideoMemory as u64,
            shared_system_memory: self.details.SharedSystemMemory as u64,
        };
        unsafe { write(context, &raw) };
    }
}

fn pass_resolution(
    resolution: Result<Adapter, Unresolved>,
    context: *mut c_void,
    write: WriteAdapter,
) -> c_int {
    match resolution {
        Ok(adapter) => {
            adapter.pass(context, write);
            1
        }
        Err(reason) => reason as c_int,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_win_capture_init(shaders: *const c_char) -> bool {
    compile_shaders(Path::new(&*to_str(shaders)))
}

#[unsafe(no_mangle)]
extern "C" fn rust_win_capture_list_adapters(context: *mut c_void, write: WriteAdapter) {
    for adapter in adapter::enumerate().0 {
        adapter.pass(context, write);
    }
}

#[unsafe(no_mangle)]
extern "C" fn rust_win_capture_resolve_adapter(
    prefers_any: bool,
    context: *mut c_void,
    write: WriteAdapter,
) -> c_int {
    let resolution = if prefers_any {
        adapter::resolve_preferred()
    } else {
        adapter::resolve_configured()
    };
    pass_resolution(resolution, context, write)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_win_capture_resolve_output_adapter(
    output: RawStr,
    context: *mut c_void,
    write: WriteAdapter,
) -> c_int {
    let output = String::from_utf8_lossy(unsafe { output.as_bytes() });
    pass_resolution(adapter::resolve_output(&output), context, write)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_win_capture_find_output(context: *mut c_void, write: WriteBytes) {
    if let Some((name, _)) = output::find_capture_output(None) {
        unsafe { write(context, name.as_ptr(), name.len()) };
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_win_capture_list_outputs(context: *mut c_void, write: WriteBytes) {
    for name in super::get_display_names() {
        unsafe { write(context, name.as_ptr(), name.len()) };
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_win_capture_get_adapter_name(context: *mut c_void, write: WriteBytes) {
    let name = output::get_capture_adapter_name();
    unsafe { write(context, name.as_ptr(), name.len()) };
}
