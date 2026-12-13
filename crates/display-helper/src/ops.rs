//! The worker-side display operations: apply, its verification, and snapshot recovery

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use display::types::{DevicePreparation, Point, Snapshot, is_topology_same};
use log::{error, info, warn};

use crate::codec::{
    GoldenHealth, ParsedSnapshot, Storage, Tier, equal_snapshot, filter_loaded_snapshot,
    get_signature, get_snapshot_devices, is_active_display_device, is_virtual_display_device,
    normalize_device_id, recovery_snapshot_matches,
};
use crate::displays::Displays;
use crate::model::{
    ActivationTarget, ApplyOutcome, ApplyRequest, ApplyStatus, RecoveryOutcome, ResolvedTarget,
    TargetKind, Token,
};

/// Restore engine state shared by command handlers and the recovery operation
#[derive(Default)]
pub struct RestoreState {
    pub always_restore_from_golden: AtomicBool,
    pub prefer_golden_if_current_missing: AtomicBool,
    pub restore_on_disconnect: AtomicBool,
    /// Boot recovery must not replay a stale baseline that disables the primary of an already
    /// restored physical desktop
    pub preserve_active_physical_primary: AtomicBool,
    /// Later stream-start probes must not cancel or overwrite an unconfirmed restore
    pub restore_attempted_unconfirmed: AtomicBool,
    pub golden_pending_session_fallbacks: AtomicUsize,
    /// A recent session-first restore suppresses passive golden fallback
    pub last_session_restore_success: Mutex<Option<Instant>>,
    pub exclusions: Mutex<Vec<String>>,
}

impl RestoreState {
    pub fn new() -> Self {
        Self {
            prefer_golden_if_current_missing: AtomicBool::new(true),
            restore_on_disconnect: AtomicBool::new(true),
            ..Default::default()
        }
    }

    pub fn get_exclusions(&self) -> Vec<String> {
        self.exclusions.lock().unwrap().clone()
    }

    pub fn reset_request_progress(&self) {
        self.restore_attempted_unconfirmed
            .store(false, Ordering::Release);
        self.golden_pending_session_fallbacks
            .store(0, Ordering::Release);
    }
}

fn is_exclusive_request(request: &ApplyRequest) -> bool {
    request
        .virtual_layout
        .as_deref()
        .is_some_and(|layout| layout.eq_ignore_ascii_case("exclusive"))
}

fn is_exclusive_singleton(topology: &[Vec<String>], device_id: &str) -> bool {
    matches!(topology, [group] if matches!(group.as_slice(), [id] if id.eq_ignore_ascii_case(device_id)))
}

fn restore_exclusive_topology(displays: &Displays, topology: &[Vec<String>]) -> bool {
    if topology.is_empty() || displays.apply_topology(topology) != ApplyStatus::Ok {
        return false;
    }
    let restored = displays.capture_topology();
    !restored.is_empty() && is_topology_same(topology, &restored)
}

fn resolve_configuration_target(
    target: &ActivationTarget,
    topology: &[Vec<String>],
) -> Option<ResolvedTarget> {
    if target.kind == TargetKind::None || target.acceptable_device_ids.is_empty() {
        return None;
    }
    topology.iter().find_map(|group| {
        let matching = group.iter().find(|id| {
            target
                .acceptable_device_ids
                .iter()
                .any(|candidate| id.eq_ignore_ascii_case(candidate))
        })?;
        Some(ResolvedTarget {
            kind: target.kind,
            representative_device_id: matching.clone(),
            duplicate_device_ids: group.iter().filter(|id| !id.is_empty()).cloned().collect(),
        })
    })
}

fn explicit_target(device_id: &str) -> Option<ResolvedTarget> {
    (!device_id.is_empty()).then(|| ResolvedTarget {
        kind: TargetKind::ExplicitDevice,
        representative_device_id: device_id.to_owned(),
        duplicate_device_ids: BTreeSet::from([device_id.to_owned()]),
    })
}

/// Sleeps in slices, false once cancelled
fn wait_with_cancel(duration: Duration, step: Duration, token: &Token) -> bool {
    let end = Instant::now() + duration;
    loop {
        if token.is_cancelled() {
            return false;
        }
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        sleep(remaining.min(step));
    }
}

