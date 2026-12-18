// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! HTTP client for the Runner API: the four contract operations the
//! Orchestrator performs (SRS-IF-001), with bearer authentication
//! (SRS-IF-006), bounded retry (SRS-FUNC-020), polling with back-off
//! (SRS-IF-003, SRS-PERF-003), response validation (SRS-IF-007) and a record
//! of every response body for the evidence (SRS-FUNC-008).

use std::{
    borrow::Cow,
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use sqt_types::{
    DocsResponse, ErrorResponse, JobAccepted, JobRequest, JobStatus, JobStatusResponse,
    VersionResponse,
};

// ---------------------------------------------------------------------------
// Credential redaction newtype
// ---------------------------------------------------------------------------

/// Wraps a secret string so it never appears in logs or debug output.
#[derive(Clone)]
struct Redacted(String);

impl std::fmt::Debug for Redacted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl std::fmt::Display for Redacted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// What a secret is replaced with wherever Reporter output is stored or shown
/// (SRS-OPS-005).
const REDACTED: &str = "[REDACTED]";

/// `text` with every occurrence of the bearer token `token`, or of its
/// JSON-escaped form, replaced with `[REDACTED]` (SRS-OPS-005). A Runner may
/// echo the token in a response body, an error message or a free-text field.
fn redact_token<'a>(text: &'a str, token: Option<&str>) -> Cow<'a, str> {
    let Some(token) = token.filter(|t| !t.is_empty()) else {
        return Cow::Borrowed(text);
    };
    // A token with characters JSON escapes (a quote or a backslash) appears
    // escaped in a response body; redact that form too.
    let escaped = serde_json::to_string(token)
        .ok()
        .and_then(|quoted| {
            quoted.strip_prefix('"').and_then(|q| q.strip_suffix('"')).map(str::to_owned)
        })
        .filter(|escaped| escaped != token);
    let mut out: Option<String> = None;
    for needle in std::iter::once(token).chain(escaped.as_deref()) {
        let current = out.as_deref().unwrap_or(text);
        if current.contains(needle) {
            out = Some(current.replace(needle, REDACTED));
        }
    }
    out.map_or(Cow::Borrowed(text), Cow::Owned)
}

// ---------------------------------------------------------------------------
// Recorded responses
// ---------------------------------------------------------------------------

/// A Runner response body as received, kept as run evidence (SRS-FUNC-008),
/// with any occurrence of the bearer token replaced by `[REDACTED]`
/// (SRS-OPS-005). Request headers are never recorded.
#[derive(Debug, Clone)]
pub struct RecordedResponse {
    /// Contract operation: `get_version`, `get_docs`, `submit_job`,
    /// `get_job_status` or `cancel_job`.
    pub operation: &'static str,
    /// Request URL.
    pub url: String,
    /// HTTP status code.
    pub status: u16,
    /// Whether the response declared a JSON Content-Type, which picks the
    /// evidence file extension (#156) without parsing the body again.
    pub is_json: bool,
    /// RFC 3339 UTC time the body was received.
    pub received_at: String,
    /// The job the response belongs to, when known.
    pub job_id: Option<String>,
    /// Response body as received, with the bearer token redacted.
    pub body: Vec<u8>,
}

// ---------------------------------------------------------------------------
// ApiClient
// ---------------------------------------------------------------------------

/// Timing and retry settings of an [`ApiClient`] (the `runner:` block of the
/// configuration).
#[derive(Debug, Clone, Copy)]
pub struct ClientOptions {
    /// Additional attempts after a transient failure (SRS-FUNC-020).
    pub retry_max: u32,
    /// Back-off before the first retry; doubles for each further retry, capped
    /// at 60 s.
    pub retry_backoff_initial_secs: u64,
    /// Initial delay between job-status polls; doubles each poll up to
    /// `poll_interval_max_secs` (SRS-PERF-003).
    pub poll_interval_initial_secs: u64,
    /// Upper bound for the delay between job-status polls.
    pub poll_interval_max_secs: u64,
    /// Idle timeout for one HTTP request (#156): the longest wait for the
    /// response headers or between body chunks. Not a bound on the whole body.
    pub request_timeout_secs: u64,
    /// Upper bound in bytes on any response body read from the Runner (#156).
    pub max_response_bytes: u64,
    /// Upper bound on a job's wait in the Runner's queue (#68).
    pub queue_timeout_secs: u64,
    /// Upper bound on the Reporter's own wait for a job that has started
    /// (#115): a safety net for a Runner that stops progressing, not a run
    /// bound. The Runner bounds every phase itself and ends an overlong job
    /// `timed_out`; when this is reached, the Reporter cancels the job on the
    /// Runner (`runner.job_safety_timeout_secs`).
    pub job_safety_timeout_secs: u64,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            retry_max: 3,
            retry_backoff_initial_secs: 1,
            poll_interval_initial_secs: 1,
            poll_interval_max_secs: 30,
            request_timeout_secs: 30,
            max_response_bytes: 256 * 1024 * 1024,
            queue_timeout_secs: 3600,
            job_safety_timeout_secs: 14_400,
        }
    }
}

impl From<&crate::config::RunnerConfig> for ClientOptions {
    fn from(r: &crate::config::RunnerConfig) -> Self {
        Self {
            retry_max: r.retry_max,
            retry_backoff_initial_secs: r.retry_backoff_initial_secs,
            poll_interval_initial_secs: r.poll_interval_initial_secs,
            poll_interval_max_secs: r.poll_interval_max_secs,
            request_timeout_secs: r.request_timeout_secs,
            max_response_bytes: r.max_response_bytes,
            queue_timeout_secs: r.queue_timeout_secs,
            job_safety_timeout_secs: r.job_safety_timeout_secs,
        }
    }
}

/// Connection set-up is bounded separately, so an unreachable Runner fails
/// fast even when requests may take long.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Upper bound on one retry back-off wait (#156). Without it the doubling
/// from `retry_backoff_initial_secs` can grow to hours within the allowed
/// `retry_max` of 10.
const MAX_RETRY_BACKOFF: Duration = Duration::from_mins(1);

/// The slowest average transfer rate the overall request deadline assumes
/// (#156): a body of `max_response_bytes` may take at most
/// `max_response_bytes / MIN_TRANSFER_BYTES_PER_SEC` seconds, on top of one
/// idle timeout. The per-read idle timeout still stops a stalled stream sooner.
const MIN_TRANSFER_BYTES_PER_SEC: u64 = 64 * 1024;

/// The back-off before retry `attempt` (0-based): `initial_secs * 2^attempt`,
/// capped at [`MAX_RETRY_BACKOFF`].
fn retry_backoff(initial_secs: u64, attempt: u32) -> Duration {
    let doubling = initial_secs.saturating_mul(2u64.saturating_pow(attempt));
    Duration::from_secs(doubling).min(MAX_RETRY_BACKOFF)
}

/// The seconds in a response's `Retry-After` header, when it is a whole
/// number of seconds (the contract's form for 429 `QUEUE_FULL`, #160).
fn retry_after_secs(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse::<u64>().ok())
}

/// The error after the Runner's job queue stayed full past the Reporter's
/// safety bound (#160): the last 429 `QUEUE_FULL` `RunnerError` (so its code
/// and message survive, SRS-REL-003), with a message that the queue stayed
/// full.
fn queue_stayed_full(
    token: Option<&str>,
    status: reqwest::StatusCode,
    body: &[u8],
    bound_secs: u64,
) -> anyhow::Error {
    let refusal = bail_with_error_body(token, status, body)
        .err()
        .unwrap_or_else(|| anyhow::anyhow!("the Runner's job queue stayed full"));
    refusal.context(format!(
        "the Runner's job queue stayed full for the whole {bound_secs}s safety bound; gave up resubmitting"
    ))
}

/// Whether `headers` declare a JSON Content-Type (`application/json` or a
/// `+json` media type). Chosen for the evidence file extension (#156).
fn is_json_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .is_some_and(|mime| mime == "application/json" || mime.ends_with("+json"))
}

/// Check that `url` may be used for plain HTTP (SRS-IF-010): plain HTTP is
/// permitted only to a Runner on the local host (`localhost`, `127.0.0.0/8`,
/// `::1`, and the IPv4-mapped `::ffff:127.0.0.0/104`). Every other Runner must
/// use HTTPS. This holds whether or not a bearer token is configured: the
/// specs, inputs and outputs are qualification data too.
///
/// The server certificate of an HTTPS Runner is always verified; the client
/// offers no way to turn that off. A plain-HTTP URL also never goes through a
/// proxy from the environment ([`env_proxy_allowed`]), so the request stays on
/// the local machine.
///
/// # Errors
///
/// Returns an error if `url` is not a valid URL, or if it is a plain-HTTP URL
/// to any other host. The message shows the URL without user name, password,
/// query or fragment, which may carry credentials (SRS-OPS-005).
pub fn check_transport(url: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(url)
        .context("the Runner URL is not a valid URL (not shown, it may contain credentials)")?;
    if parsed.scheme() == "http" && !is_local_host(&parsed) {
        bail!(
            "the Runner URL {} uses plain http:// to a host other than the local machine; \
             use https://, or plain http:// only to a Runner on the local host (SRS-IF-010)",
            display_url(&parsed)
        );
    }
    Ok(())
}

