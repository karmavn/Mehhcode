use anyhow::{anyhow, Result};

use mehh_ai::Message;

use super::{ActiveCancelGuard, AgentSession};

impl AgentSession {
    /// Returns the total estimated overhead tokens for the system prompt, static tools,
    /// and any dynamically activated `tool_search` tools.
    pub(crate) fn effective_overhead_tokens(&self) -> usize {
        let dynamic_guard = mehh_ai::read_recover(&self.dynamic_tools);
        self.cached_prompt_and_tools_tokens.saturating_add(
            crate::compaction::estimate_tool_definitions_tokens(&dynamic_guard),
        )
    }

    /// Returns the context window of the currently active model (Worker when routed, else Lead).
    pub(crate) fn active_context_window(&self) -> u64 {
        let active_cw = mehh_ai::lock_recover(&self.lead_worker)
            .active_model()
            .context_window;
        if active_cw > 0 {
            active_cw
        } else {
            self.model.context_window
        }
    }

    /// Prepares proactive auto-compaction metadata synchronously when threshold is reached.
    pub fn prepare_proactive_compaction(&self) -> Option<crate::compaction::CompactionPreparation> {
        let auto_compact_enabled = self.settings.auto_compact.unwrap_or(true);
        if !auto_compact_enabled {
            return None;
        }
        let budget = crate::compaction::ContextBudget {
            context_window: self.active_context_window(),
            overhead_tokens: self.effective_overhead_tokens(),
            auto_compact_enabled,
        };
        let current_tokens = self
            .session
            .estimate_effective_context_tokens(budget.overhead_tokens);
        let comp_settings =
            crate::compaction::proactive_compaction_settings_for_tokens(current_tokens, budget)?;
        let active_entries = self.session.active_path_entries();
        crate::compaction::prepare_compaction_refs(
            &active_entries,
            comp_settings.keep_recent_tokens,
        )
    }

    /// Prepares emergency overflow compaction metadata synchronously (falling back to 1024 recent tokens).
    pub fn prepare_overflow_compaction(&self) -> Option<crate::compaction::CompactionPreparation> {
        if !self.settings.auto_compact.unwrap_or(true) {
            return None;
        }
        let comp_settings = crate::compaction::CompactionSettings::for_context_window(
            self.active_context_window(),
            true,
        );
        let active_entries = self.session.active_path_entries();
        crate::compaction::prepare_compaction_refs(
            &active_entries,
            comp_settings.keep_recent_tokens,
        )
        .or_else(|| crate::compaction::prepare_compaction_refs(&active_entries, 1024))
    }

    fn append_compaction_entry(
        &mut self,
        summary: String,
        first_kept_entry_id: String,
        tokens_before: u64,
    ) -> Result<()> {
        self.session
            .append_entry(crate::session::SessionEntryKind::Compaction {
                summary,
                first_kept_entry_id,
                tokens_before,
            })?;
        Ok(())
    }

    /// Persists a completed compaction entry into the active session branch.
    /// Returns an optional non-fatal warning if post-compaction working-checklist persistence failed.
    pub fn apply_prepared_compaction(
        &mut self,
        summary: String,
        first_kept_entry_id: String,
        tokens_before: u64,
    ) -> Result<Option<String>> {
        self.append_compaction_entry(summary, first_kept_entry_id, tokens_before)?;
        let warn = self
            .persist_working_checklist_after_compaction()
            .err()
            .map(|e| format!("Warning: failed to persist working checklist after compaction: {e}"));
        Ok(warn)
    }

    /// Async variant of [`Self::apply_prepared_compaction`] that offloads blocking disk
    /// `sync_all()` writes to `tokio::task::spawn_blocking`.
    pub async fn apply_prepared_compaction_async(
        &mut self,
        summary: String,
        first_kept_entry_id: String,
        tokens_before: u64,
    ) -> Result<Option<String>> {
        let prepared = self.session.prepare_append_entries(std::iter::once(
            crate::session::SessionEntryKind::Compaction {
                summary,
                first_kept_entry_id,
                tokens_before,
            },
        ))?;
        let _ = self.session.execute_prepared_append_async(prepared).await?;
        let warn = self
            .persist_working_checklist_after_compaction_async()
            .await
            .err()
            .map(|e| format!("Warning: failed to persist working checklist after compaction: {e}"));
        Ok(warn)
    }

    /// Runs proactive auto-compaction before a turn when enabled (default `true`).
    /// Returns a non-fatal warning string if compaction failed (never writes directly to stderr).
    #[must_use]
    pub async fn run_proactive_compaction(&mut self) -> Option<String> {
        if let Some(prep) = self.prepare_proactive_compaction() {
            if let Err(e) = self.run_prepared_compaction(prep, None).await {
                return Some(format!("Warning: proactive auto-compaction failed: {e}"));
            }
        }
        None
    }

