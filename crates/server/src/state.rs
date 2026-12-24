use std::collections::{HashMap, HashSet};
use std::ffi::CStr;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, Once, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use log::{error, info, warn};
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

pub type Error = &'static CStr;

pub const MAX_CLIENTS: usize = 256;
pub const MAX_NAME_LENGTH: usize = 1024;
pub const MAX_CERTIFICATE_LENGTH: usize = 65536;

pub struct Paths {
    pub sunshine: String,
    pub vibeshine: String,
    pub credentials: String,
}

impl Paths {
    fn is_aux(&self, path: &str) -> bool {
        !path.is_empty() && path == self.vibeshine && path != self.sunshine
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Load {
    Loaded,
    Missing,
    Corrupt,
    Failed,
}

enum Read {
    Missing,
    Loaded(Vec<u8>),
    Failed,
}

pub struct Collapsed {
    pub kept_index: usize,
    pub kept_uuid: String,
    pub dropped_index: usize,
    pub dropped_uuid: String,
}

/// Boost property trees, which wrote these files, keep repeated object keys. Validation must
/// reject them where it inspects keys, so a repeated key becomes an empty key, which is invalid
/// in the same places.
struct Tree(Value);

impl<'de> Deserialize<'de> for Tree {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(TreeVisitor).map(Tree)
    }
}

struct TreeVisitor;

impl<'de> Visitor<'de> for TreeVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("JSON")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(Number::from_f64(value).map_or(Value::Null, Value::Number))
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(Tree(item)) = seq.next_element()? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some((key, Tree(value))) = map.next_entry::<String, Tree>()? {
            if object.contains_key(&key) {
                object.insert(String::new(), Value::Null);
            } else {
                object.insert(key, value);
            }
        }
        Ok(Value::Object(object))
    }
}

/// The scalar text of a property tree node; containers have none.
pub fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => "null".into(),
        Value::Array(_) | Value::Object(_) => String::new(),
    }
}

fn is_leaf(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.is_empty(),
        Value::Object(object) => object.is_empty(),
        _ => true,
    }
}

pub fn get_flag(value: &Value) -> Option<bool> {
    match text(value).trim_end() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

pub fn get_integer(value: &Value) -> Option<i64> {
    text(value).trim_end().parse().ok()
}

pub fn get_children(value: Option<&Value>) -> Vec<(&str, &Value)> {
    match value {
        Some(Value::Object(object)) => object.iter().map(|(k, v)| (k.as_str(), v)).collect(),
        Some(Value::Array(items)) => items.iter().map(|item| ("", item)).collect(),
        _ => Vec::new(),
    }
}

fn is_object(value: &Value) -> bool {
    match value {
        Value::Object(object) => object.keys().all(|key| !key.is_empty()),
        Value::Array(items) => items.is_empty(),
        Value::String(text) => text.is_empty(),
        _ => false,
    }
}

fn is_certificate(value: &Value) -> bool {
    let text = text(value);
    is_leaf(value) && !text.is_empty() && text.len() <= MAX_CERTIFICATE_LENGTH
}

pub fn get_root(tree: &mut Value) -> &mut Map<String, Value> {
    if !tree.is_object() {
        *tree = Value::Object(Map::new());
    }
    let root = tree
        .as_object_mut()
        .unwrap()
        .entry("root")
        .or_insert_with(|| Value::Object(Map::new()));
    if !root.is_object() {
        *root = Value::Object(Map::new());
    }
    root.as_object_mut().unwrap()
}

pub fn is_valid_unique_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

pub fn is_valid_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// The DER bytes that identify a paired certificate.
pub fn identify(pem: &str) -> Option<Vec<u8>> {
    if pem.is_empty() || pem.len() > MAX_CERTIFICATE_LENGTH {
        return None;
    }
    let der = gamestream::identity::pem_to_der(pem)?;
    x509_parser::parse_x509_certificate(&der).ok()?;
    Some(der.to_vec())
}

fn read(path: &str) -> Read {
    if path.is_empty() {
        error!("statefile: refusing to update empty state path");
        return Read::Failed;
    }
    match fs::metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Read::Missing,
        Err(e) => {
            error!("statefile: unable to inspect {path}: {e}");
            Read::Failed
        }
        Ok(metadata) if !metadata.is_file() => {
            error!("statefile: refusing to update non-file state path {path}");
            Read::Failed
        }
        Ok(_) => fs::read(path).map_or_else(
            |e| {
                error!("statefile: refusing to update {path}: {e}");
                Read::Failed
            },
            Read::Loaded,
        ),
    }
}

