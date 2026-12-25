use ratatui::style::{Color, Modifier, Style};

use crate::cli::ThemeChoice;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeId {
    MidnightCobalt,
    CatppuccinMocha,
    NordicSlate,
    Ansi16,
    NoColor,
}

impl ThemeId {
    pub fn label(self) -> &'static str {
        match self {
            ThemeId::MidnightCobalt => "midnight",
            ThemeId::CatppuccinMocha => "catppuccin",
            ThemeId::NordicSlate => "nord",
            ThemeId::Ansi16 => "ansi",
            ThemeId::NoColor => "no-color",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub id: ThemeId,
    pub bg: Color,
    pub surface: Color,
    pub log_bg: Color,
    pub fg: Color,
    pub dim: Color,
    pub border: Color,
    pub accent: Color,
    pub accent2: Color,
    pub ok: Color,
    pub warn: Color,
    pub err: Color,
    pub is_no_color: bool,
}

impl Default for Theme {
    fn default() -> Self {
        Self::midnight_cobalt()
    }
}

impl Theme {
    pub const fn midnight_cobalt() -> Self {
        Self {
            id: ThemeId::MidnightCobalt,
            bg: Color::Rgb(0x0d, 0x11, 0x17),
            surface: Color::Rgb(0x11, 0x16, 0x1d),
            log_bg: Color::Rgb(0x09, 0x0d, 0x12),
            fg: Color::Rgb(0xe6, 0xed, 0xf3),
            dim: Color::Rgb(0x7d, 0x85, 0x90),
            border: Color::Rgb(0x30, 0x36, 0x3d),
            accent: Color::Rgb(0x58, 0xa6, 0xff),
            accent2: Color::Rgb(0x56, 0xd4, 0xdd),
            ok: Color::Rgb(0x3f, 0xb9, 0x50),
            warn: Color::Rgb(0xe3, 0xb3, 0x41),
            err: Color::Rgb(0xf8, 0x51, 0x49),
            is_no_color: false,
        }
    }

    pub const fn catppuccin_mocha() -> Self {
        Self {
            id: ThemeId::CatppuccinMocha,
            bg: Color::Rgb(0x1e, 0x1e, 0x2e),
            surface: Color::Rgb(0x18, 0x18, 0x25),
            log_bg: Color::Rgb(0x11, 0x11, 0x1b),
            fg: Color::Rgb(0xcd, 0xd6, 0xf4),
            dim: Color::Rgb(0x7f, 0x84, 0x9c),
            border: Color::Rgb(0x45, 0x47, 0x5a),
            accent: Color::Rgb(0xcb, 0xa6, 0xf7),
            accent2: Color::Rgb(0x89, 0xdc, 0xeb),
            ok: Color::Rgb(0xa6, 0xe3, 0xa1),
            warn: Color::Rgb(0xf9, 0xe2, 0xaf),
            err: Color::Rgb(0xf3, 0x8b, 0xa8),
            is_no_color: false,
        }
    }

    pub const fn nordic_slate() -> Self {
        Self {
            id: ThemeId::NordicSlate,
            bg: Color::Rgb(0x24, 0x29, 0x33),
            surface: Color::Rgb(0x2e, 0x34, 0x40),
            log_bg: Color::Rgb(0x1f, 0x24, 0x2d),
            fg: Color::Rgb(0xec, 0xef, 0xf4),
            dim: Color::Rgb(0x81, 0x90, 0xa5),
            border: Color::Rgb(0x43, 0x4c, 0x5e),
            accent: Color::Rgb(0x88, 0xc0, 0xd0),
            accent2: Color::Rgb(0x8f, 0xbc, 0xbb),
            ok: Color::Rgb(0xa3, 0xbe, 0x8c),
            warn: Color::Rgb(0xeb, 0xcb, 0x8b),
            err: Color::Rgb(0xbf, 0x61, 0x6a),
            is_no_color: false,
        }
    }

    pub const fn ansi16() -> Self {
        Self {
            id: ThemeId::Ansi16,
            bg: Color::Reset,
            surface: Color::Reset,
            log_bg: Color::Reset,
            fg: Color::White,
            dim: Color::DarkGray,
            border: Color::DarkGray,
            accent: Color::Blue,
            accent2: Color::Cyan,
            ok: Color::Green,
            warn: Color::Yellow,
            err: Color::Red,
            is_no_color: false,
        }
    }

    pub const fn no_color() -> Self {
        Self {
            id: ThemeId::NoColor,
            bg: Color::Reset,
            surface: Color::Reset,
            log_bg: Color::Reset,
            fg: Color::Reset,
            dim: Color::Reset,
            border: Color::Reset,
            accent: Color::Reset,
            accent2: Color::Reset,
            ok: Color::Reset,
            warn: Color::Reset,
            err: Color::Reset,
            is_no_color: true,
        }
    }

