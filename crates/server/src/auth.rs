//! Web UI credentials, sessions with their refresh tokens, and API tokens with per-route scopes.
//! Tokens persist in the auxiliary state as the C++ server's property trees wrote them.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use log::{error, info, warn};
use rand::seq::SliceRandom;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::config::get_setting;
use crate::state::{self, Load, Paths, get_children, get_flag, get_integer, text};
use crate::webui::lock_state;

const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!%&()=-";
const REFRESH_TTL: Duration = Duration::from_secs(24 * 3600);

#[derive(Default)]
struct Credentials {
    username: String,
    password: String,
    salt: String,
}

#[derive(Clone)]
pub struct Session {
    pub username: String,
    pub created_at: SystemTime,
    pub expires_at: SystemTime,
    pub refresh_expires_at: SystemTime,
    pub user_agent: String,
    pub remote_address: String,
    pub last_seen: SystemTime,
    pub remember_me: bool,
    pub device_label: String,
    refresh_token_hash: String,
    rotation_id: String,
}

pub struct Issued {
    pub session_token: String,
    pub refresh_token: String,
    pub session_ttl: u64,
    pub refresh_ttl: u64,
    pub remember_me: bool,
}

struct ApiToken {
    username: String,
    created_at: i64,
    scopes: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Default)]
struct Store {
    sessions: HashMap<String, Session>,
    api_tokens: BTreeMap<String, ApiToken>,
}

struct Attempts {
    count: usize,
    first: Instant,
    last: Instant,
    blocked_until: Option<Instant>,
}

static CREDENTIALS: LazyLock<Mutex<Credentials>> = LazyLock::new(Mutex::default);
static STORE: LazyLock<Mutex<Store>> = LazyLock::new(Mutex::default);
static LOGIN_ATTEMPTS: LazyLock<Mutex<HashMap<String, Attempts>>> = LazyLock::new(Mutex::default);

fn lock_store() -> MutexGuard<'static, Store> {
    STORE.lock().unwrap()
}

pub fn get_paths() -> Paths {
    let path = |section, name| text(&get_setting(section, name));
    let sunshine = path("nvhttp", "file_state");
    let vibeshine = Some(path("nvhttp", "vibeshine_file_state"))
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| sunshine.clone());
    Paths {
        sunshine,
        vibeshine,
        credentials: path("sunshine", "credentials_file"),
    }
}

/// The C++ server stored hashes as the SHA-256 digest's bytes reversed, in uppercase hex
pub fn hash(text: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    digest
        .as_ref()
        .iter()
        .rev()
        .map(|byte| format!("{byte:02X}"))
        .collect()
}

pub fn generate_token(length: usize) -> String {
    let mut rng = rand::thread_rng();
    (0..length)
        .map(|_| char::from(*ALPHABET.choose(&mut rng).unwrap()))
        .collect()
}

fn to_seconds(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn from_seconds(seconds: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds.max(0) as u64)
}

fn get_ttl(name: &str) -> Duration {
    Duration::from_secs(get_setting("sunshine", name).as_u64().unwrap_or(0))
}

/// Every scalar becomes its text and empty containers empty strings, as in a property tree
fn to_property_tree(value: Value) -> Value {
    match value {
        Value::Object(object) if !object.is_empty() => Value::Object(
            object
                .into_iter()
                .map(|(key, value)| (key, to_property_tree(value)))
                .collect(),
        ),
        Value::Array(items) if !items.is_empty() => {
            Value::Array(items.into_iter().map(to_property_tree).collect())
        }
        other => Value::String(text(&other)),
    }
}

fn exists(path: &str) -> bool {
    fs::exists(path).unwrap_or(false)
}

/// The web UI's state file, None if it can't be read
pub fn load_auth_state() -> Option<Value> {
    let paths = get_paths();
    let path = &paths.vibeshine;
    if !exists(path) && !exists(&state::backup(path)) {
        return Some(json!({}));
    }
    let _lock = lock_state();
    match state::load(&paths, path, false) {
        (Load::Loaded, tree) => Some(tree),
        _ => None,
    }
}

pub fn save_auth_state(key: &str, value: Value) -> bool {
    let paths = get_paths();
    let path = &paths.vibeshine;
    let _lock = lock_state();
    let mut tree = if exists(path) || exists(&state::backup(path)) {
        match state::load(&paths, path, false) {
            (Load::Loaded, tree) => tree,
            _ => {
                error!("Refusing to write {key} after failing to read {path}");
                return false;
            }
        }
    } else {
        json!({})
    };
    state::get_root(&mut tree).insert(key.into(), value);
    state::write(&paths, path, &to_property_tree(tree))
        .inspect_err(|e| error!("Couldn't write {key}: {}", e.to_string_lossy()))
        .is_ok()
}

