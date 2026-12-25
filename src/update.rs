use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use tempfile::{Builder, NamedTempFile};
use thiserror::Error;

use crate::cli::ProgressMode;
use crate::events::LogLevel;
use crate::forge::{
    normalize_forge_url, release_download_url, validate_repo, verify_sha256_from_file,
    ChecksumOutcome, ForgeClient, ForgeError,
};
use crate::layout::{
    validate_prefix, Layout, LayoutError, ManagedMeta, DEFAULT_FORGE_URL, DEFAULT_REPO,
    MANAGED_META_FILE,
};
use crate::runtime::process::run_command_supervised;
use crate::runtime::user_exec::XDG_ENV_VARS;
use crate::runtime::{run_supervised, Cancellation, FileLock, Redactor, RuntimeError, SpawnSpec};

const PASSIVE_CHECK_TIMEOUT: Duration = Duration::from_secs(4);
const VALIDATE_TIMEOUT: Duration = Duration::from_secs(10);
const VALIDATE_STOP_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Error)]
pub enum UpdateError {
    #[error(transparent)]
    Forge(#[from] ForgeError),
    #[error(transparent)]
    Layout(#[from] LayoutError),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error("Invalid release version tag: '{0}'")]
    InvalidTag(String),
    #[error("Unsupported architecture for release binary: '{0}'")]
    UnsupportedArch(String),
    #[error("No previous version available to roll back")]
    NoPreviousVersion,
    #[error("Refusing to modify unmanaged path: {0}")]
    UnmanagedPath(PathBuf),
    #[error("Checksum missing or unavailable at {0}. Existing version retained.")]
    ChecksumRequired(String),
    #[error("Validation failed for vm-init {expected} at {path}: {reason}")]
    ValidationFailed {
        path: PathBuf,
        expected: String,
        reason: String,
    },
    #[error("Build failed for repository {repo}: {reason}")]
    BuildFailed { repo: PathBuf, reason: String },
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateAction {
    Check,
    Apply,
    Rollback,
    FromFile(PathBuf),
    FromRepo(PathBuf),
}

impl From<crate::cli::UpdateAction> for UpdateAction {
    fn from(value: crate::cli::UpdateAction) -> Self {
        match value {
            crate::cli::UpdateAction::Check => UpdateAction::Check,
            crate::cli::UpdateAction::Upgrade => UpdateAction::Apply,
            crate::cli::UpdateAction::Rollback => UpdateAction::Rollback,
            crate::cli::UpdateAction::FromFile(path) => UpdateAction::FromFile(path),
            crate::cli::UpdateAction::FromRepo(path) => UpdateAction::FromRepo(path),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    Managed,
    Standalone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateNotice {
    pub current_version: String,
    pub latest_version: String,
    pub download_url: String,
    pub forge_url: String,
    pub repo: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    AlreadyManaged,
    SkippedExisting {
        existing: PathBuf,
    },
    SkippedByEnv,
    Installed {
        binary: PathBuf,
        symlink: Option<PathBuf>,
    },
}

fn semver_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})$")
            .expect("semver regex must compile")
    })
}

pub fn normalize_semver(raw: &str) -> Result<String, UpdateError> {
    let trimmed = raw.strip_prefix('v').unwrap_or(raw);
    if !semver_re().is_match(trimmed) {
        return Err(UpdateError::InvalidTag(raw.to_string()));
    }
    Ok(trimmed.to_string())
}

fn parse_semver_tuple(raw: &str) -> Result<(u64, u64, u64), UpdateError> {
    let norm = normalize_semver(raw)?;
    let mut parts = norm.split('.');
    let major = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| UpdateError::InvalidTag(raw.to_string()))?;
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| UpdateError::InvalidTag(raw.to_string()))?;
    let patch = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| UpdateError::InvalidTag(raw.to_string()))?;
    Ok((major, minor, patch))
}

pub fn is_version_newer(latest: &str, current: &str) -> bool {
    match (parse_semver_tuple(latest), parse_semver_tuple(current)) {
        (Ok(l), Ok(c)) => l > c,
        _ => false,
    }
}

pub fn release_asset_name() -> Result<&'static str, UpdateError> {
    release_asset_name_for_arch(std::env::consts::ARCH)
}

pub fn release_asset_name_for_arch(arch: &str) -> Result<&'static str, UpdateError> {
    match arch {
        "x86_64" | "amd64" => Ok("vm-init-linux-amd64"),
        "aarch64" | "arm64" => Ok("vm-init-linux-arm64"),
        other => Err(UpdateError::UnsupportedArch(other.to_string())),
    }
}

pub fn detect_run_mode(layout: &Layout, current_exe: &Path) -> RunMode {
    if !layout.prefix.join(MANAGED_META_FILE).is_file() {
        return RunMode::Standalone;
    }
    let managed_bin = layout.prefix.join("bin/vm-init");
    let legacy_script = layout.prefix.join("app/vm-init.sh");
    if paths_refer_to_same_target(current_exe, &managed_bin)
        || paths_refer_to_same_target(current_exe, &legacy_script)
    {
        RunMode::Managed
    } else {
        RunMode::Standalone
    }
}

fn paths_refer_to_same_target(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        if ca == cb {
            return true;
        }
    }
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
        _ => false,
    }
}

