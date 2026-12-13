//! The helper's display operations: settings transactions, snapshots, refresh rates and
//! rotations, each a native mutation under the borrow gate

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;
use std::thread::sleep;
use std::time::{Duration, Instant};

use display::api::*;
use display::device::*;
use display::settings::{
    ApplyResult, SettingsManager, compute_initial_state, compute_new_topology_and_metadata,
};
use display::types::*;
use log::{info, warn};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_2DREGION, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
    DISPLAYCONFIG_MODE_INFO_TYPE_TARGET, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_PIXELFORMAT_32BPP,
    DISPLAYCONFIG_RATIONAL, DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE, DISPLAYCONFIG_SOURCE_MODE,
    DISPLAYCONFIG_VIDEO_SIGNAL_INFO,
};
use windows::Win32::Foundation::{ERROR_GEN_FAILURE, POINTL};
use windows::Win32::Graphics::Gdi::{
    CDS_NORESET, CDS_RESET, CDS_TYPE, CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW,
    DEVMODE_DISPLAY_ORIENTATION, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_DISPLAYORIENTATION,
    DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
    EnumDisplaySettingsExW,
};
use windows::core::PCWSTR;

use crate::borrow::{NativeScope, enter_native_scope};
use crate::codec::{
    LayoutRotations, normalize_device_id, normalize_rotation_degrees, recovery_snapshot_matches,
};
use crate::model::{ActivationTarget, ApplyStatus, ResolvedTarget, TargetKind, TopologyPlan};

#[derive(Default)]
struct Transaction {
    manager: SettingsManager,
    verified_sources: BTreeMap<String, DISPLAYCONFIG_SOURCE_MODE>,
    verified_refreshes: BTreeMap<String, DISPLAYCONFIG_RATIONAL>,
    verified_hdr_states: BTreeMap<String, HdrState>,
}

#[derive(Default)]
pub struct Displays {
    transaction: Mutex<Transaction>,
}

fn enter_mutation() -> Option<NativeScope> {
    enter_native_scope(true, &|| false)
}

fn get_enumerated_id(device: &EnumeratedDevice) -> &str {
    if device.device_id.is_empty() {
        &device.display_name
    } else {
        &device.device_id
    }
}

fn same_luid(a: windows::Win32::Foundation::LUID, b: windows::Win32::Foundation::LUID) -> bool {
    a.LowPart == b.LowPart && a.HighPart == b.HighPart
}

fn refresh_rates_match(desired: FloatingPoint, actual: Rational) -> bool {
    match desired {
        FloatingPoint::Rational(desired) => fuzzy_compare_refresh_rates(desired, actual),
        FloatingPoint::Double(_) => {
            match (desired.to_f64(), FloatingPoint::Rational(actual).to_f64()) {
                (Some(desired), Some(actual)) => (desired - actual).abs() <= 0.9,
                _ => false,
            }
        }
    }
}

/// The current DEVMODEW including driver-specific bytes some GPU drivers attach
fn read_full_devmode(display_name: &[u16]) -> Option<Vec<u64>> {
    let mut probe = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let read = |mode: *mut DEVMODEW| unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(display_name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            mode,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
        .as_bool()
    };
    if !read(&mut probe) {
        return None;
    }
    let total = usize::from(probe.dmSize) + usize::from(probe.dmDriverExtra);
    let mut buffer = vec![0u64; total.div_ceil(8).max(size_of::<DEVMODEW>().div_ceil(8))];
    let mode = buffer.as_mut_ptr().cast::<DEVMODEW>();
    unsafe {
        (*mode).dmSize = probe.dmSize;
        (*mode).dmDriverExtra = probe.dmDriverExtra;
    }
    read(mode).then_some(buffer)
}

fn get_orientation(buffer: &[u64]) -> u32 {
    unsafe {
        (*buffer.as_ptr().cast::<DEVMODEW>())
            .Anonymous1
            .Anonymous2
            .dmDisplayOrientation
            .0
    }
}

fn read_rotation_degrees(display_name: &[u16]) -> Option<i32> {
    let orientation = get_orientation(&read_full_devmode(display_name)?);
    (orientation <= 3).then_some(orientation as i32 * 90)
}

fn change_display_settings(
    display_name: Option<&[u16]>,
    mode: Option<&[u64]>,
    flags: CDS_TYPE,
) -> i32 {
    unsafe {
        ChangeDisplaySettingsExW(
            display_name.map_or(PCWSTR::null(), |name| PCWSTR(name.as_ptr())),
            mode.map(|mode| mode.as_ptr().cast::<DEVMODEW>()),
            None,
            flags,
            None,
        )
    }
    .0
}

