//! Console BIOS / firmware catalog and safe downloader.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use reqwest::Method;
use tokio::sync::Mutex;

use retrofetch_core::config::ConsoleEntry;

use crate::adapters::archive_org::{
    DEFAULT_ALLOWED_HOSTS as ARCHIVE_ALLOWED_HOSTS,
    DEFAULT_DOWNLOAD_BASE_URL as DEFAULT_ARCHIVE_DOWNLOAD_BASE_URL,
    DEFAULT_METADATA_BASE_URL as DEFAULT_ARCHIVE_METADATA_BASE_URL, coerce_json_size,
    quote_archive_filename,
};
use crate::adapters::minerva_http::{
    DEFAULT_ALLOWED_HOSTS as MINERVA_ALLOWED_HOSTS, DEFAULT_BASE_URL as DEFAULT_MINERVA_BASE_URL,
    MinervaHttpSource, quote_path_segment, safe_dest_path, url_policy_for_base_url,
};
use crate::http::{HttpClient, MAX_METADATA_BYTES, RequestOptions, UrlPolicy};
use crate::transfer::{
    StreamOptions, active_event_bus, active_pause_flag, active_stop_token, stream_http_download,
};
use crate::types::{BiosCatalog, BiosFile, ProgressCallback, SourceError, SourceResult};

pub const DEFAULT_LIBRETRO_IDENTIFIER: &str = "retroarch_bios";

const BIOS_EXTENSIONS: &[&str] = &[".bin", ".rom", ".pce", ".zip", ".7z", ".iso"];

const MINERVA_BIOS_PATHS: &[(&str, &str)] = &[
    ("psx", "Redump/Sony - PlayStation - BIOS Images"),
    ("ps2", "Redump/Sony - PlayStation 2 - BIOS Images"),
    ("saturn", "Redump/Sega - Saturn - BIOS Images"),
    ("segacd", "Redump/Sega - Mega CD & Sega CD - BIOS Images"),
    ("megacd", "Redump/Sega - Mega CD & Sega CD - BIOS Images"),
    ("dreamcast", "Redump/Sega - Dreamcast - BIOS Images"),
    (
        "3do",
        "Redump/Panasonic - 3DO Interactive Multiplayer - BIOS Images",
    ),
    (
        "pcenginecd",
        "Redump/NEC - PC Engine CD & TurboGrafx CD - BIOS Images",
    ),
    (
        "tg-cd",
        "Redump/NEC - PC Engine CD & TurboGrafx CD - BIOS Images",
    ),
    ("neogeocd", "Redump/SNK - Neo Geo CD - BIOS Images"),
    ("gc", "Redump/Nintendo - GameCube - BIOS Images"),
];

const LIBRETRO_FILE_MAP: &[(&str, &[&str])] = &[
    (
        "psx",
        &[
            "scph5500.bin",
            "scph5501.bin",
            "scph5502.bin",
            "scph1001.bin",
        ],
    ),
    ("ps2", &["scph39001.bin", "scph10000.bin", "scph70000.bin"]),
    (
        "saturn",
        &["saturn_bios.bin", "mpr-17933.bin", "sega_101.bin"],
    ),
    (
        "segacd",
        &["bios_CD_U.bin", "bios_CD_E.bin", "bios_CD_J.bin"],
    ),
    (
        "megacd",
        &["bios_CD_U.bin", "bios_CD_E.bin", "bios_CD_J.bin"],
    ),
    ("dreamcast", &["dc_boot.bin", "dc_flash.bin"]),
    (
        "3do",
        &[
            "panafz10.bin",
            "panafz10-norsa.bin",
            "panafz1.bin",
            "goldstar.bin",
        ],
    ),
    ("pcenginecd", &["syscard3.pce"]),
    ("tg-cd", &["syscard3.pce"]),
    ("neogeocd", &["neocd.bin", "uni-bioscd.rom"]),
    ("gc", &["IPL.bin", "ipl.bin"]),
];

