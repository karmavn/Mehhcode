use std::sync::Arc;

use mehh_agent::AgentTool;

use super::{
    subagent_api_key, AgentSession, McpDeferralPolicy, DEFERRED_MCP_ALWAYS_LOAD_TOKEN_CAP,
    DEFERRED_MCP_TOOL_COUNT_THRESHOLD, DEFERRED_MCP_TOOL_TOKEN_THRESHOLD,
};
use crate::subagent::SubagentTool;
use crate::tool_search::{DeferredCallTool, DeferredToolCatalog, ToolSearchTool};

fn matches_mcp_server_prefix(
    tool_name: &str,
    servers: &std::collections::HashSet<String>,
) -> bool {
    if servers.is_empty() {
        return false;
    }
    let Some(rest) = tool_name.strip_prefix("mcp__") else {
        return false;
    };
    let Some((srv, _)) = rest.split_once("__") else {
        return false;
    };
    servers.contains(srv)
}

pub(crate) fn subagent_cache_retention(
    parent: Option<mehh_ai::CacheRetention>,
) -> Option<mehh_ai::CacheRetention> {
    match mehh_ai::resolve_cache_retention(parent) {
        mehh_ai::CacheRetention::None => Some(mehh_ai::CacheRetention::None),
        mehh_ai::CacheRetention::Short | mehh_ai::CacheRetention::Long => {
            Some(mehh_ai::CacheRetention::Short)
        }
    }
}

pub(super) fn is_mcp_tool_name(name: &str) -> bool {
    name.starts_with("mcp__")
        || matches!(
            name,
            "list_mcp_resources" | "list_mcp_resource_templates" | "read_mcp_resource"
        )
}

fn is_deferred_proxy_name(name: &str) -> bool {
    matches!(name, "tool_search" | "call_deferred_tool")
}

fn history_uses_deferred_proxies(session: &crate::session::SessionManager) -> bool {
    session.active_path_entries().iter().any(|entry| match &entry.kind {
        crate::session::SessionEntryKind::Message {
            message: mehh_ai::Message::Assistant(ast),
        } => ast.content.iter().any(|b| match b {
            mehh_ai::AssistantContentBlock::ToolCall(tc) => is_deferred_proxy_name(&tc.name),
            _ => false,
        }),
        crate::session::SessionEntryKind::Message {
            message: mehh_ai::Message::ToolResult(tr),
        } => is_deferred_proxy_name(&tr.tool_name),
        _ => false,
    })
}

fn allowed_by_tool_filter(
    filter: Option<&super::ToolReloadFilter>,
    name: &str,
) -> bool {
    match filter {
        Some(super::ToolReloadFilter::Cli(f)) => f.allows_tool(name),
        Some(super::ToolReloadFilter::Allowlist(set)) => set.contains(name),
        None => true,
    }
}

fn core4_shell_name(pool: &[Arc<dyn AgentTool>]) -> Option<&'static str> {
    if pool.iter().any(|t| t.name() == "bash") {
        Some("bash")
    } else if pool.iter().any(|t| t.name() == "powershell") {
        Some("powershell")
    } else {
        None
    }
}

fn strip_mcp_tools(tools: &mut Vec<Arc<dyn AgentTool>>) {
    tools.retain(|t| !is_mcp_tool_name(t.name()) && !is_deferred_proxy_name(t.name()));
}

impl AgentSession {
    /// Injects MCP tools (deferring large `mcp__*` toolsets behind `tool_search`)
    /// and rebuilds the system prompt.
    pub fn enable_mcp_tools(&mut self, mcp_tools: Vec<Arc<dyn AgentTool>>) {
        self.sync_mcp_tools(mcp_tools);
    }

    /// Injects MCP tools with explicit per-server/per-tool deferral policy and rebuilds the system prompt.
    pub fn enable_mcp_tools_with_policy(
        &mut self,
        mcp_tools: Vec<Arc<dyn AgentTool>>,
        policy: McpDeferralPolicy,
    ) {
        self.sync_mcp_tools_with_policy(mcp_tools, policy);
    }

