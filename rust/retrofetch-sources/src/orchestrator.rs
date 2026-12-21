//! Per-console download orchestration, multi-disc grouping, DAT loading, and
//! grouped torrent batch execution.
//!
//! Direct async Rust port of `retrofetch/orchestrator.py`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex as StdMutex};

use futures_util::stream::{self, StreamExt};
use indexmap::IndexMap;
use regex::Regex;
use tokio_util::sync::CancellationToken;
use tracing::error;

use retrofetch_core::catalog::strip_disc_marker;
use retrofetch_core::config::{
    Config, ConsoleEntry, ConsolesFile, TorrentMode, is_supported_class,
};
use retrofetch_core::dat::{DatIndex, load_dat_index, load_dat_index_from_bytes};
use retrofetch_core::dat_fetch::{DatLocation, find_dat_or_embedded};
use retrofetch_core::events::{DownloadEvent, EventBus};
use retrofetch_core::state::{
    GameEntry, GameStatus, TerminalOutcome, TransferPhase, VerificationStatus, load_state,
    save_state, update_game,
};

use crate::adapters::telegram_switch::SharedTelegramFeed;
use crate::dispatcher::{DeferredTorrentAttempt, DispatchOutcome, SourceDispatcher, item_id_for};
use crate::http::HttpClient;
use crate::torrent::{PreparedTorrent, SetupCallback, TorrentBatchItem, TorrentCoordinator};
use crate::types::{SourceError, SourceResult};

/// Default free-space safety margin (1 GiB) required during disk preflight.
pub const DEFAULT_DISK_MARGIN_BYTES: u64 = 1024 * 1024 * 1024;

const SIZE_ESTIMATE_CLASS_A: u64 = 4 * 1024 * 1024;
const SIZE_ESTIMATE_CLASS_B: u64 = 700 * 1024 * 1024;
const SIZE_ESTIMATE_CLASS_C: u64 = 4 * 1024 * 1024 * 1024;
const SIZE_ESTIMATE_DEFAULT: u64 = 50 * 1024 * 1024;

static INFOHASH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{40}$").expect("valid INFOHASH_RE"));

/// Summary report returned by [`run_console`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunReport {
    pub console: String,
    pub attempted: usize,
    pub acquired: usize,
    pub failed: usize,
    pub unverified: usize,
    pub skipped: usize,
    pub cancelled: usize,
    pub skip_reason: Option<String>,
    pub error: Option<String>,
}

/// Optional runtime handles and flags for [`run_console`].
pub struct RunConsoleOptions<'a> {
    pub allow_torrent: bool,
    pub dry_run: bool,
    pub dats_dir: Option<&'a Path>,
    pub event_bus: Option<&'a EventBus>,
    pub stop_token: Option<&'a CancellationToken>,
    pub pause_flag: Option<&'a Arc<AtomicBool>>,
    pub torrent_setup_callback: Option<SetupCallback>,
    pub http_client: Option<HttpClient>,
}

impl Default for RunConsoleOptions<'_> {
    fn default() -> Self {
        Self {
            allow_torrent: true,
            dry_run: false,
            dats_dir: None,
            event_bus: None,
            stop_token: None,
            pause_flag: None,
            torrent_setup_callback: None,
            http_client: None,
        }
    }
}

impl<'a> RunConsoleOptions<'a> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_allow_torrent(mut self, allow_torrent: bool) -> Self {
        self.allow_torrent = allow_torrent;
        self
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    pub fn with_dats_dir(mut self, dats_dir: Option<&'a Path>) -> Self {
        self.dats_dir = dats_dir;
        self
    }

    pub fn with_event_bus(mut self, event_bus: Option<&'a EventBus>) -> Self {
        self.event_bus = event_bus;
        self
    }

    pub fn with_stop_token(mut self, stop_token: Option<&'a CancellationToken>) -> Self {
        self.stop_token = stop_token;
        self
    }

    pub fn with_pause_flag(mut self, pause_flag: Option<&'a Arc<AtomicBool>>) -> Self {
        self.pause_flag = pause_flag;
        self
    }

