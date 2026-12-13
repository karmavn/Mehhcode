use std::sync::Arc;

use mehh_agent::AgentTool;

use super::{
    subagent_api_key, AgentSession, CODEMODE_DEFERRED_MCP_THRESHOLD, DEFERRED_MCP_TOOL_THRESHOLD,
};
use crate::subagent::SubagentTool;
use crate::tool_search::{DeferredCallTool, DeferredToolCatalog, ToolSearchTool};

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
            && t.name() != "codemode"
    });
}

impl AgentSession {
    /// Injects MCP tools (deferring large `mcp__*` toolsets behind `codemode` or `tool_search`)
    /// and optionally wraps all tools in `CodemodeTool`, rebuilding the system prompt.
    pub fn enable_mcp_and_codemode(
        &mut self,
        mcp_tools: Vec<Arc<dyn AgentTool>>,
        enable_codemode: bool,
    ) {
        self.sync_mcp_tools(mcp_tools, enable_codemode);
    }

    pub(super) fn codemode_backing_tools(&self) -> Vec<Arc<dyn AgentTool>> {
        let mut backing =
            Vec::with_capacity(self.tools.len() + self.codemode_deferred_tools.len());
        for tool in &self.tools {
            if !matches!(
                tool.name(),
                "codemode"
                    | "tool_search"
                    | "call_deferred_tool"
                    | "context_prune"
                    | "session_search"
                    | "memory_skill"
            ) {
                backing.push(Arc::clone(tool));
            }
        }
        backing.extend(self.codemode_deferred_tools.iter().cloned());
        backing
    }

