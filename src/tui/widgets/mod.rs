pub mod activity_log;
pub mod footer;
pub mod header;
pub mod inspector;
pub mod modules_rail;

use std::time::Duration;

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use ratatui::Frame;

use crate::tui::theme::Theme;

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
