use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use log::{debug, info, trace, warn};
use serde_json::{Map, Value, json};

use crate::apps::{self, App};
#[cfg(not(windows))]
use crate::apps_api::write_bytes;
use crate::clients::{self, Client};
#[cfg(not(windows))]
use crate::http::RawStr;
use crate::http::{Callback, HttpRequest, RawHeader, RawRequest};
use crate::remote_session::{
    self, APP_REPLACEMENTS, Control, Game, Role, Tile, get_configured, identify, identify_in,
};
use crate::rtsp::launches;
use crate::stream::route;
use crate::video::{self, Modes};
#[cfg(windows)]
use crate::win;
use crate::{clipboard, config, frame_limiter, pairing, power, streams, webui};

const NO_CACHE: [(&str, &str); 2] = [
    ("Cache-Control", "no-store, no-cache, must-revalidate"),
    ("Pragma", "no-cache"),
];

/// GameStream XML as boost::property_tree writes it: `<xmlattr>` keys are attributes, arrays repeat an element
pub fn render_xml(tree: &Map<String, Value>) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    for (name, value) in tree {
        write_element(&mut out, name, value);
    }
    out
}

fn get_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn escape(text: &str) -> String {
    if !text.is_empty() && text.bytes().all(|c| c == b' ') {
        return format!("&#32;{}", &text[1..]);
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

fn write_element(out: &mut String, name: &str, value: &Value) {
    let Value::Object(map) = value else {
        if let Value::Array(items) = value {
            items.iter().for_each(|item| write_element(out, name, item));
            return;
        }
        let text = get_text(value);
        if text.is_empty() {
            out.push_str(&format!("<{name}/>"));
        } else {
            out.push_str(&format!("<{name}>{}</{name}>", escape(&text)));
        }
        return;
    };
    out.push('<');
    out.push_str(name);
    if let Some(Value::Object(attributes)) = map.get("<xmlattr>") {
        for (key, value) in attributes {
            out.push_str(&format!(" {key}=\"{}\"", escape(&get_text(value))));
        }
    }
    let mut children = map.iter().filter(|(key, _)| *key != "<xmlattr>").peekable();
    if children.peek().is_none() {
        out.push_str("/>");
        return;
    }
    out.push('>');
    children.for_each(|(key, value)| write_element(out, key, value));
    out.push_str(&format!("</{name}>"));
}

fn send(request: &mut HttpRequest, status: u16, headers: &[(&str, &str)], body: &[u8]) {
    let headers: Vec<_> = headers
        .iter()
        .map(|(name, value)| RawHeader {
            name: (*name).into(),
            value: (*value).into(),
        })
        .collect();
    request.write(
        status,
        &headers,
        true,
        body,
        true,
        Callback::new(std::ptr::null_mut(), None),
    );
}

/// Answers with the XML of a `{"root": ...}` tree; a resume trace logs around the write
pub fn reply(request: &mut HttpRequest, tree: &Map<String, Value>, resume_trace: u64) {
    let body = render_xml(tree);
    if resume_trace != 0 {
        let status = tree["root"]["<xmlattr>"]["status_code"]
            .as_i64()
            .unwrap_or(200);
        info!(
            "NVHTTP Resume trace #{resume_trace} handler response status={status}; response write call starting."
        );
    }
    send(request, 200, &[], body.as_bytes());
    if resume_trace != 0 {
        info!(
            "NVHTTP Resume trace #{resume_trace} response write call returned; this records the server write boundary, not client receipt."
        );
    }
}

mod permission {
    pub const INPUT: u32 = 0x1f << 8;
    pub const CLIPBOARD: u32 = 0b11 << 16;
    pub const APPS_AND_STREAMS: u32 = 0b111 << 24;
    pub const APP_WINDOWS: u32 = 1 << 30;
    pub const ADMIN: u32 = 1 << 31;
}

mod codec {
    pub const H264: u32 = 0x1;
    pub const HEVC: u32 = 0x100;
    pub const HEVC_MAIN10: u32 = 0x200;
    pub const AV1_MAIN8: u32 = 0x10000;
    pub const AV1_MAIN10: u32 = 0x20000;
    pub const H264_HIGH8_444: u32 = 0x40000;
    pub const HEVC_REXT8_444: u32 = 0x80000;
    pub const HEVC_REXT10_444: u32 = 0x100000;
    pub const AV1_HIGH8_444: u32 = 0x200000;
    pub const AV1_HIGH10_444: u32 = 0x400000;
    pub const PYROWAVE: u32 = 0x7800000;
}

fn get_codec_modes(modes: &Modes) -> u32 {
    let yuv444 = |codec: usize, is_ten_bit: usize| modes.has_yuv444[codec][is_ten_bit];
    let (hevc, av1) = (modes.hevc, modes.av1);
    let mut flags = codec::H264;
    if yuv444(0, 0) {
        flags |= codec::H264_HIGH8_444;
    }
    for (enabled, flag, yuv444_flag) in [
        (
            hevc >= 2,
            codec::HEVC,
            yuv444(1, 0).then_some(codec::HEVC_REXT8_444),
        ),
        (
            hevc >= 3,
            codec::HEVC_MAIN10,
            yuv444(1, 1).then_some(codec::HEVC_REXT10_444),
        ),
        (
            av1 >= 2,
            codec::AV1_MAIN8,
            yuv444(2, 0).then_some(codec::AV1_HIGH8_444),
        ),
        (
            av1 >= 3,
            codec::AV1_MAIN10,
            yuv444(2, 1).then_some(codec::AV1_HIGH10_444),
        ),
    ] {
        if enabled {
            flags |= flag | yuv444_flag.unwrap_or(0);
        }
    }
    if modes.pyrowave >= 2 {
        flags |= codec::PYROWAVE;
    }
    flags
}

/// `{id, owner, generation, app?: {id, uuid, title, art_version}}`: the running app and its client
fn parse_game(game: &Value) -> Game {
    let app = &game["app"];
    Game {
        running: game["id"].as_i64().unwrap_or(0) > 0,
        owner: get_text(&game["owner"]),
        generation: game["generation"].as_u64().unwrap_or(0),
        app: Tile {
            id: app["id"].as_i64().unwrap_or(0) as i32,
            uuid: get_text(&app["uuid"]),
            title: get_text(&app["title"]),
            ..Tile::default()
        },
    }
}

/// What the encoders of the current GPU can do, probing them if nothing streams and it isn't known
#[cfg(windows)]
fn get_encoder_modes() -> Modes {
    static LAST_MESSAGE: Mutex<String> = Mutex::new(String::new());
    let hint = (crate::settings::get().video.virtual_display_mode != 0
        && !launches::has_activity(true))
    .then(video::set_preferred_adapter_hint)
    .flatten();
    let mut adapter = String::new();
    let (known, source) = find_encoder_modes(&mut adapter);
    if let Some(lease) = hint {
        video::clear_adapter_hint(lease);
    }
    let modes = known.unwrap_or_default();
    let [h264, hevc, av1] = modes.has_yuv444;
    let message = format!(
        "HTTP encoder capabilities: adapter='{adapter}', probe_complete={}, hdr={}, hevc_mode={}, av1_mode={}, pyrowave_mode={}, yuv444=[{},{},{}], yuv444_10bit=[{},{},{}], source={source}.",
        known.is_some(),
        modes.hevc == 3 || modes.av1 == 3,
        modes.hevc,
        modes.av1,
        modes.pyrowave,
        h264[0],
        hevc[0],
        av1[0],
        h264[1],
        hevc[1],
        av1[1],
    );
    // Discovery and the web UI poll it
    let mut last = LAST_MESSAGE.lock().unwrap_or_else(PoisonError::into_inner);
    if *last == message {
        trace!("{message}");
    } else {
        debug!("{message}");
        *last = message;
    }
    modes
}

#[cfg(windows)]
fn find_encoder_modes(adapter: &mut String) -> (Option<Modes>, &'static str) {
    let mut get = |probes| video::get_advertised_modes(probes, adapter);
    if let Some(modes) = get(false) {
        return (Some(modes), "matching-cache");
    }
    // Session starts publish their pending owner while they hold it, so that none can begin
    // between the check and the end of the probe
    let Some(_lifecycle) = crate::admission::Lifecycle::try_lock() else {
        return (None, "lifecycle-gate");
    };
    if let Some(modes) = get(false) {
        return (Some(modes), "matching-cache-after-gate");
    }
    if crate::session::is_busy() {
        return (None, "active-or-stopping-session");
    }
    (get(true), "idle-probe")
}

#[cfg(not(windows))]
fn get_encoder_modes() -> Modes {
    video::get_advertised_modes(true, &mut String::new()).unwrap_or_default()
}

fn get_virtual_display_info() -> Map<String, Value> {
    // Artemis discovers virtual-display support from /serverinfo before launch.
    // Driver readiness remains a separate runtime state so it can offer recovery
    // when the device is present but unavailable.
    #[cfg(windows)]
    let displays = (true, crate::launch::is_virtual_display_ready(), true);
    #[cfg(target_os = "linux")]
    let displays = {
        // Independent monitor support is separate from compositor HDR capture.
        let capabilities = crate::linux_display::get_capabilities();
        (
            capabilities.independent_outputs,
            capabilities.independent_outputs_ready,
            capabilities.independent_outputs_hdr,
        )
    };
    #[cfg(not(any(windows, target_os = "linux")))]
    let displays = (false, false, false);
    let mut state = Map::new();
    for (name, value) in [
        ("VirtualDisplayCapable", Value::from(displays.0)),
        ("VirtualDisplayDriverReady", displays.1.into()),
        ("VirtualDisplayHDRCapable", displays.2.into()),
    ] {
        state.insert(name.into(), value);
    }
    state
}

fn serverinfo(info: &RawRequest, mut request: Box<HttpRequest>, https: bool) {
    log_request(info);
    let identity = if https { get_identity(info) } else { None };
    let paired = identity.is_some();
    let grant = |get: fn(&Client) -> bool| identity.as_ref().is_some_and(get);
    let modes = get_encoder_modes();
    let local = info.get_local_address();
    let local_address = local
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.to_canonical());
    let port = config::get_setting("sunshine", "port")
        .as_i64()
        .unwrap_or(0);
    let mut permissions = 0;
    if paired {
        permissions = permission::INPUT | permission::APPS_AND_STREAMS;
        for (granted, bits) in [
            (grant(|c| c.allow_clipboard), permission::CLIPBOARD),
            (
                grant(|c| c.allow_windows) && cfg!(windows),
                permission::APP_WINDOWS,
            ),
            (grant(|c| c.allow_admin), permission::ADMIN),
        ] {
            if granted {
                permissions |= bits;
            }
        }
    }
    let mut root = Map::new();
    root.insert("<xmlattr>".into(), json!({"status_code": 200}));
    root.insert(
        "hostname".into(),
        config::get_setting("nvhttp", "sunshine_name"),
    );
    root.insert("appversion".into(), "7.1.431.-1".into());
    root.insert("GfeVersion".into(), "3.23.0.74".into());
    root.insert("ServerSoftware".into(), "Vibeshine".into());
    root.insert(
        "ServerSoftwareVersion".into(),
        webui::get_build_string(0).into(),
    );
    root.insert("SloplightVersion".into(), 1.into());
    root.insert("Permission".into(), permissions.to_string().into());
    root.insert("uniqueid".into(), clients::get_unique_id().into());
    root.insert("HttpsPort".into(), (port - 5).into());
    let metrics = paired && config::get_setting("sunshine", "hardware_metrics") == true;
    root.insert("HardwareMetricsVersion".into(), i32::from(metrics).into());
    if paired {
        root.insert("PowerActionVersion".into(), 1.into());
        let sleep = power::can_sleep();
        root.insert("SleepSupported".into(), i32::from(sleep).into());
        root.insert(
            "SleepAllowed".into(),
            i32::from(grant(|c| c.allow_sleep)).into(),
        );
    }
    root.insert("ExternalPort".into(), port.into());
    root.insert("KeepAppOnCancel".into(), 1.into());
    root.append(&mut frame_limiter::get_server_info());
    root.extend(get_virtual_display_info());
    // Only paired clients over HTTPS get the MAC address, Moonlight ignores this placeholder
    let mut mac = "00:00:00:00:00:00".to_owned();
    #[cfg(windows)]
    if https {
        match local_address.as_ref().ok().and_then(win::get_mac_address) {
            Some(address) => mac = address,
            None => warn!("Unable to find MAC address for {local}"),
        }
    }
    #[cfg(not(windows))]
    if https {
        let mut bytes = Vec::new();
        let address = local_address
            .as_ref()
            .map_or_else(|_| local.to_owned(), |ip| ip.to_string());
        unsafe {
            (platform().get_mac_address)(
                address.as_str().into(),
                (&raw mut bytes).cast(),
                write_bytes,
            )
        };
        mac = String::from_utf8_lossy(&bytes).into_owned();
    }
    root.insert("mac".into(), mac.into());
    // Moonlight keeps LAN IPv6 addresses apart from LocalIP, which must stay IPv4: IPv6 requests
    // get 127.0.0.1, which Moonlight ignores, as from GFE with GS-IPv6-Forwarder
    let local_ip = match local_address {
        Ok(std::net::IpAddr::V6(_)) => "127.0.0.1".to_owned(),
        Ok(ip) => ip.to_string(),
        Err(_) => local.to_owned(),
    };
    root.insert("LocalIP".into(), local_ip.into());
    root.insert(
        "MaxLumaPixelsHEVC".into(),
        if modes.hevc > 1 { "1869449984" } else { "0" }.into(),
    );
    root.insert(
        "ServerCodecModeSupport".into(),
        get_codec_modes(&modes).into(),
    );
    if paired && modes.pyrowave >= 2 {
        let remote = info.get_peer_address();
        let link_bps = local_address
            .ok()
            .zip(remote.parse().ok())
            .and_then(|(local, remote)| route::find(local, remote))
            .map_or(0, |route| route.bps);
        root.insert("PyroWaveHostLinkMbps".into(), (link_bps / 1_000_000).into());
        root.insert("PyroWaveBandwidthProbeBytes".into(), (32u32 << 20).into());
        for name in [
            "PyroWaveWireBudgetVersion",
            "PyroWaveUdpProbeVersion",
            "PyroWaveUdpHandshakeVersion",
            "PyroWaveUdpProbeBurstVersion",
        ] {
            root.insert(name.into(), 1.into());
        }
        root.insert(
            "PyroWaveCriticalFecPercentage".into(),
            config::get_setting("stream", "pyrowave_critical_fec_percentage"),
        );
        root.insert("PyroWaveMinParityShards".into(), 2.into());
    }
    root.insert("PairStatus".into(), (paired as i32).into());
    let client = identity.map(|client| client.uuid).unwrap_or_default();
    let running = crate::process::get_running_game();
    let game = parse_game(&running);
    let owner = remote_session::get_owner_role(&client);
    let mut replacement = false;
    if paired {
        if remote_session::has_owners() {
            remote_session::clear(&APP_REPLACEMENTS, &client);
        } else if config::get_setting("video", "remote_monitor_confirm_app_replacement") == true {
            replacement = remote_session::is_replacement_pending(&client, game.generation);
        }
    }
    // Before a special owner exists, advertise the host as free so selecting
    // Remote Input or Remote Monitor does not trigger Moonlight's generic
    // replace-running-app warning. The launch handler distinguishes attach,
    // resume, and normal-app replacement from the requested catalogue entry.
    // Once a special owner exists, restore owner-aware busy reporting.
    let exposed = remote_session::exposes_active_game(&client, &game, owner, replacement);
    root.insert(
        "currentgame".into(),
        if exposed {
            running["id"].clone()
        } else {
            0.into()
        },
    );
    let uuid = if exposed {
        get_text(&running["app"]["uuid"])
    } else {
        String::new()
    };
    root.insert("currentgameuuid".into(), uuid.into());
    let busy = if exposed {
        "SUNSHINE_SERVER_BUSY"
    } else {
        "SUNSHINE_SERVER_FREE"
    };
    root.insert("state".into(), busy.into());
    let tree = Map::from_iter([("root".to_owned(), Value::Object(root))]);
    send(&mut request, 200, &NO_CACHE, render_xml(&tree).as_bytes());
}

/// The catalogue projected for the client
fn applist(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    let modes = get_encoder_modes();
    let hdr = i32::from(modes.hevc == 3 || modes.av1 == 3);
    let client = get_identity(info)
        .map(|client| client.uuid)
        .unwrap_or_default();
    let running = crate::process::get_running_game();
    let game = parse_game(&running);
    let published = apps::get_published();
    let configured = get_configured(&published);
    let owner = remote_session::get_owner_role(&client);
    let mut catalogue = remote_session::project(&client, &game, owner, &configured);
    // An existing input owner retains its reconnect tile; disconnect and
    // resume controls remain independent of launch tile visibility.
    let input_removed = remote_session::is_removed(Control::Input);
    let monitor_removed = remote_session::is_removed(Control::Monitor);
    catalogue.retain(|tile| match identify(tile.id, &tile.uuid) {
        Control::Input => !input_removed || owner == Role::Input,
        Control::Monitor => !monitor_removed,
        _ => true,
    });
    let apps: Vec<Value> = catalogue
        .iter()
        .map(|tile| {
            let control = identify(tile.id, &tile.uuid);
            let configured = published.iter().find(|app| app.uuid == tile.uuid);
            let art_version = match (tile.synthetic, configured) {
                (true, _) if control == Control::RunningGame && !running["app"].is_null() => {
                    remote_session::remember_tile(&client, tile.id, &game.app);
                    get_text(&running["app"]["art_version"])
                }
                (_, Some(app)) => app.art_version.clone(),
                (true, None) => "remote-session-v6".into(),
                (false, None) => String::new(),
            };
            let mut element = Map::new();
            element.insert("IsHdrSupported".into(), hdr.into());
            element.insert("AppTitle".into(), tile.title.clone().into());
            element.insert("UUID".into(), tile.uuid.clone().into());
            element.insert("ID".into(), tile.id.into());
            element.insert("ArtVersion".into(), art_version.into());
            // Without a process (Desktop) quitting loses nothing, so clients may do it freely
            if let Some(app) = configured.filter(|_| control == Control::None) {
                let has_process = !app.cmd.is_empty()
                    || !app.detached.is_empty()
                    || !app.steam_id.is_empty()
                    || !app.lutris_id.is_empty()
                    || !app.game_paths.is_empty();
                element.insert("HasProcess".into(), (has_process as i32).into());
            }
            Value::Object(element)
        })
        .collect();
    let mut root = Map::new();
    root.insert("<xmlattr>".into(), json!({"status_code": 200}));
    if !apps.is_empty() {
        root.insert("App".into(), apps.into());
    }
    let tree = Map::from_iter([("root".to_owned(), Value::Object(root))]);
    send(&mut request, 200, &NO_CACHE, render_xml(&tree).as_bytes());
}

/// By UUID, then by ID, then by an unambiguous retained ID
pub fn resolve<'a>(apps: &'a [App], id: &str, uuid: &str) -> Option<&'a App> {
    if !uuid.is_empty()
        && let Some(app) = apps.iter().find(|app| app.uuid == uuid)
    {
        return Some(app);
    }
    let id = id.trim_matches(|c: char| c.is_ascii_whitespace());
    if id.is_empty() || id == "0" {
        return None;
    }
    if let Some(app) = apps.iter().find(|app| app.id == id) {
        return Some(app);
    }
    let mut aliased = apps
        .iter()
        .filter(|app| app.id_aliases.iter().any(|alias| alias == id));
    match (aliased.next(), aliased.next()) {
        (Some(app), None) => Some(app),
        _ => None,
    }
}

