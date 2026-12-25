use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::tui::layout::LayoutTier;
use crate::tui::state::{AppState, RunPhase};
use crate::tui::theme::Theme;
use crate::tui::widgets::{fill_rect_bg, truncate_left};

pub fn render_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    tier: LayoutTier,
    theme: &Theme,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    fill_rect_bg(frame, area, theme.surface_style());

    let mut pills: Vec<(&str, &str)> = Vec::new();
    if state.filter_input_active {
        pills.push(("Enter", "Apply filter"));
        pills.push(("Esc", "Clear"));
    } else if state.is_running() {
        pills.push(("i/l", "Fold"));
        pills.push(("Tab", "Focus"));
        pills.push(("f", "Follow"));
        pills.push(("/", "Filter"));
        if tier == LayoutTier::Compact {
            pills.push(("m", "Modules"));
        }
        pills.push(("Ctrl+C", "Stop"));
    } else if state.phase == RunPhase::Setup {
        pills.push(("↑↓", "Select"));
        pills.push(("Space", "Toggle"));
        pills.push(("u", "Users"));
        pills.push(("o", "Opt"));
        pills.push(("p", "Plan"));
        pills.push(("Enter", "Apply"));
        pills.push(("e", "Edit"));
        if !state.drifts.is_empty() {
            pills.push(("d", "Drift"));
            if state.is_showing_selected_drift() {
                pills.push(("k", "Keep"));
            }
        }
        pills.push(("i/l", "Fold"));
        if tier == LayoutTier::Compact {
            pills.push(("m", "Modules"));
        }
        pills.push(("q", "Quit"));
    } else {
        pills.push(("↑↓", "Select"));
        if !state.drifts.is_empty() {
            pills.push(("d", "Drift"));
            if state.is_showing_selected_drift() {
                pills.push(("k", "Keep"));
            }
            if !state.mode.is_readonly() {
                pills.push(("r", "Restore"));
            }
        }
        if !state.failed_modules.is_empty() && !state.mode.is_readonly() {
            pills.push(("R", "Repair"));
        }
        pills.push(("i/l", "Fold"));
        pills.push(("Tab", "Focus"));
        pills.push(("/", "Filter"));
        if tier == LayoutTier::Compact {
            pills.push(("m", "Modules"));
        }
        pills.push(("q", "Quit"));
    }

    let log_str = state
        .log_path
        .as_ref()
        .map(|p| format!("log: {}", p.display()))
        .unwrap_or_default();

    let total_w = area.width as usize;
    let mut left_spans: Vec<Span<'static>> = vec![Span::styled(" ", theme.surface_style())];
    let mut used = 1usize;

    let min_right = if !log_str.is_empty() && total_w >= 80 {
        log_str.chars().count().min(36) + 2
    } else {
        0
    };
    let left_limit = total_w.saturating_sub(min_right);

    for (k, desc) in pills {
        let chunk_w = k.chars().count() + 2 + desc.chars().count() + 2;
        if used + chunk_w > left_limit {
            break;
        }
        left_spans.push(Span::styled(format!(" {k} "), theme.key_pill_style()));
        left_spans.push(Span::styled(format!(" {desc} "), theme.dim_style()));
        used += chunk_w;
    }

    if !log_str.is_empty() && total_w > used + 8 {
        let avail_right = total_w.saturating_sub(used + 2);
        let right_text = truncate_left(&log_str, avail_right);
        let pad = total_w.saturating_sub(used + right_text.chars().count() + 1);
        if pad > 0 {
            left_spans.push(Span::styled(" ".repeat(pad), theme.surface_style()));
        }
        left_spans.push(Span::styled(right_text, theme.dim_style()));
        left_spans.push(Span::styled(" ", theme.surface_style()));
    }

    frame.render_widget(
        Paragraph::new(Line::from(left_spans)).style(theme.surface_style()),
        area,
    );
}
