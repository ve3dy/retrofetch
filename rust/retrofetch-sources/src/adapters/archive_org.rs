//! Internet Archive (`archive.org`) collection source adapter.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use reqwest::Method;
use tokio::sync::Mutex;

use retrofetch_core::catalog::{CatalogEntry, CatalogFile, build_catalog, parse_nointro_name};
use retrofetch_core::config::ConsoleEntry;

use crate::adapters::minerva_http::{
    download_catalog_files, quote_path_segment, url_policy_for_base_url,
};
use crate::http::{HttpClient, RequestOptions, UrlPolicy};
use crate::transfer::active_stop_token;
use crate::types::{
    BoxFuture, DownloadCandidate, DownloadSource, ProgressCallback, SourceAdapter, SourceError,
    SourceResult,
};

pub const SOURCE_NAME: &str = "archive_org";
pub const DEFAULT_METADATA_BASE_URL: &str = "https://archive.org/metadata/";
pub const DEFAULT_DOWNLOAD_BASE_URL: &str = "https://archive.org/download/";
pub const DEFAULT_ALLOWED_HOSTS: &[&str] = &["archive.org"];

const MAX_METADATA_FILES: usize = 20_000;
const MAX_ARCHIVE_METADATA_BYTES: usize = 32 * 1024 * 1024;

const DEFAULT_REGION_PRIORITY: &[&str] = &["USA", "World", "Europe", "Japan"];
const DEFAULT_EXCLUDE_KEYWORDS: &[&str] = &[
    "(Beta)",
    "(Proto)",
    "(Demo)",
    "(Sample)",
    "(Kiosk)",
    "(Trade Demo)",
];

const ARTIFACT_SUFFIXES: &[&str] = &[
    "_files.xml",
    "_meta.sqlite",
    "_meta.xml",
    "_reviews.xml",
    ".torrent",
    ".sqlite",
    ".xml",
    ".json",
    ".txt",
    ".png",
    ".jpg",
    ".jpeg",
    ".gif",
    ".webp",
    ".pdf",
];

#[derive(Debug, Clone, Default)]
struct FileMetaRecord {
    sha1: Option<String>,
    crc32: Option<String>,
    md5: Option<String>,
}

#[derive(Debug, Default)]
struct ArchiveCache {
    entries: HashMap<Vec<String>, Vec<CatalogEntry>>,
    index: HashMap<Vec<String>, HashMap<String, CatalogEntry>>,
    file_metadata: HashMap<String, FileMetaRecord>,
}

pub(crate) fn quote_archive_filename(name: &str) -> String {
    name.split('/')
        .map(quote_path_segment)
        .collect::<Vec<_>>()
        .join("/")
}

pub(crate) fn coerce_json_size(value: Option<&serde_json::Value>) -> Option<u64> {
    let v = value?;
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<u64>().ok();
    }
    None
}