fn minerva_bios_path(console: &str) -> Option<&'static str> {
    MINERVA_BIOS_PATHS
        .iter()
        .find(|(k, _)| *k == console)
        .map(|(_, v)| *v)
}

fn libretro_files_for(console: &str) -> &'static [&'static str] {
    LIBRETRO_FILE_MAP
        .iter()
        .find(|(k, _)| *k == console)
        .map(|(_, v)| *v)
        .unwrap_or(&[])
}

fn bios_console_entry(console: &str, minerva_path: &str) -> ConsoleEntry {
    ConsoleEntry {
        shortname: console.to_string(),
        display_name: console.to_string(),
        class: "A".to_string(),
        igdb_platform_id: None,
        dat_system: None,
        minerva_path: Some(minerva_path.to_string()),
        minerva_paths: Vec::new(),
        archive_org_identifier: None,
        romsfun_slug: None,
        romsretro_slug: None,
        coolrom_slug: None,
        vimm_slug: None,
        extensions: BIOS_EXTENSIONS.iter().map(|s| (*s).to_string()).collect(),
        cd_based: false,
        region_alias_of: None,
        region_filter: None,
        skip_reason: None,
    }
}

/// BIOS/firmware source that queries Minerva BIOS directories first and falls back to
/// the Internet Archive libretro BIOS pack.
#[derive(Debug, Clone)]
pub struct BiosSource {
    client: HttpClient,
    minerva_base_url: String,
    minerva_url_policy: UrlPolicy,
    archive_identifier: String,
    archive_metadata_base_url: String,
    archive_download_base_url: String,
    archive_metadata_url_policy: UrlPolicy,
    archive_download_url_policy: UrlPolicy,
    timeout: Duration,
    catalog_cache: Arc<Mutex<HashMap<String, BiosCatalog>>>,
}

impl Default for BiosSource {
    fn default() -> Self {
        Self::new()
    }
}

impl BiosSource {
    /// Construct a `BiosSource` using default Minerva and Archive.org endpoints.
    pub fn new() -> Self {
        let client = HttpClient::new().expect("default HttpClient initialization failed");
        Self::with_client(client)
    }

    /// Construct a `BiosSource` with a custom `HttpClient`.
    pub fn with_client(client: HttpClient) -> Self {
        Self::with_client_and_urls(
            client,
            DEFAULT_MINERVA_BASE_URL,
            DEFAULT_LIBRETRO_IDENTIFIER,
            DEFAULT_ARCHIVE_METADATA_BASE_URL,
            DEFAULT_ARCHIVE_DOWNLOAD_BASE_URL,
        )
    }

