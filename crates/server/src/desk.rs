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

#[cfg(windows)]
use base64::Engine;
use log::info;
#[cfg(windows)]
use serde_json::Map;
use serde_json::{Value, json};

use crate::clients::Client;
use crate::http::{HttpRequest, RawRequest};
#[cfg(windows)]
use crate::launcher;
use crate::nvhttp::{get_identity, log_request, send_json, send_status};

#[cfg(windows)]
pub use ffi::platform;
#[cfg(windows)]
pub use hold::{get_background_cells, hold_frame};
#[cfg(windows)]
pub use layout::is_standing_by;
#[cfg(windows)]
pub use routes::{
    act_on_window, get_desk_layout, get_window_icon, hit_test_window, list_windows, update_desk,
};
#[cfg(windows)]
pub use state::{
    EnteredDesktop, POINTER_SHIFT, end_session, enter_input_desktop, get_input_origin, get_options,
    start_session,
};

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

#[cfg(windows)]
fn get_text(info: &RawRequest, name: &str) -> String {
    String::from_utf8_lossy(info.get_query(name).unwrap_or_default()).into_owned()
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
#[cfg(windows)]
pub fn list_launchables(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    if check_access(info, &mut request, "launcher").is_none() {
        return;
    }
    let list = launcher::list(info.get_query("refresh") == Some(b"1"));
    let status = if list["status"] == true { 200 } else { 503 };
    send_json(&mut request, status, &list);
}

/// Icons of the launcher's apps, keys=k1,k2,..: {"key": "<PNG, base64>"}
#[cfg(windows)]
pub fn get_launchable_icons(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    if check_access(info, &mut request, "launcher icons").is_none() {
        return;
    }
    let icons: Map<String, Value> = get_text(info, "keys")
        .split(',')
        .filter_map(|key| {
            let png = launcher::get_icon(key)?;
            let encoded = base64::engine::general_purpose::STANDARD.encode(png);
            Some((key.into(), encoded.into()))
        })
        .collect();
    send_json(&mut request, 200, &Value::Object(icons));
}

fn describe_result(result: Result<(), String>) -> Value {
    match result {
        Ok(()) => json!({ "status": true }),
        Err(error) => json!({ "status": false, "error": error }),
    }
}

/// Launches an app of the list (id=) or a command line (command=) as the user
#[cfg(windows)]
pub fn launch(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    if check_access(info, &mut request, "launch").is_none() {
        return;
    }
    let result = launcher::launch(&get_text(info, "id"), &get_text(info, "command"));
    let status = if result.is_ok() { 200 } else { 400 };
    send_json(&mut request, status, &describe_result(result));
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
    let result = Err("not supported on this platform".to_owned());
    send_json(&mut request, 200, &describe_result(result));
}

#[cfg(not(windows))]
pub fn refuse(info: &RawRequest, mut request: Box<HttpRequest>) {
    log_request(info);
    check_access(info, &mut request, "request");
}