fn appasset(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    let query =
        |name| String::from_utf8_lossy(info.get_query(name).unwrap_or_default()).into_owned();
    let id_text = info
        .get_query("appid")
        .map_or_else(|| "0".to_owned(), |_| query("appid"));
    let id = read_digits(id_text.as_bytes()) as i32;
    let uuid = query("appuuid");
    let running_app_id = crate::process::poll_app();
    let published = apps::get_published();
    let control = identify_in(id, &uuid, running_app_id, &get_configured(&published));
    let image = match control {
        Control::None => resolve(&published, &id_text, &uuid)
            .or_else(|| resolve(&published, &id.to_string(), ""))
            .map(|app| app.image_path.clone()),
        Control::RunningGame => (running_app_id > 0)
            .then(|| resolve(&published, &running_app_id.to_string(), ""))
            .flatten()
            .map(|app| app.image_path.clone()),
        control => {
            remote_session::get_artwork(control).map(|file| format!("remote-session/{file}"))
        }
    };
    let image = image
        .and_then(|path| apps::read_image(&path))
        .or_else(|| apps::read_image("box.png"))
        .unwrap_or_default();
    send(&mut request, 200, &[("Content-Type", "image/png")], &image);
}

/// Called on the route threads
#[cfg(not(windows))]
#[repr(C)]
pub struct Platform {
    get_mac_address: unsafe extern "C" fn(
        local: RawStr,
        context: *mut std::ffi::c_void,
        write: crate::WriteBytes,
    ),
}

