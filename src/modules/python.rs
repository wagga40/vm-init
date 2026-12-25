use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::Result;

use crate::config::ModuleId;
use crate::events::LogLevel;
use crate::modules::{require_commands, Module, ModuleCtx, ModuleError, ModuleOutcome};
use crate::reconcile::{CmdOutput, ResourceState};

const PIPX_HOME: &str = "/opt/pipx";
const PIPX_BIN_DIR: &str = "/usr/local/bin";

pub struct PythonModule;

impl Module for PythonModule {
    fn id(&self) -> ModuleId {
        ModuleId::Python
    }

    fn description(&self) -> &'static str {
        "Install and upgrade Python CLI tools via pipx in /opt/pipx"
    }

    fn inspect(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        let configured = configured_tools(ctx);
        inspect_dropped_tools(ctx, &configured);
        Ok(())
    }

    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let list = if ctx.config.python.tools.is_empty() {
            "<none>".to_string()
        } else {
            ctx.config.python.tools.join(",")
        };
        let mut lines = vec![format!("Would install/upgrade pipx tools: {list}")];
        let configured = configured_tools(ctx);
        lines.extend(dropped_plan_lines(ctx, &configured));
        Ok(lines)
    }

    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        let tools = &ctx.config.python.tools;
        let configured = configured_tools(ctx);
        let dropped = dropped_tools(ctx, &configured);

        if tools.is_empty() && dropped.is_empty() {
            ctx.emit_log(
                Some(ModuleId::Python),
                LogLevel::Skip,
                "No Python tools configured",
            );
            return Ok(ModuleOutcome::Ok);
        }

        require_commands(ctx, ModuleId::Python, &["pipx"])?;

        if !tools.is_empty() {
            ctx.emit_step(Some(ModuleId::Python), "Setting up pipx environment");
            let pipx_dir = ctx.system_path(PIPX_HOME);
            fs::create_dir_all(&pipx_dir).map_err(|source| ModuleError::Io {
                path: pipx_dir,
                source,
            })?;

            let pre_versions = query_pipx_versions(ctx);

            for tool in tools {
                if tool.is_empty() {
                    continue;
                }
                if ctx.flags.should_force() {
                    ctx.emit_step(Some(ModuleId::Python), format!("Reinstalling {tool}"));
                    if pre_versions.contains_key(tool) {
                        let out = run_pipx_quiet(ctx, &["reinstall", tool])?;
                        if !out.success() {
                            ensure_pipx_install(ctx, tool)?;
                        }
                    } else {
                        ensure_pipx_install(ctx, tool)?;
                    }
                } else if ctx.flags.should_upgrade() {
                    ctx.emit_step(
                        Some(ModuleId::Python),
                        format!("Installing/upgrading {tool}"),
                    );
                    if pre_versions.contains_key(tool) {
                        let out = run_pipx_quiet(ctx, &["upgrade", tool])?;
                        if !out.success() {
                            ensure_pipx_install(ctx, tool)?;
                        }
                    } else {
                        ensure_pipx_install(ctx, tool)?;
                    }
                } else if !pre_versions.contains_key(tool) {
                    ctx.emit_step(Some(ModuleId::Python), format!("Installing {tool}"));
                    ensure_pipx_install(ctx, tool)?;
                }
            }

            let post_versions = query_pipx_versions(ctx);
            for tool in tools {
                if tool.is_empty() {
                    continue;
                }
                let pre = pre_versions.get(tool).map(String::as_str);
                let post = post_versions.get(tool).map(String::as_str);
                if post.is_some() {
                    ctx.inventory.python.tools.insert(tool.clone());
                    ctx.inventory.python.managed = true;
                }
                match (pre, post) {
                    (None, Some(post_ver)) => {
                        let ver = format!("v{post_ver}");
                        ctx.record_installed(ModuleId::Python, tool, Some(&ver));
                    }
                    (Some(pre_ver), Some(post_ver)) if pre_ver != post_ver => {
                        let old = format!("v{pre_ver}");
                        let new = format!("v{post_ver}");
                        ctx.record_upgraded(ModuleId::Python, tool, Some(&old), Some(&new));
                    }
                    (Some(pre_ver), _) => {
                        let ver = format!("v{pre_ver}");
                        ctx.record_current(ModuleId::Python, tool, Some(&ver));
                    }
                    (None, None) => {}
                }
            }
        }

        if !dropped.is_empty() {
            let pipx_versions = query_pipx_versions_opt(ctx);
            for tool in &dropped {
                uninstall_pipx_tool(ctx, tool, &pipx_versions)?;
            }
            ctx.inventory.python.managed = !ctx.inventory.python.tools.is_empty();
        }

        Ok(ctx.outcome_since(ModuleId::Python, note_start))
    }

    fn verify(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        let tools = &ctx.config.python.tools;
        let configured = configured_tools(ctx);
        let stale = stale_tools(ctx, &configured);

        let mut present = 0usize;
        let mut missing = Vec::new();
        for tool in tools {
            if tool.is_empty() {
                continue;
            }
            if ctx.runner.is_installed(tool) {
                present += 1;
            } else {
                missing.push(tool.as_str());
            }
        }

        let mut ok = true;
        if !missing.is_empty() {
            ctx.emit_log(
                Some(ModuleId::Python),
                LogLevel::Fail,
                format!(
                    "{} pipx tool(s) not on PATH: {}",
                    missing.len(),
                    missing.join(" ")
                ),
            );
            ok = false;
        }
        if !stale.is_empty() {
            ctx.emit_log(
                Some(ModuleId::Python),
                LogLevel::Fail,
                format!(
                    "{} dropped pipx tool(s) still present: {}",
                    stale.len(),
                    stale.join(" ")
                ),
            );
            ok = false;
        }
        if !ok {
            return Ok(false);
        }

        if tools.is_empty() {
            ctx.emit_log(
                Some(ModuleId::Python),
                LogLevel::Skip,
                "No Python tools configured",
            );
            return Ok(true);
        }

        ctx.emit_log(
            Some(ModuleId::Python),
            LogLevel::Ok,
            format!("{present} pipx tool(s) on PATH"),
        );
        Ok(true)
    }

    fn inspect_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        let configured = BTreeSet::new();
        inspect_dropped_tools(ctx, &configured);
        Ok(())
    }

    fn plan_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let configured = BTreeSet::new();
        let mut lines = dropped_plan_lines(ctx, &configured);
        let pipx_dir = ctx.system_path(PIPX_HOME);
        if fs::symlink_metadata(&pipx_dir).is_ok()
            && (ctx.flags.purge || opt_pipx_venvs_empty(&pipx_dir))
        {
            lines.push(format!("- Remove {PIPX_HOME}"));
        }
        if lines.is_empty() {
            lines.push("No tracked pipx tools to remove".to_string());
        }
        Ok(lines)
    }

    fn remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        let tools: Vec<String> = ctx.inventory.python.tools.iter().cloned().collect();
        if ctx.runner.is_installed("pipx") {
            let pipx_versions = query_pipx_versions_opt(ctx);
            for tool in &tools {
                uninstall_pipx_tool(ctx, tool, &pipx_versions)?;
            }
        } else if !tools.is_empty() {
            ctx.emit_warn(
                ModuleId::Python,
                format!(
                    "pipx is not installed; could not uninstall tracked tool(s): {}",
                    tools.join(" ")
                ),
            );
        }

        remove_pipx_dir_if_eligible(ctx)?;
        ctx.inventory.python.tools.clear();
        ctx.inventory.python.managed = false;
        Ok(ctx.outcome_since(ModuleId::Python, note_start))
    }

    fn verify_absent(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        let configured = BTreeSet::new();
        let stale = stale_tools(ctx, &configured);
        if !stale.is_empty() {
            ctx.emit_log(
                Some(ModuleId::Python),
                LogLevel::Fail,
                format!(
                    "{} tracked pipx tool(s) still present: {}",
                    stale.len(),
                    stale.join(" ")
                ),
            );
            return Ok(false);
        }
        ctx.emit_log(
            Some(ModuleId::Python),
            LogLevel::Ok,
            "All tracked pipx tools absent",
        );
        Ok(true)
    }
}