    /// Returns true if `messages` ended due to context overflow and auto-compaction is enabled.
    pub fn is_overflow_turn(&self, messages: &[Message]) -> bool {
        if !self.settings.auto_compact.unwrap_or(true) {
            return false;
        }
        let Some((last_msg, ast)) = messages.iter().rev().find_map(|m| match m {
            Message::Assistant(ast) => Some((m, ast)),
            _ => None,
        }) else {
            return false;
        };
        let context_window =
            mehh_ai::lock_recover(&self.lead_worker).context_window_for(&ast.model, &ast.provider);
        crate::compaction::is_overflow_messages(std::slice::from_ref(last_msg), context_window, true)
    }

    fn collect_oversized_kept_tool_result_edits(
        &self,
    ) -> Vec<(String, crate::session::ContextEditableContent)> {
        if !self.settings.auto_compact.unwrap_or(true) {
            return Vec::new();
        }
        let context_window = self.active_context_window() as usize;
        if context_window == 0 {
            return Vec::new();
        }
        let overhead_tokens = self.effective_overhead_tokens();
        let current_tokens = self
            .session
            .estimate_effective_context_tokens(overhead_tokens);
        let budget = context_window.saturating_sub(256).max(1);
        if current_tokens < budget {
            return Vec::new();
        }
        let active_entries = self.session.active_path_entries();

        let kept_start = active_entries
            .iter()
            .rposition(|e| matches!(e.kind, crate::session::SessionEntryKind::Compaction { .. }))
            .and_then(|compact_pos| {
                if let crate::session::SessionEntryKind::Compaction {
                    first_kept_entry_id,
                    ..
                } = &active_entries[compact_pos].kind
                {
                    active_entries[..compact_pos]
                        .iter()
                        .position(|e| e.id == *first_kept_entry_id)
                } else {
                    None
                }
            })
            .unwrap_or(0);

        let mut edits: std::collections::HashMap<&str, &Option<crate::session::ContextEditReplacement>> =
            std::collections::HashMap::new();
        for entry in &active_entries {
            if let crate::session::SessionEntryKind::ContextEdit {
                target_id,
                replacement,
            } = &entry.kind
            {
                edits.insert(target_id.as_str(), replacement);
            }
        }

        // Collect oversized kept ToolResult entries (> 1/4 context budget in chars, min 1024 chars).
        let max_tool_chars = context_window.clamp(1_024, 4_000);
        let mut pending_edits: Vec<(String, crate::session::ContextEditableContent)> = Vec::new();
        for entry in &active_entries[kept_start..] {
            if edits.get(entry.id.as_str()).is_some_and(|rep| rep.is_none()) {
                continue;
            }
            let existing_rep = edits.get(entry.id.as_str()).and_then(|rep| rep.as_ref());
            if let crate::session::SessionEntryKind::Message {
                message: Message::ToolResult(tr),
            } = &entry.kind
            {
                let mut blocks = existing_rep.map_or_else(
                    || tr.content.clone(),
                    |rep| rep.content.to_tool_result_content(),
                );
                let mut total_chars = 0usize;
                for b in &blocks {
                    if let mehh_ai::ToolResultContentBlock::Text(t) = b {
                        total_chars = total_chars.saturating_add(t.text.chars().count());
                    }
                }
                if total_chars <= max_tool_chars {
                    continue;
                }
                let head_keep = (max_tool_chars / 2).max(256);
                let tail_keep = (max_tool_chars / 4).max(128);
                let mut truncated_any_block = false;
                for b in &mut blocks {
                    if let mehh_ai::ToolResultContentBlock::Text(t) = b {
                        let len = t.text.chars().count();
                        if len > head_keep.saturating_add(tail_keep).saturating_add(96) {
                            let head_end = t
                                .text
                                .char_indices()
                                .nth(head_keep)
                                .map_or(t.text.len(), |(idx, _)| idx);
                            let tail_start = t
                                .text
                                .char_indices()
                                .rev()
                                .nth(tail_keep.saturating_sub(1))
                                .map_or(0, |(idx, _)| idx);
                            if head_end < tail_start {
                                let head = &t.text[..head_end];
                                let tail = &t.text[tail_start..];
                                t.text = format!(
                                    "{head}\n\n[... truncated oversized tool output ({len} chars) during overflow recovery ...]\n\n{tail}"
                                );
                                truncated_any_block = true;
                            }
                        }
                    }
                }
                if truncated_any_block {
                    pending_edits.push((
                        entry.id.clone(),
                        crate::session::ContextEditableContent::ToolResult(blocks),
                    ));
                }
            }
        }

        pending_edits
    }

