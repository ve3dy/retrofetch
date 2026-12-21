//! ROMsIM (`romsim.net`) source adapter for Nintendo Switch and Switch 2.
//!
//! Direct async Rust port of `retrofetch/sources/romsim.py`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use scraper::{Html, Selector};
use url::{Url, form_urlencoded};

use retrofetch_core::config::ConsoleEntry;

use crate::adapters::switch_archive::{
    CatalogEntry, CatalogPage, SwitchArchiveBase, SwitchArchiveConfig, extract_element_text,
    extract_wp_download_groups, is_demo_title,
};
use crate::host_resolvers::{HostResolverConfig, clean_title, title_key};
use crate::http::{HttpClient, host_matches};
use crate::types::{
    BoxFuture, DownloadCandidate, DownloadSource, ProgressCallback, SourceAdapter, SourceError,
    SourceResult,
};

pub const DEFAULT_BASE_URL: &str = "https://romsim.net/";
const CONSOLES: &[&str] = &["switch", "switch2"];
const ALLOWED_HOSTS: &[&str] = &[
    "romsim.net",
    "bzzhr.to",
    "buzzheavier.com",
    "buffdrive.com",
    "buffdrive.xyz",
];
const MAX_PAGES: usize = 50;

static SWITCH2_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bSwitch\s*2\b").expect("valid SWITCH2_RE"));

static ROMSIM_FILENAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(.+)-BASE(?:-(?:NSP|XCI|NSZ|XCZ|NUP))?(?:-Romsim(?:\.com)?)?\.(?:rar|zip|7z|nsp|xci|nsz|xcz|nup)$",
    )
    .expect("valid ROMSIM_FILENAME_RE")
});

static H1_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("h1").expect("valid H1_SELECTOR"));

static NEXT_PAGE_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(".pages-nav .the-next-page a[href]").expect("valid NEXT_PAGE_SELECTOR")
});

static POST_TITLE_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("h2.post-title a[href]").expect("valid POST_TITLE_SELECTOR"));

static THUMB_TITLE_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse("h2.thumb-title a[href]").expect("valid THUMB_TITLE_SELECTOR")
});

#[derive(Debug, Clone, Copy)]
enum PostSelector {
    PostTitle,
    ThumbTitle,
}

impl PostSelector {
    fn selector(self) -> &'static Selector {
        match self {
            Self::PostTitle => &POST_TITLE_SELECTOR,
            Self::ThumbTitle => &THUMB_TITLE_SELECTOR,
        }
    }

    fn cache_tag(self) -> &'static str {
        match self {
            Self::PostTitle => "post-title",
            Self::ThumbTitle => "thumb-title",
        }
    }
}

/// Source adapter for `romsim.net` (`switch`, `switch2`).
#[derive(Debug, Clone)]
pub struct RomsimSource {
    base: SwitchArchiveBase,
}

