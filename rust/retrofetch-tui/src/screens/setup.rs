//! First-Run Setup screen: clean centered Welcome card + live animated catalog preload.

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

use crate::chrome::spinner_frame;
use crate::format::truncate_cells;
use crate::hit_map::{HitTarget, LayoutHitMap};
use crate::screens::settings::format_field_value;
use crate::state::{AppState, SetupFocus, SetupPhase};
use crate::theme::Theme;

/// Bottom keybind hints for the First-Run Setup screen.
#[must_use]
pub fn hints(state: &AppState) -> Vec<(&'static str, &'static str)> {
    if state.setup.phase == SetupPhase::Syncing {
        return vec![
            ("Enter", "Open now"),
            ("Esc", "Skip to Home"),
            ("Ctrl+C", "Quit"),
        ];
    }

    if state.setup.editing {
        vec![("Enter", "Apply"), ("Tab", "Next"), ("Esc", "Cancel edit")]
    } else {
        match state.setup.focus {
            SetupFocus::SaveButton => vec![
                ("Enter", "Save & Continue"),
                ("↑/↓", "Change folders"),
                ("Tab", "Next"),
                ("Esc", "Cancel"),
            ],
            SetupFocus::CancelButton => vec![
                ("Enter", "Cancel setup"),
                ("←", "Save & Continue"),
                ("Tab", "Next"),
            ],
            SetupFocus::RomsBrowse | SetupFocus::BiosBrowse => vec![
                ("Enter", "Browse folder"),
                ("Tab", "Next"),
                ("Ctrl+S", "Save"),
                ("Esc", "Cancel"),
            ],
            SetupFocus::RomsInput | SetupFocus::BiosInput => vec![
                ("Enter", "Edit path"),
                ("o", "Browse"),
                ("Tab", "Next"),
                ("Ctrl+S", "Save"),
            ],
        }
    }
}

/// Render the centered First-Run Setup card inside `area`.
pub fn render(frame: &mut Frame<'_>, area: Rect, state: &AppState, hit_map: &mut LayoutHitMap) {
    if area.width < 12 || area.height < 8 {
        return;
    }

    if state.setup.phase == SetupPhase::Syncing {
        render_syncing(frame, area, state, hit_map);
        return;
    }

    let card_w = area.width.saturating_sub(4).clamp(area.width.min(44), 74);
    let compact = area.height < 19;
    let card_h = if compact {
        area.height.min(13)
    } else {
        17u16.min(area.height)
    };
    let card_x = area.x + area.width.saturating_sub(card_w) / 2;
    let card_y = area.y + area.height.saturating_sub(card_h) / 2;
    let card_rect = Rect::new(card_x, card_y, card_w, card_h);

    let outer_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(state.theme.border_focus))
        .style(Style::default().bg(state.theme.bg_rail))
        .title(Line::from(Span::styled(
            " Welcome to Retrofetch ",
            Style::default()
                .fg(state.theme.accent_primary)
                .add_modifier(Modifier::BOLD),
        )))
        .title_alignment(Alignment::Center);
    let inner = outer_block.inner(card_rect);
    frame.render_widget(outer_block, card_rect);

    if inner.width < 10 || inner.height < 6 {
        return;
    }

    let pad = if inner.width >= 36 { 3 } else { 1 };
    let content = Rect::new(
        inner.x + pad,
        inner.y,
        inner.width.saturating_sub(pad * 2),
        inner.height,
    );

    render_folders_body(frame, content, state, hit_map, compact);
}

