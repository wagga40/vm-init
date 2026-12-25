use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;

use crate::config::{Config, ModuleId};
use crate::events::LogLevel;
use crate::modules::{
    apt_installed_version, apt_is_installed, plan_apt_packages, require_commands, Module,
    ModuleCtx, ModuleError, ModuleOutcome,
};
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

    fn inspect(&self, _ctx: &mut ModuleCtx<'_>) -> Result<()> {
        Ok(())
    }

    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let packages = configured_packages(ctx.config);
        let summary = if packages.is_empty() {
            "Selected APT packages: <none>".to_string()
        } else {
            format!("Selected APT packages: {}", packages.join(" "))
        };
        let mut lines = vec![summary];
        let refs: Vec<&str> = packages.iter().map(String::as_str).collect();
        lines.extend(plan_apt_packages(ctx, &refs)?);
        Ok(lines)
    }

    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        require_commands(ctx, ModuleId::Apt, &["apt-get", "dpkg-query"])?;

        ctx.emit_step(Some(ModuleId::Apt), "Collecting APT packages from config");
        let packages = configured_packages(ctx.config);
        if packages.is_empty() {
            ctx.emit_log(
                Some(ModuleId::Apt),
                LogLevel::Skip,
                "No APT packages configured",
            );
            return Ok(ModuleOutcome::Ok);
        }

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
            return Ok(ctx.outcome_since(ModuleId::Apt, note_start));
        }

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
            format!("APT: {installed_n} installed, {upgraded_n} upgraded, {current_n} current"),
        );

        Ok(ctx.outcome_since(ModuleId::Apt, note_start))
    }

    fn verify(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        require_commands(ctx, ModuleId::Apt, &["dpkg-query", "apt-cache"])?;

        let packages = configured_packages(ctx.config);
        if packages.is_empty() {
            ctx.emit_log(
                Some(ModuleId::Apt),
                LogLevel::Skip,
                "No APT packages configured",
            );
            return Ok(true);
        }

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

        let mut present = 0usize;
        let mut missing = Vec::new();
        let mut unavailable = Vec::new();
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
            return Ok(false);
        }

        ctx.emit_log(
            Some(ModuleId::Apt),
            LogLevel::Ok,
            format!("{present} configured package(s) installed"),
        );
        Ok(true)
    }
}
