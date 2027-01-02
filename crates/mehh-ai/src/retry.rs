//! Exponential backoff retry policy, timeouts, error redaction, and response capping for LLM HTTP providers.

use std::time::Duration;

use futures::StreamExt;
use reqwest::header::HeaderMap;
use reqwest::StatusCode;
use tokio_util::sync::CancellationToken;

/// Default timeout while waiting for a provider's HTTP response headers.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Default timeout while waiting for the next streaming chunk from a provider.
pub const DEFAULT_STREAM_CHUNK_TIMEOUT: Duration = Duration::from_secs(120);

/// Maximum bytes read from an HTTP error response body before truncation.
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Maximum characters included in a formatted error message from an HTTP error body.
pub(crate) const MAX_ERROR_BODY_CHARS: usize = 4_096;

/// Maximum characters included in compact discovery/OAuth error snippets.
pub(crate) const MAX_COMPACT_ERROR_CHARS: usize = 512;

/// Controls what [`read_body_bytes_bounded`] does when a response exceeds `max_bytes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyOverflowMode {
    Truncate,
    Error,
}

/// Policy controlling retries for transient provider HTTP and transport failures.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
        }
    }
}

impl RetryPolicy {
    /// Computes exponential backoff duration for the zero-based retry attempt
    /// with bounded +/-20% jitter to avoid thundering-herd retries.
    pub fn backoff_for_attempt(&self, attempt: u32) -> Duration {
        let mult = 1u64 << attempt.min(10);
        let base = self.initial_backoff.saturating_mul(mult as u32).min(self.max_backoff);
        let base_ms = base.as_millis();
        if base_ms <= 5 {
            return base;
        }
        static JITTER_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = JITTER_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as u64;
        let mix = nanos ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let max_ms = self.max_backoff.as_millis();
        // Full jitter window inside [80%, 100%] when already at max_backoff so samples
        // spread evenly instead of piling up ~51% at the ceiling; [80%, 120%] otherwise.
        let pct = if base_ms >= max_ms {
            80 + u128::from(mix % 21)
        } else {
            80 + u128::from(mix % 41)
        };
        let jittered_ms = ((base_ms * pct) / 100).min(max_ms);
        Duration::from_millis(u64::try_from(jittered_ms).unwrap_or(u64::MAX))
    }
}

/// Terminal failure returned by `send_with_retry`.
#[derive(Debug)]
pub enum RetryFailure {
    Cancelled,
    Transport(String),
    HttpStatus { status: StatusCode, body: String },
}

#[expect(clippy::expect_used, reason = "static HTTP client initialization")]
static DEFAULT_HTTP_CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(|| {
        crate::http_safety::hardened_http_client_builder(
            crate::http_safety::DnsPolicy::AllowPrivate,
        )
        .connect_timeout(Duration::from_secs(15))
        .tcp_nodelay(true)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .pool_idle_timeout(Some(Duration::from_secs(90)))
        .http2_keep_alive_interval(Some(Duration::from_secs(30)))
        .http2_keep_alive_while_idle(true)
        .build()
        .expect("failed to build default HTTP client")
    });

/// Returns a shared pooled HTTP client configured with redirects disabled,
/// connect-time SSRF DNS protection, HTTP/2, keep-alives, and a connection timeout.
pub fn default_http_client() -> reqwest::Client {
    DEFAULT_HTTP_CLIENT.clone()
}

/// Polls trailing bytes briefly so HTTP/1.1 chunked `0\r\n\r\n` EOF is observed
/// and the connection can be returned to the idle Keep-Alive pool.
pub(crate) async fn drain_stream_for_keepalive<S, B, E>(stream: &mut S)
where
    S: futures::Stream<Item = Result<B, E>> + Unpin,
{
    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_millis(250), stream.next()).await {
            Ok(Some(Ok(_))) => continue,
            _ => break,
        }
    }
}

/// Returns true if an HTTP status code represents a transient error worth retrying.
pub fn is_retryable_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504 | 529)
}

/// Number of days from 1970-01-01 to the given civil date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Parses an RFC 7231 IMF-fixdate (e.g. `Wed, 21 Oct 2015 07:28:00 GMT`) into epoch seconds.
fn parse_http_date(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let weekday = parts.next()?;
    if !matches!(
        weekday,
        "Mon," | "Tue," | "Wed," | "Thu," | "Fri," | "Sat," | "Sun,"
    ) {
        return None;
    }
    let day = parts.next()?.parse::<i64>().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year = parts.next()?.parse::<i64>().ok()?;
    if !(1970..=9999).contains(&year) {
        return None;
    }
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => return None,
    };
    if day < 1 || day > days_in_month {
        return None;
    }
    let mut clock = parts.next()?.split(':');
    let hour = clock.next()?.parse::<u64>().ok()?;
    let minute = clock.next()?.parse::<u64>().ok()?;
    let second = clock.next()?.parse::<u64>().ok()?;
    if clock.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    if parts.next()? != "GMT" || parts.next().is_some() {
        return None;
    }
    let days = days_from_civil(year, month, day) as u64;
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// Parses `retry-after-ms`, integer `retry-after`, or an HTTP-date, clamped to 250ms–60s.
pub fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    const MIN_RETRY_AFTER_DELAY: Duration = Duration::from_millis(250);
    const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
    if let Some(val) = headers.get("retry-after-ms").and_then(|v| v.to_str().ok()) {
        if let Ok(ms) = val.trim().parse::<u64>() {
            return Some(
                Duration::from_millis(ms).clamp(MIN_RETRY_AFTER_DELAY, MAX_RETRY_DELAY),
            );
        }
    }
    if let Some(val) = headers.get("retry-after").and_then(|v| v.to_str().ok()) {
        let value = val.trim();
        if let Ok(secs) = value.parse::<u64>() {
            return Some(
                Duration::from_secs(secs).clamp(MIN_RETRY_AFTER_DELAY, MAX_RETRY_DELAY),
            );
        }
        if let Ok(secs_f) = value.parse::<f64>() {
            if secs_f.is_finite() && secs_f >= 0.0 {
                let dur = if secs_f < 1.0 {
                    Duration::from_secs_f64(secs_f)
                } else {
                    let rounded = secs_f.ceil().min(MAX_RETRY_DELAY.as_secs_f64()) as u64;
                    Duration::from_secs(rounded)
                };
                return Some(dur.clamp(MIN_RETRY_AFTER_DELAY, MAX_RETRY_DELAY));
            }
        }
        if let Some(epoch) = parse_http_date(value) {
            // HTTP-date is absolute: the delay is the time remaining, not the
            // epoch itself (which always exceeds the clamp).
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            return Some(
                Duration::from_secs(epoch.saturating_sub(now))
                    .clamp(MIN_RETRY_AFTER_DELAY, MAX_RETRY_DELAY),
            );
        }
    }
    None
}

