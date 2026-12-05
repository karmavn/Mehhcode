//! Orchestrates an agent session with tool executions, model streaming, and history tracking.

mod compaction;
mod prompt;
mod tools;
#[cfg(test)]
mod tests;

use anyhow::Result;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use tokio_util::sync::CancellationToken;

use mehh_agent::AgentTool;
use mehh_ai::{
    default_http_client, now_ms, AnthropicProvider, AzureOpenAiResponsesProvider, BedrockProvider,
    FauxProvider, GoogleProvider, LlmProvider, Message, MistralProvider, Model,
    OpenAiCompletionsProvider, OpenAiResponsesProvider, ThinkingLevel, UserContent, UserMessage,
};

use crate::auth::resolve_api_key_async;
use crate::prompt_templates::PromptTemplate;
use crate::session::SessionManager;
use crate::settings::Settings;
use crate::skills::Skill;
use crate::subagent::SubagentTool;
use crate::subagent_control::{SubagentControl, DEFAULT_MAX_CONCURRENT_SUBAGENTS};
use crate::tool_search::DeferredToolCatalog;

/// Returns true when `messages` is a clean turn-0 overflow (`[User, Assistant]`)
/// with no completed turns, tool executions, or drained queue messages.
pub fn can_retry_overflow_from_scratch(messages: &[Message]) -> bool {
    messages.len() == 2
        && matches!(messages[0], Message::User(_))
        && matches!(messages[1], Message::Assistant(_))
}

/// RAII guard for `AgentSession::active_cancel`.
///
/// Unless disarmed, dropping the guard cancels its `CancellationToken` and
/// clears the `active_cancel` slot (if the slot was owned by this guard).
/// Outcome of asynchronously refreshing provider credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ApiKeyRefreshOutcome {
    /// Explicit CLI `--api-key` or offline `faux` provider: caller must keep current session key.
    Skip,
    /// Dynamic lookup from auth store / environment / models config (`None` when absent/removed).
    Resolved(Option<String>),
}

struct ActiveCancelGuard {
    slot: Arc<Mutex<Option<CancellationToken>>>,
    token: CancellationToken,
    armed: bool,
}

impl ActiveCancelGuard {
    /// Installs a fresh token if `slot` is empty (armed), or borrows an existing
    /// outer token (unarmed so an inner call never clears an outer caller's token).
    fn acquire(slot: Arc<Mutex<Option<CancellationToken>>>) -> (CancellationToken, Self) {
        let mut guard = mehh_ai::lock_recover(&slot);
        if let Some(existing) = guard.as_ref() {
            let tok = existing.clone();
            drop(guard);
            return (
                tok.clone(),
                Self {
                    slot,
                    token: tok,
                    armed: false,
                },
            );
        }
        let tok = CancellationToken::new();
        *guard = Some(tok.clone());
        drop(guard);
        (
            tok.clone(),
            Self {
                slot,
                token: tok,
                armed: true,
            },
        )
    }

    /// Installs a fresh token into `slot` (armed), inheriting prior cancellation if a concurrent abort fired first.
    fn install_fresh(slot: Arc<Mutex<Option<CancellationToken>>>) -> (CancellationToken, Self) {
        let tok = CancellationToken::new();
        {
            let mut guard = mehh_ai::lock_recover(&slot);
            if guard.as_ref().is_some_and(|prev| prev.is_cancelled()) {
                tok.cancel();
            }
            *guard = Some(tok.clone());
        }
        (
            tok.clone(),
            Self {
                slot,
                token: tok,
                armed: true,
            },
        )
    }

    /// Replaces the tracked token after `prepare_prompt_content` installs a new loop token.
    fn set_token(&mut self, token: CancellationToken) {
        self.token = token;
        self.armed = true;
    }

    /// Clears the `active_cancel` slot (if armed) and disarms without cancelling the token.
    fn disarm_and_clear(&mut self) {
        if self.armed {
            self.armed = false;
            *mehh_ai::lock_recover(&self.slot) = None;
        }
    }
}

impl Drop for ActiveCancelGuard {
    fn drop(&mut self) {
        if self.armed {
            self.token.cancel();
            *mehh_ai::lock_recover(&self.slot) = None;
        }
    }
}

/// MCP tool count above which `mcp__*` tools are deferred behind `codemode` or `tool_search`.
pub const DEFERRED_MCP_TOOL_THRESHOLD: usize = 20;

