//! WorkBuddy 会话：`<data dir>/projects/<sanitized cwd>/<sessionId>.jsonl`。
//!
//! 引擎是 CodeBuddy，每行一个事件，带 `id` / `parentId` / `timestamp`（毫秒）/
//! `sessionId` / `cwd`：
//! - `message`：`role` 为 user / assistant，`content` 是 `{type, text}` 数组
//!   （`input_text` / `output_text`）；用户消息把真实提问包在 `<user_query>` 里，前面是
//!   引擎注入的上下文。
//! - 每次模型请求的 `providerData.rawUsage`（模型和用量）记在该请求的最后一个事件上：
//!   assistant `message` 或 `function_call`；同一请求的事件共享 `providerData.messageId`。
//! - 子代理的记录在 `<sessionId>/subagents/agent-*.jsonl`，用量算父会话的。
//! - `reasoning`：`rawContent` 数组里是思考文本。
//! - `function_call`：`callId` / `name` / `arguments`（JSON 字符串）。
//! - `function_call_result`：`callId` / `status` / `output{type,text}`。
//! - `ai-title`：`aiTitle`；`session-meta` / `file-history-snapshot` 不是对话内容。
//!
//! WorkBuddy 没有可在终端里恢复会话的 CLI，所以不提供恢复命令。
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::session_manager::model::{MessageMeta, SessionBlock, ToolStatus};
use crate::session_manager::{SessionMessage, SessionMeta};

use super::blocks::{
    assign_turn_ids, parse_arguments, thinking_block, tool_call_block, tool_result_block,
    ToolSource,
};
use super::utils::{
    for_each_jsonl_value, parse_timestamp_to_ms, truncate_summary, TITLE_MAX_CHARS,
};

pub(crate) fn projects_dir() -> PathBuf {
    crate::session_manager::support::workbuddy_data_dir().join("projects")
}

pub(crate) fn session_roots() -> Vec<PathBuf> {
    vec![projects_dir()]
}

pub fn scan_sessions() -> Vec<SessionMeta> {
    scan(&projects_dir())
}

/// 每个项目目录下的顶层 `*.jsonl`（子目录里的子代理记录不是独立会话）。
pub(crate) fn session_files(projects: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(projects) = fs::read_dir(projects) else {
        return files;
    };
    for project in projects.flatten() {
        let Ok(entries) = fs::read_dir(project.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
                files.push(path);
            }
        }
    }
    files
}

/// 导入用量要读的文件：顶层会话文件，加上 `<sessionId>/subagents/*.jsonl`。
/// 子代理不是独立会话，但它的请求算在父会话头上；返回 `(文件, 父会话 ID)`，
/// 顶层文件的父会话 ID 为 `None`（用记录里的 `sessionId`）。
pub(crate) fn usage_files(projects: &Path) -> Vec<(PathBuf, Option<String>)> {
    let mut files: Vec<_> = session_files(projects)
        .into_iter()
        .map(|path| (path, None))
        .collect();
    let Ok(projects) = fs::read_dir(projects) else {
        return files;
    };
    for project in projects.flatten() {
        let Ok(sessions) = fs::read_dir(project.path()) else {
            continue;
        };
        for session in sessions.flatten() {
            let session_dir = session.path();
            let Some(parent_id) = session_dir
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            let Ok(entries) = fs::read_dir(session_dir.join("subagents")) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("jsonl")
                {
                    files.push((path, Some(parent_id.clone())));
                }
            }
        }
    }
    files
}

fn scan(projects: &Path) -> Vec<SessionMeta> {
    session_files(projects)
        .iter()
        .filter_map(|path| parse_session(path))
        .collect()
}

fn kind(record: &Value) -> &str {
    record.get("type").and_then(Value::as_str).unwrap_or("")
}

fn role(record: &Value) -> &str {
    record.get("role").and_then(Value::as_str).unwrap_or("")
}

/// `content` 数组里的文本（`input_text` / `output_text` / `text`）。
fn content_text(record: &Value, field: &str) -> String {
    record
        .get(field)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|part| {
            matches!(
                part.get("type").and_then(Value::as_str),
                None | Some("input_text" | "output_text" | "text" | "reasoning_text")
            )
        })
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 用户真正输入的内容：有 `<user_query>` 就取最后一段里的内容，否则整段。
fn user_query(text: &str) -> String {
    const OPEN: &str = "<user_query>";
    const CLOSE: &str = "</user_query>";
    if let Some(start) = text.rfind(OPEN) {
        let rest = &text[start + OPEN.len()..];
        let end = rest.find(CLOSE).unwrap_or(rest.len());
        return rest[..end].trim().to_string();
    }
    text.trim().to_string()
}

fn user_prompt(record: &Value) -> Option<String> {
    if kind(record) != "message" || role(record) != "user" {
        return None;
    }
    let text = user_query(&content_text(record, "content"));
    (!text.is_empty()).then_some(text)
}

