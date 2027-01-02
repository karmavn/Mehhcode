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
mod tests;
