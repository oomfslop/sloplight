#![recursion_limit = "256"]

use std::any::Any;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::time::Duration;
use std::{panic, ptr, slice};

use log::{Level, LevelFilter, Log, Metadata, Record, error};
use serde::Serialize;

mod api;
mod apps;
mod apps_api;
mod artwork;
mod audio;
mod auth;
#[cfg(windows)]
mod borrow;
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
mod history;
mod http;
mod input;
mod launch;
#[cfg(target_os = "linux")]
mod linux_display;
mod logs;
#[cfg(windows)]
mod lossless;
mod lutris;
mod nvhttp;
mod pairing;
mod port_mapping;
mod power;
mod probe;
mod process;
#[cfg(target_os = "linux")]
mod provider_scan;
mod providers;
mod remote_session;
mod rtsp;
#[cfg(windows)]
mod rtss;
mod spawn;
mod state;
mod steam;
mod stream;
#[cfg(windows)]
mod sudovda;
#[cfg(windows)]
mod sunshine_vd;
mod topology;
#[cfg(windows)]
mod vdbackend;
#[cfg(windows)]
mod vdcontrol;
#[cfg(windows)]
mod vdisplay;
#[cfg(windows)]
mod vdriver;
mod webui;
#[cfg(windows)]
mod win;

const SERVICE_TYPE: &str = "_nvstream._tcp";

type WriteLog = unsafe extern "C" fn(severity: c_int, message: *const c_char, length: usize);

type WriteBytes = unsafe extern "C" fn(context: *mut c_void, data: *const u8, length: usize);

struct Logger(WriteLog);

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
        let message = record.args().to_string();
        unsafe { (self.0)(severity, message.as_ptr().cast(), message.len()) };
    }

    fn flush(&self) {}
}

#[unsafe(no_mangle)]
extern "C" fn rust_set_log_level(min_log_level: c_int) {
    log::set_max_level(match min_log_level {
        ..=0 => LevelFilter::Trace,
        1 => LevelFilter::Debug,
        2 => LevelFilter::Info,
        3 => LevelFilter::Warn,
        4 | 5 => LevelFilter::Error,
        _ => LevelFilter::Off,
    });
}

