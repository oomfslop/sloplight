//! Windows display configuration through CCD, a port of the parts of libdisplaydevice the server
//! and display helper use, with its device IDs, retries and quirks
#![cfg(windows)]

pub mod api;
pub mod device;
pub mod protocol;
pub mod settings;
pub mod types;
