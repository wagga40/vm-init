use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::net::IpAddr;
use std::path::Path;

use anyhow::Result;
use ipnet::IpNet;
use serde_json::{Map, Value};

use crate::config::ModuleId;
use crate::events::LogLevel;
use crate::layout::write_atomic_file;
use crate::modules::{
    apt_is_installed, apt_remove_packages, is_pkg_protected, protected_apt_packages,
    require_commands, sha256_hex, Module, ModuleCtx, ModuleError, ModuleOutcome,
};
use crate::reconcile::diff::{diff_file_content, observe_path_for_diff};
use crate::reconcile::{DriftDetails, DriftField, ReconcileAction, ResourceState};
use crate::runtime::{PolicyRcGuard, DEFAULT_POLICY_RC_PATH};

const FAIL2BAN_KEY: &str = "fail2ban.configuration";
const FAIL2BAN_CONFIG_PATH: &str = "/etc/fail2ban/jail.d/vm-init.local";

pub struct Fail2banModule;

impl Module for Fail2banModule {
    fn id(&self) -> ModuleId {
        ModuleId::Fail2ban
    }

    fn description(&self) -> &'static str {
        "Install and configure Fail2ban brute-force protection"
    }

    fn inspect(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        let _ = inspect_fail2ban(ctx)?;
        Ok(())
    }

    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let banaction = resolve_banaction(ctx);
        let sshd_enabled = ctx
            .config
            .fail2ban
            .jails
            .get("sshd")
            .is_some_and(|j| j.enabled);
        Ok(vec![
            format!(
                "Policy: bantime={}, findtime={}, maxretry={}, backend={}, banaction={banaction}",
                ctx.config.fail2ban.bantime,
                ctx.config.fail2ban.findtime,
                ctx.config.fail2ban.maxretry,
                ctx.config.fail2ban.backend
            ),
            format!("Jails: sshd={sshd_enabled}"),
        ])
    }

    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        require_commands(ctx, ModuleId::Fail2ban, &["apt-get", "systemctl"])?;

        // Block service auto-start during APT install: fail2ban uses Type=notify
        // and its initial start against an empty config can hang past timeouts.
        let was_installed = ctx.runner.is_installed("fail2ban-client");
        if !was_installed {
            ctx.emit_step(Some(ModuleId::Fail2ban), "Installing fail2ban");
            let upd = ctx.runner.run_apt(&["update", "-q"])?;
            if !upd.success() {
                return Err(ModuleError::CommandFailed {
                    command: "apt-get update -q".to_string(),
                    message: upd.stderr.trim().to_string(),
                }
                .into());
            }
            let _guard = PolicyRcGuard::acquire(ctx.system_path(DEFAULT_POLICY_RC_PATH))?;
            let inst = ctx.runner.run_apt(&["install", "-y", "-q", "fail2ban"])?;
            drop(_guard);
            if !inst.success() {
                ctx.emit_log(
                    Some(ModuleId::Fail2ban),
                    LogLevel::Fail,
                    "Failed to install fail2ban package",
                );
                return Err(ModuleError::CommandFailed {
                    command: "apt-get install -y -q fail2ban".to_string(),
                    message: inst.stderr.trim().to_string(),
                }
                .into());
            }
            ctx.inventory.fail2ban.installed_package = true;
            ctx.emit_log(Some(ModuleId::Fail2ban), LogLevel::Ok, "fail2ban installed");
        } else if ctx.flags.should_force() {
            ctx.emit_step(Some(ModuleId::Fail2ban), "Reinstalling fail2ban (--force)");
            let _guard = PolicyRcGuard::acquire(ctx.system_path(DEFAULT_POLICY_RC_PATH))?;
            let inst = ctx
                .runner
                .run_apt(&["install", "-y", "-q", "--reinstall", "fail2ban"])?;
            drop(_guard);
            if !inst.success() {
                return Err(ModuleError::CommandFailed {
                    command: "apt-get install -y -q --reinstall fail2ban".to_string(),
                    message: inst.stderr.trim().to_string(),
                }
                .into());
            }
            ctx.emit_log(
                Some(ModuleId::Fail2ban),
                LogLevel::Ok,
                "fail2ban reinstalled",
            );
        } else {
            ctx.emit_log(
                Some(ModuleId::Fail2ban),
                LogLevel::Skip,
                "fail2ban already installed",
            );
        }

        let destination = ctx.system_path(FAIL2BAN_CONFIG_PATH);
        let rendered = render_fail2ban_config(ctx);
        let existing = fs::read_to_string(&destination).ok();
        let legacy = module_is_legacy(ctx, ModuleId::Fail2ban) || destination.is_file();

        let desired = fail2ban_spec(Some(&rendered), "enabled", "matching");
        let actual_enabled = probe_enabled_state(ctx);
        let (observed, runtime_mismatch) =
            observe_fail2ban_with_reason(ctx, &destination, &actual_enabled);
        let details = if desired != observed {
            build_fail2ban_drift_details(
                &destination,
                Some(&rendered),
                "enabled",
                &actual_enabled,
                &desired,
                &observed,
                runtime_mismatch,
            )
        } else {
            DriftDetails::default()
        };

        let action = ctx.reconciler.decide_with_details(
            ModuleId::Fail2ban,
            FAIL2BAN_KEY,
            None,
            &desired,
            &observed,
            legacy,
            details,
        )?;
        if action == ReconcileAction::Drift {
            return Ok(ModuleOutcome::Drift);
        }
        if action == ReconcileAction::AcceptedDrift {
            ctx.inventory.fail2ban.managed = true;
            ctx.inventory.fail2ban.installed_package |= !was_installed;
            ctx.emit_log(
                Some(ModuleId::Fail2ban),
                LogLevel::Ok,
                "Accepted local fail2ban drift preserved",
            );
            return Ok(ctx.outcome_since(ModuleId::Fail2ban, note_start));
        }

        let mut changed = false;
        if action == ReconcileAction::Apply {
            ctx.reconciler.begin(FAIL2BAN_KEY, &desired, &observed)?;
            if existing.as_deref() != Some(rendered.as_str()) {
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent).map_err(|source| ModuleError::Io {
                        path: parent.to_path_buf(),
                        source,
                    })?;
                }
                if destination.is_file() {
                    let backup_dir = ctx.layout.state_dir.join("baselines");
                    fs::create_dir_all(&backup_dir).map_err(|source| ModuleError::Io {
                        path: backup_dir.clone(),
                        source,
                    })?;
                    let backup = backup_dir
                        .join(format!("fail2ban.{}.bak", ctx.reconciler.options().run_id));
                    fs::copy(&destination, &backup).map_err(|source| ModuleError::Io {
                        path: backup,
                        source,
                    })?;
                }
                write_atomic_file(&destination, rendered.as_bytes(), 0o644).map_err(|source| {
                    ModuleError::Io {
                        path: destination.clone(),
                        source,
                    }
                })?;
            }
            changed = true;
            let obs_after = observe_fail2ban(ctx, &destination, &actual_enabled);
            ctx.reconciler.checkpoint(FAIL2BAN_KEY, &obs_after)?;
        }

        if actual_enabled != "enabled" {
            if actual_enabled == "masked" {
                let unmask = ctx.runner.probe("systemctl", &["unmask", "fail2ban"])?;
                if !unmask.success() {
                    return Err(ModuleError::CommandFailed {
                        command: "systemctl unmask fail2ban".to_string(),
                        message: unmask.stderr.trim().to_string(),
                    }
                    .into());
                }
            }
            let enable = ctx.runner.probe("systemctl", &["enable", "fail2ban"])?;
            if !enable.success() {
                return Err(ModuleError::CommandFailed {
                    command: "systemctl enable fail2ban".to_string(),
                    message: enable.stderr.trim().to_string(),
                }
                .into());
            }
        }

        if changed {
            let obs_after = observe_fail2ban(ctx, &destination, "enabled");
            ctx.reconciler.checkpoint(FAIL2BAN_KEY, &obs_after)?;
            let check = ctx.runner.run_quiet("fail2ban-client", &["-t"])?;
            if !check.success() {
                return Err(ModuleError::CommandFailed {
                    command: "fail2ban-client -t".to_string(),
                    message: check.stderr.trim().to_string(),
                }
                .into());
            }
            if is_fail2ban_active(ctx) {
                let reload = ctx
                    .runner
                    .run_quiet("fail2ban-client", &["reload", "--restart"])?;
                if !reload.success() {
                    return Err(ModuleError::CommandFailed {
                        command: "fail2ban-client reload --restart".to_string(),
                        message: reload.stderr.trim().to_string(),
                    }
                    .into());
                }
            } else {
                let start = ctx.runner.run_quiet("systemctl", &["start", "fail2ban"])?;
                if !start.success() {
                    return Err(ModuleError::CommandFailed {
                        command: "systemctl start fail2ban".to_string(),
                        message: start.stderr.trim().to_string(),
                    }
                    .into());
                }
            }
        } else if !is_fail2ban_active(ctx) {
            let start = ctx.runner.run_quiet("systemctl", &["start", "fail2ban"])?;
            if !start.success() {
                return Err(ModuleError::CommandFailed {
                    command: "systemctl start fail2ban".to_string(),
                    message: start.stderr.trim().to_string(),
                }
                .into());
            }
            ctx.reconciler.report(
                ModuleId::Fail2ban,
                "fail2ban.runtime",
                None,
                ResourceState::InSync,
                "active",
                "active",
                "service started",
                true,
            );
        }

        if !verify_fail2ban(ctx)? {
            return Err(ModuleError::VerificationFailed(
                "Fail2ban effective policy differs from configuration".to_string(),
            )
            .into());
        }
        ctx.reconciler.accept(
            ModuleId::Fail2ban,
            FAIL2BAN_KEY,
            None,
            &desired,
            &desired,
            changed,
        )?;
        ctx.inventory.fail2ban.managed = true;
        ctx.inventory.fail2ban.installed_package |= !was_installed;
        Ok(ctx.outcome_since(ModuleId::Fail2ban, note_start))
    }

    fn verify(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        verify_fail2ban(ctx)
    }

    fn inspect_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        let action = inspect_fail2ban_remove(ctx)?;
        if action == ReconcileAction::Unchanged && needs_fail2ban_pkg_remove(ctx)? {
            ctx.reconciler.report(
                ModuleId::Fail2ban,
                "fail2ban.package.fail2ban",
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

    fn plan_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        if ctx.runner.is_installed("systemctl") {
            lines.push("- Disable and stop fail2ban service".to_string());
        }
        if ctx.system_path(FAIL2BAN_CONFIG_PATH).is_file() {
            lines.push(format!("- Remove {FAIL2BAN_CONFIG_PATH}"));
        }
        if ctx.inventory.fail2ban.installed_package {
            let protected = protected_apt_packages(ctx.config);
            if is_pkg_protected("fail2ban", &protected) {
                lines.push(
                    "Would keep protected package fail2ban (required by system or enabled module)"
                        .to_string(),
                );
            } else {
                let verb = if ctx.flags.purge { "Purge" } else { "Remove" };
                lines.push(format!("- {verb} package: fail2ban"));
            }
        }
        if lines.is_empty() {
            lines.push("No fail2ban resources to remove".to_string());
        }
        Ok(lines)
    }

    fn remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        let action = inspect_fail2ban_remove(ctx)?;
        if action == ReconcileAction::Drift {
            return Ok(ModuleOutcome::Drift);
        }

        if ctx.runner.is_installed("systemctl") {
            let out = ctx
                .runner
                .probe("systemctl", &["disable", "--now", "fail2ban"])?;
            if !out.success() && !is_unit_absent_or_inactive(&out.stderr) {
                return Err(ModuleError::CommandFailed {
                    command: "systemctl disable --now fail2ban".to_string(),
                    message: out.stderr.trim().to_string(),
                }
                .into());
            }
        }

        let destination = ctx.system_path(FAIL2BAN_CONFIG_PATH);
        match fs::remove_file(&destination) {
            Ok(()) => {
                ctx.record_removed(ModuleId::Fail2ban, FAIL2BAN_CONFIG_PATH, None);
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(source) => {
                return Err(ModuleError::Io {
                    path: destination,
                    source,
                }
                .into());
            }
        }

        if ctx.inventory.fail2ban.installed_package {
            let protected = protected_apt_packages(ctx.config);
            let report = apt_remove_packages(
                ctx,
                ModuleId::Fail2ban,
                &["fail2ban".to_string()],
                &protected,
            )?;
            ctx.inventory.fail2ban.installed_package =
                !report.protected_blocked.is_empty() || !report.cascade_blocked.is_empty();
        }

        ctx.reconciler.remove_baseline(FAIL2BAN_KEY)?;
        ctx.inventory.fail2ban.managed = ctx.inventory.fail2ban.installed_package;
        Ok(ctx.outcome_since(ModuleId::Fail2ban, note_start))
    }

    fn verify_absent(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        let mut ok = true;
        if ctx.system_path(FAIL2BAN_CONFIG_PATH).is_file() {
            ctx.emit_log(
                Some(ModuleId::Fail2ban),
                LogLevel::Fail,
                format!("{FAIL2BAN_CONFIG_PATH} still exists"),
            );
            ok = false;
        }
        if ctx.runner.is_installed("systemctl") {
            if is_fail2ban_active(ctx) {
                ctx.emit_log(
                    Some(ModuleId::Fail2ban),
                    LogLevel::Fail,
                    "fail2ban service is still active",
                );
                ok = false;
            }
            let enabled = probe_enabled_state(ctx);
            if matches!(enabled.as_str(), "enabled" | "enabled-runtime") {
                ctx.emit_log(
                    Some(ModuleId::Fail2ban),
                    LogLevel::Fail,
                    "fail2ban service is still enabled",
                );
                ok = false;
            }
        }
        if needs_fail2ban_pkg_remove(ctx)? {
            ctx.emit_log(
                Some(ModuleId::Fail2ban),
                LogLevel::Fail,
                "fail2ban package is still installed",
            );
            ok = false;
        }
        if ok {
            ctx.emit_log(
                Some(ModuleId::Fail2ban),
                LogLevel::Ok,
                "fail2ban service, config, and owned package absent",
            );
        }
        Ok(ok)
    }
}

