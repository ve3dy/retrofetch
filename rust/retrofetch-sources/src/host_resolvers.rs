//! Shared host link resolution, URL/filename validation, challenge detection,
//! and payload identity verification.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use percent_encoding::percent_decode_str;
use regex::Regex;
use reqwest::header::{COOKIE, HeaderMap, HeaderName, HeaderValue, REFERER};
use reqwest::{Method, StatusCode};
use scraper::{Html, Selector};
use tokio_util::sync::CancellationToken;
use url::Url;

use retrofetch_core::sanitize::sanitize_filename;

use crate::http::{
    HttpClient, RequestOptions, UrlPolicy, checked_url, host_matches, sleep_or_cancel,
};
use crate::types::{DownloadCandidate, SourceError, SourceResult};

pub const BUZZHEAVIER_HOSTS: &[&str] = &["buzzheavier.com", "bzzhr.to"];
pub const MEDIAFIRE_HOSTS: &[&str] = &["mediafire.com"];
pub const FILEKEEPER_HOSTS: &[&str] = &["filekeeper.net"];
pub const FILEKEEPER_DIRECT_HOSTS: &[&str] = &["dlproxy.uk", "fetchio.cc", "filekeeper.net"];
pub const BUFFDRIVE_HOSTS: &[&str] = &["buffdrive.com"];
pub const BUFFDRIVE_DIRECT_HOSTS: &[&str] = &["buffdrive.xyz"];
pub const GOFILE_HOSTS: &[&str] = &["gofile.io"];
pub const DATANODES_HOSTS: &[&str] = &["datanodes.to", "datanodes.download"];

pub const PAYLOAD_SUFFIXES: &[&str] = &[
    ".nsp", ".xci", ".nsz", ".xcz", ".nup", ".pkg", ".zip", ".7z", ".rar",
];

static FORMAT_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\s+(?:Nintendo\s+)?(?:Switch(?:\s*2)?|(?:PlayStation\s*)?PS[45]|Xbox(?:\s+Series\s+[XS])?)(?:\s+(?:NSP|XCI|NSZ|XCZ|NUP|PKG|Free\b|ROM\b|Update\b|Base\b|eShop\b)|\s*[\[(]|\s*$).*$",
    )
    .expect("valid FORMAT_SUFFIX_RE")
});

static NON_BASE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[\s._\-\[(])(?:updates?|dlcs?|upd)(?:[\s._\-\])\d]|$)")
        .expect("valid NON_BASE_RE")
});

static MULTIPART_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[._ -]part[._ -]*\d+\.(?:rar|zip|7z)$").expect("valid MULTIPART_RE")
});

static FILENAME_EXT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\.(?:rar|zip|7z|nsp|xci|nsz|xcz|nup|pkg|iso)$").expect("valid FILENAME_EXT_RE")
});

static BRACKET_GROUP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[[^\]]*\]|\([^)]*\)").expect("valid BRACKET_GROUP_RE"));

static BASE_REMAINDER_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:switch|nup|nsp|xci|nsz|xcz|pkg|ps[45]|xbox|ppsa|cusa|base|game|romsim|v\d)")
        .expect("valid BASE_REMAINDER_MARKER_RE")
});

static ASCII_WORD_SPLIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-z0-9]+").expect("valid ASCII_WORD_SPLIT_RE"));

static SHORT_ID_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/[A-Za-z0-9]+/?$").expect("valid SHORT_ID_PATH_RE"));

static ALNUM_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9]+$").expect("valid ALNUM_ID_RE"));

static BUFFDRIVE_ONCLICK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^\s*window\.location\s*=\s*(?:'([^']+)'|"([^"]+)")\s*;\s*return\s+false\s*;?\s*$"#,
    )
    .expect("valid BUFFDRIVE_ONCLICK_RE")
});

static BUFFDRIVE_SUFFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s+-\s+BUFFDRIVE\s*$").expect("valid BUFFDRIVE_SUFFIX_RE"));

static FILEKEEPER_DIRECT_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/(?:download|f|d)/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)?/?$")
        .expect("valid FILEKEEPER_DIRECT_PATH_RE")
});

static SEPARATOR_RUN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[ _-]+").expect("valid SEPARATOR_RUN_RE"));

static CHALLENGE_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(".cf-turnstile, .g-recaptcha, input[type=password]")
        .expect("valid CHALLENGE_SELECTOR")
});
static TITLE_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("title").expect("valid TITLE_SELECTOR"));
static BUZZ_BTN_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("a.download-btn[hx-get]").expect("valid BUZZ_BTN_SELECTOR"));
static ANCHOR_HREF_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("a[href]").expect("valid ANCHOR_HREF_SELECTOR"));
static ONCLICK_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("[onclick]").expect("valid ONCLICK_SELECTOR"));
static FILEKEEPER_FORM_SELECTOR: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse("#download-countdown").expect("valid FILEKEEPER_FORM_SELECTOR")
});

/// A resolved direct-download link from a file hoster before candidate packaging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLink {
    pub url: String,
    pub filename: String,
    pub expected_size: Option<u64>,
    pub game_page: String,
    pub host_page: String,
}

impl ResolvedLink {
    /// Validate the filename and package this resolved link as a `DownloadCandidate`.
    pub fn into_candidate(self, source: &str) -> SourceResult<DownloadCandidate> {
        candidate_for(
            &self.url,
            &self.filename,
            source,
            &self.game_page,
            &self.host_page,
            self.expected_size,
        )
    }
}

/// Explicitly reject unsupported file-hoster domains (`gofile.io`, `datanodes.to`).
pub fn reject_unsupported_host(host: &str) -> SourceResult<()> {
    if host_matches(host, DATANODES_HOSTS) {
        return Err(SourceError::permanent(
            "Datanodes base link requires a CAPTCHA; automatic resolution is unsupported",
        ));
    }
    if host_matches(host, GOFILE_HOSTS) {
        return Err(SourceError::permanent(
            "GoFile base link requires its account API and is currently unsupported",
        ));
    }
    Ok(())
}

