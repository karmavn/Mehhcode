//! OpenAI Responses API client, request builder, and SSE event processing.

use std::collections::HashMap;

use crate::http_safety::non_empty_trimmed;
use crate::retry::default_http_client;
use crate::sse::SseEvent;
use crate::sse_driver::{
    check_add_stream_bytes, check_new_stream_block, extract_json_arguments, flush_events,
    parse_sse_index, spawn_sse_provider_stream, SseStreamStateDriver,
};
use crate::stream::{AssistantEventSender, AssistantEventStream, LlmProvider};
use crate::streaming_json::ToolCallArgumentsStream;
use crate::types::*;

/// Provider for the OpenAI Responses API.
pub struct OpenAiResponsesProvider {
    client: reqwest::Client,
}

impl OpenAiResponsesProvider {
    /// Creates a new OpenAI Responses provider with the given HTTP client.
    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }
}

impl Default for OpenAiResponsesProvider {
    fn default() -> Self {
        Self::new(default_http_client())
    }
}

fn openai_responses_url(base_url: &str) -> String {
    let path = crate::http_safety::normalized_endpoint_path(
        base_url,
        crate::openai::DEFAULT_OPENAI_BASE_URL,
    );
    let host = reqwest::Url::parse(base_url.trim())
        .ok()
        .and_then(|u| crate::http_safety::normalized_url_host(&u));
    let extra: &[&str] = if path.ends_with("/responses") {
        &[]
    } else if path.is_empty() && host.as_deref() == Some("api.openai.com") {
        &["v1", "responses"]
    } else {
        &["responses"]
    };
    crate::http_safety::append_endpoint_segments_preserving_query(
        base_url,
        crate::openai::DEFAULT_OPENAI_BASE_URL,
        extra,
    )
}

impl LlmProvider for OpenAiResponsesProvider {
    fn provider_kind(&self) -> &'static str {
        "openai-responses"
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
        let raw_url = openai_responses_url(&model.base_url);
        let body_res =
            serde_json::to_vec(&build_openai_responses_request_ref(&model, context, &options))
                .map_err(|e| format!("Failed to serialize request body: {e}"));

        spawn_sse_provider_stream(
            self.client.clone(),
            model,
            options,
            api_key,
            raw_url,
            body_res,
            crate::openai::insert_openai_headers,
            |model, secrets| {
                let mut state = OpenAiResponsesStreamState::new(model);
                state.set_secrets(secrets);
                state
            },
            cancel,
        )
    }
}

fn normalize_id_part(part: &str) -> String {
    let clean = crate::transform_messages::sanitize_and_cap_tool_call_id(part, 64)
        .trim_end_matches('_')
        .to_string();
    if clean.is_empty() {
        format!("call_{}", &crate::sha256_hex(part.as_bytes())[..16])
    } else {
        clean
    }
}

fn build_foreign_responses_item_id(item_id: &str) -> String {
    let normalized = format!("fc_{}", crate::transform_messages::short_hash(item_id));
    if normalized.len() > 64 {
        normalized[..64].to_string()
    } else {
        normalized
    }
}

pub fn normalize_responses_tool_call_id(
    id: &str,
    target_model: &Model,
    source: &AssistantMessage,
) -> String {
    const ALLOWED_PROVIDERS: &[&str] = &[
        "openai",
        "openai-responses",
        "openai-codex",
        "openai-chatgpt",
        "opencode",
    ];
    let target_prov = target_model.provider.trim();
    if !ALLOWED_PROVIDERS
        .iter()
        .any(|p| target_prov.eq_ignore_ascii_case(p))
    {
        return normalize_id_part(id);
    }
    let Some((call_id, item_id)) = id.split_once('|') else {
        return normalize_id_part(id);
    };
    let normalized_call_id = normalize_id_part(call_id);
    let is_foreign = !source.provider.eq_ignore_ascii_case(target_prov)
        || !source.api.eq_ignore_ascii_case(&target_model.api);
    let normalized_item_id = if is_foreign {
        build_foreign_responses_item_id(id)
    } else {
        let raw_clean = crate::transform_messages::sanitize_and_cap_tool_call_id(item_id, 64)
            .trim_end_matches('_')
            .to_string();
        if raw_clean.is_empty() {
            build_foreign_responses_item_id(id)
        } else if raw_clean.starts_with("fc_") {
            raw_clean
        } else {
            let suffix = crate::transform_messages::sanitize_and_cap_tool_call_id(item_id, 61)
                .trim_end_matches('_')
                .to_string();
            if suffix.is_empty() {
                build_foreign_responses_item_id(id)
            } else {
                format!("fc_{suffix}")
            }
        }
    };
    format!("{normalized_call_id}|{normalized_item_id}")
}

fn item_phase(item: &serde_json::Value) -> Option<&'static str> {
    match item.get("phase")?.as_str()? {
        "commentary" => Some("commentary"),
        "final_answer" => Some("final_answer"),
        _ => None,
    }
}

fn responses_phase(signature: &str) -> Option<&'static str> {
    if !signature.starts_with('{') {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(signature).ok()?;
    if value.get("v")?.as_u64()? != 1
        || value.get("id").is_some_and(|id| !id.is_string())
        || value.as_object()?.keys().any(|k| !matches!(k.as_str(), "v" | "id" | "phase"))
    {
        return None;
    }
    item_phase(&value)
}

/// Builds the JSON request payload for OpenAI Responses API.
pub fn build_openai_responses_request(
    model: &Model,
    context: &Context,
    options: &StreamOptions,
) -> serde_json::Value {
    build_openai_responses_request_ref(model, ContextRef::from(context), options)
}

pub(crate) fn build_openai_responses_request_ref(
    model: &Model,
    context: ContextRef<'_>,
    options: &StreamOptions,
) -> serde_json::Value {
    use crate::transform_messages::transform_messages_cow;
    use crate::unicode::sanitize_surrogates_cow;

    let mut instructions = String::new();
    let mut push_inst = |s: &str| {
        if !s.is_empty() {
            if !instructions.is_empty() {
                instructions.push_str("\n\n");
            }
            instructions.push_str(&sanitize_surrogates_cow(s));
        }
    };
    if let Some(sys) = context.system_prompt {
        push_inst(sys);
    }

    let transformed_messages = transform_messages_cow(
        context.messages,
        model,
        Some(|id: &str, m: &Model, a: &AssistantMessage| normalize_responses_tool_call_id(id, m, a)),
    );

    let mut input_items: Vec<serde_json::Value> = Vec::new();
    let mut has_seen_non_system = false;

    for msg in transformed_messages.iter() {
        match msg {
            Message::System(sys) => {
                if !has_seen_non_system {
                    push_inst(&sys.content);
                } else {
                    let sanitized = sanitize_surrogates_cow(&sys.content);
                    if !sanitized.trim().is_empty() {
                        input_items.push(serde_json::json!({
                            "role": "user",
                            "content": [{
                                "type": "input_text",
                                "text": format!("[System]\n{sanitized}"),
                            }],
                        }));
                    }
                }
            }
            Message::User(u) => {
                has_seen_non_system = true;
                let content: Vec<serde_json::Value> = match &u.content {
                    UserContent::Text(text) => {
                        if text.is_empty() {
                            Vec::new()
                        } else {
                            vec![serde_json::json!({
                                "type": "input_text",
                                "text": sanitize_surrogates_cow(text),
                            })]
                        }
                    }
                    UserContent::Blocks(blocks) => blocks
                        .iter()
                        .filter_map(|b| match b {
                            UserContentBlock::Text(tc) => (!tc.text.is_empty()).then(|| {
                                serde_json::json!({
                                    "type": "input_text",
                                    "text": sanitize_surrogates_cow(&tc.text),
                                })
                            }),
                            UserContentBlock::Image(img) => Some(serde_json::json!({
                                "type": "input_image",
                                "detail": "auto",
                                "image_url": format!("data:{};base64,{}", img.mime_type, img.data),
                            })),
                        })
                        .collect(),
                };
                if !content.is_empty() {
                    input_items.push(serde_json::json!({
                        "role": "user",
                        "content": content,
                    }));
                }
            }
            Message::Assistant(a) => {
                has_seen_non_system = true;
                let is_same_provider_and_api = a.provider.eq_ignore_ascii_case(&model.provider)
                    && a.api.eq_ignore_ascii_case(&model.api);
                let is_different_model = is_same_provider_and_api && a.model != model.id;

                for block in &a.content {
                    match block {
                        AssistantContentBlock::Thinking(th) => {
                            if is_same_provider_and_api && !is_different_model {
                                if let Some(sig) = &th.thinking_signature {
                                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(sig) {
                                        if val
                                            .get("encrypted_content")
                                            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
                                        {
                                            input_items.push(val);
                                        }
                                    }
                                }
                            }
                        }
                        AssistantContentBlock::Text(tc) => {
                            let mut message = serde_json::json!({
                                "type": "message",
                                "role": "assistant",
                                "content": [{
                                    "type": "output_text",
                                    "text": sanitize_surrogates_cow(&tc.text),
                                }],
                                "status": "completed",
                            });
                            if is_same_provider_and_api && !is_different_model {
                                if let Some(phase) = tc.text_signature.as_deref().and_then(responses_phase) {
                                    message["phase"] = phase.into();
                                }
                            }
                            input_items.push(message);
                        }
                        AssistantContentBlock::ToolCall(tc) => {
                            let (call_id, item_id_raw) = if let Some((c, i)) = tc.id.split_once('|') {
                                (c.to_string(), Some(i.to_string()))
                            } else {
                                (tc.id.clone(), None)
                            };

                            let mut item_id = item_id_raw;
                            if is_different_model || !item_id.as_deref().map(|id| id.starts_with("fc_")).unwrap_or(false) {
                                item_id = None;
                            }

                            let mut obj = serde_json::json!({
                                "type": "function_call",
                                "call_id": call_id,
                                "name": tc.name,
                                "arguments": serde_json::to_string(&tc.arguments)
                                    .unwrap_or_else(|_| "{}".to_string()),
                            });
                            if let Some(id) = item_id {
                                if let Some(map) = obj.as_object_mut() {
                                    map.insert("id".to_string(), serde_json::json!(id));
                                }
                            }
                            input_items.push(obj);
                        }
                    }
                }
            }
            Message::ToolResult(tr) => {
                has_seen_non_system = true;
                let call_id = if let Some((c, _)) = tr.tool_call_id.split_once('|') {
                    c
                } else {
                    &tr.tool_call_id
                };
                let has_image = tr
                    .content
                    .iter()
                    .any(|b| matches!(b, ToolResultContentBlock::Image(_)));
                let output = if has_image {
                    let first_non_empty_text_idx = tr.content.iter().position(|b| {
                        matches!(b, ToolResultContentBlock::Text(tc) if !tc.text.trim().is_empty())
                    });
                    let mut parts: Vec<serde_json::Value> = Vec::new();
                    let mut error_handled = !tr.is_error;
                    for (idx, b) in tr.content.iter().enumerate() {
                        match b {
                            ToolResultContentBlock::Text(tc) => {
                                let sanitized = sanitize_surrogates_cow(&tc.text);
                                let text = if !error_handled
                                    && first_non_empty_text_idx == Some(idx)
                                {
                                    error_handled = true;
                                    crate::openai::format_openai_tool_error_text(
                                        sanitized.into_owned(),
                                    )
                                } else {
                                    sanitized.into_owned()
                                };
                                parts.push(serde_json::json!({
                                    "type": "input_text",
                                    "text": text,
                                }));
                            }
                            ToolResultContentBlock::Image(img) => parts.push(serde_json::json!({
                                "type": "input_image",
                                "detail": "auto",
                                "image_url": format!("data:{};base64,{}", img.mime_type, img.data),
                            })),
                        }
                    }
                    if tr.is_error && !error_handled {
                        parts.insert(
                            0,
                            serde_json::json!({
                                "type": "input_text",
                                "text": crate::openai::format_openai_tool_error_text(String::new()),
                            }),
                        );
                    }
                    serde_json::Value::Array(parts)
                } else {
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
                    if tr.is_error {
                        text = crate::openai::format_openai_tool_error_text(text);
                    }
                    serde_json::Value::String(text)
                };
                input_items.push(serde_json::json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output,
                }));
            }
        }
    }

    let mut req_map = serde_json::Map::new();
    let is_codex_oauth = crate::openai::is_chatgpt_oauth_host(&model.provider, &model.base_url);

    req_map.insert("model".to_string(), serde_json::json!(model.id));
    req_map.insert("stream".to_string(), serde_json::json!(true));
    req_map.insert("store".to_string(), serde_json::json!(false));

    if !instructions.is_empty() {
        req_map.insert(
            "instructions".to_string(),
            serde_json::json!(instructions),
        );
    } else if is_codex_oauth {
        req_map.insert(
            "instructions".to_string(),
            serde_json::json!("You are a helpful coding assistant."),
        );
    }

    req_map.insert("input".to_string(), serde_json::Value::Array(input_items));

    if let Some(tools) = context.tools {
        if !tools.is_empty() {
            let strict_tools = model
                .compat
                .as_ref()
                .and_then(|c| c.supports_strict_tools)
                .unwrap_or(false);
            let tool_vals: Vec<serde_json::Value> = tools
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "type": "function",
                        "name": t.name,
                        "description": crate::types::format_description_with_input_examples(&t.description, &t.input_examples),
                        "parameters": t.parameters,
                        "strict": strict_tools,
                    })
                })
                .collect();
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
                            "name": name,
                        }),
                    );
                }
                None => {}
            }
        }
    }

    if !is_codex_oauth {
        if let Some(max_tokens) = options.max_tokens {
            req_map.insert(
                "max_output_tokens".to_string(),
                serde_json::json!(max_tokens),
            );
        }
    }

    let bare_id_lower = model.id.trim().to_ascii_lowercase();
    let bare_id_lower = bare_id_lower.rsplit('/').next().unwrap_or(&bare_id_lower);
    let is_reasoning = crate::openai::is_openai_reasoning_model(model, bare_id_lower);
    let resolved_effort = is_reasoning
        .then_some(options.reasoning)
        .flatten()
        .and_then(|level| crate::openai::openai_reasoning_effort_value(model, level));
    let effort_is_none = resolved_effort
        .as_deref()
        .is_some_and(|e| e.eq_ignore_ascii_case("none"));

    if crate::openai::openai_supports_temperature(model, is_reasoning, effort_is_none) {
        if let Some(temp) = options.temperature {
            req_map.insert("temperature".to_string(), serde_json::json!(temp));
        }
    }
    if is_reasoning {
        let suppressed_by_map = options.reasoning.is_some_and(|level| {
            model
                .thinking_level_map
                .as_ref()
                .and_then(|m| crate::types::lookup_thinking_level_map(m, level))
                == Some(None)
        });
        if !suppressed_by_map {
            let wants_summary = is_codex_oauth
                || options.thinking_display == Some(AnthropicThinkingDisplay::Summarized);
            let mut reasoning_obj = serde_json::Map::new();
            if let Some(effort) = resolved_effort.as_deref() {
                reasoning_obj.insert("effort".to_string(), serde_json::json!(effort));
            }
            if !effort_is_none && wants_summary {
                reasoning_obj.insert("summary".to_string(), serde_json::json!("auto"));
            }
            if !reasoning_obj.is_empty() {
                req_map.insert(
                    "reasoning".to_string(),
                    serde_json::Value::Object(reasoning_obj),
                );
            }
            if !effort_is_none {
                req_map.insert(
                    "include".to_string(),
                    serde_json::json!(["reasoning.encrypted_content"]),
                );
            }
        }
    }

    crate::openai::apply_openai_cache_params(
        &mut req_map,
        model,
        options,
        crate::openai::DEFAULT_OPENAI_BASE_URL,
    );

    serde_json::Value::Object(req_map)
}

