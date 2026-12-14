//! The session history database: its storage, which the C++ writer fills, and the web UI's view

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use log::{debug, error, info, warn};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, Row, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::apps::parse_int_prefix;
use crate::http::RawRequest;
use crate::webui::{Reply, authenticate, platform, reply_error, reply_json, reply_not_found_with};

const SUMMARY_COLUMNS: &str = "uuid, protocol, client_name, device_name, app_name, width, height, \
    target_fps, encoder_bitrate_kbps, codec, hdr, yuv444, audio_channels, start_time_unix, \
    end_time_unix, duration_seconds, verdict, requested_bitrate_kbps, server_version, \
    host_cpu_model, host_gpu_model, stream_gpu_model";
const SAMPLE_COLUMNS: &str = "session_uuid, timestamp_unix, bytes_sent_total, \
    packets_sent_video, frames_sent, last_frame_index, video_dropped, audio_dropped, \
    client_reported_losses, idr_requests, ref_invalidations, encode_latency_ms, actual_fps, \
    actual_bitrate_kbps, frame_interval_jitter_ms, host_cpu_percent, host_gpu_percent, \
    host_gpu_encoder_percent, host_ram_percent, host_vram_percent, host_cpu_temp_c, \
    host_gpu_temp_c, host_net_rx_bps, host_net_tx_bps";
const SAMPLE_LIMIT: i64 = 1800;
const EVENT_LIMIT: i64 = 500;

fn round_to(value: f64, factor: f64) -> f64 {
    (value * factor).round() / factor
}

/// Like sqlite3_column_int64, which converts any column
fn get_int(row: &Row, index: usize) -> i64 {
    match row.get_ref(index) {
        Ok(ValueRef::Integer(value)) => value,
        Ok(ValueRef::Real(value)) => value as i64,
        Ok(ValueRef::Text(text)) => {
            parse_int_prefix(&String::from_utf8_lossy(text)).map_or(0, i64::from)
        }
        _ => 0,
    }
}

fn get_real(row: &Row, index: usize) -> Option<f64> {
    match row.get_ref(index) {
        Ok(ValueRef::Integer(value)) => Some(value as f64),
        Ok(ValueRef::Real(value)) => Some(value),
        Ok(ValueRef::Text(text)) => {
            Some(String::from_utf8_lossy(text).trim().parse().unwrap_or(0.0))
        }
        Ok(ValueRef::Blob(_)) => Some(0.0),
        _ => None,
    }
}

fn get_text(row: &Row, index: usize) -> Option<String> {
    match row.get_ref(index) {
        Ok(ValueRef::Null) | Err(_) => None,
        Ok(ValueRef::Integer(value)) => Some(value.to_string()),
        Ok(ValueRef::Real(value)) => Some(value.to_string()),
        Ok(ValueRef::Text(text) | ValueRef::Blob(text)) => {
            Some(String::from_utf8_lossy(text).into())
        }
    }
}

fn to_summary(row: &Row) -> Value {
    let text = |index| get_text(row, index).unwrap_or_default();
    let int = |index| get_int(row, index) as i32;
    let real = |index| get_real(row, index).unwrap_or(0.0);
    let encoder_bitrate = int(8);
    json!({
        "uuid": text(0),
        "protocol": text(1),
        "client_name": text(2),
        "device_name": text(3),
        "app_name": text(4),
        "width": int(5),
        "height": int(6),
        "target_fps": int(7),
        "encoder_bitrate_kbps": encoder_bitrate,
        "codec": text(9),
        "hdr": int(10) != 0,
        "yuv444": int(11) != 0,
        "audio_channels": int(12),
        "start_time_unix": real(13),
        "end_time_unix": real(14),
        "duration_seconds": round_to(real(15), 10.0),
        "verdict": get_text(row, 16).unwrap_or_else(|| "unknown".into()),
        "requested_bitrate_kbps": get_real(row, 17).map_or(encoder_bitrate, |_| int(17)),
        "server_version": text(18),
        "host_cpu_model": text(19),
        "host_gpu_model": text(20),
        "stream_gpu_model": text(21),
    })
}

