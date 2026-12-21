//! Virtualized Wantlist / Catalog Browser with instant fuzzy filter, sorting, and queue toggling.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use retrofetch_core::config::class_full_label;

use crate::chrome::clamp_scroll;
use crate::format::{format_bytes, truncate_cells};
use crate::hit_map::{HitTarget, LayoutHitMap, PaneId, ScrollAreaId};
use crate::state::AppState;
use crate::theme::StatusKind;

/// Bottom keybind hints for the Wantlist / Catalog screen.
#[must_use]
pub fn hints(state: &AppState) -> Vec<(&'static str, &'static str)> {
    if state.wantlist.filter_active {
        vec![
            ("Enter/Esc", "Done filter"),
            ("Ctrl+U", "Clear"),
            ("Ctrl+K", "Omni-search"),
        ]
    } else {
        vec![
            ("↑/↓", "Move"),
            ("Space", "Queue"),
            ("a/u", "All/None"),
            ("/", "Filter"),
            ("s", "Sort"),
            ("r", "Refresh"),
            ("d", "Download"),
            ("Esc", "Back"),
        ]
    }
}

/// Render the Virtualized Wantlist / Catalog Browser inside `area`.
pub fn render(frame: &mut Frame<'_>, area: Rect, state: &mut AppState, hit_map: &mut LayoutHitMap) {
    if area.width < 4 || area.height < 4 {
        return;
    }

    let queued_here = state.queued_count_for_console(&state.wantlist.console);
    let filtered_len = state.wantlist.filtered_indices.len();
    let total_len = state.wantlist.rows.len();
    let title = if state.wantlist.console_class.is_empty() {
        format!(
            " {} ({filtered_len}/{total_len}) · ★{queued_here} queued ",
            state.wantlist.console_display
        )
    } else {
        format!(
            " {} · {} ({filtered_len}/{total_len}) · ★{queued_here} queued ",
            state.wantlist.console_display,
            class_full_label(&state.wantlist.console_class)
        )
    };
    let block = state.theme.block_focused(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    hit_map.register(area, HitTarget::Pane(PaneId::CatalogTable));
    hit_map.register(inner, HitTarget::ScrollArea(ScrollAreaId::CatalogTable));

    if inner.width == 0 || inner.height < 3 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Sticky filter + sort + refresh bar
            Constraint::Length(1), // Table column headers
            Constraint::Min(1),    // Virtualized rows
        ])
        .split(inner);

    render_toolbar(frame, chunks[0], state, hit_map);
    render_header(frame, chunks[1], state);
    render_rows(frame, chunks[2], state, hit_map);
}

fn render_toolbar(frame: &mut Frame<'_>, area: Rect, state: &AppState, hit_map: &mut LayoutHitMap) {
    hit_map.register(area, HitTarget::Pane(PaneId::FilterInput));

    let sort_btn = format!("[Sort: {}]", state.wantlist.sort_mode.label());
    let refresh_btn = "[r: Refresh]";
    let cache_tag = match &state.wantlist.cache_age {
        Some(age) if state.wantlist.from_cache => format!(" cache:{age}"),
        Some(age) => format!(" live:{age}"),
        None => String::new(),
    };
    let right_text = format!("{sort_btn} {refresh_btn}{cache_tag} ");
    let right_w = right_text.len() as u16;

    // Register clickable toolbar buttons on the right
    if area.width > right_w {
        let start_x = area.right().saturating_sub(right_w);
        let sort_w = sort_btn.len() as u16;
        hit_map.register(
            Rect::new(start_x, area.y, sort_w, 1),
            HitTarget::ActionButton("cycle_sort"),
        );
        let refresh_x = start_x.saturating_add(sort_w + 1);
        let refresh_w = refresh_btn.len() as u16;
        if refresh_x.saturating_add(refresh_w) <= area.right() {
            hit_map.register(
                Rect::new(refresh_x, area.y, refresh_w, 1),
                HitTarget::ActionButton("refresh_catalog"),
            );
        }
    }

    let prefix = " / ";
    let val = state.wantlist.filter_input.value();
    let left_budget =
        usize::from(area.width).saturating_sub(usize::from(right_w) + prefix.len() + 1);

    let (input_text, input_style) = if val.is_empty() && !state.wantlist.filter_active {
        (
            truncate_cells("Fuzzy filter titles, regions, sources…", left_budget),
            Style::default().fg(state.theme.fg_muted),
        )
    } else {
        let scroll = state
            .wantlist
            .filter_input
            .visual_scroll(left_budget.saturating_sub(1));
        let sliced: String = val.chars().skip(scroll).collect();
        (
            truncate_cells(&sliced, left_budget),
            Style::default().fg(state.theme.fg_primary),
        )
    };

    let pad =
        left_budget.saturating_sub(unicode_width::UnicodeWidthStr::width(input_text.as_str()));
    let prefix_style = if state.wantlist.filter_active {
        state.theme.pill_accent()
    } else {
        Style::default().fg(state.theme.fg_secondary)
    };

    let line = Line::from(vec![
        Span::styled(prefix, prefix_style),
        Span::styled(input_text, input_style),
        Span::raw(" ".repeat(pad + 1)),
        Span::styled(sort_btn, state.theme.pill_info()),
        Span::raw(" "),
        Span::styled(refresh_btn, Style::default().fg(state.theme.fg_secondary)),
        Span::styled(cache_tag, Style::default().fg(state.theme.fg_muted)),
    ]);
    frame.render_widget(Paragraph::new(line), area);

    if state.wantlist.filter_active && state.modal.is_none() && left_budget > 0 {
        let scroll = state
            .wantlist
            .filter_input
            .visual_scroll(left_budget.saturating_sub(1));
        let cursor_rel = state
            .wantlist
            .filter_input
            .visual_cursor()
            .saturating_sub(scroll);
        let cx = area
            .x
            .saturating_add(prefix.len() as u16)
            .saturating_add(cursor_rel as u16)
            .min(area.right().saturating_sub(1));
        frame.set_cursor_position(Position::new(cx, area.y));
    }
}

