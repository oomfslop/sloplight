//! The web UI's app endpoints. apps.json is kept in nlohmann's format: sorted keys, 4 spaces.

use std::ffi::c_void;
use std::{fs, slice};

use log::warn;
use serde::Serialize;
use serde_json::ser::PrettyFormatter;
use serde_json::{Map, Value, json};

use crate::apps::{
    self, App, INPUT_UUID, MONITOR_UUID, get_monitor_profile_error, is_monitor_profile, parse_file,
    parse_int_prefix, platform, write_string,
};
use crate::http::{HttpRequest, RawRequest};
use crate::state;

/// Key, UUID, name and image of the Remote Input and Remote Monitor apps
const REMOTE_APPS: [(&str, &str, &str, &str); 2] = [
    (
        "input",
        INPUT_UUID,
        "Remote Input",
        "remote-session/remote-input.png",
    ),
    (
        "monitor",
        MONITOR_UUID,
        "Remote Monitor",
        "remote-session/remote-monitor.png",
    ),
];

const COVER_UNAVAILABLE: &str =
    "Configured cover unavailable. Moonlight may use its default image.";
const COVER_CHANGED: &str = "Cover changed. Refresh the application list and try again.";

enum Endpoint<'a> {
    List,
    Save,
    Delete(&'a str),
    Restore(&'a str),
    Cover(&'a str),
}

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

struct FileLock;

impl FileLock {
    fn acquire() -> Self {
        unsafe { (platform().lock_file)(true) };
        FileLock
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        unsafe { (platform().lock_file)(false) };
    }
}

fn is_uuid(token: &str) -> bool {
    token.len() == 36
        && token.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

fn match_route<'a>(method: &str, path: &'a str) -> Option<Endpoint<'a>> {
    let rest = path.strip_prefix("/api/apps")?;
    match (method, rest) {
        ("GET", "") => Some(Endpoint::List),
        ("POST", "") => Some(Endpoint::Save),
        ("POST", _) => rest
            .strip_prefix("/system/")?
            .strip_suffix("/restore")
            .filter(|key| matches!(*key, "desktop" | "monitor" | "input"))
            .map(Endpoint::Restore),
        ("GET", _) => rest
            .strip_prefix('/')?
            .strip_suffix("/cover")
            .filter(|uuid| {
                !uuid.is_empty() && uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
            })
            .map(Endpoint::Cover),
        ("DELETE", _) => rest
            .strip_prefix('/')
            .filter(|token| {
                is_uuid(token) || (!token.is_empty() && token.chars().all(|c| c.is_ascii_digit()))
            })
            .map(Endpoint::Delete),
        _ => None,
    }
}

pub fn route(info: &RawRequest, request: *mut HttpRequest) -> bool {
    let Some(endpoint) = match_route(info.method(), info.path()) else {
        return false;
    };
    let content_type = if matches!(endpoint, Endpoint::Save) {
        "application/json"
    } else {
        ""
    };
    let csrf = info.method() != "GET";
    let authorized = unsafe { (platform().authorize)(info, request, csrf, content_type.into()) };
    let mut request = unsafe { Box::from_raw(request) };
    if !authorized {
        return true;
    }
    let origin = format!("https://localhost:{}", info.local_port());
    let result = match endpoint {
        Endpoint::List => get_apps(&origin),
        Endpoint::Save => save_app(info.body(), &origin),
        Endpoint::Delete(token) => delete_app(token, &origin),
        Endpoint::Restore(key) => restore_app(key, &origin),
        Endpoint::Cover(uuid) => {
            let expected = info.get_query("v").unwrap_or_default();
            Ok(get_cover(uuid, &String::from_utf8_lossy(expected), &origin))
        }
    };
    let reply = result.unwrap_or_else(|e| {
        warn!("{} {}: {e}", info.method(), info.path());
        let mut headers = vec![
            ("Content-Type", "application/json; charset=utf-8".into()),
            ("X-Frame-Options", "DENY".into()),
            ("Content-Security-Policy", "frame-ancestors 'none';".into()),
        ];
        add_cors_headers(&mut headers, &origin);
        Reply {
            status: 400,
            headers,
            body: dump(&json!({ "error": e })),
        }
    });
    let headers: Vec<_> = reply
        .headers
        .iter()
        .map(|(k, v)| (*k, v.as_str()))
        .collect();
    request.respond(reply.status, &headers, &reply.body);
    true
}

fn add_cors_headers(headers: &mut Vec<(&'static str, String)>, origin: &str) {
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

fn send_json(tree: &Value, cache_control: Option<&str>, origin: &str) -> Reply {
    let mut headers = vec![("Content-Type", "application/json; charset=utf-8".into())];
    if let Some(cache_control) = cache_control {
        headers.push(("Cache-Control", cache_control.into()));
    }
    add_cors_headers(&mut headers, origin);
    Reply {
        status: 200,
        headers,
        body: dump(tree),
    }
}

fn dump(tree: &Value) -> Vec<u8> {
    let mut tree = tree.clone();
    tree.sort_all_objects();
    serde_json::to_vec(&tree).unwrap()
}

fn get_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Like nlohmann's operator[], which makes null an object
fn get_object(value: &mut Value) -> Result<&mut Map<String, Value>, String> {
    if value.is_null() {
        *value = Value::Object(Map::new());
    }
    let name = get_type_name(value);
    value.as_object_mut().ok_or_else(|| {
        format!("[json.exception.type_error.305] cannot use operator[] with a string argument with {name}")
    })
}

/// Like nlohmann's value() with an empty default
fn get_str<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    let Some(object) = value.as_object() else {
        return Err(format!(
            "[json.exception.type_error.306] cannot use value() with {}",
            get_type_name(value)
        ));
    };
    match object.get(key) {
        None => Ok(""),
        Some(Value::String(text)) => Ok(text),
        Some(other) => Err(format!(
            "[json.exception.type_error.302] type must be string, but is {}",
            get_type_name(other)
        )),
    }
}

fn get_apps_mut(tree: &mut Value) -> Result<&mut Vec<Value>, String> {
    let apps = get_object(tree)?.entry("apps").or_insert(Value::Null);
    if apps.is_null() {
        *apps = json!([]);
    }
    let name = get_type_name(apps);
    apps.as_array_mut().ok_or_else(|| {
        format!("[json.exception.type_error.308] cannot use push_back() with {name}")
    })
}

fn has_blank_uuid(app: &Value) -> bool {
    match app.get("uuid") {
        None | Some(Value::Null) => true,
        Some(Value::String(uuid)) => uuid.is_empty(),
        _ => false,
    }
}

fn generate_uuid() -> String {
    let mut bytes: [u8; 16] = rand::random();
    bytes[7] &= 0b0010_1111;
    bytes[9] &= 0b1001_1111;
    format!("{:X}", uuid::Uuid::from_bytes(bytes).hyphenated())
}

fn find_app(apps: Option<&Value>, uuid: &str, include_profiles: bool) -> Option<usize> {
    if uuid.is_empty() {
        return None;
    }
    apps?.as_array()?.iter().position(|app| {
        app.is_object()
            && (include_profiles || !is_monitor_profile(app))
            && app.get("uuid").and_then(Value::as_str) == Some(uuid)
    })
}

fn get_remote_control(
    uuid: &str,
) -> Option<(&'static str, &'static str, &'static str, &'static str)> {
    REMOTE_APPS.into_iter().find(|app| app.1 == uuid)
}

fn read_apps(path: &str) -> Result<(String, Value), String> {
    let content = fs::read_to_string(path).unwrap_or_default();
    let tree = parse_file(&content)?;
    Ok((content, tree))
}

fn write_apps(path: &str, tree: &Value) {
    let mut tree = tree.clone();
    tree.sort_all_objects();
    let mut content = Vec::new();
    let mut serializer =
        serde_json::Serializer::with_formatter(&mut content, PrettyFormatter::with_indent(b"    "));
    tree.serialize(&mut serializer).unwrap();
    if let Err(e) = state::write_file(path, &content) {
        warn!("Couldn't write {path}: {e}");
    }
    unsafe { (platform().refresh)() };
}

fn get_configured_error(app: &Value, tree: &Value) -> Result<Option<&'static str>, String> {
    if !is_monitor_profile(app) {
        return Ok(None);
    }
    Ok(get_monitor_profile_error(app, &apps::get_uuids(tree)?))
}

/// A change may keep a Remote Monitor profile that was already invalid, but not invalidate one
fn get_changes_error(before: &Value, after: &Value) -> Result<Option<&'static str>, String> {
    let Some(apps) = after.get("apps").and_then(Value::as_array) else {
        return Ok(None);
    };
    if !apps.iter().any(is_monitor_profile) {
        return Ok(None);
    }
    let before_uuids = apps::get_uuids(before)?;
    let after_uuids = apps::get_uuids(after)?;
    for app in apps {
        let Some(error) = get_monitor_profile_error(app, &after_uuids) else {
            continue;
        };
        let unchanged = before
            .get("apps")
            .and_then(Value::as_array)
            .is_some_and(|old| {
                old.iter().any(|old| {
                    old == app && get_monitor_profile_error(old, &before_uuids) == Some(error)
                })
            });
        if !unchanged {
            return Ok(Some(error));
        }
    }
    Ok(None)
}

