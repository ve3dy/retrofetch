//! Minerva / Myrient HTTP directory index source adapter.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use regex::Regex;
use reqwest::Method;
use scraper::{ElementRef, Html, Selector};
use tokio::sync::Mutex;
use url::Url;

use retrofetch_core::catalog::{CatalogEntry, CatalogFile, build_catalog};
use retrofetch_core::config::ConsoleEntry;
use retrofetch_core::sanitize::sanitize_filename_for_dir;

use crate::http::{HttpClient, RequestOptions, UrlPolicy, host_matches};
use crate::transfer::{
    StreamOptions, active_event_bus, active_pause_flag, active_stop_token, stream_http_download,
};
use crate::types::{
    BoxFuture, DownloadCandidate, DownloadSource, ProgressCallback, SourceAdapter, SourceError,
    SourceResult,
};

pub const SOURCE_NAME: &str = "minerva_http";
pub const DEFAULT_BASE_URL: &str = "https://minerva-archive.org/browse/";
pub const DEFAULT_ALLOWED_HOSTS: &[&str] = &["minerva-archive.org", "myrient.erista.me"];

const MAX_CATALOG_FILES: usize = 20_000;
const MAX_CATALOG_PAGES: usize = 200;
const MAX_CONCURRENT_SUBDIRS: usize = 4;
const MAX_DIRECTORY_BYTES: usize = 32 * 1024 * 1024;

const ARCHIVE_SUFFIXES: &[&str] = &[".zip", ".7z", ".rar"];
const FALLBACK_FILE_SUFFIXES: &[&str] = &[
    ".7z", ".zip", ".rar", ".iso", ".chd", ".rvz", ".wbfs", ".bin", ".cue", ".nes", ".sfc", ".smc",
    ".gb", ".gbc", ".gba", ".vb",
];

const DEFAULT_REGION_PRIORITY: &[&str] = &["USA", "World", "Europe", "Japan"];
const DEFAULT_EXCLUDE_KEYWORDS: &[&str] = &[
    "(Beta)",
    "(Proto)",
    "(Demo)",
    "(Sample)",
    "(Kiosk)",
    "(Trade Demo)",
];

/// Matches Python `urllib.parse.quote(s, safe="")` (RFC 3986 unreserved characters).
const STRICT_SEGMENT_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Matches Python `urllib.parse.quote(s, safe="/")`.
const SLASH_SAFE_ENCODE_SET: &AsciiSet = &STRICT_SEGMENT_ENCODE_SET.remove(b'/');

static SIZE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?P<num>\d+(?:\.\d+)?)\s*(?P<unit>B|KiB|MiB|GiB|KB|MB|GB)")
        .expect("valid SIZE_RE")
});
static ANCHOR_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("a[href]").expect("valid ANCHOR_SELECTOR"));
static SPAN_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("span").expect("valid SPAN_SELECTOR"));

#[derive(Debug, Clone)]
struct DirectoryEntry {
    name: String,
    url: String,
    size: Option<u64>,
    is_dir: bool,
}

#[derive(Debug, Default)]
struct CatalogCache {
    entries: HashMap<Vec<String>, Vec<(String, CatalogEntry)>>,
    index: HashMap<Vec<String>, HashMap<String, (String, CatalogEntry)>>,
}

/// Extract ordered, deduplicated Minerva collection roots from a `ConsoleEntry`.
pub fn effective_minerva_paths(console_entry: &ConsoleEntry) -> Vec<String> {
    let Some(primary_raw) = console_entry.minerva_path.as_deref() else {
        return Vec::new();
    };
    let primary = primary_raw.trim().trim_matches('/');
    if primary.is_empty() {
        return Vec::new();
    }
    let mut roots = vec![primary.to_string()];
    for value in &console_entry.minerva_paths {
        let root = value.trim().trim_matches('/');
        if !root.is_empty() && !roots.iter().any(|existing| existing == root) {
            roots.push(root.to_string());
        }
    }
    roots
}

/// Percent-encode a single path segment using RFC 3986 unreserved characters.
pub(crate) fn quote_path_segment(segment: &str) -> String {
    utf8_percent_encode(segment, STRICT_SEGMENT_ENCODE_SET).to_string()
}

