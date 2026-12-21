//! Centered modal overlays that strictly capture all keyboard and mouse events.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};

use crate::chrome::clamp_scroll;
use crate::dir_picker::render_dir_picker;
use crate::format::{fixed_modal_rect, format_bytes, truncate_cells};
use crate::hit_map::{HitTarget, LayoutHitMap, PaneId, ScrollAreaId};
use crate::state::{AppState, ModalId};
use crate::theme::StatusKind;

/// Action identifier executed when a [`PaletteCommand`] is selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteAction {
    GoHome,
    GoTransfers,
    GoBios,
    GoHistory,
    GoCoverage,
    GoSettings,
    OpenDependencies,
    OpenOmniSearch,
    OpenDownloadConfirm,
    SyncCatalogs,
    OpenHelp,
    TogglePause,
    Quit,
}

/// One entry in the `Ctrl+P` Command Palette.
#[derive(Debug, Clone, Copy)]
pub struct PaletteCommand {
    pub label: &'static str,
    pub shortcut: &'static str,
    pub action: PaletteAction,
}

/// Static registry of Command Palette entries.
pub const PALETTE_COMMANDS: &[PaletteCommand] = &[
    PaletteCommand {
        label: "Go to Home Console Command Center",
        shortcut: "1",
        action: PaletteAction::GoHome,
    },
    PaletteCommand {
        label: "Open Cross-Console Omni-Search",
        shortcut: "Ctrl+K",
        action: PaletteAction::OpenOmniSearch,
    },
    PaletteCommand {
        label: "Go to Live Transfers Dashboard",
        shortcut: "t",
        action: PaletteAction::GoTransfers,
    },
    PaletteCommand {
        label: "Download Queued Games (Review & Start)",
        shortcut: "d",
        action: PaletteAction::OpenDownloadConfirm,
    },
    PaletteCommand {
        label: "Go to BIOS Manager",
        shortcut: "b",
        action: PaletteAction::GoBios,
    },
    PaletteCommand {
        label: "Go to Library History & State Inspector",
        shortcut: "h",
        action: PaletteAction::GoHistory,
    },
    PaletteCommand {
        label: "Go to Coverage Dashboard",
        shortcut: "C",
        action: PaletteAction::GoCoverage,
    },
    PaletteCommand {
        label: "Go to Settings Editor",
        shortcut: ",",
        action: PaletteAction::GoSettings,
    },
    PaletteCommand {
        label: "Setup & Auto-Install Dependencies (Full Features)",
        shortcut: "D",
        action: PaletteAction::OpenDependencies,
    },
    PaletteCommand {
        label: "Refresh / Update All Game Lists Now",
        shortcut: "R",
        action: PaletteAction::SyncCatalogs,
    },
    PaletteCommand {
        label: "Pause / Resume Active Transfers",
        shortcut: "p",
        action: PaletteAction::TogglePause,
    },
    PaletteCommand {
        label: "Show Contextual Help & Keybindings",
        shortcut: "?",
        action: PaletteAction::OpenHelp,
    },
    PaletteCommand {
        label: "Quit Retrofetch",
        shortcut: "q",
        action: PaletteAction::Quit,
    },
];

