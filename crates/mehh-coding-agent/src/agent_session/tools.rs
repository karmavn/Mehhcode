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

fn strip_mcp_tools(tools: &mut Vec<Arc<dyn AgentTool>>) {
    tools.retain(|t| {
        !t.name().starts_with("mcp__")
            && t.name() != "list_mcp_resources"
            && t.name() != "list_mcp_resource_templates"
            && t.name() != "read_mcp_resource"
            && t.name() != "tool_search"
            && t.name() != "call_deferred_tool"
    });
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

            let should_defer = if global_exceeded {
                if force_eager {
                    false
                } else if is_always_load {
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
            } else if force_defer {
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
            custom.extend(visible_mcp.iter().cloned());
        }
        self.tools.extend(visible_mcp);

        if !deferred_mcp.is_empty() {
            self.enable_deferred_mcp_tools(deferred_mcp);
            self.refresh_subagent_tool_only();
        } else {
            if self.deferred_catalog.is_some() {
                self.clear_deferred_mcp_tools();
            }
            self.rebuild_system_prompt_if_ready();
            self.refresh_subagent_tool_only();
        }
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
        strip_mcp_tools(&mut self.tools);
        if let Some(ref mut custom) = self.subagent_child_tools {
            strip_mcp_tools(custom);
        }
        self.mcp_deferral_policy = policy.clone();
        self.apply_mcp_tools(mcp_tools, &policy);
    }

    /// Returns the deferred tool catalog handle, if active.
    pub fn deferred_catalog(&self) -> Option<Arc<DeferredToolCatalog>> {
        self.deferred_catalog.clone()
    }

    /// Returns the active MCP deferral policy stored on the session.
    pub fn mcp_deferral_policy(&self) -> &McpDeferralPolicy {
        &self.mcp_deferral_policy
    }

    /// Clears deferred `tool_search` tools prior to resynchronizing MCP tools.
    pub fn clear_deferred_mcp_tools(&mut self) {
        mehh_ai::write_recover(&self.dynamic_tools).clear();
        self.deferred_catalog = None;
        self.tools
            .retain(|t| t.name() != "tool_search" && t.name() != "call_deferred_tool");
        self.sync_spill_hint();
    }

    /// Registers deferred tools behind cache-invariant `tool_search` and `call_deferred_tool`
    /// without mutating `dynamic_tools`.
    pub fn enable_deferred_mcp_tools(&mut self, deferred: Vec<Arc<dyn AgentTool>>) {
        if deferred.is_empty() {
            return;
        }
        let catalog = if let Some(ref existing) = self.deferred_catalog {
            existing.replace_deferred(deferred);
            Arc::clone(existing)
        } else {
            let catalog = Arc::new(DeferredToolCatalog::new(deferred));
            self.dynamic_tools = catalog.dynamic_tools_handle();
            self.deferred_catalog = Some(Arc::clone(&catalog));
            catalog
        };
        mehh_ai::write_recover(&self.dynamic_tools).clear();
        self.tools
            .retain(|t| t.name() != "tool_search" && t.name() != "call_deferred_tool");
        self.tools
            .push(Arc::new(ToolSearchTool::new_cache_invariant(Arc::clone(
                &catalog,
            ))));
        self.tools.push(Arc::new(DeferredCallTool::new(catalog)));
        self.sync_spill_hint();
        self.rebuild_system_prompt_if_ready();
    }

    pub(super) fn build_subagent_tool(&self, child_tools: Vec<Arc<dyn AgentTool>>) -> Arc<dyn AgentTool> {
        #[cfg(test)]
        self.subagent_build_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut filtered: Vec<Arc<dyn AgentTool>> = child_tools
            .into_iter()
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
            child_opts.spill_registry = None;
            child_opts.spill_hint = mehh_tools::SpillAccessHint::Disabled;
            if let Ok(fresh) = mehh_tools::select_coding_tools_with_options(
                self.cwd.clone(),
                Some(&shell_names),
                &[],
                child_opts,
            ) {
                for tool in &mut filtered {
                    if let Some(replacement) = fresh.iter().find(|f| f.name() == tool.name()) {
                        *tool = Arc::clone(replacement);
                    }
                }
            }
        }
        let (subagent_model, subagent_provider, subagent_api_key) = {
            let lw = mehh_ai::lock_recover(&self.lead_worker);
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
            (wm, wp, ak)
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
            .with_auto_verify(self.auto_verify_runtime())
            .with_proxy_pool(self.proxy_pool.clone());
        if let Some(ledger) = self.usage_ledger_snapshot() {
            sub = sub.with_usage_ledger(ledger);
        }
        Arc::new(sub)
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
        if let Some(slot) = self.tools.iter_mut().find(|t| t.name() == "subagent") {
            *slot = updated;
        } else {
            self.tools.push(updated);
        }
        self.rebuild_system_prompt_if_ready();
    }

    /// Returns the explicit child tool slice configured for subagents, if any.
    pub fn subagent_child_tools(&self) -> Option<&[Arc<dyn AgentTool>]> {
        self.subagent_child_tools.as_deref()
    }

    pub(super) fn refresh_subagent_tool_only(&mut self) {
        if !self.tools.iter().any(|t| t.name() == "subagent") {
            return;
        }
        let child_tools = self
            .subagent_child_tools
            .clone()
            .unwrap_or_else(|| self.tools.clone());
        let updated = self.build_subagent_tool(child_tools);
        if let Some(slot) = self.tools.iter_mut().find(|t| t.name() == "subagent") {
            *slot = updated;
        }
    }

    pub(super) fn refresh_subagent_tool(&mut self) {
        self.refresh_subagent_tool_only();
    }

    pub fn set_cache_retention(&mut self, retention: Option<mehh_ai::CacheRetention>) {
        self.settings.cache_retention = retention;
        self.refresh_subagent_tool();
    }
}
