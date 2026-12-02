use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

use crate::session_manager::{SessionMessage, SessionMeta};

use super::blocks::assign_turn_ids;
use super::opencode_blocks::{message_from_parts, PartLocator};
use super::utils::{parse_timestamp_to_ms, path_basename, truncate_summary, ScanStatus};

const PROVIDER_ID: &str = "opencode";

/// Return the OpenCode base directory (`$XDG_DATA_HOME/opencode`).
///
/// Respects `XDG_DATA_HOME` on all platforms; falls back to
/// `~/.local/share/opencode/`.
pub(crate) fn get_opencode_base_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("opencode");
        }
    }
    crate::session_manager::support::get_home_dir().join(".local/share/opencode")
}

/// Return the OpenCode JSON storage directory (legacy flat-file layout).
pub(crate) fn get_opencode_data_dir() -> PathBuf {
    get_opencode_base_dir().join("storage")
}

fn get_opencode_db_path() -> PathBuf {
    crate::session_manager::support::get_opencode_db_path()
}

/// OpenCode SQLite schema layout.
///
/// V1 uses `session` / `message` / `part` tables; V2 (OpenCode 2.x) migrates
/// sessions into `session_v2` / `session_message` and stops writing V1 tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenCodeSchema {
    V1,
    V2,
}

fn detect_schema(conn: &Connection) -> OpenCodeSchema {
    if sqlite_table_exists(conn, "session_v2") && sqlite_table_exists(conn, "session_message") {
        OpenCodeSchema::V2
    } else {
        OpenCodeSchema::V1
    }
}

fn sqlite_table_exists(conn: &Connection, table: &str) -> bool {
    sqlite_table_exists_with_status(conn, table, &mut ScanStatus::default())
}

fn sqlite_table_exists_with_status(
    conn: &Connection,
    table: &str,
    status: &mut ScanStatus,
) -> bool {
    status
        .record(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get(0),
        ))
        .unwrap_or(false)
}

/// Read the V1→V2 migration cutoff timestamp (`migration.v1-v2`) from the `kv` table.
///
/// If migration completed (`phase == "completed"`), returns the marker timestamp
/// so pre-migration sessions that were subsequently deleted in 2.x remain hidden.
/// If migration was interrupted (phase is not "completed") or absent, returns 0 so
/// unmigrated V1 sessions are not hidden.
fn get_v2_migration_cutoff_ts_with_status(conn: &Connection, status: &mut ScanStatus) -> i64 {
    if !sqlite_table_exists_with_status(conn, "kv", status) {
        return 0;
    }
    let row = status
        .record(
            conn.query_row(
                "SELECT value, max(coalesce(time_created, 0), coalesce(time_updated, 0)) \
         FROM kv WHERE key = 'migration.v1-v2'",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional(),
        )
        .flatten();
    match row {
        Some((value, ts)) => {
            let is_completed = serde_json::from_str::<Value>(&value)
                .ok()
                .and_then(|v| {
                    v.get("phase")
                        .and_then(Value::as_str)
                        .map(|p| p == "completed")
                })
                .unwrap_or(false);
            if is_completed {
                ts
            } else {
                0
            }
        }
        None => 0,
    }
}

/// Scan sessions from both the legacy JSON files and the newer SQLite database,
/// merging results with SQLite taking precedence on ID conflicts.
pub fn scan_sessions() -> Vec<SessionMeta> {
    scan_sessions_with_status(&mut ScanStatus::default())
}

pub(crate) fn scan_sessions_with_status(status: &mut ScanStatus) -> Vec<SessionMeta> {
    let json_sessions = scan_sessions_json(status);
    let sqlite_sessions = scan_sessions_sqlite_with_status(status);

    if sqlite_sessions.is_empty() {
        return json_sessions;
    }
    if json_sessions.is_empty() {
        return sqlite_sessions;
    }

    // Deduplicate: keep SQLite version when the same session_id exists in both
    let sqlite_ids: std::collections::HashSet<String> = sqlite_sessions
        .iter()
        .map(|s| s.session_id.clone())
        .collect();

    let mut merged = sqlite_sessions;
    for s in json_sessions {
        if !sqlite_ids.contains(&s.session_id) {
            merged.push(s);
        }
    }
    merged
}

fn scan_sessions_json(status: &mut ScanStatus) -> Vec<SessionMeta> {
    let storage = get_opencode_data_dir();
    let session_dir = storage.join("session");

    let mut json_files = Vec::new();
    collect_json_files_with_status(&session_dir, &mut json_files, status);

    let mut sessions = Vec::new();
    for path in json_files {
        if let Some(meta) = parse_session_with_status(&storage, &path, status) {
            sessions.push(meta);
        }
    }
    sessions
}

/// Parse a SQLite source reference in the format `sqlite:<db_path>:<session_id>`.
///
/// Uses `rfind(":ses_")` to split the path from the session ID because the
/// db path itself may contain colons (e.g. `C:\Users\...` on Windows).
/// This relies on the OpenCode convention that session IDs start with `ses_`.
pub(crate) fn parse_sqlite_source(source: &str) -> Option<(PathBuf, String)> {
    let rest = source.strip_prefix("sqlite:")?;
    let sep = rest.rfind(":ses_")?;
    let db_path = PathBuf::from(&rest[..sep]);
    let session_id = rest[sep + 1..].to_string();
    Some((db_path, session_id))
}

#[cfg(test)]
fn scan_sessions_sqlite() -> Vec<SessionMeta> {
    scan_sessions_sqlite_with_status(&mut ScanStatus::default())
}

fn scan_sessions_sqlite_with_status(status: &mut ScanStatus) -> Vec<SessionMeta> {
    let db_path = get_opencode_db_path();
    if status.metadata(&db_path).is_none() {
        return Vec::new();
    }

    let conn = match Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(c) => c,
        Err(error) => {
            status.record::<(), _>(Err(error));
            return Vec::new();
        }
    };

    let schema = if sqlite_table_exists_with_status(&conn, "session_v2", status)
        && sqlite_table_exists_with_status(&conn, "session_message", status)
    {
        OpenCodeSchema::V2
    } else {
        OpenCodeSchema::V1
    };
    let db_display = db_path.display().to_string();

    match schema {
        OpenCodeSchema::V1 => scan_sessions_sqlite_v1(&conn, &db_display, status),
        OpenCodeSchema::V2 => scan_sessions_sqlite_v2(&conn, &db_display, status),
    }
}

