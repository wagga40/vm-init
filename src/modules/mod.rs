pub mod apt;
pub mod dns;
pub mod docker;
pub mod fail2ban;
pub mod github_releases;
pub mod github_tools;
pub mod kernel;
pub mod python;
pub mod recover_dns;
pub mod shell;
pub mod ufw;
pub mod yazi;

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::Result;
use crossbeam_channel::Sender;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::config::accounts::TargetAccount;
use crate::config::{Config, ModuleId};
use crate::events::{AppEvent, LogLevel, NoteKind};
use crate::forge::ForgeClient;
use crate::inventory::Inventory;
use crate::layout::Layout;
use crate::reconcile::repository::{self, RepositorySpec};
use crate::reconcile::{CmdExec, CmdOutput, ReconcileAction, ReconcileError, Reconciler};
use crate::runtime::apt::{apt_available, apt_candidates};
use crate::runtime::CommandRunner;
use crate::state::StateStore;

#[derive(Debug, Error)]
pub enum ModuleError {
    #[error("Missing required command(s): {0}")]
    MissingCommand(String),
    #[error("Command failed ({command}): {message}")]
    CommandFailed { command: String, message: String },
    #[error("{0}")]
    InvalidGrubValue(String),
    #[error("Failed to download {url}: {message}")]
    DownloadFailed { url: String, message: String },
    #[error("Verification failed: {0}")]
    VerificationFailed(String),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModuleOutcome {
    Ok,
    Warned,
    NeedsAction,
    Drift,
    Failed,
}

impl ModuleOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            ModuleOutcome::Ok => "ok",
            ModuleOutcome::Warned => "warned",
            ModuleOutcome::NeedsAction => "needs_action",
            ModuleOutcome::Drift => "drift",
            ModuleOutcome::Failed => "failed",
        }
    }
}

impl fmt::Display for ModuleOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModuleFlags {
    pub force: bool,
    pub no_upgrade: bool,
    pub restore_config: bool,
    pub accept_drift: bool,
    pub dry_run: bool,
    pub verify: bool,
    pub verbose: bool,
    pub purge: bool,
    pub cli_users_explicit: bool,
}

impl ModuleFlags {
    pub fn should_force(&self) -> bool {
        self.force
    }

    /// Upgrade-aware mode is on by default; `--no-upgrade` disables it.
    /// Callers check `should_force()` first because `--force` always wins.
    pub fn should_upgrade(&self) -> bool {
        !self.no_upgrade
    }

