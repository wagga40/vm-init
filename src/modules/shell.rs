use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::{tempdir, NamedTempFile};

use crate::config::accounts::TargetAccount;
use crate::config::{ModuleId, ShellConfig};
use crate::events::{LogLevel, NoteKind};
use crate::modules::{
    ensure_apt_packages, require_commands, sha256_hex, Module, ModuleCtx, ModuleError,
    ModuleOutcome,
};
use crate::reconcile::{ReconcileAction, ReconcileError, ResourceState};
use crate::runtime::CommandRunner;

pub const DEFAULT_FISHER_URL: &str =
    "https://raw.githubusercontent.com/jorgebucaran/fisher/main/functions/fisher.fish";
const FISH_PLUGIN_DIRS: [&str; 3] = ["functions", "completions", "conf.d"];
const MAX_USER_READ_BYTES: u64 = 4 * 1024 * 1024;

pub struct ShellModule;

impl Module for ShellModule {
    fn id(&self) -> ModuleId {
        ModuleId::Shell
    }

    fn description(&self) -> &'static str {
        "Configure default shell (Fish/Bash), aliases, integrations, and Fisher plugins"
    }

    fn inspect(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        let default_shell = ctx.config.shell.default_shell.as_str();
        let shell_path = logical_shell_path(default_shell);
        let shell_check_path = resolve_shell_check_path(ctx, &shell_path);

        for dep in shell_required_packages(&ctx.config.shell) {
            if dep == "bat" && ctx.runner.is_installed("batcat") {
                continue;
            }
            if !ctx.runner.is_installed(&dep) {
                ctx.reconciler.report(
                    ModuleId::Shell,
                    &format!("shell.dependencies.{dep}"),
                    None,
                    ResourceState::Pending,
                    &format!("{dep} installed"),
                    "missing",
                    "required shell dependency",
                    false,
                );
            }
        }

        let rendered = match render_shell_config(default_shell, &ctx.config.shell, ctx.runner) {
            Ok(text) => text,
            Err(_) => {
                ctx.reconciler.report(
                    ModuleId::Shell,
                    "shell.dependencies",
                    None,
                    ResourceState::Pending,
                    "required shell dependencies",
                    "missing",
                    "install dependencies before rendering",
                    false,
                );
                return Ok(());
            }
        };

        let users: Vec<TargetAccount> = ctx.target_users.to_vec();
        for account in &users {
            let state = inspect_shell_account(ctx, account, &rendered, default_shell, &shell_path)?;
            if default_shell == "fish" && is_executable(&shell_check_path) {
                if state.action == ReconcileAction::Unchanged
                    && !fish_aliases_match_for(ctx, account)?
                {
                    ctx.reconciler.report(
                        ModuleId::Shell,
                        &format!("{}.aliases", state.key),
                        None,
                        ResourceState::Drifted,
                        "configured aliases",
                        "different effective aliases",
                        &format!("review startup files for {}", account.name),
                        false,
                    );
                }
                if ctx.config.shell.fisher && !fisher_present_for(ctx, account)? {
                    ctx.reconciler.report(
                        ModuleId::Shell,
                        &format!("{}.fisher", state.key),
                        None,
                        ResourceState::Pending,
                        "installed",
                        "missing",
                        &format!("Fisher is missing for {}", account.name),
                        false,
                    );
                }
                if ctx.config.shell.tide && !tide_present_for(ctx, account)? {
                    ctx.reconciler.report(
                        ModuleId::Shell,
                        &format!("{}.tide", state.key),
                        None,
                        ResourceState::Pending,
                        "installed",
                        "missing",
                        &format!("Tide is missing for {}", account.name),
                        false,
                    );
                }
            } else if state.action == ReconcileAction::Unchanged
                && default_shell == "bash"
                && state.home_dir.join(".bashrc").is_file()
                && !bash_aliases_match_for(ctx, account, &state.home_dir)?
            {
                ctx.reconciler.report(
                    ModuleId::Shell,
                    &format!("{}.aliases", state.key),
                    None,
                    ResourceState::Drifted,
                    "configured aliases",
                    "different effective aliases",
                    &format!("review startup files for {}", account.name),
                    false,
                );
            }
        }
        Ok(())
    }

    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let shell = &ctx.config.shell;
        let pkgs = shell_required_packages(shell);
        let users: Vec<&str> = ctx.target_users.iter().map(|u| u.name.as_str()).collect();
        Ok(vec![
            format!(
                "Default shell: {} (fisher={}, tide={}, zoxide={}, direnv={}, aliases={})",
                shell.default_shell,
                shell.fisher,
                shell.tide,
                shell.zoxide,
                shell.direnv,
                shell.aliases.len()
            ),
            format!("Required packages: {}", pkgs.join(", ")),
            format!(
                "Target users: {}",
                if users.is_empty() {
                    "(none)".to_string()
                } else {
                    users.join(", ")
                }
            ),
        ])
    }

    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        apply_with_fisher_url(ctx, DEFAULT_FISHER_URL)
    }

    fn verify(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        require_commands(ctx, ModuleId::Shell, &["getent"])?;
        let default_shell = ctx.config.shell.default_shell.as_str();
        let shell_path = logical_shell_path(default_shell);
        let mut ok = true;

        for dep in shell_required_packages(&ctx.config.shell) {
            if dep == "bat" && ctx.runner.is_installed("batcat") {
                continue;
            }
            if !ctx.runner.is_installed(&dep) {
                ctx.emit_log(
                    Some(ModuleId::Shell),
                    LogLevel::Fail,
                    format!("Shell dependency is missing: {dep}"),
                );
                ok = false;
            }
        }

        let expected = match render_shell_config(default_shell, &ctx.config.shell, ctx.runner) {
            Ok(text) => text,
            Err(err) => {
                ctx.emit_log(Some(ModuleId::Shell), LogLevel::Fail, err.to_string());
                return Ok(false);
            }
        };

        let users: Vec<TargetAccount> = ctx.target_users.to_vec();
        for account in &users {
            let passwd = lookup_passwd(ctx.runner, &account.name)?;
            let home_dir = PathBuf::from(&passwd.home);
            if passwd.shell != shell_path {
                ctx.emit_log(
                    Some(ModuleId::Shell),
                    LogLevel::Fail,
                    format!(
                        "{}: login shell is {}, expected {shell_path}",
                        account.name, passwd.shell
                    ),
                );
                ok = false;
            }

            let managed = shell_managed_path(default_shell, &home_dir);
            let managed_matches = matches!(
                read_user_file_safe(&home_dir, &managed, MAX_USER_READ_BYTES),
                Ok(UserFileState::Regular(ref bytes)) if bytes.as_slice() == expected.as_bytes()
            );
            if !managed_matches {
                ctx.emit_log(
                    Some(ModuleId::Shell),
                    LogLevel::Fail,
                    format!(
                        "{}: managed aliases or integrations differ from configuration",
                        account.name
                    ),
                );
                ok = false;
            } else if default_shell == "bash" && !bashrc_has_hook(&home_dir, &managed) {
                ctx.emit_log(
                    Some(ModuleId::Shell),
                    LogLevel::Fail,
                    format!(
                        "{}: Bash configuration does not load vm-init settings",
                        account.name
                    ),
                );
                ok = false;
            } else {
                ctx.emit_log(
                    Some(ModuleId::Shell),
                    LogLevel::Ok,
                    format!("{}: managed shell settings match", account.name),
                );
            }

            if default_shell == "fish" && !fish_aliases_match_for(ctx, account)? {
                ctx.emit_log(
                    Some(ModuleId::Shell),
                    LogLevel::Fail,
                    format!(
                        "{}: active aliases differ; review {}/.config/fish/config.fish",
                        account.name, passwd.home
                    ),
                );
                ok = false;
            }
            if default_shell == "bash" && !bash_aliases_match_for(ctx, account, &home_dir)? {
                ctx.emit_log(
                    Some(ModuleId::Shell),
                    LogLevel::Fail,
                    format!(
                        "{}: active Bash aliases differ from configuration",
                        account.name
                    ),
                );
                ok = false;
            }
            if default_shell == "fish"
                && ctx.config.shell.fisher
                && !fisher_present_for(ctx, account)?
            {
                ctx.emit_log(
                    Some(ModuleId::Shell),
                    LogLevel::Fail,
                    format!("{}: Fisher is missing", account.name),
                );
                ok = false;
            }
            if default_shell == "fish" && ctx.config.shell.tide && !tide_present_for(ctx, account)?
            {
                ctx.emit_log(
                    Some(ModuleId::Shell),
                    LogLevel::Fail,
                    format!("{}: Tide is missing", account.name),
                );
                ok = false;
            }
        }

        Ok(ok)
    }
}

