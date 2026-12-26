use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use crossbeam_channel::Sender;
use regex::Regex;
use serde_json::{Map, Value};
use tempfile::Builder;

use crate::config::ModuleId;
use crate::events::{AppEvent, LogLevel, NoteKind};
use crate::layout::write_atomic_file;
use crate::modules::{
    apt_is_installed, apt_remove_packages, is_pkg_protected, protected_apt_packages,
    require_commands, restore_paths, snapshot_paths, Module, ModuleCtx, ModuleError, ModuleOutcome,
};
use crate::reconcile::{DriftDetails, DriftField, ReconcileAction, ResourceState};
use crate::runtime::{CommandRunner, FileLock, RuntimeError};

const UFW_KEY: &str = "ufw.configuration";
const ROLLBACK_UNIT: &str = "vm-init-firewall-rollback";
const ROLLBACK_TIMER: &str = "vm-init-firewall-rollback.timer";
const DEFAULT_CONFIRM_SECONDS: u64 = 120;
const MAX_PROC_DEPTH: usize = 6;
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(25);

pub struct UfwModule;

#[derive(Debug, Clone)]
pub struct UfwApplyOptions<'a> {
    pub ssh_connection: Option<&'a str>,
    pub confirm_seconds: u64,
    pub schedule_timer: bool,
    pub rollback_exe: Option<PathBuf>,
}

impl Module for UfwModule {
    fn id(&self) -> ModuleId {
        ModuleId::Ufw
    }

    fn description(&self) -> &'static str {
        "Configure UFW firewall with SSH lockout protection"
    }

    fn inspect(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        let ssh_conn = detect_ssh_connection();
        let _ = inspect_ufw(ctx, ssh_conn.as_deref())?;
        Ok(())
    }

    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let rules = if ctx.config.ufw.allow.is_empty() {
            "(none)".to_string()
        } else {
            ctx.config.ufw.allow.join(", ")
        };
        Ok(vec![
            format!(
                "Defaults: incoming={}, outgoing={}, ipv6={}",
                ctx.config.ufw.defaults.incoming,
                ctx.config.ufw.defaults.outgoing,
                ctx.config.ufw.ipv6
            ),
            format!("Allowed rules: {rules}"),
        ])
    }

    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let ssh_conn = detect_ssh_connection();
        let confirm_seconds = std::env::var("VM_INIT_FIREWALL_CONFIRM_SECONDS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_CONFIRM_SECONDS);
        let opts = UfwApplyOptions {
            ssh_connection: ssh_conn.as_deref(),
            confirm_seconds,
            schedule_timer: ctx.system_root.is_none(),
            rollback_exe: None,
        };
        apply_ufw_with_options(ctx, &opts)
    }

    fn verify(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        let ssh_conn = detect_ssh_connection();
        let rules = ufw_effective_rules(&ctx.config.ufw.allow, ssh_conn.as_deref(), false);
        verify_ufw_internal(ctx, &rules, false)
    }

    fn inspect_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        let _ = inspect_ufw_remove(ctx)?;
        Ok(())
    }

    fn plan_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        if ctx.runner.is_installed("ufw") {
            if ctx.flags.purge {
                lines.push("- Purge UFW firewall (reset rules and disable)".to_string());
            } else {
                lines.push("- Remove # vm-init UFW rules and disable firewall".to_string());
            }
        }
        if ctx.inventory.ufw.installed_package {
            let protected = protected_apt_packages(ctx.config);
            if is_pkg_protected("ufw", &protected) {
                lines.push(
                    "Would keep protected package ufw (required by system or enabled module)"
                        .to_string(),
                );
            } else {
                let verb = if ctx.flags.purge { "Purge" } else { "Remove" };
                lines.push(format!("- {verb} package: ufw"));
            }
        }
        lines.push(
            "Warning: disabling UFW removes firewall filtering for incoming connections"
                .to_string(),
        );
        Ok(lines)
    }

    fn remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        let state_dir = ctx.layout.state_dir.clone();
        ensure_state_dir(&state_dir)?;
        let _fw_lock = acquire_firewall_lock(&state_dir)?;

        let pending_path = state_dir.join("firewall-pending");
        if pending_path.is_file() {
            ctx.emit_log(
                Some(ModuleId::Ufw),
                LogLevel::Fail,
                "A firewall change is waiting for confirmation. Use a new SSH session to confirm it, or wait for rollback.",
            );
            return Err(ModuleError::VerificationFailed(
                "A firewall change is waiting for confirmation.".to_string(),
            )
            .into());
        }

        let (action, _desired, _observed) = inspect_ufw_remove(ctx)?;
        if action == ReconcileAction::Drift {
            return Ok(ModuleOutcome::Drift);
        }

        let mut disabled_firewall = false;
        if ctx.runner.is_installed("ufw") && (action == ReconcileAction::Apply || ctx.flags.purge) {
            if ctx.flags.purge {
                run_ufw_quiet(ctx.runner, &["--force", "reset"])?;
            } else {
                let numbered = ctx.runner.probe("ufw", &["status", "numbered"])?;
                if !numbered.success() {
                    return Err(ModuleError::CommandFailed {
                        command: "ufw status numbered".to_string(),
                        message: numbered.stderr.trim().to_string(),
                    }
                    .into());
                }
                for number in ufw_stale_rule_numbers(&[], &numbered.stdout, ctx.runner) {
                    let num_str = number.to_string();
                    run_ufw_quiet(ctx.runner, &["--force", "delete", &num_str])?;
                }
            }
            run_ufw_quiet(ctx.runner, &["--force", "disable"])?;
            disabled_firewall = true;
        }

        let mut removed_pkg = false;
        if ctx.inventory.ufw.installed_package {
            let protected = protected_apt_packages(ctx.config);
            let report = apt_remove_packages(ctx, ModuleId::Ufw, &["ufw".to_string()], &protected)?;
            removed_pkg = !report.removed.is_empty();
            ctx.inventory.ufw.installed_package =
                !report.protected_blocked.is_empty() || !report.cascade_blocked.is_empty();
        }

        ctx.reconciler.remove_baseline(UFW_KEY)?;
        remove_if_exists(&state_dir.join("firewall-result"))?;
        ctx.inventory.ufw.managed = ctx.inventory.ufw.installed_package;

        if disabled_firewall {
            ctx.add_note(
                NoteKind::Warning,
                ModuleId::Ufw,
                "firewall disabled",
                "UFW firewall has been disabled; incoming connections are no longer filtered by UFW.",
            );
            if !removed_pkg {
                ctx.record_removed(ModuleId::Ufw, "ufw", Some("disabled"));
            }
        }

        Ok(ctx.outcome_since(ModuleId::Ufw, note_start))
    }

    fn verify_absent(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        let mut ok = true;
        if ctx.runner.is_installed("ufw") {
            let status = ctx.runner.probe("ufw", &["status", "verbose"])?;
            if !status.success() {
                return Err(ModuleError::CommandFailed {
                    command: "ufw status verbose".to_string(),
                    message: status.stderr.trim().to_string(),
                }
                .into());
            }
            if is_ufw_active_text(&status.stdout) {
                ctx.emit_log(
                    Some(ModuleId::Ufw),
                    LogLevel::Fail,
                    "UFW firewall is still active",
                );
                ok = false;
            }
            let numbered = ctx.runner.probe("ufw", &["status", "numbered"])?;
            if !numbered.success() {
                return Err(ModuleError::CommandFailed {
                    command: "ufw status numbered".to_string(),
                    message: numbered.stderr.trim().to_string(),
                }
                .into());
            }
            if !ufw_stale_rule_numbers(&[], &numbered.stdout, ctx.runner).is_empty() {
                ctx.emit_log(
                    Some(ModuleId::Ufw),
                    LogLevel::Fail,
                    "vm-init firewall rules still remain",
                );
                ok = false;
            }
        }
        if ctx.inventory.ufw.installed_package {
            let protected = protected_apt_packages(ctx.config);
            if !is_pkg_protected("ufw", &protected)
                && ctx.runner.is_installed("dpkg-query")
                && apt_is_installed(ctx.runner, "ufw")?
            {
                ctx.emit_log(
                    Some(ModuleId::Ufw),
                    LogLevel::Fail,
                    "ufw package is still installed",
                );
                ok = false;
            }
        }
        if ok {
            ctx.emit_log(
                Some(ModuleId::Ufw),
                LogLevel::Ok,
                "UFW firewall disabled and vm-init rules absent",
            );
        }
        Ok(ok)
    }
}

