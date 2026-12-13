//! libdisplaydevice's WinDisplayDevice: devices, topology, primary, modes, HDR and origins

use std::collections::{BTreeMap, BTreeSet, HashMap};

use log::{debug, error, info, warn};
use windows::Win32::Devices::Display::DISPLAYCONFIG_PATH_INFO;
use windows::Win32::Foundation::{ERROR_GEN_FAILURE, ERROR_INVALID_PARAMETER};

use crate::api::*;
use crate::types::*;

pub fn is_api_access_available() -> bool {
    let result = set_display_config(&[], &[], SDC_VALIDATE | SDC_USE_DATABASE_CURRENT);
    debug!(
        "WinDisplayDevice::isApiAccessAvailable result: {}",
        error_string(result)
    );
    result == 0
}

fn sort_refresh_rates(rates: &mut [Rational]) {
    rates.sort_by(|lhs, rhs| {
        if lhs.denominator == 0 || rhs.denominator == 0 {
            return lhs.numerator.cmp(&rhs.numerator);
        }
        let value = |r: &Rational| f64::from(r.numerator) / f64::from(r.denominator);
        value(lhs)
            .partial_cmp(&value(rhs))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(lhs.numerator.cmp(&rhs.numerator))
            .then(lhs.denominator.cmp(&rhs.denominator))
    });
}

/// Available devices ordered by ID; `full` also gathers refresh rate lists, scale and HDR
pub fn enum_available_devices(full: bool) -> Vec<EnumeratedDevice> {
    let Some((paths, modes)) = query_display_config(true) else {
        return Vec::new();
    };
    let source_data = collect_source_data(&paths);
    let mut devices = Vec::new();
    for (device_id, data) in source_data {
        let source = data
            .active_source
            .unwrap_or_else(|| *data.source_to_path.keys().next().unwrap());
        let best = &paths[data.source_to_path[&source]];
        let monitor_device_path = get_monitor_device_path(best);
        let friendly_name = get_friendly_name(best);
        let active = is_active(best);
        let source_mode = if active {
            get_source_mode(get_source_index(best, &modes), &modes)
        } else {
            None
        };
        // Inactive devices can have several display names, none meaningful
        let display_name = if active {
            get_display_name(best)
        } else {
            String::new()
        };
        let edid = EdidData::parse(&get_edid(best));
        let mut supported_refresh_rates = Vec::new();
        if full {
            for &index in data.source_to_path.values() {
                let Some(path) = paths.get(index) else {
                    continue;
                };
                if !is_active(path) && !is_available(path) {
                    continue;
                }
                for mode in get_supported_display_modes(path) {
                    let rate = mode.refresh_rate;
                    if rate.denominator != 0 && !supported_refresh_rates.contains(&rate) {
                        supported_refresh_rates.push(rate);
                    }
                }
            }
            sort_refresh_rates(&mut supported_refresh_rates);
        }
        if active && source_mode.is_none() {
            warn!("Device {device_id} is missing source mode!");
        }
        let info = source_mode.map(|mode| {
            let rate = best.targetInfo.refreshRate;
            DeviceInfo {
                resolution: Resolution {
                    width: mode.width,
                    height: mode.height,
                },
                resolution_scale: FloatingPoint::Rational(if full && active {
                    get_display_scale(&display_name, &mode).unwrap_or(Rational::new(0, 1))
                } else {
                    Rational::new(1, 1)
                }),
                refresh_rate: FloatingPoint::Rational(if rate.Denominator > 0 {
                    Rational::new(rate.Numerator, rate.Denominator)
                } else {
                    Rational::new(0, 1)
                }),
                primary: is_primary(&mode),
                origin_point: Point {
                    x: mode.position.x,
                    y: mode.position.y,
                },
                hdr_state: if full { get_hdr_state(best) } else { None },
            }
        });
        devices.push(EnumeratedDevice {
            device_id,
            monitor_device_path,
            display_name,
            friendly_name,
            edid,
            info,
            supported_refresh_rates,
        });
    }
    devices
}

/// Like `enum_available_devices`, None unless every available path mapped to a listed device
pub fn try_enum_available_devices(full: bool) -> Option<Vec<EnumeratedDevice>> {
    observe_enumeration(
        || enum_available_devices(full),
        |devices| devices.iter().map(|d| d.device_id.clone()).collect(),
    )
}