fn render_folders_body(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    hit_map: &mut LayoutHitMap,
    compact: bool,
) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(if compact {
            vec![
                Constraint::Length(2), // intro
                Constraint::Length(2), // Games folder
                Constraint::Length(1), // spacer
                Constraint::Length(2), // BIOS folder
                Constraint::Length(1), // error
                Constraint::Length(1), // buttons
            ]
        } else {
            vec![
                Constraint::Length(1), // top breathing room
                Constraint::Length(2), // intro
                Constraint::Length(1), // spacer
                Constraint::Length(3), // Games folder (label + hint + input/browse)
                Constraint::Length(1), // spacer
                Constraint::Length(3), // BIOS folder (label + hint + input/browse)
                Constraint::Length(1), // error / spacer
                Constraint::Length(1), // buttons
                Constraint::Min(0),    // bottom breathing room
            ]
        })
        .split(area);

    let intro_rect = if compact { rows[0] } else { rows[1] };
    let roms_rect = if compact { rows[1] } else { rows[3] };
    let bios_rect = if compact { rows[3] } else { rows[5] };
    let err_rect = if compact { rows[4] } else { rows[6] };
    let btn_rect = if compact { rows[5] } else { rows[7] };

    render_intro(frame, intro_rect, &state.theme);

    render_folder_row(
        frame,
        roms_rect,
        state,
        hit_map,
        FolderRowCfg {
            field_idx: 0,
            title: "Games folder",
            hint: "Downloaded games are organized by console here.",
            input_focus: SetupFocus::RomsInput,
            browse_focus: SetupFocus::RomsBrowse,
            browse_action: "setup_browse_roms",
            compact,
        },
    );

    render_folder_row(
        frame,
        bios_rect,
        state,
        hit_map,
        FolderRowCfg {
            field_idx: 1,
            title: "BIOS folder",
            hint: "Optional console BIOS files are saved here.",
            input_focus: SetupFocus::BiosInput,
            browse_focus: SetupFocus::BiosBrowse,
            browse_action: "setup_browse_bios",
            compact,
        },
    );

    render_error(frame, err_rect, state);
    render_action_buttons(frame, btn_rect, state, hit_map);
}

fn render_intro(frame: &mut Frame<'_>, area: Rect, theme: &Theme) {
    let w = usize::from(area.width);
    let lines = vec![
        Line::from(Span::styled(
            truncate_cells("Choose where Retrofetch stores your games and BIOS.", w),
            Style::default()
                .fg(theme.fg_primary)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            truncate_cells(
                "Everything else uses smart defaults (editable in Settings).",
                w,
            ),
            Style::default().fg(theme.fg_secondary),
        )),
    ];
    frame.render_widget(Paragraph::new(lines).alignment(Alignment::Center), area);
}

struct FolderRowCfg {
    field_idx: usize,
    title: &'static str,
    hint: &'static str,
    input_focus: SetupFocus,
    browse_focus: SetupFocus,
    browse_action: &'static str,
    compact: bool,
}

fn render_folder_row(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    hit_map: &mut LayoutHitMap,
    cfg: FolderRowCfg,
) {
    let (label_rect, hint_rect, control_rect) = if cfg.compact || area.height < 3 {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Length(1)])
            .split(area);
        (rows[0], None, rows[1])
    } else {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(area);
        (rows[0], Some(rows[1]), rows[2])
    };

    let is_input_focused = state.setup.focus == cfg.input_focus;
    let is_browse_focused = state.setup.focus == cfg.browse_focus;
    let is_editing = is_input_focused && state.setup.editing;

    let label_style = if is_input_focused || is_browse_focused {
        Style::default()
            .fg(state.theme.accent_primary)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(state.theme.fg_primary)
            .add_modifier(Modifier::BOLD)
    };
    frame.render_widget(Paragraph::new(cfg.title).style(label_style), label_rect);

    if let Some(hr) = hint_rect {
        frame.render_widget(
            Paragraph::new(truncate_cells(cfg.hint, usize::from(hr.width)))
                .style(Style::default().fg(state.theme.fg_muted)),
            hr,
        );
    }

    let browse_w = 11u16.min(control_rect.width / 3);
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Min(10),
            Constraint::Length(1),
            Constraint::Length(browse_w),
        ])
        .split(control_rect);

    let input_rect = cols[0];
    let browse_rect = cols[2];
    hit_map.register(input_rect, HitTarget::SettingsField(cfg.field_idx));
    hit_map.register(browse_rect, HitTarget::ActionButton(cfg.browse_action));

    let prefix = if is_input_focused { "▸ " } else { "  " };
    let budget = usize::from(input_rect.width).saturating_sub(3).max(4);
    let val = field_display_text(state, cfg.field_idx, is_editing, budget);

    let input_style = if is_editing || is_input_focused {
        state.theme.row_selected()
    } else {
        Style::default()
            .fg(state.theme.fg_primary)
            .bg(state.theme.bg_modal)
    };
    let prefix_style = if is_input_focused {
        Style::default()
            .fg(state.theme.accent_primary)
            .bg(state.theme.bg_selection)
            .add_modifier(Modifier::BOLD)
    } else {
        input_style
    };

    let line = Line::from(vec![
        Span::styled(prefix, prefix_style),
        Span::styled(val, input_style),
    ]);
    frame.render_widget(Paragraph::new(line).style(input_style), input_rect);

    if is_editing && state.modal.is_none() && input_rect.width > 2 {
        let scroll = state
            .setup
            .edit_input
            .visual_scroll(budget.saturating_sub(1).max(1));
        let rel = state
            .setup
            .edit_input
            .visual_cursor()
            .saturating_sub(scroll);
        let cx = input_rect
            .x
            .saturating_add(2)
            .saturating_add(rel as u16)
            .min(input_rect.right().saturating_sub(1));
        frame.set_cursor_position(Position::new(cx, input_rect.y));
    }

    let browse_label = if is_browse_focused {
        "▸ Browse…"
    } else {
        " Browse… "
    };
    frame.render_widget(
        Paragraph::new(browse_label)
            .alignment(Alignment::Center)
            .style(state.theme.button_secondary(is_browse_focused)),
        browse_rect,
    );
}

