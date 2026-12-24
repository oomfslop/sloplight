use std::collections::BTreeMap;
use std::fs;
use std::num::NonZeroU64;
use std::sync::{Mutex, MutexGuard};

use log::{error, info, warn};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::state::{self, Error, Load, MAX_CLIENTS, MAX_NAME_LENGTH, Paths, get_children, text};
use crate::launch;
use crate::rtsp::launches;

const DEFAULT_LAYOUT: &str = r#"{"version":1,"placements":{}}"#;

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Clone, Serialize)]
pub struct Client {
    pub name: String,
    cert: String,
    pub uuid: String,
    pub enabled: bool,
    pub allow_sleep: bool,
    pub allow_clipboard: bool,
    pub allow_windows: bool,
    pub allow_admin: bool,
    pub requested_resolution_only: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub hdr_profile: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub display_mode: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub output_name_override: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub virtual_display_mode: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub virtual_display_layout: String,
    #[serde(skip_serializing_if = "is_false")]
    pub always_use_virtual_display: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub prefer_10bit_sdr: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<i64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub config_overrides: BTreeMap<String, String>,
    #[serde(skip)]
    der: Vec<u8>,
    /// Identifies the authorization a TLS connection was admitted under, disabling replaces it
    #[serde(skip)]
    grant: u64,
}

impl Client {
    fn new(name: String, cert: String, der: Vec<u8>) -> Client {
        Client {
            name,
            cert,
            uuid: uuid::Uuid::new_v4().to_string().to_uppercase(),
            enabled: true,
            allow_sleep: false,
            allow_clipboard: false,
            allow_windows: false,
            allow_admin: false,
            requested_resolution_only: true,
            hdr_profile: String::new(),
            display_mode: String::new(),
            output_name_override: String::new(),
            virtual_display_mode: String::new(),
            virtual_display_layout: String::new(),
            always_use_virtual_display: false,
            prefer_10bit_sdr: false,
            last_seen: None,
            config_overrides: BTreeMap::new(),
            der,
            grant: rand::random::<NonZeroU64>().get(),
        }
    }

    fn parse(value: &Value) -> Option<Client> {
        let string = |key| value.get(key).map(text).unwrap_or_default();
        let flag = |key, default| value.get(key).and_then(state::get_flag).unwrap_or(default);
        let cert = text(value.get("cert")?);
        Some(Client {
            name: text(value.get("name")?),
            uuid: text(value.get("uuid")?),
            der: state::identify(&cert)?,
            cert,
            enabled: flag("enabled", true),
            allow_sleep: flag("allow_sleep", false),
            allow_clipboard: flag("allow_clipboard", false),
            allow_windows: flag("allow_windows", false),
            allow_admin: flag("allow_admin", false),
            requested_resolution_only: flag("requested_resolution_only", true),
            hdr_profile: string("hdr_profile"),
            display_mode: string("display_mode"),
            output_name_override: string("output_name_override"),
            virtual_display_mode: string("virtual_display_mode"),
            virtual_display_layout: string("virtual_display_layout"),
            always_use_virtual_display: flag("always_use_virtual_display", false),
            prefer_10bit_sdr: flag("prefer_10bit_sdr", false),
            last_seen: value.get("last_seen").and_then(state::get_integer),
            config_overrides: get_children(value.get("config_overrides"))
                .into_iter()
                .filter(|(key, _)| !key.is_empty())
                .map(|(key, value)| (key.to_owned(), text(value)))
                .collect(),
            grant: rand::random::<NonZeroU64>().get(),
        })
    }
}

#[derive(Clone)]
struct Clients {
    /// Never true without a validated state file, so a failed load can't save an empty store over it
    ready: bool,
    unique_id: String,
    layout: String,
    records: Vec<Client>,
}

static CLIENTS: Mutex<Clients> = Mutex::new(Clients {
    ready: false,
    unique_id: String::new(),
    layout: String::new(),
    records: Vec::new(),
});

