//! Task-local transfer context, resumable `.part` HTTP streaming, and staged-file
//! validation and atomic finalization.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, StatusCode};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use url::Url;

use retrofetch_core::dat::{FileHashes, StreamHasher, hash_file};
use retrofetch_core::events::{DownloadEvent, EventBus};
use retrofetch_core::fs_util::ensure_contained;
use retrofetch_core::sanitize::sanitize_filename_for_dir;

use crate::http::{
    HttpClient, MAX_METADATA_REDIRECTS, USER_AGENT, UrlPolicy, default_rate_limiter,
};
use crate::types::{DownloadCandidate, ProgressCallback, SourceError, SourceResult};

const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const PROGRESS_MIN_BYTES: u64 = 64 * 1024;

static CONTENT_RANGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^bytes\s+(\d+)-(\d+)/(\d+|\*)$").expect("valid CONTENT_RANGE_RE")
});

static UNSATISFIED_RANGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^bytes\s+\*/(\d+)$").expect("valid UNSATISFIED_RANGE_RE"));

/// Task-scoped transfer context propagated to adapters and `stream_http_download`.
#[derive(Clone, Debug)]
pub struct TransferContext {
    pub stop_token: Option<CancellationToken>,
    pub pause_flag: Option<Arc<AtomicBool>>,
    pub event_bus: Option<EventBus>,
    pub event_game: Option<String>,
    pub item_id: Option<String>,
    pub wanted_hashes: (bool, bool, bool),
    pub stashed_hashes: Arc<Mutex<HashMap<PathBuf, (u64, FileHashes)>>>,
}

impl TransferContext {
    pub fn new() -> Self {
        Self {
            stop_token: None,
            pause_flag: None,
            event_bus: None,
            event_game: None,
            item_id: None,
            wanted_hashes: (false, false, false),
            stashed_hashes: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl Default for TransferContext {
    fn default() -> Self {
        Self::new()
    }
}

tokio::task_local! {
    static TRANSFER_CTX: TransferContext;
}

/// Run `fut` with `ctx` bound as the active task-local [`TransferContext`].
pub async fn with_transfer_context<F, T>(ctx: TransferContext, fut: F) -> T
where
    F: Future<Output = T>,
{
    TRANSFER_CTX.scope(ctx, fut).await
}

/// Return the active task-local cancellation token, if any.
pub fn active_stop_token() -> Option<CancellationToken> {
    TRANSFER_CTX
        .try_with(|ctx| ctx.stop_token.clone())
        .ok()
        .flatten()
}

/// Return the active task-local pause flag, if any.
pub fn active_pause_flag() -> Option<Arc<AtomicBool>> {
    TRANSFER_CTX
        .try_with(|ctx| ctx.pause_flag.clone())
        .ok()
        .flatten()
}

/// Return the active task-local event bus, if any.
pub fn active_event_bus() -> Option<EventBus> {
    TRANSFER_CTX
        .try_with(|ctx| ctx.event_bus.clone())
        .ok()
        .flatten()
}

fn active_event_game() -> Option<String> {
    TRANSFER_CTX
        .try_with(|ctx| ctx.event_game.clone())
        .ok()
        .flatten()
}

fn active_item_id() -> Option<String> {
    TRANSFER_CTX
        .try_with(|ctx| ctx.item_id.clone())
        .ok()
        .flatten()
}

fn active_wanted_hashes() -> Option<(bool, bool, bool)> {
    TRANSFER_CTX.try_with(|ctx| ctx.wanted_hashes).ok()
}

fn normalize_hash_key(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    if let Some(parent) = path.parent()
        && let Ok(canon_parent) = fs::canonicalize(parent)
        && let Some(name) = path.file_name()
    {
        return canon_parent.join(name);
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    }
}

/// Stash streaming-computed hashes for `path` in the active [`TransferContext`].
pub fn stash_transfer_hashes(path: &Path, size: u64, hashes: FileHashes) {
    if hashes.is_empty() {
        return;
    }
    let key = normalize_hash_key(path);
    let _ = TRANSFER_CTX.try_with(|ctx| {
        if let Ok(mut guard) = ctx.stashed_hashes.lock() {
            guard.insert(key, (size, hashes));
        }
    });
}

/// Pop and return previously stashed hashes for `path`, if present.
pub fn pop_transfer_hashes(path: &Path) -> Option<(u64, FileHashes)> {
    let key = normalize_hash_key(path);
    TRANSFER_CTX
        .try_with(|ctx| {
            ctx.stashed_hashes
                .lock()
                .ok()
                .and_then(|mut guard| guard.remove(&key))
        })
        .ok()
        .flatten()
}

/// Move any stashed hashes from `from` to `to` after an atomic rename.
pub fn move_transfer_hashes(from: &Path, to: &Path) {
    let from_key = normalize_hash_key(from);
    let to_key = normalize_hash_key(to);
    let _ = TRANSFER_CTX.try_with(|ctx| {
        if let Ok(mut guard) = ctx.stashed_hashes.lock()
            && let Some(entry) = guard.remove(&from_key)
        {
            guard.insert(to_key, entry);
        }
    });
}

/// Sleep while the active or explicit pause flag is set, returning immediately on cancellation.
pub async fn wait_if_paused(
    pause_flag: Option<&AtomicBool>,
    stop_token: Option<&CancellationToken>,
) -> SourceResult<()> {
    let fallback_pause = if pause_flag.is_none() {
        active_pause_flag()
    } else {
        None
    };
    let effective_pause = pause_flag.or(fallback_pause.as_deref());

    let fallback_stop = if stop_token.is_none() {
        active_stop_token()
    } else {
        None
    };
    let effective_stop = stop_token.or(fallback_stop.as_ref());

    while effective_pause.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        if effective_stop.is_some_and(CancellationToken::is_cancelled) {
            return Err(SourceError::cancelled_default());
        }
        match effective_stop {
            Some(token) => {
                tokio::select! {
                    _ = token.cancelled() => return Err(SourceError::cancelled_default()),
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
            }
            None => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }

    if effective_stop.is_some_and(CancellationToken::is_cancelled) {
        return Err(SourceError::cancelled_default());
    }
    Ok(())
}

/// Result of a completed [`stream_http_download`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamDownloadResult {
    pub path: PathBuf,
    pub resumed: bool,
    pub bytes_written: u64,
    pub sha1: Option<String>,
    pub md5: Option<String>,
    pub crc32: Option<String>,
}

/// Result of validating or finalizing a staged candidate artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizeResult {
    pub path: PathBuf,
    pub size: u64,
    pub sha1: Option<String>,
    pub crc32: Option<String>,
    pub md5: Option<String>,
}

/// Options controlling [`stream_http_download`].
pub struct StreamOptions<'a> {
    pub client: Option<&'a HttpClient>,
    pub event_bus: Option<&'a EventBus>,
    pub event_game: Option<&'a str>,
    pub item_id: Option<&'a str>,
    pub source_name: &'a str,
    pub expected_size: Option<u64>,
    pub stop_token: Option<&'a CancellationToken>,
    pub pause_flag: Option<&'a AtomicBool>,
    pub progress: Option<ProgressCallback>,
    pub need_sha1: bool,
    pub need_md5: bool,
    pub need_crc32: bool,
    pub url_policy: Option<&'a UrlPolicy>,
    pub extra_headers: Vec<(String, String)>,
    pub timeout: Duration,
}

impl<'a> StreamOptions<'a> {
    pub fn new(source_name: &'a str) -> Self {
        Self {
            client: None,
            event_bus: None,
            event_game: None,
            item_id: None,
            source_name,
            expected_size: None,
            stop_token: None,
            pause_flag: None,
            progress: None,
            need_sha1: false,
            need_md5: false,
            need_crc32: false,
            url_policy: None,
            extra_headers: Vec::new(),
            timeout: Duration::from_secs(60),
        }
    }

