//! romsfun.com source adapter.
//!
//! Direct async Rust port of `retrofetch/sources/romsfun.py` and
//! `retrofetch/sources/_cloudflare_base.py`.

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
    Selector::parse("a.next.page-numbers[href], .pagination a.next[href], a[rel=\"next\"][href]")
        .expect("valid NEXT_PAGE_SELECTOR")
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

    fn parse_popular_titles(body: &str, slug: &str) -> Vec<String> {
        let doc = Html::parse_document(body);
        let slug_needle = format!("/{}/", slug.to_ascii_lowercase());
        let mut titles = Vec::new();
        let mut seen = HashSet::new();

        for anchor in doc.select(&ANCHOR_SELECTOR) {
            let Some(href) = anchor.value().attr("href") else {
                continue;
            };
            let href_lc = href.to_ascii_lowercase();
            let Some(pos) = href_lc.find(&slug_needle) else {
                continue;
            };
            let rest = href[pos + slug_needle.len()..].trim_end_matches('/');
            if rest.is_empty() || rest.contains('/') {
                continue;
            }
            let title = anchor
                .text()
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if title.is_empty() {
                continue;
            }
            let key = title.to_ascii_lowercase();
            if seen.insert(key) {
                titles.push(title);
            }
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
        let next_url = base.join(href).ok()?;
        (next_url.host_str() == base.host_str()).then(|| next_url.to_string())
    }

    fn parse_matching_game_url(
        body: &str,
        index_url: &str,
        slug: &str,
        target_norm: &str,
    ) -> Option<String> {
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

    fn parse_download_url(game_body: &str, game_url: &str) -> Option<String> {
        let doc = Html::parse_document(game_body);
        let base = Url::parse(game_url).ok()?;

        for anchor in doc.select(&ANCHOR_SELECTOR) {
            let Some(href) = anchor.value().attr("href") else {
                continue;
            };
            let href_lc = href.to_ascii_lowercase();
            if !href_lc.contains("download") {
                continue;
            }
            let text_lc = anchor.text().collect::<String>().to_ascii_lowercase();
            if (text_lc.contains("download") || text_lc.contains("get rom"))
                && let Ok(joined) = base.join(href)
            {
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
        _region_priority: &'a [String],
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

            let Some(game_url) =
                Self::parse_matching_game_url(&body, &index_url, &slug, &target_norm)
            else {
                return Ok(None);
            };

            let game_body = match self.get_html(&game_url).await {
                Ok(b) => b,
                Err(err) if err.cancelled => return Err(err),
                Err(_) => return Ok(None),
            };

            let Some(download_url) = Self::parse_download_url(&game_body, &game_url) else {
                return Ok(None);
            };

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
