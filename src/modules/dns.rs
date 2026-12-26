use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use regex::Regex;
use serde_json::{Map, Value};
use tempfile::{tempdir, Builder};

use crate::config::ModuleId;
use crate::events::{LogLevel, NoteKind};
use crate::forge::ChecksumOutcome;
use crate::layout::write_atomic_file;
use crate::modules::recover_dns::{parse_non_loopback_links, MANAGED_DNS_FILES};
use crate::modules::{
    apt_is_installed, apt_remove_packages, copy_entry_preserving, is_pkg_protected,
    protected_apt_packages, require_commands, restore_paths, snapshot_paths, Module, ModuleCtx,
    ModuleError, ModuleOutcome,
};
use crate::reconcile::diff::{diff_file_content, observe_path_for_diff, FileObservation};
use crate::reconcile::file::file_value;
use crate::reconcile::{DriftDetails, DriftField, DriftFileDiff, ReconcileAction, ResourceState};
use crate::runtime::CommandRunner;

const DNS_KEY: &str = "dns.configuration";
const DNSPROXY_REPO: &str = "AdguardTeam/dnsproxy";
const STUB_RESOLV_TARGET: &str = "/run/systemd/resolve/stub-resolv.conf";
const RECOVERY_DROPIN_PATH: &str = "/etc/systemd/resolved.conf.d/00-recovery-dns.conf";
const ROUTING_DROPIN_FILES: [&str; 2] = [
    "/etc/systemd/system/systemd-resolved.service.d/10-vm-init-dnsproxy.conf",
    "/etc/systemd/resolved.conf.d/99-vm-init-dnsproxy.conf",
];

pub(crate) const DNS_CONFIG_PATHS: [&str; 6] = [
    "/etc/resolv.conf",
    "/etc/systemd/system/dnsproxy.service",
    "/etc/systemd/system/vm-init-dns-pin.service",
    "/etc/systemd/system/systemd-resolved.service.d/10-vm-init-dnsproxy.conf",
    "/etc/systemd/resolved.conf.d/99-vm-init-dnsproxy.conf",
    "/usr/local/sbin/vm-init-dns-pin",
];

pub(crate) const DNS_SNAPSHOT_PATHS: [&str; 8] = [
    "/etc/resolv.conf",
    "/etc/systemd/system/dnsproxy.service",
    "/etc/systemd/system/vm-init-dns-pin.service",
    "/etc/systemd/system/systemd-resolved.service.d/10-vm-init-dnsproxy.conf",
    "/etc/systemd/resolved.conf.d/99-vm-init-dnsproxy.conf",
    "/etc/systemd/resolved.conf.d/00-recovery-dns.conf",
    "/usr/local/sbin/vm-init-dns-pin",
    "/usr/local/bin/dnsproxy",
];

const DNS_SERVICES: [&str; 3] = ["dnsproxy", "systemd-resolved", "vm-init-dns-pin"];
const DNS_SNAPSHOT_SERVICES: [&str; 3] = ["dnsproxy", "vm-init-dns-pin", "systemd-resolved"];

const DNS_PIN_SCRIPT: &str = r#"#!/bin/sh
# vm-init-dns-pin -- Pin default-route links to the local dnsproxy.
# Installed by modules/dns.sh and run once on every boot via
# vm-init-dns-pin.service so that DHCP-supplied per-link DNS settings can't
# bypass the global "DNS=127.0.0.1:5353 / Domains=~." config in
# systemd-resolved. Idempotent; safe to run by hand.
#
# Usage: vm-init-dns-pin [<addr[:port]>]
#   default target: ${VM_INIT_DNS_TARGET:-127.0.0.1:5353}
set -e
TARGET="${1:-${VM_INIT_DNS_TARGET:-127.0.0.1:5353}}"
command -v resolvectl >/dev/null 2>&1 || exit 0
links=$( { ip -4 route show default 2>/dev/null | awk '/^default /{print $5}'
           ip -6 route show default 2>/dev/null | awk '/^default /{print $5}'; } \
         | sort -u )
[ -z "$links" ] && exit 0
for iface in $links; do
  resolvectl dns "$iface" "$TARGET" >/dev/null 2>&1 || true
  resolvectl domain "$iface" '~.' >/dev/null 2>&1 || true
done
"#;

pub struct DnsModule;

impl Module for DnsModule {
    fn id(&self) -> ModuleId {
        ModuleId::Dns
    }

