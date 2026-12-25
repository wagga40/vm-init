pub mod activity_log;
pub mod footer;
pub mod header;
pub mod inspector;
pub mod modules_rail;

use std::time::Duration;

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::Frame;

use crate::events::NoteKind;
use crate::tui::hit_map::HitTarget;
use crate::tui::state::{AppState, FinishOutcome, ModuleVisualStatus};
use crate::tui::theme::{Theme, ThemeId};

const BRAILLE_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn braille_spinner(anim_frame: u64) -> &'static str {
    BRAILLE_FRAMES[(anim_frame as usize / 2) % BRAILLE_FRAMES.len()]
}

pub fn format_mm_ss(duration: Duration) -> String {
    let total_secs = duration.as_secs();
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins:02}:{secs:02}")
}

pub fn format_short_elapsed(ms: u64) -> String {
    let secs = ms / 1000;
    if secs == 0 {
        "<1s".to_string()
    } else if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{}s", secs / 60, secs % 60)
    }
}

pub fn format_rate_and_eta(bytes_per_sec: Option<u64>, eta_seconds: Option<u64>) -> String {
    let mut parts = Vec::new();
    if let Some(bps) = bytes_per_sec {
        if bps >= 1024 * 1024 {
            let mib = bps as f64 / (1024.0 * 1024.0);
            parts.push(format!("{mib:.1} MiB/s"));
        } else if bps >= 1024 {
            let kib = bps as f64 / 1024.0;
            parts.push(format!("{kib:.0} KiB/s"));
        } else if bps > 0 {
            parts.push(format!("{bps} B/s"));
        }
    }
    if let Some(eta) = eta_seconds {
        if eta >= 60 {
            parts.push(format!("ETA {}m{}s", eta / 60, eta % 60));
        } else {
            parts.push(format!("ETA {eta}s"));
        }
    }
    parts.join(" · ")
}

/// UTF-8 safe right-truncation with `…` when text exceeds `max_chars`.
pub fn truncate_right(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

/// UTF-8 safe left-truncation (useful for keeping log file basename visible).
pub fn truncate_left(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let skip = count - (max_chars - 1);
    let tail: String = text.chars().skip(skip).collect();
    format!("…{tail}")
}

/// Build styled shimmer progress bar spans (determinate or animated indeterminate pulse).
pub fn shimmer_bar_spans(
    width: usize,
    percent: Option<u8>,
    anim_frame: u64,
    base_color: Color,
    highlight_color: Color,
    theme: &Theme,
) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let mut spans = Vec::with_capacity(width);
    match percent {
        Some(pct) => {
            let pct_clamped = pct.min(100) as usize;
            let filled = (width * pct_clamped + 50) / 100;
            let shimmer_pos = if filled > 0 {
                (anim_frame as usize) % (filled + 8)
            } else {
                0
            };
            for i in 0..width {
                if i < filled {
                    let dist = i.abs_diff(shimmer_pos);
                    let intensity = match dist {
                        0 => 1.0,
                        1 => 0.72,
                        2 => 0.42,
                        3 => 0.18,
                        _ => 0.0,
                    };
                    let fg = theme.shimmer_color(base_color, highlight_color, intensity);
                    let style = if theme.is_no_color {
                        Style::default().add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(fg)
                    };
                    spans.push(Span::styled("█", style));
                } else {
                    let style = if theme.is_no_color {
                        Style::default().add_modifier(Modifier::DIM)
                    } else {
                        Style::default().fg(theme.border)
                    };
                    spans.push(Span::styled("░", style));
                }
            }
        }
        None => {
            let pulse_len = (width / 4).clamp(3, 10);
            let cycle = width + pulse_len;
            let head = (anim_frame as usize) % cycle.max(1);
            for i in 0..width {
                let in_pulse = i + pulse_len >= head && i <= head;
                if in_pulse {
                    let center = head.saturating_sub(pulse_len / 2);
                    let dist = i.abs_diff(center) as f32;
                    let half = (pulse_len as f32 / 2.0).max(1.0);
                    let intensity = (1.0 - dist / half).clamp(0.15, 1.0);
                    let fg = theme.shimmer_color(base_color, highlight_color, intensity);
                    let ch = if intensity > 0.6 { "█" } else { "▓" };
                    let style = if theme.is_no_color {
                        Style::default().add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(fg)
                    };
                    spans.push(Span::styled(ch, style));
                } else {
                    let style = if theme.is_no_color {
                        Style::default().add_modifier(Modifier::DIM)
                    } else {
                        Style::default().fg(theme.border)
                    };
                    spans.push(Span::styled("░", style));
                }
            }
        }
    }
    spans
}

