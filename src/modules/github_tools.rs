use std::fs;
use std::io::ErrorKind;

use anyhow::Result;
use tempfile::NamedTempFile;

use crate::config::ModuleId;
use crate::events::LogLevel;
use crate::forge::sha256_file;
use crate::modules::{
    apt_install_with_report, apt_installed_version, apt_is_installed, apt_remove_packages,
    ensure_apt_packages, is_pkg_protected, protected_apt_packages, require_commands, Module,
    ModuleCtx, ModuleError, ModuleOutcome,
};
use crate::reconcile::repository::{
    remove_repository, RepositoryMode, RepositoryRemoveSpec, RepositorySpec,
};
use crate::reconcile::{ReconcileAction, ReconcileError, ResourceState};

pub(crate) const GH_PREREQS: [&str; 3] = ["ca-certificates", "curl", "gnupg"];
const GH_LIST_PATH: &str = "/etc/apt/sources.list.d/github-cli.list";
const GH_KEYRING_PATH: &str = "/usr/share/keyrings/githubcli-archive-keyring.gpg";
const GH_KEY_URL: &str = "https://cli.github.com/packages/githubcli-archive-keyring.gpg";
const ACT_INSTALL_URL: &str = "https://raw.githubusercontent.com/nektos/act/master/install.sh";
const ACT_BIN_DIR: &str = "/usr/local/bin";

pub struct GithubToolsModule;

impl Module for GithubToolsModule {
    fn id(&self) -> ModuleId {
        ModuleId::GithubTools
    }

