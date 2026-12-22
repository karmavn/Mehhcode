//! Built-in `web_search` AgentTool backed by the embedded Mehhsearch engine.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use super::output::format_search_outcome;
use super::types::{ProgressFn, WebProviderChoice};
use super::{LazyWebRuntime, WebRuntime, WebRuntimeHandle};

const DEFAULT_SEARCH_MAX_RESULTS: usize = 10;
const MIN_SEARCH_MAX_RESULTS: usize = 1;
const MAX_SEARCH_MAX_RESULTS: usize = 25;

/// Built-in web search tool backed by the embedded Mehhsearch engine.
#[derive(Clone)]
pub struct WebSearchTool {
    runtime: WebRuntimeHandle,
    description: String,
    sandbox_config: Option<crate::SharedSandboxConfig>,
    sandbox_explicit_network_off: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl WebSearchTool {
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
        let year = current_utc_year();
        let description = format!(
            "Search the live web for real-time information (weather, news, latest releases), documentation, and external projects/repositories beyond your knowledge cutoff. Use this whenever a question requires live or external information rather than local workspace files or MCP resources, use web_fetch to read promising URLs in depth instead of repeating broad searches, and prefer web_research when several sources must be compared or verified with citations. Returns concise markdown search results.\n\nThe current year is {year}. Include {year} when querying recent releases or current events."
        );
        Self {
            runtime,
            description,
            sandbox_config: None,
            sandbox_explicit_network_off: None,
        }
    }
}

fn current_utc_year() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    // Howard Hinnant's civil_from_days: extracts Gregorian year from Unix day offset.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    y + i64::from(m <= 2)
}

#[async_trait]
impl AgentTool for WebSearchTool {
    fn name(&self) -> &str {
        "web_search"
    }

    fn label(&self) -> &str {
        "Web Search"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Web search query"
                },
                "max_results": {
                    "type": "integer",
                    "description": "Maximum number of results to return (default 10, clamped to 1..=25)"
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
            return Err("Web search aborted".to_string());
        }
        let runtime = self.runtime.resolve()?;
        if !runtime.config.enabled || runtime.config.provider == WebProviderChoice::Disabled {
            return Err("Web search is disabled in settings".to_string());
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

        let max_results = parse_max_results(params.get("max_results"))?;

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
            .search_backend
            .search(query, max_results, timeout, &cancel, progress_ref)
            .await
            .map_err(|e| format!("Unable to search the web for '{query}': {e}"))?;

        let result_count = outcome.hits.len();
        let unresponsive_count = outcome.unresponsive.len();
        let formatted = format_search_outcome(
            &outcome.hits,
            &outcome.answers,
            &outcome.corrections,
            &outcome.unresponsive,
        );
        Ok(AgentToolResult {
            content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
                text: formatted.text,
                text_signature: None,
            })],
            details: Some(json!({
                "provider": "mehhsearch",
                "resultCount": result_count,
                "cached": outcome.cached,
                "unresponsiveCount": unresponsive_count,
            })),
            ..Default::default()
        })
    }
}

