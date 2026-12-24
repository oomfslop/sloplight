//! Screens that the user shares through the desktop portal

use std::collections::HashMap;
use std::fs;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use log::{debug, error, info, warn};
use zbus::blocking::{Connection, Proxy, connection};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use super::pipewire::{Depth, Request, Source};
use super::wayland::get_monitors;
use super::{Config, Geometry};
use crate::config;

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SCREEN_CAST: &str = "org.freedesktop.portal.ScreenCast";
const REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";

type Results = HashMap<String, OwnedValue>;
type Options = HashMap<&'static str, Value<'static>>;

/// Lets the portal share the same screens again without a question
static RESTORE_TOKEN: Mutex<String> = Mutex::new(String::new());

/// Off once a compositor turned out to not support it
static NEGOTIATES_MAX_RATE: AtomicBool = AtomicBool::new(true);

fn get_token_path() -> PathBuf {
    PathBuf::from(config::get_appdata()).join("portal_token")
}

fn load_restore_token() {
    let Ok(contents) = fs::read_to_string(get_token_path()) else {
        return;
    };
    let token = contents.lines().next().unwrap_or_default();
    if !token.is_empty() {
        info!("[portalgrab] Loaded portal restore token from disk");
    }
    *RESTORE_TOKEN.lock().unwrap_or_else(PoisonError::into_inner) = token.to_owned();
}

fn save_restore_token(token: &str) {
    let mut saved = RESTORE_TOKEN.lock().unwrap_or_else(PoisonError::into_inner);
    if token.is_empty() || *saved == token {
        return;
    }
    *saved = token.to_owned();
    match fs::write(get_token_path(), token) {
        Ok(()) => info!("[portalgrab] Saved portal restore token to disk"),
        Err(e) => warn!("[portalgrab] Failed to save portal restore token: {e}"),
    }
}

struct Shared {
    node: u32,
    geometry: Geometry,
    monitor: String,
}

impl Shared {
    fn get_name(&self) -> String {
        if !self.monitor.is_empty() {
            return self.monitor.clone();
        }
        let Geometry {
            offset_x,
            offset_y,
            width,
            height,
            ..
        } = self.geometry;
        format!("position-{offset_x}x{offset_y}-resolution-{width}x{height}")
    }
}

/// A portal session, which its streams end with
pub(super) struct Portal {
    connection: Connection,
    session: Option<OwnedObjectPath>,
}

impl Drop for Portal {
    fn drop(&mut self) {
        self.close();
    }
}

impl Portal {
    pub(super) fn connect() -> zbus::Result<Self> {
        load_restore_token();
        let connection = connection::Builder::session()?
            .method_timeout(Duration::from_secs(25))
            .build()?;
        Ok(Self {
            connection,
            session: None,
        })
    }

    fn close(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        let interface = Some("org.freedesktop.portal.Session");
        match self
            .connection
            .call_method(Some(PORTAL), &session, interface, "Close", &())
        {
            Ok(_) => debug!("[portalgrab] Explicitly closed portal session: {session}"),
            Err(e) => warn!("[portalgrab] Failed to explicitly close portal session: {e}"),
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        self.connection
            .call_method(
                Some(PORTAL),
                session,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.freedesktop.portal.Session", "version"),
            )
            .inspect_err(|e| debug!("[portalgrab] Session closed as check failed: {e}"))
            .is_err()
    }

    /// False if it isn't negotiated anymore
    pub(super) fn stop_negotiating_max_rate() -> bool {
        NEGOTIATES_MAX_RATE.swap(false, Ordering::Relaxed)
    }

    /// Calls a method that answers with a signal, possibly after the user did
    fn request<B>(
        &self,
        interface: &str,
        method: &str,
        mut options: Options,
        build: impl FnOnce(Options) -> B,
    ) -> Option<Results>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let token = format!("Sunshine{}", COUNT.fetch_add(1, Ordering::Relaxed) + 1);
        options.insert("handle_token", token.clone().into());
        let result = (|| {
            let sender = self
                .connection
                .unique_name()
                .map(|name| name.replace('.', "_"));
            let sender = sender.unwrap_or_default();
            let path = format!(
                "{PORTAL_PATH}/request/{}/{token}",
                sender.trim_start_matches(':')
            );
            let listen = |path: String| {
                Proxy::new(
                    &self.connection,
                    PORTAL,
                    path,
                    "org.freedesktop.portal.Request",
                )?
                .receive_signal("Response")
            };
            // Before the call, as the answer may come at once
            let mut responses = listen(path.clone())?;
            let reply = self.connection.call_method(
                Some(PORTAL),
                PORTAL_PATH,
                Some(interface),
                method,
                &build(options),
            )?;
            let actual: OwnedObjectPath = reply.body().deserialize()?;
            // Old portals choose the path themselves
            if actual.as_str() != path {
                responses = listen(actual.to_string())?;
            }
            responses
                .next()
                .map(|response| response.body().deserialize())
                .transpose()
        })();
        let name = interface.rsplit('.').next().unwrap_or(interface);
        let (code, results): (u32, Results) = match result {
            Ok(Some(response)) => response,
            Ok(None) => {
                error!("[portalgrab] {name} {method}: no response received");
                return None;
            }
            Err(e) => {
                error!("[portalgrab] {name} {method} failed: {e}");
                return None;
            }
        };
        debug!("[portalgrab] {name} {method} response_code: {code}");
        if code != 0 {
            error!("[portalgrab] {name} {method} failed with response code: {code}");
            return None;
        }
        Some(results)
    }

