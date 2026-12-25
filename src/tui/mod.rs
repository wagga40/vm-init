pub mod layout;
pub mod state;
pub mod theme;
pub mod widgets;

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use crossbeam_channel::{unbounded, Receiver, TryRecvError};
use crossterm::cursor::{Hide, Show};
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::{Frame, Terminal};
use thiserror::Error;

use crate::config::accounts::{resolve_accounts, AccountSelection, TargetAccount};
use crate::config::editor::{open_in_editor, EditorResult};
use crate::config::{Config, ModuleId};
use crate::events::{AppEvent, LogLevel};
use crate::forge::ForgeClient;
use crate::layout::{ConfigOrigin, Layout};
use crate::modules::ModuleFlags;
use crate::orchestrator::{save_setup_config, Orchestrator, RunMode, RunSummary};
use crate::output::{EventSink, LogFileSink};
use crate::runtime::{Cancellation, EnvConfig, RealSystem, Redactor};

use crate::tui::layout::compute_layout;
use crate::tui::state::{AppState, BannerTone, RunPhase, TuiMode, UserAction};
use crate::tui::theme::Theme;
use crate::tui::widgets::{
    activity_log::render_activity_log,
    fill_rect_bg,
    footer::render_footer,
    header::{render_compact_progress, render_header},
    inspector::render_inspector,
    modules_rail::render_modules_rail,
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
}

/// Real terminal operations using `crossterm` raw mode and alternate screen.
pub struct CrosstermTerminalOps;

impl TerminalOps for CrosstermTerminalOps {
    fn enter(&mut self) -> io::Result<()> {
        TERMINAL_RAW_ACTIVE.store(true, Ordering::SeqCst);
        if let Err(err) = enable_raw_mode() {
            TERMINAL_RAW_ACTIVE.store(false, Ordering::SeqCst);
            return Err(err);
        }
        if let Err(err) = crossterm::execute!(io::stdout(), EnterAlternateScreen, Hide) {
            let _ = disable_raw_mode();
            TERMINAL_RAW_ACTIVE.store(false, Ordering::SeqCst);
            return Err(err);
        }
        Ok(())
    }

    fn leave(&mut self) -> io::Result<()> {
        TERMINAL_RAW_ACTIVE.store(false, Ordering::SeqCst);
        restore_crossterm_best_effort()
    }
}

/// Unconditionally attempt to restore cooked mode, show cursor, and leave alternate screen.
pub fn restore_crossterm_best_effort() -> io::Result<()> {
    let r1 = disable_raw_mode();
    let r2 = crossterm::execute!(io::stdout(), Show, LeaveAlternateScreen);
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
    if area.width == 0 || area.height == 0 {
        return;
    }

    fill_rect_bg(frame, area, theme.bg_style());
    let areas = compute_layout(area, state);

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
        render_modules_rail(frame, overlay_area, state, theme, true);
    }
}

pub struct DeferredLogConfig {
    pub explicit_log_file: Option<PathBuf>,
    pub no_log: bool,
    pub protected_paths: Vec<PathBuf>,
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
    pub no_upgrade: bool,
    pub verbose: bool,
    pub run_id: String,
    pub executable: String,
    pub log_sink: Option<LogFileSink>,
    pub deferred_log: Option<DeferredLogConfig>,
    pub update_notice: Option<String>,
}

struct ActiveWorker {
    event_rx: Receiver<AppEvent>,
    result_rx: Receiver<Result<RunSummary, String>>,
    handle: JoinHandle<()>,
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
        .with_env_config(spec.env);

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

/// Run the full-screen `ratatui` TUI event loop with bulletproof terminal cleanup,
/// live orchestrator event streaming, log file forwarding, `$EDITOR` integration,
/// graceful `Ctrl+C` cancellation, and `VM_INIT_PROMPT_TIMEOUT` idle timeout.
pub fn run_tui(initial_mode: TuiMode, mut ctx: TuiLaunchContext) -> Result<i32, TuiError> {
    // Install panic restoration hook BEFORE entering raw mode or alternate screen.
    install_terminal_panic_hook();

    let mut guard = TerminalGuard::enter(CrosstermTerminalOps)?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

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
    );

    if let Some(ref notice) = ctx.update_notice {
        state.push_system_log(None, LogLevel::Info, notice);
    }

    let mut worker: Option<ActiveWorker> = None;

    // Auto-start non-Setup modes immediately.
    match initial_mode {
        TuiMode::Setup => {}
        TuiMode::Apply | TuiMode::RepairFailed => {
            worker = start_run_worker(&mut state, &ctx, RunMode::Apply, None, false, false);
        }
        TuiMode::Plan => {
            worker = start_run_worker(&mut state, &ctx, RunMode::Plan, None, false, false);
        }
        TuiMode::Status => {
            worker = start_run_worker(&mut state, &ctx, RunMode::Status, None, false, false);
        }
    }

