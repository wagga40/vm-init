use std::collections::BTreeMap;
use std::fs;

use anyhow::Result;

use crate::config::ModuleId;
use crate::events::LogLevel;
use crate::modules::{require_commands, Module, ModuleCtx, ModuleError, ModuleOutcome};
use crate::reconcile::CmdOutput;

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

    fn inspect(&self, _ctx: &mut ModuleCtx<'_>) -> Result<()> {
        Ok(())
    }

    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let list = if ctx.config.python.tools.is_empty() {
            "<none>".to_string()
        } else {
            ctx.config.python.tools.join(",")
        };
        Ok(vec![format!("Would install/upgrade pipx tools: {list}")])
    }

    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        require_commands(ctx, ModuleId::Python, &["pipx"])?;

        ctx.emit_step(Some(ModuleId::Python), "Setting up pipx environment");
        let pipx_dir = ctx.system_path(PIPX_HOME);
        fs::create_dir_all(&pipx_dir).map_err(|source| ModuleError::Io {
            path: pipx_dir,
            source,
        })?;

        let tools = &ctx.config.python.tools;
        if tools.is_empty() {
            ctx.emit_log(
                Some(ModuleId::Python),
                LogLevel::Skip,
                "No Python tools configured",
            );
            return Ok(ModuleOutcome::Ok);
        }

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

        Ok(ctx.outcome_since(ModuleId::Python, note_start))
    }

    fn verify(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        let tools = &ctx.config.python.tools;
        if tools.is_empty() {
            ctx.emit_log(
                Some(ModuleId::Python),
                LogLevel::Skip,
                "No Python tools configured",
            );
            return Ok(true);
        }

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
            return Ok(false);
        }

        ctx.emit_log(
            Some(ModuleId::Python),
            LogLevel::Ok,
            format!("{present} pipx tool(s) on PATH"),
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

fn query_pipx_versions(ctx: &ModuleCtx<'_>) -> BTreeMap<String, String> {
    let args = pipx_env_args(&["list", "--short"]);
    match ctx.runner.probe("env", &args) {
        Ok(out) if out.success() => parse_pipx_short(&out.stdout),
        _ => BTreeMap::new(),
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
