//! Bounded JSON-RPC 2.0 `tools/call` and SSE response client for keyless MCP providers.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::types::ProviderError;

pub const MAX_PROVIDER_RESPONSE_BYTES: usize = 512 * 1024;
pub const MAX_PROVIDER_ERROR_BODY_BYTES: usize = 16 * 1024;
pub const MAX_PROVIDER_ERROR_SNIPPET: usize = 300;
pub const WEB_USER_AGENT: &str = "mehh-code/0.1";
pub const MIN_RETRY_AFTER_SECS: u64 = 5;
pub const MAX_RETRY_AFTER_SECS: u64 = 300;

/// Parsed payload extracted from an MCP `tools/call` response.
#[derive(Debug, Clone)]
pub struct McpToolResult {
    pub text: String,
    pub structured_content: Option<Value>,
}

/// Reads a `reqwest::Response` body up to `max_bytes`, respecting `deadline` and `cancel`.
pub async fn read_bounded_body(
    response: reqwest::Response,
    max_bytes: usize,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, ProviderError> {
    read_bounded_inner(response, max_bytes, deadline, cancel, false).await
}

/// Reads up to `max_bytes` prefix of a `reqwest::Response` body, truncating cleanly at `max_bytes`
/// instead of failing on oversized responses.
pub async fn read_bounded_prefix(
    response: reqwest::Response,
    max_bytes: usize,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, ProviderError> {
    read_bounded_inner(response, max_bytes, deadline, cancel, true).await
}

async fn read_bounded_inner(
    mut response: reqwest::Response,
    max_bytes: usize,
    deadline: Instant,
    cancel: &CancellationToken,
    truncate_at_limit: bool,
) -> Result<Vec<u8>, ProviderError> {
    if !truncate_at_limit {
        if let Some(len) = response.content_length() {
            if len > max_bytes as u64 {
                return Err(ProviderError::VendorUnavailable {
                    status: None,
                    detail: format!("Response exceeded {max_bytes} byte limit"),
                });
            }
        }
    }

    let initial_cap = response
        .content_length()
        .map(|l| (l as usize).min(max_bytes).min(256 * 1024))
        .unwrap_or_else(|| max_bytes.min(16 * 1024));
    let mut buf = Vec::with_capacity(initial_cap);
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);
    loop {
        let next_chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
            _ = &mut sleep => {
                return Err(ProviderError::VendorUnavailable {
                    status: None,
                    detail: "Request timed out while reading response body".to_string(),
                });
            }
            res = response.chunk() => res,
        };

        match next_chunk {
            Ok(Some(chunk)) => {
                if truncate_at_limit {
                    let remaining = max_bytes.saturating_sub(buf.len());
                    if chunk.len() >= remaining {
                        buf.extend_from_slice(&chunk[..remaining]);
                        break;
                    }
                    buf.extend_from_slice(&chunk);
                } else {
                    if buf.len().saturating_add(chunk.len()) > max_bytes {
                        return Err(ProviderError::VendorUnavailable {
                            status: None,
                            detail: format!("Response exceeded {max_bytes} byte limit"),
                        });
                    }
                    buf.extend_from_slice(&chunk);
                }
            }
            Ok(None) => break,
            Err(err) => {
                return Err(ProviderError::VendorUnavailable {
                    status: None,
                    detail: format!("Failed reading response body: {err}"),
                });
            }
        }
    }

    Ok(buf)
}

