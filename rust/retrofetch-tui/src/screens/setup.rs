//! First-Run Setup screen: centered Welcome folder picker card + initial catalog sync progress.

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

use crate::format::truncate_cells;
use crate::hit_map::{HitTarget, LayoutHitMap};
use crate::screens::settings::format_field_value;
use crate::state::{AppState, SetupFocus, SetupPhase};
use crate::theme::{ColorTier, Theme};

/// Bottom keybind hints for the First-Run Setup screen.
#[must_use]
pub fn hints(state: &AppState) -> Vec<(&'static str, &'static str)> {
    if state.setup.phase == SetupPhase::Syncing {
        return vec![
            ("Enter", "Open now (continue in background)"),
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

    let card_w = area.width.saturating_sub(4).clamp(area.width.min(40), 78);
    let compact = area.height < 22;
    let card_h = if compact {
        area.height.min(16)
    } else {
        21u16.min(area.height)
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

    let pad = if inner.width >= 36 { 2 } else { 0 };
    let content = Rect::new(
        inner.x + pad,
        inner.y,
        inner.width.saturating_sub(pad * 2),
        inner.height,
    );

    if compact {
        render_compact(frame, content, state, hit_map);
    } else {
        render_spacious(frame, content, state, hit_map);
    }
}

fn render_syncing(frame: &mut Frame<'_>, area: Rect, state: &AppState, hit_map: &mut LayoutHitMap) {
    let card_w = area.width.saturating_sub(4).clamp(area.width.min(42), 74);
    let compact = area.height < 16;
    let card_h = if compact {
        area.height.min(11)
    } else {
        15u16.min(area.height)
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
            " Preparing Your Game Lists ",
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

    let pad = if inner.width >= 36 { 2 } else { 0 };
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

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(if compact {
            vec![
                Constraint::Length(2), // intro
                Constraint::Length(1), // bar
                Constraint::Length(1), // status
                Constraint::Length(1), // spacer
                Constraint::Length(1), // button
            ]
        } else {
            vec![
                Constraint::Length(1), // top pad
                Constraint::Length(2), // intro
                Constraint::Length(1), // spacer
                Constraint::Length(1), // progress bar
                Constraint::Length(1), // stats line
                Constraint::Length(1), // current console line
                Constraint::Length(1), // spacer
                Constraint::Length(3), // Skip & Open Now button
            ]
        })
        .split(content);

    let intro_slot = if compact { rows[0] } else { rows[1] };
    let bar_slot = if compact { rows[1] } else { rows[3] };
    let stats_slot = if compact { rows[2] } else { rows[4] };
    let btn_slot = if compact { rows[4] } else { rows[7] };

    let intro_lines = vec![
        Line::from(Span::styled(
            truncate_cells("Loading console catalogs for the first time...", w),
            Style::default()
                .fg(state.theme.fg_primary)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            truncate_cells(
                "This only runs once. Future launches open instantly and refresh in the background.",
                w,
            ),
            Style::default().fg(state.theme.fg_secondary),
        )),
    ];
    frame.render_widget(
        Paragraph::new(intro_lines).alignment(Alignment::Center),
        intro_slot,
    );

    // Visual progress bar.
    let bar_width = w.saturating_sub(14).clamp(10, 48);
    let filled = ((done * bar_width) / total).min(bar_width);
    let empty = bar_width.saturating_sub(filled);
    let bar_line = Line::from(vec![
        Span::styled(
            "█".repeat(filled),
            Style::default().fg(state.theme.accent_primary),
        ),
        Span::styled(
            "░".repeat(empty),
            Style::default().fg(state.theme.border_subtle),
        ),
        Span::styled(
            format!("  {pct:>3}%"),
            Style::default()
                .fg(state.theme.fg_primary)
                .add_modifier(Modifier::BOLD),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(bar_line).alignment(Alignment::Center),
        bar_slot,
    );

    let stats_text = format!(
        "{done} / {total} consoles  ·  {} games indexed",
        state.setup.sync_games_found
    );
    frame.render_widget(
        Paragraph::new(truncate_cells(&stats_text, w))
            .alignment(Alignment::Center)
            .style(Style::default().fg(state.theme.fg_secondary)),
        stats_slot,
    );

    if !compact {
        let current_text = match state.setup.sync_current.as_deref() {
            Some(c) => format!("Latest loaded: {c}"),
            None => "Connecting to catalog sources...".to_string(),
        };
        frame.render_widget(
            Paragraph::new(truncate_cells(&current_text, w))
                .alignment(Alignment::Center)
                .style(Style::default().fg(state.theme.fg_muted)),
            rows[5],
        );
    }

    let btn_w: u16 = 25u16.min(btn_slot.width);
    let btn_x = btn_slot.x + btn_slot.width.saturating_sub(btn_w) / 2;
    let btn_rect = Rect::new(
        btn_x,
        btn_slot.y,
        btn_w,
        if compact { 1 } else { btn_slot.height.min(3) },
    );
    hit_map.register(btn_rect, HitTarget::ActionButton("setup_skip_sync"));

    if compact {
        frame.render_widget(
            Paragraph::new("▸ [ Skip & Open Now ]")
                .alignment(Alignment::Center)
                .style(primary_button_style(&state.theme, true)),
            btn_rect,
        );
    } else {
        render_framed_button(
            frame,
            btn_rect,
            "▸ Skip & Open Now",
            &state.theme,
            true,
            true,
        );
    }
}

fn render_spacious(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    hit_map: &mut LayoutHitMap,
) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // top breathing room
            Constraint::Length(2), // intro copy
            Constraint::Length(1), // spacer
            Constraint::Length(5), // Games folder (label + hint + 3-line input/button)
            Constraint::Length(1), // spacer
            Constraint::Length(5), // BIOS folder (label + hint + 3-line input/button)
            Constraint::Length(1), // error line (or spacer)
            Constraint::Length(3), // Save & Continue / Cancel buttons
        ])
        .split(area);

    render_intro(frame, rows[1], &state.theme);

    render_folder_field(
        frame,
        rows[3],
        state,
        hit_map,
        FolderFieldCfg {
            field_idx: 0,
            title: "Games folder",
            hint: "Downloaded games will be saved here.",
            input_focus: SetupFocus::RomsInput,
            browse_focus: SetupFocus::RomsBrowse,
            browse_action: "setup_browse_roms",
        },
    );

    render_folder_field(
        frame,
        rows[5],
        state,
        hit_map,
        FolderFieldCfg {
            field_idx: 1,
            title: "BIOS folder",
            hint: "Optional BIOS files will be saved here.",
            input_focus: SetupFocus::BiosInput,
            browse_focus: SetupFocus::BiosBrowse,
            browse_action: "setup_browse_bios",
        },
    );

    render_error(frame, rows[6], state);
    render_action_buttons(frame, rows[7], state, hit_map, false);
}

fn render_compact(frame: &mut Frame<'_>, area: Rect, state: &AppState, hit_map: &mut LayoutHitMap) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2), // intro
            Constraint::Length(2), // Games folder compact
            Constraint::Length(1), // spacer
            Constraint::Length(2), // BIOS folder compact
            Constraint::Length(1), // error
            Constraint::Length(1), // 1-line buttons
        ])
        .split(area);

    render_intro(frame, rows[0], &state.theme);

    for (slot, field_idx, title, input_f, browse_f, browse_act) in [
        (
            rows[1],
            0usize,
            "Games folder",
            SetupFocus::RomsInput,
            SetupFocus::RomsBrowse,
            "setup_browse_roms",
        ),
        (
            rows[3],
            1usize,
            "BIOS folder",
            SetupFocus::BiosInput,
            SetupFocus::BiosBrowse,
            "setup_browse_bios",
        ),
    ] {
        if slot.height < 2 {
            continue;
        }
        let label_rect = Rect::new(slot.x, slot.y, slot.width, 1);
        frame.render_widget(
            Paragraph::new(title).style(
                Style::default()
                    .fg(state.theme.accent_primary)
                    .add_modifier(Modifier::BOLD),
            ),
            label_rect,
        );

        let row_rect = Rect::new(slot.x, slot.y + 1, slot.width, 1);
        let browse_w = 11u16.min(row_rect.width / 3);
        let input_w = row_rect.width.saturating_sub(browse_w + 1);
        let input_rect = Rect::new(row_rect.x, row_rect.y, input_w, 1);
        let browse_rect = Rect::new(row_rect.x + input_w + 1, row_rect.y, browse_w, 1);

        hit_map.register(input_rect, HitTarget::SettingsField(field_idx));
        hit_map.register(browse_rect, HitTarget::ActionButton(browse_act));

        let is_input_focused = state.setup.focus == input_f;
        let is_editing = is_input_focused && state.setup.editing;
        let val = field_display_text(state, field_idx, is_editing, usize::from(input_w));
        let input_style = if is_editing || is_input_focused {
            state.theme.row_selected()
        } else {
            Style::default()
                .fg(state.theme.fg_primary)
                .bg(state.theme.bg_modal)
        };
        frame.render_widget(Paragraph::new(val).style(input_style), input_rect);

        if is_editing && state.modal.is_none() {
            let scroll = state
                .setup
                .edit_input
                .visual_scroll(usize::from(input_w).saturating_sub(1).max(1));
            let rel = state
                .setup
                .edit_input
                .visual_cursor()
                .saturating_sub(scroll);
            let cx = input_rect
                .x
                .saturating_add(rel as u16)
                .min(input_rect.right().saturating_sub(1));
            frame.set_cursor_position(Position::new(cx, input_rect.y));
        }

        let browse_style = secondary_button_style(&state.theme, state.setup.focus == browse_f);
        frame.render_widget(
            Paragraph::new("[Browse…]")
                .alignment(Alignment::Center)
                .style(browse_style),
            browse_rect,
        );
    }

    render_error(frame, rows[4], state);
    render_action_buttons(frame, rows[5], state, hit_map, true);
}

fn render_intro(frame: &mut Frame<'_>, area: Rect, theme: &Theme) {
    let w = usize::from(area.width);
    let lines = vec![
        Line::from(Span::styled(
            truncate_cells("Choose where your library should be stored.", w),
            Style::default()
                .fg(theme.fg_primary)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            truncate_cells(
                "Other options use smart defaults and can be changed later in Settings (,).",
                w,
            ),
            Style::default().fg(theme.fg_secondary),
        )),
    ];
    frame.render_widget(Paragraph::new(lines).alignment(Alignment::Center), area);
}

struct FolderFieldCfg {
    field_idx: usize,
    title: &'static str,
    hint: &'static str,
    input_focus: SetupFocus,
    browse_focus: SetupFocus,
    browse_action: &'static str,
}

fn render_folder_field(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    hit_map: &mut LayoutHitMap,
    cfg: FolderFieldCfg,
) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // label
            Constraint::Length(1), // helper hint
            Constraint::Length(3), // framed input + framed Browse button
        ])
        .split(area);

    frame.render_widget(
        Paragraph::new(cfg.title).style(
            Style::default()
                .fg(state.theme.accent_primary)
                .add_modifier(Modifier::BOLD),
        ),
        rows[0],
    );
    frame.render_widget(
        Paragraph::new(truncate_cells(cfg.hint, usize::from(rows[1].width)))
            .style(Style::default().fg(state.theme.fg_muted)),
        rows[1],
    );

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Min(12),
            Constraint::Length(1),
            Constraint::Length(13),
        ])
        .split(rows[2]);

    let input_rect = cols[0];
    let browse_rect = cols[2];
    hit_map.register(input_rect, HitTarget::SettingsField(cfg.field_idx));
    hit_map.register(browse_rect, HitTarget::ActionButton(cfg.browse_action));

    let is_input_focused = state.setup.focus == cfg.input_focus;
    let is_editing = is_input_focused && state.setup.editing;
    let input_border = if is_input_focused {
        state.theme.border_focus
    } else {
        state.theme.border_subtle
    };
    let input_bg = if is_editing {
        state.theme.bg_selection
    } else {
        state.theme.bg_modal
    };
    let input_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(input_border))
        .style(Style::default().bg(input_bg));
    let input_inner = input_block.inner(input_rect);
    frame.render_widget(input_block, input_rect);

    let budget = usize::from(input_inner.width).saturating_sub(2).max(4);
    let text = field_display_text(state, cfg.field_idx, is_editing, budget);
    let text_style = if is_editing || is_input_focused {
        Style::default()
            .fg(state.theme.fg_primary)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(state.theme.fg_primary)
    };
    frame.render_widget(
        Paragraph::new(format!(" {text}")).style(text_style),
        input_inner,
    );

    if is_editing && state.modal.is_none() && input_inner.width > 1 {
        let scroll = state
            .setup
            .edit_input
            .visual_scroll(budget.saturating_sub(1).max(1));
        let rel = state
            .setup
            .edit_input
            .visual_cursor()
            .saturating_sub(scroll);
        let cx = input_inner
            .x
            .saturating_add(1)
            .saturating_add(rel as u16)
            .min(input_inner.right().saturating_sub(1));
        frame.set_cursor_position(Position::new(cx, input_inner.y));
    }

    let browse_focused = state.setup.focus == cfg.browse_focus;
    render_framed_button(
        frame,
        browse_rect,
        "Browse…",
        &state.theme,
        browse_focused,
        false,
    );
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
    compact: bool,
) {
    let save_w: u16 = 23;
    let gap_w: u16 = 2;
    let cancel_w: u16 = 12;
    let total_w = save_w + gap_w + cancel_w;
    let start_x = area.x + area.width.saturating_sub(total_w) / 2;
    let h = if compact { 1 } else { area.height.min(3) };

    let save_rect = Rect::new(start_x, area.y, save_w.min(area.width), h);
    let cancel_x = start_x.saturating_add(save_w + gap_w);
    let cancel_rect = Rect::new(
        cancel_x,
        area.y,
        cancel_w.min(area.right().saturating_sub(cancel_x)),
        h,
    );

    hit_map.register(save_rect, HitTarget::ActionButton("setup_save"));
    if cancel_rect.width >= 6 {
        hit_map.register(cancel_rect, HitTarget::ActionButton("setup_cancel"));
    }

    let save_focused = state.setup.focus == SetupFocus::SaveButton && !state.setup.editing;
    let cancel_focused = state.setup.focus == SetupFocus::CancelButton && !state.setup.editing;

    if compact {
        let save_label = if save_focused {
            "▸ [ Save & Continue ]"
        } else {
            "  [ Save & Continue ]"
        };
        let cancel_label = if cancel_focused {
            "▸ [Cancel]"
        } else {
            "  [Cancel]"
        };
        frame.render_widget(
            Paragraph::new(save_label)
                .alignment(Alignment::Center)
                .style(primary_button_style(&state.theme, save_focused)),
            save_rect,
        );
        if cancel_rect.width >= 6 {
            frame.render_widget(
                Paragraph::new(cancel_label)
                    .alignment(Alignment::Center)
                    .style(secondary_button_style(&state.theme, cancel_focused)),
                cancel_rect,
            );
        }
    } else {
        render_framed_button(
            frame,
            save_rect,
            if save_focused {
                "▸ Save & Continue"
            } else {
                "Save & Continue"
            },
            &state.theme,
            save_focused,
            true,
        );
        if cancel_rect.width >= 6 {
            render_framed_button(
                frame,
                cancel_rect,
                if cancel_focused {
                    "▸ Cancel"
                } else {
                    "Cancel"
                },
                &state.theme,
                cancel_focused,
                false,
            );
        }
    }
}