fn sort_by_name(tree: &mut Value) {
    if let Some(apps) = tree.get_mut("apps").and_then(Value::as_array_mut) {
        apps.sort_by(|a, b| {
            let name = |app: &Value| app.get("name").and_then(Value::as_str).map(str::to_owned);
            name(a).cmp(&name(b))
        });
    }
}

/// Sorts the apps by name, then writes and reloads them
pub fn save(tree: &mut Value) -> Result<(), String> {
    let _lock = FileLock::acquire();
    let path = apps::get_path();
    if tree
        .get("apps")
        .and_then(Value::as_array)
        .is_some_and(|apps| apps.iter().any(is_monitor_profile))
    {
        let mut published = tree.clone();
        sort_by_name(&mut published);
        let (_, previous) = read_apps(&path)?;
        if let Some(error) = get_changes_error(&previous, &published)? {
            warn!("refresh_client_apps_cache: {error}");
            return Err(error.into());
        }
    }
    sort_by_name(tree);
    write_apps(&path, tree);
    Ok(())
}

fn get_image_version(app: &App) -> String {
    let mut version = String::new();
    unsafe {
        (platform().version_image)(
            app.image_path.as_str().into(),
            app.art_version.as_str().into(),
            (&raw mut version).cast(),
            write_string,
        )
    };
    version
}

