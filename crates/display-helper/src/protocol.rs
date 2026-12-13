//! The helper's lifetime: startup, the pipe protocol, connection epochs and the main loop

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use display::types::{Point, SingleDisplayConfiguration};
use log::{debug, error, info, warn};
use serde_json::Value;

use crate::borrow::{ACQUIRE_MESSAGE, Mailbox, RELEASE_MESSAGE};
use crate::codec::{GoldenHealth, Storage, has_restore_payload, read_text};
use crate::dispatcher::Dispatcher;
use crate::fsm::{Ports, StateMachine};
use crate::model::*;
use crate::ops::{Core, RestoreState};
use crate::paths;
use crate::pipe::{Event, Pipe, parse_endpoint};
use crate::platform::{EventPump, Heartbeat, ScheduledTask, VirtualDisplayDriver, Workarounds};
use crate::queue::MessageQueue;

const APPLY: u8 = 1;
const REVERT: u8 = 2;
const RESET: u8 = 3;
const EXPORT_GOLDEN: u8 = 4;
const LOG_LEVEL: u8 = 5;
const APPLY_RESULT: u8 = 6;
const DISARM: u8 = 7;
const SNAPSHOT_CURRENT: u8 = 8;
const REFRESH_RATE: u8 = 10;
const REFRESH_RATE_RESULT: u8 = 11;
const RECOVERY_STATUS: u8 = 15;
const PING: u8 = 0xfe;
const STOP: u8 = 0xff;
/// "SFR2", the correlated refresh rate request
const REFRESH_RATE_V2_MAGIC: u32 = 0x3252_4653;

fn parse_log_level(value: &str) -> Option<i32> {
    let value = value.to_ascii_lowercase();
    [
        "verbose", "debug", "info", "warning", "error", "fatal", "none",
    ]
    .iter()
    .position(|name| *name == value)
    .map(|level| level as i32)
    .or_else(|| {
        (value.len() == 1)
            .then(|| value.parse().ok().filter(|l| (0..=6).contains(l)))
            .flatten()
    })
}