/// `None` for blank contents.
fn parse(contents: &[u8]) -> Result<Option<Value>, serde_json::Error> {
    let contents = contents.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(contents);
    if contents
        .iter()
        .all(|c| matches!(c, b' ' | b'\t' | b'\r' | b'\n' | b'\x0c' | b'\x0b'))
    {
        return Ok(None);
    }
    serde_json::from_slice::<Tree>(contents).map(|tree| Some(tree.0))
}

pub fn parse_tree(contents: &[u8]) -> Option<Value> {
    parse(contents).ok().flatten()
}

fn interpret(file: &Read) -> (Load, Value) {
    match file {
        Read::Missing => (Load::Missing, Value::Object(Map::new())),
        Read::Failed => (Load::Failed, Value::Object(Map::new())),
        Read::Loaded(contents) => match parse_tree(contents) {
            Some(tree) => (Load::Loaded, tree),
            None => (Load::Corrupt, Value::Object(Map::new())),
        },
    }
}

fn load_for_read(path: &str) -> (Load, Value) {
    interpret(&read(path))
}

fn load_generic_for_update(path: &str) -> (Load, Value) {
    let empty = Value::Object(Map::new());
    match read(path) {
        Read::Missing => (Load::Missing, empty),
        Read::Failed => (Load::Failed, empty),
        Read::Loaded(contents) => match parse(&contents) {
            Ok(Some(tree)) => (Load::Loaded, tree),
            Ok(None) => (Load::Missing, empty),
            Err(_) => {
                error!(
                    "statefile: {path} contains malformed JSON; quarantining it and recreating from current state"
                );
                quarantine(path);
                (Load::Corrupt, empty)
            }
        },
    }
}

fn quarantine(path: &str) {
    static SEQUENCE: AtomicU32 = AtomicU32::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let target = format!(
        "{path}.corrupt-{stamp}-{}",
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );
    match fs::rename(path, &target) {
        Ok(()) => warn!("statefile: quarantined corrupt state file to {target}"),
        Err(e) => warn!(
            "statefile: could not quarantine corrupt file {path} (will overwrite in place): {e}"
        ),
    }
}

pub fn write_file(path: impl AsRef<Path>, contents: &[u8]) -> io::Result<()> {
    let target = path.as_ref();
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(contents)?;
    file.as_file().sync_all()?;
    let error = match file.persist(target) {
        Ok(_) => return Ok(()),
        Err(error) => error,
    };
    // MoveFileEx can't replace a read-only file
    #[cfg(windows)]
    if error.error.kind() == io::ErrorKind::PermissionDenied
        && let Ok(metadata) = fs::metadata(target)
        && metadata.permissions().readonly()
    {
        let mut permissions = metadata.permissions();
        permissions.set_readonly(false);
        fs::set_permissions(target, permissions.clone())?;
        return error.file.persist(target).map(drop).map_err(|e| {
            permissions.set_readonly(true);
            let _ = fs::set_permissions(target, permissions);
            e.error
        });
    }
    Err(error.error)
}

pub fn write_json(path: &str, tree: &Value) -> Result<(), Error> {
    if path.is_empty() {
        return Err(c"atomic JSON write path is empty");
    }
    let contents = serde_json::to_vec_pretty(tree).unwrap();
    if let Err(e) = write_file(path, &contents) {
        error!("statefile: couldn't write {path}: {e}");
        return Err(c"atomic JSON write failed");
    }
    match read(path) {
        Read::Loaded(written) if written == contents => Ok(()),
        _ => Err(c"atomic JSON write verification failed"),
    }
}

pub fn backup(path: &str) -> String {
    format!("{path}.bak")
}

/// Loads a state file. `for_update` recovers the primary and auxiliary state from their backups
/// and quarantines other malformed files, the caller then rewrites it.
pub fn load(paths: &Paths, path: &str, for_update: bool) -> (Load, Value) {
    if paths.is_aux(path) {
        load_aux(path)
    } else if !for_update {
        load_for_read(path)
    } else if !path.is_empty() && path == paths.sunshine {
        select_primary(path).unwrap_or_else(|reason| {
            error!(
                "statefile: could not select pairing state {path} or recovery copy {}: {reason}",
                backup(path)
            );
            (Load::Failed, Value::Object(Map::new()))
        })
    } else {
        load_generic_for_update(path)
    }
}

