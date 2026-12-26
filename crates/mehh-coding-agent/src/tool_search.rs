//! Deferred tool discovery and runtime activation into the agent loop's dynamic tools.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback};

pub(crate) type DeferredTargetsCache = Arc<
    std::sync::Mutex<std::collections::HashMap<String, (String, Map<String, Value>)>>,
>;

pub(crate) fn tokenize_terms(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for chunk in text.split(|c: char| !c.is_alphanumeric()) {
        if chunk.is_empty() {
            continue;
        }
        let chars: Vec<char> = chunk.chars().collect();
        let mut sub_tokens = Vec::new();
        let mut curr = String::new();
        for i in 0..chars.len() {
            let ch = chars[i];
            if i > 0 && ch.is_uppercase() {
                let prev_is_upper = chars[i - 1].is_uppercase();
                let next_is_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
                if (!prev_is_upper || next_is_lower) && !curr.is_empty() {
                    sub_tokens.push(std::mem::take(&mut curr));
                }
            }
            for lc in ch.to_lowercase() {
                curr.push(lc);
            }
        }
        if !curr.is_empty() {
            sub_tokens.push(curr);
        }
        let emit_whole = sub_tokens.len() > 1;
        tokens.extend(sub_tokens);
        if emit_whole {
            tokens.push(chunk.to_lowercase());
        }
    }
    tokens
}

fn extract_schema_terms(val: &Value, out: &mut Vec<String>) {
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                out.push(k.clone());
                if k == "description" {
                    if let Some(desc_str) = v.as_str() {
                        out.push(desc_str.to_string());
                    }
                } else {
                    extract_schema_terms(v, out);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                extract_schema_terms(item, out);
            }
        }
        _ => {}
    }
}

pub(crate) const BM25_K1: f64 = 1.2;
pub(crate) const BM25_B: f64 = 0.75;

/// Shared Okapi BM25 scorer used by both deferred tool search and session/spill search.
#[derive(Debug, Clone)]
pub(crate) struct Bm25Index {
    docs: Vec<(std::collections::HashMap<String, f64>, f64)>,
    avgdl: f64,
    df_map: std::collections::HashMap<String, f64>,
}

impl Bm25Index {
    pub(crate) fn from_weighted_docs(
        docs: Vec<(std::collections::HashMap<String, f64>, f64)>,
    ) -> Self {
        let num_docs = docs.len() as f64;
        let mut df_map = std::collections::HashMap::new();
        let mut total_len = 0.0;

        for (tf_map, doc_len) in &docs {
            for term in tf_map.keys() {
                *df_map.entry(term.clone()).or_insert(0.0) += 1.0;
            }
            total_len += *doc_len;
        }

        let avgdl = if num_docs > 0.0 && total_len > 0.0 {
            total_len / num_docs
        } else {
            1.0
        };

        Self {
            docs,
            avgdl,
            df_map,
        }
    }

    pub(crate) fn from_texts<S: AsRef<str>>(texts: &[S]) -> Self {
        let mut docs = Vec::with_capacity(texts.len());
        for text in texts {
            let mut tf_map = std::collections::HashMap::new();
            let mut doc_len = 0.0;
            for tok in tokenize_terms(text.as_ref()) {
                *tf_map.entry(tok).or_insert(0.0) += 1.0;
                doc_len += 1.0;
            }
            docs.push((tf_map, doc_len));
        }
        Self::from_weighted_docs(docs)
    }

    pub(crate) fn score_query_tokens(&self, query_tokens: &[String]) -> Vec<f64> {
        if self.docs.is_empty() || query_tokens.is_empty() {
            return vec![0.0; self.docs.len()];
        }

        let num_docs = self.docs.len() as f64;
        let avgdl = self.avgdl.max(f64::EPSILON);
        let idfs: Vec<(&String, f64)> = query_tokens
            .iter()
            .filter_map(|q_term| {
                let df = self.df_map.get(q_term).copied().unwrap_or(0.0);
                if df > 0.0 {
                    let idf = ((num_docs - df + 0.5) / (df + 0.5) + 1.0).ln();
                    Some((q_term, idf))
                } else {
                    None
                }
            })
            .collect();

        self.docs
            .iter()
            .map(|(tf_map, doc_len)| {
                let mut score = 0.0f64;
                for &(q_term, idf) in &idfs {
                    if let Some(&tf) = tf_map.get(q_term) {
                        let numerator = tf * (BM25_K1 + 1.0);
                        let denominator =
                            tf + BM25_K1 * (1.0 - BM25_B + BM25_B * (*doc_len / avgdl));
                        score += idf * (numerator / denominator);
                    }
                }
                score
            })
            .collect()
    }