    fn into_context_edit_entries(
        pending_edits: Vec<(String, crate::session::ContextEditableContent)>,
    ) -> impl Iterator<Item = crate::session::SessionEntryKind> {
        pending_edits.into_iter().map(|(target_id, content)| {
            crate::session::SessionEntryKind::ContextEdit {
                target_id,
                replacement: Some(crate::session::ContextEditReplacement { content }),
            }
        })
    }

    /// Truncates oversized `ToolResult` entries still kept after the latest compaction
    /// boundary via a single batched `ContextEdit` append when the active tail exceeds
    /// the context window budget.
    pub fn truncate_oversized_kept_tool_results(&mut self) -> Result<bool> {
        let pending_edits = self.collect_oversized_kept_tool_result_edits();
        if pending_edits.is_empty() {
            return Ok(false);
        }
        let _ = self
            .session
            .append_entries(Self::into_context_edit_entries(pending_edits))?;
        Ok(true)
    }

    /// Async counterpart to [`Self::truncate_oversized_kept_tool_results`] that batches
    /// all `ContextEdit` entries and offloads blocking disk I/O + `sync_all` to
    /// `tokio::task::spawn_blocking`.
    pub async fn truncate_oversized_kept_tool_results_async(&mut self) -> Result<bool> {
        let pending_edits = self.collect_oversized_kept_tool_result_edits();
        if pending_edits.is_empty() {
            return Ok(false);
        }
        let prepared = self
            .session
            .prepare_append_entries(Self::into_context_edit_entries(pending_edits))?;
        let _ = self.session.execute_prepared_append_async(prepared).await?;
        Ok(true)
    }

    /// Attempts emergency compaction after a context overflow turn. Propagates provider/cancel errors.
    pub async fn try_overflow_compaction(&mut self) -> Result<bool> {
        let prep_opt = self.prepare_overflow_compaction();
        let (cancel, mut guard) = ActiveCancelGuard::acquire(
            self.active_cancel.clone(),
            self.active_cancel_gen.clone(),
        );
        let compacted = if let Some(prep) = prep_opt {
            let auth_res = tokio::select! {
                _ = cancel.cancelled() => anyhow::bail!("Operation aborted"),
                res = self.ensure_api_key(None) => res,
            };
            auth_res?;
            if cancel.is_cancelled() {
                anyhow::bail!("Operation aborted");
            }
            self.run_prepared_compaction(prep, None).await?;
            true
        } else {
            false
        };
        if cancel.is_cancelled() {
            anyhow::bail!("Operation aborted");
        }
        let truncated = self.truncate_oversized_kept_tool_results_async().await?;
        guard.disarm_and_clear();
        Ok(compacted || truncated)
    }

    /// Manually triggers compaction on the active branch history, saving the summary entry.
    pub async fn compact(&mut self, custom_instructions: Option<&str>) -> Result<Option<String>> {
        let (cancel, mut guard) = ActiveCancelGuard::acquire(
            self.active_cancel.clone(),
            self.active_cancel_gen.clone(),
        );

        let auth_res = tokio::select! {
            _ = cancel.cancelled() => anyhow::bail!("Operation aborted"),
            res = self.ensure_api_key(None) => res,
        };
        auth_res?;
        if cancel.is_cancelled() {
            anyhow::bail!("Operation aborted");
        }

        let keep = crate::compaction::CompactionSettings::for_context_window(
            self.active_context_window(),
            true,
        )
        .keep_recent_tokens;
        let res = self.compact_with_budget(custom_instructions, keep).await?;
        guard.disarm_and_clear();
        Ok(res)
    }

    async fn compact_with_budget(
        &mut self,
        custom_instructions: Option<&str>,
        keep_recent_tokens: usize,
    ) -> Result<Option<String>> {
        let active_entries = self.session.active_path_entries();

        let prep =
            match crate::compaction::prepare_compaction_refs(&active_entries, keep_recent_tokens) {
            Some(p) => p,
            None => return Ok(None),
        };
        let summary = self
            .run_prepared_compaction(prep, custom_instructions)
            .await?;
        Ok(Some(summary))
    }

    async fn run_prepared_compaction(
        &mut self,
        prep: crate::compaction::CompactionPreparation,
        custom_instructions: Option<&str>,
    ) -> Result<String> {
        let (cancel, mut guard) = ActiveCancelGuard::acquire(
            self.active_cancel.clone(),
            self.active_cancel_gen.clone(),
        );
        let summary = crate::compaction::compact_with_provider(
            &prep,
            &self.model,
            self.provider.as_ref(),
            self.api_key.as_deref(),
            custom_instructions,
            cancel,
        )
        .await?;
        guard.disarm_and_clear();
        let prepared = self.session.prepare_append_entries(std::iter::once(
            crate::session::SessionEntryKind::Compaction {
                summary: summary.clone(),
                first_kept_entry_id: prep.first_kept_entry_id,
                tokens_before: prep.tokens_before,
            },
        ))?;
        let _ = self.session.execute_prepared_append_async(prepared).await?;
        if let Err(err) = self.persist_working_checklist_after_compaction_async().await {
            self.pending_warnings.push(format!(
                "Warning: failed to persist working checklist after compaction: {err}"
            ));
        }
        Ok(summary)
    }

