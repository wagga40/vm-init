use std::cmp::Ordering;
use std::path::Path;

use anyhow::Result;
use tempfile::{tempdir, Builder};

use crate::config::{GenericRelease, ModuleId};
use crate::events::LogLevel;
use crate::forge::{sha256_file, ChecksumOutcome, ForgeClient};
use crate::modules::{require_commands, Module, ModuleCtx, ModuleError, ModuleOutcome};

pub const DEFAULT_GITHUB_URL: &str = "https://github.com";

const CUSTOM_BINARIES: [(&str, &str); 6] = [
    ("bandwhich", "bandwhich"),
    ("vortix", "vortix"),
    ("somo", "somo"),
    ("systemd_manager_tui", "systemd-manager-tui"),
    ("bat", "bat"),
    ("fresh", "fresh"),
];

pub struct GithubReleasesModule;

impl Module for GithubReleasesModule {
    fn id(&self) -> ModuleId {
        ModuleId::GithubReleases
    }

    fn description(&self) -> &'static str {
        "Install prebuilt binaries from GitHub and Forgejo releases"
    }

    fn inspect(&self, _ctx: &mut ModuleCtx<'_>) -> Result<()> {
        Ok(())
    }

    fn plan(&self, ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        let mut items = Vec::new();
        for entry in &ctx.config.github_releases.generic {
            match entry.forge_url.as_deref() {
                Some(url) => items.push(format!("{} ({} via {url})", entry.binary, entry.repo)),
                None => items.push(format!("{} ({})", entry.binary, entry.repo)),
            }
        }
        for &(key, binary) in &CUSTOM_BINARIES {
            if ctx
                .config
                .github_releases
                .custom
                .get(key)
                .copied()
                .unwrap_or(false)
            {
                items.push(format!("{binary} (custom: {key})"));
            }
        }
        if items.is_empty() {
            Ok(vec!["No release binaries configured".to_string()])
        } else {
            Ok(vec![format!(
                "Configured release binaries: {}",
                items.join(", ")
            )])
        }
    }

    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        apply_with_github_base(ctx, DEFAULT_GITHUB_URL)
    }

    /// Verify checks PATH presence only. Never execute installed binaries here:
    /// TUI tools (such as `systemd-manager-tui`) ignore `--version` and launch their UI.
    fn verify(&self, ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        let mut missing = Vec::new();
        let mut present = 0usize;

        for entry in &ctx.config.github_releases.generic {
            if entry.binary.is_empty() {
                continue;
            }
            if ctx.runner.is_installed(&entry.binary) {
                present += 1;
            } else {
                missing.push(entry.binary.clone());
            }
        }

        for &(key, binary) in &CUSTOM_BINARIES {
            let enabled = ctx
                .config
                .github_releases
                .custom
                .get(key)
                .copied()
                .unwrap_or(false);
            if !enabled {
                continue;
            }
            if ctx.runner.is_installed(binary) {
                present += 1;
            } else {
                missing.push(binary.to_string());
            }
        }

        if !missing.is_empty() {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Fail,
                format!(
                    "{} binary/binaries not on PATH: {}",
                    missing.len(),
                    missing.join(" ")
                ),
            );
            return Ok(false);
        }

        if present == 0 {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Skip,
                "No GitHub release tools configured",
            );
            return Ok(true);
        }

        ctx.emit_log(
            Some(ModuleId::GithubReleases),
            LogLevel::Ok,
            format!("{present} release binary/binaries on PATH"),
        );
        Ok(true)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseAction {
    Install,
    Upgrade { old: String },
    Current { tag: String },
}

/// Pure-Rust implementation of `dpkg --compare-versions <a> lt <b>`.
pub fn version_lt(a: &str, b: &str) -> bool {
    compare_debian_versions(a, b) == Ordering::Less
}