pub fn write(paths: &Paths, path: &str, tree: &Value) -> Result<(), Error> {
    if !path.is_empty() && path == paths.sunshine {
        let (backup_status, backup_tree) = load_for_read(&backup(path));
        if !is_primary_write_allowed(tree, backup_status, &backup_tree) {
            return Err(c"refusing to replace primary state with an invalid or partial snapshot");
        }
        write_json(path, tree)?;
        if let Err(e) = write_json(&backup(path), tree) {
            error!(
                "statefile: failed to refresh Sunshine state backup {}: {}",
                backup(path),
                e.to_string_lossy()
            );
        }
        return Ok(());
    }
    if paths.is_aux(path) {
        if !is_valid_aux(tree) {
            return Err(c"refusing to write invalid auxiliary state");
        }
        write_json(path, tree)?;
        return write_json(&backup(path), tree);
    }
    write_json(path, tree)?;
    if path == paths.credentials
        && let Err(e) = write_json(&backup(path), tree)
    {
        error!(
            "statefile: failed to refresh custom credential backup: {}",
            e.to_string_lossy()
        );
    }
    Ok(())
}

fn load_aux(path: &str) -> (Load, Value) {
    let failed = || {
        error!(
            "statefile: refusing to replace unavailable auxiliary state {path}; preserve this file and its .bak. If both are empty or zero-filled, --auxiliary-recovery can prepare an explicit reset candidate; it cannot recover lost tokens or metadata. Do not replace pairing state or credentials."
        );
        (Load::Failed, Value::Object(Map::new()))
    };
    let (primary, tree) = load_for_read(path);
    if primary == Load::Failed {
        return failed();
    }
    let (backup_status, backup_tree) = load_for_read(&backup(path));
    if primary == Load::Loaded && is_valid_aux(&tree) {
        // Never recover an older snapshot over a readable, valid primary, which can hold token revocations
        if backup_status != Load::Failed && (backup_status != Load::Loaded || tree != backup_tree) {
            let _ = write_json(&backup(path), &tree);
        }
        return (Load::Loaded, tree);
    }
    if primary == Load::Missing && backup_status == Load::Missing {
        return (Load::Missing, Value::Object(Map::new()));
    }
    if backup_status != Load::Loaded
        || !is_valid_aux(&backup_tree)
        || write_json(path, &backup_tree).is_err()
    {
        return failed();
    }
    (Load::Loaded, backup_tree)
}

fn is_valid_aux(tree: &Value) -> bool {
    let Some(root) = tree
        .get("root")
        .filter(|root| is_object(tree) && is_object(root))
    else {
        return false;
    };
    let is_leaf_where = |value: &Value, key: &str, check: fn(&Value) -> bool| {
        value.get(key).is_none_or(|v| is_leaf(v) && check(v))
    };
    ["api_tokens", "session_tokens"].iter().all(|key| {
        let Some(tokens) = root.get(key) else {
            return true;
        };
        text(tokens).is_empty()
            && get_children(Some(tokens)).into_iter().all(|(key, token)| {
                let scopes = token.get("scopes");
                key.is_empty()
                    && is_object(token)
                    && token
                        .get("hash")
                        .is_some_and(|hash| is_leaf(hash) && !text(hash).is_empty())
                    && [
                        "username",
                        "refresh_token_hash",
                        "rotation_id",
                        "user_agent",
                        "remote_address",
                        "device_label",
                    ]
                    .iter()
                    .all(|field| is_leaf_where(token, field, |_| true))
                    && [
                        "created_at",
                        "expires_at",
                        "refresh_expires_at",
                        "last_seen",
                    ]
                    .iter()
                    .all(|field| is_leaf_where(token, field, |v| get_integer(v).is_some()))
                    && is_leaf_where(token, "remember_me", |v| get_flag(v).is_some())
                    && scopes.is_none_or(|scopes| text(scopes).is_empty())
                    && get_children(scopes).into_iter().all(|(key, scope)| {
                        let methods = scope.get("methods");
                        key.is_empty()
                            && is_object(scope)
                            && scope
                                .get("path")
                                .is_some_and(|path| is_leaf(path) && !text(path).is_empty())
                            && methods.is_some_and(|methods| text(methods).is_empty())
                            && get_children(methods).into_iter().all(|(key, method)| {
                                key.is_empty() && is_leaf(method) && !text(method).is_empty()
                            })
                    })
            })
    })
}