fn parse_sqlite_session_row(
    row: &rusqlite::Row<'_>,
    db_display: &str,
) -> rusqlite::Result<SessionMeta> {
    let session_id: String = row.get(0)?;
    let title: String = row.get(1)?;
    let directory: String = row.get(2)?;
    let created: i64 = row.get(3)?;
    let updated: i64 = row.get(4)?;

    let display_title = if title.trim().is_empty() {
        path_basename(&directory)
    } else {
        Some(title)
    };
    Ok(SessionMeta {
        provider_id: PROVIDER_ID.to_string(),
        session_id: session_id.clone(),
        title: display_title.clone(),
        summary: display_title,
        project_dir: if directory.is_empty() {
            None
        } else {
            Some(directory)
        },
        created_at: Some(created),
        last_active_at: Some(updated),
        source_path: Some(format!("sqlite:{db_display}:{session_id}")),
        resume_command: Some(format!("opencode -s {session_id}")),
    })
}

fn scan_sessions_sqlite_v1(
    conn: &Connection,
    db_display: &str,
    status: &mut ScanStatus,
) -> Vec<SessionMeta> {
    let sql = "SELECT id, COALESCE(title, ''), directory, time_created, time_updated \
               FROM session ORDER BY time_updated DESC";

    let mut stmt = match conn.prepare(sql) {
        Ok(s) => s,
        Err(error) => {
            status.record::<(), _>(Err(error));
            return Vec::new();
        }
    };

    let iter = match stmt.query_map([], |row| parse_sqlite_session_row(row, db_display)) {
        Ok(rows) => rows,
        Err(error) => {
            status.record::<(), _>(Err(error));
            return Vec::new();
        }
    };

    iter.filter_map(|row| status.record(row)).collect()
}

