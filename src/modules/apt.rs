use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;

use crate::config::{Config, ModuleId};
use crate::events::LogLevel;
use crate::modules::{
    apt_installed_version, apt_is_installed, apt_remove_packages, plan_apt_packages,
    protected_apt_packages, require_commands, Module, ModuleCtx, ModuleError, ModuleOutcome,
};
use crate::reconcile::ResourceState;
use crate::runtime::apt::{apt_available, apt_candidates};

pub struct AptModule;

pub fn configured_packages(config: &Config) -> Vec<String> {
    let set: BTreeSet<String> = config
        .apt
        .packages
        .values()
        .flat_map(|list| list.iter())
        .filter(|pkg| !pkg.is_empty())
        .cloned()
        .collect();
    set.into_iter().collect()
}

impl Module for AptModule {
    fn id(&self) -> ModuleId {
        ModuleId::Apt
    }

    fn description(&self) -> &'static str {
        "Install and upgrade configured APT packages"
    }

    fn inspect(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        let configured: BTreeSet<String> = configured_packages(ctx.config).into_iter().collect();
        inspect_dropped_packages(ctx, &configured)
    }

    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let packages = configured_packages(ctx.config);
        let configured: BTreeSet<String> = packages.iter().cloned().collect();
        let summary = if packages.is_empty() {
            "Selected APT packages: <none>".to_string()
        } else {
            format!("Selected APT packages: {}", packages.join(" "))
        };
        let mut lines = vec![summary];
        if !packages.is_empty() {
            let refs: Vec<&str> = packages.iter().map(String::as_str).collect();
            lines.extend(plan_apt_packages(ctx, &refs)?);
        }
        lines.extend(dropped_plan_lines(ctx, &configured));
        Ok(lines)
    }

    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        require_commands(ctx, ModuleId::Apt, &["apt-get", "dpkg-query"])?;

        ctx.emit_step(Some(ModuleId::Apt), "Collecting APT packages from config");
        let packages = configured_packages(ctx.config);
        let configured: BTreeSet<String> = packages.iter().cloned().collect();

        if !packages.is_empty() {
            if ctx.flags.should_upgrade() || ctx.flags.should_force() {
                ctx.emit_step(Some(ModuleId::Apt), "Updating apt index");
                let out = ctx.runner.run_apt(&["update", "-q"])?;
                if !out.success() {
                    return Err(ModuleError::CommandFailed {
                        command: "apt-get update -q".to_string(),
                        message: out.stderr.trim().to_string(),
                    }
                    .into());
                }
                ctx.emit_log(Some(ModuleId::Apt), LogLevel::Ok, "apt index updated");
            }

            let refs: Vec<&str> = packages.iter().map(String::as_str).collect();
            ctx.emit_step(
                Some(ModuleId::Apt),
                format!("Checking {} package candidates", refs.len()),
            );
            let candidates = match apt_candidates(ctx.runner, &refs) {
                Ok(map) => map,
                Err(_) => {
                    ctx.emit_log(
                        Some(ModuleId::Apt),
                        LogLevel::Fail,
                        "Cannot read the APT cache. Check apt-cache policy.",
                    );
                    return Err(ModuleError::CommandFailed {
                        command: "apt-cache policy".to_string(),
                        message: "Cannot read the APT cache. Check apt-cache policy.".to_string(),
                    }
                    .into());
                }
            };

            let mut available = Vec::new();
            let mut unavailable = Vec::new();
            for pkg in &packages {
                // Always pass `Some(...)` (empty string when absent from batch output) so
                // `apt_available` checks `showpkg` directly without re-running `apt-cache policy`.
                let cand = candidates.get(pkg).map(String::as_str).unwrap_or("");
                if apt_available(ctx.runner, pkg, Some(cand))? {
                    available.push(pkg.as_str());
                } else {
                    unavailable.push(pkg.as_str());
                }
            }

            if !unavailable.is_empty() {
                ctx.emit_warn(
                    ModuleId::Apt,
                    format!(
                        "Not available on this Ubuntu release — skipped: {}",
                        unavailable.join(" ")
                    ),
                );
            }

            if available.is_empty() {
                ctx.emit_warn(
                    ModuleId::Apt,
                    "None of the configured APT packages are available on this release",
                );
            } else {
                let mut pre_versions: BTreeMap<&str, Option<String>> = BTreeMap::new();
                for &pkg in &available {
                    pre_versions.insert(pkg, apt_installed_version(ctx.runner, pkg)?);
                }

                if ctx.flags.should_force() {
                    ctx.emit_step(Some(ModuleId::Apt), "Reinstalling APT packages");
                    let mut args = vec!["install", "-y", "-q", "--reinstall"];
                    args.extend_from_slice(&available);
                    let out = ctx.runner.run_apt(&args)?;
                    if !out.success() {
                        return Err(ModuleError::CommandFailed {
                            command: format!("apt-get {}", args.join(" ")),
                            message: out.stderr.trim().to_string(),
                        }
                        .into());
                    }
                } else if ctx.flags.should_upgrade() {
                    ctx.emit_step(Some(ModuleId::Apt), "Installing/upgrading APT packages");
                    let mut args = vec!["install", "-y", "-q"];
                    args.extend_from_slice(&available);
                    let out = ctx.runner.run_apt(&args)?;
                    if !out.success() {
                        return Err(ModuleError::CommandFailed {
                            command: format!("apt-get {}", args.join(" ")),
                            message: out.stderr.trim().to_string(),
                        }
                        .into());
                    }
                } else {
                    let missing: Vec<&str> = available
                        .iter()
                        .copied()
                        .filter(|pkg| pre_versions.get(pkg).and_then(Option::as_deref).is_none())
                        .collect();
                    if !missing.is_empty() {
                        ctx.emit_step(Some(ModuleId::Apt), "Installing missing APT packages");
                        let mut args = vec!["install", "-y", "-q"];
                        args.extend_from_slice(&missing);
                        let out = ctx.runner.run_apt(&args)?;
                        if !out.success() {
                            return Err(ModuleError::CommandFailed {
                                command: format!("apt-get {}", args.join(" ")),
                                message: out.stderr.trim().to_string(),
                            }
                            .into());
                        }
                    }
                }

                let mut installed_n = 0usize;
                let mut upgraded_n = 0usize;
                let mut current_n = 0usize;
                for &pkg in &available {
                    let pre = pre_versions.get(pkg).and_then(Option::as_deref);
                    let post = apt_installed_version(ctx.runner, pkg)?;
                    match (pre, post.as_deref()) {
                        (None, Some(_)) => {
                            installed_n += 1;
                            ctx.tally.installed += 1;
                            ctx.inventory.apt.installed_packages.insert(pkg.to_string());
                            ctx.inventory.apt.managed = true;
                        }
                        (Some(p), Some(q)) if p != q => {
                            upgraded_n += 1;
                            ctx.tally.upgraded += 1;
                        }
                        (Some(_), _) => {
                            current_n += 1;
                            ctx.tally.current += 1;
                        }
                        (None, None) => {}
                    }
                }

                ctx.emit_log(
                    Some(ModuleId::Apt),
                    LogLevel::Info,
                    format!(
                        "APT: {installed_n} installed, {upgraded_n} upgraded, {current_n} current"
                    ),
                );
            }
        }

        let dropped = dropped_packages(ctx, &configured);
        if !dropped.is_empty() {
            let protected = protected_apt_packages(ctx.config);
            remove_tracked_packages(ctx, &dropped, &protected)?;
            if ctx.inventory.apt.installed_packages.is_empty()
                && !ctx.inventory.apt.legacy_untracked
            {
                ctx.inventory.apt.managed = false;
            }
        } else if packages.is_empty() {
            ctx.emit_log(
                Some(ModuleId::Apt),
                LogLevel::Skip,
                "No APT packages configured",
            );
        }

        Ok(ctx.outcome_since(ModuleId::Apt, note_start))
    }

    fn verify(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        require_commands(ctx, ModuleId::Apt, &["dpkg-query"])?;

        let packages = configured_packages(ctx.config);
        let configured: BTreeSet<String> = packages.iter().cloned().collect();
        let mut present = 0usize;
        let mut missing = Vec::new();
        let mut unavailable = Vec::new();

        if !packages.is_empty() {
            require_commands(ctx, ModuleId::Apt, &["apt-cache"])?;
            let refs: Vec<&str> = packages.iter().map(String::as_str).collect();
            let candidates = match apt_candidates(ctx.runner, &refs) {
                Ok(map) => map,
                Err(_) => {
                    ctx.emit_log(
                        Some(ModuleId::Apt),
                        LogLevel::Fail,
                        "Cannot read the APT cache. Check apt-cache policy.",
                    );
                    return Err(ModuleError::CommandFailed {
                        command: "apt-cache policy".to_string(),
                        message: "Cannot read the APT cache. Check apt-cache policy.".to_string(),
                    }
                    .into());
                }
            };

            for pkg in &packages {
                if apt_is_installed(ctx.runner, pkg)? {
                    present += 1;
                } else {
                    let cand = candidates.get(pkg).map(String::as_str).unwrap_or("");
                    if !apt_available(ctx.runner, pkg, Some(cand))? {
                        unavailable.push(pkg.as_str());
                    } else {
                        missing.push(pkg.as_str());
                    }
                }
            }

            if !unavailable.is_empty() {
                ctx.emit_log(
                    Some(ModuleId::Apt),
                    LogLevel::Skip,
                    format!("not available on this release: {}", unavailable.join(" ")),
                );
            }
        }

        let stale = stale_unprotected_packages(ctx, &configured)?;
        let mut ok = true;

        if !missing.is_empty() {
            ctx.emit_log(
                Some(ModuleId::Apt),
                LogLevel::Fail,
                format!(
                    "{} configured package(s) not installed: {}",
                    missing.len(),
                    missing.join(" ")
                ),
            );
            ok = false;
        }
        if !stale.is_empty() {
            ctx.emit_log(
                Some(ModuleId::Apt),
                LogLevel::Fail,
                format!(
                    "{} dropped package(s) still installed: {}",
                    stale.len(),
                    stale.join(" ")
                ),
            );
            ok = false;
        }
        if !ok {
            return Ok(false);
        }

        if packages.is_empty() {
            ctx.emit_log(
                Some(ModuleId::Apt),
                LogLevel::Skip,
                "No APT packages configured",
            );
            return Ok(true);
        }

        ctx.emit_log(
            Some(ModuleId::Apt),
            LogLevel::Ok,
            format!("{present} configured package(s) installed"),
        );
        Ok(true)
    }

    fn inspect_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        let configured = BTreeSet::new();
        inspect_dropped_packages(ctx, &configured)
    }

    fn plan_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let configured = BTreeSet::new();
        let mut lines = dropped_plan_lines(ctx, &configured);
        if ctx.inventory.apt.legacy_untracked {
            lines.push(
                "Warning: pre-inventory APT packages were not tracked and must be removed manually if desired"
                    .to_string(),
            );
        }
        if lines.is_empty() {
            lines.push("No tracked APT packages to remove".to_string());
        }
        Ok(lines)
    }

    fn remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        let pkgs: Vec<String> = ctx
            .inventory
            .apt
            .installed_packages
            .iter()
            .cloned()
            .collect();
        if !pkgs.is_empty() {
            require_commands(ctx, ModuleId::Apt, &["apt-get", "dpkg-query"])?;
            let protected = protected_apt_packages(ctx.config);
            remove_tracked_packages(ctx, &pkgs, &protected)?;
        }
        if ctx.inventory.apt.legacy_untracked {
            ctx.emit_warn(
                ModuleId::Apt,
                "Pre-inventory APT packages were not tracked and will not be auto-removed; remove any unwanted legacy packages manually",
            );
            ctx.inventory.apt.legacy_untracked = false;
        }
        ctx.inventory.apt.managed = !ctx.inventory.apt.installed_packages.is_empty();
        Ok(ctx.outcome_since(ModuleId::Apt, note_start))
    }

    fn verify_absent(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        if ctx.inventory.apt.installed_packages.is_empty() {
            return Ok(true);
        }
        require_commands(ctx, ModuleId::Apt, &["dpkg-query"])?;
        let configured = BTreeSet::new();
        let stale = stale_unprotected_packages(ctx, &configured)?;
        if !stale.is_empty() {
            ctx.emit_log(
                Some(ModuleId::Apt),
                LogLevel::Fail,
                format!(
                    "{} tracked APT package(s) still installed: {}",
                    stale.len(),
                    stale.join(" ")
                ),
            );
            return Ok(false);
        }
        ctx.emit_log(
            Some(ModuleId::Apt),
            LogLevel::Ok,
            "All removable tracked APT packages absent",
        );
        Ok(true)
    }
}

