//! Public Telegram channel feed adapter (`GAMESNintendoSWITCH`).
//!
//! Direct async Rust port of `retrofetch/sources/telegram_channel.py` and the shared
//! safe download/staging contract from `retrofetch/sources/_switch_archive.py`.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use reqwest::Method;
use scraper::{ElementRef, Html, Selector};
use tokio::sync::Mutex;
use url::Url;

use retrofetch_core::config::ConsoleEntry;
use retrofetch_core::fs_util::ensure_contained;
use retrofetch_core::sanitize::sanitize_filename_for_dir;

use crate::host_resolvers::{
    BUZZHEAVIER_HOSTS, HostResolverConfig, MEDIAFIRE_HOSTS, clean_title, filename_matches_title,
    resolve_buzzheavier_with_config, resolve_mediafire_with_config, title_key,
    validate_candidate_filename,
};
use crate::http::{HttpClient, RequestOptions, UrlPolicy, host_matches};
use crate::transfer::{
    StreamOptions, active_stop_token, finalize_staged_candidate, stream_http_download,
};
use crate::types::{
    BoxFuture, DownloadCandidate, DownloadSource, ProgressCallback, SourceAdapter, SourceError,
    SourceResult,
};

pub const SOURCE_NAME: &str = "telegram";
pub const DEFAULT_BASE_URL: &str = "https://t.me/s/GAMESNintendoSWITCH";
pub const SUPPORTED_CONSOLES: &[&str] = &["switch"];
pub const DEFAULT_ALLOWED_HOSTS: &[&str] =
    &["t.me", "mediafire.com", "buzzheavier.com", "bzzhr.to"];
pub const DEFAULT_MAX_PAGES: usize = 8;

const RESOLVABLE_HOSTS: &[&str] = &[
    "mediafire.com",
    "www.mediafire.com",
    "buzzheavier.com",
    "www.buzzheavier.com",
    "bzzhr.to",
];

static BR_SPLIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<br\s*/?>").expect("valid BR_SPLIT_RE"));
static HTML_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<[^>]+>").expect("valid HTML_TAG_RE"));
static URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https?://\S+").expect("valid URL_RE"));
static DOWNLOAD_OR_LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:download|link)\b").expect("valid DOWNLOAD_OR_LINK_RE"));
static DOWNLOAD_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:link\s*)?download\b\s*:?").expect("valid DOWNLOAD_PREFIX_RE")
});
static DECORATIVE_CHARS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\u{1f4e5}\u{2b07}\u{fe0f}\u{27a5}\u{25b6}\u{1f525}\u{2b50}|]+")
        .expect("valid DECORATIVE_CHARS_RE")
});
static LINK_WORDS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:link|downloads?)\b").expect("valid LINK_WORDS_RE"));
static POST_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/(\d+)$").expect("valid POST_ID_RE"));
static PROMO_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:youtu\.be|youtube\.com|teste\s+eden|sudachi|playlist)")
        .expect("valid PROMO_RE")
});
static UPDATE_LABEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:update|dlc|patch|save|fix|part\s*\d+|apk|android)\b")
        .expect("valid UPDATE_LABEL_RE")
});
static TRAILING_VERSION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s+v?\d+(?:\.\d+){1,3}$").expect("valid TRAILING_VERSION_RE")
});
static LINK_LABEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:link|download|here|click|mirror|get(?:\s+file)?|tap\s+here|\d+(?:\.\d+)?\s*(?:gb|mb|kb)|[\d\s.,()\[\]]+)$",
    )
    .expect("valid LINK_LABEL_RE")
});

static MSG_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(".tgme_widget_message").expect("valid MSG_SELECTOR"));
static MSG_TEXT_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(".tgme_widget_message_text").expect("valid MSG_TEXT_SELECTOR")
});
static ANCHOR_HREF_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("a[href]").expect("valid ANCHOR_HREF_SELECTOR"));

/// Shared mutable pagination & title cache for a Telegram channel feed.
#[derive(Debug, Default)]
pub struct TelegramFeedState {
    pub cache: HashMap<String, (String, String)>,
    pub titles: Vec<String>,
    pub before: Option<u64>,
    pub pages_loaded: usize,
    pub exhausted: bool,
}

/// Shared feed handle allowing multiple `TelegramSwitchSource` instances to share
/// fetched pages and serialize pagination requests.
#[derive(Debug, Clone, Default)]
pub struct SharedTelegramFeed {
    feed: Arc<Mutex<TelegramFeedState>>,
    fetch_lock: Arc<Mutex<()>>,
}