fn scan_sessions_sqlite_v2(
    conn: &Connection,
    db_display: &str,
    status: &mut ScanStatus,
) -> Vec<SessionMeta> {
    let sql = "SELECT s.id, \
                      COALESCE(s.title, ''), \
                      s.directory, \
                      s.time_created, \
                      MAX(s.time_updated, COALESCE(MAX(m.time_updated), s.time_updated)) AS last_active_at \
               FROM session_v2 s \
               LEFT JOIN session_message m ON m.session_id = s.id \
               GROUP BY s.id \
               ORDER BY last_active_at DESC";

    let mut stmt = match conn.prepare(sql) {
        Ok(s) => s,
        Err(error) => {
            status.record::<(), _>(Err(error));
            return Vec::new();
        }
    };

    let iter = match stmt.query_map([], |row| parse_sqlite_session_row(row, db_display)) {
        Ok(rows) => rows,
        Err(error) => {
            status.record::<(), _>(Err(error));
            return Vec::new();
        }
    };

    let mut sessions: Vec<SessionMeta> = iter.filter_map(|row| status.record(row)).collect();

    // Include V1 sessions for mixed V1/V2 databases (e.g. user tested 2.x beta then continued on 1.x,
    // or migration was interrupted).
    if sqlite_table_exists_with_status(conn, "session", status) {
        let cutoff_ts = get_v2_migration_cutoff_ts_with_status(conn, status);
        let v1_sql = "SELECT id, COALESCE(title, ''), directory, time_created, time_updated \
                      FROM session \
                      WHERE time_updated > ?1 \
                      ORDER BY time_updated DESC";
        if let Some(mut v1_stmt) = status.record(conn.prepare(v1_sql)) {
            if let Some(rows) = status.record(
                v1_stmt.query_map([cutoff_ts], |row| parse_sqlite_session_row(row, db_display)),
            ) {
                let mut session_index_by_id: HashMap<String, usize> = sessions
                    .iter()
                    .enumerate()
                    .map(|(i, s)| (s.session_id.clone(), i))
                    .collect();

                for v1_meta in rows.filter_map(|row| status.record(row)) {
                    if let Some(&idx) = session_index_by_id.get(&v1_meta.session_id) {
                        if v1_meta.last_active_at > sessions[idx].last_active_at {
                            let v2_title = sessions[idx].title.take();
                            let v2_summary = sessions[idx].summary.take();
                            let mut meta = v1_meta;
                            if (meta.title.is_none()
                                || meta.title
                                    == path_basename(meta.project_dir.as_deref().unwrap_or("")))
                                && v2_title.is_some()
                            {
                                meta.title = v2_title;
                                meta.summary = v2_summary;
                            }
                            sessions[idx] = meta;
                        }
                    } else {
                        session_index_by_id.insert(v1_meta.session_id.clone(), sessions.len());
                        sessions.push(v1_meta);
                    }
                }
                sessions.sort_by_key(|s| std::cmp::Reverse(s.last_active_at));
            }
        }
    }

    sessions
}

pub fn load_messages(path: &Path) -> Result<Vec<SessionMessage>, String> {
    // `path` is the message directory: storage/message/{sessionID}/
    if !path.is_dir() {
        return Err(format!("Message directory not found: {}", path.display()));
    }

    let storage = path
        .parent()
        .and_then(|p| p.parent())
        .ok_or_else(|| "Cannot determine storage root from message path".to_string())?;

    let mut msg_files = Vec::new();
    collect_json_files(path, &mut msg_files);

    // (created_ts, message_id, message)
    let mut entries: Vec<(i64, String, SessionMessage)> = Vec::new();

    for msg_path in &msg_files {
        let Some(value) = read_json(msg_path) else {
            continue;
        };
        let Some(msg_id) = value.get("id").and_then(Value::as_str) else {
            continue;
        };
        let role = value
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let created_ts = value
            .get("time")
            .and_then(|t| t.get("created"))
            .and_then(parse_timestamp_to_ms)
            .unwrap_or(0);

        // storage/part/{messageID}/ 下的 part 文件；part id 按时间递增，按文件名排序即生成顺序
        let mut part_files = Vec::new();
        collect_json_files(&storage.join("part").join(msg_id), &mut part_files);
        part_files.sort();
        let parts: Vec<(PartLocator, Value)> = part_files
            .iter()
            .filter_map(|part_path| {
                let part = read_json(part_path)?;
                let rel_path = part_path
                    .strip_prefix(storage)
                    .ok()?
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                Some((PartLocator::File { rel_path }, part))
            })
            .collect();

        let ts = (created_ts > 0).then_some(created_ts);
        let message = message_from_parts(role, Some(msg_id.to_string()), ts, &value, &parts);
        if message.is_empty() {
            continue;
        }
        entries.push((created_ts, msg_id.to_string(), message));
    }

    // Sort by created timestamp, then by (time-ordered) message id
    entries.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));

    let mut messages: Vec<SessionMessage> = entries.into_iter().map(|(_, _, m)| m).collect();
    assign_turn_ids(&mut messages);
    Ok(messages)
}