/// Whether the client may use a proxy configured in the environment
/// (`HTTP_PROXY`, `ALL_PROXY`, ...) for `url`. Not for plain HTTP: such a URL
/// is only allowed to the local host, and a proxy would carry the bearer token
/// unencrypted to another machine (SRS-IF-010). An HTTPS request through a
/// proxy stays encrypted end to end, so proxies remain allowed there.
///
/// This decision is a function of its own because the proxy itself is read
/// from environment variables, which a test cannot set safely.
pub fn env_proxy_allowed(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|u| u.scheme() != "http")
}

/// Whether the URL's host is the local machine: `localhost` (also with a
/// trailing dot) or a loopback address, IPv4-mapped IPv6 included.
fn is_local_host(url: &reqwest::Url) -> bool {
    // host_str() gives an IPv6 address in brackets, e.g. "[::1]".
    let host = url.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']');
    if host.strip_suffix('.').unwrap_or(host).eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback(),
        Ok(std::net::IpAddr::V6(ip)) => {
            ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        Err(_) => false,
    }
}

/// `url` for a message: without user name, password, query and fragment.
fn display_url(url: &reqwest::Url) -> String {
    let mut shown = url.clone();
    // Both fail only for URLs that cannot have credentials; nothing to strip then.
    let _ = shown.set_username("");
    let _ = shown.set_password(None);
    shown.set_query(None);
    shown.set_fragment(None);
    shown.to_string()
}

/// `url` without a user name or password (`https://user:pass@host`), for a
/// URL that is persisted or printed (SRS-OPS-005). A URL that carries none is
/// returned unchanged. A string that is not a parseable absolute URL still
/// has any `user:pass@` in its authority removed.
pub fn strip_url_credentials(url: &str) -> String {
    if let Ok(mut parsed) = reqwest::Url::parse(url) {
        if parsed.username().is_empty() && parsed.password().is_none() {
            return url.to_owned();
        }
        // Clear the password first: an empty user name may not clear it.
        let _ = parsed.set_password(None);
        let _ = parsed.set_username("");
        return parsed.to_string();
    }
    strip_userinfo_text(url)
}

/// Best-effort `user:pass@` removal for a string [`reqwest::Url`] cannot
/// parse, e.g. a relative `Location` header.
fn strip_userinfo_text(url: &str) -> String {
    let (prefix, rest) = url
        .split_once("://")
        .map_or_else(|| (String::new(), url), |(scheme, rest)| (format!("{scheme}://"), rest));
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    match authority.rsplit_once('@') {
        Some((_, host)) => format!("{prefix}{host}{tail}"),
        None => url.to_owned(),
    }
}

/// Refuse a Runner URL that carries a user name or password (SRS-OPS-005):
/// the URL is persisted in the report and printed, so credentials in it would
/// leak into the evidence bundle. The message names the field and what to do
/// instead, never the credentials.
///
/// # Errors
///
/// Returns an error if `url` has a user name or a password. An unparseable
/// URL is left for [`check_transport`] to reject.
pub fn check_url_has_no_credentials(url: &str) -> Result<()> {
    let Ok(parsed) = reqwest::Url::parse(url) else { return Ok(()) };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!(
            "the Runner URL must not contain a user name or password: the URL is saved in the \
             report and printed, so credentials in it would leak; put the credential in the \
             environment variable named by runner.token_env (SRS-OPS-005)"
        );
    }
    Ok(())
}

/// `ts` in UTC as RFC 3339 with milliseconds, e.g. `2026-11-20T15:36:17.042Z`.
fn rfc3339_millis(ts: jiff::Timestamp) -> String {
    format!("{}.{:03}Z", ts.strftime("%Y-%m-%dT%H:%M:%S"), ts.subsec_millisecond())
}

/// Whether a request may be sent again after a failure (SRS-FUNC-020).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resend {
    /// Reads (`GET`): any transient failure may be retried.
    Always,
    /// Job submission (`POST`). The contract has no idempotency key, so the
    /// request is sent again only when the Runner cannot have created a job:
    /// the connection was never established, or the Runner answered that it
    /// did not accept the request (503). A 429 `QUEUE_FULL` is not retried
    /// here: `submit_job` waits its `Retry-After` and resubmits it under the
    /// job safety bound, outside `retry_max` (#160). A timeout or reset after
    /// the request went out is not retried; it could duplicate the job.
    OnlyIfNotAccepted,
}

impl Resend {
    fn retries_status(self, status: reqwest::StatusCode) -> bool {
        use reqwest::StatusCode as S;
        match self {
            Self::Always => matches!(
                status,
                S::BAD_GATEWAY | S::SERVICE_UNAVAILABLE | S::GATEWAY_TIMEOUT | S::TOO_MANY_REQUESTS
            ),
            Self::OnlyIfNotAccepted => matches!(status, S::SERVICE_UNAVAILABLE),
        }
    }

    /// An error before a response arrived: connect failure, timeout, or the
    /// connection dropped while the request was sent (network reset).
    fn retries_send_error(self, e: &reqwest::Error) -> bool {
        match self {
            Self::Always => e.is_connect() || e.is_timeout() || e.is_request(),
            Self::OnlyIfNotAccepted => e.is_connect(),
        }
    }

    /// The response body could not be read to the end (reset or timeout
    /// mid-response). reqwest decodes nothing here, so this is always a
    /// transport failure; the request reached the Runner.
    fn retries_body_error(self) -> bool {
        self == Self::Always
    }
}

/// Why reading a response body failed (#156).
enum BodyReadError {
    /// The transport failed mid-body (reset or idle timeout).
    Transport(reqwest::Error),
    /// The body exceeded `max_response_bytes`.
    TooLarge(u64),
}

/// Why one send attempt failed.
enum AttemptFailure {
    /// A transport failure; `retry` says whether resending may succeed.
    Transport {
        /// The failure.
        error: anyhow::Error,
        /// Whether the `Resend` rule allows another attempt.
        retry: bool,
    },
    /// A failure that must not be retried: a refused redirect, or a response
    /// body over the limit.
    Fatal(anyhow::Error),
}

/// The error for a Runner response body over `limit` bytes (#156).
fn too_large_error(limit: u64) -> anyhow::Error {
    anyhow::anyhow!(
        "the Runner response body exceeds the configured limit \
         runner.max_response_bytes = {limit} bytes; the request was abandoned without buffering \
         the rest (raise runner.max_response_bytes if a valid response can be that large)"
    )
}

/// Client for one Runner endpoint. Holds the bearer token, the retry and
/// polling settings, and the responses received so far.
#[derive(Debug)]
pub struct ApiClient {
    client: reqwest::Client,
    base_url: String,
    /// Bearer token sent per-request via `Authorization: Bearer …`.
    /// Stored as a `Redacted` newtype so `format!("{:?}", client)` never leaks it.
    token: Option<Redacted>,
    options: ClientOptions,
    /// Every response body received, in arrival order (see [`Self::take_recorded`]).
    recorded: Mutex<Vec<RecordedResponse>>,
}

impl ApiClient {
    /// Create a new `ApiClient`.
    ///
    /// If `token` is `Some`, it is sent as a `Bearer` token in every request.
    ///
    /// # Errors
    ///
    /// Returns an error if the token contains invalid HTTP header characters,
    /// or if the URL uses plain HTTP to a host other than the local machine
    /// ([`check_transport`], SRS-IF-010).
    pub fn new(base_url: &str, token: Option<&str>, options: ClientOptions) -> Result<Self> {
        Self::with_ca_cert(base_url, token, options, None)
    }

