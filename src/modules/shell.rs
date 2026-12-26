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
use crate::inventory::ManagedShellAccount;
use crate::modules::{
    apt_is_installed, apt_remove_packages, ensure_apt_packages, is_pkg_protected,
    protected_apt_packages, require_commands, sha256_hex, Module, ModuleCtx, ModuleError,
    ModuleOutcome,
};
use crate::reconcile::diff::{diff_file_content, FileObservation, MAX_DIFF_BYTES};
use crate::reconcile::{DriftDetails, DriftField, ReconcileAction, ReconcileError, ResourceState};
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
                inspect_dropped_shell_packages(ctx, &shell_required_set(ctx))?;
                for name in dropped_shell_accounts(ctx) {
                    if let Some(acct) = ctx.inventory.shell.accounts.get(&name).cloned() {
                        inspect_shell_account_remove(ctx, &name, &acct)?;
                    }
                }
                return Ok(());
            }
        };

        let users: Vec<TargetAccount> = ctx.target_users.to_vec();
        for account in &users {
            let state = inspect_shell_account(ctx, account, &rendered, default_shell, &shell_path)?;
            if default_shell == "fish" && is_executable(&shell_check_path) {
                if state.action == ReconcileAction::Unchanged {
                    if let Some(detail) = fish_aliases_mismatch_for(ctx, account)? {
                        let reason = if detail.is_empty() {
                            format!("review startup files for {}", account.name)
                        } else {
                            format!("{detail}; review startup files for {}", account.name)
                        };
                        ctx.reconciler.report(
                            ModuleId::Shell,
                            &format!("{}.aliases", state.key),
                            None,
                            ResourceState::Drifted,
                            "configured aliases",
                            "different effective aliases",
                            &reason,
                            false,
                        );
                    }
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

            if let Some(acct) = ctx.inventory.shell.accounts.get(&account.name).cloned() {
                inspect_account_partial_removals(ctx, account, &state, &acct, default_shell)?;
            }
        }

        inspect_dropped_shell_packages(ctx, &shell_required_set(ctx))?;
        for name in dropped_shell_accounts(ctx) {
            if let Some(acct) = ctx.inventory.shell.accounts.get(&name).cloned() {
                inspect_shell_account_remove(ctx, &name, &acct)?;
            }
        }
        Ok(())
    }

    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let shell = &ctx.config.shell;
        let pkgs = shell_required_packages(shell);
        let users: Vec<&str> = ctx.target_users.iter().map(|u| u.name.as_str()).collect();
        let mut lines = vec![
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
        ];

        for account in ctx.target_users {
            if let Some(acct) = ctx.inventory.shell.accounts.get(&account.name) {
                if !shell.tide && acct.tide_installed {
                    lines.push(format!("- Remove Tide plugin for {}", account.name));
                }
                if !shell.fisher && acct.fisher_installed {
                    lines.push(format!("- Remove Fisher plugin for {}", account.name));
                }
                let managed = shell_managed_path(&shell.default_shell, &account.home);
                let managed_str = managed.to_string_lossy();
                for file_str in &acct.managed_files {
                    if file_str.as_str() != managed_str.as_ref() {
                        lines.push(format!(
                            "- Remove previous shell config for {}: {file_str}",
                            account.name
                        ));
                    }
                }
                if shell.default_shell != "bash" && acct.bashrc_hook.is_some() {
                    lines.push(format!(
                        "- Remove previous Bash hook from {}/.bashrc",
                        account.home.display()
                    ));
                }
            }
        }

        lines.extend(dropped_shell_package_plan_lines(
            ctx,
            &shell_required_set(ctx),
        )?);
        for name in dropped_shell_accounts(ctx) {
            if let Some(acct) = ctx.inventory.shell.accounts.get(&name) {
                lines.push(account_remove_plan_line(ctx, &name, acct)?);
            }
        }
        Ok(lines)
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
            let uid = passwd
                .uid
                .parse::<u32>()
                .map_err(|_| ModuleError::CommandFailed {
                    command: format!("getent passwd {}", account.name),
                    message: format!("invalid uid in passwd entry: {}", passwd.uid),
                })?;
            let key = shell_account_key(&passwd.name, uid, &home_dir);
            let managed = shell_managed_path(default_shell, &home_dir);

            if ctx.reconciler.is_accepted_drift(&key) {
                ctx.emit_log(
                    Some(ModuleId::Shell),
                    LogLevel::Ok,
                    format!("{}: accepted shell drift preserved", account.name),
                );
            } else {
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

                if default_shell == "fish" {
                    if let Some(detail) = fish_aliases_mismatch_for(ctx, account)? {
                        if !detail.is_empty() {
                            ctx.emit_log(Some(ModuleId::Shell), LogLevel::Fail, detail);
                        }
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

            if let Some(acct) = ctx.inventory.shell.accounts.get(&account.name).cloned() {
                if !verify_account_partial_removals(
                    ctx,
                    account,
                    &home_dir,
                    &managed,
                    &acct,
                    default_shell,
                )? {
                    ok = false;
                }
            }
        }

        if !verify_dropped_shell_packages_absent(ctx, &shell_required_set(ctx), false)? {
            ok = false;
        }
        for name in dropped_shell_accounts(ctx) {
            if let Some(acct) = ctx.inventory.shell.accounts.get(&name).cloned() {
                if !verify_shell_account_absent(ctx, &name, &acct)? {
                    ok = false;
                }
            }
        }

        Ok(ok)
    }

    fn inspect_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        let names: Vec<String> = ctx.inventory.shell.accounts.keys().cloned().collect();
        for name in names {
            if let Some(acct) = ctx.inventory.shell.accounts.get(&name).cloned() {
                inspect_shell_account_remove(ctx, &name, &acct)?;
            }
        }
        inspect_dropped_shell_packages(ctx, &BTreeSet::new())?;
        Ok(())
    }

    fn plan_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        let names: Vec<String> = ctx.inventory.shell.accounts.keys().cloned().collect();
        for name in names {
            if let Some(acct) = ctx.inventory.shell.accounts.get(&name) {
                lines.push(account_remove_plan_line(ctx, &name, acct)?);
            }
        }
        lines.extend(dropped_shell_package_plan_lines(ctx, &BTreeSet::new())?);
        if lines.is_empty() {
            lines.push("Nothing to remove for shell".to_string());
        }
        Ok(lines)
    }

    fn remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        let names: Vec<String> = ctx.inventory.shell.accounts.keys().cloned().collect();
        let mut any_drift = false;
        let mut first_err: Option<anyhow::Error> = None;

        if !names.is_empty() {
            require_commands(ctx, ModuleId::Shell, &["getent"])?;
        }
        for name in names {
            let Some(acct) = ctx.inventory.shell.accounts.get(&name).cloned() else {
                continue;
            };
            match teardown_shell_account(ctx, &name, &acct) {
                Ok(AccountTeardownOutcome::Removed) => {}
                Ok(AccountTeardownOutcome::Drift) => any_drift = true,
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        // Remove shell-installed APT packages only after ALL accounts have been torn down,
        // so drifted or errored accounts never lose direnv/zoxide/etc. referenced in their configs.
        if ctx.inventory.shell.accounts.is_empty() {
            if let Err(err) = remove_dropped_shell_packages(ctx, &BTreeSet::new()) {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        } else if !ctx.inventory.shell.installed_packages.is_empty() {
            ctx.emit_warn(
                ModuleId::Shell,
                "Keeping shell-installed packages while remaining account(s) are still configured",
            );
        }

        ctx.inventory.shell.managed = !ctx.inventory.shell.accounts.is_empty()
            || !ctx.inventory.shell.installed_packages.is_empty();

        if let Some(err) = first_err {
            return Err(err);
        }
        if any_drift {
            return Ok(ModuleOutcome::Drift);
        }
        Ok(ctx.outcome_since(ModuleId::Shell, note_start))
    }

    fn verify_absent(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        let mut ok = true;
        let names: Vec<String> = ctx.inventory.shell.accounts.keys().cloned().collect();
        if !names.is_empty() {
            require_commands(ctx, ModuleId::Shell, &["getent"])?;
        }
        for name in names {
            if let Some(acct) = ctx.inventory.shell.accounts.get(&name).cloned() {
                if !verify_shell_account_absent(ctx, &name, &acct)? {
                    ok = false;
                }
            }
        }
        if !verify_dropped_shell_packages_absent(ctx, &BTreeSet::new(), true)? {
            ok = false;
        }
        if ok {
            ctx.emit_log(Some(ModuleId::Shell), LogLevel::Ok, "shell is absent");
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
    let mut missing_pkgs = Vec::new();
    if ctx.runner.is_installed("dpkg-query") {
        for pkg in &packages {
            if !apt_is_installed(ctx.runner, pkg)? {
                missing_pkgs.push(pkg.clone());
            }
        }
    }
    let pkg_refs: Vec<&str> = packages.iter().map(String::as_str).collect();
    ctx.emit_step(
        Some(ModuleId::Shell),
        format!("Preparing shell dependencies: {}", packages.join(" ")),
    );
    ensure_apt_packages(ctx, &pkg_refs)?;
    if ctx.runner.is_installed("dpkg-query") {
        for pkg in missing_pkgs {
            if apt_is_installed(ctx.runner, &pkg)? {
                ctx.inventory.shell.installed_packages.insert(pkg);
                ctx.inventory.shell.managed = true;
            }
        }
    }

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

        let is_accepted_drift = state.action == ReconcileAction::AcceptedDrift;
        let mut changed = false;
        if is_accepted_drift {
            ctx.emit_log(
                Some(ModuleId::Shell),
                LogLevel::Ok,
                format!("{}: accepted shell drift preserved", account.name),
            );
            if !ctx.inventory.shell.accounts.contains_key(&account.name) {
                let entry = ctx
                    .inventory
                    .shell
                    .accounts
                    .entry(account.name.clone())
                    .or_default();
                entry.uid = state.uid;
                entry.home = state.home_dir.to_string_lossy().into_owned();
                if state.actual_shell != shell_path {
                    entry.original_shell = Some(state.actual_shell.clone());
                }
                entry.managed_shell = default_shell.to_string();
                entry
                    .managed_files
                    .insert(state.managed.to_string_lossy().into_owned());
                if default_shell == "bash" {
                    entry.bashrc_hook = Some(bash_hook_line(&state.managed));
                }
            }
            ctx.inventory.shell.managed = true;
        } else if state.action == ReconcileAction::Apply {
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
            {
                let existed_in_inventory = ctx.inventory.shell.accounts.contains_key(&account.name);
                let entry = ctx
                    .inventory
                    .shell
                    .accounts
                    .entry(account.name.clone())
                    .or_default();
                entry.uid = state.uid;
                entry.home = state.home_dir.to_string_lossy().into_owned();
                if entry.original_shell.is_none() {
                    let matches_managed = existed_in_inventory
                        && (actual_shell == shell_path
                            || (!entry.managed_shell.is_empty()
                                && actual_shell == logical_shell_path(&entry.managed_shell)));
                    if !matches_managed {
                        entry.original_shell = Some(actual_shell.clone());
                    }
                }
                entry.managed_shell = default_shell.to_string();
                entry
                    .managed_files
                    .insert(state.managed.to_string_lossy().into_owned());
                if default_shell == "bash" {
                    entry.bashrc_hook = Some(bash_hook_line(&state.managed));
                }
                ctx.inventory.shell.managed = true;
            }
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
        } else {
            let existed_in_inventory = ctx.inventory.shell.accounts.contains_key(&account.name);
            let entry = ctx
                .inventory
                .shell
                .accounts
                .entry(account.name.clone())
                .or_default();
            entry.uid = state.uid;
            entry.home = state.home_dir.to_string_lossy().into_owned();
            if entry.original_shell.is_none() {
                let matches_managed = existed_in_inventory
                    && (state.actual_shell == shell_path
                        || (!entry.managed_shell.is_empty()
                            && state.actual_shell == logical_shell_path(&entry.managed_shell)));
                if !matches_managed {
                    entry.original_shell = Some(state.actual_shell.clone());
                }
            }
            entry.managed_shell = default_shell.to_string();
            entry
                .managed_files
                .insert(state.managed.to_string_lossy().into_owned());
            if default_shell == "bash" {
                entry.bashrc_hook = Some(bash_hook_line(&state.managed));
            }
            ctx.inventory.shell.managed = true;
        }

        if default_shell == "fish" && ctx.config.shell.fisher {
            let plugins_before = fish_plugin_fingerprint(&state.home_dir).ok();
            let (installed_fisher, installed_tide) =
                setup_fisher_for(ctx, account, &state.home_dir, fisher_url)?;
            if let Some(entry) = ctx.inventory.shell.accounts.get_mut(&account.name) {
                entry.fisher_installed |= installed_fisher;
                entry.tide_installed |= installed_tide;
            }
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

        if !ctx.config.shell.fisher {
            if ctx
                .inventory
                .shell
                .accounts
                .get(&account.name)
                .is_some_and(|a| a.fisher_installed)
            {
                remove_fisher_for(ctx, account, &account.name)?;
            } else if !ctx.config.shell.tide
                && ctx
                    .inventory
                    .shell
                    .accounts
                    .get(&account.name)
                    .is_some_and(|a| a.tide_installed)
            {
                remove_tide_for(ctx, account, &account.name)?;
            }
        } else if !ctx.config.shell.tide
            && ctx
                .inventory
                .shell
                .accounts
                .get(&account.name)
                .is_some_and(|a| a.tide_installed)
        {
            remove_tide_for(ctx, account, &account.name)?;
        }

        if is_accepted_drift {
            continue;
        }

        let alias_mismatch = if default_shell == "fish" {
            fish_aliases_mismatch_for(ctx, account)?
        } else if bash_aliases_match_for(ctx, account, &state.home_dir)? {
            None
        } else {
            Some(String::new())
        };
        if let Some(detail) = alias_mismatch {
            let shell_label = if default_shell == "fish" {
                "Fish"
            } else {
                "Bash"
            };
            if !detail.is_empty() {
                ctx.emit_log(Some(ModuleId::Shell), LogLevel::Info, detail.clone());
            }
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
            let reason = if detail.is_empty() {
                "external shell settings override managed aliases".to_string()
            } else {
                detail
            };
            ctx.reconciler.report(
                ModuleId::Shell,
                &format!("{}.aliases", state.key),
                None,
                ResourceState::Drifted,
                "configured aliases",
                "startup override",
                &reason,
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

        // Clean up previous shell config / bashrc hook ONLY after the new shell config verified.
        let current_managed_str = state.managed.to_string_lossy().into_owned();
        let old_files: Vec<String> = ctx
            .inventory
            .shell
            .accounts
            .get(&account.name)
            .map(|a| {
                a.managed_files
                    .iter()
                    .filter(|f| **f != current_managed_str)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        for old_file in old_files {
            if remove_user_file_safe(ctx, account, &state.home_dir, Path::new(&old_file))? {
                ctx.record_removed(ModuleId::Shell, &old_file, Some("previous shell config"));
            }
            if let Some(entry) = ctx.inventory.shell.accounts.get_mut(&account.name) {
                entry.managed_files.remove(&old_file);
            }
        }
        if default_shell != "bash" {
            let old_hook = ctx
                .inventory
                .shell
                .accounts
                .get(&account.name)
                .and_then(|a| a.bashrc_hook.clone());
            if let Some(hook) = old_hook {
                if strip_bashrc_hook_safe(ctx, account, &state.home_dir, &hook)? {
                    ctx.record_removed(
                        ModuleId::Shell,
                        &format!("{}/.bashrc hook", state.home_dir.display()),
                        Some("previous shell hook"),
                    );
                }
                if let Some(entry) = ctx.inventory.shell.accounts.get_mut(&account.name) {
                    entry.bashrc_hook = None;
                }
            }
        }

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

    for name in dropped_shell_accounts(ctx) {
        let Some(acct) = ctx.inventory.shell.accounts.get(&name).cloned() else {
            continue;
        };
        if teardown_shell_account(ctx, &name, &acct)? == AccountTeardownOutcome::Drift {
            any_drift = true;
        }
    }

    let mut keep_pkgs = shell_required_set(ctx);
    for acct in ctx.inventory.shell.accounts.values() {
        if acct.managed_shell != default_shell {
            keep_pkgs.insert(acct.managed_shell.clone());
        }
    }
    remove_dropped_shell_packages(ctx, &keep_pkgs)?;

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
    gid: String,
    home: String,
    shell: String,
}

fn lookup_passwd_opt(runner: &dyn CommandRunner, user: &str) -> Result<Option<PasswdEntry>> {
    let out = runner.probe("getent", &["passwd", user])?;
    if !out.success() {
        return Ok(None);
    }
    let Some(line) = out.stdout.lines().find(|l| !l.trim().is_empty()) else {
        return Ok(None);
    };
    let parts: Vec<&str> = line.split(':').collect();
    if parts.len() < 7 || parts[0].is_empty() || parts[5].is_empty() || parts[6].is_empty() {
        return Err(ModuleError::CommandFailed {
            command: format!("getent passwd {user}"),
            message: format!("malformed passwd entry: {line}"),
        }
        .into());
    }
    Ok(Some(PasswdEntry {
        name: parts[0].to_string(),
        uid: parts[2].to_string(),
        gid: parts[3].to_string(),
        home: parts[5].to_string(),
        shell: parts[6].to_string(),
    }))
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
        gid: parts[3].to_string(),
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
    uid: u32,
    actual_shell: String,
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
        if !saved.accepted_drift && initial_observed != desired_spec {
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
    let details = if desired_spec != effective_observed {
        build_shell_drift_details(
            &home_dir,
            &managed,
            &desired_spec,
            &effective_observed,
            rendered,
        )
    } else {
        DriftDetails::default()
    };

    let action = ctx.reconciler.decide_with_details(
        ModuleId::Shell,
        &key,
        Some(&label),
        &desired_json,
        &observed_json,
        legacy,
        details,
    )?;

    Ok(AccountInspection {
        key,
        label,
        uid,
        actual_shell: passwd.shell,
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
) -> Result<(bool, bool)> {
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
        return Ok((true, ctx.config.shell.tide));
    }

    let mut installed_tide = false;
    if ctx.config.shell.tide {
        let had_tide = tide_present_for(ctx, account)?;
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
        installed_tide = !had_tide;
    }

    if !ctx.flags.should_upgrade() {
        ctx.record_current(ModuleId::Shell, &format!("fisher ({})", account.name), None);
        return Ok((false, installed_tide));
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
    Ok((false, installed_tide))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccountTeardownOutcome {
    Removed,
    Drift,
}

fn shell_required_set(ctx: &ModuleCtx<'_>) -> BTreeSet<String> {
    shell_required_packages(&ctx.config.shell)
        .into_iter()
        .collect()
}

fn dropped_shell_accounts(ctx: &ModuleCtx<'_>) -> Vec<String> {
    if ctx.flags.cli_users_explicit || ctx.config.users.is_empty() {
        return Vec::new();
    }
    let targets: BTreeSet<&str> = ctx.target_users.iter().map(|u| u.name.as_str()).collect();
    ctx.inventory
        .shell
        .accounts
        .keys()
        .filter(|name| !targets.contains(name.as_str()))
        .cloned()
        .collect()
}

fn dropped_shell_packages(ctx: &ModuleCtx<'_>, keep: &BTreeSet<String>) -> Vec<String> {
    ctx.inventory
        .shell
        .installed_packages
        .difference(keep)
        .cloned()
        .collect()
}

fn inspect_dropped_shell_packages(ctx: &mut ModuleCtx<'_>, keep: &BTreeSet<String>) -> Result<()> {
    if !ctx.runner.is_installed("dpkg-query") {
        return Ok(());
    }
    let protected = protected_apt_packages(ctx.config);
    for pkg in dropped_shell_packages(ctx, keep) {
        if is_pkg_protected(&pkg, &protected) {
            continue;
        }
        if apt_is_installed(ctx.runner, &pkg)? {
            ctx.reconciler.report(
                ModuleId::Shell,
                &format!("shell.package.{pkg}"),
                None,
                ResourceState::Pending,
                "absent",
                "present",
                "pending removal",
                false,
            );
        }
    }
    Ok(())
}

fn dropped_shell_package_plan_lines(
    ctx: &ModuleCtx<'_>,
    keep: &BTreeSet<String>,
) -> Result<Vec<String>> {
    let dropped = dropped_shell_packages(ctx, keep);
    if dropped.is_empty() {
        return Ok(Vec::new());
    }
    let protected = protected_apt_packages(ctx.config);
    let has_dpkg_query = ctx.runner.is_installed("dpkg-query");
    let verb = if ctx.flags.purge { "Purge" } else { "Remove" };
    let mut lines = Vec::new();
    for pkg in dropped {
        let installed = if has_dpkg_query {
            apt_is_installed(ctx.runner, &pkg)?
        } else {
            true
        };
        if !installed {
            continue;
        }
        if is_pkg_protected(&pkg, &protected) {
            lines.push(format!(
                "Would keep protected package {pkg} (required by system or enabled module)"
            ));
        } else {
            lines.push(format!("- {verb} package: {pkg}"));
        }
    }
    Ok(lines)
}

fn verify_dropped_shell_packages_absent(
    ctx: &mut ModuleCtx<'_>,
    keep: &BTreeSet<String>,
    require_dpkg_query: bool,
) -> Result<bool> {
    let protected = protected_apt_packages(ctx.config);
    let removable: Vec<String> = dropped_shell_packages(ctx, keep)
        .into_iter()
        .filter(|pkg| !is_pkg_protected(pkg, &protected))
        .collect();
    if removable.is_empty() {
        return Ok(true);
    }
    let check = if require_dpkg_query {
        require_commands(ctx, ModuleId::Shell, &["dpkg-query"])?;
        true
    } else {
        ctx.runner.is_installed("dpkg-query")
    };
    if !check {
        return Ok(true);
    }
    let mut ok = true;
    for pkg in removable {
        if apt_is_installed(ctx.runner, &pkg)? {
            ctx.emit_log(
                Some(ModuleId::Shell),
                LogLevel::Fail,
                format!("shell package {pkg} is still installed"),
            );
            ok = false;
        }
    }
    Ok(ok)
}

fn remove_dropped_shell_packages(ctx: &mut ModuleCtx<'_>, keep: &BTreeSet<String>) -> Result<()> {
    let dropped = dropped_shell_packages(ctx, keep);
    if dropped.is_empty() {
        return Ok(());
    }
    require_commands(ctx, ModuleId::Shell, &["apt-get", "dpkg-query"])?;
    let protected = protected_apt_packages(ctx.config);
    let report = apt_remove_packages(ctx, ModuleId::Shell, &dropped, &protected)?;
    let mut kept: BTreeSet<String> = report.protected_blocked.into_iter().collect();
    for (pkg, _) in report.cascade_blocked {
        kept.insert(pkg);
    }
    for pkg in dropped {
        if !kept.contains(&pkg) {
            ctx.inventory.shell.installed_packages.remove(&pkg);
        }
    }
    Ok(())
}

fn passwd_to_account(passwd: &PasswdEntry) -> Result<TargetAccount> {
    let uid = passwd
        .uid
        .parse::<u32>()
        .map_err(|_| ModuleError::CommandFailed {
            command: format!("getent passwd {}", passwd.name),
            message: format!("invalid uid in passwd entry: {}", passwd.uid),
        })?;
    let gid = passwd.gid.parse::<u32>().unwrap_or(0);
    Ok(TargetAccount {
        name: passwd.name.clone(),
        uid,
        gid,
        home: PathBuf::from(&passwd.home),
        shell: passwd.shell.clone(),
    })
}

fn inspect_account_partial_removals(
    ctx: &mut ModuleCtx<'_>,
    account: &TargetAccount,
    state: &AccountInspection,
    acct: &ManagedShellAccount,
    default_shell: &str,
) -> Result<()> {
    let fish_installed = ctx.runner.is_installed("fish");
    if !ctx.config.shell.tide
        && acct.tide_installed
        && fish_installed
        && tide_present_for(ctx, account)?
    {
        ctx.reconciler.report(
            ModuleId::Shell,
            &format!("{}.tide", state.key),
            None,
            ResourceState::Pending,
            "absent",
            "present",
            "pending removal",
            false,
        );
    }
    if !ctx.config.shell.fisher
        && acct.fisher_installed
        && fish_installed
        && fisher_present_for(ctx, account)?
    {
        ctx.reconciler.report(
            ModuleId::Shell,
            &format!("{}.fisher", state.key),
            None,
            ResourceState::Pending,
            "absent",
            "present",
            "pending removal",
            false,
        );
    }
    let managed_str = state.managed.to_string_lossy();
    for file_str in &acct.managed_files {
        if file_str.as_str() != managed_str.as_ref() && fs::symlink_metadata(file_str).is_ok() {
            ctx.reconciler.report(
                ModuleId::Shell,
                &format!("{}.legacy_file", state.key),
                None,
                ResourceState::Pending,
                "absent",
                "present",
                "pending removal",
                false,
            );
        }
    }
    if default_shell != "bash" {
        if let Some(ref hook) = acct.bashrc_hook {
            if bashrc_contains_line(&state.home_dir, hook) {
                ctx.reconciler.report(
                    ModuleId::Shell,
                    &format!("{}.legacy_hook", state.key),
                    None,
                    ResourceState::Pending,
                    "absent",
                    "present",
                    "pending removal",
                    false,
                );
            }
        }
    }
    Ok(())
}

fn verify_account_partial_removals(
    ctx: &mut ModuleCtx<'_>,
    account: &TargetAccount,
    home_dir: &Path,
    managed: &Path,
    acct: &ManagedShellAccount,
    default_shell: &str,
) -> Result<bool> {
    let mut ok = true;
    let fish_installed = ctx.runner.is_installed("fish");
    if !ctx.config.shell.tide
        && acct.tide_installed
        && fish_installed
        && tide_present_for(ctx, account)?
    {
        ctx.emit_log(
            Some(ModuleId::Shell),
            LogLevel::Fail,
            format!("{}: Tide is still installed", account.name),
        );
        ok = false;
    }
    if !ctx.config.shell.fisher
        && acct.fisher_installed
        && fish_installed
        && fisher_present_for(ctx, account)?
    {
        ctx.emit_log(
            Some(ModuleId::Shell),
            LogLevel::Fail,
            format!("{}: Fisher is still installed", account.name),
        );
        ok = false;
    }
    let managed_str = managed.to_string_lossy();
    for file_str in &acct.managed_files {
        if file_str.as_str() != managed_str.as_ref() && fs::symlink_metadata(file_str).is_ok() {
            ctx.emit_log(
                Some(ModuleId::Shell),
                LogLevel::Fail,
                format!(
                    "{}: previous shell config still present: {file_str}",
                    account.name
                ),
            );
            ok = false;
        }
    }
    if default_shell != "bash" {
        if let Some(ref hook) = acct.bashrc_hook {
            if bashrc_contains_line(home_dir, hook) {
                ctx.emit_log(
                    Some(ModuleId::Shell),
                    LogLevel::Fail,
                    format!(
                        "{}: previous Bash hook still present in .bashrc",
                        account.name
                    ),
                );
                ok = false;
            }
        }
    }
    Ok(ok)
}

fn remove_tide_for(ctx: &mut ModuleCtx<'_>, account: &TargetAccount, inv_name: &str) -> Result<()> {
    if ctx.runner.is_installed("fish")
        && fisher_present_for(ctx, account)?
        && tide_present_for(ctx, account)?
    {
        let out = run_fish_as(ctx, account, "fisher remove IlanCosman/tide@v6")?;
        if !out.success() {
            return Err(ModuleError::CommandFailed {
                command: format!(
                    "fish -c 'fisher remove IlanCosman/tide@v6' ({})",
                    account.name
                ),
                message: out.stderr.trim().to_string(),
            }
            .into());
        }
        ctx.record_removed(ModuleId::Shell, &format!("tide ({})", account.name), None);
    }
    if let Some(entry) = ctx.inventory.shell.accounts.get_mut(inv_name) {
        entry.tide_installed = false;
    }
    Ok(())
}

fn remove_fisher_for(
    ctx: &mut ModuleCtx<'_>,
    account: &TargetAccount,
    inv_name: &str,
) -> Result<()> {
    if ctx
        .inventory
        .shell
        .accounts
        .get(inv_name)
        .is_some_and(|a| a.tide_installed)
    {
        remove_tide_for(ctx, account, inv_name)?;
    }
    if ctx.runner.is_installed("fish") && fisher_present_for(ctx, account)? {
        let out = run_fish_as(ctx, account, "fisher remove jorgebucaran/fisher")?;
        if !out.success() {
            return Err(ModuleError::CommandFailed {
                command: format!(
                    "fish -c 'fisher remove jorgebucaran/fisher' ({})",
                    account.name
                ),
                message: out.stderr.trim().to_string(),
            }
            .into());
        }
        ctx.record_removed(ModuleId::Shell, &format!("fisher ({})", account.name), None);
    }
    if let Some(entry) = ctx.inventory.shell.accounts.get_mut(inv_name) {
        entry.tide_installed = false;
        entry.fisher_installed = false;
    }
    Ok(())
}

fn check_account_files_safe_for_removal(home_dir: &Path, acct: &ManagedShellAccount) -> Result<()> {
    for file_str in &acct.managed_files {
        let path = PathBuf::from(file_str);
        match read_user_file_safe(home_dir, &path, MAX_USER_READ_BYTES)? {
            UserFileState::Symlink(link) => {
                return Err(ModuleError::VerificationFailed(format!(
                    "Refusing to remove symlink at {} (points to {link})",
                    path.display()
                ))
                .into());
            }
            UserFileState::NotAFile => {
                return Err(ModuleError::VerificationFailed(format!(
                    "Refusing to remove non-regular file at {}",
                    path.display()
                ))
                .into());
            }
            UserFileState::Absent | UserFileState::Regular(_) | UserFileState::TooLarge => {}
        }
    }
    if acct.bashrc_hook.is_some() {
        let bashrc = home_dir.join(".bashrc");
        match read_user_file_safe(home_dir, &bashrc, MAX_USER_READ_BYTES)? {
            UserFileState::Symlink(link) => {
                return Err(ModuleError::VerificationFailed(format!(
                    "Refusing to edit symlink at {} (points to {link})",
                    bashrc.display()
                ))
                .into());
            }
            UserFileState::NotAFile => {
                return Err(ModuleError::VerificationFailed(format!(
                    "Refusing to edit non-regular file at {}",
                    bashrc.display()
                ))
                .into());
            }
            UserFileState::TooLarge => {
                return Err(ModuleError::VerificationFailed(format!(
                    "Refusing to rewrite oversized file (> {MAX_USER_READ_BYTES} bytes): {}",
                    bashrc.display()
                ))
                .into());
            }
            UserFileState::Absent | UserFileState::Regular(_) => {}
        }
    }
    Ok(())
}

fn remove_user_file_safe(
    ctx: &ModuleCtx<'_>,
    account: &TargetAccount,
    home_dir: &Path,
    path: &Path,
) -> Result<bool> {
    match read_user_file_safe(home_dir, path, MAX_USER_READ_BYTES)? {
        UserFileState::Absent => return Ok(false),
        UserFileState::Symlink(link) => {
            return Err(ModuleError::VerificationFailed(format!(
                "Refusing to remove symlink at {} (points to {link})",
                path.display()
            ))
            .into());
        }
        UserFileState::NotAFile => {
            return Err(ModuleError::VerificationFailed(format!(
                "Refusing to remove non-regular file at {}",
                path.display()
            ))
            .into());
        }
        UserFileState::Regular(_) | UserFileState::TooLarge => {}
    }
    let path_str = path.to_string_lossy().into_owned();
    let out = ctx
        .runner
        .run_as_user(account, "rm", &["-f", "--", &path_str])?;
    if !out.success() {
        return Err(ModuleError::CommandFailed {
            command: format!("rm -f -- {path_str}"),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }
    Ok(true)
}

fn strip_bashrc_hook_safe(
    ctx: &ModuleCtx<'_>,
    account: &TargetAccount,
    home_dir: &Path,
    hook: &str,
) -> Result<bool> {
    let bashrc = home_dir.join(".bashrc");
    let bytes = match read_user_file_safe(home_dir, &bashrc, MAX_USER_READ_BYTES)? {
        UserFileState::Absent => return Ok(false),
        UserFileState::Symlink(link) => {
            return Err(ModuleError::VerificationFailed(format!(
                "Refusing to edit symlink at {} (points to {link})",
                bashrc.display()
            ))
            .into());
        }
        UserFileState::NotAFile => {
            return Err(ModuleError::VerificationFailed(format!(
                "Refusing to edit non-regular file at {}",
                bashrc.display()
            ))
            .into());
        }
        UserFileState::TooLarge => {
            return Err(ModuleError::VerificationFailed(format!(
                "Refusing to rewrite oversized file (> {MAX_USER_READ_BYTES} bytes): {}",
                bashrc.display()
            ))
            .into());
        }
        UserFileState::Regular(data) => data,
    };

    let hook_bytes = hook.as_bytes();
    let has_exact_hook = bytes.split_inclusive(|&b| b == b'\n').any(|chunk| {
        let line = chunk.strip_suffix(b"\n").unwrap_or(chunk);
        line == hook_bytes
    });
    if !has_exact_hook {
        return Ok(false);
    }

    let bashrc_str = bashrc.to_string_lossy().into_owned();
    let script = concat!(
        "set -eu\n",
        "[ ! -L \"$2\" ] && [ -f \"$2\" ] || { printf '%s\\n' \"refusing to modify non-regular file or symlink: $2\" >&2; exit 1; }\n",
        "dir=$(dirname -- \"$2\")\n",
        "tmp=$(mktemp \"$dir/.bashrc.vm-init.XXXXXX\")\n",
        "trap 'rm -f -- \"$tmp\"' EXIT INT TERM\n",
        "cp -p -- \"$2\" \"$tmp\"\n",
        "rc=0\n",
        "grep -vxF -- \"$1\" \"$2\" > \"$tmp\" || rc=$?\n",
        "if [ \"$rc\" -gt 1 ]; then\n",
        "    exit \"$rc\"\n",
        "fi\n",
        "mv -f -- \"$tmp\" \"$2\"\n",
        "trap - EXIT INT TERM\n",
    );
    let out = ctx
        .runner
        .run_as_user(account, "sh", &["-c", script, "_", hook, &bashrc_str])?;
    if !out.success() {
        return Err(ModuleError::CommandFailed {
            command: format!("strip hook from {}", bashrc.display()),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }
    Ok(true)
}

fn resolve_restore_shell(
    ctx: &ModuleCtx<'_>,
    acct: &ManagedShellAccount,
    managed_shell_path: &str,
) -> Option<String> {
    let mut candidates = Vec::new();
    if let Some(ref orig) = acct.original_shell {
        if !orig.is_empty() && orig != managed_shell_path {
            candidates.push(orig.as_str());
        }
    }
    candidates.push("/bin/bash");
    candidates.push("/usr/bin/bash");

    for cand in candidates {
        if cand == managed_shell_path {
            continue;
        }
        if is_executable(&resolve_shell_check_path(ctx, cand))
            || (cand == "/bin/bash"
                && is_executable(&resolve_shell_check_path(ctx, "/usr/bin/bash")))
        {
            return Some(cand.to_string());
        }
    }
    None
}

fn account_remove_plan_line(
    ctx: &ModuleCtx<'_>,
    name: &str,
    acct: &ManagedShellAccount,
) -> Result<String> {
    if ctx.runner.is_installed("getent") && lookup_passwd_opt(ctx.runner, name)?.is_none() {
        return Ok(format!("- Clean up deleted user {name} from inventory"));
    }
    let mut parts = Vec::new();
    if acct.tide_installed {
        parts.push("tide".to_string());
    }
    if acct.fisher_installed {
        parts.push("fisher".to_string());
    }
    if !acct.managed_files.is_empty() {
        parts.push(
            acct.managed_files
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    if acct.bashrc_hook.is_some() {
        parts.push(".bashrc hook".to_string());
    }
    parts.push("login shell".to_string());
    Ok(format!(
        "- Remove shell configuration for {name} ({})",
        parts.join("; ")
    ))
}

fn user_file_observation(home_dir: &Path, target: &Path) -> FileObservation {
    match read_user_file_safe(home_dir, target, MAX_DIFF_BYTES as u64) {
        Ok(UserFileState::Regular(bytes)) => FileObservation::Regular(bytes),
        Ok(UserFileState::Absent) => FileObservation::Absent,
        Ok(UserFileState::Symlink(link)) => FileObservation::Symlink(link),
        Ok(UserFileState::NotAFile) => FileObservation::NotAFile,
        Ok(UserFileState::TooLarge) => FileObservation::TooLarge {
            sha256_prefix: "unavailable".to_string(),
        },
        Err(err) => FileObservation::Unreadable(err.to_string()),
    }
}

fn build_shell_drift_details(
    home_dir: &Path,
    managed: &Path,
    desired: &ShellSpec,
    observed: &ShellSpec,
    rendered: &str,
) -> DriftDetails {
    let mut details = DriftDetails::default();
    if desired.shell != observed.shell {
        details.fields.push(DriftField {
            name: "login_shell".to_string(),
            expected: desired.shell.clone(),
            observed: observed.shell.clone(),
        });
    }
    if desired.hook != observed.hook {
        details.fields.push(DriftField {
            name: "bashrc_hook".to_string(),
            expected: if desired.hook.is_empty() {
                "absent".to_string()
            } else {
                desired.hook.clone()
            },
            observed: if observed.hook.is_empty() {
                "absent".to_string()
            } else {
                observed.hook.clone()
            },
        });
    }
    if desired.content != observed.content {
        let obs = user_file_observation(home_dir, managed);
        details.files.push(diff_file_content(
            &managed.to_string_lossy(),
            Some(rendered.as_bytes()),
            obs,
        ));
    }
    details
}

fn build_shell_removal_fallback_details(
    ctx: &ModuleCtx<'_>,
    home_dir: &Path,
    passwd: &PasswdEntry,
    acct: &ManagedShellAccount,
    managed_shell_path: &str,
    needs_shell_restore: bool,
) -> DriftDetails {
    let mut details = DriftDetails::default();
    for file_str in &acct.managed_files {
        let obs = user_file_observation(home_dir, Path::new(file_str));
        if obs != FileObservation::Absent {
            details.files.push(diff_file_content(file_str, None, obs));
        }
    }
    if let Some(ref hook) = acct.bashrc_hook {
        if bashrc_contains_line(home_dir, hook) {
            details.fields.push(DriftField {
                name: "bashrc_hook".to_string(),
                expected: "absent".to_string(),
                observed: hook.clone(),
            });
        }
    }
    if needs_shell_restore {
        let expected = resolve_restore_shell(ctx, acct, managed_shell_path)
            .unwrap_or_else(|| "restored shell".to_string());
        details.fields.push(DriftField {
            name: "login_shell".to_string(),
            expected,
            observed: passwd.shell.clone(),
        });
    }
    details
}

fn inspect_shell_account_remove(
    ctx: &mut ModuleCtx<'_>,
    name: &str,
    acct: &ManagedShellAccount,
) -> Result<ReconcileAction> {
    let Some(passwd) = lookup_passwd_opt(ctx.runner, name)? else {
        return Ok(ReconcileAction::Unchanged);
    };
    let account = passwd_to_account(&passwd)?;
    let home_dir = PathBuf::from(&passwd.home);
    let key = shell_account_key(&passwd.name, account.uid, &home_dir);
    let managed_shell_path = logical_shell_path(&acct.managed_shell);
    let fish_installed = ctx.runner.is_installed("fish");
    let fisher_present =
        acct.fisher_installed && fish_installed && fisher_present_for(ctx, &account)?;
    let tide_present = acct.tide_installed && fish_installed && tide_present_for(ctx, &account)?;
    let needs_shell_restore = passwd.shell == managed_shell_path
        && acct.original_shell.as_deref() != Some(managed_shell_path.as_str());

    let saved = ctx.reconciler.load_baseline(&key)?;
    let action = if let Some(ref baseline) = saved {
        if let Ok(prev_spec) = serde_json::from_str::<ShellSpec>(&baseline.desired) {
            let actual_spec = observe_spec(ctx.runner, &account, &prev_spec)?;
            let actual_json = serde_json::to_string(&actual_spec)?;
            let extra_file_present = acct
                .managed_files
                .iter()
                .any(|f| f != &prev_spec.file && fs::symlink_metadata(f).is_ok());
            let all_spec_absent = actual_spec.content == "absent"
                && (prev_spec.hook.is_empty() || actual_spec.hook == "absent")
                && !needs_shell_restore
                && !extra_file_present;
            let desired_spec = if all_spec_absent {
                actual_spec.clone()
            } else {
                ShellSpec {
                    content: "absent".to_string(),
                    file: prev_spec.file.clone(),
                    home: prev_spec.home.clone(),
                    hook: if prev_spec.hook.is_empty() {
                        String::new()
                    } else {
                        "absent".to_string()
                    },
                    shell: if needs_shell_restore {
                        resolve_restore_shell(ctx, acct, &managed_shell_path)
                            .unwrap_or_else(|| actual_spec.shell.clone())
                    } else {
                        actual_spec.shell.clone()
                    },
                }
            };
            let desired_json = serde_json::to_string(&desired_spec)?;
            let mut details = DriftDetails::default();
            if desired_json != actual_json {
                if desired_spec.shell != actual_spec.shell {
                    details.fields.push(DriftField {
                        name: "login_shell".to_string(),
                        expected: desired_spec.shell.clone(),
                        observed: actual_spec.shell.clone(),
                    });
                }
                if desired_spec.hook != actual_spec.hook {
                    details.fields.push(DriftField {
                        name: "bashrc_hook".to_string(),
                        expected: "absent".to_string(),
                        observed: actual_spec.hook.clone(),
                    });
                }
                if desired_spec.content != actual_spec.content {
                    let obs = user_file_observation(&home_dir, Path::new(&prev_spec.file));
                    details
                        .files
                        .push(diff_file_content(&prev_spec.file, None, obs));
                }
                for file_str in &acct.managed_files {
                    if file_str != &prev_spec.file {
                        let obs = user_file_observation(&home_dir, Path::new(file_str));
                        if obs != FileObservation::Absent {
                            details.files.push(diff_file_content(file_str, None, obs));
                        }
                    }
                }
            }
            ctx.reconciler.decide_removal_with_details(
                ModuleId::Shell,
                &key,
                None,
                &desired_json,
                &actual_json,
                false,
                details,
            )?
        } else {
            let any_present = acct
                .managed_files
                .iter()
                .any(|f| fs::symlink_metadata(f).is_ok())
                || acct
                    .bashrc_hook
                    .as_deref()
                    .is_some_and(|h| bashrc_contains_line(&home_dir, h))
                || needs_shell_restore;
            let details = if any_present {
                build_shell_removal_fallback_details(
                    ctx,
                    &home_dir,
                    &passwd,
                    acct,
                    &managed_shell_path,
                    needs_shell_restore,
                )
            } else {
                DriftDetails::default()
            };
            ctx.reconciler.decide_removal_with_details(
                ModuleId::Shell,
                &key,
                None,
                "absent",
                if any_present { "present" } else { "absent" },
                true,
                details,
            )?
        }
    } else {
        let any_present = acct
            .managed_files
            .iter()
            .any(|f| fs::symlink_metadata(f).is_ok())
            || acct
                .bashrc_hook
                .as_deref()
                .is_some_and(|h| bashrc_contains_line(&home_dir, h))
            || needs_shell_restore;
        let details = if any_present {
            build_shell_removal_fallback_details(
                ctx,
                &home_dir,
                &passwd,
                acct,
                &managed_shell_path,
                needs_shell_restore,
            )
        } else {
            DriftDetails::default()
        };
        ctx.reconciler.decide_removal_with_details(
            ModuleId::Shell,
            &key,
            None,
            "absent",
            if any_present { "present" } else { "absent" },
            true,
            details,
        )?
    };

    if action != ReconcileAction::Drift {
        if tide_present {
            ctx.reconciler.report(
                ModuleId::Shell,
                &format!("{key}.tide"),
                None,
                ResourceState::Pending,
                "absent",
                "present",
                "pending removal",
                false,
            );
        }
        if fisher_present {
            ctx.reconciler.report(
                ModuleId::Shell,
                &format!("{key}.fisher"),
                None,
                ResourceState::Pending,
                "absent",
                "present",
                "pending removal",
                false,
            );
        }
    }
    Ok(action)
}

fn teardown_shell_account(
    ctx: &mut ModuleCtx<'_>,
    name: &str,
    acct: &ManagedShellAccount,
) -> Result<AccountTeardownOutcome> {
    let Some(passwd) = lookup_passwd_opt(ctx.runner, name)? else {
        ctx.emit_warn(
            ModuleId::Shell,
            format!("Skipping deleted OS user '{name}' while removing shell configuration"),
        );
        let key = shell_account_key(name, acct.uid, Path::new(&acct.home));
        ctx.reconciler.remove_baseline(&key)?;
        ctx.inventory.shell.accounts.remove(name);
        return Ok(AccountTeardownOutcome::Removed);
    };

    let account = passwd_to_account(&passwd)?;
    let home_dir = PathBuf::from(&passwd.home);
    let key = shell_account_key(&passwd.name, account.uid, &home_dir);

    // Always refuse symlinks / non-regular files before mutating anything, even under --force.
    check_account_files_safe_for_removal(&home_dir, acct)?;

    if inspect_shell_account_remove(ctx, name, acct)? == ReconcileAction::Drift {
        return Ok(AccountTeardownOutcome::Drift);
    }

    if ctx
        .inventory
        .shell
        .accounts
        .get(name)
        .is_some_and(|a| a.tide_installed)
    {
        remove_tide_for(ctx, &account, name)?;
    }
    if ctx
        .inventory
        .shell
        .accounts
        .get(name)
        .is_some_and(|a| a.fisher_installed)
    {
        remove_fisher_for(ctx, &account, name)?;
    }

    let managed_files: Vec<String> = acct.managed_files.iter().cloned().collect();
    for file_str in managed_files {
        if remove_user_file_safe(ctx, &account, &home_dir, Path::new(&file_str))? {
            ctx.record_removed(ModuleId::Shell, &file_str, None);
        }
        if let Some(entry) = ctx.inventory.shell.accounts.get_mut(name) {
            entry.managed_files.remove(&file_str);
        }
    }

    if let Some(ref hook) = acct.bashrc_hook {
        if strip_bashrc_hook_safe(ctx, &account, &home_dir, hook)? {
            ctx.record_removed(
                ModuleId::Shell,
                &format!("{}/.bashrc hook", home_dir.display()),
                None,
            );
        }
        if let Some(entry) = ctx.inventory.shell.accounts.get_mut(name) {
            entry.bashrc_hook = None;
        }
    }

    let managed_shell_path = logical_shell_path(&acct.managed_shell);
    if passwd.shell == managed_shell_path
        && acct.original_shell.as_deref() != Some(managed_shell_path.as_str())
    {
        if let Some(target_shell) = resolve_restore_shell(ctx, acct, &managed_shell_path) {
            require_commands(ctx, ModuleId::Shell, &["chsh"])?;
            let out = ctx
                .runner
                .run_quiet("chsh", &["-s", &target_shell, &passwd.name])?;
            if !out.success() {
                return Err(ModuleError::CommandFailed {
                    command: format!("chsh -s {target_shell} {}", passwd.name),
                    message: out.stderr.trim().to_string(),
                }
                .into());
            }
            ctx.add_note(
                NoteKind::Session,
                ModuleId::Shell,
                "-",
                format!(
                    "Start a new session to use {target_shell} ({}).",
                    passwd.name
                ),
            );
            ctx.record_removed(
                ModuleId::Shell,
                &format!("login shell ({})", passwd.name),
                Some(&format!("restored to {target_shell}")),
            );
        } else {
            ctx.emit_warn(
                ModuleId::Shell,
                format!(
                    "Could not find an executable fallback login shell for {}",
                    passwd.name
                ),
            );
        }
    }

    ctx.reconciler.remove_baseline(&key)?;
    ctx.inventory.shell.accounts.remove(name);
    Ok(AccountTeardownOutcome::Removed)
}

fn verify_shell_account_absent(
    ctx: &mut ModuleCtx<'_>,
    name: &str,
    acct: &ManagedShellAccount,
) -> Result<bool> {
    let Some(passwd) = lookup_passwd_opt(ctx.runner, name)? else {
        return Ok(true);
    };
    let account = passwd_to_account(&passwd)?;
    let home_dir = PathBuf::from(&passwd.home);
    let mut ok = true;

    for file_str in &acct.managed_files {
        if fs::symlink_metadata(file_str).is_ok() {
            ctx.emit_log(
                Some(ModuleId::Shell),
                LogLevel::Fail,
                format!("{name}: managed shell file still present: {file_str}"),
            );
            ok = false;
        }
    }
    if let Some(ref hook) = acct.bashrc_hook {
        if bashrc_contains_line(&home_dir, hook) {
            ctx.emit_log(
                Some(ModuleId::Shell),
                LogLevel::Fail,
                format!("{name}: vm-init hook still present in .bashrc"),
            );
            ok = false;
        }
    }
    if acct.fisher_installed
        && ctx.runner.is_installed("fish")
        && fisher_present_for(ctx, &account)?
    {
        ctx.emit_log(
            Some(ModuleId::Shell),
            LogLevel::Fail,
            format!("{name}: Fisher is still installed"),
        );
        ok = false;
    }
    if acct.tide_installed && ctx.runner.is_installed("fish") && tide_present_for(ctx, &account)? {
        ctx.emit_log(
            Some(ModuleId::Shell),
            LogLevel::Fail,
            format!("{name}: Tide is still installed"),
        );
        ok = false;
    }
    let managed_shell_path = logical_shell_path(&acct.managed_shell);
    if passwd.shell == managed_shell_path
        && acct.original_shell.as_deref() != Some(managed_shell_path.as_str())
    {
        ctx.emit_log(
            Some(ModuleId::Shell),
            LogLevel::Fail,
            format!("{name}: login shell is still {managed_shell_path}"),
        );
        ok = false;
    }
    Ok(ok)
}

fn fish_aliases_mismatch_for(
    ctx: &ModuleCtx<'_>,
    account: &TargetAccount,
) -> Result<Option<String>> {
    let mut check = String::new();
    for (key, raw_value) in &ctx.config.shell.aliases {
        let value = resolve_alias_value(raw_value, ctx.runner);
        let qk = fish_quote(key);
        let qv = fish_quote(&value);
        let qkv = fish_quote(&format!("{key}={value}"));
        let msg = fish_quote(&format!(
            "{}: alias {key} does not match the configured command",
            account.name
        ));
        // Fish stores the raw invocation (`alias name cmd` vs `alias name=cmd`) inside
        // `--description`, so compare against both equivalent forms.
        check.push_str(&format!(
            "set -l actual (functions {qk} | string match -rv \"^#\"); alias -- {qk} {qv}; set -l expected_space (functions {qk} | string match -rv \"^#\"); alias -- {qkv}; set -l expected_eq (functions {qk} | string match -rv \"^#\"); test \"$actual\" = \"$expected_space\" -o \"$actual\" = \"$expected_eq\"; or begin; printf '%s\\n' {msg} >&2; exit 1; end; "
        ));
    }
    if check.is_empty() {
        return Ok(None);
    }
    let out = run_fish_as(ctx, account, &check)?;
    if out.success() {
        Ok(None)
    } else {
        Ok(Some(out.stderr.trim().to_string()))
    }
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
