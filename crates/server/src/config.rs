//! sunshine.conf: its `key = value` format, defaults, validation and persistence.
//!
//! The quirks of the original parsers (case-sensitive booleans, digit-by-digit integers,
//! first-wins duplicate keys) are kept so existing files keep their meaning.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fs;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Mutex;

use log::{error, info, warn};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};

use crate::state;

pub type Vars = BTreeMap<String, String>;

static LOGGED_SETTINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static SETTINGS: Mutex<Value> = Mutex::new(Value::Null);
static APPDATA: Mutex<String> = Mutex::new(String::new());

fn is_endline(c: u8) -> bool {
    c == b'\r' || c == b'\n'
}

fn is_space_tab(c: u8) -> bool {
    c == b' ' || c == b'\t'
}

fn is_whitespace(c: u8) -> bool {
    is_space_tab(c) || is_endline(c)
}

/// C `isspace`
fn is_c_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r')
}

fn find(text: &[u8], from: usize, to: usize, pred: impl Fn(u8) -> bool) -> usize {
    (from..to).find(|&i| pred(text[i])).unwrap_or(to)
}

fn strip_comments(text: &[u8], mut pos: usize, end: usize) -> String {
    let mut result = Vec::new();
    while pos != end {
        let comment = find(text, pos, end, |c| c == b'#');
        result.extend_from_slice(&text[pos..comment]);
        pos = find(text, comment, end, is_endline);
    }
    String::from_utf8_lossy(&result).into_owned()
}

fn skip_list(text: &[u8], mut pos: usize, end: usize) -> usize {
    let mut depth = 1;
    while pos != end && depth != 0 {
        match text[pos] {
            b'[' => depth += 1,
            b']' => depth -= 1,
            _ => {}
        }
        pos += 1;
    }
    pos
}

fn parse_option(text: &[u8], begin: usize, end: usize) -> (usize, Option<(String, String)>) {
    let begin = find(text, begin, end, |c| !is_whitespace(c));
    let mut endl = find(text, begin, end, is_endline);
    let mut endc = find(text, begin, endl, |c| c == b'#');
    while endc > begin && is_whitespace(text[endc - 1]) {
        endc -= 1;
    }
    let eq = find(text, begin, endc, |c| c == b'=');
    if eq == endc || eq == begin {
        return (endl, None);
    }
    let mut end_name = eq;
    while end_name > begin && is_space_tab(text[end_name - 1]) {
        end_name -= 1;
    }
    let begin_val = find(text, eq + 1, endc, |c| !is_space_tab(c));
    if begin_val == endl {
        return (endl, None);
    }
    // Lists may span lines
    if text[begin_val] == b'[' {
        endl = skip_list(text, begin_val + 1, end);
        if endl == end && end == begin_val + 1 {
            warn!(
                "config: Missing ']' in config option: {}",
                strip_comments(text, begin, end_name)
            );
            return (endl, None);
        }
    }
    let name = strip_comments(text, begin, end_name);
    (endl, Some((name, strip_comments(text, begin_val, endl))))
}

/// Values keep trailing spaces and the first of repeated keys wins. Keys lose any leading
/// non-identifier bytes, such as a byte order mark.
pub fn parse(text: &str) -> Vars {
    let text = text.as_bytes();
    let mut vars = Vars::new();
    let mut pos = 0;
    while pos < text.len() {
        let (endl, var) = parse_option(text, pos, text.len());
        pos = endl;
        if pos != text.len() {
            pos += if text[pos] == b'\r' { 2 } else { 1 };
        }
        if let Some((name, value)) = var {
            let name = name.trim_start_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
            if !name.is_empty() {
                vars.entry(name.to_owned()).or_insert(value);
            }
        }
    }
    vars
}

fn to_digit(c: u8) -> i64 {
    i64::from(c as i8) - i64::from(b'0')
}

/// Every byte counts as a digit, as in the original parser.
fn parse_decimal(value: &[u8]) -> i64 {
    let Some((&first, rest)) = value.split_first() else {
        return 0;
    };
    let mut result = 0i64;
    let mut multiplier = 1i64;
    for &c in rest.iter().rev() {
        result = result.wrapping_add(to_digit(c).wrapping_mul(multiplier));
        multiplier = multiplier.wrapping_mul(10);
    }
    if first == b'-' {
        result.wrapping_neg()
    } else {
        result.wrapping_add(to_digit(first).wrapping_mul(multiplier))
    }
}

/// Little-endian bytes from pairs of hex digits counted from the end; any letter is a digit.
fn parse_hex(value: &[u8]) -> i32 {
    let digits: Vec<u8> = value
        .iter()
        .filter_map(|&c| match c {
            b'0'..=b'9' => Some(c - b'0'),
            _ if (c | 32).is_ascii_lowercase() => Some((c | 32) - b'a' + 10),
            _ => None,
        })
        .collect();
    let mut bytes = [0u8; 4];
    for (byte, pair) in bytes.iter_mut().zip(digits.rchunks_exact(2)) {
        *byte = (pair[0] << 4) | pair[1];
    }
    i32::from_le_bytes(bytes)
}

pub fn parse_int(value: &str) -> i32 {
    let mut value = value.as_bytes();
    if value.len() >= 2 && value[0] == b'"' {
        value = &value[1..value.len() - 1];
    }
    match value.strip_prefix(b"0x") {
        Some(hex) => parse_hex(hex),
        None => parse_decimal(value) as i32,
    }
}

pub fn parse_bool(value: &str) -> bool {
    matches!(value, "true" | "yes" | "enable" | "enabled" | "on") || value.contains('1')
}

/// `strtod`: the longest numeric prefix, in the C locale of the process.
fn parse_double(value: &str) -> Option<f64> {
    let text = CString::new(value.split('\0').next().unwrap_or_default()).ok()?;
    let mut end = ptr::null_mut();
    let result = unsafe { libc::strtod(text.as_ptr(), &mut end) };
    (end.cast_const() != text.as_ptr()).then_some(result)
}

fn to_lowercase_trimmed(value: &str) -> String {
    value.trim_matches(is_c_space).to_ascii_lowercase()
}

fn position(value: &str, names: &[&str]) -> Option<usize> {
    names.iter().position(|name| *name == value)
}

struct Reader(Vars);

impl Reader {
    fn take(&mut self, name: &str) -> Option<String> {
        self.0.remove(name)
    }

    fn take_nonempty(&mut self, name: &str) -> Option<String> {
        self.take(name).filter(|value| !value.is_empty())
    }

    fn string(&mut self, name: &str, default: &str) -> String {
        self.take(name).unwrap_or_else(|| default.into())
    }

    fn restricted(&mut self, name: &str, allowed: &[&str], default: &str) -> String {
        self.take(name)
            .filter(|value| allowed.contains(&value.as_str()))
            .unwrap_or_else(|| default.into())
    }

    fn int(&mut self, name: &str) -> Option<i32> {
        self.take(name).map(|value| parse_int(&value))
    }

    fn int_between(&mut self, name: &str, range: RangeInclusive<i32>) -> Option<i32> {
        self.int(name).filter(|value| range.contains(value))
    }

