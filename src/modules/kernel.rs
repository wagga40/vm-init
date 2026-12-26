use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::config::ModuleId;
use crate::events::{LogLevel, NoteKind};
use crate::layout::write_atomic_file;
use crate::modules::{require_commands, Module, ModuleCtx, ModuleError, ModuleOutcome};
use crate::reconcile::{DriftDetails, DriftField, ReconcileAction};

const KERNEL_KEY: &str = "kernel.mitigations_off";
const MITIGATIONS_TOKEN: &str = "mitigations=off";
const GRUB_VAR: &str = "GRUB_CMDLINE_LINUX_DEFAULT=";

pub struct KernelModule;

impl Module for KernelModule {
    fn id(&self) -> ModuleId {
        ModuleId::Kernel
    }

    fn description(&self) -> &'static str {
        "Manage kernel boot parameters in /etc/default/grub"
    }

    fn inspect(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        let _ = inspect_kernel(ctx)?;
        Ok(())
    }

    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        Ok(vec![format!(
            "Requested boot parameter: mitigations_off={}",
            ctx.config.kernel.mitigations_off
        )])
    }

    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        let grub_path = ctx.grub_defaults_path();
        if !grub_path.is_file() {
            ctx.emit_warn(
                ModuleId::Kernel,
                format!(
                    "{} not found — skipping kernel parameter changes",
                    grub_path.display()
                ),
            );
            return Ok(ctx.outcome_since(ModuleId::Kernel, note_start));
        }

        let (action, desired, observed) = inspect_kernel(ctx)?;
        if action == ReconcileAction::Drift {
            return Ok(ModuleOutcome::Drift);
        }
        if action == ReconcileAction::AcceptedDrift {
            ctx.inventory.kernel.managed = true;
            ctx.emit_log(
                Some(ModuleId::Kernel),
                LogLevel::Ok,
                "Accepted local kernel drift preserved",
            );
            return Ok(ctx.outcome_since(ModuleId::Kernel, note_start));
        }

        if action == ReconcileAction::Unchanged {
            if ctx.reconciler.pending_path(KERNEL_KEY)?.is_file() {
                require_commands(ctx, ModuleId::Kernel, &["update-grub"])?;
                run_update_grub(ctx)?;
            }
            ctx.reconciler
                .accept(ModuleId::Kernel, KERNEL_KEY, None, desired, observed, false)?;
            if !verify_kernel(ctx)? {
                return Ok(ModuleOutcome::Failed);
            }
            ctx.inventory.kernel.managed = true;
            if !ctx.config.kernel.mitigations_off {
                ctx.inventory.kernel.mitigations_off_added = false;
            }
            return Ok(ctx.outcome_since(ModuleId::Kernel, note_start));
        }

        ctx.reconciler.begin(KERNEL_KEY, desired, observed)?;

        let content = fs::read_to_string(&grub_path).map_err(|source| ModuleError::Io {
            path: grub_path.clone(),
            source,
        })?;
        let want = ctx.config.kernel.mitigations_off;
        let has = grub_cmdline_has(&content, MITIGATIONS_TOKEN);
        let mut changed = false;

        if want && !has {
            ctx.emit_step(
                Some(ModuleId::Kernel),
                "Adding mitigations=off to GRUB_CMDLINE_LINUX_DEFAULT",
            );
            let updated = grub_cmdline_add(&content, MITIGATIONS_TOKEN)?;
            backup_grub_once(ctx, &grub_path)?;
            write_atomic_file(&grub_path, updated.as_bytes(), 0o644).map_err(|source| {
                ModuleError::Io {
                    path: grub_path.clone(),
                    source,
                }
            })?;
            ctx.inventory.kernel.managed = true;
            ctx.inventory.kernel.mitigations_off_added = true;
            changed = true;
            ctx.emit_log(
                Some(ModuleId::Kernel),
                LogLevel::Ok,
                "mitigations=off added",
            );
        } else if !want && has {
            ctx.emit_step(
                Some(ModuleId::Kernel),
                "Removing mitigations=off from GRUB_CMDLINE_LINUX_DEFAULT",
            );
            let updated = grub_cmdline_remove(&content, MITIGATIONS_TOKEN)?;
            backup_grub_once(ctx, &grub_path)?;
            write_atomic_file(&grub_path, updated.as_bytes(), 0o644).map_err(|source| {
                ModuleError::Io {
                    path: grub_path.clone(),
                    source,
                }
            })?;
            ctx.inventory.kernel.mitigations_off_added = false;
            changed = true;
            ctx.emit_log(
                Some(ModuleId::Kernel),
                LogLevel::Ok,
                "mitigations=off removed",
            );
        } else if want {
            ctx.emit_log(
                Some(ModuleId::Kernel),
                LogLevel::Skip,
                "mitigations=off already in GRUB_CMDLINE_LINUX_DEFAULT",
            );
        }

        if changed {
            if !ctx.runner.is_installed("update-grub") {
                ctx.emit_warn(
                    ModuleId::Kernel,
                    "update-grub not found — bootloader config not regenerated",
                );
                return Err(ModuleError::MissingCommand("update-grub".to_string()).into());
            }
            ctx.emit_step(Some(ModuleId::Kernel), "Running update-grub");
            run_update_grub(ctx)?;
            ctx.emit_log(
                Some(ModuleId::Kernel),
                LogLevel::Ok,
                "update-grub complete (reboot to apply)",
            );
            ctx.add_note(
                NoteKind::Action,
                ModuleId::Kernel,
                "reboot required",
                "Reboot when convenient to apply the changed kernel boot parameters.",
            );
        }

        ctx.reconciler.accept(
            ModuleId::Kernel,
            KERNEL_KEY,
            None,
            desired,
            desired,
            changed,
        )?;
        ctx.inventory.kernel.managed = true;
        if !want {
            ctx.inventory.kernel.mitigations_off_added = false;
        }
        Ok(ctx.outcome_since(ModuleId::Kernel, note_start))
    }

    fn verify(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        verify_kernel(ctx)
    }

    fn inspect_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        let grub_path = ctx.grub_defaults_path();
        if !grub_path.is_file() {
            return Ok(());
        }
        if ctx.inventory.kernel.mitigations_off_added {
            let _ = inspect_kernel_remove(ctx)?;
        }
        if ctx.flags.purge && grub_backup_path(&grub_path).is_file() {
            ctx.reconciler.report(
                ModuleId::Kernel,
                "kernel.grub_backup",
                None,
                crate::reconcile::ResourceState::Pending,
                "absent",
                "present",
                "pending purge",
                false,
            );
        }
        Ok(())
    }

    fn plan_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        let grub_path = ctx.grub_defaults_path();
        if grub_path.is_file() && ctx.inventory.kernel.mitigations_off_added {
            let content = fs::read_to_string(&grub_path).map_err(|source| ModuleError::Io {
                path: grub_path.clone(),
                source,
            })?;
            if grub_cmdline_has(&content, MITIGATIONS_TOKEN) {
                lines.push(
                    "- Remove mitigations=off from GRUB_CMDLINE_LINUX_DEFAULT and run update-grub (reboot required)"
                        .to_string(),
                );
            }
        }
        let backup = grub_backup_path(&grub_path);
        if ctx.flags.purge && backup.is_file() {
            lines.push(format!("- Purge backup: {}", backup.display()));
        }
        if lines.is_empty() {
            lines.push("No tracked kernel boot parameter changes to remove".to_string());
        }
        Ok(lines)
    }

    fn remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        let grub_path = ctx.grub_defaults_path();
        if !grub_path.is_file() {
            ctx.emit_warn(
                ModuleId::Kernel,
                format!(
                    "{} not found — clearing tracked kernel state",
                    grub_path.display()
                ),
            );
            if ctx.flags.purge {
                let _ = remove_grub_backup(ctx, &grub_path)?;
            }
            ctx.reconciler.remove_baseline(KERNEL_KEY)?;
            ctx.inventory.kernel.managed = false;
            ctx.inventory.kernel.mitigations_off_added = false;
            return Ok(ctx.outcome_since(ModuleId::Kernel, note_start));
        }

        if ctx.inventory.kernel.mitigations_off_added {
            let (action, desired, observed) = inspect_kernel_remove(ctx)?;
            if action == ReconcileAction::Drift {
                return Ok(ModuleOutcome::Drift);
            }
            if action == ReconcileAction::Apply {
                let content = fs::read_to_string(&grub_path).map_err(|source| ModuleError::Io {
                    path: grub_path.clone(),
                    source,
                })?;
                if grub_cmdline_has(&content, MITIGATIONS_TOKEN) {
                    if !ctx.runner.is_installed("update-grub") {
                        ctx.emit_warn(
                            ModuleId::Kernel,
                            "update-grub not found — bootloader config not regenerated",
                        );
                        return Err(ModuleError::MissingCommand("update-grub".to_string()).into());
                    }
                    ctx.reconciler.begin(KERNEL_KEY, desired, observed)?;
                    ctx.emit_step(
                        Some(ModuleId::Kernel),
                        "Removing mitigations=off from GRUB_CMDLINE_LINUX_DEFAULT",
                    );
                    let updated = grub_cmdline_remove(&content, MITIGATIONS_TOKEN)?;
                    write_atomic_file(&grub_path, updated.as_bytes(), 0o644).map_err(|source| {
                        ModuleError::Io {
                            path: grub_path.clone(),
                            source,
                        }
                    })?;
                    ctx.emit_step(Some(ModuleId::Kernel), "Running update-grub");
                    run_update_grub(ctx)?;
                    ctx.record_removed(
                        ModuleId::Kernel,
                        MITIGATIONS_TOKEN,
                        Some("removed from GRUB_CMDLINE_LINUX_DEFAULT"),
                    );
                    ctx.add_note(
                        NoteKind::Action,
                        ModuleId::Kernel,
                        "reboot required",
                        "Reboot when convenient to apply the changed kernel boot parameters.",
                    );
                }
            }
        }

        if ctx.flags.purge {
            let _ = remove_grub_backup(ctx, &grub_path)?;
        }

        ctx.reconciler.remove_baseline(KERNEL_KEY)?;
        ctx.inventory.kernel.managed = false;
        ctx.inventory.kernel.mitigations_off_added = false;
        Ok(ctx.outcome_since(ModuleId::Kernel, note_start))
    }

    fn verify_absent(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        if !ctx.inventory.kernel.mitigations_off_added {
            return Ok(true);
        }
        let grub_path = ctx.grub_defaults_path();
        if !grub_path.is_file() {
            return Ok(true);
        }
        let content = fs::read_to_string(&grub_path).map_err(|source| ModuleError::Io {
            path: grub_path.clone(),
            source,
        })?;
        if grub_cmdline_has(&content, MITIGATIONS_TOKEN) {
            ctx.emit_log(
                Some(ModuleId::Kernel),
                LogLevel::Fail,
                "mitigations=off is still present in GRUB_CMDLINE_LINUX_DEFAULT",
            );
            return Ok(false);
        }
        ctx.emit_log(
            Some(ModuleId::Kernel),
            LogLevel::Ok,
            "mitigations=off removed from GRUB_CMDLINE_LINUX_DEFAULT",
        );
        Ok(true)
    }
}