/// Compare two Debian version strings (`[epoch:]upstream[-revision]`) using dpkg semantics.
pub fn compare_debian_versions(a: &str, b: &str) -> Ordering {
    let (epoch_a, upstream_a, rev_a) = split_debian_version(a);
    let (epoch_b, upstream_b, rev_b) = split_debian_version(b);

    let epoch_ord = compare_epoch(epoch_a, epoch_b);
    if epoch_ord != Ordering::Equal {
        return epoch_ord;
    }
    let upstream_ord = verrevcmp(upstream_a.as_bytes(), upstream_b.as_bytes());
    if upstream_ord != Ordering::Equal {
        return upstream_ord;
    }
    verrevcmp(rev_a.as_bytes(), rev_b.as_bytes())
}

fn split_debian_version(v: &str) -> (&str, &str, &str) {
    let (epoch, rest) = match v.split_once(':') {
        Some((e, r)) if !e.is_empty() && e.bytes().all(|b| b.is_ascii_digit()) => (e, r),
        _ => ("0", v),
    };
    let (upstream, revision) = match rest.rsplit_once('-') {
        Some((u, r)) => (u, r),
        None => (rest, ""),
    };
    (epoch, upstream, revision)
}

fn compare_epoch(a: &str, b: &str) -> Ordering {
    let a_trim = a.trim_start_matches('0');
    let b_trim = b.trim_start_matches('0');
    a_trim
        .len()
        .cmp(&b_trim.len())
        .then_with(|| a_trim.as_bytes().cmp(b_trim.as_bytes()))
}

fn dpkg_order(b: u8) -> i32 {
    if b.is_ascii_digit() {
        0
    } else if b.is_ascii_alphabetic() {
        i32::from(b)
    } else if b == b'~' {
        -1
    } else {
        i32::from(b) + 256
    }
}

fn verrevcmp(a: &[u8], b: &[u8]) -> Ordering {
    let mut ia = 0usize;
    let mut ib = 0usize;
    while ia < a.len() || ib < b.len() {
        let mut first_diff = Ordering::Equal;
        while (ia < a.len() && !a[ia].is_ascii_digit()) || (ib < b.len() && !b[ib].is_ascii_digit())
        {
            let ac = if ia < a.len() { dpkg_order(a[ia]) } else { 0 };
            let bc = if ib < b.len() { dpkg_order(b[ib]) } else { 0 };
            if ac != bc {
                return ac.cmp(&bc);
            }
            if ia < a.len() {
                ia += 1;
            }
            if ib < b.len() {
                ib += 1;
            }
        }
        while ia < a.len() && a[ia] == b'0' {
            ia += 1;
        }
        while ib < b.len() && b[ib] == b'0' {
            ib += 1;
        }
        while ia < a.len() && ib < b.len() && a[ia].is_ascii_digit() && b[ib].is_ascii_digit() {
            if first_diff == Ordering::Equal {
                first_diff = a[ia].cmp(&b[ib]);
            }
            ia += 1;
            ib += 1;
        }
        if ia < a.len() && a[ia].is_ascii_digit() {
            return Ordering::Greater;
        }
        if ib < b.len() && b[ib].is_ascii_digit() {
            return Ordering::Less;
        }
        if first_diff != Ordering::Equal {
            return first_diff;
        }
    }
    Ordering::Equal
}

/// Decide whether a release binary should be installed, upgraded, or left current
/// without ever executing the binary itself.
pub fn decide_release_action(
    installed_on_path: bool,
    cached_tag: Option<&str>,
    latest_tag: &str,
    force: bool,
    upgrade: bool,
) -> ReleaseAction {
    if force || !installed_on_path {
        return ReleaseAction::Install;
    }
    let Some(installed) = cached_tag.filter(|s| !s.is_empty()) else {
        return if upgrade {
            ReleaseAction::Install
        } else {
            ReleaseAction::Current {
                tag: "unknown".to_string(),
            }
        };
    };
    if !upgrade || installed == latest_tag {
        return ReleaseAction::Current {
            tag: installed.to_string(),
        };
    }
    let inst_ver = installed.strip_prefix('v').unwrap_or(installed);
    let latest_ver = latest_tag.strip_prefix('v').unwrap_or(latest_tag);
    if version_lt(inst_ver, latest_ver) {
        ReleaseAction::Upgrade {
            old: installed.to_string(),
        }
    } else {
        ReleaseAction::Current {
            tag: installed.to_string(),
        }
    }
}

