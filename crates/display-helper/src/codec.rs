//! Snapshot files, their filtering rules and the golden restore health marker; the format must
//! stay readable for snapshots saved by older releases

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use display::types::{
    DisplayMode, EnumeratedDevice, HdrState, Point, Rational, Resolution, Snapshot,
    equal_display_modes,
};
use log::{debug, info, warn};
use serde_json::{Value, json};

pub type LayoutRotations = BTreeMap<String, i32>;

#[derive(Clone, Default, Debug)]
pub struct ParsedSnapshot {
    pub snapshot: Snapshot,
    pub snapshot_version: i64,
    pub has_layout_data: bool,
    pub layout_rotations: LayoutRotations,
}

pub fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

pub fn normalize_device_id(id: &str) -> String {
    id.trim().to_ascii_lowercase()
}

pub fn normalize_rotation_degrees(degrees: i32) -> Option<i32> {
    let normalized = degrees.rem_euclid(360);
    (normalized % 90 == 0).then_some(normalized)
}

/// Device IDs of the topology, else of the modes
pub fn get_snapshot_devices(snapshot: &Snapshot) -> BTreeSet<String> {
    let devices = display::types::flatten_topology(&snapshot.topology);
    if devices.is_empty() {
        return snapshot.modes.keys().cloned().collect();
    }
    devices
}

pub fn canonical_topology(topology: &[Vec<String>]) -> Vec<Vec<String>> {
    let mut topology = topology.to_vec();
    topology.iter_mut().for_each(|group| group.sort());
    topology.sort();
    topology
}

/// Structural equality; origins only count when both have them
pub fn equal_snapshot(a: &Snapshot, b: &Snapshot) -> bool {
    a.topology == b.topology
        && equal_display_modes(&a.modes, &b.modes)
        && a.hdr_states == b.hdr_states
        && a.primary_device == b.primary_device
        && (a.origins.is_empty() || b.origins.is_empty() || a.origins == b.origins)
}

/// Unknown HDR, an empty primary and missing origins weren't requested; an empty mode map can't
/// confirm anything
pub fn recovery_snapshot_matches(current: &Snapshot, requested: &Snapshot) -> bool {
    !requested.modes.is_empty()
        && canonical_topology(&current.topology) == canonical_topology(&requested.topology)
        && equal_display_modes(&current.modes, &requested.modes)
        && (requested.primary_device.is_empty()
            || current.primary_device == requested.primary_device)
        && requested.hdr_states.iter().all(|(id, state)| {
            state.is_none()
                || current
                    .hdr_states
                    .get(id)
                    .is_some_and(|current| current.is_some() && current == state)
        })
        && requested
            .origins
            .iter()
            .all(|(id, origin)| current.origins.get(id) == Some(origin))
}

pub fn get_signature(snapshot: &Snapshot) -> String {
    let mut s = String::from("T:");
    for group in canonical_topology(&snapshot.topology) {
        s.push('[');
        for id in group {
            s.push_str(&id);
            s.push(',');
        }
        s.push(']');
    }
    s.push_str(";M:");
    for (id, mode) in &snapshot.modes {
        let r = mode.refresh_rate;
        s.push_str(&format!(
            "{id}={}x{}@{}/{};",
            mode.resolution.width, mode.resolution.height, r.numerator, r.denominator
        ));
    }
    s.push_str(";H:");
    for (id, state) in &snapshot.hdr_states {
        let state = match state {
            None => "unknown",
            Some(HdrState::Enabled) => "on",
            Some(HdrState::Disabled) => "off",
        };
        s.push_str(&format!("{id}={state};"));
    }
    s.push_str(";P:");
    s.push_str(&snapshot.primary_device);
    s.push_str(";O:");
    for (id, origin) in &snapshot.origins {
        s.push_str(&format!("{id}={},{};", origin.x, origin.y));
    }
    s
}

