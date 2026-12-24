//! Capturing and encoding the screen

#![allow(dead_code, reason = "the probing is still in C++")]

#[cfg(windows)]
mod amd;
mod avcodec;
pub mod backend;
mod capture;
mod cbs;
mod client;
mod color;
mod cpp;
mod detail_fec;
mod encoder;
pub mod ffmpeg;
mod pyrowave;
#[cfg(windows)]
pub mod recovery;
mod request;
mod session;
mod source;
mod stream;
mod sync;

#[cfg(windows)]
pub use source::switch_display;
