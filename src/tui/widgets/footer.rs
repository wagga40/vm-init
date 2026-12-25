use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::tui::layout::LayoutTier;
use crate::tui::state::{AppState, FinishOutcome, RunPhase};
use crate::tui::theme::Theme;
use crate::tui::widgets::{fill_rect_bg, outcome_color, truncate_left};

struct FooterPill {
    key: &'static str,
    desc: &'static str,
    key_style: Style,
    desc_style: Style,
}

impl FooterPill {
    fn standard(key: &'static str, desc: &'static str, theme: &Theme) -> Self {
        Self {
            key,
            desc,
            key_style: theme.key_pill_style(),
            desc_style: theme.dim_style(),
        }
    }

    fn mouse(state: &AppState, theme: &Theme) -> Self {
        if state.mouse_enabled {
            Self::standard("M", "Mouse", theme)
        } else {
            Self {
                key: "M",
                desc: "Copy",
                key_style: theme.pill_style(theme.warn),
                desc_style: theme.warn_style(),
            }
        }
    }
}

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

    let mut pills: Vec<FooterPill> = Vec::new();
    if state.filter_input_active {
        pills.push(FooterPill::standard("Enter", "Apply filter", theme));
        pills.push(FooterPill::standard("Esc", "Clear", theme));
    } else if state.is_running() {
        pills.push(FooterPill::standard("i", "Insp", theme));
        pills.push(FooterPill::standard("l", "Log", theme));
        pills.push(FooterPill::mouse(state, theme));
        pills.push(FooterPill::standard("Tab", "Focus", theme));
        pills.push(FooterPill::standard("f", "Follow", theme));
        pills.push(FooterPill::standard("/", "Filter", theme));
        if tier == LayoutTier::Compact {
            pills.push(FooterPill::standard("m", "Modules", theme));
        }
        pills.push(FooterPill::standard("Ctrl+C", "Stop", theme));
    } else if state.is_finished() {
        let quit_color = if state.finish_outcome() == FinishOutcome::Success {
            outcome_color(FinishOutcome::Success, theme)
        } else {
            theme.accent
        };
        pills.push(FooterPill {
            key: "q",
            desc: "Quit",
            key_style: theme.pill_style(quit_color),
            desc_style: theme.text_style().add_modifier(Modifier::BOLD),
        });
        if !state.failed_modules.is_empty() && !state.mode.is_readonly() {
            pills.push(FooterPill {
                key: "R",
                desc: "Repair",
                key_style: theme.pill_style(theme.err),
                desc_style: theme.dim_style(),
            });
        }
        if !state.drifts.is_empty() {
            pills.push(FooterPill::standard("d", "Drift", theme));
            if state.is_showing_selected_drift() {
                pills.push(FooterPill::standard("k", "Keep", theme));
            }
            if !state.mode.is_readonly() {
                pills.push(FooterPill::standard("r", "Restore", theme));
            }
        }
        pills.push(FooterPill::mouse(state, theme));
        pills.push(FooterPill::standard("i", "Insp", theme));
        pills.push(FooterPill::standard("l", "Log", theme));
        pills.push(FooterPill::standard("↑↓", "Select", theme));
        pills.push(FooterPill::standard("Tab", "Focus", theme));
        pills.push(FooterPill::standard("/", "Filter", theme));
        if tier == LayoutTier::Compact {
            pills.push(FooterPill::standard("m", "Modules", theme));
        }
    } else if state.phase == RunPhase::Setup {
        pills.push(FooterPill::standard("Space", "Toggle", theme));
        pills.push(FooterPill::standard("p", "Plan", theme));
        pills.push(FooterPill::standard("Enter", "Apply", theme));
        pills.push(FooterPill::mouse(state, theme));
        pills.push(FooterPill::standard("i", "Insp", theme));
        pills.push(FooterPill::standard("l", "Log", theme));
        pills.push(FooterPill::standard("↑↓", "Select", theme));
        pills.push(FooterPill::standard("u", "Users", theme));
        pills.push(FooterPill::standard("o", "Opt", theme));
        pills.push(FooterPill::standard("e", "Edit", theme));
        if !state.drifts.is_empty() {
            pills.push(FooterPill::standard("d", "Drift", theme));
            if state.is_showing_selected_drift() {
                pills.push(FooterPill::standard("k", "Keep", theme));
            }
        }
        if tier == LayoutTier::Compact {
            pills.push(FooterPill::standard("m", "Modules", theme));
        }
        pills.push(FooterPill::standard("q", "Quit", theme));
    } else {
        pills.push(FooterPill::mouse(state, theme));
        pills.push(FooterPill::standard("i", "Insp", theme));
        pills.push(FooterPill::standard("l", "Log", theme));
        pills.push(FooterPill::standard("↑↓", "Select", theme));
        if !state.drifts.is_empty() {
            pills.push(FooterPill::standard("d", "Drift", theme));
            if state.is_showing_selected_drift() {
                pills.push(FooterPill::standard("k", "Keep", theme));
            }
            if !state.mode.is_readonly() {
                pills.push(FooterPill::standard("r", "Restore", theme));
            }
        }
        if !state.failed_modules.is_empty() && !state.mode.is_readonly() {
            pills.push(FooterPill::standard("R", "Repair", theme));
        }
        pills.push(FooterPill::standard("Tab", "Focus", theme));
        pills.push(FooterPill::standard("/", "Filter", theme));
        if tier == LayoutTier::Compact {
            pills.push(FooterPill::standard("m", "Modules", theme));
        }
        pills.push(FooterPill::standard("q", "Quit", theme));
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
        let cap = if total_w >= 110 { 36 } else { 22 };
        log_str.chars().count().min(cap) + 2
    } else {
        0
    };
    let left_limit = total_w.saturating_sub(min_right);

    for pill in pills {
        let chunk_w = pill.key.chars().count() + 2 + pill.desc.chars().count() + 2;
        if used + chunk_w > left_limit {
            break;
        }
        left_spans.push(Span::styled(format!(" {} ", pill.key), pill.key_style));
        left_spans.push(Span::styled(format!(" {} ", pill.desc), pill.desc_style));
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
