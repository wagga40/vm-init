use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::str::FromStr;

use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{validate_forge_url, ModuleId};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const VALID_FEATURES: [&str; 4] = ["shell", "docker", "python", "tools"];

const ACTION_HELP: [(&str, &str); 12] = [
    (
        "run --run apply --apply -a",
        "Apply saved settings; guide configuration on first run",
    ),
    (
        "plan --plan -p --dry-run",
        "Preview without changing the machine",
    ),
    (
        "status --status -s --verify",
        "Verify selected features and configuration",
    ),
    ("update --update -u", "Update vm-init itself"),
    ("repair --repair -r", "Recover dns, or retry failed work"),
    (
        "confirm-firewall --confirm-firewall -F",
        "Confirm firewall changes from a new SSH session",
    ),
    ("list-modules --list-modules -l", "List configured modules"),
    (
        "write-default-config --write-default-config -w",
        "Export defaults to ./vm-init.yml",
    ),
    ("help --help -h", "Show help"),
    ("version --version -V", "Show version"),
    ("setup --setup -S", "Reopen guided configuration (optional)"),
    (
        "prepare --prepare -P",
        "Prepare configuration tools only (optional)",
    ),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepairTarget {
    Dns,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateAction {
    Upgrade,
    Check,
    Rollback,
    FromFile(PathBuf),
    FromRepo(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Apply,
    Plan,
    Status,
    Setup,
    Update(UpdateAction),
    Repair(RepairTarget),
    ConfirmFirewall,
    ListModules,
    WriteDefaultConfig,
    Prepare,
    Help { repair_dns: bool },
    Version,
    InternalWriteUserFile(PathBuf),
    InternalUfwRollback(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProgressMode {
    Auto,
    Plain,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    Midnight,
    Catppuccin,
    Nord,
    Ansi,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliArgs {
    pub action: Action,
    pub setup: bool,
    pub config_path: Option<PathBuf>,
    pub users: Vec<String>,
    pub all_users: bool,
    pub features: Vec<String>,
    pub yes: bool,
    pub json: bool,
    pub only: Vec<ModuleId>,
    pub skip: Vec<ModuleId>,
    pub fail_fast: bool,
    pub force: bool,
    pub restore_config: bool,
    pub accept_drift: bool,
    pub purge: bool,
    pub no_upgrade: bool,
    pub progress: ProgressMode,
    pub verbose: bool,
    pub no_log: bool,
    pub log_file: Option<PathBuf>,
    pub with_fallback: bool,
    pub iface: Option<String>,
    pub fallback: Option<String>,
    pub forge_url: Option<String>,
    pub theme: Option<ThemeChoice>,
    pub no_mouse: bool,
}

#[derive(Debug, Error)]
pub enum CliError {
    #[error("{0}")]
    Parse(String),
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Conflict(String),
    #[error("Unknown module: '{0}'")]
    UnknownModule(String),
}

#[derive(Debug, Parser)]
#[command(
    name = "vm-init",
    disable_help_flag = true,
    disable_version_flag = true
)]
struct RawCli {
    // Action flag aliases (matching v1 modules/_cli.sh)
    #[arg(long = "run", alias = "apply", short = 'a')]
    act_apply: bool,
    #[arg(long = "plan", alias = "dry-run", short = 'p')]
    act_plan: bool,
    #[arg(long = "status", alias = "verify", short = 's')]
    act_status: bool,
    #[arg(long = "setup", short = 'S')]
    act_setup: bool,
    #[arg(long = "update", short = 'u')]
    act_update: bool,
    #[arg(long = "repair", short = 'r')]
    act_repair: bool,
    #[arg(long = "confirm-firewall", short = 'F')]
    act_firewall: bool,
    #[arg(long = "list-modules", short = 'l')]
    act_list: bool,
    #[arg(long = "write-default-config", short = 'w')]
    act_write: bool,
    #[arg(long = "prepare", short = 'P')]
    act_prepare: bool,
    #[arg(long = "help", short = 'h')]
    act_help: bool,
    #[arg(long = "version", short = 'V')]
    act_version: bool,

    // Hidden internal re-exec helpers
    #[arg(long = "internal-write-user-file", hide = true)]
    internal_write_user_file: Option<PathBuf>,
    #[arg(long = "internal-ufw-rollback", hide = true)]
    internal_ufw_rollback: Option<PathBuf>,

    // Update flags
    #[arg(long = "check")]
    check: bool,
    #[arg(long = "rollback")]
    rollback: bool,
    #[arg(long = "from-file")]
    from_file: Option<PathBuf>,
    #[arg(long = "from-repo")]
    from_repo: Option<PathBuf>,

    // Selection & UI options
    #[arg(long = "config", short = 'c')]
    config_path: Option<PathBuf>,
    #[arg(long = "user", short = 'U', value_delimiter = ',')]
    users: Vec<String>,
    #[arg(long = "all-users")]
    all_users: bool,
    #[arg(long = "features")]
    features: Option<String>,
    #[arg(long = "yes", short = 'y')]
    yes: bool,
    #[arg(long = "json")]
    json: bool,
    #[arg(long = "only", value_delimiter = ',')]
    only: Vec<String>,
    #[arg(long = "skip", value_delimiter = ',')]
    skip: Vec<String>,
    #[arg(long = "forge-url")]
    forge_url: Option<String>,
    #[arg(long = "theme", value_enum)]
    theme: Option<ThemeChoice>,
    #[arg(long = "no-mouse")]
    no_mouse: bool,

    // Execution & logging options
    #[arg(long = "fail-fast")]
    fail_fast: bool,
    #[arg(long = "force", short = 'f')]
    force: bool,
    #[arg(long = "restore-config")]
    restore_config: bool,
    #[arg(long = "accept-drift")]
    accept_drift: bool,
    #[arg(long = "purge")]
    purge: bool,
    #[arg(long = "no-upgrade")]
    no_upgrade: bool,
    #[arg(long = "progress", value_enum, default_value_t = ProgressMode::Auto)]
    progress: ProgressMode,
    #[arg(long = "verbose", short = 'v')]
    verbose: bool,
    #[arg(long = "no-log")]
    no_log: bool,
    #[arg(long = "log-file")]
    log_file: Option<PathBuf>,

    // DNS recovery flags
    #[arg(long = "with-fallback")]
    with_fallback: bool,
    #[arg(long = "iface")]
    iface: Option<String>,
    #[arg(long = "fallback")]
    fallback: Option<String>,

    // Positional command words (e.g. `plan`, `repair`, `dns`)
    #[arg(value_name = "COMMAND")]
    positionals: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectedCommand {
    Apply,
    Plan,
    Status,
    Setup,
    Update,
    Repair,
    Firewall,
    List,
    Write,
    Prepare,
}

fn select_command(
    current: &mut Option<SelectedCommand>,
    setup: &mut bool,
    next: SelectedCommand,
) -> Result<(), CliError> {
    if (*current == Some(SelectedCommand::Setup) && next == SelectedCommand::Plan)
        || (*current == Some(SelectedCommand::Plan) && next == SelectedCommand::Setup)
    {
        *setup = true;
        *current = Some(SelectedCommand::Plan);
        return Ok(());
    }
    if let Some(existing) = *current {
        if existing != next {
            return Err(CliError::Conflict(
                "Execution modes are mutually exclusive; choose one command.".to_string(),
            ));
        }
    }
    *current = Some(next);
    if next == SelectedCommand::Setup {
        *setup = true;
    }
    Ok(())
}

fn parse_module_list(raw: Vec<String>) -> Result<Vec<ModuleId>, CliError> {
    let mut modules = Vec::new();
    for item in raw {
        if item.is_empty() {
            continue;
        }
        let module =
            ModuleId::from_str(&item).map_err(|_| CliError::UnknownModule(item.clone()))?;
        modules.push(module);
    }
    Ok(modules)
}

fn supports_restore_config(action: &Action) -> bool {
    matches!(
        action,
        Action::Apply | Action::Setup | Action::Plan | Action::Repair(RepairTarget::Failed)
    )
}

fn env_flag_enabled<F>(lookup: &F, name: &str) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    lookup(name).is_some_and(|v| v == "1")
}

pub fn parse_args<I, T>(itr: I) -> Result<CliArgs, CliError>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    parse_args_with_env(itr, |_| None)
}

pub fn parse_args_from_env<I, T>(itr: I) -> Result<CliArgs, CliError>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    parse_args_with_env(itr, |name| std::env::var(name).ok())
}

pub fn parse_args_with_env<I, T, F>(itr: I, lookup: F) -> Result<CliArgs, CliError>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
    F: Fn(&str) -> Option<String>,
{
    let raw = RawCli::try_parse_from(itr).map_err(|err| CliError::Parse(err.to_string()))?;

    match (&raw.internal_write_user_file, &raw.internal_ufw_rollback) {
        (Some(_), Some(_)) => {
            return Err(CliError::Conflict(
                "Internal actions are mutually exclusive.".to_string(),
            ));
        }
        (Some(path), None) => {
            return Ok(empty_args(
                Action::InternalWriteUserFile(path.clone()),
                &raw,
            ));
        }
        (None, Some(path)) => {
            return Ok(empty_args(Action::InternalUfwRollback(path.clone()), &raw));
        }
        (None, None) => {}
    }

    let mut command: Option<SelectedCommand> = None;
    let mut setup = false;
    let mut help_requested = raw.act_help;
    let mut version_requested = raw.act_version;
    let mut repair_target: Option<RepairTarget> = None;

    for (flag, cmd) in [
        (raw.act_apply, SelectedCommand::Apply),
        (raw.act_plan, SelectedCommand::Plan),
        (raw.act_status, SelectedCommand::Status),
        (raw.act_setup, SelectedCommand::Setup),
        (raw.act_update, SelectedCommand::Update),
        (raw.act_repair, SelectedCommand::Repair),
        (raw.act_firewall, SelectedCommand::Firewall),
        (raw.act_list, SelectedCommand::List),
        (raw.act_write, SelectedCommand::Write),
        (raw.act_prepare, SelectedCommand::Prepare),
    ] {
        if flag {
            select_command(&mut command, &mut setup, cmd)?;
        }
    }

    let mut iter = raw.positionals.iter().peekable();
    while let Some(word) = iter.next() {
        match word.as_str() {
            "run" | "apply" => select_command(&mut command, &mut setup, SelectedCommand::Apply)?,
            "plan" => select_command(&mut command, &mut setup, SelectedCommand::Plan)?,
            "status" => select_command(&mut command, &mut setup, SelectedCommand::Status)?,
            "setup" => select_command(&mut command, &mut setup, SelectedCommand::Setup)?,
            "update" => select_command(&mut command, &mut setup, SelectedCommand::Update)?,
            "confirm-firewall" => {
                select_command(&mut command, &mut setup, SelectedCommand::Firewall)?
            }
            "list-modules" => select_command(&mut command, &mut setup, SelectedCommand::List)?,
            "write-default-config" => {
                select_command(&mut command, &mut setup, SelectedCommand::Write)?
            }
            "prepare" => select_command(&mut command, &mut setup, SelectedCommand::Prepare)?,
            "help" => help_requested = true,
            "version" => version_requested = true,
            "repair" => {
                select_command(&mut command, &mut setup, SelectedCommand::Repair)?;
                if let Some(next_word) = iter.peek() {
                    if let Some(target) = match next_word.as_str() {
                        "dns" => Some(RepairTarget::Dns),
                        "failed" => Some(RepairTarget::Failed),
                        _ => None,
                    } {
                        iter.next();
                        set_repair_target(&mut repair_target, target)?;
                    }
                }
            }
            other if command == Some(SelectedCommand::Repair) => match other {
                "dns" => set_repair_target(&mut repair_target, RepairTarget::Dns)?,
                "failed" => set_repair_target(&mut repair_target, RepairTarget::Failed)?,
                _ => {
                    return Err(CliError::Usage(
                        "Usage: vm-init repair dns|failed".to_string(),
                    ))
                }
            },
            other => return Err(CliError::Usage(format!("Unknown command: {other}"))),
        }
    }

    if help_requested {
        let repair_dns = repair_target == Some(RepairTarget::Dns);
        return Ok(empty_args(Action::Help { repair_dns }, &raw));
    }
    if version_requested {
        return Ok(empty_args(Action::Version, &raw));
    }

    let update_mode_count = usize::from(raw.check)
        + usize::from(raw.rollback)
        + usize::from(raw.from_file.is_some())
        + usize::from(raw.from_repo.is_some());
    if update_mode_count > 1 {
        return Err(CliError::Conflict(
            "Choose only one of --check, --rollback, --from-file, or --from-repo".to_string(),
        ));
    }
    if update_mode_count > 0 && command != Some(SelectedCommand::Update) {
        return Err(CliError::Conflict(
            "--check, --rollback, --from-file, and --from-repo require update".to_string(),
        ));
    }
    if (raw.from_file.is_some() || raw.from_repo.is_some()) && raw.forge_url.is_some() {
        return Err(CliError::Conflict(
            "--from-file and --from-repo cannot be combined with --forge-url".to_string(),
        ));
    }

    if raw.all_users && !raw.users.is_empty() {
        return Err(CliError::Conflict(
            "--user and --all-users are mutually exclusive".to_string(),
        ));
    }

    let features = match &raw.features {
        Some(raw_features) => {
            match command {
                None => {
                    command = Some(SelectedCommand::Setup);
                    setup = true;
                }
                Some(SelectedCommand::Apply | SelectedCommand::Setup | SelectedCommand::Plan) => {
                    setup = true;
                }
                _ => {
                    return Err(CliError::Conflict(
                        "--features requires run, setup, or plan".to_string(),
                    ))
                }
            }
            parse_features(raw_features)?
        }
        None => Vec::new(),
    };

    if let Some(ref url) = raw.forge_url {
        validate_forge_url(url).map_err(CliError::Usage)?;
    }

    let only = parse_module_list(raw.only)?;
    let skip = parse_module_list(raw.skip)?;

    let action = match command.unwrap_or(SelectedCommand::Apply) {
        SelectedCommand::Apply => Action::Apply,
        SelectedCommand::Plan => Action::Plan,
        SelectedCommand::Status => Action::Status,
        SelectedCommand::Setup => Action::Setup,
        SelectedCommand::Update => {
            let update_action = if raw.check {
                UpdateAction::Check
            } else if raw.rollback {
                UpdateAction::Rollback
            } else if let Some(path) = raw.from_file {
                UpdateAction::FromFile(path)
            } else if let Some(path) = raw.from_repo {
                UpdateAction::FromRepo(path)
            } else {
                UpdateAction::Upgrade
            };
            Action::Update(update_action)
        }
        SelectedCommand::Repair => match repair_target {
            Some(target) => Action::Repair(target),
            None => {
                return Err(CliError::Usage(
                    "Usage: vm-init repair dns|failed".to_string(),
                ))
            }
        },
        SelectedCommand::Firewall => Action::ConfirmFirewall,
        SelectedCommand::List => Action::ListModules,
        SelectedCommand::Write => Action::WriteDefaultConfig,
        SelectedCommand::Prepare => Action::Prepare,
    };

    if raw.restore_config && !supports_restore_config(&action) {
        return Err(CliError::Conflict(
            "--restore-config requires apply, setup, plan, or repair failed".to_string(),
        ));
    }
    if raw.accept_drift && !supports_restore_config(&action) {
        return Err(CliError::Conflict(
            "--accept-drift requires apply, setup, plan, or repair failed".to_string(),
        ));
    }
    if raw.purge && !supports_restore_config(&action) {
        return Err(CliError::Conflict(
            "--purge requires apply, setup, plan, or repair failed".to_string(),
        ));
    }

    let force = raw.force || env_flag_enabled(&lookup, "VM_INIT_FORCE");
    let no_upgrade = raw.no_upgrade || env_flag_enabled(&lookup, "VM_INIT_NO_UPGRADE");
    let restore_config = raw.restore_config
        || (supports_restore_config(&action)
            && env_flag_enabled(&lookup, "VM_INIT_RESTORE_CONFIG"));
    let accept_drift = raw.accept_drift
        || (supports_restore_config(&action) && env_flag_enabled(&lookup, "VM_INIT_ACCEPT_DRIFT"));
    let purge = raw.purge
        || (supports_restore_config(&action) && env_flag_enabled(&lookup, "VM_INIT_PURGE"));
    let no_mouse = raw.no_mouse || env_flag_enabled(&lookup, "VM_INIT_NO_MOUSE");

    if accept_drift && restore_config {
        return Err(CliError::Conflict(
            "--accept-drift and --restore-config are mutually exclusive".to_string(),
        ));
    }
    if accept_drift && force {
        return Err(CliError::Conflict(
            "--accept-drift and --force are mutually exclusive".to_string(),
        ));
    }

    if raw.json && action != Action::Status {
        return Err(CliError::Conflict(
            "--json is available with status or --verify".to_string(),
        ));
    }

    let has_recovery_opts = raw.with_fallback || raw.iface.is_some() || raw.fallback.is_some();
    if has_recovery_opts && action != Action::Repair(RepairTarget::Dns) {
        return Err(CliError::Conflict(
            "Recovery options require repair dns".to_string(),
        ));
    }

    Ok(CliArgs {
        action,
        setup,
        config_path: raw.config_path,
        users: raw.users,
        all_users: raw.all_users,
        features,
        yes: raw.yes,
        json: raw.json,
        only,
        skip,
        fail_fast: raw.fail_fast,
        force,
        restore_config,
        accept_drift,
        purge,
        no_upgrade,
        progress: raw.progress,
        verbose: raw.verbose,
        no_log: raw.no_log,
        log_file: raw.log_file,
        with_fallback: raw.with_fallback || raw.fallback.is_some(),
        iface: raw.iface,
        fallback: raw.fallback,
        forge_url: raw.forge_url,
        theme: raw.theme,
        no_mouse,
    })
}

fn set_repair_target(
    slot: &mut Option<RepairTarget>,
    target: RepairTarget,
) -> Result<(), CliError> {
    if let Some(existing) = slot {
        if *existing != target {
            return Err(CliError::Conflict(
                "Repair targets are mutually exclusive".to_string(),
            ));
        }
    }
    *slot = Some(target);
    Ok(())
}

fn parse_features(raw: &str) -> Result<Vec<String>, CliError> {
    let mut out = Vec::new();
    for item in raw.split(',') {
        if item.is_empty() {
            return Err(CliError::Usage(
                "Feature names must not be empty".to_string(),
            ));
        }
        if !VALID_FEATURES.contains(&item) {
            return Err(CliError::Usage(format!("Unknown feature: {item}")));
        }
        out.push(item.to_string());
    }
    Ok(out)
}

fn empty_args(action: Action, raw: &RawCli) -> CliArgs {
    CliArgs {
        action,
        setup: false,
        config_path: raw.config_path.clone(),
        users: Vec::new(),
        all_users: false,
        features: Vec::new(),
        yes: raw.yes,
        json: raw.json,
        only: Vec::new(),
        skip: Vec::new(),
        fail_fast: raw.fail_fast,
        force: raw.force,
        restore_config: raw.restore_config,
        accept_drift: raw.accept_drift,
        purge: raw.purge,
        no_upgrade: raw.no_upgrade,
        progress: raw.progress,
        verbose: raw.verbose,
        no_log: raw.no_log,
        log_file: raw.log_file.clone(),
        with_fallback: raw.with_fallback,
        iface: raw.iface.clone(),
        fallback: raw.fallback.clone(),
        forge_url: raw.forge_url.clone(),
        theme: raw.theme,
        no_mouse: raw.no_mouse,
    }
}

struct Palette {
    reset: &'static str,
    bold: &'static str,
    dim: &'static str,
    cyan: &'static str,
    magenta: &'static str,
    green: &'static str,
    yellow: &'static str,
    red: &'static str,
    blue: &'static str,
    bright_green: &'static str,
    bright_cyan: &'static str,
}

impl Palette {
    fn new(use_color: bool) -> Self {
        if use_color {
            Self {
                reset: "\x1b[0m",
                bold: "\x1b[1m",
                dim: "\x1b[2m",
                cyan: "\x1b[36m",
                magenta: "\x1b[35m",
                green: "\x1b[32m",
                yellow: "\x1b[33m",
                red: "\x1b[31m",
                blue: "\x1b[34m",
                bright_green: "\x1b[92m",
                bright_cyan: "\x1b[96m",
            }
        } else {
            Self {
                reset: "",
                bold: "",
                dim: "",
                cyan: "",
                magenta: "",
                green: "",
                yellow: "",
                red: "",
                blue: "",
                bright_green: "",
                bright_cyan: "",
            }
        }
    }
}

struct Symbols {
    arrow: &'static str,
    ok: &'static str,
    skip: &'static str,
    warn: &'static str,
    fail: &'static str,
    info: &'static str,
    upgrade: &'static str,
    current: &'static str,
    dash: &'static str,
}

impl Symbols {
    fn new(use_unicode: bool) -> Self {
        if use_unicode {
            Self {
                arrow: "▶",
                ok: "✔",
                skip: "○",
                warn: "▲",
                fail: "✘",
                info: "ℹ",
                upgrade: "↑",
                current: "○",
                dash: "—",
            }
        } else {
            Self {
                arrow: "==>",
                ok: "[OK]",
                skip: "[--]",
                warn: "[!!]",
                fail: "[XX]",
                info: "[ii]",
                upgrade: "[^^]",
                current: "[==]",
                dash: "-",
            }
        }
    }
}

fn push_section(out: &mut String, p: &Palette, title: &str) {
    let _ = writeln!(out, "\n{}{}{}{}", p.bold, p.magenta, title, p.reset);
}

fn push_opt(out: &mut String, p: &Palette, flag: &str, desc: &str) {
    let _ = writeln!(out, "    {}{:<26}{} {}", p.bold, flag, p.reset, desc);
}

fn push_example(out: &mut String, p: &Palette, comment: &str, cmd: &str) {
    let _ = writeln!(out, "  {}# {}{}", p.dim, comment, p.reset);
    let _ = writeln!(out, "  {}{}{}\n", p.cyan, cmd, p.reset);
}

pub fn render_help(use_color: bool, use_unicode: bool) -> String {
    let p = Palette::new(use_color);
    let sym = Symbols::new(use_unicode);
    let mut out = String::new();

    let _ = writeln!(
        out,
        "{}vm-init{} {}{}{} {}{}{} Config-driven Ubuntu machine setup",
        p.bold, p.reset, p.cyan, VERSION, p.reset, p.dim, sym.dash, p.reset
    );

    push_section(&mut out, &p, "Usage:");
    let _ = writeln!(out, "  sudo vm-init [command] [options]");
    for (aliases, desc) in ACTION_HELP {
        let _ = writeln!(out, "  {aliases:<48} {desc}");
    }

    push_section(&mut out, &p, "Options:");
    let _ = writeln!(out, "  {}Selection{}", p.dim, p.reset);
    push_opt(
        &mut out,
        &p,
        "--config, -c <path>",
        "Config file (default: /opt/vm-init/config/vm-init.yml)",
    );
    push_opt(
        &mut out,
        &p,
        "--user, -U <list>",
        "Accounts to configure (comma-separated; default: invoking sudo user)",
    );
    push_opt(
        &mut out,
        &p,
        "--all-users",
        "Explicitly configure root and every human account",
    );
    push_opt(
        &mut out,
        &p,
        "--features <list>",
        "Choose features: shell,docker,python,tools",
    );
    push_opt(
        &mut out,
        &p,
        "--yes, -y",
        "Accept the setup plan for unattended setup",
    );
    push_opt(
        &mut out,
        &p,
        "--json",
        "Machine-readable status; diagnostics go to stderr",
    );
    push_opt(
        &mut out,
        &p,
        "--only <list>",
        "Comma-separated module names to run (others skipped)",
    );
    push_opt(
        &mut out,
        &p,
        "--skip <list>",
        "Comma-separated module names to exclude",
    );
    push_opt(
        &mut out,
        &p,
        "--list-modules, -l",
        "Print modules with enabled/disabled state and exit",
    );
    push_opt(
        &mut out,
        &p,
        "--write-default-config, -w",
        "Write embedded default to ./vm-init.yml in the current directory and exit",
    );
    push_opt(
        &mut out,
        &p,
        "--forge-url <url>",
        "Override GitHub/Forgejo base URL for self-update",
    );
    push_opt(
        &mut out,
        &p,
        "--theme <name>",
        "TUI theme (midnight, catppuccin, nord, ansi)",
    );
    push_opt(
        &mut out,
        &p,
        "--no-mouse",
        "Disable TUI mouse capture (allow normal terminal text selection)",
    );

    let _ = writeln!(out, "\n  {}Execution{}", p.dim, p.reset);
    push_opt(
        &mut out,
        &p,
        "--dry-run",
        "Preview: show each module's actions, no changes",
    );
    push_opt(
        &mut out,
        &p,
        "--verify",
        "Check that every enabled module is healthy; change nothing",
    );
    push_opt(
        &mut out,
        &p,
        "--fail-fast",
        "Stop at the first failed module instead of continuing",
    );
    push_opt(
        &mut out,
        &p,
        "update --check",
        "Check for updates without installing",
    );
    push_opt(
        &mut out,
        &p,
        "update --rollback",
        "Restore the previous installed version",
    );
    push_opt(
        &mut out,
        &p,
        "update --from-file <path>",
        "Install or upgrade offline from a local binary",
    );
    push_opt(
        &mut out,
        &p,
        "update --from-repo <dir>",
        "Build and install or upgrade from a local source checkout",
    );
    push_opt(
        &mut out,
        &p,
        "--update, -u",
        "Update vm-init (managed or standalone binary)",
    );
    push_opt(&mut out, &p, "--force, -f", "Reinstall/overwrite all tools");
    push_opt(
        &mut out,
        &p,
        "--restore-config",
        "Restore managed configuration to the selected YAML",
    );
    push_opt(
        &mut out,
        &p,
        "--accept-drift",
        "Accept and persist configuration drift for enabled modules",
    );
    push_opt(
        &mut out,
        &p,
        "--purge",
        "Purge packages and managed service data when removing disabled items",
    );
    push_opt(
        &mut out,
        &p,
        "--no-upgrade",
        "Skip update checks for already-installed tools (default is upgrade-aware)",
    );
    push_opt(
        &mut out,
        &p,
        "--progress <mode>",
        "Progress display (auto, plain, off)",
    );
    push_opt(
        &mut out,
        &p,
        "--verbose, -v",
        "Show full command output (default: quiet)",
    );

    let _ = writeln!(out, "\n  {}Logging{}", p.dim, p.reset);
    push_opt(
        &mut out,
        &p,
        "--no-log",
        "Don't mirror output to a log file",
    );
    push_opt(
        &mut out,
        &p,
        "--log-file <path>",
        "Write log to <path> (default: /opt/vm-init/logs/vm-init-<run-id>.log)",
    );

    let _ = writeln!(out, "\n  {}Info{}", p.dim, p.reset);
    push_opt(&mut out, &p, "--version, -V", "Print version and exit");
    push_opt(&mut out, &p, "--help, -h", "Show this help");

    push_section(&mut out, &p, "Modules:");
    let module_names = ModuleId::ALL
        .iter()
        .map(|m| m.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let _ = writeln!(out, "  {module_names}");

    push_section(&mut out, &p, "Status legend:");
    for (color, sym_str, label, desc) in [
        (
            p.bright_green,
            sym.ok,
            "installed",
            "tool freshly installed",
        ),
        (
            p.bright_cyan,
            sym.upgrade,
            "upgraded",
            "tool upgraded to latest",
        ),
        (p.green, sym.current, "current", "tool already at latest"),
        (p.green, sym.ok, "ok", "step completed"),
    ] {
        let _ = writeln!(out, "  {color}{sym_str:<4}{} {label:<9} {desc}", p.reset);
    }
    let _ = writeln!(
        out,
        "  {}{:<4} {:<9} skipped (filter, disabled, or --no-upgrade){}",
        p.dim, sym.skip, "skip", p.reset
    );
    for (color, sym_str, label, desc) in [
        (p.yellow, sym.warn, "warn", "completed with warnings"),
        (p.red, sym.fail, "fail", "module failed"),
        (p.blue, sym.info, "info", "informational message"),
        (p.cyan, sym.arrow, "step", "starting a step"),
    ] {
        let _ = writeln!(out, "  {color}{sym_str:<4}{} {label:<9} {desc}", p.reset);
    }

    push_section(&mut out, &p, "Examples:");
    push_example(&mut out, &p, "Default minimal run", "sudo vm-init");
    push_example(
        &mut out,
        &p,
        "Preview what would happen without changing system",
        "vm-init --dry-run",
    );
    push_example(
        &mut out,
        &p,
        "Show which modules are enabled in the config",
        "vm-init --list-modules",
    );
    push_example(
        &mut out,
        &p,
        "Rerun only DNS after a failure",
        "sudo vm-init --only dns",
    );
    push_example(
        &mut out,
        &p,
        "Skip slow modules for quick first-boot provisioning",
        "sudo vm-init --skip docker,github_releases",
    );
    push_example(
        &mut out,
        &p,
        "Reinstall everything, verbose",
        "sudo vm-init --force --verbose",
    );
    push_example(
        &mut out,
        &p,
        "Check an already-provisioned machine is still healthy",
        "sudo vm-init status",
    );

    push_section(&mut out, &p, "Recovery:");
    let _ = writeln!(
        out,
        "  Press Ctrl+C once to stop. After resolving the reported problem, resume with"
    );
    let _ = writeln!(out, "    {}sudo vm-init repair failed{}", p.cyan, p.reset);
    let _ = writeln!(out, "  If DNS is broken after provisioning, run:");
    let _ = writeln!(
        out,
        "    {}sudo vm-init repair dns --with-fallback{}",
        p.cyan, p.reset
    );

    let _ = writeln!(
        out,
        "\n{}Environment: NO_COLOR / VM_INIT_NO_COLOR disable color, VM_INIT_FORCE_COLOR=1 forces it, VM_INIT_ACCEPT_DRIFT=1 accepts drift, VM_INIT_PURGE=1 enables purge, VM_INIT_NO_MOUSE=1 disables TUI mouse capture, VM_INIT_THEME sets theme, VM_INIT_FORGE_URL overrides forge base URL.{}\n",
        p.dim, p.reset
    );

    out
}

pub fn render_recover_dns_help(use_color: bool) -> String {
    let p = Palette::new(use_color);
    let mut out = String::new();
    push_section(&mut out, &p, "Usage:");
    let _ = writeln!(
        out,
        "  sudo vm-init repair dns [--iface <name>] [--with-fallback] [--fallback <ip>]"
    );
    push_section(&mut out, &p, "Options:");
    push_opt(&mut out, &p, "--iface <name>", "Target network interface");
    push_opt(
        &mut out,
        &p,
        "--with-fallback",
        "Apply fallback DNS servers if recovery probe fails",
    );
    push_opt(
        &mut out,
        &p,
        "--fallback <ip>",
        "Custom fallback DNS server IP address",
    );
    push_section(&mut out, &p, "Examples:");
    push_example(
        &mut out,
        &p,
        "Restore original DNS settings",
        "sudo vm-init repair dns",
    );
    push_example(
        &mut out,
        &p,
        "Restore DNS and fall back if resolution is still broken",
        "sudo vm-init repair dns --with-fallback",
    );
    out
}
