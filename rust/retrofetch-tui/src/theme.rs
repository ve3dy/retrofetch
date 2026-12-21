//! "Archival Instrument" color token system, terminal color-tier detection,
//! and reusable Ratatui style/block builders for Retrofetch.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, BorderType, Borders};

/// Detected terminal color capability tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorTier {
    /// `NO_COLOR` is set: emit no color escapes, rely on glyphs and text modifiers.
    NoColor,
    /// Standard 16-color ANSI fallback.
    Ansi16,
    /// 256-color indexed palette (also forced on macOS `Apple_Terminal`).
    Indexed256,
    /// Full 24-bit RGB TrueColor (`COLORTERM=truecolor|24bit`).
    TrueColor,
}

impl ColorTier {
    /// Detect the color tier from the current process environment.
    #[must_use]
    pub fn detect() -> Self {
        let no_color = std::env::var("NO_COLOR").ok();
        let colorterm = std::env::var("COLORTERM").ok();
        let term_program = std::env::var("TERM_PROGRAM").ok();
        let term = std::env::var("TERM").ok();
        Self::from_env(
            no_color.as_deref(),
            colorterm.as_deref(),
            term_program.as_deref(),
            term.as_deref(),
        )
    }

    /// Deterministic color-tier selection from environment variable values.
    #[must_use]
    pub fn from_env(
        no_color: Option<&str>,
        colorterm: Option<&str>,
        term_program: Option<&str>,
        term: Option<&str>,
    ) -> Self {
        if no_color.is_some_and(|v| !v.is_empty()) {
            return Self::NoColor;
        }

        // macOS Terminal.app does not accurately support 24-bit TrueColor.
        if term_program.is_some_and(|tp| tp == "Apple_Terminal") {
            return Self::Indexed256;
        }

        if let Some(ct) = colorterm {
            let lower = ct.to_ascii_lowercase();
            if lower == "truecolor" || lower == "24bit" {
                return Self::TrueColor;
            }
        }

        if let Some(t) = term {
            let lower = t.to_ascii_lowercase();
            if lower.contains("-256color") || lower.contains("256color") {
                return Self::Indexed256;
            }
        }

        Self::Ansi16
    }
}

/// Semantic item/transfer status with non-color glyph and label pairings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StatusKind {
    Verified,
    Unverified,
    Failed,
    Queued,
    Downloading,
    Cancelled,
    Idle,
}

impl StatusKind {
    /// Distinct non-color symbol for this status.
    #[must_use]
    pub const fn glyph(self) -> &'static str {
        match self {
            Self::Verified => "✓",
            Self::Unverified => "~",
            Self::Failed => "✗",
            Self::Queued => "★",
            Self::Downloading => "↓",
            Self::Cancelled => "‖",
            Self::Idle => "·",
        }
    }

    /// Human-readable status label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Verified => "Verified",
            Self::Unverified => "Unverified",
            Self::Failed => "Failed",
            Self::Queued => "Queued",
            Self::Downloading => "Downloading",
            Self::Cancelled => "Cancelled",
            Self::Idle => "Idle",
        }
    }
}

/// Resolved "Archival Instrument" theme tokens for a specific [`ColorTier`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub tier: ColorTier,
    pub bg_canvas: Color,
    pub bg_rail: Color,
    pub bg_selection: Color,
    pub bg_modal: Color,
    pub border_subtle: Color,
    pub border_focus: Color,
    pub fg_primary: Color,
    pub fg_secondary: Color,
    pub fg_muted: Color,
    pub accent_primary: Color,
    pub accent_info: Color,
    pub status_verified: Color,
    pub status_unverified: Color,
    pub status_failed: Color,
    pub status_cancelled: Color,
}

impl Default for Theme {
    fn default() -> Self {
        Self::for_tier(ColorTier::TrueColor)
    }
}

impl Theme {
    /// Detect the terminal color tier and build the matching theme.
    #[must_use]
    pub fn detect() -> Self {
        Self::for_tier(ColorTier::detect())
    }