/// Recover `SSH_CONNECTION` from the environment or by walking up to 6 parent PIDs
/// via `<proc_root>/<pid>/environ` without logging any environment contents.
pub fn detect_ssh_connection_from_proc(
    env_value: Option<&str>,
    start_pid: u32,
    proc_root: &Path,
) -> Option<String> {
    if let Some(val) = env_value.filter(|s| !s.is_empty()) {
        return Some(val.to_string());
    }
    let mut pid = start_pid;
    for _ in 0..MAX_PROC_DEPTH {
        if pid <= 1 {
            break;
        }
        let pid_dir = proc_root.join(pid.to_string());
        if let Ok(raw) = fs::read(pid_dir.join("environ")) {
            for entry in raw.split(|&b| b == 0) {
                if let Some(value) = entry.strip_prefix(b"SSH_CONNECTION=") {
                    if let Ok(text) = std::str::from_utf8(value) {
                        if !text.is_empty() {
                            return Some(text.to_string());
                        }
                    }
                }
            }
        }
        match read_parent_pid(&pid_dir) {
            Some(ppid) => pid = ppid,
            None => break,
        }
    }
    None
}

pub fn detect_ssh_connection() -> Option<String> {
    let env_val = std::env::var("SSH_CONNECTION").ok();
    // SAFETY: `getppid(2)` has no preconditions and cannot fail.
    let ppid = unsafe { libc::getppid() } as u32;
    detect_ssh_connection_from_proc(env_val.as_deref(), ppid, Path::new("/proc"))
}

fn read_parent_pid(pid_dir: &Path) -> Option<u32> {
    if let Ok(stat) = fs::read_to_string(pid_dir.join("stat")) {
        if let Some((_, tail)) = stat.rsplit_once(')') {
            if let Some(ppid_str) = tail.split_whitespace().nth(1) {
                if let Ok(ppid) = ppid_str.parse::<u32>() {
                    return Some(ppid);
                }
            }
        }
    }
    if let Ok(status) = fs::read_to_string(pid_dir.join("status")) {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("PPid:") {
                if let Ok(ppid) = rest.trim().parse::<u32>() {
                    return Some(ppid);
                }
            }
        }
    }
    None
}

fn ufw_effective_rules(
    allow: &[String],
    ssh_connection: Option<&str>,
    baseline_only: bool,
) -> Vec<String> {
    let mut set = BTreeSet::new();
    for rule in allow {
        if !rule.is_empty() {
            set.insert(rule.clone());
        }
    }
    if !baseline_only {
        if let Some(conn) = ssh_connection.filter(|s| !s.is_empty()) {
            if let Some(port) = conn.split_whitespace().last() {
                if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
                    set.insert(format!("{port}/tcp"));
                }
            }
        }
    }
    set.into_iter().collect()
}

fn ufw_desired_json(incoming: &str, outgoing: &str, ipv6: bool, rules: &[String]) -> String {
    let mut defaults = Map::new();
    defaults.insert("incoming".to_string(), Value::String(incoming.to_string()));
    defaults.insert("outgoing".to_string(), Value::String(outgoing.to_string()));

    let mut ufw = Map::new();
    ufw.insert(
        "allow".to_string(),
        Value::Array(rules.iter().cloned().map(Value::String).collect()),
    );
    ufw.insert("defaults".to_string(), Value::Object(defaults));
    ufw.insert("enabled".to_string(), Value::Bool(true));
    ufw.insert("ipv6".to_string(), Value::Bool(ipv6));

    let mut root = Map::new();
    root.insert("ufw".to_string(), Value::Object(ufw));
    Value::Object(root).to_string()
}

fn parse_ufw_canonical_rule(rule: &str, runner: &dyn CommandRunner) -> Vec<String> {
    let base = rule.split_once(" (").map_or(rule, |(prefix, _)| prefix);
    if port_rule_re().is_match(base) {
        return vec![base.to_string()];
    }
    let Ok(out) = runner.probe("ufw", &["app", "info", base]) else {
        return vec![base.to_string()];
    };
    if !out.success() {
        return vec![base.to_string()];
    }
    let mut ports = Vec::new();
    let mut collecting = false;
    for line in out.stdout.lines() {
        if let Some(rest) = line
            .strip_prefix("Port:")
            .or_else(|| line.strip_prefix("Ports:"))
        {
            collecting = true;
            let inline = rest.trim();
            if !inline.is_empty() {
                for part in inline.split('|') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        ports.push(trimmed.to_string());
                    }
                }
            }
            continue;
        }
        if collecting {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            for part in trimmed.split('|') {
                let item = part.trim();
                if !item.is_empty() {
                    ports.push(item.to_string());
                }
            }
        }
    }
    if ports.is_empty() {
        vec![base.to_string()]
    } else {
        ports
    }
}

pub fn ufw_rule_present(rule: &str, status: &str, family: u8, runner: &dyn CommandRunner) -> bool {
    let canonical = parse_ufw_canonical_rule(rule, runner);
    canonical
        .iter()
        .filter(|entry| !entry.is_empty())
        .all(|entry| ufw_rule_present_literal(entry, status, family))
}

fn ufw_rule_present_literal(wanted: &str, status: &str, family: u8) -> bool {
    let want_v6 = family == 6;
    let mut found = false;
    let mut blocked = false;
    for raw in status.lines() {
        let trimmed = raw.trim();
        let cols: Vec<&str> = multi_space_re().split(trimmed).collect();
        if cols.len() < 3 {
            continue;
        }
        let col0 = cols[0];
        let v6 = col0.contains(" (v6)");
        let col0_no_v6 = col0.replace(" (v6)", "");
        let (target, profile) = match col0_no_v6.split_once(" (") {
            Some((base, rest)) => (base, rest.strip_suffix(')').unwrap_or("")),
            None => (col0_no_v6.as_str(), ""),
        };
        let action = cols[1];
        let from_no_comment = comment_tail_re().replace(cols[2], "");
        let from = from_no_comment
            .strip_suffix(" (v6)")
            .unwrap_or(&from_no_comment);

        let matches = target == wanted || (!profile.is_empty() && profile == wanted);
        if matches && from == "Anywhere" && v6 == want_v6 {
            if (action.starts_with("DENY") || action.starts_with("REJECT"))
                && !action.contains("OUT")
            {
                blocked = true;
            }
            if action == "ALLOW" || action == "ALLOW IN" {
                found = true;
            }
        }
    }
    found && !blocked
}

/// Checks whether `ufw show added` already lists an allow rule for `rule`
/// using POSIX shell tokenization (no Python).
pub fn ufw_rule_exists(rule: &str, added: &str) -> bool {
    for line in added.lines() {
        let Ok(tokens) = posix_split(line) else {
            continue;
        };
        if tokens.len() < 3 || tokens[0] != "ufw" || tokens[1] != "allow" {
            continue;
        }
        let idx = if tokens[2] == "in" { 3 } else { 2 };
        if tokens.get(idx).map(String::as_str) == Some(rule) {
            return true;
        }
    }
    false
}

