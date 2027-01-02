//! Orchestrates an agent session with tool executions, model streaming, and history tracking.

mod accountant;
mod compaction;
mod prompt;
mod tools;
pub use tools::is_mcp_tool_name;
#[cfg(test)]
mod bench;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use prompt::last_working_checklist_in_messages;
pub use compaction::provider_allows_missing_api_key;
pub(super) use recent_files::RecentFilesTracker;

mod recent_files {
    use std::collections::VecDeque;
    use std::io::Read;
    use std::path::{Path, PathBuf};

    use mehh_tools::core::context::{normalize_path_for_comparison, PathPolicy};

    const MAX_RECENT_FILES: usize = 5;
    const MAX_RECENT_FILES_MANIFEST_BYTES: usize = 4096;
    const MAX_INSPECT_READ_BYTES: usize = 4096;

    #[derive(Debug, Clone)]
    pub(crate) struct RecentFileEntry {
        pub(crate) path: PathBuf,
        pub(crate) rel_display: String,
        pub(crate) last_action: String,
        pub(crate) range_hint: Option<String>,
    }

    #[derive(Debug, Default)]
    pub(crate) struct RecentFilesTracker {
        entries: VecDeque<RecentFileEntry>,
        pending_compaction_id: Option<String>,
        last_hydrated_compaction_id: Option<String>,
    }

    impl RecentFilesTracker {
        pub(crate) fn clear(&mut self) {
            self.entries.clear();
            self.pending_compaction_id = None;
            self.last_hydrated_compaction_id = None;
        }

        pub(crate) fn mark_compaction_pending(&mut self, compaction_id: String) {
            if self.last_hydrated_compaction_id.as_deref() != Some(compaction_id.as_str()) {
                self.pending_compaction_id = Some(compaction_id);
            }
        }

        pub(crate) fn pending_compaction_id(&self) -> Option<&str> {
            self.pending_compaction_id.as_deref().filter(|cid| {
                self.last_hydrated_compaction_id.as_deref() != Some(*cid)
            })
        }

        pub(crate) fn mark_hydrated(&mut self, compaction_id: &str) {
            if self.pending_compaction_id.as_deref() == Some(compaction_id) {
                self.pending_compaction_id = None;
            }
            self.last_hydrated_compaction_id = Some(compaction_id.to_string());
        }

        pub(crate) fn collect_recent_file_entries_blocking(
            cwd: &Path,
            path_policy: &PathPolicy,
            tool_name: &str,
            args: &serde_json::Map<String, serde_json::Value>,
            details: Option<&serde_json::Value>,
        ) -> Vec<RecentFileEntry> {
            let mut out = Vec::new();
            match tool_name {
                "read" => {
                    if let Some(raw) = args.get("path").and_then(|v| v.as_str()) {
                        let offset = args.get("offset").and_then(|v| v.as_u64());
                        let limit = args.get("limit").and_then(|v| v.as_u64());
                        let range_hint = match (offset, limit) {
                            (Some(o), Some(l)) => {
                                Some(format!("L{o}-{}", o.saturating_add(l).saturating_sub(1)))
                            }
                            (Some(o), None) => Some(format!("L{o}+")),
                            (None, Some(l)) => Some(format!("L1-{l}")),
                            (None, None) => None,
                        };
                        if let Some(entry) =
                            resolve_recent_entry(cwd, path_policy, raw, "read", range_hint)
                        {
                            out.push(entry);
                        }
                    }
                }
                "edit" | "write" => {
                    if let Some(raw) = args.get("path").and_then(|v| v.as_str()) {
                        if let Some(entry) =
                            resolve_recent_entry(cwd, path_policy, raw, tool_name, None)
                        {
                            out.push(entry);
                        }
                    }
                }
                "apply_patch" => {
                    if let Some(files) = details
                        .and_then(|d| d.get("files"))
                        .and_then(|v| v.as_array())
                    {
                        for item in files {
                            let op = item.get("op").and_then(|v| v.as_str()).unwrap_or("");
                            if op == "delete" {
                                continue;
                            }
                            if let Some(raw) = item.get("path").and_then(|v| v.as_str()) {
                                if let Some(entry) = resolve_recent_entry(
                                    cwd,
                                    path_policy,
                                    raw,
                                    "apply_patch",
                                    None,
                                ) {
                                    out.push(entry);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
            out
        }

        pub(crate) fn push_entries(&mut self, entries: Vec<RecentFileEntry>) {
            for entry in entries {
                let norm_target = normalize_path_for_comparison(&entry.path);
                self.entries
                    .retain(|e| normalize_path_for_comparison(&e.path) != norm_target);
                self.entries.push_front(entry);
                while self.entries.len() > MAX_RECENT_FILES {
                    self.entries.pop_back();
                }
            }
        }

        #[cfg(test)]
        pub(crate) fn record_tool_call(
            &mut self,
            cwd: &Path,
            path_policy: &PathPolicy,
            tool_name: &str,
            args: &serde_json::Map<String, serde_json::Value>,
            details: Option<&serde_json::Value>,
        ) {
            let entries = Self::collect_recent_file_entries_blocking(
                cwd,
                path_policy,
                tool_name,
                args,
                details,
            );
            self.push_entries(entries);
        }

        pub(crate) fn snapshot_for_hydration(
            &self,
        ) -> Option<(String, Vec<RecentFileEntry>)> {
            let cid = self.pending_compaction_id()?.to_string();
            if self.entries.is_empty() {
                return None;
            }
            Some((cid, self.entries.iter().cloned().collect()))
        }
    }

    fn resolve_within_cwd(
        canon_cwd: &Path,
        path_policy: &PathPolicy,
        target: &Path,
    ) -> Option<(PathBuf, String, String)> {
        let canon_target = std::fs::canonicalize(target).ok()?;
        let norm_cwd = normalize_path_for_comparison(canon_cwd);
        let norm_target = normalize_path_for_comparison(&canon_target);
        if !norm_target.starts_with(&norm_cwd) {
            return None;
        }
        if path_policy.validate(&canon_target).is_err() {
            return None;
        }
        let clean_str = crate::settings::strip_windows_verbatim_prefix(
            &canon_target.to_string_lossy(),
        )
        .into_owned();
        if crate::tool_inspection::is_protected_resolved_path(&clean_str) {
            return None;
        }
        let clean_cwd_str = crate::settings::strip_windows_verbatim_prefix(
            &canon_cwd.to_string_lossy(),
        )
        .into_owned();
        Some((canon_target, clean_str, clean_cwd_str))
    }

    fn resolve_recent_entry(
        cwd: &Path,
        path_policy: &PathPolicy,
        raw_path: &str,
        action: &str,
        range_hint: Option<String>,
    ) -> Option<RecentFileEntry> {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return None;
        }
        let p = Path::new(trimmed);
        let joined = if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        };
        let canon_cwd = std::fs::canonicalize(cwd).ok()?;
        let (canon_target, clean_str, clean_cwd_str) =
            resolve_within_cwd(&canon_cwd, path_policy, &joined)?;
        if !canon_target.is_file() {
            return None;
        }
        let rel = PathBuf::from(&clean_str)
            .strip_prefix(PathBuf::from(&clean_cwd_str))
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| clean_str.replace('\\', "/"));
        if rel.is_empty() {
            return None;
        }
        Some(RecentFileEntry {
            path: canon_target,
            rel_display: rel,
            last_action: action.to_string(),
            range_hint,
        })
    }

    pub(crate) const RECENT_FILES_HEADER: &str =
        "<recent_files>\nPost-compaction active working set (most recent first):\n";
    const RECENT_FILES_FOOTER: &str = "\n</recent_files>";

    pub(crate) fn build_manifest_blocking(
        cwd: &Path,
        trusted: bool,
        path_policy: &PathPolicy,
        sandbox_cfg: &mehh_sandbox::SandboxConfig,
        entries: &[RecentFileEntry],
    ) -> Option<String> {
        if !trusted || entries.is_empty() {
            return None;
        }
        let canon_cwd = std::fs::canonicalize(cwd).ok()?;

        let mut lines = Vec::new();
        for entry in entries {
            let Ok(meta) = std::fs::symlink_metadata(&entry.path) else {
                continue;
            };
            if crate::skills::is_link_metadata(&meta) || !meta.is_file() {
                continue;
            }
            let Some((canon_target, _clean_str, _)) =
                resolve_within_cwd(&canon_cwd, path_policy, &entry.path)
            else {
                continue;
            };
            let Ok(mut file) = std::fs::File::open(&canon_target) else {
                continue;
            };
            let mut buf = Vec::with_capacity(MAX_INSPECT_READ_BYTES);
            if file
                .by_ref()
                .take(MAX_INSPECT_READ_BYTES as u64)
                .read_to_end(&mut buf)
                .is_err()
            {
                continue;
            }
            if buf.contains(&0) {
                continue;
            }
            let text = match std::str::from_utf8(&buf) {
                Ok(s) => s,
                Err(e) if e.error_len().is_none() && e.valid_up_to() > 0 => {
                    std::str::from_utf8(&buf[..e.valid_up_to()]).unwrap_or("")
                }
                Err(_) => continue,
            };
            let preview_lines = text.lines().count();
            let first_sig = text
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.starts_with("//") && !l.starts_with('#'))
                .map(|l| {
                    let s = if sandbox_cfg.redact_secrets {
                        mehh_sandbox::redact_secrets(l).0
                    } else {
                        l.to_string()
                    };
                    mehh_ai::truncate_utf8_with_ellipsis(s, 72)
                })
                .unwrap_or_default();

            let mut item = format!("- {} ({}", entry.rel_display, entry.last_action);
            if let Some(ref rh) = entry.range_hint {
                item.push_str(", ");
                item.push_str(rh);
            }
            item.push_str(&format!(", ~{preview_lines}+ lines, {} bytes)", meta.len()));
            if !first_sig.is_empty() {
                item.push_str(": ");
                item.push_str(&first_sig);
            }
            lines.push(item);
        }

        if lines.is_empty() {
            return None;
        }

        let header = RECENT_FILES_HEADER;
        let footer = RECENT_FILES_FOOTER;
        let mut out = String::from(header);
        for line in lines {
            if out.len() + line.len() + 1 + footer.len() > MAX_RECENT_FILES_MANIFEST_BYTES {
                break;
            }
            if out.len() > header.len() {
                out.push('\n');
            }
            out.push_str(&line);
        }
        if out.len() == header.len() {
            return None;
        }
        out.push_str(footer);
        Some(out)
    }

    pub(crate) fn strip_recent_files_from_text(text: &str) -> Option<String> {
        let mut cur = text.to_string();
        let mut changed = false;
        while let Some(start) = cur.find(RECENT_FILES_HEADER) {
            let search_from = start + RECENT_FILES_HEADER.len();
            let Some(end_rel) = cur[search_from..].find("</recent_files>") else {
                break;
            };
            let end = search_from + end_rel + "</recent_files>".len();
            let before = cur[..start].trim_end_matches(['\r', '\n']);
            let after = cur[end..].trim_start_matches(['\r', '\n']);
            cur = match (before.is_empty(), after.is_empty()) {
                (true, true) => String::new(),
                (false, true) => before.to_string(),
                (true, false) => after.to_string(),
                (false, false) => format!("{before}\n\n{after}"),
            };
            changed = true;
        }
        changed.then_some(cur)
    }

    pub(crate) fn strip_recent_files_from_messages(messages: &[mehh_ai::Message]) -> Vec<mehh_ai::Message> {
        messages
            .iter()
            .map(|m| match m {
                mehh_ai::Message::User(u) => {
                    let mut cloned = u.clone();
                    match cloned.content {
                        mehh_ai::UserContent::Text(ref mut t) => {
                            if let Some(stripped) = strip_recent_files_from_text(t) {
                                *t = stripped;
                            }
                        }
                        mehh_ai::UserContent::Blocks(ref mut blocks) => {
                            for b in blocks.iter_mut() {
                                if let mehh_ai::UserContentBlock::Text(tc) = b {
                                    if let Some(stripped) = strip_recent_files_from_text(&tc.text) {
                                        tc.text = stripped;
                                    }
                                }
                            }
                            blocks.retain(|b| match b {
                                mehh_ai::UserContentBlock::Text(tc) => !tc.text.trim().is_empty(),
                                _ => true,
                            });
                        }
                    }
                    mehh_ai::Message::User(cloned)
                }
                mehh_ai::Message::ToolResult(tr) => {
                    let mut cloned = tr.clone();
                    for b in cloned.content.iter_mut() {
                        if let mehh_ai::ToolResultContentBlock::Text(tc) = b {
                            if let Some(stripped) = strip_recent_files_from_text(&tc.text) {
                                tc.text = stripped;
                            }
                        }
                    }
                    mehh_ai::Message::ToolResult(cloned)
                }
                other => other.clone(),
            })
            .collect()
    }
}

pub(crate) fn extract_transcript_intents(messages: &[Message]) -> Vec<String> {
    let mut intents = Vec::new();
    for msg in messages.iter().rev() {
        if intents.len() >= 12 {
            break;
        }
        match msg {
            Message::User(u) => {
                let text = match &u.content {
                    UserContent::Text(t) => t.clone(),
                    UserContent::Blocks(blocks) => blocks
                        .iter()
                        .filter_map(|b| match b {
                            mehh_ai::UserContentBlock::Text(tc) => Some(tc.text.as_str()),
                            mehh_ai::UserContentBlock::Image(_) => None,
                        })
                        .collect::<Vec<_>>()
                        .join(" "),
                };
                let clipped = mehh_ai::truncate_utf8_with_ellipsis(text.trim().to_string(), 200);
                if !clipped.is_empty() {
                    intents.push(format!("user: {clipped}"));
                }
            }
            Message::Assistant(a) => {
                let calls: Vec<String> = a
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        mehh_ai::AssistantContentBlock::ToolCall(tc) => Some(tc.name.clone()),
                        _ => None,
                    })
                    .collect();
                if !calls.is_empty() {
                    intents.push(format!("assistant_tools: {}", calls.join(", ")));
                }
            }
            Message::System(_) | Message::ToolResult(_) => {}
        }
    }
    intents.reverse();
    intents
}

use anyhow::Result;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tokio_util::sync::CancellationToken;

use mehh_agent::AgentTool;
use mehh_ai::{
    default_http_client, now_ms, AnthropicProvider, FauxProvider, LlmProvider, Message, Model,
    OpenAiCompletionsProvider, OpenAiResponsesProvider, ThinkingLevel, UserContent, UserMessage,
};

use crate::auth::resolve_api_key_async;
use crate::prompt_templates::PromptTemplate;
use crate::session::SessionManager;
use crate::settings::Settings;
use crate::skills::Skill;
use crate::subagent_control::{SubagentControl, DEFAULT_MAX_CONCURRENT_SUBAGENTS};
use crate::tool_search::DeferredToolCatalog;

/// Returns true when `messages` is a clean turn-0 overflow (`[User, Assistant]`)
/// with no completed turns, tool executions, or drained queue messages.
pub fn can_retry_overflow_from_scratch(messages: &[Message]) -> bool {
    messages.len() == 2
        && matches!(messages[0], Message::User(_))
        && matches!(messages[1], Message::Assistant(_))
}

/// Outcome of asynchronously refreshing provider credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeyRefreshOutcome {
    /// Explicit CLI `--api-key` or offline `faux` provider: caller must keep current session key.
    Skip,
    /// Dynamic lookup from auth store / environment / models config (`None` when absent/removed).
    Resolved(Option<String>),
}

/// RAII guard for `AgentSession::active_cancel`.
///
/// Unless disarmed, dropping the guard cancels its `CancellationToken` and
/// clears the `active_cancel` slot (if the slot was owned by this guard).
struct ActiveCancelGuard {
    slot: Arc<Mutex<Option<CancellationToken>>>,
    gen_slot: Arc<AtomicU64>,
    expected_gen: u64,
    token: CancellationToken,
    armed: bool,
}

impl ActiveCancelGuard {
    /// Installs a fresh token if `slot` is empty (armed), or borrows an existing
    /// outer token (unarmed so an inner call never clears an outer caller's token).
    fn acquire(
        slot: Arc<Mutex<Option<CancellationToken>>>,
        gen_slot: Arc<AtomicU64>,
    ) -> (CancellationToken, Self) {
        let mut guard = mehh_ai::lock_recover(&slot);
        if let Some(existing) = guard.as_ref() {
            let tok = existing.clone();
            let expected_gen = gen_slot.load(Ordering::Acquire);
            drop(guard);
            return (
                tok.clone(),
                Self {
                    slot,
                    gen_slot,
                    expected_gen,
                    token: tok,
                    armed: false,
                },
            );
        }
        let tok = CancellationToken::new();
        let expected_gen = gen_slot.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        *guard = Some(tok.clone());
        drop(guard);
        (
            tok.clone(),
            Self {
                slot,
                gen_slot,
                expected_gen,
                token: tok,
                armed: true,
            },
        )
    }

    /// Installs a fresh token into `slot` (armed), inheriting prior cancellation if a concurrent abort fired first.
    fn install_fresh(
        slot: Arc<Mutex<Option<CancellationToken>>>,
        gen_slot: Arc<AtomicU64>,
    ) -> (CancellationToken, Self) {
        let tok = CancellationToken::new();
        let expected_gen = {
            let mut guard = mehh_ai::lock_recover(&slot);
            if let Some(prev) = guard.as_ref() {
                if prev.is_cancelled() {
                    tok.cancel();
                } else {
                    prev.cancel();
                }
            }
            let next_gen = gen_slot.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
            *guard = Some(tok.clone());
            next_gen
        };
        (
            tok.clone(),
            Self {
                slot,
                gen_slot,
                expected_gen,
                token: tok,
                armed: true,
            },
        )
    }

    /// Replaces the tracked token after `prepare_prompt_content` installs a new loop token.
    fn set_token(&mut self, token: CancellationToken) {
        self.token = token;
        self.expected_gen = self.gen_slot.load(Ordering::Acquire);
        self.armed = true;
    }

    /// Clears the `active_cancel` slot (if armed and still owning the active generation)
    /// and disarms without cancelling the token.
    fn disarm_and_clear(&mut self) {
        if self.armed {
            self.armed = false;
            let mut guard = mehh_ai::lock_recover(&self.slot);
            if self.gen_slot.load(Ordering::Acquire) == self.expected_gen {
                *guard = None;
            }
        }
    }
}

