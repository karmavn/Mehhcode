//! OpenAI Chat Completions API client, request builder, and SSE event processing.

use std::collections::HashMap;

use crate::http_safety::{insert_custom_headers_protected, non_empty_trimmed, normalized_url_host};
use crate::retry::default_http_client;
use crate::sse::SseEvent;
use crate::sse_driver::{
    check_add_stream_bytes, check_new_stream_block, extract_json_arguments, flush_events,
    parse_sse_index, spawn_sse_provider_stream, SseStreamStateDriver, MAX_STREAM_CONTENT_BYTES,
};
use crate::stream::{AssistantEventSender, AssistantEventStream, LlmProvider};
use crate::streaming_json::ToolCallArgumentsStream;
use crate::transform_messages::{sanitize_and_cap_tool_call_id, short_hash, transform_messages_cow};
use crate::types::*;
use crate::unicode::sanitize_surrogates_cow;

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

pub(crate) const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

fn parse_base_url_host(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    reqwest::Url::parse(trimmed)
        .ok()
        .and_then(|u| normalized_url_host(&u))
}

pub(crate) fn is_chatgpt_oauth_host(provider: &str, base_url: &str) -> bool {
    let p = provider.trim();
    (p.eq_ignore_ascii_case("openai-chatgpt") || p.eq_ignore_ascii_case("openai-codex"))
        && matches!(
            parse_base_url_host(base_url).as_deref(),
            Some("chatgpt.com" | "www.chatgpt.com")
        )
}

pub(crate) fn insert_openai_headers(
    model: &Model,
    options: &StreamOptions,
    api_key: Option<&str>,
    header_map: &mut reqwest::header::HeaderMap,
) -> Result<(), String> {
    insert_affinity_headers(header_map, model, options);
    let auth_val = if let Some(key) = api_key {
        Some(
            reqwest::header::HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|e| format!("Invalid authorization header: {e}"))?,
        )
    } else {
        None
    };
    insert_custom_headers_protected(header_map, model.headers.as_ref())
        .and_then(|_| insert_custom_headers_protected(header_map, options.headers.as_ref()))?;
    if let Some(val) = auth_val {
        header_map.remove("x-api-key");
        header_map.insert(reqwest::header::AUTHORIZATION, val);
    }
    Ok(())
}

fn openai_chat_completions_url(base_url: &str) -> String {
    let path = crate::http_safety::normalized_endpoint_path(base_url, DEFAULT_OPENAI_BASE_URL);
    let host = parse_base_url_host(base_url);
    let extra: &[&str] = if path.ends_with("/chat/completions") {
        &[]
    } else if path.is_empty() && host.as_deref() == Some("api.openai.com") {
        &["v1", "chat", "completions"]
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
    fn provider_kind(&self) -> &'static str {
        "openai-completions"
    }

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
        let model = model.clone();
        let options = options.clone();
        let api_key = non_empty_trimmed(options.api_key.as_deref());
        let raw_url = openai_chat_completions_url(&model.base_url);
        let body_res = serde_json::to_vec(&build_openai_request_ref(&model, context, &options))
            .map_err(|e| format!("Failed to serialize request body: {e}"));

        spawn_sse_provider_stream(
            self.client.clone(),
            model,
            options,
            api_key,
            raw_url,
            body_res,
            insert_openai_headers,
            |model, secrets| {
                let mut state = OpenAiStreamState::new(model);
                state.set_secrets(secrets);
                state
            },
            cancel,
        )
    }
}

fn non_empty_openai_fallback_id(raw_for_hash: &str) -> String {
    let hash = short_hash(raw_for_hash);
    format!("call_{}", &hash[..hash.len().min(8)])
}

fn normalize_openai_tool_call_id(id: &str, _model: &Model) -> String {
    if id.trim().is_empty() {
        return non_empty_openai_fallback_id(id);
    }
    if let Some((raw_call_id, raw_item_id)) = id.split_once('|') {
        let call_id = sanitize_and_cap_tool_call_id(raw_call_id, usize::MAX);
        let item_id = sanitize_and_cap_tool_call_id(raw_item_id, usize::MAX);
        let combined = if call_id.is_empty() && item_id.is_empty() {
            return non_empty_openai_fallback_id(id);
        } else if call_id.is_empty() {
            item_id
        } else if item_id.is_empty() {
            call_id
        } else {
            format!("{call_id}_{item_id}")
        };
        if combined.len() <= 40 {
            return combined;
        }
        return sanitize_and_cap_tool_call_id(id, 40);
    }

    // Every provider routing through the OpenAI Completions schema enforces
    // the same 40-character sanitized id limit.
    let normalized = sanitize_and_cap_tool_call_id(id, 40);
    if normalized.is_empty() {
        non_empty_openai_fallback_id(id)
    } else {
        normalized
    }
}

fn expects_reasoning_content(model: &Model) -> bool {
    let provider = model.provider.trim();
    let id = model.id.trim().to_ascii_lowercase();
    let bare_id = id.rsplit('/').next().unwrap_or(&id);
    let is_deepseek_non_reasoning = bare_id == "deepseek-chat"
        || bare_id.starts_with("deepseek-chat-")
        || bare_id == "deepseek-coder"
        || bare_id.starts_with("deepseek-coder-");
    (provider.eq_ignore_ascii_case("deepseek") && !is_deepseek_non_reasoning)
        || bare_id == "deepseek-reasoner"
        || bare_id.starts_with("deepseek-reasoner-")
        || bare_id.starts_with("deepseek-r1")
        || bare_id.starts_with("kimi-k2-thinking")
        || bare_id.starts_with("kimi-k2.5")
        || crate::model_discovery::is_glm_reasoning_family(bare_id)
        || bare_id.starts_with("minimax-m2")
        || (model.reasoning && bare_id.starts_with("qwen3"))
}

