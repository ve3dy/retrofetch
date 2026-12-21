//! coolrom.com.au catalog-only source adapter.
//!
//! Direct async Rust port of `retrofetch/sources/coolrom.py`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use regex::Regex;
use reqwest::Method;
use scraper::{Html, Selector};
use tracing::warn;

use retrofetch_core::config::ConsoleEntry;

use crate::http::{
    HttpClient, RequestOptions, SourceHealthRegistry, UrlPolicy, is_cloudflare_challenge,
};
use crate::transfer::active_stop_token;
use crate::types::{
    BoxFuture, DownloadCandidate, DownloadSource, ProgressCallback, SourceAdapter, SourceError,
    SourceResult,
};

pub const DEFAULT_BASE_URL: &str = "https://coolrom.com.au";
const SOURCE_NAME: &str = "coolrom";

const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

static TOP25_SECTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)Top 25 .*? ROMs</b></font></center><br>(.*?)(?:</font>\s*</td></tr></table>|<br>\s*</font>\s*</td></tr></table>)",
    )
    .expect("valid TOP25_SECTION_RE")
});
static ANCHOR_TITLE_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("a[href][title]").expect("valid ANCHOR_TITLE_SELECTOR"));

/// Catalog-only source adapter for CoolROM (`coolrom.com.au`).
///
/// CoolROM can intermittently return Cloudflare challenge pages; when that happens,
/// `list_popular` records a failure and returns an empty list so ranking can fall back.
#[derive(Debug, Clone)]
pub struct CoolRomSource {
    console_entry: ConsoleEntry,
    slug: Option<String>,
    base_url: String,
    client: HttpClient,
    health: Arc<SourceHealthRegistry>,
}

impl CoolRomSource {
    pub fn new(console_entry: ConsoleEntry) -> Self {
        let slug = console_entry.coolrom_slug.clone();
        Self {
            console_entry,
            slug,
            base_url: DEFAULT_BASE_URL.to_string(),
            client: HttpClient::new().expect("default HTTP client"),
            health: Arc::new(SourceHealthRegistry::new()),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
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

    async fn get_path(&self, path: &str, allow_missing: bool) -> SourceResult<Option<String>> {
        let stop = active_stop_token();
        if stop.as_ref().is_some_and(|t| t.is_cancelled()) {
            return Err(SourceError::cancelled_default());
        }
        if self.health.is_dead(SOURCE_NAME) {
            return Ok(None);
        }

        let url = format!("{}{path}", self.base_url);
        let mut opts = RequestOptions::metadata(SOURCE_NAME, UrlPolicy::Unrestricted)
            .follow_redirects(false)
            .require_html(false);
        opts.cancel = stop;

        match self.client.send(Method::GET, &url, opts).await {
            Ok(resp) => {
                let code = resp.status.as_u16();
                if matches!(code, 301 | 302 | 303 | 307 | 308) {
                    let location = resp.header("location").unwrap_or("");
                    if allow_missing && location.to_ascii_lowercase().contains("removed.php") {
                        return Ok(None);
                    }
                    self.health.record_failure(SOURCE_NAME);
                    return Err(SourceError::unavailable(format!(
                        "{SOURCE_NAME} unexpected redirect ({code})"
                    )));
                }
                let text = resp.text();
                if is_cloudflare_challenge(&text) {
                    self.health.record_failure(SOURCE_NAME);
                    return Err(SourceError::cloudflare_blocked(format!(
                        "{SOURCE_NAME} challenge ({code})"
                    )));
                }
                self.health.record_success(SOURCE_NAME);
                Ok(Some(text))
            }
            Err(err) => {
                if err.cancelled {
                    return Err(err);
                }
                if allow_missing && err.message.contains("HTTP 404") {
                    return Ok(None);
                }
                self.health.record_failure(SOURCE_NAME);
                if err.cloudflare_blocked
                    || err.message.contains("HTTP 403")
                    || err.message.contains("HTTP 503")
                {
                    return Err(SourceError::cloudflare_blocked(format!(
                        "{SOURCE_NAME} challenge ({})",
                        err.message
                    )));
                }
                Err(err)
            }
        }
    }

    fn extract_titles(body: &str, slug: &str) -> Vec<String> {
        let section = TOP25_SECTION_RE
            .captures(body)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
            .unwrap_or(body);

        let prefix = format!("/roms/{}/", slug.to_ascii_lowercase());
        let doc = Html::parse_document(section);
        let mut titles = Vec::new();
        let mut seen = HashSet::new();

        for anchor in doc.select(&ANCHOR_TITLE_SELECTOR) {
            let Some(href) = anchor.value().attr("href") else {
                continue;
            };
            let href_lc = href.to_ascii_lowercase();
            let Some(rest) = href_lc.strip_prefix(&prefix) else {
                continue;
            };
            let Some((digits, tail)) = rest.split_once('/') else {
                continue;
            };
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) || tail.is_empty() {
                continue;
            }
            let Some(raw_title) = anchor.value().attr("title") else {
                continue;
            };
            let title = raw_title.trim().to_string();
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
}

impl DownloadSource for CoolRomSource {
    fn name(&self) -> &str {
        SOURCE_NAME
    }

    fn download<'a>(
        &'a self,
        _candidate: &'a DownloadCandidate,
        _dest_dir: &'a Path,
        _progress: Option<ProgressCallback>,
    ) -> BoxFuture<'a, SourceResult<PathBuf>> {
        Box::pin(async {
            Err(SourceError::permanent(
                "coolrom download not implemented in catalog-only adapter",
            ))
        })
    }
}

impl SourceAdapter for CoolRomSource {
    fn find_url_for_game<'a>(
        &'a self,
        _title: &'a str,
        _region_priority: &'a [String],
    ) -> BoxFuture<'a, SourceResult<Option<DownloadCandidate>>> {
        Box::pin(async { Ok(None) })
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
            let quoted = utf8_percent_encode(&slug, PATH_SEGMENT_ENCODE_SET).to_string();
            let body = match self.get_path(&format!("/roms/{quoted}/"), true).await {
                Ok(Some(b)) => b,
                Ok(None) => return Ok(Vec::new()),
                Err(err) if err.cloudflare_blocked => {
                    warn!(source = SOURCE_NAME, error = %err, "cloudflare-blocked");
                    return Ok(Vec::new());
                }
                Err(err) => return Err(err),
            };