    pub fn with_client(mut self, client: &'a HttpClient) -> Self {
        self.client = Some(client);
        self
    }

    pub fn with_expected_size(mut self, size: Option<u64>) -> Self {
        self.expected_size = size;
        self
    }

    pub fn with_progress(mut self, progress: Option<ProgressCallback>) -> Self {
        self.progress = progress;
        self
    }

    pub fn with_url_policy(mut self, policy: &'a UrlPolicy) -> Self {
        self.url_policy = Some(policy);
        self
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_hashes(mut self, sha1: bool, md5: bool, crc32: bool) -> Self {
        self.need_sha1 = sha1;
        self.need_md5 = md5;
        self.need_crc32 = crc32;
        self
    }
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

/// Validate a downloaded or staged artifact without moving it.
pub fn validate_candidate_file(
    path: &Path,
    candidate: &DownloadCandidate,
    label: &str,
) -> SourceResult<FinalizeResult> {
    let link_meta = fs::symlink_metadata(path).map_err(|err| {
        SourceError::permanent(format!("{label} file cannot be inspected: {err}"))
    })?;
    if is_symlink_or_reparse(&link_meta) {
        return Err(SourceError::permanent(
            "candidate file is a link or reparse point",
        ));
    }
    if !link_meta.is_file() {
        return Err(SourceError::permanent(
            "candidate payload is not a regular file",
        ));
    }
    let resolved = fs::canonicalize(path)
        .map_err(|err| SourceError::permanent(format!("{label} file cannot be resolved: {err}")))?;
    let meta = fs::metadata(&resolved).map_err(|err| {
        SourceError::permanent(format!("{label} file metadata unavailable: {err}"))
    })?;
    if !meta.is_file() {
        return Err(SourceError::permanent(
            "candidate payload is not a regular file",
        ));
    }

    let size = meta.len();
    if let Some(expected_size) = candidate.expected_size
        && size != expected_size
    {
        return Err(SourceError::permanent(format!(
            "{label} size mismatch: expected {expected_size}, got {size}"
        )));
    }

    let expected_md5 = candidate
        .extra
        .get("artifact_md5")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());

    let need_sha1 = candidate
        .expected_sha1
        .as_deref()
        .is_some_and(|s| !s.is_empty());
    let need_crc32 = candidate
        .expected_crc32
        .as_deref()
        .is_some_and(|s| !s.is_empty());
    let need_md5 = expected_md5.is_some();

    let (actual_sha1, actual_md5, actual_crc32) = if need_sha1 || need_crc32 || need_md5 {
        let hashes = hash_file(&resolved, need_sha1, need_md5, need_crc32).map_err(|err| {
            SourceError::permanent(format!("{label} hash computation failed: {err}"))
        })?;
        (
            (!hashes.sha1.is_empty()).then_some(hashes.sha1),
            (!hashes.md5.is_empty()).then_some(hashes.md5),
            (!hashes.crc32.is_empty()).then_some(hashes.crc32),
        )
    } else {
        (None, None, None)
    };

    if let Some(expected) = candidate.expected_sha1.as_deref().filter(|s| !s.is_empty())
        && actual_sha1.as_deref() != Some(expected.to_ascii_lowercase().as_str())
    {
        return Err(SourceError::permanent(format!("{label} SHA1 mismatch")));
    }
    if let Some(expected) = candidate
        .expected_crc32
        .as_deref()
        .filter(|s| !s.is_empty())
        && actual_crc32.as_deref() != Some(expected.to_ascii_lowercase().as_str())
    {
        return Err(SourceError::permanent(format!("{label} CRC32 mismatch")));
    }
    if let Some(expected) = expected_md5.as_deref()
        && actual_md5.as_deref() != Some(expected)
    {
        return Err(SourceError::permanent(format!("{label} MD5 mismatch")));
    }

    Ok(FinalizeResult {
        path: resolved,
        size,
        sha1: actual_sha1,
        crc32: actual_crc32,
        md5: actual_md5,
    })
}

fn atomic_move_no_clobber(src: &Path, dst: &Path) -> std::io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            let parent = dst.parent().ok_or(rename_err)?;
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            let mut reader = fs::File::open(src)?;
            std::io::copy(&mut reader, tmp.as_file_mut())?;
            tmp.as_file_mut().sync_all()?;
            tmp.persist_noclobber(dst).map_err(|e| e.error)?;
            let _ = fs::remove_file(src);
            Ok(())
        }
    }
}

