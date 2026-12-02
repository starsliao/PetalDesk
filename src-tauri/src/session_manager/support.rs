//! PetalDesk 侧给 cc-switch 会话管理模块提供的运行环境（路径、原子写、SQLite 兼容判断）。
//!
//! cc-switch 原本这些能力散落在 config / *_config / settings / services 等模块里；
//! 移植时集中到这一个文件，会话解析器本身保持原样。

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

pub fn get_home_dir() -> PathBuf {
    if let Some(home) = dirs::home_dir() {
        return home;
    }
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn get_claude_config_dir() -> PathBuf {
    if let Some(dir) = env_dir("CLAUDE_CONFIG_DIR") {
        return dir;
    }
    get_home_dir().join(".claude")
}

pub fn get_codex_config_dir() -> PathBuf {
    if let Some(dir) = env_dir("CODEX_HOME") {
        return dir;
    }
    get_home_dir().join(".codex")
}

pub fn get_app_config_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("PetalDesk")
        .join("ai-sessions")
}

pub fn get_gemini_dir() -> PathBuf {
    if let Some(dir) = env_dir("GEMINI_CONFIG_DIR") {
        return dir;
    }
    get_home_dir().join(".gemini")
}

pub fn get_grok_config_dir() -> PathBuf {
    if let Some(dir) = env_dir("GROK_CONFIG_DIR") {
        return dir;
    }
    get_home_dir().join(".grok")
}

pub fn get_openclaw_dir() -> PathBuf {
    if let Some(dir) = env_dir("OPENCLAW_HOME") {
        return dir;
    }
    get_home_dir().join(".openclaw")
}

pub fn get_opencode_data_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("opencode");
        }
    }
    get_home_dir()
        .join(".local")
        .join("share")
        .join("opencode")
}

pub fn get_opencode_db_path() -> PathBuf {
    if let Ok(custom) = std::env::var("OPENCODE_DB") {
        if !custom.is_empty() {
            let path = PathBuf::from(&custom);
            return if path.is_absolute() {
                path
            } else {
                get_opencode_data_dir().join(path)
            };
        }
    }
    get_opencode_data_dir().join("opencode.db")
}

pub fn get_hermes_dir() -> PathBuf {
    if let Some(dir) = env_dir("HERMES_HOME") {
        return dir;
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let text = local.to_string_lossy();
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("hermes");
            }
        }
        get_home_dir()
            .join("AppData")
            .join("Local")
            .join("hermes")
    }
    #[cfg(not(target_os = "windows"))]
    {
        get_home_dir().join(".hermes")
    }
}

pub fn agy_dir() -> PathBuf {
    get_home_dir().join(".gemini").join("antigravity-cli")
}

pub fn agy_key_profiles_root() -> PathBuf {
    get_app_config_dir().join("agy")
}

pub fn agy_resume_command(gemini_dir: Option<&Path>, conversation: &str) -> String {
    match gemini_dir {
        Some(dir) => format!(
            "agy {} --conversation={conversation}",
            shell_word(&format!("--gemini_dir={}", dir.to_string_lossy()))
        ),
        None => format!("agy --conversation={conversation}"),
    }
}

fn shell_word(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "-_./=:,@%+".contains(ch));
    if plain {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

pub fn copilot_dir() -> PathBuf {
    if let Some(dir) = env_dir("COPILOT_HOME") {
        return dir;
    }
    get_home_dir().join(".copilot")
}

pub fn copilot_session_state_dir() -> PathBuf {
    copilot_dir().join("session-state")
}

pub fn copilot_resume_command(session_id: &str) -> String {
    format!("copilot --resume={session_id}")
}

pub fn dsh_data_dir() -> PathBuf {
    if let Some(dir) = env_dir("DSH_HOME") {
        return dir;
    }
    get_home_dir().join(".dsh")
}

pub fn kimi_data_dir() -> PathBuf {
    if let Some(dir) = env_dir("KIMI_CODE_HOME") {
        return dir;
    }
    get_home_dir().join(".kimi-code")
}

pub fn mcode_data_dir() -> PathBuf {
    if let Some(dir) = env_dir("MINIMAX_DATA_DIR") {
        return dir;
    }
    if let Some(dir) = env_dir("MAVIS_DATA_DIR") {
        return dir;
    }
    get_home_dir().join(".minimax")
}

pub fn codebuddy_data_dir() -> PathBuf {
    if let Some(dir) = env_dir("CODEBUDDY_CONFIG_DIR") {
        return dir;
    }
    get_home_dir().join(".codebuddy")
}

pub fn workbuddy_data_dir() -> PathBuf {
    if let Some(dir) = env_dir("WORKBUDDY_CONFIG_DIR") {
        return dir;
    }
    get_home_dir().join(".workbuddy")
}

pub fn zcode_dir() -> PathBuf {
    if let Some(dir) = env_dir("ZCODE_HOME") {
        return dir;
    }
    get_home_dir().join(".zcode")
}

pub fn zcode_usage_db_path() -> PathBuf {
    zcode_dir().join("cli").join("db").join("db.sqlite")
}

// ─── Pi / Oh My Pi ───────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiNativeDefaults {
    #[serde(default)]
    pub default_provider: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub session_dir: Option<String>,
}

pub fn get_pi_agent_dir() -> Result<PathBuf, String> {
    if let Some(raw) = std::env::var_os("PI_CODING_AGENT_DIR") {
        let text = raw.to_string_lossy();
        if !text.trim().is_empty() {
            let path = PathBuf::from(text.trim());
            if !path.is_absolute() {
                return Err(format!(
                    "PI_CODING_AGENT_DIR must resolve to an absolute directory: {}",
                    path.display()
                ));
            }
            return Ok(path);
        }
    }
    Ok(get_home_dir().join(".pi").join("agent"))
}