fn grub_backup_path(grub_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.vm-init.bak", grub_path.display()))
}

fn inspect_kernel(
    ctx: &mut ModuleCtx<'_>,
) -> Result<(ReconcileAction, &'static str, &'static str)> {
    let grub_path = ctx.grub_defaults_path();
    let want = ctx.config.kernel.mitigations_off;
    let desired = if want { "true" } else { "false" };
    let grub_content = fs::read_to_string(&grub_path).ok();
    let has = grub_content
        .as_deref()
        .is_some_and(|content| grub_cmdline_has(content, MITIGATIONS_TOKEN));
    let observed = if has { "true" } else { "false" };
    let status_cleared = ctx
        .state
        .get("module.kernel.status")
        .is_some_and(|status| status == "removed" || status == "skipped");
    let legacy = !status_cleared
        && (ctx.is_legacy(ModuleId::Kernel) || grub_backup_path(&grub_path).is_file());
    let details = if desired != observed {
        build_kernel_drift_details(grub_content.as_deref(), want, has)
    } else {
        DriftDetails::default()
    };
    let action = ctx.reconciler.decide_with_details(
        ModuleId::Kernel,
        KERNEL_KEY,
        None,
        desired,
        observed,
        legacy,
        details,
    )?;
    Ok((action, desired, observed))
}