/// Pure-Rust Fail2ban duration parser matching `MyTime.str2seconds`.
/// Supports signed integers (e.g. `"-1"`, `"3600"`), single terms (`"1h"`, `"10m"`),
/// and compound expressions (`"1d 2h"`, `"1h 30m"`, `"2w"`, `"1y"`).
pub fn parse_fail2ban_duration(raw: &str) -> Result<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ModuleError::VerificationFailed(
            "Fail2ban duration must not be empty".to_string(),
        )
        .into());
    }
    if let Ok(seconds) = trimmed.parse::<i64>() {
        return Ok(seconds);
    }

    let (negative, mut rest) = if let Some(after) = trimmed.strip_prefix('-') {
        (true, after.trim_start())
    } else if let Some(after) = trimmed.strip_prefix('+') {
        (false, after.trim_start())
    } else {
        (false, trimmed)
    };
    if rest.is_empty() {
        return Err(
            ModuleError::VerificationFailed(format!("Invalid fail2ban duration: '{raw}'")).into(),
        );
    }

    let mut total: i64 = 0;
    while !rest.is_empty() {
        let num_end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if num_end == 0 {
            return Err(ModuleError::VerificationFailed(format!(
                "Invalid fail2ban duration: '{raw}'"
            ))
            .into());
        }
        let amount: i64 = rest[..num_end].parse().map_err(|_| {
            ModuleError::VerificationFailed(format!("Invalid fail2ban duration number: '{raw}'"))
        })?;
        rest = rest[num_end..].trim_start();

        let unit_end = rest
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        let unit = rest[..unit_end].to_ascii_lowercase();
        let multiplier: i64 = match unit.as_str() {
            "" | "s" | "sec" | "secs" | "second" | "seconds" => 1,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
            "d" | "day" | "days" => 86_400,
            "w" | "wk" | "wks" | "week" | "weeks" => 604_800,
            "mo" | "mon" | "month" | "months" => 2_628_000,
            "y" | "yr" | "yrs" | "year" | "years" => 31_536_000,
            other => {
                return Err(ModuleError::VerificationFailed(format!(
                    "Unknown fail2ban duration unit '{other}' in '{raw}'"
                ))
                .into());
            }
        };
        let term = amount.checked_mul(multiplier).ok_or_else(|| {
            ModuleError::VerificationFailed(format!("Fail2ban duration overflow: '{raw}'"))
        })?;
        total = total.checked_add(term).ok_or_else(|| {
            ModuleError::VerificationFailed(format!("Fail2ban duration overflow: '{raw}'"))
        })?;
        rest = rest[unit_end..].trim_start();
    }

    if negative {
        total.checked_neg().ok_or_else(|| {
            ModuleError::VerificationFailed(format!("Fail2ban duration overflow: '{raw}'")).into()
        })
    } else {
        Ok(total)
    }
}