/// Returns rule numbers tagged `# vm-init` that are no longer in `desired`,
/// sorted in descending order so deletions never shift remaining rule numbers.
pub fn ufw_stale_rule_numbers(
    desired: &[String],
    numbered: &str,
    runner: &dyn CommandRunner,
) -> Vec<u32> {
    let mut canonical_desired = BTreeSet::new();
    for rule in desired {
        if rule.is_empty() {
            continue;
        }
        for entry in parse_ufw_canonical_rule(rule, runner) {
            if !entry.is_empty() {
                canonical_desired.insert(entry);
            }
        }
    }

    let mut stale = Vec::new();
    for line in numbered.lines() {
        let trimmed = line.trim_end();
        if !trimmed.ends_with("# vm-init") {
            continue;
        }
        let Some(caps) = numbered_rule_re().captures(trimmed) else {
            continue;
        };
        let Ok(num) = caps[1].parse::<u32>() else {
            continue;
        };
        let row = &caps[2];
        let first_col = multi_space_re().split(row).next().unwrap_or("");
        let rule_name = first_col.strip_suffix(" (v6)").unwrap_or(first_col);
        let canonical = parse_ufw_canonical_rule(rule_name, runner);
        if canonical
            .iter()
            .any(|entry| !canonical_desired.contains(entry))
        {
            stale.push(num);
        }
    }

    stale.sort_by(|a, b| b.cmp(a));
    stale.dedup();
    stale
}

fn ufw_config_matches_json(ctx: &ModuleCtx<'_>, candidate_json: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(candidate_json) else {
        return false;
    };
    let Some(ufw) = value.get("ufw") else {
        return false;
    };
    let incoming = ufw
        .get("defaults")
        .and_then(|d| d.get("incoming"))
        .and_then(Value::as_str)
        .unwrap_or("deny");
    let outgoing = ufw
        .get("defaults")
        .and_then(|d| d.get("outgoing"))
        .and_then(Value::as_str)
        .unwrap_or("allow");
    let ipv6 = ufw.get("ipv6").and_then(Value::as_bool).unwrap_or(true);
    let rules: Vec<String> = ufw
        .get("allow")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let Ok(status_out) = ctx.runner.probe("ufw", &["status", "verbose"]) else {
        return false;
    };
    if !status_out.success() || !is_ufw_active_text(&status_out.stdout) {
        return false;
    }
    let expected_default = format!("Default: {incoming} (incoming), {outgoing} (outgoing)");
    if !status_out.stdout.contains(&expected_default) {
        return false;
    }
    let actual_ipv6 =
        read_ufw_ipv6_setting(&ctx.system_path("/etc/default/ufw")).unwrap_or_default();
    if (ipv6 && actual_ipv6 != "yes") || (!ipv6 && actual_ipv6 != "no") {
        return false;
    }
    for rule in &rules {
        if !ufw_rule_present(rule, &status_out.stdout, 4, ctx.runner) {
            return false;
        }
        if ipv6 && !ufw_rule_present(rule, &status_out.stdout, 6, ctx.runner) {
            return false;
        }
    }
    let Ok(numbered) = ctx.runner.probe("ufw", &["status", "numbered"]) else {
        return false;
    };
    if !numbered.success() {
        return false;
    }
    ufw_stale_rule_numbers(&rules, &numbered.stdout, ctx.runner).is_empty()
}

fn inspect_ufw(
    ctx: &mut ModuleCtx<'_>,
    ssh_connection: Option<&str>,
) -> Result<(ReconcileAction, String, String)> {
    let rules = ufw_effective_rules(&ctx.config.ufw.allow, ssh_connection, false);
    let desired = ufw_desired_json(
        &ctx.config.ufw.defaults.incoming,
        &ctx.config.ufw.defaults.outgoing,
        ctx.config.ufw.ipv6,
        &rules,
    );
    let saved = ctx.reconciler.load_baseline(UFW_KEY)?;
    let observed = if !ctx.runner.is_installed("ufw") {
        "absent".to_string()
    } else if ufw_config_matches_json(ctx, &desired) {
        desired.clone()
    } else if let Some(ref baseline) = saved {
        if !baseline.accepted_drift && ufw_config_matches_json(ctx, &baseline.desired) {
            baseline.observed.clone()
        } else {
            raw_ufw_observed(ctx)?
        }
    } else {
        raw_ufw_observed(ctx)?
    };
    let details = if desired != observed {
        if !ctx.runner.is_installed("ufw") {
            build_ufw_drift_details(ctx, &rules, None, None, None)
        } else {
            let status_out = ctx.runner.probe("ufw", &["status", "verbose"]).ok();
            let numbered_out = ctx.runner.probe("ufw", &["status", "numbered"]).ok();
            let ipv6_actual = read_ufw_ipv6_setting(&ctx.system_path("/etc/default/ufw")).ok();
            build_ufw_drift_details(
                ctx,
                &rules,
                status_out
                    .as_ref()
                    .filter(|o| o.success())
                    .map(|o| o.stdout.as_str()),
                numbered_out
                    .as_ref()
                    .filter(|o| o.success())
                    .map(|o| o.stdout.as_str()),
                ipv6_actual.as_deref(),
            )
        }
    } else {
        DriftDetails::default()
    };
    let legacy_added = ctx
        .runner
        .probe("ufw", &["show", "added"])
        .map(|o| o.stdout.contains("vm-init"))
        .unwrap_or(false);
    let legacy = module_is_legacy(ctx, ModuleId::Ufw) || legacy_added;
    let action = ctx.reconciler.decide_with_details(
        ModuleId::Ufw,
        UFW_KEY,
        None,
        &desired,
        &observed,
        legacy,
        details,
    )?;
    Ok((action, desired, observed))
}

fn module_is_legacy(ctx: &ModuleCtx<'_>, id: ModuleId) -> bool {
    ctx.state
        .get(&format!("module.{}.status", id.as_str()))
        .is_some_and(|status| status != "skipped" && status != "removed")
}

fn ufw_config_matches_outputs(
    ctx: &ModuleCtx<'_>,
    candidate_json: &str,
    status_stdout: &str,
    numbered_stdout: &str,
) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(candidate_json) else {
        return false;
    };
    let Some(ufw) = value.get("ufw") else {
        return false;
    };
    let incoming = ufw
        .get("defaults")
        .and_then(|d| d.get("incoming"))
        .and_then(Value::as_str)
        .unwrap_or("deny");
    let outgoing = ufw
        .get("defaults")
        .and_then(|d| d.get("outgoing"))
        .and_then(Value::as_str)
        .unwrap_or("allow");
    let ipv6 = ufw.get("ipv6").and_then(Value::as_bool).unwrap_or(true);
    let rules: Vec<String> = ufw
        .get("allow")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    if !is_ufw_active_text(status_stdout) {
        return false;
    }
    let expected_default = format!("Default: {incoming} (incoming), {outgoing} (outgoing)");
    if !status_stdout.contains(&expected_default) {
        return false;
    }
    let actual_ipv6 =
        read_ufw_ipv6_setting(&ctx.system_path("/etc/default/ufw")).unwrap_or_default();
    if (ipv6 && actual_ipv6 != "yes") || (!ipv6 && actual_ipv6 != "no") {
        return false;
    }
    for rule in &rules {
        if !ufw_rule_present(rule, status_stdout, 4, ctx.runner) {
            return false;
        }
        if ipv6 && !ufw_rule_present(rule, status_stdout, 6, ctx.runner) {
            return false;
        }
    }
    ufw_stale_rule_numbers(&rules, numbered_stdout, ctx.runner).is_empty()
}

