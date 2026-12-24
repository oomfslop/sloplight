//! The web UI's settings, client, cover, file and display endpoints

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use log::warn;
use percent_encoding::utf8_percent_encode;
use serde_json::{Map, Value, json};

use crate::apps_api::get_str;
use crate::config;
use crate::frame_limiter::{self, LinuxProvider};
use crate::http::RawRequest;
use crate::rtsp::launches;
#[cfg(target_os = "linux")]
use crate::video::linux::is_managed_capture_running;
use crate::webui::{
    COOKIE_SAFE, JSON, Reply, authenticate, check_content_type, dump, get_origin, parse_body,
    reply_error, reply_json, reply_not_found_with, send_json, send_json_bytes,
};
use crate::{apps, artwork, build_info, clients, settings, video};
#[cfg(windows)]
use crate::{vdbackend::Driver, virtual_display, win, win_capture::adapter};

pub fn get_text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_owned()
}

/// Answers with the JSON `run` makes of the request's query parameters as a JSON object, else
/// its body
pub fn answer(
    info: &RawRequest,
    content_type: &str,
    cache_control: Option<&str>,
    run: impl FnOnce(&[u8]) -> Option<Result<Vec<u8>, String>>,
) -> Option<Reply> {
    let checked = if content_type.is_empty() {
        Ok(())
    } else {
        check_content_type(info, content_type)
    };
    if let Err(reply) = checked.and_then(|()| authenticate(info)) {
        return Some(reply);
    }
    let input = if info.method() == "GET" {
        let mut params = Map::new();
        for (name, value) in info.get_query_pairs() {
            params
                .entry(String::from_utf8_lossy(name))
                .or_insert_with(|| String::from_utf8_lossy(value).into());
        }
        serde_json::to_vec(&params).unwrap()
    } else {
        info.body().to_vec()
    };
    Some(match run(&input)? {
        Ok(body) => send_json_bytes(body, cache_control, &get_origin()),
        Err(error) => reply_error(400, &error),
    })
}

/// Answers with a JSON query run in Rust
pub fn answer_json(
    info: &RawRequest,
    content_type: &str,
    run: fn(&[u8]) -> Result<Value, String>,
) -> Option<Reply> {
    answer(info, content_type, None, |input| {
        Some(run(input).map(|value| dump(&value)))
    })
}

fn get_param(info: &RawRequest, name: &str) -> Option<String> {
    info.get_query(name)
        .map(|value| String::from_utf8_lossy(value).into_owned())
}

/// Like reading a file in text mode, which drops the carriage returns of Windows line ends
fn read_text(path: &Path) -> Vec<u8> {
    let content = fs::read(path).unwrap_or_default();
    if cfg!(windows) {
        String::from_utf8_lossy(&content)
            .replace("\r\n", "\n")
            .into_bytes()
    } else {
        content
    }
}

pub fn get_logs(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let source = get_param(info, "source")
        .filter(|source| !source.is_empty())
        .map_or_else(|| "sunshine".into(), |source| source.to_ascii_lowercase());
    let mut content = match source.as_str() {
        "display_helper" | "wgc" if cfg!(windows) => crate::logs::read_helper_log(&source),
        _ => read_text(&server_log::get_current_file()),
    };
    if let Some(tail) = get_param(info, "tail").and_then(|tail| parse_stoull(&tail)) {
        let lines = tail.min(10000);
        if lines > 0 && !content.is_empty() {
            let mut cursor = content.len() - usize::from(content.ends_with(b"\n"));
            let mut start = 0;
            for _ in 0..lines {
                if cursor == 0 {
                    break;
                }
                match content[..cursor].iter().rposition(|&c| c == b'\n') {
                    Some(separator) => {
                        start = separator + 1;
                        cursor = separator;
                    }
                    None => {
                        start = 0;
                        break;
                    }
                }
            }
            content.drain(..start);
        }
    }
    Some(Reply {
        status: 200,
        headers: vec![
            ("Content-Type", "text/plain".into()),
            ("X-Frame-Options", "DENY".into()),
            ("Content-Security-Policy", "frame-ancestors 'none';".into()),
        ],
        body: content,
    })
}

/// Like std::stoull: leading spaces, an optional sign and digits; a minus wraps around
fn parse_stoull(text: &str) -> Option<u64> {
    let text = text.trim_start();
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    let value: u64 = digits[..end].parse().ok()?;
    Some(if negative {
        value.wrapping_neg()
    } else {
        value
    })
}

/// Like std::filesystem::path::parent_path, which keeps all but a trailing empty filename
fn get_parent(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let separators: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    match path.parent() {
        None => path.into(),
        Some(_) if text.ends_with(separators) => text.trim_end_matches(separators).into(),
        Some(parent) => parent.into(),
    }
}

fn is_executable(path: &Path, metadata: &fs::Metadata) -> bool {
    if !metadata.is_file() {
        return false;
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        let extension = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase());
        matches!(extension.as_deref(), Some("exe" | "bat" | "cmd" | "ps1"))
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = path;
        metadata.permissions().mode() & 0o111 != 0
    }
}

