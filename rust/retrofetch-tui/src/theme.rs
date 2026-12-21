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

    /// Build the Midnight Violet & Mint palette matching Retrofetch's brand identity.
    #[must_use]
    pub const fn for_tier(tier: ColorTier) -> Self {
        match tier {
            ColorTier::TrueColor => Self {
                tier,
                bg_canvas: Color::Reset,
                bg_rail: Color::Rgb(24, 24, 38),
                bg_selection: Color::Rgb(49, 46, 86),
                bg_modal: Color::Rgb(30, 30, 46),
                border_subtle: Color::Rgb(69, 71, 98),
                border_focus: Color::Rgb(139, 124, 255),
                fg_primary: Color::Rgb(241, 245, 249),
                fg_secondary: Color::Rgb(166, 173, 200),
                fg_muted: Color::Rgb(108, 112, 134),
                accent_primary: Color::Rgb(155, 140, 255),
                accent_info: Color::Rgb(56, 189, 248),
                status_verified: Color::Rgb(34, 217, 135),
                status_unverified: Color::Rgb(245, 185, 90),
                status_failed: Color::Rgb(243, 139, 168),
                status_cancelled: Color::Rgb(147, 153, 178),
            },
            ColorTier::Indexed256 => Self {
                tier,
                bg_canvas: Color::Reset,
                bg_rail: Color::Indexed(235),
                bg_selection: Color::Indexed(60),
                bg_modal: Color::Indexed(236),
                border_subtle: Color::Indexed(240),
                border_focus: Color::Indexed(99),
                fg_primary: Color::Indexed(255),
                fg_secondary: Color::Indexed(146),
                fg_muted: Color::Indexed(243),
                accent_primary: Color::Indexed(141),
                accent_info: Color::Indexed(75),
                status_verified: Color::Indexed(42),
                status_unverified: Color::Indexed(215),
                status_failed: Color::Indexed(211),
                status_cancelled: Color::Indexed(246),
            },
            ColorTier::Ansi16 => Self {
                tier,
                bg_canvas: Color::Reset,
                bg_rail: Color::Reset,
                bg_selection: Color::DarkGray,
                bg_modal: Color::Black,
                border_subtle: Color::DarkGray,
                border_focus: Color::LightMagenta,
                fg_primary: Color::White,
                fg_secondary: Color::Gray,
                fg_muted: Color::DarkGray,
                accent_primary: Color::LightMagenta,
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

    /// Rounded, violet-accented block for the active focused pane.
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

    /// Rounded, subtly bordered block for unfocused panes.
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
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .title(title.into().style(title_style))
    }

    /// Solid violet badge style for the top-left `RETROFETCH` brand mark.
    #[must_use]
    pub fn brand_badge(&self) -> Style {
        match self.tier {
            ColorTier::NoColor => {
                Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
            }
            ColorTier::Ansi16 => Style::default()
                .fg(Color::Black)
                .bg(self.accent_primary)
                .add_modifier(Modifier::BOLD),
            _ => Style::default()
                .fg(Color::Rgb(17, 17, 27))
                .bg(self.border_focus)
                .add_modifier(Modifier::BOLD),
        }
    }

    /// Tactile primary CTA button style (solid violet fill when focused).
    #[must_use]
    pub fn button_primary(&self, focused: bool) -> Style {
        if self.tier == ColorTier::NoColor {
            return if focused {
                Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default().add_modifier(Modifier::BOLD)
            };
        }
        if focused {
            match self.tier {
                ColorTier::Ansi16 => Style::default()
                    .fg(Color::Black)
                    .bg(self.accent_primary)
                    .add_modifier(Modifier::BOLD),
                _ => Style::default()
                    .fg(Color::Rgb(17, 17, 27))
                    .bg(self.border_focus)
                    .add_modifier(Modifier::BOLD),
            }
        } else {
            Style::default()
                .fg(self.accent_primary)
                .bg(self.bg_selection)
                .add_modifier(Modifier::BOLD)
        }
    }

    /// Tactile secondary button style (`Browse…`, `Cancel`).
    #[must_use]
    pub fn button_secondary(&self, focused: bool) -> Style {
        if self.tier == ColorTier::NoColor {
            return if focused {
                Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default()
            };
        }
        if focused {
            Style::default()
                .fg(self.fg_primary)
                .bg(self.bg_selection)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(self.fg_secondary).bg(self.bg_modal)
        }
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

    /// Style for violet accent pills (e.g. `[★ 4 queued]`).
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
        assert_eq!(tc.bg_rail, Color::Rgb(24, 24, 38));
        assert_eq!(tc.bg_selection, Color::Rgb(49, 46, 86));
        assert_eq!(tc.bg_modal, Color::Rgb(30, 30, 46));
        assert_eq!(tc.border_subtle, Color::Rgb(69, 71, 98));
        assert_eq!(tc.border_focus, Color::Rgb(139, 124, 255));
        assert_eq!(tc.fg_primary, Color::Rgb(241, 245, 249));
        assert_eq!(tc.fg_secondary, Color::Rgb(166, 173, 200));
        assert_eq!(tc.fg_muted, Color::Rgb(108, 112, 134));
        assert_eq!(tc.accent_primary, Color::Rgb(155, 140, 255));
        assert_eq!(tc.accent_info, Color::Rgb(56, 189, 248));
        assert_eq!(tc.status_verified, Color::Rgb(34, 217, 135));
        assert_eq!(tc.status_unverified, Color::Rgb(245, 185, 90));
        assert_eq!(tc.status_failed, Color::Rgb(243, 139, 168));
        assert_eq!(tc.status_cancelled, Color::Rgb(147, 153, 178));

        let idx = Theme::for_tier(ColorTier::Indexed256);
        assert_eq!(idx.bg_rail, Color::Indexed(235));
        assert_eq!(idx.accent_primary, Color::Indexed(141));
        assert_eq!(idx.status_verified, Color::Indexed(42));

        let ansi = Theme::for_tier(ColorTier::Ansi16);
        assert_eq!(ansi.bg_modal, Color::Black);
        assert_eq!(ansi.accent_primary, Color::LightMagenta);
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