fn is_pkg_protected(pkg: &str, protected: &BTreeSet<String>) -> bool {
    protected.contains(pkg)
        || pkg
            .split_once(':')
            .is_some_and(|(base, _)| protected.contains(base))
}

fn dropped_packages(ctx: &ModuleCtx<'_>, configured: &BTreeSet<String>) -> Vec<String> {
    ctx.inventory
        .apt
        .installed_packages
        .difference(configured)
        .cloned()
        .collect()
}

fn stale_unprotected_packages(
    ctx: &ModuleCtx<'_>,
    configured: &BTreeSet<String>,
) -> Result<Vec<String>> {
    let protected = protected_apt_packages(ctx.config);
    let mut stale = Vec::new();
    for pkg in dropped_packages(ctx, configured) {
        if is_pkg_protected(&pkg, &protected) {
            continue;
        }
        if apt_is_installed(ctx.runner, &pkg)? {
            stale.push(pkg);
        }
    }
    Ok(stale)
}

fn inspect_dropped_packages(ctx: &mut ModuleCtx<'_>, configured: &BTreeSet<String>) -> Result<()> {
    if !ctx.runner.is_installed("dpkg-query") {
        return Ok(());
    }
    for pkg in stale_unprotected_packages(ctx, configured)? {
        ctx.reconciler.report(
            ModuleId::Apt,
            &format!("apt.package.{pkg}"),
            None,
            ResourceState::Pending,
            "absent",
            "present",
            "pending removal",
            false,
        );
    }
    Ok(())
}

fn dropped_plan_lines(ctx: &ModuleCtx<'_>, configured: &BTreeSet<String>) -> Vec<String> {
    let dropped = dropped_packages(ctx, configured);
    if dropped.is_empty() {
        return Vec::new();
    }
    let protected = protected_apt_packages(ctx.config);
    let has_dpkg_query = ctx.runner.is_installed("dpkg-query");
    let verb = if ctx.flags.purge { "Purge" } else { "Remove" };
    let mut lines = Vec::new();
    for pkg in dropped {
        let installed = if has_dpkg_query {
            apt_is_installed(ctx.runner, &pkg).unwrap_or(false)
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
    lines
}

fn remove_tracked_packages(
    ctx: &mut ModuleCtx<'_>,
    pkgs: &[String],
    protected: &BTreeSet<String>,
) -> Result<()> {
    let report = apt_remove_packages(ctx, ModuleId::Apt, pkgs, protected)?;
    let mut kept: BTreeSet<String> = report.protected_blocked.into_iter().collect();
    for (pkg, _) in report.cascade_blocked {
        kept.insert(pkg);
    }
    for pkg in pkgs {
        if !kept.contains(pkg) {
            ctx.inventory.apt.installed_packages.remove(pkg);
        }
    }
    Ok(())
}