fn read_json(path: &Path) -> Option<Value> {
    let data = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&data).ok()
}

/// Load messages from the OpenCode SQLite database for a given source reference.
///
/// Supports both V1 (`message` + `part` tables) and V2 (`session_message` table).
pub fn load_messages_sqlite(source: &str) -> Result<Vec<SessionMessage>, String> {
    let (db_path, session_id) = parse_sqlite_source(source)
        .ok_or_else(|| format!("Invalid SQLite source reference: {source}"))?;

    let conn = Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("Failed to open OpenCode database: {e}"))?;

    let schema = detect_schema(&conn);

    match schema {
        OpenCodeSchema::V1 => load_messages_sqlite_v1(&conn, &session_id),
        OpenCodeSchema::V2 => {
            // In a mixed V1/V2 database, load messages from whichever table is newer
            // or actually contains the session.
            let in_session_v2 = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM session_v2 WHERE id = ?1)",
                    [&session_id],
                    |row| row.get(0),
                )
                .unwrap_or(false);

            if in_session_v2 {
                let prefer_v1 = if sqlite_table_exists(&conn, "message") {
                    let v1_msg_ts: Option<i64> = if sqlite_table_exists(&conn, "part") {
                        conn.query_row(
                            "SELECT MAX(ts) FROM ( \
                                 SELECT MAX(time_created) AS ts FROM message WHERE session_id = ?1 \
                                 UNION ALL \
                                 SELECT MAX(time_created) AS ts FROM part WHERE session_id = ?1 \
                             )",
                            [&session_id],
                            |row| row.get(0),
                        )
                        .ok()
                        .flatten()
                    } else {
                        conn.query_row(
                            "SELECT MAX(time_created) FROM message WHERE session_id = ?1",
                            [&session_id],
                            |row| row.get(0),
                        )
                        .ok()
                        .flatten()
                    };

                    let v2_msg_ts: Option<i64> = if sqlite_table_exists(&conn, "session_message") {
                        conn.query_row(
                            "SELECT MAX(ts) FROM ( \
                                 SELECT MAX(time_updated) AS ts FROM session_message WHERE session_id = ?1 \
                                 UNION ALL \
                                 SELECT MAX(time_created) AS ts FROM session_message WHERE session_id = ?1 \
                             )",
                            [&session_id],
                            |row| row.get(0),
                        )
                        .ok()
                        .flatten()
                    } else {
                        None
                    };

                    match (v1_msg_ts, v2_msg_ts) {
                        (Some(v1), Some(v2)) => v1 > v2,
                        (Some(_), None) => true,
                        _ => false,
                    }
                } else {
                    false
                };

                if prefer_v1 {
                    load_messages_sqlite_v1(&conn, &session_id)
                } else {
                    load_messages_sqlite_v2(&conn, &session_id)
                }
            } else if sqlite_table_exists(&conn, "message") {
                load_messages_sqlite_v1(&conn, &session_id)
            } else {
                load_messages_sqlite_v2(&conn, &session_id)
            }
        }
    }
}

