//! Shared metadata transport, HTML/WordPress parsing, host-resolver dispatch,
//! and safe staged HTTP transfers for Switch/modern archive sources.
//!
//! Direct async Rust port of `retrofetch/sources/_switch_archive.py`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use reqwest::Method;
use scraper::{ElementRef, Html, Selector};
use tokio_util::sync::CancellationToken;
use url::Url;

use retrofetch_core::config::ConsoleEntry;
use retrofetch_core::sanitize::sanitize_filename_for_dir;

use crate::host_resolvers::{
    HostResolverConfig, filename_matches_title, reject_unsupported_host,
    resolve_buffdrive_with_config, resolve_buzzheavier_with_config, resolve_filekeeper_with_config,
    resolve_mediafire_with_config, title_key,
};
use crate::http::{
    HttpClient, RequestOptions, SourceHealthRegistry, UrlPolicy, host_matches,
    is_cloudflare_challenge,
};
use crate::transfer::{
    StreamOptions, active_stop_token, finalize_staged_candidate, stream_http_download,
};
use crate::types::{DownloadCandidate, ProgressCallback, SourceError, SourceResult};

const DEFAULT_MAX_PAGES: usize = 50;

static DEMO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bdemo\b").expect("valid DEMO_RE"));

static BASE_GAME_LABEL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^BASE\s+GAME\b").expect("valid BASE_GAME_LABEL_RE"));

static BUNDLED_OR_MULTIPART_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:update|dlc|part\s*\d+)\b").expect("valid BUNDLED_OR_MULTIPART_RE")
});

static NON_BASE_LABEL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:update|dlc|part)\b").expect("valid NON_BASE_LABEL_RE"));

static ENTRY_CONTENT_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(".entry-content").expect("valid ENTRY_CONTENT_SELECTOR"));

static WP_NODE_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("h4, p").expect("valid WP_NODE_SELECTOR"));

static STRONG_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("strong").expect("valid STRONG_SELECTOR"));

static SHORTC_BUTTON_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse("a.shortc-button[href]").expect("valid SHORTC_BUTTON_SELECTOR")
});

/// Configuration describing a Switch/modern archive site backed by [`SwitchArchiveBase`].
#[derive(Debug, Clone)]
pub struct SwitchArchiveConfig {
    pub name: &'static str,
    pub base_url: String,
    pub consoles: &'static [&'static str],
    pub allowed_hosts: Vec<String>,
    pub max_pages: usize,
}

impl SwitchArchiveConfig {
    pub fn new(
        name: &'static str,
        base_url: impl Into<String>,
        consoles: &'static [&'static str],
        allowed_hosts: &[&str],
    ) -> Self {
        Self {
            name,
            base_url: normalize_base_url(&base_url.into()),
            consoles,
            allowed_hosts: allowed_hosts.iter().map(|h| (*h).to_string()).collect(),
            max_pages: DEFAULT_MAX_PAGES,
        }
    }

    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages.max(1);
        self
    }
}

/// A single catalog entry parsed from an archive index or search page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    pub title: String,
    pub key: String,
    pub url: String,
}

/// Parsed output of a single paginated catalog page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogPage {
    pub entries: Vec<CatalogEntry>,
    pub progress_keys: Vec<String>,
    pub next_url: Option<String>,
}

/// A download link group extracted from a WordPress `.entry-content` section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordPressLinkGroup {
    pub label: String,
    pub is_base_game: bool,
    pub is_bundled_or_multipart: bool,
    pub links: Vec<String>,
}

/// Normalize a base URL so it always ends with a single trailing `/`.
pub fn normalize_base_url(raw: &str) -> String {
    format!("{}/", raw.trim_end_matches('/'))
}