impl Displays {
    pub fn apply(&self, config: &SingleDisplayConfiguration) -> ApplyStatus {
        let Some(_scope) = enter_mutation() else {
            return ApplyStatus::HelperUnavailable;
        };
        let mut transaction = self.transaction.lock().unwrap();
        let _skip = skip_recovery();
        let status = match transaction.manager.apply(config) {
            ApplyResult::Ok => ApplyStatus::Ok,
            ApplyResult::ApiTemporarilyUnavailable => ApplyStatus::Retryable,
            ApplyResult::DevicePrepFailed
            | ApplyResult::PrimaryDevicePrepFailed
            | ApplyResult::DisplayModePrepFailed => ApplyStatus::VerificationFailed,
            ApplyResult::HdrStatePrepFailed => ApplyStatus::HdrStateFailed,
        };
        if status == ApplyStatus::Ok && !config.device_id.is_empty() {
            // Verified state lets the reactivation lane fill in what the request didn't pin
            let Some((paths, modes)) = query_display_config(false) else {
                return status;
            };
            if let Some(path) = paths
                .iter()
                .find(|path| get_device_id(path).eq_ignore_ascii_case(&config.device_id))
                && let Some(index) = get_source_index(path, &modes)
            {
                let id = config.device_id.clone();
                transaction
                    .verified_sources
                    .insert(id.clone(), unsafe { modes[index].Anonymous.sourceMode });
                transaction
                    .verified_refreshes
                    .insert(id.clone(), path.targetInfo.refreshRate);
                let states = get_current_hdr_states(&BTreeSet::from([id.clone()]));
                if let Some(Some(state)) = states.get(&id) {
                    transaction.verified_hdr_states.insert(id, *state);
                }
            }
        }
        status
    }

