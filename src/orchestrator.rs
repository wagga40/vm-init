use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;
use crossbeam_channel::Sender;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::cli::VERSION;
use crate::config::accounts::{resolve_accounts, AccountSelection, TargetAccount};
use crate::config::{default_yaml, validate_forge_url, Config, ConfigError, ModuleId};
use crate::events::{AppEvent, LogLevel, NoteKind};
use crate::forge::ForgeClient;
use crate::inventory::{Inventory, InventoryLoadState, ReleaseInstallKind};
use crate::layout::{write_atomic_file, Layout, LayoutError, ManagedMeta, DEFAULT_REPO};
use crate::modules::ufw::detect_ssh_connection;
use crate::modules::{
    blocked_reason, is_pkg_protected, protected_apt_packages, registry, Module, ModuleCtx,
    ModuleFlags, ModuleOutcome, NoteRecord, ToolTally,
};
use crate::reconcile::report::{ModuleReportInput, ModuleStatus, StatusMessage};
use crate::reconcile::{
    has_failure, has_failure_for_mode, ReconcileError, ReconcileOptions, Reconciler, ResourceState,
    StatusJson,
};
use crate::runtime::{run_preflight, Cancellation, CommandRunner, EnvConfig, RuntimeError};
use crate::state::{FailedRun, StateError, StateStore};

#[derive(Debug, Error)]
pub enum OrchestratorError {
    #[error("{0} already exists — remove or back up first")]
    ConfigExists(PathBuf),
    #[error("{0}")]
    InvalidForgeUrl(String),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Layout(#[from] LayoutError),
    #[error(transparent)]
    State(#[from] StateError),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error(transparent)]
    Reconcile(#[from] ReconcileError),
    #[error("Inventory error: {0}")]
    Inventory(String),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    Apply,
    Plan,
    Status,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleRunRecord {
    pub module: ModuleId,
    pub status: ModuleStatus,
    pub detail: String,
    pub elapsed_ms: u64,
    pub last_outcome: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunSummary {
    pub mode: RunMode,
    pub run_id: String,
    pub config_path: Option<PathBuf>,
    pub config_display: String,
    pub config_sha256: String,
    pub modules: Vec<ModuleRunRecord>,
    pub notes: Vec<NoteRecord>,
    pub tally: ToolTally,
    pub elapsed_ms: u64,
    pub exit_code: i32,
    pub status_json: StatusJson,
    pub failed_modules: Vec<ModuleId>,
}

impl RunSummary {
    pub fn has_failure(&self) -> bool {
        has_failure(&self.status_json)
    }
}

pub enum PromptInput {
    Line(String),
    Eof,
    TimedOut,
}

pub trait PromptReader {
    fn read_line_with_timeout(
        &mut self,
        prompt: &str,
        timeout: Duration,
    ) -> io::Result<PromptInput>;
}

/// Non-blocking `BufRead`-backed prompt reader for deterministic tests and piped streams.
pub struct BufReadPrompt<R: BufRead> {
    reader: R,
}

impl<R: BufRead> BufReadPrompt<R> {
    pub fn new(reader: R) -> Self {
        Self { reader }
    }
}

impl<R: BufRead> PromptReader for BufReadPrompt<R> {
    fn read_line_with_timeout(
        &mut self,
        _prompt: &str,
        _timeout: Duration,
    ) -> io::Result<PromptInput> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(PromptInput::Eof);
        }
        if line.ends_with('\n') {
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
        }
        Ok(PromptInput::Line(line))
    }
}

/// POSIX `poll(2)`-backed prompt reader for real TTY stdin or pipes with real timeouts.
pub struct FdPrompt<F: AsRawFd + Read> {
    reader: BufReader<F>,
}

impl<F: AsRawFd + Read> FdPrompt<F> {
    pub fn new(reader: F) -> Self {
        Self {
            reader: BufReader::new(reader),
        }
    }
}

impl<F: AsRawFd + Read> PromptReader for FdPrompt<F> {
    fn read_line_with_timeout(
        &mut self,
        _prompt: &str,
        timeout: Duration,
    ) -> io::Result<PromptInput> {
        if self.reader.buffer().is_empty()
            && !poll_readable(self.reader.get_ref().as_raw_fd(), timeout)?
        {
            return Ok(PromptInput::TimedOut);
        }
        let mut line = String::new();
        let n = self.reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(PromptInput::Eof);
        }
        if line.ends_with('\n') {
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
        }
        Ok(PromptInput::Line(line))
    }
}

/// Standard input prompt reader enforcing `VM_INIT_PROMPT_TIMEOUT` via `poll(2)`
/// while keeping a persistent buffered reader so pasted/piped multi-line input never stalls.
pub struct StdinPrompt {
    inner: FdPrompt<io::Stdin>,
}

impl Default for StdinPrompt {
    fn default() -> Self {
        Self::new()
    }
}

impl StdinPrompt {
    pub fn new() -> Self {
        Self {
            inner: FdPrompt::new(io::stdin()),
        }
    }
}

impl PromptReader for StdinPrompt {
    fn read_line_with_timeout(
        &mut self,
        prompt: &str,
        timeout: Duration,
    ) -> io::Result<PromptInput> {
        self.inner.read_line_with_timeout(prompt, timeout)
    }
}

fn poll_readable(fd: RawFd, timeout: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to a valid initialized `pollfd` struct with count 1.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(rc > 0);
    }
}

pub struct SetupWizardRequest<'a> {
    pub base_config: &'a Config,
    pub is_template: bool,
    pub dest_path: &'a Path,
    pub passwd_entries: &'a [TargetAccount],
    pub default_users: Vec<String>,
    pub initial_features: Vec<String>,
    pub yes: bool,
    pub run_id: &'a str,
    pub timeout: Duration,
    pub only: &'a [ModuleId],
    pub skip: &'a [ModuleId],
    pub force: bool,
    pub no_upgrade: bool,
}

#[derive(Debug)]
pub enum SetupWizardOutcome {
    Confirmed {
        yaml: String,
        config: Box<Config>,
        users: Vec<TargetAccount>,
        features: Vec<String>,
        saved_path: PathBuf,
    },
    Cancelled,
    TimedOut,
}

pub struct Orchestrator<'a> {
    runner: &'a dyn CommandRunner,
    forge: Option<&'a ForgeClient>,
    layout: Layout,
    config: Config,
    state: StateStore,
    target_users: Vec<TargetAccount>,
    flags: ModuleFlags,
    only: Vec<ModuleId>,
    skip: Vec<ModuleId>,
    fail_fast: bool,
    cancel: Cancellation,
    events: Option<Sender<AppEvent>>,
    run_id: String,
    config_path: Option<PathBuf>,
    config_origin: String,
    executable: String,
    system_root: Option<PathBuf>,
    skip_preflight: bool,
    env_config: EnvConfig,
    modules_override: Option<Vec<Box<dyn Module>>>,
    previous_config_users: Option<Vec<String>>,
    inventory_override: Option<InventoryLoadState>,
    passwd_entries: Vec<TargetAccount>,
}

