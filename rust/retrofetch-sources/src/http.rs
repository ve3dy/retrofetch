//! Shared HTTP client, per-host rate limiter & circuit breaker, redirect security,
//! metadata body caps, Cloudflare challenge detection, and optional Chrome impersonation.

use std::collections::HashMap;
#[cfg(feature = "impersonate")]
use std::sync::OnceLock;
use std::sync::{Arc, LazyLock, Mutex, Once};
use std::time::{Duration, Instant};

use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, StatusCode};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::types::{SourceError, SourceResult};

pub const USER_AGENT: &str = concat!(
    "retrofetch/",
    env!("CARGO_PKG_VERSION"),
    " (+https://gitlab.com/ve3dy/retrofetch)"
);

pub const DEFAULT_MIN_HOST_INTERVAL: Duration = Duration::from_millis(100);
pub const CIRCUIT_BREAKER_THRESHOLD: u32 = 5;
pub const CIRCUIT_BREAKER_COOLDOWN: Duration = Duration::from_secs(60);
pub const MAX_METADATA_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_METADATA_REDIRECTS: usize = 6;

pub const CF_CHALLENGE_MARKERS: &[&str] =
    &["Just a moment", "cf-browser-verification", "cf_chl_opt"];

static CRYPTO_PROVIDER_INIT: Once = Once::new();

/// Install the `ring` rustls crypto provider once per process.
#[allow(deprecated)]
pub fn ensure_crypto_provider() {
    CRYPTO_PROVIDER_INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Detect common Cloudflare / bot-interstitial challenge markers in an HTML body.
pub fn is_cloudflare_challenge(body: &str) -> bool {
    CF_CHALLENGE_MARKERS
        .iter()
        .any(|marker| body.contains(marker))
}

/// Session-scoped source health tracker (marks a source dead after 5 consecutive failures).
#[derive(Debug, Default)]
pub struct SourceHealthRegistry {
    inner: Mutex<HashMap<String, SourceHealthState>>,
}

#[derive(Debug, Default, Clone, Copy)]
struct SourceHealthState {
    consecutive_failures: u32,
    dead: bool,
}

impl SourceHealthRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_failure(&self, source_name: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let state = guard.entry(source_name.to_string()).or_default();
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        if state.consecutive_failures >= CIRCUIT_BREAKER_THRESHOLD {
            state.dead = true;
        }
    }

    pub fn record_success(&self, source_name: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let state = guard.entry(source_name.to_string()).or_default();
        state.consecutive_failures = 0;
    }

    pub fn is_dead(&self, source_name: &str) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(source_name).map(|s| s.dead).unwrap_or(false)
    }

    pub fn reset(&self, source_name: Option<&str>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match source_name {
            Some(name) => {
                guard.remove(name);
            }
            None => guard.clear(),
        }
    }
}

/// Return true if `host` matches any entry in `allowed_hosts` (exact or subdomain, case-insensitive).
pub fn host_matches(host: &str, allowed_hosts: &[&str]) -> bool {
    let lowered = host.to_ascii_lowercase();
    allowed_hosts.iter().any(|allowed| {
        if allowed.is_empty() {
            return false;
        }
        let allowed_lc = allowed.to_ascii_lowercase();
        lowered == allowed_lc
            || (lowered.len() > allowed_lc.len()
                && lowered.ends_with(&allowed_lc)
                && lowered.as_bytes()[lowered.len() - allowed_lc.len() - 1] == b'.')
    })
}

/// Strict HTTPS host allowlist validator matching Python's `checked_url`.
pub fn checked_url(raw_url: &str, allowed_hosts: &[&str]) -> SourceResult<Url> {
    let stripped = raw_url.trim();
    if raw_url.bytes().any(|b| b < 32) {
        return Err(SourceError::permanent(
            "archive returned an unsupported or unsafe URL",
        ));
    }
    let parsed = Url::parse(stripped)
        .map_err(|_| SourceError::permanent("archive returned an unsupported or unsafe URL"))?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let port_ok = matches!(parsed.port(), None | Some(443) | Some(8443));
    let valid = parsed.scheme() == "https"
        && port_ok
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.fragment().is_none()
        && host_matches(&host, allowed_hosts);
    if !valid {
        return Err(SourceError::permanent(
            "archive returned an unsupported or unsafe URL",
        ));
    }
    Ok(parsed)
}

