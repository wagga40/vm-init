use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};

use tempfile::{Builder, NamedTempFile};
use thiserror::Error;

use crate::config::validate_forge_url;

pub const DEFAULT_PREFIX: &str = "/opt/vm-init";
pub const DEFAULT_BIN_DIR: &str = "/usr/local/bin";
pub const DEFAULT_FORGE_URL: &str = "https://github.com";
pub const DEFAULT_REPO: &str = "wagga40/vm-init";
pub const MANAGED_META_FILE: &str = ".vm-init-managed";

const FORBIDDEN_PREFIXES: [&str; 7] = ["/", "/etc", "/usr", "/usr/local", "/opt", "/root", "/home"];

#[derive(Debug, Error)]
pub enum LayoutError {
    #[error("{0}")]
    InvalidPrefix(String),
    #[error("Both {first} and {second} contain installation data. Resolve the conflicting paths before retrying.")]
    Conflict { first: PathBuf, second: PathBuf },
    #[error("{0}")]
    LockBusy(String),
    #[error("Confirm the pending firewall change or wait for rollback before migrating vm-init")]
    PendingFirewall,
    #[error("Cannot read configuration: {0}")]
    UnreadableConfig(PathBuf),
    #[error("Configuration file does not exist: {0}")]
    MissingConfig(PathBuf),
    #[error("Invalid managed metadata: {0}")]
    InvalidManagedMeta(String),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedMeta {
    pub bin_dir: PathBuf,
    pub no_symlink: bool,
    pub forge_url: String,
    pub repo: String,
}

impl Default for ManagedMeta {
    fn default() -> Self {
        Self {
            bin_dir: PathBuf::from(DEFAULT_BIN_DIR),
            no_symlink: false,
            forge_url: DEFAULT_FORGE_URL.to_string(),
            repo: DEFAULT_REPO.to_string(),
        }
    }
}

impl ManagedMeta {
    /// Parse either v2 `key=value` metadata or v1 legacy 2-line positional format.
    pub fn parse(content: &str) -> Result<Self, LayoutError> {
        let lines: Vec<&str> = content.lines().collect();
        let Some(first_non_empty) = lines.iter().copied().find(|l| !l.trim().is_empty()) else {
            return Err(LayoutError::InvalidManagedMeta(
                "metadata file is empty".to_string(),
            ));
        };

        if first_non_empty.contains('=') {
            let mut bin_dir: Option<PathBuf> = None;
            let mut no_symlink = false;
            let mut forge_url = DEFAULT_FORGE_URL.to_string();
            let mut repo = DEFAULT_REPO.to_string();

            for line in lines {
                if line.trim().is_empty() {
                    continue;
                }
                let Some((key, value)) = line.split_once('=') else {
                    return Err(LayoutError::InvalidManagedMeta(format!(
                        "expected key=value line, got '{line}'"
                    )));
                };
                match key.trim() {
                    "bin_dir" => {
                        let v = value.trim();
                        if v.is_empty() {
                            return Err(LayoutError::InvalidManagedMeta(
                                "bin_dir must not be empty".to_string(),
                            ));
                        }
                        bin_dir = Some(PathBuf::from(v));
                    }
                    "no_symlink" => {
                        no_symlink = parse_bool_flag(value.trim())?;
                    }
                    "forge_url" => {
                        let v = value.trim();
                        validate_forge_url(v).map_err(LayoutError::InvalidManagedMeta)?;
                        forge_url = v.to_string();
                    }
                    "repo" => {
                        let v = value.trim();
                        if v.is_empty()
                            || v.chars().any(|c| c.is_whitespace() || c.is_ascii_control())
                        {
                            return Err(LayoutError::InvalidManagedMeta(format!(
                                "invalid repo value '{v}'"
                            )));
                        }
                        repo = v.to_string();
                    }
                    _ => {}
                }
            }

            let bin_dir = bin_dir.unwrap_or_else(|| PathBuf::from(DEFAULT_BIN_DIR));
            Ok(Self {
                bin_dir,
                no_symlink,
                forge_url,
                repo,
            })
        } else {
            // Legacy v1 2-line positional format: line1=bin_dir, line2=no_symlink
            let bin_line = lines.first().copied().unwrap_or("").trim();
            if bin_line.is_empty() {
                return Err(LayoutError::InvalidManagedMeta(
                    "missing bin_dir on line 1".to_string(),
                ));
            }
            let no_symlink = match lines.get(1).copied().map(str::trim) {
                None | Some("") => false,
                Some(raw) => parse_bool_flag(raw)?,
            };
            Ok(Self {
                bin_dir: PathBuf::from(bin_line),
                no_symlink,
                forge_url: DEFAULT_FORGE_URL.to_string(),
                repo: DEFAULT_REPO.to_string(),
            })
        }
    }