fn load_messages_sqlite_v1(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<SessionMessage>, String> {
    let mut msg_stmt = conn
        .prepare(
            "SELECT id, time_created, data FROM message WHERE session_id = ?1 \
             ORDER BY time_created ASC, id ASC",
        )
        .map_err(|e| format!("Failed to prepare message query: {e}"))?;

    let msg_rows = msg_stmt
        .query_map([session_id], |row| {
            let id: String = row.get(0)?;
            let ts: i64 = row.get(1)?;
            let data: String = row.get(2)?;
            Ok((id, ts, data))
        })
        .map_err(|e| format!("Failed to query messages: {e}"))?;

    let mut part_stmt = conn
        .prepare(
            "SELECT id, message_id, data FROM part WHERE session_id = ?1 \
             ORDER BY time_created ASC, id ASC",
        )
        .map_err(|e| format!("Failed to prepare part query: {e}"))?;

    let part_rows = part_stmt
        .query_map([session_id], |row| {
            let part_id: String = row.get(0)?;
            let message_id: String = row.get(1)?;
            let data: String = row.get(2)?;
            Ok((part_id, message_id, data))
        })
        .map_err(|e| format!("Failed to query parts: {e}"))?;

    let mut parts_map: HashMap<String, Vec<(PartLocator, Value)>> = HashMap::new();
    for (part_id, message_id, data) in part_rows.flatten() {
        let Ok(part) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        let locator = PartLocator::Sqlite {
            table: "part",
            id: part_id,
            base: String::new(),
        };
        parts_map
            .entry(message_id)
            .or_default()
            .push((locator, part));
    }

    let mut messages = Vec::new();
    for (msg_id, ts, data) in msg_rows.flatten() {
        let Ok(msg_value) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        let role = msg_value
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let parts = parts_map.remove(&msg_id).unwrap_or_default();
        let message = message_from_parts(role, Some(msg_id), Some(ts), &msg_value, &parts);
        if !message.is_empty() {
            messages.push(message);
        }
    }

    assign_turn_ids(&mut messages);
    Ok(messages)
}

fn load_messages_sqlite_v2(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<SessionMessage>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, type, time_created, data \
             FROM session_message \
             WHERE session_id = ?1 \
             ORDER BY seq ASC, rowid ASC",
        )
        .map_err(|e| format!("Failed to prepare V2 message query: {e}"))?;

    let rows = stmt
        .query_map([session_id], |row| {
            let id: String = row.get(0)?;
            let msg_type: String = row.get(1)?;
            let ts: i64 = row.get(2)?;
            let data: String = row.get(3)?;
            Ok((id, msg_type, ts, data))
        })
        .map_err(|e| format!("Failed to query V2 messages: {e}"))?;

    let mut split_parts = load_session_parts(conn, session_id);
    let mut messages = Vec::new();
    for (row_id, msg_type, ts, data) in rows.flatten() {
        let Ok(msg_value) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        if !matches!(msg_type.as_str(), "user" | "assistant" | "system") {
            continue;
        }

        // user 优先取 `text`；其余取 `content[]`（结构同 v1 parts），最后退回 `text`
        let text_part = |text: &str| {
            (
                PartLocator::Sqlite {
                    table: "session_message",
                    id: row_id.clone(),
                    base: String::new(),
                },
                serde_json::json!({ "type": "text", "text": text }),
            )
        };
        let mut parts: Vec<(PartLocator, Value)> = match (
            msg_type.as_str(),
            msg_value.get("text").and_then(Value::as_str),
            msg_value.get("content"),
        ) {
            ("user" | "system", Some(text), _) => vec![text_part(text)],
            (_, _, Some(Value::Array(items))) if msg_type != "system" => items
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    (
                        PartLocator::Sqlite {
                            table: "session_message",
                            id: row_id.clone(),
                            base: format!("/content/{i}"),
                        },
                        item.clone(),
                    )
                })
                .collect(),
            (_, _, Some(Value::String(text))) if msg_type == "user" => vec![text_part(text)],
            (_, Some(text), _) => vec![text_part(text)],
            _ => Vec::new(),
        };
        // 2.4+ 的 assistant 行只剩空 `content: []`，parts 在 `session_part`；与 OpenCode
        // 读取时一致：先放拆出的 parts，再接旧版本写回的内联 content
        if msg_type == "assistant" {
            if let Some(mut split) = split_parts.remove(&row_id) {
                if matches!(msg_value.get("content"), Some(Value::Array(_))) {
                    split.append(&mut parts);
                }
                parts = split;
            }
        }

        let message = message_from_parts(
            &msg_type,
            Some(row_id.clone()),
            Some(ts),
            &msg_value,
            &parts,
        );
        if !message.is_empty() {
            messages.push(message);
        }
    }

    assign_turn_ids(&mut messages);
    Ok(messages)
}

