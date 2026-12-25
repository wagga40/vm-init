use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use regex::Regex;

use crate::config::ModuleId;
use crate::events::{AppEvent, ProgressUpdate};
use crate::runtime::lock::set_cloexec;
use crate::runtime::process::Cancellation;
use crate::runtime::{CommandRunner, RuntimeError};

pub const DEFAULT_APT_LOCK_PATHS: [&str; 4] = [
    "/var/lib/dpkg/lock-frontend",
    "/var/lib/dpkg/lock",
    "/var/lib/apt/lists/lock",
    "/var/cache/apt/archives/lock",
];

pub const DEFAULT_POLICY_RC_PATH: &str = "/usr/sbin/policy-rc.d";
pub const POLICY_RC_MARKER: &str = "# vm-init temporary policy";
const POLICY_RC_CONTENT: &str = "#!/bin/sh\n# vm-init temporary policy\nexit 101\n";
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Parsed progress record emitted over APT's `APT::Status-Fd` pipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AptProgress {
    pub kind: String,
    pub package: String,
    pub percent: u8,
    pub message: String,
}

impl AptProgress {
    pub fn to_progress_update(&self) -> ProgressUpdate {
        let phase = match self.kind.as_str() {
            "dlstatus" => "downloading",
            "pmstatus" => "installing",
            "pmerror" => "error",
            other => other,
        };
        ProgressUpdate {
            phase: Some(phase.to_string()),
            label: self.message.clone(),
            percent: Some(self.percent),
            bytes_done: None,
            bytes_total: None,
            bytes_per_sec: None,
            eta_seconds: None,
        }
    }
}

/// Classification of APT/dpkg failures that block subsequent package operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AptFailureKind {
    DpkgInterrupted,
    LockUnavailable,
}

/// Wait until none of `paths` holds a POSIX `F_WRLCK` record lock.
/// Existing lock files are opened read-write without `O_CREAT`, `O_TRUNC`, or removal;
/// missing files (`ENOENT`) are skipped cleanly.
pub fn wait_apt_lock(
    paths: &[PathBuf],
    timeout: Duration,
    cancel: &Cancellation,
) -> Result<(), RuntimeError> {
    wait_apt_lock_with_events(paths, timeout, cancel, None)
}

pub(crate) fn wait_apt_lock_with_events(
    paths: &[PathBuf],
    timeout: Duration,
    cancel: &Cancellation,
    events: Option<&Sender<AppEvent>>,
) -> Result<(), RuntimeError> {
    let start = Instant::now();
    let mut announced = false;

    loop {
        if let Some(code) = cancel.exit_code() {
            return Err(RuntimeError::Cancelled(code));
        }

        let mut held = false;
        for path in paths {
            match probe_posix_write_lock(path)? {
                true => {}
                false => {
                    held = true;
                    break;
                }
            }
        }
        if !held {
            return Ok(());
        }

        let elapsed = start.elapsed();
        if elapsed >= timeout {
            return Err(RuntimeError::AptLockTimeout(timeout));
        }
        if !announced {
            if let Some(tx) = events {
                let _ = tx.send(AppEvent::PhaseChanged {
                    phase: "Waiting for the APT lock".to_string(),
                });
            }
            announced = true;
        }
        let remaining = timeout.saturating_sub(elapsed);
        thread::sleep(remaining.min(LOCK_POLL_INTERVAL));
    }
}

/// Returns `Ok(true)` if `path` is missing (`ENOENT`) or unlocked, `Ok(false)` if locked by another process.
fn probe_posix_write_lock(path: &Path) -> Result<bool, RuntimeError> {
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(false)
        .truncate(false)
        .custom_flags(libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(true),
        Err(source) => {
            return Err(RuntimeError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    // SAFETY: `libc::flock` is a plain C struct for which zero-initialization is valid.
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = libc::F_WRLCK as libc::c_short;
    fl.l_whence = libc::SEEK_SET as libc::c_short;
    fl.l_start = 0;
    fl.l_len = 0;

    // SAFETY: `file` owns a valid open descriptor and `fl` is a properly initialized `libc::flock`.
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &fl) };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EACCES) | Some(libc::EAGAIN) => Ok(false),
        _ => Err(RuntimeError::Io {
            path: path.to_path_buf(),
            source: err,
        }),
    }
}

/// Parse one line emitted on `APT::Status-Fd` (`dlstatus`, `pmstatus`, `pmerror`).
pub fn parse_apt_status_line(line: &str) -> Option<AptProgress> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.splitn(4, ':');
    let kind = parts.next()?;
    if !matches!(kind, "dlstatus" | "pmstatus" | "pmerror") {
        return None;
    }
    let package = parts.next()?;
    let percent_raw = parts.next()?;
    let message = parts.next()?;

    let percent_f: f64 = percent_raw.parse().ok()?;
    if !percent_f.is_finite() {
        return None;
    }
    let percent = percent_f.clamp(0.0, 100.0) as u8;

    Some(AptProgress {
        kind: kind.to_string(),
        package: package.to_string(),
        percent,
        message: message.to_string(),
    })
}

/// Detect fatal dpkg interruption or APT lock errors in captured command output.
pub fn detect_apt_failure(output: &str) -> Option<AptFailureKind> {
    if dpkg_interrupted_re().is_match(output) {
        Some(AptFailureKind::DpkgInterrupted)
    } else if apt_lock_error_re().is_match(output) {
        Some(AptFailureKind::LockUnavailable)
    } else {
        None
    }
}

fn dpkg_interrupted_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)dpkg was interrupted|dpkg --configure -a")
            .expect("dpkg interrupted regex must compile")
    })
}

