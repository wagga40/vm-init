use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::unbounded;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::Terminal;
use tempfile::TempDir;

use vm_init::cli::ThemeChoice;
use vm_init::config::accounts::TargetAccount;
use vm_init::config::{default_yaml, load_and_validate, Config, ModuleId};
use vm_init::events::{AppEvent, LogLevel, NoteKind, ProgressUpdate};
use vm_init::inventory::{Inventory, InventoryLoadState};
use vm_init::layout::Layout;
use vm_init::modules::{NoteRecord, ToolTally};
use vm_init::orchestrator::{ModuleRunRecord, RunMode, RunSummary};
use vm_init::output::LogFileSink;
use vm_init::reconcile::report::{ModuleStatus, StatusJson};
use vm_init::reconcile::{
    Baseline, DiffHunk, DiffLine, DriftDetails, DriftField, DriftFileDiff, ReconcileAction,
    ReconcileOptions, Reconciler,
};
use vm_init::runtime::{Cancellation, FileLock, Redactor};
use vm_init::tui::hit_map::{HitMap, HitTarget, KeyAction};
use vm_init::tui::layout::{compute_layout, LayoutTier, UiAreas};
use vm_init::tui::state::{
    AppState, BannerTone, CollapseState, DriftResolution, FinishOutcome, FocusPane,
    ModuleVisualStatus, RunPhase, TuiMode, UserAction, DOUBLE_CLICK_WINDOW, FINISH_ANIM_DURATION,
    SETUP_PLAN_ANIM_DURATION,
};
use vm_init::tui::theme::{Theme, ThemeId};
use vm_init::tui::{
    commit_setup_config, execute_accept_drift_action, finalize_stopping_state,
    format_tui_exit_recap, install_scoped_panic_restore_hook, render_ui, run_deferred_self_install,
    run_with_worker_cleanup, ActiveWorker, DeferredSelfInstall, TerminalGuard, TerminalOps,
};

fn sample_config() -> Config {
    load_and_validate(default_yaml()).expect("embedded default YAML must parse")
}

fn sample_accounts() -> Vec<TargetAccount> {
    vec![
        TargetAccount {
            name: "alice".to_string(),
            uid: 1000,
            gid: 1000,
            home: PathBuf::from("/home/alice"),
            shell: "/bin/bash".to_string(),
        },
        TargetAccount {
            name: "root".to_string(),
            uid: 0,
            gid: 0,
            home: PathBuf::from("/root"),
            shell: "/bin/bash".to_string(),
        },
    ]
}

fn make_state(mode: TuiMode) -> AppState {
    AppState::new(
        mode,
        sample_config(),
        "Ubuntu 24.04 LTS".to_string(),
        sample_accounts(),
        vec!["alice".to_string()],
        Vec::new(),
        Vec::new(),
        Some(PathBuf::from("/opt/vm-init/logs/vm-init-test.log")),
        Some(PathBuf::from("/opt/vm-init/config/vm-init.yml")),
        "vm-init".to_string(),
        Some(Duration::from_secs(120)),
        Redactor::new(["super_secret_token_12345"]),
    )
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl_c() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
}

fn render_to_string(state: &AppState, theme: &Theme, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal must construct");
    terminal
        .draw(|frame| render_ui(frame, state, theme))
        .expect("draw must succeed");
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn assert_contained(outer: Rect, inner: Rect, name: &str) {
    assert!(
        inner.x >= outer.x
            && inner.y >= outer.y
            && inner.right() <= outer.right()
            && inner.bottom() <= outer.bottom(),
        "{name} ({inner:?}) overflows outer ({outer:?})"
    );
}

fn rects_overlap(a: Rect, b: Rect) -> bool {
    if a.width == 0 || a.height == 0 || b.width == 0 || b.height == 0 {
        return false;
    }
    a.x < b.right() && b.x < a.right() && a.y < b.bottom() && b.y < a.bottom()
}

fn assert_no_overlaps(areas: &UiAreas) {
    let mut list: Vec<(&str, Rect)> = vec![
        ("header", areas.header),
        ("inspector", areas.inspector),
        ("activity_log", areas.activity_log),
        ("footer", areas.footer),
    ];
    if let Some(p) = areas.compact_progress {
        list.push(("compact_progress", p));
    }
    if let Some(g) = areas.gutter {
        list.push(("gutter", g));
    }
    if let Some(m) = areas.modules_rail {
        list.push(("modules_rail", m));
    }

    for (name, r) in &list {
        assert_contained(areas.root, *r, name);
    }
    for i in 0..list.len() {
        for j in (i + 1)..list.len() {
            assert!(
                !rects_overlap(list[i].1, list[j].1),
                "overlap between {} ({:?}) and {} ({:?})",
                list[i].0,
                list[i].1,
                list[j].0,
                list[j].1
            );
        }
    }
}

#[test]
fn layout_wide_places_modules_on_right_and_respects_all_outer_borders_with_zero_overflow() {
    let mut state = make_state(TuiMode::Setup);
    // Test with both collapsed and expanded Activity window across 140x40 and 110x30.
    let theme = Theme::midnight_cobalt();

    for &(w, h) in &[(140u16, 40u16), (110u16, 30u16)] {
        let area = Rect::new(0, 0, w, h);
        let areas = compute_layout(area, &state);
        assert_eq!(areas.tier, LayoutTier::Wide);
        assert_eq!(areas.header.height, 3);
        assert_eq!(areas.footer.height, 1);

        let rail = areas
            .modules_rail
            .expect("Wide layout must include right-hand Modules rail");
        let gutter = areas
            .gutter
            .expect("Wide layout must include 1-cell gutter");

        assert_eq!(gutter.width, 1);
        assert!(
            rail.x > areas.inspector.x,
            "Modules rail ({rail:?}) must be to the RIGHT of Inspector ({:?})",
            areas.inspector
        );
        assert_eq!(
            areas.inspector.right() + 1,
            rail.x,
            "1-cell gutter must separate Inspector and Modules rail"
        );
        assert_eq!(
            areas.activity_log.right() + 1,
            rail.x,
            "1-cell gutter must separate Activity Log and Modules rail"
        );
        assert_no_overlaps(&areas);

        let screen = render_to_string(&state, &theme, w, h);
        assert!(screen.contains("vm-init"));
        assert!(screen.contains("Modules"));
    }

    // Expand Activity window and re-verify zero overlap and strict bounds.
    state.handle_key(key(KeyCode::Char('l')));
    for &(w, h) in &[(140u16, 40u16), (110u16, 30u16)] {
        let area = Rect::new(0, 0, w, h);
        let areas = compute_layout(area, &state);
        assert_no_overlaps(&areas);
        let _ = render_to_string(&state, &theme, w, h);
    }
}

#[test]
fn layout_medium_and_compact_adapt_cleanly_without_panics_down_to_40x12() {
    let mut state = make_state(TuiMode::Setup);
    let theme = Theme::midnight_cobalt();

    // Medium breakpoint: 100x28
    let med_area = Rect::new(0, 0, 100, 28);
    let med = compute_layout(med_area, &state);
    assert_eq!(med.tier, LayoutTier::Medium);
    let rail = med.modules_rail.expect("Medium layout has right rail");
    assert_eq!(rail.width, 26);
    assert_no_overlaps(&med);
    let _ = render_to_string(&state, &theme, 100, 28);

    // Compact breakpoints: 75x24, 50x16, 40x12
    for &(w, h) in &[(75u16, 24u16), (50u16, 16u16), (40u16, 12u16)] {
        let area = Rect::new(0, 0, w, h);
        let compact = compute_layout(area, &state);
        assert_eq!(compact.tier, LayoutTier::Compact);
        assert!(compact.modules_rail.is_none());
        assert!(compact.modules_overlay.is_none());
        assert_eq!(compact.header.height, 1);
        assert_eq!(
            compact.compact_progress.map(|r| r.height),
            Some(1),
            "Compact mode must have 1-row progress bar"
        );
        assert_no_overlaps(&compact);
        let _ = render_to_string(&state, &theme, w, h);
    }

    // Press `m` to open Modules overlay in Compact mode and verify containment + rendering.
    state.handle_key(key(KeyCode::Char('m')));
    for &(w, h) in &[(75u16, 24u16), (50u16, 16u16), (40u16, 12u16)] {
        let area = Rect::new(0, 0, w, h);
        let compact = compute_layout(area, &state);
        let overlay = compact
            .modules_overlay
            .expect("Pressing `m` in Compact mode must show Modules overlay");
        assert_contained(area, overlay, "modules_overlay");
        let screen = render_to_string(&state, &theme, w, h);
        assert!(screen.contains("Modules"));
    }

    // Pressing `m` again dismisses overlay.
    state.handle_key(key(KeyCode::Char('m')));
    let compact = compute_layout(Rect::new(0, 0, 50, 16), &state);
    assert!(compact.modules_overlay.is_none());
}

#[test]
fn left_panels_collapse_manually_and_activity_window_auto_collapses_when_idle_and_expands_on_run() {
    let area = Rect::new(0, 0, 130, 36);
    let theme = Theme::midnight_cobalt();

    // Setup, Plan, and Status idle modes all start with Activity AutoCollapsed.
    for mode in [TuiMode::Setup, TuiMode::Plan, TuiMode::Status] {
        let state = make_state(mode);
        assert_eq!(state.activity_collapse, CollapseState::AutoCollapsed);
        let areas = compute_layout(area, &state);
        assert_eq!(
            areas.activity_log.height, 1,
            "Idle {mode:?} must auto-collapse Activity Log to 1 row"
        );
        assert!(
            areas.inspector.height >= 25,
            "Inspector must receive full remaining left height when Activity is collapsed"
        );
        let screen = render_to_string(&state, &theme, 130, 36);
        assert!(screen.contains("Live Activity"));
        assert!(screen.contains("press l to expand"));
    }

    // Receiving AppEvent::ModuleStarted auto-expands Activity Log (AutoCollapsed -> AutoExpanded).
    let mut state = make_state(TuiMode::Setup);
    state.apply_event(&AppEvent::ModuleStarted {
        module: ModuleId::Apt,
        index: 1,
        total: 3,
    });
    assert_eq!(state.activity_collapse, CollapseState::AutoExpanded);
    let expanded_areas = compute_layout(area, &state);
    assert!(
        expanded_areas.activity_log.height >= 14,
        "Auto-expanded Activity Log should take ~55% of left height (got {})",
        expanded_areas.activity_log.height
    );

    // Manual `l` sets PinnedCollapsed, which subsequent ModuleStarted events MUST respect.
    state.handle_key(key(KeyCode::Char('l')));
    assert_eq!(state.activity_collapse, CollapseState::PinnedCollapsed);
    state.apply_event(&AppEvent::ModuleStarted {
        module: ModuleId::Ufw,
        index: 2,
        total: 3,
    });
    assert_eq!(
        state.activity_collapse,
        CollapseState::PinnedCollapsed,
        "PinnedCollapsed must not be overridden by ModuleStarted"
    );
    let pinned_collapsed_areas = compute_layout(area, &state);
    assert_eq!(pinned_collapsed_areas.activity_log.height, 1);

    // Manual `l` again sets PinnedExpanded.
    state.handle_key(key(KeyCode::Char('l')));
    assert_eq!(state.activity_collapse, CollapseState::PinnedExpanded);
    assert!(compute_layout(area, &state).activity_log.height >= 14);

    // Manual `i` collapses Inspector, giving Activity Log full left height.
    state.handle_key(key(KeyCode::Char('i')));
    assert_eq!(state.inspector_collapse, CollapseState::PinnedCollapsed);
    let insp_collapsed = compute_layout(area, &state);
    assert_eq!(insp_collapsed.inspector.height, 1);
    assert!(
        insp_collapsed.activity_log.height >= 25,
        "Activity Log must get full left height when Inspector is collapsed"
    );
    let screen = render_to_string(&state, &theme, 130, 36);
    assert!(screen.contains("Inspector (collapsed)"));
    assert!(screen.contains("press i to expand"));

    // Manual `i` expands Inspector again.
    state.handle_key(key(KeyCode::Char('i')));
    assert_eq!(state.inspector_collapse, CollapseState::PinnedExpanded);
    assert!(compute_layout(area, &state).inspector.height >= 8);
}

#[test]
fn midnight_cobalt_theme_degrades_to_ansi16_and_no_color() {
    let mc = Theme::resolve(Some(ThemeChoice::Midnight), Some("truecolor"), false);
    assert_eq!(mc.id, ThemeId::MidnightCobalt);
    assert_eq!(mc.bg, Color::Rgb(0x0d, 0x11, 0x17));
    assert_eq!(mc.surface, Color::Rgb(0x11, 0x16, 0x1d));
    assert_eq!(mc.log_bg, Color::Rgb(0x09, 0x0d, 0x12));
    assert_eq!(mc.fg, Color::Rgb(0xe6, 0xed, 0xf3));
    assert_eq!(mc.dim, Color::Rgb(0x7d, 0x85, 0x90));
    assert_eq!(mc.border, Color::Rgb(0x30, 0x36, 0x3d));
    assert_eq!(mc.accent, Color::Rgb(0x58, 0xa6, 0xff));
    assert_eq!(mc.accent2, Color::Rgb(0x56, 0xd4, 0xdd));
    assert_eq!(mc.ok, Color::Rgb(0x3f, 0xb9, 0x50));
    assert_eq!(mc.warn, Color::Rgb(0xe3, 0xb3, 0x41));
    assert_eq!(mc.err, Color::Rgb(0xf8, 0x51, 0x49));

    let cat = Theme::resolve(Some(ThemeChoice::Catppuccin), Some("24bit"), false);
    assert_eq!(cat.id, ThemeId::CatppuccinMocha);
    assert_eq!(cat.bg, Color::Rgb(0x1e, 0x1e, 0x2e));
    assert_eq!(cat.accent, Color::Rgb(0xcb, 0xa6, 0xf7));

    let nord = Theme::resolve(Some(ThemeChoice::Nord), Some("truecolor"), false);
    assert_eq!(nord.id, ThemeId::NordicSlate);
    assert_eq!(nord.bg, Color::Rgb(0x24, 0x29, 0x33));
    assert_eq!(nord.accent, Color::Rgb(0x88, 0xc0, 0xd0));

    // No COLORTERM -> degrades cleanly to ANSI-16 (no RGB colors).
    let degraded = Theme::resolve(Some(ThemeChoice::Midnight), None, false);
    assert_eq!(degraded.id, ThemeId::Ansi16);
    assert!(!matches!(degraded.accent, Color::Rgb(_, _, _)));
    assert!(!matches!(degraded.bg, Color::Rgb(_, _, _)));

    // Explicit ANSI choice -> ANSI-16 even when COLORTERM=truecolor.
    let explicit_ansi = Theme::resolve(Some(ThemeChoice::Ansi), Some("truecolor"), false);
    assert_eq!(explicit_ansi.id, ThemeId::Ansi16);

    // NO_COLOR -> NoColor (all Reset).
    let nc = Theme::resolve(Some(ThemeChoice::Midnight), Some("truecolor"), true);
    assert_eq!(nc.id, ThemeId::NoColor);
    assert!(nc.is_no_color);
    assert_eq!(nc.bg, Color::Reset);
    assert_eq!(nc.fg, Color::Reset);
    assert_eq!(nc.accent, Color::Reset);
    assert_eq!(nc.ok, Color::Reset);
    assert_eq!(nc.warn, Color::Reset);
    assert_eq!(nc.err, Color::Reset);
}

#[test]
fn tui_read_only_plan_and_status_disable_mutating_actions_and_keep_k_session_only() {
    let tmp = TempDir::new().expect("tempdir");
    let baseline_file = tmp.path().join("ufw_rules.json");
    let original_baseline = r#"{"schema_version":1,"desired":"a","observed":"a","run_id":"r1"}"#;
    fs::write(&baseline_file, original_baseline).expect("write baseline");

    let theme = Theme::midnight_cobalt();

    for mode in [TuiMode::Plan, TuiMode::Status] {
        let mut state = make_state(mode);
        state.apply_event(&AppEvent::ReconcileDiff {
            module: ModuleId::Ufw,
            key: "/etc/ufw/ufw.conf".to_string(),
            resource: "/etc/ufw/ufw.conf".to_string(),
            acceptable: true,
            details: vm_init::reconcile::DriftDetails::default(),
            expected: "IPV6=yes\nENABLED=yes".to_string(),
            observed: "IPV6=no\nENABLED=yes".to_string(),
            reason: "local change or unverified previous configuration".to_string(),
        });
        state.apply_event(&AppEvent::Finished {
            exit_code: 0,
            summary: "Done".to_string(),
        });

        // Focus drift diff with `d`.
        state.handle_key(key(KeyCode::Char('d')));
        assert_eq!(state.focus, FocusPane::Inspector);

        // Mutating keys MUST be disabled in Plan and Status modes.
        assert_eq!(state.handle_key(key(KeyCode::Enter)), UserAction::None);
        assert_eq!(state.handle_key(key(KeyCode::Char('r'))), UserAction::None);
        assert_eq!(state.handle_key(key(KeyCode::Char('R'))), UserAction::None);
        assert_eq!(state.handle_key(key(KeyCode::Char('e'))), UserAction::None);

        let screen_before_k = render_to_string(&state, &theme, 130, 36);
        assert!(
            screen_before_k.contains("sudo vm-init apply"),
            "Read-only Inspector must display copyable sudo vm-init apply hint"
        );

        // Pressing `k` acknowledges drift in session ONLY without mutating any baseline on disk.
        assert_eq!(state.handle_key(key(KeyCode::Char('k'))), UserAction::None);
        assert_eq!(state.unacknowledged_drift_count(), 0);
        assert_eq!(
            fs::read_to_string(&baseline_file).expect("read baseline"),
            original_baseline,
            "`k` must NEVER mutate baselines on disk"
        );
        let screen_after_k = render_to_string(&state, &theme, 130, 36);
        assert!(
            screen_after_k.contains("session"),
            "Inspector should indicate drift was acknowledged for this session only"
        );
    }

    // Idle Setup cancels cleanly on VM_INIT_PROMPT_TIMEOUT (and resets on keypress).
    let mut setup_state = make_state(TuiMode::Setup);
    assert_eq!(setup_state.phase, RunPhase::Setup);
    setup_state.tick(Duration::from_secs(80));
    assert!(!setup_state.prompt_timed_out);
    assert!(setup_state.prompt_timeout_warning_remaining().is_some());

    // Any key resets the idle timeout.
    setup_state.handle_key(key(KeyCode::Down));
    assert!(setup_state.prompt_timeout_warning_remaining().is_none());

    // Letting timeout expire triggers clean cancellation flag.
    setup_state.tick(Duration::from_secs(121));
    assert!(setup_state.prompt_timed_out);
}

#[test]
fn tui_renders_running_progress_ssh_countdown_and_drift_diff_cleanly() {
    let mut state = make_state(TuiMode::Apply);
    let theme = Theme::midnight_cobalt();

    state.apply_event(&AppEvent::PhaseChanged {
        phase: "apply".to_string(),
    });
    state.apply_event(&AppEvent::ModuleStarted {
        module: ModuleId::Ufw,
        index: 2,
        total: 11,
    });
    state.apply_event(&AppEvent::Step {
        module: Some(ModuleId::Ufw),
        message: "Applying UFW rules".to_string(),
    });
    state.apply_event(&AppEvent::Progress {
        module: Some(ModuleId::Ufw),
        update: ProgressUpdate {
            phase: Some("apt".to_string()),
            label: "Unpacking ufw".to_string(),
            percent: Some(68),
            bytes_done: Some(6_800_000),
            bytes_total: Some(10_000_000),
            bytes_per_sec: Some(5 * 1024 * 1024),
            eta_seconds: Some(12),
        },
    });
    state.apply_event(&AppEvent::FirewallCountdown {
        seconds_remaining: 94,
        total_seconds: 120,
    });
    state.apply_event(&AppEvent::LogLine {
        module: Some(ModuleId::Ufw),
        level: LogLevel::Info,
        message: "Authorization: Bearer super_secret_token_12345".to_string(),
    });
    state.tick(Duration::from_millis(1200));

    let running_screen = render_to_string(&state, &theme, 130, 38);
    assert!(running_screen.contains("vm-init"));
    assert!(running_screen.contains("APPLYING 2/11"));
    assert!(running_screen.contains("Unpacking ufw"));
    assert!(running_screen.contains("68%"));
    assert!(running_screen.contains("confirm-firewall"));
    assert!(running_screen.contains("93s"));
    assert!(running_screen.contains("[redacted]"));
    assert!(
        !running_screen.contains("super_secret_token_12345"),
        "Activity Log must redact secrets before rendering"
    );
    assert!(running_screen.contains("vm-init-test.log"));

    // Verify Ctrl+C during active run transitions cleanly to STOPPING instead of abrupt quit.
    let action = state.handle_key(ctrl_c());
    assert_eq!(action, UserAction::CancelRun);
    assert_eq!(state.phase, RunPhase::Stopping);
    let stopping_screen = render_to_string(&state, &theme, 130, 38);
    assert!(stopping_screen.contains("STOPPING"));

    // Now test Drift diff rendering with baseline hash status.
    let mut drift_state = make_state(TuiMode::Apply);
    drift_state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Fail2ban,
        key: "/etc/fail2ban/jail.local".to_string(),
        resource: "/etc/fail2ban/jail.local".to_string(),
        acceptable: true,
        details: vm_init::reconcile::DriftDetails::default(),
        expected: "maxretry = 5\nbantime = 1h".to_string(),
        observed: "maxretry = 3\nbantime = 1h".to_string(),
        reason: "local change or unverified previous configuration".to_string(),
    });
    drift_state.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Completed with drift".to_string(),
    });
    drift_state.handle_key(key(KeyCode::Char('d')));

    let drift_screen = render_to_string(&drift_state, &theme, 130, 38);
    assert!(drift_screen.contains("DRIFT"));
    assert!(drift_screen.contains("/etc/fail2ban/jail.local"));
    assert!(drift_screen.contains("edited outside vm-init"));
    assert!(drift_screen.contains("- maxretry = 5"));
    assert!(drift_screen.contains("+ maxretry = 3"));
}

struct MockTerminalOps {
    enter_calls: Arc<AtomicUsize>,
    leave_calls: Arc<AtomicUsize>,
    mouse_enabled: bool,
    mouse_states: Arc<Mutex<Vec<bool>>>,
    disable_mouse_on_leave: Arc<AtomicUsize>,
}

impl MockTerminalOps {
    fn new(
        mouse_enabled: bool,
        enter_calls: Arc<AtomicUsize>,
        leave_calls: Arc<AtomicUsize>,
        mouse_states: Arc<Mutex<Vec<bool>>>,
        disable_mouse_on_leave: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            enter_calls,
            leave_calls,
            mouse_enabled,
            mouse_states,
            disable_mouse_on_leave,
        }
    }
}

impl TerminalOps for MockTerminalOps {
    fn enter(&mut self) -> io::Result<()> {
        self.enter_calls.fetch_add(1, Ordering::SeqCst);
        if self.mouse_enabled {
            self.mouse_states
                .lock()
                .expect("mouse_states mutex")
                .push(true);
        }
        Ok(())
    }

    fn leave(&mut self) -> io::Result<()> {
        self.leave_calls.fetch_add(1, Ordering::SeqCst);
        self.disable_mouse_on_leave.fetch_add(1, Ordering::SeqCst);
        self.mouse_states
            .lock()
            .expect("mouse_states mutex")
            .push(false);
        Ok(())
    }

    fn set_mouse_capture(&mut self, enabled: bool) -> io::Result<()> {
        self.mouse_enabled = enabled;
        self.mouse_states
            .lock()
            .expect("mouse_states mutex")
            .push(enabled);
        Ok(())
    }

    fn set_mouse_preference(&mut self, enabled: bool) {
        self.mouse_enabled = enabled;
    }
}

#[test]
fn terminal_restore_guard_restores_on_drop_and_panic() {
    // 1. Normal drop + suspend/resume cycle.
    let enter_calls = Arc::new(AtomicUsize::new(0));
    let leave_calls = Arc::new(AtomicUsize::new(0));
    let mouse_states = Arc::new(Mutex::new(Vec::new()));
    let disable_mouse_on_leave = Arc::new(AtomicUsize::new(0));
    {
        let mut guard = TerminalGuard::enter(MockTerminalOps::new(
            true,
            Arc::clone(&enter_calls),
            Arc::clone(&leave_calls),
            Arc::clone(&mouse_states),
            Arc::clone(&disable_mouse_on_leave),
        ))
        .expect("enter must succeed");
        assert_eq!(enter_calls.load(Ordering::SeqCst), 1);
        assert_eq!(leave_calls.load(Ordering::SeqCst), 0);

        // Simulate `$EDITOR` suspend & resume.
        guard.suspend().expect("suspend must succeed");
        assert_eq!(leave_calls.load(Ordering::SeqCst), 1);
        guard.resume().expect("resume must succeed");
        assert_eq!(enter_calls.load(Ordering::SeqCst), 2);
    }
    assert_eq!(
        leave_calls.load(Ordering::SeqCst),
        2,
        "TerminalGuard drop must restore terminal exactly once after resume"
    );

    // 2. Panic unwinding: BOTH panic hook AND TerminalGuard::drop restore cleanly.
    let panic_enter = Arc::new(AtomicUsize::new(0));
    let panic_leave = Arc::new(AtomicUsize::new(0));
    let panic_mouse_states = Arc::new(Mutex::new(Vec::new()));
    let panic_disable_mouse = Arc::new(AtomicUsize::new(0));
    let hook_fired = Arc::new(AtomicBool::new(false));
    let hook_flag = Arc::clone(&hook_fired);

    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _panic_hook = install_scoped_panic_restore_hook(move || {
            hook_flag.store(true, Ordering::SeqCst);
        });
        let _guard = TerminalGuard::enter(MockTerminalOps::new(
            true,
            Arc::clone(&panic_enter),
            Arc::clone(&panic_leave),
            Arc::clone(&panic_mouse_states),
            Arc::clone(&panic_disable_mouse),
        ))
        .expect("enter must succeed");
        panic!("simulated TUI panic");
    }));

    assert!(panic_result.is_err(), "simulated panic must unwind");
    assert!(
        hook_fired.load(Ordering::SeqCst),
        "Panic hook must unconditionally run terminal restoration before unwinding"
    );
    assert_eq!(
        panic_leave.load(Ordering::SeqCst),
        1,
        "TerminalGuard::drop must run during stack unwind on panic"
    );
}

