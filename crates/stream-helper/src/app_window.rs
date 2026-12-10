//! App-window streaming (desk mode): every host window on the client's desk is
//! a native Mac window of its own; the SDL window is a hidden key window that
//! only carries the keyboard. The windows themselves are deskwm's (Mac windows,
//! mouse input, drags, resizes, stacking and focus); this side talks to the
//! host for it: the layout poller, window ops, hit tests and icons.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use gamestream::http::NvHttp;
use objc2::{AllocAnyThread, MainThreadMarker};
use objc2_app_kit::{NSApplication, NSImage};
use objc2_foundation::NSData;
use sdl3_sys::everything::*;
use serde_json::{Map, Value};

use crate::config::AppWindow;
use crate::contract::{Event, emit};
use crate::input::Input;
use crate::session::{UserEvent, push_user_event, request_quit};

/// A desk session is under way: the renderer draws nothing in the SDL window
/// and draws each desk window's layer instead
pub static DESK_ACTIVE: AtomicBool = AtomicBool::new(false);

enum WindowOp {
    Adopt { hwnd: u64, x: i32, y: i32, w: i32, h: i32 },
    Resize { hwnd: u64, w: i32, h: i32 },
    Other { hwnd: u64, op: String },
    Order { hwnds: String, focus: bool },
}

struct HitTest {
    hwnd: u64,
    x: i32,
    y: i32,
    token: u64,
}

/// Where deskwm's callbacks hand their requests to the host
struct Link {
    window_ops: Sender<WindowOp>,
    hit_tests: Sender<HitTest>,
}

static LINK: Mutex<Option<Link>> = Mutex::new(None);

struct DeskWindow {
    hwnd: u64,
    popup: bool,
    rect: [i32; 4],
    minimized: bool,
}

pub struct Desk {
    http: NvHttp,
    config: AppWindow,
    stream_size: (i32, i32),
    standby: Arc<AtomicBool>,
    stop_polling: Arc<AtomicBool>,
    icons_requested: HashSet<String>,
    windows: Vec<DeskWindow>,
}

fn format_hwnd(hwnd: u64) -> String {
    format!("0x{hwnd:x}")
}

fn parse_hwnd(text: &str) -> u64 {
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).unwrap_or(0),
        None => text.parse().unwrap_or(0),
    }
}

impl Desk {
    /// `window` becomes the hidden key window; the stream is `stream_width` x
    /// `stream_height` host px
    pub fn begin(window: *mut SDL_Window, config: &AppWindow, stream_width: i32, stream_height: i32, http: NvHttp) -> Desk {
        let (window_ops, window_ops_rx) = channel();
        let (hit_tests, hit_tests_rx) = channel();
        *LINK.lock().unwrap() = Some(Link { window_ops, hit_tests });
        let ops_http = http.clone();
        let _ = std::thread::Builder::new().name("desk window ops".into()).spawn(move || send_window_ops(ops_http, window_ops_rx));
        let hit_test_http = http.clone();
        let _ = std::thread::Builder::new().name("desk hit tests".into()).spawn(move || answer_hit_tests(hit_test_http, hit_tests_rx));
        if !config.desk {
            warn!("app_window.desk=false is no longer supported; app windows are desk sessions");
        }

        let ns_window = unsafe { SDL_GetPointerProperty(SDL_GetWindowProperties(window), SDL_PROP_WINDOW_COCOA_WINDOW_POINTER, std::ptr::null_mut()) };
        if !ns_window.is_null() {
            DESK_ACTIVE.store(true, Ordering::Relaxed);
            let [x, y, w, h] = config.screen.unwrap_or_default();
            let callbacks = deskwm::Callbacks {
                ctx: std::ptr::null_mut(),
                window_op: Some(on_window_op),
                order: Some(on_order),
                hittest: Some(on_hit_test),
                event: Some(on_event),
                log: Some(on_log),
                redraw: Some(on_redraw),
            };
            // (0 without the launcher's value: deskwm takes the screen's backing scale)
            unsafe {
                deskwm::deskwm_begin(ns_window, x as f64, y as f64, w as f64, h as f64, config.points_per_px, stream_width, stream_height, callbacks)
            };
        }
        set_app_icon(&config.icon_png_base64);

        let desk = Desk {
            http,
            config: config.clone(),
            stream_size: (stream_width, stream_height),
            standby: Arc::new(AtomicBool::new(config.standby)),
            stop_polling: Arc::new(AtomicBool::new(false)),
            icons_requested: HashSet::new(),
            windows: Vec::new(),
        };
        let (http, stop, standby) = (desk.http.clone(), desk.stop_polling.clone(), desk.standby.clone());
        let _ = std::thread::Builder::new().name("desk layout poller".into()).spawn(move || poll_layout(http, stop, standby));
        desk
    }