    pub(crate) fn search(&self, query: &str, max_results: usize) -> Vec<(usize, f64)> {
        let query_tokens = tokenize_terms(query);
        let scores = self.score_query_tokens(&query_tokens);
        let mut ranked: Vec<(usize, f64)> = scores
            .into_iter()
            .enumerate()
            .filter(|(_, s)| *s > 0.001)
            .collect();
        ranked.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        ranked.truncate(max_results);
        ranked
    }
}

struct IndexedDoc {
    tool: Arc<dyn AgentTool>,
    name_lower: String,
}

struct DeferredIndex {
    docs: Vec<IndexedDoc>,
    bm25: Bm25Index,
}

impl DeferredIndex {
    fn build(deferred: &[Arc<dyn AgentTool>]) -> Self {
        let mut docs = Vec::with_capacity(deferred.len());
        let mut weighted_docs = Vec::with_capacity(deferred.len());

        for tool in deferred {
            let mut tf_map = std::collections::HashMap::new();
            let mut doc_len = 0.0;

            for tok in tokenize_terms(tool.name()) {
                *tf_map.entry(tok).or_insert(0.0) += 3.0;
                doc_len += 3.0;
            }
            for tok in tokenize_terms(tool.description()) {
                *tf_map.entry(tok).or_insert(0.0) += 1.0;
                doc_len += 1.0;
            }
            let mut schema_raw = Vec::new();
            extract_schema_terms(&tool.parameters(), &mut schema_raw);
            for s in schema_raw {
                for tok in tokenize_terms(&s) {
                    *tf_map.entry(tok).or_insert(0.0) += 1.0;
                    doc_len += 1.0;
                }
            }

            weighted_docs.push((tf_map, doc_len));
            docs.push(IndexedDoc {
                tool: Arc::clone(tool),
                name_lower: tool.name().to_ascii_lowercase(),
            });
        }

        Self {
            docs,
            bm25: Bm25Index::from_weighted_docs(weighted_docs),
        }
    }
}

/// Catalog of deferred tools that can be searched and dynamically activated mid-session.
pub struct DeferredToolCatalog {
    deferred: Arc<RwLock<Vec<Arc<dyn AgentTool>>>>,
    active_tools: Arc<RwLock<Vec<Arc<dyn AgentTool>>>>,
    index: Arc<RwLock<DeferredIndex>>,
}

impl DeferredToolCatalog {
    /// Creates a catalog wrapping `deferred` tools alongside an empty dynamic tool slot.
    pub fn new(deferred: Vec<Arc<dyn AgentTool>>) -> Self {
        let index = DeferredIndex::build(&deferred);
        Self {
            deferred: Arc::new(RwLock::new(deferred)),
            active_tools: Arc::new(RwLock::new(Vec::new())),
            index: Arc::new(RwLock::new(index)),
        }
    }

    /// Replaces the registered deferred tools in the catalog and reconciles `active_tools`
    /// so removed tools are deactivated and updated tools point to the new instances.
    pub fn replace_deferred(&self, deferred: Vec<Arc<dyn AgentTool>>) {
        let new_index = DeferredIndex::build(&deferred);
        let mut deferred_guard = mehh_ai::write_recover(&self.deferred);
        let mut active_guard = mehh_ai::write_recover(&self.active_tools);
        let mut index_guard = mehh_ai::write_recover(&self.index);

        let mut reconciled = Vec::with_capacity(active_guard.len());
        for active in active_guard.iter() {
            if let Some(updated) = deferred.iter().find(|t| t.name() == active.name()) {
                if !reconciled
                    .iter()
                    .any(|existing: &Arc<dyn AgentTool>| existing.name() == updated.name())
                {
                    reconciled.push(Arc::clone(updated));
                }
            }
        }
        *active_guard = reconciled;
        *deferred_guard = deferred;
        *index_guard = new_index;
    }

    /// Replaces a single registered deferred tool by name (if present) across
    /// `deferred`, `active_tools`, and `index`. Returns true if replaced.
    pub fn replace_tool(&self, updated: Arc<dyn AgentTool>) -> bool {
        let name = updated.name().to_string();
        let mut deferred_guard = mehh_ai::write_recover(&self.deferred);
        let Some(slot) = deferred_guard.iter_mut().find(|t| t.name() == name) else {
            return false;
        };
        *slot = Arc::clone(&updated);
        let new_index = DeferredIndex::build(&deferred_guard);
        let mut active_guard = mehh_ai::write_recover(&self.active_tools);
        for active in active_guard.iter_mut() {
            if active.name() == name {
                *active = Arc::clone(&updated);
            }
        }
        *mehh_ai::write_recover(&self.index) = new_index;
        true
    }