    fn description(&self) -> &'static str {
        "Configure DoH/DoT privacy DNS via dnsproxy and systemd-resolved"
    }

    fn inspect(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        let stage = tempdir().map_err(|source| ModuleError::Io {
            path: std::env::temp_dir(),
            source,
        })?;
        let _ = dns_prepare(ctx, stage.path())?;
        Ok(())
    }

    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let target = dns_target(&ctx.config.dns.listen_address, ctx.config.dns.listen_port);
        Ok(vec![
            format!("Upstream: {}", ctx.config.dns.server),
            format!("Local listener: {target}"),
            format!("Bootstrap: {}", ctx.config.dns.bootstrap.join(", ")),
        ])
    }

    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        require_commands(ctx, ModuleId::Dns, &["dpkg", "systemctl", "getent", "ss"])?;
        let stage = tempdir().map_err(|source| ModuleError::Io {
            path: std::env::temp_dir(),
            source,
        })?;
        let (action, desired, observed) = dns_prepare(ctx, stage.path())?;
        if action == ReconcileAction::Drift {
            return Ok(ModuleOutcome::Drift);
        }
        if action == ReconcileAction::AcceptedDrift {
            ctx.inventory.dns.managed = true;
            ctx.emit_log(
                Some(ModuleId::Dns),
                LogLevel::Ok,
                "Accepted local DNS drift preserved",
            );
            return Ok(ctx.outcome_since(ModuleId::Dns, note_start));
        }
        if action == ReconcileAction::Unchanged && !ctx.flags.should_force() {
            for service in DNS_SERVICES {
                if !is_service_active(ctx.runner, service) {
                    let _ = ctx.runner.probe("systemctl", &["reset-failed", service]);
                    let out = ctx.runner.probe("systemctl", &["start", service])?;
                    if !out.success() {
                        return Err(ModuleError::CommandFailed {
                            command: format!("systemctl start {service}"),
                            message: out.stderr.trim().to_string(),
                        }
                        .into());
                    }
                    ctx.reconciler.report(
                        ModuleId::Dns,
                        &format!("dns.runtime.{service}"),
                        None,
                        ResourceState::InSync,
                        "active",
                        "active",
                        "service started",
                        true,
                    );
                }
            }
            if !verify_dns(ctx)? {
                return Err(
                    ModuleError::VerificationFailed("DNS verification failed".to_string()).into(),
                );
            }
            ctx.reconciler
                .accept(ModuleId::Dns, DNS_KEY, None, &desired, &observed, false)?;
            ctx.inventory.dns.managed = true;
            ctx.inventory.dns.recovered = false;
            ctx.emit_log(
                Some(ModuleId::Dns),
                LogLevel::Ok,
                "DNS configuration unchanged",
            );
            return Ok(ctx.outcome_since(ModuleId::Dns, note_start));
        }

        let had_dnsproxy = ctx.runner.is_installed("dnsproxy");
        let had_dig = ctx.runner.is_installed("dig");

        ctx.reconciler.begin(DNS_KEY, &desired, &observed)?;
        let state_dir = ctx.layout.state_dir.clone();
        fs::create_dir_all(&state_dir).map_err(|source| ModuleError::Io {
            path: state_dir.clone(),
            source,
        })?;
        let snapshot = Builder::new()
            .prefix("dns-transaction.")
            .tempdir_in(&state_dir)
            .map_err(|source| ModuleError::Io {
                path: state_dir.clone(),
                source,
            })?
            .keep();
        if let Err(err) = dns_save_state(&snapshot, ctx.system_root.as_deref(), ctx.runner) {
            let _ = fs::remove_dir_all(&snapshot);
            return Err(err);
        }

        let orig_path = state_dir.join("dns-original");
        let mut created_original = false;

        let res: Result<()> = (|| {
            if let Err(err) = install_dnsproxy_binary(ctx) {
                ctx.emit_log(
                    Some(ModuleId::Dns),
                    LogLevel::Fail,
                    "DoH/DoT is NOT active: dnsproxy could not be installed",
                );
                return Err(err);
            }
            if ensure_systemd_resolved(ctx)? {
                ctx.inventory.dns.installed_systemd_resolved = true;
            }
            if !had_dig {
                let out = ctx.runner.run_apt(&["install", "-y", "-q", "dnsutils"])?;
                if !out.success() {
                    return Err(ModuleError::CommandFailed {
                        command: "apt-get install -y -q dnsutils".to_string(),
                        message: out.stderr.trim().to_string(),
                    }
                    .into());
                }
                ctx.inventory.dns.installed_dnsutils = true;
            }
            configure_dns(ctx, stage.path(), &desired, &observed)?;
            dns_verify_routing(
                ctx,
                &ctx.config.dns.listen_address,
                ctx.config.dns.listen_port,
                &ctx.config.dns.server,
                &ctx.config.dns.bootstrap,
            )?;

            if !verify_dns(ctx)? {
                return Err(ModuleError::VerificationFailed(
                    "DNS post-apply verification failed".to_string(),
                )
                .into());
            }

            if !orig_path.is_dir() {
                copy_entry_preserving(&snapshot, &orig_path).map_err(|source| ModuleError::Io {
                    path: orig_path.clone(),
                    source,
                })?;
                created_original = true;
            }
            ctx.reconciler
                .accept(ModuleId::Dns, DNS_KEY, None, &desired, &desired, true)?;
            Ok(())
        })();

        if let Err(err) = res {
            if created_original {
                let _ = fs::remove_dir_all(&orig_path);
            }
            ctx.emit_log(
                Some(ModuleId::Dns),
                LogLevel::Warn,
                "DNS setup failed; restoring the previous configuration",
            );
            match dns_restore_state(&snapshot, ctx.runner) {
                Ok(()) => {
                    ctx.emit_log(
                        Some(ModuleId::Dns),
                        LogLevel::Ok,
                        "Previous DNS configuration restored",
                    );
                    let _ = fs::remove_dir_all(&snapshot);
                }
                Err(rb_err) => {
                    ctx.emit_log(
                        Some(ModuleId::Dns),
                        LogLevel::Fail,
                        format!(
                            "Automatic DNS restoration failed ({rb_err}); backup retained at {}",
                            snapshot.display()
                        ),
                    );
                }
            }
            return Err(err);
        }

        let _ = fs::remove_dir_all(&snapshot);
        ctx.inventory.dns.managed = true;
        ctx.inventory.dns.recovered = false;
        ctx.inventory.dns.installed_dnsproxy |= !had_dnsproxy;
        ctx.emit_log(
            Some(ModuleId::Dns),
            LogLevel::Ok,
            format!("DNS routing verified through {}", ctx.config.dns.server),
        );
        ctx.add_note(
            NoteKind::Info,
            ModuleId::Dns,
            "-",
            "DNS now goes through dnsproxy. If it breaks: sudo vm-init repair dns --with-fallback",
        );
        Ok(ctx.outcome_since(ModuleId::Dns, note_start))
    }

    fn verify(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        verify_dns(ctx)
    }

    fn inspect_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        if is_already_recovered(ctx) {
            if has_recovery_cleanup_artifacts(ctx)? {
                ctx.reconciler.report(
                    ModuleId::Dns,
                    DNS_KEY,
                    None,
                    ResourceState::Pending,
                    "absent",
                    "present",
                    "pending cleanup after recovery",
                    false,
                );
            }
            return Ok(());
        }
        let _ = inspect_dns_remove(ctx)?;
        Ok(())
    }

    fn plan_remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        if is_already_recovered(ctx) {
            if ctx.runner.is_installed("systemctl")
                && (is_service_active(ctx.runner, "vm-init-dns-pin")
                    || is_service_enabled(ctx.runner, "vm-init-dns-pin"))
            {
                lines.push("- Disable and stop vm-init-dns-pin service".to_string());
            }
            for suffix in MANAGED_DNS_FILES {
                let path = ctx.system_path(suffix);
                if path.exists() || fs::symlink_metadata(&path).is_ok() {
                    lines.push(format!("- Remove {suffix}"));
                }
            }
            if ctx.inventory.dns.installed_dnsproxy
                && ctx.system_path("/usr/local/bin/dnsproxy").exists()
            {
                lines.push("- Remove /usr/local/bin/dnsproxy".to_string());
            }
            if ctx.layout.state_dir.join("dns-original").is_dir() {
                lines.push("- Remove saved dns-original snapshot".to_string());
            }
            if ctx
                .reconciler
                .baseline_path(DNS_KEY)
                .is_ok_and(|p| p.is_file())
            {
                lines.push("- Clear dns.configuration baseline".to_string());
            }
            if ctx.system_path(RECOVERY_DROPIN_PATH).is_file() {
                lines.push(
                    "DNS recovery override (00-recovery-dns.conf) will be preserved".to_string(),
                );
            }
        } else {
            if ctx.layout.state_dir.join("dns-original").is_dir() {
                lines.push("- Restore original DNS configuration from dns-original".to_string());
            } else {
                lines.push(
                    "- Remove managed DNS files and revert systemd-resolved links".to_string(),
                );
            }
            if ctx.inventory.dns.installed_dnsproxy {
                lines.push("- Remove /usr/local/bin/dnsproxy".to_string());
            }
        }
        if ctx.inventory.dns.installed_dnsutils {
            let protected = protected_apt_packages(ctx.config);
            if is_pkg_protected("dnsutils", &protected) {
                lines.push(
                    "Would keep protected package dnsutils (required by system or enabled module)"
                        .to_string(),
                );
            } else {
                let verb = if ctx.flags.purge { "Purge" } else { "Remove" };
                lines.push(format!("- {verb} package: dnsutils"));
            }
        }
        lines.push("systemd-resolved will not be uninstalled".to_string());
        Ok(lines)
    }

    fn remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        let note_start = ctx.notes.len();
        let state_dir = ctx.layout.state_dir.clone();
        let orig_path = state_dir.join("dns-original");

        if is_already_recovered(ctx) {
            if ctx.runner.is_installed("systemctl")
                && (is_service_active(ctx.runner, "vm-init-dns-pin")
                    || is_service_enabled(ctx.runner, "vm-init-dns-pin"))
            {
                let _ = ctx
                    .runner
                    .probe("systemctl", &["disable", "--now", "vm-init-dns-pin"]);
            }
            let mut removed_systemd_file = false;
            let mut removed_files = Vec::new();
            for suffix in MANAGED_DNS_FILES {
                if remove_file_if_exists(&ctx.system_path(suffix))? {
                    if suffix.starts_with("/etc/systemd/") {
                        removed_systemd_file = true;
                    }
                    removed_files.push(suffix);
                }
            }
            if removed_systemd_file && ctx.runner.is_installed("systemctl") {
                let out = ctx.runner.probe("systemctl", &["daemon-reload"])?;
                if !out.success() {
                    return Err(ModuleError::CommandFailed {
                        command: "systemctl daemon-reload".to_string(),
                        message: out.stderr.trim().to_string(),
                    }
                    .into());
                }
            }
            let mut removed_dnsproxy = false;
            if ctx.inventory.dns.installed_dnsproxy {
                removed_dnsproxy =
                    remove_file_if_exists(&ctx.system_path("/usr/local/bin/dnsproxy"))?;
            }
            remove_dir_if_exists(&orig_path)?;
            ctx.reconciler.remove_baseline(DNS_KEY)?;
            ctx.inventory.dns.installed_dnsproxy = false;
            ctx.inventory.dns.installed_systemd_resolved = false;
            ctx.inventory.dns.recovered = true;
            if ctx.inventory.dns.installed_dnsutils {
                let protected = protected_apt_packages(ctx.config);
                let report =
                    apt_remove_packages(ctx, ModuleId::Dns, &["dnsutils".to_string()], &protected)?;
                ctx.inventory.dns.installed_dnsutils =
                    !report.protected_blocked.is_empty() || !report.cascade_blocked.is_empty();
            }
            ctx.inventory.dns.managed = ctx.inventory.dns.installed_dnsutils;
            for suffix in removed_files {
                ctx.record_removed(ModuleId::Dns, suffix, None);
            }
            if removed_dnsproxy {
                ctx.record_removed(ModuleId::Dns, "/usr/local/bin/dnsproxy", None);
            }
            return Ok(ctx.outcome_since(ModuleId::Dns, note_start));
        }

        let action = inspect_dns_remove(ctx)?;
        if action == ReconcileAction::Drift {
            return Ok(ModuleOutcome::Drift);
        }

        require_commands(ctx, ModuleId::Dns, &["systemctl", "getent"])?;
        if !orig_path.is_dir() {
            require_commands(ctx, ModuleId::Dns, &["resolvectl", "ip"])?;
        }

        fs::create_dir_all(&state_dir).map_err(|source| ModuleError::Io {
            path: state_dir.clone(),
            source,
        })?;
        let snapshot = Builder::new()
            .prefix("dns-remove-transaction.")
            .tempdir_in(&state_dir)
            .map_err(|source| ModuleError::Io {
                path: state_dir.clone(),
                source,
            })?
            .keep();
        if let Err(err) = dns_save_state(&snapshot, ctx.system_root.as_deref(), ctx.runner) {
            let _ = fs::remove_dir_all(&snapshot);
            return Err(err);
        }

        let remove_dnsproxy_owned = ctx.inventory.dns.installed_dnsproxy;
        let remove_res: Result<bool> = (|| {
            let _ = ctx.runner.probe(
                "systemctl",
                &["disable", "--now", "dnsproxy", "vm-init-dns-pin"],
            );

            if orig_path.is_dir() {
                dns_restore_state(&orig_path, ctx.runner)?;
            } else {
                for suffix in MANAGED_DNS_FILES {
                    remove_file_if_exists(&ctx.system_path(suffix))?;
                }
                let link_out = ctx.runner.probe("ip", &["-o", "link", "show"])?;
                if !link_out.success() {
                    return Err(ModuleError::CommandFailed {
                        command: "ip -o link show".to_string(),
                        message: link_out.stderr.trim().to_string(),
                    }
                    .into());
                }
                for link in parse_non_loopback_links(&link_out.stdout) {
                    let out = ctx.runner.probe("resolvectl", &["revert", &link])?;
                    if !out.success() {
                        return Err(ModuleError::CommandFailed {
                            command: format!("resolvectl revert {link}"),
                            message: out.stderr.trim().to_string(),
                        }
                        .into());
                    }
                }
                for (prog, args) in [
                    ("systemctl", &["daemon-reload"][..]),
                    ("systemctl", &["reset-failed", "systemd-resolved"][..]),
                    ("systemctl", &["enable", "--now", "systemd-resolved"][..]),
                    ("systemctl", &["reset-failed", "systemd-resolved"][..]),
                    ("systemctl", &["restart", "systemd-resolved"][..]),
                ] {
                    let out = ctx.runner.probe(prog, args)?;
                    if !out.success() && args.first().copied() != Some("reset-failed") {
                        return Err(ModuleError::CommandFailed {
                            command: format!("{prog} {}", args.join(" ")),
                            message: out.stderr.trim().to_string(),
                        }
                        .into());
                    }
                }
                replace_symlink(&ctx.system_path("/etc/resolv.conf"), STUB_RESOLV_TARGET)?;
            }

            let mut removed_dnsproxy = false;
            if remove_dnsproxy_owned {
                removed_dnsproxy =
                    remove_file_if_exists(&ctx.system_path("/usr/local/bin/dnsproxy"))?;
            }

            if !ctx
                .runner
                .probe("getent", &["hosts", "example.com"])
                .is_ok_and(|o| o.success())
            {
                return Err(ModuleError::VerificationFailed(
                    "Name resolution failed after removing DNS configuration".to_string(),
                )
                .into());
            }
            Ok(removed_dnsproxy)
        })();

        let removed_dnsproxy = match remove_res {
            Ok(flag) => flag,
            Err(err) => {
                ctx.emit_log(
                    Some(ModuleId::Dns),
                    LogLevel::Warn,
                    "DNS removal failed; restoring the previous DNS configuration",
                );
                match dns_restore_state(&snapshot, ctx.runner) {
                    Ok(()) => {
                        ctx.emit_log(
                            Some(ModuleId::Dns),
                            LogLevel::Ok,
                            "Previous DNS configuration restored",
                        );
                        let _ = fs::remove_dir_all(&snapshot);
                    }
                    Err(rb_err) => {
                        ctx.emit_log(
                            Some(ModuleId::Dns),
                            LogLevel::Fail,
                            format!(
                                "Automatic DNS restoration failed ({rb_err}); backup retained at {}",
                                snapshot.display()
                            ),
                        );
                    }
                }
                return Err(err);
            }
        };

        let _ = fs::remove_dir_all(&snapshot);
        remove_dir_if_exists(&orig_path)?;
        ctx.reconciler.remove_baseline(DNS_KEY)?;
        ctx.inventory.dns.installed_dnsproxy = false;
        ctx.inventory.dns.installed_systemd_resolved = false;

        if ctx.inventory.dns.installed_dnsutils {
            let protected = protected_apt_packages(ctx.config);
            let report =
                apt_remove_packages(ctx, ModuleId::Dns, &["dnsutils".to_string()], &protected)?;
            ctx.inventory.dns.installed_dnsutils =
                !report.protected_blocked.is_empty() || !report.cascade_blocked.is_empty();
        }
        ctx.inventory.dns.managed = ctx.inventory.dns.installed_dnsutils;

        if removed_dnsproxy {
            ctx.record_removed(ModuleId::Dns, "/usr/local/bin/dnsproxy", None);
        } else {
            ctx.record_removed(ModuleId::Dns, "dns configuration", None);
        }
        Ok(ctx.outcome_since(ModuleId::Dns, note_start))
    }

    fn verify_absent(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        let mut ok = true;
        if ctx.runner.is_installed("systemctl") {
            for service in ["dnsproxy", "vm-init-dns-pin"] {
                let out = ctx
                    .runner
                    .probe("systemctl", &["is-active", "--quiet", service])?;
                if out.success() {
                    ctx.emit_log(
                        Some(ModuleId::Dns),
                        LogLevel::Fail,
                        format!("{service} service is still active"),
                    );
                    ok = false;
                }
            }
        }
        for suffix in MANAGED_DNS_FILES {
            let path = ctx.system_path(suffix);
            if path.exists() || fs::symlink_metadata(&path).is_ok() {
                ctx.emit_log(
                    Some(ModuleId::Dns),
                    LogLevel::Fail,
                    format!("{suffix} still exists"),
                );
                ok = false;
            }
        }
        if ctx.inventory.dns.installed_dnsproxy {
            let bin = ctx.system_path("/usr/local/bin/dnsproxy");
            if bin.exists() || fs::symlink_metadata(&bin).is_ok() {
                ctx.emit_log(
                    Some(ModuleId::Dns),
                    LogLevel::Fail,
                    "/usr/local/bin/dnsproxy still exists",
                );
                ok = false;
            }
        }
        if needs_dnsutils_remove(ctx)? {
            ctx.emit_log(
                Some(ModuleId::Dns),
                LogLevel::Fail,
                "dnsutils package is still installed",
            );
            ok = false;
        }
        if ok {
            ctx.emit_log(
                Some(ModuleId::Dns),
                LogLevel::Ok,
                "Managed DNS units, files, and owned artifacts absent",
            );
        }
        Ok(ok)
    }
}