pub fn browse(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let kind = get_param(info, "type").unwrap_or_else(|| "any".into());
    let mut path = PathBuf::from(get_param(info, "path").unwrap_or_default());
    if cfg!(windows) && matches!(path.to_str(), Some("" | "\\" | "/")) {
        let drives = get_folders()["drives"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let drives: Vec<_> = drives
            .iter()
            .map(|drive| json!({ "name": drive, "type": "directory", "path": drive }))
            .collect();
        return reply_json(json!({ "path": "", "parent": "", "entries": drives }));
    }
    if path.as_os_str().is_empty() {
        path = "/".into();
    }
    if path.is_file() {
        path = get_parent(&path);
    }
    while !path.as_os_str().is_empty() && !path.exists() {
        path = get_parent(&path);
    }
    if path.as_os_str().is_empty() || !path.is_dir() {
        return Some(reply_error(400, "Directory does not exist"));
    }
    let mut entries: Vec<(bool, String, String)> = fs::read_dir(&path)
        .into_iter()
        .flatten()
        .map_while(Result::ok)
        .filter_map(|entry| {
            let entry_path = entry.path();
            let metadata = fs::metadata(&entry_path).ok()?;
            let is_dir = metadata.is_dir();
            let include = is_dir
                || kind == "any"
                || (kind == "file" && metadata.is_file())
                || (kind == "executable" && is_executable(&entry_path, &metadata));
            include.then(|| {
                (
                    is_dir,
                    entry.file_name().to_string_lossy().into_owned(),
                    entry_path.to_string_lossy().into_owned(),
                )
            })
        })
        .collect();
    entries.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.to_ascii_lowercase().cmp(&b.1.to_ascii_lowercase()))
    });
    let parent = get_parent(&path);
    let parent = if parent.as_os_str().is_empty() {
        &path
    } else {
        &parent
    };
    let entries: Vec<_> = entries
        .into_iter()
        .map(|(is_dir, name, path)| {
            json!({ "name": name, "path": path, "type": if is_dir { "directory" } else { "file" } })
        })
        .collect();
    reply_json(json!({
        "path": path.to_string_lossy(),
        "parent": parent.to_string_lossy(),
        "entries": entries,
    }))
}

fn is_rtx_hdr_live_key(key: &str) -> bool {
    matches!(
        key,
        "rtx_hdr"
            | "rtx_hdr_sdr_brightness"
            | "rtx_hdr_contrast"
            | "rtx_hdr_saturation"
            | "rtx_hdr_middle_gray"
            | "rtx_hdr_peak_brightness"
    )
}

/// Strings verbatim, other JSON as JSON
fn encode_override(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => String::from_utf8(dump(other)).unwrap(),
    }
}

/// Answers a JSON POST through `respond`, its errors with 400
fn handle_json_post(
    info: &RawRequest,
    name: &str,
    respond: impl FnOnce(Value) -> Result<Option<Reply>, String>,
) -> Option<Reply> {
    if let Err(reply) = check_content_type(info, JSON).and_then(|()| authenticate(info)) {
        return Some(reply);
    }
    let input = match parse_body(info) {
        Ok(input) => input,
        Err(reply) => return Some(reply),
    };
    respond(input).unwrap_or_else(|e| {
        warn!("{name}: {e}");
        Some(reply_error(400, &e))
    })
}

pub fn update_rtx_hdr_live(info: &RawRequest, _: &str) -> Option<Reply> {
    handle_json_post(info, "UpdateAppRtxHdrLive", |input| {
        if !input.is_object() {
            return Ok(Some(reply_error(400, "Request body must be a JSON object")));
        }
        let uuid = get_str(&input, "uuid")?;
        if uuid.is_empty() {
            return Ok(Some(reply_error(400, "Missing application UUID")));
        }
        let mut overrides = Map::new();
        if let Some(items) = input.get("config-overrides") {
            let Some(items) = items.as_object() else {
                return Ok(Some(reply_error(400, "config-overrides must be an object")));
            };
            for (key, value) in items {
                if is_rtx_hdr_live_key(key) && !value.is_null() {
                    overrides.insert(key.clone(), encode_override(value).into());
                }
            }
        }
        let applied = crate::process::update_live_overrides(&uuid, Some(&overrides));
        Ok(reply_json(json!({ "status": true, "applied": applied })))
    })
}

fn get_config_path() -> PathBuf {
    config::to_path(settings::get().sunshine.config_file.to_bytes())
}

pub fn get_config(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let text = read_text(&get_config_path());
    let mut output = Map::new();
    output.insert("status".into(), true.into());
    for (name, value) in config::parse(&String::from_utf8_lossy(&text)) {
        output.insert(name, value.into());
    }
    reply_json(output.into())
}

/// Whether a session may keep streaming while these settings apply
fn can_hot_apply(keys: &BTreeSet<String>) -> bool {
    !keys.is_empty()
        && keys.iter().all(|key| {
            key.starts_with("app_focus_")
                || key.starts_with("steam_")
                || key == "hardware_metrics"
                || key == "hardware_metrics_interval"
                || key.starts_with("realtime_stats_")
                || is_rtx_hdr_live_key(key)
                || key == "session_history_ttl_days"
                || key == "session_history_db_size_limit_mb"
        })
}

/// Saves the settings and applies them now, or once the streams end, unless that takes a restart
fn save_settings(input: &Value, patch: bool) -> Result<Option<Reply>, String> {
    let keys: BTreeSet<String> = input
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default();
    let path = get_config_path();
    config::save(&path, &String::from_utf8(dump(input)).unwrap(), patch)
        .map_err(|e| e.to_string_lossy().into_owned())?;
    #[cfg(windows)]
    if let Some(value) = input.get("vulkan_hdr_layer") {
        let enabled = match value {
            Value::Bool(enabled) => *enabled,
            Value::Number(number) => number.as_f64() != Some(0.0),
            Value::String(text) => !matches!(
                text.to_ascii_lowercase().as_str(),
                "" | "false" | "disabled" | "0" | "off" | "no"
            ),
            _ => true,
        };
        crate::vulkan_hdr_layer::set_registered(enabled);
    }
    let restart_required = ["port", "address_family", "upnp", "pkey", "cert"]
        .iter()
        .any(|key| keys.contains(*key));
    let (applied_now, deferred) = if restart_required {
        (false, false)
    } else {
        let applied = can_hot_apply(&keys) || !launches::has_sessions();
        if applied {
            crate::settings::apply_now(None);
        } else {
            crate::settings::mark_deferred_reload();
        }
        (applied, !applied)
    };
    Ok(reply_json(json!({
        "status": true,
        "appliedNow": applied_now,
        "deferred": deferred,
        "restartRequired": restart_required,
    })))
}