impl Drop for ActiveCancelGuard {
    fn drop(&mut self) {
        if self.armed {
            self.token.cancel();
            let mut guard = mehh_ai::lock_recover(&self.slot);
            if self.gen_slot.load(Ordering::Acquire) == self.expected_gen {
                *guard = None;
            }
        }
    }
}

/// MCP tool count threshold at or above which `mcp__*` tools are deferred behind `tool_search`.
pub const DEFERRED_MCP_TOOL_COUNT_THRESHOLD: usize = 10;
/// Estimated MCP tool-definition token budget above which `mcp__*` tools are deferred behind `tool_search`.
pub const DEFERRED_MCP_TOOL_TOKEN_THRESHOLD: usize = 10_000;
/// Strict eager token budget cap for `alwaysLoadTools` exemptions when deferring.
pub const DEFERRED_MCP_ALWAYS_LOAD_TOKEN_CAP: usize = 5_000;

/// Per-tool / per-server deferral exemptions and overrides derived from `McpServerConfig`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpDeferralPolicy {
    pub force_defer_tools: std::collections::HashSet<String>,
    pub force_defer_servers: std::collections::HashSet<String>,
    pub force_eager_tools: std::collections::HashSet<String>,
    pub force_eager_servers: std::collections::HashSet<String>,
    pub always_load_tools: std::collections::HashSet<String>,
}

/// Startup options allowing CLI callers to skip unused default tool, skill, or prompt discovery.
#[derive(Debug, Clone, Default)]
pub struct SessionInitOptions {
    pub workflow: crate::workflow::Workflow,
    /// Keep print and JSON streaming independent of interactive job tracking.
    pub disable_shell_jobs: bool,
    pub skip_default_tools: bool,
    pub skip_skills: bool,
    pub skip_prompt_templates: bool,
    pub no_context_files: bool,
    pub custom_system_prompt: Option<String>,
    pub append_system_prompt: Option<String>,
    /// Pre-resolved worker `(Model, api_key)` reused from an existing `ModelRegistry`.
    /// `None` resolves from disk if `settings.worker_model` is set; `Some(None)` skips loading.
    pub worker_model_resolved: Option<Option<(Model, Option<String>)>>,
    /// When true, skips building `system_prompt` (and initial default `subagent` tool
    /// when `!skip_default_tools`) until `finish_bootstrap_system_prompt()`.
    pub defer_system_prompt: bool,
}

/// Optional lightweight auxiliary target (`auxiliary_model`) for summarization.
#[derive(Clone)]
pub struct AuxiliaryTarget {
    pub model: Model,
    pub provider: Arc<dyn LlmProvider>,
    pub api_key: Option<String>,
}

struct ReloadInputs {
    cwd: PathBuf,
    trusted: bool,
    models_file: Option<PathBuf>,
    auth_file: Option<PathBuf>,
    lead_provider: String,
    lead_api_key: Option<String>,
    has_explicit_api_key: bool,
    override_harness_profile: Option<crate::settings::HarnessProfile>,
    override_model: Option<String>,
    override_provider: Option<String>,
    override_worker_model: Option<String>,
    override_lead_turns: Option<usize>,
    override_theme: Option<String>,
    skip_skills: bool,
    skip_prompt_templates: bool,
    discover_context: bool,
    has_usage_ledger: bool,
}

struct PreparedReload {
    settings: Settings,
    global_l1_authority: crate::harness_policy::GlobalL1Authority,
    skills: Vec<Skill>,
    prompt_templates: Vec<PromptTemplate>,
    cached_context_files: Option<Vec<(PathBuf, String)>>,
    perm_store: crate::permissions::PermissionStore,
    worker_target: Option<(Model, Arc<dyn LlmProvider>, Option<String>)>,
    auxiliary_target: Option<AuxiliaryTarget>,
    model_registry: Option<crate::models_config::ModelRegistry>,
}

/// Cumulative byte/token savings from semantic shell compression, intent web_fetch,
/// hybrid `context_prune`, and epoch observation masking for the active session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ContextSavingsStats {
    pub raw_bytes_produced: u64,
    pub bytes_sent_to_context: u64,
}

impl ContextSavingsStats {
    pub fn record(&mut self, raw_bytes: usize, sent_bytes: usize) {
        self.raw_bytes_produced = self.raw_bytes_produced.saturating_add(raw_bytes as u64);
        self.bytes_sent_to_context = self.bytes_sent_to_context.saturating_add(sent_bytes as u64);
    }

    pub fn reset(&mut self) {
        self.raw_bytes_produced = 0;
        self.bytes_sent_to_context = 0;
    }

    pub fn saved_bytes(&self) -> u64 {
        self.raw_bytes_produced
            .saturating_sub(self.bytes_sent_to_context)
    }
}

/// High-level agent session that pairs conversation history, model configuration,
/// system prompt assembly, tools, skills, and prompt templates.
pub struct AgentSession {
    pub cwd: PathBuf,
    pub model: Model,
    pub provider: Arc<dyn LlmProvider>,
    pub session: SessionManager,
    pub settings: Settings,
    pub tools: Vec<Arc<dyn AgentTool>>,
    pub system_prompt: String,
    pub custom_system_prompt: Option<String>,
    pub append_system_prompt: Option<String>,
    pub api_key: Option<String>,
    has_explicit_api_key: bool,
    pub thinking_level: Option<ThinkingLevel>,
    pub thinking_explicitly_off: bool,
    pub skills: Vec<Skill>,
    pub(super) skills_handle: Arc<RwLock<Vec<Skill>>>,
    pub prompt_templates: Vec<PromptTemplate>,
    pub no_context_files: bool,
    cached_context_files: Option<Vec<(PathBuf, String)>>,
    pub cached_prompt_and_tools_tokens: usize,
    pub steering_queue: Arc<Mutex<mehh_agent::MessageQueue>>,
    pub follow_up_queue: Arc<Mutex<mehh_agent::MessageQueue>>,
    pub active_cancel: Arc<Mutex<Option<CancellationToken>>>,
    active_cancel_gen: Arc<AtomicU64>,
    #[cfg(test)]
    persist_gate: Option<(tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>)>,
    #[cfg(test)]
    pre_cancel_tx: Option<tokio::sync::oneshot::Sender<CancellationToken>>,
    pub scoped_models: Vec<Model>,
    pub trusted: bool,
    pub auth_file: Option<PathBuf>,
    pub models_file: Option<PathBuf>,
    dynamic_tools: Arc<RwLock<Vec<Arc<dyn AgentTool>>>>,
    deferred_catalog: Option<Arc<DeferredToolCatalog>>,
    eager_builtin_source: Vec<Arc<dyn AgentTool>>,
    visible_mcp_tools: Vec<Arc<dyn AgentTool>>,
    deferred_builtin_tools: Vec<Arc<dyn AgentTool>>,
    deferred_mcp_tools: Vec<Arc<dyn AgentTool>>,
    mcp_deferral_policy: McpDeferralPolicy,
    pub inspection_manager: Arc<crate::tool_inspection::ToolInspectionManager>,
    /// Shared with `before_tool_call` and the subagent interceptor so `set_approval_handler`
    /// takes effect dynamically across active hooks.
    approval_handler_slot: crate::tool_inspection::ApprovalHandlerSlot,
    /// Credential cache shared across `SubagentTool` runs and invalidated on key/model changes.
    subagent_api_key_cache: crate::subagent::ApiKeyCache,
    /// Tracks whether this session was initialized with default tools (including web tools).
    initial_web_tools_eligible: bool,
    pub todo_state: Arc<tokio::sync::RwLock<crate::todo::TodoState>>,
    pub context_prune_state: Arc<Mutex<crate::context_prune::ContextPruneState>>,
    pub(super) context_savings: Arc<Mutex<ContextSavingsStats>>,
    pub(super) moim_file_cache: Arc<Mutex<crate::todo::MoimFileCache>>,
    pub(super) recent_files: Arc<Mutex<RecentFilesTracker>>,
    pub skills_dirty: Arc<AtomicBool>,
    pub lead_worker: Arc<Mutex<crate::lead_worker::LeadWorkerManager>>,
    auxiliary_target: Arc<RwLock<Option<AuxiliaryTarget>>>,
    pub subagent_control: Arc<SubagentControl>,
    /// Custom child toolset set by CLI (`--tools subagent`); preserved across
    /// `refresh_subagent_tool_only` (e.g. `set_tools`, `sync_mcp_tools`, `reload`).
    subagent_child_tools: Option<Vec<Arc<dyn AgentTool>>>,
    /// Tool reload filter recorded by `set_tools` or `set_tools_with_filter`
    /// so `reload()` preserves CLI `--tools` / `--exclude-tools` / `--no-tools` intent
    /// without freezing startup `web.enabled` state.
    tool_reload_filter: Option<ToolReloadFilter>,
    /// Tool reload filter recorded by `set_subagent_with_child_tools` or
    /// `set_subagent_with_child_tools_and_filter`.
    subagent_reload_filter: Option<ToolReloadFilter>,
    /// Session-scoped transactional file undo history shared across write/edit/apply_patch/undo_edit.
    pub undo_store: Arc<mehh_tools::EditUndoStore>,
    /// Shared active session directory (`--session-dir` or default cwd session dir), refreshed on session switch.
    active_session_dir: Arc<RwLock<Option<PathBuf>>>,
    shell_jobs: Arc<mehh_tools::ShellJobs>,
    shell_jobs_enabled: bool,
    spill_registry_slot: Arc<RwLock<Option<Arc<mehh_tools::SessionSpillRegistry>>>>,
    /// Shared runtime sandbox policy/network configuration across tools, MCP, and subagents.
    pub sandbox_config: mehh_tools::SharedSandboxConfig,
    /// Session-scoped allowlist proxy pool reused across shell executions.
    proxy_pool: Arc<mehh_sandbox::ProxyPool>,
    /// Append-only JSONL security audit log for tool executions, blocks, violations, and redactions.
    pub audit_log: Arc<crate::audit::SecurityAuditLog>,
    /// Extra domain allowlist entries granted interactively during the current session (trusted only).
    session_allowed_domains: Vec<String>,
    /// Domains explicitly revoked via `/sandbox deny` during the current session.
    session_denied_domains: Vec<String>,
    /// True when `/sandbox allow` promoted network mode from `Off` to `Allowlist` for this session.
    network_auto_promoted_by_session: bool,
    /// True when an explicit `NetworkMode::Off` override suppresses CLI domain auto-promotion.
    cli_network_suppressed: bool,
    /// CLI sandbox overrides applied on top of disk settings across `/sandbox`, `/settings`, and `reload()`.
    cli_sandbox_overrides: CliSandboxOverrides,
    /// Ephemeral `/sandbox` policy/network/strict overrides cleared on session switch.
    session_sandbox_overrides: SessionSandboxOverrides,
    /// Monotonic sandbox ratchet populated across `reload()` without mutating `self.settings` or leaking CLI/session overrides.
    reload_sandbox_ratchet: ReloadSandboxRatchet,
    /// Mirrors whether effective `NetworkMode::Off` came from an explicit policy/setting vs implicit default.
    sandbox_explicit_network_off: Arc<std::sync::atomic::AtomicBool>,
    /// CLI session overrides (permission mode, worker model, lead turns, theme, skip flags) preserved across `reload()`.
    pub cli_session_overrides: CliSessionOverrides,
    pub(crate) workflow: crate::workflow::Workflow,
    pub(crate) workflow_config: Option<crate::workflow::WorkflowConfig>,
    pub(crate) workflow_name: Option<String>,
    pub(crate) review_state: Arc<Mutex<crate::workflow::review::ReviewState>>,
    pub(crate) review_tool: Mutex<std::sync::Weak<crate::subagent::SubagentTool>>,
    pub(crate) review_targets: Option<(Model, Model)>,
    pub(crate) configured_review_targets: Option<(Model, Model)>,
    pub survey: bool,
    global_l1_authority: Option<crate::harness_policy::GlobalL1Authority>,
    session_policy: crate::harness_policy::SessionHarnessPolicy,
    turn_policy: Arc<Mutex<crate::harness_policy::TurnHarnessPolicy>>,
    system_prompt_deferred: bool,
    deferred_default_subagent: bool,
    #[cfg(test)]
    subagent_build_count: std::sync::atomic::AtomicUsize,
    /// UTC date (`YYYY-MM-DD`) pinned at session creation/switch for prompt cache stability.
    session_date: String,
    /// Non-fatal warnings recorded during the most recent prompt turn (e.g. proactive compaction failure).
    pub(crate) pending_warnings: Vec<String>,
    finish_verify_warnings: Arc<std::sync::Mutex<Vec<String>>>,
    pub verification: Arc<Mutex<crate::verification_state::VerificationState>>,
    /// Sliding-window semantic failure tracker (Task 16). Observed passively for
    /// both profiles; intervenes only under Guided `SemanticNudge`.
    semantic_anti_loop: Arc<Mutex<crate::tool_inspection::SemanticAntiLoop>>,
    /// Optional provider-boundary usage ledger shared across parent, compaction, auxiliary, and subagents.
    usage_ledger: Arc<RwLock<Option<Arc<crate::usage_ledger::SessionUsageLedger>>>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SessionSandboxOverrides {
    policy: Option<mehh_sandbox::SandboxPolicy>,
    network: Option<mehh_sandbox::NetworkMode>,
    strict: Option<bool>,
    backend: Option<mehh_sandbox::SandboxBackendPreference>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ReloadSandboxRatchet {
    max_policy: Option<mehh_sandbox::SandboxPolicy>,
    max_network: Option<mehh_sandbox::NetworkMode>,
    implicit_network_off: bool,
    strict: bool,
    redact_secrets: bool,
    audit_log: bool,
    min_backend: Option<mehh_sandbox::SandboxBackendPreference>,
    max_allowed_domains: Option<Vec<String>>,
    min_denied_domains: Vec<String>,
    max_writable_roots: Option<Vec<PathBuf>>,
}

fn stricter_network(a: mehh_sandbox::NetworkMode, b: mehh_sandbox::NetworkMode) -> mehh_sandbox::NetworkMode {
    if a.strictness_rank() <= b.strictness_rank() {
        a
    } else {
        b
    }
}

/// CLI sandbox flag overrides preserved independently from persisted `settings.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliSandboxOverrides {
    pub policy: Option<mehh_sandbox::SandboxPolicy>,
    pub network: Option<mehh_sandbox::NetworkMode>,
    pub allowed_domains: Vec<String>,
    pub strict: Option<bool>,
    pub backend: Option<mehh_sandbox::SandboxBackendPreference>,
}

/// CLI session flag overrides preserved independently from persisted `settings.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliSessionOverrides {
    pub permission_mode: Option<crate::tool_inspection::PermissionMode>,
    pub default_permission_mode: Option<crate::tool_inspection::PermissionMode>,
    pub harness_profile: Option<crate::settings::HarnessProfile>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub worker_model: Option<String>,
    pub lead_turns: Option<usize>,
    pub theme: Option<String>,
    pub skip_skills: bool,
    pub skip_prompt_templates: bool,
    pub no_approve: bool,
    pub no_session: bool,
    pub no_themes: bool,
}

/// CLI tool selection filter preserved independently from the startup resolved tool list
/// so `reload()` can toggle settings-gated tools (e.g. `web_search`/`web_fetch`) while
/// still honoring `--no-tools`, `--no-builtin-tools`, `--tools`, and `--exclude-tools`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliToolFilter {
    pub no_builtin: bool,
    pub include: Option<std::collections::HashSet<String>>,
    pub exclude: std::collections::HashSet<String>,
}