#[cfg(not(windows))]
static PLATFORM: OnceLock<Platform> = OnceLock::new();
static CREDENTIALS: OnceLock<(String, String)> = OnceLock::new();
static DISCOVERY_LANE: Mutex<()> = Mutex::new(());

#[cfg(not(windows))]
pub fn init(platform: Platform) {
    let _ = PLATFORM.set(platform);
}

pub fn set_credentials(cert_pem: String, key_pem: String) {
    let _ = CREDENTIALS.set((cert_pem, key_pem));
}

#[cfg(not(windows))]
fn platform() -> &'static Platform {
    PLATFORM.get().expect("rust_nvhttp_start wasn't called")
}

pub fn get_cert_pem() -> &'static str {
    &CREDENTIALS.get().unwrap().0
}

pub fn get_key_pem() -> &'static str {
    &CREDENTIALS.get().unwrap().1
}

/// The paired client of an admitted connection, unless it was disabled or unpaired since
pub fn get_identity(info: &RawRequest) -> Option<Client> {
    (info.grant != 0)
        .then(|| clients::resolve(info.grant))
        .flatten()
}

pub fn put_status(root: &mut Map<String, Value>, code: u16, message: Option<&str>) {
    let attributes = root.entry("<xmlattr>").or_insert_with(|| json!({}));
    attributes["status_code"] = code.into();
    if let Some(message) = message {
        attributes["status_message"] = message.into();
    }
}

