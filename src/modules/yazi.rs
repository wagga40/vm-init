use std::fs;

use anyhow::Result;

use crate::config::ModuleId;
use crate::events::LogLevel;
use crate::modules::{
    apt_install_with_report, apt_installed_version, apt_is_installed, apt_remove_packages,
    ensure_apt_packages, is_pkg_protected, plan_apt_packages, protected_apt_packages,
    require_commands, Module, ModuleCtx, ModuleOutcome,
};
use crate::reconcile::repository::{
    remove_repository, RepositoryMode, RepositoryRemoveSpec, RepositorySpec,
};
use crate::reconcile::{ReconcileAction, ReconcileError, ResourceState};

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
        ctx.inventory.yazi.repo_managed = true;
        ctx.inventory.yazi.managed = true;

        let was_installed = apt_installed_version(ctx.runner, "yazi")?.is_some();
        apt_install_with_report(ctx, ModuleId::Yazi, "yazi", "yazi")?;
        ctx.inventory.yazi.installed_package |= !was_installed;
        Ok(ctx.outcome_since(ModuleId::Yazi, note_start))
    }

    fn verify(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        require_commands(ctx, ModuleId::Yazi, &["dpkg-query"])?;

        let list_path = ctx.system_path(YAZI_LIST_PATH);
        let keyring_path = ctx.system_path(YAZI_KEYRING_PATH);
        let keyring_nonempty = fs::metadata(&keyring_path).is_ok_and(|m| m.len() > 0);
        if ctx.reconciler.is_accepted_drift("yazi.repository") {
            ctx.emit_log(
                Some(ModuleId::Yazi),
                LogLevel::Ok,
                "yazi apt repository: accepted drift preserved",
            );
        } else if list_path.is_file() && keyring_nonempty {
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

    fn inspect_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        let protected = protected_apt_packages(ctx.config);
        let yazi_protected =
            ctx.inventory.yazi.installed_package && is_pkg_protected("yazi", &protected);
        if ctx.inventory.yazi.installed_package
            && !yazi_protected
            && ctx.runner.is_installed("dpkg-query")
            && apt_is_installed(ctx.runner, "yazi")?
        {
            ctx.reconciler.report(
                ModuleId::Yazi,
                "yazi.package",
                None,
                ResourceState::Pending,
                "absent",
                "present",
                "pending removal",
                false,
            );
        }
        if ctx.inventory.yazi.repo_managed && !yazi_protected {
            match yazi_remove_repository(ctx, RepositoryMode::Inspect) {
                Ok(_) | Err(ReconcileError::Drift { .. }) => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    fn plan_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        let protected = protected_apt_packages(ctx.config);
        let yazi_protected =
            ctx.inventory.yazi.installed_package && is_pkg_protected("yazi", &protected);
        let verb = if ctx.flags.purge { "Purge" } else { "Remove" };
        if ctx.inventory.yazi.installed_package {
            if yazi_protected {
                lines.push(
                    "Would keep protected package yazi (required by system or enabled module)"
                        .to_string(),
                );
            } else {
                lines.push(format!("- {verb} package: yazi"));
            }
        }
        if ctx.inventory.yazi.repo_managed {
            if yazi_protected {
                lines.push(format!(
                    "Would keep APT repository {YAZI_LIST_PATH} because package yazi is protected"
                ));
            } else {
                lines.push(format!(
                    "- Remove APT repository: {YAZI_LIST_PATH} and {YAZI_KEYRING_PATH}"
                ));
            }
        }
        if lines.is_empty() {
            lines.push("Nothing to remove for yazi".to_string());
        }
        Ok(lines)
    }

    fn remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        let protected = protected_apt_packages(ctx.config);
        let yazi_protected =
            ctx.inventory.yazi.installed_package && is_pkg_protected("yazi", &protected);

        if ctx.inventory.yazi.repo_managed && !yazi_protected {
            match yazi_remove_repository(ctx, RepositoryMode::Inspect) {
                Ok(_) => {}
                Err(ReconcileError::Drift { .. }) => return Ok(ModuleOutcome::Drift),
                Err(err) => return Err(err.into()),
            }
        }

        if ctx.inventory.yazi.installed_package {
            require_commands(ctx, ModuleId::Yazi, &["apt-get", "dpkg-query"])?;
            let report =
                apt_remove_packages(ctx, ModuleId::Yazi, &["yazi".to_string()], &protected)?;
            if report.protected_blocked.is_empty() && report.cascade_blocked.is_empty() {
                ctx.inventory.yazi.installed_package = false;
            }
        }

        if ctx.inventory.yazi.repo_managed {
            if ctx.inventory.yazi.installed_package {
                ctx.emit_warn(
                    ModuleId::Yazi,
                    "Keeping yazi APT repository because package yazi was retained",
                );
            } else {
                match yazi_remove_repository(ctx, RepositoryMode::Apply) {
                    Ok(_) => ctx.inventory.yazi.repo_managed = false,
                    Err(ReconcileError::Drift { .. }) => return Ok(ModuleOutcome::Drift),
                    Err(err) => return Err(err.into()),
                }
            }
        }

        ctx.inventory.yazi.managed =
            ctx.inventory.yazi.installed_package || ctx.inventory.yazi.repo_managed;
        Ok(ctx.outcome_since(ModuleId::Yazi, note_start))
    }

    fn verify_absent(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        let mut ok = true;
        let protected = protected_apt_packages(ctx.config);
        let yazi_protected =
            ctx.inventory.yazi.installed_package && is_pkg_protected("yazi", &protected);
        if ctx.inventory.yazi.installed_package && !yazi_protected {
            require_commands(ctx, ModuleId::Yazi, &["dpkg-query"])?;
            if apt_is_installed(ctx.runner, "yazi")? {
                ctx.emit_log(
                    Some(ModuleId::Yazi),
                    LogLevel::Fail,
                    "yazi package is still installed",
                );
                ok = false;
            }
        }
        if ctx.inventory.yazi.repo_managed
            && !yazi_protected
            && (fs::symlink_metadata(ctx.system_path(YAZI_LIST_PATH)).is_ok()
                || fs::symlink_metadata(ctx.system_path(YAZI_KEYRING_PATH)).is_ok())
        {
            ctx.emit_log(
                Some(ModuleId::Yazi),
                LogLevel::Fail,
                "yazi apt repository files are still present",
            );
            ok = false;
        }
        if ok {
            ctx.emit_log(Some(ModuleId::Yazi), LogLevel::Ok, "yazi is absent");
        }
        Ok(ok)
    }
}

fn yazi_remove_repository(
    ctx: &mut ModuleCtx<'_>,
    mode: RepositoryMode,
) -> std::result::Result<ReconcileAction, ReconcileError> {
    let list_path = ctx.system_path(YAZI_LIST_PATH);
    let keyring_path = ctx.system_path(YAZI_KEYRING_PATH);
    let legacy = ctx.is_legacy(ModuleId::Yazi);
    let spec = RepositoryRemoveSpec {
        module: ModuleId::Yazi,
        list_path: &list_path,
        keyring_path: &keyring_path,
        legacy,
        mode,
    };
    remove_repository(ctx.reconciler, ctx.runner.as_cmd_exec(), &spec)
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
