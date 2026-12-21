//! Library History & State Inspector screen.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::chrome::clamp_scroll;
use crate::format::{format_bytes, truncate_cells};
use crate::hit_map::{HitTarget, LayoutHitMap, PaneId, ScrollAreaId};
use crate::state::{AppState, HistoryFilter};

/// Bottom keybind hints for the Library History screen.
#[must_use]
pub fn hints(state: &AppState) -> Vec<(&'static str, &'static str)> {
    if state.history.filter_active {
        vec![("Enter/Esc", "Done filter"), ("Ctrl+U", "Clear")]
    } else {
        vec![
            ("↑/↓", "Move"),
            ("/", "Filter"),
            ("f", "Status chip"),
            ("v", "Verify console"),
            ("r", "Reload"),
            ("Esc", "Back"),
        ]
    }
}

/// Render the Library History & State Inspector inside `area`.
pub fn render(frame: &mut Frame<'_>, area: Rect, state: &mut AppState, hit_map: &mut LayoutHitMap) {
    if area.width < 4 || area.height < 5 {
        return;
    }

    let shown = state.history.filtered_indices.len();
    let total = state.history.rows.len();
    let title = format!(" Library History ({shown}/{total}) ");
    let block = state.theme.block_focused(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    hit_map.register(area, HitTarget::Pane(PaneId::HistoryTable));
    hit_map.register(inner, HitTarget::ScrollArea(ScrollAreaId::HistoryTable));

    if inner.width == 0 || inner.height < 4 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Filter chips + search input
            Constraint::Length(1), // Column header
            Constraint::Min(1),    // History rows
            Constraint::Length(2), // Selected item inspector
        ])
        .split(inner);

    render_toolbar(frame, chunks[0], state, hit_map);
    render_header(frame, chunks[1], state);
    render_rows(frame, chunks[2], state, hit_map);
    render_inspector(frame, chunks[3], state);
}

fn render_toolbar(frame: &mut Frame<'_>, area: Rect, state: &AppState, hit_map: &mut LayoutHitMap) {
    hit_map.register(area, HitTarget::Pane(PaneId::FilterInput));

    let chips = [
        (HistoryFilter::All, "All", "hist_all"),
        (HistoryFilter::Verified, "✓", "hist_verified"),
        (HistoryFilter::Unverified, "!", "hist_unverified"),
        (HistoryFilter::Failed, "✗", "hist_failed"),
        (HistoryFilter::Cancelled, "⊘", "hist_cancelled"),
    ];

    let mut x = area.x + 1;
    let mut spans = vec![Span::raw(" ")];
    for (chip, label, btn) in chips {
        let text = format!("[{label}]");
        let w = text.len() as u16;
        if x.saturating_add(w) <= area.right() {
            hit_map.register(Rect::new(x, area.y, w, 1), HitTarget::ActionButton(btn));
        }
        x = x.saturating_add(w + 1);
        let style = if state.history.status_filter == chip {
            state.theme.pill_accent()
        } else {
            Style::default().fg(state.theme.fg_muted)
        };
        spans.push(Span::styled(text, style));
        spans.push(Span::raw(" "));
    }

    let prefix = " / ";
    spans.push(Span::styled(
        prefix,
        if state.history.filter_active {
            state.theme.pill_accent()
        } else {
            Style::default().fg(state.theme.fg_secondary)
        },
    ));
    let input_start_x = x.saturating_add(prefix.len() as u16);
    let avail = usize::from(area.right().saturating_sub(input_start_x));
    let val = state.history.filter_input.value();
    let (display, style) = if val.is_empty() && !state.history.filter_active {
        (
            truncate_cells("Filter history…", avail),
            Style::default().fg(state.theme.fg_muted),
        )
    } else {
        let scroll = state
            .history
            .filter_input
            .visual_scroll(avail.saturating_sub(1));
        let sliced: String = val.chars().skip(scroll).collect();
        (
            truncate_cells(&sliced, avail),
            Style::default().fg(state.theme.fg_primary),
        )
    };
    spans.push(Span::styled(display, style));
    frame.render_widget(Paragraph::new(Line::from(spans)), area);

    if state.history.filter_active && state.modal.is_none() && avail > 0 {
        let scroll = state
            .history
            .filter_input
            .visual_scroll(avail.saturating_sub(1));
        let cursor_rel = state
            .history
            .filter_input
            .visual_cursor()
            .saturating_sub(scroll);
        let cx = input_start_x
            .saturating_add(cursor_rel as u16)
            .min(area.right().saturating_sub(1));
        frame.set_cursor_position(Position::new(cx, area.y));
    }
}

