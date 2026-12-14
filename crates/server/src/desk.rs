//! App-window streaming: the host's windows, the client's desk of adopted windows, the app
//! launcher and the keyboard language. Gated by the per-device app-window grant.

use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use log::{debug, error, info};
use serde_json::{Map, Value, json};

use crate::api::call_json;
use crate::apps::parse_int_prefix;
use crate::apps_api::write_bytes;
use crate::clients::Client;
use crate::http::{HttpRequest, RawRequest};
use crate::nvhttp::{get_identity, log_request, platform, send_json, send_status};

fn get_text(info: &RawRequest, name: &str) -> String {
    String::from_utf8_lossy(info.get_query(name).unwrap_or_default()).into_owned()
}

/// `std::stoull(text, nullptr, radix)`, None where it throws
fn parse_unsigned(text: &str, radix: u32) -> Option<u64> {
    let text = text.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (negative, text) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let hex = text.len() > 2
        && text[..2].eq_ignore_ascii_case("0x")
        && text.as_bytes()[2].is_ascii_hexdigit();
    let (radix, text) = match radix {
        0 if hex => (16, &text[2..]),
        0 if text.starts_with('0') => (8, text),
        0 => (10, text),
        radix => (radix, text),
    };
    let digits = text
        .find(|c: char| !c.is_digit(radix))
        .unwrap_or(text.len());
    let value = u64::from_str_radix(&text[..digits], radix).ok()?;
    Some(if negative {
        value.wrapping_neg()
    } else {
        value
    })
}

/// A window handle as the client writes it, 0 for none
fn parse_handle(text: &str) -> u64 {
    parse_unsigned(text, 0).unwrap_or(0)
}

/// `std::strtod`'s longest number, None where `std::stod` throws
fn parse_double(text: &str) -> Option<f64> {
    let text = text.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let value = (1..=text.len())
        .rev()
        .filter(|end| text.is_char_boundary(*end))
        .find_map(|end| text[..end].parse::<f64>().ok())?;
    (value.is_finite() || text.to_ascii_lowercase().contains("inf")).then_some(value)
}

/// A query of the desk platform; on failure the request goes unanswered
pub fn call(name: &str, mut input: Value) -> Option<Value> {
    input["call"] = name.into();
    call_json(platform().desk, &input)
        .inspect_err(|e| error!("Blocking NVHTTP handler failed: {e}"))
        .ok()
}

/// The client if it may use app windows here, else the refusal
fn check_access(info: &RawRequest, request: &mut HttpRequest, what: &str) -> Option<Client> {
    let Some(client) = get_identity(info) else {
        send_status(request, 401, true);
        return None;
    };
    if !client.allow_windows {
        info!(
            "Window {what} denied for client [{}]: enable \"Allow app-window streaming\" for this device in the web UI.",
            client.name
        );
        send_status(request, 401, true);
        return None;
    }
    if !unsafe { (platform().windows_supported)() } {
        send_status(request, 501, true);
        return None;
    }
    Some(client)
}

/// What can be launched: Start menu apps and PATH programs
pub fn list_launchables(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    if check_access(info, &mut request, "launcher").is_none() {
        return;
    }
    let refresh = info.get_query("refresh") == Some(b"1");
    let Some(list) = call("list_launchables", json!({ "refresh": refresh })) else {
        return;
    };
    let status = if list["status"] == true { 200 } else { 503 };
    send_json(&mut request, status, &list);
}

/// Icons of the launcher's apps, keys=k1,k2,..: {"key": "<PNG, base64>"}
pub fn get_launchable_icons(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    if check_access(info, &mut request, "launcher icons").is_none() {
        return;
    }
    let keys = get_text(info, "keys");
    let mut icons = Map::new();
    if !keys.is_empty() {
        for key in keys.strip_suffix(',').unwrap_or(&keys).split(',') {
            let mut png = Vec::new();
            let get = platform().get_launchable_icon;
            if unsafe { get(key.into(), (&raw mut png).cast(), write_bytes) } {
                let encoded = base64::engine::general_purpose::STANDARD.encode(png);
                icons.insert(key.into(), encoded.into());
            }
        }
    }
    send_json(&mut request, 200, &Value::Object(icons));
}

