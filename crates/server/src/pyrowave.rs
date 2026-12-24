//! Encoding PyroWave. docs/pyrowave-protocol.md describes the format of the frames.

pub mod budget;
pub mod codec;
#[cfg(windows)]
mod d3d11;
#[cfg(windows)]
mod d3d11_encoder;
pub mod framing;
pub mod sys;

#[cfg(windows)]
pub use d3d11_encoder::{Encoder, probe};