fn render_framed_button(
    frame: &mut Frame<'_>,
    rect: Rect,
    label: &str,
    theme: &Theme,
    focused: bool,
    primary: bool,
) {
    let (border_fg, bg, text_style) = if primary && focused {
        (
            theme.accent_primary,
            theme.bg_selection,
            primary_button_style(theme, true),
        )
    } else if focused {
        (
            theme.border_focus,
            theme.bg_selection,
            secondary_button_style(theme, true),
        )
    } else if primary {
        (
            theme.accent_primary,
            theme.bg_modal,
            primary_button_style(theme, false),
        )
    } else {
        (
            theme.border_subtle,
            theme.bg_modal,
            secondary_button_style(theme, false),
        )
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_fg))
        .style(Style::default().bg(bg));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    frame.render_widget(
        Paragraph::new(label)
            .alignment(Alignment::Center)
            .style(text_style),
        inner,
    );
}

fn primary_button_style(theme: &Theme, focused: bool) -> Style {
    if theme.tier == ColorTier::NoColor {
        if focused {
            Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else {
            Style::default().add_modifier(Modifier::BOLD)
        }
    } else if focused {
        Style::default()
            .fg(theme.accent_primary)
            .bg(theme.bg_selection)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(theme.accent_primary)
            .add_modifier(Modifier::BOLD)
    }
}

fn secondary_button_style(theme: &Theme, focused: bool) -> Style {
    if theme.tier == ColorTier::NoColor {
        if focused {
            Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else {
            Style::default()
        }
    } else if focused {
        Style::default()
            .fg(theme.fg_primary)
            .bg(theme.bg_selection)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.fg_secondary)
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
