//! Oh My Pi 会话：格式沿用 Pi（会话树、活动分支、转录块），差异见 `pi::Dialect`。

use super::pi::{self, Dialect, SessionLayout, SessionRootResolution};
use crate::session_manager::{SessionMessage, SessionMeta};
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const OMP: Dialect = Dialect {
    provider_id: "omp",
    label: "Oh My Pi",
    resolve_root: resolve_session_root,
    resume_command,
    title_slot: true,
    model_selector: true,
};

/// omp 与 Pi 共用 `PI_CODING_AGENT_SESSION_DIR`（上游行为）；未设置时按 profile 放在数据目录下。
fn resolve_session_root() -> SessionRootResolution {
    if let Some(raw) = std::env::var_os("PI_CODING_AGENT_SESSION_DIR").filter(|raw| !raw.is_empty())
    {
        let root = PathBuf::from(&raw);
        return if root.is_absolute() {
            SessionRootResolution::Available {
                root,
                layout: SessionLayout::Flat,
            }
        } else {
            SessionRootResolution::RequiresProjectContext {
                configured_path: raw.to_string_lossy().into_owned(),
            }
        };
    }
    match crate::session_manager::support::omp_data_dir() {
        Ok(dir) => SessionRootResolution::Available {
            root: dir.join("sessions"),
            layout: SessionLayout::ProjectDirectories,
        },
        Err(error) => SessionRootResolution::Unavailable {
            reason: error.to_string(),
        },
    }
}

pub fn session_roots() -> Vec<PathBuf> {
    pi::session_roots_for(&OMP)
}

pub fn scan_sessions() -> Vec<SessionMeta> {
    pi::scan_sessions_for(&OMP)
}

pub(crate) fn scan_sessions_with_status(status: &mut super::utils::ScanStatus) -> Vec<SessionMeta> {
    pi::scan_sessions_for_with_status(&OMP, status)
}

pub fn load_messages(path: &Path) -> Result<Vec<SessionMessage>, String> {
    pi::load_messages_for(&OMP, path)
}

fn resume_command(source: &str) -> Result<String, String> {
    let agent = crate::session_manager::support::omp_agent_dir().map_err(|error| error.to_string())?;
    let native_agent =
        crate::session_manager::support::omp_native_agent_dir().map_err(|error| error.to_string())?;
    let profile = if agent == native_agent {
        crate::session_manager::support::omp_active_profile().map_err(|error| error.to_string())?
    } else {
        None
    };
    let profile = profile.as_deref().unwrap_or("default");
    let mut variables: Vec<(&str, std::borrow::Cow<str>)> = vec![
        ("OMP_PROFILE", profile.into()),
        ("PI_PROFILE", profile.into()),
        ("PI_CODING_AGENT_DIR", agent.to_string_lossy()),
    ];
    // Clear GUI-unset directory variables too: inheriting the terminal's
    // profile/XDG paths would select different native state.
    for variable in [
        "PI_CONFIG_DIR",
        "PI_CODING_AGENT_SESSION_DIR",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
    ] {
        let value = std::env::var(variable).unwrap_or_default();
        variables.push((variable, value.into()));
    }
    // One-click terminal launch is macOS/POSIX only; elsewhere the command is pasted
    // into the user's shell. `VAR=value cmd` prefix assignments are POSIX-only syntax,
    // so Windows targets PowerShell instead (the Windows Terminal default): single-
    // quoted `$env:NAME='value'` assignments keep `\` and the verbatim `\\?\` prefix
    // literal, with a lone `'` escaped by doubling.
    #[cfg(windows)]
    {
        let assignments = variables
            .iter()
            .map(|(name, value)| format!("$env:{name}='{}'", value.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join("; ");
        Ok(format!(
            "{assignments}; omp --resume '{}'",
            source.replace('\'', "''")
        ))
    }
    #[cfg(not(windows))]
    {
        use crate::session_manager::terminal::shell_escape;
        let assignments = variables
            .iter()
            .map(|(name, value)| format!("{name}={}", shell_escape(value)))
            .collect::<Vec<_>>()
            .join(" ");
        Ok(format!(
            "{assignments} omp --resume {}",
            shell_escape(source)
        ))
    }
}

/// 删会话文件后，再清掉同名的产物目录（子代理会话、草稿）和它自己的 `.bak` 备份。
/// 产物是符号链接时只删链接本身，不碰它指向的目录。
pub fn delete_session(root: &Path, path: &Path, session_id: &str) -> Result<bool, String> {
    let source = path
        .canonicalize()
        .map_err(|error| format!("Failed to resolve Oh My Pi session: {error}"))?;
    pi::delete_session_for(&OMP, root, &source, session_id)?;
    let artifacts = source.with_extension("");
    match fs::symlink_metadata(&artifacts) {
        Ok(metadata) => {
            let result = if metadata.is_dir() {
                fs::remove_dir_all(&artifacts)
            } else {
                fs::remove_file(&artifacts)
            };
            result.map_err(|error| {
                format!("Oh My Pi session deleted but artifact cleanup failed: {error}")
            })?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Failed to inspect Oh My Pi artifacts: {error}")),
    }
    let prefix = format!(
        "{}.",
        source
            .file_name()
            .expect("validated session file")
            .to_string_lossy()
    );
    let parent = source.parent().expect("validated session parent");
    for entry in fs::read_dir(parent).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix)
            && name.ends_with(".bak")
            && entry.file_type().is_ok_and(|kind| !kind.is_dir())
        {
            if let Err(error) = fs::remove_file(entry.path()) {
                log::warn!(
                    "Failed to remove Oh My Pi session backup {}: {error}",
                    entry.path().display()
                );
            }
        }
    }
    Ok(true)
}