/// Build a `UrlPolicy` from a configured base URL and default allowed host list.
pub(crate) fn url_policy_for_base_url(base_url: &str, default_hosts: &[&str]) -> UrlPolicy {
    let mut hosts: Vec<String> = default_hosts.iter().map(|h| (*h).to_string()).collect();
    if let Ok(parsed) = Url::parse(base_url) {
        if let Some(host) = parsed.host_str() {
            let host_lc = host.to_ascii_lowercase();
            let refs: Vec<&str> = hosts.iter().map(String::as_str).collect();
            if !host_matches(&host_lc, &refs) {
                hosts.push(host_lc);
            }
        }
        if parsed.scheme() == "http" {
            return UrlPolicy::AllowHttpForHosts(hosts);
        }
    }
    UrlPolicy::StrictHttps(hosts)
}

/// Sanitize `filename` for `dest_dir` and verify path containment.
pub(crate) fn safe_dest_path(
    dest_dir: &Path,
    filename: &str,
    source_name: &str,
) -> SourceResult<PathBuf> {
    let normalized = filename.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or("");
    let safe = sanitize_filename_for_dir(base, Some(dest_dir));
    if safe.is_empty() || safe == "." || safe == ".." || safe.contains('/') || safe.contains('\\') {
        return Err(SourceError::permanent(format!(
            "{source_name} unsafe download filename"
        )));
    }
    let root = std::path::absolute(dest_dir).unwrap_or_else(|_| dest_dir.to_path_buf());
    let candidate_path = dest_dir.join(&safe);
    let abs_target =
        std::path::absolute(&candidate_path).unwrap_or_else(|_| candidate_path.clone());
    if !abs_target.starts_with(&root) {
        return Err(SourceError::permanent(format!(
            "{source_name} unsafe download filename"
        )));
    }
    Ok(candidate_path)
}

/// Shared multi-file catalog download helper matching Python's `download_catalog_files`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn download_catalog_files(
    candidate: &DownloadCandidate,
    dest_dir: &Path,
    source_name: &str,
    default_url: &str,
    client: &HttpClient,
    url_policy: &UrlPolicy,
    timeout: Duration,
    progress: Option<ProgressCallback>,
) -> SourceResult<PathBuf> {
    tokio::fs::create_dir_all(dest_dir).await.map_err(|_| {
        SourceError::unavailable(format!(
            "{source_name} failed to create destination directory"
        ))
    })?;

    let active_bus = active_event_bus();
    let active_stop = active_stop_token();
    let active_pause = active_pause_flag();

    if let Some(catalog_files) = candidate
        .extra
        .get("catalog_files")
        .and_then(serde_json::Value::as_array)
        && !catalog_files.is_empty()
    {
        let mut first_path: Option<PathBuf> = None;
        let mut seen: HashSet<String> = HashSet::new();
        for raw_file in catalog_files {
            let Some(obj) = raw_file.as_object() else {
                continue;
            };
            let Some(url) = obj.get("url").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(filename) = obj.get("filename").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if !seen.insert(filename.to_string()) {
                continue;
            }
            let size = obj.get("size").and_then(serde_json::Value::as_u64);
            let target = safe_dest_path(dest_dir, filename, source_name)?;
            let mut opts = StreamOptions::new(source_name)
                .with_client(client)
                .with_expected_size(size)
                .with_progress(progress.clone())
                .with_url_policy(url_policy)
                .with_timeout(timeout);
            opts.event_bus = active_bus.as_ref();
            opts.event_game = Some(filename);
            opts.stop_token = active_stop.as_ref();
            opts.pause_flag = active_pause.as_deref();

            let result = stream_http_download(url, &target, opts).await?;
            if first_path.is_none() {
                first_path = Some(result.path);
            }
        }
        if let Some(path) = first_path {
            return Ok(path);
        }
    }

    let final_path = safe_dest_path(dest_dir, &candidate.filename, source_name)?;
    let mut opts = StreamOptions::new(source_name)
        .with_client(client)
        .with_expected_size(candidate.expected_size)
        .with_progress(progress)
        .with_url_policy(url_policy)
        .with_timeout(timeout);
    opts.event_bus = active_bus.as_ref();
    opts.event_game = Some(&candidate.filename);
    opts.stop_token = active_stop.as_ref();
    opts.pause_flag = active_pause.as_deref();

    let result = stream_http_download(default_url, &final_path, opts).await?;
    Ok(result.path)
}