fn to_sample(row: &Row) -> Value {
    let real = |index| get_real(row, index).unwrap_or(0.0);
    let host = |index, factor| match get_real(row, index) {
        Some(value) if value >= 0.0 => round_to(value, factor),
        _ => -1.0,
    };
    let net = |index| match get_real(row, index) {
        Some(value) if value >= 0.0 => value,
        _ => -1.0,
    };
    json!({
        "session_uuid": get_text(row, 0).unwrap_or_default(),
        "timestamp_unix": real(1),
        "bytes_sent_total": get_int(row, 2) as u64,
        "packets_sent_video": get_int(row, 3) as u64,
        "frames_sent": get_int(row, 4) as u64,
        "last_frame_index": get_int(row, 5),
        "video_dropped": get_int(row, 6) as u64,
        "audio_dropped": get_int(row, 7) as u64,
        "client_reported_losses": get_int(row, 8),
        "idr_requests": get_int(row, 9) as i32 as u32,
        "ref_invalidations": get_int(row, 10) as i32 as u32,
        "encode_latency_ms": round_to(real(11), 10.0),
        "actual_fps": round_to(real(12), 10.0),
        "actual_bitrate_kbps": round_to(real(13), 10.0),
        "frame_interval_jitter_ms": round_to(real(14), 100.0),
        "host_cpu_percent": host(15, 10.0),
        "host_gpu_percent": host(16, 10.0),
        "host_gpu_encoder_percent": host(17, 10.0),
        "host_ram_percent": host(18, 10.0),
        "host_vram_percent": host(19, 10.0),
        "host_cpu_temp_c": host(20, 10.0),
        "host_gpu_temp_c": host(21, 10.0),
        "host_net_rx_bps": net(22),
        "host_net_tx_bps": net(23),
    })
}

fn to_event(row: &Row) -> Value {
    json!({
        "session_uuid": get_text(row, 0).unwrap_or_default(),
        "timestamp_unix": get_real(row, 1).unwrap_or(0.0),
        "event_type": get_text(row, 2).unwrap_or_default(),
        "payload": get_text(row, 3).unwrap_or_default(),
    })
}

/// The database to read and the writer's status
fn get_history() -> (Option<Connection>, Value) {
    let history = crate::api::call_json(platform().get_history, &json!({})).unwrap_or_default();
    let path = history["path"].as_str().unwrap_or_default();
    let connection = (!path.is_empty())
        .then(|| {
            Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_FULL_MUTEX,
            )
            .inspect_err(|e| error!("session_history: failed to open read DB: {e}"))
            .ok()
        })
        .flatten()
        .inspect(|connection| {
            let _ = connection.busy_timeout(Duration::from_secs(3));
            let _ = connection.execute_batch("PRAGMA foreign_keys = ON");
        });
    (connection, history["status"].clone())
}

fn read_rows(
    connection: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
    map: fn(&Row) -> Value,
) -> Vec<Value> {
    let Ok(mut statement) = connection.prepare(sql) else {
        return Vec::new();
    };
    let Ok(mut rows) = statement.query(params) else {
        return Vec::new();
    };
    let mut values = Vec::new();
    while let Ok(Some(row)) = rows.next() {
        values.push(map(row));
    }
    values
}

pub fn list(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let param = |name, default: i32| {
        info.get_query(name)
            .and_then(|value| parse_int_prefix(&String::from_utf8_lossy(value)))
            .unwrap_or(default)
    };
    let limit = param("limit", 25).clamp(1, 100);
    let offset = param("offset", 0).max(0);
    let (connection, status) = get_history();
    let sessions = connection.map_or_else(Vec::new, |connection| {
        let sql = format!(
            "SELECT {SUMMARY_COLUMNS} FROM sessions WHERE end_time_unix IS NOT NULL \
             ORDER BY end_time_unix DESC LIMIT ? OFFSET ?"
        );
        read_rows(&connection, &sql, (limit, offset), to_summary)
    });
    reply_json(json!({ "sessions": sessions, "history_status": status }))
}

