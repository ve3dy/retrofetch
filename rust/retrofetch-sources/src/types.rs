//! Core source types, errors, candidates, BIOS metadata, and async adapter traits.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Boxed `Send` future alias used to keep async source traits dyn-compatible.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Progress callback invoked with `(downloaded_bytes, total_bytes)`.
pub type ProgressCallback = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// Result alias for source operations.
pub type SourceResult<T> = Result<T, SourceError>;

/// Error returned when a source cannot fulfill a request (down, rate-limited,
/// Cloudflare-blocked, invalid metadata, or cancelled).
#[derive(Debug, Clone, PartialEq)]
pub struct SourceError {
    pub message: String,
    pub retryable: bool,
    pub retry_after: Option<f64>,
    pub cancelled: bool,
    pub cloudflare_blocked: bool,
}

impl SourceError {
    /// Retryable unavailability error (network hiccup, HTTP 5xx, rate limit).
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
            retry_after: None,
            cancelled: false,
            cloudflare_blocked: false,
        }
    }

    /// Non-retryable error (unsafe URL, unsupported host, invalid payload).
    pub fn permanent(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            retry_after: None,
            cancelled: false,
            cloudflare_blocked: false,
        }
    }

    /// Retryable error with an explicit `Retry-After` delay in seconds.
    pub fn with_retry_after(message: impl Into<String>, retry_after: f64) -> Self {
        Self {
            message: message.into(),
            retryable: true,
            retry_after: Some(retry_after),
            cancelled: false,
            cloudflare_blocked: false,
        }
    }

    /// Cancellation error raised when a shared stop token halts an active transfer.
    pub fn cancelled(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            retry_after: None,
            cancelled: true,
            cloudflare_blocked: false,
        }
    }

    /// Default cancellation error (`"download cancelled"`).
    pub fn cancelled_default() -> Self {
        Self::cancelled("download cancelled")
    }

    /// Non-retryable Cloudflare/bot challenge block error.
    pub fn cloudflare_blocked(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            retry_after: None,
            cancelled: false,
            cloudflare_blocked: true,
        }
    }

    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn retry_after(mut self, retry_after: Option<f64>) -> Self {
        self.retry_after = retry_after;
        self
    }
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SourceError {}

/// Transport mechanism used to acquire a candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    #[default]
    Http,
    Torrent,
}

/// Resolved downloadable candidate returned by a source adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadCandidate {
    pub url: String,
    pub filename: String,
    pub source: String,
    pub expected_size: Option<u64>,
    pub expected_sha1: Option<String>,
    pub expected_crc32: Option<String>,
    #[serde(default)]
    pub extra: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub transport: Transport,
}

impl DownloadCandidate {
    pub fn new(
        url: impl Into<String>,
        filename: impl Into<String>,
        source: impl Into<String>,
    ) -> Self {
        Self {
            url: url.into(),
            filename: filename.into(),
            source: source.into(),
            expected_size: None,
            expected_sha1: None,
            expected_crc32: None,
            extra: BTreeMap::new(),
            transport: Transport::Http,
        }
    }
}

/// A single firmware/BIOS file offered for a console.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BiosFile {
    pub console: String,
    pub filename: String,
    pub url: String,
    pub size: Option<u64>,
    pub source: String,
}

/// Collection of BIOS files available for a console.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BiosCatalog {
    pub console: String,
    pub files: Vec<BiosFile>,
}

/// Minimal download capability implemented by all sources.
pub trait DownloadSource: Send + Sync {
    fn name(&self) -> &str;

    fn download<'a>(
        &'a self,
        candidate: &'a DownloadCandidate,
        dest_dir: &'a Path,
        progress: Option<ProgressCallback>,
    ) -> BoxFuture<'a, SourceResult<PathBuf>>;
}

/// Full source adapter supporting title lookup, popular listing, and downloading.
pub trait SourceAdapter: DownloadSource {
    fn find_url_for_game<'a>(
        &'a self,
        title: &'a str,
        region_priority: &'a [String],
    ) -> BoxFuture<'a, SourceResult<Option<DownloadCandidate>>>;

    fn list_popular<'a>(
        &'a self,
        limit: usize,
        region_priority: &'a [String],
    ) -> BoxFuture<'a, SourceResult<Vec<String>>>;
}
