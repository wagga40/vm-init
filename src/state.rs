use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::config::ModuleId;
use crate::layout::write_atomic_file;

#[derive(Debug, Error)]
pub enum StateError {
    #[error("Invalid state entry: {0}")]
    InvalidEntry(String),
    #[error("No saved run to retry")]
    NoSavedRun,
    #[error("The last run has no failed modules")]
    NoFailedModules,
    #[error("The saved configuration is missing: {0}")]
    MissingSavedConfig(PathBuf),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSnapshot {
    pub run_id: String,
    pub config_path: PathBuf,
    pub config_sha256: String,
    pub previous_config: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedRun {
    pub config_path: PathBuf,
    pub failed_modules: Vec<ModuleId>,
    pub force: bool,
    pub restore_config: bool,
    pub accept_drift: bool,
    pub no_upgrade: bool,
    pub purge: bool,
    pub cli_users_explicit: bool,
}

#[derive(Debug, Clone)]
pub struct StateStore {
    path: PathBuf,
}

impl StateStore {
    pub fn open(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn state_dir(&self) -> &Path {
        self.path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    }

    pub fn get(&self, key: &str) -> Option<String> {
        let content = fs::read_to_string(&self.path).ok()?;
        let prefix = format!("{key}=");
        let mut found: Option<&str> = None;
        for line in content.lines() {
            if let Some(value) = line.strip_prefix(&prefix) {
                found = Some(value);
            }
        }
        found.filter(|v| !v.is_empty()).map(ToOwned::to_owned)
    }

    pub fn entries_with_prefix(&self, prefix: &str) -> Vec<(String, String)> {
        let Ok(content) = fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        let mut entries = BTreeMap::new();
        for line in content.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if key.starts_with(prefix) {
                if value.is_empty() {
                    entries.remove(key);
                } else {
                    entries.insert(key.to_string(), value.to_string());
                }
            }
        }
        entries.into_iter().collect()
    }

    pub fn set(&self, key: &str, value: &str) -> Result<(), StateError> {
        self.set_many(&[(key, value)])
    }

    pub fn remove(&self, key: &str) -> Result<(), StateError> {
        validate_key(key)?;
        let existing = match fs::read_to_string(&self.path) {
            Ok(content) => content,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(source) => {
                return Err(StateError::Io {
                    path: self.path.clone(),
                    source,
                });
            }
        };

        let mut output = String::new();
        let mut removed = false;
        for line in existing.lines() {
            let key_part = line.split('=').next().unwrap_or("");
            if key_part == key {
                removed = true;
            } else {
                output.push_str(line);
                output.push('\n');
            }
        }
        if !removed {
            return Ok(());
        }

        write_atomic_file(&self.path, output.as_bytes(), 0o600).map_err(|source| StateError::Io {
            path: self.path.clone(),
            source,
        })
    }

    pub fn set_many(&self, pairs: &[(&str, &str)]) -> Result<(), StateError> {
        let mut replaced = BTreeSet::new();
        for &(key, value) in pairs {
            validate_entry(key, value)?;
            replaced.insert(key);
        }

        let state_dir = self.state_dir();
        if !state_dir.exists() {
            fs::create_dir_all(state_dir).map_err(|source| StateError::Io {
                path: state_dir.to_path_buf(),
                source,
            })?;
            fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700)).map_err(
                |source| StateError::Io {
                    path: state_dir.to_path_buf(),
                    source,
                },
            )?;
        }

        let mut output = String::new();
        match fs::read_to_string(&self.path) {
            Ok(existing) => {
                for line in existing.lines() {
                    let key_part = line.split('=').next().unwrap_or("");
                    if !replaced.contains(key_part) {
                        output.push_str(line);
                        output.push('\n');
                    }
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(source) => {
                return Err(StateError::Io {
                    path: self.path.clone(),
                    source,
                });
            }
        }

        for &(key, value) in pairs {
            output.push_str(key);
            output.push('=');
            output.push_str(value);
            output.push('\n');
        }

        write_atomic_file(&self.path, output.as_bytes(), 0o600).map_err(|source| StateError::Io {
            path: self.path.clone(),
            source,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_run_context(
        &self,
        run_id: &str,
        config_json: &serde_json::Value,
        users: &[String],
        pending_modules: &[ModuleId],
        force: bool,
        restore_config: bool,
        accept_drift: bool,
        no_upgrade: bool,
        purge: bool,
        cli_users_explicit: bool,
    ) -> Result<RunSnapshot, StateError> {
        validate_run_id(run_id)?;
        let previous_config = self.get("last.config").map(PathBuf::from);
        let runs_dir = self.state_dir().join("runs");
        let run_dir = runs_dir.join(run_id);

        fs::create_dir_all(&run_dir).map_err(|source| StateError::Io {
            path: run_dir.clone(),
            source,
        })?;
        fs::set_permissions(&runs_dir, fs::Permissions::from_mode(0o700)).map_err(|source| {
            StateError::Io {
                path: runs_dir.clone(),
                source,
            }
        })?;
        fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700)).map_err(|source| {
            StateError::Io {
                path: run_dir.clone(),
                source,
            }
        })?;

        let mut snapshot_value = config_json.clone();
        let Some(obj) = snapshot_value.as_object_mut() else {
            return Err(StateError::InvalidEntry(
                "config snapshot must be a JSON object".to_string(),
            ));
        };
        obj.insert("users".to_string(), serde_json::json!(users));

        let mut encoded = serde_json::to_vec(&snapshot_value)?;
        encoded.push(b'\n');

        let config_path = run_dir.join("config.json");
        write_atomic_file(&config_path, &encoded, 0o600).map_err(|source| StateError::Io {
            path: config_path.clone(),
            source,
        })?;

        let mut hasher = Sha256::new();
        hasher.update(&encoded);
        let config_sha256 = hex::encode(hasher.finalize());

        let failed_csv = pending_modules
            .iter()
            .map(|m| m.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let config_str = config_path.to_string_lossy().into_owned();
        let force_str = if force { "1" } else { "0" };
        let restore_str = if restore_config { "1" } else { "0" };
        let accept_drift_str = if accept_drift { "1" } else { "0" };
        let no_upgrade_str = if no_upgrade { "1" } else { "0" };
        let purge_str = if purge { "1" } else { "0" };
        let cli_users_explicit_str = if cli_users_explicit { "1" } else { "0" };

        self.set_many(&[
            ("last.run", run_id),
            ("last.config", &config_str),
            ("last.failed", &failed_csv),
            ("last.force", force_str),
            ("last.restore_config", restore_str),
            ("last.accept_drift", accept_drift_str),
            ("last.no_upgrade", no_upgrade_str),
            ("last.purge", purge_str),
            ("last.cli_users_explicit", cli_users_explicit_str),
        ])?;

        Ok(RunSnapshot {
            run_id: run_id.to_string(),
            config_path,
            config_sha256,
            previous_config,
        })
    }

    pub fn load_failed_run(&self) -> Result<FailedRun, StateError> {
        let config_raw = self.get("last.config").ok_or(StateError::NoSavedRun)?;
        let failed_raw = self.get("last.failed").ok_or(StateError::NoFailedModules)?;
        let config_path = PathBuf::from(config_raw);
        if !config_path.is_file() {
            return Err(StateError::MissingSavedConfig(config_path));
        }

        let mut failed_modules = Vec::new();
        for item in failed_raw.split(',') {
            if item.is_empty() {
                continue;
            }
            let module = ModuleId::from_str(item)
                .map_err(|_| StateError::InvalidEntry(format!("unknown module '{item}'")))?;
            failed_modules.push(module);
        }
        if failed_modules.is_empty() {
            return Err(StateError::NoFailedModules);
        }

        Ok(FailedRun {
            config_path,
            failed_modules,
            force: self.get("last.force").as_deref() == Some("1"),
            restore_config: self.get("last.restore_config").as_deref() == Some("1"),
            accept_drift: self.get("last.accept_drift").as_deref() == Some("1"),
            no_upgrade: self.get("last.no_upgrade").as_deref() == Some("1"),
            purge: self.get("last.purge").as_deref() == Some("1"),
            cli_users_explicit: self.get("last.cli_users_explicit").as_deref() == Some("1"),
        })
    }
}

fn validate_key(key: &str) -> Result<(), StateError> {
    if key.is_empty()
        || key
            .chars()
            .any(|c| c == ' ' || c == '=' || c == '\n' || c == '\r' || c == '\0')
    {
        return Err(StateError::InvalidEntry(format!("invalid key '{key}'")));
    }
    Ok(())
}

fn validate_entry(key: &str, value: &str) -> Result<(), StateError> {
    validate_key(key)?;
    if value.contains('\n') || value.contains('\r') || value.contains('\0') {
        return Err(StateError::InvalidEntry(format!(
            "value for '{key}' contains forbidden control characters"
        )));
    }
    Ok(())
}

fn validate_run_id(run_id: &str) -> Result<(), StateError> {
    if run_id.is_empty()
        || run_id == "."
        || run_id == ".."
        || run_id
            .chars()
            .any(|c| c == '/' || c == '\\' || c == '\0' || c == '\n' || c == '\r')
    {
        return Err(StateError::InvalidEntry(format!(
            "invalid run id '{run_id}'"
        )));
    }
    Ok(())
}
