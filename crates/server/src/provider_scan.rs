//! Bounded protocol for unprivileged Linux provider discovery. The machine host asks the
//! desktop session's scanner for the catalogs, which carry no user paths or launch fields.

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::providers::{generic, get_file_time};
use crate::spawn::reset_signal_mask;
use crate::{lutris, steam};

const SCHEMA: &str = "vibeshine.provider-catalog";
const MAX_GAMES: usize = 4096;
const MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
const MAX_NAME_BYTES: usize = 512;
const MAX_LABEL_BYTES: usize = 128;

pub struct SteamCatalog {
    pub available: bool,
    pub games: Vec<steam::Game>,
}

pub struct LutrisCatalog {
    pub database_available: bool,
    pub executable_available: bool,
    pub games: Vec<lutris::Game>,
}

fn is_safe_text(value: &str, maximum: usize) -> bool {
    value.len() <= maximum && !value.bytes().any(|c| c < 0x20 || c == 0x7f)
}

fn get_artwork_revision(paths: &[&Path]) -> String {
    let mut hash: u64 = 1469598103934665603;
    let mut found = false;
    for path in paths {
        if path.as_os_str().is_empty() || !path.is_file() {
            continue;
        }
        let (Ok(metadata), Some(time)) = (path.metadata(), get_file_time(path)) else {
            continue;
        };
        found = true;
        for byte in format!("{}:{}:{time}", generic(path), metadata.len()).bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(1099511628211);
        }
    }
    if found {
        hash.to_string()
    } else {
        String::new()
    }
}

fn encode(provider: &str, mut root: Map<String, Value>, games: Vec<Value>) -> Option<String> {
    if games.len() > MAX_GAMES {
        return None;
    }
    root.insert("schema".into(), SCHEMA.into());
    root.insert("version".into(), 1.into());
    root.insert("provider".into(), provider.into());
    root.insert("games".into(), games.into());
    let mut payload = String::from_utf8(crate::webui::dump(&Value::Object(root))).ok()?;
    if payload.len() >= MAX_PAYLOAD_BYTES {
        return None;
    }
    payload.push('\n');
    Some(payload)
}

pub fn encode_steam(catalog: &SteamCatalog) -> Option<String> {
    let games = catalog
        .games
        .iter()
        .map(|game| {
            json!({
                "app_id": game.app_id,
                "artwork_revision": get_artwork_revision(&[&game.artwork_path, &game.boxart_path, &game.icon_path]),
                "name": game.name,
                "app_type": game.app_type,
                "installed": game.installed,
                "last_played": game.last_played,
                "playtime_minutes": game.playtime_minutes,
                "state_flags": game.state_flags,
                "last_updated": game.last_updated,
            })
        })
        .collect();
    let root = json!({"available": catalog.available});
    let payload = encode("steam", root.as_object()?.clone(), games)?;
    decode_steam(&payload).map(|_| payload)
}

pub fn encode_lutris(catalog: &LutrisCatalog) -> Option<String> {
    let games = catalog
        .games
        .iter()
        .map(|game| {
            json!({
                "id": game.id,
                "artwork_revision": get_artwork_revision(&[&game.artwork_path, &game.icon_path]),
                "name": game.name,
                "slug": game.slug,
                "runner": game.runner,
                "platform": game.platform,
                "service": game.service,
                "service_id": game.service_id,
                "last_played": game.last_played,
                "playtime_seconds": game.playtime_seconds,
            })
        })
        .collect();
    let root = json!({"database_available": catalog.database_available, "executable_available": catalog.executable_available});
    let payload = encode("lutris", root.as_object()?.clone(), games)?;
    decode_lutris(&payload).map(|_| payload)
}

fn has_exact_keys(value: &Map<String, Value>, keys: &[&str]) -> bool {
    value.len() == keys.len() && keys.iter().all(|key| value.contains_key(*key))
}

/// The root object with the provider's header and keys, and its games' objects without their
/// valid artwork revisions
fn parse(
    payload: &str,
    provider: &str,
    keys: &[&str],
    game_keys: &[&str],
) -> Option<(Map<String, Value>, Vec<(Map<String, Value>, String)>)> {
    if payload.is_empty() || payload.len() > MAX_PAYLOAD_BYTES {
        return None;
    }
    let Value::Object(root) = serde_json::from_str(payload).ok()? else {
        return None;
    };
    let header = root.get("schema")?.as_str() == Some(SCHEMA)
        && root.get("version")?.as_u64() == Some(1)
        && root.get("provider")?.as_str() == Some(provider)
        && root.get("games")?.as_array()?.len() <= MAX_GAMES;
    if !has_exact_keys(
        &root,
        &[&["schema", "version", "provider", "games"], keys].concat(),
    ) || !header
    {
        return None;
    }
    let mut games = Vec::new();
    for entry in root["games"].as_array()? {
        let mut entry = entry.as_object()?.clone();
        let revision = match entry.remove("artwork_revision") {
            None => String::new(),
            Some(Value::String(revision))
                if revision.len() <= 20 && revision.bytes().all(|c| c.is_ascii_digit()) =>
            {
                revision
            }
            Some(_) => return None,
        };
        if !has_exact_keys(&entry, game_keys) {
            return None;
        }
        games.push((entry, revision));
    }
    Some((root, games))
}