/// Canonicalize a whitespace-separated Fail2ban `ignoreip` list using `ipnet::IpNet`
/// and `std::net::IpAddr` (matching Python `ipaddress.ip_network(v, strict=False)`).
pub fn normalize_ignoreip_list(raw: &str) -> String {
    let mut values = BTreeSet::new();
    for token in raw.split_whitespace() {
        let normalized = if let Ok(net) = token.parse::<IpNet>() {
            net.trunc().to_string()
        } else if let Ok(ip) = token.parse::<IpAddr>() {
            IpNet::from(ip).to_string()
        } else {
            token.to_string()
        };
        values.insert(normalized);
    }
    values.into_iter().collect::<Vec<_>>().join("\n")
}

fn resolve_banaction(ctx: &ModuleCtx<'_>) -> String {
    let raw = ctx.config.fail2ban.banaction.as_str();
    if raw.is_empty() || raw == "auto" {
        if ctx.runner.is_installed("ufw") {
            "ufw".to_string()
        } else {
            "iptables-multiport".to_string()
        }
    } else {
        raw.to_string()
    }
}

fn render_fail2ban_config(ctx: &ModuleCtx<'_>) -> String {
    let banaction = resolve_banaction(ctx);
    let ignoreip = if ctx.config.fail2ban.ignoreip.is_empty() {
        "127.0.0.1/8 ::1".to_string()
    } else {
        ctx.config.fail2ban.ignoreip.join(" ")
    };
    let sshd_enabled = ctx
        .config
        .fail2ban
        .jails
        .get("sshd")
        .is_some_and(|j| j.enabled);

    format!(
        "# Managed by vm-init — local changes are preserved unless restoration is requested.\n\
         # Remove this file (or set fail2ban.enabled: false) to opt out.\n\
         [DEFAULT]\n\
         bantime = {}\n\
         findtime = {}\n\
         maxretry = {}\n\
         backend = {}\n\
         banaction = {banaction}\n\
         banaction_allports = {banaction}\n\
         ignoreip = {ignoreip}\n\
         \n\
         [sshd]\n\
         enabled = {sshd_enabled}\n",
        ctx.config.fail2ban.bantime,
        ctx.config.fail2ban.findtime,
        ctx.config.fail2ban.maxretry,
        ctx.config.fail2ban.backend,
    )
}

