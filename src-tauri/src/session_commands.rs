//! AI 会话工具的 Tauri 命令：从 cc-switch 的 commands/session_manager.rs 移植，
//! 去掉与 cc-switch 自身账号/代理/供应商系统相关的耦合。

#![allow(non_snake_case)]

use serde::Serialize;
use tauri::ipc::{Channel, InvokeResponseBody, IpcResponse, Response};
use tauri::Emitter;
use tauri_plugin_dialog::DialogExt;

use crate::session_manager;
use crate::session_manager::cache::chunk_ranges;
use crate::session_manager::content::{self, BlockContent};
use crate::session_manager::model::{ContentRef, ImageRef, TranscriptChunk};

#[tauri::command]
pub async fn list_sessions() -> Result<Vec<session_manager::SessionMeta>, String> {
    let sessions = tauri::async_runtime::spawn_blocking(session_manager::scan_sessions)
        .await
        .map_err(|e| format!("Failed to scan sessions: {e}"))?;
    Ok(sessions)
}

/// 在后台把会话正文索引同步到当前会话列表；进度通过 `session-index-status` 事件推送。
#[tauri::command]
pub async fn sync_session_index<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
) -> Result<session_manager::search::IndexStatus, String> {
    Ok(session_manager::search::start_sync(move |status| {
        let _ = app.emit("session-index-status", status);
    }))
}

#[tauri::command]
pub fn cancel_session_content_search(requestId: String) {
    session_manager::search::cancel_search(&requestId);
}

/// 在消息正文里搜索，按会话聚合；`providerIds` 为空时不按应用过滤
#[tauri::command]
pub async fn search_session_content(
    query: String,
    providerIds: Option<Vec<String>>,
    limit: Option<usize>,
    requestId: Option<String>,
) -> Result<session_manager::search::ContentSearchResult, String> {
    let request = session_manager::search::begin_search(
        requestId.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
    );
    tauri::async_runtime::spawn_blocking(move || {
        session_manager::search::search(
            &query,
            providerIds,
            limit.unwrap_or(session_manager::search::DEFAULT_LIMIT),
            request,
        )
    })
    .await
    .map_err(|e| format!("Failed to search session content: {e}"))?
}

/// 删除会话正文索引文件（关闭「搜索消息正文」时调用）
#[tauri::command]
pub async fn clear_session_index() -> Result<bool, String> {
    tauri::async_runtime::spawn_blocking(session_manager::search::clear)
        .await
        .map_err(|e| format!("Failed to clear session index: {e}"))??;
    Ok(true)
}

/// 一次性返回全部消息（兼容旧前端；「复制整段」等一次性场景也用它）。走解析缓存。
#[tauri::command]
pub async fn get_session_messages(
    providerId: String,
    sourcePath: String,
) -> Result<InvokeResponseBody, String> {
    tauri::async_runtime::spawn_blocking(move || {
        session_manager::load_transcript(&providerId, &sourcePath).and_then(|loaded| {
            (&loaded.transcript.messages)
                .body()
                .map_err(|e| e.to_string())
        })
    })
    .await
    .map_err(|e| format!("Failed to load session messages: {e}"))?
}

/// 分块流式读取会话：依次发送 `Header` → 若干 `Messages` → `Done`。
#[tauri::command]
pub async fn stream_session_messages(
    providerId: String,
    sourcePath: String,
    onChunk: Channel,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let send = |chunk: TranscriptChunk<'_>| {
            let body = chunk
                .body()
                .map_err(|e| format!("Failed to serialize session chunk: {e}"))?;
            onChunk
                .send(body)
                .map_err(|e| format!("Failed to send session chunk: {e}"))
        };
        let loaded = match session_manager::load_transcript(&providerId, &sourcePath) {
            Ok(loaded) => loaded,
            Err(message) => {
                let _ = send(TranscriptChunk::Error { message: &message });
                return Err(message);
            }
        };
        let transcript = loaded.transcript;

        send(TranscriptChunk::Header {
            total: transcript.messages.len(),
            turns: &transcript.turns,
            cached: loaded.cached,
            parse_ms: loaded.parse_ms,
        })?;
        for (start, end) in chunk_ranges(&transcript.message_bytes) {
            send(TranscriptChunk::Messages {
                start,
                messages: &transcript.messages[start..end],
            })?;
        }
        send(TranscriptChunk::Done {
            payload_bytes: transcript.approx_bytes as u64,
        })
    })
    .await
    .map_err(|e| format!("Failed to stream session messages: {e}"))?
}

/// 按 [`ContentRef`] 取工具输出 / 参数 / 思考 / diff 全文，按字符分页。
#[tauri::command]
pub async fn get_session_block_content(
    providerId: String,
    sourcePath: String,
    contentRef: ContentRef,
    offset: Option<u32>,
    limit: Option<u32>,
) -> Result<BlockContent, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let source = content::validate_source(&providerId, &sourcePath)?;
        let full = content::resolve_content_ref(&source, &contentRef)?;
        Ok(content::paginate(&full, offset, limit))
    })
    .await
    .map_err(|e| format!("Failed to load block content: {e}"))?
}

/// 读取会话图片的原始字节；前端按 `ImageRef.mediaType` 生成 Blob URL。
#[tauri::command]
pub async fn get_session_image(
    providerId: String,
    sourcePath: String,
    image: ImageRef,
) -> Result<Response, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let source = content::validate_source(&providerId, &sourcePath)?;
        content::load_image(&source, &image).map(Response::new)
    })
    .await
    .map_err(|e| format!("Failed to load session image: {e}"))?
}

