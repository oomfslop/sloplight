#![recursion_limit = "256"]

pub use startup::run_server;
use log::{Level, Log, Metadata, Record};

#[cfg(windows)]
mod activity;
mod admission;
#[cfg(windows)]
mod amf;
mod api;
mod apps;
mod apps_api;
mod artwork;
mod audio;
mod auth;
#[cfg(windows)]
mod bitmap;
mod build_info;
mod clients;
mod clipboard;
mod config;
mod desk;
#[cfg(target_os = "linux")]
pub mod desktop_helpers;
#[cfg(windows)]
mod dhclient;
#[cfg(windows)]
mod dhhost;
#[cfg_attr(windows, path = "discovery/windows.rs")]
#[cfg_attr(target_os = "macos", path = "discovery/macos.rs")]
#[cfg_attr(not(any(windows, target_os = "macos")), path = "discovery/avahi.rs")]
mod discovery;
#[cfg(target_os = "linux")]
mod display_power;
#[cfg(any(windows, target_os = "linux"))]
mod display_request;
#[cfg(windows)]
mod displays;
#[cfg_attr(
    target_os = "linux",
    allow(dead_code, reason = "the helper program has no worker")
)]
mod focus;
#[cfg(windows)]
mod foreground;
mod frame_limiter;
#[cfg(windows)]
mod frame_push;
mod history;
mod host_api;
mod host_cursor;
mod host_stats;
#[cfg(windows)]
mod host_tuning;
#[cfg(windows)]
mod hotkeys;
mod http;
mod input;
#[cfg(windows)]
mod ipc;
#[cfg(windows)]
mod keyboard_language;
mod launch;
#[cfg(target_os = "linux")]
mod linux_capture;
#[cfg(windows)]
mod launcher;
#[cfg(target_os = "linux")]
mod linux_display;
mod logs;
#[cfg(windows)]
mod lossless;
mod lutris;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod maintenance;
#[cfg(target_os = "linux")]
mod mangohud;
mod monitor;
mod network;
#[cfg(windows)]
mod nvapi;
#[cfg(windows)]
mod nvcp;
#[cfg(any(windows, target_os = "linux"))]
mod nvenc;
mod nvhttp;
#[cfg(windows)]
mod nvprefs;
mod pairing;
#[cfg(unix)]
mod platform;
mod port_mapping;
mod power;
#[cfg(windows)]
mod present_timing;
mod probe;
mod process;
#[cfg(target_os = "linux")]
mod provider_scan;
mod providers;
#[cfg(feature = "pyrowave")]
#[allow(dead_code, reason = "each platform uses other parts of the codec")]
mod pyrowave;
mod recovery;
mod remote_session;
mod rtsp;
#[cfg(windows)]
mod rtss;
#[cfg(windows)]
mod rtx_hdr;
#[cfg(target_os = "linux")]
mod secure_open;
mod servers;
mod session;
#[cfg(windows)]
mod session_monitor;
#[allow(dead_code, reason = "no platform uses all of them")]
mod settings;
mod shutdown;
mod spawn;
mod startup;
mod state;
mod steam;
mod stream;
mod streams;
#[cfg(windows)]
mod sudovda;
#[cfg(windows)]
mod sunshine_vd;
mod topology;
mod tracker;
mod tray;
mod value_tracker;
#[cfg(windows)]
mod vdbackend;
#[cfg(windows)]
mod vdcontrol;
#[cfg(windows)]
mod vdisplay;
#[cfg(windows)]
mod vdriver;
mod video;
#[cfg(windows)]
mod virtual_display;
#[cfg(windows)]
mod vulkan_hdr_layer;
mod webui;
#[cfg(windows)]
mod win;
#[cfg(windows)]
mod win_capture;

const SERVICE_TYPE: &str = "_nvstream._tcp";

struct Logger;

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= Level::Warn
            || metadata.target().starts_with("sloplight_server")
            || metadata.target().starts_with("display::")
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let severity = match record.level() {
            Level::Trace => 0,
            Level::Debug => 1,
            Level::Info => 2,
            Level::Warn => 3,
            Level::Error => 4,
        };
        server_log::write(severity, record.args().to_string().into());
    }

    fn flush(&self) {
        server_log::flush();
    }
}
