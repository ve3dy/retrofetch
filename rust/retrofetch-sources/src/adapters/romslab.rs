//! RomsLab (`romslab.com`) source adapter for Switch, Switch 2, PS5, and Xbox Series X.
//!
//! Direct async Rust port of `retrofetch/sources/romslab.py`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use percent_encoding::percent_decode_str;
use regex::Regex;
use scraper::{Html, Selector};
use url::{Url, form_urlencoded};

use retrofetch_core::config::ConsoleEntry;

use crate::adapters::switch_archive::{
    CatalogEntry, CatalogPage, SwitchArchiveBase, SwitchArchiveConfig, extract_element_text,
    is_demo_title, is_non_base_label,
};
use crate::host_resolvers::{
    HostResolverConfig, clean_title, filename_matches_title, reject_unsupported_host, title_key,
    validate_candidate_filename,
};
use crate::http::HttpClient;
use crate::types::{
    BoxFuture, DownloadCandidate, DownloadSource, ProgressCallback, SourceAdapter, SourceError,
    SourceResult,
};

pub const DEFAULT_BASE_URL: &str = "https://romslab.com/";
const CONSOLES: &[&str] = &["switch", "switch2", "ps5", "xboxseriesx"];
const ALLOWED_HOSTS: &[&str] = &[
    "romslab.com",
    "filekeeper.net",
    "dlproxy.uk",
    "datanodes.to",
    "fetchio.cc",
    "buzzheavier.com",
    "bzzhr.to",
    "gofile.io",
];

static SWITCH_WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bSwitch\b").expect("valid SWITCH_WORD_RE"));
static SWITCH2_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bSwitch\s*2\b").expect("valid SWITCH2_RE"));
static PS5_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bPS5\b").expect("valid PS5_RE"));
static XBOX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bXbox\b").expect("valid XBOX_RE"));
static OTHER_PLATFORMS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:Switch\s*2|PS[45]|Xbox)\b").expect("valid OTHER_PLATFORMS_RE")
});
static EXCLUDED_TITLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:demo|emulator)\b").expect("valid EXCLUDED_TITLE_RE"));
static BASE_FILENAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[ _-])base(?:[ _.-]|$)").expect("valid BASE_FILENAME_RE")
});
static SEARCH_PAGE_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/(?:page/[1-9][0-9]*/)?$").expect("valid SEARCH_PAGE_PATH_RE"));

static POST_ITEM_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(".grid-posts > li.post-item").expect("valid POST_ITEM_SELECTOR")
});
static POST_LINK_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("h2 a.post-title").expect("valid POST_LINK_SELECTOR"));
static NEXT_POSTS_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(".wp-pagenavi a.nextpostslink").expect("valid NEXT_POSTS_SELECTOR")
});
static DETAIL_H1_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("h1.name").expect("valid DETAIL_H1_SELECTOR"));
static DOWNLOAD_BTN_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(".btns a.btn-download").expect("valid DOWNLOAD_BTN_SELECTOR"));

fn category_for_platform(platform: &str) -> &'static str {
    match platform {
        "switch" => "/category/switch-games-1/",
        "switch2" => "/category/switch-2/",
        "ps5" => "/category/playstation-5/",
        _ => "",
    }
}

fn is_switch1_title(raw_title: &str) -> bool {
    SWITCH_WORD_RE.is_match(raw_title) && !SWITCH2_RE.is_match(raw_title)
}

/// Source adapter for `romslab.com` (`switch`, `switch2`, `ps5`, `xboxseriesx`).
#[derive(Debug, Clone)]
pub struct RomsLabSource {
    base: SwitchArchiveBase,
    category: String,
    category_page_re: Regex,
}