/// Static lines displayed inside the scrollable Help overlay.
pub const HELP_LINES: &[(&str, &str)] = &[
    ("Global Navigation", ""),
    ("  Ctrl+K", "Open cross-console Omni-Search"),
    ("  Ctrl+P", "Open Command Palette"),
    ("  d", "Review & download queued games"),
    ("  t", "Live Transfers Dashboard"),
    ("  b", "BIOS Manager (explicit opt-in)"),
    ("  h", "Library History & State Inspector"),
    ("  C", "Coverage Dashboard"),
    ("  ,", "Settings Editor"),
    ("  D", "Setup & Auto-Install Dependencies"),
    ("  ?", "Toggle this Help overlay"),
    ("  Esc", "Close modal or return to previous screen"),
    ("  q / Ctrl+C", "Quit Retrofetch cleanly"),
    ("", ""),
    ("Home & Catalog", ""),
    ("  j / k / ↑ / ↓", "Move selection (mouse wheel supported)"),
    ("  PgUp / PgDn", "Page up / down"),
    ("  Tab", "Switch between Console Rail and Preview Pane"),
    ("  Enter / Double-click", "Open full console catalog"),
    ("  Space", "Toggle game in download queue (order preserved)"),
    ("  a / u", "Queue all / unqueue all filtered titles"),
    (
        "  /",
        "Focus inline fuzzy filter (matches name, type, list status)",
    ),
    ("  s", "Cycle sort order (Rank / Title / Status / Queued)"),
    (
        "  c",
        "Cycle console type filter (All / Cartridge / Disc / Modern)",
    ),
    ("  l", "Cycle game-list filter (All / Loaded / Not loaded)"),
    (
        "  r / R",
        "Refresh selected list / Update all game lists now",
    ),
    ("", ""),
    ("Console Types & List Status", ""),
    (
        "  Cartridge",
        "Cartridge & handheld systems — ~4 MB/game (Class A)",
    ),
    (
        "  Disc",
        "Classic optical disc consoles — ~700 MB/game (Class B)",
    ),
    (
        "  Modern",
        "Modern large-file systems — ~4 GB/game (Class C)",
    ),
    (
        "  ● <N> games",
        "Game list loaded & ready to browse / search",
    ),
    (
        "  ◌ loading…",
        "Syncing game list automatically in background",
    ),
    (
        "  ◌ online",
        "Online providers ready — auto-loads on highlight or Enter",
    ),
    (
        "  × no list",
        "Providers returned 0 titles or no sources configured",
    ),
    ("", ""),
    ("Transfers & Settings", ""),
    ("  p", "Pause / Resume active transfers"),
    ("  x", "Cancel active transfers (with confirmation)"),
    ("  o", "Open visual Directory Picker on path fields"),
    ("  Ctrl+S", "Save Settings losslessly to config.yml"),
];

/// Render the currently active modal (if any) on top of the workspace.
pub fn render_active_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut AppState,
    hit_map: &mut LayoutHitMap,
) {
    let Some(modal_id) = state.modal else {
        return;
    };
    if area.width < 6 || area.height < 6 {
        return;
    }

    match modal_id {
        ModalId::DirPicker(_) => {
            if let Some(picker) = state.dir_picker.as_mut() {
                render_dir_picker(frame, area, picker, &state.theme, hit_map);
            }
        }
        ModalId::OmniSearch => render_omni_search(frame, area, state, hit_map),
        ModalId::CommandPalette => render_command_palette(frame, area, state, hit_map),
        ModalId::DownloadConfirm => render_download_confirm(frame, area, state, hit_map),
        ModalId::CancelConfirm => render_cancel_confirm(frame, area, state, hit_map),
        ModalId::Help => render_help(frame, area, state, hit_map),
        ModalId::TorrentSetup => render_torrent_setup(frame, area, state, hit_map),
        ModalId::Dependencies => render_dependencies(frame, area, state, hit_map),
    }
}

