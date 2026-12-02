//! 会话正文搜索索引（issue #7420）。
//!
//! 会话页的元数据搜索（标题、目录、首末消息）在前端完成；消息正文太大，
//! 放不进前端内存，这里在 Rust 侧维护一份 SQLite FTS5 索引：
//!
//! - 独立文件 `~/.cc-switch/session-index.db`，不进主库，不参与备份与云同步。它只是
//!   缓存，删掉后下次打开会话页会重建；关掉「搜索消息正文」时整个文件一起删除
//! - 每条消息一行，只收用户与 Agent 的正文（Text 块）；思考、工具参数与输出、
//!   注入内容（AGENTS.md、system-reminder…）不收
//! - trigram 支持长词子串匹配；无正文、无位置信息的短词索引收录一字/两字，避免正文扫描
//! - 增量：文件使用 `(mtime, len)`，SQLite 使用会话原始行 revision；没变的会话不再解析
//!
//! FTS 行的 rowid 由「源 id × 2^24 + 消息序号」组成，重建一个会话时按 rowid 区间删除，
//! 不必扫全表。

use crate::session_manager::sync_utils::MutexExt;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::UNIX_EPOCH;

use rusqlite::{params, params_from_iter, Connection, OpenFlags, OptionalExtension};
use serde::Serialize;

use super::cache::{self, Fingerprint};
use super::content;
use super::model::{SessionBlock, SessionMessage};

const INDEX_FILE: &str = "session-index.db";
/// 索引格式版本；表结构或收录规则变了就加一，旧索引整体重建
const INDEX_VERSION: i64 = 4;
/// rowid 里留给消息序号的位数（单个会话最多 1600 万条消息，超出部分不收）
const ROW_SHIFT: u32 = 24;
const MAX_MESSAGES_PER_SOURCE: usize = 1 << ROW_SHIFT;
/// 单条消息收录的最大字符数
const MAX_ROW_CHARS: usize = 20_000;
/// 一次查询最多取的命中行数（按会话聚合前）
const MAX_HIT_ROWS: i64 = 20_000;
/// 一次查询最多返回的会话数
pub const DEFAULT_LIMIT: usize = 200;
/// 每个会话最多给几条摘录
const MAX_SNIPPETS_PER_SESSION: usize = 3;
/// trigram 能用上索引的最短查询（字符数）
const MIN_MATCH_CHARS: usize = 3;
/// 摘录里命中词前后保留的字符数
const SNIPPET_BEFORE: usize = 30;
const SNIPPET_AFTER: usize = 90;
/// 同步时每处理多少个会话上报一次进度
const PROGRESS_EVERY: usize = 25;
/// 首次建库收录了这么多会话后整理索引（合并 FTS 段、VACUUM）；
/// 实测 1600 多个会话首次建库后，整理能把文件从约 170MB 缩到约 100MB
const COMPACT_AFTER_CHANGES: usize = 50;