    fn bool(&mut self, name: &str, default: bool) -> bool {
        self.take_nonempty(name)
            .map_or(default, |value| parse_bool(&value))
    }

    fn double_between(&mut self, name: &str, range: RangeInclusive<f64>) -> Option<f64> {
        self.take_nonempty(name)
            .and_then(|value| parse_double(&value))
            .filter(|value| range.contains(value))
    }

    /// Enum ordinals are positions in `names`.
    fn choice(&mut self, name: &str, names: &[&str], default: usize, unknown: usize) -> usize {
        self.take_nonempty(name)
            .map_or(default, |value| position(&value, names).unwrap_or(unknown))
    }

    fn list(&mut self, name: &str) -> Option<Vec<String>> {
        self.take_nonempty(name).map(|value| split_list(&value))
    }

    fn path(
        &mut self,
        name: &str,
        current: String,
        appdata: &Path,
    ) -> Result<String, &'static CStr> {
        let path = Path::new(appdata).join(self.take_nonempty(name).unwrap_or(current));
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty())
            && let Err(e) = fs::create_dir_all(dir)
        {
            error!("config: couldn't create {}: {e}", dir.display());
            return Err(c"couldn't create a configured directory");
        }
        Ok(path.to_string_lossy().into_owned())
    }
}

/// `[a, b, [c, d]]` or `a, b`; items keep trailing spaces.
fn split_list(value: &str) -> Vec<String> {
    let text = value.as_bytes();
    let end = text.len();
    let skip_whitespace = |pos| find(text, pos, end, |c| !is_whitespace(c));
    let mut items = Vec::new();
    let mut begin = skip_whitespace(usize::from(text[0] == b'['));
    let mut pos = begin;
    while pos < end {
        match text[pos] {
            b'[' => pos = skip_list(text, pos + 1, end) + 1,
            b']' => break,
            b',' => {
                items.push(String::from_utf8_lossy(&text[begin..pos]).into_owned());
                begin = skip_whitespace(pos + 1);
                pos = begin;
            }
            _ => pos += 1,
        }
    }
    if pos != begin {
        items.push(String::from_utf8_lossy(&text[begin..pos.min(end)]).into_owned());
    }
    items
}

/// Comma-separated or a JSON array of IDs or `{device_id}`/`{id}` objects, optionally under
/// `exclude_devices` or `devices`.
fn parse_device_ids(value: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut add = |id: &str| {
        let id = id.trim_matches(is_c_space);
        let id = if id.len() >= 2 && id.starts_with('"') && id.ends_with('"') {
            &id[1..id.len() - 1]
        } else {
            id
        };
        if !id.is_empty() {
            ids.push(id.to_owned());
        }
    };
    let Ok(json) = serde_json::from_str::<Value>(value) else {
        value.split(',').for_each(add);
        return ids;
    };
    let list = match &json {
        Value::Object(object) => object
            .get("exclude_devices")
            .or_else(|| object.get("devices")),
        other => Some(other),
    };
    for item in list.and_then(Value::as_array).into_iter().flatten() {
        let is_string = |value: &&Value| value.is_string();
        let id = match item {
            Value::Object(object) => object
                .get("device_id")
                .filter(is_string)
                .or_else(|| object.get("id").filter(is_string)),
            other => Some(other).filter(is_string),
        };
        if let Some(id) = id.and_then(Value::as_str) {
            add(id);
        }
    }
    ids
}

fn parse_mode_remapping(value: &str) -> Option<Value> {
    let json: Value = serde_json::from_str(value).ok()?;
    let entries = |name| {
        let entries = state::get_children(Some(json.get(name)?)).into_iter();
        let entries = entries.map(|(_, entry)| {
            let field = |key| entry.get(key).map(state::text).unwrap_or_default();
            json!({
                "requested_resolution": field("requested_resolution"),
                "requested_fps": field("requested_fps"),
                "final_resolution": field("final_resolution"),
                "final_refresh_rate": field("final_refresh_rate"),
            })
        });
        Some(entries.collect::<Vec<_>>())
    };
    Some(json!({
        "mixed": entries("mixed")?,
        "resolution_only": entries("resolution_only")?,
        "refresh_rate_only": entries("refresh_rate_only")?,
    }))
}

fn parse_prep_cmds(value: &str) -> Option<Vec<Value>> {
    let json: Value = serde_json::from_str(value).ok()?;
    let commands = state::get_children(Some(&json))
        .into_iter()
        .map(|(_, command)| {
            let field = |key| command.get(key).map(state::text).unwrap_or_default();
            json!({
                "do_cmd": field("do"),
                "undo_cmd": field("undo"),
                "elevated": command.get("elevated").and_then(state::get_flag).unwrap_or(false),
            })
        });
    Some(commands.collect())
}

fn parse_hotkey(value: &str) -> i32 {
    let lower = to_lowercase_trimmed(value);
    if matches!(lower.as_str(), "" | "disabled" | "none" | "off") {
        return 0;
    }
    let key = lower.strip_prefix("vk_").unwrap_or(&lower);
    let virtual_key = |code: i32| if (1..=0xFF).contains(&code) { code } else { 0 };
    if key.len() > 2
        && let Some(hex) = key.strip_prefix("0x")
    {
        return virtual_key(parse_hex(hex.as_bytes()));
    }
    if key.len() >= 2
        && let Some(number) = key.strip_prefix('f')
    {
        let number = parse_decimal(number.as_bytes()) as i32;
        if (1..=24).contains(&number) {
            return 0x70 + number - 1;
        }
    }
    match key.as_bytes() {
        [c] if c.is_ascii_lowercase() => i32::from(c.to_ascii_uppercase()),
        [c] if c.is_ascii_digit() => i32::from(*c),
        _ => virtual_key(parse_decimal(key.as_bytes()) as i32),
    }
}

/// Windows `MOD_*` flags
fn parse_hotkey_modifiers(value: &str) -> u32 {
    if !cfg!(windows) {
        return 0;
    }
    let lower = to_lowercase_trimmed(value);
    if lower == "default" {
        return 7;
    }
    lower
        .split(|c| is_c_space(c) || "+|,;".contains(c))
        .map(|token| match token {
            "alt" => 1,
            "ctrl" | "control" => 2,
            "shift" => 4,
            "win" | "windows" | "meta" => 8,
            _ => 0,
        })
        .fold(0, |modifiers, flag| modifiers | flag)
}

/// On, off, or auto (None)
fn parse_tristate(value: &str) -> Option<i32> {
    match value {
        "true" | "yes" | "enable" | "enabled" | "on" | "1" => Some(1),
        "false" | "no" | "disable" | "disabled" | "off" | "0" => Some(0),
        _ => {
            if value != "auto" {
                warn!("Unknown tri-state value [{value}], falling back to auto");
            }
            None
        }
    }
}

