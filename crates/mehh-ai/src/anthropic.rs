//! Anthropic Messages API client, request builder, and SSE event processing.

use std::collections::HashMap;

use crate::http_safety::is_protected_transport_header;
use crate::retry::default_http_client;
use crate::sse::SseEvent;
use crate::sse_driver::{
    check_add_stream_bytes, check_new_stream_block, flush_events, parse_sse_index,
    spawn_sse_provider_stream, SseStreamStateDriver,
};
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
    fn provider_kind(&self) -> &'static str {
        "anthropic"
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
    let final_segment = path.rsplit('/').next().unwrap_or("");
    let is_version_like = final_segment.len() >= 2
        && final_segment.starts_with('v')
        && final_segment[1..].bytes().all(|b| b.is_ascii_digit());
    // Only a version-like final segment (e.g. /v2) suppresses the implicit
    // /v1: https://gateway.example/v2 -> /v2/messages, not /v2/v1/messages.
    // Unversioned prefixes (/proxy, /anthropic) keep the historical
    // /v1/messages append, as does a bare host. A base like
    // `/messages-proxy/v1` still gets `/messages` appended via the
    // ends_with("/v1") arm.
    let extra: &[&str] = if final_segment == "messages" {
        &[]
    } else if is_version_like {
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
#[cfg(test)]
fn from_claude_code_name(name: &str, declared_tools: &[ToolDefinition]) -> String {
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
#[cfg(test)]
fn adjust_max_tokens_for_thinking(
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
#[cfg(test)]
fn resolve_anthropic_beta_headers(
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

#[cfg(test)]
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
#[cfg(test)]
fn build_anthropic_headers(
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
                // If a user message immediately precedes (e.g. steering),
                // merge into it with tool_results prepended instead of
                // emitting two consecutive "role": "user" entries.
                let mut combined_user_blocks = tool_results;
                combined_user_blocks.extend(error_images);
                let merged = match messages.last_mut() {
                    Some(last)
                        if last.get("role").and_then(|r| r.as_str()) == Some("user") =>
                    {
                        match last.get_mut("content").and_then(|c| c.as_array_mut()) {
                            Some(content) => {
                                let mut merged_blocks = std::mem::take(&mut combined_user_blocks);
                                merged_blocks.append(content);
                                *content = merged_blocks;
                                true
                            }
                            None => false,
                        }
                    }
                    _ => false,
                };
                if !merged {
                    messages.push(serde_json::json!({
                        "role": "user",
                        "content": combined_user_blocks,
                    }));
                }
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
#[cfg(test)]
fn build_anthropic_request(
    model: &Model,
    context: &Context,
    options: &StreamOptions,
    is_oauth: bool,
) -> serde_json::Value {
    build_anthropic_request_ref(model, ContextRef::from(context), options, is_oauth)
}

#[cfg(test)]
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
    accumulated_content_bytes: usize,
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
            accumulated_content_bytes: 0,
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
                    if matches!(
                        block_type,
                        "text" | "thinking" | "redacted_thinking" | "tool_use"
                    ) {
                        if let Err(msg) = check_new_stream_block(
                            self.output.content.len(),
                            self.open_blocks.len(),
                        ) {
                            self.received_terminal = true;
                            self.mark_error(msg);
                            self.finish_into_inner(out);
                            return;
                        }
                    }
                    match block_type {
                        "text" => {
                            let initial_text = block
                                .get("text")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            if let Err(msg) = check_add_stream_bytes(
                                &mut self.accumulated_content_bytes,
                                initial_text.len(),
                            ) {
                                self.received_terminal = true;
                                self.mark_error(msg);
                                self.finish_into_inner(out);
                                return;
                            }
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
                            let add_bytes = initial_thinking
                                .len()
                                .saturating_add(signature.as_deref().map_or(0, str::len));
                            if let Err(msg) = check_add_stream_bytes(
                                &mut self.accumulated_content_bytes,
                                add_bytes,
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
                            let placeholder = "[Reasoning redacted]";
                            let add_bytes = placeholder
                                .len()
                                .saturating_add(signature.as_deref().map_or(0, str::len));
                            if let Err(msg) = check_add_stream_bytes(
                                &mut self.accumulated_content_bytes,
                                add_bytes,
                            ) {
                                self.received_terminal = true;
                                self.mark_error(msg);
                                self.finish_into_inner(out);
                                return;
                            }
                            self.output
                                .content
                                .push(AssistantContentBlock::Thinking(ThinkingContent {
                                    thinking: placeholder.to_string(),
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
                                    if let Err(msg) = check_add_stream_bytes(
                                        &mut self.accumulated_content_bytes,
                                        text_delta.len(),
                                    ) {
                                        self.received_terminal = true;
                                        self.mark_error(msg);
                                        self.finish_into_inner(out);
                                        return;
                                    }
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
                                    if let Err(msg) = check_add_stream_bytes(
                                        &mut self.accumulated_content_bytes,
                                        thinking_delta.len(),
                                    ) {
                                        self.received_terminal = true;
                                        self.mark_error(msg);
                                        self.finish_into_inner(out);
                                        return;
                                    }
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
                                if !sig_delta.is_empty() {
                                    if let Err(msg) = check_add_stream_bytes(
                                        &mut self.accumulated_content_bytes,
                                        sig_delta.len(),
                                    ) {
                                        self.received_terminal = true;
                                        self.mark_error(msg);
                                        self.finish_into_inner(out);
                                        return;
                                    }
                                }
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
                                if !partial_json.is_empty() && !stream.has_overflowed() {
                                    stream.push(partial_json);
                                    if !stream.has_overflowed() {
                                        out.push(AssistantMessageEvent::ToolCallDelta {
                                            content_index,
                                            delta: partial_json.to_string(),
                                            partial: self.output.metadata_clone(),
                                        });
                                    }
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
            let input_rate = crate::types::finite_non_neg_or_zero(self.model.cost.input);
            let cw_rate = crate::types::finite_non_neg_or_zero(self.model.cost.cache_write);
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
mod tests;