/// 一条命中消息的摘录
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentSnippet {
    /// 摘录所在消息在会话里的序号（与 `load_messages` 的下标一致）
    pub message_index: usize,
    /// 命中词附近的一段正文（纯文本，空白已压缩）
    pub text: String,
    /// 摘录内的高亮范围，UTF-16 半开区间；来自完整正文，不能对裁剪后的文本重新匹配。
    pub highlights: Vec<ContentHighlight>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContentHighlight {
    pub start: usize,
    pub end: usize,
}

/// 一个会话的命中：最相关的几条消息的摘录（第一条最相关）与命中消息数
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentHit {
    pub provider_id: String,
    pub source_path: String,
    pub snippets: Vec<ContentSnippet>,
    /// 命中的消息条数
    pub match_count: usize,
}

/// 索引进度；`running` 为 false 时 `processed == total` 表示索引已是最新
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexStatus {
    pub running: bool,
    pub processed: usize,
    pub total: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentSearchResult {
    pub hits: Vec<ContentHit>,
    pub status: IndexStatus,
}

/// 存进索引的指纹：mtime（纳秒，取不到为 None）+ 长度
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredFingerprint {
    pub modified_ns: Option<i64>,
    pub len: i64,
}

impl From<Fingerprint> for StoredFingerprint {
    fn from(fp: Fingerprint) -> Self {
        Self {
            modified_ns: fp
                .modified
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos().min(i64::MAX as u128) as i64),
            len: fp.len.min(i64::MAX as u64) as i64,
        }
    }
}

/// 一条消息的收录文本：用户与 Agent 的 Text 块，跳过注入内容
pub fn message_rows(messages: &[SessionMessage]) -> Vec<(usize, String)> {
    messages
        .iter()
        .enumerate()
        .take(MAX_MESSAGES_PER_SOURCE)
        .filter(|(_, message)| {
            !message.injected && matches!(message.role.as_str(), "user" | "assistant")
        })
        .filter_map(|(index, message)| {
            let text = if message.blocks.is_empty() {
                message.content.clone()
            } else {
                message
                    .blocks
                    .iter()
                    .filter_map(|block| match block {
                        SessionBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            Some((index, truncate_chars(text, MAX_ROW_CHARS)))
        })
        .collect()
}

fn truncate_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => text[..cut].to_string(),
        None => text.to_string(),
    }
}

/// 取命中词附近的一段原文，并保留完整正文匹配产生的 UTF-16 高亮范围。
/// 裁剪上下文或压缩空白后重新查找会改变结果（例如词尾 Σ 的大小写规则）。
fn make_highlighted_snippet(text: &str, query: &str) -> (String, Vec<ContentHighlight>) {
    let hay: Vec<char> = text.chars().collect();
    let normalized = text.to_lowercase();
    let needle = query.to_lowercase();
    // 小写展开（如 İ → i + combining dot）会改变下标。按展开字符数映射回原文；
    // 默认 Unicode 小写唯一的上下文规则 Final_Sigma 不改变字符数。
    let original_positions: Vec<usize> = hay
        .iter()
        .enumerate()
        .flat_map(|(index, c)| std::iter::repeat_n(index, c.to_lowercase().count()))
        .collect();
    let mut matched = vec![false; hay.len()];
    let mut first = None;
    if !needle.is_empty() {
        let needle_chars = needle.chars().count();
        let mut previous_byte = 0;
        let mut normalized_at = 0;
        for (byte, _) in normalized.match_indices(&needle) {
            normalized_at += normalized[previous_byte..byte].chars().count();
            previous_byte = byte;
            let start = original_positions[normalized_at];
            let end = original_positions[normalized_at + needle_chars - 1] + 1;
            first.get_or_insert((start, end));
            matched[start..end].fill(true);
        }
    }
    let (start, end) = match first {
        Some((start, end)) => (
            start.saturating_sub(SNIPPET_BEFORE),
            (end + SNIPPET_AFTER).min(hay.len()),
        ),
        None => (0, (SNIPPET_BEFORE + SNIPPET_AFTER).min(hay.len())),
    };

    let mut snippet = String::new();
    let mut highlights: Vec<ContentHighlight> = Vec::new();
    let mut utf16_at = 0;
    let mut append = |c: char, highlighted: bool| {
        let end = utf16_at + c.len_utf16();
        snippet.push(c);
        if highlighted {
            if let Some(previous) = highlights.last_mut().filter(|range| range.end == utf16_at) {
                previous.end = end;
            } else {
                highlights.push(ContentHighlight {
                    start: utf16_at,
                    end,
                });
            }
        }
        utf16_at = end;
    };
    if start > 0 {
        append('…', false);
    }
    // 连续空白压成一个空格；开头的空白直接丢掉。范围跟随实际输出，
    // 一个压缩空格只要包含命中的原始空白，就保留高亮。
    let mut pending_space = false;
    let mut pending_highlight = false;
    let mut started = false;
    for index in start..end {
        let c = hay[index];
        if c.is_whitespace() {
            pending_space = started;
            pending_highlight |= matched[index];
            continue;
        }
        if pending_space {
            append(' ', pending_highlight);
        }
        pending_space = false;
        pending_highlight = false;
        append(c, matched[index]);
        started = true;
    }
    if end < hay.len() {
        append('…', false);
    }
    (snippet, highlights)
}

#[cfg(test)]
fn make_snippet(text: &str, query: &str) -> String {
    make_highlighted_snippet(text, query).0
}

/// FTS5 短语查询：整段查询按子串匹配
fn match_expression(query: &str) -> String {
    format!("\"{}\"", query.replace('"', "\"\""))
}

// Encode code points into ASCII terms so whitespace, punctuation and emoji
// retain literal substring semantics. Deduplicate postings within each message.
fn short_grams(normalized: &str) -> String {
    let mut terms = HashSet::new();
    let mut previous = None;
    for c in normalized.chars() {
        terms.insert((c, None));
        if let Some(p) = previous {
            terms.insert((p, Some(c)));
        }
        previous = Some(c);
    }
    let mut encoded = String::new();
    for (a, b) in terms {
        match b {
            Some(b) => {
                write!(encoded, "b{:x}z{:x} ", a as u32, b as u32).unwrap();
            }
            None => {
                write!(encoded, "u{:x} ", a as u32).unwrap();
            }
        }
    }
    encoded
}

fn short_query(query: &str) -> String {
    let mut chars = query.chars();
    let a = chars.next().expect("nonempty query") as u32;
    match chars.next() {
        Some(b) => format!("b{a:x}z{:x}", b as u32),
        None => format!("u{a:x}"),
    }
}

pub struct SessionIndex {
    conn: Connection,
    generation: Arc<()>,
}

impl SessionIndex {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Self::init(conn)
    }

    fn open_reader(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_millis(100))?;
        Ok(Self {
            conn,
            generation: Arc::new(()),
        })
    }

    #[cfg(test)]
    pub fn open_in_memory() -> rusqlite::Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> rusqlite::Result<Self> {
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version != INDEX_VERSION {
            conn.execute_batch(
                "DROP TABLE IF EXISTS message_short;
                 DROP TABLE IF EXISTS message_text;
                 DROP TABLE IF EXISTS indexed_sources;",
            )?;
        }
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS indexed_sources (
                 id INTEGER PRIMARY KEY,
                 provider_id TEXT NOT NULL,
                 source_path TEXT NOT NULL,
                 modified_ns INTEGER,
                 len INTEGER NOT NULL,
                 UNIQUE (provider_id, source_path)
             );
             CREATE VIRTUAL TABLE IF NOT EXISTS message_text
                 USING fts5(text UNINDEXED, normalized, tokenize = 'trigram case_sensitive 1');
             CREATE VIRTUAL TABLE IF NOT EXISTS message_short USING fts5(
                 grams, content='', contentless_delete=1, detail=none, tokenize='ascii');",
        )?;
        conn.pragma_update(None, "user_version", INDEX_VERSION)?;
        Ok(Self {
            conn,
            generation: Arc::new(()),
        })
    }

    pub fn stored_fingerprint(
        &self,
        provider_id: &str,
        source_path: &str,
    ) -> rusqlite::Result<Option<StoredFingerprint>> {
        self.conn
            .query_row(
                "SELECT modified_ns, len FROM indexed_sources
                 WHERE provider_id = ?1 AND source_path = ?2",
                params![provider_id, source_path],
                |row| {
                    Ok(StoredFingerprint {
                        modified_ns: row.get(0)?,
                        len: row.get(1)?,
                    })
                },
            )
            .optional()
    }

    /// 用新解析的正文替换一个会话的全部索引行
    pub fn replace_source(
        &mut self,
        provider_id: &str,
        source_path: &str,
        fingerprint: StoredFingerprint,
        rows: &[(usize, String)],
    ) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM indexed_sources WHERE provider_id = ?1 AND source_path = ?2",
                params![provider_id, source_path],
                |row| row.get(0),
            )
            .optional()?;
        let id = match existing {
            Some(id) => {
                delete_rows(&tx, id)?;
                tx.execute(
                    "UPDATE indexed_sources SET modified_ns = ?1, len = ?2 WHERE id = ?3",
                    params![fingerprint.modified_ns, fingerprint.len, id],
                )?;
                id
            }
            None => {
                tx.execute(
                    "INSERT INTO indexed_sources (provider_id, source_path, modified_ns, len)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![
                        provider_id,
                        source_path,
                        fingerprint.modified_ns,
                        fingerprint.len
                    ],
                )?;
                tx.last_insert_rowid()
            }
        };
        {
            let mut insert = tx.prepare(
                "INSERT INTO message_text (rowid, text, normalized) VALUES (?1, ?2, ?3)",
            )?;
            let mut short_insert =
                tx.prepare("INSERT INTO message_short (rowid, grams) VALUES (?1, ?2)")?;
            for (index, text) in rows {
                let rowid = (id << ROW_SHIFT) + *index as i64;
                let normalized = text.to_lowercase();
                insert.execute(params![rowid, text, normalized])?;
                short_insert.execute(params![rowid, short_grams(&normalized)])?;
            }
        }
        tx.commit()
    }

    /// 合并 FTS 段并 VACUUM（会持锁数秒，只在大批量重建后调用）
    pub fn compact(&self) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO message_text (message_text) VALUES ('optimize')",
            [],
        )?;
        self.conn.execute(
            "INSERT INTO message_short (message_short) VALUES ('optimize')",
            [],
        )?;
        self.conn.execute_batch("VACUUM;")?;
        self.checkpoint()
    }

    /// 把 WAL 写回主库并截断，免得 `-wal` 文件留在磁盘上占空间
    pub fn checkpoint(&self) -> rusqlite::Result<()> {
        self.conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
    }

    pub fn remove_source(&mut self, provider_id: &str, source_path: &str) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM indexed_sources WHERE provider_id = ?1 AND source_path = ?2",
                params![provider_id, source_path],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            delete_rows(&tx, id)?;
            tx.execute("DELETE FROM indexed_sources WHERE id = ?1", params![id])?;
        }
        tx.commit()
    }

    /// 删掉已经不在会话列表里的源（会话在外部被删、移走）；扫描不完整的提供商保留旧正文和指纹。
    pub fn retain_sources(
        &mut self,
        keep: &HashSet<(String, String)>,
        complete_providers: &HashSet<String>,
    ) -> rusqlite::Result<()> {
        let stale: Vec<(String, String)> = {
            let mut stmt = self
                .conn
                .prepare("SELECT provider_id, source_path FROM indexed_sources")?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.filter_map(Result::ok)
                .filter(|key| complete_providers.contains(&key.0) && !keep.contains(key))
                .collect()
        };
        for (provider_id, source_path) in stale {
            self.remove_source(&provider_id, &source_path)?;
        }
        Ok(())
    }

    /// 按会话聚合的正文命中。`providers` 为 None 时不按应用过滤。
    #[cfg(test)]
    pub fn search(
        &self,
        query: &str,
        providers: Option<&HashSet<String>>,
        limit: usize,
    ) -> rusqlite::Result<Vec<ContentHit>> {
        self.search_cancellable(query, providers, limit, &SearchTask::default())
    }

    fn search_cancellable(
        &self,
        query: &str,
        providers: Option<&HashSet<String>>,
        limit: usize,
        task: &SearchTask,
    ) -> rusqlite::Result<Vec<ContentHit>> {
        task.check()?;
        let query = query.trim();
        if query.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }

        if providers.is_some_and(HashSet::is_empty) {
            return Ok(Vec::new());
        }
        // A read transaction keeps row IDs, source metadata and snippets on the
        // same WAL snapshot while replace_source commits on the writer.
        let snapshot = self.conn.unchecked_transaction()?;
        let normalized = query.to_lowercase();
        let short = normalized.chars().count() < MIN_MATCH_CHARS;
        let table = if short {
            "message_short"
        } else {
            "message_text"
        };
        let expression = if short {
            short_query(&normalized)
        } else {
            match_expression(&normalized)
        };
        let mut arguments: Vec<rusqlite::types::Value> =
            vec![expression.into(), MAX_HIT_ROWS.into()];
        let filter = if let Some(providers) = providers {
            arguments.extend(providers.iter().cloned().map(Into::into));
            format!(
                "AND s.provider_id IN ({})",
                (3..3 + providers.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        } else {
            String::new()
        };
        let ordering = if short { "m.rowid DESC" } else { "m.rank" };
        let sql = format!(
            "SELECT m.rowid FROM {table} m JOIN indexed_sources s ON s.id = (m.rowid >> {ROW_SHIFT})
             WHERE {table} MATCH ?1 {filter} ORDER BY {ordering} LIMIT ?2"
        );
        let rowids = {
            let mut stmt = snapshot.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(arguments.iter()), |row| {
                row.get::<_, i64>(0)
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if rowids.is_empty() {
            return Ok(Vec::new());
        }

        // 按会话聚合：保留最先出现（最相关）的几行，累计命中条数
        let mut order: Vec<i64> = Vec::new();
        let mut best: HashMap<i64, (Vec<i64>, usize)> = HashMap::new();
        for rowid in rowids {
            task.check()?;
            let source_id = rowid >> ROW_SHIFT;
            let (top, count) = best.entry(source_id).or_insert_with(|| {
                order.push(source_id);
                (Vec::new(), 0)
            });
            *count += 1;
            if top.len() < MAX_SNIPPETS_PER_SESSION {
                top.push(rowid);
            }
        }

        order.truncate(limit);
        let selected: Vec<i64> = order
            .iter()
            .flat_map(|id| best[id].0.iter().copied())
            .collect();
        let mut snippets_by_row = HashMap::with_capacity(selected.len());
        let mut sources = HashMap::with_capacity(order.len());
        // DEFAULT_LIMIT needs <=600 parameters. Chunk larger internal callers
        // too, so this also works with SQLite's conservative variable limit.
        for chunk in selected.chunks(900) {
            task.check()?;
            let sql = format!(
                "SELECT m.rowid, m.text, s.id, s.provider_id, s.source_path
                 FROM message_text m JOIN indexed_sources s ON s.id = (m.rowid >> {ROW_SHIFT})
                 WHERE m.rowid IN ({})",
                vec!["?"; chunk.len()].join(",")
            );
            let mut stmt = snapshot.prepare(&sql)?;
            let mut rows = stmt.query(params_from_iter(chunk))?;
            loop {
                task.check()?;
                let Some(row) = rows.next()? else { break };
                let rowid: i64 = row.get(0)?;
                // Build the small snippet before advancing the batch cursor;
                // do not retain up to 600 complete 20,000-character messages.
                let raw: String = row.get(1)?;
                task.check()?;
                let (text, highlights) = make_highlighted_snippet(&raw, query);
                snippets_by_row.insert(
                    rowid,
                    ContentSnippet {
                        message_index: (rowid & ((1 << ROW_SHIFT) - 1)) as usize,
                        text,
                        highlights,
                    },
                );
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    sources.entry(row.get::<_, i64>(2)?)
                {
                    entry.insert((row.get::<_, String>(3)?, row.get::<_, String>(4)?));
                }
            }
        }
        let mut hits = Vec::new();
        for source_id in order {
            let (top, match_count) = &best[&source_id];
            let (provider_id, source_path) = sources
                .get(&source_id)
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            let snippets = top
                .iter()
                .map(|rowid| {
                    snippets_by_row
                        .remove(rowid)
                        .ok_or(rusqlite::Error::QueryReturnedNoRows)
                })
                .collect::<rusqlite::Result<_>>()?;
            hits.push(ContentHit {
                provider_id: provider_id.clone(),
                source_path: source_path.clone(),
                snippets,
                match_count: *match_count,
            });
        }
        Ok(hits)
    }
}

fn delete_rows(conn: &Connection, source_id: i64) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM message_short WHERE rowid >= ?1 AND rowid < ?2",
        params![source_id << ROW_SHIFT, (source_id + 1) << ROW_SHIFT],
    )?;
    conn.execute(
        "DELETE FROM message_text WHERE rowid >= ?1 AND rowid < ?2",
        params![source_id << ROW_SHIFT, (source_id + 1) << ROW_SHIFT],
    )?;
    Ok(())
}