/// Validate a staged artifact inside `staging_root` and atomically promote it to
/// `target_dir` without clobbering any existing different file.
pub fn finalize_staged_candidate(
    staged_path: &Path,
    staging_root: &Path,
    target_dir: &Path,
    candidate: &DownloadCandidate,
    label: &str,
) -> SourceResult<FinalizeResult> {
    let root = fs::canonicalize(staging_root).map_err(|err| {
        SourceError::permanent(format!("{label} staging root unavailable: {err}"))
    })?;
    let resolved = ensure_contained(&root, staged_path).map_err(|_| {
        SourceError::permanent(format!("{label} file escapes its private directory"))
    })?;

    let validated = validate_candidate_file(&resolved, candidate, label)?;

    let raw_name = &candidate.filename;
    let has_sep = raw_name.contains('/') || raw_name.contains('\\');
    let valid_basename = !raw_name.is_empty()
        && !has_sep
        && raw_name != "."
        && raw_name != ".."
        && Path::new(raw_name).file_name() == Some(OsStr::new(raw_name));
    if !valid_basename {
        let err_prefix = if label == "staged torrent" {
            "torrent"
        } else {
            label
        };
        return Err(SourceError::permanent(format!(
            "{err_prefix} filename contains a path"
        )));
    }

    fs::create_dir_all(target_dir).map_err(|err| {
        SourceError::permanent(format!("{label} failed to create target directory: {err}"))
    })?;
    let safe_name = sanitize_filename_for_dir(raw_name, Some(target_dir));
    let destination = target_dir.join(&safe_name);

    if destination.exists() {
        let dst_canon = fs::canonicalize(&destination).ok();
        if dst_canon.as_deref() != Some(validated.path.as_path()) {
            return Err(SourceError::permanent(format!(
                "refusing to overwrite existing file: {safe_name}"
            )));
        }
    }

    let same_path = fs::canonicalize(&destination)
        .ok()
        .is_some_and(|canon| canon == validated.path);
    if !same_path {
        atomic_move_no_clobber(&validated.path, &destination).map_err(|err| {
            SourceError::permanent(format!("{label} atomic finalize failed: {err}"))
        })?;
        move_transfer_hashes(&validated.path, &destination);
    }

    if validated.sha1.is_some() || validated.md5.is_some() || validated.crc32.is_some() {
        let base = pop_transfer_hashes(&destination)
            .map(|(_, h)| h)
            .unwrap_or_default();
        let merged = FileHashes {
            sha1: validated.sha1.clone().unwrap_or(base.sha1),
            md5: validated.md5.clone().unwrap_or(base.md5),
            crc32: validated.crc32.clone().unwrap_or(base.crc32),
        };
        stash_transfer_hashes(&destination, validated.size, merged);
    }

    Ok(FinalizeResult {
        path: destination,
        size: validated.size,
        sha1: validated.sha1,
        crc32: validated.crc32,
        md5: validated.md5,
    })
}