enum OutputSlot {
    Thinking {
        content_index: usize,
        last_summary_index: Option<u64>,
    },
    Text {
        content_index: usize,
        id: String,
        phase: Option<&'static str>,
    },
    ToolCall {
        content_index: usize,
        stream: Box<ToolCallArgumentsStream>,
    },
}

/// Streaming state machine processing OpenAI Responses SSE chunks.
pub struct OpenAiResponsesStreamState {
    model: Model,
    output: AssistantMessage,
    started: bool,
    done: bool,
    received_terminal: bool,
    slots: HashMap<usize, OutputSlot>,
    secrets: Vec<String>,
    refusal_buffer: String,
    accumulated_content_bytes: usize,
    saw_input_usage: bool,
    saw_output_usage: bool,
    raw_input_tokens: Option<u64>,
    raw_output_tokens: Option<u64>,
    raw_total_tokens: Option<u64>,
    raw_cached_tokens: Option<u64>,
    raw_cache_write_tokens: Option<u64>,
}

impl OpenAiResponsesStreamState {
    /// Creates a new OpenAI Responses stream state.
    pub fn new(model: &Model) -> Self {
        Self {
            model: model.clone(),
            output: AssistantMessage::empty_for_model(model),
            started: false,
            done: false,
            received_terminal: false,
            slots: HashMap::new(),
            secrets: Vec::new(),
            refusal_buffer: String::new(),
            accumulated_content_bytes: 0,
            saw_input_usage: false,
            saw_output_usage: false,
            raw_input_tokens: None,
            raw_output_tokens: None,
            raw_total_tokens: None,
            raw_cached_tokens: None,
            raw_cache_write_tokens: None,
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

    fn ensure_started(&mut self, events: &mut Vec<AssistantMessageEvent>) {
        if !self.started {
            self.started = true;
            events.push(AssistantMessageEvent::Start {
                partial: self.output.clone(),
            });
        }
    }

    fn update_usage(&mut self, usage: &serde_json::Value) {
        let mut input_changed = false;
        let mut output_changed = false;
        if let Some(raw_input) = usage.get("input_tokens").and_then(|v| v.as_u64()) {
            self.saw_input_usage = true;
            input_changed = self.raw_input_tokens.is_some_and(|prev| prev != raw_input);
            self.raw_input_tokens = Some(raw_input);
        }
        if let Some(raw_output) = usage.get("output_tokens").and_then(|v| v.as_u64()) {
            self.saw_output_usage = true;
            output_changed = self.raw_output_tokens.is_some_and(|prev| prev != raw_output);
            self.raw_output_tokens = Some(raw_output);
        }
        if let Some(raw_total) = usage.get("total_tokens").and_then(|v| v.as_u64()) {
            self.raw_total_tokens = Some(raw_total);
        } else if input_changed || output_changed {
            self.raw_total_tokens = None;
        }
        let raw_details = usage.get("input_tokens_details");
        let details = raw_details.filter(|d| d.is_object());
        let clear_details = input_changed || raw_details.is_some();
        if let Some(raw_cached) = details
            .and_then(|d| d.get("cached_tokens"))
            .and_then(|v| v.as_u64())
        {
            self.raw_cached_tokens = Some(raw_cached);
        } else if clear_details {
            // A revised input_tokens total or details object that omits cached_tokens
            // must not keep subtracting a stale cached count from an earlier chunk.
            self.raw_cached_tokens = None;
        }
        if let Some(raw_cw) = details
            .and_then(|d| d.get("cache_write_tokens"))
            .and_then(|v| v.as_u64())
        {
            self.raw_cache_write_tokens = Some(raw_cw);
        } else if clear_details {
            self.raw_cache_write_tokens = None;
        }

        let input = self.raw_input_tokens.unwrap_or(0);
        let output = self.raw_output_tokens.unwrap_or(0);
        let cached = self.raw_cached_tokens.unwrap_or(0);
        let cache_write = self.raw_cache_write_tokens.unwrap_or(0);
        let total = self
            .raw_total_tokens
            .unwrap_or_else(|| input.saturating_add(output));

        self.output.usage.input = input.saturating_sub(cached.saturating_add(cache_write));
        self.output.usage.output = output;
        self.output.usage.cache_read = cached;
        self.output.usage.cache_write = cache_write;
        self.output.usage.total_tokens = total;
        self.output.usage.calculate_cost(&self.model.cost);
    }

    /// Processes a raw SSE data payload string and sends produced events.
    pub fn process_chunk(&mut self, data: &str, sender: &AssistantEventSender) {
        let mut batch = Vec::new();
        self.process_chunk_into(data, &mut batch);
        flush_events(sender, self.saw_input_usage, self.saw_output_usage, batch);
    }

    fn process_sse_event_inner(
        &mut self,
        event_name: Option<&str>,
        data: &str,
        events: &mut Vec<AssistantMessageEvent>,
    ) {
        if self.done {
            return;
        }
        let trimmed = data.trim();
        if trimmed.is_empty() {
            if event_name == Some("error") {
                self.received_terminal = true;
                self.mark_error("OpenAI Responses error");
                self.finish_into_inner(events);
            }
            return;
        }
        if trimmed == "[DONE]" {
            self.received_terminal = true;
            self.finish_into_inner(events);
            return;
        }

        let json = match serde_json::from_str::<serde_json::Value>(trimmed) {
            Ok(v) => v,
            Err(e) => {
                self.received_terminal = true;
                let msg = if event_name == Some("error") {
                    trimmed.to_string()
                } else {
                    format!("Malformed OpenAI Responses SSE JSON payload: {e}")
                };
                self.mark_error(msg);
                self.finish_into_inner(events);
                return;
            }
        };

        let json_type = json.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let ev_type = if !json_type.is_empty() {
            json_type
        } else {
            event_name.filter(|s| !s.is_empty()).unwrap_or("")
        };
        if let Some(err_val) = json.get("error").filter(|v| !v.is_null()) {
            if ev_type != "response.failed" && ev_type != "error" {
                self.received_terminal = true;
                let err_msg = err_val
                    .get("message")
                    .and_then(|m| m.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| err_val.as_str().filter(|s| !s.is_empty()))
                    .or_else(|| {
                        json.get("message")
                            .and_then(|m| m.as_str())
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or("OpenAI Responses error");
                self.mark_error(err_msg);
                self.finish_into(events);
                return;
            }
        }

        match ev_type {
            "response.created" => {
                if let Some(resp) = json.get("response") {
                    if let Some(id) = resp.get("id").and_then(|v| v.as_str()) {
                        self.output.response_id = Some(id.to_string());
                    }
                    if let Some(usage) = resp.get("usage").filter(|u| u.is_object()) {
                        self.update_usage(usage);
                    }
                }
                self.ensure_started(events);
            }
            "response.output_item.added" => {
                self.ensure_started(events);
                let output_index = parse_sse_index(&json, "output_index").unwrap_or_else(|| {
                    self.slots
                        .keys()
                        .max()
                        .copied()
                        .and_then(|m| m.checked_add(1))
                        .unwrap_or_else(|| {
                            (0..=usize::MAX)
                                .find(|k| !self.slots.contains_key(k))
                                .unwrap_or(0)
                        })
                });
                if let Some(item) = json.get("item") {
                    let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    let item_id = item
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();

                    if matches!(item_type, "reasoning" | "message" | "function_call") {
                        if let Some(prev) = self.slots.remove(&output_index) {
                            self.close_slot(prev, None, events);
                            if self.output.stop_reason == StopReason::Error && !self.done {
                                self.finish_into_inner(events);
                                return;
                            }
                        }
                        if let Err(msg) =
                            check_new_stream_block(self.output.content.len(), self.slots.len())
                        {
                            self.received_terminal = true;
                            self.mark_error(msg);
                            self.finish_into_inner(events);
                            return;
                        }
                    }

                    match item_type {
                        "reasoning" => {
                            self.output
                                .content
                                .push(AssistantContentBlock::Thinking(ThinkingContent {
                                    thinking: String::new(),
                                    thinking_signature: None,
                                    redacted: None,
                                }));
                            let content_index = self.output.content.len() - 1;
                            self.slots.insert(
                                output_index,
                                OutputSlot::Thinking {
                                    content_index,
                                    last_summary_index: None,
                                },
                            );
                            events.push(AssistantMessageEvent::ThinkingStart {
                                content_index,
                                partial: self.output.clone(),
                            });
                        }
                        "message" => {
                            self.output
                                .content
                                .push(AssistantContentBlock::Text(TextContent {
                                    text: String::new(),
                                    text_signature: None,
                                }));
                            let content_index = self.output.content.len() - 1;
                            self.slots.insert(
                                output_index,
                                OutputSlot::Text {
                                    content_index,
                                    id: item_id,
                                    phase: item_phase(item),
                                },
                            );
                            events.push(AssistantMessageEvent::TextStart {
                                content_index,
                                partial: self.output.clone(),
                            });
                        }
                        "function_call" => {
                            let call_id = item
                                .get("call_id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let name = item
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let id = if !item_id.is_empty() && !call_id.is_empty() {
                                format!("{call_id}|{item_id}")
                            } else if !call_id.is_empty() {
                                call_id
                            } else {
                                item_id
                            };
                            let tc = ToolCall {
                                id,
                                name,
                                arguments: serde_json::Map::new(),
                                arguments_error: None,
                                thought_signature: None,
                            };
                            self.output.content.push(AssistantContentBlock::ToolCall(tc));
                            let content_index = self.output.content.len() - 1;
                            self.slots.insert(
                                output_index,
                                OutputSlot::ToolCall {
                                    content_index,
                                    stream: Box::new(ToolCallArgumentsStream::new()),
                                },
                            );
                            events.push(AssistantMessageEvent::ToolCallStart {
                                content_index,
                                partial: self.output.clone(),
                            });
                        }
                        _ => {}
                    }
                }
            }
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                let Some(output_index) = parse_sse_index(&json, "output_index") else {
                    return;
                };
                let summary_index = (ev_type == "response.reasoning_summary_text.delta")
                    .then(|| json.get("summary_index").and_then(|v| v.as_u64()))
                    .flatten();
                let delta = json.get("delta").and_then(|v| v.as_str()).unwrap_or("");
                if !delta.is_empty() {
                    let slot_info = self.slots.get(&output_index).and_then(|slot| match slot {
                        OutputSlot::Thinking {
                            content_index,
                            last_summary_index,
                        } => {
                            let need_sep = matches!(
                                (summary_index, *last_summary_index),
                                (Some(curr), Some(prev)) if curr != prev
                            );
                            let has_existing = self
                                .output
                                .content
                                .get(*content_index)
                                .is_some_and(|b| match b {
                                    AssistantContentBlock::Thinking(tc) => !tc.thinking.is_empty(),
                                    _ => false,
                                });
                            Some((*content_index, need_sep && has_existing))
                        }
                        _ => None,
                    });
                    if let Some((ci, emitted_sep)) = slot_info {
                        let add_bytes = delta.len().saturating_add(if emitted_sep { 2 } else { 0 });
                        if let Err(msg) =
                            check_add_stream_bytes(&mut self.accumulated_content_bytes, add_bytes)
                        {
                            self.received_terminal = true;
                            self.mark_error(msg);
                            self.finish_into_inner(events);
                            return;
                        }
                        if let (Some(curr), Some(OutputSlot::Thinking { last_summary_index, .. })) =
                            (summary_index, self.slots.get_mut(&output_index))
                        {
                            *last_summary_index = Some(curr);
                        }
                        if let Some(AssistantContentBlock::Thinking(tc)) =
                            self.output.content.get_mut(ci)
                        {
                            if emitted_sep {
                                tc.thinking.push_str("\n\n");
                            }
                            tc.thinking.push_str(delta);
                        }
                        if emitted_sep {
                            events.push(AssistantMessageEvent::ThinkingDelta {
                                content_index: ci,
                                delta: "\n\n".to_string(),
                                partial: self.output.metadata_clone(),
                            });
                        }
                        events.push(AssistantMessageEvent::ThinkingDelta {
                            content_index: ci,
                            delta: delta.to_string(),
                            partial: self.output.metadata_clone(),
                        });
                    }
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                self.ensure_started(events);
                let Some(output_index) = parse_sse_index(&json, "output_index") else {
                    return;
                };
                let is_refusal = ev_type == "response.refusal.delta";
                let delta = json.get("delta").and_then(|v| v.as_str()).unwrap_or("");
                if !delta.is_empty() {
                    if is_refusal {
                        if !self.output.stop_reason.is_terminal_failure() {
                            self.output.stop_reason = StopReason::Refusal;
                        }
                        let remaining = crate::retry::MAX_ERROR_BODY_BYTES
                            .saturating_sub(self.refusal_buffer.len());
                        if remaining > 0 {
                            if delta.len() <= remaining {
                                self.refusal_buffer.push_str(delta);
                            } else {
                                let mut end = remaining;
                                while !delta.is_char_boundary(end) {
                                    end -= 1;
                                }
                                self.refusal_buffer.push_str(&delta[..end]);
                            }
                        }
                    } else if let Some(OutputSlot::Text { content_index, .. }) =
                        self.slots.get(&output_index)
                    {
                        let ci = *content_index;
                        if let Err(msg) =
                            check_add_stream_bytes(&mut self.accumulated_content_bytes, delta.len())
                        {
                            self.received_terminal = true;
                            self.mark_error(msg);
                            self.finish_into_inner(events);
                            return;
                        }
                        if let Some(AssistantContentBlock::Text(tc)) =
                            self.output.content.get_mut(ci)
                        {
                            tc.text.push_str(delta);
                        }
                        events.push(AssistantMessageEvent::TextDelta {
                            content_index: ci,
                            delta: delta.to_string(),
                            partial: self.output.metadata_clone(),
                        });
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                self.ensure_started(events);
                let Some(output_index) = parse_sse_index(&json, "output_index") else {
                    return;
                };
                let delta = json.get("delta").and_then(|v| v.as_str()).unwrap_or("");
                if !delta.is_empty() {
                    if let Some(OutputSlot::ToolCall {
                        content_index,
                        stream,
                        ..
                    }) = self.slots.get_mut(&output_index)
                    {
                        if !stream.has_overflowed() {
                            let ci = *content_index;
                            stream.push(delta);
                            if !stream.has_overflowed() {
                                events.push(AssistantMessageEvent::ToolCallDelta {
                                    content_index: ci,
                                    delta: delta.to_string(),
                                    partial: self.output.metadata_clone(),
                                });
                            }
                        }
                    }
                }
            }
            "response.function_call_arguments.done" => {
                self.ensure_started(events);
                let Some(output_index) = parse_sse_index(&json, "output_index") else {
                    return;
                };
                let done_args_str = extract_json_arguments(json.get("arguments")).map(|(s, _)| s);
                if let Some(args_str) = done_args_str.as_deref() {
                    if let Some(OutputSlot::ToolCall { content_index, stream }) =
                        self.slots.get_mut(&output_index)
                    {
                        if !stream.has_overflowed() {
                            let delta = if args_str.starts_with(stream.text()) {
                                let d = &args_str[stream.text().len()..];
                                (!d.is_empty()).then(|| d.to_string())
                            } else {
                                None
                            };
                            stream.replace(args_str);
                            if let Some(d) = delta {
                                events.push(AssistantMessageEvent::ToolCallDelta {
                                    content_index: *content_index,
                                    delta: d,
                                    partial: self.output.metadata_clone(),
                                });
                            }
                        }
                    }
                }
            }
            "response.output_item.done" => {
                let Some(output_index) = parse_sse_index(&json, "output_index") else {
                    return;
                };
                let item = json.get("item");
                if let Some(slot) = self.slots.remove(&output_index) {
                    self.close_slot(slot, item, events);
                    if self.output.stop_reason == StopReason::Error && !self.done {
                        self.finish_into_inner(events);
                        return;
                    }
                }
            }
            "response.in_progress" => {
                if let Some(resp) = json.get("response") {
                    if let Some(id) = resp.get("id").and_then(|v| v.as_str()) {
                        self.output.response_id = Some(id.to_string());
                    }
                    if let Some(usage) = resp.get("usage").filter(|u| u.is_object()) {
                        self.update_usage(usage);
                    }
                }
                self.ensure_started(events);
            }
            "response.completed" => {
                self.received_terminal = true;
                if let Some(resp) = json.get("response") {
                    if let Some(id) = resp.get("id").and_then(|v| v.as_str()) {
                        self.output.response_id = Some(id.to_string());
                    }
                    if let Some(usage) = resp.get("usage").filter(|u| u.is_object()) {
                        self.update_usage(usage);
                    }
                }
                self.ensure_started(events);
                if !self.output.stop_reason.is_terminal_failure() {
                    if self
                        .output
                        .content
                        .iter()
                        .any(|b| matches!(b, AssistantContentBlock::ToolCall(_)))
                    {
                        self.output.stop_reason = StopReason::ToolUse;
                    } else {
                        self.output.stop_reason = StopReason::Stop;
                    }
                }
                self.finish_into(events);
            }
            "response.incomplete" => {
                self.received_terminal = true;
                let mut incomplete_reason = None;
                if let Some(resp) = json.get("response") {
                    if let Some(id) = resp.get("id").and_then(|v| v.as_str()) {
                        self.output.response_id = Some(id.to_string());
                    }
                    if let Some(usage) = resp.get("usage").filter(|u| u.is_object()) {
                        self.update_usage(usage);
                    }
                    incomplete_reason = resp
                        .get("incomplete_details")
                        .and_then(|d| d.get("reason"))
                        .and_then(|v| v.as_str());
                }
                if !self.output.stop_reason.is_terminal_failure() {
                    if incomplete_reason == Some("content_filter") {
                        crate::stream::mark_stream_status(
                            &mut self.output,
                            &self.secrets,
                            StopReason::Refusal,
                            "Response incomplete due to content_filter",
                        );
                    } else {
                        self.output.stop_reason = StopReason::Length;
                    }
                }
                self.finish_into(events);
            }
            "response.failed" | "error" => {
                self.received_terminal = true;
                if let Some(resp) = json.get("response") {
                    if let Some(id) = resp.get("id").and_then(|v| v.as_str()) {
                        self.output.response_id = Some(id.to_string());
                    }
                    if let Some(usage) = resp.get("usage").filter(|u| u.is_object()) {
                        self.update_usage(usage);
                    }
                }
                let err_obj = json
                    .get("error")
                    .filter(|v| !v.is_null())
                    .or_else(|| {
                        json.get("response")
                            .and_then(|r| r.get("error"))
                            .filter(|v| !v.is_null())
                    });
                let err_msg = err_obj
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
                    .unwrap_or("OpenAI Responses error");
                self.mark_error(err_msg);
                self.finish_into(events);
            }
            _ => {}
        }
    }

    /// Closes any remaining active blocks and emits the terminal completion event if needed.
    pub fn finish(&mut self, sender: &AssistantEventSender) -> AssistantMessage {
        let mut batch = Vec::new();
        let out = self.finish_into(&mut batch);
        flush_events(sender, self.saw_input_usage, self.saw_output_usage, batch);
        out
    }

    fn close_slot(
        &mut self,
        slot: OutputSlot,
        item: Option<&serde_json::Value>,
        events: &mut Vec<AssistantMessageEvent>,
    ) {
        match slot {
            OutputSlot::Thinking {
                content_index,
                ..
            } => {
                if let Some(item_obj) = item {
                    let mut limit_err: Option<&'static str> = None;
                    if let Some(AssistantContentBlock::Thinking(tc)) =
                        self.output.content.get_mut(content_index)
                    {
                        if tc.thinking.is_empty() {
                            if let Some(summary_arr) =
                                item_obj.get("summary").and_then(|s| s.as_array())
                            {
                                let s_text = summary_arr
                                    .iter()
                                    .filter_map(|p| p.get("text").and_then(|v| v.as_str()))
                                    .collect::<Vec<_>>()
                                    .join("\n\n");
                                if !s_text.is_empty() {
                                    match check_add_stream_bytes(
                                        &mut self.accumulated_content_bytes,
                                        s_text.len(),
                                    ) {
                                        Ok(()) => tc.thinking = s_text,
                                        Err(msg) => limit_err = Some(msg),
                                    }
                                }
                            }
                        }
                        if limit_err.is_none() {
                            let has_encrypted = item_obj
                                .get("encrypted_content")
                                .and_then(|v| v.as_str())
                                .is_some_and(|s| !s.is_empty());
                            if has_encrypted {
                                if let Ok(serialized) = serde_json::to_string(item_obj) {
                                    match check_add_stream_bytes(
                                        &mut self.accumulated_content_bytes,
                                        serialized.len(),
                                    ) {
                                        Ok(()) => tc.thinking_signature = Some(serialized),
                                        Err(msg) => limit_err = Some(msg),
                                    }
                                }
                            }
                        }
                    }
                    if let Some(msg) = limit_err {
                        self.received_terminal = true;
                        self.mark_error(msg);
                    }
                }
                let content = if let Some(AssistantContentBlock::Thinking(tc)) =
                    self.output.content.get(content_index)
                {
                    tc.thinking.clone()
                } else {
                    String::new()
                };
                events.push(AssistantMessageEvent::ThinkingEnd {
                    content_index,
                    content,
                    partial: self.output.clone(),
                });
            }
            OutputSlot::Text { content_index, id, phase } => {
                let mut refusal_to_mark: Option<String> = None;
                let mut limit_err: Option<&'static str> = None;
                if let Some(item_obj) = item {
                    if let Some(AssistantContentBlock::Text(tc)) =
                        self.output.content.get_mut(content_index)
                    {
                        if let Some(content_arr) =
                            item_obj.get("content").and_then(|c| c.as_array())
                        {
                            let mut refusal_parts = Vec::new();
                            let mut text_parts = Vec::new();
                            for p in content_arr {
                                if let Some(t) = p
                                    .get("text")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                {
                                    text_parts.push(t);
                                } else if let Some(r) = p
                                    .get("refusal")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                {
                                    refusal_parts.push(r);
                                }
                            }
                            if tc.text.is_empty() && !text_parts.is_empty() {
                                let joined = text_parts.join("");
                                match check_add_stream_bytes(
                                    &mut self.accumulated_content_bytes,
                                    joined.len(),
                                ) {
                                    Ok(()) => tc.text = joined,
                                    Err(msg) => limit_err = Some(msg),
                                }
                            }
                            if !refusal_parts.is_empty() {
                                refusal_to_mark = Some(refusal_parts.join(""));
                            }
                        }
                    }
                }
                if let Some(msg) = limit_err {
                    self.received_terminal = true;
                    self.mark_error(msg);
                }
                if let Some(AssistantContentBlock::Text(tc)) = self.output.content.get_mut(content_index) {
                    let id = if id.is_empty() {
                        item.and_then(|v| v.get("id")?.as_str()).filter(|s| !s.is_empty()).map(str::to_owned)
                    } else {
                        Some(id)
                    };
                    tc.text_signature = if let Some(phase) = item.and_then(item_phase).or(phase) {
                        let mut signature = serde_json::json!({"v": 1, "phase": phase});
                        if let Some(id) = id {
                            signature["id"] = id.into();
                        }
                        Some(signature.to_string())
                    } else {
                        id.filter(|s| responses_phase(s).is_none())
                    };
                }
                if let Some(refusal_text) = refusal_to_mark {
                    if !self.output.stop_reason.is_terminal_failure() {
                        crate::stream::mark_stream_status(
                            &mut self.output,
                            &self.secrets,
                            StopReason::Refusal,
                            &refusal_text,
                        );
                    }
                }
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
            OutputSlot::ToolCall {
                content_index,
                mut stream,
            } => {
                if let Some(item_obj) = item {
                    if let Some((args_str, is_obj)) =
                        extract_json_arguments(item_obj.get("arguments"))
                    {
                        if (is_obj || !args_str.is_empty()) && !stream.has_overflowed() {
                            stream.replace(&args_str);
                        }
                    }
                }
                let (args, err) = stream.finish();
                let tool_call = if let Some(AssistantContentBlock::ToolCall(tc)) =
                    self.output.content.get_mut(content_index)
                {
                    if let Some(item_obj) = item {
                        if tc.name.is_empty() {
                            if let Some(n) = item_obj
                                .get("name")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                            {
                                tc.name = n.to_string();
                            }
                        }
                        if tc.id.is_empty() || !tc.id.contains('|') {
                            let call_id = item_obj
                                .get("call_id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let item_id =
                                item_obj.get("id").and_then(|v| v.as_str()).unwrap_or("");
                            let new_id = if !call_id.is_empty() && !item_id.is_empty() {
                                Some(format!("{call_id}|{item_id}"))
                            } else if tc.id.is_empty() && !call_id.is_empty() {
                                Some(call_id.to_string())
                            } else if tc.id.is_empty() && !item_id.is_empty() {
                                Some(item_id.to_string())
                            } else {
                                None
                            };
                            if let Some(resolved_id) = new_id {
                                tc.id = resolved_id;
                            }
                        }
                    }
                    tc.arguments = args;
                    tc.arguments_error = err;
                    tc.clone()
                } else {
                    ToolCall {
                        id: String::new(),
                        name: String::new(),
                        arguments: args,
                        arguments_error: err,
                        thought_signature: None,
                    }
                };

                events.push(AssistantMessageEvent::ToolCallEnd {
                    content_index,
                    tool_call,
                    partial: self.output.clone(),
                });
            }
        }
    }

    /// Processes a raw SSE data payload string, appending produced events to `events`.
    pub fn process_chunk_into(&mut self, data: &str, events: &mut Vec<AssistantMessageEvent>) {
        self.process_sse_event_inner(None, data, events);
    }

    fn finish_into_inner(&mut self, events: &mut Vec<AssistantMessageEvent>) {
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
        let mut indices: Vec<usize> = self.slots.keys().copied().collect();
        indices.sort_unstable();

        for idx in indices {
            if let Some(slot) = self.slots.remove(&idx) {
                self.close_slot(slot, None, events);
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
    }

    /// Closes any remaining active blocks and appends the terminal completion event to `events`.
    pub fn finish_into(&mut self, events: &mut Vec<AssistantMessageEvent>) -> AssistantMessage {
        self.finish_into_inner(events);
        self.output.clone()
    }
}

impl SseStreamStateDriver for OpenAiResponsesStreamState {
    fn process_sse_event(&mut self, ev: &SseEvent, out: &mut Vec<AssistantMessageEvent>) {
        self.process_sse_event_inner(ev.event.as_deref(), &ev.data, out);
    }

    fn mark_error(&mut self, msg: String) {
        OpenAiResponsesStreamState::mark_error(self, msg);
    }

    fn mark_aborted(&mut self, msg: &str) {
        OpenAiResponsesStreamState::mark_aborted(self, msg);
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
        "Stream ended prematurely before OpenAI Responses completion"
    }
}

/// Pure processor converting OpenAI Responses SSE events into an AssistantMessage.
#[cfg(test)]
fn process_openai_responses_sse_events(
    model: &Model,
    events: &[SseEvent],
    sender: &AssistantEventSender,
) -> AssistantMessage {
    let mut state = OpenAiResponsesStreamState::new(model);
    for event in events {
        state.process_chunk(&event.data, sender);
    }
    state.finish(sender)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::create_event_stream;

    fn test_responses_model() -> Model {
        Model {
            id: "gpt-5-turbo".to_string(),
            name: "GPT-5 Turbo".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 2.0,
                output: 8.0,
                cache_read: 1.0,
                cache_write: 0.0,
            },
            context_window: 128_000,
            max_tokens: 4096,
            headers: None,
            ..Default::default()
        }
    }

    #[test]
    fn test_build_openai_responses_request() {
        let model = test_responses_model();
        let mut params = serde_json::Map::new();
        params.insert("type".to_string(), serde_json::json!("object"));

        let context = Context {
            system_prompt: Some("You are an expert mathematician.".to_string()),
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Factor 120".to_string()),
                    timestamp: 1000,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContentBlock::Thinking(ThinkingContent {
                            thinking: "Factoring 120 gives 2^3 * 3 * 5".to_string(),
                            thinking_signature: None,
                            redacted: None,
                        }),
                        AssistantContentBlock::Text(TextContent {
                            text: "I will factor it now.".to_string(),
                            text_signature: None,
                        }),
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: "call_fact_1|fc_item_1".to_string(),
                            name: "factorize".to_string(),
                            arguments: {
                                let mut m = serde_json::Map::new();
                                m.insert("n".to_string(), serde_json::json!(120));
                                m
                            },
                            arguments_error: None,
                            thought_signature: None,
                        }),
                    ],
                    api: "openai-responses".to_string(),
                    provider: "openai".to_string(),
                    model: "gpt-5-turbo".to_string(),
                    response_id: Some("resp_001".to_string()),
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: 1001,
                }),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: "call_fact_1|fc_item_1".to_string(),
                    tool_name: "factorize".to_string(),
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: "2^3 * 3 * 5".to_string(),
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
                name: "factorize".to_string(),
                description: "Factors an integer".to_string(),
                parameters: serde_json::Value::Object(params),
                 input_examples: Vec::new(),
            }]),
        };

        let options = StreamOptions {
            api_key: Some("sk-responses-key".to_string()),
            temperature: Some(0.7), // reasoning model should omit temperature
            max_tokens: Some(1024),
            reasoning: Some(ThinkingLevel::High),
            session_id: None,
            headers: None,
            ..Default::default()
        };

        let req = build_openai_responses_request(&model, &context, &options);

        assert_eq!(req["model"], "gpt-5-turbo");
        assert_eq!(req["stream"], true);
        assert_eq!(req["store"], false);
        assert_eq!(req["instructions"], "You are an expert mathematician.");
        assert_eq!(req["max_output_tokens"], 1024);
        assert!(req.get("temperature").is_none());
        assert_eq!(req["reasoning"]["effort"], "high");
        assert_eq!(
            req["include"],
            serde_json::json!(["reasoning.encrypted_content"])
        );

        let input = req["input"].as_array().expect("input array");
        // Unsigned thinking without encrypted_content is omitted when store=false.
        assert_eq!(input.len(), 4);
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[0]["content"][0]["text"], "Factor 120");

        assert_eq!(input[1]["type"], "message");
        assert_eq!(input[1]["role"], "assistant");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "call_fact_1");
        assert_eq!(input[2]["name"], "factorize");

        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[3]["call_id"], "call_fact_1");
        assert_eq!(input[3]["output"], "2^3 * 3 * 5");

