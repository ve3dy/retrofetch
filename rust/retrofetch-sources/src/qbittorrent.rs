//! Loopback-only qBittorrent 5.2.x Web API client, managed profile preparation,
//! executable discovery, and exclusive process locking.
//!
//! Direct async Rust port of `retrofetch/qbittorrent.py`.

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::hash::{BuildHasher, Hasher};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use percent_encoding::percent_decode_str;
use regex::Regex;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, ORIGIN};
use reqwest::{Method, StatusCode};
use sha2::{Digest, Sha512};
use thiserror::Error;
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;
use url::Url;

use retrofetch_core::config::user_config_dir;
use retrofetch_core::fs_util::atomic_write_text;

use crate::http::ensure_crypto_provider;
use crate::types::SourceError;

pub const QBITTORRENT_PACKAGE_ID: &str = "qBittorrent.qBittorrent";
pub const QBITTORRENT_VERSION: &str = "5.2.3";
pub const QBITTORRENT_PUBLISHER: &str = "The qBittorrent project";
pub const QBITTORRENT_INSTALLER_URL: &str = "https://sourceforge.net/projects/qbittorrent/files/qbittorrent-win32/qbittorrent-5.2.3/qbittorrent_5.2.3_x64_setup.exe/download";
pub const QBITTORRENT_INSTALLER_SHA256: &str =
    "ff508e2f912d59c9eabaf03633ebacfd45c2049f38dcac027b8a7d7ad867ab2f";
pub const QBITTORRENT_DOWNLOAD_URL: &str = "https://www.qbittorrent.org/download";
pub const QBITTORRENT_MACOS_DMG_URL: &str = "https://sourceforge.net/projects/qbittorrent/files/qbittorrent-mac/qbittorrent-5.2.3/qbittorrent-5.2.3.dmg/download";
pub const QBITTORRENT_MACOS_DMG_SHA256: &str =
    "9e37f6c7ff848c7bdd3c10167614c0cb78c00e2ddcc323f1ad3ac6c008a0481f";
pub const QBITTORRENT_MACOS_DMG_LT20_URL: &str = "https://sourceforge.net/projects/qbittorrent/files/qbittorrent-mac/qbittorrent-5.2.3/qbittorrent-5.2.3_lt20.dmg/download";
pub const QBITTORRENT_MACOS_DMG_LT20_SHA256: &str =
    "4dde4f357cf8d7271f7e25140d2986d076126566edf2d2ad441cdd382b2a333d";
pub const QBITTORRENT_LINUX_APPIMAGE_URL: &str = "https://sourceforge.net/projects/qbittorrent/files/qbittorrent-appimage/qbittorrent-5.2.3/qbittorrent-5.2.3_x86_64.AppImage/download";
pub const QBITTORRENT_LINUX_APPIMAGE_SHA256: &str =
    "c1467a713929323aaf253e021449992ac299a6c830a933643b023007d8641ed0";
pub const QBITTORRENT_LINUX_APPIMAGES: &[(&str, &str)] = &[
    (
        "qbittorrent-5.2.3_x86_64.AppImage",
        "c1467a713929323aaf253e021449992ac299a6c830a933643b023007d8641ed0",
    ),
    (
        "qbittorrent-5.2.3_lt20_x86_64.AppImage",
        "71b3a861753674d941e517feff72ed47d1a0e5c01a0a39e9c3d7f7ccc3f80c63",
    ),
];
pub const MIN_WEB_API_VERSION: (u32, u32, u32) = (2, 14, 1);
pub const MAX_METADATA_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_METADATA_FILES: usize = 50_000;
pub const MAX_TORRENT_BYTES: u64 = 100 * 1024 * 1024 * 1024 * 1024;

static API_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^qbt_[A-Za-z0-9]{28}$").expect("valid API_KEY_RE"));
static HASH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[0-9a-fA-F]{40}|[0-9a-fA-F]{64})$").expect("valid HASH_RE"));
static VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^v?(\d+)\.(\d+)(?:\.(\d+))?").expect("valid VERSION_RE"));
static SECRET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:Bearer\s+)?qbt_[A-Za-z0-9]{28}|(authorization\s*[:=]\s*)(?:(?:Basic|Bearer)\s+)?[^\s,;]+",
    )
    .expect("valid SECRET_RE")
});
static WINGET_VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]+(?:\.[0-9]+){1,3}$").expect("valid WINGET_VERSION_RE"));

static ENTROPY_COUNTER: AtomicU64 = AtomicU64::new(1);

const WINDOWS_INVALID_CHARS: &[char] = &['<', '>', ':', '"', '|', '?', '*'];

/// Errors returned by the qBittorrent client, discovery, and managed process helpers.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum QbittorrentError {
    #[error("{0}")]
    Security(String),
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Auth(String),
    #[error("{0}")]
    Version(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Protocol(String),
    #[error("{0}")]
    Busy(String),
    #[error("{0}")]
    InvalidArgument(String),
}

impl QbittorrentError {
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }

    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }
}

impl From<QbittorrentError> for SourceError {
    fn from(err: QbittorrentError) -> Self {
        let retryable = err.is_retryable();
        let message = redact(&err.to_string());
        if retryable {
            SourceError::unavailable(message)
        } else {
            SourceError::permanent(message)
        }
    }
}

pub type QbittorrentResult<T> = Result<T, QbittorrentError>;

/// Remove qBittorrent API keys and authorization values from diagnostics.
pub fn redact(value: &str) -> String {
    SECRET_RE
        .replace_all(value, |caps: &regex::Captures<'_>| {
            if let Some(prefix) = caps.get(1) {
                format!("{}<redacted>", prefix.as_str())
            } else {
                "<redacted>".to_string()
            }
        })
        .into_owned()
}

/// Extract an explicit port from the raw URL authority, even when it equals the scheme default.
fn extract_explicit_port(raw_trimmed: &str, parsed: &Url) -> Option<u16> {
    if let Some(port) = parsed.port() {
        return Some(port);
    }
    let after_scheme = raw_trimmed.split_once("://")?.1;
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, rest)| rest);
    let port_str = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split_once("]:")?.1
    } else {
        host_port.rsplit_once(':')?.1
    };
    if port_str.is_empty() {
        return None;
    }
    port_str.parse::<u16>().ok()
}