    /// Resolve a TUI theme with automatic degradation from truecolor -> ANSI-16 -> NoColor.
    pub fn resolve(
        preferred: Option<ThemeChoice>,
        colorterm: Option<&str>,
        no_color: bool,
    ) -> Self {
        if no_color {
            return Self::no_color();
        }
        let choice = preferred.unwrap_or(ThemeChoice::Midnight);
        if choice == ThemeChoice::Ansi {
            return Self::ansi16();
        }
        let has_truecolor = colorterm.is_some_and(|raw| {
            let lower = raw.to_ascii_lowercase();
            lower.contains("truecolor") || lower.contains("24bit")
        });
        if !has_truecolor {
            return Self::ansi16();
        }
        match choice {
            ThemeChoice::Midnight => Self::midnight_cobalt(),
            ThemeChoice::Catppuccin => Self::catppuccin_mocha(),
            ThemeChoice::Nord => Self::nordic_slate(),
            ThemeChoice::Ansi => Self::ansi16(),
        }
    }

    /// Resolve the active theme from process environment (`NO_COLOR`, `VM_INIT_NO_COLOR`,
    /// `VM_INIT_FORCE_COLOR`, `COLORTERM`, `TERM`).
    pub fn resolve_from_env(preferred: Option<ThemeChoice>) -> Self {
        let force_color = std::env::var_os("VM_INIT_FORCE_COLOR").is_some_and(|v| v == "1");
        let no_color = !force_color
            && (std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
                || std::env::var_os("VM_INIT_NO_COLOR").is_some_and(|v| v == "1"));
        let colorterm = std::env::var("COLORTERM").ok().or_else(|| {
            let term = std::env::var("TERM").ok()?;
            let lower = term.to_ascii_lowercase();
            if lower.contains("direct")
                || lower.contains("truecolor")
                || lower.contains("24bit")
                || matches!(
                    lower.as_str(),
                    "alacritty" | "kitty" | "xterm-kitty" | "xterm-ghostty" | "wezterm"
                )
            {
                Some("truecolor".to_string())
            } else {
                None
            }
        });
        Self::resolve(preferred, colorterm.as_deref(), no_color)
    }

    pub fn bg_style(&self) -> Style {
        if self.is_no_color {
            Style::default()
        } else {
            Style::default().bg(self.bg).fg(self.fg)
        }
    }

    pub fn surface_style(&self) -> Style {
        if self.is_no_color {
            Style::default()
        } else {
            Style::default().bg(self.surface).fg(self.fg)
        }
    }

    pub fn log_style(&self) -> Style {
        if self.is_no_color {
            Style::default()
        } else {
            Style::default().bg(self.log_bg).fg(self.fg)
        }
    }

    pub fn text_style(&self) -> Style {
        if self.is_no_color {
            Style::default()
        } else {
            Style::default().fg(self.fg)
        }
    }

    pub fn dim_style(&self) -> Style {
        if self.is_no_color {
            Style::default().add_modifier(Modifier::DIM)
        } else {
            Style::default().fg(self.dim)
        }
    }

    pub fn accent_style(&self) -> Style {
        if self.is_no_color {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(self.accent)
        }
    }

    pub fn accent2_style(&self) -> Style {
        if self.is_no_color {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(self.accent2)
        }
    }

    pub fn ok_style(&self) -> Style {
        if self.is_no_color {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(self.ok)
        }
    }

    pub fn warn_style(&self) -> Style {
        if self.is_no_color {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(self.warn)
        }
    }

    pub fn err_style(&self) -> Style {
        if self.is_no_color {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(self.err)
        }
    }

    pub fn border_style(&self, focused: bool) -> Style {
        if self.is_no_color {
            if focused {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default().add_modifier(Modifier::DIM)
            }
        } else if focused {
            Style::default().fg(self.accent)
        } else {
            Style::default().fg(self.border)
        }
    }

    pub fn selected_row_style(&self) -> Style {
        if self.is_no_color {
            Style::default()
                .add_modifier(Modifier::REVERSED)
                .add_modifier(Modifier::BOLD)
        } else if self.id == ThemeId::Ansi16 {
            Style::default()
                .fg(self.accent2)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .bg(self.surface)
                .fg(self.fg)
                .add_modifier(Modifier::BOLD)
        }
    }

    pub fn pill_style(&self, color: Color) -> Style {
        if self.is_no_color {
            Style::default()
                .add_modifier(Modifier::REVERSED)
                .add_modifier(Modifier::BOLD)
        } else if self.id == ThemeId::Ansi16 {
            Style::default().fg(color).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .bg(color)
                .fg(self.bg)
                .add_modifier(Modifier::BOLD)
        }
    }

    pub fn key_pill_style(&self) -> Style {
        if self.is_no_color {
            Style::default().add_modifier(Modifier::BOLD)
        } else if self.id == ThemeId::Ansi16 {
            Style::default()
                .fg(self.accent2)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .bg(self.border)
                .fg(self.fg)
                .add_modifier(Modifier::BOLD)
        }
    }

    /// Blend two colors smoothly for progress bar shimmer effects; degrades cleanly on ANSI-16/NoColor.
    pub fn shimmer_color(&self, base: Color, highlight: Color, intensity: f32) -> Color {
        if self.is_no_color {
            return Color::Reset;
        }
        let t = intensity.clamp(0.0, 1.0);
        match (base, highlight) {
            (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) => {
                let blend = |a: u8, b: u8| -> u8 {
                    let v = f32::from(a) + (f32::from(b) - f32::from(a)) * t;
                    v.round().clamp(0.0, 255.0) as u8
                };
                Color::Rgb(blend(r1, r2), blend(g1, g2), blend(b1, b2))
            }
            _ => {
                if t > 0.55 {
                    highlight
                } else {
                    base
                }
            }
        }
    }
}