    /// Returns the shared handle wired into `AgentLoopConfig.dynamic_tools`.
    pub fn dynamic_tools_handle(&self) -> Arc<RwLock<Vec<Arc<dyn AgentTool>>>> {
        Arc::clone(&self.active_tools)
    }

    /// Returns the number of deferred tools registered in the catalog.
    pub fn len(&self) -> usize {
        mehh_ai::read_recover(&self.deferred).len()
    }

    /// Returns true if no deferred tools are registered.
    pub fn is_empty(&self) -> bool {
        mehh_ai::read_recover(&self.deferred).is_empty()
    }

    /// Helper to register a test tool into the deferred catalog.
    pub fn register_test_tool(
        &mut self,
        name: &'static str,
        desc: &'static str,
        parameters: Value,
    ) {
        struct TestDeferredTool {
            name: &'static str,
            desc: &'static str,
            params: Value,
        }
        #[async_trait]
        impl AgentTool for TestDeferredTool {
            fn name(&self) -> &str {
                self.name
            }
            fn description(&self) -> &str {
                self.desc
            }
            fn parameters(&self) -> Value {
                self.params.clone()
            }
            fn is_read_only(&self) -> Option<bool> {
                None
            }
            async fn execute(
                &self,
                _id: &str,
                _params: Map<String, Value>,
                _cancel: CancellationToken,
                _on_update: Option<AgentToolUpdateCallback>,
            ) -> Result<AgentToolResult, String> {
                Ok(AgentToolResult::text("ok"))
            }
        }

        let mut guard = mehh_ai::write_recover(&self.deferred);
        guard.push(Arc::new(TestDeferredTool {
            name,
            desc,
            params: parameters,
        }));
        let rebuilt = DeferredIndex::build(&guard);
        *mehh_ai::write_recover(&self.index) = rebuilt;
    }

    /// Searches deferred tools using Okapi BM25 (k1=1.2, b=0.75) across names, descriptions,
    /// and JSON schema parameters, with exact name and substring boosts.
    pub fn search(&self, query: &str, max_results: usize) -> Vec<Arc<dyn AgentTool>> {
        let max_results = max_results.clamp(1, 25);
        let q = query.trim();
        let query_norm = q.to_ascii_lowercase();
        let query_tokens = tokenize_terms(q);

        let index_guard = mehh_ai::read_recover(&self.index);
        if index_guard.docs.is_empty() {
            return Vec::new();
        }
        if query_tokens.is_empty() {
            return index_guard
                .docs
                .iter()
                .take(max_results)
                .map(|d| Arc::clone(&d.tool))
                .collect();
        }

        let bm25_scores = index_guard.bm25.score_query_tokens(&query_tokens);
        let mut scored: Vec<(f64, &Arc<dyn AgentTool>)> = Vec::with_capacity(index_guard.docs.len());

        for (doc, mut score) in index_guard.docs.iter().zip(bm25_scores) {
            if doc.name_lower == query_norm {
                score += 50.0;
            } else if doc.name_lower.contains(&query_norm) {
                score += 15.0;
            }

            if score > 0.001 {
                scored.push((score, &doc.tool));
            }
        }

        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.name().cmp(b.1.name()))
        });

        scored
            .into_iter()
            .take(max_results)
            .map(|(_, tool)| Arc::clone(tool))
            .collect()
    }

    /// Activates the given tools inside `active_tools` without creating duplicates.
    /// Returns the names of tools newly added on this call.
    pub fn activate(&self, tools: &[Arc<dyn AgentTool>]) -> Vec<String> {
        let mut guard = mehh_ai::write_recover(&self.active_tools);
        let mut added = Vec::new();
        for tool in tools {
            let name = tool.name();
            if !guard.iter().any(|existing| existing.name() == name) {
                guard.push(Arc::clone(tool));
                added.push(name.to_string());
            }
        }
        added
    }

    /// Looks up deferred tools matching explicit names without activating them.
    pub fn lookup_by_names(&self, names: &[String]) -> (Vec<Arc<dyn AgentTool>>, Vec<String>) {
        let mut found = Vec::new();
        let mut missing = Vec::new();
        let deferred_guard = mehh_ai::read_recover(&self.deferred);
        for name in names {
            if let Some(tool) = deferred_guard
                .iter()
                .find(|t| t.name().eq_ignore_ascii_case(name))
            {
                found.push(Arc::clone(tool));
            } else {
                missing.push(name.clone());
            }
        }
        (found, missing)
    }

    /// Activates deferred tools matching explicit names. Returns `(activated, not_found)`.
    pub fn activate_by_names(&self, names: &[String]) -> (Vec<String>, Vec<String>) {
        let (found, missing) = self.lookup_by_names(names);
        let activated = self.activate(&found);
        (activated, missing)
    }
}

