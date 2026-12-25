use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Wrap};
use ratatui::Frame;

use crate::config::ModuleId;
use crate::events::NoteKind;
use crate::modules::apt::configured_packages;
use crate::modules::github_releases::desired_release_keys;
use crate::modules::shell::shell_required_packages;
use crate::modules::{is_pkg_protected, protected_apt_packages};
use crate::tui::state::{
    AppState, BannerTone, DriftEntry, FocusPane, ModuleVisualStatus, RunPhase, TuiMode,
};
use crate::tui::theme::Theme;
use crate::tui::widgets::{
    braille_spinner, fill_rect_bg, format_rate_and_eta, format_short_elapsed, shimmer_bar_spans,
    truncate_right,
};

pub fn render_inspector(frame: &mut Frame<'_>, area: Rect, state: &AppState, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    if !state.inspector_collapse.is_expanded() || area.height == 1 {
        fill_rect_bg(frame, area, theme.surface_style());
        let mod_name = state.selected_module_id().as_str();
        let text = format!(" ▸ Inspector (collapsed) — press i to expand  [{mod_name}]");
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_right(&text, area.width as usize),
                theme.dim_style(),
            )))
            .style(theme.surface_style()),
            area,
        );
        return;
    }

    let focused = state.focus == FocusPane::Inspector;
    let selected = state.selected_module();
    let context_label = inspector_context_label(state);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border_style(focused))
        .style(theme.bg_style())
        .title(Span::styled(
            format!(" ▾ Inspector · {context_label} "),
            if focused {
                theme.accent_style().add_modifier(Modifier::BOLD)
            } else {
                theme.text_style().add_modifier(Modifier::BOLD)
            },
        ))
        .title_top(Line::from(Span::styled(" [i] collapse ", theme.dim_style())).right_aligned());

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let inner_w = inner.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();

    // Optional notice/error/read-only hint banner
    if let Some(ref banner) = state.banner {
        let (icon, style) = match banner.tone {
            BannerTone::Info => ("ℹ ", theme.accent2_style()),
            BannerTone::Ok => ("✔ ", theme.ok_style().add_modifier(Modifier::BOLD)),
            BannerTone::Warn => ("▲ ", theme.warn_style().add_modifier(Modifier::BOLD)),
            BannerTone::Err => ("✘ ", theme.err_style().add_modifier(Modifier::BOLD)),
        };
        lines.push(Line::from(vec![
            Span::styled(icon, style),
            Span::styled(banner.message.clone(), style),
        ]));
        lines.push(Line::default());
    }

    // Idle Setup timeout warning in final 60s
    if let Some(rem) = state.prompt_timeout_warning_remaining() {
        lines.push(Line::from(Span::styled(
            format!(
                "▲ Idle timeout in {}s — press any key to keep configuring",
                rem.as_secs()
            ),
            theme.warn_style().add_modifier(Modifier::BOLD),
        )));
    }

    let selected_drifts = state.drifts_for_module(selected.id);
    let show_drift = state.is_showing_selected_drift();

    if state.is_running() {
        build_running_lines(&mut lines, state, inner_w, theme);
    } else if show_drift {
        build_drift_lines(&mut lines, state, &selected_drifts, inner_w, theme);
    } else if state.phase == RunPhase::Setup
        || (state.mode == TuiMode::Plan && state.finish_summary.is_none())
    {
        build_setup_lines(&mut lines, state, inner_w, theme);
    } else {
        build_summary_lines(&mut lines, state, inner_w, theme);
    }

    // Dedicated UFW SSH countdown bar renders whenever active (even after UFW finishes).
    if let Some(fw) = state.firewall_countdown {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        push_firewall_countdown(
            &mut lines,
            fw.seconds_remaining,
            fw.total_seconds,
            state.anim_frame,
            inner_w,
            theme,
        );
    }

    frame.render_widget(
        Paragraph::new(lines)
            .style(theme.bg_style())
            .wrap(Wrap { trim: false })
            .scroll((state.inspector_scroll, 0)),
        inner,
    );
}

