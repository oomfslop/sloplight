//! The web UI server: its files, routes, authentication and CSRF checks. Live platform and
//! session state comes from the C++ server through `Platform`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{c_int, c_void};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{LazyLock, Mutex, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use log::{debug, info, warn};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use regex::Regex;
use serde_json::{Value, json};

use crate::apps::parse_int_prefix;
use crate::apps_api::{self, get_str};
use crate::auth::{self, Issued};
use tokio_rustls::TlsAcceptor;

use crate::http::{self, HttpRequest, RawRequest, RawStr};
use crate::{WriteBytes, api, history, logs};

const SESSION_COOKIE: &str = "__Host-sunshine_session";
const REFRESH_COOKIE: &str = "__Host-sunshine_refresh";
const COOKIE_ATTRIBUTES: &str = "Path=/; HttpOnly; SameSite=Strict; Secure; Priority=High";
pub const PLATFORM_NAME: &str = if cfg!(windows) {
    "windows"
} else if cfg!(target_os = "macos") {
    "macos"
} else if cfg!(target_os = "freebsd") {
    "freebsd"
} else {
    "linux"
};
/// What curl_easy_escape leaves alone
pub const COOKIE_SAFE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
const MIME_TYPES: [(&str, &str); 17] = [
    ("css", "text/css"),
    ("gif", "image/gif"),
    ("htm", "text/html"),
    ("html", "text/html"),
    ("ico", "image/x-icon"),
    ("jpeg", "image/jpeg"),
    ("jpg", "image/jpeg"),
    ("js", "application/javascript"),
    ("json", "application/json"),
    ("map", "application/json"),
    ("png", "image/png"),
    ("svg", "image/svg+xml"),
    ("ttf", "font/ttf"),
    ("txt", "text/plain"),
    ("wasm", "application/wasm"),
    ("woff2", "font/woff2"),
    ("xml", "text/xml"),
];
const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; base-uri 'self'; connect-src 'self' https://api.github.com https://raw.githubusercontent.com wss:; font-src 'self'; form-action 'self'; frame-ancestors 'none'; img-src 'self' https://images.igdb.com data: blob:; media-src 'self' blob:; object-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; worker-src 'self' blob:";

type Handler = fn(&RawRequest, &str) -> Option<Reply>;

/// Where a route runs: on the server thread, or on one of the workers that keep slow display
/// and metadata queries from stalling it, and each other
#[derive(Clone, Copy, PartialEq)]
enum Lane {
    Inline,
    Display,
    Metadata,
}

const WINDOWS: bool = cfg!(windows);
const LINUX: bool = cfg!(target_os = "linux");