pub fn get_display_name_of(device_id: &str) -> String {
    if device_id.is_empty() {
        return String::new();
    }
    let Some((paths, _)) = query_display_config(false) else {
        return String::new();
    };
    let Some(index) = get_active_path(device_id, &paths) else {
        debug!("Failed to find device for {device_id}!");
        return String::new();
    };
    let name = get_display_name(&paths[index]);
    if name.is_empty() {
        error!("Device {device_id} has no display name assigned.");
    }
    name
}

pub fn restore_monitor_settings() -> bool {
    let result = set_display_config(&[], &[], SDC_APPLY | SDC_USE_DATABASE_CURRENT);
    if result != 0 {
        error!(
            "{} failed to restore monitor settings from database!",
            error_string(result)
        );
    }
    result == 0
}

pub fn set_display_origin(device_id: &str, origin: Point) -> bool {
    if device_id.is_empty() {
        error!("Display id is empty; cannot move display.");
        return false;
    }
    let Some((paths, mut modes)) = query_display_config(false) else {
        return false;
    };
    let Some(index) = get_active_path(device_id, &paths) else {
        error!("Failed to find path for device {device_id}!");
        return false;
    };
    let Some(source) = get_source_index(&paths[index], &modes) else {
        error!("Device {device_id} is missing a source mode!");
        return false;
    };
    if get_source_mode(Some(source), &modes).is_none() {
        error!("Source mode lookup failed for device {device_id}!");
        return false;
    }
    let mode = source_mode_mut(source, &mut modes);
    mode.position.x = origin.x;
    mode.position.y = origin.y;
    let flags = SDC_APPLY
        | SDC_USE_SUPPLIED_DISPLAY_CONFIG
        | SDC_ALLOW_CHANGES
        | SDC_SAVE_TO_DATABASE
        | SDC_VIRTUAL_MODE_AWARE;
    let result = set_display_config(&paths, &modes, flags);
    if result != 0 {
        error!(
            "{} failed to move device {device_id} to new origin!",
            error_string(result)
        );
    }
    result == 0
}

fn create_full_extended_topology() -> Vec<Vec<String>> {
    let devices = enum_available_devices(false);
    if devices.is_empty() {
        error!("Failed to enumerate available devices for full extended topology!");
    }
    devices.into_iter().map(|d| vec![d.device_id]).collect()
}

/// Groups of active devices sharing an origin, in path order
pub fn get_current_topology() -> Vec<Vec<String>> {
    let Some((paths, modes)) = query_display_config(false) else {
        return Vec::new();
    };
    let mut by_position: HashMap<String, usize> = HashMap::new();
    let mut topology: Vec<Vec<String>> = Vec::new();
    for path in &paths {
        let Some((_, device_id)) = get_device_info_for_valid_path(path, true) else {
            continue;
        };
        let Some(mode) = get_source_mode(get_source_index(path, &modes), &modes) else {
            error!("Active device does not have a source mode: {device_id}!");
            return Vec::new();
        };
        // libdisplaydevice's lazy key, which can alias (1, 23) with (12, 3)
        let key = format!("{}{}", mode.position.x, mode.position.y);
        match by_position.get(&key) {
            Some(&index) => topology[index].push(device_id),
            None => {
                by_position.insert(key, topology.len());
                topology.push(vec![device_id]);
            }
        }
    }
    if topology.is_empty() {
        return create_full_extended_topology();
    }
    topology
}