#[test]
fn terminal_guard_manages_mouse_capture_across_toggle_editor_suspend_drop_and_panic() {
    let enter_calls = Arc::new(AtomicUsize::new(0));
    let leave_calls = Arc::new(AtomicUsize::new(0));
    let mouse_states = Arc::new(Mutex::new(Vec::new()));
    let disable_mouse_on_leave = Arc::new(AtomicUsize::new(0));

    {
        let mut guard = TerminalGuard::enter(MockTerminalOps::new(
            true,
            Arc::clone(&enter_calls),
            Arc::clone(&leave_calls),
            Arc::clone(&mouse_states),
            Arc::clone(&disable_mouse_on_leave),
        ))
        .expect("enter must succeed");
        assert_eq!(*mouse_states.lock().expect("lock"), vec![true]);

        // Toggle off live -> disables mouse capture.
        guard
            .set_mouse_capture(false)
            .expect("disable mouse capture");
        assert_eq!(*mouse_states.lock().expect("lock"), vec![true, false]);

        // Suspend (`$EDITOR`) -> leaves and unconditionally disables mouse;
        // resume -> enters WITHOUT re-enabling mouse (honoring paused preference).
        guard.suspend().expect("suspend");
        assert_eq!(disable_mouse_on_leave.load(Ordering::SeqCst), 1);
        assert_eq!(
            *mouse_states.lock().expect("lock"),
            vec![true, false, false]
        );
        guard.resume().expect("resume");
        assert_eq!(enter_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            *mouse_states.lock().expect("lock"),
            vec![true, false, false],
            "resume must not re-enable mouse capture when user paused it"
        );

        // Toggle on live -> enables mouse; suspend -> disables; resume -> re-enables.
        guard.set_mouse_capture(true).expect("enable mouse capture");
        assert_eq!(
            *mouse_states.lock().expect("lock"),
            vec![true, false, false, true]
        );
        guard.suspend().expect("suspend with mouse on");
        assert_eq!(disable_mouse_on_leave.load(Ordering::SeqCst), 2);
        assert_eq!(
            *mouse_states.lock().expect("lock"),
            vec![true, false, false, true, false]
        );

        // Updating preference while suspended must NOT emit live capture, and resume honors it.
        guard
            .set_mouse_capture(false)
            .expect("pause preference while suspended");
        assert_eq!(
            *mouse_states.lock().expect("lock"),
            vec![true, false, false, true, false],
            "set_mouse_capture while suspended must not emit live mouse toggle"
        );
        guard.resume().expect("resume honoring suspended pause");
        assert_eq!(
            *mouse_states.lock().expect("lock"),
            vec![true, false, false, true, false],
            "resume must honor mouse preference changed while suspended"
        );

        // Re-enable while suspended, then resume -> enters WITH mouse enabled.
        guard.suspend().expect("suspend again");
        assert_eq!(disable_mouse_on_leave.load(Ordering::SeqCst), 3);
        guard
            .set_mouse_capture(true)
            .expect("enable preference while suspended");
        guard.resume().expect("resume with mouse enabled");
        assert_eq!(
            *mouse_states.lock().expect("lock"),
            vec![true, false, false, true, false, false, true]
        );
    }

    // Drop unconditionally leaves and disables mouse capture.
    assert_eq!(disable_mouse_on_leave.load(Ordering::SeqCst), 4);
    assert_eq!(
        *mouse_states.lock().expect("lock"),
        vec![true, false, false, true, false, false, true, false]
    );

    // Panic unwind disables mouse capture via drop AND runs panic hook.
    let panic_enter = Arc::new(AtomicUsize::new(0));
    let panic_leave = Arc::new(AtomicUsize::new(0));
    let panic_mouse = Arc::new(Mutex::new(Vec::new()));
    let panic_disable = Arc::new(AtomicUsize::new(0));
    let hook_fired = Arc::new(AtomicBool::new(false));
    let hook_flag = Arc::clone(&hook_fired);

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _panic_hook = install_scoped_panic_restore_hook(move || {
            hook_flag.store(true, Ordering::SeqCst);
        });
        let _guard = TerminalGuard::enter(MockTerminalOps::new(
            true,
            Arc::clone(&panic_enter),
            Arc::clone(&panic_leave),
            Arc::clone(&panic_mouse),
            Arc::clone(&panic_disable),
        ))
        .expect("enter must succeed");
        panic!("simulated mouse panic");
    }));

    assert!(res.is_err());
    assert!(hook_fired.load(Ordering::SeqCst));
    assert_eq!(panic_leave.load(Ordering::SeqCst), 1);
    assert_eq!(panic_disable.load(Ordering::SeqCst), 1);
    assert_eq!(*panic_mouse.lock().expect("lock"), vec![true, false]);
}

#[test]
fn format_tui_exit_recap_covers_setup_clean_removed_attention_failed_and_interrupted() {
    // 1. Setup quit before running -> None.
    let setup = make_state(TuiMode::Setup);
    assert_eq!(format_tui_exit_recap(&setup, false, true), None);
    assert_eq!(format_tui_exit_recap(&setup, true, false), None);

    // 2. Finished clean Apply (with removed > 0 and log_path).
    let mut clean = make_state(TuiMode::Apply);
    let mut clean_summary = dummy_summary(
        RunMode::Apply,
        vec![
            ModuleRunRecord {
                module: ModuleId::Apt,
                status: ModuleStatus::Ok,
                detail: "ready".to_string(),
                elapsed_ms: 1000,
                last_outcome: String::new(),
            },
            ModuleRunRecord {
                module: ModuleId::Docker,
                status: ModuleStatus::Removed,
                detail: "removed".to_string(),
                elapsed_ms: 500,
                last_outcome: String::new(),
            },
        ],
        0,
    );
    clean_summary.elapsed_ms = 65_000;
    clean.apply_summary(&clean_summary);

    let plain_ascii = format_tui_exit_recap(&clean, false, false).expect("clean recap");
    assert!(
        plain_ascii.is_ascii(),
        "use_unicode=false must emit pure ASCII: {plain_ascii:?}"
    );
    assert!(
        !plain_ascii.contains("\x1b["),
        "no ANSI when use_color=false"
    );
    assert!(plain_ascii.contains("[OK]"), "{plain_ascii}");
    assert!(plain_ascii.contains("complete"), "{plain_ascii}");
    assert!(plain_ascii.contains("01:05"), "{plain_ascii}");
    assert!(plain_ascii.contains("1 ready"), "{plain_ascii}");
    assert!(plain_ascii.contains("1 removed"), "{plain_ascii}");
    assert!(
        plain_ascii.contains("Log: /opt/vm-init/logs/vm-init-test.log"),
        "{plain_ascii}"
    );

    let colored_unicode = format_tui_exit_recap(&clean, true, true).expect("colored recap");
    assert!(
        colored_unicode.contains("\x1b["),
        "ANSI escapes expected when use_color=true: {colored_unicode}"
    );
    assert!(colored_unicode.contains('✔'), "{colored_unicode}");
    assert!(
        colored_unicode.contains("01:05")
            && colored_unicode.contains("1 ready")
            && colored_unicode.contains("1 removed")
            && colored_unicode.contains("/opt/vm-init/logs/vm-init-test.log"),
        "{colored_unicode}"
    );

    // 3. Finished Apply with pending firewall countdown -> confirm-firewall hint.
    let mut fw = make_state(TuiMode::Apply);
    let mut fw_summary = dummy_summary(
        RunMode::Apply,
        vec![ModuleRunRecord {
            module: ModuleId::Ufw,
            status: ModuleStatus::NeedsAction,
            detail: "confirm firewall".to_string(),
            elapsed_ms: 800,
            last_outcome: String::new(),
        }],
        0,
    );
    fw_summary.elapsed_ms = 12_000;
    fw.apply_event(&AppEvent::FirewallCountdown {
        seconds_remaining: 90,
        total_seconds: 120,
    });
    fw.apply_summary(&fw_summary);
    let fw_recap = format_tui_exit_recap(&fw, false, true).expect("firewall recap");
    assert!(fw_recap.contains('▲'), "{fw_recap}");
    assert!(
        fw_recap.contains("sudo vm-init confirm-firewall"),
        "{fw_recap}"
    );
    assert!(fw_recap.contains("00:12"), "{fw_recap}");

    // 4. Finished Failed run -> repair failed hint.
    let mut failed = make_state(TuiMode::Apply);
    let mut failed_summary = dummy_summary(
        RunMode::Apply,
        vec![ModuleRunRecord {
            module: ModuleId::Docker,
            status: ModuleStatus::Failed,
            detail: "failed".to_string(),
            elapsed_ms: 2000,
            last_outcome: String::new(),
        }],
        1,
    );
    failed_summary.failed_modules = vec![ModuleId::Docker];
    failed_summary.elapsed_ms = 4_000;
    failed.apply_summary(&failed_summary);
    let failed_recap = format_tui_exit_recap(&failed, false, true).expect("failed recap");
    assert!(failed_recap.contains('✘'), "{failed_recap}");
    assert!(failed_recap.contains("failed"), "{failed_recap}");
    assert!(
        failed_recap.contains("sudo vm-init repair failed"),
        "{failed_recap}"
    );

    // 5. Finished read-only Plan and Status -> copyable sudo vm-init apply hint.
    for mode in [TuiMode::Plan, TuiMode::Status] {
        let mut ro = make_state(mode);
        let run_mode = mode.run_mode();
        let ro_summary = dummy_summary(
            run_mode,
            vec![ModuleRunRecord {
                module: ModuleId::Apt,
                status: ModuleStatus::Ok,
                detail: "ok".to_string(),
                elapsed_ms: 300,
                last_outcome: String::new(),
            }],
            0,
        );
        ro.apply_summary(&ro_summary);
        let ro_recap = format_tui_exit_recap(&ro, false, false).expect("readonly recap");
        assert!(
            ro_recap.is_ascii(),
            "use_unicode=false {mode:?} recap must be pure ASCII: {ro_recap:?}"
        );
        assert!(
            ro_recap.contains(
                "sudo vm-init apply --config /opt/vm-init/config/vm-init.yml --user alice"
            ),
            "{mode:?} recap missing apply hint: {ro_recap}"
        );
        if mode == TuiMode::Plan {
            assert!(ro_recap.contains("1 planned"), "{ro_recap}");
        } else {
            assert!(ro_recap.contains("1 ready"), "{ro_recap}");
        }
    }

    // 6. Interrupted (RunPhase::Stopping) -> interrupted (exit 130) and log path.
    let mut stopping = make_state(TuiMode::Apply);
    stopping.apply_event(&AppEvent::ModuleStarted {
        module: ModuleId::Apt,
        index: 1,
        total: 3,
    });
    assert_eq!(stopping.handle_key(ctrl_c()), UserAction::CancelRun);
    assert_eq!(stopping.phase, RunPhase::Stopping);
    let stop_recap = format_tui_exit_recap(&stopping, false, true).expect("stopping recap");
    assert!(
        stop_recap.contains("interrupted (exit 130)"),
        "{stop_recap}"
    );
    assert!(
        stop_recap.contains("Log: /opt/vm-init/logs/vm-init-test.log"),
        "{stop_recap}"
    );
}

#[test]
fn finalize_stopping_state_overrides_worker_summary_and_error_with_signal_exit_code() {
    // 1. SIGTERM (143): even if cancelled worker returns summary with exit_code=1.
    let mut sigterm_state = make_state(TuiMode::Apply);
    let sigterm_cancel = Cancellation::new();
    sigterm_cancel.cancel(143);
    let fail_summary = dummy_summary(
        RunMode::Apply,
        vec![ModuleRunRecord {
            module: ModuleId::Docker,
            status: ModuleStatus::Failed,
            detail: "interrupted".to_string(),
            elapsed_ms: 500,
            last_outcome: String::new(),
        }],
        1,
    );
    sigterm_state.apply_summary(&fail_summary);
    assert_eq!(sigterm_state.phase, RunPhase::Failed);
    assert_eq!(sigterm_state.exit_code, 1);
    assert_eq!(
        finalize_stopping_state(&mut sigterm_state, &sigterm_cancel),
        143
    );
    let recap_143 = format_tui_exit_recap(&sigterm_state, false, false).expect("143 recap");
    assert!(recap_143.is_ascii(), "{recap_143:?}");
    assert!(recap_143.contains("interrupted (exit 143)"), "{recap_143}");
    assert!(!recap_143.contains("failed"), "{recap_143}");
    assert!(
        recap_143.contains("Log: /opt/vm-init/logs/vm-init-test.log"),
        "{recap_143}"
    );

    // 2. SIGHUP (129): even if worker error path overwrites phase=Failed and exit_code=1.
    let mut sighup_state = make_state(TuiMode::Apply);
    let sighup_cancel = Cancellation::new();
    sighup_cancel.cancel(129);
    sighup_state.phase = RunPhase::Failed;
    sighup_state.exit_code = 1;
    assert_eq!(
        finalize_stopping_state(&mut sighup_state, &sighup_cancel),
        129
    );
    let recap_129 = format_tui_exit_recap(&sighup_state, false, true).expect("129 recap");
    assert!(recap_129.contains("interrupted (exit 129)"), "{recap_129}");

    // 3. SIGINT (130): even if cancel fired before phase=Stopping and summary set Complete.
    let mut sigint_state = make_state(TuiMode::Apply);
    let sigint_cancel = Cancellation::new();
    sigint_cancel.cancel(130);
    let ok_summary = dummy_summary(
        RunMode::Apply,
        vec![ModuleRunRecord {
            module: ModuleId::Apt,
            status: ModuleStatus::Ok,
            detail: "ok".to_string(),
            elapsed_ms: 200,
            last_outcome: String::new(),
        }],
        0,
    );
    sigint_state.apply_summary(&ok_summary);
    assert_eq!(sigint_state.phase, RunPhase::Complete);
    assert_eq!(
        finalize_stopping_state(&mut sigint_state, &sigint_cancel),
        130
    );
    let recap_130 = format_tui_exit_recap(&sigint_state, false, true).expect("130 recap");
    assert!(recap_130.contains("interrupted (exit 130)"), "{recap_130}");
    assert!(!recap_130.contains("complete"), "{recap_130}");
}

#[test]
fn inline_setup_interactions_filter_follow_and_adaptive_poll_interval() {
    let mut state = make_state(TuiMode::Setup);
    let theme = Theme::midnight_cobalt();

    // Idle Setup polls at 250ms to save SSH bandwidth.
    assert_eq!(state.poll_interval(), Duration::from_millis(250));

    // Inline account cycling (`u`) toggles target accounts without nested submenus.
    assert_eq!(state.selected_users, vec!["alice"]);
    state.handle_key(key(KeyCode::Char('u')));
    assert_ne!(state.selected_users, vec!["alice"]);
    assert_eq!(state.config.users, state.selected_users);

    // Navigate to `shell` (last module) and toggle inline quick options (`o` and `1`..`5`).
    state.selected_module_idx = ModuleId::ALL
        .iter()
        .position(|m| *m == ModuleId::Shell)
        .expect("shell module exists");
    let orig_shell = state.config.shell.default_shell.clone();
    state.handle_key(key(KeyCode::Char('o')));
    assert_ne!(state.config.shell.default_shell, orig_shell);
    let orig_fisher = state.config.shell.fisher;
    state.handle_key(key(KeyCode::Char('2')));
    assert_eq!(state.config.shell.fisher, !orig_fisher);
    let orig_direnv = state.config.shell.direnv;
    state.handle_key(key(KeyCode::Char('5')));
    assert_eq!(state.config.shell.direnv, !orig_direnv);

    // Toggle `kernel.mitigations_off` via `o` and `Space` module toggle.
    state.selected_module_idx = ModuleId::ALL
        .iter()
        .position(|m| *m == ModuleId::Kernel)
        .expect("kernel module exists");
    assert!(!state.config.kernel.enabled);
    state.handle_key(key(KeyCode::Char(' ')));
    assert!(state.config.kernel.enabled);
    assert!(!state.config.kernel.mitigations_off);
    state.handle_key(key(KeyCode::Char('o')));
    assert!(state.config.kernel.mitigations_off);

    // Action triggers in mutable Setup mode.
    assert_eq!(
        state.handle_key(key(KeyCode::Char('p'))),
        UserAction::RunPlan
    );
    assert_eq!(
        state.handle_key(key(KeyCode::Enter)),
        UserAction::SaveAndApply
    );
    assert_eq!(
        state.handle_key(key(KeyCode::Char('e'))),
        UserAction::OpenEditor
    );

    // Running triggers 30fps (33ms) adaptive poll rate; activity filter `/` and follow `f` work cleanly.
    state.apply_event(&AppEvent::ModuleStarted {
        module: ModuleId::Apt,
        index: 1,
        total: 2,
    });
    assert_eq!(state.poll_interval(), Duration::from_millis(33));

    state.apply_event(&AppEvent::LogLine {
        module: Some(ModuleId::Apt),
        level: LogLevel::Installed,
        message: "fish installed 3.7.1".to_string(),
    });
    state.apply_event(&AppEvent::LogLine {
        module: Some(ModuleId::Shell),
        level: LogLevel::Ok,
        message: "shell configured".to_string(),
    });

    // Enter inline filter `/` for "fish".
    state.handle_key(key(KeyCode::Char('/')));
    assert!(state.filter_input_active);
    for ch in "fish".chars() {
        state.handle_key(key(KeyCode::Char(ch)));
    }
    state.handle_key(key(KeyCode::Enter));
    assert!(!state.filter_input_active);
    assert_eq!(state.filtered_activity_indices().len(), 1);

    let screen = render_to_string(&state, &theme, 130, 36);
    assert!(screen.contains("fish installed 3.7.1"));
    assert!(screen.contains("/ fish"));

    // Toggle follow with `f`.
    assert!(state.activity_follow);
    state.handle_key(key(KeyCode::Char('f')));
    assert!(!state.activity_follow);

    // Finish cleanly -> plays 1.5s finish sweep at 33ms, then settles to 250ms idle poll.
    state.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "All done".to_string(),
    });
    assert_eq!(state.poll_interval(), Duration::from_millis(33));
    state.tick(Duration::from_millis(1600));
    assert_eq!(state.poll_interval(), Duration::from_millis(250));
}

fn dummy_summary(mode: RunMode, modules: Vec<ModuleRunRecord>, exit_code: i32) -> RunSummary {
    RunSummary {
        mode,
        run_id: "test-run".to_string(),
        config_path: Some(PathBuf::from("/opt/vm-init/config/vm-init.yml")),
        config_display: "/opt/vm-init/config/vm-init.yml".to_string(),
        config_sha256: "deadbeef".to_string(),
        modules,
        notes: Vec::new(),
        tally: ToolTally::default(),
        elapsed_ms: 420,
        exit_code,
        status_json: StatusJson {
            schema_version: 1,
            version: "2.0.0".to_string(),
            run_id: "test-run".to_string(),
            config: "/opt/vm-init/config/vm-init.yml".to_string(),
            config_sha256: "deadbeef".to_string(),
            modules: Vec::new(),
            messages: Vec::new(),
        },
        failed_modules: Vec::new(),
    }
}

#[test]
fn setup_plan_returns_to_setup_keeping_controls_and_plan_preview_active() {
    let mut state = make_state(TuiMode::Setup);
    let theme = Theme::midnight_cobalt();

    // User triggers dry-run plan via `p`.
    assert_eq!(
        state.handle_key(key(KeyCode::Char('p'))),
        UserAction::RunPlan
    );
    state.prepare_for_run(RunPhase::Planning, None);
    state.apply_event(&AppEvent::PhaseChanged {
        phase: "plan".to_string(),
    });
    state.apply_event(&AppEvent::ModuleStarted {
        module: ModuleId::Apt,
        index: 1,
        total: 2,
    });
    state.apply_event(&AppEvent::LogLine {
        module: Some(ModuleId::Apt),
        level: LogLevel::Info,
        message: "Would install fish and zoxide".to_string(),
    });
    state.apply_event(&AppEvent::ModuleFinished {
        module: ModuleId::Apt,
        outcome: "ok".to_string(),
        detail: "planned; no changes".to_string(),
        elapsed_ms: 200,
    });
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "/etc/ufw/ufw.conf".to_string(),
        resource: "/etc/ufw/ufw.conf".to_string(),
        acceptable: true,
        details: vm_init::reconcile::DriftDetails::default(),
        expected: "IPV6=yes".to_string(),
        observed: "IPV6=no".to_string(),
        reason: "local change".to_string(),
    });
    state.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Dry run complete".to_string(),
    });

    let summary = dummy_summary(
        RunMode::Plan,
        vec![
            ModuleRunRecord {
                module: ModuleId::Apt,
                status: ModuleStatus::Ok,
                detail: "planned; no changes".to_string(),
                elapsed_ms: 200,
                last_outcome: String::new(),
            },
            ModuleRunRecord {
                module: ModuleId::Ufw,
                status: ModuleStatus::Ok,
                detail: "planned; no changes".to_string(),
                elapsed_ms: 100,
                last_outcome: String::new(),
            },
        ],
        0,
    );
    state.apply_summary(&summary);

    // Must return to RunPhase::Setup with plan preview and drifts preserved.
    assert_eq!(state.phase, RunPhase::Setup);
    assert_eq!(state.idle_elapsed, Duration::ZERO);
    assert_eq!(state.drifts.len(), 1);
    let apt = state
        .modules
        .iter()
        .find(|m| m.id == ModuleId::Apt)
        .expect("apt entry");
    assert!(apt
        .plan_lines
        .iter()
        .any(|l| l.contains("Would install fish")));

    // Setup controls remain active: Space, u, o, 1-5, p, e, and Enter (SaveAndApply).
    state.selected_module_idx = 0; // apt
    let screen = render_to_string(&state, &theme, 130, 36);
    assert!(screen.contains("Save & Apply"));
    assert!(screen.contains("Would install fish"));

    let orig_apt = state.config.apt.enabled;
    state.handle_key(key(KeyCode::Char(' ')));
    assert_eq!(state.config.apt.enabled, !orig_apt);

    let orig_users = state.selected_users.clone();
    state.handle_key(key(KeyCode::Char('u')));
    assert_ne!(state.selected_users, orig_users);

    state.selected_module_idx = ModuleId::ALL
        .iter()
        .position(|m| *m == ModuleId::Shell)
        .expect("shell");
    let orig_fisher = state.config.shell.fisher;
    state.handle_key(key(KeyCode::Char('2')));
    assert_eq!(state.config.shell.fisher, !orig_fisher);

    assert_eq!(
        state.handle_key(key(KeyCode::Char('e'))),
        UserAction::OpenEditor
    );
    assert_eq!(
        state.handle_key(key(KeyCode::Char('p'))),
        UserAction::RunPlan
    );
    assert_eq!(
        state.handle_key(key(KeyCode::Enter)),
        UserAction::SaveAndApply
    );
}

#[test]
fn editor_reset_idle_timer_prevents_setup_timeout() {
    let mut state = make_state(TuiMode::Setup);
    state.tick(Duration::from_secs(115));
    assert!(!state.prompt_timed_out);
    assert!(state.prompt_timeout_warning_remaining().is_some());

    // Returning from `$EDITOR` resets idle clock unconditionally.
    state.reset_idle_timer();
    assert_eq!(state.idle_elapsed, Duration::ZERO);
    assert!(!state.prompt_timed_out);
    assert!(state.prompt_timeout_warning_remaining().is_none());

    // Normal short tick after editor exit must NOT time out.
    state.tick(Duration::from_secs(10));
    assert!(!state.prompt_timed_out);
}

#[test]
fn prepare_for_run_clears_all_or_targeted_drifts_only() {
    let mut state = make_state(TuiMode::Apply);
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Dns,
        key: "/etc/resolv.conf".to_string(),
        resource: "/etc/resolv.conf".to_string(),
        acceptable: true,
        details: vm_init::reconcile::DriftDetails::default(),
        expected: "nameserver 127.0.0.1".to_string(),
        observed: "nameserver 8.8.8.8".to_string(),
        reason: "local change".to_string(),
    });
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "/etc/ufw/ufw.conf".to_string(),
        resource: "/etc/ufw/ufw.conf".to_string(),
        acceptable: true,
        details: vm_init::reconcile::DriftDetails::default(),
        expected: "IPV6=yes".to_string(),
        observed: "IPV6=no".to_string(),
        reason: "local change".to_string(),
    });
    assert_eq!(state.drifts.len(), 2);

    // Targeted restore/repair clears ONLY Dns drifts and retains Ufw drifts.
    state.prepare_for_run(RunPhase::Applying, Some(&[ModuleId::Dns]));
    assert_eq!(state.drifts.len(), 1);
    assert_eq!(state.drifts[0].module, ModuleId::Ufw);

    // Full run clears all remaining drifts.
    state.prepare_for_run(RunPhase::Applying, None);
    assert!(state.drifts.is_empty());
}