    fn description(&self) -> &'static str {
        "Install GitHub CLI (gh) and act"
    }

    fn inspect(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        if ctx.config.github_tools.gh {
            match gh_repository(ctx, RepositoryMode::Inspect) {
                Ok(_) | Err(ReconcileError::Drift { .. }) => {}
                Err(err) => return Err(err.into()),
            }
        } else if ctx.inventory.github_tools.gh_managed {
            inspect_dropped_gh(ctx)?;
        }
        if !ctx.config.github_tools.act && ctx.inventory.github_tools.act_managed {
            inspect_dropped_act(ctx);
        }
        Ok(())
    }

    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let mut lines = vec![format!(
            "Selected software: gh={}, act={}",
            ctx.config.github_tools.gh, ctx.config.github_tools.act
        )];
        if !ctx.config.github_tools.gh && ctx.inventory.github_tools.gh_managed {
            lines.extend(gh_remove_plan_lines(ctx));
        }
        if !ctx.config.github_tools.act && ctx.inventory.github_tools.act_managed {
            lines.push(act_remove_plan_line(ctx));
        }
        Ok(lines)
    }

    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        let mut gh_drifted = false;
        let mut first_err: Option<anyhow::Error> = None;

        if ctx.config.github_tools.gh {
            match install_gh(ctx) {
                Ok(drifted) => gh_drifted = drifted,
                Err(err) => first_err = Some(err),
            }
        } else if ctx.inventory.github_tools.gh_managed {
            match remove_gh(ctx) {
                Ok(drifted) => gh_drifted = drifted,
                Err(err) => first_err = Some(err),
            }
        }

        if ctx.config.github_tools.act {
            if let Err(err) = install_act(ctx) {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        } else if ctx.inventory.github_tools.act_managed {
            if let Err(err) = remove_act(ctx) {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }

        ctx.inventory.github_tools.managed =
            ctx.inventory.github_tools.gh_managed || ctx.inventory.github_tools.act_managed;

        if let Some(err) = first_err {
            return Err(err);
        }
        if gh_drifted {
            return Ok(ModuleOutcome::Drift);
        }
        Ok(ctx.outcome_since(ModuleId::GithubTools, note_start))
    }

    fn verify(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        let gh_enabled = ctx.config.github_tools.gh;
        let act_enabled = ctx.config.github_tools.act;
        let dropped_gh = !gh_enabled && ctx.inventory.github_tools.gh_managed;
        let dropped_act = !act_enabled && ctx.inventory.github_tools.act_managed;
        let mut ok = true;

        if gh_enabled {
            if ctx.runner.is_installed("gh") {
                let out = ctx.runner.probe("gh", &["--version"])?;
                if out.success() {
                    let ver = out
                        .stdout
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(2))
                        .unwrap_or("unknown");
                    ctx.emit_log(
                        Some(ModuleId::GithubTools),
                        LogLevel::Ok,
                        format!("gh {ver}"),
                    );
                } else {
                    ctx.emit_log(
                        Some(ModuleId::GithubTools),
                        LogLevel::Fail,
                        "gh is enabled but not installed",
                    );
                    ok = false;
                }
            } else {
                ctx.emit_log(
                    Some(ModuleId::GithubTools),
                    LogLevel::Fail,
                    "gh is enabled but not installed",
                );
                ok = false;
            }
        } else if dropped_gh && !verify_dropped_gh_absent(ctx, false)? {
            ok = false;
        }

        if act_enabled {
            if let Some(ver) = act_version(ctx) {
                ctx.emit_log(
                    Some(ModuleId::GithubTools),
                    LogLevel::Ok,
                    format!("act {ver}"),
                );
            } else {
                ctx.emit_log(
                    Some(ModuleId::GithubTools),
                    LogLevel::Fail,
                    "act is enabled but not installed",
                );
                ok = false;
            }
        } else if dropped_act && !verify_dropped_act_absent(ctx) {
            ok = false;
        }

        if !gh_enabled && !act_enabled && !dropped_gh && !dropped_act {
            ctx.emit_log(
                Some(ModuleId::GithubTools),
                LogLevel::Skip,
                "No GitHub tools enabled",
            );
        }

        Ok(ok)
    }

    fn inspect_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        if ctx.inventory.github_tools.gh_managed {
            inspect_dropped_gh(ctx)?;
        }
        if ctx.inventory.github_tools.act_managed {
            inspect_dropped_act(ctx);
        }
        Ok(())
    }

    fn plan_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        if ctx.inventory.github_tools.gh_managed {
            lines.extend(gh_remove_plan_lines(ctx));
        }
        if ctx.inventory.github_tools.act_managed {
            lines.push(act_remove_plan_line(ctx));
        }
        if lines.is_empty() {
            lines.push("Nothing to remove for github_tools".to_string());
        }
        Ok(lines)
    }

    fn remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        let mut gh_drifted = false;
        let mut first_err: Option<anyhow::Error> = None;

        if ctx.inventory.github_tools.gh_managed {
            match remove_gh(ctx) {
                Ok(drifted) => gh_drifted = drifted,
                Err(err) => first_err = Some(err),
            }
        }
        if ctx.inventory.github_tools.act_managed {
            if let Err(err) = remove_act(ctx) {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }

        ctx.inventory.github_tools.managed =
            ctx.inventory.github_tools.gh_managed || ctx.inventory.github_tools.act_managed;

        if let Some(err) = first_err {
            return Err(err);
        }
        if gh_drifted {
            return Ok(ModuleOutcome::Drift);
        }
        Ok(ctx.outcome_since(ModuleId::GithubTools, note_start))
    }

    fn verify_absent(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        let mut ok = true;
        if ctx.inventory.github_tools.gh_managed && !verify_dropped_gh_absent(ctx, true)? {
            ok = false;
        }
        if ctx.inventory.github_tools.act_managed && !verify_dropped_act_absent(ctx) {
            ok = false;
        }
        if ok {
            ctx.emit_log(
                Some(ModuleId::GithubTools),
                LogLevel::Ok,
                "All tracked GitHub tools absent",
            );
        }
        Ok(ok)
    }
}