fn fail2ban_spec(content: Option<&str>, enabled: &str, runtime: &str) -> String {
    let content_hash = match content {
        None => "absent".to_string(),
        Some(text) => {
            let mut filtered = String::new();
            for line in text.lines() {
                if line.starts_with('#') || line.starts_with(';') || line.trim().is_empty() {
                    continue;
                }
                filtered.push_str(line);
                filtered.push('\n');
            }
            sha256_hex(filtered.as_bytes())
        }
    };
    let mut map = Map::new();
    map.insert("content".to_string(), Value::String(content_hash));
    map.insert("enabled".to_string(), Value::String(enabled.to_string()));
    map.insert("runtime".to_string(), Value::String(runtime.to_string()));
    Value::Object(map).to_string()
}

fn observe_fail2ban(ctx: &ModuleCtx<'_>, destination: &Path, enabled: &str) -> String {
    observe_fail2ban_with_reason(ctx, destination, enabled).0
}

fn observe_fail2ban_with_reason(
    ctx: &ModuleCtx<'_>,
    destination: &Path,
    enabled: &str,
) -> (String, Option<String>) {
    let existing = fs::read_to_string(destination).ok();
    let runtime_mismatch = if is_fail2ban_active(ctx) {
        match existing.as_deref() {
            Some(text) => fail2ban_policy_mismatch(ctx, text),
            None => Some("fail2ban is active without vm-init.local".to_string()),
        }
    } else {
        None
    };
    let runtime = if runtime_mismatch.is_some() {
        "different"
    } else {
        "matching"
    };
    (
        fail2ban_spec(existing.as_deref(), enabled, runtime),
        runtime_mismatch,
    )
}