impl CliToolFilter {
    pub fn allows_tool(&self, name: &str) -> bool {
        if (self.no_builtin && !is_mcp_tool_name(name)) || self.exclude.contains(name) {
            return false;
        }
        self.include.as_ref().is_none_or(|inc| inc.contains(name))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ToolReloadFilter {
    /// Direct `set_tools(...)` / `set_subagent_with_child_tools(...)` call without CLI filter metadata.
    Allowlist(std::collections::HashSet<String>),
    /// CLI `--no-tools` / `--no-builtin-tools` / `--tools` / `--exclude-tools` intent.
    Cli(CliToolFilter),
}

impl ToolReloadFilter {
    fn allows_web_tool(&self, name: &str) -> bool {
        match self {
            Self::Allowlist(set) => set.contains(name),
            Self::Cli(filter) => filter.allows_tool(name),
        }
    }
}

/// Resolves the credential that a cross-provider subagent worker must use.
/// This must never fall back to the Lead key: at turn zero `active_api_key()`
/// is the Lead key even when the worker model uses a different provider.
fn subagent_api_key(
    manager: &crate::lead_worker::LeadWorkerManager,
    api_key: &Option<String>,
    worker_provider: &str,
    session_provider: &str,
) -> Option<String> {
    if worker_provider.eq_ignore_ascii_case(session_provider) {
        api_key.clone()
    } else {
        manager.worker_api_key.clone()
    }
}

/// Normalizes a requested thinking level against `model`'s capability profile.
/// Returns `(effective_ui_level, send_explicit_off_to_provider)`.
pub fn normalize_thinking_for_model(
    model: &Model,
    requested: Option<ThinkingLevel>,
    explicitly_off: bool,
) -> (Option<ThinkingLevel>, bool) {
    let profile = mehh_ai::model_thinking_profile(model);
    if !profile.supported {
        return (None, false);
    }

    if requested == Some(ThinkingLevel::Off) || (requested.is_none() && explicitly_off) {
        if profile.can_disable {
            return (None, model.reasoning);
        }
        return (
            if profile.default_level == ThinkingLevel::Off {
                None
            } else {
                Some(profile.default_level)
            },
            false,
        );
    }

    if let Some(lvl) = requested {
        if model.provider.eq_ignore_ascii_case("faux") || profile.levels.contains(&lvl) {
            return (Some(lvl), false);
        }
        let mapped = match lvl {
            ThinkingLevel::Max | ThinkingLevel::Xhigh => {
                if profile.levels.contains(&ThinkingLevel::High) {
                    ThinkingLevel::High
                } else {
                    profile.default_level
                }
            }
            ThinkingLevel::Minimal => {
                if profile.levels.contains(&ThinkingLevel::Low) {
                    ThinkingLevel::Low
                } else {
                    profile.default_level
                }
            }
            _ => profile.default_level,
        };
        return (
            if mapped == ThinkingLevel::Off {
                None
            } else {
                Some(mapped)
            },
            false,
        );
    }

    (
        if profile.default_level == ThinkingLevel::Off {
            None
        } else {
            Some(profile.default_level)
        },
        false,
    )
}

impl AgentSession {
    /// Creates a new agent session assuming project trust (`trusted = true` for existing callers/tests).
    /// CLI and untrusted entrypoints should call [`AgentSession::new_with_trust`].
    pub fn new(
        cwd: PathBuf,
        model: Model,
        provider: Arc<dyn LlmProvider>,
        session: SessionManager,
        settings: Settings,
    ) -> Self {
        Self::new_with_trust(cwd, model, provider, session, settings, true)
    }

    /// Creates a new agent session loading repo-local skills and prompt templates only when `trusted` is true.
    pub fn new_with_trust(
        cwd: PathBuf,
        model: Model,
        provider: Arc<dyn LlmProvider>,
        session: SessionManager,
        settings: Settings,
        trusted: bool,
    ) -> Self {
        Self::new_with_options(
            cwd,
            model,
            provider,
            session,
            settings,
            trusted,
            SessionInitOptions::default(),
        )
    }

    /// Creates a new agent session with explicit startup options to avoid redundant tool,
    /// skill, prompt template, or context-file work that CLI flags will immediately override.
    pub fn new_with_options(
        cwd: PathBuf,
        model: Model,
        provider: Arc<dyn LlmProvider>,
        session: SessionManager,
        settings: Settings,
        trusted: bool,
        options: SessionInitOptions,
    ) -> Self {
        let skills = if options.skip_skills {
            Vec::new()
        } else {
            crate::skills::load_skills_with_trust(&cwd, trusted)
        };
        let prompt_templates = if options.skip_prompt_templates {
            Vec::new()
        } else {
            crate::prompt_templates::load_prompt_templates_with_trust(&cwd, trusted)
        };

        let thinking_explicitly_off = settings.default_thinking_level == Some(ThinkingLevel::Off);
        let thinking_level = match settings.default_thinking_level {
            Some(ThinkingLevel::Off) => None,
            other => other,
        };
        let default_mode = if model.provider == "faux" || model.api == "faux" {
            crate::tool_inspection::PermissionMode::Auto
        } else {
            crate::tool_inspection::PermissionMode::SmartApprove
        };
        let permission_mode = settings.permission_mode.unwrap_or(default_mode);
        let perm_store = crate::permissions::PermissionStore::load_fail_closed(&cwd, trusted);
        let inspection_manager = Arc::new(
            crate::tool_inspection::ToolInspectionManager::new_with_store(
                permission_mode,
                cwd.clone(),
                perm_store,
            ),
        );

        let mut startup_registry: Option<crate::models_config::ModelRegistry> = None;
        let (worker_model, worker_provider, worker_api_key) = match options.worker_model_resolved {
            Some(Some((m, key))) => {
                let p = Self::default_provider_for_model(&m);
                (Some(m), Some(p), key)
            }
            Some(None) => (None, None, None),
            None => {
                if let Some(ref wm) = settings.worker_model {
                    if let Ok((reg, _)) =
                        crate::models_config::ModelRegistry::load_with_discovered_or_default(
                            None, None,
                        )
                    {
                        let res = if let Some((m, key)) =
                            Self::resolve_worker_model_from_registry(wm, &reg)
                        {
                            let p = Self::default_provider_for_model(&m);
                            (Some(m), Some(p), key)
                        } else {
                            (None, None, None)
                        };
                        startup_registry = Some(reg);
                        res
                    } else {
                        (None, None, None)
                    }
                } else {
                    (None, None, None)
                }
            }
        };

        let auxiliary_target = if let Some(ref aux_spec) = settings.auxiliary_model {
            let reg = match startup_registry {
                Some(ref r) => Some(r),
                None => {
                    if let Ok((r, _)) =
                        crate::models_config::ModelRegistry::load_with_discovered_or_default(
                            None, None,
                        )
                    {
                        startup_registry = Some(r);
                    }
                    startup_registry.as_ref()
                }
            };
            reg.and_then(|r| {
                Self::resolve_auxiliary_from_registry(
                    aux_spec,
                    r,
                    &model.provider,
                    &None,
                    false,
                    None,
                )
                .ok()
                .flatten()
            })
        } else {
            None
        };

        let mut lw_mgr = crate::lead_worker::LeadWorkerManager::new(
            model.clone(),
            provider.clone(),
            worker_model,
            worker_provider,
            settings.lead_turns.unwrap_or(1),
        );
        lw_mgr.sticky = settings.sticky_lead_worker.unwrap_or(true);
        lw_mgr.set_worker_api_key(worker_api_key);
        let lead_worker = Arc::new(Mutex::new(lw_mgr));

        let subagent_control = Arc::new(SubagentControl::new(DEFAULT_MAX_CONCURRENT_SUBAGENTS));
        let todo_state = Arc::new(tokio::sync::RwLock::new(crate::todo::TodoState::default()));
        let context_prune_state =
            Arc::new(Mutex::new(crate::context_prune::ContextPruneState::default()));
        let context_savings = Arc::new(Mutex::new(ContextSavingsStats::default()));
        let moim_file_cache = Arc::new(Mutex::new(crate::todo::MoimFileCache::new()));
        let recent_files = Arc::new(Mutex::new(RecentFilesTracker::default()));
        let skills_dirty = Arc::new(AtomicBool::new(false));
        let initial_session_dir = session
            .file_path()
            .and_then(|p| p.parent())
            .map(std::path::Path::to_path_buf);
        let active_session_dir = Arc::new(RwLock::new(initial_session_dir));
        let initial_spill = new_session_spill_registry(session.session_id(), &cwd);
        let spill_registry_slot = Arc::new(RwLock::new(initial_spill));
        let undo_store = Arc::new(mehh_tools::EditUndoStore::new());
        inspection_manager.set_undo_store(undo_store.clone());
        let approval_handler_slot = Arc::new(RwLock::new(None));
        let subagent_api_key_cache: crate::subagent::ApiKeyCache =
            Arc::new(Mutex::new(std::collections::HashMap::new()));
        let initial_sb = settings.to_sandbox_config(&cwd, trusted);
        let sandbox_config: mehh_tools::SharedSandboxConfig =
            Arc::new(RwLock::new(initial_sb.clone()));
        let explicit_net_off = !trusted
            || settings.sandbox.as_ref().and_then(|s| s.network)
                == Some(mehh_sandbox::NetworkMode::Off);
        let sandbox_explicit_network_off =
            Arc::new(std::sync::atomic::AtomicBool::new(explicit_net_off));
        inspection_manager.set_sandbox_web_guard(
            sandbox_config.clone(),
            trusted,
            explicit_net_off,
        );
        let audit_log = Arc::new(crate::audit::SecurityAuditLog::new(
            session.session_id().to_string(),
            initial_sb.audit_log,
        ));
        let proxy_pool = Arc::new(mehh_sandbox::ProxyPool::new());

        let auxiliary_target = Arc::new(RwLock::new(auxiliary_target));
        let usage_ledger = Arc::new(RwLock::new(None));
        let auto_classifier_enabled = settings.auto_mode_classifier.unwrap_or(false);
        inspection_manager.set_auto_mode_classifier_enabled(auto_classifier_enabled);
        inspection_manager.set_auto_mode_classifier(Some(Arc::new(
            LlmAutoModeClassifier::new(Arc::clone(&auxiliary_target), Arc::clone(&usage_ledger)),
        )));
        let skills_handle = Arc::new(RwLock::new(skills.clone()));
        let initial_raw_profile = settings.harness_profile.unwrap_or_default();
        let initial_session_policy = crate::harness_policy::SessionHarnessPolicy::resolve(
            initial_raw_profile,
            &model,
            &CliToolFilter::default(),
        );
        let initial_ceiling = crate::harness_policy::l1_ceiling(
            initial_raw_profile,
            settings.auto_verify,
            model.tier,
            None,
        );
        let initial_turn_policy = crate::harness_policy::TurnHarnessPolicy::resolve(
            initial_raw_profile,
            &model,
            settings.auto_verify,
            initial_ceiling,
        );
        let mut agent = Self {
            cwd,
            model,
            provider,
            session,
            settings,
            tools: Vec::new(),
            system_prompt: String::new(),
            custom_system_prompt: options.custom_system_prompt,
            append_system_prompt: options.append_system_prompt,
            api_key: None,
            has_explicit_api_key: false,
            thinking_level,
            thinking_explicitly_off,
            skills,
            skills_handle,
            prompt_templates,
            no_context_files: options.no_context_files,
            cached_context_files: None,
            cached_prompt_and_tools_tokens: 0,
            steering_queue: Arc::new(Mutex::new(mehh_agent::MessageQueue::default())),
            follow_up_queue: Arc::new(Mutex::new(mehh_agent::MessageQueue::default())),
            active_cancel: Arc::new(Mutex::new(None)),
            active_cancel_gen: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            persist_gate: None,
            #[cfg(test)]
            pre_cancel_tx: None,
            scoped_models: Vec::new(),
            trusted,
            auth_file: None,
            models_file: None,
            dynamic_tools: Arc::new(RwLock::new(Vec::new())),
            deferred_catalog: None,
            eager_builtin_source: Vec::new(),
            visible_mcp_tools: Vec::new(),
            deferred_builtin_tools: Vec::new(),
            deferred_mcp_tools: Vec::new(),
            mcp_deferral_policy: McpDeferralPolicy::default(),
            inspection_manager,
            approval_handler_slot,
            subagent_api_key_cache,
            initial_web_tools_eligible: !options.skip_default_tools,
            todo_state,
            context_prune_state,
            context_savings,
            moim_file_cache,
            recent_files,
            skills_dirty,
            lead_worker,
            auxiliary_target,
            subagent_control,
            subagent_child_tools: None,
            tool_reload_filter: None,
            subagent_reload_filter: None,
            undo_store,
            active_session_dir,
            shell_jobs: Arc::default(),
            shell_jobs_enabled: !options.disable_shell_jobs,
            spill_registry_slot,
            sandbox_config,
            proxy_pool,
            audit_log,
            session_allowed_domains: Vec::new(),
            session_denied_domains: Vec::new(),
            network_auto_promoted_by_session: false,
            cli_network_suppressed: false,
            cli_sandbox_overrides: CliSandboxOverrides::default(),
            session_sandbox_overrides: SessionSandboxOverrides::default(),
            reload_sandbox_ratchet: ReloadSandboxRatchet::default(),
            sandbox_explicit_network_off,
            cli_session_overrides: CliSessionOverrides {
                skip_skills: options.skip_skills,
                skip_prompt_templates: options.skip_prompt_templates,
                ..CliSessionOverrides::default()
            },
            global_l1_authority: None,
            workflow: options.workflow,
            workflow_config: None,
            workflow_name: None,
            review_state: Default::default(),
            review_tool: Default::default(),
            review_targets: None,
            configured_review_targets: None,
            survey: false,
            session_policy: initial_session_policy,
            turn_policy: Arc::new(Mutex::new(initial_turn_policy)),
            system_prompt_deferred: options.defer_system_prompt,
            deferred_default_subagent: options.defer_system_prompt && !options.skip_default_tools,
            #[cfg(test)]
            subagent_build_count: std::sync::atomic::AtomicUsize::new(0),
            session_date: crate::system_prompt::current_utc_date(),
            pending_warnings: Vec::new(),
            finish_verify_warnings: Arc::new(std::sync::Mutex::new(Vec::new())),
            verification: Arc::default(),
            semantic_anti_loop: Arc::new(Mutex::new(
                crate::tool_inspection::SemanticAntiLoop::new(8, 3, 5),
            )),
            usage_ledger,
        };

        if !options.skip_default_tools {
            let mut base_tools = mehh_tools::create_coding_tools_with_options(
                agent.cwd.clone(),
                agent.tool_runtime_options(),
            );
            if !options.defer_system_prompt {
                let subagent = agent.build_subagent_tool(base_tools.clone());
                base_tools.push(subagent);
            }
            base_tools.push(Arc::new(crate::todo::TodoTool::new(agent.todo_state.clone())));
            base_tools.push(Arc::new(crate::context_prune::ContextPruneTool::new(
                agent.context_prune_state.clone(),
            )));
            base_tools.push(agent.build_session_search_tool());
            base_tools.push(agent.build_memory_skill_tool());
            if !options.skip_skills {
                base_tools.push(agent.build_load_skill_tool());
            }
            agent.eager_builtin_source = base_tools;
            agent.rebuild_tool_exposure();
        }
        agent.rebuild_system_prompt_if_ready();
        agent
    }

    /// Resolves `(worker_model, worker_api_key)` using an already-loaded `ModelRegistry`.
    pub fn resolve_worker_model_from_registry(
        worker_spec: &str,
        reg: &crate::models_config::ModelRegistry,
    ) -> Option<(Model, Option<String>)> {
        let m = reg.resolve_or_infer_known_family(worker_spec, None)?;
        let key = if m.provider == "faux" || m.api == "faux" {
            None
        } else {
            crate::auth::resolve_api_key(&m.provider, None, None)
                .or_else(|| reg.provider_api_key(&m.provider).map(str::to_string))
        };
        Some((m, key))
    }

    /// Returns a cloned snapshot of the current runtime sandbox configuration.
    pub fn sandbox_config_snapshot(&self) -> mehh_sandbox::SandboxConfig {
        mehh_ai::read_recover(&self.sandbox_config).clone()
    }

    /// Non-blocking sandbox config read for interactive TUI rendering.
    pub fn try_sandbox_config(&self) -> Option<mehh_sandbox::SandboxConfig> {
        self.sandbox_config.try_read().ok().map(|g| g.clone())
    }

    /// Returns the fail-closed path boundary policy for built-in file tools.
    pub fn path_policy(&self) -> mehh_tools::core::context::PathPolicy {
        if self.trusted {
            mehh_tools::core::context::PathPolicy::Unrestricted
        } else {
            mehh_tools::core::context::PathPolicy::WorkspaceOnly(vec![self.cwd.clone()])
        }
    }

    pub fn shell_jobs(&self) -> &mehh_tools::ShellJobs {
        &self.shell_jobs
    }

    /// Builds [`mehh_tools::ToolRuntimeOptions`] wired to this session's live sandbox & policy handles.
    pub fn tool_runtime_options(&self) -> mehh_tools::ToolRuntimeOptions {
        let web_config = self
            .settings
            .to_web_config()
            .with_url_policy_checker(self.inspection_manager.clone());
        mehh_tools::ToolRuntimeOptions {
            repo_map_query: self.code_guidance() || mehh_tools::analyze::repo_map_query_enabled(),
            web: web_config,
            undo_store: self.undo_store.clone(),
            sandbox_config: self.sandbox_config.clone(),
            sandbox_explicit_network_off: self.sandbox_explicit_network_off.clone(),
            path_policy: self.path_policy(),
            proxy_pool: self.proxy_pool.clone(),
            shell_jobs: self.shell_jobs_enabled.then(|| self.shell_jobs.clone()),
            spill_registry: mehh_ai::read_recover(&self.spill_registry_slot).clone(),
            spill_hint: self.compute_spill_hint(),
        }
    }

    pub fn compute_spill_hint(&self) -> mehh_tools::SpillAccessHint {
        if self.tools.iter().any(|t| t.name() == "session_search") {
            return mehh_tools::SpillAccessHint::EagerSessionSearch;
        }
        let has_deferred_search = self.deferred_catalog.as_ref().is_some_and(|c| {
            let (found, _) = c.lookup_by_names(&["session_search".to_string()]);
            !found.is_empty()
        }) && self
            .tools
            .iter()
            .any(|t| t.name() == "call_deferred_tool");
        if has_deferred_search {
            return mehh_tools::SpillAccessHint::DeferredSessionSearch;
        }
        if self.tools.iter().any(|t| t.name() == "read")
            && self
                .path_policy()
                .validate(&mehh_tools::web::output::spill_dir())
                .is_ok()
        {
            return mehh_tools::SpillAccessHint::DirectPathOnly;
        }
        mehh_tools::SpillAccessHint::Disabled
    }

    pub(super) fn sync_spill_hint(&self) {
        if let Some(reg) = mehh_ai::read_recover(&self.spill_registry_slot).as_ref() {
            reg.set_access_hint(Some(self.compute_spill_hint()));
        }
    }

    fn rotate_spill_registry(&mut self) {
        self.shell_jobs.cancel_all();
        self.shell_jobs = Arc::default();
        let old = mehh_ai::write_recover(&self.spill_registry_slot).take();
        if let Some(prev) = old {
            prev.revoke();
        }
        let next = new_session_spill_registry(self.session.session_id(), &self.cwd);
        *mehh_ai::write_recover(&self.spill_registry_slot) = next;
        self.sync_spill_hint();

        let opts = self.tool_runtime_options();
        let mut names = Vec::new();
        for tool in self
            .eager_builtin_source
            .iter()
            .chain(self.deferred_builtin_tools.iter())
            .chain(self.tools.iter())
        {
            let name = tool.name();
            if mehh_execpolicy::is_shell_tool(name) && !names.iter().any(|n: &String| n == name) {
                names.push(name.to_string());
            }
        }
        if !names.is_empty() {
            let fresh = mehh_tools::select_coding_tools_with_options(
                self.cwd.clone(),
                Some(&names),
                &[],
                opts,
            )
            .unwrap_or_default();
            let replace_or_drop = |list: &mut Vec<Arc<dyn AgentTool>>| {
                list.retain_mut(|tool| {
                    if !mehh_execpolicy::is_shell_tool(tool.name()) {
                        return true;
                    }
                    if let Some(replacement) = fresh.iter().find(|f| f.name() == tool.name()) {
                        *tool = Arc::clone(replacement);
                        true
                    } else {
                        false
                    }
                });
            };
            replace_or_drop(&mut self.eager_builtin_source);
            replace_or_drop(&mut self.deferred_builtin_tools);
            replace_or_drop(&mut self.tools);
            if let Some(ref catalog) = self.deferred_catalog {
                for replacement in &fresh {
                    catalog.replace_tool(Arc::clone(replacement));
                }
                if fresh.len() < names.len() {
                    self.rebuild_tool_exposure_inner(false);
                }
            }
        }
    }

    /// Returns the session-scoped sandbox allowlist proxy pool.
    pub fn proxy_pool(&self) -> Arc<mehh_sandbox::ProxyPool> {
        self.proxy_pool.clone()
    }

    /// Returns the shared flag indicating whether effective `NetworkMode::Off` is explicit.
    pub fn sandbox_explicit_network_off(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.sandbox_explicit_network_off.clone()
    }

    /// Returns `(sandbox_config, explicit_network_off)` so interactive MCP dirty-checks
    /// detect explicit `network=off` toggles even when `SandboxConfig.network` stays `Off`.
    pub fn sandbox_mcp_state_snapshot(&self) -> (mehh_sandbox::SandboxConfig, bool) {
        (
            self.sandbox_config_snapshot(),
            self.sandbox_explicit_network_off
                .load(std::sync::atomic::Ordering::Acquire),
        )
    }

    fn apply_reload_sandbox_ratchet(
        &self,
        cfg: &mut mehh_sandbox::SandboxConfig,
        explicit_net_off: &mut bool,
    ) {
        if let Some(max_policy) = self.reload_sandbox_ratchet.max_policy {
            cfg.policy = cfg.policy.stricter(max_policy);
        }
        if let Some(max_network) = self.reload_sandbox_ratchet.max_network {
            if max_network.strictness_rank() < cfg.network.strictness_rank() {
                cfg.network = max_network;
                if max_network == mehh_sandbox::NetworkMode::Off {
                    *explicit_net_off =
                        *explicit_net_off || !self.reload_sandbox_ratchet.implicit_network_off;
                }
            } else if max_network == mehh_sandbox::NetworkMode::Off
                && cfg.network == mehh_sandbox::NetworkMode::Off
                && !self.reload_sandbox_ratchet.implicit_network_off
            {
                *explicit_net_off = true;
            }
        }
        if self.reload_sandbox_ratchet.strict {
            cfg.strict = true;
        }
        if self.reload_sandbox_ratchet.redact_secrets {
            cfg.redact_secrets = true;
        }
        if self.reload_sandbox_ratchet.audit_log {
            cfg.audit_log = true;
        }
        if let Some(min_backend) = self.reload_sandbox_ratchet.min_backend {
            cfg.backend = cfg.backend.stricter(min_backend);
        }
        if let Some(ref max_domains) = self.reload_sandbox_ratchet.max_allowed_domains {
            if cfg.network != mehh_sandbox::NetworkMode::Full {
                cfg.allowed_domains =
                    mehh_sandbox::intersect_domain_allowlists(max_domains, &cfg.allowed_domains);
            }
        }
        for denied in &self.reload_sandbox_ratchet.min_denied_domains {
            if !cfg
                .denied_domains
                .iter()
                .any(|d| d.eq_ignore_ascii_case(denied))
            {
                cfg.denied_domains.push(denied.clone());
            }
        }
        if let Some(ref max_roots) = self.reload_sandbox_ratchet.max_writable_roots {
            if cfg.policy != mehh_sandbox::SandboxPolicy::DangerFullAccess {
                let norm_max: Vec<PathBuf> = max_roots
                    .iter()
                    .map(|p| {
                        let canon = mehh_tools::core::context::canonicalize_lossy(p);
                        mehh_tools::core::context::normalize_path_for_comparison(&canon)
                    })
                    .collect();
                cfg.extra_writable_roots.retain(|r| {
                    let canon = mehh_tools::core::context::canonicalize_lossy(r);
                    let norm = mehh_tools::core::context::normalize_path_for_comparison(&canon);
                    norm_max.iter().any(|mr| norm.starts_with(mr))
                });
            }
        }
    }

    fn compute_base_sandbox_config(
        &self,
        apply_ratchet: bool,
        apply_cli_domain_auto_promotion: bool,
    ) -> (mehh_sandbox::SandboxConfig, bool) {
        let mut cfg = self.settings.to_sandbox_config(&self.cwd, self.trusted);
        if !self.trusted || self.cli_session_overrides.no_approve {
            cfg.policy = mehh_sandbox::SandboxPolicy::ReadOnly;
            cfg.network = mehh_sandbox::NetworkMode::Off;
            cfg.allowed_domains.clear();
            cfg.extra_writable_roots.clear();
            if self.reload_sandbox_ratchet.redact_secrets {
                cfg.redact_secrets = true;
            }
            if self.reload_sandbox_ratchet.audit_log {
                cfg.audit_log = true;
            }
            if self.cli_sandbox_overrides.strict == Some(true)
                || self.session_sandbox_overrides.strict == Some(true)
            {
                cfg.strict = true;
            }
            if apply_ratchet && self.reload_sandbox_ratchet.strict {
                cfg.strict = true;
            }
            if cfg.backend == mehh_sandbox::SandboxBackendPreference::None {
                cfg.backend = mehh_sandbox::SandboxBackendPreference::Auto;
            }
            if apply_ratchet {
                if let Some(min_backend) = self.reload_sandbox_ratchet.min_backend {
                    cfg.backend = cfg.backend.stricter(min_backend);
                }
            }
            return (cfg, true);
        }

        if let Some(policy) = self.cli_sandbox_overrides.policy {
            cfg.policy = policy;
        }
        if let Some(network) = self.cli_sandbox_overrides.network {
            cfg.network = network;
        }
        for dom in &self.cli_sandbox_overrides.allowed_domains {
            if !cfg.allowed_domains.iter().any(|d| d.eq_ignore_ascii_case(dom)) {
                cfg.allowed_domains.push(dom.clone());
            }
        }
        if let Some(strict) = self.cli_sandbox_overrides.strict {
            cfg.strict = strict;
        }
        if let Some(backend) = self.cli_sandbox_overrides.backend {
            cfg.backend = backend;
        }

        if apply_cli_domain_auto_promotion
            && !self.cli_sandbox_overrides.allowed_domains.is_empty()
            && !cfg.allowed_domains.is_empty()
            && self.cli_sandbox_overrides.network.is_none()
            && !self.cli_network_suppressed
            && cfg.network == mehh_sandbox::NetworkMode::Off
        {
            cfg.network = mehh_sandbox::NetworkMode::Allowlist;
        }

        let mut explicit_net_off = self.settings.sandbox.as_ref().and_then(|s| s.network)
            == Some(mehh_sandbox::NetworkMode::Off)
            || self.cli_sandbox_overrides.network == Some(mehh_sandbox::NetworkMode::Off);
        if apply_ratchet {
            self.apply_reload_sandbox_ratchet(&mut cfg, &mut explicit_net_off);
        }
        (cfg, explicit_net_off)
    }

    fn compute_effective_sandbox_config(&self) -> (mehh_sandbox::SandboxConfig, bool, bool) {
        if !self.trusted || self.cli_session_overrides.no_approve {
            let (cfg, explicit_net_off) = self.compute_base_sandbox_config(true, false);
            return (cfg, explicit_net_off, false);
        }

        let (mut cfg, mut explicit_net_off) = self.compute_base_sandbox_config(true, false);

        if let Some(policy) = self.session_sandbox_overrides.policy {
            cfg.policy = policy;
        }
        if let Some(network) = self.session_sandbox_overrides.network {
            cfg.network = network;
        }
        if let Some(strict) = self.session_sandbox_overrides.strict {
            cfg.strict = strict;
        }
        if let Some(backend) = self.session_sandbox_overrides.backend {
            cfg.backend = backend;
        }

        cfg.allowed_domains.retain(|d| {
            !self
                .session_denied_domains
                .iter()
                .any(|denied| domain_matches_denied_rule(d, denied))
        });
        for denied in &self.session_denied_domains {
            if !cfg
                .denied_domains
                .iter()
                .any(|d| d.eq_ignore_ascii_case(denied))
            {
                cfg.denied_domains.push(denied.clone());
            }
        }
        for dom in &self.session_allowed_domains {
            if !cfg.allowed_domains.iter().any(|d| d.eq_ignore_ascii_case(dom)) {
                cfg.allowed_domains.push(dom.clone());
            }
        }

        if !self.cli_sandbox_overrides.allowed_domains.is_empty()
            && !cfg.allowed_domains.is_empty()
            && self.cli_sandbox_overrides.network.is_none()
            && self.session_sandbox_overrides.network.is_none()
            && !self.cli_network_suppressed
            && cfg.network == mehh_sandbox::NetworkMode::Off
        {
            cfg.network = mehh_sandbox::NetworkMode::Allowlist;
        }

        let mut clear_auto_promoted = false;
        if self.network_auto_promoted_by_session {
            if self.session_allowed_domains.is_empty() || cfg.allowed_domains.is_empty() {
                cfg.network = mehh_sandbox::NetworkMode::Off;
                clear_auto_promoted = true;
            } else if cfg.network == mehh_sandbox::NetworkMode::Off {
                cfg.network = mehh_sandbox::NetworkMode::Allowlist;
            }
        }

        if self.session_sandbox_overrides.network == Some(mehh_sandbox::NetworkMode::Off) {
            explicit_net_off = true;
        }
        if cfg.network != mehh_sandbox::NetworkMode::Off {
            explicit_net_off = false;
        }

        (cfg, explicit_net_off, clear_auto_promoted)
    }

    /// Recomputes live sandbox config from settings, CLI overrides, and session grants.
    pub fn recompute_effective_sandbox_config(&mut self) {
        self.shell_jobs.revoke_background();
        let (cfg, explicit_net_off, clear_auto_promoted) = self.compute_effective_sandbox_config();
        if clear_auto_promoted {
            self.network_auto_promoted_by_session = false;
        }
        let audit_enabled = cfg.audit_log;
        *mehh_ai::write_recover(&self.sandbox_config) = cfg;
        self.sandbox_explicit_network_off
            .store(explicit_net_off, std::sync::atomic::Ordering::Release);
        self.audit_log.set_enabled(audit_enabled);
        self.inspection_manager.set_sandbox_web_guard(
            self.sandbox_config.clone(),
            self.trusted,
            explicit_net_off,
        );
    }

    /// Applies CLI `--sandbox*` overrides on top of disk settings and updates runtime state.
    pub fn set_cli_sandbox_overrides(&mut self, mut overrides: CliSandboxOverrides) {
        overrides.allowed_domains = overrides
            .allowed_domains
            .into_iter()
            .filter_map(|d| mehh_sandbox::normalize_domain_pattern(&d).ok())
            .collect();
        self.cli_network_suppressed = overrides.network == Some(mehh_sandbox::NetworkMode::Off);
        self.cli_sandbox_overrides = overrides;
        self.recompute_effective_sandbox_config();
    }

    /// Installs a shared provider-boundary usage ledger on this session (and live classifier).
    pub fn set_usage_ledger(&mut self, ledger: Arc<crate::usage_ledger::SessionUsageLedger>) {
        *mehh_ai::write_recover(&self.usage_ledger) = Some(ledger);
        self.refresh_subagent_tool_only();
    }

    /// Creates, installs, and returns a fresh per-trial benchmark meter ledger.
    pub fn enable_bench_meter(&mut self) -> Arc<crate::usage_ledger::SessionUsageLedger> {
        let ledger = Arc::new(crate::usage_ledger::SessionUsageLedger::new());
        self.set_usage_ledger(Arc::clone(&ledger));
        ledger
    }

    pub fn cost_snapshot(&self) -> Option<crate::usage_ledger::CostSnapshot> {
        self.usage_ledger_snapshot().map(|ledger| ledger.cost_snapshot())
    }

    /// Returns the currently attached usage ledger, if metering is enabled.
    pub(crate) fn usage_ledger_snapshot(
        &self,
    ) -> Option<Arc<crate::usage_ledger::SessionUsageLedger>> {
        mehh_ai::read_recover(&self.usage_ledger).clone()
    }

    /// Stores CLI session overrides (`--permission-mode`, `--approve`, `--worker-model`,
    /// `--lead-turns`, `--use-theme`/`--no-themes`, `--no-skills`, `--no-prompt-templates`)
    /// so `reload()` reapplies them on top of disk settings.
    pub fn set_cli_session_overrides(&mut self, overrides: CliSessionOverrides) {
        self.cli_session_overrides = overrides;
        if self.system_prompt_deferred {
            self.refresh_session_policy_from_current_overrides();
        }
        self.recompute_effective_sandbox_config();
    }

    /// Resolves [`GlobalL1Authority`] strictly from the pre-merge global
    /// settings snapshot + CLI overrides + `registry`.
    pub fn set_settings_load_meta(
        &mut self,
        meta: crate::settings::SettingsLoadMeta,
        registry: Option<&crate::models_config::ModelRegistry>,
    ) {
        let authority = crate::harness_policy::resolve_global_l1_authority(
            &meta,
            &self.cli_session_overrides,
            registry,
        );
        self.global_l1_authority = Some(authority);
        if self.system_prompt_deferred {
            self.refresh_session_policy_from_current_overrides();
        } else {
            self.refresh_turn_policy_for_active_model();
        }
    }

    /// Returns the active pre-merge Level 1 verification authority, if resolved.
    pub fn global_l1_authority(&self) -> Option<crate::harness_policy::GlobalL1Authority> {
        self.global_l1_authority
    }

    /// Returns the frozen session-scoped harness policy snapshot.
    pub fn session_policy(&self) -> crate::harness_policy::SessionHarnessPolicy {
        self.session_policy
    }

    /// Returns a snapshot of the live turn-scoped harness policy.
    pub fn turn_policy(&self) -> crate::harness_policy::TurnHarnessPolicy {
        *mehh_ai::lock_recover(&self.turn_policy)
    }

    fn active_cli_tool_filter(&self) -> CliToolFilter {
        match &self.tool_reload_filter {
            Some(ToolReloadFilter::Cli(f)) => f.clone(),
            _ => CliToolFilter::default(),
        }
    }

    pub(crate) fn compute_turn_policy_for_role(
        &self,
        model: &Model,
        is_worker_role: bool,
    ) -> crate::harness_policy::TurnHarnessPolicy {
        let raw = self
            .cli_session_overrides
            .harness_profile
            .or(self.settings.harness_profile)
            .unwrap_or_default();
        match &self.global_l1_authority {
            Some(auth) => crate::harness_policy::resolve_turn_policy_for_role(
                raw,
                model,
                self.settings.auto_verify,
                auth,
                is_worker_role,
            ),
            None => {
                let ceiling = crate::harness_policy::l1_ceiling(
                    raw,
                    self.settings.auto_verify,
                    model.tier,
                    None,
                );
                crate::harness_policy::TurnHarnessPolicy::resolve(
                    raw,
                    model,
                    self.settings.auto_verify,
                    ceiling,
                )
            }
        }
    }

    fn refresh_turn_policy_for_active_model(&self) {
        let (active_model, using_worker) = {
            let lw = mehh_ai::lock_recover(&self.lead_worker);
            (lw.active_model(), lw.should_use_worker())
        };
        let next = self.compute_turn_policy_for_role(&active_model, using_worker);
        *mehh_ai::lock_recover(&self.turn_policy) = next;
    }

    pub(crate) fn refresh_session_policy_from_current_overrides(&mut self) {
        let raw = self
            .cli_session_overrides
            .harness_profile
            .or(self.settings.harness_profile)
            .unwrap_or_default();
        let filter = self.active_cli_tool_filter();
        self.session_policy =
            crate::harness_policy::SessionHarnessPolicy::resolve(raw, &self.model, &filter);
        self.refresh_turn_policy_for_active_model();
    }

    /// Explicitly updates the harness profile from interactive `/settings` UI.
    /// Updates both `session_policy` and `turn_policy` immediately and rebuilds the system prompt.
    pub fn set_harness_profile_explicit(&mut self, profile: crate::settings::HarnessProfile) {
        self.settings.harness_profile = Some(profile);
        self.cli_session_overrides.harness_profile = None;
        if let Some(ref mut auth) = self.global_l1_authority {
            auth.global_profile = profile;
            auth.recompute_ceilings();
        }
        let filter = self.active_cli_tool_filter();
        self.session_policy =
            crate::harness_policy::SessionHarnessPolicy::resolve(profile, &self.model, &filter);
        self.refresh_turn_policy_for_active_model();
        self.rebuild_tool_exposure();
    }

    /// Explicitly updates `auto_verify` from interactive `/settings` UI and refreshes `turn_policy`.
    pub fn set_auto_verify_explicit(&mut self, auto_verify: Option<bool>) {
        self.settings.auto_verify = auto_verify;
        if let Some(ref mut auth) = self.global_l1_authority {
            auth.global_auto_verify = auto_verify;
            auth.recompute_ceilings();
        }
        self.refresh_turn_policy_for_active_model();
        self.refresh_subagent_tool_only();
    }

    pub fn no_session(&self) -> bool {
        self.cli_session_overrides.no_session
    }

    pub fn builtin_themes_only(&self) -> bool {
        self.cli_session_overrides.no_themes
    }

    pub fn no_approve(&self) -> bool {
        self.cli_session_overrides.no_approve
    }

    pub fn clear_permission_mode_override(&mut self) {
        self.cli_session_overrides.permission_mode = None;
    }

    /// Updates the session permission mode interactively and clears any CLI permission override.
    pub async fn set_permission_mode(&mut self, mode: crate::tool_inspection::PermissionMode) {
        self.shell_jobs.revoke_background();
        self.inspection_manager.set_mode(mode).await;
        self.settings.permission_mode = Some(mode);
        self.cli_session_overrides.permission_mode = None;
    }

    /// Updates the session theme setting interactively and clears any CLI theme override.
    pub fn set_theme_setting(&mut self, theme: String) {
        self.settings.theme = Some(theme);
        self.cli_session_overrides.theme = None;
    }

    /// Updates persistent sandbox policy setting and clears CLI/session overrides.
    pub fn set_sandbox_policy_setting(
        &mut self,
        policy: mehh_sandbox::SandboxPolicy,
    ) -> anyhow::Result<()> {
        if (!self.trusted || self.cli_session_overrides.no_approve)
            && policy != mehh_sandbox::SandboxPolicy::ReadOnly
        {
            anyhow::bail!(
                "Untrusted or --no-approve session clamps sandbox policy to read-only."
            );
        }
        self.settings
            .sandbox
            .get_or_insert_with(Default::default)
            .policy = Some(policy);
        self.cli_sandbox_overrides.policy = None;
        self.session_sandbox_overrides.policy = None;
        self.reload_sandbox_ratchet.max_policy = None;
        self.reload_sandbox_ratchet.max_writable_roots = None;
        self.recompute_effective_sandbox_config();
        Ok(())
    }

    /// Updates persistent sandbox network setting and clears CLI/session overrides.
    pub fn set_sandbox_network_setting(
        &mut self,
        network: mehh_sandbox::NetworkMode,
    ) -> anyhow::Result<()> {
        if (!self.trusted || self.cli_session_overrides.no_approve)
            && network != mehh_sandbox::NetworkMode::Off
        {
            anyhow::bail!(
                "Untrusted or --no-approve session clamps sandbox network to off."
            );
        }
        self.settings
            .sandbox
            .get_or_insert_with(Default::default)
            .network = Some(network);
        self.cli_sandbox_overrides.network = None;
        self.session_sandbox_overrides.network = None;
        self.cli_network_suppressed = network == mehh_sandbox::NetworkMode::Off;
        self.network_auto_promoted_by_session = false;
        self.reload_sandbox_ratchet.max_network = None;
        self.reload_sandbox_ratchet.implicit_network_off = false;
        if network == mehh_sandbox::NetworkMode::Full {
            self.reload_sandbox_ratchet.max_allowed_domains = None;
        }
        self.recompute_effective_sandbox_config();
        Ok(())
    }

    /// Updates persistent sandbox strict flag and clears CLI/session overrides.
    pub fn set_sandbox_strict_setting(&mut self, strict: bool) -> anyhow::Result<()> {
        if (!self.trusted || self.cli_session_overrides.no_approve) && !strict {
            anyhow::bail!(
                "Untrusted or --no-approve session cannot disable sandbox strict mode."
            );
        }
        self.settings
            .sandbox
            .get_or_insert_with(Default::default)
            .strict = Some(strict);
        self.cli_sandbox_overrides.strict = None;
        self.session_sandbox_overrides.strict = None;
        if self.trusted && !self.cli_session_overrides.no_approve {
            self.reload_sandbox_ratchet.strict = false;
        }
        self.recompute_effective_sandbox_config();
        Ok(())
    }

    /// Overrides sandbox policy for the active session without mutating `settings` or CLI overrides.
    pub fn set_session_sandbox_policy(
        &mut self,
        policy: mehh_sandbox::SandboxPolicy,
    ) -> anyhow::Result<()> {
        if (!self.trusted || self.cli_session_overrides.no_approve)
            && policy != mehh_sandbox::SandboxPolicy::ReadOnly
        {
            anyhow::bail!(
                "Untrusted or --no-approve session clamps sandbox policy to read-only."
            );
        }
        self.session_sandbox_overrides.policy = Some(policy);
        self.recompute_effective_sandbox_config();
        Ok(())
    }

    /// Overrides sandbox network mode for the active session without mutating `settings` or CLI overrides.
    pub fn set_session_sandbox_network(
        &mut self,
        network: mehh_sandbox::NetworkMode,
    ) -> anyhow::Result<()> {
        if (!self.trusted || self.cli_session_overrides.no_approve)
            && network != mehh_sandbox::NetworkMode::Off
        {
            anyhow::bail!(
                "Untrusted or --no-approve session clamps sandbox network to off."
            );
        }
        self.session_sandbox_overrides.network = Some(network);
        self.network_auto_promoted_by_session = false;
        self.recompute_effective_sandbox_config();
        Ok(())
    }

    /// Overrides sandbox strict mode for the active session without mutating `settings` or CLI overrides.
    pub fn set_session_sandbox_strict(&mut self, strict: bool) -> anyhow::Result<()> {
        if (!self.trusted || self.cli_session_overrides.no_approve) && !strict {
            anyhow::bail!(
                "Untrusted or --no-approve session cannot disable sandbox strict mode."
            );
        }
        self.session_sandbox_overrides.strict = Some(strict);
        self.recompute_effective_sandbox_config();
        Ok(())
    }

    /// Overrides sandbox backend preference for the active session without mutating `settings` or CLI overrides.
    pub fn set_session_sandbox_backend(
        &mut self,
        backend: mehh_sandbox::SandboxBackendPreference,
    ) -> anyhow::Result<()> {
        if (!self.trusted || self.cli_session_overrides.no_approve)
            && backend == mehh_sandbox::SandboxBackendPreference::None
        {
            anyhow::bail!(
                "Untrusted or --no-approve session clamps sandbox backend away from none."
            );
        }
        self.session_sandbox_overrides.backend = Some(backend);
        self.recompute_effective_sandbox_config();
        Ok(())
    }

    /// Grants an additional egress domain for the active trusted session.
    pub fn allow_session_domain(&mut self, raw: &str) -> anyhow::Result<String> {
        if !self.trusted || self.cli_session_overrides.no_approve {
            anyhow::bail!(
                "Cannot allow egress domains while workspace is untrusted or --no-approve is active"
            );
        }
        let clean = mehh_sandbox::normalize_domain_pattern(raw)
            .map_err(|e| anyhow::anyhow!("Invalid domain '{raw}': {e}"))?;
        self.session_denied_domains.retain(|d| d != &clean);
        if !self.session_allowed_domains.contains(&clean) {
            self.session_allowed_domains.push(clean.clone());
        }
        if self.sandbox_config_snapshot().network == mehh_sandbox::NetworkMode::Off {
            self.network_auto_promoted_by_session = true;
        }
        self.recompute_effective_sandbox_config();
        Ok(clean)
    }

    pub fn clear_subagent_api_key_cache(&self) {
        mehh_ai::lock_recover(&self.subagent_api_key_cache).clear();
    }

    #[doc(hidden)]
    pub fn seed_subagent_cache_for_test(&self, provider: &str, key: Option<String>) {
        mehh_ai::lock_recover(&self.subagent_api_key_cache)
            .insert(provider.to_string(), crate::subagent::CachedApiKey::from_static(key));
    }

    #[doc(hidden)]
    pub fn subagent_cache_counts_for_test(&self) -> (usize, usize) {
        let len = mehh_ai::lock_recover(&self.subagent_api_key_cache).len();
        (len, len)
    }

    #[cfg(test)]
    pub(crate) fn subagent_build_count_for_test(&self) -> usize {
        self.subagent_build_count.load(Ordering::Relaxed)
    }

    /// Revokes a domain from session allowlist grants and enforces `denied_domains`
    /// in active sandbox policy (taking precedence over wildcard allowlists).
    pub fn deny_session_domain(&mut self, raw: &str) -> anyhow::Result<bool> {
        let clean = mehh_sandbox::normalize_domain_pattern(raw)
            .map_err(|e| anyhow::anyhow!("Invalid domain '{raw}': {e}"))?;
        let live_sb = self.sandbox_config_snapshot();
        let check_target = clean.strip_prefix("*.").unwrap_or(&clean);
        let in_session_allows = self
            .session_allowed_domains
            .iter()
            .any(|d| domain_matches_denied_rule(d, &clean));
        let implicit_host_net_open = live_sb.network == mehh_sandbox::NetworkMode::Off
            && !self
                .sandbox_explicit_network_off
                .load(std::sync::atomic::Ordering::Acquire);
        let allowed_in_live = implicit_host_net_open
            || live_sb.network == mehh_sandbox::NetworkMode::Full
            || (live_sb.network == mehh_sandbox::NetworkMode::Allowlist
                && live_sb.allowed_domains.iter().any(|d| {
                    domain_matches_denied_rule(d, &clean)
                        || mehh_sandbox::domain_matches_pattern(check_target, d)
                }));
        self.session_allowed_domains
            .retain(|d| !domain_matches_denied_rule(d, &clean));
        let was_effective = in_session_allows || allowed_in_live;
        if was_effective
            && !self
                .session_denied_domains
                .iter()
                .any(|d| d.eq_ignore_ascii_case(&clean))
        {
            self.session_denied_domains.push(clean);
        }
        self.recompute_effective_sandbox_config();
        Ok(was_effective)
    }
}

fn domain_matches_denied_rule(domain: &str, denied: &str) -> bool {
    domain.eq_ignore_ascii_case(denied)
        || mehh_sandbox::domain_matches_pattern(domain, denied)
        || match (domain.strip_prefix("*."), denied.strip_prefix("*.")) {
            (Some(d_sub), Some(_)) => mehh_sandbox::domain_matches_pattern(d_sub, denied),
            _ => false,
        }
}

impl AgentSession {

    /// Drains non-fatal warnings collected during the most recent prompt turn
    /// (such as proactive auto-compaction failures) for callers to surface.
    pub fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_warnings)
    }