fn inspector_context_label(state: &AppState) -> String {
    if state.is_running() {
        if let Some(active) = state.active_module {
            return format!("running {}", active.as_str());
        }
        return match state.phase {
            RunPhase::Planning => "planning".to_string(),
            RunPhase::Verifying => "verifying".to_string(),
            RunPhase::Stopping => "stopping".to_string(),
            _ => "applying".to_string(),
        };
    }
    let selected = state.selected_module_id();
    if !state.drifts_for_module(selected).is_empty() {
        return format!("{} · drift", selected.as_str());
    }
    match state.phase {
        RunPhase::Setup => format!("setup · {}", selected.as_str()),
        RunPhase::Complete => format!("summary · {}", selected.as_str()),
        RunPhase::Failed => format!("failed · {}", selected.as_str()),
        _ => selected.as_str().to_string(),
    }
}

fn build_running_lines(
    lines: &mut Vec<Line<'static>>,
    state: &AppState,
    width: usize,
    theme: &Theme,
) {
    if state.phase == RunPhase::Stopping {
        lines.push(Line::from(Span::styled(
            "▲ STOPPING — terminating active process groups and saving state…",
            theme.warn_style().add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::default());
    }

    let mod_id = state
        .active_module
        .unwrap_or_else(|| state.selected_module_id());
    let mod_desc = state
        .modules
        .iter()
        .find(|m| m.id == mod_id)
        .map(|m| m.description)
        .unwrap_or("");

    lines.push(Line::from(vec![
        Span::styled(
            format!("{} ", braille_spinner(state.anim_frame)),
            theme.accent2_style().add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            mod_id.as_str().to_string(),
            theme.text_style().add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("  {mod_desc}"), theme.dim_style()),
    ]));

    if let Some((_, ref step)) = state.current_step {
        lines.push(Line::from(vec![
            Span::styled("  Step: ", theme.dim_style()),
            Span::styled(step.clone(), theme.accent2_style()),
        ]));
    }

    lines.push(Line::default());

    // Shimmer progress bar
    if let Some(ref prog) = state.progress {
        let rate_eta = format_rate_and_eta(prog.bytes_per_sec, prog.eta_seconds);
        let pct_label = match prog.percent {
            Some(p) => format!("{p:>3}%"),
            None => "···".to_string(),
        };
        let mut head = vec![
            Span::styled("  ", theme.bg_style()),
            Span::styled(prog.label.clone(), theme.text_style()),
            Span::styled(
                format!("  {pct_label}"),
                theme.accent_style().add_modifier(Modifier::BOLD),
            ),
        ];
        if !rate_eta.is_empty() {
            head.push(Span::styled(format!("  {rate_eta}"), theme.dim_style()));
        }
        lines.push(Line::from(head));

        let bar_w = width.saturating_sub(4).max(10);
        let mut bar = vec![Span::styled("  ", theme.bg_style())];
        bar.extend(shimmer_bar_spans(
            bar_w,
            prog.percent,
            state.anim_frame,
            theme.accent,
            theme.accent2,
            theme,
        ));
        lines.push(Line::from(bar));
    } else {
        lines.push(Line::from(Span::styled("  Working…", theme.dim_style())));
        let bar_w = width.saturating_sub(4).max(10);
        let mut bar = vec![Span::styled("  ", theme.bg_style())];
        bar.extend(shimmer_bar_spans(
            bar_w,
            None,
            state.anim_frame,
            theme.accent,
            theme.accent2,
            theme,
        ));
        lines.push(Line::from(bar));
    }
}

fn push_firewall_countdown(
    lines: &mut Vec<Line<'static>>,
    remaining: u64,
    total: u64,
    anim_frame: u64,
    width: usize,
    theme: &Theme,
) {
    let pct = remaining
        .saturating_mul(100)
        .checked_div(total)
        .unwrap_or(0)
        .min(100) as u8;
    lines.push(Line::from(vec![
        Span::styled(
            "▲ SSH Firewall Confirmation Required ",
            theme.warn_style().add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("— {remaining}s / {total}s remaining"),
            theme.warn_style(),
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled("  Run from a NEW SSH session: ", theme.dim_style()),
        Span::styled(
            "sudo vm-init confirm-firewall",
            theme.text_style().add_modifier(Modifier::BOLD),
        ),
    ]));
    let bar_w = width.saturating_sub(4).max(10);
    let mut bar = vec![Span::styled("  ", theme.bg_style())];
    bar.extend(shimmer_bar_spans(
        bar_w,
        Some(pct),
        anim_frame,
        theme.warn,
        theme.err,
        theme,
    ));
    lines.push(Line::from(bar));
}

fn build_setup_lines(
    lines: &mut Vec<Line<'static>>,
    state: &AppState,
    _width: usize,
    theme: &Theme,
) {
    // Inline target account chips
    let mut acct_spans = vec![Span::styled("Accounts [u]: ", theme.dim_style())];
    if state.available_accounts.is_empty() {
        let joined = if state.selected_users.is_empty() {
            "none".to_string()
        } else {
            state.selected_users.join(", ")
        };
        acct_spans.push(Span::styled(joined, theme.accent2_style()));
    } else {
        for acct in &state.available_accounts {
            let is_sel = state.selected_users.iter().any(|u| u == &acct.name);
            let chip = if is_sel {
                format!(" ● {} ", acct.name)
            } else {
                format!(" ○ {} ", acct.name)
            };
            let style = if is_sel {
                theme.pill_style(theme.accent)
            } else {
                theme.dim_style()
            };
            acct_spans.push(Span::styled(chip, style));
            acct_spans.push(Span::raw(" "));
        }
    }
    lines.push(Line::from(acct_spans));
    lines.push(Line::default());

    // Selected module header + enabled badge + description
    let entry = state.selected_module();
    let badge = if entry.excluded {
        Span::styled(" FILTERED ", theme.pill_style(theme.warn))
    } else if entry.enabled {
        Span::styled(" ON ", theme.pill_style(theme.ok))
    } else if entry.status == ModuleVisualStatus::PendingRemoval {
        if state.purge {
            Span::styled(" PURGE ", theme.pill_style(theme.err))
        } else {
            Span::styled(" REMOVE ", theme.pill_style(theme.warn))
        }
    } else {
        Span::styled(" OFF ", theme.pill_style(theme.dim))
    };
    lines.push(Line::from(vec![
        Span::styled(
            format!("{} ", entry.id.as_str()),
            theme.text_style().add_modifier(Modifier::BOLD),
        ),
        badge,
        Span::styled(format!("  {}", entry.description), theme.dim_style()),
    ]));

    // Inline quick options
    let options = state.quick_options_for(entry.id);
    if !options.is_empty() {
        let mut opt_spans = vec![Span::styled("Options [o / 1-5]: ", theme.dim_style())];
        let focused_idx = state.selected_option_idx % options.len();
        for (idx, opt) in options.iter().enumerate() {
            let marker = if idx == focused_idx { "▸" } else { " " };
            let chip = format!("{marker}[{}] {}: {}", opt.key, opt.label, opt.value);
            let style = if idx == focused_idx {
                theme.accent2_style().add_modifier(Modifier::BOLD)
            } else if opt.active {
                theme.ok_style()
            } else {
                theme.dim_style()
            };
            opt_spans.push(Span::styled(chip, style));
            opt_spans.push(Span::raw("  "));
        }
        lines.push(Line::from(opt_spans));
    }

    // Live plan preview lines or config preview
    lines.push(Line::default());
    if let Some(ref summary) = state.finish_summary {
        lines.push(Line::from(vec![
            Span::styled(
                "Last plan: ",
                theme.accent2_style().add_modifier(Modifier::BOLD),
            ),
            Span::styled(summary.clone(), theme.text_style()),
        ]));
    }
    if state.unacknowledged_drift_count() > 0 {
        lines.push(Line::from(vec![
            Span::styled(" d ", theme.pill_style(theme.warn)),
            Span::styled(
                format!(
                    " Inspect {} configuration drift diff(s)",
                    state.unacknowledged_drift_count()
                ),
                theme.warn_style(),
            ),
        ]));
    }
    lines.push(Line::from(Span::styled(
        "Plan preview:",
        theme.accent_style().add_modifier(Modifier::BOLD),
    )));
    if !entry.plan_lines.is_empty() {
        for pl in entry.plan_lines.iter().take(6) {
            lines.push(Line::from(vec![
                Span::styled("  · ", theme.accent2_style()),
                Span::styled(pl.clone(), theme.text_style()),
            ]));
        }
    } else {
        for pl in preview_config_lines(state, entry.id) {
            lines.push(Line::from(vec![
                Span::styled("  · ", theme.dim_style()),
                Span::styled(pl, theme.dim_style()),
            ]));
        }
    }

    // Inline action bar
    lines.push(Line::default());
    if state.mode.is_readonly() {
        lines.push(Line::from(vec![
            Span::styled("Read-only mode · ", theme.warn_style()),
            Span::styled("Apply with: ", theme.dim_style()),
            Span::styled(
                state.format_apply_hint(),
                theme.text_style().add_modifier(Modifier::BOLD),
            ),
        ]));
    } else {
        lines.push(Line::from(vec![
            Span::styled(" p ", theme.key_pill_style()),
            Span::styled(" Plan  ", theme.dim_style()),
            Span::styled(" Enter ", theme.pill_style(theme.ok)),
            Span::styled(" Save & Apply  ", theme.text_style()),
            Span::styled(" e ", theme.key_pill_style()),
            Span::styled(" Edit YAML in $EDITOR", theme.dim_style()),
        ]));
    }
}

fn build_drift_lines(
    lines: &mut Vec<Line<'static>>,
    state: &AppState,
    drifts: &[&DriftEntry],
    _width: usize,
    theme: &Theme,
) {
    for (idx, drift) in drifts.iter().enumerate() {
        if idx > 0 {
            lines.push(Line::default());
        }
        let ack_badge = if drift.acknowledged_session {
            Span::styled(" ✔ KEPT (SESSION) ", theme.pill_style(theme.accent2))
        } else {
            Span::styled(" ▲ DRIFT ", theme.pill_style(theme.warn))
        };
        lines.push(Line::from(vec![
            ack_badge,
            Span::styled(
                format!(" {} ", drift.resource),
                theme.text_style().add_modifier(Modifier::BOLD),
            ),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  Baseline: ", theme.dim_style()),
            Span::styled(drift.baseline_status.clone(), theme.warn_style()),
        ]));
        if drift.acknowledged_session {
            lines.push(Line::from(Span::styled(
                "  Acknowledged for this session only — baseline hashes on disk unchanged.",
                theme.accent2_style(),
            )));
        }

        // 2-way unified text diff
        for diff_line in build_unified_diff(&drift.expected, &drift.observed) {
            match diff_line {
                DiffLine::Expected(text) => lines.push(Line::from(Span::styled(
                    format!("  - {text}"),
                    theme.err_style(),
                ))),
                DiffLine::Observed(text) => lines.push(Line::from(Span::styled(
                    format!("  + {text}"),
                    theme.warn_style(),
                ))),
                DiffLine::Context(text) => lines.push(Line::from(Span::styled(
                    format!("    {text}"),
                    theme.dim_style(),
                ))),
            }
        }
    }

    lines.push(Line::default());
    let mid = state.selected_module_id();
    if state.mode.is_readonly() {
        lines.push(Line::from(vec![
            Span::styled(" k ", theme.key_pill_style()),
            Span::styled(
                " Keep for session (read-only; baselines unchanged)",
                theme.dim_style(),
            ),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Restore outside read-only mode: ", theme.warn_style()),
            Span::styled(
                state.format_restore_hint(mid),
                theme.text_style().add_modifier(Modifier::BOLD),
            ),
        ]));
    } else {
        lines.push(Line::from(vec![
            Span::styled(" r ", theme.pill_style(theme.warn)),
            Span::styled(" Restore config (--restore-config)  ", theme.text_style()),
            Span::styled(" k ", theme.key_pill_style()),
            Span::styled(" Keep for session", theme.dim_style()),
        ]));
    }
}

fn build_summary_lines(
    lines: &mut Vec<Line<'static>>,
    state: &AppState,
    _width: usize,
    theme: &Theme,
) {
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

    let heading_label = if state.mode == TuiMode::Plan {
        "Planned"
    } else {
        "Ready"
    };
    let mut count_spans = vec![Span::styled(
        format!("{heading_label}: {ready}  "),
        theme.ok_style().add_modifier(Modifier::BOLD),
    )];
    if removed > 0 {
        count_spans.push(Span::styled(
            format!("Removed: {removed}  "),
            theme.accent2_style().add_modifier(Modifier::BOLD),
        ));
    }
    count_spans.extend([
        Span::styled(format!("Warnings: {warned}  "), theme.warn_style()),
        Span::styled(format!("Actions: {actions}  "), theme.warn_style()),
        Span::styled(
            format!("Failed: {failed}  "),
            if failed > 0 {
                theme.err_style().add_modifier(Modifier::BOLD)
            } else {
                theme.dim_style()
            },
        ),
        Span::styled(format!("Not run: {not_run}"), theme.dim_style()),
    ]);
    lines.push(Line::from(count_spans));

    if state.tally.installed + state.tally.upgraded + state.tally.removed + state.tally.current > 0
    {
        let mut tally_spans = vec![
            Span::styled("Tools: ", theme.dim_style()),
            Span::styled(
                format!("+{} installed  ", state.tally.installed),
                theme.ok_style(),
            ),
            Span::styled(
                format!("↑{} upgraded  ", state.tally.upgraded),
                theme.accent2_style(),
            ),
        ];
        if state.tally.removed > 0 {
            tally_spans.push(Span::styled(
                format!("-{} removed  ", state.tally.removed),
                theme.warn_style(),
            ));
        }
        tally_spans.push(Span::styled(
            format!("○{} current", state.tally.current),
            theme.dim_style(),
        ));
        lines.push(Line::from(tally_spans));
    }

    // Selected module detail
    let sel = state.selected_module();
    let dur = sel
        .elapsed_ms
        .map(format_short_elapsed)
        .unwrap_or_else(|| "-".to_string());
    lines.push(Line::default());
    lines.push(Line::from(vec![
        Span::styled(
            format!("Selected: {} ", sel.id.as_str()),
            theme.text_style().add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("({dur}) "), theme.dim_style()),
        Span::styled(sel.detail.clone(), theme.accent2_style()),
    ]));

    // Required actions
    let req_actions: Vec<_> = state
        .notes
        .iter()
        .filter(|n| n.kind == NoteKind::Action)
        .collect();
    if !req_actions.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "Required actions:",
            theme.warn_style().add_modifier(Modifier::BOLD),
        )));
        for (i, note) in req_actions.iter().enumerate() {
            lines.push(Line::from(vec![
                Span::styled(format!("  {}. ", i + 1), theme.warn_style()),
                Span::styled(format!("{}: ", note.module.as_str()), theme.accent2_style()),
                Span::styled(note.message.clone(), theme.text_style()),
            ]));
        }
    }

    // Warnings
    let warnings: Vec<_> = state
        .notes
        .iter()
        .filter(|n| n.kind == NoteKind::Warning)
        .collect();
    if !warnings.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "Warnings:",
            theme.warn_style().add_modifier(Modifier::BOLD),
        )));
        for note in warnings.iter().take(4) {
            lines.push(Line::from(vec![
                Span::styled("  • ", theme.warn_style()),
                Span::styled(format!("{}: ", note.module.as_str()), theme.dim_style()),
                Span::styled(note.message.clone(), theme.text_style()),
            ]));
        }
    }

    // Failed / Not-Run recovery action
    if !state.failed_modules.is_empty() {
        let names = state
            .failed_modules
            .iter()
            .map(|m| m.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::styled(
                "Failed / Not run: ",
                theme.err_style().add_modifier(Modifier::BOLD),
            ),
            Span::styled(names, theme.err_style()),
        ]));
        if state.mode.is_readonly() {
            lines.push(Line::from(vec![
                Span::styled("Apply failed modules: ", theme.dim_style()),
                Span::styled(
                    state.format_apply_hint(),
                    theme.text_style().add_modifier(Modifier::BOLD),
                ),
            ]));
        } else {
            lines.push(Line::from(vec![
                Span::styled(" R ", theme.pill_style(theme.err)),
                Span::styled(" Repair failed modules now", theme.text_style()),
            ]));
        }
    } else if state.mode.is_readonly() {
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::styled("Read-only mode · Apply with: ", theme.dim_style()),
            Span::styled(
                state.format_apply_hint(),
                theme.text_style().add_modifier(Modifier::BOLD),
            ),
        ]));
    }

    if state.unacknowledged_drift_count() > 0 {
        lines.push(Line::from(vec![
            Span::styled(" d ", theme.pill_style(theme.warn)),
            Span::styled(
                format!(
                    " Inspect {} configuration drift diff(s)",
                    state.unacknowledged_drift_count()
                ),
                theme.warn_style(),
            ),
        ]));
    }
}