impl<'a> Orchestrator<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        runner: &'a dyn CommandRunner,
        forge: Option<&'a ForgeClient>,
        layout: Layout,
        config: Config,
        target_users: Vec<TargetAccount>,
        flags: ModuleFlags,
        only: Vec<ModuleId>,
        skip: Vec<ModuleId>,
        fail_fast: bool,
        cancel: Cancellation,
    ) -> Self {
        let state = StateStore::open(layout.state_file.clone());
        Self {
            runner,
            forge,
            layout,
            config,
            state,
            target_users,
            flags,
            only,
            skip,
            fail_fast,
            cancel,
            events: None,
            run_id: generate_run_id(),
            config_path: None,
            config_origin: "embedded default".to_string(),
            executable: "vm-init".to_string(),
            system_root: None,
            skip_preflight: false,
            env_config: EnvConfig::default(),
            modules_override: None,
            previous_config_users: None,
            inventory_override: None,
            passwd_entries: Vec::new(),
        }
    }

    pub fn with_events(mut self, events: Sender<AppEvent>) -> Self {
        self.events = Some(events);
        self
    }

    pub fn with_run_id(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = run_id.into();
        self
    }

    pub fn with_config_path(mut self, path: Option<PathBuf>) -> Self {
        self.config_path = path;
        self
    }

    pub fn with_config_origin(mut self, origin: impl Into<String>) -> Self {
        self.config_origin = origin.into();
        self
    }

    pub fn with_executable(mut self, executable: impl Into<String>) -> Self {
        self.executable = executable.into();
        self
    }

    pub fn with_system_root(mut self, root: Option<PathBuf>) -> Self {
        self.system_root = root;
        self
    }

    pub fn with_skip_preflight(mut self, skip: bool) -> Self {
        self.skip_preflight = skip;
        self
    }

    pub fn with_env_config(mut self, env: EnvConfig) -> Self {
        self.env_config = env;
        self
    }

    pub fn with_modules(mut self, modules: Vec<Box<dyn Module>>) -> Self {
        self.modules_override = Some(modules);
        self
    }

    pub fn with_previous_config_users(mut self, users: Option<Vec<String>>) -> Self {
        self.previous_config_users = users;
        self
    }

    pub fn with_inventory(mut self, state: InventoryLoadState) -> Self {
        self.inventory_override = Some(state);
        self
    }

    pub fn with_passwd_entries(mut self, entries: Vec<TargetAccount>) -> Self {
        self.passwd_entries = entries;
        self
    }

    fn resolve_inventory(&self) -> InventoryLoadState {
        if let Some(ref ov) = self.inventory_override {
            return ov.clone();
        }
        match Inventory::load_or_bootstrap(
            &self.layout.state_dir,
            &self.state,
            Some(self.runner),
            &self.passwd_entries,
            self.system_root.as_deref(),
        ) {
            Ok(inv) => InventoryLoadState::Loaded(inv),
            Err(err) => InventoryLoadState::Unreadable(err.to_string()),
        }
    }

    pub fn run_apply(&mut self) -> Result<RunSummary, OrchestratorError> {
        let start = Instant::now();
        let config_sha256 = compute_config_sha256(&self.config)?;
        let modules = self.take_modules();
        let mut reconciler = self.build_reconciler(false, false);

        if let Some(code) = self.cancel.exit_code() {
            return Ok(self.finish_cancelled(
                RunMode::Apply,
                &config_sha256,
                Vec::new(),
                &BTreeMap::new(),
                Vec::new(),
                &[],
                ToolTally::default(),
                &reconciler,
                start,
                code,
            ));
        }

        let mut inventory = match self.resolve_inventory() {
            InventoryLoadState::Loaded(inv) => inv,
            InventoryLoadState::Unreadable(reason) => {
                return Err(OrchestratorError::Inventory(format!(
                    "{reason} — refusing to guess ownership; fix {} or inspect permissions",
                    Inventory::path(&self.layout.state_dir).display()
                )));
            }
        };
        let protected = protected_apt_packages(&self.config);

        self.emit(AppEvent::PhaseChanged {
            phase: "apply".to_string(),
        });
        self.emit_config_origin();

        for warning in warn_unknown_top_level_keys(&self.config) {
            self.emit_log(None, LogLevel::Warn, warning);
        }

        if !self.skip_preflight {
            run_preflight(self.runner, &self.env_config, false, self.events.as_ref())?;
        }

        let mut to_remove_idx: Vec<usize> = Vec::new();
        let mut to_apply_idx: Vec<usize> = Vec::new();
        let mut records: Vec<ModuleRunRecord> = Vec::with_capacity(modules.len());
        let mut desired_overrides: BTreeMap<ModuleId, String> = BTreeMap::new();

        for (i, module) in modules.iter().enumerate() {
            let id = module.id();
            let last_outcome = self
                .state
                .get(&format!("module.{}.status", id.as_str()))
                .unwrap_or_default();
            if self.is_excluded(id) {
                if self.flags.verbose {
                    self.emit_log(
                        Some(id),
                        LogLevel::Skip,
                        format!("{id}: excluded by --only/--skip"),
                    );
                }
                records.push(ModuleRunRecord {
                    module: id,
                    status: ModuleStatus::Skipped,
                    detail: "excluded by filter".to_string(),
                    elapsed_ms: 0,
                    last_outcome,
                });
            } else if self.config.is_enabled(id) {
                to_apply_idx.push(i);
            } else if inventory.has_actionable_removal(id, &self.config, &protected) {
                to_remove_idx.push(i);
            } else {
                let detail = disabled_skip_detail(&inventory, id, &protected);
                if self.flags.verbose {
                    self.emit_log(Some(id), LogLevel::Skip, format!("{id}: {detail}"));
                }
                records.push(ModuleRunRecord {
                    module: id,
                    status: ModuleStatus::Skipped,
                    detail,
                    elapsed_ms: 0,
                    last_outcome,
                });
            }
        }

        // Removals run first in reverse canonical order; forward applies follow in canonical order.
        to_remove_idx.sort_by_key(|&i| std::cmp::Reverse(module_order_index(modules[i].id())));
        to_apply_idx.sort_by_key(|&i| module_order_index(modules[i].id()));

        let mut selected: Vec<ModuleId> = to_remove_idx
            .iter()
            .map(|&i| modules[i].id())
            .chain(to_apply_idx.iter().map(|&i| modules[i].id()))
            .collect();
        let total = selected.len();

        let config_json = self.config.canonical_json()?;
        let user_names: Vec<String> = self.target_users.iter().map(|u| u.name.clone()).collect();
        let snapshot = self.state.save_run_context(
            &self.run_id,
            &config_json,
            &user_names,
            &selected,
            self.flags.force,
            self.flags.restore_config,
            self.flags.accept_drift,
            self.flags.no_upgrade,
            self.flags.purge,
            self.flags.cli_users_explicit,
        )?;
        let previous_users = self
            .previous_config_users
            .clone()
            .or_else(|| read_users_from_config_file(snapshot.previous_config.as_deref()));

        let mut notes = Vec::new();
        let mut tally = ToolTally::default();
        let mut apt_blocked = false;
        let mut apt_failed = false;
        let mut aborted = false;
        let mut index = 0usize;
        let mut cancel_code: Option<i32> = None;

        let schedule: Vec<(usize, bool)> = to_remove_idx
            .iter()
            .map(|&i| (i, true))
            .chain(to_apply_idx.iter().map(|&i| (i, false)))
            .collect();

        for (mod_idx, is_removal) in schedule {
            let module = &modules[mod_idx];
            let id = module.id();
            let last_outcome = self
                .state
                .get(&format!("module.{}.status", id.as_str()))
                .unwrap_or_default();

            if is_removal {
                desired_overrides.insert(id, "absent".to_string());
            }

            if let Some(code) = self.cancel.exit_code() {
                cancel_code = Some(code);
                records.push(ModuleRunRecord {
                    module: id,
                    status: ModuleStatus::NotRun,
                    detail: "interrupted".to_string(),
                    elapsed_ms: 0,
                    last_outcome,
                });
                continue;
            }

            index += 1;
            if aborted {
                records.push(ModuleRunRecord {
                    module: id,
                    status: ModuleStatus::NotRun,
                    detail: "stopped after earlier failure".to_string(),
                    elapsed_ms: 0,
                    last_outcome,
                });
                continue;
            }

            if self.runner.is_apt_blocked() {
                apt_blocked = true;
            }

            let mut ctx = ModuleCtx::new(
                &self.config,
                &self.layout,
                &self.state,
                &mut reconciler,
                &mut inventory,
                self.runner,
                self.forge,
                &self.target_users,
                self.flags,
                self.events.as_ref(),
                self.system_root.clone(),
            );
            ctx.apt_blocked = apt_blocked;
            ctx.apt_failed = apt_failed;
            ctx.previous_config_users = previous_users.clone();

            if !is_removal {
                if let Some(reason) = blocked_reason(id, &ctx) {
                    self.emit_log(Some(id), LogLevel::Warn, format!("{id} blocked · {reason}"));
                    records.push(ModuleRunRecord {
                        module: id,
                        status: ModuleStatus::NotRun,
                        detail: format!("blocked by {reason}"),
                        elapsed_ms: 0,
                        last_outcome,
                    });
                    continue;
                }
            }

            self.emit(AppEvent::ModuleStarted {
                module: id,
                index,
                total,
            });
            self.runner.set_current_module(Some(id));
            let mod_start = Instant::now();
            let op_res = if is_removal {
                module.remove(&mut ctx)
            } else {
                module.apply(&mut ctx)
            };
            let elapsed_ms = mod_start.elapsed().as_millis() as u64;
            self.runner.set_current_module(None);

            if ctx.apt_blocked || self.runner.is_apt_blocked() {
                apt_blocked = true;
            }
            if ctx.apt_failed {
                apt_failed = true;
            }

            let mod_notes = std::mem::take(&mut ctx.notes);
            let mod_tally = ctx.tally;
            tally.installed += mod_tally.installed;
            tally.upgraded += mod_tally.upgraded;
            tally.removed += mod_tally.removed;
            tally.current += mod_tally.current;
            notes.extend(mod_notes.iter().cloned());

            if let Some(code) = self.cancel.exit_code() {
                cancel_code = Some(code);
            }

            // Persist inventory incrementally after EVERY module (apply or remove, Ok or Err).
            let save_err = inventory.save(&self.layout.state_dir).err();

            let cfg_summary = reconciler.module_summary(id);
            let (mut status, mut detail) = if is_removal {
                match &op_res {
                    Ok(ModuleOutcome::Failed) => (ModuleStatus::Failed, "failed".to_string()),
                    Ok(outcome) => {
                        classify_removal_result(id, *outcome, &mod_notes, self.flags.purge)
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        self.emit_log(Some(id), LogLevel::Fail, msg.clone());
                        (ModuleStatus::Failed, msg)
                    }
                }
            } else {
                match &op_res {
                    Ok(ModuleOutcome::Failed) => (ModuleStatus::Failed, "failed".to_string()),
                    Ok(outcome) => classify_module_result(
                        id,
                        true,
                        *outcome,
                        &mod_notes,
                        &cfg_summary.configuration_state,
                        "",
                        "failed",
                    ),
                    Err(err) => {
                        let msg = err.to_string();
                        self.emit_log(Some(id), LogLevel::Fail, msg.clone());
                        (ModuleStatus::Failed, msg)
                    }
                }
            };

            if let Some(err) = save_err {
                let msg = format!("failed to save inventory: {err}");
                self.emit_log(Some(id), LogLevel::Fail, msg.clone());
                if status != ModuleStatus::Failed {
                    status = ModuleStatus::Failed;
                    detail = msg;
                }
            }

            if !is_removal
                && status == ModuleStatus::Ok
                && cfg_summary.configuration_state == "in_sync"
            {
                detail = if cfg_summary.changed {
                    "changed; verified".to_string()
                } else {
                    "unchanged; verified".to_string()
                };
            }

            let status_str = module_status_str(status);
            let ts = Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
            let _ = self.state.set_many(&[
                (&format!("module.{}.status", id.as_str()), status_str),
                (&format!("module.{}.ts", id.as_str()), &ts),
            ]);

            if status != ModuleStatus::Failed && status != ModuleStatus::NotRun {
                selected.retain(|m| *m != id);
                let pending_csv = selected
                    .iter()
                    .map(|m| m.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                let _ = self.state.set("last.failed", &pending_csv);
            }

            if status == ModuleStatus::Failed {
                if id == ModuleId::Apt && !is_removal {
                    apt_failed = true;
                }
                if let Err(ref err) = op_res {
                    let lower = err.to_string().to_ascii_lowercase();
                    if lower.contains("aptblocked")
                        || lower.contains("package manager unavailable")
                        || lower.contains("lock still held")
                        || lower.contains("interrupted")
                    {
                        apt_blocked = true;
                    }
                }
            }

            self.emit(AppEvent::ModuleFinished {
                module: id,
                outcome: status_str.to_string(),
                detail: detail.clone(),
                elapsed_ms,
            });

            if status == ModuleStatus::Failed && self.fail_fast {
                aborted = true;
                self.emit_log(
                    Some(id),
                    LogLevel::Fail,
                    format!("Stopping after {id} (--fail-fast)"),
                );
            }

            records.push(ModuleRunRecord {
                module: id,
                status,
                detail,
                elapsed_ms,
                last_outcome,
            });
        }

        // Reconcile asynchronous firewall confirmation/rollback outcome.
        reconcile_firewall_result(
            &self.layout.state_dir,
            &self.run_id,
            &self.state,
            &mut records,
            &mut notes,
        );

        records.sort_by_key(|r| module_order_index(r.module));

        let failed_modules: Vec<ModuleId> = records
            .iter()
            .filter(|r| matches!(r.status, ModuleStatus::Failed | ModuleStatus::NotRun))
            .map(|r| r.module)
            .collect();
        let failed_csv = failed_modules
            .iter()
            .map(|m| m.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let _ = self.state.set("last.failed", &failed_csv);

        let status_json = self.build_status_json(
            &reconciler,
            &config_sha256,
            &records,
            &desired_overrides,
            &notes,
            &[],
        );
        let exit_code = if let Some(code) = cancel_code {
            code
        } else if has_failure(&status_json) {
            1
        } else {
            0
        };

        let elapsed_ms = start.elapsed().as_millis() as u64;
        let summary_line = format!(
            "{} completed (exit {exit_code}, {} failed)",
            self.run_id,
            failed_modules.len()
        );
        self.emit(AppEvent::Finished {
            exit_code,
            summary: summary_line,
        });

        Ok(RunSummary {
            mode: RunMode::Apply,
            run_id: self.run_id.clone(),
            config_path: self.config_path.clone(),
            config_display: self.config_display(),
            config_sha256,
            modules: records,
            notes,
            tally,
            elapsed_ms,
            exit_code,
            status_json,
            failed_modules,
        })
    }

    pub fn run_plan(&mut self) -> Result<RunSummary, OrchestratorError> {
        let start = Instant::now();
        let config_sha256 = compute_config_sha256(&self.config)?;
        let modules = self.take_modules();
        let mut reconciler = self.build_reconciler(true, false);

        if let Some(code) = self.cancel.exit_code() {
            return Ok(self.finish_cancelled(
                RunMode::Plan,
                &config_sha256,
                Vec::new(),
                &BTreeMap::new(),
                Vec::new(),
                &[],
                ToolTally::default(),
                &reconciler,
                start,
                code,
            ));
        }

        let mut inventory = match self.resolve_inventory() {
            InventoryLoadState::Loaded(inv) => inv,
            InventoryLoadState::Unreadable(reason) => {
                return Err(OrchestratorError::Inventory(format!(
                    "{reason} — try running with sudo or fix {}",
                    Inventory::path(&self.layout.state_dir).display()
                )));
            }
        };
        let protected = protected_apt_packages(&self.config);

        self.emit(AppEvent::PhaseChanged {
            phase: "plan".to_string(),
        });
        self.emit_config_origin();
        for warning in warn_unknown_top_level_keys(&self.config) {
            self.emit_log(None, LogLevel::Warn, warning);
        }

        let mut to_remove_idx: Vec<usize> = Vec::new();
        let mut to_apply_idx: Vec<usize> = Vec::new();
        let mut records = Vec::with_capacity(modules.len());
        let mut desired_overrides: BTreeMap<ModuleId, String> = BTreeMap::new();

        for (i, module) in modules.iter().enumerate() {
            let id = module.id();
            let last_outcome = self
                .state
                .get(&format!("module.{}.status", id.as_str()))
                .unwrap_or_default();
            if self.is_excluded(id) {
                records.push(ModuleRunRecord {
                    module: id,
                    status: ModuleStatus::Skipped,
                    detail: "excluded by filter".to_string(),
                    elapsed_ms: 0,
                    last_outcome,
                });
            } else if self.config.is_enabled(id) {
                to_apply_idx.push(i);
            } else if inventory.has_actionable_removal(id, &self.config, &protected) {
                to_remove_idx.push(i);
            } else {
                let detail = disabled_skip_detail(&inventory, id, &protected);
                records.push(ModuleRunRecord {
                    module: id,
                    status: ModuleStatus::Skipped,
                    detail,
                    elapsed_ms: 0,
                    last_outcome,
                });
            }
        }

        to_remove_idx.sort_by_key(|&i| std::cmp::Reverse(module_order_index(modules[i].id())));
        to_apply_idx.sort_by_key(|&i| module_order_index(modules[i].id()));

        let total = to_remove_idx.len() + to_apply_idx.len();
        let mut index = 0usize;
        let mut notes = Vec::new();
        let mut flags = self.flags;
        flags.dry_run = true;
        let mut cancel_code: Option<i32> = None;

        let schedule: Vec<(usize, bool)> = to_remove_idx
            .iter()
            .map(|&i| (i, true))
            .chain(to_apply_idx.iter().map(|&i| (i, false)))
            .collect();

        for (mod_idx, is_removal) in schedule {
            let module = &modules[mod_idx];
            let id = module.id();
            let last_outcome = self
                .state
                .get(&format!("module.{}.status", id.as_str()))
                .unwrap_or_default();

            if is_removal {
                desired_overrides.insert(id, "absent".to_string());
            }

            if let Some(code) = self.cancel.exit_code() {
                cancel_code = Some(code);
                records.push(ModuleRunRecord {
                    module: id,
                    status: ModuleStatus::NotRun,
                    detail: "interrupted".to_string(),
                    elapsed_ms: 0,
                    last_outcome,
                });
                continue;
            }

            index += 1;
            self.emit(AppEvent::ModuleStarted {
                module: id,
                index,
                total,
            });
            let mod_start = Instant::now();
            self.runner.set_current_module(Some(id));

            let mut ctx = ModuleCtx::new(
                &self.config,
                &self.layout,
                &self.state,
                &mut reconciler,
                &mut inventory,
                self.runner,
                self.forge,
                &self.target_users,
                flags,
                self.events.as_ref(),
                self.system_root.clone(),
            );
            let inspect_res = if is_removal {
                module.inspect_remove(&mut ctx)
            } else {
                module.inspect(&mut ctx)
            };
            if let Err(err) = inspect_res {
                self.emit_log(
                    Some(id),
                    LogLevel::Warn,
                    format!("inspection skipped: {err}"),
                );
            }
            let plan_res = if is_removal {
                module.plan_remove(&mut ctx)
            } else {
                module.plan(&mut ctx)
            };
            notes.extend(std::mem::take(&mut ctx.notes));
            self.runner.set_current_module(None);

            if let Some(code) = self.cancel.exit_code() {
                cancel_code = Some(code);
            }

            let cfg_summary = reconciler.module_summary(id);
            self.emit_log(
                Some(id),
                LogLevel::Info,
                format!("Configuration: {}", cfg_summary.configuration_state),
            );
            for diff in &cfg_summary.differences {
                self.emit_log(
                    Some(id),
                    LogLevel::Info,
                    format!("  {}: {}", diff.resource, diff.reason),
                );
            }
            if let Ok(lines) = plan_res {
                for line in lines {
                    self.emit_log(Some(id), LogLevel::Info, line);
                }
            } else if let Err(err) = plan_res {
                self.emit_log(Some(id), LogLevel::Warn, format!("plan error: {err}"));
            }
            if !is_removal
                && id == ModuleId::Ufw
                && cfg_summary.configuration_state == "pending"
                && detect_ssh_connection().is_some()
            {
                self.emit_log(
                    Some(id),
                    LogLevel::Info,
                    "A firewall change requires confirmation from a new SSH session; rollback remains automatic",
                );
            }

            let elapsed_ms = mod_start.elapsed().as_millis() as u64;
            let (status, detail) = if is_removal {
                let d = if self.flags.purge {
                    "pending purge; no changes"
                } else {
                    "pending removal; no changes"
                };
                (ModuleStatus::PendingRemoval, d.to_string())
            } else {
                (ModuleStatus::Ok, "planned; no changes".to_string())
            };
            self.emit(AppEvent::ModuleFinished {
                module: id,
                outcome: module_status_str(status).to_string(),
                detail: detail.clone(),
                elapsed_ms,
            });
            records.push(ModuleRunRecord {
                module: id,
                status,
                detail,
                elapsed_ms,
                last_outcome,
            });
        }

        records.sort_by_key(|r| module_order_index(r.module));

        let failed_modules: Vec<ModuleId> = records
            .iter()
            .filter(|r| matches!(r.status, ModuleStatus::Failed | ModuleStatus::NotRun))
            .map(|r| r.module)
            .collect();
        let status_json = self.build_status_json(
            &reconciler,
            &config_sha256,
            &records,
            &desired_overrides,
            &notes,
            &[],
        );
        let exit_code = cancel_code.unwrap_or(if has_failure_for_mode(&status_json, false) {
            1
        } else {
            0
        });
        let elapsed_ms = start.elapsed().as_millis() as u64;
        let summary_line = if cancel_code.is_some() {
            format!("Cancelled (exit {exit_code})")
        } else {
            "Dry run complete".to_string()
        };
        self.emit(AppEvent::Finished {
            exit_code,
            summary: summary_line,
        });

        Ok(RunSummary {
            mode: RunMode::Plan,
            run_id: self.run_id.clone(),
            config_path: self.config_path.clone(),
            config_display: self.config_display(),
            config_sha256,
            modules: records,
            notes,
            tally: ToolTally::default(),
            elapsed_ms,
            exit_code,
            status_json,
            failed_modules,
        })
    }

    pub fn run_status(&mut self) -> Result<RunSummary, OrchestratorError> {
        let start = Instant::now();
        let config_sha256 = compute_config_sha256(&self.config)?;
        let modules = self.take_modules();
        let mut reconciler = self.build_reconciler(true, true);

        if let Some(code) = self.cancel.exit_code() {
            return Ok(self.finish_cancelled(
                RunMode::Status,
                &config_sha256,
                Vec::new(),
                &BTreeMap::new(),
                Vec::new(),
                &[],
                ToolTally::default(),
                &reconciler,
                start,
                code,
            ));
        }

        let inv_state = self.resolve_inventory();
        let mut extra_messages = Vec::new();
        let (mut inventory, inventory_unreadable) = match inv_state {
            InventoryLoadState::Loaded(inv) => (inv, None),
            InventoryLoadState::Unreadable(reason) => {
                let msg = format!(
                    "inventory unreadable: {reason} — run with sudo or fix {}",
                    Inventory::path(&self.layout.state_dir).display()
                );
                self.emit_log(None, LogLevel::Fail, msg.clone());
                extra_messages.push(StatusMessage {
                    kind: "warning".to_string(),
                    module: "inventory".to_string(),
                    summary: "inventory unreadable".to_string(),
                    message: msg,
                });
                (Inventory::default(), Some(reason))
            }
        };
        let protected = protected_apt_packages(&self.config);

        self.emit(AppEvent::PhaseChanged {
            phase: "status".to_string(),
        });
        self.emit_config_origin();
        for warning in warn_unknown_top_level_keys(&self.config) {
            self.emit_log(None, LogLevel::Warn, warning);
        }

        let mut to_remove_idx: Vec<usize> = Vec::new();
        let mut to_apply_idx: Vec<usize> = Vec::new();
        let mut records = Vec::with_capacity(modules.len());
        let mut desired_overrides: BTreeMap<ModuleId, String> = BTreeMap::new();

        for (i, module) in modules.iter().enumerate() {
            let id = module.id();
            let last_outcome = self
                .state
                .get(&format!("module.{}.status", id.as_str()))
                .unwrap_or_default();
            if self.is_excluded(id) {
                records.push(ModuleRunRecord {
                    module: id,
                    status: ModuleStatus::Skipped,
                    detail: "excluded by filter".to_string(),
                    elapsed_ms: 0,
                    last_outcome,
                });
            } else if let Some(ref reason) = inventory_unreadable {
                reconciler.report(
                    id,
                    &format!("{}.inventory", id.as_str()),
                    None,
                    ResourceState::Unknown,
                    "readable",
                    "unreadable",
                    reason,
                    false,
                );
                records.push(ModuleRunRecord {
                    module: id,
                    status: ModuleStatus::Failed,
                    detail: "inventory unreadable — run with sudo or fix inventory.json"
                        .to_string(),
                    elapsed_ms: 0,
                    last_outcome,
                });
            } else if self.config.is_enabled(id) {
                to_apply_idx.push(i);
            } else if inventory.has_actionable_removal(id, &self.config, &protected) {
                to_remove_idx.push(i);
            } else {
                let detail = disabled_skip_detail(&inventory, id, &protected);
                records.push(ModuleRunRecord {
                    module: id,
                    status: ModuleStatus::Skipped,
                    detail,
                    elapsed_ms: 0,
                    last_outcome,
                });
            }
        }

        to_remove_idx.sort_by_key(|&i| std::cmp::Reverse(module_order_index(modules[i].id())));
        to_apply_idx.sort_by_key(|&i| module_order_index(modules[i].id()));

        let total = to_remove_idx.len() + to_apply_idx.len();
        let mut index = 0usize;
        let mut notes = Vec::new();
        let mut flags = self.flags;
        flags.verify = true;
        let mut cancel_code: Option<i32> = None;

        let schedule: Vec<(usize, bool)> = to_remove_idx
            .iter()
            .map(|&i| (i, true))
            .chain(to_apply_idx.iter().map(|&i| (i, false)))
            .collect();

        for (mod_idx, is_removal) in schedule {
            let module = &modules[mod_idx];
            let id = module.id();
            let last_status = self.state.get(&format!("module.{}.status", id.as_str()));
            let last_ts = self.state.get(&format!("module.{}.ts", id.as_str()));
            let last_outcome = last_status.clone().unwrap_or_default();

            if is_removal {
                desired_overrides.insert(id, "absent".to_string());
            }

            if let Some(code) = self.cancel.exit_code() {
                cancel_code = Some(code);
                records.push(ModuleRunRecord {
                    module: id,
                    status: ModuleStatus::NotRun,
                    detail: "interrupted".to_string(),
                    elapsed_ms: 0,
                    last_outcome,
                });
                continue;
            }

            index += 1;
            self.emit(AppEvent::ModuleStarted {
                module: id,
                index,
                total,
            });
            match (last_status.as_deref(), last_ts.as_deref()) {
                (Some(s), Some(ts)) => {
                    self.emit_log(Some(id), LogLevel::Info, format!("last run: {s} ({ts})"));
                }
                (Some(s), None) => {
                    self.emit_log(Some(id), LogLevel::Info, format!("last run: {s}"));
                }
                (None, _) => {
                    self.emit_log(
                        Some(id),
                        LogLevel::Info,
                        "last run: no record on this machine",
                    );
                }
            }

            let mod_start = Instant::now();
            self.runner.set_current_module(Some(id));
            let mut ctx = ModuleCtx::new(
                &self.config,
                &self.layout,
                &self.state,
                &mut reconciler,
                &mut inventory,
                self.runner,
                self.forge,
                &self.target_users,
                flags,
                self.events.as_ref(),
                self.system_root.clone(),
            );
            let inspect_res = if is_removal {
                module.inspect_remove(&mut ctx)
            } else {
                module.inspect(&mut ctx)
            };
            let inspect_err = match inspect_res {
                Ok(()) => None,
                Err(err) => {
                    let msg = err.to_string();
                    self.emit_log(Some(id), LogLevel::Fail, msg.clone());
                    Some(msg)
                }
            };
            let inspect_ok = inspect_err.is_none();
            let verify_res = if is_removal {
                module.verify_absent(&mut ctx)
            } else {
                module.verify(&mut ctx)
            };
            let (verify_ok, verify_err) = match verify_res {
                Ok(ok) => (ok, None),
                Err(err) => {
                    let msg = err.to_string();
                    self.emit_log(Some(id), LogLevel::Fail, msg.clone());
                    (false, Some(msg))
                }
            };
            let mod_notes = std::mem::take(&mut ctx.notes);
            notes.extend(mod_notes.iter().cloned());
            self.runner.set_current_module(None);
            let elapsed_ms = mod_start.elapsed().as_millis() as u64;

            if let Some(code) = self.cancel.exit_code() {
                cancel_code = Some(code);
            }

            let cfg_state = reconciler.module_summary(id).configuration_state;
            let cfg_bad = matches!(cfg_state.as_str(), "drifted" | "pending" | "unknown");
            let passed = inspect_ok && verify_ok && !cfg_bad;
            let (status, detail) = if is_removal {
                if let Some(err) = inspect_err.or(verify_err) {
                    (ModuleStatus::Failed, err)
                } else if cfg_state == "unknown" {
                    (
                        ModuleStatus::Failed,
                        "configuration baseline is unreadable or invalid".to_string(),
                    )
                } else if passed {
                    (ModuleStatus::Removed, "removed; verified".to_string())
                } else {
                    (ModuleStatus::PendingRemoval, "pending removal".to_string())
                }
            } else {
                classify_module_result(
                    id,
                    passed,
                    if passed {
                        ModuleOutcome::Ok
                    } else {
                        ModuleOutcome::Failed
                    },
                    &mod_notes,
                    "",
                    "verified",
                    "verification failed",
                )
            };

            self.emit(AppEvent::ModuleFinished {
                module: id,
                outcome: module_status_str(status).to_string(),
                detail: detail.clone(),
                elapsed_ms,
            });
            records.push(ModuleRunRecord {
                module: id,
                status,
                detail,
                elapsed_ms,
                last_outcome,
            });
        }

        records.sort_by_key(|r| module_order_index(r.module));

        let failed_modules: Vec<ModuleId> = records
            .iter()
            .filter(|r| matches!(r.status, ModuleStatus::Failed | ModuleStatus::NotRun))
            .map(|r| r.module)
            .collect();
        let status_json = self.build_status_json(
            &reconciler,
            &config_sha256,
            &records,
            &desired_overrides,
            &notes,
            &extra_messages,
        );
        let exit_code = cancel_code.unwrap_or(
            if has_failure_for_mode(&status_json, true) || inventory_unreadable.is_some() {
                1
            } else {
                0
            },
        );
        let elapsed_ms = start.elapsed().as_millis() as u64;

        self.emit(AppEvent::Finished {
            exit_code,
            summary: format!("Verification complete (exit {exit_code})"),
        });

        Ok(RunSummary {
            mode: RunMode::Status,
            run_id: self.run_id.clone(),
            config_path: self.config_path.clone(),
            config_display: self.config_display(),
            config_sha256,
            modules: records,
            notes,
            tally: ToolTally::default(),
            elapsed_ms,
            exit_code,
            status_json,
            failed_modules,
        })
    }

    fn take_modules(&mut self) -> Vec<Box<dyn Module>> {
        self.modules_override.take().unwrap_or_else(registry)
    }

    fn is_excluded(&self, id: ModuleId) -> bool {
        if !self.only.is_empty() && !self.only.contains(&id) {
            return true;
        }
        self.skip.contains(&id)
    }

    fn config_display(&self) -> String {
        self.config_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "embedded".to_string())
    }

    fn build_reconciler(&self, readonly: bool, verify: bool) -> Reconciler {
        let mut reconciler = Reconciler::new(
            self.layout.state_dir.clone(),
            ReconcileOptions {
                readonly,
                verify,
                force: self.flags.force,
                restore_config: self.flags.restore_config,
                accept_drift: self.flags.accept_drift,
                verbose: self.flags.verbose,
                run_id: self.run_id.clone(),
                config_path: self.config_path.clone(),
                executable: self.executable.clone(),
                target_users: self.target_users.iter().map(|u| u.name.clone()).collect(),
                cli_users_explicit: self.flags.cli_users_explicit,
            },
        );
        if let Some(ref tx) = self.events {
            reconciler = reconciler.with_events(tx.clone());
        }
        reconciler
    }

    fn build_status_json(
        &self,
        reconciler: &Reconciler,
        config_sha256: &str,
        records: &[ModuleRunRecord],
        desired_overrides: &BTreeMap<ModuleId, String>,
        notes: &[NoteRecord],
        extra_messages: &[StatusMessage],
    ) -> StatusJson {
        let inputs: Vec<ModuleReportInput> = records
            .iter()
            .map(|r| ModuleReportInput {
                module: r.module,
                status: r.status,
                detail: r.detail.clone(),
                elapsed_seconds: r.elapsed_ms as f64 / 1000.0,
                last_outcome: r.last_outcome.clone(),
                desired_state_override: desired_overrides.get(&r.module).cloned(),
            })
            .collect();
        let mut messages: Vec<StatusMessage> = notes
            .iter()
            .map(|n| StatusMessage {
                kind: match n.kind {
                    NoteKind::Action => "action",
                    NoteKind::Warning => "warning",
                    NoteKind::Session => "session",
                    NoteKind::Info => "info",
                }
                .to_string(),
                module: n.module.as_str().to_string(),
                summary: n.summary.clone(),
                message: n.message.clone(),
            })
            .collect();
        messages.extend_from_slice(extra_messages);
        reconciler.build_status_json(
            VERSION,
            &self.run_id,
            &self.config_display(),
            config_sha256,
            &inputs,
            &messages,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_cancelled(
        &self,
        mode: RunMode,
        config_sha256: &str,
        records: Vec<ModuleRunRecord>,
        desired_overrides: &BTreeMap<ModuleId, String>,
        notes: Vec<NoteRecord>,
        extra_messages: &[StatusMessage],
        tally: ToolTally,
        reconciler: &Reconciler,
        start: Instant,
        code: i32,
    ) -> RunSummary {
        let status_json = self.build_status_json(
            reconciler,
            config_sha256,
            &records,
            desired_overrides,
            &notes,
            extra_messages,
        );
        self.emit(AppEvent::Finished {
            exit_code: code,
            summary: format!("Cancelled (exit {code})"),
        });
        RunSummary {
            mode,
            run_id: self.run_id.clone(),
            config_path: self.config_path.clone(),
            config_display: self.config_display(),
            config_sha256: config_sha256.to_string(),
            modules: records,
            notes,
            tally,
            elapsed_ms: start.elapsed().as_millis() as u64,
            exit_code: code,
            status_json,
            failed_modules: Vec::new(),
        }
    }

    fn emit(&self, event: AppEvent) {
        if let Some(ref tx) = self.events {
            let _ = tx.send(event);
        }
    }

    fn emit_log(&self, module: Option<ModuleId>, level: LogLevel, message: impl Into<String>) {
        self.emit(AppEvent::LogLine {
            module,
            level,
            message: message.into(),
        });
    }

    fn emit_config_origin(&self) {
        let msg = match &self.config_path {
            Some(path) => format!("Using {}: {}", self.config_origin, path.display()),
            None => format!("Using {}", self.config_origin),
        };
        self.emit_log(None, LogLevel::Info, msg);
    }
}

fn module_order_index(id: ModuleId) -> usize {
    ModuleId::ALL.iter().position(|&m| m == id).unwrap_or(0)
}

fn held_packages_count(inventory: &Inventory, id: ModuleId, protected: &BTreeSet<String>) -> usize {
    match id {
        ModuleId::Apt => inventory
            .apt
            .installed_packages
            .iter()
            .filter(|p| is_pkg_protected(p, protected))
            .count(),
        ModuleId::Shell => inventory
            .shell
            .installed_packages
            .iter()
            .filter(|p| is_pkg_protected(p, protected))
            .count(),
        ModuleId::Yazi => {
            usize::from(inventory.yazi.installed_package && is_pkg_protected("yazi", protected))
        }
        ModuleId::GithubTools => usize::from(
            inventory.github_tools.gh_installed_package && is_pkg_protected("gh", protected),
        ),
        ModuleId::Docker => inventory
            .docker
            .installed_packages
            .iter()
            .filter(|p| is_pkg_protected(p, protected))
            .count(),
        ModuleId::GithubReleases => inventory
            .github_releases
            .items
            .values()
            .filter(|item| match &item.kind {
                ReleaseInstallKind::Binary { .. } => false,
                ReleaseInstallKind::Deb { package } => is_pkg_protected(package, protected),
            })
            .count(),
        ModuleId::Ufw => {
            usize::from(inventory.ufw.installed_package && is_pkg_protected("ufw", protected))
        }
        ModuleId::Fail2ban => usize::from(
            inventory.fail2ban.installed_package && is_pkg_protected("fail2ban", protected),
        ),
        ModuleId::Dns => {
            usize::from(inventory.dns.installed_dnsutils && is_pkg_protected("dnsutils", protected))
        }
        ModuleId::Kernel | ModuleId::Python => 0,
    }
}

fn disabled_skip_detail(
    inventory: &Inventory,
    id: ModuleId,
    protected: &BTreeSet<String>,
) -> String {
    if inventory.is_module_managed(id) {
        let held = held_packages_count(inventory, id, protected);
        if held > 0 {
            return format!("disabled; {held} pkg(s) held by enabled modules");
        }
    }
    "disabled in config".to_string()
}

fn classify_removal_result(
    module: ModuleId,
    outcome: ModuleOutcome,
    notes: &[NoteRecord],
    purge: bool,
) -> (ModuleStatus, String) {
    if outcome == ModuleOutcome::Failed {
        return (ModuleStatus::Failed, "failed".to_string());
    }
    if outcome == ModuleOutcome::Drift {
        return (
            ModuleStatus::Warned,
            "configuration drift preserved".to_string(),
        );
    }
    let action = notes
        .iter()
        .find(|n| n.module == module && n.kind == NoteKind::Action);
    let has_warning = outcome == ModuleOutcome::Warned
        || notes
            .iter()
            .any(|n| n.module == module && n.kind == NoteKind::Warning);
    let detail = if let Some(act) = action {
        if act.summary == "-" || act.summary.is_empty() {
            "removed; see required actions".to_string()
        } else {
            format!("removed; {}", act.summary)
        }
    } else if outcome == ModuleOutcome::NeedsAction {
        "removed; see required actions".to_string()
    } else if has_warning {
        "removed; see warnings".to_string()
    } else if purge {
        "purged; verified".to_string()
    } else {
        "removed; verified".to_string()
    };
    (ModuleStatus::Removed, detail)
}

fn classify_module_result(
    module: ModuleId,
    succeeded: bool,
    outcome: ModuleOutcome,
    notes: &[NoteRecord],
    configuration_state: &str,
    success_detail: &str,
    failure_detail: &str,
) -> (ModuleStatus, String) {
    if !succeeded || outcome == ModuleOutcome::Failed {
        return (ModuleStatus::Failed, failure_detail.to_string());
    }
    if configuration_state == "unknown" {
        return (
            ModuleStatus::Failed,
            "configuration baseline is unreadable or invalid".to_string(),
        );
    }
    let action = notes
        .iter()
        .find(|n| n.module == module && n.kind == NoteKind::Action);
    let warning_count = notes
        .iter()
        .filter(|n| n.module == module && n.kind == NoteKind::Warning)
        .count();
    if let Some(act) = action {
        let mut detail = if act.summary == "-" || act.summary.is_empty() {
            "see required actions".to_string()
        } else {
            act.summary.clone()
        };
        if warning_count > 0 {
            detail.push_str(&format!("; {warning_count} warning(s)"));
        }
        (ModuleStatus::NeedsAction, detail)
    } else if outcome == ModuleOutcome::NeedsAction {
        let mut detail = "action required".to_string();
        if warning_count > 0 {
            detail.push_str(&format!("; {warning_count} warning(s)"));
        }
        (ModuleStatus::NeedsAction, detail)
    } else if outcome == ModuleOutcome::Drift || configuration_state == "drifted" {
        (
            ModuleStatus::Warned,
            "configuration drift preserved".to_string(),
        )
    } else if warning_count > 0 || outcome == ModuleOutcome::Warned {
        let count = warning_count.max(1);
        (
            ModuleStatus::Warned,
            format!("{count} warning(s); see below"),
        )
    } else {
        (ModuleStatus::Ok, success_detail.to_string())
    }
}

fn module_status_str(status: ModuleStatus) -> &'static str {
    match status {
        ModuleStatus::Ok => "ok",
        ModuleStatus::Warned => "warned",
        ModuleStatus::NeedsAction => "needs_action",
        ModuleStatus::Failed => "failed",
        ModuleStatus::Skipped => "skipped",
        ModuleStatus::NotRun => "not_run",
        ModuleStatus::PendingRemoval => "pending_removal",
        ModuleStatus::Removed => "removed",
    }
}

fn reconcile_firewall_result(
    state_dir: &Path,
    run_id: &str,
    state: &StateStore,
    records: &mut [ModuleRunRecord],
    notes: &mut Vec<NoteRecord>,
) {
    let result_path = state_dir.join("firewall-result");
    let Ok(content) = fs::read_to_string(&result_path) else {
        return;
    };
    let mut parts = content.split_whitespace();
    let (Some(fw_run), Some(fw_result)) = (parts.next(), parts.next()) else {
        return;
    };
    if fw_run != run_id {
        return;
    }
    let has_ufw_warning = notes
        .iter()
        .any(|n| n.module == ModuleId::Ufw && n.kind == NoteKind::Warning);
    let mut resolved = false;
    for row in records.iter_mut() {
        if row.module != ModuleId::Ufw
            || matches!(row.status, ModuleStatus::Failed | ModuleStatus::Removed)
        {
            continue;
        }
        match fw_result {
            "rolled_back" => {
                row.status = ModuleStatus::Failed;
                row.detail = "confirmation expired; previous firewall restored".to_string();
                resolved = true;
            }
            "confirmed" => {
                if has_ufw_warning {
                    row.status = ModuleStatus::Warned;
                    row.detail = "confirmed from a new session; see warnings below".to_string();
                } else {
                    row.status = ModuleStatus::Ok;
                    row.detail = "confirmed from a new session".to_string();
                }
                resolved = true;
            }
            _ => continue,
        }
        let _ = state.set("module.ufw.status", module_status_str(row.status));
    }
    if resolved {
        notes.retain(|n| {
            !(n.module == ModuleId::Ufw
                && n.kind == NoteKind::Action
                && (n.summary.to_ascii_lowercase().contains("confirm")
                    || n.message.to_ascii_lowercase().contains("confirm firewall")))
        });
    }
}

fn read_users_from_config_file(path: Option<&Path>) -> Option<Vec<String>> {
    let path = path?;
    let content = fs::read_to_string(path).ok()?;
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
        return json
            .get("users")
            .and_then(serde_json::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            });
    }
    crate::config::load_and_validate(&content)
        .ok()
        .map(|cfg| cfg.users)
}

