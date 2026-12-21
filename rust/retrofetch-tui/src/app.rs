//! Main Ratatui Operate-mode application runner, keyboard/mouse router,
//! strict modal event capture, and backend event loop.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{
    Event as CrosstermEvent, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseButton, MouseEvent, MouseEventKind,
};
use futures_util::StreamExt;
use ratatui::Frame;
use retrofetch_core::config::TorrentMode;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tui_input::Input;
use tui_input::backend::crossterm::EventHandler;

use crate::backend::{
    BackendCmd, BackendEvent, SettingsValues, ToastKind, TorrentSetupChoice, TuiBackend,
};
use crate::chrome::{render_bottom_bar, render_toast, render_top_bar, split_shell};
use crate::dir_picker::{DirPickerAction, DirPickerState};
use crate::fuzzy::fuzzy_filter_indices;
use crate::hit_map::{ClickTracker, HitTarget, LayoutHitMap, PaneId, ScrollAreaId};
use crate::modals::{HELP_LINES, PALETTE_COMMANDS, PaletteAction, render_active_modal};
use crate::screens;
use crate::screens::settings::{SETTINGS_FIELD_COUNT, SETTINGS_FIELDS, format_field_value};
use crate::state::{
    ActiveTransfer, AppState, DirPickerTarget, HistoryFilter, HomePane, ModalId, QueuedItem,
    ScreenId,
};
use crate::state::{SetupFocus, SetupPhase};
use crate::terminal::TerminalGuard;
use crate::theme::Theme;

/// Tick interval for live spinners, progress waves, sparkline sampling, and toast decay (80ms).
pub const TICK_INTERVAL: Duration = Duration::from_millis(80);

/// Stateful Operate-mode Ratatui TUI controller decoupled from live terminal I/O.
///
/// Can be driven interactively via [`run_tui`] or deterministically in tests via
/// [`RetrofetchTui::render_frame`], [`RetrofetchTui::handle_key`],
/// [`RetrofetchTui::handle_mouse`], [`RetrofetchTui::handle_backend_event`], and
/// [`RetrofetchTui::tick`].
pub struct RetrofetchTui<B: TuiBackend> {
    backend: Arc<B>,
    pub state: AppState,
    pub hit_map: LayoutHitMap,
    pub clicks: ClickTracker,
    event_tx: UnboundedSender<BackendEvent>,
    event_rx: UnboundedReceiver<BackendEvent>,
}

impl<B: TuiBackend> RetrofetchTui<B> {
    /// Construct a new TUI controller with auto-detected terminal color theme.
    #[must_use]
    pub fn new(backend: Arc<B>) -> Self {
        Self::with_theme(backend, Theme::detect())
    }