pub fn is_virtual_display_device(device: &EnumeratedDevice) -> bool {
    let named = [
        &device.device_id,
        &device.display_name,
        &device.friendly_name,
    ]
    .iter()
    .any(|field| {
        contains_ignore_case(field, "SunshineVirtualDisplay")
            || contains_ignore_case(field, "Sunshine Virtual Display")
    });
    // SDD is our virtual display driver, SMK is SudoVDA
    named
        || device.edid.as_ref().is_some_and(|edid| {
            edid.manufacturer_id.eq_ignore_ascii_case("SDD")
                || edid.manufacturer_id.eq_ignore_ascii_case("SMK")
        })
}

pub fn is_active_display_device(device: &EnumeratedDevice) -> bool {
    device.info.is_some() || !device.display_name.is_empty()
}

fn join_quoted(items: impl IntoIterator<Item = impl AsRef<str>>, separator: &str) -> String {
    items
        .into_iter()
        .map(|item| format!("\"{}\"", item.as_ref()))
        .collect::<Vec<_>>()
        .join(separator)
}

/// The hand-written on-disk format, which never escapes IDs
pub fn serialize_snapshot(snapshot: &Snapshot, layouts: &LayoutRotations) -> String {
    let topology = snapshot
        .topology
        .iter()
        .map(|group| format!("[{}]", join_quoted(group, ",")))
        .collect::<Vec<_>>()
        .join(",");
    let entries = |items: Vec<String>| {
        items
            .iter()
            .map(|item| format!("\n    {item}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let modes = entries(
        snapshot
            .modes
            .iter()
            .map(|(id, m)| {
                format!(
                    "\"{id}\": {{ \"w\": {}, \"h\": {}, \"num\": {}, \"den\": {} }}",
                    m.resolution.width,
                    m.resolution.height,
                    m.refresh_rate.numerator,
                    m.refresh_rate.denominator
                )
            })
            .collect(),
    );
    let hdr = entries(
        snapshot
            .hdr_states
            .iter()
            .map(|(id, state)| {
                let state = match state {
                    None => "null",
                    Some(HdrState::Enabled) => "\"on\"",
                    Some(HdrState::Disabled) => "\"off\"",
                };
                format!("\"{id}\": {state}")
            })
            .collect(),
    );
    let origins = entries(
        snapshot
            .origins
            .iter()
            .map(|(id, p)| format!("\"{id}\": {{ \"x\": {}, \"y\": {} }}", p.x, p.y))
            .collect(),
    );
    let layouts = entries(
        layouts
            .iter()
            .map(|(id, r)| format!("\"{id}\": {{ \"rotation\": {r} }}"))
            .collect(),
    );
    format!(
        "{{\n  \"snapshot_version\": 2,\n  \"topology\": [{topology}],\n  \"modes\": {{{modes}\n  }},\n  \"hdr\": {{{hdr}\n  }},\n  \"primary\": \"{}\",\n  \"origins\": {{{origins}\n  }},\n  \"layouts\": {{{layouts}\n  }}\n}}",
        snapshot.primary_device
    )
}

/// Everything after the colon following the first occurrence of "key"
fn find_section<'a>(data: &'a str, key: &str) -> &'a str {
    let Some(at) = data.find(&format!("\"{key}\"")) else {
        return "";
    };
    data[at..]
        .find(':')
        .map_or("", |colon| &data[at + colon + 1..])
}