    pub fn is_readonly(&self) -> bool {
        self.dry_run || self.verify
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolTally {
    pub installed: usize,
    pub upgraded: usize,
    pub removed: usize,
    pub current: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteRecord {
    pub kind: NoteKind,
    pub module: ModuleId,
    pub summary: String,
    pub message: String,
}

pub trait Module {
    fn id(&self) -> ModuleId;
    fn description(&self) -> &'static str;
    fn inspect(&self, ctx: &mut ModuleCtx<'_>) -> Result<()>;
    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>>;
    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome>;
    fn verify(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool>;

    fn inspect_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<()>;
    fn plan_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>>;
    fn remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome>;
    fn verify_absent(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool>;
}

pub struct ModuleCtx<'a> {
    pub config: &'a Config,
    pub layout: &'a Layout,
    pub state: &'a StateStore,
    pub reconciler: &'a mut Reconciler,
    pub inventory: &'a mut Inventory,
    pub runner: &'a dyn CommandRunner,
    pub forge: Option<&'a ForgeClient>,
    pub target_users: &'a [TargetAccount],
    pub flags: ModuleFlags,
    pub events: Option<&'a Sender<AppEvent>>,
    pub notes: Vec<NoteRecord>,
    pub tally: ToolTally,
    pub apt_blocked: bool,
    pub apt_failed: bool,
    pub system_root: Option<PathBuf>,
    pub grub_defaults_path: Option<PathBuf>,
    pub proc_cmdline_path: Option<PathBuf>,
    pub previous_config_users: Option<Vec<String>>,
}

impl<'a> ModuleCtx<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: &'a Config,
        layout: &'a Layout,
        state: &'a StateStore,
        reconciler: &'a mut Reconciler,
        inventory: &'a mut Inventory,
        runner: &'a dyn CommandRunner,
        forge: Option<&'a ForgeClient>,
        target_users: &'a [TargetAccount],
        flags: ModuleFlags,
        events: Option<&'a Sender<AppEvent>>,
        system_root: Option<PathBuf>,
    ) -> Self {
        Self {
            config,
            layout,
            state,
            reconciler,
            inventory,
            runner,
            forge,
            target_users,
            flags,
            events,
            notes: Vec::new(),
            tally: ToolTally::default(),
            apt_blocked: false,
            apt_failed: false,
            system_root,
            grub_defaults_path: None,
            proc_cmdline_path: None,
            previous_config_users: None,
        }
    }

    pub fn system_path(&self, abs_path: &str) -> PathBuf {
        match &self.system_root {
            Some(root) => root.join(abs_path.trim_start_matches('/')),
            None => PathBuf::from(abs_path),
        }
    }

    pub fn grub_defaults_path(&self) -> PathBuf {
        self.grub_defaults_path
            .clone()
            .unwrap_or_else(|| self.system_path("/etc/default/grub"))
    }

    pub fn proc_cmdline_path(&self) -> PathBuf {
        self.proc_cmdline_path
            .clone()
            .unwrap_or_else(|| self.system_path("/proc/cmdline"))
    }

    pub fn add_note(
        &mut self,
        kind: NoteKind,
        module: ModuleId,
        summary: impl Into<String>,
        message: impl Into<String>,
    ) {
        let summary = sanitize_note_field(&summary.into());
        let message = sanitize_note_field(&message.into());
        let record = NoteRecord {
            kind,
            module,
            summary: summary.clone(),
            message: message.clone(),
        };
        if !self.notes.contains(&record) {
            self.notes.push(record);
        }
        if let Some(tx) = self.events {
            let _ = tx.send(AppEvent::Note {
                module: Some(module),
                kind,
                summary,
                message,
            });
        }
    }

    pub fn emit_log(&self, module: Option<ModuleId>, level: LogLevel, message: impl Into<String>) {
        if let Some(tx) = self.events {
            let _ = tx.send(AppEvent::LogLine {
                module,
                level,
                message: message.into(),
            });
        }
    }

    pub fn emit_step(&self, module: Option<ModuleId>, message: impl Into<String>) {
        if let Some(tx) = self.events {
            let _ = tx.send(AppEvent::Step {
                module,
                message: message.into(),
            });
        }
    }

    pub fn emit_warn(&mut self, module: ModuleId, message: impl Into<String>) {
        let msg = message.into();
        self.add_note(NoteKind::Warning, module, "-", msg.clone());
        self.emit_log(Some(module), LogLevel::Warn, msg);
    }

    pub fn record_installed(&mut self, module: ModuleId, name: &str, version: Option<&str>) {
        self.tally.installed += 1;
        let msg = match version.filter(|v| !v.is_empty()) {
            Some(ver) => format!("{name} installed {ver}"),
            None => format!("{name} installed"),
        };
        self.emit_log(Some(module), LogLevel::Installed, msg);
    }

    pub fn record_upgraded(
        &mut self,
        module: ModuleId,
        name: &str,
        old: Option<&str>,
        new: Option<&str>,
    ) {
        self.tally.upgraded += 1;
        let msg = match (old.filter(|v| !v.is_empty()), new.filter(|v| !v.is_empty())) {
            (Some(prev), Some(next)) => format!("{name} upgraded {prev} → {next}"),
            _ => format!("{name} upgraded"),
        };
        self.emit_log(Some(module), LogLevel::Upgraded, msg);
    }

    pub fn record_current(&mut self, module: ModuleId, name: &str, version: Option<&str>) {
        self.tally.current += 1;
        let msg = match version.filter(|v| !v.is_empty()) {
            Some(ver) => format!("{name} up to date ({ver})"),
            None => format!("{name} up to date"),
        };
        self.emit_log(Some(module), LogLevel::Current, msg);
    }

    pub fn record_removed(&mut self, module: ModuleId, name: &str, detail: Option<&str>) {
        self.tally.removed += 1;
        let msg = match detail.filter(|d| !d.is_empty()) {
            Some(d) => format!("{name} removed ({d})"),
            None => format!("{name} removed"),
        };
        self.emit_log(Some(module), LogLevel::Removed, msg);
    }

    pub fn outcome_since(&self, module: ModuleId, note_start: usize) -> ModuleOutcome {
        let slice = self.notes.get(note_start..).unwrap_or(&[]);
        let has_action = slice
            .iter()
            .any(|n| n.module == module && n.kind == NoteKind::Action);
        if has_action {
            return ModuleOutcome::NeedsAction;
        }
        let has_warning = slice
            .iter()
            .any(|n| n.module == module && n.kind == NoteKind::Warning);
        if has_warning {
            ModuleOutcome::Warned
        } else {
            ModuleOutcome::Ok
        }
    }

    pub fn is_legacy(&self, module: ModuleId) -> bool {
        self.state
            .get(&format!("module.{}.status", module.as_str()))
            .is_some_and(|status| status != "removed" && status != "skipped")
    }

    pub fn is_account_legacy(&self, module: ModuleId, user: &str) -> bool {
        if !self.is_legacy(module) {
            return false;
        }
        if let Some(ref users) = self.previous_config_users {
            return users.iter().any(|u| u == user);
        }
        let Some(previous_path) = self.state.get("last.config") else {
            return false;
        };
        let Ok(content) = std::fs::read_to_string(&previous_path) else {
            return false;
        };
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
            return json
                .get("users")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(user)));
        }
        crate::config::load_and_validate(&content)
            .map(|cfg| cfg.users.iter().any(|u| u == user))
            .unwrap_or(false)
    }