fn inspect_kernel_remove(
    ctx: &mut ModuleCtx<'_>,
) -> Result<(ReconcileAction, &'static str, &'static str)> {
    let grub_path = ctx.grub_defaults_path();
    let content = fs::read_to_string(&grub_path).map_err(|source| ModuleError::Io {
        path: grub_path.clone(),
        source,
    })?;
    let desired = "false";
    let has = grub_cmdline_has(&content, MITIGATIONS_TOKEN);
    let observed = if has { "true" } else { "false" };
    let saved_missing = ctx.reconciler.load_baseline(KERNEL_KEY)?.is_none();
    let details = if desired != observed {
        build_kernel_drift_details(Some(&content), false, has)
    } else {
        DriftDetails::default()
    };
    let action = ctx.reconciler.decide_removal_with_details(
        ModuleId::Kernel,
        KERNEL_KEY,
        None,
        desired,
        observed,
        saved_missing,
        details,
    )?;
    Ok((action, desired, observed))
}

fn build_kernel_drift_details(
    grub_content: Option<&str>,
    want_mitigations: bool,
    has_mitigations: bool,
) -> DriftDetails {
    let expected_state = if want_mitigations {
        "enabled (mitigations=off)"
    } else {
        "disabled"
    };
    let observed_state = if has_mitigations {
        "enabled (mitigations=off)"
    } else {
        "disabled"
    };
    let observed_line = grub_content
        .and_then(extract_grub_cmdline_line)
        .unwrap_or_else(|| "(absent)".to_string());
    let expected_line = match grub_content {
        Some(content) => {
            let updated = if want_mitigations && !has_mitigations {
                grub_cmdline_add(content, MITIGATIONS_TOKEN).ok()
            } else if !want_mitigations && has_mitigations {
                grub_cmdline_remove(content, MITIGATIONS_TOKEN).ok()
            } else {
                Some(content.to_string())
            };
            updated
                .as_deref()
                .and_then(extract_grub_cmdline_line)
                .unwrap_or_else(|| {
                    if want_mitigations {
                        format!("{GRUB_VAR}\"{MITIGATIONS_TOKEN}\"")
                    } else {
                        "(without mitigations=off)".to_string()
                    }
                })
        }
        None if want_mitigations => format!("{GRUB_VAR}\"{MITIGATIONS_TOKEN}\""),
        None => "(absent)".to_string(),
    };
    DriftDetails {
        fields: vec![
            DriftField {
                name: "mitigations_off".to_string(),
                expected: expected_state.to_string(),
                observed: observed_state.to_string(),
            },
            DriftField {
                name: "GRUB_CMDLINE_LINUX_DEFAULT".to_string(),
                expected: expected_line,
                observed: observed_line,
            },
        ],
        files: Vec::new(),
        notes: Vec::new(),
    }
}