/// C's strtol: leading whitespace, an optional sign, then digits; None without digits
fn parse_c_integer(text: &str) -> Option<i64> {
    let text = text.trim_start();
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let end = digits
        .bytes()
        .position(|c| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    let value = digits[..end].parse::<i64>().ok()?;
    Some(if negative { -value } else { value })
}

/// The number after "key": in an object; 0 when absent, None when unparsable like std::stoul
fn parse_number_field(object: &str, key: &str) -> Option<i64> {
    let Some(at) = object.find(key) else {
        return Some(0);
    };
    let Some(colon) = object[at..].find(':') else {
        return Some(0);
    };
    parse_c_integer(&object[at + colon + 1..])
}

fn parse_topology_field(section: &str) -> Vec<Vec<String>> {
    let bytes = section.as_bytes();
    let mut topology = Vec::new();
    let Some(mut i) = section.find('[') else {
        return topology;
    };
    i += 1;
    while i < bytes.len() && bytes[i] != b']' {
        while i < bytes.len() && bytes[i] != b'[' && bytes[i] != b']' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b']' {
            break;
        }
        i += 1;
        let mut group = Vec::new();
        while i < bytes.len() && bytes[i] != b']' {
            while i < bytes.len() && bytes[i] != b'"' && bytes[i] != b']' {
                i += 1;
            }
            if i >= bytes.len() || bytes[i] == b']' {
                break;
            }
            let Some(end) = section[i + 1..].find('"').map(|e| i + 1 + e) else {
                break;
            };
            group.push(section[i + 1..end].to_owned());
            i = end + 1;
        }
        while i < bytes.len() && bytes[i] != b']' {
            i += 1;
        }
        if i < bytes.len() {
            i += 1;
        }
        topology.push(group);
    }
    topology
}

/// `{"id": {...}, ...}` entries, each object up to its first closing brace
fn parse_object_entries(section: &str) -> Vec<(String, &str)> {
    let bytes = section.as_bytes();
    let mut entries = Vec::new();
    let Some(mut i) = section.find('{') else {
        return entries;
    };
    i += 1;
    while i < bytes.len() && bytes[i] != b'}' {
        while i < bytes.len() && bytes[i] != b'"' && bytes[i] != b'}' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'}' {
            break;
        }
        let Some(quote) = section[i + 1..].find('"').map(|e| i + 1 + e) else {
            break;
        };
        let id = section[i + 1..quote].to_owned();
        let Some(open) = section[quote..].find('{').map(|e| quote + e) else {
            break;
        };
        let Some(close) = section[open..].find('}').map(|e| open + e) else {
            break;
        };
        entries.push((id, &section[open..close]));
        i = close + 1;
    }
    entries
}

fn parse_modes_field(section: &str) -> Option<BTreeMap<String, DisplayMode>> {
    let mut modes = BTreeMap::new();
    for (id, object) in parse_object_entries(section) {
        let field = |key| {
            parse_number_field(object, key)
                .filter(|v| v.unsigned_abs() <= u64::from(u32::MAX))
                .map(|v| v as u32)
        };
        modes.entry(id).or_insert(DisplayMode {
            resolution: Resolution {
                width: field("\"w\"")?,
                height: field("\"h\"")?,
            },
            refresh_rate: Rational::new(field("\"num\"")?, field("\"den\"")?),
        });
    }
    Some(modes)
}

fn parse_origins_field(section: &str) -> Option<BTreeMap<String, Point>> {
    let mut origins = BTreeMap::new();
    for (id, object) in parse_object_entries(section) {
        let field = |key| parse_number_field(object, key).and_then(|v| i32::try_from(v).ok());
        origins.entry(id).or_insert(Point {
            x: field("\"x\"")?,
            y: field("\"y\"")?,
        });
    }
    Some(origins)
}

fn parse_hdr_field(section: &str) -> BTreeMap<String, Option<HdrState>> {
    let bytes = section.as_bytes();
    let mut states = BTreeMap::new();
    let Some(mut i) = section.find('{') else {
        return states;
    };
    i += 1;
    while i < bytes.len() && bytes[i] != b'}' {
        while i < bytes.len() && bytes[i] != b'"' && bytes[i] != b'}' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'}' {
            break;
        }
        let Some(quote) = section[i + 1..].find('"').map(|e| i + 1 + e) else {
            break;
        };
        let id = section[i + 1..quote].to_owned();
        let Some(colon) = section[quote..].find(':').map(|e| quote + e) else {
            break;
        };
        i = colon + 1;
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'"') {
            i += 1;
        }
        let state = if section[i..].starts_with("on") {
            Some(HdrState::Enabled)
        } else if section[i..].starts_with("off") {
            Some(HdrState::Disabled)
        } else {
            None
        };
        states.entry(id).or_insert(state);
        while i < bytes.len() && bytes[i] != b',' && bytes[i] != b'}' {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b',' {
            i += 1;
        }
    }
    states
}

fn parse_layout_rotation(value: &Value) -> Option<i32> {
    match value {
        Value::Number(n) => normalize_rotation_degrees(i32::try_from(n.as_i64()?).ok()?),
        Value::String(name) => match name.to_ascii_lowercase().as_str() {
            "landscape" => Some(0),
            "portrait" => Some(90),
            "landscape_flipped" | "landscape_inverted" => Some(180),
            "portrait_flipped" | "portrait_inverted" => Some(270),
            _ => None,
        },
        Value::Object(object) => object.get("rotation").and_then(parse_layout_rotation),
        _ => None,
    }
}

/// The lenient scanner older releases used; None where they threw
pub fn parse_snapshot_text(data: &str) -> Option<ParsedSnapshot> {
    let mut parsed = ParsedSnapshot {
        snapshot_version: 1,
        ..Default::default()
    };
    let root = serde_json::from_str::<Value>(data).ok();
    if let Some(version) = root
        .as_ref()
        .and_then(|root| root.get("snapshot_version"))
        .and_then(Value::as_i64)
    {
        parsed.snapshot_version = version.max(1);
    }
    if let Some(Value::Object(layouts)) = root.as_ref().and_then(|root| root.get("layouts")) {
        parsed.has_layout_data = true;
        for (id, value) in layouts {
            if let Some(rotation) = parse_layout_rotation(value).filter(|_| !id.is_empty()) {
                parsed.layout_rotations.insert(id.clone(), rotation);
            }
        }
    }
    let primary = find_section(data, "primary");
    if let Some(start) = primary.find('"')
        && let Some(end) = primary[start + 1..].find('"')
    {
        parsed.snapshot.primary_device = primary[start + 1..start + 1 + end].to_owned();
    }
    parsed.snapshot.topology = parse_topology_field(find_section(data, "topology"));
    parsed.snapshot.modes = parse_modes_field(find_section(data, "modes"))?;
    parsed.snapshot.hdr_states = parse_hdr_field(find_section(data, "hdr"));
    parsed.snapshot.origins = parse_origins_field(find_section(data, "origins"))?;
    Some(parsed)
}

pub fn has_restore_payload(data: &str) -> bool {
    !parse_topology_field(find_section(data, "topology")).is_empty()
        && parse_modes_field(find_section(data, "modes")).is_some_and(|modes| !modes.is_empty())
}

fn get_enumerated_id(device: &EnumeratedDevice) -> &str {
    if device.device_id.is_empty() {
        &device.display_name
    } else {
        &device.device_id
    }
}

fn retain_devices(snapshot: &mut Snapshot, allowed: impl Fn(&str) -> bool) {
    snapshot.topology = snapshot
        .topology
        .iter()
        .map(|group| {
            group
                .iter()
                .filter(|id| allowed(id))
                .cloned()
                .collect::<Vec<_>>()
        })
        .filter(|group| !group.is_empty())
        .collect();
    snapshot.modes.retain(|id, _| allowed(id));
    snapshot.hdr_states.retain(|id, _| allowed(id));
    snapshot.origins.retain(|id, _| allowed(id));
}

/// Omits virtual displays and exclusions; rejects a capture that lost a physical topology device
/// or has nothing restorable left
pub fn filter_snapshot_for_save(
    mut snapshot: Snapshot,
    devices: &[EnumeratedDevice],
    exclusions: &[String],
) -> Result<Snapshot, String> {
    let exclusions: Vec<String> = exclusions
        .iter()
        .map(|id| normalize_device_id(id))
        .collect();
    let is_excluded =
        |id: &str| !exclusions.is_empty() && exclusions.contains(&normalize_device_id(id));
    if snapshot.modes.is_empty() {
        return Err("mode set is empty".to_owned());
    }
    let mut valid = BTreeSet::new();
    let mut enumerated = Vec::new();
    let mut active_virtual = Vec::new();
    let mut virtual_ids = BTreeSet::new();
    for device in devices {
        let id = get_enumerated_id(device);
        if !id.is_empty() {
            let name = if device.display_name.is_empty() {
                "<empty>"
            } else {
                &device.display_name
            };
            enumerated.push(format!("{id}(display_name={name})"));
        }
        if is_virtual_display_device(device) {
            if !id.is_empty() {
                virtual_ids.insert(id.to_owned());
                if is_active_display_device(device) {
                    active_virtual.push(id.to_owned());
                }
            }
            continue;
        }
        if !device.display_name.is_empty() && !id.is_empty() {
            valid.insert(id.to_owned());
        }
    }
    if !active_virtual.is_empty() {
        // A virtual display can appear between the snapshot request and this capture; the
        // physical devices still make a valid baseline
        info!(
            "Display snapshot: excluding active virtual display device(s): [{}]",
            active_virtual.join(", ")
        );
    }
    if !exclusions.is_empty() {
        let excluded: Vec<String> = valid.iter().filter(|id| is_excluded(id)).cloned().collect();
        if !excluded.is_empty() {
            info!(
                "Display snapshot: excluding devices from snapshot: [{}]",
                excluded.join(", ")
            );
        }
        valid.retain(|id| !is_excluded(id));
        if valid.is_empty() {
            return Err("all devices are excluded".to_owned());
        }
    }
    // Saving only the remaining paths would make a transient loss permanent on restore
    for id in snapshot.topology.iter().flatten() {
        if !valid.contains(id) && !is_excluded(id) && !virtual_ids.contains(id) {
            return Err(format!(
                "physical topology device lost during capture: {id}"
            ));
        }
    }
    retain_devices(&mut snapshot, |id| valid.contains(id));
    if snapshot.topology.is_empty() {
        if !enumerated.is_empty() {
            debug!(
                "Display snapshot save rejected details: enumerated_devices=[{}]",
                enumerated.join(", ")
            );
        }
        return Err("no devices with valid display_name".to_owned());
    }
    if !valid.contains(&snapshot.primary_device) {
        snapshot.primary_device.clear();
    }
    Ok(snapshot)
}

/// Rejects snapshots with an active virtual display or a missing non-excluded device, then drops
/// the exclusions. Inactive devices have no display name, so only their IDs must match.
pub fn filter_loaded_snapshot(
    mut loaded: ParsedSnapshot,
    devices: &[EnumeratedDevice],
    exclusions: &[String],
    source: &str,
) -> Option<ParsedSnapshot> {
    let exclusions: BTreeSet<String> = exclusions
        .iter()
        .map(|id| normalize_device_id(id))
        .collect();
    let mut valid = BTreeSet::new();
    let mut active_virtual = BTreeSet::new();
    let mut excluded = Vec::new();
    let mut enumerated = Vec::new();
    for device in devices {
        let id = get_enumerated_id(device);
        if id.is_empty() {
            continue;
        }
        enumerated.push(id.to_owned());
        let normalized = normalize_device_id(id);
        if is_virtual_display_device(device) {
            if is_active_display_device(device) {
                active_virtual.insert(normalized);
            }
            continue;
        }
        if exclusions.contains(&normalized) {
            excluded.push(id.to_owned());
            continue;
        }
        valid.insert(normalized);
    }
    let snapshot = &mut loaded.snapshot;
    if let Some(id) = snapshot
        .topology
        .iter()
        .flatten()
        .find(|id| active_virtual.contains(&normalize_device_id(id)))
    {
        warn!(
            "Snapshot load rejected: snapshot contains active virtual display device {id} for path={source}"
        );
        return None;
    }
    let exclusion_list = exclusions.iter().cloned().collect::<Vec<_>>().join(", ");
    if valid.is_empty() {
        warn!("Snapshot load rejected: no valid devices available for path={source}");
        debug!(
            "Snapshot load rejected details: enumerated_devices=[{}], exclusions=[{exclusion_list}]",
            enumerated.join(", ")
        );
        return None;
    }
    // A partial topology can strand the remaining monitors in the wrong layout
    for id in snapshot.topology.iter().flatten() {
        let normalized = normalize_device_id(id);
        if exclusions.contains(&normalized) {
            excluded.push(id.clone());
        } else if !valid.contains(&normalized) {
            warn!(
                "Snapshot load rejected: baseline device is no longer available: {id} for path={source}"
            );
            debug!(
                "Snapshot load rejected details: present_devices=[{}], exclusions=[{exclusion_list}]",
                valid.iter().cloned().collect::<Vec<_>>().join(", ")
            );
            return None;
        }
    }
    let allowed = |id: &str| {
        let normalized = normalize_device_id(id);
        valid.contains(&normalized) && !exclusions.contains(&normalized)
    };
    let devices_before: BTreeSet<String> = snapshot.topology.iter().flatten().cloned().collect();
    retain_devices(snapshot, allowed);
    if snapshot.topology.is_empty() {
        warn!("Snapshot load rejected: all devices filtered for path={source}");
        debug!(
            "Snapshot load rejected details: snapshot_devices=[{}], present_devices=[{}], exclusions=[{exclusion_list}]",
            devices_before.into_iter().collect::<Vec<_>>().join(", "),
            valid.iter().cloned().collect::<Vec<_>>().join(", ")
        );
        return None;
    }
    loaded.layout_rotations.retain(|id, _| allowed(id));
    if loaded.layout_rotations.is_empty() {
        loaded.has_layout_data = false;
    }
    let snapshot = &mut loaded.snapshot;
    if !snapshot.primary_device.is_empty() && !allowed(&snapshot.primary_device) {
        snapshot.primary_device.clear();
    }
    if !excluded.is_empty() {
        excluded.sort();
        excluded.dedup();
        info!(
            "Snapshot load: excluded devices filtered from {source}: [{}]",
            excluded.join(", ")
        );
    }
    Some(loaded)
}

pub fn read_text(path: &Path) -> Option<String> {
    fs::read(path)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// Through a .tmp file, renamed when the target doesn't exist yet, else copied over it
pub fn write_text_atomically(path: &Path, text: &str) -> bool {
    if path.as_os_str().is_empty() {
        return false;
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    if fs::write(&temporary, text).is_err() {
        let _ = fs::remove_file(&temporary);
        return false;
    }
    if !path.exists() && fs::rename(&temporary, path).is_ok() {
        return true;
    }
    if fs::copy(&temporary, path).is_err() {
        return false;
    }
    let _ = fs::remove_file(&temporary);
    true
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Tier {
    Current,
    Previous,
    Golden,
}

pub struct Storage {
    pub current: PathBuf,
    pub previous: PathBuf,
    pub golden: PathBuf,
}

impl Storage {
    pub fn get_path(&self, tier: Tier) -> &Path {
        match tier {
            Tier::Current => &self.current,
            Tier::Previous => &self.previous,
            Tier::Golden => &self.golden,
        }
    }

    pub fn load_with_metadata(&self, tier: Tier) -> Option<ParsedSnapshot> {
        let loaded = parse_snapshot_text(&read_text(self.get_path(tier))?)?;
        (!loaded.snapshot.topology.is_empty() || !loaded.snapshot.modes.is_empty())
            .then_some(loaded)
    }

    pub fn load(&self, tier: Tier) -> Option<Snapshot> {
        self.load_with_metadata(tier).map(|loaded| loaded.snapshot)
    }

    pub fn save(&self, tier: Tier, snapshot: &Snapshot, layouts: &LayoutRotations) -> bool {
        write_text_atomically(self.get_path(tier), &serialize_snapshot(snapshot, layouts))
    }

    pub fn remove(&self, tier: Tier) -> bool {
        fs::remove_file(self.get_path(tier)).is_ok()
    }

    pub fn exists(&self, tier: Tier) -> bool {
        self.get_path(tier).exists()
    }
}

#[derive(Default)]
struct GoldenIssue {
    pending: bool,
    reason: String,
}

/// Warns that the golden snapshot may be out of date only after 3 unresolved restores over 72 h
pub struct GoldenHealth {
    path: PathBuf,
    issue: Mutex<GoldenIssue>,
}

const GOLDEN_FAILURE_THRESHOLD: u64 = 3;
const GOLDEN_FAILURE_WINDOW_HOURS: i64 = 72;

impl GoldenHealth {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            issue: Mutex::default(),
        }
    }

    pub fn clear_status(&self, reason: &str) {
        self.reset_request_tracking();
        if fs::remove_file(&self.path).is_ok() {
            info!("Golden restore health reset ({reason}).");
        }
    }

    pub fn reset_request_tracking(&self) {
        *self.issue.lock().unwrap() = GoldenIssue::default();
    }

    pub fn note_issue(&self, reason: &str) {
        *self.issue.lock().unwrap() = GoldenIssue {
            pending: true,
            reason: if reason.is_empty() {
                "restore_failed".to_owned()
            } else {
                reason.to_owned()
            },
        };
    }

    pub fn register_unresolved(&self, context: &str) {
        let reason = {
            let mut issue = self.issue.lock().unwrap();
            if !issue.pending {
                return;
            }
            let reason = std::mem::take(&mut issue.reason);
            issue.pending = false;
            if reason.is_empty() {
                "restore_failed".to_owned()
            } else {
                reason
            }
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let previous =
            read_text(&self.path).and_then(|text| serde_json::from_str::<Value>(&text).ok());
        let previous = previous.as_ref().and_then(Value::as_object);
        let first_failure = previous
            .and_then(|p| p.get("first_failure_unix_ms"))
            .and_then(Value::as_i64)
            .unwrap_or(now);
        let failures = previous
            .and_then(|p| p.get("unresolved_restore_attempts"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        let unresolved = (now - first_failure).max(0);
        let should_warn = failures >= GOLDEN_FAILURE_THRESHOLD
            && unresolved >= GOLDEN_FAILURE_WINDOW_HOURS * 3_600_000;
        // Alphabetical, so the order is the same with or without serde_json's preserve_order
        let status = json!({
            "failure_threshold": GOLDEN_FAILURE_THRESHOLD,
            "failure_window_hours": GOLDEN_FAILURE_WINDOW_HOURS,
            "first_failure_unix_ms": first_failure,
            "last_failure_reason": reason,
            "latest_failure_unix_ms": now,
            "reason": if should_warn { "restore_failed_for_days" } else { &reason },
            "snapshot_out_of_date": should_warn,
            "unresolved_restore_attempts": failures,
            "updated_at_unix_ms": now,
        });
        let text = serde_json::to_string_pretty(&status).unwrap_or_default() + "\n";
        if !write_text_atomically(&self.path, &text) {
            warn!(
                "Golden restore remained unresolved ({context}), but failed to write restore health marker."
            );
            return;
        }
        if should_warn {
            warn!(
                "Golden restore has remained unresolved for {}h across {failures} restore request(s); marking saved display snapshot as possibly out of date.",
                unresolved / 3_600_000
            );
        } else {
            info!(
                "Golden restore remained unresolved ({context}) ({reason}); observing for {GOLDEN_FAILURE_THRESHOLD} attempts over {GOLDEN_FAILURE_WINDOW_HOURS}h before warning."
            );
        }
    }
}