    pub fn download_file(&self, url: &str, dest: &Path, label: &str) -> Result<()> {
        if let Some(client) = self.forge {
            client.download_to_file(url, dest, label).map_err(|err| {
                ModuleError::DownloadFailed {
                    url: url.to_string(),
                    message: err.to_string(),
                }
            })?;
            Ok(())
        } else {
            self.runner
                .as_cmd_exec()
                .download_file(url, dest)
                .map_err(|err| ModuleError::DownloadFailed {
                    url: url.to_string(),
                    message: err.to_string(),
                })?;
            Ok(())
        }
    }

    pub fn reconcile_repository(
        &mut self,
        spec: &RepositorySpec<'_>,
    ) -> std::result::Result<ReconcileAction, ReconcileError> {
        let cmd = CtxCmdExec {
            runner: self.runner,
            forge: self.forge,
            label: format!("{} signing key", spec.module.as_str()),
        };
        repository::reconcile_repository(self.reconciler, &cmd, spec)
    }
}

struct CtxCmdExec<'a> {
    runner: &'a dyn CommandRunner,
    forge: Option<&'a ForgeClient>,
    label: String,
}

impl CmdExec for CtxCmdExec<'_> {
    fn run_capture(
        &self,
        program: &str,
        args: &[&str],
    ) -> std::result::Result<CmdOutput, ReconcileError> {
        self.runner.as_cmd_exec().run_capture(program, args)
    }

    fn run_status(&self, program: &str, args: &[&str]) -> std::result::Result<i32, ReconcileError> {
        self.runner.as_cmd_exec().run_status(program, args)
    }

    fn is_installed(&self, program: &str) -> bool {
        self.runner.as_cmd_exec().is_installed(program)
    }

    fn download_file(&self, url: &str, dest: &Path) -> std::result::Result<(), ReconcileError> {
        if let Some(client) = self.forge {
            client
                .download_to_file(url, dest, &self.label)
                .map(|_| ())
                .map_err(|err| ReconcileError::CommandFailed {
                    command: format!("download {url}"),
                    message: err.to_string(),
                })
        } else {
            self.runner.as_cmd_exec().download_file(url, dest)
        }
    }
}

/// Registered modules in canonical execution order.
pub fn registry() -> Vec<Box<dyn Module>> {
    vec![
        Box::new(apt::AptModule),
        Box::new(ufw::UfwModule),
        Box::new(fail2ban::Fail2banModule),
        Box::new(kernel::KernelModule),
        Box::new(dns::DnsModule),
        Box::new(docker::DockerModule),
        Box::new(python::PythonModule),
        Box::new(github_tools::GithubToolsModule),
        Box::new(github_releases::GithubReleasesModule),
        Box::new(yazi::YaziModule),
        Box::new(shell::ShellModule),
    ]
}

/// Evaluates whether a pending module is blocked by an earlier APT failure.
/// Matches `vm-init.sh` dependency checks verbatim.
pub fn blocked_reason(id: ModuleId, ctx: &ModuleCtx<'_>) -> Option<String> {
    if ctx.apt_blocked {
        match id {
            ModuleId::Docker | ModuleId::Yazi | ModuleId::Shell => {
                return Some("package manager unavailable".to_string());
            }
            ModuleId::Ufw => {
                if !ctx.runner.is_installed("ufw") {
                    return Some("ufw needs APT".to_string());
                }
            }
            ModuleId::Fail2ban => {
                if !ctx.runner.is_installed("fail2ban-client") || ctx.flags.should_force() {
                    return Some("fail2ban needs APT".to_string());
                }
            }
            ModuleId::Dns => {
                if !ctx.runner.is_installed("dig") {
                    return Some("DNS tools need APT".to_string());
                }
            }
            ModuleId::GithubTools if ctx.config.github_tools.gh => {
                return Some("GitHub CLI needs APT".to_string());
            }
            _ => {}
        }
    }
    if id == ModuleId::Python && ctx.apt_failed && !ctx.runner.is_installed("pipx") {
        return Some("pipx missing after APT failure".to_string());
    }
    None
}