fn parse_session(path: &Path) -> Option<SessionMeta> {
    let mut session_id = None;
    let mut project_dir = None;
    let mut prompt = None;
    let mut title = None;
    let mut created_at = None;
    let mut last_active_at = None;
    // 会话文件不大（每轮几条），整份读一遍才能拿到最后的 ai-title 和活动时间。
    for_each_jsonl_value(path, |_, record| {
        if session_id.is_none() {
            session_id = record
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if project_dir.is_none() {
            project_dir = record
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|cwd| !cwd.is_empty())
                .map(str::to_string);
        }
        if let Some(ts) = record.get("timestamp").and_then(parse_timestamp_to_ms) {
            created_at = Some(created_at.map_or(ts, |c: i64| c.min(ts)));
            last_active_at = Some(last_active_at.map_or(ts, |l: i64| l.max(ts)));
        }
        if prompt.is_none() {
            prompt = user_prompt(&record);
        }
        if kind(&record) == "ai-title" {
            if let Some(text) = record
                .get("aiTitle")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                title = Some(text.to_string());
            }
        }
        Ok(())
    })
    .ok()?;
    // 没有真实提问的会话（刚开就关的）只是噪音。
    let prompt = prompt?;
    let session_id = session_id.or_else(|| {
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::to_string)
    })?;
    let title = title.unwrap_or_else(|| prompt.lines().next().unwrap_or_default().to_string());
    Some(SessionMeta {
        provider_id: "workbuddy".into(),
        session_id,
        title: Some(truncate_summary(&title, TITLE_MAX_CHARS)),
        summary: Some(truncate_summary(&prompt, 200)),
        project_dir,
        created_at,
        last_active_at,
        source_path: Some(path.to_string_lossy().into_owned()),
        resume_command: None,
    })
}

/// assistant 消息的用量口径，会话阅读器和用量导入共用。
///
/// `prompt_tokens` 是 OpenAI 口径（已含缓存命中：`prompt_cache_hit_tokens +
/// prompt_cache_miss_tokens == prompt_tokens`），`completion_tokens` 已含思考 token。
/// 这里拆成「新输入 / 缓存读 / 缓存写 / 输出」，新输入不含缓存。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    pub model: Option<String>,
    pub fresh_input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
}

impl Usage {
    pub(crate) fn is_empty(&self) -> bool {
        self.fresh_input == 0 && self.output == 0 && self.cache_read == 0 && self.cache_write == 0
    }
}

fn count(value: Option<&Value>, key: &str) -> u64 {
    value
        .and_then(|value| value.get(key))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// 自定义模型在 `requestModelId` 里记成 `custom-local:<id>`；去掉前缀，
/// 让用量里的模型和价格表、用户配置的模型 ID 对得上。
fn strip_custom_prefix(model: &str) -> &str {
    match model.split_once(':') {
        Some((prefix, id)) if prefix.starts_with("custom-") && !id.trim().is_empty() => id.trim(),
        _ => model,
    }
}

/// 从模型产出的事件里取用量；没有任何用量字段时返回 `None`。
///
/// 一次请求的 `rawUsage` 记在这次请求的最后一个事件上：只回文本时是 assistant
/// `message`，调用工具时是最后一个 `function_call`（实际日志里大部分 token 在这里），
/// 所以只要带 `rawUsage` 就算，不看事件类型。
pub(crate) fn assistant_usage(record: &Value) -> Option<Usage> {
    if role(record) == "user" {
        return None;
    }
    let data = record.get("providerData");
    let model = data
        .and_then(|data| data.get("model").or_else(|| data.get("requestModelId")))
        .and_then(Value::as_str)
        .map(|model| strip_custom_prefix(model.trim()))
        .filter(|model| !model.is_empty())
        .map(str::to_string);
    let raw = data.and_then(|data| data.get("rawUsage"));
    if raw.is_some_and(Value::is_object) {
        let details = raw.and_then(|raw| raw.get("prompt_tokens_details"));
        let cache_read = [
            count(raw, "prompt_cache_hit_tokens"),
            count(raw, "cache_read_input_tokens"),
            count(raw, "cached_tokens"),
            count(details, "cached_tokens"),
        ]
        .into_iter()
        .max()
        .unwrap_or(0);
        let cache_write =
            count(raw, "cache_creation_input_tokens").max(count(raw, "prompt_cache_write_tokens"));
        let reasoning = count(raw, "completion_thinking_tokens").max(count(
            raw.and_then(|raw| raw.get("completion_tokens_details")),
            "reasoning_tokens",
        ));
        return Some(Usage {
            model,
            fresh_input: count(raw, "prompt_tokens")
                .saturating_sub(cache_read)
                .saturating_sub(cache_write),
            output: count(raw, "completion_tokens"),
            cache_read,
            cache_write,
            reasoning,
        });
    }
    // 没有 rawUsage 时退回 agents SDK 的 usage（同样是含缓存的输入），只认 assistant 消息。
    if kind(record) != "message" || role(record) != "assistant" {
        return None;
    }
    let usage = data.and_then(|data| data.get("usage"))?;
    let cache_read = usage
        .get("inputTokensDetails")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|detail| count(Some(detail), "cached_tokens"))
        .sum::<u64>();
    let reasoning = usage
        .get("outputTokensDetails")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|detail| count(Some(detail), "reasoning_tokens"))
        .sum::<u64>();
    Some(Usage {
        model,
        fresh_input: count(Some(usage), "inputTokens").saturating_sub(cache_read),
        output: count(Some(usage), "outputTokens"),
        cache_read,
        cache_write: 0,
        reasoning,
    })
}