// ── 全局索引与后台同步 ───────────────────────────────────────────────

// Ordinary readers/writers share this guard. Initialization and deletion take
// it exclusively, so Windows can close readers before unlinking the cache and its WAL files.
static INDEX_LIFETIME: RwLock<()> = RwLock::new(());

const SEARCH_CANCELLED: &str = "Session content search cancelled";
const MAX_EARLY_CANCELLATIONS: usize = 128;

#[derive(Default)]
struct SearchTask {
    cancelled: Arc<AtomicBool>,
}

impl SearchTask {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    fn check(&self) -> rusqlite::Result<()> {
        if self.is_cancelled() {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
                None,
            ));
        }
        Ok(())
    }

    fn run<T>(
        &self,
        _conn: &Connection,
        f: impl FnOnce() -> rusqlite::Result<T>,
    ) -> rusqlite::Result<Option<T>> {
        // rusqlite 0.37 移除了 progress_handler；取消检查仍在查询前后执行。
        let _ = Arc::clone(&self.cancelled);
        let result = self.check().and_then(|()| f()).and_then(|value| {
            self.check()?;
            Ok(value)
        });
        match result {
            Err(error)
                if self.is_cancelled()
                    && error.sqlite_error_code()
                        == Some(rusqlite::ErrorCode::OperationInterrupted) =>
            {
                Ok(None)
            }
            // A concurrent cancellation must never hide an open/SQL error (#9512).
            other => other.map(Some),
        }
    }
}