/// Substitute `{version}` (tag without leading `v`), `{arch}`, and `{arch_suffix}`.
pub fn render_asset_name(pattern: &str, tag: &str, arch_value: &str) -> String {
    let version = tag.strip_prefix('v').unwrap_or(tag);
    pattern
        .replace("{version}", version)
        .replace("{arch}", arch_value)
        .replace("{arch_suffix}", arch_value)
}

/// Apply all configured generic and custom release handlers using `default_forge_url`
/// when an entry does not specify its own `forge_url`.
pub fn apply_with_github_base(
    ctx: &mut ModuleCtx<'_>,
    default_forge_url: &str,
) -> Result<ModuleOutcome> {
    let note_start = ctx.notes.len();
    require_commands(ctx, ModuleId::GithubReleases, &["dpkg"])?;

    let mut first_err: Option<anyhow::Error> = None;
    let generic_entries = ctx.config.github_releases.generic.clone();
    let custom_map = ctx.config.github_releases.custom.clone();

    for entry in &generic_entries {
        if let Err(err) = install_generic_entry(ctx, entry, default_forge_url) {
            if first_err.is_none() {
                first_err = Some(err);
            }
        }
    }

    for &(key, _binary) in &CUSTOM_BINARIES {
        if !custom_map.get(key).copied().unwrap_or(false) {
            continue;
        }
        let result = match key {
            "bandwhich" => install_bandwhich(ctx, default_forge_url),
            "vortix" => install_vortix(ctx, default_forge_url),
            "somo" => install_somo(ctx, default_forge_url),
            "systemd_manager_tui" => install_systemd_manager_tui(ctx, default_forge_url),
            "bat" => install_bat(ctx, default_forge_url),
            "fresh" => install_fresh(ctx, default_forge_url),
            _ => Ok(()),
        };
        if let Err(err) = result {
            if first_err.is_none() {
                first_err = Some(err);
            }
        }
    }

    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(ctx.outcome_since(ModuleId::GithubReleases, note_start))
}

fn release_skip_installed(ctx: &ModuleCtx<'_>, binary: &str) -> bool {
    if !ctx.flags.should_force() && !ctx.flags.should_upgrade() && ctx.runner.is_installed(binary) {
        let suffix = ctx
            .state
            .get(&format!("github_release.{binary}"))
            .map(|ver| format!(" ({ver})"))
            .unwrap_or_default();
        ctx.emit_log(
            Some(ModuleId::GithubReleases),
            LogLevel::Skip,
            format!("{binary} installed{suffix}; upgrade check disabled"),
        );
        return true;
    }
    false
}

fn require_forge<'a>(
    ctx: &ModuleCtx<'_>,
    forge: Option<&'a ForgeClient>,
    url: &str,
) -> Result<&'a ForgeClient> {
    forge.ok_or_else(|| {
        ctx.emit_log(
            Some(ModuleId::GithubReleases),
            LogLevel::Fail,
            format!("Forge client is not configured for {url}"),
        );
        ModuleError::DownloadFailed {
            url: url.to_string(),
            message: "forge client is not configured".to_string(),
        }
        .into()
    })
}

fn fetch_latest_tag(
    ctx: &ModuleCtx<'_>,
    forge: &ForgeClient,
    forge_url: &str,
    repo: &str,
) -> Result<String> {
    let release = forge.latest_release_api(forge_url, repo).map_err(|err| {
        ctx.emit_log(
            Some(ModuleId::GithubReleases),
            LogLevel::Fail,
            format!("Release API request failed for {repo}: {err}"),
        );
        ModuleError::DownloadFailed {
            url: format!("{forge_url}/{repo}/releases/latest"),
            message: err.to_string(),
        }
    })?;
    if release.tag_name.is_empty() || release.tag_name == "null" {
        ctx.emit_log(
            Some(ModuleId::GithubReleases),
            LogLevel::Fail,
            format!("No latest release found for {repo}"),
        );
        return Err(ModuleError::DownloadFailed {
            url: format!("{forge_url}/{repo}/releases/latest"),
            message: format!("No latest release found for {repo}"),
        }
        .into());
    }
    Ok(release.tag_name)
}

