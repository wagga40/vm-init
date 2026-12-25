use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader};
use std::os::unix::io::RawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use regex::Regex;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::{Handle, Signals};

use crate::cli::ProgressMode;
use crate::config::ModuleId;
use crate::events::{AppEvent, LogLevel, ProgressUpdate};
use crate::reconcile::CmdOutput;
use crate::runtime::redact::Redactor;
use crate::runtime::RuntimeError;

const POLL_INTERVAL: Duration = Duration::from_millis(25);
const PROBE_CAP: Duration = Duration::from_secs(30);

/// Validated runtime configuration sourced from `VM_INIT_*` environment variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvConfig {
    /// `None` when `VM_INIT_CMD_TIMEOUT=0` (unlimited).
    pub cmd_timeout: Option<Duration>,
    pub stop_grace: Duration,
    pub prompt_timeout: Duration,
    pub progress_interval: Duration,
    pub curl_connect_timeout: Duration,
    pub curl_max_time: Duration,
    pub min_disk_mb: u64,
    pub apt_lock_timeout: Duration,
    pub firewall_confirm_seconds: u64,
    pub retries: u32,
    pub retry_delay: Duration,
    pub progress: ProgressMode,
}

impl Default for EnvConfig {
    fn default() -> Self {
        Self {
            cmd_timeout: Some(Duration::from_secs(900)),
            stop_grace: Duration::from_secs(15),
            prompt_timeout: Duration::from_secs(600),
            progress_interval: Duration::from_secs(15),
            curl_connect_timeout: Duration::from_secs(15),
            curl_max_time: Duration::from_secs(300),
            min_disk_mb: 2048,
            apt_lock_timeout: Duration::from_secs(1800),
            firewall_confirm_seconds: 120,
            retries: 3,
            retry_delay: Duration::from_secs(2),
            progress: ProgressMode::Auto,
        }
    }
}

impl EnvConfig {
    /// Read and validate all `VM_INIT_*` runtime variables from the current process environment.
    pub fn from_env_and_validate() -> Result<Self, RuntimeError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Validate runtime variables from an explicit key-value map (used by tests).
    pub fn from_map(vars: &BTreeMap<String, String>) -> Result<Self, RuntimeError> {
        Self::from_lookup(|name| vars.get(name).cloned())
    }

    /// Effective timeout for non-interactive probes (capped at 30 seconds, matching v1 `vm_probe`).
    pub fn probe_timeout(&self) -> Duration {
        match self.cmd_timeout {
            Some(limit) if limit < PROBE_CAP => limit,
            _ => PROBE_CAP,
        }
    }

    fn from_lookup<F>(lookup: F) -> Result<Self, RuntimeError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let cmd_timeout = {
            let raw = lookup("VM_INIT_CMD_TIMEOUT").unwrap_or_else(|| "900".to_string());
            if raw == "0" {
                None
            } else {
                Some(parse_positive_decimal_seconds("VM_INIT_CMD_TIMEOUT", &raw)?)
            }
        };

        let stop_grace = parse_positive_decimal_seconds(
            "VM_INIT_STOP_GRACE",
            &lookup("VM_INIT_STOP_GRACE").unwrap_or_else(|| "15".to_string()),
        )?;
        let prompt_timeout = parse_positive_decimal_seconds(
            "VM_INIT_PROMPT_TIMEOUT",
            &lookup("VM_INIT_PROMPT_TIMEOUT").unwrap_or_else(|| "600".to_string()),
        )?;
        let progress_interval = parse_positive_decimal_seconds(
            "VM_INIT_PROGRESS_INTERVAL",
            &lookup("VM_INIT_PROGRESS_INTERVAL").unwrap_or_else(|| "15".to_string()),
        )?;
        let curl_connect_timeout = parse_positive_decimal_seconds(
            "VM_INIT_CURL_CONNECT_TIMEOUT",
            &lookup("VM_INIT_CURL_CONNECT_TIMEOUT").unwrap_or_else(|| "15".to_string()),
        )?;
        let curl_max_time = parse_positive_decimal_seconds(
            "VM_INIT_CURL_MAX_TIME",
            &lookup("VM_INIT_CURL_MAX_TIME").unwrap_or_else(|| "300".to_string()),
        )?;