/// Loads the credentials file, false if it can't be used
pub fn load_credentials() -> bool {
    let path = get_paths().credentials;
    let contents = match fs::metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            info!(
                "Use the configuration API to set your new username and password before getting started"
            );
            return true;
        }
        Ok(metadata) if !metadata.is_file() => Err(io::Error::other("not a regular file")),
        _ => fs::read(&path),
    };
    let contents = match contents {
        Ok(contents) => contents,
        Err(e) => {
            error!("Credential file {path} cannot be used: {e}");
            return false;
        }
    };
    let Some(tree) = state::parse_tree(&contents) else {
        error!("Credential file {path} cannot be used: malformed JSON");
        return false;
    };
    let field = |name| tree.get(name).map(text);
    let (Some(username), Some(password), Some(salt)) =
        (field("username"), field("password"), field("salt"))
    else {
        warn!(
            "Credential file is missing required fields; use the configuration API to set your username and password: {path}"
        );
        return true;
    };
    *CREDENTIALS.lock().unwrap() = Credentials {
        username,
        password,
        salt,
    };
    true
}

/// Writes new credentials, keeping the rest of the file. The caller holds the state lock.
pub fn save_credentials(username: &str, password: &str) -> bool {
    let paths = get_paths();
    let path = &paths.credentials;
    let mut tree = json!({});
    if exists(path) {
        match fs::read(path)
            .ok()
            .and_then(|contents| state::parse_tree(&contents))
        {
            Some(existing) if existing.is_object() => tree = existing,
            _ => {
                error!("Couldn't read user credentials: {path}");
                return false;
            }
        }
    }
    let salt = generate_token(16);
    let password = hash(&format!("{password}{salt}"));
    let object = tree.as_object_mut().unwrap();
    object.insert("username".into(), username.into());
    object.insert("salt".into(), salt.as_str().into());
    object.insert("password".into(), password.as_str().into());
    if let Err(e) = state::write(&paths, path, &to_property_tree(tree)) {
        error!(
            "error writing to the credentials file, perhaps try this again as an administrator? Details: {}",
            e.to_string_lossy()
        );
        return false;
    }
    info!("New credentials have been created");
    *CREDENTIALS.lock().unwrap() = Credentials {
        username: username.into(),
        password,
        salt,
    };
    true
}

pub fn get_username() -> String {
    CREDENTIALS.lock().unwrap().username.clone()
}

pub fn check_credentials(username: &str, password: &str) -> bool {
    let credentials = CREDENTIALS.lock().unwrap();
    username.eq_ignore_ascii_case(&credentials.username)
        && hash(&format!("{password}{}", credentials.salt)) == credentials.password
}

/// Counts a login attempt, Err with the seconds to wait if it's refused
pub fn admit_login(address: &str) -> Result<(), u64> {
    const MAX_ATTEMPTS: usize = 8;
    const WINDOW: Duration = Duration::from_secs(60);
    const MAX_ENTRIES: usize = 1024;
    let now = Instant::now();
    let mut attempts = LOGIN_ATTEMPTS.lock().unwrap();
    attempts.retain(|_, entry| {
        entry.blocked_until.is_some_and(|until| until > now) || now - entry.last < WINDOW
    });
    if let Some(until) = attempts
        .get(address)
        .and_then(|entry| entry.blocked_until)
        .filter(|until| *until > now)
    {
        return Err((until - now).as_secs().max(1));
    }
    if !attempts.contains_key(address)
        && attempts.len() >= MAX_ENTRIES
        && let Some(oldest) = attempts
            .iter()
            .min_by_key(|(_, entry)| entry.last)
            .map(|(key, _)| key.clone())
    {
        attempts.remove(&oldest);
    }
    let entry = attempts.entry(address.into()).or_insert(Attempts {
        count: 0,
        first: now,
        last: now,
        blocked_until: None,
    });
    if now - entry.first >= WINDOW {
        *entry = Attempts {
            count: 0,
            first: now,
            last: now,
            blocked_until: None,
        };
    }
    entry.last = now;
    entry.count += 1;
    if entry.count >= MAX_ATTEMPTS {
        entry.blocked_until = Some(now + WINDOW);
    }
    Ok(())
}