    pub fn handle_command(&mut self, cmd: &Map<String, Value>, input: &mut Input) {
        let get_str = |key| cmd.get(key).and_then(Value::as_str).unwrap_or_default();
        match get_str("cmd") {
            // focus: a window the user launched, focused here once it shows up
            // (it may come before the desk does); the rest are test hooks the
            // desk windows do as the user would
            "focus" | "frame" | "front" | "tile" | "liveresize" | "drag" | "scroll" | "click" | "nsclick" | "mousedrag" | "relmove" | "hover" => {
                let json = CString::new(Value::Object(cmd.clone()).to_string()).unwrap_or_default();
                unsafe { deskwm::deskwm_command(json.as_ptr()) };
            }
            "standby" => self.standby.store(cmd.get("on").and_then(Value::as_bool).unwrap_or(false), Ordering::Relaxed),
            "layout" => self.handle_layout(cmd),
            "icon" => {
                let png = base64::engine::general_purpose::STANDARD.decode(get_str("png_base64")).unwrap_or_default();
                set_window_icon(get_str("key"), &png);
            }
            // Test hook: the next decoded frame (the atlas) to a PNG
            "dumpframe" => crate::video::dump_next_desk_frame(get_str("path")),
            // Test hook: the sync a focus change does
            "clipsync" => input.sync_clipboard(get_str("to") == "host"),
            "close" => request_quit(),
            _ => {}
        }
    }

    /// The windows themselves are deskwm's (the poller hands it every layout);
    /// here: icons, and new windows outside the mirrored screen
    fn handle_layout(&mut self, layout: &Map<String, Value>) {
        let (stream_width, stream_height) = self.stream_size;
        let mut windows = Vec::new();
        for o in layout.get("windows").and_then(Value::as_array).into_iter().flatten() {
            let get_str = |key| o.get(key).and_then(Value::as_str).unwrap_or_default();
            let Some(rect) = o.get("rect").and_then(Value::as_array).filter(|r| r.len() == 4) else { continue };
            let rect: [i32; 4] = std::array::from_fn(|i| rect[i].as_i64().unwrap_or(0) as i32);
            let window = DeskWindow {
                hwnd: parse_hwnd(get_str("hwnd")),
                popup: !matches!(get_str("kind"), "window" | "dialog"),
                rect,
                minimized: get_str("state") == "minimized",
            };
            if window.hwnd == 0 || rect[2] <= 0 || rect[3] <= 0 {
                continue;
            }
            if window.popup && rect[2] as i64 * rect[3] as i64 >= stream_width as i64 * stream_height as i64 * 6 / 10 {
                // A full-screen transparent overlay (WinUI light-dismiss layer
                // behind a context menu): its content shows in the windows under
                // it, and a window of its own would cover the whole screen.
                continue;
            }
            let icon = get_str("icon");
            if !icon.is_empty() && self.icons_requested.insert(icon.to_string()) {
                let (http, hwnd, key) = (self.http.clone(), window.hwnd, icon.to_string());
                std::thread::spawn(move || {
                    if let Ok(png) = http.get_window_icon(&format_hwnd(hwnd))
                        && !png.is_empty()
                    {
                        set_window_icon(&key, &png);
                    }
                });
            }
            windows.push(window);
        }
        if windows.len() != self.windows.len() {
            info!("Desk layout: {} windows", windows.len());
        }
        // The desk is usually larger than the screen it mirrors (the driver's
        // mode catalog), and Windows centres new dialogs on the whole desk: pull
        // a window that appears outside the mirrored area into it, once.
        let scale = self.get_scale();
        let [_, _, screen_w, screen_h] = self.config.screen.unwrap_or_default();
        let (sw, sh) = ((screen_w as f64 / scale) as i32, (screen_h as f64 / scale) as i32);
        for w in &windows {
            if w.popup || w.minimized || sw <= 0 || sh <= 0 || self.windows.iter().any(|old| old.hwnd == w.hwnd) {
                continue;
            }
            let [wx, wy, ww, wh] = w.rect;
            let x = wx.clamp(0, (sw - ww).max(0));
            let y = wy.clamp(0, (sh - wh).max(0));
            if (x, y) != (wx, wy) {
                info!("Desk: pulling new window 0x{:x} from {wx},{wy} to {x},{y} (screen {sw}x{sh} px)", w.hwnd);
                send_window_op(WindowOp::Adopt { hwnd: w.hwnd, x, y, w: 0, h: 0 });
            }
        }
        self.windows = windows;
    }

