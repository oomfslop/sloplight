//! The server's own display reads and changes through crates/display, as it made them through
//! libdisplaydevice's WinDisplayDevice

use std::collections::{BTreeMap, BTreeSet};
use std::slice;
use std::sync::atomic::{AtomicU8, Ordering};
use std::thread::sleep;
use std::time::Duration;

use display::api::{
    collect_source_data, get_active_path, get_device_id, get_edid, is_hdr_supported,
    query_display_config, skip_recovery,
};
use display::device::*;
use display::protocol::GATE;
use display::settings::{ApplyResult, SettingsManager, get_primary_device};
use display::types::*;
use log::{debug, info, warn};
use serde::Deserialize;
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, LUID};

use crate::vdbackend::{Driver, classify_output};
use crate::win_capture::adapter;
use crate::{settings, sudovda, sunshine_vd, vdisplay, win};

/// libdisplaydevice's ImpersonatingDisplayDevice call: changes need the display mutation scope,
/// and calls made as SYSTEM run as the console user
fn run_as_user<T: Default>(mutating: bool, function: impl FnOnce() -> T) -> T {
    let _scope = if mutating {
        let Some(scope) = GATE.enter(false, &|| false) else {
            return T::default();
        };
        Some(scope)
    } else {
        None
    };
    if !win::is_running_as_system() {
        return function();
    }
    let Some(token) = win::get_elevated_user_token() else {
        if !win::has_active_console_session() || !mutating {
            return function();
        }
        return T::default();
    };
    win::impersonate(&token, function).unwrap_or_default()
}

/// Whether the output is one of our or SudoVDA's virtual displays; none if that's unknown
pub fn is_managed_output(id: &str) -> Option<bool> {
    if id.is_empty() {
        return None;
    }
    let tracked = sunshine_vd::get_cleanup_targets()
        .into_iter()
        .chain(sudovda::get_cleanup_targets())
        .any(|(_, device_id)| device_id.eq_ignore_ascii_case(id));
    if tracked {
        return Some(true);
    }
    let sunshine = classify_output(Driver::Sunshine, id);
    let sudovda = classify_output(Driver::Sudovda, id);
    if sunshine == Some(true) || sudovda == Some(true) {
        return Some(true);
    }
    sunshine.and(sudovda)
}

/// Without recovery; none if the display config query failed
fn query_devices(full: bool) -> Option<Vec<EnumeratedDevice>> {
    let _skip = skip_recovery();
    display::api::observe_query(|| enum_available_devices(full))
}

/// Without recovery, like the helper integration's enumeration; empty if the query failed
pub fn enumerate_devices(full: bool) -> Vec<EnumeratedDevice> {
    query_devices(full).unwrap_or_default()
}

fn is_named(device: &EnumeratedDevice, name: &str) -> bool {
    [
        &device.device_id,
        &device.display_name,
        &device.friendly_name,
    ]
    .iter()
    .any(|id| !id.is_empty() && id.eq_ignore_ascii_case(name))
}

/// The output's GDI name, which capture takes; the given name if the output isn't active
pub fn map_output_name(name: &str) -> String {
    let is_gdi_name = name
        .get(..11)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"\\.\DISPLAY"));
    if name.is_empty() || is_gdi_name {
        return name.into();
    }
    display::api::observe_query(|| enum_available_devices(false))
        .unwrap_or_default()
        .into_iter()
        .find(|device| is_named(device, name))
        .map(|device| device.display_name)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| name.into())
}

pub fn is_output_active(name: &str) -> bool {
    name.is_empty()
        || display::api::observe_query(|| enum_available_devices(false))
            .unwrap_or_default()
            .iter()
            .find(|device| is_named(device, name))
            .is_some_and(|device| !device.display_name.is_empty())
}

#[derive(Clone, Copy, PartialEq)]
pub enum OutputState {
    /// Windows failed to tell, which doesn't mean the output is missing
    Unknown,
    Missing,
    Inactive,
    /// Active on another GPU than the configured one
    AdapterMismatch,
    Active,
}

