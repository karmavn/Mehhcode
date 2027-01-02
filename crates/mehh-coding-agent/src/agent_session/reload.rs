use super::*;

impl AgentSession {
    /// Reloads settings, permissions, tools, skills, and prompt templates from disk,
    /// then rebuilds inspection state and the system prompt.
    pub(super) fn reload_inputs(&self) -> ReloadInputs {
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

    pub(super) fn load_reload_inputs(inputs: &ReloadInputs) -> Result<PreparedReload> {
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

    pub(super) fn apply_prepared_reload(&mut self, prepared: PreparedReload, persist_epoch: u64) {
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

    pub(super) fn refresh_web_tools(&mut self) {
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
}