pub fn save_config(info: &RawRequest, _: &str) -> Option<Reply> {
    handle_json_post(info, "SaveConfig", |mut input| {
        if let Some(object) = input.as_object_mut() {
            let is_set = |value: Option<&Value>| {
                value.and_then(Value::as_str).is_some_and(|s| !s.is_empty())
            };
            if !is_set(object.get("adapter_name")) || !is_set(object.get("adapter_pnp_id")) {
                object.remove("adapter_pnp_id");
            }
        }
        save_settings(&input, false)
    })
}

pub fn patch_config(info: &RawRequest, _: &str) -> Option<Reply> {
    handle_json_post(info, "PatchConfig", |input| {
        if !input.is_object() {
            return Ok(Some(reply_error(400, "PATCH body must be a JSON object")));
        }
        save_settings(&input, true)
    })
}

pub fn get_metadata(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let mut output = Value::default();
    #[cfg(target_os = "linux")]
    {
        let settings = settings::get().video;
        let is_managed = is_managed_capture_running();
        output["capture_status"] = json!({
            "configured_backend": settings.capture.to_str(),
            "managed_event_driven": is_managed,
            "observed_backend": if is_managed { "kms" } else { "unknown" },
            "virtual_display_configured": settings.virtual_display_mode != 0,
        });
    }
    // UI status reads must never start a capture or probe an encoder
    let modes = video::get_advertised_modes(false, &mut String::new());
    output["encoder_status"] = json!({
        "av1": modes.is_some_and(|modes| modes.av1 >= 2),
        "h264": modes.is_some(),
        "hevc": modes.is_some_and(|modes| modes.hevc >= 2),
        "state": if modes.is_some() {
            "ready"
        } else if video::has_attempted_probe() {
            "failed"
        } else {
            "unknown"
        },
    });
    #[cfg(target_os = "linux")]
    {
        output["rtx_hdr_supported"] = option_env!("TRUEHDR_RUNTIME_DIR").is_some().into();
    }
    output["status"] = true.into();
    output["platform"] = crate::webui::PLATFORM_NAME.into();
    output["architecture"] = if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else {
        "unknown"
    }
    .into();
    for (key, value) in [
        ("version", build_info::VERSION),
        ("commit", build_info::COMMIT),
        ("prerelease", build_info::PRERELEASE),
        ("branch", build_info::BRANCH),
        ("release_date", build_info::RELEASE_DATE),
    ] {
        output[key] = value.into();
    }
    #[cfg(windows)]
    {
        let (status, driver) = virtual_display::get_status();
        output["virtual_display_driver"] = json!({
            "configured": virtual_display::get_driver().get_name(),
            "status": status.get_name(),
            "status_code": status as i32,
            "active": driver.map(Driver::get_name),
        });
        let gpus = adapter::enumerate().0;
        if !gpus.is_empty() {
            let has_vendor = |ids: &[u32]| {
                gpus.iter()
                    .any(|gpu| ids.contains(&gpu.details.VendorId))
                    .into()
            };
            output["has_nvidia_gpu"] = has_vendor(&[0x10de]);
            output["has_amd_gpu"] = has_vendor(&[0x1002, 0x1022]);
            output["has_intel_gpu"] = has_vendor(&[0x8086]);
            output["gpus"] = gpus
                .iter()
                .map(|gpu| {
                    json!({
                        "description": gpu.description,
                        "pnp_id": gpu.pnp_id,
                        "vendor_id": gpu.details.VendorId,
                        "device_id": gpu.details.DeviceId,
                        "dedicated_video_memory": gpu.details.DedicatedVideoMemory as u64,
                    })
                })
                .collect();
        }
        output
            .as_object_mut()
            .unwrap()
            .append(&mut win::describe_version());
    }
    #[cfg(target_os = "linux")]
    {
        let (mut nvidia, mut amd, mut intel) = (false, false, false);
        for entry in fs::read_dir("/sys/class/drm")
            .into_iter()
            .flatten()
            .flatten()
        {
            if !entry.file_name().to_string_lossy().starts_with("renderD") {
                continue;
            }
            let Ok(vendor) = fs::read_to_string(entry.path().join("device/vendor")) else {
                continue;
            };
            let vendor = vendor.trim().trim_start_matches("0x");
            let Ok(vendor) = u32::from_str_radix(vendor, 16) else {
                continue;
            };
            nvidia |= vendor == 0x10de;
            amd |= vendor == 0x1002 || vendor == 0x1022;
            intel |= vendor == 0x8086;
        }
        output["has_nvidia_gpu"] = nvidia.into();
        output["has_amd_gpu"] = amd.into();
        output["has_intel_gpu"] = intel.into();
        output["rtx_hdr_supported"] = (nvidia && output["rtx_hdr_supported"] == true).into();
        let role = std::env::var("VIBESHINE_SESSION_ROLE").unwrap_or_default();
        let role = if matches!(role.as_str(), "desktop" | "greeter") {
            role.as_str()
        } else {
            "unknown"
        };
        let machine_host = std::env::var_os("VIBESHINE_MACHINE_HOST").is_some_and(|v| v == "1");
        output["virtual_display"] = describe_virtual_display();
        output["linux"] = json!({ "session_role": role, "machine_host": machine_host });
    }
    reply_json(output)
}