fn render_omni_search(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut AppState,
    hit_map: &mut LayoutHitMap,
) {
    hit_map.register(area, HitTarget::ModalBackdrop);
    let modal = fixed_modal_rect(86, 24, area);
    frame.render_widget(Clear, modal);

    let shown = state.omni_search.filtered_indices.len();
    let total = state.omni_search.hits.len();
    let block = state
        .theme
        .modal_block(format!(" Omni-Search ({shown}/{total}) "));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    hit_map.register(modal, HitTarget::Pane(PaneId::Modal));
    hit_map.register(inner, HitTarget::ScrollArea(ScrollAreaId::SearchResults));

    if inner.width == 0 || inner.height < 3 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Query input
            Constraint::Min(1),    // Results list
            Constraint::Length(1), // Footer hints / warm-cache action
        ])
        .split(inner);

    // Query input
    let prefix = " Search: ";
    let avail = usize::from(chunks[0].width).saturating_sub(prefix.len());
    let val = state.omni_search.query_input.value();
    let scroll = state
        .omni_search
        .query_input
        .visual_scroll(avail.saturating_sub(1));
    let display = if val.is_empty() {
        truncate_cells("Type to fuzzy search across all cached consoles…", avail)
    } else {
        let sliced: String = val.chars().skip(scroll).collect();
        truncate_cells(&sliced, avail)
    };
    let line = Line::from(vec![
        Span::styled(prefix, state.theme.pill_accent()),
        Span::styled(
            display,
            if val.is_empty() {
                Style::default().fg(state.theme.fg_muted)
            } else {
                Style::default().fg(state.theme.fg_primary)
            },
        ),
    ]);
    frame.render_widget(Paragraph::new(line), chunks[0]);
    if avail > 0 {
        let cursor_rel = state
            .omni_search
            .query_input
            .visual_cursor()
            .saturating_sub(scroll);
        let cx = chunks[0]
            .x
            .saturating_add(prefix.len() as u16)
            .saturating_add(cursor_rel as u16)
            .min(chunks[0].right().saturating_sub(1));
        frame.set_cursor_position(Position::new(cx, chunks[0].y));
    }

    // Results list
    let list_area = chunks[1];
    let visible = usize::from(list_area.height);
    if state.omni_search.loading {
        frame.render_widget(
            Paragraph::new(" Loading cached catalogs…")
                .style(Style::default().fg(state.theme.accent_info)),
            list_area,
        );
    } else if state.omni_search.filtered_indices.is_empty() {
        frame.render_widget(
            Paragraph::new(" No matching titles across cached consoles.")
                .style(Style::default().fg(state.theme.fg_muted)),
            list_area,
        );
    } else if visible > 0 {
        let count = state.omni_search.filtered_indices.len();
        state.omni_search.scroll_offset = clamp_scroll(
            state.omni_search.selected,
            state.omni_search.scroll_offset,
            visible,
            count,
        );
        let list_scroll = state.omni_search.scroll_offset;
        let w = usize::from(list_area.width);

        for offset in 0..visible {
            let pos = list_scroll + offset;
            if pos >= count {
                break;
            }
            let hit_idx = state.omni_search.filtered_indices[pos];
            let hit = &state.omni_search.hits[hit_idx];
            let is_selected = pos == state.omni_search.selected;
            let queued = state.is_queued(&hit.console, &hit.title);
            let row_rect = Rect::new(list_area.x, list_area.y + offset as u16, list_area.width, 1);
            hit_map.register(row_rect, HitTarget::SearchRow(pos));

            let eff_status = if queued {
                StatusKind::Queued
            } else {
                hit.status
            };
            let (glyph, _, badge_style) = state.theme.status_badge(eff_status);
            let row_style = if is_selected {
                state.theme.row_selected()
            } else {
                state.theme.row_normal()
            };
            let text = format!(
                " [{}] {} ({}) · #{}",
                hit.console, hit.title, hit.region, hit.rank
            );
            let row_line = Line::from(vec![
                Span::styled(
                    format!(" {glyph}"),
                    if is_selected { row_style } else { badge_style },
                ),
                Span::styled(truncate_cells(&text, w.saturating_sub(2)), row_style),
            ]);
            frame.render_widget(Paragraph::new(row_line).style(row_style), row_rect);
        }
    }

    // Footer
    let uncached = state.omni_search.uncached_consoles.len();
    let footer_text = if uncached > 0 {
        format!(" Enter: Open  Space: Queue  Ctrl+W: Warm {uncached} uncached  Esc: Close")
    } else {
        " Enter: Open catalog  Space: Toggle queue  Esc: Close".to_string()
    };
    frame.render_widget(
        Paragraph::new(truncate_cells(&footer_text, usize::from(chunks[2].width)))
            .style(Style::default().fg(state.theme.fg_secondary)),
        chunks[2],
    );
}