fn pipx_env_args<'a>(extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = Vec::with_capacity(extra.len() + 3);
    args.push(const_pipx_home());
    args.push(const_pipx_bin_dir());
    args.push("pipx");
    args.extend_from_slice(extra);
    args
}

const fn const_pipx_home() -> &'static str {
    "PIPX_HOME=/opt/pipx"
}

const fn const_pipx_bin_dir() -> &'static str {
    "PIPX_BIN_DIR=/usr/local/bin"
}

fn query_pipx_versions_opt(ctx: &ModuleCtx<'_>) -> Option<BTreeMap<String, String>> {
    if !ctx.runner.is_installed("pipx") {
        return None;
    }
    let args = pipx_env_args(&["list", "--short"]);
    match ctx.runner.probe("env", &args) {
        Ok(out) if out.success() => Some(parse_pipx_short(&out.stdout)),
        _ => None,
    }
}

fn query_pipx_versions(ctx: &ModuleCtx<'_>) -> BTreeMap<String, String> {
    query_pipx_versions_opt(ctx).unwrap_or_default()
}

fn configured_tools(ctx: &ModuleCtx<'_>) -> BTreeSet<String> {
    ctx.config
        .python
        .tools
        .iter()
        .filter(|t| !t.is_empty())
        .cloned()
        .collect()
}