/// Older writers kept `root.devices` after importing its certificates into `named_devices`, and
/// 1.x appended a record on every re-pairing while only ever using the first one per certificate.
/// Drops those aliases, keeping the first record, disabled if any duplicate was. Diagnostics never
/// contain certificate data.
pub fn normalize(tree: &Value) -> Result<(Value, Vec<Collapsed>), String> {
    let mut tree = tree.clone();
    let mut collapsed = Vec::new();
    let mut named = HashMap::new();
    let mut dropped = HashSet::new();
    let mut revoked = HashSet::new();
    let devices = tree.get("root").and_then(|root| root.get("named_devices"));
    for (index, (_, device)) in get_children(devices).into_iter().enumerate() {
        let cert = device.get("cert").ok_or("malformed certificate records")?;
        let identity = identify(&text(cert))
            .ok_or_else(|| format!("root.named_devices[{index}].cert is invalid"))?;
        let uuid = |device: &Value| device.get("uuid").map(text).unwrap_or_default();
        let Some(&kept_index) = named.get(&identity) else {
            named.insert(identity, index);
            continue;
        };
        let kept = get_children(devices)[kept_index].1;
        if device
            .get("enabled")
            .is_some_and(|enabled| get_flag(enabled) != Some(true))
        {
            revoked.insert(kept_index);
        }
        collapsed.push(Collapsed {
            kept_index,
            kept_uuid: uuid(kept),
            dropped_index: index,
            dropped_uuid: uuid(device),
        });
        dropped.insert(index);
    }

    let mut legacy = HashSet::new();
    let mut legacy_dropped = Vec::new();
    let devices = tree.get("root").and_then(|root| root.get("devices"));
    for (device_index, (_, device)) in get_children(devices).into_iter().enumerate() {
        for (index, (key, cert)) in get_children(device.get("certs")).into_iter().enumerate() {
            if !key.is_empty() || !is_certificate(cert) {
                return Err("invalid legacy certificate record".into());
            }
            let identity = identify(&text(cert)).ok_or("invalid legacy certificate identity")?;
            if named.contains_key(&identity) || !legacy.insert(identity) {
                legacy_dropped.push((device_index, index));
            }
        }
    }

    let root = tree.get_mut("root");
    if let Some(devices) = root.and_then(|root| root.get_mut("named_devices")) {
        let mut index = 0;
        retain_children(devices, |device| {
            if revoked.contains(&index) {
                device["enabled"] = Value::Bool(false);
            }
            index += 1;
            !dropped.contains(&(index - 1))
        });
    }
    if let Some(devices) = tree
        .get_mut("root")
        .and_then(|root| root.get_mut("devices"))
    {
        let mut device_index = 0;
        retain_children(devices, |device| {
            if let Some(certs) = device.get_mut("certs") {
                let mut index = 0;
                retain_children(certs, |_| {
                    index += 1;
                    !legacy_dropped.contains(&(device_index, index - 1))
                });
            }
            device_index += 1;
            true
        });
    }
    Ok((tree, collapsed))
}

fn retain_children(value: &mut Value, mut keep: impl FnMut(&mut Value) -> bool) {
    match value {
        Value::Array(items) => items.retain_mut(keep),
        Value::Object(object) => object.retain(|_, item| keep(item)),
        _ => {}
    }
}

fn is_valid_primary(tree: &Value, allow_bootstrap: bool) -> bool {
    if !is_object(tree) {
        return false;
    }
    let credentials = ["username", "password", "salt"]
        .iter()
        .filter_map(|field| tree.get(field))
        .map(|value| is_leaf(value) && !text(value).is_empty())
        .collect::<Vec<_>>();
    if credentials.contains(&false) || !matches!(credentials.len(), 0 | 3) {
        return false;
    }
    let root = tree.get("root");
    if root.is_some_and(|root| !is_object(root)) {
        return false;
    }
    let Some((root, identity)) = root.and_then(|root| Some((root, root.get("uniqueid")?))) else {
        return allow_bootstrap
            && root.is_none_or(|root| {
                root.get("named_devices").is_none() && root.get("devices").is_none()
            });
    };
    if !is_leaf(identity) || !is_valid_unique_id(&text(identity)) {
        return false;
    }

    let mut count = 0;
    let mut uuids = HashSet::new();
    let named = root.get("named_devices");
    let named_valid = named.is_none_or(|devices| text(devices).is_empty())
        && get_children(named).into_iter().all(|(key, device)| {
            count += 1;
            let leaf_text = |field: &str| device.get(field).filter(|v| is_leaf(v)).map(text);
            count <= MAX_CLIENTS
                && key.is_empty()
                && is_object(device)
                && leaf_text("uuid").is_some_and(|uuid| is_valid_uuid(&uuid) && uuids.insert(uuid))
                && device.get("cert").is_some_and(is_certificate)
                && leaf_text("name").is_some_and(|name| name.len() <= MAX_NAME_LENGTH)
                && ["enabled", "always_use_virtual_display", "prefer_10bit_sdr"]
                    .iter()
                    .all(|field| {
                        device
                            .get(field)
                            .is_none_or(|v| is_leaf(v) && get_flag(v).is_some())
                    })
        });
    let legacy = root.get("devices");
    named_valid
        && legacy.is_none_or(|devices| text(devices).is_empty())
        && get_children(legacy).into_iter().all(|(key, device)| {
            let certs = device.get("certs");
            key.is_empty()
                && is_object(device)
                && certs.is_none_or(|certs| text(certs).is_empty())
                && get_children(certs).into_iter().all(|(key, cert)| {
                    count += 1;
                    count <= MAX_CLIENTS && key.is_empty() && is_certificate(cert)
                })
        })
}

