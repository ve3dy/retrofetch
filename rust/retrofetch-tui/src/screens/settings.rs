//! Settings Editor screen with lossless `config.yml` save and visual Directory Picker trigger.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use retrofetch_core::config::TorrentMode;

use crate::chrome::clamp_scroll;
use crate::format::truncate_cells;
use crate::hit_map::{HitTarget, LayoutHitMap, PaneId, ScrollAreaId};
use crate::state::AppState;

/// Total number of editable settings fields.
pub const SETTINGS_FIELD_COUNT: usize = 10;

/// Metadata describing each settings field row.
#[derive(Debug, Clone, Copy)]
pub struct SettingsFieldSpec {
    pub label: &'static str,
    pub is_dir: bool,
    pub is_toggle: bool,
    pub help: &'static str,
}

/// Ordered specification of all 10 settings fields.
pub const SETTINGS_FIELDS: [SettingsFieldSpec; SETTINGS_FIELD_COUNT] = [
    SettingsFieldSpec {
        label: "ROMs Root",
        is_dir: true,
        is_toggle: false,
        help: "Root directory where console ROM folders are stored (press o to browse).",
    },
    SettingsFieldSpec {
        label: "BIOS Root",
        is_dir: true,
        is_toggle: false,
        help: "Root directory for explicit opt-in BIOS/firmware downloads (press o to browse).",
    },
    SettingsFieldSpec {
        label: "Cache Dir",
        is_dir: true,
        is_toggle: false,
        help: "Directory for versioned wantlist caches and DAT files (press o to browse).",
    },
    SettingsFieldSpec {
        label: "Default Limit",
        is_dir: false,
        is_toggle: false,
        help: "Default top-N games per console (1..=1000).",
    },
    SettingsFieldSpec {
        label: "Max Concurrent",
        is_dir: false,
        is_toggle: false,
        help: "Maximum simultaneous downloads (1..=16).",
    },
    SettingsFieldSpec {
        label: "Max Game Size (GB)",
        is_dir: false,
        is_toggle: false,
        help: "Optional per-game size cap in GB (leave blank for unlimited).",
    },
    SettingsFieldSpec {
        label: "Extract Archives",
        is_dir: false,
        is_toggle: true,
        help: "Opt-in extraction of downloaded archives (default: off).",
    },
    SettingsFieldSpec {
        label: "Torrent Mode",
        is_dir: false,
        is_toggle: true,
        help: "Cycle local qBittorrent integration: managed / existing / disabled.",
    },
    SettingsFieldSpec {
        label: "qBittorrent URL",
        is_dir: false,
        is_toggle: false,
        help: "Loopback-only qBittorrent WebUI URL (e.g. http://127.0.0.1:8080).",
    },
    SettingsFieldSpec {
        label: "Region Priority",
        is_dir: false,
        is_toggle: false,
        help: "Comma-separated 1G1R region preference (e.g. USA, World, Europe, Japan).",
    },
];

/// Format the current value of settings field `idx`.
#[must_use]
pub fn format_field_value(values: &crate::backend::SettingsValues, idx: usize) -> String {
    match idx {
        0 => values.roms_root.display().to_string(),
        1 => values.bios_root.display().to_string(),
        2 => values.cache_dir.display().to_string(),
        3 => values.default_limit.to_string(),
        4 => values.max_concurrent_downloads.to_string(),
        5 => values
            .max_game_size_gb
            .map(|v| format!("{v}"))
            .unwrap_or_else(|| "unlimited".to_string()),
        6 => if values.extract_archives {
            "enabled"
        } else {
            "disabled"
        }
        .to_string(),
        7 => match values.torrent_mode {
            TorrentMode::Managed => "managed",
            TorrentMode::Existing => "existing",
            TorrentMode::Disabled => "disabled",
        }
        .to_string(),
        8 => values.qbittorrent_url.clone(),
        9 => values.region_priority.join(", "),
        _ => String::new(),
    }
}

/// Bottom keybind hints for the Settings Editor screen.
#[must_use]
pub fn hints(state: &AppState) -> Vec<(&'static str, &'static str)> {
    if state.settings_ui.editing {
        vec![("Enter", "Apply"), ("Esc", "Cancel edit")]
    } else {
        vec![
            ("↑/↓", "Field"),
            ("Enter/Space", "Edit/Toggle"),
            ("o", "Browse dir"),
            ("Ctrl+S", "Save"),
            ("Esc", "Back"),
        ]
    }
}