fn lock() -> MutexGuard<'static, Clients> {
    CLIENTS.lock().unwrap_or_else(|e| e.into_inner())
}

impl Clients {
    fn save(&self, paths: &Paths, allow_missing: bool) -> bool {
        if !self.ready {
            error!("Refusing to save pairing state because no valid state snapshot is loaded.");
            return false;
        }
        let (status, mut tree) = state::load(paths, &paths.sunshine, true);
        if status != Load::Loaded && !(allow_missing && status == Load::Missing) {
            error!("Refusing to replace unavailable Sunshine state while saving pairing data.");
            return false;
        }
        let root = state::get_root(&mut tree);
        root.insert("uniqueid".into(), self.unique_id.clone().into());
        root.insert("remote_display_layout".into(), self.layout.clone().into());
        root.insert(
            "named_devices".into(),
            serde_json::to_value(&self.records).unwrap(),
        );
        root.shift_remove("devices");
        match state::write(paths, &paths.sunshine, &tree) {
            Ok(()) => true,
            Err(e) => {
                error!("Couldn't write {}: {}", paths.sunshine, e.to_string_lossy());
                false
            }
        }
    }

    /// `None` paths run without persistence (FRESH_STATE)
    fn persist(&self, paths: Option<&Paths>) -> bool {
        paths.is_none_or(|paths| self.save(paths, false))
    }

    fn refuse_unready(&self, paths: Option<&Paths>, action: &str) -> bool {
        let refused = paths.is_some() && !self.ready;
        if refused {
            error!("Refusing to {action} because durable pairing state is unavailable.");
        }
        refused
    }

    fn find(&mut self, uuid: &str) -> Option<&mut Client> {
        self.records.iter_mut().find(|client| client.uuid == uuid)
    }
}

fn parse(tree: &Value) -> Option<(String, Vec<Client>, String)> {
    let root = tree.get("root")?;
    let unique_id = text(root.get("uniqueid")?);
    if !state::is_valid_unique_id(&unique_id) {
        return None;
    }
    let legacy = get_children(root.get("devices"))
        .into_iter()
        .flat_map(|(_, device)| get_children(device.get("certs")))
        .map(|(_, cert)| {
            let cert = text(cert);
            let der = state::identify(&cert)?;
            Some(Client::new(String::new(), cert, der))
        });
    let named = get_children(root.get("named_devices"))
        .into_iter()
        .map(|(_, device)| Client::parse(device));
    let records = legacy.chain(named).collect::<Option<Vec<_>>>()?;
    let layout = root
        .get("remote_display_layout")
        .map_or_else(|| DEFAULT_LAYOUT.into(), text);
    Some((unique_id, records, layout))
}