/// Safely truncates an error body to at most `max_chars` characters on UTF-8 boundaries.
pub fn truncate_error_body(body: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    match body.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}...[truncated]", &body[..idx]),
        None => body.to_string(),
    }
}

/// Redacts credentials from an error body and caps it to `MAX_COMPACT_ERROR_CHARS`.
pub(crate) fn redact_error_body_compact(body: &str, secrets: &[&str]) -> String {
    redact_error_body_with_limit(body, secrets, MAX_COMPACT_ERROR_CHARS)
}

/// Removes credentials from a provider error body and caps its length to `max_chars`.
pub(crate) fn redact_error_body_with_limit(
    body: &str,
    secrets: &[&str],
    max_chars: usize,
) -> String {
    #[expect(clippy::expect_used, reason = "compile-time constant regex")]
    static JSON_SECRET: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?i)("(?:(?:access|refresh|id|client|api|auth|session|oauth|bearer|private)[_-]?(?:token|secret|key)|x[-_]api[-_]key|token|device_code|secret|authorization|password|cookie)"\s*:\s*)"(?:[^"\\]|\\.)*(?:"|$)"#,
        )
        .expect("valid secret-key regex")
    });
    #[expect(clippy::expect_used, reason = "compile-time constant regex")]
    static FORM_SECRET: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r##"(?i)((?:^|[&?\s;#"'(,:])(?:(?:access|refresh|id|client|api|auth|session|oauth|private)[_-]?(?:token|secret|key)|(?:aws[_-]?)?access[_-]?key[_-]?id|token|secret|authorization|key|signature|device_code|password)=)[^&\s"'<>]+"##,
        )
        .expect("valid form-secret regex")
    });
    #[expect(clippy::expect_used, reason = "compile-time constant regex")]
    static AUTH_SCHEME_TOKEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(bearer|basic)\s+[A-Za-z0-9._~+/=-]+").expect("valid auth regex")
    });
    #[expect(clippy::expect_used, reason = "compile-time constant regex")]
    static X_API_KEY_HEADER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?i)(x-api-key\s*:\s*)(?:"[^"]*(?:"|$)|'[^']*(?:'|$)|[^\s"'<>]+)"#)
            .expect("valid x-api-key regex")
    });

    // Replace exact request secrets in a single pass (longest alternative first)
    // so short values can never corrupt `[REDACTED]` markers inserted earlier.
    let mut candidates: Vec<String> = Vec::new();
    for secret in secrets.iter().copied().filter(|s| !s.is_empty()) {
        candidates.push(secret.to_string());
        if let Ok(quoted) = serde_json::to_string(secret) {
            let escaped = &quoted[1..quoted.len() - 1];
            if escaped != secret && !escaped.is_empty() {
                candidates.push(escaped.to_string());
            }
        }
        let encoded = crate::http_safety::percent_encode(secret);
        if encoded != secret && !encoded.is_empty() {
            candidates.push(encoded);
        }
    }
    let redacted = if !candidates.is_empty() {
        candidates.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        candidates.dedup();
        let pattern = candidates
            .iter()
            .map(|s| regex::escape(s))
            .collect::<Vec<_>>()
            .join("|");
        if let Ok(re) = regex::Regex::new(&pattern) {
            re.replace_all(body, "[REDACTED]").into_owned()
        } else {
            // Fail closed: single-pass longest-match scan that never re-matches inside `[REDACTED]`.
            let mut out = String::with_capacity(body.len());
            let mut pos = 0;
            while pos < body.len() {
                if let Some(matched) = candidates
                    .iter()
                    .find(|s| body[pos..].starts_with(s.as_str()))
                {
                    out.push_str("[REDACTED]");
                    pos += matched.len();
                } else if let Some(ch) = body[pos..].chars().next() {
                    out.push(ch);
                    pos += ch.len_utf8();
                } else {
                    break;
                }
            }
            out
        }
    } else {
        body.to_string()
    };
    let redacted = JSON_SECRET.replace_all(&redacted, r#"$1"[REDACTED]""#);
    let redacted = FORM_SECRET.replace_all(&redacted, "${1}[REDACTED]");
    let redacted = AUTH_SCHEME_TOKEN.replace_all(&redacted, "$1 [REDACTED]");
    let redacted = X_API_KEY_HEADER.replace_all(&redacted, "${1}[REDACTED]");
    let redacted = crate::http_safety::sensitive_token_regex().replace_all(&redacted, "[REDACTED]");
    // Truncate last: cutting first can remove the closing quote a regex needs,
    // leaving a secret prefix intact.
    truncate_error_body(&redacted, max_chars)
}