fn render_command_palette(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut AppState,
    hit_map: &mut LayoutHitMap,
) {
    hit_map.register(area, HitTarget::ModalBackdrop);
    let modal = fixed_modal_rect(68, 18, area);
    frame.render_widget(Clear, modal);

    let block = state.theme.modal_block(" Command Palette ");
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    hit_map.register(modal, HitTarget::Pane(PaneId::Modal));

    if inner.width == 0 || inner.height < 3 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let prefix = " > ";
    let avail = usize::from(chunks[0].width).saturating_sub(prefix.len());
    let val = state.command_palette.query_input.value();
    let scroll = state
        .command_palette
        .query_input
        .visual_scroll(avail.saturating_sub(1));
    let display = if val.is_empty() {
        truncate_cells("Type a command…", avail)
    } else {
        let sliced: String = val.chars().skip(scroll).collect();
        truncate_cells(&sliced, avail)
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(prefix, state.theme.pill_accent()),
            Span::styled(display, Style::default().fg(state.theme.fg_primary)),
        ])),
        chunks[0],
    );
    if avail > 0 {
        let cursor_rel = state
            .command_palette
            .query_input
            .visual_cursor()
            .saturating_sub(scroll);
        let cx = chunks[0]
            .x
            .saturating_add(prefix.len() as u16)
            .saturating_add(cursor_rel as u16)
            .min(chunks[0].right().saturating_sub(1));
        frame.set_cursor_position(Position::new(cx, chunks[0].y));
    }

    let list_area = chunks[1];
    let visible = usize::from(list_area.height);
    let count = state.command_palette.filtered_indices.len();
    if count > 0 && visible > 0 {
        state.command_palette.scroll_offset = clamp_scroll(
            state.command_palette.selected,
            state.command_palette.scroll_offset,
            visible,
            count,
        );
        let list_scroll = state.command_palette.scroll_offset;
        let w = usize::from(list_area.width);

        for offset in 0..visible {
            let pos = list_scroll + offset;
            if pos >= count {
                break;
            }
            let cmd_idx = state.command_palette.filtered_indices[pos];
            let cmd = PALETTE_COMMANDS[cmd_idx];
            let is_selected = pos == state.command_palette.selected;
            let row_rect = Rect::new(list_area.x, list_area.y + offset as u16, list_area.width, 1);
            hit_map.register(row_rect, HitTarget::SearchRow(pos));

            let style = if is_selected {
                state.theme.row_selected()
            } else {
                state.theme.row_normal()
            };
            let shortcut = format!("[{}]", cmd.shortcut);
            let label_budget = w.saturating_sub(shortcut.len() + 4);
            let label = truncate_cells(cmd.label, label_budget);
            let pad =
                label_budget.saturating_sub(unicode_width::UnicodeWidthStr::width(label.as_str()));

            let line = Line::from(vec![
                Span::styled(if is_selected { " ▸ " } else { "   " }, style),
                Span::styled(label, style),
                Span::styled(" ".repeat(pad + 1), style),
                Span::styled(
                    shortcut,
                    if is_selected {
                        style
                    } else {
                        state.theme.keycap()
                    },
                ),
            ]);
            frame.render_widget(Paragraph::new(line).style(style), row_rect);
        }
    }

    frame.render_widget(
        Paragraph::new(" Enter: Execute  ↑/↓: Select  Esc: Close")
            .style(Style::default().fg(state.theme.fg_secondary)),
        chunks[2],
    );
}

fn render_download_confirm(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    hit_map: &mut LayoutHitMap,
) {
    hit_map.register(area, HitTarget::ModalBackdrop);
    let modal = fixed_modal_rect(72, 20, area);
    frame.render_widget(Clear, modal);

    let total = state.queue.len();
    let block = state
        .theme
        .modal_block(format!(" Confirm Download ({total} queued) "));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    if inner.width == 0 || inner.height < 3 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    let w = usize::from(chunks[0].width);
    if state.queue.is_empty() {
        frame.render_widget(
            Paragraph::new(" Queue is empty. Use Space in Home or Catalog to queue games.")
                .style(Style::default().fg(state.theme.fg_muted)),
            chunks[0],
        );
    } else {
        let mut lines: Vec<Line<'_>> = Vec::new();
        for (console, items) in state.queued_grouped_by_console() {
            lines.push(Line::from(Span::styled(
                format!(" {} ({} games)", console, items.len()),
                Style::default()
                    .fg(state.theme.accent_primary)
                    .add_modifier(Modifier::BOLD),
            )));
            for item in items.iter().take(6) {
                lines.push(Line::from(Span::styled(
                    truncate_cells(&format!("   ★ {}", item.title), w),
                    Style::default().fg(state.theme.fg_primary),
                )));
            }
            if items.len() > 6 {
                lines.push(Line::from(Span::styled(
                    format!("   … and {} more", items.len() - 6),
                    Style::default().fg(state.theme.fg_muted),
                )));
            }
        }
        frame.render_widget(Paragraph::new(lines), chunks[0]);
    }

    let start_btn = "[Enter: Start Downloads]";
    let clear_btn = "[c: Clear Queue]";
    let cancel_btn = "[Esc: Cancel]";
    let btn_area = chunks[1];
    let mut x = btn_area.x + 1;
    for (label, id) in [
        (start_btn, "confirm_download_start"),
        (clear_btn, "confirm_download_clear"),
        (cancel_btn, "close_modal"),
    ] {
        let bw = label.len() as u16;
        if x.saturating_add(bw) <= btn_area.right() {
            hit_map.register(Rect::new(x, btn_area.y, bw, 1), HitTarget::ActionButton(id));
        }
        x = x.saturating_add(bw + 2);
    }

    let line = Line::from(vec![
        Span::raw(" "),
        Span::styled(start_btn, state.theme.pill_accent()),
        Span::raw("  "),
        Span::styled(
            clear_btn,
            Style::default().fg(state.theme.status_unverified),
        ),
        Span::raw("  "),
        Span::styled(cancel_btn, Style::default().fg(state.theme.fg_secondary)),
    ]);
    frame.render_widget(Paragraph::new(line), btn_area);
}

