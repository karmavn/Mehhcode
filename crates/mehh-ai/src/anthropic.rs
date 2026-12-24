//! Anthropic Messages API client, request builder, and SSE event processing.

use std::collections::HashMap;

use crate::http_safety::is_protected_transport_header;
use crate::retry::default_http_client;
use crate::sse::SseEvent;
use crate::sse_driver::{flush_events, parse_sse_index, spawn_sse_provider_stream, SseStreamStateDriver};
use crate::stream::{AssistantEventSender, AssistantEventStream, LlmProvider};
use crate::streaming_json::ToolCallArgumentsStream;
use crate::transform_messages::{
    sanitize_and_cap_tool_call_id, split_error_tool_result_images, transform_messages_cow,
};
use crate::types::*;
use crate::unicode::sanitize_surrogates_cow;

/// Provider for the Anthropic Messages API.
pub struct AnthropicProvider {
    client: reqwest::Client,
}

impl Default for AnthropicProvider {
    fn default() -> Self {
        Self::new(default_http_client())
    }
}

impl AnthropicProvider {
    /// Creates a new Anthropic provider with the given HTTP client.
    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }
}

impl LlmProvider for AnthropicProvider {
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
        let api_key = crate::http_safety::non_empty_trimmed(options.api_key.as_deref());
        let is_oauth = api_key.as_deref().is_some_and(is_oauth_token);
        let is_official_host = is_official_anthropic_host(&model);
        let has_tools = context.tools.is_some_and(|ts| !ts.is_empty());
        let has_input_examples = is_official_host
            && context
                .tools
                .is_some_and(|ts| ts.iter().any(|t| !t.input_examples.is_empty()));
        let thinking_plan = resolve_anthropic_thinking_plan(&model, has_tools, &options);
        let req_val = build_anthropic_request_inner(
            &model,
            context,
            &options,
            is_oauth,
            is_official_host,
            &thinking_plan,
        );
        let body_res = serde_json::to_vec(&req_val)
            .map_err(|e| format!("Failed to serialize request body: {e}"));
        let declared_tools = if is_oauth {
            context.tools.map(<[ToolDefinition]>::to_vec)
        } else {
            None
        };
        let raw_url = anthropic_messages_url(&model.base_url);
        let beta_headers = resolve_anthropic_beta_headers_with_plan(
            &model,
            has_tools,
            has_input_examples,
            &options,
            is_oauth,
            &thinking_plan,
        );

        spawn_sse_provider_stream(
            self.client.clone(),
            model,
            options,
            api_key,
            raw_url,
            body_res,
            move |model, options, api_key, header_map| {
                let headers_vec = build_anthropic_headers_with_beta(
                    model,
                    options,
                    api_key,
                    is_oauth,
                    beta_headers,
                );
                for (k, v) in headers_vec {
                    if is_protected_transport_header(&k) && header_map.contains_key(k.as_str()) {
                        continue;
                    }
                    let name = reqwest::header::HeaderName::from_bytes(k.as_bytes())
                        .map_err(|e| format!("Invalid header name '{k}': {e}"))?;
                    let value = reqwest::header::HeaderValue::from_str(&v)
                        .map_err(|e| format!("Invalid header value for '{k}': {e}"))?;
                    header_map.insert(name, value);
                }
                Ok(())
            },
            move |model, secrets| {
                let mut state = AnthropicStreamState::new(model);
                state.set_secrets(secrets);
                if is_oauth {
                    state.set_oauth(true);
                    if let Some(tools) = declared_tools {
                        state.set_declared_tools(tools);
                    }
                }
                state
            },
            cancel,
        )
    }
}

/// Builds the Messages API endpoint from a base URL, ensuring the `/v1/messages` path.
fn anthropic_messages_url(base_url: &str) -> String {
    const DEFAULT_BASE: &str = "https://api.anthropic.com/v1";
    let path = crate::http_safety::normalized_endpoint_path(base_url, DEFAULT_BASE);
    // Only a final `/messages` segment means the endpoint is already complete.
    // A base like `/messages-proxy/v1` must still get `/v1/messages` appended.
    let extra: &[&str] = if path.rsplit('/').next() == Some("messages") {
        &[]
    } else if path.ends_with("/v1") {
        &["messages"]
    } else {
        &["v1", "messages"]
    };
    crate::http_safety::append_endpoint_segments_preserving_query(base_url, DEFAULT_BASE, extra)
}

fn normalize_anthropic_tool_call_id(id: &str) -> String {
    sanitize_and_cap_tool_call_id(id, 64)
}

/// Constant minimum number of tokens reserved for the answer under a shared budget ceiling.
pub const MIN_ANSWER_TOKENS: u64 = 1024;

/// Canonical Claude Code CLI version string.
pub const CLAUDE_CODE_VERSION: &str = "2.1.322";

/// Canonical Claude Code 2.x tool names.
pub const CLAUDE_CODE_TOOLS: &[&str] = &[
    "Read",
    "Write",
    "Edit",
    "Bash",
    "Grep",
    "Glob",
    "AskUserQuestion",
    "EnterPlanMode",
    "ExitPlanMode",
    "KillShell",
    "NotebookEdit",
    "Skill",
    "Task",
    "TaskOutput",
    "TodoWrite",
    "WebFetch",
    "WebResearch",
    "WebSearch",
];

/// Checks if an API key is an Anthropic OAuth token (starts with "sk-ant-oat").
pub fn is_oauth_token(api_key: &str) -> bool {
    api_key.trim().starts_with("sk-ant-oat")
}

fn equals_ignoring_underscores_ascii(a: &str, b: &str) -> bool {
    let ia = a
        .bytes()
        .filter(|c| *c != b'_')
        .map(|c| c.to_ascii_lowercase());
    let ib = b
        .bytes()
        .filter(|c| *c != b'_')
        .map(|c| c.to_ascii_lowercase());
    ia.eq(ib)
}

/// Converts a tool name to its Claude Code canonical casing if matched.
pub fn to_claude_code_name(name: &str) -> String {
    for &tool in CLAUDE_CODE_TOOLS {
        if tool.eq_ignore_ascii_case(name) {
            return tool.to_string();
        }
    }
    for &tool in CLAUDE_CODE_TOOLS {
        if equals_ignoring_underscores_ascii(tool, name) {
            return tool.to_string();
        }
    }
    name.to_string()
}

fn build_oauth_tool_name_maps(
    tools: &[ToolDefinition],
) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut forward = HashMap::new();
    let mut reverse = HashMap::new();
    let mut used = std::collections::HashSet::new();
    // Reserve exact canonical matches first so aliases like `web_fetch` cannot steal `WebFetch`.
    for t in tools {
        let canon = to_claude_code_name(&t.name);
        if t.name == canon {
            used.insert(canon.clone());
            forward.insert(t.name.clone(), canon.clone());
            reverse.insert(canon, t.name.clone());
        }
    }
    for t in tools {
        if !forward.contains_key(&t.name) {
            let canon = to_claude_code_name(&t.name);
            let chosen = if used.insert(canon.clone()) {
                canon
            } else {
                used.insert(t.name.clone());
                t.name.clone()
            };
            forward.insert(t.name.clone(), chosen.clone());
            reverse.entry(chosen).or_insert_with(|| t.name.clone());
        }
    }
    (forward, reverse)
}

/// Restores a Claude Code canonical tool name back to the declared tool name
/// using an already-built reverse OAuth tool map.
fn from_claude_code_name_with_reverse_map(
    name: &str,
    declared_tools: &[ToolDefinition],
    reverse: &HashMap<String, String>,
) -> String {
    if let Some(orig) = reverse.get(name) {
        return orig.clone();
    }
    for tool in declared_tools {
        if tool.name == name {
            return tool.name.clone();
        }
    }
    for tool in declared_tools {
        if tool.name.eq_ignore_ascii_case(name) {
            return tool.name.clone();
        }
    }
    for tool in declared_tools {
        if equals_ignoring_underscores_ascii(&tool.name, name) {
            return tool.name.clone();
        }
    }
    name.to_string()
}

/// Restores a Claude Code canonical tool name back to the declared tool name.
pub fn from_claude_code_name(name: &str, declared_tools: &[ToolDefinition]) -> String {
    if declared_tools.is_empty() {
        return name.to_string();
    }
    let (_, reverse) = build_oauth_tool_name_maps(declared_tools);
    from_claude_code_name_with_reverse_map(name, declared_tools, &reverse)
}

/// Cap a thinking budget so at least MIN_ANSWER_TOKENS remain under a shared response ceiling.
pub fn clamp_thinking_budget_to_answer_room(thinking_budget: u64, ceiling: u64) -> u64 {
    thinking_budget.min(ceiling.saturating_sub(MIN_ANSWER_TOKENS))
}

pub fn thinking_budget_for_level(
    reasoning_level: &ThinkingLevel,
    custom_budgets: Option<&ThinkingBudgets>,
) -> u64 {
    match reasoning_level {
        ThinkingLevel::Off => 0,
        ThinkingLevel::Minimal => custom_budgets.and_then(|b| b.minimal).unwrap_or(1024),
        ThinkingLevel::Low => custom_budgets.and_then(|b| b.low).unwrap_or(2048),
        ThinkingLevel::Medium => custom_budgets.and_then(|b| b.medium).unwrap_or(8192),
        ThinkingLevel::High => custom_budgets.and_then(|b| b.high).unwrap_or(16384),
        ThinkingLevel::Xhigh => custom_budgets
            .and_then(|b| b.xhigh.or(b.high))
            .unwrap_or(16384),
        ThinkingLevel::Max => custom_budgets
            .and_then(|b| b.max.or(b.xhigh).or(b.high))
            .unwrap_or(16384),
    }
}

/// Adjusts max_tokens and thinking_budget according to reasoning level and custom budgets.
pub fn adjust_max_tokens_for_thinking(
    base_max_tokens: Option<u64>,
    model_max_tokens: u64,
    reasoning_level: &ThinkingLevel,
    custom_budgets: Option<&ThinkingBudgets>,
) -> (u64, u64) {
    adjust_max_tokens_for_thinking_with_override(
        base_max_tokens,
        model_max_tokens,
        reasoning_level,
        custom_budgets,
        None,
    )
}

pub(crate) fn adjust_max_tokens_for_thinking_with_override(
    base_max_tokens: Option<u64>,
    model_max_tokens: u64,
    reasoning_level: &ThinkingLevel,
    custom_budgets: Option<&ThinkingBudgets>,
    explicit_budget_override: Option<u64>,
) -> (u64, u64) {
    let mut thinking_budget = explicit_budget_override
        .unwrap_or_else(|| thinking_budget_for_level(reasoning_level, custom_budgets))
        .max(MIN_ANSWER_TOKENS);
    let max_tokens = match base_max_tokens {
        None => model_max_tokens,
        Some(base) => base
            .max(MIN_ANSWER_TOKENS)
            .saturating_add(thinking_budget)
            .min(model_max_tokens),
    };

    if max_tokens < thinking_budget.saturating_add(MIN_ANSWER_TOKENS) {
        thinking_budget = clamp_thinking_budget_to_answer_room(thinking_budget, max_tokens);
    }

    (max_tokens, thinking_budget)
}

pub(crate) fn uses_adaptive_thinking(model: &Model) -> bool {
    model
        .compat
        .as_ref()
        .and_then(|c| c.force_adaptive_thinking)
        .unwrap_or_else(|| {
            crate::model_discovery::claude_version_for_model(model)
                .is_some_and(|v| v.major >= 5 || (v.major == 4 && v.minor.unwrap_or(0) >= 6))
        })
}

fn thinking_display_str(display: Option<AnthropicThinkingDisplay>) -> &'static str {
    match display {
        Some(AnthropicThinkingDisplay::Omitted) => "omitted",
        Some(AnthropicThinkingDisplay::Updates) => "updates",
        _ => "summarized",
    }
}

fn maybe_attach_block_binding(model: &Model, thinking_obj: &mut serde_json::Value) {
    if model
        .compat
        .as_ref()
        .and_then(|c| c.supports_mid_convo_effort)
        == Some(true)
    {
        if let Some(obj) = thinking_obj.as_object_mut() {
            obj.insert(
                "block_binding".to_string(),
                serde_json::json!({ "prefix_mismatch_behavior": "drop_block" }),
            );
        }
    }
}

pub(crate) fn adaptive_thinking_payload(
    options: &StreamOptions,
    reasoning_level: &ThinkingLevel,
) -> (serde_json::Value, Option<serde_json::Value>) {
    let thinking = serde_json::json!({
        "type": "adaptive",
        "display": thinking_display_str(options.thinking_display),
    });
    let resolved_effort = options.effort.or(match reasoning_level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => Some(AnthropicEffort::Low),
        ThinkingLevel::Medium => Some(AnthropicEffort::Medium),
        ThinkingLevel::High => Some(AnthropicEffort::High),
        ThinkingLevel::Xhigh => Some(AnthropicEffort::Xhigh),
        ThinkingLevel::Max => Some(AnthropicEffort::Max),
        ThinkingLevel::Off => None,
    });
    let output_config = resolved_effort.map(|effort| {
        let effort_str = match effort {
            AnthropicEffort::Low => "low",
            AnthropicEffort::Medium => "medium",
            AnthropicEffort::High => "high",
            AnthropicEffort::Xhigh => "xhigh",
            AnthropicEffort::Max => "max",
        };
        serde_json::json!({ "effort": effort_str })
    });
    (thinking, output_config)
}

struct AnthropicThinkingPlan {
    forces_tool_use: bool,
    uses_adaptive: bool,
    is_reasoning_off: bool,
    is_off_mapped_to_null: bool,
    enabled_reasoning: Option<ThinkingLevel>,
    non_adaptive_budget: Option<(u64, u64)>,
    thinking_emitted: bool,
}

fn resolve_anthropic_thinking_plan(
    model: &Model,
    has_tools: bool,
    options: &StreamOptions,
) -> AnthropicThinkingPlan {
    let forces_tool_use = has_tools
        && matches!(
            options.tool_choice,
            Some(ToolChoice::Required | ToolChoice::Tool(_))
        );
    let uses_adaptive = uses_adaptive_thinking(model);
    let profile = crate::model_discovery::model_thinking_profile(model);
    let adaptive_only_default = !forces_tool_use
        && model.reasoning
        && options.reasoning.is_none()
        && uses_adaptive
        && !profile.can_disable;
    let mapped_reasoning = options
        .reasoning
        .and_then(|r| resolve_mapped_thinking_level(model, r));
    let is_off_mapped_to_null = options.reasoning == Some(ThinkingLevel::Off)
        && model
            .thinking_level_map
            .as_ref()
            .and_then(|m| crate::types::lookup_thinking_level_map(m, ThinkingLevel::Off))
            == Some(None);
    let is_reasoning_off = match options.reasoning {
        Some(_) => mapped_reasoning == Some(ThinkingLevel::Off) || is_off_mapped_to_null,
        None => false,
    };
    let enabled_reasoning = if forces_tool_use {
        None
    } else if adaptive_only_default {
        Some(profile.default_level)
    } else {
        mapped_reasoning.filter(|r| model.reasoning && *r != ThinkingLevel::Off)
    };
    let non_adaptive_budget = if !uses_adaptive {
        enabled_reasoning.as_ref().map(|reasoning_level| {
            adjust_max_tokens_for_thinking_with_override(
                options.max_tokens,
                model.max_tokens,
                reasoning_level,
                options.thinking_budgets.as_ref(),
                options.thinking_budget_tokens,
            )
        })
    } else {
        None
    };
    let thinking_emitted = match enabled_reasoning {
        Some(_) if uses_adaptive => true,
        Some(_) => non_adaptive_budget
            .is_some_and(|(adj_max_tokens, _)| adj_max_tokens >= MIN_ANSWER_TOKENS.saturating_mul(2)),
        None => false,
    };
    AnthropicThinkingPlan {
        forces_tool_use,
        uses_adaptive,
        is_reasoning_off,
        is_off_mapped_to_null,
        enabled_reasoning,
        non_adaptive_budget,
        thinking_emitted,
    }
}

pub(crate) fn is_official_anthropic_host(model: &Model) -> bool {
    let trimmed_base = model.base_url.trim();
    trimmed_base.is_empty()
        || reqwest::Url::parse(trimmed_base)
            .ok()
            .and_then(|u| crate::http_safety::normalized_url_host(&u))
            .is_some_and(|h| h == "api.anthropic.com")
}

/// Resolves beta headers for Anthropic API requests given an explicit `has_tools` flag.
pub fn resolve_anthropic_beta_headers_for_context(
    model: &Model,
    has_tools: bool,
    options: &StreamOptions,
    is_oauth: bool,
) -> String {
    resolve_anthropic_beta_headers_inner(model, has_tools, false, options, is_oauth)
}

fn resolve_anthropic_beta_headers_inner(
    model: &Model,
    has_tools: bool,
    has_input_examples: bool,
    options: &StreamOptions,
    is_oauth: bool,
) -> String {
    let plan = resolve_anthropic_thinking_plan(model, has_tools, options);
    resolve_anthropic_beta_headers_with_plan(
        model,
        has_tools,
        has_input_examples,
        options,
        is_oauth,
        &plan,
    )
}

