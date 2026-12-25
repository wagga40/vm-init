use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crossbeam_channel::unbounded;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::Terminal;
use tempfile::TempDir;

use vm_init::cli::ThemeChoice;
use vm_init::config::accounts::TargetAccount;
use vm_init::config::{default_yaml, load_and_validate, Config, ModuleId};
use vm_init::events::{AppEvent, LogLevel, ProgressUpdate};
use vm_init::modules::ToolTally;
use vm_init::orchestrator::{ModuleRunRecord, RunMode, RunSummary};
use vm_init::output::LogFileSink;
use vm_init::reconcile::report::{ModuleStatus, StatusJson};
use vm_init::runtime::{Cancellation, Redactor};
use vm_init::tui::layout::{compute_layout, LayoutTier, UiAreas};
use vm_init::tui::state::{
    AppState, CollapseState, FocusPane, ModuleVisualStatus, RunPhase, TuiMode, UserAction,
};
use vm_init::tui::theme::{Theme, ThemeId};
use vm_init::tui::{
    install_scoped_panic_restore_hook, render_ui, run_with_worker_cleanup, ActiveWorker,
    TerminalGuard, TerminalOps,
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
            resource: "/etc/ufw/ufw.conf".to_string(),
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
    assert!(running_screen.contains("94s"));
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
        resource: "/etc/fail2ban/jail.local".to_string(),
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
}

impl TerminalOps for MockTerminalOps {
    fn enter(&mut self) -> io::Result<()> {
        self.enter_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn leave(&mut self) -> io::Result<()> {
        self.leave_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn terminal_restore_guard_restores_on_drop_and_panic() {
    // 1. Normal drop + suspend/resume cycle.
    let enter_calls = Arc::new(AtomicUsize::new(0));
    let leave_calls = Arc::new(AtomicUsize::new(0));
    {
        let mut guard = TerminalGuard::enter(MockTerminalOps {
            enter_calls: Arc::clone(&enter_calls),
            leave_calls: Arc::clone(&leave_calls),
        })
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
    let hook_fired = Arc::new(AtomicBool::new(false));
    let hook_flag = Arc::clone(&hook_fired);

    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _panic_hook = install_scoped_panic_restore_hook(move || {
            hook_flag.store(true, Ordering::SeqCst);
        });
        let _guard = TerminalGuard::enter(MockTerminalOps {
            enter_calls: Arc::clone(&panic_enter),
            leave_calls: Arc::clone(&panic_leave),
        })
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

    // Finish cleanly -> returns to 250ms idle poll.
    state.apply_event(&AppEvent::Finished {
        exit_code: 0,
        summary: "All done".to_string(),
    });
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
        resource: "/etc/ufw/ufw.conf".to_string(),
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
        resource: "/etc/resolv.conf".to_string(),
        expected: "nameserver 127.0.0.1".to_string(),
        observed: "nameserver 8.8.8.8".to_string(),
        reason: "local change".to_string(),
    });
    state.apply_event(&AppEvent::ReconcileDiff {
        module: ModuleId::Ufw,
        resource: "/etc/ufw/ufw.conf".to_string(),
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
        resource: "/etc/ufw/ufw.conf".to_string(),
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
