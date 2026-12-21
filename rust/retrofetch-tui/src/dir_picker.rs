//! Terminal-native modal directory picker widget (works over SSH/tmux without GUI toolkits).

use std::fs;
use std::path::{Path, PathBuf};

use crossterm::event::{
    Event as CrosstermEvent, KeyCode, KeyEvent, KeyEventKind, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use tui_input::Input;
use tui_input::backend::crossterm::EventHandler;

use crate::format::{fixed_modal_rect, truncate_cells};
use crate::fuzzy::fuzzy_filter_indices;
use crate::hit_map::{ClickTracker, HitTarget, LayoutHitMap, PaneId, ScrollAreaId};
use crate::theme::Theme;

/// One row displayed in the directory picker list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryItem {
    pub name: String,
    pub path: PathBuf,
    pub is_parent: bool,
}

/// Active input mode within the directory picker modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirPickerMode {
    /// Navigating the directory list with arrow/vim keys.
    Browse,
    /// Typing into the path/filter input bar.
    PathInput,
    /// Typing a new subdirectory name to create inside `current_dir`.
    NewDir,
}

/// Outcome returned by directory picker key/mouse handlers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirPickerAction {
    /// No terminal action; keep the modal open.
    None,
    /// User confirmed a directory selection.
    Selected(PathBuf),
    /// User cancelled the modal.
    Cancelled,
}

/// State for the terminal-native directory picker modal.
#[derive(Debug, Clone)]
pub struct DirPickerState {
    pub title: String,
    pub current_dir: PathBuf,
    pub entries: Vec<DirEntryItem>,
    pub filtered_indices: Vec<usize>,
    pub selected: usize,
    pub scroll_offset: usize,
    pub show_hidden: bool,
    pub mode: DirPickerMode,
    pub path_input: Input,
    pub new_dir_input: Input,
    pub error: Option<String>,
}

impl DirPickerState {
    /// Construct a new directory picker rooted at `initial_dir`.
    ///
    /// If `initial_dir` does not exist, walks up ancestors to the nearest existing directory
    /// (falling back to the current working directory) and records an inline note if needed.
    #[must_use]
    pub fn new(title: impl Into<String>, initial_dir: impl AsRef<Path>) -> Self {
        let requested = initial_dir.as_ref();
        let (start_dir, initial_error) = resolve_starting_dir(requested);
        let mut state = Self {
            title: title.into(),
            current_dir: start_dir,
            entries: Vec::new(),
            filtered_indices: Vec::new(),
            selected: 0,
            scroll_offset: 0,
            show_hidden: false,
            mode: DirPickerMode::Browse,
            path_input: Input::default(),
            new_dir_input: Input::default(),
            error: initial_error,
        };
        state.reload();
        state
    }

