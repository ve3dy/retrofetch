//! Live Transfers Dashboard with aggregate throughput sparkline, active progress bars,
//! and monotonic-ID recent outcomes log.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Gauge, Paragraph, Sparkline};

use crate::chrome::clamp_scroll;
use crate::format::{format_bytes, format_eta, format_speed, truncate_cells};
use crate::hit_map::{HitTarget, LayoutHitMap, PaneId, ScrollAreaId};
use crate::state::AppState;

/// Bottom keybind hints for the Live Transfers Dashboard.
#[must_use]
pub fn hints(state: &AppState) -> Vec<(&'static str, &'static str)> {
    let pause_label = if state.transfers.paused {
        "Resume"
    } else {
        "Pause"
    };
    vec![
        ("p", pause_label),
        ("x", "Cancel"),
        ("Tab", "Switch pane"),
        ("j/k", "Scroll"),
        ("Esc", "Back"),
        ("?", "Help"),
    ]
}

/// Render the Live Transfers Dashboard inside `area`.
pub fn render(frame: &mut Frame<'_>, area: Rect, state: &mut AppState, hit_map: &mut LayoutHitMap) {
    if area.width < 4 || area.height < 6 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5),      // Throughput sparkline + summary strip
            Constraint::Percentage(45), // Active transfers
            Constraint::Min(4),         // Recent outcomes log
        ])
        .split(area);

    render_throughput_header(frame, chunks[0], state, hit_map);
    render_active_transfers(frame, chunks[1], state, hit_map);
    render_outcomes_log(frame, chunks[2], state, hit_map);
}