    /// Construct a `BiosSource` with explicit client and base URLs (for offline tests).
    pub fn with_client_and_urls(
        client: HttpClient,
        minerva_base_url: impl Into<String>,
        archive_identifier: impl Into<String>,
        archive_metadata_base_url: impl Into<String>,
        archive_download_base_url: impl Into<String>,
    ) -> Self {
        let minerva_base = format!("{}/", minerva_base_url.into().trim_end_matches('/'));
        let meta_base = format!(
            "{}/",
            archive_metadata_base_url.into().trim_end_matches('/')
        );
        let dl_base = format!(
            "{}/",
            archive_download_base_url.into().trim_end_matches('/')
        );
        let minerva_url_policy = url_policy_for_base_url(&minerva_base, MINERVA_ALLOWED_HOSTS);
        let archive_metadata_url_policy =
            url_policy_for_base_url(&meta_base, ARCHIVE_ALLOWED_HOSTS);
        let archive_download_url_policy = url_policy_for_base_url(&dl_base, ARCHIVE_ALLOWED_HOSTS);
        Self {
            client,
            minerva_base_url: minerva_base,
            minerva_url_policy,
            archive_identifier: archive_identifier.into(),
            archive_metadata_base_url: meta_base,
            archive_download_base_url: dl_base,
            archive_metadata_url_policy,
            archive_download_url_policy,
            timeout: Duration::from_secs(30),
            catalog_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Return all console shortnames that have configured BIOS sources, sorted alphabetically.
    pub fn supported_consoles() -> Vec<&'static str> {
        let mut set: BTreeSet<&'static str> = BTreeSet::new();
        for (k, _) in MINERVA_BIOS_PATHS {
            set.insert(*k);
        }
        for (k, _) in LIBRETRO_FILE_MAP {
            set.insert(*k);
        }
        set.into_iter().collect()
    }

    fn archive_url(&self, filename: &str) -> String {
        format!(
            "{}{}/{}",
            self.archive_download_base_url,
            quote_path_segment(&self.archive_identifier),
            quote_archive_filename(filename)
        )
    }

    fn is_minerva_info_url(url: &str) -> bool {
        url::Url::parse(url)
            .ok()
            .is_some_and(|parsed| parsed.path().trim_end_matches('/') == "/rom")
    }

    async fn minerva_files(&self, console: &str) -> SourceResult<Vec<BiosFile>> {
        let Some(path) = minerva_bios_path(console) else {
            return Ok(Vec::new());
        };
        let source = MinervaHttpSource::with_client_and_base_url(
            bios_console_entry(console, path),
            self.client.clone(),
            &self.minerva_base_url,
        )
        .with_timeout(self.timeout);

        let catalog_files = match source.list_catalog_files(None, true).await {
            Ok(files) => files,
            Err(err) if err.cancelled => return Err(err),
            Err(_) => return Ok(Vec::new()),
        };

        Ok(catalog_files
            .into_iter()
            .map(|file| BiosFile {
                console: console.to_string(),
                filename: file.filename,
                url: file.url,
                size: file.size,
                source: "minerva_http".to_string(),
            })
            .collect())
    }

    async fn archive_files(&self, console: &str) -> SourceResult<Vec<BiosFile>> {
        let wanted: HashSet<String> = libretro_files_for(console)
            .iter()
            .map(|name| name.to_lowercase())
            .collect();
        if wanted.is_empty() {
            return Ok(Vec::new());
        }

        let stop = active_stop_token();
        if stop.as_ref().is_some_and(|t| t.is_cancelled()) {
            return Err(SourceError::cancelled_default());
        }

        let metadata_url = format!(
            "{}{}",
            self.archive_metadata_base_url,
            quote_path_segment(&self.archive_identifier)
        );
        let mut opts =
            RequestOptions::metadata("archive_org", self.archive_metadata_url_policy.clone())
                .require_html(false)
                .max_body_bytes(Some(MAX_METADATA_BYTES * 8));
        opts.detect_cloudflare = false;
        opts.cancel = stop;

        let resp = match self.client.send(Method::GET, &metadata_url, opts).await {
            Ok(resp) => resp,
            Err(err) if !err.retryable && err.message.ends_with("HTTP 404") => {
                return Ok(Vec::new());
            }
            Err(err) => return Err(err),
        };

        let payload: serde_json::Value = serde_json::from_slice(&resp.body)
            .map_err(|_| SourceError::permanent("libretro BIOS metadata returned invalid JSON"))?;
        let Some(raw_files) = payload.get("files").and_then(serde_json::Value::as_array) else {
            return Ok(Vec::new());
        };

        let mut files = Vec::new();
        for raw in raw_files {
            let Some(obj) = raw.as_object() else {
                continue;
            };
            let Some(name) = obj.get("name").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let basename = name.rsplit('/').next().unwrap_or(name);
            if !wanted.contains(&basename.to_lowercase()) {
                continue;
            }
            files.push(BiosFile {
                console: console.to_string(),
                filename: basename.to_string(),
                url: self.archive_url(name),
                size: coerce_json_size(obj.get("size")),
                source: "archive_org".to_string(),
            });
        }
        Ok(files)
    }

    /// List available BIOS files for `console` (Minerva primary, Archive.org fallback).
    pub async fn list_files(&self, console: &str) -> SourceResult<BiosCatalog> {
        let key = console.to_lowercase();
        if !Self::supported_consoles().contains(&key.as_str()) {
            return Err(SourceError::unavailable(format!(
                "no BIOS source configured for console: {console}"
            )));
        }

        {
            let guard = self.catalog_cache.lock().await;
            if let Some(cached) = guard.get(&key) {
                return Ok(cached.clone());
            }
        }

        let mut files = self.minerva_files(&key).await?;
        let minerva_files_are_direct = !files.is_empty()
            && !files
                .iter()
                .any(|file| Self::is_minerva_info_url(&file.url));
        if !minerva_files_are_direct {
            let archive = self.archive_files(&key).await?;
            if !archive.is_empty() {
                files = archive;
            }
        }
        files.sort_by(|a, b| {
            (a.size.is_none(), a.size.unwrap_or(0), a.filename.as_str()).cmp(&(
                b.size.is_none(),
                b.size.unwrap_or(0),
                b.filename.as_str(),
            ))
        });

        let catalog = BiosCatalog {
            console: key.clone(),
            files,
        };
        let mut guard = self.catalog_cache.lock().await;
        guard.insert(key, catalog.clone());
        Ok(catalog)
    }

    fn policy_for_source(&self, source: &str) -> &UrlPolicy {
        if source == "minerva_http" {
            &self.minerva_url_policy
        } else {
            &self.archive_download_url_policy
        }
    }

    /// Safely download a single `BiosFile` into `dest_dir`.
    pub async fn download_file(
        &self,
        file: &BiosFile,
        dest_dir: &Path,
        progress: Option<ProgressCallback>,
    ) -> SourceResult<PathBuf> {
        let stop = active_stop_token();
        if stop.as_ref().is_some_and(|t| t.is_cancelled()) {
            return Err(SourceError::cancelled_default());
        }

        if let Ok(meta) = tokio::fs::symlink_metadata(dest_dir).await
            && (meta.file_type().is_symlink() || !meta.is_dir())
        {
            return Err(SourceError::permanent(
                "BIOS destination directory is not a regular directory",
            ));
        }
        tokio::fs::create_dir_all(dest_dir)
            .await
            .map_err(|_| SourceError::unavailable("failed to create BIOS destination directory"))?;

        let final_path = safe_dest_path(dest_dir, &file.filename, &file.source)?;
        if let Ok(meta) = tokio::fs::symlink_metadata(&final_path).await {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(SourceError::permanent(format!(
                    "{} refusing non-regular BIOS destination",
                    file.source
                )));
            }
            return Ok(final_path);
        }

        let active_bus = active_event_bus();
        let active_pause = active_pause_flag();
        let policy = self.policy_for_source(&file.source);

        let mut opts = StreamOptions::new(&file.source)
            .with_client(&self.client)
            .with_expected_size(file.size)
            .with_progress(progress)
            .with_url_policy(policy)
            .with_timeout(self.timeout);
        opts.event_bus = active_bus.as_ref();
        opts.event_game = Some(&file.filename);
        opts.stop_token = stop.as_ref();
        opts.pause_flag = active_pause.as_deref();

        let result = stream_http_download(&file.url, &final_path, opts).await?;
        Ok(result.path)
    }