fn do_set_topology(topology: &[Vec<String>], paths: &[DISPLAYCONFIG_PATH_INFO]) -> bool {
    let data = collect_source_data(paths);
    if data.is_empty() {
        return false;
    }
    let new_paths = make_paths_for_new_topology(topology, &data, paths);
    if new_paths.is_empty() {
        return false;
    }
    // SDC_SAVE_TO_DATABASE is only valid with SDC_USE_SUPPLIED_DISPLAY_CONFIG
    let result = set_display_config(
        &new_paths,
        &[],
        SDC_APPLY | SDC_TOPOLOGY_SUPPLIED | SDC_ALLOW_PATH_ORDER_CHANGES | SDC_VIRTUAL_MODE_AWARE,
    );
    let fallback = |message: &str| {
        // Some drivers keep omitted paths active, so supply every path; the modes Windows picks
        // for this temporary topology aren't saved
        let full = make_full_paths_for_new_topology(topology, &data, paths);
        if full.is_empty() {
            return false;
        }
        let result = set_display_config(
            &full,
            &[],
            SDC_APPLY
                | SDC_USE_SUPPLIED_DISPLAY_CONFIG
                | SDC_ALLOW_CHANGES
                | SDC_VIRTUAL_MODE_AWARE,
        );
        if result != 0 {
            error!("{} {message}", error_string(result));
        }
        result == 0
    };
    if result == ERROR_GEN_FAILURE.0 as i32 {
        warn!(
            "{} failed to change topology using the topology from Windows DB! Asking Windows to create the topology.",
            error_string(result)
        );
        return fallback("failed to create new topology configuration!");
    }
    if result == ERROR_INVALID_PARAMETER.0 as i32 {
        warn!(
            "{} failed to change topology configuration; retrying with supplied config and relaxed changes.",
            error_string(result)
        );
        return fallback("failed to create new topology configuration with supplied config!");
    }
    if result != 0 {
        error!(
            "{} failed to change topology configuration!",
            error_string(result)
        );
        return false;
    }
    true
}

pub fn set_topology(topology: &[Vec<String>]) -> bool {
    if !is_topology_valid(topology) {
        error!("Topology input is invalid!");
        return false;
    }
    let current = get_current_topology();
    if !is_topology_valid(&current) {
        error!("Failed to get current topology!");
        return false;
    }
    if is_topology_same(&current, topology) {
        debug!("Same topology provided.");
        return true;
    }
    let Some((paths, modes)) = query_display_config(true) else {
        return false;
    };
    if !do_set_topology(topology, &paths) {
        return false;
    }
    let updated = get_current_topology();
    if is_topology_valid(&updated) {
        if !is_topology_same(topology, &updated) {
            // Windows may adjust the request; later mode changes reconcile with what it chose
            warn!(
                "Requested topology differs from applied topology; proceeding with OS-selected topology.\n  - requested: {}\n  - applied:   {}",
                to_json(&topology),
                to_json(&updated)
            );
        }
        return true;
    }
    error!("Failed to get updated topology!");
    let _ = set_display_config(
        &paths,
        &modes,
        SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_SAVE_TO_DATABASE | SDC_VIRTUAL_MODE_AWARE,
    );
    false
}

pub fn is_device_primary(device_id: &str) -> bool {
    if device_id.is_empty() {
        error!("Device id is empty!");
        return false;
    }
    let Some((paths, modes)) = query_display_config(false) else {
        return false;
    };
    let Some(index) = get_active_path(device_id, &paths) else {
        error!("Failed to find active device for {device_id}!");
        return false;
    };
    match get_source_mode(get_source_index(&paths[index], &modes), &modes) {
        Some(mode) => is_primary(&mode),
        None => {
            error!("Active device does not have a source mode: {device_id}!");
            false
        }
    }
}

pub fn set_as_primary(device_id: &str) -> bool {
    if device_id.is_empty() {
        error!("Device id is empty!");
        return false;
    }
    let Some((paths, mut modes)) = query_display_config(false) else {
        return false;
    };
    let Some(index) = get_active_path(device_id, &paths) else {
        error!("Failed to find device for {device_id}!");
        return false;
    };
    let Some(mode) = get_source_mode(get_source_index(&paths[index], &modes), &modes) else {
        error!("Active device does not have a source mode: {device_id}!");
        return false;
    };
    if is_primary(&mode) {
        debug!("Device {device_id} is already a primary device.");
        return true;
    }
    let origin = mode.position;
    let mut shifted = BTreeSet::new();
    for path in &paths {
        let source = get_source_index(path, &modes);
        if get_source_mode(source, &modes).is_none() {
            error!(
                "Active device does not have a source mode: {}!",
                get_device_id(path)
            );
            return false;
        }
        let source = source.unwrap();
        if !shifted.insert(source) {
            debug!(
                "Device {} shares the same mode index as a previous device. Device is duplicated. Skipping.",
                get_device_id(path)
            );
            continue;
        }
        let mode = source_mode_mut(source, &mut modes);
        mode.position.x -= origin.x;
        mode.position.y -= origin.y;
    }
    let result = set_display_config(
        &paths,
        &modes,
        SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_SAVE_TO_DATABASE | SDC_VIRTUAL_MODE_AWARE,
    );
    if result != 0 {
        error!(
            "{} failed to set primary mode for {device_id}!",
            error_string(result)
        );
    }
    result == 0
}