fn resolve_anthropic_beta_headers_with_plan(
    model: &Model,
    has_tools: bool,
    has_input_examples: bool,
    options: &StreamOptions,
    is_oauth: bool,
    plan: &AnthropicThinkingPlan,
) -> String {
    let mut features: Vec<String> = Vec::new();
    let mut push_unique = |feature: &str| {
        if !features.iter().any(|f| f == feature) {
            features.push(feature.to_string());
        }
    };
    if is_oauth {
        push_unique("claude-code-20250219");
        push_unique("oauth-2025-04-20");
    }
    let supports_interleaved = crate::model_discovery::claude_version_for_model(model)
        .is_none_or(|v| v.major >= 4);
    if plan.thinking_emitted
        && !plan.uses_adaptive
        && options.interleaved_thinking.unwrap_or(supports_interleaved)
    {
        push_unique("interleaved-thinking-2025-05-14");
    }
    if plan.thinking_emitted
        && model.compat.as_ref().and_then(|c| c.supports_mid_convo_effort) == Some(true)
    {
        push_unique("mid-conversation-output-config-2026-07-01");
        push_unique("thinking-binding-controls-2026-08-01");
    }
    if plan.thinking_emitted
        && options.thinking_display == Some(AnthropicThinkingDisplay::Updates)
    {
        push_unique("thinking-display-updates-2026-08-18");
    }
    if has_tools && has_input_examples && is_official_anthropic_host(model) {
        push_unique("advanced-tool-use-2025-11-20");
    }

    // User-supplied beta headers are additive across both model defaults and
    // per-request options: they must never drop required features or each other.
    for header_map in [&model.headers, &options.headers].into_iter().flatten() {
        let mut sorted: Vec<(&String, &String)> = header_map.iter().collect();
        sorted.sort_unstable_by(|a, b| a.0.cmp(b.0));
        for (k, v) in sorted {
            if k.eq_ignore_ascii_case("anthropic-beta") {
                for p in v.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
                    push_unique(p);
                }
            }
        }
    }

    features.join(",")
}

/// Resolves beta headers for Anthropic API requests.
///
/// Defaults `has_tools = true`; prefer `resolve_anthropic_beta_headers_for_context`
/// when tool presence is known.
pub fn resolve_anthropic_beta_headers(
    model: &Model,
    options: &StreamOptions,
    is_oauth: bool,
) -> String {
    resolve_anthropic_beta_headers_for_context(model, true, options, is_oauth)
}

fn upsert_header(headers: &mut Vec<(String, String)>, key: String, value: String) {
    if let Some((_, existing_val)) = headers
        .iter_mut()
        .find(|(k, _)| k.eq_ignore_ascii_case(&key))
    {
        *existing_val = value;
    } else {
        headers.push((key, value));
    }
}

fn build_anthropic_headers_with_beta(
    model: &Model,
    options: &StreamOptions,
    api_key: Option<&str>,
    is_oauth: bool,
    beta_headers: String,
) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    headers.push(("content-type".to_string(), "application/json".to_string()));
    headers.push(("accept".to_string(), "text/event-stream".to_string()));
    headers.push(("anthropic-version".to_string(), "2023-06-01".to_string()));

    if !beta_headers.is_empty() {
        headers.push(("anthropic-beta".to_string(), beta_headers));
    }

    if let Some(api_key) = api_key {
        if is_oauth {
            headers.push(("authorization".to_string(), format!("Bearer {api_key}")));
            headers.push((
                "user-agent".to_string(),
                format!("claude-cli/{CLAUDE_CODE_VERSION}"),
            ));
            headers.push(("x-app".to_string(), "cli".to_string()));
        } else {
            headers.push(("x-api-key".to_string(), api_key.to_string()));
        }
    }

    for header_map in [&model.headers, &options.headers].into_iter().flatten() {
        let mut sorted: Vec<(&String, &String)> = header_map.iter().collect();
        sorted.sort_unstable_by(|a, b| a.0.cmp(b.0));
        for (k, v) in sorted {
            let is_locked_auth = api_key.is_some()
                && (k.eq_ignore_ascii_case("x-api-key")
                    || k.eq_ignore_ascii_case("authorization")
                    || (is_oauth
                        && (k.eq_ignore_ascii_case("user-agent")
                            || k.eq_ignore_ascii_case("x-app"))));
            if k.eq_ignore_ascii_case("anthropic-beta")
                || is_protected_transport_header(k)
                || is_locked_auth
            {
                continue;
            }
            upsert_header(&mut headers, k.clone(), v.clone());
        }
    }

    headers
}

fn build_anthropic_headers_for_context_with_examples(
    model: &Model,
    has_tools: bool,
    has_input_examples: bool,
    options: &StreamOptions,
    is_oauth: bool,
) -> Vec<(String, String)> {
    let api_key = crate::http_safety::non_empty_trimmed(options.api_key.as_deref());
    let beta_headers = resolve_anthropic_beta_headers_inner(
        model,
        has_tools,
        has_input_examples,
        options,
        is_oauth,
    );
    build_anthropic_headers_with_beta(model, options, api_key.as_deref(), is_oauth, beta_headers)
}

/// Builds the headers for an Anthropic Messages API request.
///
/// Defaults `has_tools = true` and `has_input_examples = false`.
pub fn build_anthropic_headers(
    model: &Model,
    options: &StreamOptions,
    is_oauth: bool,
) -> Vec<(String, String)> {
    build_anthropic_headers_for_context_with_examples(model, true, false, options, is_oauth)
}

fn anthropic_image_block_json(img: &ImageContent) -> serde_json::Value {
    serde_json::json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": img.mime_type,
            "data": img.data,
        }
    })
}

fn resolve_oauth_tool_name_forward(
    is_oauth: bool,
    oauth_tool_names: &HashMap<String, String>,
    name: &str,
) -> String {
    if is_oauth {
        oauth_tool_names
            .get(name)
            .cloned()
            .unwrap_or_else(|| to_claude_code_name(name))
    } else {
        name.to_string()
    }
}

fn resolve_anthropic_cache_control(
    model: &Model,
    options: &StreamOptions,
    is_official_host: bool,
) -> Option<serde_json::Value> {
    match resolve_cache_retention(options.cache_retention) {
        CacheRetention::Short => Some(serde_json::json!({ "type": "ephemeral" })),
        CacheRetention::Long => {
            let supports_long = model
                .compat
                .as_ref()
                .and_then(|c| c.supports_long_cache_retention)
                .unwrap_or_else(|| {
                    let supports_claude_1h = crate::model_discovery::claude_version_for_model(model)
                        .is_none_or(|v| v.major >= 4);
                    is_official_host && supports_claude_1h
                });
            if supports_long {
                Some(serde_json::json!({ "type": "ephemeral", "ttl": "1h" }))
            } else {
                Some(serde_json::json!({ "type": "ephemeral" }))
            }
        }
        CacheRetention::None => None,
    }
}