#[derive(Default)]
struct SearchRequests {
    active: HashMap<String, Arc<SearchTask>>,
    // Cancellation can overtake the async search command's first poll.
    // Late cancellations use the same bounded queue; request IDs are unique.
    cancelled: VecDeque<String>,
}

impl SearchRequests {
    fn begin(&mut self, id: &str) -> Arc<SearchTask> {
        let task = Arc::new(SearchTask::default());
        if let Some(at) = self.cancelled.iter().position(|pending| pending == id) {
            self.cancelled.remove(at);
            task.cancel();
        }
        if let Some(previous) = self.active.insert(id.to_string(), Arc::clone(&task)) {
            previous.cancel();
        }
        task
    }

    fn cancel(&mut self, id: &str) {
        if let Some(task) = self.active.get(id) {
            task.cancel();
        } else if !self.cancelled.iter().any(|pending| pending == id) {
            if self.cancelled.len() == MAX_EARLY_CANCELLATIONS {
                self.cancelled.pop_front();
            }
            self.cancelled.push_back(id.to_string());
        }
    }
}

static SEARCH_REQUESTS: LazyLock<Mutex<SearchRequests>> =
    LazyLock::new(|| Mutex::new(SearchRequests::default()));

pub struct SearchRequest {
    id: String,
    task: Arc<SearchTask>,
}