pub fn generate_run_id() -> String {
    format!(
        "{}-{}",
        Utc::now().format("%Y%m%dT%H%M%SZ"),
        std::process::id()
    )
}

pub fn compute_config_sha256(config: &Config) -> Result<String, OrchestratorError> {
    let encoded = serde_json::to_vec(&config.canonical_json()?)
        .map_err(|err| ConfigError::Parse(err.to_string()))?;
    let mut hasher = Sha256::new();
    hasher.update(&encoded);
    Ok(hex::encode(hasher.finalize()))
}

pub fn resolve_forge_override(
    cli_forge_url: Option<&str>,
    env_forge_url: Option<&str>,
    env_repo: Option<&str>,
    layout: &Layout,
) -> Result<Option<(String, String)>, OrchestratorError> {
    let chosen_url = cli_forge_url
        .filter(|s| !s.is_empty())
        .or_else(|| env_forge_url.filter(|s| !s.is_empty()));
    let Some(url) = chosen_url else {
        return Ok(None);
    };
    validate_forge_url(url).map_err(OrchestratorError::InvalidForgeUrl)?;
    let repo = env_repo
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            ManagedMeta::read_from(&layout.prefix)
                .ok()
                .flatten()
                .map(|m| m.repo)
        })
        .unwrap_or_else(|| DEFAULT_REPO.to_string());
    Ok(Some((url.to_string(), repo)))
}