/// OpenCode 2.4+（迁移 `20261029002625_session_part`）把 assistant 的每个 part 拆成
/// `session_part` 一行，主键 `(message_id, ordinal)`。旧库没有这张表时返回空表。
/// 读取失败时同样退回空表：仍能显示内联 content，不让整段会话加载失败。
fn load_session_parts(
    conn: &Connection,
    session_id: &str,
) -> HashMap<String, Vec<(PartLocator, Value)>> {
    let mut map: HashMap<String, Vec<(PartLocator, Value)>> = HashMap::new();
    if !sqlite_table_exists(conn, "session_part") {
        return map;
    }
    let Ok(mut stmt) = conn.prepare(
        "SELECT message_id, ordinal, type, data FROM session_part \
         WHERE session_id = ?1 ORDER BY message_id ASC, ordinal ASC",
    ) else {
        return map;
    };
    let Ok(rows) = stmt.query_map([session_id], |row| {
        let message_id: String = row.get(0)?;
        let ordinal: i64 = row.get(1)?;
        let part_type: String = row.get(2)?;
        let data: String = row.get(3)?;
        Ok((message_id, ordinal, part_type, data))
    }) else {
        return map;
    };
    for (message_id, ordinal, part_type, data) in rows.flatten() {
        let Ok(mut part) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        // OpenCode 解码时以 `type` 列为准
        if let Value::Object(obj) = &mut part {
            obj.insert("type".to_string(), Value::String(part_type));
        }
        let locator = PartLocator::Sqlite {
            table: "session_part",
            id: format!("{message_id}:{ordinal}"),
            base: String::new(),
        };
        map.entry(message_id).or_default().push((locator, part));
    }
    map
}

pub fn delete_session(storage: &Path, path: &Path, session_id: &str) -> Result<bool, String> {
    if path.file_name().and_then(|name| name.to_str()) != Some(session_id) {
        return Err(format!(
            "OpenCode session path does not match session ID: expected {session_id}, found {}",
            path.display()
        ));
    }

    let mut message_files = Vec::new();
    collect_json_files(path, &mut message_files);

    let mut message_ids = Vec::new();
    for message_path in &message_files {
        let data = match std::fs::read_to_string(message_path) {
            Ok(data) => data,
            Err(_) => continue,
        };
        let value: Value = match serde_json::from_str(&data) {
            Ok(value) => value,
            Err(_) => continue,
        };
        if let Some(message_id) = value.get("id").and_then(Value::as_str) {
            message_ids.push(message_id.to_string());
        }
    }

    for message_id in &message_ids {
        let part_dir = storage.join("part").join(message_id);
        remove_dir_all_if_exists(&part_dir).map_err(|e| {
            format!(
                "Failed to delete OpenCode part directory {}: {e}",
                part_dir.display()
            )
        })?;
    }

    let session_diff_path = storage
        .join("session_diff")
        .join(format!("{session_id}.json"));
    remove_file_if_exists(&session_diff_path).map_err(|e| {
        format!(
            "Failed to delete OpenCode session diff {}: {e}",
            session_diff_path.display()
        )
    })?;

    remove_dir_all_if_exists(path).map_err(|e| {
        format!(
            "Failed to delete OpenCode message directory {}: {e}",
            path.display()
        )
    })?;

    if let Some(session_file) = find_session_file(storage, session_id) {
        remove_file_if_exists(&session_file).map_err(|e| {
            format!(
                "Failed to delete OpenCode session file {}: {e}",
                session_file.display()
            )
        })?;
    }

    Ok(true)
}

