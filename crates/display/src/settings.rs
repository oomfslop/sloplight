//! libdisplaydevice's SettingsManager with in-memory persistence: one transaction that prepares
//! topology, primary device, modes and HDR from a cached initial state, undoing on failure

use std::collections::{BTreeMap, BTreeSet};
use std::thread::sleep;
use std::time::Duration;

use log::{debug, error, info, warn};

use crate::device::*;
use crate::types::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ApplyResult {
    Ok,
    ApiTemporarilyUnavailable,
    DevicePrepFailed,
    PrimaryDevicePrepFailed,
    DisplayModePrepFailed,
    HdrStatePrepFailed,
}

fn primary_device_ids(devices: &[EnumeratedDevice]) -> BTreeSet<String> {
    devices
        .iter()
        .filter(|d| d.info.as_ref().is_some_and(|i| i.primary))
        .map(|d| d.device_id.clone())
        .collect()
}

fn all_device_ids(devices: &[EnumeratedDevice]) -> BTreeSet<String> {
    devices.iter().map(|d| d.device_id.clone()).collect()
}

pub fn other_devices_in_group(topology: &[Vec<String>], target: &str) -> BTreeSet<String> {
    topology
        .iter()
        .find(|group| group.iter().any(|id| id == target))
        .map(|group| group.iter().filter(|id| *id != target).cloned().collect())
        .unwrap_or_default()
}

pub fn compute_initial_state(
    previous: Option<&InitialState>,
    topology_before: &[Vec<String>],
    devices: &[EnumeratedDevice],
) -> Option<InitialState> {
    // A constant base lets settings be re-applied without reverting in between
    if let Some(previous) = previous {
        return Some(previous.clone());
    }
    let primary_devices = primary_device_ids(devices);
    if primary_devices.is_empty() {
        error!("Enumerated device list does not contain primary devices!");
        return None;
    }
    Some(InitialState {
        topology: topology_before.to_vec(),
        primary_devices,
    })
}

fn strip_initial_state(
    initial: &InitialState,
    devices: &[EnumeratedDevice],
) -> Option<InitialState> {
    let available = all_device_ids(devices);
    let topology: Vec<Vec<String>> = initial
        .topology
        .iter()
        .map(|group| {
            group
                .iter()
                .filter(|id| available.contains(*id))
                .cloned()
                .collect::<Vec<_>>()
        })
        .filter(|group| !group.is_empty())
        .collect();
    let mut primary_devices: BTreeSet<String> = initial
        .primary_devices
        .intersection(&available)
        .cloned()
        .collect();
    if topology.is_empty() {
        warn!(
            "Enumerated device list does not contain any devices from the initial state! Returning empty topology for manual configuration."
        );
        let mut current = primary_device_ids(devices);
        if current.is_empty() {
            current = available;
        }
        if current.is_empty() {
            error!("No devices available at all!");
            return None;
        }
        return Some(InitialState {
            topology: Vec::new(),
            primary_devices: current,
        });
    }
    if primary_devices.is_empty() {
        // The initial primary device is gone, the current one is the best guess
        primary_devices = primary_device_ids(devices);
        if primary_devices.is_empty() {
            error!("Enumerated device list does not contain primary devices!");
            return None;
        }
    }
    if initial.topology != topology || initial.primary_devices != primary_devices {
        warn!(
            "Trying to apply configuration without reverting back to initial topology first, however not all devices from that topology are available.\nWill try adapting the initial topology that is used as a base:\n  - topology: {} -> {}\n  - primary devices: {} -> {}",
            to_json(&initial.topology),
            to_json(&topology),
            to_json(&initial.primary_devices),
            to_json(&primary_devices)
        );
    }
    Some(InitialState {
        topology,
        primary_devices,
    })
}

fn compute_new_topology(
    prep: DevicePreparation,
    configuring_primary: bool,
    device: &str,
    additional: &BTreeSet<String>,
    initial: &[Vec<String>],
) -> Vec<Vec<String>> {
    match prep {
        DevicePreparation::VerifyOnly => initial.to_vec(),
        // Only the device, or the whole primary duplicate group
        DevicePreparation::EnsureOnlyDisplay if configuring_primary => {
            vec![
                std::iter::once(device.to_owned())
                    .chain(additional.iter().cloned())
                    .collect(),
            ]
        }
        DevicePreparation::EnsureOnlyDisplay => vec![vec![device.to_owned()]],
        _ if !flatten_topology(initial).contains(device) => {
            let mut topology = initial.to_vec();
            topology.push(vec![device.to_owned()]);
            topology
        }
        _ => initial.to_vec(),
    }
}

