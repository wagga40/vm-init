use std::fs;
use std::io::ErrorKind;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use anyhow::Result;
use crossbeam_channel::Sender;

use crate::config::ModuleId;
use crate::events::{AppEvent, LogLevel};
use crate::inventory::Inventory;
use crate::layout::write_atomic_file;
use crate::modules::dns::{dns_restore_state, replace_symlink};
use crate::modules::ModuleError;
use crate::runtime::CommandRunner;
use crate::state::StateStore;

const DEFAULT_FALLBACK_DNS: &str = "1.1.1.1 9.9.9.9";
const STUB_RESOLV_TARGET: &str = "/run/systemd/resolve/stub-resolv.conf";

pub(crate) const MANAGED_DNS_FILES: [&str; 5] = [
    "/etc/systemd/system/dnsproxy.service",
    "/etc/systemd/system/vm-init-dns-pin.service",
    "/etc/systemd/system/systemd-resolved.service.d/10-vm-init-dnsproxy.conf",
    "/etc/systemd/resolved.conf.d/99-vm-init-dnsproxy.conf",
    "/usr/local/sbin/vm-init-dns-pin",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoverDnsArgs {
    pub iface: Option<String>,
    pub with_fallback: bool,
    pub fallback: Option<String>,
}

/// Offline DNS recovery requiring zero YAML config and zero network access.
/// Restores `<state_dir>/dns-original` when present, or removes vm-init DNS overrides
/// and optionally installs validated fallback resolvers.
pub fn recover_dns(
    state_dir: &Path,
    runner: &dyn CommandRunner,
    args: &RecoverDnsArgs,
    system_root: Option<&Path>,
    events: Option<&Sender<AppEvent>>,
) -> Result<()> {
    let use_fallback = args.with_fallback || args.fallback.is_some();
    let validated_fallback = if use_fallback {
        let raw = args.fallback.as_deref().unwrap_or(DEFAULT_FALLBACK_DNS);
        Some(parse_fallback_ips(raw)?)
    } else {
        None
    };

    ensure_commands(runner, &["systemctl", "getent"])?;

    let orig_snapshot = state_dir.join("dns-original");
    if orig_snapshot.is_dir() {
        emit_log(
            events,
            LogLevel::Step,
            "Restoring the DNS configuration from before vm-init",
        );
        if dns_restore_state(&orig_snapshot, runner).is_ok()
            && runner
                .probe("getent", &["hosts", "example.com"])
                .is_ok_and(|o| o.success())
        {
            cleanup_after_recovery(state_dir, system_root, events)?;
            emit_log(events, LogLevel::Ok, "DNS recovery complete.");
            emit_log(
                events,
                LogLevel::Info,
                "Set dns.enabled: false before applying this configuration again.",
            );
            return Ok(());
        }
        if !use_fallback {
            return Err(ModuleError::VerificationFailed(
                "Restored DNS could not be verified. Retry with --with-fallback.".to_string(),
            )
            .into());
        }
    }

    ensure_commands(runner, &["resolvectl", "ip"])?;

    emit_log(events, LogLevel::Step, "Removing vm-init DNS overrides");
    let _ = runner.probe(
        "systemctl",
        &["disable", "--now", "dnsproxy", "vm-init-dns-pin"],
    );

    for suffix in MANAGED_DNS_FILES {
        let path = root_join(system_root, suffix);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(source) => {
                return Err(ModuleError::Io { path, source }.into());
            }
        }
    }

    if let Some(ref iface) = args.iface {
        let out = runner.probe("resolvectl", &["revert", iface])?;
        if !out.success() {
            return Err(ModuleError::CommandFailed {
                command: format!("resolvectl revert {iface}"),
                message: out.stderr.trim().to_string(),
            }
            .into());
        }
    } else {
        let link_out = runner.probe("ip", &["-o", "link", "show"])?;
        if !link_out.success() {
            return Err(ModuleError::CommandFailed {
                command: "ip -o link show".to_string(),
                message: link_out.stderr.trim().to_string(),
            }
            .into());
        }
        for link in parse_non_loopback_links(&link_out.stdout) {
            let out = runner.probe("resolvectl", &["revert", &link])?;
            if !out.success() {
                return Err(ModuleError::CommandFailed {
                    command: format!("resolvectl revert {link}"),
                    message: out.stderr.trim().to_string(),
                }
                .into());
            }
        }
    }

    if use_fallback {
        let servers = validated_fallback
            .unwrap_or_else(|| vec![IpAddr::from([1, 1, 1, 1]), IpAddr::from([9, 9, 9, 9])]);
        let joined = servers
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        let recovery_path = root_join(
            system_root,
            "/etc/systemd/resolved.conf.d/00-recovery-dns.conf",
        );
        if let Some(parent) = recovery_path.parent() {
            fs::create_dir_all(parent).map_err(|source| ModuleError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let body = format!("[Resolve]\nDNS={joined}\nFallbackDNS=\n");
        write_atomic_file(&recovery_path, body.as_bytes(), 0o644).map_err(|source| {
            ModuleError::Io {
                path: recovery_path,
                source,
            }
        })?;
    }

    run_probe_checked(runner, "systemctl", &["daemon-reload"])?;
    let _ = runner.probe("systemctl", &["reset-failed", "systemd-resolved"]);
    run_probe_checked(
        runner,
        "systemctl",
        &["enable", "--now", "systemd-resolved"],
    )?;
    let _ = runner.probe("systemctl", &["reset-failed", "systemd-resolved"]);
    run_probe_checked(runner, "systemctl", &["restart", "systemd-resolved"])?;
    replace_symlink(
        &root_join(system_root, "/etc/resolv.conf"),
        STUB_RESOLV_TARGET,
    )?;

    if !runner
        .probe("getent", &["hosts", "example.com"])
        .is_ok_and(|o| o.success())
    {
        return Err(ModuleError::VerificationFailed(
            "Name resolution is still failing".to_string(),
        )
        .into());
    }

    cleanup_after_recovery(state_dir, system_root, events)?;
    emit_log(events, LogLevel::Ok, "DNS recovery complete.");
    emit_log(
        events,
        LogLevel::Info,
        "Set dns.enabled: false before applying this configuration again.",
    );
    Ok(())
}

fn cleanup_after_recovery(
    state_dir: &Path,
    system_root: Option<&Path>,
    events: Option<&Sender<AppEvent>>,
) -> Result<()> {
    let baselines_dir = state_dir.join("baselines");
    for file in [
        baselines_dir.join("dns.configuration.json"),
        baselines_dir.join("dns.configuration.json.pending"),
    ] {
        remove_file_if_exists(&file)?;
    }

    let orig_snapshot = state_dir.join("dns-original");
    match fs::remove_dir_all(&orig_snapshot) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(source) => {
            return Err(ModuleError::Io {
                path: orig_snapshot,
                source,
            }
            .into());
        }
    }

    let dnsproxy_path = root_join(system_root, "/usr/local/bin/dnsproxy");
    let inv_path = Inventory::path(state_dir);
    match fs::read_to_string(&inv_path) {
        Ok(raw) => match serde_json::from_str::<Inventory>(&raw) {
            Ok(mut inv) if inv.schema_version == crate::inventory::INVENTORY_SCHEMA_VERSION => {
                if inv.dns.installed_dnsproxy {
                    remove_file_if_exists(&dnsproxy_path)?;
                }
                inv.dns.managed = false;
                inv.dns.recovered = true;
                inv.dns.installed_dnsproxy = false;
                inv.dns.installed_systemd_resolved = false;
                inv.save(state_dir).map_err(|err| {
                    ModuleError::VerificationFailed(format!("Failed to update inventory: {err}"))
                })?;
            }
            Ok(inv) => {
                emit_log(
                    events,
                    LogLevel::Warn,
                    &format!(
                        "Unsupported inventory schema_version {}; leaving {} untouched",
                        inv.schema_version,
                        dnsproxy_path.display()
                    ),
                );
            }
            Err(err) => {
                emit_log(
                    events,
                    LogLevel::Warn,
                    &format!(
                        "Could not parse inventory.json ({err}); leaving {} untouched",
                        dnsproxy_path.display()
                    ),
                );
            }
        },
        Err(err) if err.kind() == ErrorKind::NotFound => {
            // Legacy v2.0.x host without inventory.json: remove dnsproxy if present.
            remove_file_if_exists(&dnsproxy_path)?;
        }
        Err(err) => {
            emit_log(
                events,
                LogLevel::Warn,
                &format!(
                    "Could not read inventory.json ({err}); leaving {} untouched",
                    dnsproxy_path.display()
                ),
            );
        }
    }

    let state_path = state_dir.join("state");
    if state_path.is_file() {
        let state = StateStore::open(state_path);
        if state.get("module.dns.status").is_some() {
            let _ = state.set("module.dns.status", "removed");
        }
    }
    Ok(())
}

fn remove_file_if_exists(path: &Path) -> Result<()> {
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

fn parse_fallback_ips(raw: &str) -> Result<Vec<IpAddr>> {
    let mut ips = Vec::new();
    for token in raw.split_whitespace() {
        let addr: IpAddr = token.parse().map_err(|_| {
            ModuleError::VerificationFailed(format!(
                "Fallback DNS must contain valid IP addresses (got '{token}')"
            ))
        })?;
        ips.push(addr);
    }
    if ips.is_empty() {
        return Err(ModuleError::VerificationFailed(
            "Fallback DNS must contain at least one IP address".to_string(),
        )
        .into());
    }
    Ok(ips)
}

pub(crate) fn parse_non_loopback_links(output: &str) -> Vec<String> {
    let mut links = Vec::new();
    for line in output.lines() {
        let Some(after_idx) = line.split(": ").nth(1) else {
            continue;
        };
        let iface = after_idx.split('@').next().unwrap_or("").trim();
        if !iface.is_empty() && iface != "lo" {
            links.push(iface.to_string());
        }
    }
    links
}

fn ensure_commands(runner: &dyn CommandRunner, cmds: &[&str]) -> Result<()> {
    let missing: Vec<&str> = cmds
        .iter()
        .copied()
        .filter(|cmd| !runner.is_installed(cmd))
        .collect();
    if !missing.is_empty() {
        return Err(ModuleError::MissingCommand(missing.join(" ")).into());
    }
    Ok(())
}

fn run_probe_checked(runner: &dyn CommandRunner, program: &str, args: &[&str]) -> Result<()> {
    let out = runner.probe(program, args)?;
    if !out.success() {
        return Err(ModuleError::CommandFailed {
            command: format!("{program} {}", args.join(" ")),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }
    Ok(())
}

fn root_join(root: Option<&Path>, abs: &str) -> PathBuf {
    match root {
        Some(base) => base.join(abs.trim_start_matches('/')),
        None => PathBuf::from(abs),
    }
}

fn emit_log(events: Option<&Sender<AppEvent>>, level: LogLevel, message: &str) {
    if let Some(tx) = events {
        let _ = tx.send(AppEvent::LogLine {
            module: Some(ModuleId::Dns),
            level,
            message: message.to_string(),
        });
    }
}
