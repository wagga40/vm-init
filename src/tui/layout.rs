use ratatui::layout::{Constraint, Direction, Layout, Rect};

use crate::tui::state::AppState;

const WIDE_MIN_WIDTH: u16 = 110;
const WIDE_MIN_HEIGHT: u16 = 20;
const MEDIUM_MIN_WIDTH: u16 = 80;
const MEDIUM_MIN_HEIGHT: u16 = 18;
const WIDE_RAIL_WIDTH: u16 = 34;
const MEDIUM_RAIL_WIDTH: u16 = 26;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutTier {
    Wide,
    Medium,
    Compact,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiAreas {
    pub tier: LayoutTier,
    pub root: Rect,
    pub header: Rect,
    pub compact_progress: Option<Rect>,
    pub inspector: Rect,
    pub activity_log: Rect,
    pub gutter: Option<Rect>,
    pub modules_rail: Option<Rect>,
    pub modules_overlay: Option<Rect>,
    pub footer: Rect,
}

pub fn classify_tier(area: Rect) -> LayoutTier {
    if area.width < MEDIUM_MIN_WIDTH || area.height < MEDIUM_MIN_HEIGHT {
        LayoutTier::Compact
    } else if area.width >= WIDE_MIN_WIDTH && area.height >= WIDE_MIN_HEIGHT {
        LayoutTier::Wide
    } else {
        LayoutTier::Medium
    }
}

/// Compute strictly non-overlapping, zero-overflow Flipped Mission Control panes
/// across Wide (>=110x20), Medium (80..109), and Compact (<80 or <18) terminals.
pub fn compute_layout(area: Rect, state: &AppState) -> UiAreas {
    let tier = classify_tier(area);

    if area.width == 0 || area.height == 0 {
        let empty = Rect::new(area.x, area.y, 0, 0);
        return UiAreas {
            tier,
            root: area,
            header: empty,
            compact_progress: None,
            inspector: empty,
            activity_log: empty,
            gutter: None,
            modules_rail: None,
            modules_overlay: None,
            footer: empty,
        };
    }

    match tier {
        LayoutTier::Wide | LayoutTier::Medium => {
            let header_h = 3u16.min(area.height);
            let footer_h = if area.height > header_h { 1 } else { 0 };
            let rows = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(header_h),
                    Constraint::Min(0),
                    Constraint::Length(footer_h),
                ])
                .split(area);

            let header = rows[0];
            let body = rows[1];
            let footer = rows[2];

            let rail_w = match tier {
                LayoutTier::Wide => WIDE_RAIL_WIDTH,
                LayoutTier::Medium => MEDIUM_RAIL_WIDTH,
                LayoutTier::Compact => 0,
            }
            .min(body.width.saturating_sub(2));
            let gutter_w = if body.width > rail_w { 1 } else { 0 };

            let min_left = match tier {
                LayoutTier::Wide => 50u16.min(body.width.saturating_sub(rail_w + gutter_w)),
                LayoutTier::Medium => 40u16.min(body.width.saturating_sub(rail_w + gutter_w)),
                LayoutTier::Compact => 1,
            }
            .max(1);

            let cols = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Min(min_left),
                    Constraint::Length(gutter_w),
                    Constraint::Length(rail_w),
                ])
                .split(body);

            let left_col = cols[0];
            let gutter = cols[1];
            let modules_rail = cols[2];

            let (inspector, activity_log) = split_left_column(left_col, state);

            UiAreas {
                tier,
                root: area,
                header,
                compact_progress: None,
                inspector,
                activity_log,
                gutter: if gutter.width > 0 { Some(gutter) } else { None },
                modules_rail: if modules_rail.width > 0 {
                    Some(modules_rail)
                } else {
                    None
                },
                modules_overlay: None,
                footer,
            }
        }
        LayoutTier::Compact => {
            let header_h = 1u16.min(area.height);
            let prog_h = if area.height >= 4 { 1 } else { 0 };
            let footer_h = if area.height >= 3 { 1 } else { 0 };
            let rows = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(header_h),
                    Constraint::Length(prog_h),
                    Constraint::Min(0),
                    Constraint::Length(footer_h),
                ])
                .split(area);

            let header = rows[0];
            let compact_progress = if prog_h > 0 { Some(rows[1]) } else { None };
            let body = rows[2];
            let footer = rows[3];

            let (inspector, activity_log) = split_left_column(body, state);
            let modules_overlay = if state.show_compact_modules_overlay {
                Some(centered_overlay(area))
            } else {
                None
            };

            UiAreas {
                tier,
                root: area,
                header,
                compact_progress,
                inspector,
                activity_log,
                gutter: None,
                modules_rail: None,
                modules_overlay,
                footer,
            }
        }
    }
}

fn split_left_column(left: Rect, state: &AppState) -> (Rect, Rect) {
    if left.height == 0 {
        return (left, Rect::new(left.x, left.y, left.width, 0));
    }
    if left.height == 1 {
        return (left, Rect::new(left.x, left.bottom(), left.width, 0));
    }

    let insp_open = state.inspector_collapse.is_expanded();
    let act_open = state.activity_collapse.is_expanded();

    match (insp_open, act_open) {
        (true, false) => {
            let act_h = 1u16;
            let insp_h = left.height.saturating_sub(act_h);
            (
                Rect::new(left.x, left.y, left.width, insp_h),
                Rect::new(left.x, left.y + insp_h, left.width, act_h),
            )
        }
        (false, true) => {
            let insp_h = 1u16;
            let act_h = left.height.saturating_sub(insp_h);
            (
                Rect::new(left.x, left.y, left.width, insp_h),
                Rect::new(left.x, left.y + insp_h, left.width, act_h),
            )
        }
        (false, false) => (
            Rect::new(left.x, left.y, left.width, 1),
            Rect::new(left.x, left.y + 1, left.width, 1),
        ),
        (true, true) => {
            // Activity window gets ~55% of left height when expanded; Inspector gets ~45%.
            let act_h = ((u32::from(left.height) * 55 + 50) / 100) as u16;
            let min_insp = 3u16.min(left.height.saturating_sub(1));
            let act_h = act_h.min(left.height.saturating_sub(min_insp)).max(1);
            let insp_h = left.height.saturating_sub(act_h);
            (
                Rect::new(left.x, left.y, left.width, insp_h),
                Rect::new(left.x, left.y + insp_h, left.width, act_h),
            )
        }
    }
}

fn centered_overlay(area: Rect) -> Rect {
    let max_w = area.width.saturating_sub(2).max(1);
    let max_h = area.height.saturating_sub(2).max(1);
    let w = 34u16.min(max_w);
    let h = 18u16.min(max_h);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}
