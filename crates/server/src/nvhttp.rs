use log::info;
use serde_json::{Map, Value, json};

use crate::apps::{self, App};
use crate::apps_api::write_bytes;
use crate::http::{Callback, HttpRequest, RawHeader};
use crate::remote_session::{
    self, APP_REPLACEMENTS, Control, Game, Role, Tile, get_configured, identify, identify_in,
};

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

fn get_codec_modes(state: &Value) -> u32 {
    let mode = |name: &str| state[name].as_i64().unwrap_or(0);
    let yuv444 = |index: usize| state["yuv444"][index].as_bool().unwrap_or(false);
    let (hevc, av1) = (mode("hevc_mode"), mode("av1_mode"));
    let mut flags = codec::H264;
    if yuv444(0) {
        flags |= codec::H264_HIGH8_444;
    }
    for (enabled, flag, yuv444_flag) in [
        (
            hevc >= 2,
            codec::HEVC,
            yuv444(1).then_some(codec::HEVC_REXT8_444),
        ),
        (
            hevc >= 3,
            codec::HEVC_MAIN10,
            yuv444(1).then_some(codec::HEVC_REXT10_444),
        ),
        (
            av1 >= 2,
            codec::AV1_MAIN8,
            yuv444(2).then_some(codec::AV1_HIGH8_444),
        ),
        (
            av1 >= 3,
            codec::AV1_MAIN10,
            yuv444(2).then_some(codec::AV1_HIGH10_444),
        ),
    ] {
        if enabled {
            flags |= flag | yuv444_flag.unwrap_or(0);
        }
    }
    if mode("pyrowave_mode") >= 2 {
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

/// Answers /serverinfo from the host state the C++ side gathered
pub fn serverinfo(request: &mut HttpRequest, state: &Value) {
    let flag = |name: &str| state[name].as_bool().unwrap_or(false);
    let (https, paired) = (flag("https"), flag("paired"));
    let mut permissions = 0;
    if paired {
        permissions = permission::INPUT | permission::APPS_AND_STREAMS;
        for (name, bits) in [
            ("allow_clipboard", permission::CLIPBOARD),
            ("allow_windows", permission::APP_WINDOWS),
            ("allow_admin", permission::ADMIN),
        ] {
            if flag(name) {
                permissions |= bits;
            }
        }
    }
    let mut root = Map::new();
    let copy = |root: &mut Map<String, Value>, names: &[&str]| {
        for name in names {
            root.insert((*name).into(), state[*name].clone());
        }
    };
    root.insert("<xmlattr>".into(), json!({"status_code": 200}));
    copy(&mut root, &["hostname"]);
    root.insert("appversion".into(), "7.1.431.-1".into());
    root.insert("GfeVersion".into(), "3.23.0.74".into());
    copy(
        &mut root,
        &[
            "ServerSoftware",
            "ServerSoftwareVersion",
            "SloplightVersion",
        ],
    );
    root.insert("Permission".into(), permissions.to_string().into());
    copy(
        &mut root,
        &["uniqueid", "HttpsPort", "HardwareMetricsVersion"],
    );
    if https && paired {
        root.insert("PowerActionVersion".into(), 1.into());
        copy(&mut root, &["SleepSupported", "SleepAllowed"]);
    }
    copy(&mut root, &["ExternalPort"]);
    root.insert("KeepAppOnCancel".into(), 1.into());
    copy(
        &mut root,
        &[
            "FrameLimiterSupported",
            "FrameLimiterEnabled",
            "VirtualDisplayFrameLimiterEnabled",
            "FrameLimiterFpsLimitMilliHz",
            "VirtualDisplayCapable",
            "VirtualDisplayDriverReady",
            "VirtualDisplayHDRCapable",
        ],
    );
    let mac = if https {
        get_text(&state["mac"])
    } else {
        "00:00:00:00:00:00".into()
    };
    root.insert("mac".into(), mac.into());
    copy(&mut root, &["LocalIP"]);
    let hevc = state["hevc_mode"].as_i64().unwrap_or(0) > 1;
    root.insert(
        "MaxLumaPixelsHEVC".into(),
        if hevc { "1869449984" } else { "0" }.into(),
    );
    root.insert(
        "ServerCodecModeSupport".into(),
        get_codec_modes(state).into(),
    );
    if paired && state["pyrowave_mode"].as_i64().unwrap_or(0) >= 2 {
        let link_mbps = state["link_bps"].as_u64().unwrap_or(0) / 1_000_000;
        root.insert("PyroWaveHostLinkMbps".into(), link_mbps.into());
        root.insert("PyroWaveBandwidthProbeBytes".into(), (32u32 << 20).into());
        for name in [
            "PyroWaveWireBudgetVersion",
            "PyroWaveUdpProbeVersion",
            "PyroWaveUdpHandshakeVersion",
            "PyroWaveUdpProbeBurstVersion",
        ] {
            root.insert(name.into(), 1.into());
        }
        copy(&mut root, &["PyroWaveCriticalFecPercentage"]);
        root.insert("PyroWaveMinParityShards".into(), 2.into());
    }
    root.insert("PairStatus".into(), (paired as i32).into());
    let client = get_text(&state["client"]);
    let game = parse_game(&state["game"]);
    let owner = remote_session::get_owner_role(&client);
    let mut replacement = false;
    if paired {
        if remote_session::has_owners() {
            remote_session::clear(&APP_REPLACEMENTS, &client);
        } else if flag("confirm_app_replacement") {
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
            state["game"]["id"].clone()
        } else {
            0.into()
        },
    );
    let uuid = if exposed {
        get_text(&state["game"]["app"]["uuid"])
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
    send(request, 200, &NO_CACHE, render_xml(&tree).as_bytes());
}

/// Answers /applist with the catalogue projected for the client from `{hdr, client, game}`
pub fn applist(request: &mut HttpRequest, state: &Value) {
    let hdr = state["hdr"].as_bool().unwrap_or(false) as i32;
    let client = get_text(&state["client"]);
    let game = parse_game(&state["game"]);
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
                (true, _) if control == Control::RunningGame && !state["game"]["app"].is_null() => {
                    remote_session::remember_tile(&client, tile.id, &game.app);
                    get_text(&state["game"]["app"]["art_version"])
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
    send(request, 200, &NO_CACHE, render_xml(&tree).as_bytes());
}

/// proc::catalog::resolve_app: by UUID, then by ID, then by an unambiguous retained ID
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

/// Answers /appasset; `id` is the numeric reading of `id_text`
pub fn appasset(
    request: &mut HttpRequest,
    id_text: &str,
    id: i32,
    uuid: &str,
    running_app_id: i32,
) {
    let published = apps::get_published();
    let control = identify_in(id, uuid, running_app_id, &get_configured(&published));
    let image = match control {
        Control::None => resolve(&published, id_text, uuid)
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
    let read = |path: &str| {
        let mut image = Vec::new();
        let read_image = apps::platform().read_image;
        unsafe { read_image(path.into(), (&raw mut image).cast(), write_bytes) }.then_some(image)
    };
    let image = image
        .and_then(|path| read(&path))
        .or_else(|| read("box.png"))
        .unwrap_or_default();
    send(request, 200, &[("Content-Type", "image/png")], &image);
}