/// Format a resolver endpoint for `systemd-resolved`, bracketing IPv6 addresses
/// when a non-default port is used.
pub fn dns_target(addr: &str, port: u16) -> String {
    if port == 53 {
        addr.to_string()
    } else if addr.contains(':') {
        format!("[{addr}]:{port}")
    } else {
        format!("{addr}:{port}")
    }
}

fn root_join(root: Option<&Path>, abs: &str) -> PathBuf {
    match root {
        Some(base) => base.join(abs.trim_start_matches('/')),
        None => PathBuf::from(abs),
    }
}

fn validate_upstream(upstream: &str) -> Result<()> {
    if upstream.starts_with("https://") || upstream.starts_with("tls://") {
        Ok(())
    } else {
        Err(ModuleError::VerificationFailed(
            "dns.server must be a full URL starting with https:// (DoH) or tls:// (DoT)"
                .to_string(),
        )
        .into())
    }
}

fn render_dns_to_stage(ctx: &ModuleCtx<'_>, stage_root: &Path) -> Result<()> {
    let upstream = &ctx.config.dns.server;
    validate_upstream(upstream)?;
    let listen_address = &ctx.config.dns.listen_address;
    let listen_port = ctx.config.dns.listen_port;
    let target = dns_target(listen_address, listen_port);

    let mut bootstrap_flags = String::new();
    for bs in &ctx.config.dns.bootstrap {
        if !bs.is_empty() {
            bootstrap_flags.push_str(&format!(" --bootstrap {bs}"));
        }
    }

    // Boot ordering matches v1 verbatim:
    // dnsproxy starts Before=systemd-resolved.service nss-lookup.target, while the
    // resolved drop-in pulls dnsproxy into resolved's boot transaction via Wants/After.
    let dnsproxy_unit = format!(
        "[Unit]\n\
         Description=DNS over HTTPS/TLS proxy (dnsproxy)\n\
         Documentation=https://github.com/AdguardTeam/dnsproxy\n\
         After=network.target\n\
         Before=systemd-resolved.service nss-lookup.target\n\
         Wants=nss-lookup.target\n\
         \n\
         [Service]\n\
         Type=exec\n\
         ExecStart=/usr/local/bin/dnsproxy --upstream={upstream} --listen={listen_address} --port={listen_port}{bootstrap_flags} --cache --upstream-mode=parallel\n\
         ExecStartPost=/bin/sh -c 'for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do ss -lunH \"sport = :{listen_port}\" 2>/dev/null | grep -q . && exit 0; sleep 0.2; done; exit 1'\n\
         Restart=on-failure\n\
         RestartSec=2\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    );
    write_stage_file(
        &root_join(Some(stage_root), "/etc/systemd/system/dnsproxy.service"),
        dnsproxy_unit.as_bytes(),
        0o644,
    )?;

    let resolved_dropin = format!(
        "[Resolve]\n\
         DNS=\n\
         DNS={target}\n\
         FallbackDNS=\n\
         Domains=~.\n\
         DNSStubListener=yes\n"
    );
    write_stage_file(
        &root_join(
            Some(stage_root),
            "/etc/systemd/resolved.conf.d/99-vm-init-dnsproxy.conf",
        ),
        resolved_dropin.as_bytes(),
        0o644,
    )?;

    let unit_dropin = "[Unit]\nWants=dnsproxy.service\nAfter=dnsproxy.service\n";
    write_stage_file(
        &root_join(
            Some(stage_root),
            "/etc/systemd/system/systemd-resolved.service.d/10-vm-init-dnsproxy.conf",
        ),
        unit_dropin.as_bytes(),
        0o644,
    )?;

    write_stage_file(
        &root_join(Some(stage_root), "/usr/local/sbin/vm-init-dns-pin"),
        DNS_PIN_SCRIPT.as_bytes(),
        0o755,
    )?;

    let pin_unit = format!(
        "[Unit]\n\
         Description=Pin per-link DNS to local dnsproxy (vm-init)\n\
         Documentation=https://github.com/wagga40/vm-init\n\
         After=network-online.target dnsproxy.service systemd-resolved.service\n\
         Wants=network-online.target dnsproxy.service systemd-resolved.service\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart=/usr/local/sbin/vm-init-dns-pin {target}\n\
         RemainAfterExit=yes\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    );
    write_stage_file(
        &root_join(
            Some(stage_root),
            "/etc/systemd/system/vm-init-dns-pin.service",
        ),
        pin_unit.as_bytes(),
        0o644,
    )?;

    let resolv_path = root_join(Some(stage_root), "/etc/resolv.conf");
    if let Some(parent) = resolv_path.parent() {
        fs::create_dir_all(parent).map_err(|source| ModuleError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let _ = fs::remove_file(&resolv_path);
    symlink(STUB_RESOLV_TARGET, &resolv_path).map_err(|source| ModuleError::Io {
        path: resolv_path,
        source,
    })?;
    Ok(())
}

fn write_stage_file(path: &Path, content: &[u8], mode: u32) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| ModuleError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    write_atomic_file(path, content, mode).map_err(|source| ModuleError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(())
}

fn dns_file_manifest(root: Option<&Path>) -> Result<Value> {
    let mut map = Map::new();
    for suffix in DNS_CONFIG_PATHS {
        let val = file_value(&root_join(root, suffix))?;
        map.insert(suffix.to_string(), Value::String(val));
    }
    let recovery = file_value(&root_join(root, RECOVERY_DROPIN_PATH))?;
    map.insert("recovery".to_string(), Value::String(recovery));
    Ok(Value::Object(map))
}

fn dns_observe_spec(ctx: &ModuleCtx<'_>, spec_json: &str) -> Result<(String, Option<String>)> {
    let mut spec: Value = serde_json::from_str(spec_json)?;
    let files = dns_file_manifest(ctx.system_root.as_deref())?;
    let mut services = Map::new();
    for service in DNS_SERVICES {
        let state = match ctx.runner.probe("systemctl", &["is-enabled", service]) {
            Ok(out) => {
                let trimmed = out.stdout.trim();
                if trimmed.is_empty() {
                    "absent".to_string()
                } else {
                    trimmed.to_string()
                }
            }
            Err(_) => "absent".to_string(),
        };
        services.insert(service.to_string(), Value::String(state));
    }

    let mut effective = true;
    let mut routing_issue = None;
    if is_service_active(ctx.runner, "dnsproxy")
        && is_service_active(ctx.runner, "systemd-resolved")
    {
        let listen = spec
            .get("listen")
            .and_then(Value::as_str)
            .unwrap_or("127.0.0.1");
        let port: u16 = spec
            .get("port")
            .and_then(Value::as_str)
            .and_then(|s| s.parse().ok())
            .unwrap_or(5353);
        let upstream = spec.get("upstream").and_then(Value::as_str).unwrap_or("");
        let bootstrap: Vec<String> = spec
            .get("bootstrap")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if let Err(err) = dns_verify_routing(ctx, listen, port, upstream, &bootstrap) {
            effective = false;
            routing_issue = Some(err.to_string());
        }
    }

    if let Some(obj) = spec.as_object_mut() {
        obj.insert("files".to_string(), files);
        obj.insert("services".to_string(), Value::Object(services));
        obj.insert("effective".to_string(), Value::Bool(effective));
    }
    Ok((spec.to_string(), routing_issue))
}

fn dns_prepare(
    ctx: &mut ModuleCtx<'_>,
    stage_root: &Path,
) -> Result<(ReconcileAction, String, String)> {
    render_dns_to_stage(ctx, stage_root)?;
    let files = dns_file_manifest(Some(stage_root))?;

    let mut services = Map::new();
    for svc in DNS_SERVICES {
        services.insert(svc.to_string(), Value::String("enabled".to_string()));
    }

    let mut desired_map = Map::new();
    desired_map.insert(
        "bootstrap".to_string(),
        Value::Array(
            ctx.config
                .dns
                .bootstrap
                .iter()
                .cloned()
                .map(Value::String)
                .collect(),
        ),
    );
    desired_map.insert("effective".to_string(), Value::Bool(true));
    desired_map.insert("files".to_string(), files);
    desired_map.insert(
        "listen".to_string(),
        Value::String(ctx.config.dns.listen_address.clone()),
    );
    desired_map.insert(
        "port".to_string(),
        Value::String(ctx.config.dns.listen_port.to_string()),
    );
    desired_map.insert("services".to_string(), Value::Object(services));
    desired_map.insert(
        "upstream".to_string(),
        Value::String(ctx.config.dns.server.clone()),
    );
    let desired = Value::Object(desired_map).to_string();

    let (mut observed, mut routing_issue) = dns_observe_spec(ctx, &desired)?;
    if let Some(saved) = ctx.reconciler.load_baseline(DNS_KEY)? {
        if !saved.accepted_drift && observed != desired {
            if let Ok((old_observed, _)) = dns_observe_spec(ctx, &saved.desired) {
                if old_observed == saved.observed {
                    observed = old_observed;
                    routing_issue = None;
                }
            }
        }
    }

    let details = if desired != observed {
        build_dns_drift_details(
            ctx,
            stage_root,
            &desired,
            &observed,
            routing_issue.as_deref(),
        )
    } else {
        DriftDetails::default()
    };

    let legacy = module_is_legacy(ctx, ModuleId::Dns)
        || ctx
            .system_path("/etc/systemd/system/dnsproxy.service")
            .is_file();
    let action = ctx.reconciler.decide_with_details(
        ModuleId::Dns,
        DNS_KEY,
        None,
        &desired,
        &observed,
        legacy,
        details,
    )?;
    Ok((action, desired, observed))
}

fn format_json_field_value(value: Option<&Value>) -> String {
    match value {
        None => "absent".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|item| format_json_field_value(Some(item)))
            .collect::<Vec<_>>()
            .join(", "),
        Some(other) => other.to_string(),
    }
}

fn diff_staged_vs_live(suffix: &str, staged_path: &Path, live_path: &Path) -> DriftFileDiff {
    match fs::symlink_metadata(staged_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let expected_status = match fs::read_link(staged_path) {
                Ok(target) => format!("symlink -> {}", target.to_string_lossy()),
                Err(err) => format!("unreadable ({err})"),
            };
            let obs = observe_path_for_diff(live_path);
            let observed_status = diff_file_content(suffix, None, obs).observed_status;
            DriftFileDiff {
                path: suffix.to_string(),
                expected_status,
                observed_status,
                hunks: Vec::new(),
                truncated: false,
            }
        }
        Ok(meta) if meta.file_type().is_file() => {
            let expected = fs::read(staged_path).ok();
            diff_file_content(
                suffix,
                expected.as_deref(),
                observe_path_for_diff(live_path),
            )
        }
        _ => diff_file_content(suffix, None, observe_path_for_diff(live_path)),
    }
}

fn build_dns_drift_details(
    ctx: &ModuleCtx<'_>,
    stage_root: &Path,
    desired_json: &str,
    observed_json: &str,
    routing_issue: Option<&str>,
) -> DriftDetails {
    let mut details = DriftDetails::default();
    let desired_val = serde_json::from_str::<Value>(desired_json).ok();
    let observed_val = serde_json::from_str::<Value>(observed_json).ok();
    if let (Some(desired), Some(observed)) = (desired_val.as_ref(), observed_val.as_ref()) {
        for field in ["upstream", "listen", "port", "bootstrap"] {
            let d = desired.get(field);
            let o = observed.get(field);
            if d != o {
                details.fields.push(DriftField {
                    name: field.to_string(),
                    expected: format_json_field_value(d),
                    observed: format_json_field_value(o),
                });
            }
        }
        for svc in DNS_SERVICES {
            let d = desired.get("services").and_then(|s| s.get(svc));
            let o = observed.get("services").and_then(|s| s.get(svc));
            if d != o {
                details.fields.push(DriftField {
                    name: format!("service.{svc}"),
                    expected: format_json_field_value(d),
                    observed: format_json_field_value(o),
                });
            }
        }
        let d_eff = desired.get("effective");
        let o_eff = observed.get("effective");
        if d_eff != o_eff {
            details.fields.push(DriftField {
                name: "effective".to_string(),
                expected: format_json_field_value(d_eff),
                observed: format_json_field_value(o_eff),
            });
        }
        let d_rec = desired.get("files").and_then(|f| f.get("recovery"));
        let o_rec = observed.get("files").and_then(|f| f.get("recovery"));
        if d_rec != o_rec {
            let expected_rec = match d_rec.and_then(Value::as_str) {
                Some("absent") | None => "absent".to_string(),
                Some(_) => "present".to_string(),
            };
            let observed_rec = match o_rec.and_then(Value::as_str) {
                Some("absent") | None => "absent".to_string(),
                Some(_) => "present".to_string(),
            };
            details.fields.push(DriftField {
                name: "recovery".to_string(),
                expected: expected_rec,
                observed: observed_rec,
            });
        }
        for suffix in DNS_CONFIG_PATHS {
            let d_hash = desired.get("files").and_then(|f| f.get(suffix));
            let o_hash = observed.get("files").and_then(|f| f.get(suffix));
            if d_hash != o_hash {
                details.files.push(diff_staged_vs_live(
                    suffix,
                    &root_join(Some(stage_root), suffix),
                    &ctx.system_path(suffix),
                ));
            }
        }
    }
    if let Some(issue) = routing_issue {
        details.notes.push(format!("DNS runtime check: {issue}"));
    }
    details
}

fn build_dns_remove_drift_details(
    ctx: &ModuleCtx<'_>,
    observed_json: Option<&str>,
) -> DriftDetails {
    let mut details = DriftDetails::default();
    if let Some(json) = observed_json {
        if let Ok(observed) = serde_json::from_str::<Value>(json) {
            for svc in DNS_SERVICES {
                if let Some(state) = observed
                    .get("services")
                    .and_then(|s| s.get(svc))
                    .and_then(Value::as_str)
                {
                    if !matches!(state, "absent" | "disabled" | "not-found") {
                        details.fields.push(DriftField {
                            name: format!("service.{svc}"),
                            expected: "absent / disabled".to_string(),
                            observed: state.to_string(),
                        });
                    }
                }
            }
        }
    }
    for suffix in DNS_CONFIG_PATHS {
        let obs = observe_path_for_diff(&ctx.system_path(suffix));
        if !matches!(obs, FileObservation::Absent) {
            details.files.push(diff_file_content(suffix, None, obs));
        }
    }
    details
}

fn module_is_legacy(ctx: &ModuleCtx<'_>, id: ModuleId) -> bool {
    ctx.state
        .get(&format!("module.{}.status", id.as_str()))
        .is_some_and(|status| status != "skipped" && status != "removed")
}

fn path_exists_or_symlink(path: &Path) -> bool {
    path.exists() || fs::symlink_metadata(path).is_ok()
}

fn dns_service_absent_and_inactive(ctx: &ModuleCtx<'_>) -> bool {
    !ctx.system_path("/etc/systemd/system/dnsproxy.service")
        .is_file()
        && !is_service_active(ctx.runner, "dnsproxy")
}

fn has_routing_dropins(ctx: &ModuleCtx<'_>) -> bool {
    ROUTING_DROPIN_FILES
        .iter()
        .any(|suffix| path_exists_or_symlink(&ctx.system_path(suffix)))
}

fn is_already_recovered(ctx: &ModuleCtx<'_>) -> bool {
    ctx.system_path(RECOVERY_DROPIN_PATH).is_file()
        || (dns_service_absent_and_inactive(ctx) && !has_routing_dropins(ctx))
}

fn needs_dnsutils_remove(ctx: &ModuleCtx<'_>) -> Result<bool> {
    if !ctx.inventory.dns.installed_dnsutils || !ctx.runner.is_installed("dpkg-query") {
        return Ok(false);
    }
    let protected = protected_apt_packages(ctx.config);
    if is_pkg_protected("dnsutils", &protected) {
        return Ok(false);
    }
    apt_is_installed(ctx.runner, "dnsutils")
}

fn has_recovery_cleanup_artifacts(ctx: &ModuleCtx<'_>) -> Result<bool> {
    if ctx.runner.is_installed("systemctl")
        && (is_service_active(ctx.runner, "vm-init-dns-pin")
            || is_service_enabled(ctx.runner, "vm-init-dns-pin"))
    {
        return Ok(true);
    }
    for suffix in MANAGED_DNS_FILES {
        let path = ctx.system_path(suffix);
        if path.exists() || fs::symlink_metadata(&path).is_ok() {
            return Ok(true);
        }
    }
    if ctx.inventory.dns.installed_dnsproxy && ctx.system_path("/usr/local/bin/dnsproxy").exists() {
        return Ok(true);
    }
    if ctx.layout.state_dir.join("dns-original").is_dir() {
        return Ok(true);
    }
    if ctx
        .reconciler
        .baseline_path(DNS_KEY)
        .is_ok_and(|p| p.is_file())
    {
        return Ok(true);
    }
    needs_dnsutils_remove(ctx)
}

fn inspect_dns_remove(ctx: &mut ModuleCtx<'_>) -> Result<ReconcileAction> {
    let saved = ctx.reconciler.load_baseline(DNS_KEY)?;
    let observed = match saved {
        Some(ref baseline) => dns_observe_spec(ctx, &baseline.desired)?.0,
        None => "present".to_string(),
    };
    let broken_without_dnsproxy = dns_service_absent_and_inactive(ctx) && has_routing_dropins(ctx);
    if saved.is_some() && broken_without_dnsproxy {
        ctx.reconciler.report(
            ModuleId::Dns,
            DNS_KEY,
            None,
            ResourceState::Pending,
            "absent",
            &observed,
            "routing drop-ins remain without dnsproxy.service; restoring DNS",
            false,
        );
        return Ok(ReconcileAction::Apply);
    }
    let details = if observed != "absent" {
        build_dns_remove_drift_details(ctx, saved.as_ref().map(|_| observed.as_str()))
    } else {
        DriftDetails::default()
    };
    let action = ctx.reconciler.decide_removal_with_details(
        ModuleId::Dns,
        DNS_KEY,
        None,
        "absent",
        &observed,
        saved.is_none() && !broken_without_dnsproxy,
        details,
    )?;
    Ok(action)
}

fn remove_file_if_exists(path: &Path) -> Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(source) => Err(ModuleError::Io {
            path: path.to_path_buf(),
            source,
        }
        .into()),
    }
}

