//! App-window streaming: the host's windows, the client's desk of adopted windows, the app
//! launcher and the keyboard language. Gated by the per-device app-window grant.

#[cfg(windows)]
mod atlas;
#[cfg(windows)]
mod display;
#[cfg(windows)]
mod ffi;
#[cfg(windows)]
mod hold;
#[cfg(windows)]
mod host;
#[cfg(windows)]
mod layout;
#[cfg(windows)]
mod paint;
#[cfg(windows)]
mod pins;
#[cfg(windows)]
mod routes;
#[cfg(windows)]
mod state;
#[cfg(windows)]
mod tweaks;
#[cfg(windows)]
mod window;

use base64::Engine;
use log::{error, info};
use serde_json::{Map, Value, json};

use crate::api::call_json;
use crate::apps_api::write_bytes;
use crate::clients::Client;
use crate::http::{HttpRequest, RawRequest};
use crate::nvhttp::{self, get_identity, log_request, send_json, send_status};

#[cfg(windows)]
pub use ffi::platform;
#[cfg(windows)]
pub use hold::get_background_cells;
#[cfg(windows)]
pub use routes::{
    act_on_window, get_desk_layout, get_window_icon, hit_test_window, list_windows, update_desk,
};
#[cfg(windows)]
pub use state::{POINTER_SHIFT, get_options};

/// The display of the client's open desk and the one its sessions capture
pub fn get_displays(client: &str) -> Option<(String, String)> {
    #[cfg(windows)]
    return state::get(client).map(|desk| {
        let capture = if desk.capture.is_empty() {
            desk.display.clone()
        } else {
            desk.capture
        };
        (desk.display, capture)
    });
    #[cfg(not(windows))]
    {
        let _ = client;
        None
    }
}

fn get_text(info: &RawRequest, name: &str) -> String {
    String::from_utf8_lossy(info.get_query(name).unwrap_or_default()).into_owned()
}

/// A query of the launcher and keyboard language platform; on failure the request goes unanswered
fn call(name: &str, mut input: Value) -> Option<Value> {
    input["call"] = name.into();
    call_json(nvhttp::platform().desk, &input)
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
    if !cfg!(windows) {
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
            let get = nvhttp::platform().get_launchable_icon;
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
    #[cfg(windows)]
    let result = crate::keyboard_language::set(&get_text(info, "lang"));
    #[cfg(not(windows))]
    let result: Result<(), _> = Err("not supported on this platform");
    let result = match result {
        Ok(()) => json!({ "status": true }),
        Err(e) => json!({ "error": e, "status": false }),
    };
    send_json(&mut request, 200, &result);
}

#[cfg(not(windows))]
pub fn refuse(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    check_access(info, &mut request, "request");
}
