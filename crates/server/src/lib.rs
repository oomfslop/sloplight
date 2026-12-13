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
#[cfg_attr(windows, path = "discovery/windows.rs")]
#[cfg_attr(target_os = "macos", path = "discovery/macos.rs")]
#[cfg_attr(not(any(windows, target_os = "macos")), path = "discovery/avahi.rs")]
mod discovery;
#[cfg(target_os = "linux")]
mod display_power;
#[cfg(windows)]
mod displays;
mod history;
mod http;
mod input;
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
mod state;
mod steam;
mod stream;
#[cfg(windows)]
mod sudovda;
#[cfg(windows)]
mod sunshine_vd;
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
unsafe extern "C" fn rust_nvhttp_serverinfo(request: *mut http::HttpRequest, state: *const c_char) {
    nvhttp::serverinfo(unsafe { &mut *request }, &parse_json_object(state).into());
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvhttp_applist(request: *mut http::HttpRequest, state: *const c_char) {
    nvhttp::applist(unsafe { &mut *request }, &parse_json_object(state).into());
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvhttp_appasset(
    request: *mut http::HttpRequest,
    id_text: *const c_char,
    id: i32,
    uuid: *const c_char,
    running_app_id: i32,
) {
    nvhttp::appasset(
        unsafe { &mut *request },
        &to_str(id_text),
        id,
        &to_str(uuid),
        running_app_id,
    );
}

fn write_str(context: *mut c_void, write: WriteBytes, text: &str) {
    unsafe { write(context, text.as_ptr(), text.len()) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_remote_identify(id: i32, uuid: *const c_char, running_app_id: i32) -> u8 {
    let configured = remote_session::get_configured(&apps::get_published());
    remote_session::identify_in(id, &to_str(uuid), running_app_id, &configured) as u8
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_remote_resolve_cached_game(
    client: *const c_char,
    id: i32,
    uuid: *const c_char,
    app_id: *mut i32,
    context: *mut c_void,
    write: WriteBytes,
) -> u8 {
    let configured = remote_session::get_configured(&apps::get_published());
    match remote_session::resolve_tile(&to_str(client), id, &to_str(uuid), &configured) {
        remote_session::CachedGame::Unknown => 0,
        remote_session::CachedGame::Resolved(app) => {
            unsafe { *app_id = app.id };
            write_str(context, write, &app.uuid);
            1
        }
        remote_session::CachedGame::Unavailable => 2,
    }
}

#[unsafe(no_mangle)]
extern "C" fn rust_remote_is_removed(control: u8) -> bool {
    remote_session::is_removed(control.into())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_remote_dispatch(
    client: *const c_char,
    control: u8,
    game_running: bool,
) -> remote_session::Dispatch {
    let owner = remote_session::get_owner_role(&to_str(client));
    remote_session::dispatch(control.into(), owner, game_running)
}

#[unsafe(no_mangle)]
extern "C" fn rust_remote_get_completion(control: u8) -> *const c_char {
    remote_session::get_completion(control.into()).map_or(ptr::null(), CStr::as_ptr)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_remote_confirm(
    replacement: bool,
    client: *const c_char,
    generation: u64,
    app_id: i32,
) -> bool {
    let confirmations = if replacement {
        &remote_session::APP_REPLACEMENTS
    } else {
        &remote_session::TERMINATIONS
    };
    remote_session::confirm(confirmations, &to_str(client), generation, app_id)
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
unsafe extern "C" fn rust_remote_get_owner_role(client: *const c_char) -> u8 {
    remote_session::get_owner_role(&to_str(client)) as u8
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
unsafe extern "C" fn rust_remote_remember_owner(
    client: *const c_char,
    role: u8,
    generation: u64,
    monitor_profile: *const c_char,
) {
    let profile = (!monitor_profile.is_null()).then(|| parse_json_object(monitor_profile).into());
    remote_session::remember_owner(&to_str(client), role.into(), generation, profile);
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
unsafe extern "C" fn rust_remote_select_profile(
    client: *const c_char,
    selected: *const c_char,
    resume: bool,
    monitor: bool,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    remote_session::select_profile(&to_str(client), &to_str(selected), resume, monitor)
        .map(|profile| write_str(context, write, &profile.to_string()))
        .is_some()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_http_free(request: *mut http::HttpRequest) {
    drop(unsafe { Box::from_raw(request) });
}

#[repr(C)]
pub struct RawPaths {
    sunshine: *const c_char,
    vibeshine: *const c_char,
    credentials: *const c_char,
}

fn to_paths(paths: *const RawPaths) -> Option<state::Paths> {
    let paths = unsafe { paths.as_ref() }?;
    Some(state::Paths {
        sunshine: to_str(paths.sunshine).into_owned(),
        vibeshine: to_str(paths.vibeshine).into_owned(),
        credentials: to_str(paths.credentials).into_owned(),
    })
}

fn write_json(value: &impl Serialize, context: *mut c_void, write: WriteBytes) {
    let json = serde_json::to_vec(value).unwrap();
    unsafe { write(context, json.as_ptr(), json.len()) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_state_load(
    paths: *const RawPaths,
    path: *const c_char,
    for_update: bool,
    context: *mut c_void,
    write: WriteBytes,
) -> c_int {
    let (status, tree) = state::load(&to_paths(paths).unwrap(), &to_str(path), for_update);
    write_json(&tree, context, write);
    status as c_int
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_state_write(
    paths: *const RawPaths,
    path: *const c_char,
    json: *const c_char,
) -> *const c_char {
    let Some(tree) = state::parse_tree(unsafe { CStr::from_ptr(json) }.to_bytes()) else {
        return c"refusing to write malformed JSON".as_ptr();
    };
    match state::write(&to_paths(paths).unwrap(), &to_str(path), &tree) {
        Ok(()) => ptr::null(),
        Err(error) => error.as_ptr(),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_state_recover_credentials(paths: *const RawPaths) -> bool {
    state::recover_credentials(&to_paths(paths).unwrap())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_state_migrate_recent_keys(paths: *const RawPaths) {
    state::migrate_recent_keys(&to_paths(paths).unwrap());
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_state_check_primary(json: *const c_char) -> bool {
    state::parse_tree(unsafe { CStr::from_ptr(json) }.to_bytes())
        .is_some_and(|tree| state::is_valid_snapshot(&tree, false))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_load(
    paths: *const RawPaths,
    credentials_created: bool,
    unique_id: *mut c_void,
    layout: *mut c_void,
    write: WriteBytes,
) -> c_int {
    let Some((id, current_layout, created)) =
        clients::load(&to_paths(paths).unwrap(), credentials_created)
    else {
        return 0;
    };
    unsafe {
        write(unique_id, id.as_ptr(), id.len());
        write(layout, current_layout.as_ptr(), current_layout.len());
    }
    if created { 2 } else { 1 }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_save(paths: *const RawPaths) -> bool {
    clients::save(&to_paths(paths).unwrap())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_add(
    paths: *const RawPaths,
    name: *const c_char,
    cert: *const c_char,
) -> bool {
    clients::add(to_paths(paths).as_ref(), &to_str(name), &to_str(cert))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_set(
    paths: *const RawPaths,
    uuid: *const c_char,
    field: *const c_char,
    value: bool,
    previous: *mut bool,
) -> c_int {
    match clients::set(
        to_paths(paths).as_ref(),
        &to_str(uuid),
        &to_str(field),
        value,
    ) {
        Some((was, saved)) => {
            unsafe { *previous = was };
            saved.into()
        }
        None => -1,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_update(uuid: *const c_char, patch: *const c_char) -> bool {
    serde_json::from_slice(unsafe { CStr::from_ptr(patch) }.to_bytes())
        .is_ok_and(|patch| clients::update(&to_str(uuid), &patch))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_remove(paths: *const RawPaths, uuid: *const c_char) -> bool {
    clients::remove(to_paths(paths).as_ref(), &to_str(uuid))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_clear(
    paths: *const RawPaths,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    clients::clear(to_paths(paths).as_ref())
        .map(|uuids| write_json(&uuids, context, write))
        .is_some()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_list(context: *mut c_void, write: WriteBytes) {
    write_json(&clients::list(), context, write);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_get_layout(context: *mut c_void, write: WriteBytes) {
    let layout = clients::get_layout();
    unsafe { write(context, layout.as_ptr(), layout.len()) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_clients_set_layout(layout: *const c_char) {
    clients::set_layout(to_str(layout).into_owned());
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
unsafe extern "C" fn rust_apps_init(platform: *const apps::Platform) {
    apps::init(unsafe { ptr::read(platform) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_apps_load(
    paths: *const RawPaths,
    settings: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let result = serde_json::from_slice(unsafe { CStr::from_ptr(settings) }.to_bytes())
        .map_err(|e| e.to_string())
        .and_then(|settings| apps::load(&to_paths(paths).unwrap(), &settings));
    match result {
        Ok(catalog) => {
            unsafe { write(context, catalog.as_ptr(), catalog.len()) };
            true
        }
        Err(e) => {
            error!("Couldn't load the apps: {e}");
            false
        }
    }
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
unsafe extern "C" fn rust_process_prepare(app: *const c_char) {
    match serde_json::from_slice(unsafe { CStr::from_ptr(app) }.to_bytes()) {
        Ok(app) => process::prepare(app),
        Err(e) => error!("Invalid app: {e}"),
    }
}

#[unsafe(no_mangle)]
extern "C" fn rust_process_launch() -> bool {
    process::launch()
}

#[unsafe(no_mangle)]
extern "C" fn rust_process_poll(app_id: c_int) -> c_int {
    process::poll(app_id)
}

#[unsafe(no_mangle)]
extern "C" fn rust_process_terminate(keep_app_running: bool) {
    process::terminate(keep_app_running);
}

#[unsafe(no_mangle)]
extern "C" fn rust_process_get_state() -> process::State {
    process::get_state()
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
unsafe extern "C" fn rust_linux_display_prepare(
    session: *mut linux_display::Session,
    no_active_sessions: bool,
    allow_display_changes: bool,
    output: *mut c_void,
    error: *mut c_void,
    write: WriteBytes,
) {
    let prepared = linux_display::prepare_session(
        unsafe { &mut *session },
        no_active_sessions,
        allow_display_changes,
    );
    write_text(output, write, &prepared.output);
    write_text(error, write, &prepared.error);
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_display_apply(session: *mut linux_display::Session) -> bool {
    linux_display::apply_session(unsafe { &mut *session })
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_display_publish(session: *mut linux_display::Session) -> bool {
    linux_display::publish_session_state(unsafe { &mut *session })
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
unsafe extern "C" fn rust_linux_display_enumerate(full: bool, context: *mut c_void, write: WriteBytes) -> bool {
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
    write_text(context, write, &linux_display::get_capture_target(&to_str(requested)));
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
    let mode = linux_display::RemoteMode { width, height, refresh_hz, hdr };
    linux_display::get_remote_capture_output(&to_str(client), &mode)
        .map(|output| write_text(context, write, &output))
        .is_some()
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_display_remote_remove(client: *const c_char) -> bool {
    linux_display::remove_remote(&to_str(client))
}

#[cfg(target_os = "linux")]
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
extern "C" fn rust_display_power_acquire() -> *mut c_void {
    display_power::acquire().map_or(ptr::null_mut(), |hold| Box::into_raw(Box::new(hold)).cast())
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_power_release(hold: *mut c_void) {
    drop(unsafe { Box::from_raw(hold.cast::<display_power::Hold>()) });
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_lossless_stop() {
    lossless::stop();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_lossless_resolve_executable(
    configured: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) -> bool {
    let configured = unsafe { CStr::from_ptr(configured) }.to_string_lossy();
    let Some(path) = lossless::resolve_executable(&configured) else {
        return false;
    };
    let path = path.to_string_lossy();
    unsafe { write(context, path.as_ptr(), path.len()) };
    true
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
#[unsafe(no_mangle)]
extern "C" fn rust_rtss_process_running() -> bool {
    rtss::is_process_running()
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
extern "C" fn rust_vdisplay_get_primary_scale() -> u32 {
    vdisplay::get_primary_scale_percent().unwrap_or(0)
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
unsafe extern "C" fn rust_hdr_profile_peak_nits(selection: *const c_char, nits: *mut u32) -> bool {
    vdisplay::get_hdr_profile_peak_nits(&to_str(selection))
        .map(|peak| unsafe { *nits = peak })
        .is_some()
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
unsafe extern "C" fn rust_vdisplay_apply_hdr_profile(
    sunshine: bool,
    client_name: *const c_char,
    hdr_profile: *const c_char,
    device_id: *const c_char,
) {
    sudovda::apply_physical_hdr_profile(
        vdbackend::Driver::of(sunshine),
        to_option(client_name).as_deref(),
        to_option(hdr_profile).as_deref(),
        to_option(device_id).as_deref(),
    );
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_vdisplay_restore_hdr_profiles() {
    sudovda::restore_physical_hdr_profiles();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sudovda_schedule_recovery(recovery: *const vdbackend::RawRecovery) {
    sudovda::schedule_recovery_monitor(unsafe { &*recovery });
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
unsafe extern "C" fn rust_sudovda_is_tracked(guid: *const windows::core::GUID) -> bool {
    sudovda::is_tracked(to_guid(guid))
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
unsafe extern "C" fn rust_vdisplay_cleanup_target_matches(
    sunshine: bool,
    guid: *const windows::core::GUID,
    device_id: *const c_char,
) -> bool {
    let (guid, device_id) = (to_guid(guid), to_str(device_id));
    if sunshine {
        sunshine_vd::does_cleanup_target_match(guid, &device_id)
    } else {
        sudovda::does_cleanup_target_match(guid, &device_id)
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
unsafe extern "C" fn rust_sunshine_schedule_recovery(recovery: *const vdbackend::RawRecovery) {
    sunshine_vd::schedule_recovery_monitor(unsafe { &*recovery });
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
unsafe extern "C" fn rust_sunshine_is_tracked(guid: *const windows::core::GUID) -> bool {
    sunshine_vd::is_tracked(to_guid(guid))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sunshine_has_owned_displays() -> bool {
    sunshine_vd::has_owned_displays()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sunshine_allows_shared_capture() -> bool {
    sunshine_vd::allows_shared_capture()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_sunshine_supports_catalog() -> bool {
    sunshine_vd::supports_catalog()
}

/// -1 while unverified
#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sunshine_catalog_matches(
    guid: *const windows::core::GUID,
    width: u32,
    height: u32,
    requested_only: bool,
) -> i32 {
    sunshine_vd::does_catalog_match(to_guid(guid), width, height, requested_only)
        .map_or(-1, i32::from)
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
    auth::load_credentials()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_webui_save_credentials(
    username: *const c_char,
    password: *const c_char,
) -> bool {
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

/// Remaining nanoseconds, negative for none
#[cfg(windows)]
fn to_deadline(remaining_ns: i64) -> dhclient::Deadline {
    u64::try_from(remaining_ns)
        .ok()
        .map(|ns| std::time::Instant::now() + Duration::from_nanos(ns))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_helper_init(shutdown_requested: extern "C" fn() -> bool) {
    dhclient::init(shutdown_requested);
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_helper_set_process_id(pid: u32) {
    dhclient::set_expected_process_id(pid);
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_helper_create_endpoint(name: *const c_char) -> bool {
    dhclient::create_endpoint(&to_str(name))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_helper_clear_endpoint() {
    dhclient::clear_endpoint();
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_helper_authorize(process: *mut c_void) -> bool {
    dhclient::authorize_client(windows::Win32::Foundation::HANDLE(process))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_helper_reset_connection(
    cancel: vdriver::Cancel,
    deadline_ns: i64,
) -> bool {
    dhclient::reset_connection_cancellable(&|| cancel.is_cancelled(), to_deadline(deadline_ns))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_helper_ping() -> bool {
    dhclient::send_ping()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_helper_ping_cancellable(
    timeout_ms: c_int,
    cancel: vdriver::Cancel,
    deadline_ns: i64,
) -> bool {
    dhclient::send_ping_cancellable(
        timeout_ms,
        &|| cancel.is_cancelled(),
        to_deadline(deadline_ns),
    )
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_helper_ping_fast(timeout_ms: c_int, deadline_ns: i64) -> bool {
    dhclient::send_ping_fast(timeout_ms, to_deadline(deadline_ns))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_helper_send_log_level(level: c_int) -> bool {
    dhclient::send_log_level(level)
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_helper_disarm_fast(timeout_ms: c_int, deadline_ns: i64) -> bool {
    dhclient::send_disarm_fast(timeout_ms, to_deadline(deadline_ns))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_helper_apply(
    json: *const c_char,
    cancel: vdriver::Cancel,
    timeout_ms: c_int,
    shutdown_class: bool,
    sent: *mut dhclient::SentApply,
) -> bool {
    let result = dhclient::send_apply(
        &to_str(json),
        &|| cancel.is_cancelled(),
        timeout_ms,
        shutdown_class,
    );
    unsafe { *sent = result.unwrap_or_default() };
    unsafe { (*sent).request_id != 0 }
}

/// -1 unknown, 0 failed, 1 verified
#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_helper_wait_for_verification(
    timeout_ms: c_int,
    cancel: vdriver::Cancel,
    request_id: u64,
    wait_generation: u64,
    connection_generation: u64,
) -> c_int {
    dhclient::wait_for_verification(
        timeout_ms,
        &|| cancel.is_cancelled(),
        request_id,
        wait_generation,
        connection_generation,
    )
    .map_or(-1, c_int::from)
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_helper_reactivate(
    device_id: *const c_char,
    cancel: vdriver::Cancel,
    timeout_ms: c_int,
) -> bool {
    dhclient::send_owned_reactivation(&to_str(device_id), &|| cancel.is_cancelled(), timeout_ms)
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
unsafe extern "C" fn rust_display_helper_revert(
    json: *const c_char,
    connection_generation: *mut u64,
) -> bool {
    let sent = dhclient::send_revert(&to_str(json));
    if !connection_generation.is_null() {
        unsafe { *connection_generation = sent.unwrap_or(0) };
    }
    sent.is_some()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_helper_revert_within(
    json: *const c_char,
    deadline_ns: i64,
    cancel: vdriver::Cancel,
) -> bool {
    let deadline = to_deadline(deadline_ns.max(0)).unwrap();
    dhclient::send_revert_within(&to_str(json), deadline, &|| cancel.is_cancelled())
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_helper_query_recovery(
    ticket: u64,
    connection_generation: u64,
    park: bool,
    timeout_ms: i64,
    receive_only: bool,
    status: *mut dhclient::RecoveryStatus,
) -> bool {
    let timeout = Duration::from_millis(u64::try_from(timeout_ms).unwrap_or(0));
    let result =
        dhclient::query_recovery_status(ticket, connection_generation, park, timeout, receive_only);
    let found = result.is_some();
    unsafe { *status = result.unwrap_or_default() };
    found
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_helper_export_golden(json: *const c_char) -> bool {
    dhclient::send_export_golden(&to_str(json))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_helper_reset() -> bool {
    dhclient::send_reset()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_helper_snapshot(json: *const c_char) -> bool {
    dhclient::send_snapshot_current(&to_str(json))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_helper_snapshot_and_wait(
    json: *const c_char,
    timeout_ms: c_int,
) -> bool {
    dhclient::send_snapshot_current_and_wait(&to_str(json), timeout_ms)
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_helper_snapshot_within(
    json: *const c_char,
    deadline_ns: i64,
    cancel: vdriver::Cancel,
) -> bool {
    let deadline = to_deadline(deadline_ns.max(0)).unwrap();
    dhclient::send_snapshot_current_within(&to_str(json), deadline, &|| cancel.is_cancelled())
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_helper_has_acknowledged_apply() -> bool {
    dhclient::has_acknowledged_apply()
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
unsafe extern "C" fn rust_display_get_topology(context: *mut c_void, write: WriteBytes) {
    let topology = serde_json::to_string(&displays::get_topology()).ok();
    unsafe { write_string(topology, context, write) };
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_apply_topology(
    topology: *const c_char,
    label: *const c_char,
) -> bool {
    serde_json::from_str(&to_str(topology))
        .is_ok_and(|topology| displays::apply_topology(&topology, &to_str(label)))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_apply_in_process(
    config: *const c_char,
    topology: *const c_char,
) -> c_int {
    let (Ok(config), Ok(topology)) = (
        serde_json::from_str(&to_str(config)),
        serde_json::from_str(&to_str(topology)),
    ) else {
        return 2;
    };
    match displays::apply_in_process(&config, &topology) {
        display::settings::ApplyResult::Ok => 0,
        display::settings::ApplyResult::ApiTemporarilyUnavailable => 1,
        _ => 2,
    }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_get_physical_ids(context: *mut c_void, write: WriteBytes) {
    for id in displays::get_physical_ids() {
        unsafe { write(context, id.as_ptr(), id.len()) };
    }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_display_capture_physical() -> *mut display::types::Snapshot {
    displays::capture_physical().map_or(ptr::null_mut(), |snapshot| {
        Box::into_raw(Box::new(snapshot))
    })
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_physical_covers(
    snapshot: *const display::types::Snapshot,
    device_id: *const c_char,
) -> bool {
    let id = to_str(device_id);
    unsafe { &*snapshot }
        .modes
        .keys()
        .any(|active| active.eq_ignore_ascii_case(&id))
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_is_physical_unchanged(
    snapshot: *const display::types::Snapshot,
) -> bool {
    displays::capture_physical().is_some_and(|current| current == *unsafe { &*snapshot })
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_restore_physical(
    snapshot: *const display::types::Snapshot,
) -> bool {
    displays::restore_physical(unsafe { &*snapshot })
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_free_physical(snapshot: *mut display::types::Snapshot) {
    drop(unsafe { Box::from_raw(snapshot) });
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_read_edid(
    device_id: *const c_char,
    context: *mut c_void,
    write: WriteBytes,
) {
    let edid = displays::read_edid(&to_str(device_id));
    unsafe { write(context, edid.as_ptr(), edid.len()) };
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
extern "C" fn rust_display_restore_monitor_settings() -> bool {
    displays::restore_monitor_settings()
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_recover_physical(database_restored: *mut bool) -> bool {
    displays::recover_physical(unsafe { &mut *database_restored })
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
unsafe extern "C" fn rust_display_borrow_observe(
    context: *mut c_void,
    observe: unsafe extern "C" fn(context: *mut c_void) -> bool,
    fence_unknown: extern "C" fn(),
) -> *const c_void {
    borrow::observe(&mut || unsafe { observe(context) }, fence_unknown)
        .map_or(ptr::null(), |hold| Arc::into_raw(hold).cast())
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_display_borrow_release(hold: *const c_void) {
    drop(unsafe { Arc::from_raw(hold.cast::<borrow::Hold>()) });
}
