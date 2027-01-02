//! Depth-bounded, multi-mode subagent tool for delegated tasks and parallel execution.

mod runner;
mod scratchpad;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{json, Map, Value};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use mehh_ai::{now_ms, LlmProvider, Model, Usage};

use runner::{
    configure_lead_worker_for_mode, ChildRunError, ChildRunFailure, ChildRunParams,
    RegistrationGuard,
};
#[cfg(test)]
use runner::{append_web_tool_guidance, collect_files_touched, finalize_wait_budget};
use crate::lead_worker::LeadWorkerManager;
use crate::subagent_control::{global_control, SubagentControl};
use crate::subagent_lifecycle::{
    agent_store_dir, new_agent_id, new_manifest, SubagentEvent, SubagentEventKind,
    SubagentManifest, SubagentStatus,
};
use crate::tool_inspection::ToolInspectionManager;

/// Maximum nested subagent recursion depth.
pub const MAX_SUBAGENT_DEPTH: usize = 2;

/// Maximum assistant turns allowed per subagent invocation.
pub const SUBAGENT_MAX_TURNS: usize = 20;

/// Maximum number of tasks accepted in one parallel batch. The batch
/// semaphore only limits concurrency; this bounds the total spawned work.
pub const MAX_BATCH_TASKS: usize = 16;

/// Maximum wall-clock timeout for a subagent invocation in seconds.
pub const SUBAGENT_TIMEOUT_SECS: u64 = 180;

/// Wall-clock budget for the forced finalization summary call in seconds.
pub const SUBAGENT_FINALIZE_TIMEOUT_SECS: u64 = 60;

/// Shared in-memory notes for one batch fan-out.
type Scratchpad = Arc<RwLock<HashMap<String, String>>>;

/// Atomic cached credential + freshness/OAuth expiry metadata.
#[derive(Debug, Clone)]
pub struct CachedApiKey {
    pub key: Option<String>,
    pub expires_at_ms: Option<i64>,
    pub cached_at: Instant,
}

impl CachedApiKey {
    pub fn from_static(key: Option<String>) -> Self {
        Self {
            key,
            expires_at_ms: None,
            cached_at: Instant::now(),
        }
    }

    pub(crate) fn is_fresh(&self) -> bool {
        self.cached_at.elapsed() < Duration::from_secs(60)
            && self
                .expires_at_ms
                .is_none_or(|exp| now_ms().saturating_add(60_000) < exp)
    }
}

pub type ApiKeyCache = Arc<Mutex<HashMap<String, CachedApiKey>>>;
pub(crate) type ApiKeyInflightLocks =
    Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>;

/// Runs a delegated subagent in an isolated context with bounded turns and mode-specific tools.
pub struct SubagentTool {
    pub(crate) code_guidance: bool,
    pub cwd: PathBuf,
    pub model: Model,
    pub provider: Arc<dyn LlmProvider>,
    pub api_key: Option<String>,
    pub tools: Vec<Arc<dyn AgentTool>>,
    pub depth: usize,
    pub inspection_manager: Option<Arc<ToolInspectionManager>>,
    pub approval_handler: Option<Arc<dyn crate::tool_inspection::ApprovalHandler>>,
    /// Live approval-handler slot shared with `AgentSession` so `set_approval_handler`
    /// takes effect without rebuilding `SubagentTool`.
    pub approval_handler_slot: Option<crate::tool_inspection::ApprovalHandlerSlot>,
    pub control: Option<Arc<SubagentControl>>,
    /// Optional Lead/Worker routing template; each child run clones its own state.
    pub lead_worker: Option<Arc<Mutex<LeadWorkerManager>>>,
    /// Shared notes for batch siblings; set per fan-out, None for single runs.
    pub scratchpad: Option<Scratchpad>,
    /// Default wall-clock budget for one child run (loop + cleanup grace).
    pub timeout: Duration,
    /// Credential cache shared by every child in one call tree, so a batch
    /// performs one credential-file read / OAuth refresh instead of one per child.
    pub api_key_cache: ApiKeyCache,
    /// Per-provider single-flight lock preventing concurrent cache-miss OAuth stampedes.
    pub(crate) api_key_inflight: ApiKeyInflightLocks,
    /// Custom auth.json / models.json paths inherited from interactive/CLI state.
    pub auth_file: Option<PathBuf>,
    pub models_file: Option<PathBuf>,
    /// Prompt cache retention preference inherited from parent session settings.
    pub cache_retention: Option<mehh_ai::CacheRetention>,
    /// Optional sampling temperature inherited from parent session settings.
    pub temperature: Option<f64>,
    /// Optional max output token cap inherited from parent session settings.
    pub max_tokens: Option<u64>,
    /// Shared sandbox policy configuration inherited from parent session.
    pub sandbox_config: Option<mehh_tools::SharedSandboxConfig>,
    /// Security audit log shared with parent session.
    pub audit_log: Option<Arc<crate::audit::SecurityAuditLog>>,
    /// Post-edit auto-verification settings inherited from parent session.
    pub auto_verify: Option<crate::post_edit_check::AutoVerifyRuntime>,
    /// Pre-merge global L1 authority inherited from parent session (raw user opt-in + per-role ceilings).
    pub l1_authority: Option<crate::harness_policy::GlobalL1Authority>,
    /// Merged `auto_verify` setting (so project `Some(false)` tightening propagates to children).
    pub merged_auto_verify: Option<bool>,
    /// Whether this subagent runs with the parent's worker role ceiling instead of lead ceiling.
    pub is_worker_role: bool,
    /// Shared sandbox proxy pool inherited from parent session for post-edit checks.
    pub proxy_pool: Option<Arc<mehh_sandbox::ProxyPool>>,
    /// Optional shared provider-boundary usage ledger inherited from parent session.
    pub usage_ledger: Option<Arc<crate::usage_ledger::SessionUsageLedger>>,
    /// Raw harness profile inherited from parent session (resolved per child model).
    pub harness_profile: Option<crate::settings::HarnessProfile>,
    /// Optional deferred catalog handle used solely to unwrap and audit `call_deferred_tool` in hooks.
    pub deferred_catalog: Option<Arc<crate::tool_search::DeferredToolCatalog>>,
    /// Whether the parent workspace is trusted (gates git status snapshotting in coding children).
    pub trusted: bool,
}

impl SubagentTool {
    pub fn new(
        cwd: PathBuf,
        model: Model,
        provider: Arc<dyn LlmProvider>,
        api_key: Option<String>,
        tools: Vec<Arc<dyn AgentTool>>,
        depth: usize,
    ) -> Self {
        Self {
            cwd,
            model,
            provider,
            api_key,
            tools,
            depth,
            inspection_manager: None,
            approval_handler: None,
            approval_handler_slot: None,
            control: None,
            lead_worker: None,
            scratchpad: None,
            timeout: Duration::from_secs(SUBAGENT_TIMEOUT_SECS),
            api_key_cache: Arc::new(Mutex::new(HashMap::new())),
            api_key_inflight: Arc::new(Mutex::new(HashMap::new())),
            auth_file: None,
            models_file: None,
            cache_retention: None,
            temperature: None,
            max_tokens: None,
            sandbox_config: None,
            audit_log: None,
            auto_verify: None,
            l1_authority: None,
            merged_auto_verify: None,
            is_worker_role: false,
            proxy_pool: None,
            usage_ledger: None,
            harness_profile: None,
            code_guidance: false,
            deferred_catalog: None,
            trusted: false,
        }
    }

