//! ZCode 的会话历史：`~/.zcode/cli/db/db.sqlite`（与用量同步共用一个库）。
//!
//! `session`/`message`/`part` 三表与 OpenCode 的 wire 格式同构（text/reasoning/
//! tool/step-*），解析直接复用 [`super::opencode_blocks`] 的 part → block 映射，
//! 只在读库和会话元数据上不同。库是 WAL 模式，只读连接照常读到未 checkpoint 的行；
//! 缓存指纹已把 `-wal` 的 mtime 并入。
//!
//! 源路径用 `zcode:<sessionId>`（同 MCode 的 `mcode:<id>` 方案）。

use super::blocks::assign_turn_ids;
use crate::session_manager::{SessionMessage, SessionMeta};
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) fn database_path() -> PathBuf {
    crate::session_manager::support::zcode_usage_db_path()
}

fn open_readonly(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_millis(5_000))?;
    Ok(conn)
}

pub fn scan_sessions() -> Vec<SessionMeta> {
    let database = database_path();
    if !database.exists() {
        return vec![];
    }
    match open_readonly(&database).and_then(|conn| scan(&conn)) {
        Ok(sessions) => sessions,
        Err(error) => {
            log::warn!("Cannot read ZCode sessions: {error}");
            vec![]
        }
    }
}

fn scan(conn: &Connection) -> rusqlite::Result<Vec<SessionMeta>> {
    // 与 ZCode 主列表一致：只列 interactive、fork、workflow_parent。subagent / workflow 子会话
    // 和已删除的（time_deleted 软删）不进列表；fork 的 parent_id 非空，仍要保留。
    // ZCode 桌面没有 CLI，无法给出恢复命令。
    let mut query = conn.prepare(
        "SELECT id, title, directory, time_created, time_updated
         FROM session
         WHERE time_deleted IS NULL
           AND ((parent_id IS NULL AND task_type = 'interactive')
                OR task_type IN ('fork', 'workflow_parent'))
         ORDER BY time_updated DESC",
    )?;
    let rows = query.query_map([], |row| {
        let id: String = row.get(0)?;
        Ok(SessionMeta {
            provider_id: "zcode".into(),
            source_path: Some(format!("zcode:{id}")),
            resume_command: None,
            session_id: id,
            title: row.get(1)?,
            summary: None,
            project_dir: row.get(2)?,
            created_at: row.get(3)?,
            last_active_at: row.get(4)?,
        })
    })?;
    rows.collect()
}

pub fn load_messages(source: &str) -> Result<Vec<SessionMessage>, String> {
    let id = source
        .strip_prefix("zcode:")
        .filter(|id| !id.is_empty())
        .ok_or("Invalid ZCode session source")?;
    let conn = open_readonly(&database_path()).map_err(|e| e.to_string())?;
    read_messages(&conn, id).map_err(|e| e.to_string())
}

fn read_messages(conn: &Connection, id: &str) -> rusqlite::Result<Vec<SessionMessage>> {
    let mut query = conn.prepare(
        "SELECT id, sequence, data FROM message
         WHERE session_id = ?1 AND json_valid(data)
           AND json_extract(data, '$.role') IN ('user', 'assistant')
         ORDER BY sequence",
    )?;
    let rows = query.query_map([id], |row| {
        let message_id: String = row.get(0)?;
        let data: String = row.get(2)?;
        let info: serde_json::Value = serde_json::from_str(&data).unwrap_or_default();
        let role = info
            .get("role")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("user")
            .to_string();
        let ts = info
            .pointer("/time/created")
            .and_then(serde_json::Value::as_i64);
        let parts = load_parts(conn, &message_id, id)?;
        Ok(super::opencode_blocks::message_from_parts(
            &role,
            Some(message_id),
            ts,
            &info,
            &parts,
        ))
    })?;
    let mut messages = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    assign_turn_ids(&mut messages);
    Ok(messages)
}

fn load_parts(
    conn: &Connection,
    message_id: &str,
    session_id: &str,
) -> rusqlite::Result<Vec<(super::opencode_blocks::PartLocator, serde_json::Value)>> {
    let mut query = conn.prepare(
        "SELECT id, data FROM part WHERE message_id = ?1 AND session_id = ?2 ORDER BY sequence",
    )?;
    let rows = query.query_map([message_id, session_id], |row| {
        let part_id: String = row.get(0)?;
        let data: String = row.get(1)?;
        let value: serde_json::Value = serde_json::from_str(&data).unwrap_or_default();
        Ok((
            super::opencode_blocks::PartLocator::Sqlite {
                table: "part",
                id: part_id,
                base: String::new(),
            },
            value,
        ))
    })?;
    rows.collect()
}