        let min_disk_raw = lookup("VM_INIT_MIN_DISK_MB").unwrap_or_else(|| "2048".to_string());
        if !min_disk_re().is_match(&min_disk_raw) {
            return Err(RuntimeError::InvalidEnv {
                name: "VM_INIT_MIN_DISK_MB".to_string(),
                value: min_disk_raw,
                message: "must be a nonnegative integer".to_string(),
            });
        }
        let min_disk_mb: u64 = min_disk_raw.parse().map_err(|_| RuntimeError::InvalidEnv {
            name: "VM_INIT_MIN_DISK_MB".to_string(),
            value: min_disk_raw.clone(),
            message: "must be a nonnegative integer".to_string(),
        })?;

        let apt_lock_secs = parse_positive_int(
            "VM_INIT_APT_LOCK_TIMEOUT",
            &lookup("VM_INIT_APT_LOCK_TIMEOUT").unwrap_or_else(|| "1800".to_string()),
        )?;
        let firewall_confirm_seconds = parse_positive_int(
            "VM_INIT_FIREWALL_CONFIRM_SECONDS",
            &lookup("VM_INIT_FIREWALL_CONFIRM_SECONDS").unwrap_or_else(|| "120".to_string()),
        )?;
        let retries_u64 = parse_positive_int(
            "VM_INIT_RETRIES",
            &lookup("VM_INIT_RETRIES").unwrap_or_else(|| "3".to_string()),
        )?;
        if retries_u64 > 10 {
            return Err(RuntimeError::InvalidEnv {
                name: "VM_INIT_RETRIES".to_string(),
                value: retries_u64.to_string(),
                message: "Use 1–10 network attempts and a retry delay of 0–99 seconds".to_string(),
            });
        }

        let retry_delay_raw = lookup("VM_INIT_RETRY_DELAY").unwrap_or_else(|| "2".to_string());
        if !retry_delay_re().is_match(&retry_delay_raw) {
            return Err(RuntimeError::InvalidEnv {
                name: "VM_INIT_RETRY_DELAY".to_string(),
                value: retry_delay_raw,
                message: "Use 1–10 network attempts and a retry delay of 0–99 seconds".to_string(),
            });
        }
        let retry_delay_secs: u64 =
            retry_delay_raw
                .parse()
                .map_err(|_| RuntimeError::InvalidEnv {
                    name: "VM_INIT_RETRY_DELAY".to_string(),
                    value: retry_delay_raw.clone(),
                    message: "Use 1–10 network attempts and a retry delay of 0–99 seconds"
                        .to_string(),
                })?;

        let progress_raw = lookup("VM_INIT_PROGRESS").unwrap_or_else(|| "auto".to_string());
        let progress = match progress_raw.as_str() {
            "auto" => ProgressMode::Auto,
            "plain" => ProgressMode::Plain,
            "off" => ProgressMode::Off,
            _ => {
                return Err(RuntimeError::InvalidEnv {
                    name: "VM_INIT_PROGRESS".to_string(),
                    value: progress_raw,
                    message: "Choose --progress auto, plain or off".to_string(),
                });
            }
        };

        Ok(Self {
            cmd_timeout,
            stop_grace,
            prompt_timeout,
            progress_interval,
            curl_connect_timeout,
            curl_max_time,
            min_disk_mb,
            apt_lock_timeout: Duration::from_secs(apt_lock_secs),
            firewall_confirm_seconds,
            retries: retries_u64 as u32,
            retry_delay: Duration::from_secs(retry_delay_secs),
            progress,
        })
    }
}

fn decimal_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([0-9]{1,6}(\.[0-9]{1,3})?|\.[0-9]{1,3})$")
            .expect("decimal regex must compile")
    })
}

fn min_disk_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(0|[1-9][0-9]{0,8})$").expect("min disk regex must compile"))
}

fn pos_int_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[1-9][0-9]{0,5}$").expect("pos int regex must compile"))
}

fn retry_delay_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(0|[1-9][0-9]?)$").expect("retry delay regex must compile"))
}

