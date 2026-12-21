//! Complete pure TUI state machine data structures, queue preservation,
//! and monotonic outcome indexing.

use std::collections::VecDeque;

use tui_input::Input;

use retrofetch_core::config::{class_full_label, class_short_label};

use crate::backend::{
    BackendCmd, BiosEntryView, CapabilityItemView, CatalogRow, CatalogStatus, ConsoleSummary,
    CoverageSnapshot, DependencyItemView, GlobalSearchHit, HistoryRow, QueuedRequest,
    SettingsValues, ToastKind,
};
use crate::dir_picker::DirPickerState;
use crate::format::ThroughputRing;
use crate::fuzzy::fuzzy_filter_indices;
use crate::theme::{StatusKind, Theme};

/// Maximum number of recent transfer outcomes retained in the ring buffer.
pub const MAX_OUTCOME_HISTORY: usize = 500;

/// Default toast lifetime in 250ms ticks (4 seconds).
pub const DEFAULT_TOAST_TICKS: u8 = 16;

/// Active primary screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScreenId {
    Home,
    Wantlist,
    Transfers,
    Bios,
    History,
    Coverage,
    Settings,
    Setup,
}

impl ScreenId {
    /// Short breadcrumb label shown in the top command bar.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Home => "Home",
            Self::Wantlist => "Catalog",
            Self::Transfers => "Transfers",
            Self::Bios => "BIOS",
            Self::History => "History",
            Self::Coverage => "Coverage",
            Self::Settings => "Settings",
            Self::Setup => "First-Run Setup",
        }
    }
}

/// Target field that opened the [`DirPickerState`] modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DirPickerTarget {
    SettingsField(usize),
    SetupField(usize),
}

/// Active modal overlay (strictly captures all keyboard & mouse events).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModalId {
    OmniSearch,
    CommandPalette,
    DownloadConfirm,
    CancelConfirm,
    Help,
    DirPicker(DirPickerTarget),
    TorrentSetup,
    Dependencies,
}

/// Sort mode for the virtualized Wantlist / Catalog table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SortMode {
    #[default]
    Rank,
    Title,
    Status,
    Queued,
}

impl SortMode {
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Rank => Self::Title,
            Self::Title => Self::Status,
            Self::Status => Self::Queued,
            Self::Queued => Self::Rank,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Rank => "Rank",
            Self::Title => "Title",
            Self::Status => "Status",
            Self::Queued => "Queued",
        }
    }
}

/// Console media/era type filter chip on the Home console rail.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ClassFilter {
    #[default]
    All,
    /// Cartridge & classic handheld systems (class `A`).
    A,
    /// Classic optical disc consoles (class `B`).
    B,
    /// Modern large-file systems (class `C`).
    C,
}

impl ClassFilter {
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::All => Self::A,
            Self::A => Self::B,
            Self::B => Self::C,
            Self::C => Self::All,
        }
    }

    /// Short user-facing label shown on filter chips and breadcrumbs.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::A => "Cartridge",
            Self::B => "Disc",
            Self::C => "Modern",
        }
    }

    /// Full user-facing description of this media/era tier.
    #[must_use]
    pub const fn full_label(self) -> &'static str {
        match self {
            Self::All => "All types",
            Self::A => "Cartridge & Handheld",
            Self::B => "Optical Disc",
            Self::C => "Modern Systems",
        }
    }

    #[must_use]
    pub fn matches(self, klass: &str) -> bool {
        match self {
            Self::All => true,
            Self::A => klass.eq_ignore_ascii_case("A"),
            Self::B => klass.eq_ignore_ascii_case("B"),
            Self::C => klass.eq_ignore_ascii_case("C"),
        }
    }
}

/// Game-list availability filter chip on the Home console rail.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ListFilter {
    #[default]
    All,
    /// Only consoles that currently have a browsable game list cached.
    HasList,
    /// Only consoles that do not currently have a cached game list (uncached, empty, or no sources).
    NoList,
}

impl ListFilter {
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::All => Self::HasList,
            Self::HasList => Self::NoList,
            Self::NoList => Self::All,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::HasList => "Loaded",
            Self::NoList => "Not loaded",
        }
    }

    #[must_use]
    pub const fn matches(self, status: CatalogStatus) -> bool {
        match self {
            Self::All => true,
            Self::HasList => status.has_list(),
            Self::NoList => !status.has_list(),
        }
    }
}

/// Status filter chip for the Library History screen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum HistoryFilter {
    #[default]
    All,
    Verified,
    Unverified,
    Failed,
    Cancelled,
}