fn verify_optional_release_sha256(
    ctx: &mut ModuleCtx<'_>,
    forge: &ForgeClient,
    file: &Path,
    forge_url: &str,
    repo: &str,
    tag: &str,
    asset: &str,
) -> Result<()> {
    let sha_asset = format!("{asset}.sha256");
    match forge.verify_sha256_for_release_asset(file, forge_url, repo, tag, &sha_asset) {
        Ok(ChecksumOutcome::Verified { .. }) => {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Info,
                format!("sha256 verified ({asset})"),
            );
            Ok(())
        }
        Ok(ChecksumOutcome::Missing { url }) => {
            ctx.emit_warn(
                ModuleId::GithubReleases,
                format!("No .sha256 sidecar at {url} — checksum skipped"),
            );
            Ok(())
        }
        Err(err) => {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Fail,
                format!("Checksum failed for {asset}: {err}"),
            );
            Err(
                ModuleError::VerificationFailed(format!("Checksum failed for {asset}: {err}"))
                    .into(),
            )
        }
    }
}

fn verify_optional_url_sha256(
    ctx: &mut ModuleCtx<'_>,
    forge: &ForgeClient,
    file: &Path,
    asset_label: &str,
    sha_url: &str,
) -> Result<()> {
    match forge.verify_sha256_from_url(file, sha_url) {
        Ok(ChecksumOutcome::Verified { .. }) => {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Info,
                format!("sha256 verified ({asset_label})"),
            );
            Ok(())
        }
        Ok(ChecksumOutcome::Missing { url }) => {
            ctx.emit_warn(
                ModuleId::GithubReleases,
                format!("No .sha256 sidecar at {url} — checksum skipped"),
            );
            Ok(())
        }
        Err(err) => {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Fail,
                format!("Checksum failed for {asset_label}: {err}"),
            );
            Err(ModuleError::VerificationFailed(format!(
                "Checksum failed for {asset_label}: {err}"
            ))
            .into())
        }
    }
}

fn decide_for_binary(ctx: &ModuleCtx<'_>, binary: &str, latest_tag: &str) -> ReleaseAction {
    let cached = ctx.state.get(&format!("github_release.{binary}"));
    decide_release_action(
        ctx.runner.is_installed(binary),
        cached.as_deref(),
        latest_tag,
        ctx.flags.should_force(),
        ctx.flags.should_upgrade(),
    )
}

fn record_release_outcome(
    ctx: &mut ModuleCtx<'_>,
    binary: &str,
    action: &ReleaseAction,
    new_tag: &str,
) {
    match action {
        ReleaseAction::Upgrade { old } => {
            ctx.record_upgraded(ModuleId::GithubReleases, binary, Some(old), Some(new_tag));
        }
        _ => {
            ctx.record_installed(ModuleId::GithubReleases, binary, Some(new_tag));
        }
    }
}