fn parse_positive_decimal_seconds(name: &str, raw: &str) -> Result<Duration, RuntimeError> {
    if !decimal_re().is_match(raw) || !raw.bytes().any(|b| (b'1'..=b'9').contains(&b)) {
        return Err(RuntimeError::InvalidEnv {
            name: name.to_string(),
            value: raw.to_string(),
            message: format!("{name} must be a positive number of seconds (got '{raw}')"),
        });
    }
    let (whole_str, frac_str) = match raw.split_once('.') {
        Some((w, f)) => (w, f),
        None => (raw, ""),
    };
    let whole: u64 = if whole_str.is_empty() {
        0
    } else {
        whole_str.parse().map_err(|_| RuntimeError::InvalidEnv {
            name: name.to_string(),
            value: raw.to_string(),
            message: format!("{name} must be a positive number of seconds (got '{raw}')"),
        })?
    };
    let mut frac_ms: u64 = 0;
    let mut multiplier = 100;
    for b in frac_str.bytes().take(3) {
        frac_ms += u64::from(b - b'0') * multiplier;
        multiplier /= 10;
    }
    Ok(Duration::from_millis(whole * 1000 + frac_ms))
}

fn parse_positive_int(name: &str, raw: &str) -> Result<u64, RuntimeError> {
    if !pos_int_re().is_match(raw) {
        return Err(RuntimeError::InvalidEnv {
            name: name.to_string(),
            value: raw.to_string(),
            message: format!("{name} must be a positive integer"),
        });
    }
    raw.parse().map_err(|_| RuntimeError::InvalidEnv {
        name: name.to_string(),
        value: raw.to_string(),
        message: format!("{name} must be a positive integer"),
    })
}

/// Cooperative cancellation token driven by `SIGINT` (130), `SIGTERM` (143), and `SIGHUP` (129).
#[derive(Debug, Clone)]
pub struct Cancellation {
    inner: Arc<CancellationInner>,
}

#[derive(Debug)]
struct CancellationInner {
    cancelled: AtomicBool,
    exit_code: AtomicI32,
}

impl Default for Cancellation {
    fn default() -> Self {
        Self::new()
    }
}

impl Cancellation {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancellationInner {
                cancelled: AtomicBool::new(false),
                exit_code: AtomicI32::new(0),
            }),
        }
    }

    /// Record cancellation with the given signal exit code (first signal wins).
    pub fn cancel(&self, exit_code: i32) {
        let _ = self.inner.exit_code.compare_exchange(
            0,
            exit_code,
            Ordering::Release,
            Ordering::Relaxed,
        );
        self.inner.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    pub fn exit_code(&self) -> Option<i32> {
        if self.is_cancelled() {
            let code = self.inner.exit_code.load(Ordering::Acquire);
            Some(if code == 0 { 130 } else { code })
        } else {
            None
        }
    }

    /// Register OS handlers for `SIGINT`, `SIGTERM`, and `SIGHUP`.
    /// Dropping the returned [`SignalHandle`] stops the watcher thread and unregisters signals.
    pub fn register_signals(&self) -> Result<SignalHandle, RuntimeError> {
        let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP])
            .map_err(|e| RuntimeError::Signal(e.to_string()))?;
        let handle = signals.handle();
        let cancel = self.clone();
        let thread = thread::spawn(move || {
            for sig in signals.forever() {
                let code = match sig {
                    SIGINT => 130,
                    SIGTERM => 143,
                    SIGHUP => 129,
                    _ => 130,
                };
                cancel.cancel(code);
            }
        });
        Ok(SignalHandle {
            handle,
            thread: Some(thread),
        })
    }
}

/// Active OS signal registration handle. Stops the signal thread on drop.
pub struct SignalHandle {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
}

impl Drop for SignalHandle {
    fn drop(&mut self) {
        self.handle.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Specification for a supervised command run in its own process group.
pub struct SpawnSpec<'a> {
    pub program: &'a str,
    pub args: &'a [&'a str],
    pub timeout: Option<Duration>,
    pub stop_grace: Duration,
    pub env: &'a [(&'a str, &'a str)],
    pub extra_env_remove: &'a [&'a str],
    pub current_dir: Option<&'a Path>,
    /// Optional descriptor whose `FD_CLOEXEC` flag is cleared in the child before `exec`.
    pub inherit_fd: Option<RawFd>,
    pub label: &'a str,
    pub module: Option<ModuleId>,
    pub verbose: bool,
}

/// Run a command in a private process group with cancellation, deadline, and output capture.
pub fn run_supervised(
    spec: &SpawnSpec<'_>,
    cancel: &Cancellation,
    redactor: &Redactor,
    events: Option<&Sender<AppEvent>>,
) -> Result<CmdOutput, RuntimeError> {
    run_supervised_with_options(
        spec,
        cancel,
        redactor,
        events,
        Duration::from_secs(15),
        ProgressMode::Off,
        || {},
    )
}