pub fn get(info: &RawRequest, uuid: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let all = info
        .get_query("full")
        .is_some_and(|value| matches!(value, b"1" | b"true" | b"yes"));
    let (connection, status) = get_history();
    let sql = format!("SELECT {SUMMARY_COLUMNS} FROM sessions WHERE uuid = ?");
    let Some(connection) = connection else {
        return Some(reply_not_found_with("Not Found"));
    };
    let Some(mut detail) = read_rows(&connection, &sql, [uuid], to_summary)
        .into_iter()
        .next()
    else {
        return Some(reply_not_found_with("Not Found"));
    };
    let count = |table| {
        connection
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE session_uuid = ?"),
                [uuid],
                |row| Ok(get_int(row, 0)),
            )
            .unwrap_or(0)
    };
    let (samples, events) = (count("samples"), count("events"));
    let (samples_sql, events_sql) = if all {
        (
            format!(
                "SELECT {SAMPLE_COLUMNS} FROM samples WHERE session_uuid = ?1 ORDER BY timestamp_unix"
            ),
            "SELECT session_uuid, timestamp_unix, event_type, payload FROM events \
             WHERE session_uuid = ?1 ORDER BY timestamp_unix"
                .to_owned(),
        )
    } else {
        (
            format!(
                "SELECT {SAMPLE_COLUMNS} FROM (SELECT {SAMPLE_COLUMNS} FROM samples \
                 WHERE session_uuid = ?1 ORDER BY timestamp_unix DESC LIMIT {SAMPLE_LIMIT}) \
                 ORDER BY timestamp_unix"
            ),
            format!(
                "SELECT session_uuid, timestamp_unix, event_type, payload FROM (SELECT \
                 session_uuid, timestamp_unix, event_type, payload FROM events \
                 WHERE session_uuid = ?1 ORDER BY timestamp_unix DESC LIMIT {EVENT_LIMIT}) \
                 ORDER BY timestamp_unix"
            ),
        )
    };
    detail["total_samples"] = samples.into();
    detail["total_events"] = events.into();
    detail["samples_truncated"] = (!all && samples > SAMPLE_LIMIT).into();
    detail["events_truncated"] = (!all && events > EVENT_LIMIT).into();
    detail["samples"] = read_rows(&connection, &samples_sql, [uuid], to_sample).into();
    detail["events"] = read_rows(&connection, &events_sql, [uuid], to_event).into();
    detail["history_status"] = status;
    reply_json(detail)
}

pub fn delete(info: &RawRequest, uuid: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    Some(
        match unsafe { (platform().delete_history_session)(uuid.into()) } {
            0 => return reply_json(json!({ "status": "ok", "uuid": uuid })),
            1 => reply_not_found_with("Not Found"),
            2 => reply_error(409, "Cannot delete an active session"),
            4 => reply_error(504, "Timed out waiting for session history delete"),
            5 => reply_error(503, "Session history delete failed"),
            _ => reply_error(503, "Session history subsystem unavailable"),
        },
    )
}

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;

CREATE TABLE IF NOT EXISTS sessions (
  uuid TEXT PRIMARY KEY,
  protocol TEXT NOT NULL,
  client_name TEXT,
  device_name TEXT,
  app_name TEXT,
  width INTEGER,
  height INTEGER,
  target_fps INTEGER,
  encoder_bitrate_kbps INTEGER,
  requested_bitrate_kbps INTEGER,
  codec TEXT,
  hdr INTEGER DEFAULT 0,
  yuv444 INTEGER DEFAULT 0,
  audio_channels INTEGER,
  start_time_unix REAL NOT NULL,
  end_time_unix REAL,
  duration_seconds REAL,
  verdict TEXT DEFAULT 'unknown',
  server_version TEXT,
  host_cpu_model TEXT,
  host_gpu_model TEXT,
  stream_gpu_model TEXT
);
SAMPLES_TABLE
CREATE INDEX IF NOT EXISTS idx_samples_session ON samples(session_uuid);
CREATE INDEX IF NOT EXISTS idx_samples_time ON samples(session_uuid, timestamp_unix);
EVENTS_TABLE
CREATE INDEX IF NOT EXISTS idx_events_session ON events(session_uuid);
CREATE INDEX IF NOT EXISTS idx_events_time ON events(session_uuid, timestamp_unix);
CREATE INDEX IF NOT EXISTS idx_sessions_end_time
ON sessions(end_time_unix DESC)
WHERE end_time_unix IS NOT NULL;
";