    /// Mac points per host px
    fn get_scale(&self) -> f64 {
        let s = deskwm::deskwm_points_per_px();
        if s > 0.0 {
            return s;
        }
        if self.config.points_per_px > 0.0 { self.config.points_per_px } else { 96.0 / self.config.dpi.max(48) as f64 }
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.stop_polling.store(true, Ordering::Relaxed);
        LINK.lock().unwrap().take();
        deskwm::deskwm_end();
        DESK_ACTIVE.store(false, Ordering::Relaxed);
    }
}

/// The process icon (Dock, Cmd-Tab)
fn set_app_icon(png_base64: &str) {
    let Ok(png) = base64::engine::general_purpose::STANDARD.decode(png_base64) else { return };
    let Some(mtm) = MainThreadMarker::new().filter(|_| !png.is_empty()) else { return };
    if let Some(image) = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(&png)) {
        unsafe { NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image)) };
    }
}

fn set_window_icon(key: &str, png: &[u8]) {
    if let Ok(key) = CString::new(key) {
        unsafe { deskwm::deskwm_set_icon(key.as_ptr(), png.as_ptr(), png.len()) };
    }
}

fn send_window_op(op: WindowOp) {
    if let Some(link) = LINK.lock().unwrap().as_ref() {
        let _ = link.window_ops.send(op);
    }
}

// Window ops go to the host off the main thread: a slow host must not stall
// rendering and input. Moves and resizes queued meanwhile are sent once each.
fn send_window_ops(mut http: NvHttp, ops: Receiver<WindowOp>) {
    http.set_keep_alive();
    while let Ok(first) = ops.recv() {
        let (mut moves, mut resizes, mut others) = (HashMap::new(), HashMap::new(), Vec::new());
        for op in std::iter::once(first).chain(ops.try_iter()) {
            match op {
                WindowOp::Adopt { hwnd, x, y, w, h } => {
                    moves.insert(hwnd, (x, y, w, h));
                    if w > 0 && h > 0 {
                        // The frame carries the size
                        resizes.remove(&hwnd);
                    }
                }
                WindowOp::Resize { hwnd, w, h } => {
                    resizes.insert(hwnd, (w, h));
                }
                op => others.push(op),
            }
        }
        for (hwnd, (w, h)) in resizes {
            let _ = http.window_action(&format_hwnd(hwnd), "resize", 0, 0, w, h);
        }
        for (hwnd, (x, y, w, h)) in moves {
            let _ = http.window_action(&format_hwnd(hwnd), "adopt", x, y, w, h);
        }
        for op in others {
            match op {
                WindowOp::Order { hwnds, focus } => {
                    if http.order_desk(&hwnds, focus).is_err() {
                        warn!("Desk: order failed");
                    }
                }
                WindowOp::Other { hwnd, op } => {
                    if http.window_action(&format_hwnd(hwnd), &op, 0, 0, 0, 0).is_err() {
                        warn!("Desk: {op} of 0x{hwnd:x} failed");
                    }
                }
                _ => {}
            }
        }
    }
}

// What the host says is under a point of a window's title bar (its own hit
// test: tabs, custom title bars, caption buttons), answered to deskwm
fn answer_hit_tests(mut http: NvHttp, queries: Receiver<HitTest>) {
    http.set_keep_alive();
    let debug_input = std::env::var_os("DESKWM_DEBUG_INPUT").is_some();
    while let Ok(q) = queries.recv() {
        let start = Instant::now();
        // The host did not answer in time: a click
        let hit = http.hit_test_window(&format_hwnd(q.hwnd), q.x, q.y).unwrap_or_else(|_| "client".into());
        if debug_input {
            info!("Desk hit test {hit} in {} ms", start.elapsed().as_millis());
        }
        let hit = CString::new(hit).unwrap_or_default();
        unsafe { deskwm::deskwm_hittest_result(q.token, hit.as_ptr()) };
    }
}