/// Loads the paired clients, returning the remote display layout and whether the host's identity
/// is new. Without state, only a new profile (`credentials_created`) gets one, saved
/// before it's returned.
pub fn load(paths: &Paths, credentials_created: bool) -> Option<(String, bool)> {
    let mut clients = lock();
    let (status, tree) = state::load(paths, &paths.sunshine, true);
    if status == Load::Failed {
        return None;
    }
    let normalized = (status == Load::Loaded).then(|| state::normalize(&tree));
    let parsed = match &normalized {
        Some(Err(_)) => {
            error!("Pairing state contains invalid client certificates.");
            None
        }
        Some(Ok((normalized, _))) => parse(normalized),
        None => None,
    };
    let Some((unique_id, records, layout)) = parsed else {
        let bootstrap = status == Load::Missing
            || (status == Load::Loaded
                && state::is_valid_snapshot(&tree, true)
                && !state::is_valid_snapshot(&tree, false));
        if !bootstrap || !credentials_created {
            error!(
                "Could not load a valid Sunshine pairing state from {} or its recovery copy {}; refusing to start with a new host identity.",
                paths.sunshine,
                state::backup(&paths.sunshine)
            );
            return None;
        }
        *clients = Clients {
            ready: true,
            unique_id: uuid::Uuid::new_v4().to_string().to_uppercase(),
            layout: DEFAULT_LAYOUT.into(),
            records: Vec::new(),
        };
        if !clients.save(paths, true) {
            clients.ready = false;
            error!(
                "Could not establish durable Sunshine pairing state at {}",
                paths.sunshine
            );
            return None;
        }
        return Some((clients.layout.clone(), true));
    };

    let collapsed = normalized
        .and_then(Result::ok)
        .map(|(_, c)| c)
        .unwrap_or_default();
    if !collapsed.is_empty() {
        warn!(
            "Pairing state had {} duplicate record(s) for already-paired clients, left behind by Vibeshine 1.x. Keeping the record 1.x used for each client.",
            collapsed.len()
        );
        for record in &collapsed {
            warn!(
                "Pairing state: kept client UUID {} (record {}), removed duplicate UUID {} (record {})",
                record.kept_uuid, record.kept_index, record.dropped_uuid, record.dropped_index
            );
        }
        let original = format!("{}.before-dedupe.bak", paths.sunshine);
        if matches!(fs::exists(&original), Ok(false)) {
            match state::write_json(&original, &tree) {
                Ok(()) => info!("Saved the original pairing state to {original}"),
                Err(e) => warn!(
                    "Could not save the original pairing state to {original}: {}",
                    e.to_string_lossy()
                ),
            }
        }
    }
    if let Err(e) = state::write_json(&state::backup(&paths.sunshine), &tree) {
        warn!(
            "Could not refresh Sunshine state recovery copy: {}",
            e.to_string_lossy()
        );
    }
    *clients = Clients {
        ready: true,
        unique_id,
        layout: layout.clone(),
        records,
    };
    Some((layout, false))
}

pub fn get_unique_id() -> String {
    lock().unique_id.clone()
}

pub fn set_unique_id(id: String) {
    lock().unique_id = id;
}

pub fn save(paths: &Paths) -> bool {
    let snapshot = lock().clone();
    snapshot.save(paths, false)
}

/// C `isspace` trimming
pub fn trim(text: &str) -> &str {
    text.trim_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r'])
}

pub fn is_placeholder_name(name: &str) -> bool {
    trim(name).eq_ignore_ascii_case("self")
}

/// Pairs a certificate, or re-enables the record it already has
pub fn add(name: &str, cert: &str) -> bool {
    let Some(der) = state::identify(cert) else {
        return false;
    };
    let name = match trim(name) {
        name if name.is_empty() || is_placeholder_name(name) => "Moonlight Client",
        name => name,
    };
    let paths = state::get_persisted_paths();
    let paths = paths.as_ref();
    let _lock = state::lock();
    let mut clients = lock();
    if clients.refuse_unready(paths, "pair a client") {
        return false;
    }
    if let Some(index) = clients.records.iter().position(|c| c.der == der) {
        if clients.records[index].enabled {
            return true;
        }
        clients.records[index].enabled = true;
        if !clients.persist(paths) {
            clients.records[index].enabled = false;
            return false;
        }
        info!(
            "Re-authorized existing paired client UUID: {}",
            clients.records[index].uuid
        );
        return true;
    }
    if clients.records.len() >= MAX_CLIENTS || name.len() > MAX_NAME_LENGTH {
        return false;
    }
    clients
        .records
        .push(Client::new(name.into(), cert.into(), der));
    if !clients.persist(paths) {
        clients.records.pop();
        return false;
    }
    true
}