    /// Reload subdirectories of `self.current_dir`, handling permission errors gracefully.
    pub fn reload(&mut self) {
        self.entries.clear();

        if let Some(parent) = self.current_dir.parent() {
            self.entries.push(DirEntryItem {
                name: "..".to_string(),
                path: parent.to_path_buf(),
                is_parent: true,
            });
        }

        match fs::read_dir(&self.current_dir) {
            Ok(read_dir) => {
                let mut subdirs: Vec<DirEntryItem> = Vec::new();
                for entry in read_dir.flatten() {
                    let path = entry.path();
                    let is_dir = entry
                        .file_type()
                        .map(|ft| ft.is_dir() || (ft.is_symlink() && path.is_dir()))
                        .unwrap_or(false);
                    if !is_dir {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !self.show_hidden && name.starts_with('.') {
                        continue;
                    }
                    subdirs.push(DirEntryItem {
                        name,
                        path,
                        is_parent: false,
                    });
                }
                subdirs.sort_by(|a, b| {
                    a.name
                        .to_ascii_lowercase()
                        .cmp(&b.name.to_ascii_lowercase())
                        .then_with(|| a.name.cmp(&b.name))
                });
                self.entries.extend(subdirs);
            }
            Err(err) => {
                self.error = Some(format!("Cannot read {}: {err}", self.current_dir.display()));
            }
        }

        self.apply_filter();
    }

    /// Apply the current `path_input` text as a fuzzy filter over loaded entries
    /// (unless it looks like an explicit path).
    pub fn apply_filter(&mut self) {
        let query = self.path_input.value().trim();
        if query.is_empty() || looks_like_path(query) {
            self.filtered_indices = (0..self.entries.len()).collect();
        } else {
            let names: Vec<&str> = self.entries.iter().map(|e| e.name.as_str()).collect();
            self.filtered_indices = fuzzy_filter_indices(query, &names);
        }
        self.clamp_selection();
    }

    /// Navigate into `dir` if it exists and is readable; otherwise set an inline error.
    pub fn navigate_to(&mut self, dir: PathBuf) {
        if !dir.exists() {
            self.error = Some(format!("Directory does not exist: {}", dir.display()));
            return;
        }
        if !dir.is_dir() {
            self.error = Some(format!("Not a directory: {}", dir.display()));
            return;
        }
        if let Err(err) = fs::read_dir(&dir) {
            self.error = Some(format!("Cannot open {}: {err}", dir.display()));
            return;
        }
        self.current_dir = dir;
        self.error = None;
        self.path_input.reset();
        self.selected = 0;
        self.scroll_offset = 0;
        self.reload();
    }

    /// Navigate to the parent directory if one exists.
    pub fn go_up(&mut self) {
        if let Some(parent) = self.current_dir.parent().map(Path::to_path_buf) {
            self.navigate_to(parent);
        }
    }

    /// Enter the currently highlighted directory entry (including `..`).
    pub fn enter_selected(&mut self) {
        if let Some(entry) = self.selected_entry().cloned() {
            self.navigate_to(entry.path);
        }
    }

    /// Toggle visibility of dot-prefixed hidden directories and reload.
    pub fn toggle_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        self.error = None;
        self.reload();
    }