fn remove_dir_if_exists(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(source) => Err(ModuleError::Io {
            path: path.to_path_buf(),
            source,
        }
        .into()),
    }
}

fn install_dnsproxy_binary(ctx: &ModuleCtx<'_>) -> Result<()> {
    let arch = ctx.runner.dpkg_arch()?;
    let pattern = match arch.as_str() {
        "amd64" => Regex::new(r"(?i)linux-amd64.*\.tar\.gz$"),
        "arm64" => Regex::new(r"(?i)linux-(arm64|aarch64).*\.tar\.gz$"),
        other => {
            ctx.emit_log(
                Some(ModuleId::Dns),
                LogLevel::Warn,
                format!("dnsproxy: unsupported architecture {other} (skip)"),
            );
            return Err(ModuleError::VerificationFailed(format!(
                "unsupported architecture {other}"
            ))
            .into());
        }
    }?;

    if ctx.runner.is_installed("dnsproxy") && !ctx.flags.should_force() {
        ctx.emit_log(
            Some(ModuleId::Dns),
            LogLevel::Skip,
            "dnsproxy already installed",
        );
        return Ok(());
    }

    let Some(forge) = ctx.forge else {
        return Err(ModuleError::DownloadFailed {
            url: format!("https://github.com/{DNSPROXY_REPO}"),
            message: "forge client is not configured".to_string(),
        }
        .into());
    };

    ctx.emit_step(Some(ModuleId::Dns), "Installing dnsproxy");
    let tmp = tempdir().map_err(|source| ModuleError::Io {
        path: std::env::temp_dir(),
        source,
    })?;
    let tarball = tmp.path().join("dnsproxy.tar.gz");

    // Prefer redirect-based latest tag discovery + direct release download (avoids GitHub
    // REST API 60 req/hr unauthenticated rate limits); fall back to the release API only if
    // redirect discovery or direct asset naming fails.
    let mut download_url: Option<String> = None;
    if let Ok(tag) = forge.latest_tag_via_redirect(
        "https://github.com",
        DNSPROXY_REPO,
        forge.env().curl_max_time,
    ) {
        let candidate = format!(
            "https://github.com/{DNSPROXY_REPO}/releases/download/{tag}/dnsproxy-linux-{arch}-{tag}.tar.gz"
        );
        if forge
            .download_to_file(&candidate, &tarball, "dnsproxy")
            .is_ok()
        {
            download_url = Some(candidate);
        }
    }

    let asset_url = match download_url {
        Some(url) => url,
        None => {
            let release = forge
                .latest_release_api("https://github.com", DNSPROXY_REPO)
                .map_err(|err| ModuleError::DownloadFailed {
                    url: format!("https://api.github.com/repos/{DNSPROXY_REPO}/releases/latest"),
                    message: err.to_string(),
                })?;
            let asset = release
                .assets
                .iter()
                .find(|a| pattern.is_match(&a.name))
                .ok_or_else(|| {
                    ModuleError::VerificationFailed(format!(
                        "dnsproxy release asset not found for {arch}"
                    ))
                })?;
            forge
                .download_to_file(&asset.browser_download_url, &tarball, "dnsproxy")
                .map_err(|err| ModuleError::DownloadFailed {
                    url: asset.browser_download_url.clone(),
                    message: err.to_string(),
                })?;
            asset.browser_download_url.clone()
        }
    };

    let sha_url = format!("{asset_url}.sha256");
    match forge.verify_sha256_from_url(&tarball, &sha_url) {
        Ok(ChecksumOutcome::Verified { .. } | ChecksumOutcome::Missing { .. }) => {}
        Err(err) => {
            return Err(ModuleError::VerificationFailed(format!(
                "Checksum failed for dnsproxy tarball: {err}"
            ))
            .into());
        }
    }

    let dest = ctx.system_path("/usr/local/bin/dnsproxy");
    forge
        .extract_tar_gz_binary(&tarball, "dnsproxy", &dest)
        .map_err(|err| ModuleError::VerificationFailed(err.to_string()))?;
    ctx.emit_log(Some(ModuleId::Dns), LogLevel::Ok, "dnsproxy installed");
    Ok(())
}

