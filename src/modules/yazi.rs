use std::fs;

use anyhow::Result;

use crate::config::ModuleId;
use crate::events::LogLevel;
use crate::modules::{
    apt_install_with_report, apt_installed_version, ensure_apt_packages, plan_apt_packages,
    require_commands, Module, ModuleCtx, ModuleOutcome,
};
use crate::reconcile::repository::{RepositoryMode, RepositorySpec};
use crate::reconcile::{ReconcileAction, ReconcileError};

pub(crate) const YAZI_PREREQS: [&str; 3] = ["ca-certificates", "curl", "gnupg"];
const YAZI_KEYRING_PATH: &str = "/usr/share/keyrings/yazi-keyring.gpg";
const YAZI_LIST_PATH: &str = "/etc/apt/sources.list.d/yazi.list";
const YAZI_KEY_URL: &str = "https://yazi-rs.github.io/builds/yazi-keyring.gpg";

pub struct YaziModule;

impl Module for YaziModule {
    fn id(&self) -> ModuleId {
        ModuleId::Yazi
    }

    fn description(&self) -> &'static str {
        "Install Yazi terminal file manager from its upstream APT repository"
    }

    fn inspect(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        match yazi_repository(ctx, RepositoryMode::Inspect) {
            Ok(_) | Err(ReconcileError::Drift { .. }) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let mut lines = vec!["Software: yazi (existing upgrade controls apply)".to_string()];
        lines.extend(plan_apt_packages(ctx, &["yazi"])?);
        Ok(lines)
    }

    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        require_commands(ctx, ModuleId::Yazi, &["apt-get", "dpkg"])?;
        ensure_apt_packages(ctx, &YAZI_PREREQS)?;

        match yazi_repository(ctx, RepositoryMode::Apply) {
            Ok(_) => {}
            Err(ReconcileError::Drift { .. }) => return Ok(ModuleOutcome::Drift),
            Err(err) => return Err(err.into()),
        }

        apt_install_with_report(ctx, ModuleId::Yazi, "yazi", "yazi")?;
        Ok(ctx.outcome_since(ModuleId::Yazi, note_start))
    }

    fn verify(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        require_commands(ctx, ModuleId::Yazi, &["dpkg-query"])?;

        let list_path = ctx.system_path(YAZI_LIST_PATH);
        let keyring_path = ctx.system_path(YAZI_KEYRING_PATH);
        let keyring_nonempty = fs::metadata(&keyring_path).is_ok_and(|m| m.len() > 0);
        if list_path.is_file() && keyring_nonempty {
            ctx.emit_log(
                Some(ModuleId::Yazi),
                LogLevel::Ok,
                "yazi apt repository configured",
            );
        } else {
            ctx.emit_warn(
                ModuleId::Yazi,
                format!(
                    "yazi apt repository incomplete (list: {}, keyring: {})",
                    list_path.display(),
                    keyring_path.display()
                ),
            );
        }

        if let Some(ver) = apt_installed_version(ctx.runner, "yazi")? {
            ctx.emit_log(
                Some(ModuleId::Yazi),
                LogLevel::Ok,
                format!("yazi installed ({ver})"),
            );
            Ok(true)
        } else {
            ctx.emit_log(
                Some(ModuleId::Yazi),
                LogLevel::Fail,
                "yazi is not installed",
            );
            Ok(false)
        }
    }
}

fn yazi_repository(
    ctx: &mut ModuleCtx<'_>,
    mode: RepositoryMode,
) -> std::result::Result<ReconcileAction, ReconcileError> {
    let arch = ctx.runner.dpkg_arch()?;
    let list_path = ctx.system_path(YAZI_LIST_PATH);
    let keyring_path = ctx.system_path(YAZI_KEYRING_PATH);
    let source_line = format!(
        "deb [arch={arch} signed-by={YAZI_KEYRING_PATH}] https://yazi-rs.github.io/builds/ stable main"
    );
    let legacy = ctx.is_legacy(ModuleId::Yazi);
    let spec = RepositorySpec {
        module: ModuleId::Yazi,
        list_path: &list_path,
        keyring_path: &keyring_path,
        key_url: YAZI_KEY_URL,
        source_line: &source_line,
        legacy,
        mode,
    };
    ctx.reconcile_repository(&spec)
}