    pub fn with_torrent_setup_callback(mut self, callback: Option<SetupCallback>) -> Self {
        self.torrent_setup_callback = callback;
        self
    }

    pub fn with_http_client(mut self, http_client: Option<HttpClient>) -> Self {
        self.http_client = http_client;
        self
    }
}

struct DeferredTorrentWork {
    attempt: DeferredTorrentAttempt,
    game_title: String,
    base_title: String,
}

/// Group multi-disc wantlist titles by base title while preserving first-seen insertion order.
pub fn group_by_base_title(titles: &[String]) -> IndexMap<String, Vec<String>> {
    let mut groups: IndexMap<String, Vec<String>> = IndexMap::new();
    for title in titles {
        let base = strip_disc_marker(title);
        groups.entry(base).or_default().push(title.clone());
    }
    groups
}

/// Estimate total download bytes for `titles` based on console class (`A`, `B`, `C`, or default).
pub fn estimate_total_bytes(titles: &[String], klass: &str) -> u64 {
    let per_game = match klass {
        "A" => SIZE_ESTIMATE_CLASS_A,
        "B" => SIZE_ESTIMATE_CLASS_B,
        "C" => SIZE_ESTIMATE_CLASS_C,
        _ => SIZE_ESTIMATE_DEFAULT,
    };
    per_game.saturating_mul(titles.len() as u64)
}

fn nearest_existing_path(path: &Path) -> Option<&Path> {
    let mut cur = Some(path);
    while let Some(p) = cur {
        if p.exists() {
            return Some(p);
        }
        cur = p.parent();
    }
    None
}

fn available_disk_bytes(path: &Path) -> Option<u64> {
    let probe_path = nearest_existing_path(path)?;

    #[cfg(unix)]
    {
        let output = std::process::Command::new("df")
            .arg("-Pk")
            .arg(probe_path)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let data_line = text.lines().nth(1)?;
        let cols: Vec<&str> = data_line.split_whitespace().collect();
        // POSIX `df -Pk` columns: Filesystem 1024-blocks Used Available Capacity Mounted-on
        let avail_kb: u64 = cols.get(3)?.parse().ok()?;
        avail_kb.checked_mul(1024)
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetDiskFreeSpaceExW(
                directory_name: *const u16,
                free_bytes_available: *mut u64,
                total_number_of_bytes: *mut u64,
                total_number_of_free_bytes: *mut u64,
            ) -> i32;
        }
        let wide: Vec<u16> = probe_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free_avail: u64 = 0;
        let mut total_bytes: u64 = 0;
        let mut total_free: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_avail,
                &mut total_bytes,
                &mut total_free,
            )
        };
        if ok != 0 { Some(free_avail) } else { None }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = probe_path;
        None
    }
}

/// Check whether `roms_root` has at least `estimated_bytes + margin_bytes` free.
///
/// Fails open returning `(true, u64::MAX)` if the OS free-space probe is unavailable.
pub fn preflight_disk(roms_root: &Path, estimated_bytes: u64, margin_bytes: u64) -> (bool, u64) {
    match available_disk_bytes(roms_root) {
        Some(free) => {
            let required = estimated_bytes.saturating_add(margin_bytes);
            (free >= required, free)
        }
        None => (true, u64::MAX),
    }
}

fn is_cancelled(stop_token: Option<&CancellationToken>) -> bool {
    stop_token.is_some_and(CancellationToken::is_cancelled)
}

fn record_status(
    report: &mut RunReport,
    terminal_titles: &mut HashSet<String>,
    status: &str,
    title: &str,
) {
    report.attempted += 1;
    terminal_titles.insert(title.to_string());
    match status {
        "acquired" => report.acquired += 1,
        "unverified" => report.unverified += 1,
        "skipped" => report.skipped += 1,
        "cancelled" => report.cancelled += 1,
        _ => report.failed += 1,
    }
}