fn sanitize_note_field(value: &str) -> String {
    value.replace(['\t', '\n', '\r'], " ")
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Snapshot files, symlinks, or directories under `<snapshot>/files` with a
/// `<snapshot>/paths` manifest matching v1 `modules/_safety.sh`.
pub(crate) fn snapshot_paths(snapshot: &Path, paths: &[PathBuf]) -> Result<()> {
    let files_root = snapshot.join("files");
    fs::create_dir_all(&files_root).map_err(|source| ModuleError::Io {
        path: files_root.clone(),
        source,
    })?;
    fs::set_permissions(snapshot, fs::Permissions::from_mode(0o700)).map_err(|source| {
        ModuleError::Io {
            path: snapshot.to_path_buf(),
            source,
        }
    })?;

    let mut manifest = String::new();
    for path in paths {
        let raw = path.to_string_lossy();
        if !path.is_absolute() || path == Path::new("/") || raw.contains('\n') {
            return Err(
                ModuleError::VerificationFailed(format!("Invalid snapshot path: {raw}")).into(),
            );
        }
        match fs::symlink_metadata(path) {
            Ok(_) => {
                let dest = files_root.join(raw.trim_start_matches('/'));
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).map_err(|source| ModuleError::Io {
                        path: parent.to_path_buf(),
                        source,
                    })?;
                }
                copy_entry_preserving(path, &dest)
                    .map_err(|source| ModuleError::Io { path: dest, source })?;
                manifest.push_str(&format!("present {raw}\n"));
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                manifest.push_str(&format!("absent {raw}\n"));
            }
            Err(source) => {
                return Err(ModuleError::Io {
                    path: path.to_path_buf(),
                    source,
                }
                .into());
            }
        }
    }

    let paths_file = snapshot.join("paths");
    fs::write(&paths_file, manifest.as_bytes()).map_err(|source| ModuleError::Io {
        path: paths_file,
        source,
    })?;
    Ok(())
}

/// Restore paths recorded in `<snapshot>/paths`, continuing across individual
/// failures and returning an error if any restoration step failed.
pub(crate) fn restore_paths(snapshot: &Path) -> Result<()> {
    let manifest_path = snapshot.join("paths");
    let manifest = fs::read_to_string(&manifest_path).map_err(|source| ModuleError::Io {
        path: manifest_path,
        source,
    })?;
    let files_root = snapshot.join("files");
    let mut first_err: Option<anyhow::Error> = None;

    for line in manifest.lines() {
        let Some((state, raw_path)) = line.split_once(' ') else {
            continue;
        };
        let target = PathBuf::from(raw_path);
        if !target.is_absolute() || target == Path::new("/") {
            if first_err.is_none() {
                first_err = Some(
                    ModuleError::VerificationFailed(format!(
                        "Invalid path in snapshot manifest: {raw_path}"
                    ))
                    .into(),
                );
            }
            continue;
        }
        if let Err(err) = remove_entry_if_exists(&target) {
            if first_err.is_none() {
                first_err = Some(
                    ModuleError::Io {
                        path: target.clone(),
                        source: err,
                    }
                    .into(),
                );
            }
            continue;
        }
        if state == "present" {
            let saved = files_root.join(raw_path.trim_start_matches('/'));
            if let Some(parent) = target.parent() {
                if let Err(source) = fs::create_dir_all(parent) {
                    if first_err.is_none() {
                        first_err = Some(
                            ModuleError::Io {
                                path: parent.to_path_buf(),
                                source,
                            }
                            .into(),
                        );
                    }
                    continue;
                }
            }
            if let Err(source) = copy_entry_preserving(&saved, &target) {
                if first_err.is_none() {
                    first_err = Some(
                        ModuleError::Io {
                            path: target,
                            source,
                        }
                        .into(),
                    );
                }
            }
        }
    }

    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn remove_entry_if_exists(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) fn copy_entry_preserving(src: &Path, dest: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        let _ = remove_entry_if_exists(dest);
        std::os::unix::fs::symlink(target, dest)
    } else if meta.file_type().is_dir() {
        fs::create_dir_all(dest)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let child_dest = dest.join(entry.file_name());
            copy_entry_preserving(&entry.path(), &child_dest)?;
        }
        fs::set_permissions(dest, meta.permissions())
    } else {
        fs::copy(src, dest)?;
        fs::set_permissions(dest, meta.permissions())
    }
}