impl SharedTelegramFeed {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Public Telegram channel feed adapter for Nintendo Switch titles.
#[derive(Clone)]
pub struct TelegramSwitchSource {
    console_entry: ConsoleEntry,
    client: HttpClient,
    base_url: String,
    enabled: bool,
    max_pages: usize,
    timeout: Duration,
    allowed_hosts: Vec<String>,
    host_resolver_config: HostResolverConfig,
    shared_feed: SharedTelegramFeed,
}

impl TelegramSwitchSource {
    /// Construct a `TelegramSwitchSource` with default settings (`https://t.me/s/GAMESNintendoSWITCH`).
    pub fn new(console_entry: ConsoleEntry) -> Self {
        let client = HttpClient::new().expect("default HttpClient initialization failed");
        Self::with_client(console_entry, client)
    }

    /// Construct a `TelegramSwitchSource` backed by a shared `HttpClient`.
    pub fn with_client(console_entry: ConsoleEntry, client: HttpClient) -> Self {
        Self::with_client_and_base_url(console_entry, client, DEFAULT_BASE_URL.to_string())
    }

    /// Construct a `TelegramSwitchSource` with an explicit `HttpClient` and feed `base_url`.
    pub fn with_client_and_base_url(
        console_entry: ConsoleEntry,
        client: HttpClient,
        base_url: impl Into<String>,
    ) -> Self {
        let base_url = base_url.into();
        let enabled = SUPPORTED_CONSOLES.contains(&console_entry.shortname.as_str());
        let mut allowed_hosts: Vec<String> = DEFAULT_ALLOWED_HOSTS
            .iter()
            .map(|h| (*h).to_string())
            .collect();
        if let Ok(parsed) = Url::parse(&base_url)
            && let Some(host) = parsed.host_str()
            && !allowed_hosts.iter().any(|h| h.eq_ignore_ascii_case(host))
        {
            allowed_hosts.push(host.to_ascii_lowercase());
        }
        Self {
            console_entry,
            client,
            base_url,
            enabled,
            max_pages: DEFAULT_MAX_PAGES,
            timeout: Duration::from_secs(30),
            allowed_hosts,
            host_resolver_config: HostResolverConfig::default(),
            shared_feed: SharedTelegramFeed::new(),
        }
    }

    /// Override the shared feed cache handle (matching Python's `bind_shared_cache`).
    pub fn with_shared_feed(mut self, shared_feed: SharedTelegramFeed) -> Self {
        self.shared_feed = shared_feed;
        self
    }

    /// Override maximum feed pages to paginate.
    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages;
        self
    }

    /// Override host resolver policy (primarily for loopback unit tests).
    pub fn with_host_resolver_config(mut self, config: HostResolverConfig) -> Self {
        for host in config
            .mediafire_hosts
            .iter()
            .chain(config.buzzheavier_hosts.iter())
        {
            if !self
                .allowed_hosts
                .iter()
                .any(|h| h.eq_ignore_ascii_case(host))
            {
                self.allowed_hosts.push(host.to_ascii_lowercase());
            }
        }
        self.host_resolver_config = config;
        self
    }

    /// Whether this adapter is active for the configured console.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Configured feed base URL.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Configured console entry.
    pub fn console_entry(&self) -> &ConsoleEntry {
        &self.console_entry
    }

    fn url_policy(&self) -> UrlPolicy {
        if self.host_resolver_config.allow_http {
            UrlPolicy::AllowHttpForHosts(self.allowed_hosts.clone())
        } else {
            UrlPolicy::StrictHttps(self.allowed_hosts.clone())
        }
    }

    fn feed_url(&self, before: Option<u64>) -> String {
        let base = self.base_url.trim_end_matches('/');
        match before {
            Some(id) => format!("{base}?before={id}"),
            None => base.to_string(),
        }
    }

    fn is_supported_host(&self, raw_url: &str) -> bool {
        let Ok(parsed) = Url::parse(raw_url.trim()) else {
            return false;
        };
        let scheme_ok = parsed.scheme() == "https"
            || (self.host_resolver_config.allow_http && parsed.scheme() == "http");
        if !scheme_ok {
            return false;
        }
        let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
        if host.is_empty() {
            return false;
        }
        if RESOLVABLE_HOSTS.contains(&host.as_str()) {
            return true;
        }
        if self.host_resolver_config.allow_http {
            let mf: Vec<&str> = self
                .host_resolver_config
                .mediafire_hosts
                .iter()
                .map(String::as_str)
                .collect();
            let bh: Vec<&str> = self
                .host_resolver_config
                .buzzheavier_hosts
                .iter()
                .map(String::as_str)
                .collect();
            return host_matches(&host, &mf) || host_matches(&host, &bh);
        }
        false
    }