/// Launches an app of the list (id=) or a command line (command=) as the user
pub fn launch(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    if check_access(info, &mut request, "launch").is_none() {
        return;
    }
    let input = json!({ "id": get_text(info, "id"), "command": get_text(info, "command") });
    let Some(result) = call("launch", input) else {
        return;
    };
    let status = if result["status"] == true { 200 } else { 400 };
    send_json(&mut request, status, &result);
}

/// A language the host has no layout for is no failure of the request
pub fn set_keyboard_language(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    if get_identity(info).is_none() {
        return send_status(&mut request, 401, true);
    }
    let input = json!({ "lang": get_text(info, "lang") });
    if let Some(result) = call("set_keyboard_language", input) {
        send_json(&mut request, 200, &result);
    }
}

pub fn list_windows(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    if check_access(info, &mut request, "list").is_none() {
        return;
    }
    let all = info.get_query("all") == Some(b"1");
    if let Some(windows) = call("list_windows", json!({ "all": all })) {
        send_json(&mut request, 200, &windows);
    }
}

pub fn get_window_icon(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    if check_access(info, &mut request, "icon").is_none() {
        return;
    }
    let handle = parse_handle(&get_text(info, "hwnd"));
    let mut png = Vec::new();
    if handle != 0 {
        unsafe { (platform().get_window_icon)(handle, (&raw mut png).cast(), write_bytes) };
    }
    if png.is_empty() {
        return send_status(&mut request, 404, true);
    }
    let headers = [
        ("Content-Type", "image/png"),
        ("Cache-Control", "private, max-age=3600"),
    ];
    request.respond(200, &headers, &png);
}

/// `std::stoi` of a query value, 0 where it throws
fn parse_number(info: &RawRequest, name: &str) -> i32 {
    info.get_query(name)
        .map_or(Some(0), |value| {
            parse_int_prefix(&String::from_utf8_lossy(value))
        })
        .unwrap_or(0)
}

/// What the app says is under this frame-relative pixel
pub fn hit_test_window(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    if check_access(info, &mut request, "hit-test").is_none() {
        return;
    }
    let handle = parse_handle(&get_text(info, "hwnd"));
    let (x, y) = match parse_number_strictly(info, "x") {
        Some(x) => (x, parse_number(info, "y")),
        None => (0, 0),
    };
    let mut hit = Value::Null;
    if handle != 0 {
        let Some(answer) = call("hit_test_window", json!({ "hwnd": handle, "x": x, "y": y }))
        else {
            return;
        };
        hit = answer;
    }
    if hit.is_null() {
        return send_json(&mut request, 404, &json!({ "hit": "none" }));
    }
    send_json(&mut request, 200, &json!({ "hit": hit }));
}

fn parse_number_strictly(info: &RawRequest, name: &str) -> Option<i32> {
    info.get_query(name).map_or(Some(0), |value| {
        parse_int_prefix(&String::from_utf8_lossy(value))
    })
}

