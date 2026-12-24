//! The session history: running sessions are sampled into a database, which the web UI shows

use std::collections::{HashMap, VecDeque};
use std::ffi::{c_char, c_int};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use log::{debug, error, info, warn};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, Row, params};
use serde_json::{Value, json};

use crate::apps::parse_int_prefix;
use crate::host_stats::{self, Stats};
use crate::http::{RawRequest, RawStr};
use crate::webui::{Query, Reply, authenticate, reply_error, reply_json, reply_not_found_with};
use crate::{settings, to_str};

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
fn open_history() -> (Option<Connection>, Value) {
    let writer = lock_writer();
    let pending = |matches: fn(&Command) -> bool| {
        writer
            .queue
            .iter()
            .filter(|command| matches(command))
            .count()
    };
    let status = json!({
        "available": writer.running,
        "degraded": writer.degraded,
        "dropped_samples": writer.dropped_samples,
        "failed_writes": writer.failed_writes,
        "pending_control_commands": pending(Command::is_control),
        "pending_priority_commands": pending(|command| matches!(command, Command::Event(_))),
        "pending_regular_commands": 0,
        "pending_samples": pending(|command| matches!(command, Command::Sample(_))),
    });
    let path = writer.path.clone();
    drop(writer);
    let connection = path
        .and_then(|path| {
            Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_FULL_MUTEX,
            )
            .inspect_err(|e| error!("session_history: failed to open read DB: {e}"))
            .ok()
        })
        .inspect(|connection| {
            let _ = connection.busy_timeout(Duration::from_secs(3));
            let _ = connection.execute_batch("PRAGMA foreign_keys = ON");
        });
    (connection, status)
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
    let (connection, status) = open_history();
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
    let (connection, status) = open_history();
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
    if !lock_writer().is_available() {
        return Some(reply_error(503, "Session history subsystem unavailable"));
    }
    if lock_active().contains_key(uuid) {
        return Some(reply_error(409, "Cannot delete an active session"));
    }
    let (done, deleted) = sync_channel(1);
    if !enqueue(Command::Delete(uuid.into(), done)) {
        return Some(reply_error(503, "Session history subsystem unavailable"));
    }
    Some(match deleted.recv_timeout(Duration::from_secs(5)) {
        Ok(Some(0)) => reply_not_found_with("Not Found"),
        Ok(Some(_)) => return reply_json(json!({ "status": "ok", "uuid": uuid })),
        Err(RecvTimeoutError::Timeout) => {
            error!("session_history: timed out waiting for delete completion for uuid={uuid}");
            reply_error(504, "Timed out waiting for session history delete")
        }
        Ok(None) | Err(RecvTimeoutError::Disconnected) => {
            reply_error(503, "Session history delete failed")
        }
    })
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