/// Empty when any device isn't active
pub fn get_current_hdr_states(device_ids: &BTreeSet<String>) -> BTreeMap<String, Option<HdrState>> {
    if device_ids.is_empty() {
        error!("Device id set is empty!");
        return BTreeMap::new();
    }
    let Some((paths, _)) = query_display_config(false) else {
        return BTreeMap::new();
    };
    let mut states = BTreeMap::new();
    for device_id in device_ids {
        let Some(index) = get_active_path(device_id, &paths) else {
            error!("Failed to find device for {device_id}!");
            return BTreeMap::new();
        };
        states.insert(device_id.clone(), get_hdr_state(&paths[index]));
    }
    states
}

/// Sets each state; on failure undoes the changed ones, unless already undoing (`changed` None)
fn do_set_hdr_states(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    states: &BTreeMap<String, HdrState>,
    mut changed: Option<&mut BTreeMap<String, HdrState>>,
) -> bool {
    for (device_id, &state) in states {
        let ok = (|| {
            let Some(index) = get_active_path(device_id, paths) else {
                error!("Failed to find device for {device_id}!");
                return None;
            };
            let Some(current) = get_hdr_state(&paths[index]) else {
                if state == HdrState::Disabled {
                    // Already effectively non-HDR
                    info!("HDR is not supported for {device_id}, skipping (already non-HDR).");
                    return Some(None);
                }
                error!("HDR state cannot be changed for {device_id}!");
                return None;
            };
            // The queried state can lag right after topology changes, so always set it
            set_hdr_state(&paths[index], state).then_some(Some(current))
        })();
        match ok {
            Some(current) => {
                if let (Some(current), Some(changed)) = (current, changed.as_deref_mut()) {
                    changed.insert(device_id.clone(), current);
                }
            }
            None if changed.is_some() => return false,
            None => {}
        }
    }
    true
}

pub fn set_hdr_states(states: &BTreeMap<String, Option<HdrState>>) -> bool {
    if states.is_empty() {
        error!("States map is empty!");
        return false;
    }
    let states: BTreeMap<String, HdrState> = states
        .iter()
        .filter_map(|(id, state)| state.map(|state| (id.clone(), state)))
        .collect();
    if states.is_empty() {
        return true;
    }
    let Some((paths, _)) = query_display_config(false) else {
        return false;
    };
    let mut changed = BTreeMap::new();
    if !do_set_hdr_states(&paths, &states, Some(&mut changed)) {
        if !changed.is_empty() {
            do_set_hdr_states(&paths, &changed, None);
        }
        return false;
    }
    true
}

/// Empty when any device isn't active
pub fn get_current_display_modes(device_ids: &BTreeSet<String>) -> BTreeMap<String, DisplayMode> {
    if device_ids.is_empty() {
        error!("Device id set is empty!");
        return BTreeMap::new();
    }
    let Some((paths, modes)) = query_display_config(false) else {
        return BTreeMap::new();
    };
    let mut current = BTreeMap::new();
    for device_id in device_ids {
        if device_id.is_empty() {
            error!("Device id is empty!");
            return BTreeMap::new();
        }
        let Some(index) = get_active_path(device_id, &paths) else {
            error!("Failed to find device for {device_id}!");
            return BTreeMap::new();
        };
        let Some(mode) = get_source_mode(get_source_index(&paths[index], &modes), &modes) else {
            error!("Active device does not have a source mode: {device_id}!");
            return BTreeMap::new();
        };
        let rate = paths[index].targetInfo.refreshRate;
        current.insert(
            device_id.clone(),
            DisplayMode {
                resolution: Resolution {
                    width: mode.width,
                    height: mode.height,
                },
                refresh_rate: Rational::new(rate.Numerator, rate.Denominator),
            },
        );
    }
    current
}

#[derive(Clone, Copy, PartialEq)]
enum Strategy {
    Relaxed,
    Strict,
    Exact,
}

