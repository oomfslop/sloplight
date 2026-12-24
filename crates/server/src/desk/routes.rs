//! The requests about the host's windows and the client's desk

use std::thread;
use std::time::{Duration, Instant};

use log::{debug, info};
use serde_json::json;

use super::state::{self, Options};
use super::window::Window;
use super::{check_access, get_text, host, layout, platform};
use crate::apps::parse_int_prefix;
use crate::http::{HttpRequest, RawRequest};
use crate::nvhttp::{log_request, send_json, send_status};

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

/// A window handle as the client writes it, none for 0
fn parse_handle(text: &str) -> Option<Window> {
    parse_unsigned(text, 0)
        .map(Window)
        .filter(|window| *window != Window::NONE)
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

pub fn list_windows(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    if check_access(info, &mut request, "list").is_none() {
        return;
    }
    let windows = if info.get_query("all") == Some(b"1") {
        json!({ "all": host::list_all() })
    } else {
        json!({ "windows": host::list() })
    };
    send_json(&mut request, 200, &windows);
}

pub fn get_window_icon(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    if check_access(info, &mut request, "icon").is_none() {
        return;
    }
    let png = parse_handle(&get_text(info, "hwnd")).and_then(host::get_icon_png);
    let Some(png) = png else {
        return send_status(&mut request, 404, true);
    };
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
    let (x, y) = match parse_number_strictly(info, "x") {
        Some(x) => (x, parse_number(info, "y")),
        None => (0, 0),
    };
    let window = parse_handle(&get_text(info, "hwnd")).filter(|window| window.exists());
    let (status, hit) = match window {
        Some(window) => (200, host::hit_test(window, x, y)),
        None => (404, "none"),
    };
    send_json(&mut request, status, &json!({ "hit": hit }));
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
    let window = parse_handle(&get_text(info, "hwnd"));
    let bounds @ [x, y, w, h] = ["x", "y", "w", "h"].map(|name| parse_number(info, name));
    let op = get_text(info, "op");
    let trace = format!(
        "Desk trace: client asks {op} of {} ({x},{y} {w}x{h})",
        window.unwrap_or_default().describe()
    );
    // Moves and resizes come many a second (drags)
    if op == "adopt" || op == "resize" {
        debug!("{trace}");
    } else {
        info!("{trace}");
    }
    let done = window.and_then(|window| match op.as_str() {
        "adopt" => Some(state::adopt(&client.uuid, window, bounds)),
        "release" => Some(state::release(&client.uuid, window)),
        "park" => Some(state::park(&client.uuid, window)),
        "resize" if state::resize(&client.uuid, window, (w, h)) => Some(true),
        op => host::act(window, op, bounds),
    });
    let Some(done) = done else {
        let body = json!({ "status": false, "error": "hwnd and a valid op are required" });
        return send_json(&mut request, 400, &body);
    };
    let status = if done { 200 } else { 404 };
    send_json(&mut request, status, &json!({ "status": done }));
}

fn parse_handles(info: &RawRequest, name: &str) -> Vec<Window> {
    get_text(info, name)
        .split(',')
        .filter_map(parse_handle)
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
    let answer_done = |done: bool| (if done { 200 } else { 404 }, json!({ "status": done }));
    let (status, body) = match op.as_str() {
        "open" | "resize" => {
            let options = Options {
                unfocused_divisor: number("unfocused", 1),
                skip_covered: number("covered", 0) == 0,
                atlas: (number("atlas_w", 0), number("atlas_h", 0)),
                background_qp: number("bgqp", 0),
                efficient: number("efficient", 0) != 0,
                quiet_idle: number("quiet", 0) != 0,
                direct: number("direct", 0) != 0,
            };
            let (w, h) = (number("w", 0), number("h", 0));
            let desk = state::open(&uuid, w, h, number("fps", 60), number("dpi", 96), options);
            let Some(desk) = desk else {
                let body =
                    json!({ "status": false, "error": "the desk display could not be created" });
                return send_json(&mut request, 503, &body);
            };
            let mut body = json!(desk);
            body["status"] = true.into();
            if op == "resize" {
                // The stream is the client's size (the display's mode may be larger)
                let (w, h) = (w & !1, h & !1);
                let resized = unsafe { (platform().resize_streams)(uuid.as_str().into(), w, h) };
                let followed = if resized == 0 {
                    " (none running: the client reconnects)"
                } else {
                    ""
                };
                info!(
                    "Desk resize: client {uuid} turned to {w}x{h}, {resized} stream(s) follow in place{followed}"
                );
                body["resized"] = resized.into();
            }
            (200, body)
        }
        "close" => {
            state::close(&uuid);
            (200, json!({ "status": true }))
        }
        "order" => {
            let focus = info.get_query("focus") == Some(b"1");
            info!(
                "Desk trace: client order {}{} (foreground {})",
                get_text(info, "hwnds"),
                if focus { " +focus" } else { "" },
                Window::get_foreground().describe()
            );
            answer_done(state::order(&uuid, &parse_handles(info, "hwnds"), focus))
        }
        "pin" => {
            let (front, back) = (parse_handles(info, "front"), parse_handles(info, "back"));
            answer_done(state::pin(&uuid, &front, &back))
        }
        "get" => match state::get(&uuid) {
            Some(desk) => {
                let mut body = json!(desk);
                body["status"] = true.into();
                (200, body)
            }
            None => answer_done(false),
        },
        _ => (
            400,
            json!({ "status": false, "error": "op must be open, resize, close or get" }),
        ),
    };
    send_json(&mut request, status, &body);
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
        let Some(mut layout) = layout::get(&client.uuid) else {
            return send_json(&mut request, 404, &json!({ "gone": true }));
        };
        if layout.moved {
            // When the snapshot became true, on the frames' clock: a picture that changed place is
            // drawn there from one of the next compositions on ("delay" in frames overrides it
            // for experiments)
            let frames = parse_double(&get_text(info, "delay"))
                .map_or(0.0, |frames| frames.clamp(0.0, 30.0));
            let fps = state::get(&client.uuid)
                .map(|desk| desk.fps)
                .filter(|fps| *fps > 0)
                .unwrap_or(60);
            let delay = (90000.0 * frames / f64::from(fps)) as u32;
            layout.ts = layout.ts.wrapping_add(delay);
        }
        if layout.etag != etag || Instant::now() >= deadline {
            break layout;
        }
        // An empty desk changes when a window is adopted: looked at less often
        let empty = layout.windows.is_empty();
        thread::sleep(Duration::from_millis(if empty { 40 } else { 4 }));
    };
    send_json(&mut request, 200, &json!(layout));
}