fn inspect_ufw_remove(ctx: &mut ModuleCtx<'_>) -> Result<(ReconcileAction, &'static str, String)> {
    let desired = "absent";
    let saved = ctx.reconciler.load_baseline(UFW_KEY)?;
    let needs_pkg_remove = if ctx.inventory.ufw.installed_package {
        let protected = protected_apt_packages(ctx.config);
        !is_pkg_protected("ufw", &protected)
            && ctx.runner.is_installed("dpkg-query")
            && apt_is_installed(ctx.runner, "ufw")?
    } else {
        false
    };

    let mut status_for_details: Option<String> = None;
    let mut numbered_for_details: Option<String> = None;

    let observed = if !ctx.runner.is_installed("ufw") {
        if needs_pkg_remove {
            saved
                .as_ref()
                .map_or_else(|| "present".to_string(), |b| b.observed.clone())
        } else {
            "absent".to_string()
        }
    } else {
        let status_out = ctx.runner.probe("ufw", &["status", "verbose"])?;
        if !status_out.success() {
            return Err(ModuleError::CommandFailed {
                command: "ufw status verbose".to_string(),
                message: status_out.stderr.trim().to_string(),
            }
            .into());
        }
        let numbered_out = ctx.runner.probe("ufw", &["status", "numbered"])?;
        if !numbered_out.success() {
            return Err(ModuleError::CommandFailed {
                command: "ufw status numbered".to_string(),
                message: numbered_out.stderr.trim().to_string(),
            }
            .into());
        }
        let obs = if is_ufw_active_text(&status_out.stdout) {
            if let Some(ref baseline) = saved {
                if !baseline.accepted_drift
                    && ufw_config_matches_outputs(
                        ctx,
                        &baseline.desired,
                        &status_out.stdout,
                        &numbered_out.stdout,
                    )
                {
                    baseline.observed.clone()
                } else {
                    let ipv6 = read_ufw_ipv6_setting(&ctx.system_path("/etc/default/ufw"))
                        .unwrap_or_default();
                    format!("{}\nIPV6={ipv6}", status_out.stdout)
                }
            } else {
                let ipv6 =
                    read_ufw_ipv6_setting(&ctx.system_path("/etc/default/ufw")).unwrap_or_default();
                format!("{}\nIPV6={ipv6}", status_out.stdout)
            }
        } else {
            let has_rules =
                !ufw_stale_rule_numbers(&[], &numbered_out.stdout, ctx.runner).is_empty();
            if has_rules || needs_pkg_remove || ctx.flags.purge {
                saved
                    .as_ref()
                    .map_or_else(|| "present".to_string(), |b| b.observed.clone())
            } else {
                "absent".to_string()
            }
        };
        status_for_details = Some(status_out.stdout);
        numbered_for_details = Some(numbered_out.stdout);
        obs
    };

    let details = if desired != observed {
        build_ufw_remove_drift_details(
            ctx,
            status_for_details.as_deref(),
            numbered_for_details.as_deref(),
            needs_pkg_remove,
        )
    } else {
        DriftDetails::default()
    };

    let action = ctx.reconciler.decide_removal_with_details(
        ModuleId::Ufw,
        UFW_KEY,
        None,
        desired,
        &observed,
        saved.is_none(),
        details,
    )?;
    Ok((action, desired, observed))
}

fn parse_ufw_defaults(status_stdout: &str) -> (Option<String>, Option<String>) {
    for line in status_stdout.lines() {
        let Some(rest) = line.trim().strip_prefix("Default: ") else {
            continue;
        };
        let mut incoming = None;
        let mut outgoing = None;
        for part in rest.split(',') {
            let trimmed = part.trim();
            if let Some(val) = trimmed.strip_suffix(" (incoming)") {
                incoming = Some(val.trim().to_string());
            } else if let Some(val) = trimmed.strip_suffix(" (outgoing)") {
                outgoing = Some(val.trim().to_string());
            }
        }
        return (incoming, outgoing);
    }
    (None, None)
}

fn stale_ufw_rule_lines(
    desired: &[String],
    numbered: &str,
    runner: &dyn CommandRunner,
) -> Vec<String> {
    let stale_nums: BTreeSet<u32> = ufw_stale_rule_numbers(desired, numbered, runner)
        .into_iter()
        .collect();
    if stale_nums.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    for raw in numbered.lines() {
        let trimmed = raw.trim();
        let Some(caps) = numbered_rule_re().captures(trimmed) else {
            continue;
        };
        if let Ok(num) = caps[1].parse::<u32>() {
            if stale_nums.contains(&num) {
                let normalized = multi_space_re().replace_all(&caps[2], " ");
                lines.push(normalized.trim().to_string());
            }
        }
    }
    lines
}

fn append_ufw_status_notes(notes: &mut Vec<String>, status_stdout: &str) {
    const MAX_STATUS_LINES: usize = 10;
    let useful: Vec<&str> = status_stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    for line in useful.iter().take(MAX_STATUS_LINES) {
        notes.push(format!("observed ufw: {line}"));
    }
    if useful.len() > MAX_STATUS_LINES {
        notes.push(format!(
            "observed ufw: ... ({} more lines omitted)",
            useful.len() - MAX_STATUS_LINES
        ));
    }
}

fn build_ufw_drift_details(
    ctx: &ModuleCtx<'_>,
    rules: &[String],
    status_stdout: Option<&str>,
    numbered_stdout: Option<&str>,
    ipv6_actual: Option<&str>,
) -> DriftDetails {
    let mut details = DriftDetails::default();
    let Some(status) = status_stdout else {
        details.fields.push(DriftField {
            name: "status".to_string(),
            expected: "active".to_string(),
            observed: "absent".to_string(),
        });
        return details;
    };

    let active = is_ufw_active_text(status);
    if !active {
        details.fields.push(DriftField {
            name: "status".to_string(),
            expected: "active".to_string(),
            observed: "inactive".to_string(),
        });
    }

    let incoming = &ctx.config.ufw.defaults.incoming;
    let outgoing = &ctx.config.ufw.defaults.outgoing;
    let (obs_in, obs_out) = parse_ufw_defaults(status);
    if active || obs_in.is_some() || obs_out.is_some() {
        if obs_in.as_deref() != Some(incoming.as_str()) {
            details.fields.push(DriftField {
                name: "default_incoming".to_string(),
                expected: incoming.clone(),
                observed: obs_in.unwrap_or_else(|| "unknown".to_string()),
            });
        }
        if obs_out.as_deref() != Some(outgoing.as_str()) {
            details.fields.push(DriftField {
                name: "default_outgoing".to_string(),
                expected: outgoing.clone(),
                observed: obs_out.unwrap_or_else(|| "unknown".to_string()),
            });
        }
    }

    let ipv6 = ctx.config.ufw.ipv6;
    let expected_ipv6 = if ipv6 { "yes" } else { "no" };
    let obs_ipv6 = ipv6_actual.filter(|s| !s.is_empty()).unwrap_or("unknown");
    if obs_ipv6 != expected_ipv6 {
        details.fields.push(DriftField {
            name: "ipv6".to_string(),
            expected: expected_ipv6.to_string(),
            observed: obs_ipv6.to_string(),
        });
    }

    if active {
        let mut missing = Vec::new();
        for rule in rules {
            let v4 = ufw_rule_present(rule, status, 4, ctx.runner);
            let v6 = !ipv6 || ufw_rule_present(rule, status, 6, ctx.runner);
            if !v4 && !v6 {
                missing.push(if ipv6 {
                    format!("{rule} (v4, v6)")
                } else {
                    rule.clone()
                });
            } else if !v4 {
                missing.push(if ipv6 {
                    format!("{rule} (v4)")
                } else {
                    rule.clone()
                });
            } else if !v6 {
                missing.push(format!("{rule} (v6)"));
            }
        }
        if !missing.is_empty() {
            details.fields.push(DriftField {
                name: "missing_allow_rules".to_string(),
                expected: missing.join(", "),
                observed: "missing".to_string(),
            });
        }
    }

    if let Some(numbered) = numbered_stdout {
        let stale = stale_ufw_rule_lines(rules, numbered, ctx.runner);
        if !stale.is_empty() {
            details.fields.push(DriftField {
                name: "stale_vm_init_rules".to_string(),
                expected: "none".to_string(),
                observed: stale.join(", "),
            });
        }
    }

    append_ufw_status_notes(&mut details.notes, status);
    details
}