pub struct Service(#[allow(dead_code)] Box<dyn Any>);

fn into_handle(service: impl Any) -> *mut Service {
    Box::into_raw(Box::new(Service(Box::new(service))))
}

#[unsafe(no_mangle)]
extern "C" fn rust_set_logger(write: WriteLog) {
    if log::set_boxed_logger(Box::new(Logger(write))).is_ok() {
        log::set_max_level(LevelFilter::Trace);
        panic::set_hook(Box::new(|info| error!("{info}")));
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_publish_service(
    name: *const c_char,
    host_name: *const c_char,
    port: u16,
) -> *mut Service {
    into_handle(discovery::publish(&to_str(name), &to_str(host_name), port))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_map_ports(
    mappings: *const port_mapping::RawMapping,
    count: usize,
    open_ipv6: bool,
) -> *mut Service {
    let mappings = unsafe { slice::from_raw_parts(mappings, count) };
    into_handle(port_mapping::PortMapper::start(
        mappings.iter().map(Into::into).collect(),
        open_ipv6,
    ))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stop_service(service: *mut Service) {
    drop(unsafe { Box::from_raw(service) });
}

fn to_str<'a>(s: *const c_char) -> std::borrow::Cow<'a, str> {
    unsafe { CStr::from_ptr(s) }.to_string_lossy()
}

fn report(
    result: Result<Vec<u8>, &'static CStr>,
    context: *mut c_void,
    write: WriteBytes,
) -> *const c_char {
    match result {
        Ok(bytes) => {
            unsafe { write(context, bytes.as_ptr(), bytes.len()) };
            ptr::null()
        }
        Err(error) => error.as_ptr(),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_create_credentials(
    common_name: *const c_char,
    certificate: *mut c_void,
    key: *mut c_void,
    write: WriteBytes,
) -> bool {
    match gamestream::identity::create_self_signed_certificate(&to_str(common_name)) {
        Ok((cert_pem, key_pem)) => {
            unsafe {
                write(certificate, cert_pem.as_ptr(), cert_pem.len());
                write(key, key_pem.as_ptr(), key_pem.len());
            }
            true
        }
        Err(e) => {
            error!("Couldn't create credentials: {e:#}");
            false
        }
    }
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn rust_http_serve(
    address: *const c_char,
    port: u16,
    cert_pem: *const c_char,
    key_pem: *const c_char,
    client_certificates: bool,
    max_body: usize,
    context: *mut c_void,
    handle: http::HandleRequest,
) -> *mut Service {
    let tls = if cert_pem.is_null() {
        None
    } else {
        match http::create_tls_acceptor(&to_str(cert_pem), &to_str(key_pem), client_certificates) {
            Ok(tls) => Some(tls),
            Err(e) => {
                error!("Couldn't set up TLS for port {port}: {e}");
                return ptr::null_mut();
            }
        }
    };
    let route = if tls.is_some() {
        nvhttp::route_https
    } else {
        nvhttp::route_http
    };
    match http::serve(
        &to_str(address),
        port,
        tls,
        max_body,
        context,
        Some(route),
        handle,
        None,
    ) {
        Ok(server) => into_handle(server),
        Err(e) => {
            error!("Couldn't listen on port {port}: {e}");
            ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_rtsp_serve(
    address: *const c_char,
    port: u16,
    video_port: u16,
    audio_port: u16,
    control_port: u16,
    callbacks: rtsp::Callbacks,
) -> *mut Service {
    match rtsp::serve(
        &to_str(address),
        port,
        video_port,
        audio_port,
        control_port,
        callbacks,
    ) {
        Ok(server) => into_handle(server),
        Err(e) => {
            error!("Couldn't listen on port {port}: {e}");
            ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_rtsp_reply(
    reply: *mut rtsp::Reply,
    status: u16,
    audio_codec: *const c_char,
) {
    let audio_codec = (!audio_codec.is_null()).then(|| to_str(audio_codec).into_owned());
    unsafe { &mut *reply }.send(status, audio_codec);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_rtsp_reply_free(reply: *mut rtsp::Reply) {
    drop(unsafe { Box::from_raw(reply) });
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn rust_http_write(
    request: *mut http::HttpRequest,
    status: u16,
    headers: *const http::RawHeader,
    header_count: usize,
    close: bool,
    data: *const u8,
    length: usize,
    last: bool,
    context: *mut c_void,
    sent: Option<http::Done>,
) {
    let request = unsafe { &mut *request };
    let headers = if header_count == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(headers, header_count) }
    };
    let data = if length == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(data, length) }
    };
    request.write(
        status,
        headers,
        close,
        data,
        last,
        http::Callback::new(context, sent),
    );
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_http_connected(request: *const http::HttpRequest) -> bool {
    unsafe { &*request }.connected()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_http_watch(
    request: *const http::HttpRequest,
    timeout_ms: u64,
    context: *mut c_void,
    ended: http::Done,
) {
    unsafe { &*request }.watch(
        Duration::from_millis(timeout_ms),
        http::Callback::new(context, Some(ended)),
    );
}

fn parse_json_object(text: *const c_char) -> serde_json::Map<String, serde_json::Value> {
    serde_json::from_slice(unsafe { CStr::from_ptr(text) }.to_bytes()).unwrap_or_default()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvhttp_init(
    platform: *const nvhttp::Platform,
    cert_pem: *const c_char,
    key_pem: *const c_char,
) {
    nvhttp::init(
        unsafe { ptr::read(platform) },
        to_str(cert_pem).into_owned(),
        to_str(key_pem).into_owned(),
    );
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvhttp_reply(
    request: *mut http::HttpRequest,
    tree: *const c_char,
    resume_trace: u64,
) {
    nvhttp::reply(
        unsafe { &mut *request },
        &parse_json_object(tree),
        resume_trace,
    );
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_launch_init(platform: *const launch::Platform) {
    launch::init(unsafe { ptr::read(platform) });
}

/// /launch or /resume, with the stream lifecycle gate held
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_launch_start_stream(
    request: *mut http::HttpRequest,
    raw: *const launch::RawStreamRequest,
    resume: bool,
    current_appid: i32,
    trace_id: u64,
) {
    launch::start_stream(
        unsafe { &mut *request },
        unsafe { &*raw },
        resume,
        current_appid,
        trace_id,
    );
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_launch_hold_free(hold: *mut launch::Hold) {
    drop(unsafe { Box::from_raw(hold) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_launch_notify_input_lost(client: *const c_char, generation: u64) {
    launch::notify_input_lost(&to_str(client), generation);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_remote_clear_confirmation(replacement: bool, client: *const c_char) {
    let confirmations = if replacement {
        &remote_session::APP_REPLACEMENTS
    } else {
        &remote_session::TERMINATIONS
    };
    remote_session::clear(confirmations, &to_str(client));
}

#[unsafe(no_mangle)]
extern "C" fn rust_remote_has_owners() -> bool {
    remote_session::has_owners()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_remote_get_owner_generation(
    client: *const c_char,
    role: u8,
    generation: *mut u64,
) -> bool {
    remote_session::get_owner_generation(&to_str(client), role.into())
        .map(|value| unsafe { *generation = value })
        .is_some()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_remote_forget_owner(
    client: *const c_char,
    role: u8,
    generation: u64,
) -> bool {
    remote_session::forget_owner(&to_str(client), role.into(), generation)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_remote_forget_client(client: *const c_char) {
    remote_session::forget_client(&to_str(client));
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_remote_reconcile_monitor_owners(
    accepted: unsafe extern "C" fn(client: http::RawStr, generation: u64) -> bool,
) {
    for (client, generation) in remote_session::get_monitor_owners() {
        if !unsafe { accepted(client.as_str().into(), generation) } {
            remote_session::forget_owner(&client, remote_session::Role::Monitor, generation);
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_http_free(request: *mut http::HttpRequest) {
    drop(unsafe { Box::from_raw(request) });
}

fn write_json(value: &impl Serialize, context: *mut c_void, write: WriteBytes) {
    let json = serde_json::to_vec(value).unwrap();
    unsafe { write(context, json.as_ptr(), json.len()) };
}

#[unsafe(no_mangle)]
extern "C" fn rust_state_recover_credentials() -> bool {
    let _lock = state::lock();
    state::recover_credentials(&state::get_paths())
}

#[unsafe(no_mangle)]
extern "C" fn rust_state_save_display_settings() {
    state::save_display_settings();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_state_secure_private_directory(path: *const c_char) -> bool {
    state::secure_private_directory(std::path::Path::new(&*to_str(path)))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_state_repair_permissions(config_file: *const c_char) {
    state::repair_permissions(&to_str(config_file));
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_state_check_primary(json: *const c_char) -> bool {
    state::parse_tree(unsafe { CStr::from_ptr(json) }.to_bytes())
        .is_some_and(|tree| state::is_valid_snapshot(&tree, false))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_history_open(
    path: *const c_char,
    schema_version: c_int,
) -> *mut history::Store {
    history::Store::open(&to_str(path), schema_version)
        .map_or(ptr::null_mut(), |store| Box::into_raw(Box::new(store)))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_history_close(store: *mut history::Store) {
    drop(unsafe { Box::from_raw(store) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_history_exec(store: *const history::Store, sql: *const c_char) -> bool {
    unsafe { &*store }.exec(&to_str(sql))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_history_apply(
    store: *const history::Store,
    command: *const c_char,
) -> c_int {
    let command =
        serde_json::from_slice(unsafe { CStr::from_ptr(command) }.to_bytes()).unwrap_or_default();
    unsafe { &*store }.apply(&command)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_history_restrict_permissions(path: *const c_char) {
    history::restrict_permissions(std::path::Path::new(&*to_str(path)));
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_load(
    credentials_created: bool,
    unique_id: *mut c_void,
    shared_guid: *mut c_void,
    write: WriteBytes,
) -> c_int {
    state::migrate_recent_keys_once();
    let paths = state::get_paths();
    let _layout = topology::lock_layout();
    let _lock = state::lock();
    let Some((id, layout, created)) = clients::load(&paths, credentials_created) else {
        return 0;
    };
    topology::set_layout(&serde_json::from_str(&layout).unwrap_or_default());
    let guid = if created || !cfg!(windows) {
        String::new()
    } else if let (state::Load::Loaded, tree) = state::load(&paths, &paths.vibeshine, false) {
        let saved = tree
            .get("root")
            .and_then(|root| root.get("shared_virtual_display_guid"));
        saved.map(state::text).unwrap_or_default()
    } else {
        log::warn!("Couldn't read {}: state is unavailable", paths.vibeshine);
        String::new()
    };
    for (context, text) in [(unique_id, &id), (shared_guid, &guid)] {
        unsafe { write(context, text.as_ptr(), text.len()) };
    }
    if created { 2 } else { 1 }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_set_enabled(
    uuid: *const c_char,
    enabled: bool,
    previous: *mut bool,
) -> c_int {
    match clients::set(&to_str(uuid), "enabled", enabled) {
        Some((was, saved)) => {
            unsafe { *previous = was };
            saved.into()
        }
        None => -1,
    }
}

#[unsafe(no_mangle)]
extern "C" fn rust_clients_save_state() -> bool {
    clients::save_state()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_mark_seen(uuid: *const c_char) {
    clients::mark_seen(&to_str(uuid));
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_remove(uuid: *const c_char) -> bool {
    topology::remove_client(&to_str(uuid))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_clear(context: *mut c_void, write: WriteBytes) -> bool {
    topology::clear_clients()
        .map(|uuids| write_json(&uuids, context, write))
        .is_some()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_list(context: *mut c_void, write: WriteBytes) {
    write_json(&clients::describe_all(), context, write);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_resolve(
    grant: u64,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    clients::resolve(grant)
        .map(|client| write_json(&client, context, write))
        .is_some()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_config_parse(
    text: *const u8,
    length: usize,
    context: *mut c_void,
    write: WriteBytes,
) {
    let text = if length == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(text, length) }
    };
    write_json(
        &config::parse(&String::from_utf8_lossy(text)),
        context,
        write,
    );
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_config_resolve(
    input: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) -> *const c_char {
    let result = serde_json::from_slice(unsafe { CStr::from_ptr(input) }.to_bytes())
        .map_err(|_| c"malformed configuration input")
        .and_then(config::resolve)
        .map(|snapshot| serde_json::to_vec(&snapshot).unwrap());
    report(result, context, write)
}

#[unsafe(no_mangle)]
extern "C" fn rust_config_log_settings() {
    config::log_settings();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_config_save(
    path: *const c_char,
    body: *const c_char,
    patch: bool,
) -> *const c_char {
    match config::save(&to_str(path), &to_str(body), patch) {
        Ok(()) => ptr::null(),
        Err(error) => error.as_ptr(),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_config_parse_int(value: *const c_char) -> c_int {
    config::parse_int(&to_str(value))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_config_parse_bool(value: *const c_char) -> bool {
    config::parse_bool(&to_str(value))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_apps_init(platform: *const apps::Platform, assets: *const c_char) {
    apps::init(unsafe { ptr::read(platform) }, to_str(assets).into_owned());
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_bind(
    address: *const c_char,
    control_port: u16,
    video_port: u16,
    audio_port: u16,
) -> *const stream::Stream {
    match stream::bind(&to_str(address), control_port, video_port, audio_port) {
        Ok(stream) => Arc::into_raw(stream),
        Err(e) => {
            error!("{e}");
            ptr::null()
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_free(stream: *const stream::Stream) {
    drop(unsafe { Arc::from_raw(stream) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_socket(stream: *const stream::Stream, video: bool) -> usize {
    let socket = unsafe { &*stream }.socket(video);
    #[cfg(unix)]
    return std::os::fd::AsRawFd::as_raw_fd(socket) as usize;
    #[cfg(windows)]
    return std::os::windows::io::AsRawSocket::as_raw_socket(socket) as usize;
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_run_control(
    stream: *const stream::Stream,
    callbacks: stream::Callbacks,
) {
    unsafe { &*stream }.run_control(&callbacks);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_receive(stream: *const stream::Stream) {
    unsafe { &*stream }.receive();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_stop_receiving(stream: *const stream::Stream) {
    unsafe { &*stream }.stop_receiving();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_session_new(
    stream: *const stream::Stream,
    config: *const stream::RawSessionConfig,
    context: *mut c_void,
) -> *const stream::Session {
    let stream = ManuallyDrop::new(unsafe { Arc::from_raw(stream) });
    Arc::into_raw(stream.add_session(unsafe { &*config }, context))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_session_free(session: *const stream::Session) {
    let session = unsafe { Arc::from_raw(session) };
    session.stream().remove_session(&session);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_session_stop(session: *const stream::Session, graceful: bool) {
    unsafe { &*session }.request_stop(graceful);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_wait_ping(
    session: *const stream::Session,
    video: bool,
    timeout_ms: u32,
    context: *mut c_void,
    write_address: WriteBytes,
    port: *mut u16,
) -> bool {
    let Some(peer) =
        unsafe { &*session }.wait_ping(video, Duration::from_millis(timeout_ms.into()))
    else {
        return false;
    };
    let address = peer.ip().to_string();
    unsafe {
        write_address(context, address.as_ptr(), address.len());
        *port = peer.port();
    }
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_control_send(
    session: *const stream::Session,
    data: *const u8,
    length: usize,
    haptics: bool,
) -> bool {
    unsafe { &*session }.send_control(unsafe { slice::from_raw_parts(data, length) }, haptics)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_control_rtt(session: *const stream::Session) -> u32 {
    unsafe { &*session }.round_trip_time()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_send_video(
    session: *const stream::Session,
    frame: *const stream::RawFrame,
) {
    unsafe { &*session }.send_video(unsafe { &*frame });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_stream_video_stats(
    session: *const stream::Session,
    stats: *mut stream::RawVideoStats,
) {
    unsafe { *stats = (*session).video_stats() };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_audio_init(platform: *const audio::Platform) {
    audio::init(unsafe { ptr::read(platform) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_audio_capture(
    session: *const stream::Session,
    config: *const audio::RawConfig,
    settings: *const audio::RawSettings,
    context: *mut c_void,
    wait_shutdown: unsafe extern "C" fn(context: *mut c_void, timeout_ms: i64) -> bool,
) {
    audio::capture(
        unsafe { &*session },
        unsafe { &*config },
        unsafe { &*settings },
        |timeout_ms| unsafe { wait_shutdown(context, timeout_ms) },
    );
}

#[unsafe(no_mangle)]
extern "C" fn rust_audio_hold() -> *mut audio::Hold {
    audio::hold_for_display_change().map_or(ptr::null_mut(), |hold| Box::into_raw(Box::new(hold)))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_audio_release(hold: *mut audio::Hold) {
    drop(unsafe { Box::from_raw(hold) });
}

#[unsafe(no_mangle)]
extern "C" fn rust_audio_handle_app_start() {
    audio::handle_app_start();
}

#[unsafe(no_mangle)]
extern "C" fn rust_audio_handle_app_termination() {
    audio::handle_app_termination();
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

#[unsafe(no_mangle)]
extern "C" fn rust_process_poll_app() -> c_int {
    process::poll_app()
}

#[unsafe(no_mangle)]
extern "C" fn rust_process_terminate_app(keep_app_running: bool) {
    process::terminate(false, false, false, keep_app_running);
}

#[unsafe(no_mangle)]
extern "C" fn rust_process_is_launch_deferred() -> bool {
    process::is_launch_deferred()
}

#[unsafe(no_mangle)]
extern "C" fn rust_process_consume_deferred_revert() -> bool {
    process::consume_deferred_display_revert()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_process_get_active_game(
    vdd_token: *mut u64,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let game = process::get_active_game();
    unsafe { *vdd_token = game.vdd_token };
    write_text(context, write, &game.client_uuid);
    game.has_active_app
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_process_get_app_name(context: *mut c_void, write: WriteBytes) {
    write_text(context, write, &process::get_last_app_name());
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_process_update_live_overrides(
    uuid: *const c_char,
    overrides: *const c_char,
) -> bool {
    let overrides: Option<serde_json::Map<String, serde_json::Value>> =
        serde_json::from_str(&to_str(overrides)).ok();
    overrides
        .is_some_and(|overrides| process::update_live_overrides(&to_str(uuid), Some(&overrides)))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_process_get_running_app(
    trackable: *mut bool,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let Some((name, known)) = process::get_running_app() else {
        return false;
    };
    unsafe { *trackable = known };
    write_text(context, write, &name);
    true
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_process_contains_pid(pid: u32) -> bool {
    process::is_app_process(pid)
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_process_get_focus_identity(
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let Some((steam_id, lutris_id, cmd)) = process::get_focus_identity() else {
        return false;
    };
    let target;
    let identity = if !steam_id.is_empty() {
        ["steam", steam_id.as_str()]
    } else if !lutris_id.is_empty() {
        ["lutris", lutris_id.as_str()]
    } else {
        target = spawn::split_unix(&cmd)
            .and_then(|parts| parts.into_iter().next())
            .unwrap_or_default();
        ["executable", target.as_str()]
    };
    write_json(&identity, context, write);
    true
}

fn write_text(context: *mut c_void, write: WriteBytes, text: &str) {
    unsafe { write(context, text.as_ptr(), text.len()) };
}

fn get_cstr<'a>(text: *const c_char) -> std::borrow::Cow<'a, str> {
    unsafe { CStr::from_ptr(text) }.to_string_lossy()
}

/// Applies the Steam settings of the last config resolve and syncs once
#[unsafe(no_mangle)]
extern "C" fn rust_steam_apply() {
    steam::apply();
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
extern "C" fn rust_lutris_apply() {
    lutris::apply();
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
unsafe extern "C" fn rust_steam_launch_command(
    app_id: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) {
    let command = steam::parse_u32(&get_cstr(app_id))
        .map(steam::get_launch_command)
        .unwrap_or_default();
    write_text(context, write, &command);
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
extern "C" fn rust_linux_display_init(host: linux_display::Host) {
    linux_display::init(host);
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn rust_linux_display_initialize() -> bool {
    linux_display::initialize()
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn rust_linux_display_revert() -> bool {
    linux_display::revert()
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn rust_linux_display_reset_persistence() -> bool {
    linux_display::reset_persistence()
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_display_schedule_revert(delay_ms: u64, reason: *const c_char) {
    linux_display::schedule_revert(Duration::from_millis(delay_ms), to_str(reason).into_owned());
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn rust_linux_display_cancel_revert() {
    linux_display::cancel_scheduled_revert();
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn rust_linux_display_shutdown_restore(drain: bool) {
    linux_display::shutdown_restore_worker(drain);
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn rust_linux_display_terminate_all() -> linux_display::Termination {
    linux_display::terminate_all()
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn rust_linux_display_get_capabilities() -> linux_display::Capabilities {
    linux_display::get_capabilities()
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_display_enumerate(
    full: bool,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    linux_display::enumerate_devices(full)
        .map(|devices| write_text(context, write, &devices.to_string()))
        .is_some()
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_display_get_capture_target(
    requested: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) {
    write_text(
        context,
        write,
        &linux_display::get_capture_target(&to_str(requested)),
    );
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
extern "C" fn rust_linux_display_get_client_capacity() -> usize {
    linux_display::get_client_output_capacity()
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_display_get_client_output(
    client: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    linux_display::get_client_output(&to_str(client))
        .map(|output| write_text(context, write, &output))
        .is_some()
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_display_remote_reserve(client: *const c_char) -> bool {
    linux_display::reserve_remote(&to_str(client))
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_display_remote_resolve_hdr(
    client: *const c_char,
    requested: bool,
    policy: u8,
) -> bool {
    use linux_display::RemoteHdrPolicy;
    let policy = match policy {
        0 => RemoteHdrPolicy::Off,
        1 => RemoteHdrPolicy::On,
        2 => RemoteHdrPolicy::Preserve,
        _ => RemoteHdrPolicy::Requested,
    };
    linux_display::resolve_remote_hdr(&to_str(client), requested, policy)
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_display_remote_apply(nodes: *const c_char) -> bool {
    match serde_json::from_str(&to_str(nodes)) {
        Ok(nodes) => linux_display::apply_remote_topology(nodes),
        Err(e) => {
            error!("Linux Remote Monitor: malformed composed topology: {e}");
            false
        }
    }
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_display_remote_get_capture_output(
    client: *const c_char,
    width: c_int,
    height: c_int,
    refresh_hz: c_int,
    hdr: bool,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let mode = linux_display::RemoteMode {
        width,
        height,
        refresh_hz,
        hdr,
    };
    linux_display::get_remote_capture_output(&to_str(client), &mode)
        .map(|output| write_text(context, write, &output))
        .is_some()
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_display_remote_remove(client: *const c_char) -> bool {
    linux_display::remove_remote(&to_str(client))
}

#[cfg(any(windows, target_os = "linux"))]
#[repr(C)]
struct ObservedMode {
    width: c_int,
    height: c_int,
    refresh_millihz: u32,
    hdr: bool,
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_display_observe_target(
    shared_virtual: bool,
    exact_id: *const c_char,
    mode: *mut ObservedMode,
    context: *mut c_void,
    write: WriteBytes,
) -> *mut c_void {
    let Some(observed) = linux_display::observe_target(shared_virtual, &to_str(exact_id)) else {
        return ptr::null_mut();
    };
    unsafe {
        *mode = ObservedMode {
            width: observed.width,
            height: observed.height,
            refresh_millihz: observed.refresh_millihz,
            hdr: observed.hdr,
        }
    };
    write_text(context, write, &observed.capture_output);
    Box::into_raw(Box::new(observed.hold)).cast()
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn rust_linux_display_preserve_for_shutdown() {
    linux_display::request_shutdown_preserve();
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn rust_linux_display_is_preserving_for_shutdown() -> bool {
    linux_display::is_preserving_for_shutdown()
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_power_release(hold: *mut c_void) {
    drop(unsafe { Box::from_raw(hold.cast::<display_power::Hold>()) });
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_rtss_init(launch: rtss::Launch) {
    rtss::init(launch);
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_rtss_streaming_start(
    enabled: bool,
    frame_limit_type: *const c_char,
    numerator: c_int,
    denominator: c_int,
) -> u8 {
    let frame_limit_type = unsafe { CStr::from_ptr(frame_limit_type) }.to_string_lossy();
    rtss::start_streaming(enabled, &frame_limit_type, numerator, denominator)
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_rtss_streaming_stop(keep_process_running: bool) {
    rtss::stop_streaming(keep_process_running);
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_rtss_audit_pending_recovery() -> bool {
    rtss::audit_pending_recovery()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_rtss_hooks_stalled() -> bool {
    rtss::are_hooks_stalled()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_rtss_warm_up() -> bool {
    rtss::warm_up()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_rtss_is_configured() -> bool {
    rtss::get_status().is_configured()
}

#[cfg(windows)]
fn to_wide<'a>(s: *const u16) -> &'a [u16] {
    unsafe { slice::from_raw_parts(s, windows::core::PCWSTR(s).len()) }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vdisplay_is_monitor_path(path: *const u16) -> bool {
    vdisplay::is_virtual_display_monitor_path(to_wide(path))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vdisplay_set_scale(
    path: *const u16,
    percent: u32,
) -> vdisplay::ScaleResult {
    vdisplay::set_scale_percent(to_wide(path), percent)
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_color_profile_get(
    path: *const u16,
    system_wide: bool,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    vdisplay::get_color_profile(to_wide(path), system_wide)
        .map(|profile| unsafe { write(context, profile.as_ptr().cast(), profile.len() * 2) })
        .is_some()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_color_profile_add(
    path: *const u16,
    name: *const u16,
    system_wide: bool,
) -> vdisplay::ColorProfileResult {
    vdisplay::add_color_profile(to_wide(path), to_wide(name), system_wide)
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_color_profile_remove(
    path: *const u16,
    name: *const u16,
    system_wide: bool,
) -> vdisplay::ColorProfileResult {
    vdisplay::remove_color_profile(to_wide(path), to_wide(name), system_wide)
}

#[cfg(windows)]
fn to_guid(guid: *const windows::core::GUID) -> windows::core::GUID {
    unsafe { *guid }
}

#[cfg(windows)]
fn to_option<'a>(s: *const c_char) -> Option<std::borrow::Cow<'a, str>> {
    (!s.is_null()).then(|| to_str(s))
}

#[cfg(windows)]
unsafe fn write_string(s: Option<String>, context: *mut c_void, write: WriteBytes) -> bool {
    s.map(|s| unsafe { write(context, s.as_ptr(), s.len()) })
        .is_some()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sudovda_init(host: sudovda::Host) {
    sudovda::init(host);
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sudovda_open() -> i32 {
    sudovda::open()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sudovda_close() {
    sudovda::close();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sudovda_ensure_ready() -> bool {
    sudovda::ensure_ready()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sudovda_is_installed() -> bool {
    sudovda::is_installed()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sudovda_duplicate_handle(handle: *mut *mut c_void) -> bool {
    use std::os::windows::io::IntoRawHandle;
    sudovda::duplicate_handle()
        .map(|duplicate| unsafe {
            *handle = duplicate.map_or(ptr::null_mut(), IntoRawHandle::into_raw_handle);
        })
        .is_ok()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sudovda_start_watchdog(failed: vdbackend::Callback) -> bool {
    sudovda::start_watchdog(failed)
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sudovda_set_feeding(enable: bool) {
    vdriver::set_sudovda_feeding(enable);
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sudovda_set_render_adapter(
    luid: *const windows::Win32::Foundation::LUID,
    name: *const u16,
    dedicated: u64,
    shared: u64,
) -> bool {
    let name = String::from_utf16_lossy(to_wide(name));
    sudovda::set_render_adapter(unsafe { *luid }, &name, dedicated, shared)
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sudovda_render_adapter_matches(
    guid: *const windows::core::GUID,
    luid: *const windows::Win32::Foundation::LUID,
    context: *const c_char,
) -> bool {
    sudovda::does_render_adapter_match(to_guid(guid), unsafe { *luid }, &to_str(context))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sudovda_set_registry_defaults() {
    vdriver::set_sudovda_registry_defaults();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn rust_sudovda_create(
    client_uid: *const c_char,
    client_name: *const c_char,
    hdr_profile: *const c_char,
    width: u32,
    height: u32,
    fps: u32,
    refresh_millihz: u32,
    guid: *const windows::core::GUID,
    replace_existing: bool,
    preserve_peers: bool,
    context: *mut c_void,
    write: unsafe extern "C" fn(context: *mut c_void, display: *const vdbackend::RawDisplay),
) -> bool {
    let request = sudovda::Request {
        client_uid: to_option(client_uid).map(Into::into),
        client_name: to_option(client_name).map(Into::into),
        hdr_profile: to_option(hdr_profile).map(Into::into),
        width,
        height,
        fps,
        refresh_millihz,
        guid: to_guid(guid),
        replace_existing,
        preserve_peers,
    };
    request
        .create()
        .map(|created| created.with_raw(|raw| unsafe { write(context, raw) }))
        .is_some()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sudovda_remove(guid: *const windows::core::GUID) -> bool {
    sudovda::remove(to_guid(guid))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sudovda_remove_all() -> bool {
    sudovda::remove_all()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_vdisplay_restore_hdr_profiles() {
    sudovda::restore_physical_hdr_profiles();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sudovda_cancel_recovery(guid: *const windows::core::GUID) {
    sudovda::cancel_recovery_monitor(to_guid(guid));
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sudovda_cancel_all_recovery() {
    sudovda::cancel_all_recovery_monitors();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sudovda_shutdown_recovery() {
    sudovda::request_recovery_shutdown();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sudovda_join_recovery() {
    sudovda::join_recovery_monitors();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vdisplay_classify_output(sunshine: bool, output: *const c_char) -> i32 {
    vdbackend::classify_output(vdbackend::Driver::of(sunshine), &to_str(output))
        .map_or(-1, i32::from)
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vdisplay_resolve_device_id(
    sunshine: bool,
    display_name: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let id = vdbackend::resolve_device_id(vdbackend::Driver::of(sunshine), &to_str(display_name));
    unsafe { write_string(id, context, write) }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vdisplay_resolve_device_id_for_client(
    sunshine: bool,
    client_name: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let id = vdbackend::resolve_device_id_for_client(
        vdbackend::Driver::of(sunshine),
        &to_str(client_name),
    );
    unsafe { write_string(id, context, write) }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vdisplay_resolve_active_device_id(
    sunshine: bool,
    preferred_output: *const c_char,
    client_name: *const c_char,
    allow_any: bool,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let id = vdbackend::resolve_active_device_id(
        vdbackend::Driver::of(sunshine),
        &to_str(preferred_output),
        &to_str(client_name),
        allow_any,
    );
    unsafe { write_string(id, context, write) }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vdisplay_resolve_any_device_id(
    sunshine: bool,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let id = vdbackend::resolve_any_device_id(vdbackend::Driver::of(sunshine));
    unsafe { write_string(id, context, write) }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sudovda_resolve_stable_device_id(
    guid: *const windows::core::GUID,
    stable_id: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let id = sudovda::resolve_stable_device_id(to_guid(guid), &to_str(stable_id));
    unsafe { write_string(id, context, write) }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vdisplay_enumerate(
    sunshine: bool,
    context: *mut c_void,
    write: unsafe extern "C" fn(
        context: *mut c_void,
        device_name: *const c_char,
        friendly_name: *const c_char,
        active: bool,
        width: i32,
        height: i32,
    ),
) {
    let displays = if sunshine {
        sunshine_vd::enumerate_displays()
    } else {
        vdbackend::enumerate_displays(vdbackend::Driver::Sudovda)
    };
    for display in displays {
        let (device_name, friendly_name) = (
            vdbackend::to_c_string(&display.device_name),
            vdbackend::to_c_string(&display.friendly_name),
        );
        unsafe {
            write(
                context,
                device_name.as_ptr(),
                friendly_name.as_ptr(),
                display.is_active,
                display.width,
                display.height,
            )
        };
    }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vdisplay_get_physical_names(
    sunshine: bool,
    context: *mut c_void,
    write: WriteBytes,
) {
    for name in vdbackend::get_physical_display_names(vdbackend::Driver::of(sunshine)) {
        unsafe { write(context, name.as_ptr(), name.len()) };
    }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vdisplay_get_cleanup_targets(
    sunshine: bool,
    context: *mut c_void,
    write: unsafe extern "C" fn(
        context: *mut c_void,
        guid: *const windows::core::GUID,
        device_id: *const u8,
        length: usize,
    ),
) {
    let targets = if sunshine {
        sunshine_vd::get_cleanup_targets()
    } else {
        sudovda::get_cleanup_targets()
    };
    for (guid, device_id) in targets {
        unsafe { write(context, &guid, device_id.as_ptr(), device_id.len()) };
    }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vdisplay_remove_cleanup_target(
    sunshine: bool,
    guid: *const windows::core::GUID,
    device_id: *const c_char,
) -> bool {
    let (guid, device_id) = (to_guid(guid), to_str(device_id));
    if sunshine {
        sunshine_vd::remove_cleanup_target(guid, &device_id)
    } else {
        sudovda::remove_cleanup_target(guid, &device_id)
    }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sunshine_init(
    host: sunshine_vd::Host,
    probe_guid: *const windows::core::GUID,
) {
    sunshine_vd::init(host, unsafe { *probe_guid });
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sunshine_open() -> i32 {
    sunshine_vd::open()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sunshine_close() {
    sunshine_vd::close();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sunshine_ensure_ready() -> bool {
    sunshine_vd::ensure_ready()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sunshine_is_installed() -> bool {
    sunshine_vd::is_installed()
}

/// A reference keeping the control device open, null without one
#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sunshine_retain_transport() -> *const c_void {
    sunshine_vd::retain_transport().map_or(ptr::null(), |transport| Arc::into_raw(transport).cast())
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sunshine_release_transport(transport: *const c_void) {
    drop(unsafe { Arc::from_raw(transport.cast::<vdcontrol::Transport>()) });
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sunshine_start_watchdog(failed: vdbackend::Callback) -> bool {
    sunshine_vd::start_watchdog(failed)
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sunshine_set_feeding(enable: bool) {
    sunshine_vd::set_feeding(enable);
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sunshine_set_render_adapter(
    luid: *const windows::Win32::Foundation::LUID,
    name: *const u16,
    dedicated: u64,
    shared: u64,
) -> bool {
    let name = String::from_utf16_lossy(to_wide(name));
    sunshine_vd::set_render_adapter(unsafe { *luid }, &name, dedicated, shared)
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sunshine_render_adapter_matches(
    guid: *const windows::core::GUID,
    luid: *const windows::Win32::Foundation::LUID,
    context: *const c_char,
) -> bool {
    sunshine_vd::does_render_adapter_match(to_guid(guid), unsafe { *luid }, &to_str(context))
}

#[cfg(windows)]
#[repr(C)]
struct SunshineRequest {
    client_uid: *const c_char,
    client_name: *const c_char,
    hdr_profile: *const c_char,
    width: u32,
    height: u32,
    fps: u32,
    refresh_millihz: u32,
    descriptor_millihz: u32,
    guid: *const windows::core::GUID,
    /// -1 leaves HDR alone
    hdr_requested: i8,
    replace_existing: bool,
    preserve_peers: bool,
    requested_resolution_only: bool,
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sunshine_create(
    request: *const SunshineRequest,
    context: *mut c_void,
    write: unsafe extern "C" fn(context: *mut c_void, display: *const vdbackend::RawDisplay),
) -> bool {
    let raw = unsafe { &*request };
    let request = sunshine_vd::Request {
        client_uid: to_option(raw.client_uid).map(Into::into),
        client_name: to_option(raw.client_name).map(Into::into),
        hdr_profile: to_option(raw.hdr_profile).map(Into::into),
        width: raw.width,
        height: raw.height,
        fps: raw.fps,
        refresh_millihz: raw.refresh_millihz,
        descriptor_millihz: raw.descriptor_millihz,
        guid: to_guid(raw.guid),
        hdr_requested: (raw.hdr_requested >= 0).then_some(raw.hdr_requested == 1),
        replace_existing: raw.replace_existing,
        preserve_peers: raw.preserve_peers,
        requested_resolution_only: raw.requested_resolution_only,
    };
    request
        .create()
        .map(|created| created.with_raw(|raw| unsafe { write(context, raw) }))
        .is_some()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sunshine_remove(guid: *const windows::core::GUID) -> bool {
    sunshine_vd::remove(to_guid(guid))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sunshine_remove_all() -> bool {
    sunshine_vd::remove_all()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sunshine_cancel_recovery(guid: *const windows::core::GUID) {
    sunshine_vd::cancel_recovery_monitor(to_guid(guid));
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sunshine_cancel_all_recovery() {
    sunshine_vd::cancel_all_recovery_monitors();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sunshine_shutdown_recovery() {
    sunshine_vd::request_recovery_shutdown();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sunshine_join_recovery() {
    sunshine_vd::join_recovery_monitors();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sunshine_supports_catalog() -> bool {
    sunshine_vd::supports_catalog()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sunshine_resolve_stable_device_id(
    guid: *const windows::core::GUID,
    stable_id: *const c_char,
    preferred_output: *const c_char,
    client_name: *const c_char,
    allow_any: bool,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let id = sunshine_vd::resolve_stable_device_id(
        to_guid(guid),
        &to_str(stable_id),
        &to_str(preferred_output),
        &to_str(client_name),
        allow_any,
    );
    unsafe { write_string(id, context, write) }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sunshine_supports_frame_push() -> bool {
    sunshine_vd::supports_frame_push()
}

#[cfg(windows)]
#[repr(C)]
struct FramePushTarget {
    lease_id: u64,
    display_id: u64,
    display_generation: u64,
    width: u32,
    height: u32,
    format: u32,
    color_space: u32,
    adapter_luid_low_part: u32,
    adapter_luid_high_part: i32,
    owner: [u8; 32],
}

/// Writes the control device's NUL-terminated path
#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sunshine_get_frame_push_target(
    output: *const c_char,
    target: *mut FramePushTarget,
    context: *mut c_void,
    write_path: unsafe extern "C" fn(context: *mut c_void, path: *const u16),
) -> bool {
    let Some((found, owner, path)) = sunshine_vd::get_frame_push_target(&to_str(output)) else {
        return false;
    };
    unsafe {
        *target = FramePushTarget {
            lease_id: found.lease_id,
            display_id: found.display_id,
            display_generation: found.display_generation,
            width: found.width,
            height: found.height,
            format: found.format,
            color_space: found.color_space,
            adapter_luid_low_part: found.adapter_luid.LowPart,
            adapter_luid_high_part: found.adapter_luid.HighPart,
            owner,
        };
        write_path(context, path.as_ptr());
    }
    true
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vdisplay_set_protected(
    guid: *const windows::core::GUID,
    device_name: *const u16,
    protect: bool,
) {
    vdisplay::set_protected(to_guid(guid), to_wide(device_name), protect);
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vdisplay_is_protected(guid: *const windows::core::GUID) -> bool {
    vdisplay::is_protected(to_guid(guid))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vdisplay_is_protected_name(device_name: *const u16) -> bool {
    vdisplay::is_protected_name(to_wide(device_name))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_input_init(platform: *const input::Platform) {
    input::init(unsafe { ptr::read(platform) });
}

#[unsafe(no_mangle)]
extern "C" fn rust_input_new(
    context: *mut c_void,
    guide_key: c_int,
    guide_controller: c_int,
    persist_gamepads: bool,
) -> *const input::Input {
    Arc::into_raw(input::Input::new(
        context,
        guide_key,
        guide_controller,
        persist_gamepads,
    ))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_input_queue(input: *const input::Input, data: *const u8, length: usize) {
    ManuallyDrop::new(unsafe { Arc::from_raw(input) })
        .queue(unsafe { slice::from_raw_parts(data, length) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_input_reset(input: *const input::Input) {
    if !input.is_null() {
        ManuallyDrop::new(unsafe { Arc::from_raw(input) }).reset();
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_input_has_gamepad(input: *const input::Input) -> bool {
    unsafe { input.as_ref() }.is_some_and(input::Input::has_gamepad)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_input_free(input: *const input::Input) {
    unsafe { Arc::from_raw(input) }.reset();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_webui_init(platform: *const webui::Platform) {
    webui::init(unsafe { ptr::read(platform) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_webui_start(
    address: *const c_char,
    port: u16,
    cert_pem: *const c_char,
    key_pem: *const c_char,
) -> *mut Service {
    let tls = http::create_tls_acceptor(&to_str(cert_pem), &to_str(key_pem), false);
    match tls.and_then(|tls| Ok(webui::start(&to_str(address), port, tls)?)) {
        Ok(service) => into_handle(service),
        Err(e) => {
            error!("Couldn't serve the web UI on port {port}: {e}");
            ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn rust_webui_load_credentials() -> bool {
    let _lock = state::lock();
    auth::load_credentials()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_webui_save_credentials(
    username: *const c_char,
    password: *const c_char,
) -> bool {
    let _lock = state::lock();
    auth::save_credentials(&to_str(username), &to_str(password))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_webui_get_relay_token(
    client_uuid: *const c_char,
    client_name: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    webui::get_relay_token(&to_str(client_uuid), &to_str(client_name))
        .map(|token| unsafe { write(context, token.as_ptr(), token.len()) })
        .is_some()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_helper_init(shutdown_requested: extern "C" fn() -> bool) {
    dhclient::init(shutdown_requested);
}

/// The cancel as dhhost takes it: none when it never cancels
#[cfg(windows)]
fn with_cancel<R>(
    cancel: vdriver::Cancel,
    function: impl FnOnce(Option<&dyn Fn() -> bool>) -> R,
) -> R {
    let cancelled = || cancel.is_cancelled();
    function(
        cancel
            .is_possible()
            .then_some(&cancelled as &dyn Fn() -> bool),
    )
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_host_init(host: dhhost::Host) {
    dhhost::init(host);
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_request_init(host: display_request::Host) {
    display_request::init(host);
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_revert(
    prefer_golden: bool,
    override_owners: bool,
    allow_disabled: bool,
    retain_paused_game: bool,
    remove_after_restore: bool,
) -> bool {
    dhhost::revert(
        prefer_golden,
        override_owners,
        allow_disabled,
        retain_paused_game,
        remove_after_restore,
    )
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_apply_pending(cancel: vdriver::Cancel) -> bool {
    with_cancel(cancel, dhhost::apply_pending)
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_has_pending_apply() -> bool {
    dhhost::has_pending_apply()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_clear_pending_apply() {
    dhhost::clear_pending_apply();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_cancel_final_restore_removal() {
    dhhost::cancel_final_restore_removal();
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
extern "C" fn rust_display_export_golden() -> bool {
    dhhost::export_golden()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_is_maintenance_available() -> bool {
    dhhost::is_maintenance_available()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_reset_persistence() -> bool {
    dhhost::reset_persistence()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_get_ms_since_apply() -> i64 {
    dhhost::get_ms_since_apply()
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

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_cleanup(
    reason: *const c_char,
    enforce_restore: bool,
    guid: *const windows::core::GUID,
    disengage: bool,
) -> dhhost::CleanupResult {
    let guid = (!guid.is_null()).then(|| to_guid(guid));
    dhhost::run_cleanup(&to_str(reason), enforce_restore, guid, disengage, false)
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_terminate_all(reason: *const c_char) -> dhhost::CleanupResult {
    dhhost::terminate_all(&to_str(reason))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_is_cleanup_in_progress() -> bool {
    dhhost::is_cleanup_in_progress()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_get_physical_topology(context: *mut c_void, write: WriteBytes) {
    let topology = serde_json::to_string(&dhhost::get_physical_topology()).ok();
    unsafe { write_string(topology, context, write) };
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_apply_remote_topology(topology: *const c_char) -> bool {
    serde_json::from_str(&to_str(topology))
        .is_ok_and(|topology| dhhost::apply_remote_topology(&topology))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_get_framegen_support(
    hint: *const c_char,
    targets: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let targets: Vec<i32> = serde_json::from_str(&to_str(targets)).unwrap_or_default();
    let support = dhhost::get_framegen_support(&to_str(hint), &targets);
    unsafe { write_string(support.map(|support| support.to_string()), context, write) }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_helper_set_refresh_rate(
    device_id: *const c_char,
    numerator: u32,
    denominator: u32,
) -> bool {
    dhclient::send_refresh_rate(&to_str(device_id), numerator, denominator)
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_enumerate(
    full: bool,
    skip_recovery: bool,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    unsafe { write_string(displays::enumerate(full, skip_recovery), context, write) }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_get_display_name(
    device_id: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let name = display::device::get_display_name_of(&to_str(device_id));
    unsafe { write_string(Some(name).filter(|name| !name.is_empty()), context, write) }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_is_sdr_only(device_id: *const c_char) -> bool {
    displays::is_sdr_only(&to_str(device_id))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_apply_hdr_state(
    device_id: *const c_char,
    enabled: bool,
    allow_mutation: bool,
) -> bool {
    displays::apply_hdr_state(&to_str(device_id), enabled, allow_mutation)
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vdisplay_is_managed_output(output: *const c_char) -> c_int {
    displays::is_managed_output(&to_str(output)).map_or(-1, c_int::from)
}

/// Null when the display mutation scope is closed
#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_mutation_enter(wait: bool, cancel: vdriver::Cancel) -> *mut c_void {
    display::protocol::GATE
        .enter(wait, &|| cancel.is_cancelled())
        .map_or(ptr::null_mut(), |scope| {
            Box::into_raw(Box::new(scope)).cast()
        })
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_mutation_leave(scope: *mut c_void) {
    drop(unsafe { Box::from_raw(scope.cast::<display::protocol::GateScope>()) });
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_observe_target(
    shared_virtual: bool,
    device_id: *const c_char,
    shared_guid: *const c_char,
    mode: *mut ObservedMode,
    get_capture_outputs: unsafe extern "C" fn(context: *mut c_void, write: WriteBytes),
    fence_unknown: extern "C" fn(),
    context: *mut c_void,
    write: WriteBytes,
) -> *const c_void {
    unsafe extern "C" fn push(context: *mut c_void, data: *const u8, length: usize) {
        let names = unsafe { &mut *context.cast::<Vec<String>>() };
        names.push(
            String::from_utf8_lossy(unsafe { slice::from_raw_parts(data, length) }).into_owned(),
        );
    }
    let get_outputs = || {
        let mut names = Vec::new();
        unsafe { get_capture_outputs((&raw mut names).cast(), push) };
        names
    };
    let Some((hold, observed)) = borrow::observe_target(
        shared_virtual,
        &to_str(device_id),
        &to_str(shared_guid),
        &get_outputs,
        fence_unknown,
    ) else {
        return ptr::null();
    };
    unsafe {
        *mode = ObservedMode {
            width: observed.width,
            height: observed.height,
            refresh_millihz: observed.refresh_millihz,
            hdr: observed.hdr,
        };
        write(
            context,
            observed.capture_output.as_ptr(),
            observed.capture_output.len(),
        );
    }
    Arc::into_raw(hold).cast()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_borrow_release(hold: *const c_void) {
    drop(unsafe { Arc::from_raw(hold.cast::<borrow::Hold>()) });
}

fn pass_monitor_state(
    monitor: topology::MonitorState,
    state: *mut launch::RawMonitorState,
    context: *mut c_void,
    write: WriteBytes,
) {
    unsafe {
        *state = launch::RawMonitorState {
            accepted: monitor.accepted,
            ready: monitor.ready,
            retryable: monitor.retryable,
            hdr_enabled: monitor.hdr_enabled,
        };
        write(context, monitor.output.as_ptr(), monitor.output.len());
        write(context, monitor.error.as_ptr(), monitor.error.len());
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_topology_init(platform: *const topology::Platform) {
    topology::init(unsafe { ptr::read(platform) });
}

#[unsafe(no_mangle)]
extern "C" fn rust_topology_init_leases(leases: topology::Leases) {
    topology::init_leases(leases);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_topology_set_baseline(nodes: *const c_char, idle: bool) {
    let nodes = serde_json::from_str(&to_str(nodes)).unwrap_or_default();
    if idle {
        topology::refresh_idle_physical_baseline(nodes);
    } else {
        topology::set_physical_baseline(nodes);
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_topology_get_clients(
    managed: bool,
    context: *mut c_void,
    write: WriteBytes,
) {
    let clients = if managed {
        topology::get_managed_client_ids()
    } else {
        topology::get_protected_monitor_ids()
    };
    for client in clients {
        unsafe { write(context, client.as_ptr(), client.len()) };
    }
}

#[unsafe(no_mangle)]
extern "C" fn rust_topology_has_owner() -> bool {
    !topology::get_managed_client_ids().is_empty()
}

#[unsafe(no_mangle)]
extern "C" fn rust_topology_has_monitor_owner() -> bool {
    !topology::get_protected_monitor_ids().is_empty()
}

#[unsafe(no_mangle)]
extern "C" fn rust_topology_has_live_owner() -> bool {
    topology::has_live_managed_client()
}

#[unsafe(no_mangle)]
extern "C" fn rust_topology_is_capture_draining() -> bool {
    topology::is_normal_capture_draining()
}

#[unsafe(no_mangle)]
extern "C" fn rust_topology_is_cleanup_allowed() -> bool {
    topology::is_generic_cleanup_allowed()
}

#[unsafe(no_mangle)]
extern "C" fn rust_topology_is_restore_allowed() -> bool {
    topology::is_physical_restore_allowed()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_topology_get_recovery_clients(
    capture_runtime_owned: bool,
    context: *mut c_void,
    write: WriteBytes,
) {
    for client in topology::get_idle_recovery_client_ids(capture_runtime_owned) {
        unsafe { write(context, client.as_ptr(), client.len()) };
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_topology_retain_capture(
    client: *const c_char,
    token: u64,
) -> *mut topology::CaptureReference {
    topology::retain_normal_game_capture(&to_str(client), token)
        .map_or(ptr::null_mut(), |reference| {
            Box::into_raw(Box::new(reference))
        })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_topology_release_capture(reference: *mut topology::CaptureReference) {
    drop(unsafe { Box::from_raw(reference) });
}

#[unsafe(no_mangle)]
extern "C" fn rust_topology_release_drained() {
    topology::release_drained_normal_game_identities();
}

#[unsafe(no_mangle)]
extern "C" fn rust_topology_release_games() {
    topology::release_all_normal_game_identities();
}

#[unsafe(no_mangle)]
extern "C" fn rust_topology_release_idle(app_running: bool, capture_runtime_owned: bool) {
    topology::release_idle_normal_game_identities(app_running, capture_runtime_owned);
}

#[unsafe(no_mangle)]
extern "C" fn rust_topology_complete_restored_cleanup() {
    topology::complete_restored_normal_game_cleanup();
}

#[unsafe(no_mangle)]
extern "C" fn rust_topology_shutdown(preserve_owned_displays: bool) {
    topology::shutdown(preserve_owned_displays);
}

#[unsafe(no_mangle)]
extern "C" fn rust_topology_is_shutdown_complete() -> bool {
    topology::is_shutdown_complete()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_topology_activate(
    client: *const c_char,
    label: *const c_char,
    mode: topology::Mode,
    generation: u64,
    state: *mut launch::RawMonitorState,
    context: *mut c_void,
    write: WriteBytes,
) {
    let monitor = topology::activate_or_resume(&to_str(client), &to_str(label), mode, generation);
    pass_monitor_state(monitor, state, context, write);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_topology_snapshot(
    client: *const c_char,
    generation: u64,
    state: *mut launch::RawMonitorState,
    context: *mut c_void,
    write: WriteBytes,
) {
    pass_monitor_state(
        topology::snapshot_monitor(&to_str(client), generation),
        state,
        context,
        write,
    );
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_topology_release_monitor(
    client: *const c_char,
    generation: u64,
    reason: *const c_char,
) -> bool {
    topology::release_monitor(&to_str(client), generation, &to_str(reason))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_topology_notify_transport_lost(client: *const c_char, generation: u64) {
    topology::notify_transport_lost(&to_str(client), generation);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_topology_unpair(client: *const c_char) {
    topology::unpair_client(&to_str(client));
}
