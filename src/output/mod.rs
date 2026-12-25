use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread::{self, JoinHandle};

use crossbeam_channel::Receiver;
use regex::Regex;
use thiserror::Error;

use crate::cli::ProgressMode;
use crate::events::{AppEvent, LogLevel, NoteKind};
use crate::orchestrator::{RunMode, RunSummary};
use crate::reconcile::report::ModuleStatus;
use crate::reconcile::StatusJson;
use crate::runtime::Redactor;

#[derive(Debug, Error)]
pub enum OutputError {
    #[error("Refusing to write log file at unsafe path: {0}")]
    UnsafeLogPath(PathBuf),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

pub trait EventSink: Send {
    fn handle(&mut self, event: &AppEvent);
    fn finish(&mut self) {}
}

pub struct EventDispatcher {
    sinks: Vec<Box<dyn EventSink>>,
}

impl EventDispatcher {
    pub fn new(sinks: Vec<Box<dyn EventSink>>) -> Self {
        Self { sinks }
    }

    pub fn dispatch(&mut self, event: &AppEvent) {
        for sink in &mut self.sinks {
            sink.handle(event);
        }
    }

    pub fn dispatch_all(mut self, rx: Receiver<AppEvent>) {
        while let Ok(event) = rx.recv() {
            self.dispatch(&event);
        }
        for sink in &mut self.sinks {
            sink.finish();
        }
    }

    pub fn spawn(self, rx: Receiver<AppEvent>) -> JoinHandle<()> {
        thread::spawn(move || self.dispatch_all(rx))
    }
}

pub fn strip_ansi(input: &str) -> String {
    static CSI_RE: OnceLock<Regex> = OnceLock::new();
    static OSC_RE: OnceLock<Regex> = OnceLock::new();
    let csi = CSI_RE.get_or_init(|| {
        Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("ANSI CSI regex must compile")
    });
    let osc = OSC_RE.get_or_init(|| {
        Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").expect("ANSI OSC regex must compile")
    });
    let without_osc = osc.replace_all(input, "");
    csi.replace_all(&without_osc, "").into_owned()
}

pub fn detect_color(is_tty: bool) -> bool {
    if std::env::var_os("VM_INIT_FORCE_COLOR").is_some_and(|v| v == "1") {
        return true;
    }
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    let vm_no_color = std::env::var_os("VM_INIT_NO_COLOR").is_some_and(|v| v == "1");
    !no_color && !vm_no_color && is_tty
}

pub fn detect_unicode() -> bool {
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

pub fn format_duration(secs: u64) -> String {
    if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

pub fn format_shell_command(args: &[String]) -> String {
    args.iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b':' | b',' | b'=')
        })
    {
        return arg.to_string();
    }
    let escaped = arg.replace('\'', "'\"'\"'");
    format!("'{escaped}'")
}

/// Redacting, ANSI-stripping log file sink (`0600`, refuses symlinks/FIFOs/protected paths).
pub struct LogFileSink {
    path: PathBuf,
    file: File,
    redactor: Redactor,
}

impl LogFileSink {
    pub fn create(
        path: &Path,
        redactor: Redactor,
        protected_paths: &[PathBuf],
    ) -> Result<Self, OutputError> {
        Self::create_inner(path, redactor, protected_paths, false)
    }

    /// Create a log file and enforce `0700` permissions on its immediate parent directory
    /// (intended for the dedicated default `layout.log_dir`).
    pub fn create_in_private_dir(
        path: &Path,
        redactor: Redactor,
        protected_paths: &[PathBuf],
    ) -> Result<Self, OutputError> {
        Self::create_inner(path, redactor, protected_paths, true)
    }

