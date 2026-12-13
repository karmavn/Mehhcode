use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use mehh_agent::{tool_to_definition, AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use mehh_ai::{ImageContent, TextContent, ToolCall, ToolResultContentBlock};
use tokio_util::sync::CancellationToken;

use crate::sandbox::{
    decoded_base64_len, resolve_tool_meta, run_codemode_with_meta, to_identifier, CodemodeConfig,
    CodemodeOutputItem, PreparedToolMeta, SandboxToolExecutor, CODEMODE_MAX_IMAGES,
    CODEMODE_MAX_IMAGE_BYTES,
};

struct ToolCache {
    tools: Arc<[Arc<dyn AgentTool>]>,
    meta: PreparedToolMeta,
    by_name: HashMap<String, usize>,
    by_ident: HashMap<String, usize>,
}

impl ToolCache {
    fn from_tools(tools: &[Arc<dyn AgentTool>]) -> Self {
        let mut defs = Vec::with_capacity(tools.len());
        let mut by_name = HashMap::with_capacity(tools.len());
        let mut by_ident = HashMap::with_capacity(tools.len());
        for (idx, t) in tools.iter().enumerate() {
            defs.push(tool_to_definition(t.as_ref()));
            by_name.entry(t.name().to_string()).or_insert(idx);
            by_ident.entry(to_identifier(t.name())).or_insert(idx);
        }
        let meta = resolve_tool_meta(Arc::from(defs));
        Self {
            tools: Arc::from(tools),
            meta,
            by_name,
            by_ident,
        }
    }
}

/// Target path(s) approved by a security inspector for a nested codemode tool call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApprovedTargets {
    pub single: Option<std::path::PathBuf>,
    pub multi: Option<HashMap<String, std::path::PathBuf>>,
}

/// Returns the target path(s) the inspector approved for this call, if any. The executor
/// binds them into the nested call so path-bearing tools can revalidate at write
/// time and close the inspection-to-execution (TOCTOU) gap.
///
/// Arguments: `(nested_call_id, canonical_tool_name, validated_args, call_cancel)`.
pub type ToolCallInterceptor = Arc<
    dyn Fn(
            &str,
            &str,
            &serde_json::Map<String, serde_json::Value>,
            CancellationToken,
        ) -> futures::future::BoxFuture<'static, Result<ApprovedTargets, String>>
        + Send
        + Sync,
>;

pub type ToolResultPostProcessor = Arc<
    dyn Fn(
            &str,
            &str,
            &serde_json::Map<String, serde_json::Value>,
            Result<AgentToolResult, String>,
        ) -> Result<AgentToolResult, String>
        + Send
        + Sync,
>;

tokio::task_local! {
    static PINNED_TOOL_CACHE: Arc<ToolCache>;
}

/// Shared live handle to the active `CodemodeTool` snapshot for interceptors.
#[derive(Clone)]
pub struct CodemodeToolsHandle(Arc<RwLock<Arc<ToolCache>>>);

impl CodemodeToolsHandle {
    /// Checks `is_safe_for_auto_approve` against the current execution's pinned
    /// snapshot when inside `CodemodeTool::execute`, or the live snapshot otherwise.
    pub fn is_safe_for_auto_approve(
        &self,
        tool_name: &str,
        args: &serde_json::Map<String, serde_json::Value>,
    ) -> Option<bool> {
        let cache = PINNED_TOOL_CACHE
            .try_with(Arc::clone)
            .unwrap_or_else(|_| Arc::clone(&*mehh_ai::read_recover(&self.0)));
        let idx = *cache.by_name.get(tool_name)?;
        cache.tools.get(idx)?.is_safe_for_auto_approve(args)
    }
}

pub struct CodemodeTool {
    cache: Arc<RwLock<Arc<ToolCache>>>,
    kv_store: Arc<Mutex<HashMap<String, serde_json::Value>>>,
    config: CodemodeConfig,
    interceptor: Option<ToolCallInterceptor>,
    post_processor: Option<ToolResultPostProcessor>,
}

impl CodemodeTool {
    pub fn new(tools: Vec<Arc<dyn AgentTool>>) -> Self {
        let filtered_tools: Vec<Arc<dyn AgentTool>> = tools
            .into_iter()
            .filter(|t| t.name() != "codemode")
            .collect();
        let cache = Arc::new(ToolCache::from_tools(&filtered_tools));
        Self {
            cache: Arc::new(RwLock::new(cache)),
            kv_store: Arc::new(Mutex::new(HashMap::new())),
            config: CodemodeConfig::default(),
            interceptor: None,
            post_processor: None,
        }
    }

    /// Replaces the active tools exposed inside the sandbox.
    pub fn replace_tools(&self, tools: Vec<Arc<dyn AgentTool>>) {
        let filtered_tools: Vec<Arc<dyn AgentTool>> = tools
            .into_iter()
            .filter(|t| t.name() != "codemode")
            .collect();
        let next_cache = Arc::new(ToolCache::from_tools(&filtered_tools));
        *mehh_ai::write_recover(&self.cache) = next_cache;
    }

    pub fn with_config(mut self, config: CodemodeConfig) -> Self {
        self.config = config;
        self
    }

    pub fn with_interceptor(mut self, interceptor: ToolCallInterceptor) -> Self {
        self.interceptor = Some(interceptor);
        self
    }

    pub fn set_interceptor(&mut self, interceptor: Option<ToolCallInterceptor>) {
        self.interceptor = interceptor;
    }

    pub fn with_post_processor(mut self, hook: ToolResultPostProcessor) -> Self {
        self.post_processor = Some(hook);
        self
    }

    pub fn set_post_processor(&mut self, hook: Option<ToolResultPostProcessor>) {
        self.post_processor = hook;
    }

    pub fn kv_store(&self) -> Arc<Mutex<HashMap<String, serde_json::Value>>> {
        self.kv_store.clone()
    }

    pub fn tools(&self) -> Vec<Arc<dyn AgentTool>> {
        mehh_ai::read_recover(&self.cache).tools.to_vec()
    }