const SAMPLES_TABLE: &str = "
CREATE TABLE IF NOT EXISTS samples (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_uuid TEXT NOT NULL REFERENCES sessions(uuid) ON DELETE CASCADE,
  timestamp_unix REAL NOT NULL,
  bytes_sent_total INTEGER DEFAULT 0,
  packets_sent_video INTEGER DEFAULT 0,
  frames_sent INTEGER DEFAULT 0,
  last_frame_index INTEGER DEFAULT 0,
  video_dropped INTEGER DEFAULT 0,
  audio_dropped INTEGER DEFAULT 0,
  client_reported_losses INTEGER DEFAULT 0,
  idr_requests INTEGER DEFAULT 0,
  ref_invalidations INTEGER DEFAULT 0,
  encode_latency_ms REAL DEFAULT 0,
  actual_fps REAL DEFAULT 0,
  actual_bitrate_kbps REAL DEFAULT 0,
  frame_interval_jitter_ms REAL DEFAULT 0,
  host_cpu_percent REAL DEFAULT -1,
  host_gpu_percent REAL DEFAULT -1,
  host_gpu_encoder_percent REAL DEFAULT -1,
  host_ram_percent REAL DEFAULT -1,
  host_vram_percent REAL DEFAULT -1,
  host_cpu_temp_c REAL DEFAULT -1,
  host_gpu_temp_c REAL DEFAULT -1,
  host_net_rx_bps REAL DEFAULT -1,
  host_net_tx_bps REAL DEFAULT -1
);";

const EVENTS_TABLE: &str = "
CREATE TABLE IF NOT EXISTS events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_uuid TEXT NOT NULL REFERENCES sessions(uuid) ON DELETE CASCADE,
  timestamp_unix REAL NOT NULL,
  event_type TEXT NOT NULL,
  payload TEXT
);";

#[derive(Deserialize)]
struct Metadata {
    uuid: String,
    protocol: String,
    client_name: String,
    device_name: String,
    app_name: String,
    width: i32,
    height: i32,
    target_fps: i32,
    encoder_bitrate_kbps: i32,
    requested_bitrate_kbps: i32,
    codec: String,
    hdr: bool,
    yuv444: bool,
    audio_channels: i32,
    server_version: String,
    host_cpu_model: String,
    host_gpu_model: String,
    stream_gpu_model: String,
}

/// Doubles a JSON writer turned to null (NaN, infinities) are stored as NULL, as SQLite stores NaN
#[derive(Deserialize)]
struct Sample {
    session_uuid: String,
    timestamp_unix: Option<f64>,
    bytes_sent_total: u64,
    packets_sent_video: u64,
    frames_sent: u64,
    last_frame_index: i64,
    video_dropped: u64,
    audio_dropped: u64,
    client_reported_losses: i64,
    idr_requests: u32,
    ref_invalidations: u32,
    encode_latency_ms: Option<f64>,
    actual_fps: Option<f64>,
    actual_bitrate_kbps: Option<f64>,
    frame_interval_jitter_ms: Option<f64>,
    host_cpu_percent: Option<f64>,
    host_gpu_percent: Option<f64>,
    host_gpu_encoder_percent: Option<f64>,
    host_ram_percent: Option<f64>,
    host_vram_percent: Option<f64>,
    host_cpu_temp_c: Option<f64>,
    host_gpu_temp_c: Option<f64>,
    host_net_rx_bps: Option<f64>,
    host_net_tx_bps: Option<f64>,
}

#[derive(Deserialize)]
struct Event {
    session_uuid: String,
    timestamp_unix: Option<f64>,
    event_type: String,
    payload: String,
}