    pub fn serialize(&self) -> String {
        let no_symlink = if self.no_symlink { "1" } else { "0" };
        format!(
            "bin_dir={}\nno_symlink={}\nforge_url={}\nrepo={}\n",
            self.bin_dir.display(),
            no_symlink,
            self.forge_url,
            self.repo
        )
    }

    pub fn read_from(dir: &Path) -> Result<Option<Self>, LayoutError> {
        let path = dir.join(MANAGED_META_FILE);
        match fs::read_to_string(&path) {
            Ok(content) => Self::parse(&content).map(Some),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(source) => Err(LayoutError::Io { path, source }),
        }
    }

    pub fn write_to(&self, dir: &Path) -> Result<(), LayoutError> {
        let path = dir.join(MANAGED_META_FILE);
        write_atomic_file(&path, self.serialize().as_bytes(), 0o644)
            .map_err(|source| LayoutError::Io { path, source })
    }
}

fn parse_bool_flag(raw: &str) -> Result<bool, LayoutError> {
    match raw {
        "1" | "true" => Ok(true),
        "0" | "false" => Ok(false),
        _ => Err(LayoutError::InvalidManagedMeta(format!(
            "invalid no_symlink flag '{raw}'"
        ))),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub prefix: PathBuf,
    pub bin_dir: PathBuf,
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub log_dir: PathBuf,
    pub state_file: PathBuf,
    pub no_symlink: bool,
    pub legacy_root: Option<PathBuf>,
    canonical_state_dir: PathBuf,
}

impl Layout {
    pub fn new(
        prefix: PathBuf,
        bin_dir: PathBuf,
        no_symlink: bool,
        legacy_root: Option<PathBuf>,
    ) -> Self {
        Self::new_with_state_overrides(prefix, bin_dir, no_symlink, legacy_root, None, None)
    }

    pub fn new_with_state_overrides(
        prefix: PathBuf,
        bin_dir: PathBuf,
        no_symlink: bool,
        legacy_root: Option<PathBuf>,
        state_dir_override: Option<PathBuf>,
        state_file_override: Option<PathBuf>,
    ) -> Self {
        let prefix = normalize_trailing_slashes(&prefix);
        let config_dir = prefix.join("config");
        let log_dir = prefix.join("logs");
        let default_canonical_state = prefix.join("state");
        let canonical_state_dir = state_dir_override
            .map(|p| normalize_trailing_slashes(&p))
            .unwrap_or_else(|| default_canonical_state.clone());
        let is_custom_state_dir = canonical_state_dir != default_canonical_state;
        let uses_legacy = is_legacy_layout(&prefix, legacy_root.as_deref());
        let legacy_root_ref = legacy_root.as_deref().unwrap_or_else(|| Path::new("/"));
        let legacy_state_dir = legacy_root_ref.join("var/lib/vm-init");

        let state_dir = if !is_custom_state_dir
            && uses_legacy
            && !exists_or_symlink(&canonical_state_dir)
            && is_real_dir(&legacy_state_dir)
        {
            legacy_state_dir
        } else {
            canonical_state_dir.clone()
        };
        let state_file = state_file_override.unwrap_or_else(|| state_dir.join("state"));

        Self {
            prefix,
            bin_dir,
            config_dir,
            state_dir,
            log_dir,
            state_file,
            no_symlink,
            legacy_root,
            canonical_state_dir,
        }
    }

    pub fn from_env() -> Result<Self, LayoutError> {
        Self::from_env_lookup(|name| std::env::var_os(name))
    }

    pub fn from_env_lookup<F>(lookup: F) -> Result<Self, LayoutError>
    where
        F: Fn(&str) -> Option<OsString>,
    {
        let prefix = lookup("VM_INIT_PREFIX")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_PREFIX));
        validate_prefix(&prefix)?;
        let bin_dir = lookup("VM_INIT_BIN_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_BIN_DIR));
        let no_symlink = lookup("VM_INIT_NO_SYMLINK").is_some_and(|v| v == "1");
        let legacy_root = lookup("VM_INIT_LEGACY_ROOT")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let state_dir_override = lookup("VM_INIT_STATE_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let state_file_override = lookup("VM_INIT_STATE_FILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Ok(Self::new_with_state_overrides(
            prefix,
            bin_dir,
            no_symlink,
            legacy_root,
            state_dir_override,
            state_file_override,
        ))
    }

    pub fn uses_legacy_layout(&self) -> bool {
        is_legacy_layout(&self.prefix, self.legacy_root.as_deref())
    }

    pub fn canonical_state_dir(&self) -> PathBuf {
        self.canonical_state_dir.clone()
    }

    pub fn legacy_state_dir(&self) -> PathBuf {
        self.legacy_root_path().join("var/lib/vm-init")
    }

    pub fn legacy_config_dir(&self) -> PathBuf {
        self.legacy_root_path().join("etc/vm-init")
    }

    pub fn legacy_logs_dir(&self) -> PathBuf {
        self.legacy_root_path().join("var/log")
    }

    fn legacy_root_path(&self) -> &Path {
        self.legacy_root
            .as_deref()
            .unwrap_or_else(|| Path::new("/"))
    }
}

fn is_legacy_layout(prefix: &Path, legacy_root: Option<&Path>) -> bool {
    prefix == Path::new(DEFAULT_PREFIX)
        || legacy_root.is_some()
        || prefix.join(MANAGED_META_FILE).is_file()
}

fn normalize_trailing_slashes(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if raw.is_empty() || raw == "/" {
        return path.to_path_buf();
    }
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        PathBuf::from("/")
    } else {
        PathBuf::from(trimmed)
    }
}

fn canonicalize_lexical(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        if !matches!(component, Component::CurDir) {
            normalized.push(component);
        }
    }
    normalized
}