    /// Create a new `ApiClient` that also trusts the CA certificate(s) in
    /// `ca_cert_pem` (PEM) when it verifies the Runner's HTTPS certificate, for
    /// a Runner whose certificate comes from a private CA (SRS-IF-010). The
    /// certificate is always verified; there is no way to turn that off.
    ///
    /// # Errors
    ///
    /// As [`Self::new`], and if `ca_cert_pem` is not a PEM certificate.
    pub fn with_ca_cert(
        base_url: &str,
        token: Option<&str>,
        options: ClientOptions,
        ca_cert_pem: Option<&[u8]>,
    ) -> Result<Self> {
        let original_url = base_url;
        // Validate the token up-front so `new` fails fast on bad characters.
        if let Some(tok) = token {
            HeaderValue::from_str(&format!("Bearer {tok}"))
                .context("API token contains invalid header characters")?;
        }
        // Defensively drop any user name or password from the URL: the
        // configuration refuses them (SRS-OPS-005), and a client built
        // directly must not persist or send them either.
        let base_url = strip_url_credentials(base_url);
        if base_url != original_url {
            tracing::warn!(
                "Runner URL contained a user name or password; they were removed (SRS-OPS-005)"
            );
        }
        // The transport rule holds whether or not a token is configured
        // (SRS-IF-010).
        check_transport(&base_url)?;
        // The SQT contacts only the configured Runner endpoint (SRS-RES-002):
        // a redirect to another location is not followed but fails the request.
        // Connection set-up and each read are bounded separately (#156): a
        // whole-request timeout would fail a large but healthy streaming body.
        let idle_timeout = Duration::from_secs(options.request_timeout_secs.max(1));
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(idle_timeout);
        if !env_proxy_allowed(&base_url) {
            // Plain HTTP goes straight to the local Runner (SRS-IF-010).
            builder = builder.no_proxy();
        }
        if let Some(pem) = ca_cert_pem {
            for cert in reqwest::Certificate::from_pem_bundle(pem)
                .context("the Runner CA certificate is not a valid PEM certificate")?
            {
                builder = builder.add_root_certificate(cert);
            }
        }
        let client = builder.build().context("Failed to build HTTP client")?;
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_owned(),
            token: token.map(|t| Redacted(t.to_owned())),
            options,
            recorded: Mutex::new(Vec::new()),
        })
    }

    /// Take every response recorded so far, oldest first, leaving the record empty.
    pub fn take_recorded(&self) -> Vec<RecordedResponse> {
        std::mem::take(
            &mut *self.recorded.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// The Reporter's own safety bound for a job that has started
    /// (`runner.job_safety_timeout_secs`, #115).
    pub fn job_safety_timeout(&self) -> Duration {
        Duration::from_secs(self.options.job_safety_timeout_secs)
    }

    /// Record a response for evidence, redacting the token from the body, the
    /// URL and the job id first (SRS-OPS-005): nothing stored can contain it.
    fn record(
        &self,
        operation: &'static str,
        url: &str,
        status: reqwest::StatusCode,
        is_json: bool,
        job_id: Option<&str>,
        body: &[u8],
    ) {
        let entry = RecordedResponse {
            operation,
            url: self.redact(&strip_url_credentials(url)).into_owned(),
            status: status.as_u16(),
            is_json,
            received_at: rfc3339_millis(jiff::Timestamp::now()),
            job_id: job_id.map(|id| self.redact(id).into_owned()),
            body: self.redact_body(body),
        };
        self.recorded.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(entry);
    }

    /// The bearer token, if one is configured.
    fn token_text(&self) -> Option<&str> {
        match self.token {
            Some(Redacted(ref tok)) => Some(tok.as_str()),
            None => None,
        }
    }

    /// `text` with every occurrence of the bearer token replaced (SRS-OPS-005):
    /// a Runner may echo the token in a response, an error message or a
    /// free-text field.
    fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        redact_token(text, self.token_text())
    }

    /// `body` with every occurrence of the bearer token replaced (SRS-OPS-005).
    /// Without a token, or when the body does not mention it, the bytes are
    /// returned exactly as received.
    fn redact_body(&self, body: &[u8]) -> Vec<u8> {
        let text = String::from_utf8_lossy(body);
        match self.redact(&text) {
            Cow::Borrowed(_) => body.to_vec(),
            Cow::Owned(redacted) => redacted.into_bytes(),
        }
    }

    /// The idle timeout for one request: wait for the headers and between
    /// body chunks (#156).
    fn idle_timeout(&self) -> Duration {
        Duration::from_secs(self.options.request_timeout_secs.max(1))
    }

    /// The overall upper bound for one request, derived from the configuration
    /// (#156): one idle timeout plus the time a body of `max_response_bytes`
    /// may take at [`MIN_TRANSFER_BYTES_PER_SEC`], and at least twice the idle
    /// timeout.
    fn overall_timeout(&self) -> Duration {
        let idle = self.idle_timeout();
        let transfer =
            Duration::from_secs(self.options.max_response_bytes / MIN_TRANSFER_BYTES_PER_SEC);
        idle.saturating_add(transfer).max(idle.saturating_mul(2)).min(MAX_DEADLINE)
    }

    /// Read `resp`'s body chunk by chunk, failing once it would exceed
    /// `max_response_bytes` (#156). The caller redacts the returned bytes.
    ///
    /// # Errors
    ///
    /// Returns [`BodyReadError::Transport`] if a chunk cannot be read
    /// (connection reset, idle timeout), or [`BodyReadError::TooLarge`] when
    /// the body exceeds the configured cap.
    async fn read_body_limited(
        &self,
        mut resp: reqwest::Response,
    ) -> std::result::Result<Vec<u8>, BodyReadError> {
        let limit = self.options.max_response_bytes;
        if resp.content_length().is_some_and(|n| n > limit) {
            return Err(BodyReadError::TooLarge(limit));
        }
        let mut body = Vec::new();
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    let new_len = (body.len() as u64).saturating_add(chunk.len() as u64);
                    if new_len > limit {
                        return Err(BodyReadError::TooLarge(limit));
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(None) => return Ok(body),
                Err(e) => return Err(BodyReadError::Transport(e)),
            }
        }
    }

    /// Attach the `Authorization` header to a request builder if a token is configured.
    fn auth(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(Redacted(ref tok)) = self.token { rb.bearer_auth(tok) } else { rb }
    }

    // -----------------------------------------------------------------------
    // Sending with bounded retry (SRS-FUNC-020)
    // -----------------------------------------------------------------------

    /// Send the request built by `build` and read its whole body, retrying up
    /// to `retry_max` more times on a transient failure, with back-off
    /// doubling from `retry_backoff_initial_secs` and capped at
    /// [`MAX_RETRY_BACKOFF`]. What counts as transient depends on `resend`.
    ///
    /// Returns the status, whether the Content-Type is JSON, the body and the
    /// `Retry-After` seconds (if any) of the last response; the caller handles
    /// a non-success status. A response that triggers a retry is recorded as
    /// evidence here, the returned one by the caller. A body over
    /// `max_response_bytes` is refused without retry (#156).
    async fn send(
        &self,
        operation: &'static str,
        url: &str,
        job_id: Option<&str>,
        resend: Resend,
        build: impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<(reqwest::StatusCode, bool, Vec<u8>, Option<u64>)> {
        let idle = self.idle_timeout();
        let overall = self.overall_timeout();
        let mut attempt = 0u32;
        loop {
            let can_retry = attempt < self.options.retry_max;
            tracing::trace!(operation, url, attempt, "Runner request");
            // The idle timeout (reqwest read_timeout) bounds the wait for the
            // headers and each chunk; the overall bound keeps a stream that
            // trickles forever from holding the run (#156).
            let outcome: std::result::Result<
                (reqwest::StatusCode, bool, Vec<u8>, Option<u64>),
                AttemptFailure,
            > = match tokio::time::timeout(overall, async {
                let resp = match self.auth(build()).send().await {
                    Ok(resp) => resp,
                    Err(e) => {
                        let retry = resend.retries_send_error(&e);
                        return Err(AttemptFailure::Transport {
                            error: anyhow::Error::from(e),
                            retry,
                        });
                    }
                };
                let status = resp.status();
                if status.is_redirection() {
                    // Not followed (SRS-RES-002); say where it pointed.
                    let location = resp
                        .headers()
                        .get(reqwest::header::LOCATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("(no Location header)");
                    let location = self.redact(&strip_url_credentials(location)).into_owned();
                    return Err(AttemptFailure::Fatal(anyhow::anyhow!(
                        "the Runner answered {status} with a redirect to {location}; the SQT \
                         contacts only the configured Runner URL and does not follow \
                         redirects, so set runner.url to the final address"
                    )));
                }
                let is_json = is_json_content_type(resp.headers());
                let retry_after = retry_after_secs(resp.headers());
                match self.read_body_limited(resp).await {
                    Ok(body) => {
                        // Redact the token before the body is stored, parsed,
                        // logged or quoted in an error (SRS-OPS-005). Without
                        // a token the bytes are unchanged.
                        let body = self.redact_body(&body);
                        // The most verbose level logs every response payload
                        // (SRS-OPS-002), without the token.
                        tracing::trace!(
                            operation,
                            url,
                            status = status.as_u16(),
                            payload = %self.redact(&String::from_utf8_lossy(&body)),
                            "Runner response"
                        );
                        Ok((status, is_json, body, retry_after))
                    }
                    Err(BodyReadError::Transport(e)) => Err(AttemptFailure::Transport {
                        error: anyhow::Error::from(e),
                        retry: resend.retries_body_error(),
                    }),
                    Err(BodyReadError::TooLarge(limit)) => {
                        Err(AttemptFailure::Fatal(too_large_error(limit)))
                    }
                }
            })
            .await
            {
                Ok(result) => result,
                Err(_) => Err(AttemptFailure::Transport {
                    error: anyhow::anyhow!(
                        "the request did not complete within {overall:?} (idle timeout {idle:?}, \
                         max_response_bytes {})",
                        self.options.max_response_bytes
                    ),
                    retry: resend == Resend::Always,
                }),
            };
            let reason = match outcome {
                Ok((status, is_json, body, _)) if can_retry && resend.retries_status(status) => {
                    self.record(operation, url, status, is_json, job_id, &body);
                    format!("HTTP {status}")
                }
                Ok(response) => return Ok(response),
                Err(AttemptFailure::Transport { error, retry: true }) if can_retry => {
                    format!("{error:#}")
                }
                Err(AttemptFailure::Transport { error, .. }) => {
                    return Err(if attempt > 0 {
                        error.context(format!("gave up after {} attempts", attempt + 1))
                    } else {
                        error
                    });
                }
                Err(AttemptFailure::Fatal(error)) => return Err(error),
            };
            let backoff = retry_backoff(self.options.retry_backoff_initial_secs, attempt);
            attempt += 1;
            tracing::warn!(
                operation,
                attempt,
                retry_max = self.options.retry_max,
                backoff_secs = backoff.as_secs(),
                "transient Runner error ({reason}); retrying"
            );
            tokio::time::sleep(backoff).await;
        }
    }

    // -----------------------------------------------------------------------
    // Version endpoint  (GET /api/v1/version)
    // -----------------------------------------------------------------------

    /// Fetch the runner version descriptor.
    ///
    /// Used by the orchestrator at session start to verify API compatibility.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails after retries or the response
    /// cannot be deserialised.
    pub async fn get_version(&self) -> Result<VersionResponse> {
        let url = format!("{}/api/v1/version", self.base_url);
        let (status, is_json, body, _) = self
            .send("get_version", &url, None, Resend::Always, || self.client.get(&url))
            .await
            .with_context(|| format!("GET {url} failed"))?;
        self.record("get_version", &url, status, is_json, None, &body);
        if !status.is_success() {
            bail_with_error_body(self.token_text(), status, &body)
                .with_context(|| format!("GET {url} failed"))?;
        }
        let resp: VersionResponse =
            serde_json::from_slice(&body).context("Failed to parse VersionResponse")?;
        validate_version_response(&resp)?;
        Ok(resp)
    }

    // -----------------------------------------------------------------------
    // Docs endpoint  (GET /api/v1/docs)
    // -----------------------------------------------------------------------

    /// Fetch the `StrictDoc` documents from the runner.
    ///
    /// Emits a warning when `documents` is empty (SRS-FUNC-018 empty-discovery
    /// diagnostic).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails after retries or the response
    /// cannot be deserialised.
    pub async fn get_docs(&self) -> Result<DocsResponse> {
        let url = format!("{}/api/v1/docs", self.base_url);
        let (status, is_json, body, _) = self
            .send("get_docs", &url, None, Resend::Always, || self.client.get(&url))
            .await
            .with_context(|| format!("GET {url} failed"))?;
        self.record("get_docs", &url, status, is_json, None, &body);
        if !status.is_success() {
            bail_with_error_body(self.token_text(), status, &body)
                .with_context(|| format!("GET {url} failed"))?;
        }
        let docs: DocsResponse =
            serde_json::from_slice(&body).context("Failed to parse DocsResponse")?;
        if docs.documents.is_empty() {
            tracing::warn!("GET /api/v1/docs returned empty documents array");
        }
        Ok(docs)
    }

    // -----------------------------------------------------------------------
    // Job endpoint  (POST /api/v1/jobs  +  GET /api/v1/jobs/{job_id})
    // -----------------------------------------------------------------------

    /// Submit a qualification job.
    ///
    /// Returns the `job_id` on success (202 Accepted). The submission is sent
    /// again only when the Runner cannot have accepted it (see `Resend`).
    /// A 429 `QUEUE_FULL` is waited out (`Retry-After`, capped at 60 s) and
    /// resubmitted without counting against `retry_max`, until
    /// `job_safety_timeout` passes (#160).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails after retries, the server
    /// responds with a non-success status, or the job queue stays full for
    /// the whole job safety timeout.
    pub async fn submit_job(&self, request: &JobRequest) -> Result<String> {
        let url = format!("{}/api/v1/jobs", self.base_url);
        // The only operation with a request payload; logged at the most
        // verbose level (SRS-OPS-002).
        if tracing::enabled!(tracing::Level::TRACE) {
            match serde_json::to_string(request) {
                Ok(payload) => tracing::trace!(
                    operation = "submit_job",
                    url,
                    payload = %self.redact(&payload),
                    "Runner request payload"
                ),
                Err(e) => tracing::trace!(
                    operation = "submit_job",
                    url,
                    "Runner request payload not loggable: {e}"
                ),
            }
        }
        // A full queue answers 429 QUEUE_FULL with `Retry-After` seconds and
        // creates no job (#160). The Reporter waits and resubmits without
        // counting the wait against `retry_max` (nothing can be duplicated),
        // bounded by `runner.job_safety_timeout_secs`.
        let deadline = deadline_after(Instant::now(), self.job_safety_timeout());
        let mut queue_waits = 0u32;
        loop {
            let (status, is_json, body, retry_after) = self
                .send("submit_job", &url, None, Resend::OnlyIfNotAccepted, || {
                    self.client.post(&url).json(request)
                })
                .await
                .with_context(|| format!("POST {url} failed"))?;
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                self.record("submit_job", &url, status, is_json, None, &body);
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(queue_stayed_full(
                        self.token_text(),
                        status,
                        &body,
                        self.options.job_safety_timeout_secs,
                    ));
                }
                let wait = retry_after
                    .map_or_else(
                        || retry_backoff(self.options.retry_backoff_initial_secs, queue_waits),
                        Duration::from_secs,
                    )
                    .min(MAX_RETRY_BACKOFF)
                    .min(remaining);
                tracing::info!(
                    operation = "submit_job",
                    url,
                    retry_after_secs = retry_after,
                    wait_secs = wait.as_secs_f64(),
                    queue_waits,
                    "the Runner's job queue is full (429 QUEUE_FULL); waiting before resubmitting"
                );
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
                queue_waits = queue_waits.saturating_add(1);
                if Instant::now() >= deadline {
                    return Err(queue_stayed_full(
                        self.token_text(),
                        status,
                        &body,
                        self.options.job_safety_timeout_secs,
                    ));
                }
                continue;
            }
            if !status.is_success() {
                self.record("submit_job", &url, status, is_json, None, &body);
                bail_with_error_body(self.token_text(), status, &body)?;
            }

            let accepted = match serde_json::from_slice::<JobAccepted>(&body) {
                Ok(a) => a,
                Err(e) => {
                    self.record("submit_job", &url, status, is_json, None, &body);
                    return Err(e).context("Failed to parse JobAccepted response");
                }
            };
            self.record("submit_job", &url, status, is_json, Some(&accepted.job_id), &body);
            return Ok(accepted.job_id);
        }
    }

    /// Retrieve the current status of a job.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails after retries or the response
    /// cannot be deserialised.
    pub async fn get_job_status(&self, job_id: &str) -> Result<JobStatusResponse> {
        let url = format!("{}/api/v1/jobs/{job_id}", self.base_url);
        let (status, is_json, body, _) = self
            .send("get_job_status", &url, Some(job_id), Resend::Always, || self.client.get(&url))
            .await
            .with_context(|| format!("GET {url} failed"))?;
        if !status.is_success() {
            self.record("get_job_status", &url, status, is_json, Some(job_id), &body);
            bail_with_error_body(self.token_text(), status, &body)?;
        }

        let resp: JobStatusResponse = match serde_json::from_slice(&body) {
            Ok(resp) => resp,
            Err(e) => {
                self.record("get_job_status", &url, status, is_json, Some(job_id), &body);
                return Err(e).context("Failed to parse JobStatusResponse");
            }
        };
        if let Err(e) = validate_job_status(&resp, job_id) {
            self.record("get_job_status", &url, status, is_json, Some(job_id), &body);
            return Err(e);
        }
        // Only the final status of a job is kept as evidence (#156):
        // intermediate queued/running polls would otherwise be persisted on
        // every iteration.
        if resp.status.is_terminal() {
            self.record("get_job_status", &url, status, is_json, Some(job_id), &body);
        }
        Ok(resp)
    }

    /// Ask the Runner to cancel job `job_id` (SRS-OPS-008, #63) and return
    /// its status: `cancelled` for a job that was queued, still `running` for
    /// one being stopped, or the final status of one that already finished.
    /// Cancelling is idempotent, so the request is resent like a read.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails after retries or the response
    /// cannot be deserialised.
    pub async fn cancel_job(&self, job_id: &str) -> Result<JobStatusResponse> {
        let url = format!("{}/api/v1/jobs/{job_id}/cancel", self.base_url);
        let (status, is_json, body, _) = self
            .send("cancel_job", &url, Some(job_id), Resend::Always, || self.client.post(&url))
            .await
            .with_context(|| format!("POST {url} failed"))?;
        self.record("cancel_job", &url, status, is_json, Some(job_id), &body);
        if !status.is_success() {
            bail_with_error_body(self.token_text(), status, &body)?;
        }
        let resp: JobStatusResponse =
            serde_json::from_slice(&body).context("Failed to parse JobStatusResponse")?;
        validate_job_status(&resp, job_id)?;
        Ok(resp)
    }

    /// Cancel job `job_id` and wait, up to `within`, for the Runner to
    /// acknowledge it with a terminal status (SRS-OPS-008: "signal-
    /// acknowledged cancellation"). That is `cancelled`, or the job's own
    /// final status if it finished first; either is returned.
    ///
    /// The HTTP calls themselves are bounded by `within` too (#154), so a
    /// Runner that accepts the connection and never answers cannot hold the
    /// shutdown past the settle window.
    ///
    /// # Errors
    ///
    /// Returns an error if a request fails or the job is still not terminal
    /// (or a request has not answered) within `within`.
    pub async fn cancel_and_settle(
        &self,
        job_id: &str,
        within: Duration,
    ) -> Result<JobStatusResponse> {
        let deadline = deadline_after(Instant::now(), within);
        let bound = within.min(MAX_DEADLINE);
        let mut resp = match tokio::time::timeout(bound, self.cancel_job(job_id)).await {
            Ok(result) => result?,
            Err(_) => bail!(
                "job {job_id} did not acknowledge its cancellation within {within:.1?} — \
                 the cancel request did not answer in time"
            ),
        };
        while !resp.status.is_terminal() {
            let now = Instant::now();
            if now >= deadline {
                bail!(
                    "job {job_id} did not acknowledge its cancellation within {within:.1?} — \
                     last status: {:?}",
                    resp.status
                );
            }
            tokio::time::sleep(CANCEL_POLL_INTERVAL.min(deadline.saturating_duration_since(now)))
                .await;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!(
                    "job {job_id} did not acknowledge its cancellation within {within:.1?} — \
                     last status: {:?}",
                    resp.status
                );
            }
            resp = match tokio::time::timeout(remaining, self.get_job_status(job_id)).await {
                Ok(result) => result?,
                Err(_) => bail!(
                    "job {job_id} did not acknowledge its cancellation within {within:.1?} — \
                     last status: {:?}",
                    resp.status
                ),
            };
        }
        Ok(resp)
    }

    /// Poll until the job reaches a terminal state, `complete`, `timed_out`,
    /// `failed` or `cancelled`, and return that final response (SRS-IF-003).
    ///
    /// A `failed` or `timed_out` job is returned, not turned into an error, so
    /// the caller can record it as a Runner-side failure or a timeout with the
    /// Runner's `error` text (SRS-OPS-006, SRS-REL-003) rather than as a
    /// transport error.
    ///
    /// Time in the Runner's queue is counted apart from execution (#68): the
    /// job may stay `accepted` for `queue_timeout_secs`, and once it is seen
    /// running it has `timeout` to finish.
    ///
    /// Uses exponential backoff between polls, configured by
    /// `poll_interval_initial_secs` (×2 per poll) up to `poll_interval_max_secs`
    /// (SRS-PERF-003).
    ///
    /// # Errors
    ///
    /// Returns an error if a poll request fails, or the job stays queued
    /// longer than `queue_timeout_secs` or runs longer than `timeout`. The
    /// latter two are a [`JobWaitExpired`], so the caller can cancel the job
    /// on the Runner instead of leaving it behind (#115, SRS-OPS-008).
    pub async fn wait_for_job(&self, job_id: &str, timeout: Duration) -> Result<JobStatusResponse> {
        self.wait_for_job_observed(job_id, timeout, |_| {}).await
    }

    /// [`ApiClient::wait_for_job`], reporting every non-terminal status the
    /// Runner replies to `on_status` as it is polled, so the caller can show
    /// the job's progress while it waits (SRS-FUNC-012).
    ///
    /// # Errors
    ///
    /// As [`ApiClient::wait_for_job`].
    pub async fn wait_for_job_observed<F: FnMut(&JobStatusResponse)>(
        &self,
        job_id: &str,
        timeout: Duration,
        mut on_status: F,
    ) -> Result<JobStatusResponse> {
        // Clamp to a sane floor so a misconfigured 0 can't busy-loop.
        let max_delay =
            Duration::from_secs(self.options.poll_interval_max_secs.max(1)).min(MAX_DEADLINE);
        let queue_timeout = Duration::from_secs(self.options.queue_timeout_secs);
        let queue_deadline = deadline_after(Instant::now(), queue_timeout);
        let mut run_deadline = None;
        let mut delay =
            Duration::from_secs(self.options.poll_interval_initial_secs.max(1)).min(max_delay);

        loop {
            let resp = self.get_job_status(job_id).await?;
            tracing::debug!(job_id, status = ?resp.status, "polled job status");
            if !resp.status.is_terminal() {
                on_status(&resp);
            }

            if resp.status.is_terminal() {
                return Ok(resp);
            }

            let now = Instant::now();
            if resp.status == JobStatus::Accepted {
                if now >= queue_deadline {
                    return Err(JobWaitExpired {
                        job_id: job_id.to_owned(),
                        phase: WaitPhase::Queue,
                        bound: queue_timeout,
                        last_status: resp.status,
                    }
                    .into());
                }
            } else if now >= *run_deadline.get_or_insert_with(|| deadline_after(now, timeout)) {
                return Err(JobWaitExpired {
                    job_id: job_id.to_owned(),
                    phase: WaitPhase::Run,
                    bound: timeout,
                    last_status: resp.status,
                }
                .into());
            }

            tokio::time::sleep(delay).await;
            delay = delay.saturating_mul(2).min(max_delay);
        }
    }
}

