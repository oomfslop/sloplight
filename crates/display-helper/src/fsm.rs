//! The helper's state machine: apply sessions, their verification and repair, and restore
//! recovery, driven by pipe commands, worker completions and display events

use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use display::protocol::{
    APPLY_RESULT, RECOVERY_STATUS_RESULT, REFRESH_RATE_RESULT, SNAPSHOT_RESULT, VERIFICATION_RESULT,
};
use log::{debug, info, warn};

use crate::dispatcher::Dispatcher;
use crate::model::*;
use crate::ops::Core;
use crate::platform::{Heartbeat, ScheduledTask, VirtualDisplayDriver, Workarounds};
use crate::queue::MessageQueue;

const RECOVERY_FEEDBACK_QUIET_PERIOD: Duration = Duration::from_millis(1000);
const MAX_VIRTUAL_IDENTITY_DISCOVERIES: usize = 2;
const MAX_VIRTUAL_IDENTITY_REPAIRS: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Waiting,
    InProgress,
    Verification,
    Recovery,
    RecoveryValidation,
    EventLoop,
    /// Watches the virtual display for crashes during a session
    VirtualDisplayMonitoring,
}

#[derive(Clone, Copy, Debug)]
enum Action {
    Apply,
    Revert,
    Disarm,
}

pub fn is_exclusive_request(request: &ApplyRequest) -> bool {
    request
        .virtual_layout
        .as_deref()
        .is_some_and(|layout| layout.eq_ignore_ascii_case("exclusive"))
}

fn is_exclusive_singleton(topology: &[Vec<String>], device_id: &str) -> bool {
    matches!(topology, [group] if matches!(group.as_slice(), [id] if id.eq_ignore_ascii_case(device_id)))
}

/// Exclusive owns exactly its device; a stale wider topology never broadens or retargets it
fn ensure_exclusive_topology(request: &mut ApplyRequest) -> bool {
    if !is_exclusive_request(request) {
        return true;
    }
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
    {
        return false;
    }
    request.topology = Some(vec![vec![id]]);
    true
}

fn append_u64(payload: &mut Vec<u8>, value: u64) {
    payload.extend_from_slice(&value.to_le_bytes());
}

/// Recovery ticket bookkeeping the server polls through RECOVERY_STATUS
#[derive(Default)]
struct RecoveryTicket {
    ticket: u64,
    generation: u64,
    epoch: u64,
    status: Option<RecoveryStatus>,
    parked: bool,
    event_revision: u64,
    event_revision_base: u64,
}

impl RecoveryTicket {
    fn begin(&mut self, ticket: u64, generation: u64, epoch: u64) {
        self.ticket = ticket;
        self.generation = generation;
        self.epoch = epoch;
        self.event_revision_base = self.event_revision;
        self.status = (ticket != 0).then_some(RecoveryStatus::Active);
        self.parked = false;
    }

    fn restart(&mut self, generation: u64, epoch: u64) {
        if self.ticket == 0 {
            return;
        }
        self.generation = generation;
        self.epoch = epoch;
        self.status = Some(RecoveryStatus::Active);
        self.parked = false;
    }

    fn supersede(&mut self) {
        *self = Self {
            event_revision: self.event_revision,
            event_revision_base: self.event_revision_base,
            ..Default::default()
        };
    }

    fn observe_event(&mut self) {
        self.event_revision += 1;
    }