enum DiffLine {
    Expected(String),
    Observed(String),
    Context(String),
}

fn build_unified_diff(expected: &str, observed: &str) -> Vec<DiffLine> {
    let exp_lines: Vec<&str> = expected.lines().collect();
    let obs_lines: Vec<&str> = observed.lines().collect();
    let mut out = Vec::new();
    let max_len = exp_lines.len().max(obs_lines.len());
    for i in 0..max_len {
        match (exp_lines.get(i), obs_lines.get(i)) {
            (Some(e), Some(o)) if e == o => out.push(DiffLine::Context((*e).to_string())),
            (Some(e), Some(o)) => {
                out.push(DiffLine::Expected((*e).to_string()));
                out.push(DiffLine::Observed((*o).to_string()));
            }
            (Some(e), None) => out.push(DiffLine::Expected((*e).to_string())),
            (None, Some(o)) => out.push(DiffLine::Observed((*o).to_string())),
            (None, None) => {}
        }
    }
    if out.is_empty() {
        out.push(DiffLine::Expected(expected.to_string()));
        out.push(DiffLine::Observed(observed.to_string()));
    }
    out
}

fn preview_config_lines(state: &AppState, module: ModuleId) -> Vec<String> {
    let cfg = &state.config;
    let inv = &state.inventory;
    let protected = protected_apt_packages(cfg);
    let verb = if state.purge { "Purge" } else { "Remove" };

    if !cfg.is_enabled(module) && inv.has_actionable_removal(module, cfg, &protected) {
        return preview_module_removal_lines(inv, module, &protected, verb, state.purge);
    }

    let mut out = match module {
        ModuleId::Apt => {
            let pkg_count: usize = cfg.apt.packages.values().map(Vec::len).sum();
            let groups = cfg.apt.packages.len();
            let mut lines = vec![format!("{pkg_count} package(s) across {groups} group(s)")];
            let desired: std::collections::BTreeSet<String> =
                configured_packages(cfg).into_iter().collect();
            for pkg in &inv.apt.installed_packages {
                if !desired.contains(pkg) && !is_pkg_protected(pkg, &protected) {
                    lines.push(format!("- {verb} {pkg}"));
                }
            }
            lines
        }
        ModuleId::Ufw => vec![
            format!(
                "Defaults: incoming={}, outgoing={}, ipv6={}",
                cfg.ufw.defaults.incoming, cfg.ufw.defaults.outgoing, cfg.ufw.ipv6
            ),
            format!("Allow rules: {}", cfg.ufw.allow.join(", ")),
        ],
        ModuleId::Fail2ban => vec![format!(
            "backend={} bantime={} findtime={} maxretry={} banaction={}",
            cfg.fail2ban.backend,
            cfg.fail2ban.bantime,
            cfg.fail2ban.findtime,
            cfg.fail2ban.maxretry,
            cfg.fail2ban.banaction
        )],
        ModuleId::Kernel => vec![format!(
            "GRUB mitigations=off: {}",
            if cfg.kernel.mitigations_off {
                "enabled"
            } else {
                "disabled"
            }
        )],
        ModuleId::Dns => vec![
            format!("DoH upstream: {}", cfg.dns.server),
            format!("Listen: {}:{}", cfg.dns.listen_address, cfg.dns.listen_port),
        ],
        ModuleId::Docker => vec![format!(
            "Install Docker Engine + Compose and add users ({}) to docker group",
            state.selected_users.join(", ")
        )],
        ModuleId::Python => {
            let mut lines = vec![format!("pipx tools: {}", cfg.python.tools.join(", "))];
            for tool in &inv.python.tools {
                if !cfg.python.tools.contains(tool) {
                    lines.push(format!("- {verb} {tool}"));
                }
            }
            lines
        }
        ModuleId::GithubTools => {
            let mut lines = vec![format!(
                "gh: {}, act: {}",
                cfg.github_tools.gh, cfg.github_tools.act
            )];
            if !cfg.github_tools.gh && inv.github_tools.gh_managed {
                lines.push(format!("- {verb} gh"));
            }
            if !cfg.github_tools.act && inv.github_tools.act_managed {
                lines.push(format!("- {verb} act"));
            }
            lines
        }
        ModuleId::GithubReleases => {
            let custom_on = cfg.github_releases.custom.values().filter(|&&v| v).count();
            let mut lines = vec![format!(
                "{} generic release(s), {custom_on} custom release(s)",
                cfg.github_releases.generic.len()
            )];
            let desired = desired_release_keys(cfg);
            for key in inv.github_releases.items.keys() {
                if !desired.contains(key) {
                    lines.push(format!("- {verb} {key}"));
                }
            }
            lines
        }
        ModuleId::Yazi => {
            vec!["Configure Yazi APT repository & install yazi package".to_string()]
        }
        ModuleId::Shell => {
            let mut lines = vec![
                format!(
                    "Default shell: {} for {}",
                    cfg.shell.default_shell,
                    state.selected_users.join(", ")
                ),
                format!(
                    "fisher={} tide={} zoxide={} direnv={} ({} aliases)",
                    cfg.shell.fisher,
                    cfg.shell.tide,
                    cfg.shell.zoxide,
                    cfg.shell.direnv,
                    cfg.shell.aliases.len()
                ),
            ];
            if !cfg.shell.tide && inv.shell.accounts.values().any(|a| a.tide_installed) {
                lines.push(format!("- {verb} tide"));
            }
            if !cfg.shell.fisher && inv.shell.accounts.values().any(|a| a.fisher_installed) {
                lines.push(format!("- {verb} fisher"));
            }
            let required: std::collections::BTreeSet<String> =
                shell_required_packages(&cfg.shell).into_iter().collect();
            for pkg in &inv.shell.installed_packages {
                if !required.contains(pkg) && !is_pkg_protected(pkg, &protected) {
                    lines.push(format!("- {verb} {pkg}"));
                }
            }
            lines
        }
    };
    if out.is_empty() {
        out.push("No pending changes".to_string());
    }
    out
}