/// Delete a session from the OpenCode SQLite database.
pub fn delete_session_sqlite(session_id: &str, source: &str) -> Result<bool, String> {
    let (db_path, ref_session_id) = parse_sqlite_source(source)
        .ok_or_else(|| format!("Invalid SQLite source reference: {source}"))?;
    let db_path = db_path
        .canonicalize()
        .map_err(|e| format!("Failed to canonicalize SQLite database path: {e}"))?;
    let expected_db_path = get_opencode_db_path()
        .canonicalize()
        .map_err(|e| format!("Failed to canonicalize expected OpenCode database path: {e}"))?;

    if ref_session_id != session_id {
        return Err(format!(
            "OpenCode SQLite session ID mismatch: expected {session_id}, found {ref_session_id}"
        ));
    }
    if db_path != expected_db_path {
        return Err("SQLite path does not match expected OpenCode database".to_string());
    }

    let conn =
        Connection::open(&db_path).map_err(|e| format!("Failed to open OpenCode database: {e}"))?;

    let schema = detect_schema(&conn);

    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("Failed to begin transaction: {e}"))?;

    let deleted = match schema {
        OpenCodeSchema::V2 => {
            tx.execute(
                "DELETE FROM session_message WHERE session_id = ?1",
                [session_id],
            )
            .map_err(|e| format!("Failed to delete OpenCode V2 messages: {e}"))?;

            // Best-effort cleanup of auxiliary V2 tables whose schema may evolve
            for child in [
                "session_part",
                "session_pending",
                "session_inbox",
                "instruction_entry",
                "instruction_state",
            ] {
                if sqlite_table_exists(&tx, child) {
                    let _ = tx.execute(
                        &format!("DELETE FROM {child} WHERE session_id = ?1"),
                        [session_id],
                    );
                }
            }
            if sqlite_table_exists(&tx, "event_sequence") {
                let _ = tx.execute(
                    "DELETE FROM event_sequence WHERE aggregate_id = ?1",
                    [session_id],
                );
            }
            let mut deleted_count = tx
                .execute("DELETE FROM session_v2 WHERE id = ?1", [session_id])
                .map_err(|e| format!("Failed to delete OpenCode V2 session: {e}"))?;

            // Also clean up legacy V1 tables if present (for mixed databases or migrated sessions)
            if sqlite_table_exists(&tx, "session") {
                if sqlite_table_exists(&tx, "part") {
                    tx.execute("DELETE FROM part WHERE session_id = ?1", [session_id])
                        .map_err(|e| format!("Failed to delete OpenCode parts: {e}"))?;
                }
                if sqlite_table_exists(&tx, "message") {
                    tx.execute("DELETE FROM message WHERE session_id = ?1", [session_id])
                        .map_err(|e| format!("Failed to delete OpenCode messages: {e}"))?;
                }
                let v1_deleted = tx
                    .execute("DELETE FROM session WHERE id = ?1", [session_id])
                    .map_err(|e| format!("Failed to delete OpenCode legacy session: {e}"))?;
                deleted_count += v1_deleted;
            }

            deleted_count
        }
        OpenCodeSchema::V1 => {
            if sqlite_table_exists(&tx, "part") {
                tx.execute("DELETE FROM part WHERE session_id = ?1", [session_id])
                    .map_err(|e| format!("Failed to delete OpenCode parts: {e}"))?;
            }
            if sqlite_table_exists(&tx, "message") {
                tx.execute("DELETE FROM message WHERE session_id = ?1", [session_id])
                    .map_err(|e| format!("Failed to delete OpenCode messages: {e}"))?;
            }
            tx.execute("DELETE FROM session WHERE id = ?1", [session_id])
                .map_err(|e| format!("Failed to delete OpenCode session: {e}"))?
        }
    };

    tx.commit()
        .map_err(|e| format!("Failed to commit session deletion: {e}"))?;

    Ok(deleted > 0)
}

fn parse_session_with_status(
    storage: &Path,
    path: &Path,
    status: &mut ScanStatus,
) -> Option<SessionMeta> {
    let data = status.record(std::fs::read_to_string(path))?;
    let value: Value = serde_json::from_str(&data).ok()?;

    let session_id = value.get("id").and_then(Value::as_str)?.to_string();
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let directory = value
        .get("directory")
        .and_then(Value::as_str)
        .map(|s| s.to_string());

    let created_at = value
        .get("time")
        .and_then(|t| t.get("created"))
        .and_then(parse_timestamp_to_ms);
    let updated_at = value
        .get("time")
        .and_then(|t| t.get("updated"))
        .and_then(parse_timestamp_to_ms);

    // Derive title from directory basename if no explicit title
    let has_title = title.is_some();
    let display_title = title.or_else(|| {
        directory
            .as_deref()
            .and_then(path_basename)
            .map(|s| s.to_string())
    });

    // Build source_path = message directory for this session
    let msg_dir = storage.join("message").join(&session_id);
    let source_path = msg_dir.to_string_lossy().to_string();

    // Skip expensive I/O if title already available from session JSON
    let summary = if has_title {
        display_title.clone()
    } else {
        get_first_user_summary(storage, &session_id)
    };

    Some(SessionMeta {
        provider_id: PROVIDER_ID.to_string(),
        session_id: session_id.clone(),
        title: display_title,
        summary,
        project_dir: directory,
        created_at,
        last_active_at: updated_at.or(created_at),
        source_path: Some(source_path),
        resume_command: Some(format!("opencode -s {session_id}")),
    })
}

