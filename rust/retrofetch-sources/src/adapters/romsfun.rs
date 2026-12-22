//! romsfun.com source adapter.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use regex::Regex;
use reqwest::Method;
use scraper::{Html, Selector};
use tracing::warn;
use url::Url;

use retrofetch_core::config::ConsoleEntry;
use retrofetch_core::sanitize::{sanitize_filename, sanitize_filename_for_dir};

use crate::http::{
    HttpClient, RequestOptions, SourceHealthRegistry, UrlPolicy, is_cloudflare_challenge,
};
use crate::transfer::{StreamOptions, active_stop_token, stream_http_download};
use crate::types::{
    BoxFuture, DownloadCandidate, DownloadSource, ProgressCallback, SourceAdapter, SourceError,
    SourceResult,
};

pub const DEFAULT_BASE_URL: &str = "https://romsfun.com/roms/";
const MAX_POPULAR_PAGES: usize = 10;

const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

static SLUG_NORM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-z0-9]+").expect("valid SLUG_NORM_RE"));
static ANCHOR_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("a[href]").expect("valid ANCHOR_SELECTOR"));
static NEXT_PAGE_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(
        "a.next.page-numbers[href], .pagination a.next[href], a[rel=\"next\"][href], a[aria-label=\"Next\"][href]",
    )
    .expect("valid NEXT_PAGE_SELECTOR")
});
static ROMSFUN_TITLE_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(".rf-li-title a[href]").expect("valid ROMSFUN_TITLE_SELECTOR")
});
static ROMSRETRO_TITLE_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse("ul.rr-list h2 a[href]").expect("valid ROMSRETRO_TITLE_SELECTOR")
});
static DOWNLOAD_CONTAINER_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse("#download-container").expect("valid DOWNLOAD_CONTAINER_SELECTOR")
});
static DOWNLOAD_LINK_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse("a#download-link[href]").expect("valid DOWNLOAD_LINK_SELECTOR")
});

/// Source adapter for `romsfun.com` (and shared base for `romsretro.com`).
#[derive(Debug, Clone)]
pub struct RomsfunSource {
    name: &'static str,
    console_entry: ConsoleEntry,
    slug: Option<String>,
    extensions: Vec<String>,
    base_url: String,
    client: HttpClient,
    health: Arc<SourceHealthRegistry>,
    index_cache: Arc<Mutex<HashMap<String, String>>>,
}

impl RomsfunSource {
    pub fn new(console_entry: ConsoleEntry) -> Self {
        let slug = console_entry.romsfun_slug.clone();
        Self::new_with_identity(console_entry, "romsfun", slug, DEFAULT_BASE_URL)
    }

