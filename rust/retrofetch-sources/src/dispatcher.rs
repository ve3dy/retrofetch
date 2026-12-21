//! Ordered source fallback dispatcher and deferred torrent handoff.
//!
//! Direct async Rust port of `retrofetch/dispatcher.py`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex as StdMutex};

use sha1::{Digest, Sha1};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use retrofetch_core::config::ConsoleEntry;
use retrofetch_core::dat::DatGameEntry;
use retrofetch_core::events::{DownloadEvent, EventBus};
use retrofetch_core::state::State;

use crate::adapters::telegram_switch::SharedTelegramFeed;
use crate::downloader::{DownloadOptions, DownloadResult, download_game, skip_if_acquired};
use crate::http::{HttpClient, SourceHealthRegistry};
use crate::registry::{SourceBuildOptions, instantiate_download_source, is_torrent_source};
use crate::torrent::{PreparedTorrent, TorrentCoordinator, TorrentTransferSource};
use crate::transfer::{TransferContext, with_transfer_context};
use crate::types::{DownloadCandidate, DownloadSource, SourceAdapter, SourceError, Transport};

/// Deterministic item identity matching Python's `sha1(f"{console}\0{title}")`.
pub fn item_id_for(console: &str, title: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(console.as_bytes());
    hasher.update(b"\0");
    hasher.update(title.as_bytes());
    hex::encode(hasher.finalize())
}

/// Deferred torrent candidate returned by [`SourceDispatcher::dispatch_until_torrent`]
/// so the orchestrator can batch items sharing one torrent collection before resuming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferredTorrentAttempt {
    pub source_index: usize,
    pub source_name: String,
    pub candidate: DownloadCandidate,
    pub attempts_summary: Vec<String>,
    pub item_id: String,
}

/// Outcome of [`SourceDispatcher::dispatch_until_torrent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchOutcome {
    Finished(DownloadResult),
    DeferredTorrent(DeferredTorrentAttempt),
}

/// Ordered provider fallback dispatcher for a single console.
pub struct SourceDispatcher {
    pub console_entry: ConsoleEntry,
    pub source_names: Vec<String>,
    pub allow_torrent: bool,
    pub torrent_coordinator: Option<Arc<TorrentCoordinator>>,
    pub stop_token: Option<CancellationToken>,
    pub pause_flag: Option<Arc<AtomicBool>>,
    pub http_client: Option<HttpClient>,
    pub shared_telegram_feed: Option<SharedTelegramFeed>,
    pub exclude_keywords: Vec<String>,
    pub max_game_size_gb: Option<f64>,
    health: Arc<SourceHealthRegistry>,
    instances: AsyncMutex<HashMap<String, Arc<dyn SourceAdapter>>>,
    custom_sources: HashMap<String, Arc<dyn SourceAdapter>>,
}

impl SourceDispatcher {
    /// Construct a new dispatcher for `console_entry` using `source_names` in fallback order.
    pub fn new(
        console_entry: ConsoleEntry,
        source_names: Vec<String>,
        allow_torrent: bool,
    ) -> Self {
        Self {
            console_entry,
            source_names,
            allow_torrent,
            torrent_coordinator: None,
            stop_token: None,
            pause_flag: None,
            http_client: None,
            shared_telegram_feed: None,
            exclude_keywords: Vec::new(),
            max_game_size_gb: None,
            health: Arc::new(SourceHealthRegistry::new()),
            instances: AsyncMutex::new(HashMap::new()),
            custom_sources: HashMap::new(),
        }
    }

    pub fn with_torrent_coordinator(
        mut self,
        torrent_coordinator: Option<Arc<TorrentCoordinator>>,
    ) -> Self {
        self.torrent_coordinator = torrent_coordinator;
        self
    }

    pub fn with_stop_token(mut self, stop_token: Option<CancellationToken>) -> Self {
        self.stop_token = stop_token;
        self
    }

    pub fn with_pause_flag(mut self, pause_flag: Option<Arc<AtomicBool>>) -> Self {
        self.pause_flag = pause_flag;
        self
    }

    pub fn with_http_client(mut self, http_client: Option<HttpClient>) -> Self {
        self.http_client = http_client;
        self
    }