fn ensure_systemd_resolved(ctx: &ModuleCtx<'_>) -> Result<bool> {
    let has_unit = ctx
        .runner
        .probe(
            "systemctl",
            &["list-unit-files", "systemd-resolved.service"],
        )
        .is_ok_and(|o| o.success())
        && ctx
            .runner
            .probe("systemctl", &["cat", "systemd-resolved.service"])
            .is_ok_and(|o| o.success());
    let mut installed_now = false;
    if !has_unit {
        ctx.emit_step(Some(ModuleId::Dns), "Installing systemd-resolved");
        let out = ctx
            .runner
            .run_apt(&["install", "-y", "-q", "systemd-resolved"])?;
        if !out.success() {
            return Err(ModuleError::CommandFailed {
                command: "apt-get install -y -q systemd-resolved".to_string(),
                message: out.stderr.trim().to_string(),
            }
            .into());
        }
        installed_now = true;
    }

    if !is_service_enabled(ctx.runner, "systemd-resolved") {
        let state = ctx
            .runner
            .probe("systemctl", &["is-enabled", "systemd-resolved"])
            .map(|o| o.stdout.trim().to_string())
            .unwrap_or_default();
        if state == "masked" {
            let out = ctx
                .runner
                .probe("systemctl", &["unmask", "systemd-resolved"])?;
            if !out.success() {
                return Err(ModuleError::CommandFailed {
                    command: "systemctl unmask systemd-resolved".to_string(),
                    message: out.stderr.trim().to_string(),
                }
                .into());
            }
        }
        let _ = ctx
            .runner
            .probe("systemctl", &["enable", "systemd-resolved"]);
    }
    if !is_service_active(ctx.runner, "systemd-resolved") {
        let _ = ctx
            .runner
            .probe("systemctl", &["reset-failed", "systemd-resolved"]);
        let _ = ctx
            .runner
            .probe("systemctl", &["start", "systemd-resolved"]);
    }
    if !is_service_active(ctx.runner, "systemd-resolved") {
        return Err(ModuleError::VerificationFailed(
            "systemd-resolved is not active; cannot configure DoH".to_string(),
        )
        .into());
    }
    Ok(installed_now)
}