/// Reads up to `max_bytes` of an HTTP error body without failing when the error page is larger
/// or discarding HTTP status/`Retry-After` if the body stream stalls.
pub async fn read_error_body_snippet(
    mut response: reqwest::Response,
    max_bytes: usize,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<String, ProviderError> {
    let snippet_deadline = deadline.min(Instant::now() + Duration::from_secs(2));
    let mut buf = Vec::new();
    let sleep = tokio::time::sleep_until(snippet_deadline);
    tokio::pin!(sleep);
    while buf.len() < max_bytes {
        let next_chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
            _ = &mut sleep => break,
            res = response.chunk() => res,
        };
        match next_chunk {
            Ok(Some(chunk)) => {
                let take = chunk.len().min(max_bytes - buf.len());
                buf.extend_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Executes an HTTP request builder under cancellation and total deadline.
pub async fn send_cancellable_request(
    req: reqwest::RequestBuilder,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, ProviderError> {
    if cancel.is_cancelled() {
        return Err(ProviderError::Cancelled);
    }
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
        _ = tokio::time::sleep_until(deadline) => {
            return Err(ProviderError::VendorUnavailable {
                status: None,
                detail: "Request timed out".to_string(),
            });
        }
        res = req.send() => res,
    };

    resp.map_err(|err| ProviderError::VendorUnavailable {
        status: err.status().map(|s| s.as_u16()),
        detail: format!("HTTP request failed: {err}"),
    })
}

/// Clamps `Retry-After` seconds or HTTP-date into `[5s, 300s]`.
pub fn parse_retry_after(header: Option<&str>, now: SystemTime) -> Option<Duration> {
    let raw = header?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(
            secs.clamp(MIN_RETRY_AFTER_SECS, MAX_RETRY_AFTER_SECS),
        ));
    }
    let target_unix = parse_imf_fixdate(raw)?;
    let now_unix = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    let delta = target_unix.saturating_sub(now_unix);
    Some(Duration::from_secs(
        delta.clamp(MIN_RETRY_AFTER_SECS, MAX_RETRY_AFTER_SECS),
    ))
}

fn parse_imf_fixdate(raw: &str) -> Option<u64> {
    // e.g. "Wed, 21 Oct 2015 07:28:00 GMT"
    let mut parts = raw.split_whitespace();
    let dow = parts.next()?;
    let day_str = parts.next()?;
    let month_str = parts.next()?;
    let year_str = parts.next()?;
    let time_str = parts.next()?;
    let tz = parts.next()?;
    if parts.next().is_some() || tz != "GMT" || !dow.ends_with(',') {
        return None;
    }
    let day: u32 = day_str.parse().ok()?;
    let month: u32 = match month_str {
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
    let year: i64 = year_str.parse().ok()?;
    if !(1970..=9999).contains(&year) {
        return None;
    }
    let mut hms = time_str.split(':');
    let hour: u64 = hms.next()?.parse().ok()?;
    let minute: u64 = hms.next()?.parse().ok()?;
    let second: u64 = hms.next()?.parse().ok()?;
    if hms.next().is_some() || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    let days_u64 = u64::try_from(days).ok()?;
    days_u64
        .checked_mul(86_400)?
        .checked_add(hour.checked_mul(3_600)?)?
        .checked_add(minute.checked_mul(60)?)?
        .checked_add(second)
}

/// Converts Gregorian calendar date to days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let y = year.checked_sub(i64::from(month <= 2))?;
    let era = if y >= 0 { y } else { y.checked_sub(399)? } / 400;
    let yoe = y.checked_sub(era.checked_mul(400)?)?;
    let m = i64::from(month);
    let doy = 153i64
        .checked_mul(m.checked_add(if m > 2 { -3 } else { 9 })?)?
        .checked_add(2)?
        / 5
        + i64::from(day)
        - 1;
    let doe = yoe
        .checked_mul(365)?
        .checked_add(yoe / 4)?
        .checked_sub(yoe / 100)?
        .checked_add(doy)?;
    era.checked_mul(146_097)?
        .checked_add(doe)?
        .checked_sub(719_468)
}

pub fn snippet_for_error(raw: &str) -> String {
    let trimmed = raw.trim();
    let end = crate::core::output::floor_char_boundary(trimmed, MAX_PROVIDER_ERROR_SNIPPET);
    trimmed[..end].to_string()
}

pub fn is_rate_limit_message(message: &str) -> bool {
    let bytes = message.as_bytes();
    [
        b"rate limit".as_slice(),
        b"rate-limit".as_slice(),
        b"ratelimit".as_slice(),
        b"too many requests".as_slice(),
        b"quota exceeded".as_slice(),
        b"slow down".as_slice(),
    ]
    .iter()
    .any(|marker| super::html_markdown::contains_ascii_ci(bytes, marker))
        || has_word_429(message)
}

fn has_word_429(text: &str) -> bool {
    let bytes = text.as_bytes();
    text.match_indices("429").any(|(idx, _)| {
        let before_ok =
            idx == 0 || !(bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'_');
        let after = idx + 3;
        let after_ok =
            after >= bytes.len() || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
        before_ok && after_ok
    })
}

pub fn classify_http_status(status: u16, retry_after: Option<&str>, body_snippet: &str) -> ProviderError {
    let detail = if body_snippet.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {body_snippet}")
    };
    match status {
        429 => ProviderError::RateLimited {
            retry_after: parse_retry_after(retry_after, SystemTime::now()),
            detail,
        },
        400 => ProviderError::BadRequest(detail),
        _ => ProviderError::VendorUnavailable {
            status: Some(status),
            detail,
        },
    }
}

/// Splits strictly on SSE line endings (`\r\n`, `\r`, `\n`), preserving U+2028 / U+2029 inside JSON.
fn split_sse_lines(body: &str) -> impl Iterator<Item = &str> {
    body.split('\n')
        .flat_map(|line| line.strip_suffix('\r').unwrap_or(line).split('\r'))
}

fn decode_mcp_payload(payload: &str) -> Option<Result<McpToolResult, ProviderError>> {
    let trimmed = payload.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let data: Value = serde_json::from_str(trimmed).ok()?;
    if let Some(err) = data.get("error").filter(|v| !v.is_null()) {
        let msg = err
            .get("message")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| err.to_string());
        if is_rate_limit_message(&msg) {
            return Some(Err(ProviderError::RateLimited {
                retry_after: None,
                detail: snippet_for_error(&msg),
            }));
        }
        return Some(Err(ProviderError::VendorUnavailable {
            status: None,
            detail: format!("MCP JSON-RPC error: {}", snippet_for_error(&msg)),
        }));
    }

    let result = data.get("result")?;
    let texts: Vec<&str> = result
        .get("content")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
        .collect();

    if result.get("isError").and_then(|v| v.as_bool()) == Some(true) {
        let msg = if texts.is_empty() {
            "MCP tool call failed".to_string()
        } else {
            texts.join(" ")
        };
        if is_rate_limit_message(&msg) {
            return Some(Err(ProviderError::RateLimited {
                retry_after: None,
                detail: snippet_for_error(&msg),
            }));
        }
        return Some(Err(ProviderError::VendorUnavailable {
            status: None,
            detail: snippet_for_error(&msg),
        }));
    }

    let structured = result.get("structuredContent").filter(|v| !v.is_null()).cloned();
    let text = texts
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");

    if text.is_empty() && structured.is_none() {
        return Some(Err(ProviderError::VendorUnavailable {
            status: None,
            detail: "MCP response contained no text or structured content".to_string(),
        }));
    }

    Some(Ok(McpToolResult {
        text,
        structured_content: structured,
    }))
}