/// Extract whitespace-collapsed text from a parsed HTML element.
pub fn extract_element_text(el: ElementRef<'_>) -> String {
    el.text()
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Return `true` if `raw_title` appears to be a demo entry.
pub fn is_demo_title(raw_title: &str) -> bool {
    DEMO_RE.is_match(raw_title)
}

/// Return `true` if a button/section label denotes an update, DLC, or split part.
pub fn is_non_base_label(label: &str) -> bool {
    NON_BASE_LABEL_RE.is_match(label)
}

/// Return `true` if `actual` and `expected` normalize to the same non-empty title key.
pub fn title_matches_exact(actual: &str, expected: &str) -> bool {
    let actual_key = title_key(actual);
    let expected_key = title_key(expected);
    !actual_key.is_empty() && actual_key == expected_key
}

/// Compute a region priority rank for `text` (lower is higher priority).
pub fn region_priority_rank(text: &str, region_priority: &[String]) -> usize {
    let lower = text.to_ascii_lowercase();
    for (idx, region) in region_priority.iter().enumerate() {
        let needle = region.trim().to_ascii_lowercase();
        if needle.is_empty() {
            continue;
        }
        if lower.contains(&format!("({needle})")) || lower.contains(&format!("[{needle}]")) {
            return idx;
        }
    }
    region_priority.len()
}

/// Extract WordPress `.entry-content` download link groups under an `<h4>Download Links</h4>`
/// heading, classifying each `<p><strong>...</strong>...</p>` block as Base Game vs Update/DLC.
pub fn extract_wp_download_groups(html: &str) -> Vec<WordPressLinkGroup> {
    let doc = Html::parse_document(html);
    let Some(content) = doc.select(&ENTRY_CONTENT_SELECTOR).next() else {
        return Vec::new();
    };

    let mut groups = Vec::new();
    let mut in_downloads = false;

    for node in content.select(&WP_NODE_SELECTOR) {
        if node.value().name().eq_ignore_ascii_case("h4") {
            let heading = extract_element_text(node);
            in_downloads = heading.eq_ignore_ascii_case("download links");
            continue;
        }
        if !in_downloads {
            continue;
        }
        let Some(label_el) = node.select(&STRONG_SELECTOR).next() else {
            continue;
        };
        let label = extract_element_text(label_el);
        let paragraph_text = extract_element_text(node);
        let is_base_game = BASE_GAME_LABEL_RE.is_match(&label);
        let is_bundled_or_multipart = BUNDLED_OR_MULTIPART_RE.is_match(&paragraph_text);
        let links: Vec<String> = node
            .select(&SHORTC_BUTTON_SELECTOR)
            .filter_map(|a| a.value().attr("href").map(str::trim))
            .filter(|href| !href.is_empty())
            .map(str::to_string)
            .collect();

        groups.push(WordPressLinkGroup {
            label,
            is_base_game,
            is_bundled_or_multipart,
            links,
        });
    }

    groups
}

fn is_loopback_http(url: &Url) -> bool {
    url.scheme() == "http"
        && matches!(
            url.host_str(),
            Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
        )
}

fn is_symlink_or_non_regular_file(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_symlink() || !meta.is_file(),
        Err(_) => false,
    }
}

fn is_symlink_or_non_dir(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_symlink() || !meta.is_dir(),
        Err(_) => false,
    }
}

/// Shared base implementation for Switch/modern archive source adapters.
#[derive(Debug, Clone)]
pub struct SwitchArchiveBase {
    name: &'static str,
    shortname: String,
    enabled: bool,
    platform: String,
    base_url: String,
    base_host: String,
    allowed_hosts: Vec<String>,
    max_pages: usize,
    allow_http_loopback: bool,
    client: HttpClient,
    resolver_config: HostResolverConfig,
    health: Arc<SourceHealthRegistry>,
    search_cache: Arc<Mutex<HashMap<String, String>>>,
}

impl SwitchArchiveBase {
    pub fn new(console_entry: &ConsoleEntry, config: SwitchArchiveConfig) -> Self {
        let shortname = console_entry.shortname.clone();
        let enabled = config.consoles.contains(&shortname.as_str());
        let platform = if enabled {
            shortname.clone()
        } else {
            String::new()
        };
        let base_url = normalize_base_url(&config.base_url);
        let parsed_base = Url::parse(&base_url).ok();
        let base_host = parsed_base
            .as_ref()
            .and_then(|u| u.host_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let allow_http_loopback = parsed_base.as_ref().is_some_and(is_loopback_http);

        let mut allowed_hosts = config.allowed_hosts;
        if !base_host.is_empty()
            && !allowed_hosts
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&base_host))
        {
            allowed_hosts.push(base_host.clone());
        }