fn parse_frame_limit(value: &str) -> Option<u32> {
    let value = value.trim_matches(is_c_space);
    if value.is_empty() {
        return None;
    }
    let digits = |text: &str, maximum: u32| {
        if text.is_empty() || !text.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        text.parse::<u32>().ok().filter(|number| *number <= maximum)
    };
    let millihz = match value.split_once('.') {
        None => digits(value, 1000).map(|hz| hz * 1000),
        Some((whole, fraction)) if !fraction.contains('.') && (1..=3).contains(&fraction.len()) => {
            digits(whole, 1000)
                .zip(digits(fraction, 999))
                .map(|(hz, fraction_value)| {
                    hz * 1000 + fraction_value * 10u32.pow(3 - fraction.len() as u32)
                })
        }
        Some(_) => None,
    };
    let Some(millihz) = millihz else {
        warn!(
            "Ignoring invalid frame_limiter_fps_limit '{value}'; use 0 to 1000 with up to three decimal places."
        );
        return None;
    };
    if millihz > 1_000_000 {
        warn!("Ignoring out-of-range frame_limiter_fps_limit '{value}'.");
        return None;
    }
    Some(millihz)
}

/// Steam and Lutris: a JSON array of IDs or `{id, name}` objects, or comma-separated IDs.
fn parse_game_exclusions(raw: Option<String>) -> (Vec<String>, Vec<Value>) {
    let mut games = Vec::new();
    let mut meta = Vec::new();
    let raw = raw.unwrap_or_default();
    if raw.is_empty() {
        return (games, meta);
    }
    let mut add = |id: String, name: String| {
        games.push(if id.is_empty() {
            name.clone()
        } else {
            id.clone()
        });
        meta.push(json!({"id": id, "name": name}));
    };
    if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&raw) {
        let parsed_all = items.iter().all(|item| {
            let field = |key| match item.get(key) {
                None => Some(String::new()),
                Some(Value::String(text)) => Some(text.clone()),
                Some(_) => None,
            };
            let (id, name) = match item {
                Value::Object(_) => match (field("id"), field("name")) {
                    (Some(id), Some(name)) => (id, name),
                    _ => return false,
                },
                Value::String(id) => (id.clone(), String::new()),
                _ => Default::default(),
            };
            if !id.is_empty() || !name.is_empty() {
                add(id, name);
            }
            true
        });
        if parsed_all {
            return (games, meta);
        }
    }
    for item in raw.split(',') {
        let item = item.trim_matches([' ', '\t', '\r', '\n']);
        if !item.is_empty() {
            add(item.into(), String::new());
        }
    }
    (games, meta)
}

fn parse_provider_bool(value: &str, fallback: bool) -> bool {
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => fallback,
    }
}

/// `std::stoi`
fn parse_leading_int(value: &str) -> Option<i32> {
    let value = value.trim_start_matches(is_c_space);
    let sign = usize::from(value.starts_with(['+', '-']));
    let digits = value[sign..].bytes().take_while(u8::is_ascii_digit).count();
    value[..sign + digits].parse().ok()
}

pub fn canonicalize_encoder(encoder: &str) -> &str {
    match encoder {
        "nvenc_experimental" => "nvenc",
        "amdvce_legacy" => "amdvce_ffmpeg",
        "amdvce" => "amdvce_experimental",
        other => other,
    }
}

#[derive(Deserialize)]
pub struct Context {
    vars: Vars,
    /// The previous values, which persist for missing keys
    nvhttp: BTreeMap<String, String>,
    appdata: String,
    host_name: String,
    gamepads: Vec<String>,
    default_gamepad: String,
    min_log_level: i32,
}

