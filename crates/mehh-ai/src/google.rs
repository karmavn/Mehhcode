//! Google Generative AI API client, request builder, and SSE event processing.

use futures::StreamExt;

use crate::oauth::redact_error_body_with_limit;
use crate::retry::{
    default_http_client, retry_failure_event, send_with_retry_with_secrets, RetryPolicy,
    DEFAULT_STREAM_CHUNK_TIMEOUT,
};
use crate::sse::SseParser;
#[cfg(test)]
use crate::sse::SseEvent;
use crate::stream::{create_event_stream, AssistantEventSender, AssistantEventStream, LlmProvider};
use crate::types::*;

/// Provider for Google Generative AI API.
pub struct GoogleProvider {
    client: reqwest::Client,
}

impl GoogleProvider {
    /// Creates a new Google provider with default HTTP client.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a new Google provider with the given HTTP client.
    pub fn with_client(client: reqwest::Client) -> Self {
        Self { client }
    }
}

impl Default for GoogleProvider {
    fn default() -> Self {
        Self {
            client: default_http_client(),
        }
    }
}

use crate::http_safety::{insert_custom_headers, non_empty_env, non_empty_trimmed};

impl LlmProvider for GoogleProvider {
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
        let body_res = serde_json::to_vec(&build_google_request_ref(&model, context, &options))
            .map_err(|e| format!("Failed to serialize request body: {e}"));

        let is_vertex_oauth = |tok: &str| -> bool {
            let t = tok.trim();
            t.starts_with("ya29.")
                || (t.starts_with("eyJ") && t.split('.').count() == 3)
        };
        let (api_key, is_vertex_api_key) = if model.api == "google-vertex" {
            if let Some(opt_key) = non_empty_trimmed(options.api_key.as_deref()) {
                let is_api_key = !is_vertex_oauth(&opt_key);
                (Some(opt_key), is_api_key)
            } else {
                let env_key = non_empty_env("GOOGLE_CLOUD_API_KEY");
                let is_api_key = env_key.as_deref().is_some_and(|k| !is_vertex_oauth(k));
                (env_key, is_api_key)
            }
        } else {
            (non_empty_trimmed(options.api_key.as_deref()), false)
        };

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
            let url = match try_resolve_google_endpoint_for_auth(&model, is_vertex_api_key)
                .and_then(|u| crate::http_safety::validate_provider_url(&u).map(|parsed| parsed.to_string()))
            {
                Ok(u) => u,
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

            let mut secrets_owned: Vec<String> = api_key.clone().into_iter().collect();
            crate::retry::collect_header_secrets(&mut secrets_owned, model.headers.as_ref());
            crate::retry::collect_header_secrets(&mut secrets_owned, options.headers.as_ref());
            let secret_refs: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();

            let mut header_map = reqwest::header::HeaderMap::new();
            header_map.insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static("application/json"),
            );
            header_map.insert(
                reqwest::header::ACCEPT,
                reqwest::header::HeaderValue::from_static("text/event-stream"),
            );
            if let Some(ref key) = api_key {
                let is_bearer =
                    (model.api == "google-vertex" && !is_vertex_api_key) || key.starts_with("ya29.");
                let (h_name, h_val_res) = if is_bearer {
                    (
                        reqwest::header::AUTHORIZATION,
                        reqwest::header::HeaderValue::from_str(&format!("Bearer {key}")),
                    )
                } else {
                    (
                        reqwest::header::HeaderName::from_static("x-goog-api-key"),
                        reqwest::header::HeaderValue::from_str(key),
                    )
                };
                match h_val_res {
                    Ok(val) => {
                        header_map.insert(h_name, val);
                    }
                    Err(e) => {
                        let mut err_msg = AssistantMessage::empty_for_model(&model);
                        err_msg.stop_reason = StopReason::Error;
                        err_msg.error_message = Some(redact_error_body_with_limit(
                            &format!("Invalid auth header: {e}"),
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
            if let Err(e) = insert_custom_headers(&mut header_map, model.headers.as_ref())
                .and_then(|_| insert_custom_headers(&mut header_map, options.headers.as_ref()))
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

            let resp = match send_with_retry_with_secrets(
                || {
                    client
                        .post(&url)
                        .headers(header_map.clone())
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
            let mut sse_parser = SseParser::new();
            let mut state = GoogleStreamState::new(&model);
            state.set_secrets(secrets_owned.clone());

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
                                let events = sse_parser.feed_bytes(&bytes);
                                if sse_parser.has_overflowed() {
                                    state.mark_error("SSE event exceeded maximum buffer size (16 MiB)");
                                    let mut batch = Vec::new();
                                    state.finish_into(&mut batch);
                                    sender.send_batch(batch).await;
                                    return;
                                }
                                let mut batch = Vec::new();
                                for ev in events {
                                    state.process_chunk_into(&ev.data, &mut batch);
                                }
                                if !sender.send_batch(batch).await {
                                    return;
                                }
                                if state.done {
                                    drop(sender);
                                    crate::retry::drain_stream_for_keepalive(&mut byte_stream)
                                        .await;
                                    return;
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

            if sse_parser.has_overflowed() {
                state.mark_error("SSE event exceeded maximum buffer size (16 MiB)");
                let mut batch = Vec::new();
                state.finish_into(&mut batch);
                sender.send_batch(batch).await;
                return;
            }
            let remaining = sse_parser.finish();
            let mut batch = Vec::new();
            if sse_parser.has_overflowed() {
                state.mark_error("SSE event exceeded maximum buffer size (16 MiB)");
            } else if sse_parser.has_pending_bytes() {
                state.mark_error("Stream ended prematurely before Google completion");
            } else {
                for ev in remaining {
                    state.process_chunk_into(&ev.data, &mut batch);
                }
                if !state.received_terminal {
                    state.mark_error("Stream ended prematurely before Google completion");
                }
            }
            state.finish_into(&mut batch);
            sender.send_batch(batch).await;
        });

        stream
    }
}

fn ensure_alt_sse(raw_url: &str) -> anyhow::Result<String> {
    let mut url = reqwest::Url::parse(raw_url.trim()).map_err(|e| {
        anyhow::anyhow!(
            "Invalid Google endpoint URL '{}': {e}",
            crate::http_safety::sanitize_url_for_error(raw_url)
        )
    })?;
    if url.scheme() != "http" && url.scheme() != "https" {
        anyhow::bail!("Unsupported scheme '{}' in Google endpoint URL", url.scheme());
    }
    let mut alt_count = 0usize;
    let mut alt_is_sse = false;
    for (k, v) in url.query_pairs() {
        if k.eq_ignore_ascii_case("alt") {
            alt_count += 1;
            alt_is_sse = k == "alt" && v == "sse";
        }
    }
    if alt_count != 1 || !alt_is_sse {
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("alt"))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let mut qp = url.query_pairs_mut();
        qp.clear();
        for (k, v) in kept {
            qp.append_pair(&k, &v);
        }
        qp.append_pair("alt", "sse");
    }
    Ok(url.to_string())
}

fn validate_gcp_location(location: &str) -> anyhow::Result<()> {
    if location.is_empty()
        || !location
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        anyhow::bail!("Invalid Google Cloud location '{location}'");
    }
    Ok(())
}

fn validate_gcp_project(project: &str) -> anyhow::Result<()> {
    if project.is_empty()
        || project == "."
        || project.starts_with('.')
        || project.ends_with('.')
        || project.contains("..")
        || !project
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':'))
    {
        anyhow::bail!("Invalid Google Cloud project '{project}'");
    }
    Ok(())
}

/// Appends `suffix_path` onto `trimmed_base` while preserving query parameters, then ensures `?alt=sse`.
fn resolve_google_base_with_path(trimmed_base: &str, suffix_path: &str) -> anyhow::Result<String> {
    let normalize_suffix = |base_path: &str| -> String {
        let base_segs: Vec<&str> = base_path.split('/').filter(|s| !s.is_empty()).collect();
        let suffix_segs: Vec<&str> = suffix_path.split('/').filter(|s| !s.is_empty()).collect();
        let max_overlap = base_segs.len().min(suffix_segs.len());
        let mut overlap = 0usize;
        for k in (1..=max_overlap).rev() {
            if base_segs[base_segs.len() - k..] == suffix_segs[..k] {
                overlap = k;
                break;
            }
        }
        let mut combined: Vec<&str> = Vec::with_capacity(base_segs.len() + suffix_segs.len() - overlap);
        combined.extend_from_slice(&base_segs);
        combined.extend_from_slice(&suffix_segs[overlap..]);
        let joined = combined.join("/");
        if base_path.starts_with('/') {
            format!("/{joined}")
        } else {
            joined
        }
    };
    if let Ok(mut parsed) = reqwest::Url::parse(trimmed_base) {
        let base_path = parsed.path().to_string();
        parsed.set_path(&normalize_suffix(&base_path));
        return ensure_alt_sse(parsed.as_str());
    }
    let next = normalize_suffix(trimmed_base);
    ensure_alt_sse(&format!("{next}?alt=sse"))
}

/// Resolves and validates the endpoint URL for Google Generative AI or Google Vertex AI.
pub fn try_resolve_google_endpoint(model: &Model) -> anyhow::Result<String> {
    try_resolve_google_endpoint_for_auth(model, false)
}

fn try_resolve_google_endpoint_for_auth(
    model: &Model,
    is_vertex_api_key: bool,
) -> anyhow::Result<String> {
    let trimmed_id = model.id.trim();
    if trimmed_id.is_empty() {
        anyhow::bail!("Google model ID must not be empty");
    }
    let encoded_model = crate::oauth::percent_encode(trimmed_id);
    let trimmed_base = model.base_url.trim();

    if model.api == "google-vertex" {
        if trimmed_base.contains(":streamGenerateContent") {
            return ensure_alt_sse(trimmed_base);
        }
        if trimmed_base.is_empty() {
            if is_vertex_api_key {
                // Vertex AI Express Mode uses aiplatform.googleapis.com with an API key and no project ID.
                return Ok(format!(
                    "https://aiplatform.googleapis.com/v1/publishers/google/models/{encoded_model}:streamGenerateContent?alt=sse"
                ));
            }
            let project_opt = non_empty_env("GOOGLE_CLOUD_PROJECT")
                .or_else(|| non_empty_env("GCLOUD_PROJECT"));

            let location = non_empty_env("GOOGLE_CLOUD_LOCATION")
                .unwrap_or_else(|| "us-central1".to_string());
            validate_gcp_location(&location)?;

            let project = project_opt.ok_or_else(|| {
                anyhow::anyhow!(
                    "Google Vertex AI project is not configured: set GOOGLE_CLOUD_PROJECT or GCLOUD_PROJECT"
                )
            })?;
            validate_gcp_project(&project)?;

            let host = if location.eq_ignore_ascii_case("global") {
                "aiplatform.googleapis.com".to_string()
            } else {
                format!("{location}-aiplatform.googleapis.com")
            };
            Ok(format!(
                "https://{host}/v1/projects/{project}/locations/{location}/publishers/google/models/{encoded_model}:streamGenerateContent?alt=sse"
            ))
        } else {
            if let Ok(mut parsed) = reqwest::Url::parse(trimmed_base) {
                let is_vertex_root = parsed
                    .host_str()
                    .is_some_and(|h| {
                        h.eq_ignore_ascii_case("aiplatform.googleapis.com")
                            || h.to_ascii_lowercase().ends_with("-aiplatform.googleapis.com")
                    })
                    && !parsed.path().contains("/projects/")
                    && !parsed.path().contains("/publishers/");
                if is_vertex_root {
                    if !matches!(parsed.scheme(), "http" | "https") {
                        anyhow::bail!("Unsupported scheme '{}' in Google endpoint URL", parsed.scheme());
                    }
                    let host_lower = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
                    let base_path = parsed.path().trim_end_matches('/');
                    let ver_path = if base_path.is_empty() {
                        "/v1".to_string()
                    } else {
                        base_path.to_string()
                    };
                    if is_vertex_api_key {
                        if host_lower != "aiplatform.googleapis.com" {
                            parsed
                                .set_host(Some("aiplatform.googleapis.com"))
                                .map_err(|e| anyhow::anyhow!("Invalid Vertex Express host: {e}"))?;
                        }
                        parsed.set_path(&format!(
                            "{ver_path}/publishers/google/models/{encoded_model}:streamGenerateContent"
                        ));
                    } else {
                        let host_location = if host_lower == "aiplatform.googleapis.com" {
                            Some("global".to_string())
                        } else {
                            host_lower
                                .strip_suffix("-aiplatform.googleapis.com")
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        };
                        let location = if host_lower == "aiplatform.googleapis.com" {
                            non_empty_env("GOOGLE_CLOUD_LOCATION").unwrap_or_else(|| "global".to_string())
                        } else {
                            host_location
                                .or_else(|| non_empty_env("GOOGLE_CLOUD_LOCATION"))
                                .unwrap_or_else(|| "us-central1".to_string())
                        };
                        validate_gcp_location(&location)?;
                        let project_opt = non_empty_env("GOOGLE_CLOUD_PROJECT")
                            .or_else(|| non_empty_env("GCLOUD_PROJECT"));
                        if let Some(project) = project_opt {
                            validate_gcp_project(&project)?;
                            if host_lower == "aiplatform.googleapis.com"
                                && !location.eq_ignore_ascii_case("global")
                            {
                                parsed
                                    .set_host(Some(&format!("{location}-aiplatform.googleapis.com")))
                                    .map_err(|e| anyhow::anyhow!("Invalid Vertex regional host: {e}"))?;
                            }
                            parsed.set_path(&format!(
                                "{ver_path}/projects/{project}/locations/{location}/publishers/google/models/{encoded_model}:streamGenerateContent"
                            ));
                        } else {
                            anyhow::bail!(
                                "Google Vertex AI project is not configured: set GOOGLE_CLOUD_PROJECT or GCLOUD_PROJECT"
                            );
                        }
                    }
                    return ensure_alt_sse(parsed.as_str());
                }
            }
            resolve_google_base_with_path(
                trimmed_base,
                &format!("publishers/google/models/{encoded_model}:streamGenerateContent"),
            )
        }
    } else if trimmed_base.contains(":streamGenerateContent") {
        ensure_alt_sse(trimmed_base)
    } else {
        let base_url = if trimmed_base.is_empty() {
            "https://generativelanguage.googleapis.com/v1beta"
        } else {
            trimmed_base
        };
        resolve_google_base_with_path(
            base_url,
            &format!("models/{encoded_model}:streamGenerateContent"),
        )
    }
}

/// Resolves the endpoint URL for Google Generative AI or Google Vertex AI.
pub fn resolve_google_endpoint(model: &Model) -> String {
    try_resolve_google_endpoint(model).unwrap_or_default()
}

fn get_gemini_major_version(model_id: &str) -> Option<u32> {
    let lower = crate::model_discovery::bare_gemini_id(model_id);
    let prefix = if let Some(stripped) = lower.strip_prefix("gemini-live-") {
        stripped
    } else {
        lower.strip_prefix("gemini-")?
    };
    let num_str: String = prefix.chars().take_while(|c| c.is_ascii_digit()).collect();
    num_str.parse().ok()
}

pub fn requires_tool_call_id(model_id: &str) -> bool {
    let bare = crate::model_discovery::bare_gemini_id(model_id);
    bare.starts_with("claude-")
        || bare.starts_with("gpt-oss-")
        || get_gemini_major_version(&bare).map(|v| v >= 3).unwrap_or(false)
}

fn normalize_google_tool_call_id(id: &str, model: &Model) -> String {
    if !requires_tool_call_id(&model.id) {
        return id.to_string();
    }
    crate::transform_messages::sanitize_and_cap_tool_call_id(id, 64)
}

fn ensure_object_schema(schema: &serde_json::Value) -> serde_json::Value {
    match schema {
        serde_json::Value::Object(map) => {
            let mut out = map.clone();
            out.remove("$schema");
            if !out.contains_key("type")
                && !out.contains_key("anyOf")
                && !out.contains_key("oneOf")
                && !out.contains_key("allOf")
            {
                out.insert("type".to_string(), serde_json::json!("object"));
            }
            serde_json::Value::Object(out)
        }
        _ => serde_json::json!({ "type": "object" }),
    }
}

fn push_google_turn(
    contents: &mut Vec<serde_json::Value>,
    role: &str,
    parts: Vec<serde_json::Value>,
) {
    if parts.is_empty() {
        return;
    }
    if let Some(last) = contents.last_mut() {
        if last.get("role").and_then(|r| r.as_str()) == Some(role) {
            if let Some(existing) = last.get_mut("parts").and_then(|p| p.as_array_mut()) {
                existing.extend(parts);
                return;
            }
        }
    }
    contents.push(serde_json::json!({
        "role": role,
        "parts": parts,
    }));
}

fn resolve_gemini_thinking_level(
    requested: ThinkingLevel,
    profile: &crate::model_discovery::ModelThinkingProfile,
) -> ThinkingLevel {
    if profile.levels.contains(&requested) {
        return requested;
    }
    match requested {
        ThinkingLevel::Max | ThinkingLevel::Xhigh => {
            if profile.levels.contains(&ThinkingLevel::Xhigh) {
                ThinkingLevel::Xhigh
            } else if profile.levels.contains(&ThinkingLevel::High) {
                ThinkingLevel::High
            } else {
                profile.default_level
            }
        }
        ThinkingLevel::Minimal | ThinkingLevel::Off => {
            if profile.levels.contains(&ThinkingLevel::Minimal) {
                ThinkingLevel::Minimal
            } else if profile.levels.contains(&ThinkingLevel::Low) {
                ThinkingLevel::Low
            } else {
                profile.default_level
            }
        }
        ThinkingLevel::Low | ThinkingLevel::Medium | ThinkingLevel::High => profile.default_level,
    }
}

fn gemini_thinking_level_str(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off | ThinkingLevel::Minimal => "MINIMAL",
        ThinkingLevel::Low => "LOW",
        ThinkingLevel::Medium => "MEDIUM",
        ThinkingLevel::High => "HIGH",
        ThinkingLevel::Xhigh | ThinkingLevel::Max => "XHIGH",
    }
}

