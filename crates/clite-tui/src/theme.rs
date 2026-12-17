//! The palette.
//!
//! A calm, warm terminal look: an amber/ochre accent, muted terracotta for errors, sage green
//! for success, soft sand and greys for secondary text, and the terminal's own foreground and
//! background for the body text, so the transcript reads well in light and dark terminals.
//! No blue/purple gradients and no stock "AI" palette.
//!
//! Colours are 24-bit where the terminal says it can show them (`COLORTERM`), else the nearest
//! xterm-256 entry. A light background (`COLORFGBG`, or `CLITE_TUI_THEME=light`) gets darker
//! variants so the accent keeps its contrast. `NO_COLOR` (or `TERM=dumb`) drops every colour;
//! only bold, italic, underline and reverse remain, so selection and emphasis still show.

use ratatui::style::{Color, Modifier, Style};

/// Semantic roles; every style the UI paints comes from one of these.
#[derive(Debug, Clone)]
pub struct Theme {
    pub color: bool,
    /// The accent: prompt mark, headings, borders of the active card, the spinner.
    pub accent: Style,
    /// A quieter accent for borders and rules.
    pub accent_dim: Style,
    /// Body text: the terminal's own foreground.
    pub text: Style,
    /// Secondary text: hints, durations, the status bar's labels.
    pub muted: Style,
    /// Even quieter than muted: reasoning, separators.
    pub faint: Style,
    pub success: Style,
    pub warning: Style,
    pub error: Style,
    /// The user's own lines in the transcript.
    pub user: Style,
    /// The frame around each of the user's messages.
    pub frame_user: Style,
    /// The frame around each of the agent's replies, in a second colour so the two read apart.
    pub frame_agent: Style,
    pub heading: Style,
    pub strong: Style,
    pub emphasis: Style,
    pub inline_code: Style,
    pub link: Style,
    pub quote: Style,
    pub list_marker: Style,
    pub code_text: Style,
    pub code_keyword: Style,
    pub code_string: Style,
    pub code_comment: Style,
    pub code_number: Style,
    pub code_bar: Style,
    pub diff_add: Style,
    pub diff_del: Style,
    pub diff_hunk: Style,
    /// The selected row of a menu or the chosen answer of a card.
    pub selected: Style,
    pub reasoning: Style,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Depth {
    TrueColor,
    Ansi256,
}

/// One colour in both depths.
#[derive(Clone, Copy)]
struct Swatch {
    rgb: (u8, u8, u8),
    idx: u8,
}

impl Swatch {
    fn color(self, depth: Depth) -> Color {
        match depth {
            Depth::TrueColor => Color::Rgb(self.rgb.0, self.rgb.1, self.rgb.2),
            Depth::Ansi256 => Color::Indexed(self.idx),
        }
    }
}

struct Palette {
    accent: Swatch,
    accent_dim: Swatch,
    muted: Swatch,
    faint: Swatch,
    sage: Swatch,
    ochre: Swatch,
    terracotta: Swatch,
    sand: Swatch,
    clay: Swatch,
    selected_bg: Swatch,
}

const DARK: Palette = Palette {
    accent: Swatch { rgb: (214, 163, 84), idx: 179 },
    accent_dim: Swatch { rgb: (138, 118, 90), idx: 101 },
    muted: Swatch { rgb: (156, 148, 137), idx: 246 },
    faint: Swatch { rgb: (112, 106, 99), idx: 242 },
    sage: Swatch { rgb: (143, 174, 126), idx: 108 },
    ochre: Swatch { rgb: (201, 162, 39), idx: 178 },
    terracotta: Swatch { rgb: (204, 108, 82), idx: 167 },
    sand: Swatch { rgb: (205, 184, 145), idx: 180 },
    clay: Swatch { rgb: (196, 140, 104), idx: 173 },
    selected_bg: Swatch { rgb: (64, 56, 46), idx: 237 },
};

const LIGHT: Palette = Palette {
    accent: Swatch { rgb: (150, 98, 22), idx: 136 },
    accent_dim: Swatch { rgb: (150, 132, 108), idx: 138 },
    muted: Swatch { rgb: (110, 104, 96), idx: 242 },
    faint: Swatch { rgb: (140, 134, 126), idx: 245 },
    sage: Swatch { rgb: (74, 118, 60), idx: 65 },
    ochre: Swatch { rgb: (150, 112, 0), idx: 136 },
    terracotta: Swatch { rgb: (168, 66, 44), idx: 131 },
    sand: Swatch { rgb: (128, 96, 52), idx: 94 },
    clay: Swatch { rgb: (150, 90, 56), idx: 130 },
    selected_bg: Swatch { rgb: (236, 226, 208), idx: 254 },
};

/// What the environment says about colour, read once.
#[derive(Debug, Clone, Default)]
pub struct ColorEnv {
    pub no_color: bool,
    pub term: Option<String>,
    pub colorterm: Option<String>,
    pub colorfgbg: Option<String>,
    pub theme: Option<String>,
}

impl ColorEnv {
    pub fn from_process() -> Self {
        ColorEnv {
            no_color: std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()),
            term: std::env::var("TERM").ok(),
            colorterm: std::env::var("COLORTERM").ok(),
            colorfgbg: std::env::var("COLORFGBG").ok(),
            theme: std::env::var("CLITE_TUI_THEME").ok(),
        }
    }

    pub fn color_enabled(&self) -> bool {
        !self.no_color && self.term.as_deref() != Some("dumb")
    }

