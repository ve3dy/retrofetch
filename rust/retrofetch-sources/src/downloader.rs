//! Game download orchestration, DAT verification, opt-in extraction, and state recording.

use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use retrofetch_core::dat::{
    DatGameEntry, FileHashes, RomEntry, VerifyResult, ZipVerifyStatus, hash_file, verify_file,
    verify_zip_member,
};
use retrofetch_core::events::{DownloadEvent, EventBus};
use retrofetch_core::extractor::{extract_archive, is_archive};
use retrofetch_core::fs_util::ensure_contained;
use retrofetch_core::organizer::{place_file, safe_target_path};
use retrofetch_core::state::{
    GameAttempt, GameEntry, GameStatus, State, TerminalOutcome, TransferPhase, VerificationStatus,
    save_state, update_game,
};

use crate::transfer::{
    TransferContext, pop_transfer_hashes, wait_if_paused, with_transfer_context,
};
use crate::types::{DownloadCandidate, DownloadSource};

/// Maximum download attempts per source before failing.
pub const MAX_ATTEMPTS_PER_SOURCE: usize = 3;

const BYTES_PER_GIB: f64 = 1_073_741_824.0;
const PRIMARY_LAUNCH_SUFFIXES: &[&str] = &[
    ".m3u", ".cue", ".gdi", ".chd", ".iso", ".rvz", ".nsp", ".xci",
];

/// Terminal outcome of downloading or skipping a single game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadResult {
    pub status: String,
    pub filename: Option<String>,
    pub source: Option<String>,
    pub reason: Option<String>,
}

/// Configuration and runtime handles for downloading and finalizing a game.
pub struct DownloadOptions<'a> {
    pub target_dir: &'a Path,
    pub console: &'a str,
    pub region_priority: &'a [String],
    pub game_dat: Option<&'a DatGameEntry>,
    pub verification_available: bool,
    pub extract_archives: bool,
    pub max_game_size_gb: Option<f64>,
    pub event_bus: Option<&'a EventBus>,
    pub stop_token: Option<&'a CancellationToken>,
    pub pause_flag: Option<&'a Arc<AtomicBool>>,
    pub item_id: Option<String>,
    pub state: &'a Arc<Mutex<State>>,
}

impl<'a> DownloadOptions<'a> {
    /// Construct options with standard defaults (verification enabled, archive extraction off).
    pub fn new(target_dir: &'a Path, console: &'a str, state: &'a Arc<Mutex<State>>) -> Self {
        Self {
            target_dir,
            console,
            region_priority: &[],
            game_dat: None,
            verification_available: true,
            extract_archives: false,
            max_game_size_gb: None,
            event_bus: None,
            stop_token: None,
            pause_flag: None,
            item_id: None,
            state,
        }
    }

    pub fn with_region_priority(mut self, region_priority: &'a [String]) -> Self {
        self.region_priority = region_priority;
        self
    }

    pub fn with_game_dat(mut self, game_dat: Option<&'a DatGameEntry>) -> Self {
        self.game_dat = game_dat;
        self
    }

    pub fn with_verification_available(mut self, verification_available: bool) -> Self {
        self.verification_available = verification_available;
        self
    }

    pub fn with_extract_archives(mut self, extract_archives: bool) -> Self {
        self.extract_archives = extract_archives;
        self
    }

    pub fn with_max_game_size_gb(mut self, max_game_size_gb: Option<f64>) -> Self {
        self.max_game_size_gb = max_game_size_gb;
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

    pub fn with_item_id(mut self, item_id: Option<String>) -> Self {
        self.item_id = item_id;
        self
    }
}

/// Select the primary launchable file from a list of extracted archive files.
pub fn select_primary_extracted(extracted: &[PathBuf]) -> Option<&PathBuf> {
    for suffix in PRIMARY_LAUNCH_SUFFIXES {
        if let Some(found) = extracted.iter().find(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| format!(".{}", ext.to_ascii_lowercase()) == *suffix)
        }) {
            return Some(found);
        }
    }
    extracted.first()
}

fn rom_for_verification<'a>(game: &'a DatGameEntry, filename: &str) -> Option<&'a RomEntry> {
    game.roms
        .iter()
        .find(|rom| rom.name == filename)
        .or_else(|| game.roms.first())
}

fn rom_has_hash(rom: &RomEntry) -> bool {
    rom.sha1.as_deref().is_some_and(|s| !s.is_empty())
        || rom.crc32.as_deref().is_some_and(|s| !s.is_empty())
        || rom.md5.as_deref().is_some_and(|s| !s.is_empty())
}