fn build_anthropic_messages(
    model: &Model,
    context_messages: &[Message],
    is_oauth: bool,
    oauth_tool_names: &HashMap<String, String>,
    cache_control: Option<&serde_json::Value>,
) -> (Vec<serde_json::Value>, String) {
    let transformed_messages = transform_messages_cow(
        context_messages,
        model,
        Some(|id: &str, _m: &Model, _a: &AssistantMessage| normalize_anthropic_tool_call_id(id)),
    );
    let allow_empty_signature = model
        .compat
        .as_ref()
        .and_then(|c| c.allow_empty_signature)
        == Some(true);

    let mut extra_system_text = String::new();
    let mut messages: Vec<serde_json::Value> = Vec::new();
    let mut has_seen_non_system = false;
    let mut iter = transformed_messages.iter().peekable();

    while let Some(msg) = iter.next() {
        match msg {
            Message::System(sys) => {
                let sanitized_content = sanitize_surrogates_cow(&sys.content);
                if !sanitized_content.trim().is_empty() {
                    if !has_seen_non_system {
                        if !extra_system_text.is_empty() {
                            extra_system_text.push_str("\n\n");
                        }
                        extra_system_text.push_str(&sanitized_content);
                    } else {
                        extend_user_blocks(
                            &mut messages,
                            vec![serde_json::json!({
                                "type": "text",
                                "text": format!("[System]\n{sanitized_content}"),
                            })],
                        );
                    }
                }
            }
            Message::User(u) => {
                has_seen_non_system = true;
                let mut user_blocks = Vec::new();
                match &u.content {
                    UserContent::Text(text) => {
                        let sanitized = sanitize_surrogates_cow(text);
                        if !sanitized.trim().is_empty() {
                            user_blocks.push(serde_json::json!({
                                "type": "text",
                                "text": sanitized,
                            }));
                        }
                    }
                    UserContent::Blocks(blocks) => {
                        for b in blocks {
                            match b {
                                UserContentBlock::Text(tc) => {
                                    let sanitized = sanitize_surrogates_cow(&tc.text);
                                    if !sanitized.trim().is_empty() {
                                        user_blocks.push(serde_json::json!({
                                            "type": "text",
                                            "text": sanitized,
                                        }));
                                    }
                                }
                                UserContentBlock::Image(img) => {
                                    user_blocks.push(anthropic_image_block_json(img));
                                }
                            }
                        }
                    }
                }
                if user_blocks.is_empty() {
                    user_blocks.push(serde_json::json!({ "type": "text", "text": "<empty>" }));
                }
                extend_user_blocks(&mut messages, user_blocks);
            }
            Message::ToolResult(first_tr) => {
                has_seen_non_system = true;
                let mut tool_results: Vec<serde_json::Value> = Vec::new();
                let mut error_images: Vec<serde_json::Value> = Vec::new();
                let mut push_tr = |tr: &ToolResultMessage| {
                    let split = split_error_tool_result_images(tr);
                    let content_blocks = split.as_ref().map_or(&tr.content, |s| &s.content);
                    let mut tool_contents = Vec::new();
                    for b in content_blocks {
                        match b {
                            ToolResultContentBlock::Text(tc) => {
                                let sanitized = sanitize_surrogates_cow(&tc.text);
                                if !sanitized.trim().is_empty() {
                                    tool_contents.push(serde_json::json!({
                                        "type": "text",
                                        "text": sanitized,
                                    }));
                                }
                            }
                            ToolResultContentBlock::Image(img) => {
                                tool_contents.push(anthropic_image_block_json(img));
                            }
                        }
                    }
                    tool_results.push(serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": tr.tool_call_id,
                        "content": tool_contents,
                        "is_error": tr.is_error,
                    }));
                    if let Some(s) = split {
                        error_images.push(serde_json::json!({
                            "type": "text",
                            "text": sanitize_surrogates_cow(&s.caption),
                        }));
                        for img in s.images {
                            error_images.push(anthropic_image_block_json(&img));
                        }
                    }
                };
                push_tr(first_tr);
                while let Some(Message::ToolResult(next_tr)) = iter.peek() {
                    push_tr(next_tr);
                    let _ = iter.next();
                }

                // Anthropic requires `tool_result` blocks at the start of their own user turn,
                // never appended after text/image blocks of a preceding user message.
                let mut combined_user_blocks = tool_results;
                combined_user_blocks.extend(error_images);
                messages.push(serde_json::json!({
                    "role": "user",
                    "content": combined_user_blocks,
                }));
            }
            Message::Assistant(a) => {
                has_seen_non_system = true;
                let mut assistant_blocks = Vec::new();
                for b in &a.content {
                    match b {
                        AssistantContentBlock::Text(tc) => {
                            let sanitized = sanitize_surrogates_cow(&tc.text);
                            if sanitized.trim().is_empty() {
                                continue;
                            }
                            assistant_blocks.push(serde_json::json!({
                                "type": "text",
                                "text": sanitized,
                            }));
                        }
                        AssistantContentBlock::Thinking(tc) => {
                            if tc.redacted.unwrap_or(false) {
                                let Some(sig) =
                                    tc.thinking_signature.as_deref().filter(|s| !s.is_empty())
                                else {
                                    continue;
                                };
                                assistant_blocks.push(serde_json::json!({
                                    "type": "redacted_thinking",
                                    "data": sig,
                                }));
                            } else {
                                let trimmed_sig = tc
                                    .thinking_signature
                                    .as_deref()
                                    .filter(|s| !s.trim().is_empty());
                                if trimmed_sig.is_none() && !allow_empty_signature {
                                    continue;
                                }
                                let mut block = serde_json::json!({
                                    "type": "thinking",
                                    "thinking": sanitize_surrogates_cow(&tc.thinking),
                                });
                                if let Some(sig) = trimmed_sig {
                                    if let Some(obj) = block.as_object_mut() {
                                        obj.insert("signature".to_string(), serde_json::json!(sig));
                                    }
                                }
                                assistant_blocks.push(block);
                            }
                        }
                        AssistantContentBlock::ToolCall(tc) => {
                            let call_name = resolve_oauth_tool_name_forward(
                                is_oauth,
                                oauth_tool_names,
                                &tc.name,
                            );
                            assistant_blocks.push(serde_json::json!({
                                "type": "tool_use",
                                "id": tc.id,
                                "name": call_name,
                                "input": serde_json::Value::Object(tc.arguments.clone()),
                            }));
                        }
                    }
                }
                if assistant_blocks.is_empty() {
                    continue;
                }
                // Merge into previous assistant message if consecutive.
                if let Some(last) = messages.last_mut() {
                    if last.get("role").and_then(|r| r.as_str()) == Some("assistant") {
                        if let Some(content) = last.get_mut("content").and_then(|c| c.as_array_mut())
                        {
                            content.extend(assistant_blocks);
                            continue;
                        }
                    }
                }
                messages.push(serde_json::json!({
                    "role": "assistant",
                    "content": assistant_blocks,
                }));
            }
        }
    }

    if messages.is_empty() {
        messages.push(serde_json::json!({
            "role": "user",
            "content": [{ "type": "text", "text": "<empty>" }],
        }));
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
                "content": [{ "type": "text", "text": "<empty>" }],
            }),
        );
    }

    // Anthropic allows at most four cache_control breakpoints per request across
    // tools -> system -> messages. Spend 1 on tools.last(), 1 on base system,
    // and up to 2 rolling breakpoints on the last two user messages.
    if let Some(cc) = cache_control {
        let mut user_breakpoints_placed = 0usize;
        for msg in messages.iter_mut().rev() {
            if msg.get("role").and_then(|r| r.as_str()) == Some("user") {
                if let Some(content_arr) = msg.get_mut("content").and_then(|c| c.as_array_mut()) {
                    if let Some(last_block) = content_arr.last_mut() {
                        if let Some(obj) = last_block.as_object_mut() {
                            obj.insert("cache_control".to_string(), cc.clone());
                            user_breakpoints_placed += 1;
                            if user_breakpoints_placed >= 2 {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    (messages, extra_system_text)
}

fn build_anthropic_system_value(
    is_oauth: bool,
    cache_control: Option<&serde_json::Value>,
    base_system_text: String,
    extra_system_text: String,
) -> Option<serde_json::Value> {
    if !is_oauth && cache_control.is_none() {
        let combined = match (base_system_text.is_empty(), extra_system_text.is_empty()) {
            (true, true) => String::new(),
            (false, true) => base_system_text,
            (true, false) => extra_system_text,
            (false, false) => format!("{base_system_text}\n\n{extra_system_text}"),
        };
        return (!combined.is_empty()).then(|| serde_json::json!(combined));
    }

    let mut sys_blocks = Vec::new();
    if is_oauth {
        // Never put a breakpoint on the short identity block: it cannot reach
        // the 1024-token minimum cache threshold.
        sys_blocks.push(serde_json::json!({
            "type": "text",
            "text": "You are Claude Code, Anthropic's official CLI for Claude.",
        }));
    }

    let push_cached_block = |blocks: &mut Vec<serde_json::Value>, text: String, with_cc: bool| {
        let mut block = serde_json::json!({
            "type": "text",
            "text": text,
        });
        if with_cc {
            if let Some(cc) = cache_control {
                if let Some(obj) = block.as_object_mut() {
                    obj.insert("cache_control".to_string(), cc.clone());
                }
            }
        }
        blocks.push(block);
    };

    if !base_system_text.is_empty() {
        push_cached_block(&mut sys_blocks, base_system_text, true);
        if !extra_system_text.is_empty() {
            push_cached_block(&mut sys_blocks, extra_system_text, false);
        }
    } else if !extra_system_text.is_empty() {
        push_cached_block(&mut sys_blocks, extra_system_text, true);
    }

    (!sys_blocks.is_empty()).then_some(serde_json::Value::Array(sys_blocks))
}

fn build_anthropic_tools_and_choice(
    req_map: &mut serde_json::Map<String, serde_json::Value>,
    model: &Model,
    tools: Option<&[ToolDefinition]>,
    options: &StreamOptions,
    is_official_host: bool,
    oauth_tool_names: Option<&HashMap<String, String>>,
    cache_control: Option<serde_json::Value>,
) {
    let Some(tools) = tools.filter(|t| !t.is_empty()) else {
        return;
    };
    let is_oauth = oauth_tool_names.is_some();
    let empty_map = HashMap::new();
    let oauth_map = oauth_tool_names.unwrap_or(&empty_map);
    let tool_cache_control = if model
        .compat
        .as_ref()
        .and_then(|c| c.supports_cache_control_on_tools)
        .unwrap_or(true)
    {
        cache_control
    } else {
        None
    };

    let tool_vals: Vec<serde_json::Value> = tools
        .iter()
        .enumerate()
        .map(|(idx, t)| {
            let tool_name = resolve_oauth_tool_name_forward(is_oauth, oauth_map, &t.name);
            let description = if is_official_host || t.input_examples.is_empty() {
                t.description.clone()
            } else {
                format_description_with_input_examples(&t.description, &t.input_examples)
            };
            let mut tool_obj = serde_json::json!({
                "name": tool_name,
                "description": description,
                "input_schema": t.parameters,
            });
            if is_official_host {
                if let Some(obj) = tool_obj.as_object_mut() {
                    obj.insert("eager_input_streaming".to_string(), serde_json::json!(true));
                    if !t.input_examples.is_empty() {
                        obj.insert(
                            "input_examples".to_string(),
                            serde_json::Value::Array(t.input_examples.clone()),
                        );
                    }
                }
            }
            if let Some(ref cc) = tool_cache_control {
                if idx == tools.len() - 1 {
                    if let Some(obj) = tool_obj.as_object_mut() {
                        obj.insert("cache_control".to_string(), cc.clone());
                    }
                }
            }
            tool_obj
        })
        .collect();
    req_map.insert("tools".to_string(), serde_json::Value::Array(tool_vals));
    match options.tool_choice {
        Some(ToolChoice::None) => {
            req_map.insert(
                "tool_choice".to_string(),
                serde_json::json!({ "type": "none" }),
            );
        }
        Some(ToolChoice::Required) => {
            req_map.insert(
                "tool_choice".to_string(),
                serde_json::json!({ "type": "any" }),
            );
        }
        Some(ToolChoice::Tool(ref name)) => {
            let mapped_name = resolve_oauth_tool_name_forward(is_oauth, oauth_map, name);
            req_map.insert(
                "tool_choice".to_string(),
                serde_json::json!({ "type": "tool", "name": mapped_name }),
            );
        }
        _ => {}
    }
}

fn apply_default_max_tokens_and_temperature(
    req_map: &mut serde_json::Map<String, serde_json::Value>,
    model: &Model,
    options: &StreamOptions,
    allow_temperature: bool,
) {
    let max_tokens = options.max_tokens.unwrap_or(model.max_tokens);
    req_map.insert("max_tokens".to_string(), serde_json::json!(max_tokens));
    if allow_temperature {
        if let Some(temp) = options.temperature {
            req_map.insert("temperature".to_string(), serde_json::json!(temp));
        }
    }
}

fn apply_anthropic_thinking_and_sampling(
    req_map: &mut serde_json::Map<String, serde_json::Value>,
    model: &Model,
    options: &StreamOptions,
    thinking_plan: &AnthropicThinkingPlan,
) {
    let supports_temperature = model
        .compat
        .as_ref()
        .and_then(|c| c.supports_temperature)
        .unwrap_or(true);

    if thinking_plan.is_reasoning_off && model.reasoning {
        // Adaptive-thinking models (Claude 4.6+ or force_adaptive_thinking) reject `thinking.type = "disabled"` with HTTP 400.
        // Claude Sonnet 5.5 requires `thinking.type = "between_tools"` to disable first-turn thinking.
        let is_sonnet_5_5 = crate::model_discovery::claude_version_for_model(model)
            .is_some_and(|cv| cv.is_sonnet && cv.major == 5 && cv.minor == Some(5));
        let mut emitted_between_tools = false;
        if !thinking_plan.forces_tool_use && !thinking_plan.is_off_mapped_to_null {
            if is_sonnet_5_5 {
                req_map.insert(
                    "thinking".to_string(),
                    serde_json::json!({ "type": "between_tools" }),
                );
                emitted_between_tools = true;
            } else if !thinking_plan.uses_adaptive {
                req_map.insert(
                    "thinking".to_string(),
                    serde_json::json!({ "type": "disabled" }),
                );
            }
        }
        apply_default_max_tokens_and_temperature(
            req_map,
            model,
            options,
            supports_temperature && !emitted_between_tools,
        );
    } else if let Some(ref reasoning_level) = thinking_plan.enabled_reasoning {
        if thinking_plan.uses_adaptive {
            let (mut thinking_val, output_config_val) =
                adaptive_thinking_payload(options, reasoning_level);
            maybe_attach_block_binding(model, &mut thinking_val);
            req_map.insert("thinking".to_string(), thinking_val);
            if let Some(cfg) = output_config_val {
                req_map.insert("output_config".to_string(), cfg);
            }
            let max_tokens = options.max_tokens.unwrap_or(model.max_tokens);
            req_map.insert("max_tokens".to_string(), serde_json::json!(max_tokens));
        } else if let Some((adj_max_tokens, adj_budget)) = thinking_plan.non_adaptive_budget {
            // The API requires budget_tokens >= MIN_ANSWER_TOKENS and
            // budget_tokens < max_tokens (leaving at least MIN_ANSWER_TOKENS
            // for the answer). If the ceiling cannot fit both, omit the thinking
            // block entirely instead of emitting a sub-floor budget that makes
            // every request fail with HTTP 400, and keep unadjusted max_tokens + temperature.
            if thinking_plan.thinking_emitted {
                req_map.insert("max_tokens".to_string(), serde_json::json!(adj_max_tokens));
                let final_budget = options
                    .thinking_budget_tokens
                    .unwrap_or(adj_budget)
                    .max(MIN_ANSWER_TOKENS)
                    .min(adj_max_tokens.saturating_sub(MIN_ANSWER_TOKENS));

                let mut thinking_obj = serde_json::json!({
                    "type": "enabled",
                    "budget_tokens": final_budget,
                });
                if options.thinking_display.is_some() {
                    if let Some(obj) = thinking_obj.as_object_mut() {
                        obj.insert(
                            "display".to_string(),
                            serde_json::json!(thinking_display_str(options.thinking_display)),
                        );
                    }
                }
                maybe_attach_block_binding(model, &mut thinking_obj);
                req_map.insert("thinking".to_string(), thinking_obj);
            } else {
                apply_default_max_tokens_and_temperature(
                    req_map,
                    model,
                    options,
                    supports_temperature,
                );
            }
        }
    } else {
        apply_default_max_tokens_and_temperature(req_map, model, options, supports_temperature);
    }
}

/// Builds the JSON request payload for the Anthropic Messages API.
pub fn build_anthropic_request(
    model: &Model,
    context: &Context,
    options: &StreamOptions,
    is_oauth: bool,
) -> serde_json::Value {
    build_anthropic_request_ref(model, ContextRef::from(context), options, is_oauth)
}

pub(crate) fn build_anthropic_request_ref(
    model: &Model,
    context: ContextRef<'_>,
    options: &StreamOptions,
    is_oauth: bool,
) -> serde_json::Value {
    let is_official_host = is_official_anthropic_host(model);
    let has_tools = context.tools.is_some_and(|t| !t.is_empty());
    let thinking_plan = resolve_anthropic_thinking_plan(model, has_tools, options);
    build_anthropic_request_inner(
        model,
        context,
        options,
        is_oauth,
        is_official_host,
        &thinking_plan,
    )
}

fn build_anthropic_request_inner(
    model: &Model,
    context: ContextRef<'_>,
    options: &StreamOptions,
    is_oauth: bool,
    is_official_host: bool,
    thinking_plan: &AnthropicThinkingPlan,
) -> serde_json::Value {
    let cache_control = resolve_anthropic_cache_control(model, options, is_official_host);
    let oauth_tool_names: HashMap<String, String> = if is_oauth {
        context
            .tools
            .map(|tools| build_oauth_tool_name_maps(tools).0)
            .unwrap_or_default()
    } else {
        HashMap::new()
    };

    let mut base_system_text = String::new();
    if let Some(sp) = context.system_prompt {
        let sanitized = sanitize_surrogates_cow(sp);
        if !sanitized.trim().is_empty() {
            base_system_text.push_str(&sanitized);
        }
    }

    let (messages, extra_system_text) = build_anthropic_messages(
        model,
        context.messages,
        is_oauth,
        &oauth_tool_names,
        cache_control.as_ref(),
    );

    let mut req_map = serde_json::Map::new();
    req_map.insert("model".to_string(), serde_json::json!(model.id));
    req_map.insert("messages".to_string(), serde_json::Value::Array(messages));
    req_map.insert("stream".to_string(), serde_json::json!(true));

    if let Some(system_val) = build_anthropic_system_value(
        is_oauth,
        cache_control.as_ref(),
        base_system_text,
        extra_system_text,
    ) {
        req_map.insert("system".to_string(), system_val);
    }

    build_anthropic_tools_and_choice(
        &mut req_map,
        model,
        context.tools,
        options,
        is_official_host,
        is_oauth.then_some(&oauth_tool_names),
        cache_control,
    );
    apply_anthropic_thinking_and_sampling(&mut req_map, model, options, thinking_plan);

    serde_json::Value::Object(req_map)
}

fn extend_user_blocks(messages: &mut Vec<serde_json::Value>, blocks: Vec<serde_json::Value>) {
    if let Some(last) = messages.last_mut() {
        if last.get("role").and_then(|r| r.as_str()) == Some("user") {
            if let Some(content) = last.get_mut("content").and_then(|c| c.as_array_mut()) {
                content.extend(blocks);
                return;
            }
        }
    }
    messages.push(serde_json::json!({
        "role": "user",
        "content": blocks,
    }));
}

/// Internal block representation currently open during Anthropic streaming.
enum AnthropicOpenBlock {
    Text { content_index: usize },
    Thinking { content_index: usize },
    ToolCall {
        content_index: usize,
        stream: Box<ToolCallArgumentsStream>,
    },
}

/// Streaming state machine processing Anthropic SSE events.
pub struct AnthropicStreamState {
    model: Model,
    output: AssistantMessage,
    started: bool,
    done: bool,
    received_terminal: bool,
    saw_stop_sequence: bool,
    open_blocks: HashMap<usize, AnthropicOpenBlock>,
    is_oauth: bool,
    declared_tools: Vec<ToolDefinition>,
    oauth_reverse_tool_map: HashMap<String, String>,
    secrets: Vec<String>,
    cache_write_1h: u64,
    cache_write_5m: u64,
    saw_input_usage: bool,
    saw_output_usage: bool,
}

impl AnthropicStreamState {
    /// Creates a new streaming state initialized for the model.
    pub fn new(model: &Model) -> Self {
        Self {
            model: model.clone(),
            output: AssistantMessage::empty_for_model(model),
            started: false,
            done: false,
            received_terminal: false,
            saw_stop_sequence: false,
            open_blocks: HashMap::new(),
            is_oauth: false,
            declared_tools: Vec::new(),
            oauth_reverse_tool_map: HashMap::new(),
            secrets: Vec::new(),
            cache_write_1h: 0,
            cache_write_5m: 0,
            saw_input_usage: false,
            saw_output_usage: false,
        }
    }

    /// Configures active request secrets to redact from any error messages.
    pub fn set_secrets(&mut self, secrets: Vec<String>) {
        self.secrets = secrets;
    }

    /// Configures whether the stream should mimic Claude Code OAuth tool name mapping.
    pub fn set_oauth(&mut self, is_oauth: bool) {
        self.is_oauth = is_oauth;
    }

    /// Sets declared tools for restoring original tool names and caches the OAuth reverse map.
    pub fn set_declared_tools(&mut self, tools: Vec<ToolDefinition>) {
        self.oauth_reverse_tool_map = if tools.is_empty() {
            HashMap::new()
        } else {
            build_oauth_tool_name_maps(&tools).1
        };
        self.declared_tools = tools;
    }

    /// Restores an OAuth tool name using the cached reverse map.
    pub fn resolve_oauth_tool_name(&self, raw_name: &str) -> String {
        from_claude_code_name_with_reverse_map(
            raw_name,
            &self.declared_tools,
            &self.oauth_reverse_tool_map,
        )
    }

    fn ensure_started(&mut self, out: &mut Vec<AssistantMessageEvent>) {
        if !self.started {
            self.started = true;
            out.push(AssistantMessageEvent::Start {
                partial: self.output.clone(),
            });
        }
    }

    /// Marks the stream state as failed with an error message before finalizing.
    pub fn mark_error(&mut self, msg: impl Into<String>) {
        let raw = msg.into();
        crate::stream::mark_stream_status(&mut self.output, &self.secrets, StopReason::Error, &raw);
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

    /// Processes a slice of SSE events and emits corresponding AssistantMessageEvents.
    pub fn process_events(&mut self, events: &[SseEvent], sender: &AssistantEventSender) {
        let mut out = Vec::new();
        for event in events {
            self.process_event_into(event, &mut out);
        }
        flush_events(sender, self.saw_input_usage, self.saw_output_usage, out);
    }

    /// Processes a single SSE event and appends emitted `AssistantMessageEvent`s into `out`.
    pub fn process_event_into(&mut self, sse_event: &SseEvent, out: &mut Vec<AssistantMessageEvent>) {
        if self.done {
            return;
        }
        if sse_event.event.as_deref() != Some("error") && sse_event.data.trim().is_empty() {
            return;
        }
        let json = match serde_json::from_str::<serde_json::Value>(&sse_event.data) {
            Ok(v) => v,
            Err(e) => {
                self.received_terminal = true;
                let msg = if sse_event.event.as_deref() == Some("error") {
                    let raw = sse_event.data.trim();
                    if raw.is_empty() {
                        "Anthropic SSE error event with unparseable payload".to_string()
                    } else {
                        raw.to_string()
                    }
                } else {
                    format!("Malformed Anthropic SSE JSON payload: {e}")
                };
                self.mark_error(msg);
                self.finish_into(out);
                return;
            }
        };

        let event_type = sse_event
            .event
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| json.get("type").and_then(|v| v.as_str()))
            .unwrap_or("");

        match event_type {
            "message_start" => {
                if let Some(message) = json.get("message") {
                    if let Some(id) = message.get("id").and_then(|v| v.as_str()) {
                        self.output.response_id = Some(id.to_string());
                    }
                    if let Some(usage) = message.get("usage").filter(|u| u.is_object()) {
                        self.update_usage(usage);
                    }
                }
                self.ensure_started(out);
            }
            "content_block_start" => {
                self.ensure_started(out);
                let Some(index) = parse_sse_index(&json, "index") else {
                    return;
                };
                if let Some(block) = json.get("content_block") {
                    let block_type = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if let Some(prev) = self.open_blocks.remove(&index) {
                        self.close_open_block(prev, out);
                    }
                    match block_type {
                        "text" => {
                            let initial_text = block
                                .get("text")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            self.output.content.push(AssistantContentBlock::Text(TextContent {
                                text: String::new(),
                                text_signature: None,
                            }));
                            let content_index = self.output.content.len() - 1;
                            self.open_blocks
                                .insert(index, AnthropicOpenBlock::Text { content_index });
                            out.push(AssistantMessageEvent::TextStart {
                                content_index,
                                partial: self.output.clone(),
                            });
                            if !initial_text.is_empty() {
                                if let Some(AssistantContentBlock::Text(tc)) =
                                    self.output.content.get_mut(content_index)
                                {
                                    tc.text.push_str(&initial_text);
                                }
                                out.push(AssistantMessageEvent::TextDelta {
                                    content_index,
                                    delta: initial_text,
                                    partial: self.output.metadata_clone(),
                                });
                            }
                        }
                        "thinking" => {
                            let initial_thinking = block
                                .get("thinking")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let signature = block
                                .get("signature")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());
                            self.output
                                .content
                                .push(AssistantContentBlock::Thinking(ThinkingContent {
                                    thinking: String::new(),
                                    thinking_signature: signature,
                                    redacted: None,
                                }));
                            let content_index = self.output.content.len() - 1;
                            self.open_blocks
                                .insert(index, AnthropicOpenBlock::Thinking { content_index });
                            out.push(AssistantMessageEvent::ThinkingStart {
                                content_index,
                                partial: self.output.clone(),
                            });
                            if !initial_thinking.is_empty() {
                                if let Some(AssistantContentBlock::Thinking(tc)) =
                                    self.output.content.get_mut(content_index)
                                {
                                    tc.thinking.push_str(&initial_thinking);
                                }
                                out.push(AssistantMessageEvent::ThinkingDelta {
                                    content_index,
                                    delta: initial_thinking,
                                    partial: self.output.metadata_clone(),
                                });
                            }
                        }
                        "redacted_thinking" => {
                            let signature = block
                                .get("data")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());
                            self.output
                                .content
                                .push(AssistantContentBlock::Thinking(ThinkingContent {
                                    thinking: "[Reasoning redacted]".to_string(),
                                    thinking_signature: signature,
                                    redacted: Some(true),
                                }));
                            let content_index = self.output.content.len() - 1;
                            self.open_blocks
                                .insert(index, AnthropicOpenBlock::Thinking { content_index });
                            out.push(AssistantMessageEvent::ThinkingStart {
                                content_index,
                                partial: self.output.clone(),
                            });
                        }
                        "tool_use" => {
                            let id = block
                                .get("id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let raw_name = block
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let name = if self.is_oauth {
                                self.resolve_oauth_tool_name(&raw_name)
                            } else {
                                raw_name
                            };
                            let initial_arguments = block
                                .get("input")
                                .and_then(|v| v.as_object())
                                .cloned()
                                .unwrap_or_default();
                            self.output
                                .content
                                .push(AssistantContentBlock::ToolCall(ToolCall {
                                    id,
                                    name,
                                    arguments: initial_arguments,
                                    arguments_error: None,
                                    thought_signature: None,
                                }));
                            let content_index = self.output.content.len() - 1;
                            self.open_blocks.insert(
                                index,
                                AnthropicOpenBlock::ToolCall {
                                    content_index,
                                    stream: Box::new(ToolCallArgumentsStream::new()),
                                },
                            );
                            out.push(AssistantMessageEvent::ToolCallStart {
                                content_index,
                                partial: self.output.clone(),
                            });
                        }
                        _ => {}
                    }
                }
            }
            "content_block_delta" => {
                self.ensure_started(out);
                let Some(index) = parse_sse_index(&json, "index") else {
                    return;
                };
                if let Some(delta) = json.get("delta") {
                    let delta_type = delta.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    match delta_type {
                        "text_delta" => {
                            if let Some(AnthropicOpenBlock::Text { content_index }) =
                                self.open_blocks.get(&index)
                            {
                                let content_index = *content_index;
                                let text_delta = delta
                                    .get("text")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                if !text_delta.is_empty() {
                                    if let Some(AssistantContentBlock::Text(tc)) =
                                        self.output.content.get_mut(content_index)
                                    {
                                        tc.text.push_str(text_delta);
                                    }
                                    out.push(AssistantMessageEvent::TextDelta {
                                        content_index,
                                        delta: text_delta.to_string(),
                                        partial: self.output.metadata_clone(),
                                    });
                                }
                            }
                        }
                        "thinking_delta" => {
                            if let Some(AnthropicOpenBlock::Thinking { content_index }) =
                                self.open_blocks.get(&index)
                            {
                                let content_index = *content_index;
                                let thinking_delta = delta
                                    .get("thinking")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                if !thinking_delta.is_empty() {
                                    if let Some(AssistantContentBlock::Thinking(tc)) =
                                        self.output.content.get_mut(content_index)
                                    {
                                        tc.thinking.push_str(thinking_delta);
                                    }
                                    out.push(AssistantMessageEvent::ThinkingDelta {
                                        content_index,
                                        delta: thinking_delta.to_string(),
                                        partial: self.output.metadata_clone(),
                                    });
                                }
                            }
                        }
                        "signature_delta" => {
                            if let Some(AnthropicOpenBlock::Thinking { content_index }) =
                                self.open_blocks.get(&index)
                            {
                                let content_index = *content_index;
                                let sig_delta = delta
                                    .get("signature")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                if let Some(AssistantContentBlock::Thinking(tc)) =
                                    self.output.content.get_mut(content_index)
                                {
                                    let sig = tc
                                        .thinking_signature
                                        .get_or_insert_with(String::new);
                                    sig.push_str(sig_delta);
                                }
                            }
                        }
                        "input_json_delta" => {
                            if let Some(AnthropicOpenBlock::ToolCall {
                                content_index,
                                stream,
                            }) = self.open_blocks.get_mut(&index)
                            {
                                let content_index = *content_index;
                                let partial_json = delta
                                    .get("partial_json")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                if !partial_json.is_empty() {
                                    stream.push(partial_json);
                                    out.push(AssistantMessageEvent::ToolCallDelta {
                                        content_index,
                                        delta: partial_json.to_string(),
                                        partial: self.output.metadata_clone(),
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_stop" => {
                self.ensure_started(out);
                let Some(index) = parse_sse_index(&json, "index") else {
                    return;
                };
                if let Some(open) = self.open_blocks.remove(&index) {
                    self.close_open_block(open, out);
                }
            }
            "message_delta" => {
                self.ensure_started(out);
                if let Some(delta) = json.get("delta") {
                    if let Some(stop_reason_str) =
                        delta.get("stop_reason").and_then(|v| v.as_str())
                    {
                        if !self.output.stop_reason.is_terminal_failure() {
                            self.output.stop_reason = match stop_reason_str {
                                "end_turn" => StopReason::Stop,
                                "max_tokens" => StopReason::Length,
                                "model_context_window_exceeded" => StopReason::ContextExceeded,
                                "tool_use" => StopReason::ToolUse,
                                "pause_turn" => StopReason::PauseTurn,
                                "stop_sequence" => {
                                    self.saw_stop_sequence = true;
                                    StopReason::Stop
                                }
                                "refusal" => {
                                    let details = delta.get("stop_details").and_then(|d| {
                                        let category = d
                                            .get("category")
                                            .and_then(|c| c.as_str())
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty());
                                        let explanation = d
                                            .get("explanation")
                                            .and_then(|e| e.as_str())
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty());
                                        match (category, explanation) {
                                            (Some(c), Some(e)) => Some(format!("{c}: {e}")),
                                            (Some(c), None) => Some(c.to_string()),
                                            (None, Some(e)) => Some(e.to_string()),
                                            (None, None) => None,
                                        }
                                    });
                                    let refusal_msg = match details {
                                        Some(d) => format!(
                                            "The model refused to complete the request ({d})"
                                        ),
                                        None => {
                                            "The model refused to complete the request".to_string()
                                        }
                                    };
                                    crate::stream::mark_stream_status(
                                        &mut self.output,
                                        &self.secrets,
                                        StopReason::Refusal,
                                        &refusal_msg,
                                    );
                                    StopReason::Refusal
                                }
                                _ => StopReason::Stop,
                            };
                        }
                    }
                }
                if let Some(usage) = json.get("usage").filter(|u| u.is_object()) {
                    self.update_usage(usage);
                }
            }
            "message_stop" => {
                self.received_terminal = true;
                self.finish_into(out);
            }
            "error" => {
                self.received_terminal = true;
                let msg = json
                    .get("error")
                    .filter(|v| !v.is_null())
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
                    .unwrap_or("Anthropic API error")
                    .to_string();
                self.mark_error(msg);
                self.finish_into(out);
            }
            _ => {}
        }
    }

    fn close_open_block(
        &mut self,
        open: AnthropicOpenBlock,
        out: &mut Vec<AssistantMessageEvent>,
    ) {
        match open {
            AnthropicOpenBlock::Text { content_index } => {
                let content = if let Some(AssistantContentBlock::Text(tc)) =
                    self.output.content.get(content_index)
                {
                    tc.text.clone()
                } else {
                    String::new()
                };
                out.push(AssistantMessageEvent::TextEnd {
                    content_index,
                    content,
                    partial: self.output.clone(),
                });
            }
            AnthropicOpenBlock::Thinking { content_index } => {
                let content = if let Some(AssistantContentBlock::Thinking(tc)) =
                    self.output.content.get(content_index)
                {
                    tc.thinking.clone()
                } else {
                    String::new()
                };
                out.push(AssistantMessageEvent::ThinkingEnd {
                    content_index,
                    content,
                    partial: self.output.clone(),
                });
            }
            AnthropicOpenBlock::ToolCall {
                content_index,
                stream,
            } => {
                let has_deltas = !stream.text().is_empty();
                let (args, err) = stream.finish();
                let tool_call = if let Some(AssistantContentBlock::ToolCall(tc)) =
                    self.output.content.get_mut(content_index)
                {
                    if has_deltas || err.is_some() {
                        tc.arguments = args;
                        tc.arguments_error = err;
                    }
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

                out.push(AssistantMessageEvent::ToolCallEnd {
                    content_index,
                    tool_call,
                    partial: self.output.clone(),
                });
            }
        }
    }

    fn finish_into_inner(&mut self, out: &mut Vec<AssistantMessageEvent>) {
        // Close any trailing open blocks in deterministic index order.
        let mut open_indices: Vec<usize> = self.open_blocks.keys().copied().collect();
        open_indices.sort_unstable();
        for index in open_indices {
            if let Some(open) = self.open_blocks.remove(&index) {
                self.close_open_block(open, out);
            }
        }

        if self.output.stop_reason == StopReason::Stop
            && !self.saw_stop_sequence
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

    /// Closes any unclosed content blocks and appends the terminal completion event into `out`.
    pub fn finish_into(&mut self, out: &mut Vec<AssistantMessageEvent>) -> AssistantMessage {
        self.finish_into_inner(out);
        self.output.clone()
    }

    /// Closes any unclosed content blocks and emits the terminal completion event if needed.
    pub fn finish(&mut self, sender: &AssistantEventSender) -> AssistantMessage {
        let mut out = Vec::new();
        let res = self.finish_into(&mut out);
        flush_events(sender, self.saw_input_usage, self.saw_output_usage, out);
        res
    }

    fn update_usage(&mut self, usage: &serde_json::Value) {
        if let Some(input) = usage.get("input_tokens").and_then(|v| v.as_u64()) {
            self.saw_input_usage = true;
            if input > 0 || self.output.usage.input == 0 {
                self.output.usage.input = input;
            }
        }
        if let Some(output) = usage.get("output_tokens").and_then(|v| v.as_u64()) {
            self.saw_output_usage = true;
            if output > 0 || self.output.usage.output == 0 {
                self.output.usage.output = output;
            }
        }
        if let Some(cache_read) = usage.get("cache_read_input_tokens").and_then(|v| v.as_u64()) {
            if cache_read > 0 || self.output.usage.cache_read == 0 {
                self.output.usage.cache_read = cache_read;
            }
        }
        if let Some(cache_write) = usage.get("cache_creation_input_tokens").and_then(|v| v.as_u64()) {
            if cache_write > 0 || self.output.usage.cache_write == 0 {
                self.output.usage.cache_write = cache_write;
            }
        }
        if let Some(w1h) = usage
            .get("cache_creation")
            .and_then(|c| c.get("ephemeral_1h_input_tokens"))
            .and_then(|v| v.as_u64())
        {
            if w1h > 0 || self.cache_write_1h == 0 {
                self.cache_write_1h = w1h;
            }
        }
        if let Some(w5m) = usage
            .get("cache_creation")
            .and_then(|c| c.get("ephemeral_5m_input_tokens"))
            .and_then(|v| v.as_u64())
        {
            if w5m > 0 || self.cache_write_5m == 0 {
                self.cache_write_5m = w5m;
            }
        }
        // Keep token counts and cost accounting consistent when the provider emits
        // `cache_creation.ephemeral_*_input_tokens` without top-level `cache_creation_input_tokens`.
        let breakdown_total = self.cache_write_1h.saturating_add(self.cache_write_5m);
        if breakdown_total > self.output.usage.cache_write {
            self.output.usage.cache_write = breakdown_total;
        }
        // Provider-reported counts are untrusted; wrapping them would corrupt
        // accounting or panic in debug builds.
        self.output.usage.total_tokens = self
            .output
            .usage
            .input
            .saturating_add(self.output.usage.output)
            .saturating_add(self.output.usage.cache_read)
            .saturating_add(self.output.usage.cache_write);
        self.output.usage.calculate_cost(&self.model.cost);
        if self.cache_write_1h > 0 {
            let w1h = self.cache_write_1h;
            let w5m = self.output.usage.cache_write.saturating_sub(w1h);
            let input_rate = crate::types::sanitize_cost_rate(self.model.cost.input);
            let cw_rate = crate::types::sanitize_cost_rate(self.model.cost.cache_write);
            let per_tok_1h = if input_rate > 0.0 {
                (input_rate / 1_000_000.0) * 2.0
            } else {
                cw_rate / 1_000_000.0
            };
            let cw_5m_cost =
                crate::types::finite_non_neg_or_zero((cw_rate / 1_000_000.0) * (w5m as f64));
            let cw_1h_cost = crate::types::finite_non_neg_or_zero(per_tok_1h * (w1h as f64));
            self.output.usage.cost.cache_write =
                crate::types::finite_non_neg_or_zero(cw_5m_cost + cw_1h_cost);
            self.output.usage.cost.total = crate::types::finite_non_neg_or_zero(
                self.output.usage.cost.input
                    + self.output.usage.cost.output
                    + self.output.usage.cost.cache_read
                    + self.output.usage.cost.cache_write,
            );
        }
    }
}

impl SseStreamStateDriver for AnthropicStreamState {
    fn process_sse_event(&mut self, ev: &SseEvent, out: &mut Vec<AssistantMessageEvent>) {
        self.process_event_into(ev, out);
    }

    fn mark_error(&mut self, msg: String) {
        AnthropicStreamState::mark_error(self, msg);
    }

    fn mark_aborted(&mut self, msg: &str) {
        AnthropicStreamState::mark_aborted(self, msg);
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
        "Stream ended prematurely before Anthropic message_stop"
    }
}

/// Pure state-machine processor converting Anthropic SSE events into an AssistantMessage.
#[cfg(test)]
fn process_anthropic_sse_events(
    model: &Model,
    events: &[SseEvent],
    sender: &AssistantEventSender,
) -> AssistantMessage {
    let mut state = AnthropicStreamState::new(model);
    state.process_events(events, sender);
    state.finish(sender)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::create_event_stream;

    #[test]
    fn messages_url_always_targets_v1_messages() {
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com/v1"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com/v1/messages"),
            "https://api.anthropic.com/v1/messages"
        );
    }

    fn test_model() -> Model {
        Model {
            id: "claude-3-7-sonnet-20250219".to_string(),
            name: "Claude 3.7 Sonnet".to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: "https://api.anthropic.com/v1".to_string(),
            reasoning: true,
            input: vec!["text".to_string(), "image".to_string()],
            cost: ModelCost {
                input: 3.0,
                output: 15.0,
                cache_read: 0.3,
                cache_write: 3.75,
            },
            context_window: 200_000,
            max_tokens: 8192,
            headers: None,
            ..Default::default()
        }
    }

    #[test]
    fn test_build_anthropic_request() {
        let model = test_model();
        let mut params = serde_json::Map::new();
        params.insert("type".to_string(), serde_json::json!("object"));

        let context = Context {
            system_prompt: Some("You are a helpful assistant.".to_string()),
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Hello Claude".to_string()),
                    timestamp: 1000,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::Text(TextContent {
                        text: "Hi there!".to_string(),
                        text_signature: None,
                    })],
                    api: "anthropic-messages".to_string(),
                    provider: "anthropic".to_string(),
                    model: "claude-3-7-sonnet-20250219".to_string(),
                    response_id: None,
                    usage: Usage {
                        input: 10,
                        output: 5,
                        cache_read: 0,
                        cache_write: 0,
                        total_tokens: 15,
                        cost: UsageCost {
                            input: 0.0,
                            output: 0.0,
                            cache_read: 0.0,
                            cache_write: 0.0,
                            total: 0.0,
                        },
                    },
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    timestamp: 1001,
                }),
                Message::User(UserMessage {
                    content: UserContent::Text("What's the weather?".to_string()),
                    timestamp: 1002,
                }),
            ],
            tools: Some(vec![ToolDefinition {
                name: "get_weather".to_string(),
                description: "Get weather for location".to_string(),
                parameters: serde_json::Value::Object(params),
                input_examples: Vec::new(),
            }]),
        };

        let options = StreamOptions {
            api_key: Some("test-key".to_string()),
            temperature: None,
            max_tokens: Some(4096),
            reasoning: Some(ThinkingLevel::Medium),
            session_id: None,
            headers: None,
            ..Default::default()
        };

        let req = build_anthropic_request(&model, &context, &options, false);

        assert_eq!(req["model"], "claude-3-7-sonnet-20250219");
        assert_eq!(req["stream"], true);
        assert_eq!(
            req["system"],
            serde_json::json!([{
                "type": "text",
                "text": "You are a helpful assistant.",
                "cache_control": { "type": "ephemeral" }
            }])
        );
        assert_eq!(req["thinking"]["type"], "enabled");
        assert_eq!(req["thinking"]["budget_tokens"], 7168);
        assert_eq!(req["max_tokens"], 8192);

        let tools = req["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "get_weather");
        assert!(tools[0].get("input_schema").is_some());

        let msgs = req["messages"].as_array().expect("messages array");
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[2]["role"], "user");
    }

    #[test]
    fn test_process_anthropic_sse_events_thinking_text_tool_use() {
        let model = test_model();
        let (sender, _stream) = create_event_stream();

        let events = vec![
            SseEvent {
                event: Some("message_start".to_string()),
                data: serde_json::json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_01X9Z",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-3-7-sonnet-20250219",
                        "content": [],
                        "stop_reason": null,
                        "usage": {
                            "input_tokens": 120,
                            "output_tokens": 1,
                            "cache_creation_input_tokens": 0,
                            "cache_read_input_tokens": 0
                        }
                    }
                })
                .to_string(),
            },
            // 1. Thinking block
            SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "thinking",
                        "thinking": ""
                    }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("content_block_delta".to_string()),
                data: serde_json::json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {
                        "type": "thinking_delta",
                        "thinking": "User wants weather."
                    }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("content_block_delta".to_string()),
                data: serde_json::json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {
                        "type": "signature_delta",
                        "signature": "sig_abc123"
                    }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("content_block_stop".to_string()),
                data: serde_json::json!({
                    "type": "content_block_stop",
                    "index": 0
                })
                .to_string(),
            },
            // 2. Text block
            SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": {
                        "type": "text",
                        "text": ""
                    }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("content_block_delta".to_string()),
                data: serde_json::json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": {
                        "type": "text_delta",
                        "text": "Checking the weather for you."
                    }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("content_block_stop".to_string()),
                data: serde_json::json!({
                    "type": "content_block_stop",
                    "index": 1
                })
                .to_string(),
            },
            // 3. Tool use block with chunked input_json_delta
            SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({
                    "type": "content_block_start",
                    "index": 2,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_01ABC",
                        "name": "get_weather",
                        "input": {}
                    }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("content_block_delta".to_string()),
                data: serde_json::json!({
                    "type": "content_block_delta",
                    "index": 2,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": "{\"location\":"
                    }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("content_block_delta".to_string()),
                data: serde_json::json!({
                    "type": "content_block_delta",
                    "index": 2,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": " \"San Francisco\"}"
                    }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("content_block_stop".to_string()),
                data: serde_json::json!({
                    "type": "content_block_stop",
                    "index": 2
                })
                .to_string(),
            },
            // message_delta
            SseEvent {
                event: Some("message_delta".to_string()),
                data: serde_json::json!({
                    "type": "message_delta",
                    "delta": {
                        "stop_reason": "tool_use",
                        "stop_sequence": null
                    },
                    "usage": {
                        "output_tokens": 42
                    }
                })
                .to_string(),
            },
            // message_stop
            SseEvent {
                event: Some("message_stop".to_string()),
                data: serde_json::json!({
                    "type": "message_stop"
                })
                .to_string(),
            },
        ];

        let result = process_anthropic_sse_events(&model, &events, &sender);

        assert_eq!(result.response_id.as_deref(), Some("msg_01X9Z"));
        assert_eq!(result.stop_reason, StopReason::ToolUse);
        assert_eq!(result.usage.input, 120);
        assert_eq!(result.usage.output, 42);
        assert_eq!(result.content.len(), 3);

        // Block 0: Thinking
        match &result.content[0] {
            AssistantContentBlock::Thinking(tc) => {
                assert_eq!(tc.thinking, "User wants weather.");
                assert_eq!(tc.thinking_signature.as_deref(), Some("sig_abc123"));
            }
            _ => panic!("Expected Thinking content block at index 0"),
        }

        // Block 1: Text
        match &result.content[1] {
            AssistantContentBlock::Text(tc) => {
                assert_eq!(tc.text, "Checking the weather for you.");
            }
            _ => panic!("Expected Text content block at index 1"),
        }

        // Block 2: Tool call
        match &result.content[2] {
            AssistantContentBlock::ToolCall(tc) => {
                assert_eq!(tc.id, "toolu_01ABC");
                assert_eq!(tc.name, "get_weather");
                assert_eq!(tc.arguments["location"], "San Francisco");
            }
            _ => panic!("Expected ToolCall content block at index 2"),
        }
    }

    #[tokio::test]
    async fn test_anthropic_stream_fails_on_premature_eof() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            let body = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Partial\"}}\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        });

        let mut model = test_model();
        model.base_url = format!("http://{addr}/v1");
        let provider = AnthropicProvider::default();
        let context = Context {
            system_prompt: None,
            messages: vec![],
            tools: None,
        };
        let options = StreamOptions {
            api_key: Some("test-key".to_string()),
            ..Default::default()
        };
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut stream = provider.stream(&model, &context, &options, cancel);
        let msg = stream.collect_final_message().await.unwrap();
        assert_eq!(msg.stop_reason, StopReason::Error);
        assert!(msg
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("prematurely"));
    }

    #[test]
    fn build_request_transforms_cross_model_and_splits_error_images() {
        let model = test_model();
        let context = Context {
            system_prompt: Some("You are helpful.".to_string()),
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Run tool".to_string()),
                    timestamp: 100,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContentBlock::Thinking(crate::types::ThinkingContent {
                            thinking: "Foreign thinking to be dropped".to_string(),
                            thinking_signature: None,
                            redacted: None,
                        }),
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: "call_abc123|foreign_item_def456".to_string(),
                            name: "take_screenshot".to_string(),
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
                    tool_call_id: "call_abc123|foreign_item_def456".to_string(),
                    tool_name: "take_screenshot".to_string(),
                    content: vec![
                        ToolResultContentBlock::Text(TextContent {
                            text: "Error running tool".to_string(),
                            text_signature: None,
                        }),
                        ToolResultContentBlock::Image(ImageContent {
                            mime_type: "image/png".to_string(),
                            data: "base64data".to_string(),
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

        let req = build_anthropic_request(&model, &context, &StreamOptions::default(), false);
        let messages = req["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 3);

        let assistant_msg = &messages[1];
        assert_eq!(assistant_msg["role"], "assistant");
        let assistant_blocks = assistant_msg["content"].as_array().unwrap();
        assert_eq!(assistant_blocks.len(), 1, "Foreign thinking block must be dropped");
        assert_eq!(assistant_blocks[0]["type"], "tool_use");
        assert_eq!(assistant_blocks[0]["id"], "call_abc123_foreign_item_def456");

        let tool_user_msg = &messages[2];
        assert_eq!(tool_user_msg["role"], "user");
        let user_blocks = tool_user_msg["content"].as_array().unwrap();
        assert_eq!(user_blocks.len(), 3, "Expected tool_result, caption, and image");
        assert_eq!(user_blocks[0]["type"], "tool_result");
        assert_eq!(user_blocks[0]["tool_use_id"], "call_abc123_foreign_item_def456");
        let tool_result_content = user_blocks[0]["content"].as_array().unwrap();
        assert_eq!(tool_result_content[0]["text"], "Error running tool");
        assert_eq!(tool_result_content[1]["text"], "(image attached after the tool results)");

        assert_eq!(user_blocks[1]["type"], "text");
        assert!(user_blocks[1]["text"].as_str().unwrap().contains("Images from the error result of tool call call_abc123_foreign_item_def456"));

        assert_eq!(user_blocks[2]["type"], "image");
        assert_eq!(user_blocks[2]["source"]["data"], "base64data");
    }

    #[test]
    fn anthropic_sse_updates_partial_tool_arguments_incrementally() {
        let model = Model {
            id: "claude-3-7-sonnet".to_string(),
            name: "Claude 3.7 Sonnet".to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: "https://api.anthropic.com".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 200000,
            max_tokens: 8192,
            headers: None,
            compat: None,
            ..Default::default()
        };

        let mut state = AnthropicStreamState::new(&model);
        let mut events = Vec::new();

        state.process_event_into(
            &SseEvent {
                event: Some("message_start".to_string()),
                data: serde_json::json!({
                    "type": "message_start",
                    "message": { "id": "msg_123", "usage": { "input_tokens": 10, "output_tokens": 0 } }
                }).to_string(),
            },
            &mut events,
        );

        state.process_event_into(
            &SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_01",
                        "name": "search"
                    }
                }).to_string(),
            },
            &mut events,
        );

        events.clear();
        state.process_event_into(
            &SseEvent {
                event: Some("content_block_delta".to_string()),
                data: serde_json::json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": r#"{"query":"hel"#
                    }
                }).to_string(),
            },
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
                assert!(partial.content.is_empty(), "ToolCallDelta partial uses metadata_clone");
                match &state.output.content[0] {
                    AssistantContentBlock::ToolCall(tc) => {
                        assert!(
                            tc.arguments.is_empty(),
                            "deferred streaming must leave tc.arguments empty before content_block_stop"
                        );
                    }
                    _ => panic!("Expected ToolCall at index 0"),
                }
            }
            _ => panic!("Expected ToolCallDelta event"),
        }

        events.clear();
        state.process_event_into(
            &SseEvent {
                event: Some("content_block_delta".to_string()),
                data: serde_json::json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": r#"lo"}"#
                    }
                })
                .to_string(),
            },
            &mut events,
        );
        assert_eq!(events.len(), 1);
        match &events[0] {
            AssistantMessageEvent::ToolCallDelta { partial, delta, .. } => {
                assert_eq!(delta, r#"lo"}"#);
                assert!(partial.content.is_empty());
                match &state.output.content[0] {
                    AssistantContentBlock::ToolCall(tc) => {
                        assert!(tc.arguments.is_empty());
                    }
                    _ => panic!("Expected ToolCall at index 0"),
                }
            }
            _ => panic!("Expected ToolCallDelta event"),
        }

        events.clear();
        state.process_event_into(
            &SseEvent {
                event: Some("content_block_stop".to_string()),
                data: serde_json::json!({
                    "type": "content_block_stop",
                    "index": 0
                })
                .to_string(),
            },
            &mut events,
        );
        let end_ev = events
            .iter()
            .find(|ev| matches!(ev, AssistantMessageEvent::ToolCallEnd { .. }))
            .expect("Expected ToolCallEnd on content_block_stop");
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
    fn test_cache_control_placed_on_system_last_tool_and_last_turn_message() {
        let mut model = test_model();
        model.compat = Some(ModelCompat {
            supports_cache_control_on_tools: Some(true),
            supports_long_cache_retention: Some(true),
            ..Default::default()
        });

        let context = Context {
            system_prompt: Some("System instructions".to_string()),
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Hello".to_string()),
                    timestamp: 1,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::Text(TextContent {
                        text: "Hi".to_string(),
                        text_signature: None,
                    })],
                    api: "anthropic-messages".to_string(),
                    provider: "anthropic".to_string(),
                    model: model.id.clone(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    timestamp: 2,
                }),
                Message::User(UserMessage {
                    content: UserContent::Text("Second turn".to_string()),
                    timestamp: 3,
                }),
            ],
            tools: Some(vec![
                ToolDefinition {
                    name: "tool_a".to_string(),
                    description: "Tool A".to_string(),
                    parameters: serde_json::json!({"type": "object"}),
                    input_examples: Vec::new(),
                },
                ToolDefinition {
                    name: "tool_b".to_string(),
                    description: "Tool B".to_string(),
                    parameters: serde_json::json!({"type": "object"}),
                    input_examples: Vec::new(),
                },
            ]),
        };

        // Case 1: CacheRetention::Short
        let short_opts = StreamOptions {
            cache_retention: Some(CacheRetention::Short),
            ..Default::default()
        };
        let req_short = build_anthropic_request(&model, &context, &short_opts, false);

        // System block has {"type": "ephemeral"}
        let sys_short = req_short["system"].as_array().expect("system array");
        assert_eq!(sys_short[0]["cache_control"], serde_json::json!({"type": "ephemeral"}));

        // Only final tool has cache_control
        let tools_short = req_short["tools"].as_array().expect("tools array");
        assert!(tools_short[0].get("cache_control").is_none());
        assert_eq!(tools_short[1]["cache_control"], serde_json::json!({"type": "ephemeral"}));

        // Final block of last user message has cache_control
        let msgs_short = req_short["messages"].as_array().expect("messages array");
        let last_msg_short = &msgs_short[msgs_short.len() - 1];
        let last_content_short = last_msg_short["content"].as_array().expect("content array");
        assert_eq!(
            last_content_short[last_content_short.len() - 1]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );

        // Case 2: CacheRetention::Long with supports_long_cache_retention = true
        let long_opts = StreamOptions {
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        };
        let req_long = build_anthropic_request(&model, &context, &long_opts, false);
        let sys_long = req_long["system"].as_array().expect("system array");
        assert_eq!(
            sys_long[0]["cache_control"],
            serde_json::json!({"type": "ephemeral", "ttl": "1h"})
        );
        let tools_long = req_long["tools"].as_array().expect("tools array");
        assert_eq!(
            tools_long[1]["cache_control"],
            serde_json::json!({"type": "ephemeral", "ttl": "1h"})
        );
        let msgs_long = req_long["messages"].as_array().expect("messages array");
        let last_msg_long = &msgs_long[msgs_long.len() - 1];
        let last_content_long = last_msg_long["content"].as_array().expect("content array");
        assert_eq!(
            last_content_long[last_content_long.len() - 1]["cache_control"],
            serde_json::json!({"type": "ephemeral", "ttl": "1h"})
        );

        // Case 3: CacheRetention::None
        let none_opts = StreamOptions {
            cache_retention: Some(CacheRetention::None),
            ..Default::default()
        };
        let req_none = build_anthropic_request(&model, &context, &none_opts, false);
        if let Some(sys_arr) = req_none["system"].as_array() {
            assert!(sys_arr[0].get("cache_control").is_none());
        }
        let tools_none = req_none["tools"].as_array().expect("tools array");
        assert!(tools_none[0].get("cache_control").is_none());
        assert!(tools_none[1].get("cache_control").is_none());
        let msgs_none = req_none["messages"].as_array().expect("messages array");
        let last_msg_none = &msgs_none[msgs_none.len() - 1];
        let last_content_none = last_msg_none["content"].as_array().expect("content array");
        assert!(last_content_none[last_content_none.len() - 1].get("cache_control").is_none());
    }

    #[test]
    fn oauth_uses_tools_system_and_rolling_message_breakpoints_within_four_and_separates_leading_system() {
        let model = test_model();
        let context = Context {
            system_prompt: Some("Base static prompt".to_string()),
            messages: vec![
                Message::System(SystemMessage {
                    content: "Compacted session summary".to_string(),
                    timestamp: 1,
                }),
                Message::User(UserMessage {
                    content: UserContent::Text("First user".to_string()),
                    timestamp: 2,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::Text(TextContent {
                        text: "First reply".to_string(),
                        text_signature: None,
                    })],
                    api: "anthropic-messages".to_string(),
                    provider: "anthropic".to_string(),
                    model: model.id.clone(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    timestamp: 3,
                }),
                Message::User(UserMessage {
                    content: UserContent::Text("Second user".to_string()),
                    timestamp: 4,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::Text(TextContent {
                        text: "Trailing assistant".to_string(),
                        text_signature: None,
                    })],
                    api: "anthropic-messages".to_string(),
                    provider: "anthropic".to_string(),
                    model: model.id.clone(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    timestamp: 5,
                }),
            ],
            tools: Some(vec![
                ToolDefinition {
                    name: "read".to_string(),
                    description: "Read".to_string(),
                    parameters: serde_json::json!({"type": "object"}),
                    input_examples: Vec::new(),
                },
                ToolDefinition {
                    name: "grep".to_string(),
                    description: "Grep".to_string(),
                    parameters: serde_json::json!({"type": "object"}),
                    input_examples: Vec::new(),
                },
            ]),
        };

        let opts = StreamOptions {
            cache_retention: Some(CacheRetention::Short),
            ..Default::default()
        };
        let req = build_anthropic_request(&model, &context, &opts, true);

        let sys = req["system"].as_array().expect("system array");
        assert_eq!(sys.len(), 3);
        assert!(sys[0].get("cache_control").is_none(), "short OAuth identity block must stay uncached");
        assert_eq!(sys[1]["text"], "Base static prompt");
        assert_eq!(sys[1]["cache_control"], serde_json::json!({"type": "ephemeral"}));
        assert_eq!(sys[2]["text"], "Compacted session summary");
        assert!(sys[2].get("cache_control").is_none(), "leading Message::System must sit in separate uncached block");

        let tools = req["tools"].as_array().expect("tools array");
        assert!(tools[0].get("cache_control").is_none());
        assert_eq!(tools[1]["cache_control"], serde_json::json!({"type": "ephemeral"}));

        let msgs = req["messages"].as_array().expect("messages array");
        // Both user messages (even with trailing assistant) get rolling cache breakpoints.
        assert_eq!(
            msgs[0]["content"][0]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );
        assert_eq!(
            msgs[2]["content"][0]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn anthropic_1h_cache_creation_bills_at_double_input_rate() {
        let model = test_model();
        let mut state = AnthropicStreamState::new(&model);
        let mut events = Vec::new();
        state.process_event_into(
            &SseEvent {
                event: Some("message_start".to_string()),
                data: serde_json::json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_1h",
                        "usage": {
                            "input_tokens": 100,
                            "output_tokens": 10,
                            "cache_creation_input_tokens": 1000,
                            "cache_read_input_tokens": 2000,
                            "cache_creation": {
                                "ephemeral_5m_input_tokens": 0,
                                "ephemeral_1h_input_tokens": 1000
                            }
                        }
                    }
                })
                .to_string(),
            },
            &mut events,
        );
        state.process_event_into(
            &SseEvent {
                event: Some("message_stop".to_string()),
                data: serde_json::json!({ "type": "message_stop" }).to_string(),
            },
            &mut events,
        );
        let msg = state.finish_into(&mut events);
        // 1h rate = 2 * input ($3.00 * 2 = $6.00/MTok) => 1000 tokens = $0.006.
        assert!((msg.usage.cost.cache_write - 0.006).abs() < 1e-9, "got {}", msg.usage.cost.cache_write);
    }

    #[test]
    fn test_thinking_budgets_adaptive_and_disabled_modes() {
        let mut model = test_model();
        model.max_tokens = 4096;
        model.reasoning = true;

        let context = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("Hello".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };

        // 1. Clamping test
        let (adj_max, adj_budget) = adjust_max_tokens_for_thinking(
            Some(4096),
            4096,
            &ThinkingLevel::High,
            None,
        );
        assert_eq!(adj_max, 4096);
        assert_eq!(adj_budget, 4096 - MIN_ANSWER_TOKENS);
        assert_eq!(clamp_thinking_budget_to_answer_room(16384, 4096), 3072);

        let budget_opts = StreamOptions {
            max_tokens: Some(4096),
            reasoning: Some(ThinkingLevel::High),
            ..Default::default()
        };
        let req_budget = build_anthropic_request(&model, &context, &budget_opts, false);
        assert_eq!(req_budget["max_tokens"], 4096);
        assert_eq!(req_budget["thinking"]["type"], "enabled");
        assert_eq!(req_budget["thinking"]["budget_tokens"], 3072);

        // 2. force_adaptive_thinking = Some(true)
        model.compat = Some(ModelCompat {
            force_adaptive_thinking: Some(true),
            ..Default::default()
        });
        let adaptive_opts = StreamOptions {
            reasoning: Some(ThinkingLevel::High),
            effort: Some(AnthropicEffort::High),
            thinking_display: Some(AnthropicThinkingDisplay::Summarized),
            ..Default::default()
        };
        let req_adaptive = build_anthropic_request(&model, &context, &adaptive_opts, false);
        assert_eq!(
            req_adaptive["thinking"],
            serde_json::json!({
                "type": "adaptive",
                "display": "summarized"
            })
        );
        assert_eq!(
            req_adaptive["output_config"],
            serde_json::json!({
                "effort": "high"
            })
        );

        // 3. Explicit off emitting {"type": "disabled"} (non-adaptive Claude 4.x model)
        model.compat = None;
        let off_opts = StreamOptions {
            reasoning: Some(ThinkingLevel::Off),
            ..Default::default()
        };
        let req_off = build_anthropic_request(&model, &context, &off_opts, false);
        assert_eq!(
            req_off["thinking"],
            serde_json::json!({
                "type": "disabled"
            })
        );
        assert!(req_off.get("output_config").is_none());
    }

    #[test]
    fn test_oauth_token_switches_to_bearer_and_maps_claude_code_tool_names() {
        let oauth_key = "sk-ant-oat-test-token-12345";
        assert!(is_oauth_token(oauth_key));
        assert!(!is_oauth_token("sk-ant-api-regular-key"));

        let model = test_model();
        let declared_tools = vec![
            ToolDefinition {
                name: "read".to_string(),
                description: "Read file".to_string(),
                parameters: serde_json::json!({"type": "object"}),
                input_examples: Vec::new(),
            },
            ToolDefinition {
                name: "custom_tool".to_string(),
                description: "Custom".to_string(),
                parameters: serde_json::json!({"type": "object"}),
                input_examples: Vec::new(),
            },
        ];

        let context = Context {
            system_prompt: Some("Custom system prompt".to_string()),
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Read file please".to_string()),
                    timestamp: 1,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::ToolCall(ToolCall {
                        id: "call_123".to_string(),
                        name: "read".to_string(),
                        arguments: serde_json::Map::new(),
                        arguments_error: None,
                        thought_signature: None,
                    })],
                    api: "anthropic-messages".to_string(),
                    provider: "anthropic".to_string(),
                    model: model.id.clone(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: 2,
                }),
            ],
            tools: Some(declared_tools.clone()),
        };

        let opts = StreamOptions {
            api_key: Some(oauth_key.to_string()),
            ..Default::default()
        };

        // Tool name mapping: read -> Read in request
        assert_eq!(to_claude_code_name("read"), "Read");
        assert_eq!(to_claude_code_name("BASH"), "Bash");
        assert_eq!(to_claude_code_name("custom_tool"), "custom_tool");

        let req = build_anthropic_request(&model, &context, &opts, true);

        // System prompt starts with Claude Code identity
        let sys_arr = req["system"].as_array().expect("system array");
        assert_eq!(
            sys_arr[0]["text"],
            "You are Claude Code, Anthropic's official CLI for Claude."
        );
        assert_eq!(sys_arr[1]["text"], "Custom system prompt");

        // Tool name mapped to "Read" in tools definition
        let tools = req["tools"].as_array().expect("tools array");
        assert_eq!(tools[0]["name"], "Read");
        assert_eq!(tools[1]["name"], "custom_tool");

        // Tool name in assistant message mapped to "Read"
        let msgs = req["messages"].as_array().expect("messages array");
        assert_eq!(msgs[1]["content"][0]["name"], "Read");

        // Beta headers: claude-code-20250219,oauth-2025-04-20
        let beta_headers = resolve_anthropic_beta_headers(&model, &opts, true);
        assert!(beta_headers.contains("claude-code-20250219"));
        assert!(beta_headers.contains("oauth-2025-04-20"));

        // Reverse tool name mapping in streamed ToolCall: Read -> read
        assert_eq!(from_claude_code_name("Read", &declared_tools), "read");
        assert_eq!(from_claude_code_name("custom_tool", &declared_tools), "custom_tool");

        let mut state = AnthropicStreamState::new(&model);
        state.set_oauth(true);
        state.set_declared_tools(declared_tools);

        let sse_event = SseEvent {
            event: Some("content_block_start".to_string()),
            data: serde_json::json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {
                    "type": "tool_use",
                    "id": "toolu_01",
                    "name": "Read",
                    "input": {}
                }
            }).to_string(),
        };
        let mut batch = Vec::new();
        state.process_event_into(&sse_event, &mut batch);
        assert!(matches!(batch.first(), Some(AssistantMessageEvent::Start { .. })));
        let tool_call_start = batch
            .iter()
            .find(|ev| matches!(ev, AssistantMessageEvent::ToolCallStart { .. }))
            .expect("expected ToolCallStart event");
        match tool_call_start {
            AssistantMessageEvent::ToolCallStart { partial, .. } => {
                match &partial.content[0] {
                    AssistantContentBlock::ToolCall(tc) => {
                        assert_eq!(tc.name, "read");
                    }
                    _ => panic!("expected ToolCall block"),
                }
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn test_build_anthropic_headers_avoids_duplicate_beta_header() {
        let model = test_model();
        let mut model_with_headers = model.clone();
        let mut m_headers = HashMap::new();
        m_headers.insert("anthropic-beta".to_string(), "custom-beta-1".to_string());
        m_headers.insert("x-custom-model-header".to_string(), "val1".to_string());
        model_with_headers.headers = Some(m_headers);

        let mut opts_headers = HashMap::new();
        opts_headers.insert("anthropic-beta".to_string(), "custom-beta-2".to_string());
        opts_headers.insert("x-custom-opt-header".to_string(), "val2".to_string());
        let options = StreamOptions {
            api_key: Some("test-key".to_string()),
            headers: Some(opts_headers),
            ..Default::default()
        };

        let headers = build_anthropic_headers(&model_with_headers, &options, false);

        let beta_headers: Vec<&(String, String)> = headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
            .collect();

        assert_eq!(beta_headers.len(), 1, "anthropic-beta header must appear exactly once");
        assert!(headers.iter().any(|(k, v)| k == "x-custom-model-header" && v == "val1"));
        assert!(headers.iter().any(|(k, v)| k == "x-custom-opt-header" && v == "val2"));
    }

    #[test]
    fn test_resolve_anthropic_beta_headers_deduplicates_non_consecutive() {
        let mut model = test_model();
        let mut opts_headers = HashMap::new();
        opts_headers.insert(
            "anthropic-beta".to_string(),
            "beta-1,beta-2,beta-1,beta-3,beta-2,beta-1".to_string(),
        );
        let options = StreamOptions {
            headers: Some(opts_headers),
            ..Default::default()
        };

        let result = resolve_anthropic_beta_headers(&model, &options, false);
        assert_eq!(result, "beta-1,beta-2,beta-3");

        // Model-level and request-level anthropic-beta headers must merge additively.
        let mut model_headers = HashMap::new();
        model_headers.insert(
            "Anthropic-Beta".to_string(),
            "model-beta-1, beta-2".to_string(),
        );
        model.headers = Some(model_headers);
        let merged = resolve_anthropic_beta_headers(&model, &options, false);
        assert_eq!(merged, "model-beta-1,beta-2,beta-1,beta-3");
    }

    #[test]
    fn thinking_budget_never_exceeds_model_max_tokens() {
        let mut model = test_model();
        model.max_tokens = 1000;
        model.reasoning = true;

        let context = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("Hello".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };
        let options = StreamOptions {
            reasoning: Some(ThinkingLevel::High),
            ..Default::default()
        };

        let req = build_anthropic_request(&model, &context, &options, false);
        assert_eq!(req["max_tokens"], 1000);
        assert!(
            req.get("thinking").is_none(),
            "a ceiling that cannot fit the 1024-token floor must omit thinking, got: {}",
            req["thinking"]
        );
    }

    #[test]
    fn adjust_max_tokens_for_thinking_saturates_on_overflow() {
        let (max_tokens, thinking_budget) = adjust_max_tokens_for_thinking(
            Some(u64::MAX),
            8_192,
            &ThinkingLevel::High,
            None,
        );
        assert_eq!(max_tokens, 8_192);
        assert_eq!(thinking_budget, 8_192 - MIN_ANSWER_TOKENS);
    }

    #[test]
    fn test_claude_code_name_roundtrip_snake_case() {
        assert_eq!(to_claude_code_name("web_search"), "WebSearch");
        assert_eq!(to_claude_code_name("web_fetch"), "WebFetch");
        assert_eq!(to_claude_code_name("web_research"), "WebResearch");

        let declared = vec![
            ToolDefinition {
                name: "web_search".to_string(),
                description: "Search".to_string(),
                parameters: serde_json::json!({}),
                input_examples: Vec::new(),
            },
            ToolDefinition {
                name: "web_fetch".to_string(),
                description: "Fetch".to_string(),
                parameters: serde_json::json!({}),
                input_examples: Vec::new(),
            },
            ToolDefinition {
                name: "web_research".to_string(),
                description: "Research".to_string(),
                parameters: serde_json::json!({}),
                input_examples: Vec::new(),
            },
        ];
        assert_eq!(from_claude_code_name("WebSearch", &declared), "web_search");
        assert_eq!(from_claude_code_name("WebFetch", &declared), "web_fetch");
        assert_eq!(from_claude_code_name("WebResearch", &declared), "web_research");
    }

    #[test]
    fn empty_base_url_defaults_to_official_anthropic_endpoint() {
        assert_eq!(
            anthropic_messages_url(""),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("   "),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn thinking_omitted_when_max_tokens_cannot_fit_floor_plus_answer() {
        let mut model = test_model();
        model.max_tokens = 1500;
        model.reasoning = true;
        let context = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("Hello".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };
        let options = StreamOptions {
            max_tokens: Some(1500),
            reasoning: Some(ThinkingLevel::Minimal),
            ..Default::default()
        };
        let req = build_anthropic_request(&model, &context, &options, false);
        assert_eq!(req["max_tokens"], 1500);
        assert!(
            req.get("thinking").is_none(),
            "max_tokens < 2048 cannot fit >=1024 thinking + >=1024 answer: {req}"
        );
    }

    #[test]
    fn message_stop_refusal_and_error_close_open_blocks_and_emit_error() {
        let model = test_model();
        let mut state = AnthropicStreamState::new(&model);
        let mut events = Vec::new();

        for ev in [
            SseEvent {
                event: Some("message_start".to_string()),
                data: serde_json::json!({
                    "type": "message_start",
                    "message": { "id": "msg_refusal", "usage": { "input_tokens": 5, "output_tokens": 1 } }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": { "type": "text", "text": "" }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": { "type": "thinking", "thinking": "" }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("message_delta".to_string()),
                data: serde_json::json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": "refusal" },
                    "usage": { "output_tokens": 2 }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("message_stop".to_string()),
                data: serde_json::json!({ "type": "message_stop" }).to_string(),
            },
        ] {
            state.process_event_into(&ev, &mut events);
        }

        // SSE index 0 (text, content_index 1) and SSE index 1 (thinking, content_index 0)
        // close in sorted SSE index order: content_index 1 first, then content_index 0.
        let end_indices: Vec<usize> = events
            .iter()
            .filter_map(|e| match e {
                AssistantMessageEvent::ThinkingEnd { content_index, .. } => Some(*content_index),
                AssistantMessageEvent::TextEnd { content_index, .. } => Some(*content_index),
                _ => None,
            })
            .collect();
        assert_eq!(end_indices, vec![1, 0]);
        assert!(matches!(
            events.last(),
            Some(AssistantMessageEvent::Error {
                reason: StopReason::Refusal,
                ..
            })
        ));

        // Same for `error` event with an open block.
        let mut err_state = AnthropicStreamState::new(&model);
        let mut err_events = Vec::new();
        err_state.process_event_into(
            &SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": { "type": "text", "text": "partial" }
                })
                .to_string(),
            },
            &mut err_events,
        );
        err_state.process_event_into(
            &SseEvent {
                event: Some("error".to_string()),
                data: serde_json::json!({
                    "type": "error",
                    "error": { "message": "Overloaded" }
                })
                .to_string(),
            },
            &mut err_events,
        );
        assert!(err_events
            .iter()
            .any(|e| matches!(e, AssistantMessageEvent::TextEnd { .. })));
        assert!(matches!(
            err_events.last(),
            Some(AssistantMessageEvent::Error {
                reason: StopReason::Error,
                ..
            })
        ));
    }

    #[test]
    fn skips_empty_blocks_empty_assistant_turns_and_unsigned_thinking() {
        let mut model = test_model();
        let context = Context {
            system_prompt: None,
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Blocks(vec![
                        UserContentBlock::Text(TextContent {
                            text: "   ".to_string(),
                            text_signature: None,
                        }),
                        UserContentBlock::Text(TextContent {
                            text: "Hi".to_string(),
                            text_signature: None,
                        }),
                    ]),
                    timestamp: 1,
                }),
                // Assistant message containing only empty text + unsigned thinking -> skipped.
                Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContentBlock::Thinking(ThinkingContent {
                            thinking: "unsigned".to_string(),
                            thinking_signature: None,
                            redacted: None,
                        }),
                        AssistantContentBlock::Text(TextContent {
                            text: "".to_string(),
                            text_signature: None,
                        }),
                    ],
                    api: "anthropic-messages".to_string(),
                    provider: "anthropic".to_string(),
                    model: model.id.clone(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    timestamp: 2,
                }),
                Message::User(UserMessage {
                    content: UserContent::Text("Follow-up".to_string()),
                    timestamp: 3,
                }),
            ],
            tools: None,
        };

        let req = build_anthropic_request(&model, &context, &StreamOptions::default(), false);
        let msgs = req["messages"].as_array().expect("messages array");
        // Empty assistant turn was skipped and consecutive user turns merged.
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["role"], "user");
        let parts = msgs[0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["text"], "Hi");
        assert_eq!(parts[1]["text"], "Follow-up");

        // With allow_empty_signature = Some(true), unsigned thinking is retained.
        model.compat = Some(ModelCompat {
            allow_empty_signature: Some(true),
            ..Default::default()
        });
        let req_allowed =
            build_anthropic_request(&model, &context, &StreamOptions::default(), false);
        let msgs_allowed = req_allowed["messages"].as_array().expect("messages array");
        assert_eq!(msgs_allowed.len(), 3);
        assert_eq!(msgs_allowed[1]["role"], "assistant");
        assert_eq!(msgs_allowed[1]["content"][0]["type"], "thinking");
        assert_eq!(msgs_allowed[1]["content"][0]["thinking"], "unsigned");
    }

    #[test]
    fn anthropic_multi_block_tool_call_delta_preserves_prior_blocks() {
        let model = test_model();
        let mut state = AnthropicStreamState::new(&model);
        let mut events = Vec::new();

        for ev in [
            SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": { "type": "text", "text": "Checking..." }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("content_block_stop".to_string()),
                data: serde_json::json!({ "type": "content_block_stop", "index": 0 }).to_string(),
            },
            SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": { "type": "tool_use", "id": "toolu_1", "name": "ping" }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("content_block_delta".to_string()),
                data: serde_json::json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": { "type": "input_json_delta", "partial_json": "{\"ok\":true}" }
                })
                .to_string(),
            },
        ] {
            state.process_event_into(&ev, &mut events);
        }

        let delta = events
            .iter()
            .find_map(|e| match e {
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
    fn build_anthropic_headers_trims_and_ignores_blank_api_key_and_hashes_long_ids() {
        let model = test_model();
        let blank_opts = StreamOptions {
            api_key: Some("   \t\n ".to_string()),
            ..Default::default()
        };
        let blank_headers = build_anthropic_headers(&model, &blank_opts, false);
        assert!(
            !blank_headers.iter().any(|(k, _)| k == "x-api-key" || k == "authorization"),
            "whitespace-only api_key must not emit auth headers: {blank_headers:?}"
        );

        let padded_opts = StreamOptions {
            api_key: Some("  sk-ant-test-key \n".to_string()),
            ..Default::default()
        };
        let padded_headers = build_anthropic_headers(&model, &padded_opts, false);
        assert!(
            padded_headers
                .iter()
                .any(|(k, v)| k == "x-api-key" && v == "sk-ant-test-key"),
            "api_key must be trimmed before building x-api-key header: {padded_headers:?}"
        );

        let prefix = "x".repeat(70);
        let id_a = normalize_anthropic_tool_call_id(&format!("{prefix}_a"));
        let id_b = normalize_anthropic_tool_call_id(&format!("{prefix}_b"));
        assert!(id_a.len() <= 64 && id_b.len() <= 64);
        assert_ne!(id_a, id_b);
    }

    #[test]
    fn messages_url_preserves_query_params() {
        assert_eq!(
            anthropic_messages_url("https://proxy.example.com/v1?api-version=2024"),
            "https://proxy.example.com/v1/messages?api-version=2024"
        );
        assert_eq!(
            anthropic_messages_url("https://proxy.example.com?api-version=2024"),
            "https://proxy.example.com/v1/messages?api-version=2024"
        );
        assert_eq!(
            anthropic_messages_url("https://proxy.example.com/v1/messages/?api-version=2024"),
            "https://proxy.example.com/v1/messages?api-version=2024"
        );
    }

    #[test]
    fn anthropic_ignores_events_after_terminal_error_and_preserves_stop_reason() {
        let model = test_model();
        let mut state = AnthropicStreamState::new(&model);
        let mut events = Vec::new();

        state.process_event_into(
            &SseEvent {
                event: Some("error".to_string()),
                data: serde_json::json!({
                    "type": "error",
                    "error": { "message": "Overloaded" }
                })
                .to_string(),
            },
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

        for ev in [
            SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": { "type": "text", "text": "trailing" }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("message_delta".to_string()),
                data: serde_json::json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": "end_turn" }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("message_stop".to_string()),
                data: serde_json::json!({ "type": "message_stop" }).to_string(),
            },
        ] {
            state.process_event_into(&ev, &mut events);
        }

        assert_eq!(events.len(), len_after_error);
        assert_eq!(state.output.stop_reason, StopReason::Error);
        assert_eq!(state.output.error_message.as_deref(), Some("Overloaded"));

        // Even before `done` is set, a subsequent `message_delta` cannot overwrite `Error`.
        let mut refusal_state = AnthropicStreamState::new(&model);
        let mut refusal_events = Vec::new();
        refusal_state.process_event_into(
            &SseEvent {
                event: Some("message_delta".to_string()),
                data: serde_json::json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": "refusal" }
                })
                .to_string(),
            },
            &mut refusal_events,
        );
        refusal_state.process_event_into(
            &SseEvent {
                event: Some("message_delta".to_string()),
                data: serde_json::json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": "end_turn" }
                })
                .to_string(),
            },
            &mut refusal_events,
        );
        refusal_state.process_event_into(
            &SseEvent {
                event: Some("message_stop".to_string()),
                data: serde_json::json!({ "type": "message_stop" }).to_string(),
            },
            &mut refusal_events,
        );
        assert_eq!(refusal_state.output.stop_reason, StopReason::Refusal);
    }

    #[test]
    fn claude_5_plus_uses_adaptive_thinking_and_maps_reasoning_level_to_effort() {
        for id in ["claude-fable-5-2", "claude-opus-5-5", "claude-mythos-6-0"] {
            let model = Model {
                id: id.to_string(),
                name: id.to_string(),
                api: "anthropic-messages".to_string(),
                provider: "anthropic".to_string(),
                base_url: "https://api.anthropic.com/v1".to_string(),
                reasoning: true,
                input: vec!["text".to_string()],
                cost: ModelCost::default(),
                context_window: 1_000_000,
                max_tokens: 128_000,
                headers: None,
                compat: None,
                thinking_level_map: None,
                tier: None,
            };
            let context = Context {
                system_prompt: None,
                messages: vec![Message::User(UserMessage {
                    content: UserContent::Text("Solve".to_string()),
                    timestamp: 0,
                })],
                tools: None,
            };
            let opts = StreamOptions {
                reasoning: Some(ThinkingLevel::Xhigh),
                ..Default::default()
            };
            let beta = resolve_anthropic_beta_headers(&model, &opts, false);
            assert!(
                !beta.contains("interleaved-thinking"),
                "{id} must omit legacy interleaved-thinking beta: {beta}"
            );

            let req = build_anthropic_request(&model, &context, &opts, false);
            assert_eq!(
                req["thinking"],
                serde_json::json!({ "type": "adaptive", "display": "summarized" }),
                "{id} adaptive thinking payload"
            );
            assert_eq!(
                req["output_config"],
                serde_json::json!({ "effort": "xhigh" }),
                "{id} must map ThinkingLevel::Xhigh to output_config.effort"
            );

            let req_off = build_anthropic_request(
                &model,
                &context,
                &StreamOptions {
                    reasoning: Some(ThinkingLevel::Off),
                    ..Default::default()
                },
                false,
            );
            assert!(
                req_off.get("thinking").is_none(),
                "{id} must not emit thinking.type=disabled (HTTP 400): {req_off}"
            );
        }
    }

    #[test]
    fn tool_use_preserves_prepopulated_input_when_no_input_json_delta_arrives() {
        let model = test_model();
        let mut state = AnthropicStreamState::new(&model);
        let mut events = Vec::new();

        for ev in [
            SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_prepop",
                        "name": "read",
                        "input": { "path": "Cargo.toml", "limit": 20 }
                    }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("content_block_stop".to_string()),
                data: serde_json::json!({ "type": "content_block_stop", "index": 0 }).to_string(),
            },
        ] {
            state.process_event_into(&ev, &mut events);
        }

        let end_tc = events
            .iter()
            .find_map(|e| match e {
                AssistantMessageEvent::ToolCallEnd { tool_call, .. } => Some(tool_call),
                _ => None,
            })
            .expect("ToolCallEnd emitted");
        assert_eq!(end_tc.arguments.get("path").and_then(|v| v.as_str()), Some("Cargo.toml"));
        assert_eq!(end_tc.arguments.get("limit").and_then(|v| v.as_i64()), Some(20));
        assert_eq!(end_tc.arguments_error, None);

        // Also verify finish_into (message_stop without explicit content_block_stop) preserves input.
        let mut state_no_stop = AnthropicStreamState::new(&model);
        let mut events_no_stop = Vec::new();
        for ev in [
            SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_prepop_nostop",
                        "name": "read",
                        "input": { "path": "Cargo.toml", "limit": 20 }
                    }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("message_stop".to_string()),
                data: serde_json::json!({ "type": "message_stop" }).to_string(),
            },
        ] {
            state_no_stop.process_event_into(&ev, &mut events_no_stop);
        }

        let finish_tc = events_no_stop
            .iter()
            .find_map(|e| match e {
                AssistantMessageEvent::ToolCallEnd { tool_call, .. } => Some(tool_call),
                _ => None,
            })
            .expect("ToolCallEnd emitted on finish_into");
        assert_eq!(
            finish_tc.arguments.get("path").and_then(|v| v.as_str()),
            Some("Cargo.toml"),
            "finish_into must preserve pre-populated tool_use.input when no input_json_delta arrived"
        );
        assert_eq!(finish_tc.arguments.get("limit").and_then(|v| v.as_i64()), Some(20));
        assert_eq!(finish_tc.arguments_error, None);
    }

    #[test]
    fn adaptive_compat_off_omits_disabled_thinking_override_and_explicit_budget_expands_max_tokens() {
        let mut model = test_model();
        model.id = "claude-sonnet-4-5".to_string();
        model.max_tokens = 64_000;
        model.compat = Some(ModelCompat {
            force_adaptive_thinking: Some(true),
            ..Default::default()
        });
        let ctx = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };
        let req_off = build_anthropic_request(
            &model,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Off),
                ..Default::default()
            },
            false,
        );
        assert!(
            req_off.get("thinking").is_none(),
            "force_adaptive_thinking + Off must not emit thinking.type=disabled: {req_off}"
        );

        model.compat = None;
        let req_budget = build_anthropic_request(
            &model,
            &ctx,
            &StreamOptions {
                max_tokens: Some(2048),
                reasoning: Some(ThinkingLevel::Low),
                thinking_budget_tokens: Some(16_384),
                ..Default::default()
            },
            false,
        );
        assert_eq!(req_budget["max_tokens"], 2048 + 16_384);
        assert_eq!(req_budget["thinking"]["budget_tokens"], 16_384);
    }

    #[test]
    fn sse_error_event_with_non_json_payload_terminates_with_error() {
        let model = test_model();
        let mut state = AnthropicStreamState::new(&model);
        let mut events = Vec::new();
        state.process_event_into(
            &SseEvent {
                event: Some("error".to_string()),
                data: "upstream gateway 502 bad gateway".to_string(),
            },
            &mut events,
        );
        assert_eq!(state.output.stop_reason, StopReason::Error);
        assert!(
            state
                .output
                .error_message
                .as_deref()
                .is_some_and(|m| m.contains("502")),
            "expected error message to preserve raw error payload"
        );
        assert!(events
            .iter()
            .any(|e| matches!(e, AssistantMessageEvent::Error { reason: StopReason::Error, .. })));
    }

    #[test]
    fn omitted_thinking_under_floor_preserves_temperature_and_forced_adaptive_defaults_on() {
        let mut model = test_model();
        model.max_tokens = 1500;
        model.reasoning = true;
        let ctx = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("Hello".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };
        let req = build_anthropic_request(
            &model,
            &ctx,
            &StreamOptions {
                max_tokens: Some(1500),
                reasoning: Some(ThinkingLevel::Minimal),
                temperature: Some(0.3),
                ..Default::default()
            },
            false,
        );
        assert!(req.get("thinking").is_none());
        assert_eq!(req["max_tokens"], 1500);
        assert_eq!(req["temperature"], 0.3);

        let mut adaptive_model = test_model();
        adaptive_model.id = "claude-opus-5-5".to_string();
        adaptive_model.reasoning = true;
        adaptive_model.compat = Some(ModelCompat {
            force_adaptive_thinking: Some(true),
            ..Default::default()
        });
        let req_default =
            build_anthropic_request(&adaptive_model, &ctx, &StreamOptions::default(), false);
        assert_eq!(req_default["thinking"]["type"], "adaptive");
    }

    #[test]
    fn batch2_anthropic_1h_gate_block_binding_tool_choice_and_stream_usage() {
        let ctx = Context {
            system_prompt: Some("sys".to_string()),
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            })],
            tools: Some(vec![ToolDefinition {
                name: "t".to_string(),
                description: "d".to_string(),
                parameters: serde_json::json!({"type": "object"}),
                input_examples: Vec::new(),
            }]),
        };

        let mut claude3 = test_model();
        claude3.id = "claude-3-7-sonnet-latest".to_string();
        claude3.compat = Some(ModelCompat {
            supports_mid_convo_effort: Some(true),
            ..Default::default()
        });
        let req3 = build_anthropic_request(
            &claude3,
            &ctx,
            &StreamOptions {
                cache_retention: Some(CacheRetention::Long),
                reasoning: Some(ThinkingLevel::Low),
                tool_choice: Some(ToolChoice::None),
                ..Default::default()
            },
            false,
        );
        assert!(req3["system"][0]["cache_control"].get("ttl").is_none());
        assert_eq!(req3["tool_choice"]["type"], "none");
        assert_eq!(
            req3["thinking"]["block_binding"]["prefix_mismatch_behavior"],
            "drop_block"
        );

        let mut proxy_claude4 = test_model();
        proxy_claude4.base_url = "https://proxy.example.com/v1".to_string();
        proxy_claude4.compat = None;
        let req_proxy = build_anthropic_request(
            &proxy_claude4,
            &ctx,
            &StreamOptions {
                cache_retention: Some(CacheRetention::Long),
                ..Default::default()
            },
            false,
        );
        assert!(req_proxy["system"][0]["cache_control"].get("ttl").is_none());

        let mut st = AnthropicStreamState::new(&test_model());
        let mut out = Vec::new();
        st.process_event_into(
            &SseEvent {
                event: Some("message_start".to_string()),
                data: serde_json::json!({
                    "type": "message_start",
                    "message": { "usage": { "input_tokens": 120, "cache_read_input_tokens": 80, "output_tokens": 1 } }
                })
                .to_string(),
            },
            &mut out,
        );
        st.process_event_into(
            &SseEvent {
                event: Some("message_delta".to_string()),
                data: serde_json::json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": "model_context_window_exceeded" },
                    "usage": { "input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 45 }
                })
                .to_string(),
            },
            &mut out,
        );
        assert_eq!(st.output.stop_reason, StopReason::ContextExceeded);
        assert_eq!(st.output.usage.input, 120);
        assert_eq!(st.output.usage.cache_read, 80);
        assert_eq!(st.output.usage.output, 45);

        // OAuth reverse map roundtrip & cache_write_1h preservation
        let tools_collision = vec![
            ToolDefinition {
                name: "read".to_string(),
                description: "r".to_string(),
                parameters: serde_json::json!({"type": "object"}),
                input_examples: Vec::new(),
            },
            ToolDefinition {
                name: "Read".to_string(),
                description: "R".to_string(),
                parameters: serde_json::json!({"type": "object"}),
                input_examples: Vec::new(),
            },
            ToolDefinition {
                name: "web_fetch".to_string(),
                description: "wf".to_string(),
                parameters: serde_json::json!({"type": "object"}),
                input_examples: Vec::new(),
            },
            ToolDefinition {
                name: "webfetch".to_string(),
                description: "wf2".to_string(),
                parameters: serde_json::json!({"type": "object"}),
                input_examples: Vec::new(),
            },
        ];
        assert_eq!(from_claude_code_name("Read", &tools_collision), "Read");
        assert_eq!(from_claude_code_name("read", &tools_collision), "read");
        assert_eq!(from_claude_code_name("WebFetch", &tools_collision), "web_fetch");
        assert_eq!(from_claude_code_name("webfetch", &tools_collision), "webfetch");

        let mut st_1h = AnthropicStreamState::new(&test_model());
        let mut out_1h = Vec::new();
        st_1h.process_event_into(
            &SseEvent {
                event: Some("message_start".to_string()),
                data: serde_json::json!({
                    "type": "message_start",
                    "message": { "usage": {
                        "input_tokens": 10,
                        "cache_creation_input_tokens": 1000,
                        "cache_creation": { "ephemeral_1h_input_tokens": 1000 },
                        "output_tokens": 1
                    } }
                })
                .to_string(),
            },
            &mut out_1h,
        );
        st_1h.process_event_into(
            &SseEvent {
                event: Some("message_delta".to_string()),
                data: serde_json::json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": "end_turn" },
                    "usage": {
                        "input_tokens": 0,
                        "cache_creation_input_tokens": 0,
                        "cache_creation": { "ephemeral_1h_input_tokens": 0 },
                        "output_tokens": 20
                    }
                })
                .to_string(),
            },
            &mut out_1h,
        );
        assert!(st_1h.output.usage.cost.cache_write > 0.005);
    }

    #[test]
    fn review_fixes_forced_tool_choice_suppresses_thinking_and_oauth_collision() {
        let mut opus = crate::catalog::resolve_model("anthropic", Some("claude-opus-5-5")).unwrap();
        let ctx = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            })],
            tools: Some(vec![
                ToolDefinition {
                    name: "Read".to_string(),
                    description: "R".to_string(),
                    parameters: serde_json::json!({"type": "object"}),
                    input_examples: Vec::new(),
                },
                ToolDefinition {
                    name: "read".to_string(),
                    description: "r".to_string(),
                    parameters: serde_json::json!({"type": "object"}),
                    input_examples: Vec::new(),
                },
            ]),
        };
        let req_forced = build_anthropic_request(
            &opus,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::High),
                tool_choice: Some(ToolChoice::Tool("read".to_string())),
                ..Default::default()
            },
            true,
        );
        assert!(req_forced.get("thinking").is_none());
        assert_eq!(req_forced["tool_choice"], serde_json::json!({ "type": "tool", "name": "read" }));
        assert_eq!(req_forced["tools"][0]["eager_input_streaming"], true);

        // Non-official proxy omits eager_input_streaming
        opus.base_url = "https://proxy.example.com/v1".to_string();
        let req_proxy = build_anthropic_request(&opus, &ctx, &StreamOptions::default(), false);
        assert!(req_proxy["tools"][0].get("eager_input_streaming").is_none());

        // ThinkingDisplay::Updates beta omitted when thinking is suppressed
        let betas = resolve_anthropic_beta_headers(
            &opus,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Off),
                thinking_display: Some(AnthropicThinkingDisplay::Updates),
                ..Default::default()
            },
            false,
        );
        assert!(!betas.contains("thinking-display-updates-2026-08-18"));

        // Mismatched forces_tool_use with empty tools preserves thinking & matching updates beta
        let toolless_ctx = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };
        let opts_req = StreamOptions {
            reasoning: Some(ThinkingLevel::High),
            tool_choice: Some(ToolChoice::Required),
            thinking_display: Some(AnthropicThinkingDisplay::Updates),
            ..Default::default()
        };
        let req_toolless = build_anthropic_request(&opus, &toolless_ctx, &opts_req, false);
        assert!(req_toolless.get("thinking").is_some());
        let betas_toolless = resolve_anthropic_beta_headers_for_context(&opus, false, &opts_req, false);
        assert!(betas_toolless.contains("thinking-display-updates-2026-08-18"));
    }

    #[test]
    fn unit3_anthropic_overflow_interleaved_gate_ensure_started_and_thinking_map() {
        // 1. First-delta MAX_TOOL_ARGS_BYTES overflow must propagate arguments_error
        let mut model = Model {
            id: "claude-sonnet-4-5".to_string(),
            name: "Claude Sonnet 4.5".to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            reasoning: true,
            max_tokens: 16384,
            ..Default::default()
        };
        let mut state = AnthropicStreamState::new(&model);
        let mut events = Vec::new();
        // Omit message_start to verify ensure_started emits Start on content_block_start
        state.process_event_into(
            &SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({
                    "index": 0,
                    "content_block": { "type": "tool_use", "id": "tu_1", "name": "write", "input": {} }
                })
                .to_string(),
            },
            &mut events,
        );
        assert!(
            matches!(events.first(), Some(AssistantMessageEvent::Start { .. })),
            "ensure_started must emit Start when message_start is omitted: {events:?}"
        );
        let one_mib = "a".repeat(1024 * 1024);
        let chunk_json = serde_json::json!({
            "index": 0,
            "delta": { "type": "input_json_delta", "partial_json": one_mib }
        })
        .to_string();
        for _ in 0..17 {
            state.process_event_into(
                &SseEvent {
                    event: Some("content_block_delta".to_string()),
                    data: chunk_json.clone(),
                },
                &mut events,
            );
        }
        state.process_event_into(
            &SseEvent {
                event: Some("content_block_stop".to_string()),
                data: serde_json::json!({ "index": 0 }).to_string(),
            },
            &mut events,
        );
        let final_msg = state.finish_into(&mut events);
        let tc = &final_msg.tool_calls()[0];
        assert!(
            tc.arguments_error
                .as_deref()
                .is_some_and(|e| e.contains("exceeded maximum size")),
            "first-delta overflow must set arguments_error: {tc:?}"
        );

        // 2. Claude 3.7 must not receive interleaved-thinking-2025-05-14 unless explicitly requested
        let mut c37 = model.clone();
        c37.id = "claude-3-7-sonnet-20250219".to_string();
        let beta_37 = resolve_anthropic_beta_headers(
            &c37,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Low),
                max_tokens: Some(8192),
                ..Default::default()
            },
            false,
        );
        assert!(
            !beta_37.contains("interleaved-thinking-2025-05-14"),
            "Claude 3.7 must omit Claude-4+ interleaved beta by default: {beta_37}"
        );

        // 3. thinking_level_map remaps levels and null suppresses thinking
        model.thinking_level_map = Some(HashMap::from([
            ("minimal".to_string(), Some("low".to_string())),
            ("high".to_string(), None),
        ]));
        let ctx = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            })],
            tools: None,
        };
        let req_mapped = build_anthropic_request(
            &model,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Minimal),
                max_tokens: Some(16384),
                ..Default::default()
            },
            false,
        );
        assert_eq!(req_mapped["thinking"]["type"], "enabled");
        assert_eq!(req_mapped["thinking"]["budget_tokens"], 2048);

        let req_null = build_anthropic_request(
            &model,
            &ctx,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::High),
                max_tokens: Some(16384),
                ..Default::default()
            },
            false,
        );
        assert!(req_null.get("thinking").is_none());
    }

    #[test]
    fn oauth_stream_state_caches_reverse_tool_map_across_tool_calls() {
        let model = Model {
            id: "claude-sonnet-4-5".to_string(),
            name: "Claude Sonnet 4.5".to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: "https://api.anthropic.com".to_string(),
            ..Default::default()
        };
        let declared = vec![
            ToolDefinition {
                name: "Read".to_string(),
                description: "Cap Read".to_string(),
                parameters: serde_json::json!({"type": "object"}),
                input_examples: Vec::new(),
            },
            ToolDefinition {
                name: "read".to_string(),
                description: "Lower read".to_string(),
                parameters: serde_json::json!({"type": "object"}),
                input_examples: Vec::new(),
            },
            ToolDefinition {
                name: "web_fetch".to_string(),
                description: "Fetch".to_string(),
                parameters: serde_json::json!({"type": "object"}),
                input_examples: Vec::new(),
            },
        ];
        let mut st = AnthropicStreamState::new(&model);
        st.set_oauth(true);
        st.set_declared_tools(declared.clone());
        assert_eq!(st.resolve_oauth_tool_name("Read"), "Read");
        assert_eq!(st.resolve_oauth_tool_name("read"), "read");
        assert_eq!(st.resolve_oauth_tool_name("WebFetch"), "web_fetch");
        assert_eq!(
            st.resolve_oauth_tool_name("unknown_tool"),
            from_claude_code_name("unknown_tool", &declared)
        );
    }

    #[test]
    fn build_anthropic_request_ref_matches_build_anthropic_request() {
        let model = Model {
            id: "claude-sonnet-4-5".to_string(),
            name: "Claude Sonnet 4.5".to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: "https://api.anthropic.com".to_string(),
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
            cache_retention: Some(CacheRetention::Short),
            max_tokens: Some(1024),
            ..Default::default()
        };
        assert_eq!(
            build_anthropic_request_ref(&model, ContextRef::from(&ctx), &opts, false),
            build_anthropic_request(&model, &ctx, &opts, false)
        );
        assert_eq!(
            build_anthropic_request_ref(&model, ContextRef::from(&ctx), &opts, true),
            build_anthropic_request(&model, &ctx, &opts, true)
        );
    }

    #[test]
    fn anthropic_serializes_input_examples_only_on_official_host() {
        let official = Model {
            id: "claude-sonnet-4-5".to_string(),
            name: "Claude Sonnet 4.5".to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: "https://api.anthropic.com".to_string(),
            ..Default::default()
        };
        let mut proxy = official.clone();
        proxy.base_url = "https://proxy.example.com/anthropic".to_string();

        let ctx = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 1,
            })],
            tools: Some(vec![ToolDefinition {
                name: "edit".to_string(),
                description: "Edit a file".to_string(),
                parameters: serde_json::json!({"type": "object"}),
                input_examples: vec![serde_json::json!({"path": "src/lib.rs", "oldText": "a", "newText": "b"})],
            }]),
        };
        let opts = StreamOptions::default();

        let official_req = build_anthropic_request(&official, &ctx, &opts, false);
        let official_tool = &official_req["tools"][0];
        assert!(official_tool.get("input_examples").is_some(), "official host must emit input_examples");
        assert_eq!(official_tool["description"].as_str(), Some("Edit a file"));

        let official_headers =
            build_anthropic_headers_for_context_with_examples(&official, true, true, &opts, false);
        let beta = official_headers
            .iter()
            .find(|(k, _)| k == "anthropic-beta")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        assert!(
            beta.contains("advanced-tool-use-2025-11-20"),
            "official host with input_examples must emit beta header: {beta}"
        );

        let proxy_req = build_anthropic_request(&proxy, &ctx, &opts, false);
        let proxy_tool = &proxy_req["tools"][0];
        assert!(proxy_tool.get("input_examples").is_none(), "proxy host must omit input_examples");
        assert!(
            proxy_tool["description"]
                .as_str()
                .unwrap_or("")
                .contains("Examples:"),
            "proxy host must append compact Examples: summary to description"
        );
        let proxy_headers =
            build_anthropic_headers_for_context_with_examples(&proxy, true, false, &opts, false);
        let proxy_beta = proxy_headers
            .iter()
            .find(|(k, _)| k == "anthropic-beta")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        assert!(!proxy_beta.contains("advanced-tool-use-2025-11-20"));
    }

    #[test]
    fn anthropic_review_fixes_budget_thinking_map_headers_ordering_and_usage() {
        // 1. adjust_max_tokens_for_thinking reserves MIN_ANSWER_TOKENS room.
        let (max_low, bud_low) = adjust_max_tokens_for_thinking(
            Some(500),
            8192,
            &ThinkingLevel::Low,
            None,
        );
        assert_eq!((max_low, bud_low), (3072, 2048));
        let (max_min, bud_min) = adjust_max_tokens_for_thinking(
            Some(500),
            8192,
            &ThinkingLevel::Minimal,
            None,
        );
        assert_eq!((max_min, bud_min), (2048, 1024));
        let mut model = test_model();
        let req_min = build_anthropic_request(
            &model,
            &Context::default(),
            &StreamOptions {
                max_tokens: Some(500),
                reasoning: Some(ThinkingLevel::Minimal),
                ..Default::default()
            },
            false,
        );
        assert_eq!(req_min["thinking"]["type"], "enabled");
        assert_eq!(req_min["thinking"]["budget_tokens"], 1024);
        assert_eq!(req_min["max_tokens"], 2048);

        // 2. thinking_level_map mapping "off" -> "low" agrees between beta headers and body.
        model.id = "claude-sonnet-4-5".to_string();
        model.name = "Claude Sonnet 4.5".to_string();
        model.thinking_level_map = Some(HashMap::from([("off".to_string(), Some("low".to_string()))]));
        let opts_off = StreamOptions {
            reasoning: Some(ThinkingLevel::Off),
            ..Default::default()
        };
        let beta_off = resolve_anthropic_beta_headers(&model, &opts_off, false);
        let req_off = build_anthropic_request(&model, &Context::default(), &opts_off, false);
        assert!(beta_off.contains("interleaved-thinking-2025-05-14"), "beta_off={beta_off}");
        assert_eq!(req_off["thinking"]["type"], "enabled");

        // 3. Headers deduplicate auth/custom headers, include Accept, and protect transport headers.
        model.thinking_level_map = None;
        model.headers = Some(HashMap::from([
            ("x-api-key".to_string(), "model-key".to_string()),
            ("accept".to_string(), "text/plain".to_string()),
            ("content-type".to_string(), "text/plain".to_string()),
            ("anthropic-version".to_string(), "1999-01-01".to_string()),
        ]));
        let hdrs = build_anthropic_headers(
            &model,
            &StreamOptions {
                api_key: Some("opt-key".to_string()),
                ..Default::default()
            },
            false,
        );
        assert_eq!(hdrs.iter().filter(|(k, _)| k.eq_ignore_ascii_case("x-api-key")).count(), 1);
        assert!(hdrs.iter().any(|(k, v)| k.eq_ignore_ascii_case("x-api-key") && v == "opt-key"));
        assert!(hdrs.iter().any(|(k, v)| k.eq_ignore_ascii_case("accept") && v == "text/event-stream"));
        assert!(hdrs.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v == "application/json"));
        assert!(hdrs.iter().any(|(k, v)| k.eq_ignore_ascii_case("anthropic-version") && v == "2023-06-01"));
        model.headers = None;

        // 4. is_oauth_token requires prefix.
        assert!(is_oauth_token("sk-ant-oat01-real"));
        assert!(!is_oauth_token("proxy-sk-ant-oat-fake"));

        // 5. Whitespace-only thinking_signature is omitted even when allow_empty_signature == true.
        model.compat = Some(ModelCompat {
            allow_empty_signature: Some(true),
            ..Default::default()
        });
        let ctx_ws_sig = Context {
            system_prompt: None,
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("hi".to_string()),
                    timestamp: 1,
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::Thinking(ThinkingContent {
                        thinking: "thought".to_string(),
                        thinking_signature: Some("   ".to_string()),
                        redacted: None,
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
            ],
            tools: None,
        };
        let req_ws = build_anthropic_request(&model, &ctx_ws_sig, &StreamOptions::default(), false);
        assert!(req_ws["messages"][1]["content"][0].get("signature").is_none());

        // 6. SSE missing index is ignored instead of corrupting block 0; stop_sequence preserves Stop.
        let mut st = AnthropicStreamState::new(&test_model());
        let mut out = Vec::new();
        st.process_event_into(
            &SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({
                    "index": 0,
                    "content_block": { "type": "tool_use", "id": "tu_1", "name": "read", "input": {} }
                })
                .to_string(),
            },
            &mut out,
        );
        st.process_event_into(
            &SseEvent {
                event: Some("content_block_stop".to_string()),
                data: serde_json::json!({}).to_string(),
            },
            &mut out,
        );
        assert!(st.open_blocks.contains_key(&0));
        st.process_event_into(
            &SseEvent {
                event: Some("message_delta".to_string()),
                data: serde_json::json!({
                    "delta": { "stop_reason": "stop_sequence" },
                    "usage": { "cache_creation": { "ephemeral_1h_input_tokens": 1000 } }
                })
                .to_string(),
            },
            &mut out,
        );
        let msg = st.finish_into(&mut out);
        assert_eq!(msg.stop_reason, StopReason::Stop);
        assert_eq!(msg.usage.cache_write, 1000);
        assert_eq!(msg.usage.total_tokens, 1000);
        assert!((msg.usage.cost.cache_write - 0.006).abs() < 1e-9);
    }

    #[test]
    fn anthropic_never_places_tool_result_after_user_text_in_same_message() {
        let model = test_model();
        // 1. Orphan ToolResult after User is stripped rather than appended after user text.
        let orphan_ctx = Context {
            system_prompt: None,
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("question".to_string()),
                    timestamp: 1,
                }),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: "call_orphan".to_string(),
                    tool_name: "read".to_string(),
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: "result".to_string(),
                        text_signature: None,
                    })],
                    details: None,
                    is_error: false,
                    timestamp: 2,
                    duration_ms: None,
                    usage: None,
                }),
            ],
            tools: None,
        };
        let orphan_req = build_anthropic_request(&model, &orphan_ctx, &StreamOptions::default(), false);
        let orphan_msgs = orphan_req["messages"].as_array().unwrap();
        assert_eq!(orphan_msgs.len(), 1);
        assert_eq!(orphan_msgs[0]["content"][0]["type"], "text");

        // 2. Valid Assistant(ToolCall) -> ToolResult -> User keeps tool_result first.
        let valid_ctx = Context {
            system_prompt: None,
            messages: vec![
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::ToolCall(ToolCall {
                        id: "call_1".to_string(),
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
                    tool_call_id: "call_1".to_string(),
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
                Message::User(UserMessage {
                    content: UserContent::Text("follow up".to_string()),
                    timestamp: 3,
                }),
            ],
            tools: None,
        };
        let valid_req = build_anthropic_request(&model, &valid_ctx, &StreamOptions::default(), false);
        let valid_msgs = valid_req["messages"].as_array().unwrap();
        let user_blocks = valid_msgs
            .iter()
            .rev()
            .find(|m| m["role"] == "user")
            .unwrap()["content"]
            .as_array()
            .unwrap();
        assert_eq!(user_blocks[0]["type"], "tool_result");
    }

    #[test]
    fn anthropic_wave3_fixes_keepalive_mid_system_deltas_5m_cache_refusal_and_betas() {
        let mut model = test_model();

        // 1. Empty SSE keepalive data must not abort the stream.
        let mut st = AnthropicStreamState::new(&model);
        st.set_secrets(vec!["REFUSAL_SECRET".to_string()]);
        let mut out = Vec::new();
        st.process_event_into(
            &SseEvent {
                event: Some("ping".to_string()),
                data: "   ".to_string(),
            },
            &mut out,
        );
        assert!(!st.done && !st.output.stop_reason.is_terminal_failure());

        // 2. Empty text/thinking/input_json deltas are ignored; ephemeral_5m_input_tokens raises cache_write.
        st.process_event_into(
            &SseEvent {
                event: Some("message_start".to_string()),
                data: serde_json::json!({
                    "message": {
                        "id": "m_w3",
                        "usage": {
                            "input_tokens": 10,
                            "cache_creation": { "ephemeral_5m_input_tokens": 500 }
                        }
                    }
                })
                .to_string(),
            },
            &mut out,
        );
        st.process_event_into(
            &SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({ "index": 0, "content_block": { "type": "text", "text": "" } })
                    .to_string(),
            },
            &mut out,
        );
        st.process_event_into(
            &SseEvent {
                event: Some("content_block_delta".to_string()),
                data: serde_json::json!({ "index": 0, "delta": { "type": "text_delta", "text": "" } })
                    .to_string(),
            },
            &mut out,
        );
        st.process_event_into(
            &SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({ "index": 1, "content_block": { "type": "thinking", "thinking": "" } })
                    .to_string(),
            },
            &mut out,
        );
        st.process_event_into(
            &SseEvent {
                event: Some("content_block_delta".to_string()),
                data: serde_json::json!({ "index": 1, "delta": { "type": "thinking_delta", "thinking": "" } })
                    .to_string(),
            },
            &mut out,
        );
        st.process_event_into(
            &SseEvent {
                event: Some("content_block_start".to_string()),
                data: serde_json::json!({ "index": 2, "content_block": { "type": "tool_use", "id": "t1", "name": "read" } })
                    .to_string(),
            },
            &mut out,
        );
        st.process_event_into(
            &SseEvent {
                event: Some("content_block_delta".to_string()),
                data: serde_json::json!({ "index": 2, "delta": { "type": "input_json_delta", "partial_json": "" } })
                    .to_string(),
            },
            &mut out,
        );
        assert!(!out
            .iter()
            .any(|e| matches!(e, AssistantMessageEvent::TextDelta { delta, .. } | AssistantMessageEvent::ThinkingDelta { delta, .. } | AssistantMessageEvent::ToolCallDelta { delta, .. } if delta.is_empty())));
        assert_eq!(st.output.usage.cache_write, 500);

        // 3. Refusal stop_details redacts secrets.
        st.process_event_into(
            &SseEvent {
                event: Some("message_delta".to_string()),
                data: serde_json::json!({
                    "delta": {
                        "stop_reason": "refusal",
                        "stop_details": { "explanation": "leaked REFUSAL_SECRET" }
                    }
                })
                .to_string(),
            },
            &mut out,
        );
        let msg = st.finish_into(&mut out);
        assert_eq!(msg.stop_reason, StopReason::Refusal);
        let err_msg = msg.error_message.unwrap_or_default();
        assert!(!err_msg.contains("REFUSAL_SECRET"), "{err_msg}");

        // 4. Empty error.message falls back to top-level message.
        let mut st_err = AnthropicStreamState::new(&model);
        let mut ev_err = Vec::new();
        st_err.process_event_into(
            &SseEvent {
                event: Some("error".to_string()),
                data: r#"{"error":{"message":""},"message":"overloaded"}"#.to_string(),
            },
            &mut ev_err,
        );
        assert_eq!(st_err.output.error_message.as_deref(), Some("overloaded"));

        // 5. Mid-conversation Message::System merges into existing user turn.
        let ctx = Context {
            system_prompt: None,
            messages: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("hi".to_string()),
                    timestamp: 1,
                }),
                Message::System(SystemMessage {
                    content: "note".to_string(),
                    timestamp: 2,
                }),
            ],
            tools: None,
        };
        let req = build_anthropic_request(&model, &ctx, &StreamOptions::default(), false);
        let msgs = req["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["content"][1]["text"], "[System]\nnote");

        // 6. Mid-convo effort betas require thinking_emitted; advanced-tool-use requires official host.
        model.compat = Some(ModelCompat {
            supports_mid_convo_effort: Some(true),
            ..Default::default()
        });
        let betas_off = resolve_anthropic_beta_headers_inner(
            &model,
            true,
            true,
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Off),
                ..Default::default()
            },
            false,
        );
        assert!(!betas_off.contains("mid-conversation-output-config-2026-07-01"), "{betas_off}");
        model.base_url = "https://proxy.example.com/v1".to_string();
        let betas_proxy = resolve_anthropic_beta_headers_inner(
            &model,
            true,
            true,
            &StreamOptions::default(),
            false,
        );
        assert!(!betas_proxy.contains("advanced-tool-use-2025-11-20"), "{betas_proxy}");
    }

    #[test]
    fn anthropic_cache_write_1h_handles_extreme_rates_without_overflow() {
        let mut model = test_model();
        model.cost = ModelCost {
            input: 1e308,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let mut st_small = AnthropicStreamState::new(&model);
        let mut ev = Vec::new();
        st_small.process_event_into(
            &SseEvent {
                event: None,
                data: r#"{"type":"message_start","message":{"id":"m1","usage":{"input_tokens":0,"output_tokens":0,"cache_creation":{"ephemeral_1h_input_tokens":1}}}}"#.to_string(),
            },
            &mut ev,
        );
        let small_msg = st_small.finish_into(&mut ev);
        assert!(small_msg.usage.cost.cache_write.is_finite());
        assert!((small_msg.usage.cost.cache_write - 2e302).abs() < 1e290);

        let mut st_big = AnthropicStreamState::new(&model);
        let mut ev2 = Vec::new();
        st_big.process_event_into(
            &SseEvent {
                event: None,
                data: r#"{"type":"message_start","message":{"id":"m2","usage":{"input_tokens":0,"output_tokens":0,"cache_creation":{"ephemeral_1h_input_tokens":1000000}}}}"#.to_string(),
            },
            &mut ev2,
        );
        let big_msg = st_big.finish_into(&mut ev2);
        assert_eq!(big_msg.usage.cost.cache_write, 0.0);
        assert_eq!(big_msg.usage.cost.total, 0.0);

        let mut m_case = test_model();
        m_case.id = "claude-sonnet-4-5".to_string();
        m_case.thinking_level_map = Some(HashMap::from([("OFF".to_string(), Some("   ".to_string()))]));
        let req = build_anthropic_request(
            &m_case,
            &Context::default(),
            &StreamOptions {
                reasoning: Some(ThinkingLevel::Off),
                ..Default::default()
            },
            false,
        );
        assert!(req.get("thinking").is_none(), "{req}");
    }
}
