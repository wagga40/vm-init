use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui::Frame;

use crate::config::ModuleId;
use crate::tui::hit_map::HitTarget;
use crate::tui::state::{AppState, FinishOutcome, FocusPane, ModuleEntry, ModuleVisualStatus};
use crate::tui::theme::Theme;
use crate::tui::widgets::{
    braille_spinner, finish_bar_spans, format_short_elapsed, outcome_color, shimmer_bar_spans,
    truncate_right,
};

pub fn render_modules_rail(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    theme: &Theme,
    is_overlay: bool,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    if is_overlay {
        frame.render_widget(Clear, area);
    }

    let focused = state.focus == FocusPane::Modules || is_overlay;
    let (done, total) = state.completed_modules_count();
    let right_title = if is_overlay {
        " [m] close ".to_string()
    } else {
        format!(" {done}/{total} ")
    };

    {
        let mut hm = state.hit_map.borrow_mut();
        hm.push(area, HitTarget::FocusPane(FocusPane::Modules));
        if is_overlay {
            let border_inner_w = area.width.saturating_sub(2);
            let close_w = right_title.chars().count() as u16;
            if border_inner_w >= close_w {
                let close_x = area
                    .x
                    .saturating_add(1)
                    .saturating_add(border_inner_w - close_w);
                hm.push(
                    Rect::new(close_x, area.y, close_w, 1),
                    HitTarget::ToggleModulesOverlay,
                );
            }
        }
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border_style(focused))
        .style(theme.bg_style())
        .title(Span::styled(
            " Modules ",
            if focused {
                theme.accent_style().add_modifier(Modifier::BOLD)
            } else {
                theme.text_style().add_modifier(Modifier::BOLD)
            },
        ))
        .title_top(Line::from(Span::styled(right_title, theme.dim_style())).right_aligned());

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let inner_w = inner.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(14);

    // Overall mini progress bar at top of rail
    let pct = state.completion_percent();
    let meta = format!(" {done}/{total} · {pct:>3}% ");
    let bar_w = inner_w.saturating_sub(meta.chars().count() + 1);
    let mut bar_spans = vec![Span::styled(meta, theme.accent2_style())];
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
        bar_spans.extend(finish_bar_spans(bar_w, pct, bar_color, sweep_p, theme));
    } else {
        bar_spans.extend(shimmer_bar_spans(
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
    lines.push(Line::from(bar_spans));

    if inner.height >= 13 {
        lines.push(Line::from(Span::styled(
            "─".repeat(inner_w),
            if theme.is_no_color {
                Style::default().add_modifier(Modifier::DIM)
            } else {
                Style::default().fg(theme.border)
            },
        )));
    }

    for (idx, entry) in state.modules.iter().enumerate() {
        let selected = idx == state.selected_module_idx;
        let row_line = format_module_row(entry, selected, inner_w, state, theme);
        lines.push(row_line);
    }

    // Scroll cleanly if terminal height is very short (e.g. Compact overlay at 40x12).
    let visible_rows = inner.height as usize;
    let header_rows = lines.len().saturating_sub(state.modules.len());
    let selected_line = header_rows + state.selected_module_idx;
    let scroll_y = if selected_line >= visible_rows {
        (selected_line + 1 - visible_rows) as u16
    } else {
        0
    };

    frame.render_widget(
        Paragraph::new(lines)
            .style(theme.bg_style())
            .scroll((scroll_y, 0)),
        inner,
    );

    let mut hm = state.hit_map.borrow_mut();
    for idx in 0..state.modules.len() {
        let line_y = header_rows + idx;
        if line_y >= scroll_y as usize && (line_y - scroll_y as usize) < visible_rows {
            let row_y = inner.y.saturating_add((line_y - scroll_y as usize) as u16);
            hm.push(
                Rect::new(inner.x, row_y, inner.width, 1),
                HitTarget::ModuleRow { index: idx },
            );
        }
    }
}

fn format_module_row(
    entry: &ModuleEntry,
    selected: bool,
    width: usize,
    state: &AppState,
    theme: &Theme,
) -> Line<'static> {
    let base_style = if selected {
        theme.selected_row_style()
    } else {
        theme.bg_style()
    };

    let (icon, icon_style) = match entry.status {
        ModuleVisualStatus::Ok => ("✔", theme.ok_style()),
        ModuleVisualStatus::Running => (
            braille_spinner(state.anim_frame),
            theme.accent2_style().add_modifier(Modifier::BOLD),
        ),
        ModuleVisualStatus::Drift
        | ModuleVisualStatus::Warned
        | ModuleVisualStatus::NeedsAction => ("▲", theme.warn_style()),
        ModuleVisualStatus::Failed => ("✘", theme.err_style()),
        ModuleVisualStatus::Blocked => ("⊘", theme.warn_style()),
        ModuleVisualStatus::PendingRemoval => (
            "−",
            if state.purge {
                theme.err_style()
            } else {
                theme.warn_style()
            },
        ),
        ModuleVisualStatus::Removed => ("−", theme.ok_style()),
        ModuleVisualStatus::Disabled | ModuleVisualStatus::Excluded => ("○", theme.dim_style()),
        ModuleVisualStatus::Queued | ModuleVisualStatus::NotRun => ("·", theme.dim_style()),
    };

    let (tag, tag_style) = if entry.id == ModuleId::Ufw {
        if let Some(fw) = state.firewall_countdown {
            (
                format!("SSH {}s", fw.seconds_remaining),
                theme.warn_style().add_modifier(Modifier::BOLD),
            )
        } else {
            default_status_tag(entry, state.purge, theme)
        }
    } else {
        default_status_tag(entry, state.purge, theme)
    };

    let bar_span = if selected {
        Span::styled(
            "▎",
            theme
                .accent_style()
                .patch(base_style)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(" ", base_style)
    };

    let name_raw = entry.id.as_str();
    let tag_len = tag.chars().count();
    // Layout: `▎`(1) + icon(1) + ` `(1) + name + gap(>=1) + tag + ` `(1)
    let fixed = 3 + tag_len + 1;
    let name_budget = width.saturating_sub(fixed);
    let name_shown = truncate_right(name_raw, name_budget);
    let name_len = name_shown.chars().count();
    let gap = width.saturating_sub(3 + name_len + tag_len + 1).max(1);

    let name_style = if selected {
        base_style
    } else if matches!(
        entry.status,
        ModuleVisualStatus::Disabled | ModuleVisualStatus::Excluded
    ) {
        theme.dim_style()
    } else if entry.status == ModuleVisualStatus::Running {
        theme.text_style().add_modifier(Modifier::BOLD)
    } else {
        theme.text_style()
    };

    let effective_icon_style = if selected && !theme.is_no_color {
        icon_style.bg(theme.surface)
    } else {
        icon_style
    };
    let effective_tag_style = if selected && !theme.is_no_color {
        tag_style.bg(theme.surface)
    } else {
        tag_style
    };

    Line::from(vec![
        bar_span,
        Span::styled(icon.to_string(), effective_icon_style),
        Span::styled(" ", base_style),
        Span::styled(name_shown, name_style),
        Span::styled(" ".repeat(gap), base_style),
        Span::styled(tag, effective_tag_style),
        Span::styled(" ", base_style),
    ])
}

fn default_status_tag(entry: &ModuleEntry, purge: bool, theme: &Theme) -> (String, Style) {
    match entry.status {
        ModuleVisualStatus::Running => match entry.progress_percent {
            Some(pct) => (format!("{pct}%"), theme.accent2_style()),
            None => ("run".to_string(), theme.accent2_style()),
        },
        ModuleVisualStatus::Ok => match entry.elapsed_ms {
            Some(ms) => (format_short_elapsed(ms), theme.ok_style()),
            None => ("ok".to_string(), theme.ok_style()),
        },
        ModuleVisualStatus::Drift => ("drift".to_string(), theme.warn_style()),
        ModuleVisualStatus::Warned => ("warn".to_string(), theme.warn_style()),
        ModuleVisualStatus::NeedsAction => ("action".to_string(), theme.warn_style()),
        ModuleVisualStatus::Failed => ("fail".to_string(), theme.err_style()),
        ModuleVisualStatus::Blocked => ("blocked".to_string(), theme.warn_style()),
        ModuleVisualStatus::PendingRemoval => {
            if purge {
                ("purge".to_string(), theme.err_style())
            } else {
                ("remove".to_string(), theme.warn_style())
            }
        }
        ModuleVisualStatus::Removed => ("removed".to_string(), theme.ok_style()),
        ModuleVisualStatus::Disabled => ("off".to_string(), theme.dim_style()),
        ModuleVisualStatus::Excluded => ("skip".to_string(), theme.dim_style()),
        ModuleVisualStatus::Queued => ("queued".to_string(), theme.dim_style()),
        ModuleVisualStatus::NotRun => ("not run".to_string(), theme.dim_style()),
    }
}