pub fn send_xml(request: &mut HttpRequest, root: Map<String, Value>, close: bool) {
    let tree = Map::from_iter([("root".to_owned(), Value::Object(root))]);
    let body = render_xml(&tree);
    if close {
        send(request, 200, &[], body.as_bytes());
    } else {
        request.respond(200, &[], body.as_bytes());
    }
}

pub fn send_status(request: &mut HttpRequest, status: u16, close: bool) {
    if close {
        send(request, status, &[], b"");
    } else {
        request.respond(status, &[], b"");
    }
}

pub fn send_json(request: &mut HttpRequest, status: u16, body: &Value) {
    let headers = [
        ("Content-Type", "application/json"),
        ("Cache-Control", "no-store"),
    ];
    request.respond(status, &headers, &webui::dump(body));
}

pub fn log_request(info: &RawRequest) {
    trace!("HTTP {} {}", info.method(), info.path());
}

/// `util::from_view`: digits by position, whatever the characters are
pub fn read_digits(text: &[u8]) -> i64 {
    let Some((first, rest)) = text.split_first() else {
        return 0;
    };
    let digit = |c: &u8| i64::from(*c as i8) - i64::from(b'0');
    let (mut value, mut scale) = (0i64, 1i64);
    for c in rest.iter().rev() {
        value = value.wrapping_add(digit(c).wrapping_mul(scale));
        scale = scale.wrapping_mul(10);
    }
    if *first == b'-' {
        value.wrapping_neg()
    } else {
        value.wrapping_add(digit(first).wrapping_mul(scale))
    }
}

