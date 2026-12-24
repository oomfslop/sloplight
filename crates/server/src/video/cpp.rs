//! Windows screen capture and what it needs from the system

use super::backend::AdapterId;
use super::backend::{Display, Memory, StreamConfig};
use crate::win_capture;
use std::sync::Arc;

pub fn get_display_names(_: Memory) -> Vec<String> {
    win_capture::get_display_names()
}

pub use win_capture::open_display;

/// A display without a screen: black frames for a stream of input alone, or to probe an encoder with
pub fn open_synthetic_display(
    memory: Memory,
    config: &StreamConfig,
    adapter: Option<AdapterId>,
    _is_black: bool,
) -> Option<Arc<dyn Display>> {
    win_capture::open_synthetic_display(memory, config, adapter)
}

pub use crate::displays::{is_output_active, map_output_name};

#[cfg(feature = "pyrowave")]
pub use crate::pyrowave::probe as probe_pyrowave;

/// Err is why not, empty if it's not built
#[cfg(not(feature = "pyrowave"))]
pub fn probe_pyrowave(_: Option<AdapterId>) -> Result<(), String> {
    Err(String::new())
}

pub use crate::win::set_thread_priority;