/// Parse a URL and explicitly reject `gofile.io` and `datanodes.*` hosts.
pub fn reject_unsupported_host_url(raw_url: &str) -> SourceResult<()> {
    if let Ok(parsed) = Url::parse(raw_url.trim())
        && let Some(host) = parsed.host_str()
    {
        reject_unsupported_host(host)?;
    }
    Ok(())
}

/// Return true if an HTML document contains a Turnstile/reCAPTCHA challenge or password input.
pub fn document_has_challenge_or_password(doc: &Html) -> bool {
    doc.select(&CHALLENGE_SELECTOR).next().is_some()
}

/// Return true if raw HTML contains a `.cf-turnstile`, `.g-recaptcha`, or `input[type=password]`.
pub fn has_challenge_or_password(html: &str) -> bool {
    let doc = Html::parse_document(html);
    document_has_challenge_or_password(&doc)
}

/// Parse a strictly positive ASCII integer (e.g. `Content-Length`).
pub fn parse_positive_int(value: &str) -> Option<u64> {
    let stripped = value.trim();
    if stripped.is_empty() || !stripped.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let parsed = stripped.parse::<u64>().ok()?;
    (parsed > 0).then_some(parsed)
}

fn absorb_response_cookies(headers: &HeaderMap, jar: &mut Vec<(String, String)>) {
    for value in headers.get_all("set-cookie") {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        let Some(pair) = raw.split(';').next() else {
            continue;
        };
        let Some((name, val)) = pair.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let val = val.trim();
        if name.is_empty() {
            continue;
        }
        if let Some(existing) = jar
            .iter_mut()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
        {
            existing.1 = val.to_string();
        } else {
            jar.push((name.to_string(), val.to_string()));
        }
    }
}

fn apply_cookie_header(jar: &[(String, String)], opts: &mut RequestOptions) -> SourceResult<()> {
    if jar.is_empty() {
        return Ok(());
    }
    let joined = jar
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ");
    let header = HeaderValue::from_str(&joined)
        .map_err(|_| SourceError::unavailable("HTTP cookie header is invalid"))?;
    opts.headers.insert(COOKIE, header);
    Ok(())
}

/// Extract a filename from an HTTP `Content-Disposition` header value.
pub fn content_disposition_filename(header_value: &str) -> Option<String> {
    let trimmed = header_value.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut plain_filename: Option<String> = None;
    let mut ext_filename: Option<String> = None;

    for part in trimmed.split(';').skip(1) {
        let part = part.trim();
        let Some((key, raw_val)) = part.split_once('=') else {
            continue;
        };
        let key_lc = key.trim().to_ascii_lowercase();
        let val = raw_val.trim();

        if key_lc == "filename*" {
            // RFC 5987: charset'lang'percent-encoded-value
            let cleaned = val.trim_matches('"');
            let encoded = if let Some((_, rest)) = cleaned.split_once("''") {
                rest
            } else if let Some(idx) = cleaned.rfind('\'') {
                &cleaned[idx + 1..]
            } else {
                cleaned
            };
            let decoded = percent_decode_str(encoded).decode_utf8_lossy().into_owned();
            if !decoded.is_empty() {
                ext_filename = Some(decoded);
            }
        } else if key_lc == "filename" {
            let unquoted = if val.starts_with('"') && val.ends_with('"') && val.len() >= 2 {
                val[1..val.len() - 1]
                    .replace("\\\"", "\"")
                    .replace("\\\\", "\\")
            } else {
                val.to_string()
            };
            if !unquoted.is_empty() {
                plain_filename = Some(unquoted);
            }
        }
    }

    ext_filename.or(plain_filename)
}

/// Strip platform/format suffixes and normalize internal whitespace.
pub fn clean_title(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    FORMAT_SUFFIX_RE.replace(&collapsed, "").trim().to_string()
}

/// Fold common Latin diacritics to their ASCII base character (lightweight NFKD equivalent).
fn fold_latin_char(ch: char) -> Option<char> {
    match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => Some('a'),
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'Ā' | 'Ă' | 'Ą' => Some('a'),
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' | 'Ç' | 'Ć' | 'Ĉ' | 'Ċ' | 'Č' => Some('c'),
        'ď' | 'đ' | 'Ď' | 'Đ' => Some('d'),
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => Some('e'),
        'È' | 'É' | 'Ê' | 'Ë' | 'Ē' | 'Ĕ' | 'Ė' | 'Ę' | 'Ě' => Some('e'),
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => Some('i'),
        'Ì' | 'Í' | 'Î' | 'Ï' | 'Ĩ' | 'Ī' | 'Ĭ' | 'Į' | 'İ' => Some('i'),
        'ñ' | 'ń' | 'ņ' | 'ň' | 'Ñ' | 'Ń' | 'Ņ' | 'Ň' => Some('n'),
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => Some('o'),
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' | 'Ō' | 'Ŏ' | 'Ő' => Some('o'),
        'ŕ' | 'ŗ' | 'ř' | 'Ŕ' | 'Ŗ' | 'Ř' => Some('r'),
        'ś' | 'ŝ' | 'ş' | 'š' | 'Ś' | 'Ŝ' | 'Ş' | 'Š' => Some('s'),
        'ţ' | 'ť' | 'ŧ' | 'Ţ' | 'Ť' | 'Ŧ' => Some('t'),
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => Some('u'),
        'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ũ' | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' => Some('u'),
        'ý' | 'ÿ' | 'ŷ' | 'Ý' | 'Ÿ' | 'Ŷ' => Some('y'),
        'ź' | 'ż' | 'ž' | 'Ź' | 'Ż' | 'Ž' => Some('z'),
        _ => None,
    }
}