fn part_path_for(final_path: &Path) -> PathBuf {
    let mut os = final_path.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

fn parse_content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

fn parse_content_range(raw: &str) -> Option<(u64, u64, Option<u64>)> {
    let caps = CONTENT_RANGE_RE.captures(raw.trim())?;
    let start: u64 = caps.get(1)?.as_str().parse().ok()?;
    let end: u64 = caps.get(2)?.as_str().parse().ok()?;
    let total_str = caps.get(3)?.as_str();
    let total = if total_str == "*" {
        None
    } else {
        Some(total_str.parse::<u64>().ok()?)
    };
    if end < start || total.is_some_and(|t| end >= t) {
        return None;
    }
    Some((start, end, total))
}

fn parse_unsatisfied_range_total(raw: &str) -> Option<u64> {
    let caps = UNSATISFIED_RANGE_RE.captures(raw.trim())?;
    caps.get(1)?.as_str().parse::<u64>().ok()
}

fn parse_retry_after(headers: &HeaderMap) -> Option<f64> {
    let raw = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    raw.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

fn is_cross_origin(from: &Url, to: &Url) -> bool {
    let from_host = from.host_str().map(str::to_ascii_lowercase);
    let to_host = to.host_str().map(str::to_ascii_lowercase);
    from_host != to_host
        || from.port_or_known_default() != to.port_or_known_default()
        || from.scheme() != to.scheme()
}

fn strip_sensitive_headers(headers: &mut HeaderMap) {
    headers.remove(header::AUTHORIZATION);
    headers.remove(header::PROXY_AUTHORIZATION);
    headers.remove(header::COOKIE);
}

async fn send_streaming_get(
    client: &HttpClient,
    url: &str,
    headers: HeaderMap,
    policy: &UrlPolicy,
    source_name: &str,
    stop_token: Option<&CancellationToken>,
) -> SourceResult<reqwest::Response> {
    let mut current_url = policy.validate(url)?;
    let mut current_headers = headers;

    for _ in 0..MAX_METADATA_REDIRECTS {
        if stop_token.is_some_and(CancellationToken::is_cancelled) {
            return Err(SourceError::cancelled_default());
        }

        current_url = policy.validate(current_url.as_str())?;
        client
            .rate_limiter()
            .wait_for_slot(current_url.as_str(), source_name, stop_token, true)
            .await?;

        let req = client
            .inner()
            .request(Method::GET, current_url.clone())
            .headers(current_headers.clone());

        let resp_res = match stop_token {
            Some(token) => {
                tokio::select! {
                    _ = token.cancelled() => return Err(SourceError::cancelled_default()),
                    res = req.send() => res,
                }
            }
            None => req.send().await,
        };

        let resp = resp_res.map_err(|err| {
            let kind = if err.is_timeout() {
                "timeout"
            } else if err.is_connect() {
                "connect"
            } else {
                "transport"
            };
            SourceError::unavailable(format!("{source_name} download error ({kind})"))
        })?;

        let status = resp.status();
        client
            .rate_limiter()
            .record_status(current_url.as_str(), status.as_u16());

        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            let location = resp
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    SourceError::permanent(format!("{source_name} redirect has no destination"))
                })?;
            let next_url = current_url.join(location).map_err(|_| {
                SourceError::permanent(format!("{source_name} redirect URL is invalid"))
            })?;
            let validated_next = policy.validate(next_url.as_str())?;
            if is_cross_origin(&current_url, &validated_next) {
                strip_sensitive_headers(&mut current_headers);
            }
            current_url = validated_next;
            continue;
        }

        return Ok(resp);
    }

    Err(SourceError::permanent(format!(
        "{source_name} too many redirects"
    )))
}

