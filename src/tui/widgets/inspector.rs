use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::Frame;

use crate::config::ModuleId;
use crate::events::NoteKind;
use crate::modules::apt::configured_packages;
use crate::modules::github_releases::desired_release_keys;
use crate::modules::shell::shell_required_packages;
use crate::modules::{is_pkg_protected, protected_apt_packages};
use crate::reconcile::diff::{
    compute_unified_hunks, DiffLine, DEFAULT_DIFF_CONTEXT, MAX_DIFF_LINES,
};
use crate::tui::hit_map::{HitTarget, KeyAction};
use crate::tui::state::{
    AppState, BannerTone, DriftEntry, DriftResolution, FinishOutcome, FocusPane,
    ModuleVisualStatus, RunPhase, TuiMode,
};
use crate::tui::theme::Theme;
use crate::tui::widgets::{
    braille_spinner, classify_finish_attention, fill_rect_bg, finish_bar_spans, finish_glyph,
    format_mm_ss, format_rate_and_eta, format_short_elapsed, layout_chip_lines, outcome_color,
    shimmer_bar_spans, truncate_right, wrap_line_exact, ChipSpec, FinishAttentionKind,
};

pub fn render_inspector(frame: &mut Frame<'_>, area: Rect, state: &AppState, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    if !state.inspector_collapse.is_expanded() || area.height == 1 {
        state.last_inspector_max_scroll.set(0);
        state
            .hit_map
            .borrow_mut()
            .push(area, HitTarget::ToggleInspectorCollapse);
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
    {
        let mut hm = state.hit_map.borrow_mut();
        hm.push(area, HitTarget::FocusPane(FocusPane::Inspector));
        hm.push(
            Rect::new(area.x, area.y, area.width, 1),
            HitTarget::ToggleInspectorCollapse,
        );
    }
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let inner_w = inner.width as usize;
    let selected_drifts = state.drifts_for_module(selected.id);
    let show_drift = state.is_showing_selected_drift();

    let (banner_area, body_area) = if state.is_finished() {
        let banner_h = if inner.height >= 7 { 3 } else { 1 }.min(inner.height);
        (
            Some(Rect::new(inner.x, inner.y, inner.width, banner_h)),
            Rect::new(
                inner.x,
                inner.y.saturating_add(banner_h),
                inner.width,
                inner.height.saturating_sub(banner_h),
            ),
        )
    } else {
        (None, inner)
    };

    if let Some(b_area) = banner_area {
        render_finish_banner(frame, b_area, state, show_drift, theme);
    }

    let mut body_lines: Vec<Line<'static>> = Vec::new();
    let mut body_hits: Vec<(Rect, HitTarget)> = Vec::new();

    // Optional notice/error/read-only hint banner
    if let Some(ref banner) = state.banner {
        let (icon, style) = match banner.tone {
            BannerTone::Info => ("ℹ ", theme.accent2_style()),
            BannerTone::Ok => ("✔ ", theme.ok_style().add_modifier(Modifier::BOLD)),
            BannerTone::Warn => ("▲ ", theme.warn_style().add_modifier(Modifier::BOLD)),
            BannerTone::Err => ("✘ ", theme.err_style().add_modifier(Modifier::BOLD)),
        };
        push_wrapped(
            &mut body_lines,
            Line::from(vec![
                Span::styled(icon, style),
                Span::styled(banner.message.clone(), style),
            ]),
            inner_w,
        );
        body_lines.push(Line::default());
    }

    // Idle Setup timeout warning in final 60s
    if let Some(rem) = state.prompt_timeout_warning_remaining() {
        push_wrapped(
            &mut body_lines,
            Line::from(Span::styled(
                format!(
                    "▲ Idle timeout in {}s — press any key to keep configuring",
                    rem.as_secs()
                ),
                theme.warn_style().add_modifier(Modifier::BOLD),
            )),
            inner_w,
        );
    }

    if state.is_running() {
        let mut section_lines = Vec::new();
        build_running_lines(&mut section_lines, state, inner_w, theme);
        for line in section_lines {
            push_wrapped(&mut body_lines, line, inner_w);
        }
    } else if show_drift {
        build_drift_lines(
            &mut body_lines,
            &mut body_hits,
            state,
            &selected_drifts,
            inner_w,
            theme,
        );
    } else if state.phase == RunPhase::Setup
        || (state.mode == TuiMode::Plan && state.finish_summary.is_none())
    {
        build_setup_lines(&mut body_lines, &mut body_hits, state, inner_w, theme);
    } else {
        let mut section_lines = Vec::new();
        build_summary_lines(&mut section_lines, state, inner_w, theme);
        for line in section_lines {
            push_wrapped(&mut body_lines, line, inner_w);
        }
    }

    // Dedicated UFW SSH countdown bar renders whenever active (even after UFW finishes).
    if let Some(fw) = state.firewall_countdown {
        if !body_lines.is_empty() {
            body_lines.push(Line::default());
        }
        let mut fw_lines = Vec::new();
        push_firewall_countdown(
            &mut fw_lines,
            fw.seconds_remaining,
            fw.total_seconds,
            state.anim_frame,
            inner_w,
            theme,
        );
        for line in fw_lines {
            push_wrapped(&mut body_lines, line, inner_w);
        }
    }

    let max_scroll = body_lines
        .len()
        .saturating_sub(body_area.height as usize)
        .min(u16::MAX as usize) as u16;
    state.last_inspector_max_scroll.set(max_scroll);
    let effective_scroll = state.inspector_scroll.min(max_scroll);

    if body_area.width > 0 && body_area.height > 0 {
        frame.render_widget(
            Paragraph::new(body_lines)
                .style(theme.bg_style())
                .scroll((effective_scroll, 0)),
            body_area,
        );
        let mut hm = state.hit_map.borrow_mut();
        for (rect, target) in body_hits {
            if rect.y >= effective_scroll && (rect.y - effective_scroll) < body_area.height {
                let screen_y = body_area.y.saturating_add(rect.y - effective_scroll);
                let screen_x = body_area.x.saturating_add(rect.x);
                let clipped_w = rect.width.min(body_area.right().saturating_sub(screen_x));
                if clipped_w > 0 {
                    hm.push(Rect::new(screen_x, screen_y, clipped_w, 1), target);
                }
            }
        }
    }
}