fn render_cancel_confirm(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    hit_map: &mut LayoutHitMap,
) {
    hit_map.register(area, HitTarget::ModalBackdrop);
    let modal = fixed_modal_rect(58, 9, area);
    frame.render_widget(Clear, modal);

    let block = state.theme.modal_block(" Cancel Active Transfers? ");
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    if inner.width == 0 || inner.height < 3 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    let msg = vec![
        Line::from(" Stop all in-flight transfers and preserve partial .part files?"),
        Line::from(Span::styled(
            " Interrupted HTTP transfers can resume on the next run.",
            Style::default().fg(state.theme.fg_secondary),
        )),
    ];
    frame.render_widget(Paragraph::new(msg), chunks[0]);

    let yes_btn = "[y: Yes, Cancel]";
    let no_btn = "[Esc: Keep Running]";
    let btn_area = chunks[1];
    let yw = yes_btn.len() as u16;
    if btn_area.x.saturating_add(yw + 1) <= btn_area.right() {
        hit_map.register(
            Rect::new(btn_area.x + 1, btn_area.y, yw, 1),
            HitTarget::ActionButton("confirm_cancel_yes"),
        );
    }
    let nx = btn_area.x.saturating_add(yw + 3);
    let nw = no_btn.len() as u16;
    if nx.saturating_add(nw) <= btn_area.right() {
        hit_map.register(
            Rect::new(nx, btn_area.y, nw, 1),
            HitTarget::ActionButton("close_modal"),
        );
    }

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw(" "),
            Span::styled(
                yes_btn,
                Style::default()
                    .fg(state.theme.status_failed)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(no_btn, Style::default().fg(state.theme.fg_secondary)),
        ])),
        btn_area,
    );
}