/// Parses either a direct JSON-RPC response body or an SSE `data: {...}` stream.
pub fn parse_mcp_response_body(body: &str) -> Result<McpToolResult, ProviderError> {
    let trimmed = body.trim();
    if trimmed.starts_with('{') {
        if let Some(parsed) = decode_mcp_payload(trimmed) {
            return parsed;
        }
    }

    let mut event_data: Vec<&str> = Vec::new();
    for line in split_sse_lines(body) {
        if line.is_empty() {
            if !event_data.is_empty() {
                let candidate = event_data.join("\n");
                event_data.clear();
                if let Some(parsed) = decode_mcp_payload(&candidate) {
                    return parsed;
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            event_data.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if !event_data.is_empty() {
        let candidate = event_data.join("\n");
        if let Some(parsed) = decode_mcp_payload(&candidate) {
            return parsed;
        }
    }

    Err(ProviderError::VendorUnavailable {
        status: None,
        detail: "Unrecognized MCP response shape".to_string(),
    })
}

/// POSTs a JSON-RPC 2.0 `tools/call` payload without requiring `initialize` handshake.
pub async fn call_mcp_tool(
    client: &reqwest::Client,
    url: &str,
    tool_name: &str,
    arguments: Value,
    extra_headers: &[(&str, &str)],
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<McpToolResult, ProviderError> {
    let deadline = Instant::now() + timeout;
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": tool_name,
            "arguments": arguments,
        }
    });

    let mut req = client
        .post(url)
        .header(reqwest::header::ACCEPT, "application/json, text/event-stream")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::USER_AGENT, WEB_USER_AGENT)
        .json(&payload);

    for &(k, v) in extra_headers {
        req = req.header(k, v);
    }

    let response = send_cancellable_request(req, deadline, cancel).await?;
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    if !(200..300).contains(&status) {
        let text =
            read_error_body_snippet(response, MAX_PROVIDER_ERROR_BODY_BYTES, deadline, cancel)
                .await?;
        return Err(classify_http_status(
            status,
            retry_after.as_deref(),
            &snippet_for_error(&text),
        ));
    }

    let bytes = read_bounded_body(response, MAX_PROVIDER_RESPONSE_BYTES, deadline, cancel).await?;
    let text = String::from_utf8_lossy(&bytes).into_owned();

    parse_mcp_response_body(&text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn test_parse_mcp_plain_json_and_structured_content() {
        let raw = r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"{}"}],"structuredContent":{"results":[{"url":"https://docs.rs"}]}}}"#;
        let parsed = parse_mcp_response_body(raw).unwrap();
        assert_eq!(parsed.text, "{}");
        assert!(parsed.structured_content.is_some());
    }

    #[test]
    fn test_parse_mcp_sse_preserves_unicode_line_separators() {
        let sse = concat!(
            "event: message\r\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"line1\u{2028}line2\u{2029}end\"}]}}\r\n\r\n"
        );
        let parsed = parse_mcp_response_body(sse).unwrap();
        assert_eq!(parsed.text, "line1\u{2028}line2\u{2029}end");
    }

    #[test]
    fn test_parse_mcp_is_error_rate_limit_classification() {
        let rl = r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"Rate limit exceeded (429)"}]}}"#;
        assert!(matches!(
            parse_mcp_response_body(rl),
            Err(ProviderError::RateLimited { .. })
        ));

        let non_rl = r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"Internal tool failure"}]}}"#;
        assert!(matches!(
            parse_mcp_response_body(non_rl),
            Err(ProviderError::VendorUnavailable { .. })
        ));

        let crawl_429 = r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"Error fetching: CRAWL_HTTP_429"}]}}"#;
        assert!(matches!(
            parse_mcp_response_body(crawl_429),
            Err(ProviderError::VendorUnavailable { .. })
        ));
    }

    #[test]
    fn test_parse_retry_after_clamps_bounds() {
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(
            parse_retry_after(Some("2"), now),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            parse_retry_after(Some("600"), now),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            parse_retry_after(Some("45"), now),
            Some(Duration::from_secs(45))
        );
        // 1700000000 = Tue, 14 Nov 2023 22:13:20 GMT -> +90s = 22:14:50 GMT
        assert_eq!(
            parse_retry_after(Some("Tue, 14 Nov 2023 22:14:50 GMT"), now),
            Some(Duration::from_secs(90))
        );
        assert_eq!(parse_retry_after(Some("not-a-date"), now), None);
    }

    #[test]
    fn test_parse_imf_fixdate_rejects_extreme_years_without_overflow() {
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(
            parse_retry_after(Some("Wed, 21 Oct 999999999999 07:28:00 GMT"), now),
            None
        );
        assert_eq!(
            parse_retry_after(Some("Wed, 21 Oct -9223372036854775808 07:28:00 GMT"), now),
            None
        );
        assert_eq!(
            parse_retry_after(Some("Wed, 21 Oct -100000000000000000 07:28:00 GMT"), now),
            None
        );
        assert_eq!(
            parse_retry_after(Some("Wed, 21 Oct 1969 07:28:00 GMT"), now),
            None
        );
        assert_eq!(days_from_civil(i64::MIN, 1, 1), None);
        assert_eq!(days_from_civil(i64::MAX, 12, 31), None);
    }

    #[tokio::test]
    async fn test_bounded_body_exceeds_512k_fails_cleanly() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let body = "a".repeat(MAX_PROVIDER_RESPONSE_BYTES + 1024);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let client = reqwest::Client::new();
        let res = call_mcp_tool(
            &client,
            &format!("http://{addr}/mcp"),
            "test_tool",
            json!({}),
            &[],
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(
            res,
            Err(ProviderError::VendorUnavailable { .. })
        ));
    }

    #[tokio::test]
    async fn test_cancellation_aborts_in_flight_mcp_call() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = accepted_tx.send(());
            let mut buf = [0u8; 256];
            let _ = sock.read(&mut buf).await;
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            let _ = accepted_rx.await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel_clone.cancel();
        });

        let client = reqwest::Client::new();
        let res = call_mcp_tool(
            &client,
            &format!("http://{addr}/mcp"),
            "test_tool",
            json!({}),
            &[],
            Duration::from_secs(5),
            &cancel,
        )
        .await;
        assert_eq!(res.unwrap_err(), ProviderError::Cancelled);
    }

    #[tokio::test]
    async fn test_oversized_429_preserves_status_and_retry_after() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let body = "x".repeat(MAX_PROVIDER_RESPONSE_BYTES + 1024);
            let resp = format!(
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 45\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n{body}"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let client = reqwest::Client::new();
        let err = call_mcp_tool(
            &client,
            &format!("http://{addr}/mcp"),
            "test_tool",
            json!({}),
            &[],
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                ProviderError::RateLimited {
                    retry_after: Some(d),
                    ..
                } if d == Duration::from_secs(45)
            ),
            "expected RateLimited(45s), got: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_stalled_429_error_body_preserves_status_and_retry_after() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let header = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 42\r\nContent-Type: text/html\r\n\r\npartial";
            let _ = sock.write_all(header.as_bytes()).await;
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let client = reqwest::Client::new();
        let start = Instant::now();
        let err = call_mcp_tool(
            &client,
            &format!("http://{addr}/mcp"),
            "test_tool",
            json!({}),
            &[],
            Duration::from_secs(8),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "stalled error body should time out quickly, took {:?}",
            start.elapsed()
        );
        assert!(
            matches!(
                err,
                ProviderError::RateLimited {
                    retry_after: Some(d),
                    ..
                } if d == Duration::from_secs(42)
            ),
            "expected RateLimited(42s) despite stalled body, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn mcp_rpc_joins_multi_text_blocks_parses_multiline_sse_and_rejects_non_2xx() {
        // 1. Multiple text blocks joined on success.
        let multi_block = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "content": [
                    { "type": "text", "text": "part1" },
                    { "type": "text", "text": "part2" }
                ]
            }
        })
        .to_string();
        let parsed_multi = parse_mcp_response_body(&multi_block).unwrap();
        assert_eq!(parsed_multi.text, "part1\npart2");

        // 2. Multi-line SSE data: event with CRLF.
        let sse = "event: message\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\r\ndata: \"result\":{\"content\":[{\"type\":\"text\",\"text\":\"sse-ok\"}]}}\r\n\r\n";
        let parsed_sse = parse_mcp_response_body(sse).unwrap();
        assert_eq!(parsed_sse.text, "sse-ok");

        // 3. Non-2xx 304 / 302 rejected cleanly instead of decoded.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        });
        let client = reqwest::Client::new();
        let err = call_mcp_tool(
            &client,
            &format!("http://{addr}/mcp"),
            "t",
            json!({}),
            &[],
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ProviderError::VendorUnavailable { status: Some(304), .. }), "got: {err:?}");
    }
}