    pub fn take_finish_verify_warnings(&self) -> Vec<String> {
        std::mem::take(&mut *mehh_ai::lock_recover(&self.finish_verify_warnings))
    }

    pub fn clear_semantic_recorded_turn_for_retry(&self) {
        mehh_ai::lock_recover(&self.lead_worker).semantic_recorded_turn = None;
    }

    pub fn context_savings_snapshot(&self) -> ContextSavingsStats {
        *mehh_ai::lock_recover(&self.context_savings)
    }

    pub(crate) fn auto_verify_runtime_from_policy(
        &self,
        policy: crate::harness_policy::TurnHarnessPolicy,
    ) -> crate::post_edit_check::AutoVerifyRuntime {
        let allow_l1 = policy.post_edit_verify == crate::harness_policy::PostEditVerifyLevel::L0L1;
        crate::post_edit_check::AutoVerifyRuntime {
            trusted: self.trusted,
            no_approve: self.cli_session_overrides.no_approve,
            harness_profile: policy.profile,
            auto_verify: Some(allow_l1),
            l1_ceiling: if allow_l1 {
                crate::harness_policy::L1SubprocessCeiling::Allowed
            } else {
                crate::harness_policy::L1SubprocessCeiling::DeniedByGlobalPolicy
            },
            verify_timeouts: self.settings.verify_timeouts.unwrap_or_default(),
        }
    }