/// Run a supervised command with progress ticking and a hook invoked immediately after `spawn()`.
pub fn run_supervised_with_options<F>(
    spec: &SpawnSpec<'_>,
    cancel: &Cancellation,
    redactor: &Redactor,
    events: Option<&Sender<AppEvent>>,
    progress_interval: Duration,
    progress_mode: ProgressMode,
    after_spawn: F,
) -> Result<CmdOutput, RuntimeError>
where
    F: FnOnce(),
{
    if let Some(code) = cancel.exit_code() {
        return Err(RuntimeError::Cancelled(code));
    }

    let mut cmd = Command::new(spec.program);
    cmd.args(spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for (key, value) in spec.env {
        cmd.env(key, value);
    }
    for key in spec.extra_env_remove {
        cmd.env_remove(key);
    }
    if let Some(dir) = spec.current_dir {
        cmd.current_dir(dir);
    }

    run_command_supervised(
        &mut cmd,
        spec.inherit_fd,
        spec.timeout,
        spec.stop_grace,
        spec.label,
        spec.module,
        spec.verbose,
        cancel,
        redactor,
        events,
        progress_interval,
        progress_mode,
        after_spawn,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_command_supervised<F>(
    cmd: &mut Command,
    inherit_fd: Option<RawFd>,
    timeout: Option<Duration>,
    stop_grace: Duration,
    label: &str,
    module: Option<ModuleId>,
    verbose: bool,
    cancel: &Cancellation,
    redactor: &Redactor,
    events: Option<&Sender<AppEvent>>,
    progress_interval: Duration,
    progress_mode: ProgressMode,
    after_spawn: F,
) -> Result<CmdOutput, RuntimeError>
where
    F: FnOnce(),
{
    if let Some(code) = cancel.exit_code() {
        return Err(RuntimeError::Cancelled(code));
    }

    // SAFETY: The closure runs between `fork` and `exec` and invokes only async-signal-safe
    // POSIX syscalls (`setpgid`, `fcntl`) with no allocation or locking, capturing only `Copy` data.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if let Some(fd) = inherit_fd {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }

    // Retry transient ETXTBSY on Linux, where a concurrent thread's `fork()` before `exec()`
    // can briefly hold a duplicated write fd to a freshly-staged executable.
    let mut spawn_attempt = 0u32;
    let mut child = loop {
        match cmd.spawn() {
            Ok(child) => {
                after_spawn();
                break child;
            }
            Err(source)
                if source.raw_os_error() == Some(libc::ETXTBSY)
                    && spawn_attempt < 8
                    && !cancel.is_cancelled() =>
            {
                spawn_attempt += 1;
                thread::sleep(Duration::from_millis(10 * u64::from(spawn_attempt)));
            }
            Err(source) => {
                after_spawn();
                return Err(RuntimeError::Io {
                    path: Path::new(label).to_path_buf(),
                    source,
                });
            }
        }
    };

    let pgid = child.id() as libc::pid_t;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let stdout_handle = spawn_stream_reader(
        stdout,
        verbose,
        module,
        LogLevel::Info,
        redactor.clone(),
        events.cloned(),
    );
    let stderr_handle = spawn_stream_reader(
        stderr,
        verbose,
        module,
        LogLevel::Warn,
        redactor.clone(),
        events.cloned(),
    );

    let start = Instant::now();
    let deadline = timeout.map(|d| start + d);
    let mut next_progress = start + progress_interval;
    let mut exit_status = None;
    let mut failure: Option<RuntimeError> = None;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_status = Some(status);
                break;
            }
            Ok(None) => {}
            Err(source) => {
                terminate_process_group(pgid, &mut child, stop_grace);
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(RuntimeError::Io {
                    path: Path::new(label).to_path_buf(),
                    source,
                });
            }
        }

        if let Some(code) = cancel.exit_code() {
            terminate_process_group(pgid, &mut child, stop_grace);
            failure = Some(RuntimeError::Cancelled(code));
            break;
        }
        let now = Instant::now();
        if let Some(limit_at) = deadline {
            if now >= limit_at {
                terminate_process_group(pgid, &mut child, stop_grace);
                failure = Some(RuntimeError::Timeout {
                    label: label.to_string(),
                    timeout: timeout.unwrap_or_default(),
                });
                break;
            }
        }
        if progress_mode != ProgressMode::Off && now >= next_progress {
            if let Some(tx) = events {
                let elapsed_secs = now.duration_since(start).as_secs();
                let _ = tx.send(AppEvent::Progress {
                    module,
                    update: ProgressUpdate {
                        phase: Some(label.to_string()),
                        label: format!("{label} ({elapsed_secs}s)"),
                        percent: None,
                        bytes_done: None,
                        bytes_total: None,
                        bytes_per_sec: None,
                        eta_seconds: None,
                    },
                });
            }
            next_progress = now + progress_interval;
        }
        thread::sleep(POLL_INTERVAL);
    }

    let stdout_text = stdout_handle.join().unwrap_or_default();
    let stderr_text = stderr_handle.join().unwrap_or_default();

    if let Some(err) = failure {
        return Err(err);
    }

    let status = match exit_status {
        Some(s) => s,
        None => child.wait().map_err(|source| RuntimeError::Io {
            path: Path::new(label).to_path_buf(),
            source,
        })?,
    };
    let code = status
        .code()
        .or_else(|| status.signal().map(|s| 128 + s))
        .unwrap_or(1);

    Ok(CmdOutput {
        status: code,
        stdout: stdout_text,
        stderr: stderr_text,
    })
}