type Handler = fn(&RawRequest, Box<HttpRequest>);

enum Lane {
    Inline,
    /// One at a time, like the discovery routes
    Discovery,
    Thread,
    /// On the worker of the stream mutations, answering this element when busy
    Mutation(&'static str),
    /// A launch, or a resume
    Start(bool),
}

fn find_route(method: &str, path: &str, https: bool) -> Option<(Lane, Handler)> {
    use crate::{desk, power, probe};
    let relayed = matches!(method, "GET" | "POST" | "PUT" | "PATCH" | "DELETE");
    Some(match (method, path) {
        ("GET" | "POST", "/pair" | "/pair/") => (Lane::Inline, pairing::pair),
        ("GET" | "POST", "/unpair" | "/unpair/") => (Lane::Inline, pairing::unpair),
        ("GET", "/serverinfo") if https => (Lane::Discovery, |info, request| {
            serverinfo(info, request, true)
        }),
        ("GET", "/serverinfo") => (Lane::Discovery, |info, request| {
            serverinfo(info, request, false)
        }),
        _ if !https => return None,
        ("GET", "/applist") => (Lane::Discovery, applist),
        ("GET", "/appasset") => (Lane::Inline, appasset),
        ("GET", "/launch") => (Lane::Start(false), |_, _| {}),
        ("GET", "/resume") => (Lane::Start(true), |_, _| {}),
        ("GET", "/cancel") => (Lane::Mutation("cancel"), streams::cancel),
        ("GET", "/api/hardware-metrics") => (Lane::Inline, streams::get_hardware_metrics),
        ("GET", "/bitrate") => (Lane::Mutation("bitrate"), set_bitrate),
        ("GET", "/api/abr/capabilities") => (Lane::Inline, get_abr_capabilities),
        ("GET", "/actions/clipboard") => (Lane::Mutation("clipboard"), get_clipboard),
        ("POST", "/actions/clipboard") => (Lane::Mutation("clipboard"), set_clipboard),
        #[cfg(windows)]
        ("GET", "/actions/windows") => (Lane::Discovery, desk::list_windows),
        #[cfg(windows)]
        ("GET", "/actions/window-icon") => (Lane::Discovery, desk::get_window_icon),
        #[cfg(windows)]
        ("GET", "/actions/launchables") => (Lane::Discovery, desk::list_launchables),
        #[cfg(windows)]
        ("GET", "/actions/launchable-icons") => (Lane::Discovery, desk::get_launchable_icons),
        ("POST", "/actions/keyboard-language") => (Lane::Thread, desk::set_keyboard_language),
        #[cfg(windows)]
        ("POST", "/actions/launch") => (Lane::Thread, desk::launch),
        #[cfg(not(windows))]
        (
            "GET",
            "/actions/windows"
            | "/actions/window-icon"
            | "/actions/window-hittest"
            | "/actions/desk-layout"
            | "/actions/launchables"
            | "/actions/launchable-icons",
        )
        | ("POST", "/actions/window" | "/actions/desk" | "/actions/launch") => (Lane::Discovery, desk::refuse),
        // Never behind the launch gate: a slow host window must not hold other requests
        #[cfg(windows)]
        ("GET", "/actions/window-hittest") => (Lane::Thread, desk::hit_test_window),
        #[cfg(windows)]
        ("POST", "/actions/window") => (Lane::Thread, desk::act_on_window),
        #[cfg(windows)]
        ("POST", "/actions/desk") => (Lane::Thread, desk::update_desk),
        #[cfg(windows)]
        ("GET", "/actions/desk-layout") => (Lane::Thread, desk::get_desk_layout),
        ("GET", "/power-actions/v1") => (Lane::Discovery, power::get_capabilities),
        ("POST", "/power-actions/v1/sleep") => (Lane::Mutation("SleepAccepted"), power::sleep),
        ("GET", "/pyrowave-bandwidth-probe") => (Lane::Inline, send_bandwidth_probe),
        ("GET", "/pyrowave-udp-probe") => (Lane::Mutation("pyrowaveprobe"), probe::send_udp_probe),
        _ if relayed && (path == "/admin" || path.starts_with("/admin/")) => {
            (Lane::Thread, relay_admin)
        }
        _ => return None,
    })
}

/// The 503 of a route whose worker is taken
pub fn reply_unavailable(request: &mut HttpRequest, element: &str, message: &str) {
    let mut root = Map::new();
    root.insert(element.into(), 0.into());
    put_status(&mut root, 503, Some(message));
    send_xml(request, root, true);
}

fn run(info: &RawRequest, request: Box<HttpRequest>, lane: Lane, handler: Handler) {
    let operation = match lane {
        Lane::Inline => return handler(info, request),
        Lane::Mutation(operation) => operation,
        Lane::Start(resume) => {
            let operation = if resume { "resume" } else { "launch" };
            return streams::submit(
                operation,
                info.copy(),
                request,
                streams::start_stream(resume),
            );
        }
        Lane::Discovery => {
            let info = info.copy();
            thread::spawn(move || {
                let _lane = DISCOVERY_LANE
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                handler(&info, request);
            });
            return;
        }
        Lane::Thread => {
            let info = info.copy();
            thread::spawn(move || handler(&info, request));
            return;
        }
    };
    let handler: streams::Handler = Box::new(move |info, request, _| handler(info, request));
    streams::submit(operation, info.copy(), request, handler);
}

fn route(info: &RawRequest, request: *mut HttpRequest, https: bool) {
    let request = unsafe { Box::from_raw(request) };
    let Some((lane, handler)) = find_route(info.method(), info.path(), https) else {
        if !matches!(info.method(), "GET" | "POST") {
            return;
        }
        log_request(info);
        let mut request = request;
        let mut root = Map::new();
        put_status(&mut root, 404, None);
        return send_xml(&mut request, root, true);
    };
    run(info, request, lane, handler);
}

pub fn route_http(info: &mut RawRequest, request: *mut HttpRequest) {
    route(info, request, false)
}

/// Admits paired clients only, then answers the routes here
pub fn route_https(info: &mut RawRequest, request: *mut HttpRequest) {
    if info.grant == 0 {
        match clients::authenticate(info.peer_certificate()) {
            Ok(grant) => {
                trace!("Authenticated an enabled paired TLS client.");
                info.grant = grant;
            }
            Err(error) => {
                warn!("SSL Verification error :: {}", error.to_string_lossy());
                let mut root = Map::new();
                root.insert(
                    "<xmlattr>".into(),
                    json!({
                        "status_code": 401,
                        "query": info.path(),
                        "status_message": "The client is not authorized. Certificate verification failed.",
                    }),
                );
                send_xml(unsafe { &mut *request }, root, true);
                drop(unsafe { Box::from_raw(request) });
                return;
            }
        }
    }
    route(info, request, true)
}

fn set_bitrate(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    let mut root = Map::new();
    let answer = |root: &mut Map<String, Value>, bitrate: i32, code, message| {
        root.insert("bitrate".into(), bitrate.into());
        put_status(root, code, message);
    };
    let Some(client) = get_identity(info) else {
        warn!("Bitrate change rejected: could not resolve a paired client identity");
        answer(&mut root, 0, 403, Some("Client not recognized"));
        return send_xml(&mut request, root, true);
    };
    let requested = read_digits(info.get_query("bitrate").unwrap_or(b"0")) as i32;
    if requested <= 0 {
        answer(
            &mut root,
            0,
            400,
            Some("Missing or invalid bitrate parameter"),
        );
        return send_xml(&mut request, root, true);
    }
    // 0 is unlimited, and the encoders' rate control takes bits per second in 32 bits
    let max_bitrate = config::get_setting("video", "max_bitrate")
        .as_i64()
        .unwrap_or(0);
    let mut applied = requested;
    if max_bitrate > 0 && i64::from(applied) > max_bitrate {
        applied = max_bitrate as i32;
    }
    applied = applied.min(500_000);
    if applied != requested {
        info!("Clamped requested bitrate {requested} kbps to {applied} kbps");
    }
    let updated = launches::set_bitrate(&client.uuid, applied);
    if updated <= 0 {
        warn!(
            "Bitrate change requested by [{}] but no matching active session was found",
            client.name
        );
        answer(&mut root, 0, 404, Some("No active session for this client"));
        return send_xml(&mut request, root, true);
    }
    info!(
        "Client [{}] set runtime bitrate to {applied} kbps ({updated} session(s))",
        client.name
    );
    answer(&mut root, applied, 200, None);
    send_xml(&mut request, root, true);
}

/// Adaptive bitrate is up to the client, which applies its decisions through /bitrate
fn get_abr_capabilities(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    let body = br#"{"supported":false,"version":1,"features":["runtime_bitrate"]}"#;
    send(
        &mut request,
        200,
        &[("Content-Type", "application/json")],
        body,
    );
}

/// Whether a client with the clipboard grant and a stream asks for every format
fn check_clipboard(info: &RawRequest, request: &mut HttpRequest, action: &str) -> Option<bool> {
    let Some(client) = get_identity(info) else {
        send_status(request, 401, true);
        return None;
    };
    if !client.allow_clipboard {
        info!(
            "Clipboard {action} denied for client [{}]: enable \"Allow clipboard sync\" for this device in the web UI.",
            client.name
        );
        send_status(request, 401, true);
        return None;
    }
    let formats = match info.get_query("type").unwrap_or(b"text") {
        b"text" => false,
        b"formats" => true,
        _ => {
            send_status(request, 400, true);
            return None;
        }
    };
    if !launches::has_session(&client.uuid) {
        debug!(
            "Client [{}] asked for clipboard {action} without an active stream",
            client.name
        );
        send_status(request, 403, true);
        return None;
    }
    Some(formats)
}

/// Apollo's clipboard sync: the host clipboard as UTF-8 text. type=formats has every format and
/// the host clipboard's sequence number, and since=<it> gets 204 while it's unchanged.
fn get_clipboard(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    let Some(formats) = check_clipboard(info, &mut request, "read") else {
        return;
    };
    if !formats {
        let headers = [
            ("Cache-Control", "no-store"),
            ("Content-Type", "text/plain; charset=utf-8"),
        ];
        return request.respond(200, &headers, clipboard::read_text().as_bytes());
    }
    let sequence = clipboard::get_sequence().to_string();
    let mut headers = vec![
        ("Cache-Control", "no-store"),
        ("X-Clipboard-Sequence", sequence.as_str()),
    ];
    if sequence != "0" && info.get_query("since") == Some(sequence.as_bytes()) {
        return request.respond(204, &headers, b"");
    }
    headers.push(("Content-Type", "application/octet-stream"));
    request.respond(200, &headers, &clipboard::read_formats());
}

fn set_clipboard(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    let Some(formats) = check_clipboard(info, &mut request, "write") else {
        return;
    };
    let write = if formats {
        clipboard::write_formats
    } else {
        clipboard::write_text
    };
    if !write(info.body()) {
        warn!("Setting the host clipboard failed");
        return send_status(&mut request, 500, true);
    }
    if !formats {
        return send_status(&mut request, 200, false);
    }
    let sequence = clipboard::get_sequence().to_string();
    request.respond(200, &[("X-Clipboard-Sequence", &sequence)], b"");
}

/// The web UI for clients with the admin grant: /admin/<path> is the web UI's /<path>, signed
/// in as the web UI user
fn relay_admin(info: &RawRequest, mut request: Box<HttpRequest>) {
    let client = get_identity(info);
    let Some(client) = client.filter(|client| client.allow_admin) else {
        if let Some(client) = get_identity(info) {
            info!(
                "Web UI access denied for client [{}]: enable \"Allow web UI access\" for this device in the web UI.",
                client.name
            );
        }
        return send_status(&mut request, 403, true);
    };
    // Without its dot segments, as libcurl requests it
    let parts: Vec<_> = info.path()["/admin".len()..].split('/').skip(1).collect();
    let mut segments = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        match *part {
            "." | ".." => {
                if *part == ".." {
                    segments.pop();
                }
                if index + 1 == parts.len() {
                    segments.push("");
                }
            }
            part => segments.push(part),
        }
    }
    let mut path = format!("/{}", segments.join("/"));
    if !info.query().is_empty() {
        path.push('?');
        path.push_str(&String::from_utf8_lossy(info.query()));
    }
    let (status, headers, body) = forward_to_web_ui(info, &path, &client);
    let headers: Vec<_> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    request.respond(status, &headers, &body);
}