    fn create_inner(
        path: &Path,
        redactor: Redactor,
        protected_paths: &[PathBuf],
        chmod_parent: bool,
    ) -> Result<Self, OutputError> {
        if protected_paths.iter().any(|p| p == path) {
            return Err(OutputError::UnsafeLogPath(path.to_path_buf()));
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let parent_existed = parent.exists();
            fs::create_dir_all(parent).map_err(|source| OutputError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
            if chmod_parent || !parent_existed {
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }

        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)
            .map_err(|source| {
                if matches!(
                    source.raw_os_error(),
                    Some(libc::ELOOP | libc::ENXIO | libc::EISDIR)
                ) {
                    OutputError::UnsafeLogPath(path.to_path_buf())
                } else {
                    OutputError::Io {
                        path: path.to_path_buf(),
                        source,
                    }
                }
            })?;

        let meta = file.metadata().map_err(|source| OutputError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if !meta.file_type().is_file() {
            return Err(OutputError::UnsafeLogPath(path.to_path_buf()));
        }
        for protected in protected_paths {
            if path == protected {
                return Err(OutputError::UnsafeLogPath(path.to_path_buf()));
            }
            if let Ok(prot_meta) = fs::metadata(protected) {
                if meta.dev() == prot_meta.dev() && meta.ino() == prot_meta.ino() {
                    return Err(OutputError::UnsafeLogPath(path.to_path_buf()));
                }
            }
        }

        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|source| OutputError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        file.set_len(0).map_err(|source| OutputError::Io {
            path: path.to_path_buf(),
            source,
        })?;

        Ok(Self {
            path: path.to_path_buf(),
            file,
            redactor,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write_line(&mut self, line: &str) {
        let stripped = strip_ansi(line);
        let safe = self.redactor.redact_line(&stripped);
        let _ = writeln!(self.file, "{safe}");
        let _ = self.file.flush();
    }
}

impl EventSink for LogFileSink {
    fn handle(&mut self, event: &AppEvent) {
        if let Some(line) = format_plain_event_line(event, true) {
            self.write_line(&line);
        }
    }

    fn finish(&mut self) {
        let _ = self.file.flush();
    }
}

#[derive(Debug, Clone)]
pub struct PlainSinkOptions {
    pub use_color: bool,
    pub use_unicode: bool,
    pub progress: ProgressMode,
    pub verbose: bool,
    pub mode: RunMode,
}

#[derive(Debug, Clone, Default)]
pub struct RetryContext {
    pub executable: String,
    pub config_path: Option<PathBuf>,
    pub target_users: Vec<String>,
    pub force: bool,
    pub restore_config: bool,
    pub no_upgrade: bool,
    pub verbose: bool,
}

impl RetryContext {
    pub fn format_command(&self, mode: &str, modules: &[String]) -> String {
        let exe = if self.executable.is_empty() {
            "vm-init"
        } else {
            &self.executable
        };
        let mut args = vec!["sudo".to_string(), exe.to_string(), mode.to_string()];
        if let Some(ref cfg) = self.config_path {
            args.push("--config".to_string());
            args.push(cfg.to_string_lossy().into_owned());
        }
        if !modules.is_empty() {
            args.push("--only".to_string());
            args.push(modules.join(","));
        }
        if !self.target_users.is_empty() {
            args.push("--user".to_string());
            args.push(self.target_users.join(","));
        }
        if mode != "status" {
            if self.force {
                args.push("--force".to_string());
            }
            if self.restore_config {
                args.push("--restore-config".to_string());
            }
            if self.no_upgrade {
                args.push("--no-upgrade".to_string());
            }
            args.push("--verbose".to_string());
        }
        format_shell_command(&args)
    }

    pub fn format_repair_failed(&self) -> String {
        let exe = if self.executable.is_empty() {
            "vm-init"
        } else {
            &self.executable
        };
        format_shell_command(&[
            "sudo".to_string(),
            exe.to_string(),
            "repair".to_string(),
            "failed".to_string(),
        ])
    }
}

struct Palette {
    reset: &'static str,
    bold: &'static str,
    dim: &'static str,
    cyan: &'static str,
    green: &'static str,
    yellow: &'static str,
    red: &'static str,
    blue: &'static str,
    bright_green: &'static str,
    bright_cyan: &'static str,
}

impl Palette {
    fn new(use_color: bool) -> Self {
        if use_color {
            Self {
                reset: "\x1b[0m",
                bold: "\x1b[1m",
                dim: "\x1b[2m",
                cyan: "\x1b[36m",
                green: "\x1b[32m",
                yellow: "\x1b[33m",
                red: "\x1b[31m",
                blue: "\x1b[34m",
                bright_green: "\x1b[92m",
                bright_cyan: "\x1b[96m",
            }
        } else {
            Self {
                reset: "",
                bold: "",
                dim: "",
                cyan: "",
                green: "",
                yellow: "",
                red: "",
                blue: "",
                bright_green: "",
                bright_cyan: "",
            }
        }
    }
}

struct Symbols {
    arrow: &'static str,
    ok: &'static str,
    skip: &'static str,
    warn: &'static str,
    fail: &'static str,
    info: &'static str,
    upgrade: &'static str,
    current: &'static str,
    removed: &'static str,
    bullet: &'static str,
}

impl Symbols {
    fn new(use_unicode: bool) -> Self {
        if use_unicode {
            Self {
                arrow: "▶",
                ok: "✔",
                skip: "○",
                warn: "▲",
                fail: "✘",
                info: "ℹ",
                upgrade: "↑",
                current: "○",
                removed: "-",
                bullet: "•",
            }
        } else {
            Self {
                arrow: "==>",
                ok: "[OK]",
                skip: "[--]",
                warn: "[!!]",
                fail: "[XX]",
                info: "[ii]",
                upgrade: "[^^]",
                current: "[==]",
                removed: "[--]",
                bullet: "-",
            }
        }
    }
}

pub struct PlainSink {
    writer: Box<dyn Write + Send>,
    opts: PlainSinkOptions,
}

impl PlainSink {
    pub fn new(writer: Box<dyn Write + Send>, opts: PlainSinkOptions) -> Self {
        Self { writer, opts }
    }

    pub fn print_banner(&mut self, version: &str) {
        let p = Palette::new(self.opts.use_color);
        let sym = Symbols::new(self.opts.use_unicode);
        let mode_label = match self.opts.mode {
            RunMode::Apply => "APPLY",
            RunMode::Plan => "PLAN",
            RunMode::Status => "STATUS",
        };
        let _ = writeln!(
            self.writer,
            "\n{}vm-init {}{}  {}{}{}\n",
            p.bold, version, p.reset, p.cyan, mode_label, p.reset
        );
        match self.opts.mode {
            RunMode::Plan => {
                let _ = writeln!(
                    self.writer,
                    "  {}{}{} DRY RUN{} {}— no changes will be made{}\n",
                    p.yellow, p.bold, sym.warn, p.reset, p.yellow, p.reset
                );
            }
            RunMode::Status => {
                let _ = writeln!(
                    self.writer,
                    "  {}{}{} VERIFY{} {}— checking existing state, no changes will be made{}\n",
                    p.blue, p.bold, sym.info, p.reset, p.blue, p.reset
                );
            }
            RunMode::Apply => {}
        }
        let _ = self.writer.flush();
    }

    pub fn render_summary(
        &mut self,
        summary: &RunSummary,
        log_path: Option<&Path>,
        retry: &RetryContext,
    ) {
        let p = Palette::new(self.opts.use_color);
        let sym = Symbols::new(self.opts.use_unicode);
        let title = if summary.mode == RunMode::Status {
            "Verification"
        } else {
            "Summary"
        };
        let completion = if summary.mode == RunMode::Status {
            "Verification"
        } else {
            "Setup"
        };

        let _ = writeln!(
            self.writer,
            "\n{}{} {}{}",
            p.bold, sym.arrow, title, p.reset
        );
        let mut ok = 0usize;
        let mut removed = 0usize;
        let mut pending_removal = 0usize;
        let mut skip = 0usize;
        let mut warn = 0usize;
        let mut fail = 0usize;
        let mut action = 0usize;
        let mut not_run = 0usize;
        let mut failed_names = Vec::new();

        for row in &summary.modules {
            let dur = format_duration(row.elapsed_ms / 1000);
            let suffix = if row.detail.is_empty() {
                String::new()
            } else {
                format!("  ({})", row.detail)
            };
            match row.status {
                ModuleStatus::Ok => {
                    ok += 1;
                    let label = if summary.mode == RunMode::Plan {
                        "Planned"
                    } else {
                        "Ready"
                    };
                    let color = if summary.mode == RunMode::Plan {
                        p.cyan
                    } else {
                        p.green
                    };
                    let _ = writeln!(
                        self.writer,
                        "  {color}{label:<13}{} {:<18} {}{dur:>6}{suffix}{}",
                        p.reset,
                        row.module.as_str(),
                        p.dim,
                        p.reset
                    );
                }
                ModuleStatus::Skipped => {
                    skip += 1;
                    if self.opts.verbose {
                        let _ = writeln!(
                            self.writer,
                            "  {}{:<13}{} {:<18} {}{dur:>6}{suffix}{}",
                            p.dim,
                            sym.skip,
                            p.reset,
                            row.module.as_str(),
                            p.dim,
                            p.reset
                        );
                    }
                }
                ModuleStatus::NeedsAction => {
                    action += 1;
                    let _ = writeln!(
                        self.writer,
                        "  {}{:<13}{} {:<18} {}{dur:>6}{suffix}{}",
                        p.yellow,
                        "Needs action",
                        p.reset,
                        row.module.as_str(),
                        p.dim,
                        p.reset
                    );
                }
                ModuleStatus::Warned => {
                    warn += 1;
                    let _ = writeln!(
                        self.writer,
                        "  {}{:<13}{} {:<18} {}{dur:>6}{suffix}{}",
                        p.yellow,
                        "Warnings",
                        p.reset,
                        row.module.as_str(),
                        p.dim,
                        p.reset
                    );
                }
                ModuleStatus::NotRun => {
                    not_run += 1;
                    failed_names.push(row.module.as_str().to_string());
                    let _ = writeln!(
                        self.writer,
                        "  {}{:<13}{} {:<18} {}{dur:>6}{suffix}{}",
                        p.dim,
                        "Not run",
                        p.reset,
                        row.module.as_str(),
                        p.dim,
                        p.reset
                    );
                }
                ModuleStatus::Failed => {
                    fail += 1;
                    failed_names.push(row.module.as_str().to_string());
                    let _ = writeln!(
                        self.writer,
                        "  {}{:<13}{} {:<18} {}{dur:>6}{suffix}{}",
                        p.red,
                        "Failed",
                        p.reset,
                        row.module.as_str(),
                        p.dim,
                        p.reset
                    );
                }
                ModuleStatus::PendingRemoval => {
                    pending_removal += 1;
                    if summary.mode == RunMode::Status {
                        failed_names.push(row.module.as_str().to_string());
                    }
                    let is_purge = row.detail.contains("purge");
                    let (color, label) = if is_purge {
                        (p.red, "Purge")
                    } else {
                        (p.yellow, "Remove")
                    };
                    let _ = writeln!(
                        self.writer,
                        "  {color}{label:<13}{} {:<18} {}{dur:>6}{suffix}{}",
                        p.reset,
                        row.module.as_str(),
                        p.dim,
                        p.reset
                    );
                }
                ModuleStatus::Removed => {
                    removed += 1;
                    let _ = writeln!(
                        self.writer,
                        "  {}{:<13}{} {:<18} {}{dur:>6}{suffix}{}",
                        p.green,
                        "Removed",
                        p.reset,
                        row.module.as_str(),
                        p.dim,
                        p.reset
                    );
                }
            }
        }

        if skip > 0 {
            let _ = writeln!(
                self.writer,
                "  Not selected: {skip} modules (use --list-modules for details)"
            );
        }
        let rule = "-".repeat(60);
        let _ = writeln!(self.writer, "\n{rule}");
        let ready_label = if summary.mode == RunMode::Plan {
            "planned"
        } else {
            "ready"
        };
        let removed_part = if removed > 0 {
            format!("   {}removed{}: {removed}", p.green, p.reset)
        } else {
            String::new()
        };
        let pending_part = if pending_removal > 0 {
            format!("   {}remove{}: {pending_removal}", p.yellow, p.reset)
        } else {
            String::new()
        };
        let _ = writeln!(
            self.writer,
            "  {}{ready_label}{}: {ok}{removed_part}{pending_part}   {}needs action{}: {action}   {}warned{}: {warn}   {}failed{}: {fail}",
            p.green, p.reset, p.yellow, p.reset, p.yellow, p.reset, p.red, p.reset
        );
        let not_run_part = if not_run > 0 {
            format!("   not run: {not_run}")
        } else {
            String::new()
        };
        let _ = writeln!(
            self.writer,
            "  {}skipped: {skip}{not_run_part}   elapsed: {}{}",
            p.dim,
            format_duration(summary.elapsed_ms / 1000),
            p.reset
        );

        let tally = summary.tally;
        if tally.installed + tally.upgraded + tally.removed + tally.current > 0 {
            let tally_removed_part = if tally.removed > 0 {
                format!("   {}removed{}: {}", p.yellow, p.reset, tally.removed)
            } else {
                String::new()
            };
            let _ = writeln!(
                self.writer,
                "  {}installed{}: {}   {}upgraded{}: {}{tally_removed_part}   {}current{}: {}",
                p.bright_green,
                p.reset,
                tally.installed,
                p.bright_cyan,
                p.reset,
                tally.upgraded,
                p.green,
                p.reset,
                tally.current
            );
        }
        if let Some(path) = log_path {
            let _ = writeln!(
                self.writer,
                "  {}Log:{} {}{}{}",
                p.dim,
                p.reset,
                p.cyan,
                path.display(),
                p.reset
            );
        }

        for (kind, heading) in [
            (NoteKind::Action, "Required actions"),
            (NoteKind::Warning, "Warnings"),
            (NoteKind::Session, "Session changes"),
            (NoteKind::Info, "Notes"),
        ] {
            let mut count = 0usize;
            for note in summary.notes.iter().filter(|n| n.kind == kind) {
                if count == 0 {
                    let _ = writeln!(self.writer, "\n{}{heading}{}", p.bold, p.reset);
                }
                count += 1;
                let marker = if kind == NoteKind::Action {
                    format!("{count}.")
                } else {
                    sym.bullet.to_string()
                };
                let _ = writeln!(
                    self.writer,
                    "  {}{marker}{} {}: {}",
                    p.cyan,
                    p.reset,
                    note.module.as_str(),
                    note.message
                );
            }
        }

        let _ = writeln!(self.writer);
        if fail > 0 || not_run > 0 || (summary.mode == RunMode::Status && pending_removal > 0) {
            if summary.mode == RunMode::Status {
                let _ = writeln!(
                    self.writer,
                    "  {}{}{} Some modules did not verify.{}",
                    p.red, p.bold, sym.fail, p.reset
                );
                let _ = writeln!(
                    self.writer,
                    "  Re-provision just those modules\n    {}",
                    retry.format_command("apply", &failed_names)
                );
            } else {
                let _ = writeln!(
                    self.writer,
                    "  {}{}{} Some modules failed.{} Review output above or in the log file.",
                    p.red, p.bold, sym.fail, p.reset
                );
                let _ = writeln!(
                    self.writer,
                    "  Resume failed and unfinished modules\n    {}",
                    retry.format_repair_failed()
                );
                if self.opts.verbose {
                    let _ = writeln!(
                        self.writer,
                        "  Detailed retry\n    {}",
                        retry.format_command("apply", &failed_names)
                    );
                }
                let _ = writeln!(
                    self.writer,
                    "  Check current state\n    {}",
                    retry.format_command("status", &[])
                );
            }
        } else if summary.mode == RunMode::Plan {
            let _ = writeln!(
                self.writer,
                "  {}{} Dry run complete{} — no changes made.",
                p.yellow, sym.info, p.reset
            );
        } else if action > 0 || summary.notes.iter().any(|n| n.kind == NoteKind::Action) {
            let mut action_mods = std::collections::BTreeSet::new();
            for row in &summary.modules {
                if row.status == ModuleStatus::NeedsAction {
                    action_mods.insert(row.module);
                }
            }
            for n in summary.notes.iter().filter(|n| n.kind == NoteKind::Action) {
                action_mods.insert(n.module);
            }
            let action_count = action_mods.len().max(1);
            let word = if action_count == 1 {
                "module"
            } else {
                "modules"
            };
            let _ = writeln!(
                self.writer,
                "  {}{} {completion} finished; action required for {action_count} {word}.{} See Required actions above.",
                p.yellow, sym.warn, p.reset
            );
            let _ = writeln!(
                self.writer,
                "  After completing the actions, verify with: {}",
                retry.format_command("status", &[])
            );
        } else if warn > 0 || summary.notes.iter().any(|n| n.kind == NoteKind::Warning) {
            let _ = writeln!(
                self.writer,
                "  {}{} {completion} completed with warnings.{} See Warnings above.",
                p.yellow, sym.warn, p.reset
            );
            if summary.mode != RunMode::Status {
                let _ = writeln!(
                    self.writer,
                    "  Verify at any time with: {}",
                    retry.format_command("status", &[])
                );
            }
        } else {
            let _ = writeln!(
                self.writer,
                "  {}{} {completion} complete.{}",
                p.green, sym.ok, p.reset
            );
            if summary.mode != RunMode::Status {
                let _ = writeln!(
                    self.writer,
                    "  Verify at any time with: {}",
                    retry.format_command("status", &[])
                );
            }
        }
        let _ = self.writer.flush();
    }
}

impl EventSink for PlainSink {
    fn handle(&mut self, event: &AppEvent) {
        let p = Palette::new(self.opts.use_color);
        let sym = Symbols::new(self.opts.use_unicode);
        match event {
            AppEvent::ModuleStarted {
                module,
                index,
                total,
            } => {
                let _ = writeln!(
                    self.writer,
                    "\n{}{} {}{}  {}[{index}/{total}]{}",
                    p.cyan,
                    sym.arrow,
                    p.bold,
                    module.as_str(),
                    p.dim,
                    p.reset
                );
            }
            AppEvent::Step { message, .. } => {
                let _ = writeln!(
                    self.writer,
                    "{}{} {}{}",
                    p.cyan, sym.arrow, message, p.reset
                );
            }
            AppEvent::Progress { update, .. } => {
                if self.opts.progress != ProgressMode::Off {
                    let pct = update.percent.map(|v| format!(" {v}%")).unwrap_or_default();
                    let _ = writeln!(
                        self.writer,
                        "  {}... {}{pct}{}",
                        p.dim, update.label, p.reset
                    );
                }
            }
            AppEvent::LogLine { level, message, .. } => {
                if *level == LogLevel::Debug && !self.opts.verbose {
                    return;
                }
                let (color, symbol) = match level {
                    LogLevel::Debug => (p.dim, sym.info),
                    LogLevel::Info => (p.blue, sym.info),
                    LogLevel::Ok => (p.green, sym.ok),
                    LogLevel::Skip => (p.dim, sym.skip),
                    LogLevel::Warn => (p.yellow, sym.warn),
                    LogLevel::Fail => (p.red, sym.fail),
                    LogLevel::Step => (p.cyan, sym.arrow),
                    LogLevel::Installed => (p.bright_green, sym.ok),
                    LogLevel::Upgraded => (p.bright_cyan, sym.upgrade),
                    LogLevel::Current => (p.green, sym.current),
                    LogLevel::Removed => (p.yellow, sym.removed),
                };
                let _ = writeln!(self.writer, "  {color}{symbol}{} {message}", p.reset);
            }
            AppEvent::FirewallCountdown {
                seconds_remaining, ..
            } => {
                let _ = writeln!(
                    self.writer,
                    "  {}{} Firewall rollback countdown: {seconds_remaining}s remaining{}",
                    p.yellow, sym.info, p.reset
                );
            }
            AppEvent::ReconcileDiff {
                resource,
                expected,
                observed,
                reason,
                ..
            } => {
                if self.opts.verbose {
                    let _ = writeln!(
                        self.writer,
                        "  {}diff {resource}: {reason} (expected={expected}, observed={observed}){}",
                        p.dim, p.reset
                    );
                }
            }
            AppEvent::ModuleFinished { .. }
            | AppEvent::Note { .. }
            | AppEvent::PhaseChanged { .. }
            | AppEvent::Finished { .. } => {}
        }
        let _ = self.writer.flush();
    }

    fn finish(&mut self) {
        let _ = self.writer.flush();
    }
}

/// Routes all diagnostic events to stderr while reserving stdout strictly for schema v1 JSON.
pub struct JsonStatusSink {
    stdout: Box<dyn Write + Send>,
    stderr: Box<dyn Write + Send>,
}

impl JsonStatusSink {
    pub fn new(stdout: Box<dyn Write + Send>, stderr: Box<dyn Write + Send>) -> Self {
        Self { stdout, stderr }
    }

    pub fn write_status(&mut self, status: &StatusJson) -> Result<(), OutputError> {
        Self::emit_status_json(&mut self.stdout, status)
    }

    pub fn emit_status_json(
        writer: &mut impl Write,
        status: &StatusJson,
    ) -> Result<(), OutputError> {
        let mut encoded = serde_json::to_vec_pretty(status)?;
        encoded.push(b'\n');
        writer
            .write_all(&encoded)
            .map_err(|source| OutputError::Io {
                path: PathBuf::from("<stdout>"),
                source,
            })?;
        writer.flush().map_err(|source| OutputError::Io {
            path: PathBuf::from("<stdout>"),
            source,
        })?;
        Ok(())
    }
}

impl EventSink for JsonStatusSink {
    fn handle(&mut self, event: &AppEvent) {
        if let Some(line) = format_plain_event_line(event, false) {
            let _ = writeln!(self.stderr, "{line}");
            let _ = self.stderr.flush();
        }
    }

    fn finish(&mut self) {
        let _ = self.stderr.flush();
    }
}

fn format_plain_event_line(event: &AppEvent, include_progress: bool) -> Option<String> {
    match event {
        AppEvent::PhaseChanged { phase } => Some(format!("[phase] {phase}")),
        AppEvent::ModuleStarted {
            module,
            index,
            total,
        } => Some(format!("==> {module} [{index}/{total}]")),
        AppEvent::ModuleFinished {
            module,
            outcome,
            detail,
            elapsed_ms,
        } => {
            if detail.is_empty() {
                Some(format!(
                    "[done] {module}: {outcome} ({}s)",
                    elapsed_ms / 1000
                ))
            } else {
                Some(format!(
                    "[done] {module}: {outcome} ({detail}, {}s)",
                    elapsed_ms / 1000
                ))
            }
        }
        AppEvent::Step { module, message } => match module {
            Some(m) => Some(format!("[{m}] ==> {message}")),
            None => Some(format!("==> {message}")),
        },
        AppEvent::Progress { module, update } if include_progress => {
            let pct = update.percent.map(|v| format!(" {v}%")).unwrap_or_default();
            match module {
                Some(m) => Some(format!("[{m}] ... {}{pct}", update.label)),
                None => Some(format!("... {}{pct}", update.label)),
            }
        }
        AppEvent::Progress { .. } => None,
        AppEvent::LogLine {
            module,
            level,
            message,
        } => {
            let lvl = match level {
                LogLevel::Debug => "DEBUG",
                LogLevel::Info => "INFO",
                LogLevel::Ok => "OK",
                LogLevel::Skip => "SKIP",
                LogLevel::Warn => "WARN",
                LogLevel::Fail => "FAIL",
                LogLevel::Step => "STEP",
                LogLevel::Installed => "INSTALLED",
                LogLevel::Upgraded => "UPGRADED",
                LogLevel::Current => "CURRENT",
                LogLevel::Removed => "REMOVED",
            };
            match module {
                Some(m) => Some(format!("[{m}] [{lvl}] {message}")),
                None => Some(format!("[{lvl}] {message}")),
            }
        }
        AppEvent::Note {
            module,
            kind,
            message,
            ..
        } => {
            let k = match kind {
                NoteKind::Action => "ACTION",
                NoteKind::Warning => "WARNING",
                NoteKind::Session => "SESSION",
                NoteKind::Info => "NOTE",
            };
            match module {
                Some(m) => Some(format!("[{m}] [{k}] {message}")),
                None => Some(format!("[{k}] {message}")),
            }
        }
        AppEvent::ReconcileDiff {
            module,
            resource,
            expected,
            observed,
            reason,
        } => Some(format!(
            "[{module}] [DIFF] {resource}: {reason} (expected={expected}, observed={observed})"
        )),
        AppEvent::FirewallCountdown {
            seconds_remaining,
            total_seconds,
        } => Some(format!(
            "[ufw] [INFO] Firewall confirmation countdown: {seconds_remaining}s / {total_seconds}s"
        )),
        AppEvent::Finished { exit_code, summary } => {
            Some(format!("[finished] exit={exit_code}: {summary}"))
        }
    }
}