fn spec_field(spec_json: &str, key: &str) -> Option<String> {
    serde_json::from_str::<Value>(spec_json)
        .ok()
        .and_then(|v| v.get(key).and_then(Value::as_str).map(ToOwned::to_owned))
}

fn build_fail2ban_drift_details(
    destination: &Path,
    expected_content: Option<&str>,
    expected_enabled: &str,
    observed_enabled: &str,
    desired_spec: &str,
    observed_spec: &str,
    runtime_mismatch: Option<String>,
) -> DriftDetails {
    let mut details = DriftDetails::default();
    if spec_field(desired_spec, "content") != spec_field(observed_spec, "content") {
        details.files.push(diff_file_content(
            FAIL2BAN_CONFIG_PATH,
            expected_content.map(str::as_bytes),
            observe_path_for_diff(destination),
        ));
    }
    if expected_enabled != observed_enabled {
        details.fields.push(DriftField {
            name: "service_enabled".to_string(),
            expected: expected_enabled.to_string(),
            observed: observed_enabled.to_string(),
        });
    }
    let desired_runtime =
        spec_field(desired_spec, "runtime").unwrap_or_else(|| "matching".to_string());
    let observed_runtime =
        spec_field(observed_spec, "runtime").unwrap_or_else(|| "matching".to_string());
    if desired_runtime != observed_runtime {
        details.fields.push(DriftField {
            name: "runtime_policy".to_string(),
            expected: desired_runtime,
            observed: observed_runtime,
        });
        if let Some(reason) = runtime_mismatch {
            details.notes.push(reason);
        }
    }
    details
}