fn render_help(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut AppState,
    hit_map: &mut LayoutHitMap,
) {
    hit_map.register(area, HitTarget::ModalBackdrop);
    let modal = fixed_modal_rect(76, 24, area);
    frame.render_widget(Clear, modal);

    let block = state.theme.modal_block(" Retrofetch Help & Keybindings ");
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    hit_map.register(inner, HitTarget::ScrollArea(ScrollAreaId::HelpOverlay));

    if inner.width == 0 || inner.height < 3 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    let visible = usize::from(chunks[0].height);
    let max_scroll = HELP_LINES.len().saturating_sub(visible);
    state.help.scroll_offset = state.help.scroll_offset.min(max_scroll);
    let w = usize::from(chunks[0].width);

    let lines: Vec<Line<'_>> = HELP_LINES
        .iter()
        .skip(state.help.scroll_offset)
        .take(visible)
        .map(|&(k, desc)| {
            if desc.is_empty() {
                Line::from(Span::styled(
                    format!(" {k}"),
                    Style::default()
                        .fg(state.theme.accent_primary)
                        .add_modifier(Modifier::BOLD),
                ))
            } else {
                Line::from(vec![
                    Span::styled(format!(" {:<22}", k), state.theme.keycap()),
                    Span::styled(
                        truncate_cells(desc, w.saturating_sub(24)),
                        Style::default().fg(state.theme.fg_primary),
                    ),
                ])
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), chunks[0]);

    frame.render_widget(
        Paragraph::new(" j/k or Wheel: Scroll   Esc / ?: Close")
            .style(Style::default().fg(state.theme.fg_secondary)),
        chunks[1],
    );
}

fn format_install_progress(stage: &str, bytes_done: u64, bytes_total: Option<u64>) -> String {
    if let Some(total) = bytes_total
        && total > 1
    {
        let pct = ((bytes_done.saturating_mul(100)) / total).min(100);
        format!(
            "↓ {stage} {pct}% ({} / {})",
            format_bytes(bytes_done),
            format_bytes(total)
        )
    } else if bytes_done > 1 {
        format!("↓ {stage} ({})", format_bytes(bytes_done))
    } else {
        format!("⋯ {stage}")
    }
}

fn render_torrent_setup(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    hit_map: &mut LayoutHitMap,
) {
    hit_map.register(area, HitTarget::ModalBackdrop);
    let modal = fixed_modal_rect(78, 17, area);
    frame.render_widget(Clear, modal);

    let block = state
        .theme
        .modal_block(" qBittorrent Not Detected (Managed Mode) ");
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    if inner.width == 0 || inner.height < 8 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Explanation + P2P notice
            Constraint::Length(4), // 4 options
            Constraint::Length(1), // Loopback URL input
            Constraint::Length(2), // Live install status / error
            Constraint::Min(1),    // Footer
        ])
        .split(inner);

    let w = usize::from(inner.width);
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(truncate_cells(
                " torrent_mode is set to 'managed' but qBittorrent 5.2.3 was not found.",
                w,
            )),
            Line::from(Span::styled(
                truncate_cells(
                    " P2P notice: BitTorrent shares your IP with peers; qBittorrent is GPL-3.0.",
                    w,
                ),
                Style::default().fg(state.theme.status_unverified),
            )),
            Line::from(Span::styled(
                " Choose how to proceed:",
                Style::default().fg(state.theme.fg_secondary),
            )),
        ]),
        chunks[0],
    );

    let options = [
        "Auto-install & configure qBittorrent 5.2.3 (Recommended, SHA-256 verified)",
        "Continue this session with HTTP providers only",
        "Connect to an existing loopback qBittorrent WebUI",
        "Disable torrent_mode in config.yml",
    ];
    for (idx, opt) in options.iter().enumerate() {
        let row_rect = Rect::new(chunks[1].x, chunks[1].y + idx as u16, chunks[1].width, 1);
        hit_map.register(row_rect, HitTarget::SearchRow(idx));
        let selected = idx == state.torrent_setup.selected;
        let marker = if selected { " ▸ " } else { "   " };
        let style = if selected {
            state.theme.row_selected()
        } else {
            state.theme.row_normal()
        };
        frame.render_widget(
            Paragraph::new(truncate_cells(
                &format!("{marker}{opt}"),
                usize::from(row_rect.width),
            ))
            .style(style),
            row_rect,
        );
    }

    let url_prefix = " WebUI URL: ";
    let url_val = state.torrent_setup.url_input.value();
    let avail = usize::from(chunks[2].width).saturating_sub(url_prefix.len());
    let scroll = state
        .torrent_setup
        .url_input
        .visual_scroll(avail.saturating_sub(1));
    let sliced: String = url_val.chars().skip(scroll).collect();
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                url_prefix,
                if state.torrent_setup.editing_url {
                    state.theme.pill_accent()
                } else {
                    Style::default().fg(state.theme.fg_secondary)
                },
            ),
            Span::styled(
                truncate_cells(&sliced, avail),
                Style::default().fg(state.theme.fg_primary),
            ),
        ])),
        chunks[2],
    );

    if state.torrent_setup.editing_url && avail > 0 {
        let cursor_rel = state
            .torrent_setup
            .url_input
            .visual_cursor()
            .saturating_sub(scroll);
        let cx = chunks[2]
            .x
            .saturating_add(url_prefix.len() as u16)
            .saturating_add(cursor_rel as u16)
            .min(chunks[2].right().saturating_sub(1));
        frame.set_cursor_position(Position::new(cx, chunks[2].y));
    }

    let status_line = if state.torrent_setup.installing {
        let stage = state
            .torrent_setup
            .status_line
            .as_deref()
            .unwrap_or("Installing qBittorrent 5.2.3…");
        Line::from(Span::styled(
            truncate_cells(
                &format!(
                    " {}",
                    format_install_progress(
                        stage,
                        state.torrent_setup.bytes_done,
                        state.torrent_setup.bytes_total
                    )
                ),
                w,
            ),
            Style::default()
                .fg(state.theme.accent_primary)
                .add_modifier(Modifier::BOLD),
        ))
    } else if let Some(err) = state.torrent_setup.error.as_deref() {
        Line::from(Span::styled(
            truncate_cells(&format!(" ✗ {err}"), w),
            Style::default().fg(state.theme.status_failed),
        ))
    } else {
        Line::from(Span::styled(
            truncate_cells(
                " Press Enter to auto-install into Retrofetch's managed app directory (no sudo).",
                w,
            ),
            Style::default().fg(state.theme.fg_muted),
        ))
    };
    frame.render_widget(Paragraph::new(vec![Line::raw(""), status_line]), chunks[3]);

    let footer = if state.torrent_setup.installing {
        " Auto-installing qBittorrent 5.2.3… please wait"
    } else {
        " ↑/↓: Choose  Enter: Apply  e: Edit URL  Esc: HTTP-only"
    };
    frame.render_widget(
        Paragraph::new(truncate_cells(footer, w))
            .style(Style::default().fg(state.theme.fg_secondary)),
        chunks[4],
    );
}