/// Sub-classification of [`FinishOutcome::Attention`] shared across header and banner widgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishAttentionKind {
    Drift(usize),
    Action,
    Warn,
}

/// Classify why a finished run requires attention so header pill and banner stay in sync.
pub fn classify_finish_attention(state: &AppState) -> FinishAttentionKind {
    let unacked_drifts = state.unacknowledged_drift_count();
    if unacked_drifts > 0 {
        return FinishAttentionKind::Drift(unacked_drifts);
    }
    let has_action = state.firewall_countdown.is_some()
        || state
            .modules
            .iter()
            .any(|m| m.status == ModuleVisualStatus::NeedsAction)
        || state.notes.iter().any(|n| n.kind == NoteKind::Action);
    if has_action {
        FinishAttentionKind::Action
    } else {
        FinishAttentionKind::Warn
    }
}

/// Return the semantic theme color for a finished run outcome.
pub fn outcome_color(outcome: FinishOutcome, theme: &Theme) -> Color {
    match outcome {
        FinishOutcome::Success => theme.ok,
        FinishOutcome::Attention => theme.warn,
        FinishOutcome::Failed => theme.err,
    }
}

/// Return the finish icon glyph, stepping through final spinner frames for `progress < 0.20`
/// before settling on `✔` / `▲` / `✘`.
pub fn finish_glyph(
    outcome: FinishOutcome,
    sweep_progress: Option<f32>,
    anim_frame: u64,
) -> &'static str {
    const SETTLE_FRAMES: [&str; 3] = ["⠹", "⠼", "⠦"];
    if let Some(p) = sweep_progress {
        if p < 0.20 {
            let _ = anim_frame;
            let idx = ((p.max(0.0) / 0.20) * SETTLE_FRAMES.len() as f32).floor() as usize;
            return SETTLE_FRAMES[idx.min(SETTLE_FRAMES.len() - 1)];
        }
    }
    match outcome {
        FinishOutcome::Success => "✔",
        FinishOutcome::Attention => "▲",
        FinishOutcome::Failed => "✘",
    }
}

/// Build completion progress bar spans with an optional one-shot 5-cell left-to-right sweep
/// wave for `sweep_progress` in `0.0..0.80`, settling cleanly to solid `outcome_color`.
pub fn finish_bar_spans(
    width: usize,
    percent: u8,
    outcome_color: Color,
    sweep_progress: Option<f32>,
    theme: &Theme,
) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let pct_clamped = percent.min(100) as usize;
    let filled = (width * pct_clamped + 50) / 100;
    let wave_center = sweep_progress
        .filter(|p| (0.0..0.80).contains(p) && filled > 0)
        .map(|p| {
            let t = (p / 0.80).clamp(0.0, 1.0);
            (t * (filled as f32 + 4.0) - 2.0).round() as isize
        });

    let mut spans = Vec::with_capacity(width);
    for i in 0..width {
        if i < filled {
            if let Some(center) = wave_center {
                let dist = (i as isize - center).unsigned_abs();
                if dist <= 2 {
                    if theme.is_no_color {
                        spans.push(Span::styled(
                            "▓",
                            Style::default().add_modifier(Modifier::REVERSED),
                        ));
                    } else if theme.id == ThemeId::Ansi16 {
                        spans.push(Span::styled(
                            "█",
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD),
                        ));
                    } else {
                        let intensity = match dist {
                            0 => 1.0,
                            1 => 0.72,
                            _ => 0.42,
                        };
                        let fg = theme.shimmer_color(outcome_color, theme.fg, intensity);
                        spans.push(Span::styled("█", Style::default().fg(fg)));
                    }
                    continue;
                }
            }
            let style = if theme.is_no_color {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(outcome_color)
            };
            spans.push(Span::styled("█", style));
        } else {
            let style = if theme.is_no_color {
                Style::default().add_modifier(Modifier::DIM)
            } else {
                Style::default().fg(theme.border)
            };
            spans.push(Span::styled("░", style));
        }
    }
    spans
}

