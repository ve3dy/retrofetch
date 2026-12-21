//! Production async [`TuiBackend`] implementation wired to `retrofetch-core` and `retrofetch-sources`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use futures_util::stream::{self, StreamExt};

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use rayon::prelude::*;
use retrofetch_core::catalog::parse_nointro_name;
use retrofetch_core::config::{
    Config, ConsoleEntry, ConsolesFile, OverridesMap, TorrentMode, is_supported_class,
    resolve_data_path, save_config_patch,
};
use retrofetch_core::coverage::compute_coverage_from_consoles;
use retrofetch_core::dat::{
    VerifyResult, load_dat_index, load_dat_index_from_bytes, verify_file, verify_zip_member,
};
use retrofetch_core::dat_fetch::{DatLocation, bootstrap_dats, find_dat_or_embedded};
use retrofetch_core::events::{DownloadEvent, EventBus};
use retrofetch_core::ranker::resolve_download_set;
use retrofetch_core::report::{write_coverage_json, write_coverage_markdown};
use retrofetch_core::resources::BUNDLED_CONFIG_EXAMPLE;
use retrofetch_core::state::{
    GameEntry, GameStatus, TerminalOutcome, TransferPhase, VerificationStatus, load_state,
    save_state, update_game,
};
use retrofetch_core::wantlist_cache::{is_recently_empty, load_cached};
use retrofetch_sources::adapters::bios::BiosSource;
use retrofetch_sources::deps::{
    DependencyId, auto_install_all_missing, auto_install_dependency, inspect_dependencies,
};
use retrofetch_sources::http::HttpClient;
use retrofetch_sources::orchestrator::{RunConsoleOptions, run_console};
use retrofetch_sources::qbittorrent::{discover_qbittorrent, validate_loopback_url};
use retrofetch_sources::registry::available_sources;
use retrofetch_sources::torrent::{InstallProgressCallback, auto_install_qbittorrent};
use retrofetch_sources::wantlist_fetcher::get_or_fetch_wantlist_async;
use retrofetch_tui::backend::{
    BackendCmd, BackendEvent, BackendFuture, BiosEntryView, CapabilityItemView, CatalogRow,
    CatalogStatus, ConsoleSummary, CoverageFailedGame, CoverageRowView, CoverageSnapshot,
    DependencyItemView, GlobalSearchHit, HistoryRow, QueuedRequest, SettingsValues, ToastKind,
    TorrentSetupChoice, TuiBackend,
};
use retrofetch_tui::theme::StatusKind;
use tokio::sync::{Mutex as AsyncMutex, RwLock, mpsc::UnboundedSender};
use tokio_util::sync::CancellationToken;

/// Popular consoles prioritized first during background game-list pre-warming so
/// the systems users look for first populate within seconds of launch.
const PRIORITY_SYNC_CONSOLES: &[&str] = &[
    "nes",
    "snes",
    "n64",
    "gb",
    "gbc",
    "gba",
    "nds",
    "n3ds",
    "gc",
    "wii",
    "wiiu",
    "switch",
    "switch2",
    "psx",
    "ps2",
    "psp",
    "ps3",
    "ps5",
    "psvita",
    "genesis",
    "dreamcast",
    "saturn",
    "xbox",
    "xboxseriesx",
    "neogeo",
    "pcengine",
    "atari2600",
    "mastersystem",
    "gamegear",
    "segacd",
    "3do",
];

/// Minimum age (10 minutes) before an already-cached console is revalidated on
/// launch, preventing rapid restart loops from hammering upstream providers.
pub const LAUNCH_REVALIDATE_COOLDOWN_SECS: i64 = 10 * 60;

