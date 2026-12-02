//! Read-only DeepSeek Harness session browser; native Web UI owns resume/delete.
use super::{blocks, utils};
use crate::session_manager::{
    model::{ContentRef, MessageMeta, SessionBlock, ToolStatus},
    SessionMessage, SessionMeta,
};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs,
    io::Read,
    path::{Path, PathBuf},
};

const MAX_BYTES: u64 = 128 * 1024 * 1024;

pub fn session_roots() -> Vec<PathBuf> {
    vec![crate::session_manager::support::dsh_data_dir().join("sessions")]
}

fn generation(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    name.strip_prefix("session.v")?
        .strip_suffix(".jsonl.zstd")
        .or_else(|| name.strip_prefix("session.v")?.strip_suffix(".jsonl"))?
        .parse()
        .ok()
}

/// Decompress complete independent frames; a partially appended final frame waits for the next scan.
pub(crate) fn read_session(path: &Path) -> Result<Vec<u8>, String> {
    let metadata = fs::metadata(path).map_err(|error| error.to_string())?;
    if metadata.len() > MAX_BYTES {
        return Err("DeepSeek Harness session is too large".into());
    }
    let bytes = fs::read(path).map_err(|error| error.to_string())?;
    if path.extension().is_none_or(|ext| ext != "zstd") {
        return Ok(bytes);
    }
    let mut output = vec![];
    let mut offset = 0;
    while offset < bytes.len() {
        let frame = &bytes[offset..];
        let size = match zstd::zstd_safe::find_frame_compressed_size(frame) {
            Ok(size) => size,
            Err(_) if frame.len() < 4 || frame.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) => break,
            Err(_) => return Err("Invalid DeepSeek Harness zstd session".into()),
        };
        let decoder =
            zstd::stream::read::Decoder::new(&frame[..size]).map_err(|error| error.to_string())?;
        decoder
            .take(MAX_BYTES + 1 - output.len() as u64)
            .read_to_end(&mut output)
            .map_err(|error| error.to_string())?;
        if output.len() as u64 > MAX_BYTES {
            return Err("DeepSeek Harness session is too large".into());
        }
        offset += size;
    }
    Ok(output)
}

fn files(root: &Path) -> Vec<PathBuf> {
    let mut result = vec![];
    // Native layout is <project>/<session>/session.vN.jsonl[.zstd]. Do not follow directory links.
    for project in fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .take(100_000)
    {
        if !project.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        for session in fs::read_dir(project.path())
            .into_iter()
            .flatten()
            .flatten()
            .take(100_000)
        {
            if !session.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let selected = fs::read_dir(session.path())
                .into_iter()
                .flatten()
                .flatten()
                .filter(|file| file.file_type().is_ok_and(|kind| kind.is_file()))
                .map(|file| file.path())
                .filter_map(|path| generation(&path).map(|version| (version, path)))
                .max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            if let Some((_, path)) = selected {
                result.push(path);
            }
        }
    }
    result
}

pub fn scan_sessions() -> Vec<SessionMeta> {
    scan(&session_roots()[0])
}

fn scan(root: &Path) -> Vec<SessionMeta> {
    files(root)
        .into_iter()
        .filter_map(|path| {
            let data = read_session(&path).ok()?;
            let mut lines = data.split(|byte| *byte == b'\n');
            let header: Value = serde_json::from_slice(lines.next()?).ok()?;
            if !matches!(header["type"].as_str(), Some("session" | "header")) {
                return None;
            }
            let id = header["id"]
                .as_str()
                .filter(|id| !id.is_empty())?
                .to_string();
            let messages = parse_messages(&data).ok()?;
            let title = messages
                .iter()
                .find(|message| message.role == "user" && !message.injected)
                .map(|message| utils::truncate_summary(&message.content, utils::TITLE_MAX_CHARS));
            Some(SessionMeta {
                provider_id: "dsh".into(),
                session_id: id,
                title,
                summary: None,
                project_dir: header["cwd"].as_str().map(str::to_string),
                created_at: header["createdAt"].as_i64(),
                last_active_at: messages.iter().filter_map(|message| message.ts).max(),
                source_path: Some(path.to_string_lossy().into_owned()),
                resume_command: None,
            })
        })
        .collect()
}

