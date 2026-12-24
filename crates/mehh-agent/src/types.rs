use std::path::PathBuf;
use std::sync::Arc;
use serde::{Deserialize, Serialize};
use mehh_ai::{
    serialize_assistant_with_role, AssistantMessage, AssistantMessageEvent, Message, TextContent,
    ToolCall, ToolDefinition, ToolResultContentBlock, ToolResultMessage,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionMode {
    Sequential,
    #[default]
    Parallel,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConcurrencyBucket {
    Read,
    Scan,
    Web(Option<String>),
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSchedulingPolicy {
    pub mode: ToolExecutionMode,
    pub concurrency_bucket: ConcurrencyBucket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum QueueMode {
    #[default]
    #[serde(alias = "one_at_a_time", alias = "OneAtATime")]
    OneAtATime,
    #[serde(alias = "All")]
    All,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct AgentToolResult {
    pub content: Vec<ToolResultContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "structuredContent", alias = "structured_content")]
    pub structured_content: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<mehh_ai::Usage>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "isError", alias = "is_error")]
    pub is_error: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminate: Option<bool>,
}

impl AgentToolResult {
    pub fn text(s: impl Into<String>) -> Self {
        Self {
            content: vec![ToolResultContentBlock::Text(TextContent {
                text: s.into(),
                text_signature: None,
            })],
            details: None,
            structured_content: None,
            usage: None,
            is_error: None,
            terminate: None,
        }
    }
}

pub type AgentToolUpdateCallback = Arc<dyn Fn(AgentToolResult) + Send + Sync>;

#[async_trait::async_trait]
pub trait AgentTool: Send + Sync {
    fn name(&self) -> &str;
    fn label(&self) -> &str {
        self.name()
    }
    fn description(&self) -> &str;
    fn parameters(&self) -> serde_json::Value;
    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Parallel
    }
    fn is_read_only(&self) -> Option<bool> {
        None
    }
    fn is_safe_for_auto_approve(&self, _args: &serde_json::Map<String, serde_json::Value>) -> Option<bool> {
        self.is_read_only()
    }
    /// Returns true only for pure local read-only tools safe for speculative
    /// execution at `ToolCallEnd` (excludes network and MCP tools).
    fn is_speculatable(&self) -> bool {
        false
    }
    /// Declares execution mode and concurrency bucket for a specific call's arguments.
    fn scheduling_policy(
        &self,
        _args: &serde_json::Map<String, serde_json::Value>,
    ) -> ToolSchedulingPolicy {
        let concurrency_bucket = match self.name() {
            "read" | "ls" => ConcurrencyBucket::Read,
            "grep" | "find" | "analyze" => ConcurrencyBucket::Scan,
            "web_fetch" | "web_search" | "web_research" => ConcurrencyBucket::Web(None),
            _ => ConcurrencyBucket::Other,
        };
        ToolSchedulingPolicy {
            mode: self.execution_mode(),
            concurrency_bucket,
        }
    }
    /// Optional concise example inputs illustrating valid parameter shapes for this tool.
    fn input_examples(&self) -> Vec<serde_json::Value> {
        Vec::new()
    }
    async fn execute(
        &self,
        tool_call_id: &str,
        params: serde_json::Map<String, serde_json::Value>,
        cancel: tokio_util::sync::CancellationToken,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String>;
}

pub fn tool_to_definition(tool: &dyn AgentTool) -> ToolDefinition {
    ToolDefinition {
        name: tool.name().to_string(),
        description: tool.description().to_string(),
        parameters: tool.parameters(),
        input_examples: tool.input_examples(),
    }
}

#[derive(Clone)]
pub struct AgentContext {
    pub messages: Arc<Vec<Message>>,
    pub tools: Option<Vec<Arc<dyn AgentTool>>>,
}

impl std::fmt::Debug for AgentContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentContext")
            .field("messages", &self.messages)
            .field("tools_count", &self.tools.as_ref().map(|t| t.len()))
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct BeforeToolCallContext {
    pub assistant_message: AssistantMessage,
    pub tool_call: ToolCall,
    pub args: serde_json::Map<String, serde_json::Value>,
    pub context: AgentContext,
}

/// Reserved tool argument used to pass the path a security inspector approved.
/// Injected after validation so tools can revalidate the exact target at write time.
pub const INSPECTED_TARGET_ARG: &str = "__mehh_inspected_target";

/// Reserved tool argument used to pass multiple path targets approved by a
/// security inspector (e.g., for `apply_patch` or transactional `undo_edit`).
/// Serialized as a JSON object mapping logical path/key -> resolved target string.
pub const INSPECTED_TARGETS_ARG: &str = "__mehh_inspected_targets";

/// Removes all internal security-inspector target arguments from `args`.
pub fn strip_inspected_target_args(args: &mut serde_json::Map<String, serde_json::Value>) {
    args.remove(INSPECTED_TARGET_ARG);
    args.remove(INSPECTED_TARGETS_ARG);
}

/// Binds inspector-approved single and/or multi-path targets into `args`.
/// Preserves `Some(empty_map)` as `{}` so fail-closed tools distinguish it from `None`.
pub fn bind_inspected_target_args(
    args: &mut serde_json::Map<String, serde_json::Value>,
    single: Option<PathBuf>,
    multi: Option<std::collections::HashMap<String, PathBuf>>,
) {
    if let Some(target) = single {
        args.insert(
            INSPECTED_TARGET_ARG.to_string(),
            serde_json::Value::String(target.to_string_lossy().into_owned()),
        );
    }
    if let Some(targets) = multi {
        let map: serde_json::Map<String, serde_json::Value> = targets
            .into_iter()
            .map(|(k, v)| (k, serde_json::Value::String(v.to_string_lossy().into_owned())))
            .collect();
        args.insert(
            INSPECTED_TARGETS_ARG.to_string(),
            serde_json::Value::Object(map),
        );
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpeculativeApproval {
    pub approved_path: Option<PathBuf>,
    pub approved_paths: Option<std::collections::HashMap<String, PathBuf>>,
}

pub type CanSpeculateHook = Arc<
    dyn Fn(
            &ToolCall,
            &serde_json::Map<String, serde_json::Value>,
            Option<bool>,
        ) -> Option<SpeculativeApproval>
        + Send
        + Sync,
>;

#[derive(Debug, Clone, Default)]
pub struct BeforeToolCallResult {
    pub block: bool,
    pub reason: Option<String>,
    pub terminate: bool,
    /// Canonical target approved by the inspector for a path-bearing tool.
    pub approved_path: Option<PathBuf>,
    /// Multi-path canonical targets approved by the inspector (e.g., `apply_patch`, transactional `undo_edit`).
    /// `Some(empty_map)` is preserved as `{}` so tools fail closed when an inspector approved zero targets.
    pub approved_paths: Option<std::collections::HashMap<String, PathBuf>>,
    /// Optional structured metadata propagated onto the blocked `ToolResultMessage.details`.
    pub details: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct AfterToolCallContext {
    pub assistant_message: AssistantMessage,
    pub tool_call: ToolCall,
    pub args: serde_json::Map<String, serde_json::Value>,
    pub result: AgentToolResult,
    pub is_error: bool,
    pub duration_ms: Option<u64>,
    pub context: AgentContext,
}

#[derive(Debug, Clone, Default)]
pub struct AfterToolCallResult {
    pub content: Option<Vec<ToolResultContentBlock>>,
    pub details: Option<serde_json::Value>,
    pub structured_content: Option<serde_json::Value>,
    pub is_error: Option<bool>,
    pub usage: Option<mehh_ai::Usage>,
    pub terminate: Option<bool>,
}

pub type BeforeToolCallHook = Arc<
    dyn Fn(BeforeToolCallContext, tokio_util::sync::CancellationToken) -> futures::future::BoxFuture<'static, BeforeToolCallResult>
        + Send
        + Sync,
>;
pub type AfterToolCallHook = Arc<
    dyn Fn(AfterToolCallContext, tokio_util::sync::CancellationToken) -> futures::future::BoxFuture<'static, AfterToolCallResult>
        + Send
        + Sync,
>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnAction {
    Continue,
    End,
}

#[derive(Debug, Clone)]
pub struct FinishTurnDecision {
    pub action: TurnAction,
    /// Provider-only continuation, superseded by queued user messages.
    pub inject_message: Option<Message>,
    /// Set to `true` only when `agent_loop` actually delivers `inject_message`
    /// to the provider after re-checking steering and follow-up queues.
    pub inject_consumed: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

#[derive(Debug, Clone)]
pub struct AgentTurnContext {
    pub turn_index: usize,
    pub messages: Arc<Vec<Message>>,
    pub assistant_message: AssistantMessage,
    pub tool_results: Vec<ToolResultMessage>,
}

pub type FinishTurnHook = Arc<
    dyn Fn(AgentTurnContext, tokio_util::sync::CancellationToken) -> futures::future::BoxFuture<'static, Option<FinishTurnDecision>>
        + Send
        + Sync,
>;

#[derive(Debug, Clone)]
pub struct PrepareRequestContext {
    pub context: AgentContext,
    pub model: mehh_ai::Model,
    pub thinking_level: Option<mehh_ai::ThinkingLevel>,
}

#[derive(Clone, Default)]
pub struct AgentRequestUpdate {
    pub context: Option<AgentContext>,
    /// Lightweight single-tail replacement avoiding cloning the full message history `Vec`.
    pub tail_replacement: Option<Message>,
    pub model: Option<mehh_ai::Model>,
    pub provider: Option<Arc<dyn mehh_ai::LlmProvider>>,
    pub api_key: Option<Option<String>>,
    pub thinking_level: Option<Option<mehh_ai::ThinkingLevel>>,
}

impl std::fmt::Debug for AgentRequestUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentRequestUpdate")
            .field("context", &self.context)
            .field("tail_replacement", &self.tail_replacement)
            .field("model", &self.model)
            .field("provider", &self.provider.as_ref().map(|_| "<LlmProvider>"))
            .field(
                "api_key",
                &self
                    .api_key
                    .as_ref()
                    .map(|inner| inner.as_ref().map(|_| "[REDACTED]")),
            )
            .field("thinking_level", &self.thinking_level)
            .finish()
    }
}

pub type PrepareRequestHook = Arc<
    dyn Fn(PrepareRequestContext, tokio_util::sync::CancellationToken) -> futures::future::BoxFuture<'static, Option<AgentRequestUpdate>>
        + Send
        + Sync,
>;

#[derive(Clone, Default)]
pub struct AgentLoopTurnUpdate {
    pub context: Option<AgentContext>,
    pub messages: Option<Vec<Message>>,
    pub model: Option<mehh_ai::Model>,
    pub provider: Option<Arc<dyn mehh_ai::LlmProvider>>,
    pub api_key: Option<Option<String>>,
    pub thinking_level: Option<Option<mehh_ai::ThinkingLevel>>,
}

impl std::fmt::Debug for AgentLoopTurnUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentLoopTurnUpdate")
            .field("context", &self.context)
            .field("messages", &self.messages)
            .field("model", &self.model)
            .field("provider", &self.provider.as_ref().map(|_| "<LlmProvider>"))
            .field(
                "api_key",
                &self
                    .api_key
                    .as_ref()
                    .map(|inner| inner.as_ref().map(|_| "[REDACTED]")),
            )
            .field("thinking_level", &self.thinking_level)
            .finish()
    }
}

pub type PrepareNextTurnHook = Arc<
    dyn Fn(AgentTurnContext, tokio_util::sync::CancellationToken) -> futures::future::BoxFuture<'static, Option<AgentLoopTurnUpdate>>
        + Send
        + Sync,
>;

pub type TransformContextHook = Arc<
    dyn Fn(Vec<Message>, tokio_util::sync::CancellationToken) -> futures::future::BoxFuture<'static, Vec<Message>>
        + Send
        + Sync,
>;

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    AgentStart,
    #[serde(rename_all = "camelCase")]
    AgentEnd {
        messages: Vec<Message>,
    },
    TurnStart,
    #[serde(rename_all = "camelCase")]
    TurnEnd {
        #[serde(serialize_with = "serialize_assistant_with_role")]
        message: AssistantMessage,
        #[serde(alias = "tool_results")]
        tool_results: Vec<ToolResultMessage>,
    },
    #[serde(rename_all = "camelCase")]
    MessageStart {
        message: Message,
    },
    #[serde(rename_all = "camelCase")]
    MessageUpdate {
        #[serde(serialize_with = "serialize_assistant_with_role")]
        message: AssistantMessage,
        #[serde(alias = "assistant_message_event")]
        assistant_message_event: AssistantMessageEvent,
    },
    #[serde(rename_all = "camelCase")]
    MessageEnd {
        message: Message,
    },
    #[serde(rename_all = "camelCase")]
    ToolExecutionStart {
        #[serde(alias = "tool_call_id")]
        tool_call_id: String,
        #[serde(alias = "tool_name")]
        tool_name: String,
        args: serde_json::Map<String, serde_json::Value>,
    },
    #[serde(rename_all = "camelCase")]
    ToolExecutionUpdate {
        #[serde(alias = "tool_call_id")]
        tool_call_id: String,
        #[serde(alias = "tool_name")]
        tool_name: String,
        args: serde_json::Map<String, serde_json::Value>,
        #[serde(alias = "partial_result")]
        partial_result: AgentToolResult,
    },
    #[serde(rename_all = "camelCase")]
    ToolExecutionEnd {
        #[serde(alias = "tool_call_id")]
        tool_call_id: String,
        #[serde(alias = "tool_name")]
        tool_name: String,
        result: AgentToolResult,
        #[serde(alias = "is_error")]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "durationMs", alias = "duration_ms")]
        duration_ms: Option<u64>,
    },
}

