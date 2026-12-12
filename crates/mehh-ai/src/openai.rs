//! OpenAI Chat Completions API client, request builder, and SSE event processing.

use std::collections::HashMap;
use futures::StreamExt;

use crate::http_safety::insert_custom_headers;
use crate::oauth::redact_error_body_with_limit;
use crate::retry::{
    default_http_client, retry_failure_event, send_with_retry_with_secrets, RetryPolicy,
    DEFAULT_STREAM_CHUNK_TIMEOUT,
};
use crate::sse::SseParser;
#[cfg(test)]
use crate::sse::SseEvent;
use crate::stream::{create_event_stream, AssistantEventSender, AssistantEventStream, LlmProvider};
use crate::streaming_json::ToolCallArgumentsStream;
use crate::types::*;

/// Provider for OpenAI Chat Completions API and compatible endpoints.
pub struct OpenAiCompletionsProvider {
    client: reqwest::Client,
}

impl Default for OpenAiCompletionsProvider {
    fn default() -> Self {
        Self::new(default_http_client())
    }
}

impl OpenAiCompletionsProvider {
    /// Creates a new OpenAI completions provider with the given HTTP client.
    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }
}

pub(crate) const COPILOT_INTEGRATION_ID: &str = "vscode-chat";
pub(crate) const COPILOT_EDITOR_VERSION: &str = "vscode/1.105.0";
pub(crate) const COPILOT_PLUGIN_VERSION: &str = "copilot-chat/0.35.0";
pub(crate) const COPILOT_USER_AGENT: &str = "GitHubCopilotChat/0.35.0";

pub(crate) fn insert_default_copilot_headers(
    header_map: &mut reqwest::header::HeaderMap,
    provider: &str,
) {
    if provider.eq_ignore_ascii_case("github-copilot") {
        header_map.insert(
            reqwest::header::HeaderName::from_static("copilot-integration-id"),
            reqwest::header::HeaderValue::from_static(COPILOT_INTEGRATION_ID),
        );
        header_map.insert(
            reqwest::header::HeaderName::from_static("editor-version"),
            reqwest::header::HeaderValue::from_static(COPILOT_EDITOR_VERSION),
        );
        header_map.insert(
            reqwest::header::HeaderName::from_static("editor-plugin-version"),
            reqwest::header::HeaderValue::from_static(COPILOT_PLUGIN_VERSION),
        );
        header_map.insert(
            reqwest::header::USER_AGENT,
            reqwest::header::HeaderValue::from_static(COPILOT_USER_AGENT),
        );
    }
}

pub(crate) const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

fn openai_chat_completions_url(base_url: &str) -> String {
    let path = crate::http_safety::normalized_endpoint_path(base_url, DEFAULT_OPENAI_BASE_URL);
    let extra: &[&str] = if path.ends_with("/chat/completions") {
        &[]
    } else {
        &["chat", "completions"]
    };
    crate::http_safety::append_endpoint_segments_preserving_query(
        base_url,
        DEFAULT_OPENAI_BASE_URL,
        extra,
    )
}