fn supports_reasoning_effort(model: &Model) -> bool {
    let provider = model.provider.trim();
    let id = model.id.trim().to_ascii_lowercase();
    let bare_id = id.rsplit('/').next().unwrap_or(&id);
    provider.eq_ignore_ascii_case("openai")
        || provider.eq_ignore_ascii_case("openai-responses")
        || provider.eq_ignore_ascii_case("openai-codex")
        || provider.eq_ignore_ascii_case("openai-chatgpt")
        || provider.eq_ignore_ascii_case("opencode")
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

fn derive_affinity_cache_key(options: &StreamOptions) -> Option<String> {
    non_empty_trimmed(options.cache_affinity_id.as_deref())
        .or_else(|| non_empty_trimmed(options.session_id.as_deref()))
        .as_deref()
        .map(derive_prompt_cache_key)
        .filter(|k| !k.is_empty())
}

pub(crate) fn insert_affinity_headers(
    header_map: &mut reqwest::header::HeaderMap,
    model: &Model,
    options: &StreamOptions,
) {
    let Some(affinity) = derive_affinity_cache_key(options) else {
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
        .unwrap_or_else(|| {
            crate::model_discovery::claude_version_for_model(model).is_some_and(|v| v.major >= 4)
        });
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
        if let Some(mapped) = crate::types::lookup_thinking_level_map(map, level) {
            return mapped.map(|s| {
                if matches!(
                    s.to_ascii_lowercase().as_str(),
                    "off" | "none" | "disabled"
                ) {
                    "none".to_string()
                } else {
                    s.to_string()
                }
            });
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

pub(crate) fn is_openai_reasoning_model(model: &Model, bare_id_lower: &str) -> bool {
    model.reasoning || crate::model_discovery::is_openai_o_series(bare_id_lower)
}

pub(crate) fn openai_supports_temperature(
    model: &Model,
    is_reasoning: bool,
    effort_is_none: bool,
) -> bool {
    model
        .compat
        .as_ref()
        .and_then(|c| c.supports_temperature)
        .unwrap_or(!is_reasoning || effort_is_none)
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
    let host = parse_base_url_host(effective_base);
    let is_official_host = host.as_deref() == Some("api.openai.com")
        && (!raw_base.is_empty() || is_official_openai_provider(&model.provider));
    let is_chatgpt_oauth = is_chatgpt_oauth_host(&model.provider, effective_base);
    let cache_key_allowed = model
        .compat
        .as_ref()
        .and_then(|c| c.supports_prompt_cache_key)
        .unwrap_or_else(|| {
            is_official_openai_provider(&model.provider)
                && (is_official_host || is_chatgpt_oauth)
        });

    if cache_key_allowed {
        if let Some(cache_key) = derive_affinity_cache_key(options) {
            req_map.insert(
                "prompt_cache_key".to_string(),
                serde_json::Value::String(cache_key),
            );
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
        let host_allows_24h = !is_chatgpt_oauth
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

/// Formats a tool error message for OpenAI-compatible wire payloads.
///
/// Empty or whitespace-only text defaults to `"Error: tool execution failed"`,
/// while `"No result provided"` and messages already starting with `"Error:"`
/// or `"[Error]"` are preserved unchanged.
pub(crate) fn format_openai_tool_error_text(text: String) -> String {
    if text.trim().is_empty() {
        "Error: tool execution failed".to_string()
    } else if text == "No result provided"
        || text.starts_with("Error:")
        || text.starts_with("[Error]")
    {
        text
    } else {
        format!("Error: {text}")
    }
}

fn openai_image_block_json(img: &ImageContent) -> serde_json::Value {
    serde_json::json!({
        "type": "image_url",
        "image_url": {
            "url": format!("data:{};base64,{}", img.mime_type, img.data),
        },
    })
}

fn build_openai_messages(
    model: &Model,
    context: ContextRef<'_>,
    is_openrouter: bool,
    is_openrouter_anthropic: bool,
    is_openrouter_gemini3: bool,
    sys_role: &str,
) -> Vec<serde_json::Value> {
    let transformed_messages = transform_messages_cow(
        context.messages,
        model,
        Some(|id: &str, m: &Model, _a: &AssistantMessage| normalize_openai_tool_call_id(id, m)),
    );
    let mut messages: Vec<serde_json::Value> = Vec::new();

    if let Some(sys_prompt) = context.system_prompt {
        let sanitized = sanitize_surrogates_cow(sys_prompt);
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
        if !matches!(msg, Message::ToolResult(_) | Message::User(_))
            && !pending_tool_images.is_empty()
        {
            messages.push(serde_json::json!({
                "role": "user",
                "content": std::mem::take(&mut pending_tool_images),
            }));
        }
        match msg {
            Message::System(sys) => {
                let sanitized = sanitize_surrogates_cow(&sys.content);
                if !sanitized.trim().is_empty() {
                    messages.push(serde_json::json!({
                        "role": sys_role,
                        "content": sanitized,
                    }));
                }
            }
            Message::User(u) => {
                let mut json_blocks = std::mem::take(&mut pending_tool_images);
                match &u.content {
                    UserContent::Text(text) => {
                        let sanitized = sanitize_surrogates_cow(text);
                        if !sanitized.is_empty() {
                            if json_blocks.is_empty() {
                                messages.push(serde_json::json!({
                                    "role": "user",
                                    "content": sanitized,
                                }));
                                continue;
                            }
                            json_blocks.push(serde_json::json!({
                                "type": "text",
                                "text": sanitized,
                            }));
                        }
                    }
                    UserContent::Blocks(blocks) => {
                        for b in blocks {
                            match b {
                                UserContentBlock::Text(tc) => {
                                    json_blocks.push(serde_json::json!({
                                        "type": "text",
                                        "text": sanitize_surrogates_cow(&tc.text),
                                    }));
                                }
                                UserContentBlock::Image(img) => {
                                    json_blocks.push(openai_image_block_json(img));
                                }
                            }
                        }
                    }
                }
                if !json_blocks.is_empty() {
                    messages.push(serde_json::json!({
                        "role": "user",
                        "content": json_blocks,
                    }));
                }
            }
            Message::Assistant(a) => {
                let mut text_content = String::new();
                let mut has_text = false;
                let mut thinking_content = String::new();
                let mut has_thinking = false;
                let mut tool_calls = Vec::new();
                let mut openrouter_reasoning_details: Vec<serde_json::Value> = Vec::new();
                let is_same_model = a.provider.eq_ignore_ascii_case(&model.provider)
                    && a.model == model.id;

                for block in &a.content {
                    match block {
                        AssistantContentBlock::Text(tc) => {
                            if has_text {
                                text_content.push('\n');
                            }
                            text_content.push_str(&sanitize_surrogates_cow(&tc.text));
                            has_text = true;
                        }
                        AssistantContentBlock::Thinking(th) => {
                            if in_active_turn
                                && is_same_model
                                && th.redacted != Some(true)
                                && expects_reasoning_content(model)
                                && !th.thinking.is_empty()
                            {
                                if has_thinking {
                                    thinking_content.push('\n');
                                }
                                thinking_content.push_str(&sanitize_surrogates_cow(&th.thinking));
                                has_thinking = true;
                            }
                            if is_openrouter
                                && is_same_model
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

                if !has_text
                    && tool_calls.is_empty()
                    && !has_thinking
                    && openrouter_reasoning_details.is_empty()
                {
                    continue;
                }

                let mut msg_obj = serde_json::Map::new();
                msg_obj.insert("role".to_string(), serde_json::json!("assistant"));
                if has_text {
                    msg_obj.insert("content".to_string(), serde_json::json!(text_content));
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
                            text_content.push_str(&sanitize_surrogates_cow(&tc.text));
                        }
                        ToolResultContentBlock::Image(img) => {
                            has_image = true;
                            pending_tool_images.push(openai_image_block_json(img));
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
                    format_openai_tool_error_text(text_content)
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

    messages
}

fn apply_openrouter_cache_breakpoints(messages: &mut [serde_json::Value], cc: &serde_json::Value) {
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

fn build_openai_tools_and_choice(
    req_map: &mut serde_json::Map<String, serde_json::Value>,
    model: &Model,
    tools: Option<&[ToolDefinition]>,
    options: &StreamOptions,
    openrouter_cc: Option<&serde_json::Value>,
) {
    let Some(tools) = tools.filter(|t| !t.is_empty()) else {
        return;
    };
    let mut tool_vals: Vec<serde_json::Value> = tools
        .iter()
        .map(|t| {
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": format_description_with_input_examples(&t.description, &t.input_examples),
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
        if let Some(cc) = openrouter_cc {
            if let Some(last_obj) = tool_vals.last_mut().and_then(|v| v.as_object_mut()) {
                last_obj.insert("cache_control".to_string(), cc.clone());
            }
        }
    }
    req_map.insert("tools".to_string(), serde_json::Value::Array(tool_vals));
    match options.tool_choice {
        Some(ToolChoice::Auto) => {
            req_map.insert("tool_choice".to_string(), serde_json::json!("auto"));
        }
        Some(ToolChoice::None) => {
            req_map.insert("tool_choice".to_string(), serde_json::json!("none"));
        }
        Some(ToolChoice::Required) => {
            req_map.insert("tool_choice".to_string(), serde_json::json!("required"));
        }
        Some(ToolChoice::Tool(ref name)) => {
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

/// Builds the JSON request payload for OpenAI Chat Completions API.
#[cfg(test)]
fn build_openai_request(
    model: &Model,
    context: &Context,
    options: &StreamOptions,
) -> serde_json::Value {
    build_openai_request_ref(model, ContextRef::from(context), options)
}

pub(crate) fn build_openai_request_ref(
    model: &Model,
    context: ContextRef<'_>,
    options: &StreamOptions,
) -> serde_json::Value {
    let prov_lower = model.provider.trim().to_ascii_lowercase();
    let normalized_id = model.id.trim().to_ascii_lowercase();
    let bare_id_lower = normalized_id.rsplit('/').next().unwrap_or(&normalized_id);
    let is_openrouter = prov_lower == "openrouter";
    let is_openrouter_anthropic = is_openrouter && normalized_id.starts_with("anthropic/");
    let is_openrouter_gemini3 = is_openrouter && normalized_id.starts_with("google/gemini-3");
    let is_reasoning = is_openai_reasoning_model(model, bare_id_lower);
    let openai_host_ok = model.base_url.trim().is_empty()
        || matches!(
            parse_base_url_host(&model.base_url).as_deref(),
            Some("api.openai.com" | "chatgpt.com" | "www.chatgpt.com")
        );
    let use_developer_role =
        is_reasoning && is_official_openai_provider(&prov_lower) && openai_host_ok;
    let sys_role = if use_developer_role {
        "developer"
    } else {
        "system"
    };

    let mut messages = build_openai_messages(
        model,
        context,
        is_openrouter,
        is_openrouter_anthropic,
        is_openrouter_gemini3,
        sys_role,
    );

    let openrouter_cc = openrouter_anthropic_cache_control(model, options);
    if let Some(ref cc) = openrouter_cc {
        apply_openrouter_cache_breakpoints(&mut messages, cc);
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

    build_openai_tools_and_choice(
        &mut req_map,
        model,
        context.tools,
        options,
        openrouter_cc.as_ref(),
    );

    let is_gpt5_or_codex = bare_id_lower == "codex"
        || bare_id_lower.starts_with("codex-")
        || crate::model_discovery::parse_openai_gpt_version(bare_id_lower)
            .is_some_and(|(maj, _)| maj >= 5);
    let use_max_completion_tokens = matches!(
        prov_lower.as_str(),
        "openai" | "openai-responses" | "openai-codex" | "openai-chatgpt" | "opencode"
    ) || crate::model_discovery::is_openai_o_series(bare_id_lower);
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

    let mut effort_is_none = false;
    if is_reasoning {
        if let Some(level) = options.reasoning {
            let mapped_level = resolve_mapped_thinking_level(model, level);
            let suppressed_by_map = model
                .thinking_level_map
                .as_ref()
                .and_then(|m| crate::types::lookup_thinking_level_map(m, level))
                == Some(None);
            if suppressed_by_map {
                // Explicitly suppressed by thinking_level_map[level] = null or blank.
            } else if mapped_level == Some(ThinkingLevel::Off) && is_openrouter {
                req_map.insert(
                    "reasoning".to_string(),
                    serde_json::json!({ "enabled": false }),
                );
                effort_is_none = true;
            } else if let Some(effort) = openai_reasoning_effort_value(model, level) {
                if is_openrouter {
                    effort_is_none = effort.eq_ignore_ascii_case("none");
                    let or_effort = if effort.eq_ignore_ascii_case("max") {
                        "xhigh"
                    } else {
                        effort.as_str()
                    };
                    req_map.insert(
                        "reasoning".to_string(),
                        serde_json::json!({ "effort": or_effort }),
                    );
                } else if supports_reasoning_effort(model) {
                    effort_is_none = effort.eq_ignore_ascii_case("none");
                    req_map.insert("reasoning_effort".to_string(), serde_json::json!(effort));
                }
            }
        }
    }

    if openai_supports_temperature(model, is_reasoning, effort_is_none) {
        if let Some(temp) = options.temperature {
            req_map.insert("temperature".to_string(), serde_json::json!(temp));
        }
    }

    apply_openai_cache_params(&mut req_map, model, options, DEFAULT_OPENAI_BASE_URL);

    serde_json::Value::Object(req_map)
}

/// Tracks JSON brace/bracket/string balance incrementally so tool-call deltas
/// without `index`/`id` can detect incomplete arguments in O(delta) time.
#[derive(Default)]
struct JsonBalanceTracker {
    started: bool,
    depth: usize,
    in_string: bool,
    escaped: bool,
}

impl JsonBalanceTracker {
    fn push(&mut self, chunk: &str) {
        for b in chunk.bytes() {
            if self.in_string {
                if self.escaped {
                    self.escaped = false;
                } else if b == b'\\' {
                    self.escaped = true;
                } else if b == b'"' {
                    self.in_string = false;
                }
            } else {
                match b {
                    b'"' => {
                        self.started = true;
                        self.in_string = true;
                    }
                    b'{' | b'[' => {
                        self.started = true;
                        self.depth += 1;
                    }
                    b'}' | b']' => {
                        self.depth = self.depth.saturating_sub(1);
                    }
                    _ => {}
                }
            }
        }
    }

    fn reset_and_push(&mut self, chunk: &str) {
        *self = Self::default();
        self.push(chunk);
    }

    fn is_incomplete(&self) -> bool {
        !self.started || self.in_string || self.depth > 0
    }
}

/// Internal struct tracking a streaming tool call being assembled.
struct ActiveToolCall {
    content_index: usize,
    id: String,
    id_is_generated: bool,
    name: String,
    stream: ToolCallArgumentsStream,
    balance: JsonBalanceTracker,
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
            let Some(et) = ex_obj.get("type").and_then(|v| v.as_str()) else {
                return false;
            };
            let Some(it) = inc_type else {
                return false;
            };
            if et != it {
                return false;
            }
            let ex_idx = ex_obj.get("index").and_then(|v| v.as_u64());
            let ex_id = ex_obj
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            match (ex_idx, inc_idx, ex_id, inc_id) {
                (Some(ei), Some(ii), Some(eid), Some(iid)) => ei == ii && eid == iid,
                (Some(ei), Some(ii), _, _) => ei == ii && (ex_id.is_none() || inc_id.is_none()),
                (None, None, Some(eid), Some(iid)) => eid == iid,
                (None, None, None, None) => it != "reasoning.encrypted",
                _ => false,
            }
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

fn json_value_content_bytes(v: &serde_json::Value) -> usize {
    match v {
        serde_json::Value::String(s) => s.len(),
        serde_json::Value::Array(a) => a
            .iter()
            .fold(0usize, |acc, item| acc.saturating_add(json_value_content_bytes(item))),
        serde_json::Value::Object(m) => m.iter().fold(0usize, |acc, (k, val)| {
            acc.saturating_add(k.len())
                .saturating_add(json_value_content_bytes(val))
        }),
        _ => 8,
    }
}

/// Streaming state machine processing OpenAI SSE chunks.
pub struct OpenAiStreamState {
    model: Model,
    output: AssistantMessage,
    started: bool,
    done: bool,
    received_terminal: bool,
    saw_content_filter: bool,
    active_thinking_index: Option<usize>,
    active_reasoning_details: Vec<serde_json::Value>,
    last_thinking_reasoning_details: Option<(usize, Vec<serde_json::Value>)>,
    accumulated_content_bytes: usize,
    active_text_index: Option<usize>,
    tool_calls_by_index: HashMap<usize, ActiveToolCall>,
    raw_prompt_tokens: Option<u64>,
    secrets: Vec<String>,
    refusal_buffer: String,
    saw_input_usage: bool,
    saw_output_usage: bool,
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
            saw_content_filter: false,
            active_thinking_index: None,
            active_reasoning_details: Vec::new(),
            last_thinking_reasoning_details: None,
            accumulated_content_bytes: 0,
            active_text_index: None,
            tool_calls_by_index: HashMap::new(),
            raw_prompt_tokens: None,
            secrets: Vec::new(),
            refusal_buffer: String::new(),
            saw_input_usage: false,
            saw_output_usage: false,
        }
    }

    fn ensure_started(&mut self, out: &mut Vec<AssistantMessageEvent>) {
        if !self.started {
            self.started = true;
            out.push(AssistantMessageEvent::Start {
                partial: self.output.clone(),
            });
        }
    }

    fn flush_active_text(&mut self, out: &mut Vec<AssistantMessageEvent>) {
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
    }

    fn flush_last_thinking_signature(&mut self) {
        let Some((idx, details)) = self.last_thinking_reasoning_details.take() else {
            return;
        };
        if details.is_empty() {
            return;
        }
        if let Ok(serialized) = serde_json::to_string(&details) {
            if serialized.len() > MAX_STREAM_CONTENT_BYTES {
                if !self.output.stop_reason.is_terminal_failure() {
                    self.received_terminal = true;
                    self.mark_error(
                        "SSE stream exceeded maximum accumulated content size (16 MiB)",
                    );
                }
                return;
            }
            if let Some(AssistantContentBlock::Thinking(tc)) = self.output.content.get_mut(idx) {
                tc.thinking_signature = Some(serialized);
            }
        }
    }

    fn merge_details_into_last_thinking(&mut self) -> bool {
        if self.active_reasoning_details.is_empty() {
            return false;
        }
        let Some(last_idx) = self
            .output
            .content
            .iter()
            .rposition(|b| matches!(b, AssistantContentBlock::Thinking(_)))
        else {
            return false;
        };
        let incoming = std::mem::take(&mut self.active_reasoning_details);
        let same_idx = matches!(
            self.last_thinking_reasoning_details,
            Some((stored_idx, _)) if stored_idx == last_idx
        );
        if same_idx {
            if let Some((_, ref mut combined)) = self.last_thinking_reasoning_details {
                merge_openrouter_reasoning_details(combined, &incoming);
            }
            return true;
        }
        self.flush_last_thinking_signature();
        self.last_thinking_reasoning_details = Some((last_idx, incoming));
        true
    }

    fn finalize_active_tool_call(
        &mut self,
        active: ActiveToolCall,
        out: &mut Vec<AssistantMessageEvent>,
    ) {
        let (final_args, args_err) = active.stream.finish();
        let tool_call = if let Some(AssistantContentBlock::ToolCall(tc)) =
            self.output.content.get_mut(active.content_index)
        {
            tc.arguments = final_args;
            tc.arguments_error = args_err;
            tc.clone()
        } else {
            ToolCall {
                id: active.id,
                name: active.name,
                arguments: final_args,
                arguments_error: args_err,
                thought_signature: None,
            }
        };
        out.push(AssistantMessageEvent::ToolCallEnd {
            content_index: active.content_index,
            tool_call,
            partial: self.output.clone(),
        });
    }

    fn append_text_delta(&mut self, text: &str, out: &mut Vec<AssistantMessageEvent>) -> bool {
        self.flush_active_thinking(out);
        if !self.flush_pending_reasoning_details(out) {
            return false;
        }
        if let Err(msg) = check_add_stream_bytes(&mut self.accumulated_content_bytes, text.len()) {
            self.received_terminal = true;
            self.mark_error(msg);
            return false;
        }

        let content_index = match self.active_text_index {
            Some(idx) => idx,
            None => {
                if let Err(msg) = check_new_stream_block(
                    self.output.content.len(),
                    self.tool_calls_by_index.len(),
                ) {
                    self.received_terminal = true;
                    self.mark_error(msg);
                    return false;
                }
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
        if let Some(AssistantContentBlock::Text(tc)) = self.output.content.get_mut(content_index) {
            tc.text.push_str(text);
        }
        out.push(AssistantMessageEvent::TextDelta {
            content_index,
            delta: text.to_string(),
            partial: self.output.metadata_clone(),
        });
        true
    }

    fn flush_active_thinking(&mut self, out: &mut Vec<AssistantMessageEvent>) {
        if let Some(thinking_idx) = self.active_thinking_index.take() {
            let pending_details = std::mem::take(&mut self.active_reasoning_details);
            if !pending_details.is_empty() {
                let same_idx = matches!(
                    self.last_thinking_reasoning_details,
                    Some((stored_idx, _)) if stored_idx == thinking_idx
                );
                if same_idx {
                    if let Some((_, ref mut combined)) = self.last_thinking_reasoning_details {
                        merge_openrouter_reasoning_details(combined, &pending_details);
                    }
                } else {
                    self.flush_last_thinking_signature();
                    self.last_thinking_reasoning_details = Some((thinking_idx, pending_details));
                }
            }
            let thinking_content = if let Some(AssistantContentBlock::Thinking(tc)) =
                self.output.content.get(thinking_idx)
            {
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

    fn flush_pending_reasoning_details(&mut self, out: &mut Vec<AssistantMessageEvent>) -> bool {
        if self.active_reasoning_details.is_empty() || self.active_thinking_index.is_some() {
            return true;
        }
        if self.merge_details_into_last_thinking() {
            return !self.received_terminal || self.output.stop_reason != StopReason::Error;
        }
        if let Err(msg) =
            check_new_stream_block(self.output.content.len(), self.tool_calls_by_index.len())
        {
            self.received_terminal = true;
            self.mark_error(msg);
            return false;
        }
        let pending = std::mem::take(&mut self.active_reasoning_details);
        self.flush_last_thinking_signature();
        self.output
            .content
            .push(AssistantContentBlock::Thinking(ThinkingContent {
                thinking: String::new(),
                thinking_signature: None,
                redacted: Some(true),
            }));
        let content_index = self.output.content.len() - 1;
        self.last_thinking_reasoning_details = Some((content_index, pending));
        out.push(AssistantMessageEvent::ThinkingStart {
            content_index,
            partial: self.output.clone(),
        });
        out.push(AssistantMessageEvent::ThinkingEnd {
            content_index,
            content: String::new(),
            partial: self.output.clone(),
        });
        true
    }

    fn update_usage(&mut self, usage: &serde_json::Value) {
        let raw_details = usage.get("prompt_tokens_details");
        let details = raw_details.filter(|d| d.is_object());
        let maybe_cached = details
            .and_then(|d| d.get("cached_tokens"))
            .and_then(|v| v.as_u64())
            .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(|v| v.as_u64()));
        let maybe_cache_write = details
            .and_then(|d| d.get("cache_write_tokens"))
            .and_then(|v| v.as_u64());
        // OpenAI's prompt_tokens already includes cached_tokens (and cache_write_tokens on
        // OpenRouter). Bill the non-cached portion at the input rate to avoid double counting.
        let mut prompt_changed = false;
        if let Some(prompt) = usage.get("prompt_tokens").and_then(|v| v.as_u64()) {
            self.saw_input_usage = true;
            prompt_changed = self.raw_prompt_tokens.is_some_and(|prev| prev != prompt);
            self.raw_prompt_tokens = Some(prompt);
        }
        let clear_details = prompt_changed || raw_details.is_some();
        if let Some(cw) = maybe_cache_write {
            self.output.usage.cache_write = cw;
        } else if clear_details {
            // A revised prompt_tokens total or details object (including null) that omits
            // cache_write_tokens must not keep subtracting a stale count from an earlier chunk.
            self.output.usage.cache_write = 0;
        }
        if let Some(cached) = maybe_cached {
            self.output.usage.cache_read = cached;
        } else if clear_details {
            self.output.usage.cache_read = 0;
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
            self.saw_output_usage = true;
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

    fn process_tool_call_deltas(
        &mut self,
        tool_calls: &[serde_json::Value],
        out: &mut Vec<AssistantMessageEvent>,
    ) -> bool {
        self.flush_active_thinking(out);
        if !self.flush_pending_reasoning_details(out) {
            return false;
        }
        self.flush_active_text(out);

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
            let idx = if let Some(explicit_idx) = parse_sse_index(tc_chunk, "index") {
                explicit_idx
            } else if let Some(id) = id_opt {
                self.tool_calls_by_index
                    .iter()
                    .find_map(|(&k, active)| (active.id == id).then_some(k))
                    .unwrap_or_else(|| {
                        let preferred = self
                            .tool_calls_by_index
                            .keys()
                            .max()
                            .copied()
                            .and_then(|m| m.checked_add(1));
                        preferred.unwrap_or_else(|| {
                            (0..=usize::MAX)
                                .find(|k| !self.tool_calls_by_index.contains_key(k))
                                .unwrap_or(0)
                        })
                    })
            } else if let Some(name) = name_opt {
                if let Some((&last_idx, active)) =
                    self.tool_calls_by_index.iter().max_by_key(|(&k, _)| k)
                {
                    if !seen_indices_in_chunk.contains(&last_idx)
                        && active.id_is_generated
                        && active.name == name
                        && !active.stream.has_overflowed()
                        && active.balance.is_incomplete()
                    {
                        last_idx
                    } else {
                        last_idx.checked_add(1).unwrap_or_else(|| {
                            (0..=usize::MAX)
                                .find(|k| !self.tool_calls_by_index.contains_key(k))
                                .unwrap_or(0)
                        })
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
                    self.finalize_active_tool_call(prev, out);
                }
            }

            let extracted_args =
                extract_json_arguments(tc_chunk.get("function").and_then(|f| f.get("arguments")));
            let (content_index, emit_delta) =
                if let Some(active) = self.tool_calls_by_index.get_mut(&idx) {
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
                    if let Some(name) = name_opt {
                        if active.name.is_empty() {
                            active.name = name.to_string();
                            if let Some(AssistantContentBlock::ToolCall(tc)) =
                                self.output.content.get_mut(active.content_index)
                            {
                                tc.name = active.name.clone();
                            }
                        }
                    }
                    let emit = match extracted_args {
                        Some((delta, true)) => {
                            if active.stream.has_overflowed() {
                                String::new()
                            } else {
                                let suffix = if delta.starts_with(active.stream.text()) {
                                    delta[active.stream.text().len()..].to_string()
                                } else {
                                    String::new()
                                };
                                active.stream.replace(&delta);
                                active.balance.reset_and_push(&delta);
                                suffix
                            }
                        }
                        Some((delta, false)) => {
                            if active.stream.has_overflowed() {
                                String::new()
                            } else {
                                active.stream.push(&delta);
                                active.balance.push(&delta);
                                if active.stream.has_overflowed() {
                                    String::new()
                                } else {
                                    delta
                                }
                            }
                        }
                        None => String::new(),
                    };
                    (active.content_index, emit)
                } else {
                    if let Err(msg) = check_new_stream_block(
                        self.output.content.len(),
                        self.tool_calls_by_index.len(),
                    ) {
                        self.received_terminal = true;
                        self.mark_error(msg);
                        return false;
                    }
                    let id_is_generated = id_opt.is_none();
                    let id = id_opt
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            format!("call_{}_{}", now_ms(), self.output.content.len() + 1)
                        });
                    let name = name_opt.unwrap_or("").to_string();
                    let delta = extracted_args.map(|(s, _)| s).unwrap_or_default();

                    let mut stream = ToolCallArgumentsStream::new();
                    let mut balance = JsonBalanceTracker::default();
                    let mut emit_delta = String::new();
                    if !delta.is_empty() {
                        stream.push(&delta);
                        balance.push(&delta);
                        if !stream.has_overflowed() {
                            emit_delta = delta;
                        }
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
                            balance,
                        },
                    );
                    out.push(AssistantMessageEvent::ToolCallStart {
                        content_index,
                        partial: self.output.clone(),
                    });
                    (content_index, emit_delta)
                };

            if !emit_delta.is_empty() {
                out.push(AssistantMessageEvent::ToolCallDelta {
                    content_index,
                    delta: emit_delta,
                    partial: self.output.metadata_clone(),
                });
            }
        }
        true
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
        flush_events(sender, self.saw_input_usage, self.saw_output_usage, out);
    }

    fn process_sse_event_inner(
        &mut self,
        event_name: Option<&str>,
        data: &str,
        out: &mut Vec<AssistantMessageEvent>,
    ) {
        if self.done {
            return;
        }
        let trimmed = data.trim();
        if trimmed.is_empty() {
            if event_name == Some("error") {
                self.received_terminal = true;
                self.mark_error("OpenAI API error");
                self.finish_into_inner(out);
            }
            return;
        }
        if trimmed == "[DONE]" {
            self.received_terminal = true;
            self.finish_into_inner(out);
            return;
        }

        let json = match serde_json::from_str::<serde_json::Value>(trimmed) {
            Ok(v) => v,
            Err(e) => {
                self.received_terminal = true;
                let msg = if event_name == Some("error") {
                    trimmed.to_string()
                } else {
                    format!("Malformed OpenAI SSE JSON payload: {e}")
                };
                self.mark_error(msg);
                self.finish_into_inner(out);
                return;
            }
        };

        let err_obj = json.get("error").filter(|v| !v.is_null());
        let is_error_event = event_name == Some("error")
            || json.get("type").and_then(|v| v.as_str()) == Some("error")
            || err_obj.is_some();
        if is_error_event {
            self.received_terminal = true;
            let msg = err_obj
                .and_then(|e| {
                    e.get("message")
                        .and_then(|m| m.as_str())
                        .filter(|s| !s.is_empty())
                        .or_else(|| e.as_str().filter(|s| !s.is_empty()))
                })
                .or_else(|| {
                    json.get("message")
                        .and_then(|m| m.as_str())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("OpenAI API error");
            self.mark_error(msg);
            self.finish_into_inner(out);
            return;
        }

        if self.output.response_id.is_none() {
            if let Some(id) = json.get("id").and_then(|v| v.as_str()) {
                self.output.response_id = Some(id.to_string());
            }
        }

        if let Some(usage) = json.get("usage").filter(|u| u.is_object()) {
            self.update_usage(usage);
        }

        self.ensure_started(out);

        if let Some(choice) = json.get("choices").and_then(|c| c.get(0)) {
            let mut hit_content_filter_this_chunk = false;
            if let Some(finish_reason_str) = choice
                .get("finish_reason")
                .and_then(|r| r.as_str())
                .filter(|s| !s.is_empty())
            {
                self.received_terminal = true;
                if finish_reason_str == "content_filter" {
                    hit_content_filter_this_chunk = true;
                    if self.output.error_message.is_none() {
                        self.output.error_message =
                            Some("Provider finish_reason: content_filter".to_string());
                    }
                }
                if !self.output.stop_reason.is_terminal_failure() {
                    self.output.stop_reason = match finish_reason_str {
                        "stop" | "end" => StopReason::Stop,
                        "length" => StopReason::Length,
                        "tool_calls" | "function_call" => StopReason::ToolUse,
                        "content_filter" => StopReason::Refusal,
                        _ => StopReason::Stop,
                    };
                }
            }

            if let Some(delta) = choice.get("delta") {
                let non_empty_str = |key: &str| {
                    delta
                        .get(key)
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                };
                // 1. Reasoning content (and OpenRouter `reasoning_details` array)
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
                    let details_bytes = arr.iter().fold(0usize, |acc, item| {
                        acc.saturating_add(json_value_content_bytes(item))
                    });
                    if let Err(msg) =
                        check_add_stream_bytes(&mut self.accumulated_content_bytes, details_bytes)
                    {
                        self.received_terminal = true;
                        self.mark_error(msg);
                        self.finish_into_inner(out);
                        return;
                    }
                    merge_openrouter_reasoning_details(&mut self.active_reasoning_details, arr);
                }
                if let Some(reasoning) = effective_reasoning {
                    self.flush_active_text(out);
                    if let Err(msg) =
                        check_add_stream_bytes(&mut self.accumulated_content_bytes, reasoning.len())
                    {
                        self.received_terminal = true;
                        self.mark_error(msg);
                        self.finish_into_inner(out);
                        return;
                    }
                    let content_index = match self.active_thinking_index {
                        Some(idx) => idx,
                        None => {
                            if let Err(msg) = check_new_stream_block(
                                self.output.content.len(),
                                self.tool_calls_by_index.len(),
                            ) {
                                self.received_terminal = true;
                                self.mark_error(msg);
                                self.finish_into_inner(out);
                                return;
                            }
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
                    let _ = self.merge_details_into_last_thinking();
                    if self.output.stop_reason == StopReason::Error && !self.done {
                        self.finish_into_inner(out);
                        return;
                    }
                }

                // 2. Text / refusal content
                if !self.saw_content_filter {
                    if let Some(content) = non_empty_str("content") {
                        if !self.append_text_delta(content, out) {
                            self.finish_into_inner(out);
                            return;
                        }
                    }
                }
                if let Some(refusal) = non_empty_str("refusal") {
                    if !self.output.stop_reason.is_terminal_failure() {
                        self.output.stop_reason = StopReason::Refusal;
                    }
                    let remaining = crate::retry::MAX_ERROR_BODY_BYTES
                        .saturating_sub(self.refusal_buffer.len());
                    if remaining > 0 {
                        if refusal.len() <= remaining {
                            self.refusal_buffer.push_str(refusal);
                        } else {
                            let mut end = remaining;
                            while !refusal.is_char_boundary(end) {
                                end -= 1;
                            }
                            self.refusal_buffer.push_str(&refusal[..end]);
                        }
                    }
                }

                // 3. Tool calls
                if let Some(tool_calls) = delta
                    .get("tool_calls")
                    .and_then(|v| v.as_array())
                    .filter(|a| !a.is_empty())
                {
                    if !self.process_tool_call_deltas(tool_calls, out) {
                        self.finish_into_inner(out);
                        return;
                    }
                }
            }
            if hit_content_filter_this_chunk {
                self.saw_content_filter = true;
            }
        }
    }

    /// Processes a raw SSE data payload string and appends emitted events into `out`.
    pub fn process_chunk_into(&mut self, data: &str, out: &mut Vec<AssistantMessageEvent>) {
        self.process_sse_event_inner(None, data, out);
    }

    fn finish_into_inner(&mut self, out: &mut Vec<AssistantMessageEvent>) {
        if !self.refusal_buffer.is_empty() {
            let raw = std::mem::take(&mut self.refusal_buffer);
            if !self.output.stop_reason.is_terminal_failure()
                || self.output.stop_reason == StopReason::Refusal
            {
                crate::stream::mark_stream_status(
                    &mut self.output,
                    &self.secrets,
                    StopReason::Refusal,
                    &raw,
                );
            }
        }
        self.flush_active_thinking(out);
        let _ = self.flush_pending_reasoning_details(out);
        self.flush_last_thinking_signature();
        self.flush_active_text(out);

        let mut indices: Vec<usize> = self.tool_calls_by_index.keys().copied().collect();
        indices.sort_unstable();
        for idx in indices {
            if let Some(active) = self.tool_calls_by_index.remove(&idx) {
                self.finalize_active_tool_call(active, out);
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
    }

    /// Closes any remaining active blocks and appends the terminal completion event into `out`.
    pub fn finish_into(&mut self, out: &mut Vec<AssistantMessageEvent>) -> AssistantMessage {
        self.finish_into_inner(out);
        self.output.clone()
    }

    /// Closes any remaining active blocks and emits the terminal completion event if needed.
    pub fn finish(&mut self, sender: &AssistantEventSender) -> AssistantMessage {
        let mut out = Vec::new();
        let res = self.finish_into(&mut out);
        flush_events(sender, self.saw_input_usage, self.saw_output_usage, out);
        res
    }
}

impl SseStreamStateDriver for OpenAiStreamState {
    fn process_sse_event(&mut self, ev: &SseEvent, out: &mut Vec<AssistantMessageEvent>) {
        self.process_sse_event_inner(ev.event.as_deref(), &ev.data, out);
    }

    fn mark_error(&mut self, msg: String) {
        OpenAiStreamState::mark_error(self, msg);
    }

    fn mark_aborted(&mut self, msg: &str) {
        OpenAiStreamState::mark_aborted(self, msg);
    }

    fn finish_into(&mut self, out: &mut Vec<AssistantMessageEvent>) {
        self.finish_into_inner(out);
    }

    fn usage_presence(&self) -> (bool, bool) {
        (self.saw_input_usage, self.saw_output_usage)
    }

    fn is_done(&self) -> bool {
        self.done
    }

    fn received_terminal(&self) -> bool {
        self.received_terminal
    }

    fn premature_eof_message(&self) -> &'static str {
        "Stream ended prematurely without completion marker"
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
mod tests;