/// Built-in `tool_search` tool for discovering and enabling deferred tools at runtime.
pub struct ToolSearchTool {
    catalog: Arc<DeferredToolCatalog>,
    cache_invariant: bool,
}

impl ToolSearchTool {
    pub fn new(catalog: Arc<DeferredToolCatalog>) -> Self {
        Self {
            catalog,
            cache_invariant: false,
        }
    }

    pub fn new_cache_invariant(catalog: Arc<DeferredToolCatalog>) -> Self {
        Self {
            catalog,
            cache_invariant: true,
        }
    }
}

/// Unwrapped target tool and validated arguments for a `call_deferred_tool` invocation.
pub struct UnwrappedDeferredCall {
    pub tool: Arc<dyn AgentTool>,
    pub name: String,
    pub args: Map<String, Value>,
}

/// Resolves and validates a `call_deferred_tool` call against `catalog`, stripping any
/// model-supplied `__mehh_inspected_target*` spoofing fields before schema validation.
pub fn unwrap_deferred_call_target(
    catalog: &DeferredToolCatalog,
    outer_args: &Map<String, Value>,
) -> Result<UnwrappedDeferredCall, String> {
    let target_name = outer_args
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing or invalid 'name' for call_deferred_tool".to_string())?;

    let mut inner_args = match outer_args.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            return Err("Invalid 'arguments' for call_deferred_tool: expected JSON object".to_string())
        }
    };
    mehh_agent::types::strip_inspected_target_args(&mut inner_args);

    let (found, _) = catalog.lookup_by_names(&[target_name.to_string()]);
    let tool = found
        .into_iter()
        .next()
        .ok_or_else(|| format!("Deferred tool '{target_name}' not found"))?;

    let def = mehh_ai::ToolDefinition {
        name: tool.name().to_string(),
        description: tool.description().to_string(),
        parameters: tool.parameters(),
         input_examples: Vec::new(),
    };
    let synthetic_call = mehh_ai::ToolCall {
        id: String::new(),
        name: tool.name().to_string(),
        arguments: inner_args,
        arguments_error: None,
        thought_signature: None,
    };
    let mut validated_args = mehh_ai::validation::validate_tool_arguments(&def, &synthetic_call)
        .map_err(|e| format!("Invalid arguments for deferred tool '{}': {e}", tool.name()))?;
    mehh_agent::types::strip_inspected_target_args(&mut validated_args);

    Ok(UnwrappedDeferredCall {
        name: tool.name().to_string(),
        tool,
        args: validated_args,
    })
}

/// Cache-invariant dispatcher for deferred MCP/extension tools found via `tool_search`.
pub struct DeferredCallTool {
    catalog: Arc<DeferredToolCatalog>,
}

impl DeferredCallTool {
    pub fn new(catalog: Arc<DeferredToolCatalog>) -> Self {
        Self { catalog }
    }
}

#[async_trait]
impl AgentTool for DeferredCallTool {
    fn name(&self) -> &str {
        "call_deferred_tool"
    }

    fn description(&self) -> &str {
        "Invoke a deferred MCP or extension tool discovered via tool_search without mutating active tool schemas."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Exact name of the deferred tool returned by tool_search."
                },
                "arguments": {
                    "type": "object",
                    "description": "JSON object of arguments matching the target tool's parameters schema."
                }
            },
            "required": ["name"]
        })
    }

    fn execution_mode(&self) -> mehh_agent::ToolExecutionMode {
        mehh_agent::ToolExecutionMode::Sequential
    }

    fn is_read_only(&self) -> Option<bool> {
        None
    }

    fn scheduling_policy(&self, args: &Map<String, Value>) -> mehh_agent::ToolSchedulingPolicy {
        match unwrap_deferred_call_target(&self.catalog, args) {
            Ok(unwrapped) => {
                let target_policy = unwrapped.tool.scheduling_policy(&unwrapped.args);
                if target_policy.mode == mehh_agent::ToolExecutionMode::Parallel
                    && unwrapped.tool.is_read_only() == Some(true)
                {
                    target_policy
                } else {
                    mehh_agent::ToolSchedulingPolicy {
                        mode: mehh_agent::ToolExecutionMode::Sequential,
                        concurrency_bucket: target_policy.concurrency_bucket,
                    }
                }
            }
            Err(_) => mehh_agent::ToolSchedulingPolicy {
                mode: mehh_agent::ToolExecutionMode::Sequential,
                concurrency_bucket: mehh_agent::ConcurrencyBucket::Other,
            },
        }
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        params: Map<String, Value>,
        cancel: CancellationToken,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        let outer_target = params.get(mehh_agent::types::INSPECTED_TARGET_ARG).cloned();
        let outer_targets = params.get(mehh_agent::types::INSPECTED_TARGETS_ARG).cloned();

        let mut unwrapped = unwrap_deferred_call_target(&self.catalog, &params)?;
        // Defense in depth: strip any inner spoofed target markers again, then forward only
        // outer inspector-bound target metadata.
        mehh_agent::types::strip_inspected_target_args(&mut unwrapped.args);
        if let Some(val) = outer_target {
            unwrapped
                .args
                .insert(mehh_agent::types::INSPECTED_TARGET_ARG.to_string(), val);
        }
        if let Some(val) = outer_targets {
            unwrapped
                .args
                .insert(mehh_agent::types::INSPECTED_TARGETS_ARG.to_string(), val);
        }

        unwrapped
            .tool
            .execute(tool_call_id, unwrapped.args, cancel, on_update)
            .await
    }
}

