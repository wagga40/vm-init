use anyhow::Result;
use tempfile::NamedTempFile;

use crate::config::ModuleId;
use crate::events::LogLevel;
use crate::forge::sha256_file;
use crate::modules::{
    apt_install_with_report, ensure_apt_packages, require_commands, Module, ModuleCtx, ModuleError,
    ModuleOutcome,
};
use crate::reconcile::repository::{RepositoryMode, RepositorySpec};
use crate::reconcile::{ReconcileAction, ReconcileError};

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
        if !ctx.config.github_tools.gh {
            return Ok(());
        }
        match gh_repository(ctx, RepositoryMode::Inspect) {
            Ok(_) | Err(ReconcileError::Drift { .. }) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        Ok(vec![format!(
            "Selected software: gh={}, act={}",
            ctx.config.github_tools.gh, ctx.config.github_tools.act
        )])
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
        }
        if ctx.config.github_tools.act {
            if let Err(err) = install_act(ctx) {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }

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
        }

        if !gh_enabled && !act_enabled {
            ctx.emit_log(
                Some(ModuleId::GithubTools),
                LogLevel::Skip,
                "No GitHub tools enabled",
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

fn install_gh(ctx: &mut ModuleCtx<'_>) -> Result<bool> {
    require_commands(ctx, ModuleId::GithubTools, &["apt-get", "dpkg"])?;
    ensure_apt_packages(ctx, &GH_PREREQS)?;
    match gh_repository(ctx, RepositoryMode::Apply) {
        Ok(_) => {}
        Err(ReconcileError::Drift { .. }) => return Ok(true),
        Err(err) => return Err(err.into()),
    }
    apt_install_with_report(ctx, ModuleId::GithubTools, "gh", "gh")?;
    Ok(false)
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