/// Method, pattern, whether this platform has it, lane, handler
const ROUTES: [(&str, &str, bool, Lane, Handler); 71] = [
    ("GET", "/api/csrf-token", true, Lane::Inline, get_csrf_token),
    ("POST", "/api/auth/login", true, Lane::Inline, login),
    ("POST", "/api/auth/refresh", true, Lane::Inline, refresh),
    ("POST", "/api/auth/logout", true, Lane::Inline, logout),
    (
        "GET",
        "/api/auth/status",
        true,
        Lane::Inline,
        get_auth_status,
    ),
    (
        "GET",
        "/api/auth/sessions",
        true,
        Lane::Inline,
        list_sessions,
    ),
    (
        "DELETE",
        "/api/auth/sessions/([A-Fa-f0-9]+)",
        true,
        Lane::Inline,
        revoke_session,
    ),
    ("POST", "/api/token", true, Lane::Inline, create_api_token),
    ("GET", "/api/tokens", true, Lane::Inline, list_api_tokens),
    (
        "GET",
        "/api/token/routes",
        true,
        Lane::Inline,
        list_token_routes,
    ),
    (
        "DELETE",
        "/api/token/([a-fA-F0-9]+)",
        true,
        Lane::Inline,
        revoke_api_token,
    ),
    ("POST", "/api/password", true, Lane::Inline, save_password),
    ("GET", "/api/configLocale", true, Lane::Inline, get_locale),
    ("POST", "/api/pin", true, Lane::Inline, submit_pin),
    ("POST", "/api/restart", true, Lane::Inline, restart),
    ("GET", "/api/clients/list", true, Lane::Inline, list_clients),
    (
        "POST",
        "/api/clients/unpair",
        true,
        Lane::Inline,
        unpair_client,
    ),
    (
        "POST",
        "/api/clients/unpair-all",
        true,
        Lane::Inline,
        unpair_all_clients,
    ),
    (
        "POST",
        "/api/clients/disconnect",
        true,
        Lane::Inline,
        disconnect_client,
    ),
    ("GET", "/api/logs", true, Lane::Inline, api::get_logs),
    ("GET", "/api/browse", true, Lane::Inline, api::browse),
    (
        "POST",
        "/api/apps/rtx_hdr/live",
        WINDOWS || LINUX,
        Lane::Inline,
        api::update_rtx_hdr_live,
    ),
    ("GET", "/api/config", true, Lane::Inline, api::get_config),
    ("POST", "/api/config", true, Lane::Inline, api::save_config),
    (
        "PATCH",
        "/api/config",
        true,
        Lane::Inline,
        api::patch_config,
    ),
    (
        "GET",
        "/api/metadata",
        true,
        Lane::Metadata,
        api::get_metadata,
    ),
    (
        "GET",
        "/api/service/startup",
        WINDOWS,
        Lane::Inline,
        |info, _| api::forward(info, platform().get_service_startup, "", None),
    ),
    (
        "POST",
        "/api/service/startup",
        WINDOWS,
        Lane::Inline,
        |info, _| api::forward(info, platform().set_service_startup, JSON, None),
    ),
    (
        "POST",
        "/api/reset-display-device-persistence",
        true,
        Lane::Display,
        |info, _| api::forward(info, Some(platform().reset_display_persistence), JSON, None),
    ),
    (
        "POST",
        "/api/display/terminate_virtual",
        WINDOWS || LINUX,
        Lane::Display,
        |info, _| {
            api::forward(
                info,
                platform().terminate_virtual_display,
                JSON,
                Some("no-store"),
            )
        },
    ),
    (
        "POST",
        "/api/display/export_golden",
        WINDOWS,
        Lane::Display,
        |info, _| api::forward(info, platform().export_golden, JSON, None),
    ),
    (
        "GET",
        "/api/display/golden_status",
        WINDOWS,
        Lane::Display,
        api::get_golden_status,
    ),
    (
        "DELETE",
        "/api/display/golden",
        WINDOWS,
        Lane::Inline,
        api::delete_golden,
    ),
    (
        "GET",
        "/api/display-devices",
        true,
        Lane::Display,
        |info, _| api::forward(info, Some(platform().list_display_devices), "", None),
    ),
    (
        "GET",
        "/api/framegen/edid-refresh",
        WINDOWS,
        Lane::Display,
        |info, _| api::forward(info, platform().get_edid_refresh, "", None),
    ),
    (
        "GET",
        "/api/health/vigem",
        WINDOWS,
        Lane::Inline,
        |info, _| api::forward(info, platform().get_vigem_health, "", None),
    ),
    (
        "GET",
        "/api/health/vulkan-hdr-layer",
        WINDOWS,
        Lane::Inline,
        |info, _| api::forward(info, platform().get_vulkan_hdr_layer, "", None),
    ),
    (
        "POST",
        "/api/health/vulkan-hdr-layer/register",
        WINDOWS,
        Lane::Inline,
        |info, _| api::forward(info, platform().register_vulkan_hdr_layer, "", None),
    ),
    (
        "GET",
        "/api/health/crashdump",
        WINDOWS,
        Lane::Inline,
        logs::get_crash_dump,
    ),
    (
        "POST",
        "/api/health/crashdump/dismiss",
        WINDOWS,
        Lane::Inline,
        logs::dismiss_crash_dump,
    ),
    (
        "GET",
        "/api/clients/display-layout",
        true,
        Lane::Display,
        |info, _| {
            api::forward(
                info,
                Some(platform().get_display_layout),
                "",
                Some("no-store"),
            )
        },
    ),
    (
        "PUT",
        "/api/clients/display-layout",
        true,
        Lane::Display,
        |info, _| {
            api::forward(
                info,
                Some(platform().set_display_layout),
                JSON,
                Some("no-store"),
            )
        },
    ),
    (
        "GET",
        "/api/clients/hdr-profiles",
        true,
        Lane::Inline,
        api::list_hdr_profiles,
    ),
    (
        "POST",
        "/api/clients/update",
        true,
        Lane::Inline,
        api::update_client,
    ),
    ("POST", "/api/apps/close", true, Lane::Inline, |info, _| {
        api::forward(info, Some(platform().close_app), JSON, None)
    }),
    (
        "GET",
        "/api/session/status",
        true,
        Lane::Inline,
        |info, _| api::forward(info, Some(platform().get_session_status), "", None),
    ),
    ("GET", "/api/host/stats", true, Lane::Inline, |info, _| {
        api::forward(info, Some(platform().get_host_stats), "", None)
    }),
    ("GET", "/api/host/info", true, Lane::Inline, |info, _| {
        api::forward(info, Some(platform().get_host_info), "", None)
    }),
    (
        "GET",
        "/api/rtsp/sessions",
        true,
        Lane::Inline,
        |info, _| api::forward(info, Some(platform().list_rtsp_sessions), "", None),
    ),
    (
        "GET",
        "/api/history/sessions",
        true,
        Lane::Inline,
        history::list,
    ),
    (
        "GET",
        "/api/history/sessions/active",
        true,
        Lane::Inline,
        |info, _| api::forward(info, Some(platform().list_active_sessions), "", None),
    ),
    (
        "GET",
        "/api/history/sessions/([A-Fa-f0-9-]+)",
        true,
        Lane::Inline,
        history::get,
    ),
    (
        "DELETE",
        "/api/history/sessions/([A-Fa-f0-9-]+)",
        true,
        Lane::Inline,
        history::delete,
    ),
    (
        "POST",
        "/api/covers/upload",
        true,
        Lane::Inline,
        api::upload_cover,
    ),
    (
        "GET",
        "/api/covers/([0-9]+)",
        true,
        Lane::Inline,
        api::get_cover,
    ),
    (
        "GET",
        "/api/vigembus/status",
        true,
        Lane::Inline,
        api::get_vigembus,
    ),
    (
        "POST",
        "/api/vigembus/install",
        true,
        Lane::Inline,
        api::install_vigembus,
    ),
    (
        "GET",
        "/api/frame-limiter/status",
        WINDOWS || LINUX,
        Lane::Inline,
        |info, _| api::forward(info, platform().get_frame_limiter, "", None),
    ),
    ("GET", "/api/steam/status", true, Lane::Inline, |info, _| {
        api::forward(info, Some(platform().steam[0]), "", None)
    }),
    ("GET", "/api/steam/games", true, Lane::Inline, |info, _| {
        api::forward(info, Some(platform().steam[1]), "", None)
    }),
    (
        "POST",
        "/api/steam/force_sync",
        true,
        Lane::Inline,
        |info, _| api::forward(info, Some(platform().steam[2]), JSON, None),
    ),
    (
        "POST",
        "/api/steam/launch",
        true,
        Lane::Inline,
        |info, _| api::forward(info, Some(platform().steam[3]), JSON, None),
    ),
    (
        "GET",
        "/api/lutris/status",
        LINUX,
        Lane::Inline,
        |info, _| api::forward(info, platform().lutris[0], "", None),
    ),
    (
        "GET",
        "/api/lutris/games",
        LINUX,
        Lane::Inline,
        |info, _| api::forward(info, platform().lutris[1], "", None),
    ),
    (
        "POST",
        "/api/lutris/force_sync",
        LINUX,
        Lane::Inline,
        |info, _| api::forward(info, platform().lutris[2], JSON, None),
    ),
    (
        "POST",
        "/api/lutris/launch",
        LINUX,
        Lane::Inline,
        |info, _| api::forward(info, platform().lutris[3], JSON, None),
    ),
    (
        "GET",
        "/api/rtss/status",
        WINDOWS,
        Lane::Inline,
        |info, _| api::forward(info, platform().get_rtss, "", None),
    ),
    (
        "GET",
        "/api/lossless_scaling/status",
        WINDOWS,
        Lane::Inline,
        |info, _| api::forward(info, platform().get_lossless_scaling, "", None),
    ),
    ("GET", "/api/logs/export", true, Lane::Display, logs::export),
    (
        "GET",
        "/api/logs/export_crash/manifest",
        WINDOWS,
        Lane::Display,
        logs::get_crash_bundle_manifest,
    ),
    (
        "GET",
        "/api/logs/export_crash",
        WINDOWS,
        Lane::Display,
        logs::export_crash_bundle,
    ),
];