/// The state of an output of any driver, of the primary one without a name
pub fn get_output_state(name: &str) -> OutputState {
    let Some(devices) = query_devices(false) else {
        return OutputState::Unknown;
    };
    let device = devices.into_iter().find(|device| {
        if name.is_empty() {
            !device.display_name.is_empty() && device.info.as_ref().is_some_and(|info| info.primary)
        } else {
            is_named(device, name)
        }
    });
    match device {
        None => OutputState::Missing,
        Some(device) if device.display_name.is_empty() => OutputState::Inactive,
        Some(device) if is_on_configured_adapter(slice::from_ref(&device.display_name)) => {
            OutputState::Active
        }
        Some(_) => OutputState::AdapterMismatch,
    }
}

/// Whether the GPU drives one of the outputs; none if Windows failed to tell
fn does_adapter_drive(adapter: LUID, outputs: &[String]) -> Option<bool> {
    let mut query = Err(ERROR_INSUFFICIENT_BUFFER);
    for _ in 0..3 {
        query = vdisplay::query_paths(QDC_ONLY_ACTIVE_PATHS);
        if !matches!(query, Err(ERROR_INSUFFICIENT_BUFFER)) {
            break;
        }
    }
    let (paths, _) = query.ok()?;
    let mut is_known = true;
    // The target is on the GPU with the physical output. The source only has the GDI name.
    for path in paths
        .iter()
        .filter(|path| path.targetInfo.adapterId == adapter)
    {
        let name = vdisplay::get_source_name(path).filter(|name| !name.is_empty());
        match name {
            Some(name) => {
                if outputs
                    .iter()
                    .any(|output| output.eq_ignore_ascii_case(&name))
                {
                    return Some(true);
                }
            }
            None => is_known = false,
        }
    }
    is_known.then_some(false)
}

/// Whether one of the outputs is on the configured capture adapter. Assumed when that can't be
/// told: capture itself refuses another GPU.
pub fn is_on_configured_adapter(outputs: &[String]) -> bool {
    if outputs.is_empty() {
        return false;
    }
    if settings::get().video.adapter_name.to_str().is_empty() {
        return true;
    }
    // Polled from several places
    static LAST_LOGGED: AtomicU8 = AtomicU8::new(0);
    let is_new = |state| LAST_LOGGED.swap(state, Ordering::Relaxed) != state;
    let adapter = match adapter::resolve_configured() {
        Ok(adapter) => adapter,
        Err(reason) => {
            if is_new(1) {
                warn!(
                    "Configured capture adapter identity could not be resolved (status={}); treating active physical displays as present rather than creating a virtual display on an arbitrary GPU.",
                    reason.get_name()
                );
            }
            return true;
        }
    };
    let name = &adapter.description;
    match does_adapter_drive(adapter.details.AdapterLuid, outputs) {
        None => {
            if is_new(2) {
                warn!(
                    "Could not determine whether configured capture adapter '{name}' drives an active physical display; preserving the physical-display result."
                );
            }
            true
        }
        Some(false) => {
            if is_new(3) {
                info!(
                    "Active physical display(s) belong to a different GPU than configured capture adapter '{name}'. Treating this host as displayless so virtual-display creation can submit the configured render-adapter request."
                );
            }
            false
        }
        Some(true) => {
            if is_new(4) {
                debug!("Configured capture adapter '{name}' drives an active physical display.");
            }
            true
        }
    }
}

pub fn get_topology() -> Vec<Vec<String>> {
    let _skip = skip_recovery();
    get_current_topology()
}

#[derive(Deserialize)]
pub struct TopologyDefinition {
    topology: Vec<Vec<String>>,
    monitor_positions: BTreeMap<String, Point>,
    /// Empty if none
    primary_device: String,
}

/// Applies a requested topology, then the monitor positions and the primary display
pub fn apply_topology(definition: &TopologyDefinition, label: &str) -> bool {
    let mut ok = true;
    if !definition.topology.is_empty() {
        let current = run_as_user(false, get_current_topology);
        if is_topology_same(&current, &definition.topology) {
            debug!("Display helper: requested topology already active ({label}).");
        } else {
            info!("Display helper: applying requested topology ({label}).");
            ok = run_as_user(true, || set_topology(&definition.topology));
            if !ok {
                warn!("Display helper: requested topology apply failed ({label}).");
            }
        }
    }
    for (id, point) in &definition.monitor_positions {
        debug!(
            "Display helper: setting origin for {id} to ({},{}) after {label}.",
            point.x, point.y
        );
        if !run_as_user(true, || set_display_origin(id, *point)) {
            warn!("Display helper: failed to set origin for {id} ({label}).");
            // Do not continue applying later origins after one move fails. A
            // second move can occupy the failed device's still-current origin and
            // turn an otherwise extended topology into an unintended clone.
            return false;
        }
    }
    let primary = &definition.primary_device;
    if !primary.is_empty() && !run_as_user(true, || set_as_primary(primary)) {
        warn!("Display helper: failed to set remote composed primary {primary} ({label}).");
        ok = false;
    }
    ok
}