/// The new topology, the device to configure (the original primary when no ID is given) and its
/// duplicates
pub fn compute_new_topology_and_metadata(
    prep: DevicePreparation,
    device_id: &str,
    initial: &InitialState,
    log: bool,
) -> (Vec<Vec<String>>, String, BTreeSet<String>) {
    let configuring_primary = device_id.is_empty();
    let mut device = device_id.to_owned();
    let mut additional = BTreeSet::new();
    if configuring_primary {
        let primary = initial.topology.iter().find_map(|group| {
            group
                .iter()
                .find(|id| initial.primary_devices.contains(*id))
        });
        if let Some(primary) = primary {
            device = primary.clone();
        } else if let Some(first) = initial.primary_devices.iter().next() {
            device = first.clone();
        } else if let Some(first) = initial.topology.iter().find_map(|group| group.first()) {
            device = first.clone();
        }
    }
    if !device.is_empty() {
        additional = other_devices_in_group(&initial.topology, &device);
    }
    if log {
        info!(
            "Will compute new display device topology from the following input:\n  - initial topology: {}\n  - initial primary devices: {}\n  - configuring unspecified device: {}\n  - device to configure: {}\n  - additional devices to configure: {}",
            to_json(&initial.topology),
            to_json(&initial.primary_devices),
            configuring_primary,
            to_json(&device),
            to_json(&additional)
        );
    }
    let topology = compute_new_topology(
        prep,
        configuring_primary,
        &device,
        &additional,
        &initial.topology,
    );
    let flattened = flatten_topology(&topology);
    if !device.is_empty() && !flattened.contains(&device) {
        device = flattened.iter().next().cloned().unwrap_or_default();
    }
    let additional = if device.is_empty() {
        BTreeSet::new()
    } else {
        other_devices_in_group(&topology, &device)
    };
    (topology, device, additional)
}

fn joined(device: &str, additional: &BTreeSet<String>) -> Vec<String> {
    std::iter::once(device.to_owned())
        .chain(additional.iter().cloned())
        .collect()
}

fn compute_new_display_modes(
    config: &SingleDisplayConfiguration,
    device: &str,
    additional: &BTreeSet<String>,
    original: &BTreeMap<String, DisplayMode>,
) -> BTreeMap<String, DisplayMode> {
    let mut modes = original.clone();
    // Duplicates must share a resolution
    if let Some(resolution) = config.resolution {
        for id in joined(device, additional) {
            modes.entry(id).or_default().resolution = resolution;
        }
    }
    if let Some(rate) = config.refresh_rate {
        // 4 decimal places, the rest is up to Windows
        let rate = match rate {
            FloatingPoint::Rational(rate) => rate,
            FloatingPoint::Double(value) => Rational::new((value * 10000.0).round() as u32, 10000),
        };
        // A specified device's duplicates may differ in refresh rate
        let ids = if config.device_id.is_empty() {
            joined(device, additional)
        } else {
            vec![device.to_owned()]
        };
        for id in ids {
            modes.entry(id).or_default().refresh_rate = rate;
        }
    }
    modes
}

fn compute_new_hdr_states(
    config: &SingleDisplayConfiguration,
    device: &str,
    additional: &BTreeSet<String>,
    original: &BTreeMap<String, Option<HdrState>>,
) -> BTreeMap<String, Option<HdrState>> {
    let mut states = original.clone();
    if let Some(state) = config.hdr_state {
        let ids = if config.device_id.is_empty() {
            joined(device, additional)
        } else {
            vec![device.to_owned()]
        };
        for id in ids {
            states.insert(id, Some(state));
        }
    }
    states
}

pub fn get_primary_device(topology: &[Vec<String>]) -> String {
    flatten_topology(topology)
        .into_iter()
        .find(|id| is_device_primary(id))
        .unwrap_or_default()
}

