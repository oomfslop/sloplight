#![recursion_limit = "256"]

use std::any::Any;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::{panic, ptr};

use log::{Level, LevelFilter, Log, Metadata, Record, error};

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
mod clients;
mod config;
mod desk;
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
#[cfg(windows)]
mod focus;
#[cfg(windows)]
mod foreground;
mod frame_limiter;
#[cfg(windows)]
mod frame_push;
mod history;
mod host_api;
mod host_stats;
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
mod settings;
mod spawn;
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
mod webui;
#[cfg(windows)]
mod win;
#[cfg(windows)]
#[allow(dead_code, reason = "the capture is still in C++")]
mod win_capture;

const SERVICE_TYPE: &str = "_nvstream._tcp";

type WriteBytes = unsafe extern "C" fn(context: *mut c_void, data: *const u8, length: usize);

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

pub struct Service(#[allow(dead_code)] Box<dyn Any>);

fn into_handle(service: impl Any) -> *mut Service {
    Box::into_raw(Box::new(Service(Box::new(service))))
}

#[unsafe(no_mangle)]
extern "C" fn rust_set_logger() {
    if log::set_logger(&Logger).is_ok() {
        log::set_max_level(LevelFilter::Trace);
        panic::set_hook(Box::new(|info| error!("{info}")));
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stop_service(service: *mut Service) {
    drop(unsafe { Box::from_raw(service) });
}

fn to_str<'a>(s: *const c_char) -> std::borrow::Cow<'a, str> {
    unsafe { CStr::from_ptr(s) }.to_string_lossy()
}

/// Refuses new stream mutations and ends a start waiting behind a cancel
#[unsafe(no_mangle)]
extern "C" fn rust_nvhttp_stop_admission() {
    streams::stop_admission();
}

/// After the servers stopped: waits for the running stream mutation and hardware metrics sample
#[unsafe(no_mangle)]
extern "C" fn rust_nvhttp_join() {
    streams::join();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_launch_init(platform: *const launch::Platform) {
    launch::init(unsafe { ptr::read(platform) });
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_state_repair_permissions(config_file: *const c_char) {
    state::repair_permissions(&to_str(config_file));
}

#[unsafe(no_mangle)]
extern "C" fn rust_config_log_settings() {
    config::log_settings();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_apps_init(assets: *const c_char) {
    apps::set_assets(to_str(assets).into_owned());
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_process_init(platform: *const process::Platform) {
    process::init(unsafe { ptr::read(platform) });
}

#[unsafe(no_mangle)]
extern "C" fn rust_process_start() {
    process::start();
}

#[unsafe(no_mangle)]
extern "C" fn rust_process_stop() {
    process::stop();
}

#[unsafe(no_mangle)]
extern "C" fn rust_process_refresh() {
    process::refresh();
}

#[unsafe(no_mangle)]
extern "C" fn rust_process_get_app_id() -> c_int {
    process::get_app_id()
}

fn write_text(context: *mut c_void, write: WriteBytes, text: &str) {
    unsafe { write(context, text.as_ptr(), text.len()) };
}

fn get_cstr<'a>(text: *const c_char) -> std::borrow::Cow<'a, str> {
    unsafe { CStr::from_ptr(text) }.to_string_lossy()
}

#[unsafe(no_mangle)]
extern "C" fn rust_steam_start() {
    steam::start_auto_sync();
}

#[unsafe(no_mangle)]
extern "C" fn rust_steam_stop() {
    steam::AUTO_SYNC.stop();
}

#[unsafe(no_mangle)]
extern "C" fn rust_lutris_start() {
    lutris::start_auto_sync();
}

#[unsafe(no_mangle)]
extern "C" fn rust_lutris_stop() {
    lutris::AUTO_SYNC.stop();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_steam_discover(context: *mut c_void, write: WriteBytes) {
    let roots: Vec<String> = steam::get_default_library_roots()
        .iter()
        .map(|root| providers::generic(root))
        .collect();
    let games = steam::describe_games(&steam::discover(&[]));
    write_text(
        context,
        write,
        &serde_json::json!({"roots": roots, "games": games}).to_string(),
    );
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_steam_session_launch_command(
    app_id: u32,
    policy: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) {
    let command = serde_json::from_str(&get_cstr(policy))
        .map(|policy| steam::get_session_launch_command(app_id, &policy))
        .unwrap_or_default();
    write_text(context, write, &command);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_steam_session_launch_arguments(
    command: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let Some(arguments) = steam::get_session_launch_arguments(&get_cstr(command)) else {
        return false;
    };
    write_text(context, write, &serde_json::to_string(&arguments).unwrap());
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_lutris_session_launch_arguments(
    command: *const c_char,
    wayland_hdr_compatibility: bool,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let Some(arguments) =
        lutris::get_session_launch_arguments(&get_cstr(command), wayland_hdr_compatibility)
    else {
        return false;
    };
    write_text(context, write, &serde_json::to_string(&arguments).unwrap());
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_provider_get_directory(
    provider: *const c_char,
    id: u64,
    context: *mut c_void,
    write: WriteBytes,
) {
    write_text(
        context,
        write,
        &providers::generic(&lutris::get_directory(&get_cstr(provider), id)),
    );
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_provider_scan(argc: c_int, argv: *const *const c_char) -> c_int {
    let args: Vec<String> = (0..argc as usize)
        .map(|i| get_cstr(unsafe { *argv.add(i) }).into_owned())
        .collect();
    provider_scan::run_scanner(&args)
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn rust_linux_display_initialize() -> bool {
    linux_display::initialize()
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn rust_linux_display_shutdown_restore(drain: bool) {
    linux_display::shutdown_restore_worker(drain);
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_display_is_private_output(output: *const c_char) -> bool {
    linux_display::is_private_output(&to_str(output))
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_display_is_kernel_output(output: *const c_char) -> bool {
    linux_display::is_kernel_output(&to_str(output))
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn rust_linux_display_is_kernel_pool_available() -> bool {
    linux_display::is_kernel_pool_available()
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn rust_linux_display_preserve_for_shutdown() {
    linux_display::request_shutdown_preserve();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_rtss_audit_pending_recovery() -> bool {
    rtss::audit_pending_recovery()
}

#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_input_init(platform: *const input::Platform) {
    input::init(unsafe { ptr::read(platform) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_webui_init(platform: *const webui::Platform) {
    webui::init(unsafe { ptr::read(platform) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_webui_save_credentials(
    username: *const c_char,
    password: *const c_char,
) -> bool {
    let _lock = state::lock();
    auth::save_credentials(&to_str(username), &to_str(password))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_helper_init(shutdown_requested: extern "C" fn() -> bool) {
    dhclient::init(shutdown_requested);
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_start_restore_observer() {
    dhhost::start_observer();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_stop_restore_observer() {
    dhhost::stop_observer();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_start_watchdog() {
    dhhost::start_watchdog();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_stop_watchdog(force: bool) {
    dhhost::stop_watchdog(force);
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn rust_linux_display_revert() -> bool {
    linux_display::revert()
}