fn push_wrapped(body_lines: &mut Vec<Line<'static>>, line: Line<'static>, width: usize) {
    body_lines.extend(wrap_line_exact(line, width));
}

struct ModuleCounts {
    ready: usize,
    removed: usize,
    warned: usize,
    actions: usize,
    failed: usize,
    not_run: usize,
}

fn count_modules(state: &AppState) -> ModuleCounts {
    let mut counts = ModuleCounts {
        ready: 0,
        removed: 0,
        warned: 0,
        actions: 0,
        failed: 0,
        not_run: 0,
    };
    for m in &state.modules {
        match m.status {
            ModuleVisualStatus::Ok => counts.ready += 1,
            ModuleVisualStatus::Removed => counts.removed += 1,
            ModuleVisualStatus::Warned | ModuleVisualStatus::Drift => counts.warned += 1,
            ModuleVisualStatus::NeedsAction | ModuleVisualStatus::PendingRemoval => {
                counts.actions += 1
            }
            ModuleVisualStatus::Failed => counts.failed += 1,
            ModuleVisualStatus::NotRun | ModuleVisualStatus::Blocked => counts.not_run += 1,
            _ => {}
        }
    }
    counts
}

fn render_finish_banner(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    show_drift: bool,
    theme: &Theme,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let width = area.width as usize;
    let outcome = state.finish_outcome();
    let color = outcome_color(outcome, theme);
    let sweep_p = state
        .finish_anim
        .filter(|a| !a.is_setup_plan)
        .map(|a| a.progress());
    let icon = finish_glyph(outcome, sweep_p, state.anim_frame);
    let verb = state.finish_mode_verb();
    let elapsed_str = format_mm_ss(state.run_elapsed);
    let pct = state.completion_percent();
    let accent_text_style = if theme.is_no_color {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(color).add_modifier(Modifier::BOLD)
    };
    let quit_style = if outcome == FinishOutcome::Success {
        theme.pill_style(color)
    } else {
        theme.key_pill_style()
    };

    if area.height < 3 {
        let state_word = if outcome == FinishOutcome::Failed {
            "FAILED"
        } else {
            "DONE"
        };
        let quit_chip = ChipSpec {
            label: " q Quit ".to_string(),
            style: quit_style,
            gap_after: 0,
            hit: Some(HitTarget::TriggerKey(KeyAction::Quit)),
        };
        let quit_w = quit_chip.label.chars().count();
        let left_raw = format!("{icon} {verb} {state_word} · {elapsed_str}");
        let left_budget = width.saturating_sub(quit_w + 1);
        let left_shown = truncate_right(&left_raw, left_budget);
        let left_len = left_shown.chars().count();
        let pad = width.saturating_sub(left_len + quit_w);
        let quit_x = area
            .x
            .saturating_add(left_len.saturating_add(pad).min(width) as u16);
        let (quit_lines, quit_hits) =
            layout_chip_lines(None, vec![quit_chip], width.min(quit_w), area.y, quit_x);
        let mut spans = vec![Span::styled(left_shown, accent_text_style)];
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), theme.bg_style()));
        }
        if let Some(first_line) = quit_lines.into_iter().next() {
            spans.extend(first_line.spans);
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(theme.bg_style()),
            area,
        );
        let mut hm = state.hit_map.borrow_mut();
        for (rect, target) in quit_hits {
            if rect.y == area.y && rect.x < area.right() {
                hm.push(rect, target);
            }
        }
        return;
    }

    let status_word = match outcome {
        FinishOutcome::Failed => "FAILED",
        FinishOutcome::Attention => match classify_finish_attention(state) {
            FinishAttentionKind::Drift(_) => "COMPLETE (DRIFT)",
            FinishAttentionKind::Action => "COMPLETE (ACTION)",
            FinishAttentionKind::Warn => "COMPLETE (WARNINGS)",
        },
        FinishOutcome::Success => "COMPLETE",
    };

    // Row 1: headline + finish bar + percent
    let headline = format!("{icon} {verb} {status_word}");
    let time_part = format!(" · {elapsed_str}");
    let pct_str = format!(" {pct:>3}%");
    let head_len = headline.chars().count() + time_part.chars().count();
    let bar_w = width.saturating_sub(head_len + 2 + pct_str.chars().count());
    let row1 = if bar_w >= 4 {
        let mut spans = vec![
            Span::styled(headline, accent_text_style),
            Span::styled(time_part, theme.dim_style()),
            Span::styled("  ", theme.bg_style()),
        ];
        spans.extend(finish_bar_spans(bar_w, pct, color, sweep_p, theme));
        spans.push(Span::styled(pct_str, accent_text_style));
        Line::from(spans)
    } else {
        Line::from(Span::styled(
            truncate_right(&format!("{headline}{time_part}{pct_str}"), width),
            accent_text_style,
        ))
    };

    // Row 2: compact counts on the left + action pills on the right
    let counts = count_modules(state);
    let counts_text = if state.mode == TuiMode::Plan {
        let mut parts = vec![format!("{} planned", counts.ready)];
        if counts.removed > 0 {
            parts.push(format!("{} removed", counts.removed));
        }
        if counts.warned > 0 {
            parts.push(format!("{} warn", counts.warned));
        }
        if counts.actions > 0 {
            parts.push(format!("{} action", counts.actions));
        }
        if counts.failed > 0 {
            parts.push(format!("{} failed", counts.failed));
        }
        parts.join(" · ")
    } else {
        let mut parts = vec![format!("{} ready", counts.ready)];
        if counts.removed > 0 {
            parts.push(format!("{} removed", counts.removed));
        }
        parts.push(format!("{} warn", counts.warned));
        if counts.actions > 0 {
            parts.push(format!("{} action", counts.actions));
        }
        parts.push(format!("{} failed", counts.failed));
        if counts.not_run > 0 {
            parts.push(format!("{} not run", counts.not_run));
        }
        parts.join(" · ")
    };

    let mut action_chips: Vec<ChipSpec> = Vec::new();
    if !state.failed_modules.is_empty() && !state.mode.is_readonly() {
        action_chips.push(ChipSpec {
            label: " R Repair ".to_string(),
            style: theme.pill_style(theme.err),
            gap_after: 1,
            hit: Some(HitTarget::TriggerKey(KeyAction::RepairFailed)),
        });
    }
    if !state.drifts.is_empty() {
        if show_drift {
            action_chips.push(ChipSpec {
                label: " Esc Summary ".to_string(),
                style: theme.key_pill_style(),
                gap_after: 1,
                hit: Some(HitTarget::ShowSummary),
            });
        } else {
            action_chips.push(ChipSpec {
                label: " d Drift ".to_string(),
                style: theme.pill_style(theme.warn),
                gap_after: 1,
                hit: Some(HitTarget::TriggerKey(KeyAction::FocusDrift)),
            });
        }
    }
    action_chips.push(ChipSpec {
        label: " q Quit ".to_string(),
        style: quit_style,
        gap_after: 0,
        hit: Some(HitTarget::TriggerKey(KeyAction::Quit)),
    });

    let actions_w: usize = action_chips
        .iter()
        .enumerate()
        .map(|(i, c)| {
            c.label.chars().count()
                + if i + 1 < action_chips.len() {
                    c.gap_after
                } else {
                    0
                }
        })
        .sum();
    let left_budget = width.saturating_sub(actions_w + 1);
    let left_shown = truncate_right(&counts_text, left_budget);
    let left_len = left_shown.chars().count();
    let pad = width.saturating_sub(left_len + actions_w);
    let actions_x = area
        .x
        .saturating_add(left_len.saturating_add(pad).min(width) as u16);
    let row2_y = area.y.saturating_add(1);
    let (action_lines, action_hits) =
        layout_chip_lines(None, action_chips, width.min(actions_w), row2_y, actions_x);
    let mut row2_spans = Vec::new();
    if left_len > 0 {
        row2_spans.push(Span::styled(left_shown, theme.dim_style()));
    }
    if pad > 0 {
        row2_spans.push(Span::styled(" ".repeat(pad), theme.bg_style()));
    }
    if let Some(first_action_line) = action_lines.into_iter().next() {
        row2_spans.extend(first_action_line.spans);
    }

    // Row 3: horizontal divider tinted by outcome color
    let divider_style = if theme.is_no_color {
        Style::default().add_modifier(Modifier::DIM)
    } else {
        Style::default().fg(color)
    };
    let row3 = Line::from(Span::styled("─".repeat(width), divider_style));

    frame.render_widget(
        Paragraph::new(vec![row1, Line::from(row2_spans), row3]).style(theme.bg_style()),
        area,
    );

    let mut hm = state.hit_map.borrow_mut();
    for (rect, target) in action_hits {
        if rect.y == row2_y && rect.x < area.right() {
            hm.push(rect, target);
        }
    }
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
    if state.is_finished() {
        let state_word = if state.finish_outcome() == FinishOutcome::Failed {
            "failed"
        } else {
            "done"
        };
        if state.is_showing_selected_drift() {
            return format!("{state_word} · {} · drift", selected.as_str());
        }
        return format!("{state_word} · {}", selected.as_str());
    }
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
    body_lines: &mut Vec<Line<'static>>,
    body_hits: &mut Vec<(Rect, HitTarget)>,
    state: &AppState,
    width: usize,
    theme: &Theme,
) {
    let editable = !state.mode.is_readonly() && state.phase == RunPhase::Setup;

    // Inline target account chips (`Accounts [u]: ` prefix cycles accounts)
    if state.available_accounts.is_empty() {
        let joined = if state.selected_users.is_empty() {
            "none".to_string()
        } else {
            state.selected_users.join(", ")
        };
        if let Ok(start_y) = u16::try_from(body_lines.len()) {
            let (acct_lines, acct_hits) = layout_chip_lines(
                None,
                vec![
                    ChipSpec {
                        label: "Accounts [u]: ".to_string(),
                        style: theme.dim_style(),
                        gap_after: 0,
                        hit: editable.then_some(HitTarget::CycleAccounts),
                    },
                    ChipSpec {
                        label: joined,
                        style: theme.accent2_style(),
                        gap_after: 0,
                        hit: None,
                    },
                ],
                width,
                start_y,
                0,
            );
            body_lines.extend(acct_lines);
            body_hits.extend(acct_hits);
        } else {
            push_wrapped(
                body_lines,
                Line::from(vec![
                    Span::styled("Accounts [u]: ", theme.dim_style()),
                    Span::styled(joined, theme.accent2_style()),
                ]),
                width,
            );
        }
    } else {
        let mut chips: Vec<ChipSpec> = vec![ChipSpec {
            label: "Accounts [u]: ".to_string(),
            style: theme.dim_style(),
            gap_after: 0,
            hit: editable.then_some(HitTarget::CycleAccounts),
        }];
        chips.extend(state.available_accounts.iter().map(|acct| {
            let is_sel = state.selected_users.iter().any(|u| u == &acct.name);
            ChipSpec {
                label: if is_sel {
                    format!(" ● {} ", acct.name)
                } else {
                    format!(" ○ {} ", acct.name)
                },
                style: if is_sel {
                    theme.pill_style(theme.accent)
                } else {
                    theme.dim_style()
                },
                gap_after: 1,
                hit: editable.then(|| HitTarget::ToggleAccount(acct.name.clone())),
            }
        }));
        if let Ok(start_y) = u16::try_from(body_lines.len()) {
            let (acct_lines, acct_hits) = layout_chip_lines(None, chips, width, start_y, 0);
            body_lines.extend(acct_lines);
            body_hits.extend(acct_hits);
        }
    }
    body_lines.push(Line::default());

    // Selected module header + enabled badge + description
    let entry = state.selected_module();
    let (badge_label, badge_style, badge_hit) = if entry.excluded {
        (" FILTERED ", theme.pill_style(theme.warn), None)
    } else if entry.enabled {
        (
            " ON ",
            theme.pill_style(theme.ok),
            editable.then_some(HitTarget::ToggleSelectedModule),
        )
    } else if entry.status == ModuleVisualStatus::PendingRemoval {
        if state.purge {
            (
                " PURGE ",
                theme.pill_style(theme.err),
                editable.then_some(HitTarget::ToggleSelectedModule),
            )
        } else {
            (
                " REMOVE ",
                theme.pill_style(theme.warn),
                editable.then_some(HitTarget::ToggleSelectedModule),
            )
        }
    } else {
        (
            " OFF ",
            theme.pill_style(theme.dim),
            editable.then_some(HitTarget::ToggleSelectedModule),
        )
    };
    let header_start_y = u16::try_from(body_lines.len()).unwrap_or(u16::MAX);
    let (mut header_lines, header_hits) = layout_chip_lines(
        Some((
            format!("{} ", entry.id.as_str()),
            theme.text_style().add_modifier(Modifier::BOLD),
        )),
        vec![ChipSpec {
            label: badge_label.to_string(),
            style: badge_style,
            gap_after: 0,
            hit: badge_hit,
        }],
        width,
        header_start_y,
        0,
    );
    if header_start_y < u16::MAX {
        body_hits.extend(header_hits);
    }
    let used_col: usize = header_lines
        .last()
        .map(|l| l.spans.iter().map(|s| s.content.chars().count()).sum())
        .unwrap_or(0);
    if let Some(last) = header_lines.last_mut() {
        if used_col + 3 <= width {
            let mut wrapped_desc = wrap_line_exact(
                Line::from(vec![
                    Span::raw(" ".repeat(used_col)),
                    Span::styled(format!("  {}", entry.description), theme.dim_style()),
                ]),
                width,
            );
            if let Some(first_desc) = wrapped_desc.first_mut() {
                if let Some(first_span) = first_desc.spans.first_mut() {
                    let trimmed: String = first_span.content.chars().skip(used_col).collect();
                    if trimmed.is_empty() {
                        first_desc.spans.remove(0);
                    } else {
                        *first_span.content.to_mut() = trimmed;
                    }
                }
                last.spans.extend(std::mem::take(&mut first_desc.spans));
            }
            header_lines.extend(wrapped_desc.into_iter().skip(1));
        } else {
            header_lines.extend(wrap_line_exact(
                Line::from(Span::styled(
                    entry.description.to_string(),
                    theme.dim_style(),
                )),
                width,
            ));
        }
    }
    body_lines.extend(header_lines);

    // Inline quick options
    let options = state.quick_options_for(entry.id);
    if !options.is_empty() {
        let focused_idx = state.selected_option_idx % options.len();
        let opt_chips: Vec<ChipSpec> = options
            .iter()
            .enumerate()
            .map(|(idx, opt)| {
                let marker = if idx == focused_idx { "▸" } else { " " };
                let style = if idx == focused_idx {
                    theme.accent2_style().add_modifier(Modifier::BOLD)
                } else if opt.active {
                    theme.ok_style()
                } else {
                    theme.dim_style()
                };
                ChipSpec {
                    label: format!("{marker}[{}] {}: {}", opt.key, opt.label, opt.value),
                    style,
                    gap_after: 2,
                    hit: editable.then_some(HitTarget::ToggleQuickOption(idx)),
                }
            })
            .collect();
        if let Ok(start_y) = u16::try_from(body_lines.len()) {
            let (opt_lines, opt_hits) = layout_chip_lines(
                Some(("Options [o / 1-5]: ".to_string(), theme.dim_style())),
                opt_chips,
                width,
                start_y,
                0,
            );
            body_lines.extend(opt_lines);
            body_hits.extend(opt_hits);
        }
    }

    // Live plan preview lines or config preview
    body_lines.push(Line::default());
    if let Some(ref summary) = state.finish_summary {
        push_wrapped(
            body_lines,
            Line::from(vec![
                Span::styled(
                    "Last plan: ",
                    theme.accent2_style().add_modifier(Modifier::BOLD),
                ),
                Span::styled(summary.clone(), theme.text_style()),
            ]),
            width,
        );
    }
    if state.unacknowledged_drift_count() > 0 {
        push_wrapped(
            body_lines,
            Line::from(vec![
                Span::styled(" d ", theme.pill_style(theme.warn)),
                Span::styled(
                    format!(
                        " Inspect {} configuration drift diff(s)",
                        state.unacknowledged_drift_count()
                    ),
                    theme.warn_style(),
                ),
            ]),
            width,
        );
    }
    push_wrapped(
        body_lines,
        Line::from(Span::styled(
            "Plan preview:",
            theme.accent_style().add_modifier(Modifier::BOLD),
        )),
        width,
    );
    if !entry.plan_lines.is_empty() {
        for pl in entry.plan_lines.iter().take(6) {
            push_wrapped(
                body_lines,
                Line::from(vec![
                    Span::styled("  · ", theme.accent2_style()),
                    Span::styled(pl.clone(), theme.text_style()),
                ]),
                width,
            );
        }
    } else {
        for pl in preview_config_lines(state, entry.id) {
            push_wrapped(
                body_lines,
                Line::from(vec![
                    Span::styled("  · ", theme.dim_style()),
                    Span::styled(pl, theme.dim_style()),
                ]),
                width,
            );
        }
    }

    // Inline action bar
    body_lines.push(Line::default());
    if state.mode.is_readonly() {
        push_wrapped(
            body_lines,
            Line::from(vec![
                Span::styled("Read-only mode · ", theme.warn_style()),
                Span::styled("Apply with: ", theme.dim_style()),
                Span::styled(
                    state.format_apply_hint(),
                    theme.text_style().add_modifier(Modifier::BOLD),
                ),
            ]),
            width,
        );
    } else {
        let action_chips = vec![
            ChipSpec {
                label: " p Plan ".to_string(),
                style: theme.key_pill_style(),
                gap_after: 2,
                hit: Some(HitTarget::TriggerKey(KeyAction::RunPlan)),
            },
            ChipSpec {
                label: " Enter Save & Apply ".to_string(),
                style: theme.pill_style(theme.ok),
                gap_after: 2,
                hit: Some(HitTarget::TriggerKey(KeyAction::SaveAndApply)),
            },
            ChipSpec {
                label: " e Edit YAML in $EDITOR ".to_string(),
                style: theme.key_pill_style(),
                gap_after: 0,
                hit: Some(HitTarget::TriggerKey(KeyAction::OpenEditor)),
            },
        ];
        if let Ok(start_y) = u16::try_from(body_lines.len()) {
            let (action_lines, action_hits) =
                layout_chip_lines(None, action_chips, width, start_y, 0);
            body_lines.extend(action_lines);
            body_hits.extend(action_hits);
        }
    }
}

