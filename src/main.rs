use std::fs;
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{anyhow, Result};
use crossbeam_channel::unbounded;

use vm_init::cli::{
    parse_args_from_env, render_help, render_recover_dns_help, Action, CliArgs, ProgressMode,
    RepairTarget, ThemeChoice, VERSION,
};
use vm_init::config::accounts::{resolve_accounts, AccountSelection, TargetAccount};
use vm_init::config::{default_yaml, load_and_validate, Config, ModuleId, VALID_THEMES};
use vm_init::forge::ForgeClient;
use vm_init::inventory::{Inventory, InventoryLoadState};
use vm_init::layout::{migrate_legacy_layout, select_config, ConfigOrigin, Layout};
use vm_init::modules::recover_dns::{recover_dns, RecoverDnsArgs};
use vm_init::modules::ufw::{confirm_firewall, detect_ssh_connection, internal_ufw_rollback};
use vm_init::modules::ModuleFlags;
use vm_init::orchestrator::{
    apply_setup_choices, generate_run_id, infer_enabled_features, load_failed_run,
    load_passwd_entries, resolve_forge_override as resolve_forge_override_for_layout,
    run_list_modules, run_plain_setup_wizard, run_prepare, run_write_default_config, Orchestrator,
    RunMode, SetupWizardOutcome, SetupWizardRequest, StdinPrompt,
};
use vm_init::output::{
    detect_color, detect_unicode, EventDispatcher, EventSink, JsonStatusSink, LogFileSink,
    PlainSink, PlainSinkOptions, RetryContext,
};
use vm_init::runtime::{check_os_release, Cancellation, EnvConfig, FileLock, RealSystem, Redactor};
use vm_init::state::StateStore;
use vm_init::tui::state::TuiMode;
use vm_init::tui::theme::Theme;
use vm_init::tui::{run_tui, DeferredLogConfig, DeferredSelfInstall, TuiLaunchContext};
use vm_init::update::{
    check_passive_notice, install_self_if_standalone, resolve_forge_and_repo, run_update,
    UpdateAction as RuntimeUpdateAction,
};

const PASSWD_PATH: &str = "/etc/passwd";
const OS_RELEASE_PATH: &str = "/etc/os-release";

fn should_launch_tui(
    args: &CliArgs,
    env: &EnvConfig,
    is_stdin_tty: bool,
    is_stdout_tty: bool,
) -> bool {
    is_stdin_tty
        && is_stdout_tty
        && effective_progress(args, env) == ProgressMode::Auto
        && !args.json
        && !args.yes
        && matches!(
            args.action,
            Action::Apply
                | Action::Setup
                | Action::Plan
                | Action::Status
                | Action::Repair(RepairTarget::Failed)
        )
}

fn read_os_label(path: &Path) -> String {
    let Ok(content) = fs::read_to_string(path) else {
        return "Ubuntu".to_string();
    };
    for line in content.lines() {
        if let Some(raw) = line.strip_prefix("PRETTY_NAME=") {
            let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "Ubuntu".to_string()
}

fn detect_selectable_accounts(passwd_entries: &[TargetAccount]) -> Vec<TargetAccount> {
    let mut accounts: Vec<TargetAccount> = passwd_entries
        .iter()
        .filter(|e| {
            e.name == "root"
                || (e.uid >= 1000
                    && e.uid <= 60000
                    && !e.shell.ends_with("nologin")
                    && !e.shell.ends_with("false"))
        })
        .cloned()
        .collect();
    accounts.sort_by(|a, b| {
        (a.name == "root")
            .cmp(&(b.name == "root"))
            .then(a.name.cmp(&b.name))
    });
    accounts
}

fn passive_update_notice_string(
    layout: &Layout,
    forge: &ForgeClient,
    forge_override: Option<(&str, &str)>,
) -> Option<String> {
    check_passive_notice(layout, forge, VERSION, forge_override).map(|notice| {
        format!(
            "Update available: {} -> {} (run: sudo vm-init update)",
            notice.current_version, notice.latest_version
        )
    })
}

fn is_root() -> bool {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

fn resolve_layout_from_env() -> Result<Layout> {
    Ok(Layout::from_env()?)
}

fn resolve_forge_override(args: &CliArgs, layout: &Layout) -> Result<Option<(String, String)>> {
    let env_url = std::env::var("VM_INIT_FORGE_URL").ok();
    let env_repo = std::env::var("VM_INIT_REPO").ok();
    Ok(resolve_forge_override_for_layout(
        args.forge_url.as_deref(),
        env_url.as_deref(),
        env_repo.as_deref(),
        layout,
    )?)
}

fn resolve_theme(args: &CliArgs, config: Option<&Config>) -> Result<ThemeChoice> {
    if let Some(theme) = args.theme {
        return Ok(theme);
    }
    if let Ok(raw) = std::env::var("VM_INIT_THEME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return match trimmed {
                "midnight" => Ok(ThemeChoice::Midnight),
                "catppuccin" => Ok(ThemeChoice::Catppuccin),
                "nord" => Ok(ThemeChoice::Nord),
                "ansi" => Ok(ThemeChoice::Ansi),
                _ => Err(anyhow!(
                    "VM_INIT_THEME must be one of: {}",
                    VALID_THEMES.join(", ")
                )),
            };
        }
    }
    if let Some(theme_str) = config.and_then(|c| c.ui.theme.as_deref()) {
        return match theme_str {
            "midnight" => Ok(ThemeChoice::Midnight),
            "catppuccin" => Ok(ThemeChoice::Catppuccin),
            "nord" => Ok(ThemeChoice::Nord),
            "ansi" => Ok(ThemeChoice::Ansi),
            _ => Err(anyhow!(
                "ui.theme must be one of: {}",
                VALID_THEMES.join(", ")
            )),
        };
    }
    Ok(ThemeChoice::Midnight)
}

fn effective_progress(args: &CliArgs, env: &EnvConfig) -> ProgressMode {
    if args.progress != ProgressMode::Auto {
        args.progress
    } else {
        env.progress
    }
}

fn current_executable_name() -> String {
    std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "vm-init".to_string())
}