/// Temporarily turns HDR off and back on for the enabled devices
pub fn blank_hdr_states(delay: Duration) {
    let topology = get_current_topology();
    if !is_topology_valid(&topology) {
        error!("Got an invalid topology while trying to blank HDR states!");
        return;
    }
    let current = get_current_hdr_states(&flatten_topology(&topology));
    if current.is_empty() {
        error!(
            "Failed to get current HDR states! Topology:\n{}",
            to_pretty_json(&topology)
        );
        return;
    }
    let enabled: Vec<&String> = current
        .iter()
        .filter(|(_, state)| **state == Some(HdrState::Enabled))
        .map(|(id, _)| id)
        .collect();
    if enabled.is_empty() {
        return;
    }
    let with = |state| {
        enabled
            .iter()
            .map(|id| ((*id).clone(), Some(state)))
            .collect::<BTreeMap<_, _>>()
    };
    info!(
        "Applying HDR state \"blank\" workaround ({}ms) to devices: {}",
        delay.as_millis(),
        to_json(&enabled)
    );
    if !set_hdr_states(&with(HdrState::Disabled)) {
        error!("Failed to apply inverse HDR states during \"blank\"!");
        return;
    }
    sleep(delay);
    if !set_hdr_states(&with(HdrState::Enabled)) {
        error!("Failed to apply original HDR states during \"blank\"!");
    }
}

#[derive(Default)]
pub struct SettingsManager {
    state: Option<ConfigState>,
}

type Undo = Box<dyn FnOnce()>;

impl SettingsManager {
    pub fn apply(&mut self, config: &SingleDisplayConfiguration) -> ApplyResult {
        let api_access = is_api_access_available();
        info!("Trying to apply display device settings. API is available: {api_access}");
        if !api_access {
            return ApplyResult::ApiTemporarilyUnavailable;
        }
        info!(
            "Using the following configuration:\n{}",
            to_pretty_json(config)
        );
        let topology_before = get_current_topology();
        if !is_topology_valid(&topology_before) {
            error!(
                "Retrieved current topology is invalid:\n{}",
                to_pretty_json(&topology_before)
            );
            return ApplyResult::DevicePrepFailed;
        }
        info!(
            "Active topology before any changes:\n{}",
            to_pretty_json(&topology_before)
        );
        // Undone in reverse order unless the whole transaction succeeds
        let mut undo: Vec<Undo> = vec![Box::new({
            let topology = topology_before.clone();
            move || {
                // Settings reverted while preparing the topology stay reverted
                if !set_topology(&topology) {
                    error!("Failed to revert back to topology in the topology guard!");
                }
            }
        })];
        let result = self.prepare(config, &topology_before, &mut undo);
        if result == ApplyResult::Ok {
            return result;
        }
        undo.into_iter().rev().for_each(|undo| undo());
        result
    }

    fn prepare(
        &mut self,
        config: &SingleDisplayConfiguration,
        topology_before: &[Vec<String>],
        undo: &mut Vec<Undo>,
    ) -> ApplyResult {
        let Some((mut state, device, additional)) = self.prepare_topology(config, topology_before)
        else {
            return ApplyResult::DevicePrepFailed;
        };
        if !self.prepare_primary(config, &device, &mut state, undo) {
            return ApplyResult::PrimaryDevicePrepFailed;
        }
        if !self.prepare_modes(config, &device, &additional, &mut state, undo) {
            return ApplyResult::DisplayModePrepFailed;
        }
        if !self.prepare_hdr(config, &device, &additional, &mut state, undo) {
            return ApplyResult::HdrStatePrepFailed;
        }
        self.state = Some(state);
        ApplyResult::Ok
    }

