//! Minerva collection torrent source adapter.
//!
//! Direct async Rust port of `retrofetch/sources/minerva_torrent.py`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::Method;
use tokio::sync::Mutex;
use url::Url;

use retrofetch_core::catalog::CatalogFile;
use retrofetch_core::config::ConsoleEntry;

use crate::adapters::minerva_http::{
    DEFAULT_ALLOWED_HOSTS, DEFAULT_BASE_URL as DEFAULT_BROWSE_BASE_URL, MinervaHttpSource,
    effective_minerva_paths, url_policy_for_base_url,
};
use crate::bencode::{
    MAX_TORRENT_BYTES, TorrentMetadata, parse_torrent_metadata, safe_torrent_path,
};
use crate::http::{HttpClient, RequestOptions, UrlPolicy};
use crate::transfer::active_stop_token;
use crate::types::{
    BoxFuture, DownloadCandidate, DownloadSource, ProgressCallback, SourceAdapter, SourceError,
    SourceResult, Transport,
};

pub const SOURCE_NAME: &str = "minerva_torrent";
pub const DEFAULT_ASSETS_BASE_URL: &str =
    "https://minerva-archive.org/assets/Minerva_Myrient_v0.3/";

/// Matches Python `urllib.parse.quote(filename, safe="-_.")`.
const TORRENT_FILENAME_ENCODE_SET: &AsciiSet =
    &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.');

type CachedTorrent = (Vec<u8>, TorrentMetadata);

/// Source adapter that resolves Minerva `/rom?name=...` catalog entries to exact
/// file selections inside Minerva collection `.torrent` files.
#[derive(Debug, Clone)]
pub struct MinervaTorrentSource {
    enabled: bool,
    minerva_path: Option<String>,
    assets_base_url: String,
    assets_url_policy: UrlPolicy,
    client: HttpClient,
    catalog: MinervaHttpSource,
    metadata_cache: Arc<Mutex<HashMap<String, CachedTorrent>>>,
}

impl MinervaTorrentSource {
    /// Construct a `MinervaTorrentSource` targeting the default Minerva endpoints.
    pub fn new(console_entry: ConsoleEntry, enabled: bool) -> Self {
        let client = HttpClient::new().expect("default HttpClient initialization failed");
        Self::with_client_and_base_url(
            console_entry,
            enabled,
            client,
            DEFAULT_BROWSE_BASE_URL,
            DEFAULT_ASSETS_BASE_URL,
        )
    }