fn install_dpkg_deb(ctx: &ModuleCtx<'_>, deb_path: &Path, name: &str) -> Result<()> {
    let path_str = deb_path.to_string_lossy().into_owned();
    let out = ctx.runner.run_quiet("dpkg", &["-i", &path_str])?;
    if !out.success() {
        ctx.emit_log(
            Some(ModuleId::GithubReleases),
            LogLevel::Fail,
            format!("dpkg -i failed for {name}"),
        );
        return Err(ModuleError::CommandFailed {
            command: format!("dpkg -i {path_str}"),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }
    Ok(())
}

fn install_generic_entry(
    ctx: &mut ModuleCtx<'_>,
    entry: &GenericRelease,
    default_forge_url: &str,
) -> Result<()> {
    ctx.emit_step(
        Some(ModuleId::GithubReleases),
        format!("{} from {}", entry.binary, entry.repo),
    );
    if release_skip_installed(ctx, &entry.binary) {
        return Ok(());
    }

    let forge_url = entry.forge_url.as_deref().unwrap_or(default_forge_url);
    let forge = require_forge(ctx, ctx.forge, forge_url)?;
    let tag = fetch_latest_tag(ctx, forge, forge_url, &entry.repo)?;
    let action = decide_for_binary(ctx, &entry.binary, &tag);
    if let ReleaseAction::Current { tag: current } = action {
        ctx.record_current(ModuleId::GithubReleases, &entry.binary, Some(&current));
        return Ok(());
    }

    let sys_arch = ctx.runner.dpkg_arch()?;
    let arch_value = entry
        .arch_map
        .get(&sys_arch)
        .map(String::as_str)
        .unwrap_or(&sys_arch);
    let asset = render_asset_name(&entry.asset_pattern, &tag, arch_value);

    let tmp = tempdir().map_err(|source| ModuleError::Io {
        path: std::env::temp_dir(),
        source,
    })?;
    let archive_path = tmp.path().join(&asset);
    forge
        .download_release_asset(
            forge_url,
            &entry.repo,
            &tag,
            &asset,
            &archive_path,
            &entry.binary,
        )
        .map_err(|err| {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Fail,
                format!("Failed to download {asset} from {forge_url}/{}", entry.repo),
            );
            ModuleError::DownloadFailed {
                url: format!("{forge_url}/{}/releases/download/{tag}/{asset}", entry.repo),
                message: err.to_string(),
            }
        })?;

    verify_optional_release_sha256(
        ctx,
        forge,
        &archive_path,
        forge_url,
        &entry.repo,
        &tag,
        &asset,
    )?;

    let dest = ctx.system_path("/usr/local/bin").join(&entry.binary);
    forge
        .extract_tar_gz_binary(&archive_path, &entry.binary, &dest)
        .map_err(|err| {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Fail,
                format!("Failed to extract {} from {asset}", entry.binary),
            );
            ModuleError::VerificationFailed(err.to_string())
        })?;

    ctx.state
        .set(&format!("github_release.{}", entry.binary), &tag)?;
    record_release_outcome(ctx, &entry.binary, &action, &tag);
    Ok(())
}

fn install_bandwhich(ctx: &mut ModuleCtx<'_>, forge_url: &str) -> Result<()> {
    if release_skip_installed(ctx, "bandwhich") {
        return Ok(());
    }
    ctx.emit_step(Some(ModuleId::GithubReleases), "bandwhich");

    let forge = require_forge(ctx, ctx.forge, forge_url)?;
    let repo = "imsnif/bandwhich";
    let tag = fetch_latest_tag(ctx, forge, forge_url, repo)?;
    let action = decide_for_binary(ctx, "bandwhich", &tag);
    if let ReleaseAction::Current { tag: current } = action {
        ctx.record_current(ModuleId::GithubReleases, "bandwhich", Some(&current));
        return Ok(());
    }

    let sys_arch = ctx.runner.dpkg_arch()?;
    let target = match sys_arch.as_str() {
        "amd64" => "x86_64-unknown-linux-musl",
        "arm64" => "aarch64-unknown-linux-musl",
        other => {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Skip,
                format!("bandwhich: no prebuilt binary for {other}"),
            );
            return Ok(());
        }
    };
    let asset = format!("bandwhich-{tag}-{target}.tar.gz");
    let tmp = tempdir().map_err(|source| ModuleError::Io {
        path: std::env::temp_dir(),
        source,
    })?;
    let archive_path = tmp.path().join("bandwhich.tar.gz");
    forge
        .download_release_asset(forge_url, repo, &tag, &asset, &archive_path, "bandwhich")
        .map_err(|err| {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Fail,
                format!("Failed to download bandwhich from {forge_url}/{repo}: {err}"),
            );
            ModuleError::DownloadFailed {
                url: format!("{forge_url}/{repo}/releases/download/{tag}/{asset}"),
                message: err.to_string(),
            }
        })?;
    verify_optional_release_sha256(ctx, forge, &archive_path, forge_url, repo, &tag, &asset)?;

    let dest = ctx.system_path("/usr/local/bin/bandwhich");
    forge
        .extract_tar_gz_binary(&archive_path, "bandwhich", &dest)
        .map_err(|err| {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Fail,
                format!("Failed to extract bandwhich: {err}"),
            );
            ModuleError::VerificationFailed(err.to_string())
        })?;

    ctx.state.set("github_release.bandwhich", &tag)?;
    record_release_outcome(ctx, "bandwhich", &action, &tag);
    Ok(())
}