#[test]
fn non_setup_modes_do_not_fabricate_target_user_or_mutate_config_users() {
    let theme = Theme::midnight_cobalt();

    for mode in [
        TuiMode::Plan,
        TuiMode::Status,
        TuiMode::Apply,
        TuiMode::RepairFailed,
    ] {
        let mut cfg = sample_config();
        cfg.users.clear();
        let state = AppState::new(
            mode,
            cfg,
            "Ubuntu 24.04 LTS".to_string(),
            sample_accounts(),
            Vec::new(),
            vec![ModuleId::Apt],
            Vec::new(),
            None,
            Some(PathBuf::from("/opt/vm-init/config/vm-init.yml")),
            "vm-init".to_string(),
            Some(Duration::from_secs(120)),
            Redactor::default(),
        );

        assert!(
            state.selected_users.is_empty(),
            "{mode:?} must not fabricate a user when CLI and config.users are empty"
        );
        assert!(
            state.config.users.is_empty(),
            "{mode:?} must not mutate config.users"
        );
        assert!(!state.format_apply_hint().contains("--user"));
        assert!(!state.format_restore_hint(ModuleId::Ufw).contains("--user"));

        let screen = render_to_string(&state, &theme, 130, 36);
        assert!(!screen.contains("users: alice"));
        assert!(!screen.contains("users: root"));
    }

    // Contrast: Setup mode still auto-selects first detected account when none passed.
    let mut cfg = sample_config();
    cfg.users.clear();
    let setup = AppState::new(
        TuiMode::Setup,
        cfg,
        "Ubuntu 24.04 LTS".to_string(),
        sample_accounts(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        None,
        "vm-init".to_string(),
        Some(Duration::from_secs(120)),
        Redactor::default(),
    );
    assert_eq!(setup.selected_users, vec!["alice"]);
    assert_eq!(setup.config.users, vec!["alice"]);
}

#[test]
fn plan_mode_preserves_drift_status_on_modules_rail_when_plan_finishes_ok() {
    let mut state = make_state(TuiMode::Plan);
    let theme = Theme::midnight_cobalt();

    state.prepare_for_run(RunPhase::Planning, None);
    state.apply_event(&AppEvent::PhaseChanged {
        phase: "plan".to_string(),
    });
    state.apply_event(&AppEvent::ModuleStarted {
        module: ModuleId::Ufw,
        index: 1,
        total: 1,
    });
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "/etc/ufw/ufw.conf".to_string(),
        resource: "/etc/ufw/ufw.conf".to_string(),
        acceptable: true,
        details: vm_init::reconcile::DriftDetails::default(),
        expected: "IPV6=yes".to_string(),
        observed: "IPV6=no".to_string(),
        reason: "local change or unverified previous configuration".to_string(),
    });
    // orchestrator::run_plan emits outcome "ok" even after ReconcileDiff.
    state.apply_event(&AppEvent::ModuleFinished {
        module: ModuleId::Ufw,
        outcome: "ok".to_string(),
        detail: "planned; no changes".to_string(),
        elapsed_ms: 150,
    });

    let ufw_after_event = state
        .modules
        .iter()
        .find(|m| m.id == ModuleId::Ufw)
        .expect("ufw entry");
    assert_eq!(
        ufw_after_event.status,
        ModuleVisualStatus::Drift,
        "ModuleFinished(ok) in plan mode must preserve Drift status when ReconcileDiff was emitted"
    );

    let summary = dummy_summary(
        RunMode::Plan,
        vec![ModuleRunRecord {
            module: ModuleId::Ufw,
            status: ModuleStatus::Ok,
            detail: "planned; no changes".to_string(),
            elapsed_ms: 150,
            last_outcome: String::new(),
        }],
        0,
    );
    state.apply_summary(&summary);

    let ufw_after_summary = state
        .modules
        .iter()
        .find(|m| m.id == ModuleId::Ufw)
        .expect("ufw entry");
    assert_eq!(
        ufw_after_summary.status,
        ModuleVisualStatus::Drift,
        "apply_summary(Ok) in plan mode must preserve Drift status on the Modules Rail"
    );

    let screen = render_to_string(&state, &theme, 130, 36);
    assert!(screen.contains("1 DRIFT"));
    assert!(screen.contains("drift"));
    assert!(screen.contains("- IPV6=yes"));
    assert!(screen.contains("+ IPV6=no"));
}

#[test]
fn run_loop_error_still_cancels_joins_worker_and_flushes_log_sink() {
    let tmp = TempDir::new().expect("tempdir");
    let log_path = tmp.path().join("tui-cleanup.log");
    let sink = LogFileSink::create(&log_path, Redactor::default(), &[]).expect("create log sink");
    let mut log_sink = Some(sink);

    let cancel = Cancellation::new();
    let cancel_worker = cancel.clone();
    let worker_done = Arc::new(AtomicBool::new(false));
    let worker_done_flag = Arc::clone(&worker_done);

    let (event_tx, event_rx) = unbounded();
    let (_result_tx, result_rx) = unbounded();
    let handle = thread::spawn(move || {
        while !cancel_worker.is_cancelled() {
            thread::sleep(Duration::from_millis(5));
        }
        let _ = event_tx.send(AppEvent::LogLine {
            module: Some(ModuleId::Apt),
            level: LogLevel::Warn,
            message: "worker wound down cleanly after error".to_string(),
        });
        worker_done_flag.store(true, Ordering::SeqCst);
    });

    let mut worker = Some(ActiveWorker {
        event_rx,
        result_rx,
        handle,
    });

    let res: Result<i32, io::Error> =
        run_with_worker_cleanup(&mut worker, &cancel, &mut log_sink, |_w, _sink| {
            Err(io::Error::other("simulated terminal draw failure"))
        });

    assert!(res.is_err(), "original loop error must propagate");
    assert!(worker.is_none(), "worker slot must be drained and joined");
    assert!(
        cancel.is_cancelled(),
        "active worker must be cancelled on early error exit"
    );
    assert_eq!(cancel.exit_code(), Some(130));
    assert!(
        worker_done.load(Ordering::SeqCst),
        "worker thread must have been joined cleanly"
    );

    let written = fs::read_to_string(&log_path).expect("read log file");
    assert!(
        written.contains("worker wound down cleanly after error"),
        "trailing worker events must be drained and flushed to log_sink on error exit"
    );
}

#[test]
fn shell_quick_toggles_always_produce_valid_config_and_save_validates_before_write() {
    let mut state = make_state(TuiMode::Setup);
    let shell_idx = ModuleId::ALL
        .iter()
        .position(|m| *m == ModuleId::Shell)
        .expect("shell module");
    state.selected_module_idx = shell_idx;

    let assert_config_valid = |cfg: &Config, step: &str| {
        let yaml = serde_yaml_ng::to_string(cfg).expect("serialize config");
        load_and_validate(&yaml)
            .unwrap_or_else(|err| panic!("config invalid after {step}: {err}\n{yaml}"));
    };

    // Start from fish (fisher=false, tide=false) and exercise every toggle transition.
    assert_eq!(state.config.shell.default_shell, "fish");
    assert_config_valid(&state.config, "initial");

    // Enabling tide auto-enables fisher under fish.
    state.handle_key(key(KeyCode::Char('3')));
    assert_eq!(state.config.shell.default_shell, "fish");
    assert!(state.config.shell.fisher);
    assert!(state.config.shell.tide);
    assert_config_valid(&state.config, "enable tide");

    // Disabling fisher auto-disables tide.
    state.handle_key(key(KeyCode::Char('2')));
    assert!(!state.config.shell.fisher);
    assert!(!state.config.shell.tide);
    assert_config_valid(&state.config, "disable fisher");

    // Re-enable tide (enables fisher too), then switch default_shell -> bash (never zsh!).
    state.handle_key(key(KeyCode::Char('3')));
    assert!(state.config.shell.fisher && state.config.shell.tide);
    state.handle_key(key(KeyCode::Char('1')));
    assert_eq!(state.config.shell.default_shell, "bash");
    assert!(!state.config.shell.fisher);
    assert!(!state.config.shell.tide);
    assert_config_valid(&state.config, "switch fish->bash");

    // Cycling default_shell again returns directly to fish (never zsh).
    state.handle_key(key(KeyCode::Char('1')));
    assert_eq!(state.config.shell.default_shell, "fish");
    assert_config_valid(&state.config, "switch bash->fish");

    // Switch back to bash, then enable fisher -> auto-switches to fish.
    state.handle_key(key(KeyCode::Char('1')));
    assert_eq!(state.config.shell.default_shell, "bash");
    state.handle_key(key(KeyCode::Char('2')));
    assert_eq!(state.config.shell.default_shell, "fish");
    assert!(state.config.shell.fisher);
    assert_config_valid(&state.config, "enable fisher from bash");

    // Switch to bash, then enable tide -> auto-enables fisher and switches to fish.
    state.handle_key(key(KeyCode::Char('1')));
    assert_eq!(state.config.shell.default_shell, "bash");
    state.handle_key(key(KeyCode::Char('3')));
    assert_eq!(state.config.shell.default_shell, "fish");
    assert!(state.config.shell.fisher);
    assert!(state.config.shell.tide);
    assert_config_valid(&state.config, "enable tide from bash");

    // SaveAndApply validation gate refuses invalid YAML without touching disk.
    let tmp = TempDir::new().expect("tempdir");
    let dest = tmp.path().join("config/vm-init.yml");

    state.config.shell.default_shell = "zsh".to_string();
    assert!(commit_setup_config(&mut state, &dest, "run-bad").is_none());
    assert!(
        !dest.exists(),
        "invalid shell config must not be written to disk"
    );
    assert_eq!(
        state.banner.as_ref().map(|b| b.tone),
        Some(BannerTone::Err),
        "validation error must surface in TUI banner"
    );

    // Valid config commits cleanly.
    state.config.shell.default_shell = "fish".to_string();
    let saved = commit_setup_config(&mut state, &dest, "run-good");
    assert!(saved.is_some());
    assert!(dest.is_file());
    let disk_yaml = fs::read_to_string(&dest).expect("read saved");
    load_and_validate(&disk_yaml).expect("saved YAML must validate");
}

#[test]
fn partial_rerun_apply_summary_preserves_untouched_modules_notes_drifts_and_failures() {
    let mut state = make_state(TuiMode::Apply);
    state.prepare_for_run(RunPhase::Applying, None);

    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "/etc/ufw/ufw.conf".to_string(),
        resource: "/etc/ufw/ufw.conf".to_string(),
        acceptable: true,
        details: vm_init::reconcile::DriftDetails::default(),
        expected: "IPV6=yes".to_string(),
        observed: "IPV6=no".to_string(),
        reason: "local change".to_string(),
    });
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Fail2ban,
        key: "/etc/fail2ban/jail.d/vm-init.local".to_string(),
        resource: "/etc/fail2ban/jail.d/vm-init.local".to_string(),
        acceptable: true,
        details: vm_init::reconcile::DriftDetails::default(),
        expected: "maxretry = 5".to_string(),
        observed: "maxretry = 3".to_string(),
        reason: "local change".to_string(),
    });

    let apt_note = NoteRecord {
        kind: NoteKind::Info,
        module: ModuleId::Apt,
        summary: "apt ok".to_string(),
        message: "APT updated 2 packages".to_string(),
    };
    let f2b_note = NoteRecord {
        kind: NoteKind::Warning,
        module: ModuleId::Fail2ban,
        summary: "f2b drift".to_string(),
        message: "Fail2ban drift preserved".to_string(),
    };
    let mut initial_summary = dummy_summary(
        RunMode::Apply,
        vec![
            ModuleRunRecord {
                module: ModuleId::Apt,
                status: ModuleStatus::Ok,
                detail: "unchanged; verified".to_string(),
                elapsed_ms: 1200,
                last_outcome: "ok".to_string(),
            },
            ModuleRunRecord {
                module: ModuleId::Ufw,
                status: ModuleStatus::Warned,
                detail: "configuration drift preserved".to_string(),
                elapsed_ms: 300,
                last_outcome: "warned".to_string(),
            },
            ModuleRunRecord {
                module: ModuleId::Fail2ban,
                status: ModuleStatus::Warned,
                detail: "configuration drift preserved".to_string(),
                elapsed_ms: 250,
                last_outcome: "warned".to_string(),
            },
            ModuleRunRecord {
                module: ModuleId::Dns,
                status: ModuleStatus::Failed,
                detail: "dns verification failed".to_string(),
                elapsed_ms: 400,
                last_outcome: "failed".to_string(),
            },
        ],
        1,
    );
    initial_summary.notes = vec![apt_note.clone(), f2b_note.clone()];
    initial_summary.failed_modules = vec![ModuleId::Dns];
    initial_summary.tally = ToolTally {
        installed: 2,
        upgraded: 1,
        removed: 0,
        current: 3,
    };
    state.apply_summary(&initial_summary);
    assert_eq!(state.failed_modules, vec![ModuleId::Dns]);

    // Partial re-run: `r` Restore Module targeting Ufw only.
    state.prepare_for_run(RunPhase::Applying, Some(&[ModuleId::Ufw]));
    state.apply_event(&AppEvent::LogLine {
        module: Some(ModuleId::Ufw),
        level: LogLevel::Installed,
        message: "ufw installed".to_string(),
    });
    let mut partial_records: Vec<ModuleRunRecord> = ModuleId::ALL
        .iter()
        .map(|&id| {
            if id == ModuleId::Ufw {
                ModuleRunRecord {
                    module: id,
                    status: ModuleStatus::Ok,
                    detail: "changed; verified".to_string(),
                    elapsed_ms: 500,
                    last_outcome: "ok".to_string(),
                }
            } else {
                ModuleRunRecord {
                    module: id,
                    status: ModuleStatus::Skipped,
                    detail: "excluded by filter".to_string(),
                    elapsed_ms: 0,
                    last_outcome: String::new(),
                }
            }
        })
        .collect();
    let mut ufw_summary = dummy_summary(RunMode::Apply, std::mem::take(&mut partial_records), 0);
    ufw_summary.tally = ToolTally {
        installed: 1,
        upgraded: 0,
        removed: 0,
        current: 0,
    };
    state.apply_summary(&ufw_summary);

    let find = |id: ModuleId| {
        state
            .modules
            .iter()
            .find(|m| m.id == id)
            .expect("module entry")
    };
    assert_eq!(find(ModuleId::Ufw).status, ModuleVisualStatus::Ok);
    assert_eq!(find(ModuleId::Ufw).detail, "changed; verified");
    assert_eq!(find(ModuleId::Apt).status, ModuleVisualStatus::Ok);
    assert_eq!(find(ModuleId::Apt).detail, "unchanged; verified");
    assert_eq!(find(ModuleId::Apt).elapsed_ms, Some(1200));
    assert_eq!(find(ModuleId::Fail2ban).status, ModuleVisualStatus::Drift);
    assert_eq!(find(ModuleId::Dns).status, ModuleVisualStatus::Failed);
    assert_eq!(find(ModuleId::Dns).detail, "dns verification failed");
    assert_eq!(state.failed_modules, vec![ModuleId::Dns]);
    assert_eq!(state.exit_code, 1);
    assert_eq!(state.phase, RunPhase::Failed);
    assert!(state.notes.contains(&apt_note));
    assert!(state.notes.contains(&f2b_note));
    assert_eq!(state.drifts.len(), 1);
    assert_eq!(state.drifts[0].module, ModuleId::Fail2ban);
    assert_eq!(
        state.tally,
        ToolTally {
            installed: 3,
            upgraded: 1,
            removed: 0,
            current: 3
        }
    );

    // Partial re-run: `R` Repair Failed targeting Dns -> clears failure and reaches Complete.
    state.prepare_for_run(RunPhase::Applying, Some(&[ModuleId::Dns]));
    let dns_records = ModuleId::ALL
        .iter()
        .map(|&id| {
            if id == ModuleId::Dns {
                ModuleRunRecord {
                    module: id,
                    status: ModuleStatus::Ok,
                    detail: "changed; verified".to_string(),
                    elapsed_ms: 600,
                    last_outcome: "ok".to_string(),
                }
            } else {
                ModuleRunRecord {
                    module: id,
                    status: ModuleStatus::Skipped,
                    detail: "excluded by filter".to_string(),
                    elapsed_ms: 0,
                    last_outcome: String::new(),
                }
            }
        })
        .collect();
    let dns_summary = dummy_summary(RunMode::Apply, dns_records, 0);
    state.apply_summary(&dns_summary);

    let find2 = |id: ModuleId| {
        state
            .modules
            .iter()
            .find(|m| m.id == id)
            .expect("module entry")
    };
    assert_eq!(find2(ModuleId::Dns).status, ModuleVisualStatus::Ok);
    assert_eq!(find2(ModuleId::Apt).status, ModuleVisualStatus::Ok);
    assert_eq!(find2(ModuleId::Ufw).status, ModuleVisualStatus::Ok);
    assert!(state.failed_modules.is_empty());
    assert_eq!(state.exit_code, 0);
    assert_eq!(state.phase, RunPhase::Complete);
}

#[test]
fn firewall_countdown_ticks_down_survives_apply_summary_and_clears_on_external_confirm() {
    let mut state = make_state(TuiMode::Apply);
    state.apply_event(&AppEvent::FirewallCountdown {
        seconds_remaining: 90,
        total_seconds: 120,
    });
    assert_eq!(
        state.firewall_countdown.map(|f| f.seconds_remaining),
        Some(90)
    );

    // tick(dt) decrements seconds_remaining smoothly.
    state.tick(Duration::from_secs(15));
    assert_eq!(
        state.firewall_countdown.map(|f| f.seconds_remaining),
        Some(75)
    );

    // apply_summary preserves firewall_countdown while UFW confirmation is still pending.
    let mut pending_summary = dummy_summary(
        RunMode::Apply,
        vec![ModuleRunRecord {
            module: ModuleId::Ufw,
            status: ModuleStatus::NeedsAction,
            detail: "confirm firewall".to_string(),
            elapsed_ms: 350,
            last_outcome: "needs_action".to_string(),
        }],
        0,
    );
    pending_summary.notes.push(NoteRecord {
        kind: NoteKind::Action,
        module: ModuleId::Ufw,
        summary: "confirm firewall".to_string(),
        message: "Confirm firewall changes from a new SSH session".to_string(),
    });
    state.apply_summary(&pending_summary);
    assert_eq!(state.phase, RunPhase::Complete);
    assert_eq!(
        state.firewall_countdown.map(|f| f.seconds_remaining),
        Some(75),
        "firewall countdown must survive apply_summary while pending"
    );
    assert!(state.is_animating());

    // Continues counting down after run ends.
    state.tick(Duration::from_secs(5));
    assert_eq!(
        state.firewall_countdown.map(|f| f.seconds_remaining),
        Some(70)
    );

    // Live sync against <state_dir>/firewall-pending + firewall-deadline + firewall-result.
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path();
    let now_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    fs::write(state_dir.join("firewall-pending"), "snap\nssh\nrun-fw\n").expect("pending");
    fs::write(
        state_dir.join("firewall-deadline"),
        format!("{}\n", now_epoch + 40),
    )
    .expect("deadline");
    state.sync_firewall_state_from_dir(state_dir, "run-fw");
    let synced_rem = state
        .firewall_countdown
        .expect("still pending")
        .seconds_remaining;
    assert!(
        (38..=40).contains(&synced_rem),
        "expected synced remaining near 40s, got {synced_rem}s"
    );

    // Confirming in another SSH session removes firewall-pending and writes firewall-result.
    fs::remove_file(state_dir.join("firewall-pending")).expect("rm pending");
    fs::write(state_dir.join("firewall-result"), "run-fw confirmed\n").expect("result");
    state.sync_firewall_state_from_dir(state_dir, "run-fw");
    assert!(state.firewall_countdown.is_none());
    let ufw = state
        .modules
        .iter()
        .find(|m| m.id == ModuleId::Ufw)
        .expect("ufw");
    assert_eq!(ufw.status, ModuleVisualStatus::Ok);
    assert!(state.notes.is_empty());
    assert_eq!(state.banner.as_ref().map(|b| b.tone), Some(BannerTone::Ok));

    // Counting all the way to zero also clears firewall_countdown cleanly.
    state.apply_event(&AppEvent::FirewallCountdown {
        seconds_remaining: 3,
        total_seconds: 3,
    });
    state.tick(Duration::from_secs(3));
    assert!(state.firewall_countdown.is_none());
}

#[test]
fn keep_key_acknowledges_visible_drift_even_when_modules_pane_focused() {
    let mut state = make_state(TuiMode::Apply);
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "/etc/ufw/ufw.conf".to_string(),
        resource: "/etc/ufw/ufw.conf".to_string(),
        acceptable: true,
        details: vm_init::reconcile::DriftDetails::default(),
        expected: "IPV6=yes".to_string(),
        observed: "IPV6=no".to_string(),
        reason: "local change".to_string(),
    });
    state.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Done".to_string(),
    });

    let ufw_idx = ModuleId::ALL
        .iter()
        .position(|m| *m == ModuleId::Ufw)
        .expect("ufw");
    state.selected_module_idx = ufw_idx;
    state.focus = FocusPane::Modules;
    state.drift_view_active = false;
    assert!(state.is_showing_selected_drift());

    // First `k` keeps the visibly displayed drift instead of jumping up in the modules list.
    assert_eq!(state.handle_key(key(KeyCode::Char('k'))), UserAction::None);
    assert_eq!(state.selected_module_idx, ufw_idx);
    assert_eq!(state.unacknowledged_drift_count(), 0);

    // Second `k` navigates up normally since drift is already acknowledged.
    assert_eq!(state.handle_key(key(KeyCode::Char('k'))), UserAction::None);
    assert_eq!(state.selected_module_idx, ufw_idx - 1);
}

#[test]
fn deferred_self_install_waits_for_setup_confirmation() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let prefix = tmp.path().join("prefix");
    let bin_dir = tmp.path().join("bin");
    let layout = Layout::new(prefix.clone(), bin_dir.clone(), false, None);

    let standalone_exe = tmp.path().join("standalone-vm-init");
    fs::write(
        &standalone_exe,
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'vm-init 2.0.0'; exit 0; fi\nexit 0\n",
    )
    .expect("write stub exe");
    fs::set_permissions(&standalone_exe, fs::Permissions::from_mode(0o755)).expect("chmod");

    let mut state = make_state(TuiMode::Setup);
    let mut deferred = Some(DeferredSelfInstall {
        exe: standalone_exe,
        forge_url: "https://github.com".to_string(),
        repo: "wagga40/vm-init".to_string(),
        version: "2.0.0".to_string(),
    });

    // Cancelling setup (`q`) returns Quit without invoking deferred self-install.
    assert_eq!(
        state.handle_key(key(KeyCode::Char('q'))),
        UserAction::Quit(0)
    );
    assert!(!prefix.join("bin/vm-init").exists());
    assert!(!bin_dir.join("vm-init").exists());
    assert!(deferred.is_some());

    // Confirming setup runs deferred self-install cleanly and consumes the slot.
    let cancel = Cancellation::new();
    run_deferred_self_install(&mut deferred, &layout, &cancel, &mut state);
    assert!(deferred.is_none());
    assert!(prefix.join("bin/vm-init").is_file());
    assert_eq!(
        fs::read_link(bin_dir.join("vm-init")).expect("symlink"),
        prefix.join("bin/vm-init")
    );
}

#[test]
fn tui_setup_shows_remove_badge_and_preview_for_disabled_managed_module_and_dropped_suboptions() {
    let mut cfg = sample_config();
    cfg.docker.enabled = true;
    cfg.github_tools.enabled = true;
    cfg.github_tools.gh = true;
    cfg.github_tools.act = true;

    let mut inv = Inventory::default();
    inv.docker.managed = true;
    inv.docker.repo_managed = true;
    inv.docker.service_managed = true;
    inv.docker
        .installed_packages
        .insert("docker-ce".to_string());
    inv.github_tools.managed = true;
    inv.github_tools.gh_managed = true;
    inv.github_tools.gh_installed_package = true;
    inv.github_tools.act_managed = true;

    let mut state = AppState::new(
        TuiMode::Setup,
        cfg,
        "Ubuntu 24.04 LTS".to_string(),
        sample_accounts(),
        vec!["alice".to_string()],
        Vec::new(),
        Vec::new(),
        None,
        Some(PathBuf::from("/opt/vm-init/config/vm-init.yml")),
        "vm-init".to_string(),
        Some(Duration::from_secs(120)),
        Redactor::default(),
    )
    .with_inventory(InventoryLoadState::Loaded(inv));

    let theme = Theme::midnight_cobalt();
    let docker_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Docker)
        .expect("docker index");
    state.selected_module_idx = docker_idx;

    // Toggle Docker OFF in Setup -> PendingRemoval with "remove" tag and "REMOVE" badge.
    state.handle_key(key(KeyCode::Char(' ')));
    assert_eq!(
        state.modules[docker_idx].status,
        ModuleVisualStatus::PendingRemoval
    );
    let screen = render_to_string(&state, &theme, 130, 36);
    assert!(screen.contains("remove"), "rail missing remove:\n{screen}");
    assert!(
        screen.contains("REMOVE"),
        "inspector missing REMOVE:\n{screen}"
    );
    assert!(
        screen.contains("Remove"),
        "preview missing Remove:\n{screen}"
    );

    // Under purge=true, rail and inspector reflect purge.
    let purge_state = state.with_purge(true);
    let purge_screen = render_to_string(&purge_state, &theme, 130, 36);
    assert!(
        purge_screen.contains("purge"),
        "rail missing purge:\n{purge_screen}"
    );
    assert!(
        purge_screen.contains("PURGE"),
        "inspector missing PURGE:\n{purge_screen}"
    );

    // Toggle GithubTools gh OFF -> preview shows "- Remove gh".
    let mut state = purge_state.with_purge(false);
    let gh_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::GithubTools)
        .expect("github_tools index");
    state.selected_module_idx = gh_idx;
    state.handle_key(key(KeyCode::Char('1')));
    let gh_screen = render_to_string(&state, &theme, 130, 36);
    assert!(
        gh_screen.contains("- Remove gh"),
        "inspector missing '- Remove gh':\n{gh_screen}"
    );

    // Unreadable inventory surfaces BannerTone::Err.
    let unreadable = make_state(TuiMode::Setup).with_inventory(InventoryLoadState::Unreadable(
        "permission denied".to_string(),
    ));
    assert_eq!(
        unreadable.banner.as_ref().map(|b| b.tone),
        Some(BannerTone::Err)
    );

    // Apply summary with Removed module & tally.removed=2 renders "Removed: 1" and "-2 removed".
    let mut sum = dummy_summary(
        RunMode::Apply,
        vec![ModuleRunRecord {
            module: ModuleId::Docker,
            status: ModuleStatus::Removed,
            detail: "removed; verified".to_string(),
            elapsed_ms: 1200,
            last_outcome: "ok".to_string(),
        }],
        0,
    );
    sum.tally.removed = 2;
    state.apply_event(&AppEvent::LogLine {
        module: Some(ModuleId::Docker),
        level: LogLevel::Removed,
        message: "docker-ce removed".to_string(),
    });
    state.apply_summary(&sum);
    state.mode = TuiMode::Apply;
    state.activity_collapse = CollapseState::PinnedExpanded;
    let sum_screen = render_to_string(&state, &theme, 130, 36);
    assert!(
        sum_screen.contains("1 removed"),
        "summary missing '1 removed':\n{sum_screen}"
    );
    assert!(
        sum_screen.contains("-2 removed"),
        "summary missing '-2 removed':\n{sum_screen}"
    );
    assert!(
        sum_screen.contains("− docker-ce removed")
            || sum_screen.contains("− [docker] docker-ce removed"),
        "activity log missing '−' removed icon:\n{sum_screen}"
    );
}