/// Windows can return from SetDisplayConfig before new paths are usable, so a restore waits until
/// the saved topology is active and every path is enumerable
fn run_topology_transition(
    displays: &Displays,
    topology: &[Vec<String>],
    token: &Token,
) -> ApplyStatus {
    const ATTEMPTS: u32 = 2;
    const POLL: Duration = Duration::from_millis(100);
    if token.is_cancelled() {
        return ApplyStatus::Fatal;
    }
    if !display::types::is_topology_valid(topology) {
        error!("Display helper v2: refusing structurally invalid topology transition.");
        return ApplyStatus::InvalidRequest;
    }
    let is_ready = || {
        let current = displays.capture_topology();
        if !display::types::is_topology_valid(&current) || !is_topology_same(topology, &current) {
            return false;
        }
        let ids: Vec<&String> = current.iter().flatten().collect();
        if ids.is_empty() {
            return false;
        }
        let devices = displays.enumerate(false);
        ids.iter().all(|id| {
            !id.is_empty()
                && devices.iter().any(|d| {
                    !d.device_id.is_empty()
                        && d.device_id.eq_ignore_ascii_case(id)
                        && d.info.is_some()
                })
        })
    };
    for attempt in 1..=ATTEMPTS {
        if token.is_cancelled() {
            return ApplyStatus::Fatal;
        }
        info!("Display helper v2: topology activation stage attempt #{attempt}.");
        let status = displays.apply_topology(topology);
        if matches!(
            status,
            ApplyStatus::Fatal | ApplyStatus::HelperUnavailable | ApplyStatus::InvalidRequest
        ) {
            return status;
        }
        // A reported failure can still have landed, so readiness decides
        let deadline = Instant::now() + Duration::from_secs(5);
        while !token.is_cancelled() {
            if is_ready() {
                info!(
                    "Display helper v2: restored topology is active and all devices are enumerable."
                );
                return ApplyStatus::Ok;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || !wait_with_cancel(remaining.min(POLL), POLL, token) {
                break;
            }
        }
        if token.is_cancelled() {
            return ApplyStatus::Fatal;
        }
        warn!("Display helper v2: topology did not become ready on attempt #{attempt}.");
        if attempt < ATTEMPTS {
            if !displays.recover_display_stack() {
                warn!(
                    "Display helper v2: display-stack recovery failed during topology transition."
                );
            }
            if !wait_with_cancel(Duration::from_millis(500), POLL, token) {
                return ApplyStatus::Fatal;
            }
        }
    }
    ApplyStatus::Retryable
}

/// Everything the display operations share between the state machine and the worker
pub struct Core {
    pub displays: Displays,
    pub storage: Storage,
    pub golden_health: GoldenHealth,
    pub state: RestoreState,
    /// Arms durable recovery (the logon restore task) before the first mutation
    pub arm_durable_recovery: Box<dyn Fn() -> bool + Send + Sync>,
}

impl Core {
    pub fn run_apply(
        &self,
        request: &ApplyRequest,
        token: &Token,
        already_armed: bool,
        already_attempted: bool,
    ) -> ApplyOutcome {
        let displays = &self.displays;
        let expired =
            || token.is_cancelled() || request.deadline.is_some_and(|d| Instant::now() >= d);
        let mut outcome = ApplyOutcome {
            virtual_display_requested: request.virtual_layout.is_some(),
            exclusive_pre_apply_topology: request.exclusive_pre_apply_topology.clone(),
            exclusive_rollback_only: request.exclusive_topology_rollback_only,
            durable_recovery_armed: already_armed,
            durable_recovery_attempted: already_armed || already_attempted,
            ..Default::default()
        };
        let exclusive = is_exclusive_request(request);
        if request.exclusive_topology_rollback_only {
            let valid = exclusive
                && request
                    .configuration
                    .as_ref()
                    .is_some_and(|c| !c.device_id.is_empty())
                && request
                    .exclusive_pre_apply_topology
                    .as_ref()
                    .is_some_and(|t| !t.is_empty());
            if !valid {
                outcome.status = ApplyStatus::InvalidRequest;
                return outcome;
            }
            outcome.display_may_have_changed = true;
            outcome.status = if restore_exclusive_topology(
                displays,
                request.exclusive_pre_apply_topology.as_ref().unwrap(),
            ) {
                ApplyStatus::Ok
            } else {
                ApplyStatus::Fatal
            };
            return outcome;
        }
        if expired() {
            return outcome;
        }
        let Some(config) = &request.configuration else {
            outcome.status = ApplyStatus::InvalidRequest;
            return outcome;
        };
        let mut exclusive_contract = None;
        if exclusive {
            if config.device_id.is_empty()
                || request
                    .topology
                    .as_ref()
                    .is_some_and(|t| !t.is_empty() && !is_exclusive_singleton(t, &config.device_id))
            {
                outcome.status = ApplyStatus::InvalidRequest;
                return outcome;
            }
            exclusive_contract = Some(vec![vec![config.device_id.clone()]]);
        }
        if request.reactivation_only {
            // The verified transaction already owns recovery; only the dropped target returns
            outcome.display_may_have_changed = true;
            outcome.status = displays.reactivate_virtual_target(config, &expired);
            if expired() {
                outcome.status = ApplyStatus::Fatal;
            }
            return outcome;
        }
        if request.settings_only_repair {
            // Topology, recovery and target scope are already established; only settings repeat
            outcome.resolved_target = request
                .repair_target
                .clone()
                .or_else(|| explicit_target(&config.device_id));
            outcome.display_may_have_changed = true;
            outcome.durable_recovery_attempted = true;
            outcome.staged_state_prepared = true;
            let rollback = request
                .exclusive_pre_apply_topology
                .as_ref()
                .filter(|t| !t.is_empty());
            if exclusive && rollback.is_none() {
                return outcome;
            }
            outcome.status = displays.apply(config);
            if expired() {
                outcome.status = ApplyStatus::Fatal;
            }
            if exclusive
                && outcome.status != ApplyStatus::Ok
                && !restore_exclusive_topology(displays, rollback.unwrap())
            {
                error!(
                    "Display helper v2: failed to restore pre-APPLY Exclusive topology after settings-only apply failure."
                );
                outcome.status = ApplyStatus::Fatal;
            }
            return outcome;
        }
        // Recovering the display stack here would destabilize DWM right before capture; only
        // REVERT does that
        let base = if exclusive {
            exclusive_contract.as_ref()
        } else {
            request.topology.as_ref()
        };
        let plan = match displays.preflight_apply(config, base) {
            Ok(plan) => plan,
            Err(status) => {
                error!("Display helper v2: configuration failed the non-mutating APPLY preflight.");
                outcome.status = status;
                return outcome;
            }
        };
        if !plan.topology.is_empty() {
            outcome.resolved_target =
                resolve_configuration_target(&plan.activation_target, &plan.topology);
        }
        if outcome.resolved_target.is_none() {
            outcome.resolved_target = explicit_target(&config.device_id);
        }
        if expired() {
            outcome.status = ApplyStatus::Fatal;
            return outcome;
        }
        if exclusive {
            if outcome.exclusive_pre_apply_topology.is_none() {
                outcome.exclusive_pre_apply_topology = Some(displays.capture_topology());
            }
            if outcome
                .exclusive_pre_apply_topology
                .as_ref()
                .is_none_or(Vec::is_empty)
            {
                error!(
                    "Display helper v2: refusing Exclusive APPLY without a readable pre-APPLY topology for rollback."
                );
                outcome.exclusive_pre_apply_topology = None;
                outcome.status = ApplyStatus::Fatal;
                return outcome;
            }
        }
        if request.refresh_settings_baseline
            && request.topology.is_some()
            && config.device_prep != DevicePreparation::EnsureOnlyDisplay
            && !displays.reset_staged_apply_state()
        {
            // A staged live topology can't override the transaction's cached initial topology
            error!("Display helper v2: could not refresh the enlarged physical settings baseline.");
            outcome.status = ApplyStatus::Fatal;
            return outcome;
        }
        if !outcome.durable_recovery_armed && !outcome.durable_recovery_attempted {
            outcome.durable_recovery_attempted = true;
            outcome.durable_recovery_armed = (self.arm_durable_recovery)();
        }
        if !outcome.durable_recovery_armed {
            warn!("Display helper v2: could not arm durable recovery at APPLY mutation boundary.");
        }
        if expired() {
            outcome.status = ApplyStatus::Fatal;
            return outcome;
        }
        // Exclusive applies its singleton inside the settings transaction, keeping the true
        // pre-apply topology for rollback
        if !exclusive
            && let Some(topology) = request
                .topology
                .as_ref()
                .filter(|t| display::types::is_topology_valid(t))
        {
            outcome.display_may_have_changed = true;
            let _ = displays.apply_topology(topology);
        }
        if expired() {
            outcome.status = ApplyStatus::Fatal;
            return outcome;
        }
        outcome.display_may_have_changed = true;
        outcome.staged_state_prepared = true;
        outcome.status = displays.apply(config);
        let rollback = || {
            outcome
                .exclusive_pre_apply_topology
                .as_ref()
                .is_some_and(|t| restore_exclusive_topology(displays, t))
        };
        if expired() {
            if exclusive && !rollback() {
                error!(
                    "Display helper v2: failed to restore pre-APPLY Exclusive topology after cancellation."
                );
            }
            outcome.status = ApplyStatus::Fatal;
            return outcome;
        }
        if outcome.status == ApplyStatus::Ok {
            self.apply_monitor_positions(request, token);
            self.apply_refresh_rate_overrides(request, token);
        }
        if expired() {
            outcome.status = ApplyStatus::Fatal;
        }
        if outcome.status == ApplyStatus::Ok
            && request.hdr_blank
            && (expired() || !displays.blank_hdr_states(Duration::from_secs(1), &expired))
        {
            outcome.status = if expired() {
                ApplyStatus::Fatal
            } else {
                ApplyStatus::HdrStateFailed
            };
        }
        if request.deadline.is_some_and(|d| Instant::now() >= d) {
            outcome.status = ApplyStatus::Fatal;
        }
        if exclusive && outcome.status != ApplyStatus::Ok && !rollback() {
            error!(
                "Display helper v2: failed to restore pre-APPLY Exclusive topology after apply failure."
            );
            outcome.status = ApplyStatus::Fatal;
        }
        outcome
    }

    /// Best effort, one attempt: the whole monitor rect must fit the GDI virtual screen
    fn apply_monitor_positions(&self, request: &ApplyRequest, token: &Token) {
        if request.monitor_positions.is_empty() {
            return;
        }
        let ids: BTreeSet<String> = request
            .monitor_positions
            .iter()
            .map(|(id, _)| id.clone())
            .filter(|id| !id.is_empty())
            .collect();
        let resolutions = self.displays.get_repositionable_display_resolutions(&ids);
        let mut pending = Vec::new();
        for (id, origin) in &request.monitor_positions {
            if token.is_cancelled() {
                return;
            }
            if id.is_empty() {
                continue;
            }
            let Some(resolution) = resolutions.get(id) else {
                pending.push(id.as_str());
                continue;
            };
            let max = |size: u32| (32767 - size as i32 + 1).max(-32768);
            let clamped = Point {
                x: origin.x.clamp(-32768, max(resolution.width)),
                y: origin.y.clamp(-32768, max(resolution.height)),
            };
            if clamped != *origin {
                warn!(
                    "Display helper: clamped monitor position override for device_id={id} from ({},{}) to ({},{})",
                    origin.x, origin.y, clamped.x, clamped.y
                );
            }
            if !self.displays.set_display_origin(id, clamped) {
                pending.push(id);
            }
        }
        if !pending.is_empty() {
            warn!(
                "Display helper: monitor position overrides not fully applied after 1 attempt(s); pending device_id(s)={}",
                pending.join(", ")
            );
        }
        info!(
            "Display helper: monitor position overrides applied result={}",
            pending.is_empty()
        );
    }

    /// Creating a virtual display can reset other monitors' refresh rates
    fn apply_refresh_rate_overrides(&self, request: &ApplyRequest, token: &Token) {
        if request.refresh_rate_overrides.is_empty() {
            return;
        }
        let virtual_id = request.configuration.as_ref().map(|c| c.device_id.as_str());
        let overrides: Vec<(String, (u32, u32))> = request
            .refresh_rate_overrides
            .iter()
            .filter(|(id, (num, den))| {
                !id.is_empty() && *num != 0 && *den != 0 && Some(id.as_str()) != virtual_id
            })
            .cloned()
            .collect();
        if token.is_cancelled() {
            return;
        }
        let applied = self.displays.set_device_refresh_rates(&overrides);
        for (id, (num, den)) in &overrides {
            if applied.contains(id) {
                info!("Display helper: restored refresh rate for device={id} to {num}/{den}");
            } else {
                warn!("Display helper: failed to restore refresh rate for device={id}");
            }
        }
        let all = overrides.iter().all(|(id, _)| applied.contains(id));
        info!("Display helper: refresh rate overrides applied result={all}");
    }

    pub fn set_refresh_rate(&self, device_id: &str, numerator: u32, denominator: u32) -> bool {
        let success = self
            .displays
            .set_device_refresh_rate(device_id, numerator, denominator);
        if success {
            info!(
                "Display helper: refresh-only request device={device_id} rate={numerator}/{denominator} result=true"
            );
        } else {
            warn!(
                "Display helper: refresh-only request device={device_id} rate={numerator}/{denominator} result=false"
            );
        }
        success
    }

    /// Matches now and again 250 ms later; ordinary topology is only a staging base, Exclusive's
    /// singleton is an exact contract
    pub fn run_verification(
        &self,
        request: &ApplyRequest,
        expected: Option<&Vec<Vec<String>>>,
        target: Option<&ResolvedTarget>,
        token: &Token,
    ) -> bool {
        let expired =
            || token.is_cancelled() || request.deadline.is_some_and(|d| Instant::now() >= d);
        if expired() {
            return false;
        }
        let mut exclusive_contract = None;
        if is_exclusive_request(request) {
            let Some(id) = request
                .configuration
                .as_ref()
                .map(|c| c.device_id.clone())
                .filter(|id| !id.is_empty())
            else {
                return false;
            };
            if request
                .topology
                .as_ref()
                .is_some_and(|t| !t.is_empty() && !is_exclusive_singleton(t, &id))
                || expected.is_some_and(|t| !is_exclusive_singleton(t, &id))
            {
                return false;
            }
            exclusive_contract = Some(vec![vec![id]]);
        }
        let contract = exclusive_contract.as_ref().or(expected);
        let matches = || {
            if let Some(contract) = contract {
                let current = self.displays.capture_topology();
                if (exclusive_contract.is_some() && current.is_empty())
                    || !is_topology_same(contract, &current)
                {
                    return false;
                }
            }
            request
                .configuration
                .as_ref()
                .is_none_or(|config| self.displays.configuration_matches(config, target))
        };
        if !matches() {
            return false;
        }
        sleep(Duration::from_millis(250));
        !expired() && matches()
    }

    fn load_filtered(&self, tier: Tier, label: &str) -> Option<ParsedSnapshot> {
        let loaded = self.storage.load_with_metadata(tier)?;
        filter_loaded_snapshot(
            loaded,
            &self.displays.enumerate(false),
            &self.state.get_exclusions(),
            label,
        )
    }

    /// Two equal consecutive captures that aren't empty
    fn read_stable_snapshot(&self, token: &Token) -> Option<Snapshot> {
        let start = Instant::now();
        let mut last: Option<Snapshot> = None;
        while start.elapsed() < Duration::from_secs(2) {
            if token.is_cancelled() {
                return None;
            }
            let current = self.displays.capture_snapshot();
            let empty = current.topology.is_empty() && current.modes.is_empty();
            if !empty
                && last
                    .as_ref()
                    .is_some_and(|last| equal_snapshot(&current, last))
            {
                return Some(current);
            }
            last = Some(current);
            if token.is_cancelled() {
                return None;
            }
            sleep(Duration::from_millis(150));
        }
        None
    }

    fn wait_quiet_period(&self, token: &Token) -> bool {
        let Some(base) = self.read_stable_snapshot(token) else {
            return false;
        };
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(750) {
            if token.is_cancelled() {
                return false;
            }
            if !self
                .read_stable_snapshot(token)
                .is_some_and(|current| equal_snapshot(&current, &base))
            {
                return false;
            }
            if token.is_cancelled() {
                return false;
            }
            sleep(Duration::from_millis(150));
        }
        true
    }

    /// Stable match, a quiet period, then a re-read, since the quiet period doesn't return its
    /// last observation; rotation is outside the snapshot so it's checked last
    fn confirm_state(&self, loaded: &ParsedSnapshot, token: &Token) -> (bool, Snapshot) {
        let stable = self.read_stable_snapshot(token);
        if token.is_cancelled() {
            return (false, Snapshot::default());
        }
        let mut current = stable.clone().unwrap_or_default();
        let mut ok = stable.is_some_and(|s| recovery_snapshot_matches(&s, &loaded.snapshot))
            && self.wait_quiet_period(token);
        if ok && !token.is_cancelled() {
            let after = self.read_stable_snapshot(token);
            ok = !token.is_cancelled()
                && after
                    .as_ref()
                    .is_some_and(|a| recovery_snapshot_matches(a, &loaded.snapshot));
            if ok {
                current = after.unwrap();
            }
        } else {
            ok = false;
        }
        if token.is_cancelled() {
            return (false, current);
        }
        let layout_ok = !loaded.has_layout_data
            || self
                .displays
                .current_layout_matches(&loaded.layout_rotations);
        (!token.is_cancelled() && ok && layout_ok, current)
    }

    fn confirm_matches(&self, loaded: &ParsedSnapshot, label: &str, token: &Token) -> bool {
        let ok = self.confirm_state(loaded, token).0;
        if ok {
            info!("Restore ({label}): current state already matches baseline; skipping apply.");
        }
        ok
    }

    fn apply_and_confirm(&self, loaded: &ParsedSnapshot, label: &str, token: &Token) -> bool {
        let base = &loaded.snapshot;
        let layouts = &loaded.layout_rotations;
        let require_layout = loaded.has_layout_data;
        // A topology without any saved mode can't be restored safely
        if base.modes.is_empty() {
            warn!(
                "Restore ({label}): no saved display modes remain; refusing to mutate the display."
            );
            return false;
        }
        if !require_layout && loaded.snapshot_version < 2 {
            info!(
                "{label} snapshot uses legacy schema (version {}): no display layout metadata.",
                loaded.snapshot_version
            );
        }
        let before = get_signature(&self.displays.capture_snapshot());
        let apply_once = || {
            let status = run_topology_transition(&self.displays, &base.topology, token);
            if status != ApplyStatus::Ok {
                warn!(
                    "Restore ({label}): topology activation stage failed with status={}",
                    status as i32
                );
                return false;
            }
            // A competing APPLY or DISARM can cancel while the topology settles
            if token.is_cancelled() {
                return false;
            }
            if !self.displays.apply_snapshot_settings(base) {
                warn!("Restore ({label}): post-topology settings stage failed.");
                return false;
            }
            if token.is_cancelled() {
                return false;
            }
            if require_layout
                && !layouts.is_empty()
                && !self.displays.apply_layout_rotations(layouts)
            {
                warn!("Restore ({label}): layout rotation stage failed.");
                return false;
            }
            !token.is_cancelled() && self.displays.apply_snapshot_hdr_states(base)
        };
        let verify_once = |attempt: &str| {
            let (ok, current) = self.confirm_state(loaded, token);
            if token.is_cancelled() {
                return false;
            }
            let layout_ok = !require_layout || self.displays.current_layout_matches(layouts);
            info!(
                "Restore ({label}) attempt {attempt}: before_sig={before}, current_sig={}, baseline_sig={}, layout_match={layout_ok}, match={ok}",
                get_signature(&current),
                get_signature(base)
            );
            ok
        };
        // The driver's pointer transform can stay stale after a virtual display session even when
        // the layout matches, so a rotated baseline gets a same-value rotation refresh
        let reassert_rotations = || {
            if !require_layout || layouts.is_empty() || token.is_cancelled() {
                return !token.is_cancelled();
            }
            if layouts.values().all(|&r| r == 0) {
                return true;
            }
            if !self.displays.reassert_layout_rotations(layouts) {
                warn!("Restore ({label}): rotation reassert failed; checking final state.");
            }
            !token.is_cancelled()
                && self.displays.apply_snapshot_hdr_states(base)
                && verify_once("rotation refresh")
        };
        if token.is_cancelled() {
            return false;
        }
        if self.confirm_matches(loaded, label, token) && reassert_rotations() {
            return true;
        }
        if token.is_cancelled() {
            return false;
        }
        if apply_once() && verify_once("#1") {
            return true;
        }
        if token.is_cancelled()
            || !wait_with_cancel(Duration::from_millis(700), Duration::from_millis(50), token)
        {
            return false;
        }
        if self.confirm_matches(loaded, label, token) && reassert_rotations() {
            return true;
        }
        apply_once() && verify_once("#2")
    }

    /// Normalized IDs of active and enumerated devices
    fn get_known_present_devices(&self) -> BTreeSet<String> {
        let snapshot = self.displays.capture_snapshot();
        let mut present: BTreeSet<String> = snapshot
            .modes
            .keys()
            .map(|id| normalize_device_id(id))
            .collect();
        for device in self.displays.enumerate(false) {
            let id = if device.device_id.is_empty() {
                &device.display_name
            } else {
                &device.device_id
            };
            if !id.is_empty() {
                present.insert(normalize_device_id(id));
            }
        }
        if present.is_empty() {
            present.extend(
                snapshot
                    .topology
                    .iter()
                    .flatten()
                    .map(|id| normalize_device_id(id)),
            );
        }
        present
    }

    fn should_skip_golden(&self, golden: &Snapshot) -> bool {
        // A session fallback can't supersede an authoritative golden baseline
        let recent = self
            .state
            .last_session_restore_success
            .lock()
            .unwrap()
            .is_some_and(|t| t.elapsed() < Duration::from_secs(60));
        if !self
            .state
            .always_restore_from_golden
            .load(Ordering::Acquire)
            && recent
        {
            info!("Skipping golden: recent session restore success guard active.");
            return true;
        }
        let devices: BTreeSet<String> = golden
            .topology
            .iter()
            .flatten()
            .map(|id| normalize_device_id(id))
            .collect();
        if devices.is_empty() {
            return true;
        }
        let present = self.get_known_present_devices();
        if let Some(missing) = devices.iter().find(|id| !present.contains(*id)) {
            info!("Skipping golden: device not present: {missing}");
            return true;
        }
        false
    }

    /// A temporarily absent monitor keeps golden pending; an excluded one doesn't
    fn is_golden_restore_pending(&self) -> bool {
        let Some(loaded) = self.storage.load_with_metadata(Tier::Golden) else {
            return false;
        };
        let exclusions = self.state.get_exclusions();
        let devices = get_snapshot_devices(&loaded.snapshot);
        if filter_loaded_snapshot(
            loaded,
            &self.displays.enumerate(false),
            &exclusions,
            "golden-pending-check",
        )
        .is_some()
        {
            return true;
        }
        let available = self.get_known_present_devices();
        let excluded: BTreeSet<String> = exclusions
            .iter()
            .map(|id| normalize_device_id(id))
            .collect();
        devices
            .iter()
            .map(|id| normalize_device_id(id))
            .any(|id| !excluded.contains(&id) && !available.contains(&id))
    }

    /// The live desktop when a boot restore's baseline omits its active physical primary
    fn get_live_desktop_to_preserve(&self, baseline: &Snapshot) -> Option<Snapshot> {
        if !self
            .state
            .preserve_active_physical_primary
            .load(Ordering::Acquire)
            || self
                .state
                .always_restore_from_golden
                .load(Ordering::Acquire)
        {
            return None;
        }
        let live = self.displays.capture_snapshot();
        let primary = normalize_device_id(&live.primary_device);
        if primary.is_empty() || !display::types::is_topology_valid(&live.topology) {
            return None;
        }
        let live_ids: BTreeSet<String> = live
            .topology
            .iter()
            .flatten()
            .map(|id| normalize_device_id(id))
            .collect();
        let baseline_ids: BTreeSet<String> = baseline
            .topology
            .iter()
            .flatten()
            .map(|id| normalize_device_id(id))
            .collect();
        // The narrowed baseline must still be active within the live desktop
        if !live_ids.contains(&primary)
            || baseline_ids.contains(&primary)
            || !baseline_ids.is_subset(&live_ids)
        {
            return None;
        }
        if self
            .state
            .get_exclusions()
            .iter()
            .any(|id| normalize_device_id(id) == primary)
        {
            return None;
        }
        let mut physical_primary_active = false;
        for device in self
            .displays
            .enumerate(false)
            .iter()
            .filter(|d| is_active_display_device(d))
        {
            // An active virtual output at logon means the interrupted stream needs recovery
            if is_virtual_display_device(device) {
                return None;
            }
            if !device.display_name.is_empty()
                && normalize_device_id(&device.device_id) == primary
                && live.modes.contains_key(&live.primary_device)
            {
                physical_primary_active = true;
            }
        }
        if !physical_primary_active {
            return None;
        }
        warn!(
            "Boot restore: session snapshot omits the active physical primary {}; preserving the current physical desktop.",
            live.primary_device
        );
        Some(live)
    }

    /// One restore attempt over the snapshot tiers; success only once confirmed on screen
    pub fn run_recovery(&self, token: &Token) -> RecoveryOutcome {
        let state = &self.state;
        let mut outcome = RecoveryOutcome::default();
        if token.is_cancelled() {
            return outcome;
        }
        // Topology work may start on any branch from here
        outcome.display_may_have_changed = true;
        state
            .restore_attempted_unconfirmed
            .store(true, Ordering::Release);
        let golden_first = state.always_restore_from_golden.load(Ordering::Acquire);
        if !golden_first {
            state
                .golden_pending_session_fallbacks
                .store(0, Ordering::Release);
        }
        let mut restored = None;
        let mut preserved_live = false;
        let try_golden = |outcome: &mut RecoveryOutcome, restored: &mut Option<Snapshot>| {
            if token.is_cancelled() {
                return false;
            }
            let Some(golden) = self.load_filtered(Tier::Golden, "golden") else {
                return false;
            };
            if self.should_skip_golden(&golden.snapshot) {
                return false;
            }
            if !self.displays.validate_topology(&golden.snapshot.topology) {
                self.golden_health.note_issue("invalid_topology");
                return false;
            }
            if !self.apply_and_confirm(&golden, "golden", token) {
                if !token.is_cancelled() {
                    self.golden_health.note_issue("restore_not_confirmed");
                }
                return false;
            }
            if token.is_cancelled() {
                return false;
            }
            info!("Golden restore confirmed; clearing session restore snapshots.");
            outcome.staged_state_reset_attempted = true;
            outcome.staged_state_reset_succeeded = self.displays.reset_staged_apply_state();
            if !outcome.staged_state_reset_succeeded {
                warn!(
                    "Display helper v2: failed to clear staged APPLY state after confirmed golden restore."
                );
            }
            // A supersession during the uninterruptible reset keeps the session tiers
            if token.is_cancelled() {
                return false;
            }
            let current = self.storage.remove(Tier::Current);
            let previous = self.storage.remove(Tier::Previous);
            info!("Golden restore cleanup: removed current={current}, previous={previous}");
            self.golden_health.clear_status("restore confirmed");
            *restored = Some(golden.snapshot);
            true
        };
        let try_session = |tier: Tier,
                           label: &str,
                           outcome: &mut RecoveryOutcome,
                           restored: &mut Option<Snapshot>,
                           preserved: &mut bool| {
            let Some(mut loaded) = self.load_filtered(tier, label) else {
                info!("{label} snapshot not available.");
                return (false, false);
            };
            if !display::types::is_topology_valid(&loaded.snapshot.topology) {
                info!("{label} snapshot rejected due to invalid topology.");
                return (false, true);
            }
            let live = self.get_live_desktop_to_preserve(&loaded.snapshot);
            let preserve = live.is_some();
            if let Some(live) = live {
                loaded.snapshot = live;
                loaded.has_layout_data = false;
                loaded.layout_rotations.clear();
            }
            // A drifting live desktop retries instead of applying a captured live topology
            let confirmed = if preserve {
                self.confirm_matches(&loaded, label, token)
            } else {
                self.apply_and_confirm(&loaded, label, token)
            };
            if !confirmed || token.is_cancelled() {
                return (false, true);
            }
            *preserved = preserve;
            outcome.staged_state_reset_attempted = true;
            outcome.staged_state_reset_succeeded = self.displays.reset_staged_apply_state();
            if !outcome.staged_state_reset_succeeded {
                warn!(
                    "Display helper v2: failed to clear staged APPLY state after confirmed session restore."
                );
            }
            *state.last_session_restore_success.lock().unwrap() = Some(Instant::now());
            *restored = Some(loaded.snapshot);
            (true, true)
        };
        let mut tried_golden_before_previous = false;
        let mut try_session_snapshots =
            |outcome: &mut RecoveryOutcome, restored: &mut Option<Snapshot>| {
                let (ok, attempted_current) = try_session(
                    Tier::Current,
                    "current",
                    outcome,
                    restored,
                    &mut preserved_live,
                );
                if ok {
                    if !preserved_live && !token.is_cancelled() {
                        self.promote_current_to_previous();
                    }
                    return true;
                }
                if state
                    .prefer_golden_if_current_missing
                    .load(Ordering::Acquire)
                    && !attempted_current
                    && self.storage.exists(Tier::Previous)
                    && self.storage.exists(Tier::Golden)
                {
                    tried_golden_before_previous = true;
                    info!(
                        "Restore: current snapshot unavailable; preferring golden snapshot over previous session snapshot."
                    );
                    if try_golden(outcome, restored) {
                        return true;
                    }
                }
                let (ok, _) = try_session(
                    Tier::Previous,
                    "previous",
                    outcome,
                    restored,
                    &mut preserved_live,
                );
                if ok && !preserved_live && attempted_current && !token.is_cancelled() {
                    warn!(
                        "Restore: previous snapshot recovered the desktop; retaining the unconfirmed current baseline for a later restore."
                    );
                }
                ok
            };
        if golden_first {
            info!("Restore: using golden-first strategy (always_restore_from_golden=true)");
            if try_golden(&mut outcome, &mut restored) {
                state
                    .golden_pending_session_fallbacks
                    .store(0, Ordering::Release);
                outcome.success = true;
                outcome.snapshot = restored;
                return outcome;
            }
            // Session snapshots keep the machine usable but can't complete a pending golden request
            if !try_session_snapshots(&mut outcome, &mut restored) {
                state
                    .golden_pending_session_fallbacks
                    .store(0, Ordering::Release);
                return outcome;
            }
            if self.is_golden_restore_pending() {
                let count = state
                    .golden_pending_session_fallbacks
                    .fetch_add(1, Ordering::AcqRel)
                    + 1;
                info!(
                    "Restore: session fallback applied while golden snapshot remains pending; continuing polling (attempt {count})."
                );
                return outcome;
            }
            self.golden_health
                .register_unresolved("session fallback accepted");
            state
                .golden_pending_session_fallbacks
                .store(0, Ordering::Release);
            outcome.success = true;
            outcome.snapshot = restored;
            return outcome;
        }
        if try_session_snapshots(&mut outcome, &mut restored) {
            if tried_golden_before_previous {
                self.golden_health
                    .register_unresolved("session fallback accepted");
            }
            state
                .golden_pending_session_fallbacks
                .store(0, Ordering::Release);
            outcome.success = true;
            outcome.snapshot = restored;
            return outcome;
        }
        state
            .golden_pending_session_fallbacks
            .store(0, Ordering::Release);
        if tried_golden_before_previous {
            return outcome;
        }
        outcome.success = try_golden(&mut outcome, &mut restored);
        outcome.snapshot = restored;
        outcome
    }

    fn promote_current_to_previous(&self) {
        if let Some(current) = self.storage.load_with_metadata(Tier::Current)
            && self
                .storage
                .save(Tier::Previous, &current.snapshot, &current.layout_rotations)
        {
            self.storage.remove(Tier::Current);
        }
    }

    pub fn run_recovery_validation(&self, snapshot: &Snapshot, token: &Token) -> bool {
        if token.is_cancelled() {
            return false;
        }
        sleep(Duration::from_millis(250));
        !token.is_cancelled() && self.displays.snapshot_matches_current(snapshot)
    }
}
