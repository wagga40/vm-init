pub mod apt;
pub mod lock;
pub mod preflight;
pub mod process;
pub mod redact;
pub mod user_exec;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel::Sender;
use thiserror::Error;

use crate::config::accounts::TargetAccount;
use crate::config::ModuleId;
use crate::events::{AppEvent, LogLevel};
use crate::reconcile::{CmdExec, CmdOutput, ReconcileError};

pub use apt::{
    apt_available, apt_candidates, detect_apt_failure, parse_apt_status_line, wait_apt_lock,
    AptFailureKind, AptProgress, PolicyRcGuard, DEFAULT_APT_LOCK_PATHS, DEFAULT_POLICY_RC_PATH,
};
pub use lock::FileLock;
pub use preflight::{
    check_os_release, free_mb, run_preflight, run_preflight_with_options, PreflightOptions,
};
pub use process::{run_supervised, Cancellation, EnvConfig, SignalHandle, SpawnSpec};
pub use redact::Redactor;
pub use user_exec::{internal_write_user_file, write_user_file_as, XDG_ENV_VARS};

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("Another vm-init change is running. Wait for it to finish, then retry ({0})")]
    LockBusy(PathBuf),
    #[error("{message}")]
    InvalidEnv {
        name: String,
        value: String,
        message: String,
    },
    #[error("Interrupted (exit {0})")]
    Cancelled(i32),
    #[error("{label} timed out after {timeout:?}")]
    Timeout { label: String, timeout: Duration },
    #[error("apt/dpkg lock still held after {0:?} — giving up")]
    AptLockTimeout(Duration),
    #[error("Package manager unavailable. Resolve the earlier APT error before retrying.")]
    AptBlocked,
    #[error("{command} failed (exit {status}): {message}")]
    CommandFailed {
        command: String,
        status: i32,
        message: String,
    },
    #[error("Expected a file: {0}")]
    ExpectedFile(PathBuf),
    #[error("Too many levels of symbolic links: {0}")]
    SymlinkLoop(PathBuf),
    #[error("Run this command as root (sudo vm-init)")]
    RequiresRoot,
    #[error("This tool only supports Ubuntu (checked {0})")]
    UnsupportedOs(PathBuf),
    #[error("Less than {min_mb} MB free on: {details}. Free some space, or set VM_INIT_MIN_DISK_MB=0 to skip this check.")]
    LowDiskSpace { min_mb: u64, details: String },
    #[error("Failed to register signal handlers: {0}")]
    Signal(String),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl RuntimeError {
    pub fn exit_code(&self) -> i32 {
        match self {
            RuntimeError::Cancelled(code) => *code,
            RuntimeError::Timeout { .. } | RuntimeError::AptLockTimeout(_) => 124,
            RuntimeError::CommandFailed { status, .. } => *status,
            _ => 1,
        }
    }
}

impl From<RuntimeError> for ReconcileError {
    fn from(err: RuntimeError) -> Self {
        match err {
            RuntimeError::Io { path, source } => ReconcileError::Io { path, source },
            other => ReconcileError::CommandFailed {
                command: "runtime".to_string(),
                message: other.to_string(),
            },
        }
    }
}

/// Runtime command and privilege-drop seam extending [`reconcile::CmdExec`].
pub trait CommandRunner: CmdExec {
    fn run(&self, program: &str, args: &[&str]) -> Result<CmdOutput, RuntimeError>;
    fn run_quiet(&self, program: &str, args: &[&str]) -> Result<CmdOutput, RuntimeError>;
    fn probe(&self, program: &str, args: &[&str]) -> Result<CmdOutput, RuntimeError>;
    fn run_apt(&self, args: &[&str]) -> Result<CmdOutput, RuntimeError>;
    fn write_user_file(
        &self,
        account: &TargetAccount,
        dest: &Path,
        content: &[u8],
    ) -> Result<(), RuntimeError>;
    fn run_as_user(
        &self,
        account: &TargetAccount,
        program: &str,
        args: &[&str],
    ) -> Result<CmdOutput, RuntimeError>;
    fn dpkg_arch(&self) -> Result<String, RuntimeError>;
    fn as_cmd_exec(&self) -> &dyn CmdExec;
    fn is_apt_blocked(&self) -> bool {
        false
    }
    fn set_current_module(&self, _module: Option<ModuleId>) {}
}