#[test]
fn finish_animation_lifecycle_deduplicates_finished_and_summary_and_settles_to_idle() {
    let mut state = make_state(TuiMode::Apply);
    state.prepare_for_run(RunPhase::Applying, None);
    state.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Done".to_string(),
    });

    assert!(state.is_finished());
    assert!(state.finish_anim.is_some());
    assert!(state.is_animating());
    assert_eq!(state.poll_interval(), Duration::from_millis(33));
    assert_eq!(
        state.finish_anim.map(|a| a.duration),
        Some(FINISH_ANIM_DURATION)
    );
    assert_eq!(state.finish_anim.map(|a| a.is_setup_plan), Some(false));

    // Tick 400ms, then apply_summary with a warning: elapsed must not reset, outcome updates in place.
    state.tick(Duration::from_millis(400));
    let mut summary_with_warning = dummy_summary(
        RunMode::Apply,
        vec![ModuleRunRecord {
            module: ModuleId::Apt,
            status: ModuleStatus::Warned,
            detail: "minor warning".to_string(),
            elapsed_ms: 100,
            last_outcome: "warned".to_string(),
        }],
        0,
    );
    summary_with_warning.notes.push(NoteRecord {
        kind: NoteKind::Warning,
        module: ModuleId::Apt,
        summary: "apt warn".to_string(),
        message: "APT cache warning".to_string(),
    });
    state.apply_summary(&summary_with_warning);

    let anim = state.finish_anim.expect("finish_anim stays active");
    assert!(
        anim.elapsed >= Duration::from_millis(400),
        "finish_anim elapsed must not reset on apply_summary: {:?}",
        anim.elapsed
    );
    assert!(
        (anim.progress() - (400.0 / 1500.0)).abs() < 0.01,
        "unexpected progress {}",
        anim.progress()
    );
    assert_eq!(anim.outcome, FinishOutcome::Attention);
    assert_eq!(state.finish_outcome(), FinishOutcome::Attention);

    // Tick 1200ms (past 1500ms total): animation settles and poll interval drops to 250ms.
    state.tick(Duration::from_millis(1200));
    assert!(state.finish_anim.is_none());
    assert!(!state.is_animating());
    assert_eq!(state.poll_interval(), Duration::from_millis(250));

    // External firewall-result after settlement updates finish_outcome without retriggering finish_anim.
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path();
    let mut fw_state = make_state(TuiMode::Apply);
    fw_state.prepare_for_run(RunPhase::Applying, None);
    fw_state.apply_event(&AppEvent::FirewallCountdown {
        seconds_remaining: 60,
        total_seconds: 120,
    });
    let mut pending_summary = dummy_summary(
        RunMode::Apply,
        vec![ModuleRunRecord {
            module: ModuleId::Ufw,
            status: ModuleStatus::NeedsAction,
            detail: "confirm firewall".to_string(),
            elapsed_ms: 200,
            last_outcome: "needs_action".to_string(),
        }],
        0,
    );
    pending_summary.notes.push(NoteRecord {
        kind: NoteKind::Action,
        module: ModuleId::Ufw,
        summary: "confirm firewall".to_string(),
        message: "Confirm firewall changes from a new SSH session".to_string(),
    });
    fw_state.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Done".to_string(),
    });
    fw_state.apply_summary(&pending_summary);
    fw_state.tick(Duration::from_millis(1600));
    assert!(fw_state.is_finished());
    assert!(fw_state.finish_anim.is_none());
    assert_eq!(fw_state.finish_outcome(), FinishOutcome::Attention);

    fs::write(state_dir.join("firewall-result"), "run-1 confirmed\n").expect("write confirmed");
    fw_state.sync_firewall_state_from_dir(state_dir, "run-1");
    assert!(fw_state.is_finished());
    assert!(fw_state.finish_anim.is_none());
    assert_eq!(fw_state.finish_outcome(), FinishOutcome::Success);

    // Rolled back result updates finish_outcome to Failed without retriggering finish_anim.
    fw_state.apply_event(&AppEvent::FirewallCountdown {
        seconds_remaining: 10,
        total_seconds: 120,
    });
    fs::write(state_dir.join("firewall-result"), "run-1 rolled_back\n").expect("write rolled_back");
    fw_state.sync_firewall_state_from_dir(state_dir, "run-1");
    assert!(fw_state.is_finished());
    assert!(fw_state.finish_anim.is_none());
    assert_eq!(fw_state.finish_outcome(), FinishOutcome::Failed);

    // Setup dry-run plan triggers FinishAnimation with is_setup_plan == true and duration == 1000ms while is_finished() == false.
    let mut setup_state = make_state(TuiMode::Setup);
    setup_state.prepare_for_run(RunPhase::Planning, None);
    setup_state.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Dry run complete".to_string(),
    });
    assert!(!setup_state.is_finished());
    let setup_anim = setup_state
        .finish_anim
        .expect("setup dry-run plan triggers finish_anim");
    assert!(setup_anim.is_setup_plan);
    assert_eq!(setup_anim.duration, SETUP_PLAN_ANIM_DURATION);

    // Plan and Status start with is_finished() == false and finish_anim.is_none().
    for mode in [TuiMode::Plan, TuiMode::Status] {
        let initial = make_state(mode);
        assert!(!initial.is_finished(), "{mode:?} must not start finished");
        assert!(
            initial.finish_anim.is_none(),
            "{mode:?} must not start with finish_anim"
        );
    }
}

#[test]
fn completed_modules_count_and_percent_handle_removals_failed_removals_and_fail_fast() {
    let mut cfg = load_and_validate("{}").expect("empty config");
    cfg.docker.enabled = false;
    let mut inv = Inventory::default();
    inv.docker.managed = true;
    inv.docker.service_managed = true;

    // 1. Setup with only Docker disabled & managed (PendingRemoval, elapsed_ms: None) -> (0, 1), 0%
    let setup = AppState::new(
        TuiMode::Setup,
        cfg.clone(),
        "Ubuntu 24.04 LTS".to_string(),
        sample_accounts(),
        vec!["alice".to_string()],
        Vec::new(),
        Vec::new(),
        None,
        None,
        "vm-init".to_string(),
        None,
        Redactor::default(),
    )
    .with_inventory(InventoryLoadState::Loaded(inv.clone()));
    assert_eq!(setup.completed_modules_count(), (0, 1));
    assert_eq!(setup.completion_percent(), 0);

    // 2. Finished Plan where Docker ends PendingRemoval with elapsed_ms: Some(50) -> (1, 1), 100%
    let mut plan = AppState::new(
        TuiMode::Plan,
        cfg.clone(),
        "Ubuntu 24.04 LTS".to_string(),
        sample_accounts(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        None,
        "vm-init".to_string(),
        None,
        Redactor::default(),
    )
    .with_inventory(InventoryLoadState::Loaded(inv.clone()));
    plan.prepare_for_run(RunPhase::Planning, None);
    let plan_summary = dummy_summary(
        RunMode::Plan,
        vec![ModuleRunRecord {
            module: ModuleId::Docker,
            status: ModuleStatus::PendingRemoval,
            detail: "would remove docker".to_string(),
            elapsed_ms: 50,
            last_outcome: String::new(),
        }],
        0,
    );
    plan.apply_summary(&plan_summary);
    assert_eq!(plan.completed_modules_count(), (1, 1));
    assert_eq!(plan.completion_percent(), 100);

    // 3. Finished Apply where disabled Docker removal fails (Failed, removal_targeted: true) -> (1, 1), 100%
    let mut apply = AppState::new(
        TuiMode::Apply,
        cfg.clone(),
        "Ubuntu 24.04 LTS".to_string(),
        sample_accounts(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        None,
        "vm-init".to_string(),
        None,
        Redactor::default(),
    )
    .with_inventory(InventoryLoadState::Loaded(inv));
    apply.prepare_for_run(RunPhase::Applying, None);
    let mut failed_removal_summary = dummy_summary(
        RunMode::Apply,
        vec![ModuleRunRecord {
            module: ModuleId::Docker,
            status: ModuleStatus::Failed,
            detail: "removal failed".to_string(),
            elapsed_ms: 80,
            last_outcome: "failed".to_string(),
        }],
        1,
    );
    failed_removal_summary.failed_modules = vec![ModuleId::Docker];
    apply.apply_summary(&failed_removal_summary);
    assert_eq!(apply.completed_modules_count(), (1, 1));
    assert_eq!(apply.completion_percent(), 100);

    // 4. --fail-fast apply with 2 finished (Ok, Failed) and 2 NotRun -> (2, 4), 50%
    let mut ff_cfg = load_and_validate("{}").expect("empty config");
    ff_cfg.apt.enabled = true;
    ff_cfg.dns.enabled = true;
    ff_cfg.ufw.enabled = true;
    ff_cfg.shell.enabled = true;
    let mut ff_state = AppState::new(
        TuiMode::Apply,
        ff_cfg,
        "Ubuntu 24.04 LTS".to_string(),
        sample_accounts(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        None,
        "vm-init".to_string(),
        None,
        Redactor::default(),
    );
    ff_state.prepare_for_run(RunPhase::Applying, None);
    let mut ff_summary = dummy_summary(
        RunMode::Apply,
        vec![
            ModuleRunRecord {
                module: ModuleId::Apt,
                status: ModuleStatus::Ok,
                detail: "ok".to_string(),
                elapsed_ms: 100,
                last_outcome: "ok".to_string(),
            },
            ModuleRunRecord {
                module: ModuleId::Dns,
                status: ModuleStatus::Failed,
                detail: "failed".to_string(),
                elapsed_ms: 120,
                last_outcome: "failed".to_string(),
            },
            ModuleRunRecord {
                module: ModuleId::Ufw,
                status: ModuleStatus::NotRun,
                detail: "fail-fast".to_string(),
                elapsed_ms: 0,
                last_outcome: String::new(),
            },
            ModuleRunRecord {
                module: ModuleId::Shell,
                status: ModuleStatus::NotRun,
                detail: "fail-fast".to_string(),
                elapsed_ms: 0,
                last_outcome: String::new(),
            },
        ],
        1,
    );
    ff_summary.failed_modules = vec![ModuleId::Dns];
    ff_state.apply_summary(&ff_summary);
    assert_eq!(ff_state.completed_modules_count(), (2, 4));
    assert_eq!(ff_state.completion_percent(), 50);

    // 5. Finished run with all modules disabled/skipped (0/0, is_finished() == true) -> 100%
    let mut empty_state = AppState::new(
        TuiMode::Apply,
        cfg,
        "Ubuntu 24.04 LTS".to_string(),
        sample_accounts(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        None,
        "vm-init".to_string(),
        None,
        Redactor::default(),
    );
    empty_state.prepare_for_run(RunPhase::Applying, None);
    empty_state.apply_summary(&dummy_summary(RunMode::Apply, Vec::new(), 0));
    assert!(empty_state.is_finished());
    assert_eq!(empty_state.completed_modules_count(), (0, 0));
    assert_eq!(empty_state.completion_percent(), 100);
}

#[test]
fn finish_outcome_drift_ack_and_esc_dismiss_behavior() {
    let mut state = make_state(TuiMode::Apply);
    state.prepare_for_run(RunPhase::Applying, None);
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "/etc/ufw/ufw.conf".to_string(),
        resource: "/etc/ufw/ufw.conf".to_string(),
        acceptable: true,
        details: vm_init::reconcile::DriftDetails::default(),
        expected: "IPV6=yes".to_string(),
        observed: "IPV6=no".to_string(),
        reason: "local change".to_string(),
    });
    state.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Done".to_string(),
    });

    let ufw_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Ufw)
        .expect("ufw");
    state.selected_module_idx = ufw_idx;
    assert!(state.is_showing_selected_drift());
    assert_eq!(state.finish_outcome(), FinishOutcome::Attention);

    // Esc dismisses drift view for the selected module.
    assert_eq!(state.handle_key(key(KeyCode::Esc)), UserAction::None);
    assert!(state.drift_view_dismissed);
    assert!(!state.is_showing_selected_drift());

    // Pressing `d` restores drift view.
    assert_eq!(state.handle_key(key(KeyCode::Char('d'))), UserAction::None);
    assert!(!state.drift_view_dismissed);
    assert!(state.is_showing_selected_drift());

    // Esc again, then switching module selection clears drift_view_dismissed.
    assert_eq!(state.handle_key(key(KeyCode::Esc)), UserAction::None);
    assert!(state.drift_view_dismissed);
    state.focus = FocusPane::Modules;
    state.handle_key(key(KeyCode::Down));
    assert!(!state.drift_view_dismissed);

    // Re-select ufw and acknowledge all drifts with `k` -> transitions finish_outcome to Success.
    state.selected_module_idx = ufw_idx;
    assert!(state.is_showing_selected_drift());
    assert_eq!(state.handle_key(key(KeyCode::Char('k'))), UserAction::None);
    assert_eq!(state.unacknowledged_drift_count(), 0);
    assert_eq!(state.finish_outcome(), FinishOutcome::Success);
}

#[test]
fn mouse_toggle_key_m_and_hit_map_reverse_priority() {
    let mut state = make_state(TuiMode::Setup);
    assert!(state.mouse_enabled);

    // `M` toggles mouse_enabled and returns SetMouseCapture.
    assert_eq!(
        state.handle_key(key(KeyCode::Char('M'))),
        UserAction::SetMouseCapture(false)
    );
    assert!(!state.mouse_enabled);
    assert_eq!(
        state.banner.as_ref().map(|b| b.tone),
        Some(BannerTone::Info)
    );

    assert_eq!(
        state.handle_key(key(KeyCode::Char('M'))),
        UserAction::SetMouseCapture(true)
    );
    assert!(state.mouse_enabled);
    assert_eq!(
        state.banner.as_ref().map(|b| b.tone),
        Some(BannerTone::Info)
    );

    // Inside active filter input, `M` appends 'M' to filter_text without toggling mouse.
    state.handle_key(key(KeyCode::Char('/')));
    assert!(state.filter_input_active);
    assert_eq!(state.handle_key(key(KeyCode::Char('M'))), UserAction::None);
    assert!(state.mouse_enabled);
    assert_eq!(state.filter_text, "M");

    // HitMap returns last-pushed overlapping HitTarget and None outside bounds.
    let mut hit_map = HitMap::default();
    let areas = compute_layout(Rect::new(0, 0, 120, 36), &state);
    hit_map.reset(areas);
    hit_map.push(
        Rect::new(10, 5, 20, 10),
        HitTarget::FocusPane(FocusPane::Inspector),
    );
    hit_map.push(
        Rect::new(12, 6, 8, 1),
        HitTarget::TriggerKey(KeyAction::RunPlan),
    );
    hit_map.push(Rect::new(0, 0, 0, 5), HitTarget::ClearFilter);

    assert_eq!(
        hit_map.hit_test(15, 6),
        Some(&HitTarget::TriggerKey(KeyAction::RunPlan))
    );
    assert_eq!(
        hit_map.hit_test(15, 8),
        Some(&HitTarget::FocusPane(FocusPane::Inspector))
    );
    assert_eq!(hit_map.hit_test(9, 6), None);
    assert_eq!(hit_map.hit_test(30, 6), None);
    assert_eq!(hit_map.hit_test(0, 2), None);
    assert_eq!(
        hit_map.rects_for(|t| matches!(t, HitTarget::TriggerKey(KeyAction::RunPlan))),
        vec![Rect::new(12, 6, 8, 1)]
    );
    assert!(hit_map
        .rects_for(|t| matches!(t, HitTarget::ClearFilter))
        .is_empty());
}

fn render_with_buffer(
    state: &AppState,
    theme: &Theme,
    width: u16,
    height: u16,
) -> (String, ratatui::buffer::Buffer) {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal must construct");
    terminal
        .draw(|frame| render_ui(frame, state, theme))
        .expect("draw must succeed");
    let buf = terminal.backend().buffer().clone();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    (out, buf)
}

fn make_finished_clean_state(mode: TuiMode) -> AppState {
    let mut cfg = load_and_validate("{}").expect("empty config");
    cfg.apt.enabled = true;
    cfg.dns.enabled = true;
    let mut state = AppState::new(
        mode,
        cfg,
        "Ubuntu 24.04 LTS".to_string(),
        sample_accounts(),
        vec!["alice".to_string()],
        Vec::new(),
        Vec::new(),
        Some(PathBuf::from("/opt/vm-init/logs/vm-init-test.log")),
        Some(PathBuf::from("/opt/vm-init/config/vm-init.yml")),
        "vm-init".to_string(),
        Some(Duration::from_secs(120)),
        Redactor::default(),
    );
    let phase = match mode {
        TuiMode::Plan => RunPhase::Planning,
        TuiMode::Status => RunPhase::Verifying,
        _ => RunPhase::Applying,
    };
    let run_mode = mode.run_mode();
    state.prepare_for_run(phase, None);
    state.apply_summary(&dummy_summary(
        run_mode,
        vec![
            ModuleRunRecord {
                module: ModuleId::Apt,
                status: ModuleStatus::Ok,
                detail: "ready".to_string(),
                elapsed_ms: 400,
                last_outcome: "ok".to_string(),
            },
            ModuleRunRecord {
                module: ModuleId::Dns,
                status: ModuleStatus::Ok,
                detail: "ready".to_string(),
                elapsed_ms: 300,
                last_outcome: "ok".to_string(),
            },
        ],
        0,
    ));
    state
}

#[test]
fn finished_state_renders_banner_header_pill_run_log_and_pinned_quit_across_outcomes_tiers_and_themes(
) {
    let theme = Theme::midnight_cobalt();

    // 1. Clean Apply (Success): early sweep border pulse (t < 0.35), then settled theme.ok.
    let mut success = make_finished_clean_state(TuiMode::Apply);
    assert_eq!(success.finish_outcome(), FinishOutcome::Success);
    let (_early_screen, early_buf) = render_with_buffer(&success, &theme, 130, 36);
    assert_eq!(
        early_buf[(0, 0)].fg,
        theme.fg,
        "header border must pulse with theme.fg during early sweep"
    );
    assert!(
        early_buf[(0, 0)]
            .modifier
            .contains(ratatui::style::Modifier::BOLD),
        "header border pulse must be BOLD during early sweep"
    );

    success.tick(Duration::from_millis(1600));
    assert!(success.finish_anim.is_none());
    success.activity_collapse = CollapseState::PinnedExpanded;
    let (succ_screen, succ_buf) = render_with_buffer(&success, &theme, 130, 36);
    assert!(
        succ_screen.contains("✔ DONE"),
        "expected '✔ DONE' in header:\n{succ_screen}"
    );
    assert_eq!(succ_buf[(0, 0)].fg, theme.ok);
    assert!(
        succ_screen.contains("Run Log (finished)"),
        "expected expanded 'Run Log (finished)':\n{succ_screen}"
    );
    assert!(
        succ_screen.contains("APPLY COMPLETE"),
        "expected 'APPLY COMPLETE' in Finish Banner:\n{succ_screen}"
    );
    assert!(succ_screen.contains("M ") && succ_screen.contains("Mouse"));

    // Collapsed Run Log shows `Run Log (finished ·`
    success.activity_collapse = CollapseState::PinnedCollapsed;
    let collapsed_screen = render_to_string(&success, &theme, 130, 36);
    assert!(
        collapsed_screen.contains("Run Log (finished ·"),
        "expected collapsed 'Run Log (finished ·':\n{collapsed_screen}"
    );

    // Idle Setup still shows `Live Activity`
    let idle_setup = make_state(TuiMode::Setup);
    let idle_screen = render_to_string(&idle_setup, &theme, 130, 36);
    assert!(
        idle_screen.contains("Live Activity"),
        "idle Setup must keep 'Live Activity':\n{idle_screen}"
    );

    // 2. Apply with drift (Attention): banner visible above BOTH drift diff and summary.
    let mut drift = make_finished_clean_state(TuiMode::Apply);
    let ufw_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Ufw)
        .expect("ufw index");
    drift.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "/etc/ufw/ufw.conf".to_string(),
        resource: "/etc/ufw/ufw.conf".to_string(),
        acceptable: true,
        details: vm_init::reconcile::DriftDetails::default(),
        expected: "IPV6=yes".to_string(),
        observed: "IPV6=no".to_string(),
        reason: "local change".to_string(),
    });
    drift.selected_module_idx = ufw_idx;
    drift.tick(Duration::from_millis(1600));
    assert_eq!(drift.finish_outcome(), FinishOutcome::Attention);
    assert!(drift.is_showing_selected_drift());

    let (drift_screen, drift_buf) = render_with_buffer(&drift, &theme, 130, 36);
    assert!(
        drift_screen.contains("▲ DONE · 1 DRIFT"),
        "expected '▲ DONE · 1 DRIFT' in header:\n{drift_screen}"
    );
    assert_eq!(drift_buf[(0, 0)].fg, theme.warn);
    assert!(
        drift_screen.contains("Esc Summary"),
        "expected '[ Esc Summary ]' in Finish Banner above drift view:\n{drift_screen}"
    );
    assert!(
        drift_screen.contains("q Quit"),
        "expected '[ q Quit ]' in Finish Banner above drift view:\n{drift_screen}"
    );
    assert!(
        drift_screen.contains("- IPV6=yes") && drift_screen.contains("+ IPV6=no"),
        "expected drift diff lines alongside Finish Banner:\n{drift_screen}"
    );
    let banner_pos = drift_screen
        .find("Esc Summary")
        .expect("Esc Summary present");
    let diff_pos = drift_screen.find("- IPV6=yes").expect("- IPV6=yes present");
    assert!(
        banner_pos < diff_pos,
        "Finish Banner must appear above drift diff"
    );

    // Dismiss drift view with Esc -> summary view still shows Finish Banner with `[ d Drift ]`.
    drift.handle_key(key(KeyCode::Esc));
    assert!(!drift.is_showing_selected_drift());
    let drift_summary_screen = render_to_string(&drift, &theme, 130, 36);
    assert!(drift_summary_screen.contains("APPLY COMPLETE (DRIFT)"));
    assert!(drift_summary_screen.contains("d Drift"));
    assert!(drift_summary_screen.contains("q Quit"));

    // 3. Apply with failure (Failed) and --fail-fast (2/4 -> 50%, never 100%).
    let mut ff_cfg = load_and_validate("{}").expect("empty config");
    ff_cfg.apt.enabled = true;
    ff_cfg.dns.enabled = true;
    ff_cfg.ufw.enabled = true;
    ff_cfg.shell.enabled = true;
    let mut failed = AppState::new(
        TuiMode::Apply,
        ff_cfg,
        "Ubuntu 24.04 LTS".to_string(),
        sample_accounts(),
        vec!["alice".to_string()],
        Vec::new(),
        Vec::new(),
        Some(PathBuf::from("/opt/vm-init/logs/vm-init-test.log")),
        Some(PathBuf::from("/opt/vm-init/config/vm-init.yml")),
        "vm-init".to_string(),
        None,
        Redactor::default(),
    );
    failed.prepare_for_run(RunPhase::Applying, None);
    let mut ff_sum = dummy_summary(
        RunMode::Apply,
        vec![
            ModuleRunRecord {
                module: ModuleId::Apt,
                status: ModuleStatus::Ok,
                detail: "ok".to_string(),
                elapsed_ms: 100,
                last_outcome: "ok".to_string(),
            },
            ModuleRunRecord {
                module: ModuleId::Dns,
                status: ModuleStatus::Failed,
                detail: "dns failed".to_string(),
                elapsed_ms: 120,
                last_outcome: "failed".to_string(),
            },
            ModuleRunRecord {
                module: ModuleId::Ufw,
                status: ModuleStatus::NotRun,
                detail: "fail-fast".to_string(),
                elapsed_ms: 0,
                last_outcome: String::new(),
            },
            ModuleRunRecord {
                module: ModuleId::Shell,
                status: ModuleStatus::NotRun,
                detail: "fail-fast".to_string(),
                elapsed_ms: 0,
                last_outcome: String::new(),
            },
        ],
        1,
    );
    ff_sum.failed_modules = vec![ModuleId::Dns];
    failed.apply_summary(&ff_sum);
    failed.tick(Duration::from_millis(1600));
    assert_eq!(failed.completion_percent(), 50);
    let (fail_screen, fail_buf) = render_with_buffer(&failed, &theme, 130, 36);
    assert!(
        fail_screen.contains("✘ FAILED"),
        "expected '✘ FAILED' in header:\n{fail_screen}"
    );
    assert_eq!(fail_buf[(0, 0)].fg, theme.err);
    assert!(
        fail_screen.contains("50%"),
        "expected '50%' for --fail-fast run:\n{fail_screen}"
    );
    assert!(
        !fail_screen.contains("100%"),
        "must never display '100%' for --fail-fast 2/4 run:\n{fail_screen}"
    );
    assert!(
        fail_screen.contains("R Repair"),
        "expected '[ R Repair ]' in Finish Banner:\n{fail_screen}"
    );

    // 4. Finished Plan (`✔ PLAN DONE`) and Status (`VERIFY COMPLETE`).
    let mut plan = make_finished_clean_state(TuiMode::Plan);
    plan.tick(Duration::from_millis(1600));
    let plan_screen = render_to_string(&plan, &theme, 130, 36);
    assert!(
        plan_screen.contains("✔ PLAN DONE"),
        "expected '✔ PLAN DONE' in header:\n{plan_screen}"
    );

    let mut status = make_finished_clean_state(TuiMode::Status);
    status.tick(Duration::from_millis(1600));
    let status_screen = render_to_string(&status, &theme, 130, 36);
    assert!(
        status_screen.contains("VERIFY COMPLETE"),
        "expected 'VERIFY COMPLETE' in Finish Banner:\n{status_screen}"
    );

    // 5. Compact 40x12 footer pins q + Quit and shows M Copy when mouse disabled.
    let mut copy_state = make_finished_clean_state(TuiMode::Apply).with_mouse_enabled(false);
    copy_state.tick(Duration::from_millis(1600));
    let compact_footer_screen = render_to_string(&copy_state, &theme, 40, 12);
    let compact_footer_line = compact_footer_screen
        .lines()
        .last()
        .expect("compact footer row");
    assert!(
        compact_footer_line.contains('q') && compact_footer_line.contains("Quit"),
        "compact 40x12 footer must keep q Quit visible: {compact_footer_line:?}"
    );
    assert!(
        compact_footer_line.contains('M') && compact_footer_line.contains("Copy"),
        "footer must show M Copy when mouse_enabled == false: {compact_footer_line:?}"
    );

    // Also verify Medium 95x24 footer shows M Mouse when enabled and separate i Insp / l Log.
    let med_screen = render_to_string(&success, &theme, 95, 24);
    let med_footer_line = med_screen.lines().last().expect("medium footer row");
    assert!(med_footer_line.contains("Insp") && med_footer_line.contains("Log"));
    assert!(med_footer_line.contains('M') && med_footer_line.contains("Mouse"));

    // 6. Sweep (t = 0.4) and settled renders across Ansi16 and NoColor at 130x36, 95x24, 40x12.
    for test_theme in [Theme::ansi16(), Theme::no_color()] {
        for &(w, h) in &[(130u16, 36u16), (95u16, 24u16), (40u16, 12u16)] {
            let mut sweep_state = make_finished_clean_state(TuiMode::Apply);
            sweep_state.tick(Duration::from_millis(600)); // t = 0.4
            assert!(sweep_state.finish_anim.is_some());
            let (s_sweep, buf_sweep) = render_with_buffer(&sweep_state, &test_theme, w, h);
            assert_eq!(buf_sweep.area.width, w);
            assert_eq!(buf_sweep.area.height, h);

            let mut settled_state = make_finished_clean_state(TuiMode::Apply);
            settled_state.tick(Duration::from_millis(1600));
            assert!(settled_state.finish_anim.is_none());
            let (s_settled, buf_settled) = render_with_buffer(&settled_state, &test_theme, w, h);
            assert_eq!(buf_settled.area.width, w);
            assert_eq!(buf_settled.area.height, h);

            if test_theme.is_no_color {
                for y in 0..h {
                    for x in 0..w {
                        assert_eq!(
                            buf_sweep[(x, y)].fg,
                            Color::Reset,
                            "NoColor sweep cell ({x},{y}) fg must be Reset"
                        );
                        assert_eq!(
                            buf_sweep[(x, y)].bg,
                            Color::Reset,
                            "NoColor sweep cell ({x},{y}) bg must be Reset"
                        );
                        assert_eq!(
                            buf_settled[(x, y)].fg,
                            Color::Reset,
                            "NoColor settled cell ({x},{y}) fg must be Reset"
                        );
                        assert_eq!(
                            buf_settled[(x, y)].bg,
                            Color::Reset,
                            "NoColor settled cell ({x},{y}) bg must be Reset"
                        );
                    }
                }
            }
            if (w, h) == (40, 12) {
                assert!(
                    s_settled.contains("APPLY DONE") && s_settled.contains("q Quit"),
                    "40x12 settled Inspector must show 1-row Finish Banner:\n{s_settled}"
                );
            }
            assert_ne!(
                buf_sweep, buf_settled,
                "{:?} {w}x{h} sweep (t=0.4) must differ visibly from settled buffer",
                test_theme.id
            );
            assert!(!s_sweep.is_empty() && !s_settled.is_empty());
        }
    }
}