/// Interactive chip description used by [`layout_chip_lines`] to wrap chips cleanly and
/// emit exact screen hit rectangles.
#[derive(Debug, Clone)]
pub struct ChipSpec {
    pub label: String,
    pub style: Style,
    pub gap_after: usize,
    pub hit: Option<HitTarget>,
}

/// Wrap whole chips across lines within `width` cells, returning rendered `Line`s and
/// exact `(Rect, HitTarget)` screen rectangles relative to `(origin_x, start_y)`.
pub fn layout_chip_lines(
    prefix: Option<(String, Style)>,
    chips: Vec<ChipSpec>,
    width: usize,
    start_y: u16,
    origin_x: u16,
) -> (Vec<Line<'static>>, Vec<(Rect, HitTarget)>) {
    if width == 0 {
        return (Vec::new(), Vec::new());
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut hits: Vec<(Rect, HitTarget)> = Vec::new();
    let mut current_spans: Vec<Span<'static>> = Vec::new();
    let mut row: usize = 0;
    let mut col: usize = 0;
    let mut pending_gap: usize = 0;

    if let Some((text, style)) = prefix {
        if !text.is_empty() {
            let wrapped = wrap_line_exact(Line::from(Span::styled(text, style)), width);
            let last_idx = wrapped.len().saturating_sub(1);
            for (idx, wline) in wrapped.into_iter().enumerate() {
                if idx < last_idx {
                    lines.push(wline);
                    row += 1;
                } else {
                    col = wline.spans.iter().map(|s| s.content.chars().count()).sum();
                    current_spans = wline.spans;
                }
            }
        }
    }

    for chip in chips {
        let chip_w = chip.label.chars().count();
        if chip_w == 0 {
            continue;
        }
        let needed = if col > 0 {
            pending_gap + chip_w
        } else {
            chip_w
        };
        if col > 0 && col + needed > width {
            lines.push(Line::from(std::mem::take(&mut current_spans)));
            row += 1;
            col = 0;
        }
        if col > 0 && pending_gap > 0 {
            current_spans.push(Span::raw(" ".repeat(pending_gap)));
            col += pending_gap;
        }

        if chip_w <= width {
            let y = start_y.saturating_add(row.min(u16::MAX as usize) as u16);
            let x = origin_x.saturating_add(col.min(u16::MAX as usize) as u16);
            if let Some(hit) = chip.hit {
                hits.push((Rect::new(x, y, chip_w as u16, 1), hit));
            }
            current_spans.push(Span::styled(chip.label, chip.style));
            col += chip_w;
        } else {
            let chars: Vec<char> = chip.label.chars().collect();
            let mut offset = 0;
            while offset < chars.len() {
                let take = (chars.len() - offset).min(width);
                let chunk: String = chars[offset..offset + take].iter().collect();
                let y = start_y.saturating_add(row.min(u16::MAX as usize) as u16);
                let x = origin_x.saturating_add(col.min(u16::MAX as usize) as u16);
                if let Some(ref hit) = chip.hit {
                    hits.push((Rect::new(x, y, take as u16, 1), hit.clone()));
                }
                current_spans.push(Span::styled(chunk, chip.style));
                col += take;
                offset += take;
                if offset < chars.len() {
                    lines.push(Line::from(std::mem::take(&mut current_spans)));
                    row += 1;
                    col = 0;
                }
            }
        }
        pending_gap = chip.gap_after;
    }

    if !current_spans.is_empty() {
        lines.push(Line::from(current_spans));
    }

    (lines, hits)
}

/// Word-wrap a styled `Line` cleanly so every emitted `Line` has character display width
/// `<= width`, keeping span styles intact and splitting overlong words character-by-character.
pub fn wrap_line_exact(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    if width == 0 {
        return vec![Line::default()];
    }
    let total_chars: usize = line.spans.iter().map(|s| s.content.chars().count()).sum();
    let has_newline = line.spans.iter().any(|s| s.content.contains('\n'));
    if !has_newline && total_chars <= width {
        return vec![line];
    }

    let base_style = line.style;
    let alignment = line.alignment;
    let make_line = |spans: Vec<Span<'static>>| -> Line<'static> {
        let mut out = Line::from(spans).style(base_style);
        if let Some(align) = alignment {
            out = out.alignment(align);
        }
        out
    };
    let push_styled = |target: &mut Vec<Span<'static>>, ch: char, style: Style| {
        if let Some(last) = target.last_mut() {
            if last.style == style {
                last.content.to_mut().push(ch);
                return;
            }
        }
        target.push(Span::styled(ch.to_string(), style));
    };
    let push_segment = |target: &mut Vec<Span<'static>>, seg: &[(char, Style)]| {
        for &(ch, style) in seg {
            push_styled(target, ch, style);
        }
    };

    let mut out: Vec<Line<'static>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut col: usize = 0;
    let mut has_emitted_word = false;

    let mut word: Vec<(char, Style)> = Vec::new();
    let mut pending_ws: Vec<(char, Style)> = Vec::new();

    let flush_word = |out: &mut Vec<Line<'static>>,
                      current: &mut Vec<Span<'static>>,
                      col: &mut usize,
                      has_emitted_word: &mut bool,
                      pending_ws: &mut Vec<(char, Style)>,
                      word: &mut Vec<(char, Style)>| {
        if word.is_empty() {
            return;
        }
        let ws_w = pending_ws.len();
        let word_w = word.len();

        if *col > 0 && *col + ws_w + word_w > width {
            out.push(make_line(std::mem::take(current)));
            *col = 0;
            pending_ws.clear();
        } else if !pending_ws.is_empty() {
            push_segment(current, pending_ws);
            *col += ws_w;
            pending_ws.clear();
        }

        if *col + word_w <= width {
            push_segment(current, word);
            *col += word_w;
        } else {
            for &(ch, style) in word.iter() {
                if *col == width {
                    out.push(make_line(std::mem::take(current)));
                    *col = 0;
                }
                push_styled(current, ch, style);
                *col += 1;
            }
        }
        word.clear();
        *has_emitted_word = true;
    };

    for span in line.spans {
        let style = span.style;
        for ch in span.content.chars() {
            if ch == '\n' {
                flush_word(
                    &mut out,
                    &mut current,
                    &mut col,
                    &mut has_emitted_word,
                    &mut pending_ws,
                    &mut word,
                );
                pending_ws.clear();
                out.push(make_line(std::mem::take(&mut current)));
                col = 0;
                has_emitted_word = false;
            } else if ch.is_whitespace() {
                if !word.is_empty() {
                    flush_word(
                        &mut out,
                        &mut current,
                        &mut col,
                        &mut has_emitted_word,
                        &mut pending_ws,
                        &mut word,
                    );
                }
                if !has_emitted_word {
                    if col == width {
                        out.push(make_line(std::mem::take(&mut current)));
                        col = 0;
                    }
                    push_styled(&mut current, ch, style);
                    col += 1;
                } else {
                    pending_ws.push((ch, style));
                }
            } else {
                word.push((ch, style));
            }
        }
    }

    flush_word(
        &mut out,
        &mut current,
        &mut col,
        &mut has_emitted_word,
        &mut pending_ws,
        &mut word,
    );
    if !current.is_empty() || out.is_empty() {
        out.push(make_line(current));
    }

    out
}

/// Fill a rectangle cleanly with a background style to eliminate border/glyph bleed.
pub fn fill_rect_bg(frame: &mut Frame<'_>, area: Rect, style: Style) {
    let buf = frame.buffer_mut();
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(" ");
                cell.set_style(style);
            }
        }
    }
}