fn render_header(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let w = usize::from(area.width);
    let title_w = w.saturating_sub(42).max(10);
    let text = format!(
        " {:<3} {:<8} {:<title_w$} {:<12} {:>9}",
        "St", "Console", "Title", "Source", "Size"
    );
    frame.render_widget(
        Paragraph::new(truncate_cells(&text, w)).style(
            Style::default()
                .fg(state.theme.fg_secondary)
                .add_modifier(Modifier::BOLD),
        ),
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
    if state.history.loading {
        frame.render_widget(
            Paragraph::new(" Loading persisted state files…")
                .style(Style::default().fg(state.theme.accent_info)),
            area,
        );
        return;
    }

    let total = state.history.filtered_indices.len();
    if total == 0 {
        frame.render_widget(
            Paragraph::new(" No history records match.")
                .style(Style::default().fg(state.theme.fg_muted)),
            area,
        );
        return;
    }

    state.history.scroll_offset = clamp_scroll(
        state.history.selected,
        state.history.scroll_offset,
        visible,
        total,
    );
    let scroll = state.history.scroll_offset;
    let w = usize::from(area.width);
    let title_w = w.saturating_sub(42).max(10);

    for offset in 0..visible {
        let filtered_pos = scroll + offset;
        if filtered_pos >= total {
            break;
        }
        let row_idx = state.history.filtered_indices[filtered_pos];
        let row = &state.history.rows[row_idx];
        let is_selected = filtered_pos == state.history.selected;
        let row_rect = Rect::new(area.x, area.y + offset as u16, area.width, 1);
        hit_map.register(row_rect, HitTarget::HistoryRow(filtered_pos));

        let (glyph, _, badge_style) = state.theme.status_badge(row.status);
        let row_style = if is_selected {
            state.theme.row_selected()
        } else {
            state.theme.row_normal()
        };
        let secondary = if is_selected {
            row_style
        } else {
            Style::default().fg(state.theme.fg_secondary)
        };

        let title_cell = truncate_cells(&row.title, title_w);
        let title_pad =
            title_w.saturating_sub(unicode_width::UnicodeWidthStr::width(title_cell.as_str()));
        let console_cell = truncate_cells(&row.console, 8);
        let source_cell = truncate_cells(&row.source, 12);
        let size_cell = row
            .size_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "—".to_string());

        let line = Line::from(vec![
            Span::styled(
                format!(" {glyph:<3}"),
                if is_selected { row_style } else { badge_style },
            ),
            Span::styled(format!("{console_cell:<8} "), secondary),
            Span::styled(title_cell, row_style),
            Span::styled(" ".repeat(title_pad + 1), row_style),
            Span::styled(format!("{source_cell:<12} "), secondary),
            Span::styled(format!("{size_cell:>9}"), secondary),
        ]);
        frame.render_widget(Paragraph::new(line).style(row_style), row_rect);
    }
}

fn render_inspector(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let selected_row = state
        .history
        .filtered_indices
        .get(state.history.selected)
        .and_then(|&idx| state.history.rows.get(idx));

    let w = usize::from(area.width);
    let lines = match selected_row {
        Some(r) => {
            let sha = r.sha1.as_deref().unwrap_or("—");
            vec![
                Line::from(Span::styled(
                    truncate_cells(&format!(" File: {}  ({})", r.filename, r.timestamp), w),
                    Style::default().fg(state.theme.fg_secondary),
                )),
                Line::from(Span::styled(
                    truncate_cells(&format!(" SHA1: {sha}"), w),
                    Style::default().fg(state.theme.fg_muted),
                )),
            ]
        }
        None => vec![Line::from(Span::styled(
            " Select a record to inspect file & SHA1 metadata.",
            Style::default().fg(state.theme.fg_muted),
        ))],
    };
    frame.render_widget(Paragraph::new(lines), area);
}