#[test]
fn inspector_scroll_clamps_to_exact_rendered_height() {
    let theme = Theme::midnight_cobalt();
    let mut state = make_finished_clean_state(TuiMode::Apply);
    state.tick(Duration::from_millis(1600));

    let expected_lines: Vec<String> = (1..=45)
        .map(|i| format!("setting_{i}=expected_value_{i}_with_extra_padding"))
        .collect();
    let observed_lines: Vec<String> = (1..=45)
        .map(|i| format!("setting_{i}=observed_value_{i}_with_extra_padding"))
        .collect();
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "/etc/ufw/long.conf".to_string(),
        resource: "/etc/ufw/long.conf".to_string(),
        acceptable: true,
        details: vm_init::reconcile::DriftDetails::default(),
        expected: expected_lines.join("\n"),
        observed: observed_lines.join("\n"),
        reason: "local change".to_string(),
    });
    state.selected_module_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Ufw)
        .expect("ufw index");
    state.focus = FocusPane::Inspector;

    // Initial render computes exact max_scroll for 80x20.
    let _ = render_to_string(&state, &theme, 80, 20);
    let max_scroll = state.last_inspector_max_scroll.get();
    assert!(max_scroll > 0, "long drift diff must be scrollable");
    assert!(
        max_scroll < u16::MAX,
        "render_inspector must record exact max_scroll, not sentinel u16::MAX"
    );

    // Force inspector_scroll way past the end and re-render.
    state.inspector_scroll = 1000;
    let scrolled_screen = render_to_string(&state, &theme, 80, 20);
    assert_eq!(state.last_inspector_max_scroll.get(), max_scroll);
    assert!(
        scrolled_screen.contains("setting_45") || scrolled_screen.contains("Keep for session"),
        "clamped scroll must keep tail of content visible:\n{scrolled_screen}"
    );

    // Subsequent scroll-down / PageDown clamps state.inspector_scroll <= last_inspector_max_scroll.
    state.inspector_scroll = 1000;
    state.handle_key(key(KeyCode::Down));
    assert!(
        state.inspector_scroll <= state.last_inspector_max_scroll.get(),
        "Down must clamp inspector_scroll ({}) <= max_scroll ({})",
        state.inspector_scroll,
        state.last_inspector_max_scroll.get()
    );
    state.inspector_scroll = 1000;
    state.handle_key(key(KeyCode::PageDown));
    assert!(
        state.inspector_scroll <= state.last_inspector_max_scroll.get(),
        "PageDown must clamp inspector_scroll ({}) <= max_scroll ({})",
        state.inspector_scroll,
        state.last_inspector_max_scroll.get()
    );
}

#[test]
fn finish_bar_spans_and_glyph_animate_deterministically_across_themes() {
    use ratatui::style::Modifier;
    use vm_init::tui::widgets::{finish_bar_spans, finish_glyph};

    // finish_glyph: spinner frames for p < 0.20, settled outcome glyph afterward.
    assert_eq!(finish_glyph(FinishOutcome::Success, Some(0.0), 0), "⠹");
    assert_eq!(finish_glyph(FinishOutcome::Success, Some(0.10), 0), "⠼");
    assert_eq!(finish_glyph(FinishOutcome::Success, Some(0.18), 0), "⠦");
    assert_eq!(finish_glyph(FinishOutcome::Success, Some(0.20), 0), "✔");
    assert_eq!(finish_glyph(FinishOutcome::Attention, Some(0.20), 0), "▲");
    assert_eq!(finish_glyph(FinishOutcome::Failed, Some(0.20), 0), "✘");
    assert_eq!(finish_glyph(FinishOutcome::Success, None, 0), "✔");
    assert_eq!(finish_glyph(FinishOutcome::Attention, None, 0), "▲");
    assert_eq!(finish_glyph(FinishOutcome::Failed, None, 0), "✘");

    // finish_bar_spans (truecolor): wave progresses left-to-right from p=0.2 to p=0.6.
    let tc = Theme::midnight_cobalt();
    let p_early = finish_bar_spans(20, 100, tc.ok, Some(0.2), &tc);
    let p_late = finish_bar_spans(20, 100, tc.ok, Some(0.6), &tc);
    let settled_none = finish_bar_spans(20, 100, tc.ok, None, &tc);
    let settled_done = finish_bar_spans(20, 100, tc.ok, Some(0.80), &tc);

    let peak_idx = |spans: &[ratatui::text::Span<'static>]| -> usize {
        spans
            .iter()
            .enumerate()
            .max_by_key(|(_, s)| match s.style.fg {
                Some(Color::Rgb(r, g, b)) => u16::from(r) + u16::from(g) + u16::from(b),
                _ => 0,
            })
            .map(|(i, _)| i)
            .expect("non-empty spans")
    };
    let early_peak = peak_idx(&p_early);
    let late_peak = peak_idx(&p_late);
    assert!(
        late_peak > early_peak,
        "wave peak must move right from p=0.2 ({early_peak}) to p=0.6 ({late_peak})"
    );
    assert_ne!(p_early[early_peak].style.fg, Some(tc.ok));
    assert!(settled_none
        .iter()
        .all(|s| s.content == "█" && s.style.fg == Some(tc.ok)));
    assert_eq!(settled_none, settled_done);

    // Partial fill leaves unfilled tail cells as `░` with border fg.
    let partial = finish_bar_spans(20, 50, tc.err, None, &tc);
    assert!(partial[..10]
        .iter()
        .all(|s| s.content == "█" && s.style.fg == Some(tc.err)));
    assert!(partial[10..]
        .iter()
        .all(|s| s.content == "░" && s.style.fg == Some(tc.border)));

    // Ansi16: wave cells use Color::White + BOLD; settled cells use outcome_color.
    let ansi = Theme::ansi16();
    let ansi_sweep = finish_bar_spans(20, 100, ansi.ok, Some(0.4), &ansi);
    assert!(ansi_sweep.iter().any(|s| {
        s.content == "█"
            && s.style.fg == Some(Color::White)
            && s.style.add_modifier.contains(Modifier::BOLD)
    }));
    let ansi_settled = finish_bar_spans(20, 100, ansi.ok, None, &ansi);
    assert!(ansi_settled
        .iter()
        .all(|s| s.content == "█" && s.style.fg == Some(ansi.ok)));

    // NoColor: wave cells use ▓ + REVERSED; settled cells use █ + BOLD; unfilled use ░ + DIM.
    let nc = Theme::no_color();
    let nc_sweep = finish_bar_spans(20, 50, nc.ok, Some(0.4), &nc);
    assert!(nc_sweep[..10]
        .iter()
        .any(|s| s.content == "▓" && s.style.add_modifier.contains(Modifier::REVERSED)));
    assert!(nc_sweep[10..]
        .iter()
        .all(|s| s.content == "░" && s.style.add_modifier.contains(Modifier::DIM)));
    let nc_settled = finish_bar_spans(20, 50, nc.ok, Some(0.85), &nc);
    assert!(nc_settled[..10]
        .iter()
        .all(|s| s.content == "█" && s.style.add_modifier.contains(Modifier::BOLD)));
    assert!(nc_settled[10..]
        .iter()
        .all(|s| s.content == "░" && s.style.add_modifier.contains(Modifier::DIM)));
}

#[test]
fn wrap_line_exact_and_layout_chip_lines_preserve_bounds_styles_and_hit_rects() {
    use ratatui::style::Style;
    use ratatui::text::{Line, Span};
    use vm_init::tui::widgets::{layout_chip_lines, wrap_line_exact, ChipSpec};

    // wrap_line_exact: hard newlines preserve empty middle line.
    let hard = wrap_line_exact(Line::from(Span::raw("a\n\nb")), 10);
    let hard_texts: Vec<String> = hard.iter().map(ToString::to_string).collect();
    assert_eq!(hard_texts, vec!["a", "", "b"]);

    // wrap_line_exact: overlong single word splits character-by-character within width.
    let long = wrap_line_exact(Line::from(Span::raw("abcdefghijkl")), 5);
    let long_texts: Vec<String> = long.iter().map(ToString::to_string).collect();
    assert_eq!(long_texts, vec!["abcde", "fghij", "kl"]);
    assert!(long_texts.iter().all(|l| l.chars().count() <= 5));

    // wrap_line_exact: multi-span word wrap preserves per-span styles.
    let s1 = Style::default().fg(Color::Green);
    let s2 = Style::default().fg(Color::Yellow);
    let styled = wrap_line_exact(
        Line::from(vec![Span::styled("alpha ", s1), Span::styled("beta", s2)]),
        6,
    );
    assert_eq!(styled.len(), 2);
    assert_eq!(styled[0].spans[0].content.as_ref(), "alpha");
    assert_eq!(styled[0].spans[0].style, s1);
    assert_eq!(styled[1].spans[0].content.as_ref(), "beta");
    assert_eq!(styled[1].spans[0].style, s2);
    assert!(styled.iter().all(|l| l.to_string().chars().count() <= 6));

    // layout_chip_lines: wraps whole chips, respects gap_after, chunks oversized chips, emits exact Rects.
    let (chip_lines, hits) = layout_chip_lines(
        Some(("P: ".to_string(), s1)),
        vec![
            ChipSpec {
                label: "[one]".to_string(),
                style: s1,
                gap_after: 2,
                hit: Some(HitTarget::ToggleAccount("one".to_string())),
            },
            ChipSpec {
                label: "[two]".to_string(),
                style: s2,
                gap_after: 1,
                hit: Some(HitTarget::ToggleAccount("two".to_string())),
            },
            ChipSpec {
                label: "OVERLONGCHIP".to_string(),
                style: s1,
                gap_after: 0,
                hit: Some(HitTarget::TriggerKey(KeyAction::Quit)),
            },
        ],
        10,
        5,
        2,
    );
    let rendered: Vec<String> = chip_lines.iter().map(ToString::to_string).collect();
    assert_eq!(rendered, vec!["P: [one]", "[two]", "OVERLONGCH", "IP"]);
    assert!(rendered.iter().all(|l| l.chars().count() <= 10));
    assert_eq!(
        hits,
        vec![
            (
                Rect::new(5, 5, 5, 1),
                HitTarget::ToggleAccount("one".to_string())
            ),
            (
                Rect::new(2, 6, 5, 1),
                HitTarget::ToggleAccount("two".to_string())
            ),
            (
                Rect::new(2, 7, 10, 1),
                HitTarget::TriggerKey(KeyAction::Quit)
            ),
            (
                Rect::new(2, 8, 2, 1),
                HitTarget::TriggerKey(KeyAction::Quit)
            ),
        ]
    );

    // Same-line gap_after shifts the following chip's Rect.x by gap_after columns.
    let (gap_lines, gap_hits) = layout_chip_lines(
        None,
        vec![
            ChipSpec {
                label: "[a]".to_string(),
                style: s1,
                gap_after: 2,
                hit: Some(HitTarget::ToggleAccount("a".to_string())),
            },
            ChipSpec {
                label: "[b]".to_string(),
                style: s2,
                gap_after: 0,
                hit: Some(HitTarget::ToggleAccount("b".to_string())),
            },
        ],
        10,
        3,
        1,
    );
    assert_eq!(gap_lines.len(), 1);
    assert_eq!(gap_lines[0].to_string(), "[a]  [b]");
    assert_eq!(
        gap_hits,
        vec![
            (
                Rect::new(1, 3, 3, 1),
                HitTarget::ToggleAccount("a".to_string())
            ),
            (
                Rect::new(6, 3, 3, 1),
                HitTarget::ToggleAccount("b".to_string())
            ),
        ]
    );
}

fn buffer_slice_text(buf: &ratatui::buffer::Buffer, rect: Rect) -> String {
    let mut s = String::new();
    for y in rect.y..rect.bottom() {
        for x in rect.x..rect.right() {
            s.push_str(buf[(x, y)].symbol());
        }
    }
    s
}

#[test]
fn hit_map_registers_exact_rects_for_rail_headers_footer_and_setup_chips() {
    let theme = Theme::midnight_cobalt();
    let mut state = make_state(TuiMode::Setup);
    state.selected_module_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Shell)
        .expect("shell index");
    state.activity_collapse = CollapseState::PinnedExpanded;
    state.apply_event(&AppEvent::LogLine {
        module: Some(ModuleId::Apt),
        level: LogLevel::Info,
        message: "apt ready".to_string(),
    });
    state.filter_text = "apt".to_string();

    // Render Setup at 130x36 without a log path so all Setup footer pills (including `q Quit`) fit.
    state.log_path = None;
    let (_screen, buf) = render_with_buffer(&state, &theme, 130, 36);
    let hm = state.hit_map.borrow();
    let areas = hm.areas.clone().expect("render_ui must record areas");
    let rail = areas.modules_rail.expect("wide layout has rail");

    let assert_center_hits = |rect: Rect, expected: &HitTarget, label: &str| {
        assert!(rect.width > 0 && rect.height > 0, "{label} has empty rect");
        let cx = rect.x + rect.width / 2;
        let cy = rect.y + rect.height / 2;
        assert_eq!(
            hm.hit_test(cx, cy),
            Some(expected),
            "{label} center ({cx},{cy}) in {rect:?} must hit {expected:?}"
        );
    };

    // All 11 ModuleRow rects lie inside areas.modules_rail on distinct consecutive y rows.
    let mut prev_y: Option<u16> = None;
    for idx in 0..11 {
        let target = HitTarget::ModuleRow { index: idx };
        let rects = hm.rects_for(|t| *t == target);
        assert_eq!(rects.len(), 1, "expected 1 rect for {target:?}");
        let rect = rects[0];
        assert_contained(rail, rect, "module row");
        if let Some(py) = prev_y {
            assert_eq!(
                rect.y,
                py + 1,
                "module row {idx} must follow row {}",
                idx - 1
            );
        }
        prev_y = Some(rect.y);
        assert_center_hits(rect, &target, "module row");
        let row_text = buffer_slice_text(&buf, rect);
        assert!(
            row_text.contains(ModuleId::ALL[idx].as_str()),
            "module row {idx} text {row_text:?} must contain {}",
            ModuleId::ALL[idx].as_str()
        );
    }

    // Setup chips and controls.
    for (target, needle) in [
        (HitTarget::ToggleAccount("alice".to_string()), "alice"),
        (HitTarget::ToggleAccount("root".to_string()), "root"),
        (HitTarget::CycleAccounts, "Accounts [u]:"),
        (HitTarget::ToggleSelectedModule, "ON"),
        (HitTarget::TriggerKey(KeyAction::RunPlan), "p Plan"),
        (
            HitTarget::TriggerKey(KeyAction::SaveAndApply),
            "Enter Save & Apply",
        ),
        (HitTarget::TriggerKey(KeyAction::OpenEditor), "e Edit YAML"),
    ] {
        let rects = hm.rects_for(|t| *t == target);
        let in_inspector: Vec<Rect> = rects
            .into_iter()
            .filter(|r| !rects_overlap(*r, areas.footer) && !rects_overlap(*r, areas.activity_log))
            .collect();
        assert_eq!(
            in_inspector.len(),
            1,
            "expected 1 inspector rect for {target:?}, got {in_inspector:?}"
        );
        assert_contained(areas.inspector, in_inspector[0], needle);
        assert_center_hits(in_inspector[0], &target, needle);
        let text = buffer_slice_text(&buf, in_inspector[0]);
        assert!(
            text.contains(needle),
            "{target:?} rect {in_inspector:?} text {text:?} must contain {needle:?}"
        );
    }

    for idx in 0..5 {
        let target = HitTarget::ToggleQuickOption(idx);
        let rects = hm.rects_for(|t| *t == target);
        assert_eq!(rects.len(), 1, "expected 1 rect for {target:?}");
        assert_contained(areas.inspector, rects[0], "quick option");
        assert_center_hits(rects[0], &target, "quick option");
        let marker = format!("[{}]", idx + 1);
        let text = buffer_slice_text(&buf, rects[0]);
        assert!(
            text.contains(&marker),
            "quick option {idx} text {text:?} must contain {marker}"
        );
    }

    // Panel chrome hits.
    let insp_collapse = hm.rects_for(|t| *t == HitTarget::ToggleInspectorCollapse);
    assert!(
        insp_collapse.iter().any(|r| r.y == areas.inspector.y
            && r.x >= areas.inspector.x
            && r.right() <= areas.inspector.right()),
        "expected Inspector top-border collapse rect in {insp_collapse:?}"
    );
    let insp_header = insp_collapse
        .iter()
        .copied()
        .find(|r| r.y == areas.inspector.y)
        .expect("inspector header collapse rect");
    assert_center_hits(
        insp_header,
        &HitTarget::ToggleInspectorCollapse,
        "inspector header collapse",
    );

    let act_collapse = hm.rects_for(|t| *t == HitTarget::ToggleActivityCollapse);
    let act_header = act_collapse
        .iter()
        .copied()
        .find(|r| r.y == areas.activity_log.y)
        .expect("activity header collapse rect");
    assert_center_hits(
        act_header,
        &HitTarget::ToggleActivityCollapse,
        "activity header collapse",
    );

    let follow_rects = hm.rects_for(|t| *t == HitTarget::ToggleActivityFollow);
    assert_eq!(follow_rects.len(), 1, "expected 1 [FOLLOW] rect");
    assert_contained(areas.activity_log, follow_rects[0], "follow badge");
    assert_center_hits(
        follow_rects[0],
        &HitTarget::ToggleActivityFollow,
        "follow badge",
    );
    assert_eq!(buffer_slice_text(&buf, follow_rects[0]), "[FOLLOW]");

    let filter_focus_rects = hm.rects_for(|t| *t == HitTarget::FocusFilterInput);
    assert_eq!(filter_focus_rects.len(), 1, "expected 1 filter bar rect");
    assert_contained(areas.activity_log, filter_focus_rects[0], "filter bar");
    assert_eq!(
        hm.hit_test(filter_focus_rects[0].x + 1, filter_focus_rects[0].y),
        Some(&HitTarget::FocusFilterInput)
    );

    let clear_rects = hm.rects_for(|t| *t == HitTarget::ClearFilter);
    assert_eq!(clear_rects.len(), 1, "expected 1 Esc clear rect");
    assert_contained(filter_focus_rects[0], clear_rects[0], "Esc clear");
    assert_center_hits(clear_rects[0], &HitTarget::ClearFilter, "Esc clear");
    assert_eq!(buffer_slice_text(&buf, clear_rects[0]), "Esc clear");

    // Footer pills.
    for (target, needle) in [
        (HitTarget::TriggerKey(KeyAction::Quit), "q"),
        (HitTarget::TriggerKey(KeyAction::ToggleMouse), "M"),
        (HitTarget::ToggleInspectorCollapse, "Insp"),
        (HitTarget::ToggleActivityCollapse, "Log"),
    ] {
        let footer_rects: Vec<Rect> = hm
            .rects_for(|t| *t == target)
            .into_iter()
            .filter(|r| r.y == areas.footer.y)
            .collect();
        assert_eq!(
            footer_rects.len(),
            1,
            "expected 1 footer pill for {target:?}, got {footer_rects:?}"
        );
        assert_contained(areas.footer, footer_rects[0], needle);
        assert_center_hits(footer_rects[0], &target, needle);
        let text = buffer_slice_text(&buf, footer_rects[0]);
        assert!(
            text.contains(needle),
            "footer pill {target:?} text {text:?} must contain {needle:?}"
        );
    }

    drop(hm);

    // Filter input mode must NOT map `Enter Apply filter` to SaveAndApply, and must map `Esc Clear`.
    state.filter_input_active = true;
    let _ = render_with_buffer(&state, &theme, 130, 36);
    let hm_filter = state.hit_map.borrow();
    let f_areas = hm_filter.areas.clone().expect("areas");
    assert!(
        hm_filter
            .rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::SaveAndApply))
            .into_iter()
            .all(|r| r.y != f_areas.footer.y),
        "filter-mode footer `Enter Apply filter` must not trigger SaveAndApply"
    );
    let esc_footer: Vec<Rect> = hm_filter
        .rects_for(|t| *t == HitTarget::ClearFilter)
        .into_iter()
        .filter(|r| r.y == f_areas.footer.y)
        .collect();
    assert_eq!(
        esc_footer.len(),
        1,
        "filter-mode footer must register Esc Clear"
    );
    drop(hm_filter);

    // With a log path reserving right-side footer width at 130x36, clipped `q Quit` is not registered.
    state.filter_input_active = false;
    state.log_path = Some(PathBuf::from("/opt/vm-init/logs/vm-init-test.log"));
    let _ = render_with_buffer(&state, &theme, 130, 36);
    let hm_clipped = state.hit_map.borrow();
    let c_areas = hm_clipped.areas.clone().expect("areas");
    assert!(
        hm_clipped
            .rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::Quit))
            .into_iter()
            .all(|r| r.y != c_areas.footer.y),
        "clipped Setup footer `q Quit` must not register an unrendered hit rect"
    );
}

#[test]
fn hit_map_omits_config_toggles_in_readonly_pre_run_plan_mode() {
    let theme = Theme::midnight_cobalt();
    let mut plan = make_state(TuiMode::Plan);
    plan.selected_module_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Shell)
        .expect("shell index");
    assert!(plan.mode.is_readonly());
    assert!(plan.finish_summary.is_none());
    assert!(!plan.is_running());

    let (screen, _buf) = render_with_buffer(&plan, &theme, 130, 36);
    assert!(
        screen.contains("Accounts [u]:")
            && screen.contains("Options [o / 1-5]:")
            && screen.contains("Read-only mode"),
        "expected pre-run Plan mode to render build_setup_lines:\n{screen}"
    );

    let hm = plan.hit_map.borrow();
    assert!(
        hm.rects_for(|t| matches!(
            t,
            HitTarget::CycleAccounts
                | HitTarget::ToggleAccount(_)
                | HitTarget::ToggleSelectedModule
                | HitTarget::ToggleQuickOption(_)
        ))
        .is_empty(),
        "read-only Plan mode must not register config-toggle hit targets"
    );
    assert!(
        hm.rects_for(|t| matches!(
            t,
            HitTarget::TriggerKey(
                KeyAction::RunPlan | KeyAction::SaveAndApply | KeyAction::OpenEditor
            )
        ))
        .is_empty(),
        "read-only Plan mode must not register mutating setup action hit targets"
    );
}