fn gh_repository(
    ctx: &mut ModuleCtx<'_>,
    mode: RepositoryMode,
) -> std::result::Result<ReconcileAction, ReconcileError> {
    let arch = ctx.runner.dpkg_arch()?;
    let list_path = ctx.system_path(GH_LIST_PATH);
    let keyring_path = ctx.system_path(GH_KEYRING_PATH);
    let source_line = format!(
        "deb [arch={arch} signed-by={GH_KEYRING_PATH}] https://cli.github.com/packages stable main"
    );
    let legacy = ctx.is_legacy(ModuleId::GithubTools);
    let spec = RepositorySpec {
        module: ModuleId::GithubTools,
        list_path: &list_path,
        keyring_path: &keyring_path,
        key_url: GH_KEY_URL,
        source_line: &source_line,
        legacy,
        mode,
    };
    ctx.reconcile_repository(&spec)
}

fn gh_remove_repository(
    ctx: &mut ModuleCtx<'_>,
    mode: RepositoryMode,
) -> std::result::Result<ReconcileAction, ReconcileError> {
    let list_path = ctx.system_path(GH_LIST_PATH);
    let keyring_path = ctx.system_path(GH_KEYRING_PATH);
    let legacy = ctx.is_legacy(ModuleId::GithubTools);
    let spec = RepositoryRemoveSpec {
        module: ModuleId::GithubTools,
        list_path: &list_path,
        keyring_path: &keyring_path,
        legacy,
        mode,
    };
    remove_repository(ctx.reconciler, ctx.runner.as_cmd_exec(), &spec)
}

fn install_gh(ctx: &mut ModuleCtx<'_>) -> Result<bool> {
    require_commands(ctx, ModuleId::GithubTools, &["apt-get", "dpkg"])?;
    ensure_apt_packages(ctx, &GH_PREREQS)?;
    match gh_repository(ctx, RepositoryMode::Apply) {
        Ok(_) => {}
        Err(ReconcileError::Drift { .. }) => return Ok(true),
        Err(err) => return Err(err.into()),
    }
    ctx.inventory.github_tools.gh_managed = true;
    ctx.inventory.github_tools.managed = true;

    let was_installed = apt_installed_version(ctx.runner, "gh")?.is_some();
    apt_install_with_report(ctx, ModuleId::GithubTools, "gh", "gh")?;
    ctx.inventory.github_tools.gh_installed_package |= !was_installed;
    Ok(false)
}

fn act_rel_path(ctx: &ModuleCtx<'_>) -> String {
    ctx.inventory
        .github_tools
        .act_path
        .clone()
        .unwrap_or_else(|| format!("{ACT_BIN_DIR}/act"))
}

fn gh_is_protected(ctx: &ModuleCtx<'_>) -> bool {
    if !ctx.inventory.github_tools.gh_installed_package {
        return false;
    }
    let protected = protected_apt_packages(ctx.config);
    is_pkg_protected("gh", &protected)
}

fn gh_remove_plan_lines(ctx: &ModuleCtx<'_>) -> Vec<String> {
    let mut lines = Vec::new();
    let gh_protected = gh_is_protected(ctx);
    let verb = if ctx.flags.purge { "Purge" } else { "Remove" };
    if ctx.inventory.github_tools.gh_installed_package {
        if gh_protected {
            lines.push(
                "Would keep protected package gh (required by system or enabled module)"
                    .to_string(),
            );
        } else {
            lines.push(format!("- {verb} package: gh"));
        }
    }
    if gh_protected {
        lines.push(format!(
            "Would keep APT repository {GH_LIST_PATH} because package gh is protected"
        ));
    } else {
        lines.push(format!(
            "- Remove APT repository: {GH_LIST_PATH} and {GH_KEYRING_PATH}"
        ));
    }
    lines
}

fn act_remove_plan_line(ctx: &ModuleCtx<'_>) -> String {
    format!("- Remove binary: {}", act_rel_path(ctx))
}