    fn prepare_topology(
        &self,
        config: &SingleDisplayConfiguration,
        topology_before: &[Vec<String>],
    ) -> Option<(ConfigState, String, BTreeSet<String>)> {
        let devices = enum_available_devices(false);
        if devices.is_empty() {
            error!("Failed to enumerate display devices!");
            return None;
        }
        info!("Currently available devices:\n{}", to_pretty_json(&devices));
        if !config.device_id.is_empty() && !devices.iter().any(|d| d.device_id == config.device_id)
        {
            error!(
                "Device \"{}\" is not available in the system!",
                config.device_id
            );
            return None;
        }
        let initial = compute_initial_state(
            self.state.as_ref().map(|s| &s.initial),
            topology_before,
            &devices,
        )?;
        let mut state = ConfigState {
            initial,
            modified: ModifiedState::default(),
        };
        let stripped = strip_initial_state(&state.initial, &devices)?;
        let (topology, device, mut additional) = compute_new_topology_and_metadata(
            config.device_prep,
            &config.device_id,
            &stripped,
            true,
        );
        let change_needed = !is_topology_same(topology_before, &topology);
        info!(
            "Newly computed display device topology data:\n  - topology: {}\n  - change is needed: {}\n  - additional devices to configure: {}",
            to_json(&topology),
            change_needed,
            to_json(&additional)
        );
        if !flatten_topology(&topology).contains(&device) {
            error!("Device {} is not active!", to_json(&device));
            return None;
        }
        if !change_needed {
            state.modified.topology = topology;
            return Some((state, device, additional));
        }
        if !set_topology(&topology) {
            error!("Failed to apply new configuration, because a new topology could not be set!");
            return None;
        }
        let applied = get_current_topology();
        if !is_topology_valid(&applied) {
            error!("Failed to get applied topology after setTopology!");
            return None;
        }
        if !is_topology_same(&topology, &applied) {
            warn!(
                "Applied topology differs from requested topology. Using applied topology for subsequent steps."
            );
            if !flatten_topology(&applied).contains(&device) {
                error!(
                    "Device {} is not active in the applied topology!",
                    to_json(&device)
                );
                return None;
            }
            additional = other_devices_in_group(&applied, &device);
        }
        state.modified.topology = applied;
        Some((state, device, additional))
    }

    fn prepare_primary(
        &self,
        config: &SingleDisplayConfiguration,
        device: &str,
        state: &mut ConfigState,
        undo: &mut Vec<Undo>,
    ) -> bool {
        let cached = self
            .state
            .as_ref()
            .map(|s| s.modified.original_primary_device.clone())
            .unwrap_or_default();
        let ensure = config.device_prep == DevicePreparation::EnsurePrimary;
        let mut current = String::new();
        if ensure || !cached.is_empty() {
            current = get_primary_device(&state.modified.topology);
            if current.is_empty() {
                error!(
                    "Failed to get primary device for the topology! Searched topology:\n{}",
                    to_pretty_json(&state.modified.topology)
                );
                return false;
            }
        }
        let mut try_change = |new_device: &str, preamble: &str, failure: &str| {
            if current == new_device {
                return true;
            }
            info!("{preamble}{}", to_json(&new_device));
            if !set_as_primary(new_device) {
                error!("{failure}");
                return false;
            }
            let previous = current.clone();
            undo.push(Box::new(move || {
                if !set_as_primary(&previous) {
                    error!(
                        "failed to revert primary device in primaryGuardFn! Used the following device id:\n{}",
                        to_pretty_json(&previous)
                    );
                }
            }));
            true
        };
        if ensure {
            let original = if cached.is_empty() {
                current.clone()
            } else {
                cached
            };
            if !try_change(
                device,
                "Changing primary display to:\n",
                "Failed to apply new configuration, because a new primary device could not be set!",
            ) {
                return false;
            }
            state.modified.original_primary_device = original;
            return true;
        }
        if !cached.is_empty() {
            if !flatten_topology(&state.modified.topology).contains(&cached) {
                warn!(
                    "Skipping restore of original primary device {} because it is not present in the active topology.",
                    to_json(&cached)
                );
            } else if !try_change(
                &cached,
                "Changing primary display back to:\n",
                "Failed to restore original primary device!",
            ) {
                return false;
            }
        }
        true
    }

