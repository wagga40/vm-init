use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::tui::hit_map::{HitTarget, KeyAction};
use crate::tui::layout::LayoutTier;
use crate::tui::state::{AppState, FinishOutcome, RunPhase};
use crate::tui::theme::Theme;
use crate::tui::widgets::{fill_rect_bg, outcome_color, truncate_left};

struct FooterPill {
    key: &'static str,
    desc: &'static str,
    key_style: Style,
    desc_style: Style,
    hit: Option<HitTarget>,
}

impl FooterPill {
    fn standard(
        key: &'static str,
        desc: &'static str,
        hit: Option<HitTarget>,
        theme: &Theme,
    ) -> Self {
        Self {
            key,
            desc,
            key_style: theme.key_pill_style(),
            desc_style: theme.dim_style(),
            hit,
        }
    }

    fn mouse(state: &AppState, theme: &Theme) -> Self {
        let hit = Some(HitTarget::TriggerKey(KeyAction::ToggleMouse));
        if state.mouse_enabled {
            Self::standard("M", "Mouse", hit, theme)
        } else {
            Self {
                key: "M",
                desc: "Copy",
                key_style: theme.pill_style(theme.warn),
                desc_style: theme.warn_style(),
                hit,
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
        pills.push(FooterPill::standard("Enter", "Apply filter", None, theme));
        pills.push(FooterPill::standard(
            "Esc",
            "Clear",
            Some(HitTarget::ClearFilter),
            theme,
        ));
    } else if state.is_running() {
        pills.push(FooterPill::standard(
            "i",
            "Insp",
            Some(HitTarget::ToggleInspectorCollapse),
            theme,
        ));
        pills.push(FooterPill::standard(
            "l",
            "Log",
            Some(HitTarget::ToggleActivityCollapse),
            theme,
        ));
        pills.push(FooterPill::mouse(state, theme));
        pills.push(FooterPill::standard(
            "Tab",
            "Focus",
            Some(HitTarget::TriggerKey(KeyAction::CycleFocus)),
            theme,
        ));
        pills.push(FooterPill::standard(
            "f",
            "Follow",
            Some(HitTarget::ToggleActivityFollow),
            theme,
        ));
        pills.push(FooterPill::standard(
            "/",
            "Filter",
            Some(HitTarget::TriggerKey(KeyAction::StartFilter)),
            theme,
        ));
        if tier == LayoutTier::Compact {
            pills.push(FooterPill::standard(
                "m",
                "Modules",
                Some(HitTarget::ToggleModulesOverlay),
                theme,
            ));
        }
        pills.push(FooterPill::standard(
            "Ctrl+C",
            "Stop",
            Some(HitTarget::TriggerKey(KeyAction::CancelRun)),
            theme,
        ));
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
            hit: Some(HitTarget::TriggerKey(KeyAction::Quit)),
        });
        if !state.failed_modules.is_empty() && !state.mode.is_readonly() {
            pills.push(FooterPill {
                key: "R",
                desc: "Repair",
                key_style: theme.pill_style(theme.err),
                desc_style: theme.dim_style(),
                hit: Some(HitTarget::TriggerKey(KeyAction::RepairFailed)),
            });
        }
        if !state.drifts.is_empty() {
            pills.push(FooterPill::standard(
                "d",
                "Drift",
                Some(HitTarget::TriggerKey(KeyAction::FocusDrift)),
                theme,
            ));
            if state.is_showing_selected_drift() {
                pills.push(FooterPill::standard(
                    "k",
                    "Keep",
                    Some(HitTarget::TriggerKey(KeyAction::KeepDrift)),
                    theme,
                ));
            }
            if !state.mode.is_readonly() {
                pills.push(FooterPill::standard(
                    "r",
                    "Restore",
                    Some(HitTarget::TriggerKey(KeyAction::RestoreModule)),
                    theme,
                ));
            }
        }
        pills.push(FooterPill::mouse(state, theme));
        pills.push(FooterPill::standard(
            "i",
            "Insp",
            Some(HitTarget::ToggleInspectorCollapse),
            theme,
        ));
        pills.push(FooterPill::standard(
            "l",
            "Log",
            Some(HitTarget::ToggleActivityCollapse),
            theme,
        ));
        pills.push(FooterPill::standard("↑↓", "Select", None, theme));
        pills.push(FooterPill::standard(
            "Tab",
            "Focus",
            Some(HitTarget::TriggerKey(KeyAction::CycleFocus)),
            theme,
        ));
        pills.push(FooterPill::standard(
            "/",
            "Filter",
            Some(HitTarget::TriggerKey(KeyAction::StartFilter)),
            theme,
        ));
        if tier == LayoutTier::Compact {
            pills.push(FooterPill::standard(
                "m",
                "Modules",
                Some(HitTarget::ToggleModulesOverlay),
                theme,
            ));
        }
    } else if state.phase == RunPhase::Setup {
        pills.push(FooterPill::standard(
            "Space",
            "Toggle",
            Some(HitTarget::TriggerKey(KeyAction::ToggleSelectedModule)),
            theme,
        ));
        pills.push(FooterPill::standard(
            "p",
            "Plan",
            Some(HitTarget::TriggerKey(KeyAction::RunPlan)),
            theme,
        ));
        pills.push(FooterPill::standard(
            "Enter",
            "Apply",
            Some(HitTarget::TriggerKey(KeyAction::SaveAndApply)),
            theme,
        ));
        pills.push(FooterPill::mouse(state, theme));
        pills.push(FooterPill::standard(
            "i",
            "Insp",
            Some(HitTarget::ToggleInspectorCollapse),
            theme,
        ));
        pills.push(FooterPill::standard(
            "l",
            "Log",
            Some(HitTarget::ToggleActivityCollapse),
            theme,
        ));
        pills.push(FooterPill::standard("↑↓", "Select", None, theme));
        pills.push(FooterPill::standard(
            "u",
            "Users",
            Some(HitTarget::TriggerKey(KeyAction::CycleAccounts)),
            theme,
        ));
        pills.push(FooterPill::standard(
            "o",
            "Opt",
            Some(HitTarget::TriggerKey(KeyAction::ToggleQuickOption)),
            theme,
        ));
        pills.push(FooterPill::standard(
            "e",
            "Edit",
            Some(HitTarget::TriggerKey(KeyAction::OpenEditor)),
            theme,
        ));
        if !state.drifts.is_empty() {
            pills.push(FooterPill::standard(
                "d",
                "Drift",
                Some(HitTarget::TriggerKey(KeyAction::FocusDrift)),
                theme,
            ));
            if state.is_showing_selected_drift() {
                pills.push(FooterPill::standard(
                    "k",
                    "Keep",
                    Some(HitTarget::TriggerKey(KeyAction::KeepDrift)),
                    theme,
                ));
            }
        }
        if tier == LayoutTier::Compact {
            pills.push(FooterPill::standard(
                "m",
                "Modules",
                Some(HitTarget::ToggleModulesOverlay),
                theme,
            ));
        }
        pills.push(FooterPill::standard(
            "q",
            "Quit",
            Some(HitTarget::TriggerKey(KeyAction::Quit)),
            theme,
        ));
    } else {
        pills.push(FooterPill::mouse(state, theme));
        pills.push(FooterPill::standard(
            "i",
            "Insp",
            Some(HitTarget::ToggleInspectorCollapse),
            theme,
        ));
        pills.push(FooterPill::standard(
            "l",
            "Log",
            Some(HitTarget::ToggleActivityCollapse),
            theme,
        ));
        pills.push(FooterPill::standard("↑↓", "Select", None, theme));
        if !state.drifts.is_empty() {
            pills.push(FooterPill::standard(
                "d",
                "Drift",
                Some(HitTarget::TriggerKey(KeyAction::FocusDrift)),
                theme,
            ));
            if state.is_showing_selected_drift() {
                pills.push(FooterPill::standard(
                    "k",
                    "Keep",
                    Some(HitTarget::TriggerKey(KeyAction::KeepDrift)),
                    theme,
                ));
            }
            if !state.mode.is_readonly() {
                pills.push(FooterPill::standard(
                    "r",
                    "Restore",
                    Some(HitTarget::TriggerKey(KeyAction::RestoreModule)),
                    theme,
                ));
            }
        }
        if !state.failed_modules.is_empty() && !state.mode.is_readonly() {
            pills.push(FooterPill {
                key: "R",
                desc: "Repair",
                key_style: theme.pill_style(theme.err),
                desc_style: theme.dim_style(),
                hit: Some(HitTarget::TriggerKey(KeyAction::RepairFailed)),
            });
        }
        pills.push(FooterPill::standard(
            "Tab",
            "Focus",
            Some(HitTarget::TriggerKey(KeyAction::CycleFocus)),
            theme,
        ));
        pills.push(FooterPill::standard(
            "/",
            "Filter",
            Some(HitTarget::TriggerKey(KeyAction::StartFilter)),
            theme,
        ));
        if tier == LayoutTier::Compact {
            pills.push(FooterPill::standard(
                "m",
                "Modules",
                Some(HitTarget::ToggleModulesOverlay),
                theme,
            ));
        }
        pills.push(FooterPill::standard(
            "q",
            "Quit",
            Some(HitTarget::TriggerKey(KeyAction::Quit)),
            theme,
        ));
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

    {
        let mut hm = state.hit_map.borrow_mut();
        for pill in pills {
            let chunk_w = pill.key.chars().count() + 2 + pill.desc.chars().count() + 2;
            if used + chunk_w > left_limit {
                break;
            }
            if let Some(hit) = pill.hit {
                hm.push(
                    Rect::new(
                        area.x.saturating_add(used as u16),
                        area.y,
                        chunk_w as u16,
                        1,
                    ),
                    hit,
                );
            }
            left_spans.push(Span::styled(format!(" {} ", pill.key), pill.key_style));
            left_spans.push(Span::styled(format!(" {} ", pill.desc), pill.desc_style));
            used += chunk_w;
        }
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