fn non_empty_str(value: Option<&serde_json::Value>) -> Option<String> {
    value
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Source adapter for Internet Archive (`archive.org`) ROM collections.
#[derive(Debug, Clone)]
pub struct ArchiveOrgSource {
    console_entry: ConsoleEntry,
    identifier: Option<String>,
    extensions: Vec<String>,
    exclude_keywords: Vec<String>,
    metadata_base_url: String,
    download_base_url: String,
    metadata_url_policy: UrlPolicy,
    download_url_policy: UrlPolicy,
    client: HttpClient,
    timeout: Duration,
    cache: Arc<Mutex<ArchiveCache>>,
}

impl ArchiveOrgSource {
    /// Construct an `ArchiveOrgSource` targeting `https://archive.org/`.
    pub fn new(console_entry: ConsoleEntry) -> Self {
        let client = HttpClient::new().expect("default HttpClient initialization failed");
        Self::with_client_and_base_url(
            console_entry,
            client,
            DEFAULT_METADATA_BASE_URL,
            DEFAULT_DOWNLOAD_BASE_URL,
        )
    }

    /// Construct an `ArchiveOrgSource` with an explicit `HttpClient` and base URLs
    /// (used for offline loopback tests).
    pub fn with_client_and_base_url(
        console_entry: ConsoleEntry,
        client: HttpClient,
        metadata_base_url: impl Into<String>,
        download_base_url: impl Into<String>,
    ) -> Self {
        let identifier = console_entry
            .archive_org_identifier
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let extensions = console_entry.extensions.clone();
        let meta_base = format!("{}/", metadata_base_url.into().trim_end_matches('/'));
        let dl_base = format!("{}/", download_base_url.into().trim_end_matches('/'));
        let metadata_url_policy = url_policy_for_base_url(&meta_base, DEFAULT_ALLOWED_HOSTS);
        let download_url_policy = url_policy_for_base_url(&dl_base, DEFAULT_ALLOWED_HOSTS);
        Self {
            console_entry,
            identifier,
            extensions,
            exclude_keywords: DEFAULT_EXCLUDE_KEYWORDS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            metadata_base_url: meta_base,
            download_base_url: dl_base,
            metadata_url_policy,
            download_url_policy,
            client,
            timeout: Duration::from_secs(60),
            cache: Arc::new(Mutex::new(ArchiveCache::default())),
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

    fn metadata_url_for(&self, id: &str) -> String {
        format!("{}{}", self.metadata_base_url, quote_path_segment(id))
    }

    fn download_url_for(&self, id: &str, filename: &str) -> String {
        format!(
            "{}{}/{}",
            self.download_base_url,
            quote_path_segment(id),
            quote_archive_filename(filename)
        )
    }

    fn is_catalog_file(&self, name: &str) -> bool {
        if name.is_empty() {
            return false;
        }
        let name_lc = name.to_ascii_lowercase();
        if ARTIFACT_SUFFIXES
            .iter()
            .any(|suffix| name_lc.ends_with(suffix))
        {
            return false;
        }
        if name_lc.starts_with("__ia_thumb") {
            return false;
        }
        if !self.extensions.is_empty() {
            return self.extensions.iter().any(|ext| {
                let dotted = format!(".{}", ext.trim_start_matches('.').to_ascii_lowercase());
                name_lc.ends_with(&dotted)
            });
        }
        let basename = name.rsplit('/').next().unwrap_or(name);
        basename.contains('.')
    }

    async fn fetch_metadata_for(&self, id: &str) -> SourceResult<serde_json::Value> {
        let url = self.metadata_url_for(id);
        let stop = active_stop_token();
        if stop.as_ref().is_some_and(|t| t.is_cancelled()) {
            return Err(SourceError::cancelled_default());
        }
        let mut opts = RequestOptions::metadata(SOURCE_NAME, self.metadata_url_policy.clone())
            .require_html(false)
            .max_body_bytes(Some(MAX_ARCHIVE_METADATA_BYTES));
        opts.detect_cloudflare = false;
        opts.cancel = stop;

        let resp = match self.client.send(Method::GET, &url, opts).await {
            Ok(resp) => resp,
            Err(err) if !err.retryable && err.message.ends_with("HTTP 404") => {
                return Ok(serde_json::Value::Object(serde_json::Map::new()));
            }
            Err(err) => return Err(err),
        };

        let payload: serde_json::Value = serde_json::from_slice(&resp.body)
            .map_err(|_| SourceError::permanent("archive.org metadata returned invalid JSON"))?;
        if payload.is_object() {
            Ok(payload)
        } else {
            Ok(serde_json::Value::Object(serde_json::Map::new()))
        }
    }

    async fn fetch_catalog_files_for_identifier(
        &self,
        id: Option<&str>,
    ) -> SourceResult<(Vec<CatalogFile>, HashMap<String, FileMetaRecord>)> {
        let Some(id) = id else {
            return Ok((Vec::new(), HashMap::new()));
        };
        let metadata = self.fetch_metadata_for(id).await?;
        let Some(raw_files) = metadata.get("files").and_then(serde_json::Value::as_array) else {
            return Ok((Vec::new(), HashMap::new()));
        };

        let mut files = Vec::new();
        let mut meta_map = HashMap::new();
        for raw in raw_files {
            if files.len() >= MAX_METADATA_FILES {
                break;
            }
            let Some(obj) = raw.as_object() else {
                continue;
            };
            let Some(name) = obj.get("name").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if !self.is_catalog_file(name) {
                continue;
            }
            let url = self.download_url_for(id, name);
            let size = coerce_json_size(obj.get("size"));
            files.push(CatalogFile {
                filename: name.to_string(),
                url,
                size,
            });
            meta_map.insert(
                name.to_string(),
                FileMetaRecord {
                    sha1: non_empty_str(obj.get("sha1")),
                    crc32: non_empty_str(obj.get("crc32")),
                    md5: non_empty_str(obj.get("md5")),
                },
            );
        }
        Ok((files, meta_map))
    }

    async fn fetch_catalog_files(
        &self,
    ) -> SourceResult<(Vec<CatalogFile>, HashMap<String, FileMetaRecord>)> {
        self.fetch_catalog_files_for_identifier(self.identifier.as_deref())
            .await
    }

    fn advanced_search_url(&self, start: usize, rows: usize) -> Option<String> {
        let id = self.identifier.as_deref()?;
        let root = self.metadata_base_url.strip_suffix("metadata/")?;
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("q", &format!("collection:{id}"))
            .append_pair("fl[]", "identifier")
            .append_pair("fl[]", "title")
            .append_pair("rows", &rows.to_string())
            .append_pair("start", &start.to_string())
            .append_pair("output", "json")
            .finish();
        Some(format!("{root}advancedsearch.php?{query}"))
    }

    async fn fetch_collection_entries(&self) -> SourceResult<Vec<CatalogEntry>> {
        const PAGE_ROWS: usize = 5000;
        let mut entries = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut start = 0usize;
        while let Some(url) = self.advanced_search_url(start, PAGE_ROWS) {
            let stop = active_stop_token();
            if stop.as_ref().is_some_and(|t| t.is_cancelled()) {
                return Err(SourceError::cancelled_default());
            }
            let mut opts = RequestOptions::metadata(SOURCE_NAME, self.metadata_url_policy.clone())
                .require_html(false)
                .max_body_bytes(Some(MAX_ARCHIVE_METADATA_BYTES));
            opts.detect_cloudflare = false;
            opts.cancel = stop;
            let resp = match self.client.send(Method::GET, &url, opts).await {
                Ok(resp) => resp,
                Err(err) if !err.retryable && err.message.ends_with("HTTP 404") => break,
                Err(err) => return Err(err),
            };
            let payload: serde_json::Value = serde_json::from_slice(&resp.body)
                .map_err(|_| SourceError::permanent("archive.org search returned invalid JSON"))?;
            let docs = payload
                .pointer("/response/docs")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            for doc in &docs {
                let Some(identifier) = doc.get("identifier").and_then(serde_json::Value::as_str)
                else {
                    continue;
                };
                let raw_title = doc
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let raw_title = raw_title.trim();
                if raw_title.is_empty() {
                    continue;
                }
                let prefix = format!("{}: ", self.console_entry.display_name);
                let title_body = raw_title.strip_prefix(&prefix).unwrap_or(raw_title).trim();
                let lower = title_body.to_ascii_lowercase();
                if self
                    .exclude_keywords
                    .iter()
                    .any(|kw| !kw.is_empty() && lower.contains(&kw.to_ascii_lowercase()))
                {
                    continue;
                }
                let parsed = parse_nointro_name(title_body);
                let title = parsed.title.trim();
                if title.is_empty() {
                    continue;
                }
                let region = parsed
                    .regions
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "Unknown".to_string());
                let key = title.to_lowercase();
                if !seen.insert(key) {
                    continue;
                }
                entries.push(CatalogEntry {
                    title: title.to_string(),
                    region,
                    files: vec![CatalogFile {
                        filename: identifier.to_string(),
                        url: format!("archive-item://{identifier}"),
                        size: None,
                    }],
                    source: SOURCE_NAME.to_string(),
                    tags: parsed.tags,
                });
            }
            let total = payload
                .pointer("/response/numFound")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as usize;
            start += docs.len();
            if docs.is_empty() || start >= total || entries.len() >= MAX_METADATA_FILES {
                break;
            }
        }
        Ok(entries)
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

    async fn catalog_entries(&self, region_priority: &[String]) -> SourceResult<Vec<CatalogEntry>> {
        let priority = self.effective_priority(region_priority);
        let mut guard = self.cache.lock().await;
        if let Some(cached) = guard.entries.get(&priority) {
            return Ok(cached.clone());
        }
        let (files, meta_map) = self.fetch_catalog_files().await?;
        guard.file_metadata.extend(meta_map);

        let mut entries = if files.is_empty() && self.identifier.is_some() {
            self.fetch_collection_entries().await?
        } else {
            build_catalog(&files, &priority, &self.exclude_keywords, true)
        };
        entries.retain(|entry| self.matches_region_filter(entry));
        for entry in &mut entries {
            entry.source = SOURCE_NAME.to_string();
        }
        let index: HashMap<String, CatalogEntry> = entries
            .iter()
            .map(|e| (e.title.to_lowercase(), e.clone()))
            .collect();
        guard.entries.insert(priority.clone(), entries.clone());
        guard.index.insert(priority, index);
        Ok(entries)
    }

    /// Look up a grouped `CatalogEntry` by title.
    pub async fn get_entry(
        &self,
        title: &str,
        region_priority: &[String],
    ) -> SourceResult<Option<CatalogEntry>> {
        let priority = self.effective_priority(region_priority);
        let _ = self.catalog_entries(&priority).await?;
        let guard = self.cache.lock().await;
        Ok(guard
            .index
            .get(&priority)
            .and_then(|idx| idx.get(&title.to_lowercase()))
            .cloned())
    }
}

impl DownloadSource for ArchiveOrgSource {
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
            let has_identifier = candidate
                .extra
                .get("identifier")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| !s.is_empty())
                || self.identifier.is_some();
            if !has_identifier {
                return Err(SourceError::unavailable(
                    "archive.org candidate missing identifier",
                ));
            }
            download_catalog_files(
                candidate,
                dest_dir,
                SOURCE_NAME,
                &candidate.url,
                &self.client,
                &self.download_url_policy,
                self.timeout,
                progress,
            )
            .await
        })
    }
}

