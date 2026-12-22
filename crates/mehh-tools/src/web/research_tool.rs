//! Built-in `web_research` AgentTool backed by Mehhsearch's deterministic
//! multi-source research pipeline.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use super::output::format_fetch_content_with_options_async;
use super::types::{ProgressFn, WebProviderChoice};
use super::{LazyWebRuntime, WebRuntime, WebRuntimeHandle};

const DEFAULT_MAX_SOURCES: usize = 8;
const MIN_MAX_SOURCES: usize = 1;
const MAX_MAX_SOURCES: usize = 20;

const DEFAULT_MAX_QUERIES: usize = 5;
const MIN_MAX_QUERIES: usize = 1;
const MAX_MAX_QUERIES: usize = 8;

/// Built-in multi-source research synthesis tool with citations.
#[derive(Clone)]
pub struct WebResearchTool {
    runtime: WebRuntimeHandle,
    sandbox_config: Option<crate::SharedSandboxConfig>,
    sandbox_explicit_network_off: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl WebResearchTool {
    pub fn new(runtime: Result<Arc<WebRuntime>, String>) -> Self {
        Self::with_handle(WebRuntimeHandle::Eager(runtime))
    }

    pub fn from_runtime(runtime: Arc<WebRuntime>) -> Self {
        Self::new(Ok(runtime))
    }

    pub fn lazy(runtime: Arc<LazyWebRuntime>) -> Self {
        Self::with_handle(WebRuntimeHandle::Lazy(runtime))
    }

    pub fn with_sandbox_config(mut self, sandbox_config: crate::SharedSandboxConfig) -> Self {
        self.sandbox_config = Some(sandbox_config);
        self
    }

    pub fn with_sandbox_explicit_network_off(
        mut self,
        flag: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.sandbox_explicit_network_off = Some(flag);
        self
    }

    fn with_handle(runtime: WebRuntimeHandle) -> Self {
        Self {
            runtime,
            sandbox_config: None,
            sandbox_explicit_network_off: None,
        }
    }
}

fn parse_clamped_int(
    value: Option<&Value>,
    param_name: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, String> {
    match value {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => {
            if let Some(v) = n.as_u64() {
                Ok((v.min(max as u64) as usize).max(min))
            } else if n.as_i64().is_some() {
                Ok(min)
            } else {
                Err(format!("Invalid '{param_name}' parameter: expected integer"))
            }
        }
        Some(_) => Err(format!("Invalid '{param_name}' parameter: expected integer")),
    }
}

#[async_trait]
impl AgentTool for WebResearchTool {
    fn name(&self) -> &str {
        "web_research"
    }

    fn label(&self) -> &str {
        "Web Research"
    }

    fn description(&self) -> &str {
        "Run multi-source web research synthesis with citations. Expensive — prefer web_search for quick lookups, and use web_research when several sources must be compared or verified. Read-only."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Research question to investigate across multiple web sources"
                },
                "max_sources": {
                    "type": "integer",
                    "description": "Maximum number of source pages to gather (default 8, clamped to 1..=20)"
                },
                "max_queries": {
                    "type": "integer",
                    "description": "Maximum number of search queries to run (default 5, clamped to 1..=8)"
                }
            },
            "required": ["query"]
        })
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Parallel
    }

    fn is_read_only(&self) -> Option<bool> {
        Some(true)
    }

    fn scheduling_policy(&self, args: &Map<String, Value>) -> mehh_agent::ToolSchedulingPolicy {
        mehh_agent::ToolSchedulingPolicy {
            mode: self.execution_mode(),
            concurrency_bucket: mehh_agent::ConcurrencyBucket::Web(
                mehh_agent::normalize_web_host(args.get("url").and_then(|v| v.as_str())),
            ),
        }
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Map<String, Value>,
        cancel: CancellationToken,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if cancel.is_cancelled() {
            return Err("Web research aborted".to_string());
        }
        let runtime = self.runtime.resolve()?;
        if !runtime.config.enabled || runtime.config.provider == WebProviderChoice::Disabled {
            return Err("Web research is disabled in settings".to_string());
        }
        if let Some(ref sb) = self.sandbox_config {
            let explicit_off = self
                .sandbox_explicit_network_off
                .as_ref()
                .is_some_and(|f| f.load(std::sync::atomic::Ordering::Acquire));
            super::check_sandbox_network_for_url(sb, explicit_off, None)?;
        }

        let query = params
            .get("query")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Missing required 'query' parameter".to_string())?;
        let max_sources = parse_clamped_int(
            params.get("max_sources"),
            "max_sources",
            DEFAULT_MAX_SOURCES,
            MIN_MAX_SOURCES,
            MAX_MAX_SOURCES,
        )?;
        let max_queries = parse_clamped_int(
            params.get("max_queries"),
            "max_queries",
            DEFAULT_MAX_QUERIES,
            MIN_MAX_QUERIES,
            MAX_MAX_QUERIES,
        )?;

        let progress_cb: Option<Box<ProgressFn>> = on_update.map(|cb| {
            let f: Box<ProgressFn> = Box::new(move |msg: &str| {
                cb(AgentToolResult::text(msg.to_string()));
            });
            f
        });
        let noop_progress = |_: &str| {};
        let progress_ref: &ProgressFn = progress_cb.as_deref().unwrap_or(&noop_progress);

        let timeout = Duration::from_secs(runtime.config.effective_timeout_seconds());
        let outcome = runtime
            .research_backend
            .research(query, max_sources, max_queries, timeout, &cancel, progress_ref)
            .await
            .map_err(|e| format!("Unable to research '{query}': {e}"))?;

        let raw_bytes = outcome.markdown.len();
        let formatted = format_fetch_content_with_options_async(
            outcome.markdown,
            "md".to_string(),
            None,
            None,
            None,
            false,
            None,
            None,
        )
        .await?;
        let sent_bytes = formatted.text.len();

        Ok(AgentToolResult {
            content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
                text: formatted.text,
                text_signature: None,
            })],
            details: Some(json!({
                "provider": "mehhsearch",
                "sourceCount": outcome.source_count,
                "truncated": formatted.truncated,
                "spilledPath": formatted.spilled_path.map(|p| p.to_string_lossy().replace('\\', "/")),
                "contextSavings": {
                    "rawBytes": raw_bytes,
                    "sentBytes": sent_bytes,
                },
            })),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::backend::{ResearchBackend, ResearchOutcome};
    use crate::web::WebConfig;
    use mehh_ai::ToolResultContentBlock;
    use std::sync::Mutex;

    struct FakeResearchBackend {
        result: Result<ResearchOutcome, String>,
        seen: Arc<Mutex<Vec<(usize, usize)>>>,
    }

    #[async_trait]
    impl ResearchBackend for FakeResearchBackend {
        async fn research(
            &self,
            _query: &str,
            max_sources: usize,
            max_queries: usize,
            _timeout: Duration,
            _cancel: &CancellationToken,
            progress: &ProgressFn,
        ) -> Result<ResearchOutcome, String> {
            self.seen.lock().unwrap().push((max_sources, max_queries));
            progress("Research plan: Running");
            self.result.clone()
        }
    }

    #[tokio::test]
    async fn research_tool_contract_details_schema_and_clamps() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let report = "# Research: tokio\n\n## Findings\n\n- [1] Tokio (https://tokio.rs): Async runtime quote\n".to_string();
        let raw_len = report.len();
        let backend = Arc::new(FakeResearchBackend {
            result: Ok(ResearchOutcome {
                markdown: report,
                source_count: 1,
            }),
            seen: seen.clone(),
        });
        let tool = WebResearchTool::from_runtime(Arc::new(WebRuntime::for_tests_with_research(
            WebConfig::default(),
            backend,
        )));

        assert_eq!(tool.name(), "web_research");
        assert_eq!(tool.is_read_only(), Some(true));
        assert!(!tool.is_speculatable());

        let schema = tool.parameters();
        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("query"));
        assert!(props.contains_key("max_sources"));
        assert!(props.contains_key("max_queries"));
        for forbidden in ["renderer", "command", "page_renderer_command", "settings"] {
            assert!(!props.contains_key(forbidden), "schema must not expose {forbidden}");
        }
        for key in ["max_sources", "max_queries"] {
            assert!(props[key].get("minimum").is_none());
            assert!(props[key].get("maximum").is_none());
        }

        let updates = Arc::new(Mutex::new(Vec::<String>::new()));
        let upd_clone = updates.clone();
        let cb: AgentToolUpdateCallback = Arc::new(move |res| {
            if let Some(ToolResultContentBlock::Text(t)) = res.content.first() {
                upd_clone.lock().unwrap().push(t.text.clone());
            }
        });

        // Missing -> defaults (8, 5).
        let mut p = Map::new();
        p.insert("query".into(), json!("tokio"));
        let res = tool
            .execute("wr_1", p, CancellationToken::new(), Some(cb))
            .await
            .unwrap();
        let text = match &res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("https://tokio.rs"), "{text}");
        assert!(text.contains("Async runtime quote"), "{text}");
        let details = res.details.as_ref().unwrap();
        assert_eq!(details["provider"], "mehhsearch");
        assert_eq!(details["sourceCount"], 1);
        assert_eq!(details["truncated"], false);
        assert!(details["spilledPath"].is_null());
        assert_eq!(details["contextSavings"]["rawBytes"], raw_len);
        assert_eq!(details["contextSavings"]["sentBytes"], text.len());
        assert_eq!(*updates.lock().unwrap(), vec!["Research plan: Running".to_string()]);

        // Explicit clamp pins: 0 -> 1, 999 -> (20, 8), null -> (8, 5).
        for (ms, mq, expected) in [
            (json!(0), json!(0), (1, 1)),
            (json!(999), json!(999), (20, 8)),
            (json!(null), json!(null), (8, 5)),
        ] {
            let mut p = Map::new();
            p.insert("query".into(), json!("tokio"));
            p.insert("max_sources".into(), ms);
            p.insert("max_queries".into(), mq);
            tool.execute("wr_clamp", p, CancellationToken::new(), None)
                .await
                .unwrap();
            assert_eq!(seen.lock().unwrap().last().copied(), Some(expected));
        }

        // Strict integer validation: floats and strings error.
        for bad in [json!(2.5), json!("3")] {
            let mut p = Map::new();
            p.insert("query".into(), json!("tokio"));
            p.insert("max_sources".into(), bad.clone());
            assert!(tool
                .execute("wr_bad", p, CancellationToken::new(), None)
                .await
                .is_err());

            let mut p2 = Map::new();
            p2.insert("query".into(), json!("tokio"));
            p2.insert("max_queries".into(), bad);
            assert!(tool
                .execute("wr_bad2", p2, CancellationToken::new(), None)
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn research_tool_disabled_and_explicit_network_off_block() {
        let disabled = WebResearchTool::from_runtime(Arc::new(WebRuntime::for_tests(WebConfig {
            enabled: false,
            ..Default::default()
        })));
        let mut p = Map::new();
        p.insert("query".into(), json!("x"));
        assert!(disabled
            .execute("wr_dis", p.clone(), CancellationToken::new(), None)
            .await
            .is_err());

        let sb = Arc::new(std::sync::RwLock::new(mehh_sandbox::SandboxConfig {
            policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
            network: mehh_sandbox::NetworkMode::Off,
            ..Default::default()
        }));
        let explicit_off = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let tool = WebResearchTool::from_runtime(Arc::new(WebRuntime::for_tests(WebConfig::default())))
            .with_sandbox_config(sb)
            .with_sandbox_explicit_network_off(explicit_off);
        let err = tool
            .execute("wr_off", p, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(!err.is_empty());
    }
}