/// How often [`ApiClient::cancel_and_settle`] asks whether a cancelled job
/// has stopped. A cancelled job stops within moments, so no backoff.
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// The farthest deadline [`deadline_after`] will place in the future. Far
/// above any configured bound (the config validator refuses absurd values),
/// and small enough that adding it to an `Instant` cannot overflow.
const MAX_DEADLINE: Duration = Duration::from_hours(24 * 365);

/// `now` moved forward by `duration`, clamped so no configured (or
/// programmatically built) duration can overflow `Instant` and panic (#154).
fn deadline_after(now: Instant, duration: Duration) -> Instant {
    now.checked_add(duration).unwrap_or_else(|| now + MAX_DEADLINE)
}

/// Which bound [`JobWaitExpired`] reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitPhase {
    /// The job never started: it stayed `accepted` past `queue_timeout_secs`.
    Queue,
    /// The job started but did not become terminal within the caller's bound.
    Run,
}

/// A job the Reporter stopped waiting for because it did not reach a terminal
/// status within its bound: it stayed queued past `queue_timeout_secs`, or it
/// ran past the bound passed to [`ApiClient::wait_for_job`].
///
/// The caller is expected to cancel the job on the Runner
/// ([`ApiClient::cancel_and_settle`]) rather than leave it behind (#115,
/// SRS-OPS-008).
#[derive(Debug)]
pub struct JobWaitExpired {
    /// The job.
    pub job_id: String,
    /// Which bound was reached.
    pub phase: WaitPhase,
    /// The bound reached.
    pub bound: Duration,
    /// The job's last observed status.
    pub last_status: JobStatus,
}