/// The web UI's answer to the request, 502 if there's none
fn forward_to_web_ui(
    info: &RawRequest,
    path: &str,
    client: &Client,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
        // Loopback to this server, whose certificate is self-signed
        let tls = ureq::tls::TlsConfig::builder()
            .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .disable_verification(true)
            .build();
        ureq::Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            .max_redirects(0)
            .proxy(None)
            .user_agent(ureq::config::AutoHeaderValue::None)
            .timeout_connect(Some(Duration::from_secs(3)))
            .timeout_global(Some(Duration::from_secs(120)))
            .build()
            .new_agent()
    });
    const FORWARDED: [&str; 7] = [
        "accept",
        "accept-language",
        "content-type",
        "if-none-match",
        "if-modified-since",
        "range",
        "x-csrf-token",
    ];
    const DROPPED: [&str; 5] = [
        "connection",
        "content-length",
        "set-cookie",
        "transfer-encoding",
        "keep-alive",
    ];
    let method = info.method();
    let port = config::get_setting("sunshine", "port")
        .as_i64()
        .unwrap_or(0)
        + 1;
    let mut builder = ureq::http::Request::builder()
        .method(method)
        .uri(format!("https://127.0.0.1:{port}{path}"));
    let mut has_content_type = false;
    for (name, value) in info.get_headers() {
        let lower = name.to_ascii_lowercase();
        if FORWARDED
            .iter()
            .any(|forwarded| forwarded.as_bytes() == lower)
        {
            has_content_type |= lower == b"content-type";
            builder = builder.header(name, value);
        }
    }
    if let Some(token) = webui::get_relay_token(&client.uuid, &client.name) {
        builder = builder.header("Authorization", format!("Session {token}"));
    }
    let body = info.body();
    let with_body = !body.is_empty() || matches!(method, "POST" | "PUT" | "PATCH");
    // As libcurl does for a body without a type
    if with_body && !has_content_type {
        builder = builder.header("Content-Type", "application/x-www-form-urlencoded");
    }
    let response = builder
        .body(body.to_vec())
        .map_err(ureq::Error::from)
        .and_then(|request| AGENT.run(request))
        .and_then(|mut response| {
            let body = response
                .body_mut()
                .with_config()
                .limit(u64::MAX)
                .read_to_vec()?;
            Ok((response, body))
        });
    match response {
        Ok((response, body)) => {
            let headers = response
                .headers()
                .iter()
                .filter(|(name, _)| !DROPPED.contains(&name.as_str()))
                .map(|(name, value)| {
                    let value = String::from_utf8_lossy(value.as_bytes());
                    (name.to_string(), value.trim().to_owned())
                })
                .collect();
            (response.status().as_u16(), headers, body)
        }
        Err(e) => {
            warn!("Web UI relay: {method} {path} failed: {e}");
            (502, Vec::new(), Vec::new())
        }
    }
}