pub fn act_on_window(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    let Some(client) = check_access(info, &mut request, "action") else {
        return;
    };
    let handle = parse_handle(&get_text(info, "hwnd"));
    let [x, y, w, h] = ["x", "y", "w", "h"].map(|name| parse_number(info, name));
    let op = get_text(info, "op");
    let Some(window) = call("describe_window", json!({ "hwnd": handle })) else {
        return;
    };
    let trace = format!(
        "Desk trace: client asks {op} of {} ({x},{y} {w}x{h})",
        window.as_str().unwrap_or_default()
    );
    // Moves and resizes come many a second (drags)
    if op == "adopt" || op == "resize" {
        debug!("{trace}");
    } else {
        info!("{trace}");
    }
    let target = json!({ "client": client.uuid, "hwnd": handle, "x": x, "y": y, "w": w, "h": h });
    if handle != 0 && matches!(op.as_str(), "adopt" | "release" | "park") {
        let Some(ok) = call(&format!("desk_{op}"), target) else {
            return;
        };
        let status = if ok == true { 200 } else { 404 };
        return send_json(&mut request, status, &json!({ "status": ok }));
    }
    if handle != 0 && op == "resize" {
        let Some(resized) = call("desk_resize", target.clone()) else {
            return;
        };
        if resized == true {
            return send_json(&mut request, 200, &json!({ "status": true }));
        }
    }
    let mut ok = Value::Null;
    if handle != 0 {
        let mut input = target;
        input["op"] = op.into();
        let Some(answer) = call("act_on_window", input) else {
            return;
        };
        ok = answer;
    }
    if ok.is_null() {
        let body = json!({ "status": false, "error": "hwnd and a valid op are required" });
        return send_json(&mut request, 400, &body);
    }
    let status = if ok == true { 200 } else { 404 };
    send_json(&mut request, status, &json!({ "status": ok }));
}

fn parse_handles(info: &RawRequest, name: &str) -> Vec<u64> {
    get_text(info, name)
        .split(',')
        .map(parse_handle)
        .filter(|handle| *handle != 0)
        .collect()
}

/// The client's desk: `op=open&w&h&fps&dpi` creates (or retunes) its private display and answers
/// with the display to stream; `op=resize` (same arguments) retunes it and the client's running
/// stream follows in place (`resized`: how many streams do; 0: the client reconnects);
/// `op=close` puts every adopted window back and lets the display idle out.
pub fn update_desk(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    let Some(client) = check_access(info, &mut request, "desk") else {
        return;
    };
    let number = |name, fallback| match info.get_query(name) {
        None | Some(b"") => fallback,
        Some(value) => parse_int_prefix(&String::from_utf8_lossy(value)).unwrap_or(fallback),
    };
    let uuid = client.uuid;
    let op = get_text(info, "op");
    let answer = match op.as_str() {
        "open" | "resize" => {
            let options = json!({
                "unfocused_divisor": number("unfocused", 1),
                "skip_covered": number("covered", 0) == 0,
                "atlas_w": number("atlas_w", 0),
                "atlas_h": number("atlas_h", 0),
                "background_qp": number("bgqp", 0),
                "efficient": number("efficient", 0) != 0,
                "quiet_idle": number("quiet", 0) != 0,
                "direct": number("direct", 0) != 0,
            });
            let input = json!({
                "client": uuid,
                "w": number("w", 0),
                "h": number("h", 0),
                "fps": number("fps", 60),
                "dpi": number("dpi", 96),
                "options": options,
            });
            let Some(mut desk) = call("open_desk", input) else {
                return;
            };
            if desk.is_null() {
                let body =
                    json!({ "status": false, "error": "the desk display could not be created" });
                return send_json(&mut request, 503, &body);
            }
            desk["status"] = true.into();
            if op == "resize" {
                // The stream is the client's size (the display's mode may be larger)
                let (w, h) = (number("w", 0) & !1, number("h", 0) & !1);
                let input = json!({ "client": uuid, "w": w, "h": h });
                let Some(resized) = call("resize_desk_streams", input) else {
                    return;
                };
                let followed = if resized == 0 {
                    " (none running: the client reconnects)"
                } else {
                    ""
                };
                info!(
                    "Desk resize: client {uuid} turned to {w}x{h}, {resized} stream(s) follow in place{followed}"
                );
                desk["resized"] = resized;
            }
            Some((200, desk))
        }
        "close" => {
            call("close_desk", json!({ "client": uuid })).map(|_| (200, json!({ "status": true })))
        }
        "order" => {
            let focus = info.get_query("focus") == Some(b"1");
            let Some(foreground) = call("describe_window", json!({ "foreground": true })) else {
                return;
            };
            info!(
                "Desk trace: client order {}{} (foreground {})",
                get_text(info, "hwnds"),
                if focus { " +focus" } else { "" },
                foreground.as_str().unwrap_or_default()
            );
            let input =
                json!({ "client": uuid, "hwnds": parse_handles(info, "hwnds"), "focus": focus });
            call("order_desk", input)
                .map(|ok| (if ok == true { 200 } else { 404 }, json!({ "status": ok })))
        }
        "pin" => {
            let input = json!({
                "client": uuid,
                "front": parse_handles(info, "front"),
                "back": parse_handles(info, "back"),
            });
            call("pin_desk", input)
                .map(|ok| (if ok == true { 200 } else { 404 }, json!({ "status": ok })))
        }
        "get" => call("get_desk", json!({ "client": uuid })).map(|mut desk| {
            if desk.is_null() {
                return (404, json!({ "status": false }));
            }
            desk["status"] = true.into();
            (200, desk)
        }),
        _ => Some((
            400,
            json!({ "status": false, "error": "op must be open, resize, close or get" }),
        )),
    };
    if let Some((status, body)) = answer {
        send_json(&mut request, status, &body);
    }
}