impl std::fmt::Display for JobWaitExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.phase {
            WaitPhase::Queue => {
                write!(f, "job {} still queued on the Runner after {:.1?}", self.job_id, self.bound)
            }
            WaitPhase::Run => write!(
                f,
                "job {} did not finish within {:.1?} of starting — last status: {:?}",
                self.job_id, self.bound, self.last_status
            ),
        }
    }
}

impl std::error::Error for JobWaitExpired {}

/// The [`JobWaitExpired`] of an error, if it is one: the job the Reporter gave
/// up on and must cancel on the Runner (#115).
pub fn job_wait_expired(error: &anyhow::Error) -> Option<&JobWaitExpired> {
    error.chain().find_map(|e| e.downcast_ref::<JobWaitExpired>())
}

/// An error response of the Runner in the contract's `ErrorResponse` form.
#[derive(Debug)]
pub struct RunnerError {
    /// HTTP status of the response.
    pub status: reqwest::StatusCode,
    /// The contract error code.
    pub code: sqt_types::ErrorCode,
    /// The Runner's message.
    pub message: String,
    /// The Runner's structured details, if any.
    pub details: Option<sqt_types::ErrorDetails>,
}

/// `API error <status>: <code> - <message>`, then the details as JSON when
/// there are any (SRS-REL-003).
impl std::fmt::Display for RunnerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "API error {}: {} - {}", self.status, self.code, self.message)?;
        if let Some(details) = &self.details {
            write!(f, " {}", serde_json::Value::Object(details.clone()))?;
        }
        Ok(())
    }
}