    /// Download all (or up to `limit`) BIOS files for `console` into `bios_root/<console>`.
    pub async fn download(
        &self,
        console: &str,
        bios_root: &Path,
        limit: Option<usize>,
        progress: Option<ProgressCallback>,
    ) -> SourceResult<Vec<PathBuf>> {
        let catalog = self.list_files(console).await?;
        let target_dir = bios_root.join(&catalog.console);

        let abs_root = std::path::absolute(bios_root).unwrap_or_else(|_| bios_root.to_path_buf());
        let abs_target = std::path::absolute(&target_dir).unwrap_or_else(|_| target_dir.clone());
        if !abs_target.starts_with(&abs_root) {
            return Err(SourceError::permanent(
                "BIOS destination escapes configured root",
            ));
        }

        let mut files = catalog.files;
        if let Some(lim) = limit
            && lim > 0
            && files.len() > lim
        {
            files.truncate(lim);
        }

        let mut paths = Vec::with_capacity(files.len());
        for bios_file in &files {
            let path = self
                .download_file(bios_file, &target_dir, progress.clone())
                .await?;
            paths.push(path);
        }
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HostRateLimiter;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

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

    #[test]
    fn supported_consoles_contains_expected_systems() {
        let supported = BiosSource::supported_consoles();
        assert!(supported.contains(&"psx"));
        assert!(supported.contains(&"dreamcast"));
        assert!(supported.contains(&"pcenginecd"));
        assert!(supported.contains(&"gc"));
    }

    #[tokio::test]
    async fn lists_from_minerva_and_downloads_bios_file() {
        let index_html = r#"<html><body>
            <div><a href="dc_boot.bin">dc_boot.bin</a><span>2048 B</span></div>
            <div><a href="dc_flash.bin">dc_flash.bin</a><span>1024 B</span></div>
        </body></html>"#;

        let mut routes = HashMap::new();
        routes.insert(
            "/browse/Redump/Sega%20-%20Dreamcast%20-%20BIOS%20Images/".into(),
            (200, "text/html".into(), index_html.as_bytes().to_vec()),
        );
        routes.insert(
            "/browse/Redump/Sega%20-%20Dreamcast%20-%20BIOS%20Images/dc_flash.bin".into(),
            (200, "application/octet-stream".into(), vec![0xAA; 1024]),
        );

        let origin = spawn_mock_server(routes).await;
        let bios = BiosSource::with_client_and_urls(
            fast_client(),
            format!("{origin}/browse/"),
            DEFAULT_LIBRETRO_IDENTIFIER,
            format!("{origin}/metadata/"),
            format!("{origin}/download/"),
        );

        let catalog = bios.list_files("dreamcast").await.unwrap();
        assert_eq!(catalog.console, "dreamcast");
        assert_eq!(catalog.files.len(), 2);
        // Sorted by size ascending
        assert_eq!(catalog.files[0].filename, "dc_flash.bin");
        assert_eq!(catalog.files[0].source, "minerva_http");

        let tmp = tempfile::tempdir().unwrap();
        let saved = bios
            .download_file(&catalog.files[0], tmp.path(), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), vec![0xAA; 1024]);
    }