impl LlmProvider for OpenAiCompletionsProvider {
    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: &StreamOptions,
        cancel: tokio_util::sync::CancellationToken,
    ) -> AssistantEventStream {
        let (sender, stream) = create_event_stream();
        let client = self.client.clone();
        let model = model.clone();
        let options = options.clone();
        let body_res = serde_json::to_vec(&build_openai_request(&model, context, &options))
            .map_err(|e| format!("Failed to serialize request body: {e}"));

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
            let raw_url = openai_chat_completions_url(&model.base_url);
            let url = match crate::http_safety::validate_provider_url(&raw_url) {
                Ok(parsed) => parsed.to_string(),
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

            let api_key = crate::http_safety::non_empty_trimmed(options.api_key.as_deref());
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
            insert_affinity_headers(&mut header_map, &model, &options);
            if let Some(ref key) = api_key {
                match reqwest::header::HeaderValue::from_str(&format!("Bearer {key}")) {
                    Ok(val) => {
                        header_map.insert(reqwest::header::AUTHORIZATION, val);
                    }
                    Err(e) => {
                        let mut err_msg = AssistantMessage::empty_for_model(&model);
                        err_msg.stop_reason = StopReason::Error;
                        err_msg.error_message = Some(redact_error_body_with_limit(
                            &format!("Invalid authorization header: {e}"),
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
            insert_default_copilot_headers(&mut header_map, &model.provider);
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
            let mut state = OpenAiStreamState::new(&model);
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
                                for ev in &events {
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
                state.mark_error("Stream ended prematurely without completion marker");
            } else {
                for ev in &remaining {
                    state.process_chunk_into(&ev.data, &mut batch);
                }
                if !state.received_terminal {
                    state.mark_error("Stream ended prematurely without completion marker");
                }
            }
            state.finish_into(&mut batch);
            sender.send_batch(batch).await;
        });

        stream
    }
}

/// Builds the JSON request payload for OpenAI Chat Completions API.
fn sanitize_openai_id_chars(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn cap_openai_40(raw_for_hash: &str, sanitized: &str) -> String {
    if sanitized.len() <= 40 {
        return sanitized.to_string();
    }
    let hash = crate::transform_messages::short_hash(raw_for_hash);
    let hash_prefix = if hash.len() >= 8 { &hash[..8] } else { &hash };
    let max_prefix_len = (40usize.saturating_sub(hash_prefix.len() + 1)).max(1);
    let prefix = if sanitized.len() > max_prefix_len {
        &sanitized[..max_prefix_len]
    } else {
        sanitized
    };
    format!("{prefix}_{hash_prefix}")
}

fn normalize_openai_tool_call_id(id: &str, model: &Model) -> String {
    if let Some((raw_call_id, raw_item_id)) = id.split_once('|') {
        let call_id = sanitize_openai_id_chars(raw_call_id);
        let item_id = sanitize_openai_id_chars(raw_item_id);
        let combined_id = if !item_id.is_empty() {
            format!("{call_id}_{item_id}")
        } else {
            call_id.clone()
        };
        if combined_id.len() <= 40 {
            return combined_id;
        }
        return cap_openai_40(id, &call_id);
    }

    // Every provider routing through the OpenAI Completions schema enforces
    // the same 40-character id limit, not just `provider == "openai"`.
    let prov = model.provider.trim();
    let needs_trim = prov.eq_ignore_ascii_case("openai")
        || prov.eq_ignore_ascii_case("openai-codex")
        || prov.eq_ignore_ascii_case("openai-chatgpt")
        || prov.eq_ignore_ascii_case("opencode")
        || prov.eq_ignore_ascii_case("openrouter")
        || prov.eq_ignore_ascii_case("github-copilot")
        || crate::is_azure_openai_provider(prov);
    if needs_trim {
        let sanitized = sanitize_openai_id_chars(id);
        return cap_openai_40(id, &sanitized);
    }
    id.to_string()
}

fn expects_reasoning_content(model: &Model) -> bool {
    let provider = model.provider.trim();
    let id = model.id.trim().to_ascii_lowercase();
    let bare_id = id.rsplit('/').next().unwrap_or(&id);
    provider.eq_ignore_ascii_case("deepseek")
        || bare_id == "deepseek-reasoner"
        || bare_id.starts_with("deepseek-reasoner-")
        || bare_id.starts_with("deepseek-r1")
        || bare_id.starts_with("kimi-k2-thinking")
        || bare_id.starts_with("kimi-k2.5")
        || bare_id.starts_with("glm-4.5")
        || bare_id.starts_with("glm-5")
        || bare_id.starts_with("minimax-m2")
        || (model.reasoning && bare_id.starts_with("qwen3"))
}

fn supports_reasoning_effort(model: &Model) -> bool {
    let provider = model.provider.trim();
    let id = model.id.trim().to_ascii_lowercase();
    let bare_id = id.rsplit('/').next().unwrap_or(&id);
    provider.eq_ignore_ascii_case("openai")
        || provider.eq_ignore_ascii_case("openai-codex")
        || provider.eq_ignore_ascii_case("openai-chatgpt")
        || provider.eq_ignore_ascii_case("opencode")
        || crate::is_azure_openai_provider(provider)
        || provider.eq_ignore_ascii_case("github-copilot")
        || (provider.eq_ignore_ascii_case("xai") && bare_id.starts_with("grok-3-mini"))
        || (model.reasoning
            && matches!(
                provider.to_ascii_lowercase().as_str(),
                "groq" | "cerebras" | "together" | "fireworks"
            )
            && (bare_id.starts_with("gpt-oss-") || model.thinking_level_map.is_some()))
}

fn is_official_openai_provider(provider: &str) -> bool {
    let p = provider.trim();
    p.eq_ignore_ascii_case("openai")
        || p.eq_ignore_ascii_case("openai-responses")
        || p.eq_ignore_ascii_case("openai-codex")
        || p.eq_ignore_ascii_case("openai-chatgpt")
}

fn is_openai_24h_cache_model(model_id: &str) -> bool {
    let id = model_id.trim().to_ascii_lowercase();
    let bare = id.rsplit('/').next().unwrap_or(&id);
    bare == "gpt-4.1"
        || bare.starts_with("gpt-4.1-")
        || bare == "codex"
        || bare.starts_with("codex-")
        || crate::model_discovery::parse_openai_gpt_version(bare)
            .is_some_and(|(major, _)| major >= 5)
}

pub(crate) fn insert_affinity_headers(
    header_map: &mut reqwest::header::HeaderMap,
    model: &Model,
    options: &StreamOptions,
) {
    let raw_affinity = crate::http_safety::non_empty_trimmed(options.cache_affinity_id.as_deref())
        .or_else(|| crate::http_safety::non_empty_trimmed(options.session_id.as_deref()));
    let Some(affinity) = raw_affinity
        .as_deref()
        .map(derive_prompt_cache_key)
        .filter(|k| !k.is_empty())
    else {
        return;
    };
    let Ok(val) = reqwest::header::HeaderValue::from_str(&affinity) else {
        return;
    };
    let prov = model.provider.trim();
    if prov.eq_ignore_ascii_case("xai") {
        header_map.insert(reqwest::header::HeaderName::from_static("x-grok-conv-id"), val);
    } else if is_official_openai_provider(prov) || prov.eq_ignore_ascii_case("openrouter") {
        header_map.insert(
            reqwest::header::HeaderName::from_static("x-session-affinity"),
            val,
        );
    }
}

fn openrouter_anthropic_cache_control(
    model: &Model,
    options: &StreamOptions,
) -> Option<serde_json::Value> {
    if !(model.provider.trim().eq_ignore_ascii_case("openrouter")
        && model
            .id
            .trim()
            .to_ascii_lowercase()
            .starts_with("anthropic/"))
    {
        return None;
    }
    let retention = resolve_cache_retention(options.cache_retention);
    if retention == CacheRetention::None {
        return None;
    }
    let supports_long = model
        .compat
        .as_ref()
        .and_then(|c| c.supports_long_cache_retention)
        .unwrap_or_else(|| !model.id.to_ascii_lowercase().contains("claude-3"));
    if retention == CacheRetention::Long && supports_long {
        Some(serde_json::json!({ "type": "ephemeral", "ttl": "1h" }))
    } else {
        Some(serde_json::json!({ "type": "ephemeral" }))
    }
}

pub(crate) fn openai_reasoning_effort_str(
    model: &Model,
    level: ThinkingLevel,
) -> Option<&'static str> {
    let id = model.id.trim().to_ascii_lowercase();
    let bare = id.rsplit('/').next().unwrap_or(&id);
    let gpt_ver = crate::model_discovery::parse_openai_gpt_version(bare);
    let is_gpt51_plus =
        gpt_ver.is_some_and(|(maj, min)| (maj == 5 && min.is_some_and(|m| m >= 1)) || maj >= 6);
    let is_gpt52_plus =
        gpt_ver.is_some_and(|(maj, min)| (maj == 5 && min.is_some_and(|m| m >= 2)) || maj >= 6);
    let is_gpt6_plus = gpt_ver.is_some_and(|(maj, _)| maj >= 6);
    match level {
        ThinkingLevel::Off => {
            if is_gpt51_plus
                && !bare.contains("-astra")
                && !bare.contains("-codex")
                && !bare.ends_with("-pro")
                && !bare.contains("-pro-")
            {
                Some("none")
            } else {
                None
            }
        }
        ThinkingLevel::Minimal => {
            if matches!(gpt_ver, Some((5, None | Some(0)))) && !bare.contains("-codex") {
                Some("minimal")
            } else {
                Some("low")
            }
        }
        ThinkingLevel::Low => Some("low"),
        ThinkingLevel::Medium => Some("medium"),
        ThinkingLevel::High => Some("high"),
        ThinkingLevel::Xhigh => {
            if is_gpt52_plus {
                Some("xhigh")
            } else {
                Some("high")
            }
        }
        ThinkingLevel::Max => {
            if is_gpt6_plus {
                Some("max")
            } else if is_gpt52_plus {
                Some("xhigh")
            } else {
                Some("high")
            }
        }
    }
}

pub(crate) fn openai_reasoning_effort_value(
    model: &Model,
    level: ThinkingLevel,
) -> Option<String> {
    if let Some(map) = model.thinking_level_map.as_ref() {
        let key = match level {
            ThinkingLevel::Off => "off",
            ThinkingLevel::Minimal => "minimal",
            ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
            ThinkingLevel::Xhigh => "xhigh",
            ThinkingLevel::Max => "max",
        };
        if let Some(mapped) = map.get(key) {
            return mapped.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        }
    }
    let id_lower = model.id.trim().to_ascii_lowercase();
    let bare = id_lower.rsplit('/').next().unwrap_or(&id_lower);
    if model.provider.trim().eq_ignore_ascii_case("xai")
        && bare.starts_with("grok-3-mini")
        && level == ThinkingLevel::Medium
    {
        return Some("high".to_string());
    }
    openai_reasoning_effort_str(model, level).map(str::to_string)
}

/// Inserts host- and compat-gated `prompt_cache_key` / `prompt_cache_retention` parameters
/// into OpenAI Chat Completions and Responses API requests.
pub(crate) fn apply_openai_cache_params(
    req_map: &mut serde_json::Map<String, serde_json::Value>,
    model: &Model,
    options: &StreamOptions,
    default_base: &str,
) {
    let retention = resolve_cache_retention(options.cache_retention);
    if retention == CacheRetention::None {
        return;
    }

    let raw_base = model.base_url.trim();
    let effective_base = if raw_base.is_empty() {
        default_base
    } else {
        raw_base
    };
    let host = reqwest::Url::parse(effective_base)
        .ok()
        .and_then(|u| crate::http_safety::normalized_url_host(&u));
    let is_official_host = host.as_deref() == Some("api.openai.com")
        && (!raw_base.is_empty() || is_official_openai_provider(&model.provider));
    let is_chatgpt_oauth_host = matches!(
        host.as_deref(),
        Some("chatgpt.com") | Some("www.chatgpt.com")
    ) && (model.provider.trim().eq_ignore_ascii_case("openai-chatgpt")
        || model.provider.trim().eq_ignore_ascii_case("openai-codex"));
    let cache_key_allowed = model
        .compat
        .as_ref()
        .and_then(|c| c.supports_prompt_cache_key)
        .unwrap_or_else(|| {
            is_official_openai_provider(&model.provider)
                && (is_official_host || is_chatgpt_oauth_host)
        });

    if cache_key_allowed {
        if let Some(raw_session_id) =
            crate::http_safety::non_empty_trimmed(options.cache_affinity_id.as_deref())
                .or_else(|| crate::http_safety::non_empty_trimmed(options.session_id.as_deref()))
        {
            let cache_key = derive_prompt_cache_key(&raw_session_id);
            if !cache_key.is_empty() {
                req_map.insert(
                    "prompt_cache_key".to_string(),
                    serde_json::Value::String(cache_key),
                );
            }
        }
    }

    if retention == CacheRetention::Long {
        let supports_long = model
            .compat
            .as_ref()
            .and_then(|c| c.supports_long_cache_retention)
            .unwrap_or_else(|| {
                is_official_openai_provider(&model.provider)
                    && is_official_host
                    && is_openai_24h_cache_model(&model.id)
            });
        let host_allows_24h = !is_chatgpt_oauth_host
            && !crate::is_azure_openai_provider(&model.provider)
            && (is_official_host
                || model
                    .compat
                    .as_ref()
                    .and_then(|c| c.supports_prompt_cache_key)
                    == Some(true));
        if supports_long && host_allows_24h {
            req_map.insert(
                "prompt_cache_retention".to_string(),
                serde_json::Value::String("24h".to_string()),
            );
        }
    }
}

pub fn build_openai_request(
    model: &Model,
    context: &Context,
    options: &StreamOptions,
) -> serde_json::Value {
    use crate::transform_messages::transform_messages_cow;

    let transformed_messages = transform_messages_cow(
        &context.messages,
        model,
        Some(|id: &str, m: &Model, _a: &AssistantMessage| normalize_openai_tool_call_id(id, m)),
    );

    let normalized_id = model.id.trim().to_ascii_lowercase();
    let bare_id_lower = normalized_id.rsplit('/').next().unwrap_or(&normalized_id);
    let is_openrouter = model.provider.trim().eq_ignore_ascii_case("openrouter");
    let is_openrouter_anthropic = is_openrouter && normalized_id.starts_with("anthropic/");
    let is_openrouter_gemini3 = is_openrouter && normalized_id.starts_with("google/gemini-3");
    let is_reasoning = model.reasoning || crate::model_discovery::is_openai_o_series(bare_id_lower);
    let trimmed_base = model.base_url.trim();
    let openai_host_ok = trimmed_base.is_empty()
        || reqwest::Url::parse(trimmed_base)
            .ok()
            .and_then(|u| crate::http_safety::normalized_url_host(&u))
            .is_some_and(|h| {
                matches!(
                    h.as_str(),
                    "api.openai.com" | "chatgpt.com" | "www.chatgpt.com"
                )
            });
    let use_developer_role = is_reasoning
        && ((is_official_openai_provider(&model.provider) && openai_host_ok)
            || crate::azure_openai::is_azure_openai_provider(&model.provider));
    let sys_role = if use_developer_role {
        "developer"
    } else {
        "system"
    };

    let mut messages: Vec<serde_json::Value> = Vec::new();

    if let Some(sys_prompt) = &context.system_prompt {
        let sanitized = crate::unicode::sanitize_surrogates_cow(sys_prompt);
        if !sanitized.trim().is_empty() {
            messages.push(serde_json::json!({
                "role": sys_role,
                "content": sanitized,
            }));
        }
    }

    let mut pending_tool_images: Vec<serde_json::Value> = Vec::new();
    let last_user_idx = transformed_messages
        .iter()
        .rposition(|m| matches!(m, Message::User(_)));

    for (msg_idx, msg) in transformed_messages.iter().enumerate() {
        let in_active_turn = last_user_idx.is_none_or(|u| msg_idx > u);
        if !matches!(msg, Message::ToolResult(_)) && !pending_tool_images.is_empty() {
            messages.push(serde_json::json!({
                "role": "user",
                "content": std::mem::take(&mut pending_tool_images),
            }));
        }
        match msg {
            Message::System(sys) => {
                let sanitized = crate::unicode::sanitize_surrogates_cow(&sys.content);
                if !sanitized.trim().is_empty() {
                    messages.push(serde_json::json!({
                        "role": sys_role,
                        "content": sanitized,
                    }));
                }
            }
            Message::User(u) => match &u.content {
                UserContent::Text(text) => {
                    messages.push(serde_json::json!({
                        "role": "user",
                        "content": crate::unicode::sanitize_surrogates_cow(text),
                    }));
                }
                UserContent::Blocks(blocks) => {
                    let json_blocks: Vec<serde_json::Value> = blocks
                        .iter()
                        .map(|b| match b {
                            UserContentBlock::Text(tc) => {
                                serde_json::json!({
                                    "type": "text",
                                    "text": crate::unicode::sanitize_surrogates_cow(&tc.text),
                                })
                            }
                            UserContentBlock::Image(img) => {
                                serde_json::json!({
                                    "type": "image_url",
                                    "image_url": {
                                        "url": format!("data:{};base64,{}", img.mime_type, img.data),
                                    },
                                })
                            }
                        })
                        .collect();
                    if !json_blocks.is_empty() {
                        messages.push(serde_json::json!({
                            "role": "user",
                            "content": json_blocks,
                        }));
                    }
                }
            },
            Message::Assistant(a) => {
                let mut text_content = String::new();
                let mut has_text = false;
                let mut thinking_content = String::new();
                let mut has_thinking = false;
                let mut tool_calls = Vec::new();
                let mut openrouter_reasoning_details: Vec<serde_json::Value> = Vec::new();

                for block in &a.content {
                    match block {
                        AssistantContentBlock::Text(tc) => {
                            if has_text {
                                text_content.push('\n');
                            }
                            text_content.push_str(&crate::unicode::sanitize_surrogates_cow(&tc.text));
                            has_text = true;
                        }
                        AssistantContentBlock::Thinking(th) => {
                            if in_active_turn && expects_reasoning_content(model) && !th.thinking.is_empty() {
                                if has_thinking {
                                    thinking_content.push('\n');
                                }
                                thinking_content.push_str(&crate::unicode::sanitize_surrogates_cow(&th.thinking));
                                has_thinking = true;
                            }
                            if is_openrouter
                                && (in_active_turn
                                    || is_openrouter_anthropic
                                    || is_openrouter_gemini3)
                            {
                                if let Some(sig) = &th.thinking_signature {
                                    if let Ok(serde_json::Value::Array(arr)) =
                                        serde_json::from_str::<serde_json::Value>(sig)
                                    {
                                        openrouter_reasoning_details.extend(arr);
                                    }
                                }
                            }
                        }
                        AssistantContentBlock::ToolCall(tc) => {
                            tool_calls.push(serde_json::json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": serde_json::to_string(&tc.arguments)
                                        .unwrap_or_else(|_| "{}".to_string()),
                                },
                            }));
                        }
                    }
                }

                let mut msg_obj = serde_json::Map::new();
                msg_obj.insert("role".to_string(), serde_json::json!("assistant"));
                if has_text {
                    msg_obj.insert(
                        "content".to_string(),
                        serde_json::json!(text_content),
                    );
                } else if tool_calls.is_empty() {
                    msg_obj.insert("content".to_string(), serde_json::json!(""));
                } else {
                    msg_obj.insert("content".to_string(), serde_json::Value::Null);
                }

                if has_thinking && !(is_openrouter && !openrouter_reasoning_details.is_empty()) {
                    msg_obj.insert(
                        "reasoning_content".to_string(),
                        serde_json::json!(thinking_content),
                    );
                }
                if !openrouter_reasoning_details.is_empty() {
                    msg_obj.insert(
                        "reasoning_details".to_string(),
                        serde_json::Value::Array(openrouter_reasoning_details),
                    );
                }

                if !tool_calls.is_empty() {
                    msg_obj.insert(
                        "tool_calls".to_string(),
                        serde_json::Value::Array(tool_calls),
                    );
                }

                messages.push(serde_json::Value::Object(msg_obj));
            }
            Message::ToolResult(tr) => {
                let mut text_content = String::new();
                let mut has_image = false;
                for block in &tr.content {
                    match block {
                        ToolResultContentBlock::Text(tc) => {
                            if !text_content.is_empty() {
                                text_content.push('\n');
                            }
                            text_content.push_str(&crate::unicode::sanitize_surrogates_cow(&tc.text));
                        }
                        ToolResultContentBlock::Image(img) => {
                            has_image = true;
                            pending_tool_images.push(serde_json::json!({
                                "type": "image_url",
                                "image_url": {
                                    "url": format!("data:{};base64,{}", img.mime_type, img.data)
                                }
                            }));
                        }
                    }
                }
                let content = if text_content.trim().is_empty() && has_image {
                    if tr.is_error {
                        "Error: tool execution failed (image attached after the tool results)"
                            .to_string()
                    } else {
                        "(image attached after the tool results)".to_string()
                    }
                } else if tr.is_error {
                    if text_content.trim().is_empty() {
                        "Error: tool execution failed".to_string()
                    } else if text_content == "No result provided"
                        || text_content.starts_with("Error:")
                        || text_content.starts_with("[Error]")
                    {
                        text_content
                    } else {
                        format!("Error: {text_content}")
                    }
                } else {
                    text_content
                };
                messages.push(serde_json::json!({
                    "role": "tool",
                    "tool_call_id": tr.tool_call_id,
                    "content": content,
                }));
            }
        }
    }
    if !pending_tool_images.is_empty() {
        messages.push(serde_json::json!({
            "role": "user",
            "content": pending_tool_images,
        }));
    }

    let openrouter_cc = openrouter_anthropic_cache_control(model, options);
    if let Some(ref cc) = openrouter_cc {
        let attach_cc = |msg: &mut serde_json::Value, cc_val: &serde_json::Value| -> bool {
            let Some(content) = msg.get_mut("content") else {
                return false;
            };
            match content {
                serde_json::Value::String(s) if !s.trim().is_empty() => {
                    let text = std::mem::take(s);
                    *content = serde_json::json!([{
                        "type": "text",
                        "text": text,
                        "cache_control": cc_val.clone(),
                    }]);
                    true
                }
                serde_json::Value::Array(arr) => {
                    if let Some(last) = arr
                        .iter_mut()
                        .rev()
                        .filter_map(|b| b.as_object_mut())
                        .find(|obj| {
                            obj.get("type").and_then(|t| t.as_str()) == Some("text")
                                && obj
                                    .get("text")
                                    .and_then(|t| t.as_str())
                                    .is_some_and(|s| !s.trim().is_empty())
                        })
                    {
                        last.insert("cache_control".to_string(), cc_val.clone());
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            }
        };
        // Cache the first non-empty leading system message so post-compaction summaries never shift the static prefix breakpoint.
        let is_sys_like = |m: &serde_json::Value| {
            matches!(
                m.get("role").and_then(|r| r.as_str()),
                Some("system" | "developer")
            )
        };
        let leading_sys_cached = messages
            .iter_mut()
            .take_while(|m| is_sys_like(m))
            .any(|m| attach_cc(m, cc));
        if !leading_sys_cached {
            let _ = messages
                .iter_mut()
                .rev()
                .filter(|m| is_sys_like(m))
                .any(|m| attach_cc(m, cc));
        }
        let mut rolling_bps = 0usize;
        for msg in messages.iter_mut().rev() {
            if matches!(
                msg.get("role").and_then(|r| r.as_str()),
                Some("user" | "tool")
            ) && attach_cc(msg, cc)
            {
                rolling_bps += 1;
                if rolling_bps >= 2 {
                    break;
                }
            }
        }
    }

    let mut req_map = serde_json::Map::new();
    req_map.insert("model".to_string(), serde_json::json!(model.id));
    req_map.insert("messages".to_string(), serde_json::Value::Array(messages));
    req_map.insert("stream".to_string(), serde_json::json!(true));
    if model
        .compat
        .as_ref()
        .and_then(|c| c.include_usage)
        .unwrap_or(true)
    {
        req_map.insert(
            "stream_options".to_string(),
            serde_json::json!({ "include_usage": true }),
        );
    }

    if let Some(tools) = &context.tools {
        if !tools.is_empty() {
            let mut tool_vals: Vec<serde_json::Value> = tools
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        },
                    })
                })
                .collect();
            let supports_tool_cache = model
                .compat
                .as_ref()
                .and_then(|c| c.supports_cache_control_on_tools)
                .unwrap_or(true);
            if supports_tool_cache {
                if let Some(ref cc) = openrouter_cc {
                    if let Some(last_obj) = tool_vals.last_mut().and_then(|v| v.as_object_mut()) {
                        last_obj.insert("cache_control".to_string(), cc.clone());
                    }
                }
            }
            req_map.insert("tools".to_string(), serde_json::Value::Array(tool_vals));
            match options.tool_choice {
                Some(crate::types::ToolChoice::Auto) => {
                    req_map.insert("tool_choice".to_string(), serde_json::json!("auto"));
                }
                Some(crate::types::ToolChoice::None) => {
                    req_map.insert("tool_choice".to_string(), serde_json::json!("none"));
                }
                Some(crate::types::ToolChoice::Required) => {
                    req_map.insert("tool_choice".to_string(), serde_json::json!("required"));
                }
                Some(crate::types::ToolChoice::Tool(ref name)) => {
                    req_map.insert(
                        "tool_choice".to_string(),
                        serde_json::json!({
                            "type": "function",
                            "function": { "name": name },
                        }),
                    );
                }
                None => {}
            }
        }
    }

    let supports_temperature = model
        .compat
        .as_ref()
        .and_then(|c| c.supports_temperature)
        .unwrap_or(!is_reasoning);
    if supports_temperature {
        if let Some(temp) = options.temperature {
            req_map.insert("temperature".to_string(), serde_json::json!(temp));
        }
    }

    let prov_lower = model.provider.trim().to_ascii_lowercase();
    let is_gpt5_or_codex = bare_id_lower == "codex"
        || bare_id_lower.starts_with("codex-")
        || crate::model_discovery::parse_openai_gpt_version(bare_id_lower)
            .is_some_and(|(maj, _)| maj >= 5);
    let use_max_completion_tokens = matches!(
        prov_lower.as_str(),
        "openai" | "openai-codex" | "openai-chatgpt" | "github-copilot"
    ) || crate::azure_openai::is_azure_openai_provider(&prov_lower)
        || crate::model_discovery::is_openai_o_series(bare_id_lower);
    if let Some(max_tokens) = options.max_tokens {
        if use_max_completion_tokens && (is_reasoning || is_gpt5_or_codex) {
            req_map.insert(
                "max_completion_tokens".to_string(),
                serde_json::json!(max_tokens),
            );
        } else {
            req_map.insert("max_tokens".to_string(), serde_json::json!(max_tokens));
        }
    }

    if is_reasoning {
        if let Some(level) = &options.reasoning {
            if *level == ThinkingLevel::Off {
                if is_openrouter {
                    req_map.insert(
                        "reasoning".to_string(),
                        serde_json::json!({ "enabled": false }),
                    );
                } else if supports_reasoning_effort(model) {
                    if let Some(effort) = openai_reasoning_effort_value(model, ThinkingLevel::Off) {
                        req_map.insert("reasoning_effort".to_string(), serde_json::json!(effort));
                    }
                }
            } else if let Some(effort) = openai_reasoning_effort_value(model, *level) {
                if is_openrouter {
                    let or_effort = match effort.as_str() {
                        "max" => "high",
                        other => other,
                    };
                    req_map.insert(
                        "reasoning".to_string(),
                        serde_json::json!({ "effort": or_effort }),
                    );
                } else if supports_reasoning_effort(model) {
                    req_map.insert("reasoning_effort".to_string(), serde_json::json!(effort));
                }
            }
        }
    }

    apply_openai_cache_params(&mut req_map, model, options, DEFAULT_OPENAI_BASE_URL);

    serde_json::Value::Object(req_map)
}