fn configure_dns(
    ctx: &ModuleCtx<'_>,
    stage_root: &Path,
    desired: &str,
    observed: &str,
) -> Result<()> {
    let mut changed_units = false;
    let mut changed_proxy = ctx.flags.should_force();
    let mut changed_resolved = false;
    let mut changed_pin = false;

    let effective_true = serde_json::from_str::<Value>(observed)
        .ok()
        .and_then(|v| v.get("effective").and_then(Value::as_bool))
        .unwrap_or(true);
    if !effective_true {
        changed_units = true;
        changed_proxy = true;
        changed_resolved = true;
        changed_pin = true;
    }

    let listen_address = &ctx.config.dns.listen_address;
    let listen_port = ctx.config.dns.listen_port;
    let target = dns_target(listen_address, listen_port);

    for suffix in DNS_CONFIG_PATHS {
        let source = root_join(Some(stage_root), suffix);
        let destination = ctx.system_path(suffix);
        if file_value(&source)? == file_value(&destination)? {
            continue;
        }
        if suffix.ends_with("/dnsproxy.service") {
            changed_units = true;
            changed_proxy = true;
        } else if suffix.ends_with("/vm-init-dns-pin.service")
            || suffix.ends_with("/vm-init-dns-pin")
        {
            changed_units = true;
            changed_pin = true;
        } else if suffix.contains("/systemd-resolved.service.d/") {
            changed_units = true;
            changed_resolved = true;
        } else {
            changed_resolved = true;
        }

        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|source| ModuleError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let meta = fs::symlink_metadata(&source).map_err(|err| ModuleError::Io {
            path: source.clone(),
            source: err,
        })?;
        if meta.file_type().is_symlink() {
            let link_target = fs::read_link(&source).map_err(|err| ModuleError::Io {
                path: source.clone(),
                source: err,
            })?;
            replace_symlink(&destination, &link_target.to_string_lossy())?;
        } else {
            let mode = if suffix.starts_with("/usr/local/sbin/") {
                0o755
            } else {
                0o644
            };
            let bytes = fs::read(&source).map_err(|err| ModuleError::Io {
                path: source.clone(),
                source: err,
            })?;
            write_atomic_file(&destination, &bytes, mode).map_err(|err| ModuleError::Io {
                path: destination.clone(),
                source: err,
            })?;
        }
    }

    let recovery = ctx.system_path(RECOVERY_DROPIN_PATH);
    if recovery.exists() || fs::symlink_metadata(&recovery).is_ok() {
        fs::remove_file(&recovery).map_err(|source| ModuleError::Io {
            path: recovery,
            source,
        })?;
        changed_resolved = true;
    }

    if changed_units {
        let out = ctx.runner.probe("systemctl", &["daemon-reload"])?;
        if !out.success() {
            return Err(ModuleError::CommandFailed {
                command: "systemctl daemon-reload".to_string(),
                message: "systemd daemon-reload failed after writing DNS units".to_string(),
            }
            .into());
        }
    }

    for service in ["dnsproxy", "vm-init-dns-pin"] {
        if !is_service_enabled(ctx.runner, service) {
            let state = ctx
                .runner
                .probe("systemctl", &["is-enabled", service])
                .map(|o| o.stdout.trim().to_string())
                .unwrap_or_default();
            if state == "masked" {
                let unmask = ctx.runner.probe("systemctl", &["unmask", service])?;
                if !unmask.success() {
                    return Err(ModuleError::CommandFailed {
                        command: format!("systemctl unmask {service}"),
                        message: unmask.stderr.trim().to_string(),
                    }
                    .into());
                }
            }
            let enable = ctx.runner.probe("systemctl", &["enable", service])?;
            if !enable.success() {
                return Err(ModuleError::CommandFailed {
                    command: format!("systemctl enable {service}"),
                    message: enable.stderr.trim().to_string(),
                }
                .into());
            }
        }
    }

    if changed_proxy || !is_service_active(ctx.runner, "dnsproxy") {
        let _ = ctx.runner.probe("systemctl", &["reset-failed", "dnsproxy"]);
        let out = ctx.runner.probe("systemctl", &["restart", "dnsproxy"])?;
        if !out.success() {
            return Err(ModuleError::CommandFailed {
                command: "systemctl restart dnsproxy".to_string(),
                message: "dnsproxy failed to start".to_string(),
            }
            .into());
        }
    }

    if !wait_for_dnsproxy(ctx.runner, listen_address, listen_port) {
        return Err(ModuleError::VerificationFailed(format!(
            "dnsproxy is not listening on {listen_address}:{listen_port} after 5s"
        ))
        .into());
    }

    if changed_resolved {
        let _ = ctx
            .runner
            .probe("systemctl", &["reset-failed", "systemd-resolved"]);
        let out = ctx
            .runner
            .probe("systemctl", &["restart", "systemd-resolved"])?;
        if !out.success() {
            return Err(ModuleError::CommandFailed {
                command: "systemctl restart systemd-resolved".to_string(),
                message: "systemd-resolved failed to restart".to_string(),
            }
            .into());
        }
    }

    if changed_pin || changed_resolved || changed_proxy || observed != desired {
        let _ = ctx
            .runner
            .probe("systemctl", &["reset-failed", "vm-init-dns-pin"]);
        if !ctx
            .runner
            .probe("systemctl", &["restart", "vm-init-dns-pin"])
            .is_ok_and(|o| o.success())
            && !ctx
                .runner
                .probe("/usr/local/sbin/vm-init-dns-pin", &[&target])
                .is_ok_and(|o| o.success())
        {
            return Err(ModuleError::CommandFailed {
                command: "systemctl restart vm-init-dns-pin".to_string(),
                message: "Failed to apply per-link DNS pinning".to_string(),
            }
            .into());
        }
    }

    if verify_doh_resolves(ctx.runner, listen_address, listen_port) {
        ctx.emit_log(
            Some(ModuleId::Dns),
            LogLevel::Ok,
            "Direct query to the local DNS proxy succeeds",
        );
        Ok(())
    } else {
        Err(ModuleError::VerificationFailed(
            "dnsproxy is listening but DNS resolution failed".to_string(),
        )
        .into())
    }
}