/// 在文件管理器中显示某个已存在的文件或目录。
#[tauri::command]
pub async fn reveal_session_path(path: String) -> Result<bool, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = content::resolve_reveal_path(&path)?;
        tauri_plugin_opener::reveal_item_in_dir(&path)
            .map_err(|_| "无法在文件管理器中显示该路径".to_string())?;
        Ok(true)
    })
    .await
    .map_err(|e| format!("Failed to reveal path: {e}"))?
}

/// 在用户选定的终端里恢复一个会话（macOS 支持一键恢复，其它平台前端只显示复制命令）。
#[tauri::command]
pub async fn launch_session_terminal(
    command: String,
    cwd: Option<String>,
    custom_config: Option<String>,
) -> Result<bool, String> {
    tauri::async_runtime::spawn_blocking(move || {
        session_manager::terminal::launch_terminal(
            "terminal",
            &command,
            cwd.as_deref(),
            custom_config.as_deref(),
        )
    })
    .await
    .map_err(|e| format!("Failed to launch terminal: {e}"))??;
    Ok(true)
}

#[tauri::command]
pub async fn delete_session(
    providerId: String,
    sessionId: String,
    sourcePath: String,
) -> Result<bool, String> {
    let provider_id = providerId.clone();
    let session_id = sessionId.clone();
    let source_path = sourcePath.clone();

    tauri::async_runtime::spawn_blocking(move || {
        session_manager::delete_session(&provider_id, &session_id, &source_path)
    })
    .await
    .map_err(|e| format!("Failed to delete session: {e}"))?
}

#[tauri::command]
pub async fn delete_sessions(
    items: Vec<session_manager::DeleteSessionRequest>,
) -> Result<Vec<session_manager::DeleteSessionOutcome>, String> {
    tauri::async_runtime::spawn_blocking(move || session_manager::delete_sessions(&items))
        .await
        .map_err(|e| format!("Failed to delete sessions: {e}"))
}

/// 把会话导出为 Markdown 文件：由后端弹出保存对话框并写入。
#[tauri::command]
pub async fn export_session_markdown<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    defaultName: String,
    content: String,
) -> Result<Option<String>, String> {
    let picked = tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .add_filter("Markdown", &["md"])
            .set_file_name(&defaultName)
            .blocking_save_file()
    })
    .await
    .map_err(|e| format!("打开保存对话框失败: {e}"))?;

    let Some(picked) = picked else {
        return Ok(None);
    };
    let path = picked
        .into_path()
        .map_err(|e| format!("无效的保存路径: {e}"))?;
    std::fs::write(&path, content).map_err(|e| format!("写入文件失败: {e}"))?;
    Ok(Some(path.to_string_lossy().into_owned()))
}

/// Pi 的会话目录探测：PetalDesk 不复刻 cc-switch 的 Pi 目录覆盖，固定为可用。
#[tauri::command]
pub async fn get_pi_session_discovery() -> Result<PiSessionDiscovery, String> {
    Ok(PiSessionDiscovery::Available)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase", tag = "status")]
pub enum PiSessionDiscovery {
    Available,
    RequiresProjectContext { configured_path: String },
    Unavailable { reason: String },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUsageSummary {
    pub total_requests: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cache_read_tokens: u64,
    pub total_cache_creation_tokens: u64,
    pub real_total_tokens: u64,
    pub total_cost: f64,
}

/// 会话用量汇总：直接从解析后的 messages.meta 汇总，避免再引入 cc-switch
/// 的用量数据库（那套依赖它自己的账号/供应商体系）。
#[tauri::command]
pub async fn get_session_usage(
    providerId: String,
    sourcePath: Option<String>,
    sessionId: String,
) -> Result<SessionUsageSummary, String> {
    let source_path = match sourcePath {
        Some(path) => path,
        None => {
            let sessions = tauri::async_runtime::spawn_blocking(session_manager::scan_sessions)
                .await
                .map_err(|e| format!("Failed to scan sessions: {e}"))?;
            sessions
                .into_iter()
                .find(|session| session.session_id == sessionId && session.provider_id == providerId)
                .and_then(|session| session.source_path)
                .ok_or_else(|| format!("Session not found: {sessionId}"))?
        }
    };

    tauri::async_runtime::spawn_blocking(move || {
        let loaded = session_manager::load_transcript(&providerId, &source_path)?;
        let mut summary = SessionUsageSummary {
            total_requests: 0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_cache_read_tokens: 0,
            total_cache_creation_tokens: 0,
            real_total_tokens: 0,
            total_cost: 0.0,
        };
        for message in &loaded.transcript.messages {
            let Some(meta) = message.meta.as_ref() else {
                continue;
            };
            let input = meta.input_tokens.unwrap_or(0);
            let output = meta.output_tokens.unwrap_or(0);
            let cache_read = meta.cache_read_tokens.unwrap_or(0);
            let cache_write = meta.cache_write_tokens.unwrap_or(0);
            if input == 0 && output == 0 && cache_read == 0 && cache_write == 0 {
                continue;
            }
            summary.total_requests += 1;
            summary.total_input_tokens += input;
            summary.total_output_tokens += output;
            summary.total_cache_read_tokens += cache_read;
            summary.total_cache_creation_tokens += cache_write;
            summary.real_total_tokens += input + output + cache_read + cache_write;
            summary.total_cost += meta.cost_usd.unwrap_or(0.0);
        }
        Ok(summary)
    })
    .await
    .map_err(|e| format!("Failed to load session usage: {e}"))?
}

/// 复制文本到系统剪贴板。cc-switch 的 clipboard.ts 会先调用这个命令。
#[tauri::command]
pub fn copy_text_to_clipboard(text: String) -> Result<(), String> {
    let mut clipboard =
        arboard::Clipboard::new().map_err(|error| format!("无法访问剪贴板: {error}"))?;
    clipboard
        .set_text(text)
        .map_err(|error| format!("写入剪贴板失败: {error}"))
}