    fn depth(&self) -> Depth {
        match self.colorterm.as_deref().map(str::to_ascii_lowercase).as_deref() {
            Some("truecolor") | Some("24bit") => Depth::TrueColor,
            _ => Depth::Ansi256,
        }
    }

    /// True when the terminal's background is light.
    pub fn light_background(&self) -> bool {
        if let Some(t) = &self.theme {
            return t.eq_ignore_ascii_case("light");
        }
        // COLORFGBG="fg;bg" (rxvt, Konsole and others): bg 7 or 9..15 is light.
        if let Some(v) = &self.colorfgbg
            && let Some(bg) = v.rsplit(';').next().and_then(|b| b.parse::<u8>().ok())
        {
            return bg == 7 || bg >= 9;
        }
        false
    }
}

impl Theme {
    pub fn from_env(env: &ColorEnv) -> Self {
        if !env.color_enabled() {
            return Theme::plain();
        }
        let p = if env.light_background() { &LIGHT } else { &DARK };
        Theme::with_palette(p, env.depth())
    }

    /// Colours for tests and the default terminal.
    pub fn default_dark() -> Self {
        Theme::with_palette(&DARK, Depth::TrueColor)
    }

    fn with_palette(p: &Palette, d: Depth) -> Self {
        let fg = |s: Swatch| Style::default().fg(s.color(d));
        Theme {
            color: true,
            accent: fg(p.accent),
            accent_dim: fg(p.accent_dim),
            text: Style::default(),
            muted: fg(p.muted),
            faint: fg(p.faint),
            success: fg(p.sage),
            warning: fg(p.ochre),
            error: fg(p.terracotta),
            user: Style::default().add_modifier(Modifier::BOLD),
            frame_user: fg(p.accent),
            frame_agent: fg(p.sage),
            heading: fg(p.accent).add_modifier(Modifier::BOLD),
            strong: Style::default().add_modifier(Modifier::BOLD),
            emphasis: Style::default().add_modifier(Modifier::ITALIC),
            inline_code: fg(p.sand),
            link: fg(p.sage).add_modifier(Modifier::UNDERLINED),
            quote: fg(p.muted).add_modifier(Modifier::ITALIC),
            list_marker: fg(p.accent),
            code_text: fg(p.sand),
            code_keyword: fg(p.accent),
            code_string: fg(p.sage),
            code_comment: fg(p.faint).add_modifier(Modifier::ITALIC),
            code_number: fg(p.clay),
            code_bar: fg(p.accent_dim),
            diff_add: fg(p.sage),
            diff_del: fg(p.terracotta),
            diff_hunk: fg(p.accent_dim),
            selected: Style::default()
                .fg(p.accent.color(d))
                .bg(p.selected_bg.color(d))
                .add_modifier(Modifier::BOLD),
            reasoning: fg(p.faint).add_modifier(Modifier::ITALIC),
        }
    }

    /// No colour at all (NO_COLOR, TERM=dumb): emphasis through modifiers only.
    pub fn plain() -> Self {
        let none = Style::default();
        let bold = none.add_modifier(Modifier::BOLD);
        let italic = none.add_modifier(Modifier::ITALIC);
        Theme {
            color: false,
            accent: none,
            accent_dim: none,
            text: none,
            muted: none,
            faint: none,
            success: none,
            warning: none,
            error: bold,
            user: bold,
            // No colour: the user's frame is drawn bold so the two still differ.
            frame_user: bold,
            frame_agent: none,
            heading: bold,
            strong: bold,
            emphasis: italic,
            inline_code: none,
            link: none.add_modifier(Modifier::UNDERLINED),
            quote: italic,
            list_marker: none,
            code_text: none,
            code_keyword: none,
            code_string: none,
            code_comment: none,
            code_number: none,
            code_bar: none,
            diff_add: none,
            diff_del: none,
            diff_hunk: none,
            selected: none.add_modifier(Modifier::REVERSED),
            reasoning: italic,
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Theme::default_dark()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_color_drops_every_colour() {
        let env = ColorEnv { no_color: true, ..Default::default() };
        let t = Theme::from_env(&env);
        assert!(!t.color);
        assert_eq!(t.accent.fg, None);
        assert_eq!(t.error.fg, None);
        assert!(t.selected.add_modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn dumb_terminal_is_plain() {
        let env = ColorEnv { term: Some("dumb".into()), ..Default::default() };
        assert!(!Theme::from_env(&env).color);
    }

    #[test]
    fn truecolor_and_256() {
        let tc = ColorEnv { colorterm: Some("truecolor".into()), ..Default::default() };
        assert!(matches!(Theme::from_env(&tc).accent.fg, Some(Color::Rgb(..))));
        let c256 = ColorEnv::default();
        assert!(matches!(Theme::from_env(&c256).accent.fg, Some(Color::Indexed(179))));
    }

    #[test]
    fn light_background_detection() {
        let env = ColorEnv { colorfgbg: Some("0;15".into()), ..Default::default() };
        assert!(env.light_background());
        assert!(matches!(Theme::from_env(&env).accent.fg, Some(Color::Indexed(136))));
        let dark = ColorEnv { colorfgbg: Some("15;0".into()), ..Default::default() };
        assert!(!dark.light_background());
    }

    #[test]
    fn no_blue_or_purple_in_the_palette() {
        for p in [&DARK, &LIGHT] {
            for s in [p.accent, p.accent_dim, p.muted, p.faint, p.sage, p.ochre, p.terracotta, p.sand, p.clay]
            {
                let (r, g, b) = s.rgb;
                // Blue must never dominate: the palette is warm.
                assert!(b <= r.max(g), "{:?} leans blue", s.rgb);
            }
        }
    }
}