fn usage_meta(record: &Value) -> Option<MessageMeta> {
    let usage = assistant_usage(record)?;
    let some = |n: u64| (n > 0).then_some(n);
    let meta = MessageMeta {
        model: usage.model,
        input_tokens: some(usage.fresh_input),
        output_tokens: some(usage.output),
        cache_read_tokens: some(usage.cache_read),
        cache_write_tokens: some(usage.cache_write),
        reasoning_tokens: some(usage.reasoning),
        ..MessageMeta::default()
    };
    (meta != MessageMeta::default()).then_some(meta)
}

fn tool_status(record: &Value) -> ToolStatus {
    if record
        .pointer("/providerData/toolResult/error")
        .is_some_and(|error| !error.is_null())
        || record
            .pointer("/providerData/toolResult/rawResponse/is_error")
            .and_then(Value::as_bool)
            == Some(true)
    {
        return ToolStatus::Error;
    }
    match record.get("status").and_then(Value::as_str) {
        Some("completed" | "success") => ToolStatus::Success,
        Some("incomplete" | "failed" | "error") => ToolStatus::Error,
        Some("cancelled" | "canceled" | "interrupted") => ToolStatus::Interrupted,
        _ => ToolStatus::Unknown,
    }
}

pub fn load_messages(path: &Path) -> Result<Vec<SessionMessage>, String> {
    let mut messages = Vec::new();
    for_each_jsonl_value(path, |span, record| {
        let ts = record.get("timestamp").and_then(parse_timestamp_to_ms);
        let (role, blocks) = match kind(&record) {
            "message" if role(&record) == "user" => {
                let text = user_query(&content_text(&record, "content"));
                if text.is_empty() {
                    return Ok(());
                }
                ("user", vec![SessionBlock::text(text)])
            }
            "message" if role(&record) == "assistant" => {
                let text = content_text(&record, "content");
                let blocks = if text.trim().is_empty() {
                    Vec::new()
                } else {
                    vec![SessionBlock::text(text)]
                };
                ("assistant", blocks)
            }
            "reasoning" => {
                let text = content_text(&record, "rawContent");
                if text.trim().is_empty() {
                    return Ok(());
                }
                (
                    "assistant",
                    vec![thinking_block(&text, None, None, || {
                        Some(span.content_ref("/rawContent/0/text"))
                    })],
                )
            }
            "function_call" => {
                let Some(name) = record.get("name").and_then(Value::as_str) else {
                    return Ok(());
                };
                let call_id = record
                    .get("callId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{name}-{}", span.offset));
                let args = parse_arguments(record.get("arguments").unwrap_or(&Value::Null));
                (
                    "assistant",
                    vec![tool_call_block(
                        ToolSource::Claude,
                        call_id,
                        name,
                        &args,
                        || Some(span.content_ref("/arguments")),
                    )],
                )
            }
            "function_call_result" => {
                let call_id = record
                    .get("callId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let (text, pointer) = match record.get("output") {
                    Some(Value::String(text)) => (text.clone(), Some("/output")),
                    Some(output) => match output.get("text") {
                        Some(Value::String(text)) => (text.clone(), Some("/output/text")),
                        _ if output.is_null() => (String::new(), None),
                        _ => (output.to_string(), None),
                    },
                    None => (String::new(), None),
                };
                (
                    "tool",
                    vec![tool_result_block(
                        call_id,
                        tool_status(&record),
                        &text,
                        || pointer.map(|pointer| span.content_ref(pointer)),
                    )],
                )
            }
            _ => return Ok(()),
        };
        let meta = (role == "assistant").then(|| usage_meta(&record)).flatten();
        let mut message = SessionMessage::from_blocks(role, ts, blocks);
        if message.is_empty() && meta.is_none() {
            return Ok(());
        }
        message.id = record.get("id").and_then(Value::as_str).map(str::to_string);
        message.meta = meta;
        messages.push(message);
        Ok(())
    })?;
    assign_turn_ids(&mut messages);
    Ok(messages)
}