fn preview_module_removal_lines(
    inv: &crate::inventory::Inventory,
    module: ModuleId,
    protected: &std::collections::BTreeSet<String>,
    verb: &str,
    purge: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    match module {
        ModuleId::Apt => {
            for pkg in &inv.apt.installed_packages {
                if !is_pkg_protected(pkg, protected) {
                    lines.push(format!("- {verb} {pkg}"));
                }
            }
            if inv.apt.legacy_untracked {
                lines.push("- Clear legacy untracked APT marker (manual cleanup only)".to_string());
            }
        }
        ModuleId::Ufw => {
            lines.push(format!("- {verb} vm-init UFW rules and disable firewall"));
            if inv.ufw.installed_package {
                lines.push(format!("- {verb} ufw package"));
            }
        }
        ModuleId::Fail2ban => {
            lines.push(format!("- {verb} fail2ban jail config and disable service"));
            if inv.fail2ban.installed_package {
                lines.push(format!("- {verb} fail2ban package"));
            }
        }
        ModuleId::Kernel => {
            if inv.kernel.mitigations_off_added {
                lines.push(format!(
                    "- {verb} mitigations=off from GRUB (reboot required)"
                ));
            } else {
                lines.push(format!("- {verb} kernel baseline state"));
            }
        }
        ModuleId::Dns => {
            lines.push(format!("- {verb} dnsproxy and restore resolver settings"));
            if inv.dns.installed_dnsutils {
                lines.push(format!("- {verb} dnsutils package"));
            }
        }
        ModuleId::Docker => {
            lines.push(format!("- {verb} Docker services, repo, and group access"));
            for pkg in &inv.docker.installed_packages {
                if !is_pkg_protected(pkg, protected) {
                    lines.push(format!("- {verb} {pkg}"));
                }
            }
            if purge {
                lines.push("- Purge /var/lib/docker, /var/lib/containerd, /etc/docker".to_string());
            } else {
                lines.push("  Preserves /var/lib/docker (pass --purge to delete)".to_string());
            }
        }
        ModuleId::Python => {
            for tool in &inv.python.tools {
                lines.push(format!("- {verb} {tool}"));
            }
        }
        ModuleId::GithubTools => {
            if inv.github_tools.gh_managed {
                lines.push(format!("- {verb} gh"));
            }
            if inv.github_tools.act_managed {
                lines.push(format!("- {verb} act"));
            }
        }
        ModuleId::GithubReleases => {
            for key in inv.github_releases.items.keys() {
                lines.push(format!("- {verb} {key}"));
            }
        }
        ModuleId::Yazi => {
            lines.push(format!("- {verb} Yazi APT repository"));
            if inv.yazi.installed_package {
                lines.push(format!("- {verb} yazi package"));
            }
        }
        ModuleId::Shell => {
            for acct in inv.shell.accounts.keys() {
                lines.push(format!("- {verb} shell config for {acct}"));
            }
            for pkg in &inv.shell.installed_packages {
                if !is_pkg_protected(pkg, protected) {
                    lines.push(format!("- {verb} {pkg}"));
                }
            }
        }
    }
    if lines.is_empty() {
        lines.push(format!("- {verb} managed resources"));
    }
    lines
}