/// Internal struct tracking a streaming tool call being assembled.
struct ActiveToolCall {
    content_index: usize,
    id: String,
    id_is_generated: bool,
    name: String,
    stream: ToolCallArgumentsStream,
}

fn merge_openrouter_reasoning_details(
    acc: &mut Vec<serde_json::Value>,
    incoming: &[serde_json::Value],
) {
    for item in incoming {
        let Some(inc_obj) = item.as_object() else {
            continue;
        };
        let inc_type = inc_obj.get("type").and_then(|v| v.as_str());
        let inc_idx = inc_obj.get("index").and_then(|v| v.as_u64());
        let inc_id = inc_obj
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());

        let existing_idx = acc.iter().position(|existing| {
            let Some(ex_obj) = existing.as_object() else {
                return false;
            };
            if let (Some(et), Some(it)) = (ex_obj.get("type").and_then(|v| v.as_str()), inc_type) {
                if et != it {
                    return false;
                }
            } else {
                return false;
            }
            if let (Some(ei), Some(ii)) = (ex_obj.get("index").and_then(|v| v.as_u64()), inc_idx) {
                return ei == ii;
            }
            if let (Some(eid), Some(iid)) = (
                ex_obj
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty()),
                inc_id,
            ) {
                return eid == iid;
            }
            inc_idx.is_none()
                && inc_id.is_none()
                && ex_obj.get("index").is_none()
                && ex_obj.get("id").is_none()
        });

        if let Some(pos) = existing_idx {
            if let Some(ex_obj) = acc[pos].as_object_mut() {
                for (k, v) in inc_obj {
                    if matches!(k.as_str(), "text" | "summary") {
                        if let Some(s) = v.as_str() {
                            if let Some(serde_json::Value::String(prev)) = ex_obj.get_mut(k) {
                                prev.push_str(s);
                            } else {
                                ex_obj.insert(k.clone(), v.clone());
                            }
                        }
                    } else if !v.is_null() {
                        ex_obj.insert(k.clone(), v.clone());
                    }
                }
            }
        } else {
            acc.push(item.clone());
        }
    }
}

/// Streaming state machine processing OpenAI SSE chunks.
pub struct OpenAiStreamState {
    model: Model,
    output: AssistantMessage,
    started: bool,
    done: bool,
    received_terminal: bool,
    active_thinking_index: Option<usize>,
    active_reasoning_details: Vec<serde_json::Value>,
    active_text_index: Option<usize>,
    tool_calls_by_index: HashMap<usize, ActiveToolCall>,
    raw_prompt_tokens: Option<u64>,
    secrets: Vec<String>,
}

impl OpenAiStreamState {
    /// Creates a new streaming state initialized for the model.
    pub fn new(model: &Model) -> Self {
        Self {
            model: model.clone(),
            output: AssistantMessage::empty_for_model(model),
            started: false,
            done: false,
            received_terminal: false,
            active_thinking_index: None,
            active_reasoning_details: Vec::new(),
            active_text_index: None,
            tool_calls_by_index: HashMap::new(),
            raw_prompt_tokens: None,
            secrets: Vec::new(),
        }
    }

    fn flush_active_thinking(&mut self, out: &mut Vec<AssistantMessageEvent>) {
        if let Some(thinking_idx) = self.active_thinking_index.take() {
            let pending_details = std::mem::take(&mut self.active_reasoning_details);
            let thinking_content = if let Some(AssistantContentBlock::Thinking(tc)) =
                self.output.content.get_mut(thinking_idx)
            {
                if !pending_details.is_empty() {
                    if let Ok(serialized) = serde_json::to_string(&pending_details) {
                        tc.thinking_signature = Some(serialized);
                    }
                }
                tc.thinking.clone()
            } else {
                String::new()
            };
            out.push(AssistantMessageEvent::ThinkingEnd {
                content_index: thinking_idx,
                content: thinking_content,
                partial: self.output.clone(),
            });
        }
    }

    fn flush_pending_reasoning_details(&mut self, out: &mut Vec<AssistantMessageEvent>) {
        if self.active_reasoning_details.is_empty() || self.active_thinking_index.is_some() {
            return;
        }
        if let Some(tc) = self
            .output
            .content
            .iter_mut()
            .rev()
            .find_map(|b| match b {
                AssistantContentBlock::Thinking(tc) => Some(tc),
                _ => None,
            })
        {
            let mut combined: Vec<serde_json::Value> = tc
                .thinking_signature
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            merge_openrouter_reasoning_details(&mut combined, &self.active_reasoning_details);
            if let Ok(serialized) = serde_json::to_string(&combined) {
                tc.thinking_signature = Some(serialized);
            }
            self.active_reasoning_details.clear();
            return;
        }
        let pending = std::mem::take(&mut self.active_reasoning_details);
        let serialized = serde_json::to_string(&pending).ok();
        self.output
            .content
            .push(AssistantContentBlock::Thinking(ThinkingContent {
                thinking: String::new(),
                thinking_signature: serialized,
                redacted: Some(true),
            }));
        let content_index = self.output.content.len() - 1;
        out.push(AssistantMessageEvent::ThinkingStart {
            content_index,
            partial: self.output.clone(),
        });
        out.push(AssistantMessageEvent::ThinkingEnd {
            content_index,
            content: String::new(),
            partial: self.output.clone(),
        });
    }

    /// Configures active request secrets to redact from any error messages.
    pub fn set_secrets(&mut self, secrets: Vec<String>) {
        self.secrets = secrets;
    }

    /// Marks the stream state as failed with an error message before finalizing.
    pub fn mark_error(&mut self, msg: impl Into<String>) {
        let raw = msg.into();
        crate::stream::mark_stream_status(
            &mut self.output,
            &self.secrets,
            StopReason::Error,
            &raw,
        );
    }

    /// Marks the stream state as aborted before finalizing.
    pub fn mark_aborted(&mut self, msg: impl Into<String>) {
        let raw = msg.into();
        crate::stream::mark_stream_status(
            &mut self.output,
            &self.secrets,
            StopReason::Aborted,
            &raw,
        );
    }

    /// Processes a raw SSE data payload string (e.g. JSON chunk or `[DONE]`).
    pub fn process_chunk(&mut self, data: &str, sender: &AssistantEventSender) {
        let mut out = Vec::new();
        self.process_chunk_into(data, &mut out);
        for ev in out {
            sender.push(ev);
        }
    }

    /// Processes a raw SSE data payload string and appends emitted events into `out`.
    pub fn process_chunk_into(&mut self, data: &str, out: &mut Vec<AssistantMessageEvent>) {
        if self.done {
            return;
        }
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed == "[DONE]" {
            self.received_terminal = true;
            self.finish_into(out);
            return;
        }

        let json = match serde_json::from_str::<serde_json::Value>(trimmed) {
            Ok(v) => v,
            Err(e) => {
                self.received_terminal = true;
                self.mark_error(format!("Malformed OpenAI SSE JSON payload: {e}"));
                self.finish_into(out);
                return;
            }
        };

        if let Some(err_obj) = json.get("error").filter(|v| !v.is_null()) {
            self.received_terminal = true;
            let msg = err_obj
                .get("message")
                .and_then(|m| m.as_str())
                .or_else(|| err_obj.as_str())
                .unwrap_or("OpenAI API error");
            self.mark_error(msg);
            self.finish_into(out);
            return;
        }

        if self.output.response_id.is_none() {
            if let Some(id) = json.get("id").and_then(|v| v.as_str()) {
                self.output.response_id = Some(id.to_string());
            }
        }

        if !self.started {
            self.started = true;
            out.push(AssistantMessageEvent::Start {
                partial: self.output.clone(),
            });
        }

        if let Some(usage) = json.get("usage").filter(|u| u.is_object()) {
            let maybe_cached = usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(|v| v.as_u64())
                .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(|v| v.as_u64()));
            let maybe_cache_write = usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cache_write_tokens"))
                .and_then(|v| v.as_u64());
            if let Some(cw) = maybe_cache_write {
                self.output.usage.cache_write = cw;
            }
            if let Some(cached) = maybe_cached {
                self.output.usage.cache_read = cached;
            }
            // OpenAI's prompt_tokens already includes cached_tokens (and cache_write_tokens on
            // OpenRouter). Bill the non-cached portion at the input rate to avoid double counting.
            if let Some(prompt) = usage.get("prompt_tokens").and_then(|v| v.as_u64()) {
                self.raw_prompt_tokens = Some(prompt);
            }
            if let Some(raw_prompt) = self.raw_prompt_tokens {
                let deducted = self
                    .output
                    .usage
                    .cache_read
                    .saturating_add(self.output.usage.cache_write);
                self.output.usage.input = raw_prompt.saturating_sub(deducted);
            }
            if let Some(comp) = usage.get("completion_tokens").and_then(|v| v.as_u64()) {
                self.output.usage.output = comp;
            }
            if let Some(total) = usage.get("total_tokens").and_then(|v| v.as_u64()) {
                self.output.usage.total_tokens = total;
            } else {
                self.output.usage.total_tokens = self
                    .output
                    .usage
                    .input
                    .saturating_add(self.output.usage.output)
                    .saturating_add(self.output.usage.cache_read)
                    .saturating_add(self.output.usage.cache_write);
            }
            self.output.usage.calculate_cost(&self.model.cost);
        }

        if let Some(choice) = json.get("choices").and_then(|c| c.get(0)) {
            if let Some(finish_reason_str) = choice
                .get("finish_reason")
                .and_then(|r| r.as_str())
                .filter(|s| !s.is_empty())
            {
                self.received_terminal = true;
                if !self.output.stop_reason.is_terminal_failure() {
                    self.output.stop_reason = match finish_reason_str {
                        "stop" | "end" => StopReason::Stop,
                        "length" => StopReason::Length,
                        "tool_calls" | "function_call" => StopReason::ToolUse,
                        "content_filter" => {
                            self.output.error_message =
                                Some("Provider finish_reason: content_filter".to_string());
                            StopReason::Refusal
                        }
                        _ => StopReason::Stop,
                    };
                }
            }

            if let Some(delta) = choice.get("delta") {
                // 1. Reasoning content (and OpenRouter `reasoning_details` array)
                let non_empty_str = |key: &str| {
                    delta
                        .get(key)
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                };
                let reasoning_opt = non_empty_str("reasoning_content")
                    .or_else(|| non_empty_str("reasoning"))
                    .or_else(|| non_empty_str("reasoning_text"));
                let details_arr = delta
                    .get("reasoning_details")
                    .and_then(|v| v.as_array())
                    .filter(|a| !a.is_empty());

                let extracted_details_text = if reasoning_opt.is_none() {
                    details_arr.map(|arr| {
                        arr.iter()
                            .filter_map(|item| {
                                item.get("text")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                    .or_else(|| {
                                        item.get("summary")
                                            .and_then(|v| v.as_str())
                                            .filter(|s| !s.is_empty())
                                    })
                            })
                            .collect::<String>()
                    })
                } else {
                    None
                };
                let effective_reasoning = reasoning_opt.or_else(|| {
                    extracted_details_text
                        .as_deref()
                        .filter(|s| !s.is_empty())
                });

                if let Some(arr) = details_arr {
                    merge_openrouter_reasoning_details(&mut self.active_reasoning_details, arr);
                }
                if let Some(reasoning) = effective_reasoning {
                    if let Some(text_idx) = self.active_text_index.take() {
                        let text_content = if let Some(AssistantContentBlock::Text(t)) =
                            self.output.content.get(text_idx)
                        {
                            t.text.clone()
                        } else {
                            String::new()
                        };
                        out.push(AssistantMessageEvent::TextEnd {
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
                                    thinking_signature: None,
                                    redacted: None,
                                }));
                            let idx = self.output.content.len() - 1;
                            self.active_thinking_index = Some(idx);
                            out.push(AssistantMessageEvent::ThinkingStart {
                                content_index: idx,
                                partial: self.output.clone(),
                            });
                            idx
                        }
                    };
                    if let Some(AssistantContentBlock::Thinking(tc)) =
                        self.output.content.get_mut(content_index)
                    {
                        tc.thinking.push_str(reasoning);
                    }
                    out.push(AssistantMessageEvent::ThinkingDelta {
                        content_index,
                        delta: reasoning.to_string(),
                        partial: self.output.metadata_clone(),
                    });
                } else if !self.active_reasoning_details.is_empty()
                    && self.active_thinking_index.is_none()
                {
                    if let Some(tc) = self
                        .output
                        .content
                        .iter_mut()
                        .rev()
                        .find_map(|b| match b {
                            AssistantContentBlock::Thinking(tc) => Some(tc),
                            _ => None,
                        })
                    {
                        let mut combined: Vec<serde_json::Value> = tc
                            .thinking_signature
                            .as_deref()
                            .and_then(|s| serde_json::from_str(s).ok())
                            .unwrap_or_default();
                        merge_openrouter_reasoning_details(
                            &mut combined,
                            &self.active_reasoning_details,
                        );
                        if let Ok(serialized) = serde_json::to_string(&combined) {
                            tc.thinking_signature = Some(serialized);
                        }
                        self.active_reasoning_details.clear();
                    }
                }