        Self {
            name: config.name,
            shortname,
            enabled,
            platform,
            base_url,
            base_host,
            allowed_hosts,
            max_pages: config.max_pages.max(1),
            allow_http_loopback,
            client: HttpClient::new().expect("default HTTP client"),
            resolver_config: HostResolverConfig::default(),
            health: Arc::new(SourceHealthRegistry::new()),
            search_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = normalize_base_url(&base_url.into());
        let parsed = Url::parse(&self.base_url).ok();
        self.base_host = parsed
            .as_ref()
            .and_then(|u| u.host_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        self.allow_http_loopback = parsed.as_ref().is_some_and(is_loopback_http);
        if !self.base_host.is_empty()
            && !self
                .allowed_hosts
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&self.base_host))
        {
            self.allowed_hosts.push(self.base_host.clone());
        }
        self
    }

    pub fn with_client(mut self, client: HttpClient) -> Self {
        self.client = client;
        self
    }

    pub fn with_resolver_config(mut self, config: HostResolverConfig) -> Self {
        self.resolver_config = config;
        self
    }

    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages.max(1);
        self
    }

    pub fn name(&self) -> &str {
        self.name
    }

    pub fn shortname(&self) -> &str {
        &self.shortname
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn platform(&self) -> &str {
        &self.platform
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn base_host(&self) -> &str {
        &self.base_host
    }

    pub fn allowed_hosts(&self) -> &[String] {
        &self.allowed_hosts
    }

    pub fn max_pages(&self) -> usize {
        self.max_pages
    }

    pub fn client(&self) -> &HttpClient {
        &self.client
    }

    pub fn resolver_config(&self) -> &HostResolverConfig {
        &self.resolver_config
    }

    pub fn health(&self) -> &Arc<SourceHealthRegistry> {
        &self.health
    }

    /// URL policy covering the archive's base host and configured file-hoster allowlist.
    pub fn url_policy(&self) -> UrlPolicy {
        if self.allow_http_loopback || self.resolver_config.allow_http {
            UrlPolicy::AllowHttpForHosts(self.allowed_hosts.clone())
        } else {
            UrlPolicy::StrictHttps(self.allowed_hosts.clone())
        }
    }

    /// URL policy restricted strictly to this archive's own `base_host`.
    pub fn site_url_policy(&self) -> UrlPolicy {
        let hosts = vec![self.base_host.clone()];
        if self.allow_http_loopback {
            UrlPolicy::AllowHttpForHosts(hosts)
        } else {
            UrlPolicy::StrictHttps(hosts)
        }
    }

    /// Validate a URL against this archive's allowed hosts and scheme policy.
    pub fn validate_url(&self, raw_url: &str) -> SourceResult<Url> {
        self.url_policy().validate(raw_url)
    }

    /// Resolve `href` against `root` and ensure it stays strictly on `self.base_host`.
    pub fn site_url(
        &self,
        href: &str,
        root: &str,
        malformed_msg: &str,
        offsite_msg: &str,
    ) -> SourceResult<String> {
        let base = Url::parse(root).map_err(|_| SourceError::unavailable(malformed_msg))?;
        let joined = base
            .join(href.trim())
            .map_err(|_| SourceError::unavailable(malformed_msg))?;
        let validated = self
            .site_url_policy()
            .validate(joined.as_str())
            .map_err(|_| SourceError::unavailable(offsite_msg))?;
        let host = validated
            .host_str()
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if host != self.base_host {
            return Err(SourceError::unavailable(offsite_msg));
        }
        Ok(validated.to_string())
    }

    /// Fetch an HTML metadata page with per-host pacing, redirect allowlisting,
    /// 4 MiB body cap, Cloudflare challenge detection, and optional `impersonate` fallback.
    pub async fn get_html(&self, url: &str) -> SourceResult<String> {
        let stop = active_stop_token();
        if stop.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return Err(SourceError::cancelled_default());
        }
        if self.health.is_dead(self.name) {
            return Err(SourceError::unavailable(format!(
                "{} marked dead for session",
                self.name
            )));
        }

        let mut opts = RequestOptions::metadata(self.name, self.url_policy());
        opts.cancel = stop.clone();

        match self.client.send(Method::GET, url, opts).await {
            Ok(resp) => {
                let text = resp.text();
                if is_cloudflare_challenge(&text) {
                    return self.handle_cloudflare_block(url, stop.as_ref()).await;
                }
                self.health.record_success(self.name);
                Ok(text)
            }
            Err(err) if err.cancelled => Err(err),
            Err(err) if err.cloudflare_blocked => {
                self.handle_cloudflare_block(url, stop.as_ref()).await
            }
            Err(err) => {
                if err.retryable {
                    self.health.record_failure(self.name);
                }
                Err(err)
            }
        }
    }

    async fn handle_cloudflare_block(
        &self,
        url: &str,
        stop: Option<&CancellationToken>,
    ) -> SourceResult<String> {
        #[cfg(feature = "impersonate")]
        {
            match self.get_html_impersonated(url, stop).await {
                Ok(html) => {
                    self.health.record_success(self.name);
                    return Ok(html);
                }
                Err(err) if err.cancelled => return Err(err),
                Err(_) => {}
            }
        }
        let _ = (url, stop);
        self.health.record_failure(self.name);
        Err(SourceError::cloudflare_blocked(format!(
            "{} requires an interactive Cloudflare challenge",
            self.name
        )))
    }

    #[cfg(feature = "impersonate")]
    async fn get_html_impersonated(
        &self,
        url: &str,
        stop: Option<&CancellationToken>,
    ) -> SourceResult<String> {
        use crate::http::{ImpersonateClient, MAX_METADATA_BYTES};

        let validated = self.url_policy().validate(url)?;
        if stop.is_some_and(CancellationToken::is_cancelled) {
            return Err(SourceError::cancelled_default());
        }
        self.client
            .rate_limiter()
            .wait_for_slot(validated.as_str(), self.name, stop, true)
            .await?;

        let imp = ImpersonateClient::chrome149(Duration::from_secs(30))?;
        let resp = imp
            .inner()
            .get(validated.as_str())
            .send()
            .await
            .map_err(|_| {
                SourceError::unavailable(format!("{} impersonated request failed", self.name))
            })?;

        let status = resp.status();
        self.client
            .rate_limiter()
            .record_status(validated.as_str(), status.as_u16());

        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !ct.contains("text/html") {
            return Err(SourceError::permanent(format!(
                "{} expected an HTML metadata page",
                self.name
            )));
        }

        use futures_util::StreamExt as _;
        let mut body = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res.map_err(|_| {
                SourceError::unavailable(format!("{} impersonated body read failed", self.name))
            })?;
            if stop.is_some_and(CancellationToken::is_cancelled) {
                return Err(SourceError::cancelled_default());
            }
            if body.len().saturating_add(chunk.len()) > MAX_METADATA_BYTES {
                return Err(SourceError::permanent(format!(
                    "{} metadata page is too large",
                    self.name
                )));
            }
            body.extend_from_slice(&chunk);
        }

        let text = String::from_utf8_lossy(&body).into_owned();
        if is_cloudflare_challenge(&text) {
            return Err(SourceError::cloudflare_blocked(format!(
                "{} requires an interactive Cloudflare challenge",
                self.name
            )));
        }
        if status.is_client_error() || status.is_server_error() {
            return Err(SourceError::unavailable(format!(
                "{} HTTP {}",
                self.name,
                status.as_u16()
            )));
        }
        Ok(text)
    }

    /// Fetch an HTML page, optionally memoizing the response under `cache_key`.
    pub async fn get_html_cached(
        &self,
        cache_key: &str,
        url: &str,
        use_cache: bool,
    ) -> SourceResult<String> {
        if use_cache
            && let Some(cached) = self
                .search_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(cache_key)
                .cloned()
        {
            return Ok(cached);
        }

        let html = self.get_html(url).await?;
        if use_cache {
            self.search_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(cache_key.to_string(), html.clone());
        }
        Ok(html)
    }

    /// Paginate through a multi-page catalog, stopping early when `stop_after` returns `true`,
    /// when a page produces no new progress keys, or when `self.max_pages` is reached.
    pub async fn paginate_catalog<F, S>(
        &self,
        start_url: &str,
        cache_prefix: &str,
        use_cache: bool,
        mut parse_page: F,
        mut stop_after: S,
    ) -> SourceResult<Vec<CatalogEntry>>
    where
        F: FnMut(&str, &str) -> SourceResult<CatalogPage>,
        S: FnMut(&[CatalogEntry]) -> bool,
    {
        let mut page = start_url.to_string();
        let mut visited = HashSet::new();
        let mut seen_progress = HashSet::new();
        let mut collected = Vec::new();
        let stop = active_stop_token();

        while !visited.contains(&page) && visited.len() < self.max_pages {
            if stop.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return Err(SourceError::cancelled_default());
            }
            visited.insert(page.clone());

            let cache_key = format!("{}:{}:{cache_prefix}:{page}", self.name, self.platform);
            let html = self.get_html_cached(&cache_key, &page, use_cache).await?;
            let parsed = parse_page(&html, &page)?;

            let mut progress = false;
            for key in parsed.progress_keys {
                if seen_progress.insert(key) {
                    progress = true;
                }
            }

            collected.extend(parsed.entries);
            if stop_after(&collected) {
                break;
            }
            if !progress {
                break;
            }
            let Some(next_url) = parsed.next_url else {
                break;
            };
            page = next_url;
        }

        Ok(collected)
    }

    /// Resolve a Buzzheavier host page using this archive's `HttpClient` and resolver config.
    pub async fn resolve_buzzheavier(
        &self,
        host_page: &str,
        game_page: &str,
        validate_filename: impl Fn(&str) -> SourceResult<()>,
        invalid_path_message: Option<&str>,
    ) -> SourceResult<DownloadCandidate> {
        let stop = active_stop_token();
        resolve_buzzheavier_with_config(
            &self.client,
            &self.resolver_config,
            host_page,
            game_page,
            self.name,
            validate_filename,
            invalid_path_message,
            stop.as_ref(),
        )
        .await
    }

    /// Resolve a Buffdrive host page using this archive's `HttpClient` and resolver config.
    pub async fn resolve_buffdrive(
        &self,
        host_page: &str,
        game_page: &str,
        validate_filename: impl Fn(&str) -> SourceResult<()>,
    ) -> SourceResult<DownloadCandidate> {
        let stop = active_stop_token();
        resolve_buffdrive_with_config(
            &self.client,
            &self.resolver_config,
            host_page,
            game_page,
            self.name,
            validate_filename,
            stop.as_ref(),
        )
        .await
    }

    /// Resolve a Filekeeper host page using this archive's `HttpClient` and resolver config.
    pub async fn resolve_filekeeper(
        &self,
        host_page: &str,
        filename: &str,
        game_page: &str,
        expected_title: Option<&str>,
        filename_matcher: impl Fn(&str, &str) -> bool,
    ) -> SourceResult<DownloadCandidate> {
        let stop = active_stop_token();
        resolve_filekeeper_with_config(
            &self.client,
            &self.resolver_config,
            host_page,
            filename,
            game_page,
            self.name,
            expected_title,
            filename_matcher,
            stop.as_ref(),
        )
        .await
    }

    /// Resolve a MediaFire host page using this archive's `HttpClient` and resolver config.
    pub async fn resolve_mediafire(&self, host_page: &str) -> SourceResult<DownloadCandidate> {
        let stop = active_stop_token();
        resolve_mediafire_with_config(
            &self.client,
            &self.resolver_config,
            host_page,
            self.name,
            stop.as_ref(),
        )
        .await
    }

    /// Return `true` if `host` matches this instance's configured Buzzheavier host list.
    pub fn is_buzzheavier_host(&self, host: &str) -> bool {
        let refs: Vec<&str> = self
            .resolver_config
            .buzzheavier_hosts
            .iter()
            .map(String::as_str)
            .collect();
        host_matches(host, &refs)
    }

    /// Return `true` if `host` matches this instance's configured Buffdrive host list.
    pub fn is_buffdrive_host(&self, host: &str) -> bool {
        let refs: Vec<&str> = self
            .resolver_config
            .buffdrive_hosts
            .iter()
            .map(String::as_str)
            .collect();
        host_matches(host, &refs)
    }

    /// Return `true` if `host` matches this instance's configured Filekeeper host list.
    pub fn is_filekeeper_host(&self, host: &str) -> bool {
        let refs: Vec<&str> = self
            .resolver_config
            .filekeeper_hosts
            .iter()
            .map(String::as_str)
            .collect();
        host_matches(host, &refs)
    }

    /// Return `true` if `host` matches this instance's configured MediaFire host list.
    pub fn is_mediafire_host(&self, host: &str) -> bool {
        let refs: Vec<&str> = self
            .resolver_config
            .mediafire_hosts
            .iter()
            .map(String::as_str)
            .collect();
        host_matches(host, &refs)
    }

    /// Dispatch a validated host mirror URL to the matching resolver in `crate::host_resolvers`.
    pub async fn resolve_host_link(
        &self,
        host_page: &str,
        game_page: &str,
        expected_title: &str,
        validate_filename: impl Fn(&str) -> SourceResult<()>,
        invalid_buzz_message: Option<&str>,
    ) -> SourceResult<DownloadCandidate> {
        let validated = self.validate_url(host_page)?;
        let host = validated
            .host_str()
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        reject_unsupported_host(&host)?;

        if self.is_buzzheavier_host(&host) {
            return self
                .resolve_buzzheavier(
                    validated.as_str(),
                    game_page,
                    validate_filename,
                    invalid_buzz_message,
                )
                .await;
        }
        if self.is_buffdrive_host(&host) {
            return self
                .resolve_buffdrive(validated.as_str(), game_page, validate_filename)
                .await;
        }
        if self.is_filekeeper_host(&host) {
            return self
                .resolve_filekeeper(
                    validated.as_str(),
                    "",
                    game_page,
                    Some(expected_title),
                    filename_matches_title,
                )
                .await;
        }
        if self.is_mediafire_host(&host) {
            let candidate = self.resolve_mediafire(validated.as_str()).await?;
            validate_filename(&candidate.filename)?;
            return Ok(candidate);
        }

        Err(SourceError::unavailable("unsupported base-game host"))
    }

    /// Stream `candidate` into a private `.retrofetch-<name>` staging directory, validate it,
    /// and atomically promote it to `dest_dir` without clobbering existing files.
    pub async fn download(
        &self,
        candidate: &DownloadCandidate,
        dest_dir: &Path,
        progress: Option<ProgressCallback>,
    ) -> SourceResult<PathBuf> {
        let policy = self.url_policy();
        policy.validate(&candidate.url)?;

        let invalid_identity = candidate.source != self.name
            || candidate.filename.is_empty()
            || candidate.filename == "."
            || candidate.filename == ".."
            || candidate.filename.contains('/')
            || candidate.filename.contains('\\');
        if invalid_identity {
            return Err(SourceError::permanent(
                "archive candidate identity is invalid",
            ));
        }

        fs::create_dir_all(dest_dir).map_err(|err| {
            SourceError::permanent(format!(
                "{} failed to create destination directory: {err}",
                self.name
            ))
        })?;

        let safe_name = sanitize_filename_for_dir(&candidate.filename, Some(dest_dir));
        let destination = dest_dir.join(&safe_name);
        let abs_dest_dir = std::path::absolute(dest_dir).unwrap_or_else(|_| dest_dir.to_path_buf());
        let abs_destination =
            std::path::absolute(&destination).unwrap_or_else(|_| destination.clone());
        if !abs_destination.starts_with(&abs_dest_dir) {
            return Err(SourceError::permanent(
                "archive destination escapes target directory",
            ));
        }
        if fs::symlink_metadata(&destination).is_ok() {
            return Err(SourceError::permanent(
                "refusing to overwrite an existing archive file",
            ));
        }

        let staging = dest_dir.join(format!(".retrofetch-{}", self.name));
        if is_symlink_or_non_dir(&staging) {
            return Err(SourceError::permanent(
                "archive staging directory is not a regular directory",
            ));
        }
        fs::create_dir_all(&staging).map_err(|err| {
            SourceError::permanent(format!(
                "{} failed to create staging directory: {err}",
                self.name
            ))
        })?;

        let staged_name = sanitize_filename_for_dir(&candidate.filename, Some(&staging));
        let staged = staging.join(&staged_name);
        let mut part_os = staged.as_os_str().to_os_string();
        part_os.push(".part");
        let part = PathBuf::from(part_os);

        if is_symlink_or_non_regular_file(&staged) || is_symlink_or_non_regular_file(&part) {
            return Err(SourceError::permanent(
                "archive staging file is not a regular file",
            ));
        }

        let opts = StreamOptions::new(self.name)
            .with_client(&self.client)
            .with_expected_size(candidate.expected_size)
            .with_progress(progress)
            .with_url_policy(&policy)
            .with_timeout(Duration::from_secs(60));

        stream_http_download(&candidate.url, &staged, opts).await?;

        let finalized =
            finalize_staged_candidate(&staged, &staging, dest_dir, candidate, "archive")?;
        Ok(finalized.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HostRateLimiter;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn test_console(shortname: &str) -> ConsoleEntry {
        ConsoleEntry {
            shortname: shortname.to_string(),
            display_name: "Nintendo Switch".to_string(),
            class: "C".to_string(),
            igdb_platform_id: None,
            dat_system: None,
            minerva_path: None,
            minerva_paths: Vec::new(),
            archive_org_identifier: None,
            romsfun_slug: None,
            romsretro_slug: None,
            coolrom_slug: None,
            vimm_slug: None,
            extensions: vec![".nsp".to_string()],
            cd_based: false,
            region_alias_of: None,
            region_filter: None,
            skip_reason: None,
        }
    }

    async fn spawn_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str) -> (u16, Vec<(&'static str, String)>, Vec<u8>) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, extra_headers, body) = h(path);
                    let reason = match status {
                        200 => "OK",
                        204 => "No Content",
                        302 => "Found",
                        403 => "Forbidden",
                        404 => "Not Found",
                        _ => "Error",
                    };
                    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
                    for (k, v) in extra_headers {
                        head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    if status != 204 {
                        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
                    }
                    head.push_str("Connection: close\r\n\r\n");
                    let _ = stream.write_all(head.as_bytes()).await;
                    if status != 204 {
                        let _ = stream.write_all(&body).await;
                    }
                });
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), handle)
    }

    fn fast_client() -> HttpClient {
        HttpClient::with_config(
            Duration::from_secs(5),
            Arc::new(HostRateLimiter::new(Duration::ZERO)),
        )
        .unwrap()
    }

    #[test]
    fn extracts_wordpress_entry_content_link_groups() {
        let html = r#"
        <html><body>
          <div class="entry-content">
            <h4>Overview</h4>
            <p><strong>BASE GAME</strong> <a class="shortc-button" href="https://ignore.example/outside">Outside</a></p>
            <h4>Download Links</h4>
            <p><strong>BASE GAME (v0)</strong>
              <a class="shortc-button" href="https://buzzheavier.com/abc123">Buzzheavier</a>
              <a class="shortc-button" href="https://buffdrive.com/xyz789">Buffdrive</a>
            </p>
            <p><strong>UPDATE v1.2.0</strong>
              <a class="shortc-button" href="https://buzzheavier.com/upd111">Update</a>
            </p>
            <p><strong>BASE GAME + Update</strong>
              <a class="shortc-button" href="https://buzzheavier.com/bundled">Bundled</a>
            </p>
            <h4>Notes</h4>
            <p><strong>BASE GAME</strong> <a class="shortc-button" href="https://ignore.example/after">After</a></p>
          </div>
        </body></html>
        "#;

        let groups = extract_wp_download_groups(html);
        assert_eq!(groups.len(), 3);
        assert!(groups[0].is_base_game);
        assert!(!groups[0].is_bundled_or_multipart);
        assert_eq!(
            groups[0].links,
            vec![
                "https://buzzheavier.com/abc123",
                "https://buffdrive.com/xyz789"
            ]
        );
        assert!(!groups[1].is_base_game);
        assert!(groups[1].is_bundled_or_multipart);
        assert!(groups[2].is_base_game);
        assert!(groups[2].is_bundled_or_multipart);
    }

    #[test]
    fn title_matching_and_region_ranking() {
        assert!(title_matches_exact(
            "Metroid Dread Nintendo Switch NSP",
            "Metroid Dread"
        ));
        assert!(!title_matches_exact("Metroid Prime", "Metroid Dread"));
        assert!(is_demo_title("Pikmin 4 Demo Switch"));
        assert!(is_non_base_label("Update v1.1.0"));
        assert!(!is_non_base_label("Download Here"));

        let prio = vec!["USA".to_string(), "World".to_string(), "Europe".to_string()];
        assert_eq!(region_priority_rank("Game (USA).nsp", &prio), 0);
        assert_eq!(region_priority_rank("Game [Europe].nsp", &prio), 2);
        assert_eq!(region_priority_rank("Game (Japan).nsp", &prio), 3);
    }

    #[tokio::test]
    async fn cloudflare_challenge_returns_cloudflare_blocked() {
        let (base_url, handle) = spawn_server(|_| {
            (
                200,
                vec![("Content-Type", "text/html".to_string())],
                b"<html><title>Just a moment...</title><div>cf-browser-verification</div></html>"
                    .to_vec(),
            )
        })
        .await;

        let cfg = SwitchArchiveConfig::new("switch_test", &base_url, &["switch"], &["127.0.0.1"]);
        let archive =
            SwitchArchiveBase::new(&test_console("switch"), cfg).with_client(fast_client());

        let err = archive
            .get_html(&format!("{base_url}/page"))
            .await
            .unwrap_err();
        assert!(err.cloudflare_blocked);
        assert!(!err.retryable);

        handle.abort();
    }

    #[tokio::test]
    async fn resolve_host_link_dispatches_to_buzzheavier_and_downloads_safely() {
        let (base_url2, handle2) = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let origin = format!("http://127.0.0.1:{}", addr.port());
            let origin_clone = origin.clone();
            let jh = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let origin = origin_clone.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 8192];
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let resp = match path {
                            "/abc123" => {
                                let body = r#"<html><head><title>Celeste-BASE-NSP.nsp</title></head><body><a class="download-btn" hx-get="/abc123/download">Download</a></body></html>"#;
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    body.len(),
                                    body
                                )
                                .into_bytes()
                            }
                            "/abc123/download" => format!(
                                "HTTP/1.1 204 No Content\r\nHX-Redirect: {origin}/dl/celeste.nsp\r\nConnection: close\r\n\r\n"
                            )
                            .into_bytes(),
                            "/dl/celeste.nsp" => {
                                let payload = b"FAKE-NSP-PAYLOAD";
                                let mut out = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    payload.len()
                                )
                                .into_bytes();
                                out.extend_from_slice(payload);
                                out
                            }
                            _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_vec(),
                        };
                        let _ = stream.write_all(&resp).await;
                    });
                }
            });
            (origin, jh)
        };

        let archive2 = SwitchArchiveBase::new(
            &test_console("switch"),
            SwitchArchiveConfig::new("switch_test", &base_url2, &["switch"], &["127.0.0.1"]),
        )
        .with_client(fast_client())
        .with_resolver_config(HostResolverConfig {
            allow_http: true,
            buzzheavier_hosts: vec!["127.0.0.1".to_string()],
            ..HostResolverConfig::default()
        });

        let cand = archive2
            .resolve_host_link(
                &format!("{base_url2}/abc123"),
                &format!("{base_url2}/celeste/"),
                "Celeste",
                |_| Ok(()),
                None,
            )
            .await
            .unwrap();
        assert_eq!(cand.filename, "Celeste-BASE-NSP.nsp");
        assert_eq!(cand.url, format!("{base_url2}/dl/celeste.nsp"));

        let tmp = tempfile::TempDir::new().unwrap();
        let saved = archive2.download(&cand, tmp.path(), None).await.unwrap();
        assert_eq!(fs::read(&saved).unwrap(), b"FAKE-NSP-PAYLOAD");

        // Second download to same path refuses to clobber existing file.
        let overwrite_err = archive2
            .download(&cand, tmp.path(), None)
            .await
            .unwrap_err();
        assert!(overwrite_err.message.contains("overwrite"));

        handle2.abort();
    }
}