fn build_real_system(env: EnvConfig, cancel: Cancellation, verbose: bool) -> RealSystem {
    RealSystem::new(env, cancel, Redactor::from_env()).with_verbose(verbose)
}

fn main() -> ExitCode {
    match try_main() {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(1)
        }
    }
}

fn try_main() -> Result<i32> {
    let args = parse_args_from_env(std::env::args_os())?;
    let use_color = detect_color(io::stdout().is_terminal());
    let use_unicode = detect_unicode();

    match args.action {
        Action::Help { repair_dns: true } => {
            print!("{}", render_recover_dns_help(use_color));
            Ok(0)
        }
        Action::Help { repair_dns: false } => {
            print!("{}", render_help(use_color, use_unicode));
            Ok(0)
        }
        Action::Version => {
            println!("vm-init {VERSION}");
            Ok(0)
        }
        Action::InternalWriteUserFile(ref dest) => {
            vm_init::runtime::user_exec::internal_write_user_file(dest, io::stdin().lock())?;
            Ok(0)
        }
        Action::InternalUfwRollback(ref snapshot) => {
            let env = EnvConfig::from_env_and_validate()?;
            let layout = resolve_layout_from_env()?;
            let state_dir = if std::env::var_os("VM_INIT_PREFIX").is_some_and(|v| !v.is_empty())
                || std::env::var_os("VM_INIT_STATE_DIR").is_some_and(|v| !v.is_empty())
            {
                layout.state_dir
            } else {
                snapshot
                    .parent()
                    .map(PathBuf::from)
                    .unwrap_or(layout.state_dir)
            };
            let runner = build_real_system(env, Cancellation::new(), args.verbose);
            internal_ufw_rollback(&state_dir, snapshot, &runner, Duration::from_secs(60))?;
            Ok(0)
        }
        Action::ConfirmFirewall => {
            if !is_root() {
                return Err(anyhow!(
                    "Run this command as root (sudo vm-init confirm-firewall)"
                ));
            }
            let env = EnvConfig::from_env_and_validate()?;
            let layout = resolve_layout_from_env()?;
            let runner = build_real_system(env, Cancellation::new(), args.verbose);
            let ssh_conn = detect_ssh_connection();
            confirm_firewall(&layout.state_dir, &runner, ssh_conn.as_deref(), None)?;
            println!("Firewall changes kept.");
            Ok(0)
        }
        Action::Repair(RepairTarget::Dns) => {
            if !is_root() {
                return Err(anyhow!("Run as root: sudo vm-init repair dns"));
            }
            let env = EnvConfig::from_env_and_validate()?;
            let layout = resolve_layout_from_env()?;
            fs::create_dir_all(&layout.state_dir)?;
            fs::set_permissions(&layout.state_dir, fs::Permissions::from_mode(0o700))?;
            let _run_lock = FileLock::try_acquire(&layout.state_dir.join("run.lock"))?;
            let runner = build_real_system(env, Cancellation::new(), args.verbose);
            let recover_args = RecoverDnsArgs {
                iface: args.iface,
                with_fallback: args.with_fallback,
                fallback: args.fallback,
            };
            recover_dns(&layout.state_dir, &runner, &recover_args, None, None)?;
            println!("DNS recovery complete.");
            println!("Set dns.enabled: false before applying this configuration again.");
            Ok(0)
        }
        Action::Prepare => {
            run_prepare(&mut io::stdout())?;
            Ok(0)
        }
        Action::WriteDefaultConfig => {
            let cwd = std::env::current_dir()?;
            run_write_default_config(&cwd, &mut io::stdout())?;
            Ok(0)
        }
        Action::ListModules => {
            let layout = resolve_layout_from_env()?;
            let cwd = std::env::current_dir()?;
            let selected = select_config(&layout, args.config_path.as_deref(), &cwd)?;
            let (cfg, label) = match selected.path {
                Some(ref path) => {
                    let yaml = fs::read_to_string(path)?;
                    (
                        load_and_validate(&yaml)?,
                        path.to_string_lossy().into_owned(),
                    )
                }
                None => (
                    load_and_validate(default_yaml())?,
                    selected.origin.as_str().to_string(),
                ),
            };
            run_list_modules(
                &cfg,
                &label,
                &args.only,
                &args.skip,
                &mut io::stdout(),
                use_color,
            )?;
            Ok(0)
        }
        Action::Update(ref update_action) => {
            let env = EnvConfig::from_env_and_validate()?;
            let layout = resolve_layout_from_env()?;
            let cancel = Cancellation::new();
            let _signals = cancel.register_signals()?;
            let (tx, rx) = unbounded();
            let plain = PlainSink::new(
                Box::new(io::stdout()),
                PlainSinkOptions {
                    use_color,
                    use_unicode,
                    progress: effective_progress(&args, &env),
                    verbose: args.verbose,
                    mode: RunMode::Apply,
                },
            );
            let handle = EventDispatcher::new(vec![Box::new(plain)]).spawn(rx);
            let forge = ForgeClient::new(env, cancel.clone(), Redactor::from_env()).with_events(tx);
            let forge_override = resolve_forge_override(&args, &layout)?;
            let forge_ref = forge_override
                .as_ref()
                .map(|(u, r)| (u.as_str(), r.as_str()));
            let exe = std::env::current_exe()?;
            let res = run_update(
                &layout,
                &forge,
                RuntimeUpdateAction::from(update_action.clone()),
                &exe,
                VERSION,
                forge_ref,
            );
            drop(forge);
            let _ = handle.join();
            res?;
            Ok(cancel.exit_code().unwrap_or(0))
        }
        Action::Plan => run_readonly_command(&args, RunMode::Plan),
        Action::Status => run_readonly_command(&args, RunMode::Status),
        Action::Apply | Action::Setup | Action::Repair(RepairTarget::Failed) => {
            run_apply_command(&args)
        }
    }
}

