//! Sleep for paired clients with the sleep grant, only while nothing streams. A capabilities
//! query hands out a short-lived token that the sleep request must bring back.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use log::warn;
use serde_json::{Map, Value, json};

use crate::http::{Callback, HttpRequest, RawHeader, RawRequest};
use crate::nvhttp::{get_identity, render_xml};
use crate::streams::run_idle;

const TOKEN_LIFETIME: Duration = Duration::from_secs(30);

/// Each client's token and when it expires
static TOKENS: LazyLock<Mutex<HashMap<String, (String, Instant)>>> = LazyLock::new(Mutex::default);

#[derive(Default)]
struct Answer<'a> {
    status: u16,
    message: &'a str,
    supported: bool,
    allowed: bool,
    token: String,
}

#[cfg(windows)]
pub fn can_sleep() -> bool {
    use windows::Win32::System::Power::{GetPwrCapabilities, SYSTEM_POWER_CAPABILITIES};
    let mut caps = SYSTEM_POWER_CAPABILITIES::default();
    let is_known = unsafe { GetPwrCapabilities(&mut caps) };
    is_known && (caps.SystemS1 || caps.SystemS2 || caps.SystemS3 || caps.AoAc)
}

/// Linux's machine host would need an operation of the privileged broker for it: a shell command
/// or a prompt for elevation can't stand in
#[cfg(not(windows))]
pub fn can_sleep() -> bool {
    false
}

/// Sleeps, never hibernates, and returns after the resume. The system may still refuse.
#[cfg(windows)]
fn suspend() -> bool {
    use windows::Win32::System::Power::SetSuspendState;
    use windows::core::w;
    can_sleep()
        && crate::win::run_privileged(w!("SeShutdownPrivilege"), || unsafe {
            SetSuspendState(false, false, false)
        }) == Some(true)
}

#[cfg(not(windows))]
fn suspend() -> bool {
    false
}

/// Answers, and for an accepted request returns whether the response got out
fn respond(request: &mut HttpRequest, answer: &Answer) -> bool {
    let mut root = Map::new();
    root.insert(
        "<xmlattr>".into(),
        json!({ "status_code": answer.status, "status_message": answer.message }),
    );
    let flag = |value: bool| Value::from(value as i32);
    root.insert("PowerActionVersion".into(), 1.into());
    root.insert("SleepSupported".into(), flag(answer.supported));
    root.insert("SleepAllowed".into(), flag(answer.allowed));
    root.insert("SleepAvailable".into(), flag(!answer.token.is_empty()));
    root.insert("SleepActiveSessionPolicy".into(), "idle-only".into());
    root.insert("SleepToken".into(), answer.token.as_str().into());
    root.insert(
        "SleepTokenLifetimeSeconds".into(),
        TOKEN_LIFETIME.as_secs().into(),
    );
    root.insert("SleepAccepted".into(), flag(answer.status == 202));
    let body = render_xml(&Map::from_iter([("root".into(), Value::Object(root))]));
    let length = body.len().to_string();
    // Bounded explicitly, so clients finish on the flushed bytes without waiting for the end of
    // the connection
    let headers = [
        ("Content-Type", "application/xml"),
        ("Cache-Control", "no-store"),
        ("Connection", "close"),
        ("Content-Length", length.as_str()),
    ]
    .map(|(name, value)| RawHeader {
        name: name.into(),
        value: value.into(),
    });
    let accepted = answer.status == 202;
    let (sent, flushed) = mpsc::channel();
    let callback = Callback::from_fn(move |ok| {
        let _ = sent.send(ok);
    });
    request.write(
        answer.status,
        &headers,
        true,
        body.as_bytes(),
        !accepted,
        callback,
    );
    // A timeout or failed write must never lead to a suspend later
    !accepted || flushed.recv_timeout(Duration::from_secs(2)) == Ok(true)
}

pub fn get_capabilities(info: &RawRequest, mut request: Box<HttpRequest>) {
    let Some(client) = get_identity(info) else {
        let answer = Answer {
            status: 401,
            message: "A paired TLS client identity is required",
            ..Answer::default()
        };
        respond(&mut request, &answer);
        return;
    };
    let mut answer = Answer {
        status: 200,
        supported: can_sleep(),
        allowed: client.allow_sleep,
        ..Answer::default()
    };
    if answer.supported && answer.allowed {
        run_idle(false, || {
            let mut tokens = TOKENS.lock().unwrap_or_else(PoisonError::into_inner);
            tokens.retain(|_, (_, expires)| *expires > Instant::now());
            if !tokens.contains_key(&client.uuid) && tokens.len() >= 256 {
                return;
            }
            let token: String = rand::random::<[u8; 32]>()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            tokens.insert(
                client.uuid.clone(),
                (token.clone(), Instant::now() + TOKEN_LIFETIME),
            );
            answer.token = token;
        });
    }
    respond(&mut request, &answer);
}

fn refuse(request: &mut HttpRequest, status: u16, message: &str) {
    respond(
        request,
        &Answer {
            status,
            message,
            ..Answer::default()
        },
    );
}

pub fn sleep(info: &RawRequest, mut request: Box<HttpRequest>) {
    let token = info.get_query("token").unwrap_or_default();
    let shaped = info.get_query_pairs().count() == 1
        && info.get_query("token").is_some()
        && info.body().is_empty()
        && info.get_header("Origin").is_none();
    if !shaped || token.len() != 64 || !token.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    {
        let message =
            "Expected one sleep token and an empty body; browser origins are not accepted";
        return refuse(&mut request, 400, message);
    }
    let Some(client) = get_identity(info) else {
        return refuse(
            &mut request,
            401,
            "A paired TLS client identity is required",
        );
    };
    if !client.allow_sleep {
        return refuse(
            &mut request,
            403,
            "Sleep control is disabled for this paired client",
        );
    }
    if !can_sleep() {
        return refuse(
            &mut request,
            501,
            "Native sleep control is unavailable on this host",
        );
    }
    // The gate spans the response and the suspend: a racing launch can't publish a stream
    // between the idle check and the suspend
    let ran = run_idle(false, || {
        {
            let mut tokens = TOKENS.lock().unwrap_or_else(PoisonError::into_inner);
            let valid = tokens.get(&client.uuid).is_some_and(|(value, expires)| {
                *expires > Instant::now() && value.as_bytes() == token
            });
            if !valid {
                let message = "Sleep token expired or already used; confirm the action again";
                return refuse(&mut request, 409, message);
            }
            // Consumed before the acceptance is out: a replay after wake can't suspend again
            tokens.remove(&client.uuid);
        }
        let accepted = Answer {
            status: 202,
            message: "Sleep request accepted; native completion is not confirmed",
            ..Answer::default()
        };
        if !respond(&mut request, &accepted) {
            warn!(
                "Sleep request was not executed because its acceptance response could not be flushed."
            );
            return;
        }
        let authorized = get_identity(info).is_some_and(|client| client.allow_sleep);
        if !authorized || !suspend() {
            warn!(
                "Sleep request was accepted but native sleep failed or client authorization was revoked before invocation."
            );
        }
    });
    if !ran {
        refuse(
            &mut request,
            409,
            "End all applications and sessions before requesting sleep",
        );
    }
}