pub fn load_failed_run(
    state: &StateStore,
    restore_config_override: bool,
    accept_drift_override: bool,
) -> Result<FailedRun, StateError> {
    let mut failed = state.load_failed_run()?;
    if restore_config_override && accept_drift_override {
        return Err(StateError::InvalidEntry(
            "--accept-drift and --restore-config are mutually exclusive".to_string(),
        ));
    }
    if restore_config_override {
        failed.restore_config = true;
        failed.accept_drift = false;
    }
    if accept_drift_override {
        if failed.force {
            return Err(StateError::InvalidEntry(
                "--accept-drift cannot override a saved --force run".to_string(),
            ));
        }
        failed.accept_drift = true;
        failed.restore_config = false;
    }
    Ok(failed)
}

pub fn warn_unknown_top_level_keys(config: &Config) -> Vec<String> {
    if config.extra.is_empty() {
        return Vec::new();
    }
    let mut known = vec!["users", "ui"];
    for id in ModuleId::ALL {
        known.push(id.as_str());
    }
    let valid = known.join(",");
    config
        .extra
        .keys()
        .map(|key| format!("Unknown top-level config key '{key}' — ignored (typo? valid: {valid})"))
        .collect()
}

pub fn load_passwd_entries(path: &Path) -> Result<Vec<TargetAccount>, ConfigError> {
    let content = fs::read_to_string(path)?;
    let mut entries = Vec::new();
    for line in content.lines() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() < 7 {
            continue;
        }
        let (Ok(uid), Ok(gid)) = (fields[2].parse::<u32>(), fields[3].parse::<u32>()) else {
            continue;
        };
        entries.push(TargetAccount {
            name: fields[0].to_string(),
            uid,
            gid,
            home: PathBuf::from(fields[5]),
            shell: fields[6].to_string(),
        });
    }
    Ok(entries)
}

