//! sunshine_display_helper: applies and restores display settings for the server over a private
//! pipe, and restores them at logon with --restore

#[cfg(windows)]
mod borrow;
#[cfg(windows)]
mod codec;
#[cfg(windows)]
mod dispatcher;
#[cfg(windows)]
mod displays;
#[cfg(windows)]
mod fsm;
#[cfg(windows)]
mod ledger;
#[cfg(windows)]
mod logging;
#[cfg(windows)]
mod model;
#[cfg(windows)]
mod ops;
#[cfg(windows)]
mod paths;
#[cfg(windows)]
mod pipe;
#[cfg(windows)]
mod platform;
#[cfg(windows)]
mod protocol;
#[cfg(windows)]
mod queue;

#[cfg(windows)]
fn main() {
    std::process::exit(protocol::run());
}

#[cfg(not(windows))]
fn main() {}