    /// Re-adds a virtual target Windows dropped, beside the current peers and without retiming them
    pub fn reactivate_virtual_target(
        &self,
        config: &SingleDisplayConfiguration,
        cancelled: &dyn Fn() -> bool,
    ) -> ApplyStatus {
        if config.device_id.is_empty() || cancelled() {
            return ApplyStatus::Retryable;
        }
        let transaction = self.transaction.lock().unwrap();
        let _skip = skip_recovery();
        let desired_hdr = config.hdr_state.or_else(|| {
            transaction
                .verified_hdr_states
                .get(&config.device_id)
                .copied()
        });
        let Some((all_paths, all_modes)) = query_display_config(true) else {
            return ApplyStatus::Retryable;
        };
        if cancelled() {
            return ApplyStatus::Retryable;
        }
        let mut paths = Vec::new();
        let mut candidate = None;
        let mut right: i64 = 0;
        for path in &all_paths {
            let active = is_active(path);
            if get_device_id(path).eq_ignore_ascii_case(&config.device_id) {
                // The fullscreen transition may have settled while the repair was queued
                if active {
                    return ApplyStatus::Ok;
                }
                let source_busy = all_paths.iter().any(|other| {
                    is_active(other)
                        && same_luid(path.sourceInfo.adapterId, other.sourceInfo.adapterId)
                        && path.sourceInfo.id == other.sourceInfo.id
                });
                if is_available(path) && !source_busy && candidate.is_none() {
                    candidate = Some(*path);
                }
            }
            if active {
                paths.push(*path);
                if let Some(index) = get_source_index(path, &all_modes) {
                    let mode = unsafe { all_modes[index].Anonymous.sourceMode };
                    right = right
                        .max(i64::from(mode.position.x) + i64::from(mode.width))
                        .min(i64::from(i32::MAX));
                }
            }
        }
        let Some(mut target) = candidate else {
            return ApplyStatus::Retryable;
        };
        let saved_source = transaction.verified_sources.get(&config.device_id).copied();
        let resolution = match (config.resolution, saved_source) {
            (Some(resolution), _) => resolution,
            (None, Some(saved)) => Resolution {
                width: saved.width,
                height: saved.height,
            },
            (None, None) => return ApplyStatus::Retryable,
        };
        let rate = match config.refresh_rate {
            Some(FloatingPoint::Rational(r)) => DISPLAYCONFIG_RATIONAL {
                Numerator: r.numerator,
                Denominator: r.denominator,
            },
            Some(value) => match value.to_f64() {
                Some(hz) if hz.is_finite() && hz > 0.0 && hz <= f64::from(u32::MAX) / 1000.0 => {
                    DISPLAYCONFIG_RATIONAL {
                        Numerator: (hz * 1000.0).round() as u32,
                        Denominator: 1000,
                    }
                }
                _ => return ApplyStatus::InvalidRequest,
            },
            None => transaction
                .verified_refreshes
                .get(&config.device_id)
                .copied()
                .unwrap_or_default(),
        };
        if rate.Numerator == 0 || rate.Denominator == 0 {
            return ApplyStatus::Retryable;
        }
        let mut modes = all_modes.clone();
        target.targetInfo.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
        let mut source = DISPLAYCONFIG_SOURCE_MODE {
            width: resolution.width,
            height: resolution.height,
            pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
            position: POINTL {
                x: right as i32,
                y: 0,
            },
        };
        if let Some(saved) = saved_source {
            source.position = saved.position;
        }
        if let Some(index) = get_source_index(&target, &all_modes) {
            source.position = unsafe { all_modes[index].Anonymous.sourceMode.position };
        }
        // Windows can promote a peer to (0,0) after losing a virtual primary; keep that peer
        let (width, height) = (i64::from(source.width), i64::from(source.height));
        let overlaps_peer = |origin: POINTL| {
            paths.iter().any(|path| {
                let Some(index) = get_source_index(path, &all_modes) else {
                    return true;
                };
                let peer = unsafe { all_modes[index].Anonymous.sourceMode };
                i64::from(origin.x) < i64::from(peer.position.x) + i64::from(peer.width)
                    && i64::from(origin.x) + width > i64::from(peer.position.x)
                    && i64::from(origin.y) < i64::from(peer.position.y) + i64::from(peer.height)
                    && i64::from(origin.y) + height > i64::from(peer.position.y)
            })
        };
        if overlaps_peer(source.position) {
            source.position = POINTL {
                x: right as i32,
                y: 0,
            };
        }
        set_active(&mut target, true);
        target.targetInfo.refreshRate = rate;
        let virtual_modes = target.flags
            & windows::Win32::Graphics::Gdi::DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE
            != 0;
        let source_index = modes.len() as u32;
        let mut source_mode = DISPLAYCONFIG_MODE_INFO {
            infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
            id: target.sourceInfo.id,
            adapterId: target.sourceInfo.adapterId,
            ..Default::default()
        };
        source_mode.Anonymous.sourceMode = source;
        modes.push(source_mode);
        if virtual_modes {
            set_source_index(&mut target, Some(source_index));
            set_clone_group_id(&mut target, None);
            set_target_index(&mut target, None);
            set_desktop_index(&mut target, None);
        } else {
            target.sourceInfo.Anonymous.modeInfoIdx = source_index;
            target.targetInfo.Anonymous.modeInfoIdx =
                windows::Win32::Graphics::Gdi::DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        }
        paths.push(target);
        let millihz = (u64::from(rate.Numerator) * 1000 + u64::from(rate.Denominator / 2))
            / u64::from(rate.Denominator);
        if resolution.width == 0
            || resolution.height == 0
            || resolution.width > i32::MAX as u32
            || resolution.height > i32::MAX as u32
            || millihz == 0
            || millihz > u64::from(u32::MAX)
        {
            return ApplyStatus::InvalidRequest;
        }
        let pixels = u64::from(resolution.width) * u64::from(resolution.height);
        let mut signal = DISPLAYCONFIG_VIDEO_SIGNAL_INFO {
            pixelRate: pixels.checked_mul(millihz).map_or(u64::MAX, |v| v / 1000),
            hSyncFreq: DISPLAYCONFIG_RATIONAL {
                Numerator: (millihz * u64::from(resolution.height)).min(u64::from(u32::MAX)) as u32,
                Denominator: 1000,
            },
            vSyncFreq: DISPLAYCONFIG_RATIONAL {
                Numerator: millihz as u32,
                Denominator: 1000,
            },
            activeSize: DISPLAYCONFIG_2DREGION {
                cx: resolution.width,
                cy: resolution.height,
            },
            totalSize: DISPLAYCONFIG_2DREGION {
                cx: resolution.width,
                cy: resolution.height,
            },
            scanLineOrdering: DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE,
            ..Default::default()
        };
        // videoStandard 255 and vSyncFreqDivider 1
        signal.Anonymous.videoStandard = 255 | (1 << 16);
        let mut applied: Option<(Paths, Modes)> = None;
        let mut apply_activation = |supply_target_mode: bool| {
            let mut attempt_paths = paths.clone();
            let mut attempt_modes = modes.clone();
            if supply_target_mode {
                let index = attempt_modes.len() as u32;
                let mut mode = DISPLAYCONFIG_MODE_INFO {
                    infoType: DISPLAYCONFIG_MODE_INFO_TYPE_TARGET,
                    id: target.targetInfo.id,
                    adapterId: target.targetInfo.adapterId,
                    ..Default::default()
                };
                mode.Anonymous.targetMode.targetVideoSignalInfo = signal;
                attempt_modes.push(mode);
                let last = attempt_paths.last_mut().unwrap();
                if virtual_modes {
                    set_target_index(last, Some(index));
                } else {
                    last.targetInfo.Anonymous.modeInfoIdx = index;
                }
            }
            // Windows must not retime the supplied peers; failing here leaves it to recovery
            let flags = SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_VIRTUAL_MODE_AWARE;
            if set_display_config(&attempt_paths, &attempt_modes, flags | SDC_VALIDATE) != 0
                || cancelled()
                || set_display_config(&attempt_paths, &attempt_modes, flags | SDC_APPLY) != 0
                || cancelled()
            {
                return false;
            }
            applied = Some((attempt_paths, attempt_modes));
            true
        };
        if !apply_activation(false) && (cancelled() || !apply_activation(true)) {
            return ApplyStatus::Retryable;
        }
        let (applied_paths, applied_modes) = applied.unwrap();
        if let Some(desired) = desired_hdr {
            let ids = BTreeSet::from([config.device_id.clone()]);
            let current = get_current_hdr_states(&ids)
                .get(&config.device_id)
                .copied()
                .flatten();
            if current != Some(desired) {
                if cancelled()
                    || !set_hdr_states(&BTreeMap::from([(config.device_id.clone(), Some(desired))]))
                {
                    return ApplyStatus::Retryable;
                }
                let current = get_current_hdr_states(&ids)
                    .get(&config.device_id)
                    .copied()
                    .flatten();
                if current != Some(desired) || cancelled() {
                    return ApplyStatus::VerificationFailed;
                }
            }
        }
        let Some((verified_paths, verified_modes)) = query_display_config(false) else {
            return ApplyStatus::Retryable;
        };
        if cancelled() {
            return ApplyStatus::Retryable;
        }
        for expected in &applied_paths {
            let Some(found) = verified_paths.iter().find(|path| {
                same_luid(path.targetInfo.adapterId, expected.targetInfo.adapterId)
                    && path.targetInfo.id == expected.targetInfo.id
                    && is_active(path)
            }) else {
                return ApplyStatus::VerificationFailed;
            };
            let (Some(before), Some(after)) = (
                get_source_index(expected, &applied_modes),
                get_source_index(found, &verified_modes),
            ) else {
                return ApplyStatus::VerificationFailed;
            };
            let before = unsafe { applied_modes[before].Anonymous.sourceMode };
            let after = unsafe { verified_modes[after].Anonymous.sourceMode };
            let rate = |path: &DISPLAYCONFIG_PATH_INFO| {
                Rational::new(
                    path.targetInfo.refreshRate.Numerator,
                    path.targetInfo.refreshRate.Denominator,
                )
            };
            if before.width != after.width
                || before.height != after.height
                || before.position.x != after.position.x
                || before.position.y != after.position.y
                || expected.targetInfo.rotation != found.targetInfo.rotation
                || !fuzzy_compare_refresh_rates(rate(expected), rate(found))
            {
                return ApplyStatus::VerificationFailed;
            }
        }
        ApplyStatus::Ok
    }