fn add_remote_apps(tree: &mut Value) -> Result<bool, String> {
    let root = get_object(tree)?;
    if !root.get("apps").is_some_and(Value::is_array) {
        root.insert("apps".into(), json!([]));
    }
    let removed = tree
        .get("removed-system-apps")
        .and_then(Value::as_object)
        .cloned();
    let mut changed = false;
    for (key, uuid, name, image) in REMOTE_APPS {
        if removed
            .as_ref()
            .is_some_and(|removed| removed.contains_key(key))
        {
            continue;
        }
        let index = find_app(tree.get("apps"), uuid, false);
        let apps = get_apps_mut(tree)?;
        let Some(index) = index else {
            apps.push(json!({ "name": name, "uuid": uuid, "image-path": image }));
            changed = true;
            continue;
        };
        let renamed = get_str(&apps[index], "name")? != name;
        let app = apps[index].as_object_mut().unwrap();
        if renamed {
            app.insert("name".into(), name.into());
            changed = true;
        }
        if !app
            .get("image-path")
            .and_then(Value::as_str)
            .is_some_and(|path| !path.is_empty())
        {
            app.insert("image-path".into(), image.into());
            changed = true;
        }
    }
    Ok(changed)
}

/// Converts the strings legacy versions used for flags and integers
fn normalize_app(app: &mut Map<String, Value>) -> Result<bool, String> {
    let mut changed = false;
    for key in [
        "exclude-global-prep-cmd",
        "elevated",
        "auto-detach",
        "wait-all",
        "prefer-10bit-sdr",
        "gen1-framegen-fix",
        "gen2-framegen-fix",
        "dlss-framegen-capture-fix",
        "lossless-scaling-enabled",
        "lossless-scaling-framegen",
        "lossless-scaling-legacy-auto-detect",
    ] {
        if let Some(Value::String(text)) = app.get(key) {
            let flag = text == "true";
            app.insert(key.into(), flag.into());
            changed = true;
        }
    }
    for key in [
        "exit-timeout",
        "lossless-scaling-target-fps",
        "lossless-scaling-rtss-limit",
        "lossless-scaling-launch-delay",
    ] {
        if let Some(Value::String(text)) = app.get(key) {
            let value = parse_int_prefix(text).ok_or("stoi")?;
            app.insert(key.into(), value.into());
            changed = true;
        }
    }
    for key in ["lossless-scaling-recommended", "lossless-scaling-custom"] {
        let Some(Value::Object(overrides)) = app.get_mut(key) else {
            continue;
        };
        for key in ["flow-scale", "resolution-scale", "sharpening"] {
            if let Some(Value::String(text)) = overrides.get(key)
                && let Some(value) = parse_int_prefix(text)
            {
                overrides.insert(key.into(), value.into());
                changed = true;
            }
        }
        for key in ["performance-mode", "anime4k-vrs"] {
            let flag = match overrides.get(key) {
                Some(Value::String(text)) if text == "true" || text == "1" => true,
                Some(Value::String(text)) if text == "false" || text == "0" => false,
                _ => continue,
            };
            overrides.insert(key.into(), flag.into());
            changed = true;
        }
        if let Some(Value::String(text)) = overrides.get_mut("scaling-type") {
            text.make_ascii_lowercase();
            changed = true;
        }
        if let Some(Value::String(text)) = overrides.get_mut("anime4k-size") {
            text.make_ascii_uppercase();
            changed = true;
        }
    }
    let commands = match app.get_mut("prep-cmd") {
        Some(Value::Array(commands)) => commands.iter_mut().collect(),
        Some(Value::Object(commands)) => commands.values_mut().collect(),
        _ => Vec::new(),
    };
    for command in commands {
        if let Some(Value::String(text)) = command.get("elevated") {
            let flag = text == "true";
            command["elevated"] = flag.into();
            changed = true;
        }
    }
    Ok(changed)
}