fn build_ufw_remove_drift_details(
    ctx: &ModuleCtx<'_>,
    status_stdout: Option<&str>,
    numbered_stdout: Option<&str>,
    needs_pkg_remove: bool,
) -> DriftDetails {
    let mut details = DriftDetails::default();
    if let Some(status) = status_stdout {
        let active = is_ufw_active_text(status);
        details.fields.push(DriftField {
            name: "status".to_string(),
            expected: "inactive / absent".to_string(),
            observed: if active {
                "active".to_string()
            } else {
                "inactive".to_string()
            },
        });
        if let Some(numbered) = numbered_stdout {
            let stale = stale_ufw_rule_lines(&[], numbered, ctx.runner);
            if !stale.is_empty() {
                details.fields.push(DriftField {
                    name: "vm_init_rules".to_string(),
                    expected: "none".to_string(),
                    observed: stale.join(", "),
                });
            }
        }
        append_ufw_status_notes(&mut details.notes, status);
    }
    if needs_pkg_remove {
        details.fields.push(DriftField {
            name: "package".to_string(),
            expected: "absent".to_string(),
            observed: "ufw installed".to_string(),
        });
    }
    details
}

fn raw_ufw_observed(ctx: &ModuleCtx<'_>) -> Result<String> {
    let out = ctx.runner.probe("ufw", &["status", "verbose"])?;
    if !out.success() {
        return Err(ModuleError::CommandFailed {
            command: "ufw status verbose".to_string(),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }
    let ipv6 = read_ufw_ipv6_setting(&ctx.system_path("/etc/default/ufw")).unwrap_or_default();
    Ok(format!("{}\nIPV6={ipv6}", out.stdout))
}

fn read_ufw_ipv6_setting(path: &Path) -> Result<String> {
    let content = fs::read_to_string(path).map_err(|source| ModuleError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    for line in content.lines() {
        if let Some(val) = line.strip_prefix("IPV6=") {
            return Ok(val.trim().to_string());
        }
    }
    Ok(String::new())
}

fn write_ufw_ipv6_setting(path: &Path, ipv6: bool) -> Result<()> {
    let value = if ipv6 { "yes" } else { "no" };
    let content = fs::read_to_string(path).map_err(|source| ModuleError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut updated = String::with_capacity(content.len() + 8);
    let mut replaced = false;
    for line in content.lines() {
        if line.starts_with("IPV6=") {
            updated.push_str(&format!("IPV6={value}\n"));
            replaced = true;
        } else {
            updated.push_str(line);
            updated.push('\n');
        }
    }
    if !replaced {
        updated.push_str(&format!("IPV6={value}\n"));
    }
    let mode = fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or(0o644);
    write_atomic_file(path, updated.as_bytes(), mode).map_err(|source| ModuleError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(())
}

fn is_ufw_active_text(text: &str) -> bool {
    text.lines().any(|line| line.starts_with("Status: active"))
}

fn ufw_rollback(snapshot: &Path, runner: &dyn CommandRunner) -> Result<()> {
    restore_paths(snapshot)?;
    let active_path = snapshot.join("active");
    let active = fs::read_to_string(&active_path)
        .map(|s| s.trim() == "1")
        .map_err(|source| ModuleError::Io {
            path: active_path,
            source,
        })?;
    if active {
        let enable = runner.probe("ufw", &["--force", "enable"])?;
        if !enable.success() {
            return Err(ModuleError::CommandFailed {
                command: "ufw --force enable".to_string(),
                message: enable.stderr.trim().to_string(),
            }
            .into());
        }
        let reload = runner.probe("ufw", &["reload"])?;
        if !reload.success() {
            return Err(ModuleError::CommandFailed {
                command: "ufw reload".to_string(),
                message: reload.stderr.trim().to_string(),
            }
            .into());
        }
    } else {
        let disable = runner.probe("ufw", &["--force", "disable"])?;
        if !disable.success() {
            return Err(ModuleError::CommandFailed {
                command: "ufw --force disable".to_string(),
                message: disable.stderr.trim().to_string(),
            }
            .into());
        }
    }
    Ok(())
}

fn schedule_ufw_rollback(
    state_dir: &Path,
    snapshot: &Path,
    runner: &dyn CommandRunner,
    ssh_connection: &str,
    run_id: &str,
    confirm_seconds: u64,
    rollback_exe: Option<&Path>,
) -> Result<()> {
    let exe = match rollback_exe {
        Some(path) => path.to_path_buf(),
        None => std::env::current_exe().map_err(|source| ModuleError::Io {
            path: PathBuf::from("<current_exe>"),
            source,
        })?,
    };
    let unit_arg = format!("--unit={ROLLBACK_UNIT}");
    let on_active_arg = format!("--on-active={confirm_seconds}s");
    let exe_str = exe.to_string_lossy().into_owned();
    let snap_str = snapshot.to_string_lossy().into_owned();
    let out = runner.probe(
        "systemd-run",
        &[
            "--quiet",
            "--collect",
            &unit_arg,
            "--timer-property=AccuracySec=1s",
            &on_active_arg,
            &exe_str,
            "--internal-ufw-rollback",
            &snap_str,
        ],
    )?;
    if !out.success() {
        return Err(ModuleError::CommandFailed {
            command: "systemd-run vm-init-firewall-rollback".to_string(),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }
    let now_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let pending = format!("{}\n{ssh_connection}\n{run_id}\n", snapshot.display());
    write_state_file(&state_dir.join("firewall-pending"), pending.as_bytes())?;
    let deadline = format!("{}\n", now_epoch.saturating_add(confirm_seconds));
    write_state_file(&state_dir.join("firewall-deadline"), deadline.as_bytes())?;
    let result = format!("{run_id} pending\n");
    write_state_file(&state_dir.join("firewall-result"), result.as_bytes())?;
    Ok(())
}

/// Apply UFW configuration with explicit SSH session & rollback timer options.
/// Used by `UfwModule::apply` and deterministic integration tests.
pub fn apply_ufw_with_options(
    ctx: &mut ModuleCtx<'_>,
    opts: &UfwApplyOptions<'_>,
) -> Result<ModuleOutcome> {
    let note_start = ctx.notes.len();
    if !ctx.runner.is_installed("ufw") {
        require_commands(ctx, ModuleId::Ufw, &["apt-get"])?;
    }

    let state_dir = ctx.layout.state_dir.clone();
    ensure_state_dir(&state_dir)?;
    let _fw_lock = acquire_firewall_lock(&state_dir)?;

    let pending_path = state_dir.join("firewall-pending");
    if pending_path.is_file() {
        ctx.emit_log(
            Some(ModuleId::Ufw),
            LogLevel::Fail,
            "A firewall change is waiting for confirmation. Use a new SSH session to confirm it, or wait for rollback.",
        );
        return Err(ModuleError::VerificationFailed(
            "A firewall change is waiting for confirmation.".to_string(),
        )
        .into());
    }

    let was_installed = ctx.runner.is_installed("ufw");
    if !was_installed {
        let upd = ctx.runner.run_apt(&["update", "-q"])?;
        if !upd.success() {
            return Err(ModuleError::CommandFailed {
                command: "apt-get update -q".to_string(),
                message: upd.stderr.trim().to_string(),
            }
            .into());
        }
        let inst = ctx.runner.run_apt(&["install", "-y", "-q", "ufw"])?;
        if !inst.success() {
            return Err(ModuleError::CommandFailed {
                command: "apt-get install -y -q ufw".to_string(),
                message: inst.stderr.trim().to_string(),
            }
            .into());
        }
        ctx.inventory.ufw.installed_package = true;
    }

    let (action, desired, observed) = inspect_ufw(ctx, opts.ssh_connection)?;
    if action == ReconcileAction::Drift {
        return Ok(ModuleOutcome::Drift);
    }
    if action == ReconcileAction::AcceptedDrift {
        ctx.inventory.ufw.managed = true;
        ctx.inventory.ufw.installed_package |= !was_installed;
        ctx.emit_log(
            Some(ModuleId::Ufw),
            LogLevel::Ok,
            "Accepted local firewall drift preserved",
        );
        return Ok(ModuleOutcome::Ok);
    }
    if action == ReconcileAction::Unchanged {
        ctx.reconciler
            .accept(ModuleId::Ufw, UFW_KEY, None, &desired, &observed, false)?;
        ctx.inventory.ufw.managed = true;
        ctx.inventory.ufw.installed_package |= !was_installed;
        ctx.emit_log(
            Some(ModuleId::Ufw),
            LogLevel::Ok,
            "Firewall unchanged; requested policies and rules already match",
        );
        return Ok(ModuleOutcome::Ok);
    }

    ctx.reconciler.begin(UFW_KEY, &desired, &observed)?;

    let effective_rules = ufw_effective_rules(&ctx.config.ufw.allow, opts.ssh_connection, false);
    let incoming = ctx.config.ufw.defaults.incoming.clone();
    let outgoing = ctx.config.ufw.defaults.outgoing.clone();
    let ipv6 = ctx.config.ufw.ipv6;
    let run_id = ctx.reconciler.options().run_id.clone();

    let snapshot_dir = Builder::new()
        .prefix("firewall.")
        .tempdir_in(&state_dir)
        .map_err(|source| ModuleError::Io {
            path: state_dir.clone(),
            source,
        })?
        .keep();
    let paths_to_save = vec![
        ctx.system_path("/etc/ufw"),
        ctx.system_path("/etc/default/ufw"),
    ];
    if let Err(err) = snapshot_paths(&snapshot_dir, &paths_to_save) {
        let _ = fs::remove_dir_all(&snapshot_dir);
        return Err(err);
    }
    let was_active = ctx
        .runner
        .probe("ufw", &["status"])
        .map(|o| is_ufw_active_text(&o.stdout))
        .unwrap_or(false);
    let active_content = if was_active { "1\n" } else { "0\n" };
    if let Err(err) = write_state_file(&snapshot_dir.join("active"), active_content.as_bytes()) {
        let _ = fs::remove_dir_all(&snapshot_dir);
        return Err(err);
    }

    let ssh_non_empty = opts.ssh_connection.filter(|s| !s.is_empty());
    let mut timer_scheduled = false;

    let apply_res: Result<()> = (|| {
        if let Some(conn) = ssh_non_empty {
            if let Some(port) = conn.split_whitespace().last() {
                ctx.emit_log(
                    Some(ModuleId::Ufw),
                    LogLevel::Info,
                    format!("Preserving the current SSH port: {port}/tcp"),
                );
            }
            if opts.schedule_timer {
                schedule_ufw_rollback(
                    &state_dir,
                    &snapshot_dir,
                    ctx.runner,
                    conn,
                    &run_id,
                    opts.confirm_seconds,
                    opts.rollback_exe.as_deref(),
                )?;
                timer_scheduled = true;
            }
        }

        write_ufw_ipv6_setting(&ctx.system_path("/etc/default/ufw"), ipv6)?;

        let status = ctx.runner.probe("ufw", &["status", "verbose"])?;
        if !status.success() {
            return Err(ModuleError::CommandFailed {
                command: "ufw status verbose".to_string(),
                message: status.stderr.trim().to_string(),
            }
            .into());
        }
        let added = ctx.runner.probe("ufw", &["show", "added"])?;
        if !added.success() {
            return Err(ModuleError::CommandFailed {
                command: "ufw show added".to_string(),
                message: added.stderr.trim().to_string(),
            }
            .into());
        }
        let numbered_before = ctx.runner.probe("ufw", &["status", "numbered"])?;
        if !numbered_before.success() {
            return Err(ModuleError::CommandFailed {
                command: "ufw status numbered".to_string(),
                message: numbered_before.stderr.trim().to_string(),
            }
            .into());
        }
        let have_stale =
            !ufw_stale_rule_numbers(&effective_rules, &numbered_before.stdout, ctx.runner)
                .is_empty();

        for rule in &effective_rules {
            let v4_ok = ufw_rule_present(rule, &status.stdout, 4, ctx.runner);
            let v6_ok = !ipv6 || ufw_rule_present(rule, &status.stdout, 6, ctx.runner);
            if !have_stale && v4_ok && v6_ok {
                continue;
            } else if !ufw_rule_exists(rule, &added.stdout) {
                run_ufw_quiet(ctx.runner, &["allow", rule, "comment", "vm-init"])?;
            } else if ipv6 && !ufw_rule_present(rule, &status.stdout, 6, ctx.runner) {
                run_ufw_quiet(ctx.runner, &["allow", rule])?;
            }
        }

        let numbered_after = ctx.runner.probe("ufw", &["status", "numbered"])?;
        if !numbered_after.success() {
            return Err(ModuleError::CommandFailed {
                command: "ufw status numbered".to_string(),
                message: numbered_after.stderr.trim().to_string(),
            }
            .into());
        }
        for number in ufw_stale_rule_numbers(&effective_rules, &numbered_after.stdout, ctx.runner) {
            let num_str = number.to_string();
            run_ufw_quiet(ctx.runner, &["--force", "delete", &num_str])?;
        }

        run_ufw_quiet(ctx.runner, &["default", &incoming, "incoming"])?;
        run_ufw_quiet(ctx.runner, &["default", &outgoing, "outgoing"])?;
        run_ufw_quiet(ctx.runner, &["--force", "enable"])?;
        run_ufw_quiet(ctx.runner, &["reload"])?;

        if !verify_ufw_internal(ctx, &effective_rules, true)? {
            return Err(ModuleError::VerificationFailed(
                "Post-apply firewall verification failed".to_string(),
            )
            .into());
        }

        if ssh_non_empty.is_some() && opts.schedule_timer {
            let baseline_json = serde_json::json!({
                "schema_version": 1,
                "desired": desired,
                "observed": desired,
                "run_id": run_id,
            });
            let mut encoded = serde_json::to_vec(&baseline_json)?;
            encoded.push(b'\n');
            write_state_file(&snapshot_dir.join("baseline.json"), &encoded)?;
            ctx.reconciler.report(
                ModuleId::Ufw,
                UFW_KEY,
                None,
                ResourceState::Pending,
                &desired,
                &desired,
                "awaiting SSH confirmation",
                true,
            );
            write_state_file(&snapshot_dir.join("ready"), b"")?;
        } else {
            ctx.reconciler
                .accept(ModuleId::Ufw, UFW_KEY, None, &desired, &desired, true)?;
            write_state_file(&snapshot_dir.join("ready"), b"")?;
        }
        Ok(())
    })();

    if let Err(err) = apply_res {
        if timer_scheduled {
            let _ = ctx.runner.probe("systemctl", &["stop", ROLLBACK_TIMER]);
        }
        let _ = fs::remove_file(&pending_path);
        let _ = fs::remove_file(state_dir.join("firewall-deadline"));
        ctx.emit_log(
            Some(ModuleId::Ufw),
            LogLevel::Warn,
            "Firewall setup failed; restoring the previous rules",
        );
        match ufw_rollback(&snapshot_dir, ctx.runner) {
            Ok(()) => {
                ctx.emit_log(
                    Some(ModuleId::Ufw),
                    LogLevel::Ok,
                    "Previous firewall rules restored; no confirmation is needed",
                );
                let _ = fs::remove_dir_all(&snapshot_dir);
            }
            Err(rb_err) => {
                ctx.emit_log(
                    Some(ModuleId::Ufw),
                    LogLevel::Fail,
                    format!(
                        "Firewall restoration failed ({rb_err}); backup: {}",
                        snapshot_dir.display()
                    ),
                );
            }
        }
        return Err(err);
    }

    if ssh_non_empty.is_some() && opts.schedule_timer {
        let exe = &ctx.reconciler.options().executable;
        let confirm_cmd = format!("sudo {exe} confirm-firewall");
        if let Some(tx) = ctx.events {
            let _ = tx.send(AppEvent::FirewallCountdown {
                seconds_remaining: opts.confirm_seconds,
                total_seconds: opts.confirm_seconds,
            });
        }
        ctx.emit_log(
            Some(ModuleId::Ufw),
            LogLevel::Info,
            format!("Open a new SSH session now and run: {confirm_cmd}"),
        );
        ctx.emit_log(
            Some(ModuleId::Ufw),
            LogLevel::Info,
            format!(
                "Automatic rollback is scheduled after {}s. Other setup tasks can continue.",
                opts.confirm_seconds
            ),
        );
        ctx.add_note(
            NoteKind::Action,
            ModuleId::Ufw,
            "confirm firewall",
            format!(
                "Confirm firewall changes from a new SSH session: {confirm_cmd} (automatic rollback {}s after firewall changes began).",
                opts.confirm_seconds
            ),
        );
    } else if !pending_path.is_file() {
        let _ = fs::remove_dir_all(&snapshot_dir);
    }

    ctx.inventory.ufw.managed = true;
    ctx.inventory.ufw.installed_package |= !was_installed;

    Ok(ctx.outcome_since(ModuleId::Ufw, note_start))
}

/// Confirm pending firewall changes from a NEW SSH session.
/// Acquires `firewall.lock` (NOT `run.lock`) so confirmation works while other modules run.
pub fn confirm_firewall(
    state_dir: &Path,
    runner: &dyn CommandRunner,
    ssh_connection: Option<&str>,
    events: Option<&Sender<AppEvent>>,
) -> Result<()> {
    ensure_state_dir(state_dir)?;
    let _fw_lock = acquire_firewall_lock(state_dir)?;

    let pending_path = state_dir.join("firewall-pending");
    if !pending_path.is_file() {
        return Err(ModuleError::VerificationFailed(
            "No firewall change is waiting for confirmation".to_string(),
        )
        .into());
    }
    let content = fs::read_to_string(&pending_path).map_err(|source| ModuleError::Io {
        path: pending_path.clone(),
        source,
    })?;
    let mut lines = content.lines();
    let snapshot = PathBuf::from(lines.next().unwrap_or(""));
    let original = lines.next().unwrap_or("");
    let run_id = lines.next().filter(|s| !s.is_empty()).unwrap_or("unknown");

    let current_ssh = ssh_connection.unwrap_or("");
    if !original.is_empty() && (current_ssh.is_empty() || current_ssh == original) {
        return Err(ModuleError::VerificationFailed(
            "Open a new SSH session, then run: sudo vm-init confirm-firewall".to_string(),
        )
        .into());
    }

    if !snapshot.join("ready").is_file() {
        return Err(ModuleError::VerificationFailed(
            "Firewall changes have not passed verification yet".to_string(),
        )
        .into());
    }
    if snapshot.join("rollback-started").exists() {
        return Err(ModuleError::VerificationFailed(format!(
            "Rollback started but did not complete. Inspect ufw status; backup retained at {}",
            snapshot.display()
        ))
        .into());
    }

    let stop_out = runner.probe("systemctl", &["stop", ROLLBACK_TIMER])?;
    if !stop_out.success() && !is_timer_inactive_or_not_loaded(runner, &stop_out.stderr) {
        return Err(ModuleError::CommandFailed {
            command: format!("systemctl stop {ROLLBACK_TIMER}"),
            message: stop_out.stderr.trim().to_string(),
        }
        .into());
    }

    // Re-check pending marker and rollback-started after stopping the timer
    // (shares firewall.lock with rollback).
    if !pending_path.is_file() {
        return Err(ModuleError::VerificationFailed(
            "The rollback already started; check firewall status before applying again".to_string(),
        )
        .into());
    }
    if snapshot.join("rollback-started").exists() {
        return Err(ModuleError::VerificationFailed(format!(
            "Rollback started but did not complete. Inspect ufw status; backup retained at {}",
            snapshot.display()
        ))
        .into());
    }

    let baseline_src = snapshot.join("baseline.json");
    if baseline_src.is_file() {
        let bytes = fs::read(&baseline_src).map_err(|source| ModuleError::Io {
            path: baseline_src,
            source,
        })?;
        let baselines_dir = state_dir.join("baselines");
        fs::create_dir_all(&baselines_dir).map_err(|source| ModuleError::Io {
            path: baselines_dir.clone(),
            source,
        })?;
        fs::set_permissions(&baselines_dir, fs::Permissions::from_mode(0o700)).map_err(
            |source| ModuleError::Io {
                path: baselines_dir.clone(),
                source,
            },
        )?;
        let baseline_dest = baselines_dir.join(format!("{UFW_KEY}.json"));
        write_atomic_file(&baseline_dest, &bytes, 0o600).map_err(|source| ModuleError::Io {
            path: baseline_dest,
            source,
        })?;
        remove_if_exists(&baselines_dir.join(format!("{UFW_KEY}.json.pending")))?;
    }

    remove_if_exists(&pending_path)?;
    remove_if_exists(&state_dir.join("firewall-deadline"))?;
    write_state_file(
        &state_dir.join("firewall-result"),
        format!("{run_id} confirmed\n").as_bytes(),
    )?;
    let _ = fs::remove_dir_all(&snapshot);

    if let Some(tx) = events {
        let _ = tx.send(AppEvent::LogLine {
            module: Some(ModuleId::Ufw),
            level: LogLevel::Ok,
            message: "Firewall changes kept.".to_string(),
        });
    }
    Ok(())
}

/// Internal rollback hook invoked by the `vm-init-firewall-rollback` systemd timer.
/// Acquires `firewall.lock` (waiting up to `lock_timeout`) and rolls back only if
/// `firewall-pending` still references `snapshot`.
pub fn internal_ufw_rollback(
    state_dir: &Path,
    snapshot: &Path,
    runner: &dyn CommandRunner,
    lock_timeout: Duration,
) -> Result<()> {
    ensure_state_dir(state_dir)?;
    let _fw_lock = acquire_firewall_lock_blocking(state_dir, lock_timeout)?;

    let pending_path = state_dir.join("firewall-pending");
    if !pending_path.is_file() {
        return Ok(());
    }
    let content = fs::read_to_string(&pending_path).map_err(|source| ModuleError::Io {
        path: pending_path.clone(),
        source,
    })?;
    let mut lines = content.lines();
    let pending_snapshot = lines.next().unwrap_or("");
    let _original = lines.next().unwrap_or("");
    let run_id = lines.next().filter(|s| !s.is_empty()).unwrap_or("unknown");

    if pending_snapshot != snapshot.to_string_lossy() {
        return Ok(());
    }

    write_state_file(&snapshot.join("rollback-started"), b"")?;
    ufw_rollback(snapshot, runner)?;
    write_state_file(
        &state_dir.join("firewall-result"),
        format!("{run_id} rolled_back\n").as_bytes(),
    )?;
    remove_if_exists(&pending_path)?;
    remove_if_exists(&state_dir.join("firewall-deadline"))?;
    let _ = fs::remove_dir_all(snapshot);
    Ok(())
}

fn emit_pending_firewall_confirmation_note(ctx: &mut ModuleCtx<'_>) {
    if ctx.layout.state_dir.join("firewall-pending").is_file() {
        let exe = &ctx.reconciler.options().executable;
        let confirm_cmd = format!("sudo {exe} confirm-firewall");
        ctx.emit_log(
            Some(ModuleId::Ufw),
            LogLevel::Info,
            "Firewall confirmation is pending; reconnect and run confirm-firewall before automatic rollback",
        );
        ctx.add_note(
            NoteKind::Action,
            ModuleId::Ufw,
            "confirm firewall",
            format!(
                "From a new SSH session, run: {confirm_cmd} before the scheduled automatic rollback."
            ),
        );
    }
}

fn verify_ufw_internal(ctx: &mut ModuleCtx<'_>, rules: &[String], applying: bool) -> Result<bool> {
    if !applying && ctx.reconciler.is_accepted_drift(UFW_KEY) {
        ctx.emit_log(
            Some(ModuleId::Ufw),
            LogLevel::Ok,
            "Firewall configuration matches accepted local drift",
        );
        emit_pending_firewall_confirmation_note(ctx);
        return Ok(true);
    }
    require_commands(ctx, ModuleId::Ufw, &["ufw"])?;
    let status = ctx.runner.probe("ufw", &["status", "verbose"])?;
    if !status.success() {
        return Err(ModuleError::CommandFailed {
            command: "ufw status verbose".to_string(),
            message: status.stderr.trim().to_string(),
        }
        .into());
    }
    if !is_ufw_active_text(&status.stdout) {
        ctx.emit_log(
            Some(ModuleId::Ufw),
            LogLevel::Fail,
            "ufw is installed but not active",
        );
        return Ok(false);
    }

    let mut ok = true;
    let incoming = &ctx.config.ufw.defaults.incoming;
    let outgoing = &ctx.config.ufw.defaults.outgoing;
    let expected_default = format!("Default: {incoming} (incoming), {outgoing} (outgoing)");
    if !status.stdout.contains(&expected_default) {
        ctx.emit_log(
            Some(ModuleId::Ufw),
            LogLevel::Fail,
            "Firewall default policies differ from config",
        );
        ok = false;
    }

    let ipv6 = ctx.config.ufw.ipv6;
    let actual_ipv6 = read_ufw_ipv6_setting(&ctx.system_path("/etc/default/ufw"))?;
    if (ipv6 && actual_ipv6 != "yes") || (!ipv6 && actual_ipv6 != "no") {
        ctx.emit_log(
            Some(ModuleId::Ufw),
            LogLevel::Fail,
            "Firewall IPv6 setting differs from config",
        );
        ok = false;
    }

    for rule in rules {
        if !ufw_rule_present(rule, &status.stdout, 4, ctx.runner) {
            ctx.emit_log(
                Some(ModuleId::Ufw),
                LogLevel::Fail,
                format!("IPv4 allow rule missing: {rule}"),
            );
            ok = false;
        }
        if ipv6 && !ufw_rule_present(rule, &status.stdout, 6, ctx.runner) {
            ctx.emit_log(
                Some(ModuleId::Ufw),
                LogLevel::Fail,
                format!("IPv6 allow rule missing: {rule}"),
            );
            ok = false;
        }
    }

    let numbered = ctx.runner.probe("ufw", &["status", "numbered"])?;
    if !numbered.success() {
        return Err(ModuleError::CommandFailed {
            command: "ufw status numbered".to_string(),
            message: numbered.stderr.trim().to_string(),
        }
        .into());
    }
    if !ufw_stale_rule_numbers(rules, &numbered.stdout, ctx.runner).is_empty() {
        ctx.emit_log(
            Some(ModuleId::Ufw),
            LogLevel::Fail,
            "Obsolete vm-init firewall rules remain active",
        );
        ok = false;
    }

    if ok {
        ctx.emit_log(
            Some(ModuleId::Ufw),
            LogLevel::Ok,
            "Firewall active; requested policies and allow rules match",
        );
    }

    if !applying {
        emit_pending_firewall_confirmation_note(ctx);
    }
    Ok(ok)
}

fn run_ufw_quiet(runner: &dyn CommandRunner, args: &[&str]) -> Result<()> {
    let out = runner.run_quiet("ufw", args)?;
    if !out.success() {
        return Err(ModuleError::CommandFailed {
            command: format!("ufw {}", args.join(" ")),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }
    Ok(())
}

fn ensure_state_dir(state_dir: &Path) -> Result<()> {
    fs::create_dir_all(state_dir).map_err(|source| ModuleError::Io {
        path: state_dir.to_path_buf(),
        source,
    })?;
    Ok(())
}

fn write_state_file(path: &Path, content: &[u8]) -> Result<()> {
    write_atomic_file(path, content, 0o600).map_err(|source| ModuleError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(source) => Err(ModuleError::Io {
            path: path.to_path_buf(),
            source,
        }
        .into()),
    }
}

fn is_timer_inactive_or_not_loaded(runner: &dyn CommandRunner, stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("not loaded")
        || lower.contains("not found")
        || lower.contains("does not exist")
    {
        return true;
    }
    runner
        .probe("systemctl", &["is-active", ROLLBACK_TIMER])
        .is_ok_and(|out| {
            matches!(
                out.stdout.trim(),
                "inactive" | "dead" | "failed" | "unknown"
            )
        })
}

fn acquire_firewall_lock(state_dir: &Path) -> Result<FileLock> {
    let lock_path = state_dir.join("firewall.lock");
    FileLock::try_acquire(&lock_path).map_err(|err| match err {
        RuntimeError::LockBusy(_) => ModuleError::VerificationFailed(
            "Firewall changes or rollback are still running; retry in a moment".to_string(),
        )
        .into(),
        other => other.into(),
    })
}

fn acquire_firewall_lock_blocking(state_dir: &Path, timeout: Duration) -> Result<FileLock> {
    let lock_path = state_dir.join("firewall.lock");
    let start = Instant::now();
    loop {
        match FileLock::try_acquire(&lock_path) {
            Ok(guard) => return Ok(guard),
            Err(RuntimeError::LockBusy(_)) => {
                if start.elapsed() >= timeout {
                    return Err(RuntimeError::LockBusy(lock_path).into());
                }
                let remaining = timeout.saturating_sub(start.elapsed());
                thread::sleep(remaining.min(LOCK_POLL_INTERVAL));
            }
            Err(other) => return Err(other.into()),
        }
    }
}

/// Minimal POSIX shell word splitter matching Python `shlex.split` for `ufw show added`.
fn posix_split(line: &str) -> std::result::Result<Vec<String>, ()> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = line.chars().peekable();
    let mut single_quoted = false;
    let mut double_quoted = false;

    while let Some(ch) = chars.next() {
        if single_quoted {
            if ch == '\'' {
                single_quoted = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if double_quoted {
            match ch {
                '"' => double_quoted = false,
                '\\' => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        return Err(());
                    }
                }
                _ => current.push(ch),
            }
            continue;
        }
        match ch {
            '\'' => {
                single_quoted = true;
                in_token = true;
            }
            '"' => {
                double_quoted = true;
                in_token = true;
            }
            '\\' => {
                in_token = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                } else {
                    return Err(());
                }
            }
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            _ => {
                in_token = true;
                current.push(ch);
            }
        }
    }
    if single_quoted || double_quoted {
        return Err(());
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

fn port_rule_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[0-9,:]+(/(tcp|udp))?$").expect("ufw port rule regex must compile")
    })
}

fn multi_space_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[ \t]{2,}").expect("ufw multi space regex must compile"))
}

fn comment_tail_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[ \t]+#.*").expect("ufw comment regex must compile"))
}

fn numbered_rule_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\[ *([0-9]+)\] *(.*)$").expect("ufw numbered rule regex must compile")
    })
}