    /// Turns HDR off and back on, restoring it on every exit path
    pub fn blank_hdr_states(&self, delay: Duration, cancelled: &dyn Fn() -> bool) -> bool {
        let Some(_scope) = enter_mutation() else {
            return false;
        };
        if cancelled() {
            return false;
        }
        let _transaction = self.transaction.lock().unwrap();
        let ids = flatten_topology(&get_current_topology());
        let enabled: Vec<String> = get_current_hdr_states(&ids)
            .into_iter()
            .filter(|(_, state)| *state == Some(HdrState::Enabled))
            .map(|(id, _)| id)
            .collect();
        if enabled.is_empty() {
            return true;
        }
        if cancelled() {
            return false;
        }
        let with = |state| {
            enabled
                .iter()
                .map(|id| (id.clone(), Some(state)))
                .collect::<BTreeMap<_, _>>()
        };
        // Even a failed disable can change some outputs
        if !set_hdr_states(&with(HdrState::Disabled)) {
            set_hdr_states(&with(HdrState::Enabled));
            return false;
        }
        let end = Instant::now() + delay;
        while !cancelled() && Instant::now() < end {
            sleep(Duration::from_millis(25));
        }
        set_hdr_states(&with(HdrState::Enabled)) && !cancelled()
    }

    pub fn apply_topology(&self, topology: &[Vec<String>]) -> ApplyStatus {
        let Some(_scope) = enter_mutation() else {
            return ApplyStatus::HelperUnavailable;
        };
        let _skip = skip_recovery();
        if set_topology(topology) {
            ApplyStatus::Ok
        } else {
            ApplyStatus::VerificationFailed
        }
    }

    pub fn enumerate(&self, full: bool) -> Vec<EnumeratedDevice> {
        let _skip = skip_recovery();
        enum_available_devices(full)
    }

    /// None unless every available path mapped to an enumerated device
    pub fn try_enumerate(&self) -> Option<Vec<EnumeratedDevice>> {
        // The caller owns the retry cadence
        let _skip = skip_recovery();
        try_enum_available_devices(false)
    }