/// Long-poll of everything on the client's desk. With `etag` and `wait` the reply is held back
/// (up to one second) until the layout changes.
pub fn get_desk_layout(info: &RawRequest, mut request: Box<HttpRequest>) {
    let Some(client) = check_access(info, &mut request, "desk layout") else {
        return;
    };
    // Long waits: a client standing by with an empty desk
    let wait = parse_number_strictly(info, "wait").map(|wait| wait.clamp(0, 30000));
    let etag = wait
        .and_then(|_| parse_unsigned(&get_text(info, "etag"), 10))
        .unwrap_or(0);
    let deadline = Instant::now() + Duration::from_millis(wait.unwrap_or(0) as u64);
    let layout = loop {
        let Some(mut layout) = call("get_desk_layout", json!({ "client": client.uuid })) else {
            return;
        };
        if layout["moved"] == true {
            // When the snapshot became true, on the frames' clock: a picture that changed place is
            // drawn there from one of the next compositions on ("delay" in frames overrides it
            // for experiments)
            let frames = parse_double(&get_text(info, "delay"))
                .map_or(0.0, |frames| frames.clamp(0.0, 30.0));
            let fps = layout["fps"].as_f64().unwrap_or(60.0);
            let taken = layout["ts"].as_u64().unwrap_or(0) as u32;
            layout["ts"] = taken.wrapping_add((90000.0 * frames / fps) as u32).into();
        }
        if layout["valid"] != true
            || layout["etag"].as_u64() != Some(etag)
            || Instant::now() >= deadline
        {
            break layout;
        }
        // An empty desk changes when a window is adopted: looked at less often
        let empty = layout["windows"].as_array().is_none_or(Vec::is_empty);
        thread::sleep(Duration::from_millis(if empty { 40 } else { 4 }));
    };
    if layout["valid"] != true {
        return send_json(&mut request, 404, &json!({ "gone": true }));
    }
    let mut out = json!({
        "windows": layout["windows"],
        "etag": layout["etag"].as_u64().unwrap_or(0).to_string(),
        "ts": layout["ts"],
        "cursor": layout["cursor"],
        "atlas_us": layout["atlas_us"],
        "seq": layout["seq"],
        "pointer_lock": layout["pointer_lock"],
        "hard_repacks": layout["hard_repacks"],
        "ghosts": layout["ghosts"],
    });
    if !layout["hold"].is_null() {
        out["hold"] = layout["hold"].clone();
    }
    send_json(&mut request, 200, &out);
}
