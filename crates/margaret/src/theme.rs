//! Colour themes for the TUI.
//!
//! A [`Theme`] is a flat palette of semantic colours; the [`view`](crate::view)
//! and [`md`](crate::md) modules read from it instead of hard-coding colours, so
//! switching themes (via `/theme`, see [`update`](crate::update)) re-skins the
//! whole UI. The palettes are Catppuccin Latte (light) and Mocha (dark),
//! selected by [`margaret_config::ThemeKind`]. Light is the default.

use margaret_config::ThemeKind;
use ratatui::style::Color;

/// A resolved colour palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    /// Which palette this is (for display and persistence).
    pub kind: ThemeKind,
    /// Window background.
    pub bg: Color,
    /// Default foreground text.
    pub fg: Color,
    /// Dimmed text: logs, separators, code-fence language tags, rules.
    pub fg_dim: Color,
    /// Idle border colour.
    pub border: Color,
    /// Focused/attention border (e.g. the approval prompt).
    pub border_focus: Color,
    /// The `you` (user) label.
    pub user: Color,
    /// The `mg` (assistant) label.
    pub assistant: Color,
    /// Markdown headings.
    pub heading: Color,
    /// Markdown links.
    pub link: Color,
    /// Code foreground (inline + fenced).
    pub code_fg: Color,
    /// Code background band (inline + fenced).
    pub code_bg: Color,
    /// Tool-activity blocks.
    pub tool: Color,
    /// Background of the currently selected message (retry selection).
    pub selection_bg: Color,
    /// "Ready"/success accents.
    pub status_ok: Color,
    /// "Working…" accent.
    pub status_running: Color,
    /// Errors (failed tool results, etc.).
    pub status_error: Color,
}

impl Theme {
    /// The palette for a [`ThemeKind`].
    pub const fn for_kind(kind: ThemeKind) -> Self {
        match kind {
            ThemeKind::Light => LIGHT,
            ThemeKind::Dark => DARK,
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        LIGHT
    }
}

const fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::Rgb(r, g, b)
}

/// Catppuccin Latte.
const LIGHT: Theme = Theme {
    kind: ThemeKind::Light,
    bg: rgb(0xEF, 0xF1, 0xF5),
    fg: rgb(0x4C, 0x4F, 0x69),
    fg_dim: rgb(0x6C, 0x6F, 0x85),
    border: rgb(0xBC, 0xC0, 0xCC),
    border_focus: rgb(0x1E, 0x66, 0xF5),
    user: rgb(0x04, 0xA5, 0xE5),
    assistant: rgb(0x40, 0xA0, 0x2B),
    heading: rgb(0x88, 0x39, 0xEF),
    link: rgb(0x1E, 0x66, 0xF5),
    code_fg: rgb(0x4C, 0x4F, 0x69),
    code_bg: rgb(0xCC, 0xD0, 0xDA),
    tool: rgb(0x6C, 0x6F, 0x85),
    selection_bg: rgb(0xAC, 0xB0, 0xBE),
    status_ok: rgb(0x40, 0xA0, 0x2B),
    status_running: rgb(0xDF, 0x8E, 0x1D),
    status_error: rgb(0xD2, 0x0F, 0x39),
};

/// Catppuccin Mocha.
const DARK: Theme = Theme {
    kind: ThemeKind::Dark,
    bg: rgb(0x1E, 0x1E, 0x2E),
    fg: rgb(0xCD, 0xD6, 0xF4),
    fg_dim: rgb(0x9A, 0xA0, 0xB6),
    border: rgb(0x45, 0x47, 0x5A),
    border_focus: rgb(0x89, 0xB4, 0xFA),
    user: rgb(0x89, 0xDC, 0xEB),
    assistant: rgb(0xA6, 0xE3, 0xA1),
    heading: rgb(0xCB, 0xA6, 0xF7),
    link: rgb(0x89, 0xB4, 0xFA),
    code_fg: rgb(0xCD, 0xD6, 0xF4),
    code_bg: rgb(0x31, 0x32, 0x44),
    tool: rgb(0x9A, 0xA0, 0xB6),
    selection_bg: rgb(0x58, 0x5B, 0x70),
    status_ok: rgb(0xA6, 0xE3, 0xA1),
    status_running: rgb(0xF9, 0xE2, 0xAF),
    status_error: rgb(0xF3, 0x8B, 0xA8),
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_light_and_for_kind_maps() {
        assert_eq!(Theme::default().kind, ThemeKind::Light);
        assert_eq!(Theme::for_kind(ThemeKind::Light).bg, LIGHT.bg);
        assert_eq!(Theme::for_kind(ThemeKind::Dark).bg, DARK.bg);
        assert_ne!(LIGHT.bg, DARK.bg);
    }
}