    pub(crate) fn new_with_identity(
        console_entry: ConsoleEntry,
        name: &'static str,
        slug: Option<String>,
        base_url: impl Into<String>,
    ) -> Self {
        let extensions = console_entry.extensions.clone();
        let base_url = normalize_base_url(&base_url.into());
        Self {
            name,
            console_entry,
            slug,
            extensions,
            base_url,
            client: HttpClient::new().expect("default HTTP client"),
            health: Arc::new(SourceHealthRegistry::new()),
            index_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = normalize_base_url(&base_url.into());
        self
    }

    pub fn with_client(mut self, client: HttpClient) -> Self {
        self.client = client;
        self
    }

    pub fn console_entry(&self) -> &ConsoleEntry {
        &self.console_entry
    }

    pub fn slug(&self) -> Option<&str> {
        self.slug.as_deref().filter(|s| !s.is_empty())
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn index_url(&self, slug: &str) -> SourceResult<String> {
        let encoded = utf8_percent_encode(slug, PATH_SEGMENT_ENCODE_SET).to_string();
        let base = Url::parse(&self.base_url)
            .map_err(|_| SourceError::permanent(format!("{} invalid base URL", self.name)))?;
        base.join(&format!("{encoded}/"))
            .map(|u| u.to_string())
            .map_err(|_| SourceError::permanent(format!("{} invalid index URL", self.name)))
    }

    async fn get_html(&self, url: &str) -> SourceResult<String> {
        let stop = active_stop_token();
        if stop.as_ref().is_some_and(|t| t.is_cancelled()) {
            return Err(SourceError::cancelled_default());
        }
        if self.health.is_dead(self.name) {
            return Err(SourceError::unavailable(format!(
                "{} marked dead for session",
                self.name
            )));
        }

        let mut opts =
            RequestOptions::metadata(self.name, UrlPolicy::Unrestricted).require_html(false);
        opts.cancel = stop;

        match self.client.send(Method::GET, url, opts).await {
            Ok(resp) => {
                let text = resp.text();
                if is_cloudflare_challenge(&text) {
                    self.health.record_failure(self.name);
                    return Err(SourceError::cloudflare_blocked(format!(
                        "{} Cloudflare challenge ({})",
                        self.name,
                        resp.status.as_u16()
                    )));
                }
                self.health.record_success(self.name);
                Ok(text)
            }
            Err(err) => {
                if err.cancelled {
                    return Err(err);
                }
                self.health.record_failure(self.name);
                if err.cloudflare_blocked
                    || err.message.contains("HTTP 403")
                    || err.message.contains("HTTP 503")
                {
                    return Err(SourceError::cloudflare_blocked(format!(
                        "{} Cloudflare challenge ({})",
                        self.name, err.message
                    )));
                }
                Err(err)
            }
        }
    }

    fn extract_game_links(body: &str, page_url: &str) -> Vec<(String, String)> {
        let Ok(base) = Url::parse(page_url) else {
            return Vec::new();
        };
        let doc = Html::parse_document(body);
        let mut links = Vec::new();
        let mut seen = HashSet::new();

        for selector in [&*ROMSFUN_TITLE_SELECTOR, &*ROMSRETRO_TITLE_SELECTOR] {
            for anchor in doc.select(selector) {
                let Some(href) = anchor.value().attr("href") else {
                    continue;
                };
                if href.is_empty() || href.starts_with('#') || href.starts_with('?') {
                    continue;
                }
                let Ok(joined) = base.join(href) else {
                    continue;
                };
                let title = anchor
                    .text()
                    .collect::<String>()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if title.is_empty() || !seen.insert(joined.to_string()) {
                    continue;
                }
                links.push((title, joined.to_string()));
            }
            if !links.is_empty() {
                break;
            }
        }
        links
    }

    fn link_slug_matches(segment: &str, target_norm: &str, slug: &str) -> bool {
        let seg = segment
            .trim_matches('/')
            .trim_end_matches(".html")
            .to_ascii_lowercase();
        let target = target_norm.to_ascii_lowercase();
        if seg == target {
            return true;
        }
        if seg.strip_suffix("-rom") == Some(target.as_str()) {
            return true;
        }
        let suffix = format!("-{}-rom", slug.to_ascii_lowercase());
        seg.strip_suffix(&suffix) == Some(target.as_str())
    }

    fn parse_popular_titles(body: &str, slug: &str) -> Vec<String> {
        let base = format!("https://romsfun.com/roms/{slug}/");
        let mut titles = Vec::new();
        let mut seen = HashSet::new();

        for (title, _) in Self::extract_game_links(body, &base) {
            let key = title.to_ascii_lowercase();
            if seen.insert(key) {
                titles.push(title);
            }
        }
        if !titles.is_empty() {
            return titles;
        }

        let doc = Html::parse_document(body);
        let slug_needle = format!("/{}/", slug.to_ascii_lowercase());
        for anchor in doc.select(&ANCHOR_SELECTOR) {
            let Some(href) = anchor.value().attr("href") else {
                continue;
            };
            let href_lc = href.to_ascii_lowercase();
            let Some(pos) = href_lc.find(&slug_needle) else {
                continue;
            };
            let rest = href[pos + slug_needle.len()..].trim_end_matches('/');
            if rest.is_empty() || rest.contains('/') || rest.contains('?') {
                continue;
            }
            let title = anchor
                .text()
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if title.is_empty() || !seen.insert(title.to_ascii_lowercase()) {
                continue;
            }
            titles.push(title);
        }
        titles
    }

    fn parse_next_page_url(body: &str, current_url: &str) -> Option<String> {
        let doc = Html::parse_document(body);
        let next = doc.select(&NEXT_PAGE_SELECTOR).next()?;
        let href = next.value().attr("href")?.trim();
        if href.is_empty() || href.starts_with('#') {
            return None;
        }
        let base = Url::parse(current_url).ok()?;
        let mut next_url = base.join(href).ok()?;
        next_url.set_fragment(None);
        (next_url.host_str() == base.host_str()).then(|| next_url.to_string())
    }

    fn parse_matching_game_url(
        body: &str,
        index_url: &str,
        slug: &str,
        target_norm: &str,
    ) -> Option<String> {
        for (title, link) in Self::extract_game_links(body, index_url) {
            let segment = Url::parse(&link)
                .ok()
                .and_then(|url| {
                    url.path()
                        .trim_matches('/')
                        .rsplit('/')
                        .next()
                        .map(str::to_string)
                })
                .unwrap_or_default();
            if Self::link_slug_matches(&segment, target_norm, slug)
                || Self::link_slug_matches(&normalize_slug_title(&title), target_norm, slug)
            {
                return Some(link);
            }
        }

        let doc = Html::parse_document(body);
        let slug_needle = format!("/{}/", slug.to_ascii_lowercase());
        let base = Url::parse(index_url).ok()?;
        for anchor in doc.select(&ANCHOR_SELECTOR) {
            let Some(href) = anchor.value().attr("href") else {
                continue;
            };
            let href_lc = href.to_ascii_lowercase();
            let Some(pos) = href_lc.find(&slug_needle) else {
                continue;
            };
            let after_slug = &href_lc[pos + slug_needle.len()..];
            if after_slug.contains(target_norm)
                && let Ok(joined) = base.join(href)
            {
                return Some(joined.to_string());
            }
        }
        None
    }

    fn search_url(&self, title: &str) -> Option<String> {
        let base = Url::parse(&self.base_url).ok()?;
        let mut search = base.join("/").ok()?;
        search.set_query(None);
        let query: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("s", title)
            .finish();
        search.set_query(Some(&query));
        Some(search.to_string())
    }

    fn parse_listing_links(body: &str, page_url: &str) -> Vec<(String, String)> {
        let Ok(base) = Url::parse(page_url) else {
            return Vec::new();
        };
        let doc = Html::parse_document(body);
        let mut links = Vec::new();
        let mut seen = HashSet::new();
        for anchor in doc.select(&ANCHOR_SELECTOR) {
            let Some(href) = anchor.value().attr("href") else {
                continue;
            };
            let Ok(joined) = base.join(href) else {
                continue;
            };
            let path = joined.path().trim_end_matches('/');
            if !path.contains("/download/") {
                continue;
            }
            let Some(last) = path.rsplit('/').next() else {
                continue;
            };
            if last.is_empty() || !last.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let label = anchor
                .text()
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if seen.insert(joined.to_string()) {
                links.push((label, joined.to_string()));
            }
        }
        links
    }

    fn select_listing_link(
        links: &[(String, String)],
        region_priority: &[String],
    ) -> Option<String> {
        if links.is_empty() {
            return None;
        }
        let defaults: Vec<String> = ["USA", "World", "Europe", "Japan"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let priority = if region_priority.is_empty() {
            &defaults
        } else {
            region_priority
        };
        for region in priority {
            let needle = format!("({})", region.to_ascii_lowercase());
            if let Some((_, url)) = links
                .iter()
                .find(|(label, _)| label.to_ascii_lowercase().contains(&needle))
            {
                return Some(url.clone());
            }
        }
        Some(links[0].1.clone())
    }

    fn extract_direct_download_href(html: &str, page_url: &str) -> Option<String> {
        let doc = Html::parse_document(html);
        let base = Url::parse(page_url).ok()?;
        for anchor in doc.select(&ANCHOR_SELECTOR) {
            let Some(href) = anchor.value().attr("href") else {
                continue;
            };
            let trimmed = href.trim();
            if trimmed.is_empty() || trimmed == "#" {
                continue;
            }
            let Ok(joined) = base.join(trimmed) else {
                continue;
            };
            if joined.scheme() == "http" || joined.scheme() == "https" {
                return Some(joined.to_string());
            }
        }
        None
    }

    fn parse_download_page_metadata(
        &self,
        html: &str,
        page_url: &str,
    ) -> SourceResult<(Option<String>, u64, String)> {
        let doc = Html::parse_document(html);
        if let Some(href) = doc
            .select(&DOWNLOAD_LINK_SELECTOR)
            .next()
            .and_then(|anchor| anchor.value().attr("href"))
            .map(str::trim)
            .filter(|href| !href.is_empty() && *href != "#")
            && let Ok(base) = Url::parse(page_url)
            && let Ok(joined) = base.join(href)
            && (joined.scheme() == "http" || joined.scheme() == "https")
        {
            return Ok((Some(joined.to_string()), 0, String::new()));
        }
        let Some(container) = doc.select(&DOWNLOAD_CONTAINER_SELECTOR).next() else {
            return Err(SourceError::unavailable(format!(
                "{} download page has no download container",
                self.name
            )));
        };
        let countdown = container
            .value()
            .attr("data-countdown")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
            .min(120);
        let ajax_base = Url::parse(page_url).map_err(|_| {
            SourceError::unavailable(format!("{} invalid download page URL", self.name))
        })?;
        let ajax_url = container
            .value()
            .attr("data-ajax-url")
            .filter(|s| !s.is_empty())
            .and_then(|href| ajax_base.join(href).ok())
            .unwrap_or_else(|| {
                ajax_base
                    .join("/wp-admin/admin-ajax.php")
                    .unwrap_or_else(|_| ajax_base.clone())
            });
        Ok((None, countdown, ajax_url.to_string()))
    }

    async fn resolve_romsfun_download_page(
        &self,
        html: &str,
        page_url: &str,
    ) -> SourceResult<String> {
        let (direct_link, countdown, ajax_url) =
            self.parse_download_page_metadata(html, page_url)?;
        if let Some(direct) = direct_link {
            return Ok(direct);
        }

        let mut ticket_opts =
            RequestOptions::metadata(self.name, UrlPolicy::Unrestricted).require_html(false);
        ticket_opts.form = Some(vec![("action".to_string(), "k_get_download".to_string())]);
        ticket_opts.headers.insert(
            reqwest::header::REFERER,
            reqwest::header::HeaderValue::from_str(page_url).map_err(|_| {
                SourceError::unavailable(format!("{} invalid download referer", self.name))
            })?,
        );
        let response = self
            .client
            .send(Method::POST, &ajax_url, ticket_opts)
            .await?;
        let ticket_json: serde_json::Value =
            serde_json::from_str(&response.text()).map_err(|_| {
                SourceError::unavailable(format!("{} invalid download ticket", self.name))
            })?;
        if !ticket_json
            .get("success")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            let message = ticket_json
                .pointer("/data/message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("download ticket request failed");
            return Err(SourceError::unavailable(format!(
                "{} {}",
                self.name, message
            )));
        }
        let ticket = ticket_json
            .pointer("/data/ticket")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                SourceError::unavailable(format!("{} missing download ticket", self.name))
            })?;
        if countdown > 0 {
            tokio::time::sleep(Duration::from_secs(countdown)).await;
        }
        for attempt in 0..4 {
            let mut link_opts =
                RequestOptions::metadata(self.name, UrlPolicy::Unrestricted).require_html(false);
            link_opts.form = Some(vec![
                ("action".to_string(), "k_get_download".to_string()),
                ("ticket".to_string(), ticket.to_string()),
            ]);
            link_opts.headers.insert(
                reqwest::header::REFERER,
                reqwest::header::HeaderValue::from_str(page_url).map_err(|_| {
                    SourceError::unavailable(format!("{} invalid download referer", self.name))
                })?,
            );
            let response = self.client.send(Method::POST, &ajax_url, link_opts).await?;
            let payload: serde_json::Value =
                serde_json::from_str(&response.text()).map_err(|_| {
                    SourceError::unavailable(format!("{} invalid download response", self.name))
                })?;
            if payload
                .get("success")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
                && let Some(html) = payload
                    .pointer("/data/html")
                    .and_then(serde_json::Value::as_str)
            {
                if let Some(direct) = Self::extract_direct_download_href(html, &ajax_url) {
                    return Ok(direct);
                }
                return Err(SourceError::unavailable(format!(
                    "{} download page has no direct link",
                    self.name
                )));
            }
            if payload
                .pointer("/data/code")
                .and_then(serde_json::Value::as_str)
                == Some("too_early")
                && attempt < 3
            {
                let wait = payload
                    .pointer("/data/wait_left")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(1)
                    .min(30);
                tokio::time::sleep(Duration::from_secs(wait)).await;
                continue;
            }
            let message = payload
                .pointer("/data/message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("download link request failed");
            return Err(SourceError::unavailable(format!(
                "{} {}",
                self.name, message
            )));
        }
        Err(SourceError::unavailable(format!(
            "{} download link was not ready",
            self.name
        )))
    }

    fn parse_download_url(game_body: &str, game_url: &str) -> Option<String> {
        let doc = Html::parse_document(game_body);
        let base = Url::parse(game_url).ok()?;

        for anchor in doc.select(&ANCHOR_SELECTOR) {
            let Some(href) = anchor.value().attr("href") else {
                continue;
            };
            let text_lc = anchor.text().collect::<String>().to_ascii_lowercase();
            if !text_lc.contains("download") && !text_lc.contains("get rom") {
                continue;
            }
            let href_lc = href.to_ascii_lowercase();
            let Ok(joined) = base.join(href) else {
                continue;
            };
            let path_lc = joined.path().to_ascii_lowercase();
            let has_file_ext = path_lc
                .rsplit('/')
                .next()
                .is_some_and(|name| name.contains('.'));
            if href_lc.contains("download") || has_file_ext {
                return Some(joined.to_string());
            }
        }
        None
    }
}

fn normalize_base_url(raw: &str) -> String {
    format!("{}/", raw.trim_end_matches('/'))
}

fn normalize_slug_title(title: &str) -> String {
    SLUG_NORM_RE
        .replace_all(&title.to_ascii_lowercase(), "-")
        .trim_matches('-')
        .to_string()
}

fn safe_dest_path(dest_dir: &Path, filename: &str, source_name: &str) -> SourceResult<PathBuf> {
    if filename.is_empty()
        || filename == "."
        || filename == ".."
        || filename.contains('/')
        || filename.contains('\\')
    {
        return Err(SourceError::permanent(format!(
            "{source_name} candidate filename is invalid"
        )));
    }
    let sanitized = sanitize_filename_for_dir(filename, Some(dest_dir));
    let dest = dest_dir.join(&sanitized);
    let abs_dir = std::path::absolute(dest_dir).unwrap_or_else(|_| dest_dir.to_path_buf());
    let abs_dest = std::path::absolute(&dest).unwrap_or_else(|_| dest.clone());
    if !abs_dest.starts_with(&abs_dir) {
        return Err(SourceError::permanent(format!(
            "{source_name} destination escapes target directory"
        )));
    }
    Ok(dest)
}

impl DownloadSource for RomsfunSource {
    fn name(&self) -> &str {
        self.name
    }

    fn download<'a>(
        &'a self,
        candidate: &'a DownloadCandidate,
        dest_dir: &'a Path,
        progress: Option<ProgressCallback>,
    ) -> BoxFuture<'a, SourceResult<PathBuf>> {
        Box::pin(async move {
            if self.health.is_dead(self.name) {
                return Err(SourceError::unavailable(format!(
                    "{} marked dead for session",
                    self.name
                )));
            }
            std::fs::create_dir_all(dest_dir).map_err(|err| {
                SourceError::unavailable(format!(
                    "{} failed to create destination directory: {err}",
                    self.name
                ))
            })?;
            let final_path = safe_dest_path(dest_dir, &candidate.filename, self.name)?;
            let opts = StreamOptions::new(self.name)
                .with_client(&self.client)
                .with_expected_size(candidate.expected_size)
                .with_progress(progress)
                .with_timeout(Duration::from_secs(60));

            match stream_http_download(&candidate.url, &final_path, opts).await {
                Ok(result) => {
                    self.health.record_success(self.name);
                    Ok(result.path)
                }
                Err(err) => {
                    if !err.cancelled {
                        self.health.record_failure(self.name);
                    }
                    Err(err)
                }
            }
        })
    }
}