    fn parse_message(&self, node: ElementRef<'_>) -> Option<(String, String)> {
        let text_node = node.select(&MSG_TEXT_SELECTOR).next()?;
        let lines = parse_lines(&text_node.inner_html());
        if lines.is_empty() {
            return None;
        }
        let mut base_index: Option<usize> = None;
        let mut base_url = String::new();
        for (index, (text, hrefs)) in lines.iter().enumerate() {
            if hrefs.is_empty() {
                continue;
            }
            let label = URL_RE.replace_all(text, " ");
            if !DOWNLOAD_OR_LINK_RE.is_match(&label) || UPDATE_LABEL_RE.is_match(&label) {
                continue;
            }
            for href in hrefs {
                if self.is_supported_host(href) {
                    base_index = Some(index);
                    base_url = href.clone();
                    break;
                }
            }
            if base_index.is_some() {
                break;
            }
        }
        let idx = base_index?;
        let title = extract_title(&lines, idx);
        if title.is_empty() {
            return None;
        }
        Some((title, base_url))
    }

    fn parse_feed_page(&self, html: &str) -> (Vec<u64>, Vec<(String, String)>) {
        let doc = Html::parse_document(html);
        let mut ids = Vec::new();
        let mut entries = Vec::new();
        for node in doc.select(&MSG_SELECTOR) {
            if let Some(post) = node.value().attr("data-post")
                && let Some(caps) = POST_ID_RE.captures(post)
                && let Some(id_match) = caps.get(1)
                && let Ok(id) = id_match.as_str().parse::<u64>()
            {
                ids.push(id);
            }
            if let Some(parsed) = self.parse_message(node) {
                entries.push(parsed);
            }
        }
        (ids, entries)
    }

    async fn fetch_html(&self, url: &str) -> SourceResult<String> {
        let mut opts =
            RequestOptions::metadata(SOURCE_NAME, self.url_policy()).timeout(self.timeout);
        opts.cancel = active_stop_token();
        let resp = self.client.send(Method::GET, url, opts).await?;
        Ok(resp.text())
    }

    async fn collect_more(&self) -> SourceResult<bool> {
        if active_stop_token().is_some_and(|t| t.is_cancelled()) {
            return Err(SourceError::cancelled_default());
        }
        let url = {
            let feed = self.shared_feed.feed.lock().await;
            if feed.exhausted || feed.pages_loaded >= self.max_pages {
                return Ok(false);
            }
            self.feed_url(feed.before)
        };
        let html = self.fetch_html(&url).await?;
        let (ids, entries) = self.parse_feed_page(&html);

        let mut feed = self.shared_feed.feed.lock().await;
        if ids.is_empty() {
            feed.exhausted = true;
            return Ok(false);
        }
        feed.pages_loaded += 1;
        let next_before = *ids.iter().min().expect("non-empty ids");
        if feed.before.is_some_and(|prev| next_before >= prev) {
            feed.exhausted = true;
            return Ok(false);
        }
        feed.before = Some(next_before);
        for (title, entry_url) in entries.into_iter().rev() {
            let key = title_key(&title);
            if !key.is_empty() && !feed.cache.contains_key(&key) {
                feed.cache.insert(key, (title.clone(), entry_url));
                feed.titles.push(title);
            }
        }
        Ok(true)
    }

    async fn resolve_link(&self, url: &str, target: &str) -> SourceResult<DownloadCandidate> {
        let safe_url = self.url_policy().validate(url)?;
        let safe = safe_url.as_str();
        let host = safe_url.host_str().unwrap_or("").to_ascii_lowercase();
        let stop = active_stop_token();

        let mf_hosts: Vec<&str> = self
            .host_resolver_config
            .mediafire_hosts
            .iter()
            .map(String::as_str)
            .collect();
        let bh_hosts: Vec<&str> = self
            .host_resolver_config
            .buzzheavier_hosts
            .iter()
            .map(String::as_str)
            .collect();

        // When both allowlists share a loopback host in tests, disambiguate by URL path:
        // MediaFire links start with `/file/`, whereas Buzzheavier links are short single-segment IDs.
        let is_mediafire = if host_matches(&host, MEDIAFIRE_HOSTS) {
            true
        } else if self.host_resolver_config.allow_http && host_matches(&host, &mf_hosts) {
            safe_url
                .path()
                .trim_start_matches('/')
                .to_ascii_lowercase()
                .starts_with("file/")
        } else {
            false
        };

        if is_mediafire {
            return resolve_mediafire_with_config(
                &self.client,
                &self.host_resolver_config,
                safe,
                SOURCE_NAME,
                stop.as_ref(),
            )
            .await;
        }

        let is_buzzheavier = host_matches(&host, BUZZHEAVIER_HOSTS)
            || (self.host_resolver_config.allow_http && host_matches(&host, &bh_hosts));
        if is_buzzheavier {
            let target_owned = target.to_string();
            return resolve_buzzheavier_with_config(
                &self.client,
                &self.host_resolver_config,
                safe,
                safe,
                SOURCE_NAME,
                move |filename: &str| {
                    validate_candidate_filename(filename)?;
                    if !filename_matches_title(filename, &target_owned) {
                        return Err(SourceError::unavailable(
                            "Buzzheavier file does not match the selected game",
                        ));
                    }
                    Ok(())
                },
                None,
                stop.as_ref(),
            )
            .await;
        }

        Err(SourceError::unavailable(format!(
            "Telegram link host is unsupported: {host}"
        )))
    }