impl Drop for SearchRequest {
    fn drop(&mut self) {
        let mut requests = SEARCH_REQUESTS.lock_recover();
        if requests
            .active
            .get(&self.id)
            .is_some_and(|task| Arc::ptr_eq(task, &self.task))
        {
            requests.active.remove(&self.id);
        }
    }
}

pub fn begin_search(id: String) -> SearchRequest {
    let task = SEARCH_REQUESTS.lock_recover().begin(&id);
    SearchRequest { id, task }
}

pub fn cancel_search(id: &str) {
    SEARCH_REQUESTS.lock_recover().cancel(id);
}

static INDEX: LazyLock<Mutex<Option<SessionIndex>>> = LazyLock::new(|| Mutex::new(None));
static STATUS: LazyLock<Mutex<IndexStatus>> = LazyLock::new(|| Mutex::new(IndexStatus::default()));
static RUNNING: AtomicBool = AtomicBool::new(false);
static RERUN: AtomicBool = AtomicBool::new(false);

/// [`with_index_in`] 在持锁后再次检查开关时返回的哨兵：功能被关掉不是失败。
const DISABLED: &str = "Session content search is disabled";

pub fn index_path() -> PathBuf {
    crate::session_manager::support::get_app_config_dir().join(INDEX_FILE)
}