#[test]
fn hit_map_handles_wrapped_and_scrolled_inspector_body_and_pinned_banner() {
    let theme = Theme::midnight_cobalt();
    let mut state = make_finished_clean_state(TuiMode::Apply);
    state.tick(Duration::from_millis(1600));
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "/etc/ufw/ufw.conf".to_string(),
        resource: "/etc/ufw/ufw.conf".to_string(),
        acceptable: true,
        details: vm_init::reconcile::DriftDetails::default(),
        expected: "IPV6=yes\nENABLED=yes".to_string(),
        observed: "IPV6=no\nENABLED=yes".to_string(),
        reason: "local change".to_string(),
    });
    // Add firewall countdown below drift action chips so body overflows by >= 3 rows even when
    // the action chips are visible at scroll 0.
    state.apply_event(&AppEvent::FirewallCountdown {
        seconds_remaining: 90,
        total_seconds: 120,
    });
    state.selected_module_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Ufw)
        .expect("ufw index");
    state.focus = FocusPane::Inspector;
    state.activity_collapse = CollapseState::PinnedCollapsed;

    state.inspector_scroll = 0;
    let (_s0, buf0) = render_with_buffer(&state, &theme, 80, 20);
    let (quit0, esc0, restore0, keep0, body_max0) = {
        let hm = state.hit_map.borrow();
        let areas = hm.areas.clone().expect("areas");
        let quit = hm
            .rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::Quit))
            .into_iter()
            .find(|r| r.y < areas.footer.y)
            .expect("banner quit rect at scroll 0");
        let esc = hm
            .rects_for(|t| *t == HitTarget::ShowSummary)
            .into_iter()
            .next()
            .expect("banner esc summary rect at scroll 0");
        let restore = hm
            .rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::RestoreModule))
            .into_iter()
            .find(|r| r.y < areas.footer.y)
            .expect("body restore rect at scroll 0");
        let keep = hm
            .rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::KeepDrift))
            .into_iter()
            .find(|r| r.y < areas.footer.y)
            .expect("body keep rect at scroll 0");
        assert!(buffer_slice_text(&buf0, quit).contains("q Quit"));
        assert!(buffer_slice_text(&buf0, esc).contains("Esc Summary"));
        assert!(buffer_slice_text(&buf0, restore).contains("r Restore config"));
        assert!(buffer_slice_text(&buf0, keep).contains("k Keep for session"));
        (
            quit,
            esc,
            restore,
            keep,
            state.last_inspector_max_scroll.get(),
        )
    };
    assert!(
        body_max0 >= 3,
        "drift + firewall countdown must scroll at least 3 rows at 80x20 (got max_scroll={body_max0})"
    );

    state.inspector_scroll = 3;
    let (_s3, buf3) = render_with_buffer(&state, &theme, 80, 20);
    {
        let hm = state.hit_map.borrow();
        let areas = hm.areas.clone().expect("areas");
        let quit3 = hm
            .rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::Quit))
            .into_iter()
            .find(|r| r.y < areas.footer.y)
            .expect("banner quit rect at scroll 3");
        let esc3 = hm
            .rects_for(|t| *t == HitTarget::ShowSummary)
            .into_iter()
            .next()
            .expect("banner esc summary rect at scroll 3");
        assert_eq!(quit3.y, quit0.y, "Finish Banner q Quit must stay pinned");
        assert_eq!(esc3.y, esc0.y, "Finish Banner Esc Summary must stay pinned");

        let restore3 = hm
            .rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::RestoreModule))
            .into_iter()
            .find(|r| r.y < areas.footer.y)
            .expect("body restore rect at scroll 3");
        let keep3 = hm
            .rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::KeepDrift))
            .into_iter()
            .find(|r| r.y < areas.footer.y)
            .expect("body keep rect at scroll 3");
        assert_eq!(
            restore3.y + 3,
            restore0.y,
            "Restore chip must shift upward by 3 rows when scrolled by 3"
        );
        assert_eq!(
            keep3.y + 3,
            keep0.y,
            "Keep chip must shift upward by 3 rows when scrolled by 3"
        );
        assert!(buffer_slice_text(&buf3, restore3).contains("r Restore config"));
        assert!(buffer_slice_text(&buf3, keep3).contains("k Keep for session"));
        assert_eq!(
            hm.hit_test(restore3.x + 1, restore3.y),
            Some(&HitTarget::TriggerKey(KeyAction::RestoreModule))
        );
        assert_eq!(
            hm.hit_test(keep3.x + 1, keep3.y),
            Some(&HitTarget::TriggerKey(KeyAction::KeepDrift))
        );
    }

    // Long drift diff at scroll 0 pushes body action chips below body_area -> absent from HitMap.
    let mut long_drift = make_finished_clean_state(TuiMode::Apply);
    long_drift.tick(Duration::from_millis(1600));
    let exp: Vec<String> = (1..=20).map(|i| format!("key_{i}=expected")).collect();
    let obs: Vec<String> = (1..=20).map(|i| format!("key_{i}=observed")).collect();
    long_drift.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "/etc/ufw/long.conf".to_string(),
        resource: "/etc/ufw/long.conf".to_string(),
        acceptable: true,
        details: vm_init::reconcile::DriftDetails::default(),
        expected: exp.join("\n"),
        observed: obs.join("\n"),
        reason: "local change".to_string(),
    });
    long_drift.selected_module_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Ufw)
        .expect("ufw index");
    long_drift.activity_collapse = CollapseState::PinnedCollapsed;
    let _ = render_with_buffer(&long_drift, &theme, 80, 20);
    {
        let hm = long_drift.hit_map.borrow();
        let areas = hm.areas.clone().expect("areas");
        assert!(
            hm.rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::RestoreModule))
                .into_iter()
                .all(|r| r.y == areas.footer.y),
            "off-screen body Restore chip must not be registered inside Inspector"
        );
        assert!(
            hm.rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::KeepDrift))
                .into_iter()
                .all(|r| r.y == areas.footer.y),
            "off-screen body Keep chip must not be registered inside Inspector"
        );
    }

    // Narrow Setup (80x20, shell selected with 5 quick options) wraps quick options across lines.
    let mut setup = make_state(TuiMode::Setup);
    setup.selected_module_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Shell)
        .expect("shell index");
    let (_ss, sbuf) = render_with_buffer(&setup, &theme, 80, 20);
    let hm = setup.hit_map.borrow();
    let areas = hm.areas.clone().expect("areas");
    let mut opt_rects = Vec::new();
    let mut opt_rows = std::collections::BTreeSet::new();
    for idx in 0..5 {
        let target = HitTarget::ToggleQuickOption(idx);
        let rects = hm.rects_for(|t| *t == target);
        assert_eq!(rects.len(), 1, "expected 1 rect for quick option {idx}");
        let r = rects[0];
        assert_contained(areas.inspector, r, "wrapped quick option");
        let text = buffer_slice_text(&sbuf, r);
        assert!(
            text.contains(&format!("[{}]", idx + 1)),
            "wrapped quick option {idx} text {text:?} must match rendered buffer"
        );
        assert_eq!(
            hm.hit_test(r.x + r.width / 2, r.y),
            Some(&target),
            "wrapped quick option {idx} must hit itself"
        );
        opt_rows.insert(r.y);
        opt_rects.push(r);
    }
    assert!(
        opt_rows.len() >= 2,
        "expected shell quick options to wrap across >= 2 lines at 80x20, got {opt_rects:?}"
    );
    for i in 0..opt_rects.len() {
        for j in (i + 1)..opt_rects.len() {
            assert!(
                !rects_overlap(opt_rects[i], opt_rects[j]),
                "quick options {i} and {j} overlap: {:?} vs {:?}",
                opt_rects[i],
                opt_rects[j]
            );
        }
    }
}

#[test]
fn hit_map_compact_overlay_occludes_underlying_panes_and_handles_scrolled_rows() {
    let theme = Theme::midnight_cobalt();

    // First verify 1-row Compact Finish Banner registers [ q Quit ] when no overlay is open.
    let mut compact_done = make_finished_clean_state(TuiMode::Apply);
    compact_done.tick(Duration::from_millis(1600));
    let (_cd_screen, cd_buf) = render_with_buffer(&compact_done, &theme, 40, 12);
    {
        let hm = compact_done.hit_map.borrow();
        let areas = hm.areas.clone().expect("areas");
        let banner_quit = hm
            .rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::Quit))
            .into_iter()
            .find(|r| r.y < areas.footer.y)
            .expect("1-row Compact Finish Banner must register q Quit");
        assert_contained(areas.inspector, banner_quit, "compact banner q Quit");
        assert!(buffer_slice_text(&cd_buf, banner_quit).contains("q Quit"));
        assert_eq!(
            hm.hit_test(banner_quit.x + banner_quit.width / 2, banner_quit.y),
            Some(&HitTarget::TriggerKey(KeyAction::Quit))
        );
    }

    // Now render Compact 40x12 Setup with overlay open and selected_module_idx = 10 (shell).
    let mut state = make_state(TuiMode::Setup);
    state.selected_module_idx = 10;
    state.show_compact_modules_overlay = true;
    let (_screen, buf) = render_with_buffer(&state, &theme, 40, 12);

    let hm = state.hit_map.borrow();
    let areas = hm.areas.clone().expect("areas");
    let overlay = areas.modules_overlay.expect("compact overlay active");

    // A coordinate outside overlay (e.g. left edge over Inspector content underneath) must dismiss.
    assert!(
        overlay.x > 0,
        "test requires margin outside overlay: {overlay:?}"
    );
    assert_eq!(
        hm.hit_test(0, areas.inspector.y + 1),
        Some(&HitTarget::DismissOverlay),
        "click outside compact overlay must hit DismissOverlay"
    );
    assert_eq!(
        hm.hit_test(0, areas.footer.y),
        Some(&HitTarget::DismissOverlay),
        "click on footer while overlay is open must hit DismissOverlay"
    );

    // Visible selected row (index 10 = shell) must be registered inside overlay and hit itself.
    let shell_rects = hm.rects_for(|t| *t == HitTarget::ModuleRow { index: 10 });
    assert_eq!(shell_rects.len(), 1, "selected shell row must be visible");
    assert_contained(overlay, shell_rects[0], "overlay shell row");
    assert!(
        buffer_slice_text(&buf, shell_rects[0]).contains("shell"),
        "overlay shell row text {:?} must contain 'shell'",
        buffer_slice_text(&buf, shell_rects[0])
    );
    assert_eq!(
        hm.hit_test(shell_rects[0].x + 2, shell_rects[0].y),
        Some(&HitTarget::ModuleRow { index: 10 })
    );

    // Scrolled-off top row (index 0 = apt) must NOT be in HitMap.
    assert!(
        hm.rects_for(|t| *t == HitTarget::ModuleRow { index: 0 })
            .is_empty(),
        "scrolled-off row 0 must not be registered inside compact overlay"
    );

    // `[m] close` badge on overlay top border hits ToggleModulesOverlay.
    let close_rects: Vec<Rect> = hm
        .rects_for(|t| *t == HitTarget::ToggleModulesOverlay)
        .into_iter()
        .filter(|r| r.y == overlay.y)
        .collect();
    assert_eq!(close_rects.len(), 1, "expected 1 [m] close rect on overlay");
    assert_eq!(buffer_slice_text(&buf, close_rects[0]).trim(), "[m] close");
    assert_eq!(
        hm.hit_test(
            close_rects[0].x + close_rects[0].width / 2,
            close_rects[0].y
        ),
        Some(&HitTarget::ToggleModulesOverlay)
    );
}

fn mouse_event(kind: MouseEventKind, col: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn left_click(col: u16, row: u16) -> MouseEvent {
    mouse_event(MouseEventKind::Down(MouseButton::Left), col, row)
}

fn right_click(col: u16, row: u16) -> MouseEvent {
    mouse_event(MouseEventKind::Down(MouseButton::Right), col, row)
}

fn rect_center(r: Rect) -> (u16, u16) {
    (r.x + r.width / 2, r.y + r.height / 2)
}

fn find_rect(state: &AppState, predicate: impl Fn(&HitTarget) -> bool, label: &str) -> Rect {
    let hm = state.hit_map.borrow();
    hm.rects_for(predicate)
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("expected hit rect for {label}"))
}

#[test]
fn mouse_setup_select_double_click_right_click_accounts_options_and_actions() {
    assert_eq!(DOUBLE_CLICK_WINDOW, Duration::from_millis(400));

    let theme = Theme::midnight_cobalt();
    let mut state = make_state(TuiMode::Setup);
    let _ = render_with_buffer(&state, &theme, 130, 36);

    let docker_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Docker)
        .expect("docker index");
    let yazi_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Yazi)
        .expect("yazi index");
    let shell_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Shell)
        .expect("shell index");

    assert!(!state.config.docker.enabled);
    assert!(!state.config.yazi.enabled);
    assert!(!state.config.shell.fisher);

    let docker_row = find_rect(
        &state,
        |t| *t == HitTarget::ModuleRow { index: docker_idx },
        "docker row",
    );
    let (dx, dy) = rect_center(docker_row);
    let t0 = Instant::now();

    // Single-click unselected `docker` rail row: selects without toggling.
    assert_eq!(
        state.handle_mouse_at(left_click(dx, dy), t0),
        UserAction::None
    );
    assert_eq!(state.selected_module_id(), ModuleId::Docker);
    assert!(!state.follow_active_module);
    assert!(!state.config.docker.enabled);
    assert!(!state.modules[docker_idx].enabled);

    // Second click within 200ms (same row): toggles `docker.enabled` to true and clears state.
    let t1 = t0 + Duration::from_millis(200);
    assert_eq!(
        state.handle_mouse_at(left_click(dx, dy), t1),
        UserAction::None
    );
    assert!(state.config.docker.enabled);
    assert!(state.modules[docker_idx].enabled);
    assert!(state.config_dirty);

    // Third click within 200ms of the second click must NOT double-toggle immediately.
    let t2 = t1 + Duration::from_millis(150);
    assert_eq!(
        state.handle_mouse_at(left_click(dx, dy), t2),
        UserAction::None
    );
    assert!(state.config.docker.enabled);

    // Click after 500ms (past 400ms window): selects without toggling.
    let t3 = t2 + Duration::from_millis(500);
    assert_eq!(
        state.handle_mouse_at(left_click(dx, dy), t3),
        UserAction::None
    );
    assert!(state.config.docker.enabled);

    // Right-click `yazi` rail row: clears filter input, selects, and toggles `yazi.enabled` immediately.
    let yazi_row = find_rect(
        &state,
        |t| *t == HitTarget::ModuleRow { index: yazi_idx },
        "yazi row",
    );
    let (yx, yy) = rect_center(yazi_row);
    state.filter_input_active = true;
    assert_eq!(
        state.handle_mouse_at(right_click(yx, yy), t3),
        UserAction::None
    );
    assert!(!state.filter_input_active);
    assert_eq!(state.selected_module_id(), ModuleId::Yazi);
    assert!(state.config.yazi.enabled);
    assert!(state.modules[yazi_idx].enabled);

    // Re-render and click Inspector ON/OFF badge (`ToggleSelectedModule`).
    let _ = render_with_buffer(&state, &theme, 130, 36);
    let insp_areas = state.hit_map.borrow().areas.clone().expect("areas");
    let badge_rect = find_rect(
        &state,
        |t| *t == HitTarget::ToggleSelectedModule,
        "inspector ON/OFF badge",
    );
    assert_contained(insp_areas.inspector, badge_rect, "inspector badge");
    let (bx, by) = rect_center(badge_rect);
    assert_eq!(
        state.handle_mouse_at(left_click(bx, by), t3),
        UserAction::None
    );
    assert!(!state.config.yazi.enabled);
    assert!(!state.modules[yazi_idx].enabled);

    // Click `root` account chip: adds "root" alongside "alice" preserving order.
    let _ = render_with_buffer(&state, &theme, 130, 36);
    let root_chip = find_rect(
        &state,
        |t| *t == HitTarget::ToggleAccount("root".to_string()),
        "root chip",
    );
    let (rx, ry) = rect_center(root_chip);
    assert_eq!(
        state.handle_mouse_at(left_click(rx, ry), t3),
        UserAction::None
    );
    assert_eq!(state.selected_users, vec!["alice", "root"]);
    assert_eq!(state.config.users, vec!["alice", "root"]);

    // Click `alice` account chip: removes "alice".
    let _ = render_with_buffer(&state, &theme, 130, 36);
    let alice_chip = find_rect(
        &state,
        |t| *t == HitTarget::ToggleAccount("alice".to_string()),
        "alice chip",
    );
    let (ax, ay) = rect_center(alice_chip);
    assert_eq!(
        state.handle_mouse_at(left_click(ax, ay), t3),
        UserAction::None
    );
    assert_eq!(state.selected_users, vec!["root"]);
    assert_eq!(state.config.users, vec!["root"]);

    // Click `root` (last remaining account): refuses removal and sets info banner.
    let _ = render_with_buffer(&state, &theme, 130, 36);
    let root_chip = find_rect(
        &state,
        |t| *t == HitTarget::ToggleAccount("root".to_string()),
        "root chip last",
    );
    let (rx, ry) = rect_center(root_chip);
    assert_eq!(
        state.handle_mouse_at(left_click(rx, ry), t3),
        UserAction::None
    );
    assert_eq!(state.selected_users, vec!["root"]);
    let banner = state.banner.as_ref().expect("info banner must be set");
    assert_eq!(banner.tone, BannerTone::Info);
    assert_eq!(
        banner.message,
        "At least one target account must stay selected"
    );

    // Re-adding "alice" via direct helper preserves `available_accounts` order.
    assert!(state.toggle_account_direct("alice"));
    assert_eq!(state.selected_users, vec!["alice", "root"]);

    // Select `shell` and click quick option chip `[2]` (`fisher`).
    let shell_row = find_rect(
        &state,
        |t| *t == HitTarget::ModuleRow { index: shell_idx },
        "shell row",
    );
    let (sx, sy) = rect_center(shell_row);
    state.handle_mouse_at(left_click(sx, sy), t3);
    assert_eq!(state.selected_module_id(), ModuleId::Shell);
    let _ = render_with_buffer(&state, &theme, 130, 36);
    let fisher_chip = find_rect(
        &state,
        |t| *t == HitTarget::ToggleQuickOption(1),
        "fisher option chip",
    );
    let (fx, fy) = rect_center(fisher_chip);
    assert_eq!(
        state.handle_mouse_at(left_click(fx, fy), t3),
        UserAction::None
    );
    assert!(state.config.shell.fisher);
    assert_eq!(state.selected_option_idx, 1);

    // Click Setup action buttons (`Plan`, `Save & Apply`, `Edit YAML`).
    let _ = render_with_buffer(&state, &theme, 130, 36);
    let footer_y = state
        .hit_map
        .borrow()
        .areas
        .clone()
        .expect("areas")
        .footer
        .y;
    for (action, expected) in [
        (KeyAction::RunPlan, UserAction::RunPlan),
        (KeyAction::SaveAndApply, UserAction::SaveAndApply),
        (KeyAction::OpenEditor, UserAction::OpenEditor),
    ] {
        let btn = {
            let hm = state.hit_map.borrow();
            hm.rects_for(|t| *t == HitTarget::TriggerKey(action))
                .into_iter()
                .find(|r| r.y < footer_y)
                .unwrap_or_else(|| panic!("expected inspector button for {action:?}"))
        };
        let (bx, by) = rect_center(btn);
        assert_eq!(state.handle_mouse_at(left_click(bx, by), t3), expected);
    }
}

#[test]
fn mouse_hover_scroll_folding_follow_filter_and_compact_overlay() {
    let theme = Theme::midnight_cobalt();
    let mut state = make_finished_clean_state(TuiMode::Apply);
    state.tick(Duration::from_millis(1600));
    state.activity_collapse = CollapseState::PinnedExpanded;
    state.focus = FocusPane::Modules;
    for i in 0..40 {
        state.apply_event(&AppEvent::LogLine {
            module: Some(ModuleId::Apt),
            level: LogLevel::Info,
            message: format!("log entry {i}"),
        });
    }
    // Add long drift diff so Inspector overflows vertically even with Activity expanded.
    let exp: Vec<String> = (1..=30).map(|i| format!("key_{i}=expected")).collect();
    let obs: Vec<String> = (1..=30).map(|i| format!("key_{i}=observed")).collect();
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "/etc/ufw/long.conf".to_string(),
        resource: "/etc/ufw/long.conf".to_string(),
        acceptable: true,
        details: vm_init::reconcile::DriftDetails::default(),
        expected: exp.join("\n"),
        observed: obs.join("\n"),
        reason: "local change".to_string(),
    });
    state.selected_module_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Ufw)
        .expect("ufw index");
    state.activity_follow = true;
    state.log_path = None;

    let _ = render_with_buffer(&state, &theme, 130, 36);
    let areas = state.hit_map.borrow().areas.clone().expect("areas");
    let rail = areas.modules_rail.expect("wide rail");
    let insp_max = state.last_inspector_max_scroll.get();
    let act_vp = state.last_activity_viewport_h.get();
    let act_max = state
        .filtered_activity_indices()
        .len()
        .saturating_sub(act_vp);
    assert!(insp_max >= 6, "expected scrollable inspector ({insp_max})");
    assert!(act_max >= 6, "expected scrollable activity ({act_max})");

    let t0 = Instant::now();
    // Hover-scroll Activity Log: scrolls by 3 lines, pauses follow, re-enables at bottom, no focus steal.
    let (ax, ay) = rect_center(areas.activity_log);
    state.handle_mouse_at(mouse_event(MouseEventKind::ScrollUp, ax, ay), t0);
    assert!(!state.activity_follow);
    assert_eq!(state.activity_scroll, act_max - 3);
    assert_eq!(state.focus, FocusPane::Modules);
    state.handle_mouse_at(mouse_event(MouseEventKind::ScrollDown, ax, ay), t0);
    assert!(state.activity_follow);
    assert_eq!(state.activity_scroll, act_max);
    assert_eq!(state.focus, FocusPane::Modules);

    // Hover-scroll Inspector: clamped to 0..=last_inspector_max_scroll, no focus steal.
    let (ix, iy) = rect_center(areas.inspector);
    state.handle_mouse_at(mouse_event(MouseEventKind::ScrollUp, ix, iy), t0);
    assert_eq!(state.inspector_scroll, 0);
    state.handle_mouse_at(mouse_event(MouseEventKind::ScrollDown, ix, iy), t0);
    assert_eq!(state.inspector_scroll, 3);
    for _ in 0..50 {
        state.handle_mouse_at(mouse_event(MouseEventKind::ScrollDown, ix, iy), t0);
    }
    assert_eq!(state.inspector_scroll, insp_max);
    assert_eq!(state.focus, FocusPane::Modules);

    // Hover-scroll Modules rail: clamped 0..=modules.len()-1 (no wrap-around).
    let (rx, ry) = rect_center(rail);
    state.selected_module_idx = 0;
    state.handle_mouse_at(mouse_event(MouseEventKind::ScrollUp, rx, ry), t0);
    assert_eq!(state.selected_module_idx, 0);
    assert!(!state.follow_active_module);
    state.handle_mouse_at(mouse_event(MouseEventKind::ScrollDown, rx, ry), t0);
    assert_eq!(state.selected_module_idx, 1);
    state.selected_module_idx = state.modules.len() - 1;
    state.handle_mouse_at(mouse_event(MouseEventKind::ScrollDown, rx, ry), t0);
    assert_eq!(state.selected_module_idx, state.modules.len() - 1);

    // Click `[FOLLOW]` badge toggles `activity_follow`.
    let _ = render_with_buffer(&state, &theme, 130, 36);
    let follow_rect = find_rect(
        &state,
        |t| *t == HitTarget::ToggleActivityFollow,
        "FOLLOW badge",
    );
    let (fx, fy) = rect_center(follow_rect);
    assert!(state.activity_follow);
    state.handle_mouse_at(left_click(fx, fy), t0);
    assert!(!state.activity_follow);
    state.handle_mouse_at(left_click(fx, fy), t0);
    assert!(state.activity_follow);

    // Click footer `/` Filter pill to activate `filter_input_active`, click filter bar to keep it
    // active, type filter, click outside to exit filter input and execute target click,
    // then click `Esc clear` to clear filter.
    let start_filter_rect = find_rect(
        &state,
        |t| *t == HitTarget::TriggerKey(KeyAction::StartFilter),
        "footer / Filter pill",
    );
    let (sfx, sfy) = rect_center(start_filter_rect);
    state.handle_mouse_at(left_click(sfx, sfy), t0);
    assert!(state.filter_input_active);
    assert_eq!(state.focus, FocusPane::ActivityLog);
    let _ = render_with_buffer(&state, &theme, 130, 36);
    let filter_rect = find_rect(&state, |t| *t == HitTarget::FocusFilterInput, "filter bar");
    state.handle_mouse_at(left_click(filter_rect.x + 1, filter_rect.y), t0);
    assert!(state.filter_input_active);
    for ch in "entry 1".chars() {
        state.handle_key(key(KeyCode::Char(ch)));
    }
    assert_eq!(state.filter_text, "entry 1");

    // Clicking a rail row exits `filter_input_active` AND selects that row.
    let apt_row = find_rect(
        &state,
        |t| *t == HitTarget::ModuleRow { index: 0 },
        "apt row",
    );
    let (aptx, apty) = rect_center(apt_row);
    state.handle_mouse_at(left_click(aptx, apty), t0);
    assert!(!state.filter_input_active);
    assert_eq!(state.selected_module_idx, 0);
    assert_eq!(state.focus, FocusPane::Modules);

    // Re-render with non-empty filter so `Esc clear` is registered, then click it.
    let _ = render_with_buffer(&state, &theme, 130, 36);
    let clear_rect = find_rect(&state, |t| *t == HitTarget::ClearFilter, "Esc clear");
    let (cx, cy) = rect_center(clear_rect);
    state.handle_mouse_at(left_click(cx, cy), t0);
    assert!(state.filter_text.is_empty());
    assert!(!state.filter_input_active);
    assert!(state.activity_follow);

    // Click Inspector header collapses and re-expands.
    let insp_header = {
        let hm = state.hit_map.borrow();
        let a = hm.areas.clone().expect("areas");
        hm.rects_for(|t| *t == HitTarget::ToggleInspectorCollapse)
            .into_iter()
            .find(|r| r.y == a.inspector.y)
            .expect("inspector header")
    };
    let (ihx, ihy) = rect_center(insp_header);
    state.handle_mouse_at(left_click(ihx, ihy), t0);
    assert!(!state.inspector_collapse.is_expanded());
    let _ = render_with_buffer(&state, &theme, 130, 36);
    let insp_collapsed = find_rect(
        &state,
        |t| *t == HitTarget::ToggleInspectorCollapse,
        "collapsed inspector bar",
    );
    let (icx, icy) = rect_center(insp_collapsed);
    state.handle_mouse_at(left_click(icx, icy), t0);
    assert!(state.inspector_collapse.is_expanded());

    // Click Activity header collapses and re-expands.
    let _ = render_with_buffer(&state, &theme, 130, 36);
    let act_header = {
        let hm = state.hit_map.borrow();
        let a = hm.areas.clone().expect("areas");
        hm.rects_for(|t| *t == HitTarget::ToggleActivityCollapse)
            .into_iter()
            .find(|r| r.y == a.activity_log.y)
            .expect("activity header")
    };
    let (ahx, ahy) = rect_center(act_header);
    state.handle_mouse_at(left_click(ahx, ahy), t0);
    assert!(!state.activity_collapse.is_expanded());
    let _ = render_with_buffer(&state, &theme, 130, 36);
    let act_collapsed = find_rect(
        &state,
        |t| *t == HitTarget::ToggleActivityCollapse,
        "collapsed activity bar",
    );
    let (acx, acy) = rect_center(act_collapsed);
    state.handle_mouse_at(left_click(acx, acy), t0);
    assert!(state.activity_collapse.is_expanded());

    // Compact 40x12 with overlay open: hover-scroll outside overlay does NOT scroll Inspector/Activity;
    // click outside overlay dismisses `show_compact_modules_overlay`.
    state.show_compact_modules_overlay = true;
    state.inspector_scroll = 2;
    state.activity_follow = false;
    state.activity_scroll = 5;
    let _ = render_with_buffer(&state, &theme, 40, 12);
    let c_areas = state.hit_map.borrow().areas.clone().expect("compact areas");
    let overlay = c_areas.modules_overlay.expect("overlay active");
    assert!(overlay.x > 0);

    // Outside overlay (left edge inside inspector/activity area).
    let outside_x = 0;
    let outside_y = c_areas.inspector.y + 1;
    state.handle_mouse_at(
        mouse_event(MouseEventKind::ScrollDown, outside_x, outside_y),
        t0,
    );
    state.handle_mouse_at(
        mouse_event(MouseEventKind::ScrollUp, outside_x, c_areas.activity_log.y),
        t0,
    );
    assert_eq!(state.inspector_scroll, 2);
    assert_eq!(state.activity_scroll, 5);
    assert!(!state.activity_follow);

    // Inside overlay: hover-scroll steps `selected_module_idx` clamped.
    let (ox, oy) = rect_center(overlay);
    state.selected_module_idx = 0;
    state.handle_mouse_at(mouse_event(MouseEventKind::ScrollUp, ox, oy), t0);
    assert_eq!(state.selected_module_idx, 0);
    state.handle_mouse_at(mouse_event(MouseEventKind::ScrollDown, ox, oy), t0);
    assert_eq!(state.selected_module_idx, 1);

    // Click outside overlay dismisses it.
    state.handle_mouse_at(left_click(outside_x, outside_y), t0);
    assert!(!state.show_compact_modules_overlay);
}