    /// Construct a `MinervaTorrentSource` with an explicit `HttpClient`, browse base URL,
    /// and torrent assets base URL (used for offline tests).
    pub fn with_client_and_base_url(
        console_entry: ConsoleEntry,
        enabled: bool,
        client: HttpClient,
        browse_base_url: impl Into<String>,
        assets_base_url: impl Into<String>,
    ) -> Self {
        let minerva_paths = effective_minerva_paths(&console_entry);
        let minerva_path = minerva_paths.first().cloned();
        let catalog = MinervaHttpSource::with_client_and_base_url(
            console_entry,
            client.clone(),
            browse_base_url,
        );
        let normalized_assets = format!("{}/", assets_base_url.into().trim_end_matches('/'));
        let assets_url_policy = url_policy_for_base_url(&normalized_assets, DEFAULT_ALLOWED_HOSTS);
        Self {
            enabled,
            minerva_path,
            assets_base_url: normalized_assets,
            assets_url_policy,
            client,
            catalog,
            metadata_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.catalog = self.catalog.with_timeout(timeout);
        self
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    fn collection_torrent_url(&self, minerva_path: Option<&str>) -> SourceResult<Option<String>> {
        let Some(selected) = minerva_path.or(self.minerva_path.as_deref()) else {
            return Ok(None);
        };
        let trimmed = selected.trim_matches('/');
        if trimmed.is_empty() {
            return Ok(None);
        }
        let path = safe_torrent_path(trimmed)
            .map_err(|err| SourceError::permanent(format!("Invalid Minerva path: {err}")))?;
        let filename = format!(
            "Minerva_Myrient - {}.torrent",
            path.split('/').collect::<Vec<_>>().join(" - ")
        );
        let encoded = utf8_percent_encode(&filename, TORRENT_FILENAME_ENCODE_SET).to_string();
        let base = Url::parse(&self.assets_base_url)
            .map_err(|_| SourceError::permanent("Invalid Minerva assets base URL"))?;
        let joined = base
            .join(&encoded)
            .map_err(|_| SourceError::permanent("Invalid Minerva torrent URL"))?;
        Ok(Some(joined.to_string()))
    }

    fn catalog_full_path(catalog_file: &CatalogFile) -> SourceResult<Option<String>> {
        let Ok(parsed) = Url::parse(&catalog_file.url) else {
            return Ok(None);
        };
        if parsed.path().trim_end_matches('/') != "/rom" {
            return Ok(None);
        }
        let names: Vec<String> = parsed
            .query_pairs()
            .filter(|(k, _)| k == "name")
            .map(|(_, v)| v.into_owned())
            .collect();
        if names.len() != 1 {
            return Ok(None);
        }
        let path = safe_torrent_path(&names[0]).map_err(|err| {
            SourceError::permanent(format!("Invalid Minerva catalog path: {err}"))
        })?;
        let basename = path.rsplit('/').next().unwrap_or(&path);
        if basename != catalog_file.filename {
            return Err(SourceError::permanent(
                "Minerva catalog filename does not match its full path",
            ));
        }
        Ok(Some(path))
    }

    async fn fetch_torrent_bytes(&self, url: &str) -> SourceResult<Vec<u8>> {
        let stop = active_stop_token();
        if stop.as_ref().is_some_and(|t| t.is_cancelled()) {
            return Err(SourceError::cancelled_default());
        }
        let mut opts = RequestOptions::metadata(SOURCE_NAME, self.assets_url_policy.clone())
            .require_html(false)
            .max_body_bytes(Some(MAX_TORRENT_BYTES));
        opts.detect_cloudflare = false;
        opts.cancel = stop;
        let resp = self.client.send(Method::GET, url, opts).await?;
        if resp.body.len() > MAX_TORRENT_BYTES {
            return Err(SourceError::permanent(format!(
                "Minerva torrent metadata exceeds {MAX_TORRENT_BYTES} bytes"
            )));
        }
        Ok(resp.body)
    }

    async fn metadata(&self, url: &str) -> SourceResult<CachedTorrent> {
        let mut guard = self.metadata_cache.lock().await;
        if let Some(cached) = guard.get(url) {
            return Ok(cached.clone());
        }
        let content = self.fetch_torrent_bytes(url).await?;
        let parsed = parse_torrent_metadata(&content).map_err(|err| {
            SourceError::permanent(format!("Invalid Minerva torrent metadata: {err}"))
        })?;
        let entry = (content, parsed);
        guard.insert(url.to_string(), entry.clone());
        Ok(entry)
    }
}

impl DownloadSource for MinervaTorrentSource {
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
                "Minerva torrent transfer requires the qBittorrent coordinator",
            ))
        })
    }
}