fn normalized_alnum(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if let Some(folded) = fold_latin_char(ch) {
            out.push(folded);
        } else {
            for lc in ch.to_lowercase() {
                if lc.is_alphanumeric() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

fn ascii_folded_lower(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if let Some(folded) = fold_latin_char(ch) {
            out.push(folded);
        } else if ch.is_ascii() {
            out.push(ch.to_ascii_lowercase());
        }
    }
    out
}

/// Normalized alphanumeric comparison key for a game title.
pub fn title_key(text: &str) -> String {
    normalized_alnum(&clean_title(text))
}

/// Return whether a host filename identifies the requested base-game title.
pub fn filename_matches_title(filename: &str, title: &str) -> bool {
    let cleaned_title = clean_title(title);
    let target = normalized_alnum(&cleaned_title);
    if target.is_empty() {
        return false;
    }

    let decoded = percent_decode_str(filename.trim())
        .decode_utf8_lossy()
        .replace('\\', "/");
    let base = decoded.rsplit('/').next().unwrap_or("");
    let no_ext = FILENAME_EXT_RE.replace(base, "");
    let no_brackets = BRACKET_GROUP_RE.replace_all(&no_ext, " ");
    let normalized = normalized_alnum(&no_brackets);
    if normalized.is_empty() {
        return false;
    }

    let prefix_match = |key: &str| -> bool {
        if normalized == key {
            return true;
        }
        let Some(remainder) = normalized.strip_prefix(key) else {
            return false;
        };
        if remainder.is_empty() || remainder.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return false;
        }
        BASE_REMAINDER_MARKER_RE.is_match(remainder)
    };

    if prefix_match(&target) {
        return true;
    }

    // Allow publisher prefixes dropped in filenames (e.g. "EA Sports UFC 5" -> "UFC 5 PS5").
    let ascii_title = ascii_folded_lower(&cleaned_title);
    let target_words: Vec<&str> = ASCII_WORD_SPLIT_RE
        .split(&ascii_title)
        .filter(|w| !w.is_empty())
        .collect();
    if target_words.len() >= 3 {
        let max_drop = 2.min(target_words.len() - 1);
        for drop in 1..=max_drop {
            if target_words.len() - drop < 2 {
                continue;
            }
            let suffix = target_words[drop..].concat();
            if suffix.len() >= 4 && prefix_match(&suffix) {
                return true;
            }
        }
    }
    false
}

/// Validate that `filename` is a safe, standalone base-game payload file.
pub fn validate_candidate_filename(filename: &str) -> SourceResult<String> {
    let unquoted = percent_decode_str(filename.trim())
        .decode_utf8_lossy()
        .into_owned();
    let suffix = Path::new(&unquoted)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default();

    let invalid = unquoted.is_empty()
        || unquoted.contains('/')
        || unquoted.contains('\\')
        || unquoted.bytes().any(|b| b < 32)
        || !PAYLOAD_SUFFIXES.contains(&suffix.as_str())
        || NON_BASE_RE.is_match(&unquoted)
        || MULTIPART_RE.is_match(&unquoted);

    if invalid {
        return Err(SourceError::permanent(
            "archive link is not a standalone base-game file",
        ));
    }
    Ok(unquoted)
}

/// Validate `filename` and build a `DownloadCandidate` with sanitized filename and page metadata.
pub fn candidate_for(
    url: &str,
    filename: &str,
    source: &str,
    game_page: &str,
    host_page: &str,
    expected_size: Option<u64>,
) -> SourceResult<DownloadCandidate> {
    let unquoted = validate_candidate_filename(filename)?;
    let mut candidate = DownloadCandidate::new(url, sanitize_filename(&unquoted, "_"), source);
    candidate.expected_size = expected_size;
    candidate.extra.insert(
        "game_page".to_string(),
        serde_json::Value::String(game_page.to_string()),
    );
    candidate.extra.insert(
        "host_page".to_string(),
        serde_json::Value::String(host_page.to_string()),
    );
    Ok(candidate)
}

/// Policy configuration for host resolvers. Production uses `HostResolverConfig::default()`
/// (strict HTTPS host allowlists); unit tests may construct a loopback-enabled config.
#[derive(Debug, Clone)]
pub struct HostResolverConfig {
    pub allow_http: bool,
    pub buzzheavier_hosts: Vec<String>,
    pub mediafire_hosts: Vec<String>,
    pub mediafire_require_download_subdomain: bool,
    pub buffdrive_hosts: Vec<String>,
    pub buffdrive_direct_hosts: Vec<String>,
    pub filekeeper_hosts: Vec<String>,
    pub filekeeper_direct_hosts: Vec<String>,
    pub skip_countdown_sleep: bool,
}

impl Default for HostResolverConfig {
    fn default() -> Self {
        Self {
            allow_http: false,
            buzzheavier_hosts: BUZZHEAVIER_HOSTS.iter().map(|s| (*s).to_string()).collect(),
            mediafire_hosts: MEDIAFIRE_HOSTS.iter().map(|s| (*s).to_string()).collect(),
            mediafire_require_download_subdomain: true,
            buffdrive_hosts: BUFFDRIVE_HOSTS.iter().map(|s| (*s).to_string()).collect(),
            buffdrive_direct_hosts: BUFFDRIVE_DIRECT_HOSTS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            filekeeper_hosts: FILEKEEPER_HOSTS.iter().map(|s| (*s).to_string()).collect(),
            filekeeper_direct_hosts: FILEKEEPER_DIRECT_HOSTS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            skip_countdown_sleep: false,
        }
    }
}

impl HostResolverConfig {
    fn validate_url(&self, raw: &str, allowed: &[String]) -> SourceResult<Url> {
        let host_refs: Vec<&str> = allowed.iter().map(String::as_str).collect();
        if !self.allow_http {
            return checked_url(raw, &host_refs);
        }
        // Loopback test mode: still reject control chars, credentials, fragments, and disallowed hosts.
        let stripped = raw.trim();
        if raw.bytes().any(|b| b < 32) {
            return Err(SourceError::permanent(
                "archive returned an unsupported or unsafe URL",
            ));
        }
        let parsed = Url::parse(stripped)
            .map_err(|_| SourceError::permanent("archive returned an unsupported or unsafe URL"))?;
        let scheme_ok = parsed.scheme() == "https" || parsed.scheme() == "http";
        let creds_ok = parsed.username().is_empty() && parsed.password().is_none();
        let frag_ok = parsed.fragment().is_none();
        let host_ok = parsed
            .host_str()
            .is_some_and(|h| host_matches(h, &host_refs));
        if !(scheme_ok && creds_ok && frag_ok && host_ok) {
            return Err(SourceError::permanent(
                "archive returned an unsupported or unsafe URL",
            ));
        }
        Ok(parsed)
    }

    fn url_policy(&self, allowed: &[String]) -> UrlPolicy {
        if self.allow_http {
            UrlPolicy::AllowHttpForHosts(allowed.to_vec())
        } else {
            UrlPolicy::StrictHttps(allowed.to_vec())
        }
    }
}

fn element_text_trimmed(el: scraper::ElementRef<'_>) -> String {
    el.text().collect::<String>().trim().to_string()
}

/// Resolve a Buzzheavier (`buzzheavier.com` / `bzzhr.to`) single-file page to a `DownloadCandidate`.
pub async fn resolve_buzzheavier(
    client: &HttpClient,
    host_page: &str,
    game_page: &str,
    source_name: &str,
    validate_filename: impl Fn(&str) -> SourceResult<()>,
    invalid_path_message: Option<&str>,
    cancel: Option<&CancellationToken>,
) -> SourceResult<DownloadCandidate> {
    resolve_buzzheavier_with_config(
        client,
        &HostResolverConfig::default(),
        host_page,
        game_page,
        source_name,
        validate_filename,
        invalid_path_message,
        cancel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn resolve_buzzheavier_with_config(
    client: &HttpClient,
    config: &HostResolverConfig,
    host_page: &str,
    game_page: &str,
    source_name: &str,
    validate_filename: impl Fn(&str) -> SourceResult<()>,
    invalid_path_message: Option<&str>,
    cancel: Option<&CancellationToken>,
) -> SourceResult<DownloadCandidate> {
    reject_unsupported_host_url(host_page)?;
    let host_url = config.validate_url(host_page, &config.buzzheavier_hosts)?;
    if !SHORT_ID_PATH_RE.is_match(host_url.path()) {
        return Err(SourceError::unavailable(
            invalid_path_message.unwrap_or("Buzzheavier requires a single-file page"),
        ));
    }

    let mut html_opts =
        RequestOptions::metadata(source_name, config.url_policy(&config.buzzheavier_hosts));
    html_opts.cancel = cancel.cloned();
    let html_resp = client
        .send(Method::GET, host_url.as_str(), html_opts)
        .await?;
    let body = html_resp.text();
    let (filename, hx_get) = {
        let doc = Html::parse_document(&body);

        let title_el = doc.select(&TITLE_SELECTOR).next();
        let buttons: Vec<_> = doc.select(&BUZZ_BTN_SELECTOR).collect();
        if title_el.is_none() || buttons.len() != 1 {
            return Err(SourceError::unavailable(
                "Buzzheavier did not provide a single-file download",
            ));
        }
        let filename = percent_decode_str(&element_text_trimmed(title_el.unwrap()))
            .decode_utf8_lossy()
            .into_owned();
        validate_filename(&filename)?;

        let hx_get = buttons[0].value().attr("hx-get").unwrap_or("").to_string();
        (filename, hx_get)
    };
    let joined = host_url.join(&hx_get).map_err(|_| {
        SourceError::unavailable("Buzzheavier returned an invalid download endpoint")
    })?;
    let endpoint = config.validate_url(joined.as_str(), &config.buzzheavier_hosts)?;
    let expected_path = format!("{}/download", host_url.path().trim_end_matches('/'));
    if endpoint.host_str() != host_url.host_str() || endpoint.path() != expected_path {
        return Err(SourceError::unavailable(
            "Buzzheavier returned an invalid download endpoint",
        ));
    }

    let mut dl_opts =
        RequestOptions::metadata(source_name, config.url_policy(&config.buzzheavier_hosts))
            .follow_redirects(false)
            .require_html(false);
    dl_opts.cancel = cancel.cloned();
    if let Ok(v) = HeaderValue::from_str("true") {
        dl_opts
            .headers
            .insert(HeaderName::from_static("hx-request"), v);
    }
    if let Ok(v) = HeaderValue::from_str(host_page) {
        dl_opts
            .headers
            .insert(HeaderName::from_static("hx-current-url"), v.clone());
        dl_opts.headers.insert(REFERER, v);
    }

    let resp = client.send(Method::GET, endpoint.as_str(), dl_opts).await?;
    let direct = resp.header("hx-redirect").map(str::to_string);
    if resp.status != StatusCode::NO_CONTENT || direct.as_deref().unwrap_or("").is_empty() {
        return Err(SourceError::unavailable(
            "Buzzheavier challenge or download redirect unavailable",
        ));
    }
    let direct_url = config.validate_url(direct.as_deref().unwrap(), &config.buzzheavier_hosts)?;
    ResolvedLink {
        url: direct_url.to_string(),
        filename,
        expected_size: None,
        game_page: game_page.to_string(),
        host_page: host_page.to_string(),
    }
    .into_candidate(source_name)
}

/// Resolve a MediaFire (`mediafire.com/file/<id>/...`) page to a `DownloadCandidate`.
pub async fn resolve_mediafire(
    client: &HttpClient,
    page_url: &str,
    source_name: &str,
    cancel: Option<&CancellationToken>,
) -> SourceResult<DownloadCandidate> {
    resolve_mediafire_with_config(
        client,
        &HostResolverConfig::default(),
        page_url,
        source_name,
        cancel,
    )
    .await
}

pub async fn resolve_mediafire_with_config(
    client: &HttpClient,
    config: &HostResolverConfig,
    page_url: &str,
    source_name: &str,
    cancel: Option<&CancellationToken>,
) -> SourceResult<DownloadCandidate> {
    reject_unsupported_host_url(page_url)?;
    let parsed_page = config.validate_url(page_url, &config.mediafire_hosts)?;
    let parts: Vec<&str> = parsed_page
        .path()
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() < 2 || !parts[0].eq_ignore_ascii_case("file") || !ALNUM_ID_RE.is_match(parts[1])
    {
        return Err(SourceError::unavailable(
            "MediaFire returned an invalid file link",
        ));
    }

    let mut html_opts =
        RequestOptions::metadata(source_name, config.url_policy(&config.mediafire_hosts));
    html_opts.cancel = cancel.cloned();
    let html_resp = client
        .send(Method::GET, parsed_page.as_str(), html_opts)
        .await?;
    let body = html_resp.text();
    let direct = {
        let doc = Html::parse_document(&body);

        let mut directs = BTreeSet::new();
        for anchor in doc.select(&ANCHOR_HREF_SELECTOR) {
            let href = anchor.value().attr("href").unwrap_or("").trim();
            let Ok(direct) = config.validate_url(href, &config.mediafire_hosts) else {
                continue;
            };
            let host_lc = direct.host_str().unwrap_or("").to_ascii_lowercase();
            let matches_download_host = if config.mediafire_require_download_subdomain {
                host_lc.starts_with("download") && host_lc.ends_with(".mediafire.com")
            } else {
                true
            };
            if matches_download_host {
                directs.insert(direct.to_string());
            }
        }

        if directs.len() != 1 {
            return Err(SourceError::unavailable(
                "MediaFire did not provide one direct download link",
            ));
        }
        directs.into_iter().next().unwrap()
    };

    let mut head_opts =
        RequestOptions::metadata(source_name, config.url_policy(&config.mediafire_hosts))
            .require_html(false);
    head_opts.cancel = cancel.cloned();
    let metadata = client.send(Method::HEAD, &direct, head_opts).await?;
    if metadata.status != StatusCode::OK {
        return Err(SourceError::unavailable(
            "MediaFire direct download is unavailable",
        ));
    }

    let filename = metadata
        .header_lossy("content-disposition")
        .and_then(|value| content_disposition_filename(&value))
        .or_else(|| {
            Url::parse(&direct).ok().and_then(|u| {
                let seg = u.path().rsplit('/').next()?;
                let decoded = percent_decode_str(seg).decode_utf8_lossy().into_owned();
                (!decoded.is_empty()).then_some(decoded)
            })
        })
        .unwrap_or_default();

    if filename.is_empty() {
        return Err(SourceError::unavailable(
            "MediaFire direct download has no filename",
        ));
    }

    let expected_size = metadata
        .header("content-length")
        .and_then(parse_positive_int);

    ResolvedLink {
        url: direct,
        filename,
        expected_size,
        game_page: page_url.to_string(),
        host_page: page_url.to_string(),
    }
    .into_candidate(source_name)
}

/// Resolve a Buffdrive (`buffdrive.com/<id>`) single-file page to a `DownloadCandidate`.
pub async fn resolve_buffdrive(
    client: &HttpClient,
    host_page: &str,
    game_page: &str,
    source_name: &str,
    validate_filename: impl Fn(&str) -> SourceResult<()>,
    cancel: Option<&CancellationToken>,
) -> SourceResult<DownloadCandidate> {
    resolve_buffdrive_with_config(
        client,
        &HostResolverConfig::default(),
        host_page,
        game_page,
        source_name,
        validate_filename,
        cancel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn resolve_buffdrive_with_config(
    client: &HttpClient,
    config: &HostResolverConfig,
    host_page: &str,
    game_page: &str,
    source_name: &str,
    validate_filename: impl Fn(&str) -> SourceResult<()>,
    cancel: Option<&CancellationToken>,
) -> SourceResult<DownloadCandidate> {
    reject_unsupported_host_url(host_page)?;
    let host_url = config.validate_url(host_page, &config.buffdrive_hosts)?;
    if !SHORT_ID_PATH_RE.is_match(host_url.path()) {
        return Err(SourceError::unavailable(
            "Buffdrive requires a single-file page",
        ));
    }

    let expected_host = config
        .buffdrive_hosts
        .first()
        .map(String::as_str)
        .unwrap_or("buffdrive.com");
    let mut current_url = host_url.to_string();
    let mut jar: Vec<(String, String)> = Vec::new();
    let mut filename: Option<String> = None;

    for _ in 0..8 {
        let mut page_opts =
            RequestOptions::metadata(source_name, config.url_policy(&config.buffdrive_hosts))
                .follow_redirects(false)
                .require_html(false);
        page_opts.cancel = cancel.cloned();
        if let Ok(v) = HeaderValue::from_str(host_page) {
            page_opts.headers.insert(REFERER, v);
        }
        apply_cookie_header(&jar, &mut page_opts)?;

        let resp = client.send(Method::GET, &current_url, page_opts).await?;
        absorb_response_cookies(&resp.headers, &mut jar);

        if resp.status == StatusCode::FOUND {
            let Some(location) = resp.header("location").filter(|s| !s.is_empty()) else {
                return Err(SourceError::unavailable(
                    "Buffdrive download redirect unavailable",
                ));
            };
            let direct_url = config.validate_url(location, &config.buffdrive_direct_hosts)?;
            let filename = filename.ok_or_else(|| {
                SourceError::unavailable("Buffdrive download page has no filename")
            })?;
            return ResolvedLink {
                url: direct_url.to_string(),
                filename,
                expected_size: None,
                game_page: game_page.to_string(),
                host_page: host_page.to_string(),
            }
            .into_candidate(source_name);
        }
        if resp.status != StatusCode::OK {
            return Err(SourceError::unavailable(format!(
                "Buffdrive HTTP {}",
                resp.status.as_u16()
            )));
        }

        let body = resp.text();
        let doc = Html::parse_document(&body);
        let title_el = doc.select(&TITLE_SELECTOR).next();
        let mut endpoints = BTreeSet::new();
        for node in doc.select(&ONCLICK_SELECTOR) {
            let onclick = node.value().attr("onclick").unwrap_or("");
            if let Some(caps) = BUFFDRIVE_ONCLICK_RE.captures(onclick)
                && let Some(raw_ep) = caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str())
            {
                let validated = config.validate_url(raw_ep, &config.buffdrive_hosts)?;
                endpoints.insert(validated.to_string());
            }
        }
        if title_el.is_none() || endpoints.len() != 1 {
            return Err(SourceError::unavailable(
                "Buffdrive did not provide one supported download button",
            ));
        }
        if filename.is_none() {
            let raw_title = element_text_trimmed(title_el.unwrap());
            let parsed = BUFFDRIVE_SUFFIX_RE.replace(&raw_title, "").into_owned();
            validate_filename(&parsed)?;
            filename = Some(parsed);
        }

        let endpoint_str = endpoints.into_iter().next().unwrap();
        let endpoint_url = Url::parse(&endpoint_str).map_err(|_| {
            SourceError::unavailable("Buffdrive returned an invalid download endpoint")
        })?;
        if endpoint_url.host_str() != Some(expected_host)
            || endpoint_url.path() != host_url.path()
            || !endpoint_url.query().is_some_and(|q| q.starts_with("pt="))
        {
            return Err(SourceError::unavailable(
                "Buffdrive returned an invalid download endpoint",
            ));
        }
        current_url = endpoint_str;
    }

    Err(SourceError::unavailable(
        "Buffdrive download redirect unavailable",
    ))
}

/// Resolve a Filekeeper (`filekeeper.net/<id>[/<filename>]`) page to a `DownloadCandidate`.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_filekeeper(
    client: &HttpClient,
    host_page: &str,
    filename: &str,
    game_page: &str,
    source_name: &str,
    expected_title: Option<&str>,
    cancel: Option<&CancellationToken>,
) -> SourceResult<DownloadCandidate> {
    resolve_filekeeper_with_config(
        client,
        &HostResolverConfig::default(),
        host_page,
        filename,
        game_page,
        source_name,
        expected_title,
        filename_matches_title,
        cancel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn resolve_filekeeper_with_config(
    client: &HttpClient,
    config: &HostResolverConfig,
    host_page: &str,
    filename: &str,
    game_page: &str,
    source_name: &str,
    expected_title: Option<&str>,
    filename_matcher: impl Fn(&str, &str) -> bool,
    cancel: Option<&CancellationToken>,
) -> SourceResult<DownloadCandidate> {
    reject_unsupported_host_url(host_page)?;
    let host_url = config.validate_url(host_page, &config.filekeeper_hosts)?;
    let parts: Vec<&str> = host_url
        .path()
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if !(1..=2).contains(&parts.len()) || !ALNUM_ID_RE.is_match(parts[0]) {
        return Err(SourceError::unavailable(
            "Filekeeper returned an invalid file identity",
        ));
    }
    let file_id = parts[0];
    // Filekeeper/WPS redirects `/code` to `/download` and expects the file_code
    // cookie set by that first response. Carrying it explicitly also keeps
    // concurrent resolutions on the shared client isolated from each other.
    let file_cookie = HeaderValue::from_str(&format!("file_code={file_id}"))
        .map_err(|_| SourceError::unavailable("Filekeeper returned an invalid file identity"))?;

    let mut get_opts =
        RequestOptions::metadata(source_name, config.url_policy(&config.filekeeper_hosts));
    get_opts.headers.insert(COOKIE, file_cookie.clone());
    get_opts.cancel = cancel.cloned();
    let resp = client
        .send(Method::GET, host_url.as_str(), get_opts)
        .await?;
    let download_page = config.validate_url(resp.url.as_str(), &config.filekeeper_hosts)?;
    let expected_fk_host = config
        .filekeeper_hosts
        .first()
        .map(String::as_str)
        .unwrap_or("filekeeper.net");
    if download_page.host_str() != Some(expected_fk_host) || download_page.path() != "/download" {
        return Err(SourceError::unavailable(
            "Filekeeper did not present its download form",
        ));
    }

    let body = resp.text();
    let (data_rand, data_referer, data_method, seconds) = {
        let doc = Html::parse_document(&body);
        let Some(form) = doc.select(&FILEKEEPER_FORM_SELECTOR).next() else {
            return Err(SourceError::unavailable(
                "Filekeeper download form is unavailable",
            ));
        };
        let attrs = form.value();
        if attrs.attr("data-has-password") != Some("false")
            || attrs.attr("data-has-captcha") != Some("false")
            || document_has_challenge_or_password(&doc)
        {
            return Err(SourceError::unavailable(
                "Filekeeper requires a password or CAPTCHA; automatic resolution is unsupported",
            ));
        }
        if attrs.attr("data-code") != Some(file_id) {
            return Err(SourceError::unavailable("Filekeeper file identity changed"));
        }
        let countdown = attrs.attr("data-countdown").unwrap_or("");
        if countdown.is_empty() || !countdown.bytes().all(|b| b.is_ascii_digit()) {
            return Err(SourceError::unavailable(
                "Filekeeper has an unsupported countdown",
            ));
        }
        let seconds: u64 = countdown
            .parse()
            .map_err(|_| SourceError::unavailable("Filekeeper has an unsupported countdown"))?;
        if seconds > 60 {
            return Err(SourceError::unavailable(
                "Filekeeper has an unsupported countdown",
            ));
        }
        (
            attrs.attr("data-rand").unwrap_or("").to_string(),
            attrs.attr("data-referer").unwrap_or("").to_string(),
            attrs
                .attr("data-method")
                .filter(|s| !s.is_empty())
                .unwrap_or("Free download")
                .to_string(),
            seconds,
        )
    };

    if config.skip_countdown_sleep {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(SourceError::cancelled_default());
        }
    } else if seconds > 0 {
        sleep_or_cancel(Duration::from_secs(seconds), cancel).await?;
    }

    let mut post_opts =
        RequestOptions::metadata(source_name, config.url_policy(&config.filekeeper_hosts))
            .follow_redirects(false)
            .require_html(false);
    post_opts.headers.insert(COOKIE, file_cookie);
    post_opts.cancel = cancel.cloned();
    if let Ok(v) = HeaderValue::from_str(download_page.as_str()) {
        post_opts.headers.insert(REFERER, v);
    }
    post_opts.form = Some(vec![
        ("op".to_string(), "download2".to_string()),
        ("id".to_string(), file_id.to_string()),
        ("rand".to_string(), data_rand),
        ("referer".to_string(), data_referer),
        ("method_free".to_string(), data_method),
        ("down_direct".to_string(), "1".to_string()),
    ]);

    let result = client
        .send(Method::POST, download_page.as_str(), post_opts)
        .await?;
    let location = result.header("location").unwrap_or("");
    if result.status != StatusCode::FOUND || location.is_empty() {
        return Err(SourceError::unavailable(
            "Filekeeper did not issue a direct download redirect",
        ));
    }
    let direct = config.validate_url(location, &config.filekeeper_direct_hosts)?;
    if !FILEKEEPER_DIRECT_PATH_RE.is_match(direct.path()) {
        return Err(SourceError::unavailable(
            "Filekeeper returned an unsupported download URL",
        ));
    }

    let mut head_opts = RequestOptions::metadata(
        source_name,
        config.url_policy(&config.filekeeper_direct_hosts),
    )
    .require_html(false);
    head_opts.cancel = cancel.cloned();
    let metadata = client
        .send(Method::HEAD, direct.as_str(), head_opts)
        .await?;
    if metadata.status != StatusCode::OK {
        return Err(SourceError::unavailable(
            "Filekeeper direct download is unavailable",
        ));
    }

    let mut actual_filename = metadata
        .header_lossy("content-disposition")
        .and_then(|value| content_disposition_filename(&value));
    if actual_filename.is_none() {
        let basename = percent_decode_str(
            direct
                .path()
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or(""),
        )
        .decode_utf8_lossy()
        .into_owned();
        let suffix = Path::new(&basename)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{}", e.to_ascii_lowercase()))
            .unwrap_or_default();
        if PAYLOAD_SUFFIXES.contains(&suffix.as_str()) {
            actual_filename = Some(basename);
        }
    }

    let Some(actual_filename) = actual_filename.filter(|s| !s.is_empty()) else {
        return Err(SourceError::unavailable(
            "Filekeeper direct download has no filename identity",
        ));
    };
    validate_candidate_filename(&actual_filename)?;

    if !filename.is_empty() {
        let actual_norm = SEPARATOR_RUN_RE
            .replace_all(
                &percent_decode_str(&actual_filename).decode_utf8_lossy(),
                " ",
            )
            .to_lowercase();
        let expected_norm = SEPARATOR_RUN_RE.replace_all(filename, " ").to_lowercase();
        if actual_norm != expected_norm {
            return Err(SourceError::unavailable(
                "Filekeeper direct download filename does not match the base game",
            ));
        }
    } else if !expected_title.is_some_and(|t| filename_matcher(&actual_filename, t)) {
        return Err(SourceError::unavailable(
            "Filekeeper direct download filename does not match the base game",
        ));
    }

    let expected_size = metadata
        .header("content-length")
        .and_then(parse_positive_int);

    ResolvedLink {
        url: direct.to_string(),
        filename: if !filename.is_empty() {
            filename.to_string()
        } else {
            actual_filename
        },
        expected_size,
        game_page: game_page.to_string(),
        host_page: host_page.to_string(),
    }
    .into_candidate(source_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HostRateLimiter;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn loopback_config() -> HostResolverConfig {
        HostResolverConfig {
            allow_http: true,
            buzzheavier_hosts: vec!["127.0.0.1".to_string()],
            mediafire_hosts: vec!["127.0.0.1".to_string()],
            mediafire_require_download_subdomain: false,
            buffdrive_hosts: vec!["127.0.0.1".to_string()],
            buffdrive_direct_hosts: vec!["127.0.0.1".to_string()],
            filekeeper_hosts: vec!["127.0.0.1".to_string()],
            filekeeper_direct_hosts: vec!["127.0.0.1".to_string()],
            skip_countdown_sleep: true,
        }
    }

    fn fast_client() -> HttpClient {
        let limiter = Arc::new(HostRateLimiter::new(Duration::ZERO));
        HttpClient::with_config(Duration::from_secs(5), limiter).unwrap()
    }

    async fn spawn_mock_server<F>(handler: F) -> String
    where
        F: Fn(&str, &str, &str) -> String + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first_line = raw.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");
                    let resp = handler(method, path, &raw);
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    #[test]
    fn rejects_gofile_and_datanodes() {
        let err = reject_unsupported_host_url("https://gofile.io/d/abc123").unwrap_err();
        assert!(err.message.contains("GoFile"));
        assert!(!err.retryable);

        let err2 = reject_unsupported_host_url("https://datanodes.to/xyz999").unwrap_err();
        assert!(err2.message.contains("Datanodes"));
        assert!(!err2.retryable);
    }

    #[test]
    fn detects_turnstile_recaptcha_and_password_inputs() {
        assert!(has_challenge_or_password(
            r#"<html><body><div class="cf-turnstile"></div></body></html>"#
        ));
        assert!(has_challenge_or_password(
            r#"<html><body><div class="g-recaptcha"></div></body></html>"#
        ));
        assert!(has_challenge_or_password(
            r#"<html><body><input type="password" name="pw"></body></html>"#
        ));
        assert!(!has_challenge_or_password(
            r#"<html><body><input type="text" name="q"></body></html>"#
        ));
    }

    #[test]
    fn title_and_filename_matching_and_validation() {
        assert_eq!(
            clean_title("Super Mario Wonder Switch NSP Free"),
            "Super Mario Wonder"
        );
        assert!(filename_matches_title(
            "Super Mario Wonder [010015100B514000][v0].nsp",
            "Super Mario Wonder"
        ));
        assert!(filename_matches_title(
            "UFC_5_PS5_PPSA00001.pkg",
            "EA Sports UFC 5"
        ));
        assert!(validate_candidate_filename("Game.nsp").is_ok());
        assert!(validate_candidate_filename("Game_Update_v1.2.nsp").is_err());
        assert!(validate_candidate_filename("Game.part1.rar").is_err());
        assert!(validate_candidate_filename("../evil.nsp").is_err());
        assert!(validate_candidate_filename("readme.txt").is_err());
    }

    #[tokio::test]
    async fn resolves_buzzheavier_via_mock_server() {
        let base_holder = Arc::new(std::sync::Mutex::new(String::new()));
        let bh = Arc::clone(&base_holder);
        let base = spawn_mock_server(move |method, path, raw| {
            let base = bh.lock().unwrap().clone();
            match (method, path) {
                ("GET", "/abc123") => {
                    let body = r#"<html><head><title>Zelda%20Tears.nsp</title></head><body><a class="download-btn" hx-get="/abc123/download">Download</a></body></html>"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                }
                ("GET", "/abc123/download") => {
                    assert!(raw.to_ascii_lowercase().contains("hx-request: true"));
                    format!(
                        "HTTP/1.1 204 No Content\r\nHX-Redirect: {base}/cdn/Zelda.nsp\r\nConnection: close\r\n\r\n"
                    )
                }
                _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string(),
            }
        })
        .await;
        *base_holder.lock().unwrap() = base.clone();

        let client = fast_client();
        let cand = resolve_buzzheavier_with_config(
            &client,
            &loopback_config(),
            &format!("{base}/abc123"),
            "https://example.invalid/game",
            "romsim",
            |_| Ok(()),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(cand.filename, "Zelda Tears.nsp");
        assert_eq!(cand.url, format!("{base}/cdn/Zelda.nsp"));
        assert_eq!(cand.source, "romsim");
    }

    #[tokio::test]
    async fn resolves_mediafire_via_mock_server() {
        let base_holder = Arc::new(std::sync::Mutex::new(String::new()));
        let bh = Arc::clone(&base_holder);
        let base = spawn_mock_server(move |method, path, _raw| {
            let base = bh.lock().unwrap().clone();
            match (method, path) {
                ("GET", "/file/mf12345/game.zip/file") => {
                    let body = format!(
                        r#"<html><body><a href="{base}/dl/mf12345/Metroid.zip">Download</a></body></html>"#
                    );
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                }
                ("HEAD", "/dl/mf12345/Metroid.zip") => {
                    "HTTP/1.1 200 OK\r\nContent-Disposition: attachment; filename=\"Metroid Prime.zip\"\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n"
                        .to_string()
                }
                _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string(),
            }
        })
        .await;
        *base_holder.lock().unwrap() = base.clone();

        let client = fast_client();
        let cand = resolve_mediafire_with_config(
            &client,
            &loopback_config(),
            &format!("{base}/file/mf12345/game.zip/file"),
            "romsim",
            None,
        )
        .await
        .unwrap();
        assert_eq!(cand.filename, "Metroid Prime.zip");
        assert_eq!(cand.expected_size, Some(4096));
    }

    #[tokio::test]
    async fn resolves_buffdrive_via_mock_server() {
        let base_holder = Arc::new(std::sync::Mutex::new(String::new()));
        let bh = Arc::clone(&base_holder);
        let base = spawn_mock_server(move |method, path, raw| {
            let base = bh.lock().unwrap().clone();
            match (method, path) {
                ("GET", "/bd999") => {
                    let body = format!(
                        r#"<html><head><title>Mario Kart 8.nsp - BUFFDRIVE</title></head><body><button onclick="window.location='{base}/bd999?pt=tok123'; return false;">DL</button></body></html>"#
                    );
                    format!(
                        "HTTP/1.1 200 OK\r\nSet-Cookie: filehosting=abc; Path=/\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                }
                ("GET", "/bd999?pt=tok123")
                    if raw.to_ascii_lowercase().contains("cookie: filehosting=abc") =>
                {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: {base}/files/MarioKart8.nsp\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                }
                _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string(),
            }
        })
        .await;
        *base_holder.lock().unwrap() = base.clone();

        let client = fast_client();
        let cand = resolve_buffdrive_with_config(
            &client,
            &loopback_config(),
            &format!("{base}/bd999"),
            "https://example.invalid/game",
            "romsim",
            |_| Ok(()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(cand.filename, "Mario Kart 8.nsp");
        assert_eq!(cand.url, format!("{base}/files/MarioKart8.nsp"));
    }

    #[tokio::test]
    async fn resolves_filekeeper_and_rejects_turnstile_challenge() {
        let base_holder = Arc::new(std::sync::Mutex::new(String::new()));
        let bh = Arc::clone(&base_holder);
        let base = spawn_mock_server(move |method, path, raw| {
            let base = bh.lock().unwrap().clone();
            let has_cookie = raw.to_ascii_lowercase().contains("cookie: file_code=fk123");
            match (method, path) {
                ("GET", "/fk123/Hollow_Knight.nsp") => format!(
                    "HTTP/1.1 302 Found\r\nLocation: {base}/download\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ),
                ("GET", "/download") if has_cookie => {
                    let body = r#"<html><body><div id="download-countdown" data-has-password="false" data-has-captcha="false" data-code="fk123" data-countdown="5" data-rand="r1" data-referer="" data-method="Free download"></div></body></html>"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                }
                ("POST", "/download") if has_cookie => format!(
                    "HTTP/1.1 302 Found\r\nLocation: {base}/f/tok1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ),
                ("HEAD", "/f/tok1") => {
                    "HTTP/1.1 200 OK\r\nContent-Disposition: attachment; filename=\"Pokémon™ Hollow Knight.nsp\"\r\nContent-Length: 8192\r\nConnection: close\r\n\r\n"
                        .to_string()
                }
                ("GET", "/fkbad") => format!(
                    "HTTP/1.1 302 Found\r\nLocation: {base}/download-cf\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ),
                ("GET", "/fkcaptcha") => format!(
                    "HTTP/1.1 302 Found\r\nLocation: {base}/download?c=1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ),
                ("GET", "/download?c=1") => {
                    let body = r#"<html><body><div id="download-countdown" data-has-password="false" data-has-captcha="false" data-code="fkcaptcha" data-countdown="0"></div><div class="cf-turnstile"></div></body></html>"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                }
                _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string(),
            }
        })
        .await;
        *base_holder.lock().unwrap() = base.clone();

        let client = fast_client();
        let cand = resolve_filekeeper_with_config(
            &client,
            &loopback_config(),
            &format!("{base}/fk123/Hollow_Knight.nsp"),
            "",
            "https://example.invalid/game",
            "romslab",
            Some("Pokémon™ Hollow Knight"),
            filename_matches_title,
            None,
        )
        .await
        .unwrap();
        assert_eq!(cand.filename, "Pokémon™ Hollow Knight.nsp");
        assert_eq!(cand.expected_size, Some(8192));

        let err = resolve_filekeeper_with_config(
            &client,
            &loopback_config(),
            &format!("{base}/fkcaptcha"),
            "",
            "https://example.invalid/game",
            "romslab",
            Some("Hollow Knight"),
            filename_matches_title,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.message.contains("CAPTCHA"));
    }
}