pub fn validate_prefix(p: &Path) -> Result<(), LayoutError> {
    let input_raw = p.to_string_lossy();
    let normalized = canonicalize_lexical(&normalize_trailing_slashes(p));
    let raw = normalized.to_string_lossy();

    if input_raw.is_empty() || raw.is_empty() {
        return Err(LayoutError::InvalidPrefix(
            "Choose a dedicated absolute installation directory".to_string(),
        ));
    }
    if !normalized.is_absolute() {
        return Err(LayoutError::InvalidPrefix(
            "The installation prefix must be an absolute path".to_string(),
        ));
    }
    if FORBIDDEN_PREFIXES.contains(&raw.as_ref())
        || input_raw.contains("..")
        || raw.contains("..")
        || normalized
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(LayoutError::InvalidPrefix(
            "Choose a dedicated absolute installation directory".to_string(),
        ));
    }
    match fs::symlink_metadata(&normalized) {
        Ok(meta) if meta.file_type().is_symlink() => Err(LayoutError::InvalidPrefix(
            "The installation prefix must not be a symlink".to_string(),
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(source) => Err(LayoutError::Io {
            path: normalized,
            source,
        }),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigOrigin {
    Explicit,
    SavedConfiguration,
    LegacyConfiguration,
    CurrentDirectory,
    EmbeddedDefault,
}

impl ConfigOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            ConfigOrigin::Explicit => "explicit configuration",
            ConfigOrigin::SavedConfiguration => "saved configuration",
            ConfigOrigin::LegacyConfiguration => "legacy configuration",
            ConfigOrigin::CurrentDirectory => "current directory",
            ConfigOrigin::EmbeddedDefault => "embedded default",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedConfig {
    pub path: Option<PathBuf>,
    pub origin: ConfigOrigin,
}

pub fn select_config(
    layout: &Layout,
    explicit: Option<&Path>,
    cwd: &Path,
) -> Result<SelectedConfig, LayoutError> {
    if let Some(path) = explicit {
        if !exists_or_symlink(path) {
            return Err(LayoutError::MissingConfig(path.to_path_buf()));
        }
        ensure_readable_file(path)?;
        return Ok(SelectedConfig {
            path: Some(path.to_path_buf()),
            origin: ConfigOrigin::Explicit,
        });
    }

    if let Ok(meta) = fs::metadata(&layout.config_dir) {
        if meta.is_dir() {
            if let Err(err) = fs::read_dir(&layout.config_dir) {
                if err.kind() == ErrorKind::PermissionDenied {
                    return Err(LayoutError::UnreadableConfig(layout.config_dir.clone()));
                }
            }
        }
    }

    let saved = layout.config_dir.join("vm-init.yml");
    let legacy_etc = layout.legacy_config_dir().join("vm-init.yml");
    let legacy_prefix = layout.prefix.join("vm-init.yml");
    let cwd_cfg = cwd.join("vm-init.yml");

    if exists_or_symlink(&saved) {
        ensure_readable_file(&saved)?;
        return Ok(SelectedConfig {
            path: Some(saved),
            origin: ConfigOrigin::SavedConfiguration,
        });
    }
    if layout.uses_legacy_layout() && exists_or_symlink(&legacy_etc) {
        ensure_readable_file(&legacy_etc)?;
        return Ok(SelectedConfig {
            path: Some(legacy_etc),
            origin: ConfigOrigin::LegacyConfiguration,
        });
    }
    if layout.prefix.join(MANAGED_META_FILE).is_file() && legacy_prefix.is_file() {
        ensure_readable_file(&legacy_prefix)?;
        return Ok(SelectedConfig {
            path: Some(legacy_prefix),
            origin: ConfigOrigin::LegacyConfiguration,
        });
    }
    if cwd_cfg.is_file() {
        ensure_readable_file(&cwd_cfg)?;
        return Ok(SelectedConfig {
            path: Some(cwd_cfg),
            origin: ConfigOrigin::CurrentDirectory,
        });
    }

    Ok(SelectedConfig {
        path: None,
        origin: ConfigOrigin::EmbeddedDefault,
    })
}

#[derive(Debug)]
pub struct MigrationOutcome {
    pub new_run_lock: Option<File>,
}

pub fn migrate_legacy_layout(layout: &mut Layout) -> Result<MigrationOutcome, LayoutError> {
    validate_prefix(&layout.prefix)?;
    if !layout.uses_legacy_layout() {
        return Ok(MigrationOutcome { new_run_lock: None });
    }

    let legacy_state = layout.legacy_state_dir();
    let default_canonical_state = layout.prefix.join("state");
    let canonical_state = layout.canonical_state_dir();
    let legacy_config = layout.legacy_config_dir();
    let legacy_logs = layout.legacy_logs_dir();

    let mut _legacy_run_lock: Option<FileLock> = None;
    let mut _firewall_lock: Option<FileLock> = None;

    // Match v1 _layout.sh: skip legacy /var/lib/vm-init migration when a custom
    // VM_INIT_STATE_DIR differs from <prefix>/state.
    let migrating_state = canonical_state == default_canonical_state
        && is_real_dir(&legacy_state)
        && !same_entry(&legacy_state, &canonical_state);

    if migrating_state {
        if legacy_state != layout.state_dir {
            _legacy_run_lock = Some(FileLock::try_lock_exclusive(
                &legacy_state.join("run.lock"),
                "Another legacy vm-init change is running",
            )?);
        }
        _firewall_lock = Some(FileLock::try_lock_exclusive(
            &legacy_state.join("firewall.lock"),
            "Firewall rollback is running; retry after it finishes",
        )?);
        if exists_or_symlink(&legacy_state.join("firewall-pending")) {
            return Err(LayoutError::PendingFirewall);
        }
        if exists_or_symlink(&canonical_state) {
            return Err(LayoutError::Conflict {
                first: legacy_state,
                second: canonical_state,
            });
        }
    }

    if is_real_dir(&legacy_config)
        && !same_entry(&legacy_config, &layout.config_dir)
        && exists_or_symlink(&layout.config_dir)
    {
        return Err(LayoutError::Conflict {
            first: legacy_config,
            second: layout.config_dir.clone(),
        });
    }

    let mut log_moves = Vec::new();
    if is_real_dir(&legacy_logs) {
        let entries = fs::read_dir(&legacy_logs).map_err(|source| LayoutError::Io {
            path: legacy_logs.clone(),
            source,
        })?;
        for entry in entries {
            let entry = entry.map_err(|source| LayoutError::Io {
                path: legacy_logs.clone(),
                source,
            })?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if !name_str.starts_with("vm-init-") || !name_str.ends_with(".log") {
                continue;
            }
            let source = entry.path();
            let destination = layout.log_dir.join(&name);
            if exists_or_symlink(&destination) && !same_entry(&source, &destination) {
                return Err(LayoutError::Conflict {
                    first: source,
                    second: destination,
                });
            }
            if !same_entry(&source, &destination) {
                log_moves.push((source, destination));
            }
        }
    }

    let old_state = layout.state_dir.clone();
    let new_run_lock = if migrating_state {
        let lock = migrate_state(&layout.prefix, &legacy_state, &canonical_state)?;
        layout.state_dir = canonical_state.clone();
        if layout.state_file == old_state.join("state") {
            layout.state_file = layout.state_dir.join("state");
        }
        lock.into_inner()
    } else {
        None
    };

    if is_real_dir(&legacy_config) && !same_entry(&legacy_config, &layout.config_dir) {
        move_and_link(&legacy_config, &layout.config_dir)?;
    }
    for (source, destination) in log_moves {
        move_and_link(&source, &destination)?;
    }

    drop(_firewall_lock);
    let mut private_dirs = vec![&layout.config_dir, &layout.log_dir];
    if canonical_state == default_canonical_state {
        private_dirs.push(&canonical_state);
    }
    for dir in private_dirs {
        if dir.is_dir() {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|source| {
                LayoutError::Io {
                    path: dir.to_path_buf(),
                    source,
                }
            })?;
        }
    }

    Ok(MigrationOutcome { new_run_lock })
}

fn migrate_state(prefix: &Path, old: &Path, destination: &Path) -> Result<FileLock, LayoutError> {
    fs::create_dir_all(prefix).map_err(|source| LayoutError::Io {
        path: prefix.to_path_buf(),
        source,
    })?;
    fs::set_permissions(prefix, fs::Permissions::from_mode(0o755)).map_err(|source| {
        LayoutError::Io {
            path: prefix.to_path_buf(),
            source,
        }
    })?;

    let stage_dir = Builder::new()
        .prefix(".state-migration.")
        .tempdir_in(prefix)
        .map_err(|source| LayoutError::Io {
            path: prefix.to_path_buf(),
            source,
        })?;
    let stage_path = stage_dir.path().to_path_buf();
    copy_dir_all(old, &stage_path)?;
    let new_lock = FileLock::try_lock_exclusive(
        &stage_path.join("run.lock"),
        "Failed to lock staged state directory during migration",
    )?;

    let parent = old.parent().ok_or_else(|| LayoutError::Io {
        path: old.to_path_buf(),
        source: io::Error::new(ErrorKind::InvalidInput, "legacy state has no parent"),
    })?;
    let backup_dir = Builder::new()
        .prefix("vm-init.migration.")
        .tempdir_in(parent)
        .map_err(|source| LayoutError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    let backup_path = backup_dir.keep();
    fs::remove_dir(&backup_path).map_err(|source| LayoutError::Io {
        path: backup_path.clone(),
        source,
    })?;

    fs::rename(old, &backup_path).map_err(|source| LayoutError::Io {
        path: old.to_path_buf(),
        source,
    })?;

    let staged = stage_dir.keep();
    if let Err(source) = fs::rename(&staged, destination) {
        let _ = fs::rename(&backup_path, old);
        let _ = fs::remove_dir_all(&staged);
        return Err(LayoutError::Io {
            path: destination.to_path_buf(),
            source,
        });
    }

    if let Err(source) = symlink(destination, old) {
        let _ = fs::remove_dir_all(destination);
        let _ = fs::rename(&backup_path, old);
        return Err(LayoutError::Io {
            path: old.to_path_buf(),
            source,
        });
    }

    fs::remove_dir_all(&backup_path).map_err(|source| LayoutError::Io {
        path: backup_path,
        source,
    })?;

    Ok(new_lock)
}

fn move_and_link(old: &Path, destination: &Path) -> Result<(), LayoutError> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|source| LayoutError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    move_path(old, destination)?;
    if let Err(source) = symlink(destination, old) {
        let _ = move_path(destination, old);
        return Err(LayoutError::Io {
            path: old.to_path_buf(),
            source,
        });
    }
    Ok(())
}

fn move_path(from: &Path, to: &Path) -> Result<(), LayoutError> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
            let meta = fs::symlink_metadata(from).map_err(|source| LayoutError::Io {
                path: from.to_path_buf(),
                source,
            })?;
            if meta.file_type().is_dir() {
                fs::create_dir_all(to).map_err(|source| LayoutError::Io {
                    path: to.to_path_buf(),
                    source,
                })?;
                copy_dir_all(from, to)?;
                fs::remove_dir_all(from).map_err(|source| LayoutError::Io {
                    path: from.to_path_buf(),
                    source,
                })?;
            } else {
                copy_entry(from, to)?;
                fs::remove_file(from).map_err(|source| LayoutError::Io {
                    path: from.to_path_buf(),
                    source,
                })?;
            }
            Ok(())
        }
        Err(source) => Err(LayoutError::Io {
            path: from.to_path_buf(),
            source,
        }),
    }
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<(), LayoutError> {
    let meta = fs::symlink_metadata(src).map_err(|source| LayoutError::Io {
        path: src.to_path_buf(),
        source,
    })?;
    fs::set_permissions(dst, meta.permissions()).map_err(|source| LayoutError::Io {
        path: dst.to_path_buf(),
        source,
    })?;
    for entry in fs::read_dir(src).map_err(|source| LayoutError::Io {
        path: src.to_path_buf(),
        source,
    })? {
        let entry = entry.map_err(|source| LayoutError::Io {
            path: src.to_path_buf(),
            source,
        })?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let child_meta = fs::symlink_metadata(&from).map_err(|source| LayoutError::Io {
            path: from.clone(),
            source,
        })?;
        if child_meta.file_type().is_dir() {
            fs::create_dir_all(&to).map_err(|source| LayoutError::Io {
                path: to.clone(),
                source,
            })?;
            copy_dir_all(&from, &to)?;
        } else {
            copy_entry(&from, &to)?;
        }
    }
    Ok(())
}