fn install_vortix(ctx: &mut ModuleCtx<'_>, forge_url: &str) -> Result<()> {
    if release_skip_installed(ctx, "vortix") {
        return Ok(());
    }
    ctx.emit_step(Some(ModuleId::GithubReleases), "vortix");

    let forge = require_forge(ctx, ctx.forge, forge_url)?;
    let repo = "Harry-kp/vortix";
    let tag = fetch_latest_tag(ctx, forge, forge_url, repo)?;
    let action = decide_for_binary(ctx, "vortix", &tag);
    if let ReleaseAction::Current { tag: current } = action {
        ctx.record_current(ModuleId::GithubReleases, "vortix", Some(&current));
        return Ok(());
    }

    let tmp = tempdir().map_err(|source| ModuleError::Io {
        path: std::env::temp_dir(),
        source,
    })?;
    let installer = tmp.path().join("vortix-installer.sh");
    forge
        .download_release_asset(
            forge_url,
            repo,
            &tag,
            "vortix-installer.sh",
            &installer,
            "vortix installer",
        )
        .map_err(|err| {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Fail,
                format!("Failed to download vortix installer from {forge_url}/{repo}: {err}"),
            );
            ModuleError::DownloadFailed {
                url: format!("{forge_url}/{repo}/releases/download/{tag}/vortix-installer.sh"),
                message: err.to_string(),
            }
        })?;

    let digest = sha256_file(&installer).unwrap_or_else(|_| "<unavailable>".to_string());
    ctx.emit_log(
        Some(ModuleId::GithubReleases),
        LogLevel::Info,
        format!("vortix installer sha256: {digest}"),
    );

    let installer_str = installer.to_string_lossy().into_owned();
    let out = ctx.runner.run_quiet(
        "env",
        &[
            "CARGO_DIST_FORCE_INSTALL_DIR=/usr/local",
            "sh",
            &installer_str,
        ],
    )?;
    if !out.success() {
        ctx.emit_log(
            Some(ModuleId::GithubReleases),
            LogLevel::Fail,
            "vortix installer exited non-zero",
        );
        return Err(ModuleError::CommandFailed {
            command: format!("env CARGO_DIST_FORCE_INSTALL_DIR=/usr/local sh {installer_str}"),
            message: out.stderr.trim().to_string(),
        }
        .into());
    }

    ctx.state.set("github_release.vortix", &tag)?;
    record_release_outcome(ctx, "vortix", &action, &tag);
    Ok(())
}

fn install_somo(ctx: &mut ModuleCtx<'_>, forge_url: &str) -> Result<()> {
    if release_skip_installed(ctx, "somo") {
        return Ok(());
    }
    let sys_arch = ctx.runner.dpkg_arch()?;
    if sys_arch != "amd64" {
        ctx.emit_log(
            Some(ModuleId::GithubReleases),
            LogLevel::Skip,
            format!("somo: only amd64 .deb available (skip on {sys_arch})"),
        );
        return Ok(());
    }

    ctx.emit_step(Some(ModuleId::GithubReleases), "somo");
    let forge = require_forge(ctx, ctx.forge, forge_url)?;
    let repo = "theopfr/somo";
    let release = forge.latest_release_api(forge_url, repo).map_err(|err| {
        ctx.emit_log(
            Some(ModuleId::GithubReleases),
            LogLevel::Fail,
            format!("Failed to fetch somo release metadata: {err}"),
        );
        ModuleError::DownloadFailed {
            url: format!("{forge_url}/{repo}/releases/latest"),
            message: err.to_string(),
        }
    })?;
    let tag = release.tag_name;
    if tag.is_empty() || tag == "null" {
        ctx.emit_log(
            Some(ModuleId::GithubReleases),
            LogLevel::Fail,
            format!("No latest release found for {repo}"),
        );
        return Err(ModuleError::DownloadFailed {
            url: format!("{forge_url}/{repo}/releases/latest"),
            message: format!("No latest release found for {repo}"),
        }
        .into());
    }
    let Some(deb_asset) = release.assets.iter().find(|a| a.name.ends_with(".deb")) else {
        ctx.emit_warn(
            ModuleId::GithubReleases,
            "No .deb found in latest somo release — install manually: cargo install somo",
        );
        return Ok(());
    };
    if deb_asset.browser_download_url.is_empty() {
        ctx.emit_warn(
            ModuleId::GithubReleases,
            "No .deb found in latest somo release — install manually: cargo install somo",
        );
        return Ok(());
    }

    let action = decide_for_binary(ctx, "somo", &tag);
    if let ReleaseAction::Current { tag: current } = action {
        ctx.record_current(ModuleId::GithubReleases, "somo", Some(&current));
        return Ok(());
    }

    let deb_tmp = Builder::new()
        .suffix(".deb")
        .tempfile()
        .map_err(|source| ModuleError::Io {
            path: std::env::temp_dir(),
            source,
        })?;
    forge
        .download_to_file(&deb_asset.browser_download_url, deb_tmp.path(), "somo")
        .map_err(|err| {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Fail,
                format!("Failed to download somo .deb: {err}"),
            );
            ModuleError::DownloadFailed {
                url: deb_asset.browser_download_url.clone(),
                message: err.to_string(),
            }
        })?;
    let sha_url = format!("{}.sha256", deb_asset.browser_download_url);
    verify_optional_url_sha256(ctx, forge, deb_tmp.path(), &deb_asset.name, &sha_url)?;
    install_dpkg_deb(ctx, deb_tmp.path(), "somo")?;

    ctx.state.set("github_release.somo", &tag)?;
    record_release_outcome(ctx, "somo", &action, &tag);
    Ok(())
}