/// Apply shell configuration per account using `fisher_url` when installing Fisher.
pub fn apply_with_fisher_url(ctx: &mut ModuleCtx<'_>, fisher_url: &str) -> Result<ModuleOutcome> {
    let note_start = ctx.notes.len();
    require_commands(ctx, ModuleId::Shell, &["chsh", "getent"])?;

    let default_shell = ctx.config.shell.default_shell.as_str();
    let packages = shell_required_packages(&ctx.config.shell);
    let pkg_refs: Vec<&str> = packages.iter().map(String::as_str).collect();
    ctx.emit_step(
        Some(ModuleId::Shell),
        format!("Preparing shell dependencies: {}", packages.join(" ")),
    );
    ensure_apt_packages(ctx, &pkg_refs)?;

    let shell_path = logical_shell_path(default_shell);
    let shell_check_path = resolve_shell_check_path(ctx, &shell_path);
    if !is_executable(&shell_check_path) {
        ctx.emit_log(
            Some(ModuleId::Shell),
            LogLevel::Fail,
            format!("Shell missing: {shell_path}"),
        );
        return Err(ModuleError::MissingCommand(shell_path).into());
    }

    let rendered = match render_shell_config(default_shell, &ctx.config.shell, ctx.runner) {
        Ok(text) => text,
        Err(err) => {
            ctx.emit_log(Some(ModuleId::Shell), LogLevel::Fail, err.to_string());
            return Err(err);
        }
    };
    validate_shell_syntax(ctx, default_shell, &rendered)?;

    let users: Vec<TargetAccount> = ctx.target_users.to_vec();
    let mut changed_users = Vec::new();
    let mut any_drift = false;

    for account in &users {
        let state = inspect_shell_account(ctx, account, &rendered, default_shell, &shell_path)?;
        if state.action == ReconcileAction::Drift {
            any_drift = true;
            continue;
        }

        let mut changed = false;
        if state.action == ReconcileAction::Apply {
            let current_observed = observe_spec(ctx.runner, account, &state.desired_spec)?;
            if current_observed != state.initial_observed {
                ctx.emit_log(
                    Some(ModuleId::Shell),
                    LogLevel::Fail,
                    format!("{}: shell settings changed during inspection", account.name),
                );
                return Err(ReconcileError::Toctou(state.managed.clone()).into());
            }

            ctx.reconciler
                .begin(&state.key, &state.desired_json, &state.observed_json)?;
            if let Err(err) =
                ctx.runner
                    .write_user_file(account, &state.managed, rendered.as_bytes())
            {
                ctx.emit_log(
                    Some(ModuleId::Shell),
                    LogLevel::Fail,
                    format!(
                        "{} cannot write {}; check that this account owns its shell configuration directory",
                        account.name,
                        state.managed.display()
                    ),
                );
                return Err(err.into());
            }
            let after_write = observe_spec(ctx.runner, account, &state.desired_spec)?;
            ctx.reconciler
                .checkpoint(&state.key, &serde_json::to_string(&after_write)?)?;

            if default_shell == "bash" {
                let hook = bash_hook_line(&state.managed);
                let bashrc = state
                    .home_dir
                    .join(".bashrc")
                    .to_string_lossy()
                    .into_owned();
                let out = ctx.runner.run_as_user(
                    account,
                    "sh",
                    &[
                        "-c",
                        "grep -qxF \"$1\" \"$2\" 2>/dev/null || printf '\\n%s\\n' \"$1\" >> \"$2\"",
                        "_",
                        &hook,
                        &bashrc,
                    ],
                )?;
                if !out.success() {
                    return Err(ModuleError::CommandFailed {
                        command: format!("append hook to {bashrc}"),
                        message: out.stderr.trim().to_string(),
                    }
                    .into());
                }
                let after_hook = observe_spec(ctx.runner, account, &state.desired_spec)?;
                ctx.reconciler
                    .checkpoint(&state.key, &serde_json::to_string(&after_hook)?)?;
            }

            let actual_shell = lookup_passwd(ctx.runner, &account.name)?.shell;
            if actual_shell != shell_path {
                let out = ctx
                    .runner
                    .run_quiet("chsh", &["-s", &shell_path, &account.name])?;
                if !out.success() {
                    ctx.emit_log(
                        Some(ModuleId::Shell),
                        LogLevel::Fail,
                        format!("Failed to change shell for {}", account.name),
                    );
                    return Err(ModuleError::CommandFailed {
                        command: format!("chsh -s {shell_path} {}", account.name),
                        message: out.stderr.trim().to_string(),
                    }
                    .into());
                }
            }

            changed = true;
            changed_users.push(account.name.clone());
        }

        if default_shell == "fish" && ctx.config.shell.fisher {
            let plugins_before = fish_plugin_fingerprint(&state.home_dir).ok();
            setup_fisher_for(ctx, account, &state.home_dir, fisher_url)?;
            let plugins_after = fish_plugin_fingerprint(&state.home_dir).ok();
            if plugins_before.is_some() && plugins_before != plugins_after {
                ctx.reconciler.report(
                    ModuleId::Shell,
                    &format!("{}.plugins", state.key),
                    None,
                    ResourceState::InSync,
                    "installed",
                    "installed",
                    "plugin files changed",
                    true,
                );
                if !changed {
                    changed_users.push(account.name.clone());
                }
            }
        }

        let aliases_match = if default_shell == "fish" {
            fish_aliases_match_for(ctx, account)?
        } else {
            bash_aliases_match_for(ctx, account, &state.home_dir)?
        };
        if !aliases_match {
            let shell_label = if default_shell == "fish" {
                "Fish"
            } else {
                "Bash"
            };
            ctx.emit_log(
                Some(ModuleId::Shell),
                LogLevel::Info,
                format!(
                    "{}: some {shell_label} aliases differ from your configuration",
                    account.name
                ),
            );
            ctx.add_note(
                NoteKind::Action,
                ModuleId::Shell,
                "review alias overrides",
                format!(
                    "Review {}'s shell startup files for aliases that override vm-init settings, then run status.",
                    account.name
                ),
            );
            ctx.reconciler.report(
                ModuleId::Shell,
                &format!("{}.aliases", state.key),
                None,
                ResourceState::Drifted,
                "configured aliases",
                "startup override",
                "external shell settings override managed aliases",
                false,
            );
        }

        let final_observed = observe_spec(ctx.runner, account, &state.desired_spec)?;
        if final_observed != state.desired_spec {
            ctx.emit_log(
                Some(ModuleId::Shell),
                LogLevel::Fail,
                format!("{}: shell changes did not verify", account.name),
            );
            return Err(ModuleError::VerificationFailed(format!(
                "{}: shell changes did not verify",
                account.name
            ))
            .into());
        }
        let final_observed_json = serde_json::to_string(&final_observed)?;
        ctx.reconciler.accept(
            ModuleId::Shell,
            &state.key,
            Some(&state.label),
            &state.desired_json,
            &final_observed_json,
            changed,
        )?;
        if changed {
            ctx.emit_log(
                Some(ModuleId::Shell),
                LogLevel::Ok,
                format!("{default_shell} configured for {}", account.name),
            );
        } else {
            ctx.emit_log(
                Some(ModuleId::Shell),
                LogLevel::Ok,
                format!("{default_shell} unchanged for {}", account.name),
            );
        }
    }

    if !changed_users.is_empty() {
        ctx.add_note(
            NoteKind::Session,
            ModuleId::Shell,
            "-",
            format!(
                "Start a new session to use {default_shell} ({}).",
                changed_users.join(", ")
            ),
        );
    }

    if any_drift {
        return Ok(ModuleOutcome::Drift);
    }
    Ok(ctx.outcome_since(ModuleId::Shell, note_start))
}