impl SourceAdapter for RomsfunSource {
    fn find_url_for_game<'a>(
        &'a self,
        title: &'a str,
        region_priority: &'a [String],
    ) -> BoxFuture<'a, SourceResult<Option<DownloadCandidate>>> {
        Box::pin(async move {
            let Some(slug) = self.slug().map(str::to_string) else {
                return Ok(None);
            };
            let target_norm = normalize_slug_title(title);
            if target_norm.is_empty() {
                return Ok(None);
            }
            let index_url = self.index_url(&slug)?;

            let cached_body = {
                let guard = self.index_cache.lock().unwrap_or_else(|e| e.into_inner());
                guard.get(&index_url).cloned()
            };
            let body = match cached_body {
                Some(b) => b,
                None => match self.get_html(&index_url).await {
                    Ok(fetched) => {
                        let mut guard = self.index_cache.lock().unwrap_or_else(|e| e.into_inner());
                        guard.insert(index_url.clone(), fetched.clone());
                        fetched
                    }
                    Err(err) if err.cancelled => return Err(err),
                    Err(err) => {
                        warn!(source = self.name, error = %err, "index fetch failed");
                        return Ok(None);
                    }
                },
            };

            let mut game_url =
                Self::parse_matching_game_url(&body, &index_url, &slug, &target_norm);
            if game_url.is_none()
                && let Some(search_url) = self.search_url(title)
                && let Ok(search_body) = self.get_html(&search_url).await
            {
                game_url =
                    Self::parse_matching_game_url(&search_body, &search_url, &slug, &target_norm);
            }
            let Some(game_url) = game_url else {
                return Ok(None);
            };

            let game_body = match self.get_html(&game_url).await {
                Ok(b) => b,
                Err(err) if err.cancelled => return Err(err),
                Err(_) => return Ok(None),
            };

            let Some(mut download_url) = Self::parse_download_url(&game_body, &game_url) else {
                return Ok(None);
            };
            if let Ok(parsed) = Url::parse(&download_url) {
                let base_host = Url::parse(&self.base_url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string));
                let path = parsed.path().trim_end_matches('/');
                let last = path.rsplit('/').next().unwrap_or("");
                let intermediate = base_host.as_deref() == parsed.host_str()
                    && path.contains("/download/")
                    && !last.contains('.');
                if intermediate {
                    let page_html = self.get_html(&download_url).await?;
                    let listing = Self::parse_listing_links(&page_html, &download_url);
                    if let Some(next_url) = Self::select_listing_link(&listing, region_priority) {
                        download_url = next_url;
                    }
                    let page_html = self.get_html(&download_url).await?;
                    if Html::parse_document(&page_html)
                        .select(&DOWNLOAD_CONTAINER_SELECTOR)
                        .next()
                        .is_some()
                    {
                        download_url = self
                            .resolve_romsfun_download_page(&page_html, &download_url)
                            .await?;
                    }
                }
            }

            let default_ext = self.extensions.first().map(String::as_str).unwrap_or("");
            let url_basename = Url::parse(&download_url)
                .ok()
                .and_then(|u| {
                    let trimmed = u.path().trim_end_matches('/');
                    let seg = trimmed.rsplit('/').next()?;
                    if seg.is_empty() {
                        None
                    } else {
                        Some(percent_decode_str(seg).decode_utf8_lossy().into_owned())
                    }
                })
                .filter(|s| !s.is_empty());

            let raw_name = url_basename.unwrap_or_else(|| format!("{target_norm}{default_ext}"));
            let filename = sanitize_filename(&raw_name, "_");

            let mut candidate = DownloadCandidate::new(download_url, filename, self.name);
            candidate
                .extra
                .insert("game_page".to_string(), serde_json::Value::String(game_url));
            Ok(Some(candidate))
        })
    }

    fn list_popular<'a>(
        &'a self,
        limit: usize,
        _region_priority: &'a [String],
    ) -> BoxFuture<'a, SourceResult<Vec<String>>> {
        Box::pin(async move {
            let Some(slug) = self.slug().map(str::to_string) else {
                return Ok(Vec::new());
            };
            let mut page_url = self.index_url(&slug)?;
            let mut visited = HashSet::new();
            let mut titles = Vec::new();
            let mut seen = HashSet::new();

            while visited.len() < MAX_POPULAR_PAGES && visited.insert(page_url.clone()) {
                let body = self.get_html(&page_url).await?;
                let mut added = 0usize;
                for title in Self::parse_popular_titles(&body, &slug) {
                    let key = title.to_ascii_lowercase();
                    if seen.insert(key) {
                        titles.push(title);
                        added += 1;
                        if limit > 0 && titles.len() >= limit {
                            return Ok(titles);
                        }
                    }
                }
                if added == 0 {
                    break;
                }
                let Some(next) = Self::parse_next_page_url(&body, &page_url) else {
                    break;
                };
                page_url = next;
            }

            Ok(titles)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn test_console(slug: Option<&str>) -> ConsoleEntry {
        ConsoleEntry {
            shortname: "gba".to_string(),
            display_name: "Game Boy Advance".to_string(),
            class: "A".to_string(),
            igdb_platform_id: None,
            dat_system: None,
            minerva_path: None,
            minerva_paths: Vec::new(),
            archive_org_identifier: None,
            romsfun_slug: slug.map(str::to_string),
            romsretro_slug: None,
            coolrom_slug: None,
            vimm_slug: None,
            extensions: vec![".zip".to_string()],
            cd_based: false,
            region_alias_of: None,
            region_filter: None,
            skip_reason: None,
        }
    }

    async fn spawn_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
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
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, ct, body) = h(path);
                    let reason = match status {
                        200 => "OK",
                        403 => "Forbidden",
                        404 => "Not Found",
                        _ => "Error",
                    };
                    let head = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                });
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), handle)
    }

    async fn spawn_request_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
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
                    let mut buf = vec![0u8; 16 * 1024];
                    let mut n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let head_end = buf[..n]
                        .windows(4)
                        .position(|w| w == b"\r\n\r\n")
                        .map(|i| i + 4);
                    let content_length = String::from_utf8_lossy(&buf[..n])
                        .to_ascii_lowercase()
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:").map(str::trim))
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    if let Some(end) = head_end {
                        while n < end + content_length && n < buf.len() {
                            let read = stream.read(&mut buf[n..]).await.unwrap_or(0);
                            if read == 0 {
                                break;
                            }
                            n += read;
                        }
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let (status, ct, body) = h(&req);
                    let reason = match status {
                        200 => "OK",
                        404 => "Not Found",
                        _ => "Error",
                    };
                    let head = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                });
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), handle)
    }

    #[test]
    fn parse_popular_and_download_html() {
        let index_html = r#"
            <html><body>
              <a href="/roms/game-boy-advance/pokemon-emerald.html">Pok&eacute;mon Emerald</a>
              <a href="/roms/game-boy-advance/pokemon-emerald.html">Pokémon Emerald</a>
              <a href="/roms/game-boy-advance/metroid-fusion.html">Metroid Fusion</a>
              <a href="/roms/game-boy-advance/nested/ignore.html">Ignored Nested</a>
            </body></html>
        "#;
        let titles = RomsfunSource::parse_popular_titles(index_html, "game-boy-advance");
        assert_eq!(titles, vec!["Pokémon Emerald", "Metroid Fusion"]);

        let game_url = RomsfunSource::parse_matching_game_url(
            index_html,
            "https://romsfun.com/roms/game-boy-advance/",
            "game-boy-advance",
            "metroid-fusion",
        );
        assert_eq!(
            game_url.as_deref(),
            Some("https://romsfun.com/roms/game-boy-advance/metroid-fusion.html")
        );

        let game_html = r#"
            <html><body>
              <a href="/download/Metroid%20Fusion%20(USA).zip">Download Now</a>
            </body></html>
        "#;
        let dl = RomsfunSource::parse_download_url(
            game_html,
            "https://romsfun.com/roms/game-boy-advance/metroid-fusion.html",
        );
        assert_eq!(
            dl.as_deref(),
            Some("https://romsfun.com/download/Metroid%20Fusion%20(USA).zip")
        );

        let retro_index_html = r#"
            <html><body>
              <ul class="grid rr-list" id="rr-posts-list">
                <li class="gc"><article class="shell"><div class="cap">
                  <h2><a href="https://romsretro.com/aladdin-rom/">Aladdin</a></h2>
                </div></article></li>
              </ul>
            </body></html>
        "#;
        assert_eq!(
            RomsfunSource::parse_popular_titles(retro_index_html, "snes"),
            vec!["Aladdin"]
        );
        assert_eq!(
            RomsfunSource::parse_matching_game_url(
                retro_index_html,
                "https://romsretro.com/roms/snes/",
                "snes",
                "aladdin",
            )
            .as_deref(),
            Some("https://romsretro.com/aladdin-rom/")
        );
        let retro_game_html = r#"
            <html><body>
              <a href="https://dl.romsretro.com/roms/7/Aladdin_Rom_USA%5Bromsretro.com%5D.zip">Download Aladdin Rom(USA)</a>
            </body></html>
        "#;
        assert_eq!(
            RomsfunSource::parse_download_url(
                retro_game_html,
                "https://romsretro.com/aladdin-rom/",
            )
            .as_deref(),
            Some("https://dl.romsretro.com/roms/7/Aladdin_Rom_USA%5Bromsretro.com%5D.zip")
        );
    }

    #[tokio::test]
    async fn list_popular_and_find_url_over_loopback() {
        let (base, handle) = spawn_server(|path| match path {
            "/roms/game-boy-advance/" => (
                200,
                "text/html",
                br#"<html><body>
                    <a href="/roms/game-boy-advance/metroid-fusion.html">Metroid Fusion</a>
                    <a class="next page-numbers" href="/roms/game-boy-advance/page/2/">Next</a>
                </body></html>"#
                    .to_vec(),
            ),
            "/roms/game-boy-advance/page/2/" => (
                200,
                "text/html",
                br#"<html><body>
                    <a href="/roms/game-boy-advance/golden-sun.html">Golden Sun</a>
                </body></html>"#
                    .to_vec(),
            ),
            "/roms/game-boy-advance/metroid-fusion.html" => (
                200,
                "text/html",
                br#"<html><body>
                    <a href="/download/Metroid%20Fusion.zip">Get ROM</a>
                </body></html>"#
                    .to_vec(),
            ),
            _ => (404, "text/plain", b"missing".to_vec()),
        })
        .await;

        let source = RomsfunSource::new(test_console(Some("game-boy-advance")))
            .with_base_url(format!("{base}/roms/"));
        assert_eq!(source.name(), "romsfun");

        let popular = source.list_popular(10, &[]).await.unwrap();
        assert_eq!(popular, vec!["Metroid Fusion", "Golden Sun"]);

        let cand = source
            .find_url_for_game("Metroid Fusion", &[])
            .await
            .unwrap()
            .expect("candidate");
        assert_eq!(cand.source, "romsfun");
        assert_eq!(cand.filename, "Metroid Fusion.zip");
        assert!(cand.url.ends_with("/download/Metroid%20Fusion.zip"));

        handle.abort();
    }

    #[tokio::test]
    async fn resolves_ajax_download_page_over_loopback() {
        let (base, handle) = spawn_request_server(|raw| {
            let method = raw.lines().next().and_then(|l| l.split_whitespace().next()).unwrap_or("");
            let path = raw.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("");
            let json = |body: &str| (200, "application/json", body.as_bytes().to_vec());
            let html = |body: &str| (200, "text/html", body.as_bytes().to_vec());
            match (method, path) {
                ("GET", "/roms/game-boy-advance/") => html(
                    r#"<html><body><h3 class="rf-li-title"><a href="/roms/game-boy-advance/metroid-fusion.html">Metroid Fusion</a></h3></body></html>"#,
                ),
                ("GET", "/roms/game-boy-advance/metroid-fusion.html") => html(
                    r#"<html><body><a href="/download/metroid-fusion-1">Download ROM</a></body></html>"#,
                ),
                ("GET", "/download/metroid-fusion-1") => html(
                    r#"<html><body>
                        <a href="/download/metroid-fusion-1/1">Metroid Fusion (Europe)</a>
                        <a href="/download/metroid-fusion-1/3">Metroid Fusion (USA)</a>
                    </body></html>"#,
                ),
                ("GET", "/download/metroid-fusion-1/3") => html(
                    r##"<html><body><div id="download-container" data-countdown="0" data-ajax-url="/wp-admin/admin-ajax.php"><a id="download-link" href="#">Download</a></div></body></html>"##,
                ),
                ("POST", "/wp-admin/admin-ajax.php") if raw.contains("ticket=tok") => json(
                    r#"{"success":true,"data":{"html":"<a id=\"download-link\" href=\"https://cdn.example/Metroid%20Fusion%20(USA).zip\">Download</a>"}}"#,
                ),
                ("POST", "/wp-admin/admin-ajax.php") if raw.contains("action=k_get_download") => {
                    json(r#"{"success":true,"data":{"ticket":"tok"}}"#)
                }
                _ => (404, "text/plain", Vec::new()),
            }
        })
        .await;

        let source = RomsfunSource::new(test_console(Some("game-boy-advance")))
            .with_base_url(format!("{base}/roms/"));
        let cand = source
            .find_url_for_game("Metroid Fusion", &["USA".into(), "Europe".into()])
            .await
            .unwrap()
            .expect("candidate");
        assert_eq!(cand.filename, "Metroid Fusion (USA).zip");
        assert_eq!(cand.url, "https://cdn.example/Metroid%20Fusion%20(USA).zip");
        handle.abort();
    }

    #[tokio::test]
    async fn cloudflare_challenge_returns_cloudflare_blocked() {
        let (base, handle) = spawn_server(|_| {
            (
                200,
                "text/html",
                b"<html><title>Just a moment...</title><div>cf-browser-verification</div></html>"
                    .to_vec(),
            )
        })
        .await;

        let source = RomsfunSource::new(test_console(Some("game-boy-advance")))
            .with_base_url(format!("{base}/roms/"));

        let err = source.list_popular(5, &[]).await.unwrap_err();
        assert!(err.cloudflare_blocked);

        // find_url_for_game logs and returns Ok(None) on Cloudflare block
        let found = source
            .find_url_for_game("Metroid Fusion", &[])
            .await
            .unwrap();
        assert!(found.is_none());

        handle.abort();
    }
}