/// Collects credential-bearing values from custom request headers so transport/HTTP errors redact them.
pub(crate) fn collect_header_secrets(
    secrets: &mut Vec<String>,
    headers: Option<&std::collections::HashMap<String, String>>,
) {
    let Some(map) = headers else {
        return;
    };
    for (k, v) in map {
        let lower_name = k.trim().to_ascii_lowercase();
        let is_auth_header = lower_name.contains("auth")
            || lower_name.contains("key")
            || lower_name.contains("token")
            || lower_name.contains("secret")
            || lower_name.contains("password")
            || lower_name.contains("credential")
            || lower_name.contains("cookie");
        if !is_auth_header {
            continue;
        }
        let trimmed = v.trim();
        // Match http_safety::push_secret_if_meaningful: a 1–3 char "secret"
        // (e.g. X-Api-Key: a) would redact every occurrence of that char in
        // error text, destroying overflow/retry classification.
        if trimmed.len() < 4 && !crate::http_safety::has_sensitive_token_prefix(trimmed) {
            continue;
        }
        secrets.push(trimmed.to_string());
        if let Some(rest) = trimmed
            .get(..7)
            .filter(|p| p.eq_ignore_ascii_case("bearer "))
            .map(|_| trimmed[7..].trim())
            .filter(|s| !s.is_empty())
        {
            secrets.push(rest.to_string());
        } else if let Some(rest) = trimmed
            .get(..6)
            .filter(|p| p.eq_ignore_ascii_case("basic "))
            .map(|_| trimmed[6..].trim())
            .filter(|s| !s.is_empty())
        {
            secrets.push(rest.to_string());
        }
    }
}

fn is_non_retryable_transport_message(src_lower: &str) -> bool {
    src_lower.contains("tls")
        || src_lower.contains("certificate")
        || src_lower.contains("corrupt message")
        || src_lower.contains("handshake")
        || src_lower.contains("invalid contenttype")
        || src_lower.contains("unexpected message")
        || src_lower.contains("inappropriate message")
        || src_lower.contains("peer is incompatible")
        || src_lower.contains("peer misbehaved")
        || src_lower.contains("unrecognized name")
        || src_lower.contains("protocol version")
        || src_lower.contains("blocked ")
        || src_lower.contains("blocked:")
        || src_lower.contains("invalid url")
        || src_lower.contains("decode")
}

fn is_retryable_transport_message(src_lower: &str) -> bool {
    if is_non_retryable_transport_message(src_lower) {
        return false;
    }
    src_lower.contains("connection reset")
        || src_lower.contains("connection aborted")
        || src_lower.contains("broken pipe")
        || src_lower.contains("unexpected eof")
        || src_lower.contains("incomplete message")
        || src_lower.contains("connection closed before message completed")
        || src_lower.contains("goaway")
        || src_lower.contains("refused_stream")
        || src_lower.contains("stream reset")
        || src_lower.contains("refused stream")
        || src_lower.contains("stream error received: unexpected internal error")
        || src_lower.contains("connection error received: unexpected internal error")
        || src_lower.contains("stream error received: stream no longer needed")
        || src_lower.contains("connection error received: not a result of an error")
        || src_lower.contains("connection error received: detected excessive load")
}

fn is_retryable_transport_error(err: &reqwest::Error) -> bool {
    use std::error::Error as _;

    if err.is_builder() {
        return false;
    }
    // `reqwest::Error` appends ` for url (<url>)` to its Display output, so a
    // URL containing "tls", "decode", etc. must not make a transient failure
    // look non-retryable. Scan only the error kind text at the top level and
    // the underlying source chain.
    let top_level = err.to_string();
    let top_level_kind = top_level.split(" for url (").next().unwrap_or_default();
    if is_non_retryable_transport_message(&top_level_kind.to_ascii_lowercase()) {
        return false;
    }
    // Single pass over the source chain: a non-retryable signal anywhere in
    // the chain wins over retryable signals, so remember rather than return.
    let mut retryable_found = false;
    let mut source = err.source();
    while let Some(cur) = source {
        let src_lower = cur.to_string().to_ascii_lowercase();
        if cur
            .downcast_ref::<crate::http_safety::DnsPolicyBlockedError>()
            .is_some()
            || is_non_retryable_transport_message(&src_lower)
        {
            return false;
        }
        if !retryable_found {
            if let Some(io_err) = cur.downcast_ref::<std::io::Error>() {
                if matches!(
                    io_err.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::TimedOut
                ) {
                    retryable_found = true;
                }
            }
            if is_retryable_transport_message(&src_lower) {
                retryable_found = true;
            }
        }
        source = cur.source();
    }
    retryable_found || err.is_timeout() || err.is_connect()
}

/// Reads up to `max_bytes` from `resp` within `timeout`.
/// In [`BodyOverflowMode::Truncate`], stops cleanly on overflow or read timeout;
/// in [`BodyOverflowMode::Error`], rejects oversized `Content-Length`, overflow, and timeouts.
pub(crate) async fn read_body_bytes_bounded(
    resp: reqwest::Response,
    max_bytes: usize,
    timeout: Duration,
    overflow_mode: BodyOverflowMode,
    secrets: &[&str],
) -> Result<Vec<u8>, String> {
    if overflow_mode == BodyOverflowMode::Error
        && resp
            .content_length()
            .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(format!("Response body exceeded {max_bytes} byte limit"));
    }
    let initial_cap = resp
        .content_length()
        .map(|l| usize::try_from(l).unwrap_or(max_bytes).min(max_bytes).min(256 * 1024))
        .unwrap_or(0);
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::with_capacity(initial_cap);
    let read_fut = async {
        while let Some(chunk_res) = stream.next().await {
            let chunk = match chunk_res {
                Ok(c) => c,
                Err(e) => {
                    return match overflow_mode {
                        BodyOverflowMode::Truncate => Ok(()),
                        BodyOverflowMode::Error => {
                            let clean = redact_error_body_compact(
                                &e.without_url().to_string(),
                                secrets,
                            );
                            Err(format!("Failed to read response body: {clean}"))
                        }
                    };
                }
            };
            if chunk.is_empty() {
                continue;
            }
            let remaining = max_bytes.saturating_sub(buf.len());
            match overflow_mode {
                BodyOverflowMode::Truncate => {
                    let take = chunk.len().min(remaining);
                    buf.extend_from_slice(&chunk[..take]);
                    if buf.len() >= max_bytes {
                        break;
                    }
                }
                BodyOverflowMode::Error => {
                    if chunk.len() > remaining {
                        return Err(format!("Response body exceeded {max_bytes} byte limit"));
                    }
                    buf.extend_from_slice(&chunk);
                }
            }
        }
        Ok(())
    };
    match tokio::time::timeout(timeout, read_fut).await {
        Ok(Ok(())) => Ok(buf),
        Ok(Err(e)) => Err(e),
        Err(_) => match overflow_mode {
            BodyOverflowMode::Truncate => Ok(buf),
            BodyOverflowMode::Error => Err("Timed out reading response body".to_string()),
        },
    }
}