    pub fn capture_topology(&self) -> Vec<Vec<String>> {
        let _skip = skip_recovery();
        get_current_topology()
    }

    /// OS validation can be denied while Windows removes a virtual display, so it only warns
    pub fn validate_topology(&self, topology: &[Vec<String>]) -> bool {
        if !is_topology_valid(topology) {
            return false;
        }
        if self.validate_topology_with_os(topology) != ApplyStatus::Ok {
            warn!(
                "Display helper v2: OS topology probe failed; preserving structurally valid restore snapshot for retry."
            );
        }
        true
    }

    pub fn capture_snapshot(&self) -> Snapshot {
        let mut snapshot = Snapshot {
            topology: get_current_topology(),
            ..Default::default()
        };
        let mut ids = flatten_topology(&snapshot.topology);
        if ids.is_empty() {
            ids = enum_available_devices(false)
                .iter()
                .map(get_enumerated_id)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .collect();
        }
        snapshot.modes = get_current_display_modes(&ids);
        snapshot.hdr_states = get_current_hdr_states(&ids);
        snapshot.primary_device = ids
            .iter()
            .find(|id| is_device_primary(id))
            .cloned()
            .unwrap_or_default();
        for device in enum_available_devices(false) {
            let id = get_enumerated_id(&device);
            if let Some(info) = &device.info
                && !id.is_empty()
                && ids.contains(id)
            {
                snapshot.origins.insert(id.to_owned(), info.origin_point);
            }
        }
        snapshot
    }

    /// Exact modes before primary and origins, then HDR after any rotations: moving the primary
    /// first can make Windows reject a saved mode on a waking or duplicate display
    pub fn apply_snapshot_settings(&self, snapshot: &Snapshot) -> bool {
        let Some(_scope) = enter_mutation() else {
            return false;
        };
        let _skip = skip_recovery();
        let ok = (snapshot.modes.is_empty() || set_display_modes_exact_temporary(&snapshot.modes))
            && (snapshot.primary_device.is_empty() || set_as_primary(&snapshot.primary_device))
            && snapshot
                .origins
                .iter()
                .all(|(id, origin)| set_display_origin(id, *origin));
        if !ok {
            warn!(
                "apply_snapshot_settings: failed to restore settings; skipping remaining layout saves"
            );
        }
        ok
    }

    /// Mode sets don't preserve color state, so only known states are set and then checked
    pub fn apply_snapshot_hdr_states(&self, snapshot: &Snapshot) -> bool {
        let Some(_scope) = enter_mutation() else {
            return false;
        };
        let _skip = skip_recovery();
        let states: BTreeMap<String, Option<HdrState>> = snapshot
            .hdr_states
            .iter()
            .filter(|(_, state)| state.is_some())
            .map(|(id, s)| (id.clone(), *s))
            .collect();
        if states.is_empty() {
            return true;
        }
        if !set_hdr_states(&states) {
            return false;
        }
        let current = get_current_hdr_states(&states.keys().cloned().collect());
        states
            .iter()
            .all(|(id, state)| current.get(id) == Some(state))
    }

    /// Unknown HDR or an omitted primary aren't requests to clear what's observed
    pub fn snapshot_matches_current(&self, snapshot: &Snapshot) -> bool {
        recovery_snapshot_matches(&self.capture_snapshot(), snapshot)
    }

    pub fn configuration_matches(
        &self,
        config: &SingleDisplayConfiguration,
        target: Option<&ResolvedTarget>,
    ) -> bool {
        let explicit;
        let target = match target {
            Some(target) => target,
            None if config.device_id.is_empty() => return false,
            None => {
                explicit = ResolvedTarget {
                    kind: TargetKind::ExplicitDevice,
                    representative_device_id: config.device_id.clone(),
                    duplicate_device_ids: BTreeSet::from([config.device_id.clone()]),
                };
                &explicit
            }
        };
        let mut mode_ids = target.duplicate_device_ids.clone();
        if mode_ids.is_empty() && !target.representative_device_id.is_empty() {
            mode_ids.insert(target.representative_device_id.clone());
        }
        if mode_ids.is_empty() && !config.device_id.is_empty() {
            mode_ids.insert(config.device_id.clone());
        }
        if mode_ids.is_empty() {
            return false;
        }
        let refresh_hdr_ids = if target.kind == TargetKind::DefaultPrimaryGroup {
            mode_ids.clone()
        } else if !target.representative_device_id.is_empty() {
            BTreeSet::from([target.representative_device_id.clone()])
        } else if !config.device_id.is_empty() {
            BTreeSet::from([config.device_id.clone()])
        } else {
            BTreeSet::new()
        };
        let _skip = skip_recovery();
        if config.resolution.is_some() || config.refresh_rate.is_some() {
            let modes = get_current_display_modes(&mode_ids);
            for id in &mode_ids {
                let Some(mode) = modes.get(id) else {
                    return false;
                };
                if config.resolution.is_some_and(|r| r != mode.resolution) {
                    return false;
                }
                if let Some(rate) = config.refresh_rate
                    && refresh_hdr_ids.contains(id)
                    && !refresh_rates_match(rate, mode.refresh_rate)
                {
                    return false;
                }
            }
        }
        if let Some(desired) = config.hdr_state {
            let states = get_current_hdr_states(&refresh_hdr_ids);
            for id in &refresh_hdr_ids {
                match states.get(id).copied().flatten() {
                    None if desired == HdrState::Disabled => {}
                    Some(state) if state == desired => {}
                    _ => return false,
                }
            }
        }
        true
    }