fn load_config_and_origin(
    layout: &Layout,
    explicit: Option<&Path>,
) -> Result<(Config, Option<PathBuf>, ConfigOrigin, String)> {
    let cwd = std::env::current_dir()?;
    let selected = select_config(layout, explicit, &cwd)?;
    match selected.path {
        Some(path) => {
            let yaml = fs::read_to_string(&path)?;
            let cfg = load_and_validate(&yaml)?;
            Ok((cfg, Some(path), selected.origin, yaml))
        }
        None => {
            let yaml = default_yaml().to_string();
            let cfg = load_and_validate(&yaml)?;
            Ok((cfg, None, selected.origin, yaml))
        }
    }
}

fn inv_managed(inv_state: &InventoryLoadState, id: ModuleId) -> bool {
    matches!(inv_state, InventoryLoadState::Loaded(inv) if inv.is_module_managed(id))
}

fn load_inventory_state(layout: &Layout, passwd_entries: &[TargetAccount]) -> InventoryLoadState {
    let state = StateStore::open(layout.state_file.clone());
    match Inventory::load_or_bootstrap(&layout.state_dir, &state, None, passwd_entries, None) {
        Ok(inv) => InventoryLoadState::Loaded(inv),
        Err(err) => InventoryLoadState::Unreadable(err.to_string()),
    }
}