pub fn read_pi_native_defaults() -> Result<PiNativeDefaults, String> {
    let path = get_pi_agent_dir()?.join("settings.json");
    if !path.exists() {
        return Ok(PiNativeDefaults::default());
    }
    let text = fs::read_to_string(&path).map_err(|error| error.to_string())?;
    // Pi 的 settings.json 是普通 JSON；带注释时按 JSON5 宽容解析失败就退回默认值。
    serde_json::from_str(&text)
        .or_else(|_| {
            let stripped = strip_json_comments(&text);
            serde_json::from_str(&stripped)
        })
        .map_err(|error| error.to_string())
}

fn strip_json_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                out.push(ch);
            }
            '/' if chars.peek() == Some(&'/') => {
                while let Some(next) = chars.next() {
                    if next == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut previous = ' ';
                while let Some(next) = chars.next() {
                    if previous == '*' && next == '/' {
                        break;
                    }
                    previous = next;
                }
            }
            _ => out.push(ch),
        }
    }
    out
}

pub fn omp_active_profile() -> Result<Option<String>, String> {
    let raw = std::env::var_os("OMP_PROFILE")
        .or_else(|| std::env::var_os("PI_PROFILE"))
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    let name = raw.trim();
    if name.is_empty() || name == "default" {
        return Ok(None);
    }
    if name.starts_with('.') || name.contains('/') || name.contains('\\') {
        return Err(format!("Invalid Oh My Pi profile: {name}"));
    }
    Ok(Some(name.to_string()))
}

pub fn omp_native_agent_dir() -> Result<PathBuf, String> {
    let profile = omp_active_profile()?;
    let config_dir = std::env::var("PI_CONFIG_DIR")
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| ".omp".to_string());
    let root = get_home_dir().join(config_dir.trim_start_matches(std::path::MAIN_SEPARATOR));
    if let Some(profile) = profile {
        return Ok(root.join("profiles").join(profile).join("agent"));
    }
    if let Some(agent) = std::env::var_os("PI_CODING_AGENT_DIR") {
        let agent = PathBuf::from(agent);
        if !agent.as_os_str().is_empty() {
            return if agent.is_absolute() {
                Ok(agent)
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(agent))
                    .map_err(|error| error.to_string())
            };
        }
    }
    Ok(root.join("agent"))
}

pub fn omp_agent_dir() -> Result<PathBuf, String> {
    omp_native_agent_dir()
}

pub fn omp_data_dir() -> Result<PathBuf, String> {
    let agent = omp_agent_dir()?;
    if let Some(profile) = omp_active_profile()? {
        let default_agent = get_home_dir().join(".omp").join("agent");
        if agent == default_agent {
            if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
                if !xdg.is_empty() {
                    let root = PathBuf::from(xdg)
                        .join("omp")
                        .join("profiles")
                        .join(&profile);
                    if root.exists() {
                        return Ok(root);
                    }
                }
            }
        }
    }
    Ok(agent)
}

// ─── 文件写入 ─────────────────────────────────────────────────────────────

pub fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let mut tmp = path.to_path_buf();
    let name = path
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    tmp.set_file_name(format!(".{name}.tmp-{}", std::process::id()));
    fs::write(&tmp, data).map_err(|error| error.to_string())?;
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&tmp);
            Err(error.to_string())
        }
    }
}

pub fn atomic_write_private(path: &Path, data: &[u8]) -> Result<(), String> {
    atomic_write(path, data)
}

pub fn write_json_file<T: serde::Serialize>(path: &Path, data: &T) -> Result<(), String> {
    let value = serde_json::to_value(data).map_err(|error| error.to_string())?;
    let sorted = sort_json_keys(&value);
    let json = serde_json::to_string_pretty(&sorted).map_err(|error| error.to_string())?;
    atomic_write(path, json.as_bytes())
}

fn sort_json_keys(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<_> = map.keys().collect();
            keys.sort();
            let mut sorted = serde_json::Map::new();
            for key in keys {
                sorted.insert(key.clone(), sort_json_keys(&map[key]));
            }
            serde_json::Value::Object(sorted)
        }
        serde_json::Value::Array(values) => {
            serde_json::Value::Array(values.iter().map(sort_json_keys).collect())
        }
        other => other.clone(),
    }
}

/// SQLite 在临时目录下能否正常加锁。PetalDesk 的索引只放在应用数据目录，
/// 这里返回 false（表示「支持」），保留原调用点的语义。
pub fn sqlite_unsupported_in_temp_dir() -> bool {
    false
}

/// 是否 WSL 网络路径（`\\wsl$\...` / `\\wsl.localhost\...`）。
pub fn is_wsl_path(path: &Path) -> bool {
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        match prefix.kind() {
            std::path::Prefix::UNC(server, _) | std::path::Prefix::VerbatimUNC(server, _) => {
                let server = server.to_string_lossy();
                server.eq_ignore_ascii_case("wsl$")
                    || server.eq_ignore_ascii_case("wsl.localhost")
            }
            _ => false,
        }
    } else {
        false
    }
}

/// 会话正文搜索开关。PetalDesk 默认开启；前端的开关只决定是否发起查询/同步。
pub struct SessionSettings {
    pub session_content_search_enabled: bool,
}

pub fn get_settings() -> SessionSettings {
    SessionSettings {
        session_content_search_enabled: true,
    }
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(|value| value.to_string_lossy().trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// 供 `std::io::Read` 兼容的空实现占位（部分 provider 解析器需要按字节读取）。
pub fn open_file(path: &Path) -> io::Result<fs::File> {
    fs::File::open(path)
}



pub fn read_codex_config_text() -> Option<String> {
    let path = get_codex_config_dir().join("config.toml");
    std::fs::read_to_string(path).ok()
}