/// URL validation policy enforced on initial request URLs and every redirect hop.
#[derive(Debug, Clone, Default)]
pub enum UrlPolicy {
    /// Strict HTTPS + port (443/8443) + host allowlist (`checked_url`).
    StrictHttps(Vec<String>),
    /// Allow `http` or `https` (any port) for explicitly listed hosts (e.g. local loopback tests).
    AllowHttpForHosts(Vec<String>),
    /// Allow any `http` or `https` host.
    #[default]
    Unrestricted,
}

impl UrlPolicy {
    pub fn validate(&self, raw_url: &str) -> SourceResult<Url> {
        let stripped = raw_url.trim();
        if raw_url.bytes().any(|b| b < 32) {
            return Err(SourceError::permanent(
                "archive returned an unsupported or unsafe URL",
            ));
        }
        match self {
            Self::StrictHttps(hosts) => {
                let refs: Vec<&str> = hosts.iter().map(String::as_str).collect();
                checked_url(raw_url, &refs)
            }
            Self::AllowHttpForHosts(hosts) => {
                let parsed = Url::parse(stripped).map_err(|_| {
                    SourceError::permanent("archive returned an unsupported or unsafe URL")
                })?;
                let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
                let refs: Vec<&str> = hosts.iter().map(String::as_str).collect();
                let valid = matches!(parsed.scheme(), "http" | "https")
                    && parsed.username().is_empty()
                    && parsed.password().is_none()
                    && parsed.fragment().is_none()
                    && host_matches(&host, &refs);
                if !valid {
                    return Err(SourceError::permanent(
                        "archive returned an unsupported or unsafe URL",
                    ));
                }
                Ok(parsed)
            }
            Self::Unrestricted => {
                let parsed = Url::parse(stripped).map_err(|_| {
                    SourceError::permanent("archive returned an unsupported or unsafe URL")
                })?;
                if !matches!(parsed.scheme(), "http" | "https") {
                    return Err(SourceError::permanent(
                        "archive returned an unsupported or unsafe URL",
                    ));
                }
                Ok(parsed)
            }
        }
    }
}

#[derive(Debug, Default)]
struct HostSlotState {
    last_request: Option<Instant>,
    failures: u32,
    circuit_until: Option<Instant>,
}

/// Per-host request pacing (`0.10s` default) and circuit breaker (`5x 403/429` -> `60s`).
#[derive(Debug)]
pub struct HostRateLimiter {
    min_interval: Duration,
    circuit_threshold: u32,
    circuit_cooldown: Duration,
    hosts: Mutex<HashMap<String, HostSlotState>>,
}

impl Default for HostRateLimiter {
    fn default() -> Self {
        Self::new(DEFAULT_MIN_HOST_INTERVAL)
    }
}

impl HostRateLimiter {
    pub fn new(min_interval: Duration) -> Self {
        Self::with_circuit(
            min_interval,
            CIRCUIT_BREAKER_THRESHOLD,
            CIRCUIT_BREAKER_COOLDOWN,
        )
    }

    pub fn with_circuit(
        min_interval: Duration,
        circuit_threshold: u32,
        circuit_cooldown: Duration,
    ) -> Self {
        Self {
            min_interval,
            circuit_threshold,
            circuit_cooldown,
            hosts: Mutex::new(HashMap::new()),
        }
    }

    fn host_key(url: &str) -> Option<String> {
        let parsed = Url::parse(url).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        match parsed.port() {
            Some(port) => Some(format!("{host}:{port}")),
            None => Some(host),
        }
    }

