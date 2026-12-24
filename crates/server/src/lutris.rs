//! Lutris catalog discovery, launch commands, catalog sync and the web UI's Lutris endpoints

use std::collections::{HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::artwork;
#[cfg(target_os = "linux")]
use crate::providers::Tracker;
use crate::providers::{self, AutoSync, Exclusion, generic};
use crate::steam::SESSION_EXEC;

#[derive(Default, Clone)]
pub struct Game {
    pub id: i64,
    /// Opaque local-art revision supplied by the session-user scanner
    pub session_artwork_revision: String,
    /// lutris:<id>, or steam:<appid> for Steam-backed records
    pub stable_id: String,
    pub name: String,
    pub slug: String,
    pub runner: String,
    pub platform: String,
    pub directory: PathBuf,
    pub config_path: String,
    pub service: String,
    pub service_id: String,
    /// Lutris' portrait cover and square launcher icon
    pub artwork_path: PathBuf,
    pub icon_path: PathBuf,
    /// The client-compatible managed PNG
    pub image_path: PathBuf,
    pub last_played: i64,
    pub playtime_seconds: f64,
}

impl Game {
    pub fn is_steam_backed(&self) -> bool {
        self.runner.eq_ignore_ascii_case("steam") || self.service.eq_ignore_ascii_case("steam")
    }
}

fn find_first(base: &Path, slug: &str, extensions: &[&str]) -> PathBuf {
    extensions
        .iter()
        .map(|extension| base.join(format!("{slug}{extension}")))
        .find(|candidate| candidate.is_file())
        .unwrap_or_default()
}

pub fn get_default_database_path() -> PathBuf {
    if !cfg!(target_os = "linux") || providers::is_machine_host() {
        return PathBuf::new();
    }
    let env = |name| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(candidate) = env("XDG_DATA_HOME")
        .map(|xdg| xdg.join("lutris/pga.db"))
        .filter(|c| c.is_file())
    {
        return candidate;
    }
    env("HOME")
        .and_then(|home| {
            [
                ".local/share/lutris/pga.db",
                ".var/app/net.lutris.Lutris/data/lutris/pga.db",
            ]
            .into_iter()
            .map(|relative| home.join(relative))
            .find(|candidate| candidate.is_file())
        })
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
fn get_machine_catalog() -> Option<std::sync::Arc<crate::provider_scan::LutrisCatalog>> {
    use std::sync::{Arc, Mutex};
    use std::time::Instant;
    static CACHE: Mutex<Option<(Instant, Option<Arc<crate::provider_scan::LutrisCatalog>>)>> =
        Mutex::new(None);
    providers::get_cached(&CACHE, || {
        crate::provider_scan::scan_lutris_session().map(Arc::new)
    })
}

pub fn is_database_available() -> bool {
    #[cfg(target_os = "linux")]
    if providers::is_machine_host() {
        return get_machine_catalog().is_some_and(|catalog| catalog.database_available);
    }
    !get_default_database_path().as_os_str().is_empty()
}

/// Whether a missing catalog is a valid empty one rather than a broker or scanner failure
fn is_discovery_ready() -> bool {
    #[cfg(target_os = "linux")]
    if providers::is_machine_host() {
        return get_machine_catalog().is_some();
    }
    true
}

pub fn discover(database: Option<&Path>) -> Vec<Game> {
    #[cfg(target_os = "linux")]
    if providers::is_machine_host() {
        return get_machine_catalog()
            .filter(|catalog| catalog.database_available)
            .map(|catalog| catalog.games.clone())
            .unwrap_or_default();
    }
    let database = database.map_or_else(get_default_database_path, Path::to_path_buf);
    if database.as_os_str().is_empty() {
        return Vec::new();
    }
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_FULL_MUTEX;
    let Ok(connection) = rusqlite::Connection::open_with_flags(&database, flags) else {
        return Vec::new();
    };
    let _ = connection.busy_timeout(std::time::Duration::from_secs(1));
    let Ok(mut statement) = connection.prepare(
        "SELECT id, name, slug, runner, platform, directory, configpath, service, service_id, lastplayed, playtime \
         FROM games WHERE installed = 1 AND configpath IS NOT NULL AND configpath <> '' ORDER BY id",
    ) else {
        return Vec::new();
    };
    let lutris_data = database.parent().unwrap_or(Path::new(""));
    let data_home = lutris_data.parent().unwrap_or(Path::new(""));
    let Ok(rows) = statement.query_map([], |row| {
        // Like sqlite3_column_text, int64 and double, which convert any type
        let text = |index| -> String {
            match row.get_ref(index) {
                Ok(rusqlite::types::ValueRef::Null) | Err(_) => String::new(),
                Ok(rusqlite::types::ValueRef::Integer(v)) => v.to_string(),
                Ok(rusqlite::types::ValueRef::Real(v)) => v.to_string(),
                Ok(rusqlite::types::ValueRef::Text(v) | rusqlite::types::ValueRef::Blob(v)) => {
                    String::from_utf8_lossy(v).into_owned()
                }
            }
        };
        let number = |index| match row.get_ref(index) {
            Ok(rusqlite::types::ValueRef::Integer(v)) => v as f64,
            Ok(rusqlite::types::ValueRef::Real(v)) => v,
            Ok(rusqlite::types::ValueRef::Text(v)) => {
                String::from_utf8_lossy(v).trim().parse().unwrap_or(0.0)
            }
            _ => 0.0,
        };
        let mut game = Game {
            id: number(0) as i64,
            name: text(1),
            slug: text(2),
            runner: text(3),
            platform: text(4),
            directory: text(5).into(),
            config_path: text(6),
            service: text(7),
            service_id: text(8),
            last_played: number(9) as i64,
            playtime_seconds: number(10),
            ..Game::default()
        };
        if !game.slug.is_empty() {
            game.artwork_path = find_first(
                &lutris_data.join("coverart"),
                &game.slug,
                &[".png", ".jpg", ".jpeg", ".webp"],
            );
            game.icon_path = ["256x256", "128x128", "64x64", "48x48"]
                .iter()
                .map(|size| {
                    find_first(
                        &data_home.join("icons/hicolor").join(size).join("apps"),
                        &format!("lutris_{}", game.slug),
                        &[".png"],
                    )
                })
                .find(|path| !path.as_os_str().is_empty())
                .unwrap_or_default();
        }
        game.stable_id = if game.is_steam_backed() && !game.service_id.is_empty() {
            format!("steam:{}", game.service_id)
        } else {
            format!("lutris:{}", game.id)
        };
        Ok(game)
    }) else {
        return Vec::new();
    };
    rows.map_while(Result::ok)
        .filter(|game| game.id > 0)
        .collect()
}

#[cfg(target_os = "linux")]
fn get_fingerprint(games: &[Game]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for game in games {
        (
            game.id,
            &game.name,
            &game.runner,
            &game.service_id,
            &game.directory,
            &game.config_path,
        )
            .hash(&mut hasher);
        game.session_artwork_revision.hash(&mut hasher);
        providers::hash_path(&mut hasher, &game.artwork_path);
        providers::hash_path(&mut hasher, &game.icon_path);
    }
    hasher.finish()
}

pub fn get_launch_uri(id: i64) -> String {
    if id > 0 {
        format!("lutris:rungameid/{id}")
    } else {
        String::new()
    }
}

fn get_launch_command(id: i64) -> String {
    if id <= 0 {
        return String::new();
    }
    if providers::is_machine_host() {
        return format!("{SESSION_EXEC} lutris {id}");
    }
    format!("lutris {}", get_launch_uri(id))
}

/// The session broker's arguments for the canonical fixed-operation command. Arbitrary Lutris
/// commands still use the administrator-authorized application path.
#[cfg(target_os = "linux")]
pub fn get_session_launch_arguments(
    command: &str,
    wayland_hdr_compatibility: bool,
) -> Option<Vec<String>> {
    let token = command
        .strip_prefix(SESSION_EXEC)?
        .strip_prefix(" lutris ")?;
    let id: i64 = token.parse().ok()?;
    (id > 0 && token == id.to_string()).then(|| {
        vec![
            if wayland_hdr_compatibility {
                "lutris-wayland-hdr"
            } else {
                "lutris"
            }
            .into(),
            id.to_string(),
        ]
    })
}

#[cfg(target_os = "linux")]
fn find_executable() -> Option<PathBuf> {
    let paths = std::env::var_os("PATH").filter(|paths| !paths.is_empty())?;
    paths.to_string_lossy().split(':').find_map(|directory| {
        let directory = if directory.is_empty() {
            std::env::current_dir().ok()?
        } else {
            PathBuf::from(directory)
        };
        let candidate = directory.join("lutris");
        providers::is_executable(&candidate).then_some(candidate)
    })
}

pub fn is_executable_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        if providers::is_machine_host() {
            return get_machine_catalog().is_some_and(|catalog| catalog.executable_available);
        }
        find_executable().is_some()
    }
    #[cfg(not(target_os = "linux"))]
    false
}