/// Applies the configuration without the helper, then the requested topology and positions
pub fn apply_in_process(
    config: &SingleDisplayConfiguration,
    definition: &TopologyDefinition,
) -> ApplyResult {
    let result = run_as_user(true, || Some(SettingsManager::default().apply(config)))
        .unwrap_or(ApplyResult::DevicePrepFailed);
    let ok = result == ApplyResult::Ok;
    info!(
        "Display helper (in-process): APPLY result={}",
        if ok { "Ok" } else { "Failed" }
    );
    if !ok {
        return result;
    }
    if !definition.topology.is_empty() {
        debug!("Display helper (in-process): applying topology override.");
        run_as_user(true, || set_topology(&definition.topology));
    }
    for (id, point) in &definition.monitor_positions {
        debug!(
            "Display helper (in-process): setting origin for {id} to ({},{}).",
            point.x, point.y
        );
        run_as_user(true, || set_display_origin(id, *point));
    }
    ApplyResult::Ok
}

/// The IDs of the physical displays; empty unless every path's display is known
pub fn get_physical_ids() -> BTreeSet<String> {
    let Some((paths, _)) = query_display_config(true) else {
        return BTreeSet::new();
    };
    let mut ids = BTreeSet::new();
    for path in &paths {
        let id = get_device_id(path);
        match is_managed_output(&id) {
            Some(false) => {
                ids.insert(id);
            }
            Some(true) => {}
            None => return BTreeSet::new(),
        }
    }
    ids
}

/// The physical displays' settings; none unless all of them were read
pub fn capture_physical() -> Option<Snapshot> {
    let mut topology = run_as_user(false, get_current_topology);
    let mut ids = BTreeSet::new();
    for group in &mut topology {
        let mut physical = Vec::new();
        for id in group.iter() {
            if !is_managed_output(id)? {
                physical.push(id.clone());
                ids.insert(id.clone());
            }
        }
        *group = physical;
    }
    topology.retain(|group| !group.is_empty());
    if ids.is_empty() {
        return None;
    }
    let modes = run_as_user(false, || get_current_display_modes(&ids));
    if modes.len() != ids.len() {
        return None;
    }
    let hdr_states = run_as_user(false, || get_current_hdr_states(&ids));
    let primary_device = run_as_user(false, || get_primary_device(&topology));
    if primary_device.is_empty() {
        return None;
    }
    let (paths, mode_infos) = query_display_config(false)?;
    let mut origins = BTreeMap::new();
    for path in &paths {
        let id = get_device_id(path);
        if is_managed_output(&id)? || !ids.contains(&id) {
            continue;
        }
        let source = mode_infos.iter().find(|mode| {
            mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                && mode.id == path.sourceInfo.id
                && mode.adapterId.HighPart == path.sourceInfo.adapterId.HighPart
                && mode.adapterId.LowPart == path.sourceInfo.adapterId.LowPart
        });
        if let Some(mode) = source {
            let position = unsafe { mode.Anonymous.sourceMode.position };
            origins.insert(
                id,
                Point {
                    x: position.x,
                    y: position.y,
                },
            );
        }
    }
    (origins.len() == ids.len()).then_some(Snapshot {
        topology,
        modes,
        hdr_states,
        primary_device,
        origins,
    })
}

/// Reapplies the snapshot and verifies it took
pub fn restore_physical(snapshot: &Snapshot) -> bool {
    run_as_user(true, || set_topology(&snapshot.topology))
        && run_as_user(true, || set_display_modes_temporary(&snapshot.modes))
        && snapshot
            .origins
            .iter()
            .all(|(id, origin)| run_as_user(true, || set_display_origin(id, *origin)))
        && run_as_user(true, || set_as_primary(&snapshot.primary_device))
        && (snapshot.hdr_states.is_empty()
            || run_as_user(true, || set_hdr_states(&snapshot.hdr_states)))
        && capture_physical().is_some_and(|verified| verified == *snapshot)
}