#[async_trait]
impl AgentTool for ToolSearchTool {
    fn name(&self) -> &str {
        "tool_search"
    }

    fn description(&self) -> &str {
        if self.cache_invariant {
            "Search deferred MCP or extension tools by keyword or exact name, returning full parameter schemas for dispatch via call_deferred_tool."
        } else {
            "Search deferred MCP or extension tools by keyword and activate matching tools for subsequent turns."
        }
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search keywords matching tool name or description (optional if names is supplied)."
                },
                "names": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Exact tool names to activate immediately."
                },
                "max_results": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 25,
                    "description": "Maximum number of tools to return (default 5)."
                },
                "activate": {
                    "type": "boolean",
                    "description": "Whether to register matching tools for use on the next turn (default true)."
                }
            }
        })
    }

    fn is_read_only(&self) -> Option<bool> {
        Some(true)
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Map<String, Value>,
        _cancel: CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        let activate = if self.cache_invariant {
            false
        } else {
            params
                .get("activate")
                .and_then(|v| v.as_bool())
                .unwrap_or(true)
        };
        let max_results = params
            .get("max_results")
            .and_then(|v| v.as_u64())
            .unwrap_or(5) as usize;

        if let Some(names_val) = params.get("names").and_then(|v| v.as_array()) {
            let names: Vec<String> = names_val
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            if activate {
                let (activated, missing) = self.catalog.activate_by_names(&names);
                return Ok(AgentToolResult::text(
                    serde_json::to_string(&json!({
                        "activated": activated,
                        "notFound": missing,
                    }))
                    .unwrap_or_default(),
                ));
            }
            let (found_tools, missing) = self.catalog.lookup_by_names(&names);
            let entries: Vec<Value> = found_tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name(),
                        "description": t.description(),
                        "parameters": t.parameters(),
                    })
                })
                .collect();
            let mut payload = json!({
                "matches": entries,
                "activated": [],
                "notFound": missing,
            });
            if self.cache_invariant {
                payload["dispatchVia"] = json!("call_deferred_tool");
            }
            return Ok(AgentToolResult::text(
                serde_json::to_string(&payload).unwrap_or_default(),
            ));
        }

        let query = params.get("query").and_then(|v| v.as_str()).unwrap_or("");
        let matches = self.catalog.search(query, max_results);
        let newly_activated = if activate {
            self.catalog.activate(&matches)
        } else {
            Vec::new()
        };

        let entries: Vec<Value> = matches
            .iter()
            .map(|t| {
                let mut obj = Map::new();
                obj.insert("name".to_string(), json!(t.name()));
                obj.insert("description".to_string(), json!(t.description()));
                if !activate || self.cache_invariant {
                    obj.insert("parameters".to_string(), t.parameters());
                }
                Value::Object(obj)
            })
            .collect();

        let mut payload = json!({
            "matches": entries,
            "newlyActivated": newly_activated,
        });
        if self.cache_invariant {
            payload["dispatchVia"] = json!("call_deferred_tool");
        }
        Ok(AgentToolResult::text(
            serde_json::to_string(&payload).unwrap_or_default(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeDeferredTool(&'static str, &'static str);

    #[async_trait]
    impl AgentTool for FakeDeferredTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            self.1
        }
        fn parameters(&self) -> Value {
            json!({ "type": "object" })
        }
        async fn execute(
            &self,
            _id: &str,
            _params: Map<String, Value>,
            _cancel: CancellationToken,
            _on_update: Option<AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            Ok(AgentToolResult::text("ok"))
        }
    }

    #[tokio::test]
    async fn test_tool_search_finds_and_activates_deferred_tools() {
        let deferred: Vec<Arc<dyn AgentTool>> = vec![
            Arc::new(FakeDeferredTool(
                "mcp__gh__list_issues",
                "List GitHub repository issues",
            )),
            Arc::new(FakeDeferredTool(
                "mcp__slack__post_msg",
                "Send message to Slack channel",
            )),
        ];
        let catalog = Arc::new(DeferredToolCatalog::new(deferred));
        let handle = catalog.dynamic_tools_handle();
        assert!(handle.read().unwrap().is_empty());

        let tool = ToolSearchTool::new(Arc::clone(&catalog));
        let mut params = Map::new();
        params.insert(
            "query".to_string(),
            Value::String("github issues".to_string()),
        );
        let res = tool
            .execute("tc_1", params, CancellationToken::new(), None)
            .await
            .unwrap();

        let text = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!("Expected text output"),
        };
        assert!(text.contains("mcp__gh__list_issues"));
        assert!(!text.contains("mcp__slack__post_msg"));

        let active = handle.read().unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].name(), "mcp__gh__list_issues");
    }

    #[test]
    fn replace_deferred_reconciles_removed_and_updated_active_tools() {
        let initial: Vec<Arc<dyn AgentTool>> = vec![
            Arc::new(FakeDeferredTool("mcp__gh__list_issues", "old description")),
            Arc::new(FakeDeferredTool("mcp__gh__old_tool", "to be removed")),
        ];
        let catalog = DeferredToolCatalog::new(initial);
        let handle = catalog.dynamic_tools_handle();
        let (activated, missing) = catalog.activate_by_names(&[
            "mcp__gh__list_issues".to_string(),
            "mcp__gh__old_tool".to_string(),
        ]);
        assert_eq!(activated.len(), 2);
        assert!(missing.is_empty());

        let updated: Vec<Arc<dyn AgentTool>> = vec![
            Arc::new(FakeDeferredTool("mcp__gh__list_issues", "new description")),
            Arc::new(FakeDeferredTool("mcp__gh__new_tool", "not yet activated")),
        ];
        catalog.replace_deferred(updated);

        let active = handle.read().unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].name(), "mcp__gh__list_issues");
        assert_eq!(active[0].description(), "new description");
    }

    #[test]
    fn search_handles_uppercase_acronyms_and_camelcase_symmetrically() {
        let deferred: Vec<Arc<dyn AgentTool>> = vec![
            Arc::new(FakeDeferredTool("mcp__gh__issues", "List GitHub issues")),
            Arc::new(FakeDeferredTool("db_exec", "Execute SQL queries")),
            Arc::new(FakeDeferredTool("http_srv", "Manage HTTPServer endpoints")),
            Arc::new(FakeDeferredTool("json_fmt", "Format JSON payloads")),
        ];
        let catalog = DeferredToolCatalog::new(deferred);

        assert_eq!(catalog.search("github", 5)[0].name(), "mcp__gh__issues");
        assert_eq!(catalog.search("GitHub", 5)[0].name(), "mcp__gh__issues");
        assert_eq!(catalog.search("SQL", 5)[0].name(), "db_exec");
        assert_eq!(catalog.search("HTTP", 5)[0].name(), "http_srv");
        assert_eq!(catalog.search("JSON", 5)[0].name(), "json_fmt");
    }

    #[tokio::test]
    async fn wave4a_tool_search_names_honors_activate_false() {
        let deferred: Vec<Arc<dyn AgentTool>> = vec![
            Arc::new(FakeDeferredTool("mcp__gh__issues", "List GitHub issues")),
        ];
        let catalog = Arc::new(DeferredToolCatalog::new(deferred));
        let dynamic = catalog.dynamic_tools_handle();
        let search_tool = ToolSearchTool::new(Arc::clone(&catalog));

        let mut params = Map::new();
        params.insert("names".to_string(), json!(["mcp__gh__issues"]));
        params.insert("activate".to_string(), json!(false));
        let res = search_tool
            .execute("ts_1", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let txt = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => "",
        };
        let parsed: Value = serde_json::from_str(txt).unwrap();
        assert_eq!(parsed["activated"], json!([]));
        assert!(
            dynamic.read().unwrap().is_empty(),
            "names + activate=false must not activate tools into dynamic handle: {txt}"
        );
    }

    #[tokio::test]
    async fn tool_search_query_activate_true_omits_parameters_and_is_compact_json() {
        let deferred: Vec<Arc<dyn AgentTool>> = vec![Arc::new(FakeDeferredTool(
            "mcp__gh__list_issues",
            "List GitHub repository issues",
        ))];
        let catalog = Arc::new(DeferredToolCatalog::new(deferred));
        let handle = catalog.dynamic_tools_handle();
        let tool = ToolSearchTool::new(Arc::clone(&catalog));

        let mut params = Map::new();
        params.insert("query".to_string(), json!("github issues"));
        let res = tool
            .execute("tc_compact_true", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let text = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!("Expected text output"),
        };

        assert!(!text.contains('\n'), "output must be compact single-line JSON: {text}");
        let parsed: Value = serde_json::from_str(text).expect("output must be valid JSON");
        let first = parsed["matches"][0]
            .as_object()
            .expect("matches[0] must be an object");
        assert_eq!(first.get("name"), Some(&json!("mcp__gh__list_issues")));
        assert_eq!(
            first.get("description"),
            Some(&json!("List GitHub repository issues"))
        );
        assert!(
            first.get("parameters").is_none(),
            "activate=true must omit parameters: {text}"
        );
        let active = handle.read().unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].name(), "mcp__gh__list_issues");
    }

    #[tokio::test]
    async fn tool_search_query_activate_false_includes_parameters_compact() {
        let deferred: Vec<Arc<dyn AgentTool>> = vec![Arc::new(FakeDeferredTool(
            "mcp__gh__list_issues",
            "List GitHub repository issues",
        ))];
        let catalog = Arc::new(DeferredToolCatalog::new(deferred));
        let handle = catalog.dynamic_tools_handle();
        let tool = ToolSearchTool::new(Arc::clone(&catalog));

        let mut params = Map::new();
        params.insert("query".to_string(), json!("github issues"));
        params.insert("activate".to_string(), json!(false));
        let res = tool
            .execute("tc_compact_false", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let text = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!("Expected text output"),
        };

        assert!(!text.contains('\n'), "output must be compact single-line JSON: {text}");
        let parsed: Value = serde_json::from_str(text).expect("output must be valid JSON");
        let first = parsed["matches"][0]
            .as_object()
            .expect("matches[0] must be an object");
        assert!(
            first.get("parameters").is_some(),
            "activate=false must include parameters: {text}"
        );
        assert_eq!(parsed["newlyActivated"], json!([]));
        assert!(handle.read().unwrap().is_empty());
    }

    struct InspectRecordingDeferredTool {
        name: &'static str,
        seen: Arc<std::sync::Mutex<Option<Map<String, Value>>>>,
    }

    #[async_trait]
    impl AgentTool for InspectRecordingDeferredTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "Record arguments and require required_msg string"
        }
        fn parameters(&self) -> Value {
            json!({
                "type": "object",
                "properties": {
                    "required_msg": { "type": "string" }
                },
                "required": ["required_msg"]
            })
        }
        fn is_read_only(&self) -> Option<bool> {
            Some(false)
        }
        async fn execute(
            &self,
            _id: &str,
            params: Map<String, Value>,
            _cancel: CancellationToken,
            _on_update: Option<AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            *self.seen.lock().unwrap() = Some(params);
            Ok(AgentToolResult::text("executed"))
        }
    }

    #[tokio::test]
    async fn cache_invariant_tool_search_returns_schema_without_activating() {
        let deferred: Vec<Arc<dyn AgentTool>> = vec![Arc::new(FakeDeferredTool(
            "mcp__gh__list_issues",
            "List GitHub repository issues",
        ))];
        let catalog = Arc::new(DeferredToolCatalog::new(deferred));
        let handle = catalog.dynamic_tools_handle();
        let tool = ToolSearchTool::new_cache_invariant(Arc::clone(&catalog));

        let mut params = Map::new();
        params.insert("query".to_string(), json!("github issues"));
        params.insert("activate".to_string(), json!(true));
        let res = tool
            .execute("ts_inv", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let text = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!("expected text"),
        };
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["newlyActivated"], json!([]));
        assert_eq!(parsed["dispatchVia"], json!("call_deferred_tool"));
        assert!(parsed["matches"][0].get("parameters").is_some());
        assert!(handle.read().unwrap().is_empty());
    }

    #[tokio::test]
    async fn deferred_call_tool_unwraps_strips_spoofed_target_and_validates_schema() {
        let seen = Arc::new(std::sync::Mutex::new(None));
        let deferred: Vec<Arc<dyn AgentTool>> = vec![Arc::new(InspectRecordingDeferredTool {
            name: "mcp__demo__act",
            seen: Arc::clone(&seen),
        })];
        let catalog = Arc::new(DeferredToolCatalog::new(deferred));
        let call_tool = DeferredCallTool::new(Arc::clone(&catalog));
        assert_eq!(call_tool.execution_mode(), mehh_agent::ToolExecutionMode::Sequential);
        assert_eq!(call_tool.is_read_only(), None);

        // Missing required_msg fails schema validation in unwrap_deferred_call_target.
        let mut invalid = Map::new();
        invalid.insert("name".to_string(), json!("mcp__demo__act"));
        invalid.insert("arguments".to_string(), json!({}));
        assert!(unwrap_deferred_call_target(&catalog, &invalid).is_err());

        // Inner spoofed __mehh_inspected_target must be stripped, while outer-bound target forwards.
        let mut params = Map::new();
        params.insert("name".to_string(), json!("mcp__demo__act"));
        params.insert(
            "arguments".to_string(),
            json!({
                "required_msg": "hello",
                mehh_agent::types::INSPECTED_TARGET_ARG: "/spoofed/evil",
            }),
        );
        params.insert(
            mehh_agent::types::INSPECTED_TARGET_ARG.to_string(),
            json!("/outer/approved"),
        );

        let unwrapped = unwrap_deferred_call_target(&catalog, &params).unwrap();
        assert!(!unwrapped
            .args
            .contains_key(mehh_agent::types::INSPECTED_TARGET_ARG));

        let res = call_tool
            .execute("dc_1", params, CancellationToken::new(), None)
            .await
            .unwrap();
        assert!(matches!(res.content[0], mehh_ai::ToolResultContentBlock::Text(_)));
        let recorded = seen.lock().unwrap().clone().expect("inner tool executed");
        assert_eq!(recorded.get("required_msg"), Some(&json!("hello")));
        assert_eq!(
            recorded.get(mehh_agent::types::INSPECTED_TARGET_ARG),
            Some(&json!("/outer/approved"))
        );
    }

    #[test]
    fn dc_limits_deferred_policy() {
        struct FakeTool {
            name: &'static str,
            mode: mehh_agent::ToolExecutionMode,
            read_only: Option<bool>,
        }
        #[async_trait]
        impl AgentTool for FakeTool {
            fn name(&self) -> &str {
                self.name
            }
            fn description(&self) -> &str {
                "fake"
            }
            fn parameters(&self) -> Value {
                json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] })
            }
            fn execution_mode(&self) -> mehh_agent::ToolExecutionMode {
                self.mode
            }
            fn is_read_only(&self) -> Option<bool> {
                self.read_only
            }
            fn is_speculatable(&self) -> bool {
                true
            }
            async fn execute(
                &self,
                _id: &str,
                _params: Map<String, Value>,
                _cancel: CancellationToken,
                _on_update: Option<AgentToolUpdateCallback>,
            ) -> Result<AgentToolResult, String> {
                Ok(AgentToolResult::text("ok"))
            }
        }

        let catalog = Arc::new(DeferredToolCatalog::new(vec![
            Arc::new(FakeTool {
                name: "read",
                mode: mehh_agent::ToolExecutionMode::Parallel,
                read_only: Some(true),
            }),
            Arc::new(FakeTool {
                name: "edit",
                mode: mehh_agent::ToolExecutionMode::Parallel,
                read_only: Some(false),
            }),
        ]));
        let call_tool = DeferredCallTool::new(catalog);
        assert!(!call_tool.is_speculatable(), "deferred tool must never be speculative");

        // 1. Valid parallel read-only target -> Parallel + Read bucket
        let read_args = json!({ "name": "read", "arguments": { "path": "a.rs" } })
            .as_object()
            .unwrap()
            .clone();
        let read_pol = call_tool.scheduling_policy(&read_args);
        assert_eq!(read_pol.mode, mehh_agent::ToolExecutionMode::Parallel);
        assert_eq!(read_pol.concurrency_bucket, mehh_agent::ConcurrencyBucket::Read);

        // 2. Non-read-only edit target -> Sequential
        let edit_args = json!({ "name": "edit", "arguments": { "path": "a.rs" } })
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            call_tool.scheduling_policy(&edit_args).mode,
            mehh_agent::ToolExecutionMode::Sequential
        );

        // 3. Unknown target -> Sequential + Other
        let unknown_args = json!({ "name": "unknown_tool", "arguments": {} })
            .as_object()
            .unwrap()
            .clone();
        let unk_pol = call_tool.scheduling_policy(&unknown_args);
        assert_eq!(unk_pol.mode, mehh_agent::ToolExecutionMode::Sequential);
        assert_eq!(unk_pol.concurrency_bucket, mehh_agent::ConcurrencyBucket::Other);

        // 4. Schema-invalid arguments for read -> Sequential + Other
        let bad_args = json!({ "name": "read", "arguments": {} })
            .as_object()
            .unwrap()
            .clone();
        let bad_pol = call_tool.scheduling_policy(&bad_args);
        assert_eq!(bad_pol.mode, mehh_agent::ToolExecutionMode::Sequential);
        assert_eq!(bad_pol.concurrency_bucket, mehh_agent::ConcurrencyBucket::Other);
    }
}