/// Stream an HTTP URL through a `.part` file with Range resume, streaming hashing,
/// throttled progress events, pause/cancel support, and atomic finalization.
pub async fn stream_http_download(
    url: &str,
    final_path: &Path,
    opts: StreamOptions<'_>,
) -> SourceResult<StreamDownloadResult> {
    let ctx_stop = if opts.stop_token.is_none() {
        active_stop_token()
    } else {
        None
    };
    let effective_stop = opts.stop_token.or(ctx_stop.as_ref());

    let ctx_pause = if opts.pause_flag.is_none() {
        active_pause_flag()
    } else {
        None
    };
    let effective_pause = opts.pause_flag.or(ctx_pause.as_deref());

    let ctx_bus = if opts.event_bus.is_none() {
        active_event_bus()
    } else {
        None
    };
    let effective_bus = opts.event_bus.or(ctx_bus.as_ref());

    let ctx_game = if opts.event_game.is_none() {
        active_event_game()
    } else {
        None
    };
    let fallback_name = final_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("download")
        .to_string();
    let event_game_name = opts
        .event_game
        .or(ctx_game.as_deref())
        .unwrap_or(&fallback_name);

    let ctx_item_id = if opts.item_id.is_none() {
        active_item_id()
    } else {
        None
    };
    let effective_item_id = opts.item_id.map(str::to_string).or(ctx_item_id);

    let (mut need_sha1, mut need_md5, mut need_crc32) =
        (opts.need_sha1, opts.need_md5, opts.need_crc32);
    if !(need_sha1 || need_md5 || need_crc32)
        && let Some((w_sha1, w_md5, w_crc32)) = active_wanted_hashes()
    {
        need_sha1 = w_sha1;
        need_md5 = w_md5;
        need_crc32 = w_crc32;
    }

    if effective_stop.is_some_and(CancellationToken::is_cancelled) {
        return Err(SourceError::cancelled_default());
    }
    wait_if_paused(effective_pause, effective_stop).await?;

    if let Some(parent) = final_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| {
            SourceError::permanent(format!(
                "{} failed to create download directory: {err}",
                opts.source_name
            ))
        })?;
    }

    let part_path = part_path_for(final_path);
    let owned_client = if opts.client.is_none() {
        Some(HttpClient::with_config(
            opts.timeout,
            Arc::clone(default_rate_limiter()),
        )?)
    } else {
        None
    };
    let active_client = opts
        .client
        .or(owned_client.as_ref())
        .expect("http client initialized");
    let default_policy = UrlPolicy::Unrestricted;
    let active_policy = opts.url_policy.unwrap_or(&default_policy);

    let mut base_headers = HeaderMap::new();
    base_headers.insert(header::USER_AGENT, HeaderValue::from_static(USER_AGENT));
    for (k, v) in &opts.extra_headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            base_headers.insert(name, val);
        }
    }

    let mut downloaded: u64 = 0;
    let mut resumed = false;
    let mut expected_total: Option<u64> = opts.expected_size;
    let mut computed_hashes: Option<FileHashes> = None;

    for attempt_416 in 0..2 {
        if effective_stop.is_some_and(CancellationToken::is_cancelled) {
            return Err(SourceError::cancelled_default());
        }
        wait_if_paused(effective_pause, effective_stop).await?;

        let mut resume_from = fs::metadata(&part_path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .unwrap_or(0);

        if let Some(exp) = opts.expected_size
            && resume_from > exp
        {
            let _ = fs::remove_file(&part_path);
            resume_from = 0;
        }

        let mut req_headers = base_headers.clone();
        let range_requested = resume_from > 0;
        if range_requested && let Ok(val) = HeaderValue::from_str(&format!("bytes={resume_from}-"))
        {
            req_headers.insert(header::RANGE, val);
        }

        let mut resp = send_streaming_get(
            active_client,
            url,
            req_headers,
            active_policy,
            opts.source_name,
            effective_stop,
        )
        .await?;

        let status = resp.status();
        let resp_headers = resp.headers().clone();

        if status == StatusCode::TOO_MANY_REQUESTS {
            let retry_after = parse_retry_after(&resp_headers).unwrap_or(60.0);
            if let Some(bus) = effective_bus {
                bus.emit(DownloadEvent::RateLimit {
                    source: opts.source_name.to_string(),
                    retry_after,
                });
            }
            return Err(SourceError::with_retry_after(
                format!("{} HTTP 429", opts.source_name),
                retry_after,
            ));
        }

        if status == StatusCode::RANGE_NOT_SATISFIABLE && range_requested {
            let unsatisfied_total = resp_headers
                .get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_unsatisfied_range_total);
            if let Some(total) = unsatisfied_total
                && total == resume_from
            {
                downloaded = resume_from;
                resumed = true;
                expected_total = Some(total);
                break;
            }
            let _ = fs::remove_file(&part_path);
            if attempt_416 == 0 {
                continue;
            }
            return Err(SourceError::permanent(format!(
                "{} HTTP 416 Range Not Satisfiable",
                opts.source_name
            )));
        }

        let append_mode;
        let mut range_total: Option<u64> = None;

        if status == StatusCode::PARTIAL_CONTENT && range_requested {
            let parsed_range = resp_headers
                .get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range);
            let Some((start, _end, total)) = parsed_range else {
                return Err(SourceError::permanent(format!(
                    "{} returned invalid Content-Range for resume",
                    opts.source_name
                )));
            };
            if start != resume_from {
                return Err(SourceError::permanent(format!(
                    "{} returned mismatched Content-Range start ({start} != {resume_from})",
                    opts.source_name
                )));
            }
            append_mode = true;
            resumed = true;
            downloaded = resume_from;
            range_total = total;
        } else if status == StatusCode::OK {
            // Server ignored Range or fresh download: truncate cleanly from 0.
            append_mode = false;
            resumed = false;
            downloaded = 0;
        } else {
            let retry_after = parse_retry_after(&resp_headers);
            let retryable = status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::TOO_MANY_REQUESTS
                || status.is_server_error();
            return Err(SourceError {
                message: format!("{} HTTP {}", opts.source_name, status.as_u16()),
                retryable,
                retry_after,
                cancelled: false,
                cloudflare_blocked: false,
            });
        }

        let content_type = resp_headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let is_html_target = final_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"));
        if content_type.to_ascii_lowercase().contains("text/html") && !is_html_target {
            return Err(SourceError::permanent(format!(
                "{} returned HTML page instead of file content",
                opts.source_name
            )));
        }

        let content_length = parse_content_length(&resp_headers);
        let total_bytes: Option<u64> = if status == StatusCode::PARTIAL_CONTENT {
            expected_total =
                range_total.or_else(|| content_length.map(|cl| resume_from.saturating_add(cl)));
            expected_total.or(opts.expected_size)
        } else {
            expected_total = content_length.or(opts.expected_size);
            expected_total
        };

        let compute_hashes = !resumed && (need_sha1 || need_md5 || need_crc32);
        let mut hasher =
            compute_hashes.then(|| StreamHasher::new(need_sha1, need_md5, need_crc32, None));

        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(append_mode)
            .truncate(!append_mode)
            .open(&part_path)
            .await
            .map_err(|err| {
                SourceError::permanent(format!(
                    "{} failed to open .part file: {err}",
                    opts.source_name
                ))
            })?;

        let mut last_emit = Instant::now();
        let mut last_emit_bytes = downloaded;
        let total_for_event = total_bytes.unwrap_or(0);

        loop {
            if effective_stop.is_some_and(CancellationToken::is_cancelled) {
                let _ = file.flush().await;
                return Err(SourceError::cancelled_default());
            }
            wait_if_paused(effective_pause, effective_stop).await?;

            let chunk_res = match effective_stop {
                Some(token) => {
                    tokio::select! {
                        _ = token.cancelled() => {
                            let _ = file.flush().await;
                            return Err(SourceError::cancelled_default());
                        }
                        res = resp.chunk() => res,
                    }
                }
                None => resp.chunk().await,
            };

            let chunk_opt = chunk_res.map_err(|err| {
                SourceError::unavailable(format!(
                    "{} download stream error: {err}",
                    opts.source_name
                ))
            })?;

            let Some(chunk) = chunk_opt else {
                break;
            };
            if chunk.is_empty() {
                continue;
            }

            file.write_all(&chunk).await.map_err(|err| {
                SourceError::permanent(format!("{} file write error: {err}", opts.source_name))
            })?;

            if let Some(h) = &mut hasher {
                let _ = h.update(&chunk);
            }
            downloaded = downloaded.saturating_add(chunk.len() as u64);

            let now = Instant::now();
            if now.duration_since(last_emit) >= PROGRESS_INTERVAL
                || downloaded.saturating_sub(last_emit_bytes) >= PROGRESS_MIN_BYTES
            {
                if let Some(bus) = effective_bus {
                    bus.emit(DownloadEvent::GameBytes {
                        game: event_game_name.to_string(),
                        downloaded,
                        total: total_for_event,
                        item_id: effective_item_id.clone(),
                        speed_bps: None,
                        eta_seconds: None,
                        seeds: None,
                        peers: None,
                    });
                }
                if let Some(cb) = &opts.progress {
                    cb(downloaded, total_for_event);
                }
                last_emit = now;
                last_emit_bytes = downloaded;
            }
        }

        file.flush().await.map_err(|err| {
            SourceError::permanent(format!("{} file flush error: {err}", opts.source_name))
        })?;
        drop(file);

        // Always emit final progress update when bytes changed since last emit.
        if downloaded != last_emit_bytes {
            if let Some(bus) = effective_bus {
                bus.emit(DownloadEvent::GameBytes {
                    game: event_game_name.to_string(),
                    downloaded,
                    total: total_for_event,
                    item_id: effective_item_id.clone(),
                    speed_bps: None,
                    eta_seconds: None,
                    seeds: None,
                    peers: None,
                });
            }
            if let Some(cb) = &opts.progress {
                cb(downloaded, total_for_event);
            }
        }

        computed_hashes = hasher.map(StreamHasher::finish);
        break;
    }

    if effective_stop.is_some_and(CancellationToken::is_cancelled) {
        return Err(SourceError::cancelled_default());
    }

    if let Some(exp) = expected_total
        && exp > 0
        && downloaded != exp
    {
        return Err(SourceError::unavailable(format!(
            "{} incomplete download: got {downloaded} of {exp} bytes",
            opts.source_name
        )));
    }
    if let Some(exp) = opts.expected_size
        && exp > 0
        && downloaded != exp
    {
        return Err(SourceError::unavailable(format!(
            "{} size mismatch: got {downloaded} of {exp} bytes",
            opts.source_name
        )));
    }

    fs::rename(&part_path, final_path).map_err(|err| {
        SourceError::permanent(format!("{} atomic replace failed: {err}", opts.source_name))
    })?;

    let (sha1, md5, crc32) = if let Some(hashes) = computed_hashes {
        let s = (!hashes.sha1.is_empty()).then(|| hashes.sha1.clone());
        let m = (!hashes.md5.is_empty()).then(|| hashes.md5.clone());
        let c = (!hashes.crc32.is_empty()).then(|| hashes.crc32.clone());
        stash_transfer_hashes(final_path, downloaded, hashes);
        (s, m, c)
    } else {
        (None, None, None)
    };

    Ok(StreamDownloadResult {
        path: final_path.to_path_buf(),
        resumed,
        bytes_written: downloaded,
        sha1,
        md5,
        crc32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(String, usize) -> Vec<u8> + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let counter = Arc::new(AtomicUsize::new(0));
        let handle = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
                let idx = counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let resp = h(req, idx);
                    let _ = socket.write_all(&resp).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn stream_http_download_resumes_206_and_stashes_hashes_on_fresh() {
        let payload = b"0123456789abcdef".to_vec();
        let p_clone = payload.clone();
        let (base, handle) = spawn_server(move |req, _| {
            if req.contains("Range: bytes=6-") || req.contains("range: bytes=6-") {
                let tail = &p_clone[6..];
                let mut out = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 6-{}/{}\r\nContent-Length: {}\r\n\r\n",
                    p_clone.len() - 1,
                    p_clone.len(),
                    tail.len()
                )
                .into_bytes();
                out.extend_from_slice(tail);
                out
            } else {
                let mut out = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                    p_clone.len()
                )
                .into_bytes();
                out.extend_from_slice(&p_clone);
                out
            }
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let final_path = dir.path().join("rom.bin");
        let part_path = part_path_for(&final_path);
        fs::write(&part_path, &payload[..6]).unwrap();

        let res = stream_http_download(
            &format!("{base}/rom.bin"),
            &final_path,
            StreamOptions::new("test").with_hashes(true, false, true),
        )
        .await
        .unwrap();

        assert!(res.resumed);
        assert_eq!(res.bytes_written, payload.len() as u64);
        assert_eq!(fs::read(&final_path).unwrap(), payload);
        assert!(!part_path.exists());

        // Fresh download computes and stashes hashes inside TransferContext.
        let fresh_path = dir.path().join("fresh.bin");
        let ctx = TransferContext::new();
        let (fresh_res, stashed) = with_transfer_context(ctx, async {
            let r = stream_http_download(
                &format!("{base}/fresh.bin"),
                &fresh_path,
                StreamOptions::new("test").with_hashes(true, true, true),
            )
            .await
            .unwrap();
            let s = pop_transfer_hashes(&fresh_path);
            (r, s)
        })
        .await;
        assert!(!fresh_res.resumed);
        assert!(fresh_res.sha1.is_some());
        assert!(stashed.is_some());

        handle.abort();
    }

    #[tokio::test]
    async fn stream_http_download_truncates_when_server_returns_200_instead_of_206() {
        let payload = b"full-replacement-body".to_vec();
        let p_clone = payload.clone();
        let (base, handle) = spawn_server(move |_, _| {
            let mut out = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                p_clone.len()
            )
            .into_bytes();
            out.extend_from_slice(&p_clone);
            out
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let final_path = dir.path().join("game.bin");
        fs::write(part_path_for(&final_path), b"stale-prefix").unwrap();

        let res = stream_http_download(
            &format!("{base}/game.bin"),
            &final_path,
            StreamOptions::new("test"),
        )
        .await
        .unwrap();

        assert!(!res.resumed);
        assert_eq!(fs::read(&final_path).unwrap(), payload);
        handle.abort();
    }

    #[tokio::test]
    async fn stream_http_download_handles_416_complete_and_retry() {
        let payload = b"retry-after-416".to_vec();
        let p_clone = payload.clone();
        let (base, handle) = spawn_server(move |req, _| {
            if req.contains("complete.bin") {
                b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */5\r\nContent-Length: 0\r\n\r\n".to_vec()
            } else if req.to_ascii_lowercase().contains("range:") {
                b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */15\r\nContent-Length: 0\r\n\r\n".to_vec()
            } else {
                let mut out = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                    p_clone.len()
                )
                .into_bytes();
                out.extend_from_slice(&p_clone);
                out
            }
        })
        .await;

        let dir = tempfile::tempdir().unwrap();

        // Case 1: resume_from == total -> treated as complete.
        let complete_path = dir.path().join("complete.bin");
        fs::write(part_path_for(&complete_path), b"12345").unwrap();
        let res1 = stream_http_download(
            &format!("{base}/complete.bin"),
            &complete_path,
            StreamOptions::new("test"),
        )
        .await
        .unwrap();
        assert!(res1.resumed);
        assert_eq!(fs::read(&complete_path).unwrap(), b"12345");

        // Case 2: corrupt oversized part -> clears and retries from 0.
        let retry_path = dir.path().join("retry.bin");
        fs::write(
            part_path_for(&retry_path),
            b"way-too-long-corrupt-part-data",
        )
        .unwrap();
        let res2 = stream_http_download(
            &format!("{base}/retry.bin"),
            &retry_path,
            StreamOptions::new("test"),
        )
        .await
        .unwrap();
        assert!(!res2.resumed);
        assert_eq!(fs::read(&retry_path).unwrap(), payload);

        handle.abort();
    }

    #[tokio::test]
    async fn stream_http_download_outlives_metadata_timeout_while_progressing() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let chunks = [b"aaaa".as_slice(), b"bbbb".as_slice(), b"cccc".as_slice()];
            let mut head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                chunks.iter().map(|c| c.len()).sum::<usize>()
            )
            .into_bytes();
            let _ = socket.write_all(&head).await;
            head.clear();
            for chunk in chunks {
                let _ = socket.write_all(chunk).await;
                let _ = socket.flush().await;
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
            let _ = socket.shutdown().await;
        });

        let client = HttpClient::with_config(
            Duration::from_millis(100),
            Arc::new(crate::http::HostRateLimiter::new(Duration::ZERO)),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let final_path = dir.path().join("slow.bin");
        let res = stream_http_download(
            &format!("http://{addr}/slow.bin"),
            &final_path,
            StreamOptions::new("test").with_client(&client),
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&final_path).unwrap(), b"aaaabbbbcccc");
        assert_eq!(res.bytes_written, 12);
        handle.abort();
    }

    #[tokio::test]
    async fn stream_http_download_preserves_part_on_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let final_path = dir.path().join("cancel.bin");
        let part_path = part_path_for(&final_path);
        fs::write(&part_path, b"partial").unwrap();

        let token = CancellationToken::new();
        token.cancel();

        let mut opts = StreamOptions::new("test");
        opts.stop_token = Some(&token);
        let err = stream_http_download("http://127.0.0.1:9/cancel.bin", &final_path, opts)
            .await
            .unwrap_err();
        assert!(err.cancelled);
        assert!(part_path.exists());
        assert!(!final_path.exists());
    }

    #[test]
    fn finalize_staged_candidate_enforces_security_contracts() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let target = dir.path().join("target");
        let outside = dir.path().join("outside.bin");
        fs::create_dir_all(&staging).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(&outside, b"outside").unwrap();

        let staged = staging.join("game.rom");
        fs::write(&staged, b"hello rom").unwrap();
        let hashes = hash_file(&staged, true, false, true).unwrap();

        // Escape check.
        let mut cand = DownloadCandidate::new("http://x/game.rom", "game.rom", "test");
        cand.expected_size = Some(9);
        cand.expected_sha1 = Some(hashes.sha1.clone());
        let err = finalize_staged_candidate(&outside, &staging, &target, &cand, "staged torrent")
            .unwrap_err();
        assert!(err.message.contains("escapes"));

        // Path traversal filename check.
        let mut bad_name = cand.clone();
        bad_name.filename = "../evil.rom".to_string();
        let err =
            finalize_staged_candidate(&staged, &staging, &target, &bad_name, "staged torrent")
                .unwrap_err();
        assert!(err.message.contains("contains a path"));

        // No-clobber check.
        fs::write(target.join("game.rom"), b"existing").unwrap();
        let err = finalize_staged_candidate(&staged, &staging, &target, &cand, "staged torrent")
            .unwrap_err();
        assert!(err.message.contains("refusing to overwrite"));

        // Clean promote check.
        fs::remove_file(target.join("game.rom")).unwrap();
        let fin =
            finalize_staged_candidate(&staged, &staging, &target, &cand, "staged torrent").unwrap();
        assert_eq!(fin.path, target.join("game.rom"));
        assert_eq!(fin.size, 9);
        assert!(!staged.exists());
        assert_eq!(fs::read(&fin.path).unwrap(), b"hello rom");
    }
}