    pub fn set_display_origin(&self, device_id: &str, origin: Point) -> bool {
        let Some(_scope) = enter_mutation() else {
            return false;
        };
        let _skip = skip_recovery();
        // Skips the database write and display notification of a no-op
        let unchanged = enum_available_devices(false).iter().any(|device| {
            device.device_id.eq_ignore_ascii_case(device_id)
                && device
                    .info
                    .as_ref()
                    .is_some_and(|info| info.origin_point == origin)
        });
        unchanged || display::device::set_display_origin(device_id, origin)
    }

    pub fn recover_display_stack(&self) -> bool {
        let Some(_scope) = enter_mutation() else {
            return false;
        };
        recover_display_stack();
        true
    }

    /// The topology an apply would set and the devices that count as its target, without mutating
    pub fn preflight_apply(
        &self,
        config: &SingleDisplayConfiguration,
        base: Option<&Vec<Vec<String>>>,
    ) -> Result<TopologyPlan, ApplyStatus> {
        let _transaction = self.transaction.lock().unwrap();
        let _skip = skip_recovery();
        let before = base.cloned().unwrap_or_else(get_current_topology);
        if !is_topology_valid(&before) {
            return Err(if base.is_some() {
                ApplyStatus::InvalidRequest
            } else {
                ApplyStatus::Retryable
            });
        }
        let devices = enum_available_devices(false);
        let initial =
            compute_initial_state(None, &before, &devices).ok_or(ApplyStatus::Retryable)?;
        let (topology, device, additional) = compute_new_topology_and_metadata(
            config.device_prep,
            &config.device_id,
            &initial,
            false,
        );
        if !is_topology_same(&before, &topology) {
            let status = self.validate_topology_with_os(&topology);
            if status != ApplyStatus::Ok {
                return Err(status);
            }
        }
        let kind = if config.device_id.is_empty() {
            TargetKind::DefaultPrimaryGroup
        } else {
            TargetKind::ExplicitDevice
        };
        let mut acceptable_device_ids: BTreeSet<String> =
            (!device.is_empty()).then_some(device).into_iter().collect();
        if kind == TargetKind::DefaultPrimaryGroup {
            acceptable_device_ids.extend(additional);
        }
        Ok(TopologyPlan {
            topology,
            activation_target: ActivationTarget {
                kind,
                acceptable_device_ids,
            },
        })
    }

    pub fn reset_staged_apply_state(&self) -> bool {
        let Some(_scope) = enter_mutation() else {
            return false;
        };
        self.transaction.lock().unwrap().manager.reset()
    }

    pub fn set_device_refresh_rate(
        &self,
        device_id: &str,
        numerator: u32,
        denominator: u32,
    ) -> bool {
        let Some(_scope) = enter_mutation() else {
            return false;
        };
        if device_id.is_empty() {
            return false;
        }
        let _skip = skip_recovery();
        let mut modes = get_current_display_modes(&BTreeSet::from([device_id.to_owned()]));
        let Some(mode) = modes.get_mut(device_id) else {
            return false;
        };
        let current = mode.refresh_rate;
        if current.denominator != 0
            && u64::from(current.numerator) * u64::from(denominator)
                == u64::from(numerator) * u64::from(current.denominator)
        {
            return true;
        }
        mode.refresh_rate = Rational::new(numerator, denominator);
        set_display_modes(&modes)
    }

