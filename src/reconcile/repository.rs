use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde::Serialize;
use tempfile::tempdir;

use crate::config::ModuleId;
use crate::events::LogLevel;
use crate::layout::write_atomic_file;
use crate::reconcile::diff::{diff_file_content, observe_path_for_diff, DriftDetails, DriftField};
use crate::reconcile::file::file_value;
use crate::reconcile::{
    backup_entry, backup_path, CmdExec, ReconcileAction, ReconcileError, Reconciler, ResourceState,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepositoryMode {
    Apply,
    Inspect,
}

#[derive(Debug, Clone, Copy)]
pub struct RepositorySpec<'a> {
    pub module: ModuleId,
    pub list_path: &'a Path,
    pub keyring_path: &'a Path,
    pub key_url: &'a str,
    pub source_line: &'a str,
    pub legacy: bool,
    pub mode: RepositoryMode,
}

#[derive(Debug, Clone, Copy)]
pub struct RepositoryRemoveSpec<'a> {
    pub module: ModuleId,
    pub list_path: &'a Path,
    pub keyring_path: &'a Path,
    pub legacy: bool,
    pub mode: RepositoryMode,
}

// Field order (`key` then `source`) matches `jq -cnS '{source,key}'`.
#[derive(Serialize)]
struct CanonicalRepository<'a> {
    key: &'a str,
    source: &'a str,
}