fn do_set_modes(requested: &BTreeMap<String, DisplayMode>, strategy: Strategy, save: bool) -> bool {
    let Some((mut paths, mut modes)) = query_display_config(false) else {
        return false;
    };
    let mut changed = false;
    for (device_id, mode) in requested {
        let Some(index) = get_active_path(device_id, &paths) else {
            error!("Failed to find device for {device_id}!");
            return false;
        };
        let Some(source) = get_source_index(&paths[index], &modes)
            .filter(|&s| get_source_mode(Some(s), &modes).is_some())
        else {
            error!("Active device does not have a source mode: {device_id}!");
            return false;
        };
        let path = &mut paths[index];
        let current_rate = Rational::new(
            path.targetInfo.refreshRate.Numerator,
            path.targetInfo.refreshRate.Denominator,
        );
        let rate_changed = match strategy {
            Strategy::Relaxed => !fuzzy_compare_refresh_rates(current_rate, mode.refresh_rate),
            Strategy::Exact => !equal_refresh_rates(current_rate, mode.refresh_rate),
            Strategy::Strict => current_rate != mode.refresh_rate,
        };
        let source_mode = source_mode_mut(source, &mut modes);
        let resolution_changed = source_mode.width != mode.resolution.width
            || source_mode.height != mode.resolution.height;
        if resolution_changed {
            source_mode.width = mode.resolution.width;
            source_mode.height = mode.resolution.height;
        }
        if rate_changed {
            path.targetInfo.refreshRate.Numerator = mode.refresh_rate.numerator;
            path.targetInfo.refreshRate.Denominator = mode.refresh_rate.denominator;
        }
        if resolution_changed || rate_changed {
            set_target_index(path, None);
            set_desktop_index(path, None);
            changed = true;
        }
    }
    if !changed {
        debug!("No changes were made to display modes as they are equal.");
        return true;
    }
    let mut flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_VIRTUAL_MODE_AWARE;
    if save {
        flags |= SDC_SAVE_TO_DATABASE;
    }
    if strategy == Strategy::Relaxed {
        flags |= SDC_ALLOW_CHANGES;
    }
    let result = set_display_config(&paths, &modes, flags);
    if result != 0 {
        error!("{} failed to set display mode!", error_string(result));
    }
    result == 0
}

fn same_aspect(a: Resolution, b: Resolution) -> bool {
    i64::from(a.width) * i64::from(b.height) == i64::from(b.width) * i64::from(a.height)
}

fn refresh_to_f64(rate: Rational) -> f64 {
    if rate.denominator == 0 {
        0.0
    } else {
        f64::from(rate.numerator) / f64::from(rate.denominator)
    }
}

fn refresh_rates_equal(lhs: Rational, rhs: Rational) -> bool {
    lhs.denominator > 0
        && rhs.denominator > 0
        && i64::from(lhs.numerator) * i64::from(rhs.denominator)
            == i64::from(rhs.numerator) * i64::from(lhs.denominator)
}

/// An exact supported match, else the closest same-aspect mode, else the preferred resolution,
/// else the request as is (switching aspect ratio is worse)
fn resolve_requested_mode(
    requested: DisplayMode,
    supported: &[DisplayMode],
    preferred: Option<Resolution>,
) -> DisplayMode {
    if let Some(exact) = supported.iter().find(|c| {
        c.resolution == requested.resolution
            && refresh_rates_equal(c.refresh_rate, requested.refresh_rate)
    }) {
        return *exact;
    }
    let area = |r: Resolution| i64::from(r.width) * i64::from(r.height);
    let hz = refresh_to_f64(requested.refresh_rate);
    let mut best: Option<(DisplayMode, i64, f64)> = None;
    for candidate in supported
        .iter()
        .filter(|c| same_aspect(c.resolution, requested.resolution))
    {
        let area_delta = (area(candidate.resolution) - area(requested.resolution)).abs();
        let hz_delta = (refresh_to_f64(candidate.refresh_rate) - hz).abs();
        if best.is_none_or(|(_, a, h)| area_delta < a || (area_delta == a && hz_delta < h)) {
            best = Some((*candidate, area_delta, hz_delta));
        }
    }
    if let Some((mode, _, _)) = best {
        return mode;
    }
    if let Some(preferred) = preferred.filter(|&p| same_aspect(p, requested.resolution)) {
        let mut best: Option<(DisplayMode, f64)> = None;
        for candidate in supported.iter().filter(|c| c.resolution == preferred) {
            let delta = (refresh_to_f64(candidate.refresh_rate) - hz).abs();
            if best.is_none_or(|(_, d)| delta < d) {
                best = Some((*candidate, delta));
            }
        }
        return best.map_or(
            DisplayMode {
                resolution: preferred,
                refresh_rate: requested.refresh_rate,
            },
            |(mode, _)| mode,
        );
    }
    requested
}