/// Sets an authorization flag, returning its previous value and whether it was saved. A failed save
/// never leaves authority expanded.
pub fn set(uuid: &str, field: &str, value: bool) -> Option<(bool, bool)> {
    fn get_flag<'a>(client: &'a mut Client, field: &str) -> Option<&'a mut bool> {
        match field {
            "enabled" => Some(&mut client.enabled),
            "allow_sleep" => Some(&mut client.allow_sleep),
            "allow_clipboard" => Some(&mut client.allow_clipboard),
            "allow_windows" => Some(&mut client.allow_windows),
            "allow_admin" => Some(&mut client.allow_admin),
            _ => None,
        }
    }
    let paths = state::get_persisted_paths();
    let paths = paths.as_ref();
    let _lock = state::lock();
    let mut clients = lock();
    if clients.refuse_unready(paths, "change pairing authorization") {
        return None;
    }
    let client = clients.find(uuid)?;
    let previous = std::mem::replace(get_flag(client, field)?, value);
    if field == "enabled" && !value {
        client.grant = rand::random::<NonZeroU64>().get();
    }
    let saved = clients.persist(paths);
    if !saved && value {
        *get_flag(clients.find(uuid)?, field)? = previous;
    }
    Some((previous, saved))
}

/// Replaces the settings in `patch`, saving them
fn update(uuid: &str, patch: &Value) -> bool {
    let mut clients = lock();
    let Some(client) = clients.find(uuid) else {
        return false;
    };
    let mut value = serde_json::to_value(&*client).unwrap();
    for (key, setting) in patch.as_object().into_iter().flatten() {
        value[key] = setting.clone();
    }
    let Some(updated) = Client::parse(&value) else {
        return false;
    };
    *client = Client {
        grant: client.grant,
        ..updated
    };
    drop(clients);
    save_state();
    true
}

pub fn remove(uuid: &str) -> bool {
    let paths = state::get_persisted_paths();
    let paths = paths.as_ref();
    let mut clients = lock();
    if clients.refuse_unready(paths, "remove pairing state") {
        return false;
    }
    let count = clients.records.len();
    clients.records.retain(|client| client.uuid != uuid);
    clients.records.len() != count
}

/// Removes every client, returning their UUIDs
pub fn clear() -> Option<Vec<String>> {
    let paths = state::get_persisted_paths();
    let paths = paths.as_ref();
    let mut clients = lock();
    if clients.refuse_unready(paths, "erase pairing state") {
        return None;
    }
    clients.layout = DEFAULT_LAYOUT.into();
    Some(clients.records.drain(..).map(|c| c.uuid).collect())
}

pub fn list() -> Vec<Client> {
    lock().records.clone()
}

pub fn get_layout() -> String {
    lock().layout.clone()
}

pub fn set_layout(layout: String) {
    lock().layout = layout;
}

pub fn authenticate(der: &[u8]) -> Result<u64, Error> {
    if x509_parser::parse_x509_certificate(der).is_err() {
        return Err(c"No client certificate available");
    }
    lock()
        .records
        .iter()
        .find(|client| client.der == der && client.enabled)
        .map(|client| client.grant)
        .ok_or(c"Client certificate is not one exact enabled pairing record")
}

/// The current record of an authenticated connection, unless it was disabled or unpaired since
pub fn resolve(grant: u64) -> Option<Client> {
    lock()
        .records
        .iter()
        .find(|client| client.grant == grant && client.enabled)
        .cloned()
}

/// Saves the clients, and on Windows the shared virtual display's GUID with the auxiliary state
pub fn save_state() -> bool {
    let Some(paths) = state::get_persisted_paths() else {
        return true;
    };
    // Keep every persisted snapshot ordered with load_state(): state first,
    // then client. A metadata save that began before a disable/unpair must not
    // write an older authorization snapshot after that revocation is saved.
    let _lock = state::lock();
    let saved = save(&paths);
    #[cfg(windows)]
    if saved {
        let guid = launch::get_shared_guid();
        if !guid.is_empty() {
            state::update_aux(&paths, |root| {
                root.insert("shared_virtual_display_guid".into(), guid.into());
                true
            });
        }
    }
    saved
}

pub fn mark_seen(uuid: &str) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    if !uuid.is_empty() {
        update(uuid, &json!({ "last_seen": now }));
    }
}

fn normalize_overrides(overrides: &BTreeMap<String, String>) -> Map<String, Value> {
    let overrides: Map<String, Value> = overrides
        .iter()
        .map(|(name, value)| (name.clone(), value.clone().into()))
        .collect();
    launch::merge_overrides(&[&overrides])
}