pub(crate) fn require_commands(ctx: &ModuleCtx<'_>, module: ModuleId, cmds: &[&str]) -> Result<()> {
    let missing: Vec<&str> = cmds
        .iter()
        .copied()
        .filter(|cmd| !ctx.runner.is_installed(cmd))
        .collect();
    if !missing.is_empty() {
        let joined = missing.join(" ");
        ctx.emit_log(
            Some(module),
            LogLevel::Fail,
            format!("Missing required command(s): {joined}"),
        );
        ctx.emit_log(
            Some(module),
            LogLevel::Info,
            "Install them first, or run the apt module before this module.",
        );
        return Err(ModuleError::MissingCommand(joined).into());
    }
    Ok(())
}

pub(crate) fn apt_installed_version(
    runner: &dyn CommandRunner,
    pkg: &str,
) -> Result<Option<String>> {
    let out = runner.probe("dpkg-query", &["-W", "-f=${Status}\t${Version}\n", pkg])?;
    if !out.success() {
        return Ok(None);
    }
    for line in out.stdout.lines() {
        if let Some((status, version)) = line.split_once('\t') {
            let trimmed = version.trim();
            if status.trim() == "install ok installed" && !trimmed.is_empty() {
                return Ok(Some(trimmed.to_string()));
            }
        }
    }
    Ok(None)
}

pub(crate) fn apt_is_installed(runner: &dyn CommandRunner, pkg: &str) -> Result<bool> {
    let out = runner.probe("dpkg-query", &["-W", "-f=${Status}", pkg])?;
    Ok(out.success() && out.stdout.trim() == "install ok installed")
}