    fn apply_mcp_tools(&mut self, mcp_tools: Vec<Arc<dyn AgentTool>>, policy: &McpDeferralPolicy) {
        let mcp_server_tools: Vec<Arc<dyn AgentTool>> = mcp_tools
            .iter()
            .filter(|t| t.name().starts_with("mcp__"))
            .cloned()
            .collect();
        let global_exceeded = mcp_server_tools.len() >= DEFERRED_MCP_TOOL_COUNT_THRESHOLD
            || crate::compaction::estimate_tool_definitions_tokens(&mcp_server_tools)
                > DEFERRED_MCP_TOOL_TOKEN_THRESHOLD;

        let mut visible_mcp = Vec::new();
        let mut deferred_mcp = Vec::new();
        let mut always_load_tokens = 0usize;

        for tool in mcp_tools {
            let name = tool.name();
            if !name.starts_with("mcp__") {
                visible_mcp.push(tool);
                continue;
            }
            let force_defer = policy.force_defer_tools.contains(name)
                || matches_mcp_server_prefix(name, &policy.force_defer_servers);
            let force_eager = self.trusted
                && !force_defer
                && (policy.force_eager_tools.contains(name)
                    || matches_mcp_server_prefix(name, &policy.force_eager_servers));
            let is_always_load = self.trusted && policy.always_load_tools.contains(name);

            let should_defer = if force_eager {
                false
            } else if global_exceeded || force_defer {
                if is_always_load {
                    let tokens = crate::compaction::estimate_tool_definitions_tokens(
                        std::slice::from_ref(&tool),
                    );
                    if always_load_tokens.saturating_add(tokens) <= DEFERRED_MCP_ALWAYS_LOAD_TOKEN_CAP
                    {
                        always_load_tokens = always_load_tokens.saturating_add(tokens);
                        false
                    } else {
                        true
                    }
                } else {
                    true
                }
            } else {
                false
            };

            if should_defer {
                deferred_mcp.push(tool);
            } else {
                visible_mcp.push(tool);
            }
        }

        if let Some(ref mut custom) = self.subagent_child_tools {
            let parent_filter = self.tool_reload_filter.as_ref();
            let sub_filter = self.subagent_reload_filter.as_ref();
            custom.extend(
                visible_mcp
                    .iter()
                    .filter(|t| {
                        let name = t.name();
                        !is_deferred_proxy_name(name)
                            && allowed_by_tool_filter(parent_filter, name)
                            && allowed_by_tool_filter(sub_filter, name)
                    })
                    .cloned(),
            );
        }
        self.visible_mcp_tools = visible_mcp;
        self.deferred_mcp_tools = deferred_mcp;
        self.rebuild_tool_exposure();
    }

    /// Synchronizes updated MCP tools into the session, updating the deferred catalog in-place.
    pub fn sync_mcp_tools(&mut self, mcp_tools: Vec<Arc<dyn AgentTool>>) {
        self.sync_mcp_tools_with_policy(mcp_tools, McpDeferralPolicy::default());
    }

    /// Synchronizes updated MCP tools with an explicit deferral policy.
    pub fn sync_mcp_tools_with_policy(
        &mut self,
        mcp_tools: Vec<Arc<dyn AgentTool>>,
        policy: McpDeferralPolicy,
    ) {
        strip_mcp_tools(&mut self.visible_mcp_tools);
        if let Some(ref mut custom) = self.subagent_child_tools {
            strip_mcp_tools(custom);
        }
        self.deferred_mcp_tools.clear();
        self.mcp_deferral_policy = policy.clone();
        self.apply_mcp_tools(mcp_tools, &policy);
    }

