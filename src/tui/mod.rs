pub mod hit_map;
pub mod layout;
pub mod state;
pub mod theme;
pub mod widgets;

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{unbounded, Receiver, TryRecvError};
use crossterm::cursor::{Hide, Show};
use crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::{Frame, Terminal};
use thiserror::Error;

use crate::config::accounts::{resolve_accounts, AccountSelection, TargetAccount};
use crate::config::editor::{open_in_editor, EditorResult};
use crate::config::{load_and_validate, Config, ModuleId};
use crate::events::{AppEvent, LogLevel};
use crate::forge::ForgeClient;
use crate::inventory::{Inventory, InventoryLoadState};
use crate::layout::{ConfigOrigin, Layout};
use crate::modules::ModuleFlags;
use crate::orchestrator::{save_setup_config, Orchestrator, RunMode, RunSummary};
use crate::output::{detect_unicode, EventSink, LogFileSink};
use crate::reconcile::persist_accepted_drift_baseline;
use crate::runtime::{Cancellation, EnvConfig, FileLock, RealSystem, Redactor, RuntimeError};
use crate::state::StateStore;
use crate::update::install_self_if_standalone;

use crate::tui::hit_map::HitTarget;
use crate::tui::layout::compute_layout;
use crate::tui::state::{
    AppState, BannerTone, DriftResolution, FinishOutcome, ModuleVisualStatus, RunPhase, TuiMode,
    UserAction,
};
use crate::tui::theme::Theme;
use crate::tui::widgets::{
    activity_log::render_activity_log,
    classify_finish_attention, fill_rect_bg,
    footer::render_footer,
    format_mm_ss,
    header::{render_compact_progress, render_header},
    inspector::render_inspector,
    modules_rail::render_modules_rail,
    FinishAttentionKind,
};

static PANIC_HOOK_ONCE: Once = Once::new();
static TERMINAL_RAW_ACTIVE: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Error)]
pub enum TuiError {
    #[error("Terminal I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("Configuration serialization error: {0}")]
    Serialize(String),
}

/// Abstract terminal mode transition operations so RAII cleanup can be verified
/// deterministically in unit tests without touching the real process TTY.
pub trait TerminalOps: Send {
    fn enter(&mut self) -> io::Result<()>;
    fn leave(&mut self) -> io::Result<()>;
    fn set_mouse_capture(&mut self, enabled: bool) -> io::Result<()>;
    fn set_mouse_preference(&mut self, _enabled: bool) {}
}

/// Real terminal operations using `crossterm` raw mode, alternate screen, and optional mouse capture.
pub struct CrosstermTerminalOps {
    mouse_enabled: bool,
}

impl CrosstermTerminalOps {
    pub fn new(mouse_enabled: bool) -> Self {
        Self { mouse_enabled }
    }
}

impl TerminalOps for CrosstermTerminalOps {
    fn enter(&mut self) -> io::Result<()> {
        TERMINAL_RAW_ACTIVE.store(true, Ordering::SeqCst);
        if let Err(err) = enable_raw_mode() {
            TERMINAL_RAW_ACTIVE.store(false, Ordering::SeqCst);
            return Err(err);
        }
        let enter_res = if self.mouse_enabled {
            crossterm::execute!(io::stdout(), EnterAlternateScreen, Hide, EnableMouseCapture)
        } else {
            crossterm::execute!(io::stdout(), EnterAlternateScreen, Hide)
        };
        if let Err(err) = enter_res {
            TERMINAL_RAW_ACTIVE.store(false, Ordering::SeqCst);
            let _ = restore_crossterm_best_effort();
            return Err(err);
        }
        Ok(())
    }

    fn leave(&mut self) -> io::Result<()> {
        TERMINAL_RAW_ACTIVE.store(false, Ordering::SeqCst);
        restore_crossterm_best_effort()
    }

    fn set_mouse_capture(&mut self, enabled: bool) -> io::Result<()> {
        self.mouse_enabled = enabled;
        if enabled {
            crossterm::execute!(io::stdout(), EnableMouseCapture)
        } else {
            crossterm::execute!(io::stdout(), DisableMouseCapture)
        }
    }

    fn set_mouse_preference(&mut self, enabled: bool) {
        self.mouse_enabled = enabled;
    }
}

/// Unconditionally attempt to restore cooked mode, disable mouse capture, leave alternate screen,
/// and show cursor.
pub fn restore_crossterm_best_effort() -> io::Result<()> {
    let r1 = disable_raw_mode();
    let r2 = crossterm::execute!(
        io::stdout(),
        DisableMouseCapture,
        LeaveAlternateScreen,
        Show
    );
    let r3 = io::stdout().flush();
    r1.and(r2).and(r3)
}

/// Install a process-wide panic hook BEFORE entering raw mode / alternate screen.
/// Restores cooked terminal state unconditionally before forwarding to the previous panic hook.
pub fn install_terminal_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if TERMINAL_RAW_ACTIVE.swap(false, Ordering::SeqCst) {
                let _ = restore_crossterm_best_effort();
            }
            prev(info);
        }));
    });
}

/// Guard returned by [`install_scoped_panic_restore_hook`] that deactivates its
/// custom restoration callback when dropped cleanly.
pub struct ScopedPanicRestoreHook {
    active: Arc<AtomicBool>,
}

impl Drop for ScopedPanicRestoreHook {
    fn drop(&mut self) {
        self.active.store(false, Ordering::SeqCst);
    }
}

/// Install a scoped panic hook that invokes `restore_fn` unconditionally if a panic
/// occurs while the returned guard is alive, then forwards to the previous hook.
pub fn install_scoped_panic_restore_hook<F>(restore_fn: F) -> ScopedPanicRestoreHook
where
    F: Fn() + Send + Sync + 'static,
{
    let active = Arc::new(AtomicBool::new(true));
    let active_for_hook = Arc::clone(&active);
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if active_for_hook.swap(false, Ordering::SeqCst) {
            restore_fn();
        }
        prev(info);
    }));
    ScopedPanicRestoreHook { active }
}

