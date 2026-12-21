//! romsretro.com source adapter.
//!
//! Direct async Rust port of `retrofetch/sources/romsretro.py`.

use std::path::{Path, PathBuf};

use retrofetch_core::config::ConsoleEntry;

use crate::adapters::romsfun::RomsfunSource;
use crate::http::HttpClient;
use crate::types::{
    BoxFuture, DownloadCandidate, DownloadSource, ProgressCallback, SourceAdapter, SourceResult,
};

pub const DEFAULT_BASE_URL: &str = "https://romsretro.com/roms/";

/// Source adapter for `romsretro.com`, sharing `RomsfunSource`'s catalog and download logic.
#[derive(Debug, Clone)]
pub struct RomsretroSource {
    inner: RomsfunSource,
}

impl RomsretroSource {
    pub fn new(console_entry: ConsoleEntry) -> Self {
        let slug = console_entry
            .romsretro_slug
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| console_entry.romsfun_slug.clone());
        let inner =
            RomsfunSource::new_with_identity(console_entry, "romsretro", slug, DEFAULT_BASE_URL);
        Self { inner }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.inner = self.inner.with_base_url(base_url);
        self
    }

    pub fn with_client(mut self, client: HttpClient) -> Self {
        self.inner = self.inner.with_client(client);
        self
    }

    pub fn slug(&self) -> Option<&str> {
        self.inner.slug()
    }

    pub fn base_url(&self) -> &str {
        self.inner.base_url()
    }
}

impl DownloadSource for RomsretroSource {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn download<'a>(
        &'a self,
        candidate: &'a DownloadCandidate,
        dest_dir: &'a Path,
        progress: Option<ProgressCallback>,
    ) -> BoxFuture<'a, SourceResult<PathBuf>> {
        self.inner.download(candidate, dest_dir, progress)
    }
}

impl SourceAdapter for RomsretroSource {
    fn find_url_for_game<'a>(
        &'a self,
        title: &'a str,
        region_priority: &'a [String],
    ) -> BoxFuture<'a, SourceResult<Option<DownloadCandidate>>> {
        self.inner.find_url_for_game(title, region_priority)
    }

    fn list_popular<'a>(
        &'a self,
        limit: usize,
        region_priority: &'a [String],
    ) -> BoxFuture<'a, SourceResult<Vec<String>>> {
        self.inner.list_popular(limit, region_priority)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn test_console(romsretro_slug: Option<&str>, romsfun_slug: Option<&str>) -> ConsoleEntry {
        ConsoleEntry {
            shortname: "snes".to_string(),
            display_name: "Super Nintendo".to_string(),
            class: "A".to_string(),
            igdb_platform_id: None,
            dat_system: None,
            minerva_path: None,
            minerva_paths: Vec::new(),
            archive_org_identifier: None,
            romsfun_slug: romsfun_slug.map(str::to_string),
            romsretro_slug: romsretro_slug.map(str::to_string),
            coolrom_slug: None,
            vimm_slug: None,
            extensions: vec![".zip".to_string()],
            cd_based: false,
            region_alias_of: None,
            region_filter: None,
            skip_reason: None,
        }
    }

    #[test]
    fn slug_prefers_romsretro_and_falls_back_to_romsfun() {
        let primary = RomsretroSource::new(test_console(Some("super-nintendo"), Some("snes")));
        assert_eq!(primary.name(), "romsretro");
        assert_eq!(primary.base_url(), DEFAULT_BASE_URL);
        assert_eq!(primary.slug(), Some("super-nintendo"));

        let fallback = RomsretroSource::new(test_console(None, Some("snes")));
        assert_eq!(fallback.slug(), Some("snes"));
    }

    #[tokio::test]
    async fn delegates_popular_and_lookup_with_romsretro_identity() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(|path: &str| match path {
            "/roms/snes/" => (
                200u16,
                "text/html",
                br#"<html><body>
                    <a href="/roms/snes/chrono-trigger.html">Chrono Trigger</a>
                </body></html>"#
                    .to_vec(),
            ),
            "/roms/snes/chrono-trigger.html" => (
                200u16,
                "text/html",
                br#"<html><body>
                    <a href="/download/Chrono%20Trigger.zip">Download</a>
                </body></html>"#
                    .to_vec(),
            ),
            _ => (404u16, "text/plain", b"not found".to_vec()),
        });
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
                    let head = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                });
            }
        });

        let source = RomsretroSource::new(test_console(Some("snes"), None))
            .with_base_url(format!("http://127.0.0.1:{}/roms/", addr.port()));

        let popular = source.list_popular(5, &[]).await.unwrap();
        assert_eq!(popular, vec!["Chrono Trigger"]);

        let cand = source
            .find_url_for_game("Chrono Trigger", &[])
            .await
            .unwrap()
            .expect("candidate");
        assert_eq!(cand.source, "romsretro");
        assert_eq!(cand.filename, "Chrono Trigger.zip");

        handle.abort();
    }
}
