//! Async backend contract decoupling the pure Ratatui TUI from live network,
//! filesystem, and source-provider I/O.

use std::path::PathBuf;
use std::pin::Pin;

use retrofetch_core::config::{Config, TorrentMode};
use tokio::sync::mpsc::UnboundedSender;

use crate::theme::StatusKind;

/// Boxed `Send` future returned by [`TuiBackend::handle_cmd`].
pub type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Availability state of a console's local/remote game list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum CatalogStatus {
    /// Cached game list exists locally with at least one title ready to browse.
    HasList,
    /// Online providers are configured, but the game list has not been fetched yet.
    #[default]
    NotFetched,
    /// Providers were checked recently and returned zero titles.
    Empty,
    /// No catalog or download providers are configured for this console.
    NoSources,
}

impl CatalogStatus {
    /// Returns `true` when this console currently has a browsable game list.
    #[must_use]
    pub const fn has_list(self) -> bool {
        matches!(self, Self::HasList)
    }

    /// Distinct non-color symbol for this catalog state (survives `NO_COLOR`).
    #[must_use]
    pub const fn glyph(self) -> &'static str {
        match self {
            Self::HasList => "●",
            Self::NotFetched => "◌",
            Self::Empty | Self::NoSources => "×",
        }
    }

    /// Concise status tag rendered in the console rail when no game count exists.
    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::HasList => "ready",
            Self::NotFetched => "online",
            Self::Empty => "no list",
            Self::NoSources => "no src",
        }
    }

    /// Descriptive label shown in the Preview pane metadata strip.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::HasList => "Game list ready",
            Self::NotFetched => "Online catalog ready to load",
            Self::Empty => "No games returned by providers",
            Self::NoSources => "No providers configured",
        }
    }
}

/// Summary metadata for a console shown in the Home rail and selectors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleSummary {
    pub shortname: String,
    pub display_name: String,
    pub class: String,
    pub available: bool,
    pub catalog_status: CatalogStatus,
    pub sources: Vec<String>,
    pub local_count: usize,
    pub verified_count: usize,
    pub target_count: usize,
    pub cache_fresh: bool,
    pub cache_age_label: Option<String>,
}

/// One row in a console's catalog / wantlist table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogRow {
    pub rank: usize,
    pub title: String,
    pub region: String,
    pub status: StatusKind,
    pub source: String,
    pub item_id: Option<String>,
    pub size_bytes: Option<u64>,
}

/// One cross-console match returned for `Ctrl+K` Omni-Search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalSearchHit {
    pub console: String,
    pub console_display: String,
    pub title: String,
    pub region: String,
    pub status: StatusKind,
    pub source: String,
    pub rank: usize,
}

/// One BIOS file entry displayed in the BIOS Manager checklist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BiosEntryView {
    pub filename: String,
    pub description: String,
    pub required: bool,
    pub installed: bool,
    pub size_bytes: Option<u64>,
}

/// One persisted `.retrofetch-state.json` record displayed in Library History.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRow {
    pub console: String,
    pub title: String,
    pub status: StatusKind,
    pub source: String,
    pub filename: String,
    pub size_bytes: Option<u64>,
    pub sha1: Option<String>,
    pub timestamp: String,
}

/// Per-console coverage metrics displayed in the Coverage Dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageRowView {
    pub shortname: String,
    pub display_name: String,
    pub class: String,
    pub target: usize,
    pub acquired: usize,
    pub unverified: usize,
    pub failed: usize,
    pub pending: usize,
    pub cancelled: usize,
    pub status: String,
}

/// One failed game drilldown row in the Coverage Dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageFailedGame {
    pub console: String,
    pub title: String,
    pub reason: String,
}

/// Complete coverage snapshot loaded from persisted library state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageSnapshot {
    pub rows: Vec<CoverageRowView>,
    pub failed_games: Vec<CoverageFailedGame>,
    pub timestamp: String,
}

/// Editable view of all user-facing `config.yml` fields.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsValues {
    pub roms_root: PathBuf,
    pub bios_root: PathBuf,
    pub cache_dir: PathBuf,
    pub default_limit: usize,
    pub max_concurrent_downloads: usize,
    pub max_game_size_gb: Option<f64>,
    pub extract_archives: bool,
    pub torrent_mode: TorrentMode,
    pub qbittorrent_url: String,
    pub region_priority: Vec<String>,
}

impl Default for SettingsValues {
    fn default() -> Self {
        Self {
            roms_root: retrofetch_core::config::default_library_root(),
            bios_root: PathBuf::from("BIOS"),
            cache_dir: PathBuf::from(".cache"),
            default_limit: 75,
            max_concurrent_downloads: 3,
            max_game_size_gb: None,
            extract_archives: false,
            torrent_mode: TorrentMode::Managed,
            qbittorrent_url: "http://127.0.0.1:8080".to_string(),
            region_priority: vec![
                "USA".to_string(),
                "World".to_string(),
                "Europe".to_string(),
                "Japan".to_string(),
            ],
        }
    }
}

impl SettingsValues {
    /// Construct editable settings from a loaded [`Config`].
    #[must_use]
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            roms_root: cfg.roms_root.clone(),
            bios_root: cfg.bios_root.clone(),
            cache_dir: cfg.cache_dir.clone(),
            default_limit: cfg.default_limit,
            max_concurrent_downloads: cfg.max_concurrent_downloads,
            max_game_size_gb: cfg.max_game_size_gb,
            extract_archives: cfg.extract_archives,
            torrent_mode: cfg.torrent_mode,
            qbittorrent_url: cfg.qbittorrent_url.clone(),
            region_priority: cfg.region_priority.clone(),
        }
    }
}

