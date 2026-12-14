//! The virtual displays paired clients own, one stable identity each shared by their normal game
//! and Remote Monitor, and the desktop composed of them and the physical monitors

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::c_void;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::WriteBytes;
use crate::apps_api::write_bytes;
use crate::clients;
use crate::http::RawStr;

const LAYOUT_VERSION: u64 = 1;
const DEFAULT_CLIENTS: usize = 4;
const MAX_CLIENTS: usize = 8;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Mode {
    pub width: i32,
    pub height: i32,
    pub refresh_hz: i32,
    pub hdr: bool,
}

impl Default for Mode {
    fn default() -> Self {
        Mode {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            hdr: false,
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Node {
    pub id: String,
    /// The exact topology identity of a pre-existing streamed output, whose id is its owner's
    pub device_id: String,
    pub label: String,
    pub preexisting: bool,
    pub physical: bool,
    pub active: bool,
    pub primary: bool,
    pub x: i32,
    pub y: i32,
    pub configured_mode: Mode,
    pub last_requested_mode: Option<Mode>,
    pub current_mode: Option<Mode>,
    /// The desktop footprint when it differs from the mode, like a 200% scaled KWin output
    pub layout_width: Option<i32>,
    pub layout_height: Option<i32>,
}

impl Node {
    fn get_mode(&self) -> Mode {
        self.current_mode
            .or(self.last_requested_mode)
            .unwrap_or(self.configured_mode)
    }

    fn get_layout_width(&self) -> i32 {
        self.layout_width.unwrap_or(self.get_mode().width)
    }

    fn get_layout_height(&self) -> i32 {
        self.layout_height.unwrap_or(self.get_mode().height)
    }
}

/// The platform's display runtime; each is null where the platform lacks it
#[repr(C)]
pub struct Platform {
    create_or_reclaim:
        Option<unsafe extern "C" fn(client: RawStr, label: RawStr, mode: *const Mode) -> bool>,
    /// May downgrade the requested state, like HDR, once the output was reclaimed
    resolve_mode: Option<unsafe extern "C" fn(client: RawStr, mode: *mut Mode)>,
    /// Takes a JSON array of nodes
    apply_composed_topology: Option<unsafe extern "C" fn(nodes: RawStr) -> bool>,
    /// The exact shared output's actual geometry, without changing it
    observe_shared_mode: Option<unsafe extern "C" fn(client: RawStr, mode: *mut Mode) -> bool>,
    /// The effective color state once the output is active in the composed topology
    finalize_mode:
        Option<unsafe extern "C" fn(client: RawStr, mode: *mut Mode, allow_mutation: bool) -> bool>,
    /// Writes the exact target's capture output once it has the mode
    get_exact_output: Option<
        unsafe extern "C" fn(
            client: RawStr,
            mode: *const Mode,
            context: *mut c_void,
            write: WriteBytes,
        ) -> bool,
    >,
    remove_owned_display: Option<unsafe extern "C" fn(client: RawStr) -> bool>,
    get_capacity: Option<extern "C" fn() -> usize>,
    /// Removes the caller's output even when the remaining topology can't apply
    terminate_owned_display: Option<unsafe extern "C" fn(client: RawStr) -> bool>,
    get_plaintext_warning: Option<unsafe extern "C" fn(context: *mut c_void, write: WriteBytes)>,
}

/// display_target's leases of borrowed exact outputs
#[repr(C)]
pub struct Leases {
    /// null while a borrow or another thread's mutation holds the outputs
    enter_mutation: extern "C" fn() -> *mut c_void,
    leave_mutation: unsafe extern "C" fn(mutation: *mut c_void),
    is_protected: extern "C" fn() -> bool,
}

static PLATFORM: OnceLock<Platform> = OnceLock::new();
static LEASES: OnceLock<Leases> = OnceLock::new();

pub fn init(platform: Platform) {
    let _ = PLATFORM.set(platform);
}

pub fn init_leases(leases: Leases) {
    let _ = LEASES.set(leases);
}

fn platform() -> Option<&'static Platform> {
    PLATFORM.get()
}

struct Mutation(*mut c_void);

impl Drop for Mutation {
    fn drop(&mut self) {
        if let Some(leases) = LEASES.get() {
            unsafe { (leases.leave_mutation)(self.0) };
        }
    }
}

fn begin_mutation() -> Option<Mutation> {
    let Some(leases) = LEASES.get() else {
        return Some(Mutation(std::ptr::null_mut()));
    };
    let mutation = (leases.enter_mutation)();
    (!mutation.is_null()).then_some(Mutation(mutation))
}

fn is_output_protected() -> bool {
    LEASES.get().is_some_and(|leases| (leases.is_protected)())
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Lifecycle {
    #[default]
    Desired,
    Leased,
    Applying,
    Ready,
    Retryable,
    Released,
}

impl Lifecycle {
    fn get_name(self) -> &'static str {
        match self {
            Lifecycle::Desired => "desired",
            Lifecycle::Leased => "leased",
            Lifecycle::Applying => "applying",
            Lifecycle::Ready => "ready",
            Lifecycle::Retryable => "retryable",
            Lifecycle::Released => "released",
        }
    }
}

#[derive(Clone, Default)]
struct Client {
    label: String,
    normal_requested_mode: Option<Mode>,
    monitor_requested_mode: Option<Mode>,
    /// The desired mode of the roles as the platform resolved it
    effective_mode: Mode,
    normal_game: bool,
    normal_game_token: u64,
    normal_release_pending: bool,
    normal_capture_references: HashMap<u64, usize>,
    remote_monitor: bool,
    monitor_release_pending: bool,
    monitor_release_reason: String,
    lease_held: bool,
    /// A shared capture kept this monitor from configuring its mode; reconfigure once it drains
    deferred_monitor_reconfiguration: bool,
    /// Nothing may be composed from the requested mode until the exact target confirms it
    shared_mode_unverified: bool,
    generation: u64,
    /// First ownership order, so a new owner without a saved layout doesn't reshuffle the desktop
    placement_order: u64,
    exact_output: String,
    lifecycle: Lifecycle,
    warning: String,
}

impl Client {
    fn is_managed(&self) -> bool {
        self.normal_game || self.remote_monitor
    }

    fn get_desired_mode(&self) -> Mode {
        if self.remote_monitor
            && let Some(mode) = self.monitor_requested_mode
        {
            return mode;
        }
        if self.normal_game
            && let Some(mode) = self.normal_requested_mode
        {
            return mode;
        }
        Mode::default()
    }

    fn restore_monitor(&mut self, previous: &Client, reason: &str) {
        self.remote_monitor = true;
        self.monitor_requested_mode = previous.monitor_requested_mode;
        self.lease_held = previous.lease_held;
        self.lifecycle = previous.lifecycle;
        self.warning = previous.warning.clone();
        self.monitor_release_pending = true;
        self.monitor_release_reason = reason.into();
    }
}

#[derive(Default)]
pub struct MonitorState {
    pub accepted: bool,
    pub ready: bool,
    pub retryable: bool,
    pub output: String,
    pub error: String,
    pub hdr_enabled: bool,
}

impl MonitorState {
    fn retry(error: impl Into<String>) -> Self {
        MonitorState {
            retryable: true,
            error: error.into(),
            ..Default::default()
        }
    }
}

struct Composition<'a> {
    nodes: Vec<Node>,
    rightmost: i32,
    emitted: HashSet<String>,
    visiting: HashSet<String>,
    warnings: &'a mut Vec<String>,
}

impl Composition<'_> {
    fn append_right(&mut self, mut node: Node, warning: Option<String>) {
        node.x = self.rightmost;
        self.rightmost += node.get_layout_width();
        self.warnings.extend(warning);
        self.emitted.insert(node.id.clone());
        self.nodes.push(node);
    }
}