#[test]
fn mouse_readonly_finished_and_motion_safety() {
    let theme = Theme::midnight_cobalt();
    let t0 = Instant::now();

    for mode in [TuiMode::Plan, TuiMode::Status] {
        let mut state = make_state(mode);
        let ufw_idx = ModuleId::ALL
            .iter()
            .position(|&m| m == ModuleId::Ufw)
            .expect("ufw index");
        state.selected_module_idx = ufw_idx;
        state.apply_event(&AppEvent::ReconcileDiff {
            module: ModuleId::Ufw,
            key: "/etc/ufw/ufw.conf".to_string(),
            resource: "/etc/ufw/ufw.conf".to_string(),
            acceptable: true,
            details: vm_init::reconcile::DriftDetails::default(),
            expected: "IPV6=yes".to_string(),
            observed: "IPV6=no".to_string(),
            reason: "local change".to_string(),
        });
        state.apply_event(&AppEvent::Finished {
            exit_code: 0,
            summary: "Done".to_string(),
        });
        assert!(!state.config.ufw.enabled);

        let _ = render_with_buffer(&state, &theme, 130, 36);
        let ufw_row = find_rect(
            &state,
            |t| *t == HitTarget::ModuleRow { index: ufw_idx },
            "ufw row",
        );
        let (ux, uy) = rect_center(ufw_row);

        // Double-click and right-click on ModuleRow NEVER toggle enabled or mutate config.
        assert_eq!(
            state.handle_mouse_at(left_click(ux, uy), t0),
            UserAction::None
        );
        assert_eq!(
            state.handle_mouse_at(left_click(ux, uy), t0 + Duration::from_millis(150)),
            UserAction::None
        );
        assert_eq!(
            state.handle_mouse_at(right_click(ux, uy), t0 + Duration::from_millis(300)),
            UserAction::None
        );
        assert!(!state.config.ufw.enabled);
        assert!(!state.config_dirty);

        // Clicking `[ Esc Summary ]` switches drift view to summary and `[ d Drift ]` switches back.
        assert!(state.is_showing_selected_drift());
        let esc_sum = find_rect(&state, |t| *t == HitTarget::ShowSummary, "Esc Summary");
        let (ex, ey) = rect_center(esc_sum);
        assert_eq!(
            state.handle_mouse_at(left_click(ex, ey), t0),
            UserAction::None
        );
        assert!(!state.is_showing_selected_drift());
        assert!(state.drift_view_dismissed);

        let _ = render_with_buffer(&state, &theme, 130, 36);
        let drift_btn = find_rect(
            &state,
            |t| *t == HitTarget::TriggerKey(KeyAction::FocusDrift),
            "d Drift",
        );
        let (dx, dy) = rect_center(drift_btn);
        assert_eq!(
            state.handle_mouse_at(left_click(dx, dy), t0),
            UserAction::None
        );
        assert!(state.is_showing_selected_drift());
        assert!(!state.drift_view_dismissed);

        // Clicking `[ q Quit ]` returns UserAction::Quit(exit_code).
        let _ = render_with_buffer(&state, &theme, 130, 36);
        let quit_btn = find_rect(
            &state,
            |t| *t == HitTarget::TriggerKey(KeyAction::Quit),
            "q Quit",
        );
        let (qx, qy) = rect_center(quit_btn);
        assert_eq!(
            state.handle_mouse_at(left_click(qx, qy), t0),
            UserAction::Quit(0)
        );

        // Clicking `[ M Mouse ]` returns UserAction::SetMouseCapture(false).
        let mouse_btn = find_rect(
            &state,
            |t| *t == HitTarget::TriggerKey(KeyAction::ToggleMouse),
            "M Mouse",
        );
        let (mx, my) = rect_center(mouse_btn);
        assert_eq!(
            state.handle_mouse_at(left_click(mx, my), t0),
            UserAction::SetMouseCapture(false)
        );
        assert!(!state.mouse_enabled);

        // Clicking Restore or Apply (even if directly dispatched) shows read-only warning banner
        // and returns UserAction::None without mutating config.
        for (target, needle) in [
            (
                HitTarget::TriggerKey(KeyAction::RestoreModule),
                "Read-only mode",
            ),
            (
                HitTarget::TriggerKey(KeyAction::SaveAndApply),
                "Read-only mode",
            ),
        ] {
            state.banner = None;
            state
                .hit_map
                .borrow_mut()
                .push(Rect::new(0, 0, 1, 1), target);
            assert_eq!(
                state.handle_mouse_at(left_click(0, 0), t0),
                UserAction::None
            );
            let banner = state.banner.as_ref().expect("read-only warning banner");
            assert_eq!(banner.tone, BannerTone::Warn);
            assert!(banner.message.contains(needle), "{:?}", banner.message);
        }

        // Direct toggle HitTargets must also refuse to mutate in finished read-only modes.
        state
            .hit_map
            .borrow_mut()
            .push(Rect::new(0, 0, 1, 1), HitTarget::ToggleSelectedModule);
        state.handle_mouse_at(left_click(0, 0), t0);
        assert!(!state.config.ufw.enabled);
        assert!(!state.config_dirty);
    }

    // Motion / Drag / Up in Setup must NOT reset `idle_elapsed` or mutate state.
    let mut setup = make_state(TuiMode::Setup);
    let _ = render_with_buffer(&setup, &theme, 130, 36);
    setup.tick(Duration::from_secs(80));
    assert_eq!(setup.idle_elapsed, Duration::from_secs(80));
    let before_mod = setup.selected_module_idx;
    for kind in [
        MouseEventKind::Moved,
        MouseEventKind::Drag(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        assert_eq!(
            setup.handle_mouse_at(mouse_event(kind, 10, 10), t0),
            UserAction::None
        );
        assert_eq!(setup.idle_elapsed, Duration::from_secs(80));
        assert_eq!(setup.selected_module_idx, before_mod);
    }
    setup.handle_mouse_at(mouse_event(MouseEventKind::ScrollDown, 10, 10), t0);
    assert_eq!(setup.idle_elapsed, Duration::ZERO);
    setup.tick(Duration::from_secs(80));
    setup.handle_mouse_at(left_click(10, 10), t0);
    assert_eq!(setup.idle_elapsed, Duration::ZERO);

    // While `is_running()`: clicking Quit returns None; clicking `Ctrl+C Stop` cancels run.
    let mut running = make_state(TuiMode::Apply);
    running.apply_event(&AppEvent::ModuleStarted {
        module: ModuleId::Apt,
        index: 1,
        total: 3,
    });
    let _ = render_with_buffer(&running, &theme, 130, 36);
    running.hit_map.borrow_mut().push(
        Rect::new(0, 0, 1, 1),
        HitTarget::TriggerKey(KeyAction::Quit),
    );
    assert_eq!(
        running.handle_mouse_at(left_click(0, 0), t0),
        UserAction::None
    );
    let stop_btn = find_rect(
        &running,
        |t| *t == HitTarget::TriggerKey(KeyAction::CancelRun),
        "Ctrl+C Stop",
    );
    let (sx, sy) = rect_center(stop_btn);
    assert_eq!(
        running.handle_mouse_at(left_click(sx, sy), t0),
        UserAction::CancelRun
    );
    assert_eq!(running.phase, RunPhase::Stopping);
}

#[test]
fn worker_error_marks_run_finished_renders_chrome_and_produces_exit_recap() {
    let theme = Theme::midnight_cobalt();
    let mut state = make_state(TuiMode::Apply);
    state.active_only_override = Some(vec![ModuleId::Apt]);
    state.active_module = Some(ModuleId::Apt);
    state.progress = Some(vm_init::tui::state::ProgressState {
        module: Some(ModuleId::Apt),
        phase: Some("apt".to_string()),
        label: "Installing".to_string(),
        percent: Some(50),
        bytes_done: None,
        bytes_total: None,
        bytes_per_sec: None,
        eta_seconds: None,
    });
    state.activity_collapse = CollapseState::PinnedExpanded;

    state.apply_worker_error("Worker exited unexpectedly");

    assert!(state.is_finished());
    assert_eq!(state.phase, RunPhase::Failed);
    assert_eq!(state.exit_code, 1);
    assert_eq!(state.finish_outcome(), FinishOutcome::Failed);
    assert!(state.active_only_override.is_none());
    assert!(state.active_module.is_none());
    assert!(state.progress.is_none());
    assert_eq!(
        state.finish_anim.map(|a| a.outcome),
        Some(FinishOutcome::Failed)
    );
    assert_eq!(state.banner.as_ref().map(|b| b.tone), Some(BannerTone::Err));
    assert!(state
        .activity_logs
        .iter()
        .any(|e| e.level == LogLevel::Fail && e.message.contains("Worker exited unexpectedly")));

    // Second error does not re-trigger completed animation.
    state.tick(Duration::from_millis(1600));
    assert!(state.finish_anim.is_none());
    state.apply_worker_error("Secondary error");
    assert!(state.finish_anim.is_none());

    let (screen, _buf) = render_with_buffer(&state, &theme, 130, 36);
    assert!(
        screen.contains("APPLY FAILED"),
        "expected Finish Banner headline:\n{screen}"
    );
    assert!(
        screen.contains("Run Log (finished)"),
        "expected finished Activity Log title:\n{screen}"
    );
    assert!(
        screen.contains("q Quit"),
        "expected pinned q Quit button:\n{screen}"
    );

    let hm = state.hit_map.borrow();
    let areas = hm.areas.clone().expect("areas");
    assert!(
        hm.rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::Quit))
            .into_iter()
            .any(|r| r.y < areas.footer.y),
        "expected pinned q Quit hit rect in Inspector Finish Banner"
    );
    drop(hm);

    let recap = format_tui_exit_recap(&state, false, true).expect("worker error must emit recap");
    assert!(recap.contains("failed"), "recap missing failed: {recap}");
    assert!(
        recap.contains("/opt/vm-init/logs/vm-init-test.log"),
        "recap missing log path: {recap}"
    );

    // Worker error arriving while Stopping preserves Stopping phase and does not set has_finished_run.
    let mut stopping = make_state(TuiMode::Apply);
    stopping.phase = RunPhase::Stopping;
    stopping.apply_worker_error("Late worker error");
    assert_eq!(stopping.phase, RunPhase::Stopping);
    assert!(!stopping.has_finished_run);
    assert!(stopping.finish_anim.is_none());
}

#[test]
fn activity_log_narrow_title_does_not_register_occluded_follow_hit_box() {
    let theme = Theme::midnight_cobalt();
    let mut state = make_state(TuiMode::Apply);
    state.apply_worker_error("Worker exited unexpectedly");
    state.tick(Duration::from_millis(1600));
    state.activity_collapse = CollapseState::PinnedExpanded;

    // Compact 40x12: left title (" ▾ Run Log (finished) ", 22 chars) + right title
    // (" [FOLLOW] 1 · [l] collapse ", 27 chars) = 49 > border_inner_w (38).
    let (_screen, buf) = render_with_buffer(&state, &theme, 40, 12);
    let hm = state.hit_map.borrow();
    let areas = hm.areas.clone().expect("compact areas");
    let title_y = areas.activity_log.y;
    let border_row = buffer_slice_text(&buf, Rect::new(areas.activity_log.x, title_y, 40, 1));
    let needle = "Run Log (finished)";
    let start_col = border_row
        .find(needle)
        .map(|byte_idx| border_row[..byte_idx].chars().count() as u16)
        .unwrap_or_else(|| panic!("expected {needle:?} in border row {border_row:?}"));
    let title_w = needle.chars().count() as u16;
    for col in (areas.activity_log.x + start_col)..(areas.activity_log.x + start_col + title_w) {
        assert_eq!(
            hm.hit_test(col, title_y),
            Some(&HitTarget::ToggleActivityCollapse),
            "clicking visible {needle:?} at col {col} must collapse Activity Log, not toggle follow"
        );
    }
    assert!(
        hm.rects_for(|t| *t == HitTarget::ToggleActivityFollow)
            .is_empty(),
        "occluded [FOLLOW] badge must not register a hit box on Compact 40x12"
    );
    drop(hm);

    // Wide 130x36: plenty of border width, so [FOLLOW] hit box IS registered and accurate.
    let (_wide_screen, wide_buf) = render_with_buffer(&state, &theme, 130, 36);
    let hm_wide = state.hit_map.borrow();
    let follow_rects = hm_wide.rects_for(|t| *t == HitTarget::ToggleActivityFollow);
    assert_eq!(
        follow_rects.len(),
        1,
        "expected [FOLLOW] hit box on Wide 130x36"
    );
    assert_eq!(buffer_slice_text(&wide_buf, follow_rects[0]), "[FOLLOW]");
    let (fx, fy) = rect_center(follow_rects[0]);
    assert_eq!(
        hm_wide.hit_test(fx, fy),
        Some(&HitTarget::ToggleActivityFollow)
    );
}

#[test]
fn tui_drift_multi_resource_navigation_and_per_resource_keep_and_accept() {
    let mut state = make_state(TuiMode::Apply);
    state.prepare_for_run(RunPhase::Applying, None);
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Shell,
        key: "key_a".to_string(),
        resource: "alice shell".to_string(),
        expected: "fish".to_string(),
        observed: "bash".to_string(),
        reason: "local change".to_string(),
        acceptable: true,
        details: DriftDetails::default(),
    });
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Shell,
        key: "key_b".to_string(),
        resource: "bob shell".to_string(),
        expected: "fish".to_string(),
        observed: "zsh".to_string(),
        reason: "local change".to_string(),
        acceptable: true,
        details: DriftDetails::default(),
    });
    state.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Done".to_string(),
    });

    let shell_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Shell)
        .expect("shell");
    state.selected_module_idx = shell_idx;
    state.focus = FocusPane::Inspector;
    assert!(state.is_showing_selected_drift());
    assert_eq!(state.selected_drift_idx, 0);
    assert_eq!(state.unacknowledged_drift_count(), 2);

    // `]` advances selected_drift_idx from 0 to 1 and resets inspector_scroll.
    state.inspector_scroll = 7;
    assert_eq!(state.handle_key(key(KeyCode::Char(']'))), UserAction::None);
    assert_eq!(state.selected_drift_idx, 1);
    assert_eq!(state.inspector_scroll, 0);
    assert_eq!(
        state
            .selected_drift_for_current_module()
            .expect("selected drift")
            .key,
        "key_b"
    );

    // `[` wraps back to 0 (and pressing `[` again wraps to 1).
    state.inspector_scroll = 5;
    assert_eq!(state.handle_key(key(KeyCode::Char('['))), UserAction::None);
    assert_eq!(state.selected_drift_idx, 0);
    assert_eq!(state.inspector_scroll, 0);
    assert_eq!(state.handle_key(key(KeyCode::Char('['))), UserAction::None);
    assert_eq!(state.selected_drift_idx, 1);

    // Clicking HitTarget::SelectDriftResource(1) selects index 1 and resets scroll.
    state.selected_drift_idx = 0;
    state.inspector_scroll = 4;
    state
        .hit_map
        .borrow_mut()
        .push(Rect::new(2, 2, 10, 1), HitTarget::SelectDriftResource(1));
    assert_eq!(
        state.handle_mouse_at(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
            Instant::now(),
        ),
        UserAction::None
    );
    assert_eq!(state.selected_drift_idx, 1);
    assert_eq!(state.inspector_scroll, 0);

    // Pressing `a` returns AcceptDrift for key_b; `A` returns AcceptModuleDrifts(Shell).
    assert_eq!(
        state.handle_key(key(KeyCode::Char('a'))),
        UserAction::AcceptDrift {
            module: ModuleId::Shell,
            key: "key_b".to_string(),
        }
    );
    assert_eq!(
        state.handle_key(key(KeyCode::Char('A'))),
        UserAction::AcceptModuleDrifts(ModuleId::Shell)
    );

    // Pressing `k` marks ONLY the selected drift KeptSession and decrements count by 1.
    assert_eq!(state.handle_key(key(KeyCode::Char('k'))), UserAction::None);
    assert_eq!(state.unacknowledged_drift_count(), 1);
    let shell_drifts = state.drifts_for_module(ModuleId::Shell);
    assert_eq!(shell_drifts[0].key, "key_a");
    assert_eq!(shell_drifts[0].resolution, DriftResolution::Unresolved);
    assert_eq!(shell_drifts[1].key, "key_b");
    assert_eq!(shell_drifts[1].resolution, DriftResolution::KeptSession);
}

#[test]
fn tui_accept_drift_blocked_in_plan_and_setup_plan_preview_with_dirty_config() {
    let emit_shell_drift = |state: &mut AppState| {
        state.apply_event(&AppEvent::ReconcileDiff {
            module: ModuleId::Shell,
            key: "shell.account.a".to_string(),
            resource: "alice shell".to_string(),
            expected: "fish".to_string(),
            observed: "bash".to_string(),
            reason: "local change".to_string(),
            acceptable: true,
            details: DriftDetails::default(),
        });
    };
    let shell_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Shell)
        .expect("shell");

    // 1. TuiMode::Plan -> can_accept_drift() == false; `a` returns None with read-only + --accept-drift banner.
    let mut plan = make_state(TuiMode::Plan);
    plan.prepare_for_run(RunPhase::Planning, None);
    emit_shell_drift(&mut plan);
    plan.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Plan done".to_string(),
    });
    plan.selected_module_idx = shell_idx;
    assert!(plan.is_showing_selected_drift());
    assert!(!plan.can_accept_drift());
    assert_eq!(plan.handle_key(key(KeyCode::Char('a'))), UserAction::None);
    let plan_banner = plan.banner.as_ref().expect("plan banner");
    assert_eq!(plan_banner.tone, BannerTone::Warn);
    assert!(
        plan_banner.message.contains("read-only"),
        "expected read-only in banner: {}",
        plan_banner.message
    );
    assert!(
        plan_banner.message.contains("--accept-drift"),
        "expected --accept-drift in banner: {}",
        plan_banner.message
    );

    // 2. TuiMode::Setup after `p` plan preview with dirty config -> can_accept_drift() == false; `a` and `A` blocked.
    let mut setup = make_state(TuiMode::Setup);
    setup.config_dirty = true;
    setup.prepare_for_run(RunPhase::Planning, None);
    emit_shell_drift(&mut setup);
    setup.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Plan preview done".to_string(),
    });
    assert_eq!(setup.phase, RunPhase::Setup);
    assert!(setup.config_dirty);
    setup.selected_module_idx = shell_idx;
    setup.drift_view_active = true;
    assert!(setup.is_showing_selected_drift());
    assert!(!setup.can_accept_drift());
    assert_eq!(setup.handle_key(key(KeyCode::Char('a'))), UserAction::None);
    let setup_a_banner = setup.banner.as_ref().expect("setup banner after a");
    assert_eq!(setup_a_banner.tone, BannerTone::Warn);
    assert!(
        setup_a_banner.message.contains("Plan preview is read-only"),
        "unexpected banner: {}",
        setup_a_banner.message
    );
    assert!(setup_a_banner.message.contains("--accept-drift"));

    setup.banner = None;
    assert_eq!(setup.handle_key(key(KeyCode::Char('A'))), UserAction::None);
    let setup_big_a_banner = setup.banner.as_ref().expect("setup banner after A");
    assert_eq!(setup_big_a_banner.tone, BannerTone::Warn);
    assert!(
        setup_big_a_banner
            .message
            .contains("Plan preview is read-only"),
        "unexpected banner: {}",
        setup_big_a_banner.message
    );

    // 3. TuiMode::Apply after pressing `p` (last_run_mode == Some(RunMode::Plan)) -> can_accept_drift() == false.
    let mut apply_after_plan = make_state(TuiMode::Apply);
    apply_after_plan.prepare_for_run(RunPhase::Applying, None);
    apply_after_plan.apply_summary(&dummy_summary(RunMode::Apply, Vec::new(), 0));
    assert!(apply_after_plan.can_accept_drift());

    apply_after_plan.prepare_for_run(RunPhase::Planning, None);
    emit_shell_drift(&mut apply_after_plan);
    apply_after_plan.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Plan preview done".to_string(),
    });
    apply_after_plan.apply_summary(&dummy_summary(RunMode::Plan, Vec::new(), 0));
    assert_eq!(apply_after_plan.last_run_mode, Some(RunMode::Plan));
    assert!(!apply_after_plan.can_accept_drift());
    apply_after_plan.selected_module_idx = shell_idx;
    assert_eq!(
        apply_after_plan.handle_key(key(KeyCode::Char('a'))),
        UserAction::None
    );
    assert!(apply_after_plan
        .banner
        .as_ref()
        .is_some_and(|b| b.message.contains("read-only")));
}

#[test]
fn tui_accept_drift_gated_by_root_in_status_and_blocked_for_removal_drift() {
    let ufw_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Ufw)
        .expect("ufw");

    // 1. TuiMode::Status with is_root == false -> cannot accept; `a` shows sudo banner.
    let mut status_user = make_state(TuiMode::Status).with_is_root(false);
    status_user.prepare_for_run(RunPhase::Verifying, None);
    status_user.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "ufw".to_string(),
        resource: "ufw".to_string(),
        expected: "active".to_string(),
        observed: "inactive".to_string(),
        reason: "local change".to_string(),
        acceptable: true,
        details: DriftDetails::default(),
    });
    status_user.apply_event(&AppEvent::Finished {
        exit_code: 1,
        summary: "Drift".to_string(),
    });
    status_user.selected_module_idx = ufw_idx;
    assert!(!status_user.can_accept_drift());
    assert_eq!(
        status_user.handle_key(key(KeyCode::Char('a'))),
        UserAction::None
    );
    let sudo_banner = status_user.banner.as_ref().expect("sudo banner");
    assert_eq!(sudo_banner.tone, BannerTone::Warn);
    assert!(
        sudo_banner.message.contains("sudo"),
        "expected sudo guidance: {}",
        sudo_banner.message
    );
    assert!(sudo_banner.message.contains("--accept-drift"));

    // 2. TuiMode::Status with is_root == true -> can accept via `a`, but `r` stays disabled!
    let mut status_root = make_state(TuiMode::Status).with_is_root(true);
    status_root.prepare_for_run(RunPhase::Verifying, None);
    status_root.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "ufw".to_string(),
        resource: "ufw".to_string(),
        expected: "active".to_string(),
        observed: "inactive".to_string(),
        reason: "local change".to_string(),
        acceptable: true,
        details: DriftDetails::default(),
    });
    status_root.apply_event(&AppEvent::Finished {
        exit_code: 1,
        summary: "Drift".to_string(),
    });
    status_root.selected_module_idx = ufw_idx;
    assert!(status_root.can_accept_drift());
    assert_eq!(
        status_root.handle_key(key(KeyCode::Char('a'))),
        UserAction::AcceptDrift {
            module: ModuleId::Ufw,
            key: "ufw".to_string(),
        }
    );
    assert_eq!(
        status_root.handle_key(key(KeyCode::Char('r'))),
        UserAction::None
    );
    let restore_banner = status_root.banner.as_ref().expect("restore banner");
    assert_eq!(restore_banner.tone, BannerTone::Warn);
    assert!(restore_banner.message.contains("Read-only mode"));
    assert!(restore_banner.message.contains("--restore-config"));

    // 3. Removal drift (acceptable == false) in TuiMode::Apply -> cannot accept; `a` and `A` blocked.
    let mut removal = make_state(TuiMode::Apply);
    removal.prepare_for_run(RunPhase::Applying, None);
    removal.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "ufw".to_string(),
        resource: "ufw removal".to_string(),
        expected: "absent".to_string(),
        observed: "active".to_string(),
        reason: "local change".to_string(),
        acceptable: false,
        details: DriftDetails::default(),
    });
    removal.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Done".to_string(),
    });
    removal.selected_module_idx = ufw_idx;
    assert!(removal.can_accept_drift());
    let entry = removal
        .selected_drift_for_current_module()
        .expect("removal drift");
    assert!(!removal.can_accept_entry(entry));
    assert_eq!(
        removal.handle_key(key(KeyCode::Char('a'))),
        UserAction::None
    );
    let rm_banner = removal.banner.as_ref().expect("removal banner");
    assert_eq!(rm_banner.tone, BannerTone::Info);
    assert!(
        rm_banner
            .message
            .contains("Removal drift cannot be accepted"),
        "unexpected removal banner: {}",
        rm_banner.message
    );
    removal.banner = None;
    assert_eq!(
        removal.handle_key(key(KeyCode::Char('A'))),
        UserAction::None
    );
    assert!(removal
        .banner
        .as_ref()
        .is_some_and(|b| b.message.contains("Removal drift cannot be accepted")));
    assert!(!removal.has_unresolved_acceptable_drifts(ModuleId::Ufw));
    assert!(!removal.mark_drift_accepted(ModuleId::Ufw, "ufw"));
}

