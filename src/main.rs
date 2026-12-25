use std::fs;
use std::io::IsTerminal;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use vm_init::cli::{
    parse_args, render_help, render_recover_dns_help, Action, RepairTarget, VERSION,
};
use vm_init::layout::{validate_prefix, Layout, DEFAULT_BIN_DIR, DEFAULT_PREFIX};
use vm_init::modules::recover_dns::{recover_dns, RecoverDnsArgs};
use vm_init::modules::ufw::{confirm_firewall, detect_ssh_connection, internal_ufw_rollback};
use vm_init::runtime::{Cancellation, EnvConfig, FileLock, RealSystem, Redactor};

fn detect_color() -> bool {
    if std::env::var_os("VM_INIT_FORCE_COLOR").is_some_and(|v| v == "1") {
        return true;
    }
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    let vm_no_color = std::env::var_os("VM_INIT_NO_COLOR").is_some_and(|v| v == "1");
    !no_color && !vm_no_color && std::io::stdout().is_terminal()
}

fn detect_unicode() -> bool {
    for key in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Some(val) = std::env::var_os(key) {
            let lower = val.to_string_lossy().to_ascii_lowercase();
            if lower.contains("utf-8") || lower.contains("utf8") {
                return true;
            }
        }
    }
    false
}

fn is_root() -> bool {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

fn resolve_layout_from_env() -> Result<Layout, String> {
    let prefix = std::env::var_os("VM_INIT_PREFIX")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_PREFIX));
    validate_prefix(&prefix).map_err(|e| e.to_string())?;
    let bin_dir = std::env::var_os("VM_INIT_BIN_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_BIN_DIR));
    let no_symlink = std::env::var_os("VM_INIT_NO_SYMLINK").is_some_and(|v| v == "1");
    Ok(Layout::new(prefix, bin_dir, no_symlink, None))
}

fn build_real_system(verbose: bool) -> Result<RealSystem, String> {
    let env = EnvConfig::from_env_and_validate().map_err(|e| e.to_string())?;
    Ok(RealSystem::new(env, Cancellation::new(), Redactor::from_env()).with_verbose(verbose))
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args_os()) {
        Ok(args) => args,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(1);
        }
    };

    let use_color = detect_color();
    let use_unicode = detect_unicode();

    match args.action {
        Action::Help { repair_dns: true } => {
            print!("{}", render_recover_dns_help(use_color));
            ExitCode::SUCCESS
        }
        Action::Help { repair_dns: false } => {
            print!("{}", render_help(use_color, use_unicode));
            ExitCode::SUCCESS
        }
        Action::Version => {
            println!("vm-init {VERSION}");
            ExitCode::SUCCESS
        }
        Action::InternalWriteUserFile(dest) => {
            match vm_init::runtime::user_exec::internal_write_user_file(
                &dest,
                std::io::stdin().lock(),
            ) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("{err}");
                    ExitCode::from(1)
                }
            }
        }
        Action::InternalUfwRollback(snapshot) => {
            let layout = match resolve_layout_from_env() {
                Ok(l) => l,
                Err(err) => {
                    eprintln!("{err}");
                    return ExitCode::from(1);
                }
            };
            let state_dir = if std::env::var_os("VM_INIT_PREFIX").is_some_and(|v| !v.is_empty()) {
                layout.state_dir
            } else {
                snapshot
                    .parent()
                    .map(PathBuf::from)
                    .unwrap_or(layout.state_dir)
            };
            let runner = match build_real_system(args.verbose) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("{err}");
                    return ExitCode::from(1);
                }
            };
            match internal_ufw_rollback(&state_dir, &snapshot, &runner, Duration::from_secs(60)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("{err}");
                    ExitCode::from(1)
                }
            }
        }
        Action::ConfirmFirewall => {
            if !is_root() {
                eprintln!("Run this command as root (sudo vm-init confirm-firewall)");
                return ExitCode::from(1);
            }
            let layout = match resolve_layout_from_env() {
                Ok(l) => l,
                Err(err) => {
                    eprintln!("{err}");
                    return ExitCode::from(1);
                }
            };
            let runner = match build_real_system(args.verbose) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("{err}");
                    return ExitCode::from(1);
                }
            };
            let ssh_conn = detect_ssh_connection();
            match confirm_firewall(&layout.state_dir, &runner, ssh_conn.as_deref(), None) {
                Ok(()) => {
                    println!("Firewall changes kept.");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("{err}");
                    ExitCode::from(1)
                }
            }
        }
        Action::Repair(RepairTarget::Dns) => {
            if !is_root() {
                eprintln!("Run as root: sudo vm-init repair dns");
                return ExitCode::from(1);
            }
            let layout = match resolve_layout_from_env() {
                Ok(l) => l,
                Err(err) => {
                    eprintln!("{err}");
                    return ExitCode::from(1);
                }
            };
            if let Err(err) = fs::create_dir_all(&layout.state_dir) {
                eprintln!("{err}");
                return ExitCode::from(1);
            }
            if let Err(err) =
                fs::set_permissions(&layout.state_dir, fs::Permissions::from_mode(0o700))
            {
                eprintln!("{err}");
                return ExitCode::from(1);
            }
            let _run_lock = match FileLock::try_acquire(&layout.state_dir.join("run.lock")) {
                Ok(guard) => guard,
                Err(err) => {
                    eprintln!("{err}");
                    return ExitCode::from(1);
                }
            };
            let runner = match build_real_system(args.verbose) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("{err}");
                    return ExitCode::from(1);
                }
            };
            let recover_args = RecoverDnsArgs {
                iface: args.iface,
                with_fallback: args.with_fallback,
                fallback: args.fallback,
            };
            match recover_dns(&layout.state_dir, &runner, &recover_args, None, None) {
                Ok(()) => {
                    println!("DNS recovery complete.");
                    println!("Set dns.enabled: false before applying this configuration again.");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("{err}");
                    ExitCode::from(1)
                }
            }
        }
        other => {
            eprintln!("Action not yet implemented: {other:?}");
            ExitCode::from(1)
        }
    }
}