impl SourceAdapter for MinervaTorrentSource {
    fn find_url_for_game<'a>(
        &'a self,
        title: &'a str,
        region_priority: &'a [String],
    ) -> BoxFuture<'a, SourceResult<Option<DownloadCandidate>>> {
        Box::pin(async move {
            if !self.enabled {
                return Ok(None);
            }
            let Some((raw_root, entry)) = self
                .catalog
                .get_entry_with_root(title, region_priority)
                .await?
            else {
                return Ok(None);
            };
            if entry.files.len() != 1 {
                return Ok(None);
            }
            let Some(full_path) = Self::catalog_full_path(&entry.files[0])? else {
                return Ok(None);
            };
            let Some(torrent_url) = self.collection_torrent_url(Some(&raw_root))? else {
                return Ok(None);
            };

            let root = safe_torrent_path(raw_root.trim_matches('/'))
                .map_err(|err| SourceError::permanent(format!("Invalid Minerva path: {err}")))?;
            if full_path != root && !full_path.starts_with(&format!("{root}/")) {
                return Err(SourceError::permanent(
                    "Minerva catalog path escapes its console collection",
                ));
            }

            let (torrent_bytes, metadata) = self.metadata(&torrent_url).await?;
            let matches = metadata.files_for_path(&full_path);
            if matches.len() > 1 {
                return Err(SourceError::permanent(
                    "Minerva torrent contains a case-fold duplicate of the selected path",
                ));
            }
            let Some(artifact) = matches.first().copied() else {
                return Ok(None);
            };
            if artifact.path != full_path {
                return Ok(None);
            }

            let filename = artifact.path.rsplit('/').next().unwrap_or(&artifact.path);
            let mut candidate = DownloadCandidate::new(&torrent_url, filename, SOURCE_NAME);
            candidate.expected_size = Some(artifact.size);
            candidate.expected_sha1 = artifact.sha1.clone();
            candidate.expected_crc32 = artifact.crc32.clone();
            candidate.transport = Transport::Torrent;

            candidate.extra.insert(
                "transport".to_string(),
                serde_json::Value::String("torrent".to_string()),
            );
            candidate.extra.insert(
                "torrent_url".to_string(),
                serde_json::Value::String(torrent_url),
            );
            candidate.extra.insert(
                "torrent_infohash".to_string(),
                serde_json::Value::String(metadata.infohash.clone()),
            );
            candidate.extra.insert(
                "torrent_internal_path".to_string(),
                serde_json::Value::String(artifact.path.clone()),
            );
            candidate.extra.insert(
                "torrent_file_index".to_string(),
                serde_json::json!(artifact.index),
            );
            candidate.extra.insert(
                "torrent_name".to_string(),
                serde_json::Value::String(metadata.name.clone()),
            );
            candidate.extra.insert(
                "torrent_bytes_hex".to_string(),
                serde_json::Value::String(hex::encode(&torrent_bytes)),
            );
            candidate.extra.insert(
                "minerva_full_path".to_string(),
                serde_json::Value::String(full_path),
            );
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
                "artifact_md5".to_string(),
                match &artifact.md5 {
                    Some(md5) => serde_json::Value::String(md5.clone()),
                    None => serde_json::Value::Null,
                },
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
            if !self.enabled {
                return Ok(Vec::new());
            }
            self.catalog.list_popular(limit, region_priority).await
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
            extensions: vec!["zip".into()],
            cd_based: false,
            region_alias_of: None,
            region_filter: None,
            skip_reason: None,
        }
    }

    fn bencode_str(s: &[u8]) -> Vec<u8> {
        let mut out = format!("{}:", s.len()).into_bytes();
        out.extend_from_slice(s);
        out
    }

    fn build_sample_torrent(
        name: &str,
        file_path_parts: &[&str],
        size: u64,
        sha1_hex: &str,
    ) -> Vec<u8> {
        let mut info = Vec::new();
        info.push(b'd');
        // keys must be in sorted order: files, name, piece length, pieces
        info.extend_from_slice(&bencode_str(b"files"));
        info.push(b'l');
        info.push(b'd');
        info.extend_from_slice(&bencode_str(b"length"));
        info.extend_from_slice(format!("i{size}e").as_bytes());
        info.extend_from_slice(&bencode_str(b"path"));
        info.push(b'l');
        for part in file_path_parts {
            info.extend_from_slice(&bencode_str(part.as_bytes()));
        }
        info.push(b'e');
        info.extend_from_slice(&bencode_str(b"sha1"));
        info.extend_from_slice(&bencode_str(&hex::decode(sha1_hex).unwrap()));
        info.push(b'e');
        info.push(b'e');

        info.extend_from_slice(&bencode_str(b"name"));
        info.extend_from_slice(&bencode_str(name.as_bytes()));
        info.extend_from_slice(&bencode_str(b"piece length"));
        info.extend_from_slice(b"i16384e");
        info.extend_from_slice(&bencode_str(b"pieces"));
        info.extend_from_slice(&bencode_str(&[0u8; 20]));
        info.push(b'e');

        let mut root = Vec::new();
        root.push(b'd');
        root.extend_from_slice(&bencode_str(b"info"));
        root.extend_from_slice(&info);
        root.push(b'e');
        root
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
    async fn resolves_torrent_candidate_with_expected_extra_contract() {
        let sha1_hex = "0123456789abcdef0123456789abcdef01234567";
        let torrent_bytes = build_sample_torrent(
            "Minerva_Myrient_v0.3",
            &["No-Intro", "SNES", "EarthBound (USA).zip"],
            2_097_152,
            sha1_hex,
        );
        let browse_html = r#"<html><body>
            <a href="/rom?name=No-Intro%2FSNES%2FEarthBound%20(USA).zip">EarthBound (USA).zip</a>
        </body></html>"#;

        let mut routes = HashMap::new();
        routes.insert(
            "/browse/No-Intro/SNES/".into(),
            (200, "text/html".into(), browse_html.as_bytes().to_vec()),
        );
        routes.insert(
            "/assets/Minerva_Myrient%20-%20No-Intro%20-%20SNES.torrent".into(),
            (
                200,
                "application/x-bittorrent".into(),
                torrent_bytes.clone(),
            ),
        );

        let origin = spawn_mock_server(routes).await;
        let source = MinervaTorrentSource::with_client_and_base_url(
            sample_console("No-Intro/SNES"),
            true,
            fast_client(),
            format!("{origin}/browse/"),
            format!("{origin}/assets/"),
        );

        let candidate = source
            .find_url_for_game("EarthBound", &["USA".into()])
            .await
            .unwrap()
            .expect("torrent candidate");

        assert_eq!(candidate.transport, Transport::Torrent);
        assert_eq!(candidate.filename, "EarthBound (USA).zip");
        assert_eq!(candidate.expected_size, Some(2_097_152));
        assert_eq!(candidate.expected_sha1.as_deref(), Some(sha1_hex));
        assert_eq!(
            candidate.extra.get("transport").and_then(|v| v.as_str()),
            Some("torrent")
        );
        assert_eq!(
            candidate
                .extra
                .get("torrent_internal_path")
                .and_then(|v| v.as_str()),
            Some("No-Intro/SNES/EarthBound (USA).zip")
        );
        assert_eq!(
            candidate
                .extra
                .get("torrent_file_index")
                .and_then(|v| v.as_u64()),
            Some(0)
        );
        assert_eq!(
            candidate.extra.get("torrent_name").and_then(|v| v.as_str()),
            Some("Minerva_Myrient_v0.3")
        );
        assert_eq!(
            candidate
                .extra
                .get("torrent_bytes_hex")
                .and_then(|v| v.as_str()),
            Some(hex::encode(&torrent_bytes).as_str())
        );

        let dl_err = source
            .download(&candidate, Path::new("/tmp"), None)
            .await
            .unwrap_err();
        assert!(!dl_err.retryable);
    }

    #[tokio::test]
    async fn disabled_source_returns_none_and_empty_popular() {
        let source = MinervaTorrentSource::with_client_and_base_url(
            sample_console("No-Intro/SNES"),
            false,
            fast_client(),
            "http://127.0.0.1:9/browse/",
            "http://127.0.0.1:9/assets/",
        );
        assert!(source.list_popular(10, &[]).await.unwrap().is_empty());
        assert!(
            source
                .find_url_for_game("EarthBound", &[])
                .await
                .unwrap()
                .is_none()
        );
    }
}