    /// Attaches a Lead/Worker routing template for mode-aware model selection.
    pub fn with_lead_worker(mut self, mgr: Arc<Mutex<LeadWorkerManager>>) -> Self {
        self.lead_worker = Some(mgr);
        self
    }

    /// Overrides the default wall-clock budget for one child run.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_inspection_manager(mut self, mgr: Arc<ToolInspectionManager>) -> Self {
        self.inspection_manager = Some(mgr);
        self
    }

    pub fn with_approval_handler(
        mut self,
        handler: Option<Arc<dyn crate::tool_inspection::ApprovalHandler>>,
    ) -> Self {
        self.approval_handler = handler;
        self
    }

    pub fn with_approval_handler_slot(
        mut self,
        slot: crate::tool_inspection::ApprovalHandlerSlot,
    ) -> Self {
        self.approval_handler_slot = Some(slot);
        self
    }

    pub fn with_api_key_cache(mut self, cache: ApiKeyCache) -> Self {
        self.api_key_cache = cache;
        self
    }

    pub fn with_config_paths(
        mut self,
        auth_file: Option<PathBuf>,
        models_file: Option<PathBuf>,
    ) -> Self {
        self.auth_file = auth_file;
        self.models_file = models_file;
        self
    }

    pub fn with_cache_retention(mut self, retention: Option<mehh_ai::CacheRetention>) -> Self {
        self.cache_retention = retention;
        self
    }

    pub fn with_temperature(mut self, temperature: Option<f64>) -> Self {
        self.temperature = temperature;
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: Option<u64>) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    pub fn with_sandbox_config(mut self, cfg: mehh_tools::SharedSandboxConfig) -> Self {
        self.sandbox_config = Some(cfg);
        self
    }

    pub fn with_audit_log(mut self, log: Arc<crate::audit::SecurityAuditLog>) -> Self {
        self.audit_log = Some(log);
        self
    }

    pub fn with_auto_verify(
        mut self,
        cfg: crate::post_edit_check::AutoVerifyRuntime,
    ) -> Self {
        self.auto_verify = Some(cfg);
        self
    }

    /// Attaches the parent session's pre-merge global L1 authority and role context so
    /// child turns never lose raw `auto_verify: Option<bool>` or per-role Frontier ceilings.
    pub fn with_l1_authority(
        mut self,
        auth: Option<crate::harness_policy::GlobalL1Authority>,
        merged_auto_verify: Option<bool>,
        is_worker_role: bool,
    ) -> Self {
        self.l1_authority = auth;
        self.merged_auto_verify = merged_auto_verify;
        self.is_worker_role = is_worker_role;
        self
    }

    /// Attaches the parent session's sandbox proxy pool for post-edit verification.
    pub fn with_proxy_pool(mut self, pool: Arc<mehh_sandbox::ProxyPool>) -> Self {
        self.proxy_pool = Some(pool);
        self
    }

    /// Attaches the parent session's shared provider-boundary usage ledger.
    pub fn with_usage_ledger(
        mut self,
        ledger: Arc<crate::usage_ledger::SessionUsageLedger>,
    ) -> Self {
        self.usage_ledger = Some(ledger);
        self
    }

    /// Inherits the parent session's raw harness profile for per-child policy resolution.
    pub fn with_harness_profile(
        mut self,
        profile: Option<crate::settings::HarnessProfile>,
    ) -> Self {
        self.harness_profile = profile;
        self
    }

    /// Attaches the parent deferred catalog handle solely for hook unwrapping and auditing.
    pub fn with_deferred_catalog(
        mut self,
        catalog: Option<Arc<crate::tool_search::DeferredToolCatalog>>,
    ) -> Self {
        self.deferred_catalog = catalog;
        self
    }

    /// Propagates whether the parent workspace is trusted (fail-closed default: `false`).
    pub fn with_trusted(mut self, trusted: bool) -> Self {
        self.trusted = trusted;
        self
    }

    fn initial_model_id(&self, mode: &str, model_tier: Option<&str>) -> String {
        if let Some(ref lw) = self.lead_worker {
            let mut m = mehh_ai::lock_recover(lw).clone();
            m.reset_for_new_prompt();
            configure_lead_worker_for_mode(&mut m, mode, model_tier);
            m.active_model().id
        } else {
            self.model.id.clone()
        }
    }

    fn clone_for_child(&self, depth: usize, scratchpad: Option<Scratchpad>) -> Self {
        Self {
            cwd: self.cwd.clone(),
            model: self.model.clone(),
            provider: self.provider.clone(),
            api_key: self.api_key.clone(),
            tools: self.tools.clone(),
            depth,
            inspection_manager: self.inspection_manager.clone(),
            approval_handler: self.approval_handler.clone(),
            approval_handler_slot: self.approval_handler_slot.clone(),
            control: self.control.clone(),
            lead_worker: self.lead_worker.clone(),
            scratchpad,
            timeout: self.timeout,
            api_key_cache: self.api_key_cache.clone(),
            api_key_inflight: self.api_key_inflight.clone(),
            auth_file: self.auth_file.clone(),
            models_file: self.models_file.clone(),
            cache_retention: self.cache_retention,
            temperature: self.temperature,
            max_tokens: self.max_tokens,
            sandbox_config: self.sandbox_config.clone(),
            audit_log: self.audit_log.clone(),
            auto_verify: self.auto_verify,
            l1_authority: self.l1_authority,
            merged_auto_verify: self.merged_auto_verify,
            is_worker_role: self.is_worker_role,
            proxy_pool: self.proxy_pool.clone(),
            usage_ledger: self.usage_ledger.clone(),
            harness_profile: self.harness_profile,
            code_guidance: self.code_guidance,
            deferred_catalog: self.deferred_catalog.clone(),
            trusted: self.trusted,
        }
    }

    pub fn with_control(mut self, control: Arc<SubagentControl>) -> Self {
        self.control = Some(control);
        self
    }

    /// Effective control for this tool: the explicit one when set, otherwise
    /// the process-wide default, so standalone tools share one global budget.
    pub fn control(&self) -> Arc<SubagentControl> {
        self.control
            .clone()
            .unwrap_or_else(|| Arc::clone(global_control()))
    }

    fn normalize_provider_key(provider: &str) -> String {
        provider.trim().to_ascii_lowercase()
    }

    /// Resolves one provider credential per call tree. Batch children share
    /// the cache and single-flight lock, so a fan-out performs one credential
    /// read / OAuth refresh instead of one per child while bypassing expired OAuth/TTL entries.
    #[cfg(test)]
    pub(super) async fn resolved_api_key(&self, provider: &str) -> Result<Option<String>, String> {
        Self::resolve_cached_api_key(
            &self.api_key_cache,
            &self.api_key_inflight,
            provider,
            self.auth_file.as_deref(),
            self.models_file.as_deref(),
        )
        .await
    }

    pub(crate) async fn resolve_cached_api_key(
        cache: &ApiKeyCache,
        inflight: &ApiKeyInflightLocks,
        provider: &str,
        auth_file: Option<&Path>,
        models_file: Option<&Path>,
    ) -> Result<Option<String>, String> {
        let cache_key = Self::normalize_provider_key(provider);
        {
            let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = guard.get(&cache_key).filter(|e| e.is_fresh()) {
                return Ok(entry.key.clone());
            }
        }
        let provider_lock = {
            let mut map = inflight.lock().unwrap_or_else(PoisonError::into_inner);
            map.entry(cache_key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _single_flight = provider_lock.lock().await;
        {
            let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = guard.get(&cache_key).filter(|e| e.is_fresh()) {
                return Ok(entry.key.clone());
            }
        }
        let (mut key, expires) =
            crate::auth::resolve_api_key_with_expiry_async(provider, None, auth_file)
                .await
                .map_err(|e| format!("Failed to resolve credentials for provider '{provider}': {e}"))?;
        if key.is_none() {
            let prov_owned = provider.to_string();
            let models_owned = models_file.map(Path::to_path_buf);
            if let Ok(Ok(Some(models_key))) = tokio::task::spawn_blocking(move || {
                crate::models_config::lookup_provider_api_key(
                    &prov_owned,
                    models_owned.as_deref(),
                )
            })
            .await
            {
                key = Some(models_key);
            }
        }
        if key.is_some() {
            mehh_ai::lock_recover(cache).insert(
                cache_key,
                CachedApiKey {
                    key: key.clone(),
                    expires_at_ms: expires,
                    cached_at: Instant::now(),
                },
            );
        } else {
            mehh_ai::lock_recover(cache).remove(&cache_key);
        }
        Ok(key)
    }

    /// Parameter schema defining modes and parallel batch tasks.
    pub fn parameters_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "Self-contained task description for single-task subagent."
                },
                "mode": {
                    "type": "string",
                    "enum": ["research", "coding", "review", "planner", "evaluator"],
                    "description": "Execution mode: 'research' (read-only code & doc search), 'coding' (full editing & tests, recursion disabled), 'review' (read-only code review), 'planner' (read-only Sprint Contract & implementation plan), 'evaluator' (read-only tools + full shell execution for tests/verification; shell commands are not sandboxed read-only and rely on session permissions + prompt instructions not to edit files)."
                },
                "tasks": {
                    "type": "array",
                    "items": { "type": "string" },
                    "maxItems": MAX_BATCH_TASKS,
                    "description": "Optional list of independent tasks to execute concurrently (up to 16 tasks, 4 in parallel; coding tasks run sequentially on the shared working tree). Batch tasks share a scratchpad via note_write/note_read."
                },
                "system_prompt": {
                    "type": "string",
                    "description": "Optional system instructions for the subagent."
                },
                "max_turns": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 20,
                    "description": "Optional turn budget override (capped at 20)."
                },
                "timeout_secs": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 180,
                    "description": "Optional wall-clock timeout override in seconds (default 180)."
                },
                "model_tier": {
                    "type": "string",
                    "enum": ["worker", "lead", "auto"],
                    "description": "Optional model tier override: 'worker' (cheap, worker-first), 'lead' (strongest model only), 'auto' (mode default: research=worker-first, coding=adaptive, review=lead)."
                },
                "context_files": {
                    "type": "array",
                    "items": { "type": "string" },
                    "maxItems": 8,
                    "description": "Optional workspace-relative file paths for the subagent to inspect first (max 8; outside-workspace and protected paths are stripped)."
                },
                "handoff": {
                    "type": "string",
                    "maxLength": 2000,
                    "description": "Optional concise parent context handoff notes for the subagent (capped at 2000 characters)."
                },
                "objective": {
                    "type": "string",
                    "maxLength": 1000,
                    "description": "Optional concise Sprint Contract objective for planner/evaluator/coding subagents."
                },
                "scope_paths": {
                    "type": "array",
                    "items": { "type": "string" },
                    "maxItems": 16,
                    "description": "Optional workspace-relative paths defining the subagent's scope (max 16)."
                },
                "effort_tier": {
                    "type": "string",
                    "enum": ["quick", "standard", "deep"],
                    "description": "Optional effort tier ('quick', 'standard', or 'deep') tuning turn budget."
                }
            }
        })
    }

    /// Filters available tools for the specified execution mode.
    /// Coding excludes recursive and deferred-discovery tools
    /// (`subagent`, `todo`, `tool_search`, `call_deferred_tool`).
    /// Research/review admit any tool annotated read-only (including read-only
    /// MCP tools), fail closed on unannotated tools, and always exclude
    /// recursive/stateful/deferred-discovery tools regardless of their annotation.
    pub fn filter_tools_for_mode(&self, mode: &str) -> Vec<Arc<dyn AgentTool>> {
        match mode {
            // Note: keeping `"subagent"` and `"undo_edit"` out prevents nested
            // semaphore deadlocks on `SubagentControl` and stops a child from
            // reverting parent/sibling edit transactions.
            "coding" => self
                .tools
                .iter()
                .filter(|t| {
                    !matches!(
                        t.name(),
                        "subagent"
                            | "todo"
                            | "tool_search"
                            | "call_deferred_tool"
                            | "context_prune"
                            | "session_search"
                            | "memory_skill"
                            | "load_skill"
                            | "undo_edit"
                    )
                })
                .cloned()
                .collect(),
            "review" | "research" | "planner" => self
                .tools
                .iter()
                .filter(|t| {
                    !matches!(
                        t.name(),
                        "subagent"
                            | "todo"
                            | "tool_search"
                            | "call_deferred_tool"
                            | "context_prune"
                            | "session_search"
                            | "memory_skill"
                            | "load_skill"
                    )
                        && t.is_read_only() == Some(true)
                })
                .cloned()
                .collect(),
            "evaluator" => self
                .tools
                .iter()
                .filter(|t| {
                    if matches!(
                        t.name(),
                        "subagent"
                            | "todo"
                            | "tool_search"
                            | "call_deferred_tool"
                            | "context_prune"
                            | "session_search"
                            | "memory_skill"
                            | "load_skill"
                            | "write"
                            | "edit"
                            | "apply_patch"
                            | "undo_edit"
                    ) {
                        return false;
                    }
                    t.is_read_only() == Some(true) || mehh_execpolicy::is_shell_tool(t.name())
                })
                .cloned()
                .collect(),
            _ => self.filter_tools_for_mode("research"),
        }
    }

    /// Intersects `filter_tools_for_mode(mode)` with the child's resolved
    /// [`crate::harness_policy::SessionHarnessPolicy`] and recursion depth ceiling.
    ///
    /// - `Guided`: preserves the full mode toolset from `filter_tools_for_mode`.
    /// - `Minimal`:
    ///   - `coding`: `read`, `edit`, `write`, plus active shell (`bash` or `powershell`)
    ///   - `evaluator`: `read`, plus active shell (`bash` or `powershell`; not sandboxed read-only)
    ///   - `research` / `review` / `planner`: `read`, `grep`, `find`, `ls`
    pub fn tools_for_policy(
        &self,
        mode: &str,
        policy: &crate::harness_policy::SessionHarnessPolicy,
    ) -> Vec<Arc<dyn AgentTool>> {
        let mode_tools = self.filter_tools_for_mode(mode);
        let scoped = if policy.profile == crate::settings::HarnessProfile::Minimal {
            let shell = if mode_tools.iter().any(|t| t.name() == "bash") {
                Some("bash")
            } else if mode_tools.iter().any(|t| t.name() == "powershell") {
                Some("powershell")
            } else {
                None
            };
            mode_tools
                .into_iter()
                .filter(|t| {
                    let name = t.name();
                    match mode {
                        "coding" => {
                            matches!(name, "read" | "edit" | "write") || shell == Some(name)
                        }
                        "evaluator" => name == "read" || shell == Some(name),
                        _ => matches!(name, "read" | "grep" | "find" | "ls"),
                    }
                })
                .collect()
        } else {
            mode_tools
        };
        scoped
    }

    /// Builds the structured subagent update result for a lifecycle event.
    pub fn subagent_update(child_id: &str, mode: &str, event: &SubagentEvent) -> AgentToolResult {
        let event_kind = serde_json::to_value(event.kind).unwrap_or_else(|_| json!("unknown"));
        let details = json!({
            "subagent": {
                "child_id": child_id,
                "mode": mode,
                "event_kind": event_kind,
                "detail": event.detail,
            }
        });
        let text = match event.kind {
            SubagentEventKind::Started => format!("[subagent:{mode}] started"),
            SubagentEventKind::ToolStarted => format!(
                "[subagent:{mode}] Executing tool {}",
                event.detail.as_deref().unwrap_or("")
            ),
            SubagentEventKind::ToolFinished => format!(
                "[subagent:{mode}] Tool {}",
                event.detail.as_deref().unwrap_or("completed")
            ),
            SubagentEventKind::Blocked => format!("[subagent:{mode}] blocked"),
            SubagentEventKind::Finished => format!("[subagent:{mode}] finished"),
            SubagentEventKind::Aborted => format!("[subagent:{mode}] aborted"),
            SubagentEventKind::TimedOut => format!("[subagent:{mode}] timed out"),
        };
        let mut result = AgentToolResult::text(text);
        result.details = Some(details);
        result
    }
}