impl HistoryFilter {
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::All => Self::Verified,
            Self::Verified => Self::Unverified,
            Self::Unverified => Self::Failed,
            Self::Failed => Self::Cancelled,
            Self::Cancelled => Self::All,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Verified => "Verified",
            Self::Unverified => "Unverified",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
        }
    }

    #[must_use]
    pub const fn matches(self, status: StatusKind) -> bool {
        match self {
            Self::All => true,
            Self::Verified => matches!(status, StatusKind::Verified),
            Self::Unverified => matches!(status, StatusKind::Unverified),
            Self::Failed => matches!(status, StatusKind::Failed),
            Self::Cancelled => matches!(status, StatusKind::Cancelled),
        }
    }
}

/// Focused pane on the Home screen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum HomePane {
    #[default]
    Rail,
    Preview,
}

/// One queued game entry, stored in insertion order in [`AppState::queue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedItem {
    pub console: String,
    pub title: String,
    pub region: String,
    pub item_id: Option<String>,
    pub rank: usize,
}

/// Live in-flight transfer shown on the Transfers Dashboard.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveTransfer {
    pub item_id: String,
    pub console: String,
    pub title: String,
    pub provider: String,
    pub phase: String,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub speed_bps: f64,
}

/// Completed/terminal transfer outcome with a guaranteed monotonic `id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutcomeEntry {
    pub id: u64,
    pub console: String,
    pub title: String,
    pub status: StatusKind,
    pub provider: String,
    pub detail: String,
    pub timestamp: String,
}

/// Transient toast notification rendered above the footer bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub message: String,
    pub kind: ToastKind,
    pub ticks_remaining: u8,
}

/// Live progress of background game-list loading and stale-while-revalidate updates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogSyncState {
    pub active: bool,
    pub user_triggered: bool,
    pub done: usize,
    pub total: usize,
    pub unloaded_remaining: usize,
}

/// State for the Home Console Command Center.
#[derive(Debug, Clone, Default)]
pub struct HomeState {
    pub class_filter: ClassFilter,
    pub list_filter: ListFilter,
    pub filter_input: Input,
    pub filter_active: bool,
    pub focus_pane: HomePane,
    pub filtered_consoles: Vec<usize>,
    pub selected_console: usize,
    pub console_scroll: usize,
    pub preview_rows: Vec<CatalogRow>,
    pub preview_console: Option<String>,
    pub preview_cache_age: Option<String>,
    pub preview_cached: bool,
    pub preview_loading: bool,
    pub preview_selected: usize,
    pub preview_scroll: usize,
    /// Debounced `(console_shortname, ticks_remaining)` live fetch scheduled when
    /// highlighting a `NotFetched` console on Home.
    pub pending_preview_fetch: Option<(String, u8)>,
}

/// State for the Virtualized Wantlist / Catalog Browser.
#[derive(Debug, Clone, Default)]
pub struct WantlistState {
    pub console: String,
    pub console_display: String,
    pub console_class: String,
    pub rows: Vec<CatalogRow>,
    pub filtered_indices: Vec<usize>,
    pub filter_input: Input,
    pub filter_active: bool,
    pub sort_mode: SortMode,
    pub selected: usize,
    pub scroll_offset: usize,
    pub loading: bool,
    pub cache_age: Option<String>,
    pub from_cache: bool,
    pub pending_select_title: Option<String>,
}

/// State for the `Ctrl+K` Cross-Console Omni-Search overlay.
#[derive(Debug, Clone, Default)]
pub struct OmniSearchState {
    pub query_input: Input,
    pub hits: Vec<GlobalSearchHit>,
    pub filtered_indices: Vec<usize>,
    pub uncached_consoles: Vec<String>,
    pub selected: usize,
    pub scroll_offset: usize,
    pub loading: bool,
}

/// State for the `Ctrl+P` Command Palette overlay.
#[derive(Debug, Clone, Default)]
pub struct CommandPaletteState {
    pub query_input: Input,
    pub filtered_indices: Vec<usize>,
    pub selected: usize,
    pub scroll_offset: usize,
}

/// State for the Live Transfers Dashboard.
#[derive(Debug, Clone)]
pub struct TransfersState {
    pub active: Vec<ActiveTransfer>,
    pub outcomes: VecDeque<OutcomeEntry>,
    pub next_outcome_id: u64,
    pub throughput: ThroughputRing,
    pub paused: bool,
    pub active_selected: usize,
    pub active_scroll: usize,
    pub outcome_selected: usize,
    pub outcome_scroll: usize,
    pub focus_outcomes: bool,
    pub verified_count: usize,
    pub unverified_count: usize,
    pub failed_count: usize,
    pub cancelled_count: usize,
    pub in_progress: bool,
}