fn is_symlink_or_reparse(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn max_bytes_limit(max_game_size_gb: Option<f64>) -> Option<u64> {
    max_game_size_gb.and_then(|gb| {
        if gb.is_finite() && gb > 0.0 {
            Some((gb * BYTES_PER_GIB) as u64)
        } else {
            None
        }
    })
}

fn resolve_roms_root(target_dir: &Path, console: &str) -> PathBuf {
    if target_dir.file_name().and_then(|s| s.to_str()) == Some(console)
        && let Some(parent) = target_dir.parent()
        && !parent.as_os_str().is_empty()
    {
        return parent.to_path_buf();
    }
    target_dir.to_path_buf()
}

fn persist_state(state: &mut State, target_dir: &Path, console: &str) {
    let roms_root = resolve_roms_root(target_dir, console);
    if let Err(err) = save_state(state, &roms_root) {
        warn!(
            console = console,
            error = %err,
            "failed to persist download state"
        );
    }
}

fn record_attempt_in_state(
    state: &mut State,
    game_title: &str,
    source_name: &str,
    result: impl Into<String>,
    item_id: Option<&str>,
) {
    let attempt = GameAttempt {
        source: source_name.to_string(),
        result: result.into(),
        ts: Utc::now().to_rfc3339(),
    };
    if let Some(entry) = state.find_game_mut(game_title, item_id) {
        entry.attempts.push(attempt);
        return;
    }
    let mut entry = GameEntry::new(game_title);
    entry.item_id = item_id.map(str::to_string);
    entry.attempts.push(attempt);
    update_game(state, entry);
}

struct StatePatch<'a> {
    status: GameStatus,
    source: Option<&'a str>,
    filename: Option<String>,
    sha1: Option<String>,
    crc32: Option<String>,
    size_bytes: Option<u64>,
    completed_bytes: u64,
    final_path: Option<String>,
    phase: TransferPhase,
    outcome: TerminalOutcome,
    verification: VerificationStatus,
}

fn apply_state_patch(
    state: &mut State,
    game_title: &str,
    item_id: Option<&str>,
    patch: StatePatch<'_>,
) {
    let mut entry = state
        .find_game(game_title, item_id)
        .cloned()
        .unwrap_or_else(|| {
            let mut fresh = GameEntry::new(game_title);
            fresh.item_id = item_id.map(str::to_string);
            fresh
        });

    entry.status = patch.status;
    if let Some(src) = patch.source {
        entry.source = Some(src.to_string());
        entry.provider = Some(src.to_string());
    }
    if patch.filename.is_some() {
        entry.filename = patch.filename;
    }
    if patch.sha1.is_some() {
        entry.sha1 = patch.sha1;
    }
    if patch.crc32.is_some() {
        entry.crc32 = patch.crc32;
    }
    if patch.size_bytes.is_some() {
        entry.size_bytes = patch.size_bytes;
        entry.selected_bytes = patch.size_bytes;
    }
    entry.completed_bytes = patch.completed_bytes;
    if patch.final_path.is_some() {
        entry.final_path = patch.final_path;
    }
    entry.phase = Some(patch.phase);
    entry.outcome = Some(patch.outcome);
    entry.verification = Some(patch.verification);
    if entry.item_id.is_none() {
        entry.item_id = item_id.map(str::to_string);
    }

    update_game(state, entry);
}

fn entry_matches_target(entry: &GameEntry, game_title: &str, item_id: Option<&str>) -> bool {
    match item_id {
        Some(id) => {
            entry.item_id.as_deref() == Some(id)
                || (entry.item_id.is_none() && entry.title == game_title)
        }
        None => entry.title == game_title,
    }
}

fn recorded_file_matches(
    entry: &GameEntry,
    target_dir: &Path,
    game_dat: Option<&DatGameEntry>,
) -> bool {
    let Some(filename) = entry.filename.as_deref().filter(|s| !s.is_empty()) else {
        return false;
    };

    let candidate = target_dir.join(filename);
    let Ok(link_meta) = fs::symlink_metadata(&candidate) else {
        return false;
    };
    if is_symlink_or_reparse(&link_meta) || !link_meta.file_type().is_file() {
        return false;
    }

    let Ok(resolved) = ensure_contained(target_dir, &candidate) else {
        return false;
    };
    let Ok(meta) = fs::metadata(&resolved) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }

    if let Some(expected_size) = entry.size_bytes
        && meta.len() != expected_size
    {
        return false;
    }

    let expected_sha1 = entry.sha1.as_deref().filter(|s| !s.is_empty());
    let expected_crc32 = entry.crc32.as_deref().filter(|s| !s.is_empty());
    if expected_sha1.is_some() || expected_crc32.is_some() {
        let Ok(computed) = hash_file(
            &resolved,
            expected_sha1.is_some(),
            false,
            expected_crc32.is_some(),
        ) else {
            return false;
        };
        if let Some(exp) = expected_sha1
            && !computed.sha1.eq_ignore_ascii_case(exp)
        {
            return false;
        }
        if let Some(exp) = expected_crc32
            && !computed.crc32.eq_ignore_ascii_case(exp)
        {
            return false;
        }
    }

    if let Some(dat_game) = game_dat
        && let Some(rom) = rom_for_verification(dat_game, filename)
        && rom_has_hash(rom)
    {
        if is_archive(&resolved) {
            let is_zip = resolved
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
            if is_zip {
                let (status, _, _) = verify_zip_member(&resolved, rom);
                if status != ZipVerifyStatus::Verified {
                    return false;
                }
            }
        } else {
            let res = verify_file(&resolved, rom, None);
            if !res.matched {
                return false;
            }
        }
    }

    true
}

/// Return a `"skipped"` [`DownloadResult`] if `state` records an acquired file that still
/// passes path containment, regular-file/non-symlink, size, and hash/DAT checks on disk.
pub fn skip_if_acquired(
    state: &State,
    game_title: &str,
    target_dir: &Path,
    game_dat: Option<&DatGameEntry>,
    event_bus: Option<&EventBus>,
    item_id: Option<&str>,
) -> Option<DownloadResult> {
    for entry in &state.games {
        let is_acquired = entry.outcome == Some(TerminalOutcome::Acquired)
            || matches!(entry.status, GameStatus::Acquired | GameStatus::Unverified);
        if !is_acquired || !entry_matches_target(entry, game_title, item_id) {
            continue;
        }
        if recorded_file_matches(entry, target_dir, game_dat) {
            let filename = entry.filename.clone()?;
            if let Some(bus) = event_bus {
                bus.emit(DownloadEvent::GameSkipped {
                    game: game_title.to_string(),
                    reason: "already acquired".to_string(),
                    filename: Some(filename.clone()),
                    item_id: item_id.map(str::to_string),
                });
            }
            return Some(DownloadResult {
                status: "skipped".to_string(),
                filename: Some(filename),
                source: entry.source.clone(),
                reason: Some("already acquired".to_string()),
            });
        }
    }
    None
}

