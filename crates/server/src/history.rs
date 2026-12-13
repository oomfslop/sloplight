//! The web UI's view of the session history database, which the C++ server writes

use std::time::Duration;

use log::error;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, Row};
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