            let mut titles = Self::extract_titles(&body, &slug);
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn test_console(slug: Option<&str>) -> ConsoleEntry {
        ConsoleEntry {
            shortname: "psx".to_string(),
            display_name: "PlayStation".to_string(),
            class: "B".to_string(),
            igdb_platform_id: None,
            dat_system: None,
            minerva_path: None,
            minerva_paths: Vec::new(),
            archive_org_identifier: None,
            romsfun_slug: None,
            romsretro_slug: None,
            coolrom_slug: slug.map(str::to_string),
            vimm_slug: None,
            extensions: vec![".7z".to_string()],
            cd_based: true,
            region_alias_of: None,
            region_filter: None,
            skip_reason: None,
        }
    }

    async fn spawn_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str) -> Vec<u8> + Send + Sync + 'static,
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
                    let raw = h(path);
                    let _ = stream.write_all(&raw).await;
                });
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), handle)
    }

    #[test]
    fn extract_titles_parses_top25_section_and_deduplicates() {
        let html = r#"
            <table><tr><td><center><font><b>Top 25 PSX ROMs</b></font></center><br>
              <a href="/roms/psx/38547/Crash_Bandicoot.php" title="Crash Bandicoot">Crash</a>
              <a href="/roms/psx/38547/Crash_Bandicoot.php" title="Crash Bandicoot">Crash Dup</a>
              <a href="/roms/psx/39100/Final_Fantasy_VII.php" title="Final Fantasy VII &amp; Bonus">FF7</a>
              <a href="/roms/other/123/Wrong.php" title="Wrong Console">Wrong</a>
            </font></td></tr></table>
            <a href="/roms/psx/99999/Outside.php" title="Outside Section">Outside</a>
        "#;
        let titles = CoolRomSource::extract_titles(html, "psx");
        assert_eq!(titles, vec!["Crash Bandicoot", "Final Fantasy VII & Bonus"]);
    }

    #[tokio::test]
    async fn removed_redirect_and_cloudflare_return_empty_list() {
        let (base, handle) = spawn_server(|path| match path {
            "/roms/removed/" => b"HTTP/1.1 302 Found\r\nLocation: /removed.php\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            "/roms/cf/" => {
                let body = "<html><title>Just a moment</title></html>";
                format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()
            }
            _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        })
        .await;

        let removed = CoolRomSource::new(test_console(Some("removed"))).with_base_url(&base);
        assert!(removed.list_popular(10, &[]).await.unwrap().is_empty());

        let cf = CoolRomSource::new(test_console(Some("cf"))).with_base_url(&base);
        assert!(cf.list_popular(10, &[]).await.unwrap().is_empty());

        handle.abort();
    }

    #[tokio::test]
    async fn download_is_permanent_error_and_find_returns_none() {
        let source = CoolRomSource::new(test_console(Some("psx")));
        assert_eq!(source.name(), "coolrom");
        assert!(
            source
                .find_url_for_game("Crash Bandicoot", &[])
                .await
                .unwrap()
                .is_none()
        );

        let cand = DownloadCandidate::new("https://coolrom.com.au/dl", "crash.7z", "coolrom");
        let err = source
            .download(&cand, Path::new("/tmp"), None)
            .await
            .unwrap_err();
        assert!(!err.retryable);
    }
}
