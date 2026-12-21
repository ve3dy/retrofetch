//! Shared 3-band Operate-mode shell chrome: Top Command Bar, Bottom Keybind Bar,
//! Toast strip, responsive breakpoint helper, and viewport scroll clamping.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use crate::backend::ToastKind;
use crate::format::{format_speed, truncate_cells};
use crate::hit_map::{HitTarget, LayoutHitMap};
use crate::state::{AppState, ScreenId, Toast};
use crate::theme::{ColorTier, Theme};

/// Smooth 10-frame braille spinner used for live loading indicators.
const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Return the current animated spinner glyph for `tick_count`.
#[must_use]
pub const fn spinner_frame(tick: u64) -> &'static str {
    SPINNER_FRAMES[(tick as usize) % SPINNER_FRAMES.len()]
}

/// Terminal width threshold separating wide two-column layouts from compact layouts.
pub const WIDE_BREAKPOINT: u16 = 100;

/// Returns `true` when `area` is wide enough for two-column master-detail layouts.
#[must_use]
pub const fn is_wide(area: Rect) -> bool {
    area.width >= WIDE_BREAKPOINT
}

/// Computed rectangles for the shared 3-band shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShellAreas {
    pub top_bar: Rect,
    pub workspace: Rect,
    pub toast_bar: Option<Rect>,
    pub bottom_bar: Rect,
}

/// Split the terminal area into Top Command Bar, Primary Workspace, optional Toast strip,
/// and Bottom Keybind Bar. Safely handles `0×0` and tiny terminals without panicking.
#[must_use]
pub fn split_shell(area: Rect, has_toast: bool) -> ShellAreas {
    if area.width == 0 || area.height == 0 {
        return ShellAreas {
            top_bar: Rect::default(),
            workspace: Rect::default(),
            toast_bar: None,
            bottom_bar: Rect::default(),
        };
    }
    if area.height == 1 {
        return ShellAreas {
            top_bar: area,
            workspace: Rect::default(),
            toast_bar: None,
            bottom_bar: Rect::default(),
        };
    }
    if area.height == 2 {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Length(1)])
            .split(area);
        return ShellAreas {
            top_bar: chunks[0],
            workspace: Rect::default(),
            toast_bar: None,
            bottom_bar: chunks[1],
        };
    }

    if has_toast && area.height >= 4 {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(area);
        ShellAreas {
            top_bar: chunks[0],
            workspace: chunks[1],
            toast_bar: Some(chunks[2]),
            bottom_bar: chunks[3],
        }
    } else {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .split(area);
        ShellAreas {
            top_bar: chunks[0],
            workspace: chunks[1],
            toast_bar: None,
            bottom_bar: chunks[2],
        }
    }
}

/// Compute a clamped viewport `scroll_offset` that keeps `selected` inside `[scroll, scroll + visible)`.
#[must_use]
pub fn clamp_scroll(selected: usize, scroll: usize, visible: usize, total: usize) -> usize {
    if total == 0 || visible == 0 {
        return 0;
    }
    let max_scroll = total.saturating_sub(visible);
    let mut next = scroll.min(max_scroll);
    if selected < next {
        next = selected;
    } else if selected >= next.saturating_add(visible) {
        next = selected.saturating_add(1).saturating_sub(visible);
    }
    next.min(max_scroll)
}

