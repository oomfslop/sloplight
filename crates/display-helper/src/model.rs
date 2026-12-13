use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use display::types::{Point, SingleDisplayConfiguration, Snapshot};

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum ApplyStatus {
    Ok,
    HelperUnavailable,
    InvalidRequest,
    VerificationFailed,
    Retryable,
    #[default]
    Fatal,
    HdrStateFailed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DisplayEvent {
    DisplayChange,
    PowerResume,
    DeviceArrival,
    DeviceRemoval,
}

/// An omitted device ID means the original primary duplicate group
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum TargetKind {
    #[default]
    None,
    ExplicitDevice,
    DefaultPrimaryGroup,
}

#[derive(Clone, Default, PartialEq, Debug)]
pub struct ActivationTarget {
    pub kind: TargetKind,
    pub acceptable_device_ids: BTreeSet<String>,
}

#[derive(Clone, Default, PartialEq, Debug)]
pub struct ResolvedTarget {
    pub kind: TargetKind,
    pub representative_device_id: String,
    pub duplicate_device_ids: BTreeSet<String>,
}

#[derive(Clone, Default, Debug)]
pub struct TopologyPlan {
    pub topology: Vec<Vec<String>>,
    pub activation_target: ActivationTarget,
}

#[derive(Clone, Debug)]
pub struct ApplyRequest {
    pub configuration: Option<SingleDisplayConfiguration>,
    pub topology: Option<Vec<Vec<String>>>,
    pub monitor_positions: Vec<(String, Point)>,
    /// Physical refresh rates to restore after creating a virtual display resets them
    pub refresh_rate_overrides: Vec<(String, (u32, u32))>,
    pub hdr_blank: bool,
    pub deadline: Option<Instant>,
    pub prefer_golden_first: bool,
    /// False while a stream is pause-retained: a broken connection must not restore
    pub restore_on_disconnect: bool,
    /// Set by the state machine on a copy after a completed full apply
    pub settings_only_repair: bool,
    pub reactivation_of: Option<u64>,
    pub reactivation_only: bool,
    /// Clears only the settings manager's cached transaction, never snapshots
    pub refresh_settings_baseline: bool,
    pub repair_target: Option<ResolvedTarget>,
    pub virtual_layout: Option<String>,
    pub snapshot_exclusions: Option<Vec<String>>,
    /// Echoed in apply and verification replies
    pub request_id: u64,
    /// Topology before the first exclusive mutation, for rollback after a failed gate
    pub exclusive_pre_apply_topology: Option<Vec<Vec<String>>>,
    pub exclusive_topology_rollback_only: bool,
}

impl Default for ApplyRequest {
    fn default() -> Self {
        Self {
            configuration: None,
            topology: None,
            monitor_positions: Vec::new(),
            refresh_rate_overrides: Vec::new(),
            hdr_blank: false,
            deadline: None,
            prefer_golden_first: false,
            restore_on_disconnect: true,
            settings_only_repair: false,
            reactivation_of: None,
            reactivation_only: false,
            refresh_settings_baseline: false,
            repair_target: None,
            virtual_layout: None,
            snapshot_exclusions: None,
            request_id: 0,
            exclusive_pre_apply_topology: None,
            exclusive_topology_rollback_only: false,
        }
    }
}

#[derive(Clone, Default, Debug)]
pub struct SnapshotPayload {
    pub exclude_devices: Vec<String>,
    /// Set when the payload carried a list, even an empty one, which clears
    pub update_exclusions: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum RecoveryStatus {
    Unknown = 0,
    Active = 1,
    Failed = 2,
    Restored = 3,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VerificationPurpose {
    Initial,
    TransientDisconnect,
    TransientDisconnectFinal,
    BaselineTopologyReturn,
    BaselineTopologyRepair,
}

#[derive(Clone, Default, Debug)]
pub struct ApplyOutcome {
    pub status: ApplyStatus,
    pub resolved_target: Option<ResolvedTarget>,
    pub virtual_display_requested: bool,
    /// A topology or settings stage ran, so recovery stays required on failure
    pub display_may_have_changed: bool,
    pub durable_recovery_armed: bool,
    pub durable_recovery_attempted: bool,
    /// The settings manager may hold transaction state that recovery or RESET must drop
    pub staged_state_prepared: bool,
    pub exclusive_pre_apply_topology: Option<Vec<Vec<String>>>,
    pub exclusive_rollback_only: bool,
}

#[derive(Clone, Default, Debug)]
pub struct RecoveryOutcome {
    pub success: bool,
    pub snapshot: Option<Snapshot>,
    /// Set once the restore transaction began, even if it was cancelled
    pub display_may_have_changed: bool,
    pub staged_state_reset_attempted: bool,
    pub staged_state_reset_succeeded: bool,
}

#[derive(Debug)]
pub enum Message {
    Apply {
        request: Box<ApplyRequest>,
        epoch: u64,
    },
    Revert(RevertCommand),
    Disarm {
        epoch: u64,
        force: bool,
    },
    ExportGolden {
        payload: SnapshotPayload,
        epoch: u64,
    },
    SnapshotCurrent {
        payload: SnapshotPayload,
        epoch: u64,
        request_id: u64,
    },
    RefreshRate {
        device_id: String,
        numerator: u32,
        denominator: u32,
        epoch: u64,
        request_id: u64,
    },
    Reset {
        epoch: u64,
    },
    Stop {
        epoch: u64,
    },
    RecoveryStatus {
        ticket: u64,
        generation: u64,
        epoch: u64,
        park: bool,
    },
    ApplyCompleted {
        outcome: Box<ApplyOutcome>,
        generation: u64,
    },
    VerificationCompleted {
        success: bool,
        purpose: VerificationPurpose,
        generation: u64,
    },
    ResetCompleted {
        success: bool,
        generation: u64,
    },
    RefreshRateCompleted {
        success: bool,
        device_id: String,
        numerator: u32,
        denominator: u32,
        generation: u64,
        epoch: u64,
        request_id: u64,
    },
    RecoveryCompleted {
        outcome: Box<RecoveryOutcome>,
        generation: u64,
    },
    RecoveryValidationCompleted {
        success: bool,
        generation: u64,
    },
    DisplayEvent {
        event: DisplayEvent,
        generation: u64,
        epoch: u64,
    },
}

#[derive(Clone, Debug)]
pub struct RevertCommand {
    /// Zero for autonomous and restore mode reverts, which aren't connection scoped
    pub epoch: u64,
    pub prefer_golden_if_current_missing: bool,
    pub always_restore_from_golden: Option<bool>,
    /// Skips the grace period before the first attempt
    pub immediate: bool,
    /// Honors the restore-on-disconnect policy
    pub from_disconnect: bool,
    pub restore_ticket: u64,
}

impl RevertCommand {
    pub fn new() -> Self {
        Self {
            epoch: 0,
            prefer_golden_if_current_missing: true,
            always_restore_from_golden: None,
            immediate: false,
            from_disconnect: false,
            restore_ticket: 0,
        }
    }
}

impl Message {
    pub fn is_replacement_control(&self) -> bool {
        matches!(
            self,
            Self::Apply { .. } | Self::Revert(_) | Self::Disarm { .. } | Self::Reset { .. }
        )
    }

    pub fn is_async_completion(&self) -> bool {
        matches!(
            self,
            Self::ApplyCompleted { .. }
                | Self::VerificationCompleted { .. }
                | Self::ResetCompleted { .. }
                | Self::RefreshRateCompleted { .. }
                | Self::RecoveryCompleted { .. }
                | Self::RecoveryValidationCompleted { .. }
        )
    }

    /// The pipe connection a command came from
    pub fn get_ingress_epoch(&self) -> Option<u64> {
        match self {
            Self::Apply { epoch, .. }
            | Self::Disarm { epoch, .. }
            | Self::ExportGolden { epoch, .. }
            | Self::SnapshotCurrent { epoch, .. }
            | Self::RefreshRate { epoch, .. }
            | Self::Reset { epoch, .. }
            | Self::Stop { epoch, .. } => Some(*epoch),
            Self::Revert(revert) => Some(revert.epoch),
            _ => None,
        }
    }
}

/// Retiring a generation cancels every operation that captured it
#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicU64>);

#[derive(Clone)]
pub struct Token {
    generation: Arc<AtomicU64>,
    expected: u64,
}

impl Cancellation {
    pub fn get_token(&self) -> Token {
        Token {
            generation: self.0.clone(),
            expected: self.get_generation(),
        }
    }

    pub fn cancel(&self) -> u64 {
        self.0.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn get_generation(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}

impl Token {
    pub fn is_cancelled(&self) -> bool {
        self.generation.load(Ordering::Acquire) != self.expected
    }

    pub fn get_generation(&self) -> u64 {
        self.expected
    }
}