pub fn forget_login_attempts(address: &str) {
    LOGIN_ATTEMPTS.lock().unwrap().remove(address);
}

fn detect_os(agent: &str) -> &'static str {
    [
        ("windows nt 10", "Windows 10/11"),
        ("windows nt 6.3", "Windows 8.1"),
        ("windows nt 6.2", "Windows 8"),
        ("windows nt 6.1", "Windows 7"),
        ("mac os x", "macOS"),
        ("iphone", "iOS"),
        ("ipad", "iOS"),
        ("android", "Android"),
        ("linux", "Linux"),
    ]
    .into_iter()
    .find(|(needle, _)| agent.contains(needle))
    .map_or("", |(_, os)| os)
}

fn detect_browser(agent: &str) -> &'static str {
    if agent.contains("edg/") {
        "Microsoft Edge"
    } else if agent.contains("opr/") {
        "Opera"
    } else if agent.contains("chrome/") {
        "Google Chrome"
    } else if agent.contains("firefox") {
        "Mozilla Firefox"
    } else if agent.contains("safari") && !agent.contains("chrome") {
        "Safari"
    } else if agent.contains("brave") {
        "Brave"
    } else {
        ""
    }
}

fn derive_device_label(user_agent: &str, remote_address: &str) -> String {
    if user_agent.is_empty() {
        return if remote_address.is_empty() {
            "Unknown device".into()
        } else {
            remote_address.into()
        };
    }
    let agent = user_agent.to_ascii_lowercase();
    match (detect_browser(&agent), detect_os(&agent)) {
        ("", "") if user_agent.len() > 80 => {
            format!("{}…", String::from_utf8_lossy(&user_agent.as_bytes()[..79]))
        }
        ("", "") => user_agent.into(),
        (browser, "") => browser.into(),
        ("", os) => os.into(),
        (browser, os) => format!("{browser} on {os}"),
    }
}

fn save_sessions(store: &Store) {
    let sessions = store
        .sessions
        .iter()
        .map(|(hash, session)| {
            let mut node = json!({
                "hash": hash,
                "username": session.username,
                "created_at": to_seconds(session.created_at),
                "expires_at": to_seconds(session.expires_at),
                "refresh_expires_at": to_seconds(session.refresh_expires_at),
                "last_seen": to_seconds(session.last_seen),
                "remember_me": session.remember_me,
            });
            for (key, value) in [
                ("refresh_token_hash", &session.refresh_token_hash),
                ("rotation_id", &session.rotation_id),
                ("user_agent", &session.user_agent),
                ("remote_address", &session.remote_address),
                ("device_label", &session.device_label),
            ] {
                if !value.is_empty() {
                    node[key] = value.as_str().into();
                }
            }
            node
        })
        .collect();
    save_auth_state("session_tokens", Value::Array(sessions));
}

fn save_api_tokens(store: &Store) {
    save_auth_state("api_tokens", list_api_tokens_locked(store));
}

pub fn load_tokens() {
    let Some(tree) = load_auth_state() else {
        warn!("The web UI tokens are unavailable");
        *lock_store() = Store::default();
        return;
    };
    let root = tree.get("root");
    let now = SystemTime::now();
    let mut store = Store::default();
    for (_, node) in get_children(root.and_then(|root| root.get("api_tokens"))) {
        let hash = node.get("hash").map(text).unwrap_or_default();
        if hash.is_empty() || store.api_tokens.contains_key(&hash) {
            continue;
        }
        let mut scopes = BTreeMap::new();
        for (_, scope) in get_children(node.get("scopes")) {
            let path = scope.get("path").map(text).unwrap_or_default();
            let methods: BTreeSet<_> = get_children(scope.get("methods"))
                .into_iter()
                .map(|(_, method)| text(method))
                .collect();
            if !path.is_empty() && !methods.is_empty() {
                scopes.entry(path).or_insert(methods);
            }
        }
        store.api_tokens.insert(
            hash,
            ApiToken {
                username: node.get("username").map(text).unwrap_or_default(),
                created_at: node.get("created_at").and_then(get_integer).unwrap_or(0),
                scopes,
            },
        );
    }
    let mut resave = false;
    for (_, node) in get_children(root.and_then(|root| root.get("session_tokens"))) {
        let field = |name| node.get(name).map(text).unwrap_or_default();
        let time = |name, default| node.get(name).and_then(get_integer).unwrap_or(default);
        let hash = field("hash");
        if hash.is_empty() {
            continue;
        }
        let created_at = time("created_at", 0);
        let expires_at = time("expires_at", 0);
        let mut session = Session {
            username: field("username"),
            created_at: from_seconds(created_at),
            expires_at: from_seconds(expires_at),
            refresh_expires_at: from_seconds(time("refresh_expires_at", expires_at)),
            user_agent: field("user_agent"),
            remote_address: field("remote_address"),
            last_seen: from_seconds(time("last_seen", created_at)),
            remember_me: node.get("remember_me").and_then(get_flag).unwrap_or(false),
            device_label: field("device_label"),
            refresh_token_hash: field("refresh_token_hash"),
            rotation_id: field("rotation_id"),
        };
        if session.device_label.is_empty() {
            session.device_label =
                derive_device_label(&session.user_agent, &session.remote_address);
            resave = true;
        }
        if session.refresh_token_hash.is_empty() {
            session.refresh_expires_at = session.expires_at;
        }
        if session.expires_at > session.refresh_expires_at {
            session.expires_at = session.refresh_expires_at;
            resave = true;
        }
        if now <= session.refresh_expires_at {
            store.sessions.entry(hash).or_insert(session);
        }
    }
    if resave {
        save_sessions(&store);
    }
    *lock_store() = store;
}