fn parse_max_results(value: Option<&Value>) -> Result<usize, String> {
    match value {
        None | Some(Value::Null) => Ok(DEFAULT_SEARCH_MAX_RESULTS),
        Some(Value::Number(n)) => {
            if let Some(v) = n.as_u64() {
                Ok((v.min(MAX_SEARCH_MAX_RESULTS as u64) as usize).max(MIN_SEARCH_MAX_RESULTS))
            } else if n.as_i64().is_some() {
                Ok(MIN_SEARCH_MAX_RESULTS)
            } else {
                Err("Invalid 'max_results' parameter: expected integer".to_string())
            }
        }
        Some(_) => Err("Invalid 'max_results' parameter: expected integer".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::backend::{BackendOutcome, SearchBackend};
    use crate::web::types::SearchHit;
    use crate::web::WebConfig;
    use mehh_ai::ToolResultContentBlock;
    use std::sync::Mutex;

    struct FakeSearchBackend {
        result: Result<BackendOutcome, String>,
        last_max_results: Arc<Mutex<Option<usize>>>,
        progress_messages: Vec<&'static str>,
    }

    impl FakeSearchBackend {
        fn ok(outcome: BackendOutcome, progress_messages: Vec<&'static str>) -> Self {
            Self {
                result: Ok(outcome),
                last_max_results: Arc::new(Mutex::new(None)),
                progress_messages,
            }
        }

        fn err(msg: impl Into<String>) -> Self {
            Self {
                result: Err(msg.into()),
                last_max_results: Arc::new(Mutex::new(None)),
                progress_messages: vec![],
            }
        }
    }

    #[async_trait]
    impl SearchBackend for FakeSearchBackend {
        async fn search(
            &self,
            _query: &str,
            max_results: usize,
            _timeout: Duration,
            _cancel: &CancellationToken,
            progress: &ProgressFn,
        ) -> Result<BackendOutcome, String> {
            *self.last_max_results.lock().unwrap() = Some(max_results);
            for msg in &self.progress_messages {
                progress(msg);
            }
            self.result.clone()
        }
    }

    #[tokio::test]
    async fn test_web_search_tool_contract_and_progress() {
        let outcome = BackendOutcome {
            hits: vec![SearchHit {
                url: "https://tokio.rs".into(),
                title: Some("Tokio Docs".into()),
                published: None,
                content: Some("Async runtime".into()),
            }],
            unresponsive: vec![],
            answers: vec![],
            corrections: vec![],
            cached: false,
        };
        let backend = Arc::new(FakeSearchBackend::ok(
            outcome,
            vec!["Searching via Mehhsearch…", "Found 1 result(s) via Mehhsearch"],
        ));
        let seen_max = backend.last_max_results.clone();
        let tool = WebSearchTool::from_runtime(Arc::new(WebRuntime::for_tests_with_backend(
            WebConfig::default(),
            backend,
        )));

        assert_eq!(tool.name(), "web_search");
        assert_eq!(tool.is_read_only(), Some(true));
        assert!(tool.description().contains(&current_utc_year().to_string()));
        let schema = tool.parameters();
        assert!(schema["properties"]["max_results"].is_object());
        assert!(schema["properties"]["max_results"].get("minimum").is_none());
        assert!(schema["properties"]["max_results"].get("maximum").is_none());

        let updates = Arc::new(Mutex::new(Vec::<String>::new()));
        let upd_clone = updates.clone();
        let cb: AgentToolUpdateCallback = Arc::new(move |res| {
            if let Some(ToolResultContentBlock::Text(t)) = res.content.first() {
                upd_clone.lock().unwrap().push(t.text.clone());
            }
        });

        let mut params = Map::new();
        params.insert("query".into(), json!("tokio rust"));
        let res = tool
            .execute("tc_ws", params, CancellationToken::new(), Some(cb))
            .await
            .unwrap();

        assert_eq!(*seen_max.lock().unwrap(), Some(10));
        let text = match &res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("[Tokio Docs](https://tokio.rs)"));
        assert!(!text.contains("Some sources unavailable"));
        assert_eq!(res.details.as_ref().unwrap()["provider"], "mehhsearch");
        assert_eq!(res.details.as_ref().unwrap()["resultCount"], 1);
        assert_eq!(res.details.as_ref().unwrap()["cached"], false);
        assert_eq!(res.details.as_ref().unwrap()["unresponsiveCount"], 0);
        assert_eq!(
            *updates.lock().unwrap(),
            vec![
                "Searching via Mehhsearch…".to_string(),
                "Found 1 result(s) via Mehhsearch".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn web_search_renders_answers_corrections_and_capped_degraded_note() {
        let outcome = BackendOutcome {
            hits: vec![SearchHit {
                url: "https://example.com/a".into(),
                title: Some("Example".into()),
                published: None,
                content: Some("Body".into()),
            }],
            answers: vec!["42".into()],
            corrections: vec!["rust ownership".into()],
            unresponsive: vec![
                "e1".into(),
                "e2".into(),
                "e3".into(),
                "e4".into(),
                "e5".into(),
                "e6".into(),
                "e7".into(),
            ],
            cached: true,
        };
        let tool = WebSearchTool::from_runtime(Arc::new(WebRuntime::for_tests_with_backend(
            WebConfig::default(),
            Arc::new(FakeSearchBackend::ok(outcome, vec![])),
        )));
        let mut params = Map::new();
        params.insert("query".into(), json!("rust owneship"));
        let res = tool
            .execute("tc_partial", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let text = match &res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!("expected text"),
        };
        assert!(text.starts_with("## Answer\n\n42"), "{text}");
        assert!(text.contains("Correction: rust ownership"), "{text}");
        assert!(text.contains("[Example](https://example.com/a)"), "{text}");
        assert!(
            text.contains("Some sources unavailable: e1, e2, e3, e4, e5 (+2 more)"),
            "{text}"
        );
        assert!(!text.contains("e6"), "{text}");
        assert_eq!(res.details.as_ref().unwrap()["provider"], "mehhsearch");
        assert_eq!(res.details.as_ref().unwrap()["resultCount"], 1);
        assert_eq!(res.details.as_ref().unwrap()["cached"], true);
        assert_eq!(res.details.as_ref().unwrap()["unresponsiveCount"], 7);
    }

    #[tokio::test]
    async fn web_search_propagates_backend_error_and_clamps_max_results() {
        let err_tool = WebSearchTool::from_runtime(Arc::new(WebRuntime::for_tests_with_backend(
            WebConfig::default(),
            Arc::new(FakeSearchBackend::err("all engines failed")),
        )));
        let mut params = Map::new();
        params.insert("query".into(), json!("boom"));
        let err = err_tool
            .execute("tc_err", params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("all engines failed"), "{err}");

        assert_eq!(parse_max_results(None).unwrap(), 10);
        assert_eq!(parse_max_results(Some(&json!(null))).unwrap(), 10);
        assert_eq!(parse_max_results(Some(&json!(0))).unwrap(), 1);
        assert_eq!(parse_max_results(Some(&json!(-5))).unwrap(), 1);
        assert_eq!(parse_max_results(Some(&json!(999))).unwrap(), 25);
        assert_eq!(parse_max_results(Some(&json!(7))).unwrap(), 7);
        assert!(parse_max_results(Some(&json!(2.5))).is_err());
        assert!(parse_max_results(Some(&json!("3"))).is_err());
    }

    #[tokio::test]
    async fn test_web_search_disabled_returns_error() {
        let cfg = WebConfig {
            enabled: false,
            ..Default::default()
        };
        let tool = WebSearchTool::from_runtime(Arc::new(WebRuntime::for_tests(cfg)));
        let mut params = Map::new();
        params.insert("query".into(), json!("anything"));
        assert!(tool
            .execute("tc_dis", params, CancellationToken::new(), None)
            .await
            .is_err());

        let cfg2 = WebConfig {
            provider: WebProviderChoice::Disabled,
            ..Default::default()
        };
        let tool2 = WebSearchTool::from_runtime(Arc::new(WebRuntime::for_tests(cfg2)));
        let mut params2 = Map::new();
        params2.insert("query".into(), json!("anything"));
        assert!(tool2
            .execute("tc_dis2", params2, CancellationToken::new(), None)
            .await
            .is_err());
    }
}