    /// Create a new subdirectory named `name` inside `self.current_dir`.
    pub fn create_subdir(&mut self, name: &str) -> Result<PathBuf, String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            let msg = "Directory name cannot be empty".to_string();
            self.error = Some(msg.clone());
            return Err(msg);
        }
        if trimmed == "." || trimmed == ".." || trimmed.contains('/') || trimmed.contains('\\') {
            let msg = "Directory name cannot contain path separators or '.'/'..'".to_string();
            self.error = Some(msg.clone());
            return Err(msg);
        }
        let target = self.current_dir.join(trimmed);
        if let Err(err) = fs::create_dir(&target) {
            let msg = format!("Could not create '{trimmed}': {err}");
            self.error = Some(msg.clone());
            return Err(msg);
        }

        // If user created a dotfile directory while hidden is off, reveal it so they see it.
        if trimmed.starts_with('.') {
            self.show_hidden = true;
        }
        self.error = None;
        self.path_input.reset();
        self.reload();

        if let Some(pos) = self
            .filtered_indices
            .iter()
            .position(|&idx| self.entries.get(idx).is_some_and(|e| e.name == trimmed))
        {
            self.selected = pos;
        }
        Ok(target)
    }

    /// Borrow the currently highlighted entry in the filtered list, if any.
    #[must_use]
    pub fn selected_entry(&self) -> Option<&DirEntryItem> {
        let entry_idx = *self.filtered_indices.get(self.selected)?;
        self.entries.get(entry_idx)
    }

    /// Handle a keyboard event (strictly ignoring non-`Press` kinds for Windows safety).
    pub fn handle_key(&mut self, key: KeyEvent) -> DirPickerAction {
        if key.kind != KeyEventKind::Press {
            return DirPickerAction::None;
        }

        match self.mode {
            DirPickerMode::Browse => self.handle_browse_key(key),
            DirPickerMode::PathInput => self.handle_path_input_key(key),
            DirPickerMode::NewDir => self.handle_new_dir_key(key),
        }
    }

    fn handle_browse_key(&mut self, key: KeyEvent) -> DirPickerAction {
        match key.code {
            KeyCode::Esc => DirPickerAction::Cancelled,
            KeyCode::Enter | KeyCode::Char('s') => {
                DirPickerAction::Selected(self.current_dir.clone())
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_selection(-1);
                DirPickerAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_selection(1);
                DirPickerAction::None
            }
            KeyCode::PageUp => {
                self.move_selection(-10);
                DirPickerAction::None
            }
            KeyCode::PageDown => {
                self.move_selection(10);
                DirPickerAction::None
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.selected = 0;
                self.scroll_offset = 0;
                DirPickerAction::None
            }
            KeyCode::End | KeyCode::Char('G') => {
                if !self.filtered_indices.is_empty() {
                    self.selected = self.filtered_indices.len() - 1;
                }
                DirPickerAction::None
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.enter_selected();
                DirPickerAction::None
            }
            KeyCode::Left | KeyCode::Char('h') | KeyCode::Backspace => {
                self.go_up();
                DirPickerAction::None
            }
            KeyCode::Char('.') => {
                self.toggle_hidden();
                DirPickerAction::None
            }
            KeyCode::Char('n') => {
                self.mode = DirPickerMode::NewDir;
                self.new_dir_input.reset();
                self.error = None;
                DirPickerAction::None
            }
            KeyCode::Char('/') | KeyCode::Tab => {
                self.mode = DirPickerMode::PathInput;
                self.error = None;
                DirPickerAction::None
            }
            _ => DirPickerAction::None,
        }
    }

    fn handle_path_input_key(&mut self, key: KeyEvent) -> DirPickerAction {
        match key.code {
            KeyCode::Esc => {
                self.mode = DirPickerMode::Browse;
                self.path_input.reset();
                self.apply_filter();
                DirPickerAction::None
            }
            KeyCode::Tab => {
                self.mode = DirPickerMode::Browse;
                DirPickerAction::None
            }
            KeyCode::Enter => {
                let raw = self.path_input.value().trim().to_string();
                if raw.is_empty() {
                    self.mode = DirPickerMode::Browse;
                    return DirPickerAction::None;
                }
                let candidate = resolve_input_path(&self.current_dir, &raw);
                if candidate.is_dir() {
                    self.navigate_to(candidate);
                    self.mode = DirPickerMode::Browse;
                } else if looks_like_path(&raw) {
                    self.error = Some(format!("Directory not found: {}", candidate.display()));
                } else {
                    self.mode = DirPickerMode::Browse;
                }
                DirPickerAction::None
            }
            _ => {
                self.path_input.handle_event(&CrosstermEvent::Key(key));
                self.apply_filter();
                DirPickerAction::None
            }
        }
    }

    fn handle_new_dir_key(&mut self, key: KeyEvent) -> DirPickerAction {
        match key.code {
            KeyCode::Esc => {
                self.mode = DirPickerMode::Browse;
                self.new_dir_input.reset();
                self.error = None;
                DirPickerAction::None
            }
            KeyCode::Enter => {
                let name = self.new_dir_input.value().to_string();
                if self.create_subdir(&name).is_ok() {
                    self.mode = DirPickerMode::Browse;
                    self.new_dir_input.reset();
                }
                DirPickerAction::None
            }
            _ => {
                self.new_dir_input.handle_event(&CrosstermEvent::Key(key));
                DirPickerAction::None
            }
        }
    }

    /// Handle a mouse event using the frame's [`LayoutHitMap`] and [`ClickTracker`].
    pub fn handle_mouse(
        &mut self,
        event: MouseEvent,
        hit_map: &LayoutHitMap,
        clicks: &mut ClickTracker,
    ) -> DirPickerAction {
        match event.kind {
            MouseEventKind::ScrollUp => {
                if hit_map.scroll_target(event.column, event.row)
                    == Some(ScrollAreaId::DirPickerList)
                {
                    self.move_selection(-3);
                }
                DirPickerAction::None
            }
            MouseEventKind::ScrollDown => {
                if hit_map.scroll_target(event.column, event.row)
                    == Some(ScrollAreaId::DirPickerList)
                {
                    self.move_selection(3);
                }
                DirPickerAction::None
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(target) = hit_map.hit_test(event.column, event.row).copied() else {
                    return DirPickerAction::None;
                };
                match target {
                    HitTarget::DirEntry(filtered_idx) => {
                        self.mode = DirPickerMode::Browse;
                        if filtered_idx < self.filtered_indices.len() {
                            self.selected = filtered_idx;
                            if clicks.register_click(target) {
                                self.enter_selected();
                            }
                        }
                        DirPickerAction::None
                    }
                    HitTarget::Pane(PaneId::DirPickerInput) => {
                        self.mode = DirPickerMode::PathInput;
                        DirPickerAction::None
                    }
                    HitTarget::Pane(PaneId::DirPickerList) => {
                        self.mode = DirPickerMode::Browse;
                        DirPickerAction::None
                    }
                    HitTarget::ActionButton("select") => {
                        DirPickerAction::Selected(self.current_dir.clone())
                    }
                    HitTarget::ActionButton("cancel") => DirPickerAction::Cancelled,
                    HitTarget::ActionButton("new_dir") => {
                        self.mode = DirPickerMode::NewDir;
                        self.new_dir_input.reset();
                        self.error = None;
                        DirPickerAction::None
                    }
                    HitTarget::ActionButton("toggle_hidden") => {
                        self.toggle_hidden();
                        DirPickerAction::None
                    }
                    _ => DirPickerAction::None,
                }
            }
            _ => DirPickerAction::None,
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.filtered_indices.is_empty() {
            self.selected = 0;
            self.scroll_offset = 0;
            return;
        }
        let max_idx = self.filtered_indices.len().saturating_sub(1) as isize;
        let next = (self.selected as isize + delta).clamp(0, max_idx) as usize;
        self.selected = next;
    }

    fn clamp_selection(&mut self) {
        if self.filtered_indices.is_empty() {
            self.selected = 0;
            self.scroll_offset = 0;
        } else if self.selected >= self.filtered_indices.len() {
            self.selected = self.filtered_indices.len() - 1;
        }
    }
}