const MAX_HANDOFF_CONTEXT_FILES: usize = 8;
const MAX_HANDOFF_SCOPE_PATHS: usize = 16;
const MAX_HANDOFF_OBJECTIVE_CHARS: usize = 1000;
const MAX_HANDOFF_CHARS: usize = 2000;

pub(super) fn format_handoff_path(path: &str) -> String {
    neutralize_handoff_closing_tag(path)
}

fn sanitize_handoff_path_list(
    cwd: &Path,
    canon_cwd: &Path,
    params: &Map<String, Value>,
    key: &str,
    cap: usize,
) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let Some(val) = params.get(key) else {
        return Ok(out);
    };
    if val.is_null() {
        return Ok(out);
    }
    let arr = val.as_array().ok_or_else(|| {
        format!("Invalid '{key}' parameter: expected an array of strings")
    })?;
    let mut seen = std::collections::HashSet::new();
    for (idx, item) in arr.iter().enumerate() {
        if out.len() >= cap {
            break;
        }
        let raw = item.as_str().ok_or_else(|| {
            format!("Invalid entry at {key}[{idx}]: expected a string")
        })?;
        if let Some(rel) = sanitize_context_file_entry(cwd, canon_cwd, raw) {
            let dedup_key = if cfg!(windows) {
                rel.to_ascii_lowercase()
            } else {
                rel.clone()
            };
            if seen.insert(dedup_key) {
                out.push(rel);
            }
        }
    }
    Ok(out)
}