/// Read the first user message's first text part to use as summary.
fn get_first_user_summary(storage: &Path, session_id: &str) -> Option<String> {
    let msg_dir = storage.join("message").join(session_id);
    if !msg_dir.is_dir() {
        return None;
    }

    let mut msg_files = Vec::new();
    collect_json_files(&msg_dir, &mut msg_files);

    // Collect user messages with timestamps for ordering
    let mut user_msgs: Vec<(i64, String)> = Vec::new();
    for msg_path in &msg_files {
        let data = match std::fs::read_to_string(msg_path) {
            Ok(d) => d,
            Err(_) => continue,
        };
        let value: Value = match serde_json::from_str(&data) {
            Ok(v) => v,
            Err(_) => continue,
        };

        if value.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }

        let msg_id = match value.get("id").and_then(Value::as_str) {
            Some(id) => id.to_string(),
            None => continue,
        };

        let ts = value
            .get("time")
            .and_then(|t| t.get("created"))
            .and_then(parse_timestamp_to_ms)
            .unwrap_or(0);

        user_msgs.push((ts, msg_id));
    }

    user_msgs.sort_by_key(|(ts, _)| *ts);

    // Take first user message and get its parts
    let (_, first_id) = user_msgs.first()?;
    let part_dir = storage.join("part").join(first_id);
    let text = collect_parts_text(&part_dir);
    if text.trim().is_empty() {
        return None;
    }
    Some(truncate_summary(&text, 160))
}

/// Collect text content from all parts in a part directory.
fn extract_part_text(part_value: &Value) -> Option<String> {
    match part_value.get("type").and_then(Value::as_str) {
        Some("text") => part_value
            .get("text")
            .and_then(Value::as_str)
            .filter(|t| !t.trim().is_empty())
            .map(|t| t.to_string()),
        Some("tool") => {
            let tool = part_value
                .get("name")
                .or_else(|| part_value.get("tool"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            Some(format!("[Tool: {tool}]"))
        }
        _ => None,
    }
}

fn collect_parts_text(part_dir: &Path) -> String {
    if !part_dir.is_dir() {
        return String::new();
    }

    let mut parts = Vec::new();
    collect_json_files(part_dir, &mut parts);

    let mut texts = Vec::new();
    for part_path in &parts {
        let data = match std::fs::read_to_string(part_path) {
            Ok(d) => d,
            Err(_) => continue,
        };
        let value: Value = match serde_json::from_str(&data) {
            Ok(v) => v,
            Err(_) => continue,
        };

        if let Some(text) = extract_part_text(&value) {
            texts.push(text);
        }
    }

    texts.join("\n")
}

fn collect_json_files(root: &Path, files: &mut Vec<PathBuf>) {
    collect_json_files_with_status(root, files, &mut ScanStatus::default());
}

fn collect_json_files_with_status(root: &Path, files: &mut Vec<PathBuf>, status: &mut ScanStatus) {
    for entry in status.entries(root) {
        let path = entry.path();
        if status.is_dir(&path) {
            collect_json_files_with_status(&path, files, status);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
            files.push(path);
        }
    }
}

fn find_session_file(storage: &Path, session_id: &str) -> Option<PathBuf> {
    let session_root = storage.join("session");
    let mut files = Vec::new();
    collect_json_files(&session_root, &mut files);
    let expected = format!("{session_id}.json");

    files
        .into_iter()
        .find(|path| path.file_name().and_then(|name| name.to_str()) == Some(expected.as_str()))
}

fn remove_file_if_exists(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn remove_dir_all_if_exists(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}