fn install_systemd_manager_tui(ctx: &mut ModuleCtx<'_>, forge_url: &str) -> Result<()> {
    let binary = "systemd-manager-tui";
    if release_skip_installed(ctx, binary) {
        return Ok(());
    }
    let sys_arch = ctx.runner.dpkg_arch()?;
    if !matches!(sys_arch.as_str(), "amd64" | "arm64") {
        ctx.emit_log(
            Some(ModuleId::GithubReleases),
            LogLevel::Skip,
            format!("{binary}: only amd64/arm64 .deb available (skip on {sys_arch})"),
        );
        return Ok(());
    }

    ctx.emit_step(Some(ModuleId::GithubReleases), binary);
    let forge = require_forge(ctx, ctx.forge, forge_url)?;
    let repo = "Matheus-git/systemd-manager-tui";
    let tag = fetch_latest_tag(ctx, forge, forge_url, repo)?;
    let action = decide_for_binary(ctx, binary, &tag);
    if let ReleaseAction::Current { tag: current } = action {
        ctx.record_current(ModuleId::GithubReleases, binary, Some(&current));
        return Ok(());
    }

    let version = tag.strip_prefix('v').unwrap_or(&tag);
    let asset = format!("systemd-manager-tui_{version}_{sys_arch}.deb");
    let deb_tmp = Builder::new()
        .suffix(".deb")
        .tempfile()
        .map_err(|source| ModuleError::Io {
            path: std::env::temp_dir(),
            source,
        })?;
    forge
        .download_release_asset(forge_url, repo, &tag, &asset, deb_tmp.path(), binary)
        .map_err(|err| {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Fail,
                format!("Failed to download {binary} from {forge_url}/{repo}: {err}"),
            );
            ModuleError::DownloadFailed {
                url: format!("{forge_url}/{repo}/releases/download/{tag}/{asset}"),
                message: err.to_string(),
            }
        })?;
    verify_optional_release_sha256(ctx, forge, deb_tmp.path(), forge_url, repo, &tag, &asset)?;
    install_dpkg_deb(ctx, deb_tmp.path(), binary)?;

    ctx.state.set("github_release.systemd-manager-tui", &tag)?;
    record_release_outcome(ctx, binary, &action, &tag);
    Ok(())
}