    /// Wait until the next request slot for the host in `url`, failing fast if
    /// the host's circuit breaker is open or `cancel` is triggered.
    pub async fn wait_for_slot(
        &self,
        url: &str,
        source_name: &str,
        cancel: Option<&CancellationToken>,
        check_circuit: bool,
    ) -> SourceResult<()> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(SourceError::cancelled_default());
        }
        let Some(host) = Self::host_key(url) else {
            return Ok(());
        };

        let wait_for = {
            let mut guard = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let entry = guard.entry(host).or_default();
            if check_circuit
                && let Some(until) = entry.circuit_until
                && now < until
            {
                let remaining = until.saturating_duration_since(now).as_secs_f64();
                return Err(SourceError::unavailable(format!(
                    "{source_name} host circuit open for {remaining:.1}s"
                )));
            }
            let scheduled = match entry.last_request {
                Some(last) => {
                    let earliest = last + self.min_interval;
                    if earliest > now { earliest } else { now }
                }
                None => now,
            };
            let delay = scheduled.saturating_duration_since(now);
            entry.last_request = Some(scheduled);
            delay
        };

        if !wait_for.is_zero() {
            sleep_or_cancel(wait_for, cancel).await?;
        }
        Ok(())
    }

    /// Record an HTTP status code for `url`, tripping the circuit breaker after
    /// `circuit_threshold` consecutive 403/429 responses and resetting on `< 400`.
    pub fn record_status(&self, url: &str, status_code: u16) {
        let Some(host) = Self::host_key(url) else {
            return;
        };
        let mut guard = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(host).or_default();
        if status_code == 403 || status_code == 429 {
            entry.failures = entry.failures.saturating_add(1);
            if entry.failures >= self.circuit_threshold {
                entry.circuit_until = Some(Instant::now() + self.circuit_cooldown);
            }
            return;
        }
        if status_code < 400 {
            entry.failures = 0;
            entry.circuit_until = None;
        }
    }

    /// Check whether the host's circuit breaker is currently open.
    pub fn is_circuit_open(&self, url: &str) -> bool {
        let Some(host) = Self::host_key(url) else {
            return false;
        };
        let guard = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&host)
            .and_then(|entry| entry.circuit_until)
            .is_some_and(|until| Instant::now() < until)
    }

    pub fn reset(&self) {
        let mut guard = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }
}

static DEFAULT_RATE_LIMITER: LazyLock<Arc<HostRateLimiter>> =
    LazyLock::new(|| Arc::new(HostRateLimiter::default()));

/// Process-wide default `HostRateLimiter` (`0.10s` per host, 5x 403/429 -> 60s).
pub fn default_rate_limiter() -> &'static Arc<HostRateLimiter> {
    &DEFAULT_RATE_LIMITER
}

/// Sleep for `duration`, returning `SourceError::cancelled_default()` immediately
/// if `cancel` is triggered.
pub async fn sleep_or_cancel(
    duration: Duration,
    cancel: Option<&CancellationToken>,
) -> SourceResult<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(SourceError::cancelled_default());
    }
    if duration.is_zero() {
        return Ok(());
    }
    match cancel {
        Some(token) => {
            tokio::select! {
                _ = token.cancelled() => Err(SourceError::cancelled_default()),
                _ = tokio::time::sleep(duration) => Ok(()),
            }
        }
        None => {
            tokio::time::sleep(duration).await;
            Ok(())
        }
    }
}

/// Buffered HTTP response returned by `HttpClient::send`.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub url: Url,
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    /// Read a header as text, decoding raw UTF-8 bytes that `HeaderValue::to_str` rejects.
    pub fn header_lossy(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
    }
}

/// Per-request configuration for `HttpClient::send`.
#[derive(Debug, Clone)]
pub struct RequestOptions {
    pub headers: HeaderMap,
    pub form: Option<Vec<(String, String)>>,
    pub follow_redirects: bool,
    pub max_redirects: usize,
    pub max_body_bytes: Option<usize>,
    pub require_html: bool,
    pub detect_cloudflare: bool,
    pub source_name: String,
    pub check_circuit: bool,
    pub policy: UrlPolicy,
    pub cancel: Option<CancellationToken>,
    pub timeout: Option<Duration>,
}

impl Default for RequestOptions {
    fn default() -> Self {
        Self {
            headers: HeaderMap::new(),
            form: None,
            follow_redirects: true,
            max_redirects: MAX_METADATA_REDIRECTS,
            max_body_bytes: Some(MAX_METADATA_BYTES),
            require_html: false,
            detect_cloudflare: true,
            source_name: "http".to_string(),
            check_circuit: true,
            policy: UrlPolicy::Unrestricted,
            cancel: None,
            timeout: None,
        }
    }
}