pub fn enabled() -> bool {
    crate::session_manager::support::get_settings().session_content_search_enabled
}

pub fn status() -> IndexStatus {
    *STATUS.lock_recover()
}

/// 打开（必要时创建）索引后执行 `f`；功能关闭时不碰磁盘
fn with_index<T>(f: impl FnOnce(&mut SessionIndex) -> rusqlite::Result<T>) -> Result<T, String> {
    with_index_in(&INDEX, &index_path(), enabled, f)
}

/// [`with_index`] 的实现，索引槽、路径、开关可替换（测试用）。
///
/// 开关必须在持有锁之后检查：关闭功能时 [`clear`] 在同一把锁里删除索引文件，
/// 锁外检查的话，已经通过检查、正在等锁的后台写入会在清理之后把文件重新建出来
fn with_index_in<T>(
    slot: &Mutex<Option<SessionIndex>>,
    path: &Path,
    is_enabled: impl Fn() -> bool,
    f: impl FnOnce(&mut SessionIndex) -> rusqlite::Result<T>,
) -> Result<T, String> {
    let mut shared = Some(
        INDEX_LIFETIME
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let exclusive = if slot.lock_recover().is_none() {
        drop(shared.take());
        // Initial schema setup may replace the file. Ordinary writes and
        // compaction keep sharing the lifetime guard with independent readers.
        Some(
            INDEX_LIFETIME
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    } else {
        None
    };
    let mut guard = slot.lock_recover();
    if !is_enabled() {
        return Err(DISABLED.to_string());
    }
    if guard.is_none() {
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let open =
            || SessionIndex::open(path).map_err(|e| format!("Failed to open session index: {e}"));
        let index = open().or_else(|first| {
            // 索引只是缓存：打不开（损坏、格式不认识）就删掉重建
            log::warn!("会话正文索引无法打开，重建: {first}");
            remove_index_files(path).map_err(|e| e.to_string())?;
            open()
        });
        *guard = Some(index?);
    }
    let index = guard.as_mut().expect("index opened above");
    let generation = Arc::clone(&index.generation);
    let result = f(index);
    drop(guard);
    drop(shared);
    drop(exclusive);
    if result.as_ref().err().is_some_and(is_corruption) {
        discard_corrupt_index(slot, path, Some(generation));
    }
    result.map_err(|error| format!("Session index error: {error}"))
}

fn is_corruption(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
    )
}

fn discard_corrupt_index(
    slot: &Mutex<Option<SessionIndex>>,
    path: &Path,
    generation: Option<Arc<()>>,
) {
    // Both readers and writers must close before unlinking the cache or its WAL.
    let _lifetime = INDEX_LIFETIME
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut guard = slot.lock_recover();
    let same_generation = match (guard.as_ref(), generation.as_ref()) {
        (Some(index), Some(generation)) => Arc::ptr_eq(&index.generation, generation),
        (None, None) => true,
        _ => false,
    };
    // Another failed query may already have removed and rebuilt this cache
    // while we were waiting for the exclusive guard.
    if same_generation {
        *guard = None;
        if let Err(cleanup) = remove_index_files(path) {
            log::warn!("清理损坏的会话正文索引失败: {cleanup}");
        }
    }
}

fn remove_index_files(path: &Path) -> std::io::Result<()> {
    remove_index_files_with(path, |file| fs::remove_file(file))
}

fn remove_index_files_with(
    path: &Path,
    mut remove: impl FnMut(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut first_error = None;
    for suffix in ["", "-wal", "-shm"] {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        if let Err(error) = remove(Path::new(&file)) {
            // 文件不存在说明已经清理；其他失败要上报，但仍尝试清理剩余文件。
            if error.kind() != std::io::ErrorKind::NotFound && first_error.is_none() {
                first_error = Some(error);
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// 删除整个索引文件（关闭功能时调用）
pub fn clear() -> Result<(), String> {
    for task in SEARCH_REQUESTS.lock_recover().active.values() {
        task.cancel();
    }
    let _lifetime = INDEX_LIFETIME
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    clear_in(&INDEX, &STATUS, &index_path())
}

fn clear_in(
    slot: &Mutex<Option<SessionIndex>>,
    status: &Mutex<IndexStatus>,
    path: &Path,
) -> Result<(), String> {
    let mut guard = slot.lock_recover();
    *guard = None;
    let result = remove_index_files(path);
    *status.lock_recover() = IndexStatus::default();
    result.map_err(|e| e.to_string())
}

/// 会话删除后同步移除索引行；索引没开或功能关闭时什么也不做
pub fn forget_source(provider_id: &str, source_path: &str) {
    if !enabled() {
        return;
    }
    if let Err(e) = with_index(|index| index.remove_source(provider_id, source_path)) {
        log::warn!("移除会话正文索引失败: {e}");
    }
}

/// 在消息正文里搜索。索引打不开或查询失败时上报错误，不返回空结果：
/// 空结果会被界面当成「正文里没有这个词」，而索引只是缓存，坏了是可以修的。
pub fn search(
    query: &str,
    providers: Option<Vec<String>>,
    limit: usize,
    request: SearchRequest,
) -> Result<ContentSearchResult, String> {
    search_in_with_task(
        &INDEX,
        &index_path(),
        enabled,
        query,
        providers,
        limit,
        &request.task,
    )
}

/// [`search`] 的实现，索引槽、路径、开关可替换（测试用）。
#[cfg(test)]
fn search_in(
    slot: &Mutex<Option<SessionIndex>>,
    path: &Path,
    is_enabled: impl Fn() -> bool,
    query: &str,
    providers: Option<Vec<String>>,
    limit: usize,
) -> Result<ContentSearchResult, String> {
    search_in_with_task(
        slot,
        path,
        is_enabled,
        query,
        providers,
        limit,
        &SearchTask::default(),
    )
}

fn search_in_with_task(
    slot: &Mutex<Option<SessionIndex>>,
    path: &Path,
    is_enabled: impl Fn() -> bool,
    query: &str,
    providers: Option<Vec<String>>,
    limit: usize,
    task: &SearchTask,
) -> Result<ContentSearchResult, String> {
    if task.is_cancelled() {
        return Err(SEARCH_CANCELLED.to_string());
    }
    let mut lifetime = INDEX_LIFETIME
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let status = status();
    let empty = || ContentSearchResult {
        hits: Vec::new(),
        status,
    };
    if !is_enabled() || query.trim().is_empty() {
        return Ok(empty());
    }
    // Initialize or rebuild before opening a reader, but never wait for a
    // running writer just to check whether the index is already open.
    let needs_open = match slot.try_lock() {
        Ok(guard) => guard.is_none(),
        Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner().is_none(),
        Err(std::sync::TryLockError::WouldBlock) => false,
    };
    if needs_open || !path.exists() {
        drop(lifetime);
        if let Err(error) = with_index_in(slot, path, &is_enabled, |_| Ok(())) {
            if error == DISABLED {
                return Ok(empty());
            }
            log::warn!("会话正文搜索失败: {error}");
            return Err(error);
        }
        lifetime = INDEX_LIFETIME
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !is_enabled() {
            return Ok(empty());
        }
    }
    if task.is_cancelled() {
        return Err(SEARCH_CANCELLED.to_string());
    }
    let providers: Option<HashSet<String>> = providers.map(|list| list.into_iter().collect());
    let result = SessionIndex::open_reader(path).and_then(|index| {
        task.run(&index.conn, || {
            index.search_cancellable(query, providers.as_ref(), limit.min(DEFAULT_LIMIT), task)
        })
    });
    if result.as_ref().err().is_some_and(is_corruption) {
        let generation = slot
            .lock_recover()
            .as_ref()
            .map(|index| Arc::clone(&index.generation));
        drop(lifetime);
        discard_corrupt_index(slot, path, generation);
    }
    let hits = result
        .map_err(|error| {
            let error = format!("Session index error: {error}");
            log::warn!("会话正文搜索失败: {error}");
            error
        })?
        .ok_or_else(|| SEARCH_CANCELLED.to_string())?;
    Ok(ContentSearchResult { hits, status })
}

/// 在后台线程里把索引同步到当前的会话列表；已经在跑时只记一次「跑完再来一遍」。
/// `on_status` 在开始、每处理一批、结束时各调用一次。
pub fn start_sync<F>(on_status: F) -> IndexStatus
where
    F: Fn(IndexStatus) + Send + 'static,
{
    if !enabled() {
        return status();
    }
    if RUNNING.swap(true, Ordering::SeqCst) {
        RERUN.store(true, Ordering::SeqCst);
        return status();
    }
    std::thread::spawn(move || loop {
        RERUN.store(false, Ordering::SeqCst);
        run_sync(&on_status);
        if RERUN.load(Ordering::SeqCst) {
            continue;
        }
        RUNNING.store(false, Ordering::SeqCst);
        // 收尾的这一刻又有人请求同步：自己接着跑，别把请求丢掉
        if RERUN.load(Ordering::SeqCst) && !RUNNING.swap(true, Ordering::SeqCst) {
            continue;
        }
        break;
    });
    status()
}

fn set_status(status: IndexStatus, on_status: &dyn Fn(IndexStatus)) {
    *STATUS.lock_recover() = status;
    on_status(status);
}

fn run_sync(on_status: &dyn Fn(IndexStatus)) {
    let mut seen = HashSet::new();
    let scan = super::scan_for_index();
    let sources: Vec<(String, String)> = scan
        .sessions
        .into_iter()
        .filter_map(|session| Some((session.provider_id, session.source_path?)))
        .filter(|key| seen.insert(key.clone()))
        .collect();
    let total = sources.len();
    let mut status = IndexStatus {
        running: true,
        processed: 0,
        total,
    };
    set_status(status, on_status);

    let initially_empty = with_index(|index| {
        index.conn.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM indexed_sources)",
            [],
            |row| row.get(0),
        )
    })
    .unwrap_or(false);
    if let Err(e) = with_index(|index| index.retain_sources(&seen, &scan.complete_providers)) {
        log::warn!("清理会话正文索引失败: {e}");
    }

    let mut changed = 0;
    let mut revisions = super::search_revision::SqliteRevisions::default();
    for (provider_id, source_path) in &sources {
        if !enabled() {
            break;
        }
        if index_source(provider_id, source_path, &mut revisions) {
            changed += 1;
        }
        status.processed += 1;
        if status.processed % PROGRESS_EVERY == 0 {
            set_status(status, on_status);
        }
    }

    let tidy = if should_compact(initially_empty, changed) {
        with_index(|index| index.compact())
    } else {
        with_index(|index| index.checkpoint())
    };
    if let Err(e) = tidy {
        log::warn!("整理会话正文索引失败: {e}");
    }

    status.running = false;
    set_status(status, on_status);
}

/// 仅首次批量建库后压缩，常规增量同步不触发全库 VACUUM。
fn should_compact(initially_empty: bool, changed: usize) -> bool {
    initially_empty && changed >= COMPACT_AFTER_CHANGES
}

/// 指纹没变就跳过；变了（或从没收录过）就重新解析并替换。返回是否重建过
fn index_source(
    provider_id: &str,
    source_path: &str,
    revisions: &mut super::search_revision::SqliteRevisions,
) -> bool {
    let Ok(source) = content::validate_source(provider_id, source_path) else {
        return false;
    };
    let fingerprint = match &source.location {
        content::SourceLocation::Sqlite { .. } => revisions.fingerprint(&source),
        _ => cache::source_fingerprint(&source)
            .map(StoredFingerprint::from)
            .map_err(|e| e.to_string()),
    };
    let Ok(fingerprint) = fingerprint else {
        return false;
    };
    let stored = with_index(|index| index.stored_fingerprint(provider_id, source_path))
        .ok()
        .flatten();
    index_changed_source(
        stored,
        fingerprint,
        || super::load_messages(&source.provider_id, &source.load_path()),
        |rows| {
            with_index(|index| index.replace_source(provider_id, source_path, fingerprint, rows))
        },
    )
}

fn index_changed_source(
    stored: Option<StoredFingerprint>,
    fingerprint: StoredFingerprint,
    load: impl FnOnce() -> Result<Vec<SessionMessage>, String>,
    replace: impl FnOnce(&[(usize, String)]) -> Result<(), String>,
) -> bool {
    if stored == Some(fingerprint) {
        return false;
    }
    // 读取失败可能只是暂时的：保留旧索引和指纹，让下次同步重试。
    let messages = match load() {
        Ok(messages) => messages,
        Err(e) => {
            log::warn!("读取会话正文索引源失败: {e}");
            return false;
        }
    };
    let rows = message_rows(&messages);
    match replace(&rows) {
        Ok(()) => true,
        Err(e) => {
            log::warn!("写入会话正文索引失败: {e}");
            false
        }
    }
}