fn build_drift_lines(
    body_lines: &mut Vec<Line<'static>>,
    body_hits: &mut Vec<(Rect, HitTarget)>,
    state: &AppState,
    drifts: &[&DriftEntry],
    width: usize,
    theme: &Theme,
) {
    if drifts.is_empty() {
        return;
    }

    let selected_idx = state.selected_drift_idx.min(drifts.len() - 1);
    let drift = drifts[selected_idx];

    if drifts.len() > 1 {
        let mut chips: Vec<ChipSpec> = Vec::with_capacity(drifts.len() + 1);
        chips.push(ChipSpec {
            label: "Resources: ".to_string(),
            style: theme.dim_style(),
            gap_after: 0,
            hit: None,
        });
        for (idx, item) in drifts.iter().enumerate() {
            let is_sel = idx == selected_idx;
            let marker = if is_sel { "●" } else { "○" };
            let short = short_resource_label(&item.resource);
            let style = match item.resolution {
                DriftResolution::AcceptedPersisted => {
                    if is_sel {
                        theme.pill_style(theme.ok)
                    } else {
                        theme.ok_style()
                    }
                }
                DriftResolution::KeptSession => {
                    if is_sel {
                        theme.pill_style(theme.accent2)
                    } else {
                        theme.accent2_style()
                    }
                }
                DriftResolution::Unresolved => {
                    if is_sel {
                        theme.pill_style(theme.warn)
                    } else {
                        theme.dim_style()
                    }
                }
            };
            chips.push(ChipSpec {
                label: format!("[ {marker} {} {short} ]", idx + 1),
                style,
                gap_after: if idx + 1 < drifts.len() { 1 } else { 0 },
                hit: Some(HitTarget::SelectDriftResource(idx)),
            });
        }
        if let Ok(start_y) = u16::try_from(body_lines.len()) {
            let (res_lines, res_hits) = layout_chip_lines(None, chips, width, start_y, 0);
            body_lines.extend(res_lines);
            body_hits.extend(res_hits);
        }
        body_lines.push(Line::default());
    }

    let ack_badge = match drift.resolution {
        DriftResolution::AcceptedPersisted => {
            Span::styled(" ✔ ACCEPTED (SAVED) ", theme.pill_style(theme.ok))
        }
        DriftResolution::KeptSession => {
            Span::styled(" ✔ KEPT (SESSION) ", theme.pill_style(theme.accent2))
        }
        DriftResolution::Unresolved => Span::styled(" ▲ DRIFT ", theme.pill_style(theme.warn)),
    };
    push_wrapped(
        body_lines,
        Line::from(vec![
            ack_badge,
            Span::styled(
                format!(" {} ", drift.resource),
                theme.text_style().add_modifier(Modifier::BOLD),
            ),
        ]),
        width,
    );
    push_wrapped(
        body_lines,
        Line::from(vec![
            Span::styled("  Baseline: ", theme.dim_style()),
            Span::styled(drift.baseline_status.clone(), theme.warn_style()),
        ]),
        width,
    );
    if drift.resolution == DriftResolution::KeptSession {
        push_wrapped(
            body_lines,
            Line::from(Span::styled(
                "  Acknowledged for this session only — baseline hashes on disk unchanged.",
                theme.accent2_style(),
            )),
            width,
        );
    } else if drift.resolution == DriftResolution::AcceptedPersisted {
        push_wrapped(
            body_lines,
            Line::from(Span::styled(
                "  Accepted and saved to baseline — future runs will keep this local state.",
                theme.ok_style(),
            )),
            width,
        );
    }
    if !drift.acceptable {
        push_wrapped(
            body_lines,
            Line::from(Span::styled(
                "  Removal drift cannot be accepted — re-enable the module to keep it, or press r / pass --restore-config to remove it.",
                theme.accent2_style(),
            )),
            width,
        );
    }

    if !drift.details.is_empty() {
        if !drift.details.fields.is_empty() {
            body_lines.push(Line::default());
            push_wrapped(
                body_lines,
                Line::from(Span::styled(
                    "  Changes:",
                    theme.text_style().add_modifier(Modifier::BOLD),
                )),
                width,
            );
            for field in &drift.details.fields {
                push_wrapped(
                    body_lines,
                    Line::from(vec![
                        Span::styled(format!("    {}: ", field.name), theme.dim_style()),
                        Span::styled(field.expected.clone(), theme.err_style()),
                        Span::styled("  →  ", theme.dim_style()),
                        Span::styled(field.observed.clone(), theme.warn_style()),
                    ]),
                    width,
                );
            }
        }

        for file in &drift.details.files {
            body_lines.push(Line::default());
            push_wrapped(
                body_lines,
                Line::from(Span::styled(
                    format!("  File: {}", file.path),
                    theme.accent2_style().add_modifier(Modifier::BOLD),
                )),
                width,
            );
            push_wrapped(
                body_lines,
                Line::from(Span::styled(
                    "  --- expected (vm-init.yml)",
                    theme.err_style(),
                )),
                width,
            );
            push_wrapped(
                body_lines,
                Line::from(Span::styled(
                    "  +++ observed (on machine)",
                    theme.warn_style(),
                )),
                width,
            );
            if file.hunks.is_empty()
                && (file.expected_status != file.observed_status || file.truncated)
            {
                push_wrapped(
                    body_lines,
                    Line::from(Span::styled(
                        format!(
                            "    status: expected {} | observed {}",
                            file.expected_status, file.observed_status
                        ),
                        theme.dim_style(),
                    )),
                    width,
                );
            }
            for hunk in &file.hunks {
                push_wrapped(
                    body_lines,
                    Line::from(Span::styled(
                        format!("  {}", hunk.header),
                        theme.accent2_style(),
                    )),
                    width,
                );
                push_diff_lines(body_lines, &hunk.lines, width, theme);
            }
            if file.truncated {
                push_wrapped(
                    body_lines,
                    Line::from(Span::styled(
                        format!("  ... (diff truncated at {MAX_DIFF_LINES} lines)"),
                        theme.dim_style(),
                    )),
                    width,
                );
            }
        }

        if !drift.details.notes.is_empty() {
            body_lines.push(Line::default());
            push_wrapped(
                body_lines,
                Line::from(Span::styled(
                    "  Notes:",
                    theme.dim_style().add_modifier(Modifier::BOLD),
                )),
                width,
            );
            for note in &drift.details.notes {
                push_wrapped(
                    body_lines,
                    Line::from(Span::styled(format!("    • {note}"), theme.dim_style())),
                    width,
                );
            }
        }
    } else {
        let (hunks, truncated) =
            compute_unified_hunks(&drift.expected, &drift.observed, DEFAULT_DIFF_CONTEXT);
        if hunks.is_empty() {
            push_wrapped(
                body_lines,
                Line::from(Span::styled(
                    format!("  - {}", drift.expected),
                    theme.err_style(),
                )),
                width,
            );
            push_wrapped(
                body_lines,
                Line::from(Span::styled(
                    format!("  + {}", drift.observed),
                    theme.warn_style(),
                )),
                width,
            );
        } else {
            for hunk in &hunks {
                push_wrapped(
                    body_lines,
                    Line::from(Span::styled(
                        format!("  {}", hunk.header),
                        theme.accent2_style(),
                    )),
                    width,
                );
                push_diff_lines(body_lines, &hunk.lines, width, theme);
            }
            if truncated {
                push_wrapped(
                    body_lines,
                    Line::from(Span::styled(
                        format!("  ... (diff truncated at {MAX_DIFF_LINES} lines)"),
                        theme.dim_style(),
                    )),
                    width,
                );
            }
        }
    }

    body_lines.push(Line::default());
    let mid = state.selected_module_id();
    let can_accept_mode = state.can_accept_drift();
    let can_accept_selected = state.can_accept_entry(drift);
    let unresolved_acceptable_count = drifts
        .iter()
        .filter(|d| d.acceptable && d.resolution != DriftResolution::AcceptedPersisted)
        .count();

    let mut action_chips: Vec<ChipSpec> = Vec::new();
    if can_accept_selected {
        action_chips.push(ChipSpec {
            label: "[ a Accept drift ]".to_string(),
            style: theme.pill_style(theme.ok),
            gap_after: 1,
            hit: Some(HitTarget::TriggerKey(KeyAction::AcceptDrift)),
        });
    }
    if can_accept_mode && unresolved_acceptable_count > 1 {
        action_chips.push(ChipSpec {
            label: format!("[ A Accept all ({unresolved_acceptable_count}) ]"),
            style: theme.pill_style(theme.ok),
            gap_after: 1,
            hit: Some(HitTarget::TriggerKey(KeyAction::AcceptModuleDrifts)),
        });
    }
    if !state.mode.is_readonly() {
        action_chips.push(ChipSpec {
            label: "[ r Restore config ]".to_string(),
            style: theme.pill_style(theme.warn),
            gap_after: 1,
            hit: Some(HitTarget::TriggerKey(KeyAction::RestoreModule)),
        });
        action_chips.push(ChipSpec {
            label: "[ k Keep for session ]".to_string(),
            style: theme.key_pill_style(),
            gap_after: 0,
            hit: Some(HitTarget::TriggerKey(KeyAction::KeepDrift)),
        });
    } else {
        action_chips.push(ChipSpec {
            label: if can_accept_mode {
                "[ k Keep for session ]".to_string()
            } else {
                "[ k Keep for session (read-only) ]".to_string()
            },
            style: theme.key_pill_style(),
            gap_after: 0,
            hit: Some(HitTarget::TriggerKey(KeyAction::KeepDrift)),
        });
    }

    if let Ok(start_y) = u16::try_from(body_lines.len()) {
        let (action_lines, action_hits) = layout_chip_lines(None, action_chips, width, start_y, 0);
        body_lines.extend(action_lines);
        body_hits.extend(action_hits);
    }

    if state.mode.is_readonly() {
        if !can_accept_mode
            && drift.acceptable
            && drift.resolution != DriftResolution::AcceptedPersisted
        {
            let label = if state.mode == TuiMode::Status && !state.is_root {
                "Accept with sudo: "
            } else {
                "Accept outside preview: "
            };
            push_wrapped(
                body_lines,
                Line::from(vec![
                    Span::styled(label, theme.warn_style()),
                    Span::styled(
                        state.format_accept_hint(mid),
                        theme.text_style().add_modifier(Modifier::BOLD),
                    ),
                ]),
                width,
            );
        }
        push_wrapped(
            body_lines,
            Line::from(vec![
                Span::styled("Restore outside read-only mode: ", theme.warn_style()),
                Span::styled(
                    state.format_restore_hint(mid),
                    theme.text_style().add_modifier(Modifier::BOLD),
                ),
            ]),
            width,
        );
    }
}