#[cfg(windows)]
pub use crate::host_api::get_folders;

#[cfg(not(windows))]
pub fn get_folders() -> Value {
    Value::Null
}

#[cfg(target_os = "linux")]
fn describe_virtual_display() -> Value {
    let capabilities = crate::linux_display::get_capabilities();
    let (capable, ready) = (
        capabilities.independent_outputs,
        capabilities.independent_outputs_ready,
    );
    json!({
        "capable": capable,
        "ready": ready,
        "reason": if ready {
            ""
        } else if capable {
            "session_or_output_unavailable"
        } else {
            "driver_or_outputs_unavailable"
        },
        "backend": capabilities.backend_name,
        "modes": ["per_client", "shared"],
        "layouts": ["exclusive", "extended", "extended_primary", "extended_isolated", "extended_primary_isolated"],
        "display_enumeration": true,
        "dynamic_modes": true,
        "hdr": "per_output",
        "scale": true,
        "reset_persistence": true,
    })
}

/// Where the display helper keeps its files: the active user's roaming and local app data,
/// then this process's
pub fn list_helper_roots() -> Vec<PathBuf> {
    let folders = get_folders();
    [
        "user_roaming",
        "user_local",
        "appdata",
        "local_appdata",
        "common_appdata",
    ]
    .iter()
    .filter_map(|key| folders[*key].as_str().filter(|path| !path.is_empty()))
    .map(|path| Path::new(path).join("Sunshine"))
    .collect()
}

fn normalize_display_id(id: &str) -> String {
    id.trim_matches(|c: char| c.is_ascii_whitespace())
        .to_ascii_lowercase()
}

/// Width, height, refresh rate
type Mode = (u64, u64, f64);

#[derive(Default)]
struct DisplaySummary {
    devices: BTreeSet<String>,
    modes: BTreeMap<String, Mode>,
    hdr: BTreeMap<String, bool>,
    origins: BTreeMap<String, (i64, i64)>,
    primary: String,
}

fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

/// The physical displays now, None while a virtual display is active or none is known
fn summarize_displays(devices: &Value) -> Option<DisplaySummary> {
    let excluded: BTreeSet<String> = config::get_setting("video", "dd")["snapshot_exclude_devices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(normalize_display_id)
        .filter(|id| !id.is_empty())
        .collect();
    let mut summary = DisplaySummary::default();
    for device in devices.as_array().into_iter().flatten() {
        let field = |key: &str| device[key].as_str().unwrap_or_default();
        let names = [
            field("device_id"),
            field("display_name"),
            field("friendly_name"),
        ];
        let is_virtual = names.iter().any(|name| {
            contains_ignore_case(name, "SUDOVDA") || contains_ignore_case(name, "SUDOMAKER")
        }) || field("friendly_name")
            .eq_ignore_ascii_case("SudoMaker Virtual Display Adapter")
            || device["edid"]["manufacturer_id"]
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case("SMK"));
        let info = &device["info"];
        if is_virtual {
            if !info.is_null() || !field("display_name").is_empty() {
                return None;
            }
            continue;
        }
        if info.is_null() || field("display_name").is_empty() {
            continue;
        }
        let id = normalize_display_id(if field("device_id").is_empty() {
            field("display_name")
        } else {
            field("device_id")
        });
        if id.is_empty() || excluded.contains(&id) {
            continue;
        }
        let refresh = &info["refresh_rate"];
        let refresh = match refresh["type"].as_str() {
            Some("double") => refresh["value"].as_f64(),
            Some("rational") => {
                let denominator = refresh["value"]["denominator"].as_u64().unwrap_or(0);
                (denominator != 0).then(|| {
                    refresh["value"]["numerator"].as_u64().unwrap_or(0) as f64 / denominator as f64
                })
            }
            _ => None,
        };
        if let Some(refresh) = refresh {
            let resolution = &info["resolution"];
            let size = |key| resolution[key].as_u64().unwrap_or(0);
            summary
                .modes
                .insert(id.clone(), (size("width"), size("height"), refresh));
        }
        if let Some(hdr) = info["hdr_state"].as_str() {
            summary.hdr.insert(id.clone(), hdr == "Enabled");
        }
        let origin = &info["origin_point"];
        let coordinate = |key| origin[key].as_i64().unwrap_or(0);
        summary
            .origins
            .insert(id.clone(), (coordinate("x"), coordinate("y")));
        if info["primary"] == true {
            summary.primary = id.clone();
        }
        summary.devices.insert(id);
    }
    (!summary.devices.is_empty()).then_some(summary)
}

fn get_snapshot_devices(root: &Value) -> BTreeSet<String> {
    let ids: BTreeSet<String> = root["topology"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_str)
        .map(normalize_display_id)
        .filter(|id| !id.is_empty())
        .collect();
    if !ids.is_empty() {
        return ids;
    }
    root["modes"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(id, _)| normalize_display_id(id))
        .filter(|id| !id.is_empty())
        .collect()
}