/// Source adapter for Minerva / Myrient HTTP directory listings.
#[derive(Debug, Clone)]
pub struct MinervaHttpSource {
    console_entry: ConsoleEntry,
    minerva_paths: Vec<String>,
    minerva_path: Option<String>,
    extensions: Vec<String>,
    exclude_keywords: Vec<String>,
    base_url: String,
    url_policy: UrlPolicy,
    client: HttpClient,
    timeout: Duration,
    catalog_cache: Arc<Mutex<CatalogCache>>,
}

impl MinervaHttpSource {
    /// Construct a `MinervaHttpSource` targeting the default Minerva browse endpoint.
    pub fn new(console_entry: ConsoleEntry) -> Self {
        let client = HttpClient::new().expect("default HttpClient initialization failed");
        Self::with_client_and_base_url(console_entry, client, DEFAULT_BASE_URL)
    }

    /// Construct a `MinervaHttpSource` with an explicit `HttpClient` and base URL
    /// (used for offline loopback tests or custom mirrors).
    pub fn with_client_and_base_url(
        console_entry: ConsoleEntry,
        client: HttpClient,
        base_url: impl Into<String>,
    ) -> Self {
        let minerva_paths = effective_minerva_paths(&console_entry);
        let minerva_path = minerva_paths.first().cloned();
        let extensions = console_entry.extensions.clone();
        let normalized_base = format!("{}/", base_url.into().trim_end_matches('/'));
        let url_policy = url_policy_for_base_url(&normalized_base, DEFAULT_ALLOWED_HOSTS);
        Self {
            console_entry,
            minerva_paths,
            minerva_path,
            extensions,
            exclude_keywords: DEFAULT_EXCLUDE_KEYWORDS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            base_url: normalized_base,
            url_policy,
            client,
            timeout: Duration::from_secs(30),
            catalog_cache: Arc::new(Mutex::new(CatalogCache::default())),
        }
    }