// Long-polls the desk's layout from the host and hands each change to deskwm
// and to the main loop as a "layout" command
fn poll_layout(mut http: NvHttp, stop: Arc<AtomicBool>, standby: Arc<AtomicBool>) {
    // The connection stays open between polls: the next poll is waiting on the
    // host as soon as one returns, so a change arrives in half a round trip
    http.set_keep_alive();
    let (mut etag, mut failures, mut had_windows, mut empty, mut empty_since) = (0u64, 0, false, true, None::<Instant>);
    while !stop.load(Ordering::Relaxed) {
        // An empty desk (standing by) changes when a window comes: the host
        // answers then, so the poll can wait long
        let wait_ms = if empty && standby.load(Ordering::Relaxed) { 25000 } else { 1000 };
        let body = match http.get_desk_layout(etag, wait_ms) {
            Ok(body) => {
                failures = 0;
                body
            }
            Err(e) => {
                warn!("Desk layout: {e}");
                failures += 1;
                if failures > 20 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
        };
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let mut layout = match serde_json::from_str(&body) {
            Ok(Value::Object(layout)) if !layout.contains_key("gone") => layout,
            _ => {
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
        };
        // Every window gone (closed on the host or here): the stream is over
        empty = layout.get("windows").and_then(Value::as_array).is_none_or(Vec::is_empty);
        if !empty {
            had_windows = true;
            empty_since = None;
        } else if standby.load(Ordering::Relaxed) {
            empty_since = None;
        } else if had_windows && empty_since.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(3) {
            info!("Desk: no windows left; ending the stream");
            request_quit();
            break;
        }
        let new_etag = layout.get("etag").and_then(Value::as_str).and_then(|e| e.parse().ok()).unwrap_or(0);
        if new_etag == etag {
            continue;
        }
        etag = new_etag;
        unsafe { deskwm::deskwm_layout(body.as_ptr().cast(), body.len()) };
        layout.insert("cmd".into(), "layout".into());
        let layout = Box::into_raw(Box::new(layout));
        if !push_user_event(UserEvent::AppWindowCommand, layout.cast()) {
            drop(unsafe { Box::from_raw(layout) });
        }
    }
}

extern "C" fn on_window_op(_: *mut c_void, hwnd: u64, op: *const c_char, x: i32, y: i32, w: i32, h: i32) {
    let op = unsafe { CStr::from_ptr(op) }.to_string_lossy().into_owned();
    if op == "adopt" || op == "resize" {
        info!("Desk send {op} 0x{hwnd:x} {x},{y} {w}x{h}");
    }
    send_window_op(match op.as_str() {
        "adopt" => WindowOp::Adopt { hwnd, x, y, w, h },
        "resize" => WindowOp::Resize { hwnd, w, h },
        _ => WindowOp::Other { hwnd, op },
    });
}

extern "C" fn on_order(_: *mut c_void, hwnds: *const u64, count: usize, focus: bool) {
    let hwnds = if hwnds.is_null() { &[][..] } else { unsafe { std::slice::from_raw_parts(hwnds, count) } };
    let hwnds = hwnds.iter().map(|&h| format_hwnd(h)).collect::<Vec<_>>().join(",");
    send_window_op(WindowOp::Order { hwnds, focus });
}

extern "C" fn on_hit_test(_: *mut c_void, hwnd: u64, x: i32, y: i32, token: u64) {
    if let Some(link) = LINK.lock().unwrap().as_ref() {
        let _ = link.hit_tests.send(HitTest { hwnd, x, y, token });
    }
}

extern "C" fn on_event(_: *mut c_void, json: *const c_char) {
    if let Ok(Value::Object(event)) = serde_json::from_slice(unsafe { CStr::from_ptr(json) }.to_bytes()) {
        emit(Event::AppWindow(event));
    }
}

extern "C" fn on_log(_: *mut c_void, level: i32, message: *const c_char) {
    let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    match level {
        2.. => error!("{message}"),
        1 => warn!("{message}"),
        _ => info!("{message}"),
    }
}

// Main thread, live resizes: the window again from the latest frame, with its new size
extern "C" fn on_redraw(_: *mut c_void, hwnd: u64) {
    crate::video::redraw_desk_window(hwnd);
}