    /// List popular titles from the Telegram channel feed (newest-first across paginated pages).
    pub async fn list_popular_titles(&self, limit: usize) -> SourceResult<Vec<String>> {
        if !self.enabled {
            return Ok(Vec::new());
        }
        {
            let feed = self.shared_feed.feed.lock().await;
            if feed.exhausted
                || feed.pages_loaded >= self.max_pages
                || (limit > 0 && feed.titles.len() >= limit)
            {
                let titles = feed.titles.clone();
                return Ok(if limit == 0 {
                    titles
                } else {
                    titles.into_iter().take(limit).collect()
                });
            }
        }

        let _fetch_guard = self.shared_feed.fetch_lock.lock().await;
        let titles = loop {
            if active_stop_token().is_some_and(|t| t.is_cancelled()) {
                return Err(SourceError::cancelled_default());
            }
            {
                let feed = self.shared_feed.feed.lock().await;
                if feed.pages_loaded >= self.max_pages
                    || feed.exhausted
                    || (limit > 0 && feed.titles.len() >= limit)
                {
                    break feed.titles.clone();
                }
            }
            if !self.collect_more().await? {
                let feed = self.shared_feed.feed.lock().await;
                break feed.titles.clone();
            }
        };

        Ok(if limit == 0 {
            titles
        } else {
            titles.into_iter().take(limit).collect()
        })
    }

    /// Resolve a download candidate for `title` by searching the Telegram channel feed.
    pub async fn find_candidate_for_game(
        &self,
        title: &str,
    ) -> SourceResult<Option<DownloadCandidate>> {
        let key = title_key(title);
        if !self.enabled || key.is_empty() {
            return Ok(None);
        }

        let mut entry = {
            let feed = self.shared_feed.feed.lock().await;
            feed.cache.get(&key).cloned()
        };

        if entry.is_none() {
            let _fetch_guard = self.shared_feed.fetch_lock.lock().await;
            loop {
                if active_stop_token().is_some_and(|t| t.is_cancelled()) {
                    return Err(SourceError::cancelled_default());
                }
                {
                    let feed = self.shared_feed.feed.lock().await;
                    entry = feed.cache.get(&key).cloned();
                    if entry.is_some() || feed.pages_loaded >= self.max_pages || feed.exhausted {
                        break;
                    }
                }
                if !self.collect_more().await? {
                    let feed = self.shared_feed.feed.lock().await;
                    entry = feed.cache.get(&key).cloned();
                    break;
                }
            }
        }

        let Some((resolved_title, url)) = entry else {
            return Ok(None);
        };
        let candidate = self.resolve_link(&url, &resolved_title).await?;
        Ok(Some(candidate))
    }

    /// Download a resolved Telegram candidate safely into a per-source staging folder
    /// and atomically finalize it into `dest_dir`.
    pub async fn download_candidate(
        &self,
        candidate: &DownloadCandidate,
        dest_dir: &Path,
        progress: Option<ProgressCallback>,
    ) -> SourceResult<PathBuf> {
        let policy = self.url_policy();
        policy.validate(&candidate.url)?;

        let filename_path = Path::new(&candidate.filename);
        if candidate.source != SOURCE_NAME
            || candidate.filename.is_empty()
            || candidate.filename.contains('\\')
            || candidate.filename.contains('/')
            || filename_path.file_name() != Some(OsStr::new(&candidate.filename))
        {
            return Err(SourceError::permanent(
                "archive candidate identity is invalid",
            ));
        }

        std::fs::create_dir_all(dest_dir).map_err(|e| {
            SourceError::unavailable(format!("failed to create destination directory: {e}"))
        })?;

        let safe_name = sanitize_filename_for_dir(&candidate.filename, Some(dest_dir));
        let destination = dest_dir.join(&safe_name);
        if ensure_contained(dest_dir, &destination).is_err() {
            return Err(SourceError::permanent(
                "archive destination escapes target directory",
            ));
        }
        if std::fs::symlink_metadata(&destination).is_ok() {
            return Err(SourceError::permanent(
                "refusing to overwrite an existing archive file",
            ));
        }

        let staging = dest_dir.join(format!(".retrofetch-{SOURCE_NAME}"));
        if let Ok(meta) = std::fs::symlink_metadata(&staging)
            && (meta.file_type().is_symlink() || !meta.is_dir())
        {
            return Err(SourceError::permanent(
                "archive staging directory is not a regular directory",
            ));
        }
        std::fs::create_dir_all(&staging).map_err(|e| {
            SourceError::unavailable(format!("failed to create staging directory: {e}"))
        })?;

        let staged_name = sanitize_filename_for_dir(&candidate.filename, Some(&staging));
        let staged = staging.join(staged_name);
        let part = PathBuf::from(format!("{}.part", staged.display()));
        for path in [&staged, &part] {
            if let Ok(meta) = std::fs::symlink_metadata(path)
                && (meta.file_type().is_symlink() || !meta.is_file())
            {
                return Err(SourceError::permanent(
                    "archive staging file is not a regular file",
                ));
            }
        }

        let opts = StreamOptions::new(SOURCE_NAME)
            .with_client(&self.client)
            .with_expected_size(candidate.expected_size)
            .with_progress(progress)
            .with_url_policy(&policy);

        stream_http_download(&candidate.url, &staged, opts).await?;
        let finalized =
            finalize_staged_candidate(&staged, &staging, dest_dir, candidate, SOURCE_NAME)?;
        Ok(finalized.path)
    }
}