/// RAII terminal guard guaranteeing cooked mode & alternate screen cleanup on drop,
/// unwind, and `$EDITOR` suspend/resume transitions.
pub struct TerminalGuard<O: TerminalOps> {
    ops: O,
    active: bool,
}

impl<O: TerminalOps> TerminalGuard<O> {
    pub fn enter(mut ops: O) -> io::Result<Self> {
        ops.enter()?;
        Ok(Self { ops, active: true })
    }

    pub fn suspend(&mut self) -> io::Result<()> {
        if self.active {
            self.active = false;
            self.ops.leave()?;
        }
        Ok(())
    }

    pub fn resume(&mut self) -> io::Result<()> {
        if !self.active {
            self.ops.enter()?;
            self.active = true;
        }
        Ok(())
    }

    pub fn set_mouse_capture(&mut self, enabled: bool) -> io::Result<()> {
        self.ops.set_mouse_preference(enabled);
        if self.active {
            self.ops.set_mouse_capture(enabled)?;
        }
        Ok(())
    }

    pub fn is_active(&self) -> bool {
        self.active
    }
}

impl<O: TerminalOps> Drop for TerminalGuard<O> {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            let _ = self.ops.leave();
        }
    }
}

/// Render the entire Flipped Mission Control frame into a `ratatui::Frame`.
pub fn render_ui(frame: &mut Frame<'_>, state: &AppState, theme: &Theme) {
    let area = frame.area();
    let areas = compute_layout(area, state);
    state.hit_map.borrow_mut().reset(areas.clone());
    if area.width == 0 || area.height == 0 {
        return;
    }

    fill_rect_bg(frame, area, theme.bg_style());

    render_header(frame, areas.header, state, theme);
    if let Some(prog_area) = areas.compact_progress {
        render_compact_progress(frame, prog_area, state, theme);
    }
    render_inspector(frame, areas.inspector, state, theme);
    render_activity_log(frame, areas.activity_log, state, theme);
    if let Some(rail_area) = areas.modules_rail {
        render_modules_rail(frame, rail_area, state, theme, false);
    }
    render_footer(frame, areas.footer, state, areas.tier, theme);

    if let Some(overlay_area) = areas.modules_overlay {
        state
            .hit_map
            .borrow_mut()
            .push(area, HitTarget::DismissOverlay);
        render_modules_rail(frame, overlay_area, state, theme, true);
    }
}