pub(crate) fn replace_symlink(destination: &Path, target: &str) -> Result<()> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|source| ModuleError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    match fs::symlink_metadata(destination) {
        Ok(meta) if meta.is_dir() => {
            fs::remove_dir_all(destination).map_err(|source| ModuleError::Io {
                path: destination.to_path_buf(),
                source,
            })?;
        }
        Ok(_) => {
            fs::remove_file(destination).map_err(|source| ModuleError::Io {
                path: destination.to_path_buf(),
                source,
            })?;
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(source) => {
            return Err(ModuleError::Io {
                path: destination.to_path_buf(),
                source,
            }
            .into());
        }
    }
    symlink(target, destination).map_err(|source| ModuleError::Io {
        path: destination.to_path_buf(),
        source,
    })?;
    Ok(())
}

fn dnsproxy_listening_on(runner: &dyn CommandRunner, addr: &str, port: u16) -> bool {
    if !runner.is_installed("ss") {
        return false;
    }
    let filter = format!("sport = :{port}");
    let Ok(out) = runner.probe("ss", &["-lunH", &filter]) else {
        return false;
    };
    if !out.success() {
        return false;
    }
    let v4 = format!("{addr}:{port}");
    let v6 = format!("[{addr}]:{port}");
    let any_v4 = format!("0.0.0.0:{port}");
    let any_star = format!("*:{port}");
    out.stdout
        .split_whitespace()
        .any(|tok| tok == v4 || tok == v6 || tok == any_v4 || tok == any_star)
}

fn wait_for_dnsproxy(runner: &dyn CommandRunner, addr: &str, port: u16) -> bool {
    for _ in 0..10 {
        if is_service_active(runner, "dnsproxy") && dnsproxy_listening_on(runner, addr, port) {
            return true;
        }
        thread::sleep(Duration::from_millis(500));
    }
    false
}

fn verify_doh_resolves(runner: &dyn CommandRunner, addr: &str, port: u16) -> bool {
    let at_addr = format!("@{addr}");
    let port_str = port.to_string();
    for _ in 0..5 {
        if let Ok(out) = runner.probe(
            "dig",
            &[
                "+time=2",
                "+tries=1",
                "+short",
                &at_addr,
                "-p",
                &port_str,
                "example.com",
                "A",
            ],
        ) {
            if out.success()
                && out
                    .stdout
                    .lines()
                    .any(|line| ipv4_re().is_match(line.trim()))
            {
                return true;
            }
        }
        thread::sleep(Duration::from_millis(500));
    }
    false
}

fn extract_execstart_bootstraps(exec_start: &str) -> Vec<String> {
    let tokens: Vec<&str> = exec_start.split_whitespace().collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i] == "--bootstrap" {
            if let Some(val) = tokens.get(i + 1) {
                let cleaned = val.trim_end_matches(';');
                if !cleaned.is_empty() {
                    found.push(cleaned.to_string());
                }
            }
            i += 2;
            continue;
        }
        if let Some(val) = tokens[i].strip_prefix("--bootstrap=") {
            let cleaned = val.trim_end_matches(';');
            if !cleaned.is_empty() {
                found.push(cleaned.to_string());
            }
        }
        i += 1;
    }
    found
}

fn dnsproxy_dropin_suffix(runner: &dyn CommandRunner) -> String {
    let Ok(out) = runner.probe(
        "systemctl",
        &["show", "dnsproxy", "--property=DropInPaths", "--value"],
    ) else {
        return String::new();
    };
    if !out.success() {
        return String::new();
    }
    let paths: Vec<&str> = out.stdout.split_whitespace().collect();
    if paths.is_empty() {
        String::new()
    } else {
        format!("; active drop-in(s): {}", paths.join(", "))
    }
}

fn dns_verify_routing(
    ctx: &ModuleCtx<'_>,
    addr: &str,
    port: u16,
    upstream: &str,
    bootstrap: &[String],
) -> Result<()> {
    let target = dns_target(addr, port);
    let unit = ctx.runner.probe(
        "systemctl",
        &["show", "dnsproxy", "--property=ExecStart", "--value"],
    )?;
    if !unit.success() {
        return Err(ModuleError::CommandFailed {
            command: "systemctl show dnsproxy".to_string(),
            message: unit.stderr.trim().to_string(),
        }
        .into());
    }
    if !unit.stdout.contains(&format!("--upstream={upstream} "))
        || !unit.stdout.contains(&format!("--listen={addr} "))
        || !unit.stdout.contains(&format!("--port={port} "))
    {
        let dropins = dnsproxy_dropin_suffix(ctx.runner);
        return Err(ModuleError::VerificationFailed(format!(
            "Running dnsproxy service configuration differs from the requested upstream or listener{dropins}"
        ))
        .into());
    }
    let expected_bs: BTreeSet<&str> = bootstrap
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    let observed_bs_vec = extract_execstart_bootstraps(&unit.stdout);
    let observed_bs: BTreeSet<&str> = observed_bs_vec.iter().map(String::as_str).collect();
    if expected_bs != observed_bs {
        let dropins = dnsproxy_dropin_suffix(ctx.runner);
        let expected_list = if expected_bs.is_empty() {
            "none".to_string()
        } else {
            expected_bs.into_iter().collect::<Vec<_>>().join(", ")
        };
        let observed_list = if observed_bs.is_empty() {
            "none".to_string()
        } else {
            observed_bs.into_iter().collect::<Vec<_>>().join(", ")
        };
        return Err(ModuleError::VerificationFailed(format!(
            "Running dnsproxy service configuration differs from the requested bootstrap (expected {expected_list}; observed {observed_list}{dropins})"
        ))
        .into());
    }
    if !is_service_active(ctx.runner, "systemd-resolved") {
        return Err(
            ModuleError::VerificationFailed("systemd-resolved is not active".to_string()).into(),
        );
    }
    let resolv_target = fs::read_link(ctx.system_path("/etc/resolv.conf"))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    if resolv_target != STUB_RESOLV_TARGET {
        return Err(ModuleError::VerificationFailed(
            "resolv.conf does not use the systemd-resolved stub".to_string(),
        )
        .into());
    }

    let dns_out = ctx.runner.probe("resolvectl", &["dns"])?;
    if !dns_out.success() {
        return Err(ModuleError::CommandFailed {
            command: "resolvectl dns".to_string(),
            message: dns_out.stderr.trim().to_string(),
        }
        .into());
    }
    let domains_out = ctx.runner.probe("resolvectl", &["domain"])?;
    if !domains_out.success() {
        return Err(ModuleError::CommandFailed {
            command: "resolvectl domain".to_string(),
            message: domains_out.stderr.trim().to_string(),
        }
        .into());
    }

    let mut global_found = false;
    let mut global_different = false;
    let mut observed_global = String::new();
    for line in dns_out.stdout.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("Global:") {
            let rest: Vec<&str> = fields.collect();
            observed_global = rest.join(" ");
            for endpoint in rest {
                global_found = true;
                if endpoint != target {
                    global_different = true;
                }
            }
        }
    }
    if !global_found || global_different {
        return Err(ModuleError::VerificationFailed(format!(
            "Effective global DNS differs: expected only {target}; observed {observed_global}"
        ))
        .into());
    }

    let ifaces = default_route_interfaces(ctx.runner);
    for iface in ifaces {
        let marker = format!("({iface}):");
        let mut link_found = false;
        let mut link_different = false;
        for line in dns_out.stdout.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.get(2).copied() == Some(marker.as_str()) {
                for endpoint in fields.iter().skip(3) {
                    link_found = true;
                    if *endpoint != target {
                        link_different = true;
                    }
                }
            }
        }
        let domain_pinned = domains_out.stdout.lines().any(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            fields.get(2).copied() == Some(marker.as_str())
                && fields.iter().skip(3).any(|d| *d == "~.")
        });
        if !link_found || link_different || !domain_pinned {
            return Err(ModuleError::VerificationFailed(format!(
                "DNS routing on {iface} is not pinned to the local proxy"
            ))
            .into());
        }
    }
    Ok(())
}

