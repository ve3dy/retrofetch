//! Home Console Command Center: two-column master-detail console rail + cache-first wantlist preview.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use retrofetch_core::config::{class_full_label, class_short_label, class_size_hint};

use crate::backend::CatalogStatus;
use crate::chrome::{clamp_scroll, is_wide, spinner_frame};
use crate::format::truncate_cells;
use crate::hit_map::{HitTarget, LayoutHitMap, PaneId, ScrollAreaId};
use crate::state::{AppState, ClassFilter, HomePane, ListFilter};

/// Bottom keybind bar hints for the Home screen.
#[must_use]
pub fn hints(state: &AppState) -> Vec<(&'static str, &'static str)> {
    if state.home.filter_active {
        vec![
            ("Enter/Esc", "Done filter"),
            ("Ctrl+U", "Clear"),
            ("Ctrl+K", "Omni-search"),
        ]
    } else {
        vec![
            ("↑/↓", "Move"),
            ("Tab", "Pane"),
            ("Enter", "Open"),
            ("c", "Type"),
            ("l", "List"),
            ("r", "Fetch"),
            ("/", "Filter"),
            ("d", "Download"),
            ("?", "Help"),
        ]
    }
}

/// Render the Home Console Command Center inside `area`.
pub fn render(frame: &mut Frame<'_>, area: Rect, state: &mut AppState, hit_map: &mut LayoutHitMap) {
    if area.width < 4 || area.height < 4 {
        return;
    }

    if is_wide(area) {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
            .split(area);
        render_console_rail(frame, cols[0], state, hit_map);
        render_preview_pane(frame, cols[1], state, hit_map);
    } else {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
            .split(area);
        render_console_rail(frame, rows[0], state, hit_map);
        render_preview_pane(frame, rows[1], state, hit_map);
    }
}