    /// Validates `target_id` and collects abandoned branch entries when `--summarize` needs an LLM call.
    pub(crate) fn prepare_tree_navigation_summary(
        &self,
        target_id: &str,
    ) -> Result<Option<(Option<String>, Vec<crate::session::SessionEntry>)>> {
        if self.session.get_entry(target_id).is_none() {
            return Err(anyhow!("Target entry ID not found: {target_id}"));
        }
        let old_leaf_id = self.session.leaf_id().map(str::to_string);
        let collected = crate::branch_summarization::collect_entries_for_branch_summary(
            &self.session,
            old_leaf_id.as_deref(),
            target_id,
        );
        let has_messages = !crate::branch_summarization::prepare_branch_entries(
            &collected.entries,
            usize::MAX,
        )
        .messages
        .is_empty();
        if has_messages {
            Ok(Some((old_leaf_id, collected.entries)))
        } else {
            Ok(None)
        }
    }

    /// Completes branching to `target_id` and optionally appends a precomputed `BranchSummary`.
    pub(crate) fn apply_tree_navigation(
        &mut self,
        target_id: &str,
        old_leaf_id: Option<String>,
        summary: Option<String>,
    ) -> Result<()> {
        self.session.branch_from(target_id)?;
        if let Some(sum) = summary {
            let from_id = old_leaf_id.unwrap_or_else(|| "root".to_string());
            self.session
                .append_entry(crate::session::SessionEntryKind::BranchSummary {
                    from_id,
                    summary: sum,
                })?;
        }
        Ok(())
    }

    /// Async counterpart to [`Self::apply_tree_navigation`] that offloads blocking disk
    /// persistence to `tokio::task::spawn_blocking`.
    pub(crate) async fn apply_tree_navigation_async(
        &mut self,
        target_id: &str,
        old_leaf_id: Option<String>,
        summary: Option<String>,
    ) -> Result<()> {
        self.session.branch_from_async(target_id).await?;
        if let Some(sum) = summary {
            let from_id = old_leaf_id.unwrap_or_else(|| "root".to_string());
            let prepared = self.session.prepare_append_entries(std::iter::once(
                crate::session::SessionEntryKind::BranchSummary {
                    from_id,
                    summary: sum,
                },
            ))?;
            let _ = self.session.execute_prepared_append_async(prepared).await?;
        }
        Ok(())
    }

    /// Navigates to a target entry in the session tree, optionally summarizing the abandoned branch.
    pub async fn navigate_tree(
        &mut self,
        target_id: &str,
        summarize: bool,
        custom_instructions: Option<&str>,
    ) -> Result<Option<String>> {
        let old_leaf_id = self.session.leaf_id().map(str::to_string);

        if self.session.get_entry(target_id).is_none() {
            return Err(anyhow!("Target entry ID not found: {target_id}"));
        }

        let summary = if summarize {
            let collected = crate::branch_summarization::collect_entries_for_branch_summary(
                &self.session,
                old_leaf_id.as_deref(),
                target_id,
            );
            let has_messages = !crate::branch_summarization::prepare_branch_entries(
                &collected.entries,
                usize::MAX,
            )
            .messages
            .is_empty();
            if has_messages {
                let (cancel, mut guard) = ActiveCancelGuard::acquire(
                    self.active_cancel.clone(),
                    self.active_cancel_gen.clone(),
                );

                let auth_res = tokio::select! {
                    _ = cancel.cancelled() => anyhow::bail!("Operation aborted"),
                    res = self.ensure_api_key(None) => res,
                };
                auth_res?;
                if cancel.is_cancelled() {
                    anyhow::bail!("Operation aborted");
                }

                let sum = crate::branch_summarization::generate_branch_summary(
                    &collected.entries,
                    &self.model,
                    self.provider.as_ref(),
                    self.api_key.as_deref(),
                    custom_instructions,
                    None,
                    cancel,
                )
                .await?;
                guard.disarm_and_clear();
                Some(sum)
            } else {
                None
            }
        } else {
            None
        };

        self.apply_tree_navigation_async(target_id, old_leaf_id, summary.clone())
            .await?;

        Ok(summary)
    }
}