/// Return a normalized local Web API URL (`http(s)://host:port`) or fail closed.
pub fn validate_loopback_url(value: &str) -> QbittorrentResult<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b < 32) {
        return Err(QbittorrentError::Security(
            "qBittorrent URL must use http or https".into(),
        ));
    }
    let parsed = Url::parse(trimmed)
        .map_err(|_| QbittorrentError::Security("qBittorrent URL is invalid".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(QbittorrentError::Security(
            "qBittorrent URL must use http or https".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(QbittorrentError::Security(
            "qBittorrent credentials cannot be in the URL".into(),
        ));
    }
    if !matches!(parsed.path(), "" | "/") || parsed.query().is_some() || parsed.fragment().is_some()
    {
        return Err(QbittorrentError::Security(
            "qBittorrent URL must not contain a path, query, or fragment".into(),
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| QbittorrentError::Security("qBittorrent URL is missing a host".into()))?;
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if !unbracketed.eq_ignore_ascii_case("localhost") {
        let ip: IpAddr = unbracketed.parse().map_err(|_| {
            QbittorrentError::Security(
                "qBittorrent URL must use localhost or a loopback IP literal".into(),
            )
        })?;
        if !ip.is_loopback() {
            return Err(QbittorrentError::Security(
                "qBittorrent URL must be loopback-only".into(),
            ));
        }
    }
    let port = extract_explicit_port(trimmed, &parsed).ok_or_else(|| {
        QbittorrentError::Security("qBittorrent URL must include its local port".into())
    })?;
    let netloc = if unbracketed.contains(':') {
        format!("[{unbracketed}]:{port}")
    } else {
        format!("{unbracketed}:{port}")
    };
    Ok(format!("{}://{netloc}", parsed.scheme()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionInfo {
    pub application: String,
    pub web_api: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentMetadataFile {
    pub index: usize,
    pub path: String,
    pub length: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentMetadata {
    pub torrent_id: Option<String>,
    pub infohash_v1: Option<String>,
    pub infohash_v2: Option<String>,
    pub name: Option<String>,
    pub files: Vec<TorrentMetadataFile>,
    pub total_size: Option<u64>,
    pub pending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddResult {
    pub torrent_ids: Vec<String>,
    pub success_count: u64,
    pub pending_count: u64,
    pub failure_count: u64,
}

pub fn parse_version(value: &str) -> QbittorrentResult<(u32, u32, u32)> {
    let caps = VERSION_RE.captures(value.trim()).ok_or_else(|| {
        QbittorrentError::Version(format!("invalid qBittorrent version: {}", redact(value)))
    })?;
    let major = caps[1]
        .parse::<u32>()
        .map_err(|_| QbittorrentError::Version("invalid qBittorrent major version".into()))?;
    let minor = caps[2]
        .parse::<u32>()
        .map_err(|_| QbittorrentError::Version("invalid qBittorrent minor version".into()))?;
    let patch = caps
        .get(3)
        .map(|m| m.as_str().parse::<u32>())
        .transpose()
        .map_err(|_| QbittorrentError::Version("invalid qBittorrent patch version".into()))?
        .unwrap_or(0);
    Ok((major, minor, patch))
}

fn validate_torrent_id(value: &str) -> QbittorrentResult<String> {
    if !HASH_RE.is_match(value) {
        return Err(QbittorrentError::Protocol(
            "qBittorrent returned an invalid torrent id".into(),
        ));
    }
    Ok(value.to_ascii_lowercase())
}

fn join_torrent_ids(values: &[&str]) -> QbittorrentResult<String> {
    if values.is_empty() {
        return Err(QbittorrentError::InvalidArgument(
            "at least one torrent id is required".into(),
        ));
    }
    let mut normalized = Vec::with_capacity(values.len());
    for v in values {
        normalized.push(validate_torrent_id(v)?);
    }
    Ok(normalized.join("|"))
}

fn validate_tag(value: &str) -> QbittorrentResult<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| matches!(c, ',' | '\r' | '\n')) {
        return Err(QbittorrentError::InvalidArgument(
            "qBittorrent tag must be non-empty and contain no comma or newline".into(),
        ));
    }
    Ok(trimmed.to_string())
}

fn metadata_source(value: &str) -> QbittorrentResult<String> {
    let decoded = percent_decode_str(value).decode_utf8_lossy().into_owned();
    if decoded.trim().is_empty() || decoded.chars().any(|c| matches!(c, '\r' | '\n')) {
        return Err(QbittorrentError::InvalidArgument(
            "torrent source must be one non-empty URI or hash".into(),
        ));
    }
    Ok(decoded)
}

fn is_windows_reserved_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    if matches!(upper.as_str(), "AUX" | "CON" | "NUL" | "PRN") {
        return true;
    }
    if let Some(rest) = upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
    {
        return rest.len() == 1 && matches!(rest.as_bytes()[0], b'1'..=b'9');
    }
    false
}

pub fn safe_metadata_path(value: &str) -> QbittorrentResult<String> {
    if value.is_empty() || value.contains('\0') || value.contains('\\') || value.len() > 4096 {
        return Err(QbittorrentError::Protocol(
            "torrent metadata contains an invalid file path".into(),
        ));
    }
    if value.starts_with('/') {
        return Err(QbittorrentError::Protocol(
            "torrent metadata contains an unsafe file path".into(),
        ));
    }
    // Check Windows drive prefix like "C:" or "C:/..."
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(QbittorrentError::Protocol(
            "torrent metadata contains an unsafe file path".into(),
        ));
    }
    let parts: Vec<&str> = value.split('/').collect();
    if parts.len() > 32 {
        return Err(QbittorrentError::Protocol(
            "torrent metadata contains an unsafe file path".into(),
        ));
    }
    for part in &parts {
        if part.is_empty()
            || *part == "."
            || *part == ".."
            || part.len() > 255
            || part.ends_with('.')
            || part.ends_with(' ')
            || part
                .chars()
                .any(|c| WINDOWS_INVALID_CHARS.contains(&c) || (c as u32) < 32)
        {
            return Err(QbittorrentError::Protocol(
                "torrent metadata contains an unsafe file path".into(),
            ));
        }
        let stem = part.split('.').next().unwrap_or(part);
        if is_windows_reserved_name(stem) {
            return Err(QbittorrentError::Protocol(
                "torrent metadata contains an unsafe file path".into(),
            ));
        }
    }
    Ok(parts.join("/"))
}

fn parse_metadata_payload(
    payload: &serde_json::Value,
    pending: bool,
) -> QbittorrentResult<TorrentMetadata> {
    let Some(obj) = payload.as_object() else {
        return Err(QbittorrentError::Protocol(
            "qBittorrent returned invalid torrent metadata".into(),
        ));
    };
    if obj.is_empty() && pending {
        return Ok(TorrentMetadata {
            torrent_id: None,
            infohash_v1: None,
            infohash_v2: None,
            name: None,
            files: Vec::new(),
            total_size: None,
            pending: true,
        });
    }

    let v1 = match obj.get("infohash_v1").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => Some(validate_torrent_id(s)?),
        _ => None,
    };
    let v2 = match obj.get("infohash_v2").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => Some(validate_torrent_id(s)?),
        _ => None,
    };

    let raw_id = obj
        .get("hash")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            obj.get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
        .map(str::to_string)
        .or_else(|| v1.clone())
        .or_else(|| v2.clone())
        .ok_or_else(|| {
            QbittorrentError::Protocol("qBittorrent metadata has no torrent hash".into())
        })?;
    let torrent_id = validate_torrent_id(&raw_id)?;

    let Some(raw_info) = obj.get("info") else {
        if pending {
            return Ok(TorrentMetadata {
                torrent_id: Some(torrent_id),
                infohash_v1: v1,
                infohash_v2: v2,
                name: None,
                files: Vec::new(),
                total_size: None,
                pending: true,
            });
        }
        return Err(QbittorrentError::Protocol(
            "qBittorrent returned incomplete torrent metadata".into(),
        ));
    };
    if raw_info.is_null() {
        if pending {
            return Ok(TorrentMetadata {
                torrent_id: Some(torrent_id),
                infohash_v1: v1,
                infohash_v2: v2,
                name: None,
                files: Vec::new(),
                total_size: None,
                pending: true,
            });
        }
        return Err(QbittorrentError::Protocol(
            "qBittorrent returned incomplete torrent metadata".into(),
        ));
    }

    let Some(info_obj) = raw_info.as_object() else {
        return Err(QbittorrentError::Protocol(
            "qBittorrent returned invalid torrent info".into(),
        ));
    };
    let Some(name) = info_obj.get("name").and_then(|v| v.as_str()) else {
        return Err(QbittorrentError::Protocol(
            "qBittorrent returned invalid torrent info".into(),
        ));
    };
    if name.is_empty() {
        return Err(QbittorrentError::Protocol(
            "qBittorrent returned invalid torrent info".into(),
        ));
    }
    let Some(raw_files) = info_obj.get("files").and_then(|v| v.as_array()) else {
        return Err(QbittorrentError::Protocol(
            "qBittorrent returned invalid torrent info".into(),
        ));
    };
    if raw_files.is_empty() || raw_files.len() > MAX_METADATA_FILES {
        return Err(QbittorrentError::Protocol(
            "qBittorrent returned an unsupported torrent file count".into(),
        ));
    }

    let mut files = Vec::with_capacity(raw_files.len());
    let mut total_size: u64 = 0;
    for (fallback_idx, entry) in raw_files.iter().enumerate() {
        let Some(entry_obj) = entry.as_object() else {
            return Err(QbittorrentError::Protocol(
                "qBittorrent returned an invalid torrent file entry".into(),
            ));
        };
        let index = match entry_obj.get("index") {
            Some(v) => v
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| {
                    QbittorrentError::Protocol("qBittorrent returned an invalid file index".into())
                })?,
            None => fallback_idx,
        };
        let raw_path = entry_obj
            .get("name")
            .or_else(|| entry_obj.get("path"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                QbittorrentError::Protocol("torrent metadata contains an invalid file path".into())
            })?;
        let path = safe_metadata_path(raw_path)?;
        let length = entry_obj
            .get("size")
            .or_else(|| entry_obj.get("length"))
            .and_then(|v| v.as_u64())
            .ok_or_else(|| {
                QbittorrentError::Protocol("qBittorrent returned an invalid file size".into())
            })?;
        total_size = total_size
            .checked_add(length)
            .ok_or_else(|| QbittorrentError::Protocol("torrent total size overflow".into()))?;
        if total_size > MAX_TORRENT_BYTES {
            return Err(QbittorrentError::Protocol(
                "torrent total size exceeds safety limit".into(),
            ));
        }
        files.push(TorrentMetadataFile {
            index,
            path,
            length,
        });
    }

    let reported_total = info_obj
        .get("total_size")
        .or_else(|| info_obj.get("length"))
        .and_then(|v| v.as_u64())
        .unwrap_or(total_size);
    if reported_total > MAX_TORRENT_BYTES {
        return Err(QbittorrentError::Protocol(
            "torrent total size exceeds safety limit".into(),
        ));
    }

    Ok(TorrentMetadata {
        torrent_id: Some(torrent_id),
        infohash_v1: v1,
        infohash_v2: v2,
        name: Some(name.to_string()),
        files,
        total_size: Some(reported_total),
        pending,
    })
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        serializer.append_pair(k, v);
    }
    serializer.finish()
}

/// Async qBittorrent 5.2.x Web API client using Bearer API-key auth over loopback only.
#[derive(Clone)]
pub struct QbittorrentClient {
    base_url: String,
    api_base: String,
    http: reqwest::Client,
}

impl fmt::Debug for QbittorrentClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QbittorrentClient")
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl QbittorrentClient {
    /// Construct a new loopback-only qBittorrent client.
    pub fn new(base_url: &str, api_key: &str) -> QbittorrentResult<Self> {
        Self::with_timeout(base_url, api_key, Duration::from_secs(10))
    }

    /// Construct a new loopback-only qBittorrent client with a custom request timeout.
    pub fn with_timeout(
        base_url: &str,
        api_key: &str,
        timeout: Duration,
    ) -> QbittorrentResult<Self> {
        ensure_crypto_provider();
        let normalized = validate_loopback_url(base_url)?;
        if !API_KEY_RE.is_match(api_key) {
            return Err(QbittorrentError::Auth(
                "qBittorrent API key has an invalid format".into(),
            ));
        }
        let mut headers = HeaderMap::new();
        let auth_val = HeaderValue::from_str(&format!("Bearer {api_key}")).map_err(|_| {
            QbittorrentError::Auth("qBittorrent API key has an invalid format".into())
        })?;
        let origin_val = HeaderValue::from_str(&normalized)
            .map_err(|_| QbittorrentError::Security("qBittorrent URL is invalid".into()))?;
        headers.insert(AUTHORIZATION, auth_val);
        headers.insert(ORIGIN, origin_val);

        let http = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|err| {
                QbittorrentError::Unavailable(format!(
                    "failed to initialize qBittorrent HTTP client: {}",
                    redact(&err.to_string())
                ))
            })?;

        Ok(Self {
            api_base: format!("{normalized}/api/v2/"),
            base_url: normalized,
            http,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn request_bytes(
        &self,
        method: Method,
        endpoint: &str,
        query: Option<&[(&str, String)]>,
        form: Option<&[(&str, &str)]>,
        raw_body: Option<(String, Vec<u8>)>,
        expected: &[u16],
    ) -> QbittorrentResult<(StatusCode, Vec<u8>)> {
        let mut url = format!("{}{}", self.api_base, endpoint);
        if let Some(params) = query
            && !params.is_empty()
        {
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in params {
                ser.append_pair(k, v);
            }
            url.push('?');
            url.push_str(&ser.finish());
        }

        let mut req = self.http.request(method, &url);
        if let Some(pairs) = form {
            let encoded = form_encode(pairs);
            req = req
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(encoded);
        } else if let Some((content_type, body)) = raw_body {
            req = req.header(CONTENT_TYPE, content_type).body(body);
        }

        let response = req.send().await.map_err(|err| {
            if err.is_timeout() {
                QbittorrentError::Unavailable("qBittorrent API timed out".into())
            } else {
                QbittorrentError::Unavailable(format!(
                    "qBittorrent API is unavailable: {}",
                    redact(&err.to_string())
                ))
            }
        })?;

        let status = response.status();
        let bytes = response.bytes().await.map_err(|err| {
            QbittorrentError::Unavailable(format!(
                "qBittorrent API read failed: {}",
                redact(&err.to_string())
            ))
        })?;

        if expected.contains(&status.as_u16()) {
            return Ok((status, bytes.to_vec()));
        }

        let snippet = String::from_utf8_lossy(&bytes[..bytes.len().min(500)]);
        let detail_redacted = redact(&snippet);
        let detail = detail_redacted.trim();
        let detail = if detail.is_empty() {
            "request failed"
        } else {
            detail
        };
        let message = format!("qBittorrent API {}: {detail}", status.as_u16());
        match status.as_u16() {
            401 | 403 => Err(QbittorrentError::Auth(message)),
            404 => Err(QbittorrentError::NotFound(message)),
            s if s >= 500 => Err(QbittorrentError::Unavailable(message)),
            _ => Err(QbittorrentError::Protocol(message)),
        }
    }

    fn parse_json(bytes: &[u8]) -> QbittorrentResult<serde_json::Value> {
        serde_json::from_slice(bytes)
            .map_err(|_| QbittorrentError::Protocol("qBittorrent returned invalid JSON".into()))
    }

    pub async fn versions(&self) -> QbittorrentResult<VersionInfo> {
        let (_, app_bytes) = self
            .request_bytes(Method::GET, "app/version", None, None, None, &[200, 204])
            .await?;
        let (_, api_bytes) = self
            .request_bytes(
                Method::GET,
                "app/webapiVersion",
                None,
                None,
                None,
                &[200, 204],
            )
            .await?;
        let application = String::from_utf8_lossy(&app_bytes).trim().to_string();
        let web_api = String::from_utf8_lossy(&api_bytes).trim().to_string();
        parse_version(&application)?;
        parse_version(&web_api)?;
        Ok(VersionInfo {
            application,
            web_api,
        })
    }

    pub async fn assert_ready(&self) -> QbittorrentResult<VersionInfo> {
        let versions = self.versions().await?;
        let app = parse_version(&versions.application)?;
        let api = parse_version(&versions.web_api)?;
        if (app.0, app.1) != (5, 2) {
            return Err(QbittorrentError::Version(format!(
                "qBittorrent 5.2.x is required; found {}",
                versions.application
            )));
        }
        if api < MIN_WEB_API_VERSION {
            let required = format!(
                "{}.{}.{}",
                MIN_WEB_API_VERSION.0, MIN_WEB_API_VERSION.1, MIN_WEB_API_VERSION.2
            );
            return Err(QbittorrentError::Version(format!(
                "qBittorrent Web API >= {required} is required; found {}",
                versions.web_api
            )));
        }
        Ok(versions)
    }

    pub async fn wait_ready(
        &self,
        timeout: Duration,
        poll_interval: Duration,
        mut child: Option<&mut Child>,
        stop_token: Option<&CancellationToken>,
    ) -> QbittorrentResult<VersionInfo> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(proc) = child.as_deref_mut()
                && matches!(proc.try_wait(), Ok(Some(_)))
            {
                return Err(QbittorrentError::Unavailable(
                    "managed qBittorrent exited before becoming ready".into(),
                ));
            }
            if stop_token.is_some_and(CancellationToken::is_cancelled) {
                return Err(QbittorrentError::Unavailable(
                    "managed qBittorrent startup was cancelled".into(),
                ));
            }
            match self.assert_ready().await {
                Ok(v) => return Ok(v),
                Err(err) if err.is_unavailable() => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(QbittorrentError::Unavailable(
                            "managed qBittorrent did not become ready in time".into(),
                        ));
                    }
                    let delay = poll_interval.min(deadline.saturating_duration_since(now));
                    if let Some(token) = stop_token {
                        tokio::select! {
                            _ = token.cancelled() => {
                                return Err(QbittorrentError::Unavailable(
                                    "managed qBittorrent startup was cancelled".into(),
                                ));
                            }
                            _ = tokio::time::sleep(delay) => {}
                        }
                    } else {
                        tokio::time::sleep(delay).await;
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }

    pub async fn preferences(
        &self,
    ) -> QbittorrentResult<serde_json::Map<String, serde_json::Value>> {
        let (_, bytes) = self
            .request_bytes(
                Method::GET,
                "app/preferences",
                None,
                None,
                None,
                &[200, 204],
            )
            .await?;
        match Self::parse_json(&bytes)? {
            serde_json::Value::Object(map) => Ok(map),
            _ => Err(QbittorrentError::Protocol(
                "qBittorrent returned invalid preferences".into(),
            )),
        }
    }

    /// Return the managed qB process identity exposed by Web API 2.15.1+.
    pub async fn process_launch_time(&self) -> QbittorrentResult<i64> {
        let (_, bytes) = self
            .request_bytes(
                Method::GET,
                "app/processInfo",
                None,
                None,
                None,
                &[200, 204],
            )
            .await?;
        let payload = Self::parse_json(&bytes)?;
        let launch_time = payload
            .as_object()
            .and_then(|obj| obj.get("launch_time"))
            .and_then(|v| v.as_i64())
            .filter(|&t| t > 0)
            .ok_or_else(|| {
                QbittorrentError::Protocol("qBittorrent returned invalid process identity".into())
            })?;
        Ok(launch_time)
    }

    pub async fn fetch_metadata(&self, source: &str) -> QbittorrentResult<TorrentMetadata> {
        let src = metadata_source(source)?;
        let (status, bytes) = self
            .request_bytes(
                Method::POST,
                "torrents/fetchMetadata",
                None,
                Some(&[("source", src.as_str())]),
                None,
                &[200, 202],
            )
            .await?;
        let payload = Self::parse_json(&bytes)?;
        parse_metadata_payload(&payload, status == StatusCode::ACCEPTED)
    }

    pub async fn parse_metadata(
        &self,
        content: &[u8],
        filename: &str,
    ) -> QbittorrentResult<TorrentMetadata> {
        if content.is_empty() || content.len() > MAX_METADATA_BYTES {
            return Err(QbittorrentError::InvalidArgument(
                "torrent metadata must be between 1 byte and 32 MiB".into(),
            ));
        }
        let safe_name = Path::new(filename)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if safe_name != filename || !safe_name.to_ascii_lowercase().ends_with(".torrent") {
            return Err(QbittorrentError::InvalidArgument(
                "torrent metadata filename must be a simple .torrent name".into(),
            ));
        }

        let boundary = format!("----retrofetch-{}", random_hex(12));
        let mut body = Vec::with_capacity(content.len() + 256);
        let header = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\nContent-Type: application/x-bittorrent\r\n\r\n"
        );
        body.extend_from_slice(header.as_bytes());
        body.extend_from_slice(content);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let content_type = format!("multipart/form-data; boundary={boundary}");

        let (_, bytes) = self
            .request_bytes(
                Method::POST,
                "torrents/parseMetadata",
                None,
                None,
                Some((content_type, body)),
                &[200, 204],
            )
            .await?;
        let payload = Self::parse_json(&bytes)?;
        let Some(arr) = payload.as_array() else {
            return Err(QbittorrentError::Protocol(
                "qBittorrent returned invalid parsed metadata".into(),
            ));
        };
        if arr.len() != 1 {
            return Err(QbittorrentError::Protocol(
                "qBittorrent returned invalid parsed metadata".into(),
            ));
        }
        parse_metadata_payload(&arr[0], false)
    }

    pub async fn add(
        &self,
        source: &str,
        file_priorities: &[u8],
        save_path: &Path,
        tag: &str,
        stopped: bool,
    ) -> QbittorrentResult<AddResult> {
        if file_priorities.is_empty() || file_priorities.iter().any(|p| !matches!(p, 0 | 1 | 6 | 7))
        {
            return Err(QbittorrentError::InvalidArgument(
                "file priorities must use qBittorrent values 0, 1, 6, or 7".into(),
            ));
        }
        if !save_path.is_absolute() {
            return Err(QbittorrentError::InvalidArgument(
                "qBittorrent save path must be absolute".into(),
            ));
        }
        let urls = metadata_source(source)?;
        let prio_str = file_priorities
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let save_str = save_path.to_string_lossy().into_owned();
        let tag_str = validate_tag(tag)?;
        let stopped_str = if stopped { "true" } else { "false" };

        let (_, bytes) = self
            .request_bytes(
                Method::POST,
                "torrents/add",
                None,
                Some(&[
                    ("urls", urls.as_str()),
                    ("filePriorities", prio_str.as_str()),
                    ("savepath", save_str.as_str()),
                    ("tags", tag_str.as_str()),
                    ("stopped", stopped_str),
                    ("autoTMM", "false"),
                    ("ratioLimit", "0"),
                    ("seedingTimeLimit", "0"),
                    ("inactiveSeedingTimeLimit", "0"),
                    ("shareLimitAction", "Stop"),
                ]),
                None,
                &[200, 202],
            )
            .await?;

        let payload = Self::parse_json(&bytes)?;
        let Some(obj) = payload.as_object() else {
            return Err(QbittorrentError::Protocol(
                "qBittorrent returned an invalid add result".into(),
            ));
        };
        let Some(ids_val) = obj.get("added_torrent_ids").and_then(|v| v.as_array()) else {
            return Err(QbittorrentError::Protocol(
                "qBittorrent returned an invalid add result".into(),
            ));
        };
        let success_count = obj
            .get("success_count")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| {
                QbittorrentError::Protocol("qBittorrent returned an invalid add result".into())
            })?;
        let pending_count = obj
            .get("pending_count")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| {
                QbittorrentError::Protocol("qBittorrent returned an invalid add result".into())
            })?;
        let failure_count = obj
            .get("failure_count")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| {
                QbittorrentError::Protocol("qBittorrent returned an invalid add result".into())
            })?;

        let mut torrent_ids = Vec::with_capacity(ids_val.len());
        for item in ids_val {
            let s = item.as_str().ok_or_else(|| {
                QbittorrentError::Protocol("qBittorrent returned an invalid torrent id".into())
            })?;
            torrent_ids.push(validate_torrent_id(s)?);
        }

        Ok(AddResult {
            torrent_ids,
            success_count,
            pending_count,
            failure_count,
        })
    }

    pub async fn info(
        &self,
        torrent_id: Option<&str>,
        tag: Option<&str>,
    ) -> QbittorrentResult<Vec<serde_json::Map<String, serde_json::Value>>> {
        let mut params: Vec<(&str, String)> = Vec::new();
        if let Some(id) = torrent_id {
            params.push(("hashes", validate_torrent_id(id)?));
        }
        if let Some(t) = tag {
            params.push(("tag", validate_tag(t)?));
        }
        let (_, bytes) = self
            .request_bytes(
                Method::GET,
                "torrents/info",
                Some(&params),
                None,
                None,
                &[200, 204],
            )
            .await?;
        let payload = Self::parse_json(&bytes)?;
        let Some(arr) = payload.as_array() else {
            return Err(QbittorrentError::Protocol(
                "qBittorrent returned an invalid torrent list".into(),
            ));
        };
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(obj) = item.as_object() else {
                return Err(QbittorrentError::Protocol(
                    "qBittorrent returned an invalid torrent list".into(),
                ));
            };
            out.push(obj.clone());
        }
        Ok(out)
    }

    pub async fn files(
        &self,
        torrent_id: &str,
        indexes: Option<&[usize]>,
    ) -> QbittorrentResult<Vec<serde_json::Map<String, serde_json::Value>>> {
        let mut params = vec![("hash", validate_torrent_id(torrent_id)?)];
        if let Some(idxs) = indexes {
            if idxs.is_empty() {
                return Err(QbittorrentError::InvalidArgument(
                    "qBittorrent file indexes must be non-empty".into(),
                ));
            }
            let joined = idxs
                .iter()
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join("|");
            params.push(("indexes", joined));
        }
        let (_, bytes) = self
            .request_bytes(
                Method::GET,
                "torrents/files",
                Some(&params),
                None,
                None,
                &[200, 204],
            )
            .await?;
        let payload = Self::parse_json(&bytes)?;
        let Some(arr) = payload.as_array() else {
            return Err(QbittorrentError::Protocol(
                "qBittorrent returned an invalid file list".into(),
            ));
        };
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(obj) = item.as_object() else {
                return Err(QbittorrentError::Protocol(
                    "qBittorrent returned an invalid file list".into(),
                ));
            };
            out.push(obj.clone());
        }
        Ok(out)
    }

    pub async fn set_file_priority(
        &self,
        torrent_id: &str,
        indexes: &[usize],
        priority: u8,
    ) -> QbittorrentResult<()> {
        if indexes.is_empty() {
            return Err(QbittorrentError::InvalidArgument(
                "qBittorrent file indexes must be non-empty".into(),
            ));
        }
        if !matches!(priority, 0 | 1 | 6 | 7) {
            return Err(QbittorrentError::InvalidArgument(
                "invalid qBittorrent file priority".into(),
            ));
        }
        let hash = validate_torrent_id(torrent_id)?;
        let ids = indexes
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("|");
        let prio = priority.to_string();
        self.request_bytes(
            Method::POST,
            "torrents/filePrio",
            None,
            Some(&[
                ("hash", hash.as_str()),
                ("id", ids.as_str()),
                ("priority", prio.as_str()),
            ]),
            None,
            &[200, 204],
        )
        .await?;
        Ok(())
    }

    pub async fn start(&self, torrent_ids: &[&str]) -> QbittorrentResult<()> {
        let hashes = join_torrent_ids(torrent_ids)?;
        self.request_bytes(
            Method::POST,
            "torrents/start",
            None,
            Some(&[("hashes", hashes.as_str())]),
            None,
            &[200, 204],
        )
        .await?;
        Ok(())
    }

    pub async fn stop(&self, torrent_ids: &[&str]) -> QbittorrentResult<()> {
        let hashes = join_torrent_ids(torrent_ids)?;
        self.request_bytes(
            Method::POST,
            "torrents/stop",
            None,
            Some(&[("hashes", hashes.as_str())]),
            None,
            &[200, 204],
        )
        .await?;
        Ok(())
    }

    pub async fn set_share_limits(
        &self,
        torrent_ids: &[&str],
        ratio_limit: f64,
        seeding_time_limit: u64,
        inactive_seeding_time_limit: u64,
    ) -> QbittorrentResult<()> {
        if ratio_limit < 0.0 || !ratio_limit.is_finite() {
            return Err(QbittorrentError::InvalidArgument(
                "Retrofetch share limits cannot allow unbounded seeding".into(),
            ));
        }
        let hashes = join_torrent_ids(torrent_ids)?;
        let ratio = ratio_limit.to_string();
        let seeding = seeding_time_limit.to_string();
        let inactive = inactive_seeding_time_limit.to_string();
        self.request_bytes(
            Method::POST,
            "torrents/setShareLimits",
            None,
            Some(&[
                ("hashes", hashes.as_str()),
                ("ratioLimit", ratio.as_str()),
                ("seedingTimeLimit", seeding.as_str()),
                ("inactiveSeedingTimeLimit", inactive.as_str()),
                ("shareLimitAction", "Stop"),
            ]),
            None,
            &[200, 204],
        )
        .await?;
        Ok(())
    }

    /// Detach torrent job(s) from qBittorrent without ever deleting files on disk.
    pub async fn delete(&self, torrent_ids: &[&str]) -> QbittorrentResult<()> {
        let hashes = join_torrent_ids(torrent_ids)?;
        self.request_bytes(
            Method::POST,
            "torrents/delete",
            None,
            Some(&[("hashes", hashes.as_str()), ("deleteFiles", "false")]),
            None,
            &[200, 204],
        )
        .await?;
        Ok(())
    }

    pub async fn shutdown(&self) -> QbittorrentResult<()> {
        self.request_bytes(Method::POST, "app/shutdown", None, None, None, &[200, 204])
            .await?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedPaths {
    pub root: PathBuf,
    pub profile: PathBuf,
    pub config: PathBuf,
    pub lock: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsExecutableIdentity {
    pub product_name: String,
    pub original_filename: String,
    pub company_name: String,
    pub product_version: String,
    pub signature_status: String,
}

pub fn managed_paths(app_dir: Option<&Path>) -> QbittorrentResult<ManagedPaths> {
    let base = match app_dir {
        Some(dir) => dir.to_path_buf(),
        None => user_config_dir(),
    };
    managed_paths_for_platform(&base, cfg!(windows))
}

fn managed_paths_for_platform(base: &Path, is_windows: bool) -> QbittorrentResult<ManagedPaths> {
    if !base.is_absolute() {
        return Err(QbittorrentError::Security(
            "Retrofetch app data path must be absolute".into(),
        ));
    }
    let root = base.join("qbittorrent");
    let profile = root.join("profile");
    let config_name = if is_windows {
        "qBittorrent.ini"
    } else {
        "qBittorrent.conf"
    };
    let config = profile
        .join("qBittorrent_retrofetch")
        .join("config")
        .join(config_name);
    let lock = root.join("managed.lock");
    Ok(ManagedPaths {
        root,
        profile,
        config,
        lock,
    })
}

fn fill_random_bytes(dest: &mut [u8]) {
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = File::open("/dev/urandom")
            && f.read_exact(dest).is_ok()
        {
            return;
        }
    }
    let mut offset = 0;
    while offset < dest.len() {
        let mut hasher = Sha512::new();
        let c = ENTROPY_COUNTER.fetch_add(1, Ordering::Relaxed);
        hasher.update(c.to_le_bytes());
        hasher.update(std::process::id().to_le_bytes());
        if let Ok(dur) = SystemTime::now().duration_since(UNIX_EPOCH) {
            hasher.update(dur.as_nanos().to_le_bytes());
        }
        for _ in 0..4 {
            let s = RandomState::new();
            let mut h = s.build_hasher();
            h.write_u64(c);
            hasher.update(h.finish().to_le_bytes());
        }
        let digest = hasher.finalize();
        let take = (dest.len() - offset).min(digest.len());
        dest[offset..offset + take].copy_from_slice(&digest[..take]);
        offset += take;
    }
}

pub(crate) fn random_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    fill_random_bytes(&mut buf);
    hex::encode(buf)
}