    fn create_session(&mut self, interface: &str) -> Option<()> {
        self.close();
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let token = format!("Sunshine{}", COUNT.fetch_add(1, Ordering::Relaxed) + 1);
        let options = HashMap::from([("session_handle_token", token.into())]);
        let results = self.request(interface, "CreateSession", options, |options| (options,))?;
        // A string by mistake, which the portals can't fix anymore
        let handle = results
            .get("session_handle")
            .and_then(|handle| match &**handle {
                Value::Str(handle) => OwnedObjectPath::try_from(handle.as_str()).ok(),
                Value::ObjectPath(handle) => Some(handle.clone().into()),
                Value::Value(handle) => handle
                    .downcast_ref::<&str>()
                    .ok()
                    .and_then(|handle| handle.try_into().ok()),
                _ => None,
            });
        if handle.is_none() {
            error!("[portalgrab] CreateSession: session_handle not found in response");
        }
        let handle = handle?;
        debug!("[portalgrab] CreateSession: got session handle: {handle}");
        self.session = Some(handle);
        Some(())
    }

    fn select(
        &self,
        interface: &str,
        method: &str,
        mut options: Options,
        persists: bool,
    ) -> Option<()> {
        let session = self.session.as_ref()?;
        if persists {
            // Until the user revokes it
            options.insert("persist_mode", 2u32.into());
            let token = RESTORE_TOKEN
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if !token.is_empty() {
                options.insert("restore_token", token.into());
            }
        }
        self.request(interface, method, options, |options| (session, options))
            .map(drop)
    }

    fn select_sources(&self, persists: bool) -> Option<()> {
        // Monitors, with the cursor in the image
        let options = HashMap::from([
            ("types", 1u32.into()),
            ("cursor_mode", 2u32.into()),
            ("multiple", true.into()),
        ]);
        self.select(SCREEN_CAST, "SelectSources", options, persists)
    }

    /// Has the portal type text and move the pointer too, which not every portal can
    fn create_remote_desktop(&mut self) -> Option<()> {
        self.create_session(REMOTE_DESKTOP)?;
        // Keyboard, pointer and touchscreen
        let options = HashMap::from([("types", 7u32.into())]);
        if self
            .select(REMOTE_DESKTOP, "SelectDevices", options, true)
            .is_none()
        {
            warn!(
                "[portalgrab] RemoteDesktop.SelectDevices failed, falling back to ScreenCast-only mode"
            );
            return None;
        }
        if self.select_sources(false).is_none() {
            warn!(
                "[portalgrab] ScreenCast.SelectSources failed with RemoteDesktop session, trying ScreenCast-only mode"
            );
            return None;
        }
        Some(())
    }