pub fn resolve_forge_and_repo(
    layout: &Layout,
    forge_override: Option<(&str, &str)>,
) -> Result<(String, String), UpdateError> {
    let saved = ManagedMeta::read_from(&layout.prefix).ok().flatten();
    let env_forge = std::env::var("VM_INIT_FORGE_URL")
        .ok()
        .filter(|s| !s.is_empty());
    let env_repo = std::env::var("VM_INIT_REPO").ok().filter(|s| !s.is_empty());

    let raw_forge = forge_override
        .map(|(f, _)| f)
        .or(env_forge.as_deref())
        .or_else(|| saved.as_ref().map(|m| m.forge_url.as_str()))
        .unwrap_or(DEFAULT_FORGE_URL);
    let raw_repo = forge_override
        .map(|(_, r)| r)
        .or(env_repo.as_deref())
        .or_else(|| saved.as_ref().map(|m| m.repo.as_str()))
        .unwrap_or(DEFAULT_REPO);

    let forge_url = normalize_forge_url(raw_forge)?;
    let repo = validate_repo(raw_repo)?.to_string();
    Ok((forge_url, repo))
}

fn resolve_latest_tag(
    forge: &ForgeClient,
    forge_url: &str,
    repo: &str,
    timeout: Duration,
    allow_api_fallback: bool,
) -> Result<String, UpdateError> {
    if let Ok(override_tag) = std::env::var("VM_INIT_UPDATE_LATEST_OVERRIDE") {
        let trimmed = override_tag.trim();
        if !trimmed.is_empty() {
            let norm = normalize_semver(trimmed)?;
            return Ok(format!("v{norm}"));
        }
    }

    let tag = match forge.latest_tag_via_redirect(forge_url, repo, timeout) {
        Ok(tag) => tag,
        Err(ForgeError::HttpStatus { status, .. })
            if allow_api_fallback
                && matches!(status, 401 | 403 | 404)
                && forge.has_token_for(forge_url).unwrap_or(false) =>
        {
            forge.latest_release_api(forge_url, repo)?.tag_name
        }
        Err(err) => return Err(err.into()),
    };
    let norm = normalize_semver(&tag)?;
    Ok(format!("v{norm}"))
}

/// Perform a passive, non-fatal 4-second redirect check for a newer release.
/// Respects `VM_INIT_UPDATE_CHECK=0` and `VM_INIT_UPDATE_LATEST_OVERRIDE`.
pub fn check_passive_notice(
    layout: &Layout,
    forge: &ForgeClient,
    current_version: &str,
    forge_override: Option<(&str, &str)>,
) -> Option<UpdateNotice> {
    if std::env::var("VM_INIT_UPDATE_CHECK").ok().as_deref() == Some("0") {
        return None;
    }
    let (forge_url, repo) = resolve_forge_and_repo(layout, forge_override).ok()?;
    let latest_tag =
        resolve_latest_tag(forge, &forge_url, &repo, PASSIVE_CHECK_TIMEOUT, false).ok()?;
    let latest_version = normalize_semver(&latest_tag).ok()?;
    if !is_version_newer(&latest_version, current_version) {
        return None;
    }
    let asset = release_asset_name().ok()?;
    let download_url = release_download_url(&forge_url, &repo, &latest_tag, asset).ok()?;
    Some(UpdateNotice {
        current_version: current_version.to_string(),
        latest_version,
        download_url,
        forge_url,
        repo,
    })
}

/// Install the currently running standalone executable into `<prefix>/bin/vm-init` only when
/// no binary exists there yet and `VM_INIT_NO_SELF_INSTALL != 1`.
pub fn install_self_if_standalone(
    layout: &Layout,
    current_exe: &Path,
    forge_url: &str,
    repo: &str,
    current_version: &str,
    cancel: &Cancellation,
) -> Result<InstallOutcome, UpdateError> {
    if detect_run_mode(layout, current_exe) == RunMode::Managed {
        return Ok(InstallOutcome::AlreadyManaged);
    }
    if std::env::var("VM_INIT_NO_SELF_INSTALL").ok().as_deref() == Some("1") {
        return Ok(InstallOutcome::SkippedByEnv);
    }
    let target = layout.prefix.join("bin/vm-init");
    if target.symlink_metadata().is_ok() {
        return Ok(InstallOutcome::SkippedExisting { existing: target });
    }

    validate_prefix(&layout.prefix)?;
    check_command_symlink_safe(&layout.prefix, &layout.bin_dir, layout.no_symlink)?;
    let normalized_forge = normalize_forge_url(forge_url)?;
    let valid_repo = validate_repo(repo)?.to_string();
    let expected_ver = normalize_semver(current_version)?;

    let bin_root = layout.prefix.join("bin");
    fs::create_dir_all(&bin_root).map_err(|source| UpdateError::Io {
        path: bin_root.clone(),
        source,
    })?;
    fs::set_permissions(&bin_root, fs::Permissions::from_mode(0o755)).map_err(|source| {
        UpdateError::Io {
            path: bin_root.clone(),
            source,
        }
    })?;

    let mut tmp = NamedTempFile::new_in(&bin_root).map_err(|source| UpdateError::Io {
        path: bin_root.clone(),
        source,
    })?;
    {
        let mut src = File::open(current_exe).map_err(|source| UpdateError::Io {
            path: current_exe.to_path_buf(),
            source,
        })?;
        io::copy(&mut src, &mut tmp).map_err(|source| UpdateError::Io {
            path: tmp.path().to_path_buf(),
            source,
        })?;
        tmp.as_file().sync_all().map_err(|source| UpdateError::Io {
            path: tmp.path().to_path_buf(),
            source,
        })?;
    }
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755)).map_err(|source| {
        UpdateError::Io {
            path: tmp.path().to_path_buf(),
            source,
        }
    })?;
    // Close write descriptor before executing staged binary to avoid ETXTBSY on Linux.
    let staged_path = tmp.into_temp_path();
    validate_binary(&staged_path, &expected_ver, cancel)?;
    staged_path
        .persist(&target)
        .map_err(|err| UpdateError::Io {
            path: target.clone(),
            source: err.error,
        })?;

    ManagedMeta {
        bin_dir: layout.bin_dir.clone(),
        no_symlink: layout.no_symlink,
        forge_url: normalized_forge,
        repo: valid_repo,
    }
    .write_to(&layout.prefix)?;

    let created_link =
        ensure_command_symlink(&layout.prefix, &layout.bin_dir, layout.no_symlink, &target)?;
    Ok(InstallOutcome::Installed {
        binary: target,
        symlink: created_link,
    })
}