    /// The requested IDs whose rate is now set; inactive monitors are skipped instead of failing
    /// every override
    pub fn set_device_refresh_rates(&self, overrides: &[(String, (u32, u32))]) -> BTreeSet<String> {
        let Some(_scope) = enter_mutation() else {
            return BTreeSet::new();
        };
        let mut applied = BTreeSet::new();
        let requested: HashMap<String, (&String, (u32, u32))> = overrides
            .iter()
            .filter(|(id, (num, den))| !id.is_empty() && *num != 0 && *den != 0)
            .map(|(id, rate)| (normalize_device_id(id), (id, *rate)))
            .collect();
        if requested.is_empty() {
            return applied;
        }
        let _skip = skip_recovery();
        let mut active = BTreeMap::new();
        for device in enum_available_devices(false) {
            if device.device_id.is_empty() || device.info.is_none() {
                continue;
            }
            if let Some(request) = requested.get(&normalize_device_id(&device.device_id)) {
                active.insert(device.device_id.clone(), *request);
            }
        }
        if active.is_empty() {
            return applied;
        }
        let mut modes = get_current_display_modes(&active.keys().cloned().collect());
        let mut changed = BTreeSet::new();
        for (active_id, (original_id, (num, den))) in &active {
            let Some(mode) = modes.get_mut(active_id) else {
                continue;
            };
            let current = mode.refresh_rate;
            if current.denominator != 0
                && u64::from(current.numerator) * u64::from(*den)
                    == u64::from(*num) * u64::from(current.denominator)
            {
                applied.insert((*original_id).clone());
                continue;
            }
            mode.refresh_rate = Rational::new(*num, *den);
            changed.insert((*original_id).clone());
        }
        if !changed.is_empty() && set_display_modes(&modes) {
            applied.extend(changed);
        }
        applied
    }

    /// Current resolutions of the active devices among these IDs
    pub fn get_repositionable_display_resolutions(
        &self,
        device_ids: &BTreeSet<String>,
    ) -> BTreeMap<String, Resolution> {
        let mut result = BTreeMap::new();
        let mut requested: HashMap<String, Vec<&String>> = HashMap::new();
        for id in device_ids.iter().filter(|id| !id.is_empty()) {
            requested
                .entry(normalize_device_id(id))
                .or_default()
                .push(id);
        }
        if requested.is_empty() {
            return result;
        }
        let _skip = skip_recovery();
        for device in enum_available_devices(false) {
            let Some(info) = device
                .info
                .as_ref()
                .filter(|_| !device.device_id.is_empty())
            else {
                continue;
            };
            for id in requested
                .get(&normalize_device_id(&device.device_id))
                .into_iter()
                .flatten()
            {
                result.entry((*id).clone()).or_insert(info.resolution);
            }
        }
        result
    }

    fn validate_topology_with_os(&self, topology: &[Vec<String>]) -> ApplyStatus {
        if !is_topology_valid(topology) {
            return ApplyStatus::InvalidRequest;
        }
        let _skip = skip_recovery();
        let Some((all_paths, _)) = query_display_config(true) else {
            return ApplyStatus::Retryable;
        };
        let data = collect_source_data(&all_paths);
        if data.is_empty() {
            return ApplyStatus::Retryable;
        }
        let paths = make_paths_for_new_topology(topology, &data, &all_paths);
        if paths.is_empty() {
            return ApplyStatus::Retryable;
        }
        let mut result = set_display_config(
            &paths,
            &[],
            SDC_VALIDATE
                | SDC_TOPOLOGY_SUPPLIED
                | SDC_ALLOW_PATH_ORDER_CHANGES
                | SDC_VIRTUAL_MODE_AWARE,
        );
        if result == ERROR_GEN_FAILURE.0 as i32 {
            result = set_display_config(
                &paths,
                &[],
                SDC_VALIDATE | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_VIRTUAL_MODE_AWARE,
            );
        }
        if result != 0 {
            warn!("Display helper v2: topology validation failed: {result}");
            return ApplyStatus::InvalidRequest;
        }
        ApplyStatus::Ok
    }

    /// Display names of the enumerated devices, also under lowercase IDs
    fn get_display_names(&self) -> HashMap<String, Vec<u16>> {
        let mut names = HashMap::new();
        for device in enum_available_devices(false) {
            let id = get_enumerated_id(&device).to_owned();
            if id.is_empty() {
                continue;
            }
            let name = if device.display_name.is_empty() {
                get_display_name_of(&id)
            } else {
                device.display_name
            };
            if name.is_empty() {
                continue;
            }
            let wide = to_wide(&name);
            names
                .entry(id.to_ascii_lowercase())
                .or_insert_with(|| wide.clone());
            names.entry(id).or_insert(wide);
        }
        names
    }

    pub fn capture_layout_rotations(&self, device_ids: &BTreeSet<String>) -> LayoutRotations {
        let mut rotations = LayoutRotations::new();
        for device in enum_available_devices(false) {
            let id = get_enumerated_id(&device).to_owned();
            if id.is_empty() || (!device_ids.is_empty() && !device_ids.contains(&id)) {
                continue;
            }
            let name = if device.display_name.is_empty() {
                get_display_name_of(&id)
            } else {
                device.display_name
            };
            if name.is_empty() {
                continue;
            }
            if let Some(rotation) = read_rotation_degrees(&to_wide(&name)) {
                rotations.entry(id).or_insert(rotation);
            }
        }
        rotations
    }

