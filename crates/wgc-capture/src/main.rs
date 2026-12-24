//! sunshine_wgc_capture: captures a monitor with Windows Graphics Capture, which needs the user's
//! session, into a texture shared with the server

#[cfg(windows)]
mod admission;
#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod connection;
#[cfg(windows)]
mod device;
#[cfg(windows)]
mod session;

#[cfg(windows)]
fn main() {
    std::process::exit(if session::run().is_some() { 0 } else { 1 });
}

#[cfg(not(windows))]
fn main() {}