    /// Build the exact "Archival Instrument" palette for the given [`ColorTier`].
    #[must_use]
    pub const fn for_tier(tier: ColorTier) -> Self {
        match tier {
            ColorTier::TrueColor => Self {
                tier,
                bg_canvas: Color::Reset,
                bg_rail: Color::Rgb(20, 24, 31),
                bg_selection: Color::Rgb(36, 48, 68),
                bg_modal: Color::Rgb(24, 29, 38),
                border_subtle: Color::Rgb(47, 57, 74),
                border_focus: Color::Rgb(229, 169, 59),
                fg_primary: Color::Rgb(230, 237, 245),
                fg_secondary: Color::Rgb(147, 161, 181),
                fg_muted: Color::Rgb(92, 103, 122),
                accent_primary: Color::Rgb(229, 169, 59),
                accent_info: Color::Rgb(79, 168, 232),
                status_verified: Color::Rgb(76, 195, 138),
                status_unverified: Color::Rgb(224, 165, 70),
                status_failed: Color::Rgb(229, 107, 111),
                status_cancelled: Color::Rgb(139, 148, 166),
            },
            ColorTier::Indexed256 => Self {
                tier,
                bg_canvas: Color::Reset,
                bg_rail: Color::Indexed(234),
                bg_selection: Color::Indexed(237),
                bg_modal: Color::Indexed(235),
                border_subtle: Color::Indexed(238),
                border_focus: Color::Indexed(179),
                fg_primary: Color::Indexed(254),
                fg_secondary: Color::Indexed(247),
                fg_muted: Color::Indexed(241),
                accent_primary: Color::Indexed(179),
                accent_info: Color::Indexed(74),
                status_verified: Color::Indexed(78),
                status_unverified: Color::Indexed(179),
                status_failed: Color::Indexed(167),
                status_cancelled: Color::Indexed(245),
            },
            ColorTier::Ansi16 => Self {
                tier,
                bg_canvas: Color::Reset,
                bg_rail: Color::Reset,
                bg_selection: Color::DarkGray,
                bg_modal: Color::Black,
                border_subtle: Color::DarkGray,
                border_focus: Color::Yellow,
                fg_primary: Color::White,
                fg_secondary: Color::Gray,
                fg_muted: Color::DarkGray,
                accent_primary: Color::Yellow,
                accent_info: Color::Cyan,
                status_verified: Color::Green,
                status_unverified: Color::Yellow,
                status_failed: Color::Red,
                status_cancelled: Color::Gray,
            },
            ColorTier::NoColor => Self {
                tier,
                bg_canvas: Color::Reset,
                bg_rail: Color::Reset,
                bg_selection: Color::Reset,
                bg_modal: Color::Reset,
                border_subtle: Color::Reset,
                border_focus: Color::Reset,
                fg_primary: Color::Reset,
                fg_secondary: Color::Reset,
                fg_muted: Color::Reset,
                accent_primary: Color::Reset,
                accent_info: Color::Reset,
                status_verified: Color::Reset,
                status_unverified: Color::Reset,
                status_failed: Color::Reset,
                status_cancelled: Color::Reset,
            },
        }
    }

