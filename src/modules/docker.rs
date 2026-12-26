use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::config::accounts::TargetAccount;
use crate::config::ModuleId;
use crate::events::{LogLevel, NoteKind};
use crate::modules::{
    apt_install_group_with_report, apt_is_installed, apt_remove_packages, ensure_apt_packages,
    is_pkg_protected, lsb_release_codename, plan_apt_packages, protected_apt_packages,
    require_commands, sha256_hex, user_in_group, Module, ModuleCtx, ModuleError, ModuleOutcome,
};
use crate::reconcile::repository::{
    remove_repository, RepositoryMode, RepositoryRemoveSpec, RepositorySpec,
};
use crate::reconcile::service::{inspect_service, reconcile_service};
use crate::reconcile::{DriftDetails, DriftField, ReconcileAction, ReconcileError, ResourceState};

pub(crate) const DOCKER_PREREQS: [&str; 4] = ["ca-certificates", "curl", "gnupg", "lsb-release"];
pub(crate) const DOCKER_PACKAGES: [&str; 5] = [
    "docker-ce",
    "docker-ce-cli",
    "containerd.io",
    "docker-buildx-plugin",
    "docker-compose-plugin",
];
const DOCKER_SERVICES: [&str; 3] = ["docker.service", "docker.socket", "containerd.service"];
const DOCKER_PURGE_DIRS: [&str; 3] = ["/var/lib/docker", "/var/lib/containerd", "/etc/docker"];
const DOCKER_LIST_PATH: &str = "/etc/apt/sources.list.d/docker.list";
const DOCKER_KEYRING_PATH: &str = "/etc/apt/keyrings/docker.gpg";
const DOCKER_KEY_URL: &str = "https://download.docker.com/linux/ubuntu/gpg";
const DOCKER_SERVICE_KEY: &str = "docker.service.docker";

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
            let details = docker_group_drift_details(account, "present", actual);
            ctx.reconciler.decide_with_details(
                ModuleId::Docker,
                &key,
                None,
                "present",
                actual,
                account_legacy,
                details,
            )?;
        }
        for user in dropped_docker_users(ctx) {
            if let Some(account) = lookup_docker_account(ctx, &user)? {
                inspect_docker_group_remove(ctx, &account)?;
            }
        }
        Ok(())
    }

    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let mut lines = vec![
            "Software: Docker Engine, CLI, containerd, Buildx and Compose (existing upgrade controls apply)".to_string(),
        ];
        lines.extend(plan_apt_packages(ctx, &DOCKER_PACKAGES)?);
        for user in dropped_docker_users(ctx) {
            if lookup_docker_account(ctx, &user)?.is_some() {
                lines.push(format!("- Remove {user} from docker group"));
            } else {
                lines.push(format!("- Clean up deleted user {user} from inventory"));
            }
        }
        Ok(lines)
    }

    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        require_commands(ctx, ModuleId::Docker, &["apt-get", "dpkg", "systemctl"])?;
        ensure_apt_packages(ctx, &DOCKER_PREREQS)?;

        let mut had_drift = false;
        match docker_repository(ctx, RepositoryMode::Apply) {
            Ok(_) => {
                ctx.inventory.docker.repo_managed = true;
                ctx.inventory.docker.managed = true;
                let mut missing_pkgs = Vec::new();
                for pkg in DOCKER_PACKAGES {
                    if !apt_is_installed(ctx.runner, pkg)? {
                        missing_pkgs.push(pkg);
                    }
                }
                apt_install_group_with_report(
                    ctx,
                    ModuleId::Docker,
                    "docker",
                    "docker-ce",
                    &DOCKER_PACKAGES,
                )?;
                for pkg in missing_pkgs {
                    if apt_is_installed(ctx.runner, pkg)? {
                        ctx.inventory
                            .docker
                            .installed_packages
                            .insert(pkg.to_string());
                    }
                }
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
            let details = docker_group_drift_details(account, "present", actual);
            let action = ctx.reconciler.decide_with_details(
                ModuleId::Docker,
                &key,
                None,
                "present",
                actual,
                account_legacy,
                details,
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
                    ctx.inventory
                        .docker
                        .group_users
                        .insert(account.name.clone());
                    ctx.inventory.docker.managed = true;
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
                    ctx.inventory
                        .docker
                        .group_users
                        .insert(account.name.clone());
                    ctx.inventory.docker.managed = true;
                }
                ReconcileAction::AcceptedDrift => {
                    ctx.inventory.docker.managed = true;
                }
                ReconcileAction::Unknown => {}
            }
        }

        for user in dropped_docker_users(ctx) {
            if remove_docker_group_user(ctx, &user)? == GroupRemoveOutcome::Drift {
                had_drift = true;
            }
        }

        match reconcile_service(
            ctx.reconciler,
            ctx.runner.as_cmd_exec(),
            ModuleId::Docker,
            "docker",
            legacy,
        ) {
            Ok(ReconcileAction::AcceptedDrift) => {
                ctx.inventory.docker.managed = true;
            }
            Ok(_) => {
                ctx.inventory.docker.service_managed = true;
                ctx.inventory.docker.managed = true;
            }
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

        if ctx.reconciler.is_accepted_drift(DOCKER_SERVICE_KEY) {
            ctx.emit_log(
                Some(ModuleId::Docker),
                LogLevel::Ok,
                "docker service: accepted drift preserved",
            );
        } else {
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
            if ctx.reconciler.is_accepted_drift(&docker_group_key(account)) {
                ctx.emit_log(
                    Some(ModuleId::Docker),
                    LogLevel::Ok,
                    format!("{}: accepted docker group drift preserved", account.name),
                );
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

        for user in dropped_docker_users(ctx) {
            if let Some(account) = lookup_docker_account(ctx, &user)? {
                if user_in_group(ctx.runner, &account.name, "docker")? {
                    ctx.emit_log(
                        Some(ModuleId::Docker),
                        LogLevel::Fail,
                        format!("{} is still in the docker group", account.name),
                    );
                    ok = false;
                }
            }
        }

        Ok(ok)
    }

    fn inspect_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        let protected = protected_apt_packages(ctx.config);
        let owned_pkgs: Vec<String> = ctx
            .inventory
            .docker
            .installed_packages
            .iter()
            .cloned()
            .collect();
        let any_pkg_protected = owned_pkgs.iter().any(|p| is_pkg_protected(p, &protected));

        if ctx.inventory.docker.repo_managed && !any_pkg_protected {
            match docker_remove_repository(ctx, RepositoryMode::Inspect) {
                Ok(_) | Err(ReconcileError::Drift { .. }) => {}
                Err(err) => return Err(err.into()),
            }
        }
        if ctx.inventory.docker.service_managed && !any_pkg_protected {
            let _ = inspect_docker_service_remove(ctx)?;
        }
        if ctx.runner.is_installed("dpkg-query") {
            for pkg in &owned_pkgs {
                if is_pkg_protected(pkg, &protected) {
                    continue;
                }
                if apt_is_installed(ctx.runner, pkg)? {
                    ctx.reconciler.report(
                        ModuleId::Docker,
                        &format!("docker.package.{pkg}"),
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
        let group_users: Vec<String> = ctx.inventory.docker.group_users.iter().cloned().collect();
        for user in group_users {
            if user == "root" {
                continue;
            }
            if let Some(account) = lookup_docker_account(ctx, &user)? {
                let _ = inspect_docker_group_remove(ctx, &account)?;
            }
        }
        Ok(())
    }

    fn plan_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        let protected = protected_apt_packages(ctx.config);
        let owned_pkgs: Vec<String> = ctx
            .inventory
            .docker
            .installed_packages
            .iter()
            .cloned()
            .collect();
        let any_pkg_protected = owned_pkgs.iter().any(|p| is_pkg_protected(p, &protected));
        let verb = if ctx.flags.purge { "Purge" } else { "Remove" };

        if ctx.inventory.docker.service_managed {
            if any_pkg_protected {
                lines.push(
                    "Would keep docker services active because an owned package is protected"
                        .to_string(),
                );
            } else {
                lines.push(format!(
                    "- Stop and disable services: {}",
                    DOCKER_SERVICES.join(", ")
                ));
            }
        }

        let group_users: Vec<String> = ctx.inventory.docker.group_users.iter().cloned().collect();
        for user in group_users {
            if user == "root" {
                continue;
            }
            if lookup_docker_account(ctx, &user)?.is_some() {
                lines.push(format!("- Remove {user} from docker group"));
            } else {
                lines.push(format!("- Clean up deleted user {user} from inventory"));
            }
        }

        for pkg in &owned_pkgs {
            if is_pkg_protected(pkg, &protected) {
                lines.push(format!(
                    "Would keep protected package {pkg} (required by system or enabled module)"
                ));
            } else {
                lines.push(format!("- {verb} package: {pkg}"));
            }
        }

        if ctx.inventory.docker.repo_managed {
            if any_pkg_protected {
                lines.push(format!(
                    "Would keep APT repository {DOCKER_LIST_PATH} because an owned package is protected"
                ));
            } else {
                lines.push(format!(
                    "- Remove APT repository: {DOCKER_LIST_PATH} and {DOCKER_KEYRING_PATH}"
                ));
            }
        }

        if !any_pkg_protected {
            if ctx.flags.purge {
                lines.push(format!(
                    "- Purge data directories: {}",
                    DOCKER_PURGE_DIRS.join(", ")
                ));
            } else {
                lines.push(
                    "Docker data in /var/lib/docker will be preserved (use --purge to remove)"
                        .to_string(),
                );
            }
        }

        if lines.is_empty() {
            lines.push("Nothing to remove for docker".to_string());
        }
        Ok(lines)
    }

    fn remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        let protected = protected_apt_packages(ctx.config);
        let owned_pkgs: Vec<String> = ctx
            .inventory
            .docker
            .installed_packages
            .iter()
            .cloned()
            .collect();
        let any_pkg_protected = owned_pkgs.iter().any(|p| is_pkg_protected(p, &protected));

        // Pre-mutation drift checks: abort before changing anything if any managed resource drifted.
        let mut had_drift = false;
        if ctx.inventory.docker.repo_managed && !any_pkg_protected {
            match docker_remove_repository(ctx, RepositoryMode::Inspect) {
                Ok(_) => {}
                Err(ReconcileError::Drift { .. }) => had_drift = true,
                Err(err) => return Err(err.into()),
            }
        }
        if ctx.inventory.docker.service_managed
            && !any_pkg_protected
            && inspect_docker_service_remove(ctx)? == ReconcileAction::Drift
        {
            had_drift = true;
        }
        let group_users: Vec<String> = ctx.inventory.docker.group_users.iter().cloned().collect();
        if !any_pkg_protected {
            for user in &group_users {
                if user == "root" {
                    continue;
                }
                if let Some(account) = lookup_docker_account(ctx, user)? {
                    if inspect_docker_group_remove(ctx, &account)? == ReconcileAction::Drift {
                        had_drift = true;
                    }
                }
            }
        }
        if had_drift {
            return Ok(ModuleOutcome::Drift);
        }

        if !owned_pkgs.is_empty() {
            require_commands(ctx, ModuleId::Docker, &["apt-get", "dpkg-query"])?;
            let report = apt_remove_packages(ctx, ModuleId::Docker, &owned_pkgs, &protected)?;
            let mut kept: BTreeSet<String> = report.protected_blocked.into_iter().collect();
            for (pkg, _) in report.cascade_blocked {
                kept.insert(pkg);
            }
            for pkg in &owned_pkgs {
                if !kept.contains(pkg) {
                    ctx.inventory.docker.installed_packages.remove(pkg);
                }
            }
        }

        if !ctx.inventory.docker.installed_packages.is_empty() {
            ctx.emit_warn(
                ModuleId::Docker,
                "Keeping docker APT repository, services, and group memberships because owned package(s) were retained",
            );
        } else {
            if (ctx.inventory.docker.service_managed || !owned_pkgs.is_empty())
                && ctx.runner.is_installed("systemctl")
            {
                for unit in DOCKER_SERVICES {
                    let out = ctx
                        .runner
                        .run_quiet("systemctl", &["disable", "--now", unit])?;
                    if !out.success() && !is_unit_absent_or_inactive(&out.stderr) {
                        return Err(ModuleError::CommandFailed {
                            command: format!("systemctl disable --now {unit}"),
                            message: out.stderr.trim().to_string(),
                        }
                        .into());
                    }
                }
            }

            for user in group_users {
                if remove_docker_group_user(ctx, &user)? == GroupRemoveOutcome::Drift {
                    return Ok(ModuleOutcome::Drift);
                }
            }

            if ctx.inventory.docker.repo_managed {
                match docker_remove_repository(ctx, RepositoryMode::Apply) {
                    Ok(_) => ctx.inventory.docker.repo_managed = false,
                    Err(ReconcileError::Drift { .. }) => return Ok(ModuleOutcome::Drift),
                    Err(err) => return Err(err.into()),
                }
            }
            if ctx.inventory.docker.service_managed {
                ctx.reconciler.remove_baseline(DOCKER_SERVICE_KEY)?;
                ctx.inventory.docker.service_managed = false;
            }
            if ctx.flags.purge {
                for dir in DOCKER_PURGE_DIRS {
                    let path = ctx.system_path(dir);
                    if remove_path_no_follow(&path)? {
                        ctx.record_removed(ModuleId::Docker, dir, Some("purged"));
                    }
                }
            } else {
                ctx.add_note(
                    NoteKind::Info,
                    ModuleId::Docker,
                    "-",
                    "Docker data in /var/lib/docker was preserved. Run with --purge to delete containers, images, and volumes.",
                );
            }
        }

        ctx.inventory.docker.managed = !ctx.inventory.docker.installed_packages.is_empty()
            || ctx.inventory.docker.repo_managed
            || ctx.inventory.docker.service_managed
            || !ctx.inventory.docker.group_users.is_empty();
        Ok(ctx.outcome_since(ModuleId::Docker, note_start))
    }

    fn verify_absent(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        let mut ok = true;
        let protected = protected_apt_packages(ctx.config);
        let owned_pkgs: Vec<String> = ctx
            .inventory
            .docker
            .installed_packages
            .iter()
            .cloned()
            .collect();
        let any_pkg_protected = owned_pkgs.iter().any(|p| is_pkg_protected(p, &protected));

        if !any_pkg_protected
            && (ctx.inventory.docker.service_managed || !owned_pkgs.is_empty())
            && ctx.runner.is_installed("systemctl")
            && ctx
                .runner
                .as_cmd_exec()
                .run_status("systemctl", &["is-active", "--quiet", "docker"])?
                == 0
        {
            ctx.emit_log(
                Some(ModuleId::Docker),
                LogLevel::Fail,
                "docker service is still active",
            );
            ok = false;
        }

        let removable_pkgs: Vec<&String> = owned_pkgs
            .iter()
            .filter(|p| !is_pkg_protected(p, &protected))
            .collect();
        if !removable_pkgs.is_empty() {
            require_commands(ctx, ModuleId::Docker, &["dpkg-query"])?;
            for pkg in removable_pkgs {
                if apt_is_installed(ctx.runner, pkg)? {
                    ctx.emit_log(
                        Some(ModuleId::Docker),
                        LogLevel::Fail,
                        format!("docker package {pkg} is still installed"),
                    );
                    ok = false;
                }
            }
        }

        if ctx.inventory.docker.repo_managed
            && !any_pkg_protected
            && (fs::symlink_metadata(ctx.system_path(DOCKER_LIST_PATH)).is_ok()
                || fs::symlink_metadata(ctx.system_path(DOCKER_KEYRING_PATH)).is_ok())
        {
            ctx.emit_log(
                Some(ModuleId::Docker),
                LogLevel::Fail,
                "docker apt repository files are still present",
            );
            ok = false;
        }

        let group_users: Vec<String> = ctx.inventory.docker.group_users.iter().cloned().collect();
        for user in group_users {
            if user == "root" {
                continue;
            }
            if let Some(account) = lookup_docker_account(ctx, &user)? {
                if user_in_group(ctx.runner, &account.name, "docker")? {
                    ctx.emit_log(
                        Some(ModuleId::Docker),
                        LogLevel::Fail,
                        format!("{} is still in the docker group", account.name),
                    );
                    ok = false;
                }
            }
        }

        if ok {
            ctx.emit_log(Some(ModuleId::Docker), LogLevel::Ok, "docker is absent");
        }
        Ok(ok)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupRemoveOutcome {
    Removed,
    Drift,
}

fn dropped_docker_users(ctx: &ModuleCtx<'_>) -> Vec<String> {
    if ctx.flags.cli_users_explicit || ctx.config.users.is_empty() {
        return Vec::new();
    }
    let targets: BTreeSet<&str> = ctx
        .target_users
        .iter()
        .filter(|u| u.name != "root")
        .map(|u| u.name.as_str())
        .collect();
    ctx.inventory
        .docker
        .group_users
        .iter()
        .filter(|u| u.as_str() != "root" && !targets.contains(u.as_str()))
        .cloned()
        .collect()
}

fn lookup_docker_account(ctx: &ModuleCtx<'_>, user: &str) -> Result<Option<TargetAccount>> {
    if !ctx.runner.is_installed("getent") {
        return Ok(ctx.target_users.iter().find(|u| u.name == user).cloned());
    }
    let out = ctx.runner.probe("getent", &["passwd", user])?;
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
    let uid = parts[2]
        .parse::<u32>()
        .map_err(|_| ModuleError::CommandFailed {
            command: format!("getent passwd {user}"),
            message: format!("invalid uid in passwd entry: {}", parts[2]),
        })?;
    let gid = parts[3].parse::<u32>().unwrap_or(0);
    Ok(Some(TargetAccount {
        name: parts[0].to_string(),
        uid,
        gid,
        home: PathBuf::from(parts[5]),
        shell: parts[6].to_string(),
    }))
}

fn docker_group_drift_details(
    account: &TargetAccount,
    expected: &str,
    observed: &str,
) -> DriftDetails {
    let mut details = DriftDetails::default();
    if expected != observed {
        details.fields.push(DriftField {
            name: format!("docker group ({})", account.name),
            expected: expected.to_string(),
            observed: observed.to_string(),
        });
    }
    details
}

fn inspect_docker_group_remove(
    ctx: &mut ModuleCtx<'_>,
    account: &TargetAccount,
) -> Result<ReconcileAction> {
    let key = docker_group_key(account);
    let saved = ctx.reconciler.load_baseline(&key)?;
    let actual = if user_in_group(ctx.runner, &account.name, "docker")? {
        "present"
    } else {
        "absent"
    };
    let details = docker_group_drift_details(account, "absent", actual);
    Ok(ctx.reconciler.decide_removal_with_details(
        ModuleId::Docker,
        &key,
        None,
        "absent",
        actual,
        saved.is_none(),
        details,
    )?)
}

fn remove_docker_group_user(ctx: &mut ModuleCtx<'_>, user: &str) -> Result<GroupRemoveOutcome> {
    if user == "root" {
        ctx.inventory.docker.group_users.remove(user);
        return Ok(GroupRemoveOutcome::Removed);
    }
    let Some(account) = lookup_docker_account(ctx, user)? else {
        ctx.emit_warn(
            ModuleId::Docker,
            format!("Skipping deleted OS user '{user}' while removing docker group membership"),
        );
        if let Some(fallback) = ctx.target_users.iter().find(|u| u.name == user) {
            ctx.reconciler
                .remove_baseline(&docker_group_key(fallback))?;
        }
        ctx.inventory.docker.group_users.remove(user);
        return Ok(GroupRemoveOutcome::Removed);
    };

    let key = docker_group_key(&account);
    let action = inspect_docker_group_remove(ctx, &account)?;
    if action == ReconcileAction::Drift {
        return Ok(GroupRemoveOutcome::Drift);
    }

    if user_in_group(ctx.runner, &account.name, "docker")? {
        ctx.reconciler.begin(&key, "absent", "present")?;
        let out = ctx
            .runner
            .run_quiet("gpasswd", &["-d", &account.name, "docker"])?;
        if !out.success() {
            return Err(ModuleError::CommandFailed {
                command: format!("gpasswd -d {} docker", account.name),
                message: out.stderr.trim().to_string(),
            }
            .into());
        }
        ctx.add_note(
            NoteKind::Session,
            ModuleId::Docker,
            "-",
            format!(
                "Log out and back in for {}'s docker group removal to apply.",
                account.name
            ),
        );
        ctx.record_removed(
            ModuleId::Docker,
            &format!("docker group ({})", account.name),
            None,
        );
    }

    ctx.reconciler.remove_baseline(&key)?;
    ctx.inventory.docker.group_users.remove(&account.name);
    Ok(GroupRemoveOutcome::Removed)
}

fn inspect_docker_service_remove(ctx: &mut ModuleCtx<'_>) -> Result<ReconcileAction> {
    if !ctx.runner.is_installed("systemctl") {
        return Ok(ReconcileAction::Unchanged);
    }
    let output = ctx
        .runner
        .as_cmd_exec()
        .run_capture("systemctl", &["is-enabled", "docker"])?;
    let trimmed = output.stdout.trim();
    let actual = if trimmed.is_empty() {
        "absent"
    } else {
        trimmed
    };
    let saved = ctx.reconciler.load_baseline(DOCKER_SERVICE_KEY)?;
    let desired = if matches!(actual, "absent" | "not-found") {
        actual
    } else {
        "disabled"
    };
    let mut details = DriftDetails::default();
    if desired != actual {
        details.fields.push(DriftField {
            name: "systemd unit docker".to_string(),
            expected: desired.to_string(),
            observed: actual.to_string(),
        });
    }
    let action = ctx.reconciler.decide_removal_with_details(
        ModuleId::Docker,
        DOCKER_SERVICE_KEY,
        None,
        desired,
        actual,
        saved.is_none(),
        details,
    )?;
    if action != ReconcileAction::Drift
        && ctx
            .runner
            .as_cmd_exec()
            .run_status("systemctl", &["is-active", "--quiet", "docker"])?
            == 0
    {
        ctx.reconciler.report(
            ModuleId::Docker,
            &format!("{DOCKER_SERVICE_KEY}.runtime"),
            None,
            ResourceState::Pending,
            "inactive",
            "active",
            "service needs stopping",
            false,
        );
    }
    Ok(action)
}

fn is_unit_absent_or_inactive(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("not loaded")
        || lower.contains("not found")
        || lower.contains("does not exist")
        || lower.contains("no such file")
        || lower.contains("not active")
        || lower.contains("inactive")
}

fn remove_path_no_follow(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => {
            fs::remove_dir_all(path).map_err(|source| ModuleError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            Ok(true)
        }
        Ok(_) => {
            fs::remove_file(path).map_err(|source| ModuleError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            Ok(true)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(source) => Err(ModuleError::Io {
            path: path.to_path_buf(),
            source,
        }
        .into()),
    }
}

fn docker_remove_repository(
    ctx: &mut ModuleCtx<'_>,
    mode: RepositoryMode,
) -> std::result::Result<ReconcileAction, ReconcileError> {
    let list_path = ctx.system_path(DOCKER_LIST_PATH);
    let keyring_path = ctx.system_path(DOCKER_KEYRING_PATH);
    let legacy = ctx.reconciler.load_baseline("docker.repository")?.is_none();
    let spec = RepositoryRemoveSpec {
        module: ModuleId::Docker,
        list_path: &list_path,
        keyring_path: &keyring_path,
        legacy,
        mode,
    };
    remove_repository(ctx.reconciler, ctx.runner.as_cmd_exec(), &spec)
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