fn render_header(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let header_style = Style::default()
        .fg(state.theme.fg_secondary)
        .add_modifier(Modifier::BOLD);
    let w = usize::from(area.width);
    let title_w = w.saturating_sub(42).max(12);
    let text = format!(
        " {:<3} {:>4}  {:<title_w$} {:<8} {:<10} {:>9}",
        "St", "Rank", "Title", "Region", "Source", "Size"
    );
    frame.render_widget(
        Paragraph::new(truncate_cells(&text, w)).style(header_style),
        area,
    );
}

fn render_rows(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut AppState,
    hit_map: &mut LayoutHitMap,
) {
    let visible = usize::from(area.height);
    if visible == 0 {
        return;
    }

    if state.wantlist.loading {
        frame.render_widget(
            Paragraph::new(" Loading catalog from cache/providers…")
                .style(Style::default().fg(state.theme.accent_info)),
            area,
        );
        return;
    }

    let total = state.wantlist.filtered_indices.len();
    if total == 0 {
        let msg = if state.wantlist.rows.is_empty() {
            " No entries available for this console. Press r to refresh."
        } else {
            " No titles match your filter."
        };
        frame.render_widget(
            Paragraph::new(msg).style(Style::default().fg(state.theme.fg_muted)),
            area,
        );
        return;
    }

    state.wantlist.scroll_offset = clamp_scroll(
        state.wantlist.selected,
        state.wantlist.scroll_offset,
        visible,
        total,
    );
    let scroll = state.wantlist.scroll_offset;
    let w = usize::from(area.width);
    let title_w = w.saturating_sub(42).max(12);

    for row_offset in 0..visible {
        let filtered_pos = scroll + row_offset;
        if filtered_pos >= total {
            break;
        }
        let row_idx = state.wantlist.filtered_indices[filtered_pos];
        let row = &state.wantlist.rows[row_idx];
        let is_selected = filtered_pos == state.wantlist.selected;
        let queued = state.is_queued(&state.wantlist.console, &row.title);

        let row_rect = Rect::new(area.x, area.y + row_offset as u16, area.width, 1);
        hit_map.register(row_rect, HitTarget::CatalogRow(filtered_pos));

        let eff_status = if queued {
            StatusKind::Queued
        } else {
            row.status
        };
        let (glyph, _, badge_style) = state.theme.status_badge(eff_status);
        let row_style = if is_selected {
            state.theme.row_selected()
        } else {
            state.theme.row_normal()
        };

        let title_cell = truncate_cells(&row.title, title_w);
        let title_pad =
            title_w.saturating_sub(unicode_width::UnicodeWidthStr::width(title_cell.as_str()));
        let region_cell = truncate_cells(&row.region, 8);
        let source_cell = truncate_cells(&row.source, 10);
        let size_cell = row
            .size_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "—".to_string());

        let secondary = if is_selected {
            row_style
        } else {
            Style::default().fg(state.theme.fg_secondary)
        };

        let line = Line::from(vec![
            Span::styled(
                format!(" {glyph:<3}"),
                if is_selected { row_style } else { badge_style },
            ),
            Span::styled(format!("{:>4}  ", row.rank), secondary),
            Span::styled(title_cell, row_style),
            Span::styled(" ".repeat(title_pad + 1), row_style),
            Span::styled(format!("{region_cell:<8} "), secondary),
            Span::styled(format!("{source_cell:<10} "), secondary),
            Span::styled(format!("{size_cell:>9}"), secondary),
        ]);
        frame.render_widget(Paragraph::new(line).style(row_style), row_rect);
    }
}