#[test]
fn tui_drift_deduplicates_by_module_and_key_and_sanitizes_details() {
    let mut state = make_state(TuiMode::Apply);
    state.prepare_for_run(RunPhase::Applying, None);

    // Same module and same resource label, but distinct keys -> both entries kept.
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Shell,
        key: "shell.account.1".to_string(),
        resource: "90-vm-init.fish".to_string(),
        expected: "a".to_string(),
        observed: "b".to_string(),
        reason: "local change".to_string(),
        acceptable: true,
        details: DriftDetails {
            fields: vec![DriftField {
                name: "\x1b[31mtoken\x1b[0m".to_string(),
                expected: "Bearer super_secret_token_12345".to_string(),
                observed: "\x1b[32msuper_secret_token_12345\x1b[0m".to_string(),
            }],
            files: vec![DriftFileDiff {
                path: "/tmp/\x1b[33mfile\x1b[0m".to_string(),
                expected_status: "text super_secret_token_12345".to_string(),
                observed_status: "\x1b[31mmodified\x1b[0m".to_string(),
                hunks: vec![DiffHunk {
                    header: "@@ -1,1 +1,1 @@ \x1b[36mctx\x1b[0m".to_string(),
                    lines: vec![
                        DiffLine::Context("ok super_secret_token_12345".to_string()),
                        DiffLine::Removed(
                            "\x1b[31mold super_secret_token_12345\x1b[0m".to_string(),
                        ),
                        DiffLine::Added("\x1b[32mnew super_secret_token_12345\x1b[0m".to_string()),
                    ],
                }],
                truncated: false,
            }],
            notes: vec!["note \x1b[1msecret=super_secret_token_12345\x1b[0m".to_string()],
        },
    });
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Shell,
        key: "shell.account.2".to_string(),
        resource: "90-vm-init.fish".to_string(),
        expected: "c".to_string(),
        observed: "d".to_string(),
        reason: "local change".to_string(),
        acceptable: true,
        details: DriftDetails::default(),
    });
    assert_eq!(state.drifts.len(), 2);

    // Re-emitting same (module, key) updates in place without duplicating.
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Shell,
        key: "shell.account.2".to_string(),
        resource: "90-vm-init.fish (updated)".to_string(),
        expected: "c2".to_string(),
        observed: "d2".to_string(),
        reason: "local change".to_string(),
        acceptable: true,
        details: DriftDetails::default(),
    });
    assert_eq!(state.drifts.len(), 2);
    assert_eq!(state.drifts[1].observed, "d2");
    assert_eq!(state.drifts[1].resource, "90-vm-init.fish (updated)");

    let d = &state.drifts[0].details;
    let rendered = format!("{d:?}");
    assert!(
        !rendered.contains("\x1b["),
        "ANSI escapes leaked into DriftDetails: {rendered}"
    );
    assert!(
        !rendered.contains("super_secret_token_12345"),
        "secret token leaked into DriftDetails: {rendered}"
    );
    assert!(rendered.contains("[redacted]"));

    assert!(state.has_unresolved_acceptable_drifts(ModuleId::Shell));
    assert!(state.mark_drift_accepted(ModuleId::Shell, "shell.account.1"));
    assert_eq!(
        state.drifts[0].resolution,
        DriftResolution::AcceptedPersisted
    );
    assert!(state.has_unresolved_acceptable_drifts(ModuleId::Shell));
    assert!(state.mark_drift_accepted(ModuleId::Shell, "shell.account.2"));
    assert!(!state.has_unresolved_acceptable_drifts(ModuleId::Shell));
    assert_eq!(state.unacknowledged_drift_count(), 0);
}

fn sample_layout(tmp: &TempDir) -> Layout {
    let prefix = tmp.path().join("opt-vm-init");
    let bin_dir = tmp.path().join("bin");
    Layout::new(prefix, bin_dir, false, None)
}

#[test]
fn tui_drift_inspector_renders_fields_hunks_resource_pills_and_action_chips_across_tiers() {
    let shell_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Shell)
        .expect("shell index");
    let mut state = make_finished_clean_state(TuiMode::Apply);
    state.tick(Duration::from_millis(1600));
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Shell,
        key: "shell.account.alice".to_string(),
        resource: "shell configuration for alice (/home/alice/.config/fish/conf.d/90-vm-init.fish)"
            .to_string(),
        expected: "expected-alice".to_string(),
        observed: "observed-alice".to_string(),
        reason: "local change or unverified previous configuration".to_string(),
        acceptable: true,
        details: DriftDetails {
            fields: vec![DriftField {
                name: "login_shell".to_string(),
                expected: "/usr/bin/fish".to_string(),
                observed: "/bin/bash".to_string(),
            }],
            files: vec![DriftFileDiff {
                path: "/home/alice/.config/fish/conf.d/90-vm-init.fish".to_string(),
                expected_status: "text (120 bytes)".to_string(),
                observed_status: "text (132 bytes)".to_string(),
                hunks: vec![DiffHunk {
                    header: "@@ -2,4 +2,5 @@".to_string(),
                    lines: vec![
                        DiffLine::Context("alias -- ll 'ls -ahlF'".to_string()),
                        DiffLine::Removed("alias -- cat 'batcat'".to_string()),
                        DiffLine::Added("alias -- cat 'bat --style=plain'".to_string()),
                    ],
                }],
                truncated: false,
            }],
            notes: vec!["local fish alias edit preserved".to_string()],
        },
    });
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Shell,
        key: "shell.account.bob".to_string(),
        resource: "shell configuration for bob (/home/bob/.config/fish/conf.d/90-vm-init.fish)"
            .to_string(),
        expected: "expected-bob".to_string(),
        observed: "observed-bob".to_string(),
        reason: "local change or unverified previous configuration".to_string(),
        acceptable: true,
        details: DriftDetails {
            fields: vec![DriftField {
                name: "login_shell".to_string(),
                expected: "/usr/bin/fish".to_string(),
                observed: "/bin/zsh".to_string(),
            }],
            files: Vec::new(),
            notes: Vec::new(),
        },
    });
    state.selected_module_idx = shell_idx;
    state.activity_collapse = CollapseState::PinnedCollapsed;
    assert!(state.is_showing_selected_drift());

    let cases = [
        (Theme::midnight_cobalt(), 120u16, 34u16, true),
        (Theme::catppuccin_mocha(), 90u16, 24u16, false),
        (Theme::nordic_slate(), 40u16, 12u16, false),
        (Theme::no_color(), 120u16, 34u16, true),
    ];

    for (theme, w, h, assert_full) in cases {
        let areas = compute_layout(Rect::new(0, 0, w, h), &state);
        assert_no_overlaps(&areas);
        let (screen, buf) = render_with_buffer(&state, &theme, w, h);

        if assert_full {
            for needle in [
                "Resources:",
                "Changes:",
                "login_shell",
                "/usr/bin/fish",
                "/bin/bash",
                "File: /home/alice/.config/fish/conf.d/90-vm-init.fish",
                "--- expected (vm-init.yml)",
                "+++ observed (on machine)",
                "@@ -",
                "- alias -- cat 'batcat'",
                "+ alias -- cat 'bat --style=plain'",
                "Notes:",
                "local fish alias edit preserved",
                "[ a Accept drift ]",
                "[ A Accept all (2) ]",
            ] {
                assert!(
                    screen.contains(needle),
                    "theme={:?} {w}x{h} missing {needle:?}:\n{screen}",
                    theme.id
                );
            }
            let hm = state.hit_map.borrow();
            assert!(
                !hm.rects_for(|t| *t == HitTarget::SelectDriftResource(0))
                    .is_empty(),
                "missing SelectDriftResource(0) hit rect"
            );
            assert!(
                !hm.rects_for(|t| *t == HitTarget::SelectDriftResource(1))
                    .is_empty(),
                "missing SelectDriftResource(1) hit rect"
            );
            assert!(
                !hm.rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::AcceptDrift))
                    .is_empty(),
                "missing AcceptDrift hit rect"
            );
            assert!(
                !hm.rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::AcceptModuleDrifts))
                    .is_empty(),
                "missing AcceptModuleDrifts hit rect"
            );
            let footer_line = screen.lines().last().expect("footer row");
            assert!(
                footer_line.contains("Accept") && footer_line.contains("Next"),
                "expected Accept & Next footer pills, got {footer_line:?}"
            );
            if theme.is_no_color {
                for y in 0..buf.area.height {
                    for x in 0..buf.area.width {
                        assert_eq!(buf[(x, y)].fg, Color::Reset);
                        assert_eq!(buf[(x, y)].bg, Color::Reset);
                    }
                }
            }
        } else {
            assert!(
                !screen.trim().is_empty(),
                "theme={:?} {w}x{h} produced empty frame",
                theme.id
            );
        }
    }
}

#[test]
fn tui_drift_inspector_hides_accept_chip_for_removal_drift_and_shows_guidance() {
    let ufw_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Ufw)
        .expect("ufw index");
    let mut state = make_finished_clean_state(TuiMode::Apply);
    state.tick(Duration::from_millis(1600));
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "ufw.rules".to_string(),
        resource: "ufw removal".to_string(),
        expected: "absent".to_string(),
        observed: "active".to_string(),
        reason: "local change".to_string(),
        acceptable: false,
        details: DriftDetails {
            fields: vec![DriftField {
                name: "firewall".to_string(),
                expected: "absent".to_string(),
                observed: "active".to_string(),
            }],
            files: Vec::new(),
            notes: Vec::new(),
        },
    });
    state.selected_module_idx = ufw_idx;
    state.activity_collapse = CollapseState::PinnedCollapsed;

    let (screen, _) = render_with_buffer(&state, &Theme::midnight_cobalt(), 120, 34);
    assert!(
        screen.contains("Removal drift cannot be accepted"),
        "expected removal drift guidance text:\n{screen}"
    );
    let hm = state.hit_map.borrow();
    assert!(
        hm.rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::AcceptDrift))
            .is_empty(),
        "removal drift must NOT register AcceptDrift hit target"
    );
    assert!(
        hm.rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::AcceptModuleDrifts))
            .is_empty(),
        "removal drift must NOT register AcceptModuleDrifts hit target"
    );
}

#[test]
fn tui_execute_accept_drift_lock_behavior_and_partial_vs_final_accept() {
    let tmp = TempDir::new().expect("tempdir");
    let layout = sample_layout(&tmp);
    fs::create_dir_all(&layout.state_dir).expect("create state_dir");
    let lock_path = layout.state_dir.join("run.lock");
    let mut log_sink: Option<LogFileSink> = None;

    // 1. Already holding run.lock (holds_run_lock = true, TuiMode::Apply): no self-deadlock,
    // partial accept returns None, final accept returns Some(RunMode::Apply).
    let external_lock = FileLock::try_acquire(&lock_path).expect("acquire external run.lock");
    let mut apply_state = make_finished_clean_state(TuiMode::Apply);
    apply_state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Shell,
        key: "shell.account.alice".to_string(),
        resource: "alice fish".to_string(),
        expected: "d1".to_string(),
        observed: "o1".to_string(),
        reason: "local change".to_string(),
        acceptable: true,
        details: DriftDetails::default(),
    });
    apply_state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Shell,
        key: "shell.account.bob".to_string(),
        resource: "bob fish".to_string(),
        expected: "d2".to_string(),
        observed: "o2".to_string(),
        reason: "local change".to_string(),
        acceptable: true,
        details: DriftDetails::default(),
    });

    let partial_res = execute_accept_drift_action(
        &mut apply_state,
        &layout,
        "run-apply-1",
        true,
        &mut log_sink,
        ModuleId::Shell,
        Some("shell.account.alice"),
    );
    assert_eq!(partial_res, None, "partial accept must stay in Inspector");
    let alice_path = layout
        .state_dir
        .join("baselines")
        .join("shell.account.alice.json");
    let alice_b: Baseline =
        serde_json::from_str(&fs::read_to_string(&alice_path).expect("read alice baseline"))
            .expect("parse alice baseline");
    assert!(alice_b.accepted_drift);
    assert_eq!(alice_b.desired, "d1");
    assert_eq!(alice_b.observed, "o1");
    assert_eq!(
        apply_state.drifts[0].resolution,
        DriftResolution::AcceptedPersisted
    );
    assert_eq!(
        apply_state.drifts[1].resolution,
        DriftResolution::Unresolved
    );

    let final_res = execute_accept_drift_action(
        &mut apply_state,
        &layout,
        "run-apply-1",
        true,
        &mut log_sink,
        ModuleId::Shell,
        Some("shell.account.bob"),
    );
    assert_eq!(
        final_res,
        Some(RunMode::Apply),
        "final accept in Apply mode must request single-module Apply re-run"
    );
    let bob_path = layout
        .state_dir
        .join("baselines")
        .join("shell.account.bob.json");
    let bob_b: Baseline =
        serde_json::from_str(&fs::read_to_string(&bob_path).expect("read bob baseline"))
            .expect("parse bob baseline");
    assert!(bob_b.accepted_drift);
    assert_eq!(bob_b.desired, "d2");
    assert_eq!(bob_b.observed, "o2");

    // 2. Root Status TUI (holds_run_lock = false) with busy run.lock -> None, no baseline, Err banner.
    let mut busy_status = make_finished_clean_state(TuiMode::Status).with_is_root(true);
    busy_status.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "ufw.rules".to_string(),
        resource: "ufw".to_string(),
        expected: "active".to_string(),
        observed: "inactive".to_string(),
        reason: "local change".to_string(),
        acceptable: true,
        details: DriftDetails::default(),
    });
    let busy_res = execute_accept_drift_action(
        &mut busy_status,
        &layout,
        "run-status-busy",
        false,
        &mut log_sink,
        ModuleId::Ufw,
        Some("ufw.rules"),
    );
    assert_eq!(busy_res, None);
    assert!(
        !layout
            .state_dir
            .join("baselines")
            .join("ufw.rules.json")
            .exists(),
        "busy run.lock must prevent baseline write"
    );
    assert_eq!(
        busy_status.drifts[0].resolution,
        DriftResolution::Unresolved
    );
    let err_banner = busy_status.banner.as_ref().expect("busy lock banner");
    assert_eq!(err_banner.tone, BannerTone::Err);
    assert!(
        err_banner.message.contains("run.lock"),
        "expected run.lock mention in banner: {}",
        err_banner.message
    );

    // 3. Root Status TUI (holds_run_lock = false) with free run.lock -> writes baseline,
    // releases lock immediately, returns Some(RunMode::Status).
    drop(external_lock);
    let free_res = execute_accept_drift_action(
        &mut busy_status,
        &layout,
        "run-status-free",
        false,
        &mut log_sink,
        ModuleId::Ufw,
        Some("ufw.rules"),
    );
    assert_eq!(free_res, Some(RunMode::Status));
    let ufw_b: Baseline = serde_json::from_str(
        &fs::read_to_string(layout.state_dir.join("baselines").join("ufw.rules.json"))
            .expect("read ufw baseline"),
    )
    .expect("parse ufw baseline");
    assert!(ufw_b.accepted_drift);
    let _reacquired =
        FileLock::try_acquire(&lock_path).expect("run.lock must be released immediately");
}

#[test]
fn tui_accept_drift_persists_inspected_snapshot_so_toctou_edit_redrifts() {
    let tmp = TempDir::new().expect("tempdir");
    let layout = sample_layout(&tmp);
    let mut log_sink: Option<LogFileSink> = None;

    let mut state = make_finished_clean_state(TuiMode::Apply);
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Fail2ban,
        key: "fail2ban.jail".to_string(),
        resource: "/etc/fail2ban/jail.local".to_string(),
        expected: "D1".to_string(),
        observed: "O1".to_string(),
        reason: "local change".to_string(),
        acceptable: true,
        details: DriftDetails::default(),
    });

    // Simulate external file edit on disk between inspection and acceptance.
    let host_file = tmp.path().join("jail.local");
    fs::write(&host_file, "O2").expect("simulate external edit");

    let res = execute_accept_drift_action(
        &mut state,
        &layout,
        "run-toctou",
        true,
        &mut log_sink,
        ModuleId::Fail2ban,
        Some("fail2ban.jail"),
    );
    assert_eq!(res, Some(RunMode::Apply));

    let saved: Baseline = serde_json::from_str(
        &fs::read_to_string(
            layout
                .state_dir
                .join("baselines")
                .join("fail2ban.jail.json"),
        )
        .expect("read baseline"),
    )
    .expect("parse baseline");
    assert_eq!(saved.desired, "D1");
    assert_eq!(
        saved.observed, "O1",
        "must persist inspected snapshot O1, not live edited state O2"
    );

    let mut reconciler = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let observed_now = fs::read_to_string(&host_file).expect("read live file");
    let action = reconciler
        .decide_with_details(
            ModuleId::Fail2ban,
            "fail2ban.jail",
            Some("/etc/fail2ban/jail.local"),
            "D1",
            &observed_now,
            false,
            DriftDetails::default(),
        )
        .expect("reconcile decide");
    assert_eq!(
        action,
        ReconcileAction::Drift,
        "external edit O2 after accepting O1 must immediately re-drift"
    );
}

#[test]
fn tui_restore_blocked_in_setup_and_after_plan_preview() {
    let theme = Theme::midnight_cobalt();
    let t0 = Instant::now();
    let emit_shell_drift = |state: &mut AppState| {
        state.apply_event(&AppEvent::ReconcileDiff {
            module: ModuleId::Shell,
            key: "shell.alice".to_string(),
            resource: "alice shell".to_string(),
            expected: "fish".to_string(),
            observed: "bash".to_string(),
            reason: "local change".to_string(),
            acceptable: true,
            details: DriftDetails::default(),
        });
    };
    let shell_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Shell)
        .expect("shell");

    // 1. Setup before any plan run (if a drift entry is present) blocks restore.
    let mut setup_fresh = make_state(TuiMode::Setup);
    emit_shell_drift(&mut setup_fresh);
    setup_fresh.selected_module_idx = shell_idx;
    setup_fresh.drift_view_active = true;
    assert_eq!(setup_fresh.phase, RunPhase::Setup);
    assert!(!setup_fresh.can_restore_module());
    assert_eq!(
        setup_fresh.handle_key(key(KeyCode::Char('r'))),
        UserAction::None
    );
    let fresh_banner = setup_fresh.banner.as_ref().expect("setup fresh banner");
    assert_eq!(fresh_banner.tone, BannerTone::Warn);
    assert!(
        fresh_banner.message.contains("Plan preview is read-only"),
        "unexpected banner: {}",
        fresh_banner.message
    );
    assert!(fresh_banner.message.contains("--restore-config"));
    let _ = render_with_buffer(&setup_fresh, &theme, 130, 36);
    assert!(
        setup_fresh
            .hit_map
            .borrow()
            .rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::RestoreModule))
            .is_empty(),
        "Setup must not expose clickable Restore chips or footer pills"
    );

    // 2. Setup after `p` plan preview with unsaved config blocks `r`, click, chip, and footer pill.
    let mut setup = make_state(TuiMode::Setup);
    setup.config_dirty = true;
    setup.prepare_for_run(RunPhase::Planning, None);
    emit_shell_drift(&mut setup);
    setup.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Plan preview done".to_string(),
    });
    setup.apply_summary(&dummy_summary(RunMode::Plan, Vec::new(), 0));
    assert_eq!(setup.phase, RunPhase::Setup);
    assert_eq!(setup.last_run_mode, Some(RunMode::Plan));
    assert!(setup.config_dirty);
    setup.selected_module_idx = shell_idx;
    setup.drift_view_active = true;
    assert!(setup.is_showing_selected_drift());
    assert!(!setup.can_restore_module());

    assert_eq!(setup.handle_key(key(KeyCode::Char('r'))), UserAction::None);
    let setup_banner = setup.banner.as_ref().expect("setup restore banner");
    assert_eq!(setup_banner.tone, BannerTone::Warn);
    assert!(
        setup_banner.message.contains("Plan preview is read-only"),
        "unexpected banner: {}",
        setup_banner.message
    );
    assert!(setup_banner.message.contains("--restore-config"));

    setup.banner = None;
    let rendered_setup = render_to_string(&setup, &theme, 130, 36);
    assert!(!rendered_setup.contains("r Restore config"));
    assert!(!rendered_setup.contains("r Restore"));
    let _ = render_with_buffer(&setup, &theme, 130, 36);
    assert!(
        setup
            .hit_map
            .borrow()
            .rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::RestoreModule))
            .is_empty(),
        "Setup after plan preview must hide Restore chip and footer pill"
    );

    setup.hit_map.borrow_mut().push(
        Rect::new(0, 0, 1, 1),
        HitTarget::TriggerKey(KeyAction::RestoreModule),
    );
    assert_eq!(
        setup.handle_mouse_at(left_click(0, 0), t0),
        UserAction::None
    );
    assert!(setup
        .banner
        .as_ref()
        .is_some_and(|b| b.tone == BannerTone::Warn
            && b.message.contains("Plan preview is read-only")
            && b.message.contains("--restore-config")));

    // 3. Apply allows restore after Apply run, then blocks it after `p` plan preview.
    let mut apply_state = make_state(TuiMode::Apply);
    apply_state.prepare_for_run(RunPhase::Applying, None);
    emit_shell_drift(&mut apply_state);
    apply_state.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Apply done".to_string(),
    });
    apply_state.apply_summary(&dummy_summary(RunMode::Apply, Vec::new(), 0));
    apply_state.selected_module_idx = shell_idx;
    assert!(apply_state.can_restore_module());
    let rendered_apply = render_to_string(&apply_state, &theme, 130, 36);
    assert!(rendered_apply.contains("r Restore config"));
    assert_eq!(
        apply_state.handle_key(key(KeyCode::Char('r'))),
        UserAction::RestoreModule(ModuleId::Shell)
    );

    apply_state.prepare_for_run(RunPhase::Planning, None);
    emit_shell_drift(&mut apply_state);
    apply_state.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Plan preview done".to_string(),
    });
    apply_state.apply_summary(&dummy_summary(RunMode::Plan, Vec::new(), 0));
    assert_eq!(apply_state.last_run_mode, Some(RunMode::Plan));
    assert!(!apply_state.can_restore_module());

    let rendered_apply_plan = render_to_string(&apply_state, &theme, 130, 36);
    assert!(!rendered_apply_plan.contains("r Restore config"));
    assert!(!rendered_apply_plan.contains("r Restore"));
    let _ = render_with_buffer(&apply_state, &theme, 130, 36);
    assert!(
        apply_state
            .hit_map
            .borrow()
            .rects_for(|t| *t == HitTarget::TriggerKey(KeyAction::RestoreModule))
            .is_empty(),
        "Apply after plan preview must hide Restore chip and footer pill"
    );

    assert_eq!(
        apply_state.handle_key(key(KeyCode::Char('r'))),
        UserAction::None
    );
    let plan_banner = apply_state.banner.as_ref().expect("apply plan banner");
    assert_eq!(plan_banner.tone, BannerTone::Warn);
    assert!(
        plan_banner.message.contains("Plan preview is read-only"),
        "unexpected banner: {}",
        plan_banner.message
    );
    assert!(plan_banner.message.contains("--restore-config"));

    apply_state.banner = None;
    apply_state.hit_map.borrow_mut().push(
        Rect::new(0, 0, 1, 1),
        HitTarget::TriggerKey(KeyAction::RestoreModule),
    );
    assert_eq!(
        apply_state.handle_mouse_at(left_click(0, 0), t0),
        UserAction::None
    );
    assert!(apply_state
        .banner
        .as_ref()
        .is_some_and(|b| b.tone == BannerTone::Warn
            && b.message.contains("Plan preview is read-only")
            && b.message.contains("--restore-config")));

    // 4. RepairFailed after an Apply run keeps restore enabled.
    let mut repair = make_state(TuiMode::RepairFailed);
    repair.prepare_for_run(RunPhase::Applying, None);
    emit_shell_drift(&mut repair);
    repair.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Repair done".to_string(),
    });
    repair.apply_summary(&dummy_summary(RunMode::Apply, Vec::new(), 0));
    repair.selected_module_idx = shell_idx;
    assert!(repair.can_restore_module());
}

#[test]
fn tui_accept_drift_persists_raw_snapshot_without_redaction_or_ansi_stripping() {
    let tmp = TempDir::new().expect("tempdir");
    let layout = sample_layout(&tmp);
    let theme = Theme::midnight_cobalt();
    let mut log_sink: Option<LogFileSink> = None;

    let raw_expected =
        "\x1b[31mIPV6=yes\x1b[0m\n# hook https://cfg.example/?token=expsecret\n".to_string();
    let raw_observed = concat!(
        "\x1b[32mStatus: active\x1b[0m\n",
        "# hook https://u:p@ex.io/?token=obssecret\n",
        "# env super_secret_token_12345\n",
    )
    .to_string();

    let mut state = make_state(TuiMode::Apply);
    state.prepare_for_run(RunPhase::Applying, None);
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        key: "ufw.rules".to_string(),
        resource: "ufw status".to_string(),
        expected: raw_expected.clone(),
        observed: raw_observed.clone(),
        reason: "local change".to_string(),
        acceptable: true,
        details: DriftDetails::default(),
    });
    state.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "Apply done".to_string(),
    });
    state.apply_summary(&dummy_summary(RunMode::Apply, Vec::new(), 0));
    state.tick(Duration::from_millis(1600));
    state.selected_module_idx = ModuleId::ALL
        .iter()
        .position(|&m| m == ModuleId::Ufw)
        .expect("ufw index");
    state.activity_collapse = CollapseState::PinnedCollapsed;

    let entry = state
        .selected_drift_for_current_module()
        .expect("ufw drift entry");
    assert_eq!(entry.raw_expected, raw_expected);
    assert_eq!(entry.raw_observed, raw_observed);
    assert!(!entry.expected.contains('\x1b'));
    assert!(!entry.expected.contains("expsecret"));
    assert!(entry.expected.contains("[redacted]"));
    assert!(!entry.observed.contains('\x1b'));
    assert!(!entry.observed.contains("obssecret"));
    assert!(!entry.observed.contains("u:p@"));
    assert!(!entry.observed.contains("super_secret_token_12345"));
    assert!(entry.observed.contains("[redacted]"));

    let rendered = render_to_string(&state, &theme, 130, 36);
    assert!(
        rendered.contains("[redacted]"),
        "expected redacted diff lines in rendered TUI:\n{rendered}"
    );
    let compact = rendered.replace('\n', "");
    for secret in [
        "\x1b[31m",
        "\x1b[32m",
        "expsecret",
        "obssecret",
        "u:p@",
        "super_secret_token_12345",
    ] {
        assert!(
            !compact.contains(secret),
            "rendered TUI leaked raw value {secret:?}"
        );
    }

    let res = execute_accept_drift_action(
        &mut state,
        &layout,
        "run-raw-snapshot",
        true,
        &mut log_sink,
        ModuleId::Ufw,
        Some("ufw.rules"),
    );
    assert_eq!(res, Some(RunMode::Apply));

    let saved: Baseline = serde_json::from_str(
        &fs::read_to_string(layout.state_dir.join("baselines").join("ufw.rules.json"))
            .expect("read baseline"),
    )
    .expect("parse baseline");
    assert!(saved.accepted_drift);
    assert_eq!(saved.desired, raw_expected);
    assert_eq!(saved.observed, raw_observed);

    let mut reconciler = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let action = reconciler
        .decide_with_details(
            ModuleId::Ufw,
            "ufw.rules",
            Some("ufw status"),
            &raw_expected,
            &raw_observed,
            false,
            DriftDetails::default(),
        )
        .expect("reconcile decide");
    assert_eq!(
        action,
        ReconcileAction::AcceptedDrift,
        "persisting raw snapshot must match immediately without re-drifting"
    );
}