/// Render Fish or Bash managed configuration with deterministic sorted aliases,
/// `bat` -> `batcat` fallback, and safe shell-specific quoting.
pub fn render_shell_config(
    shell: &str,
    config: &ShellConfig,
    runner: &dyn CommandRunner,
) -> Result<String> {
    if shell != "fish" && shell != "bash" {
        return Err(ModuleError::VerificationFailed(format!("Unsupported shell: {shell}")).into());
    }

    let mut out =
        String::from("# Managed by vm-init. Edit aliases and integrations in vm-init.yml.\n");
    for (key, raw_value) in &config.aliases {
        let value = resolve_alias_value(raw_value, runner);
        let cmd = value.split(' ').next().unwrap_or("");
        if cmd.is_empty() || !runner.is_installed(cmd) {
            return Err(ModuleError::MissingCommand(format!(
                "Alias {key} requires {cmd}; add its package to apt.packages.extra"
            ))
            .into());
        }
        if shell == "fish" {
            out.push_str(&format!(
                "alias -- {} {}\n",
                fish_quote(key),
                fish_quote(&value)
            ));
        } else {
            out.push_str(&format!("alias {key}={}\n", posix_quote(&value)));
        }
    }

    if shell == "fish" {
        out.push_str("fish_add_path -g /usr/local/bin\n");
        if config.zoxide {
            out.push_str("zoxide init fish | source\n");
        }
        if config.direnv {
            out.push_str("direnv hook fish | source\n");
        }
    } else {
        if config.zoxide {
            out.push_str("eval \"$(zoxide init bash)\"\n");
        }
        if config.direnv {
            out.push_str("eval \"$(direnv hook bash)\"\n");
        }
    }

    Ok(out)
}