pub fn get_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Owner-only on the database, its WAL files and its own session_history directory
pub fn restrict_permissions(path: &Path) {
    let wal = |suffix: &str| {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        PathBuf::from(file)
    };
    let directory = path.parent().filter(|parent| {
        parent
            .file_name()
            .is_some_and(|name| name == "session_history")
    });
    let targets = directory
        .map(|directory| (directory.to_path_buf(), true))
        .into_iter()
        .chain([path.to_path_buf(), wal("-wal"), wal("-shm")].map(|file| (file, false)));
    for (target, is_directory) in targets {
        if !target.exists() {
            continue;
        }
        #[cfg(windows)]
        crate::win::restrict_to_administrators(&target, is_directory);
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if is_directory { 0o700 } else { 0o600 };
            if let Err(e) = fs::set_permissions(&target, fs::Permissions::from_mode(mode)) {
                warn!(
                    "session_history: failed to tighten permissions for {}: {e}",
                    target.display()
                );
            }
        }
    }
}

/// The session history database the C++ writer fills
pub struct Store(Connection);

fn has_table(db: &Connection, name: &str) -> bool {
    db.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ? LIMIT 1",
        [name],
        |_| Ok(()),
    )
    .is_ok()
}

fn has_column(db: &Connection, table: &str, column: &str) -> bool {
    db.prepare(&format!("PRAGMA table_info({table})"))
        .and_then(|mut statement| {
            let names = statement.query_map([], |row| row.get::<_, String>(1))?;
            Ok(names.flatten().any(|name| name == column))
        })
        .unwrap_or(false)
}

fn has_delete_cascade(db: &Connection, table: &str) -> bool {
    db.prepare(&format!("PRAGMA foreign_key_list({table})"))
        .and_then(|mut statement| {
            let keys = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(6)?,
                ))
            })?;
            Ok(keys.flatten().any(|(parent, from, on_delete)| {
                parent == "sessions" && from == "session_uuid" && on_delete == "CASCADE"
            }))
        })
        .unwrap_or(false)
}

impl Store {
    /// Creates the database or migrates it to `schema_version`
    pub fn open(path: &str, schema_version: i32) -> Option<Store> {
        let path = Path::new(path);
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            && let Err(e) = fs::create_dir_all(parent)
        {
            error!(
                "session_history: failed to create DB directory {}: {e}",
                parent.display()
            );
            return None;
        }
        restrict_permissions(path);
        let db = Connection::open(path)
            .inspect_err(|e| error!("session_history: failed to open write DB: {e}"))
            .ok()?;
        let store = Store(db);
        let _ = store.0.busy_timeout(Duration::from_millis(3000));
        store.exec("PRAGMA foreign_keys = ON");
        if !store.migrate(schema_version) {
            return None;
        }
        restrict_permissions(path);
        Some(store)
    }

    pub fn exec(&self, sql: &str) -> bool {
        self.0
            .execute_batch(sql)
            .inspect_err(|e| error!("session_history: exec failed: {e}"))
            .is_ok()
    }