/// A queued download item submitted from the TUI to the backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedRequest {
    pub console: String,
    pub title: String,
    pub item_id: Option<String>,
}

/// Live status row for one external runtime dependency (qBittorrent, RAR extractor, ADB).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyItemView {
    pub id: String,
    pub name: String,
    pub feature: String,
    pub installed: bool,
    pub auto_installable: bool,
    pub detail: String,
}

/// Status row for one built-in Retrofetch capability (ZIP/7z/TAR, DAT verifier, TLS impersonation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityItemView {
    pub name: String,
    pub available: bool,
    pub detail: String,
}

/// Operator resolution choice when `torrent_mode: managed` detects missing qBittorrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TorrentSetupChoice {
    AutoInstall,
    ContinueHttpOnly,
    UseExistingLoopback(String),
    DisableTorrent,
}

/// Severity level for transient footer toast notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warning,
    Error,
}

/// Commands dispatched by the TUI to the async backend.
#[derive(Debug, Clone, PartialEq)]
pub enum BackendCmd {
    LoadInitial,
    LoadWantlistPreview {
        console: String,
    },
    FetchHomePreview {
        console: String,
    },
    RefreshHomePreview {
        console: String,
    },
    SyncCatalogs {
        force_all: bool,
    },
    LoadCatalog {
        console: String,
        force_refresh: bool,
    },
    LoadOmniSearch {
        warm_uncached: bool,
    },
    StartDownloads {
        items: Vec<QueuedRequest>,
    },
    SetPaused(bool),
    CancelDownloads,
    LoadBios {
        console: String,
    },
    DownloadBios {
        console: String,
        filenames: Vec<String>,
    },
    LoadHistory,
    VerifyConsole {
        console: String,
    },
    LoadCoverage,
    ExportCoverageMarkdown,
    ExportCoverageJson,
    SaveSettings(SettingsValues),
    CompleteSetup(SettingsValues),
    ApplyTorrentSetup(TorrentSetupChoice),
    CheckDependencies,
    InstallDependency {
        id: Option<String>,
    },
    Shutdown,
}

/// Events emitted asynchronously by the backend back into the TUI event loop.
#[derive(Debug, Clone, PartialEq)]
pub enum BackendEvent {
    InitialData {
        consoles: Vec<ConsoleSummary>,
        settings: SettingsValues,
        needs_setup: bool,
        torrent_missing: bool,
    },
    ConsolesUpdated(Vec<ConsoleSummary>),
    CatalogSyncStarted {
        total: usize,
        unloaded: usize,
    },
    ConsoleCatalogSynced {
        console: String,
        title_count: usize,
        cache_age: Option<String>,
        was_cached: bool,
        done: usize,
        total: usize,
    },
    CatalogSyncFinished {
        loaded: usize,
        refreshed: usize,
        empty: usize,
    },
    WantlistPreviewLoaded {
        console: String,
        rows: Vec<CatalogRow>,
        cache_age: Option<String>,
        cached: bool,
    },
    CatalogLoaded {
        console: String,
        rows: Vec<CatalogRow>,
        cache_age: Option<String>,
        from_cache: bool,
    },
    OmniSearchLoaded {
        hits: Vec<GlobalSearchHit>,
        uncached_consoles: Vec<String>,
    },
    TransferProgress {
        item_id: String,
        console: String,
        title: String,
        provider: String,
        phase: String,
        bytes_done: u64,
        bytes_total: Option<u64>,
        speed_bps: f64,
    },
    TransferFinished {
        item_id: String,
        console: String,
        title: String,
        status: StatusKind,
        provider: String,
        detail: String,
    },
    TransferBatchComplete {
        verified: usize,
        unverified: usize,
        failed: usize,
        cancelled: usize,
    },
    BiosLoaded {
        console: String,
        entries: Vec<BiosEntryView>,
    },
    BiosProgress {
        console: String,
        filename: String,
        bytes_done: u64,
        bytes_total: Option<u64>,
        done: bool,
        error: Option<String>,
    },
    HistoryLoaded {
        rows: Vec<HistoryRow>,
    },
    VerifyFinished {
        console: String,
        verified: usize,
        unverified: usize,
        failed: usize,
    },
    CoverageLoaded(CoverageSnapshot),
    CoverageExported {
        format: String,
        path: String,
    },
    SettingsSaved(SettingsValues),
    SetupCompleted(SettingsValues),
    DependenciesLoaded {
        platform: String,
        dependencies: Vec<DependencyItemView>,
        capabilities: Vec<CapabilityItemView>,
    },
    DependencyInstallProgress {
        target: String,
        stage: String,
        bytes_done: u64,
        bytes_total: Option<u64>,
    },
    DependencyInstallFinished {
        target: String,
        success: bool,
        message: String,
    },
    Toast {
        message: String,
        kind: ToastKind,
    },
    Error {
        context: String,
        message: String,
    },
}

/// Async backend abstraction executed off the UI thread.
///
/// Production code in `rust/app` supplies the live `retrofetch-sources` implementation;
/// tests supply a deterministic in-memory mock implementation.
pub trait TuiBackend: Send + Sync + 'static {
    /// Handle one [`BackendCmd`], sending zero or more [`BackendEvent`]s on `tx`.
    fn handle_cmd(
        &self,
        cmd: BackendCmd,
        tx: UnboundedSender<BackendEvent>,
    ) -> BackendFuture<'_, ()>;
}