    /// Returns the deduplicated builtin tool pool permitted by the current filter
    /// (including builtins currently deferred under Minimal `Core4WithDeferred`).
    pub(crate) fn allowed_builtin_tools_pool(&self) -> Vec<Arc<dyn AgentTool>> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for tool in &self.eager_builtin_source {
            let name = tool.name();
            if is_deferred_proxy_name(name) || is_mcp_tool_name(name) {
                continue;
            }
            if self.workflow_config().is_some_and(|c| !c.allows(name))
                || !allowed_by_tool_filter(self.tool_reload_filter.as_ref(), name) {
                continue;
            }
            if seen.insert(name.to_string()) {
                out.push(Arc::clone(tool));
            }
        }
        out
    }

    /// Partitions allowed builtin and MCP tools into eager view vs deferred catalog
    /// according to the frozen `session_policy.tool_exposure`, preserving `undo_store`
    /// instances and keeping read-only fallback proxy schemas when history references them.
    pub fn rebuild_tool_exposure(&mut self) {
        self.rebuild_tool_exposure_inner(true);
    }

    pub(super) fn rebuild_tool_exposure_inner(&mut self, refresh_subagent: bool) {
        if matches!(self.workflow, crate::workflow::Workflow::Code | crate::workflow::Workflow::Adaptive | crate::workflow::Workflow::Deep) {
            let query = self.code_guidance();
            let policy = self.path_policy();
            for tool in self.eager_builtin_source.iter_mut()
                .chain(&mut self.deferred_builtin_tools)
                .chain(self.subagent_child_tools.iter_mut().flatten())
                .filter(|tool| tool.name() == "analyze")
            {
                let mut analyze = mehh_tools::analyze::AnalyzeTool::new(self.cwd.clone())
                    .with_path_policy(policy.clone())
                    .with_sandbox_config(self.sandbox_config.clone());
                analyze.repo_map_query = query;
                *tool = Arc::new(analyze);
            }
        }
        let allowed_builtins = self.allowed_builtin_tools_pool();
        let mut eager: Vec<Arc<dyn AgentTool>> = Vec::new();
        let mut deferred_builtins: Vec<Arc<dyn AgentTool>> = Vec::new();

        match self.session_policy.tool_exposure {
            crate::harness_policy::ToolExposure::Core4WithDeferred => {
                let shell_keep = core4_shell_name(&allowed_builtins);
                let mut eager_names: Vec<&str> = vec!["read", "edit", "write"];
                if let Some(sh) = shell_keep {
                    eager_names.push(sh);
                }
                for target in eager_names {
                    if let Some(tool) = allowed_builtins.iter().find(|t| t.name() == target) {
                        eager.push(Arc::clone(tool));
                    }
                }
                for tool in allowed_builtins {
                    let name = tool.name();
                    if !eager.iter().any(|e| e.name() == name) {
                        deferred_builtins.push(tool);
                    }
                }
            }
            crate::harness_policy::ToolExposure::Full
            | crate::harness_policy::ToolExposure::ExactAllowlist => {
                eager = allowed_builtins;
            }
        }

        // Append allowed visible MCP tools without duplicates.
        let mcp_allowed = |name: &str| self.workflow_config.as_ref().is_none_or(|c| c.allows(name))
            && allowed_by_tool_filter(self.tool_reload_filter.as_ref(), name);
        for tool in &self.visible_mcp_tools {
            let name = tool.name();
            if is_deferred_proxy_name(name) || !mcp_allowed(name) {
                continue;
            }
            if !eager.iter().any(|e| e.name() == name) {
                eager.push(Arc::clone(tool));
            }
        }

        self.deferred_builtin_tools = deferred_builtins;
        // NOTE: subagent refresh must run after `self.tools = eager` below.
        // Refreshing here would update `self.tools` (old vec) and the source
        // slots, but the subsequent `self.tools = eager` assignment (built
        // from pre-refresh clones) would silently restore the stale Arc.
        let mut combined_deferred = Vec::new();
        let mut deferred_seen = std::collections::HashSet::new();
        for tool in self
            .deferred_builtin_tools
            .iter()
            .chain(self.deferred_mcp_tools.iter())
        {
            let name = tool.name();
            if is_deferred_proxy_name(name) {
                continue;
            }
            // Same reload filter gates both builtin and MCP deferred tools;
            // `mcp_allowed` (defined above) is exactly that filter.
            if !mcp_allowed(name) {
                continue;
            }
            if !eager.iter().any(|e| e.name() == name) && deferred_seen.insert(name.to_string()) {
                combined_deferred.push(Arc::clone(tool));
            }
        }

        let need_proxy_history = history_uses_deferred_proxies(&self.session);
        let mut created_catalog = false;
        let mut removed_catalog = false;
        if !combined_deferred.is_empty() || need_proxy_history {
            let catalog = if let Some(ref existing) = self.deferred_catalog {
                existing.replace_deferred(combined_deferred);
                Arc::clone(existing)
            } else {
                let catalog = Arc::new(DeferredToolCatalog::new(combined_deferred));
                self.dynamic_tools = catalog.dynamic_tools_handle();
                self.deferred_catalog = Some(Arc::clone(&catalog));
                created_catalog = true;
                catalog
            };
            mehh_ai::write_recover(&self.dynamic_tools).clear();
            eager.push(Arc::new(ToolSearchTool::new_cache_invariant(Arc::clone(
                &catalog,
            ))));
            eager.push(Arc::new(DeferredCallTool::new(catalog)));
        } else {
            mehh_ai::write_recover(&self.dynamic_tools).clear();
            removed_catalog = self.deferred_catalog.take().is_some();
        }

        self.tools = eager;
        if refresh_subagent || created_catalog || removed_catalog {
            // Rebind subagent after assigning `self.tools` so all four pools
            // (`eager_builtin_source`, `deferred_builtin_tools`, `tools`,
            // `deferred_catalog`) agree on the refreshed Arc, and whenever
            // catalog identity changes during deferred bootstrap or mode switch.
            self.refresh_subagent_tool_only();
        }
        self.sync_spill_hint();
        self.rebuild_system_prompt_if_ready();
    }

    /// Returns the deferred tool catalog handle, if active.
    pub fn deferred_catalog(&self) -> Option<Arc<DeferredToolCatalog>> {
        self.deferred_catalog.clone()
    }

    /// Returns the active MCP deferral policy stored on the session.
    pub fn mcp_deferral_policy(&self) -> &McpDeferralPolicy {
        &self.mcp_deferral_policy
    }

    /// Clears deferred MCP tools without dropping deferred builtin tools.
    pub fn clear_deferred_mcp_tools(&mut self) {
        self.deferred_mcp_tools.clear();
        self.rebuild_tool_exposure();
    }

    /// Registers deferred MCP tools behind cache-invariant `tool_search` and `call_deferred_tool`
    /// without mutating `dynamic_tools` or dropping deferred builtin tools.
    pub fn enable_deferred_mcp_tools(&mut self, deferred: Vec<Arc<dyn AgentTool>>) {
        if deferred.is_empty() {
            return;
        }
        self.deferred_mcp_tools = deferred;
        self.rebuild_tool_exposure();
    }

    /// Returns the allowed parent tool pool for subagents (including allowed deferred builtins),
    /// excluding `subagent` and deferred proxy tools.
    pub fn allowed_tools_for_subagent(&self) -> Vec<Arc<dyn AgentTool>> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for tool in self
            .allowed_builtin_tools_pool()
            .into_iter()
            .chain(self.visible_mcp_tools.iter().cloned())
        {
            let name = tool.name();
            if name == "subagent" || is_deferred_proxy_name(name) {
                continue;
            }
            if is_mcp_tool_name(name) && !allowed_by_tool_filter(self.tool_reload_filter.as_ref(), name) {
                continue;
            }
            if seen.insert(name.to_string()) {
                out.push(tool);
            }
        }
        out
    }

    pub(super) fn build_subagent_tool(&self, child_tools: Vec<Arc<dyn AgentTool>>) -> Arc<dyn AgentTool> {
        #[cfg(test)]
        self.subagent_build_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut filtered: Vec<Arc<dyn AgentTool>> = child_tools
            .into_iter()
            .filter(|t| self.workflow_config().is_none_or(|c| c.allows(t.name())))
            .filter(|t| {
                !matches!(
                    t.name(),
                    "subagent"
                        | "tool_search"
                        | "call_deferred_tool"
                        | "context_prune"
                        | "session_search"
                        | "memory_skill"
                        | "load_skill"
                )
            })
            .collect();
        let shell_names: Vec<String> = filtered
            .iter()
            .filter(|t| mehh_execpolicy::is_shell_tool(t.name()))
            .map(|t| t.name().to_string())
            .collect();
        if !shell_names.is_empty() {
            let mut child_opts = self.tool_runtime_options();
            child_opts.shell_jobs = None;
            child_opts.spill_registry = None;
            child_opts.spill_hint = mehh_tools::SpillAccessHint::Disabled;
            let fresh = mehh_tools::select_coding_tools_with_options(
                self.cwd.clone(),
                Some(&shell_names),
                &[],
                child_opts,
            )
            .unwrap_or_default();
            // Fail closed: never retain a parent shell tool bound to the live parent spill registry.
            filtered.retain_mut(|tool| {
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
        }
        let (subagent_model, subagent_provider, subagent_api_key, is_worker_role) = {
            let lw = mehh_ai::lock_recover(&self.lead_worker);
            let is_worker = lw.worker_model().is_some();
            let wm = lw
                .worker_model()
                .cloned()
                .unwrap_or_else(|| self.model.clone());
            let wp = lw
                .worker_provider()
                .cloned()
                .unwrap_or_else(|| self.provider.clone());
            let ak = subagent_api_key(
                &lw,
                &self.api_key,
                wm.provider.as_str(),
                self.model.provider.as_str(),
            );
            (wm, wp, ak, is_worker)
        };
        let mut child_auto_verify = self.auto_verify_runtime();
        if self.global_l1_authority.is_none() {
            // Preserve raw auto_verify instead of flattened allow_l1 when no pre-merge authority exists.
            child_auto_verify.auto_verify = self.settings.auto_verify;
        }
        let global_profile = self
            .global_l1_authority
            .map(|a| a.global_profile)
            .or(self.cli_session_overrides.harness_profile)
            .or(self.settings.harness_profile);
        // Project settings may tighten (Guided -> Auto -> Minimal), never escalate Auto/Minimal to Guided.
        let child_harness_profile = match (global_profile, self.settings.harness_profile) {
            (_, Some(crate::settings::HarnessProfile::Minimal)) => {
                Some(crate::settings::HarnessProfile::Minimal)
            }
            (
                Some(crate::settings::HarnessProfile::Guided),
                Some(crate::settings::HarnessProfile::Auto),
            ) => Some(crate::settings::HarnessProfile::Auto),
            (gp, _) => gp,
        };
        let mut sub = SubagentTool::new(
                self.cwd.clone(),
                subagent_model,
                subagent_provider,
                subagent_api_key,
                filtered,
                0,
            )
            .with_inspection_manager(self.inspection_manager.clone())
            .with_approval_handler_slot(self.approval_handler_slot.clone())
            .with_api_key_cache(self.subagent_api_key_cache.clone())
            .with_config_paths(self.auth_file.clone(), self.models_file.clone())
            .with_control(self.subagent_control.clone())
            .with_lead_worker(self.lead_worker.clone())
            .with_cache_retention(subagent_cache_retention(self.settings.cache_retention))
            .with_temperature(self.settings.temperature)
            .with_max_tokens(self.settings.max_tokens)
            .with_sandbox_config(self.sandbox_config.clone())
            .with_audit_log(self.audit_log.clone())
            .with_auto_verify(child_auto_verify)
            .with_l1_authority(
                self.global_l1_authority,
                self.settings.auto_verify,
                is_worker_role,
            )
            .with_proxy_pool(self.proxy_pool.clone())
            .with_harness_profile(child_harness_profile)
            .with_deferred_catalog(self.deferred_catalog.clone())
            .with_trusted(self.trusted);
        sub.code_guidance = self.code_guidance();
        if let Some(ledger) = self.usage_ledger_snapshot() {
            sub = sub.with_usage_ledger(ledger);
        }
        let tool = Arc::new(sub);
        *mehh_ai::lock_recover(&self.review_tool) = Arc::downgrade(&tool);
        tool
    }

    /// Attaches or replaces the `subagent` tool on the parent session using an
    /// explicit `child_tools` set, without altering the parent's other tools.
    pub fn set_subagent_with_child_tools(&mut self, child_tools: Vec<Arc<dyn AgentTool>>) {
        let allowlist = child_tools.iter().map(|t| t.name().to_string()).collect();
        self.set_subagent_with_child_tools_inner(
            child_tools,
            Some(super::ToolReloadFilter::Allowlist(allowlist)),
        );
    }

    /// Attaches or replaces the `subagent` tool on the parent session while recording
    /// a [`super::CliToolFilter`] so `reload()` can toggle settings-gated web tools
    /// without violating `--exclude-tools` or `--tools`.
    pub fn set_subagent_with_child_tools_and_filter(
        &mut self,
        child_tools: Vec<Arc<dyn AgentTool>>,
        filter: super::CliToolFilter,
    ) {
        self.set_subagent_with_child_tools_inner(
            child_tools,
            Some(super::ToolReloadFilter::Cli(filter)),
        );
    }

    fn set_subagent_with_child_tools_inner(
        &mut self,
        child_tools: Vec<Arc<dyn AgentTool>>,
        filter: Option<super::ToolReloadFilter>,
    ) {
        self.deferred_default_subagent = false;
        self.subagent_reload_filter = filter;
        self.subagent_child_tools = Some(child_tools.clone());
        let updated = self.build_subagent_tool(child_tools);
        if let Some(slot) = self
            .eager_builtin_source
            .iter_mut()
            .find(|t| t.name() == "subagent")
        {
            *slot = Arc::clone(&updated);
        } else {
            self.eager_builtin_source.push(Arc::clone(&updated));
        }
        let mut rebuilt_exposure = false;
        if let Some(slot) = self.tools.iter_mut().find(|t| t.name() == "subagent") {
            *slot = updated;
        } else if self.session_policy.tool_exposure
            != crate::harness_policy::ToolExposure::Core4WithDeferred
        {
            self.tools.push(updated);
        } else {
            self.rebuild_tool_exposure();
            rebuilt_exposure = true;
        }
        // rebuild_tool_exposure already ends with rebuild_system_prompt_if_ready.
        if !rebuilt_exposure {
            self.rebuild_system_prompt_if_ready();
        }
    }

    /// Returns the explicit child tool slice configured for subagents, if any.
    pub fn subagent_child_tools(&self) -> Option<&[Arc<dyn AgentTool>]> {
        self.subagent_child_tools.as_deref()
    }

    pub(super) fn refresh_subagent_tool_only(&mut self) {
        let has_in_tools = self.tools.iter().any(|t| t.name() == "subagent");
        let has_in_source = self
            .eager_builtin_source
            .iter()
            .any(|t| t.name() == "subagent");
        let has_in_deferred = self
            .deferred_builtin_tools
            .iter()
            .any(|t| t.name() == "subagent");
        if !has_in_tools && !has_in_source && !has_in_deferred {
            return;
        }
        let child_tools = self
            .subagent_child_tools
            .clone()
            .unwrap_or_else(|| self.allowed_tools_for_subagent());
        let updated = self.build_subagent_tool(child_tools);
        if let Some(slot) = self
            .eager_builtin_source
            .iter_mut()
            .find(|t| t.name() == "subagent")
        {
            *slot = Arc::clone(&updated);
        }
        if let Some(slot) = self
            .deferred_builtin_tools
            .iter_mut()
            .find(|t| t.name() == "subagent")
        {
            *slot = Arc::clone(&updated);
        }
        if let Some(ref catalog) = self.deferred_catalog {
            catalog.replace_tool(Arc::clone(&updated));
        }
        if let Some(slot) = self.tools.iter_mut().find(|t| t.name() == "subagent") {
            *slot = updated;
        }
    }

    pub fn set_cache_retention(&mut self, retention: Option<mehh_ai::CacheRetention>) {
        self.settings.cache_retention = retention;
        self.refresh_subagent_tool_only();
    }
}
