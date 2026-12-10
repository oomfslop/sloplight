//! Host state tracking and launcher-side glue around the `gamestream` crate.

pub mod manager;
pub mod platform;
pub mod web_ui;

pub use manager::{HostManager, ManagerEvent};