pub fn infer_enabled_features(cfg: &Config) -> Vec<String> {
    let mut inferred = Vec::new();
    if cfg.shell.enabled {
        inferred.push("shell".to_string());
    }
    if cfg.docker.enabled {
        inferred.push("docker".to_string());
    }
    if cfg.python.enabled {
        inferred.push("python".to_string());
    }
    if cfg.github_releases.enabled {
        inferred.push("tools".to_string());
    }
    inferred
}

pub fn apply_setup_choices(
    base: &Config,
    is_template: bool,
    users: &[String],
    features: &[String],
) -> Result<Config, OrchestratorError> {
    let mut cfg = base.clone();
    cfg.users = users.to_vec();
    let has = |name: &str| features.iter().any(|f| f == name);
    cfg.shell.enabled = has("shell");
    cfg.docker.enabled = has("docker");
    cfg.python.enabled = has("python");
    cfg.github_releases.enabled = has("tools");
    if is_template {
        if !cfg.shell.enabled {
            if let Some(list) = cfg.apt.packages.get_mut("shell") {
                list.clear();
            }
        }
        if !cfg.python.enabled {
            if let Some(list) = cfg.apt.packages.get_mut("python") {
                list.clear();
            }
        }
    }
    Ok(cfg)
}

pub fn save_setup_config(dest: &Path, yaml: &str, run_id: &str) -> Result<(), OrchestratorError> {
    if dest.is_file() {
        let backup = PathBuf::from(format!("{}.{}.bak", dest.display(), run_id));
        fs::copy(dest, &backup).map_err(|source| OrchestratorError::Io {
            path: backup.clone(),
            source,
        })?;
        let meta = fs::metadata(dest).map_err(|source| OrchestratorError::Io {
            path: dest.to_path_buf(),
            source,
        })?;
        fs::set_permissions(&backup, meta.permissions()).map_err(|source| {
            OrchestratorError::Io {
                path: backup,
                source,
            }
        })?;
    }
    if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        let parent_existed = parent.exists();
        fs::create_dir_all(parent).map_err(|source| OrchestratorError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
        if !parent_existed {
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    write_atomic_file(dest, yaml.as_bytes(), 0o600).map_err(|source| OrchestratorError::Io {
        path: dest.to_path_buf(),
        source,
    })?;
    Ok(())
}

pub fn run_plain_setup_wizard(
    req: &SetupWizardRequest<'_>,
    reader: &mut dyn PromptReader,
    writer: &mut impl Write,
) -> Result<SetupWizardOutcome, OrchestratorError> {
    let mut users = resolve_accounts(
        &AccountSelection {
            all_users: false,
            cli_users: req.default_users.clone(),
            config_users: req.base_config.users.clone(),
        },
        req.passwd_entries,
        std::env::var("SUDO_USER").ok().as_deref(),
        &std::env::var("USER").unwrap_or_else(|_| "root".to_string()),
    )?;

    let mut features = if req.initial_features.is_empty() {
        infer_enabled_features(req.base_config)
    } else {
        req.initial_features.clone()
    };

    if !req.yes {
        let _ = writeln!(writer, "Set up this machine\n");
        let _ = writeln!(
            writer,
            "Enter accepts defaults. Type :back to go back or :quit to cancel. Timeout {}s per prompt.",
            req.timeout.as_secs()
        );
    }

    'outer: loop {
        if !req.yes {
            'accounts: loop {
                let current_accounts = users
                    .iter()
                    .map(|u| u.name.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                let prompt = format!("Accounts (comma-separated) [{current_accounts}]: ");
                let _ = write!(writer, "{prompt}");
                let _ = writer.flush();
                let answer = match reader
                    .read_line_with_timeout(&prompt, req.timeout)
                    .map_err(|source| OrchestratorError::Io {
                        path: PathBuf::from("<stdin>"),
                        source,
                    })? {
                    PromptInput::Line(s) => s.trim().to_string(),
                    PromptInput::TimedOut => {
                        let _ = writeln!(
                            writer,
                            "Setup timed out. No configuration saved or modules applied."
                        );
                        return Ok(SetupWizardOutcome::TimedOut);
                    }
                    PromptInput::Eof => {
                        let _ = writeln!(
                            writer,
                            "Input closed. No configuration saved or modules applied."
                        );
                        return Ok(SetupWizardOutcome::Cancelled);
                    }
                };
                match answer.as_str() {
                    ":quit" => {
                        let _ = writeln!(writer, "Setup cancelled");
                        return Ok(SetupWizardOutcome::Cancelled);
                    }
                    ":back" => {
                        let _ = writeln!(writer, "This is the first step. Type :quit to cancel.");
                        continue;
                    }
                    _ => {
                        let raw = if answer.is_empty() {
                            current_accounts
                        } else {
                            answer
                        };
                        match resolve_accounts(
                            &AccountSelection {
                                all_users: false,
                                cli_users: vec![raw],
                                config_users: Vec::new(),
                            },
                            req.passwd_entries,
                            None,
                            "",
                        ) {
                            Ok(resolved) => {
                                users = resolved;
                                break 'accounts;
                            }
                            Err(err) => {
                                let _ = writeln!(writer, "{err}");
                            }
                        }
                    }
                }
            }

            let _ = writeln!(writer);
            let _ = writeln!(writer, "  1  Shell     Fish and shell utilities");
            let _ = writeln!(writer, "  2  Docker    Engine, Compose and account access");
            let _ = writeln!(writer, "  3  Python    Shared pipx tools");
            let _ = writeln!(writer, "  4  Tools     GitHub release binaries");
            let _ = writeln!(writer);

            'features: loop {
                let current_features = if features.is_empty() {
                    "none".to_string()
                } else {
                    features.join(",")
                };
                let prompt = format!("Features by number or name, or none [{current_features}]: ");
                let _ = write!(writer, "{prompt}");
                let _ = writer.flush();
                let answer = match reader
                    .read_line_with_timeout(&prompt, req.timeout)
                    .map_err(|source| OrchestratorError::Io {
                        path: PathBuf::from("<stdin>"),
                        source,
                    })? {
                    PromptInput::Line(s) => s.trim().to_string(),
                    PromptInput::TimedOut => {
                        let _ = writeln!(
                            writer,
                            "Setup timed out. No configuration saved or modules applied."
                        );
                        return Ok(SetupWizardOutcome::TimedOut);
                    }
                    PromptInput::Eof => {
                        let _ = writeln!(
                            writer,
                            "Input closed. No configuration saved or modules applied."
                        );
                        return Ok(SetupWizardOutcome::Cancelled);
                    }
                };
                match answer.as_str() {
                    ":back" => continue 'outer,
                    ":quit" => {
                        let _ = writeln!(writer, "Setup cancelled");
                        return Ok(SetupWizardOutcome::Cancelled);
                    }
                    "" => break 'features,
                    "none" => {
                        features.clear();
                        break 'features;
                    }
                    other => match parse_wizard_features(other) {
                        Ok(parsed) => {
                            features = parsed;
                            break 'features;
                        }
                        Err(msg) => {
                            let _ = writeln!(writer, "{msg}");
                        }
                    },
                }
            }
        }

        let user_names: Vec<String> = users.iter().map(|u| u.name.clone()).collect();
        let config = apply_setup_choices(req.base_config, req.is_template, &user_names, &features)?;
        let yaml =
            serde_yaml_ng::to_string(&config).map_err(|err| ConfigError::Parse(err.to_string()))?;

        let _ = writeln!(writer, "\nPreview changes");
        for id in ModuleId::ALL {
            let excluded =
                (!req.only.is_empty() && !req.only.contains(&id)) || req.skip.contains(&id);
            if !excluded && config.is_enabled(id) {
                let _ = writeln!(writer, "  - {}", id.as_str());
            }
        }
        let _ = writeln!(writer, "Accounts: {}", user_names.join(","));
        let _ = writeln!(
            writer,
            "Features: {}",
            if features.is_empty() {
                "none".to_string()
            } else {
                features.join(",")
            }
        );
        if req.force {
            let _ = writeln!(writer, "Force: ON");
        }
        if req.no_upgrade {
            let _ = writeln!(writer, "No-upgrade: ON");
        }
        let _ = writeln!(
            writer,
            "\nSave configuration to: {}",
            req.dest_path.display()
        );

        if !req.yes {
            loop {
                let prompt = "Apply these changes? [y/N] (:back to edit): ";
                let _ = write!(writer, "{prompt}");
                let _ = writer.flush();
                let answer =
                    match reader
                        .read_line_with_timeout(prompt, req.timeout)
                        .map_err(|source| OrchestratorError::Io {
                            path: PathBuf::from("<stdin>"),
                            source,
                        })? {
                        PromptInput::Line(s) => s.trim().to_string(),
                        PromptInput::TimedOut => {
                            let _ = writeln!(
                                writer,
                                "Setup timed out. No configuration saved or modules applied."
                            );
                            return Ok(SetupWizardOutcome::TimedOut);
                        }
                        PromptInput::Eof => {
                            let _ = writeln!(
                                writer,
                                "Input closed. No configuration saved or modules applied."
                            );
                            return Ok(SetupWizardOutcome::Cancelled);
                        }
                    };
                match answer.as_str() {
                    "y" | "Y" | "yes" | "YES" => break,
                    ":back" => continue 'outer,
                    "" | "n" | "N" | "no" | "NO" | ":quit" => {
                        let _ = writeln!(
                            writer,
                            "Setup cancelled. No configuration saved or modules applied."
                        );
                        return Ok(SetupWizardOutcome::Cancelled);
                    }
                    _ => {
                        let _ = writeln!(writer, "Choose yes, no or :back.");
                    }
                }
            }
        }

        save_setup_config(req.dest_path, &yaml, req.run_id)?;
        return Ok(SetupWizardOutcome::Confirmed {
            yaml,
            config: Box::new(config),
            users,
            features,
            saved_path: req.dest_path.to_path_buf(),
        });
    }
}

