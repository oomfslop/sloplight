//! Remote Input and Remote Monitor: the synthetic catalogue controls, their owners and confirmations

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use log::warn;
use serde_json::{Map, Value, json};

use crate::apps::{self, App, parse_int_prefix};

pub const MONITOR_UUID: &str = "9a1c5a25-58fe-40e0-b9aa-7d3f00000005";
pub const INPUT_UUID: &str = "9a1c5a25-58fe-40e0-b9aa-7d3f00000006";

/// remote_session::role_e
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum Role {
    #[default]
    None,
    Input,
    Monitor,
    Game,
}

impl From<u8> for Role {
    fn from(value: u8) -> Self {
        match value {
            1 => Role::Input,
            2 => Role::Monitor,
            3 => Role::Game,
            _ => Role::None,
        }
    }
}

/// remote_session::control_e
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Control {
    None,
    Resume,
    DisconnectMonitor,
    DisconnectInput,
    Terminate,
    Monitor,
    Input,
    RunningGame,
}

impl From<u8> for Control {
    fn from(value: u8) -> Self {
        match value {
            1 => Control::Resume,
            2 => Control::DisconnectMonitor,
            3 => Control::DisconnectInput,
            4 => Control::Terminate,
            5 => Control::Monitor,
            6 => Control::Input,
            7 => Control::RunningGame,
            _ => Control::None,
        }
    }
}

struct Identity {
    control: Control,
    primary: i32,
    secondary: i32,
    legacy: i32,
    uuid: &'static str,
}

// One authority for every fixed wire identity, including cached old tiles.
// Keep the terminate ID stable so clients with a cached app tile keep
// resolving the control after its user-facing name changes to Terminate.
const IDENTITIES: [Identity; 7] = [
    Identity {
        control: Control::Resume,
        primary: 2147483501,
        secondary: 2147483511,
        legacy: 2147483601,
        uuid: "9a1c5a25-58fe-40e0-b9aa-7d3f00000001",
    },
    Identity {
        control: Control::DisconnectMonitor,
        primary: 2147483502,
        secondary: 0,
        legacy: 2147483602,
        uuid: "9a1c5a25-58fe-40e0-b9aa-7d3f00000002",
    },
    Identity {
        control: Control::DisconnectInput,
        primary: 2147483503,
        secondary: 0,
        legacy: 2147483603,
        uuid: "9a1c5a25-58fe-40e0-b9aa-7d3f00000003",
    },
    Identity {
        control: Control::Terminate,
        primary: 2147483504,
        secondary: 2147483514,
        legacy: 2147483604,
        uuid: "9a1c5a25-58fe-40e0-b9aa-7d3f00000004",
    },
    Identity {
        control: Control::Monitor,
        primary: 2147483505,
        secondary: 2147483515,
        legacy: 2147483605,
        uuid: MONITOR_UUID,
    },
    Identity {
        control: Control::Input,
        primary: 2147483506,
        secondary: 2147483516,
        legacy: 2147483606,
        uuid: INPUT_UUID,
    },
    Identity {
        control: Control::RunningGame,
        primary: 2147483507,
        secondary: 0,
        legacy: 0,
        uuid: "9a1c5a25-58fe-40e0-b9aa-7d3f00000007",
    },
];

fn get_identity(control: Control) -> Option<&'static Identity> {
    IDENTITIES
        .iter()
        .find(|identity| identity.control == control)
}

pub fn is_control_uuid(uuid: &str) -> bool {
    IDENTITIES
        .iter()
        .any(|identity| identity.uuid.eq_ignore_ascii_case(uuid))
}

/// A catalogue row as the remote session policy sees it
#[derive(Clone, Default, Debug)]
pub struct Tile {
    pub id: i32,
    pub uuid: String,
    pub title: String,
    pub synthetic: bool,
    pub monitor_profile: bool,
    /// Retained configured numeric identities participate in synthetic allocation
    pub id_aliases: Vec<String>,
}

pub fn get_configured(apps: &[App]) -> Vec<Tile> {
    apps.iter()
        .map(|app| Tile {
            id: parse_int_prefix(&app.id).unwrap_or(0),
            uuid: app.uuid.clone(),
            title: app.name.clone(),
            synthetic: false,
            monitor_profile: app.remote_monitor_profile,
            id_aliases: app.id_aliases.clone(),
        })
        .collect()
}

fn is_configured_identity(id: i32, configured: &[Tile]) -> bool {
    let numeric = id.to_string();
    configured
        .iter()
        .any(|app| app.id == id || app.id_aliases.contains(&numeric))
}