fn default_route_interfaces(runner: &dyn CommandRunner) -> Vec<String> {
    let mut ifaces = BTreeSet::new();
    for family in ["-4", "-6"] {
        if let Ok(out) = runner.probe("ip", &[family, "route", "show", "default"]) {
            if !out.success() {
                continue;
            }
            for line in out.stdout.lines() {
                if !line.starts_with("default ") {
                    continue;
                }
                let fields: Vec<&str> = line.split_whitespace().collect();
                for window in fields.windows(2) {
                    if window[0] == "dev" {
                        ifaces.insert(window[1].to_string());
                        break;
                    }
                }
            }
        }
    }
    ifaces.into_iter().collect()
}

fn verify_dns(ctx: &mut ModuleCtx<'_>) -> Result<bool> {
    if ctx.reconciler.is_accepted_drift(DNS_KEY) {
        ctx.emit_log(
            Some(ModuleId::Dns),
            LogLevel::Ok,
            "DNS configuration matches accepted local drift",
        );
        return Ok(true);
    }
    require_commands(
        ctx,
        ModuleId::Dns,
        &["systemctl", "getent", "ss", "dig", "resolvectl"],
    )?;
    let listen_address = ctx.config.dns.listen_address.clone();
    let listen_port = ctx.config.dns.listen_port;
    let upstream = ctx.config.dns.server.clone();
    validate_upstream(&upstream)?;

    if !ctx.runner.is_installed("dnsproxy") {
        ctx.emit_log(
            Some(ModuleId::Dns),
            LogLevel::Fail,
            "dnsproxy is not installed",
        );
        return Ok(false);
    }

    let mut ok = true;
    if is_service_active(ctx.runner, "dnsproxy") {
        ctx.emit_log(Some(ModuleId::Dns), LogLevel::Ok, "dnsproxy service active");
    } else {
        ctx.emit_log(
            Some(ModuleId::Dns),
            LogLevel::Fail,
            "dnsproxy service is not active",
        );
        ok = false;
    }

    if dnsproxy_listening_on(ctx.runner, &listen_address, listen_port) {
        ctx.emit_log(
            Some(ModuleId::Dns),
            LogLevel::Ok,
            format!("listening on {listen_address}:{listen_port}"),
        );
    } else {
        ctx.emit_log(
            Some(ModuleId::Dns),
            LogLevel::Fail,
            format!("nothing listening on {listen_address}:{listen_port}"),
        );
        ok = false;
    }

    if let Err(err) = dns_verify_routing(
        ctx,
        &listen_address,
        listen_port,
        &upstream,
        &ctx.config.dns.bootstrap,
    ) {
        ctx.emit_log(Some(ModuleId::Dns), LogLevel::Fail, err.to_string());
        ok = false;
    }

    if !ctx
        .runner
        .probe("getent", &["hosts", "example.com"])
        .is_ok_and(|o| o.success())
    {
        ctx.emit_log(
            Some(ModuleId::Dns),
            LogLevel::Fail,
            "System name resolution failed",
        );
        ok = false;
    }

    if verify_doh_resolves(ctx.runner, &listen_address, listen_port) {
        ctx.emit_log(
            Some(ModuleId::Dns),
            LogLevel::Ok,
            "direct query to the configured DNS proxy succeeds",
        );
    } else {
        ctx.emit_log(
            Some(ModuleId::Dns),
            LogLevel::Fail,
            "name resolution failed",
        );
        ctx.emit_log(
            Some(ModuleId::Dns),
            LogLevel::Info,
            "Recovery: sudo vm-init repair dns --with-fallback",
        );
        ok = false;
    }
    Ok(ok)
}

pub(crate) fn dns_save_state(
    snapshot: &Path,
    system_root: Option<&Path>,
    runner: &dyn CommandRunner,
) -> Result<()> {
    let paths: Vec<PathBuf> = DNS_SNAPSHOT_PATHS
        .iter()
        .map(|suffix| root_join(system_root, suffix))
        .collect();
    snapshot_paths(snapshot, &paths)?;

    let mut services_content = String::new();
    for service in DNS_SNAPSHOT_SERVICES {
        let enabled = if is_service_enabled(runner, service) {
            "1"
        } else {
            "0"
        };
        let active = if is_service_active(runner, service) {
            "1"
        } else {
            "0"
        };
        services_content.push_str(&format!("{service} {enabled} {active}\n"));
    }
    write_atomic_file(
        &snapshot.join("services"),
        services_content.as_bytes(),
        0o600,
    )
    .map_err(|source| ModuleError::Io {
        path: snapshot.join("services"),
        source,
    })?;

    let mut links_content = String::new();
    if is_service_active(runner, "systemd-resolved") {
        if !runner.is_installed("resolvectl") {
            return Err(ModuleError::MissingCommand("resolvectl".to_string()).into());
        }
        for kind in ["dns", "domain", "default-route"] {
            let out = runner.probe("resolvectl", &[kind])?;
            if !out.success() {
                return Err(ModuleError::CommandFailed {
                    command: format!("resolvectl {kind}"),
                    message: out.stderr.trim().to_string(),
                }
                .into());
            }
            for line in out.stdout.lines() {
                if let Some(caps) = resolvectl_link_re().captures(line) {
                    let iface = caps[1].trim();
                    let value = caps[2].trim();
                    links_content.push_str(&format!("{kind} {iface} {value}\n"));
                }
            }
        }
    }
    write_atomic_file(&snapshot.join("links"), links_content.as_bytes(), 0o600).map_err(
        |source| ModuleError::Io {
            path: snapshot.join("links"),
            source,
        },
    )?;
    Ok(())
}

pub(crate) fn dns_restore_state(snapshot: &Path, runner: &dyn CommandRunner) -> Result<()> {
    let _ = runner.probe("systemctl", &["stop", "dnsproxy", "vm-init-dns-pin"]);
    let mut had_err = false;
    if restore_paths(snapshot).is_err() {
        had_err = true;
    }
    if !runner
        .probe("systemctl", &["daemon-reload"])
        .is_ok_and(|o| o.success())
    {
        had_err = true;
    }

    let services_path = snapshot.join("services");
    if let Ok(content) = fs::read_to_string(&services_path) {
        for line in content.lines() {
            let mut parts = line.split_whitespace();
            let (Some(service), Some(enabled), Some(active)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if enabled == "1" {
                if !runner
                    .probe("systemctl", &["enable", service])
                    .is_ok_and(|o| o.success())
                {
                    had_err = true;
                }
            } else {
                let _ = runner.probe("systemctl", &["disable", service]);
            }
            if active == "1" {
                let _ = runner.probe("systemctl", &["reset-failed", service]);
                if !runner
                    .probe("systemctl", &["restart", service])
                    .is_ok_and(|o| o.success())
                {
                    had_err = true;
                }
            } else {
                let _ = runner.probe("systemctl", &["stop", service]);
            }
        }
    }

    let links_path = snapshot.join("links");
    if let Ok(content) = fs::read_to_string(&links_path) {
        for line in content.lines() {
            let mut parts = line.splitn(3, ' ');
            let Some(kind) = parts.next() else {
                continue;
            };
            let Some(iface) = parts.next().filter(|s| !s.is_empty()) else {
                continue;
            };
            let value = parts.next().unwrap_or("").trim();
            if kind == "dns"
                && !runner
                    .probe("resolvectl", &["revert", iface])
                    .is_ok_and(|o| o.success())
            {
                had_err = true;
            }
            if !value.is_empty() {
                let mut args = vec![kind, iface];
                let tokens: Vec<&str> = value.split_whitespace().collect();
                args.extend_from_slice(&tokens);
                if !runner.probe("resolvectl", &args).is_ok_and(|o| o.success()) {
                    had_err = true;
                }
            }
        }
    }

    if had_err {
        Err(ModuleError::VerificationFailed(format!(
            "One or more errors occurred while restoring DNS snapshot {}",
            snapshot.display()
        ))
        .into())
    } else {
        Ok(())
    }
}

fn is_service_active(runner: &dyn CommandRunner, service: &str) -> bool {
    runner
        .probe("systemctl", &["is-active", "--quiet", service])
        .is_ok_and(|o| o.success())
}

fn is_service_enabled(runner: &dyn CommandRunner, service: &str) -> bool {
    runner
        .probe("systemctl", &["is-enabled", "--quiet", service])
        .is_ok_and(|o| o.success())
}

fn ipv4_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$").expect("ipv4 regex must compile")
    })
}

fn resolvectl_link_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^Link [0-9]+ \(([^)]+)\): *(.*)$").expect("resolvectl link regex must compile")
    })
}