fn find_handoff_closing_tag(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    const NAME: &[u8] = b"parent_handoff";
    let mut i = from;
    while i < bytes.len() {
        let rel = bytes[i..].iter().position(|&b| b == b'<')?;
        let start = i + rel;
        let mut j = start + 1;
        while j < bytes.len() && (bytes[j].is_ascii_whitespace() || bytes[j] == b'\x0b') {
            j += 1;
        }
        if bytes.get(j) != Some(&b'/') {
            i = start + 1;
            continue;
        }
        j += 1;
        while j < bytes.len() && (bytes[j].is_ascii_whitespace() || bytes[j] == b'\x0b') {
            j += 1;
        }
        let name_slice = j.checked_add(NAME.len()).and_then(|end| bytes.get(j..end))?;
        if !name_slice.eq_ignore_ascii_case(NAME) {
            i = start + 1;
            continue;
        }
        j += NAME.len();
        let after_name = j;
        while j < bytes.len() && (bytes[j].is_ascii_whitespace() || bytes[j] == b'\x0b') {
            j += 1;
        }
        if bytes.get(j) == Some(&b'>') {
            return Some((start, j + 1));
        }
        if j > after_name || matches!(bytes.get(j), Some(b'/' | b'"' | b'\'')) {
            let mut k = j;
            while k < bytes.len() && !matches!(bytes[k], b'>' | b'<') {
                k += 1;
            }
            if bytes.get(k) == Some(&b'>') {
                return Some((start, k + 1));
            }
        }
        i = start + 1;
    }
    None
}

fn neutralize_handoff_closing_tag(input: &str) -> String {
    let bytes = input.as_bytes();
    let Some((mut start, mut end)) = find_handoff_closing_tag(bytes, 0) else {
        return input.to_string();
    };
    let mut out = String::with_capacity(input.len() + 8);
    let mut pos = 0usize;
    loop {
        out.push_str(&input[pos..start]);
        out.push_str("&lt;/parent_handoff&gt;");
        pos = end;
        match find_handoff_closing_tag(bytes, pos) {
            Some((s, e)) => {
                start = s;
                end = e;
            }
            None => break,
        }
    }
    out.push_str(&input[pos..]);
    out
}

fn sanitize_context_file_entry(cwd: &Path, canon_cwd: &Path, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(['\0', '\r', '\n']) {
        return None;
    }
    if crate::tool_inspection::is_protected_resolved_path(trimmed) {
        return None;
    }

    let raw_path = Path::new(trimmed);
    let joined = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        cwd.join(raw_path)
    };

    let resolved = if let Ok(canon) = std::fs::canonicalize(&joined) {
        canon
    } else {
        let mut nearest_existing = None;
        for anc in joined.ancestors() {
            if let Ok(canon_anc) = std::fs::canonicalize(anc) {
                nearest_existing = Some((anc.to_path_buf(), canon_anc));
                break;
            }
        }
        let (orig_anc, canon_anc) = nearest_existing?;
        let tail = joined.strip_prefix(&orig_anc).ok()?;
        let mut candidate = canon_anc;
        for comp in tail.components() {
            match comp {
                std::path::Component::CurDir => {}
                std::path::Component::Normal(part) => candidate.push(part),
                std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_) => return None,
            }
        }
        candidate
    };

    let resolved_str = crate::settings::strip_windows_verbatim_prefix(&resolved.to_string_lossy())
        .into_owned();
    let cwd_str = crate::settings::strip_windows_verbatim_prefix(&canon_cwd.to_string_lossy())
        .into_owned();
    if crate::tool_inspection::is_protected_resolved_path(&resolved_str) {
        return None;
    }

    let resolved_clean = PathBuf::from(&resolved_str);
    let cwd_clean = PathBuf::from(&cwd_str);
    let rel = resolved_clean.strip_prefix(&cwd_clean).ok()?;
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    let rel_trimmed = rel_str.trim_start_matches("./").trim();
    if rel_trimmed.is_empty() {
        return None;
    }
    Some(rel_trimmed.to_string())
}