impl RequestOptions {
    pub fn metadata(source_name: impl Into<String>, policy: UrlPolicy) -> Self {
        Self {
            source_name: source_name.into(),
            policy,
            require_html: true,
            detect_cloudflare: true,
            max_body_bytes: Some(MAX_METADATA_BYTES),
            ..Self::default()
        }
    }

    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.insert(name, value);
        self
    }

    pub fn follow_redirects(mut self, follow: bool) -> Self {
        self.follow_redirects = follow;
        self
    }

    pub fn require_html(mut self, require: bool) -> Self {
        self.require_html = require;
        self
    }

    pub fn max_body_bytes(mut self, cap: Option<usize>) -> Self {
        self.max_body_bytes = cap;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

/// Shared HTTP client with ring TLS, manual redirect security, per-host pacing,
/// streaming metadata body caps, and Cloudflare challenge detection.
#[derive(Debug, Clone)]
pub struct HttpClient {
    client: reqwest::Client,
    default_timeout: Duration,
    rate_limiter: Arc<HostRateLimiter>,
    #[cfg(feature = "impersonate")]
    impersonate: Arc<OnceLock<Option<ImpersonateClient>>>,
}

impl HttpClient {
    /// Build a new `HttpClient` with default timeout (`60s`) and the global rate limiter.
    pub fn new() -> SourceResult<Self> {
        Self::with_config(Duration::from_secs(60), Arc::clone(default_rate_limiter()))
    }

    /// Build a new `HttpClient` with an explicit timeout and rate limiter.
    pub fn with_config(
        timeout: Duration,
        rate_limiter: Arc<HostRateLimiter>,
    ) -> SourceResult<Self> {
        ensure_crypto_provider();
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            // Keep the total timeout per metadata request, not on the client:
            // streamed downloads through `inner()` can take longer than the
            // metadata timeout while still making progress.
            .connect_timeout(timeout)
            .read_timeout(timeout)
            .pool_max_idle_per_host(10)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| SourceError::unavailable("failed to initialize HTTP client"))?;
        Ok(Self {
            client,
            default_timeout: timeout,
            rate_limiter,
            #[cfg(feature = "impersonate")]
            impersonate: Arc::new(OnceLock::new()),
        })
    }

    pub fn inner(&self) -> &reqwest::Client {
        &self.client
    }

    pub fn rate_limiter(&self) -> &Arc<HostRateLimiter> {
        &self.rate_limiter
    }

    /// Execute an HTTP request with manual redirect validation, cross-host sensitive
    /// header stripping (`Authorization`, `Proxy-Authorization`, `Cookie`), rate
    /// limiting, streaming body size capping, and Cloudflare challenge detection.
    ///
    /// With the `impersonate` feature, a Cloudflare challenge or 403/503 response is
    /// retried through the browser-TLS client.
    pub async fn send(
        &self,
        method: Method,
        url: &str,
        opts: RequestOptions,
    ) -> SourceResult<HttpResponse> {
        #[cfg(feature = "impersonate")]
        {
            let retry_method = method.clone();
            let retry_opts = opts.clone();
            let err = match self.send_reqwest(method, url, opts).await {
                Ok(resp) => return Ok(resp),
                Err(err) => err,
            };
            if err.cloudflare_blocked
                || err.message.ends_with(" HTTP 403")
                || err.message.ends_with(" HTTP 503")
            {
                return self.send_impersonated(retry_method, url, retry_opts).await;
            }
            Err(err)
        }
        #[cfg(not(feature = "impersonate"))]
        {
            self.send_reqwest(method, url, opts).await
        }
    }

    #[cfg(feature = "impersonate")]
    fn impersonate_client(&self) -> SourceResult<&ImpersonateClient> {
        let timeout = self.default_timeout;
        self.impersonate
            .get_or_init(|| ImpersonateClient::chrome149(timeout).ok())
            .as_ref()
            .ok_or_else(|| SourceError::unavailable("failed to initialize impersonate client"))
    }

    #[cfg(feature = "impersonate")]
    async fn send_impersonated(
        &self,
        method: Method,
        url: &str,
        opts: RequestOptions,
    ) -> SourceResult<HttpResponse> {
        let client = self.impersonate_client()?;
        let mut current_url = opts.policy.validate(url)?;
        let mut current_method = method;
        let mut current_headers = opts.headers;
        let mut current_form = opts.form;

        let max_hops = opts.max_redirects.max(1);
        for _ in 0..max_hops {
            if opts
                .cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(SourceError::cancelled_default());
            }

            current_url = opts.policy.validate(current_url.as_str())?;
            self.rate_limiter
                .wait_for_slot(
                    current_url.as_str(),
                    &opts.source_name,
                    opts.cancel.as_ref(),
                    opts.check_circuit,
                )
                .await?;

            let mut req = client
                .inner()
                .request(current_method.clone(), current_url.as_str())
                .headers(current_headers.clone());
            if let Some(form) = &current_form {
                let encoded = url::form_urlencoded::Serializer::new(String::new())
                    .extend_pairs(form.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                    .finish();
                req = req
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(encoded);
            }

            let resp = req.send().await.map_err(|_| {
                SourceError::unavailable(format!(
                    "{} impersonated request failed",
                    opts.source_name
                ))
            })?;
            let status = resp.status();
            let headers = resp.headers().clone();
            self.rate_limiter
                .record_status(current_url.as_str(), status.as_u16());

            let is_redirect = matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308);
            if is_redirect && opts.follow_redirects {
                let location = headers
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        SourceError::permanent(format!(
                            "{} redirect has no destination",
                            opts.source_name
                        ))
                    })?;
                let next_raw = current_url.join(location).map_err(|_| {
                    SourceError::permanent("archive returned an unsupported or unsafe URL")
                })?;
                let next_url = opts.policy.validate(next_raw.as_str())?;
                if is_cross_origin(&current_url, &next_url) {
                    strip_sensitive_headers(&mut current_headers);
                }
                if status == StatusCode::SEE_OTHER
                    || (current_method == Method::POST
                        && matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND))
                {
                    current_method = Method::GET;
                    current_form = None;
                }
                current_url = next_url;
                continue;
            }
            if is_redirect && !opts.follow_redirects {
                return Ok(HttpResponse {
                    url: current_url,
                    status,
                    headers,
                    body: Vec::new(),
                });
            }

            let expect_body = current_method != Method::HEAD && status != StatusCode::NO_CONTENT;
            let mut body = Vec::new();
            if expect_body {
                if opts.require_html {
                    let ct = headers
                        .get(header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if !ct.contains("text/html") {
                        return Err(SourceError::permanent(format!(
                            "{} expected an HTML metadata page",
                            opts.source_name
                        )));
                    }
                }
                if let Some(cap) = opts.max_body_bytes
                    && resp.content_length().is_some_and(|len| len > cap as u64)
                {
                    return Err(SourceError::permanent(format!(
                        "{} metadata page is too large",
                        opts.source_name
                    )));
                }
                let bytes = resp.bytes().await.map_err(|_| {
                    SourceError::unavailable(format!(
                        "{} impersonated body read failed",
                        opts.source_name
                    ))
                })?;
                if let Some(cap) = opts.max_body_bytes
                    && bytes.len() > cap
                {
                    return Err(SourceError::permanent(format!(
                        "{} metadata page is too large",
                        opts.source_name
                    )));
                }
                body = bytes.to_vec();
            }

            if opts.detect_cloudflare && expect_body {
                let text = String::from_utf8_lossy(&body);
                if is_cloudflare_challenge(&text) {
                    return Err(SourceError::cloudflare_blocked(format!(
                        "{} requires an interactive Cloudflare challenge",
                        opts.source_name
                    )));
                }
            }

            if status.is_client_error() || status.is_server_error() {
                let retry_after = parse_retry_after(&headers);
                let retryable = status == StatusCode::REQUEST_TIMEOUT
                    || status == StatusCode::TOO_MANY_REQUESTS
                    || status.is_server_error();
                return Err(SourceError {
                    message: format!("{} HTTP {}", opts.source_name, status.as_u16()),
                    retryable,
                    retry_after,
                    cancelled: false,
                    cloudflare_blocked: false,
                });
            }

            return Ok(HttpResponse {
                url: current_url,
                status,
                headers,
                body,
            });
        }

        Err(SourceError::permanent(format!(
            "{} too many metadata redirects",
            opts.source_name
        )))
    }

    async fn send_reqwest(
        &self,
        method: Method,
        url: &str,
        opts: RequestOptions,
    ) -> SourceResult<HttpResponse> {
        let mut current_url = opts.policy.validate(url)?;
        let mut current_method = method;
        let mut current_headers = opts.headers;
        let mut current_form = opts.form;

        let max_hops = opts.max_redirects.max(1);
        for _ in 0..max_hops {
            if opts
                .cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(SourceError::cancelled_default());
            }

            current_url = opts.policy.validate(current_url.as_str())?;
            self.rate_limiter
                .wait_for_slot(
                    current_url.as_str(),
                    &opts.source_name,
                    opts.cancel.as_ref(),
                    opts.check_circuit,
                )
                .await?;

            let mut req = self
                .client
                .request(current_method.clone(), current_url.clone())
                .headers(current_headers.clone());
            req = req.timeout(opts.timeout.unwrap_or(self.default_timeout));
            if let Some(form) = &current_form {
                let encoded = url::form_urlencoded::Serializer::new(String::new())
                    .extend_pairs(form.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                    .finish();
                req = req
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(encoded);
            }

            let mut resp = req.send().await.map_err(|err| {
                let kind = if err.is_timeout() {
                    "timeout"
                } else if err.is_connect() {
                    "connect"
                } else {
                    "transport"
                };
                SourceError::unavailable(format!(
                    "{} HTTP request failed ({kind})",
                    opts.source_name
                ))
            })?;

            let status = resp.status();
            let headers = resp.headers().clone();
            self.rate_limiter
                .record_status(current_url.as_str(), status.as_u16());

            let is_redirect = matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308);

            if is_redirect && opts.follow_redirects {
                let location = headers
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        SourceError::permanent(format!(
                            "{} redirect has no destination",
                            opts.source_name
                        ))
                    })?;
                let next_raw = current_url.join(location).map_err(|_| {
                    SourceError::permanent("archive returned an unsupported or unsafe URL")
                })?;
                let next_url = opts.policy.validate(next_raw.as_str())?;

                if is_cross_origin(&current_url, &next_url) {
                    strip_sensitive_headers(&mut current_headers);
                }

                if status == StatusCode::SEE_OTHER
                    || (current_method == Method::POST
                        && matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND))
                {
                    current_method = Method::GET;
                    current_form = None;
                }

                current_url = next_url;
                continue;
            }

            if is_redirect && !opts.follow_redirects {
                return Ok(HttpResponse {
                    url: current_url,
                    status,
                    headers,
                    body: Vec::new(),
                });
            }

            let expect_body = current_method != Method::HEAD && status != StatusCode::NO_CONTENT;
            let mut body = Vec::new();
            if expect_body {
                if opts.require_html {
                    let ct = headers
                        .get(header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if !ct.contains("text/html") {
                        return Err(SourceError::permanent(format!(
                            "{} expected an HTML metadata page",
                            opts.source_name
                        )));
                    }
                }
                if let Some(cap) = opts.max_body_bytes
                    && let Some(declared) = resp.content_length()
                    && declared > cap as u64
                {
                    return Err(SourceError::permanent(format!(
                        "{} metadata page is too large",
                        opts.source_name
                    )));
                }
                while let Some(chunk) = resp.chunk().await.map_err(|_| {
                    SourceError::unavailable(format!("{} HTTP body read failed", opts.source_name))
                })? {
                    if opts
                        .cancel
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(SourceError::cancelled_default());
                    }
                    if let Some(cap) = opts.max_body_bytes
                        && body.len().saturating_add(chunk.len()) > cap
                    {
                        return Err(SourceError::permanent(format!(
                            "{} metadata page is too large",
                            opts.source_name
                        )));
                    }
                    body.extend_from_slice(&chunk);
                }
            }

            if opts.detect_cloudflare && expect_body {
                let text = String::from_utf8_lossy(&body);
                if is_cloudflare_challenge(&text) {
                    return Err(SourceError::cloudflare_blocked(format!(
                        "{} requires an interactive Cloudflare challenge",
                        opts.source_name
                    )));
                }
            }

            if status.is_client_error() || status.is_server_error() {
                let retry_after = parse_retry_after(&headers);
                let retryable = status == StatusCode::REQUEST_TIMEOUT
                    || status == StatusCode::TOO_MANY_REQUESTS
                    || status.is_server_error();
                return Err(SourceError {
                    message: format!("{} HTTP {}", opts.source_name, status.as_u16()),
                    retryable,
                    retry_after,
                    cancelled: false,
                    cloudflare_blocked: false,
                });
            }

            return Ok(HttpResponse {
                url: current_url,
                status,
                headers,
                body,
            });
        }

        Err(SourceError::permanent(format!(
            "{} too many metadata redirects",
            opts.source_name
        )))
    }

    pub async fn get_text(&self, url: &str, opts: RequestOptions) -> SourceResult<String> {
        let resp = self.send(Method::GET, url, opts).await?;
        Ok(resp.text())
    }

    pub async fn head(&self, url: &str, opts: RequestOptions) -> SourceResult<HttpResponse> {
        self.send(Method::HEAD, url, opts).await
    }
}