                // 2. Text content
                if let Some(content) = delta.get("content").and_then(|v| v.as_str()) {
                    if !content.is_empty() {
                        // Close any active thinking block before emitting text
                        self.flush_active_thinking(out);
                        self.flush_pending_reasoning_details(out);

                        let content_index = match self.active_text_index {
                            Some(idx) => idx,
                            None => {
                                self.output
                                    .content
                                    .push(AssistantContentBlock::Text(TextContent {
                                        text: String::new(),
                                        text_signature: None,
                                    }));
                                let idx = self.output.content.len() - 1;
                                self.active_text_index = Some(idx);
                                out.push(AssistantMessageEvent::TextStart {
                                    content_index: idx,
                                    partial: self.output.clone(),
                                });
                                idx
                            }
                        };
                        if let Some(AssistantContentBlock::Text(tc)) =
                            self.output.content.get_mut(content_index)
                        {
                            tc.text.push_str(content);
                        }
                        out.push(AssistantMessageEvent::TextDelta {
                            content_index,
                            delta: content.to_string(),
                            partial: self.output.metadata_clone(),
                        });
                    }
                }

                // 3. Tool calls
                if let Some(tool_calls) = delta
                    .get("tool_calls")
                    .and_then(|v| v.as_array())
                    .filter(|a| !a.is_empty())
                {
                    // Close thinking or text before tool calls begin
                    self.flush_active_thinking(out);
                    self.flush_pending_reasoning_details(out);
                    if let Some(text_idx) = self.active_text_index.take() {
                        let text_content = if let Some(AssistantContentBlock::Text(tc)) =
                            self.output.content.get(text_idx)
                        {
                            tc.text.clone()
                        } else {
                            String::new()
                        };
                        out.push(AssistantMessageEvent::TextEnd {
                            content_index: text_idx,
                            content: text_content,
                            partial: self.output.clone(),
                        });
                    }

                    let mut seen_indices_in_chunk = std::collections::HashSet::new();
                    for tc_chunk in tool_calls {
                        let id_opt = tc_chunk
                            .get("id")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty());
                        let name_opt = tc_chunk
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty());
                        let idx = if let Some(explicit_idx) =
                            tc_chunk.get("index").and_then(|v| v.as_u64())
                        {
                            explicit_idx as usize
                        } else if let Some(id) = id_opt {
                            self.tool_calls_by_index
                                .iter()
                                .find_map(|(&k, active)| (active.id == id).then_some(k))
                                .unwrap_or_else(|| {
                                    self.tool_calls_by_index.keys().max().map_or(0, |m| m + 1)
                                })
                        } else if let Some(name) = name_opt {
                            if let Some((&last_idx, active)) =
                                self.tool_calls_by_index.iter().max_by_key(|(&k, _)| k)
                            {
                                if !seen_indices_in_chunk.contains(&last_idx)
                                    && active.id_is_generated
                                    && active.name == name
                                    && !active.stream.text().trim().is_empty()
                                    && serde_json::from_str::<serde_json::Value>(
                                        active.stream.text(),
                                    )
                                    .is_err()
                                {
                                    last_idx
                                } else {
                                    last_idx + 1
                                }
                            } else {
                                0
                            }
                        } else {
                            self.tool_calls_by_index.keys().max().copied().unwrap_or(0)
                        };
                        seen_indices_in_chunk.insert(idx);

                        let has_collision = self.tool_calls_by_index.get(&idx).is_some_and(|active| {
                            id_opt.is_some_and(|id| {
                                !active.id_is_generated && !active.id.is_empty() && id != active.id
                            })
                        });
                        if has_collision {
                            if let Some(prev) = self.tool_calls_by_index.remove(&idx) {
                                let (final_args, args_err) = prev.stream.finish();
                                let tool_call = if let Some(AssistantContentBlock::ToolCall(tc)) =
                                    self.output.content.get_mut(prev.content_index)
                                {
                                    tc.arguments = final_args;
                                    tc.arguments_error = args_err;
                                    tc.clone()
                                } else {
                                    ToolCall {
                                        id: prev.id.clone(),
                                        name: prev.name.clone(),
                                        arguments: final_args,
                                        arguments_error: args_err,
                                        thought_signature: None,
                                    }
                                };
                                out.push(AssistantMessageEvent::ToolCallEnd {
                                    content_index: prev.content_index,
                                    tool_call,
                                    partial: self.output.clone(),
                                });
                            }
                        }
                        let (content_index, args_delta) = if let Some(active) =
                            self.tool_calls_by_index.get_mut(&idx)
                        {
                            if active.id_is_generated {
                                if let Some(id) = id_opt {
                                    active.id = id.to_string();
                                    active.id_is_generated = false;
                                    if let Some(AssistantContentBlock::ToolCall(tc)) =
                                        self.output.content.get_mut(active.content_index)
                                    {
                                        tc.id = id.to_string();
                                    }
                                }
                            }
                            if let Some(name) = tc_chunk
                                .get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(|v| v.as_str())
                            {
                                if active.name.is_empty() && !name.is_empty() {
                                    active.name = name.to_string();
                                    if let Some(AssistantContentBlock::ToolCall(tc)) =
                                        self.output.content.get_mut(active.content_index)
                                    {
                                        tc.name = active.name.clone();
                                    }
                                }
                            }
                            let (delta, is_object_args) =
                                match tc_chunk.get("function").and_then(|f| f.get("arguments")) {
                                    Some(serde_json::Value::String(s)) => (s.clone(), false),
                                    Some(v @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) => {
                                        (serde_json::to_string(v).unwrap_or_default(), true)
                                    }
                                    _ => (String::new(), false),
                                };
                            let updated_args = if is_object_args {
                                active.stream.replace_if_changed(&delta)
                            } else {
                                active.stream.append_if_changed(&delta)
                            };
                            if let Some(args) = updated_args {
                                if let Some(AssistantContentBlock::ToolCall(tc)) =
                                    self.output.content.get_mut(active.content_index)
                                {
                                    tc.arguments = args.clone();
                                }
                            }
                            (active.content_index, delta)
                        } else {
                            let raw_id = tc_chunk
                                .get("id")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty());
                            let id_is_generated = raw_id.is_none();
                            let id = raw_id
                                .map(str::to_string)
                                .unwrap_or_else(|| {
                                    format!("call_{}_{}", now_ms(), self.output.content.len() + 1)
                                });
                            let name = tc_chunk
                                .get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let delta = match tc_chunk.get("function").and_then(|f| f.get("arguments")) {
                                Some(serde_json::Value::String(s)) => s.clone(),
                                Some(v @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) => {
                                    serde_json::to_string(v).unwrap_or_default()
                                }
                                _ => String::new(),
                            };

                            let mut stream = ToolCallArgumentsStream::new_deferred();
                            if !delta.is_empty() {
                                let _ = stream.append_if_changed(&delta);
                            }

                            self.output
                                .content
                                .push(AssistantContentBlock::ToolCall(ToolCall {
                                    id: id.clone(),
                                    name: name.clone(),
                                    arguments: serde_json::Map::new(),
                                    arguments_error: None,
                                    thought_signature: None,
                                }));
                            let content_index = self.output.content.len() - 1;
                            self.tool_calls_by_index.insert(
                                idx,
                                ActiveToolCall {
                                    content_index,
                                    id,
                                    id_is_generated,
                                    name,
                                    stream,
                                },
                            );
                            out.push(AssistantMessageEvent::ToolCallStart {
                                content_index,
                                partial: self.output.clone(),
                            });
                            (content_index, delta)
                        };

                        if !args_delta.is_empty() {
                            out.push(AssistantMessageEvent::ToolCallDelta {
                                content_index,
                                delta: args_delta,
                                partial: self.output.metadata_clone(),
                            });
                        }
                    }
                }
            }
        }
    }

    /// Closes any remaining active blocks and appends the terminal completion event into `out`.
    pub fn finish_into(&mut self, out: &mut Vec<AssistantMessageEvent>) -> AssistantMessage {
        self.flush_active_thinking(out);
        self.flush_pending_reasoning_details(out);

        if let Some(text_idx) = self.active_text_index.take() {
            let content = if let Some(AssistantContentBlock::Text(tc)) =
                self.output.content.get(text_idx)
            {
                tc.text.clone()
            } else {
                String::new()
            };
            out.push(AssistantMessageEvent::TextEnd {
                content_index: text_idx,
                content,
                partial: self.output.clone(),
            });
        }

        let mut indices: Vec<usize> = self.tool_calls_by_index.keys().copied().collect();
        indices.sort_unstable();
        for idx in indices {
            if let Some(active) = self.tool_calls_by_index.remove(&idx) {
                let mut tool_call = if let Some(AssistantContentBlock::ToolCall(tc)) =
                    self.output.content.get(active.content_index)
                {
                    tc.clone()
                } else {
                    ToolCall {
                        id: active.id.clone(),
                        name: active.name.clone(),
                        arguments: serde_json::Map::new(),
                        arguments_error: None,
                        thought_signature: None,
                    }
                };

                let (args, err) = active.stream.finish();
                tool_call.arguments = args;
                tool_call.arguments_error = err;

                if let Some(AssistantContentBlock::ToolCall(tc)) =
                    self.output.content.get_mut(active.content_index)
                {
                    *tc = tool_call.clone();
                }

                out.push(AssistantMessageEvent::ToolCallEnd {
                    content_index: active.content_index,
                    tool_call,
                    partial: self.output.clone(),
                });
            }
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
                out.push(AssistantMessageEvent::Error {
                    reason: self.output.stop_reason,
                    error: self.output.clone(),
                });
            } else {
                out.push(AssistantMessageEvent::Done {
                    reason: self.output.stop_reason,
                    message: self.output.clone(),
                });
            }
        }

        self.output.clone()
    }

    /// Closes any remaining active blocks and emits the terminal completion event if needed.
    pub fn finish(&mut self, sender: &AssistantEventSender) -> AssistantMessage {
        let mut out = Vec::new();
        let res = self.finish_into(&mut out);
        for ev in out {
            sender.push(ev);
        }
        res
    }
}

