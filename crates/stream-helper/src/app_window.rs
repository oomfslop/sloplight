use serde_json::{Map, Value};

use crate::session::request_quit;

pub fn handle_command(cmd: &Map<String, Value>) {
    match cmd.get("cmd").and_then(Value::as_str).unwrap_or_default() {
        "close" => request_quit(),
        // ponytail: desk windows (deskwm), layout, icons, focus, standby and test hooks not ported yet
        kind => info!("App window command not supported yet: {kind}"),
    }
}