fn get_safe_string(entry: &Map<String, Value>, key: &str, maximum: usize) -> Option<String> {
    entry[key]
        .as_str()
        .filter(|text| is_safe_text(text, maximum))
        .map(str::to_owned)
}

pub fn decode_steam(payload: &str) -> Option<SteamCatalog> {
    let game_keys = [
        "app_id",
        "name",
        "app_type",
        "installed",
        "last_played",
        "playtime_minutes",
        "state_flags",
        "last_updated",
    ];
    let (root, entries) = parse(payload, "steam", &["available"], &game_keys)?;
    let available = root["available"].as_bool()?;
    if !available && !entries.is_empty() {
        return None;
    }
    let mut seen = HashSet::new();
    let mut games = Vec::new();
    for (entry, revision) in entries {
        let app_id = entry["app_id"]
            .as_u64()
            .filter(|id| (1..=u32::MAX as u64).contains(id))? as u32;
        if !seen.insert(app_id) {
            return None;
        }
        // All paths, local artwork, and direct-launch fields remain empty by
        // design. Only the dropped-UID scanner ever reads those user files.
        let mut game = steam::Game::new(app_id);
        game.session_artwork_revision = revision;
        game.name = get_safe_string(&entry, "name", MAX_NAME_BYTES)?;
        game.app_type = get_safe_string(&entry, "app_type", MAX_LABEL_BYTES)?;
        game.installed = entry["installed"].as_bool()?;
        game.last_played = entry["last_played"].as_u64()?;
        game.playtime_minutes = entry["playtime_minutes"].as_u64()?;
        game.state_flags = entry["state_flags"]
            .as_u64()
            .filter(|f| *f <= u32::MAX as u64)? as u32;
        game.last_updated = entry["last_updated"].as_u64()?;
        games.push(game);
    }
    Some(SteamCatalog { available, games })
}

pub fn decode_lutris(payload: &str) -> Option<LutrisCatalog> {
    let game_keys = [
        "id",
        "name",
        "slug",
        "runner",
        "platform",
        "service",
        "service_id",
        "last_played",
        "playtime_seconds",
    ];
    let (root, entries) = parse(
        payload,
        "lutris",
        &["database_available", "executable_available"],
        &game_keys,
    )?;
    let database_available = root["database_available"].as_bool()?;
    let executable_available = root["executable_available"].as_bool()?;
    if !database_available && !entries.is_empty() {
        return None;
    }
    let mut seen = HashSet::new();
    let mut games = Vec::new();
    for (entry, revision) in entries {
        let id = entry["id"].as_i64().filter(|id| *id > 0)?;
        let label = |key| get_safe_string(&entry, key, MAX_LABEL_BYTES);
        let mut game = lutris::Game {
            id,
            session_artwork_revision: revision,
            name: get_safe_string(&entry, "name", MAX_NAME_BYTES)?,
            slug: label("slug")?,
            runner: label("runner")?,
            platform: label("platform")?,
            service: label("service")?,
            service_id: label("service_id")?,
            last_played: entry["last_played"].as_i64().filter(|t| *t >= 0)?,
            playtime_seconds: entry["playtime_seconds"].as_f64()?,
            ..lutris::Game::default()
        };
        if !seen.insert(id)
            || !game.playtime_seconds.is_finite()
            || !(0.0..=1.0e12).contains(&game.playtime_seconds)
        {
            return None;
        }
        // Every path remains empty: the privileged host has no reason to open
        // it, and launch is delegated by numeric Lutris ID.
        game.stable_id = if game.is_steam_backed() {
            if game.service_id.is_empty() || !game.service_id.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            format!("steam:{}", game.service_id)
        } else {
            format!("lutris:{id}")
        };
        games.push(game);
    }
    Some(LutrisCatalog {
        database_available,
        executable_available,
        games,
    })
}