pub fn reconcile_repository(
    reconciler: &mut Reconciler,
    cmd: &dyn CmdExec,
    spec: &RepositorySpec<'_>,
) -> Result<ReconcileAction, ReconcileError> {
    let identity = format!("{}.repository", spec.module.as_str());
    if !cmd.is_installed("gpg") {
        reconciler.report(
            spec.module,
            &identity,
            None,
            ResourceState::Unknown,
            spec.source_line,
            "unknown",
            "gpg required to inspect repository keyring",
            false,
        );
        reconciler.emit_log(
            Some(spec.module),
            LogLevel::Warn,
            format!(
                "{}: gpg is required to inspect the repository keyring",
                spec.module.as_str()
            ),
        );
        return if spec.mode == RepositoryMode::Inspect {
            Ok(ReconcileAction::Unknown)
        } else {
            Err(ReconcileError::MissingCommand("gpg".to_string()))
        };
    }

    let source_actual = normalize_source_file(spec.list_path)?;
    let mut actual_key = file_value(spec.keyring_path)?;
    if actual_key != "absent" && !key_valid(cmd, spec.keyring_path)? {
        actual_key = "invalid".to_string();
    }

    let observed = canonical_repo_json(&source_actual, &actual_key)?;
    let saved = match reconciler.load_baseline(&identity) {
        Ok(baseline) => baseline,
        Err(err) => {
            report_unknown_baseline(
                reconciler,
                spec.module,
                &identity,
                spec.source_line,
                &observed,
            );
            return Err(err);
        }
    };
    let mut wanted_key = if let Some(baseline) = saved {
        let parsed: serde_json::Value = match serde_json::from_str(&baseline.desired) {
            Ok(value) => value,
            Err(err) => {
                report_unknown_baseline(
                    reconciler,
                    spec.module,
                    &identity,
                    spec.source_line,
                    &observed,
                );
                return Err(ReconcileError::InvalidBaseline {
                    key: identity,
                    message: err.to_string(),
                });
            }
        };
        let Some(key) = parsed.get("key").and_then(serde_json::Value::as_str) else {
            report_unknown_baseline(
                reconciler,
                spec.module,
                &identity,
                spec.source_line,
                &observed,
            );
            return Err(ReconcileError::InvalidBaseline {
                key: identity,
                message: "baseline desired JSON missing string field 'key'".to_string(),
            });
        };
        key.to_string()
    } else if actual_key == "absent" || actual_key == "invalid" {
        "valid upstream key".to_string()
    } else {
        actual_key.clone()
    };

    let mut desired = canonical_repo_json(spec.source_line, &wanted_key)?;
    let mut details = DriftDetails::default();
    if desired != observed {
        if actual_key != wanted_key {
            details.fields.push(DriftField {
                name: "signing_keyring".to_string(),
                expected: format_keyring_status(spec.keyring_path, &wanted_key),
                observed: format_keyring_status(spec.keyring_path, &actual_key),
            });
        }
        if source_actual != spec.source_line {
            let expected_list = format!("{}\n", spec.source_line);
            details.files.push(diff_file_content(
                &spec.list_path.to_string_lossy(),
                Some(expected_list.as_bytes()),
                observe_path_for_diff(spec.list_path),
            ));
        }
    }
    let action = reconciler.decide_with_details(
        spec.module,
        &identity,
        None,
        &desired,
        &observed,
        spec.legacy,
        details,
    )?;

    if action == ReconcileAction::Drift {
        return Err(ReconcileError::Drift {
            resource: identity,
            expected: desired,
            observed,
        });
    }
    if action == ReconcileAction::AcceptedDrift
        || spec.mode == RepositoryMode::Inspect
        || reconciler.options().is_readonly()
    {
        return Ok(action);
    }

    if action == ReconcileAction::Unchanged {
        if reconciler.pending_path(&identity)?.is_file() {
            run_apt_update(cmd)?;
        }
        reconciler.accept(spec.module, &identity, None, &desired, &observed, false)?;
        return Ok(action);
    }

    reconciler.begin(&identity, &desired, &observed)?;
    let stage = tempdir().map_err(|source| ReconcileError::Io {
        path: std::env::temp_dir(),
        source,
    })?;
    let mut staged_key = None;

    if actual_key != wanted_key {
        let download_path = stage.path().join("download");
        cmd.download_file(spec.key_url, &download_path)?;
        if !key_valid(cmd, &download_path)? {
            return Err(ReconcileError::CommandFailed {
                command: format!("verify key {}", spec.key_url),
                message: format!("{}: invalid repository signing key", spec.module.as_str()),
            });
        }
        let download_bytes = fs::read(&download_path).map_err(|source| ReconcileError::Io {
            path: download_path.clone(),
            source,
        })?;
        let key_out = stage.path().join("key");
        if download_bytes.starts_with(b"-----BEGIN PGP") {
            let gnupg_home = stage.path().join("gnupg");
            fs::create_dir(&gnupg_home).map_err(|source| ReconcileError::Io {
                path: gnupg_home.clone(),
                source,
            })?;
            fs::set_permissions(&gnupg_home, fs::Permissions::from_mode(0o700)).map_err(
                |source| ReconcileError::Io {
                    path: gnupg_home.clone(),
                    source,
                },
            )?;
            let status = cmd.run_status(
                "gpg",
                &[
                    "--homedir",
                    &gnupg_home.to_string_lossy(),
                    "--batch",
                    "--dearmor",
                    "--output",
                    &key_out.to_string_lossy(),
                    &download_path.to_string_lossy(),
                ],
            )?;
            if status != 0 {
                return Err(ReconcileError::CommandFailed {
                    command: "gpg --dearmor".to_string(),
                    message: format!("exited with status {status}"),
                });
            }
        } else {
            fs::copy(&download_path, &key_out).map_err(|source| ReconcileError::Io {
                path: key_out.clone(),
                source,
            })?;
        }

        wanted_key = file_value(&key_out)?;
        desired = canonical_repo_json(spec.source_line, &wanted_key)?;
        reconciler.begin(&identity, &desired, &observed)?;
        staged_key = Some(key_out);
    }

    backup_repo_files(reconciler, &identity, spec.keyring_path, spec.list_path)?;

    if normalize_source_file(spec.list_path)? != source_actual {
        return Err(ReconcileError::Toctou(spec.list_path.to_path_buf()));
    }
    let key_now = file_value(spec.keyring_path)?;
    if actual_key != "invalid" && key_now != actual_key {
        return Err(ReconcileError::Toctou(spec.keyring_path.to_path_buf()));
    }

    if let Some(ref key_src) = staged_key {
        let key_bytes = fs::read(key_src).map_err(|source| ReconcileError::Io {
            path: key_src.clone(),
            source,
        })?;
        write_atomic_file(spec.keyring_path, &key_bytes, 0o644).map_err(|source| {
            ReconcileError::Io {
                path: spec.keyring_path.to_path_buf(),
                source,
            }
        })?;
        let checkpoint_data = canonical_repo_json(&source_actual, &file_value(spec.keyring_path)?)?;
        reconciler.checkpoint(&identity, &checkpoint_data)?;
    }

    if spec.source_line != source_actual {
        let list_content = format!("{}\n", spec.source_line);
        write_atomic_file(spec.list_path, list_content.as_bytes(), 0o644).map_err(|source| {
            ReconcileError::Io {
                path: spec.list_path.to_path_buf(),
                source,
            }
        })?;
    }

    if !key_valid(cmd, spec.keyring_path)? {
        return Err(ReconcileError::VerificationFailed(format!(
            "installed keyring {} failed gpg validation",
            spec.keyring_path.display()
        )));
    }
    let final_observed = canonical_repo_json(
        &normalize_source_file(spec.list_path)?,
        &file_value(spec.keyring_path)?,
    )?;
    if final_observed != desired {
        return Err(ReconcileError::VerificationFailed(format!(
            "repository state mismatch for {identity}"
        )));
    }
    reconciler.checkpoint(&identity, &final_observed)?;
    run_apt_update(cmd)?;
    reconciler.accept(
        spec.module,
        &identity,
        None,
        &desired,
        &final_observed,
        true,
    )?;
    Ok(action)
}