    /// Rounded, amber-accented block for the active focused pane.
    #[must_use]
    pub fn block_focused<'a>(&self, title: impl Into<Line<'a>>) -> Block<'a> {
        let title_style = if self.tier == ColorTier::NoColor {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(self.accent_primary)
                .add_modifier(Modifier::BOLD)
        };
        let border_style = if self.tier == ColorTier::NoColor {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(self.border_focus)
        };
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .title(title.into().style(title_style))
    }

    /// Plain, subtly bordered block for unfocused panes.
    #[must_use]
    pub fn block_unfocused<'a>(&self, title: impl Into<Line<'a>>) -> Block<'a> {
        let title_style = if self.tier == ColorTier::NoColor {
            Style::default().add_modifier(Modifier::DIM)
        } else {
            Style::default().fg(self.fg_secondary)
        };
        let border_style = if self.tier == ColorTier::NoColor {
            Style::default().add_modifier(Modifier::DIM)
        } else {
            Style::default().fg(self.border_subtle)
        };
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Plain)
            .border_style(border_style)
            .title(title.into().style(title_style))
    }

    /// Elevated rounded block for centered modal overlays.
    #[must_use]
    pub fn modal_block<'a>(&self, title: impl Into<Line<'a>>) -> Block<'a> {
        let base_style = if self.tier == ColorTier::NoColor {
            Style::default()
        } else {
            Style::default().bg(self.bg_modal).fg(self.fg_primary)
        };
        self.block_focused(title).style(base_style)
    }

    /// Style for the active/selected row in a list or table.
    #[must_use]
    pub fn row_selected(&self) -> Style {
        if self.tier == ColorTier::NoColor {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default()
                .bg(self.bg_selection)
                .fg(self.fg_primary)
                .add_modifier(Modifier::BOLD)
        }
    }

    /// Style for an unselected row in a list or table.
    #[must_use]
    pub fn row_normal(&self) -> Style {
        if self.tier == ColorTier::NoColor {
            Style::default()
        } else {
            Style::default().fg(self.fg_primary)
        }
    }

    /// Style for keycap hints in the footer bar or help overlay.
    #[must_use]
    pub fn keycap(&self) -> Style {
        if self.tier == ColorTier::NoColor {
            Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            Style::default()
                .fg(self.accent_primary)
                .add_modifier(Modifier::BOLD)
        }
    }

    /// Style for keybind action labels paired with [`Theme::keycap`].
    #[must_use]
    pub fn key_label(&self) -> Style {
        if self.tier == ColorTier::NoColor {
            Style::default()
        } else {
            Style::default().fg(self.fg_secondary)
        }
    }

    /// Style for the 1-line top command/header bar.
    #[must_use]
    pub fn header_bar(&self) -> Style {
        if self.tier == ColorTier::NoColor {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().bg(self.bg_rail).fg(self.fg_primary)
        }
    }

    /// Style for amber-gold accent pills (e.g. `[★ 4 queued]`).
    #[must_use]
    pub fn pill_accent(&self) -> Style {
        if self.tier == ColorTier::NoColor {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(self.accent_primary)
                .add_modifier(Modifier::BOLD)
        }
    }

    /// Style for blue info pills (e.g. `[↓ 2 active · 12.4 MB/s]`).
    #[must_use]
    pub fn pill_info(&self) -> Style {
        if self.tier == ColorTier::NoColor {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(self.accent_info)
                .add_modifier(Modifier::BOLD)
        }
    }

    /// Return `(glyph, label, Style)` for a semantic status so color is never the sole signal.
    #[must_use]
    pub fn status_badge(&self, kind: StatusKind) -> (&'static str, &'static str, Style) {
        let style = if self.tier == ColorTier::NoColor {
            match kind {
                StatusKind::Queued | StatusKind::Downloading => {
                    Style::default().add_modifier(Modifier::BOLD)
                }
                StatusKind::Idle => Style::default().add_modifier(Modifier::DIM),
                _ => Style::default(),
            }
        } else {
            match kind {
                StatusKind::Verified => Style::default().fg(self.status_verified),
                StatusKind::Unverified => Style::default().fg(self.status_unverified),
                StatusKind::Failed => Style::default().fg(self.status_failed),
                StatusKind::Queued => Style::default()
                    .fg(self.accent_primary)
                    .add_modifier(Modifier::BOLD),
                StatusKind::Downloading => Style::default()
                    .fg(self.accent_info)
                    .add_modifier(Modifier::BOLD),
                StatusKind::Cancelled => Style::default().fg(self.status_cancelled),
                StatusKind::Idle => Style::default().fg(self.fg_muted),
            }
        };
        (kind.glyph(), kind.label(), style)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_tier_detection_respects_priority() {
        // NO_COLOR overrides everything, including truecolor and Apple_Terminal.
        assert_eq!(
            ColorTier::from_env(
                Some("1"),
                Some("truecolor"),
                Some("Apple_Terminal"),
                Some("xterm-256color")
            ),
            ColorTier::NoColor
        );
        // Empty NO_COLOR does NOT disable color per no-color.org.
        assert_eq!(
            ColorTier::from_env(Some(""), Some("truecolor"), None, Some("xterm-256color")),
            ColorTier::TrueColor
        );
        // Apple_Terminal forces Indexed256 even if COLORTERM claims truecolor.
        assert_eq!(
            ColorTier::from_env(
                None,
                Some("truecolor"),
                Some("Apple_Terminal"),
                Some("xterm-256color")
            ),
            ColorTier::Indexed256
        );
        // COLORTERM=truecolor and 24bit (case-insensitive) select TrueColor.
        assert_eq!(
            ColorTier::from_env(None, Some("truecolor"), Some("ghostty"), Some("xterm")),
            ColorTier::TrueColor
        );
        assert_eq!(
            ColorTier::from_env(None, Some("24BIT"), None, None),
            ColorTier::TrueColor
        );
        // TERM containing -256color selects Indexed256.
        assert_eq!(
            ColorTier::from_env(None, None, None, Some("tmux-256color")),
            ColorTier::Indexed256
        );
        // Minimal terminal falls back to Ansi16.
        assert_eq!(
            ColorTier::from_env(None, None, None, Some("xterm")),
            ColorTier::Ansi16
        );
        assert_eq!(
            ColorTier::from_env(None, None, None, None),
            ColorTier::Ansi16
        );
    }

    #[test]
    fn theme_tokens_match_design_spec() {
        let tc = Theme::for_tier(ColorTier::TrueColor);
        assert_eq!(tc.bg_canvas, Color::Reset);
        assert_eq!(tc.bg_rail, Color::Rgb(20, 24, 31));
        assert_eq!(tc.bg_selection, Color::Rgb(36, 48, 68));
        assert_eq!(tc.bg_modal, Color::Rgb(24, 29, 38));
        assert_eq!(tc.border_subtle, Color::Rgb(47, 57, 74));
        assert_eq!(tc.border_focus, Color::Rgb(229, 169, 59));
        assert_eq!(tc.fg_primary, Color::Rgb(230, 237, 245));
        assert_eq!(tc.fg_secondary, Color::Rgb(147, 161, 181));
        assert_eq!(tc.fg_muted, Color::Rgb(92, 103, 122));
        assert_eq!(tc.accent_primary, Color::Rgb(229, 169, 59));
        assert_eq!(tc.accent_info, Color::Rgb(79, 168, 232));
        assert_eq!(tc.status_verified, Color::Rgb(76, 195, 138));
        assert_eq!(tc.status_unverified, Color::Rgb(224, 165, 70));
        assert_eq!(tc.status_failed, Color::Rgb(229, 107, 111));
        assert_eq!(tc.status_cancelled, Color::Rgb(139, 148, 166));

        let idx = Theme::for_tier(ColorTier::Indexed256);
        assert_eq!(idx.bg_rail, Color::Indexed(234));
        assert_eq!(idx.accent_primary, Color::Indexed(179));
        assert_eq!(idx.status_verified, Color::Indexed(78));

        let ansi = Theme::for_tier(ColorTier::Ansi16);
        assert_eq!(ansi.bg_modal, Color::Black);
        assert_eq!(ansi.accent_primary, Color::Yellow);
        assert_eq!(ansi.accent_info, Color::Cyan);

        let no_color = Theme::for_tier(ColorTier::NoColor);
        assert_eq!(no_color.accent_primary, Color::Reset);
        assert!(
            no_color
                .row_selected()
                .add_modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn status_badges_have_unique_glyphs_and_labels() {
        let theme = Theme::for_tier(ColorTier::TrueColor);
        let kinds = [
            StatusKind::Verified,
            StatusKind::Unverified,
            StatusKind::Failed,
            StatusKind::Queued,
            StatusKind::Downloading,
            StatusKind::Cancelled,
            StatusKind::Idle,
        ];
        let mut seen_glyphs = std::collections::HashSet::new();
        for kind in kinds {
            let (glyph, label, _style) = theme.status_badge(kind);
            assert!(!glyph.is_empty());
            assert!(!label.is_empty());
            assert!(seen_glyphs.insert(glyph), "duplicate glyph {glyph}");
        }
        assert_eq!(theme.status_badge(StatusKind::Verified).0, "✓");
        assert_eq!(theme.status_badge(StatusKind::Unverified).0, "~");
        assert_eq!(theme.status_badge(StatusKind::Failed).0, "✗");
        assert_eq!(theme.status_badge(StatusKind::Queued).0, "★");
        assert_eq!(theme.status_badge(StatusKind::Downloading).0, "↓");
        assert_eq!(theme.status_badge(StatusKind::Cancelled).0, "‖");
        assert_eq!(theme.status_badge(StatusKind::Idle).0, "·");
    }
}
