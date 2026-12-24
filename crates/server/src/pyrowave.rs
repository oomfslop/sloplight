//! Encoding PyroWave. docs/pyrowave-protocol.md describes the format of the frames.

mod budget;
mod codec;
#[cfg(windows)]
mod d3d11;
#[cfg(windows)]
mod d3d11_encoder;
mod framing;
mod sys;

#[cfg(windows)]
pub use d3d11_encoder::{Encoder, probe};