pub fn remove_repository(
    reconciler: &mut Reconciler,
    cmd: &dyn CmdExec,
    spec: &RepositoryRemoveSpec<'_>,
) -> Result<ReconcileAction, ReconcileError> {
    remove_repository_with_hook(reconciler, cmd, spec, || Ok(()))
}

/// Same as `remove_repository`, invoking `before_delete` right before the TOCTOU checks.
pub fn remove_repository_with_hook<F>(
    reconciler: &mut Reconciler,
    cmd: &dyn CmdExec,
    spec: &RepositoryRemoveSpec<'_>,
    before_delete: F,
) -> Result<ReconcileAction, ReconcileError>
where
    F: FnOnce() -> Result<(), ReconcileError>,
{
    let identity = format!("{}.repository", spec.module.as_str());
    let raw_source_actual = file_value(spec.list_path)?;
    let source_actual = normalize_source_file(spec.list_path)?;
    let raw_key_actual = file_value(spec.keyring_path)?;
    let mut actual_key = raw_key_actual.clone();
    if actual_key != "absent" && cmd.is_installed("gpg") && !key_valid(cmd, spec.keyring_path)? {
        actual_key = "invalid".to_string();
    }

    let observed = canonical_repo_json(&source_actual, &actual_key)?;
    let desired = canonical_repo_json("", "absent")?;
    let mut details = DriftDetails::default();
    if desired != observed {
        if actual_key != "absent" {
            details.fields.push(DriftField {
                name: "signing_keyring".to_string(),
                expected: format_keyring_status(spec.keyring_path, "absent"),
                observed: format_keyring_status(spec.keyring_path, &actual_key),
            });
        }
        if raw_source_actual != "absent" {
            details.files.push(diff_file_content(
                &spec.list_path.to_string_lossy(),
                None,
                observe_path_for_diff(spec.list_path),
            ));
        }
    }
    let action = reconciler.decide_removal_with_details(
        spec.module,
        &identity,
        None,
        &desired,
        &observed,
        spec.legacy,
        details,
    )?;

    if action == ReconcileAction::Drift {
        return Err(ReconcileError::Drift {
            resource: identity,
            expected: desired,
            observed,
        });
    }
    if action == ReconcileAction::Unknown
        || spec.mode == RepositoryMode::Inspect
        || reconciler.options().is_readonly()
    {
        return Ok(action);
    }

    let list_exists = path_exists(spec.list_path)?;
    let keyring_exists = path_exists(spec.keyring_path)?;
    let pending_existed = reconciler.pending_path(&identity)?.is_file();

    if !list_exists && !keyring_exists {
        if pending_existed {
            run_apt_update(cmd)?;
        }
        reconciler.remove_baseline(&identity)?;
        return Ok(action);
    }

    reconciler.begin(&identity, &desired, &observed)?;
    backup_repo_files(reconciler, &identity, spec.keyring_path, spec.list_path)?;
    before_delete()?;

    if file_value(spec.list_path)? != raw_source_actual {
        return Err(ReconcileError::Toctou(spec.list_path.to_path_buf()));
    }
    if file_value(spec.keyring_path)? != raw_key_actual {
        return Err(ReconcileError::Toctou(spec.keyring_path.to_path_buf()));
    }

    let removed_key = remove_single_file(spec.keyring_path)?;
    if removed_key {
        let mid_observed = canonical_repo_json(&source_actual, "absent")?;
        reconciler.checkpoint(&identity, &mid_observed)?;
    }
    let removed_list = remove_single_file(spec.list_path)?;
    let removed_any = removed_key || removed_list;
    reconciler.checkpoint(&identity, &desired)?;
    if removed_any || pending_existed {
        run_apt_update(cmd)?;
    }
    reconciler.report(
        spec.module,
        &identity,
        None,
        ResourceState::InSync,
        &desired,
        &desired,
        "removed",
        removed_any,
    );
    reconciler.remove_baseline(&identity)?;
    Ok(action)
}

