//! What the C++ side calls and provides

use std::ffi::{c_char, c_void};
use std::sync::OnceLock;

use crate::WriteBytes;
use crate::apps_api::write_bytes;
use crate::http::RawStr;
use crate::settings::Text;
use crate::video::backend::AdapterId;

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
            Err(crate::to_str(status).into_owned())
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_win_capture_set_host(host: *const Host) {
    let _ = HOST.set(unsafe { *host });
}