/// A fixed-size download over the pinned, mutually authenticated connection: the client times it
fn send_bandwidth_probe(info: &RawRequest, mut request: Box<HttpRequest>) {
    static QUOTAS: LazyLock<Mutex<HashMap<String, (Instant, u32)>>> = LazyLock::new(Mutex::default);
    let Some(client) = get_identity(info) else {
        return send(&mut request, 403, &[], b"Paired client required");
    };
    {
        let mut quotas = QUOTAS.lock().unwrap_or_else(PoisonError::into_inner);
        let quota = quotas.entry(client.uuid).or_insert((Instant::now(), 0));
        if quota.0.elapsed() >= Duration::from_secs(60) {
            *quota = (Instant::now(), 0);
        }
        if quota.1 >= 8 {
            return send(&mut request, 429, &[], b"Probe rate limit reached");
        }
        quota.1 += 1;
    }
    fn send_chunk(request: Arc<Mutex<Box<HttpRequest>>>, remaining: usize) {
        let length = remaining.min(1 << 20);
        let remaining = remaining - length;
        let next = request.clone();
        let sent = Callback::from_fn(move |sent| {
            if sent && remaining > 0 {
                send_chunk(next, remaining);
            }
        });
        let headers = [
            ("Content-Type", "application/octet-stream"),
            ("Cache-Control", "no-store"),
            ("Content-Length", "33554432"),
        ]
        .map(|(name, value)| RawHeader {
            name: name.into(),
            value: value.into(),
        });
        let mut request = request.lock().unwrap_or_else(PoisonError::into_inner);
        request.write(
            200,
            &headers,
            true,
            &vec![0x5a; length],
            remaining == 0,
            sent,
        );
    }
    send_chunk(Arc::new(Mutex::new(request)), 32 << 20);
}