fn inspect_fail2ban(ctx: &mut ModuleCtx<'_>) -> Result<ReconcileAction> {
    let destination = ctx.system_path(FAIL2BAN_CONFIG_PATH);
    let rendered = render_fail2ban_config(ctx);
    let enabled = probe_enabled_state(ctx);
    let desired = fail2ban_spec(Some(&rendered), "enabled", "matching");
    let (observed, runtime_mismatch) = observe_fail2ban_with_reason(ctx, &destination, &enabled);
    let legacy = module_is_legacy(ctx, ModuleId::Fail2ban) || destination.is_file();
    let details = if desired != observed {
        build_fail2ban_drift_details(
            &destination,
            Some(&rendered),
            "enabled",
            &enabled,
            &desired,
            &observed,
            runtime_mismatch,
        )
    } else {
        DriftDetails::default()
    };
    let action = ctx.reconciler.decide_with_details(
        ModuleId::Fail2ban,
        FAIL2BAN_KEY,
        None,
        &desired,
        &observed,
        legacy,
        details,
    )?;
    Ok(action)
}

fn module_is_legacy(ctx: &ModuleCtx<'_>, id: ModuleId) -> bool {
    ctx.state
        .get(&format!("module.{}.status", id.as_str()))
        .is_some_and(|status| status != "skipped" && status != "removed")
}

fn inspect_fail2ban_remove(ctx: &mut ModuleCtx<'_>) -> Result<ReconcileAction> {
    let destination = ctx.system_path(FAIL2BAN_CONFIG_PATH);
    let desired = fail2ban_spec(None, "absent", "matching");
    let enabled = probe_enabled_state(ctx);
    let (observed, runtime_mismatch) = if !destination.is_file()
        && !is_fail2ban_active(ctx)
        && matches!(enabled.as_str(), "absent" | "disabled" | "not-found")
    {
        (desired.clone(), None)
    } else {
        observe_fail2ban_with_reason(ctx, &destination, &enabled)
    };
    let saved_missing = ctx.reconciler.load_baseline(FAIL2BAN_KEY)?.is_none();
    let details = if desired != observed {
        build_fail2ban_drift_details(
            &destination,
            None,
            "absent",
            &enabled,
            &desired,
            &observed,
            runtime_mismatch,
        )
    } else {
        DriftDetails::default()
    };
    let action = ctx.reconciler.decide_removal_with_details(
        ModuleId::Fail2ban,
        FAIL2BAN_KEY,
        None,
        &desired,
        &observed,
        saved_missing,
        details,
    )?;
    Ok(action)
}