/// Run a full download/verification pass for one console across `wantlist`.
pub async fn run_console(
    console_entry: &ConsoleEntry,
    wantlist: &[String],
    config: &Config,
    consoles: &ConsolesFile,
    opts: RunConsoleOptions<'_>,
) -> RunReport {
    let short = console_entry.shortname.clone();
    let klass = console_entry.class.clone();
    let mut report = RunReport {
        console: short.clone(),
        ..Default::default()
    };
    let allow_torrent = opts.allow_torrent && config.torrent_mode != TorrentMode::Disabled;

    if !is_supported_class(&klass) {
        report.skipped = 1;
        report.skip_reason = Some(
            console_entry
                .skip_reason
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "out of scope".to_string()),
        );
        return report;
    }

    let target_dir = config.roms_root.join(&short);
    if let Err(err) = fs::create_dir_all(&target_dir) {
        report.error = Some(format!("failed to create target directory: {err}"));
        return report;
    }

    let estimated = estimate_total_bytes(wantlist, &klass);
    let (disk_ok, free) = preflight_disk(&config.roms_root, estimated, DEFAULT_DISK_MARGIN_BYTES);
    if !disk_ok {
        report.error = Some(format!(
            "insufficient disk: estimated {estimated} bytes needed but only {free} free"
        ));
        return report;
    }

    let dat_location = find_dat_or_embedded(&short, consoles, opts.dats_dir);
    let dat_name = match &dat_location {
        Some(DatLocation::File(path)) => path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("(none)")
            .to_string(),
        Some(DatLocation::Embedded { filename, .. }) => filename.clone(),
        None => "(none)".to_string(),
    };

    if let Some(bus) = opts.event_bus {
        bus.emit(DownloadEvent::DatLoadStart {
            console: short.clone(),
            dat_name,
        });
    }

    let mut dat_index: Option<Arc<DatIndex>> = None;
    let mut dat_status = "missing";
    let mut dat_detail = Some(format!(
        "DAT not available for {short}; downloads are unverified."
    ));

    if let Some(location) = dat_location {
        let loaded = match location {
            DatLocation::File(path) => load_dat_index(&path),
            DatLocation::Embedded { bytes, .. } => load_dat_index_from_bytes(bytes).map(Arc::new),
        };
        match loaded {
            Ok(idx) => {
                if !idx.dat.games.is_empty() {
                    dat_index = Some(idx);
                    dat_status = "loaded";
                    dat_detail = None;
                } else {
                    dat_status = "empty";
                    dat_detail = Some(format!(
                        "DAT for {short} parsed but contains 0 games; downloads are unverified."
                    ));
                }
            }
            Err(_) => {
                error!(console = %short, "failed to parse DAT");
                dat_status = "corrupt";
                dat_detail = Some(format!(
                    "DAT for {short} could not be parsed; downloads are unverified."
                ));
            }
        }
    }

    if let Some(bus) = opts.event_bus {
        bus.emit(DownloadEvent::DatLoadDone {
            console: short.clone(),
            games_loaded: dat_index.as_ref().map_or(0, |idx| idx.dat.games.len()),
            status: dat_status.to_string(),
            detail: dat_detail,
        });
    }

    let source_names = config
        .source_fallback_by_class
        .get(&klass)
        .cloned()
        .unwrap_or_default();
    let state = Arc::new(StdMutex::new(load_state(&short, &config.roms_root)));
    let verification_available = dat_index
        .as_ref()
        .is_some_and(|idx| !idx.dat.games.is_empty());
    let max_workers = config.max_concurrent_downloads.clamp(1, 16);

    let http_client = if opts.dry_run {
        None
    } else {
        opts.http_client.or_else(|| HttpClient::new().ok())
    };
    let torrent_coordinator =
        if allow_torrent && !opts.dry_run && config.torrent_mode != TorrentMode::Disabled {
            let mut coord = TorrentCoordinator::new(config.clone(), opts.stop_token.cloned());
            if let Some(cb) = opts.torrent_setup_callback {
                coord = coord.with_setup_callback(cb);
            }
            Some(Arc::new(coord))
        } else {
            None
        };

    let dispatcher = SourceDispatcher::new(console_entry.clone(), source_names, allow_torrent)
        .with_torrent_coordinator(torrent_coordinator.clone())
        .with_stop_token(opts.stop_token.cloned())
        .with_pause_flag(opts.pause_flag.cloned())
        .with_http_client(http_client)
        .with_shared_telegram_feed(Some(SharedTelegramFeed::new()))
        .with_exclude_keywords(config.exclude_keywords.clone())
        .with_max_game_size_gb(config.max_game_size_gb);

    let report_state = StdMutex::new((report, HashSet::<String>::new()));
    let deferred_torrents: StdMutex<Vec<DeferredTorrentWork>> = StdMutex::new(Vec::new());

    let groups = group_by_base_title(wantlist);
    let work_items: Vec<(String, Vec<String>)> = groups.into_iter().collect();

    let stop_token = opts.stop_token;
    let event_bus = opts.event_bus;
    let dry_run = opts.dry_run;
    let dat_index_ref = dat_index.as_deref();
    let dispatcher_ref = &dispatcher;
    let state_ref = &state;
    let target_dir_ref = target_dir.as_path();
    let report_state_ref = &report_state;
    let deferred_ref = &deferred_torrents;
    let short_ref = short.as_str();

    stream::iter(work_items)
        .for_each_concurrent(Some(max_workers), |(base_title, variants)| async move {
            if is_cancelled(stop_token) {
                return;
            }
            let game_entry = dat_index_ref
                .and_then(|idx| idx.games_by_base_title.get(&base_title.to_lowercase()));

            for variant in variants {
                if is_cancelled(stop_token) {
                    break;
                }
                if dry_run {
                    {
                        let mut guard = report_state_ref.lock().unwrap_or_else(|e| e.into_inner());
                        guard.0.attempted += 1;
                        guard.1.insert(variant.clone());
                    }
                    if let Some(bus) = event_bus {
                        let item_id = item_id_for(short_ref, &variant);
                        bus.emit(DownloadEvent::GameStart {
                            game: variant.clone(),
                            source: "dry-run".to_string(),
                            console: short_ref.to_string(),
                            item_id: Some(item_id.clone()),
                        });
                        bus.emit(DownloadEvent::GameDone {
                            game: variant.clone(),
                            source: "dry-run".to_string(),
                            size: 0,
                            sha1: None,
                            item_id: Some(item_id),
                        });
                    }
                    continue;
                }

                let outcome = dispatcher_ref
                    .dispatch_until_torrent(
                        &variant,
                        game_entry,
                        target_dir_ref,
                        &config.region_priority,
                        state_ref,
                        short_ref,
                        event_bus,
                        config.extract_archives,
                        verification_available,
                    )
                    .await;

                match outcome {
                    DispatchOutcome::DeferredTorrent(attempt) => {
                        let mut guard = deferred_ref.lock().unwrap_or_else(|e| e.into_inner());
                        guard.push(DeferredTorrentWork {
                            attempt,
                            game_title: variant,
                            base_title: base_title.clone(),
                        });
                    }
                    DispatchOutcome::Finished(result) => {
                        {
                            let mut guard =
                                report_state_ref.lock().unwrap_or_else(|e| e.into_inner());
                            let (rep, terminals) = &mut *guard;
                            record_status(rep, terminals, &result.status, &variant);
                        }
                        let mut st_guard = state_ref.lock().unwrap_or_else(|e| e.into_inner());
                        let _ = save_state(&mut st_guard, &config.roms_root);
                    }
                }
            }
        })
        .await;

    let deferred_list = {
        let mut guard = deferred_torrents.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    };

    if !deferred_list.is_empty() && !dry_run {
        let mut grouped: IndexMap<String, Vec<usize>> = IndexMap::new();
        let mut prepared_results: HashMap<String, SourceResult<PreparedTorrent>> = HashMap::new();

        for (idx, work) in deferred_list.iter().enumerate() {
            let infohash = work
                .attempt
                .candidate
                .extra
                .get("torrent_infohash")
                .and_then(|v| v.as_str());
            match infohash {
                Some(hash) if INFOHASH_RE.is_match(hash) => {
                    grouped.entry(hash.to_string()).or_default().push(idx);
                }
                _ => {
                    prepared_results.insert(
                        work.attempt.item_id.clone(),
                        Err(SourceError::permanent(
                            "torrent candidate has an invalid infohash",
                        )),
                    );
                }
            }
        }

        for indices in grouped.values() {
            if is_cancelled(stop_token) {
                for &idx in indices {
                    prepared_results.insert(
                        deferred_list[idx].attempt.item_id.clone(),
                        Err(SourceError::cancelled_default()),
                    );
                }
            } else if let Some(coordinator) = &torrent_coordinator {
                let batch: Vec<TorrentBatchItem> = indices
                    .iter()
                    .map(|&idx| {
                        let work = &deferred_list[idx];
                        TorrentBatchItem {
                            candidate: work.attempt.candidate.clone(),
                            target_dir: target_dir.clone(),
                            game_title: work.game_title.clone(),
                            item_id: work.attempt.item_id.clone(),
                        }
                    })
                    .collect();
                let outcomes = coordinator.transfer_many(&batch, &state, event_bus).await;
                prepared_results.extend(outcomes);
            } else {
                for &idx in indices {
                    prepared_results.insert(
                        deferred_list[idx].attempt.item_id.clone(),
                        Err(SourceError::permanent("qBittorrent setup is unavailable")),
                    );
                }
            }
        }

        for work in &deferred_list {
            let outcome = if is_cancelled(stop_token) {
                Err(SourceError::cancelled_default())
            } else {
                prepared_results
                    .remove(&work.attempt.item_id)
                    .unwrap_or_else(|| {
                        Err(SourceError::permanent(
                            "grouped torrent transfer produced no item result",
                        ))
                    })
            };

            let (prepared, transfer_error) = match outcome {
                Ok(prep) => (Some(prep), None),
                Err(err) => (None, Some(err)),
            };
            let game_entry = dat_index
                .as_deref()
                .and_then(|idx| idx.games_by_base_title.get(&work.base_title.to_lowercase()));

            let result = dispatcher
                .resume_download(
                    &work.attempt,
                    prepared,
                    transfer_error,
                    &work.game_title,
                    game_entry,
                    &target_dir,
                    &config.region_priority,
                    &state,
                    &short,
                    event_bus,
                    config.extract_archives,
                    verification_available,
                )
                .await;

            {
                let mut guard = report_state.lock().unwrap_or_else(|e| e.into_inner());
                let (rep, terminals) = &mut *guard;
                record_status(rep, terminals, &result.status, &work.game_title);
            }
            let mut st_guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let _ = save_state(&mut st_guard, &config.roms_root);
        }
    }

    let (mut final_report, mut terminal_titles) =
        report_state.into_inner().unwrap_or_else(|e| e.into_inner());

    if is_cancelled(stop_token) && !dry_run {
        let cancelled_titles: Vec<String> = wantlist
            .iter()
            .filter(|title| !terminal_titles.contains(title.as_str()))
            .cloned()
            .collect();
        final_report.cancelled += cancelled_titles.len();
        final_report.attempted += cancelled_titles.len();
        for title in &cancelled_titles {
            terminal_titles.insert(title.clone());
        }

        for title in cancelled_titles {
            let item_id = item_id_for(&short, &title);
            {
                let mut st_guard = state.lock().unwrap_or_else(|e| e.into_inner());
                let mut entry = st_guard
                    .find_game(&title, Some(&item_id))
                    .cloned()
                    .unwrap_or_else(|| GameEntry::new(&title));
                entry.item_id = Some(item_id.clone());
                entry.status = GameStatus::Cancelled;
                entry.phase = Some(TransferPhase::Terminal);
                entry.outcome = Some(TerminalOutcome::Cancelled);
                entry.verification = Some(VerificationStatus::NotApplicable);
                update_game(&mut st_guard, entry);
            }
            if let Some(bus) = event_bus {
                bus.emit(DownloadEvent::GameCancelled {
                    game: title,
                    reason: Some("run cancelled".to_string()),
                    item_id: Some(item_id),
                });
            }
        }
    }

    if !dry_run {
        {
            let mut st_guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let _ = save_state(&mut st_guard, &config.roms_root);
        }
        final_report.attempted = final_report.acquired
            + final_report.failed
            + final_report.unverified
            + final_report.skipped
            + final_report.cancelled;
    }

    if let Some(coordinator) = torrent_coordinator {
        coordinator.close().await;
    }

    final_report
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use tempfile::TempDir;

    fn make_console(shortname: &str, class: &str, skip_reason: Option<&str>) -> ConsoleEntry {
        ConsoleEntry {
            shortname: shortname.to_string(),
            display_name: shortname.to_uppercase(),
            class: class.to_string(),
            igdb_platform_id: None,
            dat_system: None,
            minerva_path: None,
            minerva_paths: Vec::new(),
            archive_org_identifier: None,
            romsfun_slug: None,
            romsretro_slug: None,
            coolrom_slug: None,
            vimm_slug: None,
            extensions: vec![".zip".to_string()],
            cd_based: false,
            region_alias_of: None,
            region_filter: None,
            skip_reason: skip_reason.map(str::to_string),
        }
    }

    fn make_config(roms_root: PathBuf) -> Config {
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
            max_concurrent_downloads: 3,
            extract_archives: false,
            torrent_mode: TorrentMode::Disabled,
            qbittorrent_path: None,
            qbittorrent_url: "http://127.0.0.1:8080".to_string(),
            source_fallback_by_class: IndexMap::new(),
            ranking_sources_by_class: IndexMap::new(),
        }
    }

    #[test]
    fn group_by_base_title_preserves_order_and_groups_discs() {
        let titles = vec![
            "Final Fantasy VII (USA) (Disc 1)".to_string(),
            "Chrono Cross (USA) (Disc 1)".to_string(),
            "Final Fantasy VII (USA) (Disc 2)".to_string(),
            "Metal Gear Solid (USA)".to_string(),
            "Chrono Cross (USA) (Disc 2)".to_string(),
        ];

        let groups = group_by_base_title(&titles);
        let keys: Vec<&String> = groups.keys().collect();
        assert_eq!(
            keys,
            vec![
                "Final Fantasy VII (USA)",
                "Chrono Cross (USA)",
                "Metal Gear Solid (USA)",
            ]
        );
        assert_eq!(
            groups["Final Fantasy VII (USA)"],
            vec![
                "Final Fantasy VII (USA) (Disc 1)",
                "Final Fantasy VII (USA) (Disc 2)",
            ]
        );
        assert_eq!(
            groups["Chrono Cross (USA)"],
            vec!["Chrono Cross (USA) (Disc 1)", "Chrono Cross (USA) (Disc 2)",]
        );
    }

    #[test]
    fn estimate_total_bytes_uses_class_estimates() {
        let two = vec!["A".to_string(), "B".to_string()];
        assert_eq!(estimate_total_bytes(&two, "A"), 2 * 4 * 1024 * 1024);
        assert_eq!(estimate_total_bytes(&two, "B"), 2 * 700 * 1024 * 1024);
        assert_eq!(estimate_total_bytes(&two, "C"), 2 * 4 * 1024 * 1024 * 1024);
        assert_eq!(estimate_total_bytes(&two, "Z"), 2 * 50 * 1024 * 1024);
    }

    #[tokio::test]
    async fn run_console_skips_unsupported_class() {
        let tmp = TempDir::new().unwrap();
        let entry = make_console("amiga", "E", Some("unsupported computer platform"));
        let consoles = ConsolesFile {
            consoles: vec![entry.clone()],
        };
        let config = make_config(tmp.path().to_path_buf());

        let report = run_console(
            &entry,
            &["Turrican".to_string()],
            &config,
            &consoles,
            RunConsoleOptions::default(),
        )
        .await;

        assert_eq!(report.console, "amiga");
        assert_eq!(report.skipped, 1);
        assert_eq!(report.attempted, 0);
        assert_eq!(
            report.skip_reason.as_deref(),
            Some("unsupported computer platform")
        );
    }

    #[tokio::test]
    async fn run_console_dry_run_reports_and_emits_events() {
        let tmp = TempDir::new().unwrap();
        let dats_dir = tmp.path().join("dats");
        let entry = make_console("snes", "A", None);
        let consoles = ConsolesFile {
            consoles: vec![entry.clone()],
        };
        let config = make_config(tmp.path().join("ROMs"));
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let wantlist = vec![
            "Super Metroid (USA)".to_string(),
            "Chrono Trigger (USA)".to_string(),
        ];

        let report = run_console(
            &entry,
            &wantlist,
            &config,
            &consoles,
            RunConsoleOptions::new()
                .with_dry_run(true)
                .with_dats_dir(Some(&dats_dir))
                .with_event_bus(Some(&bus)),
        )
        .await;

        assert_eq!(report.console, "snes");
        assert_eq!(report.attempted, 2);
        assert_eq!(report.acquired, 0);
        assert_eq!(report.failed, 0);
        assert!(report.error.is_none());

        let mut starts = 0usize;
        let mut dones = 0usize;
        let mut saw_dat_start = false;
        let mut saw_dat_done = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                DownloadEvent::DatLoadStart { .. } => saw_dat_start = true,
                DownloadEvent::DatLoadDone { .. } => saw_dat_done = true,
                DownloadEvent::GameStart { source, .. } if source == "dry-run" => starts += 1,
                DownloadEvent::GameDone { source, .. } if source == "dry-run" => dones += 1,
                _ => {}
            }
        }
        assert!(saw_dat_start);
        assert!(saw_dat_done);
        assert_eq!(starts, 2);
        assert_eq!(dones, 2);
    }

    #[tokio::test]
    async fn run_console_cancellation_marks_remaining_items_in_state() {
        let tmp = TempDir::new().unwrap();
        let dats_dir = tmp.path().join("dats");
        let roms_root = tmp.path().join("ROMs");
        let entry = make_console("snes", "A", None);
        let consoles = ConsolesFile {
            consoles: vec![entry.clone()],
        };
        let config = make_config(roms_root.clone());
        let token = CancellationToken::new();
        token.cancel();
        let bus = EventBus::new();
        let mut rx = bus.subscribe();

        let wantlist = vec![
            "Super Metroid (USA)".to_string(),
            "EarthBound (USA)".to_string(),
        ];

        let report = run_console(
            &entry,
            &wantlist,
            &config,
            &consoles,
            RunConsoleOptions::new()
                .with_allow_torrent(false)
                .with_dats_dir(Some(&dats_dir))
                .with_event_bus(Some(&bus))
                .with_stop_token(Some(&token)),
        )
        .await;

        assert_eq!(report.cancelled, 2);
        assert_eq!(report.attempted, 2);
        assert_eq!(report.failed, 0);

        let persisted = load_state("snes", &roms_root);
        assert_eq!(persisted.games.len(), 2);
        for title in &wantlist {
            let id = item_id_for("snes", title);
            let item = persisted.find_game(title, Some(&id)).unwrap();
            assert_eq!(item.status, GameStatus::Cancelled);
            assert_eq!(item.phase, Some(TransferPhase::Terminal));
            assert_eq!(item.outcome, Some(TerminalOutcome::Cancelled));
            assert_eq!(item.verification, Some(VerificationStatus::NotApplicable));
        }

        let mut cancelled_events = 0usize;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, DownloadEvent::GameCancelled { .. }) {
                cancelled_events += 1;
            }
        }
        assert_eq!(cancelled_events, 2);
    }
}
