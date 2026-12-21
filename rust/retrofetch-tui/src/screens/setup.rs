//! First-Run Setup Wizard screen with integrated Directory Picker support.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::format::truncate_cells;
use crate::hit_map::{HitTarget, LayoutHitMap};
use crate::screens::settings::{SETTINGS_FIELDS, format_field_value};
use crate::state::AppState;

/// Total steps in the First-Run Setup Wizard.
pub const SETUP_STEPS: usize = 3;

/// Field indices shown on each Setup Wizard step.
#[must_use]
pub fn step_fields(step: usize) -> &'static [usize] {
    match step {
        0 => &[0, 1, 2],    // ROMs Root, BIOS Root, Cache Dir
        1 => &[3, 4, 7, 9], // Default Limit, Max Concurrent, Torrent Mode, Region Priority
        _ => &[],           // Review & Finish
    }
}

/// Bottom keybind hints for the First-Run Setup Wizard.
#[must_use]
pub fn hints(state: &AppState) -> Vec<(&'static str, &'static str)> {
    if state.setup.editing {
        vec![("Enter", "Apply"), ("Esc", "Cancel")]
    } else if state.setup.step + 1 >= SETUP_STEPS {
        vec![("Enter", "Finish setup"), ("b", "Back"), ("Ctrl+C", "Quit")]
    } else {
        vec![
            ("j/k", "Field"),
            ("Enter", "Edit/Toggle"),
            ("o", "Browse dir"),
            ("n", "Next step"),
            ("b", "Back"),
        ]
    }
}

/// Render the First-Run Setup Wizard inside `area`.
pub fn render(frame: &mut Frame<'_>, area: Rect, state: &AppState, hit_map: &mut LayoutHitMap) {
    if area.width < 4 || area.height < 6 {
        return;
    }

    let step = state.setup.step.min(SETUP_STEPS - 1);
    let step_title = match step {
        0 => "Step 1/3 — Library Directories",
        1 => "Step 2/3 — Download Preferences",
        _ => "Step 3/3 — Review & Create config.yml",
    };
    let block = state
        .theme
        .block_focused(format!(" First-Run Setup · {step_title} "));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height < 4 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2), // Welcome / step subtitle
            Constraint::Min(1),    // Step body
            Constraint::Length(1), // Error line (if any)
            Constraint::Length(1), // Action buttons
        ])
        .split(inner);

    let intro = match step {
        0 => {
            " Choose where Retrofetch stores ROMs, BIOS files, and caches. Press o on any path to open the visual Directory Picker."
        }
        1 => {
            " Configure default download limits, concurrency, torrent mode, and 1G1R region priority."
        }
        _ => {
            " Review your configuration below and press Enter (or click Finish) to write config.yml and open Retrofetch."
        }
    };
    frame.render_widget(
        Paragraph::new(truncate_cells(intro, usize::from(chunks[0].width)))
            .style(Style::default().fg(state.theme.fg_secondary)),
        chunks[0],
    );

    let body = chunks[1];
    let fields = step_fields(step);
    let w = usize::from(body.width);

    if fields.is_empty() {
        // Step 2: Review summary
        let summary_indices = [0usize, 1, 2, 3, 4, 7, 9];
        let lines: Vec<Line<'_>> = summary_indices
            .iter()
            .map(|&idx| {
                let spec = SETTINGS_FIELDS[idx];
                let val = format_field_value(&state.setup.values, idx);
                Line::from(vec![
                    Span::styled(
                        format!("  {:<20} ", spec.label),
                        Style::default()
                            .fg(state.theme.fg_secondary)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        truncate_cells(&val, w.saturating_sub(24)),
                        Style::default().fg(state.theme.fg_primary),
                    ),
                ])
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), body);
    } else {
        for (row_pos, &field_idx) in fields.iter().enumerate() {
            if row_pos >= usize::from(body.height) {
                break;
            }
            let spec = SETTINGS_FIELDS[field_idx];
            let is_selected = row_pos == state.setup.selected_field;
            let is_editing = is_selected && state.setup.editing;
            let row_rect = Rect::new(body.x, body.y + row_pos as u16, body.width, 1);
            hit_map.register(row_rect, HitTarget::SettingsField(row_pos));

            let row_style = if is_selected {
                state.theme.row_selected()
            } else {
                state.theme.row_normal()
            };
            let marker = if is_selected { "▸ " } else { "  " };
            let val_budget = w.saturating_sub(36).max(8);
            let val_str = if is_editing {
                let v = state.setup.edit_input.value();
                let s = state
                    .setup
                    .edit_input
                    .visual_scroll(val_budget.saturating_sub(1));
                let sliced: String = v.chars().skip(s).collect();
                truncate_cells(&sliced, val_budget)
            } else {
                truncate_cells(
                    &format_field_value(&state.setup.values, field_idx),
                    val_budget,
                )
            };
            let browse = if spec.is_dir { " [o: Browse]" } else { "" };

            let line = Line::from(vec![
                Span::styled(format!("{marker}{:<20}", spec.label), row_style),
                Span::styled(
                    val_str,
                    if is_editing {
                        state.theme.pill_accent()
                    } else {
                        row_style
                    },
                ),
                Span::styled(browse, Style::default().fg(state.theme.fg_muted)),
            ]);
            frame.render_widget(Paragraph::new(line).style(row_style), row_rect);

            if is_editing && state.modal.is_none() {
                let s = state
                    .setup
                    .edit_input
                    .visual_scroll(val_budget.saturating_sub(1));
                let cursor_rel = state.setup.edit_input.visual_cursor().saturating_sub(s);
                let cx = row_rect
                    .x
                    .saturating_add(22)
                    .saturating_add(cursor_rel as u16)
                    .min(row_rect.right().saturating_sub(1));
                frame.set_cursor_position(Position::new(cx, row_rect.y));
            }
        }
    }

    if let Some(err) = state.setup.error.as_deref() {
        frame.render_widget(
            Paragraph::new(truncate_cells(
                &format!(" ✗ {err}"),
                usize::from(chunks[2].width),
            ))
            .style(Style::default().fg(state.theme.status_failed)),
            chunks[2],
        );
    }

    let btn_area = chunks[3];
    let back_btn = "[b: Back]";
    let next_btn = if step + 1 >= SETUP_STEPS {
        "[Enter: Finish Setup]"
    } else {
        "[n: Next Step]"
    };
    let mut x = btn_area.x + 1;
    if step > 0 {
        let bw = back_btn.len() as u16;
        if x.saturating_add(bw) <= btn_area.right() {
            hit_map.register(
                Rect::new(x, btn_area.y, bw, 1),
                HitTarget::ActionButton("setup_back"),
            );
        }
        x = x.saturating_add(bw + 2);
    }
    let nw = next_btn.len() as u16;
    if x.saturating_add(nw) <= btn_area.right() {
        hit_map.register(
            Rect::new(x, btn_area.y, nw, 1),
            HitTarget::ActionButton("setup_next"),
        );
    }

    let mut spans = vec![Span::raw(" ")];
    if step > 0 {
        spans.push(Span::styled(
            back_btn,
            Style::default().fg(state.theme.fg_secondary),
        ));
        spans.push(Span::raw("  "));
    }
    spans.push(Span::styled(next_btn, state.theme.pill_accent()));
    frame.render_widget(Paragraph::new(Line::from(spans)), btn_area);
}