fn dropped_tools(ctx: &ModuleCtx<'_>, configured: &BTreeSet<String>) -> Vec<String> {
    ctx.inventory
        .python
        .tools
        .difference(configured)
        .cloned()
        .collect()
}

fn tool_still_present(
    ctx: &ModuleCtx<'_>,
    tool: &str,
    pipx_versions: &Option<BTreeMap<String, String>>,
) -> bool {
    pipx_versions
        .as_ref()
        .is_some_and(|map| map.contains_key(tool))
        || fs::symlink_metadata(ctx.system_path(PIPX_BIN_DIR).join(tool)).is_ok()
}

fn stale_tools(ctx: &ModuleCtx<'_>, configured: &BTreeSet<String>) -> Vec<String> {
    let dropped = dropped_tools(ctx, configured);
    if dropped.is_empty() {
        return Vec::new();
    }
    let pipx_versions = query_pipx_versions_opt(ctx);
    dropped
        .into_iter()
        .filter(|tool| tool_still_present(ctx, tool, &pipx_versions))
        .collect()
}

fn inspect_dropped_tools(ctx: &mut ModuleCtx<'_>, configured: &BTreeSet<String>) {
    for tool in stale_tools(ctx, configured) {
        ctx.reconciler.report(
            ModuleId::Python,
            &format!("python.tool.{tool}"),
            None,
            ResourceState::Pending,
            "absent",
            "present",
            "pending removal",
            false,
        );
    }
}

fn dropped_plan_lines(ctx: &ModuleCtx<'_>, configured: &BTreeSet<String>) -> Vec<String> {
    let verb = if ctx.flags.purge { "Purge" } else { "Remove" };
    dropped_tools(ctx, configured)
        .into_iter()
        .map(|tool| format!("- {verb} pipx tool: {tool}"))
        .collect()
}

fn uninstall_pipx_tool(
    ctx: &mut ModuleCtx<'_>,
    tool: &str,
    pipx_versions: &Option<BTreeMap<String, String>>,
) -> Result<()> {
    let absent_in_pipx = pipx_versions
        .as_ref()
        .is_some_and(|map| !map.contains_key(tool));
    let bin_exists = fs::symlink_metadata(ctx.system_path(PIPX_BIN_DIR).join(tool)).is_ok();
    if absent_in_pipx && !bin_exists && !ctx.runner.is_installed(tool) {
        ctx.inventory.python.tools.remove(tool);
        return Ok(());
    }

    let out = run_pipx_quiet(ctx, &["uninstall", tool])?;
    if !out.success() {
        return Err(ModuleError::CommandFailed {
            command: format!(
                "PIPX_HOME={PIPX_HOME} PIPX_BIN_DIR={PIPX_BIN_DIR} pipx uninstall {tool}"
            ),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }
    ctx.inventory.python.tools.remove(tool);
    ctx.record_removed(ModuleId::Python, tool, None);
    Ok(())
}

fn opt_pipx_venvs_empty(pipx_dir: &Path) -> bool {
    match fs::read_dir(pipx_dir.join("venvs")) {
        Ok(mut entries) => entries.next().is_none(),
        Err(err) if err.kind() == ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

fn remove_pipx_dir_if_eligible(ctx: &ModuleCtx<'_>) -> Result<()> {
    let pipx_dir = ctx.system_path(PIPX_HOME);
    if !ctx.flags.purge && !opt_pipx_venvs_empty(&pipx_dir) {
        return Ok(());
    }
    match fs::remove_dir_all(&pipx_dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(source) => Err(ModuleError::Io {
            path: pipx_dir,
            source,
        }
        .into()),
    }
}

fn parse_pipx_short(output: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(tool), Some(ver)) = (parts.next(), parts.next()) {
            map.insert(tool.to_string(), ver.to_string());
        }
    }
    map
}

fn run_pipx_quiet(ctx: &ModuleCtx<'_>, pipx_args: &[&str]) -> Result<CmdOutput> {
    let args = pipx_env_args(pipx_args);
    Ok(ctx.runner.run_quiet("env", &args)?)
}

fn ensure_pipx_install(ctx: &ModuleCtx<'_>, tool: &str) -> Result<()> {
    let out = run_pipx_quiet(ctx, &["install", tool])?;
    if !out.success() {
        return Err(ModuleError::CommandFailed {
            command: format!(
                "PIPX_HOME={PIPX_HOME} PIPX_BIN_DIR={PIPX_BIN_DIR} pipx install {tool}"
            ),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }
    Ok(())
}