fn render_throughput_header(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    hit_map: &mut LayoutHitMap,
) {
    let status_tag = if state.transfers.paused {
        "PAUSED"
    } else if state.transfers.in_progress || !state.transfers.active.is_empty() {
        "RUNNING"
    } else {
        "IDLE"
    };
    let title = format!(" Throughput ({status_tag}) ");
    let block = state.theme.block_unfocused(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .split(inner);

    let speed = state.transfers.aggregate_speed_bps();
    let peak = state.transfers.throughput.peak_bps() as f64;
    let avg = state.transfers.throughput.avg_bps() as f64;
    let eta = state
        .transfers
        .estimated_eta_seconds()
        .map(format_eta)
        .unwrap_or_else(|| "—".to_string());

    let stats_text = format!(
        " Speed: {}  Peak: {}  Avg: {}  ETA: {}  ✓{} !{} ✗{} ⊘{}",
        format_speed(speed),
        format_speed(peak),
        format_speed(avg),
        eta,
        state.transfers.verified_count,
        state.transfers.unverified_count,
        state.transfers.failed_count,
        state.transfers.cancelled_count,
    );

    let pause_btn = if state.transfers.paused {
        "[p: Resume]"
    } else {
        "[p: Pause]"
    };
    let cancel_btn = "[x: Cancel]";
    let btns_w = (pause_btn.len() + cancel_btn.len() + 2) as u16;
    if rows[0].width > btns_w + 4 {
        let start_x = rows[0].right().saturating_sub(btns_w);
        let pw = pause_btn.len() as u16;
        hit_map.register(
            Rect::new(start_x, rows[0].y, pw, 1),
            HitTarget::ActionButton("toggle_pause"),
        );
        let cx = start_x.saturating_add(pw + 1);
        hit_map.register(
            Rect::new(cx, rows[0].y, cancel_btn.len() as u16, 1),
            HitTarget::ActionButton("open_cancel_confirm"),
        );
    }

    let left_budget = usize::from(rows[0].width).saturating_sub(usize::from(btns_w) + 1);
    let truncated = truncate_cells(&stats_text, left_budget);
    let pad = left_budget.saturating_sub(unicode_width::UnicodeWidthStr::width(truncated.as_str()));

    let line = Line::from(vec![
        Span::styled(truncated, Style::default().fg(state.theme.fg_primary)),
        Span::raw(" ".repeat(pad + 1)),
        Span::styled(pause_btn, state.theme.pill_accent()),
        Span::raw(" "),
        Span::styled(cancel_btn, Style::default().fg(state.theme.status_failed)),
    ]);
    frame.render_widget(Paragraph::new(line), rows[0]);

    let samples = state.transfers.throughput.as_slice_ordered();
    let spark_style = if state.transfers.paused {
        Style::default().fg(state.theme.fg_muted)
    } else {
        Style::default().fg(state.theme.accent_info)
    };
    let spark = Sparkline::default().data(&samples).style(spark_style);
    frame.render_widget(spark, rows[1]);
}

fn render_active_transfers(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut AppState,
    hit_map: &mut LayoutHitMap,
) {
    let focused = !state.transfers.focus_outcomes;
    let title = format!(" Active Transfers ({}) ", state.transfers.active.len());
    let block = if focused {
        state.theme.block_focused(title)
    } else {
        state.theme.block_unfocused(title)
    };
    let inner = block.inner(area);
    frame.render_widget(block, area);
    hit_map.register(area, HitTarget::Pane(PaneId::ActiveTransfers));
    hit_map.register(inner, HitTarget::ScrollArea(ScrollAreaId::ActiveTransfers));

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if state.transfers.active.is_empty() {
        let msg = if state.queue.is_empty() {
            " No active transfers. Queue games from Home or Catalog, then press d."
        } else {
            " No active transfers. Press d to start downloading your queued items."
        };
        frame.render_widget(
            Paragraph::new(truncate_cells(msg, usize::from(inner.width)))
                .style(Style::default().fg(state.theme.fg_muted)),
            inner,
        );
        return;
    }

    // Each active transfer uses 2 lines (info line + progress gauge) when height allows, else 1 line.
    let rows_per_item = if inner.height >= 4 { 2usize } else { 1usize };
    let visible_items = usize::from(inner.height) / rows_per_item;
    if visible_items == 0 {
        return;
    }

    let total = state.transfers.active.len();
    state.transfers.active_scroll = clamp_scroll(
        state.transfers.active_selected,
        state.transfers.active_scroll,
        visible_items,
        total,
    );
    let scroll = state.transfers.active_scroll;

    for slot in 0..visible_items {
        let idx = scroll + slot;
        if idx >= total {
            break;
        }
        let tr = &state.transfers.active[idx];
        let is_selected = focused && idx == state.transfers.active_selected;
        let y = inner.y + (slot * rows_per_item) as u16;
        let info_rect = Rect::new(inner.x, y, inner.width, 1);

        let ratio = match tr.bytes_total {
            Some(tot) if tot > 0 => (tr.bytes_done as f64 / tot as f64).clamp(0.0, 1.0),
            _ => 0.0,
        };
        let bytes_label = match tr.bytes_total {
            Some(tot) => format!("{} / {}", format_bytes(tr.bytes_done), format_bytes(tot)),
            None => format_bytes(tr.bytes_done),
        };
        let info_text = format!(
            " ↓ [{}] {} · {} · {} · {}",
            tr.console,
            tr.title,
            tr.provider,
            tr.phase,
            format_speed(tr.speed_bps)
        );
        let style = if is_selected {
            state.theme.row_selected()
        } else {
            state.theme.row_normal()
        };
        frame.render_widget(
            Paragraph::new(truncate_cells(&info_text, usize::from(info_rect.width))).style(style),
            info_rect,
        );

        if rows_per_item == 2 && y + 1 < inner.bottom() {
            let gauge_rect = Rect::new(inner.x + 1, y + 1, inner.width.saturating_sub(2), 1);
            let gauge_style = Style::default()
                .fg(state.theme.accent_info)
                .add_modifier(Modifier::BOLD);
            let gauge = Gauge::default()
                .gauge_style(gauge_style)
                .ratio(ratio)
                .label(format!(
                    "{:>3}% ({bytes_label})",
                    (ratio * 100.0).round() as u16
                ));
            frame.render_widget(gauge, gauge_rect);
        }
    }
}

fn render_outcomes_log(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut AppState,
    hit_map: &mut LayoutHitMap,
) {
    let focused = state.transfers.focus_outcomes;
    let title = format!(" Recent Outcomes ({}) ", state.transfers.outcomes.len());
    let block = if focused {
        state.theme.block_focused(title)
    } else {
        state.theme.block_unfocused(title)
    };
    let inner = block.inner(area);
    frame.render_widget(block, area);
    hit_map.register(area, HitTarget::Pane(PaneId::TransferLog));
    hit_map.register(inner, HitTarget::ScrollArea(ScrollAreaId::TransferLog));

    let visible = usize::from(inner.height);
    if inner.width == 0 || visible == 0 {
        return;
    }

    let total = state.transfers.outcomes.len();
    if total == 0 {
        frame.render_widget(
            Paragraph::new(" No completed transfer outcomes yet.")
                .style(Style::default().fg(state.theme.fg_muted)),
            inner,
        );
        return;
    }

    state.transfers.outcome_scroll = clamp_scroll(
        state.transfers.outcome_selected,
        state.transfers.outcome_scroll,
        visible,
        total,
    );
    let scroll = state.transfers.outcome_scroll;
    let w = usize::from(inner.width);

    for row_offset in 0..visible {
        let idx = scroll + row_offset;
        if idx >= total {
            break;
        }
        let entry = &state.transfers.outcomes[idx];
        let is_selected = focused && idx == state.transfers.outcome_selected;
        let row_rect = Rect::new(inner.x, inner.y + row_offset as u16, inner.width, 1);
        let (glyph, label, badge_style) = state.theme.status_badge(entry.status);
        let row_style = if is_selected {
            state.theme.row_selected()
        } else {
            state.theme.row_normal()
        };

        let text = format!(
            " #{} {} [{}] {} — {} ({}) {}",
            entry.id,
            entry.timestamp,
            entry.console,
            entry.title,
            label,
            entry.provider,
            entry.detail
        );
        let line = Line::from(vec![
            Span::styled(
                format!(" {glyph}"),
                if is_selected { row_style } else { badge_style },
            ),
            Span::styled(truncate_cells(&text, w.saturating_sub(2)), row_style),
        ]);
        frame.render_widget(Paragraph::new(line).style(row_style), row_rect);
    }
}