fn copy_entry(from: &Path, to: &Path) -> Result<(), LayoutError> {
    let meta = fs::symlink_metadata(from).map_err(|source| LayoutError::Io {
        path: from.to_path_buf(),
        source,
    })?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(from).map_err(|source| LayoutError::Io {
            path: from.to_path_buf(),
            source,
        })?;
        symlink(&target, to).map_err(|source| LayoutError::Io {
            path: to.to_path_buf(),
            source,
        })?;
    } else {
        fs::copy(from, to).map_err(|source| LayoutError::Io {
            path: to.to_path_buf(),
            source,
        })?;
        fs::set_permissions(to, meta.permissions()).map_err(|source| LayoutError::Io {
            path: to.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

fn exists_or_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir())
}

fn same_entry(a: &Path, b: &Path) -> bool {
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
        _ => false,
    }
}

fn ensure_readable_file(path: &Path) -> Result<(), LayoutError> {
    File::open(path)
        .map(|_| ())
        .map_err(|_| LayoutError::UnreadableConfig(path.to_path_buf()))
}

struct FileLock {
    file: Option<File>,
}

impl FileLock {
    fn try_lock_exclusive(path: &Path, busy_message: &str) -> Result<Self, LayoutError> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .map_err(|source| LayoutError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        // SAFETY: `file` owns a valid open file descriptor for the duration of the syscall.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK)
                || err.raw_os_error() == Some(libc::EAGAIN)
            {
                return Err(LayoutError::LockBusy(busy_message.to_string()));
            }
            return Err(LayoutError::Io {
                path: path.to_path_buf(),
                source: err,
            });
        }
        Ok(Self { file: Some(file) })
    }

    fn into_inner(mut self) -> Option<File> {
        self.file.take()
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        if let Some(ref file) = self.file {
            // SAFETY: `file` owns a valid open file descriptor.
            unsafe {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

pub(crate) fn write_atomic_file(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(mode))?;
    temp.persist(path).map_err(|err| err.error)?;
    Ok(())
}
