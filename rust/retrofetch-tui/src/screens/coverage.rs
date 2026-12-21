//! Coverage Dashboard screen: per-console completion gauges, failed game drilldown, and export triggers.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use retrofetch_core::config::class_short_label;

use crate::chrome::clamp_scroll;
use crate::format::truncate_cells;
use crate::hit_map::{HitTarget, LayoutHitMap, PaneId, ScrollAreaId};
use crate::state::AppState;

/// Bottom keybind hints for the Coverage Dashboard.
#[must_use]
pub fn hints(state: &AppState) -> Vec<(&'static str, &'static str)> {
    let failed_label = if state.coverage.show_failed {
        "Hide failed"
    } else {
        "Show failed"
    };
    vec![
        ("↑/↓", "Move"),
        ("f", failed_label),
        ("m", "Export MD"),
        ("J", "Export JSON"),
        ("r", "Refresh"),
        ("Esc", "Back"),
    ]
}

/// Render the Coverage Dashboard inside `area`.
pub fn render(frame: &mut Frame<'_>, area: Rect, state: &mut AppState, hit_map: &mut LayoutHitMap) {
    if area.width < 4 || area.height < 5 {
        return;
    }

    let title = match &state.coverage.snapshot {
        Some(snap) => format!(
            " Coverage Dashboard ({} consoles · {}) ",
            snap.rows.len(),
            snap.timestamp
        ),
        None => " Coverage Dashboard ".to_string(),
    };
    let block = state.theme.block_focused(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    hit_map.register(area, HitTarget::Pane(PaneId::CoverageTable));
    hit_map.register(inner, HitTarget::ScrollArea(ScrollAreaId::CoverageTable));

    if inner.width == 0 || inner.height < 3 {
        return;
    }

    let constraints = if state.coverage.show_failed {
        vec![
            Constraint::Length(1),      // Toolbar / export buttons
            Constraint::Length(1),      // Header
            Constraint::Percentage(55), // Console coverage table
            Constraint::Min(3),         // Failed games drilldown
        ]
    } else {
        vec![
            Constraint::Length(1), // Toolbar / export buttons
            Constraint::Length(1), // Header
            Constraint::Min(1),    // Console coverage table
        ]
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);

    render_toolbar(frame, chunks[0], state, hit_map);
    render_header(frame, chunks[1], state);
    render_rows(frame, chunks[2], state, hit_map);
    if state.coverage.show_failed && chunks.len() > 3 {
        render_failed_drilldown(frame, chunks[3], state);
    }
}

fn render_toolbar(frame: &mut Frame<'_>, area: Rect, state: &AppState, hit_map: &mut LayoutHitMap) {
    let md_btn = "[m: Export Markdown]";
    let json_btn = "[J: Export JSON]";
    let fail_count = state
        .coverage
        .snapshot
        .as_ref()
        .map(|s| s.failed_games.len())
        .unwrap_or(0);
    let fail_btn = format!("[f: Failed ({fail_count})]");

    let mut x = area.x + 1;
    for (label, id) in [
        (md_btn, "export_coverage_md"),
        (json_btn, "export_coverage_json"),
        (fail_btn.as_str(), "toggle_coverage_failed"),
    ] {
        let w = label.len() as u16;
        if x.saturating_add(w) <= area.right() {
            hit_map.register(Rect::new(x, area.y, w, 1), HitTarget::ActionButton(id));
        }
        x = x.saturating_add(w + 2);
    }

    let line = Line::from(vec![
        Span::raw(" "),
        Span::styled(md_btn, state.theme.pill_info()),
        Span::raw("  "),
        Span::styled(json_btn, state.theme.pill_info()),
        Span::raw("  "),
        Span::styled(
            fail_btn,
            if fail_count > 0 {
                Style::default().fg(state.theme.status_failed)
            } else {
                Style::default().fg(state.theme.fg_muted)
            },
        ),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_header(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let w = usize::from(area.width);
    let text = format!(
        " {:<10} {:<9} {:>6} {:>6} {:>6} {:>6}  {:<15} {}",
        "Console", "Type", "Acq", "Tgt", "Unv", "Fail", "Progress", "Status"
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

    if state.coverage.loading {
        frame.render_widget(
            Paragraph::new(" Computing coverage report…")
                .style(Style::default().fg(state.theme.accent_info)),
            area,
        );
        return;
    }

    let Some(snap) = state.coverage.snapshot.as_ref() else {
        frame.render_widget(
            Paragraph::new(" No coverage data loaded. Press r to compute.")
                .style(Style::default().fg(state.theme.fg_muted)),
            area,
        );
        return;
    };

    let total = snap.rows.len();
    if total == 0 {
        frame.render_widget(
            Paragraph::new(" No configured consoles found.")
                .style(Style::default().fg(state.theme.fg_muted)),
            area,
        );
        return;
    }

    state.coverage.scroll_offset = clamp_scroll(
        state.coverage.selected,
        state.coverage.scroll_offset,
        visible,
        total,
    );
    let scroll = state.coverage.scroll_offset;
    let w = usize::from(area.width);

    for offset in 0..visible {
        let idx = scroll + offset;
        if idx >= total {
            break;
        }
        let row = &snap.rows[idx];
        let is_selected = idx == state.coverage.selected;
        let row_rect = Rect::new(area.x, area.y + offset as u16, area.width, 1);
        hit_map.register(row_rect, HitTarget::CoverageRow(idx));

        let pct = (row.acquired.min(row.target) * 100)
            .checked_div(row.target)
            .unwrap_or(0)
            .min(100);
        let filled = (pct * 10) / 100;
        let bar = format!(
            "[{}{}] {:>3}%",
            "█".repeat(filled),
            "░".repeat(10 - filled),
            pct
        );

        let row_style = if is_selected {
            state.theme.row_selected()
        } else {
            state.theme.row_normal()
        };
        let text = format!(
            " {:<10} {:<9} {:>6} {:>6} {:>6} {:>6}  {:<15} {}",
            truncate_cells(&row.shortname, 10),
            class_short_label(&row.class),
            row.acquired,
            row.target,
            row.unverified,
            row.failed,
            bar,
            row.status
        );
        frame.render_widget(
            Paragraph::new(truncate_cells(&text, w)).style(row_style),
            row_rect,
        );
    }
}

fn render_failed_drilldown(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let block = state.theme.block_unfocused(" Failed Games Drilldown ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let Some(snap) = state.coverage.snapshot.as_ref() else {
        return;
    };
    if snap.failed_games.is_empty() {
        frame.render_widget(
            Paragraph::new(" No failed games recorded.")
                .style(Style::default().fg(state.theme.status_verified)),
            inner,
        );
        return;
    }

    let visible = usize::from(inner.height);
    let w = usize::from(inner.width);
    let start = state
        .coverage
        .failed_scroll
        .min(snap.failed_games.len().saturating_sub(1));
    let lines: Vec<Line<'_>> = snap
        .failed_games
        .iter()
        .skip(start)
        .take(visible)
        .map(|fg| {
            Line::from(Span::styled(
                truncate_cells(
                    &format!(" ✗ [{}] {} — {}", fg.console, fg.title, fg.reason),
                    w,
                ),
                Style::default().fg(state.theme.status_failed),
            ))
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}
