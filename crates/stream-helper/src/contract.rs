use std::io::{BufRead, Write};
use std::process::ExitCode;

use gamestream::http::NvHttp;
use gamestream::identity::pem_to_der;
use gamestream::{Address, Identity};
use serde::Serialize;

use crate::config::{HelperConfig, WM_WINDOWED};
use crate::session::{self, UserEvent};

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Warnings { warnings: Vec<String> },
    StageStarting { stage: String },
    StageFailed { stage: String, error_code: i32, failing_ports: String },
    ConnectionStarted,
    LaunchError { text: String },
    QuitStarting,
    NetworkPathChanged,
    SessionFinished { port_test_result: i32 },
    TestInput { t_ms: u64 },
    AppWindow(serde_json::Map<String, serde_json::Value>),
}

pub fn emit(event: Event) {
    let mut line = serde_json::to_vec(&event).expect("events serialize");
    line.push(b'\n');
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(&line);
    let _ = out.flush();
}

pub fn run() -> ExitCode {
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() {
        emit(Event::LaunchError { text: "Unable to read helper config".into() });
        return ExitCode::FAILURE;
    }
    let mut config: HelperConfig = match serde_json::from_str(&line) {
        Ok(config) => config,
        Err(e) => {
            emit(Event::LaunchError { text: format!("Invalid helper config: {e}") });
            return ExitCode::FAILURE;
        }
    };
    let identity = &config.identity;
    let Ok(identity) = Identity::from_pem(identity.unique_id.clone(), identity.certificate_pem.clone(), identity.private_key_pem.clone())
    else {
        emit(Event::LaunchError { text: "Invalid client identity in helper config".into() });
        return ExitCode::FAILURE;
    };
    if config.app_window.is_some() {
        // App windows are always plain windows on the client.
        config.settings.window_mode = WM_WINDOWED;
    }
    let Some(server_cert) = pem_to_der(&config.host.server_cert_pem) else {
        emit(Event::LaunchError { text: "The host certificate in the helper config is invalid".into() });
        return ExitCode::FAILURE;
    };
    let host = &config.host;
    let http = NvHttp::new(
        Address::new(host.address.clone(), host.port),
        host.https_port,
        Some(server_cert),
        !host.is_nvidia_server_software,
        identity,
    );
    session::run(config, http);
    ExitCode::SUCCESS
}

// The launcher keeps stdin open in app-window mode and sends one JSON command
// per line; they reach the session through the SDL event queue.
pub fn start_stdin_command_reader() {
    std::thread::spawn(|| {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if let Ok(serde_json::Value::Object(cmd)) = serde_json::from_str(&line) {
                let cmd = Box::into_raw(Box::new(cmd));
                if !session::push_user_event(UserEvent::AppWindowCommand, cmd.cast()) {
                    drop(unsafe { Box::from_raw(cmd) });
                }
            }
        }
        session::request_quit();
    });
}