fn auto_sync_disabled_by_env() -> bool {
    std::env::var("RETROFETCH_NO_AUTO_SYNC")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Return `true` if a cached wantlist timestamp is old enough to revalidate on launch.
pub(crate) fn needs_launch_revalidation(cached_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now.signed_duration_since(cached_at).num_seconds() >= LAUNCH_REVALIDATE_COOLDOWN_SECS
}

/// Live async backend driving the Ratatui TUI from `retrofetch-core` and `retrofetch-sources`.
pub struct LiveTuiBackend {
    config: Arc<RwLock<Config>>,
    config_path: PathBuf,
    consoles: Arc<ConsolesFile>,
    overrides: Arc<RwLock<OverridesMap>>,
    first_run: Arc<AtomicBool>,
    allow_torrent_runtime: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
    active_stop: Arc<AsyncMutex<Option<CancellationToken>>>,
    sync_stop: Arc<AsyncMutex<Option<CancellationToken>>>,
    http_client: HttpClient,
}

impl LiveTuiBackend {
    pub fn new(
        config: Config,
        config_path: PathBuf,
        consoles: ConsolesFile,
        overrides: OverridesMap,
        first_run: bool,
    ) -> Self {
        let http_client = HttpClient::new().unwrap_or_else(|_| {
            // Fall back to default client construction on unexpected TLS error; ring provider is installed at startup.
            HttpClient::new().expect("default HttpClient")
        });
        Self {
            config: Arc::new(RwLock::new(config)),
            config_path,
            consoles: Arc::new(consoles),
            overrides: Arc::new(RwLock::new(overrides)),
            first_run: Arc::new(AtomicBool::new(first_run)),
            allow_torrent_runtime: Arc::new(AtomicBool::new(true)),
            pause_flag: Arc::new(AtomicBool::new(false)),
            active_stop: Arc::new(AsyncMutex::new(None)),
            sync_stop: Arc::new(AsyncMutex::new(None)),
            http_client,
        }
    }

    fn find_console(&self, shortname: &str) -> Option<&ConsoleEntry> {
        self.consoles
            .consoles
            .iter()
            .find(|c| c.shortname == shortname)
    }

    fn format_age(ts: DateTime<Utc>) -> String {
        let secs = Utc::now().signed_duration_since(ts).num_seconds().max(0);
        if secs < 60 {
            "just now".to_string()
        } else if secs < 3600 {
            format!("{}m ago", secs / 60)
        } else if secs < 86_400 {
            format!("{}h ago", secs / 3600)
        } else {
            format!("{}d ago", secs / 86_400)
        }
    }

    fn map_game_status(game: &GameEntry) -> StatusKind {
        match game.status {
            GameStatus::Acquired => StatusKind::Verified,
            GameStatus::Unverified => StatusKind::Unverified,
            GameStatus::Failed => StatusKind::Failed,
            GameStatus::Cancelled => StatusKind::Cancelled,
            GameStatus::Pending => {
                if matches!(game.phase, Some(TransferPhase::Downloading)) {
                    StatusKind::Downloading
                } else {
                    StatusKind::Queued
                }
            }
            GameStatus::Skipped => StatusKind::Idle,
        }
    }

    fn build_console_summaries_for(consoles: &ConsolesFile, cfg: &Config) -> Vec<ConsoleSummary> {
        consoles
            .consoles
            .iter()
            .filter(|entry| is_supported_class(&entry.class))
            .map(|entry| {
                let sources = available_sources(entry, true, Some(cfg.torrent_mode));
                let available = !sources.is_empty();
                let cached = load_cached(&cfg.cache_dir, &entry.shortname);
                let recently_empty = cached.is_none()
                    && available
                    && is_recently_empty(&cfg.cache_dir, &entry.shortname);
                let state = load_state(&entry.shortname, &cfg.roms_root);

                let local_count = state
                    .games
                    .iter()
                    .filter(|g| {
                        g.outcome == Some(TerminalOutcome::Acquired)
                            || matches!(g.status, GameStatus::Acquired | GameStatus::Unverified)
                    })
                    .count();
                let verified_count = state
                    .games
                    .iter()
                    .filter(|g| g.status == GameStatus::Acquired)
                    .count();
                let cached_count = cached.as_ref().map(|c| c.titles.len()).unwrap_or(0);
                let catalog_status = if cached_count > 0 {
                    CatalogStatus::HasList
                } else if !available {
                    CatalogStatus::NoSources
                } else if recently_empty || cached.as_ref().is_some_and(|c| c.titles.is_empty()) {
                    CatalogStatus::Empty
                } else {
                    CatalogStatus::NotFetched
                };
                let target_count = cached
                    .as_ref()
                    .map(|c| c.titles.len())
                    .unwrap_or(state.games.len());
                let cache_fresh = cached.is_some();
                let cache_age_label = cached.as_ref().map(|c| Self::format_age(c.cached_at));

                ConsoleSummary {
                    shortname: entry.shortname.clone(),
                    display_name: if entry.display_name.is_empty() {
                        entry.shortname.clone()
                    } else {
                        entry.display_name.clone()
                    },
                    class: entry.class.clone(),
                    available,
                    catalog_status,
                    sources,
                    local_count,
                    verified_count,
                    target_count,
                    cache_fresh,
                    cache_age_label,
                }
            })
            .collect()
    }

    fn build_console_summaries(&self, cfg: &Config) -> Vec<ConsoleSummary> {
        Self::build_console_summaries_for(&self.consoles, cfg)
    }

    fn build_catalog_rows(
        &self,
        entry: &ConsoleEntry,
        titles: &[String],
        cfg: &Config,
    ) -> Vec<CatalogRow> {
        let state = load_state(&entry.shortname, &cfg.roms_root);
        let mut by_title: HashMap<String, &GameEntry> = HashMap::new();
        for g in &state.games {
            by_title.insert(g.title.to_lowercase(), g);
        }
        let default_source = available_sources(entry, true, Some(cfg.torrent_mode))
            .into_iter()
            .next()
            .unwrap_or_else(|| "-".to_string());

        titles
            .iter()
            .enumerate()
            .map(|(idx, title)| {
                // Wantlist titles have no file extension; append a dummy one so dots
                // inside titles (e.g. "Super Mario Bros. (World)") are not stripped as extensions.
                let parsed = parse_nointro_name(&format!("{title}.rom"));
                let region = if parsed.regions.is_empty() {
                    "-".to_string()
                } else {
                    parsed.regions.join(", ")
                };
                if let Some(existing) = by_title.get(&title.to_lowercase()) {
                    CatalogRow {
                        rank: idx + 1,
                        title: title.clone(),
                        region,
                        status: Self::map_game_status(existing),
                        source: existing
                            .source
                            .clone()
                            .unwrap_or_else(|| default_source.clone()),
                        item_id: existing.item_id.clone(),
                        size_bytes: existing.size_bytes,
                    }
                } else {
                    CatalogRow {
                        rank: idx + 1,
                        title: title.clone(),
                        region,
                        status: StatusKind::Idle,
                        source: default_source.clone(),
                        item_id: None,
                        size_bytes: None,
                    }
                }
            })
            .collect()
    }

    fn settings_patch(values: &SettingsValues) -> IndexMap<String, serde_json::Value> {
        let mut patch = IndexMap::new();
        patch.insert(
            "roms_root".to_string(),
            serde_json::json!(values.roms_root.to_string_lossy()),
        );
        patch.insert(
            "bios_root".to_string(),
            serde_json::json!(values.bios_root.to_string_lossy()),
        );
        patch.insert(
            "cache_dir".to_string(),
            serde_json::json!(values.cache_dir.to_string_lossy()),
        );
        patch.insert(
            "default_limit".to_string(),
            serde_json::json!(values.default_limit),
        );
        patch.insert(
            "max_concurrent_downloads".to_string(),
            serde_json::json!(values.max_concurrent_downloads),
        );
        patch.insert(
            "max_game_size_gb".to_string(),
            match values.max_game_size_gb {
                Some(gb) => serde_json::json!(gb),
                None => serde_json::Value::Null,
            },
        );
        patch.insert(
            "extract_archives".to_string(),
            serde_json::json!(values.extract_archives),
        );
        let mode_str = match values.torrent_mode {
            TorrentMode::Managed => "managed",
            TorrentMode::Existing => "existing",
            TorrentMode::Disabled => "disabled",
        };
        patch.insert("torrent_mode".to_string(), serde_json::json!(mode_str));
        patch.insert(
            "qbittorrent_url".to_string(),
            serde_json::json!(values.qbittorrent_url),
        );
        patch.insert(
            "region_priority".to_string(),
            serde_json::json!(values.region_priority),
        );
        patch
    }

    fn apply_settings_to_config(cfg: &mut Config, values: &SettingsValues) {
        cfg.roms_root = values.roms_root.clone();
        cfg.bios_root = values.bios_root.clone();
        cfg.cache_dir = values.cache_dir.clone();
        cfg.default_limit = values.default_limit;
        cfg.max_concurrent_downloads = values.max_concurrent_downloads;
        cfg.max_game_size_gb = values.max_game_size_gb;
        cfg.extract_archives = values.extract_archives;
        cfg.torrent_mode = values.torrent_mode;
        cfg.qbittorrent_url = values.qbittorrent_url.clone();
        cfg.region_priority = values.region_priority.clone();
    }

    async fn handle_load_initial(&self, tx: UnboundedSender<BackendEvent>) {
        let cfg = self.config.read().await.clone();
        let needs_setup = self.first_run.load(Ordering::Relaxed);
        let consoles_arc = Arc::clone(&self.consoles);
        let cfg_for_work = cfg.clone();

        let (summaries, torrent_missing) = tokio::task::spawn_blocking(move || {
            let summaries = Self::build_console_summaries_for(&consoles_arc, &cfg_for_work);

            let torrent_missing =
                if !needs_setup && cfg_for_work.torrent_mode == TorrentMode::Managed {
                    matches!(
                        discover_qbittorrent(cfg_for_work.qbittorrent_path.as_deref()),
                        Ok(None)
                    )
                } else {
                    false
                };
            (summaries, torrent_missing)
        })
        .await
        .unwrap_or_else(|_| (self.build_console_summaries(&cfg), false));

        let _ = tx.send(BackendEvent::InitialData {
            consoles: summaries,
            settings: SettingsValues::from_config(&cfg),
            needs_setup,
            torrent_missing,
        });
    }

    async fn handle_start_downloads(
        &self,
        items: Vec<QueuedRequest>,
        tx: UnboundedSender<BackendEvent>,
    ) {
        if items.is_empty() {
            return;
        }
        let token = CancellationToken::new();
        {
            let mut guard = self.active_stop.lock().await;
            if let Some(prev) = guard.take() {
                prev.cancel();
            }
            *guard = Some(token.clone());
        }
        self.pause_flag.store(false, Ordering::Relaxed);

        let cfg = self.config.read().await.clone();
        let allow_torrent = self.allow_torrent_runtime.load(Ordering::Relaxed)
            && cfg.torrent_mode != TorrentMode::Disabled;

        // Group queued requests by console preserving user queue order.
        let mut grouped: IndexMap<String, Vec<QueuedRequest>> = IndexMap::new();
        for req in items {
            grouped.entry(req.console.clone()).or_default().push(req);
        }

        let mut total_verified = 0usize;
        let mut total_unverified = 0usize;
        let mut total_failed = 0usize;
        let mut total_cancelled = 0usize;

        let dats_dir = resolve_data_path("dats").ok();

        for (console_short, reqs) in grouped {
            if token.is_cancelled() {
                total_cancelled += reqs.len();
                break;
            }
            let Some(entry) = self.find_console(&console_short).cloned() else {
                for r in &reqs {
                    total_failed += 1;
                    let _ = tx.send(BackendEvent::TransferFinished {
                        item_id: r
                            .item_id
                            .clone()
                            .unwrap_or_else(|| format!("{}:{}", r.console, r.title)),
                        console: r.console.clone(),
                        title: r.title.clone(),
                        status: StatusKind::Failed,
                        provider: "-".to_string(),
                        detail: format!("Unknown console: {console_short}"),
                    });
                }
                continue;
            };

            let wantlist: Vec<String> = reqs.iter().map(|r| r.title.clone()).collect();
            let bus = EventBus::default();
            let mut rx = bus.subscribe();
            let tx_events = tx.clone();
            let console_for_events = console_short.clone();

            let forwarder = tokio::spawn(async move {
                let mut active_provider: HashMap<String, String> = HashMap::new();
                loop {
                    match rx.recv().await {
                        Ok(ev) => match ev {
                            DownloadEvent::GameStart {
                                game,
                                source,
                                console,
                                item_id,
                            } => {
                                let id = item_id.unwrap_or_else(|| format!("{console}:{game}"));
                                active_provider.insert(id.clone(), source.clone());
                                let _ = tx_events.send(BackendEvent::TransferProgress {
                                    item_id: id,
                                    console,
                                    title: game,
                                    provider: source,
                                    phase: "downloading".to_string(),
                                    bytes_done: 0,
                                    bytes_total: None,
                                    speed_bps: 0.0,
                                });
                            }
                            DownloadEvent::GameBytes {
                                game,
                                downloaded,
                                total,
                                item_id,
                                speed_bps,
                                ..
                            } => {
                                let id = item_id
                                    .unwrap_or_else(|| format!("{console_for_events}:{game}"));
                                let provider = active_provider
                                    .get(&id)
                                    .cloned()
                                    .unwrap_or_else(|| "http".to_string());
                                let _ = tx_events.send(BackendEvent::TransferProgress {
                                    item_id: id,
                                    console: console_for_events.clone(),
                                    title: game,
                                    provider,
                                    phase: "downloading".to_string(),
                                    bytes_done: downloaded,
                                    bytes_total: (total > 0).then_some(total),
                                    speed_bps: speed_bps.unwrap_or(0) as f64,
                                });
                            }
                            DownloadEvent::GameStage {
                                game,
                                stage,
                                item_id,
                                ..
                            } => {
                                let id = item_id
                                    .unwrap_or_else(|| format!("{console_for_events}:{game}"));
                                let provider = active_provider
                                    .get(&id)
                                    .cloned()
                                    .unwrap_or_else(|| "http".to_string());
                                let _ = tx_events.send(BackendEvent::TransferProgress {
                                    item_id: id,
                                    console: console_for_events.clone(),
                                    title: game,
                                    provider,
                                    phase: stage,
                                    bytes_done: 0,
                                    bytes_total: None,
                                    speed_bps: 0.0,
                                });
                            }
                            DownloadEvent::GameDone {
                                game,
                                source,
                                size,
                                item_id,
                                ..
                            } => {
                                let id = item_id
                                    .unwrap_or_else(|| format!("{console_for_events}:{game}"));
                                let _ = tx_events.send(BackendEvent::TransferFinished {
                                    item_id: id,
                                    console: console_for_events.clone(),
                                    title: game,
                                    status: StatusKind::Verified,
                                    provider: source,
                                    detail: format!("{size} bytes verified"),
                                });
                            }
                            DownloadEvent::GameUnverified {
                                game,
                                source,
                                reason,
                                item_id,
                            } => {
                                let id = item_id
                                    .unwrap_or_else(|| format!("{console_for_events}:{game}"));
                                let _ = tx_events.send(BackendEvent::TransferFinished {
                                    item_id: id,
                                    console: console_for_events.clone(),
                                    title: game,
                                    status: StatusKind::Unverified,
                                    provider: source,
                                    detail: reason.unwrap_or_else(|| "unverified".to_string()),
                                });
                            }
                            DownloadEvent::GameFailed {
                                game,
                                reason,
                                item_id,
                            } => {
                                let id = item_id
                                    .unwrap_or_else(|| format!("{console_for_events}:{game}"));
                                let provider = active_provider
                                    .get(&id)
                                    .cloned()
                                    .unwrap_or_else(|| "-".to_string());
                                let _ = tx_events.send(BackendEvent::TransferFinished {
                                    item_id: id,
                                    console: console_for_events.clone(),
                                    title: game,
                                    status: StatusKind::Failed,
                                    provider,
                                    detail: reason,
                                });
                            }
                            DownloadEvent::GameCancelled {
                                game,
                                reason,
                                item_id,
                            } => {
                                let id = item_id
                                    .unwrap_or_else(|| format!("{console_for_events}:{game}"));
                                let provider = active_provider
                                    .get(&id)
                                    .cloned()
                                    .unwrap_or_else(|| "-".to_string());
                                let _ = tx_events.send(BackendEvent::TransferFinished {
                                    item_id: id,
                                    console: console_for_events.clone(),
                                    title: game,
                                    status: StatusKind::Cancelled,
                                    provider,
                                    detail: reason.unwrap_or_else(|| "cancelled".to_string()),
                                });
                            }
                            DownloadEvent::GameSkipped {
                                game,
                                reason,
                                item_id,
                                ..
                            } => {
                                let id = item_id
                                    .unwrap_or_else(|| format!("{console_for_events}:{game}"));
                                let _ = tx_events.send(BackendEvent::TransferFinished {
                                    item_id: id,
                                    console: console_for_events.clone(),
                                    title: game,
                                    status: StatusKind::Verified,
                                    provider: "local".to_string(),
                                    detail: reason,
                                });
                            }
                            DownloadEvent::RateLimit {
                                source,
                                retry_after,
                            } => {
                                let _ = tx_events.send(BackendEvent::Toast {
                                    message: format!(
                                        "Rate-limited on {source}; retrying in {retry_after:.0}s"
                                    ),
                                    kind: ToastKind::Warning,
                                });
                            }
                            DownloadEvent::CloudflareBlock { source, status } => {
                                let _ = tx_events.send(BackendEvent::Toast {
                                    message: format!("Cloudflare blocked {source} (HTTP {status})"),
                                    kind: ToastKind::Warning,
                                });
                            }
                            _ => {}
                        },
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });

            let opts = RunConsoleOptions::new()
                .with_allow_torrent(allow_torrent)
                .with_dry_run(false)
                .with_dats_dir(dats_dir.as_deref())
                .with_event_bus(Some(&bus))
                .with_stop_token(Some(&token))
                .with_pause_flag(Some(&self.pause_flag))
                .with_http_client(Some(self.http_client.clone()));

            let report = run_console(&entry, &wantlist, &cfg, &self.consoles, opts).await;
            drop(bus);
            let _ = forwarder.await;

            total_verified += report.acquired;
            total_unverified += report.unverified;
            total_failed += report.failed;
            total_cancelled += report.cancelled;
        }

        let _ = tx.send(BackendEvent::TransferBatchComplete {
            verified: total_verified,
            unverified: total_unverified,
            failed: total_failed,
            cancelled: total_cancelled,
        });
    }
}

impl TuiBackend for LiveTuiBackend {
    fn handle_cmd(
        &self,
        cmd: BackendCmd,
        tx: UnboundedSender<BackendEvent>,
    ) -> BackendFuture<'_, ()> {
        Box::pin(async move {
            match cmd {
                BackendCmd::LoadInitial => {
                    self.handle_load_initial(tx).await;
                }
                BackendCmd::LoadWantlistPreview { console } => {
                    let cfg = self.config.read().await.clone();
                    let Some(entry) = self.find_console(&console).cloned() else {
                        let _ = tx.send(BackendEvent::WantlistPreviewLoaded {
                            console,
                            rows: Vec::new(),
                            cache_age: None,
                            cached: false,
                        });
                        return;
                    };
                    let overrides = self.overrides.read().await.get(&console).cloned();
                    let cached = load_cached(&cfg.cache_dir, &console);
                    if let Some(hit) = cached {
                        let projected = resolve_download_set(&hit.titles, overrides.as_ref(), 0);
                        let rows = self.build_catalog_rows(&entry, &projected, &cfg);
                        let age = Some(Self::format_age(hit.cached_at));
                        let _ = tx.send(BackendEvent::WantlistPreviewLoaded {
                            console,
                            rows,
                            cache_age: age,
                            cached: true,
                        });
                    } else {
                        let _ = tx.send(BackendEvent::WantlistPreviewLoaded {
                            console,
                            rows: Vec::new(),
                            cache_age: None,
                            cached: false,
                        });
                    }
                }
                BackendCmd::FetchHomePreview { console } => {
                    if auto_sync_disabled_by_env() {
                        let _ = tx.send(BackendEvent::WantlistPreviewLoaded {
                            console,
                            rows: Vec::new(),
                            cache_age: None,
                            cached: false,
                        });
                        return;
                    }
                    let cfg = self.config.read().await.clone();
                    let Some(entry) = self.find_console(&console).cloned() else {
                        let _ = tx.send(BackendEvent::WantlistPreviewLoaded {
                            console,
                            rows: Vec::new(),
                            cache_age: None,
                            cached: false,
                        });
                        return;
                    };
                    let ov = self.overrides.read().await.get(&console).cloned();
                    let (titles, _) = get_or_fetch_wantlist_async(
                        &entry,
                        ov.as_ref(),
                        &cfg,
                        None,
                        false,
                        Some(self.http_client.clone()),
                    )
                    .await;
                    let cache_age = load_cached(&cfg.cache_dir, &console)
                        .map(|c| Self::format_age(c.cached_at));
                    let rows = self.build_catalog_rows(&entry, &titles, &cfg);
                    let has_rows = !rows.is_empty();
                    let _ = tx.send(BackendEvent::WantlistPreviewLoaded {
                        console,
                        rows,
                        cache_age,
                        cached: has_rows,
                    });
                    if !has_rows {
                        let _ = tx.send(BackendEvent::ConsolesUpdated(
                            self.build_console_summaries(&cfg),
                        ));
                    }
                }
                BackendCmd::RefreshHomePreview { console } => {
                    let cfg = self.config.read().await.clone();
                    let Some(entry) = self.find_console(&console).cloned() else {
                        let _ = tx.send(BackendEvent::WantlistPreviewLoaded {
                            console,
                            rows: Vec::new(),
                            cache_age: None,
                            cached: false,
                        });
                        return;
                    };
                    let ov = self.overrides.read().await.get(&console).cloned();
                    let (titles, _) = get_or_fetch_wantlist_async(
                        &entry,
                        ov.as_ref(),
                        &cfg,
                        None,
                        true,
                        Some(self.http_client.clone()),
                    )
                    .await;
                    let cache_age = load_cached(&cfg.cache_dir, &console)
                        .map(|c| Self::format_age(c.cached_at));
                    let rows = self.build_catalog_rows(&entry, &titles, &cfg);
                    let has_rows = !rows.is_empty();
                    let _ = tx.send(BackendEvent::WantlistPreviewLoaded {
                        console,
                        rows,
                        cache_age,
                        cached: has_rows,
                    });
                    if !has_rows {
                        let _ = tx.send(BackendEvent::ConsolesUpdated(
                            self.build_console_summaries(&cfg),
                        ));
                        let _ = tx.send(BackendEvent::Toast {
                            message: format!(
                                "No titles returned by providers for {}",
                                entry.display_name
                            ),
                            kind: ToastKind::Warning,
                        });
                    }
                }
                BackendCmd::SyncCatalogs { force_all } => {
                    if auto_sync_disabled_by_env() {
                        let _ = tx.send(BackendEvent::CatalogSyncFinished {
                            loaded: 0,
                            refreshed: 0,
                            empty: 0,
                        });
                        return;
                    }
                    let cancel = {
                        let mut guard = self.sync_stop.lock().await;
                        if let Some(prev) = guard.take() {
                            prev.cancel();
                        }
                        let token = CancellationToken::new();
                        *guard = Some(token.clone());
                        token
                    };
                    let cfg = self.config.read().await.clone();
                    let overrides_map = self.overrides.read().await.clone();
                    let now = Utc::now();

                    // Build two ordered queues:
                    // 1) Unloaded consoles first (missing cache & not recently empty, or all empty on force_all)
                    // 2) Cached consoles older than the 10-minute anti-spam cooldown (or all cached on force_all)
                    let mut unloaded_targets: Vec<ConsoleEntry> = Vec::new();
                    let mut revalidate_targets: Vec<ConsoleEntry> = Vec::new();
                    for entry in &self.consoles.consoles {
                        if !is_supported_class(&entry.class)
                            || available_sources(entry, true, Some(cfg.torrent_mode)).is_empty()
                        {
                            continue;
                        }
                        if let Some(cached) = load_cached(&cfg.cache_dir, &entry.shortname) {
                            if force_all || needs_launch_revalidation(cached.cached_at, now) {
                                revalidate_targets.push(entry.clone());
                            }
                        } else if force_all || !is_recently_empty(&cfg.cache_dir, &entry.shortname)
                        {
                            unloaded_targets.push(entry.clone());
                        }
                    }

                    let priority_key = |entry: &ConsoleEntry| {
                        PRIORITY_SYNC_CONSOLES
                            .iter()
                            .position(|p| *p == entry.shortname)
                            .unwrap_or(usize::MAX)
                    };
                    unloaded_targets.sort_by_key(&priority_key);
                    revalidate_targets.sort_by_key(&priority_key);

                    let unloaded_count = unloaded_targets.len();
                    let targets: Vec<(ConsoleEntry, bool)> = unloaded_targets
                        .into_iter()
                        .map(|e| (e, false))
                        .chain(revalidate_targets.into_iter().map(|e| (e, true)))
                        .collect();

                    let total = targets.len();
                    if total == 0 {
                        let _ = tx.send(BackendEvent::CatalogSyncFinished {
                            loaded: 0,
                            refreshed: 0,
                            empty: 0,
                        });
                        return;
                    }

                    let _ = tx.send(BackendEvent::CatalogSyncStarted {
                        total,
                        unloaded: unloaded_count,
                    });

                    let done_counter = Arc::new(AtomicUsize::new(0));
                    let loaded_counter = Arc::new(AtomicUsize::new(0));
                    let refreshed_counter = Arc::new(AtomicUsize::new(0));
                    let empty_counter = Arc::new(AtomicUsize::new(0));
                    let http = self.http_client.clone();

                    stream::iter(targets)
                        .map(|(entry, was_cached)| {
                            let cfg = cfg.clone();
                            let ov = overrides_map.get(&entry.shortname).cloned();
                            let http = http.clone();
                            let tx = tx.clone();
                            let cancel = cancel.clone();
                            let done_counter = Arc::clone(&done_counter);
                            let loaded_counter = Arc::clone(&loaded_counter);
                            let refreshed_counter = Arc::clone(&refreshed_counter);
                            let empty_counter = Arc::clone(&empty_counter);
                            async move {
                                if cancel.is_cancelled() {
                                    return;
                                }
                                let (titles, _) = get_or_fetch_wantlist_async(
                                    &entry,
                                    ov.as_ref(),
                                    &cfg,
                                    None,
                                    was_cached || force_all,
                                    Some(http),
                                )
                                .await;
                                if cancel.is_cancelled() {
                                    return;
                                }
                                let title_count = titles.len();
                                if title_count > 0 {
                                    if was_cached {
                                        refreshed_counter.fetch_add(1, Ordering::Relaxed);
                                    } else {
                                        loaded_counter.fetch_add(1, Ordering::Relaxed);
                                    }
                                } else if !was_cached {
                                    empty_counter.fetch_add(1, Ordering::Relaxed);
                                }
                                let done = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
                                let cache_age = if title_count > 0 {
                                    Some("just now".to_string())
                                } else {
                                    load_cached(&cfg.cache_dir, &entry.shortname)
                                        .map(|c| Self::format_age(c.cached_at))
                                };
                                let _ = tx.send(BackendEvent::ConsoleCatalogSynced {
                                    console: entry.shortname,
                                    title_count,
                                    cache_age,
                                    was_cached,
                                    done,
                                    total,
                                });
                            }
                        })
                        .buffer_unordered(12)
                        .collect::<Vec<()>>()
                        .await;

                    if !cancel.is_cancelled() {
                        let _ = tx.send(BackendEvent::CatalogSyncFinished {
                            loaded: loaded_counter.load(Ordering::Relaxed),
                            refreshed: refreshed_counter.load(Ordering::Relaxed),
                            empty: empty_counter.load(Ordering::Relaxed),
                        });
                    }
                }
                BackendCmd::LoadCatalog {
                    console,
                    force_refresh,
                } => {
                    let cfg = self.config.read().await.clone();
                    let Some(entry) = self.find_console(&console).cloned() else {
                        let _ = tx.send(BackendEvent::Error {
                            context: "Catalog".to_string(),
                            message: format!("Unknown console: {console}"),
                        });
                        return;
                    };
                    let ov = self.overrides.read().await.get(&console).cloned();
                    let (titles, from_cache) = get_or_fetch_wantlist_async(
                        &entry,
                        ov.as_ref(),
                        &cfg,
                        None,
                        force_refresh,
                        Some(self.http_client.clone()),
                    )
                    .await;
                    let cache_age = load_cached(&cfg.cache_dir, &console)
                        .map(|c| Self::format_age(c.cached_at));
                    let rows = self.build_catalog_rows(&entry, &titles, &cfg);
                    let _ = tx.send(BackendEvent::CatalogLoaded {
                        console,
                        rows,
                        cache_age,
                        from_cache,
                    });
                }
                BackendCmd::LoadOmniSearch { warm_uncached } => {
                    let cfg = self.config.read().await.clone();
                    let overrides_map = self.overrides.read().await.clone();
                    let supported: Vec<ConsoleEntry> = self
                        .consoles
                        .consoles
                        .iter()
                        .filter(|c| is_supported_class(&c.class))
                        .cloned()
                        .collect();

                    let mut hits = Vec::new();
                    let mut uncached = Vec::new();

                    for entry in &supported {
                        let titles =
                            if let Some(cached) = load_cached(&cfg.cache_dir, &entry.shortname) {
                                Some(cached.titles)
                            } else if warm_uncached {
                                let ov = overrides_map.get(&entry.shortname);
                                let (fetched, _) = get_or_fetch_wantlist_async(
                                    entry,
                                    ov,
                                    &cfg,
                                    None,
                                    false,
                                    Some(self.http_client.clone()),
                                )
                                .await;
                                if fetched.is_empty() {
                                    uncached.push(entry.shortname.clone());
                                    None
                                } else {
                                    Some(fetched)
                                }
                            } else {
                                uncached.push(entry.shortname.clone());
                                None
                            };

                        if let Some(titles) = titles {
                            let rows = self.build_catalog_rows(entry, &titles, &cfg);
                            let display = if entry.display_name.is_empty() {
                                entry.shortname.clone()
                            } else {
                                entry.display_name.clone()
                            };
                            for row in rows {
                                hits.push(GlobalSearchHit {
                                    console: entry.shortname.clone(),
                                    console_display: display.clone(),
                                    title: row.title,
                                    region: row.region,
                                    status: row.status,
                                    source: row.source,
                                    rank: row.rank,
                                });
                            }
                        }
                    }

                    if warm_uncached {
                        let _ = tx.send(BackendEvent::ConsolesUpdated(
                            self.build_console_summaries(&cfg),
                        ));
                    }
                    let _ = tx.send(BackendEvent::OmniSearchLoaded {
                        hits,
                        uncached_consoles: uncached,
                    });
                }
                BackendCmd::StartDownloads { items } => {
                    self.handle_start_downloads(items, tx).await;
                }
                BackendCmd::SetPaused(paused) => {
                    self.pause_flag.store(paused, Ordering::Relaxed);
                    let _ = tx.send(BackendEvent::Toast {
                        message: if paused {
                            "Downloads paused".to_string()
                        } else {
                            "Downloads resumed".to_string()
                        },
                        kind: ToastKind::Info,
                    });
                }
                BackendCmd::CancelDownloads => {
                    self.pause_flag.store(false, Ordering::Relaxed);
                    if let Some(tok) = self.active_stop.lock().await.as_ref() {
                        tok.cancel();
                    }
                    let _ = tx.send(BackendEvent::Toast {
                        message: "Cancelling active transfers...".to_string(),
                        kind: ToastKind::Warning,
                    });
                }
                BackendCmd::LoadBios { console } => {
                    let cfg = self.config.read().await.clone();
                    let target_dir = cfg.bios_root.join(&console);
                    let source = BiosSource::new();
                    match source.list_files(&console).await {
                        Ok(catalog) => {
                            let entries = catalog
                                .files
                                .into_iter()
                                .map(|f| {
                                    let installed = target_dir.join(&f.filename).is_file();
                                    BiosEntryView {
                                        description: format!("Source: {}", f.source),
                                        filename: f.filename,
                                        required: true,
                                        installed,
                                        size_bytes: f.size,
                                    }
                                })
                                .collect();
                            let _ = tx.send(BackendEvent::BiosLoaded { console, entries });
                        }
                        Err(err) => {
                            // Still show locally installed files if offline/unavailable.
                            let mut entries = Vec::new();
                            if let Ok(rd) = fs::read_dir(&target_dir) {
                                for item in rd.flatten() {
                                    let path = item.path();
                                    if path.is_file()
                                        && let Some(name) =
                                            path.file_name().and_then(|s| s.to_str())
                                    {
                                        let size = path.metadata().ok().map(|m| m.len());
                                        entries.push(BiosEntryView {
                                            filename: name.to_string(),
                                            description: "Local BIOS file".to_string(),
                                            required: false,
                                            installed: true,
                                            size_bytes: size,
                                        });
                                    }
                                }
                            }
                            let _ = tx.send(BackendEvent::BiosLoaded { console, entries });
                            let _ = tx.send(BackendEvent::Toast {
                                message: format!("BIOS lookup: {}", err.message),
                                kind: ToastKind::Warning,
                            });
                        }
                    }
                }
                BackendCmd::DownloadBios { console, filenames } => {
                    let cfg = self.config.read().await.clone();
                    let target_dir = cfg.bios_root.join(&console);
                    let source = BiosSource::new();
                    match source.list_files(&console).await {
                        Ok(catalog) => {
                            let wanted: std::collections::HashSet<&str> =
                                filenames.iter().map(String::as_str).collect();
                            for bios_file in catalog.files {
                                if !wanted.is_empty()
                                    && !wanted.contains(bios_file.filename.as_str())
                                {
                                    continue;
                                }
                                let tx_prog = tx.clone();
                                let c_name = console.clone();
                                let f_name = bios_file.filename.clone();
                                let cb: retrofetch_sources::types::ProgressCallback =
                                    Arc::new(move |done, total| {
                                        let _ = tx_prog.send(BackendEvent::BiosProgress {
                                            console: c_name.clone(),
                                            filename: f_name.clone(),
                                            bytes_done: done,
                                            bytes_total: (total > 0).then_some(total),
                                            done: false,
                                            error: None,
                                        });
                                    });
                                match source
                                    .download_file(&bios_file, &target_dir, Some(cb))
                                    .await
                                {
                                    Ok(_) => {
                                        let _ = tx.send(BackendEvent::BiosProgress {
                                            console: console.clone(),
                                            filename: bios_file.filename,
                                            bytes_done: bios_file.size.unwrap_or(0),
                                            bytes_total: bios_file.size,
                                            done: true,
                                            error: None,
                                        });
                                    }
                                    Err(err) => {
                                        let _ = tx.send(BackendEvent::BiosProgress {
                                            console: console.clone(),
                                            filename: bios_file.filename,
                                            bytes_done: 0,
                                            bytes_total: bios_file.size,
                                            done: true,
                                            error: Some(err.message),
                                        });
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(BackendEvent::Error {
                                context: "BIOS Download".to_string(),
                                message: err.message,
                            });
                        }
                    }
                }
                BackendCmd::LoadHistory => {
                    let cfg = self.config.read().await.clone();
                    let consoles = Arc::clone(&self.consoles);
                    let rows = tokio::task::spawn_blocking(move || {
                        let mut out = Vec::new();
                        for entry in &consoles.consoles {
                            if !is_supported_class(&entry.class) {
                                continue;
                            }
                            let state = load_state(&entry.shortname, &cfg.roms_root);
                            let last_run = state.last_run.clone().unwrap_or_default();
                            for g in state.games {
                                let ts = g
                                    .attempts
                                    .last()
                                    .map(|a| a.ts.clone())
                                    .unwrap_or_else(|| last_run.clone());
                                out.push(HistoryRow {
                                    console: entry.shortname.clone(),
                                    title: g.title.clone(),
                                    status: Self::map_game_status(&g),
                                    source: g.source.unwrap_or_else(|| "-".to_string()),
                                    filename: g.filename.unwrap_or_else(|| "-".to_string()),
                                    size_bytes: g.size_bytes,
                                    sha1: g.sha1,
                                    timestamp: ts,
                                });
                            }
                        }
                        out
                    })
                    .await
                    .unwrap_or_default();
                    let _ = tx.send(BackendEvent::HistoryLoaded { rows });
                }
                BackendCmd::VerifyConsole { console } => {
                    let cfg = self.config.read().await.clone();
                    let consoles = Arc::clone(&self.consoles);
                    let c_name = console.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        verify_console_sync(&c_name, &consoles, &cfg)
                    })
                    .await;
                    match res {
                        Ok(Ok((verified, mismatched))) => {
                            let _ = tx.send(BackendEvent::VerifyFinished {
                                console,
                                verified,
                                unverified: mismatched,
                                failed: 0,
                            });
                        }
                        Ok(Err(msg)) => {
                            let _ = tx.send(BackendEvent::Error {
                                context: "Verify".to_string(),
                                message: msg,
                            });
                        }
                        Err(err) => {
                            let _ = tx.send(BackendEvent::Error {
                                context: "Verify".to_string(),
                                message: format!("verify worker failed: {err}"),
                            });
                        }
                    }
                }
                BackendCmd::LoadCoverage => {
                    let cfg = self.config.read().await.clone();
                    let consoles = Arc::clone(&self.consoles);
                    let snapshot = tokio::task::spawn_blocking(move || {
                        let cov = compute_coverage_from_consoles(&consoles, &cfg.roms_root);
                        let display_map: HashMap<&str, &str> = consoles
                            .consoles
                            .iter()
                            .map(|c| {
                                (
                                    c.shortname.as_str(),
                                    if c.display_name.is_empty() {
                                        c.shortname.as_str()
                                    } else {
                                        c.display_name.as_str()
                                    },
                                )
                            })
                            .collect();
                        CoverageSnapshot {
                            rows: cov
                                .by_console
                                .into_iter()
                                .map(|c| {
                                    let display_name = display_map
                                        .get(c.shortname.as_str())
                                        .copied()
                                        .unwrap_or(c.shortname.as_str())
                                        .to_string();
                                    CoverageRowView {
                                        shortname: c.shortname,
                                        display_name,
                                        class: c.class,
                                        target: c.target,
                                        acquired: c.acquired,
                                        unverified: c.unverified,
                                        failed: c.failed,
                                        pending: c.pending,
                                        cancelled: c.cancelled,
                                        status: c.status,
                                    }
                                })
                                .collect(),
                            failed_games: cov
                                .failed_games
                                .into_iter()
                                .map(|(console, title, reason)| CoverageFailedGame {
                                    console,
                                    title,
                                    reason,
                                })
                                .collect(),
                            timestamp: cov.timestamp,
                        }
                    })
                    .await;
                    if let Ok(snap) = snapshot {
                        let _ = tx.send(BackendEvent::CoverageLoaded(snap));
                    }
                }
                BackendCmd::ExportCoverageMarkdown => {
                    let cfg = self.config.read().await.clone();
                    let consoles = Arc::clone(&self.consoles);
                    let out_path = PathBuf::from("coverage.md");
                    let res = tokio::task::spawn_blocking(move || {
                        let cov = compute_coverage_from_consoles(&consoles, &cfg.roms_root);
                        write_coverage_markdown(&cov, &out_path)
                    })
                    .await;
                    match res {
                        Ok(Ok(path)) => {
                            let _ = tx.send(BackendEvent::CoverageExported {
                                format: "markdown".to_string(),
                                path: path.display().to_string(),
                            });
                        }
                        Ok(Err(err)) => {
                            let _ = tx.send(BackendEvent::Error {
                                context: "Export Markdown".to_string(),
                                message: err.to_string(),
                            });
                        }
                        Err(err) => {
                            let _ = tx.send(BackendEvent::Error {
                                context: "Export Markdown".to_string(),
                                message: err.to_string(),
                            });
                        }
                    }
                }
                BackendCmd::ExportCoverageJson => {
                    let cfg = self.config.read().await.clone();
                    let consoles = Arc::clone(&self.consoles);
                    let out_path = PathBuf::from("coverage.json");
                    let res = tokio::task::spawn_blocking(move || {
                        let cov = compute_coverage_from_consoles(&consoles, &cfg.roms_root);
                        write_coverage_json(&cov, Some(&out_path)).map(|_| out_path)
                    })
                    .await;
                    match res {
                        Ok(Ok(path)) => {
                            let _ = tx.send(BackendEvent::CoverageExported {
                                format: "json".to_string(),
                                path: path.display().to_string(),
                            });
                        }
                        Ok(Err(err)) => {
                            let _ = tx.send(BackendEvent::Error {
                                context: "Export JSON".to_string(),
                                message: err.to_string(),
                            });
                        }
                        Err(err) => {
                            let _ = tx.send(BackendEvent::Error {
                                context: "Export JSON".to_string(),
                                message: err.to_string(),
                            });
                        }
                    }
                }
                BackendCmd::SaveSettings(values) => {
                    let mut candidate = self.config.read().await.clone();
                    Self::apply_settings_to_config(&mut candidate, &values);
                    if let Err(err) = candidate.validate(&self.config_path) {
                        let _ = tx.send(BackendEvent::Error {
                            context: "Settings".to_string(),
                            message: err.to_string(),
                        });
                        return;
                    }
                    let patch = Self::settings_patch(&values);
                    if let Err(err) = save_config_patch(&self.config_path, &patch) {
                        let _ = tx.send(BackendEvent::Error {
                            context: "Settings".to_string(),
                            message: err.to_string(),
                        });
                        return;
                    }
                    *self.config.write().await = candidate;
                    let _ = tx.send(BackendEvent::SettingsSaved(values));
                }
                BackendCmd::CompleteSetup(values) => {
                    let mut candidate = self.config.read().await.clone();
                    Self::apply_settings_to_config(&mut candidate, &values);
                    if let Err(err) = candidate.validate(&self.config_path) {
                        let _ = tx.send(BackendEvent::Error {
                            context: "Setup".to_string(),
                            message: err.to_string(),
                        });
                        return;
                    }
                    if let Some(parent) = self.config_path.parent() {
                        let _ = fs::create_dir_all(parent);
                        let _ = bootstrap_dats(&parent.join("dats"));
                    }
                    if !self.config_path.exists() {
                        let _ = retrofetch_core::fs_util::atomic_write_text(
                            &self.config_path,
                            BUNDLED_CONFIG_EXAMPLE,
                            true,
                        );
                    }
                    let patch = Self::settings_patch(&values);
                    if let Err(err) = save_config_patch(&self.config_path, &patch) {
                        let _ = tx.send(BackendEvent::Error {
                            context: "Setup".to_string(),
                            message: err.to_string(),
                        });
                        return;
                    }
                    let _ = fs::create_dir_all(&values.roms_root);
                    let _ = fs::create_dir_all(&values.bios_root);
                    let _ = fs::create_dir_all(&values.cache_dir);

                    *self.config.write().await = candidate;
                    self.first_run.store(false, Ordering::Relaxed);
                    let _ = tx.send(BackendEvent::SetupCompleted(values));
                    self.handle_load_initial(tx).await;
                }
                BackendCmd::ApplyTorrentSetup(choice) => match choice {
                    TorrentSetupChoice::AutoInstall => {
                        let explicit_qb = self.config.read().await.qbittorrent_path.clone();
                        let cb = make_tui_install_progress(tx.clone(), "qbittorrent");
                        match auto_install_qbittorrent(explicit_qb.as_deref(), Some(cb)).await {
                            Ok(path) => {
                                self.allow_torrent_runtime.store(true, Ordering::Relaxed);
                                let _ = tx.send(BackendEvent::DependencyInstallFinished {
                                    target: "qbittorrent".to_string(),
                                    success: true,
                                    message: format!(
                                        "qBittorrent 5.2.3 installed & ready ({})",
                                        path.display()
                                    ),
                                });
                            }
                            Err(err) => {
                                let _ = tx.send(BackendEvent::DependencyInstallFinished {
                                    target: "qbittorrent".to_string(),
                                    success: false,
                                    message: err.message,
                                });
                            }
                        }
                    }
                    TorrentSetupChoice::ContinueHttpOnly => {
                        self.allow_torrent_runtime.store(false, Ordering::Relaxed);
                        let _ = tx.send(BackendEvent::Toast {
                            message: "Using HTTP-only sources for this session".to_string(),
                            kind: ToastKind::Info,
                        });
                    }
                    TorrentSetupChoice::UseExistingLoopback(url) => {
                        match validate_loopback_url(&url) {
                            Ok(clean_url) => {
                                let mut patch = IndexMap::new();
                                patch.insert(
                                    "torrent_mode".to_string(),
                                    serde_json::json!("existing"),
                                );
                                patch.insert(
                                    "qbittorrent_url".to_string(),
                                    serde_json::json!(clean_url),
                                );
                                if let Err(err) = save_config_patch(&self.config_path, &patch) {
                                    let _ = tx.send(BackendEvent::Error {
                                        context: "Torrent Setup".to_string(),
                                        message: err.to_string(),
                                    });
                                    return;
                                }
                                let mut cfg = self.config.write().await;
                                cfg.torrent_mode = TorrentMode::Existing;
                                cfg.qbittorrent_url = clean_url.clone();
                                let _ = tx.send(BackendEvent::Toast {
                                    message: format!("Using existing qBittorrent at {clean_url}"),
                                    kind: ToastKind::Success,
                                });
                            }
                            Err(err) => {
                                let _ = tx.send(BackendEvent::Error {
                                    context: "Torrent Setup".to_string(),
                                    message: err.to_string(),
                                });
                            }
                        }
                    }
                    TorrentSetupChoice::DisableTorrent => {
                        let mut patch = IndexMap::new();
                        patch.insert("torrent_mode".to_string(), serde_json::json!("disabled"));
                        if let Err(err) = save_config_patch(&self.config_path, &patch) {
                            let _ = tx.send(BackendEvent::Error {
                                context: "Torrent Setup".to_string(),
                                message: err.to_string(),
                            });
                            return;
                        }
                        self.config.write().await.torrent_mode = TorrentMode::Disabled;
                        let _ = tx.send(BackendEvent::Toast {
                            message: "Torrent downloads disabled in config.yml".to_string(),
                            kind: ToastKind::Success,
                        });
                    }
                },
                BackendCmd::CheckDependencies => {
                    let explicit_qb = self.config.read().await.qbittorrent_path.clone();
                    let report = tokio::task::spawn_blocking(move || {
                        inspect_dependencies(explicit_qb.as_deref())
                    })
                    .await;
                    if let Ok(rep) = report {
                        let _ = tx.send(BackendEvent::DependenciesLoaded {
                            platform: rep.platform,
                            dependencies: rep
                                .dependencies
                                .into_iter()
                                .map(|d| DependencyItemView {
                                    id: d.id.as_str().to_string(),
                                    name: d.name,
                                    feature: d.feature,
                                    installed: d.installed,
                                    auto_installable: d.auto_installable,
                                    detail: d.detail,
                                })
                                .collect(),
                            capabilities: rep
                                .capabilities
                                .into_iter()
                                .map(|c| CapabilityItemView {
                                    name: c.name,
                                    available: c.available,
                                    detail: c.detail,
                                })
                                .collect(),
                        });
                    }
                }
                BackendCmd::InstallDependency { id } => {
                    let explicit_qb = self.config.read().await.qbittorrent_path.clone();
                    match id {
                        Some(raw_id) => match DependencyId::parse(&raw_id) {
                            Some(dep_id) => {
                                let cb = make_tui_install_progress(tx.clone(), dep_id.as_str());
                                match auto_install_dependency(
                                    dep_id,
                                    explicit_qb.as_deref(),
                                    Some(cb),
                                )
                                .await
                                {
                                    Ok(path) => {
                                        if dep_id == DependencyId::Qbittorrent {
                                            self.allow_torrent_runtime
                                                .store(true, Ordering::Relaxed);
                                        }
                                        let _ = tx.send(BackendEvent::DependencyInstallFinished {
                                            target: dep_id.as_str().to_string(),
                                            success: true,
                                            message: format!(
                                                "{} ready ({})",
                                                dep_id.display_name(),
                                                path.display()
                                            ),
                                        });
                                    }
                                    Err(err) => {
                                        let _ = tx.send(BackendEvent::DependencyInstallFinished {
                                            target: dep_id.as_str().to_string(),
                                            success: false,
                                            message: err.message,
                                        });
                                    }
                                }
                            }
                            None => {
                                let _ = tx.send(BackendEvent::DependencyInstallFinished {
                                    target: raw_id.clone(),
                                    success: false,
                                    message: format!("Unknown dependency: {raw_id}"),
                                });
                            }
                        },
                        None => {
                            let cb = make_tui_install_progress(tx.clone(), "all");
                            let outcomes =
                                auto_install_all_missing(explicit_qb.as_deref(), Some(cb)).await;
                            if outcomes.is_empty() {
                                let _ = tx.send(BackendEvent::DependencyInstallFinished {
                                    target: "all".to_string(),
                                    success: true,
                                    message: "All dependencies are already installed".to_string(),
                                });
                            } else {
                                let mut installed_names = Vec::new();
                                let mut errors = Vec::new();
                                for (dep_id, res) in outcomes {
                                    match res {
                                        Ok(_) => {
                                            if dep_id == DependencyId::Qbittorrent {
                                                self.allow_torrent_runtime
                                                    .store(true, Ordering::Relaxed);
                                            }
                                            installed_names.push(dep_id.display_name());
                                        }
                                        Err(err) => {
                                            errors.push(format!(
                                                "{}: {}",
                                                dep_id.display_name(),
                                                err.message
                                            ));
                                        }
                                    }
                                }
                                if errors.is_empty() {
                                    let _ = tx.send(BackendEvent::DependencyInstallFinished {
                                        target: "all".to_string(),
                                        success: true,
                                        message: format!(
                                            "Installed: {}",
                                            installed_names.join(", ")
                                        ),
                                    });
                                } else {
                                    let _ = tx.send(BackendEvent::DependencyInstallFinished {
                                        target: "all".to_string(),
                                        success: false,
                                        message: errors.join("; "),
                                    });
                                }
                            }
                        }
                    }
                }
                BackendCmd::Shutdown => {
                    if let Some(tok) = self.active_stop.lock().await.as_ref() {
                        tok.cancel();
                    }
                    if let Some(tok) = self.sync_stop.lock().await.as_ref() {
                        tok.cancel();
                    }
                }
            }
        })
    }
}

fn make_tui_install_progress(
    tx: UnboundedSender<BackendEvent>,
    target: &str,
) -> InstallProgressCallback {
    let target = target.to_string();
    let last_emit = std::sync::Mutex::new((String::new(), std::time::Instant::now()));
    Arc::new(
        move |stage: &str, bytes_done: u64, bytes_total: Option<u64>| {
            let should_emit = {
                let mut guard = last_emit.lock().unwrap_or_else(|e| e.into_inner());
                let stage_changed = guard.0 != stage;
                let elapsed = guard.1.elapsed() >= std::time::Duration::from_millis(80);
                let completed = bytes_total.is_some_and(|t| bytes_done >= t);
                if stage_changed || elapsed || completed || bytes_done == 0 {
                    guard.0.clear();
                    guard.0.push_str(stage);
                    guard.1 = std::time::Instant::now();
                    true
                } else {
                    false
                }
            };
            if should_emit {
                let _ = tx.send(BackendEvent::DependencyInstallProgress {
                    target: target.clone(),
                    stage: stage.to_string(),
                    bytes_done,
                    bytes_total,
                });
            }
        },
    )
}

/// Parallelized per-console local ROM verification shared by CLI `verify` and TUI `VerifyConsole`.
pub fn verify_console_sync(
    shortname: &str,
    consoles: &ConsolesFile,
    config: &Config,
) -> Result<(usize, usize), String> {
    let target_dir = config.roms_root.join(shortname);
    if !target_dir.exists() {
        return Ok((0, 0));
    }
    let dats_dir = resolve_data_path("dats").ok();
    let Some(dat_loc) = find_dat_or_embedded(shortname, consoles, dats_dir.as_deref()) else {
        return Err(format!("{shortname}: no DAT available, skipping verify"));
    };
    let dat_index = match dat_loc {
        DatLocation::File(path) => load_dat_index(&path).map_err(|e| e.to_string())?,
        DatLocation::Embedded { bytes, .. } => {
            Arc::new(load_dat_index_from_bytes(bytes).map_err(|e| e.to_string())?)
        }
    };

    let mut state = load_state(shortname, &config.roms_root);
    let existing_by_filename: HashMap<String, GameEntry> = state
        .games
        .iter()
        .filter_map(|g| g.filename.as_ref().map(|f| (f.clone(), g.clone())))
        .collect();

    let mut files: Vec<PathBuf> = fs::read_dir(&target_dir)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    files.sort();

    // Filter candidate files first, then hash/verify in parallel across CPU cores via rayon.
    struct WorkItem<'a> {
        path: PathBuf,
        file_name: String,
        file_size: u64,
        is_zip: bool,
        rom: &'a retrofetch_core::dat::RomEntry,
    }

    let mut work = Vec::new();
    for path in files {
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()).map(str::to_owned) else {
            continue;
        };
        if file_name.starts_with('.') {
            continue;
        }
        let Ok(sym_meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if sym_meta.file_type().is_symlink() || !sym_meta.file_type().is_file() {
            continue;
        }
        let is_zip = Path::new(&file_name)
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"));
        let mut rom = dat_index.roms_by_name.get(&file_name);
        if rom.is_none()
            && is_zip
            && let Some(stem) = Path::new(&file_name).file_stem().and_then(|s| s.to_str())
        {
            rom = dat_index.roms_by_stem.get(stem);
        }
        let Some(rom) = rom else {
            continue;
        };
        if rom.sha1.is_none() && rom.crc32.is_none() && rom.md5.is_none() {
            continue;
        }
        let Ok(file_size) = fs::metadata(&path).map(|m| m.len()) else {
            continue;
        };
        work.push(WorkItem {
            path,
            file_name,
            file_size,
            is_zip,
            rom,
        });
    }

    struct VerifyOutcome {
        file_name: String,
        file_size: u64,
        rom_name: String,
        rom_sha1: Option<String>,
        rom_crc32: Option<String>,
        result: Option<VerifyResult>,
    }

    let outcomes: Vec<VerifyOutcome> = work
        .par_iter()
        .map(|item| {
            let result = if item.is_zip && item.file_name != item.rom.name {
                verify_zip_member(&item.path, item.rom).2
            } else {
                Some(verify_file(&item.path, item.rom, None))
            };
            VerifyOutcome {
                file_name: item.file_name.clone(),
                file_size: item.file_size,
                rom_name: item.rom.name.clone(),
                rom_sha1: item.rom.sha1.clone(),
                rom_crc32: item.rom.crc32.clone(),
                result,
            }
        })
        .collect();

    let mut verified = 0usize;
    let mut mismatched = 0usize;
    for outcome in outcomes {
        let Some(result) = outcome.result else {
            continue;
        };
        let existing = existing_by_filename.get(&outcome.file_name);
        let mut entry = existing
            .cloned()
            .unwrap_or_else(|| GameEntry::new(outcome.rom_name));
        entry.filename = Some(outcome.file_name);
        entry.size_bytes = Some(outcome.file_size);
        entry.phase = Some(TransferPhase::Terminal);
        entry.outcome = Some(TerminalOutcome::Acquired);
        if result.matched {
            verified += 1;
            entry.status = GameStatus::Acquired;
            entry.sha1 = (!result.computed_sha1.is_empty())
                .then_some(result.computed_sha1)
                .or(outcome.rom_sha1);
            entry.crc32 = (!result.computed_crc32.is_empty())
                .then_some(result.computed_crc32)
                .or(outcome.rom_crc32);
            entry.verification = Some(VerificationStatus::Verified);
        } else {
            mismatched += 1;
            entry.status = GameStatus::Unverified;
            entry.verification = Some(VerificationStatus::Unverified);
        }
        update_game(&mut state, entry);
    }

    save_state(&mut state, &config.roms_root).map_err(|e| e.to_string())?;
    Ok((verified, mismatched))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn launch_revalidation_respects_ten_minute_cooldown() {
        let now = Utc::now();
        assert!(!needs_launch_revalidation(now, now));
        assert!(!needs_launch_revalidation(now - Duration::minutes(9), now));
        assert!(!needs_launch_revalidation(
            now - Duration::seconds(599),
            now
        ));
        assert!(needs_launch_revalidation(now - Duration::seconds(600), now));
        assert!(needs_launch_revalidation(now - Duration::hours(2), now));
    }
}