fn spawn_stream_reader<R: io::Read + Send + 'static>(
    stream: Option<R>,
    verbose: bool,
    module: Option<ModuleId>,
    level: LogLevel,
    redactor: Redactor,
    events: Option<Sender<AppEvent>>,
) -> JoinHandle<String> {
    thread::spawn(move || {
        let Some(reader_src) = stream else {
            return String::new();
        };
        let mut reader = BufReader::new(reader_src);
        let mut buf = Vec::new();
        let mut collected = String::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    let chunk = String::from_utf8_lossy(&buf);
                    if verbose {
                        if let Some(ref tx) = events {
                            let line = chunk.trim_end_matches(['\r', '\n']);
                            let _ = tx.send(AppEvent::LogLine {
                                module,
                                level,
                                message: redactor.redact_line(line),
                            });
                        }
                    }
                    collected.push_str(&chunk);
                }
                Err(_) => break,
            }
        }
        collected
    })
}

fn terminate_process_group(pgid: libc::pid_t, child: &mut Child, grace: Duration) {
    if pgid <= 1 {
        let _ = child.kill();
        let _ = child.wait();
        return;
    }

    // SAFETY: `pgid > 1` is the dedicated process group created for this child via `setpgid(0, 0)`.
    unsafe {
        libc::killpg(pgid, libc::SIGTERM);
    }

    let stop_at = Instant::now() + grace;
    let mut leader_reaped = false;

    loop {
        if !leader_reaped {
            match child.try_wait() {
                Ok(Some(_)) => leader_reaped = true,
                Ok(None) => {}
                Err(_) => leader_reaped = true,
            }
        }

        if leader_reaped && !process_group_has_live_members(pgid) {
            return;
        }
        if Instant::now() >= stop_at {
            // SAFETY: `pgid > 1` is our private process group; escalate to SIGKILL after grace.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
            if !leader_reaped {
                let _ = child.wait();
            }
            return;
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn process_group_has_live_members(pgid: libc::pid_t) -> bool {
    // SAFETY: probing process group existence with signal 0 sends no signal.
    let rc = unsafe { libc::killpg(pgid, 0) };
    if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        return false;
    }
    procfs_pgid_has_live_members(pgid).unwrap_or(true)
}

/// Parse the process state and process group ID from a Linux `/proc/<pid>/stat` line.
///
/// Format: `<pid> (<comm>) <state> <ppid> <pgrp> ...` where `<comm>` may contain
/// spaces or parentheses, so fields are parsed after the final `')'`.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_state_and_pgrp(stat: &str) -> Option<(&str, libc::pid_t)> {
    let rparen = stat.rfind(')')?;
    let mut fields = stat.get(rparen + 1..)?.split_ascii_whitespace();
    let state = fields.next()?;
    let _ppid = fields.next()?;
    let pgrp = fields.next()?.parse::<libc::pid_t>().ok()?;
    Some((state, pgrp))
}

/// On Linux containers whose PID 1 does not reap reparented children (e.g. CI containers
/// running `tail -f /dev/null`), killed grandchildren remain as zombies (`Z`) in `pgid`,
/// causing `killpg(pgid, 0)` to keep succeeding until `stop_grace` expires. Inspecting
/// `/proc` distinguishes living descendants from unreaped zombies.
#[cfg(target_os = "linux")]
fn procfs_pgid_has_live_members(pgid: libc::pid_t) -> Option<bool> {
    let entries = std::fs::read_dir("/proc").ok()?;
    let mut saw_any_stat = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((state, pgrp)) = parse_proc_stat_state_and_pgrp(&stat) else {
            continue;
        };
        saw_any_stat = true;
        if pgrp == pgid && !matches!(state, "Z" | "X" | "x") {
            return Some(true);
        }
    }
    if saw_any_stat {
        Some(false)
    } else {
        None
    }
}

