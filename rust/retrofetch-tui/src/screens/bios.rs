//! BIOS Manager screen: console selector + explicit opt-in BIOS file checklist.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::chrome::{clamp_scroll, is_wide};
use crate::format::{format_bytes, truncate_cells};
use crate::hit_map::{HitTarget, LayoutHitMap, PaneId, ScrollAreaId};
use crate::state::AppState;
use crate::theme::StatusKind;

/// Bottom keybind hints for the BIOS Manager screen.
#[must_use]
pub fn hints(_state: &AppState) -> Vec<(&'static str, &'static str)> {
    vec![
        ("↑/↓", "Move"),
        ("Tab", "Switch pane"),
        ("Space", "Toggle BIOS"),
        ("d", "Download checked"),
        ("Esc", "Back"),
    ]
}

/// Render the BIOS Manager inside `area`.
pub fn render(frame: &mut Frame<'_>, area: Rect, state: &mut AppState, hit_map: &mut LayoutHitMap) {
    if area.width < 4 || area.height < 4 {
        return;
    }

    if is_wide(area) {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(36), Constraint::Percentage(64)])
            .split(area);
        render_consoles(frame, cols[0], state, hit_map);
        render_files(frame, cols[1], state, hit_map);
    } else {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
            .split(area);
        render_consoles(frame, rows[0], state, hit_map);
        render_files(frame, rows[1], state, hit_map);
    }
}

fn render_consoles(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut AppState,
    hit_map: &mut LayoutHitMap,
) {
    let focused = !state.bios.focus_files;
    let block = if focused {
        state.theme.block_focused(" BIOS Consoles ")
    } else {
        state.theme.block_unfocused(" BIOS Consoles ")
    };
    let inner = block.inner(area);
    frame.render_widget(block, area);
    hit_map.register(area, HitTarget::Pane(PaneId::BiosConsoleList));
    hit_map.register(inner, HitTarget::ScrollArea(ScrollAreaId::BiosConsoleList));

    let visible = usize::from(inner.height);
    if inner.width == 0 || visible == 0 {
        return;
    }
    let total = state.consoles.len();
    if total == 0 {
        frame.render_widget(
            Paragraph::new(" No consoles loaded.").style(Style::default().fg(state.theme.fg_muted)),
            inner,
        );
        return;
    }

    state.bios.console_scroll = clamp_scroll(
        state.bios.selected_console,
        state.bios.console_scroll,
        visible,
        total,
    );
    let scroll = state.bios.console_scroll;
    let w = usize::from(inner.width);

    for offset in 0..visible {
        let idx = scroll + offset;
        if idx >= total {
            break;
        }
        let c = &state.consoles[idx];
        let is_selected = idx == state.bios.selected_console;
        let row_rect = Rect::new(inner.x, inner.y + offset as u16, inner.width, 1);
        hit_map.register(row_rect, HitTarget::ConsoleRow(idx));

        let marker = if is_selected { "▸ " } else { "  " };
        let text = format!("{marker}{} — {}", c.shortname, c.display_name);
        let style = if is_selected {
            state.theme.row_selected()
        } else {
            state.theme.row_normal()
        };
        frame.render_widget(
            Paragraph::new(truncate_cells(&text, w)).style(style),
            row_rect,
        );
    }
}

fn render_files(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut AppState,
    hit_map: &mut LayoutHitMap,
) {
    let focused = state.bios.focus_files;
    let console_name = state
        .consoles
        .get(state.bios.selected_console)
        .map(|c| c.display_name.as_str())
        .unwrap_or("BIOS");
    let checked_count = state.bios.checked.iter().filter(|&&c| c).count();
    let title = format!(" {console_name} Firmware ({checked_count} selected) ");

    let block = if focused {
        state.theme.block_focused(title)
    } else {
        state.theme.block_unfocused(title)
    };
    let inner = block.inner(area);
    frame.render_widget(block, area);
    hit_map.register(area, HitTarget::Pane(PaneId::BiosFileList));
    hit_map.register(inner, HitTarget::ScrollArea(ScrollAreaId::BiosFileList));

    if inner.width == 0 || inner.height < 2 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    let list_area = chunks[0];
    let footer_area = chunks[1];

    if state.bios.loading {
        frame.render_widget(
            Paragraph::new(" Loading BIOS manifest…")
                .style(Style::default().fg(state.theme.accent_info)),
            list_area,
        );
    } else if state.bios.entries.is_empty() {
        frame.render_widget(
            Paragraph::new(" No BIOS files configured for this console.")
                .style(Style::default().fg(state.theme.fg_muted)),
            list_area,
        );
    } else {
        let visible = usize::from(list_area.height);
        let total = state.bios.entries.len();
        state.bios.file_scroll = clamp_scroll(
            state.bios.selected_file,
            state.bios.file_scroll,
            visible,
            total,
        );
        let scroll = state.bios.file_scroll;
        let w = usize::from(list_area.width);

        for offset in 0..visible {
            let idx = scroll + offset;
            if idx >= total {
                break;
            }
            let entry = &state.bios.entries[idx];
            let is_checked = state.bios.checked.get(idx).copied().unwrap_or(false);
            let is_selected = focused && idx == state.bios.selected_file;
            let row_rect = Rect::new(list_area.x, list_area.y + offset as u16, list_area.width, 1);
            hit_map.register(row_rect, HitTarget::BiosRow(idx));

            let checkbox = if is_checked { "[x]" } else { "[ ]" };
            let status_kind = if entry.installed {
                StatusKind::Verified
            } else {
                StatusKind::Idle
            };
            let (glyph, _, badge_style) = state.theme.status_badge(status_kind);
            let req = if entry.required { "REQ" } else { "OPT" };
            let size = entry
                .size_bytes
                .map(format_bytes)
                .unwrap_or_else(|| "—".to_string());

            let row_style = if is_selected {
                state.theme.row_selected()
            } else {
                state.theme.row_normal()
            };

            let detail = format!(
                " {} [{}] {} — {}",
                entry.filename, req, size, entry.description
            );
            let line = Line::from(vec![
                Span::styled(format!(" {checkbox} "), row_style),
                Span::styled(glyph, if is_selected { row_style } else { badge_style }),
                Span::styled(truncate_cells(&detail, w.saturating_sub(7)), row_style),
            ]);
            frame.render_widget(Paragraph::new(line).style(row_style), row_rect);
        }
    }

    // Footer action / progress line
    let dl_btn = format!("[d: Download {checked_count} BIOS]");
    let btn_w = dl_btn.len() as u16;
    if footer_area.x.saturating_add(btn_w + 1) <= footer_area.right() {
        hit_map.register(
            Rect::new(footer_area.x + 1, footer_area.y, btn_w, 1),
            HitTarget::ActionButton("download_bios"),
        );
    }
    let progress = state.bios.progress_line.as_deref().unwrap_or("");
    let line = Line::from(vec![
        Span::raw(" "),
        Span::styled(
            dl_btn,
            if checked_count > 0 {
                state.theme.pill_accent()
            } else {
                Style::default().fg(state.theme.fg_muted)
            },
        ),
        Span::raw("  "),
        Span::styled(
            truncate_cells(
                progress,
                usize::from(footer_area.width).saturating_sub(usize::from(btn_w) + 3),
            ),
            Style::default().fg(state.theme.accent_info),
        ),
    ]);
    frame.render_widget(Paragraph::new(line), footer_area);
}