fn check_command_symlink_safe(
    prefix: &Path,
    bin_dir: &Path,
    no_symlink: bool,
) -> Result<(), UpdateError> {
    let bin_root = prefix.join("bin");
    if no_symlink || paths_refer_to_same_target(bin_dir, &bin_root) {
        return Ok(());
    }
    let link_path = bin_dir.join("vm-init");
    if let Ok(meta) = fs::symlink_metadata(&link_path) {
        if !meta.file_type().is_symlink() {
            return Err(UpdateError::UnmanagedPath(link_path));
        }
    }
    Ok(())
}

fn ensure_command_symlink(
    prefix: &Path,
    bin_dir: &Path,
    no_symlink: bool,
    target: &Path,
) -> Result<Option<PathBuf>, UpdateError> {
    let bin_root = prefix.join("bin");
    if no_symlink || paths_refer_to_same_target(bin_dir, &bin_root) {
        return Ok(None);
    }
    check_command_symlink_safe(prefix, bin_dir, no_symlink)?;
    fs::create_dir_all(bin_dir).map_err(|source| UpdateError::Io {
        path: bin_dir.to_path_buf(),
        source,
    })?;
    let link_path = bin_dir.join("vm-init");
    let tmp_link = bin_dir.join(format!(".vm-init.link.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_link);
    symlink(target, &tmp_link).map_err(|source| UpdateError::Io {
        path: tmp_link.clone(),
        source,
    })?;
    if let Err(source) = fs::rename(&tmp_link, &link_path) {
        let _ = fs::remove_file(&tmp_link);
        return Err(UpdateError::Io {
            path: link_path,
            source,
        });
    }
    Ok(Some(link_path))
}

/// Run `update --check`, `update`, or `update --rollback` in either managed or standalone mode.
pub fn run_update(
    layout: &Layout,
    forge: &ForgeClient,
    action: UpdateAction,
    current_exe: &Path,
    current_version: &str,
    forge_override: Option<(&str, &str)>,
) -> Result<(), UpdateError> {
    if action == UpdateAction::Check {
        let (forge_url, repo) = resolve_forge_and_repo(layout, forge_override)?;
        forge.emit_log(
            LogLevel::Step,
            format!("Checking for updates to vm-init {current_version}"),
        );
        let latest_tag =
            resolve_latest_tag(forge, &forge_url, &repo, forge.env().curl_max_time, true)?;
        let latest_ver = normalize_semver(&latest_tag)?;
        if is_version_newer(&latest_ver, current_version) {
            forge.emit_log(
                LogLevel::Info,
                format!("Update available: {current_version} -> {latest_ver}"),
            );
        } else {
            forge.emit_log(
                LogLevel::Ok,
                format!("Already up to date ({current_version})"),
            );
        }
        return Ok(());
    }

    match detect_run_mode(layout, current_exe) {
        RunMode::Managed => {
            run_managed_update(layout, forge, action, current_version, forge_override)
        }
        RunMode::Standalone => run_standalone_update(
            layout,
            forge,
            action,
            current_exe,
            current_version,
            forge_override,
        ),
    }
}

fn run_managed_update(
    layout: &Layout,
    forge: &ForgeClient,
    action: UpdateAction,
    current_version: &str,
    forge_override: Option<(&str, &str)>,
) -> Result<(), UpdateError> {
    validate_prefix(&layout.prefix)?;
    fs::create_dir_all(&layout.state_dir).map_err(|source| UpdateError::Io {
        path: layout.state_dir.clone(),
        source,
    })?;
    let _run_lock = FileLock::try_acquire(&layout.state_dir.join("run.lock"))?;

    let target = layout.prefix.join("bin/vm-init");
    let pending = layout.prefix.join(".bin-pending");
    let previous = layout.prefix.join(".bin-previous");

    // Auto-restore any interrupted swap before performing the requested apply or rollback.
    recover_pending_binary(&pending, &target, forge)?;

    // Refuse unmanaged symlinks/directories at backup paths.
    ensure_regular_or_absent(&previous)?;

    let stage_dir = Builder::new()
        .prefix(".update-stage.")
        .tempdir_in(&layout.prefix)
        .map_err(|source| UpdateError::Io {
            path: layout.prefix.clone(),
            source,
        })?;
    let staged = stage_dir.path().join("vm-init");

    let (expected, is_rollback, resolved_forge) = match action {
        UpdateAction::Rollback => {
            if !is_regular_file(&previous) {
                return Err(UpdateError::NoPreviousVersion);
            }
            copy_and_sync(&previous, &staged, 0o755)?;
            let version = probe_binary_version(&staged, forge.cancel())?;
            validate_binary(&staged, &version, forge.cancel())?;
            (version, true, None)
        }
        UpdateAction::FromFile(ref source_path) => {
            let version = stage_local_binary(source_path, &staged, 0o755, forge)?;
            (version, false, None)
        }
        UpdateAction::FromRepo(ref repo_dir) => {
            let version = stage_repo_build(repo_dir, stage_dir.path(), &staged, 0o755, forge)?;
            (version, false, None)
        }
        UpdateAction::Apply => {
            let (forge_url, repo) = resolve_forge_and_repo(layout, forge_override)?;
            forge.emit_log(
                LogLevel::Step,
                format!("Checking for updates to vm-init {current_version}"),
            );
            let latest_tag =
                resolve_latest_tag(forge, &forge_url, &repo, forge.env().curl_max_time, true)?;
            let latest_ver = normalize_semver(&latest_tag)?;
            if !is_version_newer(&latest_ver, current_version) {
                forge.emit_log(
                    LogLevel::Ok,
                    format!("Already up to date ({current_version})"),
                );
                return Ok(());
            }
            let asset_name = release_asset_name()?;
            forge.emit_log(LogLevel::Step, format!("Downloading {latest_tag}"));
            forge.download_release_asset(
                &forge_url,
                &repo,
                &latest_tag,
                asset_name,
                &staged,
                asset_name,
            )?;
            forge.emit_log(LogLevel::Step, "Verifying checksum");
            let sha_asset = format!("{asset_name}.sha256");
            match forge.verify_sha256_for_release_asset(
                &staged,
                &forge_url,
                &repo,
                &latest_tag,
                &sha_asset,
            )? {
                ChecksumOutcome::Verified { .. } => {}
                ChecksumOutcome::Missing { url } => {
                    return Err(UpdateError::ChecksumRequired(url));
                }
            }
            fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).map_err(|source| {
                UpdateError::Io {
                    path: staged.clone(),
                    source,
                }
            })?;
            validate_binary(&staged, &latest_ver, forge.cancel())?;
            (latest_ver, false, Some((forge_url, repo)))
        }
        UpdateAction::Check => unreachable!("Check handled before mode dispatch"),
    };

    let saved_meta = ManagedMeta::read_from(&layout.prefix)?;
    let (symlink_bin_dir, symlink_no_symlink) = match &saved_meta {
        Some(meta) => (meta.bin_dir.clone(), meta.no_symlink),
        None => (layout.bin_dir.clone(), layout.no_symlink),
    };
    if !is_rollback {
        check_command_symlink_safe(&layout.prefix, &symlink_bin_dir, symlink_no_symlink)?;
    }

    let bin_root = layout.prefix.join("bin");
    fs::create_dir_all(&bin_root).map_err(|source| UpdateError::Io {
        path: bin_root.clone(),
        source,
    })?;

    // Save current binary into .bin-pending (via copy+rename so target is never absent).
    let (has_pending_backup, old_symlink_target) =
        snapshot_target_to_pending(&target, stage_dir.path(), &pending)?;

    // Atomic swap into <prefix>/bin/vm-init.
    fs::rename(&staged, &target).map_err(|source| UpdateError::Io {
        path: target.clone(),
        source,
    })?;

    if let Err(err) = validate_binary(&target, &expected, forge.cancel()) {
        restore_after_failed_swap(
            &target,
            &pending,
            has_pending_backup,
            old_symlink_target.as_deref(),
            forge,
        );
        return Err(err);
    }

    if is_rollback {
        if has_pending_backup {
            let _ = fs::remove_file(&pending);
        }
        let _ = fs::remove_file(&previous);
        forge.emit_log(LogLevel::Ok, format!("Restored vm-init {expected}"));
    } else {
        if let Err(err) = ensure_command_symlink(
            &layout.prefix,
            &symlink_bin_dir,
            symlink_no_symlink,
            &target,
        ) {
            restore_after_failed_swap(
                &target,
                &pending,
                has_pending_backup,
                old_symlink_target.as_deref(),
                forge,
            );
            return Err(err);
        }
        if has_pending_backup {
            fs::rename(&pending, &previous).map_err(|source| UpdateError::Io {
                path: previous.clone(),
                source,
            })?;
        }
        if let Some((forge_url, repo)) = resolved_forge {
            let mut meta = saved_meta.unwrap_or(ManagedMeta {
                bin_dir: layout.bin_dir.clone(),
                no_symlink: layout.no_symlink,
                forge_url: forge_url.clone(),
                repo: repo.clone(),
            });
            if forge_override.is_some() {
                meta.forge_url = forge_url;
                meta.repo = repo;
            }
            meta.write_to(&layout.prefix)?;
        }
        retire_v1_artifacts(&layout.prefix)?;
        forge.emit_log(
            LogLevel::Ok,
            format!("Verified vm-init {expected} at {}", target.display()),
        );
    }
    Ok(())
}

fn run_standalone_update(
    layout: &Layout,
    forge: &ForgeClient,
    action: UpdateAction,
    current_exe: &Path,
    current_version: &str,
    forge_override: Option<(&str, &str)>,
) -> Result<(), UpdateError> {
    let dir = current_exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let filename = current_exe
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| UpdateError::UnmanagedPath(current_exe.to_path_buf()))?;
    let history = dir.join(format!(".{filename}.rollback"));
    let managed_marker = history.join("managed");
    if let Ok(meta) = fs::symlink_metadata(&history) {
        if meta.file_type().is_symlink()
            || !meta.file_type().is_dir()
            || !is_regular_file(&managed_marker)
        {
            return Err(UpdateError::UnmanagedPath(history));
        }
    } else {
        fs::create_dir_all(&history).map_err(|source| UpdateError::Io {
            path: history.clone(),
            source,
        })?;
        fs::set_permissions(&history, fs::Permissions::from_mode(0o700)).map_err(|source| {
            UpdateError::Io {
                path: history.clone(),
                source,
            }
        })?;
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&managed_marker)
            .map_err(|source| UpdateError::Io {
                path: managed_marker.clone(),
                source,
            })?;
    }

    let _lock = FileLock::try_acquire(&history.join("lock"))?;
    let pending = history.join("pending");
    let previous = history.join("previous");

    recover_pending_binary(&pending, current_exe, forge)?;
    ensure_regular_or_absent(&previous)?;

    let stage_dir = Builder::new()
        .prefix("stage.")
        .tempdir_in(&history)
        .map_err(|source| UpdateError::Io {
            path: history.clone(),
            source,
        })?;
    let staged = stage_dir.path().join("vm-init");
    let orig_mode = fs::metadata(current_exe)
        .map(|m| m.permissions().mode() & 0o7777)
        .unwrap_or(0o755);

    let (expected, is_rollback) = match action {
        UpdateAction::Rollback => {
            if !is_regular_file(&previous) {
                return Err(UpdateError::NoPreviousVersion);
            }
            copy_and_sync(&previous, &staged, orig_mode)?;
            let version = probe_binary_version(&staged, forge.cancel())?;
            validate_binary(&staged, &version, forge.cancel())?;
            (version, true)
        }
        UpdateAction::FromFile(ref source_path) => {
            let version = stage_local_binary(source_path, &staged, orig_mode, forge)?;
            (version, false)
        }
        UpdateAction::FromRepo(ref repo_dir) => {
            let version = stage_repo_build(repo_dir, stage_dir.path(), &staged, orig_mode, forge)?;
            (version, false)
        }
        UpdateAction::Apply => {
            let (forge_url, repo) = resolve_forge_and_repo(layout, forge_override)?;
            forge.emit_log(
                LogLevel::Step,
                format!("Checking for updates to vm-init {current_version}"),
            );
            let latest_tag =
                resolve_latest_tag(forge, &forge_url, &repo, forge.env().curl_max_time, true)?;
            let latest_ver = normalize_semver(&latest_tag)?;
            if !is_version_newer(&latest_ver, current_version) {
                forge.emit_log(
                    LogLevel::Ok,
                    format!("Already up to date ({current_version})"),
                );
                return Ok(());
            }
            let asset_name = release_asset_name()?;
            forge.emit_log(LogLevel::Step, format!("Downloading {latest_tag}"));
            forge.download_release_asset(
                &forge_url,
                &repo,
                &latest_tag,
                asset_name,
                &staged,
                asset_name,
            )?;
            forge.emit_log(LogLevel::Step, "Verifying checksum");
            let sha_asset = format!("{asset_name}.sha256");
            match forge.verify_sha256_for_release_asset(
                &staged,
                &forge_url,
                &repo,
                &latest_tag,
                &sha_asset,
            )? {
                ChecksumOutcome::Verified { .. } => {}
                ChecksumOutcome::Missing { url } => {
                    return Err(UpdateError::ChecksumRequired(url));
                }
            }
            fs::set_permissions(&staged, fs::Permissions::from_mode(orig_mode)).map_err(
                |source| UpdateError::Io {
                    path: staged.clone(),
                    source,
                },
            )?;
            validate_binary(&staged, &latest_ver, forge.cancel())?;
            (latest_ver, false)
        }
        UpdateAction::Check => unreachable!("Check handled before mode dispatch"),
    };

    let (has_pending_backup, old_symlink_target) =
        snapshot_target_to_pending(current_exe, stage_dir.path(), &pending)?;
    fs::rename(&staged, current_exe).map_err(|source| UpdateError::Io {
        path: current_exe.to_path_buf(),
        source,
    })?;

    if let Err(err) = validate_binary(current_exe, &expected, forge.cancel()) {
        restore_after_failed_swap(
            current_exe,
            &pending,
            has_pending_backup,
            old_symlink_target.as_deref(),
            forge,
        );
        return Err(err);
    }

    if is_rollback {
        if has_pending_backup {
            let _ = fs::remove_file(&pending);
        }
        let _ = fs::remove_file(&previous);
        forge.emit_log(LogLevel::Ok, format!("Restored vm-init {expected}"));
    } else {
        if has_pending_backup {
            fs::rename(&pending, &previous).map_err(|source| UpdateError::Io {
                path: previous.clone(),
                source,
            })?;
        }
        forge.emit_log(
            LogLevel::Ok,
            format!("Verified vm-init {expected} at {}", current_exe.display()),
        );
    }
    Ok(())
}