fn get_apps(origin: &str) -> Result<Reply, String> {
    let _lock = FileLock::acquire();
    let path = apps::get_path();
    let (_, mut tree) = read_apps(&path)?;
    let original = tree.clone();
    let mut changed = add_remote_apps(&mut tree)?;
    let profile_error = |app: &Value| -> Result<bool, String> {
        Ok(is_monitor_profile(app) && get_configured_error(app, &original)?.is_some())
    };
    for app in get_apps_mut(&mut tree)?.iter_mut() {
        // Invalid profiles stay as written so the user can repair them
        if profile_error(app)? {
            continue;
        }
        if let Some(app) = app.as_object_mut() {
            changed |= normalize_app(app)?;
        }
        if !is_monitor_profile(app) && (!app.is_object() || has_blank_uuid(app)) {
            get_object(app)?.insert("uuid".into(), generate_uuid().into());
            changed = true;
        }
    }

    if changed {
        if let Some(error) = get_changes_error(&original, &tree)? {
            return Err(error.into());
        }
        write_apps(&path, &tree);
    }

    let published = apps::get_published();
    for (index, app) in get_apps_mut(&mut tree)?.iter_mut().enumerate() {
        let erroneous = profile_error(app)?;
        let profile = is_monitor_profile(app);
        let uuid = app
            .get("uuid")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let app = app.as_object_mut().unwrap();
        app.insert("index".into(), index.into());
        app.remove("id");
        if erroneous {
            continue;
        }
        if let Some(runtime) = published.iter().find(|runtime| {
            runtime.configured_index == index
                && (!profile || (runtime.remote_monitor_profile && runtime.uuid == uuid))
        }) {
            app.insert("id".into(), runtime.id.clone().into());
        }
    }
    for app in get_apps_mut(&mut tree)? {
        let Some(app) = app.as_object_mut() else {
            continue;
        };
        app.remove("image-version");
        let Some(uuid) = app.get("uuid").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        if let Some(runtime) = published.iter().find(|runtime| runtime.uuid == uuid) {
            app.insert("image-version".into(), get_image_version(runtime).into());
        }
        if let Some((key, ..)) = get_remote_control(&uuid) {
            app.insert("remote-session".into(), key.into());
        }
    }

    let apps = get_apps_mut(&mut tree)?;
    let restorable: Vec<_> = [
        ("desktop", "", "Desktop"),
        ("monitor", MONITOR_UUID, "Remote Monitor"),
        ("input", INPUT_UUID, "Remote Input"),
    ]
    .into_iter()
    .filter(|(key, uuid, name)| {
        !apps.iter().any(|app| {
            let field = if *key == "desktop" {
                ("name", *name)
            } else {
                ("uuid", *uuid)
            };
            app.get(field.0).and_then(Value::as_str) == Some(field.1)
        })
    })
    .map(|(key, _, name)| json!({ "id": key, "name": name }))
    .collect();
    get_object(&mut tree)?.insert("restorable-system-apps".into(), restorable.into());
    Ok(send_json(&tree, Some("no-store"), origin))
}

