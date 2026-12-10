//! Rust port of moonlight-qt's `app/backend`: GameStream/Sunshine/Apollo HTTP
//! protocol, pairing, client identity and host discovery.

pub mod apollo;
pub mod host;
pub mod http;
pub mod identity;
pub mod mdns;
pub mod pairing;
pub mod wol;
pub mod xml;

pub use host::{Address, App, AppKey, Host, HostState, PairState};
pub use identity::Identity;