/// Builds the JSON request payload for Google Generative AI API.
pub fn build_google_request(
    model: &Model,
    context: &Context,
    options: &StreamOptions,
) -> serde_json::Value {
    build_google_request_ref(model, ContextRef::from(context), options)
}

pub(crate) fn build_google_request_ref(
    model: &Model,
    context: ContextRef<'_>,
    options: &StreamOptions,
) -> serde_json::Value {
    use crate::transform_messages::transform_messages_cow;
    use crate::unicode::sanitize_surrogates_cow;

    let mut system_text = String::new();
    let mut push_sys = |s: &str| {
        if !s.trim().is_empty() {
            if !system_text.is_empty() {
                system_text.push_str("\n\n");
            }
            system_text.push_str(&sanitize_surrogates_cow(s));
        }
    };
    if let Some(sys) = context.system_prompt {
        push_sys(sys);
    }

    let transformed_messages = transform_messages_cow(
        context.messages,
        model,
        Some(|id: &str, m: &Model, _a: &AssistantMessage| normalize_google_tool_call_id(id, m)),
    );

    let mut contents: Vec<serde_json::Value> = Vec::new();
    let mut has_seen_non_system = false;
    let is_gemini_3_plus = get_gemini_major_version(&model.id).is_some_and(|v| v >= 3);

    let mut i = 0;
    while i < transformed_messages.len() {
        let msg = &transformed_messages[i];
        if !matches!(msg, Message::System(_)) {
            has_seen_non_system = true;
        }
        match msg {
            Message::System(sys) => {
                if !has_seen_non_system {
                    push_sys(&sys.content);
                } else {
                    let sanitized = sanitize_surrogates_cow(&sys.content);
                    if !sanitized.trim().is_empty() {
                        push_google_turn(
                            &mut contents,
                            "user",
                            vec![serde_json::json!({ "text": sanitized })],
                        );
                    }
                }
                i += 1;
            }
            Message::User(u) => {
                let mut parts: Vec<serde_json::Value> = match &u.content {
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
                            UserContentBlock::Image(img) => Some(serde_json::json!({
                                "inlineData": {
                                    "mimeType": img.mime_type,
                                    "data": img.data,
                                }
                            })),
                        })
                        .collect(),
                };
                if parts.is_empty() {
                    parts.push(serde_json::json!({ "text": "<empty>" }));
                }
                // Merge consecutive user turns (e.g. steering after tool results).
                push_google_turn(&mut contents, "user", parts);
                i += 1;
            }
            Message::Assistant(a) => {
                let is_same_model =
                    a.provider.eq_ignore_ascii_case(&model.provider) && a.model == model.id;
                let mut parts: Vec<serde_json::Value> = Vec::new();
                for block in &a.content {
                    match block {
                        AssistantContentBlock::Text(tc) => {
                            let thought_sig = if is_same_model {
                                tc.text_signature.as_deref()
                            } else {
                                None
                            };
                            let sanitized = sanitize_surrogates_cow(&tc.text);
                            if !sanitized.trim().is_empty() || thought_sig.is_some() {
                                let mut p = serde_json::Map::new();
                                p.insert("text".to_string(), serde_json::json!(sanitized));
                                if let Some(sig) = thought_sig {
                                    p.insert("thoughtSignature".to_string(), serde_json::json!(sig));
                                }
                                parts.push(serde_json::Value::Object(p));
                            }
                        }
                        AssistantContentBlock::Thinking(th) => {
                            if is_same_model {
                                let sanitized = sanitize_surrogates_cow(&th.thinking);
                                let mut p = serde_json::Map::new();
                                p.insert("thought".to_string(), serde_json::json!(true));
                                p.insert("text".to_string(), serde_json::json!(sanitized));
                                if let Some(sig) = &th.thinking_signature {
                                    p.insert("thoughtSignature".to_string(), serde_json::json!(sig));
                                }
                                parts.push(serde_json::Value::Object(p));
                            } else {
                                let sanitized = sanitize_surrogates_cow(&th.thinking);
                                if !sanitized.trim().is_empty() {
                                    let mut p = serde_json::Map::new();
                                    p.insert("text".to_string(), serde_json::json!(sanitized));
                                    parts.push(serde_json::Value::Object(p));
                                }
                            }
                        }
                        AssistantContentBlock::ToolCall(tc) => {
                            let mut fc = serde_json::Map::new();
                            fc.insert("name".to_string(), serde_json::json!(tc.name));
                            fc.insert(
                                "args".to_string(),
                                serde_json::Value::Object(tc.arguments.clone()),
                            );
                            if requires_tool_call_id(&model.id) && !tc.id.is_empty() {
                                fc.insert("id".to_string(), serde_json::json!(tc.id));
                            }
                            let mut p = serde_json::Map::new();
                            p.insert("functionCall".to_string(), serde_json::Value::Object(fc));
                            let effective_sig = if is_same_model {
                                tc.thought_signature
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                            } else {
                                None
                            };
                            if let Some(sig) = effective_sig {
                                p.insert("thoughtSignature".to_string(), serde_json::json!(sig));
                            } else if is_gemini_3_plus {
                                // Gemini 3+ rejects history functionCall parts without a thoughtSignature.
                                p.insert(
                                    "thoughtSignature".to_string(),
                                    serde_json::json!("skip_thought_signature_validator"),
                                );
                            }
                            parts.push(serde_json::Value::Object(p));
                        }
                    }
                }
                push_google_turn(&mut contents, "model", parts);
                i += 1;
            }
            Message::ToolResult(_) => {
                // Keep all functionResponse parts contiguous before any inlineData image parts.
                let mut response_parts: Vec<serde_json::Value> = Vec::new();
                let mut image_parts: Vec<serde_json::Value> = Vec::new();
                let mut j = i;
                while j < transformed_messages.len() {
                    let Message::ToolResult(tr) = &transformed_messages[j] else {
                        break;
                    };
                    let mut text = String::new();
                    let mut has_text = false;
                    for b in &tr.content {
                        if let ToolResultContentBlock::Text(tc) = b {
                            if has_text {
                                text.push('\n');
                            }
                            text.push_str(&sanitize_surrogates_cow(&tc.text));
                            has_text = true;
                        }
                    }

                    let response_obj = if tr.is_error {
                        serde_json::json!({ "error": text })
                    } else {
                        serde_json::json!({ "result": text })
                    };

                    let mut fr = serde_json::Map::new();
                    fr.insert("name".to_string(), serde_json::json!(tr.tool_name));
                    fr.insert("response".to_string(), response_obj);
                    if requires_tool_call_id(&model.id) && !tr.tool_call_id.is_empty() {
                        fr.insert("id".to_string(), serde_json::json!(tr.tool_call_id));
                    }
                    response_parts.push(serde_json::json!({ "functionResponse": fr }));

                    for block in &tr.content {
                        if let ToolResultContentBlock::Image(img) = block {
                            image_parts.push(serde_json::json!({
                                "inlineData": {
                                    "mimeType": img.mime_type,
                                    "data": img.data,
                                }
                            }));
                        }
                    }
                    j += 1;
                }
                i = j;
                response_parts.extend(image_parts);
                push_google_turn(&mut contents, "user", response_parts);
            }
        }
    }

    if contents.is_empty() {
        push_google_turn(
            &mut contents,
            "user",
            vec![serde_json::json!({ "text": "<empty>" })],
        );
    } else if contents
        .first()
        .and_then(|m| m.get("role"))
        .and_then(|r| r.as_str())
        == Some("model")
    {
        contents.insert(
            0,
            serde_json::json!({
                "role": "user",
                "parts": [{ "text": "<empty>" }],
            }),
        );
    }

    let mut req_map = serde_json::Map::new();

    if !system_text.is_empty() {
        req_map.insert(
            "systemInstruction".to_string(),
            serde_json::json!({
                "parts": [{ "text": system_text }]
            }),
        );
    }

    req_map.insert("contents".to_string(), serde_json::Value::Array(contents));

    if let Some(tools) = context.tools {
        if !tools.is_empty() {
            let decls: Vec<serde_json::Value> = tools
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "name": t.name,
                        "description": t.description,
                        "parametersJsonSchema": ensure_object_schema(&t.parameters),
                    })
                })
                .collect();
            req_map.insert(
                "tools".to_string(),
                serde_json::json!([{ "functionDeclarations": decls }]),
            );
            match options.tool_choice {
                Some(ToolChoice::None) => {
                    req_map.insert(
                        "toolConfig".to_string(),
                        serde_json::json!({ "functionCallingConfig": { "mode": "NONE" } }),
                    );
                }
                Some(ToolChoice::Required) => {
                    req_map.insert(
                        "toolConfig".to_string(),
                        serde_json::json!({ "functionCallingConfig": { "mode": "ANY" } }),
                    );
                }
                Some(ToolChoice::Tool(ref name)) => {
                    req_map.insert(
                        "toolConfig".to_string(),
                        serde_json::json!({
                            "functionCallingConfig": {
                                "mode": "ANY",
                                "allowedFunctionNames": [name],
                            }
                        }),
                    );
                }
                Some(ToolChoice::Auto) | None => {}
            }
        }
    }

    let supports_temperature = model
        .compat
        .as_ref()
        .and_then(|c| c.supports_temperature)
        .unwrap_or(true);
    let mut gen_config = serde_json::Map::new();
    if supports_temperature {
        if let Some(temp) = options.temperature {
            if !crate::model_discovery::gemini_ignores_sampling_params(&model.id) {
                gen_config.insert("temperature".to_string(), serde_json::json!(temp));
            }
        }
    }
    if let Some(max_tokens) = options.max_tokens {
        gen_config.insert("maxOutputTokens".to_string(), serde_json::json!(max_tokens));
    }
    if model.reasoning {
        let profile = crate::model_discovery::model_thinking_profile(model);
        let uses_thinking_level = crate::model_discovery::gemini_uses_thinking_level(&model.id);
        let mapped_reasoning = options
            .reasoning
            .map(|r| crate::types::resolve_mapped_thinking_level(model, r));
        let skip_thinking = matches!(mapped_reasoning, Some(None));
        let eff_reasoning = match mapped_reasoning {
            Some(Some(lvl)) => Some(lvl),
            Some(None) | None => None,
        };
        if !skip_thinking {
            if eff_reasoning == Some(ThinkingLevel::Off) {
                // Gemini 2.5 Flash / Flash-Lite disable thinking via thinkingBudget: 0.
                // Gemini 3+ Flash/Lite cannot truly turn off thinking; map Off to nearest-off MINIMAL
                // when supported, and omit thinkingConfig on models where minimal is unsupported.
                if uses_thinking_level {
                    if profile.levels.contains(&ThinkingLevel::Minimal) {
                        gen_config.insert(
                            "thinkingConfig".to_string(),
                            serde_json::json!({ "thinkingLevel": "MINIMAL" }),
                        );
                    }
                } else if profile.can_disable {
                    gen_config.insert(
                        "thinkingConfig".to_string(),
                        serde_json::json!({ "thinkingBudget": 0 }),
                    );
                }
            } else {
                let mut thinking_config = serde_json::Map::new();
                let mut disabled_via_zero_budget = false;
                if uses_thinking_level {
                    if let Some(requested) = eff_reasoning {
                        let mapped = resolve_gemini_thinking_level(requested, &profile);
                        thinking_config.insert(
                            "thinkingLevel".to_string(),
                            serde_json::json!(gemini_thinking_level_str(mapped)),
                        );
                    }
                } else {
                    let bare = crate::model_discovery::bare_gemini_id(&model.id);
                    let max_budget: u64 = if bare.starts_with("gemini-2.5-flash") {
                        24_576
                    } else {
                        32_768
                    };
                    let custom_u64 = options.thinking_budget_tokens.or_else(|| {
                        let budgets = options.thinking_budgets.as_ref()?;
                        match eff_reasoning? {
                            ThinkingLevel::Minimal => budgets.minimal,
                            ThinkingLevel::Low => budgets.low,
                            ThinkingLevel::Medium => budgets.medium,
                            ThinkingLevel::High => budgets.high,
                            ThinkingLevel::Xhigh => budgets.xhigh.or(budgets.high),
                            ThinkingLevel::Max => budgets.max.or(budgets.xhigh).or(budgets.high),
                            ThinkingLevel::Off => None,
                        }
                    });
                    let budget_opt: Option<u64> = if let Some(raw) = custom_u64 {
                        let mut clamped = raw.min(max_budget);
                        if !profile.can_disable {
                            clamped = clamped.max(128);
                        } else if bare.starts_with("gemini-2.5-flash-lite") && clamped > 0 {
                            clamped = clamped.max(512);
                        }
                        Some(clamped)
                    } else {
                        let default_val = match eff_reasoning {
                            Some(ThinkingLevel::Minimal) => Some(128u64),
                            Some(ThinkingLevel::Low) => Some(2048),
                            Some(ThinkingLevel::Medium) => Some(8192),
                            Some(ThinkingLevel::High)
                            | Some(ThinkingLevel::Xhigh)
                            | Some(ThinkingLevel::Max) => Some(max_budget),
                            _ => None,
                        };
                        default_val.map(|b| {
                            let mut adjusted = b.min(max_budget);
                            if !profile.can_disable {
                                adjusted = adjusted.max(128);
                            } else if bare.starts_with("gemini-2.5-flash-lite") && adjusted > 0 {
                                adjusted = adjusted.max(512);
                            }
                            adjusted
                        })
                    };
                    if let Some(budget) = budget_opt {
                        if budget == 0 {
                            disabled_via_zero_budget = true;
                        }
                        thinking_config
                            .insert("thinkingBudget".to_string(), serde_json::json!(budget));
                    }
                }
                if !disabled_via_zero_budget {
                    thinking_config.insert("includeThoughts".to_string(), serde_json::json!(true));
                }
                gen_config.insert(
                    "thinkingConfig".to_string(),
                    serde_json::Value::Object(thinking_config),
                );
            }
        }
    }

    if !gen_config.is_empty() {
        req_map.insert(
            "generationConfig".to_string(),
            serde_json::Value::Object(gen_config),
        );
    }

    serde_json::Value::Object(req_map)
}

