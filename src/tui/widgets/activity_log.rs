use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};
use ratatui::Frame;

use crate::events::LogLevel;
use crate::tui::hit_map::HitTarget;
use crate::tui::state::{AppState, FocusPane};
use crate::tui::theme::Theme;
use crate::tui::widgets::{fill_rect_bg, truncate_right};

pub fn render_activity_log(frame: &mut Frame<'_>, area: Rect, state: &AppState, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let total_events = state.activity_logs.len();
    if !state.activity_collapse.is_expanded() || area.height == 1 {
        state
            .hit_map
            .borrow_mut()
            .push(area, HitTarget::ToggleActivityCollapse);
        fill_rect_bg(frame, area, theme.surface_style());
        let label = if state.is_finished() {
            format!(" ▸ Run Log (finished · {total_events} events) — press l to expand")
        } else {
            let status_word = if state.is_running() {
                "running"
            } else {
                "idle"
            };
            format!(" ▸ Live Activity ({status_word} · {total_events} events) — press l to expand")
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_right(&label, area.width as usize),
                theme.dim_style(),
            )))
            .style(theme.surface_style()),
            area,
        );
        return;
    }

    let focused = state.focus == FocusPane::ActivityLog;
    let left_title = if state.is_finished() {
        " ▾ Run Log (finished) "
    } else {
        " ▾ Live Activity "
    };
    let left_w = left_title.chars().count() as u16;
    let follow_badge = if state.activity_follow {
        "[FOLLOW]"
    } else {
        "[SCROLL]"
    };
    let right_title = format!(" {follow_badge} {total_events} · [l] collapse ");
    let right_w = right_title.chars().count() as u16;

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border_style(focused))
        .style(theme.log_style())
        .title(Span::styled(
            left_title,
            if focused {
                theme.accent_style().add_modifier(Modifier::BOLD)
            } else {
                theme.text_style().add_modifier(Modifier::BOLD)
            },
        ))
        .title_top(Line::from(Span::styled(right_title, theme.dim_style())).right_aligned());

    let inner = block.inner(area);
    frame.render_widget(block, area);
    {
        let mut hm = state.hit_map.borrow_mut();
        hm.push(area, HitTarget::FocusPane(FocusPane::ActivityLog));
        hm.push(
            Rect::new(area.x, area.y, area.width, 1),
            HitTarget::ToggleActivityCollapse,
        );
        let border_inner_w = area.width.saturating_sub(2);
        if left_w.saturating_add(right_w) <= border_inner_w {
            let badge_x = area
                .x
                .saturating_add(1)
                .saturating_add(border_inner_w - right_w)
                .saturating_add(1);
            let badge_w = follow_badge.chars().count() as u16;
            hm.push(
                Rect::new(badge_x, area.y, badge_w, 1),
                HitTarget::ToggleActivityFollow,
            );
        }
    }
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let show_filter = state.filter_input_active || !state.filter_text.is_empty();
    let (filter_area, log_area) = if show_filter && inner.height >= 2 {
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(1)])
            .split(inner);
        (Some(split[0]), split[1])
    } else {
        (None, inner)
    };

    let matched = state.filtered_activity_indices();

    if let Some(f_area) = filter_area {
        fill_rect_bg(frame, f_area, theme.surface_style());
        let cursor = if state.filter_input_active { "█" } else { "" };
        let summary = format!(
            " ({}/{} · Esc clear)",
            matched.len(),
            state.activity_logs.len()
        );
        let filter_line = Line::from(vec![
            Span::styled(" / ", theme.accent_style().add_modifier(Modifier::BOLD)),
            Span::styled(format!("{}{cursor}", state.filter_text), theme.text_style()),
            Span::styled(summary, theme.dim_style()),
        ]);
        frame.render_widget(
            Paragraph::new(filter_line).style(theme.surface_style()),
            f_area,
        );

        let mut hm = state.hit_map.borrow_mut();
        hm.push(f_area, HitTarget::FocusFilterInput);
        let clear_label = "Esc clear";
        let clear_offset = " / ".chars().count()
            + state.filter_text.chars().count()
            + cursor.chars().count()
            + format!(" ({}/{} · ", matched.len(), state.activity_logs.len())
                .chars()
                .count();
        if clear_offset < f_area.width as usize {
            let cx = f_area.x.saturating_add(clear_offset as u16);
            let cw = (clear_label.chars().count() as u16).min(f_area.right().saturating_sub(cx));
            if cw > 0 {
                hm.push(Rect::new(cx, f_area.y, cw, 1), HitTarget::ClearFilter);
            }
        }
    }

    if log_area.width == 0 || log_area.height == 0 {
        return;
    }

    let viewport_h = log_area.height as usize;
    state.last_activity_viewport_h.set(viewport_h.max(1));
    let total_matched = matched.len();
    let max_scroll = total_matched.saturating_sub(viewport_h);
    let scroll_pos = if state.activity_follow {
        max_scroll
    } else {
        state.activity_scroll.min(max_scroll)
    };

    let has_scrollbar = total_matched > viewport_h && log_area.width >= 6;
    let text_w = if has_scrollbar {
        (log_area.width - 1) as usize
    } else {
        log_area.width as usize
    };

    let mut rendered_lines: Vec<Line<'static>> = Vec::with_capacity(viewport_h);
    if matched.is_empty() {
        let empty_msg = if state.filter_text.is_empty() {
            "  Waiting for activity…"
        } else {
            "  No log entries match filter."
        };
        rendered_lines.push(Line::from(Span::styled(empty_msg, theme.dim_style())));
    } else {
        let end = (scroll_pos + viewport_h).min(total_matched);
        for &entry_idx in &matched[scroll_pos..end] {
            let entry = &state.activity_logs[entry_idx];
            let (icon, lvl_style) = level_badge(entry.level, theme);
            let mod_tag = entry
                .module
                .map(|m| format!("[{}] ", m.as_str()))
                .unwrap_or_default();
            let prefix_len = entry.timestamp.chars().count()
                + 1
                + icon.chars().count()
                + 1
                + mod_tag.chars().count();
            let msg_budget = text_w.saturating_sub(prefix_len);
            let msg = truncate_right(&entry.message, msg_budget);

            let mut spans = vec![
                Span::styled(format!("{} ", entry.timestamp), theme.dim_style()),
                Span::styled(format!("{icon} "), lvl_style),
            ];
            if !mod_tag.is_empty() {
                spans.push(Span::styled(mod_tag, theme.accent2_style()));
            }
            let msg_style = match entry.level {
                LogLevel::Fail => theme.err_style(),
                LogLevel::Warn | LogLevel::Removed => theme.warn_style(),
                LogLevel::Debug | LogLevel::Skip => theme.dim_style(),
                _ => theme.text_style(),
            };
            spans.push(Span::styled(msg, msg_style));
            rendered_lines.push(Line::from(spans));
        }
    }

    let text_rect = Rect::new(log_area.x, log_area.y, text_w as u16, log_area.height);
    frame.render_widget(
        Paragraph::new(rendered_lines).style(theme.log_style()),
        text_rect,
    );

    if has_scrollbar {
        let mut sb_state = ScrollbarState::new(total_matched).position(scroll_pos);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .thumb_style(if theme.is_no_color {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.accent)
            })
            .track_style(if theme.is_no_color {
                Style::default().add_modifier(Modifier::DIM)
            } else {
                Style::default().fg(theme.border)
            });
        frame.render_stateful_widget(scrollbar, log_area, &mut sb_state);
    }
}

fn level_badge(level: LogLevel, theme: &Theme) -> (&'static str, Style) {
    match level {
        LogLevel::Debug => ("·", theme.dim_style()),
        LogLevel::Info => ("ℹ", theme.accent_style()),
        LogLevel::Ok => ("✔", theme.ok_style()),
        LogLevel::Skip => ("○", theme.dim_style()),
        LogLevel::Warn => ("▲", theme.warn_style()),
        LogLevel::Fail => ("✘", theme.err_style()),
        LogLevel::Step => ("▶", theme.accent2_style()),
        LogLevel::Installed => ("+", theme.ok_style().add_modifier(Modifier::BOLD)),
        LogLevel::Upgraded => ("↑", theme.accent2_style().add_modifier(Modifier::BOLD)),
        LogLevel::Current => ("○", theme.ok_style()),
        LogLevel::Removed => ("−", theme.warn_style()),
    }
}
