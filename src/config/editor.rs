use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::Utc;
use tempfile::Builder;
use thiserror::Error;

use crate::config::{load_and_validate, Config, ConfigError};
use crate::layout::write_atomic_file;

#[derive(Debug, Error)]
pub enum EditorError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("Failed to launch editor '{editor}': {message}")]
    Launch { editor: String, message: String },
    #[error("Editor '{editor}' exited with status {status}")]
    EditorFailed { editor: String, status: i32 },
}

#[derive(Debug)]
pub enum EditorResult {
    Saved { yaml: String, config: Box<Config> },
    Unchanged,
    ValidationFailed { yaml: String, error: ConfigError },
}

/// Resolve the user's preferred editor from `$VISUAL`, `$EDITOR`, or fall back to `vi`.
pub fn resolve_editor() -> String {
    for key in ["VISUAL", "EDITOR"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "vi".to_string()
}

/// Open `current_yaml` in `$VISUAL` -> `$EDITOR` -> `vi`, validate the result before
/// atomically committing to `path`, and never modify `path` if unchanged or invalid.
pub fn open_in_editor(path: &Path, current_yaml: &str) -> Result<EditorResult, EditorError> {
    let editor = resolve_editor();
    open_in_editor_with(path, current_yaml, &editor)
}

/// Open `current_yaml` using an explicit editor command string (supports args such as
/// `code --wait` or `/bin/sh -c '...' _`). Validates before atomically writing `path`.
pub fn open_in_editor_with(
    path: &Path,
    current_yaml: &str,
    editor: &str,
) -> Result<EditorResult, EditorError> {
    let editor = editor.trim();
    if editor.is_empty() {
        return Err(EditorError::Launch {
            editor: String::new(),
            message: "editor command is empty".to_string(),
        });
    }

    let mut temp = Builder::new()
        .prefix("vm-init-edit-")
        .suffix(".yml")
        .tempfile()
        .map_err(|source| EditorError::Io {
            path: std::env::temp_dir(),
            source,
        })?;
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o600)).map_err(|source| {
        EditorError::Io {
            path: temp.path().to_path_buf(),
            source,
        }
    })?;
    temp.write_all(current_yaml.as_bytes())
        .map_err(|source| EditorError::Io {
            path: temp.path().to_path_buf(),
            source,
        })?;
    temp.flush().map_err(|source| EditorError::Io {
        path: temp.path().to_path_buf(),
        source,
    })?;

    // Release the open write handle before launching the editor so editors that
    // lock or replace the temp file work reliably.
    let temp_path = temp.into_temp_path();
    let script = format!("{editor} \"$1\"");
    let status = Command::new("/bin/sh")
        .arg("-c")
        .arg(&script)
        .arg("vm-init-editor")
        .arg(temp_path.as_os_str())
        .status()
        .map_err(|err| EditorError::Launch {
            editor: editor.to_string(),
            message: err.to_string(),
        })?;

    if !status.success() {
        let code = status.code().unwrap_or(1);
        return Err(EditorError::EditorFailed {
            editor: editor.to_string(),
            status: code,
        });
    }

    let edited = fs::read_to_string(&temp_path).map_err(|source| EditorError::Io {
        path: temp_path.to_path_buf(),
        source,
    })?;
    drop(temp_path);

    if edited == current_yaml {
        return Ok(EditorResult::Unchanged);
    }

    match load_and_validate(&edited) {
        Ok(config) => {
            if path.is_file() {
                let ts = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
                let mut backup = PathBuf::from(format!("{}.{}.bak", path.display(), ts));
                let mut seq = 1u32;
                while backup.exists() {
                    backup = PathBuf::from(format!("{}.{}-{}.bak", path.display(), ts, seq));
                    seq += 1;
                }
                fs::copy(path, &backup).map_err(|source| EditorError::Io {
                    path: backup.clone(),
                    source,
                })?;
                let meta = fs::metadata(path).map_err(|source| EditorError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
                fs::set_permissions(&backup, meta.permissions()).map_err(|source| {
                    EditorError::Io {
                        path: backup,
                        source,
                    }
                })?;
            }
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                let parent_existed = parent.exists();
                fs::create_dir_all(parent).map_err(|source| EditorError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
                if !parent_existed {
                    fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).map_err(
                        |source| EditorError::Io {
                            path: parent.to_path_buf(),
                            source,
                        },
                    )?;
                }
            }
            write_atomic_file(path, edited.as_bytes(), 0o600).map_err(|source| {
                EditorError::Io {
                    path: path.to_path_buf(),
                    source,
                }
            })?;
            Ok(EditorResult::Saved {
                yaml: edited,
                config: Box::new(config),
            })
        }
        Err(error) => Ok(EditorResult::ValidationFailed {
            yaml: edited,
            error,
        }),
    }
}