fn render_syncing(frame: &mut Frame<'_>, area: Rect, state: &AppState, hit_map: &mut LayoutHitMap) {
    let card_w = area.width.saturating_sub(4).clamp(area.width.min(44), 74);
    let compact = area.height < 18;
    let card_h = if compact {
        area.height.min(12)
    } else {
        17u16.min(area.height)
    };
    let card_x = area.x + area.width.saturating_sub(card_w) / 2;
    let card_y = area.y + area.height.saturating_sub(card_h) / 2;
    let card_rect = Rect::new(card_x, card_y, card_w, card_h);

    let spin = spinner_frame(state.tick_count);
    let outer_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(state.theme.border_focus))
        .style(Style::default().bg(state.theme.bg_rail))
        .title(Line::from(Span::styled(
            format!(" {spin} Preparing Your Game Lists "),
            Style::default()
                .fg(state.theme.accent_primary)
                .add_modifier(Modifier::BOLD),
        )))
        .title_alignment(Alignment::Center);
    let inner = outer_block.inner(card_rect);
    frame.render_widget(outer_block, card_rect);

    if inner.width < 10 || inner.height < 5 {
        return;
    }

    let pad = if inner.width >= 36 { 3 } else { 1 };
    let content = Rect::new(
        inner.x + pad,
        inner.y,
        inner.width.saturating_sub(pad * 2),
        inner.height,
    );

    let total = state.catalog_sync.total.max(1);
    let done = state.catalog_sync.done.min(total);
    let pct = ((done as f64 / total as f64) * 100.0).round() as usize;
    let w = usize::from(content.width);

    // Elapsed seconds since sync started (80ms per tick -> ~12.5 ticks/sec).
    let elapsed_secs = state
        .tick_count
        .saturating_sub(state.setup.sync_started_tick)
        .saturating_mul(80)
        / 1000;
    let elapsed_fmt = format!("{:02}:{:02}", elapsed_secs / 60, elapsed_secs % 60);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(if compact {
            vec![
                Constraint::Length(2), // intro
                Constraint::Length(1), // animated bar
                Constraint::Length(1), // stats
                Constraint::Length(2), // live feed
                Constraint::Length(1), // spacer
                Constraint::Length(1), // skip button
            ]
        } else {
            vec![
                Constraint::Length(1), // top breathing room
                Constraint::Length(2), // intro
                Constraint::Length(1), // spacer
                Constraint::Length(1), // animated progress track
                Constraint::Length(1), // live counters + elapsed
                Constraint::Length(1), // spacer
                Constraint::Length(4), // live console feed
                Constraint::Length(1), // spacer
                Constraint::Length(1), // Skip & Open Now CTA
            ]
        })
        .split(content);

    let intro_slot = if compact { rows[0] } else { rows[1] };
    let bar_slot = if compact { rows[1] } else { rows[3] };
    let stats_slot = if compact { rows[2] } else { rows[4] };
    let feed_slot = if compact { rows[3] } else { rows[6] };
    let btn_slot = if compact { rows[5] } else { rows[8] };

    let intro_lines = vec![
        Line::from(Span::styled(
            truncate_cells("Fetching console catalogs for the first time", w),
            Style::default()
                .fg(state.theme.fg_primary)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            truncate_cells(
                "Runs once. Future launches open instantly and sync silently.",
                w,
            ),
            Style::default().fg(state.theme.fg_secondary),
        )),
    ];
    frame.render_widget(
        Paragraph::new(intro_lines).alignment(Alignment::Center),
        intro_slot,
    );

    let bar_w = w.saturating_sub(14).clamp(12, 46);
    let bar_line =
        build_animated_progress_line(bar_w, done, total, pct, state.tick_count, &state.theme);
    frame.render_widget(
        Paragraph::new(bar_line).alignment(Alignment::Center),
        bar_slot,
    );

    let stats_text = format!(
        "{done} / {total} consoles  ·  {} games indexed  ·  {elapsed_fmt}",
        state.setup.sync_games_found
    );
    frame.render_widget(
        Paragraph::new(truncate_cells(&stats_text, w))
            .alignment(Alignment::Center)
            .style(Style::default().fg(state.theme.fg_secondary)),
        stats_slot,
    );

    let max_feed = usize::from(feed_slot.height);
    let mut feed_lines: Vec<Line<'_>> = Vec::with_capacity(max_feed);
    let recent_slots = max_feed.saturating_sub(1);
    let start_idx = state.setup.sync_recent.len().saturating_sub(recent_slots);
    for (console, count) in &state.setup.sync_recent[start_idx..] {
        let unit = if *count == 1 { "game" } else { "games" };
        feed_lines.push(Line::from(vec![
            Span::styled("  ✓ ", Style::default().fg(state.theme.status_verified)),
            Span::styled(
                format!("{console:<16}"),
                Style::default()
                    .fg(state.theme.fg_primary)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{count:>6} {unit}"),
                Style::default().fg(state.theme.fg_secondary),
            ),
        ]));
    }
    let active_msg = if done == 0 {
        format!("  {spin} Connecting to catalog providers…")
    } else if done < total {
        format!(
            "  {spin} Fetching remaining {} consoles…",
            total.saturating_sub(done)
        )
    } else {
        "  ✓ All console catalogs ready".to_string()
    };
    feed_lines.push(Line::from(Span::styled(
        truncate_cells(&active_msg, w),
        Style::default().fg(state.theme.accent_info),
    )));
    frame.render_widget(Paragraph::new(feed_lines), feed_slot);

    let btn_w: u16 = 23u16.min(btn_slot.width);
    let btn_x = btn_slot.x + btn_slot.width.saturating_sub(btn_w) / 2;
    let btn_rect = Rect::new(btn_x, btn_slot.y, btn_w, 1);
    hit_map.register(btn_rect, HitTarget::ActionButton("setup_skip_sync"));
    frame.render_widget(
        Paragraph::new(" ▸ Skip & Open Now ")
            .alignment(Alignment::Center)
            .style(state.theme.button_primary(true)),
        btn_rect,
    );
}