pub fn is_valid_snapshot(tree: &Value, allow_bootstrap: bool) -> bool {
    normalize(tree).is_ok_and(|(tree, _)| is_valid_primary(&tree, allow_bootstrap))
}

/// A credential-only or metadata bootstrap must never replace an existing host identity.
fn is_primary_write_allowed(tree: &Value, backup_status: Load, backup: &Value) -> bool {
    is_valid_snapshot(tree, true)
        && (is_valid_snapshot(tree, false)
            || backup_status == Load::Missing
            || (backup_status == Load::Loaded
                && is_valid_snapshot(backup, true)
                && !is_valid_snapshot(backup, false)))
}

/// A readable primary is never replaced with the older backup: it can hold newer revocations,
/// credentials or pairings.
fn select_primary(path: &str) -> Result<(Load, Value), String> {
    let (primary, tree) = load_for_read(path);
    if primary == Load::Failed {
        return Err("primary inspection or read failed".into());
    }
    let backup_file = read(&backup(path));
    let (backup_status, backup_tree) = interpret(&backup_file);
    let describe = |status: Load, snapshot: &Value| match status {
        Load::Loaded => normalize(snapshot)
            .err()
            .unwrap_or_else(|| "invalid pairing snapshot".into()),
        Load::Missing => "missing".into(),
        Load::Corrupt => "blank or malformed JSON".into(),
        Load::Failed => "inspection or read failed".into(),
    };
    if primary == Load::Loaded {
        if is_primary_write_allowed(&tree, backup_status, &backup_tree) {
            return Ok((Load::Loaded, tree));
        }
        if is_valid_snapshot(&tree, true) && !is_valid_snapshot(&tree, false) {
            return Err("primary has no host identity and conflicts with the recovery snapshot; refusing credential rollback".into());
        }
        return Err(format!(
            "primary: {}; refusing recovery snapshot to avoid authorization rollback",
            describe(primary, &tree)
        ));
    }
    if primary == Load::Missing && backup_status == Load::Missing {
        return Ok((Load::Missing, Value::Object(Map::new())));
    }
    let contents = match backup_file {
        Read::Loaded(contents)
            if backup_status == Load::Loaded && is_valid_snapshot(&backup_tree, false) =>
        {
            contents
        }
        _ => {
            return Err(format!(
                "primary: {}; recovery: {}",
                describe(primary, &tree),
                describe(backup_status, &backup_tree)
            ));
        }
    };
    if write_file(path, &contents).is_err() {
        return Err("could not restore the validated recovery snapshot".into());
    }
    match read(path) {
        Read::Loaded(restored) if restored == contents => Ok((Load::Loaded, backup_tree)),
        _ => Err("restored recovery snapshot failed read-back verification".into()),
    }
}