pub fn load_messages(path: &Path) -> Result<Vec<SessionMessage>, String> {
    parse_messages(&read_session(path)?)
}

fn parse_messages(data: &[u8]) -> Result<Vec<SessionMessage>, String> {
    let mut messages = vec![];
    let mut seen = HashSet::new();
    let mut offset = 0;
    for line in data.split_inclusive(|byte| *byte == b'\n') {
        let start = offset;
        offset += line.len();
        // An incomplete JSONL tail is still being written.
        if !line.ends_with(b"\n") {
            break;
        }
        let record: Value =
            serde_json::from_slice(line).map_err(|_| "Invalid DeepSeek Harness session JSONL")?;
        // Replacement copies only alter the model-visible surface. The human
        // transcript retains append-origin messages and full tool outputs.
        if record["surfaceOp"]["op"] == "replace" {
            continue;
        }
        let kind = record["type"].as_str().unwrap_or_default();
        let (raw, pointer, role) = match kind {
            "user/message" => (&record["data"], "/data", "user"),
            "assistant/message" => (&record["data"]["message"], "/data/message", "assistant"),
            "tool/result" => (&record["data"]["message"], "/data/message", "tool"),
            _ => continue,
        };
        if let Some(id) = raw["id"].as_str() {
            if !seen.insert(id.to_string()) {
                continue;
            }
        }
        let mut message_blocks = vec![];
        let reference = |pointer: String| {
            Some(ContentRef::Jsonl {
                offset: start as u64,
                len: line.len() as u32,
                pointer,
            })
        };
        if role == "tool" {
            let text = utils::extract_text(&raw["content"]);
            message_blocks.push(blocks::tool_result_block(
                raw["toolCallId"].as_str().unwrap_or_default(),
                if raw["isError"] == true {
                    ToolStatus::Error
                } else {
                    ToolStatus::Success
                },
                &text,
                || reference(format!("{pointer}/content")),
            ));
        } else {
            for (index, part) in raw["content"].as_array().into_iter().flatten().enumerate() {
                match part["type"].as_str() {
                    Some("text") => {
                        if let Some(text) = part["text"].as_str() {
                            message_blocks.push(SessionBlock::text(text));
                        }
                    }
                    Some("thinking" | "reasoning") => {
                        let field = if part.get("text").is_some() {
                            "text"
                        } else {
                            "thinking"
                        };
                        message_blocks.push(blocks::thinking_block(
                            part[field].as_str().unwrap_or_default(),
                            None,
                            None,
                            || reference(format!("{pointer}/content/{index}/{field}")),
                        ));
                    }
                    Some("tool-call") => {
                        let arguments = blocks::parse_arguments(&part["arguments"]);
                        message_blocks.push(blocks::tool_call_block(
                            blocks::ToolSource::Generic,
                            part["id"].as_str().unwrap_or_default(),
                            part["name"].as_str().unwrap_or_default(),
                            &arguments,
                            || reference(format!("{pointer}/content/{index}/arguments")),
                        ));
                    }
                    _ => {}
                }
            }
        }
        if message_blocks.is_empty() {
            continue;
        }
        let mut message =
            SessionMessage::from_blocks(role, record["time"].as_i64(), message_blocks);
        message.injected = role == "user"
            && raw["source"]["kind"]
                .as_str()
                .is_some_and(|kind| kind != "user");
        let usage = &record["data"]["usage"];
        if role == "assistant" {
            message.meta = Some(MessageMeta {
                model: raw["source"]["model"].as_str().map(str::to_string),
                input_tokens: usage["inputTokens"].as_u64(),
                output_tokens: usage["outputTokens"].as_u64(),
                cache_read_tokens: usage["cacheReadTokens"].as_u64(),
                cache_write_tokens: usage["cacheWriteTokens"].as_u64(),
                ..Default::default()
            });
        }
        messages.push(message);
    }
    blocks::assign_turn_ids(&mut messages);
    Ok(messages)
}