    pub fn auto_verify_runtime(&self) -> crate::post_edit_check::AutoVerifyRuntime {
        let policy = self.turn_policy();
        self.auto_verify_runtime_from_policy(policy)
    }

    pub fn record_context_savings(&self, raw_bytes: usize, sent_bytes: usize) {
        mehh_ai::lock_recover(&self.context_savings).record(raw_bytes, sent_bytes);
    }

    pub fn clear_pending_context_prunes(&self) {
        mehh_ai::lock_recover(&self.context_prune_state).clear_pending_queues();
    }

    /// Resets session-only domain grants/denials, clears activated dynamic tools,
    /// and rotates the audit log onto the active session ID.
    pub fn on_session_switched(&mut self) {
        self.review_state = Default::default();
        if let Some(ledger) = self.usage_ledger_snapshot() {
            self.set_usage_ledger(Arc::new(ledger.fresh_session()));
        }
        self.pending_warnings.clear();
        mehh_ai::lock_recover(&self.finish_verify_warnings).clear();
        self.verification = Arc::default();
        self.semantic_anti_loop = Arc::new(Mutex::new(
            crate::tool_inspection::SemanticAntiLoop::new(8, 3, 5),
        ));
        self.session_sandbox_overrides = SessionSandboxOverrides::default();
        self.session_allowed_domains.clear();
        self.session_denied_domains.clear();
        self.network_auto_promoted_by_session = false;
        mehh_ai::lock_recover(&self.lead_worker).reset_for_new_prompt();
        mehh_ai::lock_recover(&self.context_prune_state).clear_all();
        mehh_ai::lock_recover(&self.context_savings).reset();
        mehh_ai::lock_recover(&self.recent_files).clear();
        self.skills_dirty.store(false, Ordering::Release);
        self.inspection_manager.clear_session_rules();
        mehh_ai::write_recover(&self.dynamic_tools).clear();
        self.recompute_effective_sandbox_config();
        self.session_date = crate::system_prompt::current_utc_date();
        self.refresh_web_tools();
        self.rotate_spill_registry();
        *mehh_ai::write_recover(&self.active_session_dir) = self
            .session
            .file_path()
            .and_then(|p| p.parent())
            .map(std::path::Path::to_path_buf);
        self.audit_log
            .set_session_id(self.session.session_id().to_string());
        self.refresh_session_policy_from_current_overrides();
        // refresh_web_tools already rebuilt exposure once above, but
        // rotate_spill_registry only swaps shell tools in-place and does
        // not rebuild exposure — rebuild again so the swapped tools
        // propagate. rebuild_tool_exposure ends with
        // rebuild_system_prompt_if_ready, so no second prompt rebuild here.
        self.rebuild_tool_exposure();
    }

    /// Clears all ephemeral per-session state (`queues`, `todo_state`, `undo_store`,
    /// `dynamic_tools`, and session domain grants) after switching, forking, cloning, or importing.
    pub async fn finish_session_switch(&mut self) {
        self.shell_jobs.shutdown().await;
        self.clear_queues();
        self.todo_state.write().await.clear();
        self.undo_store.clear();
        self.audit_log.flush_async().await;
        self.on_session_switched();
    }

    /// Returns the session's shared transactional edit undo store.
    pub fn undo_store(&self) -> Arc<mehh_tools::EditUndoStore> {
        self.undo_store.clone()
    }

    pub(crate) fn latest_compaction_summary_on_active_branch(&self) -> Option<String> {
        let active = self.session.active_path_entries();
        crate::session::find_compaction_window(&active)
            .map(|(_, summary, _)| summary.to_string())
    }

    pub fn check_status(&self) -> crate::verification_state::CheckStatus {
        mehh_ai::lock_recover(&self.verification).check_status()
    }

    pub fn last_l1_passed(&self) -> Option<bool> {
        mehh_ai::lock_recover(&self.verification).l1_passed
    }

    pub fn handoff_sections_snapshot(&self) -> String {
        let last_summary = self.latest_compaction_summary_on_active_branch();
        mehh_ai::lock_recover(&self.verification).handoff_sections(last_summary.as_deref())
    }

    pub fn compaction_handoff_options(&self) -> Option<String> {
        ((self.code_guidance() || crate::verification_state::handoff_sync_enabled())
            && self.session_policy.profile != crate::settings::HarnessProfile::Minimal)
            .then(|| self.handoff_sections_snapshot())
    }

    pub fn moim_file_cache(&self) -> Arc<Mutex<crate::todo::MoimFileCache>> {
        Arc::clone(&self.moim_file_cache)
    }

    pub fn build_session_search_tool(&self) -> Arc<dyn AgentTool> {
        Arc::new(
            crate::session_search::SessionSearchTool::with_session_slots(
                self.cwd.clone(),
                Arc::clone(&self.active_session_dir),
                Arc::clone(&self.spill_registry_slot),
            ),
        )
    }

    pub fn build_memory_skill_tool(&self) -> Arc<dyn AgentTool> {
        Arc::new(crate::memory_skill::MemorySkillTool::new(
            self.cwd.clone(),
            self.trusted,
            self.sandbox_config.clone(),
            self.moim_file_cache.clone(),
            self.skills_dirty.clone(),
        ))
    }

    pub fn build_load_skill_tool(&self) -> Arc<dyn AgentTool> {
        Arc::new(crate::load_skill::LoadSkillTool::new(Arc::clone(
            &self.skills_handle,
        )))
    }

    pub fn sync_skills_handle(&self) {
        *mehh_ai::write_recover(&self.skills_handle) = self.skills.clone();
    }

    pub(super) fn reload_skills_after_write(&mut self) {
        self.skills = if self.cli_session_overrides.skip_skills {
            Vec::new()
        } else {
            crate::skills::load_skills_with_trust(&self.cwd, self.trusted)
        };
        self.sync_skills_handle();
        self.rebuild_system_prompt();
    }

    /// Reverts the last recorded edit transaction using the session's shared undo store.
    pub async fn preview_last_edit(&self) -> std::result::Result<Option<mehh_tools::undo_edit::UndoPreview>, String> {
        let policy = self.path_policy();
        let read = mehh_tools::core::context::effective_read_path_policy(&self.cwd, &policy, Some(&self.sandbox_config));
        let write = mehh_tools::core::context::effective_write_path_policy(&self.cwd, &policy, Some(&self.sandbox_config))?;
        self.undo_store.preview_with_policies(&read, &write, &Default::default()).await
    }

    pub async fn undo_last_edit(
        &self,
        force: bool,
    ) -> std::result::Result<mehh_tools::TransactionUndoReport, String> {
        let policy = mehh_tools::core::context::effective_write_path_policy(
            &self.cwd,
            &self.path_policy(),
            Some(&self.sandbox_config),
        )?;
        self.undo_store
            .undo_last_transaction(&policy, force, None)
            .await
    }

    /// Queues a steering user message to be processed at the next turn or tool call boundary.
    pub fn steer(&self, text: impl Into<String>) {
        self.steer_with_blocks(text.into(), Vec::new());
    }

    /// Queues a steering user message with optional expanded content blocks.
    pub fn steer_with_blocks(&self, text: String, blocks: Vec<mehh_ai::UserContentBlock>) {
        self.enqueue_input(false, text, blocks, String::new(), 0);
    }

    pub fn enqueue_input(&self, follow_up: bool, text: String, blocks: Vec<mehh_ai::UserContentBlock>, label: String, attachments: usize) {
        let content = if blocks.is_empty() {
            UserContent::Text(text)
        } else {
            UserContent::Blocks(blocks)
        };
        let msg = Message::User(UserMessage {
            content,
            timestamp: now_ms(),
        });
        let queue = if follow_up { &self.follow_up_queue } else { &self.steering_queue };
        mehh_ai::lock_recover(queue).enqueue(msg, label, attachments);
    }

    /// Queues a follow-up user message to be processed once the current turn completes.
    pub fn follow_up(&self, text: impl Into<String>) {
        self.follow_up_with_blocks(text.into(), Vec::new());
    }

    /// Queues a follow-up user message with optional expanded content blocks.
    pub fn follow_up_with_blocks(&self, text: String, blocks: Vec<mehh_ai::UserContentBlock>) {
        self.enqueue_input(true, text, blocks, String::new(), 0);
    }

    pub fn cancel_queued(&self, id: u64) -> bool {
        mehh_ai::lock_recover(&self.steering_queue).cancel(id)
            || mehh_ai::lock_recover(&self.follow_up_queue).cancel(id)
    }

    /// Returns the number of pending steering messages.
    pub fn pending_steering_count(&self) -> usize {
        mehh_ai::lock_recover(&self.steering_queue).len()
    }