/// Reads at most `MAX_ERROR_BODY_BYTES` from a non-2xx response as raw text,
/// without character truncation. Callers that redact before truncating must use
/// this so a secret's closing delimiter is not cut off by an earlier cap.
pub async fn read_error_body_bytes_capped(resp: reqwest::Response) -> String {
    let bytes = read_body_bytes_bounded(
        resp,
        MAX_ERROR_BODY_BYTES,
        Duration::from_secs(10),
        BodyOverflowMode::Truncate,
        &[],
    )
    .await
    .unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Executes an HTTP request built by `build_request` with retry on transient errors.
pub async fn send_with_retry<F>(
    build_request: F,
    policy: &RetryPolicy,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, RetryFailure>
where
    F: Fn() -> reqwest::RequestBuilder,
{
    send_with_retry_with_secrets(build_request, policy, cancel, &[]).await
}

/// Executes an HTTP request with retry and redacts `secrets` from transport/HTTP errors.
pub async fn send_with_retry_with_secrets<F>(
    build_request: F,
    policy: &RetryPolicy,
    cancel: &CancellationToken,
    secrets: &[&str],
) -> Result<reqwest::Response, RetryFailure>
where
    F: Fn() -> reqwest::RequestBuilder,
{
    let mut attempt: u32 = 0;

    loop {
        if cancel.is_cancelled() {
            return Err(RetryFailure::Cancelled);
        }

        let send_fut = tokio::time::timeout(DEFAULT_REQUEST_TIMEOUT, build_request().send());
        let outcome = tokio::select! {
            _ = cancel.cancelled() => return Err(RetryFailure::Cancelled),
            res = send_fut => res,
        };

        match outcome {
            Ok(Ok(resp)) => {
                let status = resp.status();
                if status.is_success() {
                    return Ok(resp);
                }

                if is_retryable_status(status) && attempt < policy.max_retries {
                    let delay = parse_retry_after(resp.headers())
                        .unwrap_or_else(|| policy.backoff_for_attempt(attempt));
                    if status == StatusCode::TOO_MANY_REQUESTS {
                        let raw_body = tokio::select! {
                            _ = cancel.cancelled() => return Err(RetryFailure::Cancelled),
                            text = read_error_body_bytes_capped(resp) => text,
                        };
                        let lower = raw_body.to_ascii_lowercase();
                        if lower.contains("insufficient_quota")
                            || lower.contains("billing_hard_limit_reached")
                        {
                            let body = redact_error_body_with_limit(
                                &raw_body,
                                secrets,
                                MAX_ERROR_BODY_CHARS,
                            );
                            return Err(RetryFailure::HttpStatus { status, body });
                        }
                    } else {
                        drop(resp);
                    }
                    attempt += 1;
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(RetryFailure::Cancelled),
                        _ = tokio::time::sleep(delay) => {}
                    }
                    continue;
                }

                let raw_body = tokio::select! {
                    _ = cancel.cancelled() => return Err(RetryFailure::Cancelled),
                    text = read_error_body_bytes_capped(resp) => text,
                };
                let body = redact_error_body_with_limit(
                    &raw_body,
                    secrets,
                    MAX_ERROR_BODY_CHARS,
                );
                return Err(RetryFailure::HttpStatus { status, body });
            }
            Ok(Err(err)) => {
                // Request-builder errors (bad URL, invalid header) are
                // deterministic; retrying them only adds backoff delay.
                if attempt < policy.max_retries && is_retryable_transport_error(&err) {
                    let delay = policy.backoff_for_attempt(attempt);
                    attempt += 1;
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(RetryFailure::Cancelled),
                        _ = tokio::time::sleep(delay) => {}
                    }
                    continue;
                }
                let sanitized = redact_error_body_with_limit(
                    &err.without_url().to_string(),
                    secrets,
                    MAX_ERROR_BODY_CHARS,
                );
                return Err(RetryFailure::Transport(sanitized));
            }
            Err(_) => {
                if attempt < policy.max_retries {
                    let delay = policy.backoff_for_attempt(attempt);
                    attempt += 1;
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(RetryFailure::Cancelled),
                        _ = tokio::time::sleep(delay) => {}
                    }
                    continue;
                }
                return Err(RetryFailure::Transport(format!(
                    "Request timed out after {} seconds",
                    DEFAULT_REQUEST_TIMEOUT.as_secs()
                )));
            }
        }
    }
}