impl Default for TransfersState {
    fn default() -> Self {
        Self {
            active: Vec::new(),
            outcomes: VecDeque::new(),
            next_outcome_id: 1,
            throughput: ThroughputRing::default(),
            paused: false,
            active_selected: 0,
            active_scroll: 0,
            outcome_selected: 0,
            outcome_scroll: 0,
            focus_outcomes: false,
            verified_count: 0,
            unverified_count: 0,
            failed_count: 0,
            cancelled_count: 0,
            in_progress: false,
        }
    }
}

impl TransfersState {
    /// Push a new terminal outcome with a strictly increasing monotonic ID.
    pub fn push_outcome(
        &mut self,
        console: String,
        title: String,
        status: StatusKind,
        provider: String,
        detail: String,
    ) -> u64 {
        let id = self.next_outcome_id;
        self.next_outcome_id = self.next_outcome_id.saturating_add(1);
        let timestamp = chrono::Local::now().format("%H:%M:%S").to_string();
        if self.outcomes.len() >= MAX_OUTCOME_HISTORY {
            self.outcomes.pop_back();
        }
        self.outcomes.push_front(OutcomeEntry {
            id,
            console,
            title,
            status,
            provider,
            detail,
            timestamp,
        });
        match status {
            StatusKind::Verified => self.verified_count += 1,
            StatusKind::Unverified => self.unverified_count += 1,
            StatusKind::Failed => self.failed_count += 1,
            StatusKind::Cancelled => self.cancelled_count += 1,
            _ => {}
        }
        id
    }

    /// Aggregate instantaneous transfer speed in bytes/sec across all active transfers.
    #[must_use]
    pub fn aggregate_speed_bps(&self) -> f64 {
        if self.paused {
            return 0.0;
        }
        self.active.iter().map(|t| t.speed_bps.max(0.0)).sum()
    }

    /// Estimated remaining seconds across active transfers with known totals.
    #[must_use]
    pub fn estimated_eta_seconds(&self) -> Option<u64> {
        let speed = self.aggregate_speed_bps();
        if speed <= 1.0 {
            return None;
        }
        let mut remaining: u64 = 0;
        let mut any_known = false;
        for t in &self.active {
            if let Some(total) = t.bytes_total {
                any_known = true;
                remaining = remaining.saturating_add(total.saturating_sub(t.bytes_done));
            }
        }
        if !any_known {
            return None;
        }
        Some(((remaining as f64) / speed).ceil() as u64)
    }
}

/// State for the BIOS Manager screen.
#[derive(Debug, Clone, Default)]
pub struct BiosState {
    pub selected_console: usize,
    pub console_scroll: usize,
    pub entries: Vec<BiosEntryView>,
    pub checked: Vec<bool>,
    pub selected_file: usize,
    pub file_scroll: usize,
    pub focus_files: bool,
    pub loading: bool,
    pub progress_line: Option<String>,
}

/// State for the Library History & State Inspector screen.
#[derive(Debug, Clone, Default)]
pub struct HistoryState {
    pub rows: Vec<HistoryRow>,
    pub filtered_indices: Vec<usize>,
    pub filter_input: Input,
    pub filter_active: bool,
    pub status_filter: HistoryFilter,
    pub selected: usize,
    pub scroll_offset: usize,
    pub loading: bool,
}

/// State for the Coverage Dashboard screen.
#[derive(Debug, Clone, Default)]
pub struct CoverageState {
    pub snapshot: Option<CoverageSnapshot>,
    pub selected: usize,
    pub scroll_offset: usize,
    pub failed_scroll: usize,
    pub show_failed: bool,
    pub loading: bool,
}

/// State for the Settings Editor screen.
#[derive(Debug, Clone, Default)]
pub struct SettingsState {
    pub values: SettingsValues,
    pub selected_field: usize,
    pub editing: bool,
    pub edit_input: Input,
    pub dirty: bool,
    pub scroll_offset: usize,
    pub error: Option<String>,
}

/// Focused interactive control on the First-Run Setup card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SetupFocus {
    RomsInput,
    RomsBrowse,
    BiosInput,
    BiosBrowse,
    #[default]
    SaveButton,
    CancelButton,
}

