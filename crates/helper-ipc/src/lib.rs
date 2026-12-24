//! What the server shares with its Windows helper processes
#![cfg(windows)]

pub mod desktop;
pub mod logging;
pub mod pipe;
pub mod wgc;