/// Why the snapshot doesn't match the displays now, empty if it does, None if they're unknown
fn get_mismatch(root: &Value, current: &DisplaySummary) -> &'static str {
    let devices = get_snapshot_devices(root);
    if devices.is_empty() {
        return "invalid_snapshot";
    }
    if devices != current.devices {
        return "display_set_changed";
    }
    let as_u32 = |value: &Value| value.as_u64().filter(|v| *v <= u64::from(u32::MAX));
    for (id, mode) in root["modes"].as_object().into_iter().flatten() {
        if !mode.is_object() {
            continue;
        }
        let field = |key| as_u32(&mode[key]).unwrap_or(0);
        let (width, height, numerator, denominator) =
            (field("w"), field("h"), field("num"), field("den"));
        let id = normalize_display_id(id);
        if id.is_empty() || width == 0 || height == 0 || denominator == 0 {
            continue;
        }
        let Some(&(current_width, current_height, current_refresh)) = current.modes.get(&id) else {
            continue;
        };
        let refresh = numerator as f64 / denominator as f64;
        let close = refresh.is_finite()
            && current_refresh.is_finite()
            && (refresh - current_refresh).abs()
                <= 1e-4 * 1f64.max(refresh.abs()).max(current_refresh.abs());
        if width != current_width || height != current_height || !close {
            return "display_mode_changed";
        }
    }
    for (id, hdr) in root["hdr"].as_object().into_iter().flatten() {
        let (id, hdr) = (
            normalize_display_id(id),
            hdr.as_str().map(str::to_ascii_lowercase),
        );
        let hdr = match hdr.as_deref() {
            Some("on") => true,
            Some("off") => false,
            _ => continue,
        };
        if !id.is_empty() && current.hdr.get(&id).is_some_and(|current| *current != hdr) {
            return "hdr_changed";
        }
    }
    if let Some(primary) = root["primary"].as_str() {
        let primary = normalize_display_id(primary);
        if !primary.is_empty() && !current.primary.is_empty() && primary != current.primary {
            return "primary_changed";
        }
    }
    for (id, origin) in root["origins"].as_object().into_iter().flatten() {
        if !origin.is_object() {
            continue;
        }
        let id = normalize_display_id(id);
        let coordinate = |key| origin[key].as_i64().unwrap_or(0);
        if !id.is_empty()
            && current
                .origins
                .get(&id)
                .is_some_and(|current| *current != (coordinate("x"), coordinate("y")))
        {
            return "layout_changed";
        }
    }
    ""
}

fn has_layout(root: &Value) -> bool {
    root["layouts"]
        .as_object()
        .into_iter()
        .flatten()
        .any(|(key, entry)| {
            !key.is_empty()
                && (entry.is_i64()
                    || entry.is_u64()
                    || entry["rotation"].is_i64()
                    || entry["rotation"].is_u64()
                    || entry["rotation"].is_string())
        })
}

fn read_json_object(path: &Path) -> Option<Value> {
    let value: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    value.is_object().then_some(value)
}

const GOLDEN_SNAPSHOT_VERSION: i64 = 2;

pub fn get_golden_status(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let compare = get_param(info, "compare_current").is_some_and(|value| {
        ["1", "true", "yes"]
            .iter()
            .any(|accepted| value.eq_ignore_ascii_case(accepted))
    });
    let roots = list_helper_roots();
    #[cfg(windows)]
    let (maintenance_available, restore_task_state) = (
        crate::dhhost::is_maintenance_available(),
        crate::host_api::get_restore_task_state(),
    );
    #[cfg(not(windows))]
    let (maintenance_available, restore_task_state) = (false, "unavailable");
    let streaming = launches::has_sessions();
    let mut out = json!({
        "exists": false,
        "snapshot_version": null,
        "latest_snapshot_version": GOLDEN_SNAPSHOT_VERSION,
        "has_layout": false,
        "needs_layout_upgrade": false,
        "out_of_date": false,
        "comparison_available": false,
        "out_of_date_reason": "",
        "current_mismatch_reason": "",
        "maintenance_available": maintenance_available,
        "restore_task_state": restore_task_state,
        "session_current_exists": roots.iter().any(|root| root.join("display_session_current.json").exists()),
        "session_previous_exists": roots.iter().any(|root| root.join("display_session_previous.json").exists()),
        "restore_failure_count": 0,
        "restore_failure_threshold": 0,
        "restore_failure_window_hours": 0,
        "restore_status_reason": "",
        "restore_last_failure_reason": "",
        "restore_first_failure_unix_ms": null,
        "restore_latest_failure_unix_ms": null,
        "restore_status_updated_at_unix_ms": null,
    });
    let Some(snapshot) = roots
        .iter()
        .map(|root| root.join("display_golden_restore.json"))
        .find(|path| path.exists())
    else {
        return reply_json(out);
    };
    out["exists"] = true.into();
    let mut reason = "";
    match read_json_object(&snapshot) {
        Some(root) => {
            let version = root["snapshot_version"]
                .as_i64()
                .filter(|v| *v >= 1 && i32::try_from(*v).is_ok());
            let layout = has_layout(&root);
            let upgrade = version.is_none_or(|v| v < GOLDEN_SNAPSHOT_VERSION) || !layout;
            out["snapshot_version"] = version.into();
            out["has_layout"] = layout.into();
            out["needs_layout_upgrade"] = upgrade.into();
            out["out_of_date"] = upgrade.into();
            if upgrade {
                reason = "schema_upgrade_required";
            }
            if compare && !streaming {
                let devices = crate::monitor::describe_devices(true);
                if let Some(current) = summarize_displays(&devices) {
                    out["comparison_available"] = true.into();
                    out["current_mismatch_reason"] = get_mismatch(&root, &current).into();
                }
            }
        }
        None => {
            out["needs_layout_upgrade"] = true.into();
            out["out_of_date"] = true.into();
            reason = "unreadable_snapshot";
        }
    }
    let status = roots
        .iter()
        .map(|root| root.join("display_golden_restore_status.json"))
        .filter(|path| path.exists())
        .find_map(|path| read_json_object(&path));
    if let Some(status) = status {
        let count = |key: &str| status[key].as_u64();
        let attempts = count("unresolved_restore_attempts")
            .or_else(|| count("consecutive_restore_failures"))
            .unwrap_or(0);
        let threshold = count("failure_threshold").unwrap_or(0);
        let window_hours = count("failure_window_hours").unwrap_or(0);
        let time = |key: &str| status[key].as_i64();
        let first_failure = time("first_failure_unix_ms");
        let mut stale = status["snapshot_out_of_date"] == true;
        if !stale
            && threshold > 0
            && window_hours > 0
            && attempts >= threshold
            && let Some(first) = first_failure
        {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64);
            stale = now >= first && now - first >= window_hours as i64 * 3_600_000;
        }
        if stale {
            out["out_of_date"] = true.into();
            if reason.is_empty() {
                reason = "restore_failed_for_days";
            }
        }
        out["restore_failure_count"] = attempts.into();
        out["restore_failure_threshold"] = threshold.into();
        out["restore_failure_window_hours"] = window_hours.into();
        out["restore_status_reason"] = get_text(&status, "reason").into();
        out["restore_last_failure_reason"] = get_text(&status, "last_failure_reason").into();
        out["restore_first_failure_unix_ms"] = first_failure.into();
        out["restore_latest_failure_unix_ms"] = time("latest_failure_unix_ms").into();
        out["restore_status_updated_at_unix_ms"] = time("updated_at_unix_ms").into();
    }
    out["out_of_date_reason"] = reason.into();
    reply_json(out)
}