pub fn identify(id: i32, uuid: &str) -> Control {
    // A numeric fixed control has one meaning even if a stale request also
    // supplies an unrelated UUID. Zero is never a numeric control identity.
    if id > 0
        && let Some(identity) = IDENTITIES
            .iter()
            .find(|identity| [identity.primary, identity.secondary, identity.legacy].contains(&id))
    {
        return identity.control;
    }
    IDENTITIES
        .iter()
        .find(|identity| identity.uuid == uuid)
        .map_or(Control::None, |identity| identity.control)
}

/// Contextual numeric identities use the same complete configured snapshot
/// (including aliases) as projection. An explicit configured UUID is never a
/// contextual running-game identity.
pub fn identify_in(id: i32, uuid: &str, running_app_id: i32, configured: &[Tile]) -> Control {
    let control = identify(id, uuid);
    if control != Control::None {
        return control;
    }
    // Configured UUIDs and their current/retained numeric IDs keep their normal
    // meaning. Only an unoccupied numeric-only tile is a contextual control.
    if !uuid.is_empty() || is_configured_identity(id, configured) {
        return Control::None;
    }
    if running_app_id > 0 && id == get_running_game_id(running_app_id, configured) {
        Control::RunningGame
    } else {
        Control::None
    }
}

pub fn create_synthetic(control: Control) -> Tile {
    let title = match control {
        Control::Resume => "Resume",
        Control::DisconnectMonitor => "Disconnect Monitor",
        Control::DisconnectInput => "Disconnect Input",
        Control::Terminate => "Terminate",
        Control::Monitor => "Remote Monitor",
        Control::Input => "Remote Input",
        _ => return Tile::default(),
    };
    let identity = get_identity(control).unwrap();
    Tile {
        id: identity.primary,
        uuid: identity.uuid.into(),
        title: title.into(),
        synthetic: true,
        ..Tile::default()
    }
}

fn create_secondary(control: Control) -> Tile {
    let mut tile = create_synthetic(control);
    let rank = match control {
        Control::Monitor => "    ",
        Control::Input => "   ",
        Control::Resume => "  ",
        _ => " ",
    };
    tile.id = get_identity(control).unwrap().secondary;
    tile.title = format!("{rank}{}", tile.title);
    tile
}

pub fn get_running_game_id(app_id: i32, configured: &[Tile]) -> i32 {
    // Preserve the previous app/art-derived ID whenever unambiguous. Probe
    // deterministically past fixed controls, configured current IDs and safe
    // aliases. The same complete snapshot is used by projection and routing.
    const POSITIVE: u32 = 0x7fffffff;
    let source = app_id as u32 & POSITIVE;
    let mut candidate = (source ^ 0x40000000) & POSITIVE;
    while candidate == source
        || candidate == 0
        || identify(candidate as i32, "") != Control::None
        || is_configured_identity(candidate as i32, configured)
    {
        candidate = if candidate == POSITIVE {
            1
        } else {
            candidate + 1
        };
    }
    candidate as i32
}

fn create_running_game(game: &Tile, configured: &[Tile]) -> Tile {
    // Moonlight clients commonly alphabetize the received catalogue. Ranked
    // leading spaces keep this resume-only duplicate first, followed by
    // Remote Monitor, Remote Input, Resume, and Terminate, without changing
    // visible labels.
    Tile {
        id: get_running_game_id(game.id, configured),
        uuid: get_identity(Control::RunningGame).unwrap().uuid.into(),
        title: format!("     {}", game.title),
        synthetic: true,
        ..Tile::default()
    }
}

pub fn get_artwork(control: Control) -> Option<&'static str> {
    Some(match control {
        Control::Resume => "resume.png",
        Control::DisconnectMonitor => "disconnect-remote-monitor.png",
        Control::DisconnectInput => "disconnect-remote-input.png",
        Control::Terminate => "terminate.png",
        Control::Monitor => "remote-monitor.png",
        Control::Input => "remote-input.png",
        _ => return None,
    })
}

/// Host controls presented through Moonlight's launch UI, not streamable
/// applications. Apollo established 410 as the deliberate launch failure that
/// completes the action and displays its message instead of making Moonlight
/// wait for a nonexistent RTSP session URL.
pub fn get_completion(control: Control) -> Option<&'static std::ffi::CStr> {
    match control {
        Control::DisconnectMonitor => Some(c"Remote Monitor disconnected successfully."),
        Control::DisconnectInput => Some(c"Remote Input disconnected successfully."),
        Control::Terminate => {
            Some(c"Active stream terminated. Remote Monitor and Remote Input remain connected.")
        }
        _ => None,
    }
}