/// Updates the settings of the web UI's device form, `{name, display_mode, ...}`, or only the HDR
/// profile without a device
pub fn update_device(uuid: &str, device: Option<&Value>, hdr_profile: Option<&str>) -> bool {
    if uuid.is_empty() {
        return false;
    }
    let mut patch = Map::new();
    if let Some(device) = device {
        let field = |name: &str| trim(device[name].as_str().unwrap_or_default()).to_owned();
        let flag = |name: &str| device[name].as_bool().unwrap_or(false);
        let name = field("name");
        if name.len() > MAX_NAME_LENGTH {
            warn!("Refusing oversized paired client name for '{uuid}'.");
            return false;
        }
        if is_placeholder_name(&name) {
            warn!("Refusing to update paired client '{uuid}' to reserved name '{name}'.");
            return false;
        }
        let virtual_only = flag("always_use_virtual_display");
        patch.insert("name".into(), name.into());
        patch.insert("display_mode".into(), field("display_mode").into());
        patch.insert("always_use_virtual_display".into(), virtual_only.into());
        let output = if virtual_only {
            String::new()
        } else {
            field("output_name_override")
        };
        patch.insert("output_name_override".into(), output.into());
        patch.insert(
            "virtual_display_mode".into(),
            field("virtual_display_mode").into(),
        );
        patch.insert(
            "virtual_display_layout".into(),
            field("virtual_display_layout").into(),
        );
        patch.insert("prefer_10bit_sdr".into(), flag("prefer_10bit_sdr").into());
        if let Some(only) = device.get("requested_resolution_only") {
            patch.insert("requested_resolution_only".into(), only.clone());
        }
        if let Some(overrides) = device.get("config_overrides") {
            let overrides = serde_json::from_value(overrides.clone()).unwrap_or_default();
            patch.insert(
                "config_overrides".into(),
                normalize_overrides(&overrides).into(),
            );
        }
    }
    if let Some(profile) = hdr_profile {
        patch.insert("hdr_profile".into(), trim(profile).into());
    }
    update(uuid, &patch.into())
}

/// The clients as the web UI lists them
pub fn describe_all() -> Value {
    #[cfg(windows)]
    let catalog_supported = launch::supports_resolution_catalog();
    let clients = list().into_iter().map(|client| {
        let connected = launches::has_session(&client.uuid);
        let node_overrides = client.config_overrides.clone();
        let mut node = json!({
            "name": client.name,
            "uuid": client.uuid,
            "enabled": client.enabled,
            "allow_sleep": client.allow_sleep,
            "allow_clipboard": client.allow_clipboard,
            "allow_windows": client.allow_windows,
            "allow_admin": client.allow_admin,
            "hdr_profile": client.hdr_profile,
            "display_mode": client.display_mode,
            "output_name_override": client.output_name_override,
            "virtual_display_mode": client.virtual_display_mode,
            "virtual_display_layout": client.virtual_display_layout,
            "always_use_virtual_display": client.always_use_virtual_display,
            "requested_resolution_only": client.requested_resolution_only,
            "prefer_10bit_sdr": client.prefer_10bit_sdr,
            "connected": connected,
        });
        #[cfg(windows)]
        {
            node["requested_resolution_catalog_supported"] = catalog_supported.into();
        }
        if let Some(seen) = client.last_seen.filter(|seen| *seen != 0) {
            node["last_seen"] = seen.into();
        }
        let overrides: Map<String, Value> = normalize_overrides(&node_overrides)
            .into_iter()
            .filter(|(name, _)| !name.is_empty())
            .map(|(name, value)| {
                let text = text(&value);
                (name, serde_json::from_str(&text).unwrap_or(text.into()))
            })
            .collect();
        if !overrides.is_empty() {
            node["config_overrides"] = overrides.into();
        }
        node
    });
    clients.collect()
}