    fn migrate(&self, schema_version: i32) -> bool {
        let db = &self.0;
        let existed = ["sessions", "samples", "events"]
            .iter()
            .any(|table| has_table(db, table));
        let schema = SCHEMA
            .replace("SAMPLES_TABLE", SAMPLES_TABLE)
            .replace("EVENTS_TABLE", EVENTS_TABLE);
        if !self.exec(&schema) {
            error!("session_history: schema creation failed");
            return false;
        }
        let set_version = || self.exec(&format!("PRAGMA user_version = {schema_version}"));
        if !existed {
            return set_version();
        }
        let add = |table: &str, column: &str, kind: &str| {
            has_column(db, table, column)
                || self.exec(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"))
                || {
                    error!("session_history: failed to add column {table}.{column}");
                    false
                }
        };
        let rename = |table: &str, old: &str, new: &str| {
            !has_column(db, table, old)
                || has_column(db, table, new)
                || self.exec(&format!("ALTER TABLE {table} RENAME COLUMN {old} TO {new}"))
                || {
                    error!("session_history: failed to rename {table}.{old} to {new}");
                    false
                }
        };
        let version: i32 = db
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap_or(0);
        let migrated = (version >= 2
            || add("sessions", "target_requested_bitrate_kbps", "INTEGER"))
            && (version >= 3
                || (add("sessions", "host_cpu_model", "TEXT")
                    && add("sessions", "host_gpu_model", "TEXT")
                    && [
                        "host_cpu_percent",
                        "host_gpu_percent",
                        "host_gpu_encoder_percent",
                        "host_ram_percent",
                        "host_vram_percent",
                        "host_cpu_temp_c",
                        "host_gpu_temp_c",
                        "host_net_rx_bps",
                        "host_net_tx_bps",
                    ]
                    .iter()
                    .all(|column| add("samples", column, "REAL DEFAULT -1"))))
            && (version >= 4
                || (add("sessions", "yuv444", "INTEGER DEFAULT 0")
                    && add("sessions", "server_version", "TEXT")))
            && (version >= 5 || add("sessions", "stream_gpu_model", "TEXT"))
            && (version >= 6
                || (rename("sessions", "target_bitrate_kbps", "encoder_bitrate_kbps")
                    && rename(
                        "sessions",
                        "target_requested_bitrate_kbps",
                        "requested_bitrate_kbps",
                    )));
        if !migrated {
            return false;
        }
        let cascades = has_delete_cascade(db, "samples") && has_delete_cascade(db, "events");
        if version < 7 || !cascades {
            for (table, create, columns, indexes) in [
                (
                    "samples",
                    SAMPLES_TABLE,
                    &format!("id, {SAMPLE_COLUMNS}"),
                    "CREATE INDEX IF NOT EXISTS idx_samples_session ON samples(session_uuid);\
                     CREATE INDEX IF NOT EXISTS idx_samples_time ON samples(session_uuid, timestamp_unix);",
                ),
                (
                    "events",
                    EVENTS_TABLE,
                    &"id, session_uuid, timestamp_unix, event_type, payload".to_owned(),
                    "CREATE INDEX IF NOT EXISTS idx_events_session ON events(session_uuid);\
                     CREATE INDEX IF NOT EXISTS idx_events_time ON events(session_uuid, timestamp_unix);",
                ),
            ] {
                let legacy = format!("{table}_legacy_no_cascade");
                if !self.exec("PRAGMA foreign_keys = OFF") {
                    error!(
                        "session_history: failed to rebuild {table} table with ON DELETE CASCADE"
                    );
                    return false;
                }
                let rebuilt = self.exec(&format!("ALTER TABLE {table} RENAME TO {legacy}"))
                    && self.exec(create)
                    && self.exec(&format!(
                        "INSERT INTO {table} ({columns}) SELECT {columns} FROM {legacy}"
                    ))
                    && self.exec(&format!("DROP TABLE {legacy}"))
                    && self.exec(indexes);
                if !self.exec("PRAGMA foreign_keys = ON") || !rebuilt {
                    error!(
                        "session_history: failed to rebuild {table} table with ON DELETE CASCADE"
                    );
                    return false;
                }
            }
        }
        set_version()
    }

    fn is_live(&self, uuid: &str) -> bool {
        self.0
            .query_row(
                "SELECT end_time_unix FROM sessions WHERE uuid = ?",
                [uuid],
                |row| row.get::<_, Option<f64>>(0),
            )
            .is_ok_and(|end| end.is_none())
    }

    fn run(&self, what: &str, sql: &str, parameters: impl rusqlite::Params) -> Option<usize> {
        self.0
            .execute(sql, parameters)
            .inspect_err(|e| error!("session_history: {what} failed: {e}"))
            .ok()
    }

    fn begin(&self, metadata: &Metadata) -> bool {
        let m = metadata;
        let inserted = self.run(
            &format!("begin_session insert for uuid={}", m.uuid),
            "INSERT OR IGNORE INTO sessions \
             (uuid, protocol, client_name, device_name, app_name, \
              width, height, target_fps, encoder_bitrate_kbps, requested_bitrate_kbps, \
              codec, hdr, yuv444, audio_channels, start_time_unix, server_version, host_cpu_model, host_gpu_model, stream_gpu_model) \
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                m.uuid,
                m.protocol,
                m.client_name,
                m.device_name,
                m.app_name,
                m.width,
                m.height,
                m.target_fps,
                m.encoder_bitrate_kbps,
                m.requested_bitrate_kbps,
                m.codec,
                m.hdr,
                m.yuv444,
                m.audio_channels,
                get_now(),
                m.server_version,
                m.host_cpu_model,
                m.host_gpu_model,
                m.stream_gpu_model,
            ],
        );
        if inserted == Some(0) {
            warn!(
                "session_history: begin_session ignored - uuid already present in DB: {} (sessions will be merged into the existing row)",
                m.uuid
            );
        }
        inserted.is_some()
    }