pub fn delete_golden(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let roots = list_helper_roots();
    let mut deleted = false;
    for root in &roots {
        let snapshot = root.join("display_golden_restore.json");
        deleted |= snapshot.exists() && fs::remove_file(snapshot).is_ok();
    }
    for root in &roots {
        let _ = fs::remove_file(root.join("display_golden_restore_status.json"));
    }
    reply_json(json!({ "deleted": deleted }))
}

pub fn list_hdr_profiles(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let mut output = json!({ "status": true, "profiles": [] });
    if cfg!(windows) {
        let windows = get_folders()["windows"]
            .as_str()
            .filter(|dir| !dir.is_empty())
            .unwrap_or("C:\\Windows")
            .to_owned();
        let dir = Path::new(&windows).join("System32/spool/drivers/color");
        match fs::read_dir(&dir) {
            Ok(entries) => {
                let mut profiles: Vec<(u64, String)> = entries
                    .flatten()
                    .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
                    .filter(|entry| {
                        let path = entry.path();
                        let extension =
                            path.extension().map(|e| e.to_string_lossy().to_lowercase());
                        matches!(extension.as_deref(), Some("icm" | "icc"))
                    })
                    .map(|entry| {
                        let added = entry
                            .metadata()
                            .and_then(|metadata| metadata.created())
                            .ok()
                            .and_then(|created| created.duration_since(UNIX_EPOCH).ok())
                            .map_or(0, |since| since.as_millis() as u64);
                        (added, entry.file_name().to_string_lossy().into_owned())
                    })
                    .collect();
                profiles.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                output["profiles"] = profiles
                    .into_iter()
                    .map(|(added, name)| json!({ "filename": name, "added_ms": added }))
                    .collect();
            }
            Err(e) => {
                output["status"] = false.into();
                output["error"] = e.to_string().into();
            }
        }
    }
    reply_json(output)
}

/// Like nlohmann's value() with a boolean default
fn get_bool(value: &Value, key: &str, default: bool) -> Result<bool, String> {
    match value.get(key) {
        None => Ok(default),
        Some(value) => require_bool(value),
    }
}

/// Like nlohmann's get<bool>()
fn require_bool(value: &Value) -> Result<bool, String> {
    value.as_bool().ok_or_else(|| {
        let name = match value {
            Value::Null => "null",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            _ => "object",
        };
        format!("[json.exception.type_error.302] type must be boolean, but is {name}")
    })
}

fn set_client_flag(uuid: &str, field: &str, value: bool) -> bool {
    if field == "enabled" {
        return crate::streams::set_client_enabled(uuid, value);
    }
    clients::set(uuid, field, value).is_some_and(|(_, saved)| saved)
}