impl SourceAdapter for ArchiveOrgSource {
    fn find_url_for_game<'a>(
        &'a self,
        title: &'a str,
        region_priority: &'a [String],
    ) -> BoxFuture<'a, SourceResult<Option<DownloadCandidate>>> {
        Box::pin(async move {
            let Some(entry) = self.get_entry(title, region_priority).await? else {
                return Ok(None);
            };
            let Some(catalog_file) = entry.files.first() else {
                return Ok(None);
            };
            if let Some(child_id) = catalog_file.url.strip_prefix("archive-item://") {
                let child_id = child_id.to_string();
                let (child_files, meta_map) = self
                    .fetch_catalog_files_for_identifier(Some(&child_id))
                    .await?;
                let Some(actual) = child_files.first() else {
                    return Ok(None);
                };
                let meta = meta_map.get(&actual.filename).cloned().unwrap_or_default();
                let mut candidate =
                    DownloadCandidate::new(&actual.url, &actual.filename, SOURCE_NAME);
                candidate.expected_size = actual.size;
                candidate.expected_sha1 = meta.sha1;
                candidate.expected_crc32 = meta.crc32;
                candidate.extra.insert(
                    "identifier".to_string(),
                    serde_json::Value::String(child_id),
                );
                if let Some(md5) = meta.md5 {
                    candidate
                        .extra
                        .insert("artifact_md5".to_string(), serde_json::Value::String(md5));
                }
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
                        child_files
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
                return Ok(Some(candidate));
            }
            let meta = {
                let guard = self.cache.lock().await;
                guard
                    .file_metadata
                    .get(&catalog_file.filename)
                    .cloned()
                    .unwrap_or_default()
            };

            let mut candidate =
                DownloadCandidate::new(&catalog_file.url, &catalog_file.filename, SOURCE_NAME);
            candidate.expected_size = catalog_file.size;
            candidate.expected_sha1 = meta.sha1;
            candidate.expected_crc32 = meta.crc32;

            if let Some(id) = &self.identifier {
                candidate.extra.insert(
                    "identifier".to_string(),
                    serde_json::Value::String(id.clone()),
                );
            }
            if let Some(md5) = meta.md5 {
                candidate
                    .extra
                    .insert("artifact_md5".to_string(), serde_json::Value::String(md5));
            }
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
            let entries = self.catalog_entries(region_priority).await?;
            let mut titles: Vec<String> = entries.into_iter().map(|e| e.title).collect();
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

    fn sample_console(identifier: Option<&str>) -> ConsoleEntry {
        ConsoleEntry {
            shortname: "nes".into(),
            display_name: "NES".into(),
            class: "A".into(),
            igdb_platform_id: None,
            dat_system: None,
            minerva_path: None,
            minerva_paths: Vec::new(),
            archive_org_identifier: identifier.map(ToOwned::to_owned),
            romsfun_slug: None,
            romsretro_slug: None,
            coolrom_slug: None,
            vimm_slug: None,
            extensions: vec!["zip".into(), "nes".into()],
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
        format!("http://127.0.0.1:{}", addr.port())
    }

    fn fast_client() -> HttpClient {
        HttpClient::with_config(
            Duration::from_secs(5),
            Arc::new(HostRateLimiter::new(Duration::ZERO)),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn parses_metadata_hashes_and_downloads_best_region() {
        let metadata_json = serde_json::json!({
            "files": [
                {"name": "nes-set_meta.xml", "size": "123"},
                {"name": "__ia_thumb.jpg", "size": "456"},
                {
                    "name": "Super Mario Bros. (Japan).zip",
                    "size": "32000",
                    "sha1": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "crc32": "11111111",
                    "md5": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                },
                {
                    "name": "Super Mario Bros. (USA).zip",
                    "size": "13",
                    "sha1": "0123456789abcdef0123456789abcdef01234567",
                    "crc32": "deadbeef",
                    "md5": "00112233445566778899aabbccddeeff"
                }
            ]
        });

        let mut routes = HashMap::new();
        routes.insert(
            "/metadata/nes-set".into(),
            (
                200,
                "application/json".into(),
                serde_json::to_vec(&metadata_json).unwrap(),
            ),
        );
        routes.insert(
            "/download/nes-set/Super%20Mario%20Bros.%20%28USA%29.zip".into(),
            (
                200,
                "application/octet-stream".into(),
                b"nes-rom-bytes".to_vec(),
            ),
        );

        let origin = spawn_mock_server(routes).await;
        let source = ArchiveOrgSource::with_client_and_base_url(
            sample_console(Some("nes-set")),
            fast_client(),
            format!("{origin}/metadata/"),
            format!("{origin}/download/"),
        );

        let titles = source
            .list_popular(10, &["USA".into(), "Japan".into()])
            .await
            .unwrap();
        assert_eq!(titles, vec!["Super Mario Bros."]);

        let candidate = source
            .find_url_for_game("Super Mario Bros.", &["USA".into(), "Japan".into()])
            .await
            .unwrap()
            .expect("candidate");
        assert_eq!(candidate.filename, "Super Mario Bros. (USA).zip");
        assert_eq!(candidate.expected_size, Some(13));
        assert_eq!(
            candidate.expected_sha1.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(candidate.expected_crc32.as_deref(), Some("deadbeef"));
        assert_eq!(
            candidate.extra.get("artifact_md5").and_then(|v| v.as_str()),
            Some("00112233445566778899aabbccddeeff")
        );

        let tmp = tempfile::tempdir().unwrap();
        let saved = source.download(&candidate, tmp.path(), None).await.unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), b"nes-rom-bytes");
    }

    #[tokio::test]
    async fn resolves_collection_member_metadata() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://127.0.0.1:{}", addr.port());
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, body) = if path.starts_with("/advancedsearch.php?") {
                    (
                        200,
                        serde_json::to_vec(&serde_json::json!({
                            "response": {
                                "numFound": 1,
                                "docs": [{"identifier": "combat_child", "title": "NES: Combat"}]
                            }
                        }))
                        .unwrap(),
                    )
                } else if path == "/metadata/atari_2600_library" {
                    (200, br#"{"files":[]}"#.to_vec())
                } else if path == "/metadata/combat_child" {
                    (
                        200,
                        serde_json::to_vec(&serde_json::json!({
                            "files": [{"name": "Combat (USA).nes", "size": "10"}]
                        }))
                        .unwrap(),
                    )
                } else if path == "/download/combat_child/Combat%20%28USA%29.nes" {
                    (200, b"combat-run".to_vec())
                } else {
                    (404, Vec::new())
                };
                let reason = if status == 200 { "OK" } else { "Not Found" };
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            }
        });

        let source = ArchiveOrgSource::with_client_and_base_url(
            sample_console(Some("atari_2600_library")),
            fast_client(),
            format!("{origin}/metadata/"),
            format!("{origin}/download/"),
        );
        let candidate = source
            .find_url_for_game("Combat", &[])
            .await
            .unwrap()
            .expect("collection candidate");
        assert_eq!(candidate.filename, "Combat (USA).nes");
        assert_eq!(candidate.expected_size, Some(10));
        assert_eq!(
            candidate.url,
            format!("{origin}/download/combat_child/Combat%20%28USA%29.nes")
        );

        let tmp = tempfile::tempdir().unwrap();
        let saved = source.download(&candidate, tmp.path(), None).await.unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), b"combat-run");
    }

    #[tokio::test]
    async fn missing_404_collection_returns_empty_catalog() {
        let origin = spawn_mock_server(HashMap::new()).await;
        let source = ArchiveOrgSource::with_client_and_base_url(
            sample_console(Some("does-not-exist")),
            fast_client(),
            format!("{origin}/metadata/"),
            format!("{origin}/download/"),
        );
        assert!(source.list_popular(10, &[]).await.unwrap().is_empty());
        assert!(
            source
                .find_url_for_game("Anything", &[])
                .await
                .unwrap()
                .is_none()
        );
    }
}