fn recover_pending_binary(
    pending: &Path,
    target: &Path,
    forge: &ForgeClient,
) -> Result<(), UpdateError> {
    let meta = match fs::symlink_metadata(pending) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(UpdateError::Io {
                path: pending.to_path_buf(),
                source,
            })
        }
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(UpdateError::UnmanagedPath(pending.to_path_buf()));
    }
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|source| UpdateError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    fs::rename(pending, target).map_err(|source| UpdateError::Io {
        path: target.to_path_buf(),
        source,
    })?;
    forge.emit_log(
        LogLevel::Warn,
        "Restored previous binary from an interrupted update.",
    );
    Ok(())
}

fn ensure_regular_or_absent(path: &Path) -> Result<(), UpdateError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
            Err(UpdateError::UnmanagedPath(path.to_path_buf()))
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(source) => Err(UpdateError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

fn snapshot_target_to_pending(
    target: &Path,
    stage_dir: &Path,
    pending: &Path,
) -> Result<(bool, Option<PathBuf>), UpdateError> {
    let meta = match fs::symlink_metadata(target) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok((false, None)),
        Err(source) => {
            return Err(UpdateError::Io {
                path: target.to_path_buf(),
                source,
            })
        }
    };
    if meta.file_type().is_symlink() {
        let link_target = fs::read_link(target).map_err(|source| UpdateError::Io {
            path: target.to_path_buf(),
            source,
        })?;
        return Ok((false, Some(link_target)));
    }
    if !meta.file_type().is_file() {
        return Err(UpdateError::UnmanagedPath(target.to_path_buf()));
    }
    let mode = meta.permissions().mode() & 0o7777;
    let temp_old = stage_dir.join("old");
    copy_and_sync(target, &temp_old, mode)?;
    fs::rename(&temp_old, pending).map_err(|source| UpdateError::Io {
        path: pending.to_path_buf(),
        source,
    })?;
    Ok((true, None))
}