/// Production [`CommandRunner`] backed by process-group supervision, POSIX APT locking,
/// output redaction, and safe privilege-dropped file writes.
#[derive(Clone)]
pub struct RealSystem {
    env: EnvConfig,
    cancel: Cancellation,
    redactor: Redactor,
    events: Option<Sender<AppEvent>>,
    verbose: bool,
    apt_lock_paths: Vec<PathBuf>,
    apt_blocked: Arc<AtomicBool>,
    apt_guidance_emitted: Arc<AtomicBool>,
    current_module: Arc<Mutex<Option<ModuleId>>>,
}

impl RealSystem {
    pub fn new(env: EnvConfig, cancel: Cancellation, redactor: Redactor) -> Self {
        Self {
            env,
            cancel,
            redactor,
            events: None,
            verbose: false,
            apt_lock_paths: DEFAULT_APT_LOCK_PATHS.iter().map(PathBuf::from).collect(),
            apt_blocked: Arc::new(AtomicBool::new(false)),
            apt_guidance_emitted: Arc::new(AtomicBool::new(false)),
            current_module: Arc::new(Mutex::new(None)),
        }
    }

    pub fn with_events(mut self, events: Sender<AppEvent>) -> Self {
        self.events = Some(events);
        self
    }

    pub fn with_verbose(mut self, verbose: bool) -> Self {
        self.verbose = verbose;
        self
    }

    pub fn with_apt_lock_paths(mut self, paths: Vec<PathBuf>) -> Self {
        self.apt_lock_paths = paths;
        self
    }

    pub fn set_current_module(&self, module: Option<ModuleId>) {
        if let Ok(mut guard) = self.current_module.lock() {
            *guard = module;
        }
    }

    pub fn is_apt_blocked(&self) -> bool {
        self.apt_blocked.load(Ordering::Acquire)
    }

    fn active_module(&self) -> Option<ModuleId> {
        self.current_module.lock().ok().and_then(|guard| *guard)
    }

    fn emit_apt_recovery_once(&self, message: &str) {
        if !self.apt_guidance_emitted.swap(true, Ordering::AcqRel) {
            if let Some(ref tx) = self.events {
                let _ = tx.send(AppEvent::LogLine {
                    module: self.active_module(),
                    level: LogLevel::Info,
                    message: message.to_string(),
                });
            }
        }
    }
}

impl CmdExec for RealSystem {
    fn run_capture(&self, program: &str, args: &[&str]) -> Result<CmdOutput, ReconcileError> {
        self.probe(program, args).map_err(Into::into)
    }

    fn run_status(&self, program: &str, args: &[&str]) -> Result<i32, ReconcileError> {
        let out = if program == "apt-get" {
            self.run_apt(args)
        } else if is_read_only_probe(program, args) {
            self.probe(program, args)
        } else {
            self.run_quiet(program, args)
        }
        .map_err(ReconcileError::from)?;
        Ok(out.status)
    }

    fn is_installed(&self, program: &str) -> bool {
        which::which(program).is_ok()
    }
}

impl CommandRunner for RealSystem {
    fn run(&self, program: &str, args: &[&str]) -> Result<CmdOutput, RuntimeError> {
        let label = process::command_label(program, args);
        let module = self.active_module();
        process::run_supervised_with_options(
            &SpawnSpec {
                program,
                args,
                timeout: self.env.cmd_timeout,
                stop_grace: self.env.stop_grace,
                env: &[],
                extra_env_remove: &[],
                current_dir: None,
                inherit_fd: None,
                label: &label,
                module,
                verbose: self.verbose,
            },
            &self.cancel,
            &self.redactor,
            self.events.as_ref(),
            self.env.progress_interval,
            self.env.progress,
            || {},
        )
    }