fn needs_fail2ban_pkg_remove(ctx: &ModuleCtx<'_>) -> Result<bool> {
    if !ctx.inventory.fail2ban.installed_package || !ctx.runner.is_installed("dpkg-query") {
        return Ok(false);
    }
    let protected = protected_apt_packages(ctx.config);
    if is_pkg_protected("fail2ban", &protected) {
        return Ok(false);
    }
    apt_is_installed(ctx.runner, "fail2ban")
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

fn probe_enabled_state(ctx: &ModuleCtx<'_>) -> String {
    match ctx.runner.probe("systemctl", &["is-enabled", "fail2ban"]) {
        Ok(out) => {
            let val = out.stdout.trim();
            if val.is_empty() {
                "absent".to_string()
            } else {
                val.to_string()
            }
        }
        Err(_) => "absent".to_string(),
    }
}

fn is_fail2ban_active(ctx: &ModuleCtx<'_>) -> bool {
    ctx.runner
        .as_cmd_exec()
        .run_status("systemctl", &["is-active", "--quiet", "fail2ban"])
        .map(|rc| rc == 0)
        .unwrap_or(false)
}

fn ini_value(content: &str, key: &str) -> Option<String> {
    let prefix = format!("{key} = ");
    content
        .lines()
        .find_map(|line| line.strip_prefix(&prefix).map(|v| v.trim().to_string()))
}

fn fail2ban_policy_mismatch(ctx: &ModuleCtx<'_>, content: &str) -> Option<String> {
    let enabled = ini_value(content, "enabled").unwrap_or_default();
    if enabled != "true" {
        return ctx
            .runner
            .probe("fail2ban-client", &["status", "sshd"])
            .is_ok_and(|o| o.success())
            .then(|| "jail sshd is active in runtime but disabled in file".to_string());
    }
    if !ctx
        .runner
        .probe("fail2ban-client", &["status", "sshd"])
        .is_ok_and(|o| o.success())
    {
        return Some("jail sshd is not active in fail2ban runtime".to_string());
    }

    for option in ["bantime", "findtime", "maxretry"] {
        let Some(raw_expected) = ini_value(content, option) else {
            return Some(format!("missing {option} in file"));
        };
        let expected = if option != "maxretry" {
            match parse_fail2ban_duration(&raw_expected) {
                Ok(secs) => secs.to_string(),
                Err(_) => return Some(format!("invalid {option} duration '{raw_expected}'")),
            }
        } else {
            raw_expected
        };
        let Ok(actual_out) = ctx
            .runner
            .probe("fail2ban-client", &["get", "sshd", option])
        else {
            return Some(format!("failed to query runtime {option} for sshd"));
        };
        let actual = actual_out.stdout.trim();
        if !actual_out.success() || actual != expected {
            return Some(format!(
                "runtime {option}: expected {expected}, observed {actual}"
            ));
        }
    }

    let Some(action) = ini_value(content, "banaction") else {
        return Some("missing banaction in file".to_string());
    };
    let Ok(actions_out) = ctx
        .runner
        .probe("fail2ban-client", &["get", "sshd", "actions"])
    else {
        return Some("failed to query runtime actions for sshd".to_string());
    };
    if !actions_out.success() || !actions_out.stdout.lines().any(|l| l.trim() == action) {
        let observed_actions: Vec<&str> = actions_out
            .stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        return Some(format!(
            "runtime banaction: expected {action}, observed [{}]",
            observed_actions.join(", ")
        ));
    }

    let expected_ips = normalize_ignoreip_list(&ini_value(content, "ignoreip").unwrap_or_default());
    let Ok(actual_ips_out) = ctx
        .runner
        .probe("fail2ban-client", &["get", "sshd", "ignoreip"])
    else {
        return Some("failed to query runtime ignoreip for sshd".to_string());
    };
    if !actual_ips_out.success() {
        return Some("failed to query runtime ignoreip for sshd".to_string());
    }
    let cleaned_ips: Vec<&str> = actual_ips_out
        .stdout
        .lines()
        .map(|l| l.trim_start_matches(['|', '`', ' ', '\t', '-']))
        .filter(|l| {
            !l.is_empty() && !l.starts_with("These IP addresses") && !l.starts_with("No IP address")
        })
        .collect();
    let observed_ips = normalize_ignoreip_list(&cleaned_ips.join(" "));
    if observed_ips != expected_ips {
        return Some(format!(
            "runtime ignoreip: expected {}, observed {}",
            expected_ips.replace('\n', " "),
            observed_ips.replace('\n', " ")
        ));
    }

    let Some(expected_backend) = ini_value(content, "backend") else {
        return Some("missing backend in file".to_string());
    };
    let Ok(dump_out) = ctx.runner.probe("fail2ban-client", &["-d"]) else {
        return Some("failed to inspect runtime backend via fail2ban-client -d".to_string());
    };
    if !dump_out.success() {
        return Some("failed to inspect runtime backend via fail2ban-client -d".to_string());
    }
    let observed_backend = parse_fail2ban_dump_sshd_backend(&dump_out.stdout);
    if observed_backend.as_deref() != Some(expected_backend.as_str()) {
        return Some(format!(
            "runtime backend: expected {expected_backend}, observed {}",
            observed_backend.as_deref().unwrap_or("unknown")
        ));
    }

    if expected_backend == "systemd"
        && !ctx
            .runner
            .probe("fail2ban-client", &["get", "sshd", "journalmatch"])
            .is_ok_and(|o| o.success())
    {
        return Some("runtime journalmatch unavailable for systemd backend".to_string());
    }
    None
}

/// Pure-Rust parser for `fail2ban-client -d` lines like `['add', 'sshd', 'systemd']`.
fn parse_fail2ban_dump_sshd_backend(output: &str) -> Option<String> {
    for line in output.lines() {
        let trimmed = line.trim();
        let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
            continue;
        };
        let items = parse_quoted_list_items(inner);
        if items.len() >= 3 && items[0] == "add" && items[1] == "sshd" {
            return Some(items[2].clone());
        }
    }
    None
}