fn restore_after_failed_swap(
    target: &Path,
    pending: &Path,
    has_pending_backup: bool,
    old_symlink_target: Option<&Path>,
    forge: &ForgeClient,
) {
    if has_pending_backup && pending.exists() {
        if fs::rename(pending, target).is_ok() {
            forge.emit_log(
                LogLevel::Warn,
                "Previous binary restored after failed validation.",
            );
        } else {
            forge.emit_log(
                LogLevel::Fail,
                format!(
                    "Restore {} to {} before continuing.",
                    pending.display(),
                    target.display()
                ),
            );
        }
    } else if let Some(link_target) = old_symlink_target {
        let _ = fs::remove_file(target);
        if symlink(link_target, target).is_ok() {
            forge.emit_log(
                LogLevel::Warn,
                "Previous symlink restored after failed validation.",
            );
        }
    }
}

fn stage_local_binary(
    source_path: &Path,
    staged: &Path,
    mode: u32,
    forge: &ForgeClient,
) -> Result<String, UpdateError> {
    let meta = fs::metadata(source_path).map_err(|source| UpdateError::Io {
        path: source_path.to_path_buf(),
        source,
    })?;
    if !meta.is_file() {
        return Err(UpdateError::UnmanagedPath(source_path.to_path_buf()));
    }

    forge.emit_log(
        LogLevel::Step,
        format!("Staging local binary from {}", source_path.display()),
    );
    copy_and_sync(source_path, staged, mode)?;

    let mut sha_os = source_path.as_os_str().to_os_string();
    sha_os.push(".sha256");
    let sha_path = PathBuf::from(sha_os);
    match fs::metadata(&sha_path) {
        Ok(sha_meta) => {
            if !sha_meta.is_file() {
                return Err(UpdateError::UnmanagedPath(sha_path));
            }
            forge.emit_log(
                LogLevel::Step,
                format!("Verifying checksum against {}", sha_path.display()),
            );
            let target_name = source_path.file_name().and_then(|n| n.to_str());
            match verify_sha256_from_file(staged, &sha_path, target_name)? {
                ChecksumOutcome::Verified { .. } => {}
                ChecksumOutcome::Missing { url } => {
                    return Err(UpdateError::ChecksumRequired(url));
                }
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            forge.emit_log(
                LogLevel::Info,
                "No adjacent .sha256 file found; validating binary directly",
            );
        }
        Err(source) => {
            return Err(UpdateError::Io {
                path: sha_path,
                source,
            });
        }
    }

    let version = probe_binary_version(staged, forge.cancel())?;
    validate_binary(staged, &version, forge.cancel())?;
    Ok(version)
}

fn is_vm_init_manifest(content: &str) -> bool {
    let mut in_package = false;
    for raw_line in content.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if in_package {
            if let Some((key, val)) = line.split_once('=') {
                if key.trim() == "name" && val.trim() == "\"vm-init\"" {
                    return true;
                }
            }
        }
    }
    false
}

