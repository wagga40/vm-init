use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::Frame;

use crate::cli::VERSION;
use crate::events::NoteKind;
use crate::tui::state::{AppState, FinishOutcome, ModuleVisualStatus, RunPhase, TuiMode};
use crate::tui::theme::Theme;
use crate::tui::widgets::{
    fill_rect_bg, finish_bar_spans, format_mm_ss, outcome_color, shimmer_bar_spans, truncate_right,
};

pub fn render_header(frame: &mut Frame<'_>, area: Rect, state: &AppState, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let (pill_text, pill_color) = status_pill(state, theme);
    let timer_str = if let Some(rem) = state.prompt_timeout_warning_remaining() {
        format!(" ⏱ {}s", rem.as_secs())
    } else {
        format!(" {}", format_mm_ss(state.run_elapsed))
    };

    let users_label = state.selected_users.join(",");
    let wide_meta = if users_label.is_empty() {
        state.os_label.clone()
    } else {
        format!("{} · users: {users_label}", state.os_label)
    };

    if area.height >= 3 {
        let border_style = if state.is_finished() {
            let sweep_p = state
                .finish_anim
                .filter(|a| !a.is_setup_plan)
                .map(|a| a.progress());
            if sweep_p.is_some_and(|p| p < 0.35) {
                if theme.is_no_color {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.fg).add_modifier(Modifier::BOLD)
                }
            } else if theme.is_no_color {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(outcome_color(state.finish_outcome(), theme))
            }
        } else if state.phase == RunPhase::Stopping {
            theme.warn_style()
        } else {
            theme.accent_style()
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .style(theme.surface_style());
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if inner.width == 0 || inner.height == 0 {
            return;
        }
        render_header_line(
            frame, inner, &wide_meta, &pill_text, pill_color, &timer_str, theme,
        );
    } else {
        // Compact 1-row header
        fill_rect_bg(frame, area, theme.surface_style());
        render_header_line(
            frame,
            area,
            &users_label,
            &pill_text,
            pill_color,
            &timer_str,
            theme,
        );
    }
}

fn render_header_line(
    frame: &mut Frame<'_>,
    area: Rect,
    meta: &str,
    pill_text: &str,
    pill_color: Color,
    timer_str: &str,
    theme: &Theme,
) {
    let total_w = area.width as usize;
    let right_len = pill_text.chars().count() + timer_str.chars().count() + 1;
    let left_budget = total_w.saturating_sub(right_len + 1);

    let title_prefix = format!("◆ vm-init v{VERSION}");
    let mut left_spans = Vec::new();
    let title_len = title_prefix.chars().count();

    if left_budget >= title_len {
        left_spans.push(Span::styled(
            "◆ ",
            theme.accent_style().add_modifier(Modifier::BOLD),
        ));
        left_spans.push(Span::styled(
            format!("vm-init v{VERSION}"),
            theme.text_style().add_modifier(Modifier::BOLD),
        ));
        let remaining = left_budget.saturating_sub(title_len);
        if remaining > 4 && !meta.is_empty() {
            let meta_full = format!(" · {meta}");
            left_spans.push(Span::styled(
                truncate_right(&meta_full, remaining),
                theme.dim_style(),
            ));
        }
    } else {
        left_spans.push(Span::styled(
            truncate_right(&title_prefix, left_budget),
            theme.accent_style().add_modifier(Modifier::BOLD),
        ));
    }

    let used_left: usize = left_spans.iter().map(|s| s.content.chars().count()).sum();
    let pad = total_w.saturating_sub(used_left + right_len);

    let mut spans = left_spans;
    if pad > 0 {
        spans.push(Span::styled(" ".repeat(pad), theme.surface_style()));
    }
    spans.push(Span::styled(
        pill_text.to_string(),
        theme.pill_style(pill_color),
    ));
    let timer_style = if timer_str.contains('⏱') {
        theme.warn_style().add_modifier(Modifier::BOLD)
    } else {
        theme.dim_style()
    };
    spans.push(Span::styled(timer_str.to_string(), timer_style));

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(theme.surface_style()),
        area,
    );
}