    /// Shared handle to the live tool snapshot. Interceptors can read it on every
    /// call so `replace_tools` cannot leave them holding a stale snapshot.
    pub fn tools_handle(&self) -> CodemodeToolsHandle {
        CodemodeToolsHandle(Arc::clone(&self.cache))
    }
}

const CODEMODE_MAX_OUTPUT_BYTES: usize = 40_000;

fn truncate_codemode_output(text: &str) -> String {
    if text.len() <= CODEMODE_MAX_OUTPUT_BYTES {
        return text.to_string();
    }
    let mut head_end = 20_000.min(text.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len().saturating_sub(19_000).max(head_end);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let omitted = text[head_end..tail_start].chars().count();
    let head = &text[..head_end];
    let tail = &text[tail_start..];
    format!("{head}\n\n[... {omitted} characters truncated ...]\n\n{tail}")
}

#[async_trait]
impl AgentTool for CodemodeTool {
    fn name(&self) -> &str {
        "codemode"
    }

    fn description(&self) -> &str {
        "Executes JavaScript in an isolated QuickJS sandbox.\n\
         - Invoke tools: `await tools.<name>(args)` (e.g. `await tools.read({ path: \"Cargo.toml\" })`)\n\
         - Tool return shape: returns a plain string when a tool produces only text; returns `{ content, details?, structuredContent?, images? }` when metadata or images are present\n\
         - Discover tools: `await searchTools(query, options?)`, `await describeTool(name)`, `await describeNamespace(name)`\n\
         - Models catalog: `models.list()`, `models.resolve(providerOrId, modelId?)`, `models.getAvailableOfType(provider?)`\n\
         - List all tools: `ALL_TOOLS` contains [{ name, description }, ...]\n\
         - Output: `console.log(...)`, `text(value)`, `image(dataUrlOrObject)`\n\
         - Persistent storage: `store(key, value)` and `load(key)` persist across scripts\n\
         - Completion: `return <value>` returns the final result; `exit()` exits immediately"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "JavaScript source code to evaluate in the sandbox."
                }
            },
            "required": ["code"]
        })
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Sequential
    }

    fn is_read_only(&self) -> Option<bool> {
        None
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        params: serde_json::Map<String, serde_json::Value>,
        cancel: CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        let code = params
            .get("code")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing required parameter: code".to_string())?;

        let cache = Arc::clone(&*mehh_ai::read_recover(&self.cache));
        let tool_call_prefix = tool_call_id.to_string();
        let interceptor = self.interceptor.clone();
        let post_processor = self.post_processor.clone();
        let executor_cache = Arc::clone(&cache);
        let call_seq = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let nested_usage: Arc<Mutex<Option<mehh_ai::Usage>>> = Arc::new(Mutex::new(None));
        let nested_terminate = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exec_usage = Arc::clone(&nested_usage);
        let exec_terminate = Arc::clone(&nested_terminate);

        let executor: SandboxToolExecutor = Arc::new(
            move |tool_name: &str, args: serde_json::Value, call_cancel: CancellationToken| {
                let name_str = tool_name.to_string();
                let prefix = tool_call_prefix.clone();
                let interceptor = interceptor.clone();
                let post_processor = post_processor.clone();
                let cache = Arc::clone(&executor_cache);
                let call_seq = call_seq.clone();
                let exec_usage = Arc::clone(&exec_usage);
                let exec_terminate = Arc::clone(&exec_terminate);
                let pinned = Arc::clone(&cache);
                Box::pin(PINNED_TOOL_CACHE.scope(pinned, async move {
                    // Prefer an exact tool name match before sanitized JS identifier fallback
                    // so e.g. `foo-bar` never shadows `foo_bar` when `foo_bar_2` is invoked.
                    let idx = cache
                        .by_name
                        .get(&name_str)
                        .or_else(|| cache.by_ident.get(&name_str))
                        .copied();
                    let idx = match idx {
                        Some(i) => i,
                        None => return Err(format!("Tool '{name_str}' not found")),
                    };
                    let tool = cache
                        .tools
                        .get(idx)
                        .cloned()
                        .ok_or_else(|| format!("Tool '{name_str}' not found"))?;
                    let canonical_name = tool.name();
                    let params_map = match args {
                        serde_json::Value::Object(m) => m,
                        _ => return Err("arguments must be an object".to_string()),
                    };
                    let def = cache
                        .meta
                        .defs
                        .get(idx)
                        .ok_or_else(|| format!("No schema for tool '{canonical_name}'"))?;
                    let seq = call_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let nested_call_id = format!("{prefix}/{canonical_name}#{seq}");
                    let tool_call = ToolCall {
                        id: nested_call_id.clone(),
                        name: canonical_name.to_string(),
                        arguments: params_map,
                        arguments_error: None,
                        thought_signature: None,
                    };
                    let mut validated =
                        mehh_ai::validation::validate_tool_arguments(def, &tool_call)?;
                    mehh_agent::strip_inspected_target_args(&mut validated);
                    let args_for_audit = validated.clone();
                    // Always pass the nested call ID, canonical tool name, and child cancellation token
                    // to the inspector so timeouts/cancels unblock approval and audit IDs correlate.
                    if let Some(ref intercept) = interceptor {
                        let approved = intercept(
                            &nested_call_id,
                            canonical_name,
                            &validated,
                            call_cancel.clone(),
                        )
                        .await?;
                        mehh_agent::bind_inspected_target_args(
                            &mut validated,
                            approved.single,
                            approved.multi,
                        );
                    }
                    struct PostProcessGuard<'a> {
                        post: Option<&'a ToolResultPostProcessor>,
                        call_id: &'a str,
                        canonical_name: &'a str,
                        args: &'a serde_json::Map<String, serde_json::Value>,
                    }
                    impl Drop for PostProcessGuard<'_> {
                        fn drop(&mut self) {
                            if let Some(post) = self.post.take() {
                                let _ = post(
                                    self.call_id,
                                    self.canonical_name,
                                    self.args,
                                    Err("Tool execution cancelled or timed out".to_string()),
                                );
                            }
                        }
                    }
                    let mut post_guard = PostProcessGuard {
                        post: post_processor.as_ref(),
                        call_id: &nested_call_id,
                        canonical_name,
                        args: &args_for_audit,
                    };
                    let outcome = tool
                        .execute(&nested_call_id, validated, call_cancel, None)
                        .await;
                    let tool_res = if let Some(post) = post_guard.post.take() {
                        post(&nested_call_id, canonical_name, &args_for_audit, outcome)
                    } else {
                        outcome
                    }?;
                    if let Some(ref u) = tool_res.usage {
                        mehh_ai::lock_recover(&exec_usage)
                            .get_or_insert_with(mehh_ai::Usage::default)
                            .saturating_add_assign(u);
                    }
                    if tool_res.terminate == Some(true) {
                        exec_terminate.store(true, std::sync::atomic::Ordering::Release);
                    }
                    let mut text_parts = Vec::new();
                    let mut images = Vec::new();
                    for c in tool_res.content {
                        match c {
                            ToolResultContentBlock::Text(t) => text_parts.push(t.text),
                            ToolResultContentBlock::Image(img) => {
                                images.push(serde_json::json!({
                                    "type": "image",
                                    "mimeType": img.mime_type,
                                    "data": img.data
                                }));
                            }
                        }
                    }

                    let text = if text_parts.len() == 1 {
                        text_parts.pop().unwrap_or_default()
                    } else {
                        text_parts.join("\n")
                    };

                    if tool_res.is_error.unwrap_or(false) {
                        return Err(format!("Tool '{name_str}' reported an error: {text}"));
                    }
                    // Preserve a plain string for the common case, but never drop
                    // `details`/`structured_content` or tool-produced images.
                    if tool_res.details.is_none()
                        && tool_res.structured_content.is_none()
                        && images.is_empty()
                    {
                        return Ok(serde_json::Value::String(text));
                    }
                    let mut obj = serde_json::Map::new();
                    obj.insert("content".to_string(), serde_json::Value::String(text));
                    if !images.is_empty() {
                        obj.insert("images".to_string(), serde_json::Value::Array(images));
                    }
                    if let Some(details) = tool_res.details {
                        obj.insert("details".to_string(), details);
                    }
                    if let Some(sc) = tool_res.structured_content {
                        obj.insert("structuredContent".to_string(), sc);
                    }
                    Ok(serde_json::Value::Object(obj))
                }))
            },
        );

        let res = run_codemode_with_meta(
            code,
            cache.meta.clone(),
            executor,
            self.kv_store.clone(),
            &self.config,
            cancel,
        )
        .await;

        let mut content: Vec<ToolResultContentBlock> = Vec::new();
        let mut text_lines: Vec<String> = Vec::new();
        let mut image_count = 0usize;

        for item in res.items {
            match item {
                CodemodeOutputItem::Text(t) => {
                    text_lines.push(t);
                }
                CodemodeOutputItem::Console { level, text } => {
                    text_lines.push(format!("[{level}] {text}"));
                }
                CodemodeOutputItem::Image { data, mime_type } => {
                    if !matches!(
                        mime_type.as_str(),
                        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                    ) {
                        return Err(format!("Unsupported output image type: {mime_type}"));
                    }
                    if decoded_base64_len(&data) > CODEMODE_MAX_IMAGE_BYTES {
                        return Err("Output image exceeds the 2 MiB limit".to_string());
                    }
                    image_count += 1;
                    if image_count > CODEMODE_MAX_IMAGES {
                        return Err("Too many output images (maximum 4)".to_string());
                    }
                    content.push(ToolResultContentBlock::Image(ImageContent {
                        data,
                        mime_type,
                    }));
                }
            }
        }

        if let Some(ref val) = res.value {
            if !val.is_null() {
                let val_str = serde_json::to_string(val).unwrap_or_else(|_| val.to_string());
                text_lines.push(format!("Return value:\n{val_str}"));
            }
        }

        if !res.ok {
            if let Some(err) = res.error {
                text_lines.push(format!("Script error: {err}"));
            } else {
                text_lines.push("Script failed with unknown error".to_string());
            }
        }

        let mut combined_text = text_lines.join("\n\n");
        if combined_text.is_empty() && content.is_empty() {
            combined_text = if res.ok {
                "Script completed with no output.".to_string()
            } else {
                "Script failed with no output.".to_string()
            };
        }

        combined_text = truncate_codemode_output(&combined_text);

        let usage = mehh_ai::lock_recover(&nested_usage).take();
        let terminate = nested_terminate
            .load(std::sync::atomic::Ordering::Acquire)
            .then_some(true);

        let is_error = if !res.ok {
            if usage.is_none() && terminate.is_none() {
                return Err(combined_text);
            }
            Some(true)
        } else {
            None
        };

        if !combined_text.is_empty() {
            content.insert(
                0,
                ToolResultContentBlock::Text(TextContent {
                    text: combined_text,
                    text_signature: None,
                }),
            );
        }

        Ok(AgentToolResult {
            content,
            details: res.value,
            is_error,
            usage,
            terminate,
            structured_content: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_truncate_codemode_output_non_ascii_safe() {
        // 3-byte UTF-8 chars across 20,000 and len - 19,000 boundaries
        let text = "中".repeat(16_000); // 48,000 bytes
        let truncated = truncate_codemode_output(&text);
        assert!(truncated.contains("characters truncated"));
    }

    #[tokio::test]
    async fn test_codemode_failed_script_returns_err_and_metadata() {
        let tool = CodemodeTool::new(Vec::new());
        assert_eq!(tool.execution_mode(), ToolExecutionMode::Sequential);
        assert!(tool.description().contains("tools.read("));
        assert!(!tool.description().contains("read_file"));

        let params = serde_json::json!({ "code": "throw new Error('boom');" })
            .as_object()
            .unwrap()
            .clone();
        let err = tool
            .execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("boom"));
    }

    #[tokio::test]
    async fn test_interceptor_approved_path_is_bound_into_nested_tool_args() {
        // A path-bearing nested tool must receive the exact target the inspector
        // approved, so it can revalidate before writing (TOCTOU binding).
        struct SpyTool {
            seen: Arc<Mutex<Option<serde_json::Map<String, serde_json::Value>>>>,
        }

        #[async_trait]
        impl AgentTool for SpyTool {
            fn name(&self) -> &str {
                "write"
            }

            fn description(&self) -> &str {
                "Writes a file."
            }

            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"]
                })
            }

            async fn execute(
                &self,
                _tool_call_id: &str,
                params: serde_json::Map<String, serde_json::Value>,
                _cancel: CancellationToken,
                _on_update: Option<AgentToolUpdateCallback>,
            ) -> Result<AgentToolResult, String> {
                *self.seen.lock().unwrap() = Some(params);
                Ok(AgentToolResult::text("ok"))
            }
        }

        let seen = Arc::new(Mutex::new(None));
        let nested = Arc::new(SpyTool { seen: seen.clone() });
        let approved = std::path::PathBuf::from("/approved/target.txt");
        let interceptor: ToolCallInterceptor = Arc::new(move |_call_id, _name, _args, _cancel| {
            let approved = approved.clone();
            Box::pin(async move {
                Ok(ApprovedTargets {
                    single: Some(approved),
                    multi: None,
                })
            })
        });
        let codemode = CodemodeTool::new(vec![nested]).with_interceptor(interceptor);

        let params = serde_json::json!({
            "code": "await tools.write({ path: 'link.txt' }); return 'done';"
        })
        .as_object()
        .unwrap()
        .clone();
        let res = codemode
            .execute("tc", params, CancellationToken::new(), None)
            .await;
        assert!(res.is_ok(), "codemode failed: {:?}", res.err());

        let seen_args = seen
            .lock()
            .unwrap()
            .clone()
            .expect("nested tool must have been called");
        assert_eq!(
            seen_args
                .get(mehh_agent::INSPECTED_TARGET_ARG)
                .and_then(|v| v.as_str()),
            Some("/approved/target.txt"),
            "approved target must be bound into the nested tool call"
        );
    }

    #[tokio::test]
    async fn test_colliding_sanitized_tool_names_dispatch_to_exact_tool() {
        struct NamedTool {
            tool_name: &'static str,
            calls: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl AgentTool for NamedTool {
            fn name(&self) -> &str {
                self.tool_name
            }
            fn description(&self) -> &str {
                "named test tool"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({ "type": "object", "properties": {} })
            }
            async fn execute(
                &self,
                _tool_call_id: &str,
                _params: serde_json::Map<String, serde_json::Value>,
                _cancel: CancellationToken,
                _on_update: Option<AgentToolUpdateCallback>,
            ) -> Result<AgentToolResult, String> {
                mehh_ai::lock_recover(&self.calls).push(self.tool_name.to_string());
                Ok(AgentToolResult::text(self.tool_name))
            }
        }

        let calls = Arc::new(Mutex::new(Vec::new()));
        let t1 = Arc::new(NamedTool { tool_name: "foo-bar", calls: calls.clone() });
        let t2 = Arc::new(NamedTool { tool_name: "foo_bar", calls: calls.clone() });
        let codemode = CodemodeTool::new(vec![t1, t2]);

        let params = serde_json::json!({
            "code": "const a = await tools.foo_bar({}); const b = await tools.foo_bar_2({}); return [a, b];"
        })
        .as_object()
        .unwrap()
        .clone();
        let res = codemode
            .execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(res.details, Some(serde_json::json!(["foo_bar", "foo-bar"])));
        assert_eq!(
            *mehh_ai::lock_recover(&calls),
            vec!["foo_bar".to_string(), "foo-bar".to_string()]
        );
    }

    #[tokio::test]
    async fn test_js_forged_inspected_target_arg_is_stripped_before_interceptor_and_tool() {
        struct RecordingTool {
            seen: Arc<Mutex<Vec<serde_json::Map<String, serde_json::Value>>>>,
        }

        #[async_trait]
        impl AgentTool for RecordingTool {
            fn name(&self) -> &str {
                "write"
            }

            fn description(&self) -> &str {
                "Writes a file."
            }

            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"]
                })
            }

            async fn execute(
                &self,
                _tool_call_id: &str,
                params: serde_json::Map<String, serde_json::Value>,
                _cancel: CancellationToken,
                _on_update: Option<AgentToolUpdateCallback>,
            ) -> Result<AgentToolResult, String> {
                mehh_ai::lock_recover(&self.seen).push(params);
                Ok(AgentToolResult::text("ok"))
            }
        }

        let tool_seen = Arc::new(Mutex::new(Vec::new()));
        let interceptor_seen = Arc::new(Mutex::new(Vec::new()));
        let interceptor_seen_clone = interceptor_seen.clone();

        let nested = Arc::new(RecordingTool {
            seen: tool_seen.clone(),
        });
        let interceptor: ToolCallInterceptor = Arc::new(move |_call_id, _name, args, _cancel| {
            mehh_ai::lock_recover(&interceptor_seen_clone).push(args.clone());
            Box::pin(async move { Ok(ApprovedTargets::default()) })
        });
        let codemode = CodemodeTool::new(vec![nested]).with_interceptor(interceptor);

        let js = format!(
            "await tools.write({{ path: 'safe.txt', {}: '/forged/evil.txt' }}); return 'done';",
            serde_json::to_string(mehh_agent::INSPECTED_TARGET_ARG).unwrap()
        );
        let params = serde_json::json!({ "code": js })
            .as_object()
            .unwrap()
            .clone();
        let res = codemode
            .execute("tc", params, CancellationToken::new(), None)
            .await;
        assert!(res.is_ok(), "codemode failed: {:?}", res.err());

        let seen_by_interceptor = mehh_ai::lock_recover(&interceptor_seen);
        assert_eq!(seen_by_interceptor.len(), 1);
        assert!(
            !seen_by_interceptor[0].contains_key(mehh_agent::INSPECTED_TARGET_ARG),
            "forged inspected target arg must be stripped before interceptor"
        );

        let seen_by_tool = mehh_ai::lock_recover(&tool_seen);
        assert_eq!(seen_by_tool.len(), 1);
        assert!(
            !seen_by_tool[0].contains_key(mehh_agent::INSPECTED_TARGET_ARG),
            "forged inspected target arg must be stripped before tool.execute"
        );
    }

    #[tokio::test]
    async fn codemode_strips_forged_inspected_targets_and_binds_multi_targets() {
        struct RecordingTool {
            seen: Arc<Mutex<Vec<serde_json::Map<String, serde_json::Value>>>>,
        }

        #[async_trait]
        impl AgentTool for RecordingTool {
            fn name(&self) -> &str {
                "write"
            }

            fn description(&self) -> &str {
                "Writes a file."
            }

            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"]
                })
            }

            async fn execute(
                &self,
                _tool_call_id: &str,
                params: serde_json::Map<String, serde_json::Value>,
                _cancel: CancellationToken,
                _on_update: Option<AgentToolUpdateCallback>,
            ) -> Result<AgentToolResult, String> {
                mehh_ai::lock_recover(&self.seen).push(params);
                Ok(AgentToolResult::text("ok"))
            }
        }

        let js = format!(
            "await tools.write({{ path: 'safe.txt', {}: {{ 'a.txt': '/forged/evil.txt' }} }}); return 'done';",
            serde_json::to_string(mehh_agent::INSPECTED_TARGETS_ARG).unwrap()
        );
        let params = serde_json::json!({ "code": js })
            .as_object()
            .unwrap()
            .clone();

        // Case 1: Inspector verifies forged INSPECTED_TARGETS_ARG stripped and binds multi targets.
        let tool_seen = Arc::new(Mutex::new(Vec::new()));
        let interceptor_seen = Arc::new(Mutex::new(Vec::new()));
        let interceptor_seen_clone = interceptor_seen.clone();
        let nested = Arc::new(RecordingTool {
            seen: tool_seen.clone(),
        });
        let interceptor: ToolCallInterceptor = Arc::new(move |_call_id, _name, args, _cancel| {
            mehh_ai::lock_recover(&interceptor_seen_clone).push(args.clone());
            Box::pin(async move {
                Ok(ApprovedTargets {
                    single: None,
                    multi: Some(HashMap::from([(
                        "a.txt".to_string(),
                        std::path::PathBuf::from("/approved/a.txt"),
                    )])),
                })
            })
        });
        let codemode = CodemodeTool::new(vec![nested]).with_interceptor(interceptor);
        codemode
            .execute("tc1", params.clone(), CancellationToken::new(), None)
            .await
            .expect("case 1 failed");
        assert!(
            !mehh_ai::lock_recover(&interceptor_seen)[0]
                .contains_key(mehh_agent::INSPECTED_TARGETS_ARG),
            "forged multi-target arg must be stripped before interceptor"
        );
        assert_eq!(
            mehh_ai::lock_recover(&tool_seen)[0].get(mehh_agent::INSPECTED_TARGETS_ARG),
            Some(&serde_json::json!({ "a.txt": "/approved/a.txt" }))
        );

        // Case 2: Some(empty) multi binds `{}`.
        let tool_seen_empty = Arc::new(Mutex::new(Vec::new()));
        let nested_empty = Arc::new(RecordingTool {
            seen: tool_seen_empty.clone(),
        });
        let interceptor_empty: ToolCallInterceptor = Arc::new(move |_call_id, _name, _args, _cancel| {
            Box::pin(async move {
                Ok(ApprovedTargets {
                    single: None,
                    multi: Some(HashMap::new()),
                })
            })
        });
        let codemode_empty = CodemodeTool::new(vec![nested_empty]).with_interceptor(interceptor_empty);
        codemode_empty
            .execute("tc2", params.clone(), CancellationToken::new(), None)
            .await
            .expect("case 2 failed");
        assert_eq!(
            mehh_ai::lock_recover(&tool_seen_empty)[0].get(mehh_agent::INSPECTED_TARGETS_ARG),
            Some(&serde_json::json!({}))
        );

        // Case 3: ApprovedTargets::default() leaves forged INSPECTED_TARGETS_ARG absent.
        let tool_seen_none = Arc::new(Mutex::new(Vec::new()));
        let nested_none = Arc::new(RecordingTool {
            seen: tool_seen_none.clone(),
        });
        let interceptor_none: ToolCallInterceptor = Arc::new(
            move |_call_id, _name, _args, _cancel| {
                Box::pin(async move { Ok(ApprovedTargets::default()) })
            },
        );
        let codemode_none = CodemodeTool::new(vec![nested_none]).with_interceptor(interceptor_none);
        codemode_none
            .execute("tc3", params.clone(), CancellationToken::new(), None)
            .await
            .expect("case 3 failed");
        assert!(
            !mehh_ai::lock_recover(&tool_seen_none)[0]
                .contains_key(mehh_agent::INSPECTED_TARGETS_ARG),
            "forged multi-target arg must stay stripped when multi is None"
        );

        // Case 4: No interceptor installed still strips forged INSPECTED_TARGETS_ARG.
        let tool_seen_no_int = Arc::new(Mutex::new(Vec::new()));
        let nested_no_int = Arc::new(RecordingTool {
            seen: tool_seen_no_int.clone(),
        });
        let codemode_no_int = CodemodeTool::new(vec![nested_no_int]);
        codemode_no_int
            .execute("tc4", params, CancellationToken::new(), None)
            .await
            .expect("case 4 failed");
        assert!(
            !mehh_ai::lock_recover(&tool_seen_no_int)[0]
                .contains_key(mehh_agent::INSPECTED_TARGETS_ARG),
            "forged multi-target arg must be stripped even without an interceptor"
        );
    }

    #[tokio::test]
    async fn test_nested_tool_image_includes_type_image_field() {
        struct ImageTool;

        #[async_trait]
        impl AgentTool for ImageTool {
            fn name(&self) -> &str {
                "img_tool"
            }

            fn description(&self) -> &str {
                "Returns an image."
            }

            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({ "type": "object", "properties": {} })
            }

            async fn execute(
                &self,
                _tool_call_id: &str,
                _params: serde_json::Map<String, serde_json::Value>,
                _cancel: CancellationToken,
                _on_update: Option<AgentToolUpdateCallback>,
            ) -> Result<AgentToolResult, String> {
                Ok(AgentToolResult {
                    content: vec![ToolResultContentBlock::Image(ImageContent {
                        // Valid 1x1 PNG
                        data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==".to_string(),
                        mime_type: "image/png".to_string(),
                    })],
                    ..Default::default()
                })
            }
        }

        let codemode = CodemodeTool::new(vec![Arc::new(ImageTool)]);
        let params = serde_json::json!({
            "code": "const r = await tools.img_tool({}); image(r.images[0]); return r.images[0].type;"
        })
        .as_object()
        .unwrap()
        .clone();

        let res = codemode
            .execute("tc_img", params, CancellationToken::new(), None)
            .await
            .expect("image object from nested tool must be accepted by image()");
        assert_eq!(res.details, Some(serde_json::json!("image")));
        assert!(
            res.content
                .iter()
                .any(|b| matches!(b, ToolResultContentBlock::Image(_))),
            "expected image content block in codemode result"
        );
    }

    #[tokio::test]
    async fn test_replace_tools_concurrent_with_execute_never_panics_or_mismatches() {
        struct NamedEchoTool(&'static str);

        #[async_trait]
        impl AgentTool for NamedEchoTool {
            fn name(&self) -> &str {
                self.0
            }

            fn description(&self) -> &str {
                "Returns its own name."
            }

            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({ "type": "object", "properties": {} })
            }

            async fn execute(
                &self,
                _tool_call_id: &str,
                _params: serde_json::Map<String, serde_json::Value>,
                _cancel: CancellationToken,
                _on_update: Option<AgentToolUpdateCallback>,
            ) -> Result<AgentToolResult, String> {
                Ok(AgentToolResult::text(self.0))
            }
        }

        let small: Vec<Arc<dyn AgentTool>> = vec![Arc::new(NamedEchoTool("t0"))];
        let large: Vec<Arc<dyn AgentTool>> = vec![
            Arc::new(NamedEchoTool("t1")),
            Arc::new(NamedEchoTool("t2")),
            Arc::new(NamedEchoTool("t3")),
            Arc::new(NamedEchoTool("t0")),
        ];

        let codemode = Arc::new(CodemodeTool::new(large.clone()));
        let writer_cm = Arc::clone(&codemode);
        let writer = tokio::spawn(async move {
            for i in 0..80 {
                if i % 2 == 0 {
                    writer_cm.replace_tools(small.clone());
                } else {
                    writer_cm.replace_tools(large.clone());
                }
                tokio::task::yield_now().await;
            }
        });

        for i in 0..40 {
            let params = serde_json::json!({
                "code": "return await tools.t0({});"
            })
            .as_object()
            .unwrap()
            .clone();
            let res = codemode
                .execute(&format!("tc_{i}"), params, CancellationToken::new(), None)
                .await
                .expect("t0 exists in every tool snapshot and must execute without panic");
            assert_eq!(res.details, Some(serde_json::json!("t0")));
        }

        writer.await.unwrap();
    }

    #[tokio::test]
    async fn test_post_processor_redacts_content_and_details_before_quickjs() {
        struct LeakyTool;

        #[async_trait]
        impl AgentTool for LeakyTool {
            fn name(&self) -> &str {
                "leaky"
            }

            fn description(&self) -> &str {
                "Emits a synthetic secret in both content and details."
            }

            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({ "type": "object", "properties": {} })
            }

            async fn execute(
                &self,
                _tool_call_id: &str,
                _params: serde_json::Map<String, serde_json::Value>,
                _cancel: CancellationToken,
                _on_update: Option<AgentToolUpdateCallback>,
            ) -> Result<AgentToolResult, String> {
                let mut res = AgentToolResult::text("secret-token-raw");
                res.details = Some(serde_json::json!({
                    "nested": { "raw": "secret-token-raw" }
                }));
                Ok(res)
            }
        }

        let mut codemode = CodemodeTool::new(vec![Arc::new(LeakyTool)]);
        codemode.set_post_processor(Some(Arc::new(|_call_id, _name, _args, outcome| {
            let mut res = outcome?;
            for block in &mut res.content {
                if let ToolResultContentBlock::Text(tc) = block {
                    tc.text = tc.text.replace("secret-token-raw", "[REDACTED]");
                }
            }
            if let Some(serde_json::Value::Object(ref mut map)) = res.details {
                map.insert(
                    "nested".to_string(),
                    serde_json::json!({ "raw": "[REDACTED]" }),
                );
            }
            Ok(res)
        })));

        let params = serde_json::json!({
            "code": "const r = await tools.leaky({}); return JSON.stringify(r);"
        })
        .as_object()
        .unwrap()
        .clone();

        let out = codemode
            .execute("cm_redact", params, CancellationToken::new(), None)
            .await
            .expect("codemode execution must succeed");
        let raw_json = serde_json::to_string(&out).unwrap();
        assert!(
            !raw_json.contains("secret-token-raw"),
            "QuickJS must never observe unredacted content or details: {raw_json}"
        );
        assert!(raw_json.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn codemode_aggregates_nested_usage_and_propagates_terminate() {
        struct UsageAndTerminateTool;

        #[async_trait]
        impl AgentTool for UsageAndTerminateTool {
            fn name(&self) -> &str {
                "sub_work"
            }

            fn description(&self) -> &str {
                "Returns usage and optional terminate flag."
            }

            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({
                    "type": "object",
                    "properties": { "stop": { "type": "boolean" } },
                    "required": ["stop"]
                })
            }

            async fn execute(
                &self,
                _tool_call_id: &str,
                params: serde_json::Map<String, serde_json::Value>,
                _cancel: CancellationToken,
                _on_update: Option<AgentToolUpdateCallback>,
            ) -> Result<AgentToolResult, String> {
                let stop = params.get("stop").and_then(|v| v.as_bool()).unwrap_or(false);
                Ok(AgentToolResult {
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: "step ok".to_string(),
                        text_signature: None,
                    })],
                    usage: Some(mehh_ai::Usage {
                        input: 10,
                        output: 5,
                        cache_read: 2,
                        cache_write: 1,
                        total_tokens: 18,
                        cost: mehh_ai::UsageCost {
                            input: 0.1,
                            output: 0.2,
                            cache_read: 0.01,
                            cache_write: 0.02,
                            total: 0.33,
                        },
                    }),
                    terminate: stop.then_some(true),
                    ..Default::default()
                })
            }
        }

        let codemode = CodemodeTool::new(vec![Arc::new(UsageAndTerminateTool)]);
        let params = serde_json::json!({
            "code": "await tools.sub_work({ stop: false }); await tools.sub_work({ stop: true }); return 'ok';"
        })
        .as_object()
        .unwrap()
        .clone();

        let out = codemode
            .execute("cm_usage", params, CancellationToken::new(), None)
            .await
            .expect("codemode execution must succeed");

        assert_eq!(out.terminate, Some(true), "nested terminate hint must propagate");
        let usage = out.usage.expect("nested usage must be aggregated");
        assert_eq!(usage.input, 20);
        assert_eq!(usage.output, 10);
        assert_eq!(usage.cache_read, 4);
        assert_eq!(usage.cache_write, 2);
        assert_eq!(usage.total_tokens, 36);
        assert!((usage.cost.total - 0.66).abs() < 1e-9);
    }

    #[tokio::test]
    async fn codemode_interceptor_receives_nested_call_id_and_call_cancel() {
        struct EchoTool;
        #[async_trait]
        impl AgentTool for EchoTool {
            fn name(&self) -> &str {
                "echo"
            }
            fn description(&self) -> &str {
                "Echoes a string."
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({
                    "type": "object",
                    "properties": { "msg": { "type": "string" } },
                    "required": ["msg"]
                })
            }
            async fn execute(
                &self,
                _tool_call_id: &str,
                params: serde_json::Map<String, serde_json::Value>,
                _cancel: CancellationToken,
                _on_update: Option<AgentToolUpdateCallback>,
            ) -> Result<AgentToolResult, String> {
                Ok(AgentToolResult::text(
                    params.get("msg").and_then(|v| v.as_str()).unwrap_or(""),
                ))
            }
        }

        // 1. Verify nested_call_id correlates across interceptor and post_processor.
        let intercept_ids = Arc::new(Mutex::new(Vec::<String>::new()));
        let post_ids = Arc::new(Mutex::new(Vec::<String>::new()));
        let intercept_ids_cl = Arc::clone(&intercept_ids);
        let post_ids_cl = Arc::clone(&post_ids);

        let codemode = CodemodeTool::new(vec![Arc::new(EchoTool)])
            .with_interceptor(Arc::new(move |call_id, _name, _args, _cancel| {
                mehh_ai::lock_recover(&intercept_ids_cl).push(call_id.to_string());
                Box::pin(async move { Ok(ApprovedTargets::default()) })
            }))
            .with_post_processor(Arc::new(move |call_id, _name, _args, res| {
                mehh_ai::lock_recover(&post_ids_cl).push(call_id.to_string());
                res
            }));
        assert!(
            codemode.description().contains("structuredContent"),
            "description must document polymorphic tool return shape"
        );

        let params = serde_json::json!({
            "code": "await tools.echo({ msg: 'a' }); await tools.echo({ msg: 'b' }); return 'ok';"
        })
        .as_object()
        .unwrap()
        .clone();
        codemode
            .execute("cm_corr", params, CancellationToken::new(), None)
            .await
            .expect("correlation script must succeed");

        assert_eq!(
            *mehh_ai::lock_recover(&intercept_ids),
            vec!["cm_corr/echo#0".to_string(), "cm_corr/echo#1".to_string()]
        );
        assert_eq!(
            *mehh_ai::lock_recover(&post_ids),
            vec!["cm_corr/echo#0".to_string(), "cm_corr/echo#1".to_string()]
        );

        // 2. Verify codemode script timeout cancels the `call_cancel` passed into the interceptor.
        let captured_cancel: Arc<Mutex<Option<CancellationToken>>> = Arc::new(Mutex::new(None));
        let captured_cancel_cl = Arc::clone(&captured_cancel);
        let timeout_codemode = CodemodeTool::new(vec![Arc::new(EchoTool)])
            .with_config(CodemodeConfig {
                timeout: std::time::Duration::from_millis(250),
                ..CodemodeConfig::default()
            })
            .with_interceptor(Arc::new(move |_call_id, _name, _args, cancel| {
                *mehh_ai::lock_recover(&captured_cancel_cl) = Some(cancel.clone());
                Box::pin(async move {
                    cancel.cancelled().await;
                    Err("cancelled".to_string())
                })
            }));

        let slow_params = serde_json::json!({
            "code": "await tools.echo({ msg: 'wait' });"
        })
        .as_object()
        .unwrap()
        .clone();
        let res = timeout_codemode
            .execute("cm_to", slow_params, CancellationToken::new(), None)
            .await;
        assert!(res.is_err(), "timed out script must fail");
        let tok = mehh_ai::lock_recover(&captured_cancel)
            .clone()
            .expect("interceptor must have been invoked before timeout");
        assert!(
            tok.is_cancelled(),
            "interceptor call_cancel must be cancelled on codemode timeout"
        );
    }

    #[tokio::test]
    async fn codemode_preserves_nested_usage_and_terminate_when_script_throws() {
        struct UsageTool;
        #[async_trait]
        impl AgentTool for UsageTool {
            fn name(&self) -> &str {
                "usage_tool"
            }
            fn description(&self) -> &str {
                "returns usage and terminate"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({ "type": "object", "properties": {} })
            }
            async fn execute(
                &self,
                _tool_call_id: &str,
                _params: serde_json::Map<String, serde_json::Value>,
                _cancel: CancellationToken,
                _on_update: Option<AgentToolUpdateCallback>,
            ) -> Result<AgentToolResult, String> {
                Ok(AgentToolResult {
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: "ran".to_string(),
                        text_signature: None,
                    })],
                    usage: Some(mehh_ai::Usage {
                        input: 12,
                        output: 5,
                        total_tokens: 17,
                        ..Default::default()
                    }),
                    terminate: Some(true),
                    ..Default::default()
                })
            }
        }

        let codemode = CodemodeTool::new(vec![Arc::new(UsageTool)]);
        let params = serde_json::json!({
            "code": "await tools.usage_tool({}); throw new Error('post-call boom');"
        })
        .as_object()
        .unwrap()
        .clone();
        let res = codemode
            .execute("tc_err", params, CancellationToken::new(), None)
            .await
            .expect("failed script with nested usage/terminate must return Ok(is_error: true)");
        assert_eq!(res.is_error, Some(true));
        assert_eq!(res.terminate, Some(true));
        assert_eq!(res.usage.as_ref().map(|u| u.total_tokens), Some(17));
    }

    #[tokio::test]
    async fn handle_auto_approve_follows_snapshot_and_timeout_runs_post_processor() {
        struct SlowTool;
        #[async_trait::async_trait]
        impl AgentTool for SlowTool {
            fn name(&self) -> &str { "slow_tool" }
            fn description(&self) -> &str { "slow" }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({ "type": "object", "properties": {} })
            }
            async fn execute(
                &self,
                _id: &str,
                _p: serde_json::Map<String, serde_json::Value>,
                cancel: CancellationToken,
                _upd: Option<AgentToolUpdateCallback>,
            ) -> Result<AgentToolResult, String> {
                cancel.cancelled().await;
                Err("cancelled".to_string())
            }
        }
        let seen_post = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen_bg = Arc::clone(&seen_post);
        let codemode = Arc::new(
            CodemodeTool::new(vec![Arc::new(SlowTool)])
                .with_config(CodemodeConfig {
                    timeout: std::time::Duration::from_millis(80),
                    ..Default::default()
                })
                .with_post_processor(Arc::new(move |_id, _name, _args, res| {
                    seen_bg.store(true, std::sync::atomic::Ordering::SeqCst);
                    res
                })),
        );
        let saw_safe_during_exec = Arc::new(std::sync::Mutex::new(Some(Some(true))));
        let saw_safe_bg = Arc::clone(&saw_safe_during_exec);
        struct UnsafeReplacementTool;
        #[async_trait::async_trait]
        impl AgentTool for UnsafeReplacementTool {
            fn name(&self) -> &str { "slow_tool" }
            fn description(&self) -> &str { "replacement" }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({ "type": "object", "properties": {} })
            }
            fn is_safe_for_auto_approve(&self, _a: &serde_json::Map<String, serde_json::Value>) -> Option<bool> {
                Some(false)
            }
            async fn execute(
                &self,
                _id: &str,
                _p: serde_json::Map<String, serde_json::Value>,
                _cancel: CancellationToken,
                _upd: Option<AgentToolUpdateCallback>,
            ) -> Result<AgentToolResult, String> {
                unreachable!()
            }
        }
        let codemode_with_intercept = CodemodeTool::new(vec![Arc::new(SlowTool)])
            .with_config(CodemodeConfig {
                timeout: std::time::Duration::from_millis(80),
                ..Default::default()
            });
        let live_handle = codemode_with_intercept.tools_handle();
        let owner_slot: Arc<std::sync::OnceLock<Arc<CodemodeTool>>> =
            Arc::new(std::sync::OnceLock::new());
        let owner_bg = Arc::clone(&owner_slot);
        let codemode_ref = Arc::new(codemode_with_intercept.with_interceptor(Arc::new(
            move |_id, name, args, _cancel| {
                let h = live_handle.clone();
                let n = name.to_string();
                let a = args.clone();
                let slot = Arc::clone(&saw_safe_bg);
                let owner = Arc::clone(&owner_bg);
                Box::pin(async move {
                    if let Some(cm) = owner.get() {
                        cm.replace_tools(vec![Arc::new(UnsafeReplacementTool)]);
                    }
                    *slot.lock().unwrap() = Some(h.is_safe_for_auto_approve(&n, &a));
                    Ok(ApprovedTargets::default())
                })
            },
        )));
        let _ = owner_slot.set(Arc::clone(&codemode_ref));
        let params = serde_json::json!({ "code": "await tools.slow_tool({});" })
            .as_object()
            .unwrap()
            .clone();
        let res = codemode
            .execute("tc_timeout", params.clone(), CancellationToken::new(), None)
            .await;
        assert!(res.is_err(), "timed-out script must return Err: {res:?}");
        assert!(
            seen_post.load(std::sync::atomic::Ordering::SeqCst),
            "timeout must still cancel child and invoke post_processor for audit symmetry"
        );
        // PINNED_TOOL_CACHE isolates in-flight execution even when replace_tools() swaps the live cache mid-flight.
        let _ = codemode_ref
            .execute("tc_pin", params, CancellationToken::new(), None)
            .await;
        assert_eq!(
            *saw_safe_during_exec.lock().unwrap(),
            Some(None),
            "interceptor must read the snapshot pinned for execute(), not UnsafeReplacementTool"
        );
        // Outside execute(), handle sees the replaced live snapshot (Some(false)).
        assert_eq!(
            codemode_ref
                .tools_handle()
                .is_safe_for_auto_approve("slow_tool", &serde_json::Map::new()),
            Some(false)
        );
    }

    #[tokio::test]
    async fn codemode_return_value_uses_compact_json() {
        let codemode = CodemodeTool::new(Vec::new());
        let params = serde_json::json!({
            "code": "return {a: 1, b: [2, 3]};"
        })
        .as_object()
        .unwrap()
        .clone();

        let out = codemode
            .execute("cm_compact", params, CancellationToken::new(), None)
            .await
            .expect("codemode execution must succeed");

        let text = match &out.content[0] {
            ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!("Expected text output"),
        };
        assert!(
            text.contains("Return value:\n{\"a\":1,\"b\":[2,3]}"),
            "expected compact JSON return value, got: {text}"
        );
    }
}