/// Streaming state machine processing Google Generative AI SSE chunks.
pub struct GoogleStreamState {
    model: Model,
    output: AssistantMessage,
    started: bool,
    done: bool,
    pub received_terminal: bool,
    active_thinking_index: Option<usize>,
    active_text_index: Option<usize>,
    tool_call_counter: usize,
    raw_prompt_tokens: Option<u64>,
    last_candidates_tokens: u64,
    last_thoughts_tokens: u64,
    secrets: Vec<String>,
}

impl GoogleStreamState {
    /// Creates a new Google stream state.
    pub fn new(model: &Model) -> Self {
        Self {
            model: model.clone(),
            output: AssistantMessage::empty_for_model(model),
            started: false,
            done: false,
            received_terminal: false,
            active_thinking_index: None,
            active_text_index: None,
            tool_call_counter: 0,
            raw_prompt_tokens: None,
            last_candidates_tokens: 0,
            last_thoughts_tokens: 0,
            secrets: Vec::new(),
        }
    }

    /// Configures active request secrets to redact from any error messages.
    pub fn set_secrets(&mut self, secrets: Vec<String>) {
        self.secrets = secrets;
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

    /// Processes a raw SSE data payload string and sends produced events.
    pub fn process_chunk(&mut self, data: &str, sender: &AssistantEventSender) {
        let mut batch = Vec::new();
        self.process_chunk_into(data, &mut batch);
        for ev in batch {
            sender.push(ev);
        }
    }

    /// Processes a raw SSE data payload string, appending produced events to `events`.
    pub fn process_chunk_into(&mut self, data: &str, events: &mut Vec<AssistantMessageEvent>) {
        if self.done {
            return;
        }
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed == "[DONE]" {
            self.received_terminal = true;
            self.finish_into(events);
            return;
        }

        let json = match serde_json::from_str::<serde_json::Value>(trimmed) {
            Ok(v) => v,
            Err(e) => {
                self.received_terminal = true;
                self.mark_error(format!("Malformed Google SSE JSON payload: {e}"));
                self.finish_into(events);
                return;
            }
        };

        if let Some(err_val) = json.get("error").filter(|v| !v.is_null()) {
            self.received_terminal = true;
            let msg = err_val
                .get("message")
                .and_then(|m| m.as_str())
                .or_else(|| err_val.as_str())
                .unwrap_or("Google API error");
            self.mark_error(msg);
            self.finish_into(events);
            return;
        }

        if self.output.response_id.is_none() {
            if let Some(id) = json.get("responseId").and_then(|v| v.as_str()) {
                self.output.response_id = Some(id.to_string());
            }
        }

        if !self.started {
            self.started = true;
            events.push(AssistantMessageEvent::Start {
                partial: self.output.clone(),
            });
        }

        if let Some(usage) = json.get("usageMetadata").filter(|u| u.is_object()) {
            let prompt_opt = usage.get("promptTokenCount").and_then(|v| v.as_u64());
            let candidates_opt = usage.get("candidatesTokenCount").and_then(|v| v.as_u64());
            let thoughts_opt = usage.get("thoughtsTokenCount").and_then(|v| v.as_u64());
            let cached_opt = usage.get("cachedContentTokenCount").and_then(|v| v.as_u64());
            let total_opt = usage.get("totalTokenCount").and_then(|v| v.as_u64());

            if let Some(cached) = cached_opt {
                self.output.usage.cache_read = cached;
            }
            if let Some(prompt) = prompt_opt {
                self.raw_prompt_tokens = Some(prompt);
            }
            if let Some(raw_prompt) = self.raw_prompt_tokens {
                self.output.usage.input = raw_prompt.saturating_sub(self.output.usage.cache_read);
            }
            if let Some(candidates) = candidates_opt {
                self.last_candidates_tokens = candidates;
            }
            if let Some(thoughts) = thoughts_opt {
                self.last_thoughts_tokens = thoughts;
            }
            if candidates_opt.is_some() || thoughts_opt.is_some() {
                self.output.usage.output = self
                    .last_candidates_tokens
                    .saturating_add(self.last_thoughts_tokens);
            }
            self.output.usage.cache_write = 0;
            if let Some(total) = total_opt.filter(|&t| t > 0) {
                self.output.usage.total_tokens = total;
            } else if prompt_opt.is_some()
                || candidates_opt.is_some()
                || thoughts_opt.is_some()
                || cached_opt.is_some()
            {
                self.output.usage.total_tokens = self
                    .output
                    .usage
                    .input
                    .saturating_add(self.output.usage.output)
                    .saturating_add(self.output.usage.cache_read);
            }
            self.output.usage.calculate_cost(&self.model.cost);
        }

        if let Some(block_reason) = json
            .get("promptFeedback")
            .and_then(|pf| pf.get("blockReason"))
            .and_then(|r| r.as_str())
            .filter(|s| !s.is_empty())
        {
            self.received_terminal = true;
            let msg = json
                .get("promptFeedback")
                .and_then(|pf| pf.get("blockReasonMessage"))
                .and_then(|m| m.as_str())
                .filter(|s| !s.is_empty())
                .map(|detail| format!("Prompt blocked ({block_reason}): {detail}"))
                .unwrap_or_else(|| format!("Prompt blocked: {block_reason}"));
            crate::stream::mark_stream_status(
                &mut self.output,
                &self.secrets,
                StopReason::Refusal,
                &msg,
            );
            self.finish_into(events);
            return;
        }

        if let Some(candidate) = json.get("candidates").and_then(|c| c.get(0)) {
            if let Some(finish_reason) = candidate.get("finishReason").and_then(|r| r.as_str()) {
                if !finish_reason.is_empty() && finish_reason != "FINISH_REASON_UNSPECIFIED" {
                    self.received_terminal = true;
                    if !self.output.stop_reason.is_terminal_failure() {
                        self.output.stop_reason = match finish_reason {
                            "STOP" => StopReason::Stop,
                            "MAX_TOKENS" => StopReason::Length,
                            "SAFETY"
                            | "BLOCKLIST"
                            | "PROHIBITED_CONTENT"
                            | "SPII"
                            | "IMAGE_SAFETY"
                            | "IMAGE_PROHIBITED_CONTENT" => {
                                let detail = candidate
                                    .get("finishMessage")
                                    .and_then(|m| m.as_str())
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty());
                                self.output.error_message = Some(match detail {
                                    Some(msg) => format!("Provider finishReason: {finish_reason} ({msg})"),
                                    None => format!("Provider finishReason: {finish_reason}"),
                                });
                                StopReason::Refusal
                            }
                            "RECITATION"
                            | "LANGUAGE"
                            | "MALFORMED_FUNCTION_CALL"
                            | "UNEXPECTED_TOOL_CALL"
                            | "TOO_MANY_TOOL_CALLS"
                            | "MISSING_THOUGHT_SIGNATURE"
                            | "MALFORMED_RESPONSE" => {
                                let detail = candidate
                                    .get("finishMessage")
                                    .and_then(|m| m.as_str())
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty());
                                self.output.error_message = Some(match detail {
                                    Some(msg) => format!("Provider finishReason: {finish_reason} ({msg})"),
                                    None => format!("Provider finishReason: {finish_reason}"),
                                });
                                StopReason::Error
                            }
                            _ => StopReason::Stop,
                        };
                    }
                }
            }

            if let Some(parts) = candidate
                .get("content")
                .and_then(|c| c.get("parts"))
                .and_then(|p| p.as_array())
            {
                for part in parts {
                    let is_thought = part
                        .get("thought")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let thought_sig = part
                        .get("thoughtSignature")
                        .and_then(|s| s.as_str())
                        .map(|s| s.to_string());

                    if is_thought {
                        if let Some(text_idx) = self.active_text_index.take() {
                            let text_content = if let Some(AssistantContentBlock::Text(tc)) =
                                self.output.content.get(text_idx)
                            {
                                tc.text.clone()
                            } else {
                                String::new()
                            };
                            events.push(AssistantMessageEvent::TextEnd {
                                content_index: text_idx,
                                content: text_content,
                                partial: self.output.clone(),
                            });
                        }

                        let content_index = match self.active_thinking_index {
                            Some(idx) => idx,
                            None => {
                                self.output
                                    .content
                                    .push(AssistantContentBlock::Thinking(ThinkingContent {
                                        thinking: String::new(),
                                        thinking_signature: thought_sig.clone(),
                                        redacted: None,
                                    }));
                                let idx = self.output.content.len() - 1;
                                self.active_thinking_index = Some(idx);
                                events.push(AssistantMessageEvent::ThinkingStart {
                                    content_index: idx,
                                    partial: self.output.clone(),
                                });
                                idx
                            }
                        };

                        if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                            if !text.is_empty() {
                                if let Some(AssistantContentBlock::Thinking(tc)) =
                                    self.output.content.get_mut(content_index)
                                {
                                    tc.thinking.push_str(text);
                                }
                                events.push(AssistantMessageEvent::ThinkingDelta {
                                    content_index,
                                    delta: text.to_string(),
                                    partial: self.output.metadata_clone(),
                                });
                            }
                        }
                        // Gemini can send the signature in a trailing part whose
                        // text is empty; never drop it just because text is empty.
                        if let Some(sig) = thought_sig {
                            if let Some(AssistantContentBlock::Thinking(tc)) =
                                self.output.content.get_mut(content_index)
                            {
                                tc.thinking_signature = Some(sig);
                            }
                        }
                    } else if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                        if let Some(thinking_idx) = self.active_thinking_index.take() {
                            let thinking_content = if let Some(AssistantContentBlock::Thinking(tc)) =
                                self.output.content.get(thinking_idx)
                            {
                                tc.thinking.clone()
                            } else {
                                String::new()
                            };
                            events.push(AssistantMessageEvent::ThinkingEnd {
                                content_index: thinking_idx,
                                content: thinking_content,
                                partial: self.output.clone(),
                            });
                        }

                        let content_index = match self.active_text_index {
                            Some(idx) => idx,
                            None => {
                                self.output
                                    .content
                                    .push(AssistantContentBlock::Text(TextContent {
                                        text: String::new(),
                                        text_signature: thought_sig.clone(),
                                    }));
                                let idx = self.output.content.len() - 1;
                                self.active_text_index = Some(idx);
                                events.push(AssistantMessageEvent::TextStart {
                                    content_index: idx,
                                    partial: self.output.clone(),
                                });
                                idx
                            }
                        };

                        if !text.is_empty() {
                            if let Some(AssistantContentBlock::Text(tc)) =
                                self.output.content.get_mut(content_index)
                            {
                                tc.text.push_str(text);
                            }
                            events.push(AssistantMessageEvent::TextDelta {
                                content_index,
                                delta: text.to_string(),
                                partial: self.output.metadata_clone(),
                            });
                        }
                        if let Some(sig) = thought_sig {
                            if let Some(AssistantContentBlock::Text(tc)) =
                                self.output.content.get_mut(content_index)
                            {
                                tc.text_signature = Some(sig);
                            }
                        }
                    } else if let Some(fc) = part.get("functionCall") {
                        if let Some(thinking_idx) = self.active_thinking_index.take() {
                            let thinking_content = if let Some(AssistantContentBlock::Thinking(tc)) =
                                self.output.content.get(thinking_idx)
                            {
                                tc.thinking.clone()
                            } else {
                                String::new()
                            };
                            events.push(AssistantMessageEvent::ThinkingEnd {
                                content_index: thinking_idx,
                                content: thinking_content,
                                partial: self.output.clone(),
                            });
                        }
                        if let Some(text_idx) = self.active_text_index.take() {
                            let text_content = if let Some(AssistantContentBlock::Text(tc)) =
                                self.output.content.get(text_idx)
                            {
                                tc.text.clone()
                            } else {
                                String::new()
                            };
                            events.push(AssistantMessageEvent::TextEnd {
                                content_index: text_idx,
                                content: text_content,
                                partial: self.output.clone(),
                            });
                        }

                        let name = fc
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let args = fc
                            .get("args")
                            .and_then(|v| v.as_object())
                            .cloned()
                            .unwrap_or_default();
                        let id = if let Some(id_str) = fc.get("id").and_then(|v| v.as_str()) {
                            if !id_str.is_empty() {
                                id_str.to_string()
                            } else {
                                self.tool_call_counter += 1;
                                crate::transform_messages::sanitize_and_cap_tool_call_id(
                                    &format!("{name}_{}_{}", now_ms(), self.tool_call_counter),
                                    64,
                                )
                            }
                        } else {
                            self.tool_call_counter += 1;
                            crate::transform_messages::sanitize_and_cap_tool_call_id(
                                &format!("{name}_{}_{}", now_ms(), self.tool_call_counter),
                                64,
                            )
                        };

                        let tool_call = ToolCall {
                            id,
                            name,
                            arguments: args,
                            arguments_error: None,
                            thought_signature: thought_sig,
                        };

                        self.output
                            .content
                            .push(AssistantContentBlock::ToolCall(tool_call.clone()));
                        let content_index = self.output.content.len() - 1;

                        events.push(AssistantMessageEvent::ToolCallStart {
                            content_index,
                            partial: self.output.clone(),
                        });
                        events.push(AssistantMessageEvent::ToolCallDelta {
                            content_index,
                            delta: serde_json::to_string(&tool_call.arguments)
                                .unwrap_or_else(|_| "{}".to_string()),
                            partial: self.output.metadata_clone(),
                        });
                        events.push(AssistantMessageEvent::ToolCallEnd {
                            content_index,
                            tool_call,
                            partial: self.output.clone(),
                        });
                    } else if let Some(sig) = thought_sig {
                        // Gemini can emit a trailing part containing only thoughtSignature.
                        if let Some(idx) = self.active_thinking_index {
                            if let Some(AssistantContentBlock::Thinking(tc)) =
                                self.output.content.get_mut(idx)
                            {
                                tc.thinking_signature = Some(sig);
                            }
                        } else if let Some(idx) = self.active_text_index {
                            if let Some(AssistantContentBlock::Text(tc)) =
                                self.output.content.get_mut(idx)
                            {
                                tc.text_signature = Some(sig);
                            }
                        } else if let Some(last) = self.output.content.last_mut() {
                            match last {
                                AssistantContentBlock::Thinking(tc) => {
                                    tc.thinking_signature = Some(sig);
                                }
                                AssistantContentBlock::Text(tc) => {
                                    tc.text_signature = Some(sig);
                                }
                                AssistantContentBlock::ToolCall(tc) => {
                                    tc.thought_signature = Some(sig);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Closes any remaining active blocks and emits the terminal completion event if needed.
    pub fn finish(&mut self, sender: &AssistantEventSender) -> AssistantMessage {
        let mut batch = Vec::new();
        let out = self.finish_into(&mut batch);
        for ev in batch {
            sender.push(ev);
        }
        out
    }

    /// Closes any remaining active blocks and appends the terminal completion event to `events`.
    pub fn finish_into(&mut self, events: &mut Vec<AssistantMessageEvent>) -> AssistantMessage {
        if let Some(thinking_idx) = self.active_thinking_index.take() {
            let content = if let Some(AssistantContentBlock::Thinking(tc)) =
                self.output.content.get(thinking_idx)
            {
                tc.thinking.clone()
            } else {
                String::new()
            };
            events.push(AssistantMessageEvent::ThinkingEnd {
                content_index: thinking_idx,
                content,
                partial: self.output.clone(),
            });
        }

        if let Some(text_idx) = self.active_text_index.take() {
            let content = if let Some(AssistantContentBlock::Text(tc)) =
                self.output.content.get(text_idx)
            {
                tc.text.clone()
            } else {
                String::new()
            };
            events.push(AssistantMessageEvent::TextEnd {
                content_index: text_idx,
                content,
                partial: self.output.clone(),
            });
        }

        if self.output.stop_reason == StopReason::Stop
            && self
                .output
                .content
                .iter()
                .any(|b| matches!(b, AssistantContentBlock::ToolCall(_)))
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

/// Pure processor converting Google SSE events into an AssistantMessage.
#[cfg(test)]
fn process_google_sse_events(
    model: &Model,
    events: &[SseEvent],
    sender: &AssistantEventSender,
) -> AssistantMessage {
    let mut state = GoogleStreamState::new(model);
    for event in events {
        state.process_chunk(&event.data, sender);
    }
    state.finish(sender)
}

#[cfg(test)]
mod tests {
    use super::*;

    static GOOGLE_ENV_MUTEX: std::sync::LazyLock<std::sync::Mutex<()>> =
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

    fn test_gemini_model() -> Model {
        Model {
            id: "gemini-2.5-flash".to_string(),
            name: "Gemini 2.5 Flash".to_string(),
            api: "google-generative-ai".to_string(),
            provider: "google".to_string(),
            base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 0.15,
                output: 0.60,
                cache_read: 0.0375,
                cache_write: 0.0,
            },
            context_window: 1_000_000,
            max_tokens: 8192,
            headers: None,
            ..Default::default()
        }
    }

    #[test]
    fn test_build_google_request() {
        let model = test_gemini_model();
        let mut params = serde_json::Map::new();
        params.insert("type".to_string(), serde_json::json!("object"));

        let context = Context {
            system_prompt: Some("You are a helpful coding assistant.".to_string()),
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("What is the sum of 10 and 20?".to_string()),
                    timestamp: 1000,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContentBlock::Thinking(ThinkingContent {
                            thinking: "I need to add 10 and 20.".to_string(),
                            thinking_signature: Some("sig_think_123".to_string()),
                            redacted: None,
                        }),
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: "call_add1".to_string(),
                            name: "add".to_string(),
                            arguments: {
                                let mut m = serde_json::Map::new();
                                m.insert("a".to_string(), serde_json::json!(10));
                                m.insert("b".to_string(), serde_json::json!(20));
                                m
                            },
                            arguments_error: None,
                            thought_signature: Some("sig_tool_123".to_string()),
                        }),
                    ],
                    api: "google-generative-ai".to_string(),
                    provider: "google".to_string(),
                    model: "gemini-2.5-flash".to_string(),
                    response_id: Some("resp-01".to_string()),
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: 1001,
                }),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: "call_add1".to_string(),
                    tool_name: "add".to_string(),
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: "30".to_string(),
                        text_signature: None,
                    })],
                    details: None,
                    is_error: false,
                    timestamp: 1002,
                    duration_ms: None,
                    usage: None,
                }),
            ],
            tools: Some(vec![ToolDefinition {
                name: "add".to_string(),
                description: "Adds numbers".to_string(),
                parameters: serde_json::Value::Object(params),
            }]),
        };

        let options = StreamOptions {
            api_key: Some("google-key-123".to_string()),
            temperature: Some(0.4),
            max_tokens: Some(4096),
            reasoning: Some(ThinkingLevel::High),
            session_id: None,
            headers: None,
            ..Default::default()
        };

        let req = build_google_request(&model, &context, &options);

        // System instruction
        assert_eq!(
            req["systemInstruction"]["parts"][0]["text"],
            "You are a helpful coding assistant."
        );

        // Contents
        let contents = req["contents"].as_array().expect("contents array");
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[0]["parts"][0]["text"], "What is the sum of 10 and 20?");

        assert_eq!(contents[1]["role"], "model");
        assert_eq!(contents[1]["parts"][0]["thought"], true);
        assert_eq!(contents[1]["parts"][0]["text"], "I need to add 10 and 20.");
        assert_eq!(contents[1]["parts"][0]["thoughtSignature"], "sig_think_123");
        assert_eq!(contents[1]["parts"][1]["functionCall"]["name"], "add");
        // Gemini 2.x does not accept an `id` on functionCall.
        assert!(contents[1]["parts"][1]["functionCall"]["id"].is_null());
        assert_eq!(contents[1]["parts"][1]["thoughtSignature"], "sig_tool_123");

        assert_eq!(contents[2]["role"], "user");
        assert_eq!(contents[2]["parts"][0]["functionResponse"]["name"], "add");
        assert_eq!(contents[2]["parts"][0]["functionResponse"]["response"]["result"], "30");

        // Tools
        let tools = req["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["functionDeclarations"][0]["name"], "add");

        // Generation config
        assert_eq!(req["generationConfig"]["temperature"], 0.4);
        assert_eq!(req["generationConfig"]["maxOutputTokens"], 4096);
        assert_eq!(req["generationConfig"]["thinkingConfig"]["includeThoughts"], true);
        assert_eq!(req["generationConfig"]["thinkingConfig"]["thinkingBudget"], 24576);
    }

    #[test]
    fn test_process_google_sse_events() {
        let model = test_gemini_model();
        let (sender, _stream) = create_event_stream();

        let chunks = vec![
            serde_json::json!({
                "responseId": "gemini-resp-99",
                "candidates": [{
                    "content": {
                        "parts": [{
                            "thought": true,
                            "text": "Thinking through ",
                            "thoughtSignature": "sig-alpha"
                        }]
                    }
                }]
            })
            .to_string(),
            serde_json::json!({
                "candidates": [{
                    "content": {
                        "parts": [{
                            "thought": true,
                            "text": "the calculation."
                        }]
                    }
                }]
            })
            .to_string(),
            serde_json::json!({
                "candidates": [{
                    "content": {
                        "parts": [{
                            "text": "The calculation is "
                        }]
                    }
                }]
            })
            .to_string(),
            serde_json::json!({
                "candidates": [{
                    "content": {
                        "parts": [{
                            "text": "complete."
                        }]
                    }
                }]
            })
            .to_string(),
            serde_json::json!({
                "candidates": [{
                    "content": {
                        "parts": [{
                            "functionCall": {
                                "id": "call_fn_1",
                                "name": "notify",
                                "args": { "msg": "done" }
                            },
                            "thoughtSignature": "sig-beta"
                        }]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {
                    "promptTokenCount": 50,
                    "candidatesTokenCount": 25,
                    "thoughtsTokenCount": 15,
                    "cachedContentTokenCount": 10,
                    "totalTokenCount": 90
                }
            })
            .to_string(),
        ];

        let sse_events: Vec<SseEvent> = chunks
            .into_iter()
            .map(|data| SseEvent {
                event: None,
                data,
            })
            .collect();

        let result = process_google_sse_events(&model, &sse_events, &sender);

        assert_eq!(result.response_id.as_deref(), Some("gemini-resp-99"));
        assert_eq!(result.stop_reason, StopReason::ToolUse);
        assert_eq!(result.usage.input, 40); // 50 - 10
        assert_eq!(result.usage.output, 40); // 25 + 15
        assert_eq!(result.usage.cache_read, 10);
        assert_eq!(result.usage.total_tokens, 90);
        assert_eq!(result.content.len(), 3);

        // Block 0: Thinking
        match &result.content[0] {
            AssistantContentBlock::Thinking(th) => {
                assert_eq!(th.thinking, "Thinking through the calculation.");
                assert_eq!(th.thinking_signature.as_deref(), Some("sig-alpha"));
            }
            _ => panic!("Expected Thinking block at index 0"),
        }

        // Block 1: Text
        match &result.content[1] {
            AssistantContentBlock::Text(tc) => {
                assert_eq!(tc.text, "The calculation is complete.");
            }
            _ => panic!("Expected Text block at index 1"),
        }

        // Block 2: ToolCall
        match &result.content[2] {
            AssistantContentBlock::ToolCall(tc) => {
                assert_eq!(tc.id, "call_fn_1");
                assert_eq!(tc.name, "notify");
                assert_eq!(tc.arguments["msg"], "done");
                assert_eq!(tc.thought_signature.as_deref(), Some("sig-beta"));
            }
            _ => panic!("Expected ToolCall block at index 2"),
        }
    }

    #[test]
    fn test_vertex_url_and_request() {
        let _lock = GOOGLE_ENV_MUTEX.lock().unwrap();
        let _g1 = EnvGuard::set("GOOGLE_CLOUD_PROJECT", Some("test-project"));

        let model = Model {
            id: "gemini-2.5-flash".to_string(),
            name: "Gemini 2.5 Flash (Vertex)".to_string(),
            api: "google-vertex".to_string(),
            provider: "google-vertex".to_string(),
            base_url: "".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 1_000_000,
            max_tokens: 8192,
            headers: None,
            ..Default::default()
        };

        let endpoint = resolve_google_endpoint(&model);
        assert!(endpoint.contains("-aiplatform.googleapis.com/v1/projects/"));
        assert!(endpoint.contains("/publishers/google/models/gemini-2.5-flash:streamGenerateContent?alt=sse"));

        let context = Context {
            system_prompt: Some("Vertex system prompt".to_string()),
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("Hello Vertex".to_string()),
                timestamp: 10,
            })],
            tools: None,
        };
        let options = StreamOptions {
            api_key: Some("vertex-oauth-bearer-token".to_string()),
            temperature: Some(0.5),
            max_tokens: Some(2048),
            reasoning: None,
            session_id: None,
            headers: None,
            ..Default::default()
        };

        let req = build_google_request(&model, &context, &options);
        assert_eq!(req["systemInstruction"]["parts"][0]["text"], "Vertex system prompt");
        assert_eq!(req["contents"][0]["role"], "user");
        assert_eq!(req["contents"][0]["parts"][0]["text"], "Hello Vertex");
    }

    #[test]
    fn build_request_normalizes_ids_for_gemini_3_and_drops_foreign_thinking() {
        let model = Model {
            id: "gemini-3-pro".to_string(),
            name: "Gemini 3 Pro".to_string(),
            api: "google-generative-ai".to_string(),
            provider: "google".to_string(),
            base_url: "".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 1_000_000,
            max_tokens: 8192,
            headers: None,
            ..Default::default()
        };

        let context = Context {
            system_prompt: None,
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Calculate something".to_string()),
                    timestamp: 100,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContentBlock::Thinking(crate::types::ThinkingContent {
                            thinking: "Foreign reasoning that must be dropped".to_string(),
                            thinking_signature: Some("foreign_sig".to_string()),
                            redacted: None,
                        }),
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: "call_abc123|item_xyz789".to_string(),
                            name: "calculator".to_string(),
                            arguments: serde_json::Map::new(),
                            arguments_error: None,
                            thought_signature: Some("foreign_tool_sig".to_string()),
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
                    tool_call_id: "call_abc123|item_xyz789".to_string(),
                    tool_name: "calculator".to_string(),
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: "42".to_string(),
                        text_signature: None,
                    })],
                    details: None,
                    is_error: false,
                    timestamp: 300,
                    duration_ms: None,
                    usage: None,
                }),
            ],
            tools: None,
        };

        let req = build_google_request(&model, &context, &StreamOptions::default());
        let contents = req["contents"].as_array().expect("contents array");
        assert_eq!(contents.len(), 3);

        let model_msg = &contents[1];
        assert_eq!(model_msg["role"], "model");
        let parts = model_msg["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 1, "Foreign thinking block must be dropped");
        let fc = &parts[0]["functionCall"];
        assert_eq!(fc["name"], "calculator");
        assert_eq!(fc["id"], "call_abc123_item_xyz789");
        assert_eq!(
            parts[0].get("thoughtSignature").and_then(|v| v.as_str()),
            Some("skip_thought_signature_validator"),
            "Gemini 3+ must replace missing/foreign thought_signature with validator sentinel"
        );

        let user_msg = &contents[2];
        assert_eq!(user_msg["role"], "user");
        let fr = &user_msg["parts"][0]["functionResponse"];
        assert_eq!(fr["name"], "calculator");
        assert_eq!(fr["id"], "call_abc123_item_xyz789");
    }

    #[test]
    fn test_google_error_chunk() {
        let model = Model {
            id: "gemini-2.5-flash".to_string(),
            name: "Gemini 2.5 Flash".to_string(),
            api: "google-generative-ai".to_string(),
            provider: "google".to_string(),
            base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 1_000_000,
            max_tokens: 8192,
            headers: None,
            ..Default::default()
        };
        let (sender, _stream) = create_event_stream();
        let chunks = vec![
            serde_json::json!({
                "error": {
                    "code": 400,
                    "message": "User location is not supported for the API use.",
                    "status": "FAILED_PRECONDITION"
                }
            })
            .to_string(),
        ];
        let sse_events: Vec<SseEvent> = chunks
            .into_iter()
            .map(|data| SseEvent {
                event: None,
                data,
            })
            .collect();

        let result = process_google_sse_events(&model, &sse_events, &sender);
        assert_eq!(result.stop_reason, StopReason::Error);
        assert_eq!(
            result.error_message.as_deref(),
            Some("User location is not supported for the API use.")
        );
    }

    #[test]
    fn google_usage_saturates_overflowing_totals() {
        let model = test_gemini_model();
        let (sender, _stream) = create_event_stream();
        // totalTokenCount omitted so the fallback sum path is exercised too.
        let data = serde_json::json!({
            "candidates": [{ "content": { "parts": [{ "text": "done" }] }, "finishReason": "STOP" }],
            "usageMetadata": {
                "promptTokenCount": u64::MAX,
                "candidatesTokenCount": u64::MAX,
                "thoughtsTokenCount": u64::MAX,
                "cachedContentTokenCount": 0
            }
        })
        .to_string();
        let events = vec![SseEvent { event: None, data }];
        let result = process_google_sse_events(&model, &events, &sender);
        assert_eq!(result.usage.output, u64::MAX);
        assert_eq!(result.usage.total_tokens, u64::MAX);
    }

    #[test]
    fn google_null_error_prompt_feedback_block_and_multi_block_delta() {
        let model = test_gemini_model();

        // 1. "error": null and "usageMetadata": null must be ignored
        let mut state = GoogleStreamState::new(&model);
        let mut events = Vec::new();
        state.process_chunk_into(
            &serde_json::json!({
                "error": null,
                "usageMetadata": null,
                "candidates": [{
                    "content": { "parts": [{ "text": "Hello" }] }
                }]
            })
            .to_string(),
            &mut events,
        );
        state.process_chunk_into(
            &serde_json::json!({
                "candidates": [{
                    "content": {
                        "parts": [{
                            "functionCall": { "id": "fc_1", "name": "ping", "args": { "ok": true } }
                        }]
                    },
                    "finishReason": "STOP"
                }]
            })
            .to_string(),
            &mut events,
        );
        let delta = events
            .iter()
            .find_map(|ev| match ev {
                AssistantMessageEvent::ToolCallDelta {
                    content_index,
                    partial,
                    ..
                } => Some((*content_index, partial.clone())),
                _ => None,
            })
            .expect("ToolCallDelta emitted");
        assert_eq!(delta.0, 1);
        assert!(delta.1.content.is_empty());
        assert_eq!(state.output.content.len(), 2);

        let final_msg = state.finish_into(&mut events);
        assert_eq!(final_msg.stop_reason, StopReason::ToolUse);
        assert_eq!(final_msg.error_message, None);

        // 2. promptFeedback.blockReason sets StopReason::Refusal and received_terminal = true
        let mut blocked_state = GoogleStreamState::new(&model);
        let mut blocked_events = Vec::new();
        blocked_state.process_chunk_into(
            &serde_json::json!({
                "promptFeedback": {
                    "blockReason": "SAFETY",
                    "blockReasonMessage": "Blocked by safety policy"
                }
            })
            .to_string(),
            &mut blocked_events,
        );
        assert!(blocked_state.received_terminal);
        assert!(matches!(
            blocked_events.last(),
            Some(AssistantMessageEvent::Error {
                reason: StopReason::Refusal,
                error,
            }) if error.error_message.as_deref().unwrap_or("").contains("SAFETY")
        ));
    }

    #[test]
    fn google_endpoint_encodes_model_id_and_ensures_alt_sse() {
        let model = Model {
            id: "models/gemini 2.5".to_string(),
            api: "google-generative-ai".to_string(),
            base_url: "https://generativelanguage.googleapis.com/v1beta/models/custom:streamGenerateContent".to_string(),
            ..Default::default()
        };
        let url = try_resolve_google_endpoint(&model).expect("valid endpoint");
        assert_eq!(
            url,
            "https://generativelanguage.googleapis.com/v1beta/models/custom:streamGenerateContent?alt=sse"
        );

        let encoded_model = Model {
            id: "gemini/custom:v1".to_string(),
            api: "google-generative-ai".to_string(),
            base_url: String::new(),
            ..Default::default()
        };
        let encoded_url = try_resolve_google_endpoint(&encoded_model).expect("encoded endpoint");
        assert_eq!(
            encoded_url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini%2Fcustom%3Av1:streamGenerateContent?alt=sse"
        );

        assert!(validate_gcp_location("global").is_ok());
        assert!(validate_gcp_location("us-central1").is_ok());
        assert!(validate_gcp_location("../evil").is_err());
        assert!(validate_gcp_location("us.evil.com").is_err());
        assert!(validate_gcp_project("my-project:123").is_ok());
        assert!(validate_gcp_project("proj/../../x").is_err());
    }

    #[test]
    fn google_merges_consecutive_same_role_turns() {
        let model = test_gemini_model();
        let context = Context {
            system_prompt: None,
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("First".to_string()),
                    timestamp: 1,
                }),
                Message::User(UserMessage {
                    content: UserContent::Text("Second".to_string()),
                    timestamp: 2,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::Text(TextContent {
                        text: "Reply 1".to_string(),
                        text_signature: None,
                    })],
                    api: model.api.clone(),
                    provider: model.provider.clone(),
                    model: model.id.clone(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    timestamp: 3,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::Text(TextContent {
                        text: "Reply 2".to_string(),
                        text_signature: None,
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
        let req = build_google_request(&model, &context, &StreamOptions::default());
        let contents = req["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 2);
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[0]["parts"].as_array().unwrap().len(), 2);
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(contents[1]["parts"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn google_endpoint_preserves_query_params() {
        let model = Model {
            id: "gemini-2.5-flash".to_string(),
            api: "google-generative-ai".to_string(),
            base_url: "https://proxy.example.com/v1beta?api-version=2024".to_string(),
            ..Default::default()
        };
        assert_eq!(
            try_resolve_google_endpoint(&model).expect("proxy endpoint"),
            "https://proxy.example.com/v1beta/models/gemini-2.5-flash:streamGenerateContent?api-version=2024&alt=sse"
        );

        let vertex_model = Model {
            id: "gemini-2.5-flash".to_string(),
            api: "google-vertex".to_string(),
            base_url: "https://proxy.example.com/vertex/?api-version=2024".to_string(),
            ..Default::default()
        };
        assert_eq!(
            try_resolve_google_endpoint(&vertex_model).expect("vertex proxy endpoint"),
            "https://proxy.example.com/vertex/publishers/google/models/gemini-2.5-flash:streamGenerateContent?api-version=2024&alt=sse"
        );
    }

    #[test]
    fn google_ignores_chunks_after_terminal_error_and_preserves_stop_reason() {
        let model = test_gemini_model();
        let mut state = GoogleStreamState::new(&model);
        let mut events = Vec::new();

        state.process_chunk_into(
            &serde_json::json!({ "error": { "message": "Quota exceeded" } }).to_string(),
            &mut events,
        );
        let len_after_error = events.len();
        assert!(matches!(
            events.last(),
            Some(AssistantMessageEvent::Error {
                reason: StopReason::Error,
                ..
            })
        ));

        state.process_chunk_into(
            &serde_json::json!({
                "candidates": [{
                    "content": { "parts": [{ "text": "trailing" }] },
                    "finishReason": "STOP"
                }]
            })
            .to_string(),
            &mut events,
        );
        state.process_chunk_into("[DONE]", &mut events);

        assert_eq!(events.len(), len_after_error);
        assert_eq!(state.output.stop_reason, StopReason::Error);
        assert_eq!(state.output.error_message.as_deref(), Some("Quota exceeded"));

        // Even before `finish_into` sets `done = true`, a subsequent `finishReason` cannot overwrite `Error`.
        let mut safety_state = GoogleStreamState::new(&model);
        let mut safety_events = Vec::new();
        safety_state.process_chunk_into(
            &serde_json::json!({
                "candidates": [{ "finishReason": "SAFETY" }]
            })
            .to_string(),
            &mut safety_events,
        );
        safety_state.process_chunk_into(
            &serde_json::json!({
                "candidates": [{ "finishReason": "STOP" }]
            })
            .to_string(),
            &mut safety_events,
        );
        let final_msg = safety_state.finish_into(&mut safety_events);
        assert_eq!(final_msg.stop_reason, StopReason::Refusal);
    }

    #[test]
    fn google_thinking_off_omits_budget_zero_for_always_on_pro_models() {
        let opts_off = StreamOptions {
            reasoning: Some(ThinkingLevel::Off),
            ..Default::default()
        };

        for id in [
            "gemini-2.5-pro",
            "gemini-3-pro",
            "gemini-3.1-pro-preview",
            "gemini-3.5-pro",
            "gemini-3.8-flash",
            "gemini-4-carbon",
            "gemini-4-argon",
            "gemini-4-neon",
            "gemini-4-hydrogen",
            "gemini-4.0-pro",
            "gemini-4-pro-preview",
            "models/gemini-4.0-pro",
        ] {
            let mut pro = test_gemini_model();
            pro.id = id.to_string();
            pro.reasoning = true;
            let req = build_google_request(&pro, &Context::default(), &opts_off);
            assert!(
                req.get("generationConfig")
                    .and_then(|gc| gc.get("thinkingConfig"))
                    .is_none(),
                "{id} cannot disable thinking and must omit thinkingConfig on ThinkingLevel::Off: {req}"
            );
        }

        // Only Gemini 2.5 Flash / Flash-Lite disable thinking via thinkingBudget: 0.
        for flash_id in ["gemini-2.5-flash", "gemini-2.5-flash-lite"] {
            let mut flash = test_gemini_model();
            flash.id = flash_id.to_string();
            let req_flash = build_google_request(&flash, &Context::default(), &opts_off);
            assert_eq!(
                req_flash["generationConfig"]["thinkingConfig"]["thinkingBudget"],
                0,
                "{flash_id} must allow disabling thinking with thinkingBudget: 0"
            );
        }
    }

    #[test]
    fn google_vertex_requires_project_env_instead_of_defaulting_to_default() {
        let _lock = GOOGLE_ENV_MUTEX.lock().unwrap();
        let _g1 = EnvGuard::set("GOOGLE_CLOUD_PROJECT", None);
        let _g2 = EnvGuard::set("GCLOUD_PROJECT", None);

        let model = Model {
            id: "gemini-2.5-flash".to_string(),
            api: "google-vertex".to_string(),
            provider: "google-vertex".to_string(),
            base_url: String::new(),
            ..Default::default()
        };
        let err = try_resolve_google_endpoint(&model)
            .expect_err("missing GOOGLE_CLOUD_PROJECT/GCLOUD_PROJECT must fail instead of using 'default'");
        assert!(
            err.to_string().contains("GOOGLE_CLOUD_PROJECT"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn google_keeps_mid_conversation_system_out_of_system_instruction() {
        let model = test_gemini_model();
        let context = Context {
            system_prompt: Some("Top rules".to_string()),
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Hi".to_string()),
                    timestamp: 1,
                }),
                Message::System(SystemMessage {
                    content: "Mid-session update".to_string(),
                    timestamp: 2,
                }),
            ],
            tools: None,
        };
        let req = build_google_request(&model, &context, &StreamOptions::default());
        assert_eq!(req["systemInstruction"]["parts"][0]["text"], "Top rules");
        let contents = req["contents"].as_array().expect("contents");
        assert_eq!(contents.len(), 1);
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[0]["parts"][1]["text"], "Mid-session update");
    }

    #[test]
    fn google_keeps_system_after_assistant_and_tool_result_out_of_system_instruction() {
        let model = test_gemini_model();
        let context = Context {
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
                    api: model.api.clone(),
                    provider: model.provider.clone(),
                    model: model.id.clone(),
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
        let req = build_google_request(&model, &context, &StreamOptions::default());
        assert_eq!(req["systemInstruction"]["parts"].as_array().unwrap().len(), 1);
        assert_eq!(req["systemInstruction"]["parts"][0]["text"], "Top rules");
        assert!(
            req["contents"].to_string().contains("Mid-turn notice"),
            "{}",
            req["contents"]
        );
    }

    #[test]
    fn google_gemini_3_and_4_use_thinking_level_and_omit_deprecated_sampling() {
        let check_level = |id: &str, requested: Option<ThinkingLevel>, expected_level: &str| {
            let mut m = test_gemini_model();
            m.id = id.to_string();
            let opts = StreamOptions {
                temperature: Some(0.4),
                reasoning: requested,
                ..Default::default()
            };
            let req = build_google_request(&m, &Context::default(), &opts);
            let tc = &req["generationConfig"]["thinkingConfig"];
            assert_eq!(tc["includeThoughts"], true, "{id} ({requested:?}) includeThoughts: {req}");
            assert!(
                tc.get("thinkingBudget").is_none(),
                "{id} ({requested:?}) must not send thinkingBudget: {req}"
            );
            assert_eq!(
                tc["thinkingLevel"], expected_level,
                "{id} ({requested:?}) thinkingLevel: {req}"
            );
            req
        };

        for high_tier in ["gemini-4-neon", "gemini-4-hydrogen"] {
            let req_xhigh = check_level(high_tier, Some(ThinkingLevel::Xhigh), "XHIGH");
            assert!(
                req_xhigh["generationConfig"].get("temperature").is_none(),
                "{high_tier} must omit deprecated temperature: {req_xhigh}"
            );
            check_level(high_tier, Some(ThinkingLevel::Max), "XHIGH");
            check_level(high_tier, Some(ThinkingLevel::High), "HIGH");
            check_level(high_tier, Some(ThinkingLevel::Medium), "MEDIUM");
            check_level(high_tier, Some(ThinkingLevel::Low), "LOW");
            check_level(high_tier, Some(ThinkingLevel::Minimal), "LOW");
        }

        for med_tier in [
            "gemini-4-carbon",
            "gemini-4-argon",
            "gemini-3.8-flash",
            "gemini-3.1-pro-preview",
        ] {
            let req = check_level(med_tier, Some(ThinkingLevel::Xhigh), "HIGH");
            if med_tier != "gemini-3.1-pro-preview" {
                assert!(
                    req["generationConfig"].get("temperature").is_none(),
                    "{med_tier} must omit deprecated temperature: {req}"
                );
            } else {
                assert_eq!(req["generationConfig"]["temperature"], 0.4);
            }
            check_level(med_tier, Some(ThinkingLevel::Max), "HIGH");
            check_level(med_tier, Some(ThinkingLevel::Medium), "MEDIUM");
            check_level(med_tier, Some(ThinkingLevel::Minimal), "LOW");
        }

        check_level("gemini-3-pro", Some(ThinkingLevel::Low), "LOW");
        check_level("gemini-3-pro", Some(ThinkingLevel::Medium), "HIGH");
        check_level("gemini-3-pro", Some(ThinkingLevel::High), "HIGH");

        for minimal_capable in [
            "gemini-3.6-flash",
            "gemini-3.5-flash",
            "gemini-3.5-flash-lite",
            "gemini-3.1-flash-lite",
            "gemini-3-flash-preview",
        ] {
            let req_min = check_level(minimal_capable, Some(ThinkingLevel::Minimal), "MINIMAL");
            if matches!(minimal_capable, "gemini-3.6-flash" | "gemini-3.5-flash-lite") {
                assert!(
                    req_min["generationConfig"].get("temperature").is_none(),
                    "{minimal_capable} must omit deprecated temperature: {req_min}"
                );
            }
            check_level(minimal_capable, Some(ThinkingLevel::High), "HIGH");

            let mut m = test_gemini_model();
            m.id = minimal_capable.to_string();
            let req_off = build_google_request(
                &m,
                &Context::default(),
                &StreamOptions {
                    reasoning: Some(ThinkingLevel::Off),
                    ..Default::default()
                },
            );
            let tc = &req_off["generationConfig"]["thinkingConfig"];
            assert!(
                tc.get("thinkingBudget").is_none(),
                "{minimal_capable} Off must not send thinkingBudget: {req_off}"
            );
            assert_eq!(
                tc["thinkingLevel"], "MINIMAL",
                "{minimal_capable} Off maps to nearest-off MINIMAL: {req_off}"
            );
        }

        // Unspecified reasoning leaves model default dynamic level (omits explicit thinkingLevel).
        let mut neon = test_gemini_model();
        neon.id = "gemini-4-neon".to_string();
        let req_default = build_google_request(&neon, &Context::default(), &StreamOptions::default());
        assert_eq!(
            req_default["generationConfig"]["thinkingConfig"]["includeThoughts"],
            true
        );
        assert!(
            req_default["generationConfig"]["thinkingConfig"]
                .get("thinkingLevel")
                .is_none()
        );
        assert!(
            req_default["generationConfig"]["thinkingConfig"]
                .get("thinkingBudget")
                .is_none()
        );

        assert!(requires_tool_call_id("models/gemini-4-neon"));
        assert!(requires_tool_call_id("models/gemini-live-3-flash"));
        assert!(!requires_tool_call_id("models/gemini-2.5-pro"));
    }

    #[test]
    fn vertex_bare_base_url_thinking_budget_caps_and_done_terminal_work() {
        let _lock = GOOGLE_ENV_MUTEX.lock().unwrap();
        let _g1 = EnvGuard::set("GOOGLE_CLOUD_PROJECT", Some("test-project"));

        let vertex = Model {
            id: "gemini-2.5-flash".to_string(),
            api: "google-vertex".to_string(),
            provider: "google-vertex".to_string(),
            base_url: "https://europe-west4-aiplatform.googleapis.com/v1".to_string(),
            reasoning: true,
            ..Default::default()
        };
        let resolved = try_resolve_google_endpoint(&vertex).unwrap();
        assert_eq!(
            resolved,
            "https://europe-west4-aiplatform.googleapis.com/v1/projects/test-project/locations/europe-west4/publishers/google/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );

        let ctx = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };
        let flash_req = build_google_request(
            &vertex,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::High),
                ..Default::default()
            },
        );
        assert_eq!(
            flash_req["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            24_576
        );

        let mut pro = vertex.clone();
        pro.id = "gemini-2.5-pro".to_string();
        let pro_req = build_google_request(
            &pro,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::High),
                ..Default::default()
            },
        );
        assert_eq!(
            pro_req["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            32_768
        );

        let mut state = GoogleStreamState::new(&vertex);
        let mut events = Vec::new();
        state.process_chunk_into("[DONE]", &mut events);
        assert!(state.done, "[DONE] must finalize stream state immediately");
        assert!(events.iter().any(|e| matches!(e, AssistantMessageEvent::Done { .. })));
    }

    #[tokio::test]
    async fn vertex_api_key_vs_oauth_and_schema_ref_and_malformed_sse_guards() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned()).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: [DONE]\n\n")
                    .await;
            }
        });

        let mut vertex = Model {
            id: "gemini-2.5-flash".to_string(),
            name: "Gemini 2.5 Flash".to_string(),
            api: "google-vertex".to_string(),
            provider: "google-vertex".to_string(),
            base_url: format!("http://{addr}/v1/projects/p/locations/us-central1/publishers/google/models/gemini-2.5-flash:streamGenerateContent?alt=sse"),
            reasoning: true,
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
        let prov = GoogleProvider::new();
        let mut s1 = prov.stream(
            &vertex,
            &ctx,
            &StreamOptions {
                api_key: Some("AIzaTestVertexApiKey1234567890".to_string()),
                ..Default::default()
            },
            tokio_util::sync::CancellationToken::new(),
        );
        let _ = s1.collect_final_message().await;
        let req1 = rx.recv().await.unwrap().to_ascii_lowercase();
        assert!(req1.contains("x-goog-api-key: aizatestvertexapikey1234567890"), "{req1}");
        assert!(!req1.contains("authorization: bearer"), "{req1}");

        let mut s2 = prov.stream(
            &vertex,
            &ctx,
            &StreamOptions {
                api_key: Some("ya29.oauth-token".to_string()),
                ..Default::default()
            },
            tokio_util::sync::CancellationToken::new(),
        );
        let _ = s2.collect_final_message().await;
        let req2 = rx.recv().await.unwrap().to_ascii_lowercase();
        assert!(req2.contains("authorization: bearer ya29.oauth-token"), "{req2}");

        // Full JSON Schema preserved via parametersJsonSchema
        let schema = serde_json::json!({
            "type": "object",
            "$defs": { "Leaf": { "type": "string", "const": "x", "$id": "leaf" } },
            "properties": { "a": { "$ref": "#/$defs/Leaf" }, "b": { "type": "string" } },
            "additionalProperties": false
        });
        let req_schema = build_google_request(
            &vertex,
            &Context {
                system_prompt: None,
                messages: vec![Message::User(UserMessage {
                    content: UserContent::Text("hi".to_string()),
                    timestamp: 1,
                })],
                tools: Some(vec![ToolDefinition {
                    name: "t".to_string(),
                    description: "d".to_string(),
                    parameters: schema.clone(),
                }]),
            },
            &StreamOptions {
                tool_choice: Some(ToolChoice::Tool("t".to_string())),
                ..Default::default()
            },
        );
        let emitted_schema = &req_schema["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"];
        assert!(req_schema["tools"][0]["functionDeclarations"][0]
            .get("parameters")
            .is_none());
        assert_eq!(emitted_schema, &schema);
        assert_eq!(
            req_schema["toolConfig"]["functionCallingConfig"]["mode"],
            "ANY"
        );
        assert_eq!(
            req_schema["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"],
            serde_json::json!(["t"])
        );

        // Malformed SSE JSON surfaces error; flash-lite floors non-zero budget at 512; "." invalid project
        let mut state = GoogleStreamState::new(&vertex);
        let mut events = Vec::new();
        state.process_chunk_into("{not-json", &mut events);
        assert_eq!(state.output.stop_reason, StopReason::Error);

        assert!(validate_gcp_project(".").is_err());
        vertex.id = "gemini-2.5-flash-lite".to_string();
        let req_lite = build_google_request(
            &vertex,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Minimal),
                ..Default::default()
            },
        );
        assert_eq!(
            req_lite["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            512
        );
    }

    #[test]
    fn batch2_google_vertex_express_location_schema_tool_choice_and_stream() {
        let _lock = GOOGLE_ENV_MUTEX.lock().unwrap();
        let _g_proj = EnvGuard::set("GOOGLE_CLOUD_PROJECT", None);
        let _g_gcloud = EnvGuard::set("GCLOUD_PROJECT", None);
        let _g_loc = EnvGuard::set("GOOGLE_CLOUD_LOCATION", Some("europe-west4"));

        let mut vertex = Model {
            id: "gemini-2.5-flash".to_string(),
            name: "Gemini 2.5 Flash".to_string(),
            api: "google-vertex".to_string(),
            provider: "google-vertex".to_string(),
            reasoning: true,
            ..Default::default()
        };
        let express_url = try_resolve_google_endpoint_for_auth(&vertex, true).unwrap();
        assert_eq!(
            express_url,
            "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );

        let _g_proj2 = EnvGuard::set("GOOGLE_CLOUD_PROJECT", Some("my-proj"));
        vertex.base_url = "https://aiplatform.googleapis.com".to_string();
        let regional_url = try_resolve_google_endpoint(&vertex).unwrap();
        assert_eq!(
            regional_url,
            "https://europe-west4-aiplatform.googleapis.com/v1/projects/my-proj/locations/europe-west4/publishers/google/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );

        let _g_proj_none = EnvGuard::set("GOOGLE_CLOUD_PROJECT", None);
        vertex.base_url = "https://us-central1-aiplatform.googleapis.com".to_string();
        assert_eq!(
            try_resolve_google_endpoint_for_auth(&vertex, true).unwrap(),
            "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );

        let deep_schema = serde_json::json!({
            "type": "object",
            "$defs": { "Leaf": { "const": "fixed" }, "IntConst": { "const": 7 } },
            "properties": {
                "a": { "type": ["string", "null"] },
                "empty_obj": { "type": "object", "properties": {} },
                "nested": { "type": "object", "properties": { "x": { "$ref": "#/$defs/Leaf" }, "y": { "$ref": "#/$defs/IntConst" } } }
            },
            "additionalProperties": false
        });
        let req_req = build_google_request(
            &vertex,
            &Context {
                system_prompt: None,
                messages: vec![Message::User(UserMessage {
                    content: UserContent::Text("hi".to_string()),
                    timestamp: 1,
                })],
                tools: Some(vec![ToolDefinition {
                    name: "fn1".to_string(),
                    description: "d".to_string(),
                    parameters: deep_schema.clone(),
                }]),
            },
            &StreamOptions {
                tool_choice: Some(ToolChoice::Required),
                ..Default::default()
            },
        );
        assert_eq!(
            &req_req["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"],
            &deep_schema
        );
        assert_eq!(
            req_req["toolConfig"]["functionCallingConfig"]["mode"],
            "ANY"
        );
        assert!(req_req["toolConfig"]["functionCallingConfig"]
            .get("allowedFunctionNames")
            .is_none());

        let ctx = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            })],
            tools: Some(vec![ToolDefinition {
                name: "t".to_string(),
                description: "d".to_string(),
                parameters: deep_schema,
            }]),
        };
        let req = build_google_request(
            &vertex,
            &ctx,
            &StreamOptions {
                tool_choice: Some(ToolChoice::None),
                thinking_budget_tokens: Some(64_000),
                reasoning: Some(ThinkingLevel::High),
                ..Default::default()
            },
        );
        assert_eq!(req["toolConfig"]["functionCallingConfig"]["mode"], "NONE");
        assert_eq!(
            req["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            24_576
        );

        let mut pro = vertex.clone();
        pro.id = "gemini-2.5-pro".to_string();
        let req_pro = build_google_request(
            &pro,
            &ctx,
            &StreamOptions {
                thinking_budget_tokens: Some(0),
                reasoning: Some(ThinkingLevel::Low),
                ..Default::default()
            },
        );
        assert_eq!(
            req_pro["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            128
        );

        let mut st = GoogleStreamState::new(&vertex);
        let mut ev = Vec::new();
        st.process_chunk_into(
            &serde_json::json!({
                "candidates": [{
                    "finishReason": "FINISH_REASON_UNSPECIFIED",
                    "content": { "parts": [{ "text": "hello" }, { "thoughtSignature": "tail_sig" }] }
                }]
            })
            .to_string(),
            &mut ev,
        );
        assert!(!st.received_terminal);
        match &st.output.content[0] {
            AssistantContentBlock::Text(t) => assert_eq!(t.text_signature.as_deref(), Some("tail_sig")),
            other => panic!("expected Text block, got {other:?}"),
        }

        // Duplicate suffix segments (/models and /publishers/google/models) are deduplicated
        let mut genai_models_base = test_gemini_model();
        genai_models_base.base_url = "https://generativelanguage.googleapis.com/v1beta/models".to_string();
        assert_eq!(
            try_resolve_google_endpoint(&genai_models_base).unwrap(),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
        let mut vertex_pub_base = vertex.clone();
        vertex_pub_base.base_url =
            "https://aiplatform.googleapis.com/v1/publishers/google/models".to_string();
        assert_eq!(
            try_resolve_google_endpoint(&vertex_pub_base).unwrap(),
            "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );

        // Partial usageMetadata preserves prior thoughtsTokenCount and recalculates input on late cache_read
        let mut st_u = GoogleStreamState::new(&vertex);
        let mut ev_u = Vec::new();
        st_u.process_chunk_into(
            &serde_json::json!({"usageMetadata":{"promptTokenCount":100,"thoughtsTokenCount":500}}).to_string(),
            &mut ev_u,
        );
        st_u.process_chunk_into(
            &serde_json::json!({"usageMetadata":{"candidatesTokenCount":120,"cachedContentTokenCount":40}}).to_string(),
            &mut ev_u,
        );
        assert_eq!(st_u.output.usage.input, 60);
        assert_eq!(st_u.output.usage.output, 620);
        assert_eq!(st_u.output.usage.cache_read, 40);

        // thinking_level_map remaps levels and null omits thinkingConfig
        let mut mapped_gemini = test_gemini_model();
        mapped_gemini.thinking_level_map = Some(std::collections::HashMap::from([
            ("minimal".to_string(), Some("low".to_string())),
            ("high".to_string(), None),
        ]));
        let ctx_map = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };
        let req_mapped = build_google_request(
            &mapped_gemini,
            &ctx_map,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Minimal),
                ..Default::default()
            },
        );
        assert_eq!(
            req_mapped["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            2048
        );
        let req_null = build_google_request(
            &mapped_gemini,
            &ctx_map,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::High),
                ..Default::default()
            },
        );
        assert!(req_null["generationConfig"].get("thinkingConfig").is_none());
    }
}