impl SetupFocus {
    /// Advance focus in logical Tab order.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::RomsInput => Self::RomsBrowse,
            Self::RomsBrowse => Self::BiosInput,
            Self::BiosInput => Self::BiosBrowse,
            Self::BiosBrowse => Self::SaveButton,
            Self::SaveButton => Self::CancelButton,
            Self::CancelButton => Self::RomsInput,
        }
    }

    /// Move focus backward in logical Shift+Tab order.
    #[must_use]
    pub const fn prev(self) -> Self {
        match self {
            Self::RomsInput => Self::CancelButton,
            Self::RomsBrowse => Self::RomsInput,
            Self::BiosInput => Self::RomsBrowse,
            Self::BiosBrowse => Self::BiosInput,
            Self::SaveButton => Self::BiosBrowse,
            Self::CancelButton => Self::SaveButton,
        }
    }

    /// Move focus down one visual row.
    #[must_use]
    pub const fn move_down(self) -> Self {
        match self {
            Self::RomsInput => Self::BiosInput,
            Self::RomsBrowse => Self::BiosBrowse,
            Self::BiosInput | Self::BiosBrowse => Self::SaveButton,
            Self::SaveButton | Self::CancelButton => Self::SaveButton,
        }
    }

    /// Move focus up one visual row.
    #[must_use]
    pub const fn move_up(self) -> Self {
        match self {
            Self::RomsInput | Self::RomsBrowse => Self::RomsInput,
            Self::BiosInput => Self::RomsInput,
            Self::BiosBrowse => Self::RomsBrowse,
            Self::SaveButton => Self::BiosInput,
            Self::CancelButton => Self::BiosBrowse,
        }
    }

    /// Move focus left within the current row.
    #[must_use]
    pub const fn move_left(self) -> Self {
        match self {
            Self::RomsBrowse => Self::RomsInput,
            Self::BiosBrowse => Self::BiosInput,
            Self::CancelButton => Self::SaveButton,
            other => other,
        }
    }

    /// Move focus right within the current row.
    #[must_use]
    pub const fn move_right(self) -> Self {
        match self {
            Self::RomsInput => Self::RomsBrowse,
            Self::BiosInput => Self::BiosBrowse,
            Self::SaveButton => Self::CancelButton,
            other => other,
        }
    }

    /// Associated directory field index (`0` = ROMs, `1` = BIOS), if focused on a folder row.
    #[must_use]
    pub const fn dir_field_index(self) -> Option<usize> {
        match self {
            Self::RomsInput | Self::RomsBrowse => Some(0),
            Self::BiosInput | Self::BiosBrowse => Some(1),
            Self::SaveButton | Self::CancelButton => None,
        }
    }
}

/// Active phase of the First-Run Setup screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SetupPhase {
    /// Step 1: Choose Games & BIOS folders and press Enter to Save & Continue.
    #[default]
    Folders,
    /// Step 2: Initial catalog preload with live progress bar and Skip & Open Now button.
    Syncing,
}

/// State for the First-Run Setup screen.
#[derive(Debug, Clone, Default)]
pub struct SetupState {
    pub phase: SetupPhase,
    pub values: SettingsValues,
    pub focus: SetupFocus,
    pub editing: bool,
    pub edit_input: Input,
    pub error: Option<String>,
    pub sync_games_found: usize,
    pub sync_current: Option<String>,
    pub sync_recent: Vec<(String, usize)>,
    pub sync_started_tick: u64,
    pub pending_torrent_setup: bool,
}

/// State for the Torrent Setup overlay modal.
#[derive(Debug, Clone)]
pub struct TorrentSetupState {
    pub selected: usize,
    pub url_input: Input,
    pub editing_url: bool,
    pub installing: bool,
    pub status_line: Option<String>,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub error: Option<String>,
}

impl Default for TorrentSetupState {
    fn default() -> Self {
        Self {
            selected: 0,
            url_input: Input::from("http://127.0.0.1:8080"),
            editing_url: false,
            installing: false,
            status_line: None,
            bytes_done: 0,
            bytes_total: None,
            error: None,
        }
    }
}

/// State for the Dependencies & Full-Feature Auto-Setup modal.
#[derive(Debug, Clone, Default)]
pub struct DependenciesState {
    pub platform: String,
    pub dependencies: Vec<DependencyItemView>,
    pub capabilities: Vec<CapabilityItemView>,
    pub selected: usize,
    pub loading: bool,
    pub installing: bool,
    pub status_line: Option<String>,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub error: Option<String>,
}

/// State for the scrollable Contextual Help overlay.
#[derive(Debug, Clone, Default)]
pub struct HelpState {
    pub scroll_offset: usize,
}

