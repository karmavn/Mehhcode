use std::collections::HashMap;
use std::time::SystemTime;
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize};

/// Current unix timestamp in milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            ThinkingLevel::Off => "off",
            ThinkingLevel::Minimal => "minimal",
            ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
            ThinkingLevel::Xhigh => "xhigh",
            ThinkingLevel::Max => "max",
        }
    }
}

/// Looks up `level` in a `thinking_level_map` (exact lowercase key first, then
/// deterministic case-insensitive fallback).
///
/// - `None`: no matching key exists in `map`.
/// - `Some(None)`: key exists and is mapped to JSON `null` or blank/whitespace
///   (explicit suppression — callers must NOT fall back to a default level).
/// - `Some(Some(val))`: key exists with a trimmed non-empty string value.
pub(crate) fn lookup_thinking_level_map(
    map: &ThinkingLevelMap,
    level: ThinkingLevel,
) -> Option<Option<&str>> {
    let key = level.as_str();
    let entry = map.get(key).or_else(|| {
        map.iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(key))
            .min_by_key(|(k, _)| k.as_str())
            .map(|(_, v)| v)
    })?;
    match entry.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(val) => Some(Some(val)),
        None => Some(None),
    }
}

/// Applies `model.thinking_level_map` overrides for a requested [`ThinkingLevel`].
///
/// Returns `None` when the requested level is explicitly mapped to JSON `null` or
/// blank/whitespace, `Some(mapped)` when mapped to another level string, or
/// `Some(level)` unchanged when no override applies (or when the override is a
/// provider-specific label).
pub fn resolve_mapped_thinking_level(model: &Model, level: ThinkingLevel) -> Option<ThinkingLevel> {
    let Some(map) = model.thinking_level_map.as_ref() else {
        return Some(level);
    };
    let Some(entry) = lookup_thinking_level_map(map, level) else {
        return Some(level);
    };
    let raw = entry?;
    match raw.to_ascii_lowercase().as_str() {
        "off" | "none" | "disabled" => Some(ThinkingLevel::Off),
        "minimal" => Some(ThinkingLevel::Minimal),
        "low" => Some(ThinkingLevel::Low),
        "medium" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" => Some(ThinkingLevel::Xhigh),
        "max" => Some(ThinkingLevel::Max),
        _ => Some(level),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopReason {
    Stop,
    Length,
    ToolUse,
    Error,
    Aborted,
    Deferred,
    Pending,
    Refusal,
    PauseTurn,
    ContextExceeded,
}

impl StopReason {
    /// Returns true if the turn ended due to any fatal error, abort, policy refusal,
    /// or hard context-window overflow rather than normal model output or tool handoff.
    pub fn is_terminal_failure(self) -> bool {
        matches!(
            self,
            Self::Error | Self::Aborted | Self::Refusal | Self::ContextExceeded
        )
    }

    /// Returns true if the stop reason represents a non-abort failure condition.
    pub fn is_error_like(self) -> bool {
        matches!(self, Self::Error | Self::Refusal | Self::ContextExceeded)
    }
}

/// Serializes an AssistantMessage ensuring "role": "assistant" is included.
pub fn assistant_message_to_json(msg: &AssistantMessage) -> serde_json::Value {
    let mut val = serde_json::to_value(msg).unwrap_or_else(|_| serde_json::Value::Object(serde_json::Map::new()));
    if let serde_json::Value::Object(ref mut map) = val {
        if !map.contains_key("role") {
            map.insert("role".to_string(), serde_json::Value::String("assistant".to_string()));
        }
    }
    val
}

/// Serde serializer helper for AssistantMessage including "role": "assistant".
pub fn serialize_assistant_with_role<S>(msg: &AssistantMessage, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let mut map = serializer.serialize_map(None)?;
    map.serialize_entry("role", "assistant")?;
    map.serialize_entry("content", &msg.content)?;
    map.serialize_entry("api", &msg.api)?;
    map.serialize_entry("provider", &msg.provider)?;
    map.serialize_entry("model", &msg.model)?;
    if let Some(ref response_id) = msg.response_id {
        map.serialize_entry("responseId", response_id)?;
    }
    map.serialize_entry("usage", &msg.usage)?;
    map.serialize_entry("stopReason", &msg.stop_reason)?;
    if let Some(ref error) = msg.error_message {
        map.serialize_entry("errorMessage", error)?;
    }
    map.serialize_entry("timestamp", &msg.timestamp)?;
    map.end()
}

/// Serializes a ToolCall ensuring "type": "toolCall" is included.
pub fn tool_call_to_json(tc: &ToolCall) -> serde_json::Value {
    let mut val = serde_json::to_value(tc).unwrap_or_else(|_| serde_json::Value::Object(serde_json::Map::new()));
    if let serde_json::Value::Object(ref mut map) = val {
        if !map.contains_key("type") {
            map.insert("type".to_string(), serde_json::Value::String("toolCall".to_string()));
        }
    }
    val
}

/// Serde serializer helper for ToolCall including "type": "toolCall".
pub fn serialize_tool_call_with_type<S>(tc: &ToolCall, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let mut map = serializer.serialize_map(None)?;
    map.serialize_entry("type", "toolCall")?;
    map.serialize_entry("id", &tc.id)?;
    map.serialize_entry("name", &tc.name)?;
    map.serialize_entry("arguments", &tc.arguments)?;
    if let Some(ref arguments_error) = tc.arguments_error {
        map.serialize_entry("argumentsError", arguments_error)?;
    }
    if let Some(ref thought_signature) = tc.thought_signature {
        map.serialize_entry("thoughtSignature", thought_signature)?;
    }
    map.end()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsageCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub total: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModelCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub total_tokens: u64,
    pub cost: UsageCost,
}

#[inline]
pub(crate) fn finite_non_neg_or_zero(v: f64) -> f64 {
    if v.is_finite() && v >= 0.0 {
        v
    } else {
        0.0
    }
}

impl Usage {
    pub fn calculate_cost(&mut self, cost: &ModelCost) {
        self.cost.input =
            finite_non_neg_or_zero((finite_non_neg_or_zero(cost.input) / 1_000_000.0) * self.input as f64);
        self.cost.output = finite_non_neg_or_zero(
            (finite_non_neg_or_zero(cost.output) / 1_000_000.0) * self.output as f64,
        );
        self.cost.cache_read = finite_non_neg_or_zero(
            (finite_non_neg_or_zero(cost.cache_read) / 1_000_000.0) * self.cache_read as f64,
        );
        self.cost.cache_write = finite_non_neg_or_zero(
            (finite_non_neg_or_zero(cost.cache_write) / 1_000_000.0) * self.cache_write as f64,
        );
        self.cost.total = finite_non_neg_or_zero(
            self.cost.input + self.cost.output + self.cost.cache_read + self.cost.cache_write,
        );
        if self.total_tokens == 0 {
            self.total_tokens = self
                .input
                .saturating_add(self.output)
                .saturating_add(self.cache_read)
                .saturating_add(self.cache_write);
        }
    }

    /// Accumulates token counts (saturating on `u64` overflow) and finite cost
    /// fields from `other` into `self`.
    pub fn saturating_add_assign(&mut self, other: &Usage) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        add_finite_cost(&mut self.cost.input, other.cost.input);
        add_finite_cost(&mut self.cost.output, other.cost.output);
        add_finite_cost(&mut self.cost.cache_read, other.cost.cache_read);
        add_finite_cost(&mut self.cost.cache_write, other.cost.cache_write);
        add_finite_cost(&mut self.cost.total, other.cost.total);
    }
}

#[inline]
pub fn add_finite_cost(dst: &mut f64, src: f64) {
    if !dst.is_finite() || *dst < 0.0 {
        *dst = 0.0;
    }
    if src.is_finite() && src >= 0.0 {
        let sum = *dst + src;
        if sum.is_finite() {
            *dst = sum;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextContent {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_signature: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingContent {
    pub thinking: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageContent {
    pub data: String,
    pub mime_type: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Map<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum UserContentBlock {
    Text(TextContent),
    Image(ImageContent),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserContent {
    Text(String),
    Blocks(Vec<UserContentBlock>),
}

fn join_text_slices<'a>(iter: impl Iterator<Item = &'a str>) -> String {
    let mut first: Option<&'a str> = None;
    let mut out: Option<String> = None;
    for part in iter {
        match (&mut out, first) {
            (Some(s), _) => {
                s.push('\n');
                s.push_str(part);
            }
            (None, Some(prev)) => {
                let mut s = String::with_capacity(prev.len() + 1 + part.len());
                s.push_str(prev);
                s.push('\n');
                s.push_str(part);
                out = Some(s);
            }
            (None, None) => {
                first = Some(part);
            }
        }
    }
    out.unwrap_or_else(|| first.map(str::to_string).unwrap_or_default())
}

impl UserContent {
    pub fn text(&self) -> String {
        match self {
            UserContent::Text(s) => s.clone(),
            UserContent::Blocks(blocks) => join_text_slices(blocks.iter().filter_map(|b| match b {
                UserContentBlock::Text(t) => Some(t.text.as_str()),
                UserContentBlock::Image(_) => None,
            })),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AssistantContentBlock {
    Text(TextContent),
    Thinking(ThinkingContent),
    ToolCall(ToolCall),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ToolResultContentBlock {
    Text(TextContent),
    Image(ImageContent),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemMessage {
    pub content: String,
    pub timestamp: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMessage {
    pub content: UserContent,
    pub timestamp: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessage {
    pub content: Vec<AssistantContentBlock>,
    pub api: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    pub usage: Usage,
    pub stop_reason: StopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub timestamp: i64,
}

impl AssistantMessage {
    pub fn empty_for_model(model: &Model) -> Self {
        Self {
            content: Vec::new(),
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            timestamp: now_ms(),
        }
    }

    /// Clones metadata and usage without cloning accumulated content blocks.
    pub fn metadata_clone(&self) -> Self {
        Self {
            content: Vec::new(),
            api: self.api.clone(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            response_id: self.response_id.clone(),
            usage: self.usage.clone(),
            stop_reason: self.stop_reason,
            error_message: self.error_message.clone(),
            timestamp: self.timestamp,
        }
    }

    pub fn text_content(&self) -> String {
        join_text_slices(self.content.iter().filter_map(|b| match b {
            AssistantContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        }))
    }

    pub fn tool_calls(&self) -> Vec<ToolCall> {
        self.content
            .iter()
            .filter_map(|b| match b {
                AssistantContentBlock::ToolCall(tc) => Some(tc.clone()),
                _ => None,
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultMessage {
    pub tool_call_id: String,
    pub tool_name: String,
    pub content: Vec<ToolResultContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    pub is_error: bool,
    pub timestamp: i64,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "durationMs", alias = "duration_ms")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "camelCase")]
pub enum Message {
    System(SystemMessage),
    User(UserMessage),
    Assistant(AssistantMessage),
    ToolResult(ToolResultMessage),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_examples: Vec<serde_json::Value>,
}

/// Formats a compact 1–2 line `Examples:` suffix for providers/proxies that do not natively
/// support Anthropic's `input_examples` field.
pub fn format_description_with_input_examples(
    description: &str,
    examples: &[serde_json::Value],
) -> String {
    if examples.is_empty() {
        return description.to_string();
    }
    let mut rendered = Vec::with_capacity(examples.len().min(2));
    for ex in examples.iter().take(2) {
        if let Ok(compact) = serde_json::to_string(ex) {
            let clipped = crate::truncate_utf8_with_ellipsis(compact, 140);
            rendered.push(clipped);
        }
    }
    if rendered.is_empty() {
        return description.to_string();
    }
    if description.is_empty() {
        format!("Examples: {}", rendered.join(" | "))
    } else {
        format!("{description}\nExamples: {}", rendered.join(" | "))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Context {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolDefinition>>,
}

/// Borrowed view of [`Context`] for zero-clone provider request building.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ContextRef<'a> {
    pub system_prompt: Option<&'a str>,
    pub messages: &'a [Message],
    pub tools: Option<&'a [ToolDefinition]>,
}

impl<'a> ContextRef<'a> {
    /// Materializes an owned [`Context`] by cloning the borrowed fields.
    pub fn to_owned_context(&self) -> Context {
        Context {
            system_prompt: self.system_prompt.map(str::to_string),
            messages: self.messages.to_vec(),
            tools: self.tools.map(<[ToolDefinition]>::to_vec),
        }
    }
}

impl<'a> From<&'a Context> for ContextRef<'a> {
    fn from(ctx: &'a Context) -> Self {
        Self {
            system_prompt: ctx.system_prompt.as_deref(),
            messages: &ctx.messages,
            tools: ctx.tools.as_deref(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModelCompat {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_long_cache_retention: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_cache_control_on_tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force_adaptive_thinking: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_mid_convo_effort: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_temperature: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_empty_signature: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_strict_tools: Option<bool>,
    /// Whether the OpenAI-compatible endpoint accepts `stream_options.include_usage`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_usage: Option<bool>,
    /// Override for emitting `prompt_cache_key` / `prompt_cache_retention` on non-standard hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_prompt_cache_key: Option<bool>,
}

/// Derives a bounded `<= 64`-byte ASCII prompt cache routing key from `session_id`.
/// Returns an empty string when `session_id` trims to empty so callers omit the field.
pub fn derive_prompt_cache_key(session_id: &str) -> String {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.len() <= 64 && trimmed.bytes().all(|b| b.is_ascii_graphic()) {
        return trimmed.to_string();
    }
    let mut hex = crate::sha256_hex(trimmed.as_bytes());
    hex.truncate(59);
    format!("mehh:{hex}")
}

pub type ThinkingLevelMap = HashMap<String, Option<String>>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingBudgets {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimal: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub medium: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xhigh: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheRetention {
    None,
    Short,
    Long,
}

/// Resolves the cache retention policy from an explicit option and an optional environment value.
/// Explicit takes priority. When explicit is None, `"none"|"off"|"disabled"|"false"|"0"|"no"` resolves to
/// `CacheRetention::None`, `"long"|"1h"|"24h"|"extended"` resolves to `CacheRetention::Long`,
/// and any other value (or None) resolves to `CacheRetention::Short`.
pub fn resolve_cache_retention_from(
    explicit: Option<CacheRetention>,
    env_value: Option<&str>,
) -> CacheRetention {
    if let Some(explicit) = explicit {
        return explicit;
    }
    let normalized = env_value.map(|v| v.trim().to_ascii_lowercase());
    match normalized.as_deref() {
        Some("none" | "off" | "disabled" | "false" | "0" | "no") => CacheRetention::None,
        Some("long" | "1h" | "24h" | "extended") => CacheRetention::Long,
        _ => CacheRetention::Short,
    }
}

/// Resolves the cache retention policy from an explicit option and the `MEHH_CACHE_RETENTION` environment variable.
pub fn resolve_cache_retention(explicit: Option<CacheRetention>) -> CacheRetention {
    let env_val = std::env::var("MEHH_CACHE_RETENTION").ok();
    resolve_cache_retention_from(explicit, env_val.as_deref())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Tool(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnthropicEffort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnthropicThinkingDisplay {
    Summarized,
    Omitted,
    Updates,
}

/// Model capability tier used to pick default harness profiles and L1 ceilings.
/// Undeclared custom models stay `None` rather than inferring from arbitrary names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelTier {
    Frontier,
    Standard,
    Compact,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    pub name: String,
    pub api: String,
    pub provider: String,
    pub base_url: String,
    pub reasoning: bool,
    pub input: Vec<String>,
    pub cost: ModelCost,
    pub context_window: u64,
    pub max_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<HashMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<ModelCompat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level_map: Option<ThinkingLevelMap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<ModelTier>,
}

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Model")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("api", &self.api)
            .field("provider", &self.provider)
            .field(
                "base_url",
                &crate::http_safety::sanitize_url_for_error(&self.base_url),
            )
            .field("reasoning", &self.reasoning)
            .field("input", &self.input)
            .field("cost", &self.cost)
            .field("context_window", &self.context_window)
            .field("max_tokens", &self.max_tokens)
            .field(
                "headers",
                &self.headers.as_ref().map(|h| format!("[{} headers]", h.len())),
            )
            .field("compat", &self.compat)
            .field("thinking_level_map", &self.thinking_level_map)
            .field("tier", &self.tier)
            .finish()
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct StreamOptions {
    /// A local cap only. Never serialized or allowed to raise the provider default.
    #[serde(skip)]
    pub max_retries: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<HashMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<CacheRetention>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budgets: Option<ThinkingBudgets>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<AnthropicEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_display: Option<AnthropicThinkingDisplay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interleaved_thinking: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_affinity_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
}

impl std::fmt::Debug for StreamOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamOptions")
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("reasoning", &self.reasoning)
            .field("session_id", &self.session_id)
            .field("headers", &self.headers.as_ref().map(|h| format!("[{} headers]", h.len())))
            .field("cache_retention", &self.cache_retention)
            .field("thinking_budgets", &self.thinking_budgets)
            .field("thinking_budget_tokens", &self.thinking_budget_tokens)
            .field("effort", &self.effort)
            .field("thinking_display", &self.thinking_display)
            .field("interleaved_thinking", &self.interleaved_thinking)
            .field("cache_affinity_id", &self.cache_affinity_id)
            .field("tool_choice", &self.tool_choice)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AssistantMessageEvent {
    #[serde(rename = "start")]
    Start {
        #[serde(serialize_with = "serialize_assistant_with_role")]
        partial: AssistantMessage,
    },
    #[serde(rename = "text_start")]
    TextStart {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        #[serde(serialize_with = "serialize_assistant_with_role")]
        partial: AssistantMessage,
    },
    #[serde(rename = "text_delta")]
    TextDelta {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        delta: String,
        #[serde(serialize_with = "serialize_assistant_with_role")]
        partial: AssistantMessage,
    },
    #[serde(rename = "text_end")]
    TextEnd {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        content: String,
        #[serde(serialize_with = "serialize_assistant_with_role")]
        partial: AssistantMessage,
    },
    #[serde(rename = "thinking_start")]
    ThinkingStart {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        #[serde(serialize_with = "serialize_assistant_with_role")]
        partial: AssistantMessage,
    },
    #[serde(rename = "thinking_delta")]
    ThinkingDelta {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        delta: String,
        #[serde(serialize_with = "serialize_assistant_with_role")]
        partial: AssistantMessage,
    },
    #[serde(rename = "thinking_end")]
    ThinkingEnd {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        content: String,
        #[serde(serialize_with = "serialize_assistant_with_role")]
        partial: AssistantMessage,
    },
    #[serde(rename = "toolcall_start")]
    ToolCallStart {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        #[serde(serialize_with = "serialize_assistant_with_role")]
        partial: AssistantMessage,
    },
    #[serde(rename = "toolcall_delta")]
    ToolCallDelta {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        delta: String,
        #[serde(serialize_with = "serialize_assistant_with_role")]
        partial: AssistantMessage,
    },
    #[serde(rename = "toolcall_end")]
    ToolCallEnd {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        #[serde(rename = "toolCall", serialize_with = "serialize_tool_call_with_type")]
        tool_call: ToolCall,
        #[serde(serialize_with = "serialize_assistant_with_role")]
        partial: AssistantMessage,
    },
    #[serde(rename = "done")]
    Done {
        reason: StopReason,
        #[serde(serialize_with = "serialize_assistant_with_role")]
        message: AssistantMessage,
    },
    #[serde(rename = "error")]
    Error {
        reason: StopReason,
        #[serde(serialize_with = "serialize_assistant_with_role")]
        error: AssistantMessage,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_thinking_level_serde() {
        let serialized = serde_json::to_string(&ThinkingLevel::Xhigh).unwrap();
        assert_eq!(serialized, "\"xhigh\"");
        let deserialized: ThinkingLevel = serde_json::from_str("\"minimal\"").unwrap();
        assert_eq!(deserialized, ThinkingLevel::Minimal);
    }

    #[test]
    fn test_stop_reason_serde() {
        let serialized = serde_json::to_string(&StopReason::ToolUse).unwrap();
        assert_eq!(serialized, "\"toolUse\"");
        let deserialized: StopReason = serde_json::from_str("\"toolUse\"").unwrap();
        assert_eq!(deserialized, StopReason::ToolUse);

        let serialized_pending = serde_json::to_string(&StopReason::Pending).unwrap();
        assert_eq!(serialized_pending, "\"pending\"");
        let deserialized_pending: StopReason = serde_json::from_str("\"pending\"").unwrap();
        assert_eq!(deserialized_pending, StopReason::Pending);
    }

    #[test]
    fn test_calculate_cost() {
        let mut usage = Usage {
            input: 1_000_000,
            output: 500_000,
            cache_read: 200_000,
            cache_write: 100_000,
            total_tokens: 0,
            cost: UsageCost::default(),
        };
        let cost = ModelCost {
            input: 3.0,
            output: 15.0,
            cache_read: 0.3,
            cache_write: 3.75,
        };
        usage.calculate_cost(&cost);
        assert!((usage.cost.input - 3.0).abs() < 1e-6);
        assert!((usage.cost.output - 7.5).abs() < 1e-6);
        assert!((usage.cost.cache_read - 0.06).abs() < 1e-6);
        assert!((usage.cost.cache_write - 0.375).abs() < 1e-6);
        assert!((usage.cost.total - 10.935).abs() < 1e-6);
        assert_eq!(usage.total_tokens, 1_800_000);
    }

    #[test]
    fn test_assistant_message_helpers() {
        let model = Model {
            id: "test-model".to_string(),
            name: "Test Model".to_string(),
            api: "test-api".to_string(),
            provider: "test-provider".to_string(),
            base_url: "http://localhost".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 1000,
            max_tokens: 100,
            headers: None,
            ..Default::default()
        };
        let mut msg = AssistantMessage::empty_for_model(&model);
        assert_eq!(msg.model, "test-model");
        assert_eq!(msg.text_content(), "");
        assert_eq!(msg.tool_calls().len(), 0);

        msg.content.push(AssistantContentBlock::Text(TextContent {
            text: "Hello world".to_string(),
            text_signature: None,
        }));
        msg.content.push(AssistantContentBlock::ToolCall(ToolCall {
            id: "call-1".to_string(),
            name: "bash".to_string(),
            arguments: serde_json::Map::new(),
            arguments_error: None,
            thought_signature: None,
        }));

        assert_eq!(msg.text_content(), "Hello world");
        let calls = msg.tool_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "bash");
    }

    #[test]
    fn test_message_serde() {
        let user_msg = Message::User(UserMessage {
            content: UserContent::Text("ping".to_string()),
            timestamp: 12345,
        });
        let serialized = serde_json::to_string(&user_msg).unwrap();
        assert!(serialized.contains("\"role\":\"user\""));

        let deserialized: Message = serde_json::from_str(&serialized).unwrap();
        match deserialized {
            Message::User(u) => assert_eq!(u.content.text(), "ping"),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_assistant_message_event_serialization_role_and_type() {
        let model = Model {
            id: "test-model".to_string(),
            name: "Test Model".to_string(),
            api: "test-api".to_string(),
            provider: "test-provider".to_string(),
            base_url: "http://localhost".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 1000,
            max_tokens: 100,
            headers: None,
            ..Default::default()
        };
        let msg = AssistantMessage::empty_for_model(&model);
        let start_ev = AssistantMessageEvent::Start {
            partial: msg.clone(),
        };
        let start_val = serde_json::to_value(&start_ev).unwrap();
        assert_eq!(start_val["type"], "start");
        assert_eq!(start_val["partial"]["role"], "assistant");

        let tc = ToolCall {
            id: "call-1".to_string(),
            name: "bash".to_string(),
            arguments: serde_json::Map::new(),
            arguments_error: None,
            thought_signature: None,
        };
        let tool_end_ev = AssistantMessageEvent::ToolCallEnd {
            content_index: 0,
            tool_call: tc,
            partial: msg.clone(),
        };
        let tool_end_val = serde_json::to_value(&tool_end_ev).unwrap();
        assert_eq!(tool_end_val["type"], "toolcall_end");
        assert_eq!(tool_end_val["toolCall"]["type"], "toolCall");
        assert_eq!(tool_end_val["toolCall"]["name"], "bash");
        assert_eq!(tool_end_val["partial"]["role"], "assistant");

        // Message::Assistant round-trip and verify no duplicate role keys
        let asst_msg = Message::Assistant(msg);
        let serialized = serde_json::to_string(&asst_msg).unwrap();
        let role_matches: Vec<_> = serialized.match_indices("\"role\":").collect();
        assert_eq!(role_matches.len(), 1, "Duplicate role key found in: {serialized}");
        let deserialized: Message = serde_json::from_str(&serialized).unwrap();
        match deserialized {
            Message::Assistant(a) => assert_eq!(a.model, "test-model"),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn model_and_stream_options_default_new_optional_fields() {
        // Deserializing existing JSON without compat or cacheRetention succeeds with None
        let model_json = r#"{
            "id": "test-1",
            "name": "Test 1",
            "api": "test",
            "provider": "test",
            "baseUrl": "https://example.com",
            "reasoning": false,
            "input": ["text"],
            "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0},
            "contextWindow": 1000,
            "maxTokens": 100
        }"#;
        let model: Model = serde_json::from_str(model_json).unwrap();
        assert_eq!(model.compat, None);
        assert_eq!(model.thinking_level_map, None);

        // Serializing skips None fields
        let serialized_model = serde_json::to_string(&model).unwrap();
        assert!(!serialized_model.contains("compat"));
        assert!(!serialized_model.contains("thinkingLevelMap"));

        // StreamOptions deserializing without new fields succeeds with None
        let opts_json = r#"{
            "apiKey": "test-key"
        }"#;
        let opts: StreamOptions = serde_json::from_str(opts_json).unwrap();
        assert_eq!(opts.cache_retention, None);
        assert_eq!(opts.thinking_budgets, None);
        assert_eq!(opts.thinking_budget_tokens, None);
        assert_eq!(opts.effort, None);
        assert_eq!(opts.thinking_display, None);
        assert_eq!(opts.interleaved_thinking, None);

        // Serializing StreamOptions skips None fields
        let serialized_opts = serde_json::to_string(&opts).unwrap();
        assert!(!serialized_opts.contains("cacheRetention"));
        assert!(!serialized_opts.contains("thinkingBudgets"));
        assert!(!serialized_opts.contains("thinkingBudgetTokens"));
        assert!(!serialized_opts.contains("effort"));
        assert!(!serialized_opts.contains("thinkingDisplay"));
        assert!(!serialized_opts.contains("interleavedThinking"));

        // Round-trip with all new fields populated
        let full_opts = StreamOptions {
            cache_retention: Some(CacheRetention::Long),
            thinking_budgets: Some(ThinkingBudgets {
                minimal: Some(100),
                low: Some(500),
                medium: Some(1000),
                high: Some(2000),
                xhigh: Some(4000),
                max: Some(8000),
            }),
            thinking_budget_tokens: Some(4096),
            effort: Some(AnthropicEffort::High),
            thinking_display: Some(AnthropicThinkingDisplay::Summarized),
            interleaved_thinking: Some(true),
            ..Default::default()
        };
        let full_json = serde_json::to_string(&full_opts).unwrap();
        assert!(full_json.contains(r#""cacheRetention":"long""#));
        assert!(full_json.contains(r#""effort":"high""#));
        assert!(full_json.contains(r#""thinkingDisplay":"summarized""#));
        assert!(full_json.contains(r#""interleavedThinking":true"#));

        let deserialized_full: StreamOptions = serde_json::from_str(&full_json).unwrap();
        assert_eq!(deserialized_full, full_opts);
    }

    #[test]
    fn test_resolve_cache_retention_from() {
        // Explicit overrides env_value
        assert_eq!(
            resolve_cache_retention_from(Some(CacheRetention::None), Some("long")),
            CacheRetention::None
        );
        assert_eq!(
            resolve_cache_retention_from(Some(CacheRetention::Long), Some("none")),
            CacheRetention::Long
        );
        assert_eq!(
            resolve_cache_retention_from(Some(CacheRetention::Short), Some("none")),
            CacheRetention::Short
        );

        // Env value takes effect when explicit is None
        assert_eq!(
            resolve_cache_retention_from(None, Some("none")),
            CacheRetention::None
        );
        assert_eq!(
            resolve_cache_retention_from(None, Some("NONE")),
            CacheRetention::None
        );
        assert_eq!(
            resolve_cache_retention_from(None, Some("long")),
            CacheRetention::Long
        );
        assert_eq!(
            resolve_cache_retention_from(None, Some("LONG")),
            CacheRetention::Long
        );
        assert_eq!(
            resolve_cache_retention_from(None, Some("short")),
            CacheRetention::Short
        );
        assert_eq!(
            resolve_cache_retention_from(None, Some(" 1h ")),
            CacheRetention::Long
        );
        assert_eq!(
            resolve_cache_retention_from(None, Some("24h")),
            CacheRetention::Long
        );
        assert_eq!(
            resolve_cache_retention_from(None, Some("extended")),
            CacheRetention::Long
        );
        assert_eq!(
            resolve_cache_retention_from(None, Some(" long\n")),
            CacheRetention::Long
        );
        assert_eq!(
            resolve_cache_retention_from(None, Some("off")),
            CacheRetention::None
        );
        assert_eq!(
            resolve_cache_retention_from(None, Some("disabled")),
            CacheRetention::None
        );
        assert_eq!(
            resolve_cache_retention_from(None, Some("5m")),
            CacheRetention::Short
        );

        // Default when unset or unknown is Short
        assert_eq!(
            resolve_cache_retention_from(None, None),
            CacheRetention::Short
        );
        assert_eq!(
            resolve_cache_retention_from(None, Some("invalid")),
            CacheRetention::Short
        );
    }

    #[test]
    fn serializer_helpers_preserve_legacy_json_fields() {
        let msg = AssistantMessage {
            content: vec![AssistantContentBlock::Text(TextContent {
                text: "hello".to_string(),
                text_signature: None,
            })],
            api: "test-api".to_string(),
            provider: "test-provider".to_string(),
            model: "test-model".to_string(),
            response_id: Some("r1".to_string()),
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            error_message: Some("boom".to_string()),
            timestamp: 1234,
        };
        let partial_event = AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: "hello".to_string(),
            partial: msg.clone(),
        };
        let partial_json = serde_json::to_value(&partial_event).unwrap();
        assert_eq!(partial_json["partial"], assistant_message_to_json(&msg));

        let tool_call = ToolCall {
            id: "t1".to_string(),
            name: "bash".to_string(),
            arguments: serde_json::json!({ "command": "ls" }).as_object().unwrap().clone(),
            arguments_error: Some("bad args".to_string()),
            thought_signature: Some("sig".to_string()),
        };
        let tool_event = AssistantMessageEvent::ToolCallEnd {
            content_index: 0,
            tool_call: tool_call.clone(),
            partial: msg,
        };
        let tool_json = serde_json::to_value(&tool_event).unwrap();
        assert_eq!(tool_json["toolCall"], tool_call_to_json(&tool_call));
    }

    #[test]
    fn calculate_cost_saturates_total_tokens_on_overflow() {
        let mut usage = Usage {
            input: u64::MAX,
            output: u64::MAX,
            cache_read: u64::MAX,
            cache_write: u64::MAX,
            total_tokens: 0,
            cost: UsageCost::default(),
        };
        usage.calculate_cost(&ModelCost::default());
        assert_eq!(usage.total_tokens, u64::MAX);
    }

    #[test]
    fn model_debug_redacts_headers() {
        let mut headers = HashMap::new();
        headers.insert(
            "Authorization".to_string(),
            "Bearer secret-header-token".to_string(),
        );
        let model = Model {
            id: "test".to_string(),
            headers: Some(headers),
            ..Default::default()
        };
        let dbg = format!("{model:?}");
        assert!(!dbg.contains("secret-header-token"), "{dbg}");
        assert!(dbg.contains("[1 headers]"), "{dbg}");
    }

    #[test]
    fn derive_prompt_cache_key_bounds_long_and_unicode_ids() {
        assert_eq!(derive_prompt_cache_key(""), "");
        assert_eq!(derive_prompt_cache_key("   \t\n "), "");
        assert_eq!(derive_prompt_cache_key("  sess-123  "), "sess-123");

        let exact_64 = "a".repeat(64);
        assert_eq!(derive_prompt_cache_key(&exact_64), exact_64);

        let long_ascii = "s".repeat(80);
        let derived_long = derive_prompt_cache_key(&long_ascii);
        assert_eq!(derived_long.len(), 64);
        assert!(derived_long.starts_with("mehh:"));
        assert!(derived_long.bytes().all(|b| b.is_ascii_graphic()));
        assert!(derived_long[5..].bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_eq!(derived_long, derive_prompt_cache_key(&long_ascii));

        let unicode_id = "phi\u{00ea}n-vi\u{1ec7}t-1";
        let derived_unicode = derive_prompt_cache_key(unicode_id);
        assert_eq!(derived_unicode.len(), 64);
        assert!(derived_unicode.starts_with("mehh:"));
        assert!(derived_unicode.bytes().all(|b| b.is_ascii_graphic()));

        let spaced = "session with spaces";
        let derived_spaced = derive_prompt_cache_key(spaced);
        assert_eq!(derived_spaced.len(), 64);
        assert!(derived_spaced.starts_with("mehh:"));
    }

    #[test]
    fn usage_saturating_add_assign_saturates_u64_and_sums_cost() {
        let mut total = Usage {
            input: u64::MAX - 5,
            output: u64::MAX - 5,
            cache_read: u64::MAX - 5,
            cache_write: u64::MAX - 5,
            total_tokens: u64::MAX - 5,
            cost: UsageCost {
                input: 0.25,
                output: 0.50,
                cache_read: 0.125,
                cache_write: 0.0625,
                total: 0.9375,
            },
        };
        let delta = Usage {
            input: 10,
            output: 10,
            cache_read: 10,
            cache_write: 10,
            total_tokens: 10,
            cost: UsageCost {
                input: 0.75,
                output: 1.50,
                cache_read: 0.375,
                cache_write: 0.1875,
                total: 2.8125,
            },
        };
        total.saturating_add_assign(&delta);
        assert_eq!(total.input, u64::MAX);
        assert_eq!(total.output, u64::MAX);
        assert_eq!(total.cache_read, u64::MAX);
        assert_eq!(total.cache_write, u64::MAX);
        assert_eq!(total.total_tokens, u64::MAX);
        assert_eq!(
            total.cost,
            UsageCost {
                input: 1.0,
                output: 2.0,
                cache_read: 0.5,
                cache_write: 0.25,
                total: 3.75,
            }
        );
    }

    #[test]
    fn usage_saturating_add_assign_ignores_non_finite_costs() {
        let mut total = Usage {
            input: 10,
            output: 20,
            cache_read: 30,
            cache_write: 40,
            total_tokens: 100,
            cost: UsageCost {
                input: 1.5,
                output: 2.5,
                cache_read: 0.5,
                cache_write: 0.25,
                total: 4.75,
            },
        };
        let corrupt = Usage {
            input: 1,
            output: 2,
            cache_read: 3,
            cache_write: 4,
            total_tokens: 10,
            cost: UsageCost {
                input: f64::NAN,
                output: f64::INFINITY,
                cache_read: f64::NEG_INFINITY,
                cache_write: f64::NAN,
                total: f64::INFINITY,
            },
        };
        total.saturating_add_assign(&corrupt);
        assert_eq!(total.input, 11);
        assert_eq!(total.output, 22);
        assert_eq!(total.cache_read, 33);
        assert_eq!(total.cache_write, 44);
        assert_eq!(total.total_tokens, 110);
        assert_eq!(
            total.cost,
            UsageCost {
                input: 1.5,
                output: 2.5,
                cache_read: 0.5,
                cache_write: 0.25,
                total: 4.75,
            }
        );
    }

    #[test]
    fn types_audit_fixes_cost_debug_and_thinking_level_map() {
        // 1. calculate_cost sanitizes negative/NaN/Inf rates and overflowing sums
        let mut usage = Usage {
            input: 1,
            output: 1,
            cache_read: 0,
            cache_write: 1,
            total_tokens: 0,
            cost: UsageCost::default(),
        };
        usage.calculate_cost(&ModelCost {
            input: -5.0,
            output: f64::INFINITY,
            cache_read: f64::NAN,
            cache_write: 5e307,
        });
        assert_eq!(usage.cost.input, 0.0);
        assert_eq!(usage.cost.output, 0.0);
        assert_eq!(usage.cost.cache_read, 0.0);
        assert!(usage.cost.cache_write.is_finite());
        assert!(usage.cost.total.is_finite());

        let mut inf_sum = Usage {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write: 0,
            total_tokens: 0,
            cost: UsageCost::default(),
        };
        inf_sum.calculate_cost(&ModelCost {
            input: 1e308,
            output: 1e308,
            cache_read: 0.0,
            cache_write: 0.0,
        });
        assert_eq!(inf_sum.cost.total, 0.0);

        let mut zero_inf = Usage {
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            total_tokens: 0,
            cost: UsageCost::default(),
        };
        zero_inf.calculate_cost(&ModelCost {
            input: f64::INFINITY,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
        });
        assert_eq!(zero_inf.cost.input, 0.0);
        assert_eq!(zero_inf.cost.total, 0.0);

        let mut bad_dst = Usage {
            cost: UsageCost {
                input: f64::NAN,
                output: -1.0,
                total: f64::INFINITY,
                ..Default::default()
            },
            ..Default::default()
        };
        let neg_src = Usage {
            cost: UsageCost {
                input: 2.0,
                output: -5.0,
                total: 2.0,
                ..Default::default()
            },
            ..Default::default()
        };
        bad_dst.saturating_add_assign(&neg_src);
        assert_eq!(bad_dst.cost.input, 2.0);
        assert_eq!(bad_dst.cost.output, 0.0);
        assert_eq!(bad_dst.cost.total, 2.0);

        // 2. Model::Debug redacts base_url query secrets and userinfo
        let m_dbg = Model {
            id: "m".to_string(),
            base_url: "https://user:secretpass@example.com/v1?api_key=TOPSECRET".to_string(),
            ..Default::default()
        };
        let dbg_str = format!("{m_dbg:?}");
        assert!(!dbg_str.contains("secretpass"), "{dbg_str}");
        assert!(!dbg_str.contains("TOPSECRET"), "{dbg_str}");

        // 3. resolve_mapped_thinking_level: case-insensitive, exact lowercase wins, blank => None
        let m_exact = Model {
            thinking_level_map: Some(HashMap::from([
                ("OFF".to_string(), Some("high".to_string())),
                ("off".to_string(), Some("low".to_string())),
                ("High".to_string(), Some("medium".to_string())),
                ("Low".to_string(), Some("   ".to_string())),
            ])),
            ..Default::default()
        };
        assert_eq!(
            resolve_mapped_thinking_level(&m_exact, ThinkingLevel::Off),
            Some(ThinkingLevel::Low)
        );
        assert_eq!(
            resolve_mapped_thinking_level(&m_exact, ThinkingLevel::High),
            Some(ThinkingLevel::Medium)
        );
        assert_eq!(resolve_mapped_thinking_level(&m_exact, ThinkingLevel::Low), None);
    }
}