    fn end(&self, uuid: &str, end_time: f64) -> bool {
        let verdict = self
            .0
            .query_row(
                "SELECT COUNT(*), \
                 SUM(CASE WHEN encode_latency_ms > 16 THEN 1 ELSE 0 END), \
                 MAX(client_reported_losses), MAX(frames_sent) \
                 FROM samples WHERE session_uuid = ?",
                [uuid],
                |row| {
                    let int = |index| {
                        row.get::<_, Option<i64>>(index)
                            .map(Option::unwrap_or_default)
                    };
                    Ok((int(0)?, int(1)?, int(2)?, int(3)?))
                },
            )
            .ok()
            .filter(|(count, ..)| *count > 0)
            .map_or("unknown", |(_, high_latency, losses, frames)| {
                let loss_ratio = if frames > 0 {
                    losses as f64 / frames as f64
                } else {
                    0.0
                };
                if loss_ratio > 0.05 {
                    "failed"
                } else if high_latency > 0 || losses > 0 {
                    "degraded"
                } else {
                    "healthy"
                }
            });
        self.run(
            &format!("end_session update for uuid={uuid}"),
            "UPDATE sessions SET end_time_unix = ?, duration_seconds = ? - start_time_unix, verdict = ? WHERE uuid = ?",
            params![end_time, end_time, verdict, uuid],
        )
        .is_some()
    }

    /// Keeps the newest `limit` rows of the session
    fn trim(&self, what: &str, table: &str, uuid: &str, limit: i32) -> bool {
        self.run(
            &format!("{what} trim for uuid={uuid}"),
            &format!(
                "DELETE FROM {table} WHERE id IN (\
                 SELECT id FROM {table} WHERE session_uuid = ? \
                 ORDER BY timestamp_unix DESC, id DESC LIMIT -1 OFFSET ?)"
            ),
            params![uuid, limit],
        )
        .is_some()
    }

    fn add_sample(&self, s: &Sample, limit: i32) -> bool {
        if !self.is_live(&s.session_uuid) {
            debug!(
                "session_history: dropping stale sample for ended or missing session {}",
                s.session_uuid
            );
            return true;
        }
        self.run(
            &format!("sample insert for uuid={}", s.session_uuid),
            &format!(
                "INSERT INTO samples ({SAMPLE_COLUMNS}) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"
            ),
            params![
                s.session_uuid,
                s.timestamp_unix,
                s.bytes_sent_total as i64,
                s.packets_sent_video as i64,
                s.frames_sent as i64,
                s.last_frame_index,
                s.video_dropped as i64,
                s.audio_dropped as i64,
                s.client_reported_losses,
                s.idr_requests as i32,
                s.ref_invalidations as i32,
                s.encode_latency_ms,
                s.actual_fps,
                s.actual_bitrate_kbps,
                s.frame_interval_jitter_ms,
                s.host_cpu_percent,
                s.host_gpu_percent,
                s.host_gpu_encoder_percent,
                s.host_ram_percent,
                s.host_vram_percent,
                s.host_cpu_temp_c,
                s.host_gpu_temp_c,
                s.host_net_rx_bps,
                s.host_net_tx_bps,
            ],
        )
        .is_some()
            && self.trim("sample", "samples", &s.session_uuid, limit)
    }

    fn add_event(&self, e: &Event, limit: i32) -> bool {
        if !self.is_live(&e.session_uuid) {
            debug!(
                "session_history: dropping stale event for ended or missing session {} type={}",
                e.session_uuid, e.event_type
            );
            return true;
        }
        let what = format!(
            "event insert for uuid={} type={}",
            e.session_uuid, e.event_type
        );
        self.run(
            &what,
            "INSERT INTO events (session_uuid, timestamp_unix, event_type, payload) VALUES (?,?,?,?)",
            params![e.session_uuid, e.timestamp_unix, e.event_type, e.payload],
        )
        .is_some()
            && self.trim("event", "events", &e.session_uuid, limit)
    }