/// Converts a terminal `RetryFailure` into an `AssistantMessageEvent::Error`.
pub fn retry_failure_event(
    failure: RetryFailure,
    model: &crate::types::Model,
) -> crate::types::AssistantMessageEvent {
    let mut err_msg = crate::types::AssistantMessage::empty_for_model(model);
    let (reason, text) = match failure {
        RetryFailure::Cancelled => (
            crate::types::StopReason::Aborted,
            "Request was cancelled".to_string(),
        ),
        RetryFailure::HttpStatus { status, body } => (
            crate::types::StopReason::Error,
            format!("HTTP {status}: {body}"),
        ),
        RetryFailure::Transport(e) => (crate::types::StopReason::Error, e),
    };
    err_msg.stop_reason = reason;
    err_msg.error_message = Some(text);
    crate::types::AssistantMessageEvent::Error {
        reason,
        error: err_msg,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn test_is_retryable_status() {
        assert!(is_retryable_status(StatusCode::REQUEST_TIMEOUT));
        assert!(is_retryable_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(is_retryable_status(StatusCode::INTERNAL_SERVER_ERROR));
        assert!(is_retryable_status(StatusCode::BAD_GATEWAY));
        assert!(is_retryable_status(StatusCode::SERVICE_UNAVAILABLE));
        assert!(is_retryable_status(StatusCode::GATEWAY_TIMEOUT));
        assert!(is_retryable_status(StatusCode::from_u16(529).unwrap()));

        assert!(!is_retryable_status(StatusCode::BAD_REQUEST));
        assert!(!is_retryable_status(StatusCode::UNAUTHORIZED));
        assert!(!is_retryable_status(StatusCode::NOT_FOUND));
    }

    #[test]
    fn test_parse_retry_after() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "5".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(5)));

        headers.insert("retry-after-ms", "250".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_millis(250)));

        headers.insert("retry-after-ms", "999999".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(60)));
    }

    #[test]
    fn parse_retry_after_enforces_minimum_delay_floor() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "0".parse().unwrap());
        assert_eq!(
            parse_retry_after(&headers),
            Some(Duration::from_millis(250))
        );

        headers.insert("retry-after-ms", "0".parse().unwrap());
        assert_eq!(
            parse_retry_after(&headers),
            Some(Duration::from_millis(250))
        );

        headers.insert("retry-after-ms", "50".parse().unwrap());
        assert_eq!(
            parse_retry_after(&headers),
            Some(Duration::from_millis(250))
        );

        headers.insert("retry-after", "0.0".parse().unwrap());
        assert_eq!(
            parse_retry_after(&headers),
            Some(Duration::from_millis(250))
        );

        headers.insert(
            "retry-after",
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(
            parse_retry_after(&headers),
            Some(Duration::from_millis(250))
        );
    }

    #[tokio::test]
    async fn is_retryable_transport_error_rejects_ssrf_blocked_and_tls_even_when_is_connect() {
        let client = crate::http_safety::hardened_http_client_builder(
            crate::http_safety::DnsPolicy::PublicOnly,
        )
        .build()
        .unwrap();
        for url in [
            "http://localhost:9/",
            "http://metadata.google.internal/",
        ] {
            let err = client.get(url).send().await.unwrap_err();
            assert!(
                !is_retryable_transport_error(&err),
                "SSRF-blocked request to {url} must not be retryable: {err:#?}"
            );
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
            }
        });
        let tls_client = crate::http_safety::hardened_http_client_builder(
            crate::http_safety::DnsPolicy::AllowPrivate,
        )
        .build()
        .unwrap();
        let err = tls_client
            .get(format!("https://127.0.0.1:{}/", addr.port()))
            .send()
            .await
            .unwrap_err();
        assert!(
            !is_retryable_transport_error(&err),
            "TLS handshake/protocol error must not be retryable: {err:#?}"
        );
        let _ = server.await;
    }

    #[tokio::test]
    async fn is_retryable_transport_error_does_not_scan_url_text() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let client = crate::http_safety::hardened_http_client_builder(
            crate::http_safety::DnsPolicy::AllowPrivate,
        )
        .build()
        .unwrap();
        for path in ["/tls", "/decode", "/blocked:"] {
            let url = format!("http://{addr}{path}");
            let err = client.get(&url).send().await.unwrap_err();
            assert!(
                is_retryable_transport_error(&err),
                "transient connect failure to {url} must remain retryable: {err:#?}"
            );
        }
    }

    #[test]
    fn parse_retry_after_accepts_http_date_and_rejects_malformed() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "retry-after",
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        // A past HTTP-date means retry immediately, not sleep for the clamp.
        assert_eq!(
            parse_retry_after(&headers),
            Some(Duration::from_millis(250))
        );

        headers.insert(
            "retry-after",
            "Wed, 21 Oct 2015 07:28:00".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&headers), None);

        headers.insert("retry-after", "not-a-date".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[test]
    fn parse_retry_after_http_date_subtracts_current_time() {
        use std::time::{SystemTime, UNIX_EPOCH};
        fn format_http_date(epoch_secs: u64) -> String {
            const WD: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
            const MON: [&str; 12] = [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov",
                "Dec",
            ];
            let days = (epoch_secs / 86_400) as i64;
            let rem = epoch_secs % 86_400;
            let z = days + 719_468;
            let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
            let doe = z - era * 146_097;
            let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
            let mut y = yoe + era * 400;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let d = doy - (153 * mp + 2) / 5 + 1;
            let m = if mp < 10 { mp + 3 } else { mp - 9 };
            if m <= 2 {
                y += 1;
            }
            let wd = (days + 4).rem_euclid(7) as usize;
            format!(
                "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
                WD[wd],
                d,
                MON[(m - 1) as usize],
                y,
                rem / 3_600,
                (rem % 3_600) / 60,
                rem % 60
            )
        }

        let mut headers = HeaderMap::new();
        headers.insert(
            "retry-after",
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(
            parse_retry_after(&headers),
            Some(Duration::from_millis(250))
        );

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        headers.insert(
            "retry-after",
            format_http_date(now_secs + 5).parse().unwrap(),
        );
        let delay = parse_retry_after(&headers).expect("HTTP-date retry-after should parse");
        assert!(delay <= Duration::from_secs(5), "delay {delay:?} exceeds 5s");
    }

    #[test]
    fn parse_http_date_returns_epoch_seconds() {
        assert_eq!(
            parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(1_445_412_480)
        );
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
    }

    #[test]
    fn test_truncate_error_body_multibyte_safe() {
        let body = "\u{9519}\u{8BEF}\u{1F389}".repeat(3000);
        let truncated = truncate_error_body(&body, 100);
        assert!(truncated.ends_with("...[truncated]"));
    }

    #[tokio::test]
    async fn test_send_with_retry_recovers_from_429() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_srv = Arc::clone(&attempts);

        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let n = attempts_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                if n == 0 {
                    let resp = "HTTP/1.1 429 Too Many Requests\r\nretry-after-ms: 10\r\nContent-Length: 4\r\n\r\nbusy";
                    let _ = socket.write_all(resp.as_bytes()).await;
                } else {
                    let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                    let _ = socket.write_all(resp.as_bytes()).await;
                }
            }
        });

        let client = default_http_client();
        let url = format!("http://{addr}/test");
        let policy = RetryPolicy {
            max_retries: 2,
            initial_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(50),
        };
        let cancel = CancellationToken::new();

        let resp = send_with_retry(|| client.get(&url), &policy, &cancel)
            .await
            .expect("retry should succeed on second attempt");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.text().await.unwrap(), "ok");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_send_with_retry_does_not_retry_400() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_srv = Arc::clone(&attempts);

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                attempts_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let resp = "HTTP/1.1 400 Bad Request\r\nContent-Length: 11\r\n\r\nbad payload";
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let client = default_http_client();
        let url = format!("http://{addr}/test");
        let policy = RetryPolicy {
            max_retries: 3,
            initial_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(50),
        };
        let cancel = CancellationToken::new();

        let err = send_with_retry(|| client.get(&url), &policy, &cancel)
            .await
            .unwrap_err();
        match err {
            RetryFailure::HttpStatus { status, body } => {
                assert_eq!(status, StatusCode::BAD_REQUEST);
                assert_eq!(body, "bad payload");
            }
            other => panic!("Unexpected error variant: {:?}", other),
        }
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retry_failure_event_redacts_provider_secret_in_error_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let body = r#"{"error":"invalid_request","error_description":"bad key sk-ant-SECRETVALUE123"}"#;
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let client = default_http_client();
        let url = format!("http://{addr}/test");
        let policy = RetryPolicy {
            max_retries: 0,
            initial_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(5),
        };
        let cancel = CancellationToken::new();

        let failure = send_with_retry(|| client.get(&url), &policy, &cancel)
            .await
            .unwrap_err();
        let model = crate::types::Model {
            id: "test".to_string(),
            ..Default::default()
        };
        let event = retry_failure_event(failure, &model);
        let err_msg = match event {
            crate::types::AssistantMessageEvent::Error { error, .. } => {
                error.error_message.unwrap_or_default()
            }
            other => panic!("expected error event, got: {other:?}"),
        };
        assert!(
            !err_msg.contains("sk-ant-SECRETVALUE123"),
            "secret leaked into error message: {err_msg}"
        );
        assert!(
            err_msg.contains("[REDACTED]"),
            "expected redaction marker: {err_msg}"
        );
    }

    #[tokio::test]
    async fn retry_preserves_overflow_phrase_beyond_512_chars() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let padding = "x".repeat(700);
                let body = format!("{padding} context_length_exceeded");
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let client = default_http_client();
        let url = format!("http://{addr}/test");
        let policy = RetryPolicy {
            max_retries: 0,
            initial_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(5),
        };
        let cancel = CancellationToken::new();
        let failure = send_with_retry(|| client.get(&url), &policy, &cancel)
            .await
            .unwrap_err();
        match failure {
            RetryFailure::HttpStatus { body, .. } => {
                assert!(body.contains("context_length_exceeded"), "{body}");
            }
            other => panic!("expected HttpStatus, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn default_http_client_disables_redirects_and_blocks_metadata() {
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_hits = Arc::new(AtomicUsize::new(0));
        let target_hits_srv = Arc::clone(&target_hits);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = target_listener.accept().await {
                target_hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let redirect_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_addr = redirect_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = redirect_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let client = default_http_client();
        let resp = client
            .get(format!("http://{redirect_addr}/start"))
            .header("x-api-key", "sk-secret-do-not-forward")
            .send()
            .await
            .expect("302 response should be returned without following redirect");
        assert_eq!(resp.status(), StatusCode::FOUND);
        assert_eq!(
            target_hits.load(Ordering::SeqCst),
            0,
            "default_http_client must not follow redirects"
        );

        let metadata_res = client
            .get("http://metadata.google.internal/computeMetadata/v1/")
            .send()
            .await;
        assert!(
            metadata_res.is_err(),
            "default_http_client must block cloud metadata endpoints via SafeDnsResolver"
        );
    }

    #[tokio::test]
    async fn default_http_client_reuses_keep_alive_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            for _ in 0..2 {
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                socket.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let url = format!("http://{addr}/ping");
        let r1 = default_http_client().get(&url).send().await.unwrap();
        assert_eq!(r1.text().await.unwrap(), "ok");
        let r2 = default_http_client().get(&url).send().await.unwrap();
        assert_eq!(r2.text().await.unwrap(), "ok");

        server.await.unwrap();
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "separate default_http_client() handles must share one keep-alive pool"
        );
    }

    #[test]
    fn redact_error_body_with_limit_handles_secrets_patterns_and_multibyte_cap() {
        let raw = concat!(
            r#"{"access_token":"tok-abc","note":"echoed secret-xyz and Bearer abc.def-123 and sk-proj-99999"} "#,
            "\u{9519}\u{8BEF}\u{1F389}"
        );
        // Empty secret entries must be ignored rather than matching every char boundary.
        let redacted = redact_error_body_with_limit(raw, &["", "secret-xyz"], 500);
        assert!(!redacted.contains("tok-abc"), "{redacted}");
        assert!(!redacted.contains("secret-xyz"), "{redacted}");
        assert!(!redacted.contains("abc.def-123"), "{redacted}");
        assert!(!redacted.contains("sk-proj-99999"), "{redacted}");
        assert!(redacted.contains("[REDACTED]"), "{redacted}");
        assert!(redacted.contains("Bearer [REDACTED]"), "{redacted}");

        // Multibyte truncation must respect char boundaries and redact before truncating.
        let long_secret = "Q".repeat(200);
        let suffix = "\u{1F389}\u{9519}".repeat(10);
        let long_json = format!("{{\"password\":\"{long_secret}\"}} {suffix}");
        let capped = redact_error_body_with_limit(&long_json, &[], 32);
        assert!(!capped.contains(&long_secret[..20]), "{capped}");
        assert!(capped.contains("[REDACTED]"), "{capped}");
        assert!(capped.ends_with("...[truncated]"), "{capped}");
    }

    #[test]
    fn redact_error_body_covers_all_secret_token_prefixes() {
        let tokens = [
            "sk-ant-abcdefghijklmnop",
            "sk-proj-abcdefghijklmnop",
            "sk_live_abcdefghijklmnop",
            "rk_live_abcdefghijklmnop",
            "whsec_abcdefghijklmnop",
            "github_pat_abcdefghijklmnopqrst",
            "ghp_abcdefghijklmnopqrst",
            "gho_abcdefghijklmnopqrst",
            "ghu_abcdefghijklmnopqrst",
            "ghs_abcdefghijklmnopqrst",
            "ghr_abcdefghijklmnopqrst",
            "glpat-abcdefghijklmnop",
            "gloas-abcdefghijklmnop",
            "glrt-abcdefghijklmnop",
            "npm_abcdefghijklmnopqrstuvwx",
            "pypi-abcdefghijklmnopqrstuvwxyzABCDEF",
            "dop_v1_0123456789abcdef0123456789abcdef",
            "doo_v1_0123456789abcdef0123456789abcdef",
            "xoxb-abcdefghijklmno",
            "xoxp-abcdefghijklmno",
            "xoxs-abcdefghijklmno",
            "xoxa-abcdefghijklmno",
            "AIzaSyA1234567890abcdefghijklmnopQR",
            "hf_abcdefghijklmnopqrst",
            "gsk_abcdefghijklmnopqrst",
            "xai-abcdefgh",
            "fw_abcdefghijkl",
            "csk-abcdefghijkl",
            "pplx-abcdefghijkl",
            "AKIAIOSFODNN7EXAMPLE",
            "ASIAIOSFODNN7EXAMPLE",
            "ABSKabc+def/ghi=123456",
            "bedrock-api-key-abc+def/ghi=1234",
            "ya29.abcdefghijklmnopqrst",
            "SG.abcdefghijklmnop.abcdefghijklmnop",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signaturePart12345",
        ];
        assert!(tokens.len() >= 36);
        for token in tokens {
            let out = redact_error_body_with_limit(token, &[], 4096);
            assert_eq!(out, "[REDACTED]", "token {token}");
        }
    }

    #[tokio::test]
    async fn send_with_retry_with_secrets_redacts_non_token_shaped_secret() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let secret = "custom-passphrase-9988";
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let body = format!("unauthorized for {secret}");
                let resp = format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let client = default_http_client();
        let url = format!("http://{addr}/secret-test");
        let policy = RetryPolicy {
            max_retries: 0,
            initial_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(5),
        };
        let cancel = CancellationToken::new();

        let err = send_with_retry_with_secrets(
            || client.get(&url),
            &policy,
            &cancel,
            &["", secret],
        )
        .await
        .unwrap_err();
        match err {
            RetryFailure::HttpStatus { status, body } => {
                assert_eq!(status, StatusCode::UNAUTHORIZED);
                assert!(!body.contains(secret), "secret leaked: {body}");
                assert!(body.contains("[REDACTED]"), "missing marker: {body}");
            }
            other => panic!("expected HttpStatus, got {other:?}"),
        }
    }

    #[test]
    fn redact_preserves_hyphenated_identifiers_and_clamps_extreme_backoff() {
        let harmless = "Error in task-runner on disk-full while ask-user for mask-id";
        let out = redact_error_body_with_limit(harmless, &[], 4096);
        assert_eq!(out, harmless);

        let with_key = "Auth failed: sk-proj-99999 on task-runner";
        let redacted = redact_error_body_with_limit(with_key, &[], 4096);
        assert!(!redacted.contains("sk-proj-99999"));
        assert!(redacted.contains("task-runner"));

        for tok in [
            "xai-test12345678",
            "gsk_test1234567890",
            "hf_test1234567890",
            "ABSKTestBedrockToken123456",
            "bedrock-api-key-test12345678",
            "fw_test1234567890",
            "csk-test1234567890",
            "pplx-test1234567890",
        ] {
            let line = format!("Upstream failed with key {tok}");
            let red = redact_error_body_with_limit(&line, &[], 4096);
            assert!(!red.contains(tok), "leaked token prefix in {red}");
            assert!(red.contains("[REDACTED]"));
        }

        let mut hdrs = std::collections::HashMap::new();
        hdrs.insert("X-Custom-Auth".to_string(), "Bearer opaque-secret-value".to_string());
        hdrs.insert("User-Agent".to_string(), "mehh/0.1".to_string());
        let mut collected = Vec::new();
        collect_header_secrets(&mut collected, Some(&hdrs));
        assert!(collected.iter().any(|s| s == "opaque-secret-value"));
        assert!(!collected.iter().any(|s| s == "mehh/0.1"));

        let extreme = RetryPolicy {
            max_retries: 1,
            initial_backoff: Duration::from_secs(100),
            max_backoff: Duration::from_secs(u64::MAX / 2),
        };
        let d = extreme.backoff_for_attempt(0);
        assert!(d <= extreme.max_backoff && d >= Duration::from_secs(50));
    }

    #[tokio::test]
    async fn parse_retry_after_float_basic_secret_and_transient_reset_retry() {
        let mut h = HeaderMap::new();
        h.insert("retry-after", "1.2".parse().unwrap());
        assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(2)));

        let mut hdrs = std::collections::HashMap::new();
        hdrs.insert("Authorization".to_string(), "Basic dXNlcjpwYXNz".to_string());
        let mut secrets = Vec::new();
        collect_header_secrets(&mut secrets, Some(&hdrs));
        assert!(secrets.iter().any(|s| s == "dXNlcjpwYXNz"));

        // First accepted socket drops immediately before writing headers; second returns 200 OK.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        tokio::spawn(async move {
            for i in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                hits_bg.fetch_add(1, Ordering::SeqCst);
                if i == 0 {
                    drop(sock);
                } else {
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
                }
            }
        });
        let client = reqwest::Client::new();
        let url = format!("http://{addr}/");
        let policy = RetryPolicy {
            max_retries: 1,
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(20),
        };
        let resp = send_with_retry_with_secrets(
            || client.get(&url),
            &policy,
            &tokio_util::sync::CancellationToken::new(),
            &[],
        )
        .await
        .expect("transient EOF/reset on retryable GET should succeed on attempt 2");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn redact_extended_patterns_and_429_insufficient_quota_not_retried() {
        let raw = r#"{"id_token":"opaque-id","device_code":"dev-123"} access_token=form-at&refresh_token=form-rt ya29.googleOAuthToken123"#;
        let out = redact_error_body_with_limit(raw, &["abc", "abcdef"], 4096);
        assert!(!out.contains("opaque-id"), "{out}");
        assert!(!out.contains("dev-123"), "{out}");
        assert!(!out.contains("form-at"), "{out}");
        assert!(!out.contains("form-rt"), "{out}");
        assert!(!out.contains("ya29.googleOAuthToken123"), "{out}");

        let nested = redact_error_body_with_limit("prefix abcdef suffix", &["abc", "abcdef"], 4096);
        assert_eq!(nested, "prefix [REDACTED] suffix");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"error":{"code":"insufficient_quota"}}"#;
                let resp = format!(
                    "HTTP/1.1 429 Too Many Requests\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let client = reqwest::Client::new();
        let url = format!("http://{addr}/");
        let policy = RetryPolicy {
            max_retries: 3,
            initial_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(10),
        };
        let err = send_with_retry_with_secrets(
            || client.get(&url),
            &policy,
            &CancellationToken::new(),
            &[],
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            RetryFailure::HttpStatus {
                status: StatusCode::TOO_MANY_REQUESTS,
                ..
            }
        ));
        assert_eq!(hits.load(Ordering::SeqCst), 1, "permanent quota 429 must not retry");

        assert!(is_retryable_transport_message(
            "stream error received: refused stream before processing any application logic"
        ));
        assert!(is_retryable_transport_message(
            "connection error received: not a result of an error"
        ));
        assert!(is_retryable_transport_message(
            "stream error received: unexpected internal error encountered"
        ));
        assert!(!is_retryable_transport_message(
            "tls handshake failed: certificate verify failed"
        ));
    }

    #[test]
    fn retry_wave2_fixes_single_pass_redaction_patterns_float_retry_after_and_weekday() {
        // 1. Single-pass exact redaction does not corrupt `[REDACTED]` when secret is `"RED"`.
        let out = redact_error_body_with_limit("tok=SECRET123 and RED", &["SECRET123", "RED"], 512);
        assert_eq!(out, "tok=[REDACTED] and [REDACTED]");

        // 2. Expanded JSON/form/header redaction covers x-api-key, private_key, Basic, bare token=.
        let json = r#"{"x-api-key":"abc","private_key":"pem","other":"ok"}"#;
        let red_json = redact_error_body_with_limit(json, &[], 512);
        assert!(!red_json.contains("abc") && !red_json.contains("pem") && red_json.contains("ok"));
        let hdr = "Authorization: Basic dXNlcjpwYXNz x-api-key: k12345 x-api-key: 'qsecret' token=t999 aws_access_key_id=AKIA1234567890TEST";
        let red_hdr = redact_error_body_with_limit(hdr, &[], 512);
        assert!(
            !red_hdr.contains("dXNlcjpwYXNz")
                && !red_hdr.contains("k12345")
                && !red_hdr.contains("qsecret")
                && !red_hdr.contains("t999")
                && !red_hdr.contains("AKIA1234567890TEST")
        );
        let unclosed = redact_error_body_with_limit("x-api-key: \"unclosed-opaque-key", &[], 512);
        assert!(!unclosed.contains("unclosed-opaque-key"), "{unclosed}");

        // 3. Float Retry-After < 1s clamps accurately instead of rounding up to 1s.
        let mut hdrs = HeaderMap::new();
        hdrs.insert("retry-after", reqwest::header::HeaderValue::from_static("0.3"));
        assert_eq!(parse_retry_after(&hdrs), Some(Duration::from_millis(300)));

        // 4. Invalid weekday name rejected by parse_http_date.
        assert!(parse_http_date("Foo, 21 Oct 2015 07:28:00 GMT").is_none());
        assert!(parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT").is_some());
        assert!(parse_http_date("Thu, 29 Feb 2024 00:00:00 GMT").is_some());
    }

    #[test]
    fn form_secret_redacts_json_hash_paren_comma_and_colon_prefixes() {
        let cases = [
            (r#"{"msg":"token=tok_json_99"}"#, "tok_json_99"),
            ("https://example.com/cb#access_token=tok_hash_99", "tok_hash_99"),
            ("auth failed (api_key=tok_paren_99)", "tok_paren_99"),
            ("err,secret=tok_comma_99", "tok_comma_99"),
            ("hdr:token=tok_colon_99", "tok_colon_99"),
        ];
        for (input, secret) in cases {
            let redacted = redact_error_body_with_limit(input, &[], 512);
            assert!(
                !redacted.contains(secret),
                "secret {secret} leaked in {redacted:?} from {input:?}"
            );
            assert!(
                redacted.contains("[REDACTED]"),
                "expected [REDACTED] in {redacted:?} from {input:?}"
            );
        }
    }
}