pub fn update_client(info: &RawRequest, _: &str) -> Option<Reply> {
    handle_json_post(info, "UpdateClient", |input| {
        let mut output = Map::new();
        let uuid = get_str(&input, "uuid")?.to_owned();
        let has = |key: &str| input.get(key).is_some();
        let hdr_profile = match input.get("hdr_profile") {
            None => None,
            Some(Value::Null) => Some(String::new()),
            Some(_) => Some(get_str(&input, "hdr_profile")?.to_owned()),
        };
        let has_device_fields = [
            "name",
            "display_mode",
            "output_name_override",
            "always_use_virtual_display",
            "requested_resolution_only",
            "virtual_display_mode",
            "virtual_display_layout",
            "config_overrides",
            "prefer_10bit_sdr",
        ]
        .iter()
        .any(|key| has(key));
        const GRANTS: [&str; 4] = [
            "allow_sleep",
            "allow_clipboard",
            "allow_windows",
            "allow_admin",
        ];
        let has_grant_fields = GRANTS.iter().any(|key| has(key));
        let respond = |output: Map<String, Value>| Ok(reply_json(output.into()));
        if !has_device_fields && !has_grant_fields && !has("enabled") {
            let updated =
                clients::update_device(&uuid, None, Some(&hdr_profile.unwrap_or_default()));
            output.insert("status".into(), updated.into());
            return respond(output);
        }
        if let Some(grant) = GRANTS
            .iter()
            .find(|key| input.get(**key).is_some_and(|v| !v.is_boolean()))
        {
            return Ok(Some(reply_error(
                400,
                &format!("{grant} must be a boolean"),
            )));
        }
        if has("enabled") {
            let updated = set_client_flag(&uuid, "enabled", get_bool(&input, "enabled", true)?);
            output.insert("enabled_updated".into(), updated.into());
            if !has_device_fields && hdr_profile.is_none() && !has_grant_fields {
                output.insert("status".into(), updated.into());
                return respond(output);
            }
        }
        for grant in GRANTS {
            if let Some(value) = input.get(grant).and_then(Value::as_bool) {
                let updated = set_client_flag(&uuid, grant, value);
                output.insert(format!("{grant}_updated"), updated.into());
                if !updated {
                    output.insert("status".into(), false.into());
                    return respond(output);
                }
            }
        }
        if has_grant_fields && !has_device_fields && hdr_profile.is_none() {
            let status = output.get("enabled_updated").is_none_or(|v| *v == true);
            output.insert("status".into(), status.into());
            return respond(output);
        }
        let mut device = json!({
            "name": get_str(&input, "name")?,
            "display_mode": get_str(&input, "display_mode")?,
            "output_name_override": get_str(&input, "output_name_override")?,
            "always_use_virtual_display": get_bool(&input, "always_use_virtual_display", false)?,
            "virtual_display_mode": get_str(&input, "virtual_display_mode")?,
            "virtual_display_layout": get_str(&input, "virtual_display_layout")?,
            "prefer_10bit_sdr": match input.get("prefer_10bit_sdr") {
                None | Some(Value::Null) => false,
                Some(value) => require_bool(value)?,
            },
        });
        match input.get("config_overrides") {
            Some(Value::Null) => device["config_overrides"] = json!({}),
            Some(Value::Object(items)) => {
                let overrides: Map<String, Value> = items
                    .iter()
                    .collect::<BTreeMap<_, _>>()
                    .into_iter()
                    .filter(|(key, value)| !key.is_empty() && !value.is_null())
                    .map(|(key, value)| {
                        let key = if key == "nvenc_force_split_encode" {
                            "nvenc_split_encode"
                        } else {
                            key
                        };
                        (key.to_owned(), encode_override(value).into())
                    })
                    .collect();
                device["config_overrides"] = overrides.into();
            }
            _ => {}
        }
        if let Some(value) = input.get("requested_resolution_only") {
            device["requested_resolution_only"] = require_bool(value)?.into();
        }
        let updated = clients::update_device(&uuid, Some(&device), hdr_profile.as_deref());
        output.insert("status".into(), updated.into());
        respond(output)
    })
}

/// The extension of the URL's file name, lowercase, else ".img"
fn get_url_extension(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let name = path.rsplit('/').next().unwrap_or_default();
    match name.rfind('.') {
        Some(dot) if name.len() - dot <= 8 => name[dot..].to_ascii_lowercase(),
        _ => ".img".into(),
    }
}

fn download(url: &str, path: &Path) -> Result<(), String> {
    let tls = ureq::tls::TlsConfig::builder()
        .unversioned_rustls_crypto_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .build();
    let agent = ureq::Agent::config_builder()
        .tls_config(tls)
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .new_agent();
    let body = agent
        .get(url)
        .call()
        .and_then(|mut response| {
            response
                .body_mut()
                .with_config()
                .limit(u64::MAX)
                .read_to_vec()
        })
        .map_err(|e| e.to_string())?;
    fs::write(path, body).map_err(|e| e.to_string())
}

pub fn upload_cover(info: &RawRequest, _: &str) -> Option<Reply> {
    handle_json_post(info, "UploadCover", |input| {
        let key = get_str(&input, "key")?;
        if key.is_empty() {
            return Ok(Some(reply_error(400, "Cover key is required")));
        }
        let url = get_str(&input, "url")?;
        let directory = format!("{}/covers/", config::get_appdata());
        let _ = fs::create_dir_all(&directory);
        let name = utf8_percent_encode(key, COOKIE_SAFE).to_string();
        let destination = format!("{directory}{name}.png");
        let mut source = String::new();
        if !url.is_empty() {
            let host = url
                .parse::<hyper::Uri>()
                .ok()
                .and_then(|uri| uri.host().map(str::to_owned));
            if host.as_deref() != Some("images.igdb.com") {
                return Ok(Some(reply_error(400, "Only images.igdb.com is allowed")));
            }
            source = format!("{directory}{name}_src{}", get_url_extension(url));
            if let Err(e) = download(url, Path::new(&source)) {
                log::error!("Couldn't download [{url}, {e}]");
                return Ok(Some(reply_error(400, "Failed to download cover")));
            }
        }
        let source = Path::new(&source);
        let converted = fs::read(source)
            .ok()
            .and_then(|bytes| artwork::convert_to_png(source, &bytes))
            .is_some_and(|png| fs::write(&destination, png).is_ok());
        let _ = fs::remove_file(source);
        if !converted {
            return Ok(Some(reply_error(400, "Failed to convert cover to PNG")));
        }
        Ok(reply_json(json!({ "status": true, "path": destination })))
    })
}