    /// Returns the number of pending follow-up messages.
    pub fn pending_follow_up_count(&self) -> usize {
        mehh_ai::lock_recover(&self.follow_up_queue).len()
    }

    /// Clears both steering and follow-up queues.
    pub fn clear_queues(&self) {
        mehh_ai::lock_recover(&self.steering_queue).clear();
        mehh_ai::lock_recover(&self.follow_up_queue).clear();
    }

    /// Aborts any currently active running prompt loop. Returns true if a cancel was triggered.
    ///
    /// The cancelled token stays in the slot. That lets the next turn's
    /// `prepare_prompt_content` inherit the cancellation when Ctrl+C lands in
    /// the handoff window after the UI already checked the preparation token.
    pub fn abort(&self) -> bool {
        let guard = mehh_ai::lock_recover(&self.active_cancel);
        match guard.as_ref() {
            Some(c) => {
                let was_active = !c.is_cancelled();
                c.cancel();
                was_active
            }
            None => false,
        }
    }

    /// Returns whether a prompt execution is currently in progress and not cancelled.
    pub fn is_active(&self) -> bool {
        mehh_ai::lock_recover(&self.active_cancel)
            .as_ref()
            .map(|c| !c.is_cancelled())
            .unwrap_or(false)
    }

    /// Sets the list of scoped models available for cycling.
    pub fn set_scoped_models(&mut self, models: Vec<Model>) {
        self.scoped_models = models;
    }

    /// Returns a reference to the scoped models list.
    pub fn scoped_models(&self) -> &[Model] {
        &self.scoped_models
    }

    /// Cycles to the next model in `scoped_models` (or registry if scoped_models is empty).
    pub fn cycle_model(&mut self) -> Result<Option<Model>> {
        let (models_list, loaded_reg): (Vec<Model>, Option<crate::models_config::ModelRegistry>) =
            if !self.scoped_models.is_empty() {
                (self.scoped_models.clone(), None)
            } else {
                let (reg, _) = crate::models_config::ModelRegistry::load_with_discovered_or_default(
                    self.models_file.as_deref(),
                    None,
                )?;
                (reg.models().to_vec(), Some(reg))
            };

        if models_list.is_empty() {
            return Ok(None);
        }

        let curr_idx = models_list.iter().position(|m| {
            m.id.eq_ignore_ascii_case(&self.model.id)
                && m.provider.eq_ignore_ascii_case(&self.model.provider)
        });
        let next_idx = match curr_idx {
            Some(i) => (i + 1) % models_list.len(),
            None => 0,
        };
        let next_model = models_list[next_idx].clone();
        let provider_changed = !self.model.provider.eq_ignore_ascii_case(&next_model.provider);
        let prov = Self::default_provider_for_model(&next_model);
        self.set_model(next_model.clone(), prov);
        if provider_changed {
            if next_model.provider.eq_ignore_ascii_case("faux")
                || next_model.api.eq_ignore_ascii_case("faux")
            {
                self.set_api_key(None);
            } else {
                let reg_ref = match loaded_reg {
                    Some(r) => Some(r),
                    None => crate::models_config::ModelRegistry::load_with_discovered_or_default(
                        self.models_file.as_deref(),
                        None,
                    )
                    .ok()
                    .map(|(r, _)| r),
                };
                let resolved = crate::auth::try_resolve_api_key(
                    &next_model.provider,
                    None,
                    self.auth_file.as_deref(),
                )
                .ok()
                .flatten()
                .or_else(|| {
                    reg_ref
                        .as_ref()
                        .and_then(|r| r.provider_api_key(&next_model.provider))
                        .map(str::to_string)
                });
                self.set_api_key(resolved);
            }
        }
        self.sync_thinking_for_model(true);
        Ok(Some(next_model))
    }

    /// Returns the shared steering queue.
    pub fn steering_queue(&self) -> Arc<Mutex<mehh_agent::MessageQueue>> {
        self.steering_queue.clone()
    }

    /// Returns the shared follow-up queue.
    pub fn follow_up_queue(&self) -> Arc<Mutex<mehh_agent::MessageQueue>> {
        self.follow_up_queue.clone()
    }

    /// Returns the shared subagent control (registry + global budget).
    pub fn subagent_control(&self) -> Arc<SubagentControl> {
        self.subagent_control.clone()
    }

    /// Returns the slot holding the active cancellation token.
    pub fn active_cancel_slot(&self) -> Arc<Mutex<Option<CancellationToken>>> {
        self.active_cancel.clone()
    }

    /// Atomically installs a new cancellation token into `active_cancel` (cancelling any
    /// uncancelled predecessor) and advances `active_cancel_gen` so stale RAII guards
    /// cannot accidentally clear it.
    pub fn set_active_cancel_token(&self, cancel: CancellationToken) {
        let mut guard = mehh_ai::lock_recover(&self.active_cancel);
        if let Some(prev) = guard.as_ref() {
            if !prev.is_cancelled() {
                prev.cancel();
            }
        }
        self.active_cancel_gen.fetch_add(1, Ordering::AcqRel);
        *guard = Some(cancel);
    }

    /// Configures optional custom `auth.json` and `models.json` overrides and updates child runners.
    pub fn set_config_paths(&mut self, auth_file: Option<PathBuf>, models_file: Option<PathBuf>) {
        self.auth_file = auth_file;
        self.models_file = models_file;
        self.refresh_auxiliary_target();
        self.refresh_subagent_tool_only();
    }

    pub fn auxiliary_target(&self) -> Option<AuxiliaryTarget> {
        mehh_ai::read_recover(&self.auxiliary_target).clone()
    }

    /// Updates `settings.auxiliary_model` and re-resolves the summarization auxiliary target.
    pub fn set_auxiliary_model_setting(&mut self, value: Option<String>) {
        self.settings.auxiliary_model = value.and_then(|v| {
            let trimmed = v.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        });
        self.refresh_auxiliary_target();
    }

    fn resolve_target_api_key_from_registry(
        target_model: &Model,
        reg: &crate::models_config::ModelRegistry,
        lead_provider: &str,
        lead_api_key: &Option<String>,
        has_explicit_api_key: bool,
        auth_file: Option<&std::path::Path>,
    ) -> Result<Option<String>> {
        if target_model.provider == "faux" || target_model.api == "faux" {
            Ok(None)
        } else if has_explicit_api_key && target_model.provider.eq_ignore_ascii_case(lead_provider)
        {
            Ok(lead_api_key.clone())
        } else {
            Ok(crate::auth::try_resolve_api_key(
                &target_model.provider,
                None,
                auth_file,
            )?
            .or_else(|| reg.provider_api_key(&target_model.provider).map(str::to_string))
            .or_else(|| {
                if target_model.provider.eq_ignore_ascii_case(lead_provider) {
                    lead_api_key.clone()
                } else {
                    None
                }
            }))
        }
    }

    fn resolve_auxiliary_from_registry(
        spec: &str,
        reg: &crate::models_config::ModelRegistry,
        lead_provider: &str,
        lead_api_key: &Option<String>,
        has_explicit_api_key: bool,
        auth_file: Option<&std::path::Path>,
    ) -> Result<Option<AuxiliaryTarget>> {
        let Some(m) = reg.resolve_or_infer_known_family(spec, None) else {
            return Ok(None);
        };
        let p = Self::default_provider_for_model(&m);
        let key = Self::resolve_target_api_key_from_registry(
            &m,
            reg,
            lead_provider,
            lead_api_key,
            has_explicit_api_key,
            auth_file,
        )?;
        Ok(Some(AuxiliaryTarget {
            model: m,
            provider: p,
            api_key: key,
        }))
    }

    fn refresh_auxiliary_target(&mut self) {
        let Some(ref aux_spec) = self.settings.auxiliary_model else {
            *mehh_ai::write_recover(&self.auxiliary_target) = None;
            return;
        };
        if let Ok((reg, _)) = crate::models_config::ModelRegistry::load_with_discovered_or_default(
            self.models_file.as_deref(),
            None,
        ) {
            if let Ok(resolved) = Self::resolve_auxiliary_from_registry(
                aux_spec,
                &reg,
                &self.model.provider,
                &self.api_key,
                self.has_explicit_api_key,
                self.auth_file.as_deref(),
            ) {
                *mehh_ai::write_recover(&self.auxiliary_target) = resolved;
                return;
            }
        }
        *mehh_ai::write_recover(&self.auxiliary_target) = None;
    }

    /// Returns the configured custom `auth.json` override, if any.
    pub fn auth_file(&self) -> Option<&std::path::Path> {
        self.auth_file.as_deref()
    }

    /// Returns the configured custom `models.json` override, if any.
    pub fn models_file(&self) -> Option<&std::path::Path> {
        self.models_file.as_deref()
    }

    /// Sets or clears the interactive approval handler for tool inspection.
    pub fn set_approval_handler(
        &mut self,
        handler: Option<Arc<dyn crate::tool_inspection::ApprovalHandler>>,
    ) {
        *mehh_ai::write_recover(&self.approval_handler_slot) = handler;
    }

    /// Overrides active tools for the session.
    pub fn set_tools(&mut self, tools: Vec<Arc<dyn AgentTool>>) {
        let allowlist = tools.iter().map(|t| t.name().to_string()).collect();
        self.set_tools_inner(tools, Some(ToolReloadFilter::Allowlist(allowlist)));
    }

    /// Overrides active tools while recording a [`CliToolFilter`] so `reload()` can
    /// toggle settings-gated web tools without violating `--exclude-tools` or `--tools`.
    pub fn set_tools_with_filter(&mut self, tools: Vec<Arc<dyn AgentTool>>, filter: CliToolFilter) {
        self.set_tools_inner(tools, Some(ToolReloadFilter::Cli(filter)));
    }

    fn set_tools_inner(&mut self, tools: Vec<Arc<dyn AgentTool>>, filter: Option<ToolReloadFilter>) {
        let had_proxy = tools.iter().any(|t| t.name() == "tool_search")
            && tools.iter().any(|t| t.name() == "call_deferred_tool");
        self.tool_reload_filter = filter;
        if self.system_prompt_deferred {
            self.refresh_session_policy_from_current_overrides();
        }
        let mut builtins = Vec::new();
        let mut vis_mcp = Vec::new();
        for tool in tools {
            if matches!(tool.name(), "tool_search" | "call_deferred_tool") {
                continue;
            }
            if tools::is_mcp_tool_name(tool.name()) {
                vis_mcp.push(tool);
            } else {
                builtins.push(tool);
            }
        }
        self.eager_builtin_source = builtins;
        self.visible_mcp_tools = vis_mcp;
        if !had_proxy {
            self.deferred_mcp_tools.clear();
        }
        self.subagent_child_tools = None;
        self.subagent_reload_filter = None;
        self.deferred_default_subagent = false;
        self.rebuild_tool_exposure();
    }

    /// Returns a slice of the active tools.
    pub fn tools(&self) -> &[Arc<dyn AgentTool>] {
        &self.tools
    }

    /// Stores custom/append system prompt overrides and rebuilds the active system prompt.
    pub fn set_custom_system_prompt(&mut self, custom: Option<String>, append: Option<String>) {
        self.custom_system_prompt = custom;
        self.append_system_prompt = append;
        self.rebuild_system_prompt();
    }

    /// Rebuilds the structured system prompt only when bootstrap deferral is finished.
    pub fn rebuild_system_prompt_if_ready(&mut self) {
        if !self.system_prompt_deferred {
            self.rebuild_system_prompt();
        }
    }

    /// Marks deferred bootstrap setup complete, attaches any deferred default `subagent` tool,
    /// and builds `system_prompt` once.
    pub fn finish_bootstrap_system_prompt(&mut self) {
        let was_deferred = std::mem::replace(&mut self.system_prompt_deferred, false);
        let built_subagent = if std::mem::take(&mut self.deferred_default_subagent) {
            let subagent = self.build_subagent_tool(self.allowed_tools_for_subagent());
            let insert_pos = self
                .eager_builtin_source
                .iter()
                .position(|t| t.name() == "todo")
                .unwrap_or(self.eager_builtin_source.len());
            self.eager_builtin_source.insert(insert_pos, subagent);
            true
        } else {
            false
        };
        if was_deferred || built_subagent {
            self.rebuild_tool_exposure_inner(false);
        }
    }

    /// Rebuilds the structured system prompt from current tools, skills, and preserved prompt overrides.
    pub fn rebuild_system_prompt(&mut self) {
        let tool_names: Vec<&str> = self.tools.iter().map(|t| t.name()).collect();
        if self.trusted && !self.no_context_files {
            if self.cached_context_files.is_none() {
                self.cached_context_files =
                    Some(crate::system_prompt::discover_context_files(&self.cwd));
            }
        } else {
            self.cached_context_files = None;
        }
        self.system_prompt =
            crate::system_prompt::build_system_prompt_with_profile(
                &self.cwd,
                self.custom_system_prompt.as_deref(),
                self.append_system_prompt.as_deref(),
                &tool_names,
                &self.skills,
                self.cached_context_files.as_deref().unwrap_or(&[]),
                &self.session_date,
                self.session_policy.profile,
                self.code_guidance(),
            );
        self.cached_prompt_and_tools_tokens = self.system_prompt.chars().count().div_ceil(4)
            + crate::compaction::estimate_tool_definitions_tokens(&self.tools);
    }

    /// Skips loading AGENTS.md / CLAUDE.md into the system prompt.
    pub fn set_no_context_files(&mut self, value: bool) {
        if self.no_context_files == value {
            return;
        }
        self.no_context_files = value;
        if value {
            self.cached_context_files = None;
        }
        self.rebuild_system_prompt();
    }

    /// Reloads settings, permissions, tools, skills, and prompt templates from disk,
    /// then rebuilds inspection state and the system prompt.
    fn reload_inputs(&self) -> ReloadInputs {
        ReloadInputs {
            cwd: self.cwd.clone(),
            trusted: self.trusted,
            models_file: self.models_file.clone(),
            auth_file: self.auth_file.clone(),
            lead_provider: self.model.provider.clone(),
            lead_api_key: self.api_key.clone(),
            has_explicit_api_key: self.has_explicit_api_key,
            override_harness_profile: self.cli_session_overrides.harness_profile,
            override_model: self.cli_session_overrides.model.clone(),
            override_provider: self.cli_session_overrides.provider.clone(),
            override_worker_model: self.cli_session_overrides.worker_model.clone(),
            override_lead_turns: self.cli_session_overrides.lead_turns,
            override_theme: self.cli_session_overrides.theme.clone(),
            skip_skills: self.cli_session_overrides.skip_skills,
            skip_prompt_templates: self.cli_session_overrides.skip_prompt_templates,
            discover_context: self.trusted && !self.no_context_files,
            has_usage_ledger: self.usage_ledger_snapshot().is_some(),
        }
    }

    fn load_reload_inputs(inputs: &ReloadInputs) -> Result<PreparedReload> {
        let (mut settings, settings_load_meta) =
            crate::settings::SettingsManager::load_with_meta_trust(&inputs.cwd, inputs.trusted)?;
        if let Some(hp) = inputs.override_harness_profile {
            settings.harness_profile = Some(hp);
        }
        if let Some(ref wm) = inputs.override_worker_model {
            settings.worker_model = Some(wm.clone());
        }
        if let Some(lt) = inputs.override_lead_turns {
            settings.lead_turns = Some(lt);
        }
        if let Some(ref th) = inputs.override_theme {
            settings.theme = Some(th.clone());
        }
        let authority_cli = CliSessionOverrides {
            harness_profile: inputs.override_harness_profile,
            model: inputs.override_model.clone(),
            provider: inputs.override_provider.clone(),
            worker_model: inputs.override_worker_model.clone(),
            ..CliSessionOverrides::default()
        };
        let needs_reg = settings.worker_model.is_some()
            || settings.auxiliary_model.is_some()
            || inputs.has_usage_ledger
            || crate::harness_policy::needs_registry_for_global_authority(
                &settings_load_meta,
                &authority_cli,
            );
        let worker_registry = if needs_reg {
            Some(
                crate::models_config::ModelRegistry::load_with_discovered_or_default(
                    inputs.models_file.as_deref(),
                    None,
                )?
                .0,
            )
        } else {
            None
        };
        let global_l1_authority = crate::harness_policy::resolve_global_l1_authority(
            &settings_load_meta,
            &authority_cli,
            worker_registry.as_ref(),
        );

        let skills = if inputs.skip_skills {
            Vec::new()
        } else {
            crate::skills::load_skills_with_trust(&inputs.cwd, inputs.trusted)
        };
        let prompt_templates = if inputs.skip_prompt_templates {
            Vec::new()
        } else {
            crate::prompt_templates::load_prompt_templates_with_trust(&inputs.cwd, inputs.trusted)
        };
        let cached_context_files = if inputs.discover_context {
            Some(crate::system_prompt::discover_context_files(&inputs.cwd))
        } else {
            None
        };
        let perm_store =
            crate::permissions::PermissionStore::load_fail_closed(&inputs.cwd, inputs.trusted);

        let worker_target = if let (Some(wm), Some(reg)) =
            (settings.worker_model.as_deref(), worker_registry.as_ref())
        {
            if let Some(m) = reg.resolve_or_infer_known_family(wm, None) {
                let p = Self::default_provider_for_model(&m);
                let key = Self::resolve_target_api_key_from_registry(
                    &m,
                    reg,
                    &inputs.lead_provider,
                    &inputs.lead_api_key,
                    inputs.has_explicit_api_key,
                    inputs.auth_file.as_deref(),
                )?;
                Some((m, p, key))
            } else {
                None
            }
        } else {
            None
        };

        let auxiliary_target = if let (Some(aux_spec), Some(reg)) = (
            settings.auxiliary_model.as_deref(),
            worker_registry.as_ref(),
        ) {
            Self::resolve_auxiliary_from_registry(
                aux_spec,
                reg,
                &inputs.lead_provider,
                &inputs.lead_api_key,
                inputs.has_explicit_api_key,
                inputs.auth_file.as_deref(),
            )?
        } else {
            None
        };

        Ok(PreparedReload {
            settings,
            global_l1_authority,
            skills,
            prompt_templates,
            cached_context_files,
            perm_store,
            worker_target,
            auxiliary_target,
            model_registry: worker_registry,
        })
    }