/// The effective settings, shaped like the server's `config::` structs.
pub fn resolve(context: Context) -> Result<Value, &'static CStr> {
    let Context {
        mut vars,
        nvhttp,
        appdata,
        host_name,
        gamepads,
        default_gamepad,
        min_log_level,
    } = context;
    APPDATA.lock().unwrap().clone_from(&appdata);
    let appdata = Path::new(&appdata);

    if let Some(legacy) = vars.remove("nvenc_force_split_encode") {
        vars.entry("nvenc_split_encode".into()).or_insert(legacy);
    }
    let settings: Vec<String> = vars
        .iter()
        .map(|(name, value)| {
            let value = if name == "csrf_allowed_origins" {
                "[redacted]"
            } else {
                value
            };
            format!("config: '{name}' = {value}")
        })
        .collect();
    settings.iter().for_each(|line| info!("{line}"));
    *LOGGED_SETTINGS.lock().unwrap() = settings;

    let virtual_display_mode_configured = ["virtual_display_mode"]
        .iter()
        .chain(cfg!(target_os = "linux").then_some(&"virtual_display_outputs"))
        .any(|key| vars.get(*key).is_some_and(|value| !value.is_empty()));
    let mut r = Reader(vars);

    let sw_preset = r.take("sw_preset");
    let svtav1_preset = match sw_preset.as_deref() {
        None | Some("") => 11,
        Some(preset) => match preset {
            "veryslow" => 1,
            "slower" => 2,
            "slow" => 4,
            "medium" => 5,
            "fast" => 7,
            "faster" => 9,
            "veryfast" => 10,
            "ultrafast" => 12,
            _ => 11,
        },
    };

    let two_pass = r.take_nonempty("nvenc_twopass").map_or(1, |value| {
        position(&value, &["disabled", "quarter_res", "full_res"]).unwrap_or_else(|| {
            warn!("config: unknown nvenc_twopass value: {value}");
            1
        })
    });
    let split_encode_mode =
        r.take_nonempty("nvenc_split_encode")
            .map_or(0, |value| match value.as_str() {
                "auto" | "driver_decides" => 0,
                "enabled" => 1,
                "disabled" => 2,
                _ => {
                    warn!("config: unknown nvenc_split_encode value: {value}");
                    0
                }
            });

    let quality = r.take_nonempty("amd_quality");
    let amd_quality = |codes: [i32; 3]| match quality.as_deref() {
        Some("auto") => None,
        value => Some(
            codes[value
                .and_then(|v| position(v, &["balanced", "quality", "speed"]))
                .unwrap_or(2)],
        ),
    };
    let rc = r.take_nonempty("amd_rc");
    let amd_rc = |codes: [i32; 7]| {
        let names = [
            "cbr",
            "cqp",
            "vbr_latency",
            "vbr_peak",
            "qvbr",
            "hqvbr",
            "hqcbr",
        ];
        codes[rc.as_deref().and_then(|v| position(v, &names)).unwrap_or(2)]
    };
    let usage = r.take_nonempty("amd_usage");
    let amd_usage = |codes: [i32; 5]| {
        let names = [
            "transcoding",
            "webcam",
            "lowlatency_high_quality",
            "lowlatency",
            "ultralowlatency",
        ];
        codes[usage
            .as_deref()
            .and_then(|v| position(v, &names))
            .unwrap_or(4)]
    };
    let amd_coder = r
        .take_nonempty("amd_coder")
        .map_or(0, |value| match value.as_str() {
            "cabac" | "ac" => 1,
            "cavlc" | "vlc" => 2,
            _ => 0,
        });
    let qvbr_quality_level = r.int("amd_qvbr_quality_level").unwrap_or(0);
    if !(0..=51).contains(&qvbr_quality_level) {
        warn!(
            "config: amd_qvbr_quality_level must be between 1 and 51, ignoring value: {qvbr_quality_level}"
        );
    }
    let amd_preanalysis = i32::from(r.bool("amd_preanalysis", false));
    let amd_vbaq = r
        .take_nonempty("amd_vbaq")
        .map_or(Some(1), |value| parse_tristate(&value));
    let amd_enforce_hrd = i32::from(r.bool("amd_enforce_hrd", false));
    let clamped = |r: &mut Reader, name: &str, range: RangeInclusive<i32>| {
        let value = r.int(name).unwrap_or(0);
        if !range.contains(&value) {
            warn!(
                "config: {name} must be between {} and {}, clamping: {value}",
                range.start(),
                range.end()
            );
        }
        value.clamp(*range.start(), *range.end())
    };
    let amd_ltr_frames = clamped(&mut r, "amd_ltr_frames", 0..=2);
    let amd_input_queue_size = clamped(&mut r, "amd_input_queue_size", 0..=32);
    let tristate = |r: &mut Reader, name| {
        r.take_nonempty(name)
            .and_then(|value| parse_tristate(&value))
    };
    let amd_smart_access_video = tristate(&mut r, "amd_smart_access_video");
    let amd_lowlatency_mode = tristate(&mut r, "amd_lowlatency_mode");
    let amd_high_motion_quality_boost = tristate(&mut r, "amd_high_motion_quality_boost");
    let amd_av1_screen_content = tristate(&mut r, "amd_av1_screen_content");
    let amd_av1_latency_mode = r.take_nonempty("amd_av1_latency_mode").and_then(|value| {
        position(&value, &["none", "power_saving", "realtime", "lowest"])
            .map(|mode| mode as i32)
            .or_else(|| {
                if value != "auto" {
                    warn!("Unknown amd_av1_latency_mode value [{value}], falling back to auto");
                }
                None
            })
    });
    let mut amd_av1_tiles = r.int("amd_av1_tiles").unwrap_or(0);
    if ![0, 1, 2, 4].contains(&amd_av1_tiles) {
        warn!("config: amd_av1_tiles must be 0, 1, 2 or 4; using auto instead of {amd_av1_tiles}");
        amd_av1_tiles = 0;
    }

    let configured_encoder = r.string("encoder", "");
    let encoder = canonicalize_encoder(&configured_encoder);
    if encoder != configured_encoder {
        info!("config: encoder = {configured_encoder} is deprecated; using {encoder}.");
    }
    let adapter_name = r.string("adapter_name", "");
    let mut adapter_pnp_id = r.string("adapter_pnp_id", "");
    if !adapter_pnp_id.is_empty() && adapter_name.is_empty() {
        warn!(
            "config: adapter_pnp_id requires adapter_name; ignoring the orphaned adapter identity."
        );
        adapter_pnp_id.clear();
    }

    let virtual_display_scale = r.int("dd_virtual_display_scale").unwrap_or(0);
    let virtual_display_scale = if [
        -2, -1, 0, 100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500,
    ]
    .contains(&virtual_display_scale)
    {
        virtual_display_scale
    } else {
        warn!(
            "Ignoring unsupported virtual display scale {virtual_display_scale}%; use -1 (recommended), -2 (match the primary display), 0, 100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, or 500."
        );
        0
    };
    let permanent_count_key = [
        "dd_virtual_display_permanent_count",
        "dd_vdd_static_monitor_count",
    ]
    .into_iter()
    .find(|key| r.0.contains_key(*key));
    let permanent_count = permanent_count_key
        .and_then(|key| r.int_between(key, 0..=4))
        .unwrap_or(0);
    let mode_remapping = match r.take_nonempty("dd_mode_remapping") {
        None => json!({"mixed": [], "resolution_only": [], "refresh_rate_only": []}),
        Some(value) => parse_mode_remapping(&value).ok_or_else(|| {
            error!("config: dd_mode_remapping is not valid: {value}");
            c"invalid dd_mode_remapping"
        })?,
    };
    let hdr_toggle = r.bool("dd_wa_hdr_toggle", false);
    let hdr_toggle_delay = r
        .int_between("dd_wa_hdr_toggle_delay", 0..=3000)
        .unwrap_or(0);
    if hdr_toggle || hdr_toggle_delay > 0 {
        warn!("config: HDR toggle workaround options are no longer supported and will be ignored.");
    }
    let dummy_plug_hdr10 = r.bool("dd_wa_dummy_plug_hdr10", false);

    let vt_software = r.take_nonempty("vt_software").unwrap_or_default();
    let video = json!({
        "qp": r.int("qp").unwrap_or(28),
        "hevc_mode": r.int_between("hevc_mode", 0..=3).unwrap_or(0),
        "av1_mode": r.int_between("av1_mode", 0..=3).unwrap_or(0),
        "pyrowave": r.bool("pyrowave", true),
        "min_threads": r.int("min_threads").unwrap_or(2),
        "sw": {
            "sw_preset": sw_preset.unwrap_or_else(|| "superfast".into()),
            "sw_tune": r.string("sw_tune", "zerolatency"),
            "svtav1_preset": svtav1_preset,
        },
        "nv": {
            "quality_preset": r.int_between("nvenc_preset", 1..=7).unwrap_or(1),
            "vbv_percentage_increase": r.int_between("nvenc_vbv_increase", 0..=400).unwrap_or(0),
            "adaptive_quantization": r.bool("nvenc_spatial_aq", false),
            "split_encode_mode": split_encode_mode,
            "two_pass": two_pass,
            "h264_cavlc": r.bool("nvenc_h264_cavlc", false),
        },
        "nv_realtime_hags": r.bool("nvenc_realtime_hags", true),
        "nv_opengl_vulkan_on_dxgi": r.bool("nvenc_opengl_vulkan_on_dxgi", true),
        "nv_sunshine_high_power_mode": r.bool("nvenc_latency_over_power", true),
        "qsv": {
            "qsv_preset": r.take_nonempty("qsv_preset").map_or(Some(4), |value| {
                position(&value, &["veryslow", "slower", "slow", "medium", "fast", "faster", "veryfast"])
                    .map(|preset| preset + 1)
            }),
            "qsv_cavlc": r.take_nonempty("qsv_coder").map_or(Some(0), |value| match value.as_str() {
                "auto" | "cabac" | "ac" => Some(0),
                "cavlc" | "vlc" => Some(1),
                _ => None,
            }),
            "qsv_slow_hevc": r.bool("qsv_slow_hevc", false),
        },
        "amd": {
            "amd_usage_h264": amd_usage([0, 3, 5, 2, 1]),
            "amd_usage_hevc": amd_usage([0, 3, 5, 2, 1]),
            "amd_usage_av1": amd_usage([0, 3, 5, 1, 2]),
            "amd_rc_h264": amd_rc([1, 0, 3, 2, 4, 5, 6]),
            "amd_rc_hevc": amd_rc([3, 0, 1, 2, 4, 5, 6]),
            "amd_rc_av1": amd_rc([3, 0, 1, 2, 4, 5, 6]),
            "amd_qvbr_quality_level": (1..=51).contains(&qvbr_quality_level).then_some(qvbr_quality_level),
            "amd_enforce_hrd": amd_enforce_hrd,
            "amd_quality_h264": amd_quality([0, 2, 1]),
            "amd_quality_hevc": amd_quality([5, 0, 10]),
            "amd_quality_av1": amd_quality([70, 30, 100]),
            "amd_preanalysis": amd_preanalysis,
            "amd_vbaq": amd_vbaq,
            "amd_coder": amd_coder,
            "amd_ltr_frames": amd_ltr_frames,
            "amd_input_queue_size": amd_input_queue_size,
            "amd_smart_access_video": amd_smart_access_video,
            "amd_lowlatency_mode": amd_lowlatency_mode,
            "amd_high_motion_quality_boost": amd_high_motion_quality_boost,
            "amd_av1_screen_content": amd_av1_screen_content,
            "amd_av1_latency_mode": amd_av1_latency_mode,
            "amd_av1_tiles": amd_av1_tiles,
        },
        "vt": {
            "vt_coder": r.take_nonempty("vt_coder").map_or(-1, |value| match value.as_str() {
                "auto" => 0,
                "cabac" | "ac" => 1,
                "cavlc" | "vlc" => 2,
                _ => -1,
            }),
            "vt_allow_sw": i32::from(vt_software == "allowed" || vt_software == "forced"),
            "vt_require_sw": i32::from(vt_software == "forced"),
            "vt_realtime": r.take_nonempty("vt_realtime").map_or(1, |value| i32::from(!matches!(value.as_str(), "disabled" | "off" | "0"))),
        },
        "vaapi": {"strict_rc_buffer": r.bool("vaapi_strict_rc_buffer", false)},
        "vk": {
            "tune": r.int("vk_tune").unwrap_or(2),
            "rc_mode": r.int("vk_rc_mode").unwrap_or(2),
        },
        "rtx_hdr": {
            "enabled": r.bool("rtx_hdr", false),
            "force_sdr": r.bool("rtx_hdr_force_sdr", false),
            "sdr_brightness": r.int_between("rtx_hdr_sdr_brightness", 0..=100).unwrap_or(0),
            "contrast": r.int_between("rtx_hdr_contrast", -100..=100).unwrap_or(0),
            "saturation": r.int_between("rtx_hdr_saturation", -100..=100).unwrap_or(0),
            "middle_gray": r.int_between("rtx_hdr_middle_gray", 10..=100).unwrap_or(50),
            "peak_brightness": r.int_between("rtx_hdr_peak_brightness", 400..=2000).unwrap_or(1000),
        },
        "capture": r.string("capture", ""),
        "capture_immediate": r.bool("capture_immediate", false),
        "wgc_pacing_smoothing": r.bool("wgc_pacing_smoothing", true),
        "wgc_direct_encoder_input": r.bool("wgc_direct_encoder_input", true),
        "encoder": encoder,
        "adapter_name": adapter_name,
        "adapter_pnp_id": adapter_pnp_id,
        "output_name": r.string("output_name", ""),
        "virtual_display_mode": r.choice("virtual_display_mode", &["disabled", "per_client", "shared"], 1, 1),
        "virtual_display_layout": r.choice(
            "virtual_display_layout",
            &["exclusive", "extended", "extended_primary", "extended_isolated", "extended_primary_isolated"],
            0,
            0,
        ),
        "virtual_display_max_clients": r.int_between("virtual_display_max_clients", 1..=8).unwrap_or(4),
        "remote_monitor_mute_audio": r.bool("remote_monitor_mute_audio", false),
        "remote_monitor_disconnect_on_stream_end": r.bool("remote_monitor_disconnect_on_stream_end", false),
        "remote_monitor_disconnect_on_client_disconnect": r.bool("remote_monitor_disconnect_on_client_disconnect", false),
        "remote_monitor_terminate_on_first_request": r.bool("remote_monitor_terminate_on_first_request", false),
        "remote_monitor_confirm_app_replacement": r.bool("remote_monitor_confirm_app_replacement", true),
        "dd": {
            "configuration_option": r.choice(
                "dd_configuration_option",
                &["disabled", "verify_only", "ensure_active", "ensure_primary", "ensure_only_display"],
                1,
                0,
            ),
            "resolution_option": r.choice("dd_resolution_option", &["disabled", "auto", "manual"], 1, 0),
            "manual_resolution": r.string("dd_manual_resolution", ""),
            "refresh_rate_option": r.choice("dd_refresh_rate_option", &["disabled", "auto", "manual", "prefer_highest"], 1, 0),
            "manual_refresh_rate": r.string("dd_manual_refresh_rate", ""),
            "hdr_option": r.choice("dd_hdr_option", &["disabled", "auto"], 1, 0),
            "hdr_request_override": r.choice("dd_hdr_request_override", &["auto", "force_on", "force_off"], 0, 0),
            "config_revert_delay": r.int_between("dd_config_revert_delay", 0..=i32::MAX).unwrap_or(3000),
            "remove_virtual_display_after_restore": r.bool("dd_remove_virtual_display_after_restore", false),
            "config_revert_on_disconnect": r.bool("dd_config_revert_on_disconnect", false),
            "paused_virtual_display_timeout_secs": r.int_between("dd_paused_virtual_display_timeout_secs", 0..=i32::MAX).unwrap_or(0),
            "always_restore_from_golden": r.bool("dd_always_restore_from_golden", true),
            "use_sunshine_virtual_display_driver": r.bool("dd_use_sunshine_virtual_display_driver", true),
            "activate_virtual_display": r.bool("dd_activate_virtual_display", false),
            "virtual_display_scale_percent": virtual_display_scale,
            "vulkan_hdr_layer": r.bool("vulkan_hdr_layer", true),
            "wayland_hdr_compatibility": r.bool("wayland_hdr_compatibility", false),
            "virtual_display_permanent_count": permanent_count,
            "virtual_display_permanent_count_configured": permanent_count_key.is_some(),
            "virtual_display_outputs": r.take_nonempty("virtual_display_outputs").map(|value| parse_device_ids(&value)).unwrap_or_default(),
            "snapshot_exclude_devices": r.take_nonempty("dd_snapshot_exclude_devices").map(|value| parse_device_ids(&value)).unwrap_or_default(),
            "snapshot_restore_hotkey": r.take("dd_snapshot_restore_hotkey").map_or(0, |value| parse_hotkey(&value)),
            "snapshot_restore_hotkey_modifiers": r
                .take("dd_snapshot_restore_hotkey_modifiers")
                .map_or(if cfg!(windows) { 7 } else { 0 }, |value| parse_hotkey_modifiers(&value)),
            "end_stream_hotkey": r.take_nonempty("end_stream_hotkey").map_or(0, |value| parse_hotkey(&value)),
            "end_stream_hotkey_modifiers": r.take("end_stream_hotkey_modifiers").map_or(7, |value| parse_hotkey_modifiers(&value)),
            "mode_remapping": mode_remapping,
            "wa": {"dummy_plug_hdr10": dummy_plug_hdr10},
        },
        "max_bitrate": r.int("max_bitrate").unwrap_or(0),
        "minimum_fps_target": r.double_between("minimum_fps_target", 0.0..=1000.0).unwrap_or(20.0),
    });

    let provider = r.string("frame_limiter_provider", "auto");
    let mut mangohud_preset = to_lowercase_trimmed(&r.string("mangohud_preset", "custom"));
    if !["custom", "1", "2", "3", "4"].contains(&mangohud_preset.as_str()) {
        warn!("config: Unknown mangohud_preset '{mangohud_preset}'; using custom.");
        mangohud_preset = "custom".into();
    }
    let mut limiter_method = to_lowercase_trimmed(&r.string("mangohud_limiter_method", "late"));
    if limiter_method != "early" && limiter_method != "late" {
        warn!("config: Unknown mangohud_limiter_method '{limiter_method}'; using late.");
        limiter_method = "late".into();
    }
    let frame_limiter_enable = r.bool("frame_limiter_enable", false);
    let fps_limit_millihz = r
        .take("frame_limiter_fps_limit")
        .and_then(|value| parse_frame_limit(&value))
        .unwrap_or(0);
    let mangohud_always_show_graph = r.bool("mangohud_always_show_graph", false);
    let mut disable_vsync = r.bool("frame_limiter_disable_vsync", false);
    disable_vsync = r.bool("rtss_disable_vsync_ullm", disable_vsync);
    let virtual_display_capture_mode = r.take_nonempty("frame_limiter_auto_virtual_framegen").map_or(0, |value| {
        match to_lowercase_trimmed(&value).as_str() {
            "legacy" | "2x" | "fixed-2x" | "fixed_2x" => 2,
            "vrr" | "1000hz" | "1000" | "fixed-1000hz" | "fixed_1000hz" => 3,
            "false" | "no" | "disable" | "disabled" | "off" | "0" => 1,
            "enabled" | "enable" | "true" | "yes" | "on" | "1" | "smooth" | "smoother" => 0,
            mode => {
                warn!("config: Unknown frame_limiter_auto_virtual_framegen mode '{mode}'; using enabled.");
                0
            }
        }
    });
    let rtss = json!({
        "install_path": r.string("rtss_install_path", ""),
        "frame_limit_type": r.string("rtss_frame_limit_type", "async"),
        "allow_virtual_display_override": r.bool("rtss_allow_virtual_display_override", false),
    });
    if dummy_plug_hdr10 && !disable_vsync {
        info!(
            "config: Forcing frame_limiter_disable_vsync=1 due to dummy plug HDR10 workaround (VSYNC override required)."
        );
        disable_vsync = true;
    }
    let frame_limiter = json!({
        "enable": frame_limiter_enable,
        "provider": if provider.is_empty() { "auto".into() } else { provider },
        "fps_limit_millihz": fps_limit_millihz,
        "mangohud_preset": mangohud_preset,
        "mangohud_always_show_graph": mangohud_always_show_graph,
        "mangohud_limiter_method": limiter_method,
        "disable_vsync": disable_vsync,
        "virtual_display_capture_mode": virtual_display_capture_mode,
    });
    let lossless_scaling = json!({
        "exe_path": r.string("lossless_scaling_path", ""),
        "legacy_auto_detect": r.bool("lossless_scaling_legacy_auto_detect", false),
    });

    let current = |key: &str, default: &str| {
        nvhttp
            .get(key)
            .filter(|value| !value.is_empty())
            .map_or_else(|| default.into(), Clone::clone)
    };
    let pkey = r.path("pkey", current("pkey", "credentials/cakey.pem"), appdata)?;
    let cert = r.path("cert", current("cert", "credentials/cacert.pem"), appdata)?;
    let sunshine_name = r
        .take("sunshine_name")
        .unwrap_or_else(|| current("sunshine_name", &host_name));
    let log_name = if cfg!(target_os = "linux") {
        "vibeshine.log"
    } else {
        "sunshine.log"
    };
    let log_file = r.path("log_path", log_name.into(), appdata)?;
    let file_state = r.path(
        "file_state",
        current("file_state", "sunshine_state.json"),
        appdata,
    )?;
    let vibeshine_file_state = r.path(
        "vibeshine_file_state",
        current("vibeshine_file_state", "vibeshine_state.json"),
        appdata,
    )?;
    let credentials_file = r.path("credentials_file", file_state.clone(), appdata)?;
    let external_ip = r
        .take("external_ip")
        .unwrap_or_else(|| current("external_ip", ""));
    let prep_cmds = match r.take_nonempty("global_prep_cmd") {
        None => Vec::new(),
        Some(value) => parse_prep_cmds(&value).ok_or_else(|| {
            error!("config: global_prep_cmd is not valid: {value}");
            c"invalid global_prep_cmd"
        })?,
    };
    let session_history_enabled = r.bool("session_history_enabled", true);

    let audio = json!({
        "sink": r.string("audio_sink", ""),
        "virtual_sink": r.string("virtual_sink", ""),
        "stream": r.bool("stream_audio", true),
        "format": r.restricted("audio_format", &["opus", "ac3", "eac3"], "opus"),
        "high_quality_audio": r.bool("high_quality_audio", false),
        "sink_capture_only": r.bool("audio_sink_capture_only", false),
        "install_steam_drivers": r.bool("install_steam_audio_drivers", true),
    });
    let nvhttp = json!({
        "origin_web_ui_allowed": r.restricted("origin_web_ui_allowed", &["pc", "lan", "wan"], &current("origin_web_ui_allowed", "lan")),
        "pkey": pkey,
        "cert": cert,
        "sunshine_name": sunshine_name,
        "file_state": file_state,
        "vibeshine_file_state": vibeshine_file_state,
        "external_ip": external_ip,
    });

    let mut csrf_allowed_origins = vec![
        "https://localhost".to_owned(),
        "https://127.0.0.1".into(),
        "https://[::1]".into(),
    ];
    let mut csrf_invalid = false;
    for origin in r.list("csrf_allowed_origins").unwrap_or_default() {
        if origin.len() > 8 && origin.starts_with("https://") {
            csrf_allowed_origins.push(origin);
        } else if !origin.is_empty() {
            csrf_invalid = true;
            warn!("Invalid 'csrf_allowed_origins' entry rejected: {origin}");
        }
    }
    if csrf_invalid {
        warn!("csrf_allowed_origins entries must be https:// origins.");
    }

    let ping_timeout = r.int_between("ping_timeout", -1..=i32::MAX).unwrap_or(-1);
    let control_peer_timeout = r.take_nonempty("control_peer_timeout").map_or(0, |value| {
        let digits = value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .unwrap_or(&value);
        digits
            .bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| digits.parse::<u32>().ok())
            .flatten()
            // Below the 24-hour overflow window of ENet's timestamp comparisons
            .filter(|timeout| *timeout <= 86_399_999)
            .unwrap_or_else(|| {
                warn!(
                    "Invalid control_peer_timeout: expected decimal milliseconds from 0 to 86399999"
                );
                0
            })
    });
    let lan_encryption_mode = r.int_between("lan_encryption_mode", 0..=2).unwrap_or(0);
    let wan_encryption_mode = r.int_between("wan_encryption_mode", 0..=2).unwrap_or(1);
    let file_apps = r.path(
        "file_apps",
        format!("{}/apps.json", appdata.display()),
        appdata,
    )?;
    let fec_percentage = r.int_between("fec_percentage", 1..=255).unwrap_or(20);
    r.take("pyrowave_send_rate_mbps");
    let pyrowave_critical_fec_percentage = r
        .int_between("pyrowave_critical_fec_percentage", 0..=255)
        .unwrap_or(20);
    let mut video_max_batch_size_kb = r
        .int_between("video_max_batch_size_kb", 0..=64)
        .unwrap_or(64);
    if video_max_batch_size_kb == 0 {
        video_max_batch_size_kb = 64;
    } else if ![16, 32, 64].contains(&video_max_batch_size_kb) {
        warn!(
            "config: unsupported video_max_batch_size_kb value: {video_max_batch_size_kb}, using 64"
        );
        video_max_batch_size_kb = 64;
    }
    let stream = json!({
        "ping_timeout": if ping_timeout == -1 { 10_000 } else { ping_timeout },
        "file_apps": file_apps,
        "fec_percentage": fec_percentage,
        "video_max_batch_size_kb": video_max_batch_size_kb,
        "pacing_batch_demand_limit": r.bool("pacing_batch_demand_limit", false),
        "host_adaptive_pacing": r.bool("host_adaptive_pacing", false),
        "pyrowave_critical_fec_percentage": pyrowave_critical_fec_percentage,
        "lan_encryption_mode": lan_encryption_mode,
        "wan_encryption_mode": wan_encryption_mode,
    });

    let mut keybindings = vec![(0x10, 0xA0), (0x11, 0xA2), (0x12, 0xA4)];
    let mut bind = |key: i32, value: i32| {
        if !keybindings.iter().any(|(existing, _)| *existing == key) {
            keybindings.push((key, value));
        }
    };
    let list = r.list("keybindings").unwrap_or_default();
    if list.len() % 2 == 1 {
        warn!(
            "config: expected keybindings to have a multiple of two elements --> not {}",
            list.len()
        );
    } else {
        list.chunks(2)
            .for_each(|pair| bind(parse_int(&pair[0]), parse_int(&pair[1])));
    }
    let guide_button_key = r.int_between("guide_button_key", 0..=255).unwrap_or(0);
    let guide_button_controller = r
        .int_between("guide_button_controller", 0..=15)
        .unwrap_or(0);
    if r.bool("key_rightalt_to_key_win", false) {
        bind(0xA5, 0x5B);
    }
    let back_button_timeout = r
        .int("back_button_timeout")
        .filter(|timeout| *timeout > i32::MIN)
        .unwrap_or(-1);
    let key_repeat_frequency = r
        .double_between("key_repeat_frequency", 0.0..=f64::MAX)
        .unwrap_or(0.0);
    let key_repeat_delay = r
        .int("key_repeat_delay")
        .filter(|delay| *delay >= 0)
        .unwrap_or(500);
    let gamepad_names: Vec<&str> = gamepads.iter().map(String::as_str).collect();
    let input = json!({
        "keybindings": keybindings,
        "guide_button_key": guide_button_key,
        "guide_button_controller": guide_button_controller,
        "back_button_timeout": back_button_timeout,
        "key_repeat_delay": key_repeat_delay,
        "key_repeat_period": if key_repeat_frequency > 0.0 { 1.0 / key_repeat_frequency } else { 1.0 / 24.9 },
        "gamepad": r.restricted("gamepad", &gamepad_names, &default_gamepad),
        "ds4_back_as_touchpad_click": r.bool("ds4_back_as_touchpad_click", true),
        "motion_as_ds4": r.bool("motion_as_ds4", true),
        "proton_dualsense_compatibility": r.bool("proton_dualsense_compatibility", true),
        "dualsense_haptics_gain": r.double_between("dualsense_haptics_gain", 0.0..=4.0).unwrap_or(1.0),
        "touchpad_as_ds4": r.bool("touchpad_as_ds4", true),
        "ds5_inputtino_randomize_mac": true,
        "mouse": r.bool("mouse", true),
        "keyboard": r.bool("keyboard", true),
        "keyboard_mouse_backend": r.restricted("keyboard_mouse_backend", &["auto", "sendinput", "vhf"], "auto"),
        "controller": r.bool("controller", true),
        "always_send_scancodes": r.bool("always_send_scancodes", true),
        "high_resolution_scrolling": r.bool("high_resolution_scrolling", true),
        "native_pen_touch": r.bool("native_pen_touch", true),
    });
    crate::input::configure(&input);

    let system_tray = r.bool("system_tray", true);
    let port = r.int_between("port", 1019..=65514).unwrap_or(47989);
    let address_family = r.restricted("address_family", &["ipv4", "both"], "ipv4");
    let bind_address = r.string("bind_address", "");
    let mut flags = if r.bool("upnp", false) { 1u32 << 3 } else { 0 };
    let locale = r.restricted(
        "locale",
        &[
            "bg", "cs", "de", "en", "en_GB", "en_US", "es", "fr", "hu", "it", "ja", "ko", "pl",
            "pt", "pt_BR", "ru", "sv", "tr", "uk", "vi", "zh", "zh_TW",
        ],
        "en",
    );
    let min_log_level = r
        .take_nonempty("min_log_level")
        .map_or(min_log_level, |level| {
            let names = [
                "verbose", "debug", "info", "warning", "error", "fatal", "none",
            ];
            position(&level, &names).map_or_else(
                || match level.as_bytes()[0] {
                    digit @ b'0'..=b'6' => i32::from(digit - b'0'),
                    _ => min_log_level,
                },
                |level| level as i32,
            )
        });

    let focus_number = |r: &mut Reader, name, default: i32, maximum| {
        r.take(name)
            .filter(|value| !value.starts_with('+'))
            .and_then(|value| value.parse::<i32>().ok())
            .map_or(default, |value| value.clamp(0, maximum))
    };
    let app_focus = json!({
        "attempts": focus_number(&mut r, "app_focus_attempts", 3, 100),
        "timeout_secs": focus_number(&mut r, "app_focus_timeout_secs", 15, 300),
        "exit_on_first": r.take_nonempty("app_focus_exit_on_first").is_some_and(|value| {
            matches!(value.to_ascii_lowercase().as_str(), "true" | "yes" | "enable" | "enabled" | "on" | "1")
        }),
    });

    let provider_bool = |r: &mut Reader, name, default| {
        r.take(name)
            .map_or(default, |value| parse_provider_bool(&value, default))
    };
    let provider_count = |r: &mut Reader, name, default| {
        r.take(name)
            .and_then(|value| parse_leading_int(&value))
            .filter(|count| *count >= 0)
            .unwrap_or(default)
    };
    let mut steam = json!({
        "enabled": provider_bool(&mut r, "steam_enabled", false) || cfg!(target_os = "linux"),
        "auto_sync": provider_bool(&mut r, "steam_auto_sync", false),
        "sync_all_installed": provider_bool(&mut r, "steam_sync_all_installed", false),
        "recent_games": provider_count(&mut r, "steam_recent_games", 10),
        "recent_max_age_days": provider_count(&mut r, "steam_recent_max_age_days", 30),
        "autosync_remove_uninstalled": provider_bool(&mut r, "steam_autosync_remove_uninstalled", true),
        "include_tools": provider_bool(&mut r, "steam_include_tools", false),
    });
    let (exclude_games, exclude_games_meta) = parse_game_exclusions(r.take("steam_exclude_games"));
    steam["exclude_games"] = exclude_games.into();
    steam["exclude_games_meta"] = exclude_games_meta.into();
    // Lutris keys are unrecognized elsewhere
    let mut lutris = Value::Null;
    if cfg!(target_os = "linux") {
        lutris = json!({
            "enabled": provider_bool(&mut r, "lutris_enabled", true),
            "auto_sync": provider_bool(&mut r, "lutris_auto_sync", true),
            "autosync_remove_uninstalled": provider_bool(&mut r, "lutris_autosync_remove_uninstalled", true),
            "include_steam": provider_bool(&mut r, "lutris_include_steam", false),
        });
        let (exclude_games, exclude_games_meta) =
            parse_game_exclusions(r.take("lutris_exclude_games"));
        lutris["exclude_games"] = exclude_games.into();
        lutris["exclude_games_meta"] = exclude_games_meta.into();
    }

    for flag in r.take("flags").unwrap_or_default().chars() {
        match flag {
            '0' => flags ^= 1,
            '1' => flags ^= 1 << 1,
            '2' => flags ^= 1 << 2,
            'p' => flags ^= 1 << 3,
            other => warn!("config: Unrecognized flag: [{other}]"),
        }
    }
    let ttl = |r: &mut Reader, name| r.int_between(name, 1..=i32::MAX);
    let session_token_ttl = ttl(&mut r, "session_token_ttl_seconds").unwrap_or(2 * 3600);
    let remember_me_refresh_token_ttl =
        ttl(&mut r, "remember_me_refresh_token_ttl_seconds").unwrap_or(7 * 24 * 3600);
    let session_history_ttl_days = r
        .int_between("session_history_ttl_days", 0..=i32::MAX)
        .unwrap_or(0);
    let session_history_db_size_limit_mb = r
        .int_between("session_history_db_size_limit_mb", 0..=i32::MAX)
        .unwrap_or(0);
    let sunshine = json!({
        "locale": locale,
        "min_log_level": min_log_level,
        "flags": flags,
        "credentials_file": credentials_file,
        "port": port,
        "address_family": address_family,
        "bind_address": bind_address,
        "log_file": log_file,
        "system_tray": system_tray,
        "prep_cmds": prep_cmds,
        "session_token_ttl": session_token_ttl,
        "remember_me_refresh_token_ttl": remember_me_refresh_token_ttl,
        "session_history_enabled": session_history_enabled,
        "session_history_ttl_days": session_history_ttl_days,
        "session_history_db_size_limit_mb": session_history_db_size_limit_mb,
        "csrf_allowed_origins": csrf_allowed_origins,
        "hardware_metrics": r.bool("hardware_metrics", false),
        "hardware_metrics_interval": r.int_between("hardware_metrics_interval", 500..=10000).unwrap_or(1000),
        "realtime_stats_enabled": r.bool("realtime_stats_enabled", true),
        "realtime_stats_poll_interval_ms": r.int_between("realtime_stats_poll_interval_ms", 250..=60000).unwrap_or(2000),
    });
    // Web UI preferences
    r.0.retain(|name, _| {
        ![
            "realtime_stats_history_retention_seconds",
            "realtime_stats_max_history_points",
            "realtime_stats_pause_when_hidden",
            "realtime_stats_show_active_sessions",
            "realtime_stats_show_host_stats",
            "realtime_stats_show_host_charts",
            "realtime_stats_show_session_history",
        ]
        .contains(&name.as_str())
    });

    if min_log_level <= 3 {
        for name in r.0.keys() {
            println!("Warning: Unrecognized configurable option [{name}]");
        }
    }

    let settings = json!({
        "video": video,
        "audio": audio,
        "stream": stream,
        "nvhttp": nvhttp,
        "input": input,
        "frame_limiter": frame_limiter,
        "rtss": rtss,
        "lossless_scaling": lossless_scaling,
        "sunshine": sunshine,
        "app_focus": app_focus,
        "steam": steam,
        "lutris": lutris,
        "control_peer_timeout": control_peer_timeout,
        "virtual_display_mode_configured": virtual_display_mode_configured,
    });
    *SETTINGS.lock().unwrap() = settings.clone();
    Ok(settings)
}