impl RomsimSource {
    pub fn new(console_entry: ConsoleEntry) -> Self {
        let cfg = SwitchArchiveConfig::new("romsim", DEFAULT_BASE_URL, CONSOLES, ALLOWED_HOSTS)
            .with_max_pages(MAX_PAGES);
        Self {
            base: SwitchArchiveBase::new(&console_entry, cfg),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base = self.base.with_base_url(base_url);
        self
    }

    pub fn with_client(mut self, client: HttpClient) -> Self {
        self.base = self.base.with_client(client);
        self
    }

    pub fn with_resolver_config(mut self, config: HostResolverConfig) -> Self {
        self.base = self.base.with_resolver_config(config);
        self
    }

    pub fn base(&self) -> &SwitchArchiveBase {
        &self.base
    }

    fn matches_platform(&self, raw_title: &str) -> bool {
        let is_switch2 = SWITCH2_RE.is_match(raw_title);
        if self.base.platform() == "switch2" {
            is_switch2
        } else {
            !is_switch2
        }
    }

    fn parse_posts_page(
        &self,
        html: &str,
        index_url: &str,
        index_query: Option<&str>,
        next_page_re: &Regex,
        selector: PostSelector,
    ) -> SourceResult<CatalogPage> {
        let doc = Html::parse_document(html);
        let mut entries = Vec::new();
        let mut progress_keys = Vec::new();

        for anchor in doc.select(selector.selector()) {
            let href = anchor.value().attr("href").unwrap_or("").trim();
            if href.is_empty() || href.starts_with('#') || href.starts_with('?') {
                return Err(SourceError::unavailable(
                    "ROMsIM returned a malformed game link",
                ));
            }
            let url = self.base.site_url(
                href,
                self.base.base_url(),
                "ROMsIM returned a malformed catalog link",
                "ROMsIM returned an offsite catalog link",
            )?;
            let raw_title = extract_element_text(anchor);
            if is_demo_title(&raw_title) || !self.matches_platform(&raw_title) {
                continue;
            }
            let title = clean_title(&raw_title);
            let key = title_key(&title);
            if !key.is_empty() {
                progress_keys.push(key.clone());
                entries.push(CatalogEntry { title, key, url });
            }
        }

        let next_url = if let Some(next_link) = doc.select(&NEXT_PAGE_SELECTOR).next() {
            let raw_next = next_link.value().attr("href").unwrap_or("");
            // ROMsIM's page/N/ links are archive-root relative, not current-page relative.
            let mut next_page = self.base.site_url(
                raw_next,
                index_url,
                "ROMsIM returned a malformed catalog link",
                "ROMsIM returned an offsite catalog link",
            )?;
            let parsed = Url::parse(&next_page).map_err(|_| {
                SourceError::unavailable("ROMsIM returned a malformed pagination link")
            })?;
            if !next_page_re.is_match(parsed.path()) {
                return Err(SourceError::unavailable(
                    "ROMsIM returned a malformed pagination link",
                ));
            }
            if let Some(q) = index_query
                && !q.is_empty()
                && parsed.query().is_none()
            {
                next_page.push('?');
                next_page.push_str(q);
            }
            Some(next_page)
        } else {
            None
        };

        Ok(CatalogPage {
            entries,
            progress_keys,
            next_url,
        })
    }

    async fn collect_posts<S>(
        &self,
        index_url: &str,
        selector: PostSelector,
        use_cache: bool,
        stop_after: S,
    ) -> SourceResult<Vec<CatalogEntry>>
    where
        S: FnMut(&[CatalogEntry]) -> bool,
    {
        let parsed_index = Url::parse(index_url)
            .map_err(|_| SourceError::unavailable("ROMsIM returned a malformed catalog link"))?;
        let root = parsed_index.path().trim_end_matches('/').to_string();
        let index_query = parsed_index.query().map(str::to_string);
        let next_page_re = Regex::new(&format!(r"^{}/page/[1-9]\d*/?$", regex::escape(&root)))
            .expect("valid romsim next_page_re");

        let mut seen = HashSet::new();
        let all = self
            .base
            .paginate_catalog(
                index_url,
                selector.cache_tag(),
                use_cache,
                |html, _page_url| {
                    let mut parsed = self.parse_posts_page(
                        html,
                        index_url,
                        index_query.as_deref(),
                        &next_page_re,
                        selector,
                    )?;
                    parsed
                        .entries
                        .retain(|entry| seen.insert(entry.key.clone()));
                    Ok(parsed)
                },
                stop_after,
            )
            .await?;

        Ok(all)
    }

    fn parse_detail_mirrors(html: &str, expected_title: &str) -> SourceResult<Vec<String>> {
        let doc = Html::parse_document(html);
        let actual_title = doc
            .select(&H1_SELECTOR)
            .next()
            .map(extract_element_text)
            .unwrap_or_default();

        if actual_title.is_empty()
            || is_demo_title(&actual_title)
            || title_key(&actual_title) != title_key(expected_title)
        {
            return Err(SourceError::unavailable(
                "ROMsIM detail title does not match the selected game",
            ));
        }

        let groups = extract_wp_download_groups(html);
        let mut bases: Vec<Vec<String>> = Vec::new();
        for group in groups {
            if !group.is_base_game {
                continue;
            }
            if group.is_bundled_or_multipart {
                return Err(SourceError::unavailable(
                    "ROMsIM base game is bundled or multipart",
                ));
            }
            bases.push(group.links);
        }

        if bases.len() != 1 || bases[0].is_empty() {
            return Err(SourceError::unavailable(
                "ROMsIM has no unambiguous base-game mirrors",
            ));
        }

        let mut mirrors = Vec::new();
        let mut seen = HashSet::new();
        for href in bases.into_iter().next().unwrap() {
            if seen.insert(href.clone()) {
                mirrors.push(href);
            }
        }
        Ok(mirrors)
    }

    async fn resolve_game(
        &self,
        page: &str,
        expected_title: &str,
    ) -> SourceResult<DownloadCandidate> {
        let html = self.base.get_html(page).await?;
        let mirrors = Self::parse_detail_mirrors(&html, expected_title)?;

        let page_url = Url::parse(page)
            .map_err(|_| SourceError::unavailable("ROMsIM returned a malformed mirror link"))?;
        let mut resolved_mirrors = Vec::with_capacity(mirrors.len());
        let mut seen_hosts = HashSet::new();

        for href in mirrors {
            let joined = page_url
                .join(&href)
                .map_err(|_| SourceError::unavailable("ROMsIM returned a malformed mirror link"))?;
            let host = joined.host_str().map(str::to_ascii_lowercase);
            if !seen_hosts.insert(host.clone()) {
                return Err(SourceError::unavailable(
                    "ROMsIM has ambiguous same-host base-game files",
                ));
            }
            resolved_mirrors.push((joined.to_string(), host.unwrap_or_default()));
        }

        let mut failures = Vec::new();
        for (host_page, host) in resolved_mirrors {
            if host_matches(&host, &["gofile.io"]) {
                failures.push("GoFile requires an unsupported resolver".to_string());
                continue;
            }
            let attempt = async {
                let validated = self.base.validate_url(&host_page)?;
                if self.base.is_buzzheavier_host(&host) {
                    return self
                        .base
                        .resolve_buzzheavier(
                            validated.as_str(),
                            page,
                            |filename| Self::check_filename(filename, expected_title),
                            Some("Buzzheavier legacy/folder links are unsupported"),
                        )
                        .await;
                }
                if self.base.is_buffdrive_host(&host) {
                    return self
                        .base
                        .resolve_buffdrive(validated.as_str(), page, |filename| {
                            Self::check_filename(filename, expected_title)
                        })
                        .await;
                }
                Err(SourceError::unavailable("unsupported base-game host"))
            }
            .await;

            match attempt {
                Ok(candidate) => return Ok(candidate),
                Err(err) if err.cancelled => return Err(err),
                Err(err) => failures.push(err.message),
            }
        }

        Err(SourceError::unavailable(format!(
            "ROMsIM base-game mirrors unavailable: {}",
            failures.join("; ")
        )))
    }

    pub fn check_filename(filename: &str, expected_title: &str) -> SourceResult<()> {
        let Some(caps) = ROMSIM_FILENAME_RE.captures(filename) else {
            return Err(SourceError::unavailable(
                "ROMsIM host file does not match the selected base game",
            ));
        };
        let stem = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        if title_key(stem) != title_key(expected_title) {
            return Err(SourceError::unavailable(
                "ROMsIM host file does not match the selected base game",
            ));
        }
        Ok(())
    }
}

impl DownloadSource for RomsimSource {
    fn name(&self) -> &str {
        self.base.name()
    }

