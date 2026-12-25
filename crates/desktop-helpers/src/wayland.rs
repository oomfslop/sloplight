use std::env;

use wayland_client::{ConnectError, Connection};

/// Like libwayland, which has a default for the socket's name
///
/// # Safety
/// The process must have a single thread.
pub unsafe fn connect_to_compositor() -> Result<Connection, ConnectError> {
    if env::var_os("WAYLAND_DISPLAY").is_none() {
        unsafe { env::set_var("WAYLAND_DISPLAY", "wayland-0") };
    }
    Connection::connect_to_env()
}