fn maybe_resolve_users(
    args: &CliArgs,
    cfg: &Config,
    only: &[ModuleId],
    skip: &[ModuleId],
    inv_state: &InventoryLoadState,
) -> Result<Vec<TargetAccount>> {
    let is_excluded =
        |id: ModuleId| (!only.is_empty() && !only.contains(&id)) || skip.contains(&id);
    let needs_users = (!is_excluded(ModuleId::Shell)
        && (cfg.shell.enabled || inv_managed(inv_state, ModuleId::Shell)))
        || (!is_excluded(ModuleId::Docker)
            && (cfg.docker.enabled || inv_managed(inv_state, ModuleId::Docker)));
    if !needs_users {
        return Ok(Vec::new());
    }
    let passwd = load_passwd_entries(Path::new(PASSWD_PATH))?;
    let sudo_user = std::env::var("SUDO_USER").ok();
    let current_user = std::env::var("USER").unwrap_or_else(|_| "root".to_string());
    let users = resolve_accounts(
        &AccountSelection {
            all_users: args.all_users,
            cli_users: args.users.clone(),
            config_users: cfg.users.clone(),
        },
        &passwd,
        sudo_user.as_deref(),
        &current_user,
    )?;
    Ok(users)
}

fn open_log_sink(
    args: &CliArgs,
    layout: &Layout,
    run_id: &str,
    mode: RunMode,
    protected: &[PathBuf],
) -> Option<LogFileSink> {
    if args.no_log || (matches!(mode, RunMode::Plan | RunMode::Status) && args.log_file.is_none()) {
        return None;
    }
    let redactor = Redactor::from_env();
    let result = match args.log_file {
        Some(ref explicit) => LogFileSink::create(explicit, redactor, protected),
        None => {
            let default_path = layout.log_dir.join(format!("vm-init-{run_id}.log"));
            LogFileSink::create_in_private_dir(&default_path, redactor, protected)
        }
    };
    match result {
        Ok(sink) => Some(sink),
        Err(err) => {
            eprintln!("Warning: cannot write log file ({err}). Continuing without a log.");
            None
        }
    }
}

fn print_passive_update_notice(
    layout: &Layout,
    forge: &ForgeClient,
    forge_override: Option<(&str, &str)>,
    out: &mut impl Write,
) {
    if let Some(notice) = check_passive_notice(layout, forge, VERSION, forge_override) {
        let _ = writeln!(
            out,
            "  Update available: {} -> {} (run: sudo vm-init update)",
            notice.current_version, notice.latest_version
        );
    }
}