fn render_dependencies(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    hit_map: &mut LayoutHitMap,
) {
    hit_map.register(area, HitTarget::ModalBackdrop);
    let modal = fixed_modal_rect(86, 22, area);
    frame.render_widget(Clear, modal);

    let title = if state.dependencies.platform.is_empty() {
        " Dependencies & Full-Feature Auto-Setup ".to_string()
    } else {
        format!(
            " Dependencies & Full-Feature Auto-Setup ({}) ",
            state.dependencies.platform
        )
    };
    let block = state.theme.modal_block(title);
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    hit_map.register(modal, HitTarget::Pane(PaneId::Modal));

    if inner.width == 0 || inner.height < 10 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Runtime deps heading
            Constraint::Length(5), // Runtime dep rows
            Constraint::Length(1), // Capabilities heading
            Constraint::Min(3),    // Capabilities list
            Constraint::Length(2), // Progress / error line
            Constraint::Length(1), // Action buttons
        ])
        .split(inner);

    let w = usize::from(inner.width);
    frame.render_widget(
        Paragraph::new(Span::styled(
            " External Runtime Tools (press Enter on a row or 'a' to auto-install all missing):",
            Style::default()
                .fg(state.theme.accent_primary)
                .add_modifier(Modifier::BOLD),
        )),
        chunks[0],
    );

    if state.dependencies.loading && state.dependencies.dependencies.is_empty() {
        frame.render_widget(
            Paragraph::new(" Checking installed dependencies…")
                .style(Style::default().fg(state.theme.fg_muted)),
            chunks[1],
        );
    } else {
        for (idx, dep) in state.dependencies.dependencies.iter().enumerate() {
            if idx >= usize::from(chunks[1].height) {
                break;
            }
            let row_rect = Rect::new(chunks[1].x, chunks[1].y + idx as u16, chunks[1].width, 1);
            hit_map.register(row_rect, HitTarget::SearchRow(idx));
            let selected = idx == state.dependencies.selected;
            let marker = if selected { "▸ " } else { "  " };
            let badge = if dep.installed { "✓" } else { "✗" };
            let badge_style = if dep.installed {
                Style::default()
                    .fg(state.theme.status_verified)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(state.theme.status_failed)
                    .add_modifier(Modifier::BOLD)
            };
            let row_style = if selected {
                state.theme.row_selected()
            } else {
                state.theme.row_normal()
            };
            let detail_budget = w.saturating_sub(42).max(12);
            let line = Line::from(vec![
                Span::styled(format!(" {marker}"), row_style),
                Span::styled(format!("{badge} "), badge_style),
                Span::styled(format!("{:<35} ", truncate_cells(&dep.name, 35)), row_style),
                Span::styled(
                    truncate_cells(&dep.detail, detail_budget),
                    if dep.installed {
                        Style::default().fg(state.theme.fg_secondary)
                    } else {
                        Style::default().fg(state.theme.status_unverified)
                    },
                ),
            ]);
            frame.render_widget(Paragraph::new(line).style(row_style), row_rect);
        }
    }

    frame.render_widget(
        Paragraph::new(Span::styled(
            " Built-In Engine Capabilities:",
            Style::default()
                .fg(state.theme.accent_primary)
                .add_modifier(Modifier::BOLD),
        )),
        chunks[2],
    );

    let cap_lines: Vec<Line<'_>> = state
        .dependencies
        .capabilities
        .iter()
        .map(|cap| {
            let badge = if cap.available { "✓" } else { "○" };
            let style = if cap.available {
                Style::default()
                    .fg(state.theme.status_verified)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(state.theme.fg_muted)
            };
            Line::from(vec![
                Span::styled(format!("   {badge} "), style),
                Span::styled(
                    format!("{:<28} ", truncate_cells(&cap.name, 28)),
                    Style::default().fg(state.theme.fg_primary),
                ),
                Span::styled(
                    truncate_cells(&cap.detail, w.saturating_sub(35)),
                    Style::default().fg(state.theme.fg_secondary),
                ),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(cap_lines), chunks[3]);

    let status_line = if state.dependencies.installing {
        let stage = state
            .dependencies
            .status_line
            .as_deref()
            .unwrap_or("Installing dependencies…");
        Line::from(Span::styled(
            truncate_cells(
                &format!(
                    " {}",
                    format_install_progress(
                        stage,
                        state.dependencies.bytes_done,
                        state.dependencies.bytes_total
                    )
                ),
                w,
            ),
            Style::default()
                .fg(state.theme.accent_primary)
                .add_modifier(Modifier::BOLD),
        ))
    } else if let Some(err) = state.dependencies.error.as_deref() {
        Line::from(Span::styled(
            truncate_cells(&format!(" ✗ {err}"), w),
            Style::default().fg(state.theme.status_failed),
        ))
    } else if let Some(info) = state.dependencies.status_line.as_deref() {
        Line::from(Span::styled(
            truncate_cells(&format!(" ✓ {info}"), w),
            Style::default().fg(state.theme.status_verified),
        ))
    } else {
        Line::from(Span::styled(
            " All managed tools install into Retrofetch's user config directory (no sudo required).",
            Style::default().fg(state.theme.fg_muted),
        ))
    };
    frame.render_widget(Paragraph::new(vec![Line::raw(""), status_line]), chunks[4]);

    let btn_area = chunks[5];
    let all_btn = "[a: Auto-Install All Missing]";
    let one_btn = "[Enter: Install Selected]";
    let refresh_btn = "[r: Re-check]";
    let close_btn = "[Esc: Close]";
    let mut x = btn_area.x + 1;
    for (label, id) in [
        (all_btn, "deps_install_all"),
        (one_btn, "deps_install_selected"),
        (refresh_btn, "deps_recheck"),
        (close_btn, "close_modal"),
    ] {
        let bw = label.len() as u16;
        if x.saturating_add(bw) <= btn_area.right() {
            hit_map.register(Rect::new(x, btn_area.y, bw, 1), HitTarget::ActionButton(id));
        }
        x = x.saturating_add(bw + 2);
    }

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw(" "),
            Span::styled(all_btn, state.theme.pill_accent()),
            Span::raw("  "),
            Span::styled(one_btn, Style::default().fg(state.theme.fg_primary)),
            Span::raw("  "),
            Span::styled(refresh_btn, Style::default().fg(state.theme.fg_secondary)),
            Span::raw("  "),
            Span::styled(close_btn, Style::default().fg(state.theme.fg_secondary)),
        ])),
        btn_area,
    );
}