fn lookup_passwd_user(uid: u32) -> Option<(String, PathBuf)> {
    let content = fs::read_to_string("/etc/passwd").ok()?;
    for line in content.lines() {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let _pw = fields.next()?;
        let line_uid = fields.next()?.parse::<u32>().ok()?;
        let _gid = fields.next()?;
        let _gecos = fields.next()?;
        let home = fields.next()?;
        if line_uid == uid && !home.is_empty() {
            return Some((name.to_string(), PathBuf::from(home)));
        }
    }
    None
}

fn find_cargo_binary(home: Option<&Path>) -> Option<PathBuf> {
    if let Some(home_dir) = home {
        let candidate = home_dir.join(".cargo/bin/cargo");
        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_file() && (meta.permissions().mode() & 0o111) != 0 {
                return Some(candidate);
            }
        }
    }
    which::which("cargo").ok()
}

fn prepend_path_dir(dir: &Path) -> OsString {
    let mut parts = vec![dir.to_path_buf()];
    if let Some(existing) = std::env::var_os("PATH") {
        parts.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(parts).unwrap_or_else(|_| dir.as_os_str().to_os_string())
}

fn stage_repo_build(
    repo_dir: &Path,
    stage_dir: &Path,
    staged: &Path,
    mode: u32,
    forge: &ForgeClient,
) -> Result<String, UpdateError> {
    let repo_meta = fs::metadata(repo_dir).map_err(|source| UpdateError::BuildFailed {
        repo: repo_dir.to_path_buf(),
        reason: format!("cannot access repository directory: {source}"),
    })?;
    if !repo_meta.is_dir() {
        return Err(UpdateError::BuildFailed {
            repo: repo_dir.to_path_buf(),
            reason: "path is not a directory".to_string(),
        });
    }

    let cargo_toml = repo_dir.join("Cargo.toml");
    let manifest = fs::read_to_string(&cargo_toml).map_err(|_| UpdateError::BuildFailed {
        repo: repo_dir.to_path_buf(),
        reason: "missing Cargo.toml (not a vm-init source checkout)".to_string(),
    })?;
    if !is_vm_init_manifest(&manifest) {
        return Err(UpdateError::BuildFailed {
            repo: repo_dir.to_path_buf(),
            reason: "Cargo.toml does not define package \"vm-init\"".to_string(),
        });
    }

    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let current_euid = unsafe { libc::geteuid() };
    let owner_uid = repo_meta.uid();
    let owner_gid = repo_meta.gid();

    let mut drop_to: Option<(u32, u32, String, PathBuf)> = None;
    let mut isolated_target_dir: Option<PathBuf> = None;

    let cargo_bin = if current_euid == 0 && owner_uid != 0 {
        if let Some((owner_name, owner_home)) = lookup_passwd_user(owner_uid) {
            if let Some(bin) = find_cargo_binary(Some(&owner_home)) {
                drop_to = Some((owner_uid, owner_gid, owner_name, owner_home));
                bin
            } else {
                let root_home = std::env::var_os("HOME").map(PathBuf::from);
                isolated_target_dir = Some(stage_dir.join("cargo-target"));
                find_cargo_binary(root_home.as_deref()).ok_or_else(|| UpdateError::BuildFailed {
                    repo: repo_dir.to_path_buf(),
                    reason:
                        "cargo not found in PATH or ~/.cargo/bin; install Rust or use --from-file"
                            .to_string(),
                })?
            }
        } else {
            let root_home = std::env::var_os("HOME").map(PathBuf::from);
            isolated_target_dir = Some(stage_dir.join("cargo-target"));
            find_cargo_binary(root_home.as_deref()).ok_or_else(|| UpdateError::BuildFailed {
                repo: repo_dir.to_path_buf(),
                reason: "cargo not found in PATH or ~/.cargo/bin; install Rust or use --from-file"
                    .to_string(),
            })?
        }
    } else {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        find_cargo_binary(home.as_deref()).ok_or_else(|| UpdateError::BuildFailed {
            repo: repo_dir.to_path_buf(),
            reason: "cargo not found in PATH or ~/.cargo/bin; install Rust or use --from-file"
                .to_string(),
        })?
    };

    let target_dir = if let Some(ref iso) = isolated_target_dir {
        iso.clone()
    } else if let Some(env_target) = std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty())
    {
        let p = PathBuf::from(env_target);
        if p.is_absolute() {
            p
        } else {
            repo_dir.join(p)
        }
    } else {
        repo_dir.join("target")
    };

    let mut args = vec!["build", "--release", "--locked"];
    if repo_dir.join("vendor").is_dir() {
        args.push("--offline");
    }

    forge.emit_log(
        LogLevel::Step,
        format!("Building vm-init from {}", repo_dir.display()),
    );

    let mut cmd = Command::new(&cargo_bin);
    cmd.args(&args)
        .current_dir(repo_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(ref iso) = isolated_target_dir {
        cmd.env("CARGO_TARGET_DIR", iso);
    }

    if let Some((uid, gid, ref user_name, ref user_home)) = drop_to {
        for key in XDG_ENV_VARS {
            cmd.env_remove(key);
        }
        cmd.env("HOME", user_home)
            .env("USER", user_name)
            .env("LOGNAME", user_name)
            .env("PATH", prepend_path_dir(&user_home.join(".cargo/bin")));
        // SAFETY: Runs between `fork` and `exec` while `euid == 0`; invokes only
        // credential-dropping syscalls (`setgroups`, `setgid`, `setuid`) in required order.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setgroups(0, std::ptr::null()) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::setgid(gid) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::setuid(uid) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    } else if let Some(bin_dir) = cargo_bin.parent().filter(|p| !p.as_os_str().is_empty()) {
        cmd.env("PATH", prepend_path_dir(bin_dir));
    }

    let redactor = Redactor::from_env();
    let out = run_command_supervised(
        &mut cmd,
        None,
        forge.env().cmd_timeout,
        forge.env().stop_grace,
        "cargo build --release --locked",
        None,
        false,
        forge.cancel(),
        &redactor,
        forge.events(),
        forge.env().progress_interval,
        ProgressMode::Plain,
        || {},
    )?;

    if !out.success() {
        let tail: Vec<&str> = out
            .stderr
            .lines()
            .chain(out.stdout.lines())
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .rev()
            .take(5)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let detail = if tail.is_empty() {
            format!("cargo build exited {}", out.status)
        } else {
            format!("cargo build exited {}: {}", out.status, tail.join(" | "))
        };
        return Err(UpdateError::BuildFailed {
            repo: repo_dir.to_path_buf(),
            reason: detail,
        });
    }

    let built_bin = target_dir.join("release/vm-init");
    if !is_regular_file(&built_bin) {
        return Err(UpdateError::BuildFailed {
            repo: repo_dir.to_path_buf(),
            reason: format!("expected built binary at {}", built_bin.display()),
        });
    }

    copy_and_sync(&built_bin, staged, mode)?;
    let version = probe_binary_version(staged, forge.cancel())?;
    validate_binary(staged, &version, forge.cancel())?;
    Ok(version)
}

fn copy_and_sync(src: &Path, dst: &Path, mode: u32) -> Result<(), UpdateError> {
    let mut from = File::open(src).map_err(|source| UpdateError::Io {
        path: src.to_path_buf(),
        source,
    })?;
    let mut to = File::create(dst).map_err(|source| UpdateError::Io {
        path: dst.to_path_buf(),
        source,
    })?;
    io::copy(&mut from, &mut to).map_err(|source| UpdateError::Io {
        path: dst.to_path_buf(),
        source,
    })?;
    to.sync_all().map_err(|source| UpdateError::Io {
        path: dst.to_path_buf(),
        source,
    })?;
    drop(to);
    fs::set_permissions(dst, fs::Permissions::from_mode(mode)).map_err(|source| {
        UpdateError::Io {
            path: dst.to_path_buf(),
            source,
        }
    })?;
    Ok(())
}

fn retire_v1_artifacts(prefix: &Path) -> Result<(), UpdateError> {
    for dir_name in ["app", ".app-previous"] {
        let path = prefix.join(dir_name);
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.file_type().is_dir() {
                fs::remove_dir_all(&path).map_err(|source| UpdateError::Io { path, source })?;
            } else {
                fs::remove_file(&path).map_err(|source| UpdateError::Io { path, source })?;
            }
        }
    }
    let yq = prefix.join("bin/yq");
    if fs::symlink_metadata(&yq).is_ok() {
        fs::remove_file(&yq).map_err(|source| UpdateError::Io { path: yq, source })?;
    }
    Ok(())
}