fn parse_quoted_list_items(inner: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' | '"' => {
                let quote = ch;
                let mut val = String::new();
                while let Some(c) = chars.next() {
                    if c == '\\' {
                        if let Some(escaped) = chars.next() {
                            val.push(escaped);
                        }
                    } else if c == quote {
                        break;
                    } else {
                        val.push(c);
                    }
                }
                items.push(val);
            }
            _ => {}
        }
    }
    items
}

fn verify_fail2ban(ctx: &mut ModuleCtx<'_>) -> Result<bool> {
    if ctx.reconciler.is_accepted_drift(FAIL2BAN_KEY) {
        ctx.emit_log(
            Some(ModuleId::Fail2ban),
            LogLevel::Ok,
            "fail2ban configuration matches accepted local drift",
        );
        return Ok(true);
    }
    require_commands(ctx, ModuleId::Fail2ban, &["systemctl"])?;
    let expected = render_fail2ban_config(ctx);
    if fail2ban_policy_mismatch(ctx, &expected).is_some() {
        ctx.emit_log(
            Some(ModuleId::Fail2ban),
            LogLevel::Fail,
            "Fail2ban effective policy differs from configuration",
        );
        return Ok(false);
    }

    if !is_fail2ban_active(ctx) {
        ctx.emit_log(
            Some(ModuleId::Fail2ban),
            LogLevel::Fail,
            "fail2ban is not active",
        );
        ctx.emit_log(
            Some(ModuleId::Fail2ban),
            LogLevel::Info,
            "Debug: systemctl status fail2ban --no-pager",
        );
        return Ok(false);
    }
    ctx.emit_log(Some(ModuleId::Fail2ban), LogLevel::Ok, "fail2ban active");

    if !ctx.runner.is_installed("fail2ban-client") {
        ctx.emit_warn(
            ModuleId::Fail2ban,
            "fail2ban-client not on PATH — jail status not checked",
        );
        return Ok(true);
    }

    let enabled_jails: Vec<String> = ctx
        .config
        .fail2ban
        .jails
        .iter()
        .filter(|(_, cfg)| cfg.enabled)
        .map(|(name, _)| name.clone())
        .collect();
    if enabled_jails.is_empty() {
        ctx.emit_log(
            Some(ModuleId::Fail2ban),
            LogLevel::Skip,
            "No jails enabled in config",
        );
        return Ok(true);
    }

    let mut ok = true;
    for jail in enabled_jails {
        if ctx
            .runner
            .probe("fail2ban-client", &["status", &jail])
            .is_ok_and(|o| o.success())
        {
            ctx.emit_log(
                Some(ModuleId::Fail2ban),
                LogLevel::Ok,
                format!("jail {jail} loaded"),
            );
        } else {
            ctx.emit_log(
                Some(ModuleId::Fail2ban),
                LogLevel::Fail,
                format!("jail {jail} is enabled in config but not loaded"),
            );
            ok = false;
        }
    }
    Ok(ok)
}