    pub fn with_shared_telegram_feed(
        mut self,
        shared_telegram_feed: Option<SharedTelegramFeed>,
    ) -> Self {
        self.shared_telegram_feed = shared_telegram_feed;
        self
    }

    pub fn with_exclude_keywords(mut self, exclude_keywords: Vec<String>) -> Self {
        self.exclude_keywords = exclude_keywords;
        self
    }

    pub fn with_max_game_size_gb(mut self, max_game_size_gb: Option<f64>) -> Self {
        self.max_game_size_gb = max_game_size_gb;
        self
    }

    pub fn with_health_registry(mut self, health: Arc<SourceHealthRegistry>) -> Self {
        self.health = health;
        self
    }

    /// Register a custom [`SourceAdapter`] override by name (useful for unit tests).
    pub fn with_custom_source(
        mut self,
        name: impl Into<String>,
        source: Arc<dyn SourceAdapter>,
    ) -> Self {
        self.custom_sources.insert(name.into(), source);
        self
    }

    fn build_transfer_context(
        &self,
        game_title: &str,
        item_id: &str,
        event_bus: Option<&EventBus>,
    ) -> TransferContext {
        let mut ctx = TransferContext::new();
        ctx.stop_token = self.stop_token.clone();
        ctx.pause_flag = self.pause_flag.clone();
        ctx.event_bus = event_bus.cloned();
        ctx.event_game = Some(game_title.to_string());
        ctx.item_id = Some(item_id.to_string());
        ctx
    }

    async fn get_source(&self, source_name: &str) -> Option<Arc<dyn SourceAdapter>> {
        if let Some(custom) = self.custom_sources.get(source_name) {
            return Some(Arc::clone(custom));
        }

        let mut guard = self.instances.lock().await;
        if let Some(existing) = guard.get(source_name) {
            return Some(Arc::clone(existing));
        }

        let opts = SourceBuildOptions {
            allow_torrent: self.allow_torrent,
            http_client: self.http_client.clone(),
            shared_telegram_feed: self.shared_telegram_feed.clone(),
            exclude_keywords: self.exclude_keywords.clone(),
        };
        let instance = instantiate_download_source(source_name, &self.console_entry, &opts);
        match instance {
            Some(src) => {
                guard.insert(source_name.to_string(), Arc::clone(&src));
                Some(src)
            }
            None => {
                warn!(source = %source_name, "unknown or non-download source; skipping");
                None
            }
        }
    }

    fn is_terminal_status(status: &str) -> bool {
        matches!(status, "acquired" | "skipped" | "unverified" | "cancelled")
    }