/// Render the directory picker modal centered inside `area`, updating `hit_map` and
/// placing the terminal cursor when an input field is focused.
pub fn render_dir_picker(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut DirPickerState,
    theme: &Theme,
    hit_map: &mut LayoutHitMap,
) {
    let modal = fixed_modal_rect(76, 22, area);
    if modal.width < 6 || modal.height < 6 {
        return;
    }

    // Occlude everything behind the modal so clicks/scrolls cannot leak.
    hit_map.register(area, HitTarget::ModalBackdrop);
    frame.render_widget(Clear, modal);

    let block = theme.modal_block(format!(" {} ", state.title));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    if inner.width == 0 || inner.height < 4 {
        return;
    }

    let has_error = state.error.is_some();
    let constraints = if has_error {
        vec![
            Constraint::Length(1), // Breadcrumb path
            Constraint::Length(1), // Path/filter or new-dir input
            Constraint::Length(1), // Inline error banner
            Constraint::Min(1),    // Subdirectory list
            Constraint::Length(1), // Action/hint footer
        ]
    } else {
        vec![
            Constraint::Length(1), // Breadcrumb path
            Constraint::Length(1), // Path/filter or new-dir input
            Constraint::Min(1),    // Subdirectory list
            Constraint::Length(1), // Action/hint footer
        ]
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);

    let breadcrumb_rect = chunks[0];
    let input_rect = chunks[1];
    let (error_rect, list_rect, footer_rect) = if has_error {
        (Some(chunks[2]), chunks[3], chunks[4])
    } else {
        (None, chunks[2], chunks[3])
    };

    // 1. Breadcrumb current path
    let path_str = state.current_dir.display().to_string();
    let max_path_cells = usize::from(breadcrumb_rect.width).saturating_sub(6);
    let breadcrumb = Line::from(vec![
        Span::styled("Path: ", Style::default().fg(theme.fg_secondary)),
        Span::styled(
            truncate_cells(&path_str, max_path_cells),
            Style::default()
                .fg(theme.fg_primary)
                .add_modifier(Modifier::BOLD),
        ),
    ]);
    frame.render_widget(Paragraph::new(breadcrumb), breadcrumb_rect);

    // 2. Input bar (Path/Filter or New Directory)
    hit_map.register(input_rect, HitTarget::Pane(PaneId::DirPickerInput));
    let (label, active_input, is_focused, placeholder) = match state.mode {
        DirPickerMode::NewDir => ("New dir: ", &state.new_dir_input, true, "folder-name"),
        DirPickerMode::PathInput => ("Filter/Path: ", &state.path_input, true, "/path or filter…"),
        DirPickerMode::Browse => (
            "Filter/Path: ",
            &state.path_input,
            false,
            "press / to filter or jump",
        ),
    };

    let label_width = label.len() as u16;
    let avail_input_width = input_rect.width.saturating_sub(label_width) as usize;
    let scroll = active_input.visual_scroll(avail_input_width.saturating_sub(1));
    let value = active_input.value();
    let display_text = if value.is_empty() && !is_focused {
        truncate_cells(placeholder, avail_input_width)
    } else {
        let sliced: String = value.chars().skip(scroll).collect();
        truncate_cells(&sliced, avail_input_width)
    };

    let label_style = if is_focused {
        Style::default()
            .fg(theme.accent_primary)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.fg_secondary)
    };
    let text_style = if value.is_empty() && !is_focused {
        Style::default().fg(theme.fg_muted)
    } else {
        Style::default().fg(theme.fg_primary)
    };

    let input_line = Line::from(vec![
        Span::styled(label, label_style),
        Span::styled(display_text, text_style),
    ]);
    frame.render_widget(Paragraph::new(input_line), input_rect);

    if is_focused && avail_input_width > 0 {
        let cursor_offset = active_input.visual_cursor().saturating_sub(scroll) as u16;
        let max_cursor_x = input_rect
            .x
            .saturating_add(input_rect.width.saturating_sub(1));
        let cursor_x = input_rect
            .x
            .saturating_add(label_width)
            .saturating_add(cursor_offset)
            .min(max_cursor_x);
        frame.set_cursor_position(Position::new(cursor_x, input_rect.y));
    }

    // 3. Optional inline error banner
    if let (Some(err_rect), Some(err_msg)) = (error_rect, state.error.as_deref()) {
        let line = Line::from(Span::styled(
            truncate_cells(&format!("✗ {err_msg}"), usize::from(err_rect.width)),
            Style::default().fg(theme.status_failed),
        ));
        frame.render_widget(Paragraph::new(line), err_rect);
    }

    // 4. Directory entries list
    hit_map.register(
        list_rect,
        HitTarget::ScrollArea(ScrollAreaId::DirPickerList),
    );
    hit_map.register(list_rect, HitTarget::Pane(PaneId::DirPickerList));

    let visible_rows = usize::from(list_rect.height);
    if visible_rows > 0 {
        if state.selected < state.scroll_offset {
            state.scroll_offset = state.selected;
        } else if state.selected >= state.scroll_offset + visible_rows {
            state.scroll_offset = state.selected + 1 - visible_rows;
        }
    }

    if state.filtered_indices.is_empty() {
        let empty_msg = Line::from(Span::styled(
            "  (no matching subdirectories)",
            Style::default().fg(theme.fg_muted),
        ));
        frame.render_widget(Paragraph::new(empty_msg), list_rect);
    } else {
        let end = (state.scroll_offset + visible_rows).min(state.filtered_indices.len());
        for (row_idx, filtered_pos) in (state.scroll_offset..end).enumerate() {
            let Some(&entry_idx) = state.filtered_indices.get(filtered_pos) else {
                continue;
            };
            let Some(entry) = state.entries.get(entry_idx) else {
                continue;
            };
            let row_rect = Rect::new(
                list_rect.x,
                list_rect.y.saturating_add(row_idx as u16),
                list_rect.width,
                1,
            );
            hit_map.register(row_rect, HitTarget::DirEntry(filtered_pos));

            let is_selected = filtered_pos == state.selected && state.mode == DirPickerMode::Browse;
            let prefix = if entry.is_parent { "↰ " } else { "▸ " };
            let suffix = if entry.is_parent { "" } else { "/" };
            let text = format!(" {prefix}{}{suffix}", entry.name);
            let truncated = truncate_cells(&text, usize::from(row_rect.width));
            let style = if is_selected {
                theme.row_selected()
            } else if entry.is_parent {
                Style::default().fg(theme.fg_secondary)
            } else {
                theme.row_normal()
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(truncated, style))),
                row_rect,
            );
        }
    }

    // 5. Footer action bar with clickable buttons
    render_footer_buttons(frame, footer_rect, state, theme, hit_map);
}