/// Pure-Rust recursive SHA-256 fingerprint over Fish plugin files matching v1's
/// inline Python script byte-for-byte (`rel_path + \0 + file_bytes + \0`, sorted by path).
/// Refuses to traverse symlinks or open non-regular files (FIFOs, sockets, devices)
/// and enforces a bounded per-file read limit.
pub fn fish_plugin_fingerprint(home_dir: &Path) -> Result<String> {
    let root = home_dir.join(".config/fish");
    let mut hasher = Sha256::new();
    if !is_safe_user_dir(home_dir, &root)? {
        return Ok(hex::encode(hasher.finalize()));
    }

    let mut rel_paths = BTreeSet::new();
    let plugins_file = root.join("fish_plugins");
    if is_safe_regular_file(&plugins_file)? {
        rel_paths.insert(PathBuf::from("fish_plugins"));
    }

    for dir_name in FISH_PLUGIN_DIRS {
        let dir = root.join(dir_name);
        if is_safe_user_dir(home_dir, &dir)? {
            collect_fish_files(&root, &dir, &mut rel_paths)?;
        }
    }

    for rel in rel_paths {
        let full = root.join(&rel);
        match read_user_file_safe(home_dir, &full, MAX_USER_READ_BYTES)? {
            UserFileState::Regular(bytes) => {
                hasher.update(rel.to_string_lossy().as_bytes());
                hasher.update([0u8]);
                hasher.update(&bytes);
                hasher.update([0u8]);
            }
            UserFileState::Absent | UserFileState::Symlink(_) | UserFileState::NotAFile => continue,
            UserFileState::TooLarge => {
                return Err(ModuleError::VerificationFailed(format!(
                    "Fish plugin file exceeds {MAX_USER_READ_BYTES} bytes: {}",
                    full.display()
                ))
                .into());
            }
        }
    }
    Ok(hex::encode(hasher.finalize()))
}