/// A setting of the last resolve, like `get_setting("sunshine", "locale")`
pub fn get_setting(section: &str, name: &str) -> Value {
    SETTINGS.lock().unwrap()[section][name].clone()
}

/// A section of the last resolve's settings
pub fn get_settings(section: &str) -> Value {
    SETTINGS.lock().unwrap()[section].clone()
}

/// The app data directory of the last resolve
pub fn get_appdata() -> String {
    APPDATA.lock().unwrap().clone()
}

/// Logs the settings of the last resolve again, for the log file that opens after the first.
pub fn log_settings() {
    LOGGED_SETTINGS
        .lock()
        .unwrap()
        .iter()
        .for_each(|line| info!("{line}"));
}

/// Writes the web UI's settings: strings verbatim, other JSON as JSON. `null` and `""` drop a
/// key. A patch merges into the file instead of replacing it.
/// Unix paths are any bytes, Windows ones UTF-8
pub fn to_path(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    let path = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes);
    #[cfg(windows)]
    let path = &*String::from_utf8_lossy(bytes);
    PathBuf::from(path)
}

pub fn save(path: &Path, body: &str, patch: bool) -> Result<(), &'static CStr> {
    let mut body: BTreeMap<String, Box<RawValue>> =
        serde_json::from_str(body).map_err(|_| c"the configuration must be a JSON object")?;
    let mut vars = if patch {
        let is_nonempty_string = |value: Option<&Box<RawValue>>| {
            value.is_some_and(|value| value.get().starts_with('"') && value.get() != "\"\"")
        };
        // An identity never replaces half of the adapter pair, and a name alone selects the
        // legacy match.
        if !body.contains_key("adapter_name") {
            body.remove("adapter_pnp_id");
        } else if !is_nonempty_string(body.get("adapter_name"))
            || !is_nonempty_string(body.get("adapter_pnp_id"))
        {
            body.insert(
                "adapter_pnp_id".into(),
                RawValue::from_string("null".into()).unwrap(),
            );
        }
        parse(&String::from_utf8_lossy(
            &fs::read(path).unwrap_or_default(),
        ))
    } else {
        Vars::new()
    };
    for (name, value) in body {
        let value = match value.get() {
            "null" | "\"\"" => None,
            text if text.starts_with('"') => serde_json::from_str(text).ok(),
            text => Some(text.to_owned()),
        };
        match value {
            Some(value) => vars.insert(name, value),
            None => vars.remove(&name),
        };
    }
    let contents: String = vars
        .iter()
        .map(|(name, value)| format!("{name} = {value}\n"))
        .collect();
    state::write_file(path, contents.as_bytes()).map_err(|e| {
        error!("config: couldn't write {}: {e}", path.display());
        c"couldn't write the configuration file"
    })
}