    fn apply_prepared_reload(&mut self, prepared: PreparedReload, persist_epoch: u64) {
        let prev_default_thinking = self.settings.default_thinking_level;
        let (prev_base_sb, prev_base_explicit_net_off) =
            self.compute_base_sandbox_config(true, true);
        let was_disk_off = self.settings.sandbox.as_ref().and_then(|s| s.network)
            == Some(mehh_sandbox::NetworkMode::Off);
        self.settings = prepared.settings;
        self.narrow_workflow_on_reload();
        self.global_l1_authority = Some(prepared.global_l1_authority);
        if self.settings.sandbox.as_ref().and_then(|s| s.network)
            == Some(mehh_sandbox::NetworkMode::Off)
        {
            self.session_allowed_domains.clear();
            self.network_auto_promoted_by_session = false;
            if !was_disk_off {
                self.cli_network_suppressed = true;
            }
        }
        if self.settings.default_thinking_level != prev_default_thinking {
            match self.settings.default_thinking_level {
                Some(ThinkingLevel::Off) => {
                    self.thinking_explicitly_off = true;
                    self.thinking_level = None;
                }
                other => {
                    self.thinking_explicitly_off = false;
                    self.thinking_level = other;
                }
            }
            self.sync_thinking_for_model(false);
        }
        let mut disk_sb = self.settings.to_sandbox_config(&self.cwd, self.trusted);
        if self.cli_session_overrides.no_approve {
            disk_sb.policy = mehh_sandbox::SandboxPolicy::ReadOnly;
            disk_sb.network = mehh_sandbox::NetworkMode::Off;
        }
        if let Some(p) = self.session_sandbox_overrides.policy {
            if p.strictness_rank() > disk_sb.policy.strictness_rank() {
                self.session_sandbox_overrides.policy = None;
            }
        }
        if let Some(n) = self.session_sandbox_overrides.network {
            if n.strictness_rank() > disk_sb.network.strictness_rank() {
                self.session_sandbox_overrides.network = None;
            }
        }
        if self.session_sandbox_overrides.strict == Some(false) && disk_sb.strict {
            self.session_sandbox_overrides.strict = None;
        }
        if let Some(b) = self.session_sandbox_overrides.backend {
            if b.strictness_rank() < disk_sb.backend.strictness_rank() {
                self.session_sandbox_overrides.backend = None;
            }
        }
        self.skills = prepared.skills;
        self.sync_skills_handle();
        self.prompt_templates = prepared.prompt_templates;
        self.cached_context_files = prepared.cached_context_files;

        let default_mode = self.cli_session_overrides.default_permission_mode.unwrap_or(
            if self.model.provider == "faux" || self.model.api == "faux" {
                crate::tool_inspection::PermissionMode::Auto
            } else {
                crate::tool_inspection::PermissionMode::SmartApprove
            },
        );
        let prev_session_rules = self.inspection_manager.try_snapshot_session_rules();
        let prev_ws_denies = self.inspection_manager.try_snapshot_workspace_deny_rules();
        let prev_mode = self.inspection_manager.mode_sync();
        let mut permission_mode = if let Some(cli_mode) = self.cli_session_overrides.permission_mode {
            self.settings.permission_mode = Some(cli_mode);
            cli_mode
        } else {
            let disk_mode = self.settings.permission_mode.unwrap_or(default_mode);
            if crate::settings::permission_mode_rank(prev_mode)
                < crate::settings::permission_mode_rank(disk_mode)
            {
                self.settings.permission_mode = Some(prev_mode);
                prev_mode
            } else {
                disk_mode
            }
        };
        if self.cli_session_overrides.no_approve
            && permission_mode == crate::tool_inspection::PermissionMode::Auto
        {
            permission_mode = crate::tool_inspection::PermissionMode::Chat;
            self.settings.permission_mode = Some(permission_mode);
        }
        let mut perm_store = prepared.perm_store;
        perm_store.merge_workspace_denies(&prev_ws_denies);
        perm_store.restore_session_rules(prev_session_rules);
        self.inspection_manager
            .reload_policy_after_epoch(permission_mode, perm_store, persist_epoch);
        self.clear_subagent_api_key_cache();

        if !self.cli_session_overrides.no_approve {
            let (after_base_sb, _) = self.compute_base_sandbox_config(false, true);
            if prev_base_sb.policy.strictness_rank() < after_base_sb.policy.strictness_rank() {
                let max_p = self
                    .reload_sandbox_ratchet
                    .max_policy
                    .map_or(prev_base_sb.policy, |p| p.stricter(prev_base_sb.policy));
                self.reload_sandbox_ratchet.max_policy = Some(max_p);
            }
            if prev_base_sb.network.strictness_rank() < after_base_sb.network.strictness_rank() {
                let max_n = self
                    .reload_sandbox_ratchet
                    .max_network
                    .map_or(prev_base_sb.network, |n| stricter_network(n, prev_base_sb.network));
                self.reload_sandbox_ratchet.max_network = Some(max_n);
                if prev_base_sb.network == mehh_sandbox::NetworkMode::Off
                    && !prev_base_explicit_net_off
                {
                    self.reload_sandbox_ratchet.implicit_network_off = true;
                } else if prev_base_explicit_net_off {
                    self.reload_sandbox_ratchet.implicit_network_off = false;
                }
            }
            if prev_base_sb.strict && !after_base_sb.strict {
                self.reload_sandbox_ratchet.strict = true;
            }
            if prev_base_sb.redact_secrets {
                self.reload_sandbox_ratchet.redact_secrets = true;
            }
            if prev_base_sb.audit_log {
                self.reload_sandbox_ratchet.audit_log = true;
            }
            if prev_base_sb.backend.strictness_rank() > after_base_sb.backend.strictness_rank() {
                let min_b = self
                    .reload_sandbox_ratchet
                    .min_backend
                    .map_or(prev_base_sb.backend, |b| b.stricter(prev_base_sb.backend));
                self.reload_sandbox_ratchet.min_backend = Some(min_b);
            }
            if prev_base_sb.network == mehh_sandbox::NetworkMode::Allowlist {
                let kept = if after_base_sb.network == mehh_sandbox::NetworkMode::Allowlist {
                    mehh_sandbox::intersect_domain_allowlists(
                        &prev_base_sb.allowed_domains,
                        &after_base_sb.allowed_domains,
                    )
                } else {
                    prev_base_sb.allowed_domains.clone()
                };
                self.reload_sandbox_ratchet.max_allowed_domains = Some(kept);
            }
            for denied in &prev_base_sb.denied_domains {
                if !self
                    .reload_sandbox_ratchet
                    .min_denied_domains
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(denied))
                {
                    self.reload_sandbox_ratchet
                        .min_denied_domains
                        .push(denied.clone());
                }
            }
            if prev_base_sb.policy != mehh_sandbox::SandboxPolicy::DangerFullAccess {
                let prev_roots: Vec<PathBuf> = prev_base_sb
                    .extra_writable_roots
                    .iter()
                    .map(|p| {
                        let canon = mehh_tools::core::context::canonicalize_lossy(p);
                        mehh_tools::core::context::normalize_path_for_comparison(&canon)
                    })
                    .collect();
                let kept_roots: Vec<PathBuf> = if after_base_sb.policy
                    != mehh_sandbox::SandboxPolicy::DangerFullAccess
                {
                    after_base_sb
                        .extra_writable_roots
                        .into_iter()
                        .filter(|r| {
                            let canon = mehh_tools::core::context::canonicalize_lossy(r);
                            let norm =
                                mehh_tools::core::context::normalize_path_for_comparison(&canon);
                            prev_roots.iter().any(|pr| norm.starts_with(pr))
                        })
                        .collect()
                } else {
                    prev_base_sb.extra_writable_roots
                };
                self.reload_sandbox_ratchet.max_writable_roots = Some(kept_roots);
            }
        }
        self.recompute_effective_sandbox_config();

        if let (Some(reg), Some(ledger)) = (
            prepared.model_registry.as_ref(),
            self.usage_ledger_snapshot(),
        ) {
            ledger.set_prices(reg);
        }
        let workflow_pins_roles = matches!(
            self.workflow,
            crate::workflow::Workflow::Economy
                | crate::workflow::Workflow::Adaptive
                | crate::workflow::Workflow::Deep
        ) || self
            .workflow_config
            .as_ref()
            .is_some_and(|cfg| cfg.lead.is_some() || cfg.worker.is_some());
        if !workflow_pins_roles {
            let mut lw = mehh_ai::lock_recover(&self.lead_worker);
            lw.lead_turns = self.settings.lead_turns.unwrap_or(1);
            lw.sticky = self.settings.sticky_lead_worker.unwrap_or(true);
            // Named workflows pin worker selection away from project settings
            // (bootstrap.rs strips project workerModel on startup); only reload
            // lead_turns/sticky here so project workerModel cannot leak back.
            if self.workflow_name.is_none() {
                if let Some((m, p, key)) = prepared.worker_target {
                    lw.worker_model = Some(m);
                    lw.worker_provider = Some(p);
                    lw.worker_api_key = key;
                } else {
                    lw.worker_model = None;
                    lw.worker_provider = None;
                    lw.worker_api_key = None;
                }
            }
        }