fn render_footer_buttons(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &DirPickerState,
    theme: &Theme,
    hit_map: &mut LayoutHitMap,
) {
    let hidden_label = if state.show_hidden {
        "Hide dot"
    } else {
        "Show dot"
    };
    let buttons: [(&str, &str, &'static str); 4] = [
        ("Enter/s", " Select", "select"),
        ("n", " New Dir", "new_dir"),
        (".", hidden_label, "toggle_hidden"),
        ("Esc", " Cancel", "cancel"),
    ];

    let mut spans: Vec<Span<'_>> = Vec::new();
    let mut cursor_x = area.x;
    let max_x = area.x.saturating_add(area.width);

    for (idx, (key, label, action_id)) in buttons.iter().enumerate() {
        if idx > 0 {
            if cursor_x.saturating_add(2) >= max_x {
                break;
            }
            spans.push(Span::raw("  "));
            cursor_x = cursor_x.saturating_add(2);
        }

        let label_text = if label.starts_with(' ') {
            (*label).to_string()
        } else {
            format!(" {label}")
        };
        let seg_width = (key.len() + label_text.len()) as u16;
        if cursor_x.saturating_add(seg_width) > max_x {
            break;
        }

        hit_map.register(
            Rect::new(cursor_x, area.y, seg_width, 1),
            HitTarget::ActionButton(action_id),
        );
        spans.push(Span::styled(*key, theme.keycap()));
        spans.push(Span::styled(label_text, theme.key_label()));
        cursor_x = cursor_x.saturating_add(seg_width);
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn resolve_starting_dir(requested: &Path) -> (PathBuf, Option<String>) {
    if requested.is_dir() {
        return (requested.to_path_buf(), None);
    }
    for ancestor in requested.ancestors().skip(1) {
        if ancestor.is_dir() {
            return (
                ancestor.to_path_buf(),
                Some(format!(
                    "Path not found ({}); showing {}",
                    requested.display(),
                    ancestor.display()
                )),
            );
        }
    }
    let fallback = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    (
        fallback,
        Some(format!("Path not found: {}", requested.display())),
    )
}

fn looks_like_path(raw: &str) -> bool {
    raw.starts_with('/')
        || raw.starts_with('~')
        || raw.starts_with("./")
        || raw.starts_with("../")
        || raw.contains('/')
        || raw.contains('\\')
        || (raw.len() >= 2 && raw.as_bytes()[1] == b':')
}

fn resolve_input_path(base: &Path, raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    if raw == "~"
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home);
    }
    let p = PathBuf::from(raw);
    if p.is_absolute() { p } else { base.join(p) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "retrofetch_dir_picker_{label}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn dir_picker_navigation_hidden_toggle_and_mkdir() {
        let root = make_temp_dir("nav");
        fs::create_dir(root.join("alpha")).unwrap();
        fs::create_dir(root.join("beta")).unwrap();
        fs::create_dir(root.join(".secret")).unwrap();
        fs::write(root.join("not_a_dir.txt"), b"hi").unwrap();

        let mut picker = DirPickerState::new("Select ROMs Directory", &root);
        assert_eq!(picker.current_dir, root);
        assert!(picker.error.is_none());

        // Visible entries: `..`, `alpha`, `beta` (`.secret` hidden, `not_a_dir.txt` excluded).
        let names: Vec<&str> = picker.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["..", "alpha", "beta"]);

        // Toggle hidden with `.`
        assert_eq!(
            picker.handle_key(key(KeyCode::Char('.'))),
            DirPickerAction::None
        );
        assert!(picker.show_hidden);
        let names_hidden: Vec<&str> = picker.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names_hidden, vec!["..", ".secret", "alpha", "beta"]);

        // Toggle hidden back off
        picker.handle_key(key(KeyCode::Char('.')));
        assert!(!picker.show_hidden);

        // Create a new directory via `n` -> type "gamma" -> Enter
        picker.handle_key(key(KeyCode::Char('n')));
        assert_eq!(picker.mode, DirPickerMode::NewDir);
        for ch in "gamma".chars() {
            picker.handle_key(key(KeyCode::Char(ch)));
        }
        picker.handle_key(key(KeyCode::Enter));
        assert_eq!(picker.mode, DirPickerMode::Browse);
        assert!(root.join("gamma").is_dir());
        assert_eq!(
            picker.selected_entry().map(|e| e.name.as_str()),
            Some("gamma")
        );

        // Enter highlighted `gamma` via Right arrow
        picker.handle_key(key(KeyCode::Right));
        assert_eq!(picker.current_dir, root.join("gamma"));

        // Go back up via `h`
        picker.handle_key(key(KeyCode::Char('h')));
        assert_eq!(picker.current_dir, root);

        // Confirm current directory via Enter
        assert_eq!(
            picker.handle_key(key(KeyCode::Enter)),
            DirPickerAction::Selected(root.clone())
        );

        // Cancel via Esc
        assert_eq!(
            picker.handle_key(key(KeyCode::Esc)),
            DirPickerAction::Cancelled
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dir_picker_handles_missing_dir_gracefully() {
        let root = make_temp_dir("missing");
        let nonexistent = root.join("does_not_exist");
        let picker = DirPickerState::new("Select BIOS Directory", &nonexistent);
        assert_eq!(picker.current_dir, root);
        assert!(picker.error.is_some());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dir_picker_renders_cleanly_at_80x24_140x40_and_tiny() {
        let root = make_temp_dir("render");
        fs::create_dir(root.join("nes")).unwrap();
        fs::create_dir(root.join("snes")).unwrap();

        let mut picker = DirPickerState::new("Choose Library Folder", &root);
        let theme = Theme::default();

        for (w, h) in [(80, 24), (140, 40), (40, 12), (0, 0)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            let mut hit_map = LayoutHitMap::new();
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    render_dir_picker(frame, area, &mut picker, &theme, &mut hit_map);
                })
                .unwrap();

            if w >= 40 && h >= 12 {
                assert!(!hit_map.is_empty());
                // Modal backdrop covers the full screen area.
                assert_eq!(hit_map.hit_test(0, 0), Some(&HitTarget::ModalBackdrop));
            }
        }

        let _ = fs::remove_dir_all(&root);
    }
}