fn parse_wizard_features(raw: &str) -> Result<Vec<String>, String> {
    let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty()
        || compact.starts_with(',')
        || compact.ends_with(',')
        || compact.contains(",,")
    {
        return Err("Choose one or more features, or none".to_string());
    }
    let mut selected = Vec::new();
    for token in compact.split(',') {
        let canonical = match token {
            "1" | "shell" => "shell",
            "2" | "docker" => "docker",
            "3" | "python" => "python",
            "4" | "tools" => "tools",
            other => {
                return Err(format!(
                    "Unknown feature '{other}'. Choose 1–4, a feature name or none."
                ));
            }
        };
        if !selected.iter().any(|s: &String| s == canonical) {
            selected.push(canonical.to_string());
        }
    }
    Ok(selected)
}

pub fn run_list_modules(
    config: &Config,
    source_label: &str,
    only: &[ModuleId],
    skip: &[ModuleId],
    out: &mut impl Write,
    use_color: bool,
) -> io::Result<()> {
    let (reset, bold, dim, cyan, green, yellow) = if use_color {
        (
            "\x1b[0m", "\x1b[1m", "\x1b[2m", "\x1b[36m", "\x1b[32m", "\x1b[33m",
        )
    } else {
        ("", "", "", "", "", "")
    };

    writeln!(
        out,
        "\n{bold}Modules{reset} {dim}from{reset} {cyan}{source_label}{reset}"
    )?;
    writeln!(out, "{}", "-".repeat(60))?;

    let mut on_count = 0usize;
    let mut off_count = 0usize;
    let mut filtered_count = 0usize;
    for id in ModuleId::ALL {
        let excluded = (!only.is_empty() && !only.contains(&id)) || skip.contains(&id);
        let name = id.as_str();
        if excluded {
            filtered_count += 1;
            writeln!(
                out,
                "  {yellow}{:<5}{reset} {name:<18} {dim}excluded by --only/--skip{reset}",
                "[--]"
            )?;
        } else if config.is_enabled(id) {
            on_count += 1;
            writeln!(
                out,
                "  {green}{:<5}{reset} {bold}{name:<18}{reset} {dim}enabled in config{reset}",
                "[on]"
            )?;
        } else {
            off_count += 1;
            writeln!(
                out,
                "  {dim}{:<5} {name:<18} disabled in config{reset}",
                "[off]"
            )?;
        }
    }

    writeln!(out, "{}", "-".repeat(60))?;
    writeln!(
        out,
        "  {green}on{reset}: {on_count}   {dim}off{reset}: {off_count}   {yellow}filtered{reset}: {filtered_count}"
    )?;
    Ok(())
}