fn render_console_rail(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut AppState,
    hit_map: &mut LayoutHitMap,
) {
    let focused = state.home.focus_pane == HomePane::Rail;
    let total = state.home.filtered_consoles.len();
    let all_total = state.consoles.len();
    let with_lists = state
        .consoles
        .iter()
        .filter(|c| c.catalog_status.has_list())
        .count();

    let mut active_tags: Vec<&'static str> = Vec::new();
    if state.home.class_filter != ClassFilter::All {
        active_tags.push(state.home.class_filter.label());
    }
    if state.home.list_filter != ListFilter::All {
        active_tags.push(state.home.list_filter.label());
    }
    let has_text_query = !state.home.filter_input.value().trim().is_empty();
    let title = if active_tags.is_empty() && !has_text_query {
        format!(" Consoles ({all_total} · {with_lists} lists) ")
    } else if active_tags.is_empty() {
        format!(" Consoles ({total}/{all_total}) ")
    } else {
        format!(
            " Consoles ({total}/{all_total} · {}) ",
            active_tags.join(" · ")
        )
    };

    let block = if focused {
        state.theme.block_focused(title)
    } else {
        state.theme.block_unfocused(title)
    };
    let inner = block.inner(area);
    frame.render_widget(block, area);
    hit_map.register(area, HitTarget::Pane(PaneId::ConsoleRail));
    hit_map.register(inner, HitTarget::ScrollArea(ScrollAreaId::ConsoleList));

    if inner.width == 0 || inner.height < 2 {
        return;
    }

    let list_area = if inner.height >= 4 {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // Media type filter chips
                Constraint::Length(1), // Game-list availability filter chips
                Constraint::Length(1), // Inline filter bar
                Constraint::Min(1),    // Console list
            ])
            .split(inner);
        render_type_chips(frame, chunks[0], state, hit_map);
        render_list_chips(frame, chunks[1], state, hit_map);
        render_rail_filter(frame, chunks[2], state, hit_map);
        chunks[3]
    } else if inner.height == 3 {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .split(inner);
        render_type_chips(frame, chunks[0], state, hit_map);
        render_rail_filter(frame, chunks[1], state, hit_map);
        chunks[2]
    } else {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(1)])
            .split(inner);
        render_rail_filter(frame, chunks[0], state, hit_map);
        chunks[1]
    };

    let visible = usize::from(list_area.height);
    if visible == 0 {
        return;
    }

    if total == 0 {
        let msg = if state.consoles.is_empty() {
            " Loading consoles…"
        } else {
            " No matching consoles (Esc to reset)."
        };
        let empty = Paragraph::new(Line::from(Span::styled(
            truncate_cells(msg, usize::from(list_area.width)),
            Style::default().fg(state.theme.fg_muted),
        )));
        frame.render_widget(empty, list_area);
        return;
    }

    state.home.console_scroll = clamp_scroll(
        state.home.selected_console,
        state.home.console_scroll,
        visible,
        total,
    );

    let scroll = state.home.console_scroll;
    let width = usize::from(list_area.width);
    let show_full_tier = width >= 50;
    let show_games_word = width >= 58;

    for row_offset in 0..visible {
        let filtered_idx = scroll + row_offset;
        if filtered_idx >= total {
            break;
        }
        let console_idx = state.home.filtered_consoles[filtered_idx];
        let console = &state.consoles[console_idx];
        let is_selected = filtered_idx == state.home.selected_console;
        let queued_count = state.queued_count_for_console(&console.shortname);

        let row_rect = Rect::new(
            list_area.x,
            list_area.y + row_offset as u16,
            list_area.width,
            1,
        );
        hit_map.register(row_rect, HitTarget::ConsoleRow(filtered_idx));

        let marker = if is_selected { "▸ " } else { "  " };
        let status_glyph = console.catalog_status.glyph();

        let tier_raw = class_short_label(&console.class);
        let tier_col = if show_full_tier {
            format!("{tier_raw:<9}")
        } else {
            let short = match tier_raw {
                "Cartridge" => "Cart",
                "Modern" => "Mod",
                other => other,
            };
            format!("{short:<4}")
        };

        let list_raw = match console.catalog_status {
            CatalogStatus::HasList => {
                if console.local_count > 0 {
                    format!("{}/{}", console.verified_count, console.target_count)
                } else if show_games_word {
                    if console.target_count == 1 {
                        "1 game".to_string()
                    } else {
                        format!("{} games", console.target_count)
                    }
                } else {
                    format!("{}", console.target_count)
                }
            }
            CatalogStatus::NotFetched
                if state.catalog_sync.active && state.catalog_sync.unloaded_remaining > 0 =>
            {
                format!("{} loading", spinner_frame(state.tick_count))
            }
            CatalogStatus::NotFetched => "online".to_string(),
            CatalogStatus::Empty => "no list".to_string(),
            CatalogStatus::NoSources => "no src".to_string(),
        };
        let list_col_w = if show_games_word { 10 } else { 8 };
        let list_col = format!("{list_raw:>list_col_w$}");

        let queued_tag = if queued_count > 0 {
            format!(" ★{queued_count}")
        } else {
            String::new()
        };

        // Prefix: "▸ ● " (4 cells); right side: " {tier_col} {list_col}{queued_tag} "
        let suffix_w = 1
            + unicode_width::UnicodeWidthStr::width(tier_col.as_str())
            + 1
            + unicode_width::UnicodeWidthStr::width(list_col.as_str())
            + unicode_width::UnicodeWidthStr::width(queued_tag.as_str())
            + 1;
        let name_budget = width.saturating_sub(4 + suffix_w);
        let label = format!("{} · {}", console.shortname, console.display_name);
        let truncated_label = truncate_cells(&label, name_budget);
        let label_w = unicode_width::UnicodeWidthStr::width(truncated_label.as_str());
        let pad = name_budget.saturating_sub(label_w);

        let row_style = if is_selected {
            state.theme.row_selected()
        } else if !console.available {
            Style::default().fg(state.theme.fg_muted)
        } else {
            state.theme.row_normal()
        };

        let glyph_style = if is_selected {
            row_style
        } else {
            match console.catalog_status {
                CatalogStatus::HasList => Style::default().fg(state.theme.status_verified),
                CatalogStatus::NotFetched if state.catalog_sync.active => {
                    Style::default().fg(state.theme.accent_info)
                }
                CatalogStatus::NotFetched => Style::default().fg(state.theme.fg_secondary),
                CatalogStatus::Empty => Style::default().fg(state.theme.status_unverified),
                CatalogStatus::NoSources => Style::default().fg(state.theme.status_failed),
            }
        };

        let tier_style = if is_selected {
            row_style
        } else {
            match console.class.trim().to_ascii_uppercase().as_str() {
                "B" => Style::default().fg(state.theme.accent_info),
                "C" => Style::default().fg(state.theme.accent_primary),
                _ => Style::default().fg(state.theme.fg_secondary),
            }
        };

        let list_style = if is_selected {
            row_style
        } else {
            match console.catalog_status {
                CatalogStatus::HasList if console.verified_count > 0 => {
                    Style::default().fg(state.theme.status_verified)
                }
                CatalogStatus::HasList => Style::default().fg(state.theme.fg_primary),
                CatalogStatus::NotFetched if state.catalog_sync.active => {
                    Style::default().fg(state.theme.accent_info)
                }
                CatalogStatus::NotFetched => Style::default().fg(state.theme.fg_secondary),
                CatalogStatus::Empty => Style::default().fg(state.theme.status_unverified),
                CatalogStatus::NoSources => Style::default().fg(state.theme.status_failed),
            }
        };

        let mut spans = vec![
            Span::styled(marker, row_style),
            Span::styled(format!("{status_glyph} "), glyph_style),
            Span::styled(truncated_label, row_style),
            Span::styled(" ".repeat(pad + 1), row_style),
            Span::styled(tier_col, tier_style),
            Span::styled(" ", row_style),
            Span::styled(list_col, list_style),
        ];

        if !queued_tag.is_empty() {
            let q_style = if is_selected {
                row_style
            } else {
                state.theme.pill_accent()
            };
            spans.push(Span::styled(queued_tag, q_style));
        }
        spans.push(Span::styled(" ", row_style));

        frame.render_widget(Paragraph::new(Line::from(spans)).style(row_style), row_rect);
    }
}

