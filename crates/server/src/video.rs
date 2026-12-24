//! Capturing and encoding the screen

#![allow(dead_code, reason = "the encode loops are still in C++")]

pub mod backend;
mod capture;
mod client;
mod cpp;
pub mod ffmpeg;
#[cfg(windows)]
pub mod recovery;
mod request;
mod source;
