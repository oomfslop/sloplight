use std::collections::{BTreeMap, BTreeSet};

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum HdrState {
    Disabled,
    Enabled,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Rational {
    pub numerator: u32,
    pub denominator: u32,
}

impl Rational {
    pub fn new(numerator: u32, denominator: u32) -> Self {
        Self {
            numerator,
            denominator,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum FloatingPoint {
    Double(f64),
    Rational(Rational),
}

impl Default for FloatingPoint {
    fn default() -> Self {
        Self::Double(0.0)
    }
}

impl FloatingPoint {
    pub fn to_f64(self) -> Option<f64> {
        match self {
            Self::Double(value) => Some(value),
            Self::Rational(r) => {
                (r.denominator != 0).then(|| f64::from(r.numerator) / f64::from(r.denominator))
            }
        }
    }
}

impl Serialize for FloatingPoint {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Double(value) => json!({"type": "double", "value": value}),
            Self::Rational(value) => json!({"type": "rational", "value": value}),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FloatingPoint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let field = |name: &str| {
            value
                .get(name)
                .ok_or_else(|| D::Error::custom(format!("key '{name}' not found")))
        };
        let kind = field("type")?
            .as_str()
            .ok_or_else(|| D::Error::custom("type must be a string"))?;
        let inner = field("value")?.clone();
        match kind {
            "double" => f64::deserialize(inner)
                .map(Self::Double)
                .map_err(D::Error::custom),
            "rational" => Rational::deserialize(inner)
                .map(Self::Rational)
                .map_err(D::Error::custom),
            other => Err(D::Error::custom(format!(
                "Could not parse variant from type {other}!"
            ))),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct EdidData {
    pub manufacturer_id: String,
    /// Hex, uppercase, 4 digits
    pub product_code: String,
    pub serial_number: u32,
}

impl EdidData {
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.is_empty() {
            return None;
        }
        if data.len() < 128 {
            log::warn!("EDID data size is too small: {}", data.len());
            return None;
        }
        if data[..8] != [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0] {
            log::warn!("EDID data does not contain fixed header.");
            return None;
        }
        if data[..128].iter().map(|&b| u32::from(b)).sum::<u32>() % 256 != 0 {
            log::warn!("EDID checksum verification failed.");
            return None;
        }
        let (a, b) = (data[8], data[9]);
        let id = [
            (a & 0x7c) >> 2,
            ((a & 0x03) << 3) + ((b & 0xe0) >> 5),
            b & 0x1f,
        ]
        .map(|c| b'@'.wrapping_add(c));
        if !id.iter().all(u8::is_ascii_uppercase) {
            log::warn!("EDID manufacturer id is out of range.");
            return None;
        }
        Some(Self {
            manufacturer_id: String::from_utf8_lossy(&id).into_owned(),
            product_code: format!("{:04X}", u16::from_le_bytes([data[10], data[11]])),
            serial_number: u32::from_le_bytes([data[12], data[13], data[14], data[15]]),
        })
    }
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub resolution: Resolution,
    pub resolution_scale: FloatingPoint,
    pub refresh_rate: FloatingPoint,
    pub primary: bool,
    pub origin_point: Point,
    pub hdr_state: Option<HdrState>,
}

#[derive(Clone, Default, PartialEq, Debug, Serialize, Deserialize)]
pub struct EnumeratedDevice {
    pub device_id: String,
    pub monitor_device_path: String,
    pub display_name: String,
    pub friendly_name: String,
    pub edid: Option<EdidData>,
    pub info: Option<DeviceInfo>,
    pub supported_refresh_rates: Vec<Rational>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum DevicePreparation {
    #[default]
    VerifyOnly,
    EnsureActive,
    EnsurePrimary,
    EnsureOnlyDisplay,
}

/// Every key is required, like libdisplaydevice's parser
#[derive(Clone, Default, PartialEq, Debug, Serialize, Deserialize)]
pub struct SingleDisplayConfiguration {
    pub device_id: String,
    pub device_prep: DevicePreparation,
    #[serde(deserialize_with = "Option::deserialize")]
    pub resolution: Option<Resolution>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub refresh_rate: Option<FloatingPoint>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub hdr_state: Option<HdrState>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct DisplayMode {
    pub resolution: Resolution,
    pub refresh_rate: Rational,
}

#[derive(Clone, Default, PartialEq, Debug)]
pub struct Snapshot {
    pub topology: Vec<Vec<String>>,
    pub modes: BTreeMap<String, DisplayMode>,
    pub hdr_states: BTreeMap<String, Option<HdrState>>,
    /// Empty when unknown
    pub primary_device: String,
    pub origins: BTreeMap<String, Point>,
}

#[derive(Clone, Default, PartialEq, Debug, Serialize)]
pub struct InitialState {
    pub topology: Vec<Vec<String>>,
    pub primary_devices: BTreeSet<String>,
}

#[derive(Clone, Default, PartialEq, Debug, Serialize)]
pub struct ModifiedState {
    pub topology: Vec<Vec<String>>,
    pub original_modes: BTreeMap<String, DisplayMode>,
    pub original_hdr_states: BTreeMap<String, Option<HdrState>>,
    pub original_primary_device: String,
}

impl ModifiedState {
    pub fn has_modifications(&self) -> bool {
        !self.original_modes.is_empty()
            || !self.original_hdr_states.is_empty()
            || !self.original_primary_device.is_empty()
    }
}

#[derive(Clone, Default, PartialEq, Debug, Serialize)]
pub struct ConfigState {
    pub initial: InitialState,
    pub modified: ModifiedState,
}

/// Compact JSON for logs
pub fn to_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// Indented JSON for logs
pub fn to_pretty_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

pub fn flatten_topology(topology: &[Vec<String>]) -> BTreeSet<String> {
    topology.iter().flatten().cloned().collect()
}

/// Compares frequencies, not their representation; invalid rates never match
pub fn equal_refresh_rates(lhs: Rational, rhs: Rational) -> bool {
    lhs.numerator != 0
        && rhs.numerator != 0
        && lhs.denominator != 0
        && rhs.denominator != 0
        && u64::from(lhs.numerator) * u64::from(rhs.denominator)
            == u64::from(rhs.numerator) * u64::from(lhs.denominator)
}

pub fn equal_display_modes(
    lhs: &BTreeMap<String, DisplayMode>,
    rhs: &BTreeMap<String, DisplayMode>,
) -> bool {
    lhs.len() == rhs.len()
        && lhs.iter().all(|(id, mode)| {
            rhs.get(id).is_some_and(|other| {
                mode.resolution == other.resolution
                    && equal_refresh_rates(mode.refresh_rate, other.refresh_rate)
            })
        })
}

pub fn fuzzy_compare_refresh_rates(lhs: Rational, rhs: Rational) -> bool {
    lhs.denominator > 0
        && rhs.denominator > 0
        && (f64::from(lhs.numerator) / f64::from(lhs.denominator)
            - f64::from(rhs.numerator) / f64::from(rhs.denominator))
        .abs()
            <= 0.9
}

pub fn fuzzy_compare_modes(lhs: &DisplayMode, rhs: &DisplayMode) -> bool {
    lhs.resolution == rhs.resolution
        && fuzzy_compare_refresh_rates(lhs.refresh_rate, rhs.refresh_rate)
}

pub fn is_topology_valid(topology: &[Vec<String>]) -> bool {
    if topology.is_empty() {
        log::warn!("Topology input is empty!");
        return false;
    }
    let mut seen = BTreeSet::new();
    for group in topology {
        // More than 2 duplicates break Windows' settings app
        if group.is_empty() || group.len() > 2 {
            log::warn!("Topology group is invalid!");
            return false;
        }
        for id in group {
            if !seen.insert(id) {
                log::warn!("Duplicate device ids found in topology!");
                return false;
            }
        }
    }
    true
}

/// Order of groups and of their members doesn't matter on Windows
pub fn is_topology_same(lhs: &[Vec<String>], rhs: &[Vec<String>]) -> bool {
    let sort = |topology: &[Vec<String>]| {
        let mut topology = topology.to_vec();
        topology.iter_mut().for_each(|group| group.sort());
        topology.sort();
        topology
    };
    sort(lhs) == sort(rhs)
}