enum VerificationOutcome {
    Verified(Option<VerifyResult>),
    Unverified(String, Option<VerifyResult>),
}

fn check_verification(
    downloaded: &Path,
    game_dat: Option<&DatGameEntry>,
    verification_available: bool,
) -> VerificationOutcome {
    let stashed = pop_transfer_hashes(downloaded);

    if !verification_available {
        return VerificationOutcome::Unverified(
            "DAT not available; download is unverified".to_string(),
            None,
        );
    }
    let Some(dat_game) = game_dat else {
        return VerificationOutcome::Unverified(
            "DAT entry not found; download is unverified".to_string(),
            None,
        );
    };
    let filename = downloaded
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let Some(rom) = rom_for_verification(dat_game, filename) else {
        return VerificationOutcome::Unverified(
            "DAT hash not available; download is unverified".to_string(),
            None,
        );
    };
    if !rom_has_hash(rom) {
        return VerificationOutcome::Unverified(
            "DAT hash not available; download is unverified".to_string(),
            None,
        );
    }

    if is_archive(downloaded) {
        let ext = downloaded
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        if ext.eq_ignore_ascii_case("zip") {
            let (status, reason, result) = verify_zip_member(downloaded, rom);
            return match status {
                ZipVerifyStatus::Verified => VerificationOutcome::Verified(result),
                ZipVerifyStatus::Failed => VerificationOutcome::Unverified(
                    reason.unwrap_or_else(|| "hash mismatch".to_string()),
                    result,
                ),
                ZipVerifyStatus::Unverified => VerificationOutcome::Unverified(
                    reason.unwrap_or_else(|| "archive verification unverified".to_string()),
                    result,
                ),
            };
        }
        return VerificationOutcome::Unverified(
            format!("archive verification unsupported for .{ext}"),
            None,
        );
    }

    let precomputed: Option<FileHashes> = stashed.and_then(|(stashed_size, hashes)| {
        let actual_size = fs::metadata(downloaded).ok().map(|m| m.len())?;
        if actual_size == stashed_size && hashes.matches_requirements(rom) {
            debug!(
                path = %downloaded.display(),
                size = actual_size,
                "reusing stashed transfer hashes for DAT verification"
            );
            Some(hashes)
        } else {
            None
        }
    });

    let result = verify_file(downloaded, rom, precomputed.as_ref());
    if result.matched {
        VerificationOutcome::Verified(Some(result))
    } else {
        let reason = result
            .reason
            .clone()
            .unwrap_or_else(|| "hash mismatch".to_string());
        VerificationOutcome::Unverified(reason, Some(result))
    }
}

fn cancel_and_persist(
    source_name: &str,
    game_title: &str,
    reason: &str,
    opts: &DownloadOptions<'_>,
) -> DownloadResult {
    if let Ok(mut guard) = opts.state.lock() {
        record_attempt_in_state(
            &mut guard,
            game_title,
            source_name,
            format!("cancelled: {reason}"),
            opts.item_id.as_deref(),
        );
        apply_state_patch(
            &mut guard,
            game_title,
            opts.item_id.as_deref(),
            StatePatch {
                status: GameStatus::Cancelled,
                source: Some(source_name),
                filename: None,
                sha1: None,
                crc32: None,
                size_bytes: None,
                completed_bytes: 0,
                final_path: None,
                phase: TransferPhase::Terminal,
                outcome: TerminalOutcome::Cancelled,
                verification: VerificationStatus::NotApplicable,
            },
        );
        persist_state(&mut guard, opts.target_dir, opts.console);
    }
    if let Some(bus) = opts.event_bus {
        bus.emit(DownloadEvent::GameCancelled {
            game: game_title.to_string(),
            reason: Some(reason.to_string()),
            item_id: opts.item_id.clone(),
        });
    }
    DownloadResult {
        status: "cancelled".to_string(),
        filename: None,
        source: Some(source_name.to_string()),
        reason: Some(reason.to_string()),
    }
}

fn skip_size_cap_and_persist(
    source_name: &str,
    game_title: &str,
    filename: Option<String>,
    limit_gb: f64,
    opts: &DownloadOptions<'_>,
) -> DownloadResult {
    let reason = format!("exceeds max_game_size_gb ({limit_gb:.2} GB)");
    if let Ok(mut guard) = opts.state.lock() {
        record_attempt_in_state(
            &mut guard,
            game_title,
            source_name,
            format!("skipped: {reason}"),
            opts.item_id.as_deref(),
        );
        apply_state_patch(
            &mut guard,
            game_title,
            opts.item_id.as_deref(),
            StatePatch {
                status: GameStatus::Skipped,
                source: Some(source_name),
                filename: filename.clone(),
                sha1: None,
                crc32: None,
                size_bytes: None,
                completed_bytes: 0,
                final_path: None,
                phase: TransferPhase::Terminal,
                outcome: TerminalOutcome::Skipped,
                verification: VerificationStatus::NotApplicable,
            },
        );
        persist_state(&mut guard, opts.target_dir, opts.console);
    }
    if let Some(bus) = opts.event_bus {
        bus.emit(DownloadEvent::GameSkipped {
            game: game_title.to_string(),
            reason: reason.clone(),
            filename: filename.clone(),
            item_id: opts.item_id.clone(),
        });
    }
    DownloadResult {
        status: "skipped".to_string(),
        filename,
        source: Some(source_name.to_string()),
        reason: Some(reason),
    }
}