#[derive(Clone)]
pub struct AgentState {
    pub system_prompt: String,
    pub model: mehh_ai::Model,
    pub thinking_level: Option<mehh_ai::ThinkingLevel>,
    pub tools: Vec<Arc<dyn AgentTool>>,
    pub messages: Vec<Message>,
    pub is_streaming: bool,
    pub streaming_message: Option<Message>,
    pub pending_tool_calls: std::collections::HashSet<String>,
    pub error_message: Option<String>,
}

impl std::fmt::Debug for AgentState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentState")
            .field("system_prompt", &self.system_prompt)
            .field("model", &self.model)
            .field("thinking_level", &self.thinking_level)
            .field("tools_count", &self.tools.len())
            .field("messages", &self.messages)
            .field("is_streaming", &self.is_streaming)
            .field("streaming_message", &self.streaming_message)
            .field("pending_tool_calls", &self.pending_tool_calls)
            .field("error_message", &self.error_message)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mehh_ai::{Model, ModelCost};

    fn dummy_assistant_message() -> AssistantMessage {
        let model = Model {
            id: "dummy".to_string(),
            name: "Dummy".to_string(),
            api: "test".to_string(),
            provider: "test".to_string(),
            base_url: "http://localhost".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 1000,
            max_tokens: 100,
            headers: None,
            ..Default::default()
        };
        AssistantMessage::empty_for_model(&model)
    }

    #[test]
    fn test_agent_event_serde_camel_case_fields() {
        let ev = AgentEvent::ToolExecutionStart {
            tool_call_id: "call_123".to_string(),
            tool_name: "test_tool".to_string(),
            args: serde_json::Map::new(),
        };
        let val = serde_json::to_value(&ev).unwrap();
        assert_eq!(val["type"], "tool_execution_start");
        assert_eq!(val["toolCallId"], "call_123");
        assert_eq!(val["toolName"], "test_tool");
        assert!(val.get("tool_call_id").is_none());

        // Deserialize from camelCase
        let deser: AgentEvent = serde_json::from_value(val).unwrap();
        match deser {
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                ..
            } => {
                assert_eq!(tool_call_id, "call_123");
                assert_eq!(tool_name, "test_tool");
            }
            _ => panic!("wrong variant"),
        }

        // Deserialize from snake_case alias
        let snake_json = serde_json::json!({
            "type": "tool_execution_start",
            "tool_call_id": "call_456",
            "tool_name": "bash",
            "args": {}
        });
        let deser_snake: AgentEvent = serde_json::from_value(snake_json).unwrap();
        match deser_snake {
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                ..
            } => {
                assert_eq!(tool_call_id, "call_456");
                assert_eq!(tool_name, "bash");
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_agent_event_turn_end_message_role_assistant() {
        let msg = dummy_assistant_message();
        let ev = AgentEvent::TurnEnd {
            message: msg,
            tool_results: Vec::new(),
        };
        let val = serde_json::to_value(&ev).unwrap();
        assert_eq!(val["type"], "turn_end");
        assert_eq!(val["message"]["role"], "assistant");
        assert!(val.get("toolResults").is_some());
    }

    #[test]
    fn test_queue_mode_serde() {
        assert_eq!(serde_json::to_string(&QueueMode::OneAtATime).unwrap(), "\"one-at-a-time\"");
        assert_eq!(serde_json::to_string(&QueueMode::All).unwrap(), "\"all\"");

        let d1: QueueMode = serde_json::from_str("\"one-at-a-time\"").unwrap();
        assert_eq!(d1, QueueMode::OneAtATime);

        let d2: QueueMode = serde_json::from_str("\"one_at_a_time\"").unwrap();
        assert_eq!(d2, QueueMode::OneAtATime);

        let d3: QueueMode = serde_json::from_str("\"OneAtATime\"").unwrap();
        assert_eq!(d3, QueueMode::OneAtATime);

        let d4: QueueMode = serde_json::from_str("\"all\"").unwrap();
        assert_eq!(d4, QueueMode::All);

        let d5: QueueMode = serde_json::from_str("\"All\"").unwrap();
        assert_eq!(d5, QueueMode::All);
    }

    #[test]
    fn debug_redacts_api_key_in_update_structs() {
        let req_update = AgentRequestUpdate {
            api_key: Some(Some("sk-secret-req-key".to_string())),
            ..Default::default()
        };
        let req_dbg = format!("{req_update:?}");
        assert!(!req_dbg.contains("sk-secret-req-key"), "{req_dbg}");
        assert!(req_dbg.contains("[REDACTED]"), "{req_dbg}");

        let turn_update = AgentLoopTurnUpdate {
            api_key: Some(Some("sk-secret-turn-key".to_string())),
            ..Default::default()
        };
        let turn_dbg = format!("{turn_update:?}");
        assert!(!turn_dbg.contains("sk-secret-turn-key"), "{turn_dbg}");
        assert!(turn_dbg.contains("[REDACTED]"), "{turn_dbg}");
    }
}