fn run_readonly_command(args: &CliArgs, mode: RunMode) -> Result<i32> {
    let env = EnvConfig::from_env_and_validate()?;
    let layout = resolve_layout_from_env()?;
    let cancel = Cancellation::new();
    let _signals = cancel.register_signals()?;
    let run_id = generate_run_id();
    let (mut cfg, cfg_path, origin, cfg_yaml) =
        load_config_and_origin(&layout, args.config_path.as_deref())?;
    let theme_choice = resolve_theme(args, Some(&cfg))?;

    if args.setup && mode == RunMode::Plan {
        let is_template = origin == ConfigOrigin::EmbeddedDefault;
        let user_names = if !args.users.is_empty() {
            args.users.clone()
        } else {
            cfg.users.clone()
        };
        let features = if args.features.is_empty() {
            infer_enabled_features(&cfg)
        } else {
            args.features.clone()
        };
        cfg = apply_setup_choices(&cfg, is_template, &user_names, &features)?;
    }

    let passwd_all = load_passwd_entries(Path::new(PASSWD_PATH)).unwrap_or_default();
    let inv_state = load_inventory_state(&layout, &passwd_all);
    let cli_users_explicit = !args.users.is_empty() || args.all_users;
    let target_users = maybe_resolve_users(args, &cfg, &args.only, &args.skip, &inv_state)?;
    let forge_override = resolve_forge_override(args, &layout)?;
    let forge_ref = forge_override
        .as_ref()
        .map(|(u, r)| (u.as_str(), r.as_str()));

    let use_color = detect_color(io::stdout().is_terminal());
    let use_unicode = detect_unicode();
    let progress = effective_progress(args, &env);
    let launch_tui = should_launch_tui(
        args,
        &env,
        io::stdin().is_terminal(),
        io::stdout().is_terminal(),
    );

    let mut protected = vec![
        layout.state_file.clone(),
        Inventory::path(&layout.state_dir),
    ];
    if let Some(ref p) = cfg_path {
        protected.push(p.clone());
    }
    if let Ok(exe) = std::env::current_exe() {
        protected.push(exe);
    }
    let log_sink = open_log_sink(args, &layout, &run_id, mode, &protected);

    if launch_tui {
        let forge = ForgeClient::new(env.clone(), cancel.clone(), Redactor::from_env());
        let update_notice = passive_update_notice_string(&layout, &forge, forge_ref);
        let mut selectable_accounts = detect_selectable_accounts(&passwd_all);
        for acct in &target_users {
            if !selectable_accounts.iter().any(|a| a.name == acct.name) {
                selectable_accounts.push(acct.clone());
            }
        }
        let selected_users: Vec<String> = target_users.iter().map(|u| u.name.clone()).collect();
        let save_config_path = cfg_path
            .clone()
            .unwrap_or_else(|| layout.config_dir.join("vm-init.yml"));
        let tui_mode = match mode {
            RunMode::Plan => TuiMode::Plan,
            RunMode::Status => TuiMode::Status,
            RunMode::Apply => unreachable!("readonly handler"),
        };
        let ctx = TuiLaunchContext {
            config: cfg,
            config_yaml: cfg_yaml,
            config_path: cfg_path,
            save_config_path,
            config_origin: origin,
            layout,
            env,
            cancel,
            theme: Theme::resolve_from_env(Some(theme_choice)),
            os_label: read_os_label(Path::new(OS_RELEASE_PATH)),
            passwd_entries: selectable_accounts,
            selected_users,
            only: args.only.clone(),
            skip: args.skip.clone(),
            fail_fast: args.fail_fast,
            force: args.force,
            restore_config: args.restore_config,
            accept_drift: args.accept_drift,
            no_upgrade: args.no_upgrade,
            verbose: args.verbose,
            purge: args.purge,
            cli_users_explicit,
            holds_run_lock: false,
            is_root: is_root(),
            inventory_load_state: inv_state,
            run_id,
            executable: current_executable_name(),
            log_sink,
            deferred_log: None,
            deferred_self_install: None,
            update_notice,
            mouse_enabled: !args.no_mouse,
        };
        return Ok(run_tui(tui_mode, ctx)?);
    }

    let log_path = log_sink.as_ref().map(|s| s.path().to_path_buf());

    let (tx, rx) = unbounded();
    let forge = ForgeClient::new(env.clone(), cancel.clone(), Redactor::from_env());
    let mut sinks: Vec<Box<dyn EventSink>> = Vec::new();
    if args.json {
        sinks.push(Box::new(JsonStatusSink::new(
            Box::new(io::sink()),
            Box::new(io::stderr()),
        )));
    } else {
        let mut plain = PlainSink::new(
            Box::new(io::stdout()),
            PlainSinkOptions {
                use_color,
                use_unicode,
                progress,
                verbose: args.verbose,
                mode,
            },
        );
        plain.print_banner(VERSION);
        print_passive_update_notice(&layout, &forge, forge_ref, &mut io::stdout());
        sinks.push(Box::new(plain));
    }
    if let Some(log) = log_sink {
        sinks.push(Box::new(log));
    }
    let handle = EventDispatcher::new(sinks).spawn(rx);

    let runner =
        build_real_system(env.clone(), cancel.clone(), args.verbose).with_events(tx.clone());
    let forge = forge.with_events(tx.clone());

    let mut orch = Orchestrator::new(
        &runner,
        Some(&forge),
        layout,
        cfg,
        target_users.clone(),
        ModuleFlags {
            force: args.force,
            no_upgrade: args.no_upgrade,
            restore_config: args.restore_config,
            accept_drift: args.accept_drift,
            dry_run: mode == RunMode::Plan,
            verify: mode == RunMode::Status,
            verbose: args.verbose,
            purge: args.purge,
            cli_users_explicit,
        },
        args.only.clone(),
        args.skip.clone(),
        args.fail_fast,
        cancel.clone(),
    )
    .with_events(tx)
    .with_run_id(run_id)
    .with_config_path(cfg_path.clone())
    .with_config_origin(origin.as_str())
    .with_executable(current_executable_name())
    .with_env_config(env)
    .with_passwd_entries(passwd_all);

    let summary = match mode {
        RunMode::Plan => orch.run_plan(),
        RunMode::Status => orch.run_status(),
        RunMode::Apply => unreachable!("readonly handler"),
    };
    drop(orch);
    drop(runner);
    drop(forge);
    let _ = handle.join();
    let summary = summary?;

    if args.json {
        JsonStatusSink::emit_status_json(&mut io::stdout(), &summary.status_json)?;
    } else {
        let mut plain = PlainSink::new(
            Box::new(io::stdout()),
            PlainSinkOptions {
                use_color,
                use_unicode,
                progress,
                verbose: args.verbose,
                mode,
            },
        );
        plain.render_summary(
            &summary,
            log_path.as_deref(),
            &RetryContext {
                executable: current_executable_name(),
                config_path: cfg_path,
                target_users: if cli_users_explicit {
                    target_users.iter().map(|u| u.name.clone()).collect()
                } else {
                    Vec::new()
                },
                force: args.force,
                restore_config: args.restore_config,
                accept_drift: args.accept_drift,
                no_upgrade: args.no_upgrade,
                verbose: args.verbose,
            },
        );
    }

    Ok(summary.exit_code)
}

