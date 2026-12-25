use anyhow::Result;

use crate::config::accounts::TargetAccount;
use crate::config::ModuleId;
use crate::events::{LogLevel, NoteKind};
use crate::modules::{
    apt_install_group_with_report, ensure_apt_packages, lsb_release_codename, plan_apt_packages,
    require_commands, sha256_hex, user_in_group, Module, ModuleCtx, ModuleError, ModuleOutcome,
};
use crate::reconcile::repository::{RepositoryMode, RepositorySpec};
use crate::reconcile::service::{inspect_service, reconcile_service};
use crate::reconcile::{ReconcileAction, ReconcileError};

pub(crate) const DOCKER_PREREQS: [&str; 4] = ["ca-certificates", "curl", "gnupg", "lsb-release"];
pub(crate) const DOCKER_PACKAGES: [&str; 5] = [
    "docker-ce",
    "docker-ce-cli",
    "containerd.io",
    "docker-buildx-plugin",
    "docker-compose-plugin",
];
const DOCKER_LIST_PATH: &str = "/etc/apt/sources.list.d/docker.list";
const DOCKER_KEYRING_PATH: &str = "/etc/apt/keyrings/docker.gpg";
const DOCKER_KEY_URL: &str = "https://download.docker.com/linux/ubuntu/gpg";

pub struct DockerModule;

pub fn docker_group_key(account: &TargetAccount) -> String {
    // Trailing `\n` matches v1 `modules/docker.sh` (`awk '{print $1 ":" $3 ":" $6}' | _sha256_stdin`)
    // byte-for-byte for drop-in baseline compatibility (unlike `shell.account.*`, which omits `\n`).
    let identity = format!(
        "{}:{}:{}\n",
        account.name,
        account.uid,
        account.home.display()
    );
    format!("docker.group.{}", sha256_hex(identity.as_bytes()))
}

impl Module for DockerModule {
    fn id(&self) -> ModuleId {
        ModuleId::Docker
    }