    fn delete(&self, uuid: &str) -> Option<usize> {
        self.run(
            &format!("delete for uuid={uuid}"),
            "DELETE FROM sessions WHERE uuid = ?",
            [uuid],
        )
    }

    fn prune(&self, max_sessions: i32, ended_before: f64, max_bytes: u64) -> bool {
        if max_sessions > 0
            && !self.exec(&format!(
                "DELETE FROM sessions WHERE end_time_unix IS NOT NULL AND uuid NOT IN (\
                 SELECT uuid FROM sessions WHERE end_time_unix IS NOT NULL \
                 ORDER BY end_time_unix DESC LIMIT {max_sessions})"
            ))
        {
            return false;
        }
        if ended_before > 0.0
            && self
                .run(
                    "TTL session prune",
                    "DELETE FROM sessions WHERE end_time_unix IS NOT NULL AND end_time_unix < ?",
                    [ended_before],
                )
                .is_none()
        {
            return false;
        }
        if max_bytes == 0 {
            return true;
        }
        let pragma = |name: &str| {
            self.0
                .query_row(&format!("PRAGMA {name}"), [], |row| row.get::<_, i64>(0))
                .map_or(0, |value| value.max(0) as u64)
        };
        while pragma("page_count").saturating_sub(pragma("freelist_count")) * pragma("page_size")
            > max_bytes
        {
            let oldest = self.0.query_row(
                "SELECT uuid FROM sessions WHERE end_time_unix IS NOT NULL ORDER BY end_time_unix ASC LIMIT 1",
                [],
                |row| row.get::<_, Option<String>>(0),
            );
            match oldest {
                Ok(Some(uuid)) if !uuid.is_empty() => {
                    if self.delete(&uuid).is_none() {
                        return false;
                    }
                }
                Ok(_) | Err(rusqlite::Error::QueryReturnedNoRows) => break,
                Err(e) => {
                    error!("session_history: prepare failed: {e}");
                    return false;
                }
            }
        }
        true
    }

    /// Applies a writer command `{kind, ...}`; for delete returns 0 deleted, 1 not found, 2 failed,
    /// else 1 if it was applied
    pub fn apply(&self, command: &Value) -> i32 {
        fn parse<T: serde::de::DeserializeOwned>(command: &Value, what: &str) -> Option<T> {
            T::deserialize(&command[what]).ok()
        }
        let limit = command["limit"].as_i64().unwrap_or(0) as i32;
        let uuid = command["uuid"].as_str().unwrap_or_default();
        let applied = match command["kind"].as_str().unwrap_or_default() {
            "begin" => parse(command, "metadata").is_some_and(|metadata| self.begin(&metadata)),
            "end" => self.end(uuid, get_now()),
            "delete" => {
                let Some(affected) = self.delete(uuid) else {
                    return 2;
                };
                info!("Deleted session {uuid} from history (rows={affected})");
                return i32::from(affected == 0);
            }
            "sample" => {
                parse(command, "sample").is_some_and(|sample| self.add_sample(&sample, limit))
            }
            "event" => parse(command, "event").is_some_and(|event| self.add_event(&event, limit)),
            "prune" => self.prune(
                command["max_sessions"].as_i64().unwrap_or(0) as i32,
                command["ended_before"].as_f64().unwrap_or(0.0),
                command["max_bytes"].as_u64().unwrap_or(0),
            ),
            "set_end_time" => {
                let time = command["time"].as_f64().unwrap_or(0.0);
                self.run(
                    &format!("force_set_end_time for uuid={uuid}"),
                    "UPDATE sessions SET end_time_unix = ?, duration_seconds = ? - start_time_unix WHERE uuid = ?",
                    params![time, time, uuid],
                )
                .is_some_and(|changed| changed > 0)
            }
            _ => false,
        };
        i32::from(applied)
    }
}