fn is_cross_origin(from: &Url, to: &Url) -> bool {
    let from_host = from.host_str().map(str::to_ascii_lowercase);
    let to_host = to.host_str().map(str::to_ascii_lowercase);
    from_host != to_host
        || from.port_or_known_default() != to.port_or_known_default()
        || from.scheme() != to.scheme()
}

fn strip_sensitive_headers(headers: &mut HeaderMap) {
    headers.remove(header::AUTHORIZATION);
    headers.remove(header::PROXY_AUTHORIZATION);
    headers.remove(header::COOKIE);
}

fn parse_retry_after(headers: &HeaderMap) -> Option<f64> {
    let raw = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    raw.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

/// Optional browser-TLS impersonating client backed by `wreq 0.16.5` + `Chrome149`.
#[cfg(feature = "impersonate")]
#[derive(Clone)]
pub struct ImpersonateClient {
    client: wreq::Client,
}

#[cfg(feature = "impersonate")]
impl std::fmt::Debug for ImpersonateClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImpersonateClient").finish_non_exhaustive()
    }
}

#[cfg(feature = "impersonate")]
impl ImpersonateClient {
    pub fn chrome149(timeout: Duration) -> SourceResult<Self> {
        let client = wreq::Client::builder()
            .emulation(wreq_util::Profile::Chrome149)
            .cookie_store(true)
            .timeout(timeout)
            .redirect(wreq::redirect::Policy::none())
            .build()
            .map_err(|_| SourceError::unavailable("failed to initialize impersonate client"))?;
        Ok(Self { client })
    }