    fn download<'a>(
        &'a self,
        candidate: &'a DownloadCandidate,
        dest_dir: &'a Path,
        progress: Option<ProgressCallback>,
    ) -> BoxFuture<'a, SourceResult<PathBuf>> {
        Box::pin(async move { self.base.download(candidate, dest_dir, progress).await })
    }
}

impl SourceAdapter for RomsimSource {
    fn find_url_for_game<'a>(
        &'a self,
        title: &'a str,
        _region_priority: &'a [String],
    ) -> BoxFuture<'a, SourceResult<Option<DownloadCandidate>>> {
        Box::pin(async move {
            let target = title_key(title);
            if !self.base.enabled() || target.is_empty() {
                return Ok(None);
            }
            let query: String = form_urlencoded::Serializer::new(String::new())
                .append_pair("s", title)
                .finish();
            let index = format!("{}/?{query}", self.base.base_url().trim_end_matches('/'));
            let entries = self
                .collect_posts(&index, PostSelector::ThumbTitle, true, |collected| {
                    collected.iter().any(|e| e.key == target)
                })
                .await?;

            if let Some(entry) = entries.into_iter().find(|e| e.key == target) {
                let candidate = self.resolve_game(&entry.url, title).await?;
                return Ok(Some(candidate));
            }
            Ok(None)
        })
    }

    fn list_popular<'a>(
        &'a self,
        limit: usize,
        _region_priority: &'a [String],
    ) -> BoxFuture<'a, SourceResult<Vec<String>>> {
        Box::pin(async move {
            if !self.base.enabled() {
                return Ok(Vec::new());
            }
            let (index, selector) = if self.base.platform() == "switch2" {
                let query: String = form_urlencoded::Serializer::new(String::new())
                    .append_pair("s", "Switch 2")
                    .finish();
                (
                    format!("{}/?{query}", self.base.base_url().trim_end_matches('/')),
                    PostSelector::ThumbTitle,
                )
            } else {
                (
                    format!("{}/top-games/", self.base.base_url().trim_end_matches('/')),
                    PostSelector::PostTitle,
                )
            };

            let entries = self
                .collect_posts(&index, selector, false, |collected| {
                    limit > 0 && collected.len() >= limit
                })
                .await?;

            let mut titles: Vec<String> = entries.into_iter().map(|e| e.title).collect();
            if limit > 0 {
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
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn test_console(shortname: &str) -> ConsoleEntry {
        ConsoleEntry {
            shortname: shortname.to_string(),
            display_name: shortname.to_uppercase(),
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

    fn fast_client() -> HttpClient {
        HttpClient::with_config(
            Duration::from_secs(5),
            Arc::new(HostRateLimiter::new(Duration::ZERO)),
        )
        .unwrap()
    }

    async fn spawn_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str, &str) -> (u16, Vec<(&'static str, String)>, Vec<u8>) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let origin_clone = origin.clone();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let h = Arc::clone(&handler);
                let orig = origin_clone.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, extra_headers, body) = h(path, &orig);
                    let reason = match status {
                        200 => "OK",
                        204 => "No Content",
                        302 => "Found",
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
        (origin, handle)
    }

    #[test]
    fn filename_validation_and_detail_parsing() {
        assert!(
            RomsimSource::check_filename("Metroid-Dread-BASE-NSP-Romsim.com.rar", "Metroid Dread")
                .is_ok()
        );
        assert!(
            RomsimSource::check_filename("Metroid-Dread-UPDATE-NSP.rar", "Metroid Dread").is_err()
        );

        let bundled_html = r#"
        <html><body>
          <h1>Metroid Dread Nintendo Switch NSP</h1>
          <div class="entry-content">
            <h4>Download Links</h4>
            <p><strong>BASE GAME + Update</strong>
              <a class="shortc-button" href="https://buzzheavier.com/abc123">Buzz</a>
            </p>
          </div>
        </body></html>"#;
        let err = RomsimSource::parse_detail_mirrors(bundled_html, "Metroid Dread").unwrap_err();
        assert!(err.message.contains("bundled or multipart"));
    }

    #[tokio::test]
    async fn list_popular_filters_demos_and_other_platforms() {
        let (base, handle) = spawn_server(|path, _| match path {
            "/top-games/" => (
                200,
                vec![("Content-Type", "text/html".to_string())],
                br#"<html><body>
                    <h2 class="post-title"><a href="/metroid-dread/">Metroid Dread Nintendo Switch NSP</a></h2>
                    <h2 class="post-title"><a href="/pikmin-demo/">Pikmin 4 Demo Switch</a></h2>
                    <h2 class="post-title"><a href="/mario-kart-world/">Mario Kart World Switch 2</a></h2>
                    <div class="pages-nav"><span class="the-next-page"><a href="page/2/">Next</a></span></div>
                </body></html>"#
                    .to_vec(),
            ),
            "/top-games/page/2/" => (
                200,
                vec![("Content-Type", "text/html".to_string())],
                br#"<html><body>
                    <h2 class="post-title"><a href="/hollow-knight/">Hollow Knight Switch NSP</a></h2>
                </body></html>"#
                    .to_vec(),
            ),
            _ => (404, vec![("Content-Type", "text/plain".to_string())], Vec::new()),
        })
        .await;

        let source = RomsimSource::new(test_console("switch"))
            .with_base_url(&base)
            .with_client(fast_client());
        assert_eq!(source.name(), "romsim");

        let popular = source.list_popular(10, &[]).await.unwrap();
        assert_eq!(popular, vec!["Metroid Dread", "Hollow Knight"]);

        // Disabled console returns empty list without hitting network.
        let disabled = RomsimSource::new(test_console("gba")).with_base_url(&base);
        assert!(disabled.list_popular(5, &[]).await.unwrap().is_empty());

        handle.abort();
    }

    #[tokio::test]
    async fn find_url_resolves_buzzheavier_mirror_and_detects_cloudflare() {
        let (base, handle) = spawn_server(|path, origin| match path {
            "/?s=Metroid+Dread" => (
                200,
                vec![("Content-Type", "text/html".to_string())],
                br#"<html><body>
                    <h2 class="thumb-title"><a href="/metroid-dread/">Metroid Dread Switch NSP</a></h2>
                </body></html>"#
                    .to_vec(),
            ),
            "/metroid-dread/" => (
                200,
                vec![("Content-Type", "text/html".to_string())],
                format!(
                    r#"<html><body>
                        <h1>Metroid Dread Nintendo Switch NSP</h1>
                        <div class="entry-content">
                            <h4>Download Links</h4>
                            <p><strong>BASE GAME</strong>
                                <a class="shortc-button" href="https://gofile.io/d/skipme">GoFile</a>
                                <a class="shortc-button" href="{origin}/abc123">Buzzheavier</a>
                            </p>
                            <p><strong>UPDATE v2.1.0</strong>
                                <a class="shortc-button" href="{origin}/upd999">Update</a>
                            </p>
                        </div>
                    </body></html>"#
                )
                .into_bytes(),
            ),
            "/abc123" => (
                200,
                vec![("Content-Type", "text/html".to_string())],
                br#"<html><head><title>Metroid-Dread-BASE-NSP-Romsim.com.rar</title></head><body>
                    <a class="download-btn" hx-get="/abc123/download">Download</a>
                </body></html>"#
                    .to_vec(),
            ),
            "/abc123/download" => (
                204,
                vec![("HX-Redirect", format!("{origin}/dl/metroid.rar"))],
                Vec::new(),
            ),
            "/?s=Cloudflare+Game" => (
                200,
                vec![("Content-Type", "text/html".to_string())],
                b"<html><title>Just a moment...</title></html>".to_vec(),
            ),
            _ => (404, vec![("Content-Type", "text/plain".to_string())], Vec::new()),
        })
        .await;

        let source = RomsimSource::new(test_console("switch"))
            .with_base_url(&base)
            .with_client(fast_client())
            .with_resolver_config(HostResolverConfig {
                allow_http: true,
                buzzheavier_hosts: vec!["127.0.0.1".to_string()],
                ..HostResolverConfig::default()
            });

        let cand = source
            .find_url_for_game("Metroid Dread", &[])
            .await
            .unwrap()
            .expect("resolved candidate");
        assert_eq!(cand.source, "romsim");
        assert_eq!(cand.filename, "Metroid-Dread-BASE-NSP-Romsim.com.rar");
        assert_eq!(cand.url, format!("{base}/dl/metroid.rar"));

        let cf_err = source
            .find_url_for_game("Cloudflare Game", &[])
            .await
            .unwrap_err();
        assert!(cf_err.cloudflare_blocked);

        handle.abort();
    }
}