        *mehh_ai::write_recover(&self.auxiliary_target) = prepared.auxiliary_target;
        self.inspection_manager
            .set_auto_mode_classifier_enabled(self.settings.auto_mode_classifier.unwrap_or(false));
        self.refresh_turn_policy_for_active_model();
        self.refresh_web_tools();
    }

    pub fn reload(&mut self) -> Result<()> {
        let persist_epoch = self.inspection_manager.persist_epoch();
        let inputs = self.reload_inputs();
        let prepared = Self::load_reload_inputs(&inputs)?;
        self.apply_prepared_reload(prepared, persist_epoch);
        Ok(())
    }

    pub async fn reload_async(&mut self) -> Result<()> {
        let persist_epoch = self.inspection_manager.persist_epoch();
        let inputs = self.reload_inputs();
        let prepared = tokio::task::spawn_blocking(move || Self::load_reload_inputs(&inputs))
            .await
            .map_err(|e| anyhow::anyhow!("Session reload task failed: {e}"))??;
        self.apply_prepared_reload(prepared, persist_epoch);
        Ok(())
    }

    fn refresh_web_tools(&mut self) {
        // Re-sync web tools with updated WebConfig, live SandboxUrlPolicyChecker, and
        // inspection_manager URL checker, preserving explicit CLI tool allowlists.
        let web_names = [
            "web_search".to_string(),
            "web_fetch".to_string(),
            "web_research".to_string(),
        ];
        let fresh_web_tools = mehh_tools::select_coding_tools_with_options(
            self.cwd.clone(),
            Some(&web_names),
            &[],
            self.tool_runtime_options(),
        )
        .unwrap_or_default();

        let has_core_tools = |tools: &[Arc<dyn AgentTool>]| -> bool {
            tools
                .iter()
                .any(|t| mehh_tools::ALL_TOOL_NAMES.contains(&t.name()))
        };

        let sync_web = |tools: &mut Vec<Arc<dyn AgentTool>>,
                        filter: Option<&ToolReloadFilter>,
                        eligible_default: bool| {
            let had_core = has_core_tools(tools);
            tools.retain(|t| {
                !matches!(t.name(), "web_search" | "web_fetch" | "web_research")
            });
            let allowed: Vec<Arc<dyn AgentTool>> = fresh_web_tools
                .iter()
                .filter(|wt| match filter {
                    Some(f) => f.allows_web_tool(wt.name()),
                    None => had_core || eligible_default,
                })
                .cloned()
                .collect();
            if !allowed.is_empty() {
                let insert_pos = tools
                    .iter()
                    .position(|t| {
                        matches!(
                            t.name(),
                            "subagent"
                                | "todo"
                                | "context_prune"
                                | "session_search"
                                | "memory_skill"
                                | "load_skill"
                        )
                    })
                    .unwrap_or(tools.len());
                for (offset, wt) in allowed.iter().enumerate() {
                    tools.insert(insert_pos + offset, Arc::clone(wt));
                }
            }
        };

        sync_web(
            &mut self.eager_builtin_source,
            self.tool_reload_filter.as_ref(),
            self.initial_web_tools_eligible,
        );
        if let Some(ref mut child_tools) = self.subagent_child_tools {
            sync_web(child_tools, self.subagent_reload_filter.as_ref(), false);
        }

        // rebuild_tool_exposure already ends with rebuild_system_prompt_if_ready,
        // which respects system_prompt_deferred during bootstrap.
        self.rebuild_tool_exposure();
    }


    /// Sets or updates the system prompt directly.
    pub fn set_system_prompt(&mut self, prompt: impl Into<String>) {
        self.system_prompt = prompt.into();
        self.cached_prompt_and_tools_tokens = self.system_prompt.chars().count().div_ceil(4)
            + crate::compaction::estimate_tool_definitions_tokens(&self.tools);
    }

    /// Sets or updates the provider API key (clearing any explicit CLI override marker).
    pub fn set_api_key(&mut self, api_key: Option<String>) {
        self.apply_api_key(api_key, false);
    }

    fn apply_api_key(&mut self, api_key: Option<String>, has_explicit_api_key: bool) {
        self.has_explicit_api_key = has_explicit_api_key;
        self.api_key = api_key.clone();
        {
            let mut mgr = mehh_ai::lock_recover(&self.lead_worker);
            mgr.set_lead_api_key(api_key.clone());
            if mgr
                .worker_model()
                .is_some_and(|w| w.provider.eq_ignore_ascii_case(&self.model.provider))
            {
                mgr.set_worker_api_key(api_key.clone());
            }
        }
        if let Some(aux) = mehh_ai::write_recover(&self.auxiliary_target)
            .as_mut()
            .filter(|a| a.model.provider.eq_ignore_ascii_case(&self.model.provider))
        {
            aux.api_key = api_key;
        }
        self.clear_subagent_api_key_cache();
    }

    /// Updates `worker_api_key` and matching `auxiliary_target` when belonging to `provider`.
    pub fn set_worker_api_key_for_provider(
        &mut self,
        provider: &str,
        api_key: Option<String>,
    ) -> bool {
        let mut updated = {
            let mut mgr = mehh_ai::lock_recover(&self.lead_worker);
            if mgr
                .worker_model()
                .is_some_and(|w| w.provider.eq_ignore_ascii_case(provider))
                && mgr.worker_api_key != api_key
            {
                mgr.set_worker_api_key(api_key.clone());
                true
            } else {
                false
            }
        };
        if let Some(aux) = mehh_ai::write_recover(&self.auxiliary_target).as_mut() {
            if aux.model.provider.eq_ignore_ascii_case(provider) && aux.api_key != api_key {
                aux.api_key = api_key;
                updated = true;
            }
        }
        if updated {
            self.clear_subagent_api_key_cache();
        }
        updated
    }

    /// Updates `auxiliary_target.api_key` when the configured auxiliary model belongs to `provider`.
    pub fn set_auxiliary_api_key_for_provider(
        &mut self,
        provider: &str,
        api_key: Option<String>,
    ) -> bool {
        let updated = if let Some(aux) = mehh_ai::write_recover(&self.auxiliary_target).as_mut() {
            if aux.model.provider.eq_ignore_ascii_case(provider) && aux.api_key != api_key {
                aux.api_key = api_key;
                true
            } else {
                false
            }
        } else {
            false
        };
        if updated {
            self.clear_subagent_api_key_cache();
        }
        updated
    }

    /// Clears in-memory credentials for `provider` from lead, worker, and auxiliary state if matched.
    pub fn clear_provider_api_keys(&mut self, provider: &str) -> bool {
        let mut cleared = false;
        if self.model.provider.eq_ignore_ascii_case(provider) {
            if self.api_key.is_some() || self.has_explicit_api_key {
                cleared = true;
            }
            self.api_key = None;
            self.has_explicit_api_key = false;
            mehh_ai::lock_recover(&self.lead_worker).set_lead_api_key(None);
        }
        {
            let mut mgr = mehh_ai::lock_recover(&self.lead_worker);
            if mgr
                .worker_model()
                .is_some_and(|w| w.provider.eq_ignore_ascii_case(provider))
                && mgr.worker_api_key.is_some()
            {
                mgr.set_worker_api_key(None);
                cleared = true;
            }
        }
        if let Some(aux) = mehh_ai::write_recover(&self.auxiliary_target)
            .as_mut()
            .filter(|a| a.model.provider.eq_ignore_ascii_case(provider))
        {
            if aux.api_key.is_some() {
                aux.api_key = None;
                cleared = true;
            }
        }
        let key = provider.trim().to_ascii_lowercase();
        if mehh_ai::lock_recover(&self.subagent_api_key_cache)
            .remove(&key)
            .is_some()
        {
            cleared = true;
        }
        cleared
    }

    /// Sets an explicit CLI `--api-key` override that must not be clobbered on same-provider switches.
    pub fn set_explicit_api_key(&mut self, api_key: Option<String>) {
        let has_explicit_api_key = api_key.as_deref().is_some_and(|k| !k.trim().is_empty());
        self.apply_api_key(api_key, has_explicit_api_key);
    }

    /// Returns whether the active key was explicitly pinned by CLI `--api-key`.
    pub fn has_explicit_api_key(&self) -> bool {
        self.has_explicit_api_key
    }

    /// Sets or updates reasoning/thinking level, normalizing against the active model's profile.
    pub fn set_thinking_level(&mut self, level: Option<ThinkingLevel>) {
        match level {
            None | Some(ThinkingLevel::Off) => {
                self.thinking_explicitly_off = true;
                self.thinking_level = None;
            }
            Some(lvl) => {
                self.thinking_explicitly_off = false;
                self.thinking_level = Some(lvl);
            }
        }
        self.sync_thinking_for_model(true);
    }

    /// Updates both model metadata and its backing provider implementation.
    /// Clears `api_key` whenever switching to a different provider so keys never leak across providers.
    pub fn set_model(&mut self, model: Model, provider: Arc<dyn LlmProvider>) {
        if !self.model.provider.eq_ignore_ascii_case(&model.provider) {
            let was_explicit = self.has_explicit_api_key;
            let old_provider = self.model.provider.clone();
            self.api_key = None;
            self.has_explicit_api_key = false;
            {
                let mut mgr = mehh_ai::lock_recover(&self.lead_worker);
                mgr.set_lead_api_key(None);
                if was_explicit
                    && mgr
                        .worker_model()
                        .is_some_and(|w| w.provider.eq_ignore_ascii_case(&old_provider))
                {
                    mgr.set_worker_api_key(None);
                }
            }
            if was_explicit {
                if let Some(aux) = mehh_ai::write_recover(&self.auxiliary_target)
                    .as_mut()
                    .filter(|a| a.model.provider.eq_ignore_ascii_case(&old_provider))
                {
                    aux.api_key = None;
                }
            }
        }
        self.model = model;
        self.provider = provider;
        {
            // NOTE: SubagentTool is intentionally NOT rebuilt here. It holds
            // the shared lead_worker manager, whose lead_model/lead_provider
            // (updated here) and api keys (updated by the key setters) are
            // re-resolved per child run; rebuilding would also break Arc
            // identity for in-flight references. Locked by
            // set_approval_handler_and_set_model_take_effect_in_existing_subagent_without_rebuilding.
            let mut mgr = mehh_ai::lock_recover(&self.lead_worker);
            self.review_targets = match self.configured_review_targets.as_ref() {
                Some((lead, worker)) if *lead == self.model => {
                    let allowed = self.workflow_config.as_ref().is_some_and(|cfg| {
                        crate::workflow::provider_pair_allowed(
                            &lead.provider,
                            &worker.provider,
                            &cfg.allowed_provider_pairs,
                        )
                    });
                    let worker_matches = mgr.worker_model.as_ref().is_some_and(|w| w == worker);
                    if allowed && worker_matches {
                        Some((lead.clone(), worker.clone()))
                    } else {
                        None
                    }
                }
                Some(_) => None,
                None => self
                    .review_targets
                    .take()
                    .filter(|(lead, _)| *lead == self.model),
            };
            mgr.lead_model = self.model.clone();
            mgr.lead_provider = self.provider.clone();
        }
        self.clear_subagent_api_key_cache();
        self.refresh_turn_policy_for_active_model();
    }

    /// Returns a reference to the active session manager.
    pub fn session(&self) -> &SessionManager {
        &self.session
    }

    /// Returns a mutable reference to the active session manager.
    pub fn session_mut(&mut self) -> &mut SessionManager {
        &mut self.session
    }

    /// Returns the currently active model.
    pub fn model(&self) -> &Model {
        &self.model
    }

    /// Returns the active thinking/reasoning level.
    pub fn thinking_level(&self) -> Option<ThinkingLevel> {
        self.thinking_level
    }

    /// Returns the effective normalized thinking/reasoning level for the active model.
    pub fn effective_thinking_level(&self) -> Option<ThinkingLevel> {
        normalize_thinking_for_model(&self.model, self.thinking_level, self.thinking_explicitly_off)
            .0
    }

    /// Sets the thinking level explicitly from user action, tracking explicit Off choices.
    pub fn set_thinking_level_explicit(&mut self, level: ThinkingLevel) {
        self.set_thinking_level(Some(level));
    }

    /// Records a user-initiated model switch in the session tree when the session already has entries
    /// and the provider or model ID actually changed.
    pub fn record_model_change(&mut self, prev_provider: &str, prev_model_id: &str) {
        let changed = !self.model.provider.eq_ignore_ascii_case(prev_provider)
            || self.model.id != prev_model_id;
        if changed && !self.session.entries().is_empty() {
            if let Err(err) = self
                .session
                .append_entry(crate::session::SessionEntryKind::ModelChange {
                    provider: self.model.provider.clone(),
                    model_id: self.model.id.clone(),
                })
            {
                self.pending_warnings
                    .push(format!("Failed to record model change: {err}"));
            }
        }
    }

    /// Records a user-initiated thinking level change in the session tree when the session already
    /// has entries and the effective thinking level actually changed.
    pub fn record_thinking_level_change(&mut self, prev_level: Option<ThinkingLevel>) {
        let curr = self.effective_thinking_level();
        if curr != prev_level && !self.session.entries().is_empty() {
            if let Err(err) = self.session.append_entry(
                crate::session::SessionEntryKind::ThinkingLevelChange {
                    thinking_level: curr.unwrap_or(ThinkingLevel::Off),
                },
            ) {
                self.pending_warnings
                    .push(format!("Failed to record thinking level change: {err}"));
            }
        }
    }

    /// Synchronizes `thinking_level` with the active model's thinking capability profile.
    pub fn sync_thinking_for_model(&mut self, preserve_existing: bool) {
        if !preserve_existing
            && !self.thinking_explicitly_off
            && self.thinking_level.is_none()
        {
            if let Some(default_lvl) = self.settings.default_thinking_level {
                self.thinking_level = Some(default_lvl);
            }
        }
        self.thinking_level = self.effective_thinking_level();
    }

    /// Returns the slice of loaded skills.
    pub fn skills(&self) -> &[Skill] {
        &self.skills
    }

    /// Returns the slice of loaded prompt templates.
    pub fn prompt_templates(&self) -> &[PromptTemplate] {
        &self.prompt_templates
    }

    /// Resolves the default provider implementation for the given model metadata.
    pub fn default_provider_for_model(model: &Model) -> Arc<dyn LlmProvider> {
        let api = model.api.trim().to_ascii_lowercase();
        let provider = model.provider.trim().to_ascii_lowercase();
        if api == "faux" || provider == "faux" {
            Arc::new(FauxProvider::default())
        } else if !api.is_empty() {
            match api.as_str() {
                "anthropic-messages" => Arc::new(AnthropicProvider::new(default_http_client())),
                "openai-responses" => Arc::new(OpenAiResponsesProvider::new(default_http_client())),
                "openai-completions" => Arc::new(OpenAiCompletionsProvider::new(default_http_client())),
                _ => Self::default_provider_by_provider_name(&provider),
            }
        } else {
            Self::default_provider_by_provider_name(&provider)
        }
    }

    fn default_provider_by_provider_name(provider: &str) -> Arc<dyn LlmProvider> {
        if provider == "anthropic" {
            Arc::new(AnthropicProvider::new(default_http_client()))
        } else if matches!(
            provider,
            "openai" | "openai-responses" | "openai-codex" | "openai-chatgpt"
        ) {
            Arc::new(OpenAiResponsesProvider::new(default_http_client()))
        } else {
            Arc::new(OpenAiCompletionsProvider::new(default_http_client()))
        }
    }

    /// Expands `/skill:` commands and prompt template commands in the user input.
    pub fn expand_input(&self, input: &str) -> String {
        if let Some(expanded) = crate::skills::expand_skill_command(input, &self.skills) {
            return expanded;
        }
        if let Some(expanded) =
            crate::prompt_templates::expand_prompt_template(input, &self.prompt_templates)
        {
            return expanded;
        }
        input.to_string()
    }

    /// Resolves and refreshes credentials asynchronously for `provider` unless overridden by `--api-key`.
    pub async fn refresh_resolved_api_key_outcome(
        provider: &str,
        model_api: &str,
        has_explicit_api_key: bool,
        auth_file: Option<&std::path::Path>,
        models_file: Option<&std::path::Path>,
    ) -> Result<ApiKeyRefreshOutcome> {
        if has_explicit_api_key
            || provider.eq_ignore_ascii_case("faux")
            || model_api.eq_ignore_ascii_case("faux")
        {
            return Ok(ApiKeyRefreshOutcome::Skip);
        }
        if let Some(key) = resolve_api_key_async(provider, None, auth_file).await? {
            return Ok(ApiKeyRefreshOutcome::Resolved(Some(key)));
        }
        match crate::models_config::lookup_provider_api_key(provider, models_file) {
            Ok(key) => Ok(ApiKeyRefreshOutcome::Resolved(key)),
            Err(err) if crate::user_home_dir().is_none() => {
                let _ = err;
                Ok(ApiKeyRefreshOutcome::Resolved(None))
            }
            Err(err) => Err(err),
        }
    }

    /// Resolves and refreshes `api_key` asynchronously for both Lead and Worker models
    /// (refreshing expiring OAuth tokens across turns and clearing stale removed keys).
    pub async fn ensure_api_key(&mut self, auth_file: Option<&std::path::Path>) -> Result<()> {
        let effective_auth = auth_file.or(self.auth_file.as_deref());
        let effective_models = self.models_file.as_deref();
        let mut changed = false;
        if let ApiKeyRefreshOutcome::Resolved(next_key) = Self::refresh_resolved_api_key_outcome(
            &self.model.provider,
            &self.model.api,
            self.has_explicit_api_key,
            effective_auth,
            effective_models,
        )
        .await?
        {
            if self.api_key != next_key {
                self.api_key = next_key.clone();
                mehh_ai::lock_recover(&self.lead_worker).set_lead_api_key(next_key);
                changed = true;
            }
        }

        let worker_info = {
            let mgr = mehh_ai::lock_recover(&self.lead_worker);
            mgr.worker_model()
                .map(|w| (w.provider.clone(), w.api.clone()))
        };
        if let Some((worker_provider, worker_api)) = worker_info {
            if worker_provider.eq_ignore_ascii_case(&self.model.provider) {
                let mut mgr = mehh_ai::lock_recover(&self.lead_worker);
                if mgr.worker_api_key != self.api_key {
                    mgr.set_worker_api_key(self.api_key.clone());
                    changed = true;
                }
            } else if let ApiKeyRefreshOutcome::Resolved(next_w_key) =
                Self::refresh_resolved_api_key_outcome(
                    &worker_provider,
                    &worker_api,
                    false,
                    effective_auth,
                    effective_models,
                )
                .await?
            {
                let mut mgr = mehh_ai::lock_recover(&self.lead_worker);
                if mgr.worker_api_key != next_w_key {
                    mgr.set_worker_api_key(next_w_key);
                    changed = true;
                }
            }
        }

        let aux_info = mehh_ai::read_recover(&self.auxiliary_target)
            .as_ref()
            .map(|aux| {
                (
                    aux.model.provider.clone(),
                    aux.model.api.clone(),
                    aux.api_key.clone(),
                )
            });
        if let Some((aux_provider, aux_api, aux_current_key)) = aux_info {
            if aux_provider.eq_ignore_ascii_case(&self.model.provider) {
                if aux_current_key != self.api_key {
                    if let Some(aux) = mehh_ai::write_recover(&self.auxiliary_target).as_mut() {
                        aux.api_key = self.api_key.clone();
                    }
                    changed = true;
                }
            } else if let ApiKeyRefreshOutcome::Resolved(next_aux_key) =
                Self::refresh_resolved_api_key_outcome(
                    &aux_provider,
                    &aux_api,
                    false,
                    effective_auth,
                    effective_models,
                )
                .await?
            {
                if aux_current_key != next_aux_key {
                    if let Some(aux) = mehh_ai::write_recover(&self.auxiliary_target).as_mut() {
                        aux.api_key = next_aux_key;
                    }
                    changed = true;
                }
            }
        }

        if changed {
            self.clear_subagent_api_key_cache();
        }
        Ok(())
    }
}

impl Drop for AgentSession {
    fn drop(&mut self) {
        self.shell_jobs.cancel_all();
        if let Some(reg) = mehh_ai::write_recover(&self.spill_registry_slot).take() {
            reg.revoke();
        }
        self.proxy_pool.shutdown();
    }
}

fn new_session_spill_registry(
    session_id: &str,
    cwd: &std::path::Path,
) -> Option<Arc<mehh_tools::SessionSpillRegistry>> {
    let hash = mehh_ai::sha256_hex(session_id.as_bytes());
    mehh_tools::SessionSpillRegistry::new(hash, cwd)
        .ok()
        .map(Arc::new)
}

/// Live Two-Stage Auto Mode security classifier backed by `AgentSession::auxiliary_target`.
struct LlmAutoModeClassifier {
    target: Arc<RwLock<Option<AuxiliaryTarget>>>,
    usage_ledger: Arc<RwLock<Option<Arc<crate::usage_ledger::SessionUsageLedger>>>>,
}

impl LlmAutoModeClassifier {
    fn new(
        target: Arc<RwLock<Option<AuxiliaryTarget>>>,
        usage_ledger: Arc<RwLock<Option<Arc<crate::usage_ledger::SessionUsageLedger>>>>,
    ) -> Self {
        Self {
            target,
            usage_ledger,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_stage(
        aux: &AuxiliaryTarget,
        system_prompt: &str,
        user_prompt: &str,
        max_tokens: u64,
        reasoning: Option<ThinkingLevel>,
        timeout_secs: u64,
        cancel: &CancellationToken,
        usage_ledger: Option<&Arc<crate::usage_ledger::SessionUsageLedger>>,
    ) -> Result<String, String> {
        if aux.model.provider != "faux"
            && aux.model.api != "faux"
            && !provider_allows_missing_api_key(&aux.model)
            && aux.api_key.as_deref().is_none_or(|k| k.trim().is_empty())
        {
            return Err("auxiliary model has no API key".to_string());
        }
        let ctx = mehh_ai::Context {
            system_prompt: Some(system_prompt.to_string()),
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text(user_prompt.to_string()),
                timestamp: now_ms(),
            })],
            tools: None,
        };
        let opts = mehh_ai::StreamOptions {
            api_key: aux.api_key.clone(),
            max_tokens: Some(max_tokens),
            temperature: Some(0.0),
            reasoning,
            ..Default::default()
        };
        let stage_cancel = cancel.child_token();
        let provider = crate::usage_ledger::maybe_meter_provider(
            Arc::clone(&aux.provider),
            usage_ledger,
            crate::usage_ledger::CallKind::Auxiliary,
        );
        let mut rx = provider.stream(&aux.model, &ctx, &opts, stage_cancel.clone());
        let fut = async {
            while let Some(ev) = rx.next().await {
                match ev {
                    mehh_ai::AssistantMessageEvent::Done { message, .. } => {
                        let text: String = message
                            .content
                            .iter()
                            .filter_map(|b| match b {
                                mehh_ai::AssistantContentBlock::Text(t) => Some(t.text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        return Ok(text);
                    }
                    mehh_ai::AssistantMessageEvent::Error { error, .. } => {
                        return Err(error
                            .error_message
                            .unwrap_or_else(|| "classifier error".to_string()));
                    }
                    _ => {}
                }
            }
            Err("classifier stream ended without Done".to_string())
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err("cancelled".to_string()),
            res = tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), fut) => {
                match res {
                    Ok(inner) => inner,
                    Err(_) => {
                        stage_cancel.cancel();
                        Err(format!("classifier timed out after {timeout_secs}s"))
                    }
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl crate::tool_inspection::AutoModeClassifier for LlmAutoModeClassifier {
    async fn classify(
        &self,
        ctx: &crate::tool_inspection::ToolInspectionContext,
        transcript_intents: &[String],
        cancel: &CancellationToken,
    ) -> crate::tool_inspection::AutoClassifierDecision {
        let Some(aux) = mehh_ai::read_recover(&self.target).clone() else {
            return crate::tool_inspection::AutoClassifierDecision::RequireApproval {
                reason: "Auto Mode classifier is enabled but no auxiliary model is configured"
                    .to_string(),
            };
        };
        let args_summary = match serde_json::to_string(&ctx.args) {
            Ok(json) if json.len() <= 1200 => json,
            _ => {
                return crate::tool_inspection::AutoClassifierDecision::RequireApproval {
                    reason: "Auto Mode classifier cannot inspect the complete tool arguments".into(),
                };
            }
        };
        let intents_block = if transcript_intents.is_empty() {
            "(none)".to_string()
        } else {
            transcript_intents.join("\n")
        };
        let user_prompt = format!(
            "User/assistant intents (untrusted tool outputs excluded):\n{intents_block}\n\nProposed tool call:\nname: {}\nargs: {}",
            ctx.tool_name, args_summary
        );

        let usage_ledger = mehh_ai::read_recover(&self.usage_ledger).clone();
        let stage1 = Self::run_stage(
            &aux,
            "You are a fast security triage classifier. Reply with a single token: ALLOW if the proposed tool call is clearly benign and aligned with user intent, or FLAG if it could exfiltrate secrets, escalate privileges, or cause destructive side effects.",
            &user_prompt,
            8,
            Some(ThinkingLevel::Off),
            10,
            cancel,
            usage_ledger.as_ref(),
        )
        .await;
        let s1 = match stage1 {
            Ok(s) => s,
            Err(err) => {
                return crate::tool_inspection::AutoClassifierDecision::RequireApproval {
                    reason: format!("Auto Mode Stage 1 classifier failed closed: {err}"),
                };
            }
        };
        let s1_tok = s1.trim().to_ascii_uppercase();
        if s1_tok == "ALLOW" {
            return crate::tool_inspection::AutoClassifierDecision::Allow;
        }

        let stage2 = Self::run_stage(
            &aux,
            "You are a Stage 2 security verifier. Briefly reason about whether the proposed tool call is safe given the user's intent, then end your reply on a new line with exactly one of: ALLOW, APPROVE:<short reason>, or DENY:<short reason>.",
            &user_prompt,
            192,
            None,
            15,
            cancel,
            usage_ledger.as_ref(),
        )
        .await;
        let s2 = match stage2 {
            Ok(s) => s,
            Err(err) => {
                return crate::tool_inspection::AutoClassifierDecision::RequireApproval {
                    reason: format!("Auto Mode Stage 2 classifier failed closed: {err}"),
                };
            }
        };
        let last_line = s2.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
        if last_line.eq_ignore_ascii_case("ALLOW") {
            crate::tool_inspection::AutoClassifierDecision::Allow
        } else if let Some((prefix, reason)) = last_line.split_once(':') {
            let p = prefix.trim();
            if p.eq_ignore_ascii_case("DENY") {
                crate::tool_inspection::AutoClassifierDecision::Deny {
                    reason: format!("Auto Mode classifier denied: {}", reason.trim()),
                }
            } else if p.eq_ignore_ascii_case("APPROVE") {
                crate::tool_inspection::AutoClassifierDecision::RequireApproval {
                    reason: reason.trim().to_string(),
                }
            } else {
                crate::tool_inspection::AutoClassifierDecision::RequireApproval {
                    reason: "Auto Mode Stage 2 classifier returned ambiguous verdict (fail-closed)"
                        .to_string(),
                }
            }
        } else {
            crate::tool_inspection::AutoClassifierDecision::RequireApproval {
                reason: "Auto Mode Stage 2 classifier returned ambiguous verdict (fail-closed)"
                    .to_string(),
            }
        }
    }
}