/// Generate a cryptographically random qBittorrent WebUI API key (`qbt_` + 28 alphanumeric chars).
pub fn generate_api_key() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut out = String::with_capacity(32);
    out.push_str("qbt_");
    let mut buf = [0u8; 64];
    while out.len() < 32 {
        fill_random_bytes(&mut buf);
        for &b in &buf {
            // Rejection sampling to avoid modulo bias (62 * 4 = 248).
            if b < 248 {
                out.push(ALPHABET[(b % 62) as usize] as char);
                if out.len() == 32 {
                    break;
                }
            }
        }
    }
    out
}

fn base64_encode(input: &[u8], url_safe: bool) -> String {
    const STD: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const URL: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let table = if url_safe { URL } else { STD };
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(table[((n >> 18) & 0x3f) as usize] as char);
        out.push(table[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(table[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(table[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn hmac_sha512(key: &[u8], data: &[u8]) -> [u8; 64] {
    const BLOCK_SIZE: usize = 128;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha512::digest(key);
        key_block[..64].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha512::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha512::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out = outer.finalize();
    let mut arr = [0u8; 64];
    arr.copy_from_slice(&out);
    arr
}

/// PBKDF2-HMAC-SHA512 producing a single 64-byte block (matching qBittorrent's WebUI format).
fn pbkdf2_hmac_sha512_64(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 64] {
    let mut salt_block = Vec::with_capacity(salt.len() + 4);
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&1u32.to_be_bytes());

    let mut u = hmac_sha512(password, &salt_block);
    let mut result = u;
    for _ in 1..iterations {
        u = hmac_sha512(password, &u);
        for i in 0..64 {
            result[i] ^= u[i];
        }
    }
    result
}

fn webui_basic_credentials() -> (String, String) {
    let mut material = [0u8; 56];
    fill_random_bytes(&mut material);
    let username = format!("retrofetch_{}", hex::encode(&material[..8]));
    let password = base64_encode(&material[8..40], true);
    let salt = &material[40..56];
    let digest = pbkdf2_hmac_sha512_64(password.as_bytes(), salt, 100_000);
    let secret = format!(
        "{}:{}",
        base64_encode(salt, false),
        base64_encode(&digest, false)
    );
    (username, format!("\"@ByteArray({secret})\""))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn validate_managed_paths(paths: &ManagedPaths) -> QbittorrentResult<()> {
    for p in [&paths.root, &paths.profile, &paths.config, &paths.lock] {
        if !p.is_absolute() {
            return Err(QbittorrentError::Security(
                "managed qBittorrent paths must be absolute".into(),
            ));
        }
    }
    let root = fs::canonicalize(&paths.root).unwrap_or_else(|_| normalize_lexical(&paths.root));
    for p in [&paths.profile, &paths.config, &paths.lock] {
        let resolved = fs::canonicalize(p).unwrap_or_else(|_| normalize_lexical(p));
        if !resolved.starts_with(&root) {
            return Err(QbittorrentError::Security(
                "managed qBittorrent paths must remain app-private".into(),
            ));
        }
    }
    Ok(())
}

/// Write a hardened loopback-only qBittorrent profile config file (mode 0o600 on Unix).
pub fn prepare_managed_profile(
    paths: &ManagedPaths,
    api_key: &str,
    port: u16,
) -> QbittorrentResult<()> {
    validate_managed_paths(paths)?;
    if !API_KEY_RE.is_match(api_key) {
        return Err(QbittorrentError::Auth(
            "qBittorrent API key has an invalid format".into(),
        ));
    }
    if port == 0 {
        return Err(QbittorrentError::InvalidArgument(
            "qBittorrent Web API port must be between 1 and 65535".into(),
        ));
    }
    if let Some(parent) = paths.config.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            QbittorrentError::Unavailable(format!("failed to create qBittorrent config dir: {err}"))
        })?;
    }
    let (username, password_hash) = webui_basic_credentials();
    let content = format!(
        "[BitTorrent]\n\
         Session\\PortForwardingEnabled=false\n\
         Session\\ShareLimitAction=Stop\n\n\
         [Network]\n\
         PortForwardingEnabled=false\n\n\
         [GUI]\n\
         StartUpWindowState=Minimized\n\n\
         [Preferences]\n\
         Advanced\\updateCheck=false\n\
         General\\NoSplashScreen=true\n\
         General\\SystrayEnabled=false\n\
         WebUI\\APIKey={api_key}\n\
         WebUI\\Address=127.0.0.1\n\
         WebUI\\AuthSubnetWhitelistEnabled=false\n\
         WebUI\\ClickjackingProtection=true\n\
         WebUI\\CSRFProtection=true\n\
         WebUI\\Enabled=true\n\
         WebUI\\HostHeaderValidation=true\n\
         WebUI\\HTTPS\\Enabled=false\n\
         WebUI\\LocalHostAuth=true\n\
         WebUI\\Password_PBKDF2={password_hash}\n\
         WebUI\\Port={port}\n\
         WebUI\\ServerDomains=127.0.0.1;localhost\n\
         WebUI\\Username={username}\n\
         WebUI\\UseUPnP=false\n"
    );
    atomic_write_text(&paths.config, &content, true).map_err(|err| {
        QbittorrentError::Unavailable(format!("failed to write qBittorrent config: {err}"))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&paths.config, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Non-blocking exclusive OS file lock protecting the managed qBittorrent runtime.
#[derive(Debug)]
pub struct ExclusiveFileLock {
    path: PathBuf,
    file: Option<File>,
}

impl ExclusiveFileLock {
    pub fn new(path: PathBuf) -> Self {
        Self { path, file: None }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn acquire(&mut self) -> QbittorrentResult<()> {
        if self.file.is_some() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                QbittorrentError::Unavailable(format!("failed to create lock directory: {err}"))
            })?;
        }
        let mut handle = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&self.path)
            .map_err(|err| {
                QbittorrentError::Unavailable(format!("failed to open lock file: {err}"))
            })?;
        if handle.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
            let _ = handle.write_all(&[0]);
            let _ = handle.flush();
        }
        match handle.try_lock() {
            Ok(()) => {
                self.file = Some(handle);
                Ok(())
            }
            Err(TryLockError::WouldBlock) => Err(QbittorrentError::Busy(
                "torrent engine is busy in another Retrofetch".into(),
            )),
            Err(TryLockError::Error(err)) => Err(QbittorrentError::Busy(format!(
                "torrent engine is busy in another Retrofetch: {err}"
            ))),
        }
    }

    pub fn release(&mut self) {
        if let Some(handle) = self.file.take() {
            let _ = handle.unlock();
        }
    }
}

impl Drop for ExclusiveFileLock {
    fn drop(&mut self) {
        self.release();
    }
}

pub fn validate_windows_executable_identity(
    identity: &WindowsExecutableIdentity,
) -> QbittorrentResult<()> {
    let version = identity
        .product_version
        .trim()
        .strip_prefix('v')
        .unwrap_or(identity.product_version.trim());
    let sig = identity.signature_status.trim().to_ascii_lowercase();
    if !identity
        .product_name
        .trim()
        .eq_ignore_ascii_case("qbittorrent")
        || !identity
            .original_filename
            .trim()
            .eq_ignore_ascii_case("qbittorrent.exe")
        || !identity
            .company_name
            .trim()
            .eq_ignore_ascii_case(QBITTORRENT_PUBLISHER)
        || version != QBITTORRENT_VERSION
        || !matches!(sig.as_str(), "valid" | "notsigned")
    {
        return Err(QbittorrentError::Security(format!(
            "qBittorrent executable must be the pinned {QBITTORRENT_VERSION} release"
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn windows_executable_identity(path: &Path) -> QbittorrentResult<WindowsExecutableIdentity> {
    let system_root = std::env::var("SystemRoot").map_err(|_| {
        QbittorrentError::Security("Windows system directory is unavailable".into())
    })?;
    let ps = PathBuf::from(system_root)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    if !ps.is_file() {
        return Err(QbittorrentError::Security(
            "Windows PowerShell is unavailable".into(),
        ));
    }
    let script = "$item=Get-Item -LiteralPath $env:RETROFETCH_QB_IDENTITY_PATH;\
        $sig=Get-AuthenticodeSignature -LiteralPath $item.FullName;\
        [pscustomobject]@{\
        product_name=[string]$item.VersionInfo.ProductName;\
        original_filename=[string]$item.VersionInfo.OriginalFilename;\
        company_name=[string]$item.VersionInfo.CompanyName;\
        product_version=[string]$item.VersionInfo.ProductVersion;\
        signature_status=[string]$sig.Status\
        }|ConvertTo-Json -Compress";
    let output = std::process::Command::new(&ps)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ])
        .env("RETROFETCH_QB_IDENTITY_PATH", path)
        .output()
        .map_err(|_| {
            QbittorrentError::Security("could not verify qBittorrent executable identity".into())
        })?;
    if !output.status.success() {
        return Err(QbittorrentError::Security(
            "could not verify qBittorrent executable identity".into(),
        ));
    }
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|_| {
        QbittorrentError::Security("could not verify qBittorrent executable identity".into())
    })?;
    let get = |key: &str| -> QbittorrentResult<String> {
        payload
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| {
                QbittorrentError::Security(
                    "could not verify qBittorrent executable identity".into(),
                )
            })
    };
    Ok(WindowsExecutableIdentity {
        product_name: get("product_name")?,
        original_filename: get("original_filename")?,
        company_name: get("company_name")?,
        product_version: get("product_version")?,
        signature_status: get("signature_status")?,
    })
}

fn verified_executable(path: &Path, is_windows: bool) -> QbittorrentResult<PathBuf> {
    if !path.is_absolute() {
        return Err(QbittorrentError::Security(
            "qBittorrent executable path must be absolute".into(),
        ));
    }
    let resolved = fs::canonicalize(path)
        .map_err(|_| QbittorrentError::Security("qBittorrent executable does not exist".into()))?;
    if !resolved.is_file() {
        return Err(QbittorrentError::Security(
            "qBittorrent executable does not exist".into(),
        ));
    }
    let name = resolved
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if is_windows {
        if name != "qbittorrent.exe" {
            return Err(QbittorrentError::Security(
                "expected an installed qbittorrent.exe".into(),
            ));
        }
        #[cfg(windows)]
        {
            let identity = windows_executable_identity(&resolved)?;
            validate_windows_executable_identity(&identity)?;
        }
    } else {
        let is_known_name = matches!(name.as_str(), "qbittorrent" | "qbittorrent-nox")
            || (name.starts_with("qbittorrent-") && name.ends_with(".appimage"));
        if !is_known_name {
            return Err(QbittorrentError::Security(
                "expected an installed qBittorrent executable".into(),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&resolved)
                .map(|m| m.permissions().mode())
                .unwrap_or(0);
            if mode & 0o111 == 0 {
                return Err(QbittorrentError::Security(
                    "qBittorrent executable is not runnable".into(),
                ));
            }
        }
    }
    Ok(resolved)
}

/// Discover an explicit executable or a known platform qBittorrent install location.
pub fn discover_qbittorrent(explicit: Option<&Path>) -> QbittorrentResult<Option<PathBuf>> {
    let env: HashMap<String, String> = std::env::vars().collect();
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let platform = if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    discover_qbittorrent_with(explicit, &env, platform, &home)
}

pub fn discover_qbittorrent_with(
    explicit: Option<&Path>,
    environ: &HashMap<String, String>,
    platform_name: &str,
    home: &Path,
) -> QbittorrentResult<Option<PathBuf>> {
    let is_windows = platform_name.starts_with("win");
    if let Some(exp) = explicit {
        return verified_executable(exp, is_windows).map(Some);
    }
    let managed_root = if is_windows {
        environ
            .get("LOCALAPPDATA")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Local"))
            .join("Retrofetch")
            .join("qbittorrent")
    } else {
        environ
            .get("XDG_CONFIG_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
            .join("retrofetch")
            .join("qbittorrent")
    };

    let mut candidates: Vec<PathBuf> = Vec::new();
    if is_windows {
        for key in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = environ.get(key).filter(|s| !s.is_empty()) {
                candidates.push(
                    PathBuf::from(root)
                        .join("qBittorrent")
                        .join("qbittorrent.exe"),
                );
            }
        }
        if let Some(local) = environ.get("LOCALAPPDATA").filter(|s| !s.is_empty()) {
            candidates.push(
                PathBuf::from(local)
                    .join("Programs")
                    .join("qBittorrent")
                    .join("qbittorrent.exe"),
            );
            candidates.push(
                PathBuf::from(local)
                    .join("Microsoft")
                    .join("WinGet")
                    .join("Links")
                    .join("qbittorrent.exe"),
            );
        }
    } else if platform_name == "darwin" {
        // Prefer Retrofetch's own SHA-256-verified managed install before system apps.
        candidates.push(
            managed_root
                .join("app")
                .join("qBittorrent.app")
                .join("Contents")
                .join("MacOS")
                .join("qbittorrent"),
        );
        candidates.push(
            managed_root
                .join("app")
                .join("qbittorrent.app")
                .join("Contents")
                .join("MacOS")
                .join("qbittorrent"),
        );
        candidates.push(PathBuf::from(
            "/Applications/qBittorrent.app/Contents/MacOS/qbittorrent",
        ));
        candidates.push(
            home.join("Applications")
                .join("qBittorrent.app")
                .join("Contents")
                .join("MacOS")
                .join("qbittorrent"),
        );
        candidates.push(PathBuf::from("/opt/homebrew/bin/qbittorrent"));
        candidates.push(PathBuf::from("/usr/local/bin/qbittorrent"));
    } else {
        // Prefer Retrofetch's own SHA-256-verified managed AppImage before system installs.
        for &(name, _) in QBITTORRENT_LINUX_APPIMAGES {
            candidates.push(managed_root.join("bin").join(name));
        }
        candidates.push(PathBuf::from("/usr/bin/qbittorrent-nox"));
        candidates.push(PathBuf::from("/usr/bin/qbittorrent"));
        candidates.push(PathBuf::from("/usr/local/bin/qbittorrent-nox"));
        candidates.push(PathBuf::from("/usr/local/bin/qbittorrent"));
        candidates.push(home.join(".local/bin/qbittorrent-nox"));
        candidates.push(home.join(".local/bin/qbittorrent"));
    }

    for candidate in candidates {
        if let Ok(verified) = verified_executable(&candidate, is_windows) {
            return Ok(Some(verified));
        }
    }
    Ok(None)
}

fn validate_winget_version(version: &str) -> QbittorrentResult<&str> {
    if !WINGET_VERSION_RE.is_match(version) {
        return Err(QbittorrentError::InvalidArgument(
            "invalid qBittorrent package version".into(),
        ));
    }
    Ok(version)
}

pub fn winget_show_command(version: &str, executable: &str) -> QbittorrentResult<Vec<String>> {
    let ver = validate_winget_version(version)?;
    Ok(vec![
        executable.to_string(),
        "show".into(),
        "--id".into(),
        QBITTORRENT_PACKAGE_ID.into(),
        "--exact".into(),
        "--version".into(),
        ver.into(),
        "--source".into(),
        "winget".into(),
        "--accept-source-agreements".into(),
        "--disable-interactivity".into(),
    ])
}

pub fn winget_install_command(version: &str, executable: &str) -> QbittorrentResult<Vec<String>> {
    let ver = validate_winget_version(version)?;
    Ok(vec![
        executable.to_string(),
        "install".into(),
        "--id".into(),
        QBITTORRENT_PACKAGE_ID.into(),
        "--exact".into(),
        "--version".into(),
        ver.into(),
        "--source".into(),
        "winget".into(),
        "--silent".into(),
        "--disable-interactivity".into(),
        "--accept-package-agreements".into(),
        "--accept-source-agreements".into(),
    ])
}

pub fn managed_command(
    executable: &Path,
    paths: &ManagedPaths,
    port: u16,
    legal_notice_accepted: bool,
) -> QbittorrentResult<Vec<String>> {
    let verified = verified_executable(executable, cfg!(windows))?;
    validate_managed_paths(paths)?;
    if !legal_notice_accepted {
        return Err(QbittorrentError::Security(
            "qBittorrent legal notice was not accepted".into(),
        ));
    }
    if port == 0 {
        return Err(QbittorrentError::InvalidArgument(
            "qBittorrent Web API port must be between 1 and 65535".into(),
        ));
    }
    Ok(vec![
        verified.to_string_lossy().into_owned(),
        format!("--profile={}", paths.profile.display()),
        "--configuration=retrofetch".into(),
        format!("--webui-port={port}"),
        "--confirm-legal-notice".into(),
        "--no-splash".into(),
    ])
}

/// Supervised Retrofetch-owned qBittorrent child process.
#[derive(Debug)]
pub struct ManagedProcess {
    pub child: Child,
    pub client: QbittorrentClient,
    pub lock: ExclusiveFileLock,
    closed: bool,
}

impl ManagedProcess {
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub async fn shutdown(&mut self, timeout: Duration) {
        if self.closed {
            return;
        }
        self.closed = true;
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.client.shutdown().await;
            if tokio::time::timeout(timeout, self.child.wait())
                .await
                .is_err()
            {
                let _ = self.child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await;
            }
        }
        self.lock.release();
    }
}

impl Drop for ManagedProcess {
    fn drop(&mut self) {
        if !self.closed {
            let _ = self.child.start_kill();
            self.lock.release();
            self.closed = true;
        }
    }
}

/// Launch a managed qBittorrent process bound strictly to loopback with a generated API key.
pub async fn start_managed(
    executable: &Path,
    paths: &ManagedPaths,
    api_key: &str,
    port: u16,
    legal_notice_accepted: bool,
    timeout: Duration,
    stop_token: Option<&CancellationToken>,
) -> QbittorrentResult<ManagedProcess> {
    let command = managed_command(executable, paths, port, legal_notice_accepted)?;
    let mut lock = ExclusiveFileLock::new(paths.lock.clone());
    lock.acquire()?;

    prepare_managed_profile(paths, api_key, port)?;

    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|err| {
        lock.release();
        QbittorrentError::Unavailable(format!("failed to start managed qBittorrent: {err}"))
    })?;

    let client = match QbittorrentClient::new(&format!("http://127.0.0.1:{port}"), api_key) {
        Ok(c) => c,
        Err(err) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            lock.release();
            return Err(err);
        }
    };

    if let Err(err) = client
        .wait_ready(
            timeout,
            Duration::from_millis(250),
            Some(&mut child),
            stop_token,
        )
        .await
    {
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        lock.release();
        return Err(err);
    }

    Ok(ManagedProcess {
        child,
        client,
        lock,
        closed: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn redact_strips_api_keys_and_auth_headers() {
        let key = "qbt_1234567890abcdefghijklmnopqr";
        assert_eq!(redact(&format!("Bearer {key} failed")), "<redacted> failed");
        assert_eq!(redact(&format!("key={key}")), "key=<redacted>");
        assert_eq!(
            redact("Authorization: Basic dXNlcjpwYXNz, ok"),
            "Authorization: <redacted>, ok"
        );
    }

    #[test]
    fn validate_loopback_url_accepts_only_loopback_with_port() {
        assert_eq!(
            validate_loopback_url("http://127.0.0.1:8080/").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            validate_loopback_url("http://localhost:80").unwrap(),
            "http://localhost:80"
        );
        assert_eq!(
            validate_loopback_url("https://[::1]:8443").unwrap(),
            "https://[::1]:8443"
        );
        assert!(validate_loopback_url("http://192.168.1.5:8080").is_err());
        assert!(validate_loopback_url("http://example.com:8080").is_err());
        assert!(validate_loopback_url("http://127.0.0.1").is_err());
        assert!(validate_loopback_url("http://user:pass@127.0.0.1:8080").is_err());
        assert!(validate_loopback_url("http://127.0.0.1:8080/api").is_err());
        assert!(validate_loopback_url("ftp://127.0.0.1:8080").is_err());
    }

    #[test]
    fn safe_metadata_path_rejects_traversal_and_windows_hazards() {
        assert_eq!(
            safe_metadata_path("Collection/Super Mario (USA).zip").unwrap(),
            "Collection/Super Mario (USA).zip"
        );
        assert!(safe_metadata_path("../escape.zip").is_err());
        assert!(safe_metadata_path("/abs/path.zip").is_err());
        assert!(safe_metadata_path("C:/drive/path.zip").is_err());
        assert!(safe_metadata_path("dir\\back.zip").is_err());
        assert!(safe_metadata_path("dir/CON.zip").is_err());
        assert!(safe_metadata_path("dir/bad?.zip").is_err());
        assert!(safe_metadata_path("dir/trailing.").is_err());
    }

    #[test]
    fn generate_api_key_matches_contract() {
        let key = generate_api_key();
        assert!(API_KEY_RE.is_match(&key));
        assert_ne!(key, generate_api_key());
    }

    #[test]
    fn pbkdf2_hmac_sha512_matches_known_vector() {
        // Known vector: password="password", salt="salt", c=1, dkLen=64
        let out = pbkdf2_hmac_sha512_64(b"password", b"salt", 1);
        assert_eq!(
            hex::encode(out),
            "867f70cf1ade02cff3752599a3a53dc4af34c7a669815ae5d513554e1c8cf252c02d470a285a0501bad999bfe943c08f050235d7d68b1da55e63f73b60a57fce"
        );
    }

    #[test]
    fn exclusive_file_lock_blocks_second_holder() {
        let tmp = TempDir::new().unwrap();
        let lock_path = tmp.path().join("managed.lock");
        let mut lock1 = ExclusiveFileLock::new(lock_path.clone());
        let mut lock2 = ExclusiveFileLock::new(lock_path);
        lock1.acquire().unwrap();
        assert!(matches!(lock2.acquire(), Err(QbittorrentError::Busy(_))));
        lock1.release();
        lock2.acquire().unwrap();
    }

    #[test]
    fn prepare_managed_profile_writes_safe_loopback_config() {
        let tmp = TempDir::new().unwrap();
        let paths = managed_paths(Some(tmp.path())).unwrap();
        let key = generate_api_key();
        prepare_managed_profile(&paths, &key, 19090).unwrap();
        let content = fs::read_to_string(&paths.config).unwrap();
        assert!(content.contains(&format!("WebUI\\APIKey={key}")));
        assert!(content.contains("WebUI\\Address=127.0.0.1"));
        assert!(content.contains("WebUI\\Port=19090"));
        assert!(content.contains("WebUI\\UseUPnP=false"));
        assert!(content.contains("Session\\ShareLimitAction=Stop"));
    }

    async fn spawn_mock_qb(
        responses: Vec<(&'static str, &'static str, u16, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (_method, _path, status, body) in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
                seen.push(req_text);
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
            seen
        });
        (format!("http://127.0.0.1:{}", addr.port()), handle)
    }

    #[tokio::test]
    async fn client_assert_ready_and_delete_never_deletes_files() {
        let (base_url, handle) = spawn_mock_qb(vec![
            ("GET", "/api/v2/app/version", 200, "v5.2.3"),
            ("GET", "/api/v2/app/webapiVersion", 200, "2.15.1"),
            ("POST", "/api/v2/torrents/delete", 200, ""),
        ])
        .await;
        let key = generate_api_key();
        let client = QbittorrentClient::new(&base_url, &key).unwrap();
        let versions = client.assert_ready().await.unwrap();
        assert_eq!(versions.application, "v5.2.3");
        assert_eq!(versions.web_api, "2.15.1");
        let hash = "a".repeat(40);
        client.delete(&[hash.as_str()]).await.unwrap();
        let seen = handle.await.unwrap();
        assert!(
            seen[0].contains(&format!("authorization: Bearer {key}"))
                || seen[0].contains(&format!("Authorization: Bearer {key}"))
        );
        assert!(seen[2].contains("deleteFiles=false"));
    }
}