pub struct DeferredLogConfig {
    pub explicit_log_file: Option<PathBuf>,
    pub no_log: bool,
    pub protected_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct DeferredSelfInstall {
    pub exe: PathBuf,
    pub forge_url: String,
    pub repo: String,
    pub version: String,
}

pub struct TuiLaunchContext {
    pub config: Config,
    pub config_yaml: String,
    pub config_path: Option<PathBuf>,
    pub save_config_path: PathBuf,
    pub config_origin: ConfigOrigin,
    pub layout: Layout,
    pub env: EnvConfig,
    pub cancel: Cancellation,
    pub theme: Theme,
    pub os_label: String,
    pub passwd_entries: Vec<TargetAccount>,
    pub selected_users: Vec<String>,
    pub only: Vec<ModuleId>,
    pub skip: Vec<ModuleId>,
    pub fail_fast: bool,
    pub force: bool,
    pub restore_config: bool,
    pub accept_drift: bool,
    pub no_upgrade: bool,
    pub verbose: bool,
    pub purge: bool,
    pub cli_users_explicit: bool,
    pub holds_run_lock: bool,
    pub is_root: bool,
    pub inventory_load_state: InventoryLoadState,
    pub run_id: String,
    pub executable: String,
    pub log_sink: Option<LogFileSink>,
    pub deferred_log: Option<DeferredLogConfig>,
    pub deferred_self_install: Option<DeferredSelfInstall>,
    pub update_notice: Option<String>,
    pub mouse_enabled: bool,
}

/// Validate `state.config` (serializing + schema checking via `load_and_validate`) BEFORE
/// writing to disk. Surfaces errors in `state.banner` and leaves `save_config_path` untouched
/// whenever serialization, validation, or persistence fails.
pub fn commit_setup_config(
    state: &mut AppState,
    save_config_path: &Path,
    run_id: &str,
) -> Option<String> {
    let yaml = match serde_yaml_ng::to_string(&state.config) {
        Ok(yaml) => yaml,
        Err(err) => {
            state.set_banner(BannerTone::Err, format!("Cannot serialize config: {err}"));
            return None;
        }
    };
    if let Err(err) = load_and_validate(&yaml) {
        state.set_banner(BannerTone::Err, format!("Invalid configuration: {err}"));
        return None;
    }
    if let Err(err) = save_setup_config(save_config_path, &yaml, run_id) {
        state.set_banner(BannerTone::Err, format!("Cannot save config: {err}"));
        return None;
    }
    Some(yaml)
}

/// Perform deferred standalone self-installation after setup confirmation.
pub fn run_deferred_self_install(
    deferred: &mut Option<DeferredSelfInstall>,
    layout: &Layout,
    cancel: &Cancellation,
    state: &mut AppState,
) {
    let Some(self_install) = deferred.take() else {
        return;
    };
    if let Err(err) = install_self_if_standalone(
        layout,
        &self_install.exe,
        &self_install.forge_url,
        &self_install.repo,
        &self_install.version,
        cancel,
    ) {
        state.push_system_log(
            None,
            LogLevel::Warn,
            &format!("Self-install skipped ({err}). Continuing apply."),
        );
    }
}

pub struct ActiveWorker {
    pub event_rx: Receiver<AppEvent>,
    pub result_rx: Receiver<Result<RunSummary, String>>,
    pub handle: JoinHandle<()>,
}

#[derive(Clone)]
struct WorkerSpec {
    mode: RunMode,
    layout: Layout,
    config: Config,
    target_users: Vec<TargetAccount>,
    flags: ModuleFlags,
    only: Vec<ModuleId>,
    skip: Vec<ModuleId>,
    fail_fast: bool,
    cancel: Cancellation,
    env: EnvConfig,
    run_id: String,
    config_path: Option<PathBuf>,
    config_origin: String,
    executable: String,
    verbose: bool,
    passwd_entries: Vec<TargetAccount>,
}

fn spawn_worker(spec: WorkerSpec) -> ActiveWorker {
    let (event_tx, event_rx) = unbounded();
    let (result_tx, result_rx) = unbounded();

    let handle = thread::spawn(move || {
        let runner = RealSystem::new(spec.env.clone(), spec.cancel.clone(), Redactor::from_env())
            .with_verbose(spec.verbose)
            .with_events(event_tx.clone());
        let forge = ForgeClient::new(spec.env.clone(), spec.cancel.clone(), Redactor::from_env())
            .with_events(event_tx.clone());

        let mut orch = Orchestrator::new(
            &runner,
            Some(&forge),
            spec.layout,
            spec.config,
            spec.target_users,
            spec.flags,
            spec.only,
            spec.skip,
            spec.fail_fast,
            spec.cancel,
        )
        .with_events(event_tx)
        .with_run_id(spec.run_id)
        .with_config_path(spec.config_path)
        .with_config_origin(spec.config_origin)
        .with_executable(spec.executable)
        .with_env_config(spec.env)
        .with_passwd_entries(spec.passwd_entries);

        let res = match spec.mode {
            RunMode::Apply => orch.run_apply(),
            RunMode::Plan => orch.run_plan(),
            RunMode::Status => orch.run_status(),
        }
        .map_err(|err| err.to_string());

        let _ = result_tx.send(res);
    });

    ActiveWorker {
        event_rx,
        result_rx,
        handle,
    }
}

/// Record the interrupted phase and signal exit code on `state` so the post-exit
/// recap always matches the process exit code even after a worker summary or error.
pub fn finalize_stopping_state(state: &mut AppState, cancel: &Cancellation) -> i32 {
    let code = cancel.exit_code().unwrap_or(130);
    state.phase = RunPhase::Stopping;
    state.exit_code = code;
    code
}

/// Format a concise post-exit shell recap after leaving the alternate screen.
/// Returns `None` when the user exited before running (e.g. quit Setup or idle timeout).
pub fn format_tui_exit_recap(
    state: &AppState,
    use_color: bool,
    use_unicode: bool,
) -> Option<String> {
    let (reset, bold, dim, green, yellow, red, cyan) = if use_color {
        (
            "\x1b[0m", "\x1b[1m", "\x1b[2m", "\x1b[32m", "\x1b[33m", "\x1b[31m", "\x1b[36m",
        )
    } else {
        ("", "", "", "", "", "", "")
    };
    let (ok_sym, warn_sym, fail_sym, dash, sep) = if use_unicode {
        ("✔", "▲", "✘", "—", " · ")
    } else {
        ("[OK]", "[!!]", "[XX]", "-", " | ")
    };

    if state.phase == RunPhase::Stopping {
        let code = if state.exit_code != 0 {
            state.exit_code
        } else {
            130
        };
        let mut lines = vec![format!(
            "{bold}{yellow}{warn_sym}{reset} {bold}vm-init interrupted (exit {code}){reset}"
        )];
        if let Some(ref path) = state.log_path {
            lines.push(format!(
                "  {dim}Log:{reset} {cyan}{}{reset}",
                path.display()
            ));
        }
        return Some(lines.join("\n"));
    }

    if !state.is_finished() {
        return None;
    }

    let (glyph, color, verdict) = match state.finish_outcome() {
        FinishOutcome::Success => (ok_sym, green, "complete"),
        FinishOutcome::Attention => (
            warn_sym,
            yellow,
            match classify_finish_attention(state) {
                FinishAttentionKind::Drift(_) => "complete (drift)",
                FinishAttentionKind::Action => "complete (action required)",
                FinishAttentionKind::Warn => "complete (warnings)",
            },
        ),
        FinishOutcome::Failed => (fail_sym, red, "failed"),
    };
    let mode_label = state.finish_mode_verb().to_ascii_lowercase();
    let elapsed = format_mm_ss(state.run_elapsed);

    let mut ready = 0usize;
    let mut removed = 0usize;
    let mut warned = 0usize;
    let mut actions = 0usize;
    let mut failed = 0usize;
    let mut not_run = 0usize;
    for m in &state.modules {
        match m.status {
            ModuleVisualStatus::Ok => ready += 1,
            ModuleVisualStatus::Removed => removed += 1,
            ModuleVisualStatus::Warned | ModuleVisualStatus::Drift => warned += 1,
            ModuleVisualStatus::NeedsAction | ModuleVisualStatus::PendingRemoval => actions += 1,
            ModuleVisualStatus::Failed => failed += 1,
            ModuleVisualStatus::NotRun | ModuleVisualStatus::Blocked => not_run += 1,
            _ => {}
        }
    }

    let counts = if state.mode == TuiMode::Plan {
        let mut parts = vec![format!("{ready} planned")];
        if removed > 0 {
            parts.push(format!("{removed} removed"));
        }
        if warned > 0 {
            parts.push(format!("{warned} warn"));
        }
        if actions > 0 {
            parts.push(format!("{actions} action"));
        }
        if failed > 0 {
            parts.push(format!("{failed} failed"));
        }
        parts.join(sep)
    } else {
        let mut parts = vec![format!("{ready} ready")];
        if removed > 0 {
            parts.push(format!("{removed} removed"));
        }
        parts.push(format!("{warned} warn"));
        parts.push(format!("{actions} action"));
        parts.push(format!("{failed} failed"));
        if not_run > 0 {
            parts.push(format!("{not_run} not run"));
        }
        parts.join(sep)
    };

    let mut lines = vec![format!(
        "{bold}{color}{glyph}{reset} {bold}vm-init {mode_label} {verdict}{reset} ({elapsed}) {dash} {counts}"
    )];
    if let Some(ref path) = state.log_path {
        lines.push(format!(
            "  {dim}Log:{reset} {cyan}{}{reset}",
            path.display()
        ));
    }
    if state.firewall_countdown.is_some() {
        lines.push(format!(
            "  {yellow}Action:{reset} sudo vm-init confirm-firewall"
        ));
    } else if !state.failed_modules.is_empty() && !state.mode.is_readonly() {
        lines.push(format!("  {red}Retry:{reset}  sudo vm-init repair failed"));
    } else if state.mode.is_readonly() {
        lines.push(format!(
            "  {cyan}Apply:{reset}  {}",
            state.format_apply_hint()
        ));
    }

    Some(lines.join("\n"))
}

/// Run the full-screen `ratatui` TUI event loop with bulletproof terminal cleanup,
/// live orchestrator event streaming, log file forwarding, `$EDITOR` integration,
/// graceful `Ctrl+C` cancellation, and `VM_INIT_PROMPT_TIMEOUT` idle timeout.
pub fn run_tui(initial_mode: TuiMode, mut ctx: TuiLaunchContext) -> Result<i32, TuiError> {
    // Install panic restoration hook BEFORE entering raw mode or alternate screen.
    install_terminal_panic_hook();

    let mut guard = TerminalGuard::enter(CrosstermTerminalOps::new(ctx.mouse_enabled))?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    let log_path = ctx.log_sink.as_ref().map(|s| s.path().to_path_buf());
    let mut state = AppState::new(
        initial_mode,
        ctx.config.clone(),
        ctx.os_label.clone(),
        ctx.passwd_entries.clone(),
        ctx.selected_users.clone(),
        ctx.only.clone(),
        ctx.skip.clone(),
        log_path,
        ctx.config_path.clone(),
        ctx.executable.clone(),
        Some(ctx.env.prompt_timeout),
        Redactor::from_env(),
    )
    .with_inventory(ctx.inventory_load_state.clone())
    .with_purge(ctx.purge)
    .with_mouse_enabled(ctx.mouse_enabled)
    .with_is_root(ctx.is_root);

    if let Some(ref notice) = ctx.update_notice {
        state.push_system_log(None, LogLevel::Info, notice);
    }

    let mut worker: Option<ActiveWorker> = None;

    let loop_result = run_with_worker_cleanup(
        &mut worker,
        &ctx.cancel,
        &mut ctx.log_sink,
        |w, log_sink| {
            run_tui_event_loop(
                initial_mode,
                &mut guard,
                &mut terminal,
                &mut state,
                &mut ctx.config_yaml,
                &mut ctx.config_path,
                &mut ctx.config_origin,
                &ctx.save_config_path,
                &ctx.layout,
                &ctx.env,
                &ctx.cancel,
                &ctx.theme,
                &ctx.passwd_entries,
                &ctx.only,
                &ctx.skip,
                ctx.fail_fast,
                ctx.force,
                ctx.restore_config,
                ctx.accept_drift,
                ctx.no_upgrade,
                ctx.verbose,
                ctx.purge,
                ctx.cli_users_explicit,
                ctx.holds_run_lock,
                &ctx.run_id,
                &ctx.executable,
                log_sink,
                &mut ctx.deferred_log,
                &mut ctx.deferred_self_install,
                w,
            )
        },
    );

    drop(terminal);
    drop(guard);

    if loop_result.is_ok() {
        if let Some(recap) = format_tui_exit_recap(&state, !ctx.theme.is_no_color, detect_unicode())
        {
            let mut stdout = io::stdout();
            let _ = writeln!(stdout, "{recap}");
            let _ = stdout.flush();
        }
    }

    loop_result
}

/// Execute `body` and unconditionally cancel/join any active worker, drain trailing
/// worker events into `log_sink`, and call `log_sink.finish()` on BOTH `Ok` and `Err`.
pub fn run_with_worker_cleanup<T, E, F>(
    worker: &mut Option<ActiveWorker>,
    cancel: &Cancellation,
    log_sink: &mut Option<LogFileSink>,
    body: F,
) -> Result<T, E>
where
    F: FnOnce(&mut Option<ActiveWorker>, &mut Option<LogFileSink>) -> Result<T, E>,
{
    let result = body(worker, log_sink);
    if let Some(w) = worker.take() {
        cancel.cancel(130);
        let _ = w.handle.join();
        while let Ok(ev) = w.event_rx.try_recv() {
            if let Some(sink) = log_sink.as_mut() {
                sink.handle(&ev);
            }
        }
    }
    if let Some(sink) = log_sink.as_mut() {
        sink.finish();
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn run_tui_event_loop(
    initial_mode: TuiMode,
    guard: &mut TerminalGuard<CrosstermTerminalOps>,
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    state: &mut AppState,
    config_yaml: &mut String,
    config_path: &mut Option<PathBuf>,
    config_origin: &mut ConfigOrigin,
    save_config_path: &Path,
    layout: &Layout,
    env: &EnvConfig,
    cancel: &Cancellation,
    theme: &Theme,
    passwd_entries: &[TargetAccount],
    only: &[ModuleId],
    skip: &[ModuleId],
    fail_fast: bool,
    force: bool,
    restore_config: bool,
    accept_drift: bool,
    no_upgrade: bool,
    verbose: bool,
    purge: bool,
    cli_users_explicit: bool,
    holds_run_lock: bool,
    run_id: &str,
    executable: &str,
    log_sink: &mut Option<LogFileSink>,
    deferred_log: &mut Option<DeferredLogConfig>,
    deferred_self_install: &mut Option<DeferredSelfInstall>,
    worker: &mut Option<ActiveWorker>,
) -> Result<i32, TuiError> {
    terminal.clear()?;

    // Auto-start non-Setup modes immediately.
    let spawn_ctx = WorkerLaunchRef {
        layout,
        env,
        cancel,
        passwd_entries,
        only,
        skip,
        fail_fast,
        force,
        restore_config,
        accept_drift,
        no_upgrade,
        verbose,
        purge,
        cli_users_explicit,
        holds_run_lock,
        run_id,
        executable,
    };

    let mut last_worker_mode: Option<RunMode> = None;

    match initial_mode {
        TuiMode::Setup => {}
        TuiMode::Apply | TuiMode::RepairFailed => {
            last_worker_mode = Some(RunMode::Apply);
            *worker = start_run_worker(
                state,
                &spawn_ctx,
                config_path.as_ref(),
                *config_origin,
                RunMode::Apply,
                None,
                false,
                false,
            );
        }
        TuiMode::Plan => {
            last_worker_mode = Some(RunMode::Plan);
            *worker = start_run_worker(
                state,
                &spawn_ctx,
                config_path.as_ref(),
                *config_origin,
                RunMode::Plan,
                None,
                false,
                false,
            );
        }
        TuiMode::Status => {
            last_worker_mode = Some(RunMode::Status);
            *worker = start_run_worker(
                state,
                &spawn_ctx,
                config_path.as_ref(),
                *config_origin,
                RunMode::Status,
                None,
                false,
                false,
            );
        }
    }

    let mut last_tick = Instant::now();
    let mut last_fw_sync = Instant::now();

    loop {
        // 1. Drain worker events and forward to both AppState and LogFileSink.
        let mut worker_finished: Option<Result<RunSummary, String>> = None;
        if let Some(ref w) = *worker {
            while let Ok(ev) = w.event_rx.try_recv() {
                if let Some(sink) = log_sink.as_mut() {
                    sink.handle(&ev);
                }
                let is_fw_event = matches!(ev, AppEvent::FirewallCountdown { .. });
                state.apply_event(&ev);
                if is_fw_event {
                    state.sync_firewall_state_from_dir(&layout.state_dir, run_id);
                    last_fw_sync = Instant::now();
                }
            }
            match w.result_rx.try_recv() {
                Ok(res) => worker_finished = Some(res),
                Err(TryRecvError::Disconnected) => {
                    worker_finished = Some(Err("Worker exited unexpectedly".to_string()));
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        if let Some(result) = worker_finished {
            if let Some(w) = worker.take() {
                while let Ok(ev) = w.event_rx.try_recv() {
                    if let Some(sink) = log_sink.as_mut() {
                        sink.handle(&ev);
                    }
                    state.apply_event(&ev);
                }
                let _ = w.handle.join();
            }
            if let Some(sink) = log_sink.as_mut() {
                sink.finish();
            }
            let was_stopping = state.phase == RunPhase::Stopping || cancel.is_cancelled();
            let was_apply = last_worker_mode.take() == Some(RunMode::Apply);
            match result {
                Ok(summary) => state.apply_summary(&summary),
                Err(msg) => state.apply_worker_error(&msg),
            }
            if was_apply {
                let state_store = StateStore::open(layout.state_file.clone());
                let reloaded = Inventory::load_or_bootstrap(
                    &layout.state_dir,
                    &state_store,
                    None,
                    passwd_entries,
                    None,
                )
                .map_or_else(
                    |err| InventoryLoadState::Unreadable(err.to_string()),
                    InventoryLoadState::Loaded,
                );
                state.set_inventory(reloaded);
            }
            if state.firewall_countdown.is_some() {
                state.sync_firewall_state_from_dir(&layout.state_dir, run_id);
                last_fw_sync = Instant::now();
            }
            if was_stopping {
                return Ok(finalize_stopping_state(state, cancel));
            }
        }

        // 2. Check external OS signals (SIGINT / SIGTERM / SIGHUP).
        if cancel.is_cancelled() {
            if worker.is_some() {
                if state.phase != RunPhase::Stopping {
                    state.phase = RunPhase::Stopping;
                    state.push_system_log(
                        None,
                        LogLevel::Warn,
                        "Stopping — cleaning up active work…",
                    );
                }
            } else {
                return Ok(finalize_stopping_state(state, cancel));
            }
        }

        // 3. Check idle Setup prompt timeout.
        if state.prompt_timed_out {
            return Ok(0);
        }

        // 4. Draw frame cleanly.
        terminal.draw(|frame| render_ui(frame, state, theme))?;

        // 5. Poll for keyboard/mouse/resize events (33ms active / 250ms idle).
        let poll_timeout = state.poll_interval();
        if event::poll(poll_timeout)? {
            let action = match event::read()? {
                Event::Key(key_ev) if key_ev.kind != KeyEventKind::Release => {
                    state.handle_key(key_ev)
                }
                Event::Mouse(mouse_ev) => state.handle_mouse(mouse_ev),
                Event::Resize(_, _) => {
                    // Next loop iteration recomputes responsive layout cleanly.
                    UserAction::None
                }
                _ => UserAction::None,
            };
            if let Some(code) = dispatch_user_action(
                action,
                guard,
                terminal,
                state,
                config_yaml,
                config_path,
                config_origin,
                save_config_path,
                &spawn_ctx,
                run_id,
                log_sink,
                deferred_log,
                deferred_self_install,
                worker,
                &mut last_worker_mode,
                &mut last_tick,
            )? {
                return Ok(code);
            }
        }

        // 6. Advance animation & elapsed timers and poll pending firewall confirmation.
        let now = Instant::now();
        let dt = now.saturating_duration_since(last_tick);
        last_tick = now;
        state.tick(dt);
        if state.firewall_countdown.is_some()
            && now.saturating_duration_since(last_fw_sync) >= Duration::from_millis(500)
        {
            state.sync_firewall_state_from_dir(&layout.state_dir, run_id);
            last_fw_sync = now;
        }
    }
}

/// Persist accepted drift baseline(s) using the exact inspected `(expected, observed)`
/// snapshot stored in `state.drifts`. Acquires `run.lock` only when `!holds_run_lock`
/// (root `status` TUI) to avoid self-deadlocking under an active `apply` run lock.
///
/// Returns `Some(RunMode::Apply)` or `Some(RunMode::Status)` once all acceptable drifts
/// on `module` have been persisted so the event loop can spawn a single-module re-run.
pub fn execute_accept_drift_action(
    state: &mut AppState,
    layout: &Layout,
    run_id: &str,
    holds_run_lock: bool,
    log_sink: &mut Option<LogFileSink>,
    module: ModuleId,
    target_key: Option<&str>,
) -> Option<RunMode> {
    if !state.can_accept_drift() {
        return None;
    }

    let targets: Vec<(String, String, String, String)> = state
        .drifts
        .iter()
        .filter(|d| {
            d.module == module
                && target_key.is_none_or(|k| d.key == k)
                && d.acceptable
                && d.resolution != DriftResolution::AcceptedPersisted
        })
        .map(|d| {
            (
                d.key.clone(),
                d.resource.clone(),
                d.raw_expected.clone(),
                d.raw_observed.clone(),
            )
        })
        .collect();
    if targets.is_empty() {
        return None;
    }

    let run_lock = if !holds_run_lock {
        if let Err(err) = ensure_private_dir(&layout.state_dir) {
            let msg = format!("Cannot prepare state directory for run.lock: {err}");
            state.set_banner(BannerTone::Err, msg.clone());
            state.push_system_log(Some(module), LogLevel::Fail, &msg);
            return None;
        }
        match FileLock::try_acquire(&layout.state_dir.join("run.lock")) {
            Ok(lock) => Some(lock),
            Err(RuntimeError::LockBusy(_)) => {
                let msg =
                    "Another vm-init run is active (run.lock busy) — try again when it finishes";
                state.set_banner(BannerTone::Err, msg);
                state.push_system_log(Some(module), LogLevel::Fail, msg);
                return None;
            }
            Err(err) => {
                let msg = format!("Cannot acquire run.lock: {err}");
                state.set_banner(BannerTone::Err, msg.clone());
                state.push_system_log(Some(module), LogLevel::Fail, &msg);
                return None;
            }
        }
    } else {
        None
    };

    let mut persisted: Vec<(String, String)> = Vec::with_capacity(targets.len());
    let mut persist_err: Option<String> = None;
    for (key, resource, expected, observed) in targets {
        match persist_accepted_drift_baseline(&layout.state_dir, run_id, &key, &expected, &observed)
        {
            Ok(()) => persisted.push((key, resource)),
            Err(err) => {
                persist_err = Some(format!(
                    "Failed to save accepted drift for {resource}: {err}"
                ));
                break;
            }
        }
    }

    // Drop lock immediately after disk writes complete.
    drop(run_lock);

    for (key, resource) in &persisted {
        state.mark_drift_accepted(module, key);
        let msg = format!("{resource}: drift accepted and saved to baseline");
        state.push_system_log(Some(module), LogLevel::Ok, &msg);
        if let Some(sink) = log_sink.as_mut() {
            sink.handle(&AppEvent::LogLine {
                module: Some(module),
                level: LogLevel::Ok,
                message: msg,
            });
        }
    }

    if let Some(err_msg) = persist_err {
        state.set_banner(BannerTone::Err, err_msg.clone());
        state.push_system_log(Some(module), LogLevel::Fail, &err_msg);
        return None;
    }

    if persisted.len() == 1 {
        state.set_banner(
            BannerTone::Ok,
            format!(
                "Accepted drift on {} and saved to baseline.",
                persisted[0].1
            ),
        );
    } else {
        state.set_banner(
            BannerTone::Ok,
            format!(
                "Accepted {} drift(s) on {} and saved to baseline.",
                persisted.len(),
                module.as_str()
            ),
        );
    }

    if !state.has_unresolved_acceptable_drifts(module) {
        return match state.mode {
            TuiMode::Apply | TuiMode::RepairFailed => Some(RunMode::Apply),
            TuiMode::Status if state.is_root => Some(RunMode::Status),
            _ => None,
        };
    }
    None
}

fn ensure_private_dir(path: &Path) -> io::Result<()> {
    if !path.exists() {
        fs::create_dir_all(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn dispatch_user_action(
    action: UserAction,
    guard: &mut TerminalGuard<CrosstermTerminalOps>,
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    state: &mut AppState,
    config_yaml: &mut String,
    config_path: &mut Option<PathBuf>,
    config_origin: &mut ConfigOrigin,
    save_config_path: &Path,
    spawn_ctx: &WorkerLaunchRef<'_>,
    run_id: &str,
    log_sink: &mut Option<LogFileSink>,
    deferred_log: &mut Option<DeferredLogConfig>,
    deferred_self_install: &mut Option<DeferredSelfInstall>,
    worker: &mut Option<ActiveWorker>,
    last_worker_mode: &mut Option<RunMode>,
    last_tick: &mut Instant,
) -> Result<Option<i32>, TuiError> {
    match action {
        UserAction::None => {}
        UserAction::AcceptDrift { module, key } => {
            if worker.is_none() {
                if let Some(next_mode) = execute_accept_drift_action(
                    state,
                    spawn_ctx.layout,
                    run_id,
                    spawn_ctx.holds_run_lock,
                    log_sink,
                    module,
                    Some(&key),
                ) {
                    *last_worker_mode = Some(next_mode);
                    *worker = start_run_worker(
                        state,
                        spawn_ctx,
                        config_path.as_ref(),
                        *config_origin,
                        next_mode,
                        Some(vec![module]),
                        false,
                        next_mode == RunMode::Apply,
                    );
                }
            }
        }
        UserAction::AcceptModuleDrifts(module) => {
            if worker.is_none() {
                if let Some(next_mode) = execute_accept_drift_action(
                    state,
                    spawn_ctx.layout,
                    run_id,
                    spawn_ctx.holds_run_lock,
                    log_sink,
                    module,
                    None,
                ) {
                    *last_worker_mode = Some(next_mode);
                    *worker = start_run_worker(
                        state,
                        spawn_ctx,
                        config_path.as_ref(),
                        *config_origin,
                        next_mode,
                        Some(vec![module]),
                        false,
                        next_mode == RunMode::Apply,
                    );
                }
            }
        }
        UserAction::SetMouseCapture(enabled) => {
            guard.set_mouse_capture(enabled)?;
        }
        UserAction::Quit(code) => {
            return Ok(Some(code));
        }
        UserAction::CancelRun => {
            spawn_ctx.cancel.cancel(130);
        }
        UserAction::RunPlan => {
            if worker.is_none() {
                *last_worker_mode = Some(RunMode::Plan);
                *worker = start_run_worker(
                    state,
                    spawn_ctx,
                    config_path.as_ref(),
                    *config_origin,
                    RunMode::Plan,
                    None,
                    false,
                    false,
                );
            }
        }
        UserAction::SaveAndApply => {
            if worker.is_none() {
                if let Some(yaml) = commit_setup_config(state, save_config_path, run_id) {
                    *config_yaml = yaml;
                    *config_path = Some(save_config_path.to_path_buf());
                    *config_origin = ConfigOrigin::SavedConfiguration;
                    state.config_path = Some(save_config_path.to_path_buf());
                    state.config_dirty = false;
                    state.mode = TuiMode::Apply;
                    run_deferred_self_install(
                        deferred_self_install,
                        spawn_ctx.layout,
                        spawn_ctx.cancel,
                        state,
                    );
                    ensure_deferred_log_open(
                        spawn_ctx.layout,
                        run_id,
                        log_sink,
                        deferred_log,
                        state,
                    );
                    *last_worker_mode = Some(RunMode::Apply);
                    *worker = start_run_worker(
                        state,
                        spawn_ctx,
                        config_path.as_ref(),
                        *config_origin,
                        RunMode::Apply,
                        None,
                        false,
                        false,
                    );
                }
            }
        }
        UserAction::RestoreModule(module) => {
            if worker.is_none() {
                *last_worker_mode = Some(RunMode::Apply);
                *worker = start_run_worker(
                    state,
                    spawn_ctx,
                    config_path.as_ref(),
                    *config_origin,
                    RunMode::Apply,
                    Some(vec![module]),
                    true,
                    true,
                );
            }
        }
        UserAction::RepairFailed => {
            if worker.is_none() && !state.failed_modules.is_empty() {
                let failed = state.failed_modules.clone();
                *last_worker_mode = Some(RunMode::Apply);
                *worker = start_run_worker(
                    state,
                    spawn_ctx,
                    config_path.as_ref(),
                    *config_origin,
                    RunMode::Apply,
                    Some(failed),
                    false,
                    false,
                );
            }
        }
        UserAction::OpenEditor => {
            if worker.is_none() {
                let edit_res = handle_open_editor(
                    guard,
                    terminal,
                    state,
                    config_yaml,
                    config_path,
                    config_origin,
                    save_config_path,
                );
                // Reset tick & idle clocks unconditionally so time spent in
                // `$EDITOR` never counts toward `VM_INIT_PROMPT_TIMEOUT`.
                *last_tick = Instant::now();
                state.reset_idle_timer();
                edit_res?;
            }
        }
    }
    Ok(None)
}

struct WorkerLaunchRef<'a> {
    layout: &'a Layout,
    env: &'a EnvConfig,
    cancel: &'a Cancellation,
    passwd_entries: &'a [TargetAccount],
    only: &'a [ModuleId],
    skip: &'a [ModuleId],
    fail_fast: bool,
    force: bool,
    restore_config: bool,
    accept_drift: bool,
    no_upgrade: bool,
    verbose: bool,
    purge: bool,
    cli_users_explicit: bool,
    holds_run_lock: bool,
    run_id: &'a str,
    executable: &'a str,
}

#[allow(clippy::too_many_arguments)]
fn start_run_worker(
    state: &mut AppState,
    ctx: &WorkerLaunchRef<'_>,
    config_path: Option<&PathBuf>,
    config_origin: ConfigOrigin,
    run_mode: RunMode,
    only_override: Option<Vec<ModuleId>>,
    restore_config_override: bool,
    no_upgrade_override: bool,
) -> Option<ActiveWorker> {
    let target_users = match resolve_target_users_for_tui(state, ctx, only_override.as_deref()) {
        Ok(users) => users,
        Err(msg) => {
            state.set_banner(BannerTone::Err, msg);
            return None;
        }
    };

    let run_phase = match run_mode {
        RunMode::Plan => RunPhase::Planning,
        RunMode::Status => RunPhase::Verifying,
        RunMode::Apply => RunPhase::Applying,
    };
    state.prepare_for_run(run_phase, only_override.as_deref());

    let effective_only = only_override.unwrap_or_else(|| ctx.only.to_vec());
    let spec = WorkerSpec {
        mode: run_mode,
        layout: ctx.layout.clone(),
        config: state.config.clone(),
        target_users,
        flags: ModuleFlags {
            force: ctx.force,
            no_upgrade: ctx.no_upgrade || no_upgrade_override,
            restore_config: ctx.restore_config || restore_config_override,
            accept_drift: ctx.accept_drift && !restore_config_override,
            dry_run: run_mode == RunMode::Plan,
            verify: run_mode == RunMode::Status,
            verbose: ctx.verbose,
            purge: ctx.purge,
            cli_users_explicit: ctx.cli_users_explicit,
        },
        only: effective_only,
        skip: ctx.skip.to_vec(),
        fail_fast: ctx.fail_fast,
        cancel: ctx.cancel.clone(),
        env: ctx.env.clone(),
        run_id: ctx.run_id.to_string(),
        config_path: config_path.cloned(),
        config_origin: config_origin.as_str().to_string(),
        executable: ctx.executable.to_string(),
        verbose: ctx.verbose,
        passwd_entries: ctx.passwd_entries.to_vec(),
    };
    Some(spawn_worker(spec))
}

fn ensure_deferred_log_open(
    layout: &Layout,
    run_id: &str,
    log_sink: &mut Option<LogFileSink>,
    deferred_log: &mut Option<DeferredLogConfig>,
    state: &mut AppState,
) {
    if log_sink.is_some() {
        return;
    }
    let Some(cfg) = deferred_log.take() else {
        return;
    };
    if cfg.no_log {
        return;
    }
    let redactor = Redactor::from_env();
    let res = match cfg.explicit_log_file {
        Some(ref path) => LogFileSink::create(path, redactor, &cfg.protected_paths),
        None => {
            let default_path = layout.log_dir.join(format!("vm-init-{run_id}.log"));
            LogFileSink::create_in_private_dir(&default_path, redactor, &cfg.protected_paths)
        }
    };
    match res {
        Ok(sink) => {
            state.log_path = Some(sink.path().to_path_buf());
            *log_sink = Some(sink);
        }
        Err(err) => {
            state.push_system_log(
                None,
                LogLevel::Warn,
                &format!("Cannot open log file ({err}). Continuing without a log."),
            );
        }
    }
}

fn resolve_target_users_for_tui(
    state: &AppState,
    ctx: &WorkerLaunchRef<'_>,
    only_override: Option<&[ModuleId]>,
) -> Result<Vec<TargetAccount>, String> {
    let effective_only = only_override.unwrap_or(ctx.only);
    let is_excluded = |id: ModuleId| {
        (!effective_only.is_empty() && !effective_only.contains(&id)) || ctx.skip.contains(&id)
    };
    let needs_users = state.mode == TuiMode::Setup
        || !state.selected_users.is_empty()
        || !state.config.users.is_empty()
        || (!is_excluded(ModuleId::Shell)
            && (state.config.shell.enabled || state.inventory.is_module_managed(ModuleId::Shell)))
        || (!is_excluded(ModuleId::Docker)
            && (state.config.docker.enabled
                || state.inventory.is_module_managed(ModuleId::Docker)));
    if !needs_users || ctx.passwd_entries.is_empty() {
        return Ok(Vec::new());
    }
    let sudo_user = std::env::var("SUDO_USER").ok();
    let current_user = std::env::var("USER").unwrap_or_else(|_| "root".to_string());
    resolve_accounts(
        &AccountSelection {
            all_users: false,
            cli_users: state.selected_users.clone(),
            config_users: state.config.users.clone(),
        },
        ctx.passwd_entries,
        sudo_user.as_deref(),
        &current_user,
    )
    .map_err(|err| err.to_string())
}

fn handle_open_editor(
    guard: &mut TerminalGuard<CrosstermTerminalOps>,
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    state: &mut AppState,
    config_yaml: &mut String,
    config_path: &mut Option<PathBuf>,
    config_origin: &mut ConfigOrigin,
    save_config_path: &Path,
) -> Result<(), TuiError> {
    let current_yaml = if state.config_dirty || config_yaml.is_empty() {
        serde_yaml_ng::to_string(&state.config).map_err(|e| TuiError::Serialize(e.to_string()))?
    } else {
        config_yaml.clone()
    };

    guard.suspend()?;
    let edit_res = open_in_editor(save_config_path, &current_yaml);
    guard.resume()?;
    terminal.clear()?;

    match edit_res {
        Ok(EditorResult::Saved { yaml, config }) => {
            *config_yaml = yaml;
            *config_path = Some(save_config_path.to_path_buf());
            *config_origin = ConfigOrigin::SavedConfiguration;
            state.config_path = Some(save_config_path.to_path_buf());
            state.reload_config(*config);
            state.set_banner(
                BannerTone::Ok,
                format!("Saved and reloaded {}", save_config_path.display()),
            );
            state.push_system_log(
                None,
                LogLevel::Ok,
                &format!("Reloaded configuration from {}", save_config_path.display()),
            );
        }
        Ok(EditorResult::Unchanged) => {
            state.set_banner(BannerTone::Info, "Editor closed without changes.");
        }
        Ok(EditorResult::ValidationFailed { error, .. }) => {
            let msg = format!("YAML validation failed (previous config kept): {error}");
            state.set_banner(BannerTone::Err, msg.clone());
            state.push_system_log(None, LogLevel::Fail, &msg);
        }
        Err(err) => {
            let msg = format!("Editor failed: {err}");
            state.set_banner(BannerTone::Err, msg.clone());
            state.push_system_log(None, LogLevel::Fail, &msg);
        }
    }
    Ok(())
}