/// Root pure state of the Retrofetch Ratatui application.
#[derive(Debug, Clone)]
pub struct AppState {
    pub screen: ScreenId,
    pub previous_screen: ScreenId,
    pub modal: Option<ModalId>,
    pub dir_picker: Option<DirPickerState>,
    pub consoles: Vec<ConsoleSummary>,
    pub queue: Vec<QueuedItem>,
    pub settings: SettingsValues,
    pub home: HomeState,
    pub catalog_sync: CatalogSyncState,
    pub wantlist: WantlistState,
    pub omni_search: OmniSearchState,
    pub command_palette: CommandPaletteState,
    pub transfers: TransfersState,
    pub bios: BiosState,
    pub history: HistoryState,
    pub coverage: CoverageState,
    pub settings_ui: SettingsState,
    pub setup: SetupState,
    pub torrent_setup: TorrentSetupState,
    pub dependencies: DependenciesState,
    pub help: HelpState,
    pub toast: Option<Toast>,
    pub pending_cmds: Vec<BackendCmd>,
    pub exit_code: Option<i32>,
    pub tick_count: u64,
    pub theme: Theme,
}

impl AppState {
    /// Construct a fresh [`AppState`] with the given [`Theme`].
    #[must_use]
    pub fn new(theme: Theme) -> Self {
        let settings = SettingsValues::default();
        let settings_ui = SettingsState {
            values: settings.clone(),
            ..SettingsState::default()
        };
        let setup = SetupState {
            values: settings.clone(),
            ..SetupState::default()
        };
        Self {
            screen: ScreenId::Home,
            previous_screen: ScreenId::Home,
            modal: None,
            dir_picker: None,
            consoles: Vec::new(),
            queue: Vec::new(),
            settings,
            home: HomeState::default(),
            catalog_sync: CatalogSyncState::default(),
            wantlist: WantlistState::default(),
            omni_search: OmniSearchState::default(),
            command_palette: CommandPaletteState::default(),
            transfers: TransfersState::default(),
            bios: BiosState::default(),
            history: HistoryState::default(),
            coverage: CoverageState::default(),
            settings_ui,
            setup,
            torrent_setup: TorrentSetupState::default(),
            dependencies: DependenciesState::default(),
            help: HelpState::default(),
            toast: None,
            pending_cmds: Vec::new(),
            exit_code: None,
            tick_count: 0,
            theme,
        }
    }

    /// Enqueue a backend command to be executed asynchronously by the runner.
    pub fn push_cmd(&mut self, cmd: BackendCmd) {
        self.pending_cmds.push(cmd);
    }

    /// Show a transient toast notification.
    pub fn show_toast(&mut self, message: impl Into<String>, kind: ToastKind) {
        self.toast = Some(Toast {
            message: message.into(),
            kind,
            ticks_remaining: DEFAULT_TOAST_TICKS,
        });
    }

    /// Navigate to a new primary screen, remembering the previous screen.
    pub fn navigate(&mut self, target: ScreenId) {
        if self.screen != target {
            self.previous_screen = self.screen;
            self.screen = target;
        }
        match target {
            ScreenId::History => {
                self.history.loading = true;
                self.push_cmd(BackendCmd::LoadHistory);
            }
            ScreenId::Coverage => {
                self.coverage.loading = true;
                self.push_cmd(BackendCmd::LoadCoverage);
            }
            ScreenId::Bios => {
                if let Some(console) = self.consoles.get(self.bios.selected_console) {
                    let shortname = console.shortname.clone();
                    self.bios.loading = true;
                    self.push_cmd(BackendCmd::LoadBios { console: shortname });
                }
            }
            ScreenId::Settings => {
                self.settings_ui.values = self.settings.clone();
                self.settings_ui.dirty = false;
                self.settings_ui.editing = false;
                self.settings_ui.error = None;
            }
            _ => {}
        }
    }

    /// Open a console's Catalog / Wantlist screen and request its data from the backend.
    pub fn open_console_catalog(&mut self, console: &str, select_title: Option<String>) {
        let (display, klass) = self
            .consoles
            .iter()
            .find(|c| c.shortname == console)
            .map(|c| (c.display_name.clone(), c.class.clone()))
            .unwrap_or_else(|| (console.to_string(), String::new()));
        self.wantlist.console = console.to_string();
        self.wantlist.console_display = display;
        self.wantlist.console_class = klass;
        self.wantlist.filter_input.reset();
        self.wantlist.filter_active = false;
        self.wantlist.selected = 0;
        self.wantlist.scroll_offset = 0;
        self.wantlist.loading = true;
        self.wantlist.pending_select_title = select_title;
        self.previous_screen = self.screen;
        self.screen = ScreenId::Wantlist;
        self.push_cmd(BackendCmd::LoadCatalog {
            console: console.to_string(),
            force_refresh: false,
        });
    }