fn collect_fish_files(root: &Path, dir: &Path, out: &mut BTreeSet<PathBuf>) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(ModuleError::Io {
                path: dir.to_path_buf(),
                source,
            }
            .into());
        }
    };
    for entry_res in entries {
        let entry = entry_res.map_err(|source| ModuleError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(source) => return Err(ModuleError::Io { path, source }.into()),
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            collect_fish_files(root, &path, out)?;
        } else if ft.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                out.insert(rel.to_path_buf());
            }
        }
    }
    Ok(())
}

enum UserFileState {
    Regular(Vec<u8>),
    Absent,
    Symlink(String),
    NotAFile,
    TooLarge,
}

fn is_safe_user_dir(home_dir: &Path, dir: &Path) -> Result<bool> {
    let Ok(rel) = dir.strip_prefix(home_dir) else {
        return Ok(false);
    };
    let mut current = home_dir.to_path_buf();
    for comp in rel.components() {
        let Component::Normal(name) = comp else {
            return Ok(false);
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => return Ok(false),
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
            Err(source) => {
                return Err(ModuleError::Io {
                    path: current,
                    source,
                }
                .into());
            }
        }
    }
    Ok(true)
}

fn is_safe_regular_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.file_type().is_file()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(source) => Err(ModuleError::Io {
            path: path.to_path_buf(),
            source,
        }
        .into()),
    }
}

fn read_user_file_safe(home_dir: &Path, target: &Path, max_bytes: u64) -> Result<UserFileState> {
    let Ok(rel) = target.strip_prefix(home_dir) else {
        return Ok(UserFileState::NotAFile);
    };
    let components: Vec<Component<'_>> = rel.components().collect();
    if components.is_empty() {
        return Ok(UserFileState::NotAFile);
    }

    let mut current = home_dir.to_path_buf();
    for comp in &components[..components.len() - 1] {
        let Component::Normal(name) = comp else {
            return Ok(UserFileState::NotAFile);
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = fs::read_link(&current)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                return Ok(UserFileState::Symlink(link));
            }
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => return Ok(UserFileState::NotAFile),
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(UserFileState::Absent),
            Err(source) => {
                return Err(ModuleError::Io {
                    path: current,
                    source,
                }
                .into());
            }
        }
    }

    let Component::Normal(leaf) = components[components.len() - 1] else {
        return Ok(UserFileState::NotAFile);
    };
    current.push(leaf);

    match fs::symlink_metadata(&current) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let link = fs::read_link(&current)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            return Ok(UserFileState::Symlink(link));
        }
        Ok(meta) if !meta.file_type().is_file() => return Ok(UserFileState::NotAFile),
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(UserFileState::Absent),
        Err(source) => {
            return Err(ModuleError::Io {
                path: current,
                source,
            }
            .into());
        }
    }

    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&current)
    {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(UserFileState::Absent),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Ok(UserFileState::Symlink(String::new()));
        }
        Err(source) => {
            return Err(ModuleError::Io {
                path: current,
                source,
            }
            .into());
        }
    };

    let meta = file.metadata().map_err(|source| ModuleError::Io {
        path: current.clone(),
        source,
    })?;
    if !meta.file_type().is_file() {
        return Ok(UserFileState::NotAFile);
    }
    if meta.len() > max_bytes {
        return Ok(UserFileState::TooLarge);
    }

    let mut buf = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|source| ModuleError::Io {
            path: current,
            source,
        })?;
    if buf.len() as u64 > max_bytes {
        return Ok(UserFileState::TooLarge);
    }
    Ok(UserFileState::Regular(buf))
}

fn user_file_value(home_dir: &Path, target: &Path) -> Result<String> {
    Ok(
        match read_user_file_safe(home_dir, target, MAX_USER_READ_BYTES)? {
            UserFileState::Regular(bytes) => sha256_hex(&bytes),
            UserFileState::Absent => "absent".to_string(),
            UserFileState::Symlink(link) => format!("symlink:{link}"),
            UserFileState::NotAFile => "not-a-file".to_string(),
            UserFileState::TooLarge => "too-large".to_string(),
        },
    )
}

fn bashrc_contains_line(home_dir: &Path, line: &str) -> bool {
    matches!(
        read_user_file_safe(home_dir, &home_dir.join(".bashrc"), MAX_USER_READ_BYTES),
        Ok(UserFileState::Regular(ref bytes))
            if String::from_utf8_lossy(bytes).lines().any(|l| l == line)
    )
}

fn fish_quote(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('\'', "\\'");
    format!("'{escaped}'")
}

fn posix_quote(value: &str) -> String {
    let escaped = value.replace('\'', "'\\''");
    format!("'{escaped}'")
}