/// Restores the credential file from its backup before startup inspects it. A valid primary
/// always wins, including an explicit empty credential state.
pub fn recover_credentials(paths: &Paths) -> bool {
    let path = paths.credentials.as_str();
    if path.is_empty() {
        return false;
    }
    let count_credentials = |file: &Read| -> Option<usize> {
        let Read::Loaded(contents) = file else {
            return None;
        };
        let contents = contents.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(contents);
        if contents.iter().find(|c| !b" \t\r\n".contains(c)) != Some(&b'{') {
            return None;
        }
        let tree = parse_tree(contents)?;
        if !is_object(&tree) || tree.get("root").is_some_and(|root| !is_object(root)) {
            return None;
        }
        let fields = ["username", "password", "salt"]
            .iter()
            .filter_map(|field| tree.get(field))
            .map(|value| is_leaf(value) && !text(value).is_empty())
            .collect::<Vec<_>>();
        (!fields.contains(&false) && matches!(fields.len(), 0 | 3)).then_some(fields.len())
    };
    let primary = read(path);
    if matches!(primary, Read::Failed) {
        return false;
    }
    let backup_path = backup(path);
    if let (Some(_), Read::Loaded(contents)) = (count_credentials(&primary), &primary) {
        // Managed state seeds its backup only after full validation
        if path != paths.sunshine && path != paths.vibeshine {
            match read(&backup_path) {
                Read::Loaded(saved) if &saved == contents => {}
                Read::Failed => {}
                _ => {
                    let _ = write_file(&backup_path, contents);
                }
            }
        }
        return true;
    }
    let backup_file = read(&backup_path);
    if matches!(primary, Read::Missing) && matches!(backup_file, Read::Missing) {
        return true;
    }
    let Read::Loaded(contents) = &backup_file else {
        return false;
    };
    count_credentials(&backup_file) == Some(3)
        && write_file(path, contents).is_ok()
        && matches!(read(path), Read::Loaded(restored) if &restored == contents)
}

/// Moves web UI tokens from the Sunshine state into the auxiliary state.
pub fn migrate_recent_keys(paths: &Paths) {
    let (old, new) = (&paths.sunshine, &paths.vibeshine);
    if old.is_empty() || new.is_empty() || old == new {
        return;
    }
    let (old_status, mut old_tree) = load(paths, old, true);
    let (new_status, mut new_tree) = load(paths, new, false);
    if old_status != Load::Loaded || new_status == Load::Failed {
        return;
    }
    let Some(old_root) = old_tree.get_mut("root").and_then(Value::as_object_mut) else {
        return;
    };
    let mut moved = false;
    let mut added = false;
    for key in ["api_tokens", "session_tokens", "last_notified_version"] {
        let Some(value) = old_root.shift_remove(key) else {
            continue;
        };
        moved = true;
        if let serde_json::map::Entry::Vacant(entry) = get_root(&mut new_tree).entry(key) {
            entry.insert(value);
            added = true;
        }
    }
    for (path, tree, modified) in [(new, &new_tree, added), (old, &old_tree, moved)] {
        if modified && let Err(e) = write(paths, path, tree) {
            error!("statefile: failed to write {path}: {}", e.to_string_lossy());
        }
    }
}

pub fn get_paths() -> Paths {
    let path = |section, name| text(&crate::config::get_setting(section, name));
    let sunshine = path("nvhttp", "file_state");
    let vibeshine = Some(path("nvhttp", "vibeshine_file_state"))
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| sunshine.clone());
    Paths {
        sunshine,
        vibeshine,
        credentials: path("sunshine", "credentials_file"),
    }
}

/// None under FRESH_STATE, which persists nothing. Call before locking the state.
pub fn get_persisted_paths() -> Option<Paths> {
    let fresh = crate::config::get_setting("sunshine", "flags")
        .as_u64()
        .unwrap_or(0)
        & 2
        != 0;
    (!fresh).then(|| {
        migrate_recent_keys_once();
        get_paths()
    })
}

/// Every scalar becomes its text and empty containers empty strings, as in a property tree
pub fn to_property_tree(value: Value) -> Value {
    match value {
        Value::Object(object) if !object.is_empty() => Value::Object(
            object
                .into_iter()
                .map(|(key, value)| (key, to_property_tree(value)))
                .collect(),
        ),
        Value::Array(items) if !items.is_empty() => {
            Value::Array(items.into_iter().map(to_property_tree).collect())
        }
        other => Value::String(text(&other)),
    }
}

/// Changes `root` of the auxiliary state as a property tree unless `change` returns false, false
/// if it wasn't written. The caller holds the state lock.
pub fn update_aux(paths: &Paths, change: impl FnOnce(&mut Map<String, Value>) -> bool) -> bool {
    let (status, mut tree) = load(paths, &paths.vibeshine, true);
    if status == Load::Failed || !change(get_root(&mut tree)) {
        return false;
    }
    write(paths, &paths.vibeshine, &to_property_tree(tree))
        .inspect_err(|e| {
            error!(
                "statefile: failed to write {}: {}",
                paths.vibeshine,
                e.to_string_lossy()
            )
        })
        .is_ok()
}