    /// Returns `true` if `(console, title)` is currently queued.
    #[must_use]
    pub fn is_queued(&self, console: &str, title: &str) -> bool {
        self.queue
            .iter()
            .any(|q| q.console == console && q.title == title)
    }

    /// Toggle an item in the queue, preserving exact insertion order for all other items.
    /// Returns `true` if the item is now queued, `false` if removed.
    pub fn toggle_queue(&mut self, item: QueuedItem) -> bool {
        if let Some(pos) = self
            .queue
            .iter()
            .position(|q| q.console == item.console && q.title == item.title)
        {
            self.queue.remove(pos);
            false
        } else {
            self.queue.push(item);
            true
        }
    }

    /// Add an item to the queue if not already present (preserving insertion order).
    pub fn queue_item(&mut self, item: QueuedItem) {
        if !self.is_queued(&item.console, &item.title) {
            self.queue.push(item);
        }
    }

    /// Remove an item from the queue if present.
    pub fn unqueue_item(&mut self, console: &str, title: &str) {
        self.queue
            .retain(|q| !(q.console == console && q.title == title));
    }

    /// Count queued items belonging to `console`.
    #[must_use]
    pub fn queued_count_for_console(&self, console: &str) -> usize {
        self.queue.iter().filter(|q| q.console == console).count()
    }

    /// Group queued items by console in first-seen console order, preserving item insertion order.
    #[must_use]
    pub fn queued_grouped_by_console(&self) -> Vec<(String, Vec<&QueuedItem>)> {
        let mut groups: Vec<(String, Vec<&QueuedItem>)> = Vec::new();
        for item in &self.queue {
            if let Some((_, list)) = groups.iter_mut().find(|(c, _)| c == &item.console) {
                list.push(item);
            } else {
                groups.push((item.console.clone(), vec![item]));
            }
        }
        groups
    }

    /// Convert the current queue into [`QueuedRequest`]s for [`BackendCmd::StartDownloads`].
    #[must_use]
    pub fn queued_requests(&self) -> Vec<QueuedRequest> {
        self.queue
            .iter()
            .map(|q| QueuedRequest {
                console: q.console.clone(),
                title: q.title.clone(),
                item_id: q.item_id.clone(),
            })
            .collect()
    }

    /// Faceted counts `(all, cart, disc, modern)` across the current `list_filter`.
    #[must_use]
    pub fn home_type_counts(&self) -> (usize, usize, usize, usize) {
        let mut all = 0;
        let mut cart = 0;
        let mut disc = 0;
        let mut modern = 0;
        for c in &self.consoles {
            if !self.home.list_filter.matches(c.catalog_status) {
                continue;
            }
            all += 1;
            if ClassFilter::A.matches(&c.class) {
                cart += 1;
            } else if ClassFilter::B.matches(&c.class) {
                disc += 1;
            } else if ClassFilter::C.matches(&c.class) {
                modern += 1;
            }
        }
        (all, cart, disc, modern)
    }

    /// Faceted counts `(all, has_list, no_list)` across the current `class_filter`.
    #[must_use]
    pub fn home_list_counts(&self) -> (usize, usize, usize) {
        let mut all = 0;
        let mut has_list = 0;
        let mut no_list = 0;
        for c in &self.consoles {
            if !self.home.class_filter.matches(&c.class) {
                continue;
            }
            all += 1;
            if c.catalog_status.has_list() {
                has_list += 1;
            } else {
                no_list += 1;
            }
        }
        (all, has_list, no_list)
    }

    /// Update a console's cached game-list status after a preview, catalog load, or
    /// background revalidation finishes.
    ///
    /// When `preserve_existing_on_empty` is `true` (stale-while-revalidate), a transient
    /// zero-title response never wipes an already-loaded console's list.
    pub fn update_console_catalog_status(
        &mut self,
        console: &str,
        title_count: usize,
        cache_age: Option<String>,
        checked_online: bool,
        preserve_existing_on_empty: bool,
    ) {
        let Some(entry) = self.consoles.iter_mut().find(|c| c.shortname == console) else {
            return;
        };
        if title_count > 0 {
            entry.catalog_status = CatalogStatus::HasList;
            entry.target_count = title_count;
            entry.cache_fresh = true;
            if cache_age.is_some() {
                entry.cache_age_label = cache_age;
            }
        } else if checked_online && !(preserve_existing_on_empty && entry.catalog_status.has_list())
        {
            entry.catalog_status = if entry.available {
                CatalogStatus::Empty
            } else {
                CatalogStatus::NoSources
            };
            entry.cache_fresh = false;
            entry.cache_age_label = None;
        }
    }