    let mut last_tick = Instant::now();
    let final_exit_code: i32;

    loop {
        // 1. Drain worker events and forward to both AppState and LogFileSink.
        let mut worker_finished: Option<Result<RunSummary, String>> = None;
        if let Some(ref w) = worker {
            while let Ok(ev) = w.event_rx.try_recv() {
                if let Some(ref mut sink) = ctx.log_sink {
                    sink.handle(&ev);
                }
                state.apply_event(&ev);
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
                    if let Some(ref mut sink) = ctx.log_sink {
                        sink.handle(&ev);
                    }
                    state.apply_event(&ev);
                }
                let _ = w.handle.join();
            }
            if let Some(ref mut sink) = ctx.log_sink {
                sink.finish();
            }
            let was_stopping = state.phase == RunPhase::Stopping || ctx.cancel.is_cancelled();
            match result {
                Ok(summary) => state.apply_summary(&summary),
                Err(msg) => {
                    state.exit_code = 1;
                    state.phase = RunPhase::Failed;
                    state.set_banner(BannerTone::Err, msg.clone());
                    state.push_system_log(None, LogLevel::Fail, &msg);
                }
            }
            if was_stopping {
                final_exit_code = ctx.cancel.exit_code().unwrap_or(130);
                break;
            }
        }