fn bash_hook_line(managed: &Path) -> String {
    format!(
        "source {} # vm-init",
        posix_quote(&managed.to_string_lossy())
    )
}

fn bashrc_has_hook(home_dir: &Path, managed: &Path) -> bool {
    let wanted = bash_hook_line(managed);
    bashrc_contains_line(home_dir, &wanted)
}

fn resolve_alias_value(value: &str, runner: &dyn CommandRunner) -> String {
    let first = value.split(' ').next().unwrap_or(value);
    if first == "bat" && !runner.is_installed("bat") && runner.is_installed("batcat") {
        let rest = value.strip_prefix("bat").unwrap_or("");
        format!("batcat{rest}")
    } else {
        value.to_string()
    }
}

pub(crate) fn shell_required_packages(config: &ShellConfig) -> Vec<String> {
    let mut pkgs = BTreeSet::new();
    pkgs.insert(config.default_shell.clone());
    if config.zoxide {
        pkgs.insert("zoxide".to_string());
    }
    if config.direnv {
        pkgs.insert("direnv".to_string());
    }
    for value in config.aliases.values() {
        let cmd = value.split(' ').next().unwrap_or("");
        match cmd {
            "bat" | "batcat" => {
                pkgs.insert("bat".to_string());
            }
            "lsd" => {
                pkgs.insert("lsd".to_string());
            }
            _ => {}
        }
    }
    pkgs.into_iter().collect()
}

fn shell_managed_path(shell: &str, home_dir: &Path) -> PathBuf {
    if shell == "fish" {
        home_dir.join(".config/fish/conf.d/90-vm-init.fish")
    } else {
        home_dir.join(".config/vm-init/bash.sh")
    }
}

fn logical_shell_path(shell: &str) -> String {
    std::env::var("VM_INIT_SHELL_PATH")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("/usr/bin/{shell}"))
}