fn launch(id: i64) -> bool {
    #[cfg(target_os = "linux")]
    {
        let uri = get_launch_uri(id);
        if uri.is_empty() {
            return false;
        }
        if providers::is_machine_host() {
            return providers::spawn_detached(SESSION_EXEC, &["lutris", &id.to_string()], true);
        }
        find_executable().is_some_and(|executable| {
            providers::spawn_detached(&executable.to_string_lossy(), &[&uri], true)
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = id;
        false
    }
}

fn prepare(games: &mut [Game], appdata: &str) {
    for game in games {
        game.image_path.clear();
        if game.id <= 0 {
            continue;
        }
        let output = Path::new(appdata)
            .join("covers")
            .join(format!("lutris_{}.png", game.id));
        if !game.session_artwork_revision.is_empty() {
            game.image_path = artwork::get_session_cover(
                "lutris",
                game.id as u64,
                &game.session_artwork_revision,
                &output,
            );
            continue;
        }
        // A corrupt/unsupported cover must not regress below the square icon
        // behavior that predates portrait synchronization.
        game.image_path = [&game.artwork_path, &game.icon_path]
            .into_iter()
            .filter(|source| !source.as_os_str().is_empty())
            .find_map(|source| artwork::sync_to(source, &output, false))
            .unwrap_or_default();
    }
}

fn get_canonical_uuid(id: i64) -> String {
    format!("4c555452-4953-5000-8000-{:012x}", id as u64)
}

fn is_importable(game: &Game, include_steam: bool) -> bool {
    game.id > 0 && (include_steam || !game.is_steam_backed())
}

fn filter_games(games: &[Game], exclusions: &[Exclusion], include_steam: bool) -> Vec<Game> {
    games
        .iter()
        .filter(|g| {
            is_importable(g, include_steam)
                && !providers::is_excluded(&g.id.to_string(), &g.name, exclusions)
        })
        .cloned()
        .collect()
}

fn update(app: &mut Value, game: &Game) {
    app["name"] = if game.name.is_empty() {
        format!("Lutris {}", game.id)
    } else {
        game.name.clone()
    }
    .into();
    app["uuid"] = get_canonical_uuid(game.id).into();
    app["lutris-id"] = game.id.to_string().into();
    app["lutris-managed"] = "auto".into();
    providers::set_or_erase(app, "lutris-slug", &game.slug);
    providers::set_or_erase(app, "lutris-runner", &game.runner);
    providers::set_or_erase(app, "lutris-platform", &game.platform);
    providers::set_or_erase(app, "lutris-directory", &generic(&game.directory));
    providers::set_or_erase(app, "lutris-service", &game.service);
    providers::set_or_erase(app, "lutris-service-id", &game.service_id);
    app["cmd"] = get_launch_command(game.id).into();
    app["auto-detach"] = true.into();
    app["wait-all"] = false.into();
    if !game.image_path.as_os_str().is_empty() {
        app["image-path"] = generic(&game.image_path).into();
    } else if app
        .get("image-path")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        app["image-path"] = "./assets/box.png".into();
    }
}

fn get_id(app: &Value) -> String {
    providers::get_text(app, "lutris-id")
}

fn is_managed(app: &Value) -> bool {
    app.get("lutris-managed").and_then(Value::as_str) == Some("auto")
}

fn reconcile(entries: &mut Vec<Value>, input_games: &[Game], settings: &Settings) -> bool {
    let exclusions = &settings.exclude_games_meta;
    let games = filter_games(input_games, exclusions, settings.include_steam);
    let by_id: HashMap<String, &Game> = games.iter().map(|g| (g.id.to_string(), g)).collect();
    let non_importable: HashSet<String> = input_games
        .iter()
        .filter(|g| !is_importable(g, settings.include_steam))
        .map(|g| g.id.to_string())
        .collect();
    // Steam owns a shared Steam app ID unless the direct provider entry has
    // been excluded. Lutris metadata stays namespaced and never masquerades as
    // a direct Steam application.
    let direct_steam_ids: HashSet<String> = entries
        .iter()
        .filter(|app| !is_managed(app))
        .filter_map(|app| {
            app.get("steam-id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let shadowed = |game: &Game| {
        game.is_steam_backed()
            && !game.service_id.is_empty()
            && direct_steam_ids.contains(&game.service_id)
    };
    let mut changed = false;
    let mut seen = HashSet::new();
    let mut index = 0;
    while index < entries.len() {
        let app = &mut entries[index];
        // Explicit Monitor profiles retain their identity and configuration,
        // even when provider metadata or a legacy provider UUID is present.
        let id = get_id(app);
        if crate::apps::is_monitor_profile(app) || id.is_empty() || !is_managed(app) {
            index += 1;
            continue;
        }
        let found = by_id.get(&id);
        let excluded = providers::is_excluded(&id, &providers::get_text(app, "name"), exclusions);
        if excluded
            || found.is_some_and(|g| shadowed(g))
            || non_importable.contains(&id)
            || seen.contains(&id)
        {
            entries.remove(index);
            changed = true;
            continue;
        }
        if let Some(game) = found {
            let before = app.clone();
            update(app, game);
            seen.insert(id);
            changed |= *app != before;
        } else if settings.autosync_remove_uninstalled {
            entries.remove(index);
            changed = true;
            continue;
        } else {
            seen.insert(id);
        }
        index += 1;
    }
    for game in &games {
        let id = game.id.to_string();
        if seen.contains(&id) || shadowed(game) || entries.iter().any(|app| get_id(app) == id) {
            continue;
        }
        let mut app = json!({});
        update(&mut app, game);
        entries.push(app);
        changed = true;
    }
    changed
}

#[derive(serde::Deserialize, Default)]
pub struct Settings {
    enabled: bool,
    auto_sync: bool,
    autosync_remove_uninstalled: bool,
    include_steam: bool,
    exclude_games_meta: Vec<Exclusion>,
}

fn get_settings() -> Settings {
    serde_json::from_value(crate::config::get_settings("lutris")).unwrap_or_default()
}

fn sync(games: &mut [Game], settings: &Settings, skip_empty: bool) -> Result<Option<bool>, String> {
    prepare(games, &crate::config::get_appdata());
    providers::update_apps(skip_empty, |entries| reconcile(entries, games, settings))
}

pub static AUTO_SYNC: AutoSync = AutoSync::new();

#[cfg(target_os = "linux")]
fn sync_automatically(tracker: &mut Tracker) -> Result<(), String> {
    let settings = get_settings();
    if !settings.enabled || !settings.auto_sync || !is_discovery_ready() {
        return Ok(());
    }
    let mut games = discover(None);
    let fingerprint = get_fingerprint(&games);
    if tracker.is_due(fingerprint) && sync(&mut games, &settings, true)?.is_some() {
        tracker.finish(fingerprint);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn start_auto_sync() {
    AUTO_SYNC.start("Lutris", sync_automatically);
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn apply() {
    AUTO_SYNC.configure();
    let settings = get_settings();
    if settings.enabled && settings.auto_sync && is_discovery_ready() {
        let _ = sync(&mut discover(None), &settings, true);
    }
}

pub fn get_status(_: &[u8]) -> Result<Value, String> {
    let settings = get_settings();
    let database = get_default_database_path();
    let has_database = is_database_available();
    let found = discover(None);
    let importable = filter_games(&found, &[], settings.include_steam).len();
    let filtered = filter_games(&found, &settings.exclude_games_meta, settings.include_steam).len();
    Ok(json!({
        "status": true,
        "provider": "lutris",
        "enabled": settings.enabled,
        "available": has_database && is_executable_available(),
        "database_available": has_database,
        "executable_available": is_executable_available(),
        "database_path": generic(&database),
        "game_count": found.len(),
        "importable_game_count": filtered,
        "steam_game_count": found.len() - filter_games(&found, &[], false).len(),
        "excluded_game_count": importable - filtered,
        "exclude_games": settings.exclude_games_meta,
        "auto_sync": settings.auto_sync,
        "autosync_remove_uninstalled": settings.autosync_remove_uninstalled,
        "include_steam": settings.include_steam,
    }))
}

pub fn list_games(_: &[u8]) -> Result<Value, String> {
    let settings = get_settings();
    let mut games = discover(None);
    prepare(&mut games, &crate::config::get_appdata());
    let games: Vec<Value> = games
        .iter()
        .map(|game| {
            let id = game.id.to_string();
            json!({
                "id": id, "lutris_id": id, "stable_id": game.stable_id, "name": game.name,
                "slug": game.slug, "runner": game.runner, "platform": game.platform,
                "directory": generic(&game.directory), "config_path": game.config_path,
                "service": game.service, "service_id": game.service_id,
                "artwork_path": generic(&game.artwork_path), "icon_path": generic(&game.icon_path),
                "image_path": generic(&game.image_path), "steam_backed": game.is_steam_backed(),
                "last_played": game.last_played, "playtime_seconds": game.playtime_seconds,
                "launch_uri": get_launch_uri(game.id),
                "excluded": settings.exclude_games_meta.iter().any(|e| (!e.id.is_empty() && e.id == id) || (e.id.is_empty() && !e.name.is_empty() && e.name == game.name)),
                "filtered": !is_importable(game, settings.include_steam),
            })
        })
        .collect();
    Ok(json!({"status": true, "enabled": settings.enabled, "games": games}))
}

pub fn force_sync(_: &[u8]) -> Result<Value, String> {
    let settings = get_settings();
    if !settings.enabled {
        return Err("Lutris integration is disabled".into());
    }
    if !is_database_available() || !is_executable_available() {
        return Err("Lutris installation was not found".into());
    }
    let mut found = discover(None);
    let changed = sync(&mut found, &settings, false)?.unwrap();
    Ok(json!({
        "status": true,
        "changed": changed,
        "game_count": found.len(),
        "importable_game_count": filter_games(&found, &settings.exclude_games_meta, settings.include_steam).len(),
    }))
}

pub fn launch_game(body: &[u8]) -> Result<Value, String> {
    let settings = get_settings();
    if !settings.enabled {
        return Err("Lutris integration is disabled".into());
    }
    let input: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let id = match input.get("id").or_else(|| input.get("lutris_id")) {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().map(|v| v as i64))
            .unwrap_or(0),
        Some(Value::String(text))
            if !text.is_empty() && text.bytes().all(|c| c.is_ascii_digit()) =>
        {
            text.parse().map_err(|_| "stoll")?
        }
        _ => 0,
    };
    let launchable = filter_games(
        &discover(None),
        &settings.exclude_games_meta,
        settings.include_steam,
    );
    if id <= 0 || !launchable.iter().any(|game| game.id == id) || !launch(id) {
        return Err("Lutris game is not installed, is excluded, or launch failed".into());
    }
    Ok(json!({"status": true, "launch_uri": get_launch_uri(id)}))
}

/// The install directory of a Steam or Lutris game, for the session's focus helper
#[cfg(target_os = "linux")]
pub fn get_directory(provider: &str, id: u64) -> PathBuf {
    if provider == "steam" {
        let roots = crate::steam::get_default_library_roots();
        return crate::steam::discover_catalog(&roots)
            .into_iter()
            .find(|game| u64::from(game.app_id) == id)
            .map(|game| game.install_dir)
            .unwrap_or_default();
    }
    discover(None)
        .into_iter()
        .find(|game| game.id as u64 == id)
        .map(|game| game.directory)
        .unwrap_or_default()
}