    fn run_quiet(&self, program: &str, args: &[&str]) -> Result<CmdOutput, RuntimeError> {
        let label = process::command_label(program, args);
        let module = self.active_module();
        let output = process::run_supervised_with_options(
            &SpawnSpec {
                program,
                args,
                timeout: self.env.cmd_timeout,
                stop_grace: self.env.stop_grace,
                env: &[],
                extra_env_remove: &[],
                current_dir: None,
                inherit_fd: None,
                label: &label,
                module,
                verbose: self.verbose,
            },
            &self.cancel,
            &self.redactor,
            self.events.as_ref(),
            self.env.progress_interval,
            self.env.progress,
            || {},
        )?;
        if !output.success() {
            process::diagnose_command_problem(
                &label,
                program,
                &output,
                &self.redactor,
                self.verbose,
                self.events.as_ref(),
                module,
            );
        }
        Ok(output)
    }

    fn probe(&self, program: &str, args: &[&str]) -> Result<CmdOutput, RuntimeError> {
        let label = process::command_label(program, args);
        let env_pairs: &[(&str, &str)] = if program == "apt-cache" {
            &[("LC_ALL", "C")]
        } else {
            &[]
        };
        process::run_supervised_with_options(
            &SpawnSpec {
                program,
                args,
                timeout: Some(self.env.probe_timeout()),
                stop_grace: self.env.stop_grace,
                env: env_pairs,
                extra_env_remove: &[],
                current_dir: None,
                inherit_fd: None,
                label: &label,
                module: self.active_module(),
                verbose: false,
            },
            &self.cancel,
            &self.redactor,
            self.events.as_ref(),
            self.env.progress_interval,
            crate::cli::ProgressMode::Off,
            || {},
        )
    }