fn install_bat(ctx: &mut ModuleCtx<'_>, forge_url: &str) -> Result<()> {
    if release_skip_installed(ctx, "bat") {
        return Ok(());
    }
    let sys_arch = ctx.runner.dpkg_arch()?;
    let target = match sys_arch.as_str() {
        "amd64" => "x86_64-unknown-linux-gnu",
        "arm64" => "aarch64-unknown-linux-gnu",
        other => {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Skip,
                format!("bat: no prebuilt binary for {other}"),
            );
            return Ok(());
        }
    };

    ctx.emit_step(Some(ModuleId::GithubReleases), "bat");
    let forge = require_forge(ctx, ctx.forge, forge_url)?;
    let repo = "sharkdp/bat";
    let tag = fetch_latest_tag(ctx, forge, forge_url, repo)?;
    let action = decide_for_binary(ctx, "bat", &tag);
    if let ReleaseAction::Current { tag: current } = action {
        ctx.record_current(ModuleId::GithubReleases, "bat", Some(&current));
        return Ok(());
    }

    let version = tag.strip_prefix('v').unwrap_or(&tag);
    let asset = format!("bat-v{version}-{target}.tar.gz");
    let tmp = tempdir().map_err(|source| ModuleError::Io {
        path: std::env::temp_dir(),
        source,
    })?;
    let archive_path = tmp.path().join(&asset);
    forge
        .download_release_asset(forge_url, repo, &tag, &asset, &archive_path, "bat")
        .map_err(|err| {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Fail,
                format!("Failed to download bat from {forge_url}/{repo}: {err}"),
            );
            ModuleError::DownloadFailed {
                url: format!("{forge_url}/{repo}/releases/download/{tag}/{asset}"),
                message: err.to_string(),
            }
        })?;
    verify_optional_release_sha256(ctx, forge, &archive_path, forge_url, repo, &tag, &asset)?;

    let dest = ctx.system_path("/usr/local/bin/bat");
    forge
        .extract_tar_gz_binary(&archive_path, "bat", &dest)
        .map_err(|err| {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Fail,
                format!("Failed to extract bat: {err}"),
            );
            ModuleError::VerificationFailed(err.to_string())
        })?;

    ctx.state.set("github_release.bat", &tag)?;
    record_release_outcome(ctx, "bat", &action, &tag);
    Ok(())
}

fn install_fresh(ctx: &mut ModuleCtx<'_>, forge_url: &str) -> Result<()> {
    if release_skip_installed(ctx, "fresh") {
        return Ok(());
    }
    let sys_arch = ctx.runner.dpkg_arch()?;
    if !matches!(sys_arch.as_str(), "amd64" | "arm64") {
        ctx.emit_log(
            Some(ModuleId::GithubReleases),
            LogLevel::Skip,
            format!("fresh: only amd64/arm64 .deb available (skip on {sys_arch})"),
        );
        return Ok(());
    }

    ctx.emit_step(Some(ModuleId::GithubReleases), "fresh");
    let forge = require_forge(ctx, ctx.forge, forge_url)?;
    let repo = "sinelaw/fresh";
    let tag = fetch_latest_tag(ctx, forge, forge_url, repo)?;
    let action = decide_for_binary(ctx, "fresh", &tag);
    if let ReleaseAction::Current { tag: current } = action {
        ctx.record_current(ModuleId::GithubReleases, "fresh", Some(&current));
        return Ok(());
    }

    let version = tag.strip_prefix('v').unwrap_or(&tag);
    let asset = format!("fresh-editor_{version}-1_{sys_arch}.deb");
    let deb_tmp = Builder::new()
        .suffix(".deb")
        .tempfile()
        .map_err(|source| ModuleError::Io {
            path: std::env::temp_dir(),
            source,
        })?;
    forge
        .download_release_asset(forge_url, repo, &tag, &asset, deb_tmp.path(), "fresh")
        .map_err(|err| {
            ctx.emit_log(
                Some(ModuleId::GithubReleases),
                LogLevel::Fail,
                format!("Failed to download fresh from {forge_url}/{repo}: {err}"),
            );
            ModuleError::DownloadFailed {
                url: format!("{forge_url}/{repo}/releases/download/{tag}/{asset}"),
                message: err.to_string(),
            }
        })?;
    verify_optional_release_sha256(ctx, forge, deb_tmp.path(), forge_url, repo, &tag, &asset)?;
    install_dpkg_deb(ctx, deb_tmp.path(), "fresh")?;

    ctx.state.set("github_release.fresh", &tag)?;
    record_release_outcome(ctx, "fresh", &action, &tag);
    Ok(())
}