/// Serializes every read, change and write of the state files
pub fn lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Call before locking the state
pub fn migrate_recent_keys_once() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _lock = lock();
        migrate_recent_keys(&get_paths());
    });
}

fn change_aux(change: impl FnOnce(&mut Map<String, Value>) -> bool) -> bool {
    migrate_recent_keys_once();
    let paths = get_paths();
    if paths.vibeshine.is_empty() {
        return false;
    }
    let _lock = lock();
    update_aux(&paths, change)
}

#[cfg(any(windows, target_os = "linux"))]
/// The auxiliary state's `root`, none unless it loaded
fn read_aux() -> Option<Value> {
    migrate_recent_keys_once();
    let paths = get_paths();
    if paths.vibeshine.is_empty() {
        return None;
    }
    let _lock = lock();
    match load(&paths, &paths.vibeshine, false) {
        (Load::Loaded, mut tree) => tree.get_mut("root").map(Value::take),
        _ => None,
    }
}

fn get_texts(value: Option<&Value>) -> Vec<String> {
    get_children(value)
        .into_iter()
        .map(|(_, item)| text(item))
        .filter(|item| !item.is_empty())
        .collect()
}

/// Persists the configured snapshot exclusions and restore preference, which the display helper
/// reads from here at logon without a running host
pub fn save_display_settings() {
    let dd = crate::config::get_setting("video", "dd");
    let devices = get_texts(dd.get("snapshot_exclude_devices"));
    let count = dd["snapshot_exclude_devices"]
        .as_array()
        .map_or(0, Vec::len);
    let saved = change_aux(|root| {
        root.insert("snapshot_exclude_devices".into(), devices.into());
        true
    });
    if saved {
        info!("statefile: persisted {count} snapshot exclusion device(s) to vibeshine state");
    }
    let golden = dd["always_restore_from_golden"] == true;
    change_aux(|root| {
        let previous = root.get("display_restore_prefer_golden").map(text);
        root.insert("display_restore_prefer_golden".into(), golden.into());
        previous != Some(golden.to_string())
    });
}

#[cfg(windows)]
/// Remembers a virtual display we manage, the last 16
pub fn remember_virtual_display(device_id: &str) {
    if device_id.is_empty() {
        return;
    }
    let mut count = 0;
    let saved = change_aux(|root| {
        let mut devices = get_texts(root.get("virtual_display_devices"));
        if devices.iter().any(|id| id.eq_ignore_ascii_case(device_id)) {
            return false;
        }
        devices.push(device_id.into());
        devices.drain(..devices.len().saturating_sub(16));
        count = devices.len();
        root.insert("virtual_display_devices".into(), devices.into());
        true
    });
    if saved {
        info!(
            "statefile: remembered virtual display device {device_id} ({count} total) in vibeshine state"
        );
    }
}

#[cfg(windows)]
pub fn get_virtual_displays() -> Vec<String> {
    read_aux().map_or_else(Vec::new, |root| {
        get_texts(root.get("virtual_display_devices"))
    })
}

#[cfg(windows)]
/// Of the last created SudoVDA display
pub fn save_virtual_display_guid(guid: &str) {
    change_aux(|root| {
        root.insert("virtual_display_guid".into(), guid.into());
        true
    });
}

#[cfg(target_os = "linux")]
fn is_valid_scale(scale: f64) -> bool {
    scale.is_finite() && (0.25..=5.0).contains(&scale)
}

#[cfg(target_os = "linux")]
fn parse_scale(item: &Value) -> Option<(String, f64)> {
    let identity = text(item.get("identity")?);
    let scale = text(item.get("scale")?).parse().ok()?;
    Some((identity, scale))
}

/// The compositor scale chosen for a virtual display owner, the last 32
#[cfg(target_os = "linux")]
pub fn save_virtual_display_scale(identity: &str, scale: f64) {
    if identity.is_empty() || !is_valid_scale(scale) {
        return;
    }
    change_aux(|root| {
        let mut scales: Vec<Value> = get_children(root.get("virtual_display_scales"))
            .into_iter()
            .filter_map(|(_, item)| parse_scale(item))
            .filter(|(saved, scale)| {
                !saved.is_empty() && is_valid_scale(*scale) && saved != identity
            })
            .chain([(identity.to_owned(), scale)])
            .map(|(identity, scale)| serde_json::json!({ "identity": identity, "scale": scale }))
            .collect();
        scales.drain(..scales.len().saturating_sub(32));
        root.insert("virtual_display_scales".into(), scales.into());
        true
    });
}