    /// Several changes are written with CDS_NORESET and committed together, so Windows never
    /// validates the intermediate layouts
    pub fn apply_layout_rotations(&self, rotations: &LayoutRotations) -> bool {
        let Some(_scope) = enter_mutation() else {
            return false;
        };
        if rotations.is_empty() {
            return true;
        }
        let names = self.get_display_names();
        let mut pending = Vec::new();
        let mut all_ok = true;
        for (id, &rotation) in rotations {
            let Some(name) = names.get(id) else {
                warn!("Layout restore: device missing while applying rotation: {id}");
                all_ok = false;
                continue;
            };
            let prepared = normalize_rotation_degrees(rotation).zip(read_full_devmode(name));
            let Some((degrees, mut buffer)) = prepared else {
                warn!("Layout restore: failed to prepare rotation for {id} ({rotation} degrees)");
                all_ok = false;
                continue;
            };
            let target = (degrees / 90) as u32;
            let current = get_orientation(&buffer);
            if current == target {
                continue;
            }
            let mode = unsafe { &mut *buffer.as_mut_ptr().cast::<DEVMODEW>() };
            mode.dmFields = DM_DISPLAYORIENTATION | DM_POSITION;
            mode.Anonymous1.Anonymous2.dmDisplayOrientation = DEVMODE_DISPLAY_ORIENTATION(target);
            if (current + target) % 2 == 1 {
                std::mem::swap(&mut mode.dmPelsWidth, &mut mode.dmPelsHeight);
                mode.dmFields |= DM_PELSWIDTH | DM_PELSHEIGHT;
            }
            pending.push((name.clone(), buffer));
        }
        let lossy = |name: &[u16]| String::from_utf16_lossy(&name[..name.len().saturating_sub(1)]);
        if let [(name, buffer)] = pending.as_slice() {
            let mut result = change_display_settings(Some(name), Some(buffer), CDS_UPDATEREGISTRY);
            if result != DISP_CHANGE_SUCCESSFUL.0 {
                result = change_display_settings(Some(name), Some(buffer), CDS_TYPE(0));
            }
            if result != DISP_CHANGE_SUCCESSFUL.0 {
                warn!(
                    "Layout restore: ChangeDisplaySettingsEx failed for display {} (error={result})",
                    lossy(name)
                );
                all_ok = false;
            }
            return all_ok;
        }
        if pending.is_empty() {
            return all_ok;
        }
        for (name, buffer) in &pending {
            let result =
                change_display_settings(Some(name), Some(buffer), CDS_UPDATEREGISTRY | CDS_NORESET);
            if result != DISP_CHANGE_SUCCESSFUL.0 {
                warn!(
                    "Layout restore: CDS_NORESET batch failed for display {} (error={result})",
                    lossy(name)
                );
                all_ok = false;
            }
        }
        let result = change_display_settings(None, None, CDS_TYPE(0));
        if result != DISP_CHANGE_SUCCESSFUL.0 {
            warn!("Layout restore: atomic commit of batched rotations failed (error={result})");
            all_ok = false;
        }
        all_ok
    }

    /// Windows dedupes a same-value mode set, which leaves a stale driver pointer transform;
    /// CDS_RESET forces it through
    pub fn reassert_layout_rotations(&self, rotations: &LayoutRotations) -> bool {
        let Some(_scope) = enter_mutation() else {
            return false;
        };
        if rotations.is_empty() {
            return true;
        }
        let names = self.get_display_names();
        let mut reasserted = BTreeSet::new();
        let mut all_ok = true;
        for (id, &rotation) in rotations {
            let Some(name) = names.get(id).filter(|_| rotation != 0) else {
                continue;
            };
            // Legacy snapshots may carry case-alias duplicate keys
            if !reasserted.insert(name.clone()) {
                continue;
            }
            let Some(buffer) = read_full_devmode(name) else {
                all_ok = false;
                continue;
            };
            if get_orientation(&buffer) == 0 {
                continue;
            }
            let display = String::from_utf16_lossy(&name[..name.len() - 1]);
            let result =
                change_display_settings(Some(name), Some(&buffer), CDS_UPDATEREGISTRY | CDS_RESET);
            if result != DISP_CHANGE_SUCCESSFUL.0 {
                warn!(
                    "Rotation reassert: ChangeDisplaySettingsEx failed for display {display} (error={result})"
                );
                all_ok = false;
            } else {
                info!(
                    "Rotation reassert: forced same-value rotation refresh for display {display} ({rotation} degrees)"
                );
            }
        }
        all_ok
    }

    pub fn current_layout_matches(&self, expected: &LayoutRotations) -> bool {
        if expected.is_empty() {
            return true;
        }
        let names = self.get_display_names();
        expected.iter().all(|(id, &rotation)| {
            names.get(id).and_then(|name| read_rotation_degrees(name)) == Some(rotation)
        })
    }
}