pub const JSON: &str = "application/json";

const APPS_ROUTES: [(&str, &str); 6] = [
    ("GET", "/api/apps"),
    ("POST", "/api/apps"),
    ("POST", "/api/apps/system/(desktop|monitor|input)/restore"),
    ("GET", "/api/apps/([A-Fa-f0-9-]+)/cover"),
    (
        "DELETE",
        "/api/apps/([A-Fa-f0-9]{8}-[A-Fa-f0-9]{4}-[A-Fa-f0-9]{4}-[A-Fa-f0-9]{4}-[A-Fa-f0-9]{12})",
    ),
    ("DELETE", "/api/apps/([0-9]+)"),
];

#[repr(C)]
pub struct WebFile {
    path: RawStr,
    data: RawStr,
}

/// Takes the query parameters of a GET as a JSON object, else the body, and passes JSON. On
/// failure it passes an error message and returns false.
pub type Query =
    unsafe extern "C" fn(input: RawStr, context: *mut c_void, write: WriteBytes) -> bool;

#[repr(C)]
pub struct Platform {
    /// The built web UI, sorted by path
    files: *const WebFile,
    file_count: usize,
    /// Locks or unlocks the state files
    lock_state: unsafe extern "C" fn(lock: bool),
    /// Whether the web UI may be used from the address
    remote_allowed: unsafe extern "C" fn(address: RawStr) -> bool,
    pin: unsafe extern "C" fn(pin: RawStr, name: RawStr) -> bool,
    restart: unsafe extern "C" fn(),
    /// Writes the paired clients as JSON
    list_clients: unsafe extern "C" fn(context: *mut c_void, write: WriteBytes),
    unpair_client: unsafe extern "C" fn(uuid: RawStr) -> bool,
    unpair_all_clients: unsafe extern "C" fn() -> bool,
    disconnect_client: unsafe extern "C" fn(uuid: RawStr) -> bool,
    pub config_file: RawStr,
    pub appdata: RawStr,
    /// Version, commit, prerelease, branch and release date
    pub build: [RawStr; 5],
    /// Applies the saved settings now if `hot` or nothing streams, else once the streams end.
    /// Returns whether they were applied now.
    pub apply_config: unsafe extern "C" fn(hot: bool) -> bool,
    pub set_vulkan_hdr_layer: Option<unsafe extern "C" fn(enabled: bool)>,
    /// Sets `enabled` or an `allow_*` grant of a paired client, returning whether it was saved
    pub set_client_flag: unsafe extern "C" fn(uuid: RawStr, field: RawStr, value: bool) -> bool,
    /// Takes {uuid, hdr_profile} or {uuid, device: {the update_device_info arguments}}
    pub update_client: Query,
    /// Takes {export}: {current, directory, recent}, flushed for an export
    pub list_logs: Query,
    /// {path, status}: the database the history reads, empty if none
    pub get_history: Query,
    /// Returns session_history::delete_result_e
    pub delete_history_session: unsafe extern "C" fn(uuid: RawStr) -> c_int,
    pub get_metadata: Query,
    pub get_session_status: Query,
    pub get_host_stats: Query,
    pub get_host_info: Query,
    pub list_rtsp_sessions: Query,
    pub list_active_sessions: Query,
    pub close_app: Query,
    pub list_display_devices: Query,
    pub reset_display_persistence: Query,
    pub get_display_layout: Query,
    pub set_display_layout: Query,
    /// Status, games, force sync, launch
    pub steam: [Query; 4],
    pub lutris: [Option<Query>; 4],
    /// Takes {uuid, overrides}
    pub update_rtx_hdr_live: Option<Query>,
    pub terminate_virtual_display: Option<Query>,
    pub get_frame_limiter: Option<Query>,
    /// {user_roaming, user_local}: the active user's app data, {appdata, local_appdata,
    /// common_appdata}: this process's, {temp, system, windows}: its directories, and drives
    pub get_folders: Option<Query>,
    /// {maintenance_available, restore_task_state, streaming}
    pub get_golden_display: Option<Query>,
    pub export_golden: Option<Query>,
    pub get_edid_refresh: Option<Query>,
    pub get_vigem_health: Option<Query>,
    pub get_vulkan_hdr_layer: Option<Query>,
    pub register_vulkan_hdr_layer: Option<Query>,
    pub get_vigembus: Option<Query>,
    pub install_vigembus: Option<Query>,
    pub get_service_startup: Option<Query>,
    pub set_service_startup: Option<Query>,
    pub get_rtss: Option<Query>,
    pub get_lossless_scaling: Option<Query>,
    /// Converts an image file to a 96 DPI PNG
    pub convert_to_png: Option<unsafe extern "C" fn(source: RawStr, destination: RawStr) -> bool>,
}

unsafe impl Send for Platform {}
unsafe impl Sync for Platform {}

static PLATFORM: OnceLock<Platform> = OnceLock::new();
static COMPILED_ROUTES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    ROUTES
        .iter()
        .map(|(_, pattern, ..)| Regex::new(&format!("^{pattern}$")).unwrap())
        .collect()
});
static DISPLAY_LANE: Mutex<()> = Mutex::new(());
static METADATA_LANE: Mutex<()> = Mutex::new(());
static CSRF_TOKENS: LazyLock<Mutex<HashMap<String, (String, Instant)>>> =
    LazyLock::new(Mutex::default);
static RELAY_TOKENS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);

pub fn init(platform: Platform) {
    let _ = PLATFORM.set(platform);
}

pub fn platform() -> &'static Platform {
    PLATFORM.get().expect("rust_webui_init wasn't called")
}