pub(crate) fn ensure_apt_packages(ctx: &ModuleCtx<'_>, pkgs: &[&str]) -> Result<()> {
    let mut needed = Vec::new();
    for &pkg in pkgs {
        if ctx.flags.should_force()
            || ctx.flags.should_upgrade()
            || !apt_is_installed(ctx.runner, pkg)?
        {
            needed.push(pkg);
        }
    }
    if needed.is_empty() {
        return Ok(());
    }
    let mut args = vec!["install", "-y", "-q"];
    if ctx.flags.should_force() {
        args.push("--reinstall");
    }
    args.extend_from_slice(&needed);
    let out = ctx.runner.run_apt(&args)?;
    if !out.success() {
        return Err(ModuleError::CommandFailed {
            command: format!("apt-get {}", args.join(" ")),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }
    Ok(())
}

pub(crate) fn apt_install_with_report(
    ctx: &mut ModuleCtx<'_>,
    module: ModuleId,
    pkg: &str,
    name: &str,
) -> Result<()> {
    let pre = apt_installed_version(ctx.runner, pkg)?;

    if pre.is_none() {
        let out = ctx.runner.run_apt(&["install", "-y", "-q", pkg])?;
        if !out.success() {
            ctx.emit_log(
                Some(module),
                LogLevel::Fail,
                format!("Failed to install {pkg}"),
            );
            return Err(ModuleError::CommandFailed {
                command: format!("apt-get install -y -q {pkg}"),
                message: out.stderr.trim().to_string(),
            }
            .into());
        }
        let post = apt_installed_version(ctx.runner, pkg)?;
        ctx.record_installed(module, name, Some(post.as_deref().unwrap_or("?")));
        return Ok(());
    }

    if ctx.flags.should_force() {
        let out = ctx
            .runner
            .run_apt(&["install", "-y", "-q", "--reinstall", pkg])?;
        if !out.success() {
            ctx.emit_log(
                Some(module),
                LogLevel::Fail,
                format!("Failed to reinstall {pkg}"),
            );
            return Err(ModuleError::CommandFailed {
                command: format!("apt-get install -y -q --reinstall {pkg}"),
                message: out.stderr.trim().to_string(),
            }
            .into());
        }
        let post = apt_installed_version(ctx.runner, pkg)?;
        ctx.record_installed(module, name, Some(post.as_deref().unwrap_or("?")));
        return Ok(());
    }

    let pre_ver = pre.as_deref().unwrap_or("");
    if ctx.flags.should_upgrade() {
        let out = ctx.runner.run_apt(&["install", "-y", "-q", pkg])?;
        if !out.success() {
            ctx.emit_log(
                Some(module),
                LogLevel::Fail,
                format!("Failed to upgrade {pkg}"),
            );
            return Err(ModuleError::CommandFailed {
                command: format!("apt-get install -y -q {pkg}"),
                message: out.stderr.trim().to_string(),
            }
            .into());
        }
        let post = apt_installed_version(ctx.runner, pkg)?;
        match post.as_deref() {
            Some(post_ver) if post_ver != pre_ver => {
                ctx.record_upgraded(module, name, Some(pre_ver), Some(post_ver));
            }
            _ => ctx.record_current(module, name, Some(pre_ver)),
        }
        return Ok(());
    }

    ctx.record_current(module, name, Some(pre_ver));
    Ok(())
}

pub(crate) fn apt_install_group_with_report(
    ctx: &mut ModuleCtx<'_>,
    module: ModuleId,
    name: &str,
    primary: &str,
    pkgs: &[&str],
) -> Result<()> {
    let pre = apt_installed_version(ctx.runner, primary)?;

    if pre.is_none() {
        let mut args = vec!["install", "-y", "-q"];
        args.extend_from_slice(pkgs);
        let out = ctx.runner.run_apt(&args)?;
        if !out.success() {
            ctx.emit_log(
                Some(module),
                LogLevel::Fail,
                format!("Failed to install {name}"),
            );
            return Err(ModuleError::CommandFailed {
                command: format!("apt-get {}", args.join(" ")),
                message: out.stderr.trim().to_string(),
            }
            .into());
        }
        let post = apt_installed_version(ctx.runner, primary)?;
        ctx.record_installed(module, name, Some(post.as_deref().unwrap_or("?")));
        return Ok(());
    }

    if ctx.flags.should_force() {
        let mut args = vec!["install", "-y", "-q", "--reinstall"];
        args.extend_from_slice(pkgs);
        let out = ctx.runner.run_apt(&args)?;
        if !out.success() {
            ctx.emit_log(
                Some(module),
                LogLevel::Fail,
                format!("Failed to reinstall {name}"),
            );
            return Err(ModuleError::CommandFailed {
                command: format!("apt-get {}", args.join(" ")),
                message: out.stderr.trim().to_string(),
            }
            .into());
        }
        let post = apt_installed_version(ctx.runner, primary)?;
        ctx.record_installed(module, name, Some(post.as_deref().unwrap_or("?")));
        return Ok(());
    }

    let pre_ver = pre.as_deref().unwrap_or("");
    if ctx.flags.should_upgrade() {
        let mut args = vec!["install", "-y", "-q"];
        args.extend_from_slice(pkgs);
        let out = ctx.runner.run_apt(&args)?;
        if !out.success() {
            ctx.emit_log(
                Some(module),
                LogLevel::Fail,
                format!("Failed to upgrade {name}"),
            );
            return Err(ModuleError::CommandFailed {
                command: format!("apt-get {}", args.join(" ")),
                message: out.stderr.trim().to_string(),
            }
            .into());
        }
        let post = apt_installed_version(ctx.runner, primary)?;
        match post.as_deref() {
            Some(post_ver) if post_ver != pre_ver => {
                ctx.record_upgraded(module, name, Some(pre_ver), Some(post_ver));
            }
            _ => ctx.record_current(module, name, Some(pre_ver)),
        }
        return Ok(());
    }

    ensure_apt_packages(ctx, pkgs)?;
    ctx.record_current(module, name, Some(pre_ver));
    Ok(())
}

pub(crate) fn user_in_group(runner: &dyn CommandRunner, user: &str, group: &str) -> Result<bool> {
    let out = runner.probe("id", &["-nG", user])?;
    if !out.success() {
        return Ok(false);
    }
    Ok(out.stdout.split_whitespace().any(|g| g == group))
}

pub(crate) fn lsb_release_codename(runner: &dyn CommandRunner) -> Result<String> {
    let out = runner.probe("lsb_release", &["-cs"])?;
    if !out.success() {
        return Err(ModuleError::CommandFailed {
            command: "lsb_release -cs".to_string(),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }
    let trimmed = out.stdout.trim();
    if trimmed.is_empty() {
        return Err(ModuleError::CommandFailed {
            command: "lsb_release -cs".to_string(),
            message: "empty Ubuntu codename".to_string(),
        }
        .into());
    }
    Ok(trimmed.to_string())
}

pub(crate) fn plan_apt_packages(ctx: &ModuleCtx<'_>, pkgs: &[&str]) -> Result<Vec<String>> {
    if pkgs.is_empty() {
        return Ok(Vec::new());
    }
    let mut lines = Vec::new();
    let candidates = if ctx.runner.is_installed("apt-cache") {
        apt_candidates(ctx.runner, pkgs).unwrap_or_default()
    } else {
        Default::default()
    };
    let mut missing = Vec::new();
    let mut unavailable = Vec::new();
    for &pkg in pkgs {
        let installed = if ctx.runner.is_installed("dpkg-query") {
            apt_is_installed(ctx.runner, pkg).unwrap_or(false)
        } else {
            false
        };
        if installed {
            continue;
        }
        if ctx.runner.is_installed("apt-cache") {
            let candidate = candidates.get(pkg).map(String::as_str).unwrap_or("");
            if apt_available(ctx.runner, pkg, Some(candidate)).unwrap_or(false) {
                missing.push(pkg);
            } else {
                unavailable.push(pkg);
            }
        } else {
            missing.push(pkg);
        }
    }
    if !missing.is_empty() {
        lines.push(format!(
            "Would install missing packages: {}",
            missing.join(", ")
        ));
    }
    if !unavailable.is_empty() {
        lines.push(format!(
            "Unavailable on this release (would skip): {}",
            unavailable.join(", ")
        ));
    }
    if missing.is_empty() && unavailable.is_empty() {
        lines.push("All listed APT packages are currently installed".to_string());
    }
    Ok(lines)
}

const ESSENTIAL_OS_PACKAGES: [&str; 8] = [
    "apt",
    "dpkg",
    "bash",
    "sudo",
    "openssh-server",
    "systemd",
    "libc6",
    "coreutils",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AptRemoveReport {
    pub removed: Vec<String>,
    pub protected_blocked: Vec<String>,
    pub cascade_blocked: Vec<(String, Vec<String>)>,
}

/// Returns packages that must never be removed given the full desired config
/// (ignoring `--only`/`--skip` filters): essential OS packages plus dependencies
/// of every still-enabled module.
pub fn protected_apt_packages(config: &Config) -> BTreeSet<String> {
    let mut protected: BTreeSet<String> = ESSENTIAL_OS_PACKAGES
        .iter()
        .map(|&pkg| pkg.to_string())
        .collect();

    for id in ModuleId::ALL {
        if !config.is_enabled(id) {
            continue;
        }
        match id {
            ModuleId::Apt => {
                protected.extend(apt::configured_packages(config));
            }
            ModuleId::Shell => {
                protected.extend(shell::shell_required_packages(&config.shell));
            }
            ModuleId::Docker => {
                protected.extend(docker::DOCKER_PREREQS.iter().map(|&p| p.to_string()));
                protected.extend(docker::DOCKER_PACKAGES.iter().map(|&p| p.to_string()));
            }
            ModuleId::Yazi => {
                protected.extend(yazi::YAZI_PREREQS.iter().map(|&p| p.to_string()));
                protected.insert("yazi".to_string());
            }
            ModuleId::GithubTools => {
                if config.github_tools.gh {
                    protected.extend(github_tools::GH_PREREQS.iter().map(|&p| p.to_string()));
                    protected.insert("gh".to_string());
                }
            }
            ModuleId::Python => {
                protected.insert("pipx".to_string());
            }
            ModuleId::Ufw => {
                protected.insert("ufw".to_string());
            }
            ModuleId::Fail2ban => {
                protected.insert("fail2ban".to_string());
            }
            ModuleId::Dns => {
                protected.insert("dnsutils".to_string());
                protected.insert("systemd-resolved".to_string());
            }
            ModuleId::Kernel | ModuleId::GithubReleases => {}
        }
    }

    protected
}

/// Parses `Remv <pkg> ...` and `Purg <pkg> ...` action lines from `apt-get -s` output,
/// preserving first-seen order without duplicates.
pub fn parse_apt_simulated_removals(stdout: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim_start();
        let rest = trimmed
            .strip_prefix("Remv ")
            .or_else(|| trimmed.strip_prefix("Purg "));
        let Some(pkg) = rest.and_then(|s| s.split_whitespace().next()) else {
            continue;
        };
        if !pkg.is_empty() && seen.insert(pkg.to_string()) {
            out.push(pkg.to_string());
        }
    }
    out
}

pub(crate) fn is_pkg_protected(pkg: &str, protected: &BTreeSet<String>) -> bool {
    protected.contains(pkg)
        || pkg
            .split_once(':')
            .is_some_and(|(base, _)| protected.contains(base))
}

fn protected_hits(simulated: &[String], protected: &BTreeSet<String>) -> Vec<String> {
    let mut hits = BTreeSet::new();
    for pkg in simulated {
        if is_pkg_protected(pkg, protected) {
            hits.insert(pkg.clone());
        }
    }
    hits.into_iter().collect()
}

fn apt_sim_remove_args(purge: bool, pkgs: &[String]) -> Vec<&str> {
    let mut args = if purge {
        vec!["-s", "purge", "--auto-remove"]
    } else {
        vec!["-s", "remove"]
    };
    args.extend(pkgs.iter().map(String::as_str));
    args
}

fn apt_real_remove_args(purge: bool, pkgs: &[String]) -> Vec<&str> {
    let mut args = if purge {
        vec!["purge", "-y", "-q", "--auto-remove"]
    } else {
        vec!["remove", "-y", "-q"]
    };
    args.extend(pkgs.iter().map(String::as_str));
    args
}

fn simulate_apt_removals(
    runner: &dyn CommandRunner,
    purge: bool,
    pkgs: &[String],
) -> Result<Vec<String>> {
    let sim_args = apt_sim_remove_args(purge, pkgs);
    let out = runner.probe("apt-get", &sim_args)?;
    if !out.success() {
        return Err(ModuleError::CommandFailed {
            command: format!("apt-get {}", sim_args.join(" ")),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }
    Ok(parse_apt_simulated_removals(&out.stdout))
}

/// Removes installed, unprotected APT packages while simulating removals first to prevent
/// reverse-dependency (or `--auto-remove`) cascades onto any protected package.
pub fn apt_remove_packages(
    ctx: &mut ModuleCtx<'_>,
    module: ModuleId,
    pkgs: &[String],
    protected: &BTreeSet<String>,
) -> Result<AptRemoveReport> {
    let mut report = AptRemoveReport::default();
    let mut seen = BTreeSet::new();
    let mut candidates = Vec::new();

    for pkg in pkgs {
        if pkg.is_empty() || !seen.insert(pkg.clone()) {
            continue;
        }
        if !apt_is_installed(ctx.runner, pkg)? {
            continue;
        }
        if is_pkg_protected(pkg, protected) {
            ctx.emit_warn(
                module,
                format!("Keeping protected package {pkg} required by system or enabled module"),
            );
            report.protected_blocked.push(pkg.clone());
            continue;
        }
        candidates.push(pkg.clone());
    }

    if candidates.is_empty() {
        return Ok(report);
    }

    if ctx.apt_blocked || ctx.runner.is_apt_blocked() {
        ctx.apt_blocked = true;
        ctx.emit_log(
            Some(module),
            LogLevel::Fail,
            "Skipping APT removal (package manager unavailable)",
        );
        return Err(ModuleError::CommandFailed {
            command: "apt-get remove".to_string(),
            message: "package manager unavailable (apt blocked)".to_string(),
        }
        .into());
    }

    let purge = ctx.flags.purge;
    let safe_candidates = loop {
        if candidates.is_empty() {
            break Vec::new();
        }
        let batch_sim = simulate_apt_removals(ctx.runner, purge, &candidates)?;
        let batch_hits = protected_hits(&batch_sim, protected);
        if batch_hits.is_empty() {
            break candidates;
        }

        if candidates.len() == 1 {
            let cand = candidates.remove(0);
            ctx.emit_warn(
                module,
                format!(
                    "Keeping {cand}: removing it would also remove protected package(s): {}",
                    batch_hits.join(", ")
                ),
            );
            report.cascade_blocked.push((cand, batch_hits));
            break Vec::new();
        }

        let mut remaining = Vec::new();
        for cand in &candidates {
            let single_sim = simulate_apt_removals(ctx.runner, purge, std::slice::from_ref(cand))?;
            let hits = protected_hits(&single_sim, protected);
            if hits.is_empty() {
                remaining.push(cand.clone());
            } else {
                ctx.emit_warn(
                    module,
                    format!(
                        "Keeping {cand}: removing it would also remove protected package(s): {}",
                        hits.join(", ")
                    ),
                );
                report.cascade_blocked.push((cand.clone(), hits));
            }
        }

        if remaining.len() == candidates.len() {
            // No single candidate reproduced the cascade alone (e.g. combined --auto-remove).
            for cand in remaining {
                ctx.emit_warn(
                    module,
                    format!(
                        "Keeping {cand}: combined removal would also remove protected package(s): {}",
                        batch_hits.join(", ")
                    ),
                );
                report.cascade_blocked.push((cand, batch_hits.clone()));
            }
            break Vec::new();
        }

        if remaining.len() <= 1 {
            // Already simulated individually above with zero protected hits.
            break remaining;
        }

        candidates = remaining;
    };

    if safe_candidates.is_empty() {
        return Ok(report);
    }

    let real_args = apt_real_remove_args(purge, &safe_candidates);
    let out = ctx.runner.run_apt(&real_args)?;
    if !out.success() {
        ctx.emit_log(
            Some(module),
            LogLevel::Fail,
            format!("Failed to remove {}", safe_candidates.join(" ")),
        );
        return Err(ModuleError::CommandFailed {
            command: format!("apt-get {}", real_args.join(" ")),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }

    let detail = if purge { Some("purged") } else { None };
    for pkg in safe_candidates {
        ctx.record_removed(module, &pkg, detail);
        report.removed.push(pkg);
    }
    Ok(report)
}