struct Coordinator {
    layout: Value,
    physical_baseline: Vec<Node>,
    clients: BTreeMap<String, Client>,
    observed_monitor_generations: HashMap<String, u64>,
    released_monitor_generations: HashMap<String, u64>,
    /// A removed monitor's failed restore still needs the saved baseline until a shutdown retry
    physical_restore_pending: bool,
    shutdown_pending: bool,
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    next_normal_game_token: u64,
    next_placement_order: u64,
}

static COORDINATOR: Mutex<Option<Coordinator>> = Mutex::new(None);
/// Serializes layout writes with pairing removal, so a validated write can't resurrect a client
static LAYOUT_LOCK: Mutex<()> = Mutex::new(());

struct Guard(MutexGuard<'static, Option<Coordinator>>);

impl std::ops::Deref for Guard {
    type Target = Coordinator;
    fn deref(&self) -> &Coordinator {
        self.0.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for Guard {
    fn deref_mut(&mut self) -> &mut Coordinator {
        self.0.as_mut().unwrap()
    }
}

fn lock() -> Guard {
    let mut guard = COORDINATOR.lock().unwrap_or_else(PoisonError::into_inner);
    guard.get_or_insert_with(|| Coordinator {
        layout: create_empty_layout(),
        physical_baseline: Vec::new(),
        clients: BTreeMap::new(),
        observed_monitor_generations: HashMap::new(),
        released_monitor_generations: HashMap::new(),
        physical_restore_pending: false,
        shutdown_pending: false,
        next_normal_game_token: 0,
        next_placement_order: 0,
    });
    Guard(guard)
}

pub fn lock_layout() -> MutexGuard<'static, ()> {
    LAYOUT_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn create_empty_layout() -> Value {
    json!({ "version": LAYOUT_VERSION, "placements": {} })
}

fn get_str<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn get_flag(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn is_automatic_fallback(placement: &Value) -> bool {
    get_flag(placement, "automatic_fallback")
        && get_flag(placement, "preserve")
        && get_str(placement, "anchor_kind") == "physical"
        && get_str(placement, "anchor_id").is_empty()
}

fn get_placements(layout: &Value) -> &Map<String, Value> {
    static EMPTY: OnceLock<Map<String, Value>> = OnceLock::new();
    layout["placements"]
        .as_object()
        .unwrap_or_else(|| EMPTY.get_or_init(Map::new))
}

fn place_relative(node: &mut Node, anchor: &Node, placement: &Value) {
    let (anchor_width, anchor_height) = (anchor.get_layout_width(), anchor.get_layout_height());
    let (width, height) = (node.get_layout_width(), node.get_layout_height());
    let gap = placement.get("gap_px").and_then(Value::as_i64).unwrap_or(0) as i32;
    let edge = placement
        .get("edge")
        .and_then(Value::as_str)
        .unwrap_or("right");
    let alignment = placement
        .get("alignment")
        .and_then(Value::as_str)
        .unwrap_or("center");
    let align = |start: i32, anchor_size: i32, size: i32| match alignment {
        "start" => start,
        "end" => start + anchor_size - size,
        _ => start + (anchor_size - size) / 2,
    };
    match edge {
        "left" => node.x = anchor.x - width - gap,
        "right" => node.x = anchor.x + anchor_width + gap,
        "above" => node.y = anchor.y - height - gap,
        "below" => node.y = anchor.y + anchor_height + gap,
        _ => {}
    }
    match edge {
        "left" | "right" => node.y = align(anchor.y, anchor_height, height),
        "above" | "below" => node.x = align(anchor.x, anchor_width, width),
        _ => {}
    }
}

fn check_layout_schema(layout: &Value) -> Result<(), &'static str> {
    if layout.get("version").and_then(Value::as_u64) != Some(LAYOUT_VERSION)
        || !layout
            .get("version")
            .is_some_and(|v| v.is_i64() || v.is_u64())
        || !layout.get("placements").is_some_and(Value::is_object)
    {
        return Err("Layout must be version 1 with an object of placements.");
    }
    for (client, placement) in get_placements(layout) {
        let is_string = |key| placement.get(key).is_some_and(Value::is_string);
        let gap = placement
            .get("gap_px")
            .filter(|gap| gap.is_i64() || gap.is_u64())
            .and_then(Value::as_i64);
        if client.is_empty()
            || !placement.is_object()
            || !is_string("anchor_kind")
            || !is_string("anchor_id")
            || !is_string("edge")
            || !is_string("alignment")
            || gap.is_none()
        {
            return Err("Every layout placement must use the expected field types.");
        }
        for (key, error) in [
            ("primary", "Placement primary must be a boolean."),
            ("preserve", "Placement preserve must be a boolean."),
            (
                "automatic_fallback",
                "Placement automatic_fallback must be a boolean.",
            ),
        ] {
            if placement.get(key).is_some_and(|value| !value.is_boolean()) {
                return Err(error);
            }
        }
        let gap = gap.unwrap();
        if !matches!(get_str(placement, "anchor_kind"), "physical" | "client")
            || (!get_flag(placement, "preserve") && get_str(placement, "anchor_id").is_empty())
            || !matches!(
                get_str(placement, "edge"),
                "left" | "right" | "above" | "below"
            )
            || !matches!(get_str(placement, "alignment"), "start" | "center" | "end")
            || !(0..=100000).contains(&gap)
        {
            return Err("Placement has an unsupported anchor, edge, alignment, or gap.");
        }
    }
    Ok(())
}

pub fn normalize_layout(layout: &Value) -> Value {
    if check_layout_schema(layout).is_err() {
        return create_empty_layout();
    }
    let mut normalized = layout.clone();
    let root = normalized.as_object_mut().unwrap();
    root.sort_keys();
    let placements = root["placements"].as_object_mut().unwrap();
    placements.sort_keys();
    for placement in placements.values_mut() {
        // An older editor can keep the marker while changing the rule; it mustn't override the anchor
        if get_flag(placement, "automatic_fallback") && !is_automatic_fallback(placement) {
            placement
                .as_object_mut()
                .unwrap()
                .remove("automatic_fallback");
        }
        placement.as_object_mut().unwrap().sort_keys();
    }
    normalized
}

/// Drops a removed client's placement and detaches the placements anchored to it
fn remove_client_from_layout(layout: &Value, client: &str) -> Value {
    let mut result = normalize_layout(layout);
    let placements = result["placements"].as_object_mut().unwrap();
    placements.remove(client);
    for placement in placements.values_mut() {
        if get_str(placement, "anchor_kind") != "client"
            || get_str(placement, "anchor_id") != client
        {
            continue;
        }
        // The anchor can't return after unpair. Keep the primary preference, positioned automatically.
        let preserve = get_flag(placement, "preserve");
        let placement = placement.as_object_mut().unwrap();
        placement.insert("anchor_kind".into(), "physical".into());
        placement.insert("anchor_id".into(), "".into());
        if !preserve {
            // Older versions accept this as a manual placement rather than rejecting the layout on downgrade
            placement.insert("preserve".into(), true.into());
            placement.insert("automatic_fallback".into(), true.into());
        }
        placement.sort_keys();
    }
    result
}

fn validate_layout(
    layout: &Value,
    known_clients: &[String],
    known_physical_ids: &[String],
) -> Result<(), &'static str> {
    check_layout_schema(layout)?;
    let mut primary_count = 0;
    let mut client_anchors = HashMap::new();
    for (client, placement) in get_placements(layout) {
        if !known_clients.contains(client) {
            return Err("Every placement must name a paired client.");
        }
        let fallback = is_automatic_fallback(placement);
        if get_flag(placement, "preserve") && !fallback {
            continue;
        }
        if get_flag(placement, "primary") {
            primary_count += 1;
            if primary_count > 1 {
                return Err("Only one client display may be primary.");
            }
        }
        if fallback {
            continue;
        }
        let anchor_id = get_str(placement, "anchor_id");
        if get_str(placement, "anchor_kind") == "client" {
            if anchor_id == client || !known_clients.iter().any(|known| known == anchor_id) {
                return Err("A client placement cannot anchor to itself or an unknown client.");
            }
            client_anchors.insert(client.as_str(), anchor_id);
        } else if !known_physical_ids.iter().any(|known| known == anchor_id) {
            return Err(
                "A physical placement must anchor to a currently known monitor device path.",
            );
        }
    }
    for start in client_anchors.keys() {
        let mut visited = HashSet::new();
        let mut current = *start;
        while let Some(next) = client_anchors.get(current) {
            if !visited.insert(current) {
                return Err("Client placements must not contain an anchor cycle.");
            }
            current = next;
        }
    }
    Ok(())
}

impl Coordinator {
    fn get_capacity(&self) -> usize {
        MAX_CLIENTS.min(
            platform()
                .and_then(|p| p.get_capacity)
                .map_or(DEFAULT_CLIENTS, |get| get()),
        )
    }

    fn is_mutation_deferred(&self) -> bool {
        is_output_protected()
            || self.shutdown_pending
            || self.clients.values().any(|state| {
                state.normal_release_pending && !state.normal_capture_references.is_empty()
            })
    }

    fn has_live_capture(&self) -> bool {
        self.clients
            .values()
            .any(|state| !state.normal_capture_references.is_empty())
    }

    fn resolve_effective_mode(client: &str, state: &mut Client) {
        state.effective_mode = state.get_desired_mode();
        if let Some(resolve) = platform().and_then(|p| p.resolve_mode) {
            unsafe { resolve(client.into(), &mut state.effective_mode) };
        }
    }

    fn refresh_unverified_shared_geometry(&mut self, except: &str) -> bool {
        for (uuid, state) in &mut self.clients {
            if uuid == except || !state.is_managed() || !state.shared_mode_unverified {
                continue;
            }
            match observe_shared_mode(uuid) {
                Some(observed)
                    if observed.width > 0 && observed.height > 0 && observed.refresh_hz > 0 =>
                {
                    state.effective_mode.width = observed.width;
                    state.effective_mode.height = observed.height;
                    state.effective_mode.refresh_hz = observed.refresh_hz;
                }
                _ => return false,
            }
        }
        true
    }

    fn compose(&self, warnings: &mut Vec<String>) -> Vec<Node> {
        let mut composed = Composition {
            rightmost: self
                .physical_baseline
                .iter()
                .map(|node| node.x + node.get_layout_width())
                .max()
                .unwrap_or(0)
                .max(0),
            nodes: self.physical_baseline.clone(),
            emitted: HashSet::new(),
            visiting: HashSet::new(),
            warnings,
        };
        let mut active: Vec<_> = self
            .clients
            .iter()
            .filter(|(_, state)| state.is_managed())
            .collect();
        active.sort_by(|(a, x), (b, y)| (x.placement_order, a).cmp(&(y.placement_order, b)));
        for (uuid, _) in active {
            self.emit(uuid, &mut composed);
        }
        composed.nodes
    }

    fn emit(&self, uuid: &str, composed: &mut Composition) {
        if composed.emitted.contains(uuid) {
            return;
        }
        let Some(state) = self.clients.get(uuid).filter(|state| state.is_managed()) else {
            return;
        };
        let mut node = Node {
            id: uuid.into(),
            label: state.label.clone(),
            active: true,
            configured_mode: state.effective_mode,
            last_requested_mode: Some(state.effective_mode),
            ..Default::default()
        };
        if !composed.visiting.insert(uuid.into()) {
            let warning = format!(
                "Saved client anchors contain a cycle; '{uuid}' was appended to the right for this activation."
            );
            return composed.append_right(node, Some(warning));
        }
        let placement = get_placements(&self.layout).get(uuid).filter(|placement| {
            !get_flag(placement, "preserve") || is_automatic_fallback(placement)
        });
        if let Some(placement) = placement {
            node.primary = get_flag(placement, "primary");
        }
        let Some(placement) = placement.filter(|placement| !is_automatic_fallback(placement))
        else {
            composed.append_right(node, None);
            composed.visiting.remove(uuid);
            return;
        };
        let anchor_id = get_str(placement, "anchor_id");
        if get_str(placement, "anchor_kind") == "client" {
            self.emit(anchor_id, composed);
            if composed.emitted.contains(uuid) {
                composed.visiting.remove(uuid);
                return;
            }
        }
        match composed
            .nodes
            .iter()
            .find(|candidate| candidate.id == anchor_id)
        {
            Some(anchor) => {
                place_relative(&mut node, anchor, placement);
                composed.rightmost = composed.rightmost.max(node.x + node.get_layout_width());
                composed.nodes.push(node);
                composed.emitted.insert(uuid.into());
            }
            None => {
                let warning = format!(
                    "Saved anchor '{anchor_id}' is unavailable; the client display was appended to the right for this activation."
                );
                composed.append_right(node, Some(warning));
            }
        }
        composed.visiting.remove(uuid);
    }

    fn apply_composed(&self) -> bool {
        apply_composed_topology(&self.compose(&mut Vec::new()))
    }

    fn finalize_shutdown(&mut self) {
        let Some(_mutation) = begin_mutation() else {
            return;
        };
        if is_output_protected() {
            self.shutdown_pending = true;
            return;
        }
        let managed: Vec<String> = self
            .clients
            .iter()
            .filter(|(_, state)| state.is_managed())
            .map(|(uuid, _)| uuid.clone())
            .collect();
        // Nothing to restore or remove: applying the baseline on idle shutdown could move
        // otherwise correct Windows monitor origins
        if managed.is_empty() && !self.physical_restore_pending {
            self.clients.clear();
            self.shutdown_pending = false;
            return;
        }
        let apply = platform().and_then(|p| p.apply_composed_topology);
        if self.physical_restore_pending && apply.is_none() {
            self.shutdown_pending = true;
            return;
        }
        let mut retained = std::mem::take(&mut self.clients);
        if apply.is_some() && !self.apply_composed() {
            self.clients = retained;
            self.shutdown_pending = true;
            return;
        }
        self.physical_restore_pending = false;
        for uuid in managed {
            if !remove_owned_display(&uuid)
                && let Some(state) = retained.remove(&uuid)
            {
                self.clients.insert(uuid, state);
            }
        }
        self.shutdown_pending = !self.clients.is_empty();
    }

    fn release_normal_game_identity(&mut self, client: &str) {
        let Some(_mutation) = begin_mutation() else {
            return;
        };
        let state = self.clients.get_mut(client).unwrap();
        let requested_mode = state.normal_requested_mode.take();
        let token = std::mem::take(&mut state.normal_game_token);
        state.normal_game = false;
        if state.remote_monitor {
            state.normal_release_pending = false;
            return;
        }
        let restore = |this: &mut Self| {
            let state = this.clients.get_mut(client).unwrap();
            state.normal_game = true;
            state.normal_requested_mode = requested_mode;
            state.normal_game_token = token;
        };
        // Retire the output only after the remaining topology is active: disconnecting it first can
        // leave the compositor without outputs and retrain a physical link
        if platform().and_then(|p| p.apply_composed_topology).is_none() {
            return restore(self);
        }
        if !self.refresh_unverified_shared_geometry("") {
            // The exact target can go without guessing peer positions once its own capture drained
            if terminate_owned_display(client) == Some(true) {
                self.clients.remove(client);
                return;
            }
            return restore(self);
        }
        if !self.apply_composed() {
            return restore(self);
        }
        if !remove_owned_display(client) {
            restore(self);
            if self.refresh_unverified_shared_geometry("") {
                self.apply_composed();
            }
            return;
        }
        self.clients.remove(client);
    }

    fn release_drained(&mut self) {
        let capture_live = self.has_live_capture();
        if self.shutdown_pending {
            if !capture_live {
                self.finalize_shutdown();
            }
            return;
        }
        if capture_live && self.is_mutation_deferred() {
            return;
        }
        let drained: Vec<String> = self
            .clients
            .iter()
            .filter(|(_, s)| s.normal_release_pending && s.normal_capture_references.is_empty())
            .map(|(uuid, _)| uuid.clone())
            .collect();
        for uuid in drained {
            if self.clients.contains_key(&uuid) {
                self.release_normal_game_identity(&uuid);
            }
        }
        let pending: Vec<String> = self
            .clients
            .iter()
            .filter(|(_, s)| s.monitor_release_pending)
            .map(|(uuid, _)| uuid.clone())
            .collect();
        for uuid in pending {
            let Some(reason) = self
                .clients
                .get(&uuid)
                .map(|s| s.monitor_release_reason.clone())
            else {
                continue;
            };
            self.release_monitor(&uuid, &reason);
            self.forget_if_unowned(&uuid);
        }
    }

    fn release_all_normal(&mut self) {
        for state in self.clients.values_mut() {
            if state.normal_game {
                state.normal_release_pending = true;
            }
        }
        if self.is_mutation_deferred() {
            return;
        }
        let pending: Vec<String> = self
            .clients
            .iter()
            .filter(|(_, s)| s.normal_game && s.normal_release_pending)
            .map(|(uuid, _)| uuid.clone())
            .collect();
        for uuid in pending {
            if self.clients.contains_key(&uuid) {
                self.release_normal_game_identity(&uuid);
            }
        }
    }

    fn forget_if_unowned(&mut self, client: &str) {
        if self.clients.get(client).is_some_and(|s| !s.is_managed()) {
            self.clients.remove(client);
        }
    }

    fn release_monitor(&mut self, client: &str, reason: &str) {
        let Some(_mutation) = begin_mutation() else {
            let state = self.clients.get_mut(client).unwrap();
            state.monitor_release_pending = true;
            state.monitor_release_reason = reason.into();
            return;
        };
        if !self.clients[client].remote_monitor {
            return;
        }
        if self.is_mutation_deferred() {
            let state = self.clients.get_mut(client).unwrap();
            state.monitor_release_pending = true;
            state.monitor_release_reason = reason.into();
            return;
        }
        let state = self.clients.get_mut(client).unwrap();
        let previous = state.clone();
        let preserve_shared_topology = state.normal_game && state.shared_mode_unverified;
        // Both roles of a client share its display: ending either can't remove the other's
        let remove_display = !state.normal_game;
        state.remote_monitor = false;
        state.monitor_requested_mode = None;
        if state.normal_game {
            Self::resolve_effective_mode(client, state);
        }
        // The normal game still owns the connector, so a monitor resume can't seem to reacquire it
        state.lease_held = state.normal_game;
        state.lifecycle = Lifecycle::Released;
        state.warning = reason.into();
        // The retiring normal role owns the connector until its capture drains; its finalizer
        // does every topology and display change
        if state.normal_release_pending && !state.normal_capture_references.is_empty() {
            state.deferred_monitor_reconfiguration = false;
            state.shared_mode_unverified = preserve_shared_topology;
            return;
        }
        let platform = platform();
        let terminate = platform.and_then(|p| p.terminate_owned_display).is_some();
        let restore = |this: &mut Self| {
            let state = this.clients.get_mut(client).unwrap();
            state.restore_monitor(&previous, reason);
            Self::resolve_effective_mode(client, state);
        };
        // Recompose the remaining owners. A failed restore mustn't keep the caller's screen connected.
        if platform.and_then(|p| p.apply_composed_topology).is_some() {
            let geometry_known = self.refresh_unverified_shared_geometry("");
            let applied = geometry_known && self.apply_composed();
            if !applied && geometry_known {
                self.physical_restore_pending = true;
            }
            if !applied && !terminate && (geometry_known || remove_display) {
                return restore(self);
            }
        } else if remove_display && !terminate {
            return restore(self);
        }
        let removed = if !remove_display {
            None
        } else if terminate {
            terminate_owned_display(client)
        } else {
            platform
                .and_then(|p| p.remove_owned_display)
                .map(|_| remove_owned_display(client))
        };
        if removed == Some(false) {
            restore(self);
            if !terminate
                && platform.and_then(|p| p.apply_composed_topology).is_some()
                && self.refresh_unverified_shared_geometry("")
            {
                self.apply_composed();
            }
            return;
        }
        let state = self.clients.get_mut(client).unwrap();
        state.monitor_release_pending = false;
        state.monitor_release_reason.clear();
        state.deferred_monitor_reconfiguration = false;
        state.shared_mode_unverified = preserve_shared_topology;
        let generation = state.generation;
        if generation != 0 {
            let released = self
                .released_monitor_generations
                .entry(client.into())
                .or_default();
            *released = (*released).max(generation);
        }
    }

    /// Ok(ready) or Err(warning) with the state retryable
    fn activate(&mut self, client: &str) -> Result<bool, String> {
        let platform = platform();
        let (Some(create), Some(_), Some(_)) = (
            platform.and_then(|p| p.create_or_reclaim),
            platform.and_then(|p| p.apply_composed_topology),
            platform.and_then(|p| p.get_exact_output),
        ) else {
            return self.retry(
                client,
                false,
                "Remote Monitor runtime wiring is unavailable; ownership was retained for Resume.",
            );
        };
        let finalizes = platform.and_then(|p| p.finalize_mode).is_some();
        // A normal role or a ready monitor may have capture active, pending or paused: their shared
        // output isn't reconfigured until they release it
        let state = &self.clients[client];
        let shared_capture =
            finalizes && (state.normal_game || state.lifecycle == Lifecycle::Ready);
        if !self.refresh_unverified_shared_geometry(client) {
            return self.retry(
                client,
                false,
                "A shared display mode is awaiting verification; topology changes are deferred.",
            );
        }
        let state = self.clients.get_mut(client).unwrap();
        if !state.lease_held && shared_capture {
            // Reuse the output the game capture owns without recreating it or changing its color
            state.lease_held = true;
        } else if !state.lease_held || (!shared_capture && state.deferred_monitor_reconfiguration) {
            state.lifecycle = Lifecycle::Leased;
            let mode = state.get_desired_mode();
            if !unsafe { create(client.into(), state.label.as_str().into(), &mode) } {
                return self.retry(
                    client,
                    false,
                    "The owned virtual display could not be created or reclaimed; Resume will retry the same identity.",
                );
            }
            state.lease_held = true;
        }
        Self::resolve_effective_mode(client, state);
        if shared_capture
            || state.shared_mode_unverified
            || (finalizes && state.deferred_monitor_reconfiguration)
        {
            // Geometry goes before color: a producer may need the topology to apply its HDR state
            let observed = observe_shared_mode(client);
            let mode = state.effective_mode;
            if observed.is_none_or(|o| {
                (o.width, o.height, o.refresh_hz) != (mode.width, mode.height, mode.refresh_hz)
            }) {
                if shared_capture {
                    state.deferred_monitor_reconfiguration = true;
                }
                state.shared_mode_unverified = true;
                if let Some(observed) = observed {
                    state.effective_mode.width = observed.width;
                    state.effective_mode.height = observed.height;
                    state.effective_mode.refresh_hz = observed.refresh_hz;
                }
                return self.retry(
                    client,
                    false,
                    "The shared display does not yet match the requested geometry; Resume will retry.",
                );
            }
            state.shared_mode_unverified = false;
            // The exclusive output's geometry was observed: a later failure needn't recreate it
            if !shared_capture {
                state.deferred_monitor_reconfiguration = false;
            }
        }
        if !self.refresh_unverified_shared_geometry(client) {
            return self.retry(
                client,
                false,
                "A shared display geometry could not be observed; topology changes are deferred.",
            );
        }
        self.clients.get_mut(client).unwrap().lifecycle = Lifecycle::Applying;
        let mut warnings = Vec::new();
        let composed = self.compose(&mut warnings);
        if !apply_composed_topology(&composed) {
            return self.retry(
                client,
                shared_capture,
                "The composed display topology did not apply; existing owners and their displays were retained.",
            );
        }
        let state = self.clients.get_mut(client).unwrap();
        if let Some(finalize) = platform.and_then(|p| p.finalize_mode)
            && !unsafe { finalize(client.into(), &mut state.effective_mode, !shared_capture) }
        {
            return self.retry(
                client,
                shared_capture,
                "The requested client display color state could not be verified; Resume will retry.",
            );
        }
        if let Some(warning) = warnings.into_iter().next() {
            state.warning = warning;
        }
        let Some(output) =
            get_exact_output(client, &state.effective_mode).filter(|o| !o.is_empty())
        else {
            return self.retry(
                client,
                shared_capture,
                "The requested client display is not yet capture-ready. Existing streamed physical or virtual displays remain topology anchors, but capture will wait rather than mirror another screen.",
            );
        };
        state.exact_output = output;
        state.deferred_monitor_reconfiguration = false;
        state.shared_mode_unverified = false;
        state.lifecycle = Lifecycle::Ready;
        state.warning.clear();
        Ok(true)
    }

    fn retry(&mut self, client: &str, unverify: bool, warning: &str) -> Result<bool, String> {
        let state = self.clients.get_mut(client).unwrap();
        if unverify {
            state.deferred_monitor_reconfiguration = true;
            state.shared_mode_unverified = true;
        }
        state.lifecycle = Lifecycle::Retryable;
        state.warning = warning.into();
        Err(state.warning.clone())
    }

    fn get_client_ids(&self, filter: impl Fn(&Client) -> bool) -> Vec<String> {
        self.clients
            .iter()
            .filter(|(_, state)| filter(state))
            .map(|(uuid, _)| uuid.clone())
            .collect()
    }
}

fn observe_shared_mode(client: &str) -> Option<Mode> {
    let observe = platform()?.observe_shared_mode?;
    let mut mode = Mode::default();
    unsafe { observe(client.into(), &mut mode) }.then_some(mode)
}

fn get_exact_output(client: &str, mode: &Mode) -> Option<String> {
    let get = platform()?.get_exact_output?;
    let mut output = Vec::new();
    unsafe { get(client.into(), mode, (&raw mut output).cast(), write_bytes) }
        .then(|| String::from_utf8_lossy(&output).into_owned())
}

fn apply_composed_topology(nodes: &[Node]) -> bool {
    let json = serde_json::to_string(nodes).unwrap();
    platform()
        .and_then(|p| p.apply_composed_topology)
        .is_some_and(|apply| unsafe { apply(json.as_str().into()) })
}

/// True without the callback
fn remove_owned_display(client: &str) -> bool {
    platform()
        .and_then(|p| p.remove_owned_display)
        .is_none_or(|remove| unsafe { remove(client.into()) })
}

fn terminate_owned_display(client: &str) -> Option<bool> {
    platform()
        .and_then(|p| p.terminate_owned_display)
        .map(|terminate| unsafe { terminate(client.into()) })
}

pub fn set_layout(layout: &Value) {
    lock().layout = normalize_layout(layout);
}

/// The saved placement of a normal stream's display against the live anchors: no position keeps
/// the current arrangement; a detached automatic fallback may still ask to be primary
#[cfg_attr(not(windows), allow(dead_code))]
pub fn get_saved_placement(target: &Node, active_nodes: &[Node]) -> (Option<Node>, bool) {
    let coordinator = lock();
    let Some(placement) = get_placements(&coordinator.layout).get(&target.id) else {
        return (None, false);
    };
    if is_automatic_fallback(placement) {
        return (None, get_flag(placement, "primary"));
    }
    if get_flag(placement, "preserve") {
        return (Some(target.clone()), target.primary);
    }
    let anchor_id = get_str(placement, "anchor_id");
    let physical = get_str(placement, "anchor_kind") == "physical";
    let Some(anchor) = active_nodes
        .iter()
        .find(|c| c.active && c.id == anchor_id && c.physical == physical)
    else {
        return (None, false);
    };
    let mut node = target.clone();
    node.primary = get_flag(placement, "primary");
    place_relative(&mut node, anchor, placement);
    let primary = node.primary;
    (Some(node), primary)
}

pub fn set_physical_baseline(nodes: Vec<Node>) {
    lock().physical_baseline = nodes;
}

/// An inventory read, ignored while managed displays own the baseline
pub fn refresh_idle_physical_baseline(nodes: Vec<Node>) {
    let mut coordinator = lock();
    if nodes.is_empty()
        || coordinator.physical_restore_pending
        || coordinator.clients.values().any(Client::is_managed)
    {
        return;
    }
    coordinator.physical_baseline = nodes;
}

/// Managed ownership outlives transports: a retained Remote Monitor stays protected until released
pub fn get_managed_client_ids() -> Vec<String> {
    lock().get_client_ids(Client::is_managed)
}

pub fn get_protected_monitor_ids() -> Vec<String> {
    lock().get_client_ids(|state| state.remote_monitor)
}

/// Recovery belongs to live capture: at its final boundary, the drained normal games without a
/// Remote Monitor
pub fn get_idle_recovery_client_ids(capture_runtime_owned: bool) -> Vec<String> {
    if capture_runtime_owned {
        return Vec::new();
    }
    lock().get_client_ids(|s| {
        s.normal_game && !s.remote_monitor && s.normal_capture_references.is_empty()
    })
}

/// Drained normal games awaiting a failed restore are recovery state, not live owners
pub fn has_live_managed_client() -> bool {
    lock().clients.values().any(|state| {
        state.remote_monitor
            || (state.normal_game
                && (!state.normal_release_pending || !state.normal_capture_references.is_empty()))
    })
}

/// A pending release without capture references is a failed platform apply
pub fn is_normal_capture_draining() -> bool {
    lock()
        .clients
        .values()
        .any(|s| s.normal_release_pending && !s.normal_capture_references.is_empty())
}

pub fn is_generic_cleanup_allowed() -> bool {
    let coordinator = lock();
    !is_output_protected() && !coordinator.clients.values().any(Client::is_managed)
}

/// A physical REVERT may keep a paused game's output but can't disturb a Remote Monitor or an
/// output capture still references
pub fn is_physical_restore_allowed() -> bool {
    let coordinator = lock();
    !is_output_protected()
        && !coordinator
            .clients
            .values()
            .any(|s| s.remote_monitor || !s.normal_capture_references.is_empty())
}

/// (accepted, newly reserved, token)
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub fn reserve_normal_game_identity(client: &str, label: &str, mode: Mode) -> (bool, bool, u64) {
    let Some(_mutation) = begin_mutation() else {
        return (false, false, 0);
    };
    let mut coordinator = lock();
    if coordinator.is_mutation_deferred()
        || client.is_empty()
        || (!coordinator.clients.contains_key(client)
            && coordinator.clients.len() >= coordinator.get_capacity())
    {
        return (false, false, 0);
    }
    let coordinator = &mut *coordinator;
    let state = coordinator.clients.entry(client.into()).or_insert_with(|| {
        coordinator.next_placement_order += 1;
        Client {
            placement_order: coordinator.next_placement_order,
            ..Default::default()
        }
    });
    if state.normal_game && !state.normal_release_pending {
        return (true, false, state.normal_game_token);
    }
    state.label = label.into();
    state.normal_requested_mode = Some(mode);
    if !state.remote_monitor {
        state.effective_mode = mode;
    }
    state.normal_game = true;
    state.normal_release_pending = false;
    coordinator.next_normal_game_token += 1;
    state.normal_game_token = coordinator.next_normal_game_token;
    (true, true, state.normal_game_token)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn reapply_composed_topology() -> bool {
    let Some(_mutation) = begin_mutation() else {
        return false;
    };
    let mut coordinator = lock();
    if coordinator.is_mutation_deferred()
        || platform().and_then(|p| p.apply_composed_topology).is_none()
    {
        return false;
    }
    let finalizes = platform().and_then(|p| p.finalize_mode).is_some();
    for (uuid, state) in &mut coordinator.clients {
        if state.is_managed() {
            let confirmed_hdr = state.effective_mode.hdr;
            Coordinator::resolve_effective_mode(uuid, state);
            // A topology-only reapply doesn't verify color again: a failure stays one
            if finalizes && state.remote_monitor {
                state.effective_mode.hdr = confirmed_hdr;
            }
        }
    }
    coordinator.refresh_unverified_shared_geometry("") && coordinator.apply_composed()
}

/// True only when the caller may retire the output: capture, Remote Monitor or a stale token keep it
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub fn rollback_normal_game_identity(client: &str, token: u64) -> bool {
    let Some(_mutation) = begin_mutation() else {
        return false;
    };
    let mut coordinator = lock();
    let deferred = coordinator.is_mutation_deferred();
    let Some(state) = coordinator
        .clients
        .get_mut(client)
        .filter(|s| s.normal_game && s.normal_game_token == token)
    else {
        return false;
    };
    if deferred || !state.normal_capture_references.is_empty() {
        state.normal_release_pending = true;
        return false;
    }
    state.normal_game = false;
    state.normal_requested_mode = None;
    state.normal_game_token = 0;
    state.normal_release_pending = false;
    if state.remote_monitor {
        return false;
    }
    coordinator.clients.remove(client);
    true
}

pub fn release_normal_game_identity(client: &str, token: u64) {
    let mut coordinator = lock();
    let Some(state) = coordinator
        .clients
        .get_mut(client)
        .filter(|s| s.normal_game && token != 0 && s.normal_game_token == token)
    else {
        return;
    };
    state.normal_release_pending = true;
    if !coordinator.is_mutation_deferred() {
        coordinator.release_normal_game_identity(client);
    }
}

/// A capture's reference to its game's output, released after joining the capture under the
/// stream lifecycle gate so that releasing it never changes the topology
pub struct CaptureReference {
    client: String,
    token: u64,
}

impl Drop for CaptureReference {
    fn drop(&mut self) {
        let mut coordinator = lock();
        if let Some(state) = coordinator.clients.get_mut(&self.client)
            && let Some(count) = state.normal_capture_references.get_mut(&self.token)
        {
            *count -= 1;
            if *count == 0 {
                state.normal_capture_references.remove(&self.token);
            }
        }
    }
}

pub fn retain_normal_game_capture(client: &str, token: u64) -> Option<CaptureReference> {
    let mut coordinator = lock();
    let state = coordinator.clients.get_mut(client).filter(|s| {
        s.normal_game && token != 0 && s.normal_game_token == token && !s.normal_release_pending
    })?;
    *state.normal_capture_references.entry(token).or_default() += 1;
    Some(CaptureReference {
        client: client.into(),
        token,
    })
}

pub fn release_drained_normal_game_identities() {
    lock().release_drained();
}

pub fn release_all_normal_game_identities() {
    lock().release_all_normal();
}

/// Under the stream lifecycle gate: a desktop launch without an app ends once every transport drained
pub fn release_idle_normal_game_identities(app_running: bool, capture_runtime_owned: bool) {
    let mut coordinator = lock();
    if !app_running && !capture_runtime_owned {
        coordinator.release_all_normal();
    } else {
        coordinator.release_drained();
    }
}

/// After a guarded physical restoration succeeded, under the stream lifecycle gate
pub fn complete_restored_normal_game_cleanup() {
    let mut coordinator = lock();
    if is_output_protected() {
        return;
    }
    coordinator.clients.retain(|_, s| {
        !(s.normal_game
            && s.normal_release_pending
            && s.normal_capture_references.is_empty()
            && !s.remote_monitor)
    });
}

pub fn activate_or_resume(client: &str, label: &str, mode: Mode, generation: u64) -> MonitorState {
    let Some(_mutation) = begin_mutation() else {
        return MonitorState::retry("Existing target borrowers hold display leases.");
    };
    let mut coordinator = lock();
    if !coordinator.refresh_unverified_shared_geometry(client) {
        return MonitorState::retry(
            "A shared display mode is awaiting verification; topology changes are deferred.",
        );
    }
    let observed = coordinator
        .observed_monitor_generations
        .entry(client.into())
        .or_default();
    if generation < *observed {
        return MonitorState::retry("A newer Remote Monitor generation was already observed.");
    }
    *observed = generation;
    if coordinator.is_mutation_deferred() {
        return MonitorState::retry(
            "Remote display changes are waiting for active capture to drain.",
        );
    }
    if coordinator
        .released_monitor_generations
        .get(client)
        .is_some_and(|released| generation <= *released)
    {
        return MonitorState::retry("This Remote Monitor generation was already released.");
    }
    let capacity = coordinator.get_capacity();
    if !coordinator.clients.contains_key(client) && coordinator.clients.len() >= capacity {
        return MonitorState::retry(format!(
            "Remote display capacity is {capacity} paired-client identities."
        ));
    }
    let finalizes = platform().and_then(|p| p.finalize_mode).is_some();
    let coordinator = &mut *coordinator;
    let state = coordinator.clients.entry(client.into()).or_insert_with(|| {
        coordinator.next_placement_order += 1;
        Client {
            placement_order: coordinator.next_placement_order,
            ..Default::default()
        }
    });
    if state.monitor_release_pending {
        if generation <= state.generation {
            return MonitorState::retry(
                "The previous Remote Monitor release is still being finalized.",
            );
        }
        state.monitor_release_pending = false;
        state.monitor_release_reason.clear();
    }
    if generation < state.generation {
        return MonitorState::retry("A newer Remote Monitor generation is already active.");
    }
    // A retry mustn't advance ownership while the previous capture may still run, or a stale
    // transport loss couldn't protect that output from a later HDR transition
    if finalizes && state.remote_monitor && state.lifecycle == Lifecycle::Ready {
        return MonitorState::retry("The previous Remote Monitor transport has not drained.");
    }
    if finalizes
        && state.lease_held
        && state.monitor_requested_mode.is_none_or(|requested| {
            (requested.width, requested.height, requested.refresh_hz)
                != (mode.width, mode.height, mode.refresh_hz)
        })
    {
        state.deferred_monitor_reconfiguration = true;
    }
    state.generation = generation;
    state.label = label.into();
    state.monitor_requested_mode = Some(mode);
    state.effective_mode = mode;
    state.remote_monitor = true;
    let result = coordinator.activate(client);
    let state = &coordinator.clients[client];
    MonitorState {
        accepted: true,
        ready: result == Ok(true),
        retryable: state.lifecycle == Lifecycle::Retryable,
        output: state.exact_output.clone(),
        error: result.err().unwrap_or_default(),
        hdr_enabled: state.effective_mode.hdr,
    }
}

pub fn snapshot_monitor(client: &str, generation: u64) -> MonitorState {
    let coordinator = lock();
    let Some(state) = coordinator
        .clients
        .get(client)
        .filter(|s| s.generation == generation && s.remote_monitor)
    else {
        return MonitorState::default();
    };
    MonitorState {
        accepted: true,
        ready: state.lifecycle == Lifecycle::Ready,
        retryable: state.lifecycle == Lifecycle::Retryable,
        output: state.exact_output.clone(),
        error: state.warning.clone(),
        hdr_enabled: state.effective_mode.hdr,
    }
}

pub fn release_monitor(client: &str, generation: u64, reason: &str) -> bool {
    let mut coordinator = lock();
    if coordinator
        .clients
        .get(client)
        .is_none_or(|s| s.generation != generation)
    {
        return true;
    }
    coordinator.release_monitor(client, reason);
    let released = !coordinator.clients[client].remote_monitor;
    coordinator.forget_if_unowned(client);
    released
}

pub fn notify_transport_lost(client: &str, generation: u64) {
    let mut coordinator = lock();
    if let Some(state) = coordinator
        .clients
        .get_mut(client)
        .filter(|s| s.generation == generation)
    {
        state.lifecycle = Lifecycle::Retryable;
        state.warning = "Transport was lost; Remote Monitor ownership and desired settings were retained for Resume.".into();
    }
}

/// Releases the monitor role; a normal game keeps its ownership until its teardown releases it
pub fn unpair_client(client: &str) {
    let mut coordinator = lock();
    if coordinator.clients.contains_key(client) {
        coordinator.release_monitor(client, "Remote Monitor was disconnected.");
        coordinator.forget_if_unowned(client);
    }
}

/// Distinguishes no owners from a failed, still pending shutdown
pub fn is_shutdown_complete() -> bool {
    let coordinator = lock();
    !coordinator.shutdown_pending
        && !coordinator.physical_restore_pending
        && coordinator.clients.is_empty()
}

/// Drops the runtime state; preserving hands every display untouched to a successor host
pub fn shutdown(preserve_owned_displays: bool) {
    let mut coordinator = lock();
    if preserve_owned_displays {
        coordinator.clients.clear();
        coordinator.observed_monitor_generations.clear();
        coordinator.released_monitor_generations.clear();
        coordinator.physical_restore_pending = false;
        coordinator.shutdown_pending = false;
        return;
    }
    coordinator.shutdown_pending = true;
    if coordinator.has_live_capture() {
        for state in coordinator.clients.values_mut() {
            if state.normal_game {
                state.normal_release_pending = true;
            }
        }
        return;
    }
    coordinator.finalize_shutdown();
}

fn get_plaintext_warning() -> String {
    let Some(get) = platform().and_then(|p| p.get_plaintext_warning) else {
        return String::new();
    };
    let mut warning = Vec::new();
    unsafe { get((&raw mut warning).cast(), write_bytes) };
    String::from_utf8_lossy(&warning).into_owned()
}

/// The display layout page: the composed nodes, the saved layout and the paired clients
pub fn describe() -> Value {
    let clients = clients::describe_all();
    let layout =
        normalize_layout(&serde_json::from_str(&clients::get_layout()).unwrap_or_default());
    let coordinator = lock();
    let mut warnings = Vec::new();
    let nodes: Vec<Value> = coordinator
        .compose(&mut warnings)
        .iter()
        .map(|node| {
            let mode = node.get_mode();
            let position = json!({ "x": node.x, "y": node.y });
            json!({
                "active": node.active,
                "current_position": position,
                "desired_position": position,
                "id": node.id,
                "kind": if node.physical { "physical" } else { "client" },
                "label": node.label,
                "mode": {
                    "hdr": mode.hdr,
                    "height": mode.height,
                    "refresh_hz": mode.refresh_hz,
                    "width": mode.width,
                },
                "primary": node.primary,
            })
        })
        .collect();
    let mut result = json!({
        "capacity": { "max": coordinator.get_capacity(), "used": coordinator.clients.len() },
        "clients": clients,
        "layout": layout,
        "nodes": nodes,
        "status": true,
        "version": LAYOUT_VERSION,
        "warnings": warnings,
    });
    if !coordinator.clients.is_empty() {
        let warning = get_plaintext_warning();
        let runtime: Map<String, Value> = coordinator
            .clients
            .iter()
            .map(|(uuid, state)| {
                let runtime = json!({
                    "lease_held": state.lease_held,
                    "lifecycle": state.lifecycle.get_name(),
                    "plaintext_rtsp_warning": warning,
                    "ready": state.lifecycle == Lifecycle::Ready,
                    "retryable": state.lifecycle == Lifecycle::Retryable,
                    "warning": state.warning,
                });
                (uuid.clone(), runtime)
            })
            .collect();
        let result = result.as_object_mut().unwrap();
        result.insert("runtime".into(), runtime.into());
        result.sort_keys();
    }
    result
}

/// Validates a layout against the paired clients and known monitors, then saves and applies it
pub fn save_layout(layout: &Value) -> Result<(), &'static str> {
    let _layout = lock_layout();
    let physical_ids = lock().get_physical_ids();
    let known: Vec<String> = clients::list().into_iter().map(|c| c.uuid).collect();
    validate_layout(layout, &known, &physical_ids)?;
    let canonical = normalize_layout(layout);
    clients::set_layout(canonical.to_string());
    clients::save_state();
    set_layout(&canonical);
    Ok(())
}

impl Coordinator {
    fn get_physical_ids(&self) -> Vec<String> {
        self.physical_baseline
            .iter()
            .filter(|node| node.physical)
            .map(|node| node.id.clone())
            .collect()
    }
}

/// Unpairs a client, detaching the placements anchored to it
pub fn remove_client(uuid: &str) -> bool {
    let _layout = lock_layout();
    if !clients::remove(uuid) {
        return false;
    }
    let layout = remove_client_from_layout(
        &serde_json::from_str(&clients::get_layout()).unwrap_or_default(),
        uuid,
    );
    clients::set_layout(layout.to_string());
    set_layout(&layout);
    true
}

/// Unpairs every client, returning their UUIDs
pub fn clear_clients() -> Option<Vec<String>> {
    let _layout = lock_layout();
    let uuids = clients::clear()?;
    set_layout(&Value::Null);
    Some(uuids)
}