    fn apply_mcp_and_codemode(
        &mut self,
        mcp_tools: Vec<Arc<dyn AgentTool>>,
        enable_codemode: bool,
    ) {
        let mcp_server_tool_count = mcp_tools
            .iter()
            .filter(|t| t.name().starts_with("mcp__"))
            .count();
        let defer_threshold = if enable_codemode {
            CODEMODE_DEFERRED_MCP_THRESHOLD
        } else {
            DEFERRED_MCP_TOOL_THRESHOLD
        };
        let defer_mcp = mcp_server_tool_count > defer_threshold;

        let (visible_mcp, deferred_mcp) = if defer_mcp {
            let mut eager = Vec::new();
            let mut deferred = Vec::new();
            for tool in mcp_tools {
                if tool.name().starts_with("mcp__") {
                    deferred.push(tool);
                } else {
                    eager.push(tool);
                }
            }
            (eager, deferred)
        } else {
            (mcp_tools, Vec::new())
        };

        if let Some(ref mut custom) = self.subagent_child_tools {
            custom.extend(visible_mcp.iter().cloned());
        }
        self.tools.extend(visible_mcp);

        if enable_codemode {
            if self.deferred_catalog.is_some() {
                self.clear_deferred_mcp_tools();
            }
            self.codemode_deferred_tools = deferred_mcp;
            self.tools.retain(|t| t.name() != "codemode");
            self.refresh_subagent_tool_only();
            let backing = self.codemode_backing_tools();
            if let Some(ref codemode) = self.codemode_tool {
                codemode.replace_tools(backing);
                self.tools.push(codemode.clone());
            } else {
                let codemode_tool = self.create_codemode_tool(backing);
                self.codemode_tool = Some(codemode_tool.clone());
                self.tools.push(codemode_tool);
            }
            self.rebuild_system_prompt_if_ready();
        } else {
            self.codemode_tool = None;
            self.codemode_deferred_tools.clear();
            self.tools.retain(|t| t.name() != "codemode");
            if defer_mcp {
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
    }

    pub(super) fn create_codemode_tool(
        &self,
        tools: Vec<Arc<dyn AgentTool>>,
    ) -> Arc<mehh_codemode::CodemodeTool> {
        let inspection_mgr = self.inspection_manager.clone();
        let approval_slot = self.approval_handler_slot.clone();
        let session_cwd = self.cwd.clone();
        let active_cancel_slot = self.active_cancel.clone();
        let audit_log = self.audit_log.clone();
        let sandbox_config = self.sandbox_config.clone();

        let mut codemode = mehh_codemode::CodemodeTool::new(tools);
        // Read the live tool list on every call: `replace_tools` must be able to
        // refresh `is_read_only` without rebuilding the interceptor.
        let live_tools = codemode.tools_handle();
        let intercept_audit = audit_log.clone();
        let intercept_sb = sandbox_config.clone();
        let interceptor: mehh_codemode::ToolCallInterceptor =
            Arc::new(move |call_id, name, args, call_cancel| {
                let inspection_mgr = inspection_mgr.clone();
                let approval_slot = approval_slot.clone();
                let session_cwd = session_cwd.clone();
                let active_cancel_slot = active_cancel_slot.clone();
                let live_tools = live_tools.clone();
                let intercept_audit = intercept_audit.clone();
                let intercept_sb = intercept_sb.clone();
                let call_id_str = call_id.to_string();
                let name_str = name.to_string();
                let args_map = args.clone();
                Box::pin(async move {
                    let is_read_only = live_tools.is_safe_for_auto_approve(&name_str, &args_map);
                    // Approval may be installed after the tool was created (TUI
                    // calls set_approval_handler on session startup).
                    let approval_h = mehh_ai::read_recover(&approval_slot).clone();
                    // Link both `call_cancel` (codemode timeout / direct execute cancel)
                    // and `active_cancel_slot` (session.abort()) without leaking tasks.
                    let (effective_cancel, _bridge_guard) =
                        match mehh_ai::lock_recover(&active_cancel_slot).clone() {
                            Some(active) if active.is_cancelled() => (active, None),
                            Some(_) if call_cancel.is_cancelled() => (call_cancel, None),
                            Some(active) => {
                                let combined = call_cancel.child_token();
                                let bridge_tok = combined.clone();
                                tokio::spawn(async move {
                                    tokio::select! {
                                        _ = active.cancelled() => bridge_tok.cancel(),
                                        _ = bridge_tok.cancelled() => {}
                                    }
                                });
                                let guard = combined.clone().drop_guard();
                                (combined, Some(guard))
                            }
                            None => (call_cancel, None),
                        };
                    let inspect_ctx = crate::tool_inspection::ToolInspectionContext {
                        tool_call_id: call_id_str,
                        tool_name: name_str,
                        args: args_map,
                        is_read_only,
                        cwd: session_cwd,
                        origin: Some("codemode".to_string()),
                    };
                    let res = inspection_mgr
                        .inspect_and_authorize_cancellable(
                            &inspect_ctx,
                            approval_h.as_deref(),
                            &effective_cancel,
                        )
                        .await;
                    if res.block {
                        crate::audit::record_blocked_tool_call(
                            Some(&intercept_audit),
                            Some(&intercept_sb),
                            &inspect_ctx.tool_call_id,
                            &inspect_ctx.tool_name,
                            &inspect_ctx.args,
                            "",
                        );
                        Err(res.reason.unwrap_or_else(|| {
                            "Tool call blocked by inspection policy".to_string()
                        }))
                    } else {
                        // Hand the approved target(s) back so the codemode executor can
                        // bind them into the nested call before the tool writes.
                        Ok(mehh_codemode::ApprovedTargets {
                            single: res.approved_path,
                            multi: res.approved_paths,
                        })
                    }
                })
            });

        let post_processor: mehh_codemode::ToolResultPostProcessor =
            Arc::new(move |call_id, tool_name, args, outcome| {
                crate::audit::redact_and_audit_tool_outcome(
                    call_id,
                    tool_name,
                    args,
                    outcome,
                    Some(&sandbox_config),
                    Some(&audit_log),
                    "",
                    None,
                )
            });

        codemode.set_interceptor(Some(interceptor));
        codemode.set_post_processor(Some(post_processor));
        Arc::new(codemode)
    }

    /// Synchronizes updated MCP tools into the session, updating deferred catalog and codemode bindings in-place.
    pub fn sync_mcp_tools(&mut self, mcp_tools: Vec<Arc<dyn AgentTool>>, enable_codemode: bool) {
        strip_mcp_tools(&mut self.tools);
        if let Some(ref mut custom) = self.subagent_child_tools {
            strip_mcp_tools(custom);
        }
        self.apply_mcp_and_codemode(mcp_tools, enable_codemode);
    }

    /// Returns the number of deferred MCP tools held inside `CodemodeTool`.
    pub fn codemode_deferred_tool_count(&self) -> usize {
        self.codemode_deferred_tools.len()
    }

    /// Returns the active CodemodeTool handle, if enabled.
    pub fn codemode_tool(&self) -> Option<Arc<mehh_codemode::CodemodeTool>> {
        self.codemode_tool.clone()
    }

    /// Returns the deferred tool catalog handle, if active.
    pub fn deferred_catalog(&self) -> Option<Arc<DeferredToolCatalog>> {
        self.deferred_catalog.clone()
    }

    /// Clears deferred `tool_search` tools prior to resynchronizing MCP tools.
    pub fn clear_deferred_mcp_tools(&mut self) {
        mehh_ai::write_recover(&self.dynamic_tools).clear();
        self.deferred_catalog = None;
        self.tools
            .retain(|t| t.name() != "tool_search" && t.name() != "call_deferred_tool");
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
        self.rebuild_system_prompt_if_ready();
    }

    pub(super) fn build_subagent_tool(&self, child_tools: Vec<Arc<dyn AgentTool>>) -> Arc<dyn AgentTool> {
        #[cfg(test)]
        self.subagent_build_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let filtered: Vec<Arc<dyn AgentTool>> = child_tools
            .into_iter()
            .filter(|t| {
                !matches!(
                    t.name(),
                    "subagent"
                        | "codemode"
                        | "tool_search"
                        | "call_deferred_tool"
                        | "context_prune"
                        | "session_search"
                        | "memory_skill"
                )
            })
            .collect();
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
        Arc::new(
            SubagentTool::new(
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
            .with_auto_verify(self.auto_verify_runtime()),
        )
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
        if let Some(ref codemode) = self.codemode_tool {
            codemode.replace_tools(self.codemode_backing_tools());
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
        if let Some(ref codemode) = self.codemode_tool {
            codemode.replace_tools(self.codemode_backing_tools());
        }
    }

    pub fn set_cache_retention(&mut self, retention: Option<mehh_ai::CacheRetention>) {
        self.settings.cache_retention = retention;
        self.refresh_subagent_tool();
    }
}
