use log::info;
use serde_json::{Map, Value, json};

use crate::http::{Callback, HttpRequest, RawHeader};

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
    copy(&mut root, &["currentgame", "currentgameuuid", "state"]);
    let tree = Map::from_iter([("root".to_owned(), Value::Object(root))]);
    send(request, 200, &NO_CACHE, render_xml(&tree).as_bytes());
}

/// Answers /applist from `{hdr, apps: [{title, uuid, id, art_version, has_process?}]}`
pub fn applist(request: &mut HttpRequest, catalogue: &Value) {
    let hdr = catalogue["hdr"].as_bool().unwrap_or(false) as i32;
    let apps: Vec<Value> = catalogue["apps"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|app| {
            let mut element = Map::new();
            element.insert("IsHdrSupported".into(), hdr.into());
            element.insert("AppTitle".into(), app["title"].clone());
            element.insert("UUID".into(), app["uuid"].clone());
            element.insert("ID".into(), app["id"].clone());
            element.insert("ArtVersion".into(), app["art_version"].clone());
            if let Some(has_process) = app["has_process"].as_bool() {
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