fn backup_repo_files(
    reconciler: &Reconciler,
    identity: &str,
    keyring_path: &Path,
    list_path: &Path,
) -> Result<(), ReconcileError> {
    for path in [keyring_path, list_path] {
        let base = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string());
        let backup = backup_path(
            reconciler.state_dir(),
            &format!("{identity}.{base}"),
            &reconciler.options().run_id,
        );
        backup_entry(path, &backup)?;
    }
    Ok(())
}

fn path_exists(path: &Path) -> Result<bool, ReconcileError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(source) => Err(ReconcileError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn remove_single_file(path: &Path) -> Result<bool, ReconcileError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(source) => Err(ReconcileError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn report_unknown_baseline(
    reconciler: &mut Reconciler,
    module: ModuleId,
    identity: &str,
    desired: &str,
    observed: &str,
) {
    reconciler.report(
        module,
        identity,
        None,
        ResourceState::Unknown,
        desired,
        observed,
        "Baseline is unreadable or invalid",
        false,
    );
    reconciler.emit_log(
        Some(module),
        LogLevel::Fail,
        format!("{identity}: cannot read a valid configuration baseline"),
    );
}

fn canonical_repo_json(source: &str, key: &str) -> Result<String, ReconcileError> {
    serde_json::to_string(&CanonicalRepository { key, source }).map_err(ReconcileError::Json)
}

fn format_keyring_status(path: &Path, value: &str) -> String {
    let status = if value == "absent"
        || value == "invalid"
        || value == "valid upstream key"
        || value.starts_with("symlink:")
        || value == "not-a-file"
    {
        value.to_string()
    } else if value.len() >= 12 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("sha256:{}", &value[..12])
    } else {
        value.to_string()
    };
    format!("{status} ({})", path.display())
}

fn normalize_source_file(path: &Path) -> Result<String, ReconcileError> {
    if !path.is_file() {
        return Ok(String::new());
    }
    let content = fs::read_to_string(path).map_err(|source| ReconcileError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut normalized = Vec::new();
    for line in content.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if let Some(first) = tokens.first() {
            if !first.starts_with('#') {
                normalized.push(tokens.join(" "));
            }
        }
    }
    Ok(normalized.join("\n"))
}

fn key_valid(cmd: &dyn CmdExec, path: &Path) -> Result<bool, ReconcileError> {
    let Ok(meta) = fs::metadata(path) else {
        return Ok(false);
    };
    if meta.len() == 0 {
        return Ok(false);
    }
    let key_home = tempdir().map_err(|source| ReconcileError::Io {
        path: std::env::temp_dir(),
        source,
    })?;
    let status = cmd.run_status(
        "gpg",
        &[
            "--homedir",
            &key_home.path().to_string_lossy(),
            "--batch",
            "--no-options",
            "--show-keys",
            &path.to_string_lossy(),
        ],
    )?;
    Ok(status == 0)
}

fn run_apt_update(cmd: &dyn CmdExec) -> Result<(), ReconcileError> {
    let status = cmd.run_status("apt-get", &["update", "-q"])?;
    if status != 0 {
        return Err(ReconcileError::CommandFailed {
            command: "apt-get update -q".to_string(),
            message: format!("exited with status {status}"),
        });
    }
    Ok(())
}