/// Matches existing apps by UUID, with the index kept as a legacy fallback
fn save_app(body: &[u8], origin: &str) -> Result<Reply, String> {
    let _lock = FileLock::acquire();
    let mut input: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let path = apps::get_path();
    let (_, mut tree) = read_apps(&path)?;
    let original = tree.clone();

    if let Some(error) = get_configured_error(&input, &tree)? {
        return Err(error.into());
    }
    let object = get_object(&mut input)?;
    for key in ["prep-cmd", "detached"] {
        let empty = match object.get(key) {
            None | Some(Value::Null) => true,
            Some(Value::Array(items)) => items.is_empty(),
            Some(Value::Object(items)) => items.is_empty(),
            Some(_) => false,
        };
        if empty {
            object.remove(key);
        }
    }
    if let Some(Value::Object(overrides)) = object.get_mut("config-overrides") {
        if let Some(split) = overrides.remove("nvenc_force_split_encode")
            && !overrides.contains_key("nvenc_split_encode")
        {
            overrides.insert("nvenc_split_encode".into(), split);
        }
        let is_set = |key| {
            overrides
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|value: &str| !value.is_empty())
        };
        if !is_set("adapter_name") || !is_set("adapter_pnp_id") {
            overrides.remove("adapter_pnp_id");
        }
    }
    #[cfg(not(windows))]
    if [
        "gen1-framegen-fix",
        "dlss-framegen-capture-fix",
        "gen2-framegen-fix",
    ]
    .iter()
    .any(|key| object.get(*key) == Some(&Value::Bool(true)))
    {
        return Err("Frame generation capture fixes are only supported on Windows hosts.".into());
    }
    #[cfg(windows)]
    if let Some(fix) = object.remove("dlss-framegen-capture-fix")
        && !object.contains_key("gen1-framegen-fix")
    {
        object.insert("gen1-framegen-fix".into(), fix);
    }

    let control = get_remote_control(get_str(&input, "uuid")?);
    let object = get_object(&mut input)?;
    object.remove("remote-session");
    if let Some((_, uuid, name, _)) = control {
        object.insert("uuid".into(), uuid.into());
        object.insert("name".into(), name.into());
    }
    get_apps_mut(&mut tree)?;
    let mut index = match object.remove("index") {
        None => -1,
        Some(Value::Bool(flag)) => flag.into(),
        Some(Value::Number(number)) => number
            .as_i64()
            .map_or_else(|| number.as_f64().unwrap_or_default() as i32, |n| n as i32),
        Some(other) => {
            return Err(format!(
                "[json.exception.type_error.302] type must be number, but is {}",
                get_type_name(&other)
            ));
        }
    };
    if let Some(found) = find_app(
        tree.get("apps"),
        get_str(&input, "uuid")?,
        control.is_none(),
    ) {
        index = found as i32;
    }
    let apps = get_apps_mut(&mut tree)?;
    if index == -1 {
        if has_blank_uuid(&input) {
            input["uuid"] = generate_uuid().into();
        }
        apps.push(input.clone());
    } else if let Some(existing) = usize::try_from(index).ok().and_then(|i| apps.get_mut(i)) {
        if has_blank_uuid(&input)
            && let Some(uuid) = existing.get("uuid").filter(|uuid| uuid.is_string())
        {
            input["uuid"] = uuid.clone();
        }
        *existing = input.clone();
    }

    if let Some(error) = get_configured_error(&input, &tree)? {
        return Err(error.into());
    }
    if let Some(error) = get_changes_error(&original, &tree)? {
        return Err(error.into());
    }
    save(&mut tree)?;
    let uuid = get_str(&input, "uuid")?;
    if !uuid.is_empty() {
        unsafe { (platform().apply_live_overrides)(uuid.into()) };
    }
    Ok(send_json(&json!({ "status": true }), None, origin))
}