impl RomsLabSource {
    pub fn new(console_entry: ConsoleEntry) -> Self {
        let max_pages = if console_entry.shortname == "xboxseriesx" {
            3
        } else {
            10
        };
        let cfg = SwitchArchiveConfig::new("romslab", DEFAULT_BASE_URL, CONSOLES, ALLOWED_HOSTS)
            .with_max_pages(max_pages);
        let base = SwitchArchiveBase::new(&console_entry, cfg);
        let category = category_for_platform(base.platform()).to_string();
        let category_page_re = Regex::new(&format!(
            r"^{}(?:page/[1-9][0-9]*/)?$",
            regex::escape(&category)
        ))
        .expect("valid romslab category_page_re");
        Self {
            base,
            category,
            category_page_re,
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

    fn filename_identifies_title(&self, filename: &str, target: &str) -> bool {
        if filename_matches_title(filename, target) {
            return true;
        }
        self.base.platform() == "xboxseriesx" && XBOX_RE.is_match(filename)
    }

    fn matches_entry(&self, raw_title: &str, classes: &HashSet<&str>, searching: bool) -> bool {
        match self.base.platform() {
            "switch" => {
                if searching && classes.contains("category-switch-games-1") {
                    return true;
                }
                if is_switch1_title(raw_title) {
                    return true;
                }
                if searching {
                    return false;
                }
                !OTHER_PLATFORMS_RE.is_match(raw_title)
            }
            "switch2" => {
                if SWITCH2_RE.is_match(raw_title) {
                    return true;
                }
                searching && classes.contains("category-switch-2")
            }
            "ps5" => PS5_RE.is_match(raw_title),
            "xboxseriesx" => XBOX_RE.is_match(raw_title),
            _ => false,
        }
    }

    fn parse_entries_page(
        &self,
        html: &str,
        current_url: &str,
        search_term: Option<&str>,
    ) -> SourceResult<CatalogPage> {
        let searching = search_term.is_some();
        let doc = Html::parse_document(html);
        let mut progress_keys = Vec::new();
        let mut entries = Vec::new();

        for item in doc.select(&POST_ITEM_SELECTOR) {
            let Some(link) = item.select(&POST_LINK_SELECTOR).next() else {
                continue;
            };
            let href = link.value().attr("href").unwrap_or("").trim();
            if href.is_empty() {
                continue;
            }
            let page = self.base.site_url(
                href,
                current_url,
                "RomsLab returned a malformed catalog link",
                "RomsLab returned an offsite catalog link",
            )?;
            // Search pages may contain only other consoles; count all posts for progress.
            progress_keys.push(page.clone());

            let raw_title = extract_element_text(link);
            let classes: HashSet<&str> = item
                .value()
                .attr("class")
                .unwrap_or("")
                .split_whitespace()
                .collect();
            if !self.matches_entry(&raw_title, &classes, searching) {
                continue;
            }
            let title = clean_title(&raw_title);
            if !title.is_empty() && !EXCLUDED_TITLE_RE.is_match(&raw_title) {
                let key = title_key(&title);
                entries.push(CatalogEntry {
                    title,
                    key,
                    url: page,
                });
            }
        }

        let next_url = if let Some(next_link) = doc.select(&NEXT_POSTS_SELECTOR).next() {
            let raw_next = next_link.value().attr("href").unwrap_or("").trim();
            if raw_next.is_empty() {
                return Err(SourceError::unavailable(
                    "RomsLab pagination is missing its URL",
                ));
            }
            let next_page = self.base.site_url(
                raw_next,
                current_url,
                "RomsLab returned malformed pagination",
                "RomsLab returned an offsite catalog link",
            )?;
            let parsed = Url::parse(&next_page)
                .map_err(|_| SourceError::unavailable("RomsLab returned malformed pagination"))?;

            let valid = if let Some(expected_search) = search_term {
                let mut params: HashMap<String, Vec<String>> = HashMap::new();
                for (k, v) in parsed.query_pairs() {
                    params
                        .entry(k.into_owned())
                        .or_default()
                        .push(v.into_owned());
                }
                SEARCH_PAGE_PATH_RE.is_match(parsed.path())
                    && params.len() == 2
                    && params.get("s").is_some_and(|v| v == &[expected_search])
                    && params.get("post_type").is_some_and(|v| v == &["post"])
            } else {
                self.category_page_re.is_match(parsed.path()) && parsed.query().is_none()
            };

            if !valid {
                return Err(SourceError::unavailable(
                    "RomsLab returned malformed pagination",
                ));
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

    async fn collect_entries<S>(
        &self,
        search: Option<&str>,
        stop_after: S,
    ) -> SourceResult<Vec<CatalogEntry>>
    where
        S: FnMut(&[CatalogEntry]) -> bool,
    {
        let effective_search = match search {
            None if self.base.platform() == "xboxseriesx" => Some("Xbox"),
            other => other,
        };
        let searching = effective_search.is_some();

        let base_url = Url::parse(self.base.base_url())
            .map_err(|_| SourceError::permanent("RomsLab invalid base URL"))?;
        let start_url = if let Some(query_term) = effective_search {
            let qs: String = form_urlencoded::Serializer::new(String::new())
                .append_pair("s", query_term)
                .append_pair("post_type", "post")
                .finish();
            base_url
                .join(&format!("/?{qs}"))
                .map_err(|_| SourceError::permanent("RomsLab invalid search URL"))?
                .to_string()
        } else {
            base_url
                .join(&self.category)
                .map_err(|_| SourceError::permanent("RomsLab invalid category URL"))?
                .to_string()
        };

        let cache_prefix = if searching { "search" } else { "category" };
        self.base
            .paginate_catalog(
                &start_url,
                cache_prefix,
                searching,
                |html, page_url| self.parse_entries_page(html, page_url, effective_search),
                stop_after,
            )
            .await
    }

    fn parse_detail_buttons(html: &str, target: &str) -> SourceResult<Vec<(String, String)>> {
        let doc = Html::parse_document(html);
        let heading = doc.select(&DETAIL_H1_SELECTOR).next();
        let heading_text = heading.map(extract_element_text).unwrap_or_default();
        if heading.is_none() || is_demo_title(&heading_text) || title_key(&heading_text) != target {
            return Err(SourceError::unavailable(
                "RomsLab detail title does not match the requested game",
            ));
        }

        let mut links = Vec::new();
        for link in doc.select(&DOWNLOAD_BTN_SELECTOR) {
            let label = extract_element_text(link);
            if is_non_base_label(&label) {
                continue;
            }
            let raw = link.value().attr("href").unwrap_or("").trim();
            if raw.is_empty() {
                continue;
            }
            links.push((label, raw.to_string()));
        }
        Ok(links)
    }

    async fn resolve_game(
        &self,
        page: &str,
        target: &str,
        title: Option<&str>,
    ) -> SourceResult<DownloadCandidate> {
        let html = self.base.get_html(page).await?;
        let buttons = Self::parse_detail_buttons(&html, target)?;
        let expected_title = title.unwrap_or(target);
        let page_url = Url::parse(page)
            .map_err(|_| SourceError::unavailable("RomsLab returned an invalid page URL"))?;

        let mut reasons: Vec<String> = Vec::new();
        for (label, raw_href) in buttons {
            let attempt = async {
                let joined = page_url.join(&raw_href).map_err(|_| {
                    SourceError::permanent("archive returned an unsupported or unsafe URL")
                })?;
                let host_url = self.base.validate_url(joined.as_str())?;
                let host = host_url
                    .host_str()
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();

                reject_unsupported_host(&host)?;

                if self.base.is_buzzheavier_host(&host) {
                    return self
                        .base
                        .resolve_buzzheavier(
                            host_url.as_str(),
                            page,
                            |filename| {
                                validate_candidate_filename(filename)?;
                                if !self.filename_identifies_title(filename, expected_title) {
                                    return Err(SourceError::unavailable(
                                        "host filename does not match the requested base game",
                                    ));
                                }
                                Ok(())
                            },
                            None,
                        )
                        .await;
                }

                if !self.base.is_filekeeper_host(&host) {
                    return Err(SourceError::unavailable("unsupported base-game host"));
                }

                let parts: Vec<&str> = host_url
                    .path()
                    .trim_matches('/')
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .collect();
                if !(1..=2).contains(&parts.len()) {
                    return Err(SourceError::unavailable(
                        "Filekeeper returned an invalid file identity",
                    ));
                }

                let filename = if parts.len() == 2 {
                    percent_decode_str(parts[1])
                        .decode_utf8_lossy()
                        .into_owned()
                } else {
                    String::new()
                };

                if filename.is_empty() {
                    return self
                        .base
                        .resolve_filekeeper(
                            host_url.as_str(),
                            "",
                            page,
                            Some(expected_title),
                            |f, t| self.filename_identifies_title(f, t),
                        )
                        .await;
                }

                validate_candidate_filename(&filename)?;
                if !self.filename_identifies_title(&filename, expected_title) {
                    return Err(SourceError::unavailable(
                        "host filename does not match the requested base game",
                    ));
                }
                if !label.eq_ignore_ascii_case("download here")
                    && !BASE_FILENAME_RE.is_match(&filename)
                    && !(self.base.platform() == "xboxseriesx" && XBOX_RE.is_match(&filename))
                {
                    return Err(SourceError::unavailable(
                        "mirror filename does not identify a base game",
                    ));
                }

                self.base
                    .resolve_filekeeper(host_url.as_str(), &filename, page, None, |f, t| {
                        self.filename_identifies_title(f, t)
                    })
                    .await
            }
            .await;

            match attempt {
                Ok(candidate) => return Ok(candidate),
                Err(err) if err.cancelled => return Err(err),
                Err(err) => {
                    if !reasons.contains(&err.message) {
                        reasons.push(err.message);
                    }
                }
            }
        }

        let reason = if reasons.is_empty() {
            "no resolvable base-game link (updates/DLC are not base games)".to_string()
        } else {
            reasons.join("; ")
        };
        Err(SourceError::unavailable(format!(
            "RomsLab base game unavailable: {reason}"
        )))
    }
}

impl DownloadSource for RomsLabSource {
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

impl SourceAdapter for RomsLabSource {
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
            let cleaned = clean_title(title);
            let entries = self
                .collect_entries(Some(&cleaned), |collected| {
                    collected.iter().any(|e| e.key == target)
                })
                .await?;

            if let Some(entry) = entries.into_iter().find(|e| e.key == target) {
                let candidate = self.resolve_game(&entry.url, &target, Some(title)).await?;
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
            let mut seen = HashSet::new();
            let entries = self
                .collect_entries(None, |collected| {
                    if limit == 0 {
                        return false;
                    }
                    let unique = collected
                        .iter()
                        .map(|e| e.key.as_str())
                        .collect::<HashSet<_>>()
                        .len();
                    unique >= limit
                })
                .await?;

            let mut titles = Vec::new();
            for entry in entries {
                if seen.insert(entry.key) {
                    titles.push(entry.title);
                    if limit > 0 && titles.len() >= limit {
                        break;
                    }
                }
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
    fn platform_matching_and_detail_button_filtering() {
        let switch_src = RomsLabSource::new(test_console("switch"));
        let empty = HashSet::new();
        assert!(switch_src.matches_entry("Hades Switch NSP", &empty, false));
        assert!(!switch_src.matches_entry("Hades Switch 2 NSP", &empty, false));
        assert!(!switch_src.matches_entry("Bloodborne PS5 PKG", &empty, false));

        let ps5_src = RomsLabSource::new(test_console("ps5"));
        assert!(ps5_src.matches_entry("Astro Bot PS5 PKG", &empty, false));
        assert!(!ps5_src.matches_entry("Hades Switch NSP", &empty, false));

        let detail_html = r#"
        <html><body>
          <h1 class="name">Hades Switch NSP</h1>
          <div class="btns">
            <a class="btn-download" href="https://buzzheavier.com/upd1">Update v1.0.2</a>
            <a class="btn-download" href="https://buzzheavier.com/dlc1">DLC Pack</a>
            <a class="btn-download" href="https://buzzheavier.com/base1">Download Here</a>
          </div>
        </body></html>"#;
        let buttons = RomsLabSource::parse_detail_buttons(detail_html, "hades").unwrap();
        assert_eq!(buttons.len(), 1);
        assert_eq!(buttons[0].0, "Download Here");
        assert_eq!(buttons[0].1, "https://buzzheavier.com/base1");
    }

    #[tokio::test]
    async fn list_popular_paginates_category_and_excludes_demos_and_emulators() {
        let (base, handle) = spawn_server(|path, _| match path {
            "/category/switch-games-1/" => (
                200,
                vec![("Content-Type", "text/html".to_string())],
                br#"<html><body>
                    <ul class="grid-posts">
                        <li class="post-item category-switch-games-1">
                            <h2><a class="post-title" href="/hades-switch/">Hades Switch NSP</a></h2>
                        </li>
                        <li class="post-item category-switch-games-1">
                            <h2><a class="post-title" href="/ryujinx-emulator/">Ryujinx Emulator Switch</a></h2>
                        </li>
                        <li class="post-item category-switch-games-1">
                            <h2><a class="post-title" href="/demo-game/">Pikmin Demo Switch</a></h2>
                        </li>
                    </ul>
                    <div class="wp-pagenavi">
                        <a class="nextpostslink" href="/category/switch-games-1/page/2/">Next</a>
                    </div>
                </body></html>"#
                    .to_vec(),
            ),
            "/category/switch-games-1/page/2/" => (
                200,
                vec![("Content-Type", "text/html".to_string())],
                br#"<html><body>
                    <ul class="grid-posts">
                        <li class="post-item category-switch-games-1">
                            <h2><a class="post-title" href="/celeste-switch/">Celeste Switch NSP</a></h2>
                        </li>
                    </ul>
                </body></html>"#
                    .to_vec(),
            ),
            _ => (404, vec![("Content-Type", "text/plain".to_string())], Vec::new()),
        })
        .await;

        let source = RomsLabSource::new(test_console("switch"))
            .with_base_url(&base)
            .with_client(fast_client());
        assert_eq!(source.name(), "romslab");

        let popular = source.list_popular(10, &[]).await.unwrap();
        assert_eq!(popular, vec!["Hades", "Celeste"]);

        // Unsupported console returns empty list cleanly.
        let disabled = RomsLabSource::new(test_console("nes")).with_base_url(&base);
        assert!(disabled.list_popular(5, &[]).await.unwrap().is_empty());

        handle.abort();
    }

    #[tokio::test]
    async fn find_url_dispatches_to_filekeeper_and_handles_cloudflare() {
        let (base, handle) = spawn_server(|path, origin| match path {
            "/?s=Astro+Bot&post_type=post" => (
                200,
                vec![("Content-Type", "text/html".to_string())],
                br#"<html><body>
                    <ul class="grid-posts">
                        <li class="post-item">
                            <h2><a class="post-title" href="/astro-bot-ps5/">Astro Bot PS5 PKG</a></h2>
                        </li>
                    </ul>
                </body></html>"#
                    .to_vec(),
            ),
            "/astro-bot-ps5/" => (
                200,
                vec![("Content-Type", "text/html".to_string())],
                format!(
                    r#"<html><body>
                        <h1 class="name">Astro Bot PS5 PKG</h1>
                        <div class="btns">
                            <a class="btn-download" href="https://datanodes.to/abc">Datanodes</a>
                            <a class="btn-download" href="{origin}/fk42/Astro_Bot_PS5_Base.pkg">Download Here</a>
                        </div>
                    </body></html>"#
                )
                .into_bytes(),
            ),
            "/fk42/Astro_Bot_PS5_Base.pkg" => (
                302,
                vec![("Location", format!("{origin}/download"))],
                Vec::new(),
            ),
            "/download" => (
                200,
                vec![("Content-Type", "text/html".to_string())],
                br#"<html><body>
                    <div id="download-countdown"
                         data-has-password="false"
                         data-has-captcha="false"
                         data-code="fk42"
                         data-countdown="0"
                         data-rand="rnd1"
                         data-referer=""
                         data-method="Free download"></div>
                </body></html>"#
                    .to_vec(),
            ),
            "/?s=Blocked+Game&post_type=post" => (
                200,
                vec![("Content-Type", "text/html".to_string())],
                b"<html><title>Just a moment...</title><div>cf_chl_opt</div></html>".to_vec(),
            ),
            _ => (404, vec![("Content-Type", "text/plain".to_string())], Vec::new()),
        })
        .await;

        let source = RomsLabSource::new(test_console("ps5"))
            .with_base_url(&base)
            .with_client(fast_client())
            .with_resolver_config(HostResolverConfig {
                allow_http: true,
                filekeeper_hosts: vec!["127.0.0.1".to_string()],
                filekeeper_direct_hosts: vec!["127.0.0.1".to_string()],
                skip_countdown_sleep: true,
                ..HostResolverConfig::default()
            });

        // Cloudflare challenge propagates SourceError::cloudflare_blocked.
        let cf_err = source
            .find_url_for_game("Blocked Game", &[])
            .await
            .unwrap_err();
        assert!(cf_err.cloudflare_blocked);

        // Verify Filekeeper POST response with Location redirect works end-to-end.
        handle.abort();

        let (base2, handle2) = {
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
                        let first_line = req.lines().next().unwrap_or("");
                        let mut parts = first_line.split_whitespace();
                        let method = parts.next().unwrap_or("GET");
                        let path = parts.next().unwrap_or("/");
                        let resp = match (method, path) {
                            ("GET", "/?s=Astro+Bot&post_type=post") => {
                                let body = r#"<html><body><ul class="grid-posts"><li class="post-item"><h2><a class="post-title" href="/astro-bot-ps5/">Astro Bot PS5 PKG</a></h2></li></ul></body></html>"#;
                                format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).into_bytes()
                            }
                            ("GET", "/astro-bot-ps5/") => {
                                let body = format!(r#"<html><body><h1 class="name">Astro Bot PS5 PKG</h1><div class="btns"><a class="btn-download" href="https://datanodes.to/abc">Datanodes</a><a class="btn-download" href="{origin}/fk42/Astro_Bot_PS5_Base.pkg">Download Here</a></div></body></html>"#);
                                format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).into_bytes()
                            }
                            ("GET", "/fk42/Astro_Bot_PS5_Base.pkg") => {
                                format!("HTTP/1.1 302 Found\r\nLocation: {origin}/download\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
                            }
                            ("GET", "/download") => {
                                let body = r#"<html><body><div id="download-countdown" data-has-password="false" data-has-captcha="false" data-code="fk42" data-countdown="0" data-rand="rnd1" data-referer="" data-method="Free download"></div></body></html>"#;
                                format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).into_bytes()
                            }
                            ("POST", "/download") => {
                                format!("HTTP/1.1 302 Found\r\nLocation: {origin}/d/fk42/Astro_Bot_PS5_Base.pkg\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
                            }
                            ("HEAD", "/d/fk42/Astro_Bot_PS5_Base.pkg") => {
                                b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\nContent-Disposition: attachment; filename=\"Astro_Bot_PS5_Base.pkg\"\r\nConnection: close\r\n\r\n".to_vec()
                            }
                            _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                        };
                        let _ = stream.write_all(&resp).await;
                    });
                }
            });
            (origin, jh)
        };

        let source2 = RomsLabSource::new(test_console("ps5"))
            .with_base_url(&base2)
            .with_client(fast_client())
            .with_resolver_config(HostResolverConfig {
                allow_http: true,
                filekeeper_hosts: vec!["127.0.0.1".to_string()],
                filekeeper_direct_hosts: vec!["127.0.0.1".to_string()],
                skip_countdown_sleep: true,
                ..HostResolverConfig::default()
            });

        let cand = source2
            .find_url_for_game("Astro Bot", &[])
            .await
            .unwrap()
            .expect("filekeeper candidate");
        assert_eq!(cand.source, "romslab");
        assert_eq!(cand.filename, "Astro_Bot_PS5_Base.pkg");
        assert_eq!(cand.expected_size, Some(1024));
        assert_eq!(cand.url, format!("{base2}/d/fk42/Astro_Bot_PS5_Base.pkg"));

        handle2.abort();
    }
}