fn resolve_shell_check_path(ctx: &ModuleCtx<'_>, shell_path: &str) -> PathBuf {
    if std::env::var_os("VM_INIT_SHELL_PATH").is_some_and(|v| !v.is_empty()) {
        PathBuf::from(shell_path)
    } else {
        ctx.system_path(shell_path)
    }
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

fn validate_shell_syntax(ctx: &ModuleCtx<'_>, shell: &str, rendered: &str) -> Result<()> {
    let mut tmp = NamedTempFile::new().map_err(|source| ModuleError::Io {
        path: std::env::temp_dir(),
        source,
    })?;
    tmp.write_all(rendered.as_bytes())
        .map_err(|source| ModuleError::Io {
            path: tmp.path().to_path_buf(),
            source,
        })?;
    tmp.flush().map_err(|source| ModuleError::Io {
        path: tmp.path().to_path_buf(),
        source,
    })?;
    let path_str = tmp.path().to_string_lossy().into_owned();
    let out = ctx.runner.run_quiet(shell, &["-n", &path_str])?;
    if !out.success() {
        return Err(ModuleError::CommandFailed {
            command: format!("{shell} -n {path_str}"),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PasswdEntry {
    name: String,
    uid: String,
    home: String,
    shell: String,
}

fn lookup_passwd(runner: &dyn CommandRunner, user: &str) -> Result<PasswdEntry> {
    let out = runner.probe("getent", &["passwd", user])?;
    if !out.success() {
        return Err(ModuleError::CommandFailed {
            command: format!("getent passwd {user}"),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }
    let line = out
        .stdout
        .lines()
        .find(|l| !l.trim().is_empty())
        .ok_or_else(|| ModuleError::CommandFailed {
            command: format!("getent passwd {user}"),
            message: "empty passwd entry".to_string(),
        })?;
    let parts: Vec<&str> = line.split(':').collect();
    if parts.len() < 7 || parts[0].is_empty() || parts[5].is_empty() || parts[6].is_empty() {
        return Err(ModuleError::CommandFailed {
            command: format!("getent passwd {user}"),
            message: format!("malformed passwd entry: {line}"),
        }
        .into());
    }
    Ok(PasswdEntry {
        name: parts[0].to_string(),
        uid: parts[2].to_string(),
        home: parts[5].to_string(),
        shell: parts[6].to_string(),
    })
}

/// Fields ordered alphabetically so `serde_json::to_string` matches `jq -cnS`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ShellSpec {
    content: String,
    file: String,
    home: String,
    hook: String,
    shell: String,
}

struct AccountInspection {
    key: String,
    label: String,
    home_dir: PathBuf,
    managed: PathBuf,
    desired_spec: ShellSpec,
    initial_observed: ShellSpec,
    desired_json: String,
    observed_json: String,
    action: ReconcileAction,
}

fn observe_spec(
    runner: &dyn CommandRunner,
    account: &TargetAccount,
    spec: &ShellSpec,
) -> Result<ShellSpec> {
    let actual_shell = lookup_passwd(runner, &account.name)?.shell;
    let home_dir = Path::new(&spec.home);
    let hash = user_file_value(home_dir, Path::new(&spec.file))?;
    let hook = if spec.hook.is_empty() {
        String::new()
    } else if bashrc_contains_line(home_dir, &spec.hook) {
        spec.hook.clone()
    } else {
        "absent".to_string()
    };
    Ok(ShellSpec {
        content: hash,
        file: spec.file.clone(),
        home: spec.home.clone(),
        hook,
        shell: actual_shell,
    })
}

pub fn shell_account_key(name: &str, uid: u32, home: &Path) -> String {
    // Exact baseline key parity: sha256("name:uid:home") with NO trailing newline.
    let identity = format!("{name}:{uid}:{}", home.display());
    format!("shell.account.{}", sha256_hex(identity.as_bytes()))
}

fn inspect_shell_account(
    ctx: &mut ModuleCtx<'_>,
    account: &TargetAccount,
    rendered: &str,
    default_shell: &str,
    shell_path: &str,
) -> Result<AccountInspection> {
    let passwd = lookup_passwd(ctx.runner, &account.name)?;
    let home_dir = PathBuf::from(&passwd.home);
    let managed = shell_managed_path(default_shell, &home_dir);
    let label = format!(
        "shell configuration for {} ({})",
        account.name,
        managed.display()
    );
    let hook = if default_shell == "bash" {
        bash_hook_line(&managed)
    } else {
        String::new()
    };

    let uid = passwd
        .uid
        .parse::<u32>()
        .map_err(|_| ModuleError::CommandFailed {
            command: format!("getent passwd {}", account.name),
            message: format!("invalid uid in passwd entry: {}", passwd.uid),
        })?;
    let key = shell_account_key(&passwd.name, uid, &home_dir);

    let desired_spec = ShellSpec {
        content: sha256_hex(rendered.as_bytes()),
        file: managed.to_string_lossy().into_owned(),
        home: home_dir.to_string_lossy().into_owned(),
        hook,
        shell: shell_path.to_string(),
    };
    let initial_observed = observe_spec(ctx.runner, account, &desired_spec)?;
    let mut effective_observed = initial_observed.clone();

    if let Some(saved) = ctx.reconciler.load_baseline(&key)? {
        if initial_observed != desired_spec {
            if let Ok(prev_desired) = serde_json::from_str::<ShellSpec>(&saved.desired) {
                let prior_observed = observe_spec(ctx.runner, account, &prev_desired)?;
                let prior_json = serde_json::to_string(&prior_observed)?;
                if prior_json == saved.observed {
                    effective_observed = prior_observed;
                }
            }
        }
    }

    let desired_json = serde_json::to_string(&desired_spec)?;
    let observed_json = serde_json::to_string(&effective_observed)?;
    let legacy = initial_observed.content != "absent"
        || ctx.is_account_legacy(ModuleId::Shell, &account.name);

    let action = ctx.reconciler.decide(
        ModuleId::Shell,
        &key,
        Some(&label),
        &desired_json,
        &observed_json,
        legacy,
    )?;

    Ok(AccountInspection {
        key,
        label,
        home_dir,
        managed,
        desired_spec,
        initial_observed,
        desired_json,
        observed_json,
        action,
    })
}

fn run_fish_as(
    ctx: &ModuleCtx<'_>,
    account: &TargetAccount,
    fish_cmd: &str,
) -> Result<crate::reconcile::CmdOutput> {
    Ok(ctx.runner.run_as_user(account, "fish", &["-c", fish_cmd])?)
}

fn fisher_present_for(ctx: &ModuleCtx<'_>, account: &TargetAccount) -> Result<bool> {
    Ok(run_fish_as(ctx, account, "functions -q fisher")?.success())
}

fn tide_present_for(ctx: &ModuleCtx<'_>, account: &TargetAccount) -> Result<bool> {
    Ok(run_fish_as(ctx, account, "functions -q tide")?.success())
}

fn install_fisher_tide(
    ctx: &ModuleCtx<'_>,
    account: &TargetAccount,
    home_dir: &Path,
    fisher_url: &str,
) -> Result<()> {
    let fish_dir = home_dir.join(".config/fish").to_string_lossy().into_owned();
    let mkdir_out = ctx
        .runner
        .run_as_user(account, "mkdir", &["-p", &fish_dir])?;
    if !mkdir_out.success() {
        return Err(ModuleError::CommandFailed {
            command: format!("mkdir -p {fish_dir}"),
            message: mkdir_out.stderr.trim().to_string(),
        }
        .into());
    }

    let tmp = tempdir().map_err(|source| ModuleError::Io {
        path: std::env::temp_dir(),
        source,
    })?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755)).map_err(|source| {
        ModuleError::Io {
            path: tmp.path().to_path_buf(),
            source,
        }
    })?;
    let fisher_path = tmp.path().join("fisher.fish");
    if let Err(err) = ctx.download_file(fisher_url, &fisher_path, "fisher.fish") {
        ctx.emit_log(
            Some(ModuleId::Shell),
            LogLevel::Fail,
            format!("Failed to download fisher.fish from {fisher_url}"),
        );
        return Err(err);
    }
    fs::set_permissions(&fisher_path, fs::Permissions::from_mode(0o644)).map_err(|source| {
        ModuleError::Io {
            path: fisher_path.clone(),
            source,
        }
    })?;

    let mut fish_cmd = format!(
        "source {} && fisher install jorgebucaran/fisher",
        fish_quote(&fisher_path.to_string_lossy())
    );
    if ctx.config.shell.tide {
        fish_cmd.push_str(" && fisher install IlanCosman/tide@v6");
    }

    let out = run_fish_as(ctx, account, &fish_cmd)?;
    if !out.success() {
        ctx.emit_log(
            Some(ModuleId::Shell),
            LogLevel::Fail,
            format!("Failed to install Fisher/Tide for {}", account.name),
        );
        return Err(ModuleError::CommandFailed {
            command: format!("fish -c {fish_cmd}"),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }
    Ok(())
}

fn setup_fisher_for(
    ctx: &mut ModuleCtx<'_>,
    account: &TargetAccount,
    home_dir: &Path,
    fisher_url: &str,
) -> Result<()> {
    if ctx.flags.should_force() || !fisher_present_for(ctx, account)? {
        ctx.emit_step(
            Some(ModuleId::Shell),
            format!("Installing selected Fisher plugins ({})", account.name),
        );
        install_fisher_tide(ctx, account, home_dir, fisher_url)?;
        ctx.record_installed(
            ModuleId::Shell,
            &format!("Fisher plugins ({})", account.name),
            None,
        );
        return Ok(());
    }

    if ctx.config.shell.tide {
        let out = run_fish_as(
            ctx,
            account,
            "functions -q tide || fisher install IlanCosman/tide@v6",
        )?;
        if !out.success() {
            return Err(ModuleError::CommandFailed {
                command: "fish -c 'functions -q tide || fisher install IlanCosman/tide@v6'"
                    .to_string(),
                message: out.stderr.trim().to_string(),
            }
            .into());
        }
    }

    if !ctx.flags.should_upgrade() {
        ctx.record_current(ModuleId::Shell, &format!("fisher ({})", account.name), None);
        return Ok(());
    }

    ctx.emit_step(
        Some(ModuleId::Shell),
        format!("Updating Fisher plugins ({})", account.name),
    );
    let before = fish_plugin_fingerprint(home_dir).ok();
    let out = run_fish_as(ctx, account, "fisher update")?;
    if out.success() {
        let after = fish_plugin_fingerprint(home_dir).ok();
        if before.is_some() && before == after {
            ctx.record_current(
                ModuleId::Shell,
                &format!("fisher plugins ({})", account.name),
                None,
            );
        } else {
            ctx.record_upgraded(
                ModuleId::Shell,
                &format!("fisher plugins ({})", account.name),
                None,
                None,
            );
        }
    } else {
        ctx.emit_warn(
            ModuleId::Shell,
            format!("fisher update ({}) returned non-zero", account.name),
        );
    }
    Ok(())
}

fn fish_aliases_match_for(ctx: &ModuleCtx<'_>, account: &TargetAccount) -> Result<bool> {
    let mut check = String::new();
    for (key, raw_value) in &ctx.config.shell.aliases {
        let value = resolve_alias_value(raw_value, ctx.runner);
        let qk = fish_quote(key);
        let qv = fish_quote(&value);
        let msg = fish_quote(&format!(
            "{}: alias {key} does not match the configured command",
            account.name
        ));
        check.push_str(&format!(
            "set -l actual (functions {qk} | string match -rv \"^#\"); alias -- {qk} {qv}; set -l expected (functions {qk} | string match -rv \"^#\"); test \"$actual\" = \"$expected\"; or begin; printf '%s\\n' {msg} >&2; exit 1; end; "
        ));
    }
    if check.is_empty() {
        return Ok(true);
    }
    Ok(run_fish_as(ctx, account, &check)?.success())
}

fn bash_aliases_match_for(
    ctx: &ModuleCtx<'_>,
    account: &TargetAccount,
    home_dir: &Path,
) -> Result<bool> {
    let mut check = String::new();
    for (key, raw_value) in &ctx.config.shell.aliases {
        let value = resolve_alias_value(raw_value, ctx.runner);
        let qk = posix_quote(key);
        let qkv = posix_quote(&format!("{key}={value}"));
        check.push_str(&format!(
            "actual=$(alias {qk} 2>/dev/null); alias {qkv}; expected=$(alias {qk}); [[ \"$actual\" == \"$expected\" ]] || exit 1; "
        ));
    }
    if check.is_empty() {
        return Ok(true);
    }
    let bashrc = home_dir.join(".bashrc").to_string_lossy().into_owned();
    Ok(ctx
        .runner
        .run_as_user(
            account,
            "bash",
            &["--noprofile", "--rcfile", &bashrc, "-ic", &check],
        )?
        .success())
}
