//! Codex rollout 文件的两种形态：`rollout-*.jsonl` 与压缩后的 `rollout-*.jsonl.zst`。
//!
//! Codex 的 `[features] local_thread_store_compression`（以及不受该开关控制的
//! app-server `rollout/compress`）会把 7 天没动过的 rollout 压成同名 `.jsonl.zst`
//! （单帧 zstd、保留 mtime）并删掉原文件；在压缩过的会话上继续对话时，Codex
//! 先解压回 `.jsonl` 再追加。会话管理、用量导入、历史分桶迁移都经这里读写，
//! 两种形态对它们透明。

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use crate::session_manager::support::atomic_write;

const COMPRESSED_SUFFIX: &str = ".zst";
const PLAIN_SUFFIX: &str = ".jsonl";
const READER_CAPACITY: usize = 1 << 20;
/// 与 Codex 压缩时用的级别无关，只用于 CC Switch 原地改写压缩文件（历史分桶迁移）。
const WRITE_LEVEL: i32 = 3;

fn file_name(path: &Path) -> Option<&str> {
    path.file_name().and_then(|name| name.to_str())
}

/// 是否为压缩形态（`*.jsonl.zst`）。
pub fn is_compressed(path: &Path) -> bool {
    file_name(path).is_some_and(|name| {
        name.strip_suffix(COMPRESSED_SUFFIX)
            .is_some_and(|plain| plain.ends_with(PLAIN_SUFFIX))
    })
}

/// 是否为 rollout 文件（`*.jsonl` 或 `*.jsonl.zst`），只看扩展名。
pub fn is_rollout_file(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") || is_compressed(path)
}

/// 去掉 `.zst` 后的普通形态路径；普通路径原样返回。
pub fn logical_path(path: &Path) -> PathBuf {
    match file_name(path)
        .filter(|_| is_compressed(path))
        .and_then(|name| name.strip_suffix(COMPRESSED_SUFFIX))
    {
        Some(plain) => path.with_file_name(plain),
        None => path.to_path_buf(),
    }
}

/// 另一种形态的路径：`x.jsonl` ↔ `x.jsonl.zst`。不是 rollout 文件时返回 `None`。
pub fn sibling(path: &Path) -> Option<PathBuf> {
    if is_compressed(path) {
        return Some(logical_path(path));
    }
    if !is_rollout_file(path) {
        return None;
    }
    let name = file_name(path)?;
    Some(path.with_file_name(format!("{name}{COMPRESSED_SUFFIX}")))
}

/// 按行读取，压缩文件透明解压。
pub fn open_reader(path: &Path) -> io::Result<Box<dyn BufRead + Send>> {
    reader_from_file(path, File::open(path)?)
}

/// 同 [`open_reader`]，用调用方已打开的文件（调用方还要从同一句柄取元数据时用）。
pub fn reader_from_file(path: &Path, file: File) -> io::Result<Box<dyn BufRead + Send>> {
    if is_compressed(path) {
        let decoder = zstd::stream::read::Decoder::new(file)?;
        Ok(Box::new(BufReader::with_capacity(READER_CAPACITY, decoder)))
    } else {
        Ok(Box::new(BufReader::with_capacity(READER_CAPACITY, file)))
    }
}

/// 读出全文（UTF-8），压缩文件先解压。
pub fn read_to_string(path: &Path) -> io::Result<String> {
    if !is_compressed(path) {
        return std::fs::read_to_string(path);
    }
    let mut text = String::new();
    open_reader(path)?.read_to_string(&mut text)?;
    Ok(text)
}

/// 原子写回；压缩路径先编码成 zstd，保持文件原有形态。
///
/// 两种形态都保留原 mtime：`codex resume` 按 mtime 排序，会话列表里压缩会话的最后活跃
/// 时间也取 mtime（Codex 压缩时也保留了它），改写元数据不该让老会话显示成刚刚活跃。
pub fn write_rollout(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let modified = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok();
    if is_compressed(path) {
        let encoded = zstd::stream::encode_all(bytes, WRITE_LEVEL)
            .map_err(|error| error.to_string())?;
        atomic_write(path, &encoded)?;
    } else {
        atomic_write(path, bytes)?;
    }
    if let Some(modified) = modified {
        // Unix 设时间只看属主，只读打开就够（文件本身可能只读）；Windows 要可写句柄。
        // 内容已经写好，时间戳只影响排序：恢复失败不该让整次迁移中断
        let file = if cfg!(windows) {
            File::options().write(true).open(path)
        } else {
            File::open(path)
        };
        let times = std::fs::FileTimes::new().set_modified(modified);
        if let Err(error) = file.and_then(|file| file.set_times(times)) {
            log::warn!("Failed to restore mtime of {}: {error}", path.display());
        }
    }
    Ok(())
}

/// 逻辑文件名（去掉 `.zst`）。`path` 可以是任意平台的路径字符串（游标里存的原样）。
pub fn logical_file_name(path: &str) -> &str {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.strip_suffix(COMPRESSED_SUFFIX) {
        Some(plain) if plain.ends_with(PLAIN_SUFFIX) => plain,
        _ => name,
    }
}

/// 同一逻辑名的两种形态同时存在时（压缩或解压的瞬间）只留普通形态：
/// 它是 Codex 正在写的那份，内容不少于压缩那份。保持原有顺序。
pub fn dedupe_siblings(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let plain: HashSet<PathBuf> = paths
        .iter()
        .filter(|path| !is_compressed(path))
        .cloned()
        .collect();
    paths
        .into_iter()
        .filter(|path| !is_compressed(path) || !plain.contains(&logical_path(path)))
        .collect()
}