fn render_chip_bar(
    frame: &mut Frame<'_>,
    area: Rect,
    prefix: &str,
    chips: &[(String, String, bool, &'static str)],
    state: &AppState,
    hit_map: &mut LayoutHitMap,
) {
    let avail = usize::from(area.width);
    let prefix_w = unicode_width::UnicodeWidthStr::width(prefix);
    let counted_w: usize = chips
        .iter()
        .map(|(counted, _, _, _)| unicode_width::UnicodeWidthStr::width(counted.as_str()) + 3)
        .sum();
    let plain_w: usize = chips
        .iter()
        .map(|(_, plain, _, _)| unicode_width::UnicodeWidthStr::width(plain.as_str()) + 3)
        .sum();

    let (show_prefix, show_counts) = if prefix_w + counted_w <= avail {
        (true, true)
    } else if counted_w < avail {
        (false, true)
    } else if prefix_w + plain_w <= avail {
        (true, false)
    } else {
        (false, false)
    };

    let mut x = area.x;
    let mut spans = Vec::with_capacity(chips.len() * 2 + 1);
    if show_prefix {
        spans.push(Span::styled(
            prefix,
            Style::default().fg(state.theme.fg_secondary),
        ));
        x = x.saturating_add(prefix_w as u16);
    } else {
        spans.push(Span::raw(" "));
        x = x.saturating_add(1);
    }

    for (counted, plain, active, btn_id) in chips {
        let label = if show_counts { counted } else { plain };
        let text = format!("[{label}]");
        let w = unicode_width::UnicodeWidthStr::width(text.as_str()) as u16;
        if x.saturating_add(w) <= area.right() {
            hit_map.register(Rect::new(x, area.y, w, 1), HitTarget::ActionButton(btn_id));
        }
        x = x.saturating_add(w + 1);

        let style = if *active {
            state.theme.pill_accent()
        } else {
            Style::default().fg(state.theme.fg_muted)
        };
        spans.push(Span::styled(text, style));
        spans.push(Span::raw(" "));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_type_chips(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    hit_map: &mut LayoutHitMap,
) {
    let (all_n, cart_n, disc_n, modern_n) = state.home_type_counts();
    let chips = [
        (
            format!("All {all_n}"),
            "All".to_string(),
            state.home.class_filter == ClassFilter::All,
            "class_all",
        ),
        (
            format!("Cartridge {cart_n}"),
            "Cartridge".to_string(),
            state.home.class_filter == ClassFilter::A,
            "class_a",
        ),
        (
            format!("Disc {disc_n}"),
            "Disc".to_string(),
            state.home.class_filter == ClassFilter::B,
            "class_b",
        ),
        (
            format!("Modern {modern_n}"),
            "Modern".to_string(),
            state.home.class_filter == ClassFilter::C,
            "class_c",
        ),
    ];
    render_chip_bar(frame, area, " Type: ", &chips, state, hit_map);
}

fn render_list_chips(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    hit_map: &mut LayoutHitMap,
) {
    let (all_n, has_n, no_n) = state.home_list_counts();
    let pending_label = if state.catalog_sync.active && state.catalog_sync.unloaded_remaining > 0 {
        "Pending"
    } else {
        "Not loaded"
    };
    let chips = [
        (
            format!("All {all_n}"),
            "All".to_string(),
            state.home.list_filter == ListFilter::All,
            "list_all",
        ),
        (
            format!("Loaded {has_n}"),
            "Loaded".to_string(),
            state.home.list_filter == ListFilter::HasList,
            "list_has",
        ),
        (
            format!("{pending_label} {no_n}"),
            pending_label.to_string(),
            state.home.list_filter == ListFilter::NoList,
            "list_none",
        ),
    ];
    render_chip_bar(frame, area, " List: ", &chips, state, hit_map);
}

fn render_rail_filter(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    hit_map: &mut LayoutHitMap,
) {
    hit_map.register(area, HitTarget::Pane(PaneId::FilterInput));
    let prefix = " / ";
    let val = state.home.filter_input.value();
    let avail = usize::from(area.width).saturating_sub(prefix.len());

    let (display, style) = if val.is_empty() && !state.home.filter_active {
        (
            truncate_cells("Filter name or type (cartridge/disc/modern)… (/)", avail),
            Style::default().fg(state.theme.fg_muted),
        )
    } else {
        let scroll = state
            .home
            .filter_input
            .visual_scroll(avail.saturating_sub(1));
        let sliced: String = val.chars().skip(scroll).collect();
        (
            truncate_cells(&sliced, avail),
            Style::default().fg(state.theme.fg_primary),
        )
    };

    let prefix_style = if state.home.filter_active {
        state.theme.pill_accent()
    } else {
        Style::default().fg(state.theme.fg_secondary)
    };

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(prefix, prefix_style),
            Span::styled(display, style),
        ])),
        area,
    );

    if state.home.filter_active && state.modal.is_none() {
        let scroll = state
            .home
            .filter_input
            .visual_scroll(avail.saturating_sub(1));
        let cursor_rel = state
            .home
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

fn render_preview_pane(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut AppState,
    hit_map: &mut LayoutHitMap,
) {
    let focused = state.home.focus_pane == HomePane::Preview;
    let selected_console = state.selected_home_console().cloned();
    let title = match &selected_console {
        Some(c) => format!(" {} · {} ", c.display_name, class_full_label(&c.class)),
        None => " Wantlist Preview ".to_string(),
    };

    let block = if focused {
        state.theme.block_focused(title)
    } else {
        state.theme.block_unfocused(title)
    };
    let inner = block.inner(area);
    frame.render_widget(block, area);
    hit_map.register(area, HitTarget::Pane(PaneId::PreviewPane));
    hit_map.register(inner, HitTarget::ScrollArea(ScrollAreaId::PreviewList));

    if inner.width == 0 || inner.height < 2 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Metadata / cache age strip
            Constraint::Min(1),    // Preview rows
            Constraint::Length(1), // Quick action buttons
        ])
        .split(inner);

    // 1. Metadata line
    let meta = match &selected_console {
        Some(c) if c.catalog_status.has_list() => {
            let age = state
                .home
                .preview_cache_age
                .as_deref()
                .or(c.cache_age_label.as_deref())
                .unwrap_or("cached");
            let size_hint = class_size_hint(&c.class);
            if size_hint.is_empty() {
                format!(
                    " Games: {} · Local: {} · Verified: {} · Cache: {}",
                    c.target_count, c.local_count, c.verified_count, age
                )
            } else {
                format!(
                    " Games: {} · Local: {} · Verified: {} · Cache: {} · {}",
                    c.target_count, c.local_count, c.verified_count, age, size_hint
                )
            }
        }
        Some(c) => {
            let size_hint = class_size_hint(&c.class);
            let tier_info = if size_hint.is_empty() {
                class_full_label(&c.class).to_string()
            } else {
                format!("{} ({size_hint})", class_full_label(&c.class))
            };
            format!(" {} · {}", c.catalog_status.description(), tier_info)
        }
        None => " Select a console to inspect its game list.".to_string(),
    };
    frame.render_widget(
        Paragraph::new(truncate_cells(&meta, usize::from(chunks[0].width)))
            .style(Style::default().fg(state.theme.fg_secondary)),
        chunks[0],
    );

    // 2. Preview rows
    let list_area = chunks[1];
    let visible = usize::from(list_area.height);
    if state.home.preview_loading {
        let w = usize::from(list_area.width);
        let mut lines = Vec::new();
        let name = selected_console
            .as_ref()
            .map(|c| c.display_name.as_str())
            .unwrap_or("console");
        lines.push(Line::from(Span::styled(
            truncate_cells(
                &format!(
                    " {} Loading game list for {name}…",
                    spinner_frame(state.tick_count)
                ),
                w,
            ),
            Style::default().fg(state.theme.accent_info),
        )));
        if let Some(c) = &selected_console
            && !c.sources.is_empty()
        {
            lines.push(Line::from(Span::styled(
                truncate_cells(&format!("   Providers: {}", c.sources.join(", ")), w),
                Style::default().fg(state.theme.fg_secondary),
            )));
        }
        frame.render_widget(Paragraph::new(lines), list_area);
    } else if state.home.preview_rows.is_empty() {
        let w = usize::from(list_area.width);
        let lines = match &selected_console {
            Some(c) => {
                let mut out = Vec::new();
                let (headline, headline_style) = match c.catalog_status {
                    CatalogStatus::NotFetched => (
                        format!(" ◌ Online game list ready to load for {}.", c.display_name),
                        Style::default().fg(state.theme.fg_primary),
                    ),
                    CatalogStatus::Empty => (
                        format!(
                            " × Last provider lookup returned 0 titles for {}.",
                            c.display_name
                        ),
                        Style::default().fg(state.theme.status_unverified),
                    ),
                    CatalogStatus::NoSources => (
                        format!(
                            " × No catalog or download providers configured for {}.",
                            c.display_name
                        ),
                        Style::default().fg(state.theme.status_failed),
                    ),
                    CatalogStatus::HasList => (
                        format!(" No cached preview rows for {}.", c.display_name),
                        Style::default().fg(state.theme.fg_muted),
                    ),
                };
                out.push(Line::from(Span::styled(
                    truncate_cells(&headline, w),
                    headline_style,
                )));
                if !c.sources.is_empty() {
                    out.push(Line::from(Span::styled(
                        truncate_cells(&format!("   Providers: {}", c.sources.join(", ")), w),
                        Style::default().fg(state.theme.fg_secondary),
                    )));
                }
                if c.available {
                    out.push(Line::from(Span::styled(
                        truncate_cells(
                            "   Press Enter to fetch & browse catalog, or r to load preview here.",
                            w,
                        ),
                        Style::default().fg(state.theme.accent_info),
                    )));
                }
                out
            }
            None => vec![Line::from(Span::styled(
                truncate_cells(" No console selected.", w),
                Style::default().fg(state.theme.fg_muted),
            ))],
        };
        frame.render_widget(Paragraph::new(lines), list_area);
    } else if visible > 0 {
        let total = state.home.preview_rows.len();
        state.home.preview_scroll = clamp_scroll(
            state.home.preview_selected,
            state.home.preview_scroll,
            visible,
            total,
        );
        let scroll = state.home.preview_scroll;
        let console_name = selected_console
            .as_ref()
            .map(|c| c.shortname.as_str())
            .unwrap_or("");
        let width = usize::from(list_area.width);

        for row_offset in 0..visible {
            let idx = scroll + row_offset;
            if idx >= total {
                break;
            }
            let row = &state.home.preview_rows[idx];
            let is_selected = focused && idx == state.home.preview_selected;
            let queued = state.is_queued(console_name, &row.title);
            let row_rect = Rect::new(
                list_area.x,
                list_area.y + row_offset as u16,
                list_area.width,
                1,
            );
            hit_map.register(row_rect, HitTarget::PreviewRow(idx));

            let effective_status = if queued {
                crate::theme::StatusKind::Queued
            } else {
                row.status
            };
            let (glyph, _, badge_style) = state.theme.status_badge(effective_status);
            let row_style = if is_selected {
                state.theme.row_selected()
            } else {
                state.theme.row_normal()
            };

            let prefix = format!(" {glyph} {:>3}. ", row.rank);
            let region = if row.region.is_empty() {
                String::new()
            } else {
                format!(" [{}]", row.region)
            };
            let title_budget = width.saturating_sub(prefix.len() + region.len() + 1);
            let title_str = truncate_cells(&row.title, title_budget);

            let line = Line::from(vec![
                Span::styled(prefix, if is_selected { row_style } else { badge_style }),
                Span::styled(title_str, row_style),
                Span::styled(
                    region,
                    if is_selected {
                        row_style
                    } else {
                        Style::default().fg(state.theme.fg_secondary)
                    },
                ),
            ]);
            frame.render_widget(Paragraph::new(line).style(row_style), row_rect);
        }
    }

    // 3. Action footer buttons inside preview pane
    let btn_area = chunks[2];
    let has_list = selected_console
        .as_ref()
        .is_some_and(|c| c.catalog_status.has_list());
    let open_label = if has_list {
        "[Enter: Open Catalog]"
    } else {
        "[Enter: Fetch & Browse]"
    };
    let fetch_label = if has_list {
        "[r: Refresh]"
    } else {
        "[r: Fetch Preview]"
    };
    let dl_label = format!("[d: Download ({})]", state.queue.len());

    let mut bx = btn_area.x.saturating_add(1);
    for (label, id) in [
        (open_label, "open_catalog"),
        (fetch_label, "refresh_home_preview"),
        (dl_label.as_str(), "open_download_confirm"),
    ] {
        let bw = label.len() as u16;
        if bx.saturating_add(bw) <= btn_area.right() {
            hit_map.register(
                Rect::new(bx, btn_area.y, bw, 1),
                HitTarget::ActionButton(id),
            );
        }
        bx = bx.saturating_add(bw + 2);
    }

    let action_line = Line::from(vec![
        Span::raw(" "),
        Span::styled(open_label, state.theme.pill_info()),
        Span::raw("  "),
        Span::styled(fetch_label, Style::default().fg(state.theme.fg_secondary)),
        Span::raw("  "),
        Span::styled(
            dl_label,
            if state.queue.is_empty() {
                Style::default().fg(state.theme.fg_muted)
            } else {
                state.theme.pill_accent()
            },
        ),
    ]);
    frame.render_widget(Paragraph::new(action_line), btn_area);
}