fn extract_grub_cmdline_line(content: &str) -> Option<String> {
    content
        .lines()
        .map(str::trim_start)
        .find(|line| line.starts_with(GRUB_VAR))
        .map(|line| line.trim_end_matches('\r').to_string())
}

fn remove_grub_backup(ctx: &mut ModuleCtx<'_>, grub_path: &Path) -> Result<bool> {
    let backup = grub_backup_path(grub_path);
    match fs::remove_file(&backup) {
        Ok(()) => {
            ctx.record_removed(ModuleId::Kernel, "grub.vm-init.bak", Some("purged"));
            Ok(true)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(source) => Err(ModuleError::Io {
            path: backup,
            source,
        }
        .into()),
    }
}

fn backup_grub_once(ctx: &ModuleCtx<'_>, grub_path: &Path) -> Result<()> {
    let backup = grub_backup_path(grub_path);
    if backup.exists() {
        return Ok(());
    }
    let meta = fs::metadata(grub_path).map_err(|source| ModuleError::Io {
        path: grub_path.to_path_buf(),
        source,
    })?;
    fs::copy(grub_path, &backup).map_err(|source| ModuleError::Io {
        path: backup.clone(),
        source,
    })?;
    fs::set_permissions(&backup, meta.permissions()).map_err(|source| ModuleError::Io {
        path: backup.clone(),
        source,
    })?;
    ctx.emit_log(
        Some(ModuleId::Kernel),
        LogLevel::Info,
        format!("Backed up {} → {}", grub_path.display(), backup.display()),
    );
    Ok(())
}

fn run_update_grub(ctx: &ModuleCtx<'_>) -> Result<()> {
    let out = ctx.runner.run_quiet("update-grub", &[])?;
    if !out.success() {
        return Err(ModuleError::CommandFailed {
            command: "update-grub".to_string(),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }
    Ok(())
}

fn verify_kernel(ctx: &mut ModuleCtx<'_>) -> Result<bool> {
    if ctx.reconciler.is_accepted_drift(KERNEL_KEY) {
        ctx.emit_log(
            Some(ModuleId::Kernel),
            LogLevel::Ok,
            "kernel configuration matches accepted local drift",
        );
        return Ok(true);
    }
    let grub_path = ctx.grub_defaults_path();
    if !grub_path.is_file() {
        ctx.emit_log(
            Some(ModuleId::Kernel),
            LogLevel::Skip,
            format!("{} not found", grub_path.display()),
        );
        return Ok(true);
    }

    let content = fs::read_to_string(&grub_path).map_err(|source| ModuleError::Io {
        path: grub_path.clone(),
        source,
    })?;
    let want = ctx.config.kernel.mitigations_off;
    let configured = grub_cmdline_has(&content, MITIGATIONS_TOKEN);

    if configured != want {
        ctx.emit_log(
            Some(ModuleId::Kernel),
            LogLevel::Fail,
            format!(
                "GRUB_CMDLINE_LINUX_DEFAULT disagrees with config (mitigations_off: want {want}, found {configured})"
            ),
        );
        return Ok(false);
    }
    ctx.emit_log(
        Some(ModuleId::Kernel),
        LogLevel::Ok,
        format!("grub cmdline matches config (mitigations_off: {want})"),
    );

    let cmdline_path = ctx.proc_cmdline_path();
    let Ok(cmdline) = fs::read_to_string(&cmdline_path) else {
        ctx.emit_log(
            Some(ModuleId::Kernel),
            LogLevel::Skip,
            format!(
                "{} unreadable — running kernel not checked",
                cmdline_path.display()
            ),
        );
        return Ok(true);
    };
    let running = cmdline
        .split_whitespace()
        .any(|tok| tok == MITIGATIONS_TOKEN);
    if running != configured {
        ctx.emit_log(
            Some(ModuleId::Kernel),
            LogLevel::Info,
            "Running kernel does not match grub yet — reboot pending",
        );
        ctx.add_note(
            NoteKind::Action,
            ModuleId::Kernel,
            "reboot required",
            "Reboot when convenient to apply the configured kernel boot parameters, then run status.",
        );
        return Ok(true);
    }

    ctx.emit_log(
        Some(ModuleId::Kernel),
        LogLevel::Ok,
        format!("running kernel matches (mitigations=off: {running})"),
    );
    Ok(true)
}

fn grub_cmdline_value(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix(GRUB_VAR) {
            let unquoted = strip_outer_quotes(rest);
            return Some(unquoted.to_string());
        }
    }
    None
}

fn strip_outer_quotes(value: &str) -> &str {
    let trimmed = value.trim_end_matches('\r');
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return inner;
    }
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        return inner;
    }
    trimmed
}