fn fail_and_persist(
    source_name: &str,
    game_title: &str,
    reason: String,
    record_attempt: bool,
    opts: &DownloadOptions<'_>,
) -> DownloadResult {
    if let Ok(mut guard) = opts.state.lock() {
        if record_attempt {
            record_attempt_in_state(
                &mut guard,
                game_title,
                source_name,
                reason.clone(),
                opts.item_id.as_deref(),
            );
        }
        apply_state_patch(
            &mut guard,
            game_title,
            opts.item_id.as_deref(),
            StatePatch {
                status: GameStatus::Failed,
                source: Some(source_name),
                filename: None,
                sha1: None,
                crc32: None,
                size_bytes: None,
                completed_bytes: 0,
                final_path: None,
                phase: TransferPhase::Terminal,
                outcome: TerminalOutcome::Failed,
                verification: VerificationStatus::NotApplicable,
            },
        );
        persist_state(&mut guard, opts.target_dir, opts.console);
    }
    DownloadResult {
        status: "failed".to_string(),
        filename: None,
        source: Some(source_name.to_string()),
        reason: Some(reason),
    }
}

async fn sleep_or_cancel(delay: Duration, stop_token: Option<&CancellationToken>) -> bool {
    if delay.is_zero() {
        return stop_token.is_some_and(CancellationToken::is_cancelled);
    }
    match stop_token {
        Some(token) => {
            if token.is_cancelled() {
                return true;
            }
            tokio::select! {
                _ = token.cancelled() => true,
                _ = tokio::time::sleep(delay) => token.is_cancelled(),
            }
        }
        None => {
            tokio::time::sleep(delay).await;
            false
        }
    }
}

/// Post-download DAT verification, opt-in archive extraction, safe file placement,
/// persistent state recording, and event emission.
///
/// Missing DATs or DAT hash mismatches resolve to a terminal `"unverified"` result.
pub async fn finalize_downloaded_file(
    downloaded: &Path,
    candidate: &DownloadCandidate,
    source_name: &str,
    game_title: &str,
    opts: &DownloadOptions<'_>,
) -> DownloadResult {
    if opts.stop_token.is_some_and(CancellationToken::is_cancelled) {
        return cancel_and_persist(source_name, game_title, "download cancelled", opts);
    }

    if let Some(limit_gb) = opts.max_game_size_gb
        && let Some(max_bytes) = max_bytes_limit(Some(limit_gb))
        && let Ok(meta) = fs::metadata(downloaded)
        && meta.len() > max_bytes
    {
        let _ = fs::remove_file(downloaded);
        return skip_size_cap_and_persist(
            source_name,
            game_title,
            Some(candidate.filename.clone()),
            limit_gb,
            opts,
        );
    }

    if let Some(bus) = opts.event_bus {
        bus.emit(DownloadEvent::GameStage {
            game: game_title.to_string(),
            stage: "verifying".to_string(),
            detail: None,
            item_id: opts.item_id.clone(),
        });
    }

    let verification = check_verification(downloaded, opts.game_dat, opts.verification_available);
    let (is_unverified, verify_reason, verify_result) = match verification {
        VerificationOutcome::Verified(res) => (false, None, res),
        VerificationOutcome::Unverified(reason, res) => (true, Some(reason), res),
    };

    let downloaded_is_archive = is_archive(downloaded);
    let (final_path, extracted_files) = if opts.extract_archives && downloaded_is_archive {
        let archive_name = downloaded
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&candidate.filename)
            .to_string();
        let format = downloaded
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("archive")
            .to_ascii_lowercase();
        if let Some(bus) = opts.event_bus {
            bus.emit(DownloadEvent::ExtractionStart {
                filename: archive_name.clone(),
                format,
            });
        }
        let extracted = match extract_archive(downloaded, opts.target_dir) {
            Ok(files) => files,
            Err(err) => {
                return fail_and_persist(
                    source_name,
                    game_title,
                    format!("extract_failed: {err}"),
                    true,
                    opts,
                );
            }
        };
        let _ = fs::remove_file(downloaded);
        let Some(primary) = select_primary_extracted(&extracted).cloned() else {
            return fail_and_persist(
                source_name,
                game_title,
                "extract_failed: archive produced no files".to_string(),
                true,
                opts,
            );
        };
        if let Some(bus) = opts.event_bus {
            bus.emit(DownloadEvent::ExtractionDone {
                filename: archive_name,
                extracted_to: primary.display().to_string(),
            });
        }
        (primary, true)
    } else {
        let canonical_name = downloaded
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&candidate.filename);
        let expected_dest = safe_target_path(opts.target_dir, canonical_name);
        let already_in_place = matches!(
            (fs::canonicalize(downloaded), fs::canonicalize(&expected_dest)),
            (Ok(src), Ok(dst)) if src == dst
        );
        if already_in_place {
            (downloaded.to_path_buf(), false)
        } else {
            match place_file(downloaded, opts.target_dir, canonical_name) {
                Ok(placed) => (placed.final_path, false),
                Err(err) => {
                    return fail_and_persist(
                        source_name,
                        game_title,
                        format!("organize_failed: {err}"),
                        true,
                        opts,
                    );
                }
            }
        }
    };

    let final_filename = final_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&candidate.filename)
        .to_string();
    let actual_size = fs::metadata(&final_path)
        .ok()
        .map(|m| m.len())
        .or(candidate.expected_size);

    let use_computed =
        !is_unverified && verify_result.is_some() && (extracted_files || !downloaded_is_archive);
    let recorded_sha1 = candidate
        .expected_sha1
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if use_computed {
                verify_result
                    .as_ref()
                    .and_then(|r| (!r.computed_sha1.is_empty()).then(|| r.computed_sha1.clone()))
            } else {
                None
            }
        });
    let recorded_crc32 = candidate
        .expected_crc32
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if use_computed {
                verify_result
                    .as_ref()
                    .and_then(|r| (!r.computed_crc32.is_empty()).then(|| r.computed_crc32.clone()))
            } else {
                None
            }
        });

    let attempt_note = if is_unverified {
        format!(
            "unverified: {}",
            verify_reason.as_deref().unwrap_or("not verified")
        )
    } else {
        "success".to_string()
    };

    if let Ok(mut guard) = opts.state.lock() {
        record_attempt_in_state(
            &mut guard,
            game_title,
            source_name,
            attempt_note,
            opts.item_id.as_deref(),
        );
        apply_state_patch(
            &mut guard,
            game_title,
            opts.item_id.as_deref(),
            StatePatch {
                status: if is_unverified {
                    GameStatus::Unverified
                } else {
                    GameStatus::Acquired
                },
                source: Some(source_name),
                filename: Some(final_filename.clone()),
                sha1: recorded_sha1.clone(),
                crc32: recorded_crc32,
                size_bytes: actual_size,
                completed_bytes: actual_size.unwrap_or(0),
                final_path: Some(final_path.display().to_string()),
                phase: TransferPhase::Terminal,
                outcome: TerminalOutcome::Acquired,
                verification: if is_unverified {
                    VerificationStatus::Unverified
                } else {
                    VerificationStatus::Verified
                },
            },
        );
        persist_state(&mut guard, opts.target_dir, opts.console);
    }

    if let Some(bus) = opts.event_bus {
        if is_unverified {
            bus.emit(DownloadEvent::GameUnverified {
                game: game_title.to_string(),
                source: source_name.to_string(),
                reason: verify_reason.clone(),
                item_id: opts.item_id.clone(),
            });
        } else {
            bus.emit(DownloadEvent::GameDone {
                game: game_title.to_string(),
                source: source_name.to_string(),
                size: actual_size.unwrap_or(0),
                sha1: recorded_sha1,
                item_id: opts.item_id.clone(),
            });
        }
    }

    DownloadResult {
        status: if is_unverified {
            "unverified".to_string()
        } else {
            "acquired".to_string()
        },
        filename: Some(final_filename),
        source: Some(source_name.to_string()),
        reason: if is_unverified { verify_reason } else { None },
    }
}