pub(super) fn sanitize_parent_handoff(
    cwd: &Path,
    params: &Map<String, Value>,
) -> Result<Option<String>, String> {
    let needs_canon = params.get("context_files").is_some_and(|v| !v.is_null())
        || params.get("scope_paths").is_some_and(|v| !v.is_null());
    let canon_cwd = if needs_canon {
        std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
    } else {
        cwd.to_path_buf()
    };
    let context_files =
        sanitize_handoff_path_list(cwd, &canon_cwd, params, "context_files", MAX_HANDOFF_CONTEXT_FILES)?;

    let handoff_notes: Option<String> = match params.get("handoff") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let raw = v.as_str().ok_or_else(|| {
                "Invalid 'handoff' parameter: expected a string".to_string()
            })?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                let capped: String = trimmed.chars().take(MAX_HANDOFF_CHARS).collect();
                let clean = neutralize_handoff_closing_tag(capped.trim());
                if clean.is_empty() {
                    None
                } else {
                    Some(clean)
                }
            }
        }
    };

    let scope_paths =
        sanitize_handoff_path_list(cwd, &canon_cwd, params, "scope_paths", MAX_HANDOFF_SCOPE_PATHS)?;

    let objective: Option<String> = match params.get("objective") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(neutralize_handoff_closing_tag(
                    &trimmed
                        .chars()
                        .take(MAX_HANDOFF_OBJECTIVE_CHARS)
                        .collect::<String>(),
                ))
            }
        }
        Some(_) => {
            return Err("Invalid 'objective' parameter: expected a string".to_string());
        }
    };

    if context_files.is_empty()
        && handoff_notes.is_none()
        && scope_paths.is_empty()
        && objective.is_none()
    {
        return Ok(None);
    }

    let mut block = String::from("<parent_handoff>\n");
    if let Some(ref obj) = objective {
        block.push_str("Objective:\n");
        block.push_str(obj);
        block.push_str("\n\n");
    }
    if !scope_paths.is_empty() {
        block.push_str("Scope paths:\n");
        for path in &scope_paths {
            block.push_str("- ");
            block.push_str(&format_handoff_path(path));
            block.push('\n');
        }
        block.push('\n');
    }
    if !context_files.is_empty() {
        block.push_str("Context files:\n");
        for path in &context_files {
            block.push_str("- ");
            block.push_str(&format_handoff_path(path));
            block.push('\n');
        }
    }
    if let Some(ref notes) = handoff_notes {
        if !context_files.is_empty() {
            block.push('\n');
        }
        block.push_str("Notes:\n");
        block.push_str(notes);
        block.push('\n');
    }
    block.push_str("</parent_handoff>");
    Ok(Some(block))
}

#[async_trait]
impl AgentTool for SubagentTool {
    fn name(&self) -> &str {
        "subagent"
    }

    fn description(&self) -> &str {
        "Delegate tasks to an isolated subagent. Supports 'research', 'coding', 'review', 'planner', and 'evaluator' modes, plus parallel 'tasks' batch execution."
    }

    fn parameters(&self) -> Value {
        Self::parameters_schema()
    }