#[cfg(target_os = "linux")]
pub fn load_virtual_display_scale(identity: &str) -> Option<f64> {
    if identity.is_empty() {
        return None;
    }
    let root = read_aux()?;
    let scales = get_children(root.get("virtual_display_scales"));
    let (_, scale) = scales.into_iter().rev().find(|(_, item)| {
        item.get("identity")
            .is_some_and(|saved| text(saved) == identity)
    })?;
    parse_scale(scale)
        .map(|(_, scale)| scale)
        .filter(|scale| is_valid_scale(*scale))
}

#[cfg(target_os = "linux")]
pub fn clear_virtual_display_scales() {
    change_aux(|root| {
        root.shift_remove("virtual_display_scales");
        true
    });
}

/// The Linux desktop baseline, removed with `None`. Its consumer validates it.
#[cfg(target_os = "linux")]
pub fn save_linux_display_snapshot(snapshot: Option<&str>) -> bool {
    if snapshot.is_some_and(|snapshot| snapshot.is_empty() || snapshot.len() > 1024 * 1024) {
        return false;
    }
    change_aux(|root| {
        match snapshot {
            Some(snapshot) => root.insert("linux_display_topology".into(), snapshot.into()),
            None => root.shift_remove("linux_display_topology"),
        };
        true
    })
}

#[cfg(target_os = "linux")]
pub fn load_linux_display_snapshot() -> Option<String> {
    let snapshot = text(read_aux()?.get("linux_display_topology")?);
    (!snapshot.is_empty() && snapshot.len() <= 1024 * 1024).then_some(snapshot)
}

/// Hardens a directory holding private key material, true without doing anything off Windows
pub fn secure_private_directory(path: &Path) -> bool {
    #[cfg(windows)]
    return crate::win::secure_private_directory(path);
    #[cfg(not(windows))]
    {
        let _ = path;
        true
    }
}

/// Restores ACL inheritance on the config directories and their known files, which a previous
/// session history build could protect, then re-hardens their credential directories
#[cfg(windows)]
pub fn repair_permissions(config_file: &str) {
    let setting = |section, name| text(&crate::config::get_setting(section, name));
    let (sunshine, vibeshine) = (
        setting("nvhttp", "file_state"),
        setting("nvhttp", "vibeshine_file_state"),
    );
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    let roots: BTreeSet<PathBuf> = [&sunshine, &vibeshine]
        .into_iter()
        .filter_map(|file| Path::new(file).parent())
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .collect();
    let vibeshine_backup = if vibeshine.is_empty() {
        String::new()
    } else {
        backup(&vibeshine)
    };
    let mut targets: BTreeSet<PathBuf> = [
        config_file.to_owned(),
        setting("stream", "file_apps"),
        sunshine,
        vibeshine,
        vibeshine_backup,
        setting("sunshine", "credentials_file"),
    ]
    .into_iter()
    .filter(|file| !file.is_empty())
    .map(PathBuf::from)
    .filter(|file| roots.iter().any(|root| is_within(file, root)))
    .collect();
    for root in &roots {
        crate::win::enable_inheritance(root);
        for name in [
            "sunshine_state.json",
            "sunshine_state.json.bak",
            "vibeshine_state.json",
            "vibeshine_state.json.bak",
            "sunshine.conf",
            "apps.json",
        ] {
            targets.insert(root.join(name));
        }
    }
    for target in &targets {
        crate::win::enable_inheritance(target);
    }
    // Re-harden the private credentials directory (host TLS key) so that re-enabling
    // inheritance above cannot cascade a Users:(RX) ACE into it, and so an upgrade
    // that skipped the installer's icacls hardening is still secured at startup.
    for root in &roots {
        secure_private_directory(&root.join("credentials"));
    }
}

#[cfg(windows)]
fn is_within(path: &Path, root: &Path) -> bool {
    let normalize = |path: &Path| {
        std::path::absolute(path)
            .map(|path| path.to_string_lossy().replace('/', "\\").to_lowercase())
    };
    let (Ok(path), Ok(root)) = (normalize(path), normalize(root)) else {
        return false;
    };
    let root = if root.len() > 3 {
        root.trim_end_matches('\\')
    } else {
        &root
    };
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('\\'))
}