pub fn get_cover(info: &RawRequest, index: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let result = (|| -> Result<Reply, String> {
        let index: i32 = index.parse().map_err(|_| {
            if cfg!(target_os = "macos") {
                "stoi: out of range"
            } else {
                "stoi"
            }
        })?;
        let path = config::get_setting("stream", "file_apps");
        let file = fs::read_to_string(path.as_str().unwrap_or_default()).unwrap_or_default();
        let tree: Value = serde_json::from_str(&file).map_err(|e| e.to_string())?;
        let apps = tree["apps"].as_array().map_or(&[][..], Vec::as_slice);
        let Some(app) = usize::try_from(index).ok().and_then(|i| apps.get(i)) else {
            return Err(if apps.is_empty() {
                "No applications found".into()
            } else {
                format!(
                    "'index' {index} out of range, max index is {}",
                    apps.len() - 1
                )
            });
        };
        let image_path = match &app["image-path"] {
            Value::Null => "",
            _ => get_str(app, "image-path")?,
        };
        let Some(validated) = apps::validate_image(image_path) else {
            log::debug!("Application at index {index} does not have a valid cover image");
            return Ok(reply_not_found_with("Cover image not found"));
        };
        let Some(image) = apps::read_image(image_path) else {
            warn!("Unable to read cover image file: {validated}");
            return Err("Unable to read cover image file".into());
        };
        Ok(Reply {
            status: 200,
            headers: vec![
                ("Content-Type", "image/png".into()),
                ("X-Frame-Options", "DENY".into()),
                ("Content-Security-Policy", "frame-ancestors 'none';".into()),
            ],
            body: image,
        })
    })();
    Some(result.unwrap_or_else(|e| {
        warn!("GetCover: {e}");
        reply_error(400, &e)
    }))
}

#[cfg(windows)]
pub fn get_vigembus(info: &RawRequest, _: &str) -> Option<Reply> {
    answer_json(info, "", crate::host_api::get_vigembus)
}

#[cfg(not(windows))]
pub fn get_vigembus(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    reply_json(json!({
        "error": "ViGEmBus is only available on Windows",
        "installed": false,
        "version": "",
        "version_compatible": false,
        "packaged_version": "",
        "required": false,
    }))
}

#[cfg(windows)]
pub fn install_vigembus(info: &RawRequest, _: &str) -> Option<Reply> {
    answer_json(info, JSON, crate::host_api::install_vigembus)
}

#[cfg(not(windows))]
pub fn install_vigembus(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = check_content_type(info, JSON).and_then(|()| authenticate(info)) {
        return Some(reply);
    }
    reply_json(json!({
        "status": false,
        "error": "ViGEmBus installation is only available on Windows",
    }))
}

fn reply_authenticated(
    info: &RawRequest,
    get: impl FnOnce() -> Result<Value, String>,
) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    Some(match get() {
        Ok(tree) => send_json(&tree, None, &get_origin()),
        Err(error) => reply_error(400, &error),
    })
}

#[cfg(windows)]
pub fn get_rtss(info: &RawRequest, _: &str) -> Option<Reply> {
    reply_authenticated(info, || {
        Ok(crate::rtss::describe(frame_limiter::get_status()))
    })
}

#[cfg(not(windows))]
pub fn get_rtss(_: &RawRequest, _: &str) -> Option<Reply> {
    None
}

pub fn get_frame_limiter(info: &RawRequest, path: &str) -> Option<Reply> {
    if cfg!(windows) {
        return get_rtss(info, path);
    }
    reply_authenticated(info, || Ok(get_mangohud_limiter()))
}

/// The Linux frame limiter, MangoHud or Proton's
fn get_mangohud_limiter() -> Value {
    let setting = |name| config::get_setting("frame_limiter", name);
    let provider = setting("provider").as_str().unwrap_or_default().to_owned();
    let LinuxProvider {
        is_mangohud: selected,
        is_proton: proton,
        has_overlay: overlay,
    } = frame_limiter::parse_linux_provider(&provider);
    let path = crate::spawn::search_path("mangohud");
    let available = path.is_some();
    let enabled = setting("enable").as_bool().unwrap_or(false);
    let active = enabled && ((selected && available) || proton);
    let millihz = setting("fps_limit_millihz").as_u64().unwrap_or(0);
    let message = match (overlay, proton, available) {
        (true, _, true) => {
            "The MangoHUD overlay and Proton DXVK/VKD3D limiter are available for managed Steam games and supported external Proton launches during a stream."
        }
        (true, _, false) => {
            "The Proton DXVK/VKD3D limiter is ready, but MangoHUD was not found in PATH; the overlay will be unavailable."
        }
        (false, true, _) => {
            "The Proton DXVK/VKD3D frame limiter is selected for managed Steam games and supported external Proton D3D9-12 launches during a stream."
        }
        (false, false, true) => "MangoHUD is installed and ready for launched games.",
        (false, false, false) => {
            "MangoHUD was not found in PATH; install it to enable Linux frame limiting."
        }
    };
    json!({
        "enabled": enabled,
        "configured_provider": if provider.is_empty() { "auto" } else { provider.as_str() },
        "active_provider": if !active {
            "none"
        } else if overlay && available {
            "mangohud-proton"
        } else if proton {
            "proton"
        } else {
            "mangohud"
        },
        "fps_limit": millihz as f64 / 1000.0,
        "fps_limit_millihz": millihz,
        "overlay_preset": setting("mangohud_preset"),
        "always_show_graph": setting("mangohud_always_show_graph"),
        "limiter_method": setting("mangohud_limiter_method"),
        "mangohud_available": available,
        "resolved_path": path.map(|path| path.to_string_lossy().into_owned()).unwrap_or_default(),
        "message": message,
    })
}

pub fn get_lossless_scaling(info: &RawRequest, _: &str) -> Option<Reply> {
    #[cfg(windows)]
    {
        let mut input = Map::new();
        for (name, value) in info.get_query_pairs() {
            input
                .entry(String::from_utf8_lossy(name))
                .or_insert_with(|| String::from_utf8_lossy(value).into());
        }
        reply_authenticated(info, || {
            Ok(crate::lossless::get_status(&Value::Object(input)))
        })
    }
    #[cfg(not(windows))]
    {
        let _ = info;
        None
    }
}