    /// Construct a new TUI controller with an explicit [`Theme`].
    #[must_use]
    pub fn with_theme(backend: Arc<B>, theme: Theme) -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let mut state = AppState::new(theme);
        state.command_palette.filtered_indices = (0..PALETTE_COMMANDS.len()).collect();
        Self {
            backend,
            state,
            hit_map: LayoutHitMap::new(),
            clicks: ClickTracker::new(),
            event_tx,
            event_rx,
        }
    }

    /// Clone the backend event sender (useful for injecting events in tests).
    #[must_use]
    pub fn event_sender(&self) -> UnboundedSender<BackendEvent> {
        self.event_tx.clone()
    }

    /// Drain any immediately queued [`BackendEvent`]s from the channel into the state machine.
    pub fn drain_backend_events(&mut self) {
        while let Ok(ev) = self.event_rx.try_recv() {
            self.handle_backend_event(ev);
        }
    }

    /// Spawn async backend tasks for all queued [`BackendCmd`]s in `state.pending_cmds`.
    ///
    /// When called inside a Tokio runtime, each command is spawned on the runtime so
    /// the UI thread never blocks.
    pub fn dispatch_pending_cmds(&mut self) {
        if self.state.pending_cmds.is_empty() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let cmds = std::mem::take(&mut self.state.pending_cmds);
        for cmd in cmds {
            let backend = Arc::clone(&self.backend);
            let tx = self.event_tx.clone();
            handle.spawn(async move {
                backend.handle_cmd(cmd, tx).await;
            });
        }
    }

    /// Execute all pending [`BackendCmd`]s sequentially and process their emitted events.
    /// Intended for deterministic async tests.
    pub async fn flush_pending_cmds(&mut self) {
        let cmds = std::mem::take(&mut self.state.pending_cmds);
        for cmd in cmds {
            self.backend.handle_cmd(cmd, self.event_tx.clone()).await;
        }
        self.drain_backend_events();
    }

    /// Render one complete frame of the 3-band shell, active screen, toast, and active modal,
    /// rebuilding `self.hit_map` in painter's order.
    pub fn render_frame(&mut self, frame: &mut Frame<'_>) {
        self.hit_map.clear();
        let area = frame.area();
        let shell = split_shell(area, self.state.toast.is_some());

        render_top_bar(frame, shell.top_bar, &self.state, &mut self.hit_map);

        match self.state.screen {
            ScreenId::Home => {
                screens::home::render(frame, shell.workspace, &mut self.state, &mut self.hit_map);
            }
            ScreenId::Wantlist => {
                screens::wantlist::render(
                    frame,
                    shell.workspace,
                    &mut self.state,
                    &mut self.hit_map,
                );
            }
            ScreenId::Transfers => {
                screens::transfers::render(
                    frame,
                    shell.workspace,
                    &mut self.state,
                    &mut self.hit_map,
                );
            }
            ScreenId::Bios => {
                screens::bios::render(frame, shell.workspace, &mut self.state, &mut self.hit_map);
            }
            ScreenId::History => {
                screens::history::render(
                    frame,
                    shell.workspace,
                    &mut self.state,
                    &mut self.hit_map,
                );
            }
            ScreenId::Coverage => {
                screens::coverage::render(
                    frame,
                    shell.workspace,
                    &mut self.state,
                    &mut self.hit_map,
                );
            }
            ScreenId::Settings => {
                screens::settings::render(
                    frame,
                    shell.workspace,
                    &mut self.state,
                    &mut self.hit_map,
                );
            }
            ScreenId::Setup => {
                screens::setup::render(frame, shell.workspace, &self.state, &mut self.hit_map);
            }
        }

        if let (Some(toast_area), Some(toast)) = (shell.toast_bar, self.state.toast.as_ref()) {
            render_toast(frame, toast_area, toast, &self.state.theme);
        }

        let hints = self.current_bottom_hints();
        render_bottom_bar(frame, shell.bottom_bar, &hints, &self.state.theme);

        render_active_modal(frame, area, &mut self.state, &mut self.hit_map);
    }

    fn current_bottom_hints(&self) -> Vec<(&'static str, &'static str)> {
        if let Some(modal) = self.state.modal {
            return match modal {
                ModalId::DirPicker(_) => vec![
                    ("↑/↓", "Move"),
                    ("Enter", "Open"),
                    ("s", "Select dir"),
                    ("n", "New folder"),
                    (".", "Hidden"),
                    ("Esc", "Cancel"),
                ],
                ModalId::OmniSearch => vec![
                    ("↑/↓", "Move"),
                    ("Enter", "Open catalog"),
                    ("Ctrl+W", "Warm cache"),
                    ("Esc", "Close"),
                ],
                ModalId::CommandPalette => {
                    vec![("↑/↓", "Select"), ("Enter", "Execute"), ("Esc", "Close")]
                }
                ModalId::DownloadConfirm => vec![
                    ("Enter", "Start downloads"),
                    ("c", "Clear queue"),
                    ("Esc", "Cancel"),
                ],
                ModalId::CancelConfirm => vec![("y", "Cancel transfers"), ("Esc", "Keep running")],
                ModalId::Help => vec![("↑/↓", "Scroll"), ("Esc/?", "Close")],
                ModalId::TorrentSetup => {
                    if self.state.torrent_setup.installing {
                        vec![("Ctrl+C", "Quit")]
                    } else {
                        vec![
                            ("↑/↓", "Choose"),
                            ("Enter", "Apply"),
                            ("e", "Edit URL"),
                            ("Esc", "HTTP-only"),
                        ]
                    }
                }
                ModalId::Dependencies => {
                    if self.state.dependencies.installing {
                        vec![("Ctrl+C", "Quit")]
                    } else {
                        vec![
                            ("a", "Auto-install all"),
                            ("Enter", "Install row"),
                            ("r", "Re-check"),
                            ("Esc", "Close"),
                        ]
                    }
                }
            };
        }

        match self.state.screen {
            ScreenId::Home => screens::home::hints(&self.state),
            ScreenId::Wantlist => screens::wantlist::hints(&self.state),
            ScreenId::Transfers => screens::transfers::hints(&self.state),
            ScreenId::Bios => screens::bios::hints(&self.state),
            ScreenId::History => screens::history::hints(&self.state),
            ScreenId::Coverage => screens::coverage::hints(&self.state),
            ScreenId::Settings => screens::settings::hints(&self.state),
            ScreenId::Setup => screens::setup::hints(&self.state),
        }
    }

    /// Process one 250ms periodic tick (samples throughput sparkline, dispatches
    /// debounced cold preview fetches, and decays toasts).
    pub fn tick(&mut self) {
        self.state.tick_count = self.state.tick_count.saturating_add(1);
        if self.state.transfers.in_progress || !self.state.transfers.active.is_empty() {
            let speed = self.state.transfers.aggregate_speed_bps().round() as u64;
            self.state.transfers.throughput.push(speed);
        }
        if let Some((console, ticks)) = self.state.home.pending_preview_fetch.take() {
            if ticks <= 1 {
                if self.state.home.preview_console.as_deref() == Some(console.as_str()) {
                    self.state
                        .push_cmd(BackendCmd::FetchHomePreview { console });
                }
            } else {
                self.state.home.pending_preview_fetch = Some((console, ticks - 1));
            }
        }
        if let Some(toast) = self.state.toast.as_mut() {
            if toast.ticks_remaining <= 1 {
                self.state.toast = None;
            } else {
                toast.ticks_remaining -= 1;
            }
        }
    }

    /// Handle one keyboard event. Ignores non-`Press` kinds for Windows compatibility
    /// and strictly captures all keys when any modal is active.
    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }

        // Ctrl+C always exits cleanly (code 2 if cancelling unfinished first-run setup).
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
            let code = if self.state.screen == ScreenId::Setup {
                2
            } else {
                0
            };
            self.state.exit_code = Some(code);
            return;
        }

        // Strict modal capture: zero key leaks to underlying screens.
        if let Some(modal_id) = self.state.modal {
            self.handle_modal_key(modal_id, key);
            return;
        }

        // First-run setup owns all keyboard input until completed or cancelled.
        if self.state.screen == ScreenId::Setup {
            self.handle_setup_key(key);
            return;
        }

        // Global Ctrl shortcuts available on all non-Setup screens.
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('k') => {
                    self.open_omni_search();
                    return;
                }
                KeyCode::Char('p') => {
                    self.open_command_palette();
                    return;
                }
                _ => {}
            }
        }

        // Global single-key shortcuts when no text input is focused.
        if !self.state.is_text_input_focused() {
            match key.code {
                KeyCode::Char('q') => {
                    self.state.exit_code = Some(0);
                    return;
                }
                KeyCode::Char('?') => {
                    self.state.help.scroll_offset = 0;
                    self.state.modal = Some(ModalId::Help);
                    return;
                }
                KeyCode::Char('1') => {
                    self.state.navigate(ScreenId::Home);
                    self.state.request_home_preview_if_needed();
                    return;
                }
                KeyCode::Char('t') | KeyCode::F(6) => {
                    self.state.navigate(ScreenId::Transfers);
                    return;
                }
                KeyCode::Char('b') => {
                    self.state.navigate(ScreenId::Bios);
                    return;
                }
                KeyCode::Char('h') => {
                    self.state.navigate(ScreenId::History);
                    return;
                }
                KeyCode::Char('C') => {
                    self.state.navigate(ScreenId::Coverage);
                    return;
                }
                KeyCode::Char(',') => {
                    self.state.navigate(ScreenId::Settings);
                    return;
                }
                KeyCode::Char('D') => {
                    self.open_dependencies();
                    return;
                }
                KeyCode::Char('d') if self.state.screen != ScreenId::Bios => {
                    self.state.modal = Some(ModalId::DownloadConfirm);
                    return;
                }
                KeyCode::Char('p') if self.state.screen == ScreenId::Transfers => {
                    self.toggle_pause();
                    return;
                }
                _ => {}
            }
        }

        match self.state.screen {
            ScreenId::Home => self.handle_home_key(key),
            ScreenId::Wantlist => self.handle_wantlist_key(key),
            ScreenId::Transfers => self.handle_transfers_key(key),
            ScreenId::Bios => self.handle_bios_key(key),
            ScreenId::History => self.handle_history_key(key),
            ScreenId::Coverage => self.handle_coverage_key(key),
            ScreenId::Settings => self.handle_settings_key(key),
            ScreenId::Setup => self.handle_setup_key(key),
        }
    }

    fn handle_modal_key(&mut self, modal_id: ModalId, key: KeyEvent) {
        match modal_id {
            ModalId::DirPicker(target) => {
                if let Some(picker) = self.state.dir_picker.as_mut() {
                    let action = picker.handle_key(key);
                    self.apply_dir_picker_action(target, action);
                } else {
                    self.state.modal = None;
                }
            }
            ModalId::OmniSearch => self.handle_omni_search_key(key),
            ModalId::CommandPalette => self.handle_command_palette_key(key),
            ModalId::DownloadConfirm => self.handle_download_confirm_key(key),
            ModalId::CancelConfirm => self.handle_cancel_confirm_key(key),
            ModalId::Help => self.handle_help_key(key),
            ModalId::TorrentSetup => self.handle_torrent_setup_key(key),
            ModalId::Dependencies => self.handle_dependencies_key(key),
        }
    }

    fn handle_omni_search_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('w') => {
                    self.state.omni_search.loading = true;
                    self.state.push_cmd(BackendCmd::LoadOmniSearch {
                        warm_uncached: true,
                    });
                    return;
                }
                KeyCode::Char('u') => {
                    self.state.omni_search.query_input.reset();
                    self.state.refilter_omni_search();
                    return;
                }
                KeyCode::Char('n') => {
                    move_index(
                        &mut self.state.omni_search.selected,
                        1,
                        self.state.omni_search.filtered_indices.len(),
                    );
                    return;
                }
                KeyCode::Char('p') => {
                    move_index(
                        &mut self.state.omni_search.selected,
                        -1,
                        self.state.omni_search.filtered_indices.len(),
                    );
                    return;
                }
                KeyCode::Char(' ') => {
                    self.toggle_selected_omni_hit_queue();
                    return;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Esc => {
                self.state.modal = None;
            }
            KeyCode::Up | KeyCode::BackTab => {
                move_index(
                    &mut self.state.omni_search.selected,
                    -1,
                    self.state.omni_search.filtered_indices.len(),
                );
            }
            KeyCode::Down | KeyCode::Tab => {
                move_index(
                    &mut self.state.omni_search.selected,
                    1,
                    self.state.omni_search.filtered_indices.len(),
                );
            }
            KeyCode::PageUp => {
                move_index(
                    &mut self.state.omni_search.selected,
                    -10,
                    self.state.omni_search.filtered_indices.len(),
                );
            }
            KeyCode::PageDown => {
                move_index(
                    &mut self.state.omni_search.selected,
                    10,
                    self.state.omni_search.filtered_indices.len(),
                );
            }
            KeyCode::Enter => {
                self.open_selected_omni_hit();
            }
            KeyCode::Char(' ') if self.state.omni_search.query_input.value().is_empty() => {
                self.toggle_selected_omni_hit_queue();
            }
            _ => {
                self.state
                    .omni_search
                    .query_input
                    .handle_event(&CrosstermEvent::Key(key));
                self.state.refilter_omni_search();
            }
        }
    }

    fn handle_command_palette_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('u')) {
            self.state.command_palette.query_input.reset();
            self.refilter_command_palette();
            return;
        }
        match key.code {
            KeyCode::Esc => {
                self.state.modal = None;
            }
            KeyCode::Up | KeyCode::BackTab => {
                move_index(
                    &mut self.state.command_palette.selected,
                    -1,
                    self.state.command_palette.filtered_indices.len(),
                );
            }
            KeyCode::Down | KeyCode::Tab => {
                move_index(
                    &mut self.state.command_palette.selected,
                    1,
                    self.state.command_palette.filtered_indices.len(),
                );
            }
            KeyCode::Enter => {
                self.execute_selected_palette_command();
            }
            _ => {
                self.state
                    .command_palette
                    .query_input
                    .handle_event(&CrosstermEvent::Key(key));
                self.refilter_command_palette();
            }
        }
    }

    fn handle_download_confirm_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.state.modal = None;
            }
            KeyCode::Enter | KeyCode::Char('y') => {
                self.confirm_start_downloads();
            }
            KeyCode::Char('c') => {
                self.state.queue.clear();
                self.state.modal = None;
                self.state
                    .show_toast("Download queue cleared", ToastKind::Info);
            }
            _ => {}
        }
    }

    fn handle_cancel_confirm_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => {
                self.state.modal = None;
            }
            KeyCode::Char('y') | KeyCode::Enter => {
                self.state.modal = None;
                self.state.push_cmd(BackendCmd::CancelDownloads);
                self.state
                    .show_toast("Cancelling active transfers…", ToastKind::Warning);
            }
            _ => {}
        }
    }

    fn handle_help_key(&mut self, key: KeyEvent) {
        let max_scroll = HELP_LINES.len().saturating_sub(1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') => {
                self.state.modal = None;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.state.help.scroll_offset = self
                    .state
                    .help
                    .scroll_offset
                    .saturating_add(1)
                    .min(max_scroll);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.state.help.scroll_offset = self.state.help.scroll_offset.saturating_sub(1);
            }
            KeyCode::PageDown => {
                self.state.help.scroll_offset = self
                    .state
                    .help
                    .scroll_offset
                    .saturating_add(10)
                    .min(max_scroll);
            }
            KeyCode::PageUp => {
                self.state.help.scroll_offset = self.state.help.scroll_offset.saturating_sub(10);
            }
            _ => {}
        }
    }

    fn handle_torrent_setup_key(&mut self, key: KeyEvent) {
        if self.state.torrent_setup.installing {
            return;
        }
        if self.state.torrent_setup.editing_url {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => {
                    self.state.torrent_setup.editing_url = false;
                }
                _ => {
                    self.state
                        .torrent_setup
                        .url_input
                        .handle_event(&CrosstermEvent::Key(key));
                }
            }
            return;
        }

        match key.code {
            KeyCode::Esc => {
                self.state.modal = None;
                self.state.push_cmd(BackendCmd::ApplyTorrentSetup(
                    TorrentSetupChoice::ContinueHttpOnly,
                ));
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.state.torrent_setup.selected =
                    self.state.torrent_setup.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.state.torrent_setup.selected = (self.state.torrent_setup.selected + 1).min(3);
            }
            KeyCode::Char('e') => {
                self.state.torrent_setup.selected = 2;
                self.state.torrent_setup.editing_url = true;
            }
            KeyCode::Enter => {
                self.apply_torrent_setup_choice();
            }
            _ => {}
        }
    }

    fn apply_torrent_setup_choice(&mut self) {
        if self.state.torrent_setup.installing {
            return;
        }
        match self.state.torrent_setup.selected {
            0 => {
                self.state.torrent_setup.installing = true;
                self.state.torrent_setup.error = None;
                self.state.torrent_setup.bytes_done = 0;
                self.state.torrent_setup.bytes_total = None;
                self.state.torrent_setup.status_line =
                    Some("Starting qBittorrent 5.2.3 auto-setup…".to_string());
                self.state.push_cmd(BackendCmd::ApplyTorrentSetup(
                    TorrentSetupChoice::AutoInstall,
                ));
            }
            1 => {
                self.state.modal = None;
                self.state.push_cmd(BackendCmd::ApplyTorrentSetup(
                    TorrentSetupChoice::ContinueHttpOnly,
                ));
            }
            2 => {
                let url = self
                    .state
                    .torrent_setup
                    .url_input
                    .value()
                    .trim()
                    .to_string();
                self.state.modal = None;
                self.state.push_cmd(BackendCmd::ApplyTorrentSetup(
                    TorrentSetupChoice::UseExistingLoopback(url),
                ));
            }
            _ => {
                self.state.modal = None;
                self.state.push_cmd(BackendCmd::ApplyTorrentSetup(
                    TorrentSetupChoice::DisableTorrent,
                ));
            }
        }
    }

    fn handle_dependencies_key(&mut self, key: KeyEvent) {
        if self.state.dependencies.installing {
            return;
        }
        let len = self.state.dependencies.dependencies.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.state.modal = None;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                move_index(&mut self.state.dependencies.selected, -1, len);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                move_index(&mut self.state.dependencies.selected, 1, len);
            }
            KeyCode::Char('r') => {
                self.state.dependencies.loading = true;
                self.state.dependencies.error = None;
                self.state.push_cmd(BackendCmd::CheckDependencies);
            }
            KeyCode::Char('a') => {
                self.trigger_install_dependency(None);
            }
            KeyCode::Enter => {
                if let Some(dep) = self
                    .state
                    .dependencies
                    .dependencies
                    .get(self.state.dependencies.selected)
                    .cloned()
                {
                    if dep.installed {
                        self.state
                            .show_toast(format!("{} is already ready", dep.name), ToastKind::Info);
                    } else {
                        self.trigger_install_dependency(Some(dep.id));
                    }
                }
            }
            _ => {}
        }
    }

    fn trigger_install_dependency(&mut self, id: Option<String>) {
        if self.state.dependencies.installing {
            return;
        }
        self.state.dependencies.installing = true;
        self.state.dependencies.error = None;
        self.state.dependencies.bytes_done = 0;
        self.state.dependencies.bytes_total = None;
        self.state.dependencies.status_line = Some(match &id {
            Some(target) => format!("Starting auto-install for {target}…"),
            None => "Auto-installing all missing dependencies…".to_string(),
        });
        self.state.push_cmd(BackendCmd::InstallDependency { id });
    }

    fn handle_home_key(&mut self, key: KeyEvent) {
        if self.state.home.filter_active {
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('u'))
            {
                self.state.home.filter_input.reset();
                self.state.refilter_home_consoles();
                self.state.request_home_preview_if_needed();
                return;
            }
            match key.code {
                KeyCode::Enter | KeyCode::Esc => {
                    self.state.home.filter_active = false;
                }
                _ => {
                    self.state
                        .home
                        .filter_input
                        .handle_event(&CrosstermEvent::Key(key));
                    self.state.refilter_home_consoles();
                    self.state.request_home_preview_if_needed();
                }
            }
            return;
        }

        match key.code {
            KeyCode::Char('/') => {
                self.state.home.focus_pane = HomePane::Rail;
                self.state.home.filter_active = true;
            }
            KeyCode::Tab => {
                self.state.home.focus_pane = match self.state.home.focus_pane {
                    HomePane::Rail => HomePane::Preview,
                    HomePane::Preview => HomePane::Rail,
                };
            }
            KeyCode::Char('c') => {
                self.state.home.class_filter = self.state.home.class_filter.next();
                self.state.refilter_home_consoles();
                self.state.request_home_preview_if_needed();
            }
            KeyCode::Char('l') => {
                self.state.home.list_filter = self.state.home.list_filter.next();
                self.state.refilter_home_consoles();
                self.state.request_home_preview_if_needed();
            }
            KeyCode::Char('r') => {
                self.refresh_selected_home_preview();
            }
            KeyCode::Char('R') => {
                self.start_catalog_sync(true);
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_home_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_home_selection(-1),
            KeyCode::PageDown => self.move_home_selection(10),
            KeyCode::PageUp => self.move_home_selection(-10),
            KeyCode::Home => self.move_home_selection(isize::MIN / 2),
            KeyCode::End => self.move_home_selection(isize::MAX / 2),
            KeyCode::Enter => self.open_selected_home_catalog(),
            KeyCode::Char(' ') => {
                if self.state.home.focus_pane == HomePane::Preview {
                    self.toggle_selected_preview_queue();
                }
            }
            KeyCode::Esc => {
                if !self.state.home.filter_input.value().is_empty() {
                    self.state.home.filter_input.reset();
                    self.state.refilter_home_consoles();
                    self.state.request_home_preview_if_needed();
                } else if self.state.home.focus_pane == HomePane::Preview {
                    self.state.home.focus_pane = HomePane::Rail;
                } else if self.state.home.class_filter != crate::state::ClassFilter::All
                    || self.state.home.list_filter != crate::state::ListFilter::All
                {
                    self.state.home.class_filter = crate::state::ClassFilter::All;
                    self.state.home.list_filter = crate::state::ListFilter::All;
                    self.state.refilter_home_consoles();
                    self.state.request_home_preview_if_needed();
                }
            }
            _ => {}
        }
    }

    fn handle_wantlist_key(&mut self, key: KeyEvent) {
        if self.state.wantlist.filter_active {
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('u'))
            {
                self.state.wantlist.filter_input.reset();
                self.state.refilter_wantlist();
                return;
            }
            match key.code {
                KeyCode::Enter | KeyCode::Esc => {
                    self.state.wantlist.filter_active = false;
                }
                _ => {
                    self.state
                        .wantlist
                        .filter_input
                        .handle_event(&CrosstermEvent::Key(key));
                    self.state.refilter_wantlist();
                }
            }
            return;
        }

        let count = self.state.wantlist.filtered_indices.len();
        match key.code {
            KeyCode::Char('/') => {
                self.state.wantlist.filter_active = true;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                move_index(&mut self.state.wantlist.selected, 1, count);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                move_index(&mut self.state.wantlist.selected, -1, count);
            }
            KeyCode::PageDown => {
                move_index(&mut self.state.wantlist.selected, 15, count);
            }
            KeyCode::PageUp => {
                move_index(&mut self.state.wantlist.selected, -15, count);
            }
            KeyCode::Home => {
                self.state.wantlist.selected = 0;
            }
            KeyCode::End => {
                self.state.wantlist.selected = count.saturating_sub(1);
            }
            KeyCode::Char(' ') | KeyCode::Enter => {
                self.toggle_selected_wantlist_queue();
            }
            KeyCode::Char('a') => {
                let console = self.state.wantlist.console.clone();
                let to_queue: Vec<QueuedItem> = self
                    .state
                    .wantlist
                    .filtered_indices
                    .iter()
                    .filter_map(|&idx| self.state.wantlist.rows.get(idx))
                    .map(|row| QueuedItem {
                        console: console.clone(),
                        title: row.title.clone(),
                        region: row.region.clone(),
                        item_id: row.item_id.clone(),
                        rank: row.rank,
                    })
                    .collect();
                for item in to_queue {
                    self.state.queue_item(item);
                }
                self.state.refilter_wantlist();
            }
            KeyCode::Char('u') => {
                let console = self.state.wantlist.console.clone();
                let titles: Vec<String> = self
                    .state
                    .wantlist
                    .filtered_indices
                    .iter()
                    .filter_map(|&idx| self.state.wantlist.rows.get(idx))
                    .map(|r| r.title.clone())
                    .collect();
                for title in titles {
                    self.state.unqueue_item(&console, &title);
                }
                self.state.refilter_wantlist();
            }
            KeyCode::Char('s') => {
                self.state.wantlist.sort_mode = self.state.wantlist.sort_mode.next();
                self.state.refilter_wantlist();
            }
            KeyCode::Char('r') => {
                if !self.state.wantlist.console.is_empty() {
                    let console = self.state.wantlist.console.clone();
                    self.state.wantlist.loading = true;
                    self.state.push_cmd(BackendCmd::LoadCatalog {
                        console,
                        force_refresh: true,
                    });
                }
            }
            KeyCode::Esc => {
                self.state.navigate(ScreenId::Home);
            }
            _ => {}
        }
    }

    fn handle_transfers_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Tab => {
                self.state.transfers.focus_outcomes = !self.state.transfers.focus_outcomes;
            }
            KeyCode::Char('p') => {
                self.toggle_pause();
            }
            KeyCode::Char('x') => {
                if self.state.transfers.in_progress || !self.state.transfers.active.is_empty() {
                    self.state.modal = Some(ModalId::CancelConfirm);
                } else {
                    self.state
                        .show_toast("No active transfers to cancel", ToastKind::Info);
                }
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_transfers_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_transfers_selection(-1),
            KeyCode::PageDown => self.move_transfers_selection(10),
            KeyCode::PageUp => self.move_transfers_selection(-10),
            KeyCode::Esc => {
                let target = if self.state.previous_screen == ScreenId::Transfers {
                    ScreenId::Home
                } else {
                    self.state.previous_screen
                };
                self.state.navigate(target);
            }
            _ => {}
        }
    }

    fn handle_bios_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Tab => {
                self.state.bios.focus_files = !self.state.bios.focus_files;
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_bios_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_bios_selection(-1),
            KeyCode::PageDown => self.move_bios_selection(10),
            KeyCode::PageUp => self.move_bios_selection(-10),
            KeyCode::Enter => {
                if !self.state.bios.focus_files {
                    self.state.bios.focus_files = true;
                } else if let Some(flag) = self
                    .state
                    .bios
                    .checked
                    .get_mut(self.state.bios.selected_file)
                {
                    *flag = !*flag;
                }
            }
            KeyCode::Char(' ') => {
                if self.state.bios.focus_files
                    && let Some(flag) = self
                        .state
                        .bios
                        .checked
                        .get_mut(self.state.bios.selected_file)
                {
                    *flag = !*flag;
                }
            }
            KeyCode::Char('d') => {
                self.trigger_bios_download();
            }
            KeyCode::Esc => {
                self.state.navigate(ScreenId::Home);
            }
            _ => {}
        }
    }

    fn handle_history_key(&mut self, key: KeyEvent) {
        if self.state.history.filter_active {
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('u'))
            {
                self.state.history.filter_input.reset();
                self.state.refilter_history();
                return;
            }
            match key.code {
                KeyCode::Enter | KeyCode::Esc => {
                    self.state.history.filter_active = false;
                }
                _ => {
                    self.state
                        .history
                        .filter_input
                        .handle_event(&CrosstermEvent::Key(key));
                    self.state.refilter_history();
                }
            }
            return;
        }

        let count = self.state.history.filtered_indices.len();
        match key.code {
            KeyCode::Char('/') => {
                self.state.history.filter_active = true;
            }
            KeyCode::Char('f') => {
                self.state.history.status_filter = self.state.history.status_filter.next();
                self.state.refilter_history();
            }
            KeyCode::Char('v') => {
                if let Some(&idx) = self
                    .state
                    .history
                    .filtered_indices
                    .get(self.state.history.selected)
                    && let Some(row) = self.state.history.rows.get(idx)
                {
                    let console = row.console.clone();
                    self.state
                        .show_toast(format!("Verifying {console}…"), ToastKind::Info);
                    self.state.push_cmd(BackendCmd::VerifyConsole { console });
                }
            }
            KeyCode::Char('r') => {
                self.state.history.loading = true;
                self.state.push_cmd(BackendCmd::LoadHistory);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                move_index(&mut self.state.history.selected, 1, count);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                move_index(&mut self.state.history.selected, -1, count);
            }
            KeyCode::PageDown => {
                move_index(&mut self.state.history.selected, 10, count);
            }
            KeyCode::PageUp => {
                move_index(&mut self.state.history.selected, -10, count);
            }
            KeyCode::Esc => {
                self.state.navigate(ScreenId::Home);
            }
            _ => {}
        }
    }

    fn handle_coverage_key(&mut self, key: KeyEvent) {
        let count = self
            .state
            .coverage
            .snapshot
            .as_ref()
            .map(|s| s.rows.len())
            .unwrap_or(0);
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => {
                move_index(&mut self.state.coverage.selected, 1, count);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                move_index(&mut self.state.coverage.selected, -1, count);
            }
            KeyCode::PageDown => {
                move_index(&mut self.state.coverage.selected, 10, count);
            }
            KeyCode::PageUp => {
                move_index(&mut self.state.coverage.selected, -10, count);
            }
            KeyCode::Char('f') => {
                self.state.coverage.show_failed = !self.state.coverage.show_failed;
            }
            KeyCode::Char('m') => {
                self.state.push_cmd(BackendCmd::ExportCoverageMarkdown);
            }
            KeyCode::Char('J') => {
                self.state.push_cmd(BackendCmd::ExportCoverageJson);
            }
            KeyCode::Char('r') => {
                self.state.coverage.loading = true;
                self.state.push_cmd(BackendCmd::LoadCoverage);
            }
            KeyCode::Enter => {
                if let Some(console) = self
                    .state
                    .coverage
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.rows.get(self.state.coverage.selected))
                    .map(|r| r.shortname.clone())
                {
                    self.state.open_console_catalog(&console, None);
                }
            }
            KeyCode::Esc => {
                self.state.navigate(ScreenId::Home);
            }
            _ => {}
        }
    }

    fn handle_settings_key(&mut self, key: KeyEvent) {
        if self.state.settings_ui.editing {
            match key.code {
                KeyCode::Esc => {
                    self.state.settings_ui.editing = false;
                    self.state.settings_ui.error = None;
                }
                KeyCode::Enter => {
                    let idx = self.state.settings_ui.selected_field;
                    let raw = self.state.settings_ui.edit_input.value().to_string();
                    match apply_field_edit(&mut self.state.settings_ui.values, idx, &raw) {
                        Ok(()) => {
                            self.state.settings_ui.editing = false;
                            self.state.settings_ui.dirty = true;
                            self.state.settings_ui.error = None;
                        }
                        Err(err) => {
                            self.state.settings_ui.error = Some(err);
                        }
                    }
                }
                _ => {
                    self.state
                        .settings_ui
                        .edit_input
                        .handle_event(&CrosstermEvent::Key(key));
                }
            }
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('s')) {
            self.state.push_cmd(BackendCmd::SaveSettings(
                self.state.settings_ui.values.clone(),
            ));
            return;
        }

        match key.code {
            KeyCode::Down | KeyCode::Char('j') => {
                move_index(
                    &mut self.state.settings_ui.selected_field,
                    1,
                    SETTINGS_FIELD_COUNT,
                );
            }
            KeyCode::Up | KeyCode::Char('k') => {
                move_index(
                    &mut self.state.settings_ui.selected_field,
                    -1,
                    SETTINGS_FIELD_COUNT,
                );
            }
            KeyCode::Char('o') => {
                self.open_settings_dir_picker();
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                self.activate_settings_field();
            }
            KeyCode::Esc => {
                self.state.navigate(ScreenId::Home);
            }
            _ => {}
        }
    }

    fn handle_setup_key(&mut self, key: KeyEvent) {
        if self.state.setup.phase == SetupPhase::Syncing {
            if matches!(
                key.code,
                KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Esc | KeyCode::Char('s')
            ) {
                self.finish_setup_to_home(Some(
                    "Opened Home · remaining game lists will finish syncing in the background"
                        .to_string(),
                ));
            }
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('s') | KeyCode::Char('S'))
        {
            if !self.state.setup.editing || self.commit_setup_edit() {
                self.submit_setup();
            }
            return;
        }

        if self.state.setup.editing {
            match key.code {
                KeyCode::Esc => {
                    self.state.setup.editing = false;
                    self.state.setup.error = None;
                }
                KeyCode::Enter => {
                    self.commit_setup_edit();
                }
                KeyCode::Tab => {
                    if self.commit_setup_edit() {
                        self.state.setup.focus = self.state.setup.focus.next();
                    }
                }
                _ => {
                    self.state
                        .setup
                        .edit_input
                        .handle_event(&CrosstermEvent::Key(key));
                }
            }
            return;
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.state.exit_code = Some(2);
            }
            KeyCode::Tab => {
                self.state.setup.focus = self.state.setup.focus.next();
            }
            KeyCode::BackTab => {
                self.state.setup.focus = self.state.setup.focus.prev();
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.state.setup.focus = self.state.setup.focus.move_down();
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.state.setup.focus = self.state.setup.focus.move_up();
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.state.setup.focus = self.state.setup.focus.move_right();
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.state.setup.focus = self.state.setup.focus.move_left();
            }
            KeyCode::Char('o') => {
                let idx = self.state.setup.focus.dir_field_index().unwrap_or(0);
                self.open_setup_dir_picker_for(idx);
            }
            KeyCode::Enter | KeyCode::Char(' ') => match self.state.setup.focus {
                SetupFocus::SaveButton => self.submit_setup(),
                SetupFocus::CancelButton => {
                    self.state.exit_code = Some(2);
                }
                SetupFocus::RomsBrowse => self.open_setup_dir_picker_for(0),
                SetupFocus::BiosBrowse => self.open_setup_dir_picker_for(1),
                SetupFocus::RomsInput => self.begin_setup_field_edit(0),
                SetupFocus::BiosInput => self.begin_setup_field_edit(1),
            },
            _ => {}
        }
    }

    /// Handle one mouse event using the most recently rendered [`LayoutHitMap`] and [`ClickTracker`].
    ///
    /// Strictly captures all mouse events when a modal is active so clicks and scroll
    /// wheel events never leak through to underlying screens.
    pub fn handle_mouse(&mut self, event: MouseEvent) {
        if let Some(modal_id) = self.state.modal {
            self.handle_modal_mouse(modal_id, event);
            return;
        }

        match event.kind {
            MouseEventKind::ScrollUp => {
                self.handle_scroll(event.column, event.row, -3);
            }
            MouseEventKind::ScrollDown => {
                self.handle_scroll(event.column, event.row, 3);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(target) = self.hit_map.hit_test(event.column, event.row).copied() else {
                    return;
                };
                self.handle_left_click(target);
            }
            _ => {}
        }
    }

    fn handle_modal_mouse(&mut self, modal_id: ModalId, event: MouseEvent) {
        if let ModalId::DirPicker(target) = modal_id {
            if let Some(picker) = self.state.dir_picker.as_mut() {
                let action = picker.handle_mouse(event, &self.hit_map, &mut self.clicks);
                self.apply_dir_picker_action(target, action);
            } else {
                self.state.modal = None;
            }
            return;
        }

        match event.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let delta = if matches!(event.kind, MouseEventKind::ScrollUp) {
                    -3isize
                } else {
                    3isize
                };
                match self.hit_map.scroll_target(event.column, event.row) {
                    Some(ScrollAreaId::SearchResults) if modal_id == ModalId::OmniSearch => {
                        move_index(
                            &mut self.state.omni_search.selected,
                            delta,
                            self.state.omni_search.filtered_indices.len(),
                        );
                    }
                    Some(ScrollAreaId::HelpOverlay) if modal_id == ModalId::Help => {
                        let max_scroll = HELP_LINES.len().saturating_sub(1);
                        if delta < 0 {
                            self.state.help.scroll_offset = self
                                .state
                                .help
                                .scroll_offset
                                .saturating_sub(delta.unsigned_abs());
                        } else {
                            self.state.help.scroll_offset = self
                                .state
                                .help
                                .scroll_offset
                                .saturating_add(delta as usize)
                                .min(max_scroll);
                        }
                    }
                    _ => {}
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(target) = self.hit_map.hit_test(event.column, event.row).copied() else {
                    return;
                };
                match target {
                    HitTarget::SearchRow(pos) => {
                        let is_double = self.clicks.register_click(target);
                        match modal_id {
                            ModalId::OmniSearch => {
                                if pos < self.state.omni_search.filtered_indices.len() {
                                    self.state.omni_search.selected = pos;
                                    if is_double {
                                        self.open_selected_omni_hit();
                                    }
                                }
                            }
                            ModalId::CommandPalette => {
                                if pos < self.state.command_palette.filtered_indices.len() {
                                    self.state.command_palette.selected = pos;
                                    if is_double {
                                        self.execute_selected_palette_command();
                                    }
                                }
                            }
                            ModalId::TorrentSetup
                                if pos < 4 && !self.state.torrent_setup.installing =>
                            {
                                self.state.torrent_setup.selected = pos;
                                if is_double {
                                    self.apply_torrent_setup_choice();
                                }
                            }
                            ModalId::Dependencies
                                if pos < self.state.dependencies.dependencies.len()
                                    && !self.state.dependencies.installing =>
                            {
                                self.state.dependencies.selected = pos;
                                if is_double {
                                    let dep = self.state.dependencies.dependencies[pos].clone();
                                    if !dep.installed {
                                        self.trigger_install_dependency(Some(dep.id));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    HitTarget::ActionButton("deps_install_all") => {
                        self.trigger_install_dependency(None);
                    }
                    HitTarget::ActionButton("deps_install_selected") => {
                        if let Some(dep) = self
                            .state
                            .dependencies
                            .dependencies
                            .get(self.state.dependencies.selected)
                            .cloned()
                            && !dep.installed
                        {
                            self.trigger_install_dependency(Some(dep.id));
                        }
                    }
                    HitTarget::ActionButton("deps_recheck") => {
                        if !self.state.dependencies.installing {
                            self.state.dependencies.loading = true;
                            self.state.dependencies.error = None;
                            self.state.push_cmd(BackendCmd::CheckDependencies);
                        }
                    }
                    HitTarget::ActionButton("confirm_download_start") => {
                        self.confirm_start_downloads();
                    }
                    HitTarget::ActionButton("confirm_download_clear") => {
                        self.state.queue.clear();
                        self.state.modal = None;
                        self.state
                            .show_toast("Download queue cleared", ToastKind::Info);
                    }
                    HitTarget::ActionButton("confirm_cancel_yes") => {
                        self.state.modal = None;
                        self.state.push_cmd(BackendCmd::CancelDownloads);
                        self.state
                            .show_toast("Cancelling active transfers…", ToastKind::Warning);
                    }
                    HitTarget::ActionButton("close_modal")
                        if !self.state.torrent_setup.installing
                            && !self.state.dependencies.installing =>
                    {
                        self.state.modal = None;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn handle_scroll(&mut self, col: u16, row: u16, delta: isize) {
        let Some(area) = self.hit_map.scroll_target(col, row) else {
            return;
        };
        match area {
            ScrollAreaId::ConsoleList => {
                let prev = self.state.home.selected_console;
                move_index(
                    &mut self.state.home.selected_console,
                    delta,
                    self.state.home.filtered_consoles.len(),
                );
                if self.state.home.selected_console != prev {
                    self.state.request_home_preview_if_needed();
                }
            }
            ScrollAreaId::PreviewList => {
                move_index(
                    &mut self.state.home.preview_selected,
                    delta,
                    self.state.home.preview_rows.len(),
                );
            }
            ScrollAreaId::CatalogTable => {
                move_index(
                    &mut self.state.wantlist.selected,
                    delta,
                    self.state.wantlist.filtered_indices.len(),
                );
            }
            ScrollAreaId::ActiveTransfers => {
                move_index(
                    &mut self.state.transfers.active_selected,
                    delta,
                    self.state.transfers.active.len(),
                );
            }
            ScrollAreaId::TransferLog => {
                move_index(
                    &mut self.state.transfers.outcome_selected,
                    delta,
                    self.state.transfers.outcomes.len(),
                );
            }
            ScrollAreaId::BiosConsoleList => {
                let prev = self.state.bios.selected_console;
                move_index(
                    &mut self.state.bios.selected_console,
                    delta,
                    self.state.consoles.len(),
                );
                if self.state.bios.selected_console != prev {
                    self.request_selected_bios();
                }
            }
            ScrollAreaId::BiosFileList => {
                move_index(
                    &mut self.state.bios.selected_file,
                    delta,
                    self.state.bios.entries.len(),
                );
            }
            ScrollAreaId::HistoryTable => {
                move_index(
                    &mut self.state.history.selected,
                    delta,
                    self.state.history.filtered_indices.len(),
                );
            }
            ScrollAreaId::CoverageTable => {
                let len = self
                    .state
                    .coverage
                    .snapshot
                    .as_ref()
                    .map(|s| s.rows.len())
                    .unwrap_or(0);
                move_index(&mut self.state.coverage.selected, delta, len);
            }
            ScrollAreaId::SettingsForm => {
                move_index(
                    &mut self.state.settings_ui.selected_field,
                    delta,
                    SETTINGS_FIELD_COUNT,
                );
            }
            _ => {}
        }
    }

    fn handle_left_click(&mut self, target: HitTarget) {
        match target {
            HitTarget::ActionButton(id) => self.handle_action_button(id),
            HitTarget::ConsoleRow(idx) => {
                let is_double = self.clicks.register_click(target);
                match self.state.screen {
                    ScreenId::Home => {
                        self.state.home.focus_pane = HomePane::Rail;
                        self.state.home.filter_active = false;
                        if idx < self.state.home.filtered_consoles.len() {
                            self.state.home.selected_console = idx;
                            self.state.request_home_preview_if_needed();
                            if is_double {
                                self.open_selected_home_catalog();
                            }
                        }
                    }
                    ScreenId::Bios => {
                        self.state.bios.focus_files = false;
                        if idx < self.state.consoles.len() {
                            self.state.bios.selected_console = idx;
                            self.request_selected_bios();
                        }
                    }
                    _ => {}
                }
            }
            HitTarget::PreviewRow(idx) => {
                let is_double = self.clicks.register_click(target);
                self.state.home.focus_pane = HomePane::Preview;
                self.state.home.filter_active = false;
                if idx < self.state.home.preview_rows.len() {
                    self.state.home.preview_selected = idx;
                    if is_double {
                        self.toggle_selected_preview_queue();
                    }
                }
            }
            HitTarget::CatalogRow(idx) => {
                let is_double = self.clicks.register_click(target);
                self.state.wantlist.filter_active = false;
                if idx < self.state.wantlist.filtered_indices.len() {
                    self.state.wantlist.selected = idx;
                    if is_double {
                        self.toggle_selected_wantlist_queue();
                    }
                }
            }
            HitTarget::BiosRow(idx) => {
                let is_double = self.clicks.register_click(target);
                self.state.bios.focus_files = true;
                if idx < self.state.bios.entries.len() {
                    self.state.bios.selected_file = idx;
                    if is_double && let Some(flag) = self.state.bios.checked.get_mut(idx) {
                        *flag = !*flag;
                    }
                }
            }
            HitTarget::HistoryRow(idx) => {
                self.state.history.filter_active = false;
                if idx < self.state.history.filtered_indices.len() {
                    self.state.history.selected = idx;
                }
            }
            HitTarget::CoverageRow(idx) => {
                let is_double = self.clicks.register_click(target);
                if let Some(console) = self
                    .state
                    .coverage
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.rows.get(idx))
                    .map(|r| r.shortname.clone())
                {
                    self.state.coverage.selected = idx;
                    if is_double {
                        self.state.open_console_catalog(&console, None);
                    }
                }
            }
            HitTarget::SettingsField(idx) => {
                let is_double = self.clicks.register_click(target);
                match self.state.screen {
                    ScreenId::Settings => {
                        if idx < SETTINGS_FIELD_COUNT {
                            self.state.settings_ui.selected_field = idx;
                            if is_double {
                                self.activate_settings_field();
                            }
                        }
                    }
                    ScreenId::Setup if self.state.setup.phase == SetupPhase::Folders => {
                        if self.state.setup.editing {
                            let _ = self.commit_setup_edit();
                        }
                        if idx == 0 {
                            self.state.setup.focus = SetupFocus::RomsInput;
                            self.begin_setup_field_edit(0);
                        } else if idx == 1 {
                            self.state.setup.focus = SetupFocus::BiosInput;
                            self.begin_setup_field_edit(1);
                        }
                    }
                    _ => {}
                }
            }
            HitTarget::Pane(pane) => match pane {
                PaneId::ConsoleRail => {
                    self.state.home.focus_pane = HomePane::Rail;
                    self.state.home.filter_active = false;
                }
                PaneId::PreviewPane => {
                    self.state.home.focus_pane = HomePane::Preview;
                    self.state.home.filter_active = false;
                }
                PaneId::FilterInput => match self.state.screen {
                    ScreenId::Home => self.state.home.filter_active = true,
                    ScreenId::Wantlist => self.state.wantlist.filter_active = true,
                    ScreenId::History => self.state.history.filter_active = true,
                    _ => {}
                },
                PaneId::ActiveTransfers => self.state.transfers.focus_outcomes = false,
                PaneId::TransferLog => self.state.transfers.focus_outcomes = true,
                PaneId::BiosConsoleList => self.state.bios.focus_files = false,
                PaneId::BiosFileList => self.state.bios.focus_files = true,
                _ => {}
            },
            _ => {}
        }
    }

    fn handle_action_button(&mut self, id: &'static str) {
        match id {
            "open_queue" | "open_download_confirm" => {
                self.state.modal = Some(ModalId::DownloadConfirm);
            }
            "open_transfers" => {
                self.state.navigate(ScreenId::Transfers);
            }
            "open_search" => {
                self.open_omni_search();
            }
            "open_palette" => {
                self.open_command_palette();
            }
            "class_all" => self.set_home_class(crate::state::ClassFilter::All),
            "class_a" => self.set_home_class(crate::state::ClassFilter::A),
            "class_b" => self.set_home_class(crate::state::ClassFilter::B),
            "class_c" => self.set_home_class(crate::state::ClassFilter::C),
            "list_all" => self.set_home_list_filter(crate::state::ListFilter::All),
            "list_has" => self.set_home_list_filter(crate::state::ListFilter::HasList),
            "list_none" => self.set_home_list_filter(crate::state::ListFilter::NoList),
            "refresh_home_preview" => self.refresh_selected_home_preview(),
            "sync_catalogs" => self.start_catalog_sync(true),
            "open_catalog" => self.open_selected_home_catalog(),
            "cycle_sort" => {
                self.state.wantlist.sort_mode = self.state.wantlist.sort_mode.next();
                self.state.refilter_wantlist();
            }
            "refresh_catalog" => {
                if !self.state.wantlist.console.is_empty() {
                    let console = self.state.wantlist.console.clone();
                    self.state.wantlist.loading = true;
                    self.state.push_cmd(BackendCmd::LoadCatalog {
                        console,
                        force_refresh: true,
                    });
                }
            }
            "toggle_pause" => self.toggle_pause(),
            "open_cancel_confirm" => {
                if self.state.transfers.in_progress || !self.state.transfers.active.is_empty() {
                    self.state.modal = Some(ModalId::CancelConfirm);
                }
            }
            "download_bios" => self.trigger_bios_download(),
            "hist_all" => self.set_history_filter(HistoryFilter::All),
            "hist_verified" => self.set_history_filter(HistoryFilter::Verified),
            "hist_unverified" => self.set_history_filter(HistoryFilter::Unverified),
            "hist_failed" => self.set_history_filter(HistoryFilter::Failed),
            "hist_cancelled" => self.set_history_filter(HistoryFilter::Cancelled),
            "export_coverage_md" => {
                self.state.push_cmd(BackendCmd::ExportCoverageMarkdown);
            }
            "export_coverage_json" => {
                self.state.push_cmd(BackendCmd::ExportCoverageJson);
            }
            "toggle_coverage_failed" => {
                self.state.coverage.show_failed = !self.state.coverage.show_failed;
            }
            "save_settings" => {
                self.state.push_cmd(BackendCmd::SaveSettings(
                    self.state.settings_ui.values.clone(),
                ));
            }
            "browse_settings_dir" => self.open_settings_dir_picker(),
            "setup_browse_roms" => {
                if self.state.setup.editing {
                    let _ = self.commit_setup_edit();
                }
                self.state.setup.focus = SetupFocus::RomsBrowse;
                self.open_setup_dir_picker_for(0);
            }
            "setup_browse_bios" => {
                if self.state.setup.editing {
                    let _ = self.commit_setup_edit();
                }
                self.state.setup.focus = SetupFocus::BiosBrowse;
                self.open_setup_dir_picker_for(1);
            }
            "setup_save" => {
                if !self.state.setup.editing || self.commit_setup_edit() {
                    self.state.setup.focus = SetupFocus::SaveButton;
                    self.submit_setup();
                }
            }
            "setup_cancel" => {
                self.state.setup.editing = false;
                self.state.exit_code = Some(2);
            }
            "setup_skip_sync" => {
                self.finish_setup_to_home(Some(
                    "Opened Home · remaining game lists will finish syncing in the background"
                        .to_string(),
                ));
            }
            _ => {}
        }
    }

    /// Apply one asynchronous [`BackendEvent`] to the pure [`AppState`].
    pub fn handle_backend_event(&mut self, event: BackendEvent) {
        match event {
            BackendEvent::InitialData {
                consoles,
                settings,
                needs_setup,
                torrent_missing,
            } => {
                self.state.consoles = consoles;
                self.state.settings = settings.clone();
                self.state.settings_ui.values = settings.clone();
                self.state.setup.values = settings;
                self.state.refilter_home_consoles();
                if needs_setup {
                    self.state.screen = ScreenId::Setup;
                    self.state.setup.phase = SetupPhase::Folders;
                } else if self.state.screen == ScreenId::Setup
                    && self.state.setup.phase == SetupPhase::Syncing
                {
                    if torrent_missing {
                        self.state.setup.pending_torrent_setup = true;
                    }
                    self.start_catalog_sync(false);
                } else {
                    self.state.request_home_preview_if_needed();
                    self.start_catalog_sync(false);
                    if torrent_missing {
                        self.state.modal = Some(ModalId::TorrentSetup);
                    }
                }
            }
            BackendEvent::ConsolesUpdated(consoles) => {
                self.state.consoles = consoles;
                self.state.refilter_home_consoles();
            }
            BackendEvent::CatalogSyncStarted { total, unloaded } => {
                self.state.catalog_sync.active = total > 0;
                self.state.catalog_sync.done = 0;
                self.state.catalog_sync.total = total;
                self.state.catalog_sync.unloaded_remaining = unloaded;
            }
            BackendEvent::ConsoleCatalogSynced {
                console,
                title_count,
                cache_age,
                was_cached,
                done,
                total,
            } => {
                self.state.catalog_sync.active = done < total;
                self.state.catalog_sync.done = done;
                self.state.catalog_sync.total = total;
                if !was_cached {
                    self.state.catalog_sync.unloaded_remaining =
                        self.state.catalog_sync.unloaded_remaining.saturating_sub(1);
                }
                if self.state.screen == ScreenId::Setup
                    && self.state.setup.phase == SetupPhase::Syncing
                {
                    self.state.setup.sync_games_found = self
                        .state
                        .setup
                        .sync_games_found
                        .saturating_add(title_count);
                    self.state.setup.sync_current = Some(console.clone());
                    if title_count > 0 {
                        self.state
                            .setup
                            .sync_recent
                            .push((console.clone(), title_count));
                        if self.state.setup.sync_recent.len() > 4 {
                            let excess = self.state.setup.sync_recent.len() - 4;
                            self.state.setup.sync_recent.drain(0..excess);
                        }
                    }
                }
                self.state.update_console_catalog_status(
                    &console,
                    title_count,
                    cache_age,
                    true,
                    was_cached,
                );
                self.state.refilter_home_consoles();
                // If the currently highlighted console just finished loading or
                // revalidating with fresh titles, refresh its Preview pane silently.
                if title_count > 0
                    && self.state.home.preview_console.as_deref() == Some(console.as_str())
                    && (!was_cached || self.state.home.preview_rows.len() != title_count)
                {
                    self.state.home.pending_preview_fetch = None;
                    if self.state.home.preview_rows.is_empty() {
                        self.state.home.preview_loading = true;
                    }
                    self.state
                        .push_cmd(BackendCmd::LoadWantlistPreview { console });
                }
            }
            BackendEvent::CatalogSyncFinished {
                loaded,
                refreshed,
                empty: _,
            } => {
                let user_triggered = self.state.catalog_sync.user_triggered;
                self.state.catalog_sync.active = false;
                self.state.catalog_sync.user_triggered = false;
                self.state.catalog_sync.unloaded_remaining = 0;
                if self.state.screen == ScreenId::Setup
                    && self.state.setup.phase == SetupPhase::Syncing
                {
                    let msg = if loaded > 0 {
                        format!("Setup complete · loaded game lists for {loaded} consoles")
                    } else {
                        "Setup complete · config.yml created".to_string()
                    };
                    self.finish_setup_to_home(Some(msg));
                    return;
                }
                if loaded > 0 && refreshed > 0 {
                    self.state.show_toast(
                        format!("Loaded {loaded} game lists · updated {refreshed}"),
                        ToastKind::Success,
                    );
                } else if loaded > 0 {
                    self.state.show_toast(
                        format!("Loaded game lists for {loaded} consoles"),
                        ToastKind::Success,
                    );
                } else if refreshed > 0 {
                    self.state.show_toast(
                        format!("Updated {refreshed} console game lists"),
                        ToastKind::Success,
                    );
                } else if user_triggered {
                    self.state.show_toast(
                        "All console game lists are already up to date",
                        ToastKind::Info,
                    );
                }
            }
            BackendEvent::WantlistPreviewLoaded {
                console,
                rows,
                cache_age,
                cached,
            } => {
                let row_count = rows.len();
                if row_count > 0 {
                    self.state.update_console_catalog_status(
                        &console,
                        row_count,
                        cache_age.clone(),
                        false,
                        true,
                    );
                    self.state.refilter_home_consoles();
                }
                if self.state.home.preview_console.as_deref() == Some(console.as_str()) {
                    self.state.home.preview_rows = rows;
                    self.state.home.preview_cache_age = cache_age;
                    self.state.home.preview_cached = cached;
                    self.state.home.preview_loading = false;
                    if self.state.home.preview_rows.is_empty() {
                        self.state.home.preview_selected = 0;
                    } else if self.state.home.preview_selected >= self.state.home.preview_rows.len()
                    {
                        self.state.home.preview_selected = self.state.home.preview_rows.len() - 1;
                    }
                }
            }
            BackendEvent::CatalogLoaded {
                console,
                rows,
                cache_age,
                from_cache,
            } => {
                let row_count = rows.len();
                self.state.update_console_catalog_status(
                    &console,
                    row_count,
                    cache_age.clone(),
                    !from_cache,
                    false,
                );
                self.state.refilter_home_consoles();
                if self.state.wantlist.console == console {
                    self.state.wantlist.rows = rows;
                    self.state.wantlist.cache_age = cache_age;
                    self.state.wantlist.from_cache = from_cache;
                    self.state.wantlist.loading = false;
                    self.state.refilter_wantlist();
                    if let Some(target_title) = self.state.wantlist.pending_select_title.take()
                        && let Some(pos) =
                            self.state
                                .wantlist
                                .filtered_indices
                                .iter()
                                .position(|&idx| {
                                    self.state
                                        .wantlist
                                        .rows
                                        .get(idx)
                                        .is_some_and(|r| r.title == target_title)
                                })
                    {
                        self.state.wantlist.selected = pos;
                    }
                }
            }
            BackendEvent::OmniSearchLoaded {
                hits,
                uncached_consoles,
            } => {
                self.state.omni_search.hits = hits;
                self.state.omni_search.uncached_consoles = uncached_consoles;
                self.state.omni_search.loading = false;
                self.state.refilter_omni_search();
            }
            BackendEvent::TransferProgress {
                item_id,
                console,
                title,
                provider,
                phase,
                bytes_done,
                bytes_total,
                speed_bps,
            } => {
                self.state.transfers.in_progress = true;
                if let Some(existing) = self
                    .state
                    .transfers
                    .active
                    .iter_mut()
                    .find(|t| t.item_id == item_id)
                {
                    existing.provider = provider;
                    existing.phase = phase;
                    existing.bytes_done = bytes_done;
                    existing.bytes_total = bytes_total;
                    existing.speed_bps = speed_bps;
                } else {
                    self.state.transfers.active.push(ActiveTransfer {
                        item_id,
                        console,
                        title,
                        provider,
                        phase,
                        bytes_done,
                        bytes_total,
                        speed_bps,
                    });
                }
            }
            BackendEvent::TransferFinished {
                item_id,
                console,
                title,
                status,
                provider,
                detail,
            } => {
                self.state.transfers.active.retain(|t| t.item_id != item_id);
                if self.state.transfers.active_selected >= self.state.transfers.active.len() {
                    self.state.transfers.active_selected =
                        self.state.transfers.active.len().saturating_sub(1);
                }
                self.state
                    .transfers
                    .push_outcome(console, title, status, provider, detail);
            }
            BackendEvent::TransferBatchComplete {
                verified,
                unverified,
                failed,
                cancelled,
            } => {
                self.state.transfers.in_progress = false;
                self.state.transfers.active.clear();
                let kind = if failed > 0 {
                    ToastKind::Warning
                } else {
                    ToastKind::Success
                };
                self.state.show_toast(
                    format!(
                        "Batch complete: {verified} verified, {unverified} unverified, {failed} failed, {cancelled} cancelled"
                    ),
                    kind,
                );
            }
            BackendEvent::BiosLoaded { console, entries } => {
                let matches_selected = self
                    .state
                    .consoles
                    .get(self.state.bios.selected_console)
                    .is_some_and(|c| c.shortname == console);
                if matches_selected {
                    self.state.bios.checked = vec![false; entries.len()];
                    self.state.bios.entries = entries;
                    self.state.bios.selected_file = 0;
                    self.state.bios.file_scroll = 0;
                    self.state.bios.loading = false;
                }
            }
            BackendEvent::BiosProgress {
                console: _,
                filename,
                bytes_done,
                bytes_total,
                done,
                error,
            } => {
                if let Some(err) = error {
                    self.state.bios.progress_line = Some(format!("✗ {filename}: {err}"));
                    self.state
                        .show_toast(format!("BIOS {filename} failed: {err}"), ToastKind::Error);
                } else if done {
                    self.state.bios.progress_line = Some(format!("✓ {filename} installed"));
                    if let Some(entry) = self
                        .state
                        .bios
                        .entries
                        .iter_mut()
                        .find(|e| e.filename == filename)
                    {
                        entry.installed = true;
                    }
                    self.state
                        .show_toast(format!("BIOS {filename} installed"), ToastKind::Success);
                } else {
                    let pct = bytes_total
                        .filter(|&t| t > 0)
                        .map(|t| format!("{}%", (bytes_done * 100 / t).min(100)))
                        .unwrap_or_else(|| format!("{bytes_done} B"));
                    self.state.bios.progress_line = Some(format!("↓ {filename} ({pct})"));
                }
            }
            BackendEvent::HistoryLoaded { rows } => {
                self.state.history.rows = rows;
                self.state.history.loading = false;
                self.state.refilter_history();
            }
            BackendEvent::VerifyFinished {
                console,
                verified,
                unverified,
                failed,
            } => {
                let kind = if failed > 0 {
                    ToastKind::Warning
                } else {
                    ToastKind::Success
                };
                self.state.show_toast(
                    format!(
                        "Verified {console}: {verified} ok, {unverified} unverified, {failed} failed"
                    ),
                    kind,
                );
                self.state.push_cmd(BackendCmd::LoadHistory);
            }
            BackendEvent::CoverageLoaded(snapshot) => {
                let len = snapshot.rows.len();
                self.state.coverage.snapshot = Some(snapshot);
                self.state.coverage.loading = false;
                if self.state.coverage.selected >= len {
                    self.state.coverage.selected = len.saturating_sub(1);
                }
            }
            BackendEvent::CoverageExported { format, path } => {
                self.state.show_toast(
                    format!("Exported {format} coverage to {path}"),
                    ToastKind::Success,
                );
            }
            BackendEvent::SettingsSaved(values) => {
                self.state.settings = values.clone();
                self.state.settings_ui.values = values;
                self.state.settings_ui.dirty = false;
                self.state.settings_ui.error = None;
                self.state
                    .show_toast("Settings saved to config.yml", ToastKind::Success);
            }
            BackendEvent::SetupCompleted(values) => {
                self.state.settings = values.clone();
                self.state.settings_ui.values = values;
                self.state.setup.error = None;
                let has_unloaded = self.state.consoles.iter().any(|c| {
                    c.available && c.catalog_status == crate::backend::CatalogStatus::NotFetched
                });
                if has_unloaded {
                    self.state.setup.phase = SetupPhase::Syncing;
                    self.state.setup.sync_games_found = 0;
                    self.state.setup.sync_current = None;
                    self.state.setup.sync_recent.clear();
                    self.state.setup.sync_started_tick = self.state.tick_count;
                    self.start_catalog_sync(false);
                } else {
                    self.finish_setup_to_home(Some(
                        "Setup complete · config.yml created".to_string(),
                    ));
                }
            }
            BackendEvent::DependenciesLoaded {
                platform,
                dependencies,
                capabilities,
            } => {
                self.state.dependencies.platform = platform;
                self.state.dependencies.dependencies = dependencies;
                self.state.dependencies.capabilities = capabilities;
                self.state.dependencies.loading = false;
                if self.state.dependencies.selected >= self.state.dependencies.dependencies.len() {
                    self.state.dependencies.selected =
                        self.state.dependencies.dependencies.len().saturating_sub(1);
                }
            }
            BackendEvent::DependencyInstallProgress {
                target: _,
                stage,
                bytes_done,
                bytes_total,
            } => {
                if self.state.torrent_setup.installing {
                    self.state.torrent_setup.status_line = Some(stage.clone());
                    self.state.torrent_setup.bytes_done = bytes_done;
                    self.state.torrent_setup.bytes_total = bytes_total;
                }
                if self.state.dependencies.installing {
                    self.state.dependencies.status_line = Some(stage);
                    self.state.dependencies.bytes_done = bytes_done;
                    self.state.dependencies.bytes_total = bytes_total;
                }
            }
            BackendEvent::DependencyInstallFinished {
                target,
                success,
                message,
            } => {
                self.state.torrent_setup.installing = false;
                self.state.dependencies.installing = false;
                if success {
                    self.state.torrent_setup.error = None;
                    self.state.torrent_setup.status_line = Some(message.clone());
                    self.state.dependencies.error = None;
                    self.state.dependencies.status_line = Some(message.clone());
                    if self.state.modal == Some(ModalId::TorrentSetup) && target == "qbittorrent" {
                        self.state.modal = None;
                    }
                    if self.state.modal == Some(ModalId::Dependencies) {
                        self.state.dependencies.loading = true;
                        self.state.push_cmd(BackendCmd::CheckDependencies);
                    }
                    self.state.show_toast(message, ToastKind::Success);
                } else {
                    self.state.torrent_setup.error = Some(message.clone());
                    self.state.dependencies.error = Some(message.clone());
                    self.state.show_toast(message, ToastKind::Error);
                }
            }
            BackendEvent::Toast { message, kind } => {
                self.state.show_toast(message, kind);
            }
            BackendEvent::Error { context, message } => {
                self.state.home.preview_loading = false;
                self.state.wantlist.loading = false;
                self.state.omni_search.loading = false;
                self.state.bios.loading = false;
                self.state.history.loading = false;
                self.state.coverage.loading = false;
                self.state
                    .show_toast(format!("{context}: {message}"), ToastKind::Error);
            }
        }
    }

    // ── Internal helpers ──────────────────────────────────────────────────

    fn open_omni_search(&mut self) {
        self.state.omni_search.query_input.reset();
        self.state.omni_search.selected = 0;
        self.state.omni_search.scroll_offset = 0;
        self.state.omni_search.loading = true;
        self.state.modal = Some(ModalId::OmniSearch);
        self.state.push_cmd(BackendCmd::LoadOmniSearch {
            warm_uncached: false,
        });
    }

    fn open_command_palette(&mut self) {
        self.state.command_palette.query_input.reset();
        self.state.command_palette.selected = 0;
        self.state.command_palette.scroll_offset = 0;
        self.refilter_command_palette();
        self.state.modal = Some(ModalId::CommandPalette);
    }

    fn open_dependencies(&mut self) {
        self.state.dependencies.loading = true;
        self.state.dependencies.error = None;
        self.state.modal = Some(ModalId::Dependencies);
        self.state.push_cmd(BackendCmd::CheckDependencies);
    }

    fn refilter_command_palette(&mut self) {
        let query = self.state.command_palette.query_input.value().trim();
        if query.is_empty() {
            self.state.command_palette.filtered_indices = (0..PALETTE_COMMANDS.len()).collect();
        } else {
            let labels: Vec<String> = PALETTE_COMMANDS
                .iter()
                .map(|c| format!("{} {}", c.label, c.shortcut))
                .collect();
            self.state.command_palette.filtered_indices = fuzzy_filter_indices(query, &labels);
        }
        if self.state.command_palette.filtered_indices.is_empty() {
            self.state.command_palette.selected = 0;
            self.state.command_palette.scroll_offset = 0;
        } else if self.state.command_palette.selected
            >= self.state.command_palette.filtered_indices.len()
        {
            self.state.command_palette.selected =
                self.state.command_palette.filtered_indices.len() - 1;
        }
    }

    fn execute_selected_palette_command(&mut self) {
        let Some(&cmd_idx) = self
            .state
            .command_palette
            .filtered_indices
            .get(self.state.command_palette.selected)
        else {
            self.state.modal = None;
            return;
        };
        let action = PALETTE_COMMANDS[cmd_idx].action;
        self.state.modal = None;
        match action {
            PaletteAction::GoHome => {
                self.state.navigate(ScreenId::Home);
                self.state.request_home_preview_if_needed();
            }
            PaletteAction::GoTransfers => self.state.navigate(ScreenId::Transfers),
            PaletteAction::GoBios => self.state.navigate(ScreenId::Bios),
            PaletteAction::GoHistory => self.state.navigate(ScreenId::History),
            PaletteAction::GoCoverage => self.state.navigate(ScreenId::Coverage),
            PaletteAction::GoSettings => self.state.navigate(ScreenId::Settings),
            PaletteAction::OpenDependencies => self.open_dependencies(),
            PaletteAction::OpenOmniSearch => self.open_omni_search(),
            PaletteAction::OpenDownloadConfirm => {
                self.state.modal = Some(ModalId::DownloadConfirm);
            }
            PaletteAction::SyncCatalogs => self.start_catalog_sync(true),
            PaletteAction::OpenHelp => {
                self.state.help.scroll_offset = 0;
                self.state.modal = Some(ModalId::Help);
            }
            PaletteAction::TogglePause => self.toggle_pause(),
            PaletteAction::Quit => self.state.exit_code = Some(0),
        }
    }

    fn open_selected_omni_hit(&mut self) {
        let Some(&hit_idx) = self
            .state
            .omni_search
            .filtered_indices
            .get(self.state.omni_search.selected)
        else {
            return;
        };
        let Some(hit) = self.state.omni_search.hits.get(hit_idx).cloned() else {
            return;
        };
        self.state.modal = None;
        self.state
            .open_console_catalog(&hit.console, Some(hit.title));
    }

    fn toggle_selected_omni_hit_queue(&mut self) {
        let Some(&hit_idx) = self
            .state
            .omni_search
            .filtered_indices
            .get(self.state.omni_search.selected)
        else {
            return;
        };
        let Some(hit) = self.state.omni_search.hits.get(hit_idx).cloned() else {
            return;
        };
        let added = self.state.toggle_queue(QueuedItem {
            console: hit.console,
            title: hit.title.clone(),
            region: hit.region,
            item_id: None,
            rank: hit.rank,
        });
        let verb = if added { "Queued" } else { "Removed" };
        self.state
            .show_toast(format!("{verb} {}", hit.title), ToastKind::Info);
    }

    fn confirm_start_downloads(&mut self) {
        if self.state.queue.is_empty() {
            self.state.modal = None;
            self.state
                .show_toast("Queue is empty — nothing to download", ToastKind::Info);
            return;
        }
        let items = self.state.queued_requests();
        let count = items.len();
        self.state.queue.clear();
        self.state.transfers.in_progress = true;
        self.state.transfers.paused = false;
        self.state.modal = None;
        self.state.navigate(ScreenId::Transfers);
        self.state.push_cmd(BackendCmd::StartDownloads { items });
        self.state
            .show_toast(format!("Started {count} queued downloads"), ToastKind::Info);
    }

    fn toggle_pause(&mut self) {
        self.state.transfers.paused = !self.state.transfers.paused;
        let paused = self.state.transfers.paused;
        self.state.push_cmd(BackendCmd::SetPaused(paused));
        self.state.show_toast(
            if paused {
                "Transfers paused"
            } else {
                "Transfers resumed"
            },
            ToastKind::Info,
        );
    }

    fn set_home_class(&mut self, filter: crate::state::ClassFilter) {
        self.state.home.class_filter = filter;
        self.state.refilter_home_consoles();
        self.state.request_home_preview_if_needed();
    }

    fn set_home_list_filter(&mut self, filter: crate::state::ListFilter) {
        self.state.home.list_filter = filter;
        self.state.refilter_home_consoles();
        self.state.request_home_preview_if_needed();
    }

    fn start_catalog_sync(&mut self, user_triggered: bool) {
        if self.state.catalog_sync.active {
            if user_triggered {
                self.state.show_toast(
                    "Background game-list sync is already running",
                    ToastKind::Info,
                );
            }
            return;
        }
        let available_count = self.state.consoles.iter().filter(|c| c.available).count();
        if available_count == 0 {
            if user_triggered {
                self.state.show_toast(
                    "No console providers configured to sync",
                    ToastKind::Warning,
                );
            }
            return;
        }
        let unloaded = self
            .state
            .consoles
            .iter()
            .filter(|c| {
                c.available && c.catalog_status == crate::backend::CatalogStatus::NotFetched
            })
            .count();
        self.state.catalog_sync.active = true;
        self.state.catalog_sync.user_triggered = user_triggered;
        self.state.catalog_sync.done = 0;
        self.state.catalog_sync.total = if user_triggered {
            available_count
        } else {
            unloaded
        };
        self.state.catalog_sync.unloaded_remaining = unloaded;
        self.state.push_cmd(BackendCmd::SyncCatalogs {
            force_all: user_triggered,
        });
    }

    fn refresh_selected_home_preview(&mut self) {
        let Some(console) = self.state.selected_home_console().cloned() else {
            return;
        };
        if !console.available {
            self.state.show_toast(
                format!("No providers configured for {}", console.display_name),
                ToastKind::Warning,
            );
            return;
        }
        self.state.home.pending_preview_fetch = None;
        self.state.home.preview_console = Some(console.shortname.clone());
        self.state.home.preview_loading = true;
        self.state.push_cmd(BackendCmd::RefreshHomePreview {
            console: console.shortname,
        });
    }

    fn set_history_filter(&mut self, filter: HistoryFilter) {
        self.state.history.status_filter = filter;
        self.state.refilter_history();
    }

    fn move_home_selection(&mut self, delta: isize) {
        match self.state.home.focus_pane {
            HomePane::Rail => {
                let prev = self.state.home.selected_console;
                move_index(
                    &mut self.state.home.selected_console,
                    delta,
                    self.state.home.filtered_consoles.len(),
                );
                if self.state.home.selected_console != prev {
                    self.state.request_home_preview_if_needed();
                }
            }
            HomePane::Preview => {
                move_index(
                    &mut self.state.home.preview_selected,
                    delta,
                    self.state.home.preview_rows.len(),
                );
            }
        }
    }

    fn open_selected_home_catalog(&mut self) {
        let Some(console) = self
            .state
            .selected_home_console()
            .map(|c| c.shortname.clone())
        else {
            return;
        };
        let select_title = if self.state.home.focus_pane == HomePane::Preview {
            self.state
                .home
                .preview_rows
                .get(self.state.home.preview_selected)
                .map(|r| r.title.clone())
        } else {
            None
        };
        self.state.open_console_catalog(&console, select_title);
    }

    fn toggle_selected_preview_queue(&mut self) {
        let Some(console) = self
            .state
            .selected_home_console()
            .map(|c| c.shortname.clone())
        else {
            return;
        };
        let Some(row) = self
            .state
            .home
            .preview_rows
            .get(self.state.home.preview_selected)
            .cloned()
        else {
            return;
        };
        self.state.toggle_queue(QueuedItem {
            console,
            title: row.title,
            region: row.region,
            item_id: row.item_id,
            rank: row.rank,
        });
    }

    fn toggle_selected_wantlist_queue(&mut self) {
        let Some(&row_idx) = self
            .state
            .wantlist
            .filtered_indices
            .get(self.state.wantlist.selected)
        else {
            return;
        };
        let Some(row) = self.state.wantlist.rows.get(row_idx).cloned() else {
            return;
        };
        let console = self.state.wantlist.console.clone();
        self.state.toggle_queue(QueuedItem {
            console,
            title: row.title,
            region: row.region,
            item_id: row.item_id,
            rank: row.rank,
        });
    }

    fn move_transfers_selection(&mut self, delta: isize) {
        if self.state.transfers.focus_outcomes {
            move_index(
                &mut self.state.transfers.outcome_selected,
                delta,
                self.state.transfers.outcomes.len(),
            );
        } else {
            move_index(
                &mut self.state.transfers.active_selected,
                delta,
                self.state.transfers.active.len(),
            );
        }
    }

    fn move_bios_selection(&mut self, delta: isize) {
        if self.state.bios.focus_files {
            move_index(
                &mut self.state.bios.selected_file,
                delta,
                self.state.bios.entries.len(),
            );
        } else {
            let prev = self.state.bios.selected_console;
            move_index(
                &mut self.state.bios.selected_console,
                delta,
                self.state.consoles.len(),
            );
            if self.state.bios.selected_console != prev {
                self.request_selected_bios();
            }
        }
    }

    fn request_selected_bios(&mut self) {
        if let Some(console) = self.state.consoles.get(self.state.bios.selected_console) {
            let shortname = console.shortname.clone();
            self.state.bios.loading = true;
            self.state
                .push_cmd(BackendCmd::LoadBios { console: shortname });
        }
    }

    fn trigger_bios_download(&mut self) {
        let Some(console) = self
            .state
            .consoles
            .get(self.state.bios.selected_console)
            .map(|c| c.shortname.clone())
        else {
            return;
        };
        let filenames: Vec<String> = self
            .state
            .bios
            .entries
            .iter()
            .enumerate()
            .filter(|(idx, _)| self.state.bios.checked.get(*idx).copied().unwrap_or(false))
            .map(|(_, e)| e.filename.clone())
            .collect();
        if filenames.is_empty() {
            self.state
                .show_toast("Select at least one BIOS file with Space", ToastKind::Info);
            return;
        }
        self.state
            .push_cmd(BackendCmd::DownloadBios { console, filenames });
    }

    fn activate_settings_field(&mut self) {
        let idx = self.state.settings_ui.selected_field;
        if idx >= SETTINGS_FIELD_COUNT {
            return;
        }
        let spec = SETTINGS_FIELDS[idx];
        if spec.is_toggle {
            toggle_field(&mut self.state.settings_ui.values, idx);
            self.state.settings_ui.dirty = true;
            self.state.settings_ui.error = None;
        } else {
            let raw = raw_field_value(&self.state.settings_ui.values, idx);
            self.state.settings_ui.edit_input = Input::from(raw);
            self.state.settings_ui.editing = true;
            self.state.settings_ui.error = None;
        }
    }

    fn begin_setup_field_edit(&mut self, field_idx: usize) {
        let raw = raw_field_value(&self.state.setup.values, field_idx);
        self.state.setup.edit_input = Input::from(raw);
        self.state.setup.editing = true;
        self.state.setup.error = None;
    }

    fn commit_setup_edit(&mut self) -> bool {
        let Some(field_idx) = self.state.setup.focus.dir_field_index() else {
            self.state.setup.editing = false;
            return true;
        };
        let raw = self.state.setup.edit_input.value().to_string();
        match apply_field_edit(&mut self.state.setup.values, field_idx, &raw) {
            Ok(()) => {
                self.state.setup.editing = false;
                self.state.setup.error = None;
                true
            }
            Err(err) => {
                self.state.setup.error = Some(err);
                false
            }
        }
    }

    fn submit_setup(&mut self) {
        if self.state.setup.values.roms_root.as_os_str().is_empty()
            || self.state.setup.values.bios_root.as_os_str().is_empty()
        {
            self.state.setup.error = Some("Games and BIOS folders must not be empty.".to_string());
            return;
        }
        self.state.setup.error = None;
        self.state
            .push_cmd(BackendCmd::CompleteSetup(self.state.setup.values.clone()));
    }

    fn finish_setup_to_home(&mut self, toast: Option<String>) {
        self.state.setup.phase = SetupPhase::Folders;
        self.state.screen = ScreenId::Home;
        self.state.request_home_preview_if_needed();
        if self.state.setup.pending_torrent_setup {
            self.state.setup.pending_torrent_setup = false;
            self.state.modal = Some(ModalId::TorrentSetup);
        }
        if let Some(msg) = toast {
            self.state.show_toast(msg, ToastKind::Success);
        }
    }

    fn open_settings_dir_picker(&mut self) {
        let idx = self.state.settings_ui.selected_field;
        if idx < SETTINGS_FIELD_COUNT && SETTINGS_FIELDS[idx].is_dir {
            let initial = dir_field_path(&self.state.settings_ui.values, idx);
            let title = format!("Select {}", SETTINGS_FIELDS[idx].label);
            self.state.dir_picker = Some(DirPickerState::new(title, initial));
            self.state.modal = Some(ModalId::DirPicker(DirPickerTarget::SettingsField(idx)));
        }
    }

    fn open_setup_dir_picker_for(&mut self, field_idx: usize) {
        if field_idx < SETTINGS_FIELD_COUNT && SETTINGS_FIELDS[field_idx].is_dir {
            let initial = dir_field_path(&self.state.setup.values, field_idx);
            let title = format!("Select {}", SETTINGS_FIELDS[field_idx].label);
            self.state.dir_picker = Some(DirPickerState::new(title, initial));
            self.state.modal = Some(ModalId::DirPicker(DirPickerTarget::SetupField(field_idx)));
        }
    }

    fn apply_dir_picker_action(&mut self, target: DirPickerTarget, action: DirPickerAction) {
        match action {
            DirPickerAction::None => {}
            DirPickerAction::Cancelled => {
                self.state.dir_picker = None;
                self.state.modal = None;
            }
            DirPickerAction::Selected(path) => {
                match target {
                    DirPickerTarget::SettingsField(idx) => {
                        set_dir_field_path(&mut self.state.settings_ui.values, idx, path);
                        self.state.settings_ui.dirty = true;
                        self.state.settings_ui.error = None;
                    }
                    DirPickerTarget::SetupField(idx) => {
                        set_dir_field_path(&mut self.state.setup.values, idx, path);
                        self.state.setup.error = None;
                    }
                }
                self.state.dir_picker = None;
                self.state.modal = None;
            }
        }
    }
}

/// Run the interactive Operate-mode Ratatui TUI against `backend` until exit.
///
/// Exit codes:
/// - `0`: normal user quit
/// - `2`: first-run setup cancelled before completion
/// - `Err(io::Error)`: fatal terminal I/O error (callers map to exit code `1`)
pub async fn run_tui<B: TuiBackend>(backend: Arc<B>) -> io::Result<i32> {
    let mut guard = TerminalGuard::enter()?;
    let mut app = RetrofetchTui::new(backend);

    app.state.push_cmd(BackendCmd::LoadInitial);
    app.dispatch_pending_cmds();

    let mut events = EventStream::new();
    let mut ticker = tokio::time::interval(TICK_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut fatal_err: Option<io::Error> = None;

    while app.state.exit_code.is_none() {
        if let Err(err) = guard.terminal_mut().draw(|frame| app.render_frame(frame)) {
            fatal_err = Some(err);
            break;
        }

        tokio::select! {
            maybe_ev = events.next() => {
                match maybe_ev {
                    Some(Ok(CrosstermEvent::Key(key))) => app.handle_key(key),
                    Some(Ok(CrosstermEvent::Mouse(mouse))) => app.handle_mouse(mouse),
                    Some(Ok(CrosstermEvent::Resize(_, _))) => {}
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        fatal_err = Some(err);
                        break;
                    }
                    None => {
                        app.state.exit_code = Some(0);
                        break;
                    }
                }
            }
            maybe_be = app.event_rx.recv() => {
                if let Some(be) = maybe_be {
                    app.handle_backend_event(be);
                }
            }
            _ = ticker.tick() => {
                app.tick();
            }
        }

        app.dispatch_pending_cmds();
    }

    // Ensure BackendCmd::Shutdown is always dispatched cleanly on exit.
    app.backend
        .handle_cmd(BackendCmd::Shutdown, app.event_tx.clone())
        .await;
    let _ = guard.restore();

    if let Some(err) = fatal_err {
        return Err(err);
    }
    Ok(app.state.exit_code.unwrap_or(0))
}

fn move_index(selected: &mut usize, delta: isize, len: usize) {
    if len == 0 {
        *selected = 0;
        return;
    }
    let next = if delta < 0 {
        selected.saturating_sub(delta.unsigned_abs())
    } else {
        selected.saturating_add(delta as usize)
    };
    *selected = next.min(len - 1);
}

fn dir_field_path(values: &SettingsValues, idx: usize) -> PathBuf {
    match idx {
        0 => values.roms_root.clone(),
        1 => values.bios_root.clone(),
        2 => values.cache_dir.clone(),
        _ => PathBuf::from("."),
    }
}

fn set_dir_field_path(values: &mut SettingsValues, idx: usize, path: PathBuf) {
    match idx {
        0 => values.roms_root = path,
        1 => values.bios_root = path,
        2 => values.cache_dir = path,
        _ => {}
    }
}

fn raw_field_value(values: &SettingsValues, idx: usize) -> String {
    match idx {
        5 => values
            .max_game_size_gb
            .map(|v| format!("{v}"))
            .unwrap_or_default(),
        _ => format_field_value(values, idx),
    }
}

fn toggle_field(values: &mut SettingsValues, idx: usize) {
    match idx {
        6 => values.extract_archives = !values.extract_archives,
        7 => {
            values.torrent_mode = match values.torrent_mode {
                TorrentMode::Managed => TorrentMode::Existing,
                TorrentMode::Existing => TorrentMode::Disabled,
                TorrentMode::Disabled => TorrentMode::Managed,
            };
        }
        _ => {}
    }
}

fn apply_field_edit(values: &mut SettingsValues, idx: usize, raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    match idx {
        0 => {
            if trimmed.is_empty() {
                return Err("ROMs root cannot be empty".to_string());
            }
            values.roms_root = PathBuf::from(trimmed);
        }
        1 => {
            if trimmed.is_empty() {
                return Err("BIOS root cannot be empty".to_string());
            }
            values.bios_root = PathBuf::from(trimmed);
        }
        2 => {
            if trimmed.is_empty() {
                return Err("Cache dir cannot be empty".to_string());
            }
            values.cache_dir = PathBuf::from(trimmed);
        }
        3 => {
            let n: usize = trimmed
                .parse()
                .map_err(|_| "Default limit must be an integer (1..=1000)".to_string())?;
            if !(1..=1000).contains(&n) {
                return Err("Default limit must be between 1 and 1000".to_string());
            }
            values.default_limit = n;
        }
        4 => {
            let n: usize = trimmed
                .parse()
                .map_err(|_| "Max concurrent must be an integer (1..=16)".to_string())?;
            if !(1..=16).contains(&n) {
                return Err("Max concurrent must be between 1 and 16".to_string());
            }
            values.max_concurrent_downloads = n;
        }
        5 => {
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("unlimited") {
                values.max_game_size_gb = None;
            } else {
                let n: f64 = trimmed
                    .parse()
                    .map_err(|_| "Max game size must be a positive number in GB".to_string())?;
                if !n.is_finite() || n <= 0.0 {
                    return Err("Max game size must be greater than 0".to_string());
                }
                values.max_game_size_gb = Some(n);
            }
        }
        8 => {
            if trimmed.is_empty() {
                return Err("qBittorrent URL cannot be empty".to_string());
            }
            values.qbittorrent_url = trimmed.to_string();
        }
        9 => {
            let regions: Vec<String> = trimmed
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if regions.is_empty() {
                return Err("Region priority must list at least one region".to_string());
            }
            values.region_priority = regions;
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::backend::{
        BackendFuture, BiosEntryView, CatalogRow, ConsoleSummary, CoverageFailedGame,
        CoverageRowView, CoverageSnapshot, GlobalSearchHit, HistoryRow,
    };
    use crate::theme::{ColorTier, StatusKind};

    #[derive(Default)]
    struct MockBackend {
        cmds: Mutex<Vec<BackendCmd>>,
        needs_setup: bool,
        torrent_missing: bool,
    }

    impl MockBackend {
        fn recorded_cmds(&self) -> Vec<BackendCmd> {
            self.cmds.lock().expect("lock").clone()
        }
    }

    impl TuiBackend for MockBackend {
        fn handle_cmd(
            &self,
            cmd: BackendCmd,
            tx: UnboundedSender<BackendEvent>,
        ) -> BackendFuture<'_, ()> {
            self.cmds.lock().expect("lock").push(cmd.clone());
            Box::pin(async move {
                match cmd {
                    BackendCmd::LoadInitial => {
                        let _ = tx.send(BackendEvent::InitialData {
                            consoles: sample_consoles(),
                            settings: SettingsValues::default(),
                            needs_setup: self.needs_setup,
                            torrent_missing: self.torrent_missing,
                        });
                    }
                    BackendCmd::LoadWantlistPreview { console }
                    | BackendCmd::FetchHomePreview { console }
                    | BackendCmd::RefreshHomePreview { console } => {
                        let _ = tx.send(BackendEvent::WantlistPreviewLoaded {
                            console,
                            rows: sample_catalog_rows(5),
                            cache_age: Some("2m ago".to_string()),
                            cached: true,
                        });
                    }
                    BackendCmd::SyncCatalogs { .. } => {
                        let _ = tx.send(BackendEvent::CatalogSyncFinished {
                            loaded: 0,
                            refreshed: 0,
                            empty: 0,
                        });
                    }
                    BackendCmd::LoadCatalog { console, .. } => {
                        let _ = tx.send(BackendEvent::CatalogLoaded {
                            console,
                            rows: sample_catalog_rows(12),
                            cache_age: Some("just now".to_string()),
                            from_cache: true,
                        });
                    }
                    BackendCmd::LoadOmniSearch { .. } => {
                        let _ = tx.send(BackendEvent::OmniSearchLoaded {
                            hits: vec![
                                GlobalSearchHit {
                                    console: "snes".to_string(),
                                    console_display: "Super Nintendo".to_string(),
                                    title: "Chrono Trigger".to_string(),
                                    region: "USA".to_string(),
                                    status: StatusKind::Idle,
                                    source: "myrient".to_string(),
                                    rank: 1,
                                },
                                GlobalSearchHit {
                                    console: "gba".to_string(),
                                    console_display: "Game Boy Advance".to_string(),
                                    title: "Metroid Fusion".to_string(),
                                    region: "USA".to_string(),
                                    status: StatusKind::Verified,
                                    source: "myrient".to_string(),
                                    rank: 2,
                                },
                            ],
                            uncached_consoles: vec!["ps2".to_string()],
                        });
                    }
                    BackendCmd::LoadBios { console } => {
                        let _ = tx.send(BackendEvent::BiosLoaded {
                            console,
                            entries: vec![BiosEntryView {
                                filename: "scph1001.bin".to_string(),
                                description: "PlayStation US BIOS".to_string(),
                                required: true,
                                installed: false,
                                size_bytes: Some(524_288),
                            }],
                        });
                    }
                    BackendCmd::LoadHistory => {
                        let _ = tx.send(BackendEvent::HistoryLoaded {
                            rows: vec![HistoryRow {
                                console: "snes".to_string(),
                                title: "Chrono Trigger".to_string(),
                                status: StatusKind::Verified,
                                source: "myrient".to_string(),
                                filename: "Chrono Trigger (USA).zip".to_string(),
                                size_bytes: Some(3_145_728),
                                sha1: Some("deadbeef".to_string()),
                                timestamp: "2026-12-21 12:00".to_string(),
                            }],
                        });
                    }
                    BackendCmd::LoadCoverage => {
                        let _ = tx.send(BackendEvent::CoverageLoaded(CoverageSnapshot {
                            rows: vec![CoverageRowView {
                                shortname: "snes".to_string(),
                                display_name: "Super Nintendo".to_string(),
                                class: "A".to_string(),
                                target: 75,
                                acquired: 50,
                                unverified: 2,
                                failed: 1,
                                pending: 22,
                                cancelled: 0,
                                status: "partial".to_string(),
                            }],
                            failed_games: vec![CoverageFailedGame {
                                console: "snes".to_string(),
                                title: "Star Fox".to_string(),
                                reason: "HTTP 404".to_string(),
                            }],
                            timestamp: "2026-12-21".to_string(),
                        }));
                    }
                    BackendCmd::SaveSettings(v) => {
                        let _ = tx.send(BackendEvent::SettingsSaved(v));
                    }
                    BackendCmd::CompleteSetup(v) => {
                        let _ = tx.send(BackendEvent::SetupCompleted(v));
                    }
                    BackendCmd::CheckDependencies => {
                        let _ = tx.send(BackendEvent::DependenciesLoaded {
                            platform: "macos-aarch64".to_string(),
                            dependencies: vec![
                                crate::backend::DependencyItemView {
                                    id: "qbittorrent".to_string(),
                                    name: "qBittorrent 5.2.3".to_string(),
                                    feature: "Managed BitTorrent".to_string(),
                                    installed: false,
                                    auto_installable: true,
                                    detail: "Missing — auto-installs official 5.2.3 DMG"
                                        .to_string(),
                                },
                                crate::backend::DependencyItemView {
                                    id: "rar".to_string(),
                                    name: "RAR Extractor".to_string(),
                                    feature: ".rar extraction".to_string(),
                                    installed: true,
                                    auto_installable: true,
                                    detail: "Ready (unar)".to_string(),
                                },
                            ],
                            capabilities: vec![crate::backend::CapabilityItemView {
                                name: "Chrome TLS Impersonation".to_string(),
                                available: true,
                                detail: "Enabled (wreq Chrome149)".to_string(),
                            }],
                        });
                    }
                    _ => {}
                }
            })
        }
    }

    fn sample_consoles() -> Vec<ConsoleSummary> {
        vec![
            ConsoleSummary {
                shortname: "snes".to_string(),
                display_name: "Super Nintendo".to_string(),
                class: "A".to_string(),
                available: true,
                catalog_status: crate::backend::CatalogStatus::HasList,
                sources: vec!["Minerva".to_string(), "Archive.org".to_string()],
                local_count: 10,
                verified_count: 8,
                target_count: 75,
                cache_fresh: true,
                cache_age_label: Some("5m".to_string()),
            },
            ConsoleSummary {
                shortname: "gba".to_string(),
                display_name: "Game Boy Advance".to_string(),
                class: "A".to_string(),
                available: true,
                catalog_status: crate::backend::CatalogStatus::HasList,
                sources: vec!["Minerva".to_string(), "RomsFun".to_string()],
                local_count: 4,
                verified_count: 4,
                target_count: 50,
                cache_fresh: true,
                cache_age_label: Some("10m".to_string()),
            },
            ConsoleSummary {
                shortname: "ps2".to_string(),
                display_name: "PlayStation 2".to_string(),
                class: "B".to_string(),
                available: true,
                catalog_status: crate::backend::CatalogStatus::NotFetched,
                sources: vec!["Minerva".to_string(), "Archive.org".to_string()],
                local_count: 0,
                verified_count: 0,
                target_count: 0,
                cache_fresh: false,
                cache_age_label: None,
            },
        ]
    }

    fn sample_catalog_rows(n: usize) -> Vec<CatalogRow> {
        (1..=n)
            .map(|i| CatalogRow {
                rank: i,
                title: format!("Game Title {i:05}"),
                region: "USA".to_string(),
                status: if i % 4 == 0 {
                    StatusKind::Verified
                } else {
                    StatusKind::Idle
                },
                source: "myrient".to_string(),
                item_id: Some(format!("id-{i}")),
                size_bytes: Some((i as u64) * 1_048_576),
            })
            .collect()
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn draw_at(app: &mut RetrofetchTui<MockBackend>, w: u16, h: u16) {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|f| app.render_frame(f))
            .expect("render without panic");
    }

    #[tokio::test]
    async fn render_every_screen_and_modal_at_all_sizes_without_panic() {
        let backend = Arc::new(MockBackend::default());
        let mut app = RetrofetchTui::with_theme(backend, Theme::for_tier(ColorTier::TrueColor));
        app.state.push_cmd(BackendCmd::LoadInitial);
        app.flush_pending_cmds().await;
        app.flush_pending_cmds().await; // preview load

        // Populate rich state across all screens so every rendering branch runs.
        app.state.open_console_catalog("snes", None);
        app.flush_pending_cmds().await;
        app.state.navigate(ScreenId::Bios);
        app.flush_pending_cmds().await;
        app.state.navigate(ScreenId::History);
        app.flush_pending_cmds().await;
        app.state.navigate(ScreenId::Coverage);
        app.flush_pending_cmds().await;
        app.state.coverage.show_failed = true;
        app.handle_backend_event(BackendEvent::TransferProgress {
            item_id: "t1".to_string(),
            console: "snes".to_string(),
            title: "Chrono Trigger".to_string(),
            provider: "myrient".to_string(),
            phase: "downloading".to_string(),
            bytes_done: 500_000,
            bytes_total: Some(1_000_000),
            speed_bps: 2_500_000.0,
        });
        app.tick();
        app.state.show_toast("Test toast", ToastKind::Info);

        let screens = [
            ScreenId::Home,
            ScreenId::Wantlist,
            ScreenId::Transfers,
            ScreenId::Bios,
            ScreenId::History,
            ScreenId::Coverage,
            ScreenId::Settings,
            ScreenId::Setup,
        ];
        let sizes = [(0, 0), (40, 12), (80, 24), (140, 40)];

        for &screen in &screens {
            app.state.screen = screen;
            app.state.modal = None;
            for &(w, h) in &sizes {
                draw_at(&mut app, w, h);
            }
        }

        app.state.dir_picker = Some(DirPickerState::new("Pick Dir", std::env::temp_dir()));
        let modals = [
            ModalId::OmniSearch,
            ModalId::CommandPalette,
            ModalId::DownloadConfirm,
            ModalId::CancelConfirm,
            ModalId::Help,
            ModalId::DirPicker(DirPickerTarget::SettingsField(0)),
            ModalId::TorrentSetup,
        ];
        app.state.screen = ScreenId::Home;
        for modal in modals {
            app.state.modal = Some(modal);
            for &(w, h) in &sizes {
                draw_at(&mut app, w, h);
            }
        }
    }

    #[tokio::test]
    async fn keyboard_flow_home_wantlist_queue_confirm_transfers_and_overlays() {
        let backend = Arc::new(MockBackend::default());
        let mut app = RetrofetchTui::with_theme(Arc::clone(&backend), Theme::default());
        app.state.push_cmd(BackendCmd::LoadInitial);
        app.flush_pending_cmds().await;
        app.flush_pending_cmds().await;
        assert_eq!(app.state.screen, ScreenId::Home);

        // Open SNES catalog from Home with Enter.
        app.handle_key(key(KeyCode::Enter));
        app.flush_pending_cmds().await;
        assert_eq!(app.state.screen, ScreenId::Wantlist);
        assert_eq!(app.state.wantlist.console, "snes");
        assert_eq!(app.state.wantlist.rows.len(), 12);

        // Queue items #3, #1, #2 in that exact order and verify insertion-order preservation.
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char(' '))); // #3
        app.handle_key(key(KeyCode::Home));
        app.handle_key(key(KeyCode::Char(' '))); // #1
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char(' '))); // #2

        let queued_titles: Vec<&str> = app.state.queue.iter().map(|q| q.title.as_str()).collect();
        assert_eq!(
            queued_titles,
            vec!["Game Title 00003", "Game Title 00001", "Game Title 00002"]
        );

        // Open DownloadConfirm with 'd', confirm with Enter -> Transfers screen + StartDownloads.
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(app.state.modal, Some(ModalId::DownloadConfirm));
        app.handle_key(key(KeyCode::Enter));
        app.flush_pending_cmds().await;
        assert_eq!(app.state.modal, None);
        assert_eq!(app.state.screen, ScreenId::Transfers);
        assert!(app.state.queue.is_empty());
        assert!(
            backend
                .recorded_cmds()
                .iter()
                .any(|c| matches!(c, BackendCmd::StartDownloads { items } if items.len() == 3))
        );

        // Verify monotonic outcome IDs.
        app.handle_backend_event(BackendEvent::TransferFinished {
            item_id: "id-3".to_string(),
            console: "snes".to_string(),
            title: "Game Title 00003".to_string(),
            status: StatusKind::Verified,
            provider: "myrient".to_string(),
            detail: "ok".to_string(),
        });
        app.handle_backend_event(BackendEvent::TransferFinished {
            item_id: "id-1".to_string(),
            console: "snes".to_string(),
            title: "Game Title 00001".to_string(),
            status: StatusKind::Failed,
            provider: "myrient".to_string(),
            detail: "404".to_string(),
        });
        assert_eq!(app.state.transfers.outcomes.len(), 2);
        // Most recent pushed to front has strictly larger monotonic ID.
        assert!(app.state.transfers.outcomes[0].id > app.state.transfers.outcomes[1].id);
        assert_eq!(app.state.transfers.outcomes[1].id, 1);
        assert_eq!(app.state.transfers.outcomes[0].id, 2);

        // Pause / resume with 'p'.
        app.handle_key(key(KeyCode::Char('p')));
        assert!(app.state.transfers.paused);
        app.handle_key(key(KeyCode::Char('p')));
        assert!(!app.state.transfers.paused);

        // OmniSearch (Ctrl+K) -> open hit.
        app.handle_key(ctrl('k'));
        app.flush_pending_cmds().await;
        assert_eq!(app.state.modal, Some(ModalId::OmniSearch));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        app.flush_pending_cmds().await;
        assert_eq!(app.state.modal, None);
        assert_eq!(app.state.screen, ScreenId::Wantlist);
        assert_eq!(app.state.wantlist.console, "gba");

        // CommandPalette (Ctrl+P) -> jump to Settings.
        app.handle_key(ctrl('p'));
        assert_eq!(app.state.modal, Some(ModalId::CommandPalette));
        for ch in "Settings".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.state.modal, None);
        assert_eq!(app.state.screen, ScreenId::Settings);

        // Open DirPicker on ROMs Root with 'o', select, close.
        app.handle_key(key(KeyCode::Char('o')));
        assert!(matches!(app.state.modal, Some(ModalId::DirPicker(_))));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.state.modal, None);

        // Help (?), BIOS (b), History (h), Coverage (C).
        app.handle_key(key(KeyCode::Char('?')));
        assert_eq!(app.state.modal, Some(ModalId::Help));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.state.modal, None);

        app.handle_key(key(KeyCode::Char('b')));
        app.flush_pending_cmds().await;
        assert_eq!(app.state.screen, ScreenId::Bios);
        assert_eq!(app.state.bios.entries.len(), 1);

        app.handle_key(key(KeyCode::Char('h')));
        app.flush_pending_cmds().await;
        assert_eq!(app.state.screen, ScreenId::History);
        assert_eq!(app.state.history.rows.len(), 1);

        app.handle_key(key(KeyCode::Char('C')));
        app.flush_pending_cmds().await;
        assert_eq!(app.state.screen, ScreenId::Coverage);
        assert!(app.state.coverage.snapshot.is_some());
    }

    #[tokio::test]
    async fn strict_modal_capture_blocks_keys_and_clicks_from_leaking() {
        let backend = Arc::new(MockBackend::default());
        let mut app = RetrofetchTui::with_theme(backend, Theme::default());
        app.state.push_cmd(BackendCmd::LoadInitial);
        app.flush_pending_cmds().await;
        app.flush_pending_cmds().await;
        assert_eq!(app.state.screen, ScreenId::Home);
        assert_eq!(app.state.home.selected_console, 0);

        // Open Help modal and render so ModalBackdrop is registered.
        app.handle_key(key(KeyCode::Char('?')));
        assert_eq!(app.state.modal, Some(ModalId::Help));
        draw_at(&mut app, 120, 32);

        // Keys like 'b', 'h', 'C', 't', 'q' must NOT navigate or quit while Help is open.
        app.handle_key(key(KeyCode::Char('b')));
        assert_eq!(app.state.screen, ScreenId::Home);
        app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(app.state.screen, ScreenId::Home);
        app.handle_key(key(KeyCode::Char('t')));
        assert_eq!(app.state.screen, ScreenId::Home);

        // Clicking on underlying console row area (top-left outside modal) must NOT change selection.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.state.home.selected_console, 0);

        // Scroll wheel outside Help overlay must NOT scroll ConsoleList.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 3,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.state.home.selected_console, 0);
    }

    #[tokio::test]
    async fn mouse_click_double_click_and_scroll_via_hit_map() {
        let backend = Arc::new(MockBackend::default());
        let mut app = RetrofetchTui::with_theme(backend, Theme::default());
        app.state.push_cmd(BackendCmd::LoadInitial);
        app.flush_pending_cmds().await;
        app.flush_pending_cmds().await;

        draw_at(&mut app, 120, 32);

        // Find the second console row (index 1 = GBA) by scanning the hit_map.
        let mut gba_pos = None;
        for y in 0..32u16 {
            for x in 0..120u16 {
                if app.hit_map.hit_test(x, y) == Some(&HitTarget::ConsoleRow(1)) {
                    gba_pos = Some((x, y));
                    break;
                }
            }
            if gba_pos.is_some() {
                break;
            }
        }
        let (gx, gy) = gba_pos.expect("ConsoleRow(1) must be registered");

        // Single click selects GBA.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: gx,
            row: gy,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.state.home.selected_console, 1);
        assert_eq!(app.state.screen, ScreenId::Home);

        // Second immediate click triggers double-click -> opens GBA catalog!
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: gx,
            row: gy,
            modifiers: KeyModifiers::NONE,
        });
        app.flush_pending_cmds().await;
        assert_eq!(app.state.screen, ScreenId::Wantlist);
        assert_eq!(app.state.wantlist.console, "gba");

        // Render Wantlist and scroll down via mouse wheel.
        draw_at(&mut app, 120, 32);
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 20,
            row: 10,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.state.wantlist.selected, 3);
    }

    #[tokio::test]
    async fn virtualized_wantlist_renders_10000_rows_fast() {
        let backend = Arc::new(MockBackend::default());
        let mut app = RetrofetchTui::with_theme(backend, Theme::default());
        app.state.screen = ScreenId::Wantlist;
        app.state.wantlist.console = "ps2".to_string();
        app.state.wantlist.console_display = "PlayStation 2".to_string();
        app.state.wantlist.rows = sample_catalog_rows(10_000);
        app.state.refilter_wantlist();
        assert_eq!(app.state.wantlist.filtered_indices.len(), 10_000);

        app.state.wantlist.selected = 5_000;
        draw_at(&mut app, 140, 40);
        assert!(app.state.wantlist.scroll_offset > 0);
        assert!(app.state.wantlist.scroll_offset <= 5_000);
    }

    #[tokio::test]
    async fn first_run_setup_cancel_returns_exit_code_2() {
        let backend = Arc::new(MockBackend {
            needs_setup: true,
            ..MockBackend::default()
        });
        let mut app = RetrofetchTui::with_theme(backend, Theme::default());
        app.state.push_cmd(BackendCmd::LoadInitial);
        app.flush_pending_cmds().await;
        assert_eq!(app.state.screen, ScreenId::Setup);

        // Cancelling setup with Esc returns exit code 2.
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.state.exit_code, Some(2));
    }

    #[tokio::test]
    async fn first_run_setup_enter_saves_syncs_and_transitions_to_home() {
        let backend = Arc::new(MockBackend {
            needs_setup: true,
            ..MockBackend::default()
        });
        let mut app = RetrofetchTui::with_theme(backend.clone(), Theme::default());
        app.state.push_cmd(BackendCmd::LoadInitial);
        app.flush_pending_cmds().await;
        assert_eq!(app.state.screen, ScreenId::Setup);
        assert_eq!(app.state.setup.phase, SetupPhase::Folders);
        assert_eq!(app.state.setup.focus, SetupFocus::SaveButton);

        // Clicking Browse opens the directory picker for Games folder immediately.
        app.handle_action_button("setup_browse_roms");
        assert_eq!(
            app.state.modal,
            Some(ModalId::DirPicker(DirPickerTarget::SetupField(0)))
        );
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.state.modal, None);

        // Focusing Save & Continue and pressing Enter saves config and enters Syncing phase.
        app.state.setup.focus = SetupFocus::SaveButton;
        app.handle_key(key(KeyCode::Enter));
        app.flush_pending_cmds().await;
        assert!(
            backend
                .recorded_cmds()
                .iter()
                .any(|c| matches!(c, BackendCmd::CompleteSetup(_)))
        );
        assert_eq!(app.state.screen, ScreenId::Setup);
        assert_eq!(app.state.setup.phase, SetupPhase::Syncing);

        // Once the initial SyncCatalogs command completes, Setup transitions automatically to Home.
        app.flush_pending_cmds().await;
        assert_eq!(app.state.screen, ScreenId::Home);
    }

    #[tokio::test]
    async fn first_run_setup_syncing_screen_can_skip_to_home() {
        let backend = Arc::new(MockBackend {
            needs_setup: true,
            ..MockBackend::default()
        });
        let mut app = RetrofetchTui::with_theme(backend, Theme::default());
        app.state.push_cmd(BackendCmd::LoadInitial);
        app.flush_pending_cmds().await;
        app.state.setup.phase = SetupPhase::Syncing;
        app.state.catalog_sync.active = true;
        app.state.catalog_sync.total = 93;
        app.state.catalog_sync.done = 10;

        app.handle_action_button("setup_skip_sync");
        assert_eq!(app.state.screen, ScreenId::Home);
        assert!(app.state.catalog_sync.active);
    }

    #[tokio::test]
    async fn first_run_setup_renders_full_copy_and_live_animated_preload() {
        let backend = Arc::new(MockBackend {
            needs_setup: true,
            ..MockBackend::default()
        });
        let mut app = RetrofetchTui::with_theme(backend, Theme::for_tier(ColorTier::TrueColor));
        app.state.push_cmd(BackendCmd::LoadInitial);
        app.flush_pending_cmds().await;

        let mut terminal = Terminal::new(TestBackend::new(120, 32)).expect("test terminal");
        terminal
            .draw(|f| app.render_frame(f))
            .expect("render welcome setup");
        let dump = |term: &Terminal<TestBackend>| -> String {
            let buf = term.backend().buffer();
            let mut s = String::new();
            for y in 0..32u16 {
                for x in 0..120u16 {
                    s.push_str(buf[(x, y)].symbol());
                }
                s.push('\n');
            }
            s
        };
        let welcome = dump(&terminal);
        assert!(welcome.contains("Welcome to Retrofetch"));
        assert!(welcome.contains("Choose where Retrofetch stores your games and BIOS."));
        assert!(welcome.contains("Everything else uses smart defaults (editable in Settings)."));
        assert!(welcome.contains("Save & Continue"));
        assert!(welcome.contains("Browse…"));
        assert!(!welcome.contains("j/k"));

        // Switch to Syncing phase at done=0: indeterminate wave animates between ticks.
        app.state.setup.phase = SetupPhase::Syncing;
        app.state.catalog_sync.active = true;
        app.state.catalog_sync.total = 93;
        app.state.catalog_sync.done = 0;
        terminal
            .draw(|f| app.render_frame(f))
            .expect("render sync frame 0");
        let sync_t0 = dump(&terminal);
        assert!(sync_t0.contains("Runs once. Future launches open instantly and sync silently."));
        assert!(sync_t0.contains("Skip & Open Now"));

        for _ in 0..4 {
            app.tick();
        }
        terminal
            .draw(|f| app.render_frame(f))
            .expect("render sync frame 4");
        let sync_t4 = dump(&terminal);
        assert_ne!(
            sync_t0, sync_t4,
            "indeterminate preload progress bar and spinner must animate across ticks"
        );

        // Live console feed shows synced consoles as they arrive.
        app.handle_backend_event(BackendEvent::ConsoleCatalogSynced {
            console: "snes".to_string(),
            title_count: 751,
            cache_age: Some("just now".to_string()),
            was_cached: false,
            done: 1,
            total: 93,
        });
        terminal
            .draw(|f| app.render_frame(f))
            .expect("render sync with live feed");
        let sync_live = dump(&terminal);
        assert!(sync_live.contains("✓ snes"));
        assert!(sync_live.contains("751 games"));
    }

    #[tokio::test]
    async fn non_press_key_events_are_ignored() {
        let backend = Arc::new(MockBackend::default());
        let mut app = RetrofetchTui::with_theme(backend, Theme::default());
        app.state.push_cmd(BackendCmd::LoadInitial);
        app.flush_pending_cmds().await;

        let mut release = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        app.handle_key(release);
        assert_eq!(app.state.exit_code, None);
    }

    #[tokio::test]
    async fn torrent_setup_modal_auto_installs_with_progress_and_closes_on_success() {
        let backend = Arc::new(MockBackend {
            torrent_missing: true,
            ..MockBackend::default()
        });
        let mut app = RetrofetchTui::with_theme(backend.clone(), Theme::default());
        app.state.push_cmd(BackendCmd::LoadInitial);
        app.flush_pending_cmds().await;
        assert_eq!(app.state.modal, Some(ModalId::TorrentSetup));
        assert_eq!(app.state.torrent_setup.selected, 0);

        // Option 0 is Auto-Install (Recommended) and keeps modal open while installing.
        app.handle_key(key(KeyCode::Enter));
        assert!(app.state.torrent_setup.installing);
        assert_eq!(app.state.modal, Some(ModalId::TorrentSetup));
        app.flush_pending_cmds().await;
        assert!(
            backend
                .recorded_cmds()
                .contains(&BackendCmd::ApplyTorrentSetup(
                    TorrentSetupChoice::AutoInstall
                ))
        );

        // Esc is ignored while install is in flight.
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.state.modal, Some(ModalId::TorrentSetup));

        // Progress updates render cleanly without crashing.
        app.handle_backend_event(BackendEvent::DependencyInstallProgress {
            target: "qbittorrent".to_string(),
            stage: "Downloading qBittorrent 5.2.3 (macOS)…".to_string(),
            bytes_done: 10_000_000,
            bytes_total: Some(40_000_000),
        });
        draw_at(&mut app, 120, 32);
        assert_eq!(app.state.torrent_setup.bytes_done, 10_000_000);

        // Failure keeps modal open with inline error so user can retry or choose HTTP-only.
        app.handle_backend_event(BackendEvent::DependencyInstallFinished {
            target: "qbittorrent".to_string(),
            success: false,
            message: "network timeout".to_string(),
        });
        assert!(!app.state.torrent_setup.installing);
        assert_eq!(app.state.modal, Some(ModalId::TorrentSetup));
        assert_eq!(
            app.state.torrent_setup.error.as_deref(),
            Some("network timeout")
        );

        // Retry and succeed -> modal closes automatically with success toast.
        app.handle_key(key(KeyCode::Enter));
        assert!(app.state.torrent_setup.installing);
        app.handle_backend_event(BackendEvent::DependencyInstallFinished {
            target: "qbittorrent".to_string(),
            success: true,
            message: "qBittorrent 5.2.3 installed & ready".to_string(),
        });
        assert!(!app.state.torrent_setup.installing);
        assert_eq!(app.state.modal, None);
    }

    #[tokio::test]
    async fn dependencies_modal_checks_and_triggers_auto_install() {
        let backend = Arc::new(MockBackend::default());
        let mut app = RetrofetchTui::with_theme(backend.clone(), Theme::default());
        app.state.push_cmd(BackendCmd::LoadInitial);
        app.flush_pending_cmds().await;

        // Shortcut 'D' opens Dependencies modal and loads dependency report.
        app.handle_key(key(KeyCode::Char('D')));
        assert_eq!(app.state.modal, Some(ModalId::Dependencies));
        app.flush_pending_cmds().await;
        assert_eq!(app.state.dependencies.dependencies.len(), 2);
        draw_at(&mut app, 120, 32);

        // Pressing 'a' triggers auto-install for all missing dependencies.
        app.handle_key(key(KeyCode::Char('a')));
        assert!(app.state.dependencies.installing);
        app.flush_pending_cmds().await;
        assert!(
            backend
                .recorded_cmds()
                .contains(&BackendCmd::InstallDependency { id: None })
        );

        // Completion clears installing flag and triggers a re-check.
        app.handle_backend_event(BackendEvent::DependencyInstallFinished {
            target: "all".to_string(),
            success: true,
            message: "Installed: qBittorrent 5.2.3".to_string(),
        });
        assert!(!app.state.dependencies.installing);
        assert_eq!(app.state.modal, Some(ModalId::Dependencies));
        app.flush_pending_cmds().await;

        // Esc closes once idle.
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.state.modal, None);
    }

    #[tokio::test]
    async fn home_uses_readable_type_and_game_list_filters_and_syncs_live() {
        let backend = Arc::new(MockBackend::default());
        let mut app = RetrofetchTui::with_theme(backend.clone(), Theme::default());
        app.state.push_cmd(BackendCmd::LoadInitial);
        app.flush_pending_cmds().await;
        app.flush_pending_cmds().await;

        // Render wide Home and inspect buffer text: no cryptic [A]/[B]/[C], clear labels instead.
        let mut terminal = Terminal::new(TestBackend::new(130, 32)).expect("terminal");
        terminal.draw(|f| app.render_frame(f)).expect("render home");
        let buf = terminal.backend().buffer();
        let mut rendered = String::new();
        for y in 0..32u16 {
            for x in 0..130u16 {
                rendered.push_str(buf[(x, y)].symbol());
            }
            rendered.push('\n');
        }
        assert!(
            rendered.contains("Type:"),
            "missing Type chip bar:\n{rendered}"
        );
        assert!(
            rendered.contains("[Cartridge 2]"),
            "missing Cartridge chip:\n{rendered}"
        );
        assert!(
            rendered.contains("[Disc 1]"),
            "missing Disc chip:\n{rendered}"
        );
        assert!(
            rendered.contains("List:"),
            "missing List chip bar:\n{rendered}"
        );
        assert!(
            rendered.contains("[Loaded 2]"),
            "missing Loaded chip:\n{rendered}"
        );
        assert!(
            rendered.contains("[Not loaded 1]"),
            "missing Not loaded chip:\n{rendered}"
        );
        assert!(
            rendered.contains("online"),
            "unloaded online console should show positive online status instead of 0/0:\n{rendered}"
        );
        assert!(
            !rendered.contains("Class: [All] [A] [B] [C]"),
            "cryptic Class A/B/C bar must be replaced"
        );
        assert!(
            !rendered.contains("0/0"),
            "unloaded console must not display misleading 0/0"
        );

        // Press 'l' -> HasList filters out ps2 (NotFetched).
        app.handle_key(key(KeyCode::Char('l')));
        assert_eq!(
            app.state.home.list_filter,
            crate::state::ListFilter::HasList
        );
        assert_eq!(app.state.home.filtered_consoles.len(), 2);

        // Press 'l' again -> NoList isolates ps2 and schedules debounced auto-fetch!
        app.handle_key(key(KeyCode::Char('l')));
        assert_eq!(app.state.home.list_filter, crate::state::ListFilter::NoList);
        assert_eq!(app.state.home.filtered_consoles.len(), 1);
        assert_eq!(
            app.state
                .selected_home_console()
                .map(|c| c.shortname.as_str()),
            Some("ps2")
        );
        assert!(app.state.home.preview_loading);
        assert_eq!(
            app.state.home.pending_preview_fetch,
            Some(("ps2".to_string(), 1))
        );

        // One tick fires debounced FetchHomePreview and upgrades ps2 to HasList automatically!
        app.tick();
        app.flush_pending_cmds().await;
        assert!(
            backend
                .recorded_cmds()
                .contains(&BackendCmd::FetchHomePreview {
                    console: "ps2".to_string()
                })
        );
        let ps2 = app
            .state
            .consoles
            .iter()
            .find(|c| c.shortname == "ps2")
            .expect("ps2");
        assert_eq!(ps2.catalog_status, crate::backend::CatalogStatus::HasList);
        assert_eq!(ps2.target_count, 5);
        // Because NoList filter is active, ps2 leaves the NoList view now that it has a list!
        assert_eq!(app.state.home.filtered_consoles.len(), 0);

        // Press Esc -> resets active filters back to All so all 3 consoles appear.
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.state.home.list_filter, crate::state::ListFilter::All);
        assert_eq!(app.state.home.class_filter, crate::state::ClassFilter::All);
        assert_eq!(app.state.home.filtered_consoles.len(), 3);

        // Press 'c' twice -> Disc filter isolates ps2.
        app.handle_key(key(KeyCode::Char('c')));
        assert_eq!(app.state.home.class_filter, crate::state::ClassFilter::A);
        assert_eq!(app.state.home.filtered_consoles.len(), 2);
        app.handle_key(key(KeyCode::Char('c')));
        assert_eq!(app.state.home.class_filter, crate::state::ClassFilter::B);
        assert_eq!(app.state.home.filtered_consoles.len(), 1);
        assert_eq!(
            app.state
                .selected_home_console()
                .map(|c| c.shortname.as_str()),
            Some("ps2")
        );
    }

    #[tokio::test]
    async fn background_catalog_sync_updates_pill_and_rows_live() {
        let backend = Arc::new(MockBackend::default());
        let mut app = RetrofetchTui::with_theme(backend.clone(), Theme::default());
        app.state.push_cmd(BackendCmd::LoadInitial);
        // Only run LoadInitial; keep SyncUncachedCatalogs in-flight so catalog_sync.active is true.
        let init_cmd = app.state.pending_cmds.remove(0);
        backend.handle_cmd(init_cmd, app.event_sender()).await;
        app.drain_backend_events();

        assert!(app.state.catalog_sync.active);
        assert!(
            app.state
                .pending_cmds
                .contains(&BackendCmd::SyncCatalogs { force_all: false })
        );

        let mut terminal = Terminal::new(TestBackend::new(140, 32)).expect("terminal");
        terminal
            .draw(|f| app.render_frame(f))
            .expect("render syncing home");
        let buf = terminal.backend().buffer();
        let mut rendered = String::new();
        for y in 0..32u16 {
            for x in 0..140u16 {
                rendered.push_str(buf[(x, y)].symbol());
            }
            rendered.push('\n');
        }
        assert!(
            rendered.contains("Loading lists 2/3"),
            "missing top-bar sync progress pill:\n{rendered}"
        );
        assert!(
            rendered.contains("[Pending 1]"),
            "missing Pending chip while syncing:\n{rendered}"
        );
        assert!(
            rendered.contains("loading"),
            "unloaded row should show animated loading indicator while syncing:\n{rendered}"
        );

        // Simulate ps2 finishing background sync -> upgrades to HasList immediately.
        app.handle_backend_event(BackendEvent::ConsoleCatalogSynced {
            console: "ps2".to_string(),
            title_count: 1420,
            cache_age: Some("just now".to_string()),
            was_cached: false,
            done: 1,
            total: 2,
        });
        assert_eq!(app.state.catalog_sync.unloaded_remaining, 0);
        // Once unloaded consoles finish and cached ones are revalidating, pill switches to Updating lists.
        terminal
            .draw(|f| app.render_frame(f))
            .expect("render revalidating home");
        let buf2 = terminal.backend().buffer();
        let mut rendered2 = String::new();
        for y in 0..32u16 {
            for x in 0..140u16 {
                rendered2.push_str(buf2[(x, y)].symbol());
            }
            rendered2.push('\n');
        }
        assert!(
            rendered2.contains("Updating lists 1/2"),
            "missing top-bar revalidation pill:\n{rendered2}"
        );

        // Transient 0-title response during cached revalidation must NEVER wipe existing HasList!
        app.handle_backend_event(BackendEvent::ConsoleCatalogSynced {
            console: "snes".to_string(),
            title_count: 0,
            cache_age: None,
            was_cached: true,
            done: 2,
            total: 2,
        });
        app.handle_backend_event(BackendEvent::CatalogSyncFinished {
            loaded: 1,
            refreshed: 0,
            empty: 0,
        });
        assert!(!app.state.catalog_sync.active);
        let snes = app
            .state
            .consoles
            .iter()
            .find(|c| c.shortname == "snes")
            .expect("snes");
        assert_eq!(snes.catalog_status, crate::backend::CatalogStatus::HasList);
        assert_eq!(snes.target_count, 75);

        let ps2 = app
            .state
            .consoles
            .iter()
            .find(|c| c.shortname == "ps2")
            .expect("ps2");
        assert_eq!(ps2.catalog_status, crate::backend::CatalogStatus::HasList);
        assert_eq!(ps2.target_count, 1420);
    }
}