/// Pure processor converting OpenAI SSE events into an AssistantMessage.
#[cfg(test)]
fn process_openai_sse_events(
    model: &Model,
    events: &[SseEvent],
    sender: &AssistantEventSender,
) -> AssistantMessage {
    let mut state = OpenAiStreamState::new(model);
    for event in events {
        state.process_chunk(&event.data, sender);
    }
    state.finish(sender)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_model() -> Model {
        Model {
            id: "gpt-4o".to_string(),
            name: "GPT-4o".to_string(),
            api: "openai-completions".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: false,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.5,
                output: 10.0,
                cache_read: 1.25,
                cache_write: 0.0,
            },
            context_window: 128_000,
            max_tokens: 4096,
            headers: None,
            ..Default::default()
        }
    }

    #[test]
    fn test_build_openai_request() {
        let model = test_model();
        let mut params = serde_json::Map::new();
        params.insert("type".to_string(), serde_json::json!("object"));

        let context = Context {
            system_prompt: Some("You are an expert assistant.".to_string()),
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Calculate 42 * 2".to_string()),
                    timestamp: 1000,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::ToolCall(ToolCall {
                        id: "call_calc1".to_string(),
                        name: "calculator".to_string(),
                        arguments: {
                            let mut m = serde_json::Map::new();
                            m.insert("expr".to_string(), serde_json::json!("42 * 2"));
                            m
                        },
                        arguments_error: None,
                        thought_signature: None,
                    })],
                    api: "openai-completions".to_string(),
                    provider: "openai".to_string(),
                    model: "gpt-4o".to_string(),
                    response_id: Some("chatcmpl-1".to_string()),
                    usage: Usage {
                        input: 20,
                        output: 10,
                        cache_read: 0,
                        cache_write: 0,
                        total_tokens: 30,
                        cost: UsageCost {
                            input: 0.0,
                            output: 0.0,
                            cache_read: 0.0,
                            cache_write: 0.0,
                            total: 0.0,
                        },
                    },
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: 1001,
                }),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: "call_calc1".to_string(),
                    tool_name: "calculator".to_string(),
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: "84".to_string(),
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
                name: "calculator".to_string(),
                description: "Evaluates expressions".to_string(),
                parameters: serde_json::Value::Object(params),
            }]),
        };

        let options = StreamOptions {
            api_key: Some("sk-test".to_string()),
            temperature: Some(0.7),
            max_tokens: Some(2048),
            reasoning: Some(ThinkingLevel::High),
            session_id: None,
            headers: None,
            ..Default::default()
        };

        let req = build_openai_request(&model, &context, &options);

        assert_eq!(req["model"], "gpt-4o");
        assert_eq!(req["stream"], true);
        assert_eq!(req["stream_options"]["include_usage"], true);
        assert_eq!(req["temperature"], 0.7);
        assert_eq!(req["max_tokens"], 2048);
        assert!(req.get("max_completion_tokens").is_none());
        assert!(req.get("reasoning_effort").is_none());

        let tools = req["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "calculator");

        let msgs = req["messages"].as_array().expect("messages array");
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["tool_calls"][0]["id"], "call_calc1");
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["tool_call_id"], "call_calc1");
        assert_eq!(msgs[3]["content"], "84");
    }

    #[test]
    fn test_build_openai_request_o3_reasoning() {
        let mut model = test_model();
        model.id = "o3-mini".to_string();
        model.reasoning = true;
        let context = Context::default();
        let options = StreamOptions {
            temperature: Some(0.7),
            max_tokens: Some(4096),
            reasoning: Some(ThinkingLevel::High),
            ..Default::default()
        };
        let req = build_openai_request(&model, &context, &options);
        assert_eq!(req["model"], "o3-mini");
        assert!(req.get("temperature").is_none(), "reasoning model must omit temperature");
        assert_eq!(req["max_completion_tokens"], 4096);
        assert!(req.get("max_tokens").is_none());
        assert_eq!(req["reasoning_effort"], "high");
    }

    #[test]
    fn test_process_openai_sse_events_text_and_tool_call() {
        let model = test_model();
        let (sender, _stream) = create_event_stream();

        let chunks = vec![
            serde_json::json!({
                "id": "chatcmpl-test01",
                "object": "chat.completion.chunk",
                "created": 1700000000,
                "model": "gpt-4o",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "content": "I will check the "
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
            serde_json::json!({
                "id": "chatcmpl-test01",
                "object": "chat.completion.chunk",
                "created": 1700000000,
                "model": "gpt-4o",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "content": "weather for you."
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
            // Tool call streamed in chunks
            serde_json::json!({
                "id": "chatcmpl-test01",
                "object": "chat.completion.chunk",
                "created": 1700000000,
                "model": "gpt-4o",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_weather99",
                            "type": "function",
                            "function": {
                                "name": "get_weather",
                                "arguments": ""
                            }
                        }]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
            serde_json::json!({
                "id": "chatcmpl-test01",
                "object": "chat.completion.chunk",
                "created": 1700000000,
                "model": "gpt-4o",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": {
                                "arguments": "{\"city\":"
                            }
                        }]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
            serde_json::json!({
                "id": "chatcmpl-test01",
                "object": "chat.completion.chunk",
                "created": 1700000000,
                "model": "gpt-4o",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": {
                                "arguments": " \"Boston\"}"
                            }
                        }]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
            serde_json::json!({
                "id": "chatcmpl-test01",
                "object": "chat.completion.chunk",
                "created": 1700000000,
                "model": "gpt-4o",
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": "tool_calls"
                }],
                "usage": {
                    "prompt_tokens": 55,
                    "completion_tokens": 28,
                    "total_tokens": 83,
                    "prompt_tokens_details": {
                        "cached_tokens": 10
                    }
                }
            })
            .to_string(),
            "[DONE]".to_string(),
        ];

        let sse_events: Vec<SseEvent> = chunks
            .into_iter()
            .map(|data| SseEvent {
                event: None,
                data,
            })
            .collect();

        let result = process_openai_sse_events(&model, &sse_events, &sender);

        assert_eq!(result.response_id.as_deref(), Some("chatcmpl-test01"));
        assert_eq!(result.stop_reason, StopReason::ToolUse);
        // prompt_tokens (55) includes 10 cached tokens; only 45 are billed as input.
        assert_eq!(result.usage.input, 45);
        assert_eq!(result.usage.output, 28);
        assert_eq!(result.usage.total_tokens, 83);
        assert_eq!(result.usage.cache_read, 10);
        assert_eq!(result.content.len(), 2);

        // Block 0: Text
        match &result.content[0] {
            AssistantContentBlock::Text(tc) => {
                assert_eq!(tc.text, "I will check the weather for you.");
            }
            _ => panic!("Expected Text block at index 0"),
        }

        // Block 1: Tool call
        match &result.content[1] {
            AssistantContentBlock::ToolCall(tc) => {
                assert_eq!(tc.id, "call_weather99");
                assert_eq!(tc.name, "get_weather");
                assert_eq!(tc.arguments["city"], "Boston");
            }
            _ => panic!("Expected ToolCall block at index 1"),
        }
    }

    #[test]
    fn build_request_normalizes_pipe_ids_to_40_chars() {
        let model = Model {
            id: "gpt-4o".to_string(),
            name: "GPT-4o".to_string(),
            api: "openai-completions".to_string(),
            provider: "openai".to_string(),
            base_url: "".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 128_000,
            max_tokens: 4096,
            headers: None,
            ..Default::default()
        };

        let pipe_id = "call_pAYbIr76hXIjncD9UE4eGfnS|t5nnb2qYMFWGSsr13fhCd1CaCu3t3qONEPuOudu4HSVEtA8YJSL6FAZUxvoOoD792VIJWl91g87EdqsCWp9krVsdBysQoDaf9lMCLb8BS4EYi4gQd5kBQBYLlgD71PYwvf+TbMD9J9/5OMD42oxSRj8H+vRf78/l2Xla33LWz4nOgsddBlbvabICRs8GHt5C9PK5keFtzyi3lsyVKNlfduK3iphsZqs4MLv4zyGJnvZo/+QzShyk5xnMSQX/f98+aEoNflEApCdEOXipipgeiNWnpFSHbcwmMkZoJhURNu+JEz3xCh1mrXeYoN5o+trLL3IXJacSsLYXDrYTipZZbJFRPAucgbnjYBC+/ZzJOfkwCs+Gkw7EoZR7ZQgJ8ma+9586n4tT4cI8DEhBSZsWMjrCt8dxKg==";

        let context = Context {
            system_prompt: None,
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Run echo".to_string()),
                    timestamp: 100,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::ToolCall(ToolCall {
                        id: pipe_id.to_string(),
                        name: "echo".to_string(),
                        arguments: serde_json::Map::new(),
                        arguments_error: None,
                        thought_signature: None,
                    })],
                    api: "openai-responses".to_string(),
                    provider: "github-copilot".to_string(),
                    model: "gpt-5.2-codex".to_string(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: 200,
                }),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: pipe_id.to_string(),
                    tool_name: "echo".to_string(),
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: "hello".to_string(),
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

        let req = build_openai_request(&model, &context, &StreamOptions::default());
        let messages = req["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 3);

        let assistant_tc = &messages[1]["tool_calls"][0];
        let normalized_id = assistant_tc["id"].as_str().unwrap();
        assert!(normalized_id.len() <= 40, "Normalized ID must be <= 40 chars, got {}", normalized_id.len());
        assert!(normalized_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));

        // Matching tool result in message 2 must use the same normalized ID
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], normalized_id);
    }

    #[test]
    fn test_normalize_openai_tool_call_id_non_ascii_utf8_truncation() {
        let model = test_model();
        // 39 ASCII characters + 4-byte UTF-8 character U+1F980 (bytes 39..43) + additional characters
        let mut foreign_id = "a".repeat(39);
        foreign_id.push('\u{1F980}');
        foreign_id.push_str("extra_tail_after_40_chars");

        // Prior to fix, &id[..40] panicked with: byte index 40 is not a char boundary; it is inside U+1F980
        let normalized = normalize_openai_tool_call_id(&foreign_id, &model);
        // Long ids are truncated to 40 chars with a hash suffix to avoid collisions.
        assert_eq!(normalized.chars().count(), 40);
        assert!(normalized.starts_with(&"a".repeat(30)));
        assert!(normalized.contains('_'));
    }

    #[test]
    fn openai_sse_updates_partial_tool_arguments_incrementally() {
        let model = test_model();
        let mut state = OpenAiStreamState::new(&model);
        let mut events = Vec::new();

        // Chunk 1: Tool call start with initial partial argument chunk
        let chunk1 = serde_json::json!({
            "id": "chatcmpl-test",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_123",
                        "type": "function",
                        "function": {
                            "name": "search",
                            "arguments": r#"{"query":"hel"#
                        }
                    }]
                }
            }]
        })
        .to_string();

        state.process_chunk_into(&chunk1, &mut events);

        // Find the ToolCallDelta event
        let delta1 = events.iter().find(|ev| matches!(ev, AssistantMessageEvent::ToolCallDelta { .. }));
        assert!(delta1.is_some(), "Expected ToolCallDelta event from initial chunk");
        match delta1.unwrap() {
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
            _ => unreachable!(),
        }

        events.clear();

        // Chunk 2: Second delta completing the JSON argument
        let chunk2 = serde_json::json!({
            "id": "chatcmpl-test",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": {
                            "arguments": r#"lo"}"#
                        }
                    }]
                }
            }]
        })
        .to_string();

        state.process_chunk_into(&chunk2, &mut events);
        let delta2 = events.iter().find(|ev| matches!(ev, AssistantMessageEvent::ToolCallDelta { .. }));
        assert!(delta2.is_some(), "Expected ToolCallDelta event from second chunk");
        match delta2.unwrap() {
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
                            "deferred streaming must leave tc.arguments empty before ToolCallEnd"
                        );
                    }
                    _ => panic!("Expected ToolCall at index 0"),
                }
            }
            _ => unreachable!(),
        }

        events.clear();
        let final_msg = state.finish_into(&mut events);
        let end_ev = events
            .iter()
            .find(|ev| matches!(ev, AssistantMessageEvent::ToolCallEnd { .. }))
            .expect("Expected ToolCallEnd on finish");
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
        match &final_msg.content[0] {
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
    fn test_openai_error_chunk() {
        let model = test_model();
        let (sender, _stream) = create_event_stream();
        let chunks = vec![
            serde_json::json!({
                "error": {
                    "message": "Rate limit exceeded: 500 requests per minute",
                    "type": "requests",
                    "code": "rate_limit_exceeded"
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

        let result = process_openai_sse_events(&model, &sse_events, &sender);
        assert_eq!(result.stop_reason, StopReason::Error);
        assert_eq!(
            result.error_message.as_deref(),
            Some("Rate limit exceeded: 500 requests per minute")
        );
    }

    #[test]
    fn test_openrouter_reasoning_request_fields() {
        let mut model = test_model();
        model.provider = "openrouter".to_string();
        model.id = "anthropic/claude-sonnet-4.5".to_string();
        model.reasoning = true;
        let ctx = Context::default();

        let opts_high = StreamOptions {
            reasoning: Some(ThinkingLevel::High),
            ..Default::default()
        };
        let req_high = build_openai_request(&model, &ctx, &opts_high);
        assert_eq!(req_high["reasoning"], serde_json::json!({ "effort": "high" }));
        assert!(req_high.get("reasoning_effort").is_none());

        let opts_off = StreamOptions {
            reasoning: Some(ThinkingLevel::Off),
            ..Default::default()
        };
        let req_off = build_openai_request(&model, &ctx, &opts_off);
        assert_eq!(req_off["reasoning"], serde_json::json!({ "enabled": false }));
        assert!(req_off.get("reasoning_effort").is_none());

        // Non-OpenRouter providers retain `reasoning_effort`
        model.provider = "openai".to_string();
        model.id = "o3".to_string();
        let req_o3 = build_openai_request(&model, &ctx, &opts_high);
        assert_eq!(req_o3["reasoning_effort"], serde_json::json!("high"));
        assert!(req_o3.get("reasoning").is_none());
    }

    #[test]
    fn openai_url_defaults_empty_and_handles_trailing_slash() {
        assert_eq!(
            openai_chat_completions_url(""),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            openai_chat_completions_url("https://api.openai.com/v1/chat/completions/"),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[test]
    fn openai_moves_tool_images_out_of_tool_role_into_user_message() {
        let model = test_model();
        let context = Context {
            system_prompt: None,
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Read image".to_string()),
                    timestamp: 1,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::ToolCall(ToolCall {
                        id: "call_img_1".to_string(),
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
                    timestamp: 2,
                }),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: "call_img_1".to_string(),
                    tool_name: "read".to_string(),
                    content: vec![ToolResultContentBlock::Image(ImageContent {
                        mime_type: "image/png".to_string(),
                        data: "aGVsbG8=".to_string(),
                    })],
                    details: None,
                    is_error: false,
                    timestamp: 3,
                    duration_ms: None,
                    usage: None,
                }),
            ],
            tools: None,
        };

        let req = build_openai_request(&model, &context, &StreamOptions::default());
        let msgs = req["messages"].as_array().expect("messages array");
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[2]["role"], "tool");
        assert!(msgs[2]["content"].is_string());
        assert_eq!(msgs[3]["role"], "user");
        assert_eq!(msgs[3]["content"][0]["type"], "image_url");
        assert_eq!(
            msgs[3]["content"][0]["image_url"]["url"],
            "data:image/png;base64,aGVsbG8="
        );
    }

    #[test]
    fn openai_null_error_empty_tool_calls_empty_id_and_multi_block_delta() {
        let model = test_model();
        let mut state = OpenAiStreamState::new(&model);
        let mut events = Vec::new();

        for chunk in [
            serde_json::json!({
                "id": "chatcmpl-1",
                "error": null,
                "usage": null,
                "choices": [{
                    "index": 0,
                    "delta": { "content": "Hello ", "tool_calls": [] }
                }]
            }),
            serde_json::json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "index": 0,
                    "delta": { "content": "world", "tool_calls": [] }
                }]
            }),
            serde_json::json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_keep_me",
                            "function": { "name": "ping", "arguments": "{\"a\":" }
                        }]
                    }
                }]
            }),
            serde_json::json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "",
                            "function": { "arguments": "1}" }
                        }]
                    }
                }]
            }),
            serde_json::json!({
                "id": "chatcmpl-1",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
                "usage": {
                    "prompt_tokens": u64::MAX,
                    "completion_tokens": 5,
                    "prompt_tokens_details": { "cached_tokens": 0 }
                }
            }),
        ] {
            state.process_chunk_into(&chunk.to_string(), &mut events);
        }

        let delta = events
            .iter()
            .rfind(|ev| matches!(ev, AssistantMessageEvent::ToolCallDelta { .. }))
            .expect("ToolCallDelta emitted");
        match delta {
            AssistantMessageEvent::ToolCallDelta {
                content_index,
                partial,
                ..
            } => {
                assert_eq!(*content_index, 1);
                assert!(partial.content.is_empty());
                assert_eq!(state.output.content.len(), 2);
                assert!(matches!(state.output.content[0], AssistantContentBlock::Text(_)));
            }
            _ => unreachable!(),
        }

        let final_msg = state.finish_into(&mut events);
        assert_eq!(final_msg.stop_reason, StopReason::ToolUse);
        assert_eq!(final_msg.error_message, None);
        assert_eq!(final_msg.usage.total_tokens, u64::MAX);
        assert_eq!(final_msg.content.len(), 2);
        match &final_msg.content[0] {
            AssistantContentBlock::Text(t) => assert_eq!(t.text, "Hello world"),
            other => panic!("Expected single merged Text block, got {other:?}"),
        }
        match &final_msg.content[1] {
            AssistantContentBlock::ToolCall(tc) => {
                assert_eq!(tc.id, "call_keep_me");
                assert_eq!(tc.arguments["a"], 1);
            }
            other => panic!("Expected ToolCall block, got {other:?}"),
        }
    }

    #[test]
    fn openai_url_preserves_query_params() {
        assert_eq!(
            openai_chat_completions_url("https://proxy.example.com/v1?api-version=2024"),
            "https://proxy.example.com/v1/chat/completions?api-version=2024"
        );
        assert_eq!(
            openai_chat_completions_url(
                "https://proxy.example.com/v1/chat/completions/?api-version=2024"
            ),
            "https://proxy.example.com/v1/chat/completions?api-version=2024"
        );
    }

    #[test]
    fn openai_ignores_chunks_after_terminal_error_and_preserves_stop_reason() {
        let model = test_model();
        let mut state = OpenAiStreamState::new(&model);
        let mut events = Vec::new();

        state.process_chunk_into(
            &serde_json::json!({ "error": { "message": "Rate limit exceeded" } }).to_string(),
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
                "choices": [{
                    "index": 0,
                    "delta": { "content": "trailing" },
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
            &mut events,
        );
        state.process_chunk_into("[DONE]", &mut events);

        assert_eq!(events.len(), len_after_error);
        assert_eq!(state.output.stop_reason, StopReason::Error);
        assert_eq!(
            state.output.error_message.as_deref(),
            Some("Rate limit exceeded")
        );

        // Even before `[DONE]` triggers `done = true`, a subsequent `finish_reason` cannot overwrite `Refusal`.
        let mut filter_state = OpenAiStreamState::new(&model);
        let mut filter_events = Vec::new();
        filter_state.process_chunk_into(
            &serde_json::json!({
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "content_filter" }]
            })
            .to_string(),
            &mut filter_events,
        );
        filter_state.process_chunk_into(
            &serde_json::json!({
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
            })
            .to_string(),
            &mut filter_events,
        );
        filter_state.process_chunk_into("[DONE]", &mut filter_events);
        assert_eq!(filter_state.output.stop_reason, StopReason::Refusal);
    }

    #[test]
    fn insert_default_copilot_headers_sets_defaults_and_allows_overrides() {
        let mut headers = reqwest::header::HeaderMap::new();
        insert_default_copilot_headers(&mut headers, "GitHub-Copilot");
        assert_eq!(headers.get("copilot-integration-id").unwrap(), "vscode-chat");
        assert_eq!(headers.get("editor-version").unwrap(), "vscode/1.105.0");
        assert_eq!(
            headers.get("editor-plugin-version").unwrap(),
            "copilot-chat/0.35.0"
        );
        assert_eq!(
            headers.get(reqwest::header::USER_AGENT).unwrap(),
            "GitHubCopilotChat/0.35.0"
        );

        let model_headers = HashMap::from([("Editor-Version".to_string(), "vscode/2.0".to_string())]);
        let opt_headers = HashMap::from([("User-Agent".to_string(), "MyAgent/1.0".to_string())]);
        insert_custom_headers(&mut headers, Some(&model_headers)).unwrap();
        insert_custom_headers(&mut headers, Some(&opt_headers)).unwrap();
        assert_eq!(headers.get("editor-version").unwrap(), "vscode/2.0");
        assert_eq!(
            headers.get(reqwest::header::USER_AGENT).unwrap(),
            "MyAgent/1.0"
        );

        let mut non_copilot = reqwest::header::HeaderMap::new();
        insert_default_copilot_headers(&mut non_copilot, "openai");
        assert!(non_copilot.is_empty());
    }

    #[tokio::test]
    async fn copilot_default_headers_inserted_and_overridden_by_custom_headers() {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let raw_req = String::from_utf8_lossy(&buf[..n]).to_string();
                let _ = tx.send(raw_req);
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let mut model = test_model();
        model.provider = "github-copilot".to_string();
        model.base_url = format!("http://{addr}/v1");
        model.headers = Some(HashMap::from([(
            "Editor-Version".to_string(),
            "vscode/custom-1.0".to_string(),
        )]));
        let context = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };
        let options = StreamOptions {
            api_key: Some("ghu_test".to_string()),
            headers: Some(HashMap::from([(
                "User-Agent".to_string(),
                "CustomCopilotAgent/2.0".to_string(),
            )])),
            ..Default::default()
        };

        let provider = OpenAiCompletionsProvider::default();
        let stream = provider.stream(
            &model,
            &context,
            &options,
            tokio_util::sync::CancellationToken::new(),
        );
        let raw_req = tokio::time::timeout(Duration::from_secs(3), rx)
            .await
            .expect("request timeout")
            .expect("request channel");
        drop(stream);

        let lower = raw_req.to_ascii_lowercase();
        assert!(
            lower.contains("copilot-integration-id: vscode-chat\r\n"),
            "missing Copilot-Integration-Id default in:\n{raw_req}"
        );
        assert!(
            lower.contains("editor-plugin-version: copilot-chat/0.35.0\r\n"),
            "missing Editor-Plugin-Version default in:\n{raw_req}"
        );
        assert!(
            lower.contains("editor-version: vscode/custom-1.0\r\n"),
            "model.headers must override Editor-Version in:\n{raw_req}"
        );
        assert!(
            lower.contains("user-agent: customcopilotagent/2.0\r\n"),
            "options.headers must override User-Agent in:\n{raw_req}"
        );
    }

    #[test]
    fn openai_only_sends_reasoning_effort_when_supported() {
        let ctx = Context::default();
        let opts = StreamOptions {
            reasoning: Some(ThinkingLevel::High),
            ..Default::default()
        };

        for unsupported_provider in ["deepseek", "xai", "together", "fireworks"] {
            let mut m = test_model();
            m.provider = unsupported_provider.to_string();
            m.id = "custom-reasoning-model".to_string();
            m.reasoning = true;
            let req = build_openai_request(&m, &ctx, &opts);
            assert!(
                req.get("reasoning_effort").is_none(),
                "provider '{unsupported_provider}' must not receive reasoning_effort: {req}"
            );
            assert!(
                req.get("reasoning").is_none(),
                "provider '{unsupported_provider}' must not receive reasoning: {req}"
            );
        }

        for supported_provider in ["openai", "azure", "github-copilot"] {
            let mut m = test_model();
            m.provider = supported_provider.to_string();
            m.id = "o3".to_string();
            m.reasoning = true;
            let req = build_openai_request(&m, &ctx, &opts);
            assert_eq!(
                req["reasoning_effort"], "high",
                "provider '{supported_provider}' should receive reasoning_effort"
            );
        }
    }

    #[test]
    fn openai_preserves_thinking_as_reasoning_content_when_expected() {
        let mut model = test_model();
        model.provider = "deepseek".to_string();
        model.id = "deepseek-reasoner".to_string();
        model.reasoning = true;

        let context = Context {
            system_prompt: None,
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Solve it".to_string()),
                    timestamp: 1,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContentBlock::Thinking(ThinkingContent {
                            thinking: "Step 1: check constraints".to_string(),
                            thinking_signature: None,
                            redacted: None,
                        }),
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: "call_ds_1".to_string(),
                            name: "calc".to_string(),
                            arguments: serde_json::Map::new(),
                            arguments_error: None,
                            thought_signature: None,
                        }),
                    ],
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
                    tool_call_id: "call_ds_1".to_string(),
                    tool_name: "calc".to_string(),
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: "42".to_string(),
                        text_signature: None,
                    })],
                    details: None,
                    is_error: false,
                    timestamp: 3,
                    duration_ms: None,
                    usage: None,
                }),
            ],
            tools: None,
        };

        let req = build_openai_request(&model, &context, &StreamOptions::default());
        let msgs = req["messages"].as_array().expect("messages array");
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(
            msgs[1]["reasoning_content"], "Step 1: check constraints",
            "deepseek-reasoner must preserve Thinking as reasoning_content: {req}"
        );
    }

    #[test]
    fn openai_honors_compat_supports_temperature_on_reasoning_model() {
        let mut model = test_model();
        model.id = "o3-custom".to_string();
        model.reasoning = true;
        model.compat = Some(ModelCompat {
            supports_temperature: Some(true),
            ..Default::default()
        });
        let opts = StreamOptions {
            temperature: Some(0.6),
            ..Default::default()
        };
        let req = build_openai_request(&model, &Context::default(), &opts);
        assert_eq!(req["temperature"], 0.6);

        // Explicit false suppresses temperature even on non-reasoning models.
        model.reasoning = false;
        model.id = "gpt-4o".to_string();
        model.compat = Some(ModelCompat {
            supports_temperature: Some(false),
            ..Default::default()
        });
        let req_disabled = build_openai_request(&model, &Context::default(), &opts);
        assert!(req_disabled.get("temperature").is_none());
    }

    #[test]
    fn openai_chat_and_responses_gate_cache_params_by_host_provider_and_model() {
        for id in ["gpt-6.2-sol", "gpt-4.1", "gpt-4.1-mini", "gpt-6-astra"] {
            let model = crate::catalog::resolve_model("openai", Some(id)).expect(id);
            let opts = StreamOptions {
                session_id: Some("sess-chat-1".to_string()),
                cache_retention: Some(CacheRetention::Long),
                ..Default::default()
            };
            let req = build_openai_request(&model, &Context::default(), &opts);
            assert_eq!(req["prompt_cache_key"], "sess-chat-1", "model={id}");
            assert_eq!(req["prompt_cache_retention"], "24h", "model={id}");
        }

        // Non-24h builtin (gpt-4o) emits key only, not 24h retention.
        let gpt4o = test_model();
        let req_4o = build_openai_request(
            &gpt4o,
            &Context::default(),
            &StreamOptions {
                session_id: Some("sess-4o".to_string()),
                cache_retention: Some(CacheRetention::Long),
                ..Default::default()
            },
        );
        assert_eq!(req_4o["prompt_cache_key"], "sess-4o");
        assert!(req_4o.get("prompt_cache_retention").is_none());

        // Custom/discovered gpt-5.1-codex on openai-codex with empty base_url gets both.
        let codex_oauth = Model {
            id: "gpt-5.1-codex".to_string(),
            api: "openai-completions".to_string(),
            provider: "openai-codex".to_string(),
            base_url: String::new(),
            ..Default::default()
        };
        let req_oauth = build_openai_request(
            &codex_oauth,
            &Context::default(),
            &StreamOptions {
                session_id: Some("sess-oauth".to_string()),
                cache_retention: Some(CacheRetention::Long),
                ..Default::default()
            },
        );
        assert_eq!(req_oauth["prompt_cache_key"], "sess-oauth");
        assert_eq!(req_oauth["prompt_cache_retention"], "24h");

        // CacheRetention::None suppresses both fields.
        let req_none = build_openai_request(
            &codex_oauth,
            &Context::default(),
            &StreamOptions {
                session_id: Some("sess-oauth".to_string()),
                cache_retention: Some(CacheRetention::None),
                ..Default::default()
            },
        );
        assert!(req_none.get("prompt_cache_key").is_none());
        assert!(req_none.get("prompt_cache_retention").is_none());

        // Third-party & local proxy endpoints skip both unless explicitly opted in.
        for (provider, base_url) in [
            ("groq", "https://api.groq.com/openai/v1"),
            ("openrouter", "https://openrouter.ai/api/v1"),
            ("openai", "http://localhost:11434/v1"),
        ] {
            let third_party = Model {
                id: "gpt-5".to_string(),
                api: "openai-completions".to_string(),
                provider: provider.to_string(),
                base_url: base_url.to_string(),
                ..Default::default()
            };
            let req = build_openai_request(
                &third_party,
                &Context::default(),
                &StreamOptions {
                    session_id: Some("sess-proxy".to_string()),
                    cache_retention: Some(CacheRetention::Long),
                    ..Default::default()
                },
            );
            assert!(
                req.get("prompt_cache_key").is_none(),
                "must omit prompt_cache_key for {provider} ({base_url})"
            );
            assert!(
                req.get("prompt_cache_retention").is_none(),
                "must omit prompt_cache_retention for {provider} ({base_url})"
            );
        }

        // Explicit ModelCompat opt-in overrides custom host restriction; explicit false suppresses.
        let opted_in_proxy = Model {
            id: "custom-model".to_string(),
            api: "openai-completions".to_string(),
            provider: "openai".to_string(),
            base_url: "https://proxy.example.com/v1".to_string(),
            compat: Some(ModelCompat {
                supports_prompt_cache_key: Some(true),
                supports_long_cache_retention: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let req_opt_in = build_openai_request(
            &opted_in_proxy,
            &Context::default(),
            &StreamOptions {
                session_id: Some("sess-opt-in".to_string()),
                cache_retention: Some(CacheRetention::Long),
                ..Default::default()
            },
        );
        assert_eq!(req_opt_in["prompt_cache_key"], "sess-opt-in");
        assert_eq!(req_opt_in["prompt_cache_retention"], "24h");

        let opted_out_official = Model {
            compat: Some(ModelCompat {
                supports_prompt_cache_key: Some(false),
                ..Default::default()
            }),
            ..gpt4o
        };
        let req_opt_out = build_openai_request(
            &opted_out_official,
            &Context::default(),
            &StreamOptions {
                session_id: Some("sess-opt-out".to_string()),
                cache_retention: Some(CacheRetention::Short),
                ..Default::default()
            },
        );
        assert!(req_opt_out.get("prompt_cache_key").is_none());

        // session_id = None with CacheRetention::Long still emits prompt_cache_retention: "24h".
        let gpt5 = crate::catalog::resolve_model("openai", Some("gpt-6.2-sol")).expect("gpt-6.2-sol");
        let req_no_sid = build_openai_request(
            &gpt5,
            &Context::default(),
            &StreamOptions {
                session_id: None,
                cache_retention: Some(CacheRetention::Long),
                ..Default::default()
            },
        );
        assert!(req_no_sid.get("prompt_cache_key").is_none());
        assert_eq!(req_no_sid["prompt_cache_retention"], "24h");

        // CacheRetention::Short on gpt-5 emits prompt_cache_key without 24h retention.
        let req_short = build_openai_request(
            &gpt5,
            &Context::default(),
            &StreamOptions {
                session_id: Some("sess-short".to_string()),
                cache_retention: Some(CacheRetention::Short),
                ..Default::default()
            },
        );
        assert_eq!(req_short["prompt_cache_key"], "sess-short");
        assert!(req_short.get("prompt_cache_retention").is_none());

        // openai-chatgpt provider on official host emits cache params; compat=false suppresses 24h.
        let chatgpt = Model {
            id: "gpt-5".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai-chatgpt".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            compat: Some(ModelCompat {
                supports_long_cache_retention: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        let req_chatgpt = crate::openai_responses::build_openai_responses_request(
            &chatgpt,
            &Context::default(),
            &StreamOptions {
                session_id: Some("sess-chatgpt".to_string()),
                cache_retention: Some(CacheRetention::Long),
                ..Default::default()
            },
        );
        assert_eq!(req_chatgpt["prompt_cache_key"], "sess-chatgpt");
        assert!(req_chatgpt.get("prompt_cache_retention").is_none());

        // ChatGPT OAuth endpoint on chatgpt.com still receives prompt_cache_key without manual compat.
        let chatgpt_web = Model {
            id: "gpt-5.3-codex".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai-chatgpt".to_string(),
            base_url: "https://chatgpt.com/backend-api/codex".to_string(),
            ..Default::default()
        };
        let req_chatgpt_web = build_openai_request(
            &chatgpt_web,
            &Context::default(),
            &StreamOptions {
                session_id: Some("sess-chatgpt-web".to_string()),
                cache_retention: Some(CacheRetention::Long),
                ..Default::default()
            },
        );
        assert_eq!(req_chatgpt_web["prompt_cache_key"], "sess-chatgpt-web");
        assert!(req_chatgpt_web.get("prompt_cache_retention").is_none());

        // Azure with explicit supports_prompt_cache_key=Some(true) and empty base_url must NOT emit 24h retention.
        let azure_opt_in = Model {
            id: "gpt-5".to_string(),
            api: "azure-openai-responses".to_string(),
            provider: "azure-openai-responses".to_string(),
            base_url: String::new(),
            compat: Some(ModelCompat {
                supports_prompt_cache_key: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let req_azure_opt = crate::openai_responses::build_openai_responses_request(
            &azure_opt_in,
            &Context::default(),
            &StreamOptions {
                session_id: Some("sess-az".to_string()),
                cache_retention: Some(CacheRetention::Long),
                ..Default::default()
            },
        );
        assert_eq!(req_azure_opt["prompt_cache_key"], "sess-az");
        assert!(req_azure_opt.get("prompt_cache_retention").is_none());
    }

    #[test]
    fn openrouter_anthropic_injects_cache_control_and_deepseek_stream_preserves_cache_read() {
        let or_claude = crate::catalog::resolve_model("openrouter", Some("anthropic/claude-sonnet-5.5"))
            .expect("openrouter claude");
        let ctx = Context {
            system_prompt: Some("System rules".to_string()),
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("Hello".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };
        let req = build_openai_request(
            &or_claude,
            &ctx,
            &StreamOptions {
                cache_retention: Some(CacheRetention::Short),
                ..Default::default()
            },
        );
        let msgs = req["messages"].as_array().expect("messages");
        assert_eq!(
            msgs[0]["content"][0]["cache_control"],
            serde_json::json!({ "type": "ephemeral" })
        );
        assert_eq!(
            msgs[1]["content"][0]["cache_control"],
            serde_json::json!({ "type": "ephemeral" })
        );

        let ds = crate::catalog::resolve_model("deepseek", Some("deepseek-flash")).expect("deepseek");
        let (sender, _stream) = create_event_stream();
        let events = vec![
            SseEvent {
                event: None,
                data: serde_json::json!({
                    "choices": [{ "delta": { "content": "ok" }, "finish_reason": null }],
                    "usage": {
                        "prompt_tokens": 1000,
                        "prompt_cache_hit_tokens": 800,
                        "completion_tokens": 10
                    }
                })
                .to_string(),
            },
            SseEvent {
                event: None,
                data: serde_json::json!({
                    "choices": [{ "delta": {}, "finish_reason": "stop" }],
                    "usage": {
                        "completion_tokens": 25
                    }
                })
                .to_string(),
            },
        ];
        let result = process_openai_sse_events(&ds, &events, &sender);
        assert_eq!(result.usage.cache_read, 800);
        assert_eq!(result.usage.input, 200);
        assert_eq!(result.usage.output, 25);
    }

    #[test]
    fn gpt_6_plus_gets_24h_cache_and_extended_and_none_effort() {
        let ctx = Context::default();
        for id in ["gpt-6-sol", "gpt-6.2-astra", "gpt-7-future"] {
            let model = Model {
                id: id.to_string(),
                name: id.to_string(),
                api: "openai-completions".to_string(),
                provider: "openai".to_string(),
                base_url: "https://api.openai.com/v1".to_string(),
                reasoning: true,
                input: vec!["text".to_string()],
                cost: ModelCost::default(),
                context_window: 1_050_000,
                max_tokens: 128_000,
                headers: None,
                compat: None,
                thinking_level_map: None,
            };
            let req_xhigh = build_openai_request(
                &model,
                &ctx,
                &StreamOptions {
                    session_id: Some("sess-1".to_string()),
                    cache_retention: Some(CacheRetention::Long),
                    reasoning: Some(ThinkingLevel::Xhigh),
                    ..Default::default()
                },
            );
            assert_eq!(req_xhigh["prompt_cache_retention"], "24h", "{id} 24h cache");
            assert_eq!(req_xhigh["reasoning_effort"], "xhigh", "{id} xhigh effort");

            let req_max = build_openai_request(
                &model,
                &ctx,
                &StreamOptions {
                    reasoning: Some(ThinkingLevel::Max),
                    ..Default::default()
                },
            );
            assert_eq!(req_max["reasoning_effort"], "max", "{id} max effort");
        }

        let sol = Model {
            id: "gpt-6.2-sol".to_string(),
            name: "GPT-6.2 Sol".to_string(),
            api: "openai-completions".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            ..Default::default()
        };
        let req_off = build_openai_request(
            &sol,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Off),
                ..Default::default()
            },
        );
        assert_eq!(req_off["reasoning_effort"], "none");
    }

    #[test]
    fn openai_case_insensitive_id_trim_model_prefix_thinking_close_and_cache_control() {
        // 1. Case-insensitive provider normalization & sanitization without pipe
        let mut m = test_model();
        m.provider = "OpenAI".to_string();
        let norm = normalize_openai_tool_call_id("call:bad/id", &m);
        assert_eq!(norm, "call_bad_id");

        // 2. Prefix/uppercase o3 suppresses temperature
        m.id = "OpenAI/o3-mini".to_string();
        m.reasoning = false;
        let ctx = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Blocks(vec![
                    UserContentBlock::Text(TextContent {
                        text: "look".to_string(),
                        text_signature: None,
                    }),
                    UserContentBlock::Image(ImageContent {
                        data: "AAAA".to_string(),
                        mime_type: "image/png".to_string(),
                    }),
                ]),
                timestamp: 1,
            })],
            tools: None,
        };
        let req_o3 = build_openai_request(
            &m,
            &ctx,
            &StreamOptions {
                temperature: Some(0.5),
                ..Default::default()
            },
        );
        assert!(req_o3.get("temperature").is_none());

        // 3. OpenRouter Anthropic cache_control attaches to last text part, not trailing image_url
        let mut or = test_model();
        or.provider = "openrouter".to_string();
        or.id = "anthropic/claude-sonnet-4".to_string();
        or.input = vec!["text".to_string(), "image".to_string()];
        let req_or = build_openai_request(
            &or,
            &ctx,
            &StreamOptions {
                cache_retention: Some(CacheRetention::Short),
                ..Default::default()
            },
        );
        let parts = req_or["messages"][0]["content"].as_array().unwrap();
        assert!(parts[0].get("cache_control").is_some(), "text block must get cache_control");
        assert!(parts[1].get("cache_control").is_none(), "image_url block must not get cache_control");

        // 4. Thinking after text closes active text block; repeated function.name is not concatenated
        let mut state = OpenAiStreamState::new(&m);
        let mut out = Vec::new();
        state.process_chunk_into(
            &serde_json::json!({ "choices": [{ "delta": { "content": "hi" } }] }).to_string(),
            &mut out,
        );
        state.process_chunk_into(
            &serde_json::json!({ "choices": [{ "delta": { "reasoning_content": "hmm" } }] }).to_string(),
            &mut out,
        );
        assert!(
            out.iter().any(|e| matches!(e, AssistantMessageEvent::TextEnd { content_index: 0, .. })),
            "TextEnd must fire before ThinkingStart"
        );
        state.process_chunk_into(
            &serde_json::json!({
                "choices": [{
                    "delta": { "tool_calls": [{ "index": 0, "id": "c1", "function": { "name": "read", "arguments": "{" } }] }
                }]
            }).to_string(),
            &mut out,
        );
        state.process_chunk_into(
            &serde_json::json!({
                "choices": [{
                    "delta": { "tool_calls": [{ "index": 0, "id": "c1", "function": { "name": "read", "arguments": "}" } }] }
                }]
            }).to_string(),
            &mut out,
        );
        let done = state.finish_into(&mut out);
        assert_eq!(done.tool_calls()[0].name, "read");
    }

    #[test]
    fn distinct_tool_id_same_index_opens_new_slot_max_tokens_non_openai_and_rededuct_usage() {
        let mut state = OpenAiStreamState::new(&test_model());
        let mut out = Vec::new();
        state.process_chunk_into(
            &serde_json::json!({
                "choices": [{
                    "delta": { "tool_calls": [{ "index": 0, "id": "call_1", "function": { "name": "read", "arguments": "{\"a\":1}" } }] }
                }]
            })
            .to_string(),
            &mut out,
        );
        state.process_chunk_into(
            &serde_json::json!({
                "choices": [{
                    "delta": { "tool_calls": [{ "index": 0, "id": "call_2", "function": { "name": "bash", "arguments": "{\"b\":2}" } }] }
                }]
            })
            .to_string(),
            &mut out,
        );
        let msg = state.finish_into(&mut out);
        assert_eq!(msg.tool_calls().len(), 2, "distinct id at same index must not clobber first tool call");
        assert_eq!(msg.tool_calls()[0].id, "call_1");
        assert_eq!(msg.tool_calls()[1].id, "call_2");

        let mut ds = test_model();
        ds.provider = "deepseek".to_string();
        ds.id = "deepseek-reasoner".to_string();
        ds.reasoning = true;
        let ds_req = build_openai_request(
            &ds,
            &Context::default(),
            &StreamOptions {
                max_tokens: Some(1024),
                ..Default::default()
            },
        );
        assert_eq!(ds_req["max_tokens"], 1024);
        assert!(ds_req.get("max_completion_tokens").is_none());

        let mut usage_state = OpenAiStreamState::new(&test_model());
        let mut u_out = Vec::new();
        usage_state.process_chunk_into(
            &serde_json::json!({ "usage": { "prompt_tokens": 100, "completion_tokens": 10 } }).to_string(),
            &mut u_out,
        );
        usage_state.process_chunk_into(
            &serde_json::json!({ "usage": { "prompt_tokens_details": { "cached_tokens": 40 } } }).to_string(),
            &mut u_out,
        );
        let u_done = usage_state.finish_into(&mut u_out);
        assert_eq!(u_done.usage.cache_read, 40);
        assert_eq!(u_done.usage.input, 60);
    }

    #[test]
    fn batch2_openrouter_cache_host_guard_tool_choice_and_gpt5_tokens() {
        let mut or_claude = test_model();
        or_claude.provider = "openrouter".to_string();
        or_claude.id = "anthropic/claude-sonnet-4.5".to_string();
        or_claude.base_url = "https://openrouter.ai/api/v1".to_string();
        let ctx = Context {
            system_prompt: Some("System rules".to_string()),
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("hi".to_string()),
                    timestamp: 1,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::ToolCall(ToolCall {
                        id: "c1".to_string(),
                        name: "read".to_string(),
                        arguments: serde_json::Map::new(),
                        arguments_error: None,
                        thought_signature: None,
                    })],
                    api: or_claude.api.clone(),
                    provider: or_claude.provider.clone(),
                    model: or_claude.id.clone(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: 2,
                }),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: "c1".to_string(),
                    tool_name: "read".to_string(),
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: "ok".to_string(),
                        text_signature: None,
                    })],
                    details: None,
                    is_error: false,
                    timestamp: 3,
                    duration_ms: None,
                    usage: None,
                }),
            ],
            tools: Some(vec![ToolDefinition {
                name: "read".to_string(),
                description: "read".to_string(),
                parameters: serde_json::json!({"type": "object"}),
            }]),
        };
        let req_or = build_openai_request(
            &or_claude,
            &ctx,
            &StreamOptions {
                tool_choice: Some(ToolChoice::None),
                ..Default::default()
            },
        );
        assert!(req_or["tools"][0]["cache_control"].is_object());
        assert!(req_or["messages"][3]["content"][0]["cache_control"].is_object());
        assert_eq!(req_or["tool_choice"], "none");

        let mut proxy_gpt5 = test_model();
        proxy_gpt5.id = "gpt-5".to_string();
        proxy_gpt5.reasoning = false;
        proxy_gpt5.base_url = "https://proxy.example.com/v1".to_string();
        proxy_gpt5.compat = Some(ModelCompat {
            supports_long_cache_retention: Some(true),
            ..Default::default()
        });
        let req_proxy = build_openai_request(
            &proxy_gpt5,
            &ctx,
            &StreamOptions {
                cache_retention: Some(CacheRetention::Long),
                max_tokens: Some(512),
                ..Default::default()
            },
        );
        assert!(req_proxy.get("prompt_cache_retention").is_none());
        assert_eq!(req_proxy["max_completion_tokens"], 512);

        // GPT-5.1/Codex effort gating, whitespace affinity fallback, and OpenRouter system cache
        let mut gpt51 = test_model();
        gpt51.id = "gpt-5.1".to_string();
        gpt51.reasoning = true;
        assert_eq!(openai_reasoning_effort_value(&gpt51, ThinkingLevel::Off).as_deref(), Some("none"));
        assert_eq!(openai_reasoning_effort_value(&gpt51, ThinkingLevel::Minimal).as_deref(), Some("low"));
        let mut codex52 = test_model();
        codex52.id = "gpt-5.2-codex".to_string();
        codex52.reasoning = true;
        assert_eq!(openai_reasoning_effort_value(&codex52, ThinkingLevel::Off), None);
        assert_eq!(openai_reasoning_effort_value(&codex52, ThinkingLevel::Minimal).as_deref(), Some("low"));
        let mut gpt5_plain = test_model();
        gpt5_plain.id = "gpt-5".to_string();
        gpt5_plain.reasoning = true;
        assert_eq!(openai_reasoning_effort_value(&gpt5_plain, ThinkingLevel::Minimal).as_deref(), Some("minimal"));

        let req_affinity = build_openai_request(
            &test_model(),
            &ctx,
            &StreamOptions {
                cache_affinity_id: Some("   ".to_string()),
                session_id: Some("sess-fallback".to_string()),
                ..Default::default()
            },
        );
        assert!(req_affinity["prompt_cache_key"].as_str().is_some_and(|s| !s.is_empty()));

        let ctx_mid_sys = Context {
            system_prompt: Some("Lead sys".to_string()),
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("u".to_string()),
                    timestamp: 1,
                }),
                Message::System(SystemMessage {
                    content: "Mid sys".to_string(),
                    timestamp: 2,
                }),
                Message::System(SystemMessage {
                    content: "   ".to_string(),
                    timestamp: 3,
                }),
            ],
            tools: None,
        };
        let req_or_sys = build_openai_request(&or_claude, &ctx_mid_sys, &StreamOptions::default());
        assert!(req_or_sys["messages"][0]["content"][0]["cache_control"].is_object());
        assert_eq!(req_or_sys["messages"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn review_fixes_openrouter_merge_null_fallbacks_developer_host_and_object_args() {
        // 1. OpenRouter multi-chunk reasoning_details merges by (type, index) + handles JSON null fallbacks
        let or_model = crate::catalog::resolve_model("openrouter", Some("anthropic/claude-sonnet-5.5")).unwrap();
        let mut st = OpenAiStreamState::new(&or_model);
        let mut events = Vec::new();
        st.process_chunk_into(
            &serde_json::json!({
                "choices": [{ "delta": {
                    "reasoning_content": null,
                    "reasoning": "",
                    "reasoning_details": [{ "type": "reasoning.text", "index": 0, "text": "Step 1 " }]
                } }]
            }).to_string(),
            &mut events,
        );
        st.process_chunk_into(
            &serde_json::json!({
                "choices": [{ "delta": {
                    "reasoning_details": [{ "type": "reasoning.text", "index": 0, "text": "done", "signature": "sig_final" }]
                } }]
            }).to_string(),
            &mut events,
        );
        st.process_chunk_into(
            &serde_json::json!({
                "choices": [{
                    "delta": { "content": "ok", "tool_calls": [{ "index": 0, "id": "call_1", "function": { "name": "read", "arguments": { "path": "a.rs" } } }] },
                    "finish_reason": "tool_calls"
                }]
            }).to_string(),
            &mut events,
        );
        let msg = st.finish_into(&mut events);
        let sig_val: Vec<serde_json::Value> = match &msg.content[0] {
            AssistantContentBlock::Thinking(th) => serde_json::from_str(th.thinking_signature.as_deref().unwrap()).unwrap(),
            other => panic!("expected thinking, got {other:?}"),
        };
        assert_eq!(sig_val.len(), 1);
        assert_eq!(sig_val[0]["text"], "Step 1 done");
        assert_eq!(sig_val[0]["signature"], "sig_final");

        // Replay skips duplicate reasoning_content when reasoning_details present
        let ctx_replay = Context {
            system_prompt: None,
            messages: vec![Message::Assistant(msg.clone())],
            tools: None,
        };
        let req_or = build_openai_request(&or_model, &ctx_replay, &StreamOptions::default());
        assert_eq!(req_or["messages"][0]["reasoning_details"].as_array().unwrap().len(), 1);
        assert!(req_or["messages"][0].get("reasoning_content").is_none());

        // 2. Object-typed arguments on active tool call use replace instead of concat
        let mut st_obj = OpenAiStreamState::new(&test_model());
        let mut ev_obj = Vec::new();
        st_obj.process_chunk_into(
            &serde_json::json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "read", "arguments": {}}}]}}]}).to_string(),
            &mut ev_obj,
        );
        st_obj.process_chunk_into(
            &serde_json::json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": {"path": "b.rs"}}}]}, "finish_reason": "tool_calls"}]}).to_string(),
            &mut ev_obj,
        );
        let obj_msg = st_obj.finish_into(&mut ev_obj);
        match &obj_msg.content[0] {
            AssistantContentBlock::ToolCall(tc) => {
                assert!(tc.arguments_error.is_none());
                assert_eq!(tc.arguments.get("path"), Some(&serde_json::json!("b.rs")));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }

        // 3. Official OpenAI reasoning emits developer role, custom proxy does not
        let mut oa = test_model();
        oa.id = "o3".to_string();
        oa.reasoning = true;
        let ctx_sys = Context { system_prompt: Some("rules".to_string()), messages: vec![], tools: None };
        assert_eq!(build_openai_request(&oa, &ctx_sys, &StreamOptions::default())["messages"][0]["role"], "developer");
        oa.base_url = "http://localhost:11434/v1".to_string();
        assert_eq!(build_openai_request(&oa, &ctx_sys, &StreamOptions::default())["messages"][0]["role"], "system");

        // 4. grok-3-mini maps Medium to high
        let grok_mini = crate::catalog::resolve_model("xai", Some("grok-3-mini")).unwrap();
        let req_grok = build_openai_request(
            &grok_mini,
            &Context::default(),
            &StreamOptions { reasoning: Some(ThinkingLevel::Medium), ..Default::default() },
        );
        assert_eq!(req_grok["reasoning_effort"], "high");

        // 5. GPT-5.2 Max stays xhigh (does not downgrade to high), GPT-5.0 Minimal maps to minimal
        let mut gpt52 = test_model();
        gpt52.id = "gpt-5.2".to_string();
        gpt52.reasoning = true;
        assert_eq!(openai_reasoning_effort_value(&gpt52, ThinkingLevel::Max).as_deref(), Some("xhigh"));
        let mut gpt50 = test_model();
        gpt50.id = "gpt-5.0".to_string();
        gpt50.reasoning = true;
        assert_eq!(openai_reasoning_effort_value(&gpt50, ThinkingLevel::Minimal).as_deref(), Some("minimal"));

        // 6. Empty string finish_reason does not mark stream terminal prematurely
        let mut st_empty_fr = OpenAiStreamState::new(&test_model());
        let mut ev_empty_fr = Vec::new();
        st_empty_fr.process_chunk_into(
            &serde_json::json!({"choices":[{"delta":{"content":"hi"},"finish_reason":""}]}).to_string(),
            &mut ev_empty_fr,
        );
        assert!(!st_empty_fr.received_terminal);
    }

    #[test]
    fn openai_late_tool_id_indexless_routing_and_encrypted_reasoning_details() {
        // 1. Late-arriving real ID updates synthesized ID without collision or split
        let mut st_late = OpenAiStreamState::new(&test_model());
        let mut ev_late = Vec::new();
        st_late.process_chunk_into(
            &serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"read","arguments":"{\"path\":"}}]}}]}).to_string(),
            &mut ev_late,
        );
        st_late.process_chunk_into(
            &serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_real_1","function":{"arguments":"\"a.rs\"}"}}]}}]}).to_string(),
            &mut ev_late,
        );
        let msg_late = st_late.finish_into(&mut ev_late);
        assert_eq!(msg_late.content.len(), 1);
        match &msg_late.content[0] {
            AssistantContentBlock::ToolCall(tc) => {
                assert_eq!(tc.id, "call_real_1");
                assert_eq!(tc.name, "read");
                assert_eq!(tc.arguments.get("path"), Some(&serde_json::json!("a.rs")));
                assert!(tc.arguments_error.is_none());
            }
            other => panic!("expected single ToolCall, got {other:?}"),
        }

        // 2. Two index-less/id-less tool calls with empty args or distinct names stay separate
        let mut st_multi = OpenAiStreamState::new(&test_model());
        let mut ev_multi = Vec::new();
        st_multi.process_chunk_into(
            &serde_json::json!({"choices":[{"delta":{"tool_calls":[{"function":{"name":"ping","arguments":""}},{"function":{"name":"read","arguments":"{\"x\":1}"}}]}}]}).to_string(),
            &mut ev_multi,
        );
        let msg_multi = st_multi.finish_into(&mut ev_multi);
        assert_eq!(msg_multi.content.len(), 2);

        // 3. Encrypted-only OpenRouter reasoning_details without prior Thinking block is preserved on finish
        let mut st_enc = OpenAiStreamState::new(&test_model());
        let mut ev_enc = Vec::new();
        st_enc.process_chunk_into(
            &serde_json::json!({"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.encrypted","data":"opaque-blob"}]}}]}).to_string(),
            &mut ev_enc,
        );
        let msg_enc = st_enc.finish_into(&mut ev_enc);
        assert_eq!(msg_enc.content.len(), 1);
        match &msg_enc.content[0] {
            AssistantContentBlock::Thinking(th) => {
                assert_eq!(th.redacted, Some(true));
                assert!(th.thinking_signature.as_deref().unwrap_or("").contains("opaque-blob"));
            }
            other => panic!("expected redacted Thinking block, got {other:?}"),
        }
    }

    fn make_openrouter_reasoning_ctx(model: &Model) -> Context {
        Context {
            system_prompt: None,
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("q1".to_string()),
                    timestamp: 1,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContentBlock::Thinking(ThinkingContent {
                            thinking: "old thought".to_string(),
                            thinking_signature: Some(
                                r#"[{"type":"reasoning.text","text":"old"}]"#.to_string(),
                            ),
                            redacted: None,
                        }),
                        AssistantContentBlock::Text(TextContent {
                            text: "a1".to_string(),
                            text_signature: None,
                        }),
                    ],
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
                    content: UserContent::Text("q2".to_string()),
                    timestamp: 3,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContentBlock::Thinking(ThinkingContent {
                            thinking: "new thought".to_string(),
                            thinking_signature: Some(
                                r#"[{"type":"reasoning.text","text":"new"}]"#.to_string(),
                            ),
                            redacted: None,
                        }),
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: "call_1".to_string(),
                            name: "read".to_string(),
                            arguments: serde_json::Map::new(),
                            arguments_error: None,
                            thought_signature: None,
                        }),
                    ],
                    api: model.api.clone(),
                    provider: model.provider.clone(),
                    model: model.id.clone(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: 4,
                }),
            ],
            tools: None,
        }
    }

    #[test]
    fn openrouter_deepseek_omits_historical_reasoning_details_outside_active_turn() {
        for model_id in [
            "deepseek/deepseek-r1",
            "qwen/qwen3-235b-a22b",
            "moonshotai/kimi-k2-thinking",
        ] {
            let mut model = test_model();
            model.provider = "openrouter".to_string();
            model.id = model_id.to_string();
            model.base_url = "https://openrouter.ai/api/v1".to_string();
            model.reasoning = true;

            let ctx = make_openrouter_reasoning_ctx(&model);
            let req = build_openai_request(&model, &ctx, &StreamOptions::default());

            assert!(
                req["messages"][1].get("reasoning_details").is_none(),
                "{model_id}: historical assistant turn must omit reasoning_details: {}",
                req["messages"][1]
            );
            assert!(
                req["messages"][3]["reasoning_details"].is_array(),
                "{model_id}: active-turn assistant message must keep reasoning_details: {}",
                req["messages"][3]
            );
        }
    }

    #[test]
    fn openrouter_anthropic_and_gemini3_preserve_historical_reasoning_details_across_turns() {
        for model_id in ["anthropic/claude-sonnet-4", "google/gemini-3-pro-preview"] {
            let mut model = test_model();
            model.provider = "openrouter".to_string();
            model.id = model_id.to_string();
            model.base_url = "https://openrouter.ai/api/v1".to_string();
            model.reasoning = true;

            let ctx = make_openrouter_reasoning_ctx(&model);
            let req = build_openai_request(&model, &ctx, &StreamOptions::default());

            assert!(
                req["messages"][1]["reasoning_details"].is_array(),
                "{model_id}: historical assistant turn must retain reasoning_details: {}",
                req["messages"][1]
            );
            assert!(
                req["messages"][3]["reasoning_details"].is_array(),
                "{model_id}: active-turn assistant message must retain reasoning_details: {}",
                req["messages"][3]
            );
        }
    }

    fn count_cache_control_blocks(val: &serde_json::Value) -> usize {
        match val {
            serde_json::Value::Object(map) => {
                usize::from(map.contains_key("cache_control"))
                    + map.values().map(count_cache_control_blocks).sum::<usize>()
            }
            serde_json::Value::Array(arr) => arr.iter().map(count_cache_control_blocks).sum(),
            _ => 0,
        }
    }

    #[test]
    fn openrouter_anthropic_compaction_keeps_cache_control_on_static_system_prompt() {
        let mut model = test_model();
        model.provider = "openrouter".to_string();
        model.id = "anthropic/claude-sonnet-4".to_string();
        model.base_url = "https://openrouter.ai/api/v1".to_string();

        let ctx = Context {
            system_prompt: Some("static prompt".to_string()),
            messages: vec![
                Message::System(SystemMessage {
                    content: "compaction summary".to_string(),
                    timestamp: 1,
                }),
                Message::User(UserMessage {
                    content: UserContent::Text("u1".to_string()),
                    timestamp: 2,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::Text(TextContent {
                        text: "a1".to_string(),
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
                Message::User(UserMessage {
                    content: UserContent::Text("u2".to_string()),
                    timestamp: 4,
                }),
            ],
            tools: Some(vec![ToolDefinition {
                name: "read".to_string(),
                description: "read".to_string(),
                parameters: serde_json::json!({"type": "object"}),
            }]),
        };

        let req = build_openai_request(
            &model,
            &ctx,
            &StreamOptions {
                cache_retention: Some(CacheRetention::Short),
                ..Default::default()
            },
        );

        assert!(
            req["messages"][0]["content"][0]["cache_control"].is_object(),
            "messages[0] static system prompt must carry cache_control: {}",
            req["messages"][0]
        );
        assert_eq!(
            count_cache_control_blocks(&req["messages"][1]),
            0,
            "messages[1] compaction summary must not steal the static system breakpoint: {}",
            req["messages"][1]
        );
        let total_cc = count_cache_control_blocks(&req["tools"])
            + count_cache_control_blocks(&req["messages"]);
        assert!(
            total_cc <= 4,
            "total cache_control blocks across tools + messages must be <= 4, got {total_cc}"
        );
    }
}