fn run_apply_command(args: &CliArgs) -> Result<i32> {
    let env = EnvConfig::from_env_and_validate()?;
    let mut layout = resolve_layout_from_env()?;
    let cancel = Cancellation::new();
    let _signals = cancel.register_signals()?;
    let run_id = generate_run_id();

    if !is_root() {
        return Err(anyhow!("Run this command as root (sudo vm-init)"));
    }
    check_os_release(Path::new(OS_RELEASE_PATH))?;

    // Acquire lock safely before migration and state reads; replace lock if migration moves state_dir.
    if !layout.state_dir.exists() {
        fs::create_dir_all(&layout.state_dir)?;
        fs::set_permissions(&layout.state_dir, fs::Permissions::from_mode(0o700))?;
    }
    let mut _run_lock = FileLock::try_acquire(&layout.state_dir.join("run.lock"))?;
    let migration = migrate_legacy_layout(&mut layout)?;
    if let Some(new_lock) = migration.new_run_lock {
        _run_lock = FileLock::from_file(new_lock)?;
    }

    // Handle `repair failed` config & flags restoration under run.lock after migration.
    let mut effective_only = args.only.clone();
    let mut effective_force = args.force;
    let mut effective_restore = args.restore_config;
    let mut effective_accept_drift = args.accept_drift;
    let mut effective_no_upgrade = args.no_upgrade;
    let mut effective_purge = args.purge;
    let mut effective_cli_users_explicit = !args.users.is_empty() || args.all_users;
    let mut explicit_cfg = args.config_path.clone();
    if args.action == Action::Repair(RepairTarget::Failed) {
        let state = StateStore::open(layout.state_file.clone());
        let failed = load_failed_run(&state, args.restore_config, args.accept_drift)?;
        explicit_cfg = Some(failed.config_path);
        effective_only = failed.failed_modules;
        effective_force = failed.force;
        effective_restore = failed.restore_config;
        effective_accept_drift = failed.accept_drift;
        effective_no_upgrade = failed.no_upgrade;
        effective_purge = failed.purge || args.purge;
        effective_cli_users_explicit =
            failed.cli_users_explicit || !args.users.is_empty() || args.all_users;
    }

    let (mut cfg, mut cfg_path, mut origin, cfg_yaml) =
        load_config_and_origin(&layout, explicit_cfg.as_deref())?;
    let theme_choice = resolve_theme(args, Some(&cfg))?;
    let needs_setup = args.setup
        || args.action == Action::Setup
        || (args.action == Action::Apply
            && explicit_cfg.is_none()
            && origin == ConfigOrigin::EmbeddedDefault);

    let forge_override = resolve_forge_override(args, &layout)?;
    let forge_ref = forge_override
        .as_ref()
        .map(|(u, r)| (u.as_str(), r.as_str()));
    let pending_self_install = match (
        resolve_forge_and_repo(&layout, forge_ref),
        std::env::current_exe(),
    ) {
        (Ok((forge_url, repo)), Ok(exe)) => Some(DeferredSelfInstall {
            exe,
            forge_url,
            repo,
            version: VERSION.to_string(),
        }),
        _ => None,
    };
    if !needs_setup {
        if let Some(ref self_install) = pending_self_install {
            let _ = install_self_if_standalone(
                &layout,
                &self_install.exe,
                &self_install.forge_url,
                &self_install.repo,
                &self_install.version,
                &cancel,
            )?;
        }
    }

    let mut target_users: Option<Vec<TargetAccount>> = None;
    let is_stdin_tty = io::stdin().is_terminal();
    let is_stdout_tty = io::stdout().is_terminal();
    let launch_tui = should_launch_tui(args, &env, is_stdin_tty, is_stdout_tty);

    if launch_tui {
        let passwd_all = load_passwd_entries(Path::new(PASSWD_PATH))?;
        let inv_state = load_inventory_state(&layout, &passwd_all);
        let mut selectable_accounts = detect_selectable_accounts(&passwd_all);
        let sudo_user = std::env::var("SUDO_USER").ok();
        let current_user = std::env::var("USER").unwrap_or_else(|_| "root".to_string());
        let is_excluded = |id: ModuleId| {
            (!effective_only.is_empty() && !effective_only.contains(&id)) || args.skip.contains(&id)
        };
        let resolved_initial = if needs_setup
            || args.all_users
            || !args.users.is_empty()
            || !cfg.users.is_empty()
            || (!is_excluded(ModuleId::Shell)
                && (cfg.shell.enabled || inv_managed(&inv_state, ModuleId::Shell)))
            || (!is_excluded(ModuleId::Docker)
                && (cfg.docker.enabled || inv_managed(&inv_state, ModuleId::Docker)))
        {
            resolve_accounts(
                &AccountSelection {
                    all_users: args.all_users,
                    cli_users: args.users.clone(),
                    config_users: cfg.users.clone(),
                },
                &passwd_all,
                sudo_user.as_deref(),
                &current_user,
            )?
        } else {
            Vec::new()
        };
        for acct in &resolved_initial {
            if !selectable_accounts.iter().any(|a| a.name == acct.name) {
                selectable_accounts.push(acct.clone());
            }
        }
        let initial_users: Vec<String> = resolved_initial.into_iter().map(|u| u.name).collect();

        if needs_setup && !args.features.is_empty() {
            let is_template = origin == ConfigOrigin::EmbeddedDefault;
            cfg = apply_setup_choices(&cfg, is_template, &initial_users, &args.features)?;
        }

        let save_config_path = explicit_cfg
            .clone()
            .unwrap_or_else(|| layout.config_dir.join("vm-init.yml"));
        let mut protected = vec![
            layout.state_file.clone(),
            Inventory::path(&layout.state_dir),
            save_config_path.clone(),
        ];
        if let Some(ref p) = cfg_path {
            protected.push(p.clone());
        }
        if let Ok(exe) = std::env::current_exe() {
            protected.push(exe);
        }
        let (log_sink, deferred_log) = if needs_setup {
            (
                None,
                Some(DeferredLogConfig {
                    explicit_log_file: args.log_file.clone(),
                    no_log: args.no_log,
                    protected_paths: protected,
                }),
            )
        } else {
            (
                open_log_sink(args, &layout, &run_id, RunMode::Apply, &protected),
                None,
            )
        };
        let forge = ForgeClient::new(env.clone(), cancel.clone(), Redactor::from_env());
        let update_notice = passive_update_notice_string(&layout, &forge, forge_ref);

        let tui_mode = if needs_setup {
            TuiMode::Setup
        } else if args.action == Action::Repair(RepairTarget::Failed) {
            TuiMode::RepairFailed
        } else {
            TuiMode::Apply
        };

        let ctx = TuiLaunchContext {
            config: cfg,
            config_yaml: cfg_yaml,
            config_path: cfg_path,
            save_config_path,
            config_origin: origin,
            layout,
            env,
            cancel,
            theme: Theme::resolve_from_env(Some(theme_choice)),
            os_label: read_os_label(Path::new(OS_RELEASE_PATH)),
            passwd_entries: selectable_accounts,
            selected_users: initial_users,
            only: effective_only,
            skip: args.skip.clone(),
            fail_fast: args.fail_fast,
            force: effective_force,
            restore_config: effective_restore,
            accept_drift: effective_accept_drift,
            no_upgrade: effective_no_upgrade,
            verbose: args.verbose,
            purge: effective_purge,
            cli_users_explicit: effective_cli_users_explicit,
            holds_run_lock: true,
            is_root: is_root(),
            inventory_load_state: inv_state,
            run_id,
            executable: current_executable_name(),
            log_sink,
            deferred_log,
            deferred_self_install: if needs_setup {
                pending_self_install
            } else {
                None
            },
            update_notice,
            mouse_enabled: !args.no_mouse,
        };
        return Ok(run_tui(tui_mode, ctx)?);
    }

    if needs_setup {
        if !args.yes && !is_stdin_tty {
            return Err(anyhow!(
                "First-run configuration needs a terminal. For automation use: sudo vm-init --yes --user root --features shell"
            ));
        }
        let passwd = load_passwd_entries(Path::new(PASSWD_PATH))?;
        let default_users = if args.all_users {
            resolve_accounts(
                &AccountSelection {
                    all_users: true,
                    cli_users: Vec::new(),
                    config_users: Vec::new(),
                },
                &passwd,
                None,
                "",
            )?
            .into_iter()
            .map(|u| u.name)
            .collect()
        } else {
            args.users.clone()
        };
        let dest_path = explicit_cfg
            .clone()
            .unwrap_or_else(|| layout.config_dir.join("vm-init.yml"));
        let is_template = origin == ConfigOrigin::EmbeddedDefault;
        let mut reader = StdinPrompt::new();
        let mut stdout = io::stdout();
        let outcome = run_plain_setup_wizard(
            &SetupWizardRequest {
                base_config: &cfg,
                is_template,
                dest_path: &dest_path,
                passwd_entries: &passwd,
                default_users,
                initial_features: args.features.clone(),
                yes: args.yes,
                run_id: &run_id,
                timeout: env.prompt_timeout,
                only: &effective_only,
                skip: &args.skip,
                force: effective_force,
                no_upgrade: effective_no_upgrade,
            },
            &mut reader,
            &mut stdout,
        )?;
        match outcome {
            SetupWizardOutcome::Confirmed {
                config,
                users,
                saved_path,
                ..
            } => {
                if let Some(ref self_install) = pending_self_install {
                    let _ = install_self_if_standalone(
                        &layout,
                        &self_install.exe,
                        &self_install.forge_url,
                        &self_install.repo,
                        &self_install.version,
                        &cancel,
                    )?;
                }
                cfg = *config;
                cfg_path = Some(saved_path);
                origin = ConfigOrigin::SavedConfiguration;
                target_users = Some(users);
            }
            SetupWizardOutcome::Cancelled | SetupWizardOutcome::TimedOut => return Ok(0),
        }
    }

    let passwd_all = load_passwd_entries(Path::new(PASSWD_PATH)).unwrap_or_default();
    let inv_state = load_inventory_state(&layout, &passwd_all);
    let resolved_users = match target_users {
        Some(users) => users,
        None => maybe_resolve_users(args, &cfg, &effective_only, &args.skip, &inv_state)?,
    };

    let use_color = detect_color(is_stdout_tty);
    let use_unicode = detect_unicode();
    let progress = effective_progress(args, &env);

    let mut protected = vec![
        layout.state_file.clone(),
        Inventory::path(&layout.state_dir),
    ];
    if let Some(ref p) = cfg_path {
        protected.push(p.clone());
    }
    if let Ok(exe) = std::env::current_exe() {
        protected.push(exe);
    }
    let log_sink = open_log_sink(args, &layout, &run_id, RunMode::Apply, &protected);
    let log_path = log_sink.as_ref().map(|s| s.path().to_path_buf());

    let (tx, rx) = unbounded();
    let mut plain = PlainSink::new(
        Box::new(io::stdout()),
        PlainSinkOptions {
            use_color,
            use_unicode,
            progress,
            verbose: args.verbose,
            mode: RunMode::Apply,
        },
    );
    plain.print_banner(VERSION);
    let forge = ForgeClient::new(env.clone(), cancel.clone(), Redactor::from_env());
    print_passive_update_notice(&layout, &forge, forge_ref, &mut io::stdout());
    let mut sinks: Vec<Box<dyn EventSink>> = vec![Box::new(plain)];
    if let Some(log) = log_sink {
        sinks.push(Box::new(log));
    }
    let handle = EventDispatcher::new(sinks).spawn(rx);

    let runner =
        build_real_system(env.clone(), cancel.clone(), args.verbose).with_events(tx.clone());
    let forge = forge.with_events(tx.clone());

    let mut orch = Orchestrator::new(
        &runner,
        Some(&forge),
        layout,
        cfg,
        resolved_users.clone(),
        ModuleFlags {
            force: effective_force,
            no_upgrade: effective_no_upgrade,
            restore_config: effective_restore,
            accept_drift: effective_accept_drift,
            dry_run: false,
            verify: false,
            verbose: args.verbose,
            purge: effective_purge,
            cli_users_explicit: effective_cli_users_explicit,
        },
        effective_only,
        args.skip.clone(),
        args.fail_fast,
        cancel.clone(),
    )
    .with_events(tx)
    .with_run_id(run_id)
    .with_config_path(cfg_path.clone())
    .with_config_origin(origin.as_str())
    .with_executable(current_executable_name())
    .with_env_config(env)
    .with_passwd_entries(passwd_all);

    let summary = orch.run_apply();
    drop(orch);
    drop(runner);
    drop(forge);
    let _ = handle.join();
    let summary = summary?;

    let mut plain = PlainSink::new(
        Box::new(io::stdout()),
        PlainSinkOptions {
            use_color,
            use_unicode,
            progress,
            verbose: args.verbose,
            mode: RunMode::Apply,
        },
    );
    plain.render_summary(
        &summary,
        log_path.as_deref(),
        &RetryContext {
            executable: current_executable_name(),
            config_path: cfg_path,
            target_users: if effective_cli_users_explicit {
                resolved_users.iter().map(|u| u.name.clone()).collect()
            } else {
                Vec::new()
            },
            force: effective_force,
            restore_config: effective_restore,
            accept_drift: effective_accept_drift,
            no_upgrade: effective_no_upgrade,
            verbose: args.verbose,
        },
    );

    Ok(summary.exit_code)
}