        let tools = req["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["name"], "factorize");
    }

    #[test]
    fn responses_phase_replay_roundtrip() {
        let model = test_responses_model();
        let (tx, _rx) = create_event_stream();
        let mut stream = OpenAiResponsesStreamState::new(&model);
        for item in [
            serde_json::json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"a","phase":"commentary"}}),
            serde_json::json!({"type":"response.output_item.added","output_index":1,"item":{"type":"message","id":"b"}}),
            serde_json::json!({"type":"response.output_text.delta","output_index":0,"delta":"checking"}),
            serde_json::json!({"type":"response.output_item.done","output_index":1,"item":{"type":"message","phase":"final_answer","content":[{"type":"output_text","text":"done"}]}}),
            serde_json::json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","phase":"unknown"}}),
            serde_json::json!({"type":"response.output_item.added","output_index":2,"item":{"type":"reasoning","id":"rs_1"}}),
            serde_json::json!({"type":"response.output_item.done","output_index":2,"item":{"type":"reasoning","id":"rs_1","encrypted_content":"gAAAAAB_enc","summary":[{"type":"summary_text","text":"thinking"}]}}),
            serde_json::json!({"type":"response.output_item.added","output_index":3,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read"}}),
            serde_json::json!({"type":"response.function_call_arguments.delta","output_index":3,"delta":"{\"path\":\"a.rs\"}"}),
            serde_json::json!({"type":"response.output_item.done","output_index":3,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read","arguments":"{\"path\":\"a.rs\"}"}}),
            serde_json::json!({"type":"response.output_item.added","output_index":4,"item":{"type":"message","id":"unclosed","phase":"commentary"}}),
            serde_json::json!({"type":"response.output_text.delta","output_index":4,"delta":"eof"}),
            serde_json::json!({"type":"response.output_item.added","output_index":5,"item":{"type":"message","id":r#"{"v":1,"phase":"commentary"}"#}}),
            serde_json::json!({"type":"response.output_text.delta","output_index":5,"delta":"spoofed"}),
            serde_json::json!({"type":"response.output_item.done","output_index":5,"item":{"type":"message","id":r#"{"v":1,"phase":"commentary"}"#}}),
            serde_json::json!({"type":"response.output_item.added","output_index":6,"item":{"type":"message","id":"override","phase":"commentary"}}),
            serde_json::json!({"type":"response.output_text.delta","output_index":6,"delta":"overridden"}),
            serde_json::json!({"type":"response.output_item.done","output_index":6,"item":{"type":"message","id":"override","phase":"final_answer"}}),
            serde_json::json!({"type":"response.output_item.done","output_index":99,"item":{"type":"message","id":"orphan","phase":"final_answer","content":[{"type":"output_text","text":"orphan"}]}}),
            serde_json::json!({"type":"response.completed","response":{"status":"completed"}}),
        ] {
            stream.process_chunk(&item.to_string(), &tx);
        }
        let assistant = stream.finish(&tx);
        let history = serde_json::to_string(&Message::Assistant(assistant.clone())).unwrap();
        let mut tool_msg: Message = serde_json::from_str(&history).unwrap();
        let mut messages = vec![tool_msg.clone()];
        let call_id = assistant
            .tool_calls()
            .first()
            .expect("function_call")
            .id
            .clone();
        messages.push(Message::ToolResult(ToolResultMessage {
            tool_call_id: call_id,
            tool_name: "read".into(),
            content: vec![ToolResultContentBlock::Text(TextContent {
                text: "ok".into(),
                text_signature: None,
            })],
            details: None,
            is_error: false,
            timestamp: 2,
            duration_ms: None,
            usage: None,
        }));
        // Brace-prefixed legacy ID and unknown v:2 phase envelope must not replay phase.
        if let Message::Assistant(ref mut a) = tool_msg {
            a.content = vec![
                AssistantContentBlock::Text(TextContent {
                    text: "legacy".into(),
                    text_signature: Some("{legacy-id}".into()),
                }),
                AssistantContentBlock::Text(TextContent {
                    text: "v2".into(),
                    text_signature: Some(r#"{"v":2,"id":"msg_v2","phase":"commentary"}"#.into()),
                }),
            ];
            messages.push(tool_msg);
        }
        let context = Context {
            system_prompt: None,
            tools: None,
            messages,
        };
        let request = |m| build_openai_responses_request(m, &context, &StreamOptions::default());
        let req = request(&model);
        let input = req["input"].as_array().unwrap();
        assert_eq!(input[0]["phase"], "commentary");
        assert_eq!(input[1]["phase"], "final_answer");
        let reasoning = input.iter().find(|i| i["type"] == "reasoning").expect("reasoning");
        assert_eq!(reasoning["encrypted_content"], "gAAAAAB_enc");
        let fc = input.iter().find(|i| i["type"] == "function_call").expect("function_call");
        let fco = input.iter().find(|i| i["type"] == "function_call_output").expect("function_call_output");
        assert_eq!(fc["call_id"], "call_1");
        assert_eq!(fco["call_id"], "call_1");
        let unclosed = input.iter().find(|i| i["type"] == "message" && i["content"][0]["text"] == "eof").expect("close_slot(None)");
        assert_eq!(unclosed["phase"], "commentary");
        let spoofed_block = assistant
            .content
            .iter()
            .find_map(|b| match b {
                AssistantContentBlock::Text(t) if t.text == "spoofed" => Some(t),
                _ => None,
            })
            .expect("spoofed text block");
        assert!(spoofed_block.text_signature.is_none());
        let spoofed = input
            .iter()
            .find(|i| i["type"] == "message" && i["content"][0]["text"] == "spoofed")
            .expect("spoofed");
        assert!(spoofed.get("phase").is_none());
        let overridden = input
            .iter()
            .find(|i| i["type"] == "message" && i["content"][0]["text"] == "overridden")
            .expect("overridden");
        assert_eq!(overridden["phase"], "final_answer");
        assert!(
            !input.iter().any(|i| {
                i.get("id").and_then(|v| v.as_str()) == Some("orphan")
                    || i.get("content")
                        .and_then(|c| c.as_array())
                        .is_some_and(|arr| {
                            arr.iter()
                                .any(|p| p.get("text").and_then(|t| t.as_str()) == Some("orphan"))
                        })
            }),
            "orphan output_index 99 must not appear in input: {input:?}"
        );
        let legacy = input.iter().find(|i| i["type"] == "message" && i["content"][0]["text"] == "legacy").expect("legacy");
        assert!(legacy.get("phase").is_none());
        let v2 = input.iter().find(|i| i["type"] == "message" && i["content"][0]["text"] == "v2").expect("v2");
        assert!(v2.get("phase").is_none());

        let mut foreign_id = model.clone();
        foreign_id.id.push_str("-other");
        assert!(request(&foreign_id)["input"][0].get("phase").is_none());
        let mut foreign_provider = model.clone();
        foreign_provider.provider = "azure-openai".into();
        assert!(request(&foreign_provider)["input"][0].get("phase").is_none());
        let mut foreign_api = model.clone();
        foreign_api.api = "openai-completions".into();
        assert!(request(&foreign_api)["input"][0].get("phase").is_none());
    }

    #[test]
    fn test_process_openai_responses_sse_events() {
        let model = test_responses_model();
        let (sender, _stream) = create_event_stream();

        let chunks = vec![
            serde_json::json!({
                "type": "response.created",
                "response": { "id": "resp_test_abc" }
            })
            .to_string(),
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": { "type": "reasoning", "id": "rs_001" }
            })
            .to_string(),
            serde_json::json!({
                "type": "response.reasoning_text.delta",
                "output_index": 0,
                "delta": "Thinking through math."
            })
            .to_string(),
            serde_json::json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "reasoning",
                    "id": "rs_001",
                    "summary": [{ "type": "summary_text", "text": "Thinking through math." }]
                }
            })
            .to_string(),
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": 1,
                "item": { "type": "message", "id": "msg_001" }
            })
            .to_string(),
            serde_json::json!({
                "type": "response.output_text.delta",
                "output_index": 1,
                "delta": "The prime factors are:"
            })
            .to_string(),
            serde_json::json!({
                "type": "response.output_item.done",
                "output_index": 1,
                "item": {
                    "type": "message",
                    "id": "msg_001",
                    "content": [{ "type": "output_text", "text": "The prime factors are:" }]
                }
            })
            .to_string(),
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": 2,
                "item": {
                    "type": "function_call",
                    "id": "fc_001",
                    "call_id": "call_fact_1",
                    "name": "verify"
                }
            })
            .to_string(),
            serde_json::json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 2,
                "delta": "{\"valid\": true}"
            })
            .to_string(),
            serde_json::json!({
                "type": "response.output_item.done",
                "output_index": 2,
                "item": {
                    "type": "function_call",
                    "id": "fc_001",
                    "call_id": "call_fact_1",
                    "name": "verify",
                    "arguments": "{\"valid\": true}"
                }
            })
            .to_string(),
            serde_json::json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_test_abc",
                    "status": "completed",
                    "usage": {
                        "input_tokens": 100,
                        "output_tokens": 40,
                        "total_tokens": 140,
                        "input_tokens_details": {
                            "cached_tokens": 20,
                            "cache_write_tokens": 0
                        }
                    }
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

        let result = process_openai_responses_sse_events(&model, &sse_events, &sender);

        assert_eq!(result.response_id.as_deref(), Some("resp_test_abc"));
        assert_eq!(result.stop_reason, StopReason::ToolUse);
        assert_eq!(result.usage.input, 80); // 100 - 20
        assert_eq!(result.usage.output, 40);
        assert_eq!(result.usage.cache_read, 20);
        assert_eq!(result.usage.total_tokens, 140);
        assert_eq!(result.content.len(), 3);

        match &result.content[0] {
            AssistantContentBlock::Thinking(th) => {
                assert_eq!(th.thinking, "Thinking through math.");
            }
            _ => panic!("Expected Thinking block at 0"),
        }

        match &result.content[1] {
            AssistantContentBlock::Text(tc) => {
                assert_eq!(tc.text, "The prime factors are:");
            }
            _ => panic!("Expected Text block at 1"),
        }

        match &result.content[2] {
            AssistantContentBlock::ToolCall(tc) => {
                assert_eq!(tc.id, "call_fact_1|fc_001");
                assert_eq!(tc.name, "verify");
                assert_eq!(tc.arguments["valid"], true);
            }
            _ => panic!("Expected ToolCall block at 2"),
        }
    }

    #[test]
    fn build_request_normalizes_foreign_fc_item_ids() {
        let model = Model {
            id: "gpt-6.1-sol".to_string(),
            name: "GPT-6.1 Sol".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 128_000,
            max_tokens: 4096,
            headers: None,
            ..Default::default()
        };

        let copilot_raw_id = "call_4VnzVawQXPB9MgYib7CiQFEY|I9b95oN1wD/cHXKTw3PpRkL6KkCtzTJhUxMouMWYwHeTo2j3htzfSk7YPx2vifiIM4g3A8XXyOj8q4Bt6SLUG7gqY1E3ELkrkVQNHglRfUmWj84lqxJY+Puieb3VKyX0FB+83TUzn91cDMF/4gzt990IzqVrc+nIb9RRscRD070Du16q1glydVjWR0SBJsE6TbY/esOjFpqplogQqrajm1eI++f3eLi73R6q7hVusY0QbeFySVxABCjhN0lXB04caBe1rzHjYzul6MAXj7uq+0r17VLq+yrtyYhN12wkmFqHeqTyEei6EFPbMy24Nc+IbJlkP0OCg02W+gOnyBFcbi2ctvJFSOhSjt1CqBdqCnnhwUqXjbWiT0wh3DmLScRgTHmGkaI+oAcQQjfic65nxj+TnEkReA==";

        let context = Context {
            system_prompt: None,
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Edit file".to_string()),
                    timestamp: 100,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: copilot_raw_id.to_string(),
                            name: "edit".to_string(),
                            arguments: serde_json::Map::new(),
                            arguments_error: None,
                            thought_signature: None,
                        }),
                        // An orphaned tool call without matching result:
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: "call_orphan123|foreign_item_999".to_string(),
                            name: "orphan_tool".to_string(),
                            arguments: serde_json::Map::new(),
                            arguments_error: None,
                            thought_signature: None,
                        }),
                    ],
                    api: "openai-responses".to_string(),
                    provider: "anthropic".to_string(),
                    model: "gpt-5.5".to_string(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: 200,
                }),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: copilot_raw_id.to_string(),
                    tool_name: "edit".to_string(),
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: "ok".to_string(),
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

        let req = build_openai_responses_request(&model, &context, &StreamOptions::default());
        let input_items = req["input"].as_array().expect("input array");

        // Find function_call for edit
        let edit_fc = input_items
            .iter()
            .find(|item| item["type"] == "function_call" && item["name"] == "edit")
            .expect("edit function call");
        assert_eq!(edit_fc["call_id"], "call_4VnzVawQXPB9MgYib7CiQFEY");
        let item_id = edit_fc["id"].as_str().expect("id field present on function_call");
        assert!(item_id.starts_with("fc_"), "item id must start with fc_, got {}", item_id);
        assert!(item_id.len() <= 64, "item id must be <= 64 chars");

        // Find function_call_output for edit
        let edit_output = input_items
            .iter()
            .find(|item| item["type"] == "function_call_output" && item["call_id"] == "call_4VnzVawQXPB9MgYib7CiQFEY")
            .expect("edit function call output");
        assert_eq!(edit_output["output"], "ok");

        // Orphan tool call: must have a synthetic function_call_output with "No result provided"
        let orphan_output = input_items
            .iter()
            .find(|item| item["type"] == "function_call_output" && item["call_id"] == "call_orphan123")
            .expect("orphan synthetic function call output");
        assert_eq!(orphan_output["output"], "No result provided");
    }

    #[test]
    fn openai_responses_sse_updates_partial_tool_arguments_incrementally() {
        let model = Model {
            id: "gpt-4o".to_string(),
            name: "GPT-4o".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 128_000,
            max_tokens: 4096,
            ..Default::default()
        };
        let mut state = OpenAiResponsesStreamState::new(&model);
        let mut events = Vec::new();

        let chunk1 = serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "type": "function_call",
                "id": "fc_001",
                "call_id": "call_123",
                "name": "search"
            }
        })
        .to_string();
        state.process_chunk_into(&chunk1, &mut events);

        events.clear();

        let chunk2 = serde_json::json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 0,
            "delta": r#"{"query":"hel"#
        })
        .to_string();
        state.process_chunk_into(&chunk2, &mut events);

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

        let chunk3 = serde_json::json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 0,
            "delta": r#"lo"}"#
        })
        .to_string();
        state.process_chunk_into(&chunk3, &mut events);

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
                            "deferred streaming must leave tc.arguments empty before ToolCallEnd"
                        );
                    }
                    _ => panic!("Expected ToolCall at index 0"),
                }
            }
            _ => panic!("Expected ToolCallDelta event"),
        }

        events.clear();

        let chunk4 = serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "function_call",
                "id": "fc_001",
                "call_id": "call_123",
                "name": "search"
            }
        })
        .to_string();
        state.process_chunk_into(&chunk4, &mut events);

        let end_ev = events
            .iter()
            .find(|ev| matches!(ev, AssistantMessageEvent::ToolCallEnd { .. }))
            .expect("Expected ToolCallEnd on output_item.done");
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
    fn test_openai_responses_error_chunk() {
        let model = test_responses_model();
        let (sender, _stream) = create_event_stream();
        let chunks = vec![
            serde_json::json!({
                "error": {
                    "message": "Model is overloaded"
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

        let result = process_openai_responses_sse_events(&model, &sse_events, &sender);
        assert_eq!(result.stop_reason, StopReason::Error);
        assert_eq!(result.error_message.as_deref(), Some("Model is overloaded"));
    }

    #[tokio::test]
    async fn responses_url_with_trailing_slash_requests_responses_once() {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                let _ = tx.send(path);
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let mut model = test_responses_model();
        model.base_url = format!("http://{addr}/v1/responses/");
        let context = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("Hello".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };
        let provider = OpenAiResponsesProvider::default();
        let stream = provider.stream(
            &model,
            &context,
            &StreamOptions::default(),
            tokio_util::sync::CancellationToken::new(),
        );

        let path = tokio::time::timeout(Duration::from_secs(3), rx)
            .await
            .expect("request did not reach the server")
            .expect("path sender dropped");
        assert_eq!(path, "/v1/responses");
        drop(stream);
    }

    #[test]
    fn openai_responses_forwards_tool_result_images() {
        let model = test_responses_model();
        let context = Context {
            system_prompt: None,
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Read the screenshot".to_string()),
                    timestamp: 1,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::ToolCall(ToolCall {
                        id: "call_read_1|fc_read_1".to_string(),
                        name: "read".to_string(),
                        arguments: {
                            let mut m = serde_json::Map::new();
                            m.insert("path".to_string(), serde_json::json!("screenshot.png"));
                            m
                        },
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
                    tool_call_id: "call_read_1|fc_read_1".to_string(),
                    tool_name: "read".to_string(),
                    content: vec![ToolResultContentBlock::Image(ImageContent {
                        mime_type: "image/png".to_string(),
                        data: "iVBORw0KGgo=".to_string(),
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

        let req = build_openai_responses_request(&model, &context, &StreamOptions::default());
        let input = req["input"].as_array().expect("input array");
        let output_item = input
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .expect("function_call_output item");

        assert_eq!(output_item["call_id"], "call_read_1");
        let parts = output_item["output"].as_array().expect(
            "image-only tool result must serialize output as content parts, not an empty string",
        );
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["type"], "input_image");
        assert_eq!(parts[0]["image_url"], "data:image/png;base64,iVBORw0KGgo=");
    }

    #[test]
    fn response_usage_saturates_overflowing_totals() {
        let model = test_responses_model();
        let (sender, _stream) = create_event_stream();
        // total_tokens is omitted to exercise input + output, and cached +
        // cache_write overflows independently. Both must saturate in debug.
        let data = serde_json::json!({
            "type": "response.completed",
            "response": {
                "id": "resp_overflow",
                "status": "completed",
                "usage": {
                    "input_tokens": u64::MAX,
                    "output_tokens": 1,
                    "input_tokens_details": {
                        "cached_tokens": u64::MAX,
                        "cache_write_tokens": u64::MAX
                    }
                }
            }
        })
        .to_string();
        let events = vec![SseEvent { event: None, data }];
        let result = process_openai_responses_sse_events(&model, &events, &sender);
        assert_eq!(result.usage.input, 0);
        assert_eq!(result.usage.total_tokens, u64::MAX);
    }

    #[test]
    fn replay_emits_reasoning_only_with_encrypted_content() {
        let model = test_responses_model();
        let encrypted_item = serde_json::json!({
            "type": "reasoning",
            "id": "rs_enc",
            "encrypted_content": "gAAAAAB...",
            "summary": []
        })
        .to_string();
        let unencrypted_item = serde_json::json!({
            "type": "reasoning",
            "id": "rs_plain",
            "summary": [{ "type": "summary_text", "text": "plain" }]
        })
        .to_string();

        let context = Context {
            system_prompt: None,
            messages: vec![Message::Assistant(AssistantMessage {
                content: vec![
                    AssistantContentBlock::Thinking(ThinkingContent {
                        thinking: "no sig".to_string(),
                        thinking_signature: None,
                        redacted: None,
                    }),
                    AssistantContentBlock::Thinking(ThinkingContent {
                        thinking: "unencrypted".to_string(),
                        thinking_signature: Some(unencrypted_item),
                        redacted: None,
                    }),
                    AssistantContentBlock::Thinking(ThinkingContent {
                        thinking: "encrypted".to_string(),
                        thinking_signature: Some(encrypted_item),
                        redacted: None,
                    }),
                ],
                api: "openai-responses".to_string(),
                provider: "openai".to_string(),
                model: model.id.clone(),
                response_id: None,
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                error_message: None,
                timestamp: 1,
            })],
            tools: None,
        };

        let req = build_openai_responses_request(&model, &context, &StreamOptions::default());
        let input = req["input"].as_array().expect("input array");
        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["id"], "rs_enc");
        assert_eq!(input[0]["encrypted_content"], "gAAAAAB...");
    }

    #[test]
    fn null_error_and_non_object_usage_are_ignored() {
        let model = test_responses_model();
        let (sender, _stream) = create_event_stream();
        let chunks = vec![
            serde_json::json!({
                "type": "response.created",
                "error": null,
                "response": { "id": "resp_null_err" }
            })
            .to_string(),
            serde_json::json!({
                "type": "response.completed",
                "error": null,
                "response": {
                    "id": "resp_null_err",
                    "usage": null
                }
            })
            .to_string(),
        ];
        let sse_events: Vec<SseEvent> = chunks
            .into_iter()
            .map(|data| SseEvent { event: None, data })
            .collect();
        let result = process_openai_responses_sse_events(&model, &sse_events, &sender);
        assert_eq!(result.stop_reason, StopReason::Stop);
        assert_eq!(result.error_message, None);
    }

    #[test]
    fn response_failed_extracts_nested_response_error_and_incomplete_content_filter() {
        let model = test_responses_model();
        let (sender, _stream) = create_event_stream();

        let failed_events = vec![SseEvent {
            event: None,
            data: serde_json::json!({
                "type": "response.failed",
                "response": {
                    "id": "resp_fail_1",
                    "error": { "message": "Nested failure message" },
                    "usage": { "input_tokens": 12, "output_tokens": 3, "total_tokens": 15 }
                }
            })
            .to_string(),
        }];
        let failed_res = process_openai_responses_sse_events(&model, &failed_events, &sender);
        assert_eq!(failed_res.stop_reason, StopReason::Error);
        assert_eq!(
            failed_res.error_message.as_deref(),
            Some("Nested failure message")
        );
        assert_eq!(failed_res.usage.input, 12);
        assert_eq!(failed_res.usage.output, 3);

        let filter_events = vec![SseEvent {
            event: None,
            data: serde_json::json!({
                "type": "response.incomplete",
                "response": {
                    "id": "resp_filter_1",
                    "incomplete_details": { "reason": "content_filter" },
                    "usage": {
                        "input_tokens": 30,
                        "output_tokens": 5,
                        "total_tokens": 35,
                        "input_tokens_details": { "cached_tokens": 10 }
                    }
                }
            })
            .to_string(),
        }];
        let filter_res = process_openai_responses_sse_events(&model, &filter_events, &sender);
        assert_eq!(filter_res.stop_reason, StopReason::Refusal);
        assert!(filter_res
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("content_filter"));
        assert_eq!(filter_res.usage.input, 20);
        assert_eq!(filter_res.usage.cache_read, 10);
    }

    #[test]
    fn responses_multi_block_tool_call_delta_preserves_prior_blocks() {
        let model = test_responses_model();
        let mut state = OpenAiResponsesStreamState::new(&model);
        let mut events = Vec::new();

        for chunk in [
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": { "type": "message", "id": "msg_1" }
            }),
            serde_json::json!({
                "type": "response.output_text.delta",
                "output_index": 0,
                "delta": "Running tool"
            }),
            serde_json::json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": { "type": "message", "id": "msg_1" }
            }),
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": 1,
                "item": { "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "ping" }
            }),
            serde_json::json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 1,
                "delta": "{\"ok\":true}"
            }),
        ] {
            state.process_chunk_into(&chunk.to_string(), &mut events);
        }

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
        assert!(matches!(state.output.content[0], AssistantContentBlock::Text(_)));
        assert!(matches!(
            state.output.content[1],
            AssistantContentBlock::ToolCall(_)
        ));
    }

    #[test]
    fn openai_responses_url_preserves_query_params() {
        assert_eq!(
            openai_responses_url("https://proxy.example.com/v1?api-version=2024"),
            "https://proxy.example.com/v1/responses?api-version=2024"
        );
        assert_eq!(
            openai_responses_url("https://proxy.example.com/v1/responses/?api-version=2024"),
            "https://proxy.example.com/v1/responses?api-version=2024"
        );
        assert_eq!(
            openai_responses_url(""),
            "https://api.openai.com/v1/responses"
        );
    }

    #[test]
    fn openai_responses_ignores_chunks_after_terminal_error_and_preserves_stop_reason() {
        let model = test_responses_model();
        let mut state = OpenAiResponsesStreamState::new(&model);
        let mut events = Vec::new();

        state.process_chunk_into(
            &serde_json::json!({
                "type": "response.failed",
                "response": { "id": "resp_err", "error": { "message": "Backend failed" } }
            })
            .to_string(),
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
                "type": "response.output_item.added",
                "output_index": 0,
                "item": { "type": "message", "id": "msg_after" }
            })
            .to_string(),
            &mut events,
        );
        state.process_chunk_into(
            &serde_json::json!({
                "type": "response.completed",
                "response": { "id": "resp_after" }
            })
            .to_string(),
            &mut events,
        );

        assert_eq!(events.len(), len_after_error);
        assert_eq!(state.output.stop_reason, StopReason::Error);
        assert_eq!(
            state.output.error_message.as_deref(),
            Some("Backend failed")
        );
    }

    #[test]
    fn openai_responses_provider_preserves_item_id() {
        let target_model = Model {
            id: "gpt-4.1".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai-responses".to_string(),
            ..Default::default()
        };
        let source = AssistantMessage {
            api: "openai-responses".to_string(),
            provider: "openai-responses".to_string(),
            ..AssistantMessage::empty_for_model(&target_model)
        };
        let normalized =
            normalize_responses_tool_call_id("call_123|fc_abc", &target_model, &source);
        assert_eq!(normalized, "call_123|fc_abc");
    }

    #[test]
    fn openai_responses_gates_cache_params_by_host_provider_and_model() {
        let gpt41 = crate::catalog::resolve_model("openai-responses", Some("gpt-4.1"))
            .expect("openai-responses/gpt-4.1");
        let long_opts = StreamOptions {
            session_id: Some("sess-resp-1".to_string()),
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        };
        let req_41 = build_openai_responses_request(&gpt41, &Context::default(), &long_opts);
        assert_eq!(req_41["prompt_cache_key"], "sess-resp-1");
        assert_eq!(req_41["prompt_cache_retention"], "24h");

        // Empty base_url falls back to https://api.openai.com/v1, and openai-codex / gpt-5.1-codex gets 24h.
        let mut codex_resp = test_responses_model();
        codex_resp.id = "gpt-5.1-codex".to_string();
        codex_resp.provider = "openai-codex".to_string();
        codex_resp.base_url = String::new();
        let req_codex = build_openai_responses_request(&codex_resp, &Context::default(), &long_opts);
        assert_eq!(req_codex["prompt_cache_key"], "sess-resp-1");
        assert_eq!(req_codex["prompt_cache_retention"], "24h");

        // CacheRetention::None omits both.
        let none_opts = StreamOptions {
            session_id: Some("sess-resp-1".to_string()),
            cache_retention: Some(CacheRetention::None),
            ..Default::default()
        };
        let req_none = build_openai_responses_request(&gpt41, &Context::default(), &none_opts);
        assert!(req_none.get("prompt_cache_key").is_none());
        assert!(req_none.get("prompt_cache_retention").is_none());

        // Custom localhost base URL must omit both unless opted in.
        let local_resp = Model {
            base_url: "http://localhost:11434/v1".to_string(),
            ..codex_resp
        };
        let req_local = build_openai_responses_request(&local_resp, &Context::default(), &long_opts);
        assert!(req_local.get("prompt_cache_key").is_none());
        assert!(req_local.get("prompt_cache_retention").is_none());
    }

    #[test]
    fn responses_includes_encrypted_reasoning_by_default_guards_foreign_and_keeps_mid_system_out_of_instructions() {
        let mut model = test_responses_model();
        model.reasoning = true;
        let foreign_enc = serde_json::json!({
            "type": "reasoning",
            "id": "rs_foreign",
            "encrypted_content": "foreign_blob"
        })
        .to_string();
        let context = Context {
            system_prompt: Some("Top instructions".to_string()),
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Step 1".to_string()),
                    timestamp: 1,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::Thinking(ThinkingContent {
                        thinking: "foreign".to_string(),
                        thinking_signature: Some(foreign_enc),
                        redacted: None,
                    })],
                    api: "azure-openai-responses".to_string(),
                    provider: "azure-openai-responses".to_string(),
                    model: model.id.clone(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    timestamp: 2,
                }),
                Message::System(SystemMessage {
                    content: "Mid-turn compaction or reminder".to_string(),
                    timestamp: 3,
                }),
            ],
            tools: None,
        };

        let req = build_openai_responses_request(&model, &context, &StreamOptions::default());
        assert_eq!(
            req["include"],
            serde_json::json!(["reasoning.encrypted_content"]),
            "reasoning models must request encrypted_content even when options.reasoning is None"
        );
        assert_eq!(req["instructions"], "Top instructions");
        let input = req["input"].as_array().expect("input array");
        assert!(
            !input.iter().any(|item| item.get("id") == Some(&serde_json::json!("rs_foreign"))),
            "foreign provider encrypted_content must not be replayed"
        );
        assert_eq!(input.len(), 2);
        assert_eq!(input[1]["role"], "user");
        assert_eq!(input[1]["content"][0]["text"], "[System]\nMid-turn compaction or reminder");
    }

    #[test]
    fn responses_keeps_system_after_tool_result_out_of_instructions() {
        let model = test_responses_model();
        let context = Context {
            system_prompt: Some("Top instructions".to_string()),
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
                    timestamp: 0,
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
                    timestamp: 1,
                    duration_ms: None,
                    usage: None,
                }),
                Message::System(SystemMessage {
                    content: "Mid-turn notice".to_string(),
                    timestamp: 2,
                }),
            ],
            tools: None,
        };
        let req = build_openai_responses_request(&model, &context, &StreamOptions::default());
        assert_eq!(req["instructions"], "Top instructions");
        let input = req["input"].as_array().expect("input array");
        assert_eq!(input.len(), 3);
        assert_eq!(input[2]["role"], "user");
        assert_eq!(input[2]["content"][0]["text"], "[System]\nMid-turn notice");
    }

    #[test]
    fn responses_gpt_6_plus_gets_24h_cache_and_extended_and_none_effort() {
        let ctx = Context::default();
        let sol = Model {
            id: "gpt-6.2-sol".to_string(),
            name: "GPT-6.2 Sol".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai-responses".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            ..Default::default()
        };
        let req_max = build_openai_responses_request(
            &sol,
            &ctx,
            &StreamOptions {
                session_id: Some("sess-r1".to_string()),
                cache_retention: Some(CacheRetention::Long),
                reasoning: Some(ThinkingLevel::Max),
                ..Default::default()
            },
        );
        assert_eq!(req_max["prompt_cache_retention"], "24h");
        assert_eq!(req_max["reasoning"]["effort"], "max");

        let req_off = build_openai_responses_request(
            &sol,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Off),
                ..Default::default()
            },
        );
        assert_eq!(req_off["reasoning"]["effort"], "none");
        assert!(req_off.get("include").is_none());
    }

    #[test]
    fn responses_provider_id_normalization_compat_temp_and_done_terminal() {
        let target = Model {
            id: "gpt-5".to_string(),
            api: "openai-responses".to_string(),
            provider: "OpenAI-ChatGPT".to_string(),
            reasoning: false,
            compat: Some(ModelCompat {
                supports_temperature: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        let same_src = AssistantMessage::empty_for_model(&target);
        let empty_item = normalize_responses_tool_call_id("call_1|___", &target, &same_src);
        assert!(
            empty_item.starts_with("call_1|fc_") && empty_item.len() > "call_1|fc_".len(),
            "empty sanitized item_id must fall back to fc_<hash>: {empty_item}"
        );
        let empty_call = normalize_responses_tool_call_id("___|fc_123", &target, &same_src);
        assert!(
            empty_call.starts_with("call_") && empty_call.ends_with("|fc_123"),
            "empty sanitized call_id must fall back to call_<hash>: {empty_call}"
        );

        let ctx = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };
        let req = build_openai_responses_request(
            &target,
            &ctx,
            &StreamOptions {
                temperature: Some(0.5),
                ..Default::default()
            },
        );
        assert!(
            req.get("temperature").is_none(),
            "compat.supports_temperature=false must suppress temperature"
        );

        let mut state = OpenAiResponsesStreamState::new(&target);
        let mut events = Vec::new();
        state.process_chunk_into("[DONE]", &mut events);
        assert!(state.done, "[DONE] must finalize responses stream immediately");
        assert!(events.iter().any(|e| matches!(e, AssistantMessageEvent::Done { .. })));
    }

    #[test]
    fn non_reasoning_responses_omits_encrypted_content_and_caps_fc_id_to_64() {
        let mut non_reasoning = test_responses_model();
        non_reasoning.id = "gpt-4.1".to_string();
        non_reasoning.reasoning = false;
        let ctx = Context::default();
        let req = build_openai_responses_request(&non_reasoning, &ctx, &StreamOptions::default());
        assert!(
            req.get("include").is_none(),
            "non-reasoning model must not emit reasoning.encrypted_content include: {req}"
        );

        let mut same_src = AssistantMessage::empty_for_model(&non_reasoning);
        same_src.provider = "OpenAI-Responses".to_string();
        same_src.api = "OpenAI-Responses".to_string();
        let long_item = "a".repeat(70);
        let norm = normalize_responses_tool_call_id(&format!("call_1|{long_item}"), &non_reasoning, &same_src);
        let (_, item_part) = norm.split_once('|').unwrap();
        assert!(item_part.starts_with("fc_") && item_part.len() <= 64, "{norm}");
    }

    #[test]
    fn batch2_responses_strict_false_summary_auto_codex_oauth_and_tool_choice() {
        let mut model = test_responses_model();
        model.reasoning = true;
        let ctx = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            })],
            tools: Some(vec![ToolDefinition {
                name: "search".to_string(),
                description: "search".to_string(),
                parameters: serde_json::json!({"type": "object"}),
                 input_examples: Vec::new(),
            }]),
        };
        let req = build_openai_responses_request(
            &model,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Low),
                tool_choice: Some(ToolChoice::None),
                ..Default::default()
            },
        );
        assert_eq!(req["tools"][0]["strict"], false);
        assert!(req["reasoning"].get("summary").is_none());
        assert_eq!(req["tool_choice"], "none");

        let req_sum = build_openai_responses_request(
            &model,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Low),
                thinking_display: Some(AnthropicThinkingDisplay::Summarized),
                ..Default::default()
            },
        );
        assert_eq!(req_sum["reasoning"]["summary"], "auto");

        let mut gpt51 = test_responses_model();
        gpt51.id = "gpt-5.1".to_string();
        gpt51.reasoning = true;
        let mut tmap = std::collections::HashMap::new();
        tmap.insert("low".to_string(), Some("none".to_string()));
        gpt51.thinking_level_map = Some(tmap);
        let req_none_effort = build_openai_responses_request(
            &gpt51,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Low),
                ..Default::default()
            },
        );
        assert_eq!(req_none_effort["reasoning"]["effort"], "none");
        assert!(req_none_effort["reasoning"].get("summary").is_none());
        assert!(req_none_effort.get("include").is_none());

        let mut codex_api = test_responses_model();
        codex_api.provider = "openai-codex".to_string();
        codex_api.base_url = "".to_string();
        let req_codex_api = build_openai_responses_request(
            &codex_api,
            &ctx,
            &StreamOptions {
                max_tokens: Some(1024),
                ..Default::default()
            },
        );
        assert!(req_codex_api.get("instructions").is_none());
        assert_eq!(req_codex_api["max_output_tokens"], 1024);

        let mut codex = test_responses_model();
        codex.provider = "openai-chatgpt".to_string();
        codex.base_url = "https://chatgpt.com/backend-api/codex".to_string();
        codex.reasoning = true;
        let req_codex = build_openai_responses_request(
            &codex,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Low),
                max_tokens: Some(1024),
                ..Default::default()
            },
        );
        assert_eq!(req_codex["instructions"], "You are a helpful coding assistant.");
        assert_eq!(req_codex["reasoning"]["summary"], "auto");
        assert!(req_codex.get("max_output_tokens").is_none());
    }

    #[test]
    fn review_fixes_image_first_error_prefix_and_null_refusal_fallback() {
        let model = test_responses_model();
        let ctx = Context {
            system_prompt: None,
            messages: vec![
                Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: "c1".to_string(),
                            name: "read".to_string(),
                            arguments: serde_json::Map::new(),
                            arguments_error: None,
                            thought_signature: None,
                        }),
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: "c2".to_string(),
                            name: "read".to_string(),
                            arguments: serde_json::Map::new(),
                            arguments_error: None,
                            thought_signature: None,
                        }),
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: "c3".to_string(),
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
                    timestamp: 0,
                }),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: "c1".to_string(),
                    tool_name: "read".to_string(),
                    content: vec![
                        ToolResultContentBlock::Image(ImageContent {
                            data: "AA==".to_string(),
                            mime_type: "image/png".to_string(),
                        }),
                        ToolResultContentBlock::Text(TextContent {
                            text: "Error: bad image".to_string(),
                            text_signature: None,
                        }),
                    ],
                    details: None,
                    is_error: true,
                    timestamp: 1,
                    duration_ms: None,
                    usage: None,
                }),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: "c2".to_string(),
                    tool_name: "read".to_string(),
                    content: vec![
                        ToolResultContentBlock::Image(ImageContent {
                            data: "BB==".to_string(),
                            mime_type: "image/png".to_string(),
                        }),
                        ToolResultContentBlock::Text(TextContent {
                            text: "click failed".to_string(),
                            text_signature: None,
                        }),
                    ],
                    details: None,
                    is_error: true,
                    timestamp: 2,
                    duration_ms: None,
                    usage: None,
                }),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: "c3".to_string(),
                    tool_name: "read".to_string(),
                    content: vec![ToolResultContentBlock::Image(ImageContent {
                        data: "CC==".to_string(),
                        mime_type: "image/png".to_string(),
                    })],
                    details: None,
                    is_error: true,
                    timestamp: 3,
                    duration_ms: None,
                    usage: None,
                }),
            ],
            tools: None,
        };
        let req = build_openai_responses_request(&model, &ctx, &StreamOptions::default());
        let outputs: Vec<&serde_json::Value> = req["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .collect();
        assert_eq!(outputs.len(), 3);
        assert_eq!(outputs[0]["output"].as_array().unwrap().len(), 2);
        assert_eq!(outputs[0]["output"][1]["text"], "Error: bad image");
        assert_eq!(outputs[1]["output"].as_array().unwrap().len(), 2);
        assert_eq!(outputs[1]["output"][1]["text"], "Error: click failed");
        assert_eq!(outputs[2]["output"].as_array().unwrap().len(), 2);
        assert_eq!(
            outputs[2]["output"][0]["text"],
            "Error: tool execution failed"
        );
        assert_eq!(outputs[2]["output"][1]["type"], "input_image");

        let mut st = OpenAiResponsesStreamState::new(&model);
        let mut events = Vec::new();
        st.process_chunk_into(
            &serde_json::json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": { "type": "message", "id": "msg_1" }
            }).to_string(),
            &mut events,
        );
        st.process_chunk_into(
            &serde_json::json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "message",
                    "id": "msg_1",
                    "content": [{ "type": "refusal", "text": null, "refusal": "Policy violation" }]
                }
            }).to_string(),
            &mut events,
        );
        let finished = st.finish_into(&mut events);
        assert_eq!(finished.stop_reason, StopReason::Refusal);
        assert_eq!(finished.error_message.as_deref(), Some("Policy violation"));
        assert_eq!(finished.text_content(), "");

        // ThinkingLevel::Off mapped to non-"none" effort emits summary + encrypted_content include
        let mut mapped_off_model = model.clone();
        mapped_off_model.reasoning = true;
        mapped_off_model.thinking_level_map = Some(crate::types::ThinkingLevelMap::from([(
            "off".to_string(),
            Some("low".to_string()),
        )]));
        let mapped_off_req = build_openai_responses_request(
            &mapped_off_model,
            &Context::default(),
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Off),
                thinking_display: Some(AnthropicThinkingDisplay::Summarized),
                ..Default::default()
            },
        );
        assert_eq!(mapped_off_req["reasoning"]["effort"], "low");
        assert_eq!(mapped_off_req["reasoning"]["summary"], "auto");
        assert_eq!(
            mapped_off_req["include"],
            serde_json::json!(["reasoning.encrypted_content"])
        );
    }

    #[test]
    fn build_openai_responses_request_ref_matches_build_openai_responses_request() {
        let model = Model {
            id: "gpt-4.1".to_string(),
            name: "GPT-4.1".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            ..Default::default()
        };
        let ctx = Context {
            system_prompt: Some("System rules".to_string()),
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hello".to_string()),
                timestamp: 1,
            })],
            tools: Some(vec![ToolDefinition {
                name: "read".to_string(),
                description: "Read file".to_string(),
                parameters: serde_json::json!({"type": "object"}),
                 input_examples: Vec::new(),
            }]),
        };
        let opts = StreamOptions {
            temperature: Some(0.3),
            max_tokens: Some(1024),
            ..Default::default()
        };
        assert_eq!(
            build_openai_responses_request_ref(&model, ContextRef::from(&ctx), &opts),
            build_openai_responses_request(&model, &ctx, &opts)
        );
    }

    #[test]
    fn dc_responses_revised_input_clears_stale_cached_tokens() {
        let model = Model {
            id: "gpt-4.1".to_string(),
            name: "GPT-4.1".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            ..Default::default()
        };
        let mut st = OpenAiResponsesStreamState::new(&model);
        st.update_usage(&serde_json::json!({
            "input_tokens": 14,
            "total_tokens": 14,
            "input_tokens_details": { "cached_tokens": 4, "cache_write_tokens": 2 }
        }));
        assert_eq!(st.output.usage.input, 8);
        assert_eq!(st.output.usage.cache_read, 4);
        assert_eq!(st.output.usage.cache_write, 2);
        assert_eq!(st.output.usage.total_tokens, 14);

        st.update_usage(&serde_json::json!({
            "input_tokens": 20,
            "output_tokens": 5
        }));
        assert_eq!(st.output.usage.input, 20);
        assert_eq!(st.output.usage.cache_read, 0);
        assert_eq!(st.output.usage.cache_write, 0);
        assert_eq!(st.output.usage.output, 5);
        assert_eq!(st.output.usage.total_tokens, 25);

        // Same-total revised details object must clear omitted sub-fields.
        st.update_usage(&serde_json::json!({
            "input_tokens": 20,
            "input_tokens_details": { "cached_tokens": 6, "cache_write_tokens": 3 }
        }));
        assert_eq!(st.output.usage.input, 11);
        assert_eq!(st.output.usage.cache_read, 6);
        assert_eq!(st.output.usage.cache_write, 3);

        st.update_usage(&serde_json::json!({
            "input_tokens": 20,
            "input_tokens_details": { "cached_tokens": 2 }
        }));
        assert_eq!(st.output.usage.input, 18);
        assert_eq!(st.output.usage.cache_read, 2);
        assert_eq!(st.output.usage.cache_write, 0);

        st.update_usage(&serde_json::json!({
            "input_tokens": 20,
            "input_tokens_details": { "cached_tokens": 5 }
        }));
        assert_eq!(st.output.usage.cache_read, 5);
        st.update_usage(&serde_json::json!({
            "input_tokens": 20,
            "input_tokens_details": null
        }));
        assert_eq!(st.output.usage.cache_read, 0);
        assert_eq!(st.output.usage.input, 20);
    }

    #[test]
    fn responses_tool_args_overflow_survives_shorter_done_events() {
        let model = Model {
            id: "gpt-4.1".to_string(),
            name: "GPT-4.1".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            ..Default::default()
        };
        let mut st = OpenAiResponsesStreamState::new(&model);
        let mut ev = Vec::new();
        st.process_chunk_into(
            &serde_json::json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": { "type": "function_call", "call_id": "call_1", "name": "write" }
            })
            .to_string(),
            &mut ev,
        );
        let chunk = serde_json::json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 0,
            "delta": "a".repeat(1024 * 1024)
        })
        .to_string();
        for _ in 0..17 {
            st.process_chunk_into(&chunk, &mut ev);
        }
        st.process_chunk_into(
            &serde_json::json!({
                "type": "response.function_call_arguments.done",
                "output_index": 0,
                "arguments": "{}"
            })
            .to_string(),
            &mut ev,
        );
        st.process_chunk_into(
            &serde_json::json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": { "type": "function_call", "call_id": "call_1", "name": "write", "arguments": "{}" }
            })
            .to_string(),
            &mut ev,
        );
        let msg = st.finish_into(&mut ev);
        assert_eq!(msg.stop_reason, StopReason::ToolUse);
        match msg.content.first() {
            Some(AssistantContentBlock::ToolCall(tc)) => {
                assert!(tc.arguments.is_empty());
                assert!(
                    tc.arguments_error
                        .as_deref()
                        .is_some_and(|m| m.contains("exceeded maximum size")),
                    "expected overflow error on tc.arguments_error, got {:?}",
                    tc.arguments_error
                );
            }
            other => panic!("expected tool call, got {other:?}"),
        }
    }

    #[test]
    fn responses_wave3_fixes_url_refusal_off_null_start_order_and_event_error() {
        // 1. Bare official host URL adds /v1 before /responses.
        assert_eq!(
            openai_responses_url("https://api.openai.com"),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            openai_responses_url("https://api.openai.com?foo=bar"),
            "https://api.openai.com/v1/responses?foo=bar"
        );

        // 2. thinking_level_map["off"] = null suppresses reasoning and include.
        let mut model = test_responses_model();
        model.reasoning = true;
        model.thinking_level_map = Some(HashMap::from([("off".to_string(), None)]));
        let req_off = build_openai_responses_request(
            &model,
            &Context::default(),
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Off),
                thinking_display: Some(AnthropicThinkingDisplay::Summarized),
                ..Default::default()
            },
        );
        assert!(req_off.get("reasoning").is_none(), "{req_off}");
        assert!(req_off.get("include").is_none(), "{req_off}");

        // 3. Start event carries response_id from response.created.
        let mut st = OpenAiResponsesStreamState::new(&model);
        let mut ev = Vec::new();
        st.process_chunk_into(
            r#"{"type":"response.created","response":{"id":"resp_42"}}"#,
            &mut ev,
        );
        match ev.first() {
            Some(AssistantMessageEvent::Start { partial }) => {
                assert_eq!(partial.response_id.as_deref(), Some("resp_42"));
            }
            other => panic!("expected Start with response_id, got {other:?}"),
        }

        // 4. First-event response.failed does not emit Start before Error; empty error.message falls back.
        let mut st_err = OpenAiResponsesStreamState::new(&model);
        let mut ev_err = Vec::new();
        st_err.process_chunk_into(
            r#"{"type":"response.failed","error":{"message":""},"message":"upstream down"}"#,
            &mut ev_err,
        );
        assert!(
            !ev_err
                .iter()
                .any(|e| matches!(e, AssistantMessageEvent::Start { .. })),
            "must not emit Start before first-event Error"
        );
        assert_eq!(st_err.output.stop_reason, StopReason::Error);
        assert_eq!(st_err.output.error_message.as_deref(), Some("upstream down"));

        // 5. SSE event: error with JSON lacking type/error still terminates with error.
        let mut st_hdr = OpenAiResponsesStreamState::new(&model);
        let mut ev_hdr = Vec::new();
        st_hdr.process_sse_event(
            &SseEvent {
                event: Some("error".to_string()),
                data: r#"{"message":"proxy timeout"}"#.to_string(),
            },
            &mut ev_hdr,
        );
        assert_eq!(st_hdr.output.stop_reason, StopReason::Error);
        assert_eq!(st_hdr.output.error_message.as_deref(), Some("proxy timeout"));

        // 6. response.refusal.delta sets StopReason::Refusal and redacts secrets.
        let mut st_ref = OpenAiResponsesStreamState::new(&model);
        st_ref.set_secrets(vec!["SECRET_KEY_123".to_string()]);
        let mut ev_ref = Vec::new();
        st_ref.process_chunk_into(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"m1"}}"#,
            &mut ev_ref,
        );
        st_ref.process_chunk_into(
            r#"{"type":"response.refusal.delta","output_index":0,"delta":"blocked SECRET_KEY_123"}"#,
            &mut ev_ref,
        );
        st_ref.process_chunk_into(r#"{"type":"response.completed"}"#, &mut ev_ref);
        let msg_ref = st_ref.finish_into(&mut ev_ref);
        assert_eq!(msg_ref.stop_reason, StopReason::Refusal);
        let err_txt = msg_ref.error_message.clone().unwrap_or_default();
        assert!(!err_txt.contains("SECRET_KEY_123"), "{err_txt}");
        assert!(!msg_ref.text_content().contains("SECRET_KEY_123"), "{:?}", msg_ref.content);
        assert!(
            !ev_ref.iter().any(|e| matches!(e, AssistantMessageEvent::TextDelta { .. })),
            "refusal delta must not emit TextDelta: {ev_ref:?}"
        );

        // 7. output_item.done refusal content sets StopReason::Refusal even without refusal delta.
        let mut st_ref2 = OpenAiResponsesStreamState::new(&model);
        let mut ev_ref2 = Vec::new();
        st_ref2.process_chunk_into(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"m2"}}"#,
            &mut ev_ref2,
        );
        st_ref2.process_chunk_into(
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"m2","content":[{"refusal":"No thanks"}]}}"#,
            &mut ev_ref2,
        );
        st_ref2.process_chunk_into(r#"{"type":"response.completed"}"#, &mut ev_ref2);
        let msg_ref2 = st_ref2.finish_into(&mut ev_ref2);
        assert_eq!(msg_ref2.stop_reason, StopReason::Refusal);
        assert_eq!(msg_ref2.error_message.as_deref(), Some("No thanks"));
        assert!(!msg_ref2.text_content().contains("No thanks"), "{:?}", msg_ref2.content);

        // 8. Fatal non-Refusal error keeps error_message; empty event: error uses default;
        //    usize::MAX output_index followed by omitted index does not panic or collide.
        let mut st_abort = OpenAiResponsesStreamState::new(&model);
        let mut ev_abort = Vec::new();
        st_abort.process_chunk_into(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"m3"}}"#,
            &mut ev_abort,
        );
        st_abort.process_chunk_into(
            r#"{"type":"response.refusal.delta","output_index":0,"delta":"partial refusal"}"#,
            &mut ev_abort,
        );
        st_abort.mark_aborted("Request was cancelled");
        let msg_abort = st_abort.finish_into(&mut ev_abort);
        assert_eq!(msg_abort.stop_reason, StopReason::Aborted);
        assert_eq!(msg_abort.error_message.as_deref(), Some("Request was cancelled"));

        let mut st_empty_err = OpenAiResponsesStreamState::new(&model);
        let mut ev_empty_err = Vec::new();
        st_empty_err.process_sse_event(
            &SseEvent {
                event: Some("error".to_string()),
                data: String::new(),
            },
            &mut ev_empty_err,
        );
        let msg_empty_err = st_empty_err.finish_into(&mut ev_empty_err);
        assert_eq!(msg_empty_err.stop_reason, StopReason::Error);
        assert_eq!(
            msg_empty_err.error_message.as_deref(),
            Some("OpenAI Responses error")
        );

        let mut st_max_idx = OpenAiResponsesStreamState::new(&model);
        let mut ev_max_idx = Vec::new();
        st_max_idx.process_chunk_into(
            &format!(
                r#"{{"type":"response.output_item.added","output_index":{},"item":{{"type":"message","id":"m_max"}}}}"#,
                u64::MAX
            ),
            &mut ev_max_idx,
        );
        st_max_idx.process_chunk_into(
            r#"{"type":"response.output_item.added","item":{"type":"message","id":"m_next"}}"#,
            &mut ev_max_idx,
        );
        let msg_max = st_max_idx.finish_into(&mut ev_max_idx);
        assert_eq!(msg_max.content.len(), 2);
    }

    #[test]
    fn responses_thinking_level_map_non_off_null_and_blank_suppress_reasoning() {
        let mut model = test_responses_model();
        model.reasoning = true;
        model.thinking_level_map = Some(HashMap::from([
            ("High".to_string(), None),
            ("Medium".to_string(), Some("   ".to_string())),
        ]));
        for level in [ThinkingLevel::High, ThinkingLevel::Medium] {
            let req = build_openai_responses_request(
                &model,
                &Context::default(),
                &StreamOptions {
                    reasoning: Some(level),
                    thinking_display: Some(AnthropicThinkingDisplay::Summarized),
                    ..Default::default()
                },
            );
            assert!(req.get("reasoning").is_none(), "level={level:?} req={req}");
            assert!(req.get("include").is_none(), "level={level:?} req={req}");
        }
    }

    #[test]
    fn responses_stream_enforces_byte_block_caps_and_suppresses_overflow_deltas() {
        let model = test_responses_model();

        // 1. Cumulative byte cap fails closed.
        let mut st_bytes = OpenAiResponsesStreamState::new(&model);
        let mut ev_bytes = Vec::new();
        st_bytes.process_chunk_into(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"m0"}}"#,
            &mut ev_bytes,
        );
        let half = "a".repeat(crate::sse_driver::MAX_STREAM_CONTENT_BYTES / 2);
        st_bytes.process_chunk_into(
            &serde_json::json!({
                "type": "response.output_text.delta",
                "output_index": 0,
                "delta": half
            })
            .to_string(),
            &mut ev_bytes,
        );
        st_bytes.process_chunk_into(
            &serde_json::json!({
                "type": "response.output_text.delta",
                "output_index": 0,
                "delta": format!("{half}z")
            })
            .to_string(),
            &mut ev_bytes,
        );
        let msg_bytes = st_bytes.finish_into(&mut ev_bytes);
        assert_eq!(msg_bytes.stop_reason, StopReason::Error);
        assert!(
            msg_bytes.error_message.as_deref().unwrap_or("").contains("16 MiB"),
            "{:?}",
            msg_bytes.error_message
        );

        // 2. Block/open-slot cap fails closed at 4,097th item.
        let mut st_blocks = OpenAiResponsesStreamState::new(&model);
        let mut ev_blocks = Vec::new();
        for i in 0..=crate::sse_driver::MAX_STREAM_CONTENT_BLOCKS {
            st_blocks.process_chunk_into(
                &serde_json::json!({
                    "type": "response.output_item.added",
                    "output_index": i,
                    "item": { "type": "message", "id": format!("m_{i}") }
                })
                .to_string(),
                &mut ev_blocks,
            );
        }
        let msg_blocks = st_blocks.finish_into(&mut ev_blocks);
        assert_eq!(msg_blocks.stop_reason, StopReason::Error);
        assert!(
            msg_blocks.error_message.as_deref().unwrap_or("").contains("4096"),
            "{:?}",
            msg_blocks.error_message
        );

        // 3. ToolCallDelta suppressed once ToolCallArgumentsStream overflows.
        let mut st_ov = OpenAiResponsesStreamState::new(&model);
        let mut ev_ov = Vec::new();
        st_ov.process_chunk_into(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc1","call_id":"c1","name":"f"}}"#,
            &mut ev_ov,
        );
        let big_arg = "x".repeat(crate::sse_driver::MAX_STREAM_CONTENT_BYTES + 16);
        st_ov.process_chunk_into(
            &serde_json::json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 0,
                "delta": big_arg
            })
            .to_string(),
            &mut ev_ov,
        );
        st_ov.process_chunk_into(
            &serde_json::json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 0,
                "delta": "trailing_after_overflow"
            })
            .to_string(),
            &mut ev_ov,
        );
        assert!(
            !ev_ov.iter().any(|e| matches!(e, AssistantMessageEvent::ToolCallDelta { .. })),
            "ToolCallDelta must be suppressed after overflow"
        );
        let msg_ov = st_ov.finish_into(&mut ev_ov);
        match &msg_ov.content[0] {
            AssistantContentBlock::ToolCall(tc) => assert!(tc.arguments_error.is_some()),
            other => panic!("expected tool call, got {other:?}"),
        }
    }
}