    fn is_read_only(&self) -> Option<bool> {
        None
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Map<String, Value>,
        cancel: CancellationToken,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if self.depth >= MAX_SUBAGENT_DEPTH {
            return Err(format!(
                "Maximum subagent nesting depth ({MAX_SUBAGENT_DEPTH}) reached"
            ));
        }

        let mode_normalized = match params.get("mode") {
            None => "research".to_string(),
            Some(v) => {
                let raw = v
                    .as_str()
                    .map(str::trim)
                    .ok_or_else(|| "Invalid 'mode' parameter: expected a string".to_string())?;
                match raw.to_ascii_lowercase().as_str() {
                    "research" => "research".to_string(),
                    "coding" => "coding".to_string(),
                    "review" => "review".to_string(),
                    "planner" => "planner".to_string(),
                    "evaluator" => "evaluator".to_string(),
                    other => {
                        return Err(format!(
                            "Invalid subagent mode '{other}'; expected 'research', 'coding', 'review', 'planner', or 'evaluator'"
                        ));
                    }
                }
            }
        };
        let mode = mode_normalized.as_str();

        let custom_sys = match params.get("system_prompt") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_str().ok_or_else(|| {
                "Invalid 'system_prompt' parameter: expected a string".to_string()
            })?),
        };
        let model_tier_normalized = match params.get("model_tier") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let raw = v.as_str().map(str::trim).ok_or_else(|| {
                    "Invalid 'model_tier' parameter: expected 'worker', 'lead', or 'auto'"
                        .to_string()
                })?;
                let norm = raw.to_ascii_lowercase();
                if !matches!(norm.as_str(), "worker" | "lead" | "auto") {
                    return Err(format!(
                        "Invalid model_tier '{raw}'; expected 'worker', 'lead', or 'auto'"
                    ));
                }
                Some(norm)
            }
        };
        let model_tier = model_tier_normalized.as_deref();
        let parent_handoff = sanitize_parent_handoff(&self.cwd, &params)?;

        let effort_tier = match params.get("effort_tier") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let raw = v.as_str().map(str::trim).ok_or_else(|| {
                    "Invalid 'effort_tier' parameter: expected 'quick', 'standard', or 'deep'"
                        .to_string()
                })?;
                let norm = raw.to_ascii_lowercase();
                if !matches!(norm.as_str(), "quick" | "standard" | "deep") {
                    return Err(format!(
                        "Invalid effort_tier '{raw}'; expected 'quick', 'standard', or 'deep'"
                    ));
                }
                Some(norm)
            }
        };
        let default_turns = match effort_tier.as_deref() {
            Some("quick") => 8,
            Some("standard") => 14.min(SUBAGENT_MAX_TURNS),
            _ => SUBAGENT_MAX_TURNS,
        };
        let max_turns = match params.get("max_turns") {
            None | Some(Value::Null) => default_turns,
            Some(v) => {
                let n = v.as_u64().filter(|&n| n >= 1).ok_or_else(|| {
                    "Invalid 'max_turns' parameter: expected a positive integer >= 1"
                        .to_string()
                })?;
                (n as usize).clamp(1, SUBAGENT_MAX_TURNS)
            }
        };

        let timeout = match params.get("timeout_secs") {
            None | Some(Value::Null) => self.timeout,
            Some(v) => {
                let secs = v
                    .as_u64()
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| {
                        "Invalid 'timeout_secs' parameter: expected a positive integer >= 1"
                            .to_string()
                    })?;
                Duration::from_secs(secs.min(SUBAGENT_TIMEOUT_SECS)).min(self.timeout)
            }
        };

        let non_empty_prompt = params
            .get("prompt")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        // Check if parallel batch of tasks was provided
        if let Some(tasks_val) = params.get("tasks") {
            let tasks_arr = tasks_val
                .as_array()
                .ok_or_else(|| "Invalid 'tasks' parameter: expected an array of strings".to_string())?;
            if tasks_arr.is_empty() {
                return Err("'tasks' array must not be empty".to_string());
            }
            if tasks_arr.len() > MAX_BATCH_TASKS {
                return Err(format!(
                    "Too many batch tasks: {} supplied, maximum is {MAX_BATCH_TASKS}",
                    tasks_arr.len()
                ));
            }
            if non_empty_prompt.is_some() {
                return Err(
                    "Specify either 'prompt' or 'tasks', not both in the same subagent call"
                        .to_string(),
                );
            }
            let mut task_prompts = Vec::with_capacity(tasks_arr.len());
            for (i, item) in tasks_arr.iter().enumerate() {
                let s = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        format!(
                            "Invalid task at tasks[{i}]: expected a non-empty string"
                        )
                    })?;
                task_prompts.push(s.to_string());
            }

            {
                let control = self.control();
                struct AbortOnDrop(Vec<tokio::task::AbortHandle>);
                impl Drop for AbortOnDrop {
                    fn drop(&mut self) {
                        for h in &self.0 {
                            h.abort();
                        }
                    }
                }
                // Declare `abort_guard` before `_batch_cancel_guard` so LIFO drop
                // sets `batch_cancel` synchronously before aborting tasks, letting
                // task `Drop` handlers immediately see `is_cancelled() == true`.
                let mut abort_guard = AbortOnDrop(Vec::with_capacity(task_prompts.len()));
                // Detached batch tasks must die with the caller's future, not
                // keep running after the tool call has cancelled or dropped.
                let batch_cancel = cancel.child_token();
                let _batch_cancel_guard = batch_cancel.clone().drop_guard();
                // Coding and evaluator tasks share one working tree / build cache: run them
                // one at a time to avoid file/build-lock conflicts. Read-only modes fan out.
                let local_permits = if matches!(mode, "coding" | "evaluator") {
                    1
                } else {
                    4
                };
                let batch_semaphore = Arc::new(tokio::sync::Semaphore::new(local_permits));
                let batch_pad: Scratchpad = Arc::new(RwLock::new(HashMap::new()));
                let batch_cache_id = Arc::new(format!("subagent-batch-{}", new_agent_id()));
                let parent_handoff_shared = parent_handoff.clone();
                let mut child_manifests: Vec<SubagentManifest> = Vec::new();
                let mut child_started_ats: Vec<Arc<AtomicI64>> = Vec::new();
                let mut child_active_models: Vec<Arc<Mutex<String>>> = Vec::new();
                // Each child's own terminal status, tracked independently of
                // the aggregate so `details.subagent.children` can report it.
                let mut child_statuses: Vec<SubagentStatus> = Vec::new();
                let mut child_events: Vec<Arc<Mutex<Vec<SubagentEvent>>>> = Vec::new();
                let mut task_ids: Vec<String> = Vec::new();
                async fn finalize_batch_pre_run_failure(
                    cwd: &Path,
                    manifest: &mut SubagentManifest,
                    events: Arc<Mutex<Vec<SubagentEvent>>>,
                    err: ChildRunError,
                    cancel: &CancellationToken,
                    on_update: Option<AgentToolUpdateCallback>,
                    task_prefix: &str,
                ) -> ChildRunFailure {
                    if let Err(msg) = SubagentTool::finalize_subagent_manifest_async(
                        cwd,
                        manifest,
                        events,
                        Err(err.clone()),
                        cancel,
                        on_update,
                        task_prefix,
                    )
                    .await
                    {
                        return ChildRunFailure::new(
                            ChildRunError::ManifestWrite(msg),
                            Usage::default(),
                        );
                    }
                    ChildRunFailure::new(err, Usage::default())
                }
                let mut pending = futures::stream::FuturesUnordered::new();

                for (idx, task_p) in task_prompts.iter().enumerate() {
                    let task_p = task_p.clone();
                    let cancel_token = batch_cancel.clone();
                    let on_update_child = on_update.clone();
                    let mode_str = mode.to_string();
                    let custom_sys_owned = custom_sys.map(str::to_string);
                    let model_tier_owned = model_tier.map(str::to_string);
                    let parent_handoff_owned = parent_handoff_shared.clone();
                    let batch_cache_id_owned = Arc::clone(&batch_cache_id);
                    let sub = self.clone_for_child(self.depth + 1, Some(batch_pad.clone()));
                    let task_agent_id = new_agent_id();
                    task_ids.push(task_agent_id.clone());
                    let mut task_manifest_for_task = new_manifest(
                        task_agent_id.clone(),
                        mode_str.clone(),
                        self.initial_model_id(mode, model_tier),
                        now_ms(),
                    );
                    child_manifests.push(task_manifest_for_task.clone());
                    let started_at_atomic = Arc::new(AtomicI64::new(0));
                    child_started_ats.push(started_at_atomic.clone());
                    let active_model_id_slot =
                        Arc::new(Mutex::new(task_manifest_for_task.model_id.clone()));
                    child_active_models.push(active_model_id_slot.clone());
                    child_statuses.push(SubagentStatus::Running);
                    // Shared with the spawned task so the parent can finalize
                    // the manifest from the child's live event log even when
                    // the child panics before finalizing it itself.
                    let task_events = Arc::new(Mutex::new(task_manifest_for_task.events.clone()));
                    child_events.push(task_events.clone());

                    let task_control = control.clone();
                    let batch_sem = batch_semaphore.clone();
                    let handle = tokio::spawn(async move {
                        let task_prefix = format!("#{}:", idx + 1);
                        let _local_permit = tokio::select! {
                            biased;
                            _ = cancel_token.cancelled() => {
                                return Err(finalize_batch_pre_run_failure(
                                    &sub.cwd,
                                    &mut task_manifest_for_task,
                                    task_events,
                                    ChildRunError::Aborted,
                                    &cancel_token,
                                    on_update_child.clone(),
                                    &task_prefix,
                                ).await);
                            }
                            permit = batch_sem.acquire() => match permit {
                                Ok(p) => p,
                                Err(e) => {
                                    return Err(finalize_batch_pre_run_failure(
                                        &sub.cwd,
                                        &mut task_manifest_for_task,
                                        task_events,
                                        ChildRunError::ToolFailure(e.to_string()),
                                        &cancel_token,
                                        on_update_child.clone(),
                                        &task_prefix,
                                    ).await);
                                }
                            }
                        };
                        // Note: filter_tools_for_mode excludes "subagent", so
                        // children never recursively contend for control permits.
                        let _permit = tokio::select! {
                            biased;
                            _ = cancel_token.cancelled() => {
                                return Err(finalize_batch_pre_run_failure(
                                    &sub.cwd,
                                    &mut task_manifest_for_task,
                                    task_events,
                                    ChildRunError::Aborted,
                                    &cancel_token,
                                    on_update_child.clone(),
                                    &task_prefix,
                                ).await);
                            }
                            permit = task_control.acquire() => match permit {
                                Ok(p) => p,
                                Err(_) => {
                                    return Err(finalize_batch_pre_run_failure(
                                        &sub.cwd,
                                        &mut task_manifest_for_task,
                                        task_events,
                                        ChildRunError::Aborted,
                                        &cancel_token,
                                        on_update_child.clone(),
                                        &task_prefix,
                                    ).await);
                                }
                            }
                        };
                        let started = now_ms();
                        task_manifest_for_task.created_at_ms = started;
                        started_at_atomic.store(started, Ordering::Release);

                        let handle = task_control.register(
                            task_agent_id.clone(),
                            mode_str.clone(),
                            cancel_token.child_token(),
                        );
                        let _registration = RegistrationGuard {
                            control: task_control.clone(),
                            agent_id: task_agent_id.clone(),
                        };
                        sub.run_child_prompt(
                            ChildRunParams {
                                prompt: &task_p,
                                mode: &mode_str,
                                custom_sys: custom_sys_owned.as_deref(),
                                max_turns,
                                task_id: Some(idx),
                                model_tier: model_tier_owned.as_deref(),
                                timeout,
                                steering_queue: Some(handle.steering_queue.clone()),
                                parent_handoff: parent_handoff_owned.as_deref(),
                                cache_session_id: Some(batch_cache_id_owned.as_str()),
                                active_model_id: Some(active_model_id_slot),
                            },
                            handle.cancel.clone(),
                            on_update_child,
                            &mut task_manifest_for_task,
                            task_events,
                        )
                        .await
                    });
                    abort_guard.0.push(handle.abort_handle());
                    pending.push(async move { (idx, handle.await) });
                }

                let n_tasks = task_prompts.len();
                let mut total_usage = Usage::default();
                let mut task_reports: Vec<Option<String>> = vec![None; n_tasks];
                let mut task_metas: Vec<Option<Value>> = vec![None; n_tasks];
                let mut child_manifest_written = vec![true; n_tasks];
                let mut any_failed = false;

                while let Some((idx, res)) = pending.next().await {
                    let task_name = &task_prompts[idx];
                    let mut section = format!("=== Task #{}: {} ===\n", idx + 1, task_name);
                    match res {
                        Ok(Ok(out)) => {
                            child_statuses[idx] = SubagentStatus::Completed;
                            total_usage.saturating_add_assign(&out.usage);
                            section.push_str(&out.result_text());
                            let mut meta = out.metadata_json();
                            meta["task"] = json!(idx + 1);
                            task_metas[idx] = Some(meta);
                        }
                        Ok(Err(failure)) => {
                            child_statuses[idx] = SubagentStatus::Failed;
                            if matches!(failure.error, ChildRunError::ManifestWrite(_)) {
                                child_manifest_written[idx] = false;
                            }
                            total_usage.saturating_add_assign(&failure.usage);
                            section.push_str(&format!("Error: {}", failure));
                            task_metas[idx] = Some(json!({
                                "task": idx + 1,
                                "status": "error",
                                "error": failure.to_string(),
                                "usage": failure.usage
                            }));
                            any_failed = true;
                        }
                        Err(join_err) => {
                            child_statuses[idx] = SubagentStatus::Failed;
                            section.push_str(&format!("Join error: {}", join_err));
                            task_metas[idx] = Some(json!({
                                "task": idx + 1,
                                "status": "error",
                                "error": join_err.to_string()
                            }));
                            control.unregister(&task_ids[idx]);
                            let mut child_manifest = child_manifests[idx].clone();
                            let actual_start = child_started_ats[idx].load(Ordering::Acquire);
                            if actual_start > 0 {
                                child_manifest.created_at_ms = actual_start;
                            }
                            let switched_model =
                                mehh_ai::lock_recover(&child_active_models[idx]).clone();
                            if !switched_model.is_empty() {
                                child_manifest.model_id = switched_model;
                            }
                            // Finalize from the shared event log, not the
                            // initial snapshot: the panicked task's in-flight
                            // events (started/tool_started) live there.
                            let shared_events = child_events[idx].clone();
                            if actual_start > 0 {
                                if let Some(first) = shared_events
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .first_mut()
                                {
                                    if first.kind == SubagentEventKind::Started
                                        && first.at_ms <= child_manifests[idx].created_at_ms
                                    {
                                        first.at_ms = actual_start;
                                    }
                                }
                            }
                            if let Err(e) = SubagentTool::finalize_subagent_manifest_async(
                                &self.cwd,
                                &mut child_manifest,
                                shared_events,
                                Err(ChildRunError::Panic(join_err.to_string())),
                                &batch_cancel,
                                on_update.clone(),
                                &format!("#{}:", idx + 1),
                            )
                            .await
                            {
                                child_manifest_written[idx] = false;
                                section.push_str(&format!("\nError: {}", e));
                            }
                            any_failed = true;
                        }
                    }
                    section.push_str("\n\n");
                    task_reports[idx] = Some(section);
                }

                let mut report = String::new();
                for section in task_reports.into_iter().flatten() {
                    report.push_str(&section);
                }
                let task_meta: Vec<Value> = task_metas.into_iter().flatten().collect();

                // Aggregate over every child instead of the last-writer value:
                // failed if any child failed, completed when all succeeded.
                let aggregate_status = if any_failed { "failed" } else { "completed" };

                let mut result = AgentToolResult::text(report.trim().to_string());
                if any_failed {
                    result.is_error = Some(true);
                }
                result.structured_content = Some(json!({"tasks": task_meta, "usage": total_usage}));
                result.usage = Some(total_usage);
                if let Some(child_manifest) = child_manifests.last() {
                    let last_written = *child_manifest_written.last().unwrap_or(&false);
                    let last_manifest_val = if last_written {
                        json!(agent_store_dir(&self.cwd).join(format!("{}.json", child_manifest.agent_id)))
                    } else {
                        Value::Null
                    };
                    // `child_id`/`manifest` above keep pointing at the last
                    // child for compatibility; `children` carries every child
                    // with its own terminal status and manifest path.
                    let children: Vec<Value> = child_manifests
                        .iter()
                        .zip(child_statuses.iter())
                        .zip(child_manifest_written.iter())
                        .map(|((m, status), written)| {
                            let manifest = if *written {
                                json!(agent_store_dir(&self.cwd).join(format!("{}.json", m.agent_id)))
                            } else {
                                Value::Null
                            };
                            json!({
                                "child_id": m.agent_id,
                                "status": status,
                                "manifest": manifest,
                            })
                        })
                        .collect();
                    result.details = Some(json!({
                        "subagent": {
                            "child_id": child_manifest.agent_id,
                            "mode": mode,
                            "status": aggregate_status,
                            "manifest": last_manifest_val,
                            "children": children,
                        }
                    }));
                }
                return Ok(result);
            }
        }

        let prompt = non_empty_prompt
            .ok_or_else(|| "Missing required 'prompt' or 'tasks' parameter".to_string())?;

        let child_sub = self.clone_for_child(self.depth + 1, self.scratchpad.clone());

        let control = self.control();
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("Subagent execution was aborted".to_string()),
            permit = control.acquire() => permit.map_err(|_| "Subagent semaphore closed".to_string())?,
        };
        let handle = control.register(new_agent_id(), mode.to_string(), cancel.child_token());
        let _registration = RegistrationGuard {
            control: control.clone(),
            agent_id: handle.agent_id.clone(),
        };
        let mut manifest = new_manifest(
            handle.agent_id.clone(),
            mode.to_string(),
            self.initial_model_id(mode, model_tier),
            now_ms(),
        );
        // Shared event log: finalize copies it back into the manifest, and the
        // parent can read it even if the child task dies unexpectedly.
        let events = Arc::new(Mutex::new(manifest.events.clone()));
        let outcome = child_sub
            .run_child_prompt(
                ChildRunParams {
                    prompt,
                    mode,
                    custom_sys,
                    max_turns,
                    task_id: None,
                    model_tier,
                    timeout,
                    steering_queue: Some(handle.steering_queue.clone()),
                    parent_handoff: parent_handoff.as_deref(),
                    cache_session_id: None,
                    active_model_id: None,
                },
                handle.cancel.clone(),
                on_update,
                &mut manifest,
                events,
            )
            .await;

        let path = agent_store_dir(&self.cwd).join(format!("{}.json", manifest.agent_id));
        let manifest_val = match &outcome {
            Err(failure) if matches!(failure.error, ChildRunError::ManifestWrite(_)) => Value::Null,
            _ => json!(path),
        };
        let details = json!({
            "subagent": {
                "child_id": manifest.agent_id,
                "mode": mode,
                "status": manifest.status,
                "manifest": manifest_val,
            }
        });

        // Domain failures (timeout, abort, model error, manifest write
        // failure) are results, not transport errors: return them as an
        // `is_error` result so `details.subagent` (manifest pointer and
        // terminal status) survives on the returned and persisted
        // ToolResult. `Err(String)` is reserved for preconditions that can
        // never produce a manifest (depth limit, missing prompt).
        let (result_text, is_error, handoff, usage) = match outcome {
            Ok(o) => (
                o.result_text(),
                false,
                Some(o.metadata_json()),
                Some(o.usage),
            ),
            Err(failure) => (failure.to_string(), true, None, Some(failure.usage)),
        };
        let mut result = AgentToolResult::text(result_text);
        if is_error {
            result.is_error = Some(true);
        }
        result.details = Some(details);
        result.structured_content = handoff;
        result.usage = usage;
        Ok(result)
    }
}