fn probe_binary_version(path: &Path, cancel: &Cancellation) -> Result<String, UpdateError> {
    let program = path
        .to_str()
        .ok_or_else(|| UpdateError::UnmanagedPath(path.to_path_buf()))?;
    let redactor = Redactor::from_env();
    let out = run_supervised(
        &SpawnSpec {
            program,
            args: &["--version"],
            timeout: Some(VALIDATE_TIMEOUT),
            stop_grace: VALIDATE_STOP_GRACE,
            env: &[("VM_INIT_UPDATE_CHECK", "0")],
            extra_env_remove: &[
                "VM_INIT_BUNDLED",
                "VM_INIT_BUNDLED_VERSION",
                "VM_INIT_VERSION",
            ],
            current_dir: None,
            inherit_fd: None,
            label: "validate --version",
            module: None,
            verbose: false,
        },
        cancel,
        &redactor,
        None,
    )?;
    if !out.success() {
        return Err(UpdateError::ValidationFailed {
            path: path.to_path_buf(),
            expected: "valid semver".to_string(),
            reason: format!("--version exited {}", out.status),
        });
    }
    let trimmed = out.stdout.trim();
    let version =
        trimmed
            .strip_prefix("vm-init ")
            .ok_or_else(|| UpdateError::ValidationFailed {
                path: path.to_path_buf(),
                expected: "vm-init X.Y.Z".to_string(),
                reason: format!("unexpected --version output '{trimmed}'"),
            })?;
    normalize_semver(version)
}