fn apt_lock_error_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)unable to acquire.*lock|could not get lock")
            .expect("apt lock error regex must compile")
    })
}

/// RAII guard that temporarily writes `policy-rc.d` (`exit 101`) only if absent.
/// Pre-existing files or symlinks are left untouched.
#[derive(Debug)]
pub struct PolicyRcGuard {
    path: PathBuf,
    created: bool,
}

impl PolicyRcGuard {
    pub fn acquire_default() -> Result<Self, RuntimeError> {
        Self::acquire(DEFAULT_POLICY_RC_PATH)
    }

    pub fn acquire(path: impl Into<PathBuf>) -> Result<Self, RuntimeError> {
        let path = path.into();
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                return Ok(Self {
                    path,
                    created: false,
                });
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(source) => {
                return Err(RuntimeError::Io { path, source });
            }
        }

        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                return Ok(Self {
                    path,
                    created: false,
                });
            }
            Err(source) => {
                return Err(RuntimeError::Io { path, source });
            }
        };

        use std::io::Write as _;
        if let Err(source) = file.write_all(POLICY_RC_CONTENT.as_bytes()) {
            drop(file);
            let _ = fs::remove_file(&path);
            return Err(RuntimeError::Io { path, source });
        }
        drop(file);
        if let Err(source) = fs::set_permissions(&path, fs::Permissions::from_mode(0o755)) {
            let _ = fs::remove_file(&path);
            return Err(RuntimeError::Io { path, source });
        }

        Ok(Self {
            path,
            created: true,
        })
    }

    pub fn created(&self) -> bool {
        self.created
    }
}

impl Drop for PolicyRcGuard {
    fn drop(&mut self) {
        if !self.created {
            return;
        }
        if let Ok(content) = fs::read_to_string(&self.path) {
            if content.lines().any(|line| line == POLICY_RC_MARKER) {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

/// Create an OS pipe with `FD_CLOEXEC` set on both ends.
pub(crate) fn create_cloexec_pipe() -> Result<(File, File), RuntimeError> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a writable 2-element array for `pipe(2)`.
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if rc != 0 {
        return Err(RuntimeError::Io {
            path: PathBuf::from("<apt-status-pipe>"),
            source: io::Error::last_os_error(),
        });
    }
    // SAFETY: `pipe(2)` succeeded, so both descriptors are newly opened and uniquely owned here.
    let read_file = unsafe { File::from_raw_fd(fds[0]) };
    // SAFETY: `fds[1]` is the write end uniquely owned by `write_file`.
    let write_file = unsafe { File::from_raw_fd(fds[1]) };
    set_cloexec(read_file.as_raw_fd())?;
    set_cloexec(write_file.as_raw_fd())?;
    Ok((read_file, write_file))
}

pub(crate) fn spawn_apt_status_reader(
    read_file: File,
    events: Option<Sender<AppEvent>>,
    module: Option<ModuleId>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        use std::io::{BufRead as _, BufReader};
        let mut reader = BufReader::new(read_file);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if let (Some(tx), Some(progress)) = (&events, parse_apt_status_line(&line)) {
                        let _ = tx.send(AppEvent::Progress {
                            module,
                            update: progress.to_progress_update(),
                        });
                    }
                }
            }
        }
    })
}

/// Parse `apt-cache policy -- <pkgs...>` output into `package -> candidate`.
pub fn parse_apt_policy(output: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut current_pkg: Option<String> = None;
    for line in output.lines() {
        if !line.starts_with(char::is_whitespace) && line.ends_with(':') && !line.contains(' ') {
            current_pkg = Some(line.trim_end_matches(':').to_string());
        } else if let Some(ref pkg) = current_pkg {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("Candidate:") {
                if let Some(version) = rest.split_whitespace().next() {
                    map.insert(pkg.clone(), version.to_string());
                }
            }
        }
    }
    map
}

/// Return true if `apt-cache showpkg` lists at least one reverse provider.
pub fn parse_apt_showpkg_has_provider(output: &str) -> bool {
    let mut found = false;
    for line in output.lines() {
        if line.starts_with("Reverse Provides:") {
            found = true;
            continue;
        }
        if found && !line.trim().is_empty() {
            return true;
        }
    }
    false
}

/// Batch query candidate versions for `pkgs` using `apt-cache policy`.
pub fn apt_candidates(
    runner: &dyn CommandRunner,
    pkgs: &[&str],
) -> Result<BTreeMap<String, String>, RuntimeError> {
    if pkgs.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut args = Vec::with_capacity(pkgs.len() + 2);
    args.push("policy");
    args.push("--");
    args.extend_from_slice(pkgs);
    let out = runner.probe("apt-cache", &args)?;
    if !out.success() {
        return Err(RuntimeError::CommandFailed {
            command: format!("apt-cache {}", args.join(" ")),
            status: out.status,
            message: out.stderr.trim().to_string(),
        });
    }
    Ok(parse_apt_policy(&out.stdout))
}

/// True when `pkg` has an installable candidate or is provided by a real package.
pub fn apt_available(
    runner: &dyn CommandRunner,
    pkg: &str,
    candidate: Option<&str>,
) -> Result<bool, RuntimeError> {
    let direct = match candidate {
        Some(value) => Some(value.to_string()),
        None => {
            let map = apt_candidates(runner, &[pkg])?;
            map.get(pkg).cloned()
        }
    };
    if let Some(value) = direct {
        if !value.is_empty() && value != "(none)" {
            return Ok(true);
        }
    }
    let out = runner.probe("apt-cache", &["showpkg", "--", pkg])?;
    if !out.success() {
        return Ok(false);
    }
    Ok(parse_apt_showpkg_has_provider(&out.stdout))
}