fn grub_cmdline_has(content: &str, needle: &str) -> bool {
    grub_cmdline_value(content).is_some_and(|val| val.split_whitespace().any(|tok| tok == needle))
}

fn grub_cmdline_add(content: &str, param: &str) -> Result<String> {
    let current = grub_cmdline_value(content).unwrap_or_default();
    let new_value = if current.is_empty() {
        param.to_string()
    } else {
        format!("{current} {param}")
    };
    grub_cmdline_set(content, &new_value)
}

fn grub_cmdline_remove(content: &str, param: &str) -> Result<String> {
    let Some(current) = grub_cmdline_value(content) else {
        return Ok(content.to_string());
    };
    let tokens: Vec<&str> = current
        .split_whitespace()
        .filter(|tok| *tok != param)
        .collect();
    let new_value = tokens.join(" ");
    grub_cmdline_set(content, &new_value)
}

fn grub_cmdline_set(content: &str, new_value: &str) -> Result<String> {
    if new_value.contains('"') {
        return Err(ModuleError::InvalidGrubValue(format!(
            "kernel cmdline value must not contain double quotes: {new_value}"
        ))
        .into());
    }

    let mut replaced = false;
    let mut output = String::with_capacity(content.len() + new_value.len() + 32);
    for line in content.lines() {
        if !replaced && line.trim_start().starts_with(GRUB_VAR) {
            output.push_str(GRUB_VAR);
            output.push('"');
            output.push_str(new_value);
            output.push('"');
            output.push('\n');
            replaced = true;
        } else {
            output.push_str(line);
            output.push('\n');
        }
    }
    if !replaced {
        output.push_str(GRUB_VAR);
        output.push('"');
        output.push_str(new_value);
        output.push('"');
        output.push('\n');
    }
    Ok(output)
}