    fn prepare_modes(
        &self,
        config: &SingleDisplayConfiguration,
        device: &str,
        additional: &BTreeSet<String>,
        state: &mut ConfigState,
        undo: &mut Vec<Undo>,
    ) -> bool {
        let devices = flatten_topology(&state.modified.topology);
        let mut cached = self
            .state
            .as_ref()
            .map(|s| s.modified.original_modes.clone())
            .unwrap_or_default();
        cached.retain(|id, _| {
            let keep = devices.contains(id);
            if !keep {
                info!("Dropping cached display mode for device {id} because it is not part of the current topology.");
            }
            keep
        });
        let change_required = config.resolution.is_some() || config.refresh_rate.is_some();
        let mut current = BTreeMap::new();
        if change_required || !cached.is_empty() {
            current = get_current_display_modes(&devices);
            if current.is_empty() {
                error!("Failed to get current display modes!");
                return false;
            }
        }
        let mut try_change = |modes: &BTreeMap<String, DisplayMode>,
                              preamble: &str,
                              failure: &str| {
            if current == *modes {
                return true;
            }
            info!("{preamble}{}", to_pretty_json(modes));
            if !set_display_modes(modes) {
                error!("{failure}");
                return false;
            }
            // Internal checks can skip a change that looked needed
            if current != get_current_display_modes(&devices) {
                let previous = current.clone();
                undo.push(Box::new(move || {
                    if !set_display_modes_temporary(&previous) {
                        error!(
                            "failed to revert display modes in modeGuardFn! Used the following modes:\n{}",
                            to_pretty_json(&previous)
                        );
                    }
                }));
            }
            true
        };
        if change_required {
            let mut original = if cached.is_empty() {
                current.clone()
            } else {
                cached
            };
            for (id, mode) in &current {
                original.entry(id.clone()).or_insert(*mode);
            }
            let modes = compute_new_display_modes(config, device, additional, &original);
            if !try_change(
                &modes,
                "Changing display modes to:\n",
                "Failed to apply new configuration, because new display modes could not be set!",
            ) {
                return false;
            }
            state.modified.original_modes = original;
            return true;
        }
        cached.is_empty()
            || try_change(
                &cached,
                "Changing display modes back to:\n",
                "Failed to restore original display modes!",
            )
    }

    fn prepare_hdr(
        &self,
        config: &SingleDisplayConfiguration,
        device: &str,
        additional: &BTreeSet<String>,
        state: &mut ConfigState,
        undo: &mut Vec<Undo>,
    ) -> bool {
        let devices = flatten_topology(&state.modified.topology);
        let mut cached = self
            .state
            .as_ref()
            .map(|s| s.modified.original_hdr_states.clone())
            .unwrap_or_default();
        cached.retain(|id, _| {
            let keep = devices.contains(id);
            if !keep {
                info!("Dropping cached HDR state for device {id} because it is not part of the current topology.");
            }
            keep
        });
        let mut current = BTreeMap::new();
        if config.hdr_state.is_some() || !cached.is_empty() {
            current = get_current_hdr_states(&devices);
            if current.is_empty() {
                error!("Failed to get current HDR states!");
                return false;
            }
        }
        let mut try_change = |states: &BTreeMap<String, Option<HdrState>>,
                              force: bool,
                              preamble: &str,
                              failure: &str| {
            if !force && current == *states {
                return true;
            }
            if current != *states {
                info!("{preamble}{}", to_pretty_json(states));
            } else {
                debug!("Forcing HDR state apply even though reported states already match.");
            }
            if !set_hdr_states(states) {
                error!("{failure}");
                return false;
            }
            let previous = current.clone();
            undo.push(Box::new(move || {
                if !set_hdr_states(&previous) {
                    error!(
                        "failed to revert HDR states in hdrStateGuardFn! Used the following HDR states:\n{}",
                        to_pretty_json(&previous)
                    );
                }
            }));
            true
        };
        if config.hdr_state.is_some() {
            let original = if cached.is_empty() {
                current.clone()
            } else {
                cached
            };
            let states = compute_new_hdr_states(config, device, additional, &original);
            if !try_change(
                &states,
                true,
                "Changing HDR states to:\n",
                "Failed to apply new configuration, because new HDR states could not be set!",
            ) {
                return false;
            }
            state.modified.original_hdr_states = original;
            return true;
        }
        cached.is_empty()
            || try_change(
                &cached,
                false,
                "Changing HDR states back to:\n",
                "Failed to restore original HDR states!",
            )
    }

    pub fn reset(&mut self) -> bool {
        info!("Trying to reset persistent display device settings.");
        self.state = None;
        true
    }
}