/// Runs the executable with the verb and returns its output if it exits successfully within
/// 15 s with at most `maximum_bytes`
pub fn capture_command(executable: &Path, verb: &str, maximum_bytes: usize) -> Option<Vec<u8>> {
    // Provider scans and artwork belong to the desktop session. Avoid
    // spawning rejected broker requests on every greeter poll. The broker
    // still independently validates the authoritative session identity.
    if crate::providers::is_machine_host()
        && std::env::var("VIBESHINE_SESSION_ROLE").ok().as_deref() != Some("desktop")
    {
        return None;
    }
    if !executable.is_absolute()
        || verb.is_empty()
        || !is_safe_text(verb, 64)
        || maximum_bytes > MAX_PAYLOAD_BYTES
    {
        return None;
    }
    let mut command = Command::new(executable);
    command.arg(verb).stdout(Stdio::piped());
    reset_signal_mask(&mut command);
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut output = Vec::new();
        let read = (&mut stdout)
            .take(maximum_bytes as u64 + 1)
            .read_to_end(&mut output);
        let _ = sender.send(
            read.ok()
                .filter(|_| output.len() <= maximum_bytes)
                .map(|_| output),
        );
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    let output = receiver
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()
        .flatten();
    let status = output.as_ref().and_then(|_| {
        loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                _ => break None,
            }
        }
    });
    if status.is_some_and(|status| status.success()) {
        return output;
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

fn scan(verb: &str) -> Option<String> {
    let payload = capture_command(Path::new(steam::SESSION_EXEC), verb, MAX_PAYLOAD_BYTES)?;
    String::from_utf8(payload).ok()
}

pub fn scan_steam_session() -> Option<SteamCatalog> {
    decode_steam(&scan("provider-steam-scan")?)
}

pub fn scan_lutris_session() -> Option<LutrisCatalog> {
    decode_lutris(&scan("provider-lutris-scan")?)
}

/// The session scanner: prints a provider's catalog, or the PNG cover of one of its games
pub fn run_scanner(args: &[String]) -> i32 {
    if args.len() != 2 && args.len() != 3 {
        return 2;
    }
    // Defense in depth: provider discovery is always relative to the dropped
    // user's HOME/XDG environment, never the machine-host mode switch.
    unsafe { std::env::remove_var("VIBESHINE_MACHINE_HOST") };
    let provider = args[1].as_str();
    let payload = if let Some(id) = args.get(2) {
        // Bound image decoder memory and CPU in this capability-free worker.
        let memory = libc::rlimit {
            rlim_cur: 512 * 1024 * 1024,
            rlim_max: 512 * 1024 * 1024,
        };
        let cpu = libc::rlimit {
            rlim_cur: 10,
            rlim_max: 10,
        };
        if unsafe {
            libc::setrlimit(libc::RLIMIT_AS, &memory) != 0
                || libc::setrlimit(libc::RLIMIT_CPU, &cpu) != 0
        } {
            return 1;
        }
        let Some(id) = (!id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()))
            .then(|| id.parse::<u64>().ok())
            .flatten()
            .filter(|id| *id != 0)
        else {
            return 2;
        };
        let png = match provider {
            "steam-artwork" if id <= u32::MAX as u64 => {
                let roots = steam::get_default_library_roots();
                steam::discover_catalog(&roots)
                    .into_iter()
                    .find(|game| u64::from(game.app_id) == id)
                    .and_then(|game| {
                        [&game.artwork_path, &game.boxart_path, &game.icon_path]
                            .into_iter()
                            .find_map(|p| crate::artwork::export_png(p))
                    })
            }
            "lutris-artwork" if id <= i64::MAX as u64 => {
                let database = lutris::get_default_database_path();
                let games = if database.as_os_str().is_empty() {
                    Vec::new()
                } else {
                    lutris::discover(Some(&database))
                };
                games
                    .into_iter()
                    .find(|game| game.id as u64 == id)
                    .and_then(|game| {
                        crate::artwork::export_png(&game.artwork_path)
                            .or_else(|| crate::artwork::export_png(&game.icon_path))
                    })
            }
            _ => return 2,
        };
        png
    } else {
        match provider {
            "steam" => {
                let roots = steam::get_default_library_roots();
                let games = if roots.is_empty() {
                    Vec::new()
                } else {
                    steam::discover_catalog(&roots)
                };
                encode_steam(&SteamCatalog {
                    available: !roots.is_empty(),
                    games,
                })
                .map(String::into_bytes)
            }
            "lutris" => {
                let database = lutris::get_default_database_path();
                let games = if database.as_os_str().is_empty() {
                    Vec::new()
                } else {
                    lutris::discover(Some(&database))
                };
                let catalog = LutrisCatalog {
                    database_available: !database.as_os_str().is_empty(),
                    executable_available: lutris::is_executable_available(),
                    games,
                };
                encode_lutris(&catalog).map(String::into_bytes)
            }
            _ => return 2,
        }
    };
    match payload {
        Some(payload) if std::io::Write::write_all(&mut std::io::stdout(), &payload).is_ok() => 0,
        _ => 1,
    }
}