    fn publish(&mut self, status: RecoveryStatus, generation: u64) {
        if self.ticket != 0 && generation == self.generation {
            self.status = Some(status);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn query(
        &mut self,
        ticket: u64,
        generation: u64,
        epoch: u64,
        current_generation: u64,
        current_epoch: u64,
        busy: bool,
        park: bool,
    ) -> RecoveryStatus {
        if self.ticket == 0
            || ticket != self.ticket
            || generation != self.generation
            || epoch != self.epoch
            || current_generation != self.generation
            || current_epoch != self.epoch
        {
            return RecoveryStatus::Unknown;
        }
        if busy {
            return RecoveryStatus::Active;
        }
        let status = self.status.unwrap_or(RecoveryStatus::Unknown);
        if status == RecoveryStatus::Failed && park {
            self.parked = true;
        }
        status
    }

    fn get_event_revision(&self) -> u64 {
        self.event_revision - self.event_revision_base
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkerKind {
    Apply,
    RefreshRate,
    Recovery,
}

enum Deferred {
    Apply(Box<ApplyRequest>, u64),
    /// A virtual display identity repair observed from device notifications
    Repair {
        resolved_device_id: String,
        epoch: u64,
    },
    Revert(RevertCommand),
    Disarm {
        epoch: u64,
        force: bool,
    },
    Reset {
        epoch: u64,
    },
}

/// Restore attempts: a 2 minute window after a REVERT, 30 s windows after display events, and
/// a backoff between failed attempts
#[derive(Default)]
struct RestoreScheduler {
    armed: bool,
    exhausted_reported: bool,
    window_until: Option<Instant>,
    next_allowed: Option<Instant>,
    backoff_index: usize,
}

const RESTORE_BACKOFF: [u64; 8] = [0, 1, 3, 5, 10, 15, 20, 30];

impl RestoreScheduler {
    fn arm_primary(&mut self, now: Instant, grace: Duration) {
        self.armed = true;
        self.window_until = Some(now + Duration::from_secs(120));
        self.next_allowed = Some(now + grace);
        self.backoff_index = 0;
        self.exhausted_reported = false;
    }

    fn on_display_event(&mut self, now: Instant) {
        if !self.armed {
            return;
        }
        self.backoff_index = 0;
        self.next_allowed = Some(now);
        let desired = now + Duration::from_secs(30);
        if self.window_until.is_none_or(|until| desired > until) {
            self.window_until = Some(desired);
        }
        self.exhausted_reported = false;
    }

    fn on_attempt_failed(&mut self, now: Instant) {
        if self.backoff_index + 1 < RESTORE_BACKOFF.len() {
            self.backoff_index += 1;
        }
        self.next_allowed = Some(now + Duration::from_secs(RESTORE_BACKOFF[self.backoff_index]));
    }

    fn disarm(&mut self) {
        self.armed = false;
        self.backoff_index = 0;
        self.exhausted_reported = false;
    }

    fn is_window_active(&self, now: Instant) -> bool {
        self.armed && self.window_until.is_some_and(|until| now <= until)
    }

    fn has_window_just_expired(&mut self, now: Instant) -> bool {
        if !self.armed
            || self.exhausted_reported
            || self.window_until.is_none_or(|until| now <= until)
        {
            return false;
        }
        self.exhausted_reported = true;
        true
    }

    fn should_attempt(&self, now: Instant) -> bool {
        self.is_window_active(now) && self.next_allowed.is_none_or(|next| now >= next)
    }
}

/// What the state machine reaches outside itself
pub struct Ports {
    pub core: Arc<Core>,
    pub dispatcher: Dispatcher,
    pub queue: Arc<MessageQueue>,
    pub cancellation: Cancellation,
    pub heartbeat: Arc<Heartbeat>,
    pub workarounds: Workarounds,
    pub task: Arc<ScheduledTask>,
    pub virtual_display: Arc<VirtualDisplayDriver>,
    pub connection_epoch: Arc<AtomicU64>,
    /// Sends a reply on the connection of the given epoch
    pub reply: Box<dyn Fn(u64, u8, Vec<u8>)>,
    pub exit: Box<dyn FnMut(i32)>,
}

pub struct StateMachine {
    ports: Ports,
    scheduler: RestoreScheduler,
    state: State,
    recovery_armed: bool,
    display_changes_pending_recovery: bool,
    /// An explicit REVERT survives later disconnect policy decisions
    explicit_recovery_required: bool,
    virtual_hdr_fallback_attempted: bool,
    baseline_topology_repair_available: bool,
    baseline_topology_repair_in_flight: bool,
    /// Evidence for same-ID physical returns, scoped to the current apply
    observed_absent_baseline_devices: BTreeSet<String>,
    observed_disabled_baseline_devices: BTreeSet<String>,
    apply_result_sent: bool,
    verification_result_sent: bool,
    session_was_verified: bool,
    restore_task_created: bool,
    /// One immediate settings repair after a failed initial verification
    verification_reapply_available: bool,
    transient_disconnect_settlement_requested: bool,
    transient_disconnect_check_pending: bool,
    transient_disconnect_repair_in_flight: bool,
    transient_disconnect_deferred_by_staged_reset: bool,
    transient_disconnect_deferred_final_check: bool,
    transient_disconnect_final_check_pending: bool,
    next_transient_disconnect_check: usize,
    /// Exclusive rollback may restore a topology older than the current request
    transient_disconnect_topology: Option<Vec<Vec<String>>>,
    /// After an exclusive identity repair rolls back, only the restored topology is verified
    transient_disconnect_rollback_verification: bool,
    last_apply_started: Option<Instant>,
    current_request: ApplyRequest,
    resolved_target: Option<ResolvedTarget>,
    /// Candidate physical-return topology, separate from the request until it verifies
    expected_topology: Option<Vec<Vec<String>>>,
    recovery_snapshot: Option<display::types::Snapshot>,
    recovery_event_feedback_quiet_until: Option<Instant>,
    /// One post-settlement read can reconcile a return seen during feedback suppression
    deferred_recovery_display_event: Option<(DisplayEvent, u64, u64)>,
    recovery_baseline_present_devices: Option<BTreeSet<String>>,
    virtual_identity_discoveries_remaining: usize,
    virtual_identity_repairs_remaining: usize,
    snapshot_blacklist: BTreeSet<String>,
    current_connection_epoch: u64,
    recovery_ticket: RecoveryTicket,
    /// The worker arms durable recovery before mutating, but only the state machine removes it;
    /// destructive commands wait behind the worker until it completes
    active_worker: Option<(WorkerKind, u64)>,
    deferred_commands: VecDeque<Deferred>,
    /// An older completion held while a RESET barrier runs before a newer apply
    deferred_apply_completion: Option<(Box<ApplyOutcome>, u64)>,
    /// A reactivation has its own reply token but keeps the verified session
    active_reactivation: Option<(u64, u64)>,
    unconfirmed_cancelled_mutation: bool,
    staged_state_reset_pending: bool,
    /// Keeps the helper alive until a RESET queued behind a confirmed recovery completes
    exit_after_staged_state_reset: bool,
    staged_state_prepared: bool,
    recovery_staged_state_reset_succeeded: Option<bool>,
    recovery_lease_before_apply: bool,
    last_recovery_notification: Option<(u64, RecoveryStatus, u64, u64)>,
}

impl StateMachine {
    pub fn new(ports: Ports, blacklist: BTreeSet<String>) -> Self {
        *ports.core.state.exclusions.lock().unwrap() = blacklist.iter().cloned().collect();
        Self {
            ports,
            scheduler: RestoreScheduler::default(),
            state: State::Waiting,
            recovery_armed: false,
            display_changes_pending_recovery: false,
            explicit_recovery_required: false,
            virtual_hdr_fallback_attempted: false,
            baseline_topology_repair_available: false,
            baseline_topology_repair_in_flight: false,
            observed_absent_baseline_devices: BTreeSet::new(),
            observed_disabled_baseline_devices: BTreeSet::new(),
            apply_result_sent: false,
            verification_result_sent: false,
            session_was_verified: false,
            restore_task_created: false,
            verification_reapply_available: false,
            transient_disconnect_settlement_requested: false,
            transient_disconnect_check_pending: false,
            transient_disconnect_repair_in_flight: false,
            transient_disconnect_deferred_by_staged_reset: false,
            transient_disconnect_deferred_final_check: false,
            transient_disconnect_final_check_pending: false,
            next_transient_disconnect_check: 0,
            transient_disconnect_topology: None,
            transient_disconnect_rollback_verification: false,
            last_apply_started: None,
            current_request: ApplyRequest::default(),
            resolved_target: None,
            expected_topology: None,
            recovery_snapshot: None,
            recovery_event_feedback_quiet_until: None,
            deferred_recovery_display_event: None,
            recovery_baseline_present_devices: None,
            virtual_identity_discoveries_remaining: 0,
            virtual_identity_repairs_remaining: 0,
            snapshot_blacklist: blacklist,
            current_connection_epoch: 0,
            recovery_ticket: RecoveryTicket::default(),
            active_worker: None,
            deferred_commands: VecDeque::new(),
            deferred_apply_completion: None,
            active_reactivation: None,
            unconfirmed_cancelled_mutation: false,
            staged_state_reset_pending: false,
            exit_after_staged_state_reset: false,
            staged_state_prepared: false,
            recovery_staged_state_reset_succeeded: None,
            recovery_lease_before_apply: false,
            last_recovery_notification: None,
        }
    }

    fn get_exclusions(&self) -> Vec<String> {
        self.snapshot_blacklist.iter().cloned().collect()
    }

    fn update_blacklist(&mut self, exclude: &[String]) {
        self.snapshot_blacklist = exclude
            .iter()
            .filter(|id| !id.is_empty())
            .cloned()
            .collect();
        *self.ports.core.state.exclusions.lock().unwrap() = self.get_exclusions();
    }

    fn is_golden_first(&self) -> bool {
        self.ports
            .core
            .state
            .always_restore_from_golden
            .load(Ordering::Acquire)
    }

    fn get_generation(&self) -> u64 {
        self.ports.cancellation.get_generation()
    }

    fn cancel_operations(&self) {
        self.ports.cancellation.cancel();
    }

    fn create_restore_task(&self) -> bool {
        self.ports.task.create()
    }

    fn start_recovery(&mut self, delay: Duration, trigger: Action) {
        self.recovery_staged_state_reset_succeeded = None;
        self.deferred_recovery_display_event = None;
        self.recovery_baseline_present_devices = self
            .ports
            .core
            .get_present_physical_baseline_devices(self.is_golden_first(), &self.get_exclusions());
        self.transition(State::Recovery, trigger, None);
        let generation = self.dispatch_recovery(delay);
        self.active_worker = Some((WorkerKind::Recovery, generation));
        if self.recovery_ticket.ticket != 0 {
            let epoch = self.recovery_ticket.epoch;
            self.recovery_ticket.restart(generation, epoch);
        }
    }

    fn clear_recovery_state(&mut self, delete_restore_task: bool) {
        self.recovery_ticket.supersede();
        self.scheduler.disarm();
        self.ports.core.state.reset_request_progress();
        self.recovery_armed = false;
        self.display_changes_pending_recovery = false;
        self.explicit_recovery_required = false;
        self.last_apply_started = None;
        self.reset_transient_disconnect_settlement();
        self.ports.heartbeat.disarm();
        self.recovery_snapshot = None;
        self.recovery_event_feedback_quiet_until = None;
        self.deferred_recovery_display_event = None;
        self.recovery_baseline_present_devices = None;
        self.virtual_identity_discoveries_remaining = 0;
        self.virtual_identity_repairs_remaining = 0;
        self.baseline_topology_repair_available = false;
        self.baseline_topology_repair_in_flight = false;
        self.observed_absent_baseline_devices.clear();
        self.observed_disabled_baseline_devices.clear();
        self.expected_topology = None;
        if delete_restore_task {
            self.ports.task.delete();
            self.restore_task_created = false;
        }
    }

    /// A verified apply or a partial mutation stays recoverable until DISARM, RESET or a
    /// confirmed restore; a failed replacement apply keeps the previous session's lease
    fn activate_recovery_lease(&mut self) {
        self.recovery_armed = true;
        self.display_changes_pending_recovery = true;
        self.apply_recovery_policy_from_current_request();
    }

    fn apply_recovery_policy_from_current_request(&self) {
        let state = &self.ports.core.state;
        state
            .always_restore_from_golden
            .store(self.current_request.prefer_golden_first, Ordering::Release);
        state.restore_on_disconnect.store(
            self.current_request.restore_on_disconnect,
            Ordering::Release,
        );
    }

    fn send_apply_result_to(&self, status: ApplyStatus, epoch: u64, request_id: u64) {
        let mut payload = vec![u8::from(status == ApplyStatus::Ok)];
        append_u64(&mut payload, request_id);
        (self.ports.reply)(epoch, APPLY_RESULT, payload);
    }

    fn send_apply_result(&mut self, status: ApplyStatus) {
        if self.apply_result_sent {
            return;
        }
        self.apply_result_sent = true;
        self.send_apply_result_to(
            status,
            self.current_connection_epoch,
            self.current_request.request_id,
        );
    }

    fn send_verification_result(&mut self, success: bool) {
        if self.verification_result_sent {
            return;
        }
        self.verification_result_sent = true;
        let mut payload = vec![u8::from(success)];
        append_u64(&mut payload, self.current_request.request_id);
        (self.ports.reply)(self.current_connection_epoch, VERIFICATION_RESULT, payload);
    }

    /// Only the correlated snapshot command gets a reply
    fn send_snapshot_result(&self, success: bool, epoch: u64, request_id: u64) {
        if request_id == 0 {
            return;
        }
        let mut payload = vec![u8::from(success)];
        append_u64(&mut payload, request_id);
        (self.ports.reply)(epoch, SNAPSHOT_RESULT, payload);
    }

    fn send_refresh_rate_result(&self, success: bool, epoch: u64, request_id: u64) {
        let mut payload = vec![u8::from(success)];
        if request_id != 0 {
            append_u64(&mut payload, request_id);
        }
        (self.ports.reply)(epoch, REFRESH_RATE_RESULT, payload);
    }

    fn enter_steady_state(&mut self) {
        if self.current_request.virtual_layout.is_some() {
            if self.baseline_topology_repair_available
                && let Some(config) = &self.current_request.configuration
            {
                // A monitor already off at verification is observed now, so its return counts
                let _ = self.ports.core.get_topology_with_returned_baseline_devices(
                    &config.device_id,
                    self.is_golden_first(),
                    &self.get_exclusions(),
                    &mut self.observed_absent_baseline_devices,
                    &mut self.observed_disabled_baseline_devices,
                );
            }
            self.transition(
                State::VirtualDisplayMonitoring,
                Action::Apply,
                Some(ApplyStatus::Ok),
            );
        } else {
            self.transition(State::Waiting, Action::Apply, Some(ApplyStatus::Ok));
        }
    }

    fn reset_transient_disconnect_settlement(&mut self) {
        self.transient_disconnect_settlement_requested = false;
        self.transient_disconnect_check_pending = false;
        self.transient_disconnect_repair_in_flight = false;
        self.transient_disconnect_deferred_by_staged_reset = false;
        self.transient_disconnect_deferred_final_check = false;
        self.transient_disconnect_final_check_pending = false;
        self.next_transient_disconnect_check = 0;
        self.transient_disconnect_topology = None;
        self.transient_disconnect_rollback_verification = false;
    }

    fn defer_transient_disconnect_settlement_for_staged_reset(&mut self) {
        if !self.transient_disconnect_settlement_requested {
            return;
        }
        if self.transient_disconnect_check_pending {
            // A delayed check may still wait in the timer queue while RESET reaches the worker
            self.cancel_operations();
            self.transient_disconnect_check_pending = false;
            if self.transient_disconnect_final_check_pending {
                self.transient_disconnect_deferred_final_check = true;
            } else if self.next_transient_disconnect_check > 0 {
                // A cancelled timer didn't consume an attempt
                self.next_transient_disconnect_check -= 1;
            }
        }
        self.transient_disconnect_deferred_by_staged_reset = true;
        self.transient_disconnect_final_check_pending = false;
    }

    fn resume_transient_disconnect_settlement_after_staged_reset(&mut self) {
        if !self.transient_disconnect_deferred_by_staged_reset || self.staged_state_reset_pending {
            return;
        }
        self.transient_disconnect_deferred_by_staged_reset = false;
        if !self.transient_disconnect_settlement_requested || self.active_worker.is_some() {
            return;
        }
        // The original gate completes first and then resumes the settlement
        if !self.session_was_verified && self.state == State::Verification {
            return;
        }
        if self.transient_disconnect_deferred_final_check {
            self.transient_disconnect_deferred_final_check = false;
            self.dispatch_transient_disconnect_final_verification();
            return;
        }
        if !self.transient_disconnect_check_pending {
            self.prepare_transient_disconnect_settlement();
        }
        self.dispatch_next_transient_disconnect_verification();
    }

    /// The disconnected verify-before-repair sequence owns the request once the pipe breaks
    fn prepare_transient_disconnect_settlement(&mut self) {
        if self.session_was_verified && self.state == State::Verification {
            self.cancel_operations();
        }
        self.verification_reapply_available = false;
    }

    fn dispatch_next_verification_reapply(&mut self) -> bool {
        if !self.verification_reapply_available {
            return false;
        }
        self.verification_reapply_available = false;
        warn!(
            "Display helper: initial verification did not stick; repairing SettingsManager state once."
        );
        self.transition(
            State::InProgress,
            Action::Apply,
            Some(ApplyStatus::VerificationFailed),
        );
        self.dispatch_settings_only_repair();
        true
    }

    fn dispatch_next_transient_disconnect_verification(&mut self) -> bool {
        const DELAYS: [u64; 2] = [250, 750];
        if self.staged_state_reset_pending && self.transient_disconnect_settlement_requested {
            self.transient_disconnect_deferred_by_staged_reset = true;
            return true;
        }
        if self.transient_disconnect_check_pending {
            return true;
        }
        if !self.transient_disconnect_settlement_requested
            || self.current_request.configuration.is_none()
        {
            self.reset_transient_disconnect_settlement();
            return false;
        }
        if self.next_transient_disconnect_check >= DELAYS.len() {
            if self
                .transient_disconnect_topology
                .as_ref()
                .is_some_and(|t| !t.is_empty())
                && (self.transient_disconnect_rollback_verification
                    || is_exclusive_request(&self.current_request))
            {
                // The final probe keeps the exact topology; resetting would make it look superseded
                self.dispatch_transient_disconnect_final_verification();
                return true;
            }
            self.reset_transient_disconnect_settlement();
            return false;
        }
        let delay = DELAYS[self.next_transient_disconnect_check];
        self.next_transient_disconnect_check += 1;
        self.transient_disconnect_check_pending = true;
        info!(
            "Display helper: validating recent disconnected APPLY after {delay}ms before deciding whether a repair is needed."
        );
        self.transition(State::Verification, Action::Apply, None);
        let topology = if is_exclusive_request(&self.current_request)
            || self.transient_disconnect_rollback_verification
        {
            self.transient_disconnect_topology
                .clone()
                .or_else(|| self.current_request.topology.clone())
        } else {
            None
        };
        let target = if self.transient_disconnect_rollback_verification {
            None
        } else {
            self.resolved_target.clone()
        };
        self.dispatch_verification(
            self.get_transient_disconnect_verification_request(),
            topology,
            target,
            Duration::from_millis(delay),
            VerificationPurpose::TransientDisconnect,
        );
        true
    }

    fn dispatch_transient_disconnect_final_verification(&mut self) {
        self.transient_disconnect_check_pending = true;
        self.transient_disconnect_final_check_pending = true;
        self.transition(State::Verification, Action::Apply, None);
        let topology = self
            .transient_disconnect_topology
            .clone()
            .or_else(|| self.current_request.topology.clone());
        let target = if self.transient_disconnect_rollback_verification {
            None
        } else {
            self.resolved_target.clone()
        };
        self.dispatch_verification(
            self.get_transient_disconnect_verification_request(),
            topology,
            target,
            Duration::ZERO,
            VerificationPurpose::TransientDisconnectFinal,
        );
    }

    /// Remaining delayed checks are cancelled so their old samples can't race the repair
    fn dispatch_transient_disconnect_repair(&mut self) {
        self.cancel_operations();
        self.transient_disconnect_check_pending = false;
        self.transient_disconnect_repair_in_flight = true;
        warn!("Display helper: recent disconnected APPLY did not stick; repairing now.");
        self.transition(
            State::InProgress,
            Action::Apply,
            Some(ApplyStatus::VerificationFailed),
        );
        self.dispatch_settings_only_repair();
    }

    fn dispatch_exclusive_topology_rollback(&mut self) {
        if !is_exclusive_request(&self.current_request)
            || self
                .current_request
                .exclusive_pre_apply_topology
                .as_ref()
                .is_none_or(Vec::is_empty)
        {
            return;
        }
        let mut rollback = self.current_request.clone();
        rollback.settings_only_repair = false;
        rollback.exclusive_topology_rollback_only = true;
        self.transition(
            State::InProgress,
            Action::Apply,
            Some(ApplyStatus::VerificationFailed),
        );
        self.dispatch_apply_worker(rollback, Duration::ZERO);
    }

    fn dispatch_settings_only_repair(&mut self) {
        let mut repair = self.current_request.clone();
        repair.settings_only_repair = true;
        repair.repair_target = self.resolved_target.clone();
        self.dispatch_apply_worker(repair, Duration::ZERO);
    }

    fn dispatch_apply_worker(&mut self, request: ApplyRequest, delay: Duration) {
        let token = self.ports.cancellation.get_token();
        let generation = token.get_generation();
        let queue = self.ports.queue.clone();
        self.ports
            .dispatcher
            .dispatch_apply(request, token, delay, move |outcome| {
                queue.push(Message::ApplyCompleted {
                    outcome: Box::new(outcome),
                    generation,
                });
            });
        self.active_worker = Some((WorkerKind::Apply, generation));
    }

    fn dispatch_verification(
        &self,
        request: ApplyRequest,
        topology: Option<Vec<Vec<String>>>,
        target: Option<ResolvedTarget>,
        delay: Duration,
        purpose: VerificationPurpose,
    ) {
        let token = self.ports.cancellation.get_token();
        let generation = token.get_generation();
        let queue = self.ports.queue.clone();
        self.ports.dispatcher.dispatch_verification(
            request,
            topology,
            target,
            token,
            delay,
            move |success| {
                queue.push(Message::VerificationCompleted {
                    success,
                    purpose,
                    generation,
                });
            },
        );
    }

    fn dispatch_recovery(&self, delay: Duration) -> u64 {
        let token = self.ports.cancellation.get_token();
        let generation = token.get_generation();
        let queue = self.ports.queue.clone();
        self.ports
            .dispatcher
            .dispatch_recovery(token, delay, move |outcome| {
                queue.push(Message::RecoveryCompleted {
                    outcome: Box::new(outcome),
                    generation,
                });
            });
        generation
    }

    fn dispatch_recovery_validation(&self, snapshot: display::types::Snapshot) {
        let token = self.ports.cancellation.get_token();
        let generation = token.get_generation();
        let queue = self.ports.queue.clone();
        self.ports
            .dispatcher
            .dispatch_recovery_validation(snapshot, token, move |success| {
                queue.push(Message::RecoveryValidationCompleted {
                    success,
                    generation,
                });
            });
    }

    fn dispatch_reset_staged_apply_state(&self) {
        let generation = self.get_generation();
        let queue = self.ports.queue.clone();
        self.ports.dispatcher.dispatch_reset(move |success| {
            queue.push(Message::ResetCompleted {
                success,
                generation,
            });
        });
    }

    fn owns_active_worker(&self, kind: WorkerKind, generation: u64) -> bool {
        self.active_worker == Some((kind, generation))
    }

    fn refresh_targets_active_request(&self, device_id: &str) -> bool {
        self.current_request
            .configuration
            .as_ref()
            .is_some_and(|config| {
                config.device_id.eq_ignore_ascii_case(device_id)
                    || (config.device_id.is_empty()
                        && self.resolved_target.as_ref().is_some_and(|t| {
                            t.duplicate_device_ids
                                .iter()
                                .any(|id| id.eq_ignore_ascii_case(device_id))
                        }))
            })
    }

    fn consume_virtual_identity_discovery(&mut self) -> bool {
        if self.virtual_identity_discoveries_remaining == 0 {
            return false;
        }
        self.virtual_identity_discoveries_remaining -= 1;
        true
    }

    fn consume_virtual_identity_repair(&mut self) -> bool {
        if self.virtual_identity_repairs_remaining == 0 {
            return false;
        }
        self.virtual_identity_repairs_remaining -= 1;
        true
    }

    /// The active worker owns the recovery boundary, so anything that can replace or destroy its
    /// state waits for its completion
    fn queue_after_active_mutation(&mut self, command: Deferred, label: &str, cancel: bool) {
        if cancel {
            self.cancel_operations();
        }
        self.enqueue_deferred(command, label);
    }

    /// Only the newest APPLY, REVERT or DISARM survives; RESET stays an ordered barrier
    fn enqueue_deferred(&mut self, command: Deferred, label: &str) {
        if matches!(command, Deferred::Repair { .. }) {
            // Autonomous observations never overwrite a waiting client command
            let explicit_waiting = self.deferred_commands.iter().any(|q| {
                matches!(
                    q,
                    Deferred::Apply(..) | Deferred::Revert(_) | Deferred::Disarm { .. }
                )
            });
            if explicit_waiting {
                debug!(
                    "Display helper: dropping {label} because an explicit session intent is already queued."
                );
                return;
            }
            self.deferred_commands
                .retain(|q| !matches!(q, Deferred::Repair { .. }));
        } else if !matches!(command, Deferred::Reset { .. }) {
            let before = self.deferred_commands.len();
            self.deferred_commands
                .retain(|q| matches!(q, Deferred::Reset { .. }));
            if self.deferred_commands.len() != before {
                debug!("Display helper: superseded an older deferred session intent with {label}.");
            }
        }
        self.deferred_commands.push_back(command);
        info!("Display helper: queuing {label} behind the active display-mutation/reset barrier.");
    }

    /// A newer session start already waiting, which autonomous recovery must not coalesce away
    fn has_deferred_apply_intent(&self) -> bool {
        self.deferred_commands.iter().any(|command| match command {
            Deferred::Apply(_, epoch) | Deferred::Repair { epoch, .. } => {
                !self.is_stale_connection(*epoch)
            }
            _ => false,
        })
    }

    fn drain_deferred_commands(&mut self) {
        while self.active_worker.is_none() && !self.staged_state_reset_pending {
            let Some(command) = self.deferred_commands.pop_front() else {
                break;
            };
            match command {
                Deferred::Apply(request, epoch) => self.handle_apply(*request, epoch),
                Deferred::Repair {
                    resolved_device_id,
                    epoch,
                } => self.handle_virtual_display_repair(resolved_device_id, epoch),
                Deferred::Revert(revert) => self.handle_revert(revert),
                Deferred::Disarm { epoch, force } => self.handle_disarm(epoch, force),
                Deferred::Reset { epoch } => self.handle_reset(epoch),
            }
        }
    }

    fn begin_staged_state_reset(&mut self) {
        if self.staged_state_reset_pending {
            return;
        }
        self.staged_state_reset_pending = true;
        self.dispatch_reset_staged_apply_state();
    }

    fn retain_recovery_after_display_mutation(&mut self, outcome: &ApplyOutcome) {
        if outcome.durable_recovery_armed {
            self.restore_task_created = true;
        }
        self.activate_recovery_lease();
        if !self.restore_task_created && !outcome.durable_recovery_attempted {
            self.restore_task_created = self.create_restore_task();
            if !self.restore_task_created {
                warn!(
                    "Display helper v2: unable to arm a durable restore task after display mutation."
                );
            }
        }
    }

    /// A cancelled recovery can't tell which stage it reached, so the lease stays
    fn retain_recovery_after_cancelled_recovery(&mut self) {
        self.recovery_armed = true;
        self.display_changes_pending_recovery = true;
        self.unconfirmed_cancelled_mutation = true;
        self.ports.heartbeat.arm();
    }

    fn reset_uncommitted_staged_state_if_needed(&mut self) {
        if !self.staged_state_prepared
            || self.recovery_lease_before_apply
            || self.recovery_armed
            || self.unconfirmed_cancelled_mutation
        {
            return;
        }
        if self.restore_task_created {
            self.ports.task.delete();
            self.restore_task_created = false;
        }
        self.begin_staged_state_reset();
    }

    /// The rollback restored a desktop the replacement configuration no longer describes, so only
    /// the exact topology is checked
    fn get_transient_disconnect_verification_request(&self) -> ApplyRequest {
        let mut request = self.current_request.clone();
        if self.transient_disconnect_rollback_verification {
            request.configuration = None;
            request.virtual_layout = None;
            request.settings_only_repair = false;
            request.repair_target = None;
            request.exclusive_pre_apply_topology = None;
            request.exclusive_topology_rollback_only = false;
        }
        request
    }

    fn retarget_virtual_display_device_id(&mut self, resolved: &str) {
        let request = &mut self.current_request;
        let Some(config) = request
            .configuration
            .as_mut()
            .filter(|_| request.virtual_layout.is_some())
        else {
            return;
        };
        if resolved.is_empty() {
            return;
        }
        let previous = config.device_id.clone();
        if !previous.is_empty() && previous.eq_ignore_ascii_case(resolved) {
            return;
        }
        info!(
            "Display helper: retargeting virtual display device_id from '{}' to '{resolved}' for monitoring re-apply.",
            if previous.is_empty() {
                "(empty)"
            } else {
                &previous
            }
        );
        config.device_id = resolved.to_owned();
        if previous.is_empty() {
            return;
        }
        for id in request.topology.iter_mut().flatten().flatten() {
            if id.eq_ignore_ascii_case(&previous) {
                *id = resolved.to_owned();
            }
        }
        for (id, _) in &mut request.monitor_positions {
            if id.eq_ignore_ascii_case(&previous) {
                *id = resolved.to_owned();
            }
        }
    }

    pub fn requires_disconnect_recovery(&self) -> bool {
        self.recovery_armed
            || self.display_changes_pending_recovery
            || self.is_apply_in_flight()
            || self.is_restore_pending()
    }

    /// Only post-apply startup churn gets the grace; explicit restores and sessions that opted out
    /// of restore-on-disconnect don't
    fn should_defer_disconnect_recovery(&self) -> bool {
        if self.explicit_recovery_required
            || !self
                .ports
                .core
                .state
                .restore_on_disconnect
                .load(Ordering::Acquire)
        {
            return false;
        }
        self.last_apply_started
            .is_some_and(|started| started.elapsed() <= Duration::from_secs(5))
    }

    /// Starts the bounded verify-before-repair work for a disconnect right after APPLY; true when
    /// restore recovery is deferred
    pub fn begin_transient_disconnect_settlement(&mut self) -> bool {
        // Idempotent once claimed, even if the window expires during a rollback
        if self.transient_disconnect_settlement_requested {
            return true;
        }
        if !self.should_defer_disconnect_recovery() || self.current_request.configuration.is_none()
        {
            return false;
        }
        self.transient_disconnect_settlement_requested = true;
        if is_exclusive_request(&self.current_request)
            && let Some(topology) = self
                .current_request
                .topology
                .clone()
                .filter(|t| !t.is_empty())
        {
            self.transient_disconnect_topology = Some(topology);
        }
        // Cancelling a live APPLY would lose its authoritative completion
        if self.active_worker.is_none() {
            self.prepare_transient_disconnect_settlement();
        }
        if self.staged_state_reset_pending {
            self.defer_transient_disconnect_settlement_for_staged_reset();
            return true;
        }
        if self.active_worker.is_some()
            || (!self.session_was_verified && self.state == State::Verification)
        {
            return true;
        }
        self.dispatch_next_transient_disconnect_verification()
    }

    pub fn handle_message(&mut self, message: Message) {
        match message {
            Message::Apply { request, epoch, .. } => self.handle_apply(*request, epoch),
            Message::Revert(revert) => self.handle_revert(revert),
            Message::Disarm { epoch, force, .. } => self.handle_disarm(epoch, force),
            Message::ExportGolden { payload, epoch, .. } => {
                self.handle_export_golden(payload, epoch)
            }
            Message::SnapshotCurrent {
                payload,
                epoch,
                request_id,
                ..
            } => self.handle_snapshot_current(payload, epoch, request_id),
            Message::RefreshRate {
                device_id,
                numerator,
                denominator,
                epoch,
                request_id,
                ..
            } => self.handle_refresh_rate(device_id, numerator, denominator, epoch, request_id),
            Message::Reset { epoch, .. } => self.handle_reset(epoch),
            Message::Stop { epoch, .. } => self.handle_stop(epoch),
            Message::RecoveryStatus {
                ticket,
                generation,
                epoch,
                park,
            } => self.handle_recovery_status(ticket, generation, epoch, park),
            Message::ApplyCompleted {
                outcome,
                generation,
            } => self.handle_apply_completed(*outcome, generation),
            Message::VerificationCompleted {
                success,
                purpose,
                generation,
            } => self.handle_verification_completed(success, purpose, generation),
            Message::ResetCompleted {
                success,
                generation,
            } => self.handle_reset_completed(success, generation),
            Message::RefreshRateCompleted {
                success,
                device_id,
                numerator,
                denominator,
                generation,
                epoch,
                request_id,
            } => self.handle_refresh_rate_completed(
                success,
                &device_id,
                (numerator, denominator),
                generation,
                epoch,
                request_id,
            ),
            Message::RecoveryCompleted {
                outcome,
                generation,
            } => self.handle_recovery_completed(*outcome, generation),
            Message::RecoveryValidationCompleted {
                success,
                generation,
            } => self.handle_recovery_validation_completed(success, generation),
            Message::DisplayEvent {
                event,
                generation,
                epoch,
            } => self.handle_display_event(event, generation, epoch),
        }
        self.notify_recovery_status();
    }

    fn get_live_epoch(&self) -> u64 {
        self.ports.connection_epoch.load(Ordering::Acquire)
    }

    /// Failed is only a hint; a requested park ACK confirms quiescence. Restored is terminal and is
    /// published before exit retires its generation.
    fn notify_recovery_status(&mut self) {
        let ticket = self.recovery_ticket.ticket;
        if ticket == 0 {
            return;
        }
        let epoch = self.get_live_epoch();
        let busy = self.active_worker.is_some()
            || self.staged_state_reset_pending
            || !self.deferred_commands.is_empty();
        let (generation, ticket_epoch) =
            (self.recovery_ticket.generation, self.recovery_ticket.epoch);
        let current_generation = self.get_generation();
        let status = self.recovery_ticket.query(
            ticket,
            generation,
            ticket_epoch,
            current_generation,
            epoch,
            busy,
            false,
        );
        let event = self.recovery_ticket.get_event_revision();
        let notification = (ticket, status, event, epoch);
        if self.last_recovery_notification == Some(notification) {
            return;
        }
        self.last_recovery_notification = Some(notification);
        self.send_recovery_status(ticket, status, event, false, epoch);
    }

    fn send_recovery_status(
        &self,
        ticket: u64,
        status: RecoveryStatus,
        event: u64,
        parked: bool,
        epoch: u64,
    ) {
        let mut payload = Vec::with_capacity(18);
        append_u64(&mut payload, ticket);
        payload.push(status as u8);
        append_u64(&mut payload, event);
        payload.push(u8::from(parked));
        (self.ports.reply)(epoch, RECOVERY_STATUS_RESULT, payload);
    }
}

impl StateMachine {
    fn handle_apply(&mut self, request: ApplyRequest, epoch: u64) {
        if self.is_stale_connection(epoch) {
            debug!("Display helper: ignoring APPLY from a retired IPC connection.");
            return;
        }
        if let Some(reactivation_of) = request.reactivation_of {
            let current = &self.current_request;
            let admitted = self.state == State::VirtualDisplayMonitoring
                && self.session_was_verified
                && self.recovery_armed
                && !self.explicit_recovery_required
                && self.active_worker.is_none()
                && !self.staged_state_reset_pending
                && self.deferred_commands.is_empty()
                && current.virtual_layout.is_some()
                && current.request_id != 0
                && reactivation_of == current.request_id
                && epoch == self.current_connection_epoch
                && match (&current.configuration, &request.configuration) {
                    (Some(current), Some(config)) => {
                        !config.device_id.is_empty()
                            && config.device_id.eq_ignore_ascii_case(&current.device_id)
                    }
                    _ => false,
                };
            if !admitted {
                self.send_apply_result_to(ApplyStatus::Retryable, epoch, request.request_id);
                return;
            }
            let mut repair = self.current_request.clone();
            repair.reactivation_only = true;
            repair.deadline = request.deadline;
            self.active_reactivation = Some((request.request_id, epoch));
            self.dispatch_apply_worker(repair, Duration::ZERO);
            return;
        }
        self.recovery_ticket.supersede();
        self.deferred_recovery_display_event = None;
        self.recovery_baseline_present_devices = None;
        // Latched at ingress, so a heartbeat can't replace this deferred session start
        self.explicit_recovery_required = false;
        self.reset_transient_disconnect_settlement();
        if self.active_worker.is_some() {
            // Cancelling here could strand the state machine if the deferred command is retired
            self.queue_after_active_mutation(
                Deferred::Apply(Box::new(request), epoch),
                "APPLY",
                false,
            );
            return;
        }
        if self.staged_state_reset_pending {
            self.enqueue_deferred(Deferred::Apply(Box::new(request), epoch), "APPLY");
            return;
        }
        self.deferred_apply_completion = None;
        self.virtual_identity_discoveries_remaining = MAX_VIRTUAL_IDENTITY_DISCOVERIES;
        self.virtual_identity_repairs_remaining = MAX_VIRTUAL_IDENTITY_REPAIRS;
        info!(
            "Display helper: received Apply command{}, prefer_golden_first={}{}",
            if request.configuration.is_some() {
                " with configuration"
            } else {
                " without configuration"
            },
            request.prefer_golden_first,
            request
                .virtual_layout
                .as_ref()
                .map(|l| format!(", virtual_layout={l}"))
                .unwrap_or_default()
        );
        // A new APPLY supersedes a pending restore without restarting the helper
        self.recovery_lease_before_apply =
            self.recovery_armed || self.display_changes_pending_recovery;
        self.cancel_operations();
        self.scheduler.disarm();
        self.ports.core.state.reset_request_progress();
        self.ports.heartbeat.arm();
        self.virtual_hdr_fallback_attempted = false;
        self.apply_result_sent = false;
        self.verification_result_sent = false;
        self.session_was_verified = false;
        self.current_request = request;
        self.current_connection_epoch = epoch;
        self.resolved_target = None;
        self.verification_reapply_available = false;
        self.baseline_topology_repair_available = false;
        self.baseline_topology_repair_in_flight = false;
        self.observed_absent_baseline_devices.clear();
        self.observed_disabled_baseline_devices.clear();
        self.expected_topology = None;
        if let Some(exclusions) = self.current_request.snapshot_exclusions.clone() {
            self.update_blacklist(&exclusions);
        }
        if self.current_request.configuration.is_none() {
            log::error!("Display helper: rejecting Apply command without a configuration.");
            self.send_apply_result(ApplyStatus::InvalidRequest);
            self.transition(
                State::Waiting,
                Action::Apply,
                Some(ApplyStatus::InvalidRequest),
            );
            return;
        }
        if !ensure_exclusive_topology(&mut self.current_request) {
            log::error!("Display helper: rejecting Exclusive APPLY without a target identity.");
            self.send_apply_result(ApplyStatus::InvalidRequest);
            self.transition(
                State::Waiting,
                Action::Apply,
                Some(ApplyStatus::InvalidRequest),
            );
            return;
        }
        self.baseline_topology_repair_available = self
            .current_request
            .virtual_layout
            .as_deref()
            .is_some_and(|l| !l.eq_ignore_ascii_case("exclusive"));
        self.last_apply_started = Some(Instant::now());
        // A REVERT queued behind the worker must see the new policy
        self.apply_recovery_policy_from_current_request();
        // One repair inside the capture gate; no post-start staircase that would modeset after
        // capture began
        self.verification_reapply_available = true;
        // The fire-and-forget SNAPSHOT_CURRENT can be lost, which would leave REVERT nothing
        if !self.ports.core.storage.exists(crate::codec::Tier::Current) {
            warn!(
                "Display helper: no session baseline present at APPLY; capturing pre-apply baseline now."
            );
            if !self.ports.core.capture_filtered_and_save(
                crate::codec::Tier::Current,
                &self.get_exclusions(),
                "pre-apply baseline",
            ) {
                warn!(
                    "Display helper: pre-apply baseline capture failed; REVERT may have nothing to restore."
                );
            }
        }
        self.transition(State::InProgress, Action::Apply, None);
        self.dispatch_apply_worker(self.current_request.clone(), Duration::ZERO);
    }

    fn handle_virtual_display_repair(&mut self, event_device_id: String, epoch: u64) {
        if self.is_stale_connection(epoch) {
            debug!(
                "Display helper: dropping virtual-display repair owned by a retired connection."
            );
            return;
        }
        let Some(current_id) = self
            .current_request
            .configuration
            .as_ref()
            .map(|c| c.device_id.clone())
        else {
            return;
        };
        if self.current_request.virtual_layout.is_none() {
            return;
        }
        if self.virtual_identity_repairs_remaining == 0 {
            warn!(
                "Display helper: dropping queued virtual-display repair because this session exhausted its bounded identity-repair allowance."
            );
            return;
        }
        // The identity can change again while the repair waits, so it's observed again here
        let resolved = self.ports.virtual_display.get_device_id();
        if resolved.is_empty() {
            debug!(
                "Display helper: dropping queued virtual-display repair because identity is unavailable at dispatch."
            );
            return;
        }
        if current_id.eq_ignore_ascii_case(&resolved) {
            debug!(
                "Display helper: dropping queued virtual-display repair because the current identity is healthy again."
            );
            return;
        }
        if !event_device_id.eq_ignore_ascii_case(&resolved) {
            info!(
                "Display helper: queued virtual-display identity changed again before dispatch; using the latest stable id."
            );
        }
        if !self.consume_virtual_identity_repair() {
            warn!(
                "Display helper: dropping queued virtual-display repair because this session exhausted its bounded identity-repair allowance."
            );
            return;
        }
        // Maintenance of the owned session keeps its result flags and request ID
        self.deferred_apply_completion = None;
        if self.session_was_verified && is_exclusive_request(&self.current_request) {
            self.current_request.exclusive_pre_apply_topology = None;
        }
        self.retarget_virtual_display_device_id(&resolved);
        self.verification_reapply_available = true;
        self.transition(State::InProgress, Action::Apply, None);
        self.dispatch_apply_worker(self.current_request.clone(), Duration::ZERO);
    }

    fn handle_revert(&mut self, mut command: RevertCommand) {
        if self.is_stale_connection(command.epoch) {
            if self.get_live_epoch() != command.epoch + 1 {
                debug!("Display helper: ignoring REVERT from a retired IPC connection.");
                return;
            }
            // The server left right after asking and none replaced it
            command.epoch = 0;
        }
        let generation = self.get_generation();
        if command.restore_ticket != 0
            && self.recovery_ticket.ticket == command.restore_ticket
            && self.recovery_ticket.epoch == command.epoch
        {
            self.recovery_ticket.restart(generation, command.epoch);
        } else {
            self.recovery_ticket
                .begin(command.restore_ticket, generation, command.epoch);
        }
        // Latched at ingress so a later heartbeat can't coalesce a user restore away
        if !command.from_disconnect {
            self.explicit_recovery_required = true;
            self.reset_transient_disconnect_settlement();
        }
        if command.from_disconnect && self.is_recovery_worker_in_progress() {
            // A repeated disconnect report keeps the live worker and its grace window
            debug!("Display helper: joining existing disconnect recovery.");
            return;
        }
        if self.active_worker.is_some() {
            self.queue_after_active_mutation(Deferred::Revert(command), "REVERT", true);
            return;
        }
        if self.staged_state_reset_pending {
            self.enqueue_deferred(Deferred::Revert(command), "REVERT");
            return;
        }
        self.deferred_apply_completion = None;
        self.baseline_topology_repair_available = false;
        self.baseline_topology_repair_in_flight = false;
        self.observed_absent_baseline_devices.clear();
        self.observed_disabled_baseline_devices.clear();
        self.expected_topology = None;
        // A pause-retained stream keeps its display state
        if command.from_disconnect
            && !self.explicit_recovery_required
            && !self
                .ports
                .core
                .state
                .restore_on_disconnect
                .load(Ordering::Acquire)
            && !self.is_recovery_worker_in_progress()
        {
            info!("Display helper: disconnect with restore-on-disconnect disabled; not restoring.");
            self.cancel_operations();
            self.clear_recovery_state(true);
            self.verification_reapply_available = false;
            self.transition(State::Waiting, Action::Disarm, None);
            return;
        }
        // Exiting keeps --restore boot tasks from hanging
        let storage = &self.ports.core.storage;
        if [
            crate::codec::Tier::Current,
            crate::codec::Tier::Previous,
            crate::codec::Tier::Golden,
        ]
        .iter()
        .all(|tier| !storage.exists(*tier))
        {
            info!("Restore: no session/previous or golden snapshot present; nothing to restore.");
            self.cancel_operations();
            self.clear_recovery_state(true);
            (self.ports.exit)(0);
            return;
        }
        info!(
            "Display helper: received Revert command, initiating recovery{}",
            if command.prefer_golden_if_current_missing {
                " (prefer golden if current missing)."
            } else {
                "."
            }
        );
        let state = &self.ports.core.state;
        state
            .prefer_golden_if_current_missing
            .store(command.prefer_golden_if_current_missing, Ordering::Release);
        if let Some(golden) = command.always_restore_from_golden {
            state
                .always_restore_from_golden
                .store(golden, Ordering::Release);
        }
        self.ports.core.golden_health.reset_request_tracking();
        self.cancel_operations();
        self.recovery_armed = true;
        self.display_changes_pending_recovery = true;
        // The restore scheduler owns boot and disconnect restores, not heartbeats
        self.ports.heartbeat.disarm();
        self.verification_reapply_available = false;
        // A short grace lets the server start a new session and DISARM instead of thrashing
        let grace = if command.immediate {
            Duration::ZERO
        } else {
            Duration::from_secs(5)
        };
        self.scheduler.arm_primary(Instant::now(), grace);
        self.start_recovery(grace, Action::Revert);
    }

    fn handle_disarm(&mut self, epoch: u64, force: bool) {
        if self.is_stale_connection(epoch) {
            debug!("Display helper: ignoring DISARM from a retired IPC connection.");
            return;
        }
        self.recovery_ticket.supersede();
        // Checked before the fence: a cancelled recovery would otherwise strand the state machine
        if !force
            && self.is_restore_pending()
            && self
                .ports
                .core
                .state
                .restore_attempted_unconfirmed
                .load(Ordering::Acquire)
        {
            info!(
                "DISARM command ignored because an unconfirmed restore attempt is still pending."
            );
            return;
        }
        self.explicit_recovery_required = false;
        self.reset_transient_disconnect_settlement();
        if self.staged_state_reset_pending {
            self.enqueue_deferred(Deferred::Disarm { epoch, force }, "DISARM");
            return;
        }
        if self.active_worker.is_some() {
            self.scheduler.disarm();
            self.queue_after_active_mutation(Deferred::Disarm { epoch, force }, "DISARM", true);
            return;
        }
        self.deferred_apply_completion = None;
        self.baseline_topology_repair_available = false;
        self.baseline_topology_repair_in_flight = false;
        self.observed_absent_baseline_devices.clear();
        self.observed_disabled_baseline_devices.clear();
        self.expected_topology = None;
        info!("Display helper: received Disarm command, resetting state");
        self.cancel_operations();
        if self.unconfirmed_cancelled_mutation {
            warn!(
                "Display helper: keeping recovery guard after DISARM because a cancelled APPLY may have changed the desktop."
            );
        } else {
            self.clear_recovery_state(true);
        }
        self.apply_result_sent = false;
        self.verification_result_sent = false;
        self.session_was_verified = false;
        self.last_apply_started = None;
        if !self.unconfirmed_cancelled_mutation {
            self.restore_task_created = false;
        }
        self.resolved_target = None;
        self.verification_reapply_available = false;
        self.transition(State::Waiting, Action::Disarm, None);
    }

    fn handle_export_golden(&mut self, payload: SnapshotPayload, epoch: u64) {
        if self.is_stale_connection(epoch) {
            debug!("Display helper: ignoring EXPORT_GOLDEN from a retired IPC connection.");
            return;
        }
        if self.is_apply_in_flight() || self.is_restore_pending() {
            info!("Skipping golden snapshot export while display state is changing.");
            return;
        }
        if payload.update_exclusions || !payload.exclude_devices.is_empty() {
            self.update_blacklist(&payload.exclude_devices);
        }
        let saved = self.ports.core.capture_filtered_and_save(
            crate::codec::Tier::Golden,
            &self.get_exclusions(),
            "export-golden",
        );
        if saved {
            self.ports
                .core
                .golden_health
                .clear_status("snapshot exported");
        }
        info!("Export golden restore snapshot result={saved}");
    }

    fn handle_snapshot_current(&mut self, payload: SnapshotPayload, epoch: u64, request_id: u64) {
        if self.is_stale_connection(epoch) {
            debug!("Display helper: ignoring SNAPSHOT_CURRENT from a retired IPC connection.");
            return;
        }
        // The capture would hold the un-restored state
        if self.is_restore_pending() || self.is_apply_in_flight() {
            info!("Skipping current session snapshot refresh while display state is changing.");
            self.send_snapshot_result(false, epoch, request_id);
            return;
        }
        if payload.update_exclusions || !payload.exclude_devices.is_empty() {
            self.update_blacklist(&payload.exclude_devices);
        }
        let saved = self
            .ports
            .core
            .refresh_current_preserving_previous(&self.get_exclusions());
        self.send_snapshot_result(saved, epoch, request_id);
    }

    fn handle_refresh_rate(
        &mut self,
        device_id: String,
        numerator: u32,
        denominator: u32,
        epoch: u64,
        request_id: u64,
    ) {
        if self.is_stale_connection(epoch) {
            debug!("Display helper: ignoring refresh-rate request from a retired IPC connection.");
            return;
        }
        if device_id.is_empty() || numerator == 0 || denominator == 0 {
            self.send_refresh_rate_result(false, epoch, request_id);
            return;
        }
        if self.current_request.configuration.is_some()
            && !self.refresh_targets_active_request(&device_id)
        {
            debug!(
                "Display helper: rejecting refresh-rate mutation outside the active request's target scope."
            );
            self.send_refresh_rate_result(false, epoch, request_id);
            return;
        }
        // The caller retries once the owning mutation settles
        if self.is_apply_in_flight() || self.is_restore_pending() {
            self.send_refresh_rate_result(false, epoch, request_id);
            return;
        }
        let token = self.ports.cancellation.get_token();
        let generation = token.get_generation();
        let queue = self.ports.queue.clone();
        let id = device_id.clone();
        self.ports.dispatcher.dispatch_refresh_rate(
            device_id,
            numerator,
            denominator,
            token,
            move |success| {
                queue.push(Message::RefreshRateCompleted {
                    success,
                    device_id: id,
                    numerator,
                    denominator,
                    generation,
                    epoch,
                    request_id,
                });
            },
        );
        self.active_worker = Some((WorkerKind::RefreshRate, generation));
    }

    /// Only the settings manager's persistence: serialized behind a mutation without cancelling it
    /// or the session's recovery lease
    fn handle_reset(&mut self, epoch: u64) {
        if self.is_stale_connection(epoch) {
            debug!("Display helper: ignoring RESET from a retired IPC connection.");
            return;
        }
        self.recovery_ticket.supersede();
        if self.staged_state_reset_pending {
            self.enqueue_deferred(Deferred::Reset { epoch }, "RESET");
            return;
        }
        if self.active_worker.is_some() {
            self.queue_after_active_mutation(Deferred::Reset { epoch }, "RESET", false);
            return;
        }
        self.defer_transient_disconnect_settlement_for_staged_reset();
        info!("Display helper: received RESET command; resetting staged settings persistence.");
        self.begin_staged_state_reset();
    }

    fn handle_stop(&mut self, epoch: u64) {
        if self.is_stale_connection(epoch) {
            return;
        }
        info!("Display helper: received STOP command, exiting gracefully.");
        (self.ports.exit)(0);
    }
}

impl StateMachine {
    fn handle_recovery_status(&mut self, ticket: u64, generation: u64, epoch: u64, park: bool) {
        let current_epoch = self.get_live_epoch();
        let queued = self.staged_state_reset_pending || !self.deferred_commands.is_empty();
        let busy = queued || self.active_worker.is_some();
        let current_generation = self.get_generation();
        let mut result = self.recovery_ticket.query(
            ticket,
            generation,
            epoch,
            current_generation,
            current_epoch,
            busy,
            false,
        );
        // Proves only that the controller is alive, without touching backoff or grace
        if ticket != 0 && !self.is_stale_connection(epoch) {
            self.ports.heartbeat.record_liveness_ping();
        }
        if park
            && result == RecoveryStatus::Failed
            && !queued
            && self.active_worker.is_none()
            && self.state == State::EventLoop
        {
            // Once parked, timers and events can't dispatch a retry
            result = self.recovery_ticket.query(
                ticket,
                generation,
                epoch,
                current_generation,
                current_epoch,
                false,
                true,
            );
            if result == RecoveryStatus::Failed && self.recovery_ticket.parked {
                self.scheduler.disarm();
                self.deferred_recovery_display_event = None;
            }
        } else if park && result == RecoveryStatus::Failed {
            // Failure is actionable only once this query parked the idle retry source
            result = RecoveryStatus::Active;
        }
        let parked_ack = park
            && result == RecoveryStatus::Failed
            && self.recovery_ticket.ticket == ticket
            && self.recovery_ticket.generation == current_generation
            && self.recovery_ticket.epoch == current_epoch
            && self.recovery_ticket.parked;
        self.send_recovery_status(
            ticket,
            result,
            self.recovery_ticket.get_event_revision(),
            parked_ack,
            epoch,
        );
    }

    fn handle_apply_completed(&mut self, outcome: ApplyOutcome, generation: u64) {
        let owns_worker = self.owns_active_worker(WorkerKind::Apply, generation);
        if owns_worker {
            // A cancelled worker's completion still says whether Windows was touched
            self.active_worker = None;
            self.staged_state_prepared |= outcome.staged_state_prepared;
        }
        if self.is_stale(generation) {
            if owns_worker {
                self.active_reactivation = None;
                if outcome.display_may_have_changed {
                    self.retain_recovery_after_display_mutation(&outcome);
                    self.unconfirmed_cancelled_mutation = true;
                    self.ports.heartbeat.arm();
                    warn!(
                        "Display helper: cancelled APPLY had entered a display mutation; preserving recovery state."
                    );
                } else {
                    if outcome.durable_recovery_armed {
                        // The queued command decides whether this guard is reused or removed
                        self.restore_task_created = true;
                    }
                    self.reset_uncommitted_staged_state_if_needed();
                }
                self.drain_deferred_commands();
            }
            return;
        }
        if !owns_worker {
            debug!("Display helper: ignoring APPLY completion without an active worker fence.");
            return;
        }
        if let Some((request_id, epoch)) = self.active_reactivation.take() {
            let status = if self.has_deferred_apply_intent() || self.is_stale_connection(epoch) {
                ApplyStatus::Retryable
            } else {
                outcome.status
            };
            self.send_apply_result_to(status, epoch, request_id);
            let mut payload = vec![u8::from(status == ApplyStatus::Ok)];
            append_u64(&mut payload, request_id);
            (self.ports.reply)(epoch, VERIFICATION_RESULT, payload);
            self.drain_deferred_commands();
            return;
        }
        self.finish_apply_completed(outcome, generation);
    }

    /// Resumes the disconnect checks after a mutation; true when one was dispatched
    fn resume_transient_disconnect_checks(&mut self) -> bool {
        self.transient_disconnect_repair_in_flight = false;
        self.drain_deferred_commands();
        if !self.transient_disconnect_settlement_requested || self.active_worker.is_some() {
            return true;
        }
        if self.staged_state_reset_pending {
            self.defer_transient_disconnect_settlement_for_staged_reset();
            return true;
        }
        self.dispatch_next_transient_disconnect_verification()
    }

    fn finish_apply_completed(&mut self, outcome: ApplyOutcome, generation: u64) {
        let baseline_repair = std::mem::take(&mut self.baseline_topology_repair_in_flight);
        if !baseline_repair || outcome.resolved_target.is_some() {
            self.resolved_target = outcome.resolved_target.clone();
        }
        let pre_apply = outcome
            .exclusive_pre_apply_topology
            .clone()
            .filter(|t| !t.is_empty());
        if is_exclusive_request(&self.current_request) && pre_apply.is_some() {
            self.current_request.exclusive_pre_apply_topology = pre_apply.clone();
        }
        if outcome.exclusive_rollback_only
            && self.transient_disconnect_settlement_requested
            && pre_apply.is_some()
        {
            self.transient_disconnect_topology = pre_apply;
            self.transient_disconnect_rollback_verification = true;
        }
        let mutated = outcome.status == ApplyStatus::Ok || outcome.display_may_have_changed;
        if mutated {
            self.activate_recovery_lease();
        }
        if outcome.durable_recovery_armed {
            self.restore_task_created = true;
        }
        // Workers attempt the task once at their mutation boundary; never retry it in the gate
        if mutated && !self.restore_task_created && !outcome.durable_recovery_attempted {
            self.restore_task_created = self.create_restore_task();
            if !self.restore_task_created {
                warn!(
                    "Display helper v2: could not arm a durable restore task after display mutation."
                );
            }
        }
        if outcome.exclusive_rollback_only {
            if outcome.status != ApplyStatus::Ok {
                log::error!(
                    "Display helper: Exclusive topology rollback after failed verification was not confirmed."
                );
            }
            self.send_apply_result(ApplyStatus::VerificationFailed);
            if self.apply_result_sent && !self.verification_result_sent {
                self.send_verification_result(false);
            }
            if !self.recovery_armed {
                self.ports.heartbeat.disarm();
            }
            if self.session_was_verified {
                warn!(
                    "Display helper: Exclusive rollback completed after a failed verified-session repair; preserving the live session."
                );
                self.enter_steady_state();
            } else {
                self.transition(
                    State::Waiting,
                    Action::Apply,
                    Some(ApplyStatus::VerificationFailed),
                );
            }
            self.drain_deferred_commands();
            // A queued reconnect gets the first chance to supersede the settlement
            if self.transient_disconnect_settlement_requested && self.active_worker.is_none() {
                if self.staged_state_reset_pending {
                    self.transient_disconnect_deferred_by_staged_reset = true;
                } else if self.transient_disconnect_deferred_final_check {
                    self.transient_disconnect_deferred_final_check = false;
                    self.dispatch_transient_disconnect_final_verification();
                } else {
                    self.prepare_transient_disconnect_settlement();
                    self.dispatch_next_transient_disconnect_verification();
                }
            }
            return;
        }
        if self.has_deferred_apply_intent() {
            info!(
                "Display helper: retiring the completed Apply behind a newer queued display identity without publishing its obsolete result."
            );
            self.deferred_apply_completion = Some((Box::new(outcome.clone()), generation));
            self.drain_deferred_commands();
            if self.active_worker.is_some() || self.staged_state_reset_pending {
                return;
            }
            // The queued intent retired before dispatch, so this completion still owns the state
            self.deferred_apply_completion = None;
            debug!(
                "Display helper: queued Apply intent retired before dispatch; completing the active transaction."
            );
        }
        if baseline_repair && outcome.status != ApplyStatus::Ok {
            self.expected_topology = None;
            warn!(
                "Display helper: bounded physical baseline topology repair failed; preserving the last verified virtual-session topology."
            );
            self.enter_steady_state();
            self.drain_deferred_commands();
            return;
        }
        if outcome.status == ApplyStatus::Ok {
            if self.transient_disconnect_repair_in_flight {
                // The next check waits for its slot after an immediate repair
                if self.resume_transient_disconnect_checks() {
                    return;
                }
                if is_exclusive_request(&self.current_request)
                    && self.current_request.topology.is_some()
                {
                    self.dispatch_transient_disconnect_final_verification();
                    return;
                }
                // Without a response lane the recovered session stays alive
                self.session_was_verified = true;
                self.activate_recovery_lease();
                self.unconfirmed_cancelled_mutation = false;
                self.enter_steady_state();
                self.drain_deferred_commands();
                return;
            }
            self.transition(State::Verification, Action::Apply, Some(outcome.status));
            let topology = if baseline_repair {
                self.expected_topology.clone()
            } else if is_exclusive_request(&self.current_request) {
                self.current_request.topology.clone()
            } else {
                None
            };
            let purpose = if baseline_repair {
                VerificationPurpose::BaselineTopologyRepair
            } else {
                VerificationPurpose::Initial
            };
            self.dispatch_verification(
                self.current_request.clone(),
                topology,
                self.resolved_target.clone(),
                Duration::ZERO,
                purpose,
            );
            // A non-cancelling RESET can run now; verification is read-only
            self.drain_deferred_commands();
            return;
        }
        if self.transient_disconnect_settlement_requested {
            if self.resume_transient_disconnect_checks() {
                return;
            }
            if is_exclusive_request(&self.current_request)
                && self.current_request.topology.is_some()
            {
                self.reset_transient_disconnect_settlement();
                self.session_was_verified = false;
                warn!(
                    "Display helper: Exclusive disconnect repair failed after its bounded checks; beginning recovery."
                );
                if self.recovery_armed {
                    self.start_recovery(Duration::ZERO, Action::Apply);
                    return;
                }
            }
        }
        let hdr_fallback = !self.virtual_hdr_fallback_attempted
            && outcome.virtual_display_requested
            && outcome.status == ApplyStatus::HdrStateFailed
            && self
                .current_request
                .configuration
                .as_ref()
                .is_some_and(|c| c.hdr_state == Some(display::types::HdrState::Enabled));
        if hdr_fallback {
            self.virtual_hdr_fallback_attempted = true;
            if let Some(config) = self.current_request.configuration.as_mut() {
                config.hdr_state = Some(display::types::HdrState::Disabled);
            }
            warn!(
                "Display helper: virtual-display HDR apply failed; applying one SettingsManager-only effective-SDR fallback."
            );
            self.transition(State::InProgress, Action::Apply, Some(outcome.status));
            self.dispatch_settings_only_repair();
            return;
        }
        self.send_apply_result(outcome.status);
        if self.apply_result_sent && !self.verification_result_sent {
            self.send_verification_result(false);
        }
        if !self.recovery_armed {
            self.ports.heartbeat.disarm();
        }
        if !outcome.display_may_have_changed {
            self.reset_uncommitted_staged_state_if_needed();
        }
        // A confirmed session isn't retracted because a later replacement repair failed
        if self.session_was_verified {
            warn!(
                "Display helper: virtual-display replacement repair failed; preserving the live recovery lease."
            );
            self.enter_steady_state();
            self.drain_deferred_commands();
            return;
        }
        self.transition(State::Waiting, Action::Apply, Some(outcome.status));
        self.drain_deferred_commands();
    }
}

impl StateMachine {
    fn mark_session_verified(&mut self) {
        if !self.session_was_verified {
            self.session_was_verified = true;
            self.activate_recovery_lease();
            self.unconfirmed_cancelled_mutation = false;
        }
    }

    fn handle_verification_completed(
        &mut self,
        success: bool,
        purpose: VerificationPurpose,
        generation: u64,
    ) {
        if self.is_stale(generation) {
            return;
        }
        let final_check = purpose == VerificationPurpose::TransientDisconnectFinal;
        let disconnect_check = purpose == VerificationPurpose::TransientDisconnect || final_check;
        let admission_check = purpose == VerificationPurpose::BaselineTopologyReturn;
        let repair_check = purpose == VerificationPurpose::BaselineTopologyRepair;
        if disconnect_check
            && (!self.transient_disconnect_settlement_requested
                || !self.transient_disconnect_check_pending)
        {
            debug!(
                "Display helper: ignoring superseded transient disconnect verification completion."
            );
            return;
        }
        if disconnect_check {
            self.transient_disconnect_check_pending = false;
            self.transient_disconnect_final_check_pending = false;
        }
        if final_check {
            self.reset_transient_disconnect_settlement();
            if success {
                self.mark_session_verified();
                self.enter_steady_state();
            } else {
                self.session_was_verified = false;
                warn!(
                    "Display helper: final Exclusive disconnect check did not confirm the singleton topology; beginning recovery."
                );
                if self.recovery_armed {
                    self.start_recovery(Duration::ZERO, Action::Apply);
                } else {
                    self.transition(
                        State::Waiting,
                        Action::Apply,
                        Some(ApplyStatus::VerificationFailed),
                    );
                }
            }
            return;
        }
        if disconnect_check {
            if success {
                // With the pipe gone this is a local health decision, not a response gate
                self.mark_session_verified();
                self.reset_transient_disconnect_settlement();
                self.enter_steady_state();
            } else if self.transient_disconnect_rollback_verification {
                // Never repair with the identity the rollback retired
                if !self.dispatch_next_transient_disconnect_verification() {
                    self.dispatch_transient_disconnect_final_verification();
                }
            } else if self.current_request.configuration.is_some() {
                self.dispatch_transient_disconnect_repair();
            } else {
                self.reset_transient_disconnect_settlement();
                self.transition(
                    State::Waiting,
                    Action::Apply,
                    Some(ApplyStatus::InvalidRequest),
                );
            }
            return;
        }
        if success {
            if admission_check || repair_check {
                if let Some(topology) = self.expected_topology.take() {
                    self.current_request.topology = Some(topology);
                }
                info!(
                    "Display helper: active physical baseline topology verified; committing it to the live session contract."
                );
                self.enter_steady_state();
                return;
            }
            if !self.verification_result_sent {
                let disconnected = self.transient_disconnect_settlement_requested;
                self.session_was_verified = true;
                self.activate_recovery_lease();
                self.unconfirmed_cancelled_mutation = false;
                // No client could refresh a heartbeat after the pipe broke
                if !disconnected {
                    self.ports.heartbeat.arm();
                }
                self.ports.workarounds.refresh_shell();
                self.send_apply_result(ApplyStatus::Ok);
                self.send_verification_result(true);
            }
            if self.transient_disconnect_settlement_requested
                && self.dispatch_next_transient_disconnect_verification()
            {
                return;
            }
            self.enter_steady_state();
            return;
        }
        if self.transient_disconnect_settlement_requested {
            if self.dispatch_next_transient_disconnect_verification() {
                return;
            }
            if self.session_was_verified {
                self.enter_steady_state();
            } else {
                self.transition(
                    State::Waiting,
                    Action::Apply,
                    Some(ApplyStatus::VerificationFailed),
                );
            }
            return;
        }
        if admission_check {
            warn!(
                "Display helper: active physical baseline topology is not applied; running the admitted full topology repair once."
            );
            self.verification_reapply_available = false;
            self.baseline_topology_repair_in_flight = true;
            self.transition(
                State::InProgress,
                Action::Apply,
                Some(ApplyStatus::VerificationFailed),
            );
            let mut repair = self.current_request.clone();
            repair.topology = self.expected_topology.clone();
            // The transaction adopts the enlarged topology instead of its cached initial state
            repair.refresh_settings_baseline = true;
            self.dispatch_apply_worker(repair, Duration::ZERO);
            return;
        }
        if repair_check {
            self.expected_topology = None;
            warn!(
                "Display helper: bounded physical baseline topology repair did not verify; preserving the exact active virtual session without retrying."
            );
            self.enter_steady_state();
            return;
        }
        if self.dispatch_next_verification_reapply() {
            return;
        }
        if is_exclusive_request(&self.current_request)
            && self.current_request.exclusive_pre_apply_topology.is_some()
        {
            warn!(
                "Display helper: bounded Exclusive verification retry failed; restoring the pre-APPLY topology."
            );
            self.dispatch_exclusive_topology_rollback();
            if self.active_worker.is_some() {
                return;
            }
        }
        if self.session_was_verified {
            warn!(
                "Display helper: virtual-display replacement repair did not verify; keeping the verified session active."
            );
            self.enter_steady_state();
            return;
        }
        self.send_apply_result(ApplyStatus::VerificationFailed);
        if self.apply_result_sent {
            self.send_verification_result(false);
        }
        self.transition(
            State::Waiting,
            Action::Apply,
            Some(ApplyStatus::VerificationFailed),
        );
    }

    fn has_deferred_followup_mutation(&self) -> bool {
        self.deferred_commands
            .iter()
            .any(|c| !matches!(c, Deferred::Reset { .. }))
    }

    /// The backend reset can't be cancelled once dispatched, so its barrier always retires
    fn handle_reset_completed(&mut self, success: bool, generation: u64) {
        let stale = if self.is_stale(generation) {
            " (completion followed a newer cancellation generation)"
        } else {
            ""
        };
        self.staged_state_reset_pending = false;
        if success {
            self.staged_state_prepared = false;
            info!("Display helper: reset staged SettingsManager state result=true{stale}");
        } else {
            warn!("Display helper: reset staged SettingsManager state result=false{stale}");
        }
        if self.exit_after_staged_state_reset && !success {
            // A queued APPLY must not run on stale state; the next connection gets a fresh helper
            self.exit_after_staged_state_reset = false;
            (self.ports.exit)(1);
            return;
        }
        if self.exit_after_staged_state_reset && self.has_deferred_followup_mutation() {
            self.exit_after_staged_state_reset = false;
        }
        self.drain_deferred_commands();
        if self.active_worker.is_none()
            && !self.staged_state_reset_pending
            && let Some((outcome, generation)) = self.deferred_apply_completion.take()
        {
            debug!(
                "Display helper: ordered RESET completed without starting its queued replacement; resuming the authoritative Apply completion."
            );
            self.finish_apply_completed(*outcome, generation);
        }
        if self.exit_after_staged_state_reset && !self.staged_state_reset_pending {
            self.exit_after_staged_state_reset = false;
            self.notify_recovery_status();
            (self.ports.exit)(0);
            return;
        }
        self.resume_transient_disconnect_settlement_after_staged_reset();
    }

    fn handle_refresh_rate_completed(
        &mut self,
        success: bool,
        device_id: &str,
        (numerator, denominator): (u32, u32),
        generation: u64,
        epoch: u64,
        request_id: u64,
    ) {
        let owns_worker = self.owns_active_worker(WorkerKind::RefreshRate, generation);
        if owns_worker {
            self.active_worker = None;
        }
        if self.is_stale(generation) {
            if owns_worker {
                self.drain_deferred_commands();
            }
            return;
        }
        if !owns_worker {
            debug!(
                "Display helper: ignoring refresh-rate completion without an active mutation worker."
            );
            return;
        }
        if self.refresh_targets_active_request(device_id) {
            // A later virtual display recreation keeps the rate the server just confirmed
            if success && let Some(config) = self.current_request.configuration.as_mut() {
                config.refresh_rate = Some(display::types::FloatingPoint::Rational(
                    display::types::Rational::new(numerator, denominator),
                ));
            }
            if self.transient_disconnect_settlement_requested {
                self.prepare_transient_disconnect_settlement();
            }
        }
        if self.transient_disconnect_settlement_requested {
            self.dispatch_next_transient_disconnect_verification();
        }
        self.send_refresh_rate_result(success, epoch, request_id);
        self.drain_deferred_commands();
    }

    fn handle_recovery_completed(&mut self, outcome: RecoveryOutcome, generation: u64) {
        let owns_worker = self.owns_active_worker(WorkerKind::Recovery, generation);
        if self.is_stale(generation) {
            if owns_worker {
                self.active_worker = None;
                if outcome.display_may_have_changed {
                    self.retain_recovery_after_cancelled_recovery();
                    warn!(
                        "Display helper: cancelled recovery may have changed the desktop; preserving recovery state."
                    );
                } else {
                    // Cancelled during the grace period, before any mutation
                    self.ports.core.state.reset_request_progress();
                    debug!("Display helper: cancelled recovery before its mutation boundary.");
                }
                self.drain_deferred_commands();
            }
            return;
        }
        if !owns_worker {
            debug!(
                "Display helper: ignoring recovery completion without an active mutation worker."
            );
            return;
        }
        info!(
            "Display helper: recovery operation completed, success={}, has_snapshot={}",
            outcome.success,
            outcome.snapshot.is_some()
        );
        if outcome.success
            && let Some(snapshot) = outcome.snapshot
        {
            if outcome.staged_state_reset_attempted {
                self.recovery_staged_state_reset_succeeded =
                    Some(outcome.staged_state_reset_succeeded);
            }
            self.recovery_snapshot = Some(snapshot.clone());
            self.transition(State::RecoveryValidation, Action::Revert, None);
            let generation = self.get_generation();
            self.dispatch_recovery_validation(snapshot);
            self.active_worker = Some((WorkerKind::Recovery, generation));
            return;
        }
        self.active_worker = None;
        warn!("Display helper: recovery failed or no valid snapshot found, entering event loop");
        let status = if outcome.display_may_have_changed {
            RecoveryStatus::Failed
        } else {
            RecoveryStatus::Unknown
        };
        self.recovery_ticket.publish(status, generation);
        self.enter_recovery_event_loop();
    }

    fn enter_recovery_event_loop(&mut self) {
        let now = Instant::now();
        self.scheduler.on_attempt_failed(now);
        self.recovery_event_feedback_quiet_until = Some(now + RECOVERY_FEEDBACK_QUIET_PERIOD);
        self.transition(State::EventLoop, Action::Revert, None);
        self.drain_deferred_commands();
    }

    fn handle_recovery_validation_completed(&mut self, success: bool, generation: u64) {
        let owns_worker = self.owns_active_worker(WorkerKind::Recovery, generation);
        if self.is_stale(generation) {
            if owns_worker {
                self.active_worker = None;
                self.retain_recovery_after_cancelled_recovery();
                warn!(
                    "Display helper: cancelled recovery validation left the recovery lease armed."
                );
                self.drain_deferred_commands();
            }
            return;
        }
        if !owns_worker {
            debug!(
                "Display helper: ignoring recovery validation without an active mutation worker."
            );
            return;
        }
        self.active_worker = None;
        if !success {
            warn!("Display helper: recovery validation failed, entering event loop for retry.");
            self.recovery_ticket
                .publish(RecoveryStatus::Failed, generation);
            self.enter_recovery_event_loop();
            return;
        }
        self.recovery_ticket
            .publish(RecoveryStatus::Restored, generation);
        info!("Display helper: recovery validation succeeded, display settings restored.");
        self.recovery_armed = false;
        self.display_changes_pending_recovery = false;
        self.recovery_event_feedback_quiet_until = None;
        self.deferred_recovery_display_event = None;
        self.recovery_baseline_present_devices = None;
        self.unconfirmed_cancelled_mutation = false;
        self.scheduler.disarm();
        self.ports.core.state.reset_request_progress();
        self.ports.heartbeat.disarm();
        self.ports.workarounds.refresh_shell();
        self.ports.task.delete();
        self.restore_task_created = false;
        let reset_failed =
            self.staged_state_prepared && self.recovery_staged_state_reset_succeeded == Some(false);
        if !reset_failed {
            self.staged_state_prepared = false;
        }
        // Waiting comes first: the host may keep the helper alive for a newer connection
        self.transition(State::Waiting, Action::Revert, Some(ApplyStatus::Ok));
        if reset_failed {
            warn!(
                "Display helper: recovery restored the desktop but could not clear staged SettingsManager state; retrying reset before accepting another APPLY."
            );
            self.begin_staged_state_reset();
        }
        let followup = self.has_deferred_followup_mutation();
        self.exit_after_staged_state_reset = self.staged_state_reset_pending
            || self
                .deferred_commands
                .iter()
                .any(|c| matches!(c, Deferred::Reset { .. }));
        self.drain_deferred_commands();
        // A queued transaction is newer than the restore's automatic exit
        if followup && !reset_failed {
            self.exit_after_staged_state_reset = false;
            return;
        }
        if self.exit_after_staged_state_reset {
            return;
        }
        // Published while its connection and generation still match; exit retires them
        self.notify_recovery_status();
        (self.ports.exit)(0);
    }
}

impl StateMachine {
    /// Retargets the session to a new virtual display identity with one apply
    fn reapply_virtual_identity(&mut self, resolved: &str) {
        self.cancel_operations();
        if !self.consume_virtual_identity_repair() {
            return;
        }
        if self.session_was_verified && is_exclusive_request(&self.current_request) {
            self.current_request.exclusive_pre_apply_topology = None;
        }
        self.retarget_virtual_display_device_id(resolved);
        self.verification_reapply_available = true;
        self.transition(State::InProgress, Action::Apply, None);
        self.dispatch_apply_worker(self.current_request.clone(), Duration::ZERO);
    }

    fn handle_display_event(&mut self, event: DisplayEvent, generation: u64, epoch: u64) {
        if self.is_stale(generation) {
            debug!("Display helper: ignoring stale display event {event:?}");
            return;
        }
        if self.is_stale_connection(epoch) {
            debug!("Display helper: ignoring display event owned by a retired connection.");
            return;
        }
        if self.recovery_ticket.parked {
            if event != DisplayEvent::DeviceRemoval {
                self.recovery_ticket.observe_event();
            }
            debug!(
                "Display helper: ignoring display event while the failed recovery ticket is parked."
            );
            return;
        }
        info!(
            "Display helper: received display event '{event:?}' in state {:?}",
            self.state
        );
        let virtual_session = self.current_request.virtual_layout.is_some();
        let device_id = self
            .current_request
            .configuration
            .as_ref()
            .map(|c| c.device_id.clone());
        if self.state == State::VirtualDisplayMonitoring
            && self.baseline_topology_repair_available
            && virtual_session
            && self.active_worker.is_none()
            && !self.staged_state_reset_pending
            && let Some(device_id) = &device_id
            && let Some(topology) = self.ports.core.get_topology_with_returned_baseline_devices(
                device_id,
                self.is_golden_first(),
                &self.get_exclusions(),
                &mut self.observed_absent_baseline_devices,
                &mut self.observed_disabled_baseline_devices,
            )
        {
            // Only the live topology contract grows, once per apply, so its notifications can't loop
            info!(
                "Display helper: a returned physical baseline device is missing from the live topology; admitting one bounded topology repair."
            );
            self.baseline_topology_repair_available = false;
            self.recovery_ticket.observe_event();
            self.expected_topology = Some(topology.clone());
            self.verification_reapply_available = false;
            self.transition(State::Verification, Action::Apply, None);
            self.dispatch_verification(
                self.current_request.clone(),
                Some(topology),
                self.resolved_target.clone(),
                Duration::ZERO,
                VerificationPurpose::BaselineTopologyReturn,
            );
            return;
        }
        let identity_event = matches!(
            event,
            DisplayEvent::DeviceArrival | DisplayEvent::DeviceRemoval
        );
        let applying = matches!(self.state, State::InProgress | State::Verification);
        if (self.state == State::VirtualDisplayMonitoring || applying)
            && virtual_session
            && !identity_event
        {
            // Healthy apply and shell activity generate these without any device identity
            debug!(
                "Display helper: ignoring generic virtual-session display event without identity evidence."
            );
            return;
        }
        if self.state == State::VirtualDisplayMonitoring {
            if device_id.is_some() && self.virtual_identity_repairs_remaining == 0 {
                // A notification storm must not stay a query storm once repairs are exhausted
                warn!(
                    "Display helper: ignoring virtual-display identity event after this session exhausted its bounded repair allowance."
                );
                return;
            }
            if device_id.is_some() && !self.consume_virtual_identity_discovery() {
                warn!(
                    "Display helper: ignoring virtual-display identity event after this session exhausted its bounded discovery allowance."
                );
                return;
            }
            let resolved = if device_id.is_some() {
                self.ports.virtual_display.get_device_id()
            } else {
                String::new()
            };
            if device_id.is_some() && resolved.is_empty() {
                // The identity is briefly empty while the driver re-arrives; the old ID would loop
                debug!(
                    "Display helper: virtual display identity is temporarily unavailable while monitoring; awaiting a concrete replacement."
                );
                return;
            }
            let same = device_id
                .as_ref()
                .is_some_and(|id| !resolved.is_empty() && id.eq_ignore_ascii_case(&resolved));
            if self.active_worker.is_some() || self.staged_state_reset_pending {
                if same {
                    debug!(
                        "Display helper: same-id virtual display event deferred while a display mutation is active."
                    );
                } else {
                    let repair = Deferred::Repair {
                        resolved_device_id: resolved,
                        epoch: self.current_connection_epoch,
                    };
                    self.queue_after_active_mutation(
                        repair,
                        "virtual-display repair after mutation",
                        false,
                    );
                }
                return;
            }
            if same {
                // Re-applying a healthy display loops with Windows' own notifications and can
                // invalidate an active capture
                debug!("Display helper: ignoring non-actionable same-id virtual display event.");
                return;
            }
            info!(
                "Display helper: display event while monitoring virtual display, re-applying configuration."
            );
            self.reapply_virtual_identity(&resolved);
            return;
        }
        if applying && virtual_session {
            let Some(device_id) = device_id else {
                return;
            };
            if self.virtual_identity_repairs_remaining == 0 {
                warn!(
                    "Display helper: ignoring virtual-display identity event during Apply after this session exhausted its bounded repair allowance."
                );
                return;
            }
            if !self.consume_virtual_identity_discovery() {
                warn!(
                    "Display helper: ignoring virtual-display identity event during Apply after this session exhausted its bounded discovery allowance."
                );
                return;
            }
            let resolved = self.ports.virtual_display.get_device_id();
            if resolved.is_empty() {
                debug!(
                    "Display helper: virtual display identity is temporarily unavailable during Apply; keeping the current transaction."
                );
                return;
            }
            if device_id.eq_ignore_ascii_case(&resolved) {
                debug!(
                    "Display helper: same-id event during Apply is already represented by the current transaction."
                );
                return;
            }
            if self.active_worker.is_some() || self.staged_state_reset_pending {
                info!(
                    "Display helper: virtual display identity changed during Apply; queueing one follow-up transaction."
                );
                let repair = Deferred::Repair {
                    resolved_device_id: resolved,
                    epoch: self.current_connection_epoch,
                };
                self.queue_after_active_mutation(repair, "virtual-display repair follow-up", false);
                return;
            }
            info!(
                "Display helper: virtual display identity changed during verification; replacing the read-only gate with one Apply."
            );
            self.reapply_virtual_identity(&resolved);
            return;
        }
        if self.recovery_armed && self.is_recovery_worker_in_progress() {
            // Baseline presence decides later whether this was a physical return
            self.deferred_recovery_display_event = Some((event, generation, epoch));
            return;
        }
        if self.state != State::EventLoop || !self.recovery_armed {
            return;
        }
        let now = Instant::now();
        if self
            .recovery_event_feedback_quiet_until
            .is_some_and(|until| now < until)
        {
            // The quiet edge follows the latest member of a recovery-generated burst
            self.recovery_event_feedback_quiet_until = Some(now + RECOVERY_FEEDBACK_QUIET_PERIOD);
            self.deferred_recovery_display_event = Some((event, generation, epoch));
            debug!(
                "Display helper: deferring topology reconciliation inside the post-recovery quiet period."
            );
            return;
        }
        self.recovery_event_feedback_quiet_until = None;
        if self.scheduler.is_window_active(now) {
            // A restore can wake a monitor itself; resetting backoff here would loop
            self.deferred_recovery_display_event = Some((event, generation, epoch));
            debug!(
                "Display helper: retaining recovery backoff despite a display event inside the active recovery window."
            );
            return;
        }
        // After the window, even a generic change is new evidence and opens one opportunity
        self.scheduler.on_display_event(now);
        if self.scheduler.should_attempt(now) {
            self.recovery_ticket.observe_event();
            self.start_recovery(Duration::ZERO, Action::Revert);
        }
    }

    pub fn handle_tick(&mut self) {
        if self.state != State::EventLoop || !self.recovery_armed || self.recovery_ticket.parked {
            return;
        }
        let now = Instant::now();
        let settled = self.active_worker.is_none()
            && !self.staged_state_reset_pending
            && !self.scheduler.is_window_active(now)
            && self
                .recovery_event_feedback_quiet_until
                .is_none_or(|until| now >= until);
        if settled
            && let Some((_, generation, epoch)) = self.deferred_recovery_display_event.take()
            && !self.is_stale(generation)
            && !self.is_stale_connection(epoch)
            && let Some(before) = &self.recovery_baseline_present_devices
            && self
                .ports
                .core
                .get_present_physical_baseline_devices(
                    self.is_golden_first(),
                    &self.get_exclusions(),
                )
                .is_some_and(|present| present.iter().any(|id| !before.contains(id)))
        {
            // Only a newly enumerable baseline member reopens a window, never the event alone
            info!(
                "Display helper: deferred event confirmed a returned physical baseline member; reopening bounded recovery."
            );
            self.recovery_ticket.observe_event();
            self.recovery_event_feedback_quiet_until = None;
            self.scheduler.on_display_event(now);
            self.start_recovery(Duration::ZERO, Action::Revert);
            return;
        }
        if self.scheduler.has_window_just_expired(now) {
            info!("Restore polling: window exhausted; pausing attempts until next event.");
            self.ports
                .core
                .golden_health
                .register_unresolved("restore window exhausted");
            return;
        }
        if self.scheduler.should_attempt(now) {
            self.start_recovery(Duration::ZERO, Action::Revert);
        }
    }

    pub fn is_restore_pending(&self) -> bool {
        matches!(
            self.state,
            State::Recovery | State::RecoveryValidation | State::EventLoop
        )
    }

    fn is_recovery_worker_in_progress(&self) -> bool {
        matches!(self.state, State::Recovery | State::RecoveryValidation)
    }

    fn is_apply_in_flight(&self) -> bool {
        self.active_worker.is_some()
            || matches!(self.state, State::InProgress | State::Verification)
    }

    fn transition(&mut self, next: State, trigger: Action, status: Option<ApplyStatus>) {
        if next == self.state {
            return;
        }
        match status {
            Some(status) => info!(
                "Display helper: state transition {:?} -> {next:?} (trigger: {trigger:?}, status: {status:?})",
                self.state
            ),
            None => info!(
                "Display helper: state transition {:?} -> {next:?} (trigger: {trigger:?})",
                self.state
            ),
        }
        self.state = next;
    }

    fn is_stale(&self, generation: u64) -> bool {
        generation != self.get_generation()
    }

    fn is_stale_connection(&self, epoch: u64) -> bool {
        epoch != 0 && epoch != self.get_live_epoch()
    }
}