fn read_u32(payload: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        payload.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn read_u64(payload: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        payload.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

/// A frame may carry its own inner length prefix
fn parse_frame(frame: &[u8]) -> Option<(u8, &[u8])> {
    let (&first, rest) = frame.split_first()?;
    if frame.len() >= 5 {
        let length = u32::from_le_bytes(frame[..4].try_into().unwrap()) as usize;
        if length > 0 && frame.len() >= 4 + length {
            return Some((frame[4], &frame[5..4 + length]));
        }
    }
    Some((first, rest))
}

fn parse_exclude_node(node: &Value) -> Vec<String> {
    let list = match node {
        Value::Object(object) => object
            .get("exclude_devices")
            .or_else(|| object.get("devices"))
            .unwrap_or(node),
        _ => node,
    };
    let Value::Array(items) = list else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match item {
            Value::String(id) => Some(id.clone()),
            Value::Object(object) => object
                .get("device_id")
                .and_then(Value::as_str)
                .or_else(|| object.get("id").and_then(Value::as_str))
                .map(str::to_owned),
            _ => None,
        })
        .collect()
}

/// None leaves the exclusions alone, including a payload carrying only a snapshot ID
fn parse_snapshot_exclusions(payload: &[u8]) -> Option<Vec<String>> {
    if payload.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_slice(payload).ok()?;
    if let Value::Object(object) = &value
        && !object.contains_key("exclude_devices")
        && !object.contains_key("devices")
    {
        return None;
    }
    Some(parse_exclude_node(&value))
}

fn parse_snapshot_request_id(payload: &[u8]) -> u64 {
    serde_json::from_slice::<Value>(payload)
        .ok()
        .and_then(|v| v.get("sunshine_snapshot_id").and_then(Value::as_u64))
        .unwrap_or(0)
}

/// Removes our extensions, then parses the rest as a display configuration. A mistyped strict
/// extension stops the extension parsing and leaves the original document for the configuration.
fn parse_apply_payload(payload: &[u8], request: &mut ApplyRequest) -> Result<(), String> {
    let mut document = serde_json::from_slice::<Value>(payload).ok();
    request.restore_on_disconnect = true;
    if let Some(Value::Object(object)) = &mut document {
        let mut original = Some(object.clone());
        let as_u64 = |v: &Value| {
            v.as_u64()
                .or_else(|| v.as_i64().map(|n| n as u64))
                .or_else(|| v.as_f64().map(|n| n as u64))
        };
        let complete = (|| {
            if let Some(id) = object.get("sunshine_apply_id").and_then(Value::as_u64) {
                request.request_id = id;
                object.remove("sunshine_apply_id");
            }
            if let Some(value) = object.get("sunshine_reactivate_of") {
                request.reactivation_of = Some(as_u64(value)?);
                object.remove("sunshine_reactivate_of");
            }
            if let Some(value) = object.get("sunshine_apply_budget_ms") {
                let ms = value
                    .as_i64()
                    .or_else(|| value.as_f64().map(|n| n as i64))?;
                request.deadline =
                    Some(Instant::now() + Duration::from_millis(ms.clamp(0, 15000) as u64));
                object.remove("sunshine_apply_budget_ms");
            }
            if let Some(value) = object.remove("sunshine_refresh_settings_baseline") {
                request.refresh_settings_baseline = value.as_bool() == Some(true);
            }
            if let Some(value) = object.get("wa_hdr_toggle") {
                request.hdr_blank = value.as_bool()?;
                object.remove("wa_hdr_toggle");
            }
            if let Some(Value::String(layout)) = object.get("sunshine_virtual_layout") {
                request.virtual_layout = Some(layout.clone());
                object.remove("sunshine_virtual_layout");
            }
            if let Some(Value::Object(positions)) = object.get("sunshine_monitor_positions") {
                for (id, node) in positions {
                    let coordinate = |key| {
                        node.get(key)
                            .filter(|v| v.is_i64() || v.is_u64())
                            .and_then(Value::as_i64)
                    };
                    if let (Some(x), Some(y)) = (coordinate("x"), coordinate("y")) {
                        request.monitor_positions.push((
                            id.clone(),
                            Point {
                                x: x as i32,
                                y: y as i32,
                            },
                        ));
                    }
                }
                object.remove("sunshine_monitor_positions");
            }
            if let Some(node) = object.remove("sunshine_snapshot_exclude_devices") {
                request.snapshot_exclusions = Some(parse_exclude_node(&node));
            }
            if let Some(Value::Array(groups)) = object.get("sunshine_topology") {
                let topology: Vec<Vec<String>> = groups
                    .iter()
                    .filter_map(Value::as_array)
                    .map(|group| {
                        group
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    })
                    .filter(|group| !group.is_empty())
                    .collect();
                if !topology.is_empty() {
                    request.topology = Some(topology);
                }
                object.remove("sunshine_topology");
            }
            if let Some(Value::Bool(golden)) = object.get("sunshine_always_restore_from_golden") {
                request.prefer_golden_first = *golden;
                object.remove("sunshine_always_restore_from_golden");
            }
            match object.get("sunshine_restore_on_disconnect") {
                Some(Value::Bool(restore)) => {
                    request.restore_on_disconnect = *restore;
                    object.remove("sunshine_restore_on_disconnect");
                }
                _ => request.restore_on_disconnect = true,
            }
            if let Some(Value::Object(overrides)) =
                object.get("sunshine_device_refresh_rate_overrides")
            {
                for (id, node) in overrides {
                    if let (Some(num), Some(den)) = (
                        node.get("num").and_then(Value::as_u64),
                        node.get("den").and_then(Value::as_u64),
                    ) {
                        request
                            .refresh_rate_overrides
                            .push((id.clone(), (num as u32, den as u32)));
                    }
                }
                object.remove("sunshine_device_refresh_rate_overrides");
            }
            Some(())
        })();
        if complete.is_some() {
            original = None;
        }
        if let Some(original) = original {
            *object = original;
        }
    }
    let configuration = match document {
        Some(document) => serde_json::from_value::<SingleDisplayConfiguration>(document),
        None => serde_json::from_slice::<SingleDisplayConfiguration>(payload),
    };
    request.configuration = Some(configuration.map_err(|e| e.to_string())?);
    Ok(())
}

fn parse_revert_payload(payload: &[u8], revert: &mut RevertCommand) {
    let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(payload) else {
        return;
    };
    if let Some(Value::Bool(prefer)) = object.get("sunshine_prefer_golden_if_current_missing") {
        revert.prefer_golden_if_current_missing = *prefer;
    }
    if let Some(Value::Bool(golden)) = object.get("sunshine_always_restore_from_golden") {
        revert.always_restore_from_golden = Some(*golden);
    }
    if let Some(ticket) = object
        .get("sunshine_restore_ticket")
        .and_then(Value::as_u64)
    {
        revert.restore_ticket = ticket;
    }
}

/// The user's exclusions merged with the virtual displays we manage, which never belong in a
/// baseline
fn load_state_exclusions(path: &Path) -> Option<Vec<String>> {
    let state: Value = serde_json::from_str(&read_text(path)?).ok()?;
    let root = state.get("root")?.as_object()?;
    let mut ids = Vec::new();
    let mut found = false;
    if let Some(node) = root.get("snapshot_exclude_devices") {
        ids = parse_exclude_node(node);
        found = !ids.is_empty() || node.is_array();
    }
    if let Some(node) = root.get("virtual_display_devices") {
        for id in parse_exclude_node(node) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        found |= !ids.is_empty();
    }
    found.then_some(ids)
}

/// Removes a snapshot file without a restorable payload
fn validate_snapshot_file(path: &Path, label: &str) -> bool {
    let Some(text) = read_text(path) else {
        return false;
    };
    if has_restore_payload(&text) {
        return true;
    }
    warn!(
        "Existing {label} snapshot is missing restore topology/mode data; removing path={}",
        path.display()
    );
    let _ = std::fs::remove_file(path);
    false
}

/// Copies valid session snapshots from other contexts and older layouts into the active directory
fn adopt_snapshots(roots: &[std::path::PathBuf], current: &Path, previous: &Path) {
    for (active, is_current) in [(current, true), (previous, false)] {
        for root in roots {
            let paths = paths::make_snapshot_paths(root);
            let path = if is_current {
                paths.current
            } else {
                paths.previous
            };
            if !path.exists() || !validate_snapshot_file(&path, "session") {
                continue;
            }
            if is_current {
                info!(
                    "Existing current session snapshot detected; will preserve until confirmed restore: {}",
                    path.display()
                );
            }
            if path != active {
                if let Some(parent) = active.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::copy(&path, active);
            }
            break;
        }
    }
}

/// Coalesces display events; a device identity event isn't replaced by a generic one
struct Debouncer {
    pending: Option<(Instant, DisplayEvent, u64, u64)>,
}

impl Debouncer {
    fn notify(&mut self, event: DisplayEvent, generation: u64, epoch: u64) {
        let identity = |e: DisplayEvent| {
            matches!(e, DisplayEvent::DeviceArrival | DisplayEvent::DeviceRemoval)
        };
        let deadline = Instant::now() + Duration::from_millis(500);
        let keep = self.pending.is_some_and(|(_, e, g, c)| {
            g == generation && c == epoch && identity(e) && !identity(event)
        });
        self.pending = Some(match self.pending {
            Some((_, e, g, c)) if keep => (deadline, e, g, c),
            _ => (deadline, event, generation, epoch),
        });
    }

    fn take_if_due(&mut self) -> Option<(DisplayEvent, u64, u64)> {
        let (deadline, event, generation, epoch) = self.pending?;
        if Instant::now() < deadline {
            return None;
        }
        self.pending = None;
        Some((event, generation, epoch))
    }
}

/// Replies only through the connection that owns them; held through the send so teardown can't
/// close the pipe mid-frame
#[derive(Default)]
struct Responder(Mutex<Option<(Arc<Pipe>, u64)>>);

impl Responder {
    fn bind(&self, pipe: Arc<Pipe>, epoch: u64) {
        *self.0.lock().unwrap() = Some((pipe, epoch));
    }

    fn clear(&self, epoch: u64) {
        let mut bound = self.0.lock().unwrap();
        if bound.as_ref().is_some_and(|(_, e)| *e == epoch) {
            *bound = None;
        }
    }

    fn send(&self, epoch: u64, kind: u8, payload: &[u8]) {
        let bound = self.0.lock().unwrap();
        if let Some((pipe, bound_epoch)) = bound.as_ref()
            && *bound_epoch == epoch
        {
            let mut message = Vec::with_capacity(1 + payload.len());
            message.push(kind);
            message.extend_from_slice(payload);
            pipe.send(&message);
        }
    }
}

/// Retires the connection's epoch once, so every queued command from it turns stale
fn retire_epoch(
    connection_epoch: &AtomicU64,
    broken: &AtomicBool,
    epoch: u64,
    reason: &str,
) -> bool {
    if connection_epoch
        .compare_exchange(epoch, epoch + 1, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        info!("Ignoring {reason} from stale connection (epoch={epoch})");
        return false;
    }
    broken.store(true, Ordering::Release);
    true
}

struct Shared {
    queue: Arc<MessageQueue>,
    mailbox: Mailbox,
    cancellation: Cancellation,
    heartbeat: Arc<Heartbeat>,
    responder: Responder,
    connection_epoch: Arc<AtomicU64>,
    restore_origin_epoch: AtomicU64,
    client_connected: AtomicBool,
    running: AtomicBool,
    exit_code: AtomicI32,
}

fn handle_frame(shared: &Shared, epoch: u64, peer_pid: Option<u32>, frame: &[u8]) {
    if shared.connection_epoch.load(Ordering::Acquire) != epoch {
        return;
    }
    let Some((kind, payload)) = parse_frame(frame) else {
        return;
    };
    let generation = shared.cancellation.get_generation();
    let queue = &shared.queue;
    match kind {
        ACQUIRE_MESSAGE | RELEASE_MESSAGE => {
            shared.mailbox.post(kind, payload, epoch, peer_pid);
        }
        APPLY => {
            let mut request = ApplyRequest::default();
            if let Err(failure) = parse_apply_payload(payload, &mut request) {
                error!("Failed to parse SingleDisplayConfiguration JSON: {failure}");
                let mut reply = vec![0];
                reply.extend_from_slice(&request.request_id.to_le_bytes());
                reply.extend_from_slice(failure.as_bytes());
                shared.responder.send(epoch, APPLY_RESULT, &reply);
                return;
            }
            queue.push(Message::Apply {
                request: Box::new(request),
                epoch,
            });
        }
        REVERT => {
            let mut revert = RevertCommand::new();
            parse_revert_payload(payload, &mut revert);
            revert.epoch = epoch;
            shared.restore_origin_epoch.store(epoch, Ordering::Release);
            queue.push(Message::Revert(revert));
        }
        RECOVERY_STATUS => {
            let ticket = read_u64(payload, 0);
            let valid =
                ticket.is_some() && (payload.len() == 8 || (payload.len() == 9 && payload[8] <= 1));
            queue.push(Message::RecoveryStatus {
                ticket: if valid { ticket.unwrap() } else { 0 },
                generation,
                epoch,
                park: valid && payload.len() == 9 && payload[8] != 0,
            });
        }
        DISARM => queue.push(Message::Disarm {
            epoch,
            force: payload.first().is_some_and(|&b| b != 0),
        }),
        EXPORT_GOLDEN | SNAPSHOT_CURRENT => {
            let exclusions = parse_snapshot_exclusions(payload);
            let payload_struct = SnapshotPayload {
                update_exclusions: exclusions.is_some(),
                exclude_devices: exclusions.unwrap_or_default(),
            };
            queue.push(if kind == EXPORT_GOLDEN {
                Message::ExportGolden {
                    payload: payload_struct,
                    epoch,
                }
            } else {
                Message::SnapshotCurrent {
                    payload: payload_struct,
                    epoch,
                    request_id: parse_snapshot_request_id(payload),
                }
            });
        }
        REFRESH_RATE => {
            let v2 = read_u32(payload, 0) == Some(REFRESH_RATE_V2_MAGIC);
            let rate_offset = if v2 { 4 } else { 0 };
            let numerator = read_u32(payload, rate_offset).unwrap_or(0);
            let denominator = read_u32(payload, rate_offset + 4).unwrap_or(0);
            let request_id = if v2 {
                read_u64(payload, rate_offset + 8).unwrap_or(0)
            } else {
                0
            };
            let device_offset = if v2 { rate_offset + 16 } else { 8 };
            let device_id = payload
                .get(device_offset..)
                .map(|id| String::from_utf8_lossy(id).into_owned())
                .unwrap_or_default();
            if numerator == 0 || denominator == 0 || device_id.is_empty() {
                let mut reply = vec![0];
                if request_id != 0 {
                    reply.extend_from_slice(&request_id.to_le_bytes());
                }
                shared.responder.send(epoch, REFRESH_RATE_RESULT, &reply);
                return;
            }
            queue.push(Message::RefreshRate {
                device_id,
                numerator,
                denominator,
                epoch,
                request_id,
            });
        }
        RESET => queue.push(Message::Reset { epoch }),
        PING => {
            // Recorded at the pipe so a busy queue can't turn a received ping into a recovery
            shared.heartbeat.record_ping();
            shared.responder.send(epoch, PING, &[]);
        }
        LOG_LEVEL => {
            if let Some(&level) = payload.first() {
                let level = i32::from(level).min(6);
                crate::logging::set_min_level(level);
                info!("Display helper log level updated to {level}");
            }
        }
        STOP => {
            if shared.mailbox.is_inhibited() {
                queue.push(Message::Stop { epoch });
                return;
            }
            info!("Display helper: received STOP command, exiting gracefully.");
            shared.cancellation.cancel();
            shared.running.store(false, Ordering::Release);
        }
        other => warn!("Unknown message type: {other}"),
    }
}

pub fn run() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    let restore_mode = args.iter().skip(1).any(|a| a == "--restore");
    let mut log_level = None;
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--log-level" {
            if let Some(level) = iter.next().and_then(|v| parse_log_level(v)) {
                log_level = Some(level);
            }
        } else if let Some(level) = arg.strip_prefix("--log-level=").and_then(parse_log_level) {
            log_level = Some(level);
        }
    }
    if restore_mode {
        let _ = unsafe { windows::Win32::System::Console::FreeConsole() };
        paths::hide_console_window();
    }
    crate::logging::init(
        log_level.unwrap_or(2),
        &paths::compute_log_dir().join("sunshine_display_helper.log"),
    );
    info!(
        "Display helper v2 starting up{}...",
        if restore_mode { " (restore mode)" } else { "" }
    );
    if !paths::ensure_single_instance() {
        warn!(
            "Display helper: another instance is already running (singleton conflict). Exiting with code 3."
        );
        crate::logging::flush();
        return 3;
    }
    let endpoint = if restore_mode {
        None
    } else {
        let Some(endpoint) = parse_endpoint(&args) else {
            error!("Display helper: missing or invalid private IPC endpoint.");
            return 2;
        };
        Some(endpoint)
    };
    let snapshot_dir = paths::compute_snapshot_dir();
    if snapshot_dir.as_os_str().is_empty() {
        error!(
            "Display helper v2: refusing SYSTEM startup because no trusted shared snapshot directory is available."
        );
        return 2;
    }
    let active = paths::make_snapshot_paths(&snapshot_dir);
    let roots = paths::snapshot_search_roots();
    adopt_snapshots(&roots, &active.current, &active.previous);
    // An unloadable golden file would still count as an existing tier
    if active.golden.exists() {
        validate_snapshot_file(&active.golden, "golden");
    }
    let mut blacklist = BTreeSet::new();
    for root in &roots {
        let state_file = root.join("vibeshine_state.json");
        if let Some(ids) = load_state_exclusions(&state_file) {
            info!(
                "Loaded snapshot exclusions from vibeshine_state.json ({}) at {}",
                ids.len(),
                state_file.display()
            );
            blacklist.extend(ids.into_iter().filter(|id| !id.is_empty()));
            break;
        }
    }
    let task = Arc::new(ScheduledTask);
    let state = RestoreState::new();
    state
        .preserve_active_physical_primary
        .store(restore_mode, Ordering::Release);
    let core = Arc::new(Core {
        displays: Default::default(),
        storage: Storage {
            current: active.current.clone(),
            previous: active.previous.clone(),
            golden: active.golden.clone(),
        },
        golden_health: GoldenHealth::new(active.golden_status.clone()),
        state,
        arm_durable_recovery: Box::new({
            let task = task.clone();
            move || task.create()
        }),
    });
    let shared = Arc::new(Shared {
        queue: Arc::default(),
        mailbox: Mailbox::new(),
        cancellation: Cancellation::default(),
        heartbeat: Arc::default(),
        responder: Responder::default(),
        connection_epoch: Arc::default(),
        restore_origin_epoch: AtomicU64::new(0),
        client_connected: AtomicBool::new(false),
        running: AtomicBool::new(true),
        exit_code: AtomicI32::new(0),
    });
    let mut fsm = StateMachine::new(
        Ports {
            core: core.clone(),
            dispatcher: Dispatcher::new(core),
            queue: shared.queue.clone(),
            cancellation: shared.cancellation.clone(),
            heartbeat: shared.heartbeat.clone(),
            workarounds: Workarounds::new(),
            task,
            virtual_display: Arc::new(VirtualDisplayDriver),
            connection_epoch: shared.connection_epoch.clone(),
            reply: Box::new({
                let shared = shared.clone();
                move |epoch, kind, payload| shared.responder.send(epoch, kind, &payload)
            }),
            exit: Box::new({
                let shared = shared.clone();
                move |code| {
                    let origin = shared.restore_origin_epoch.load(Ordering::Acquire);
                    let current = shared.connection_epoch.load(Ordering::Acquire);
                    if code == 0
                        && origin != 0
                        && current > origin
                        && shared.client_connected.load(Ordering::Acquire)
                    {
                        info!(
                            "Restore confirmed while newer connection active; helper remains running."
                        );
                        shared.restore_origin_epoch.store(0, Ordering::Release);
                        return;
                    }
                    shared.exit_code.store(code, Ordering::Release);
                    // Workers check the generation at every mutation boundary
                    shared.cancellation.cancel();
                    shared.running.store(false, Ordering::Release);
                }
            }),
        },
        blacklist,
    );
    let debouncer = Arc::new(Mutex::new(Debouncer { pending: None }));
    let pump = EventPump::start(Box::new({
        let (shared, debouncer) = (shared.clone(), debouncer.clone());
        // Tagged now, so a cancelled transaction's notification isn't relabelled for a newer one
        move |event| {
            let (generation, epoch) = (
                shared.cancellation.get_generation(),
                shared.connection_epoch.load(Ordering::Acquire),
            );
            debouncer.lock().unwrap().notify(event, generation, epoch);
        }
    }));
    let heartbeat_disconnect_epoch = AtomicU64::new(0);
    let process_queue = |fsm: &mut StateMachine| {
        let serviced = shared
            .mailbox
            .service(&|kind, payload, epoch| shared.responder.send(epoch, kind, &payload));
        if shared.mailbox.is_inhibited() {
            // Everything stays parked; no completion is mistaken for cancellation or success
            if !serviced {
                sleep(Duration::from_millis(10));
            }
            return;
        }
        if let Some(message) = shared.queue.wait_pop(Duration::from_millis(100)) {
            // A contiguous control prefix may supersede a completion, never crossing other ingress
            let prioritize_refresh = matches!(
                message,
                Message::VerificationCompleted {
                    purpose: VerificationPurpose::TransientDisconnect,
                    ..
                }
            );
            if message.is_async_completion() {
                let controls = shared.queue.extract_prefix_while(|queued| {
                    queued.is_replacement_control()
                        || (prioritize_refresh && matches!(queued, Message::RefreshRate { .. }))
                });
                controls
                    .into_iter()
                    .for_each(|control| fsm.handle_message(control));
            }
            fsm.handle_message(message);
        }
        // Timers advance even under continuous traffic
        if shared.mailbox.is_inhibited() {
            return;
        }
        if shared.heartbeat.check_timeout() {
            let epoch = shared.connection_epoch.load(Ordering::Acquire);
            if epoch != 0 {
                warn!("Heartbeat timed out; retiring the live IPC connection before recovery.");
                heartbeat_disconnect_epoch.store(epoch, Ordering::Release);
            }
        }
        let due = debouncer.lock().unwrap().take_if_due();
        if let Some((event, generation, epoch)) = due {
            shared.queue.push(Message::DisplayEvent {
                event,
                generation,
                epoch,
            });
        }
        fsm.handle_tick();
    };
    let Some(endpoint) = endpoint else {
        info!("Display helper v2 running in restore mode.");
        let mut revert = RevertCommand::new();
        revert.immediate = true;
        revert.always_restore_from_golden = Some(paths::load_boot_restore_prefer_golden(&roots));
        shared.queue.push(Message::Revert(revert));
        while shared.running.load(Ordering::Acquire) {
            process_queue(&mut fsm);
        }
        drop(pump);
        let code = shared.exit_code.load(Ordering::Acquire);
        info!("Display helper v2 restore mode completed with exit code {code}.");
        crate::logging::flush();
        return code;
    };
    while shared.running.load(Ordering::Acquire) {
        let Some(pipe) = Pipe::connect(&endpoint) else {
            process_queue(&mut fsm);
            sleep(Duration::from_millis(100));
            continue;
        };
        let pipe = Arc::new(pipe);
        let epoch = shared.connection_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        heartbeat_disconnect_epoch.store(0, Ordering::Release);
        shared.client_connected.store(true, Ordering::Release);
        // Only liveness timing resets per connection; recovery stays with the state machine
        shared.heartbeat.arm();
        shared.responder.bind(pipe.clone(), epoch);
        let broken = Arc::new(AtomicBool::new(false));
        let peer_pid = pipe.get_peer_process_id();
        pipe.start({
            let (shared, broken) = (shared.clone(), broken.clone());
            move |event| match event {
                Event::Message(frame) => handle_frame(&shared, epoch, peer_pid, frame),
                Event::Broken => {
                    if retire_epoch(
                        &shared.connection_epoch,
                        &broken,
                        epoch,
                        "disconnect notification",
                    ) {
                        warn!("Client disconnected; applying revert policy.");
                    }
                }
            }
        });
        while shared.running.load(Ordering::Acquire) {
            process_queue(&mut fsm);
            if heartbeat_disconnect_epoch.load(Ordering::Acquire) == epoch {
                retire_epoch(
                    &shared.connection_epoch,
                    &broken,
                    epoch,
                    "heartbeat timeout",
                );
            }
            let connected = pipe.is_connected() && !broken.load(Ordering::Acquire);
            shared.client_connected.store(connected, Ordering::Release);
            if connected {
                continue;
            }
            retire_epoch(
                &shared.connection_epoch,
                &broken,
                epoch,
                "disconnected pipe",
            );
            shared.responder.clear(epoch);
            shared.heartbeat.disarm();
            let discarded = shared
                .queue
                .remove_if(|queued| queued.get_ingress_epoch() == Some(epoch));
            if discarded > 0 {
                debug!("Discarded {discarded} queued command(s) from retired IPC epoch={epoch}.");
            }
            // The server disconnected or crashed; a fast reconnect supersedes this with DISARM/APPLY
            if fsm.begin_transient_disconnect_settlement() {
                info!(
                    "Client disconnected shortly after APPLY; retaining the session for bounded settling verification instead of restoring."
                );
            } else if fsm.requires_disconnect_recovery() {
                info!(
                    "Client disconnected; applying revert policy and staying alive until successful."
                );
                let mut revert = RevertCommand::new();
                revert.from_disconnect = true;
                shared.restore_origin_epoch.store(epoch, Ordering::Release);
                shared.queue.push(Message::Revert(revert));
            }
            break;
        }
        shared.responder.clear(epoch);
        shared.client_connected.store(false, Ordering::Release);
        shared.heartbeat.disarm();
        pipe.stop();
    }
    shared.cancellation.cancel();
    drop(pump);
    let code = shared.exit_code.load(Ordering::Acquire);
    info!("Display helper v2 shutting down with exit code {code}.");
    crate::logging::flush();
    code
}