fn inspect_dropped_gh(ctx: &mut ModuleCtx<'_>) -> Result<()> {
    if gh_is_protected(ctx) {
        return Ok(());
    }
    if ctx.inventory.github_tools.gh_installed_package
        && ctx.runner.is_installed("dpkg-query")
        && apt_is_installed(ctx.runner, "gh")?
    {
        ctx.reconciler.report(
            ModuleId::GithubTools,
            "github_tools.gh",
            None,
            ResourceState::Pending,
            "absent",
            "present",
            "pending removal",
            false,
        );
    }
    match gh_remove_repository(ctx, RepositoryMode::Inspect) {
        Ok(_) | Err(ReconcileError::Drift { .. }) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn inspect_dropped_act(ctx: &mut ModuleCtx<'_>) {
    let rel = act_rel_path(ctx);
    if fs::symlink_metadata(ctx.system_path(&rel)).is_ok() {
        ctx.reconciler.report(
            ModuleId::GithubTools,
            "github_tools.act",
            None,
            ResourceState::Pending,
            "absent",
            "present",
            "pending removal",
            false,
        );
    }
}

fn verify_dropped_gh_absent(ctx: &mut ModuleCtx<'_>, require_dpkg_query: bool) -> Result<bool> {
    if gh_is_protected(ctx) {
        return Ok(true);
    }
    let mut ok = true;
    if ctx.inventory.github_tools.gh_installed_package {
        let check = if require_dpkg_query {
            require_commands(ctx, ModuleId::GithubTools, &["dpkg-query"])?;
            true
        } else {
            ctx.runner.is_installed("dpkg-query")
        };
        if check && apt_is_installed(ctx.runner, "gh")? {
            ctx.emit_log(
                Some(ModuleId::GithubTools),
                LogLevel::Fail,
                "gh package is still installed",
            );
            ok = false;
        }
    }
    if fs::symlink_metadata(ctx.system_path(GH_LIST_PATH)).is_ok()
        || fs::symlink_metadata(ctx.system_path(GH_KEYRING_PATH)).is_ok()
    {
        ctx.emit_log(
            Some(ModuleId::GithubTools),
            LogLevel::Fail,
            "gh apt repository files are still present",
        );
        ok = false;
    }
    Ok(ok)
}

fn verify_dropped_act_absent(ctx: &ModuleCtx<'_>) -> bool {
    let rel = act_rel_path(ctx);
    if fs::symlink_metadata(ctx.system_path(&rel)).is_ok() {
        ctx.emit_log(
            Some(ModuleId::GithubTools),
            LogLevel::Fail,
            format!("{rel} is still present"),
        );
        false
    } else {
        true
    }
}

fn remove_gh(ctx: &mut ModuleCtx<'_>) -> Result<bool> {
    let protected = protected_apt_packages(ctx.config);
    let gh_protected =
        ctx.inventory.github_tools.gh_installed_package && is_pkg_protected("gh", &protected);
    if !gh_protected {
        match gh_remove_repository(ctx, RepositoryMode::Inspect) {
            Ok(_) => {}
            Err(ReconcileError::Drift { .. }) => return Ok(true),
            Err(err) => return Err(err.into()),
        }
    }

    if ctx.inventory.github_tools.gh_installed_package {
        require_commands(ctx, ModuleId::GithubTools, &["apt-get", "dpkg-query"])?;
        let report =
            apt_remove_packages(ctx, ModuleId::GithubTools, &["gh".to_string()], &protected)?;
        if report.protected_blocked.is_empty() && report.cascade_blocked.is_empty() {
            ctx.inventory.github_tools.gh_installed_package = false;
        } else {
            ctx.emit_warn(
                ModuleId::GithubTools,
                "Keeping gh APT repository because package gh was retained",
            );
            return Ok(false);
        }
    }

    match gh_remove_repository(ctx, RepositoryMode::Apply) {
        Ok(_) => {}
        Err(ReconcileError::Drift { .. }) => return Ok(true),
        Err(err) => return Err(err.into()),
    }

    ctx.inventory.github_tools.gh_managed = false;
    Ok(false)
}

fn remove_act(ctx: &mut ModuleCtx<'_>) -> Result<()> {
    let rel = act_rel_path(ctx);
    let full = ctx.system_path(&rel);
    match fs::remove_file(&full) {
        Ok(()) => ctx.record_removed(ModuleId::GithubTools, "act", None),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(source) => return Err(ModuleError::Io { path: full, source }.into()),
    }
    ctx.inventory.github_tools.act_managed = false;
    ctx.inventory.github_tools.act_path = None;
    Ok(())
}

/// `act --version` prints `"act version 0.2.68"`. `act` is a plain CLI so probing it is safe.
fn act_version(ctx: &ModuleCtx<'_>) -> Option<String> {
    let out = ctx.runner.probe("act", &["--version"]).ok()?;
    if !out.success() {
        return None;
    }
    out.stdout
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().last())
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
}

fn install_act(ctx: &mut ModuleCtx<'_>) -> Result<()> {
    require_commands(ctx, ModuleId::GithubTools, &["bash"])?;
    ctx.emit_step(Some(ModuleId::GithubTools), "act");

    let mut pre: Option<String> = None;
    if ctx.runner.is_installed("act") {
        pre = act_version(ctx);
        if !ctx.flags.should_force() && !ctx.flags.should_upgrade() {
            let ver = format!("v{}", pre.as_deref().unwrap_or("unknown"));
            if ctx.inventory.github_tools.act_managed {
                ctx.inventory.github_tools.act_path = Some(format!("{ACT_BIN_DIR}/act"));
                ctx.inventory.github_tools.managed = true;
            }
            ctx.record_current(ModuleId::GithubTools, "act", Some(&ver));
            return Ok(());
        }
    }

    let tmp = NamedTempFile::new().map_err(|source| ModuleError::Io {
        path: std::env::temp_dir(),
        source,
    })?;
    if let Err(err) = ctx.download_file(ACT_INSTALL_URL, tmp.path(), "act installer") {
        ctx.emit_log(
            Some(ModuleId::GithubTools),
            LogLevel::Fail,
            "Failed to download act installer",
        );
        return Err(err);
    }

    let digest = sha256_file(tmp.path()).unwrap_or_else(|_| "<unavailable>".to_string());
    ctx.emit_log(
        Some(ModuleId::GithubTools),
        LogLevel::Info,
        format!("act installer sha256: {digest}"),
    );

    let script_path = tmp.path().to_string_lossy().into_owned();
    let out = ctx
        .runner
        .run_quiet("bash", &[script_path.as_str(), "-d", "-b", ACT_BIN_DIR])?;
    if !out.success() {
        ctx.emit_log(
            Some(ModuleId::GithubTools),
            LogLevel::Fail,
            "act installer exited non-zero",
        );
        return Err(ModuleError::CommandFailed {
            command: format!("bash {script_path} -d -b {ACT_BIN_DIR}"),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }

    let post = act_version(ctx);
    ctx.inventory.github_tools.act_managed = true;
    ctx.inventory.github_tools.act_path = Some(format!("{ACT_BIN_DIR}/act"));
    ctx.inventory.github_tools.managed = true;
    match (pre.as_deref(), post.as_deref()) {
        (None, post_ver) => {
            let ver = format!("v{}", post_ver.unwrap_or("unknown"));
            ctx.record_installed(ModuleId::GithubTools, "act", Some(&ver));
        }
        (Some(pre_ver), Some(post_ver)) if pre_ver != post_ver => {
            let old = format!("v{pre_ver}");
            let new = format!("v{post_ver}");
            ctx.record_upgraded(ModuleId::GithubTools, "act", Some(&old), Some(&new));
        }
        (Some(pre_ver), _) => {
            let ver = format!("v{pre_ver}");
            ctx.record_current(ModuleId::GithubTools, "act", Some(&ver));
        }
    }

    Ok(())
}