/// Startup options allowing CLI callers to skip unused default tool, skill, or prompt discovery.
#[derive(Debug, Clone, Default)]
pub struct SessionInitOptions {
    pub skip_default_tools: bool,
    pub skip_skills: bool,
    pub skip_prompt_templates: bool,
    pub no_context_files: bool,
    pub custom_system_prompt: Option<String>,
    pub append_system_prompt: Option<String>,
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
    pub prompt_templates: Vec<PromptTemplate>,
    pub no_context_files: bool,
    cached_context_files: Option<Vec<(PathBuf, String)>>,
    pub(crate) cached_prompt_and_tools_tokens: usize,
    pub steering_queue: Arc<Mutex<VecDeque<Message>>>,
    pub follow_up_queue: Arc<Mutex<VecDeque<Message>>>,
    pub active_cancel: Arc<Mutex<Option<CancellationToken>>>,
    pub active_bash_cancel: Arc<Mutex<Option<CancellationToken>>>,
    pub scoped_models: Vec<Model>,
    pub trusted: bool,
    dynamic_tools: Arc<RwLock<Vec<Arc<dyn AgentTool>>>>,
    deferred_catalog: Option<Arc<DeferredToolCatalog>>,
    codemode_tool: Option<Arc<mehh_codemode::CodemodeTool>>,
    codemode_deferred_tools: Vec<Arc<dyn AgentTool>>,
    pub inspection_manager: Arc<crate::tool_inspection::ToolInspectionManager>,
    pub approval_handler: Option<Arc<dyn crate::tool_inspection::ApprovalHandler>>,
    /// Shared with the codemode and subagent interceptors so `set_approval_handler` takes
    /// effect without recreating those tools.
    approval_handler_slot: crate::tool_inspection::ApprovalHandlerSlot,
    /// Credential cache shared across `SubagentTool` runs and invalidated on key/model changes.
    subagent_api_key_cache: Arc<Mutex<std::collections::HashMap<String, Option<String>>>>,
    subagent_api_key_cache_meta: crate::subagent::ApiKeyCacheMeta,
    pub todo_state: Arc<tokio::sync::RwLock<crate::todo::TodoState>>,
    pub lead_worker: Arc<Mutex<crate::lead_worker::LeadWorkerManager>>,
    pub subagent_control: Arc<SubagentControl>,
    /// Custom child toolset set by CLI (`--tools subagent`); preserved across
    /// `refresh_subagent_tool` (e.g. `set_tools`, `sync_mcp_tools`, `reload`).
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
    /// Shared runtime sandbox policy/network configuration across tools, MCP, and subagents.
    pub sandbox_config: mehh_tools::SharedSandboxConfig,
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
    /// CLI session overrides (permission mode, worker model, lead turns, theme, skip flags) preserved across `reload()`.
    cli_session_overrides: CliSessionOverrides,
    /// Non-fatal warnings recorded during the most recent prompt turn (e.g. proactive compaction failure).
    pending_warnings: Vec<String>,
}

/// CLI sandbox flag overrides preserved independently from persisted `settings.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliSandboxOverrides {
    pub policy: Option<mehh_sandbox::SandboxPolicy>,
    pub network: Option<mehh_sandbox::NetworkMode>,
    pub allowed_domains: Vec<String>,
    pub strict: Option<bool>,
}