impl std::error::Error for RunnerError {}

/// The Runner's `ErrorResponse` if `error` is its refusal of a request as
/// invalid: 400 `VALIDATION_ERROR`. For a tooling job whose primary job the
/// Runner accepted, that is a refusal of the instrumentation it cannot
/// provide (contract: `Instrumentation`, #103). The whole error is returned,
/// not only its message, so the caller can keep the Runner's `code` and
/// `details` as well (SRS-REL-003, #117).
pub fn validation_refusal(error: &anyhow::Error) -> Option<&RunnerError> {
    error.chain().find_map(|e| {
        e.downcast_ref::<RunnerError>().filter(|r| {
            r.status == reqwest::StatusCode::BAD_REQUEST
                && r.code == sqt_types::ErrorCode::ValidationError
        })
    })
}

/// Turn a non-success response body into an error, preferring the structured
/// `ErrorResponse` when the body is one. A body that has an `error` object but
/// is no contract `ErrorResponse` (for example an error code outside the
/// contract's set) is reported as non-conformant (SRS-IF-007), with the body.
fn bail_with_error_body(
    token: Option<&str>,
    status: reqwest::StatusCode,
    body: &[u8],
) -> Result<()> {
    // Redact the token first, so neither the parsed `ErrorResponse` message and
    // details nor a body quoted in an error can carry it (SRS-OPS-005).
    let raw = String::from_utf8_lossy(body);
    let body_text = redact_token(&raw, token);
    let body = body_text.as_bytes();
    match serde_json::from_slice::<ErrorResponse>(body) {
        Ok(err) => Err(RunnerError {
            status,
            code: err.error.code,
            message: err.error.message,
            details: err.error.details,
        }
        .into()),
        Err(e) if has_error_object(body) => bail!(
            "API returned {status} with a non-conformant error body ({e}): {}",
            String::from_utf8_lossy(body)
        ),
        Err(_) => bail!("API returned {status}: {}", String::from_utf8_lossy(body)),
    }
}

fn has_error_object(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body)
        .is_ok_and(|v| v.get("error").is_some_and(serde_json::Value::is_object))
}

// ---------------------------------------------------------------------------
// Response schema validators  (SRS-IF-007)
// ---------------------------------------------------------------------------

/// Validate a timestamp field against the contract's `format: date-time`
/// (RFC 3339), so a malformed time is reported as a non-conformant response
/// (SRS-IF-007).
fn validate_timestamp(field: &str, value: &str) -> anyhow::Result<()> {
    if value.parse::<jiff::Timestamp>().is_err() {
        anyhow::bail!(
            "schema: {field} is not an RFC 3339 date-time in JobStatusResponse: {value:?}"
        );
    }
    Ok(())
}

/// Validate required fields, bounds and formats of a `JobStatusResponse` for
/// the job `requested` (SRS-IF-007).
///
/// An empty `job_id`, a `job_id` for another job, an out-of-range metric
/// count or percentage, or a malformed timestamp indicates a non-conformant
/// response; the caller records the affected job as infrastructure-failed.
fn validate_job_status(resp: &sqt_types::JobStatusResponse, requested: &str) -> anyhow::Result<()> {
    if resp.job_id.is_empty() {
        anyhow::bail!("schema: job_id field is empty in JobStatusResponse");
    }
    if resp.job_id != requested {
        anyhow::bail!(
            "schema: JobStatusResponse job_id {:?} does not match the requested job {requested:?}",
            resp.job_id
        );
    }
    if resp.repetitions == 0 {
        anyhow::bail!("schema: repetitions must be at least 1 in JobStatusResponse");
    }
    validate_timestamp("created_at", &resp.created_at)?;
    if let Some(started_at) = &resp.started_at {
        validate_timestamp("started_at", started_at)?;
    }
    if let Some(completed_at) = &resp.completed_at {
        validate_timestamp("completed_at", completed_at)?;
    }
    if let Some(hardware) = &resp.hardware
        && let Some(clock) = hardware.clock_mhz
        && (!clock.is_finite() || clock < 0.0)
    {
        anyhow::bail!(
            "schema: hardware.clock_mhz must be at least 0 in JobStatusResponse, got {clock}"
        );
    }
    if let Err(message) = resp.metrics.validate_bounds() {
        anyhow::bail!("schema: {message} in JobStatusResponse");
    }
    if let Some(output) = &resp.output {
        // `output.type` is derived from the workload type by the contract's
        // fixed mapping (#53); a response that disagrees is not conformant.
        let expected = resp.use_case.output_type();
        if output.output_type != expected {
            anyhow::bail!(
                "schema: output.type {:?} does not match workload type {:?} (expected {:?}) in JobStatusResponse",
                output.output_type,
                resp.use_case,
                expected,
            );
        }
    }
    Ok(())
}