    /// Asks for the screens to share, from left to right
    fn share(&mut self) -> Option<Vec<Shared>> {
        let interface = if self.create_remote_desktop().is_some() {
            REMOTE_DESKTOP
        } else {
            self.create_session(SCREEN_CAST)?;
            self.select_sources(true)?;
            SCREEN_CAST
        };
        let session = self.session.as_ref()?;
        let mut results = self.request(interface, "Start", HashMap::new(), |options| {
            (session, "", options)
        })?;
        let streams = results
            .remove("streams")
            .and_then(|streams| Vec::<(u32, Results)>::try_from(streams).ok());
        let Some(streams) = streams else {
            error!("[portalgrab] Start: no streams in response");
            return None;
        };
        if let Some(token) = results
            .remove("restore_token")
            .and_then(|token| token.try_into().ok())
        {
            let token: String = token;
            save_restore_token(&token);
        }

        let monitors = get_monitors();
        let mut shared = Vec::new();
        for (node, mut properties) in streams {
            let mut get_pair = |name: &str| {
                properties
                    .remove(name)
                    .and_then(|pair| <(i32, i32)>::try_from(pair).ok())
            };
            let Some((width, height)) = get_pair("size") else {
                warn!(
                    "[portalgrab] Ignoring stream without proper resolution on pipewire node {node}"
                );
                continue;
            };
            let (offset_x, offset_y) = get_pair("position").unwrap_or_else(|| {
                warn!(
                    "[portalgrab] Falling back to position 0x0 for stream with resolution {width}x{height} on pipewire node {node}"
                );
                (0, 0)
            });
            let monitor = (monitors.iter())
                .find(|monitor| {
                    (monitor.x, monitor.y) == (offset_x, offset_y)
                        && (monitor.logical_width, monitor.logical_height) == (width, height)
                })
                .map_or(String::new(), |monitor| monitor.name.clone());
            let geometry = Geometry {
                offset_x,
                offset_y,
                width,
                height,
                ..Geometry::default()
            };
            shared.push(Shared {
                node,
                geometry,
                monitor,
            });
        }
        // The portal sorts them by their nodes, which change
        shared.sort_by_key(|stream| (stream.geometry.offset_x, stream.geometry.offset_y));
        Some(shared)
    }

    fn open_remote(&self) -> zbus::Result<OwnedFd> {
        let session = self.session.as_ref().ok_or(zbus::Error::InvalidReply)?;
        let options = Options::new();
        let reply = self.connection.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(SCREEN_CAST),
            "OpenPipeWireRemote",
            &(session, options),
        )?;
        Ok(reply
            .body()
            .deserialize::<zbus::zvariant::OwnedFd>()?
            .into())
    }
}

pub(super) fn get_names(config: &Config) -> Vec<String> {
    let mut portal = match Portal::connect() {
        Ok(portal) => portal,
        Err(e) => {
            warn!(
                "[portalgrab] Failed to connect to dbus. Cannot enumerate displays, returning empty list: {e}"
            );
            return Vec::new();
        }
    };
    if config.is_elevated {
        // The portal refuses a process with capabilities, but dropping them now would break KMS.
        // The displays are enumerated again after the encoder probes
        return vec!["init".into()];
    }
    let Some(shared) = portal.share() else {
        warn!(
            "[portalgrab] Failed to connect to portal. Cannot enumerate displays, returning empty list."
        );
        return Vec::new();
    };
    shared
        .iter()
        .map(|stream| {
            let Geometry { offset_x, offset_y, width, height, .. } = stream.geometry;
            info!(
                "[portalgrab] Found stream for display id/name: '{}' position: {offset_x}x{offset_y} resolution: {width}x{height}",
                stream.monitor
            );
            stream.get_name()
        })
        .collect()
}

pub(super) fn open_stream(config: &Config) -> Option<(Request, Source)> {
    let mut portal = Portal::connect()
        .inspect_err(|e| {
            error!("[portalgrab] Failed to connect to dbus. portal_t setup failed: {e}");
        })
        .ok()?;
    let Some(shared) = portal.share() else {
        error!("[portalgrab] Failed to connect to portal. portal_t setup failed.");
        return None;
    };
    let remote = portal
        .open_remote()
        .inspect_err(|e| error!("[portalgrab] Could not open pipewire remote: {e}"))
        .ok()?;
    let name = &config.display_name;
    let index = shared
        .iter()
        .position(|stream| !name.is_empty() && stream.get_name() == *name);
    if index.is_none() {
        info!(
            "[portalgrab] Using first available stream as no matching stream was found for: '{name}'"
        );
    }
    let Some(stream) = shared.into_iter().nth(index.unwrap_or(0)) else {
        error!("[portalgrab] No streams found on portal. portal_t setup failed.");
        return None;
    };
    let request = Request {
        remote: Some(remote),
        node: Some(stream.node),
        serial: None,
        geometry: stream.geometry,
        output_name: String::new(),
        negotiates_max_rate: NEGOTIATES_MAX_RATE.load(Ordering::Relaxed),
        depth: Depth::Any,
        scaled_size: None,
        is_gamescope: false,
    };
    Some((request, Source::Portal(portal)))
}