fn validate_binary(
    path: &Path,
    expected_version: &str,
    cancel: &Cancellation,
) -> Result<(), UpdateError> {
    let found = probe_binary_version(path, cancel)?;
    if found != expected_version {
        return Err(UpdateError::ValidationFailed {
            path: path.to_path_buf(),
            expected: expected_version.to_string(),
            reason: format!("got version '{found}'"),
        });
    }
    let program = path
        .to_str()
        .ok_or_else(|| UpdateError::UnmanagedPath(path.to_path_buf()))?;
    let redactor = Redactor::from_env();
    let help = run_supervised(
        &SpawnSpec {
            program,
            args: &["--help"],
            timeout: Some(VALIDATE_TIMEOUT),
            stop_grace: VALIDATE_STOP_GRACE,
            env: &[("VM_INIT_UPDATE_CHECK", "0")],
            extra_env_remove: &[
                "VM_INIT_BUNDLED",
                "VM_INIT_BUNDLED_VERSION",
                "VM_INIT_VERSION",
            ],
            current_dir: None,
            inherit_fd: None,
            label: "validate --help",
            module: None,
            verbose: false,
        },
        cancel,
        &redactor,
        None,
    )?;
    if !help.success() {
        return Err(UpdateError::ValidationFailed {
            path: path.to_path_buf(),
            expected: expected_version.to_string(),
            reason: format!("--help exited {}", help.status),
        });
    }
    if let Some(code) = cancel.exit_code() {
        return Err(RuntimeError::Cancelled(code).into());
    }
    Ok(())
}