        // 2. Check external OS signals (SIGINT / SIGTERM / SIGHUP).
        if ctx.cancel.is_cancelled() {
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
                final_exit_code = ctx.cancel.exit_code().unwrap_or(130);
                break;
            }
        }

        // 3. Check idle Setup prompt timeout.
        if state.prompt_timed_out {
            final_exit_code = 0;
            break;
        }

        // 4. Draw frame cleanly.
        terminal.draw(|frame| render_ui(frame, &state, &ctx.theme))?;

        // 5. Poll for keyboard/resize events (33ms active / 250ms idle).
        let poll_timeout = state.poll_interval();
        if event::poll(poll_timeout)? {
            match event::read()? {
                Event::Key(key_ev) => {
                    if key_ev.kind == KeyEventKind::Release {
                        continue;
                    }
                    let action = state.handle_key(key_ev);
                    match action {
                        UserAction::None => {}
                        UserAction::Quit(code) => {
                            final_exit_code = code;
                            break;
                        }
                        UserAction::CancelRun => {
                            ctx.cancel.cancel(130);
                        }
                        UserAction::RunPlan => {
                            if worker.is_none() {
                                worker = start_run_worker(
                                    &mut state,
                                    &ctx,
                                    RunMode::Plan,
                                    None,
                                    false,
                                    false,
                                );
                            }
                        }
                        UserAction::SaveAndApply => {
                            if worker.is_none() {
                                match serde_yaml_ng::to_string(&state.config) {
                                    Ok(yaml) => {
                                        match save_setup_config(
                                            &ctx.save_config_path,
                                            &yaml,
                                            &ctx.run_id,
                                        ) {
                                            Ok(()) => {
                                                ctx.config_yaml = yaml;
                                                ctx.config_path =
                                                    Some(ctx.save_config_path.clone());
                                                ctx.config_origin =
                                                    ConfigOrigin::SavedConfiguration;
                                                state.config_path =
                                                    Some(ctx.save_config_path.clone());
                                                state.config_dirty = false;
                                                state.mode = TuiMode::Apply;
                                                ensure_deferred_log_open(&mut ctx, &mut state);
                                                worker = start_run_worker(
                                                    &mut state,
                                                    &ctx,
                                                    RunMode::Apply,
                                                    None,
                                                    false,
                                                    false,
                                                );
                                            }
                                            Err(err) => {
                                                state.set_banner(
                                                    BannerTone::Err,
                                                    format!("Cannot save config: {err}"),
                                                );
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        state.set_banner(
                                            BannerTone::Err,
                                            format!("Cannot serialize config: {err}"),
                                        );
                                    }
                                }
                            }
                        }
                        UserAction::RestoreModule(module) => {
                            if worker.is_none() {
                                worker = start_run_worker(
                                    &mut state,
                                    &ctx,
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
                                worker = start_run_worker(
                                    &mut state,
                                    &ctx,
                                    RunMode::Apply,
                                    Some(failed),
                                    false,
                                    false,
                                );
                            }
                        }
                        UserAction::OpenEditor => {
                            if worker.is_none() {
                                handle_open_editor(
                                    &mut guard,
                                    &mut terminal,
                                    &mut state,
                                    &mut ctx,
                                )?;
                            }
                        }
                    }
                }
                Event::Resize(_, _) => {
                    // Next loop iteration recomputes responsive layout cleanly.
                }
                _ => {}
            }
        }

        // 6. Advance animation & elapsed timers.
        let now = Instant::now();
        let dt = now.saturating_duration_since(last_tick);
        last_tick = now;
        state.tick(dt);
    }

    // Ensure any background worker winds down cleanly before restoring terminal.
    if let Some(w) = worker.take() {
        ctx.cancel.cancel(130);
        let _ = w.handle.join();
    }
    if let Some(ref mut sink) = ctx.log_sink {
        sink.finish();
    }
    drop(terminal);
    drop(guard);

    Ok(final_exit_code)
}

fn start_run_worker(
    state: &mut AppState,
    ctx: &TuiLaunchContext,
    run_mode: RunMode,
    only_override: Option<Vec<ModuleId>>,
    restore_config_override: bool,
    no_upgrade_override: bool,
) -> Option<ActiveWorker> {
    let target_users = match resolve_target_users_for_tui(state, ctx) {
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

    let effective_only = only_override.unwrap_or_else(|| ctx.only.clone());
    let spec = WorkerSpec {
        mode: run_mode,
        layout: ctx.layout.clone(),
        config: state.config.clone(),
        target_users,
        flags: ModuleFlags {
            force: ctx.force,
            no_upgrade: ctx.no_upgrade || no_upgrade_override,
            restore_config: ctx.restore_config || restore_config_override,
            dry_run: run_mode == RunMode::Plan,
            verify: run_mode == RunMode::Status,
            verbose: ctx.verbose,
        },
        only: effective_only,
        skip: ctx.skip.clone(),
        fail_fast: ctx.fail_fast,
        cancel: ctx.cancel.clone(),
        env: ctx.env.clone(),
        run_id: ctx.run_id.clone(),
        config_path: ctx.config_path.clone(),
        config_origin: ctx.config_origin.as_str().to_string(),
        executable: ctx.executable.clone(),
        verbose: ctx.verbose,
    };
    Some(spawn_worker(spec))
}

fn ensure_deferred_log_open(ctx: &mut TuiLaunchContext, state: &mut AppState) {
    if ctx.log_sink.is_some() {
        return;
    }
    let Some(cfg) = ctx.deferred_log.take() else {
        return;
    };
    if cfg.no_log {
        return;
    }
    let redactor = Redactor::from_env();
    let res = match cfg.explicit_log_file {
        Some(ref path) => LogFileSink::create(path, redactor, &cfg.protected_paths),
        None => {
            let default_path = ctx
                .layout
                .log_dir
                .join(format!("vm-init-{}.log", ctx.run_id));
            LogFileSink::create_in_private_dir(&default_path, redactor, &cfg.protected_paths)
        }
    };
    match res {
        Ok(sink) => {
            state.log_path = Some(sink.path().to_path_buf());
            ctx.log_sink = Some(sink);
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
    ctx: &TuiLaunchContext,
) -> Result<Vec<TargetAccount>, String> {
    if ctx.passwd_entries.is_empty() {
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
        &ctx.passwd_entries,
        sudo_user.as_deref(),
        &current_user,
    )
    .map_err(|err| err.to_string())
}

fn handle_open_editor(
    guard: &mut TerminalGuard<CrosstermTerminalOps>,
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    state: &mut AppState,
    ctx: &mut TuiLaunchContext,
) -> Result<(), TuiError> {
    let current_yaml = if state.config_dirty || ctx.config_yaml.is_empty() {
        serde_yaml_ng::to_string(&state.config).map_err(|e| TuiError::Serialize(e.to_string()))?
    } else {
        ctx.config_yaml.clone()
    };

    guard.suspend()?;
    let edit_res = open_in_editor(&ctx.save_config_path, &current_yaml);
    guard.resume()?;
    terminal.clear()?;

    match edit_res {
        Ok(EditorResult::Saved { yaml, config }) => {
            ctx.config_yaml = yaml;
            ctx.config_path = Some(ctx.save_config_path.clone());
            ctx.config_origin = ConfigOrigin::SavedConfiguration;
            state.config_path = Some(ctx.save_config_path.clone());
            state.reload_config(*config);
            state.set_banner(
                BannerTone::Ok,
                format!("Saved and reloaded {}", ctx.save_config_path.display()),
            );
            state.push_system_log(
                None,
                LogLevel::Ok,
                &format!(
                    "Reloaded configuration from {}",
                    ctx.save_config_path.display()
                ),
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