pub fn read_edid(id: &str) -> Vec<u8> {
    if id.is_empty() {
        return Vec::new();
    }
    let _skip = skip_recovery();
    let Some((paths, _)) = query_display_config(true) else {
        return Vec::new();
    };
    let sources = collect_source_data(&paths);
    let data = sources.get(id).or_else(|| {
        sources
            .iter()
            .find(|(device_id, _)| device_id.eq_ignore_ascii_case(id))
            .map(|(_, data)| data)
    });
    let Some(data) = data else {
        return Vec::new();
    };
    let Some(first) = data.source_to_path.keys().next() else {
        return Vec::new();
    };
    data.source_to_path
        .get(&data.active_source.unwrap_or(*first))
        .and_then(|&index| paths.get(index))
        .map(get_edid)
        .unwrap_or_default()
}

fn is_hdr_unsupported(id: &str) -> Option<bool> {
    let query = || {
        let _skip = skip_recovery();
        let (paths, _) = query_display_config(false)?;
        let index = get_active_path(id, &paths)?;
        is_hdr_supported(&paths[index]).map(|supported| !supported)
    };
    query().or_else(|| win::impersonate(&win::get_user_token(true)?, query).flatten())
}

/// Sets the display's HDR state when allowed and verifies it; SDR-only displays count as SDR
pub fn apply_hdr_state(id: &str, enabled: bool, allow_mutation: bool) -> bool {
    let desired = Some(if enabled {
        HdrState::Enabled
    } else {
        HdrState::Disabled
    });
    let ids = BTreeSet::from([id.to_owned()]);
    let read = || {
        run_as_user(false, || get_current_hdr_states(&ids))
            .get(id)
            .copied()
    };
    let Some(current) = read() else {
        return false;
    };
    if current.is_none() {
        return !enabled && is_hdr_unsupported(id).unwrap_or(false);
    }
    if current == desired {
        return true;
    }
    if !allow_mutation
        || !run_as_user(true, || {
            set_hdr_states(&BTreeMap::from([(id.to_owned(), desired)]))
        })
    {
        return false;
    }
    // Windows may acknowledge the request before advanced color settles
    for _ in 0..30 {
        if read() == Some(desired) {
            return true;
        }
        sleep(Duration::from_millis(100));
    }
    false
}

pub fn restore_monitor_settings() -> bool {
    run_as_user(true, display::device::restore_monitor_settings)
}

/// Brings back a physical display when none is active: the display database, else one connected
/// physical display at a time
pub fn recover_physical(database_restored: &mut bool) -> bool {
    let physical = |device: &EnumeratedDevice| {
        let path = device
            .monitor_device_path
            .encode_utf16()
            .collect::<Vec<_>>();
        !device.device_id.is_empty()
            && !vdisplay::is_virtual_display_monitor_path(&path)
            && !device
                .edid
                .as_ref()
                .is_some_and(|edid| edid.manufacturer_id == "SDD" || edid.manufacturer_id == "SMK")
    };
    let any_active = |devices: &[EnumeratedDevice]| {
        devices
            .iter()
            .any(|device| physical(device) && device.info.is_some())
    };
    let list = || run_as_user(false, || enum_available_devices(true));
    if any_active(&list()) {
        return true;
    }
    // The terminal dispatch fence has verified helper exit before this native
    // fallback; a dispatched but failed REVERT cannot race the repair.
    *database_restored = restore_monitor_settings() || *database_restored;
    let devices = list();
    if any_active(&devices) {
        return true;
    }
    // With no working physical layout left, try one connected physical target
    // at a time. setTopology lets Windows choose a supported display mode.
    for device in devices.iter().filter(|device| physical(device)) {
        if run_as_user(true, || set_topology(&[vec![device.device_id.clone()]]))
            && any_active(&list())
        {
            info!("Virtual display cleanup: emergency recovery activated a physical monitor.");
            return true;
        }
    }
    false
}