    #[tokio::test]
    async fn falls_back_to_archive_org_when_minerva_unavailable() {
        let meta_json = serde_json::json!({
            "files": [
                {"name": "system/scph5501.bin", "size": "13"},
                {"name": "system/unrelated.bin", "size": "100"}
            ]
        });

        let mut routes = HashMap::new();
        routes.insert(
            format!("/metadata/{DEFAULT_LIBRETRO_IDENTIFIER}"),
            (
                200,
                "application/json".into(),
                serde_json::to_vec(&meta_json).unwrap(),
            ),
        );
        routes.insert(
            format!("/download/{DEFAULT_LIBRETRO_IDENTIFIER}/system/scph5501.bin"),
            (
                200,
                "application/octet-stream".into(),
                b"psx-bios-data".to_vec(),
            ),
        );

        let origin = spawn_mock_server(routes).await;
        let bios = BiosSource::with_client_and_urls(
            fast_client(),
            format!("{origin}/browse/"),
            DEFAULT_LIBRETRO_IDENTIFIER,
            format!("{origin}/metadata/"),
            format!("{origin}/download/"),
        );

        let catalog = bios.list_files("psx").await.unwrap();
        assert_eq!(catalog.files.len(), 1);
        assert_eq!(catalog.files[0].filename, "scph5501.bin");
        assert_eq!(catalog.files[0].source, "archive_org");

        let tmp = tempfile::tempdir().unwrap();
        let downloaded = bios.download("psx", tmp.path(), None, None).await.unwrap();
        assert_eq!(downloaded.len(), 1);
        assert_eq!(std::fs::read(&downloaded[0]).unwrap(), b"psx-bios-data");
    }

    #[tokio::test]
    async fn unsupported_console_returns_error() {
        let bios = BiosSource::with_client(fast_client());
        let err = bios.list_files("nes").await.unwrap_err();
        assert!(err.message.contains("no BIOS source configured"));
    }
}