struct Metadata {
    uuid: String,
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

struct Sample {
    session_uuid: String,
    timestamp_unix: f64,
    bytes_sent_total: u64,
    packets_sent_video: u64,
    frames_sent: u64,
    last_frame_index: i64,
    client_reported_losses: i64,
    idr_requests: i64,
    ref_invalidations: i64,
    encode_latency_ms: f64,
    rates: Rates,
    host: Stats,
}

struct Event {
    session_uuid: String,
    timestamp_unix: f64,
    event_type: &'static str,
    payload: String,
}

fn get_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Owner-only on the database, its WAL files and its own session_history directory
fn restrict_permissions(path: &Path) {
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

/// The session history database
struct Store(Connection);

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
    /// Creates the database or migrates it
    fn open(path: &Path) -> Option<Store> {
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
        if !store.migrate() {
            return None;
        }
        restrict_permissions(path);
        Some(store)
    }

    fn exec(&self, sql: &str) -> bool {
        self.0
            .execute_batch(sql)
            .inspect_err(|e| error!("session_history: exec failed: {e}"))
            .is_ok()
    }

    fn migrate(&self) -> bool {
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
        let set_version = || self.exec("PRAGMA user_version = 7");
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
                "rtsp",
                m.device_name,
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

    fn end(&self, uuid: &str, stream_gpu_model: &str, end_time: f64) -> bool {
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
            "UPDATE sessions SET end_time_unix = ?, duration_seconds = ? - start_time_unix, verdict = ?, \
             stream_gpu_model = COALESCE(NULLIF(?, ''), stream_gpu_model) WHERE uuid = ?",
            params![end_time, end_time, verdict, stream_gpu_model, uuid],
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

    fn add_sample(&self, s: &Sample) -> bool {
        if !self.is_live(&s.session_uuid) {
            debug!(
                "session_history: dropping stale sample for ended or missing session {}",
                s.session_uuid
            );
            return true;
        }
        let host = &s.host;
        let get_percent = |used, total| {
            host_stats::get_percent(used, total).map_or(-1.0, |percent| percent.min(100.0))
        };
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
                0,
                0,
                s.client_reported_losses,
                s.idr_requests,
                s.ref_invalidations,
                s.encode_latency_ms,
                s.rates.fps,
                s.rates.bitrate_kbps,
                s.rates.frame_interval_jitter_ms,
                host.cpu_percent.unwrap_or(-1.0),
                host.gpu_percent.unwrap_or(-1.0),
                host.gpu_encoder_percent.unwrap_or(-1.0),
                get_percent(host.ram_used_bytes, host.ram_total_bytes),
                get_percent(host.vram_used_bytes, host.vram_total_bytes),
                host.cpu_temp_c.unwrap_or(-1.0),
                host.gpu_temp_c.unwrap_or(-1.0),
                host.net_rx_bps.unwrap_or(-1.0),
                host.net_tx_bps.unwrap_or(-1.0),
            ],
        )
        .is_some()
            && self.trim("sample", "samples", &s.session_uuid, 7200)
    }

    fn add_event(&self, e: &Event) -> bool {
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
            && self.trim("event", "events", &e.session_uuid, 2000)
    }

    fn delete(&self, uuid: &str) -> Option<usize> {
        self.run(
            &format!("delete for uuid={uuid}"),
            "DELETE FROM sessions WHERE uuid = ?",
            [uuid],
        )
    }

    /// Keeps the newest 50 ended sessions within the age and size limits
    fn prune(&self, settings: Settings) -> bool {
        if !self.exec(
            "DELETE FROM sessions WHERE end_time_unix IS NOT NULL AND uuid NOT IN (\
             SELECT uuid FROM sessions WHERE end_time_unix IS NOT NULL \
             ORDER BY end_time_unix DESC LIMIT 50)",
        ) {
            return false;
        }
        if settings.ttl_days > 0
            && self
                .run(
                    "TTL session prune",
                    "DELETE FROM sessions WHERE end_time_unix IS NOT NULL AND end_time_unix < ?",
                    [get_now() - f64::from(settings.ttl_days) * 86400.0],
                )
                .is_none()
        {
            return false;
        }
        if settings.size_limit_mb <= 0 {
            return true;
        }
        let max_bytes = (settings.size_limit_mb as u64) << 20;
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

    /// Applies the commands in one transaction and reports the deletions once it's committed
    fn write(&self, commands: Vec<Command>, settings: Settings) -> bool {
        if !self.exec("BEGIN IMMEDIATE TRANSACTION") {
            error!("session_history: failed to begin transaction");
            return false;
        }
        let mut deletions = Vec::new();
        let mut has_pruned = false;
        let applied = commands.into_iter().all(|command| match command {
            Command::Begin(metadata) => self.begin(&metadata),
            Command::End {
                uuid,
                stream_gpu_model,
            } => self.end(&uuid, &stream_gpu_model, get_now()),
            Command::Delete(uuid, done) => {
                let deleted = self.delete(&uuid);
                if let Some(rows) = deleted {
                    info!("Deleted session {uuid} from history (rows={rows})");
                }
                deletions.push((done, deleted));
                deleted.is_some()
            }
            Command::Prune => {
                has_pruned = true;
                self.prune(settings)
            }
            Command::Sample(sample) => self.add_sample(&sample),
            Command::Event(event) => self.add_event(&event),
        });
        let committed = applied && self.exec("COMMIT");
        if applied && !committed {
            error!("session_history: failed to commit transaction");
        }
        if !committed {
            self.exec("ROLLBACK");
        } else if has_pruned {
            self.exec("PRAGMA wal_checkpoint(TRUNCATE)");
            if let Some(path) = self.0.path() {
                restrict_permissions(Path::new(path));
            }
        }
        for (done, deleted) in deletions {
            let _ = done.send(deleted.filter(|_| committed));
        }
        committed
    }
}

#[derive(Clone, Copy, Default)]
struct Settings {
    enabled: bool,
    /// 0 for no limit, as the size limit
    ttl_days: c_int,
    size_limit_mb: c_int,
}

impl Settings {
    fn read() -> Settings {
        let settings = settings::get().sunshine;
        Settings {
            enabled: settings.session_history_enabled,
            ttl_days: settings.session_history_ttl_days,
            size_limit_mb: settings.session_history_db_size_limit_mb,
        }
    }
}

enum Command {
    Begin(Box<Metadata>),
    End {
        uuid: String,
        /// Empty if unknown
        stream_gpu_model: String,
    },
    /// Answers with the number of deleted sessions, None if it failed
    Delete(String, SyncSender<Option<usize>>),
    Prune,
    Sample(Box<Sample>),
    Event(Event),
}

impl Command {
    fn is_control(&self) -> bool {
        !matches!(self, Command::Sample(_) | Command::Event(_))
    }
}

#[derive(Default)]
struct Writer {
    settings: Settings,
    /// The database the web UI reads
    path: Option<PathBuf>,
    running: bool,
    queue: VecDeque<Command>,
    degraded: bool,
    dropped_samples: u64,
    failed_writes: u64,
}

impl Writer {
    fn is_available(&self) -> bool {
        self.settings.enabled && self.running
    }
}

static WRITER: LazyLock<Mutex<Writer>> = LazyLock::new(Mutex::default);
static WRITER_CHANGED: Condvar = Condvar::new();

fn lock_writer() -> MutexGuard<'static, Writer> {
    WRITER.lock().unwrap_or_else(PoisonError::into_inner)
}

fn enqueue(command: Command) -> bool {
    let mut writer = lock_writer();
    if !writer.is_available() {
        return false;
    }
    let (limit, is_same_kind): (usize, fn(&Command) -> bool) = match command {
        Command::Sample(_) => (4096, |command| matches!(command, Command::Sample(_))),
        Command::Event(_) => (1024, |command| matches!(command, Command::Event(_))),
        _ => (512, Command::is_control),
    };
    if writer
        .queue
        .iter()
        .filter(|command| is_same_kind(command))
        .count()
        >= limit
    {
        match command {
            Command::Sample(_) => {
                writer.dropped_samples += 1;
                writer.degraded = true;
                warn!("session_history: dropping sample because writer sample queue is full");
            }
            Command::Event(_) => {
                error!("session_history: priority writer queue is full; rejecting command");
            }
            _ => error!("session_history: control writer queue is full; rejecting command"),
        }
        return false;
    }
    writer.queue.push_back(command);
    WRITER_CHANGED.notify_one();
    true
}

/// Writes what is queued until the writer stops, then the rest
fn run_writer(store: Store) {
    loop {
        let mut writer = WRITER_CHANGED
            .wait_while(lock_writer(), |writer| {
                writer.running && writer.queue.is_empty()
            })
            .unwrap_or_else(PoisonError::into_inner);
        if writer.queue.is_empty() {
            return;
        }
        let commands = writer.queue.drain(..).collect();
        let settings = writer.settings;
        drop(writer);
        if !store.write(commands, settings) {
            error!("session_history: failed to process writer batch");
            let mut writer = lock_writer();
            writer.failed_writes += 1;
            writer.degraded = true;
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Rates {
    fps: f64,
    bitrate_kbps: f64,
    /// The standard deviation of the frame interval's averages between samples
    frame_interval_jitter_ms: f64,
}

#[derive(Default)]
struct Active {
    device_name: String,
    app_name: String,
    /// The counters of the last sample
    timestamp: Option<f64>,
    frames: u64,
    bytes: u64,
    losses: i64,
    intervals: u32,
    mean_interval_ms: f64,
    squared_deviations: f64,
    rates: Rates,
    has_lost: bool,
    ticks_without_frames: u32,
    is_stalled: bool,
}

impl Active {
    fn detect_events(&mut self, frames: u64, losses: i64) -> Vec<(&'static str, String)> {
        let mut events = Vec::new();
        if !self.has_lost && losses > 0 {
            self.has_lost = true;
            events.push(("first_drop_in_session", String::new()));
        }
        if losses - self.losses >= 5 {
            events.push(("drop_burst", (losses - self.losses).to_string()));
        }
        if frames > self.frames {
            self.ticks_without_frames = 0;
            if self.is_stalled {
                self.is_stalled = false;
                events.push(("recovery", String::new()));
            }
        } else {
            self.ticks_without_frames += 1;
            if !self.is_stalled && self.ticks_without_frames >= 2 {
                self.is_stalled = true;
                events.push(("stall", String::new()));
            }
        }
        events
    }

    fn update(&mut self, timestamp: f64, frames: u64, bytes: u64, losses: i64) {
        if let Some(elapsed) = self
            .timestamp
            .map(|last| timestamp - last)
            .filter(|elapsed| *elapsed > 0.01)
            && let Some(new_frames) = frames.checked_sub(self.frames)
            && let Some(new_bytes) = bytes.checked_sub(self.bytes)
        {
            self.rates.fps = new_frames as f64 / elapsed;
            self.rates.bitrate_kbps = new_bytes as f64 * 8.0 / (elapsed * 1000.0);
            if new_frames > 0 {
                let interval = elapsed * 1000.0 / new_frames as f64;
                self.intervals += 1;
                let deviation = interval - self.mean_interval_ms;
                self.mean_interval_ms += deviation / f64::from(self.intervals);
                self.squared_deviations += deviation * (interval - self.mean_interval_ms);
                self.rates.frame_interval_jitter_ms = if self.intervals > 1 {
                    (self.squared_deviations / f64::from(self.intervals - 1)).sqrt()
                } else {
                    0.0
                };
            }
        }
        self.timestamp = Some(timestamp);
        self.frames = frames;
        self.bytes = bytes;
        self.losses = losses;
    }
}

static ACTIVE: LazyLock<Mutex<HashMap<String, Active>>> = LazyLock::new(Mutex::default);
static LIST_SESSIONS: OnceLock<Query> = OnceLock::new();

fn lock_active() -> MutexGuard<'static, HashMap<String, Active>> {
    ACTIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The RTSP sessions
fn read_sessions() -> Vec<Value> {
    let Some(query) = LIST_SESSIONS.get() else {
        return Vec::new();
    };
    match crate::api::call_json(*query, &json!({})) {
        Ok(mut list) => match list["sessions"].take() {
            Value::Array(sessions) => sessions,
            _ => Vec::new(),
        },
        Err(e) => {
            error!("session_history: couldn't list the sessions: {e}");
            Vec::new()
        }
    }
}

fn sample_sessions() {
    let timestamp = get_now();
    let host = host_stats::get_latest();
    for session in read_sessions() {
        let uuid = session["uuid"].as_str().unwrap_or_default();
        let unsigned = |key: &str| session[key].as_u64().unwrap_or(0);
        let (frames, bytes) = (unsigned("frames_sent"), unsigned("bytes_sent"));
        let losses = session["client_reported_losses"].as_i64().unwrap_or(0);
        let (events, rates) = {
            let mut active = lock_active();
            let Some(active) = active.get_mut(uuid) else {
                continue;
            };
            let events = active.detect_events(frames, losses);
            active.update(timestamp, frames, bytes, losses);
            (events, active.rates)
        };
        for (event_type, payload) in events {
            enqueue(Command::Event(Event {
                session_uuid: uuid.into(),
                timestamp_unix: timestamp,
                event_type,
                payload,
            }));
        }
        enqueue(Command::Sample(Box::new(Sample {
            session_uuid: uuid.into(),
            timestamp_unix: timestamp,
            bytes_sent_total: bytes,
            packets_sent_video: unsigned("packets_sent"),
            frames_sent: frames,
            last_frame_index: session["last_frame_index"].as_i64().unwrap_or(0),
            client_reported_losses: losses,
            idr_requests: unsigned("idr_requests") as i64,
            ref_invalidations: unsigned("invalidate_ref_count") as i64,
            encode_latency_ms: session["encode_latency_ms"].as_f64().unwrap_or(0.0),
            rates,
            host: host.clone(),
        })));
    }
}

fn run_sampler(stopped: &Receiver<()>) {
    loop {
        if !lock_active().is_empty() {
            sample_sessions();
        }
        if stopped.recv_timeout(Duration::from_secs(2)) != Err(RecvTimeoutError::Timeout) {
            return;
        }
    }
}

fn round_session(session: &mut Value, digits: &[(&str, f64)]) {
    for (key, factor) in digits {
        if let Some(value) = session[*key].as_f64() {
            session[*key] = round_to(value, *factor).into();
        }
    }
}

/// The RTSP sessions, sampled or not
pub fn list_streams(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let mut sessions = read_sessions();
    for session in &mut sessions {
        round_session(
            session,
            &[("encode_latency_ms", 10.0), ("uptime_seconds", 10.0)],
        );
    }
    reply_json(json!({ "sessions": sessions }))
}

pub fn list_active(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let streams = read_sessions();
    let active = lock_active();
    let sessions: Vec<Value> = streams
        .into_iter()
        .filter_map(|session| {
            let active = active.get(session["uuid"].as_str()?)?;
            let requested_bitrate = match &session["requested_bitrate_kbps"] {
                bitrate if *bitrate == 0 => &session["encoder_bitrate_kbps"],
                bitrate => bitrate,
            };
            let mut output = json!({
                "protocol": "rtsp",
                "client_name": active.device_name,
                "app_name": active.app_name,
                "target_fps": session["fps"],
                "requested_bitrate_kbps": requested_bitrate,
                "actual_fps": active.rates.fps,
                "actual_bitrate_kbps": active.rates.bitrate_kbps,
                "frame_interval_jitter_ms": active.rates.frame_interval_jitter_ms,
            });
            for key in [
                "uuid",
                "device_name",
                "width",
                "height",
                "encoder_bitrate_kbps",
                "codec",
                "hdr",
                "yuv444",
                "stream_gpu_model",
                "uptime_seconds",
                "encode_latency_ms",
                "frames_sent",
                "bytes_sent",
                "client_reported_losses",
                "idr_requests",
            ] {
                output[key] = session[key].clone();
            }
            round_session(
                &mut output,
                &[
                    ("uptime_seconds", 10.0),
                    ("actual_fps", 10.0),
                    ("actual_bitrate_kbps", 10.0),
                    ("encode_latency_ms", 10.0),
                    ("frame_interval_jitter_ms", 100.0),
                ],
            );
            Some(output)
        })
        .collect();
    drop(active);
    reply_json(json!({ "sessions": sessions }))
}

#[derive(Default)]
struct Lifecycle {
    path: PathBuf,
    writer: Option<JoinHandle<()>>,
    sampler: Option<(Sender<()>, JoinHandle<()>)>,
}

static LIFECYCLE: LazyLock<Mutex<Lifecycle>> = LazyLock::new(Mutex::default);

impl Lifecycle {
    fn lock() -> MutexGuard<'static, Lifecycle> {
        LIFECYCLE.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn start(&mut self) {
        lock_writer().path = Some(self.path.clone());
        if self.writer.is_none() {
            if !lock_writer().settings.enabled {
                info!("session_history: disabled by configuration");
                return;
            }
            info!(
                "session_history: initializing database at {}",
                self.path.display()
            );
            let Some(store) = Store::open(&self.path) else {
                return;
            };
            {
                let mut writer = lock_writer();
                writer.running = true;
                writer.degraded = false;
                writer.dropped_samples = 0;
                writer.failed_writes = 0;
            }
            self.writer = thread::Builder::new()
                .name("history-writer".into())
                .spawn(move || run_writer(store))
                .inspect_err(|e| error!("session_history: couldn't start the writer: {e}"))
                .ok();
            if self.writer.is_none() {
                lock_writer().running = false;
                return;
            }
            enqueue(Command::Prune);
            info!("session_history: initialized");
        }
        if self.sampler.is_none() {
            let (stop, stopped) = channel();
            self.sampler = thread::Builder::new()
                .name("history-sampler".into())
                .spawn(move || run_sampler(&stopped))
                .inspect_err(|e| error!("session_history: couldn't start the sampler: {e}"))
                .ok()
                .map(|thread| (stop, thread));
        }
    }

    /// Writes what is queued and closes the database
    fn stop(&mut self) {
        if let Some((stop, thread)) = self.sampler.take() {
            drop(stop);
            let _ = thread.join();
        }
        lock_active().clear();
        lock_writer().running = false;
        WRITER_CHANGED.notify_all();
        if let Some(thread) = self.writer.take() {
            let _ = thread.join();
        }
        lock_writer().path = None;
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_history_init(path: *const c_char, list_sessions: Query) {
    let _ = LIST_SESSIONS.set(list_sessions);
    let mut lifecycle = Lifecycle::lock();
    lifecycle.path = PathBuf::from(&*to_str(path));
    lock_writer().settings = Settings::read();
    lifecycle.start();
}

#[unsafe(no_mangle)]
extern "C" fn rust_history_shutdown() {
    let mut lifecycle = Lifecycle::lock();
    info!("session_history: shutting down");
    lifecycle.stop();
    lifecycle.path = PathBuf::new();
    info!("session_history: shut down");
}

pub fn reload_settings() {
    let mut lifecycle = Lifecycle::lock();
    let settings = Settings::read();
    lock_writer().settings = settings;
    if !settings.enabled {
        lifecycle.stop();
    } else if !lifecycle.path.as_os_str().is_empty() {
        lifecycle.start();
        enqueue(Command::Prune);
    }
}

#[repr(C)]
struct RawSession {
    uuid: RawStr,
    device_name: RawStr,
    app_name: RawStr,
    width: c_int,
    height: c_int,
    target_fps: c_int,
    encoder_bitrate_kbps: c_int,
    requested_bitrate_kbps: c_int,
    codec: RawStr,
    hdr: bool,
    yuv444: bool,
    audio_channels: c_int,
    server_version: RawStr,
    stream_gpu_model: RawStr,
}

fn enqueue_lifecycle_event(uuid: &str, event_type: &'static str) {
    if !enqueue(Command::Event(Event {
        session_uuid: uuid.into(),
        timestamp_unix: get_now(),
        event_type,
        payload: String::new(),
    })) {
        error!("session_history: failed to queue {event_type} event for uuid={uuid}");
    }
}

#[unsafe(no_mangle)]
extern "C" fn rust_history_is_available() -> bool {
    lock_writer().is_available()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_history_begin_session(session: *const RawSession) {
    if !lock_writer().is_available() {
        return;
    }
    let session = unsafe { &*session };
    let text = |text: &RawStr| String::from_utf8_lossy(unsafe { text.as_bytes() }).into_owned();
    let uuid = text(&session.uuid);
    info!("session_history: begin_session uuid={uuid} protocol=rtsp");
    let host = host_stats::get_info();
    let metadata = Metadata {
        uuid: uuid.clone(),
        device_name: text(&session.device_name),
        app_name: text(&session.app_name),
        width: session.width,
        height: session.height,
        target_fps: session.target_fps,
        encoder_bitrate_kbps: session.encoder_bitrate_kbps,
        requested_bitrate_kbps: session.requested_bitrate_kbps,
        codec: text(&session.codec),
        hdr: session.hdr,
        yuv444: session.yuv444,
        audio_channels: session.audio_channels,
        server_version: text(&session.server_version),
        host_cpu_model: host.cpu_model,
        host_gpu_model: host.gpu_model,
        stream_gpu_model: text(&session.stream_gpu_model),
    };
    lock_active().insert(
        uuid.clone(),
        Active {
            device_name: metadata.device_name.clone(),
            app_name: metadata.app_name.clone(),
            ..Default::default()
        },
    );
    if !enqueue(Command::Begin(Box::new(metadata))) {
        error!("session_history: failed to queue begin_session for uuid={uuid}");
    }
    enqueue_lifecycle_event(&uuid, "stream_started");
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_history_end_session(
    uuid: *const c_char,
    stream_gpu_model: *const c_char,
) {
    let uuid = to_str(uuid);
    lock_active().remove(&*uuid);
    if !lock_writer().is_available() {
        return;
    }
    info!("session_history: end_session uuid={uuid}");
    enqueue_lifecycle_event(&uuid, "stream_ended");
    if !enqueue(Command::End {
        uuid: uuid.clone().into_owned(),
        stream_gpu_model: to_str(stream_gpu_model).into_owned(),
    }) {
        error!("session_history: failed to queue end_session for uuid={uuid}");
    }
    enqueue(Command::Prune);
}