fn get_seconds_until(time: SystemTime, now: SystemTime) -> u64 {
    time.duration_since(now).map_or(0, |d| d.as_secs())
}

/// Issues a session and its refresh token. TTLs of zero take the configured ones.
pub fn issue_session(
    username: &str,
    user_agent: &str,
    remote_address: &str,
    remember_me: bool,
) -> Issued {
    let session_ttl = get_ttl("session_token_ttl");
    let refresh_ttl = if remember_me {
        get_ttl("remember_me_refresh_token_ttl")
    } else {
        REFRESH_TTL
    }
    .max(session_ttl);
    let now = SystemTime::now();
    let refresh_expires_at = now + refresh_ttl;
    let session = Session {
        username: username.into(),
        created_at: now,
        expires_at: (now + session_ttl).min(refresh_expires_at),
        refresh_expires_at,
        user_agent: user_agent.into(),
        remote_address: remote_address.into(),
        last_seen: now,
        remember_me,
        device_label: derive_device_label(user_agent, remote_address),
        refresh_token_hash: String::new(),
        rotation_id: generate_token(24),
    };
    let mut store = lock_store();
    store.sessions.retain(|_, s| now <= s.refresh_expires_at);
    insert_session(&mut store, session, now)
}

fn insert_session(store: &mut Store, mut session: Session, now: SystemTime) -> Issued {
    let session_token = generate_token(64);
    let refresh_token = generate_token(64);
    session.refresh_token_hash = hash(&refresh_token);
    let issued = Issued {
        session_token,
        refresh_token,
        session_ttl: get_seconds_until(session.expires_at, now),
        refresh_ttl: get_seconds_until(session.refresh_expires_at, now),
        remember_me: session.remember_me,
    };
    store.sessions.insert(hash(&issued.session_token), session);
    save_sessions(store);
    issued
}

fn find_by_refresh_token(store: &Store, refresh_token: &str) -> Option<String> {
    let refresh_hash = hash(refresh_token);
    store
        .sessions
        .iter()
        .find(|(_, session)| session.refresh_token_hash == refresh_hash)
        .map(|(hash, _)| hash.clone())
}

/// Rotates both tokens, keeping when the refresh token expires
pub fn refresh_session(
    refresh_token: &str,
    user_agent: &str,
    remote_address: &str,
) -> Option<Issued> {
    if refresh_token.is_empty() {
        return None;
    }
    let mut store = lock_store();
    let old_hash = find_by_refresh_token(&store, refresh_token)?;
    let old = store.sessions.remove(&old_hash).unwrap();
    let now = SystemTime::now();
    if now > old.refresh_expires_at {
        save_sessions(&store);
        return None;
    }
    let session = Session {
        created_at: now,
        expires_at: (now + get_ttl("session_token_ttl")).min(old.refresh_expires_at),
        user_agent: user_agent.into(),
        remote_address: remote_address.into(),
        last_seen: now,
        device_label: derive_device_label(user_agent, remote_address),
        rotation_id: generate_token(24),
        ..old
    };
    Some(insert_session(&mut store, session, now))
}