pub struct StateLock(bool);

impl Drop for StateLock {
    fn drop(&mut self) {
        if self.0 {
            unsafe { (platform().lock_state)(false) };
        }
    }
}

/// Holds the C++ server's state file lock, if it's running
pub fn lock_state() -> StateLock {
    let platform = PLATFORM.get();
    if let Some(platform) = platform {
        unsafe { (platform.lock_state)(true) };
    }
    StateLock(platform.is_some())
}

pub struct Reply {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn send(self, request: &mut HttpRequest) {
        let headers: Vec<_> = self
            .headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        request.respond(self.status, &headers, &self.body);
    }
}

/// The web UI's origin, or with another offset from the configured port, another server's
fn get_origin_at(offset: i64) -> String {
    let port = crate::config::get_setting("sunshine", "port")
        .as_i64()
        .unwrap_or_default();
    format!("https://localhost:{}", port + offset)
}

pub fn get_origin() -> String {
    get_origin_at(1)
}

pub fn add_cors_headers(headers: &mut Vec<(&'static str, String)>, origin: &str) {
    headers.push(("Access-Control-Allow-Origin", origin.into()));
    headers.push((
        "Access-Control-Allow-Methods",
        "GET, POST, PUT, DELETE, OPTIONS".into(),
    ));
    headers.push((
        "Access-Control-Allow-Headers",
        "Content-Type, Authorization".into(),
    ));
}

/// Like nlohmann's dump(): compact, with sorted keys
pub fn dump(tree: &Value) -> Vec<u8> {
    let mut tree = tree.clone();
    tree.sort_all_objects();
    serde_json::to_vec(&tree).unwrap()
}

pub fn send_json(tree: &Value, cache_control: Option<&str>, origin: &str) -> Reply {
    send_json_bytes(dump(tree), cache_control, origin)
}

pub fn send_json_bytes(body: Vec<u8>, cache_control: Option<&str>, origin: &str) -> Reply {
    let mut headers = vec![("Content-Type", "application/json; charset=utf-8".into())];
    if let Some(cache_control) = cache_control {
        headers.push(("Cache-Control", cache_control.into()));
    }
    add_cors_headers(&mut headers, origin);
    Reply {
        status: 200,
        headers,
        body,
    }
}

pub fn reply_json(tree: Value) -> Option<Reply> {
    Some(send_json(&tree, None, &get_origin()))
}

pub fn reply_error(status: u16, message: &str) -> Reply {
    let origin = get_origin();
    let mut headers = vec![
        ("Content-Type", "application/json; charset=utf-8".into()),
        ("X-Frame-Options", "DENY".into()),
        ("Content-Security-Policy", "frame-ancestors 'none';".into()),
    ];
    add_cors_headers(&mut headers, &origin);
    Reply {
        status,
        headers,
        body: dump(&json!({ "error": message })),
    }
}

pub fn reply_not_found_with(message: &str) -> Reply {
    Reply {
        status: 404,
        headers: vec![
            ("Content-Type", "application/json".into()),
            ("Access-Control-Allow-Origin", get_origin()),
            ("X-Frame-Options", "DENY".into()),
            ("Content-Security-Policy", "frame-ancestors 'none';".into()),
        ],
        body: dump(&json!({ "status_code": 404, "error": message })),
    }
}

fn reply_not_found() -> Reply {
    reply_not_found_with("Not Found")
}

fn reply_auth_error(status: u16, message: &str) -> Reply {
    Reply {
        status,
        headers: vec![
            ("Access-Control-Allow-Origin", get_origin()),
            ("Content-Type", "application/json".into()),
        ],
        body: dump(&json!({ "status": false, "error": message })),
    }
}

/// The answers of the session endpoints, which repeat some headers
fn reply_session(status: u16, mut data: Value, extra: Vec<(&'static str, String)>) -> Reply {
    let origin = get_origin();
    data["status"] = (status == 200).into();
    let mut headers = vec![
        ("Content-Type", "application/json".into()),
        ("Access-Control-Allow-Origin", origin.clone()),
    ];
    headers.extend(extra);
    headers.push(("Content-Type", "application/json".into()));
    headers.push(("X-Frame-Options", "DENY".into()));
    headers.push(("Content-Security-Policy", "frame-ancestors 'none';".into()));
    add_cors_headers(&mut headers, &origin);
    Reply {
        status,
        headers,
        body: dump(&data),
    }
}

fn reply_session_error(status: u16, message: &str) -> Option<Reply> {
    Some(reply_session(
        status,
        json!({ "error": message }),
        Vec::new(),
    ))
}

fn get_session_cookies(issued: &Issued) -> Vec<(&'static str, String)> {
    let now = SystemTime::now();
    [
        (SESSION_COOKIE, &issued.session_token, issued.session_ttl),
        (REFRESH_COOKIE, &issued.refresh_token, issued.refresh_ttl),
    ]
    .into_iter()
    .map(|(name, token, ttl)| {
        let value = utf8_percent_encode(token, COOKIE_SAFE);
        let expires = httpdate::fmt_http_date(now + Duration::from_secs(ttl));
        let cookie =
            format!("{name}={value}; {COOKIE_ATTRIBUTES}; Max-Age={ttl}; Expires={expires}");
        ("Set-Cookie", cookie)
    })
    .collect()
}

fn get_cleared_cookies() -> Vec<(&'static str, String)> {
    [SESSION_COOKIE, REFRESH_COOKIE]
        .into_iter()
        .map(|name| {
            let cookie = format!(
                "{name}=; {COOKIE_ATTRIBUTES}; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0"
            );
            ("Set-Cookie", cookie)
        })
        .collect()
}

fn get_cookie(cookies: Option<&str>, name: &str) -> String {
    let Some(cookies) = cookies else {
        return String::new();
    };
    let prefix = format!("{name}=");
    let Some(start) = cookies.find(&prefix).map(|start| start + prefix.len()) else {
        return String::new();
    };
    let value = cookies[start..].split(';').next().unwrap_or_default();
    percent_decode_str(value).decode_utf8_lossy().into_owned()
}

/// The token of an "Authorization: <scheme> <token>" header, else of the cookie
fn get_token(info: &RawRequest, scheme: &str, cookie: &str) -> String {
    info.get_header("Authorization")
        .and_then(|value| value.strip_prefix(scheme).map(str::to_owned))
        .filter(|token| !token.is_empty())
        .unwrap_or_else(|| get_cookie(info.get_header("Cookie").as_deref(), cookie))
}

fn get_user_agent(info: &RawRequest) -> String {
    info.get_header("User-Agent").unwrap_or_default()
}

fn is_remote_allowed(address: &str) -> bool {
    unsafe { (platform().remote_allowed)(address.into()) }
}

/// The Authorization header, else "Session <cookie>"
pub fn get_authorization(authorization: Option<String>, cookies: Option<&str>) -> String {
    authorization.unwrap_or_else(|| {
        let token = get_cookie(cookies, SESSION_COOKIE);
        if token.is_empty() {
            token
        } else {
            format!("Session {token}")
        }
    })
}

/// Whether the authorization (a header, or "Session <cookie>") may call the API path
pub fn check(address: &str, authorization: &str, path: &str, method: &str) -> Result<(), Reply> {
    if !is_remote_allowed(address) {
        return Err(reply_auth_error(403, "Forbidden"));
    }
    if !path.starts_with("/api/")
        || matches!(
            path,
            "/api/auth/login" | "/api/auth/logout" | "/api/csrf-token"
        )
    {
        return Ok(());
    }
    if auth::get_username().is_empty() {
        return Err(reply_auth_error(401, "Credentials not configured"));
    }
    if authorization.is_empty() {
        return Err(reply_auth_error(401, "Unauthorized"));
    }
    if authorization.starts_with("Bearer ") {
        return auth::check_bearer(authorization, path, method)
            .then_some(())
            .ok_or_else(|| {
                reply_auth_error(
                    403,
                    "Forbidden: Token does not have permission for this path/method.",
                )
            });
    }
    if let Some(token) = authorization.strip_prefix("Session ") {
        return auth::validate_session(token)
            .then_some(())
            .ok_or_else(|| reply_auth_error(401, "Invalid or expired session token"));
    }
    let Some((scheme, credentials)) = authorization.split_once(' ') else {
        return Err(reply_auth_error(401, "Unauthorized"));
    };
    if !scheme.eq_ignore_ascii_case("Basic") {
        return Err(reply_auth_error(401, "Unauthorized"));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(credentials)
        .unwrap_or_default();
    let decoded = String::from_utf8_lossy(&decoded);
    match decoded.split_once(':') {
        Some((username, password)) if auth::check_credentials(username, password) => Ok(()),
        _ => {
            let mut reply = reply_auth_error(401, "Unauthorized");
            reply
                .headers
                .push(("WWW-Authenticate", "Basic realm=\"Sunshine\"".into()));
            Err(reply)
        }
    }
}

fn get_request_authorization(info: &RawRequest) -> String {
    get_authorization(
        info.get_header("Authorization"),
        info.get_header("Cookie").as_deref(),
    )
}

pub fn authenticate(info: &RawRequest) -> Result<(), Reply> {
    check(
        &info.get_remote_address(),
        &get_request_authorization(info),
        info.path(),
        info.method(),
    )
}

pub fn check_content_type(info: &RawRequest, expected: &str) -> Result<(), Reply> {
    let Some(content_type) = info.get_header("Content-Type") else {
        return Err(reply_error(400, "Content type not provided"));
    };
    let media_type = content_type.split(';').next().unwrap_or_default().trim();
    if !media_type.eq_ignore_ascii_case(expected) {
        return Err(reply_error(400, "Content type mismatch"));
    }
    Ok(())
}

fn get_client_id(info: &RawRequest) -> String {
    info.get_header("Authorization")
        .unwrap_or_else(|| info.get_remote_address())
}

fn check_csrf(info: &RawRequest) -> Result<(), Reply> {
    let origins = crate::config::get_setting("sunshine", "csrf_allowed_origins");
    let is_allowed = |url: &String| {
        origins.as_array().into_iter().flatten().any(|origin| {
            let origin = origin.as_str().unwrap_or_default();
            url.starts_with(origin)
                && matches!(url.as_bytes().get(origin.len()), None | Some(b':' | b'/'))
        })
    };
    let origin = info.get_header("Origin");
    let referer = info.get_header("Referer");
    if origin.as_ref().is_some_and(is_allowed)
        || referer.as_ref().is_some_and(is_allowed)
        || (origin.is_none() && referer.is_none())
    {
        return Ok(());
    }
    let Some(provided) = info.get_header("X-CSRF-Token").or_else(|| {
        info.get_query("csrf_token")
            .map(|token| String::from_utf8_lossy(token).into_owned())
    }) else {
        return Err(reply_error(400, "Missing CSRF token"));
    };
    let mut tokens = CSRF_TOKENS.lock().unwrap();
    let client_id = get_client_id(info);
    match tokens.get(&client_id) {
        None => Err(reply_error(400, "Invalid CSRF token")),
        Some((_, expiration)) if *expiration < Instant::now() => {
            tokens.remove(&client_id);
            Err(reply_error(400, "CSRF token expired"))
        }
        Some((token, _)) if *token != provided => Err(reply_error(400, "Invalid CSRF token")),
        Some(_) => Ok(()),
    }
}

/// Checks the CSRF token if asked, the content type if given, then the credentials
pub fn authorize(info: &RawRequest, csrf: bool, content_type: &str) -> Result<(), Reply> {
    if csrf {
        check_csrf(info)?;
    }
    if !content_type.is_empty() {
        check_content_type(info, content_type)?;
    }
    authenticate(info)
}

pub fn parse_body(info: &RawRequest) -> Result<Value, Reply> {
    serde_json::from_slice(info.body()).map_err(|e| reply_error(400, &e.to_string()))
}

fn get_extension(path: &str) -> Option<&str> {
    let name = path.rsplit('/').next().unwrap_or_default();
    if name == ".." {
        return None;
    }
    name.rfind('.')
        .filter(|dot| *dot > 0)
        .map(|dot| &name[dot + 1..])
}

fn serve_file(relative_path: &str) -> Reply {
    let platform = platform();
    let files = unsafe { std::slice::from_raw_parts(platform.files, platform.file_count) };
    let Ok(index) = files
        .binary_search_by(|file| unsafe { file.path.as_bytes() }.cmp(relative_path.as_bytes()))
    else {
        return reply_not_found();
    };
    let extension = get_extension(relative_path)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let Some((_, mime_type)) = MIME_TYPES.iter().find(|(ext, _)| *ext == extension) else {
        return reply_not_found();
    };
    let immutable = matches!(extension.as_str(), "css" | "js" | "woff2");
    let cache_control = if immutable {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    Reply {
        status: 200,
        headers: vec![
            ("Content-Type", (*mime_type).into()),
            ("Cache-Control", cache_control.into()),
            ("Content-Security-Policy", CONTENT_SECURITY_POLICY.into()),
            ("Referrer-Policy", "no-referrer".into()),
            ("X-Content-Type-Options", "nosniff".into()),
            ("X-Frame-Options", "DENY".into()),
        ],
        body: unsafe { files[index].data.as_bytes() }.to_vec(),
    }
}

/// Files under /assets and /images, else the app for navigation routes
fn serve_web_ui(path: &str) -> Reply {
    if ["/assets/", "/images/"]
        .iter()
        .any(|prefix| path.len() > prefix.len() && path.starts_with(prefix))
    {
        return serve_file(&path[1..]);
    }
    let reserved = ["/api", "/assets", "/covers", "/images"]
        .iter()
        .any(|prefix| {
            path.strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        });
    if reserved || get_extension(path).is_some() {
        return reply_not_found();
    }
    serve_file("index.html")
}

fn is_mutating(method: &str) -> bool {
    matches!(method, "POST" | "PATCH" | "PUT" | "DELETE")
}

pub fn route(info: &RawRequest, request: *mut HttpRequest) -> bool {
    if apps_api::route(info, request) {
        return true;
    }
    let (method, path) = (info.method(), info.path());
    debug!("HTTP {method} {path}");
    let found = ROUTES.iter().zip(COMPILED_ROUTES.iter()).find_map(
        |((route_method, _, available, lane, handler), regex)| {
            let captures = regex
                .captures(path)
                .filter(|_| *available && *route_method == method)?;
            Some((*lane, *handler, captures.get(1).map_or("", |c| c.as_str())))
        },
    );
    let mut request = unsafe { Box::from_raw(request) };
    let reply = match found {
        Some((lane, handler, capture)) => match is_mutating(method).then(|| check_csrf(info)) {
            Some(Err(reply)) => Some(reply),
            _ if lane == Lane::Inline => handler(info, capture),
            _ => match authenticate(info) {
                Err(reply) => Some(reply),
                Ok(()) => {
                    let lane = if lane == Lane::Display {
                        &DISPLAY_LANE
                    } else {
                        &METADATA_LANE
                    };
                    let info = info.copy();
                    let capture = capture.to_owned();
                    thread::spawn(move || {
                        let reply = {
                            let _lane = lane.lock().unwrap_or_else(PoisonError::into_inner);
                            handler(&info, &capture)
                        };
                        if let Some(reply) = reply {
                            reply.send(&mut request);
                        }
                    });
                    return true;
                }
            },
        },
        None if method == "GET" => Some(serve_web_ui(path)),
        None if is_mutating(method) => Some(reply_error(400, "Bad Request")),
        None => None,
    };
    if let Some(reply) = reply {
        reply.send(&mut request);
    }
    true
}

pub struct Service {
    _server: http::Server,
    stop: Option<mpsc::Sender<()>>,
    cleanup: Option<JoinHandle<()>>,
}

impl Drop for Service {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(cleanup) = self.cleanup.take() {
            let _ = cleanup.join();
        }
    }
}

/// Loads the tokens, expires sessions hourly and serves the web UI
pub fn start(address: &str, port: u16, tls: TlsAcceptor) -> std::io::Result<Service> {
    auth::load_tokens();
    unsafe extern "C" fn drop_request(
        _: *mut c_void,
        request: *mut HttpRequest,
        _: *const RawRequest,
    ) {
        drop(unsafe { Box::from_raw(request) });
    }
    unsafe extern "C" fn ignore_close(_: *mut c_void, _: u64) {}
    unsafe extern "C" fn route_request(info: *const RawRequest, request: *mut HttpRequest) -> bool {
        route(unsafe { &*info }, request)
    }
    // Configuration payloads may carry base64 artwork
    let server = http::serve(
        address,
        port,
        Some(tls),
        16 << 20,
        std::ptr::null_mut(),
        Some(route_request),
        drop_request,
        ignore_close,
    )?;
    let (stop, stopped) = mpsc::channel::<()>();
    let cleanup = thread::Builder::new()
        .name("webui-cleanup".into())
        .spawn(move || {
            while let Err(RecvTimeoutError::Timeout) =
                stopped.recv_timeout(Duration::from_secs(3600))
            {
                auth::remove_expired_sessions();
            }
        })
        .ok();
    Ok(Service {
        _server: server,
        stop: Some(stop),
        cleanup,
    })
}

/// A session for a paired client relaying to the web UI, None without credentials
pub fn get_relay_token(client_uuid: &str, client_name: &str) -> Option<String> {
    let username = auth::get_username();
    if username.is_empty() {
        return None;
    }
    let mut tokens = RELAY_TOKENS.lock().unwrap();
    let token = tokens.entry(client_uuid.into()).or_default();
    if token.is_empty() || !auth::validate_session(token) {
        let agent = format!("Sloplight ({client_name})");
        *token = auth::issue_session(&username, &agent, "paired client", false).session_token;
    }
    Some(token.clone())
}

fn get_csrf_token(info: &RawRequest, _: &str) -> Option<Reply> {
    let client_id = get_client_id(info);
    let now = Instant::now();
    let mut tokens = CSRF_TOKENS.lock().unwrap();
    tokens.retain(|_, (_, expiration)| *expiration >= now);
    let (token, _) = tokens
        .entry(client_id)
        .or_insert_with(|| (auth::generate_token(32), now + Duration::from_secs(3600)));
    reply_json(json!({ "csrf_token": token }))
}

fn login(info: &RawRequest, _: &str) -> Option<Reply> {
    let address = info.get_remote_address();
    if !is_remote_allowed(&address) {
        return Some(reply_auth_error(403, "Forbidden"));
    }
    if let Err(retry_after) = auth::admit_login(&address) {
        let mut headers = vec![
            ("Content-Type", "application/json".into()),
            ("Retry-After", retry_after.to_string()),
        ];
        add_cors_headers(&mut headers, &get_origin());
        return Some(Reply {
            status: 429,
            headers,
            body: dump(&json!({ "status": false, "error": "Too many login attempts" })),
        });
    }
    let input: Option<Value> = serde_json::from_slice(info.body()).ok();
    let Some(input) = input else {
        warn!("Login JSON error");
        return Some(reply_error(400, "Invalid JSON format"));
    };
    if input.get("username").is_none() || input.get("password").is_none() {
        return Some(reply_error(400, "Missing username or password"));
    }
    let redirect = match input.get("redirect") {
        None => Some("/"),
        Some(redirect) => redirect.as_str(),
    };
    let (Some(username), Some(password), Some(redirect)) = (
        input["username"].as_str(),
        input["password"].as_str(),
        redirect,
    ) else {
        warn!("Login JSON error");
        return Some(reply_error(400, "Invalid JSON format"));
    };
    let remember_me = input
        .get("remember_me")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !auth::check_credentials(username, password) {
        info!("Configuration API: Login failed for user: {username}");
        return reply_session_error(401, "Invalid credentials");
    }
    let issued = auth::issue_session(username, &get_user_agent(info), &address, remember_me);
    auth::forget_login_attempts(&address);
    let lower = redirect.to_ascii_lowercase();
    let safe = redirect.starts_with('/')
        && !["://", "%2f", "\\", "/.."]
            .iter()
            .any(|pattern| lower.contains(pattern))
        && redirect.as_bytes().get(1) != Some(&b'/');
    let mut extra = get_session_cookies(&issued);
    // The C++ server named the GameStream HTTPS port here
    extra.push(("Access-Control-Allow-Origin", get_origin_at(-5)));
    Some(reply_session(
        200,
        json!({
            "token": issued.session_token,
            "expires_in": issued.session_ttl,
            "refresh_expires_in": issued.refresh_ttl,
            "remember_me": remember_me,
            "redirect": if safe { redirect } else { "/" },
        }),
        extra,
    ))
}

fn refresh(info: &RawRequest, _: &str) -> Option<Reply> {
    let mut token = get_token(info, "Refresh ", REFRESH_COOKIE);
    if token.is_empty() {
        token = serde_json::from_slice::<Value>(info.body())
            .ok()
            .and_then(|body| body.get("refresh_token")?.as_str().map(str::to_owned))
            .unwrap_or_default();
    }
    if token.is_empty() {
        return reply_session_error(401, "Refresh token required");
    }
    let Some(issued) =
        auth::refresh_session(&token, &get_user_agent(info), &info.get_remote_address())
    else {
        return reply_session_error(401, "Invalid or expired refresh token");
    };
    Some(reply_session(
        200,
        json!({
            "token": issued.session_token,
            "expires_in": issued.session_ttl,
            "refresh_expires_in": issued.refresh_ttl,
            "remember_me": issued.remember_me,
        }),
        get_session_cookies(&issued),
    ))
}

fn logout(info: &RawRequest, _: &str) -> Option<Reply> {
    let session = get_token(info, "Session ", SESSION_COOKIE);
    let refresh = get_cookie(info.get_header("Cookie").as_deref(), REFRESH_COOKIE);
    if !session.is_empty() {
        auth::revoke_session(&auth::hash(&session));
    } else if !refresh.is_empty() {
        auth::revoke_refresh_token(&refresh);
    }
    Some(reply_session(
        200,
        json!({ "message": "Logged out successfully" }),
        get_cleared_cookies(),
    ))
}

fn get_auth_status(info: &RawRequest, _: &str) -> Option<Reply> {
    let configured = !auth::get_username().is_empty();
    let authorization = get_request_authorization(info);
    let authenticated = configured
        && authenticate(info).is_ok()
        && check(
            &info.get_remote_address(),
            &authorization,
            "/api/config",
            "GET",
        )
        .is_ok();
    reply_json(json!({
        "credentials_configured": configured,
        "login_required": configured && !authenticated,
        "authenticated": authenticated,
    }))
}

fn get_current_session(info: &RawRequest) -> Option<String> {
    let token = get_token(info, "Session ", SESSION_COOKIE);
    (!token.is_empty())
        .then(|| auth::get_session_hash(&token))
        .flatten()
}

fn list_sessions(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let current = get_current_session(info);
    let sessions: Vec<_> = auth::list_sessions(&auth::get_username())
        .into_iter()
        .map(|(hash, session)| {
            let seconds = |time: SystemTime| {
                time.duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs())
            };
            let mut entry = json!({
                "id": hash,
                "username": session.username,
                "created_at": seconds(session.created_at),
                "expires_at": seconds(session.expires_at),
                "refresh_expires_at": seconds(session.refresh_expires_at),
                "last_seen": seconds(session.last_seen),
                "remember_me": session.remember_me,
                "current": current.as_ref() == Some(&hash),
            });
            for (key, value) in [
                ("user_agent", session.user_agent),
                ("remote_address", session.remote_address),
                ("device_label", session.device_label),
            ] {
                if !value.is_empty() {
                    entry[key] = value.into();
                }
            }
            entry
        })
        .collect();
    Some(reply_session(
        200,
        json!({ "sessions": sessions }),
        Vec::new(),
    ))
}

fn revoke_session(info: &RawRequest, session_hash: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let current =
        get_current_session(info).is_some_and(|hash| hash.eq_ignore_ascii_case(session_hash));
    if !auth::revoke_session(session_hash) {
        return reply_session_error(404, "Session not found");
    }
    let extra = if current {
        get_cleared_cookies()
    } else {
        Vec::new()
    };
    Some(reply_session(
        200,
        json!({ "message": "Session revoked" }),
        extra,
    ))
}

fn create_api_token(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let token = serde_json::from_slice::<Value>(info.body())
        .ok()
        .and_then(|input| auth::create_api_token(input.get("scopes")?, &auth::get_username()));
    match token {
        Some(token) => reply_json(json!({ "token": token })),
        None => reply_json(json!({ "error": "Invalid token request" })),
    }
}

fn list_api_tokens(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    reply_json(auth::list_api_tokens())
}

fn list_token_routes(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let mut catalog: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (method, path) in ROUTES
        .iter()
        .filter(|(_, _, available, ..)| *available)
        .map(|(method, path, ..)| (*method, *path))
        .chain(APPS_ROUTES)
        .filter(|(_, path)| path.starts_with("/api/") && !path.starts_with("/api/auth/"))
    {
        catalog.entry(path).or_default().insert(method);
    }
    const ORDER: [&str; 5] = ["GET", "POST", "PUT", "PATCH", "DELETE"];
    let routes: Vec<_> = catalog
        .into_iter()
        .map(|(path, methods)| {
            let ordered: Vec<_> = ORDER
                .iter()
                .copied()
                .filter(|method| methods.contains(method))
                .chain(methods.iter().copied().filter(|m| !ORDER.contains(m)))
                .collect();
            json!({ "path": path, "methods": ordered })
        })
        .collect();
    reply_json(json!({ "status": true, "routes": routes }))
}

fn revoke_api_token(info: &RawRequest, token_hash: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    if auth::revoke_api_token(token_hash) {
        reply_json(json!({ "status": true }))
    } else {
        reply_json(json!({ "error": "Internal server error" }))
    }
}

fn save_password(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = check_content_type(info, "application/json") {
        return Some(reply);
    }
    if !is_remote_allowed(&info.get_remote_address()) {
        return Some(reply_auth_error(403, "Forbidden"));
    }
    let configured = !auth::get_username().is_empty();
    if configured && let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let result = parse_body(info).and_then(|input| {
        let field = |name| get_str(&input, name).map_err(|e| reply_error(400, &e));
        Ok([
            field("currentUsername")?.to_owned(),
            field("newUsername")?.to_owned(),
            field("currentPassword")?.to_owned(),
            field("newPassword")?.to_owned(),
            field("confirmNewPassword")?.to_owned(),
        ])
    });
    let [username, new_username, password, new_password, confirm] = match result {
        Ok(fields) => fields,
        Err(reply) => return Some(reply),
    };
    let new_username = if new_username.is_empty() {
        &username
    } else {
        &new_username
    };
    let error = if new_username.is_empty() {
        "Invalid Username"
    } else if configured && !auth::check_credentials(&username, &password) {
        "Invalid Current Credentials"
    } else if new_password.is_empty() || new_password != confirm {
        "Password Mismatch"
    } else {
        let _lock = lock_state();
        if !auth::save_credentials(new_username, &new_password) {
            return Some(reply_error(503, "Unable to write credentials file"));
        }
        return reply_json(json!({ "status": true }));
    };
    Some(reply_error(400, error))
}

fn get_locale(_: &RawRequest, _: &str) -> Option<Reply> {
    reply_json(json!({
        "status": true,
        "locale": crate::config::get_setting("sunshine", "locale"),
    }))
}

/// Answers a JSON POST that names a field, with the platform's verdict as its status
fn reply_client_action(
    info: &RawRequest,
    field: &str,
    action: impl FnOnce(&str) -> bool,
) -> Option<Reply> {
    if let Err(reply) =
        check_content_type(info, "application/json").and_then(|()| authenticate(info))
    {
        return Some(reply);
    }
    let value = parse_body(info).and_then(|input| {
        get_str(&input, field)
            .map(str::to_owned)
            .map_err(|e| reply_error(400, &e))
    });
    match value {
        Ok(value) => reply_json(json!({ "status": action(&value) })),
        Err(reply) => {
            warn!("{}: invalid request", info.path());
            Some(reply)
        }
    }
}

fn submit_pin(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) =
        check_content_type(info, "application/json").and_then(|()| authenticate(info))
    {
        return Some(reply);
    }
    let fields = parse_body(info).and_then(|input| {
        let field = |name| {
            get_str(&input, name)
                .map(str::to_owned)
                .map_err(|e| reply_error(400, &e))
        };
        Ok((field("name")?, field("pin")?))
    });
    let (name, pin) = match fields {
        Ok(fields) => fields,
        Err(reply) => return Some(reply),
    };
    match parse_int_prefix(&pin) {
        Some(0..=9999) => {}
        Some(_) => return Some(reply_error(400, "PIN must be between 0000 and 9999")),
        None => return Some(reply_error(400, "Invalid PIN")),
    }
    let status = unsafe { (platform().pin)(pin.as_str().into(), name.as_str().into()) };
    if !status {
        warn!("SavePin: no pending Moonlight pairing request accepted the submitted PIN");
    }
    reply_json(json!({ "status": status }))
}

fn restart(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) =
        check_content_type(info, "application/json").and_then(|()| authenticate(info))
    {
        return Some(reply);
    }
    unsafe { (platform().restart)() };
    None
}

fn list_clients(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let mut clients = Vec::new();
    unsafe { (platform().list_clients)((&raw mut clients).cast(), apps_api::write_bytes) };
    let clients: Value = serde_json::from_slice(&clients).unwrap_or_default();
    Some(send_json(
        &json!({ "named_certs": clients, "status": true, "platform": PLATFORM_NAME }),
        Some("no-store"),
        &get_origin(),
    ))
}

fn unpair_client(info: &RawRequest, _: &str) -> Option<Reply> {
    reply_client_action(info, "uuid", |uuid| unsafe {
        (platform().unpair_client)(uuid.into())
    })
}

fn disconnect_client(info: &RawRequest, _: &str) -> Option<Reply> {
    reply_client_action(info, "uuid", |uuid| unsafe {
        (platform().disconnect_client)(uuid.into())
    })
}

fn unpair_all_clients(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) =
        check_content_type(info, "application/json").and_then(|()| authenticate(info))
    {
        return Some(reply);
    }
    reply_json(json!({ "status": unsafe { (platform().unpair_all_clients)() } }))
}