/// Validate required fields of a `VersionResponse`.
///
/// Both `api_version` and `runner_version` must be non-empty, and a declared
/// `max_concurrent_jobs` must be at least 1 (the contract's `minimum: 1`), for
/// the response to be considered conformant (SRS-IF-007).
fn validate_version_response(resp: &sqt_types::VersionResponse) -> anyhow::Result<()> {
    if resp.api_version.is_empty() {
        anyhow::bail!("schema: api_version field is empty in VersionResponse");
    }
    if resp.runner_version.is_empty() {
        anyhow::bail!("schema: runner_version field is empty in VersionResponse");
    }
    if resp.max_concurrent_jobs == Some(0) {
        anyhow::bail!("schema: max_concurrent_jobs must be at least 1 in VersionResponse");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies: SRS-FUNC-008
    #[test]
    fn response_timestamps_are_utc_rfc3339_with_milliseconds() {
        let ts = jiff::Timestamp::from_millisecond(1_795_073_657_042).unwrap();
        assert_eq!(rfc3339_millis(ts), "2026-11-19T07:34:17.042Z");
        let whole = jiff::Timestamp::from_millisecond(1_795_073_657_000).unwrap();
        assert_eq!(rfc3339_millis(whole), "2026-11-19T07:34:17.000Z");
    }

    /// Verifies: SRS-REL-003
    #[test]
    fn error_body_shows_the_contract_code_and_message() {
        let body = br#"{"error":{"code":"NOT_FOUND","message":"job 'x' not found","timestamp":"2026-01-01T00:00:00Z"}}"#;
        let err = bail_with_error_body(None, reqwest::StatusCode::NOT_FOUND, body).unwrap_err();
        assert_eq!(err.to_string(), "API error 404 Not Found: NOT_FOUND - job 'x' not found");
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn error_body_with_a_code_outside_the_contract_is_non_conformant() {
        let body = br#"{"error":{"code":"JOB_NOT_FOUND","message":"job 'x' not found","timestamp":"2026-01-01T00:00:00Z"}}"#;
        let err = bail_with_error_body(None, reqwest::StatusCode::NOT_FOUND, body).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("non-conformant error body"), "{msg}");
        assert!(msg.contains("JOB_NOT_FOUND"), "{msg}");
    }

    /// Verifies: SRS-REL-003
    #[test]
    fn error_body_that_is_no_json_is_shown_as_is() {
        let err = bail_with_error_body(None, reqwest::StatusCode::BAD_GATEWAY, b"upstream down")
            .unwrap_err();
        assert_eq!(err.to_string(), "API returned 502 Bad Gateway: upstream down");
    }

    fn make_client(retry_max: u32) -> ApiClient {
        let options =
            ClientOptions { retry_max, retry_backoff_initial_secs: 0, ..Default::default() };
        ApiClient::new("http://localhost:9999", Some("secret-token"), options)
            .expect("client should build")
    }

    /// Verifies: SRS-OPS-005
    #[test]
    fn token_not_in_debug_output() {
        let client = make_client(3);
        let debug = format!("{client:?}");
        assert!(
            !debug.contains("secret-token"),
            "raw token must not appear in Debug output: {debug}"
        );
        assert!(debug.contains("[REDACTED]"), "Debug output should contain [REDACTED]: {debug}");
    }

    /// Verifies: SRS-OPS-005
    #[test]
    fn token_not_in_display_of_redacted() {
        let r = Redacted("my-secret".to_owned());
        assert_eq!(format!("{r}"), "[REDACTED]");
        assert_eq!(format!("{r:?}"), "[REDACTED]");
    }

    /// Verifies: SRS-OPS-005
    #[test]
    fn token_and_its_json_escaped_form_are_redacted() {
        let tok = "s3cret-token";
        let once = redact_token("a s3cret-token b", Some(tok));
        assert_eq!(once, "a [REDACTED] b");
        assert!(matches!(redact_token("nothing here", Some(tok)), Cow::Borrowed(_)));
        assert_eq!(redact_token("s3cret-token", None), "s3cret-token");
        // A token that JSON escapes is redacted in its escaped form too.
        let odd = "to\"ken";
        let json = serde_json::to_string(&format!("echo {odd}")).unwrap();
        let redacted = redact_token(&json, Some(odd));
        assert!(!redacted.contains(odd), "{redacted}");
        assert!(!redacted.contains("to\\\"ken"), "{redacted}");
        assert!(redacted.contains("[REDACTED]"), "{redacted}");
    }

    /// Verifies: SRS-OPS-005
    #[test]
    fn strip_url_credentials_removes_userinfo_and_keeps_plain_urls() {
        assert_eq!(
            strip_url_credentials("https://svc:hunter2@runner.example:3000/api"),
            "https://runner.example:3000/api"
        );
        assert_eq!(strip_url_credentials("https://svc@runner.example"), "https://runner.example/");
        assert_eq!(
            strip_url_credentials("https://runner.example:3000/api"),
            "https://runner.example:3000/api"
        );
        assert_eq!(strip_url_credentials("http://localhost:8080"), "http://localhost:8080");
        // Unparseable strings still lose a user@ authority.
        assert_eq!(strip_url_credentials("svc@host/path"), "host/path");
        assert_eq!(strip_url_credentials("not a url"), "not a url");
    }

    /// Verifies: SRS-OPS-005
    #[test]
    fn a_url_with_credentials_is_refused_without_echoing_them() {
        for url in [
            "https://svc:hunter2@runner.example",
            "https://svc@runner.example",
            "http://svc:hunter2@localhost:3000",
        ] {
            let err = check_url_has_no_credentials(url).expect_err("credentials must be refused");
            let msg = format!("{err:#}");
            assert!(msg.contains("token_env"), "the error says where to put it: {msg}");
            for secret in ["svc", "hunter2"] {
                assert!(!msg.contains(secret), "{secret} leaked into: {msg}");
            }
        }
        assert!(check_url_has_no_credentials("https://runner.example").is_ok());
        assert!(check_url_has_no_credentials("not a url").is_ok(), "left to check_transport");
    }

    /// Verifies: SRS-OPS-005
    #[test]
    fn recorded_response_body_and_url_are_redacted() {
        let client = make_client(0);
        client.record(
            "get_job_status",
            "http://svc:hunter2@localhost:9999/api/v1/jobs/job-1",
            reqwest::StatusCode::OK,
            true,
            Some("job-1"),
            br#"{"message":"echo secret-token here","details":{"auth":"secret-token"}}"#,
        );
        let recorded = client.take_recorded();
        assert_eq!(recorded.len(), 1);
        let body = String::from_utf8(recorded[0].body.clone()).unwrap();
        assert!(!body.contains("secret-token"), "token leaked into recorded body: {body}");
        assert!(body.contains("[REDACTED]"), "body should show redaction: {body}");
        assert!(!recorded[0].url.contains("svc"), "user name leaked into URL: {}", recorded[0].url);
        assert!(
            !recorded[0].url.contains("hunter2"),
            "password leaked into URL: {}",
            recorded[0].url
        );
        assert_eq!(recorded[0].url, "http://localhost:9999/api/v1/jobs/job-1");
        assert_eq!(recorded[0].job_id.as_deref(), Some("job-1"));
    }

    /// Verifies: SRS-OPS-005
    #[test]
    fn recorded_body_is_byte_for_byte_when_no_token_is_configured() {
        let client = ApiClient::new("http://localhost:9999", None, ClientOptions::default())
            .expect("client should build");
        let body = b"\x00binary\xffbody";
        client.record(
            "get_docs",
            "http://localhost:9999/api/v1/docs",
            reqwest::StatusCode::OK,
            false,
            None,
            body,
        );
        assert_eq!(client.take_recorded()[0].body, body);
    }

    /// Verifies: SRS-OPS-005
    #[test]
    fn client_strips_url_credentials_defensively() {
        let client = ApiClient::new(
            "http://svc:hunter2@localhost:9999",
            Some("tok"),
            ClientOptions::default(),
        )
        .expect("local http client should build");
        assert_eq!(client.base_url, "http://localhost:9999");
        assert!(format!("{client:?}").find("hunter2").is_none());
    }

    /// Verifies: SRS-OPS-005
    #[test]
    fn error_body_with_the_token_is_redacted() {
        let body = br#"{"error":{"code":"NOT_FOUND","message":"no job s3cret-token","timestamp":"2026-01-01T00:00:00Z"}}"#;
        let err = bail_with_error_body(Some("s3cret-token"), reqwest::StatusCode::NOT_FOUND, body)
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(!msg.contains("secret-token"), "token leaked into error: {msg}");
        assert!(msg.contains("[REDACTED]"), "error should show redaction: {msg}");
        // A non-conformant body is quoted redacted too.
        let odd = br#"{"error":{"code":"JOB_NOT_FOUND","message":"s3cret-token"}}"#;
        let err = bail_with_error_body(Some("s3cret-token"), reqwest::StatusCode::NOT_FOUND, odd)
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(!msg.contains("secret-token"), "token leaked into error: {msg}");
        // A plain text error body is quoted redacted too.
        let plain = b"upstream said s3cret-token";
        let err =
            bail_with_error_body(Some("s3cret-token"), reqwest::StatusCode::BAD_GATEWAY, plain)
                .unwrap_err();
        assert!(!format!("{err:#}").contains("secret-token"), "{err:#}");
    }

    /// Verifies: SRS-IF-010
    #[test]
    fn plain_http_is_refused_except_to_the_local_host() {
        for ok in [
            "https://runner.example",
            "https://10.0.0.5:3000",
            "http://localhost:3000",
            "http://LOCALHOST",
            "http://127.0.0.1:3000",
            "http://127.1.2.3",
            "http://[::1]:3000",
            "http://localhost.:3000",
            "http://[::ffff:127.0.0.1]:3000",
        ] {
            assert!(check_transport(ok).is_ok(), "{ok} must be allowed");
        }
        for refused in [
            "http://runner.example",
            "http://runner.example:3000",
            "http://10.0.0.5:3000",
            "http://[2001:db8::1]",
            "http://localhost.example",
            "not a url",
        ] {
            assert!(check_transport(refused).is_err(), "{refused} must be refused");
        }
    }

    /// Verifies: SRS-IF-010
    #[test]
    fn plain_http_never_uses_an_environment_proxy() {
        assert!(!env_proxy_allowed("http://localhost:3000"));
        assert!(!env_proxy_allowed("http://127.0.0.1:3000"));
        assert!(!env_proxy_allowed("not a url"));
        assert!(env_proxy_allowed("https://runner.example"));
    }

    /// Verifies: SRS-IF-010, SRS-OPS-005
    #[test]
    fn refusal_does_not_show_credentials_from_the_url() {
        let err = check_transport("http://svc:s3cret@runner.example:3000/api?key=t0ken#f")
            .expect_err("plain http to a remote host must be refused");
        let msg = format!("{err:#}");
        assert!(msg.contains("runner.example:3000"), "the host should be named: {msg}");
        for secret in ["s3cret", "svc", "t0ken"] {
            assert!(!msg.contains(secret), "{secret} leaked into: {msg}");
        }
        let err = check_transport("http//svc:s3cret@no-scheme").expect_err("invalid URL");
        assert!(!format!("{err:#}").contains("s3cret"), "{err:#}");
    }

    /// Verifies: SRS-IF-010
    #[test]
    fn client_refuses_plain_http_to_a_remote_host() {
        // The transport rule holds with and without a token.
        let err = ApiClient::new("http://runner.example", Some("tok"), ClientOptions::default())
            .expect_err("plain http to a remote host must be refused");
        assert!(format!("{err:#}").contains("SRS-IF-010"), "{err:#}");
        let err = ApiClient::new("http://runner.example:3000", None, ClientOptions::default())
            .expect_err("plain http to a remote host must be refused without a token too");
        assert!(format!("{err:#}").contains("SRS-IF-010"), "{err:#}");
        // HTTPS to any host, and plain http to the local host, stay allowed.
        assert!(ApiClient::new("https://runner.example", None, ClientOptions::default()).is_ok());
        assert!(ApiClient::new("http://127.0.0.1:3000", None, ClientOptions::default()).is_ok());
    }

    /// Verifies: SRS-IF-006
    #[test]
    fn client_builds_without_token() {
        let client = ApiClient::new("http://localhost:9999", None, ClientOptions::default())
            .expect("client without token should build");
        assert!(client.token.is_none());
    }

    /// Verifies: SRS-PERF-003, SRS-FUNC-020
    #[test]
    fn client_builds_with_retry_and_poll_params() {
        let options = ClientOptions {
            retry_max: 5,
            retry_backoff_initial_secs: 2,
            poll_interval_initial_secs: 3,
            poll_interval_max_secs: 45,
            request_timeout_secs: 7,
            max_response_bytes: 1024,
            queue_timeout_secs: 3600,
            job_safety_timeout_secs: 7200,
        };
        let client = ApiClient::new("http://localhost:9999", Some("tok"), options)
            .expect("client should build");
        assert_eq!(client.options.retry_max, 5);
        assert_eq!(client.options.retry_backoff_initial_secs, 2);
        // SRS-PERF-003: poll cadence must come from config, not be hardcoded.
        assert_eq!(client.options.poll_interval_initial_secs, 3);
        assert_eq!(client.options.poll_interval_max_secs, 45);
        assert_eq!(client.options.request_timeout_secs, 7);
        assert_eq!(client.options.max_response_bytes, 1024);
        // #115: the safety bound for a running job comes from config too.
        assert_eq!(client.job_safety_timeout(), Duration::from_hours(2));
    }

    // -----------------------------------------------------------------------
    // SRS-IF-007: response schema validation
    // -----------------------------------------------------------------------

    fn make_job_status_resp(job_id: &str) -> sqt_types::JobStatusResponse {
        sqt_types::JobStatusResponse {
            job_id: job_id.to_owned(),
            use_case: sqt_types::WorkloadType::default(),
            mode: sqt_types::MeasurementMode::default(),
            repetitions: 1,
            status: sqt_types::JobStatus::Accepted,
            queue_position: None,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            started_at: None,
            completed_at: None,
            error: None,
            tags: None,
            hardware: None,
            metrics: sqt_types::JobMetrics::default(),
            output: None,
            asan_findings: None,
            profile: None,
            tool_errors: Vec::new(),
        }
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn validate_job_status_rejects_empty_job_id() {
        let resp = make_job_status_resp("");
        let err = validate_job_status(&resp, "job-abc").unwrap_err();
        assert!(err.to_string().contains("job_id"), "error should mention job_id: {err}");
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn validate_job_status_rejects_a_job_id_other_than_the_requested_one() {
        let resp = make_job_status_resp("job-other");
        let err = validate_job_status(&resp, "job-abc").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("job-other"), "error should name the response id: {msg}");
        assert!(msg.contains("job-abc"), "error should name the requested id: {msg}");
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn validate_job_status_accepts_valid_response() {
        let resp = make_job_status_resp("job-abc");
        assert!(validate_job_status(&resp, "job-abc").is_ok());
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn validate_job_status_rejects_a_negative_metric_count() {
        let mut resp = make_job_status_resp("job-abc");
        resp.metrics.memory_asan_errors = Some(-1);
        let err = validate_job_status(&resp, "job-abc").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("schema:"), "{msg}");
        assert!(msg.contains("memory.asan_errors"), "{msg}");
        assert!(msg.contains("at least 0"), "{msg}");
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn validate_job_status_rejects_a_percentage_outside_0_to_100() {
        let mut resp = make_job_status_resp("job-abc");
        resp.metrics.cpu_avg_normalized_pct = Some(100.5);
        let err = validate_job_status(&resp, "job-abc").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("cpu.avg_normalized_pct"), "{msg}");
        assert!(msg.contains("between 0 and 100"), "{msg}");
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn validate_job_status_rejects_a_malformed_timestamp() {
        let mut resp = make_job_status_resp("job-abc");
        resp.created_at = "yesterday".to_owned();
        let err = validate_job_status(&resp, "job-abc").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("created_at"), "{msg}");
        assert!(msg.contains("RFC 3339"), "{msg}");
    }

    /// A response whose `output.type` does not match the mapping for its
    /// workload type is a contract violation (#53).
    /// Verifies: SRS-IF-007
    #[test]
    fn validate_job_status_rejects_an_output_type_mismatching_the_workload_type() {
        let mut resp = make_job_status_resp("job-abc");
        resp.use_case = sqt_types::WorkloadType::Regression;
        resp.output = Some(sqt_types::JobOutput {
            output_type: sqt_types::OutputType::ClassificationLabels,
            result_consistent: true,
            outputs: None,
            outputs_checksum: None,
        });
        let err = validate_job_status(&resp, "job-abc").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("output.type"), "{msg}");
        assert!(msg.contains("RegressionValues"), "{msg}");
    }

    /// `output.type` is a closed enum: an undeclared value fails to
    /// deserialise a `JobStatusResponse` (#53).
    /// Verifies: SRS-IF-007
    #[test]
    fn job_status_response_rejects_an_unknown_output_type() {
        let json = serde_json::json!({
            "job_id": "job-abc",
            "use_case": "regression",
            "mode": "latency",
            "repetitions": 1,
            "status": "complete",
            "created_at": "2026-01-01T00:00:00Z",
            "metrics": serde_json::to_value(sqt_types::JobMetrics::default()).unwrap(),
            "output": {
                "type": "text",
                "result_consistent": true,
                "outputs_checksum": "ab"
            }
        });
        let err = serde_json::from_value::<sqt_types::JobStatusResponse>(json).unwrap_err();
        assert!(err.to_string().contains("unknown variant"), "{err}");
    }

    /// Verifies: SRS-OPS-008
    #[test]
    fn a_huge_configured_duration_cannot_overflow_an_instant() {
        // #154: an unbounded duration setting used to overflow `Instant +
        // Duration` and panic. The deadline is clamped instead.
        let now = Instant::now();
        let deadline = deadline_after(now, Duration::from_secs(u64::MAX));
        assert!(deadline > now);
        let normal = deadline_after(now, Duration::from_secs(30));
        assert!(normal > now && normal < deadline);
    }

    fn make_version_resp(api_version: &str, runner_version: &str) -> sqt_types::VersionResponse {
        sqt_types::VersionResponse {
            api_version: api_version.to_owned(),
            runner_version: runner_version.to_owned(),
            target_id: "test-target".to_owned(),
            os: "linux".to_owned(),
            toolchain_versions: std::collections::HashMap::new(),
            max_concurrent_jobs: None,
            max_input_bytes: 64 * 1024 * 1024,
        }
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn validate_version_response_rejects_empty_api_version() {
        let resp = make_version_resp("", "1.0.0");
        let err = validate_version_response(&resp).unwrap_err();
        assert!(err.to_string().contains("api_version"), "error should mention api_version: {err}");
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn validate_version_response_rejects_empty_runner_version() {
        let resp = make_version_resp("v1", "");
        let err = validate_version_response(&resp).unwrap_err();
        assert!(
            err.to_string().contains("runner_version"),
            "error should mention runner_version: {err}"
        );
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn validate_version_response_accepts_valid_response() {
        let resp = make_version_resp("v1", "1.2.3");
        assert!(validate_version_response(&resp).is_ok());
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn validate_version_response_rejects_zero_max_concurrent_jobs() {
        let mut resp = make_version_resp("3.0", "1.0.0");
        resp.max_concurrent_jobs = Some(0);
        let err = validate_version_response(&resp).unwrap_err();
        assert!(
            err.to_string().contains("max_concurrent_jobs"),
            "error should mention max_concurrent_jobs: {err}"
        );
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn validate_version_response_accepts_a_positive_max_concurrent_jobs() {
        let mut resp = make_version_resp("3.0", "1.0.0");
        resp.max_concurrent_jobs = Some(1);
        assert!(validate_version_response(&resp).is_ok());
    }

    /// Verifies: SRS-FUNC-020
    #[test]
    fn retry_backoff_doubles_but_is_capped() {
        assert_eq!(retry_backoff(1, 0), Duration::from_secs(1));
        assert_eq!(retry_backoff(1, 3), Duration::from_secs(8));
        // The cap matters within the allowed retry_max of 10: without it the
        // wait would grow to 60 * 2^9 s (~8.5 h).
        assert_eq!(retry_backoff(1, 10), MAX_RETRY_BACKOFF);
        assert_eq!(retry_backoff(60, 1), MAX_RETRY_BACKOFF);
        assert_eq!(retry_backoff(60, 100), MAX_RETRY_BACKOFF);
        assert_eq!(retry_backoff(0, 5), Duration::ZERO);
    }

    /// Verifies: SRS-FUNC-008
    #[test]
    fn evidence_extension_follows_the_content_type() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        assert!(is_json_content_type(&headers));
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
        assert!(is_json_content_type(&headers));
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/vnd.api+json"));
        assert!(is_json_content_type(&headers));
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        assert!(!is_json_content_type(&headers));
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
        assert!(!is_json_content_type(&headers));
        let empty = HeaderMap::new();
        assert!(!is_json_content_type(&empty));
    }
}