#[cfg(not(target_os = "linux"))]
fn procfs_pgid_has_live_members(_pgid: libc::pid_t) -> Option<bool> {
    None
}

/// Produce user-facing diagnostics and redacted tail lines matching v1 `command_problem`.
pub fn diagnose_command_problem(
    label: &str,
    program: &str,
    output: &CmdOutput,
    redactor: &Redactor,
    verbose: bool,
    events: Option<&Sender<AppEvent>>,
    module: Option<ModuleId>,
) {
    let Some(tx) = events else {
        return;
    };
    let head = if output.status == 124 {
        format!("{label} timed out. Check the service or network and retry.")
    } else {
        format!("{label} failed (exit {})", output.status)
    };
    let _ = tx.send(AppEvent::LogLine {
        module,
        level: LogLevel::Fail,
        message: head,
    });

    let combined = format!("{}\n{}", output.stdout, output.stderr);
    let lower = combined.to_ascii_lowercase();
    let hint = if lower.contains("no space left") || lower.contains("disk full") {
        Some("Free disk space. Check available space with df -h.")
    } else if lower.contains("permission denied") || lower.contains("access denied") {
        Some("Check the account and permissions on the reported path.")
    } else if lower.contains("could not resolve")
        || lower.contains("connection refused")
        || lower.contains("failed to connect")
        || lower.contains("network is unreachable")
    {
        Some("Check network connectivity and DNS before retrying.")
    } else if http_refused_re().is_match(&combined) {
        Some("The server refused the request. Check access or wait for the rate limit to reset before retrying.")
    } else if program == "systemctl" || label.starts_with("Service ") {
        Some("Inspect failed services with systemctl --failed and journalctl -xe.")
    } else {
        None
    };

    if let Some(message) = hint {
        let _ = tx.send(AppEvent::LogLine {
            module,
            level: LogLevel::Info,
            message: message.to_string(),
        });
    }

    if !verbose {
        let lines: Vec<&str> = combined.lines().filter(|l| !l.trim().is_empty()).collect();
        let start = lines.len().saturating_sub(15);
        for line in &lines[start..] {
            let _ = tx.send(AppEvent::LogLine {
                module,
                level: LogLevel::Info,
                message: redactor.redact_line(line),
            });
        }
    }
}

pub(crate) fn command_label(program: &str, args: &[&str]) -> String {
    match program {
        "apt-get" | "apt_get" | "dpkg" => {
            format!("APT {}", args.first().copied().unwrap_or_default())
        }
        "systemctl" => format!(
            "Service {} {}",
            args.first().copied().unwrap_or_default(),
            args.get(1).copied().unwrap_or_default()
        )
        .trim_end()
        .to_string(),
        _ => program.to_string(),
    }
}

fn http_refused_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(^|[^0-9])(403|429)([^0-9]|$)").expect("http regex must compile")
    })
}

#[cfg(test)]
mod tests {
    use super::parse_proc_stat_state_and_pgrp;

    #[test]
    fn parse_proc_stat_handles_parens_spaces_and_zombie_state() {
        assert_eq!(
            parse_proc_stat_state_and_pgrp("42 (sleep) Z 1 40 40 0 -1"),
            Some(("Z", 40))
        );
        assert_eq!(
            parse_proc_stat_state_and_pgrp("99 (weird (proc) name) S 1 88 88 0 -1"),
            Some(("S", 88))
        );
        assert_eq!(parse_proc_stat_state_and_pgrp("malformed"), None);
        assert_eq!(parse_proc_stat_state_and_pgrp("99 (ok) Z 1 notanint"), None);
    }
}