/// Render the Settings Editor inside `area`.
pub fn render(frame: &mut Frame<'_>, area: Rect, state: &mut AppState, hit_map: &mut LayoutHitMap) {
    if area.width < 4 || area.height < 5 {
        return;
    }

    let dirty_mark = if state.settings_ui.dirty { " *" } else { "" };
    let title = format!(" Settings{dirty_mark} ");
    let block = state.theme.block_focused(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    hit_map.register(area, HitTarget::Pane(PaneId::SettingsForm));
    hit_map.register(inner, HitTarget::ScrollArea(ScrollAreaId::SettingsForm));

    if inner.width == 0 || inner.height < 4 {
        return;
    }

    let has_error = state.settings_ui.error.is_some();
    let constraints = if has_error {
        vec![
            Constraint::Min(1),    // Fields list
            Constraint::Length(1), // Validation error
            Constraint::Length(1), // Field help
            Constraint::Length(1), // Save / Browse buttons
        ]
    } else {
        vec![
            Constraint::Min(1),    // Fields list
            Constraint::Length(1), // Field help
            Constraint::Length(1), // Save / Browse buttons
        ]
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);

    let list_area = chunks[0];
    let (err_area, help_area, btn_area) = if has_error {
        (Some(chunks[1]), chunks[2], chunks[3])
    } else {
        (None, chunks[1], chunks[2])
    };

    let visible = usize::from(list_area.height);
    state.settings_ui.scroll_offset = clamp_scroll(
        state.settings_ui.selected_field,
        state.settings_ui.scroll_offset,
        visible,
        SETTINGS_FIELD_COUNT,
    );
    let scroll = state.settings_ui.scroll_offset;
    let w = usize::from(list_area.width);
    let label_w = 22usize;

    for offset in 0..visible {
        let idx = scroll + offset;
        if idx >= SETTINGS_FIELD_COUNT {
            break;
        }
        let spec = SETTINGS_FIELDS[idx];
        let is_selected = idx == state.settings_ui.selected_field;
        let is_editing = is_selected && state.settings_ui.editing;
        let row_rect = Rect::new(list_area.x, list_area.y + offset as u16, list_area.width, 1);
        hit_map.register(row_rect, HitTarget::SettingsField(idx));

        let row_style = if is_selected {
            state.theme.row_selected()
        } else {
            state.theme.row_normal()
        };

        let marker = if is_selected { "▸ " } else { "  " };
        let val_budget = w.saturating_sub(label_w + 14).max(8);
        let val_str = if is_editing {
            let v = state.settings_ui.edit_input.value();
            let s = state
                .settings_ui
                .edit_input
                .visual_scroll(val_budget.saturating_sub(1));
            let sliced: String = v.chars().skip(s).collect();
            truncate_cells(&sliced, val_budget)
        } else {
            truncate_cells(
                &format_field_value(&state.settings_ui.values, idx),
                val_budget,
            )
        };

        let browse_hint = if spec.is_dir { " [o: Browse]" } else { "" };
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
            Span::styled(
                browse_hint,
                if is_selected {
                    row_style
                } else {
                    Style::default().fg(state.theme.fg_muted)
                },
            ),
        ]);
        frame.render_widget(Paragraph::new(line).style(row_style), row_rect);

        if is_editing && state.modal.is_none() {
            let s = state
                .settings_ui
                .edit_input
                .visual_scroll(val_budget.saturating_sub(1));
            let cursor_rel = state
                .settings_ui
                .edit_input
                .visual_cursor()
                .saturating_sub(s);
            let cx = row_rect
                .x
                .saturating_add(label_w as u16)
                .saturating_add(cursor_rel as u16)
                .min(row_rect.right().saturating_sub(1));
            frame.set_cursor_position(Position::new(cx, row_rect.y));
        }
    }

    if let (Some(ea), Some(err)) = (err_area, state.settings_ui.error.as_deref()) {
        frame.render_widget(
            Paragraph::new(truncate_cells(&format!(" ✗ {err}"), usize::from(ea.width)))
                .style(Style::default().fg(state.theme.status_failed)),
            ea,
        );
    }

    let help = SETTINGS_FIELDS
        .get(state.settings_ui.selected_field)
        .map(|s| s.help)
        .unwrap_or("");
    frame.render_widget(
        Paragraph::new(truncate_cells(
            &format!(" {help}"),
            usize::from(help_area.width),
        ))
        .style(Style::default().fg(state.theme.fg_secondary)),
        help_area,
    );

    let save_btn = "[Ctrl+S: Save Settings]";
    let browse_btn = "[o: Browse Directory]";
    let save_w = save_btn.len() as u16;
    if btn_area.x.saturating_add(save_w + 1) <= btn_area.right() {
        hit_map.register(
            Rect::new(btn_area.x + 1, btn_area.y, save_w, 1),
            HitTarget::ActionButton("save_settings"),
        );
    }
    let bx = btn_area.x.saturating_add(save_w + 3);
    let bw = browse_btn.len() as u16;
    if bx.saturating_add(bw) <= btn_area.right() {
        hit_map.register(
            Rect::new(bx, btn_area.y, bw, 1),
            HitTarget::ActionButton("browse_settings_dir"),
        );
    }

    let line = Line::from(vec![
        Span::raw(" "),
        Span::styled(
            save_btn,
            if state.settings_ui.dirty {
                state.theme.pill_accent()
            } else {
                state.theme.pill_info()
            },
        ),
        Span::raw("  "),
        Span::styled(browse_btn, Style::default().fg(state.theme.fg_secondary)),
    ]);
    frame.render_widget(Paragraph::new(line), btn_area);
}
