//! Amazon Bedrock ConverseStream API client, AWS SigV4 signer, EventStream binary framing, and event processing.

use std::collections::HashMap;
use std::time::SystemTime;
use futures::StreamExt;
use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::sha256_hex;

use crate::oauth::redact_error_body_with_limit;
use crate::retry::{
    default_http_client, retry_failure_event, send_with_retry_with_secrets, RetryPolicy,
    DEFAULT_STREAM_CHUNK_TIMEOUT,
};
use crate::stream::{create_event_stream, AssistantEventSender, AssistantEventStream, LlmProvider};
use crate::streaming_json::ToolCallArgumentsStream;
use crate::types::*;
use crate::anthropic::MIN_ANSWER_TOKENS;

type HmacSha256 = Hmac<Sha256>;

fn hex_encode(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len() * 2);
    for b in data {
        use std::fmt::Write;
        let _ = write!(&mut s, "{:02x}", b);
    }
    s
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    #[expect(clippy::expect_used, reason = "HMAC-SHA256 accepts keys of any length")]
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC can take key of any size");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn decode_percent_bytes(raw: &str) -> Vec<u8> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn canonicalize_sigv4_query(raw_query: &str) -> String {
    if raw_query.is_empty() {
        return String::new();
    }
    let mut pairs: Vec<(String, String)> = raw_query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let ek = crate::oauth::percent_encode_bytes(&decode_percent_bytes(k));
            let ev = crate::oauth::percent_encode_bytes(&decode_percent_bytes(v));
            (ek, ev)
        })
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_url_parts(url: &str) -> (String, String, String) {
    let lower_prefix_len = if url
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        8
    } else if url
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
    {
        7
    } else {
        0
    };
    let without_scheme = &url[lower_prefix_len..];

    let (before_frag, _) = without_scheme
        .split_once('#')
        .unwrap_or((without_scheme, ""));

    let (host_port, path, raw_query) = match before_frag.find(['/', '?']) {
        Some(idx) if before_frag.as_bytes()[idx] == b'/' => {
            let (h, pq) = before_frag.split_at(idx);
            match pq.split_once('?') {
                Some((p, q)) => (h, p, q),
                None => (h, pq, ""),
            }
        }
        Some(idx) => (&before_frag[..idx], "/", &before_frag[idx + 1..]),
        None => (before_frag, "/", ""),
    };

    (
        host_port.to_ascii_lowercase(),
        path.to_string(),
        canonicalize_sigv4_query(raw_query),
    )
}

struct SigV4Request<'a> {
    method: &'a str,
    url: &'a str,
    region: &'a str,
    service: &'a str,
    access_key: &'a str,
    secret_key: &'a str,
    session_token: Option<&'a str>,
    payload_hash: &'a str,
    amz_date: &'a str,
}

fn sign_aws_sigv4_with_hash(req: &SigV4Request<'_>) -> Vec<(String, String)> {
    let (host, path, canonical_query) = parse_url_parts(req.url);
    let date_stamp = if req.amz_date.is_ascii() {
        req.amz_date.get(..8).unwrap_or(req.amz_date)
    } else {
        ""
    };

    let mut signed_headers_map = vec![
        ("host", host.clone()),
        ("x-amz-content-sha256", req.payload_hash.to_string()),
        ("x-amz-date", req.amz_date.to_string()),
    ];
    if let Some(token) = req.session_token {
        signed_headers_map.push(("x-amz-security-token", token.to_string()));
    }
    signed_headers_map.sort_by(|a, b| a.0.cmp(b.0));

    let canonical_headers: String = signed_headers_map
        .iter()
        .map(|(k, v)| format!("{k}:{v}\n"))
        .collect();

    let signed_headers_names: String = signed_headers_map
        .iter()
        .map(|(k, _)| *k)
        .collect::<Vec<_>>()
        .join(";");

    // SigV4 canonical URIs are double-encoded for non-S3 services: a `%3A`
    // in the request path must appear as `%253A` in the string to sign.
    let canonical_path = path.replace('%', "%25");
    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        req.method.to_uppercase(),
        canonical_path,
        canonical_query,
        canonical_headers,
        signed_headers_names,
        req.payload_hash,
    );
    let canonical_request_hash = sha256_hex(canonical_request.as_bytes());

    let credential_scope = format!("{date_stamp}/{}/{}/aws4_request", req.region, req.service);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{}\n{}",
        req.amz_date,
        credential_scope,
        canonical_request_hash,
    );

    let k_secret = format!("AWS4{}", req.secret_key);
    let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, req.region.as_bytes());
    let k_service = hmac_sha256(&k_region, req.service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    // SigV4 signs by hex-encoding the raw HMAC digest. Hashing it a second
    // time with SHA-256 produces an invalid signature (403 InvalidSignature).
    let signature = hex_encode(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let auth_header = format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers_names}, Signature={signature}",
        req.access_key,
    );

    let mut out = vec![
        ("authorization".to_string(), auth_header),
        ("host".to_string(), host),
        ("x-amz-date".to_string(), req.amz_date.to_string()),
        ("x-amz-content-sha256".to_string(), req.payload_hash.to_string()),
    ];
    if let Some(token) = req.session_token {
        out.push(("x-amz-security-token".to_string(), token.to_string()));
    }
    out
}

/// Pure-Rust AWS SigV4 request signer.
/// Generates required headers including Authorization, Host, x-amz-date, and x-amz-content-sha256.
#[allow(clippy::too_many_arguments)]
pub fn sign_aws_sigv4(
    method: &str,
    url: &str,
    region: &str,
    service: &str,
    access_key: &str,
    secret_key: &str,
    session_token: Option<&str>,
    payload: &[u8],
    amz_date: &str,
) -> Vec<(String, String)> {
    let payload_hash = sha256_hex(payload);
    sign_aws_sigv4_with_hash(&SigV4Request {
        method,
        url,
        region,
        service,
        access_key,
        secret_key,
        session_token,
        payload_hash: &payload_hash,
        amz_date,
    })
}

/// A parsed EventStream frame.
#[derive(Debug, Clone, PartialEq)]
pub struct EventStreamMessage {
    pub headers: HashMap<String, String>,
    pub payload: Vec<u8>,
}

fn read_be_bytes<const N: usize>(bytes: &[u8], label: &str) -> Result<[u8; N], anyhow::Error> {
    bytes
        .get(..N)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| anyhow::anyhow!("{label}"))
}

fn decode_eventstream_headers(mut bytes: &[u8]) -> Result<HashMap<String, String>, anyhow::Error> {
    let mut headers = HashMap::new();
    while !bytes.is_empty() {
        if bytes.len() < 2 {
            anyhow::bail!("Invalid header prelude: too short");
        }
        let name_len = bytes[0] as usize;
        bytes = &bytes[1..];
        if bytes.len() < name_len + 1 {
            anyhow::bail!("Invalid header name length");
        }
        let name = std::str::from_utf8(&bytes[..name_len])?.to_string();
        bytes = &bytes[name_len..];

        let val_type = bytes[0];
        bytes = &bytes[1..];

        match val_type {
            0 => {
                headers.insert(name, "true".to_string());
            }
            1 => {
                headers.insert(name, "false".to_string());
            }
            2 => {
                if bytes.is_empty() {
                    anyhow::bail!("Header byte underflow");
                }
                headers.insert(name, (bytes[0] as i8).to_string());
                bytes = &bytes[1..];
            }
            3 => {
                let val = i16::from_be_bytes(read_be_bytes::<2>(bytes, "Header short underflow")?);
                headers.insert(name, val.to_string());
                bytes = &bytes[2..];
            }
            4 => {
                let val = i32::from_be_bytes(read_be_bytes::<4>(bytes, "Header int underflow")?);
                headers.insert(name, val.to_string());
                bytes = &bytes[4..];
            }
            5 => {
                let val = i64::from_be_bytes(read_be_bytes::<8>(bytes, "Header long underflow")?);
                headers.insert(name, val.to_string());
                bytes = &bytes[8..];
            }
            6 => {
                let len =
                    u16::from_be_bytes(read_be_bytes::<2>(bytes, "Header bytes length underflow")?)
                        as usize;
                bytes = &bytes[2..];
                if bytes.len() < len {
                    anyhow::bail!("Header byte array underflow");
                }
                bytes = &bytes[len..];
            }
            7 => {
                let len = u16::from_be_bytes(read_be_bytes::<2>(
                    bytes,
                    "Header string length underflow",
                )?) as usize;
                bytes = &bytes[2..];
                if bytes.len() < len {
                    anyhow::bail!("Header string value underflow");
                }
                let val = std::str::from_utf8(&bytes[..len])?.to_string();
                headers.insert(name, val);
                bytes = &bytes[len..];
            }
            8 => {
                let val =
                    i64::from_be_bytes(read_be_bytes::<8>(bytes, "Header timestamp underflow")?);
                headers.insert(name, val.to_string());
                bytes = &bytes[8..];
            }
            9 => {
                if bytes.len() < 16 {
                    anyhow::bail!("Header uuid underflow");
                }
                bytes = &bytes[16..];
            }
            other => anyhow::bail!("Unsupported header value type {other}"),
        }
    }
    Ok(headers)
}

/// Encodes an EventStream message into a binary frame with CRC32 checksums, failing closed on oversized headers or payloads.
#[cfg(test)]
fn try_encode_eventstream_frame(
    headers: &[(&str, &str)],
    payload: &[u8],
) -> anyhow::Result<Vec<u8>> {
    let mut headers_buf = Vec::new();
    for (name, val) in headers {
        let name_len = u8::try_from(name.len())
            .map_err(|_| anyhow::anyhow!("EventStream header name exceeds 255 bytes"))?;
        let val_len = u16::try_from(val.len())
            .map_err(|_| anyhow::anyhow!("EventStream header value exceeds 65535 bytes"))?;
        headers_buf.push(name_len);
        headers_buf.extend_from_slice(name.as_bytes());
        headers_buf.push(7u8); // type 7 = string
        headers_buf.extend_from_slice(&val_len.to_be_bytes());
        headers_buf.extend_from_slice(val.as_bytes());
    }

    let headers_len = u32::try_from(headers_buf.len())
        .map_err(|_| anyhow::anyhow!("EventStream headers exceed u32 length"))?;
    let total_usize = 12usize
        .checked_add(headers_buf.len())
        .and_then(|n| n.checked_add(payload.len()))
        .and_then(|n| n.checked_add(4))
        .ok_or_else(|| anyhow::anyhow!("EventStream frame length overflow"))?;
    let total_len = u32::try_from(total_usize)
        .map_err(|_| anyhow::anyhow!("EventStream frame exceeds u32 length"))?;

    let mut buf = Vec::with_capacity(total_usize);
    buf.extend_from_slice(&total_len.to_be_bytes());
    buf.extend_from_slice(&headers_len.to_be_bytes());
    let prelude_crc = crc32fast::hash(&buf[0..8]);
    buf.extend_from_slice(&prelude_crc.to_be_bytes());

    buf.extend_from_slice(&headers_buf);
    buf.extend_from_slice(payload);

    let message_crc = crc32fast::hash(&buf);
    buf.extend_from_slice(&message_crc.to_be_bytes());

    Ok(buf)
}

/// Helper encoding an EventStream message into a binary frame with CRC32 checksums.
#[cfg(test)]
fn encode_eventstream_frame(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    try_encode_eventstream_frame(headers, payload).unwrap_or_default()
}

/// Maximum buffered bytes allowed in EventStream parser before failing closed.
pub const MAX_EVENTSTREAM_BUFFER_BYTES: usize = 16 * 1024 * 1024;

/// Binary frame parser for AWS `application/vnd.amazon.eventstream` protocol.
pub struct EventStreamParser {
    buffer: Vec<u8>,
}

impl EventStreamParser {
    /// Creates a new empty EventStream parser.
    pub fn new() -> Self {
        Self {
            buffer: Vec::with_capacity(4096),
        }
    }

    /// Returns true when trailing incomplete bytes remain in the frame buffer.
    pub fn has_pending_bytes(&self) -> bool {
        !self.buffer.is_empty()
    }

    /// Feeds raw bytes into the parser and extracts all complete valid frames.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<EventStreamMessage>, anyhow::Error> {
        if self.buffer.len().saturating_add(chunk.len()) > MAX_EVENTSTREAM_BUFFER_BYTES {
            anyhow::bail!(
                "EventStream frame buffer exceeded {} bytes",
                MAX_EVENTSTREAM_BUFFER_BYTES
            );
        }
        self.buffer.extend_from_slice(chunk);
        let mut messages = Vec::new();
        let mut offset = 0usize;

        let result = (|| {
            while self.buffer.len() - offset >= 12 {
                let frame = &self.buffer[offset..];
                let total_len = u32::from_be_bytes(read_be_bytes::<4>(
                    &frame[0..4],
                    "EventStream prelude underflow",
                )?) as usize;
                let headers_len = u32::from_be_bytes(read_be_bytes::<4>(
                    &frame[4..8],
                    "EventStream prelude underflow",
                )?) as usize;
                let prelude_crc = u32::from_be_bytes(read_be_bytes::<4>(
                    &frame[8..12],
                    "EventStream prelude underflow",
                )?);

                if !(16..=MAX_EVENTSTREAM_BUFFER_BYTES).contains(&total_len)
                    || headers_len > total_len - 16
                {
                    anyhow::bail!(
                        "Invalid EventStream frame: total_len={total_len}, headers_len={headers_len}"
                    );
                }

                let calculated_prelude_crc = crc32fast::hash(&frame[0..8]);
                if calculated_prelude_crc != prelude_crc {
                    anyhow::bail!(
                        "EventStream prelude CRC mismatch: expected {prelude_crc}, got {calculated_prelude_crc}"
                    );
                }

                if frame.len() < total_len {
                    break;
                }

                let message_crc = u32::from_be_bytes(read_be_bytes::<4>(
                    &frame[total_len - 4..total_len],
                    "EventStream message CRC underflow",
                )?);
                let calculated_message_crc = crc32fast::hash(&frame[0..total_len - 4]);
                if calculated_message_crc != message_crc {
                    anyhow::bail!(
                        "EventStream message CRC mismatch: expected {message_crc}, got {calculated_message_crc}"
                    );
                }

                let headers_bytes = &frame[12..12 + headers_len];
                let headers = decode_eventstream_headers(headers_bytes)?;
                let payload_bytes = frame[12 + headers_len..total_len - 4].to_vec();

                messages.push(EventStreamMessage {
                    headers,
                    payload: payload_bytes,
                });

                offset += total_len;
            }
            Ok(messages)
        })();

        if offset > 0 {
            self.buffer.drain(0..offset);
        }

        result
    }
}

impl Default for EventStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

fn supports_prompt_caching(model: &Model) -> bool {
    if std::env::var("AWS_BEDROCK_FORCE_CACHE").as_deref() == Ok("1") {
        return true;
    }

    let id = model.id.to_lowercase();
    let name = model.name.to_lowercase();
    let candidates = [id.as_str(), name.as_str()];

    if candidates.iter().any(|s| {
        s.contains("nova-pro")
            || s.contains("nova-lite")
            || s.contains("nova-micro")
            || s.contains("nova-premier")
    }) {
        return true;
    }

    let has_claude_ref = candidates.iter().any(|s| s.contains("claude"));
    if !has_claude_ref {
        return false;
    }

    if candidates.iter().any(|s| {
        crate::model_discovery::parse_claude_version(s)
            .is_some_and(|v| v.major >= 4 || (v.major == 3 && v.minor == Some(7)))
    }) {
        return true;
    }
    if candidates.iter().any(|s| {
        s.contains("-4-")
            || s.contains("-4.")
            || s.contains("-4:")
            || s.ends_with("-4")
            || s.contains("sonnet-4")
            || s.contains("opus-4")
            || s.contains("haiku-4")
            || s.contains("sonnet 4")
            || s.contains("opus 4")
            || s.contains("haiku 4")
    }) {
        return true;
    }
    if candidates.iter().any(|s| {
        s.contains("claude-3-7-sonnet")
            || s.contains("claude-3-5-haiku")
            || s.contains("claude-3-5-sonnet-20241022-v2")
    }) {
        return true;
    }

    false
}

fn is_bedrock_1h_cache_model(model: &Model) -> bool {
    let candidates = [
        model.id.to_ascii_lowercase(),
        model.name.to_ascii_lowercase(),
    ];
    if !candidates.iter().any(|s| s.contains("claude")) {
        return false;
    }
    candidates.iter().any(|c| {
        crate::model_discovery::parse_claude_version(c)
            .is_some_and(|v| v.major >= 5 || (v.major == 4 && v.minor.unwrap_or(0) >= 5))
    })
}

fn normalize_bedrock_tool_call_id(id: &str) -> String {
    crate::transform_messages::sanitize_and_cap_tool_call_id(id, 64)
}

fn push_bedrock_message(
    messages: &mut Vec<serde_json::Value>,
    role: &str,
    parts: Vec<serde_json::Value>,
) {
    if parts.is_empty() {
        return;
    }
    if let Some(last) = messages.last_mut() {
        if last.get("role").and_then(|r| r.as_str()) == Some(role) {
            if let Some(existing) = last.get_mut("content").and_then(|c| c.as_array_mut()) {
                existing.extend(parts);
                return;
            }
        }
    }
    messages.push(serde_json::json!({
        "role": role,
        "content": parts,
    }));
}

fn bedrock_image_format(mime_type: &str) -> &'static str {
    match mime_type.trim().to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpeg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    }
}

/// Builds the JSON request payload for Amazon Bedrock ConverseStream API.
pub fn build_bedrock_request(
    model: &Model,
    context: &Context,
    options: &StreamOptions,
) -> serde_json::Value {
    build_bedrock_request_ref(model, ContextRef::from(context), options)
}