    fn run_apt(&self, args: &[&str]) -> Result<CmdOutput, RuntimeError> {
        if self.is_apt_blocked() {
            return Err(RuntimeError::AptBlocked);
        }
        if let Err(err) = apt::wait_apt_lock_with_events(
            &self.apt_lock_paths,
            self.env.apt_lock_timeout,
            &self.cancel,
            self.events.as_ref(),
        ) {
            if !matches!(err, RuntimeError::Cancelled(_)) {
                self.apt_blocked.store(true, Ordering::Release);
                self.emit_apt_recovery_once(
                    "Wait for other APT tasks to finish. Do not delete lock files.",
                );
            }
            return Err(err);
        }

        let (read_file, write_file) = apt::create_cloexec_pipe()?;
        let write_fd = std::os::unix::io::AsRawFd::as_raw_fd(&write_file);
        let module = self.active_module();
        let reader_handle = apt::spawn_apt_status_reader(read_file, self.events.clone(), module);

        let status_opt = format!("APT::Status-Fd={write_fd}");
        let lock_opt = format!(
            "DPkg::Lock::Timeout={}",
            self.env.apt_lock_timeout.as_secs()
        );
        let mut full_args = Vec::with_capacity(args.len() + 10);
        full_args.push("-o");
        full_args.push(status_opt.as_str());
        full_args.push("-o");
        full_args.push("Dpkg::Use-Pty=0");
        full_args.push("-o");
        full_args.push(lock_opt.as_str());
        full_args.push("-o");
        full_args.push("Dpkg::Options::=--force-confdef");
        full_args.push("-o");
        full_args.push("Dpkg::Options::=--force-confold");
        full_args.extend_from_slice(args);

        let apt_env = [
            ("DEBIAN_FRONTEND", "noninteractive"),
            ("NEEDRESTART_MODE", "a"),
            ("NEEDRESTART_SUSPEND", "1"),
        ];
        let label = process::command_label("apt-get", args);

        let result = process::run_supervised_with_options(
            &SpawnSpec {
                program: "apt-get",
                args: &full_args,
                timeout: self.env.cmd_timeout,
                stop_grace: self.env.stop_grace,
                env: &apt_env,
                extra_env_remove: &[],
                current_dir: None,
                inherit_fd: Some(write_fd),
                label: &label,
                module,
                verbose: self.verbose,
            },
            &self.cancel,
            &self.redactor,
            self.events.as_ref(),
            self.env.progress_interval,
            self.env.progress,
            || drop(write_file),
        );
        let _ = reader_handle.join();

        match result {
            Ok(output) => {
                if !output.success() {
                    let combined = format!("{}\n{}", output.stdout, output.stderr);
                    match detect_apt_failure(&combined) {
                        Some(AptFailureKind::DpkgInterrupted) => {
                            self.apt_blocked.store(true, Ordering::Release);
                            self.emit_apt_recovery_once(
                                "A package operation was interrupted. Wait for APT to release its locks. Inspect with sudo dpkg --audit. If configuration is pending, run sudo dpkg --configure -a before retrying.",
                            );
                        }
                        Some(AptFailureKind::LockUnavailable) => {
                            self.apt_blocked.store(true, Ordering::Release);
                            self.emit_apt_recovery_once(
                                "Wait for other APT tasks to finish. Do not delete lock files. If configuration is pending, inspect with sudo dpkg --audit or run sudo dpkg --configure -a.",
                            );
                        }
                        None => {}
                    }
                    process::diagnose_command_problem(
                        &label,
                        "apt-get",
                        &output,
                        &self.redactor,
                        self.verbose,
                        self.events.as_ref(),
                        module,
                    );
                }
                Ok(output)
            }
            Err(err) => {
                if matches!(
                    err,
                    RuntimeError::Timeout { .. } | RuntimeError::Cancelled(_)
                ) {
                    self.apt_blocked.store(true, Ordering::Release);
                    self.emit_apt_recovery_once(
                        "A package operation was interrupted. Wait for APT to release its locks. Inspect with sudo dpkg --audit. If configuration is pending, run sudo dpkg --configure -a before retrying.",
                    );
                }
                Err(err)
            }
        }
    }

    fn write_user_file(
        &self,
        account: &TargetAccount,
        dest: &Path,
        content: &[u8],
    ) -> Result<(), RuntimeError> {
        write_user_file_as(account, dest, content)
    }

    fn run_as_user(
        &self,
        account: &TargetAccount,
        program: &str,
        args: &[&str],
    ) -> Result<CmdOutput, RuntimeError> {
        user_exec::run_as_user_cmd(
            account,
            program,
            args,
            &self.env,
            &self.cancel,
            &self.redactor,
            self.events.as_ref(),
            self.active_module(),
            self.verbose,
        )
    }

    fn dpkg_arch(&self) -> Result<String, RuntimeError> {
        let out = self.probe("dpkg", &["--print-architecture"])?;
        if out.success() {
            let trimmed = out.stdout.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
        Ok("unknown".to_string())
    }

    fn as_cmd_exec(&self) -> &dyn CmdExec {
        self
    }

    fn is_apt_blocked(&self) -> bool {
        RealSystem::is_apt_blocked(self)
    }

    fn set_current_module(&self, module: Option<ModuleId>) {
        RealSystem::set_current_module(self, module);
    }
}

fn is_read_only_probe(program: &str, args: &[&str]) -> bool {
    match (program, args.first().copied()) {
        ("systemctl", Some("is-enabled" | "is-active")) => true,
        ("apt-cache", _) => true,
        ("gpg", _) => args.contains(&"--show-keys"),
        _ => false,
    }
}