fn delete_app(token: &str, origin: &str) -> Result<Reply, String> {
    let _lock = FileLock::acquire();
    let path = apps::get_path();
    let (_, mut tree) = read_apps(&path)?;
    let original = tree.clone();
    let apps = tree.get("apps");
    let index = find_app(apps, token, true).or_else(|| {
        let index = token.parse().ok()?;
        (index < apps?.as_array()?.len()).then_some(index)
    });
    let Some(index) = index else {
        return Err(format!("Application '{token}' not found"));
    };

    let app = get_apps_mut(&mut tree)?.remove(index);
    let key = match get_remote_control(get_str(&app, "uuid")?) {
        Some((key, ..)) => Some(key),
        None => (get_str(&app, "name")? == "Desktop").then_some("desktop"),
    };
    if let Some(key) = key {
        let root = get_object(&mut tree)?;
        let removed = root.entry("removed-system-apps").or_insert(Value::Null);
        if !removed.is_object() {
            *removed = json!({});
        }
        removed[key] = app;
    }
    if let Some(error) = get_changes_error(&original, &tree)? {
        return Err(error.into());
    }
    write_apps(&path, &tree);
    let result = json!({ "status": true, "result": format!("application {index} deleted") });
    Ok(send_json(&result, None, origin))
}

fn restore_app(key: &str, origin: &str) -> Result<Reply, String> {
    let _lock = FileLock::acquire();
    let (_, mut tree) = read_apps(&apps::get_path())?;
    let remote = REMOTE_APPS.into_iter().find(|app| app.0 == key);
    let apps = tree
        .get("apps")
        .and_then(Value::as_array)
        .ok_or("Apps configuration missing or invalid")?;
    for app in apps.iter().filter(|app| app.is_object()) {
        let exists = match remote {
            Some((_, uuid, ..)) => get_str(app, "uuid")? == uuid,
            None => get_str(app, "name")? == "Desktop",
        };
        if exists {
            return Err("System application already exists".into());
        }
    }
    let removed = tree
        .get_mut("removed-system-apps")
        .and_then(Value::as_object_mut)
        .and_then(|removed| removed.remove(key));
    let restored = match (removed, remote) {
        (Some(app), _) => app,
        (None, Some((_, uuid, name, image))) => {
            json!({ "name": name, "uuid": uuid, "image-path": image })
        }
        (None, None) => {
            json!({ "name": "Desktop", "image-path": "desktop.png", "uuid": generate_uuid() })
        }
    };
    get_apps_mut(&mut tree)?.push(restored);
    save(&mut tree)?;
    Ok(send_json(&json!({ "status": true }), None, origin))
}

unsafe extern "C" fn write_bytes(context: *mut c_void, data: *const u8, length: usize) {
    if length > 0 {
        unsafe { &mut *context.cast::<Vec<u8>>() }
            .extend_from_slice(unsafe { slice::from_raw_parts(data, length) });
    }
}

fn get_cover(uuid: &str, expected_version: &str, origin: &str) -> Reply {
    let mut headers = vec![
        ("Cache-Control", "private, no-store".into()),
        ("X-Frame-Options", "DENY".into()),
        ("Content-Security-Policy", "frame-ancestors 'none';".into()),
    ];
    let mut fail = |status: u16, message: &str| {
        headers.push(("Content-Type", "application/json".into()));
        headers.push(("Access-Control-Allow-Origin", origin.into()));
        Reply {
            status,
            headers: headers.clone(),
            body: dump(&json!({ "status_code": status, "error": message })),
        }
    };
    let published = apps::get_published();
    let Some(app) = published.iter().find(|app| app.uuid == uuid) else {
        return fail(404, COVER_UNAVAILABLE);
    };
    let version = get_image_version(app);
    if !expected_version.is_empty() && expected_version != version {
        return fail(409, COVER_CHANGED);
    }
    let mut image = Vec::new();
    if !unsafe {
        (platform().read_image)(
            app.image_path.as_str().into(),
            (&raw mut image).cast(),
            write_bytes,
        )
    } {
        return fail(
            404,
            &format!("{COVER_UNAVAILABLE} Use a readable PNG file no larger than 16 MiB."),
        );
    }
    if get_image_version(app) != version {
        return fail(409, COVER_CHANGED);
    }
    headers.push(("Content-Type", "image/png".into()));
    Reply {
        status: 200,
        headers,
        body: image,
    }
}