pub(crate) fn build_bedrock_request_ref(
    model: &Model,
    context: ContextRef<'_>,
    options: &StreamOptions,
) -> serde_json::Value {
    use crate::transform_messages::{split_error_tool_result_images, transform_messages_cow};
    use crate::unicode::sanitize_surrogates_cow;

    let base_system_text = context
        .system_prompt
        .map(sanitize_surrogates_cow)
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.into_owned());
    let mut extra_system_texts = Vec::new();

    let transformed_messages = transform_messages_cow(
        context.messages,
        model,
        Some(|id: &str, _m: &Model, _a: &AssistantMessage| normalize_bedrock_tool_call_id(id)),
    );

    let mut messages: Vec<serde_json::Value> = Vec::new();
    let is_claude = crate::model_discovery::is_anthropic_claude_model(model);
    let allow_empty_signature = model
        .compat
        .as_ref()
        .and_then(|c| c.allow_empty_signature)
        == Some(true);
    let mut has_seen_non_system = false;

    let mut i = 0;
    while i < transformed_messages.len() {
        let msg = &transformed_messages[i];
        if !matches!(msg, Message::System(_)) {
            has_seen_non_system = true;
        }
        match msg {
            Message::System(sys) => {
                let sanitized = sanitize_surrogates_cow(&sys.content);
                if !sanitized.trim().is_empty() {
                    if !has_seen_non_system {
                        extra_system_texts.push(sanitized.into_owned());
                    } else {
                        push_bedrock_message(
                            &mut messages,
                            "user",
                            vec![serde_json::json!({ "text": sanitized })],
                        );
                    }
                }
                i += 1;
            }
            Message::User(u) => {
                let mut content_parts: Vec<serde_json::Value> = match &u.content {
                    UserContent::Text(text) => {
                        let sanitized = sanitize_surrogates_cow(text);
                        if sanitized.trim().is_empty() {
                            Vec::new()
                        } else {
                            vec![serde_json::json!({ "text": sanitized })]
                        }
                    }
                    UserContent::Blocks(blocks) => blocks
                        .iter()
                        .filter_map(|b| match b {
                            UserContentBlock::Text(tc) => {
                                let sanitized = sanitize_surrogates_cow(&tc.text);
                                if sanitized.trim().is_empty() {
                                    None
                                } else {
                                    Some(serde_json::json!({ "text": sanitized }))
                                }
                            }
                            UserContentBlock::Image(img) => {
                                Some(serde_json::json!({
                                    "image": {
                                        "format": bedrock_image_format(&img.mime_type),
                                        "source": { "bytes": img.data }
                                    }
                                }))
                            }
                        })
                        .collect(),
                };
                if content_parts.is_empty() {
                    content_parts.push(serde_json::json!({ "text": "<empty>" }));
                }
                // A steering user can follow a ToolResult, which is also emitted
                // as role=user. Converse requires alternating roles, so merge
                // the parts into the existing user message instead.
                push_bedrock_message(&mut messages, "user", content_parts);
                i += 1;
            }
            Message::Assistant(a) => {
                let mut content_parts: Vec<serde_json::Value> = Vec::new();
                for block in &a.content {
                    match block {
                        AssistantContentBlock::Text(tc) => {
                            let sanitized = sanitize_surrogates_cow(&tc.text);
                            if !sanitized.trim().is_empty() {
                                content_parts.push(serde_json::json!({ "text": sanitized }));
                            }
                        }
                        AssistantContentBlock::Thinking(th) => {
                            if th.redacted == Some(true) {
                                if let Some(sig) = th
                                    .thinking_signature
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                {
                                    content_parts.push(serde_json::json!({
                                        "reasoningContent": { "redactedContent": sig }
                                    }));
                                }
                            } else {
                                let has_sig = th
                                    .thinking_signature
                                    .as_deref()
                                    .is_some_and(|s| !s.trim().is_empty());
                                if !has_sig && !allow_empty_signature {
                                    continue;
                                }
                                let mut reasoning_text = serde_json::Map::new();
                                reasoning_text.insert(
                                    "text".to_string(),
                                    serde_json::json!(sanitize_surrogates_cow(&th.thinking)),
                                );
                                if let Some(sig) = th
                                    .thinking_signature
                                    .as_deref()
                                    .filter(|s| !s.trim().is_empty())
                                {
                                    reasoning_text
                                        .insert("signature".to_string(), serde_json::json!(sig));
                                }
                                content_parts.push(serde_json::json!({
                                    "reasoningContent": { "reasoningText": reasoning_text }
                                }));
                            }
                        }
                        AssistantContentBlock::ToolCall(tc) => {
                            if options.tool_choice == Some(ToolChoice::None) {
                                let args_str = serde_json::to_string(&tc.arguments)
                                    .unwrap_or_else(|_| "{}".to_string());
                                content_parts.push(serde_json::json!({
                                    "text": format!("[Tool call: {}({args_str})]", tc.name)
                                }));
                            } else {
                                content_parts.push(serde_json::json!({
                                    "toolUse": {
                                        "toolUseId": tc.id,
                                        "name": tc.name,
                                        "input": tc.arguments,
                                    }
                                }));
                            }
                        }
                    }
                }
                push_bedrock_message(&mut messages, "assistant", content_parts);
                i += 1;
            }
            Message::ToolResult(_) => {
                let mut tool_results: Vec<serde_json::Value> = Vec::new();
                let mut error_images: Vec<serde_json::Value> = Vec::new();
                let mut j = i;
                while j < transformed_messages.len() {
                    if let Message::ToolResult(tr) = &transformed_messages[j] {
                        let split = if is_claude {
                            split_error_tool_result_images(tr)
                        } else {
                            None
                        };
                        let content_blocks = if let Some(ref s) = split {
                            &s.content
                        } else {
                            &tr.content
                        };
                        let mut contents = Vec::new();
                        for b in content_blocks {
                            match b {
                                ToolResultContentBlock::Text(tc) => {
                                    let sanitized = sanitize_surrogates_cow(&tc.text);
                                    if !sanitized.trim().is_empty() {
                                        contents.push(serde_json::json!({ "text": sanitized }));
                                    }
                                }
                                ToolResultContentBlock::Image(img) => {
                                    contents.push(serde_json::json!({
                                        "image": {
                                            "format": bedrock_image_format(&img.mime_type),
                                            "source": { "bytes": img.data }
                                        }
                                    }));
                                }
                            }
                        }
                        if contents.is_empty() {
                            contents.push(serde_json::json!({ "text": "<empty>" }));
                        }
                        if options.tool_choice == Some(ToolChoice::None) {
                            let mut text_parts = Vec::new();
                            for c in &contents {
                                if let Some(t) = c.get("text").and_then(|v| v.as_str()) {
                                    text_parts.push(t.to_string());
                                } else if c.get("image").is_some() {
                                    text_parts.push("[image]".to_string());
                                }
                            }
                            let prefix = if tr.is_error { "Tool error" } else { "Tool result" };
                            tool_results.push(serde_json::json!({
                                "text": format!("[{prefix} ({})]: {}", tr.tool_name, text_parts.join("\n"))
                            }));
                        } else {
                            tool_results.push(serde_json::json!({
                                "toolResult": {
                                    "toolUseId": tr.tool_call_id,
                                    "content": contents,
                                    "status": if tr.is_error { "error" } else { "success" }
                                }
                            }));
                        }
                        if let Some(s) = split {
                            error_images.push(serde_json::json!({ "text": sanitize_surrogates_cow(&s.caption) }));
                            for img in s.images {
                                error_images.push(serde_json::json!({
                                    "image": {
                                        "format": bedrock_image_format(&img.mime_type),
                                        "source": { "bytes": img.data }
                                    }
                                }));
                            }
                        }
                        j += 1;
                    } else {
                        break;
                    }
                }
                i = j;

                let mut combined_content = tool_results;
                combined_content.extend(error_images);
                push_bedrock_message(&mut messages, "user", combined_content);
            }
        }
    }

    let resolved_cache_retention = resolve_cache_retention(options.cache_retention);
    let caching_enabled = resolved_cache_retention != CacheRetention::None
        && supports_prompt_caching(model);
    let supports_long = model
        .compat
        .as_ref()
        .and_then(|c| c.supports_long_cache_retention)
        .unwrap_or_else(|| is_bedrock_1h_cache_model(model));
    let cache_point = if resolved_cache_retention == CacheRetention::Long && supports_long {
        serde_json::json!({ "type": "default", "ttl": "1h" })
    } else {
        serde_json::json!({ "type": "default" })
    };

    if messages.is_empty() {
        push_bedrock_message(
            &mut messages,
            "user",
            vec![serde_json::json!({ "text": "<empty>" })],
        );
    } else if messages
        .first()
        .and_then(|m| m.get("role"))
        .and_then(|r| r.as_str())
        == Some("assistant")
    {
        messages.insert(
            0,
            serde_json::json!({
                "role": "user",
                "content": [{ "text": "<empty>" }],
            }),
        );
    }

    if caching_enabled {
        let mut user_breakpoints = 0usize;
        for msg in messages.iter_mut().rev() {
            if msg.get("role").and_then(|r| r.as_str()) == Some("user") {
                if let Some(content_arr) =
                    msg.get_mut("content").and_then(|c| c.as_array_mut())
                {
                    content_arr.push(serde_json::json!({ "cachePoint": cache_point }));
                    user_breakpoints += 1;
                    if user_breakpoints >= 2 {
                        break;
                    }
                }
            }
        }
    }

    let mut req_map = serde_json::Map::new();
    req_map.insert("messages".to_string(), serde_json::Value::Array(messages));

    let mut sys_blocks = Vec::new();
    if let Some(base) = base_system_text {
        sys_blocks.push(serde_json::json!({ "text": base }));
        if caching_enabled {
            sys_blocks.push(serde_json::json!({ "cachePoint": cache_point }));
        }
        if !extra_system_texts.is_empty() {
            sys_blocks.push(serde_json::json!({ "text": extra_system_texts.join("\n\n") }));
        }
    } else if !extra_system_texts.is_empty() {
        sys_blocks.push(serde_json::json!({ "text": extra_system_texts.join("\n\n") }));
        if caching_enabled {
            sys_blocks.push(serde_json::json!({ "cachePoint": cache_point }));
        }
    }
    if !sys_blocks.is_empty() {
        req_map.insert(
            "system".to_string(),
            serde_json::Value::Array(sys_blocks),
        );
    }

    let has_declared_tools = context.tools.is_some_and(|t| !t.is_empty())
        && options.tool_choice != Some(ToolChoice::None);
    let forces_tool_use = has_declared_tools
        && matches!(
            options.tool_choice,
            Some(ToolChoice::Required | ToolChoice::Tool(_))
        );
    let is_sonnet_55 = is_claude
        && model.reasoning
        && crate::model_discovery::claude_version_for_model(model)
            .is_some_and(|cv| cv.is_sonnet && cv.major == 5 && cv.minor == Some(5));
    let profile = crate::model_discovery::model_thinking_profile(model);
    let adaptive_only_default = !forces_tool_use
        && is_claude
        && model.reasoning
        && options.reasoning.is_none()
        && crate::anthropic::uses_adaptive_thinking(model)
        && !profile.can_disable;
    let is_off_mapped_to_null = model
        .thinking_level_map
        .as_ref()
        .and_then(|m| m.get("off"))
        == Some(&None);
    let mapped_reasoning = options
        .reasoning
        .and_then(|r| crate::types::resolve_mapped_thinking_level(model, r));
    let effective_reasoning = if forces_tool_use {
        None
    } else if adaptive_only_default {
        Some(profile.default_level)
    } else if is_claude && model.reasoning {
        mapped_reasoning.filter(|r| *r != ThinkingLevel::Off)
    } else {
        None
    };
    let is_reasoning_off = options.reasoning == Some(ThinkingLevel::Off)
        || (options.reasoning.is_some() && mapped_reasoning == Some(ThinkingLevel::Off));
    let emit_sonnet_between_tools =
        is_sonnet_55 && is_reasoning_off && !forces_tool_use && !is_off_mapped_to_null;
    let mut effective_max_tokens = options.max_tokens.unwrap_or(model.max_tokens);
    let mut non_adaptive_budget: Option<u64> = None;
    let thinking_emitted = if let Some(ref reasoning_level) = effective_reasoning {
        if crate::anthropic::uses_adaptive_thinking(model) {
            true
        } else {
            let custom_override = options.thinking_budget_tokens.or_else(|| {
                if matches!(
                    reasoning_level,
                    ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max
                ) {
                    let b = options.thinking_budgets.as_ref();
                    let specific = match reasoning_level {
                        ThinkingLevel::Xhigh => b.and_then(|x| x.xhigh.or(x.high)),
                        ThinkingLevel::Max => b.and_then(|x| x.max.or(x.xhigh).or(x.high)),
                        _ => b.and_then(|x| x.high),
                    };
                    Some(specific.unwrap_or(32768))
                } else {
                    None
                }
            });
            let (adj_max, adj_budget) =
                crate::anthropic::adjust_max_tokens_for_thinking_with_override(
                    options.max_tokens,
                    model.max_tokens,
                    reasoning_level,
                    options.thinking_budgets.as_ref(),
                    custom_override.map(|b| b.min(32768)),
                );
            if adj_max >= MIN_ANSWER_TOKENS.saturating_mul(2) {
                effective_max_tokens = adj_max;
                let budget = adj_budget
                    .clamp(MIN_ANSWER_TOKENS, 32768)
                    .min(adj_max.saturating_sub(MIN_ANSWER_TOKENS));
                non_adaptive_budget = Some(budget);
                true
            } else {
                false
            }
        }
    } else {
        false
    };

    let supports_temperature = model
        .compat
        .as_ref()
        .and_then(|c| c.supports_temperature)
        .unwrap_or(true);
    let mut inference_config = serde_json::Map::new();
    // Claude on Bedrock rejects temperature != 1 when extended thinking is on.
    if supports_temperature {
        if let Some(temp) = options.temperature {
            if !thinking_emitted && !emit_sonnet_between_tools {
                inference_config.insert("temperature".to_string(), serde_json::json!(temp));
            }
        }
    }
    if options.max_tokens.is_some() || thinking_emitted {
        inference_config.insert("maxTokens".to_string(), serde_json::json!(effective_max_tokens));
    }
    if !inference_config.is_empty() {
        req_map.insert(
            "inferenceConfig".to_string(),
            serde_json::Value::Object(inference_config),
        );
    }

    let mut tool_specs: Vec<serde_json::Value> = if has_declared_tools {
        context
            .tools
            .map(|tools| {
                tools
                    .iter()
                    .map(|t| {
                        let desc = if t.description.trim().is_empty() {
                            t.name.as_str()
                        } else {
                            t.description.as_str()
                        };
                        serde_json::json!({
                            "toolSpec": {
                                "name": t.name,
                                "description": desc,
                                "inputSchema": {
                                    "json": t.parameters
                                }
                            }
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    // Bedrock Converse rejects requests containing toolUse/toolResult in history without toolConfig.
    if tool_specs.is_empty() && options.tool_choice != Some(ToolChoice::None) {
        let mut seen_hist_tools = std::collections::HashSet::new();
        for msg in transformed_messages.iter() {
            match msg {
                Message::Assistant(a) => {
                    for b in &a.content {
                        if let AssistantContentBlock::ToolCall(tc) = b {
                            if !tc.name.trim().is_empty() && seen_hist_tools.insert(tc.name.clone()) {
                                tool_specs.push(serde_json::json!({
                                    "toolSpec": {
                                        "name": tc.name,
                                        "description": tc.name,
                                        "inputSchema": {
                                            "json": { "type": "object", "properties": {} }
                                        }
                                    }
                                }));
                            }
                        }
                    }
                }
                Message::ToolResult(tr)
                    if !tr.tool_name.trim().is_empty()
                        && seen_hist_tools.insert(tr.tool_name.clone()) =>
                {
                    tool_specs.push(serde_json::json!({
                        "toolSpec": {
                            "name": tr.tool_name,
                            "description": tr.tool_name,
                            "inputSchema": {
                                "json": { "type": "object", "properties": {} }
                            }
                        }
                    }));
                }
                _ => {}
            }
        }
    }

    if !tool_specs.is_empty() {
        let supports_tool_cache = is_claude
            && model
                .compat
                .as_ref()
                .and_then(|c| c.supports_cache_control_on_tools)
                .unwrap_or(true);
        if caching_enabled && supports_tool_cache && has_declared_tools {
            tool_specs.push(serde_json::json!({ "cachePoint": cache_point }));
        }
        let mut tool_config = serde_json::Map::new();
        tool_config.insert("tools".to_string(), serde_json::Value::Array(tool_specs));
        if has_declared_tools {
            match options.tool_choice {
                Some(ToolChoice::Required) => {
                    tool_config.insert(
                        "toolChoice".to_string(),
                        serde_json::json!({ "any": {} }),
                    );
                }
                Some(ToolChoice::Tool(ref name)) => {
                    tool_config.insert(
                        "toolChoice".to_string(),
                        serde_json::json!({ "tool": { "name": name } }),
                    );
                }
                _ => {}
            }
        }
        req_map.insert(
            "toolConfig".to_string(),
            serde_json::Value::Object(tool_config),
        );
    }

    // Legacy models require budget_tokens >= MIN_ANSWER_TOKENS and < maxTokens;
    // Claude 5+ uses adaptive thinking + output_config.effort instead.
    if emit_sonnet_between_tools {
        req_map.insert(
            "additionalModelRequestFields".to_string(),
            serde_json::json!({
                "thinking": { "type": "between_tools" }
            }),
        );
    } else if let Some(ref reasoning_level) = effective_reasoning.filter(|_| thinking_emitted) {
        let supports_mid_convo = model
            .compat
            .as_ref()
            .and_then(|c| c.supports_mid_convo_effort)
            == Some(true);
        let push_mid_convo_betas = |betas: &mut Vec<&'static str>| {
            if supports_mid_convo {
                for beta in [
                    "mid-conversation-output-config-2026-07-01",
                    "thinking-binding-controls-2026-08-01",
                ] {
                    if !betas.contains(&beta) {
                        betas.push(beta);
                    }
                }
            }
        };
        if crate::anthropic::uses_adaptive_thinking(model) {
            let (mut thinking_val, output_config_val) =
                crate::anthropic::adaptive_thinking_payload(options, reasoning_level);
            if supports_mid_convo {
                if let Some(obj) = thinking_val.as_object_mut() {
                    obj.insert(
                        "block_binding".to_string(),
                        serde_json::json!({ "prefix_mismatch_behavior": "drop_block" }),
                    );
                }
            }
            let mut fields = serde_json::Map::new();
            fields.insert("thinking".to_string(), thinking_val);
            if let Some(cfg) = output_config_val {
                fields.insert("output_config".to_string(), cfg);
            }
            let mut betas: Vec<&'static str> = Vec::new();
            if options.thinking_display == Some(AnthropicThinkingDisplay::Updates) {
                betas.push("thinking-display-updates-2026-08-18");
            }
            push_mid_convo_betas(&mut betas);
            if !betas.is_empty() {
                fields.insert("anthropic_beta".to_string(), serde_json::json!(betas));
            }
            req_map.insert(
                "additionalModelRequestFields".to_string(),
                serde_json::Value::Object(fields),
            );
        } else if let Some(budget) = non_adaptive_budget {
            let mut fields = serde_json::Map::new();
            let mut thinking_obj = serde_json::json!({
                "type": "enabled",
                "budget_tokens": budget
            });
            if let Some(disp) = options.thinking_display {
                let disp_str = match disp {
                    AnthropicThinkingDisplay::Omitted => "omitted",
                    AnthropicThinkingDisplay::Updates => "updates",
                    AnthropicThinkingDisplay::Summarized => "summarized",
                };
                if let Some(obj) = thinking_obj.as_object_mut() {
                    obj.insert("display".to_string(), serde_json::json!(disp_str));
                }
            }
            if supports_mid_convo {
                if let Some(obj) = thinking_obj.as_object_mut() {
                    obj.insert(
                        "block_binding".to_string(),
                        serde_json::json!({ "prefix_mismatch_behavior": "drop_block" }),
                    );
                }
            }
            fields.insert("thinking".to_string(), thinking_obj);
            let mut betas: Vec<&'static str> = Vec::new();
            let supports_interleaved = crate::model_discovery::claude_version_for_model(model)
                .is_none_or(|v| v.major >= 4);
            if options.interleaved_thinking.unwrap_or(supports_interleaved) {
                betas.push("interleaved-thinking-2025-05-14");
            }
            if options.thinking_display == Some(AnthropicThinkingDisplay::Updates) {
                betas.push("thinking-display-updates-2026-08-18");
            }
            push_mid_convo_betas(&mut betas);
            if !betas.is_empty() {
                fields.insert("anthropic_beta".to_string(), serde_json::json!(betas));
            }
            req_map.insert(
                "additionalModelRequestFields".to_string(),
                serde_json::Value::Object(fields),
            );
        }
    }

    serde_json::Value::Object(req_map)
}

enum BedrockOpenBlock {
    Text { content_index: usize },
    Thinking { content_index: usize },
    ToolCall {
        content_index: usize,
        stream: Box<ToolCallArgumentsStream>,
    },
}

/// Streaming state machine processing Bedrock EventStream frames into AssistantMessageEvents.
pub struct BedrockStreamState {
    model: Model,
    output: AssistantMessage,
    started: bool,
    done: bool,
    pub received_terminal: bool,
    pub received_metadata: bool,
    open_blocks: HashMap<usize, BedrockOpenBlock>,
    secrets: Vec<String>,
    used_1h_cache: bool,
}

impl BedrockStreamState {
    /// Creates a new Bedrock stream state.
    pub fn new(model: &Model) -> Self {
        Self {
            model: model.clone(),
            output: AssistantMessage::empty_for_model(model),
            started: false,
            done: false,
            received_terminal: false,
            received_metadata: false,
            open_blocks: HashMap::new(),
            secrets: Vec::new(),
            used_1h_cache: false,
        }
    }

    /// Configures active request secrets to redact from any error messages.
    pub fn set_secrets(&mut self, secrets: Vec<String>) {
        self.secrets = secrets;
    }

    /// Marks whether this request used Bedrock's 1h TTL cache retention (2x input write cost).
    pub fn set_used_1h_cache(&mut self, used: bool) {
        self.used_1h_cache = used;
    }

    /// Marks the stream as aborted so `finish_into` emits an aborted terminal event.
    pub fn mark_aborted(&mut self, msg: &str) {
        crate::stream::mark_stream_status(
            &mut self.output,
            &self.secrets,
            StopReason::Aborted,
            msg,
        );
    }

    /// Marks the stream as failed so `finish_into` emits an error terminal event.
    pub fn mark_error(&mut self, msg: impl Into<String>) {
        let raw = msg.into();
        crate::stream::mark_stream_status(
            &mut self.output,
            &self.secrets,
            StopReason::Error,
            &raw,
        );
    }

    /// Processes a single decoded JSON payload from an EventStream frame and sends events.
    pub fn process_event(&mut self, json: &serde_json::Value, sender: &AssistantEventSender) {
        let mut batch = Vec::new();
        self.process_event_into(json, &mut batch);
        for ev in batch {
            sender.push(ev);
        }
    }

    /// Processes a single decoded JSON payload from an EventStream frame, appending to `events`.
    pub fn process_event_into(
        &mut self,
        json: &serde_json::Value,
        events: &mut Vec<AssistantMessageEvent>,
    ) {
        if self.done {
            return;
        }
        if !self.started {
            self.started = true;
            events.push(AssistantMessageEvent::Start {
                partial: self.output.clone(),
            });
        }

        // 0. In-band exceptions or errors
        if let Some(obj) = json.as_object() {
            for (k, v) in obj {
                if (k.ends_with("Exception") || k.ends_with("exception") || k == "error") && v.is_object() {
                    self.received_terminal = true;
                    let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or(k.as_str());
                    self.mark_error(format!("{k}: {msg}"));
                    self.finish_into(events);
                    return;
                }
            }
        }

        // 1. contentBlockStart
        if let Some(cbs) = json.get("contentBlockStart") {
            let block_idx = cbs.get("contentBlockIndex").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            if let Some(start) = cbs.get("start") {
                if let Some(tool_use) = start.get("toolUse") {
                    let tool_id = tool_use.get("toolUseId").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let name = tool_use.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();

                    if let Some(prev) = self.open_blocks.remove(&block_idx) {
                        self.close_open_block(prev, events);
                    }
                    let tool_call = ToolCall {
                        id: tool_id,
                        name,
                        arguments: serde_json::Map::new(),
                        arguments_error: None,
                        thought_signature: None,
                    };
                    self.output.content.push(AssistantContentBlock::ToolCall(tool_call));
                    let content_index = self.output.content.len() - 1;

                    self.open_blocks.insert(
                        block_idx,
                        BedrockOpenBlock::ToolCall {
                            content_index,
                            stream: Box::new(ToolCallArgumentsStream::new_deferred()),
                        },
                    );

                    events.push(AssistantMessageEvent::ToolCallStart {
                        content_index,
                        partial: self.output.clone(),
                    });
                }
            }
        }

        // 2. contentBlockDelta
        if let Some(cbd) = json.get("contentBlockDelta") {
            let block_idx = cbd.get("contentBlockIndex").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            if let Some(delta) = cbd.get("delta") {
                if let Some(text) = delta.get("text").and_then(|v| v.as_str()) {
                    let content_index = match self.open_blocks.get(&block_idx) {
                        Some(BedrockOpenBlock::Text { content_index }) => *content_index,
                        _ => {
                            if let Some(prev) = self.open_blocks.remove(&block_idx) {
                                self.close_open_block(prev, events);
                            }
                            self.output.content.push(AssistantContentBlock::Text(TextContent {
                                text: String::new(),
                                text_signature: None,
                            }));
                            let idx = self.output.content.len() - 1;
                            self.open_blocks.insert(block_idx, BedrockOpenBlock::Text { content_index: idx });
                            events.push(AssistantMessageEvent::TextStart {
                                content_index: idx,
                                partial: self.output.clone(),
                            });
                            idx
                        }
                    };

                    if let Some(AssistantContentBlock::Text(tc)) = self.output.content.get_mut(content_index) {
                        tc.text.push_str(text);
                    }
                    events.push(AssistantMessageEvent::TextDelta {
                        content_index,
                        delta: text.to_string(),
                        partial: self.output.metadata_clone(),
                    });
                } else if let Some(rc) = delta.get("reasoningContent") {
                    let content_index = match self.open_blocks.get(&block_idx) {
                        Some(BedrockOpenBlock::Thinking { content_index }) => *content_index,
                        _ => {
                            if let Some(prev) = self.open_blocks.remove(&block_idx) {
                                self.close_open_block(prev, events);
                            }
                            self.output.content.push(AssistantContentBlock::Thinking(ThinkingContent {
                                thinking: String::new(),
                                thinking_signature: None,
                                redacted: None,
                            }));
                            let idx = self.output.content.len() - 1;
                            self.open_blocks.insert(block_idx, BedrockOpenBlock::Thinking { content_index: idx });
                            events.push(AssistantMessageEvent::ThinkingStart {
                                content_index: idx,
                                partial: self.output.clone(),
                            });
                            idx
                        }
                    };

                    if let Some(th_text) = rc.get("text").and_then(|v| v.as_str()) {
                        if let Some(AssistantContentBlock::Thinking(th)) = self.output.content.get_mut(content_index) {
                            th.thinking.push_str(th_text);
                        }
                        events.push(AssistantMessageEvent::ThinkingDelta {
                            content_index,
                            delta: th_text.to_string(),
                            partial: self.output.metadata_clone(),
                        });
                    }
                    if let Some(sig) = rc.get("signature").and_then(|v| v.as_str()) {
                        if let Some(AssistantContentBlock::Thinking(th)) = self.output.content.get_mut(content_index) {
                            th.thinking_signature
                                .get_or_insert_with(String::new)
                                .push_str(sig);
                        }
                    }
                    if let Some(redacted_data) = rc.get("redactedContent").and_then(|v| v.as_str()) {
                        if let Some(AssistantContentBlock::Thinking(th)) = self.output.content.get_mut(content_index) {
                            th.redacted = Some(true);
                            th.thinking_signature = Some(redacted_data.to_string());
                            if th.thinking.is_empty() {
                                th.thinking = "[Reasoning redacted]".to_string();
                            }
                        }
                    }
                } else if let Some(tu) = delta.get("toolUse") {
                    if let Some(input_delta) = tu.get("input").and_then(|v| v.as_str()) {
                        if let Some(BedrockOpenBlock::ToolCall { content_index, stream }) = self.open_blocks.get_mut(&block_idx) {
                            let c_idx = *content_index;
                            if let Some(args) = stream.append_if_changed(input_delta) {
                                if let Some(AssistantContentBlock::ToolCall(tc)) = self.output.content.get_mut(c_idx) {
                                    tc.arguments = args.clone();
                                }
                            }
                            events.push(AssistantMessageEvent::ToolCallDelta {
                                content_index: c_idx,
                                delta: input_delta.to_string(),
                                partial: self.output.metadata_clone(),
                            });
                        }
                    }
                }
            }
        }

        // 3. contentBlockStop
        if let Some(cbs) = json.get("contentBlockStop") {
            let block_idx = cbs.get("contentBlockIndex").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            if let Some(open) = self.open_blocks.remove(&block_idx) {
                self.close_open_block(open, events);
            }
        }

        // 4. messageStop
        if let Some(ms) = json.get("messageStop") {
            self.received_terminal = true;
            if !self.output.stop_reason.is_terminal_failure() {
                if let Some(reason) = ms.get("stopReason").and_then(|v| v.as_str()) {
                    self.output.stop_reason = match reason {
                        "end_turn" | "stop_sequence" => StopReason::Stop,
                        "tool_use" => StopReason::ToolUse,
                        "max_tokens" => StopReason::Length,
                        "pause_turn" => StopReason::PauseTurn,
                        "model_context_window_exceeded" => StopReason::ContextExceeded,
                        "content_filtered" | "guardrail_intervened" | "refusal" => {
                            if self.output.error_message.is_none() {
                                self.output.error_message = Some(match reason {
                                    "guardrail_intervened" => {
                                        "Response blocked by Bedrock guardrail".to_string()
                                    }
                                    "refusal" => "The model refused to complete the request".to_string(),
                                    _ => "Response blocked by Bedrock content filter".to_string(),
                                });
                            }
                            StopReason::Refusal
                        }
                        _ => StopReason::Stop,
                    };
                }
            }
        }

        // 5. metadata
        if let Some(meta) = json.get("metadata") {
            let has_usage = meta.get("usage").is_some_and(|u| u.is_object());
            if has_usage {
                self.received_metadata = true;
            }
            if let Some(usage) = meta.get("usage").filter(|u| u.is_object()) {
                let input = usage.get("inputTokens").and_then(|v| v.as_u64()).unwrap_or(0);
                let output = usage.get("outputTokens").and_then(|v| v.as_u64()).unwrap_or(0);
                let total = usage.get("totalTokens").and_then(|v| v.as_u64()).unwrap_or(0);
                let cache_read = usage.get("cacheReadInputTokens").and_then(|v| v.as_u64()).unwrap_or(0);
                let cache_write = usage.get("cacheWriteInputTokens").and_then(|v| v.as_u64()).unwrap_or(0);

                // Bedrock `inputTokens` already excludes cached tokens, and Bedrock `totalTokens`
                // may omit cached tokens; take the max so cached tokens are never dropped.
                self.output.usage.input = input;
                self.output.usage.output = output;
                self.output.usage.cache_read = cache_read;
                self.output.usage.cache_write = cache_write;
                let computed_total = input
                    .saturating_add(output)
                    .saturating_add(cache_read)
                    .saturating_add(cache_write);
                self.output.usage.total_tokens = total.max(computed_total);
                self.output.usage.calculate_cost(&self.model.cost);
                if self.used_1h_cache && self.output.usage.cache_write > 0 {
                    // Bedrock 1h cache write bills at 2.0x base input token price (vs 1.25x for 5m TTL).
                    let rate_1h = if self.model.cost.input > 0.0 {
                        self.model.cost.input * 2.0
                    } else {
                        self.model.cost.cache_write
                    };
                    self.output.usage.cost.cache_write =
                        (self.output.usage.cache_write as f64 / 1_000_000.0) * rate_1h;
                    self.output.usage.cost.total = self.output.usage.cost.input
                        + self.output.usage.cost.output
                        + self.output.usage.cost.cache_read
                        + self.output.usage.cost.cache_write;
                }
            }
        }
    }

    /// Closes all active blocks and emits the terminal completion event.
    pub fn finish(&mut self, sender: &AssistantEventSender) -> AssistantMessage {
        let mut batch = Vec::new();
        let out = self.finish_into(&mut batch);
        for ev in batch {
            sender.push(ev);
        }
        out
    }

    fn close_open_block(&mut self, open: BedrockOpenBlock, events: &mut Vec<AssistantMessageEvent>) {
        match open {
            BedrockOpenBlock::Text { content_index } => {
                let content = if let Some(AssistantContentBlock::Text(tc)) =
                    self.output.content.get(content_index)
                {
                    tc.text.clone()
                } else {
                    String::new()
                };
                events.push(AssistantMessageEvent::TextEnd {
                    content_index,
                    content,
                    partial: self.output.clone(),
                });
            }
            BedrockOpenBlock::Thinking { content_index } => {
                let content = if let Some(AssistantContentBlock::Thinking(th)) =
                    self.output.content.get(content_index)
                {
                    th.thinking.clone()
                } else {
                    String::new()
                };
                events.push(AssistantMessageEvent::ThinkingEnd {
                    content_index,
                    content,
                    partial: self.output.clone(),
                });
            }
            BedrockOpenBlock::ToolCall {
                content_index,
                stream,
            } => {
                let (args, err) = stream.finish();
                let tool_call = if let Some(AssistantContentBlock::ToolCall(tc)) =
                    self.output.content.get_mut(content_index)
                {
                    tc.arguments = args;
                    tc.arguments_error = err;
                    tc.clone()
                } else {
                    return;
                };
                events.push(AssistantMessageEvent::ToolCallEnd {
                    content_index,
                    tool_call,
                    partial: self.output.clone(),
                });
            }
        }
    }

    /// Closes all active blocks and appends the terminal completion event to `events`.
    pub fn finish_into(&mut self, events: &mut Vec<AssistantMessageEvent>) -> AssistantMessage {
        let mut keys: Vec<usize> = self.open_blocks.keys().copied().collect();
        keys.sort();
        for k in keys {
            if let Some(open) = self.open_blocks.remove(&k) {
                self.close_open_block(open, events);
            }
        }

        if self.output.stop_reason == StopReason::Stop
            && self.output.content.iter().any(|b| matches!(b, AssistantContentBlock::ToolCall(_)))
        {
            self.output.stop_reason = StopReason::ToolUse;
        }

        if !self.done {
            self.done = true;
            if self.output.stop_reason.is_terminal_failure() {
                events.push(AssistantMessageEvent::Error {
                    reason: self.output.stop_reason,
                    error: self.output.clone(),
                });
            } else {
                events.push(AssistantMessageEvent::Done {
                    reason: self.output.stop_reason,
                    message: self.output.clone(),
                });
            }
        }

        self.output.clone()
    }
}

use crate::http_safety::{insert_custom_headers, non_empty_env};

fn extract_bedrock_region_from_base_url(base_url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(base_url.trim()).ok()?;
    let host = parsed.host_str()?;
    let without_prefix = host
        .strip_prefix("bedrock-runtime.")
        .or_else(|| host.strip_prefix("bedrock-runtime-fips."))?;
    let region = without_prefix
        .strip_suffix(".amazonaws.com.cn")
        .or_else(|| without_prefix.strip_suffix(".amazonaws.com"))?;
    if region.is_empty() || region.contains('.') {
        return None;
    }
    Some(region.to_string())
}

/// Dispatches a decoded Bedrock EventStream frame into `BedrockStreamState`.
/// Returns `true` when a fatal frame error/exception requires immediate stream termination.
pub fn process_eventstream_message_into(
    ev: &EventStreamMessage,
    state: &mut BedrockStreamState,
    batch: &mut Vec<AssistantMessageEvent>,
) -> bool {
    let msg_type = ev.headers.get(":message-type").map(|s| s.as_str());
    if msg_type == Some("exception") || msg_type == Some("error") {
        let exc = ev
            .headers
            .get(":exception-type")
            .or_else(|| ev.headers.get(":error-code"))
            .cloned()
            .unwrap_or_else(|| "Bedrock exception".to_string());
        let detail = if let Some(msg) = ev.headers.get(":error-message") {
            msg.clone()
        } else {
            String::from_utf8_lossy(&ev.payload).to_string()
        };
        state.mark_error(format!("{exc}: {detail}"));
        state.finish_into(batch);
        return true;
    }

    match serde_json::from_slice::<serde_json::Value>(&ev.payload) {
        Ok(json) => {
            let wrapped = match ev.headers.get(":event-type").map(|s| s.as_str()) {
                Some(event_type) if !event_type.is_empty() => match &json {
                    serde_json::Value::Object(map) if !map.contains_key(event_type) => {
                        serde_json::json!({ event_type: json })
                    }
                    _ => json,
                },
                _ => json,
            };
            state.process_event_into(&wrapped, batch);
            state.done && state.output.stop_reason.is_terminal_failure()
        }
        Err(e) => {
            if msg_type == Some("event") {
                state.mark_error(format!("Invalid JSON in Bedrock event frame: {e}"));
                state.finish_into(batch);
                true
            } else {
                false
            }
        }
    }
}

fn validate_bedrock_endpoint(model_base_url: &str, region: &str) -> Result<String, String> {
    if region.is_empty()
        || !region
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Err(format!("Invalid AWS Bedrock region: '{region}'"));
    }
    let base_url = if model_base_url.trim().is_empty() {
        format!("https://bedrock-runtime.{region}.amazonaws.com")
    } else {
        model_base_url.trim().trim_end_matches('/').to_string()
    };
    let parsed = reqwest::Url::parse(&base_url).map_err(|e| {
        format!(
            "Invalid AWS Bedrock base URL '{}': {e}",
            crate::http_safety::sanitize_url_for_error(&base_url)
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(format!(
            "Invalid AWS Bedrock base URL '{}': must use http or https with a host",
            crate::http_safety::sanitize_url_for_error(&base_url)
        ));
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

fn resolve_bedrock_region_and_base_url(model_base_url: &str) -> Result<(String, String), String> {
    let region = extract_bedrock_region_from_base_url(model_base_url)
        .or_else(|| non_empty_env("AWS_REGION"))
        .or_else(|| non_empty_env("AWS_DEFAULT_REGION"))
        .unwrap_or_else(|| "us-east-1".to_string());
    let base_url = validate_bedrock_endpoint(model_base_url, &region)?;
    Ok((region, base_url))
}

struct SigV4HeaderParams<'a> {
    url: &'a str,
    region: &'a str,
    access_key: &'a str,
    secret_key: &'a str,
    session_token: Option<&'a str>,
    payload_hash: &'a str,
    amz_date: &'a str,
}

fn build_sigv4_headers_with_hash(
    p: &SigV4HeaderParams<'_>,
) -> Result<Vec<(reqwest::header::HeaderName, reqwest::header::HeaderValue)>, String> {
    let sig_headers = sign_aws_sigv4_with_hash(&SigV4Request {
        method: "POST",
        url: p.url,
        region: p.region,
        service: "bedrock",
        access_key: p.access_key,
        secret_key: p.secret_key,
        session_token: p.session_token,
        payload_hash: p.payload_hash,
        amz_date: p.amz_date,
    });
    let mut out = Vec::with_capacity(sig_headers.len());
    for (name, val) in sig_headers {
        let h_name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| format!("Invalid SigV4 header name '{name}': {e}"))?;
        let h_val = reqwest::header::HeaderValue::from_str(&val)
            .map_err(|e| format!("Invalid SigV4 header value for '{name}': {e}"))?;
        out.push((h_name, h_val));
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn build_sigv4_headers(
    url: &str,
    region: &str,
    access_key: &str,
    secret_key: &str,
    session_token: Option<&str>,
    body_bytes: &[u8],
    amz_date: &str,
) -> Result<Vec<(reqwest::header::HeaderName, reqwest::header::HeaderValue)>, String> {
    let payload_hash = sha256_hex(body_bytes);
    build_sigv4_headers_with_hash(&SigV4HeaderParams {
        url,
        region,
        access_key,
        secret_key,
        session_token,
        payload_hash: &payload_hash,
        amz_date,
    })
}

/// Provider for Amazon Bedrock ConverseStream API.
pub struct BedrockProvider {
    client: reqwest::Client,
}

impl BedrockProvider {
    /// Creates a new Bedrock provider with default HTTP client.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a new Bedrock provider with the given HTTP client.
    pub fn with_client(client: reqwest::Client) -> Self {
        Self { client }
    }
}

impl Default for BedrockProvider {
    fn default() -> Self {
        Self {
            client: default_http_client(),
        }
    }
}

impl LlmProvider for BedrockProvider {
    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: &StreamOptions,
        cancel: tokio_util::sync::CancellationToken,
    ) -> AssistantEventStream {
        self.stream_borrowed(model, ContextRef::from(context), options, cancel)
    }

    fn stream_borrowed(
        &self,
        model: &Model,
        context: ContextRef<'_>,
        options: &StreamOptions,
        cancel: tokio_util::sync::CancellationToken,
    ) -> AssistantEventStream {
        let (sender, stream) = create_event_stream();
        let client = self.client.clone();
        let model = model.clone();
        let options = options.clone();
        let body_res = serde_json::to_vec(&build_bedrock_request_ref(&model, context, &options))
            .map_err(|e| format!("Failed to serialize Bedrock request body: {e}"));

        tokio::spawn(async move {
            let body_bytes = match body_res {
                Ok(b) => bytes::Bytes::from(b),
                Err(msg) => {
                    let mut err_msg = AssistantMessage::empty_for_model(&model);
                    err_msg.stop_reason = StopReason::Error;
                    err_msg.error_message = Some(msg);
                    let _ = sender
                        .send(AssistantMessageEvent::Error {
                            reason: StopReason::Error,
                            error: err_msg,
                        })
                        .await;
                    return;
                }
            };
            if model.id.trim().is_empty() {
                let mut err_msg = AssistantMessage::empty_for_model(&model);
                err_msg.stop_reason = StopReason::Error;
                err_msg.error_message = Some("AWS Bedrock model ID is empty".to_string());
                let _ = sender
                    .send(AssistantMessageEvent::Error {
                        reason: StopReason::Error,
                        error: err_msg,
                    })
                    .await;
                return;
            }

            let (region, base_url) = match resolve_bedrock_region_and_base_url(&model.base_url) {
                Ok(pair) => pair,
                Err(e) => {
                    let mut err_msg = AssistantMessage::empty_for_model(&model);
                    err_msg.stop_reason = StopReason::Error;
                    err_msg.error_message = Some(e);
                    let _ = sender
                        .send(AssistantMessageEvent::Error {
                            reason: StopReason::Error,
                            error: err_msg,
                        })
                        .await;
                    return;
                }
            };

            // Bedrock model IDs can contain ':' or '/' (e.g. "...-v1:0" or inference profile ARNs),
            // which must be percent-encoded in the path. The signer double-encodes '%'.
            let encoded_model_id = crate::oauth::percent_encode(model.id.trim());
            let raw_url = match reqwest::Url::parse(&base_url) {
                Ok(mut parsed) => {
                    let base_path = parsed.path().trim_end_matches('/').to_string();
                    if base_path.ends_with("/converse-stream") {
                        parsed.set_path(&base_path);
                    } else {
                        parsed.set_path(&format!("{base_path}/model/{encoded_model_id}/converse-stream"));
                    }
                    parsed.to_string()
                }
                Err(_) => format!("{base_url}/model/{encoded_model_id}/converse-stream"),
            };
            let url = match crate::http_safety::validate_provider_url(&raw_url) {
                Ok(u) => u.to_string(),
                Err(e) => {
                    let mut err_msg = AssistantMessage::empty_for_model(&model);
                    err_msg.stop_reason = StopReason::Error;
                    err_msg.error_message = Some(e.to_string());
                    let _ = sender
                        .send(AssistantMessageEvent::Error {
                            reason: StopReason::Error,
                            error: err_msg,
                        })
                        .await;
                    return;
                }
            };

            let explicit_key = crate::http_safety::non_empty_trimmed(options.api_key.as_deref());
            let env_secret_key = crate::http_safety::non_empty_env("AWS_SECRET_ACCESS_KEY");
            let looks_like_iam_access_key_id = |k: &str| {
                let k = k.trim();
                k.len() >= 16
                    && k.len() <= 128
                    && (k.starts_with("AKIA")
                        || k.starts_with("ASIA")
                        || k.starts_with("AIDA")
                        || k.starts_with("AROA")
                        || k.starts_with("AIPA")
                        || k.starts_with("ANPA")
                        || k.starts_with("ANVA")
                        || k.starts_with("APKA"))
                    && k.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            };
            let explicit_is_iam = explicit_key.as_deref().is_some_and(looks_like_iam_access_key_id);
            let (bearer, sigv4_creds) = if let Some(ref key) = explicit_key {
                if explicit_is_iam {
                    let Some(sk) = env_secret_key else {
                        let mut err_msg = AssistantMessage::empty_for_model(&model);
                        err_msg.stop_reason = StopReason::Error;
                        err_msg.error_message = Some(
                            "AWS_SECRET_ACCESS_KEY must be set when authenticating with an IAM access key ID (AKIA/ASIA)"
                                .to_string(),
                        );
                        let _ = sender
                            .send(AssistantMessageEvent::Error {
                                reason: StopReason::Error,
                                error: err_msg,
                            })
                            .await;
                        return;
                    };
                    // Only attach AWS_SESSION_TOKEN for temporary STS credentials (ASIA...).
                    let st = if key.starts_with("AKIA") {
                        None
                    } else {
                        crate::http_safety::non_empty_env("AWS_SESSION_TOKEN")
                    };
                    (None, Some((key.clone(), sk, st)))
                } else {
                    (Some(key.clone()), None)
                }
            } else if let Some(b) = crate::http_safety::non_empty_env("AWS_BEARER_TOKEN_BEDROCK")
                .or_else(|| crate::http_safety::non_empty_env("BEDROCK_API_KEY"))
            {
                (Some(b), None)
            } else {
                let ak = crate::http_safety::non_empty_env("AWS_ACCESS_KEY_ID");
                let st = crate::http_safety::non_empty_env("AWS_SESSION_TOKEN");
                match (ak, env_secret_key) {
                    (Some(ak), Some(sk)) => {
                        let effective_st = if ak.starts_with("AKIA") { None } else { st };
                        (None, Some((ak, sk, effective_st)))
                    }
                    _ => {
                        let mut err_msg = AssistantMessage::empty_for_model(&model);
                        err_msg.stop_reason = StopReason::Error;
                        err_msg.error_message = Some(
                            "AWS Bedrock credentials missing: set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY (or AWS_BEARER_TOKEN_BEDROCK / BEDROCK_API_KEY)"
                                .to_string(),
                        );
                        let _ = sender
                            .send(AssistantMessageEvent::Error {
                                reason: StopReason::Error,
                                error: err_msg,
                            })
                            .await;
                        return;
                    }
                }
            };

            let mut secrets_owned: Vec<String> = Vec::new();
            if let Some(ref b) = bearer {
                secrets_owned.push(b.clone());
            }
            if let Some((ref ak, ref sk, ref st)) = sigv4_creds {
                secrets_owned.push(ak.clone());
                secrets_owned.push(sk.clone());
                if let Some(ref token) = st {
                    secrets_owned.push(token.clone());
                }
            }
            crate::retry::collect_header_secrets(&mut secrets_owned, model.headers.as_ref());
            crate::retry::collect_header_secrets(&mut secrets_owned, options.headers.as_ref());
            let secret_refs: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();

            let mut base_headers = reqwest::header::HeaderMap::new();
            base_headers.insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static("application/json"),
            );
            base_headers.insert(
                reqwest::header::ACCEPT,
                reqwest::header::HeaderValue::from_static("application/vnd.amazon.eventstream"),
            );
            if let Err(e) = insert_custom_headers(&mut base_headers, model.headers.as_ref())
                .and_then(|_| insert_custom_headers(&mut base_headers, options.headers.as_ref()))
            {
                let mut err_msg = AssistantMessage::empty_for_model(&model);
                err_msg.stop_reason = StopReason::Error;
                err_msg.error_message =
                    Some(redact_error_body_with_limit(&e, &secret_refs, 4096));
                let _ = sender
                    .send(AssistantMessageEvent::Error {
                        reason: StopReason::Error,
                        error: err_msg,
                    })
                    .await;
                return;
            }
            if let Some(ref b) = bearer {
                match reqwest::header::HeaderValue::from_str(&format!("Bearer {b}")) {
                    Ok(val) => {
                        base_headers.insert(reqwest::header::AUTHORIZATION, val);
                    }
                    Err(e) => {
                        let mut err_msg = AssistantMessage::empty_for_model(&model);
                        err_msg.stop_reason = StopReason::Error;
                        err_msg.error_message = Some(redact_error_body_with_limit(
                            &format!("Invalid bearer token header: {e}"),
                            &secret_refs,
                            4096,
                        ));
                        let _ = sender
                            .send(AssistantMessageEvent::Error {
                                reason: StopReason::Error,
                                error: err_msg,
                            })
                            .await;
                        return;
                    }
                }
            }

            let (payload_hash, pre_signed_first_attempt) =
                if let Some((ref access_key, ref secret_key, ref session_token)) = sigv4_creds {
                    let hash = crate::sha256_hex(&body_bytes);
                    let now = SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let amz_date = format_iso8601_basic(now);
                    match build_sigv4_headers_with_hash(&SigV4HeaderParams {
                        url: &url,
                        region: &region,
                        access_key,
                        secret_key,
                        session_token: session_token.as_deref(),
                        payload_hash: &hash,
                        amz_date: &amz_date,
                    }) {
                        Ok(sig_headers) => {
                            (Some(hash), std::sync::Mutex::new(Some(sig_headers)))
                        }
                        Err(e) => {
                            let mut err_msg = AssistantMessage::empty_for_model(&model);
                            err_msg.stop_reason = StopReason::Error;
                            err_msg.error_message =
                                Some(redact_error_body_with_limit(&e, &secret_refs, 4096));
                            let _ = sender
                                .send(AssistantMessageEvent::Error {
                                    reason: StopReason::Error,
                                    error: err_msg,
                                })
                                .await;
                            return;
                        }
                    }
                } else {
                    (None, std::sync::Mutex::new(None))
                };

            let resp = match send_with_retry_with_secrets(
                || {
                    let mut headers = base_headers.clone();
                    if let Some((ref access_key, ref secret_key, ref session_token)) = sigv4_creds {
                        let initial = pre_signed_first_attempt
                            .lock()
                            .ok()
                            .and_then(|mut g| g.take());
                        let sig_headers_opt = initial.or_else(|| {
                            let hash = payload_hash.as_deref()?;
                            // Perform AWS SigV4 signing fresh on retry attempts;
                            // insert after user headers so signed headers cannot be overwritten.
                            let now = SystemTime::now()
                                .duration_since(SystemTime::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs();
                            let amz_date = format_iso8601_basic(now);
                            build_sigv4_headers_with_hash(&SigV4HeaderParams {
                                url: &url,
                                region: &region,
                                access_key,
                                secret_key,
                                session_token: session_token.as_deref(),
                                payload_hash: hash,
                                amz_date: &amz_date,
                            })
                            .ok()
                        });
                        if let Some(sig_headers) = sig_headers_opt {
                            for (h_name, h_val) in sig_headers {
                                headers.insert(h_name, h_val);
                            }
                        }
                    }
                    client
                        .post(&url)
                        .headers(headers)
                        .body(body_bytes.clone())
                },
                &RetryPolicy::default(),
                &cancel,
                &secret_refs,
            )
            .await
            {
                Ok(r) => r,
                Err(failure) => {
                    sender.send(retry_failure_event(failure, &model)).await;
                    return;
                }
            };

            let mut byte_stream = resp.bytes_stream();
            let mut parser = EventStreamParser::new();
            let mut state = BedrockStreamState::new(&model);
            state.set_secrets(secrets_owned.clone());
            let supports_long = model
                .compat
                .as_ref()
                .and_then(|c| c.supports_long_cache_retention)
                .unwrap_or_else(|| is_bedrock_1h_cache_model(&model));
            let used_1h =
                resolve_cache_retention(options.cache_retention) == CacheRetention::Long
                    && supports_long
                    && supports_prompt_caching(&model);
            state.set_used_1h_cache(used_1h);

            loop {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        state.mark_aborted("Request was cancelled");
                        let mut batch = Vec::new();
                        state.finish_into(&mut batch);
                        sender.send_batch(batch).await;
                        return;
                    }
                    chunk_opt = tokio::time::timeout(DEFAULT_STREAM_CHUNK_TIMEOUT, byte_stream.next()) => {
                        match chunk_opt {
                            Ok(Some(Ok(bytes))) => {
                                match parser.feed(&bytes) {
                                    Ok(events) => {
                                        let mut batch = Vec::new();
                                        for ev in events {
                                            if process_eventstream_message_into(&ev, &mut state, &mut batch) {
                                                sender.send_batch(batch).await;
                                                drop(sender);
                                                crate::retry::drain_stream_for_keepalive(
                                                    &mut byte_stream,
                                                )
                                                .await;
                                                return;
                                            }
                                        }
                                        if !sender.send_batch(batch).await {
                                            return;
                                        }
                                        if state.received_terminal && state.received_metadata {
                                            if !state.done {
                                                let mut finish_batch = Vec::new();
                                                state.finish_into(&mut finish_batch);
                                                let _ = sender.send_batch(finish_batch).await;
                                            }
                                            drop(sender);
                                            crate::retry::drain_stream_for_keepalive(
                                                &mut byte_stream,
                                            )
                                            .await;
                                            return;
                                        }
                                    }
                                    Err(e) => {
                                        state.mark_error(e.to_string());
                                        let mut batch = Vec::new();
                                        state.finish_into(&mut batch);
                                        sender.send_batch(batch).await;
                                        return;
                                    }
                                }
                            }
                            Ok(Some(Err(e))) => {
                                state.mark_error(redact_error_body_with_limit(
                                    &e.without_url().to_string(),
                                    &secret_refs,
                                    4096,
                                ));
                                let mut batch = Vec::new();
                                state.finish_into(&mut batch);
                                sender.send_batch(batch).await;
                                return;
                            }
                            Err(_) => {
                                state.mark_error(format!(
                                    "Stream read timed out after {} seconds",
                                    DEFAULT_STREAM_CHUNK_TIMEOUT.as_secs()
                                ));
                                let mut batch = Vec::new();
                                state.finish_into(&mut batch);
                                sender.send_batch(batch).await;
                                return;
                            }
                            Ok(None) => break,
                        }
                    }
                }
            }

            let mut batch = Vec::new();
            if parser.has_pending_bytes() || !state.received_terminal {
                state.mark_error("Stream ended prematurely before Bedrock messageStop");
            }
            state.finish_into(&mut batch);
            sender.send_batch(batch).await;
        });

        stream
    }
}

fn format_iso8601_basic(secs: u64) -> String {
    // Basic day/time calculation from seconds
    let days = secs / 86400;
    let rem = secs % 86400;
    let hours = rem / 3600;
    let mins = (rem % 3600) / 60;
    let s = rem % 60;

    // Approximate date from 1970-01-01
    let mut year = 1970;
    let mut d = days;
    loop {
        let leap = if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) { 1 } else { 0 };
        let days_in_year = 365 + leap;
        if d >= days_in_year {
            d -= days_in_year;
            year += 1;
        } else {
            break;
        }
    }
    let leap = if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) { 1 } else { 0 };
    let month_days = [31, 28 + leap, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut month = 1;
    for &md in &month_days {
        if d >= md {
            d -= md;
            month += 1;
        } else {
            break;
        }
    }
    let day = d + 1;

    format!("{year:04}{month:02}{day:02}T{hours:02}{mins:02}{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sign_aws_sigv4() {
        let headers = sign_aws_sigv4(
            "POST",
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/anthropic.claude-3-7-sonnet-20250219-v1:0/converse-stream",
            "us-east-1",
            "bedrock",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            Some("session-token-xyz"),
            b"{\"messages\":[]}",
            "20250219T120000Z",
        );

        let map: HashMap<String, String> = headers.into_iter().collect();
        assert_eq!(map.get("host").unwrap(), "bedrock-runtime.us-east-1.amazonaws.com");
        assert_eq!(map.get("x-amz-date").unwrap(), "20250219T120000Z");
        assert_eq!(map.get("x-amz-security-token").unwrap(), "session-token-xyz");
        assert!(map.contains_key("x-amz-content-sha256"));

        let auth = map.get("authorization").unwrap();
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20250219/us-east-1/bedrock/aws4_request"));
        assert!(auth.contains("SignedHeaders="));
        assert!(auth.contains("Signature="));
    }

    #[test]
    fn test_eventstream_frame_roundtrip() {
        let headers = vec![
            (":event-type", "contentBlockDelta"),
            (":content-type", "application/json"),
        ];
        let payload = br#"{"contentBlockIndex":0,"delta":{"text":"Hello world"}}"#;

        let frame = encode_eventstream_frame(&headers, payload);
        let mut parser = EventStreamParser::new();
        let messages = parser.feed(&frame).expect("parse frame");

        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.headers.get(":event-type").unwrap(), "contentBlockDelta");
        assert_eq!(msg.headers.get(":content-type").unwrap(), "application/json");
        assert_eq!(msg.payload, payload);
    }

    #[test]
    fn test_bedrock_stream_state_mapping() {
        let model = Model {
            id: "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string(),
            name: "Claude 3.7 Sonnet (Bedrock)".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            base_url: "https://bedrock-runtime.us-east-1.amazonaws.com".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 200_000,
            max_tokens: 64_000,
            headers: None,
            ..Default::default()
        };
        let (sender, _stream) = create_event_stream();
        let mut state = BedrockStreamState::new(&model);

        // 1. messageStart
        state.process_event(&serde_json::json!({
            "messageStart": { "role": "assistant" }
        }), &sender);

        // 2. contentBlockDelta (thinking)
        state.process_event(&serde_json::json!({
            "contentBlockDelta": {
                "contentBlockIndex": 0,
                "delta": {
                    "reasoningContent": {
                        "text": "Thinking steps",
                        "signature": "sig123"
                    }
                }
            }
        }), &sender);

        // 3. contentBlockStop
        state.process_event(&serde_json::json!({
            "contentBlockStop": {
                "contentBlockIndex": 0
            }
        }), &sender);

        // 4. contentBlockDelta (text)
        state.process_event(&serde_json::json!({
            "contentBlockDelta": {
                "contentBlockIndex": 1,
                "delta": {
                    "text": "Final response text"
                }
            }
        }), &sender);

        // 5. contentBlockStop
        state.process_event(&serde_json::json!({
            "contentBlockStop": {
                "contentBlockIndex": 1
            }
        }), &sender);

        // 6. messageStop & metadata
        state.process_event(&serde_json::json!({
            "messageStop": { "stopReason": "end_turn" }
        }), &sender);
        state.process_event(&serde_json::json!({
            "metadata": {
                "usage": {
                    "inputTokens": 100,
                    "outputTokens": 50,
                    "totalTokens": 150
                }
            }
        }), &sender);

        let final_msg = state.finish(&sender);
        assert_eq!(final_msg.stop_reason, StopReason::Stop);
        assert_eq!(final_msg.usage.input, 100);
        assert_eq!(final_msg.usage.output, 50);
        assert_eq!(final_msg.content.len(), 2);

        match &final_msg.content[0] {
            AssistantContentBlock::Thinking(th) => {
                assert_eq!(th.thinking, "Thinking steps");
                assert_eq!(th.thinking_signature.as_deref(), Some("sig123"));
            }
            _ => panic!("Expected thinking block at index 0"),
        }

        match &final_msg.content[1] {
            AssistantContentBlock::Text(tc) => {
                assert_eq!(tc.text, "Final response text");
            }
            _ => panic!("Expected text block at index 1"),
        }
    }

    #[test]
    fn build_request_splits_error_images_for_claude_and_normalizes_ids() {
        let model = Model {
            id: "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string(),
            name: "Claude 3.7 Sonnet (Bedrock)".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            base_url: "".to_string(),
            reasoning: false,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost::default(),
            context_window: 200_000,
            max_tokens: 8192,
            headers: None,
            ..Default::default()
        };

        let context = Context {
            system_prompt: None,
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Run two tools".to_string()),
                    timestamp: 100,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: "call_tool1|item1".to_string(),
                            name: "failing_tool".to_string(),
                            arguments: serde_json::Map::new(),
                            arguments_error: None,
                            thought_signature: None,
                        }),
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: "call_tool2|item2".to_string(),
                            name: "orphaned_tool".to_string(),
                            arguments: serde_json::Map::new(),
                            arguments_error: None,
                            thought_signature: None,
                        }),
                    ],
                    api: "openai-responses".to_string(),
                    provider: "openai".to_string(),
                    model: "gpt-5".to_string(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: 200,
                }),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: "call_tool1|item1".to_string(),
                    tool_name: "failing_tool".to_string(),
                    content: vec![
                        ToolResultContentBlock::Text(TextContent {
                            text: "Failure with screenshot".to_string(),
                            text_signature: None,
                        }),
                        ToolResultContentBlock::Image(ImageContent {
                            mime_type: "image/png".to_string(),
                            data: "bedrock_base64".to_string(),
                        }),
                    ],
                    details: None,
                    is_error: true,
                    timestamp: 300,
                    duration_ms: None,
                    usage: None,
                }),
            ],
            tools: None,
        };

        let uncached_opts = StreamOptions {
            cache_retention: Some(CacheRetention::None),
            ..Default::default()
        };
        let req = build_bedrock_request(&model, &context, &uncached_opts);
        let messages = req["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 3);

        let assistant_blocks = messages[1]["content"].as_array().unwrap();
        assert_eq!(assistant_blocks.len(), 2);
        assert_eq!(assistant_blocks[0]["toolUse"]["toolUseId"], "call_tool1_item1");
        assert_eq!(assistant_blocks[1]["toolUse"]["toolUseId"], "call_tool2_item2");

        let turn_content = messages[2]["content"].as_array().unwrap();
        assert_eq!(turn_content.len(), 4, "Expected 2 toolResult blocks + 1 caption + 1 image");
        assert_eq!(turn_content[0]["toolResult"]["toolUseId"], "call_tool1_item1");
        assert_eq!(turn_content[0]["toolResult"]["status"], "error");
        let tool1_content = turn_content[0]["toolResult"]["content"].as_array().unwrap();
        assert_eq!(tool1_content[0]["text"], "Failure with screenshot");
        assert_eq!(tool1_content[1]["text"], "(image attached after the tool results)");

        assert_eq!(turn_content[1]["toolResult"]["toolUseId"], "call_tool2_item2");
        assert_eq!(turn_content[1]["toolResult"]["content"][0]["text"], "No result provided");

        assert!(turn_content[2]["text"].as_str().unwrap().contains("Images from the error result"));
        assert_eq!(turn_content[3]["image"]["source"]["bytes"], "bedrock_base64");
    }

    #[test]
    fn test_bedrock_prompt_cache_point_added_for_supported_models() {
        let mut model = Model {
            id: "anthropic.claude-sonnet-4-5-20250929-v1:0".to_string(),
            name: "Anthropic Claude Sonnet 4.5".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            base_url: "".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 200000,
            max_tokens: 8192,
            ..Default::default()
        };

        let context = Context {
            system_prompt: Some("System instructions".to_string()),
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("User query".to_string()),
                    timestamp: 1,
                }),
            ],
            tools: None,
        };

        // 0. Default StreamOptions (options.cache_retention == None) defaults to Short retention
        let default_opts = StreamOptions::default();
        let req_default = build_bedrock_request(&model, &context, &default_opts);
        let sys_default = req_default["system"].as_array().expect("system array");
        assert_eq!(sys_default.len(), 2);
        assert_eq!(
            sys_default[1]["cachePoint"],
            serde_json::json!({ "type": "default" })
        );
        let msgs_default = req_default["messages"].as_array().expect("messages array");
        let user_content_default = msgs_default[0]["content"].as_array().expect("content array");
        assert_eq!(user_content_default.len(), 2);
        assert_eq!(
            user_content_default[1]["cachePoint"],
            serde_json::json!({ "type": "default" })
        );

        // 1. When cache_retention is Short on supported model:
        let short_opts = StreamOptions {
            cache_retention: Some(CacheRetention::Short),
            ..Default::default()
        };
        let req_short = build_bedrock_request(&model, &context, &short_opts);

        // system contains cachePoint
        let sys_short = req_short["system"].as_array().expect("system array");
        assert_eq!(sys_short.len(), 2);
        assert_eq!(sys_short[0]["text"], "System instructions");
        assert_eq!(
            sys_short[1]["cachePoint"],
            serde_json::json!({ "type": "default" })
        );

        // final user message content contains cachePoint
        let msgs_short = req_short["messages"].as_array().expect("messages array");
        let user_msg_short = &msgs_short[0];
        let user_content_short = user_msg_short["content"].as_array().expect("content array");
        assert_eq!(user_content_short.len(), 2);
        assert_eq!(user_content_short[0]["text"], "User query");
        assert_eq!(
            user_content_short[1]["cachePoint"],
            serde_json::json!({ "type": "default" })
        );

        // 2. Long cache retention adds ttl: 1h
        let long_opts = StreamOptions {
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        };
        let req_long = build_bedrock_request(&model, &context, &long_opts);
        let sys_long = req_long["system"].as_array().expect("system array");
        assert_eq!(
            sys_long[1]["cachePoint"],
            serde_json::json!({ "type": "default", "ttl": "1h" })
        );
        let msgs_long = req_long["messages"].as_array().expect("messages array");
        let user_content_long = msgs_long[0]["content"].as_array().expect("content array");
        assert_eq!(
            user_content_long[1]["cachePoint"],
            serde_json::json!({ "type": "default", "ttl": "1h" })
        );

        // 3. When cache_retention == Some(CacheRetention::None): cachePoint is omitted
        let none_opts = StreamOptions {
            cache_retention: Some(CacheRetention::None),
            ..Default::default()
        };
        let req_none = build_bedrock_request(&model, &context, &none_opts);
        let sys_none = req_none["system"].as_array().expect("system array");
        assert_eq!(sys_none.len(), 1);
        assert!(sys_none[0].get("cachePoint").is_none());

        let msgs_none = req_none["messages"].as_array().expect("messages array");
        let user_content_none = msgs_none[0]["content"].as_array().expect("content array");
        assert_eq!(user_content_none.len(), 1);
        assert!(user_content_none[0].get("cachePoint").is_none());

        // 4. Unsupported model (e.g. titan) does not get cachePoint
        model.id = "amazon.titan-text-express-v1".to_string();
        model.name = "Titan Text Express".to_string();
        let req_unsupported = build_bedrock_request(&model, &context, &short_opts);
        let sys_unsup = req_unsupported["system"].as_array().expect("system array");
        assert_eq!(sys_unsup.len(), 1);
        let msgs_unsup = req_unsupported["messages"].as_array().expect("messages array");
        let user_content_unsup = msgs_unsup[0]["content"].as_array().expect("content array");
        assert_eq!(user_content_unsup.len(), 1);
    }

    #[test]
    fn bedrock_supports_dot_versions_tools_cache_point_long_ttl_gate_and_mid_system_prefix() {
        let mut dot_claude = Model {
            id: "us.anthropic.claude-sonnet-4.5-20250929-v1:0".to_string(),
            name: "Claude Sonnet 4.5".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            base_url: "".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 200_000,
            max_tokens: 64_000,
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        let context = Context {
            system_prompt: Some("Base system".to_string()),
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("First".to_string()),
                    timestamp: 1,
                }),
                Message::System(SystemMessage {
                    content: "Mid-turn notice".to_string(),
                    timestamp: 2,
                }),
            ],
            tools: Some(vec![ToolDefinition {
                name: "read".to_string(),
                description: "Read file".to_string(),
                parameters: serde_json::json!({"type": "object"}),
            }]),
        };
        let opts = StreamOptions {
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        };
        let req = build_bedrock_request(&dot_claude, &context, &opts);
        let sys = req["system"].as_array().expect("system");
        assert_eq!(sys[0]["text"], "Base system");
        assert_eq!(sys[1]["cachePoint"], serde_json::json!({ "type": "default" }));

        let tools = req["toolConfig"]["tools"].as_array().expect("tools");
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[1]["cachePoint"], serde_json::json!({ "type": "default" }));

        // Amazon Nova supports system/messages caching, never toolConfig cachePoint.
        dot_claude.id = "amazon.nova-pro-v1:0".to_string();
        dot_claude.name = "Amazon Nova Pro".to_string();
        let req_nova = build_bedrock_request(&dot_claude, &context, &opts);
        assert_eq!(req_nova["toolConfig"]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(req_nova["system"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn bedrock_sse_updates_partial_tool_arguments_incrementally() {
        let model = Model {
            id: "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string(),
            name: "Anthropic Claude 3.7 Sonnet".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            base_url: "".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 200000,
            max_tokens: 8192,
            ..Default::default()
        };

        let mut state = BedrockStreamState::new(&model);
        let mut events = Vec::new();

        // 1. Tool call start
        state.process_event_into(
            &serde_json::json!({
                "contentBlockStart": {
                    "contentBlockIndex": 0,
                    "start": {
                        "toolUse": {
                            "toolUseId": "toolu_01",
                            "name": "search"
                        }
                    }
                }
            }),
            &mut events,
        );

        events.clear();

        // 2. Partial input delta
        state.process_event_into(
            &serde_json::json!({
                "contentBlockDelta": {
                    "contentBlockIndex": 0,
                    "delta": {
                        "toolUse": {
                            "input": r#"{"query":"hel"#
                        }
                    }
                }
            }),
            &mut events,
        );

        assert_eq!(events.len(), 1);
        match &events[0] {
            AssistantMessageEvent::ToolCallDelta {
                content_index,
                delta,
                partial,
            } => {
                assert_eq!(*content_index, 0);
                assert_eq!(delta, r#"{"query":"hel"#);
                assert!(partial.content.is_empty());
                match &state.output.content[0] {
                    AssistantContentBlock::ToolCall(tc) => {
                        assert!(
                            tc.arguments.is_empty(),
                            "deferred streaming must leave tc.arguments empty mid-stream"
                        );
                    }
                    _ => panic!("Expected ToolCall at index 0"),
                }
            }
            _ => panic!("Expected ToolCallDelta event"),
        }

        events.clear();

        // 3. Second input delta
        state.process_event_into(
            &serde_json::json!({
                "contentBlockDelta": {
                    "contentBlockIndex": 0,
                    "delta": {
                        "toolUse": {
                            "input": r#"lo"}"#
                        }
                    }
                }
            }),
            &mut events,
        );

        assert_eq!(events.len(), 1);
        match &events[0] {
            AssistantMessageEvent::ToolCallDelta {
                content_index,
                delta,
                partial,
            } => {
                assert_eq!(*content_index, 0);
                assert_eq!(delta, r#"lo"}"#);
                assert!(partial.content.is_empty());
                match &state.output.content[0] {
                    AssistantContentBlock::ToolCall(tc) => {
                        assert!(
                            tc.arguments.is_empty(),
                            "deferred streaming must leave tc.arguments empty before contentBlockStop"
                        );
                    }
                    _ => panic!("Expected ToolCall at index 0"),
                }
            }
            _ => panic!("Expected ToolCallDelta event"),
        }

        events.clear();

        // 4. contentBlockStop triggers ToolCallEnd with parsed arguments
        state.process_event_into(
            &serde_json::json!({
                "contentBlockStop": {
                    "contentBlockIndex": 0
                }
            }),
            &mut events,
        );

        let end_ev = events
            .iter()
            .find(|ev| matches!(ev, AssistantMessageEvent::ToolCallEnd { .. }))
            .expect("Expected ToolCallEnd on contentBlockStop");
        match end_ev {
            AssistantMessageEvent::ToolCallEnd {
                content_index,
                tool_call,
                ..
            } => {
                assert_eq!(*content_index, 0);
                assert_eq!(tool_call.arguments_error, None);
                assert_eq!(
                    tool_call.arguments.get("query").and_then(|v| v.as_str()),
                    Some("hello")
                );
            }
            _ => unreachable!(),
        }
        match &state.output.content[0] {
            AssistantContentBlock::ToolCall(tc) => {
                assert_eq!(
                    tc.arguments.get("query").and_then(|v| v.as_str()),
                    Some("hello")
                );
            }
            _ => panic!("Expected ToolCall at index 0"),
        }
    }

    #[test]
    fn test_bedrock_in_band_exception() {
        let model = Model {
            id: "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string(),
            name: "Claude 3.7 Sonnet (Bedrock)".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            base_url: "https://bedrock-runtime.us-east-1.amazonaws.com".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 200_000,
            max_tokens: 64_000,
            headers: None,
            ..Default::default()
        };
        let (sender, _stream) = create_event_stream();
        let mut state = BedrockStreamState::new(&model);
        state.process_event(
            &serde_json::json!({
                "modelStreamErrorException": {
                    "message": "The model encountered an issue during generation"
                }
            }),
            &sender,
        );
        let final_msg = state.finish(&sender);
        assert_eq!(final_msg.stop_reason, StopReason::Error);
        assert!(final_msg
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("The model encountered an issue during generation"));
    }

    #[test]
    fn bedrock_merges_user_message_following_tool_result() {
        let model = Model {
            id: "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string(),
            name: "Claude 3.7 Sonnet (Bedrock)".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            base_url: String::new(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 200_000,
            max_tokens: 8192,
            headers: None,
            ..Default::default()
        };
        let context = Context {
            system_prompt: None,
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("run tool".to_string()),
                    timestamp: 1,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::ToolCall(ToolCall {
                        id: "call_1".to_string(),
                        name: "bash".to_string(),
                        arguments: serde_json::Map::new(),
                        arguments_error: None,
                        thought_signature: None,
                    })],
                    api: model.api.clone(),
                    provider: model.provider.clone(),
                    model: model.id.clone(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: 2,
                }),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: "call_1".to_string(),
                    tool_name: "bash".to_string(),
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: "tool output".to_string(),
                        text_signature: None,
                    })],
                    details: None,
                    is_error: false,
                    timestamp: 3,
                    duration_ms: None,
                    usage: None,
                }),
                Message::User(UserMessage {
                    content: UserContent::Text("steering follow-up".to_string()),
                    timestamp: 4,
                }),
            ],
            tools: None,
        };
        let opts = StreamOptions {
            cache_retention: Some(CacheRetention::None),
            ..Default::default()
        };

        let req = build_bedrock_request(&model, &context, &opts);
        let messages = req["messages"].as_array().expect("messages array");

        assert_eq!(messages.len(), 3, "consecutive user roles must be merged: {req}");
        for pair in messages.windows(2) {
            assert_ne!(pair[0]["role"], pair[1]["role"], "roles must alternate: {req}");
        }
        let merged = messages[2]["content"].as_array().expect("merged content");
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0]["toolResult"]["content"][0]["text"], "tool output");
        assert_eq!(merged[1]["text"], "steering follow-up");
    }

    #[test]
    fn build_request_omits_thinking_when_max_tokens_cannot_fit_budget() {
        let model = Model {
            id: "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string(),
            name: "Claude 3.7 Sonnet (Bedrock)".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            base_url: String::new(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 200_000,
            max_tokens: 64_000,
            headers: None,
            ..Default::default()
        };
        let context = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hello".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };

        // A ceiling below the API floor cannot fit a valid budget, so the
        // thinking block must be omitted instead of failing every request.
        let mut tiny_model = model.clone();
        tiny_model.max_tokens = 500;
        let opts = StreamOptions {
            max_tokens: Some(500),
            reasoning: Some(ThinkingLevel::Low),
            ..Default::default()
        };
        let req = build_bedrock_request(&tiny_model, &context, &opts);
        assert!(
            req.get("additionalModelRequestFields").is_none(),
            "sub-floor budget must not be emitted: {req}"
        );

        // Exactly at the floor is still too small: budget must be < max_tokens.
        let mut floor_model = model.clone();
        floor_model.max_tokens = MIN_ANSWER_TOKENS;
        let opts = StreamOptions {
            max_tokens: Some(MIN_ANSWER_TOKENS),
            reasoning: Some(ThinkingLevel::Low),
            ..Default::default()
        };
        let req = build_bedrock_request(&floor_model, &context, &opts);
        assert!(
            req.get("additionalModelRequestFields").is_none(),
            "budget cannot fit below max_tokens: {req}"
        );

        // Budget is clamped/expanded symmetrically with anthropic.rs: a 1500-token ceiling
        // cannot hold MIN_ANSWER_TOKENS + answer room unless expanded, so small models omit thinking,
        // while a large model with low options.max_tokens expands maxTokens to fit thinking + answer.
        let mut small_model = model.clone();
        small_model.max_tokens = 1500;
        let opts = StreamOptions {
            max_tokens: Some(1500),
            reasoning: Some(ThinkingLevel::High),
            ..Default::default()
        };
        let req_small = build_bedrock_request(&small_model, &context, &opts);
        assert!(
            req_small.get("additionalModelRequestFields").is_none(),
            "sub-2048 ceiling must omit thinking: {req_small}"
        );

        let opts_expand = StreamOptions {
            max_tokens: Some(4096),
            reasoning: Some(ThinkingLevel::High),
            ..Default::default()
        };
        let req_expand = build_bedrock_request(&model, &context, &opts_expand);
        let budget = req_expand["additionalModelRequestFields"]["thinking"]["budget_tokens"]
            .as_u64()
            .expect("budget_tokens");
        let expanded_max = req_expand["inferenceConfig"]["maxTokens"]
            .as_u64()
            .expect("maxTokens");
        assert_eq!(budget, 32768);
        assert_eq!(expanded_max, 4096 + 32768);
    }

    #[test]
    fn bedrock_usage_saturates_overflowing_totals() {
        let model = Model {
            id: "bedrock-test".to_string(),
            cost: ModelCost::default(),
            ..Default::default()
        };
        let (sender, _stream) = create_event_stream();
        let mut state = BedrockStreamState::new(&model);
        // totalTokens omitted so the fallback input + output sum is exercised.
        state.process_event(
            &serde_json::json!({
                "metadata": {
                    "usage": {
                        "inputTokens": u64::MAX,
                        "outputTokens": u64::MAX
                    }
                }
            }),
            &sender,
        );
        let result = state.finish(&sender);
        assert_eq!(result.usage.total_tokens, u64::MAX);
    }

    #[test]
    fn bedrock_end_to_end_eventstream_dispatch_and_usage_and_content_filtered() {
        let model = Model {
            id: "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string(),
            name: "Claude 3.7 Sonnet (Bedrock)".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            base_url: "https://bedrock-runtime.eu-west-1.amazonaws.com".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 200_000,
            max_tokens: 8192,
            headers: None,
            ..Default::default()
        };

        // Pipe encode_eventstream_frame -> EventStreamParser -> :event-type dispatch -> BedrockStreamState
        let mut wire = Vec::new();
        wire.extend_from_slice(&encode_eventstream_frame(
            &[(":message-type", "event"), (":event-type", "messageStart")],
            br#"{"role":"assistant"}"#,
        ));
        wire.extend_from_slice(&encode_eventstream_frame(
            &[(":message-type", "event"), (":event-type", "contentBlockDelta")],
            br#"{"contentBlockIndex":0,"delta":{"reasoningContent":{"redactedContent":"cmVkYWN0ZWQ="}}}"#,
        ));
        wire.extend_from_slice(&encode_eventstream_frame(
            &[(":message-type", "event"), (":event-type", "contentBlockStop")],
            br#"{"contentBlockIndex":0}"#,
        ));
        wire.extend_from_slice(&encode_eventstream_frame(
            &[(":message-type", "event"), (":event-type", "contentBlockDelta")],
            br#"{"contentBlockIndex":1,"delta":{"text":"Hello"}}"#,
        ));
        wire.extend_from_slice(&encode_eventstream_frame(
            &[(":message-type", "event"), (":event-type", "contentBlockStop")],
            br#"{"contentBlockIndex":1}"#,
        ));
        wire.extend_from_slice(&encode_eventstream_frame(
            &[(":message-type", "event"), (":event-type", "messageStop")],
            br#"{"stopReason":"content_filtered"}"#,
        ));
        wire.extend_from_slice(&encode_eventstream_frame(
            &[(":message-type", "event"), (":event-type", "metadata")],
            br#"{"usage":{"inputTokens":120,"outputTokens":30,"cacheReadInputTokens":40,"cacheWriteInputTokens":10}}"#,
        ));

        let mut parser = EventStreamParser::new();
        let frames = parser.feed(&wire).expect("parse eventstream");
        let mut state = BedrockStreamState::new(&model);
        let mut batch = Vec::new();
        for ev in &frames {
            let fatal = process_eventstream_message_into(ev, &mut state, &mut batch);
            assert!(!fatal, "content_filtered messageStop must not abort before trailing metadata frame");
        }
        let final_msg = state.finish_into(&mut batch);

        assert_eq!(final_msg.stop_reason, StopReason::Refusal);
        // Bedrock inputTokens is already exclusive of cacheReadInputTokens.
        assert_eq!(final_msg.usage.input, 120);
        assert_eq!(final_msg.usage.output, 30);
        assert_eq!(final_msg.usage.cache_read, 40);
        assert_eq!(final_msg.usage.cache_write, 10);
        assert_eq!(final_msg.usage.total_tokens, 200);

        match &final_msg.content[0] {
            AssistantContentBlock::Thinking(th) => {
                assert_eq!(th.redacted, Some(true));
                assert_eq!(th.thinking_signature.as_deref(), Some("cmVkYWN0ZWQ="));
            }
            other => panic!("Expected redacted thinking block, got {other:?}"),
        }
        match &final_msg.content[1] {
            AssistantContentBlock::Text(tc) => assert_eq!(tc.text, "Hello"),
            other => panic!("Expected text block, got {other:?}"),
        }
    }

    #[test]
    fn bedrock_invalid_json_on_event_frame_is_stream_error() {
        let model = Model {
            id: "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string(),
            ..Default::default()
        };
        let frame = encode_eventstream_frame(
            &[(":message-type", "event"), (":event-type", "contentBlockDelta")],
            b"{not valid json",
        );
        let mut parser = EventStreamParser::new();
        let frames = parser.feed(&frame).expect("valid framing");
        let mut state = BedrockStreamState::new(&model);
        let mut batch = Vec::new();
        let fatal = process_eventstream_message_into(&frames[0], &mut state, &mut batch);
        assert!(fatal);
        assert!(matches!(
            batch.last(),
            Some(AssistantMessageEvent::Error {
                reason: StopReason::Error,
                ..
            })
        ));
    }

    #[test]
    fn bedrock_replays_redacted_thinking_skips_empty_assistant_and_gates_thinking() {
        let mut model = Model {
            id: "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string(),
            name: "Anthropic Claude 3.7 Sonnet".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            reasoning: true,
            max_tokens: 8192,
            ..Default::default()
        };

        let context = Context {
            system_prompt: None,
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("First".to_string()),
                    timestamp: 1,
                }),
                // Empty assistant turn -> skipped, consecutive user turns merged.
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::Text(TextContent {
                        text: "".to_string(),
                        text_signature: None,
                    })],
                    api: model.api.clone(),
                    provider: model.provider.clone(),
                    model: model.id.clone(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    timestamp: 2,
                }),
                Message::User(UserMessage {
                    content: UserContent::Text("Second".to_string()),
                    timestamp: 3,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::Thinking(ThinkingContent {
                        thinking: "[Reasoning redacted]".to_string(),
                        thinking_signature: Some("opaque_redacted_sig".to_string()),
                        redacted: Some(true),
                    })],
                    api: model.api.clone(),
                    provider: model.provider.clone(),
                    model: model.id.clone(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    timestamp: 4,
                }),
            ],
            tools: None,
        };

        // When options.reasoning is None, Anthropic thinking must NOT be enabled.
        let req_none = build_bedrock_request(&model, &context, &StreamOptions::default());
        assert!(req_none.get("additionalModelRequestFields").is_none());

        // When thinking is enabled and options.max_tokens is None, inferenceConfig.maxTokens must be set.
        let opts_on = StreamOptions {
            reasoning: Some(ThinkingLevel::Low),
            cache_retention: Some(CacheRetention::None),
            ..Default::default()
        };
        let req_on = build_bedrock_request(&model, &context, &opts_on);
        assert_eq!(req_on["inferenceConfig"]["maxTokens"], 8192);
        assert!(req_on.get("additionalModelRequestFields").is_some());

        let msgs = req_on["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["content"].as_array().unwrap().len(), 2);
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(
            msgs[1]["content"][0],
            serde_json::json!({
                "reasoningContent": { "redactedContent": "opaque_redacted_sig" }
            })
        );

        // Non-Claude reasoning model must NOT get Anthropic thinking fields.
        model.id = "deepseek.r1-v1:0".to_string();
        model.name = "DeepSeek R1".to_string();
        let req_non_claude = build_bedrock_request(&model, &context, &opts_on);
        assert!(req_non_claude.get("additionalModelRequestFields").is_none());
    }

    #[test]
    fn bedrock_multi_block_tool_call_delta_and_sigv4_non_ascii_and_region() {
        let model = Model {
            id: "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string(),
            ..Default::default()
        };
        let mut state = BedrockStreamState::new(&model);
        let mut events = Vec::new();
        state.process_event_into(
            &serde_json::json!({
                "contentBlockDelta": {
                    "contentBlockIndex": 0,
                    "delta": { "text": "Working" }
                }
            }),
            &mut events,
        );
        state.process_event_into(
            &serde_json::json!({
                "contentBlockStop": { "contentBlockIndex": 0 }
            }),
            &mut events,
        );
        state.process_event_into(
            &serde_json::json!({
                "contentBlockStart": {
                    "contentBlockIndex": 1,
                    "start": { "toolUse": { "toolUseId": "tu_1", "name": "ping" } }
                }
            }),
            &mut events,
        );
        state.process_event_into(
            &serde_json::json!({
                "contentBlockDelta": {
                    "contentBlockIndex": 1,
                    "delta": { "toolUse": { "input": "{\"ok\":true}" } }
                }
            }),
            &mut events,
        );
        let delta = events
            .iter()
            .find_map(|ev| match ev {
                AssistantMessageEvent::ToolCallDelta {
                    content_index,
                    partial,
                    ..
                } => Some((*content_index, partial)),
                _ => None,
            })
            .expect("ToolCallDelta emitted");
        assert_eq!(delta.0, 1);
        assert!(delta.1.content.is_empty());
        assert_eq!(state.output.content.len(), 2);

        // Non-ASCII amz_date must not panic.
        let _ = sign_aws_sigv4(
            "POST",
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/test/converse-stream",
            "us-east-1",
            "bedrock",
            "AKIA",
            "secret",
            None,
            b"{}",
            "2025\u{1F980}0101T000000Z",
        );

        assert_eq!(
            extract_bedrock_region_from_base_url("https://bedrock-runtime.ap-northeast-1.amazonaws.com/"),
            Some("ap-northeast-1".to_string())
        );
        assert_eq!(
            extract_bedrock_region_from_base_url("https://custom-proxy.example.com"),
            None
        );
    }

    #[test]
    fn in_band_json_exception_terminates_stream_and_blocks_subsequent_message_stop() {
        let model = Model {
            id: "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string(),
            ..Default::default()
        };
        let mut state = BedrockStreamState::new(&model);
        let mut events = Vec::new();
        let exc_frame = EventStreamMessage {
            headers: [(":message-type".to_string(), "event".to_string())]
                .into_iter()
                .collect(),
            payload: br#"{"throttlingException":{"message":"Too many requests"}}"#.to_vec(),
        };
        let fatal = process_eventstream_message_into(&exc_frame, &mut state, &mut events);
        assert!(fatal, "in-band JSON exception must terminate the stream");
        assert!(state.done);
        assert_eq!(state.output.stop_reason, StopReason::Error);
        assert!(events
            .iter()
            .any(|e| matches!(e, AssistantMessageEvent::Error { reason: StopReason::Error, .. })));

        // A trailing messageStop frame must not overwrite StopReason::Error or emit Done.
        let stop_frame = EventStreamMessage {
            headers: [
                (":message-type".to_string(), "event".to_string()),
                (":event-type".to_string(), "messageStop".to_string()),
            ]
            .into_iter()
            .collect(),
            payload: br#"{"stopReason":"end_turn"}"#.to_vec(),
        };
        let prev_len = events.len();
        let _ = process_eventstream_message_into(&stop_frame, &mut state, &mut events);
        assert_eq!(events.len(), prev_len, "no events may be emitted after terminal Error");
        assert_eq!(state.output.stop_reason, StopReason::Error);
    }

    #[test]
    fn validate_bedrock_endpoint_and_sigv4_headers_fail_closed() {
        assert!(validate_bedrock_endpoint("", "us-east-1").is_ok());
        assert!(validate_bedrock_endpoint("", "us-east-1.attacker.com").is_err());
        assert!(validate_bedrock_endpoint("", "").is_err());
        assert!(validate_bedrock_endpoint("file:///etc/passwd", "us-east-1").is_err());
        assert!(validate_bedrock_endpoint("https://custom.example.com", "us-east-1").is_ok());
        assert_eq!(
            validate_bedrock_endpoint(
                "HTTPS://bedrock-runtime.us-east-1.amazonaws.com/",
                "us-east-1"
            )
            .expect("uppercase scheme normalized"),
            "https://bedrock-runtime.us-east-1.amazonaws.com"
        );

        let err = build_sigv4_headers(
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/test/converse-stream",
            "us-east-1",
            "AKIA\r\ninjected",
            "secret",
            None,
            b"{}",
            "20250101T000000Z",
        )
        .unwrap_err();
        assert!(err.contains("Invalid SigV4 header"), "{err}");
    }

    #[test]
    fn builtin_bedrock_models_honor_aws_region_env_and_fallback_to_us_east_1() {
        static BEDROCK_ENV_MUTEX: std::sync::LazyLock<std::sync::Mutex<()>> =
            std::sync::LazyLock::new(|| std::sync::Mutex::new(()));
        struct EnvGuard(&'static str, Option<std::ffi::OsString>);
        impl EnvGuard {
            fn set(key: &'static str, val: Option<&str>) -> Self {
                let prev = std::env::var_os(key);
                unsafe {
                    match val {
                        Some(v) => std::env::set_var(key, v),
                        None => std::env::remove_var(key),
                    }
                }
                Self(key, prev)
            }
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.1 {
                        Some(v) => std::env::set_var(self.0, v),
                        None => std::env::remove_var(self.0),
                    }
                }
            }
        }

        let _lock = BEDROCK_ENV_MUTEX.lock().unwrap();
        let _g1 = EnvGuard::set("AWS_REGION", Some("eu-west-1"));
        let _g2 = EnvGuard::set("AWS_DEFAULT_REGION", Some("ap-south-1"));

        for id in [
            "global.anthropic.claude-sonnet-5-5",
            "global.anthropic.claude-opus-5-5",
        ] {
            let model = crate::catalog::resolve_model("amazon-bedrock", Some(id))
                .expect("built-in bedrock model");
            assert!(
                model.base_url.trim().is_empty(),
                "built-in bedrock model '{id}' must not hardcode base_url: {}",
                model.base_url
            );
            let (region, base_url) = resolve_bedrock_region_and_base_url(&model.base_url).unwrap();
            assert_eq!(region, "eu-west-1");
            assert_eq!(
                base_url,
                "https://bedrock-runtime.eu-west-1.amazonaws.com"
            );
        }

        // Unset both env vars -> falls back to us-east-1.
        unsafe {
            std::env::remove_var("AWS_REGION");
            std::env::remove_var("AWS_DEFAULT_REGION");
        }
        let (region, base_url) = resolve_bedrock_region_and_base_url("").unwrap();
        assert_eq!(region, "us-east-1");
        assert_eq!(
            base_url,
            "https://bedrock-runtime.us-east-1.amazonaws.com"
        );

        // Explicit custom model.base_url still wins over AWS_REGION.
        unsafe {
            std::env::set_var("AWS_REGION", "eu-west-1");
        }
        let custom_url = "https://bedrock-runtime.ap-northeast-1.amazonaws.com";
        let (custom_region, resolved_custom_url) =
            resolve_bedrock_region_and_base_url(custom_url).unwrap();
        assert_eq!(custom_region, "ap-northeast-1");
        assert_eq!(resolved_custom_url, custom_url);
    }

    #[test]
    fn bedrock_long_cache_ttl_and_mid_history_system_after_assistant_or_tool_result() {
        let long_opts = StreamOptions {
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        };

        // Nova and Claude <4.5 with compat: None must omit "ttl": "1h".
        for non_1h_id in [
            "amazon.nova-pro-v1:0",
            "us.anthropic.claude-3-7-sonnet-20250219-v1:0",
            "eu.anthropic.claude-sonnet-4-20250514-v1:0",
        ] {
            let m = Model {
                id: non_1h_id.to_string(),
                name: non_1h_id.to_string(),
                api: "bedrock-converse-stream".to_string(),
                provider: "amazon-bedrock".to_string(),
                ..Default::default()
            };
            let req = build_bedrock_request(
                &m,
                &Context {
                    system_prompt: Some("sys".to_string()),
                    messages: vec![Message::User(UserMessage {
                        content: UserContent::Text("hi".to_string()),
                        timestamp: 1,
                    })],
                    tools: None,
                },
                &long_opts,
            );
            assert_eq!(
                req["system"][1]["cachePoint"],
                serde_json::json!({ "type": "default" }),
                "{non_1h_id} must not emit ttl=1h: {req}"
            );
        }

        // Claude 4.5+ defaults to 1h TTL when compat is None.
        let claude45 = Model {
            id: "us.anthropic.claude-sonnet-4-5-20250929-v1:0".to_string(),
            name: "Claude Sonnet 4.5".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            ..Default::default()
        };
        let req45 = build_bedrock_request(
            &claude45,
            &Context {
                system_prompt: Some("sys".to_string()),
                messages: vec![Message::User(UserMessage {
                    content: UserContent::Text("hi".to_string()),
                    timestamp: 1,
                })],
                tools: None,
            },
            &long_opts,
        );
        assert_eq!(
            req45["system"][1]["cachePoint"],
            serde_json::json!({ "type": "default", "ttl": "1h" }),
            "{req45}"
        );

        // Inference profile ARN where Claude 4.5 identity is in model.name must also enable 1h TTL.
        let arn_profile = Model {
            id: "arn:aws:bedrock:us-east-1:123456789012:application-inference-profile/custom-profile-1"
                .to_string(),
            name: "Claude Sonnet 4.5".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            ..Default::default()
        };
        let req_arn = build_bedrock_request(
            &arn_profile,
            &Context {
                system_prompt: Some("sys".to_string()),
                messages: vec![Message::User(UserMessage {
                    content: UserContent::Text("hi".to_string()),
                    timestamp: 1,
                })],
                tools: None,
            },
            &long_opts,
        );
        assert_eq!(
            req_arn["system"][1]["cachePoint"],
            serde_json::json!({ "type": "default", "ttl": "1h" }),
            "application inference profile matching model.name must emit ttl=1h: {req_arn}"
        );

        let claude5_profile = Model {
            id: "arn:aws:bedrock:us-east-1:123456789012:application-inference-profile/claude5-prof"
                .to_string(),
            name: "Claude Sonnet 5".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            ..Default::default()
        };
        let req5 = build_bedrock_request(
            &claude5_profile,
            &Context {
                system_prompt: Some("sys".to_string()),
                messages: vec![Message::User(UserMessage {
                    content: UserContent::Text("hi".to_string()),
                    timestamp: 1,
                })],
                tools: None,
            },
            &long_opts,
        );
        assert_eq!(
            req5["system"][1]["cachePoint"],
            serde_json::json!({ "type": "default", "ttl": "1h" }),
            "space-separated Claude 5 display name must emit ttl=1h: {req5}"
        );

        // Mid-history System after [Assistant, ToolResult] must NOT hoist into top-level system.
        let ctx_mid = Context {
            system_prompt: Some("Top rules".to_string()),
            messages: vec![
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::ToolCall(ToolCall {
                        id: "tc1".to_string(),
                        name: "read".to_string(),
                        arguments: serde_json::Map::new(),
                        arguments_error: None,
                        thought_signature: None,
                    })],
                    api: "bedrock-converse-stream".to_string(),
                    provider: "amazon-bedrock".to_string(),
                    model: claude45.id.clone(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: 1,
                }),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: "tc1".to_string(),
                    tool_name: "read".to_string(),
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: "ok".to_string(),
                        text_signature: None,
                    })],
                    details: None,
                    is_error: false,
                    timestamp: 2,
                    duration_ms: None,
                    usage: None,
                }),
                Message::System(SystemMessage {
                    content: "Mid-turn notice".to_string(),
                    timestamp: 3,
                }),
            ],
            tools: None,
        };
        let req_mid = build_bedrock_request(&claude45, &ctx_mid, &StreamOptions::default());
        assert_eq!(req_mid["system"][0]["text"], "Top rules");
        assert!(req_mid["system"][1].get("cachePoint").is_some());
        let msgs_str = req_mid["messages"].to_string();
        assert!(msgs_str.contains("Mid-turn notice"), "{msgs_str}");
    }

    #[test]
    fn bedrock_future_claude_6_gets_1h_prompt_cache() {
        let ctx = Context {
            system_prompt: Some("Rules".to_string()),
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("Hi".to_string()),
                timestamp: 0,
            })],
            tools: None,
        };
        let opts = StreamOptions {
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        };
        for (id, name) in [
            ("global.anthropic.claude-mythos-6-0-v1:0", "Claude Mythos 6"),
            (
                "arn:aws:bedrock:us-east-1:123456789012:application-inference-profile/abc",
                "Claude Sonnet 6.1",
            ),
        ] {
            let m = Model {
                id: id.to_string(),
                name: name.to_string(),
                api: "bedrock-converse-stream".to_string(),
                provider: "amazon-bedrock".to_string(),
                reasoning: true,
                max_tokens: 8192,
                ..Default::default()
            };
            let req = build_bedrock_request(&m, &ctx, &opts);
            assert_eq!(
                req["system"][1]["cachePoint"],
                serde_json::json!({ "type": "default", "ttl": "1h" }),
                "{id} / {name} must automatically receive 1h cache TTL"
            );
        }
    }

    #[test]
    fn bedrock_claude_5_plus_uses_adaptive_thinking_and_output_config() {
        let context = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("Solve".to_string()),
                timestamp: 0,
            })],
            tools: None,
        };
        let opts_xhigh = StreamOptions {
            reasoning: Some(ThinkingLevel::Xhigh),
            cache_retention: Some(CacheRetention::None),
            ..Default::default()
        };

        for (id, name) in [
            ("anthropic.claude-opus-5-5", "Claude Opus 5.5 (Bedrock)"),
            ("global.anthropic.claude-fable-5-2", "Claude Fable 5.2 (Bedrock)"),
            (
                "arn:aws:bedrock:us-east-1:123456789012:application-inference-profile/fable5",
                "Claude Fable 5.2",
            ),
        ] {
            let model = Model {
                id: id.to_string(),
                name: name.to_string(),
                api: "bedrock-converse-stream".to_string(),
                provider: "amazon-bedrock".to_string(),
                reasoning: true,
                max_tokens: 128_000,
                ..Default::default()
            };
            let req = build_bedrock_request(&model, &context, &opts_xhigh);
            assert_eq!(
                req["additionalModelRequestFields"]["thinking"],
                serde_json::json!({ "type": "adaptive", "display": "summarized" }),
                "{id} / {name} must emit adaptive thinking on Bedrock: {req}"
            );
            assert_eq!(
                req["additionalModelRequestFields"]["output_config"],
                serde_json::json!({ "effort": "xhigh" }),
                "{id} / {name} must map Xhigh to output_config.effort on Bedrock: {req}"
            );
            assert!(
                req["additionalModelRequestFields"]["thinking"]
                    .get("budget_tokens")
                    .is_none(),
                "{id} / {name} must not emit legacy budget_tokens: {req}"
            );

            let req_off = build_bedrock_request(
                &model,
                &context,
                &StreamOptions {
                    reasoning: Some(ThinkingLevel::Off),
                    cache_retention: Some(CacheRetention::None),
                    ..Default::default()
                },
            );
            assert!(
                req_off.get("additionalModelRequestFields").is_none(),
                "{id} / {name} must omit thinking fields when Off: {req_off}"
            );
        }
    }

    #[test]
    fn parse_url_parts_handles_query_before_slash_and_sorts_sigv4_query() {
        let (host, path, query) =
            parse_url_parts("https://bedrock-runtime.us-east-1.amazonaws.com?z=last&a=second&a=first&flag#frag");
        assert_eq!(host, "bedrock-runtime.us-east-1.amazonaws.com");
        assert_eq!(path, "/");
        assert_eq!(query, "a=first&a=second&flag=&z=last");

        let (h2, p2, q2) =
            parse_url_parts("https://example.com/model/a%3Ab/converse?k=hello%20world&b=1");
        assert_eq!(h2, "example.com");
        assert_eq!(p2, "/model/a%3Ab/converse");
        assert_eq!(q2, "b=1&k=hello%20world");
    }

    #[tokio::test]
    async fn bedrock_temperature_signed_byte_header_and_empty_model_id_checks() {
        // 1. Legacy non-adaptive Claude with max_tokens <= MIN_ANSWER_TOKENS skips thinking, so keep temperature.
        let model = Model {
            id: "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            reasoning: true,
            max_tokens: 1024,
            context_window: 200_000,
            ..Default::default()
        };
        let ctx = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };
        let req = build_bedrock_request(
            &model,
            &ctx,
            &StreamOptions {
                temperature: Some(0.3),
                max_tokens: Some(1024),
                reasoning: Some(ThinkingLevel::High),
                ..Default::default()
            },
        );
        assert!(
            req.get("additionalModelRequestFields").is_none(),
            "legacy thinking is skipped when max_tokens <= 1024"
        );
        assert_eq!(
            req["inferenceConfig"]["temperature"], 0.3,
            "temperature must be preserved when thinking block is skipped"
        );

        // 2. EventStream header type 2 (BYTE) is signed int8 (-1).
        let name = b":flag";
        let mut hdrs = Vec::new();
        hdrs.push(name.len() as u8);
        hdrs.extend_from_slice(name);
        hdrs.push(2u8); // BYTE (signed i8)
        hdrs.push(0xFFu8); // -1
        let headers_len = hdrs.len() as u32;
        let total_len = 12 + headers_len + 4;
        let mut frame = Vec::new();
        frame.extend_from_slice(&total_len.to_be_bytes());
        frame.extend_from_slice(&headers_len.to_be_bytes());
        let prelude_crc = crc32fast::hash(&frame[..8]);
        frame.extend_from_slice(&prelude_crc.to_be_bytes());
        frame.extend_from_slice(&hdrs);
        let msg_crc = crc32fast::hash(&frame);
        frame.extend_from_slice(&msg_crc.to_be_bytes());

        let mut parser = EventStreamParser::new();
        let msgs = parser.feed(&frame).unwrap();
        assert_eq!(msgs[0].headers.get(":flag").map(String::as_str), Some("-1"));

        // 3. Empty model.id fails closed at stream entry.
        let mut empty_model = model.clone();
        empty_model.id = "   ".to_string();
        let provider = BedrockProvider::new();
        let mut stream = provider.stream(
            &empty_model,
            &ctx,
            &StreamOptions::default(),
            tokio_util::sync::CancellationToken::new(),
        );
        let err_msg = stream.collect_final_message().await.unwrap();
        assert_eq!(err_msg.stop_reason, StopReason::Error);
        assert!(
            err_msg
                .error_message
                .as_deref()
                .is_some_and(|m| m.contains("model")),
            "expected empty model error, got {:?}",
            err_msg.error_message
        );
        assert!(try_encode_eventstream_frame(&[(&"a".repeat(256), "x")], b"").is_err());
    }

    #[tokio::test]
    async fn bedrock_iam_fail_closed_whitespace_blocks_adaptive_default_and_fips_cn_regions() {
        static SECRET_ENV_MUTEX: std::sync::LazyLock<std::sync::Mutex<()>> =
            std::sync::LazyLock::new(|| std::sync::Mutex::new(()));
        struct RemoveGuard(&'static str, Option<std::ffi::OsString>);
        impl Drop for RemoveGuard {
            fn drop(&mut self) {
                unsafe {
                    if let Some(v) = &self.1 {
                        std::env::set_var(self.0, v);
                    }
                }
            }
        }
        let model = Model {
            id: "anthropic.claude-opus-5-5-v1:0".to_string(),
            name: "Claude Opus 5.5".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            reasoning: true,
            max_tokens: 8192,
            compat: Some(ModelCompat {
                force_adaptive_thinking: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Blocks(vec![UserContentBlock::Text(TextContent {
                    text: "   \n ".to_string(),
                    text_signature: None,
                })]),
                timestamp: 1,
            })],
            tools: None,
        };
        let req = build_bedrock_request(&model, &ctx, &StreamOptions::default());
        assert_eq!(req["messages"][0]["content"][0]["text"], "<empty>");
        assert_eq!(
            req["additionalModelRequestFields"]["thinking"]["type"],
            "adaptive"
        );

        assert_eq!(
            extract_bedrock_region_from_base_url("https://bedrock-runtime-fips.us-gov-west-1.amazonaws.com").as_deref(),
            Some("us-gov-west-1")
        );
        assert_eq!(
            extract_bedrock_region_from_base_url("https://bedrock-runtime.cn-north-1.amazonaws.com.cn").as_deref(),
            Some("cn-north-1")
        );
        let (host, _, _) = parse_url_parts("HTTPS://BEDROCK-RUNTIME.US-EAST-1.AMAZONAWS.COM/model/m/converse-stream");
        assert_eq!(host, "bedrock-runtime.us-east-1.amazonaws.com");

        let mut s = {
            let _lock = SECRET_ENV_MUTEX.lock().unwrap();
            let prev = std::env::var_os("AWS_SECRET_ACCESS_KEY");
            unsafe { std::env::remove_var("AWS_SECRET_ACCESS_KEY"); }
            let _g = RemoveGuard("AWS_SECRET_ACCESS_KEY", prev);
            let prov = BedrockProvider::new();
            prov.stream(
                &model,
                &ctx,
                &StreamOptions {
                    api_key: Some("AKIAIOSFODNN7EXAMPLE".to_string()),
                    ..Default::default()
                },
                tokio_util::sync::CancellationToken::new(),
            )
        };
        let _guard_res = s.collect_final_message().await.unwrap();
        assert_eq!(_guard_res.stop_reason, StopReason::Error);
        assert!(
            _guard_res
                .error_message
                .as_deref()
                .is_some_and(|m| m.contains("AWS_SECRET_ACCESS_KEY")),
            "AKIA key without AWS_SECRET_ACCESS_KEY must fail closed: {:?}",
            _guard_res.error_message
        );
    }

    #[test]
    fn batch2_bedrock_rolling_cache_history_tool_config_sig_append_and_usage() {
        let model = Model {
            id: "anthropic.claude-sonnet-4-5-v1:0".to_string(),
            name: "Claude Sonnet 4.5".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            reasoning: true,
            max_tokens: 8192,
            ..Default::default()
        };
        let ctx = Context {
            system_prompt: Some("Base sys".to_string()),
            messages: vec![
                Message::System(SystemMessage {
                    content: "Lead sys".to_string(),
                    timestamp: 1,
                }),
                Message::User(UserMessage {
                    content: UserContent::Text("u1".to_string()),
                    timestamp: 2,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::ToolCall(ToolCall {
                        id: "tc1".to_string(),
                        name: "legacy_tool".to_string(),
                        arguments: serde_json::Map::new(),
                        arguments_error: None,
                        thought_signature: None,
                    })],
                    api: model.api.clone(),
                    provider: model.provider.clone(),
                    model: model.id.clone(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: 3,
                }),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: "tc1".to_string(),
                    tool_name: "legacy_tool".to_string(),
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: "ok".to_string(),
                        text_signature: None,
                    })],
                    details: None,
                    is_error: false,
                    timestamp: 4,
                    duration_ms: None,
                    usage: None,
                }),
            ],
            tools: None,
        };
        let req = build_bedrock_request(
            &model,
            &ctx,
            &StreamOptions {
                cache_retention: Some(CacheRetention::Short),
                ..Default::default()
            },
        );
        assert_eq!(req["system"][0]["text"], "Base sys");
        assert!(req["system"][1].get("cachePoint").is_some());
        assert_eq!(req["system"][2]["text"], "Lead sys");
        assert!(req["messages"][0]["content"].as_array().unwrap().last().unwrap().get("cachePoint").is_some());
        assert!(req["messages"][2]["content"].as_array().unwrap().last().unwrap().get("cachePoint").is_some());
        assert_eq!(req["toolConfig"]["tools"][0]["toolSpec"]["name"], "legacy_tool");

        let mut st = BedrockStreamState::new(&model);
        let mut ev = Vec::new();
        st.process_event_into(
            &serde_json::json!({ "contentBlockStart": { "contentBlockIndex": 0, "start": {} } }),
            &mut ev,
        );
        st.process_event_into(
            &serde_json::json!({ "contentBlockDelta": { "contentBlockIndex": 0, "delta": { "reasoningContent": { "text": "t", "signature": "sigA" } } } }),
            &mut ev,
        );
        st.process_event_into(
            &serde_json::json!({ "contentBlockDelta": { "contentBlockIndex": 0, "delta": { "reasoningContent": { "signature": "sigB" } } } }),
            &mut ev,
        );
        st.process_event_into(
            &serde_json::json!({ "messageStop": { "stopReason": "model_context_window_exceeded" } }),
            &mut ev,
        );
        st.process_event_into(
            &serde_json::json!({ "metadata": { "usage": { "inputTokens": 10, "outputTokens": 20, "totalTokens": 30, "cacheReadInputTokens": 100, "cacheWriteInputTokens": 50 } } }),
            &mut ev,
        );
        assert!(st.received_terminal && st.received_metadata);
        assert_eq!(st.output.stop_reason, StopReason::ContextExceeded);
        assert_eq!(st.output.usage.total_tokens, 180);
        match &st.output.content[0] {
            AssistantContentBlock::Thinking(th) => {
                assert_eq!(th.thinking_signature.as_deref(), Some("sigAsigB"));
            }
            other => panic!("expected Thinking, got {other:?}"),
        }

        // Claude 3.7 omits interleaved-thinking beta; Claude 4+ includes it; User "\0" -> "<empty>"
        let mut c37 = model.clone();
        c37.id = "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string();
        let req_c37 = build_bedrock_request(
            &c37,
            &Context {
                system_prompt: None,
                messages: vec![Message::User(UserMessage {
                    content: UserContent::Text("\0".to_string()),
                    timestamp: 1,
                })],
                tools: None,
            },
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Low),
                max_tokens: Some(4096),
                ..Default::default()
            },
        );
        assert!(req_c37["additionalModelRequestFields"].get("anthropic_beta").is_none());
        assert_eq!(req_c37["messages"][0]["content"][0]["text"], "<empty>");

        let req_c45 = build_bedrock_request(
            &model,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Low),
                max_tokens: Some(4096),
                ..Default::default()
            },
        );
        assert_eq!(
            req_c45["additionalModelRequestFields"]["anthropic_beta"],
            serde_json::json!(["interleaved-thinking-2025-05-14"])
        );
    }

    #[test]
    fn review_fixes_bedrock_tool_choice_none_forced_suppression_and_non_usage_metadata() {
        let opus = crate::catalog::resolve_model("amazon-bedrock", Some("global.anthropic.claude-opus-5-5")).unwrap();
        let ctx_tools = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            })],
            tools: Some(vec![ToolDefinition {
                name: "read".to_string(),
                description: "r".to_string(),
                parameters: serde_json::json!({"type": "object"}),
            }]),
        };

        // ToolChoice::None omits toolConfig when no tool history exists
        let req_none = build_bedrock_request(
            &opus,
            &ctx_tools,
            &StreamOptions { tool_choice: Some(ToolChoice::None), ..Default::default() },
        );
        assert!(req_none.get("toolConfig").is_none());

        // Forced tool_choice suppresses adaptive thinking
        let req_req = build_bedrock_request(
            &opus,
            &ctx_tools,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::High),
                tool_choice: Some(ToolChoice::Required),
                ..Default::default()
            },
        );
        assert_eq!(req_req["toolConfig"]["toolChoice"], serde_json::json!({ "any": {} }));
        assert!(req_req.get("additionalModelRequestFields").is_none());

        // Non-usage metadata frame after messageStop must NOT mark received_metadata = true
        let mut st = BedrockStreamState::new(&opus);
        let mut ev = Vec::new();
        st.process_event_into(&serde_json::json!({ "messageStop": { "stopReason": "end_turn" } }), &mut ev);
        st.process_event_into(&serde_json::json!({ "metadata": { "trace": {} } }), &mut ev);
        assert!(!st.received_metadata);
        st.process_event_into(&serde_json::json!({ "metadata": { "usage": { "inputTokens": 5, "outputTokens": 5, "totalTokens": 10 } } }), &mut ev);
        assert!(st.received_metadata);
        assert_eq!(st.output.usage.total_tokens, 10);

        // supports_mid_convo_effort attaches block_binding and both required anthropic_beta flags on adaptive & non-adaptive
        let mut mid_opus = opus.clone();
        mid_opus.compat = Some(ModelCompat {
            supports_mid_convo_effort: Some(true),
            ..Default::default()
        });
        let req_mid = build_bedrock_request(
            &mid_opus,
            &ctx_tools,
            &StreamOptions { reasoning: Some(ThinkingLevel::High), ..Default::default() },
        );
        assert_eq!(
            req_mid["additionalModelRequestFields"]["thinking"]["block_binding"]["prefix_mismatch_behavior"],
            "drop_block"
        );
        let betas = req_mid["additionalModelRequestFields"]["anthropic_beta"]
            .as_array()
            .expect("anthropic_beta");
        assert!(betas.contains(&serde_json::json!("mid-conversation-output-config-2026-07-01")));
        assert!(betas.contains(&serde_json::json!("thinking-binding-controls-2026-08-01")));

        let mut mid_non_adaptive = mid_opus.clone();
        mid_non_adaptive.id = "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string();
        let req_mid_non_ad = build_bedrock_request(
            &mid_non_adaptive,
            &ctx_tools,
            &StreamOptions { reasoning: Some(ThinkingLevel::Medium), ..Default::default() },
        );
        assert_eq!(
            req_mid_non_ad["additionalModelRequestFields"]["thinking"]["block_binding"]["prefix_mismatch_behavior"],
            "drop_block"
        );
        let betas_non_ad = req_mid_non_ad["additionalModelRequestFields"]["anthropic_beta"]
            .as_array()
            .expect("non-adaptive anthropic_beta");
        assert!(betas_non_ad.contains(&serde_json::json!("mid-conversation-output-config-2026-07-01")));
        assert!(betas_non_ad.contains(&serde_json::json!("thinking-binding-controls-2026-08-01")));

        // Colliding contentBlockIndex closes prior block before starting new block (without leaking unstarted ToolCall)
        let mut st_col = BedrockStreamState::new(&opus);
        let mut ev_col = Vec::new();
        st_col.process_event_into(
            &serde_json::json!({"contentBlockDelta":{"contentBlockIndex":0,"delta":{"text":"hi"}}}).to_string().parse::<serde_json::Value>().unwrap(),
            &mut ev_col,
        );
        st_col.process_event_into(
            &serde_json::json!({"contentBlockStart":{"contentBlockIndex":0,"start":{"toolUse":{"toolUseId":"t1","name":"read"}}}}),
            &mut ev_col,
        );
        assert!(ev_col.iter().any(|e| matches!(
            e,
            AssistantMessageEvent::TextEnd { content_index: 0, partial, .. } if partial.content.len() == 1
        )));
    }

    #[tokio::test]
    async fn unit3_bedrock_api_key_iam_classification_refusal_pause_turn_and_thinking_map() {
        static UNIT3_BEDROCK_ENV_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
            std::sync::LazyLock::new(|| tokio::sync::Mutex::const_new(()));
        struct EnvRestore(&'static str, Option<std::ffi::OsString>);
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                unsafe {
                    match &self.1 {
                        Some(v) => std::env::set_var(self.0, v),
                        None => std::env::remove_var(self.0),
                    }
                }
            }
        }

        // 1. BEDROCK_API_KEY env fallback & non-AKIA bearer token with ambient AWS_SECRET_ACCESS_KEY
        let (addr_tx, addr_rx) = tokio::sync::oneshot::channel::<String>();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            for _ in 0..2 {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    if req.to_ascii_lowercase().contains("authorization: bearer gw-token-123") {
                        // First check uses explicit non-ABSK bearer token
                    }
                    let _ = sock
                        .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                        .await;
                }
            }
        });
        drop(addr_tx);
        drop(addr_rx);

        let mut model = Model {
            id: "anthropic.claude-sonnet-4-5-v1:0".to_string(),
            name: "Claude Sonnet 4.5".to_string(),
            api: "bedrock-converse-stream".to_string(),
            provider: "amazon-bedrock".to_string(),
            base_url: format!("http://127.0.0.1:{port}"),
            reasoning: true,
            max_tokens: 8192,
            ..Default::default()
        };
        let ctx = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };

        // Hold env lock across stream execution so the spawned task observes BEDROCK_API_KEY.
        let (msg_explicit, msg_env) = {
            let _lock = UNIT3_BEDROCK_ENV_LOCK.lock().await;
            let prev_sk = std::env::var_os("AWS_SECRET_ACCESS_KEY");
            let prev_br = std::env::var_os("AWS_BEARER_TOKEN_BEDROCK");
            let prev_ak = std::env::var_os("AWS_ACCESS_KEY_ID");
            let prev_bk = std::env::var_os("BEDROCK_API_KEY");
            unsafe {
                std::env::set_var("AWS_SECRET_ACCESS_KEY", "dummy-secret");
                std::env::remove_var("AWS_BEARER_TOKEN_BEDROCK");
                std::env::remove_var("AWS_ACCESS_KEY_ID");
                std::env::set_var("BEDROCK_API_KEY", "bedrock-env-bearer");
            }
            let _g1 = EnvRestore("AWS_SECRET_ACCESS_KEY", prev_sk);
            let _g2 = EnvRestore("AWS_BEARER_TOKEN_BEDROCK", prev_br);
            let _g3 = EnvRestore("AWS_ACCESS_KEY_ID", prev_ak);
            let _g4 = EnvRestore("BEDROCK_API_KEY", prev_bk);

            let prov = BedrockProvider::new();
            let mut s_explicit = prov.stream(
                &model,
                &ctx,
                &StreamOptions {
                    api_key: Some("gw-token-123".to_string()),
                    ..Default::default()
                },
                tokio_util::sync::CancellationToken::new(),
            );
            let mut s_env = prov.stream(
                &model,
                &ctx,
                &StreamOptions::default(),
                tokio_util::sync::CancellationToken::new(),
            );
            (
                s_explicit.collect_final_message().await.unwrap(),
                s_env.collect_final_message().await.unwrap(),
            )
        };
        assert!(
            !msg_explicit
                .error_message
                .as_deref()
                .unwrap_or("")
                .contains("AWS_SECRET_ACCESS_KEY"),
            "non-ABSK bearer key must not be misclassified as IAM SigV4: {:?}",
            msg_explicit.error_message
        );
        let msg_env_msg = msg_env;
        assert!(
            !msg_env_msg
                .error_message
                .as_deref()
                .unwrap_or("")
                .contains("credentials missing"),
            "BEDROCK_API_KEY must be accepted as env fallback: {:?}",
            msg_env_msg.error_message
        );
        srv.abort();

        // 2. guardrail_intervened / refusal -> Refusal, pause_turn -> PauseTurn
        let mut st_ref = BedrockStreamState::new(&model);
        let mut ev_ref = Vec::new();
        st_ref.process_event_into(
            &serde_json::json!({"messageStop":{"stopReason":"guardrail_intervened"}}),
            &mut ev_ref,
        );
        assert_eq!(st_ref.finish_into(&mut ev_ref).stop_reason, StopReason::Refusal);

        let mut st_pause = BedrockStreamState::new(&model);
        let mut ev_pause = Vec::new();
        st_pause.process_event_into(
            &serde_json::json!({"messageStop":{"stopReason":"pause_turn"}}),
            &mut ev_pause,
        );
        assert_eq!(st_pause.finish_into(&mut ev_pause).stop_reason, StopReason::PauseTurn);

        // 3. Sonnet 5.5 is_off_mapped_to_null suppresses between_tools, and thinking_level_map remaps
        let mut sonnet55 = model.clone();
        sonnet55.id = "anthropic.claude-sonnet-5-5-v1:0".to_string();
        sonnet55.thinking_level_map = Some(HashMap::from([("off".to_string(), None)]));
        let req_off_null = build_bedrock_request(
            &sonnet55,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Off),
                ..Default::default()
            },
        );
        assert!(
            req_off_null.get("additionalModelRequestFields").is_none(),
            "off=null must suppress between_tools: {req_off_null}"
        );

        model.thinking_level_map = Some(HashMap::from([("minimal".to_string(), Some("low".to_string()))]));
        let req_mapped = build_bedrock_request(
            &model,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Minimal),
                max_tokens: Some(8192),
                ..Default::default()
            },
        );
        assert_eq!(
            req_mapped["additionalModelRequestFields"]["thinking"]["budget_tokens"],
            2048
        );
    }
}