fn is_reserved_name(name: &str) -> bool {
    let name = name.trim_start_matches([' ', '\t', '\r', '\n']);
    ["Remote Input", "Remote Monitor", "Terminate"]
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
}

/// The configured game running on the host
#[derive(Default)]
pub struct Game {
    pub running: bool,
    pub owner: String,
    pub generation: u64,
    pub app: Tile,
}

impl Game {
    fn is_owned_by(&self, client: &str) -> bool {
        self.running && !client.is_empty() && client == self.owner
    }
}

pub fn exposes_active_game(client: &str, game: &Game, owner: Role, replacement: bool) -> bool {
    game.running && (replacement || (owner == Role::None && game.is_owned_by(client)))
}

pub fn project(client: &str, game: &Game, owner: Role, configured: &[Tile]) -> Vec<Tile> {
    let uuids: Vec<String> = configured.iter().map(|app| app.uuid.clone()).collect();
    let visible = configured.iter().filter(|app| {
        if app.monitor_profile && apps::get_profile_uuid_error(&app.uuid, &uuids).is_some() {
            return false;
        }
        !matches!(identify(0, &app.uuid), Control::Input | Control::Monitor)
            && (app.monitor_profile || !is_reserved_name(&app.title))
    });
    if owner == Role::Monitor {
        return vec![
            create_synthetic(Control::Resume),
            create_synthetic(Control::DisconnectMonitor),
        ];
    }
    // Secondary clients are told the host is free so they can choose any
    // configured app. Keep that complete catalogue, but add a distinct,
    // resume-only copy of the active game at the front. The configured copy
    // remains available under its normal identity.
    if game.running && !game.is_owned_by(client) {
        let mut catalogue = vec![
            create_running_game(&game.app, configured),
            create_secondary(Control::Resume),
            create_secondary(Control::Terminate),
        ];
        catalogue.extend(visible.cloned());
        catalogue.push(create_secondary(Control::Input));
        catalogue.push(create_secondary(Control::Monitor));
        return catalogue;
    }
    // Moonlight refreshes the catalogue before asynchronous input teardown
    // completes, then caches it. Keep the owner's Remote Input tile visible
    // so leaving a stream does not remove its reconnect entry.
    let mut catalogue: Vec<Tile> = visible.cloned().collect();
    catalogue.push(create_synthetic(Control::Input));
    catalogue.push(create_synthetic(Control::Monitor));
    catalogue
}

#[repr(C)]
#[derive(Default)]
pub struct Dispatch {
    pub allowed: bool,
    pub resume: bool,
    pub terminate: bool,
    pub already_complete: bool,
    pub resume_role: Role,
}

