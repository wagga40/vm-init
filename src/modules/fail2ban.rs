use std::collections::BTreeSet;
use std::fs;
use std::net::IpAddr;
use std::path::Path;

use anyhow::Result;
use ipnet::IpNet;
use serde_json::{Map, Value};

use crate::config::ModuleId;
use crate::events::LogLevel;
use crate::layout::write_atomic_file;
use crate::modules::{require_commands, sha256_hex, Module, ModuleCtx, ModuleError, ModuleOutcome};
use crate::reconcile::{ReconcileAction, ResourceState};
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
        if !ctx.runner.is_installed("fail2ban-client") {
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
        let legacy = ctx.is_legacy(ModuleId::Fail2ban) || destination.is_file();

        let desired = fail2ban_spec(Some(&rendered), "enabled", "matching");
        let actual_enabled = probe_enabled_state(ctx);
        let mut observed = fail2ban_spec(existing.as_deref(), &actual_enabled, "matching");

        let saved = ctx.reconciler.load_baseline(FAIL2BAN_KEY)?;
        if is_fail2ban_active(ctx) && !fail2ban_policy_matches(ctx, &rendered) {
            // A YAML change is safe when the running policy still matches the previous
            // generated file; runtime-only changes otherwise remain protected as drift.
            let matches_existing = existing
                .as_deref()
                .is_some_and(|text| fail2ban_policy_matches(ctx, text));
            if saved.is_none() || !matches_existing {
                observed = fail2ban_spec(existing.as_deref(), &actual_enabled, "different");
            }
        }

        let action = ctx.reconciler.decide(
            ModuleId::Fail2ban,
            FAIL2BAN_KEY,
            None,
            &desired,
            &observed,
            legacy,
        )?;
        if action == ReconcileAction::Drift {
            return Ok(ModuleOutcome::Drift);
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
        Ok(ctx.outcome_since(ModuleId::Fail2ban, note_start))
    }

    fn verify(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        verify_fail2ban(ctx)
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
    let existing = fs::read_to_string(destination).ok();
    let runtime = if is_fail2ban_active(ctx)
        && !existing
            .as_deref()
            .is_some_and(|text| fail2ban_policy_matches(ctx, text))
    {
        "different"
    } else {
        "matching"
    };
    fail2ban_spec(existing.as_deref(), enabled, runtime)
}

fn inspect_fail2ban(ctx: &mut ModuleCtx<'_>) -> Result<ReconcileAction> {
    let destination = ctx.system_path(FAIL2BAN_CONFIG_PATH);
    let rendered = render_fail2ban_config(ctx);
    let enabled = probe_enabled_state(ctx);
    let desired = fail2ban_spec(Some(&rendered), "enabled", "matching");
    let observed = observe_fail2ban(ctx, &destination, &enabled);
    let legacy = ctx.is_legacy(ModuleId::Fail2ban) || destination.is_file();
    let action = ctx.reconciler.decide(
        ModuleId::Fail2ban,
        FAIL2BAN_KEY,
        None,
        &desired,
        &observed,
        legacy,
    )?;
    Ok(action)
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

fn fail2ban_policy_matches(ctx: &ModuleCtx<'_>, content: &str) -> bool {
    let enabled = ini_value(content, "enabled").unwrap_or_default();
    if enabled != "true" {
        return !ctx
            .runner
            .probe("fail2ban-client", &["status", "sshd"])
            .is_ok_and(|o| o.success());
    }
    if !ctx
        .runner
        .probe("fail2ban-client", &["status", "sshd"])
        .is_ok_and(|o| o.success())
    {
        return false;
    }

    for option in ["bantime", "findtime", "maxretry"] {
        let Some(raw_expected) = ini_value(content, option) else {
            return false;
        };
        let expected = if option != "maxretry" {
            match parse_fail2ban_duration(&raw_expected) {
                Ok(secs) => secs.to_string(),
                Err(_) => return false,
            }
        } else {
            raw_expected
        };
        let Ok(actual_out) = ctx
            .runner
            .probe("fail2ban-client", &["get", "sshd", option])
        else {
            return false;
        };
        if !actual_out.success() || actual_out.stdout.trim() != expected {
            return false;
        }
    }

    let Some(action) = ini_value(content, "banaction") else {
        return false;
    };
    let Ok(actions_out) = ctx
        .runner
        .probe("fail2ban-client", &["get", "sshd", "actions"])
    else {
        return false;
    };
    if !actions_out.success() || !actions_out.stdout.lines().any(|l| l.trim() == action) {
        return false;
    }

    let expected_ips = normalize_ignoreip_list(&ini_value(content, "ignoreip").unwrap_or_default());
    let Ok(actual_ips_out) = ctx
        .runner
        .probe("fail2ban-client", &["get", "sshd", "ignoreip"])
    else {
        return false;
    };
    if !actual_ips_out.success() {
        return false;
    }
    let cleaned_ips: Vec<&str> = actual_ips_out
        .stdout
        .lines()
        .map(|l| l.trim_start_matches(['|', '`', ' ', '\t', '-']))
        .filter(|l| {
            !l.is_empty() && !l.starts_with("These IP addresses") && !l.starts_with("No IP address")
        })
        .collect();
    if normalize_ignoreip_list(&cleaned_ips.join(" ")) != expected_ips {
        return false;
    }

    let Some(expected_backend) = ini_value(content, "backend") else {
        return false;
    };
    let Ok(dump_out) = ctx.runner.probe("fail2ban-client", &["-d"]) else {
        return false;
    };
    if !dump_out.success() {
        return false;
    }
    if parse_fail2ban_dump_sshd_backend(&dump_out.stdout).as_deref()
        != Some(expected_backend.as_str())
    {
        return false;
    }

    if expected_backend == "systemd"
        && !ctx
            .runner
            .probe("fail2ban-client", &["get", "sshd", "journalmatch"])
            .is_ok_and(|o| o.success())
    {
        return false;
    }
    true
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
    require_commands(ctx, ModuleId::Fail2ban, &["systemctl"])?;
    let expected = render_fail2ban_config(ctx);
    if !fail2ban_policy_matches(ctx, &expected) {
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