pub fn render_compact_progress(frame: &mut Frame<'_>, area: Rect, state: &AppState, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    fill_rect_bg(frame, area, theme.bg_style());
    let (done, total) = state.completed_modules_count();
    let pct = state.completion_percent();
    let label = format!(" {done}/{total} · {pct:>3}% ");
    let bar_w = (area.width as usize).saturating_sub(label.chars().count() + 1);
    let mut spans = vec![Span::styled(label, theme.accent2_style())];
    if state.is_finished() || state.finish_anim.is_some() {
        let outcome = if state.is_finished() {
            state.finish_outcome()
        } else {
            state
                .finish_anim
                .map(|a| a.outcome)
                .unwrap_or(FinishOutcome::Success)
        };
        let bar_color = outcome_color(outcome, theme);
        let sweep_p = state.finish_anim.map(|a| a.progress());
        spans.extend(finish_bar_spans(bar_w, pct, bar_color, sweep_p, theme));
    } else {
        spans.extend(shimmer_bar_spans(
            bar_w,
            Some(pct),
            if state.is_running() {
                state.anim_frame
            } else {
                0
            },
            theme.accent,
            theme.accent2,
            theme,
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(theme.bg_style()),
        area,
    );
}

fn status_pill(state: &AppState, theme: &Theme) -> (String, Color) {
    let pulse_dot = if state.is_animating() && (state.anim_frame / 6).is_multiple_of(2) {
        "◉"
    } else {
        "●"
    };
    let unacked_drifts = state.unacknowledged_drift_count();

    if state.is_finished() {
        return match state.finish_outcome() {
            FinishOutcome::Failed => (" ✘ FAILED ".to_string(), theme.err),
            FinishOutcome::Attention => {
                if unacked_drifts > 0 {
                    (format!(" ▲ DONE · {unacked_drifts} DRIFT "), theme.warn)
                } else {
                    let has_action = state.firewall_countdown.is_some()
                        || state
                            .modules
                            .iter()
                            .any(|m| m.status == ModuleVisualStatus::NeedsAction)
                        || state.notes.iter().any(|n| n.kind == NoteKind::Action);
                    if has_action {
                        (" ▲ DONE · ACTION ".to_string(), theme.warn)
                    } else {
                        (" ▲ DONE · WARN ".to_string(), theme.warn)
                    }
                }
            }
            FinishOutcome::Success => {
                if state.mode == TuiMode::Plan {
                    (" ✔ PLAN DONE ".to_string(), theme.ok)
                } else {
                    (" ✔ DONE ".to_string(), theme.ok)
                }
            }
        };
    }

    match state.phase {
        RunPhase::Setup => {
            if unacked_drifts > 0 {
                (format!(" ● {unacked_drifts} DRIFT "), theme.warn)
            } else if state.finish_summary.is_some() {
                (" ● PLAN READY ".to_string(), theme.accent2)
            } else {
                (format!(" {pulse_dot} READY "), theme.accent)
            }
        }
        RunPhase::Planning => {
            if state.total_active > 0 {
                (
                    format!(
                        " {pulse_dot} PLANNING {}/{} ",
                        state.active_index, state.total_active
                    ),
                    theme.accent2,
                )
            } else {
                (format!(" {pulse_dot} PLANNING "), theme.accent2)
            }
        }
        RunPhase::Applying => {
            if state.total_active > 0 {
                (
                    format!(
                        " {pulse_dot} APPLYING {}/{} ",
                        state.active_index, state.total_active
                    ),
                    theme.accent,
                )
            } else {
                (format!(" {pulse_dot} APPLYING "), theme.accent)
            }
        }
        RunPhase::Verifying => {
            if state.total_active > 0 {
                (
                    format!(
                        " {pulse_dot} VERIFYING {}/{} ",
                        state.active_index, state.total_active
                    ),
                    theme.accent2,
                )
            } else {
                (format!(" {pulse_dot} VERIFYING "), theme.accent2)
            }
        }
        RunPhase::Stopping => (" ▲ STOPPING ".to_string(), theme.warn),
        RunPhase::Complete => {
            if unacked_drifts > 0 {
                (format!(" ● {unacked_drifts} DRIFT "), theme.warn)
            } else if state.mode == TuiMode::Plan && state.finish_summary.is_none() {
                (" ● PLAN READY ".to_string(), theme.accent2)
            } else {
                (" ● READY ".to_string(), theme.accent)
            }
        }
        RunPhase::Failed => (" ✘ FAILED ".to_string(), theme.err),
    }
}

#[allow(dead_code)]
fn _keep_style_imported(_: Style) {}
