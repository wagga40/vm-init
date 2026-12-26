pub mod diff;
pub mod file;
pub mod report;
pub mod repository;
pub mod service;

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use chrono::Utc;
use crossbeam_channel::Sender;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::ModuleId;
use crate::events::{AppEvent, LogLevel};
use crate::layout::write_atomic_file;
use crate::output::strip_ansi;
use crate::reconcile::diff::format_drift_summary_lines;
use crate::reconcile::report::{ModuleConfigSummary, ModuleReportInput, StatusMessage};
use crate::runtime::Redactor;

pub use diff::{DiffHunk, DiffLine, DriftDetails, DriftField, DriftFileDiff};
pub use report::{build_status_json, has_failure, has_failure_for_mode, ReportRow, StatusJson};

#[derive(Debug, Error)]
pub enum ReconcileError {
    #[error("Invalid reconcile key: '{0}'")]
    InvalidKey(String),
    #[error("Invalid configuration baseline for '{key}': {message}")]
    InvalidBaseline { key: String, message: String },
    #[error("Configuration drift detected for '{resource}'")]
    Drift {
        resource: String,
        expected: String,
        observed: String,
    },
    #[error("Cannot read baselines directory: {0}")]
    BaselinePermission(PathBuf),
    #[error("Required command is unavailable: {0}")]
    MissingCommand(String),
    #[error("Command failed ({command}): {message}")]
    CommandFailed { command: String, message: String },
    #[error("Resource changed during inspection: {0}")]
    Toctou(PathBuf),
    #[error("Verification failed: {0}")]
    VerificationFailed(String),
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
pub struct CmdOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CmdOutput {
    pub fn success(&self) -> bool {
        self.status == 0
    }
}

/// Command execution seam shared by reconciliation helpers and Task 3's runtime runner.
pub trait CmdExec {
    fn run_capture(&self, program: &str, args: &[&str]) -> Result<CmdOutput, ReconcileError>;
    fn run_status(&self, program: &str, args: &[&str]) -> Result<i32, ReconcileError>;
    fn is_installed(&self, program: &str) -> bool;
    fn download_file(&self, url: &str, dest: &Path) -> Result<(), ReconcileError> {
        let _ = dest;
        Err(ReconcileError::CommandFailed {
            command: format!("download {url}"),
            message: "download hook is not configured".to_string(),
        })
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    pub schema_version: u32,
    pub desired: String,
    pub observed: String,
    #[serde(default)]
    pub run_id: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub accepted_drift: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingJournal {
    pub schema_version: u32,
    pub desired: String,
    pub before: String,
    pub after: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileAction {
    Unchanged,
    Apply,
    Drift,
    AcceptedDrift,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceState {
    InSync,
    Pending,
    Drifted,
    Unknown,
    NotChecked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileOptions {
    pub readonly: bool,
    pub verify: bool,
    pub force: bool,
    pub restore_config: bool,
    pub accept_drift: bool,
    pub verbose: bool,
    pub run_id: String,
    pub config_path: Option<PathBuf>,
    pub executable: String,
    pub target_users: Vec<String>,
    pub cli_users_explicit: bool,
}

impl Default for ReconcileOptions {
    fn default() -> Self {
        Self {
            readonly: false,
            verify: false,
            force: false,
            restore_config: false,
            accept_drift: false,
            verbose: false,
            run_id: "unknown".to_string(),
            config_path: None,
            executable: "vm-init".to_string(),
            target_users: Vec::new(),
            cli_users_explicit: false,
        }
    }
}

impl ReconcileOptions {
    pub fn is_readonly(&self) -> bool {
        self.readonly || self.verify
    }
}

#[derive(Debug, Clone)]
pub struct Reconciler {
    state_dir: PathBuf,
    options: ReconcileOptions,
    rows: Vec<ReportRow>,
    accepted_drift_keys: BTreeSet<String>,
    events: Option<Sender<AppEvent>>,
}

impl Reconciler {
    pub fn new(state_dir: PathBuf, options: ReconcileOptions) -> Self {
        Self {
            state_dir,
            options,
            rows: Vec::new(),
            accepted_drift_keys: BTreeSet::new(),
            events: None,
        }
    }

    pub fn is_accepted_drift(&self, key: &str) -> bool {
        self.accepted_drift_keys.contains(key)
    }

    pub fn with_events(mut self, events: Sender<AppEvent>) -> Self {
        self.events = Some(events);
        self
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn baselines_dir(&self) -> PathBuf {
        self.state_dir.join("baselines")
    }

    pub fn options(&self) -> &ReconcileOptions {
        &self.options
    }

    pub fn rows(&self) -> &[ReportRow] {
        &self.rows
    }

    pub fn baseline_path(&self, key: &str) -> Result<PathBuf, ReconcileError> {
        validate_key(key)?;
        Ok(self.baselines_dir().join(format!("{key}.json")))
    }

    pub fn pending_path(&self, key: &str) -> Result<PathBuf, ReconcileError> {
        validate_key(key)?;
        Ok(self.baselines_dir().join(format!("{key}.json.pending")))
    }

    pub fn load_baseline(&self, key: &str) -> Result<Option<Baseline>, ReconcileError> {
        let path = self.baseline_path(key)?;
        let baselines_dir = self.baselines_dir();
        if let Ok(meta) = fs::metadata(&baselines_dir) {
            if meta.is_dir() {
                if let Err(err) = fs::read_dir(&baselines_dir) {
                    if err.kind() == ErrorKind::PermissionDenied {
                        return Err(ReconcileError::BaselinePermission(baselines_dir));
                    }
                }
            }
        }

        match fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(ReconcileError::InvalidBaseline {
                    key: key.to_string(),
                    message: source.to_string(),
                });
            }
        }

        let raw = fs::read_to_string(&path).map_err(|source| ReconcileError::InvalidBaseline {
            key: key.to_string(),
            message: source.to_string(),
        })?;
        let baseline: Baseline =
            serde_json::from_str(&raw).map_err(|err| ReconcileError::InvalidBaseline {
                key: key.to_string(),
                message: err.to_string(),
            })?;
        if baseline.schema_version != 1 {
            return Err(ReconcileError::InvalidBaseline {
                key: key.to_string(),
                message: format!("unsupported schema_version {}", baseline.schema_version),
            });
        }
        Ok(Some(baseline))
    }

    pub fn load_pending(&self, key: &str) -> Result<Option<PendingJournal>, ReconcileError> {
        let path = self.pending_path(key)?;
        if !path.is_file() {
            return Ok(None);
        }
        let raw = match fs::read_to_string(&path) {
            Ok(data) => data,
            Err(_) => return Ok(None),
        };
        let Ok(journal) = serde_json::from_str::<PendingJournal>(&raw) else {
            return Ok(None);
        };
        if journal.schema_version != 1 {
            return Ok(None);
        }
        Ok(Some(journal))
    }

    pub fn decide(
        &mut self,
        module: ModuleId,
        key: &str,
        label: Option<&str>,
        desired: &str,
        observed: &str,
        legacy: bool,
    ) -> Result<ReconcileAction, ReconcileError> {
        self.decide_with_details(
            module,
            key,
            label,
            desired,
            observed,
            legacy,
            DriftDetails::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn decide_with_details(
        &mut self,
        module: ModuleId,
        key: &str,
        label: Option<&str>,
        desired: &str,
        observed: &str,
        legacy: bool,
        details: DriftDetails,
    ) -> Result<ReconcileAction, ReconcileError> {
        self.decide_inner(module, key, label, desired, observed, legacy, true, details)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn decide_removal_with_details(
        &mut self,
        module: ModuleId,
        key: &str,
        label: Option<&str>,
        desired: &str,
        observed: &str,
        legacy: bool,
        details: DriftDetails,
    ) -> Result<ReconcileAction, ReconcileError> {
        self.decide_inner(
            module, key, label, desired, observed, legacy, false, details,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn decide_inner(
        &mut self,
        module: ModuleId,
        key: &str,
        label: Option<&str>,
        desired: &str,
        observed: &str,
        legacy: bool,
        acceptable: bool,
        mut details: DriftDetails,
    ) -> Result<ReconcileAction, ReconcileError> {
        let saved = match self.load_baseline(key) {
            Ok(baseline) => baseline,
            Err(err) => {
                self.accepted_drift_keys.remove(key);
                self.report(
                    module,
                    key,
                    label,
                    ResourceState::Unknown,
                    desired,
                    observed,
                    "Baseline is unreadable or invalid",
                    false,
                );
                self.emit_log(
                    Some(module),
                    LogLevel::Fail,
                    format!("{key}: cannot read a valid configuration baseline"),
                );
                return Err(err);
            }
        };

        let mut action = if desired == observed {
            ReconcileAction::Unchanged
        } else if self.options.restore_config || self.options.force {
            ReconcileAction::Apply
        } else if let Some(b) = saved.as_ref().filter(|b| b.accepted_drift) {
            if acceptable && b.desired == desired && b.observed == observed {
                ReconcileAction::AcceptedDrift
            } else {
                let note = if !acceptable {
                    "module disabled while accepted local drift exists"
                } else if b.desired != desired && b.observed != observed {
                    "YAML configuration and local state both changed since drift was accepted"
                } else if b.desired != desired {
                    "YAML configuration changed since drift was accepted"
                } else {
                    "local state changed again since drift was accepted"
                };
                details.notes.push(note.to_string());
                ReconcileAction::Drift
            }
        } else if let Some(saved) = saved {
            if observed == saved.observed {
                ReconcileAction::Apply
            } else {
                ReconcileAction::Drift
            }
        } else if legacy {
            ReconcileAction::Drift
        } else {
            ReconcileAction::Apply
        };

        if action == ReconcileAction::Drift {
            if let Some(journal) = self.load_pending(key)? {
                if journal.desired == desired
                    && (journal.before == observed || journal.after == observed)
                {
                    action = ReconcileAction::Apply;
                }
            }
        }

        if action == ReconcileAction::Drift && !details.is_empty() {
            sanitize_drift_details(&mut details);
        }

        match action {
            ReconcileAction::Unchanged => {
                self.accepted_drift_keys.remove(key);
                self.report(
                    module,
                    key,
                    label,
                    ResourceState::InSync,
                    desired,
                    observed,
                    "already matches",
                    false,
                );
            }
            ReconcileAction::Apply => {
                self.accepted_drift_keys.remove(key);
                self.report(
                    module,
                    key,
                    label,
                    ResourceState::Pending,
                    desired,
                    observed,
                    "configuration change required",
                    false,
                );
            }
            ReconcileAction::AcceptedDrift => {
                self.accepted_drift_keys.insert(key.to_string());
                self.report(
                    module,
                    key,
                    label,
                    ResourceState::InSync,
                    desired,
                    observed,
                    "accepted local drift",
                    false,
                );
                let display = label.unwrap_or(key);
                self.emit_log(
                    Some(module),
                    LogLevel::Debug,
                    format!("{display}: accepted local drift preserved"),
                );
            }
            ReconcileAction::Drift if self.options.accept_drift && acceptable => {
                let display = label.unwrap_or(key);
                if self.options.is_readonly() {
                    self.accepted_drift_keys.insert(key.to_string());
                    self.report_with_details(
                        module,
                        key,
                        label,
                        ResourceState::Pending,
                        desired,
                        observed,
                        "configuration drift would be accepted",
                        false,
                        details,
                    );
                    self.emit_log(
                        Some(module),
                        LogLevel::Info,
                        format!(
                            "{display}: configuration drift would be accepted (--accept-drift)"
                        ),
                    );
                } else {
                    self.accept_drift(module, key, label, desired, observed)?;
                    self.emit_log(
                        Some(module),
                        LogLevel::Ok,
                        format!(
                            "{display}: configuration drift accepted; local settings preserved"
                        ),
                    );
                }
                action = ReconcileAction::AcceptedDrift;
            }
            ReconcileAction::Drift => {
                self.accepted_drift_keys.remove(key);
                let reason = if acceptable {
                    "local change or unverified previous configuration"
                } else {
                    "local change present during removal"
                };
                self.report_with_details(
                    module,
                    key,
                    label,
                    ResourceState::Drifted,
                    desired,
                    observed,
                    reason,
                    false,
                    details.clone(),
                );
                let display = label.unwrap_or(key);
                self.emit_log(
                    Some(module),
                    LogLevel::Warn,
                    format!("{display}: configuration drift; current settings preserved"),
                );
                if !details.is_empty() {
                    let max_lines = if self.options.verbose { None } else { Some(40) };
                    for line in format_drift_summary_lines(&details, max_lines) {
                        self.emit_log(Some(module), LogLevel::Info, line);
                    }
                } else if label.is_none() || self.options.verbose {
                    self.emit_log(Some(module), LogLevel::Info, format!("Expected: {desired}"));
                    self.emit_log(
                        Some(module),
                        LogLevel::Info,
                        format!("Observed: {observed}"),
                    );
                }
                let restore_cmd = self.format_restore_command(module);
                self.emit_log(
                    Some(module),
                    LogLevel::Info,
                    format!("Restore with: {restore_cmd}"),
                );
                if acceptable {
                    let accept_cmd = self.format_accept_command(module);
                    self.emit_log(
                        Some(module),
                        LogLevel::Info,
                        format!("Accept with:  {accept_cmd}"),
                    );
                } else {
                    self.emit_log(
                        Some(module),
                        LogLevel::Info,
                        "Removal drift cannot be accepted — re-enable the module to keep it or pass --restore-config to remove it".to_string(),
                    );
                }
                self.emit_event(AppEvent::ReconcileDiff {
                    module,
                    key: key.to_string(),
                    resource: display.to_string(),
                    expected: desired.to_string(),
                    observed: observed.to_string(),
                    reason: reason.to_string(),
                    acceptable,
                    details,
                });
            }
            ReconcileAction::Unknown => {}
        }

        Ok(action)
    }

    pub fn begin(&self, key: &str, desired: &str, observed: &str) -> Result<(), ReconcileError> {
        if self.options.is_readonly() {
            return Ok(());
        }
        let path = self.pending_path(key)?;
        let journal = PendingJournal {
            schema_version: 1,
            desired: desired.to_string(),
            before: observed.to_string(),
            after: desired.to_string(),
        };
        self.save_json_atomic(&path, &journal)
    }

    pub fn checkpoint(&self, key: &str, observed: &str) -> Result<(), ReconcileError> {
        let path = self.pending_path(key)?;
        let raw = fs::read_to_string(&path).map_err(|source| ReconcileError::Io {
            path: path.clone(),
            source,
        })?;
        let mut journal: PendingJournal = serde_json::from_str(&raw)?;
        journal.after = observed.to_string();
        self.save_json_atomic(&path, &journal)
    }

    pub fn accept(
        &mut self,
        module: ModuleId,
        key: &str,
        label: Option<&str>,
        desired: &str,
        observed: &str,
        changed: bool,
    ) -> Result<(), ReconcileError> {
        self.report(
            module,
            key,
            label,
            ResourceState::InSync,
            desired,
            observed,
            "verified",
            changed,
        );
        if self.options.is_readonly() {
            return Ok(());
        }
        let path = self.baseline_path(key)?;
        let baseline = Baseline {
            schema_version: 1,
            desired: desired.to_string(),
            observed: observed.to_string(),
            run_id: self.options.run_id.clone(),
            accepted_drift: false,
            accepted_at: None,
        };
        self.save_json_atomic(&path, &baseline)?;
        remove_pending_file(&self.state_dir, key)
    }

    pub fn accept_drift(
        &mut self,
        module: ModuleId,
        key: &str,
        label: Option<&str>,
        desired: &str,
        observed: &str,
    ) -> Result<(), ReconcileError> {
        self.accepted_drift_keys.insert(key.to_string());
        self.report(
            module,
            key,
            label,
            ResourceState::InSync,
            desired,
            observed,
            "accepted local drift",
            false,
        );
        if self.options.is_readonly() {
            return Ok(());
        }
        persist_accepted_drift_baseline(
            &self.state_dir,
            &self.options.run_id,
            key,
            desired,
            observed,
        )
    }

    pub fn remove_baseline(&self, key: &str) -> Result<(), ReconcileError> {
        let baseline = self.baseline_path(key)?;
        let pending = self.pending_path(key)?;
        if self.options.is_readonly() {
            return Ok(());
        }
        for path in [baseline, pending] {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(source) => return Err(ReconcileError::Io { path, source }),
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn report(
        &mut self,
        module: ModuleId,
        resource: &str,
        label: Option<&str>,
        state: ResourceState,
        expected: &str,
        observed: &str,
        reason: &str,
        changed: bool,
    ) {
        self.report_with_details(
            module,
            resource,
            label,
            state,
            expected,
            observed,
            reason,
            changed,
            DriftDetails::default(),
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn report_with_details(
        &mut self,
        module: ModuleId,
        resource: &str,
        label: Option<&str>,
        state: ResourceState,
        expected: &str,
        observed: &str,
        reason: &str,
        changed: bool,
        mut details: DriftDetails,
    ) {
        if !details.is_empty() {
            sanitize_drift_details(&mut details);
        }
        self.rows.push(ReportRow {
            module,
            resource: resource.to_string(),
            label: label.map(ToOwned::to_owned),
            state,
            expected: expected.to_string(),
            observed: observed.to_string(),
            reason: reason.to_string(),
            changed,
            details,
        });
    }

    pub fn module_summary(&self, module: ModuleId) -> ModuleConfigSummary {
        report::module_summary(&self.rows, module)
    }

    pub fn build_status_json(
        &self,
        version: &str,
        run_id: &str,
        config: &str,
        config_sha256: &str,
        modules: &[ModuleReportInput],
        messages: &[StatusMessage],
    ) -> StatusJson {
        report::build_status_json(
            version,
            run_id,
            config,
            config_sha256,
            modules,
            messages,
            self,
        )
    }

    pub fn emit_log(&self, module: Option<ModuleId>, level: LogLevel, message: String) {
        self.emit_event(AppEvent::LogLine {
            module,
            level,
            message,
        });
    }

    fn emit_event(&self, event: AppEvent) {
        if let Some(ref tx) = self.events {
            let _ = tx.send(event);
        }
    }

    fn save_json_atomic<T: Serialize>(&self, path: &Path, value: &T) -> Result<(), ReconcileError> {
        save_json_atomic_in_dir(&self.baselines_dir(), path, value)
    }

    fn format_restore_command(&self, module: ModuleId) -> String {
        self.format_module_command(module, "--restore-config")
    }

    pub fn format_accept_command(&self, module: ModuleId) -> String {
        self.format_module_command(module, "--accept-drift")
    }

    fn format_module_command(&self, module: ModuleId, flag: &str) -> String {
        let mut parts = vec![
            "sudo".to_string(),
            self.options.executable.clone(),
            "apply".to_string(),
        ];
        if let Some(ref cfg) = self.options.config_path {
            parts.push("--config".to_string());
            parts.push(cfg.to_string_lossy().into_owned());
        }
        parts.push("--only".to_string());
        parts.push(module.as_str().to_string());
        parts.push(flag.to_string());
        parts.push("--no-upgrade".to_string());
        if self.options.cli_users_explicit && !self.options.target_users.is_empty() {
            parts.push("--user".to_string());
            parts.push(self.options.target_users.join(","));
        }
        parts.join(" ")
    }
}

/// Persists an `accepted_drift: true` baseline atomically (`0600` inside `0700` `baselines/`)
/// and removes any stale pending journal for `key`.
pub fn persist_accepted_drift_baseline(
    state_dir: &Path,
    run_id: &str,
    key: &str,
    desired: &str,
    observed: &str,
) -> Result<(), ReconcileError> {
    validate_key(key)?;
    let baselines_dir = state_dir.join("baselines");
    let path = baselines_dir.join(format!("{key}.json"));
    let baseline = Baseline {
        schema_version: 1,
        desired: desired.to_string(),
        observed: observed.to_string(),
        run_id: run_id.to_string(),
        accepted_drift: true,
        accepted_at: Some(Utc::now().to_rfc3339()),
    };
    save_json_atomic_in_dir(&baselines_dir, &path, &baseline)?;
    remove_pending_file(state_dir, key)
}

fn save_json_atomic_in_dir<T: Serialize>(
    dir: &Path,
    path: &Path,
    value: &T,
) -> Result<(), ReconcileError> {
    fs::create_dir_all(dir).map_err(|source| ReconcileError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|source| {
        ReconcileError::Io {
            path: dir.to_path_buf(),
            source,
        }
    })?;
    let mut encoded = serde_json::to_vec(value)?;
    encoded.push(b'\n');
    write_atomic_file(path, &encoded, 0o600).map_err(|source| ReconcileError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn remove_pending_file(state_dir: &Path, key: &str) -> Result<(), ReconcileError> {
    validate_key(key)?;
    let pending = state_dir
        .join("baselines")
        .join(format!("{key}.json.pending"));
    match fs::remove_file(&pending) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(source) => Err(ReconcileError::Io {
            path: pending,
            source,
        }),
    }
}

pub(crate) fn backup_path(state_dir: &Path, key: &str, run_id: &str) -> PathBuf {
    state_dir
        .join("baselines")
        .join(format!("{key}.{run_id}.bak"))
}

pub(crate) fn backup_entry(src: &Path, backup: &Path) -> Result<(), ReconcileError> {
    let meta = match fs::symlink_metadata(src) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(ReconcileError::Io {
                path: src.to_path_buf(),
                source,
            });
        }
    };
    if let Some(parent) = backup.parent() {
        fs::create_dir_all(parent).map_err(|source| ReconcileError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src).map_err(|source| ReconcileError::Io {
            path: src.to_path_buf(),
            source,
        })?;
        if fs::symlink_metadata(backup).is_ok() {
            fs::remove_file(backup).map_err(|source| ReconcileError::Io {
                path: backup.to_path_buf(),
                source,
            })?;
        }
        std::os::unix::fs::symlink(&target, backup).map_err(|source| ReconcileError::Io {
            path: backup.to_path_buf(),
            source,
        })?;
    } else {
        fs::copy(src, backup).map_err(|source| ReconcileError::Io {
            path: backup.to_path_buf(),
            source,
        })?;
        fs::set_permissions(backup, meta.permissions()).map_err(|source| ReconcileError::Io {
            path: backup.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

fn sanitize_drift_details(details: &mut DriftDetails) {
    let redactor = Redactor::from_env();
    let clean = |s: &mut String| {
        let stripped = strip_ansi(s);
        let redacted = redactor.redact_line(&stripped);
        if redacted != *s {
            *s = redacted;
        }
    };
    for field in &mut details.fields {
        clean(&mut field.name);
        clean(&mut field.expected);
        clean(&mut field.observed);
    }
    for file in &mut details.files {
        clean(&mut file.path);
        clean(&mut file.expected_status);
        clean(&mut file.observed_status);
        for hunk in &mut file.hunks {
            clean(&mut hunk.header);
            for line in &mut hunk.lines {
                match line {
                    DiffLine::Context(s) | DiffLine::Removed(s) | DiffLine::Added(s) => {
                        clean(s);
                    }
                }
            }
        }
    }
    for note in &mut details.notes {
        clean(note);
    }
}

fn validate_key(key: &str) -> Result<(), ReconcileError> {
    if key.is_empty()
        || key == "."
        || key == ".."
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-')
    {
        return Err(ReconcileError::InvalidKey(key.to_string()));
    }
    Ok(())
}