/// CLI session flag overrides preserved independently from persisted `settings.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliSessionOverrides {
    pub permission_mode: Option<crate::tool_inspection::PermissionMode>,
    pub default_permission_mode: Option<crate::tool_inspection::PermissionMode>,
    pub worker_model: Option<String>,
    pub lead_turns: Option<usize>,
    pub theme: Option<String>,
    pub skip_skills: bool,
    pub skip_prompt_templates: bool,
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
        if self.no_builtin || self.exclude.contains(name) {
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

        let (worker_model, worker_provider, worker_api_key) =
            if let Some(ref wm) = settings.worker_model {
                if let Ok((reg, _)) =
                    crate::models_config::ModelRegistry::load_with_discovered_or_default(None, None)
                {
                    if let Some(m) = reg.resolve(wm, None) {
                        let p = Self::default_provider_for_model(&m);
                        let key = if m.provider == "faux" || m.api == "faux" {
                            None
                        } else {
                            crate::auth::resolve_api_key(&m.provider, None, None)
                                .or_else(|| reg.provider_api_key(&m.provider).map(str::to_string))
                        };
                        (Some(m), Some(p), key)
                    } else {
                        (None, None, None)
                    }
                } else {
                    (None, None, None)
                }
            } else {
                (None, None, None)
            };

        let mut lw_mgr = crate::lead_worker::LeadWorkerManager::new(
            model.clone(),
            provider.clone(),
            worker_model,
            worker_provider,
            settings.lead_turns.unwrap_or(1),
        );
        lw_mgr.set_worker_api_key(worker_api_key.clone());
        let lead_worker = Arc::new(Mutex::new(lw_mgr));

        let subagent_control = Arc::new(SubagentControl::new(DEFAULT_MAX_CONCURRENT_SUBAGENTS));
        let todo_state = Arc::new(tokio::sync::RwLock::new(crate::todo::TodoState::default()));
        let undo_store = Arc::new(mehh_tools::EditUndoStore::new());
        inspection_manager.set_undo_store(undo_store.clone());
        let approval_handler_slot = Arc::new(RwLock::new(None));
        let subagent_api_key_cache = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let subagent_api_key_cache_meta = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let initial_sb = settings.to_sandbox_config(&cwd, trusted);
        let sandbox_config: mehh_tools::SharedSandboxConfig =
            Arc::new(RwLock::new(initial_sb.clone()));
        let audit_log = Arc::new(crate::audit::SecurityAuditLog::new(
            session.session_id().to_string(),
            initial_sb.audit_log,
        ));
        let path_policy = if trusted {
            mehh_tools::core::context::PathPolicy::Unrestricted
        } else {
            mehh_tools::core::context::PathPolicy::WorkspaceOnly(vec![cwd.clone()])
        };

        let tools = if options.skip_default_tools {
            Vec::new()
        } else {
            let web_config = settings
                .to_web_config()
                .with_url_policy_checker(inspection_manager.clone());
            let mut base_tools = mehh_tools::create_coding_tools_with_options(
                cwd.clone(),
                mehh_tools::ToolRuntimeOptions {
                    web: web_config,
                    undo_store: undo_store.clone(),
                    sandbox_config: sandbox_config.clone(),
                    path_policy,
                },
            );

            let (subagent_model, subagent_provider) = {
                let lw = mehh_ai::lock_recover(&lead_worker);
                (
                    lw.worker_model()
                        .cloned()
                        .unwrap_or_else(|| model.clone()),
                    lw.worker_provider()
                        .cloned()
                        .unwrap_or_else(|| provider.clone()),
                )
            };
            let subagent_key = if subagent_model.provider.eq_ignore_ascii_case(&model.provider) {
                None
            } else {
                worker_api_key
            };
            let subagent = Arc::new(
                SubagentTool::new(
                    cwd.clone(),
                    subagent_model,
                    subagent_provider,
                    subagent_key,
                    base_tools.clone(),
                    0,
                )
                .with_inspection_manager(inspection_manager.clone())
                .with_approval_handler_slot(approval_handler_slot.clone())
                .with_api_key_cache(subagent_api_key_cache.clone())
                .with_api_key_cache_meta(subagent_api_key_cache_meta.clone())
                .with_control(subagent_control.clone())
                .with_lead_worker(lead_worker.clone())
                .with_cache_retention(settings.cache_retention)
                .with_sandbox_config(sandbox_config.clone())
                .with_audit_log(audit_log.clone()),
            );
            base_tools.push(subagent);
            let todo_tool = Arc::new(crate::todo::TodoTool::new(todo_state.clone()));
            base_tools.push(todo_tool);
            base_tools
        };

        let cached_context_files = if trusted && !options.no_context_files {
            Some(crate::system_prompt::discover_context_files(&cwd))
        } else {
            None
        };
        let tool_names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        let system_prompt = crate::system_prompt::build_system_prompt_with_skills_and_preloaded_context(
            &cwd,
            options.custom_system_prompt.as_deref(),
            options.append_system_prompt.as_deref(),
            &tool_names,
            &skills,
            cached_context_files.as_deref().unwrap_or(&[]),
        );
        let cached_prompt_and_tools_tokens = system_prompt.chars().count().div_ceil(4)
            + crate::compaction::estimate_tool_definitions_tokens(&tools);

        Self {
            cwd,
            model,
            provider,
            session,
            settings,
            tools,
            system_prompt,
            custom_system_prompt: options.custom_system_prompt,
            append_system_prompt: options.append_system_prompt,
            api_key: None,
            has_explicit_api_key: false,
            thinking_level,
            thinking_explicitly_off,
            skills,
            prompt_templates,
            no_context_files: options.no_context_files,
            cached_context_files,
            cached_prompt_and_tools_tokens,
            steering_queue: Arc::new(Mutex::new(VecDeque::new())),
            follow_up_queue: Arc::new(Mutex::new(VecDeque::new())),
            active_cancel: Arc::new(Mutex::new(None)),
            active_bash_cancel: Arc::new(Mutex::new(None)),
            scoped_models: Vec::new(),
            trusted,
            dynamic_tools: Arc::new(RwLock::new(Vec::new())),
            deferred_catalog: None,
            codemode_tool: None,
            codemode_deferred_tools: Vec::new(),
            inspection_manager,
            approval_handler: None,
            approval_handler_slot,
            subagent_api_key_cache,
            subagent_api_key_cache_meta,
            todo_state,
            lead_worker,
            subagent_control,
            subagent_child_tools: None,
            tool_reload_filter: None,
            subagent_reload_filter: None,
            undo_store,
            sandbox_config,
            audit_log,
            session_allowed_domains: Vec::new(),
            session_denied_domains: Vec::new(),
            network_auto_promoted_by_session: false,
            cli_network_suppressed: false,
            cli_sandbox_overrides: CliSandboxOverrides::default(),
            cli_session_overrides: CliSessionOverrides {
                skip_skills: options.skip_skills,
                skip_prompt_templates: options.skip_prompt_templates,
                ..CliSessionOverrides::default()
            },
            pending_warnings: Vec::new(),
        }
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

    /// Builds [`mehh_tools::ToolRuntimeOptions`] wired to this session's live sandbox & policy handles.
    pub fn tool_runtime_options(&self) -> mehh_tools::ToolRuntimeOptions {
        let web_config = self
            .settings
            .to_web_config()
            .with_url_policy_checker(self.inspection_manager.clone());
        mehh_tools::ToolRuntimeOptions {
            web: web_config,
            undo_store: self.undo_store.clone(),
            sandbox_config: self.sandbox_config.clone(),
            path_policy: self.path_policy(),
        }
    }

    /// Recomputes live sandbox config from settings, CLI overrides, and session grants.
    pub fn recompute_effective_sandbox_config(&mut self) {
        let mut cfg = self.settings.to_sandbox_config(&self.cwd, self.trusted);
        if !self.trusted {
            cfg.policy = mehh_sandbox::SandboxPolicy::ReadOnly;
            cfg.network = mehh_sandbox::NetworkMode::Off;
            cfg.allowed_domains.clear();
            cfg.extra_writable_roots.clear();
            if let Some(strict) = self.cli_sandbox_overrides.strict {
                cfg.strict = strict;
            }
            let audit_enabled = cfg.audit_log;
            *mehh_ai::write_recover(&self.sandbox_config) = cfg;
            self.audit_log.set_enabled(audit_enabled);
            return;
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

        cfg.allowed_domains.retain(|d| {
            !self
                .session_denied_domains
                .iter()
                .any(|denied| domain_matches_denied_rule(d, denied))
        });
        for dom in &self.session_allowed_domains {
            if !cfg.allowed_domains.iter().any(|d| d.eq_ignore_ascii_case(dom)) {
                cfg.allowed_domains.push(dom.clone());
            }
        }

        if !self.cli_sandbox_overrides.allowed_domains.is_empty()
            && !cfg.allowed_domains.is_empty()
            && self.cli_sandbox_overrides.network.is_none()
            && !self.cli_network_suppressed
            && cfg.network == mehh_sandbox::NetworkMode::Off
        {
            cfg.network = mehh_sandbox::NetworkMode::Allowlist;
        }

        if self.network_auto_promoted_by_session {
            if cfg.allowed_domains.is_empty() {
                cfg.network = mehh_sandbox::NetworkMode::Off;
                self.network_auto_promoted_by_session = false;
            } else if cfg.network == mehh_sandbox::NetworkMode::Off {
                cfg.network = mehh_sandbox::NetworkMode::Allowlist;
            }
        }

        let audit_enabled = cfg.audit_log;
        *mehh_ai::write_recover(&self.sandbox_config) = cfg;
        self.audit_log.set_enabled(audit_enabled);
    }

    /// Replaces the live sandbox configuration in-place, clamping untrusted workspaces fail-closed.
    pub fn update_sandbox_config(&mut self, mut cfg: mehh_sandbox::SandboxConfig) {
        if !self.trusted {
            cfg.policy = mehh_sandbox::SandboxPolicy::ReadOnly;
            cfg.network = mehh_sandbox::NetworkMode::Off;
            cfg.allowed_domains.clear();
            cfg.extra_writable_roots.clear();
        }
        let audit_enabled = cfg.audit_log;
        *mehh_ai::write_recover(&self.sandbox_config) = cfg;
        self.audit_log.set_enabled(audit_enabled);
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

    /// Stores CLI session overrides (`--permission-mode`, `--approve`, `--worker-model`,
    /// `--lead-turns`, `--use-theme`/`--no-themes`, `--no-skills`, `--no-prompt-templates`)
    /// so `reload()` reapplies them on top of disk settings.
    pub fn set_cli_session_overrides(&mut self, overrides: CliSessionOverrides) {
        self.cli_session_overrides = overrides;
    }

    /// Updates the session permission mode interactively and clears any CLI permission override.
    pub async fn set_permission_mode(&mut self, mode: crate::tool_inspection::PermissionMode) {
        self.inspection_manager.set_mode(mode).await;
        self.settings.permission_mode = Some(mode);
        self.cli_session_overrides.permission_mode = None;
    }

    /// Updates the session theme setting interactively and clears any CLI theme override.
    pub fn set_theme_setting(&mut self, theme: String) {
        self.settings.theme = Some(theme);
        self.cli_session_overrides.theme = None;
    }

    /// Updates sandbox policy setting and recomputes effective runtime sandbox configuration.
    pub fn set_sandbox_policy_setting(
        &mut self,
        policy: mehh_sandbox::SandboxPolicy,
    ) -> anyhow::Result<()> {
        if !self.trusted && policy != mehh_sandbox::SandboxPolicy::ReadOnly {
            anyhow::bail!(
                "Untrusted workspace clamps sandbox policy to read-only. Trust the workspace first."
            );
        }
        self.settings
            .sandbox
            .get_or_insert_with(Default::default)
            .policy = Some(policy);
        self.cli_sandbox_overrides.policy = None;
        self.recompute_effective_sandbox_config();
        Ok(())
    }

    /// Updates sandbox network setting and recomputes effective runtime sandbox configuration.
    pub fn set_sandbox_network_setting(
        &mut self,
        network: mehh_sandbox::NetworkMode,
    ) -> anyhow::Result<()> {
        if !self.trusted && network != mehh_sandbox::NetworkMode::Off {
            anyhow::bail!(
                "Untrusted workspace clamps sandbox network to off. Trust the workspace first."
            );
        }
        self.settings
            .sandbox
            .get_or_insert_with(Default::default)
            .network = Some(network);
        self.cli_sandbox_overrides.network = None;
        self.cli_network_suppressed = network == mehh_sandbox::NetworkMode::Off;
        self.network_auto_promoted_by_session = false;
        self.recompute_effective_sandbox_config();
        Ok(())
    }

    /// Updates sandbox strict flag and recomputes effective runtime sandbox configuration.
    pub fn set_sandbox_strict_setting(&mut self, strict: bool) {
        self.settings
            .sandbox
            .get_or_insert_with(Default::default)
            .strict = Some(strict);
        self.cli_sandbox_overrides.strict = None;
        self.recompute_effective_sandbox_config();
    }

    /// Grants an additional egress domain for the active trusted session.
    pub fn allow_session_domain(&mut self, raw: &str) -> anyhow::Result<String> {
        if !self.trusted {
            anyhow::bail!(
                "Cannot allow egress domains while workspace is untrusted; trust the workspace first"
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
        mehh_ai::lock_recover(&self.subagent_api_key_cache_meta).clear();
    }

    #[cfg(test)]
    pub(crate) fn seed_subagent_cache_for_test(&self, provider: &str, key: Option<String>) {
        mehh_ai::lock_recover(&self.subagent_api_key_cache).insert(provider.to_string(), key);
        mehh_ai::lock_recover(&self.subagent_api_key_cache_meta)
            .insert(provider.to_string(), (std::time::Instant::now(), None));
    }

    #[cfg(test)]
    pub(crate) fn subagent_cache_counts_for_test(&self) -> (usize, usize) {
        (
            mehh_ai::lock_recover(&self.subagent_api_key_cache).len(),
            mehh_ai::lock_recover(&self.subagent_api_key_cache_meta).len(),
        )
    }

    /// Revokes a domain from both session allowlist grants and active config for this session.
    pub fn deny_session_domain(&mut self, raw: &str) -> anyhow::Result<bool> {
        let clean = mehh_sandbox::normalize_domain_pattern(raw)
            .map_err(|e| anyhow::anyhow!("Invalid domain '{raw}': {e}"))?;
        let was_present = self
            .session_allowed_domains
            .iter()
            .any(|d| domain_matches_denied_rule(d, &clean))
            || self
                .sandbox_config_snapshot()
                .allowed_domains
                .iter()
                .any(|d| domain_matches_denied_rule(d, &clean));
        self.session_allowed_domains
            .retain(|d| !domain_matches_denied_rule(d, &clean));
        if was_present && !self.session_denied_domains.contains(&clean) {
            self.session_denied_domains.push(clean);
        }
        self.recompute_effective_sandbox_config();
        Ok(was_present)
    }
}

fn domain_matches_denied_rule(domain: &str, denied: &str) -> bool {
    domain.eq_ignore_ascii_case(denied)
        || mehh_sandbox::domain_matches_pattern(domain, denied)
        || domain
            .strip_prefix("*.")
            .is_some_and(|sub| mehh_sandbox::domain_matches_pattern(sub, denied))
}

impl AgentSession {

    /// Drains non-fatal warnings collected during the most recent prompt turn
    /// (such as proactive auto-compaction failures) for callers to surface.
    pub fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_warnings)
    }

    /// Resets session-only domain grants/denials, clears activated dynamic tools and
    /// codemode KV storage, and rotates the audit log onto the active session ID.
    pub fn on_session_switched(&mut self) {
        self.pending_warnings.clear();
        self.session_allowed_domains.clear();
        self.session_denied_domains.clear();
        self.network_auto_promoted_by_session = false;
        self.inspection_manager.clear_session_rules();
        mehh_ai::write_recover(&self.dynamic_tools).clear();
        if let Some(ref codemode) = self.codemode_tool {
            mehh_ai::lock_recover(&codemode.kv_store()).clear();
        }
        self.recompute_effective_sandbox_config();
        self.audit_log
            .set_session_id(self.session.session_id().to_string());
    }

    /// Clears all ephemeral per-session state (`queues`, `todo_state`, `undo_store`,
    /// `dynamic_tools`, and session domain grants) after switching, forking, cloning, or importing.
    pub async fn finish_session_switch(&mut self) {
        self.clear_queues();
        self.todo_state.write().await.clear();
        self.undo_store.clear();
        self.on_session_switched();
    }

    /// Returns the session's shared transactional edit undo store.
    pub fn undo_store(&self) -> Arc<mehh_tools::EditUndoStore> {
        self.undo_store.clone()
    }

    /// Reverts the last recorded edit transaction using the session's shared undo store.
    pub async fn undo_last_edit(
        &self,
        force: bool,
    ) -> std::result::Result<mehh_tools::TransactionUndoReport, String> {
        let policy = self.path_policy();
        self.undo_store
            .undo_last_transaction(&policy, force, None)
            .await
    }

    /// Queues a steering user message to be processed at the next turn or tool call boundary.
    pub fn steer(&self, text: impl Into<String>) {
        let msg = Message::User(UserMessage {
            content: UserContent::Text(text.into()),
            timestamp: now_ms(),
        });
        mehh_ai::lock_recover(&self.steering_queue).push_back(msg);
    }

    /// Queues a follow-up user message to be processed once the current turn completes.
    pub fn follow_up(&self, text: impl Into<String>) {
        let msg = Message::User(UserMessage {
            content: UserContent::Text(text.into()),
            timestamp: now_ms(),
        });
        mehh_ai::lock_recover(&self.follow_up_queue).push_back(msg);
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
        let models_list: Vec<Model> = if !self.scoped_models.is_empty() {
            self.scoped_models.clone()
        } else {
            let (reg, _) =
                crate::models_config::ModelRegistry::load_with_discovered_or_default(None, None)?;
            reg.models().to_vec()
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
        let prov = Self::default_provider_for_model(&next_model);
        self.set_model(next_model.clone(), prov);
        self.sync_thinking_for_model(true);
        Ok(Some(next_model))
    }

    /// Aborts any currently running bash tool command.
    pub fn abort_bash(&self) {
        if let Some(tok) = mehh_ai::lock_recover(&self.active_bash_cancel).take() {
            tok.cancel();
        }
    }

    /// Returns the shared steering queue.
    pub fn steering_queue(&self) -> Arc<Mutex<VecDeque<Message>>> {
        self.steering_queue.clone()
    }

    /// Returns the shared follow-up queue.
    pub fn follow_up_queue(&self) -> Arc<Mutex<VecDeque<Message>>> {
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

    /// Sets or clears the interactive approval handler for tool inspection.
    pub fn set_approval_handler(
        &mut self,
        handler: Option<Arc<dyn crate::tool_inspection::ApprovalHandler>>,
    ) {
        self.approval_handler = handler;
        *mehh_ai::write_recover(&self.approval_handler_slot) = self.approval_handler.clone();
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
        self.tool_reload_filter = filter;
        self.tools = tools;
        self.subagent_child_tools = None;
        self.subagent_reload_filter = None;
        if !self.tools.iter().any(|t| t.name() == "codemode") {
            self.codemode_tool = None;
            self.codemode_deferred_tools.clear();
        }
        if self.deferred_catalog.is_some()
            && !self.tools.iter().any(|t| t.name() == "tool_search")
        {
            self.clear_deferred_mcp_tools();
        }
        self.refresh_subagent_tool();
        self.rebuild_system_prompt();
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
            crate::system_prompt::build_system_prompt_with_skills_and_preloaded_context(
                &self.cwd,
                self.custom_system_prompt.as_deref(),
                self.append_system_prompt.as_deref(),
                &tool_names,
                &self.skills,
                self.cached_context_files.as_deref().unwrap_or(&[]),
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
    pub fn reload(&mut self) -> Result<()> {
        let mut settings =
            crate::settings::SettingsManager::try_load_with_trust(&self.cwd, self.trusted)?;
        if let Some(ref wm) = self.cli_session_overrides.worker_model {
            settings.worker_model = Some(wm.clone());
        }
        if let Some(lt) = self.cli_session_overrides.lead_turns {
            settings.lead_turns = Some(lt);
        }
        if let Some(ref th) = self.cli_session_overrides.theme {
            settings.theme = Some(th.clone());
        }
        let worker_registry = if settings.worker_model.is_some() {
            Some(
                crate::models_config::ModelRegistry::load_with_discovered_or_default(None, None)?
                    .0,
            )
        } else {
            None
        };

        self.settings = settings;
        self.skills = if self.cli_session_overrides.skip_skills {
            Vec::new()
        } else {
            crate::skills::load_skills_with_trust(&self.cwd, self.trusted)
        };
        self.prompt_templates = if self.cli_session_overrides.skip_prompt_templates {
            Vec::new()
        } else {
            crate::prompt_templates::load_prompt_templates_with_trust(&self.cwd, self.trusted)
        };
        self.cached_context_files = None;

        let default_mode = self.cli_session_overrides.default_permission_mode.unwrap_or(
            if self.model.provider == "faux" || self.model.api == "faux" {
                crate::tool_inspection::PermissionMode::Auto
            } else {
                crate::tool_inspection::PermissionMode::SmartApprove
            },
        );
        let prev_session_rules = self.inspection_manager.try_snapshot_session_rules();
        let prev_mode = self.inspection_manager.mode_sync();
        let permission_mode = if let Some(cli_mode) = self.cli_session_overrides.permission_mode {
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
        let mut perm_store =
            crate::permissions::PermissionStore::load_fail_closed(&self.cwd, self.trusted);
        perm_store.restore_session_rules(prev_session_rules);
        self.inspection_manager
            .reload_policy(permission_mode, perm_store);
        self.clear_subagent_api_key_cache();

        self.recompute_effective_sandbox_config();

        {
            let mut lw = mehh_ai::lock_recover(&self.lead_worker);
            lw.lead_turns = self.settings.lead_turns.unwrap_or(1);
            if let (Some(wm), Some(reg)) = (
                self.settings.worker_model.as_deref(),
                worker_registry.as_ref(),
            ) {
                if let Some(m) = reg.resolve(wm, None) {
                    let p = Self::default_provider_for_model(&m);
                    let key = if m.provider == "faux" || m.api == "faux" {
                        None
                    } else if self.has_explicit_api_key
                        && m.provider.eq_ignore_ascii_case(&self.model.provider)
                    {
                        self.api_key.clone()
                    } else {
                        crate::auth::try_resolve_api_key(&m.provider, None, None)?
                            .or_else(|| reg.provider_api_key(&m.provider).map(str::to_string))
                            .or_else(|| {
                                if m.provider.eq_ignore_ascii_case(&self.model.provider) {
                                    self.api_key.clone()
                                } else {
                                    None
                                }
                            })
                    };
                    lw.worker_model = Some(m);
                    lw.worker_provider = Some(p);
                    lw.worker_api_key = key;
                } else {
                    lw.worker_model = None;
                    lw.worker_provider = None;
                    lw.worker_api_key = None;
                }
            } else {
                lw.worker_model = None;
                lw.worker_provider = None;
                lw.worker_api_key = None;
            }
        }

        // Re-sync web tools with updated WebConfig and live inspection_manager URL checker,
        // preserving explicit CLI tool allowlists so excluded tools are never re-injected.
        let web_config = self
            .settings
            .to_web_config()
            .with_url_policy_checker(self.inspection_manager.clone());
        let fresh_web_tools = mehh_tools::create_web_tools(web_config);

        let has_core_tools = |tools: &[Arc<dyn AgentTool>]| -> bool {
            tools.iter().any(|t| {
                matches!(
                    t.name(),
                    "read"
                        | "write"
                        | "edit"
                        | "apply_patch"
                        | "undo_edit"
                        | "bash"
                        | "grep"
                        | "find"
                        | "ls"
                        | "analyze"
                        | "web_search"
                        | "web_fetch"
                )
            })
        };

        let sync_web = |tools: &mut Vec<Arc<dyn AgentTool>>, filter: Option<&ToolReloadFilter>| {
            let had_core = has_core_tools(tools);
            tools.retain(|t| !matches!(t.name(), "web_search" | "web_fetch"));
            let allowed: Vec<Arc<dyn AgentTool>> = fresh_web_tools
                .iter()
                .filter(|wt| match filter {
                    Some(f) => f.allows_web_tool(wt.name()),
                    None => had_core,
                })
                .cloned()
                .collect();
            if !allowed.is_empty() {
                let insert_pos = tools
                    .iter()
                    .position(|t| matches!(t.name(), "subagent" | "todo" | "codemode"))
                    .unwrap_or(tools.len());
                for (offset, wt) in allowed.iter().enumerate() {
                    tools.insert(insert_pos + offset, Arc::clone(wt));
                }
            }
        };

        sync_web(&mut self.tools, self.tool_reload_filter.as_ref());
        if let Some(ref mut child_tools) = self.subagent_child_tools {
            sync_web(child_tools, self.subagent_reload_filter.as_ref());
        }

        self.refresh_subagent_tool_only();
        if let Some(ref codemode) = self.codemode_tool {
            codemode.replace_tools(self.codemode_backing_tools());
        }

        self.rebuild_system_prompt();
        Ok(())
    }


    /// Sets or updates the system prompt directly.
    pub fn set_system_prompt(&mut self, prompt: impl Into<String>) {
        self.system_prompt = prompt.into();
        self.cached_prompt_and_tools_tokens = self.system_prompt.chars().count().div_ceil(4)
            + crate::compaction::estimate_tool_definitions_tokens(&self.tools);
    }

    /// Sets or updates the provider API key (clearing any explicit CLI override marker).
    pub fn set_api_key(&mut self, api_key: Option<String>) {
        self.has_explicit_api_key = false;
        self.api_key = api_key.clone();
        {
            let mut mgr = mehh_ai::lock_recover(&self.lead_worker);
            mgr.set_lead_api_key(api_key.clone());
            if mgr
                .worker_model()
                .is_some_and(|w| w.provider.eq_ignore_ascii_case(&self.model.provider))
            {
                mgr.set_worker_api_key(api_key);
            }
        }
        self.clear_subagent_api_key_cache();
    }

    /// Updates `worker_api_key` when the configured worker model belongs to `provider`.
    pub fn set_worker_api_key_for_provider(
        &mut self,
        provider: &str,
        api_key: Option<String>,
    ) -> bool {
        let updated = {
            let mut mgr = mehh_ai::lock_recover(&self.lead_worker);
            if mgr
                .worker_model()
                .is_some_and(|w| w.provider.eq_ignore_ascii_case(provider))
                && mgr.worker_api_key != api_key
            {
                mgr.set_worker_api_key(api_key);
                true
            } else {
                false
            }
        };
        if updated {
            self.clear_subagent_api_key_cache();
        }
        updated
    }

    /// Clears in-memory credentials for `provider` from both lead and worker state if matched.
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
        let key = provider.trim().to_ascii_lowercase();
        if mehh_ai::lock_recover(&self.subagent_api_key_cache)
            .remove(&key)
            .is_some()
        {
            cleared = true;
        }
        if mehh_ai::lock_recover(&self.subagent_api_key_cache_meta)
            .remove(&key)
            .is_some()
        {
            cleared = true;
        }
        cleared
    }

    /// Sets an explicit CLI `--api-key` override that must not be clobbered on same-provider switches.
    pub fn set_explicit_api_key(&mut self, api_key: Option<String>) {
        self.has_explicit_api_key = api_key.as_deref().is_some_and(|k| !k.trim().is_empty());
        self.api_key = api_key.clone();
        {
            let mut mgr = mehh_ai::lock_recover(&self.lead_worker);
            mgr.set_lead_api_key(api_key.clone());
            if mgr
                .worker_model()
                .is_some_and(|w| w.provider.eq_ignore_ascii_case(&self.model.provider))
            {
                mgr.set_worker_api_key(api_key);
            }
        }
        self.clear_subagent_api_key_cache();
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
            self.api_key = None;
            self.has_explicit_api_key = false;
            mehh_ai::lock_recover(&self.lead_worker).set_lead_api_key(None);
        }
        self.model = model;
        self.provider = provider;
        {
            let mut mgr = mehh_ai::lock_recover(&self.lead_worker);
            mgr.lead_model = self.model.clone();
            mgr.lead_provider = self.provider.clone();
        }
        self.clear_subagent_api_key_cache();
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

    /// Synchronizes `thinking_level` with the active model's thinking capability profile.
    pub fn sync_thinking_for_model(&mut self, _preserve_existing: bool) {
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
                "mistral-conversations" => Arc::new(MistralProvider::new()),
                "azure-openai-responses" => Arc::new(AzureOpenAiResponsesProvider::new()),
                "bedrock-converse-stream" => Arc::new(BedrockProvider::new()),
                "google-vertex" | "google-generative-ai" => Arc::new(GoogleProvider::new()),
                "anthropic-messages" => Arc::new(AnthropicProvider::new(default_http_client())),
                "openai-responses" => Arc::new(OpenAiResponsesProvider::new()),
                "openai-completions" => Arc::new(OpenAiCompletionsProvider::new(default_http_client())),
                _ => Self::default_provider_by_provider_name(&provider),
            }
        } else {
            Self::default_provider_by_provider_name(&provider)
        }
    }

    fn default_provider_by_provider_name(provider: &str) -> Arc<dyn LlmProvider> {
        if provider == "mistral" {
            Arc::new(MistralProvider::new())
        } else if mehh_ai::is_azure_openai_provider(provider) {
            Arc::new(AzureOpenAiResponsesProvider::new())
        } else if provider == "amazon-bedrock" || provider == "bedrock" {
            Arc::new(BedrockProvider::new())
        } else if provider == "google" || provider == "gemini" {
            Arc::new(GoogleProvider::new())
        } else if provider == "anthropic" {
            Arc::new(AnthropicProvider::new(default_http_client()))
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
    pub(crate) async fn refresh_resolved_api_key_outcome(
        provider: &str,
        model_api: &str,
        has_explicit_api_key: bool,
        auth_file: Option<&std::path::Path>,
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
        match crate::models_config::lookup_provider_api_key(provider, None) {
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
        let mut changed = false;
        if let ApiKeyRefreshOutcome::Resolved(next_key) = Self::refresh_resolved_api_key_outcome(
            &self.model.provider,
            &self.model.api,
            self.has_explicit_api_key,
            auth_file,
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
                Self::refresh_resolved_api_key_outcome(&worker_provider, &worker_api, false, auth_file)
                    .await?
            {
                let mut mgr = mehh_ai::lock_recover(&self.lead_worker);
                if mgr.worker_api_key != next_w_key {
                    mgr.set_worker_api_key(next_w_key);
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