    fn description(&self) -> &'static str {
        "Install Docker Engine, CLI, containerd, Buildx, Compose plugin, and group access"
    }

    fn inspect(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        match docker_repository(ctx, RepositoryMode::Inspect) {
            Ok(_) | Err(ReconcileError::Drift { .. }) => {}
            Err(err) => return Err(err.into()),
        }
        let legacy = ctx.is_legacy(ModuleId::Docker);
        inspect_service(
            ctx.reconciler,
            ctx.runner.as_cmd_exec(),
            ModuleId::Docker,
            "docker",
            legacy,
        )?;
        for account in ctx.target_users {
            if account.name == "root" {
                continue;
            }
            let key = docker_group_key(account);
            let actual = if user_in_group(ctx.runner, &account.name, "docker")? {
                "present"
            } else {
                "absent"
            };
            let account_legacy = ctx.is_account_legacy(ModuleId::Docker, &account.name);
            ctx.reconciler.decide(
                ModuleId::Docker,
                &key,
                None,
                "present",
                actual,
                account_legacy,
            )?;
        }
        Ok(())
    }

    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let mut lines = vec![
            "Software: Docker Engine, CLI, containerd, Buildx and Compose (existing upgrade controls apply)".to_string(),
        ];
        lines.extend(plan_apt_packages(ctx, &DOCKER_PACKAGES)?);
        Ok(lines)
    }

    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        require_commands(ctx, ModuleId::Docker, &["apt-get", "dpkg", "systemctl"])?;
        ensure_apt_packages(ctx, &DOCKER_PREREQS)?;

        let mut had_drift = false;
        match docker_repository(ctx, RepositoryMode::Apply) {
            Ok(_) => {
                apt_install_group_with_report(
                    ctx,
                    ModuleId::Docker,
                    "docker",
                    "docker-ce",
                    &DOCKER_PACKAGES,
                )?;
            }
            Err(ReconcileError::Drift { .. }) => {
                had_drift = true;
                if !ctx.runner.is_installed("docker") {
                    ctx.emit_warn(
                        ModuleId::Docker,
                        "Docker installation needs the repository drift resolved first",
                    );
                    return Ok(ModuleOutcome::Drift);
                }
            }
            Err(err) => return Err(err.into()),
        }

        let legacy = ctx.is_legacy(ModuleId::Docker);
        for account in ctx.target_users {
            if account.name == "root" {
                continue;
            }
            let key = docker_group_key(account);
            let actual = if user_in_group(ctx.runner, &account.name, "docker")? {
                "present"
            } else {
                "absent"
            };
            let account_legacy = ctx.is_account_legacy(ModuleId::Docker, &account.name);
            let action = ctx.reconciler.decide(
                ModuleId::Docker,
                &key,
                None,
                "present",
                actual,
                account_legacy,
            )?;
            match action {
                ReconcileAction::Drift => {
                    had_drift = true;
                }
                ReconcileAction::Apply => {
                    ctx.reconciler.begin(&key, "present", actual)?;
                    let out = ctx
                        .runner
                        .run_quiet("usermod", &["-aG", "docker", &account.name])?;
                    if !out.success() {
                        return Err(ModuleError::CommandFailed {
                            command: format!("usermod -aG docker {}", account.name),
                            message: out.stderr.trim().to_string(),
                        }
                        .into());
                    }
                    if !user_in_group(ctx.runner, &account.name, "docker")? {
                        return Err(ModuleError::VerificationFailed(format!(
                            "{} was not added to the docker group",
                            account.name
                        ))
                        .into());
                    }
                    ctx.reconciler.accept(
                        ModuleId::Docker,
                        &key,
                        None,
                        "present",
                        "present",
                        true,
                    )?;
                    ctx.add_note(
                        NoteKind::Session,
                        ModuleId::Docker,
                        "-",
                        format!(
                            "Log out and back in for {}'s docker group membership to apply.",
                            account.name
                        ),
                    );
                }
                ReconcileAction::Unchanged => {
                    ctx.reconciler.accept(
                        ModuleId::Docker,
                        &key,
                        None,
                        "present",
                        "present",
                        false,
                    )?;
                }
                ReconcileAction::Unknown => {}
            }
        }

        match reconcile_service(
            ctx.reconciler,
            ctx.runner.as_cmd_exec(),
            ModuleId::Docker,
            "docker",
            legacy,
        ) {
            Ok(_) => {}
            Err(ReconcileError::Drift { .. }) => had_drift = true,
            Err(err) => return Err(err.into()),
        }

        if had_drift {
            return Ok(ModuleOutcome::Drift);
        }
        Ok(ctx.outcome_since(ModuleId::Docker, note_start))
    }

    fn verify(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        require_commands(ctx, ModuleId::Docker, &["systemctl"])?;
        if !ctx.runner.is_installed("docker") {
            ctx.emit_log(
                Some(ModuleId::Docker),
                LogLevel::Fail,
                "docker is not installed",
            );
            return Ok(false);
        }

        let mut ok = true;

        if ctx
            .runner
            .as_cmd_exec()
            .run_status("systemctl", &["is-active", "--quiet", "docker"])?
            == 0
        {
            ctx.emit_log(
                Some(ModuleId::Docker),
                LogLevel::Ok,
                "docker service active",
            );
        } else {
            ctx.emit_log(
                Some(ModuleId::Docker),
                LogLevel::Fail,
                "docker service is not active",
            );
            ok = false;
        }

        if ctx.runner.run_quiet("docker", &["info"])?.success() {
            ctx.emit_log(
                Some(ModuleId::Docker),
                LogLevel::Ok,
                "docker daemon reachable",
            );
        } else {
            ctx.emit_log(
                Some(ModuleId::Docker),
                LogLevel::Fail,
                "docker info failed — daemon unreachable",
            );
            ok = false;
        }

        if ctx
            .runner
            .run_quiet("docker", &["compose", "version"])?
            .success()
        {
            ctx.emit_log(
                Some(ModuleId::Docker),
                LogLevel::Ok,
                "docker compose plugin present",
            );
        } else {
            ctx.emit_log(
                Some(ModuleId::Docker),
                LogLevel::Fail,
                "docker compose plugin missing",
            );
            ok = false;
        }

        for account in ctx.target_users {
            if account.name == "root" {
                continue;
            }
            if !user_in_group(ctx.runner, &account.name, "docker")? {
                ctx.emit_log(
                    Some(ModuleId::Docker),
                    LogLevel::Fail,
                    format!("{} is not in the docker group", account.name),
                );
                ok = false;
            }
        }

        Ok(ok)
    }
}

fn docker_repository(
    ctx: &mut ModuleCtx<'_>,
    mode: RepositoryMode,
) -> std::result::Result<ReconcileAction, ReconcileError> {
    let arch = ctx.runner.dpkg_arch()?;
    let codename =
        lsb_release_codename(ctx.runner).map_err(|err| ReconcileError::CommandFailed {
            command: "lsb_release -cs".to_string(),
            message: err.to_string(),
        })?;
    let list_path = ctx.system_path(DOCKER_LIST_PATH);
    let keyring_path = ctx.system_path(DOCKER_KEYRING_PATH);
    let source_line = format!(
        "deb [arch={arch} signed-by={DOCKER_KEYRING_PATH}] https://download.docker.com/linux/ubuntu {codename} stable"
    );
    let legacy = ctx.is_legacy(ModuleId::Docker);
    let spec = RepositorySpec {
        module: ModuleId::Docker,
        list_path: &list_path,
        keyring_path: &keyring_path,
        key_url: DOCKER_KEY_URL,
        source_line: &source_line,
        legacy,
        mode,
    };
    ctx.reconcile_repository(&spec)
}