fn build_animated_progress_line<'a>(
    bar_w: usize,
    done: usize,
    total: usize,
    pct: usize,
    tick: u64,
    theme: &Theme,
) -> Line<'a> {
    let mut spans: Vec<Span<'a>> = Vec::with_capacity(bar_w + 2);
    if done == 0 {
        let comet_len = (bar_w / 4).clamp(4, 9);
        let travel = bar_w.saturating_sub(comet_len).max(1);
        let cycle = travel * 2;
        let phase = (tick as usize) % cycle;
        let pos = if phase <= travel {
            phase
        } else {
            cycle - phase
        };
        let end = (pos + comet_len).min(bar_w);
        if pos > 0 {
            spans.push(Span::styled(
                "─".repeat(pos),
                Style::default().fg(theme.border_subtle),
            ));
        }
        let mid_len = end.saturating_sub(pos);
        if mid_len >= 3 {
            spans.push(Span::styled("╺", Style::default().fg(theme.accent_primary)));
            spans.push(Span::styled(
                "━".repeat(mid_len - 2),
                Style::default().fg(theme.accent_info),
            ));
            spans.push(Span::styled("╸", Style::default().fg(theme.accent_primary)));
        } else {
            spans.push(Span::styled(
                "━".repeat(mid_len),
                Style::default().fg(theme.accent_info),
            ));
        }
        if end < bar_w {
            spans.push(Span::styled(
                "─".repeat(bar_w - end),
                Style::default().fg(theme.border_subtle),
            ));
        }
        spans.push(Span::styled(
            format!("  {}", spinner_frame(tick)),
            Style::default()
                .fg(theme.accent_info)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        let filled = ((done * bar_w) / total.max(1)).clamp(1, bar_w);
        let shimmer_pos = (tick as usize) % (filled + 6);
        for i in 0..bar_w {
            if i < filled {
                let is_shimmer = i == shimmer_pos || i + 1 == shimmer_pos;
                let color = if is_shimmer || i + 1 == filled {
                    theme.accent_info
                } else {
                    theme.border_focus
                };
                spans.push(Span::styled("━", Style::default().fg(color)));
            } else {
                spans.push(Span::styled("─", Style::default().fg(theme.border_subtle)));
            }
        }
        spans.push(Span::styled(
            format!("  {pct:>3}%"),
            Style::default()
                .fg(theme.fg_primary)
                .add_modifier(Modifier::BOLD),
        ));
    }
    Line::from(spans)
}

fn render_error(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    if let Some(err) = state.setup.error.as_deref() {
        frame.render_widget(
            Paragraph::new(truncate_cells(&format!("✗ {err}"), usize::from(area.width)))
                .alignment(Alignment::Center)
                .style(Style::default().fg(state.theme.status_failed)),
            area,
        );
    }
}

fn render_action_buttons(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    hit_map: &mut LayoutHitMap,
) {
    let save_w: u16 = 21;
    let gap_w: u16 = 2;
    let cancel_w: u16 = 10;
    let total_w = save_w + gap_w + cancel_w;
    let start_x = area.x + area.width.saturating_sub(total_w) / 2;

    let save_rect = Rect::new(start_x, area.y, save_w.min(area.width), 1);
    let cancel_x = start_x.saturating_add(save_w + gap_w);
    let cancel_rect = Rect::new(
        cancel_x,
        area.y,
        cancel_w.min(area.right().saturating_sub(cancel_x)),
        1,
    );

    hit_map.register(save_rect, HitTarget::ActionButton("setup_save"));
    if cancel_rect.width >= 6 {
        hit_map.register(cancel_rect, HitTarget::ActionButton("setup_cancel"));
    }

    let save_focused = state.setup.focus == SetupFocus::SaveButton && !state.setup.editing;
    let cancel_focused = state.setup.focus == SetupFocus::CancelButton && !state.setup.editing;

    let save_label = if save_focused {
        " ▸ Save & Continue "
    } else {
        "  Save & Continue  "
    };
    let cancel_label = if cancel_focused {
        " ▸ Cancel "
    } else {
        "  Cancel  "
    };

    frame.render_widget(
        Paragraph::new(save_label)
            .alignment(Alignment::Center)
            .style(state.theme.button_primary(save_focused)),
        save_rect,
    );
    if cancel_rect.width >= 6 {
        frame.render_widget(
            Paragraph::new(cancel_label)
                .alignment(Alignment::Center)
                .style(state.theme.button_secondary(cancel_focused)),
            cancel_rect,
        );
    }
}

fn field_display_text(
    state: &AppState,
    field_idx: usize,
    is_editing: bool,
    budget: usize,
) -> String {
    if is_editing {
        let v = state.setup.edit_input.value();
        let scroll = state
            .setup
            .edit_input
            .visual_scroll(budget.saturating_sub(1).max(1));
        let sliced: String = v.chars().skip(scroll).collect();
        truncate_cells(&sliced, budget)
    } else {
        truncate_cells(&format_field_value(&state.setup.values, field_idx), budget)
    }
}