/// The modes to set, and whether any differs from the current one
fn resolve_requested_modes(
    requested: &BTreeMap<String, DisplayMode>,
    device_ids: &BTreeSet<String>,
    current: &BTreeMap<String, DisplayMode>,
) -> Option<(BTreeMap<String, DisplayMode>, bool)> {
    let (paths, _) = query_display_config(false)?;
    let mut resolved = BTreeMap::new();
    let mut requires_apply = false;
    for device_id in device_ids {
        let Some(&mode) = requested.get(device_id) else {
            error!("Requested mode for device {device_id} is missing!");
            return None;
        };
        let current_mode = current.get(device_id);
        if current_mode.is_some_and(|c| fuzzy_compare_modes(c, &mode)) {
            resolved.insert(device_id.clone(), mode);
            continue;
        }
        let Some(index) = get_active_path(device_id, &paths) else {
            error!("Failed to find device for {device_id} while resolving modes!");
            return None;
        };
        let path = &paths[index];
        let mut supported = get_supported_display_modes(path);
        // DXGI can omit a dynamically advertised custom mode; probing it alone is far faster than
        // walking the whole GDI list
        if !supported.iter().any(|m| m.resolution == mode.resolution)
            && probe_gdi_display_mode(path, &mode)
        {
            debug!(
                "GDI accepted requested mode {}x{} that DXGI omitted for device {device_id}.",
                mode.resolution.width, mode.resolution.height
            );
            let key = |m: &DisplayMode| {
                (
                    m.resolution,
                    m.refresh_rate.numerator,
                    m.refresh_rate.denominator.max(1),
                )
            };
            if mode.resolution.width != 0
                && mode.resolution.height != 0
                && !supported.iter().any(|m| key(m) == key(&mode))
            {
                supported.push(mode);
            }
        }
        let final_mode = resolve_requested_mode(mode, &supported, get_preferred_resolution(path));
        if !fuzzy_compare_modes(&final_mode, &mode) {
            info!(
                "Resolved display mode for device {device_id} adjusted to: {}x{} @ {}/{}",
                final_mode.resolution.width,
                final_mode.resolution.height,
                final_mode.refresh_rate.numerator,
                final_mode.refresh_rate.denominator
            );
        } else if supported.is_empty() {
            warn!("No supported fallback modes for device {device_id}. Using requested mode.");
        }
        if !current_mode.is_some_and(|c| fuzzy_compare_modes(c, &final_mode)) {
            requires_apply = true;
        }
        resolved.insert(device_id.clone(), final_mode);
    }
    Some((resolved, requires_apply))
}

fn modes_match(
    current: &BTreeMap<String, DisplayMode>,
    expected: &BTreeMap<String, DisplayMode>,
) -> bool {
    expected.iter().all(|(id, mode)| {
        current
            .get(id)
            .is_some_and(|c| fuzzy_compare_modes(c, mode))
    })
}

/// Device IDs of the active devices duplicating any of the given ones, them included
fn get_all_device_ids_and_matching_duplicates(device_ids: &BTreeSet<String>) -> BTreeSet<String> {
    let Some((paths, modes)) = query_display_config(false) else {
        return BTreeSet::new();
    };
    let mut all = BTreeSet::new();
    for device_id in device_ids {
        if device_id.is_empty() {
            error!("Device it is empty!");
            return BTreeSet::new();
        }
        let Some(index) = get_active_path(device_id, &paths) else {
            warn!("Failed to find device for {device_id}!");
            return BTreeSet::new();
        };
        let Some(provided) = get_source_mode(get_source_index(&paths[index], &modes), &modes)
        else {
            error!("Active device does not have a source mode: {device_id}!");
            return BTreeSet::new();
        };
        for path in &paths {
            let Some((_, id)) = get_device_info_for_valid_path(path, true) else {
                continue;
            };
            if all.contains(&id) {
                continue;
            }
            let Some(mode) = get_source_mode(get_source_index(path, &modes), &modes) else {
                error!("Active device does not have a source mode: {id}!");
                return BTreeSet::new();
            };
            if mode.position.x == provided.position.x && mode.position.y == provided.position.y {
                all.insert(id);
            }
        }
    }
    all
}