fn push_diff_lines(
    body_lines: &mut Vec<Line<'static>>,
    diff_lines: &[DiffLine],
    width: usize,
    theme: &Theme,
) {
    for diff_line in diff_lines {
        match diff_line {
            DiffLine::Removed(text) => push_wrapped(
                body_lines,
                Line::from(Span::styled(format!("  - {text}"), theme.err_style())),
                width,
            ),
            DiffLine::Added(text) => push_wrapped(
                body_lines,
                Line::from(Span::styled(format!("  + {text}"), theme.warn_style())),
                width,
            ),
            DiffLine::Context(text) => push_wrapped(
                body_lines,
                Line::from(Span::styled(format!("    {text}"), theme.dim_style())),
                width,
            ),
        }
    }
}

fn short_resource_label(resource: &str) -> String {
    if let Some((_, rest)) = resource.split_once("configuration for ") {
        if let Some((acct, path_part)) = rest.split_once(" (") {
            let trimmed_path = path_part.trim_end_matches(')');
            let base = trimmed_path
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(trimmed_path);
            return truncate_right(&format!("{acct} ({base})"), 28);
        }
    }
    let label = if resource.contains('/') {
        resource
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(resource)
    } else {
        resource
    };
    truncate_right(label, 28)
}

fn build_summary_lines(
    lines: &mut Vec<Line<'static>>,
    state: &AppState,
    _width: usize,
    theme: &Theme,
) {
    if !state.is_finished() {
        let counts = count_modules(state);
        let heading_label = if state.mode == TuiMode::Plan {
            "Planned"
        } else {
            "Ready"
        };
        let mut count_spans = vec![Span::styled(
            format!("{heading_label}: {}  ", counts.ready),
            theme.ok_style().add_modifier(Modifier::BOLD),
        )];
        if counts.removed > 0 {
            count_spans.push(Span::styled(
                format!("Removed: {}  ", counts.removed),
                theme.accent2_style().add_modifier(Modifier::BOLD),
            ));
        }
        count_spans.extend([
            Span::styled(format!("Warnings: {}  ", counts.warned), theme.warn_style()),
            Span::styled(format!("Actions: {}  ", counts.actions), theme.warn_style()),
            Span::styled(
                format!("Failed: {}  ", counts.failed),
                if counts.failed > 0 {
                    theme.err_style().add_modifier(Modifier::BOLD)
                } else {
                    theme.dim_style()
                },
            ),
            Span::styled(format!("Not run: {}", counts.not_run), theme.dim_style()),
        ]);
        lines.push(Line::from(count_spans));
    }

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