    pub fn with_exclude_keywords(mut self, keywords: Vec<String>) -> Self {
        self.exclude_keywords = keywords;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn minerva_paths(&self) -> &[String] {
        &self.minerva_paths
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn build_index_url(&self, minerva_path: Option<&str>) -> Option<String> {
        let selected = minerva_path.or(self.minerva_path.as_deref())?;
        let trimmed = selected.trim_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        let quoted_path = trimmed
            .split('/')
            .map(quote_path_segment)
            .collect::<Vec<_>>()
            .join("/");
        let base = Url::parse(&self.base_url).ok()?;
        base.join(&format!("{quoted_path}/"))
            .ok()
            .map(|u| u.to_string())
    }

    fn is_supported_file(&self, name: &str) -> bool {
        let name_lc = name.to_ascii_lowercase();
        if ARCHIVE_SUFFIXES.iter().any(|ext| name_lc.ends_with(ext)) {
            return true;
        }
        if !self.extensions.is_empty() {
            return self.extensions.iter().any(|ext| {
                let dotted = format!(".{}", ext.trim_start_matches('.').to_ascii_lowercase());
                name_lc.ends_with(&dotted)
            });
        }
        FALLBACK_FILE_SUFFIXES
            .iter()
            .any(|ext| name_lc.ends_with(ext))
    }

    async fn fetch_text(&self, url: &str) -> SourceResult<String> {
        let stop = active_stop_token();
        if stop.as_ref().is_some_and(|t| t.is_cancelled()) {
            return Err(SourceError::cancelled_default());
        }
        let mut opts = RequestOptions::metadata(SOURCE_NAME, self.url_policy.clone())
            .require_html(false)
            .max_body_bytes(Some(MAX_DIRECTORY_BYTES));
        opts.timeout = Some(Duration::from_secs(120));
        opts.cancel = stop;
        let resp = self.client.send(Method::GET, url, opts).await?;
        Ok(resp.text())
    }

    fn parse_size(text: &str) -> Option<u64> {
        let last = SIZE_RE.captures_iter(text).last()?;
        let value: f64 = last.name("num")?.as_str().parse().ok()?;
        let unit = last.name("unit")?.as_str().to_ascii_lowercase();
        let multiplier: f64 = match unit.as_str() {
            "b" => 1.0,
            "kb" => 1_000.0,
            "mb" => 1_000_000.0,
            "gb" => 1_000_000_000.0,
            "kib" => 1024.0,
            "mib" => 1024.0 * 1024.0,
            "gib" => 1024.0 * 1024.0 * 1024.0,
            _ => return None,
        };
        if value.is_sign_negative() || !value.is_finite() {
            return None;
        }
        Some((value * multiplier) as u64)
    }

    fn node_text(el: ElementRef<'_>) -> String {
        el.text()
            .collect::<Vec<_>>()
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn context_text(link: ElementRef<'_>) -> String {
        if let Some(parent) = link.parent().and_then(ElementRef::wrap) {
            if let Some(span) = parent.select(&SPAN_SELECTOR).next() {
                return Self::node_text(span);
            }
            if let Some(grandparent) = parent.parent().and_then(ElementRef::wrap) {
                let tag = grandparent.value().name().to_ascii_lowercase();
                if tag == "tr" || tag == "li" {
                    return Self::node_text(grandparent);
                }
            }
        }
        Self::node_text(link)
    }

    fn filename_from_link(href: &str, label: &str, base: &Url) -> String {
        if let Ok(resolved) = base.join(href) {
            if resolved.path().trim_end_matches('/') == "/rom" {
                if let Some((_, name_val)) = resolved.query_pairs().find(|(k, _)| k == "name") {
                    let trimmed = name_val.trim_end_matches('/');
                    let basename = trimmed.rsplit('/').next().unwrap_or(trimmed);
                    return percent_decode_str(basename)
                        .decode_utf8_lossy()
                        .into_owned();
                }
                return percent_decode_str(label.trim())
                    .decode_utf8_lossy()
                    .into_owned();
            }
            let trimmed = resolved.path().trim_end_matches('/');
            if let Some(basename) = trimmed.rsplit('/').next()
                && !basename.is_empty()
            {
                return percent_decode_str(basename)
                    .decode_utf8_lossy()
                    .into_owned();
            }
        }
        percent_decode_str(label.trim())
            .decode_utf8_lossy()
            .into_owned()
    }

    fn parse_directory_html(url: &str, body: &str) -> SourceResult<Vec<DirectoryEntry>> {
        let base = Url::parse(url)
            .map_err(|_| SourceError::permanent("minerva_http invalid directory URL"))?;
        let current_path = format!("{}/", base.path().trim_end_matches('/'));
        let doc = Html::parse_document(body);
        let mut entries = Vec::new();

        for link in doc.select(&ANCHOR_SELECTOR) {
            let Some(raw_href) = link.value().attr("href") else {
                continue;
            };
            let href_trimmed = raw_href.trim();
            if href_trimmed.is_empty()
                || href_trimmed.starts_with('?')
                || href_trimmed == "../"
                || href_trimmed == "/"
            {
                continue;
            }
            let label = Self::node_text(link);
            let name = Self::filename_from_link(href_trimmed, &label, &base);
            if name.is_empty() || name == "." || name == ".." {
                continue;
            }

            let Ok(mut resolved) = base.join(href_trimmed) else {
                continue;
            };
            let is_rom_link = resolved.path().trim_end_matches('/') == "/rom";
            let is_dir = href_trimmed.ends_with('/') && !is_rom_link;

            if is_rom_link {
                let has_name = resolved.query_pairs().any(|(k, _)| k == "name");
                if !has_name {
                    let decoded_path = percent_decode_str(base.path()).decode_utf8_lossy();
                    if let Some((_, after_browse)) = decoded_path.split_once("/browse/") {
                        let browse_path = after_browse.trim_start_matches("./").trim_matches('/');
                        if !browse_path.is_empty() {
                            let full_path = format!("{browse_path}/{name}");
                            let encoded =
                                utf8_percent_encode(&full_path, SLASH_SAFE_ENCODE_SET).to_string();
                            let new_query = match resolved.query() {
                                Some(existing) if !existing.is_empty() => {
                                    format!("{existing}&name={encoded}")
                                }
                                _ => format!("name={encoded}"),
                            };
                            resolved.set_query(Some(&new_query));
                        }
                    }
                }
            }

            if is_dir {
                let entry_path = format!("{}/", resolved.path().trim_end_matches('/'));
                if entry_path == current_path || !entry_path.starts_with(&current_path) {
                    continue;
                }
            }

            let size = if is_dir {
                None
            } else {
                Self::parse_size(&Self::context_text(link))
            };

            entries.push(DirectoryEntry {
                name,
                url: resolved.to_string(),
                size,
                is_dir,
            });
        }
        Ok(entries)
    }

    async fn list_directory(&self, url: &str) -> SourceResult<Vec<DirectoryEntry>> {
        let body = self.fetch_text(url).await?;
        Self::parse_directory_html(url, &body)
    }

    /// List raw catalog files under `base_url` (or this console's primary `minerva_path`).
    pub async fn list_catalog_files(
        &self,
        base_url: Option<&str>,
        include_subdirs: bool,
    ) -> SourceResult<Vec<CatalogFile>> {
        let owned_target;
        let target = match base_url {
            Some(url) => url,
            None => match self.build_index_url(None) {
                Some(url) => {
                    owned_target = url;
                    &owned_target
                }
                None => return Ok(Vec::new()),
            },
        };
        self.list_catalog_files_for_root(target, include_subdirs)
            .await
    }

    async fn list_catalog_files_for_root(
        &self,
        root_url: &str,
        include_subdirs: bool,
    ) -> SourceResult<Vec<CatalogFile>> {
        let root_entries = self.list_directory(root_url).await?;
        let mut subdirs = Vec::new();
        let mut visited: HashSet<String> = HashSet::from([root_url.to_string()]);
        if include_subdirs {
            for entry in &root_entries {
                if entry.is_dir
                    && visited.len() < MAX_CATALOG_PAGES
                    && visited.insert(entry.url.clone())
                {
                    subdirs.push(entry.url.clone());
                }
            }
        }

        let mut subdir_results: HashMap<String, Vec<DirectoryEntry>> = HashMap::new();
        if subdirs.len() > 1 {
            let results: Vec<(String, SourceResult<Vec<DirectoryEntry>>)> =
                stream::iter(subdirs.into_iter().map(|subdir_url| async move {
                    let res = self.list_directory(&subdir_url).await;
                    (subdir_url, res)
                }))
                .buffer_unordered(MAX_CONCURRENT_SUBDIRS)
                .collect()
                .await;
            for (subdir_url, res) in results {
                subdir_results.insert(subdir_url, res?);
            }
        } else if let Some(only) = subdirs.into_iter().next() {
            let entries = self.list_directory(&only).await?;
            subdir_results.insert(only, entries);
        }

        let mut files = Vec::new();
        let mut seen_files: HashSet<(String, String)> = HashSet::new();
        let append_file = |files: &mut Vec<CatalogFile>,
                           seen_files: &mut HashSet<(String, String)>,
                           entry: &DirectoryEntry| {
            if files.len() >= MAX_CATALOG_FILES {
                return;
            }
            if !self.is_supported_file(&entry.name) {
                return;
            }
            let key = (entry.name.to_lowercase(), entry.url.clone());
            if seen_files.insert(key) {
                files.push(CatalogFile {
                    filename: entry.name.clone(),
                    url: entry.url.clone(),
                    size: entry.size,
                });
            }
        };

        for entry in &root_entries {
            if files.len() >= MAX_CATALOG_FILES {
                break;
            }
            if entry.is_dir {
                if let Some(children) = subdir_results.get(&entry.url) {
                    for child in children {
                        if files.len() >= MAX_CATALOG_FILES {
                            break;
                        }
                        if !child.is_dir {
                            append_file(&mut files, &mut seen_files, child);
                        }
                    }
                }
            } else {
                append_file(&mut files, &mut seen_files, entry);
            }
        }
        Ok(files)
    }

    fn effective_priority(&self, region_priority: &[String]) -> Vec<String> {
        if let Some(filter) = &self.console_entry.region_filter
            && !filter.is_empty()
        {
            return filter.clone();
        }
        if region_priority.is_empty() {
            DEFAULT_REGION_PRIORITY
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        } else {
            region_priority.to_vec()
        }
    }

    fn matches_region_filter(&self, entry: &CatalogEntry) -> bool {
        let Some(filter) = &self.console_entry.region_filter else {
            return true;
        };
        if filter.is_empty() {
            return true;
        }
        let region_lc = entry.region.to_lowercase();
        filter
            .iter()
            .any(|allowed| allowed.to_lowercase() == region_lc)
    }

    async fn catalog_entries_with_roots(
        &self,
        region_priority: &[String],
    ) -> SourceResult<Vec<(String, CatalogEntry)>> {
        let priority = self.effective_priority(region_priority);
        let mut guard = self.catalog_cache.lock().await;
        if let Some(cached) = guard.entries.get(&priority) {
            return Ok(cached.clone());
        }
        if self.minerva_paths.is_empty() {
            return Ok(Vec::new());
        }

        let mut merged: Vec<(String, CatalogEntry)> = Vec::new();
        let mut seen_titles: HashSet<String> = HashSet::new();
        let mut first_failure: Option<SourceError> = None;
        let mut successful_roots = 0usize;

        for (index, root) in self.minerva_paths.iter().enumerate() {
            if active_stop_token().is_some_and(|t| t.is_cancelled()) {
                return Err(SourceError::cancelled_default());
            }
            let Some(url) = self.build_index_url(Some(root)) else {
                continue;
            };
            let files = match self.list_catalog_files_for_root(&url, true).await {
                Ok(files) => files,
                Err(err) if err.cancelled => return Err(err),
                Err(err) => {
                    tracing::warn!(root = %root, error = %err, "minerva collection unavailable");
                    if first_failure.is_none() {
                        first_failure = Some(err);
                    }
                    continue;
                }
            };

            successful_roots += 1;
            let entries = build_catalog(&files, &priority, &self.exclude_keywords, true);
            for mut entry in entries {
                if index > 0 && entry.files.len() != 1 {
                    continue;
                }
                if !self.matches_region_filter(&entry) {
                    continue;
                }
                let key = entry.title.to_lowercase();
                if seen_titles.insert(key) {
                    entry.source = SOURCE_NAME.to_string();
                    merged.push((root.clone(), entry));
                }
            }
        }

        if successful_roots == 0
            && let Some(err) = first_failure
        {
            return Err(err);
        }

        let idx: HashMap<String, (String, CatalogEntry)> = merged
            .iter()
            .map(|(root, entry)| (entry.title.to_lowercase(), (root.clone(), entry.clone())))
            .collect();
        guard.entries.insert(priority.clone(), merged.clone());
        guard.index.insert(priority, idx);
        Ok(merged)
    }

    /// Look up a grouped `CatalogEntry` by title.
    pub async fn get_entry(
        &self,
        title: &str,
        region_priority: &[String],
    ) -> SourceResult<Option<CatalogEntry>> {
        Ok(self
            .get_entry_with_root(title, region_priority)
            .await?
            .map(|(_, entry)| entry))
    }

    /// Look up a grouped `CatalogEntry` together with its originating `minerva_path`.
    pub async fn get_entry_with_root(
        &self,
        title: &str,
        region_priority: &[String],
    ) -> SourceResult<Option<(String, CatalogEntry)>> {
        let priority = self.effective_priority(region_priority);
        let _ = self.catalog_entries_with_roots(&priority).await?;
        let guard = self.catalog_cache.lock().await;
        let key = title.to_lowercase();
        Ok(guard
            .index
            .get(&priority)
            .and_then(|idx| idx.get(&key))
            .cloned())
    }
}

impl DownloadSource for MinervaHttpSource {
    fn name(&self) -> &str {
        SOURCE_NAME
    }

    fn download<'a>(
        &'a self,
        candidate: &'a DownloadCandidate,
        dest_dir: &'a Path,
        progress: Option<ProgressCallback>,
    ) -> BoxFuture<'a, SourceResult<PathBuf>> {
        Box::pin(async move {
            download_catalog_files(
                candidate,
                dest_dir,
                SOURCE_NAME,
                &candidate.url,
                &self.client,
                &self.url_policy,
                self.timeout,
                progress,
            )
            .await
        })
    }
}

impl SourceAdapter for MinervaHttpSource {
    fn find_url_for_game<'a>(
        &'a self,
        title: &'a str,
        region_priority: &'a [String],
    ) -> BoxFuture<'a, SourceResult<Option<DownloadCandidate>>> {
        Box::pin(async move {
            let Some((root, entry)) = self.get_entry_with_root(title, region_priority).await?
            else {
                return Ok(None);
            };
            let Some(catalog_file) = entry.files.first() else {
                return Ok(None);
            };
            // MiNERVA's /rom endpoint is an information page; payload delivery is torrent-only.
            if Url::parse(&catalog_file.url)
                .ok()
                .is_some_and(|u| u.path().trim_end_matches('/') == "/rom")
            {
                return Ok(None);
            }

            let mut candidate =
                DownloadCandidate::new(&catalog_file.url, &catalog_file.filename, SOURCE_NAME);
            candidate.expected_size = catalog_file.size;
            candidate
                .extra
                .insert("minerva_path".to_string(), serde_json::Value::String(root));
            candidate.extra.insert(
                "catalog_title".to_string(),
                serde_json::Value::String(entry.title),
            );
            candidate.extra.insert(
                "catalog_region".to_string(),
                serde_json::Value::String(entry.region),
            );
            candidate.extra.insert(
                "catalog_files".to_string(),
                serde_json::Value::Array(
                    entry
                        .files
                        .iter()
                        .map(|f| {
                            serde_json::json!({
                                "filename": f.filename,
                                "url": f.url,
                                "size": f.size,
                            })
                        })
                        .collect(),
                ),
            );
            Ok(Some(candidate))
        })
    }

    fn list_popular<'a>(
        &'a self,
        limit: usize,
        region_priority: &'a [String],
    ) -> BoxFuture<'a, SourceResult<Vec<String>>> {
        Box::pin(async move {
            let entries = self.catalog_entries_with_roots(region_priority).await?;
            let mut titles: Vec<String> = entries.into_iter().map(|(_, e)| e.title).collect();
            if limit > 0 && titles.len() > limit {
                titles.truncate(limit);
            }
            Ok(titles)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HostRateLimiter;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn sample_console(minerva_path: &str) -> ConsoleEntry {
        ConsoleEntry {
            shortname: "snes".into(),
            display_name: "Super Nintendo".into(),
            class: "A".into(),
            igdb_platform_id: None,
            dat_system: None,
            minerva_path: Some(minerva_path.into()),
            minerva_paths: Vec::new(),
            archive_org_identifier: None,
            romsfun_slug: None,
            romsretro_slug: None,
            coolrom_slug: None,
            vimm_slug: None,
            extensions: vec!["sfc".into(), "zip".into()],
            cd_based: false,
            region_alias_of: None,
            region_filter: None,
            skip_reason: None,
        }
    }

    async fn spawn_mock_server(routes: HashMap<String, (u16, String, Vec<u8>)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let routes = Arc::new(routes);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let routes = Arc::clone(&routes);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    let (status, ct, body) = routes
                        .get(&path)
                        .cloned()
                        .unwrap_or_else(|| (404, "text/plain".to_string(), b"not found".to_vec()));
                    let header = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        format!(
            "http://127.0.0.1:{addr_port}/browse/",
            addr_port = addr.port()
        )
    }

    fn fast_client() -> HttpClient {
        HttpClient::with_config(
            Duration::from_secs(5),
            Arc::new(HostRateLimiter::new(Duration::ZERO)),
        )
        .unwrap()
    }

    #[test]
    fn effective_minerva_paths_deduplicates_and_trims() {
        let mut entry = sample_console("/No-Intro/SNES/");
        entry.minerva_paths = vec![
            "No-Intro/SNES".into(),
            " /No-Intro/SNES - Extra/ ".into(),
            "".into(),
        ];
        assert_eq!(
            effective_minerva_paths(&entry),
            vec!["No-Intro/SNES", "No-Intro/SNES - Extra"]
        );
    }

    #[test]
    fn parse_size_handles_decimal_and_binary_units() {
        assert_eq!(MinervaHttpSource::parse_size("512 B"), Some(512));
        assert_eq!(MinervaHttpSource::parse_size("2.5 MiB"), Some(2_621_440));
        assert_eq!(MinervaHttpSource::parse_size("1.5 MB"), Some(1_500_000));
        assert_eq!(MinervaHttpSource::parse_size("no size"), None);
    }

    #[tokio::test]
    async fn lists_groups_and_downloads_from_mock_directory() {
        let index_html = r#"<html><body><table>
            <tr><td><a href="../">Parent Directory</a></td><td>-</td></tr>
            <tr><td><a href="Chrono%20Trigger%20(USA).zip">Chrono Trigger (USA).zip</a></td><td>11 B</td></tr>
            <tr><td><a href="Chrono%20Trigger%20(Japan).zip">Chrono Trigger (Japan).zip</a></td><td>3.8 MiB</td></tr>
            <tr><td><a href="Chrono%20Trigger%20(Beta).zip">Chrono Trigger (Beta).zip</a></td><td>3.5 MiB</td></tr>
            <tr><td><a href="readme.txt">readme.txt</a></td><td>100 B</td></tr>
        </table></body></html>"#;

        let mut routes = HashMap::new();
        routes.insert(
            "/browse/No-Intro/SNES/".into(),
            (200, "text/html".into(), index_html.as_bytes().to_vec()),
        );
        routes.insert(
            "/browse/No-Intro/SNES/Chrono%20Trigger%20(USA).zip".into(),
            (
                200,
                "application/octet-stream".into(),
                b"PK\x03\x04payload".to_vec(),
            ),
        );

        let base = spawn_mock_server(routes).await;
        let source = MinervaHttpSource::with_client_and_base_url(
            sample_console("No-Intro/SNES"),
            fast_client(),
            base,
        );

        let popular = source
            .list_popular(10, &["USA".into(), "Japan".into()])
            .await
            .unwrap();
        assert_eq!(popular, vec!["Chrono Trigger"]);

        let candidate = source
            .find_url_for_game("Chrono Trigger", &["USA".into(), "Japan".into()])
            .await
            .unwrap()
            .expect("candidate");
        assert_eq!(candidate.filename, "Chrono Trigger (USA).zip");
        assert_eq!(candidate.expected_size, Some(11));

        let tmp = tempfile::tempdir().unwrap();
        let saved = source.download(&candidate, tmp.path(), None).await.unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), b"PK\x03\x04payload");
    }

    #[tokio::test]
    async fn rom_info_page_returns_none_for_http_download() {
        let index_html = r#"<html><body>
            <div><a href="/rom?name=No-Intro%2FSNES%2FEarthBound%20(USA).zip">EarthBound (USA).zip</a><span>2.0 MiB</span></div>
        </body></html>"#;

        let mut routes = HashMap::new();
        routes.insert(
            "/browse/No-Intro/SNES/".into(),
            (200, "text/html".into(), index_html.as_bytes().to_vec()),
        );

        let base = spawn_mock_server(routes).await;
        let source = MinervaHttpSource::with_client_and_base_url(
            sample_console("No-Intro/SNES"),
            fast_client(),
            base,
        );

        let entry = source
            .get_entry("EarthBound", &["USA".into()])
            .await
            .unwrap()
            .expect("entry");
        assert_eq!(entry.title, "EarthBound");

        let candidate = source
            .find_url_for_game("EarthBound", &["USA".into()])
            .await
            .unwrap();
        assert!(candidate.is_none());
    }

    #[tokio::test]
    async fn region_filter_restricts_catalog_entries() {
        let index_html = r#"<html><body>
            <a href="Mother%202%20(Japan).zip">Mother 2 (Japan).zip</a>
            <a href="EarthBound%20(USA).zip">EarthBound (USA).zip</a>
        </body></html>"#;

        let mut routes = HashMap::new();
        routes.insert(
            "/browse/No-Intro/SNES/".into(),
            (200, "text/html".into(), index_html.as_bytes().to_vec()),
        );

        let base = spawn_mock_server(routes).await;
        let mut console = sample_console("No-Intro/SNES");
        console.region_alias_of = Some("snes".into());
        console.region_filter = Some(vec!["Japan".into()]);

        let source = MinervaHttpSource::with_client_and_base_url(console, fast_client(), base);
        let titles = source.list_popular(10, &["USA".into()]).await.unwrap();
        assert_eq!(titles, vec!["Mother 2"]);
    }
}