/// Whether the session token is valid, refreshing when it was last seen
pub fn validate_session(token: &str) -> bool {
    let mut store = lock_store();
    let token_hash = hash(token);
    let Some(session) = store.sessions.get_mut(&token_hash) else {
        return false;
    };
    let now = SystemTime::now();
    if now > session.refresh_expires_at {
        store.sessions.remove(&token_hash);
        save_sessions(&store);
        return false;
    }
    if now > session.expires_at {
        return false;
    }
    if now
        .duration_since(session.last_seen)
        .is_ok_and(|d| d >= Duration::from_secs(300))
    {
        session.last_seen = now;
        save_sessions(&store);
    }
    true
}

/// The hash a valid session token is stored under
pub fn get_session_hash(token: &str) -> Option<String> {
    let token_hash = hash(token);
    let now = SystemTime::now();
    lock_store()
        .sessions
        .get(&token_hash)
        .filter(|s| now <= s.refresh_expires_at && now <= s.expires_at)
        .map(|_| token_hash)
}

pub fn revoke_session(session_hash: &str) -> bool {
    let mut store = lock_store();
    let removed = store.sessions.remove(session_hash).is_some();
    if removed {
        save_sessions(&store);
    }
    removed
}

pub fn revoke_refresh_token(refresh_token: &str) {
    let found = find_by_refresh_token(&lock_store(), refresh_token);
    if let Some(session_hash) = found {
        revoke_session(&session_hash);
    }
}

pub fn remove_expired_sessions() {
    let mut store = lock_store();
    let now = SystemTime::now();
    let count = store.sessions.len();
    store.sessions.retain(|_, s| now <= s.refresh_expires_at);
    if store.sessions.len() != count {
        save_sessions(&store);
    }
}

pub fn list_sessions(username: &str) -> Vec<(String, Session)> {
    let now = SystemTime::now();
    lock_store()
        .sessions
        .iter()
        .filter(|(_, s)| {
            now <= s.refresh_expires_at
                && (username.is_empty() || s.username.eq_ignore_ascii_case(username))
        })
        .map(|(hash, s)| (hash.clone(), s.clone()))
        .collect()
}

/// Whether "Bearer <token>" may call the path with the method
pub fn check_bearer(authorization: &str, path: &str, method: &str) -> bool {
    let Some(token) = authorization
        .strip_prefix("Bearer ")
        .filter(|token| !token.is_empty())
    else {
        return false;
    };
    let store = lock_store();
    let Some(info) = store.api_tokens.get(&hash(token)) else {
        return false;
    };
    info.scopes.iter().any(|(scope, methods)| {
        Regex::new(&format!("^(?:{scope})$")).is_ok_and(|re| re.is_match(path))
            && methods.iter().any(|m| m.eq_ignore_ascii_case(method))
    })
}

/// Creates a token for scopes like `[{"path": "/api/apps", "methods": ["GET"]}]`
pub fn create_api_token(scopes: &Value, username: &str) -> Option<String> {
    let mut parsed = BTreeMap::new();
    for scope in scopes.as_array()? {
        let (Some(Value::String(path)), Some(Value::Array(methods))) =
            (scope.get("path"), scope.get("methods"))
        else {
            warn!(
                "Invalid scope detected in API token, please delete and recreate the token to resolve."
            );
            return None;
        };
        let methods = methods
            .iter()
            .map(|method| method.as_str().map(str::to_ascii_uppercase))
            .collect::<Option<_>>()?;
        parsed.insert(path.clone(), methods);
    }
    let token = generate_token(32);
    let mut store = lock_store();
    store.api_tokens.insert(
        hash(&token),
        ApiToken {
            username: username.into(),
            created_at: to_seconds(SystemTime::now()),
            scopes: parsed,
        },
    );
    save_api_tokens(&store);
    Some(token)
}

fn list_api_tokens_locked(store: &Store) -> Value {
    store
        .api_tokens
        .iter()
        .map(|(hash, info)| {
            let scopes: Vec<_> = info
                .scopes
                .iter()
                .map(|(path, methods)| json!({ "path": path, "methods": methods }))
                .collect();
            Value::Object(Map::from_iter([
                ("hash".into(), hash.as_str().into()),
                ("username".into(), info.username.as_str().into()),
                ("created_at".into(), info.created_at.into()),
                ("scopes".into(), scopes.into()),
            ]))
        })
        .collect()
}

pub fn list_api_tokens() -> Value {
    list_api_tokens_locked(&lock_store())
}

pub fn revoke_api_token(token_hash: &str) -> bool {
    let mut store = lock_store();
    let removed = store.api_tokens.remove(token_hash).is_some();
    if removed {
        save_api_tokens(&store);
    }
    removed
}