fn duplicates_covered(device_ids: &BTreeSet<String>) -> bool {
    let all = get_all_device_ids_and_matching_duplicates(device_ids);
    !all.is_empty() && all.len() == device_ids.len()
}

pub fn set_display_modes(requested: &BTreeMap<String, DisplayMode>) -> bool {
    if requested.is_empty() {
        error!("Modes map is empty!");
        return false;
    }
    let device_ids: BTreeSet<String> = requested.keys().cloned().collect();
    let all = get_all_device_ids_and_matching_duplicates(&device_ids);
    if all.is_empty() {
        warn!("Failed to get all duplicated devices!");
        return false;
    }
    if all.len() != device_ids.len() {
        error!("Not all modes for duplicate displays were provided!");
        return false;
    }
    let Some((original_paths, original_modes)) = query_display_config(true) else {
        return false;
    };
    let current = get_current_display_modes(&device_ids);
    if current.is_empty() {
        return false;
    }
    let Some((resolved, requires_apply)) =
        resolve_requested_modes(requested, &device_ids, &current)
    else {
        return false;
    };
    if !requires_apply {
        return true;
    }
    let apply_and_verify = |strategy| {
        do_set_modes(&resolved, strategy, true) && {
            let applied = get_current_display_modes(&device_ids);
            !applied.is_empty() && modes_match(&applied, &resolved)
        }
    };
    if apply_and_verify(Strategy::Relaxed) {
        return true;
    }
    info!("Failed to apply resolved display modes with relaxed strategy; retrying strictly.");
    if apply_and_verify(Strategy::Strict) {
        return true;
    }
    let _ = set_display_config(
        &original_paths,
        &original_modes,
        SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_SAVE_TO_DATABASE | SDC_VIRTUAL_MODE_AWARE,
    );
    error!("Failed to set display mode(-s) completely!");
    false
}

pub fn set_display_modes_temporary(requested: &BTreeMap<String, DisplayMode>) -> bool {
    if requested.is_empty() {
        error!("Modes map is empty!");
        return false;
    }
    let device_ids: BTreeSet<String> = requested.keys().cloned().collect();
    if !duplicates_covered(&device_ids) {
        error!("Failed to get all duplicated devices for temporary apply!");
        return false;
    }
    let current = get_current_display_modes(&device_ids);
    if current.is_empty() {
        return false;
    }
    let Some((resolved, requires_apply)) =
        resolve_requested_modes(requested, &device_ids, &current)
    else {
        return false;
    };
    if !requires_apply {
        return true;
    }
    [Strategy::Relaxed, Strategy::Strict]
        .into_iter()
        .any(|strategy| {
            do_set_modes(&resolved, strategy, false) && {
                let applied = get_current_display_modes(&device_ids);
                !applied.is_empty() && modes_match(&applied, &resolved)
            }
        })
}

/// Sets exactly these modes without saving them, verified by frequency
pub fn set_display_modes_exact_temporary(requested: &BTreeMap<String, DisplayMode>) -> bool {
    if requested.is_empty() {
        error!("Modes map is empty!");
        return false;
    }
    for (device_id, mode) in requested {
        if mode.refresh_rate.numerator == 0 || mode.refresh_rate.denominator == 0 {
            error!("Invalid refresh rate for exact temporary restore on device {device_id}!");
            return false;
        }
    }
    let device_ids: BTreeSet<String> = requested.keys().cloned().collect();
    if !duplicates_covered(&device_ids) {
        error!("Failed to get all duplicated devices for exact temporary restore!");
        return false;
    }
    let current = get_current_display_modes(&device_ids);
    if current.is_empty() {
        return false;
    }
    if equal_display_modes(&current, requested) {
        return true;
    }
    if !do_set_modes(requested, Strategy::Exact, false) {
        return false;
    }
    let applied = get_current_display_modes(&device_ids);
    !applied.is_empty() && equal_display_modes(&applied, requested)
}