/// Download a specific [`DownloadCandidate`] from `source` with bounded retries,
/// cancellable exponential backoff, size cap enforcement, and post-download finalization.
pub async fn download_game(
    source: &dyn DownloadSource,
    candidate: &DownloadCandidate,
    game_title: &str,
    opts: &DownloadOptions<'_>,
) -> DownloadResult {
    let source_name = source.name();

    if let Err(err) = fs::create_dir_all(opts.target_dir) {
        return fail_and_persist(
            source_name,
            game_title,
            format!("failed to create target_dir: {err}"),
            true,
            opts,
        );
    }

    {
        if let Ok(guard) = opts.state.lock()
            && let Some(skipped) = skip_if_acquired(
                &guard,
                game_title,
                opts.target_dir,
                opts.game_dat,
                opts.event_bus,
                opts.item_id.as_deref(),
            )
        {
            return skipped;
        }
    }

    if opts.stop_token.is_some_and(CancellationToken::is_cancelled) {
        return cancel_and_persist(source_name, game_title, "download cancelled", opts);
    }

    if let Some(limit_gb) = opts.max_game_size_gb
        && let Some(max_bytes) = max_bytes_limit(Some(limit_gb))
        && candidate.expected_size.is_some_and(|sz| sz > max_bytes)
    {
        return skip_size_cap_and_persist(
            source_name,
            game_title,
            Some(candidate.filename.clone()),
            limit_gb,
            opts,
        );
    }

    let wanted_hashes = if opts.verification_available
        && !is_archive(Path::new(&candidate.filename))
        && let Some(game_dat) = opts.game_dat
        && let Some(rom) = rom_for_verification(game_dat, &candidate.filename)
    {
        (
            rom.sha1.as_deref().is_some_and(|s| !s.is_empty()),
            rom.md5.as_deref().is_some_and(|s| !s.is_empty()),
            rom.crc32.as_deref().is_some_and(|s| !s.is_empty()),
        )
    } else {
        (false, false, false)
    };

    let ctx = TransferContext {
        stop_token: opts.stop_token.cloned(),
        pause_flag: opts.pause_flag.cloned(),
        event_bus: opts.event_bus.cloned(),
        event_game: Some(game_title.to_string()),
        item_id: opts.item_id.clone(),
        wanted_hashes,
        stashed_hashes: Arc::new(Mutex::new(std::collections::HashMap::new())),
    };

    with_transfer_context(ctx, async {
        let mut last_reason: Option<String> = None;

        for attempt_num in 1..=MAX_ATTEMPTS_PER_SOURCE {
            if opts.stop_token.is_some_and(CancellationToken::is_cancelled) {
                return cancel_and_persist(source_name, game_title, "download cancelled", opts);
            }

            if let Err(err) =
                wait_if_paused(opts.pause_flag.map(Arc::as_ref), opts.stop_token).await
            {
                if err.cancelled {
                    return cancel_and_persist(source_name, game_title, &err.message, opts);
                }
                last_reason = Some(err.message);
                break;
            }

            match source.download(candidate, opts.target_dir, None).await {
                Ok(downloaded) => {
                    return finalize_downloaded_file(
                        &downloaded,
                        candidate,
                        source_name,
                        game_title,
                        opts,
                    )
                    .await;
                }
                Err(err) if err.cancelled => {
                    return cancel_and_persist(source_name, game_title, &err.message, opts);
                }
                Err(err) => {
                    warn!(
                        attempt = attempt_num,
                        max_attempts = MAX_ATTEMPTS_PER_SOURCE,
                        game = game_title,
                        source = source_name,
                        error = %err.message,
                        "download attempt failed"
                    );
                    if let Some(bus) = opts.event_bus {
                        if let Some(retry_after) = err.retry_after {
                            bus.emit(DownloadEvent::RateLimit {
                                source: source_name.to_string(),
                                retry_after,
                            });
                        }
                        if err.cloudflare_blocked {
                            bus.emit(DownloadEvent::CloudflareBlock {
                                source: source_name.to_string(),
                                status: 403,
                            });
                        }
                    }
                    if let Ok(mut guard) = opts.state.lock() {
                        record_attempt_in_state(
                            &mut guard,
                            game_title,
                            source_name,
                            format!("download_failed: {}", err.message),
                            opts.item_id.as_deref(),
                        );
                    }
                    last_reason = Some(err.message);

                    if !err.retryable {
                        break;
                    }
                    if attempt_num < MAX_ATTEMPTS_PER_SOURCE {
                        let delay_secs = match err.retry_after {
                            Some(ra) if ra.is_finite() && ra >= 0.0 => ra.min(60.0),
                            _ => (1u64 << (attempt_num - 1)).min(5) as f64,
                        };
                        if sleep_or_cancel(Duration::from_secs_f64(delay_secs), opts.stop_token)
                            .await
                        {
                            return cancel_and_persist(
                                source_name,
                                game_title,
                                "download cancelled",
                                opts,
                            );
                        }
                    }
                }
            }
        }

        fail_and_persist(
            source_name,
            game_title,
            last_reason.unwrap_or_else(|| "exhausted attempts".to_string()),
            false,
            opts,
        )
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    use retrofetch_core::state::load_state;

    use crate::transfer::stash_transfer_hashes;
    use crate::types::{BoxFuture, ProgressCallback, SourceError, SourceResult};

    type ScriptedHandler =
        Arc<dyn Fn(usize, &DownloadCandidate, &Path) -> SourceResult<PathBuf> + Send + Sync>;

    struct ScriptedSource {
        name: String,
        attempts: Arc<AtomicUsize>,
        handler: ScriptedHandler,
    }

    impl ScriptedSource {
        fn new<F>(name: &str, handler: F) -> (Self, Arc<AtomicUsize>)
        where
            F: Fn(usize, &DownloadCandidate, &Path) -> SourceResult<PathBuf>
                + Send
                + Sync
                + 'static,
        {
            let attempts = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    name: name.to_string(),
                    attempts: Arc::clone(&attempts),
                    handler: Arc::new(handler),
                },
                attempts,
            )
        }
    }

    impl DownloadSource for ScriptedSource {
        fn name(&self) -> &str {
            &self.name
        }

        fn download<'a>(
            &'a self,
            candidate: &'a DownloadCandidate,
            dest_dir: &'a Path,
            _progress: Option<ProgressCallback>,
        ) -> BoxFuture<'a, SourceResult<PathBuf>> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            let handler = Arc::clone(&self.handler);
            let candidate = candidate.clone();
            let dest_dir = dest_dir.to_path_buf();
            Box::pin(async move { handler(attempt, &candidate, &dest_dir) })
        }
    }

    fn make_dat_for_bytes(
        game_name: &str,
        rom_name: &str,
        bytes: &[u8],
        dir: &Path,
    ) -> DatGameEntry {
        let tmp_file = dir.join("_dat_hash_helper.bin");
        fs::write(&tmp_file, bytes).unwrap();
        let hashes = hash_file(&tmp_file, true, true, true).unwrap();
        let _ = fs::remove_file(&tmp_file);
        DatGameEntry {
            name: game_name.to_string(),
            description: game_name.to_string(),
            category: None,
            roms: vec![RomEntry {
                name: rom_name.to_string(),
                size: bytes.len() as u64,
                crc32: Some(hashes.crc32),
                md5: Some(hashes.md5),
                sha1: Some(hashes.sha1),
            }],
        }
    }

    #[test]
    fn skip_if_acquired_rejects_missing_symlink_path_escape_and_bad_hash() {
        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("nes");
        fs::create_dir_all(&target_dir).unwrap();

        let payload = b"NES\x1aSUPER-MARIO";
        let dat = make_dat_for_bytes("Super Mario Bros.", "mario.nes", payload, tmp.path());
        let expected_sha1 = dat.roms[0].sha1.clone().unwrap();

        // 1. Missing file on disk -> never skip stale state record.
        let mut state = State::new("nes");
        let mut entry = GameEntry::new("Super Mario Bros.");
        entry.status = GameStatus::Acquired;
        entry.outcome = Some(TerminalOutcome::Acquired);
        entry.filename = Some("mario.nes".to_string());
        entry.size_bytes = Some(payload.len() as u64);
        entry.sha1 = Some(expected_sha1.clone());
        update_game(&mut state, entry);

        assert!(
            skip_if_acquired(
                &state,
                "Super Mario Bros.",
                &target_dir,
                Some(&dat),
                None,
                None
            )
            .is_none()
        );

        // 2. Path escape in state filename -> rejected.
        let outside = tmp.path().join("outside.nes");
        fs::write(&outside, payload).unwrap();
        state.games[0].filename = Some("../outside.nes".to_string());
        assert!(
            skip_if_acquired(
                &state,
                "Super Mario Bros.",
                &target_dir,
                Some(&dat),
                None,
                None
            )
            .is_none()
        );

        // 3. Symlink inside target_dir -> rejected.
        #[cfg(unix)]
        {
            let link_path = target_dir.join("link.nes");
            std::os::unix::fs::symlink(&outside, &link_path).unwrap();
            state.games[0].filename = Some("link.nes".to_string());
            assert!(
                skip_if_acquired(
                    &state,
                    "Super Mario Bros.",
                    &target_dir,
                    Some(&dat),
                    None,
                    None
                )
                .is_none()
            );
        }

        // 4. Tampered file on disk (wrong hash) -> rejected.
        let real_path = target_dir.join("mario.nes");
        fs::write(&real_path, b"NES\x1aCORRUPTED!!").unwrap();
        state.games[0].filename = Some("mario.nes".to_string());
        assert!(
            skip_if_acquired(
                &state,
                "Super Mario Bros.",
                &target_dir,
                Some(&dat),
                None,
                None
            )
            .is_none()
        );

        // 5. Valid regular file matching size, state hash, and DAT -> skipped + event emitted.
        fs::write(&real_path, payload).unwrap();
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let res = skip_if_acquired(
            &state,
            "Super Mario Bros.",
            &target_dir,
            Some(&dat),
            Some(&bus),
            Some("item-1"),
        )
        .expect("valid acquired file should be skipped");
        assert_eq!(res.status, "skipped");
        assert_eq!(res.filename.as_deref(), Some("mario.nes"));
        assert_eq!(
            rx.try_recv().unwrap(),
            DownloadEvent::GameSkipped {
                game: "Super Mario Bros.".to_string(),
                reason: "already acquired".to_string(),
                filename: Some("mario.nes".to_string()),
                item_id: Some("item-1".to_string()),
            }
        );
    }

    #[tokio::test]
    async fn finalize_reuses_stashed_hashes_when_size_matches() {
        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("nes");
        fs::create_dir_all(&target_dir).unwrap();

        let rom_path = target_dir.join("zelda.nes");
        let on_disk_bytes = b"ACTUAL-ON-DISK-BYTES";
        fs::write(&rom_path, on_disk_bytes).unwrap();

        // Construct a DAT whose expected hashes match the STASHED hashes (not the on-disk bytes),
        // proving `finalize_downloaded_file` used `pop_transfer_hashes` without re-hashing disk.
        let stashed_sha1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        let stashed_crc32 = "12345678".to_string();
        let dat = DatGameEntry {
            name: "Zelda".to_string(),
            description: "Zelda".to_string(),
            category: None,
            roms: vec![RomEntry {
                name: "zelda.nes".to_string(),
                size: on_disk_bytes.len() as u64,
                crc32: Some(stashed_crc32.clone()),
                md5: None,
                sha1: Some(stashed_sha1.clone()),
            }],
        };

        let state = Arc::new(Mutex::new(State::new("nes")));
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let opts = DownloadOptions::new(&target_dir, "nes", &state)
            .with_game_dat(Some(&dat))
            .with_event_bus(Some(&bus))
            .with_item_id(Some("zelda-1".to_string()));
        let candidate =
            DownloadCandidate::new("https://example.test/zelda.nes", "zelda.nes", "test");

        let ctx = TransferContext::new();
        let result = with_transfer_context(ctx, async {
            stash_transfer_hashes(
                &rom_path,
                on_disk_bytes.len() as u64,
                FileHashes {
                    sha1: stashed_sha1.clone(),
                    md5: String::new(),
                    crc32: stashed_crc32.clone(),
                },
            );
            finalize_downloaded_file(&rom_path, &candidate, "test", "Zelda", &opts).await
        })
        .await;

        assert_eq!(result.status, "acquired");
        assert_eq!(result.filename.as_deref(), Some("zelda.nes"));

        let mut saw_done = false;
        while let Ok(ev) = rx.try_recv() {
            if let DownloadEvent::GameDone { sha1, size, .. } = ev {
                assert_eq!(sha1.as_deref(), Some(stashed_sha1.as_str()));
                assert_eq!(size, on_disk_bytes.len() as u64);
                saw_done = true;
            }
        }
        assert!(saw_done, "expected GameDone event");
    }

    #[tokio::test]
    async fn finalize_dat_verified_vs_unverified_terminal_status() {
        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("snes");
        fs::create_dir_all(&target_dir).unwrap();

        let payload = b"SNES-CHRONO-TRIGGER";
        let dat = make_dat_for_bytes("Chrono Trigger", "chrono.sfc", payload, tmp.path());

        // 1. Missing DAT -> terminal "unverified" + GameUnverified event + persisted state.
        let f1 = target_dir.join("chrono.sfc");
        fs::write(&f1, payload).unwrap();
        let state = Arc::new(Mutex::new(State::new("snes")));
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let opts_no_dat = DownloadOptions::new(&target_dir, "snes", &state)
            .with_verification_available(false)
            .with_event_bus(Some(&bus));
        let candidate = DownloadCandidate::new(
            "https://example.test/chrono.sfc",
            "chrono.sfc",
            "archive_org",
        );

        let res_no_dat = finalize_downloaded_file(
            &f1,
            &candidate,
            "archive_org",
            "Chrono Trigger",
            &opts_no_dat,
        )
        .await;
        assert_eq!(res_no_dat.status, "unverified");
        assert!(res_no_dat.reason.as_deref().unwrap_or("").contains("DAT"));

        let mut saw_unverified = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, DownloadEvent::GameUnverified { .. }) {
                saw_unverified = true;
            }
        }
        assert!(saw_unverified);

        // 2. Hash mismatch against DAT -> terminal "unverified".
        let f2 = target_dir.join("chrono_bad.sfc");
        fs::write(&f2, b"DIFFERENT-REVISION!").unwrap();
        let opts_mismatch = DownloadOptions::new(&target_dir, "snes", &state)
            .with_game_dat(Some(&dat))
            .with_verification_available(true);
        let res_mismatch = finalize_downloaded_file(
            &f2,
            &candidate,
            "archive_org",
            "Chrono Trigger",
            &opts_mismatch,
        )
        .await;
        assert_eq!(res_mismatch.status, "unverified");
        assert!(
            res_mismatch
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("mismatch")
        );

        // 3. Matching DAT -> "acquired" + verified persisted state.
        let opts_verified = DownloadOptions::new(&target_dir, "snes", &state)
            .with_game_dat(Some(&dat))
            .with_verification_available(true);
        let res_ok = finalize_downloaded_file(
            &f1,
            &candidate,
            "archive_org",
            "Chrono Trigger",
            &opts_verified,
        )
        .await;
        assert_eq!(res_ok.status, "acquired");
        let reloaded = load_state("snes", tmp.path());
        let saved = reloaded.find_game("Chrono Trigger", None).unwrap();
        assert_eq!(saved.status, GameStatus::Acquired);
        assert_eq!(saved.verification, Some(VerificationStatus::Verified));
    }

    #[tokio::test]
    async fn download_game_enforces_size_cap() {
        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("ps2");
        let state = Arc::new(Mutex::new(State::new("ps2")));
        let (source, attempts) = ScriptedSource::new("archive_org", |_, _, _| {
            panic!("source.download should not be called when expected_size exceeds cap")
        });

        let mut candidate =
            DownloadCandidate::new("https://example.test/big.iso", "big.iso", "archive_org");
        candidate.expected_size = Some(2 * 1024 * 1024 * 1024); // 2 GiB

        let opts = DownloadOptions::new(&target_dir, "ps2", &state)
            .with_max_game_size_gb(Some(1.0))
            .with_verification_available(false);

        let res = download_game(&source, &candidate, "Big Game", &opts).await;
        assert_eq!(res.status, "skipped");
        assert!(
            res.reason
                .as_deref()
                .unwrap_or("")
                .contains("max_game_size_gb")
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn download_game_retries_transient_error_and_succeeds() {
        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("gba");
        let state = Arc::new(Mutex::new(State::new("gba")));

        let (source, attempts) = ScriptedSource::new("vimm", |attempt, cand, dest| {
            if attempt == 1 {
                return Err(SourceError::with_retry_after("rate limited", 0.01));
            }
            let out = dest.join(&cand.filename);
            fs::write(&out, b"GBA-ROM-DATA").unwrap();
            Ok(out)
        });

        let candidate =
            DownloadCandidate::new("https://example.test/metroid.gba", "metroid.gba", "vimm");
        let opts =
            DownloadOptions::new(&target_dir, "gba", &state).with_verification_available(false);

        let res = download_game(&source, &candidate, "Metroid Fusion", &opts).await;
        assert_eq!(res.status, "unverified");
        assert_eq!(res.filename.as_deref(), Some("metroid.gba"));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn download_game_cancellation_stops_immediately_and_persists_state() {
        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("n64");
        let state = Arc::new(Mutex::new(State::new("n64")));
        let token = CancellationToken::new();
        let token_clone = token.clone();
        let bus = EventBus::new();
        let mut rx = bus.subscribe();

        let (source, attempts) = ScriptedSource::new("archive_org", move |_, _, _| {
            token_clone.cancel();
            Err(SourceError::with_retry_after("transient", 30.0))
        });

        let candidate =
            DownloadCandidate::new("https://example.test/oot.z64", "oot.z64", "archive_org");
        let opts = DownloadOptions::new(&target_dir, "n64", &state)
            .with_stop_token(Some(&token))
            .with_event_bus(Some(&bus))
            .with_verification_available(false);

        let res = download_game(&source, &candidate, "Ocarina of Time", &opts).await;
        assert_eq!(res.status, "cancelled");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        let reloaded = load_state("n64", tmp.path());
        let saved = reloaded.find_game("Ocarina of Time", None).unwrap();
        assert_eq!(saved.status, GameStatus::Cancelled);
        assert_eq!(saved.outcome, Some(TerminalOutcome::Cancelled));

        let mut saw_cancelled = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, DownloadEvent::GameCancelled { .. }) {
                saw_cancelled = true;
            }
        }
        assert!(saw_cancelled, "expected GameCancelled event");
    }
}