#[cfg(test)]
mod mode_artifact_tests {
    use super::*;
    use async_trait::async_trait;

    struct DummyRoTool(&'static str);
    #[async_trait]
    impl AgentTool for DummyRoTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            self.0
        }
        fn parameters(&self) -> Value {
            json!({"type":"object"})
        }
        fn is_read_only(&self) -> Option<bool> {
            Some(true)
        }
        async fn execute(
            &self,
            _: &str,
            _: Map<String, Value>,
            _: CancellationToken,
            _: Option<AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            Ok(AgentToolResult::text("ok"))
        }
    }

    struct DummyRwTool(&'static str);
    #[async_trait]
    impl AgentTool for DummyRwTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            self.0
        }
        fn parameters(&self) -> Value {
            json!({"type":"object"})
        }
        fn is_read_only(&self) -> Option<bool> {
            Some(false)
        }
        async fn execute(
            &self,
            _: &str,
            _: Map<String, Value>,
            _: CancellationToken,
            _: Option<AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            Ok(AgentToolResult::text("ok"))
        }
    }

    #[tokio::test]
    async fn subagent_supports_planner_and_evaluator_modes_scope_paths_and_disk_artifact() {
        let dir = crate::TempTestDir::new("subagent_planner_eval");
        let faux = Arc::new(mehh_ai::FauxProvider::new());
        let model = mehh_ai::Model {
            api: "faux".to_string(),
            provider: "faux".to_string(),
            ..Default::default()
        };
        let tools: Vec<Arc<dyn AgentTool>> = vec![
            Arc::new(DummyRoTool("read")),
            Arc::new(DummyRwTool("bash")),
            Arc::new(DummyRwTool("edit")),
            Arc::new(DummyRwTool("write")),
        ];
        let sub = SubagentTool::new(dir.path().to_path_buf(), model, faux.clone(), None, tools, 0);

        let schema = SubagentTool::parameters_schema();
        let modes = schema["properties"]["mode"]["enum"].as_array().unwrap();
        assert!(modes.iter().any(|v| v == "planner"), "schema missing planner");
        assert!(modes.iter().any(|v| v == "evaluator"), "schema missing evaluator");
        assert!(schema["properties"].get("scope_paths").is_some());
        assert!(schema["properties"].get("effort_tier").is_some());

        let planner_tools = sub.filter_tools_for_mode("planner");
        assert_eq!(planner_tools.iter().map(|t| t.name()).collect::<Vec<_>>(), vec!["read"]);

        let eval_filtered = sub.filter_tools_for_mode("evaluator");
        let eval_tools: Vec<&str> = eval_filtered.iter().map(|t| t.name()).collect();
        assert!(eval_tools.contains(&"read"));
        assert!(eval_tools.contains(&"bash"));
        assert!(!eval_tools.contains(&"edit"));
        assert!(!eval_tools.contains(&"write"));

        // Verify scope_paths, objective, and handoff sanitization.
        std::fs::write(dir.path().join("lib.rs"), "pub fn x() {}\n").unwrap();
        let handoff_params = serde_json::Map::from_iter([
            ("objective".to_string(), json!("Verify planner scope")),
            ("scope_paths".to_string(), json!(["lib.rs", "../outside.rs"])),
        ]);
        let handoff = sanitize_parent_handoff(dir.path(), &handoff_params)
            .unwrap()
            .expect("handoff block");
        assert!(handoff.contains("Objective:\nVerify planner scope"));
        assert!(handoff.contains("- lib.rs"));
        assert!(!handoff.contains("outside.rs"));
        assert_eq!(
            neutralize_handoff_closing_tag("</parent_handoff/>"),
            "&lt;/parent_handoff&gt;"
        );
        assert_eq!(
            neutralize_handoff_closing_tag("</parent_handoff\"x\">"),
            "&lt;/parent_handoff&gt;"
        );
        assert_eq!(
            neutralize_handoff_closing_tag("</parent_handoff'x'>"),
            "&lt;/parent_handoff&gt;"
        );
        assert_eq!(
            neutralize_handoff_closing_tag("</parent_handoff_extra>"),
            "</parent_handoff_extra>"
        );

        // Verify artifact creation and pruning via prune_old_manifests_preserving.
        let store = crate::subagent_lifecycle::agent_store_dir(dir.path());
        let old_id = "sub-old-planner";
        let new_id = "sub-new-planner";
        let old_m = crate::subagent_lifecycle::new_manifest(
            old_id.to_string(),
            "planner".to_string(),
            "m".to_string(),
            1000,
        );
        crate::subagent_lifecycle::write_manifest(&store, &old_m).unwrap();
        std::fs::File::options()
            .write(true)
            .open(store.join(format!("{old_id}.json")))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
            .unwrap();
        let old_art =
            crate::subagent_lifecycle::write_subagent_artifact(dir.path(), old_id, "# Plan")
                .unwrap();
        assert!(old_art.is_file());
        let new_m = crate::subagent_lifecycle::new_manifest(
            new_id.to_string(),
            "planner".to_string(),
            "m".to_string(),
            2000,
        );
        crate::subagent_lifecycle::write_manifest(&store, &new_m).unwrap();
        std::fs::File::options()
            .write(true)
            .open(store.join(format!("{new_id}.json")))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_005))
            .unwrap();
        let new_art =
            crate::subagent_lifecycle::write_subagent_artifact(dir.path(), new_id, "# Plan 2")
                .unwrap();
        let removed = crate::subagent_lifecycle::prune_old_manifests_preserving(
            &store,
            1,
            Some(&store.join(format!("{new_id}.json"))),
        );
        assert_eq!(removed, 1);
        assert!(!old_art.exists(), "pruned manifest must remove old artifact dir");
        assert!(new_art.is_file(), "retained manifest must keep artifact");

        // End-to-end SubagentTool::execute in `planner` mode writes artifact.md and announces it.
        faux.add_response(mehh_ai::AssistantMessage {
            content: vec![mehh_ai::AssistantContentBlock::Text(mehh_ai::TextContent {
                text: "## Plan\n1. Inspect module\n2. Apply fix".to_string(),
                text_signature: None,
            })],
            api: "faux".to_string(),
            provider: "faux".to_string(),
            model: "faux-model".to_string(),
            response_id: None,
            usage: mehh_ai::Usage::default(),
            stop_reason: mehh_ai::StopReason::Stop,
            error_message: None,
            timestamp: 1,
        });
        let mut exec_params = Map::new();
        exec_params.insert("prompt".into(), json!("Create a plan"));
        exec_params.insert("mode".into(), json!("planner"));
        exec_params.insert("objective".into(), json!("Verify end-to-end artifact"));
        let exec_res = sub
            .execute("call-planner-e2e", exec_params, CancellationToken::new(), None)
            .await
            .expect("planner execute should succeed");
        let exec_text = match &exec_res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text output"),
        };
        assert!(
            exec_text.contains("[Artifact saved to ") && exec_text.contains("artifact.md]"),
            "planner output must announce saved artifact: {exec_text}"
        );
        let child_id = exec_res.details.as_ref().expect("details")["subagent"]["child_id"]
            .as_str()
            .expect("child_id in details");
        let e2e_artifact = store.join(child_id).join("artifact.md");
        assert!(e2e_artifact.is_file(), "e2e planner artifact must exist on disk");
        let art_body = std::fs::read_to_string(&e2e_artifact).unwrap();
        assert!(art_body.contains("1. Inspect module"), "got: {art_body}");
    }
}