    /// Try configured sources in order until one reaches a terminal result or all fail.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_download(
        &self,
        game_title: &str,
        game: Option<&DatGameEntry>,
        target_dir: &Path,
        region_priority: &[String],
        state: &Arc<StdMutex<State>>,
        console: &str,
        event_bus: Option<&EventBus>,
        extract_archives: bool,
        verification_available: bool,
    ) -> DownloadResult {
        match self
            .dispatch_internal(
                game_title,
                game,
                target_dir,
                region_priority,
                state,
                console,
                event_bus,
                extract_archives,
                verification_available,
                false,
                0,
                Vec::new(),
                true,
            )
            .await
        {
            DispatchOutcome::Finished(result) => result,
            DispatchOutcome::DeferredTorrent(_) => unreachable!(
                "dispatch_internal with defer_torrent=false must never defer a torrent"
            ),
        }
    }

    /// Try configured sources in order, returning [`DispatchOutcome::DeferredTorrent`]
    /// when a torrent candidate is resolved so the caller can batch-transfer it.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_until_torrent(
        &self,
        game_title: &str,
        game: Option<&DatGameEntry>,
        target_dir: &Path,
        region_priority: &[String],
        state: &Arc<StdMutex<State>>,
        console: &str,
        event_bus: Option<&EventBus>,
        extract_archives: bool,
        verification_available: bool,
    ) -> DispatchOutcome {
        self.dispatch_internal(
            game_title,
            game,
            target_dir,
            region_priority,
            state,
            console,
            event_bus,
            extract_archives,
            verification_available,
            true,
            0,
            Vec::new(),
            true,
        )
        .await
    }

    /// Resume a previously deferred torrent attempt with its batch transfer outcome.
    ///
    /// If the torrent transfer or finalization fails (non-terminal), continues fallback
    /// with subsequent configured providers starting at `deferred.source_index + 1`.
    #[allow(clippy::too_many_arguments)]
    pub async fn resume_download(
        &self,
        deferred: &DeferredTorrentAttempt,
        prepared: Option<PreparedTorrent>,
        transfer_error: Option<SourceError>,
        game_title: &str,
        game: Option<&DatGameEntry>,
        target_dir: &Path,
        region_priority: &[String],
        state: &Arc<StdMutex<State>>,
        console: &str,
        event_bus: Option<&EventBus>,
        extract_archives: bool,
        verification_available: bool,
    ) -> DownloadResult {
        let mut attempts = deferred.attempts_summary.clone();

        if let Some(coordinator) = &self.torrent_coordinator {
            let mut source = TorrentTransferSource::new(
                Arc::clone(coordinator),
                &deferred.source_name,
                game_title,
                &deferred.item_id,
                Arc::clone(state),
            );
            if let Some(prep) = prepared {
                source = source.with_prepared(prep);
            } else if let Some(err) = transfer_error {
                source = source.with_transfer_error(err);
            }
            if let Some(bus) = event_bus {
                source = source.with_event_bus(bus.clone());
            }

            let dl_opts = DownloadOptions::new(target_dir, console, state)
                .with_region_priority(region_priority)
                .with_game_dat(game)
                .with_verification_available(verification_available)
                .with_extract_archives(extract_archives)
                .with_max_game_size_gb(self.max_game_size_gb)
                .with_event_bus(event_bus)
                .with_stop_token(self.stop_token.as_ref())
                .with_pause_flag(self.pause_flag.as_ref())
                .with_item_id(Some(deferred.item_id.clone()));

            let ctx = self.build_transfer_context(game_title, &deferred.item_id, event_bus);
            let mut result = with_transfer_context(ctx, async {
                download_game(&source, &deferred.candidate, game_title, &dl_opts).await
            })
            .await;

            if Self::is_terminal_status(&result.status) {
                attempts.push(format!("{}:{}", deferred.source_name, result.status));
                result.reason = Some(attempts.join(";"));
                return result;
            }
            let detail = result.reason.as_deref().unwrap_or(result.status.as_str());
            attempts.push(format!("{}:{detail}", deferred.source_name));
        } else {
            let detail = transfer_error
                .as_ref()
                .map(|e| e.message.as_str())
                .unwrap_or("torrent coordinator is unavailable");
            attempts.push(format!("{}:{detail}", deferred.source_name));
        }

        match self
            .dispatch_internal(
                game_title,
                game,
                target_dir,
                region_priority,
                state,
                console,
                event_bus,
                extract_archives,
                verification_available,
                false,
                deferred.source_index + 1,
                attempts,
                false,
            )
            .await
        {
            DispatchOutcome::Finished(result) => result,
            DispatchOutcome::DeferredTorrent(_) => unreachable!(
                "dispatch_internal with defer_torrent=false must never defer a torrent"
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_internal(
        &self,
        game_title: &str,
        game: Option<&DatGameEntry>,
        target_dir: &Path,
        region_priority: &[String],
        state: &Arc<StdMutex<State>>,
        console: &str,
        event_bus: Option<&EventBus>,
        extract_archives: bool,
        verification_available: bool,
        defer_torrent: bool,
        start_index: usize,
        mut attempts: Vec<String>,
        check_acquired: bool,
    ) -> DispatchOutcome {
        let item_id = item_id_for(console, game_title);

        if check_acquired {
            let skipped = {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                skip_if_acquired(
                    &guard,
                    game_title,
                    target_dir,
                    game,
                    event_bus,
                    Some(&item_id),
                )
            };
            if let Some(result) = skipped {
                return DispatchOutcome::Finished(result);
            }
        }

        let mut published_dead_sources: HashSet<String> = HashSet::new();
        let ctx = self.build_transfer_context(game_title, &item_id, event_bus);

        with_transfer_context(ctx, async {
            for source_index in start_index..self.source_names.len() {
                if self
                    .stop_token
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
                {
                    if let Some(bus) = event_bus {
                        bus.emit(DownloadEvent::GameCancelled {
                            game: game_title.to_string(),
                            reason: Some("download cancelled".to_string()),
                            item_id: Some(item_id.clone()),
                        });
                    }
                    return DispatchOutcome::Finished(DownloadResult {
                        status: "cancelled".to_string(),
                        filename: None,
                        source: None,
                        reason: Some("download cancelled".to_string()),
                    });
                }

                let source_name = &self.source_names[source_index];
                if let Some(bus) = event_bus {
                    bus.emit(DownloadEvent::GameStart {
                        game: game_title.to_string(),
                        source: source_name.clone(),
                        console: console.to_string(),
                        item_id: Some(item_id.clone()),
                    });
                }

                if !self.allow_torrent && is_torrent_source(source_name) {
                    attempts.push(format!("{source_name}:skipped_no_torrent"));
                    continue;
                }

                if self.health.is_dead(source_name) {
                    attempts.push(format!("{source_name}:dead"));
                    if published_dead_sources.insert(source_name.clone())
                        && let Some(bus) = event_bus
                    {
                        bus.emit(DownloadEvent::SourceDead {
                            source: source_name.clone(),
                            reason: "marked dead for session".to_string(),
                        });
                    }
                    continue;
                }

                let Some(source) = self.get_source(source_name).await else {
                    attempts.push(format!("{source_name}:unsupported"));
                    continue;
                };

                let candidate = match source.find_url_for_game(game_title, region_priority).await {
                    Ok(Some(cand)) => cand,
                    Ok(None) => {
                        attempts.push(format!("{source_name}:no_match"));
                        continue;
                    }
                    Err(err) if err.cancelled => {
                        if let Some(bus) = event_bus {
                            bus.emit(DownloadEvent::GameCancelled {
                                game: game_title.to_string(),
                                reason: Some(err.message.clone()),
                                item_id: Some(item_id.clone()),
                            });
                        }
                        return DispatchOutcome::Finished(DownloadResult {
                            status: "cancelled".to_string(),
                            filename: None,
                            source: Some(source_name.clone()),
                            reason: Some(err.message),
                        });
                    }
                    Err(err) => {
                        if (err.cloudflare_blocked
                            || err.message.to_ascii_lowercase().contains("cloudflare"))
                            && let Some(bus) = event_bus
                        {
                            bus.emit(DownloadEvent::CloudflareBlock {
                                source: source_name.clone(),
                                status: 0,
                            });
                        }
                        info!(
                            source = %source_name,
                            game = %game_title,
                            error = %err,
                            "find_url_for_game failed"
                        );
                        attempts.push(format!("{source_name}:find_failed({err})"));
                        continue;
                    }
                };

                let is_torrent = candidate.transport == Transport::Torrent
                    || candidate.extra.get("transport").and_then(|v| v.as_str()) == Some("torrent");

                let dl_opts = DownloadOptions::new(target_dir, console, state)
                    .with_region_priority(region_priority)
                    .with_game_dat(game)
                    .with_verification_available(verification_available)
                    .with_extract_archives(extract_archives)
                    .with_max_game_size_gb(self.max_game_size_gb)
                    .with_event_bus(event_bus)
                    .with_stop_token(self.stop_token.as_ref())
                    .with_pause_flag(self.pause_flag.as_ref())
                    .with_item_id(Some(item_id.clone()));

                let mut result = if is_torrent {
                    let Some(coordinator) = &self.torrent_coordinator else {
                        attempts.push(format!("{source_name}:qBittorrent_setup_required"));
                        continue;
                    };
                    if defer_torrent {
                        return DispatchOutcome::DeferredTorrent(DeferredTorrentAttempt {
                            source_index,
                            source_name: source_name.clone(),
                            candidate,
                            attempts_summary: attempts,
                            item_id,
                        });
                    }
                    let mut torrent_source = TorrentTransferSource::new(
                        Arc::clone(coordinator),
                        source_name,
                        game_title,
                        &item_id,
                        Arc::clone(state),
                    );
                    if let Some(bus) = event_bus {
                        torrent_source = torrent_source.with_event_bus(bus.clone());
                    }
                    download_game(&torrent_source, &candidate, game_title, &dl_opts).await
                } else {
                    let dl_source: &dyn DownloadSource = source.as_ref();
                    download_game(dl_source, &candidate, game_title, &dl_opts).await
                };

                if let Some(bus) = event_bus
                    && result
                        .reason
                        .as_deref()
                        .is_some_and(|r| r.to_ascii_lowercase().contains("cloudflare"))
                {
                    bus.emit(DownloadEvent::CloudflareBlock {
                        source: source_name.clone(),
                        status: 0,
                    });
                }

                if Self::is_terminal_status(&result.status) {
                    attempts.push(format!("{source_name}:{}", result.status));
                    result.reason = Some(attempts.join(";"));
                    return DispatchOutcome::Finished(result);
                }

                let detail = result.reason.as_deref().unwrap_or(result.status.as_str());
                attempts.push(format!("{source_name}:{detail}"));
            }

            let joined = if attempts.is_empty() {
                "no sources configured".to_string()
            } else {
                attempts.join("; ")
            };
            let final_reason = format!(
                "No downloadable file found. {joined}. \
                 Use a supported lawful source or your own game dump."
            );
            if let Some(bus) = event_bus {
                bus.emit(DownloadEvent::GameFailed {
                    game: game_title.to_string(),
                    reason: final_reason.clone(),
                    item_id: Some(item_id),
                });
            }
            DispatchOutcome::Finished(DownloadResult {
                status: "failed".to_string(),
                filename: None,
                source: None,
                reason: Some(final_reason),
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use indexmap::IndexMap;
    use tempfile::TempDir;

    use retrofetch_core::config::{Config, TorrentMode};
    use retrofetch_core::dat::{RomEntry, hash_file};
    use retrofetch_core::state::{
        GameEntry, GameStatus, TerminalOutcome, TransferPhase, VerificationStatus, update_game,
    };

    use crate::types::{BoxFuture, ProgressCallback, SourceResult};

    fn test_console_entry() -> ConsoleEntry {
        ConsoleEntry {
            shortname: "snes".to_string(),
            display_name: "SNES".to_string(),
            class: "A".to_string(),
            igdb_platform_id: None,
            dat_system: None,
            minerva_path: None,
            minerva_paths: Vec::new(),
            archive_org_identifier: None,
            romsfun_slug: None,
            romsretro_slug: None,
            coolrom_slug: None,
            vimm_slug: None,
            extensions: vec![".sfc".to_string()],
            cd_based: false,
            region_alias_of: None,
            region_filter: None,
            skip_reason: None,
        }
    }

    fn test_config(roms_root: PathBuf) -> Config {
        Config {
            roms_root,
            bios_root: PathBuf::from("BIOS"),
            cache_dir: PathBuf::from(".cache"),
            log_file: PathBuf::from("retrofetch.log"),
            default_limit: 75,
            dry_run: false,
            region_priority: vec!["USA".to_string()],
            exclude_keywords: Vec::new(),
            max_game_size_gb: None,
            max_concurrent_downloads: 2,
            extract_archives: false,
            torrent_mode: TorrentMode::Managed,
            qbittorrent_path: None,
            qbittorrent_url: "http://127.0.0.1:8080".to_string(),
            source_fallback_by_class: IndexMap::new(),
            ranking_sources_by_class: IndexMap::new(),
        }
    }

    #[allow(dead_code)]
    enum MockBehavior {
        NoMatch,
        FindErr(SourceError),
        DownloadErr(SourceError),
        DownloadBytes { filename: String, payload: Vec<u8> },
        TorrentCandidate { filename: String, infohash: String },
    }

    struct MockSource {
        name: String,
        behavior: MockBehavior,
        find_calls: Arc<AtomicUsize>,
        download_calls: Arc<AtomicUsize>,
    }

    impl MockSource {
        fn new(
            name: &str,
            behavior: MockBehavior,
        ) -> (Arc<Self>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
            let find_calls = Arc::new(AtomicUsize::new(0));
            let download_calls = Arc::new(AtomicUsize::new(0));
            let src = Arc::new(Self {
                name: name.to_string(),
                behavior,
                find_calls: Arc::clone(&find_calls),
                download_calls: Arc::clone(&download_calls),
            });
            (src, find_calls, download_calls)
        }
    }

    impl DownloadSource for MockSource {
        fn name(&self) -> &str {
            &self.name
        }

        fn download<'a>(
            &'a self,
            _candidate: &'a DownloadCandidate,
            dest_dir: &'a Path,
            _progress: Option<ProgressCallback>,
        ) -> BoxFuture<'a, SourceResult<PathBuf>> {
            Box::pin(async move {
                self.download_calls.fetch_add(1, Ordering::SeqCst);
                match &self.behavior {
                    MockBehavior::DownloadBytes { filename, payload } => {
                        let out = dest_dir.join(filename);
                        fs::write(&out, payload).unwrap();
                        Ok(out)
                    }
                    MockBehavior::DownloadErr(err) => Err(err.clone()),
                    _ => Err(SourceError::permanent("unexpected download call")),
                }
            })
        }
    }

    impl SourceAdapter for MockSource {
        fn find_url_for_game<'a>(
            &'a self,
            _title: &'a str,
            _region_priority: &'a [String],
        ) -> BoxFuture<'a, SourceResult<Option<DownloadCandidate>>> {
            Box::pin(async move {
                self.find_calls.fetch_add(1, Ordering::SeqCst);
                match &self.behavior {
                    MockBehavior::NoMatch => Ok(None),
                    MockBehavior::FindErr(err) => Err(err.clone()),
                    MockBehavior::DownloadErr(_) => Ok(Some(DownloadCandidate::new(
                        "https://example.invalid/rom.sfc",
                        "Super Metroid (USA).sfc",
                        &self.name,
                    ))),
                    MockBehavior::DownloadBytes { filename, .. } => {
                        Ok(Some(DownloadCandidate::new(
                            "https://example.invalid/rom.sfc",
                            filename,
                            &self.name,
                        )))
                    }
                    MockBehavior::TorrentCandidate { filename, infohash } => {
                        let mut cand = DownloadCandidate::new(
                            "https://example.invalid/collection.torrent",
                            filename,
                            &self.name,
                        );
                        cand.transport = Transport::Torrent;
                        cand.extra.insert(
                            "torrent_infohash".to_string(),
                            serde_json::Value::String(infohash.clone()),
                        );
                        Ok(Some(cand))
                    }
                }
            })
        }

        fn list_popular<'a>(
            &'a self,
            _limit: usize,
            _region_priority: &'a [String],
        ) -> BoxFuture<'a, SourceResult<Vec<String>>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    fn dat_entry_for_payload(title: &str, filename: &str, payload: &[u8]) -> DatGameEntry {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join(filename);
        fs::write(&file, payload).unwrap();
        let hashes = hash_file(&file, true, false, true).unwrap();
        DatGameEntry {
            name: title.to_string(),
            description: title.to_string(),
            category: None,
            roms: vec![RomEntry {
                name: filename.to_string(),
                size: payload.len() as u64,
                crc32: Some(hashes.crc32),
                md5: None,
                sha1: Some(hashes.sha1),
            }],
        }
    }

    #[test]
    fn item_id_for_is_deterministic_sha1_hex() {
        let id = item_id_for("snes", "Super Metroid (USA)");
        assert_eq!(id.len(), 40);
        assert!(
            id.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_eq!(id, item_id_for("snes", "Super Metroid (USA)"));
        assert_ne!(id, item_id_for("nes", "Super Metroid (USA)"));
    }

    #[tokio::test]
    async fn ordered_fallback_succeeds_on_second_source() {
        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("snes");
        fs::create_dir_all(&target_dir).unwrap();
        let payload = b"VERIFIED-SNES-ROM";
        let game_dat =
            dat_entry_for_payload("Super Metroid (USA)", "Super Metroid (USA).sfc", payload);
        let state = Arc::new(StdMutex::new(State::new("snes")));

        let (src1, find1, _) = MockSource::new("first", MockBehavior::NoMatch);
        let (src2, find2, dl2) = MockSource::new(
            "second",
            MockBehavior::DownloadBytes {
                filename: "Super Metroid (USA).sfc".to_string(),
                payload: payload.to_vec(),
            },
        );

        let dispatcher = SourceDispatcher::new(
            test_console_entry(),
            vec!["first".to_string(), "second".to_string()],
            true,
        )
        .with_custom_source("first", src1)
        .with_custom_source("second", src2);

        let result = dispatcher
            .dispatch_download(
                "Super Metroid (USA)",
                Some(&game_dat),
                &target_dir,
                &["USA".to_string()],
                &state,
                "snes",
                None,
                false,
                true,
            )
            .await;

        assert_eq!(result.status, "acquired");
        assert_eq!(result.source.as_deref(), Some("second"));
        assert_eq!(
            result.reason.as_deref(),
            Some("first:no_match;second:acquired")
        );
        assert_eq!(find1.load(Ordering::SeqCst), 1);
        assert_eq!(find2.load(Ordering::SeqCst), 1);
        assert_eq!(dl2.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn terminal_unverified_stops_fallback() {
        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("snes");
        fs::create_dir_all(&target_dir).unwrap();
        let state = Arc::new(StdMutex::new(State::new("snes")));

        let (src1, find1, dl1) = MockSource::new(
            "first",
            MockBehavior::DownloadBytes {
                filename: "Super Metroid (USA).sfc".to_string(),
                payload: b"UNVERIFIED-ROM".to_vec(),
            },
        );
        let (src2, find2, dl2) = MockSource::new(
            "second",
            MockBehavior::DownloadBytes {
                filename: "Super Metroid (USA).sfc".to_string(),
                payload: b"SECOND-ROM".to_vec(),
            },
        );

        let dispatcher = SourceDispatcher::new(
            test_console_entry(),
            vec!["first".to_string(), "second".to_string()],
            true,
        )
        .with_custom_source("first", src1)
        .with_custom_source("second", src2);

        let result = dispatcher
            .dispatch_download(
                "Super Metroid (USA)",
                None,
                &target_dir,
                &["USA".to_string()],
                &state,
                "snes",
                None,
                false,
                false,
            )
            .await;

        assert_eq!(result.status, "unverified");
        assert_eq!(result.source.as_deref(), Some("first"));
        assert_eq!(find1.load(Ordering::SeqCst), 1);
        assert_eq!(dl1.load(Ordering::SeqCst), 1);
        assert_eq!(find2.load(Ordering::SeqCst), 0);
        assert_eq!(dl2.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn cancelled_stops_fallback() {
        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("snes");
        fs::create_dir_all(&target_dir).unwrap();
        let state = Arc::new(StdMutex::new(State::new("snes")));
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let token = CancellationToken::new();
        token.cancel();

        let (src1, find1, _) = MockSource::new("first", MockBehavior::NoMatch);
        let (src2, find2, _) = MockSource::new("second", MockBehavior::NoMatch);

        let dispatcher = SourceDispatcher::new(
            test_console_entry(),
            vec!["first".to_string(), "second".to_string()],
            true,
        )
        .with_stop_token(Some(token))
        .with_custom_source("first", src1)
        .with_custom_source("second", src2);

        let result = dispatcher
            .dispatch_download(
                "Super Metroid (USA)",
                None,
                &target_dir,
                &["USA".to_string()],
                &state,
                "snes",
                Some(&bus),
                false,
                false,
            )
            .await;

        assert_eq!(result.status, "cancelled");
        assert_eq!(find1.load(Ordering::SeqCst), 0);
        assert_eq!(find2.load(Ordering::SeqCst), 0);
        let ev = rx.try_recv().unwrap();
        assert!(matches!(ev, DownloadEvent::GameCancelled { .. }));
    }

    #[tokio::test]
    async fn skipped_skips_provider_calls() {
        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("snes");
        fs::create_dir_all(&target_dir).unwrap();
        let payload = b"ALREADY-HERE";
        let rom_path = target_dir.join("Super Metroid (USA).sfc");
        fs::write(&rom_path, payload).unwrap();
        let hashes = hash_file(&rom_path, true, false, true).unwrap();

        let mut st = State::new("snes");
        let mut entry = GameEntry::new("Super Metroid (USA)");
        entry.item_id = Some(item_id_for("snes", "Super Metroid (USA)"));
        entry.status = GameStatus::Acquired;
        entry.source = Some("archive_org".to_string());
        entry.filename = Some("Super Metroid (USA).sfc".to_string());
        entry.size_bytes = Some(payload.len() as u64);
        entry.sha1 = Some(hashes.sha1);
        entry.crc32 = Some(hashes.crc32);
        entry.phase = Some(TransferPhase::Terminal);
        entry.outcome = Some(TerminalOutcome::Acquired);
        entry.verification = Some(VerificationStatus::Verified);
        update_game(&mut st, entry);
        let state = Arc::new(StdMutex::new(st));

        let (src1, find1, dl1) = MockSource::new("first", MockBehavior::NoMatch);
        let dispatcher =
            SourceDispatcher::new(test_console_entry(), vec!["first".to_string()], true)
                .with_custom_source("first", src1);

        let result = dispatcher
            .dispatch_download(
                "Super Metroid (USA)",
                None,
                &target_dir,
                &["USA".to_string()],
                &state,
                "snes",
                None,
                false,
                false,
            )
            .await;

        assert_eq!(result.status, "skipped");
        assert_eq!(find1.load(Ordering::SeqCst), 0);
        assert_eq!(dl1.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn torrent_deferral_and_resume_fallback_to_http() {
        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("snes");
        fs::create_dir_all(&target_dir).unwrap();
        let payload = b"FALLBACK-HTTP-ROM";
        let game_dat =
            dat_entry_for_payload("Chrono Trigger (USA)", "Chrono Trigger (USA).sfc", payload);
        let state = Arc::new(StdMutex::new(State::new("snes")));

        let coordinator = Arc::new(TorrentCoordinator::new(
            test_config(tmp.path().to_path_buf()),
            None,
        ));
        let (torrent_src, t_find, _) = MockSource::new(
            "minerva_torrent",
            MockBehavior::TorrentCandidate {
                filename: "Chrono Trigger (USA).sfc".to_string(),
                infohash: "a".repeat(40),
            },
        );
        let (http_src, h_find, h_dl) = MockSource::new(
            "archive_org",
            MockBehavior::DownloadBytes {
                filename: "Chrono Trigger (USA).sfc".to_string(),
                payload: payload.to_vec(),
            },
        );

        let dispatcher = SourceDispatcher::new(
            test_console_entry(),
            vec!["minerva_torrent".to_string(), "archive_org".to_string()],
            true,
        )
        .with_torrent_coordinator(Some(coordinator))
        .with_custom_source("minerva_torrent", torrent_src)
        .with_custom_source("archive_org", http_src);

        let outcome = dispatcher
            .dispatch_until_torrent(
                "Chrono Trigger (USA)",
                Some(&game_dat),
                &target_dir,
                &["USA".to_string()],
                &state,
                "snes",
                None,
                false,
                true,
            )
            .await;

        let deferred = match outcome {
            DispatchOutcome::DeferredTorrent(d) => d,
            DispatchOutcome::Finished(r) => panic!("expected DeferredTorrent, got {r:?}"),
        };
        assert_eq!(deferred.source_index, 0);
        assert_eq!(deferred.source_name, "minerva_torrent");
        assert_eq!(t_find.load(Ordering::SeqCst), 1);
        assert_eq!(h_find.load(Ordering::SeqCst), 0);

        let resumed = dispatcher
            .resume_download(
                &deferred,
                None,
                Some(SourceError::permanent("torrent tracker unreachable")),
                "Chrono Trigger (USA)",
                Some(&game_dat),
                &target_dir,
                &["USA".to_string()],
                &state,
                "snes",
                None,
                false,
                true,
            )
            .await;

        assert_eq!(resumed.status, "acquired");
        assert_eq!(resumed.source.as_deref(), Some("archive_org"));
        assert_eq!(h_find.load(Ordering::SeqCst), 1);
        assert_eq!(h_dl.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cloudflare_reason_emits_cloudflare_block_event() {
        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("snes");
        fs::create_dir_all(&target_dir).unwrap();
        let state = Arc::new(StdMutex::new(State::new("snes")));
        let bus = EventBus::new();
        let mut rx = bus.subscribe();

        let (src1, _, _) = MockSource::new(
            "romsfun",
            MockBehavior::DownloadErr(SourceError::cloudflare_blocked(
                "Cloudflare challenge detected",
            )),
        );

        let dispatcher =
            SourceDispatcher::new(test_console_entry(), vec!["romsfun".to_string()], true)
                .with_custom_source("romsfun", src1);

        let result = dispatcher
            .dispatch_download(
                "EarthBound (USA)",
                None,
                &target_dir,
                &["USA".to_string()],
                &state,
                "snes",
                Some(&bus),
                false,
                false,
            )
            .await;

        assert_eq!(result.status, "failed");
        let mut saw_cf = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(&ev, DownloadEvent::CloudflareBlock { source, .. } if source == "romsfun") {
                saw_cf = true;
            }
        }
        assert!(saw_cf, "expected CloudflareBlock event to be emitted");
    }
}