    pub fn inner(&self) -> &wreq::Client {
        &self.client
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_http_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(String) -> Vec<u8> + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let resp = h(req);
                    let _ = socket.write_all(&resp).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), handle)
    }

    #[test]
    fn checked_url_enforces_https_and_allowlist() {
        assert!(checked_url("https://buzzheavier.com/abc123", &["buzzheavier.com"]).is_ok());
        assert!(checked_url("https://dl.buzzheavier.com/abc123", &["buzzheavier.com"]).is_ok());
        assert!(checked_url("https://buzzheavier.com:8443/abc", &["buzzheavier.com"]).is_ok());

        assert!(checked_url("http://buzzheavier.com/abc", &["buzzheavier.com"]).is_err());
        assert!(checked_url("https://buzzheavier.com:8080/abc", &["buzzheavier.com"]).is_err());
        assert!(
            checked_url(
                "https://user:pass@buzzheavier.com/abc",
                &["buzzheavier.com"]
            )
            .is_err()
        );
        assert!(checked_url("https://buzzheavier.com/abc#frag", &["buzzheavier.com"]).is_err());
        assert!(checked_url("https://buzzheavier.com/abc\n", &["buzzheavier.com"]).is_err());
        assert!(checked_url("https://evilbuzzheavier.com/abc", &["buzzheavier.com"]).is_err());
    }

    #[tokio::test]
    async fn rate_limiter_paces_requests_and_trips_circuit_breaker() {
        let limiter =
            HostRateLimiter::with_circuit(Duration::from_millis(40), 5, Duration::from_secs(60));
        let url = "https://example.test/file";

        let t0 = Instant::now();
        limiter
            .wait_for_slot(url, "test", None, true)
            .await
            .unwrap();
        limiter
            .wait_for_slot(url, "test", None, true)
            .await
            .unwrap();
        assert!(t0.elapsed() >= Duration::from_millis(35));

        for _ in 0..4 {
            limiter.record_status(url, 429);
            assert!(!limiter.is_circuit_open(url));
        }
        limiter.record_status(url, 403);
        assert!(limiter.is_circuit_open(url));

        let err = limiter
            .wait_for_slot(url, "test", None, true)
            .await
            .unwrap_err();
        assert!(err.message.contains("circuit open"));
        assert!(err.retryable);

        limiter.record_status(url, 200);
        assert!(!limiter.is_circuit_open(url));
    }

    #[tokio::test]
    async fn cross_host_redirect_strips_authorization_and_cookie() {
        let seen_headers = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_headers);

        let (target_base, _t_handle) = spawn_http_server(move |req| {
            seen_clone.lock().unwrap().push(req);
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 2\r\n\r\nok".to_vec()
        })
        .await;

        let redirect_location = format!("{target_base}/final");
        let (src_base, _s_handle) = spawn_http_server(move |_| {
            format!(
                "HTTP/1.1 302 Found\r\nLocation: {redirect_location}\r\nContent-Length: 0\r\n\r\n"
            )
            .into_bytes()
        })
        .await;

        let limiter = Arc::new(HostRateLimiter::new(Duration::ZERO));
        let client = HttpClient::with_config(Duration::from_secs(5), limiter).unwrap();
        let opts = RequestOptions {
            policy: UrlPolicy::AllowHttpForHosts(vec!["127.0.0.1".into()]),
            ..RequestOptions::default()
        }
        .with_header(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret-token"),
        )
        .with_header(header::COOKIE, HeaderValue::from_static("session=abc"));

        let resp = client
            .send(Method::GET, &format!("{src_base}/start"), opts)
            .await
            .unwrap();
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(resp.text(), "ok");

        let recorded = seen_headers.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        let lower = recorded[0].to_ascii_lowercase();
        assert!(!lower.contains("authorization:"));
        assert!(!lower.contains("cookie:"));
        assert!(!lower.contains("secret-token"));
    }

    #[tokio::test]
    async fn redirect_to_disallowed_host_is_rejected() {
        let (src_base, _s_handle) = spawn_http_server(|_| {
            b"HTTP/1.1 302 Found\r\nLocation: https://evil.example/steal\r\nContent-Length: 0\r\n\r\n"
                .to_vec()
        })
        .await;

        let limiter = Arc::new(HostRateLimiter::new(Duration::ZERO));
        let client = HttpClient::with_config(Duration::from_secs(5), limiter).unwrap();
        let opts = RequestOptions {
            policy: UrlPolicy::AllowHttpForHosts(vec!["127.0.0.1".into()]),
            ..RequestOptions::default()
        };
        let err = client
            .send(Method::GET, &format!("{src_base}/start"), opts)
            .await
            .unwrap_err();
        assert!(!err.retryable);
        assert!(err.message.contains("unsupported or unsafe URL"));
    }

    #[tokio::test]
    async fn enforces_4mib_streaming_metadata_body_cap_and_cloudflare_detection() {
        let oversized = vec![b'a'; MAX_METADATA_BYTES + 1024];
        let oversized_clone = oversized.clone();
        let (base, _handle) = spawn_http_server(move |req| {
            if req.starts_with("GET /big ") {
                let mut out =
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n"
                        .to_vec();
                out.extend_from_slice(&oversized_clone);
                out
            } else {
                let body = "<html><title>Just a moment...</title></html>";
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
                .into_bytes()
            }
        })
        .await;

        let limiter = Arc::new(HostRateLimiter::new(Duration::ZERO));
        let client = HttpClient::with_config(Duration::from_secs(5), limiter).unwrap();

        let opts = RequestOptions {
            policy: UrlPolicy::AllowHttpForHosts(vec!["127.0.0.1".into()]),
            require_html: true,
            ..RequestOptions::default()
        };
        let err = client
            .send(Method::GET, &format!("{base}/big"), opts.clone())
            .await
            .unwrap_err();
        assert!(!err.retryable);
        assert!(err.message.contains("too large"));

        let cf_err = client
            .send(Method::GET, &format!("{base}/cf"), opts)
            .await
            .unwrap_err();
        assert!(cf_err.cloudflare_blocked);
        assert!(!cf_err.retryable);
    }

    #[cfg(feature = "impersonate")]
    #[tokio::test]
    async fn cloudflare_challenge_retries_with_chrome_impersonation() {
        let (base, _handle) = spawn_http_server(|req| {
            if req.to_ascii_lowercase().contains("user-agent: retrofetch/") {
                let body = "<html><title>Just a moment...</title></html>";
                format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .into_bytes()
            } else {
                let body = "<html><body>served</body></html>";
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .into_bytes()
            }
        })
        .await;

        let client = HttpClient::with_config(
            Duration::from_secs(5),
            Arc::new(HostRateLimiter::new(Duration::ZERO)),
        )
        .unwrap();
        let opts = RequestOptions::metadata(
            "test",
            UrlPolicy::AllowHttpForHosts(vec!["127.0.0.1".into()]),
        );
        let resp = client
            .send(Method::GET, &format!("{base}/page"), opts)
            .await
            .unwrap();
        assert_eq!(resp.status, StatusCode::OK);
        assert!(resp.text().contains("served"));
    }
}
