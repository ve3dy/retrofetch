//! vimm.net (Vimm's Lair Vault) catalog-only source adapter.
//!
//! Direct async Rust port of `retrofetch/sources/vimm.py`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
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

pub const DEFAULT_BASE_URL: &str = "https://vimm.net";
const SOURCE_NAME: &str = "vimm";
const MAX_PAGES: usize = 25;

const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

static TOP_TEN_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("#topTen").expect("valid TOP_TEN_SELECTOR"));
static ANCHOR_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("a[href]").expect("valid ANCHOR_SELECTOR"));

/// Catalog-only source adapter for Vimm's Lair Vault (`vimm.net`).
#[derive(Debug, Clone)]
pub struct VimmSource {
    console_entry: ConsoleEntry,
    slug: Option<String>,
    base_url: String,
    client: HttpClient,
    health: Arc<SourceHealthRegistry>,
}

impl VimmSource {
    pub fn new(console_entry: ConsoleEntry) -> Self {
        let slug = console_entry.vimm_slug.clone();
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
            return Err(SourceError::unavailable(format!(
                "{SOURCE_NAME} marked dead for session"
            )));
        }

        let url = format!("{}{path}", self.base_url);
        let mut opts =
            RequestOptions::metadata(SOURCE_NAME, UrlPolicy::Unrestricted).require_html(false);
        opts.cancel = stop;

        match self.client.send(Method::GET, &url, opts).await {
            Ok(resp) => {
                let text = resp.text();
                if is_cloudflare_challenge(&text) {
                    self.health.record_failure(SOURCE_NAME);
                    return Err(SourceError::cloudflare_blocked(format!(
                        "{SOURCE_NAME} challenge ({})",
                        resp.status.as_u16()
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

    fn extract_titles(body: &str) -> Vec<String> {
        let doc = Html::parse_document(body);
        let mut titles = Vec::new();
        let mut seen = HashSet::new();

        let mut push_anchor = |anchor: scraper::ElementRef<'_>| {
            let title = anchor
                .text()
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if title.is_empty() {
                return;
            }
            let key = title.to_ascii_lowercase();
            if seen.insert(key) {
                titles.push(title);
            }
        };

        if let Some(top_ten) = doc.select(&TOP_TEN_SELECTOR).next() {
            for anchor in top_ten.select(&ANCHOR_SELECTOR) {
                push_anchor(anchor);
            }
        } else {
            for anchor in doc.select(&ANCHOR_SELECTOR) {
                push_anchor(anchor);
            }
        }

        titles
    }
}

impl DownloadSource for VimmSource {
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
                "vimm download not implemented in catalog-only adapter",
            ))
        })
    }
}

impl SourceAdapter for VimmSource {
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
            let Some(body) = self.get_path(&format!("/vault/{quoted}"), true).await? else {
                return Ok(Vec::new());
            };

            let unlimited = limit == 0;
            let mut titles = Self::extract_titles(&body);
            if !unlimited && titles.len() >= limit {
                titles.truncate(limit);
                return Ok(titles);
            }

            let mut seen: HashSet<String> = titles.iter().map(|t| t.to_ascii_lowercase()).collect();

            for page in 2..=MAX_PAGES {
                if !unlimited && titles.len() >= limit {
                    break;
                }
                if active_stop_token().is_some_and(|t| t.is_cancelled()) {
                    return Err(SourceError::cancelled_default());
                }
                let path = format!("/vault/ajax/loadTopTen.php?system={quoted}&page={page}");
                let extra = match self.get_path(&path, true).await {
                    Ok(Some(b)) if !b.is_empty() => b,
                    Ok(_) => break,
                    Err(err) if err.cancelled => return Err(err),
                    Err(err) if err.cloudflare_blocked => {
                        warn!(source = SOURCE_NAME, error = %err, "pagination blocked");
                        break;
                    }
                    Err(err) => return Err(err),
                };

                let page_titles = Self::extract_titles(&extra);
                if page_titles.is_empty() {
                    break;
                }
                let mut added = 0usize;
                for title in page_titles {
                    let key = title.to_ascii_lowercase();
                    if seen.insert(key) {
                        titles.push(title);
                        added += 1;
                        if !unlimited && titles.len() >= limit {
                            return Ok(titles);
                        }
                    }
                }
                if added == 0 {
                    break;
                }
            }

            if !unlimited && titles.len() > limit {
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
            shortname: "n64".to_string(),
            display_name: "Nintendo 64".to_string(),
            class: "A".to_string(),
            igdb_platform_id: None,
            dat_system: None,
            minerva_path: None,
            minerva_paths: Vec::new(),
            archive_org_identifier: None,
            romsfun_slug: None,
            romsretro_slug: None,
            coolrom_slug: None,
            vimm_slug: slug.map(str::to_string),
            extensions: vec![".zip".to_string()],
            cd_based: false,
            region_alias_of: None,
            region_filter: None,
            skip_reason: None,
        }
    }

    async fn spawn_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str) -> (u16, Vec<u8>) + Send + Sync + 'static,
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
                    let (status, body) = h(path);
                    let head = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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
    fn extract_titles_prefers_top_ten_section() {
        let html = r#"
            <html><body>
              <nav><a href="/vault">Vault Home</a></nav>
              <table id="topTen"><tbody>
                <tr><td><a href="/vault/2516">Super Mario 64</a></td></tr>
                <tr><td><a href="/vault/2517">The Legend of Zelda: Ocarina of Time</a></td></tr>
              </tbody></table>
            </body></html>
        "#;
        let titles = VimmSource::extract_titles(html);
        assert_eq!(
            titles,
            vec!["Super Mario 64", "The Legend of Zelda: Ocarina of Time"]
        );
    }

    #[tokio::test]
    async fn list_popular_paginates_ajax_and_handles_cloudflare() {
        let (base, handle) = spawn_server(|path| match path {
            "/vault/N64" => (
                200,
                br#"<table id="topTen"><tbody>
                    <tr><td><a href="/vault/1">Super Mario 64</a></td></tr>
                </tbody></table>"#
                    .to_vec(),
            ),
            "/vault/ajax/loadTopTen.php?system=N64&page=2" => (
                200,
                br#"<tr><td><a href="/vault/2">GoldenEye 007</a></td></tr>"#.to_vec(),
            ),
            "/vault/ajax/loadTopTen.php?system=N64&page=3" => {
                (200, b"<html><title>Just a moment</title></html>".to_vec())
            }
            "/vault/Blocked" => (
                200,
                b"<html><title>Just a moment</title><div>cf_chl_opt</div></html>".to_vec(),
            ),
            _ => (404, Vec::new()),
        })
        .await;

        let source = VimmSource::new(test_console(Some("N64"))).with_base_url(&base);
        let titles = source.list_popular(10, &[]).await.unwrap();
        assert_eq!(titles, vec!["Super Mario 64", "GoldenEye 007"]);

        let blocked = VimmSource::new(test_console(Some("Blocked"))).with_base_url(&base);
        let err = blocked.list_popular(5, &[]).await.unwrap_err();
        assert!(err.cloudflare_blocked);

        assert!(
            source
                .find_url_for_game("Super Mario 64", &[])
                .await
                .unwrap()
                .is_none()
        );
        let cand = DownloadCandidate::new("https://vimm.net/dl", "sm64.zip", "vimm");
        let dl_err = source
            .download(&cand, Path::new("/tmp"), None)
            .await
            .unwrap_err();
        assert!(!dl_err.retryable);

        handle.abort();
    }
}