/// Render the 1-line Top Command Bar with `RETROFETCH`, breadcrumb, and live clickable pills.
pub fn render_top_bar(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    hit_map: &mut LayoutHitMap,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = &state.theme;
    let bar_style = theme.header_bar();

    let breadcrumb = match state.screen {
        ScreenId::Wantlist if !state.wantlist.console.is_empty() => {
            format!("{} · Catalog", state.wantlist.console.to_uppercase())
        }
        other => other.label().to_string(),
    };

    let brand_style = theme.brand_badge();
    let sep_style = if theme.tier == ColorTier::NoColor {
        bar_style
    } else {
        bar_style.fg(theme.fg_muted)
    };

    let mut pills: Vec<(String, Style, &'static str)> = Vec::new();
    let queued = state.queue.len();
    if queued > 0 {
        pills.push((
            format!("[★ {queued} queued]"),
            theme.pill_accent().patch(bar_style),
            "open_queue",
        ));
    }
    let active = state.transfers.active.len();
    if active > 0 {
        let speed = format_speed(state.transfers.aggregate_speed_bps());
        let label = if state.transfers.paused {
            format!("[‖ {active} paused]")
        } else {
            format!("[↓ {active} active · {speed}]")
        };
        pills.push((label, theme.pill_info().patch(bar_style), "open_transfers"));
    }
    if state.catalog_sync.active && state.catalog_sync.total > 0 {
        let spin = spinner_frame(state.tick_count);
        let pill_label = if state.catalog_sync.unloaded_remaining > 0 {
            let loaded_now = state
                .consoles
                .iter()
                .filter(|c| c.catalog_status.has_list())
                .count();
            let all_n = state.consoles.len().max(state.catalog_sync.total);
            format!("[{spin} Loading lists {loaded_now}/{all_n}]")
        } else {
            format!(
                "[{spin} Updating lists {}/{}]",
                state.catalog_sync.done.min(state.catalog_sync.total),
                state.catalog_sync.total
            )
        };
        pills.push((
            pill_label,
            theme.pill_info().patch(bar_style),
            "sync_catalogs",
        ));
    }
    if state.screen != ScreenId::Setup {
        pills.push((
            "[Ctrl+K Search]".to_string(),
            theme.key_label().patch(bar_style),
            "open_search",
        ));
        pills.push((
            "[Ctrl+P Commands]".to_string(),
            theme.key_label().patch(bar_style),
            "open_palette",
        ));
    }

    let left_prefix = " RETROFETCH ";
    let left_sep = "  ";
    let left_min_w = UnicodeWidthStr::width(left_prefix)
        + UnicodeWidthStr::width(left_sep)
        + UnicodeWidthStr::width(breadcrumb.as_str())
        + 1;

    let mut kept_pills: Vec<(String, Style, &'static str)> = Vec::new();
    let mut right_w = 1usize;
    let total_w = usize::from(area.width);
    for pill in pills {
        let w = UnicodeWidthStr::width(pill.0.as_str()) + 1;
        if left_min_w + right_w + w <= total_w {
            right_w += w;
            kept_pills.push(pill);
        }
    }

    let left_avail = total_w.saturating_sub(right_w);
    let mut spans: Vec<Span<'static>> = Vec::new();
    let brand_w = UnicodeWidthStr::width(left_prefix);
    if left_avail >= brand_w {
        spans.push(Span::styled(left_prefix.to_string(), brand_style));
        let rem = left_avail.saturating_sub(brand_w);
        if rem > UnicodeWidthStr::width(left_sep) {
            spans.push(Span::styled(left_sep.to_string(), sep_style));
            let crumb_budget = rem.saturating_sub(UnicodeWidthStr::width(left_sep));
            spans.push(Span::styled(
                truncate_cells(&breadcrumb, crumb_budget),
                bar_style,
            ));
        }
    } else {
        spans.push(Span::styled(
            truncate_cells(left_prefix.trim_start(), left_avail),
            brand_style,
        ));
    }

    let left_used: usize = spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    let pad = total_w.saturating_sub(left_used + right_w);
    if pad > 0 {
        spans.push(Span::styled(" ".repeat(pad), bar_style));
    }

    let mut cursor_x = area.x.saturating_add((left_used + pad) as u16);
    for (text, style, action_id) in kept_pills {
        let w = UnicodeWidthStr::width(text.as_str()) as u16;
        let pill_rect = Rect::new(
            cursor_x,
            area.y,
            w.min(area.right().saturating_sub(cursor_x)),
            1,
        );
        hit_map.register(pill_rect, HitTarget::ActionButton(action_id));
        spans.push(Span::styled(text, style));
        spans.push(Span::styled(" ", bar_style));
        cursor_x = cursor_x.saturating_add(w).saturating_add(1);
    }

    let line = Line::from(spans);
    frame.render_widget(Paragraph::new(line).style(bar_style), area);
}

/// Render the 1-line Bottom Keybind Bar with contextual `key` + `action` pairs.
pub fn render_bottom_bar(frame: &mut Frame<'_>, area: Rect, hints: &[(&str, &str)], theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let bar_style = theme.header_bar();
    let key_style = theme.keycap().patch(bar_style);
    let label_style = theme.key_label().patch(bar_style);

    let max_w = usize::from(area.width);
    let mut used = 1usize;
    let mut spans: Vec<Span<'static>> = vec![Span::styled(" ", bar_style)];

    for (idx, (key, action)) in hints.iter().enumerate() {
        let sep_w = if idx == 0 { 0 } else { 2 };
        let pair_w = sep_w + UnicodeWidthStr::width(*key) + 1 + UnicodeWidthStr::width(*action);
        if used + pair_w > max_w {
            break;
        }
        if idx > 0 {
            spans.push(Span::styled("  ", bar_style));
        }
        spans.push(Span::styled((*key).to_string(), key_style));
        spans.push(Span::styled(" ", bar_style));
        spans.push(Span::styled((*action).to_string(), label_style));
        used += pair_w;
    }

    frame.render_widget(Paragraph::new(Line::from(spans)).style(bar_style), area);
}

/// Render the transient 1-line Toast strip above the footer bar.
pub fn render_toast(frame: &mut Frame<'_>, area: Rect, toast: &Toast, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let (glyph, color) = match toast.kind {
        ToastKind::Info => ("·", theme.accent_info),
        ToastKind::Success => ("✓", theme.status_verified),
        ToastKind::Warning => ("~", theme.status_unverified),
        ToastKind::Error => ("✗", theme.status_failed),
    };
    let style = if theme.tier == ColorTier::NoColor {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .bg(theme.bg_modal)
            .fg(color)
            .add_modifier(Modifier::BOLD)
    };
    let text = format!(" {glyph} {}", toast.message);
    let truncated = truncate_cells(&text, usize::from(area.width));
    frame.render_widget(Paragraph::new(truncated).style(style), area);
}