    /// Recompute `home.filtered_consoles` from `consoles`, `class_filter`, `list_filter`, and `filter_input`.
    pub fn refilter_home_consoles(&mut self) {
        let prev_shortname = self.selected_home_console().map(|c| c.shortname.clone());

        let base_matching: Vec<usize> = self
            .consoles
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                self.home.class_filter.matches(&c.class)
                    && self.home.list_filter.matches(c.catalog_status)
            })
            .map(|(idx, _)| idx)
            .collect();

        let query = self.home.filter_input.value().trim();
        if query.is_empty() {
            self.home.filtered_consoles = base_matching;
        } else {
            let haystacks: Vec<String> = base_matching
                .iter()
                .map(|&idx| {
                    let c = &self.consoles[idx];
                    let list_kw = match c.catalog_status {
                        CatalogStatus::HasList => "loaded has list cached ready",
                        CatalogStatus::NotFetched => "not loaded pending online uncached",
                        CatalogStatus::Empty => "not loaded no list empty",
                        CatalogStatus::NoSources => "not loaded no sources",
                    };
                    format!(
                        "{} {} {} {} {}",
                        c.shortname,
                        c.display_name,
                        class_short_label(&c.class),
                        class_full_label(&c.class),
                        list_kw,
                    )
                })
                .collect();
            let matched = fuzzy_filter_indices(query, &haystacks);
            self.home.filtered_consoles =
                matched.into_iter().map(|pos| base_matching[pos]).collect();
        }

        if self.home.filtered_consoles.is_empty() {
            self.home.selected_console = 0;
            self.home.console_scroll = 0;
        } else if let Some(prev) = prev_shortname
            && let Some(new_pos) = self
                .home
                .filtered_consoles
                .iter()
                .position(|&idx| self.consoles.get(idx).is_some_and(|c| c.shortname == prev))
        {
            self.home.selected_console = new_pos;
        } else if self.home.selected_console >= self.home.filtered_consoles.len() {
            self.home.selected_console = self.home.filtered_consoles.len() - 1;
        }
    }

    /// Currently highlighted console on the Home rail, if any.
    #[must_use]
    pub fn selected_home_console(&self) -> Option<&ConsoleSummary> {
        let idx = *self
            .home
            .filtered_consoles
            .get(self.home.selected_console)?;
        self.consoles.get(idx)
    }

    /// Request a cache-first preview load for the currently highlighted Home console
    /// if it differs from the currently loaded preview.
    ///
    /// Cached consoles render immediately; uncached consoles with online providers
    /// schedule a short debounced live fetch so scrolling stays fast while pausing on
    /// any console loads its game list automatically.
    pub fn request_home_preview_if_needed(&mut self) {
        let Some(console) = self.selected_home_console().cloned() else {
            self.home.preview_console = None;
            self.home.preview_rows.clear();
            self.home.preview_loading = false;
            self.home.pending_preview_fetch = None;
            return;
        };
        if self.home.preview_console.as_deref() == Some(console.shortname.as_str()) {
            return;
        }
        self.home.preview_console = Some(console.shortname.clone());
        self.home.preview_rows.clear();
        self.home.preview_selected = 0;
        self.home.preview_scroll = 0;
        self.home.pending_preview_fetch = None;
        match console.catalog_status {
            CatalogStatus::HasList => {
                self.home.preview_loading = true;
                self.push_cmd(BackendCmd::LoadWantlistPreview {
                    console: console.shortname,
                });
            }
            CatalogStatus::NotFetched if console.available => {
                self.home.preview_loading = true;
                self.home.pending_preview_fetch = Some((console.shortname, 1));
            }
            CatalogStatus::NotFetched | CatalogStatus::Empty | CatalogStatus::NoSources => {
                self.home.preview_loading = false;
                self.home.preview_cached = false;
                self.home.preview_cache_age = None;
            }
        }
    }

    /// Recompute `wantlist.filtered_indices` using `frizbee` fuzzy filtering and `sort_mode`.
    pub fn refilter_wantlist(&mut self) {
        let query = self.wantlist.filter_input.value().trim();
        let mut indices: Vec<usize> = if query.is_empty() {
            (0..self.wantlist.rows.len()).collect()
        } else {
            let haystacks: Vec<String> = self
                .wantlist
                .rows
                .iter()
                .map(|r| format!("{} {} {}", r.title, r.region, r.source))
                .collect();
            fuzzy_filter_indices(query, &haystacks)
        };

        let console = self.wantlist.console.clone();
        match self.wantlist.sort_mode {
            SortMode::Rank => {
                if query.is_empty() {
                    indices.sort_by_key(|&i| {
                        let r = &self.wantlist.rows[i];
                        (r.rank, r.title.to_ascii_lowercase())
                    });
                }
            }
            SortMode::Title => {
                indices.sort_by(|&a, &b| {
                    let ra = &self.wantlist.rows[a];
                    let rb = &self.wantlist.rows[b];
                    ra.title
                        .to_ascii_lowercase()
                        .cmp(&rb.title.to_ascii_lowercase())
                        .then_with(|| ra.rank.cmp(&rb.rank))
                });
            }
            SortMode::Status => {
                indices.sort_by_key(|&i| {
                    let r = &self.wantlist.rows[i];
                    let status_order = match r.status {
                        StatusKind::Downloading => 0,
                        StatusKind::Queued => 1,
                        StatusKind::Failed => 2,
                        StatusKind::Unverified => 3,
                        StatusKind::Cancelled => 4,
                        StatusKind::Idle => 5,
                        StatusKind::Verified => 6,
                    };
                    (status_order, r.rank)
                });
            }
            SortMode::Queued => {
                indices.sort_by_key(|&i| {
                    let r = &self.wantlist.rows[i];
                    let q_rank = self
                        .queue
                        .iter()
                        .position(|q| q.console == console && q.title == r.title);
                    match q_rank {
                        Some(pos) => (0usize, pos, r.rank),
                        None => (1usize, usize::MAX, r.rank),
                    }
                });
            }
        }

        self.wantlist.filtered_indices = indices;
        if self.wantlist.filtered_indices.is_empty() {
            self.wantlist.selected = 0;
            self.wantlist.scroll_offset = 0;
        } else if self.wantlist.selected >= self.wantlist.filtered_indices.len() {
            self.wantlist.selected = self.wantlist.filtered_indices.len() - 1;
        }
    }

    /// Recompute `omni_search.filtered_indices` using `frizbee`.
    pub fn refilter_omni_search(&mut self) {
        let query = self.omni_search.query_input.value().trim();
        if query.is_empty() {
            self.omni_search.filtered_indices = (0..self.omni_search.hits.len()).collect();
        } else {
            let haystacks: Vec<String> = self
                .omni_search
                .hits
                .iter()
                .map(|h| format!("{} {} {}", h.console, h.title, h.region))
                .collect();
            self.omni_search.filtered_indices = fuzzy_filter_indices(query, &haystacks);
        }
        if self.omni_search.filtered_indices.is_empty() {
            self.omni_search.selected = 0;
            self.omni_search.scroll_offset = 0;
        } else if self.omni_search.selected >= self.omni_search.filtered_indices.len() {
            self.omni_search.selected = self.omni_search.filtered_indices.len() - 1;
        }
    }

    /// Recompute `history.filtered_indices` from `status_filter` and `filter_input`.
    pub fn refilter_history(&mut self) {
        let status_matching: Vec<usize> = self
            .history
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| self.history.status_filter.matches(r.status))
            .map(|(i, _)| i)
            .collect();

        let query = self.history.filter_input.value().trim();
        if query.is_empty() {
            self.history.filtered_indices = status_matching;
        } else {
            let haystacks: Vec<String> = status_matching
                .iter()
                .map(|&idx| {
                    let r = &self.history.rows[idx];
                    format!("{} {} {} {}", r.console, r.title, r.source, r.filename)
                })
                .collect();
            let matched = fuzzy_filter_indices(query, &haystacks);
            self.history.filtered_indices = matched
                .into_iter()
                .map(|pos| status_matching[pos])
                .collect();
        }
        if self.history.filtered_indices.is_empty() {
            self.history.selected = 0;
            self.history.scroll_offset = 0;
        } else if self.history.selected >= self.history.filtered_indices.len() {
            self.history.selected = self.history.filtered_indices.len() - 1;
        }
    }

    /// Returns `true` if a text input field currently has keyboard focus (so global single-char
    /// shortcuts like `?`, `b`, `h`, `C`, `,` should type characters instead of navigating).
    #[must_use]
    pub fn is_text_input_focused(&self) -> bool {
        if self.modal.is_some() {
            return true;
        }
        match self.screen {
            ScreenId::Home => self.home.filter_active,
            ScreenId::Wantlist => self.wantlist.filter_active,
            ScreenId::History => self.history.filter_active,
            ScreenId::Settings => self.settings_ui.editing,
            ScreenId::Setup => self.setup.editing,
            _ => false,
        }
    }
}