pub fn run_write_default_config(
    dir: &Path,
    out: &mut impl Write,
) -> Result<PathBuf, OrchestratorError> {
    let target = dir.join("vm-init.yml");
    if fs::symlink_metadata(&target).is_ok() {
        return Err(OrchestratorError::ConfigExists(target));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&target)
        .map_err(|source| {
            if source.kind() == io::ErrorKind::AlreadyExists {
                OrchestratorError::ConfigExists(target.clone())
            } else {
                OrchestratorError::Io {
                    path: target.clone(),
                    source,
                }
            }
        })?;
    if let Err(source) = file.write_all(default_yaml().as_bytes()) {
        drop(file);
        let _ = fs::remove_file(&target);
        return Err(OrchestratorError::Io {
            path: target,
            source,
        });
    }
    let _ = fs::set_permissions(&target, fs::Permissions::from_mode(0o644));
    let _ = writeln!(out, "Wrote default config to {}", target.display());
    let _ = writeln!(out, "\n  Next: edit {}, then run:", target.display());
    let _ = writeln!(out, "    sudo vm-init apply --config {}", target.display());
    Ok(target)
}

pub fn run_prepare(out: &mut impl Write) -> io::Result<()> {
    writeln!(
        out,
        "No external configuration prerequisites (yq/jq/python3) are needed in vm-init v{VERSION}."
    )
}