/// A paired caller's request for a control
pub fn dispatch(control: Control, owner: Role, game_running: bool) -> Dispatch {
    let mut result = Dispatch::default();
    match control {
        Control::Resume | Control::RunningGame => {
            result.allowed = game_running || owner == Role::Monitor;
            result.resume = result.allowed;
            if result.allowed {
                result.resume_role = if owner == Role::Monitor {
                    Role::Monitor
                } else {
                    Role::Game
                };
            }
        }
        // As with Monitor, only this caller's ownership is passed here. The
        // launch path retires its previous input generation before admission.
        Control::Input => result.allowed = matches!(owner, Role::None | Role::Input),
        // Moonlight may retry a slow /launch request or invoke a cached Remote
        // Monitor tile after ownership has already been published. For the
        // same paired client this is an idempotent activation retry, not a
        // permission failure. Another client's owner is never passed here.
        Control::Monitor => {
            result.allowed = matches!(owner, Role::None | Role::Monitor);
            result.resume = owner == Role::Monitor;
            if result.resume {
                result.resume_role = Role::Monitor;
            }
        }
        Control::Terminate => {
            result.allowed = game_running;
            result.terminate = game_running;
        }
        Control::DisconnectMonitor | Control::DisconnectInput => {
            let role = if control == Control::DisconnectMonitor {
                Role::Monitor
            } else {
                Role::Input
            };
            result.allowed = owner == role || owner == Role::None;
            result.already_complete = owner == Role::None;
        }
        Control::None => {}
    }
    result
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A client may launch an advertised running-game tile after a catalogue
/// refresh has removed it. Its original target is retained for that client.
static CACHED_TILES: LazyLock<Mutex<HashMap<String, Vec<CachedTile>>>> =
    LazyLock::new(Default::default);

struct CachedTile {
    tile_id: i32,
    game: Tile,
}

fn is_same_target(cached: &Tile, other: &Tile) -> bool {
    if cached.uuid.is_empty() {
        other.uuid.is_empty() && cached.id == other.id && cached.title == other.title
    } else {
        cached.uuid == other.uuid
    }
}

pub fn remember_tile(client: &str, tile_id: i32, game: &Tile) {
    if client.is_empty() || tile_id <= 0 || identify(tile_id, "") != Control::None || game.id <= 0 {
        return;
    }
    let mut clients = lock(&CACHED_TILES);
    let entries = clients.entry(client.into()).or_default();
    if let Some(cached) = entries
        .iter_mut()
        .find(|cached| cached.tile_id == tile_id && is_same_target(game, &cached.game))
    {
        cached.game = game.clone();
        return;
    }
    // A paired client cannot grow this cache without bound by cycling covers.
    if entries.len() == 1024 {
        entries.remove(0);
    }
    entries.push(CachedTile {
        tile_id,
        game: game.clone(),
    });
}

pub enum CachedGame {
    Unknown,
    Resolved(Tile),
    Unavailable,
}

pub fn resolve_tile(
    client: &str,
    tile_id: i32,
    tile_uuid: &str,
    configured: &[Tile],
) -> CachedGame {
    let running_uuid = get_identity(Control::RunningGame).unwrap().uuid;
    if client.is_empty()
        || (!tile_uuid.is_empty() && tile_uuid != running_uuid)
        || (tile_id <= 0 && tile_uuid.is_empty())
        || (tile_id > 0 && identify(tile_id, "") != Control::None)
    {
        return CachedGame::Unknown;
    }
    // Numeric-only requests for a configured ID or retained alias always use
    // that configured app, even if a stale tile once occupied the same ID.
    if tile_id > 0 && tile_uuid.is_empty() && is_configured_identity(tile_id, configured) {
        return CachedGame::Unknown;
    }
    let clients = lock(&CACHED_TILES);
    let Some(entries) = clients.get(client) else {
        return CachedGame::Unknown;
    };
    let mut found: Option<&Tile> = None;
    for CachedTile { game: cached, .. } in entries
        .iter()
        .filter(|cached| tile_id <= 0 || cached.tile_id == tile_id)
    {
        if found.is_some_and(|found| !is_same_target(cached, found)) {
            return CachedGame::Unavailable;
        }
        found = Some(cached);
    }
    let Some(found) = found else {
        return CachedGame::Unknown;
    };
    // An explicit synthetic UUID identifies a conflicting stale tile.
    if tile_id > 0 && is_configured_identity(tile_id, configured) {
        return CachedGame::Unavailable;
    }
    let mut targets = configured.iter().filter(|app| is_same_target(found, app));
    match (targets.next(), targets.next()) {
        (Some(app), None) if !app.monitor_profile => CachedGame::Resolved(app.clone()),
        _ => CachedGame::Unavailable,
    }
}

/// Moonlight refreshes the app catalogue after the first synthetic launch
/// failure before the user can launch Terminate again. That round trip can
/// exceed ten seconds on mobile clients even when the second launch is
/// immediate from the user's perspective.
const CONFIRMATION_WINDOW: Duration = Duration::from_secs(60);

pub struct Confirmation {
    generation: u64,
    app_id: i32,
    expires_at: Instant,
}

type Confirmations = LazyLock<Mutex<HashMap<String, Confirmation>>>;

pub static TERMINATIONS: Confirmations = LazyLock::new(Default::default);
pub static APP_REPLACEMENTS: Confirmations = LazyLock::new(Default::default);

/// Confirms a pending request, or arms it and returns false
pub fn confirm(confirmations: &Confirmations, client: &str, generation: u64, app_id: i32) -> bool {
    let now = Instant::now();
    let mut confirmations = lock(confirmations);
    if let Some(pending) = confirmations.remove(client)
        && pending.generation == generation
        && pending.app_id == app_id
        && pending.expires_at > now
    {
        return true;
    }
    confirmations.insert(
        client.into(),
        Confirmation {
            generation,
            app_id,
            expires_at: now + CONFIRMATION_WINDOW,
        },
    );
    false
}

pub fn clear(confirmations: &Confirmations, client: &str) {
    lock(confirmations).remove(client);
}

pub fn is_replacement_pending(client: &str, generation: u64) -> bool {
    let mut confirmations = lock(&APP_REPLACEMENTS);
    let Some(pending) = confirmations.get(client) else {
        return false;
    };
    if pending.generation == generation && pending.expires_at > Instant::now() {
        return true;
    }
    confirmations.remove(client);
    false
}

struct Owner {
    generation: u64,
    /// Explicit profiles keep the application snapshot accepted with them, so
    /// editing or deleting a configured profile cannot retarget ownership
    monitor_profile: Option<Value>,
}

static OWNERS: LazyLock<Mutex<HashMap<(String, Role), Owner>>> = LazyLock::new(Default::default);

pub fn get_owner_role(client: &str) -> Role {
    let owners = lock(&OWNERS);
    [Role::Monitor, Role::Input]
        .into_iter()
        .find(|role| owners.contains_key(&(client.to_owned(), *role)))
        .unwrap_or(Role::None)
}

pub fn has_owners() -> bool {
    !lock(&OWNERS).is_empty()
}

pub fn get_owner_generation(client: &str, role: Role) -> Option<u64> {
    lock(&OWNERS)
        .get(&(client.to_owned(), role))
        .map(|owner| owner.generation)
}

pub fn remember_owner(client: &str, role: Role, generation: u64, monitor_profile: Option<Value>) {
    lock(&OWNERS).insert(
        (client.into(), role),
        Owner {
            generation,
            monitor_profile,
        },
    );
}

pub fn forget_owner(client: &str, role: Role, generation: u64) -> bool {
    let mut owners = lock(&OWNERS);
    let key = (client.to_owned(), role);
    if owners
        .get(&key)
        .is_none_or(|owner| owner.generation != generation)
    {
        return false;
    }
    owners.remove(&key);
    true
}

pub fn forget_client(client: &str) {
    {
        let mut owners = lock(&OWNERS);
        owners.remove(&(client.to_owned(), Role::Monitor));
        owners.remove(&(client.to_owned(), Role::Input));
    }
    clear(&APP_REPLACEMENTS, client);
}

pub fn get_monitor_owners() -> Vec<(String, u64)> {
    lock(&OWNERS)
        .iter()
        .filter(|((_, role), _)| *role == Role::Monitor)
        .map(|((client, _), owner)| (client.clone(), owner.generation))
        .collect()
}

/// The profile a Remote Monitor or Input request uses: the selected configured
/// profile, the retained one for a generic resume, else the builtin control.
/// None when a monitor request conflicts with the retained profile.
pub fn select_profile(client: &str, selected: &str, resume: bool, monitor: bool) -> Option<Value> {
    let retained = monitor
        .then(|| {
            lock(&OWNERS)
                .get(&(client.to_owned(), Role::Monitor))
                .and_then(|owner| owner.monitor_profile.clone())
        })
        .flatten();
    let retained_uuid = retained.as_ref().map(|profile| profile["uuid"].clone());
    let uuid = match (selected, &retained_uuid) {
        ("", Some(Value::String(uuid))) if resume => uuid.clone(),
        ("", _) => if monitor { MONITOR_UUID } else { INPUT_UUID }.into(),
        (selected, _) => selected.into(),
    };
    let published = apps::get_published();
    let app = published.iter().find(|app| app.uuid == uuid);
    let mut requested = Map::new();
    requested.insert("uuid".into(), uuid.clone().into());
    requested.insert(
        "config_overrides".into(),
        app.map_or_else(|| json!({}), |app| app.config_overrides.clone().into()),
    );
    if let Some(target) = app.and_then(|app| app.monitor_target.clone()) {
        requested.insert("remote-monitor-target".into(), target);
    }
    let requested = Value::Object(requested);
    let Some(retained) = retained else {
        return Some(requested);
    };
    if retained["uuid"] != uuid.as_str() {
        return None;
    }
    // The built-in Monitor retains its existing live-configuration semantics.
    // Explicit profiles use their accepted application snapshot until release.
    Some(if uuid == MONITOR_UUID {
        requested
    } else {
        retained
    })
}

/// Whether the web UI removed the builtin Remote Input or Remote Monitor app
pub fn is_removed(control: Control) -> bool {
    let key = match control {
        Control::Input => "input",
        Control::Monitor => "monitor",
        _ => return false,
    };
    let _lock = crate::apps_api::FileLock::acquire();
    let tree = std::fs::read_to_string(apps::get_path())
        .map_err(|e| e.to_string())
        .and_then(|content| apps::parse_file(&content));
    match tree {
        Ok(tree) => tree["removed-system-apps"]
            .as_object()
            .is_some_and(|removed| removed.contains_key(key)),
        Err(e) => {
            warn!("Unable to read system app visibility: {e}");
            false
        }
    }
}