impl DownloadSource for TelegramSwitchSource {
    fn name(&self) -> &str {
        SOURCE_NAME
    }

    fn download<'a>(
        &'a self,
        candidate: &'a DownloadCandidate,
        dest_dir: &'a Path,
        progress: Option<ProgressCallback>,
    ) -> BoxFuture<'a, SourceResult<PathBuf>> {
        Box::pin(async move { self.download_candidate(candidate, dest_dir, progress).await })
    }
}

impl SourceAdapter for TelegramSwitchSource {
    fn find_url_for_game<'a>(
        &'a self,
        title: &'a str,
        _region_priority: &'a [String],
    ) -> BoxFuture<'a, SourceResult<Option<DownloadCandidate>>> {
        Box::pin(async move { self.find_candidate_for_game(title).await })
    }

    fn list_popular<'a>(
        &'a self,
        limit: usize,
        _region_priority: &'a [String],
    ) -> BoxFuture<'a, SourceResult<Vec<String>>> {
        Box::pin(async move { self.list_popular_titles(limit).await })
    }
}

fn trim_title_edges(s: &str) -> String {
    s.trim_matches(|c: char| matches!(c, ' ' | ':' | '-' | '–' | '—'))
        .to_string()
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Split a Telegram message HTML fragment on `<br>` tags into `(plain_text, hrefs)` lines.
pub fn parse_lines(fragment: &str) -> Vec<(String, Vec<String>)> {
    let mut lines = Vec::new();
    for raw in BR_SPLIT_RE.split(fragment) {
        if raw.trim().is_empty() {
            continue;
        }
        let without_tags = HTML_TAG_RE.replace_all(raw, "");
        let plain = html_escape::decode_html_entities(&without_tags);
        let text = collapse_whitespace(&plain);
        let hrefs = if raw.to_ascii_lowercase().contains("href") {
            let frag = Html::parse_fragment(raw);
            frag.select(&ANCHOR_HREF_SELECTOR)
                .filter_map(|a| a.value().attr("href").map(|h| h.trim().to_string()))
                .collect()
        } else {
            Vec::new()
        };
        lines.push((text, hrefs));
    }
    lines
}

/// Extract a clean game title from parsed Telegram message lines around `base_index`.
pub fn extract_title(lines: &[(String, Vec<String>)], base_index: usize) -> String {
    let base_text = &lines[base_index].0;
    let stripped_url = URL_RE.replace_all(base_text, " ");
    let stripped_dl = DOWNLOAD_PREFIX_RE.replace_all(&stripped_url, " ");
    let stripped_dec = DECORATIVE_CHARS_RE.replace_all(&stripped_dl, " ");
    let mut candidate = trim_title_edges(&collapse_whitespace(&stripped_dec));
    if LINK_LABEL_RE.is_match(&candidate) {
        candidate.clear();
    }
    if candidate.is_empty() {
        for (text, _hrefs) in lines[..base_index].iter().rev() {
            if text.is_empty() || PROMO_RE.is_match(text) {
                continue;
            }
            let no_url = URL_RE.replace_all(text, " ");
            let no_dec = DECORATIVE_CHARS_RE.replace_all(&no_url, " ");
            let no_link = LINK_WORDS_RE.replace_all(&no_dec, " ");
            let words = trim_title_edges(&collapse_whitespace(&no_link));
            if words.is_empty()
                || LINK_LABEL_RE.is_match(&words)
                || UPDATE_LABEL_RE.is_match(&words)
            {
                continue;
            }
            candidate = words;
            break;
        }
    }
    let without_ver = TRAILING_VERSION_RE.replace(&candidate, "");
    let cleaned = clean_title(without_ver.trim());
    if cleaned.is_empty() || PROMO_RE.is_match(&cleaned) {
        return String::new();
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    type RouteMap = HashMap<String, (u16, Vec<(String, String)>, Vec<u8>)>;

    async fn spawn_mock_server(routes: RouteMap) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let routes = Arc::new(routes);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let routes = Arc::clone(&routes);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let target = parts.next().unwrap_or("/");

                    let key = format!("{method} {target}");
                    let found = routes.get(&key).or_else(|| routes.get(target)).cloned();

                    let (status, headers, body) = found.unwrap_or_else(|| {
                        (
                            404,
                            vec![("Content-Type".into(), "text/plain".into())],
                            b"not found".to_vec(),
                        )
                    });
                    let reason = match status {
                        200 => "OK",
                        204 => "No Content",
                        302 => "Found",
                        404 => "Not Found",
                        _ => "Status",
                    };
                    let mut resp = format!("HTTP/1.1 {status} {reason}\r\n");
                    let has_cl = headers
                        .iter()
                        .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
                    for (k, v) in &headers {
                        resp.push_str(&format!("{k}: {v}\r\n"));
                    }
                    if !has_cl {
                        resp.push_str(&format!("Content-Length: {}\r\n", body.len()));
                    }
                    resp.push_str("Connection: close\r\n\r\n");
                    let _ = socket.write_all(resp.as_bytes()).await;
                    if method != "HEAD" && status != 204 {
                        let _ = socket.write_all(&body).await;
                    }
                });
            }
        });
        format!("http://{addr}")
    }

    fn switch_console() -> ConsoleEntry {
        ConsoleEntry {
            shortname: "switch".into(),
            display_name: "Nintendo Switch".into(),
            class: "C".into(),
            igdb_platform_id: None,
            dat_system: None,
            minerva_path: None,
            minerva_paths: vec![],
            archive_org_identifier: None,
            romsfun_slug: None,
            romsretro_slug: None,
            coolrom_slug: None,
            vimm_slug: None,
            extensions: vec![".nsp".into(), ".xci".into()],
            cd_based: false,
            region_alias_of: None,
            region_filter: None,
            skip_reason: None,
        }
    }

    fn snes_console() -> ConsoleEntry {
        let mut entry = switch_console();
        entry.shortname = "snes".into();
        entry.display_name = "Super Nintendo".into();
        entry
    }

    fn fast_client() -> HttpClient {
        let limiter = Arc::new(crate::http::HostRateLimiter::new(Duration::ZERO));
        HttpClient::with_config(Duration::from_secs(10), limiter).unwrap()
    }

    fn loopback_resolver_config() -> HostResolverConfig {
        HostResolverConfig {
            allow_http: true,
            buzzheavier_hosts: vec!["127.0.0.1".into()],
            mediafire_hosts: vec!["127.0.0.1".into()],
            mediafire_require_download_subdomain: false,
            buffdrive_hosts: vec!["127.0.0.1".into()],
            buffdrive_direct_hosts: vec!["127.0.0.1".into()],
            filekeeper_hosts: vec!["127.0.0.1".into()],
            filekeeper_direct_hosts: vec!["127.0.0.1".into()],
            skip_countdown_sleep: true,
        }
    }

    #[test]
    fn non_switch_console_is_disabled() {
        let src = TelegramSwitchSource::with_client(snes_console(), fast_client());
        assert!(!src.is_enabled());
    }

    #[tokio::test]
    async fn disabled_console_returns_empty_and_none() {
        let src = TelegramSwitchSource::with_client(snes_console(), fast_client());
        assert!(src.list_popular(10, &[]).await.unwrap().is_empty());
        assert!(
            src.find_url_for_game("Metroid Dread", &[])
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn parses_feed_paginates_skips_updates_and_resolves_mediafire_and_buzzheavier() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let _ = addr;

        // First build routes once we know the server URL; use a two-step placeholder replacement.
        let mut routes: RouteMap = HashMap::new();
        // Start server with dynamic self-URL awareness via Host header isn't needed if we
        // bind the listener first and then spawn.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");

        let page1 = format!(
            r#"<html><body>
            <div class="tgme_widget_message" data-post="GAMESNintendoSWITCH/100">
              <div class="tgme_widget_message_text">
                Metroid Dread v1.0.2<br>
                📥 Download: <a href="{base}/file/abc12345/Metroid_Dread.nsp">link</a><br>
                Update 1.0.2: <a href="{base}/file/upd99999/Update.nsp">link</a>
              </div>
            </div>
            <div class="tgme_widget_message" data-post="GAMESNintendoSWITCH/101">
              <div class="tgme_widget_message_text">
                Super Mario &amp; Luigi: Brothership<br>
                ⬇️ Download: <a href="{base}/abc987654321">link</a>
              </div>
            </div>
            <div class="tgme_widget_message" data-post="GAMESNintendoSWITCH/102">
              <div class="tgme_widget_message_text">
                Teste Eden Gameplay<br>
                Link: <a href="https://youtu.be/xyz">YouTube</a>
              </div>
            </div>
            </body></html>"#
        );

        let page2 = format!(
            r#"<html><body>
            <div class="tgme_widget_message" data-post="GAMESNintendoSWITCH/90">
              <div class="tgme_widget_message_text">
                Hollow Knight Download: <a href="{base}/file/hk123456/Hollow_Knight.nsp">{base}/file/hk123456/Hollow_Knight.nsp</a>
              </div>
            </div>
            </body></html>"#
        );

        let mf_page = format!(
            r#"<html><body><a href="{base}/direct/Metroid_Dread.nsp">Download</a></body></html>"#
        );
        let bh_page = r#"<html><head><title>Super Mario &amp; Luigi Brothership.nsp</title></head>
            <body><a class="download-btn" hx-get="/abc987654321/download">Download</a></body></html>"#;

        routes.insert(
            "GET /s/GAMESNintendoSWITCH".into(),
            (
                200,
                vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                page1.into_bytes(),
            ),
        );
        routes.insert(
            "GET /s/GAMESNintendoSWITCH?before=100".into(),
            (
                200,
                vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                page2.into_bytes(),
            ),
        );
        routes.insert(
            "GET /s/GAMESNintendoSWITCH?before=90".into(),
            (
                200,
                vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                b"<html><body></body></html>".to_vec(),
            ),
        );
        routes.insert(
            "GET /file/abc12345/Metroid_Dread.nsp".into(),
            (
                200,
                vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                mf_page.into_bytes(),
            ),
        );
        routes.insert(
            "HEAD /direct/Metroid_Dread.nsp".into(),
            (
                200,
                vec![
                    ("Content-Length".into(), "12".into()),
                    (
                        "Content-Disposition".into(),
                        r#"attachment; filename="Metroid Dread.nsp""#.into(),
                    ),
                ],
                Vec::new(),
            ),
        );
        routes.insert(
            "GET /direct/Metroid_Dread.nsp".into(),
            (
                200,
                vec![("Content-Type".into(), "application/octet-stream".into())],
                b"METROIDDATA!".to_vec(),
            ),
        );
        routes.insert(
            "GET /abc987654321".into(),
            (
                200,
                vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                bh_page.as_bytes().to_vec(),
            ),
        );
        routes.insert(
            "GET /abc987654321/download".into(),
            (
                204,
                vec![(
                    "hx-redirect".into(),
                    format!("{base}/dl/Super_Mario_Brothership.nsp"),
                )],
                Vec::new(),
            ),
        );

        let routes = Arc::new(routes);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let routes = Arc::clone(&routes);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let target = parts.next().unwrap_or("/");

                    let key = format!("{method} {target}");
                    let (status, headers, body) = routes.get(&key).cloned().unwrap_or_else(|| {
                        (
                            404,
                            vec![("Content-Type".into(), "text/plain".into())],
                            b"not found".to_vec(),
                        )
                    });
                    let reason = match status {
                        200 => "OK",
                        204 => "No Content",
                        404 => "Not Found",
                        _ => "Status",
                    };
                    let mut resp = format!("HTTP/1.1 {status} {reason}\r\n");
                    let has_cl = headers
                        .iter()
                        .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
                    for (k, v) in &headers {
                        resp.push_str(&format!("{k}: {v}\r\n"));
                    }
                    if !has_cl {
                        resp.push_str(&format!("Content-Length: {}\r\n", body.len()));
                    }
                    resp.push_str("Connection: close\r\n\r\n");
                    let _ = socket.write_all(resp.as_bytes()).await;
                    if method != "HEAD" && status != 204 {
                        let _ = socket.write_all(&body).await;
                    }
                });
            }
        });

        let feed_url = format!("{base}/s/GAMESNintendoSWITCH");
        let source = TelegramSwitchSource::with_client_and_base_url(
            switch_console(),
            fast_client(),
            &feed_url,
        )
        .with_host_resolver_config(loopback_resolver_config());

        let titles = source.list_popular(10, &[]).await.unwrap();
        // Newest-first within page1 (post 101 then post 100), then page2 (post 90).
        assert_eq!(
            titles,
            vec![
                "Super Mario & Luigi: Brothership",
                "Metroid Dread",
                "Hollow Knight",
            ]
        );

        let mf_cand = source
            .find_url_for_game("Metroid Dread", &[])
            .await
            .unwrap()
            .expect("expected MediaFire candidate");
        assert_eq!(mf_cand.source, SOURCE_NAME);
        assert_eq!(mf_cand.filename, "Metroid Dread.nsp");
        assert_eq!(mf_cand.expected_size, Some(12));

        let bh_cand = source
            .find_url_for_game("Super Mario & Luigi: Brothership", &[])
            .await
            .unwrap()
            .expect("expected Buzzheavier candidate");
        assert_eq!(bh_cand.filename, "Super Mario & Luigi Brothership.nsp");
        assert_eq!(
            bh_cand.url,
            format!("{base}/dl/Super_Mario_Brothership.nsp")
        );

        // Exercise safe staged download and overwrite protection.
        let tmp = tempfile::tempdir().unwrap();
        let saved = source.download(&mf_cand, tmp.path(), None).await.unwrap();
        assert_eq!(saved, tmp.path().join("Metroid Dread.nsp"));
        assert_eq!(std::fs::read(&saved).unwrap(), b"METROIDDATA!");

        // Refuses to overwrite existing file.
        let err = source
            .download(&mf_cand, tmp.path(), None)
            .await
            .unwrap_err();
        assert!(!err.retryable);
        assert!(err.message.contains("overwrite"));
    }

    #[tokio::test]
    async fn buzzheavier_mismatched_filename_is_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");

        let page = format!(
            r#"<html><body>
            <div class="tgme_widget_message" data-post="GAMESNintendoSWITCH/50">
              <div class="tgme_widget_message_text">
                Zelda Tears of the Kingdom<br>
                Download: <a href="{base}/xyz123456789">link</a>
              </div>
            </div>
            </body></html>"#
        );
        let wrong_bh = r#"<html><head><title>Completely Unrelated Game.nsp</title></head>
            <body><a class="download-btn" hx-get="/xyz123456789/download">Download</a></body></html>"#;

        let mut routes: RouteMap = HashMap::new();
        routes.insert(
            "GET /s/GAMESNintendoSWITCH".into(),
            (
                200,
                vec![("Content-Type".into(), "text/html".into())],
                page.into_bytes(),
            ),
        );
        routes.insert(
            "GET /xyz123456789".into(),
            (
                200,
                vec![("Content-Type".into(), "text/html".into())],
                wrong_bh.as_bytes().to_vec(),
            ),
        );
        let routes = Arc::new(routes);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let routes = Arc::clone(&routes);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let target = parts.next().unwrap_or("/");
                    let (status, headers, body) = routes
                        .get(&format!("{method} {target}"))
                        .cloned()
                        .unwrap_or((404, vec![], b"not found".to_vec()));
                    let mut resp = format!("HTTP/1.1 {status} OK\r\n");
                    for (k, v) in &headers {
                        resp.push_str(&format!("{k}: {v}\r\n"));
                    }
                    resp.push_str(&format!(
                        "Content-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    ));
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });

        let source = TelegramSwitchSource::with_client_and_base_url(
            switch_console(),
            fast_client(),
            format!("{base}/s/GAMESNintendoSWITCH"),
        )
        .with_host_resolver_config(loopback_resolver_config());

        let err = source
            .find_url_for_game("Zelda Tears of the Kingdom", &[])
            .await
            .unwrap_err();
        assert!(err.message.contains("does not match"));
    }

    #[tokio::test]
    async fn shared_feed_avoids_duplicate_fetches() {
        let mut routes: RouteMap = HashMap::new();
        routes.insert(
            "GET /s/GAMESNintendoSWITCH".into(),
            (
                200,
                vec![("Content-Type".into(), "text/html".into())],
                br#"<html><body>
                <div class="tgme_widget_message" data-post="GAMESNintendoSWITCH/10">
                  <div class="tgme_widget_message_text">
                    Celeste<br>
                    Link: <a href="https://www.mediafire.com/file/cel12345/Celeste.nsp">Download</a>
                  </div>
                </div>
                </body></html>"#
                    .to_vec(),
            ),
        );
        let base = spawn_mock_server(routes).await;
        let feed_url = format!("{base}/s/GAMESNintendoSWITCH");
        let shared = SharedTelegramFeed::new();

        let src1 = TelegramSwitchSource::with_client_and_base_url(
            switch_console(),
            fast_client(),
            &feed_url,
        )
        .with_host_resolver_config(loopback_resolver_config())
        .with_shared_feed(shared.clone());

        let src2 = TelegramSwitchSource::with_client_and_base_url(
            switch_console(),
            fast_client(),
            &feed_url,
        )
        .with_host_resolver_config(loopback_resolver_config())
        .with_shared_feed(shared);

        let t1 = src1.list_popular(1, &[]).await.unwrap();
        assert_eq!(t1, vec!["Celeste"]);
        // Second instance hits shared cache immediately without needing another fetch.
        let t2 = src2.list_popular(1, &[]).await.unwrap();
        assert_eq!(t2, vec!["Celeste"]);
    }
}
