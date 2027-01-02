use std::sync::Arc;

use anyhow::{anyhow, Result};

use mehh_ai::{clip_utf8_prefix, clip_utf8_suffix, LlmProvider, Message, Model};

use super::{ActiveCancelGuard, AgentSession};

pub(crate) const PROACTIVE_PRUNE_TOOL_RESULT_MIN_BYTES: usize = 12 * 1024;
pub(crate) const PROACTIVE_PRUNE_TAIL_PROTECT_MESSAGES: usize = 4;

/// Returns true when `model` belongs to a local/faux provider that does not require an API key.
pub fn provider_allows_missing_api_key(model: &Model) -> bool {
    if model.provider.eq_ignore_ascii_case("faux") || model.api.eq_ignore_ascii_case("faux") {
        return true;
    }
    reqwest::Url::parse(model.base_url.trim())
        .ok()
        .and_then(|url| url.host_str().map(mehh_ai::http_safety::is_loopback_host))
        .unwrap_or(false)
}

fn trailing_bounded_moim_span(text: &str) -> Option<(usize, usize)> {
    crate::todo::trailing_closed_moim_span(text)
        .filter(|&(s, e)| (e - s) <= 4096 && crate::todo::is_generated_checklist_block(&text[s..e]))
}

/// Splits `text` into (body, trailing MOIM span) so callers can clip the
/// body without slicing through the span.
fn split_trailing_moim_span(text: &str) -> (&str, Option<&str>) {
    match trailing_bounded_moim_span(text) {
        Some((start, end)) => (&text[..start], Some(&text[start..end])),
        None => (text, None),
    }
}

fn truncate_text_with_byte_caps(
    text: &str,
    head_bytes: usize,
    tail_bytes: usize,
) -> Option<String> {
    let (body, moim_suffix) = match trailing_bounded_moim_span(text) {
        Some((s, e)) => (&text[..s], Some(&text[s..e])),
        None => (text, None),
    };
    let head = clip_utf8_prefix(body, head_bytes);
    let tail = clip_utf8_suffix(body, tail_bytes);
    if head.len().saturating_add(tail.len()).saturating_add(96) >= body.len() {
        return None;
    }
    let chars = body.chars().count();
    let bytes = body.len();
    let mut out = format!(
        "{head}\n\n[... pruned oversized old tool output ({chars} chars, {bytes} bytes) ...]\n\n{tail}"
    );
    if let Some(moim) = moim_suffix {
        out.push_str("\n\n");
        out.push_str(moim);
    }
    (out.len() < text.len()).then_some(out)
}

fn truncate_overflow_blocks(blocks: &mut Vec<mehh_ai::ToolResultContentBlock>, cap: usize) -> bool {
    use mehh_ai::ToolResultContentBlock::Text;
    let last_text = blocks.iter().rposition(|b| matches!(b, Text(t) if !t.text.is_empty()));
    let moim_span = last_text.and_then(|idx| {
        let Text(t) = &blocks[idx] else { return None };
        trailing_bounded_moim_span(&t.text)
    });
    let body = |idx, block: &mehh_ai::TextContent| {
        if Some(idx) == last_text { moim_span.map_or(block.text.len(), |(s, _)| s) } else { block.text.len() }
    };
    let trailing_pad = last_text.zip(moim_span).map_or(0, |(idx, (_, e))| {
        let Text(t) = &blocks[idx] else { return 0 };
        t.text.len() - e
    });
    let total: usize = blocks.iter().enumerate().filter_map(|(idx, b)| match b {
        Text(t) => Some(body(idx, t)),
        _ => None,
    }).sum();
    if total <= cap {
        if trailing_pad == 0 {
            return false;
        }
        if let (Some(idx), Some((_, e))) = (last_text, moim_span) {
            if let Text(t) = &mut blocks[idx] {
                t.text.truncate(e);
                t.text_signature = None;
            }
        }
        return true;
    }
    let chars: usize = blocks.iter().enumerate().filter_map(|(idx, b)| match b {
        Text(t) => Some(t.text[..body(idx, t)].chars().count()),
        _ => None,
    }).sum();
    let notice = format!("\n\n[... truncated oversized tool output ({chars} chars) during overflow recovery ...]\n\n");
    let head_end = cap / 2;
    let tail_start = total - cap / 4;
    let mut offset = 0;
    let mut inserted = false;
    let mut index = 0;
    blocks.retain_mut(|block| {
        let idx = index;
        index += 1;
        let Text(t) = block else { return true };
        let len = body(idx, t);
        let original = &t.text[..len];
        let head = clip_utf8_prefix(original, head_end.saturating_sub(offset));
        let tail = clip_utf8_suffix(original, (offset + len).saturating_sub(tail_start).min(len));
        offset += len;
        if head.len() + tail.len() == len {
            if Some(idx) == last_text && trailing_pad > 0 {
                if let Some((_, e)) = moim_span {
                    t.text.truncate(e);
                    t.text_signature = None;
                }
            }
            return true;
        }
        let mut updated = String::from(head);
        if !inserted {
            updated.push_str(&notice);
            inserted = true;
        }
        updated.push_str(tail);
        // For non-last blocks (and the last block without a MOIM span)
        // `len` is the full text length, so there is no suffix to append.
        if Some(idx) == last_text {
            if let Some((s, e)) = moim_span {
                updated.push_str(&t.text[s..e]);
            }
        }
        t.text = updated;
        t.text_signature = None;
        !t.text.is_empty()
    });
    true
}

fn total_tool_result_text_bytes(blocks: &[mehh_ai::ToolResultContentBlock]) -> usize {
    blocks
        .iter()
        .filter_map(|b| match b {
            mehh_ai::ToolResultContentBlock::Text(t) => Some(t.text.len()),
            mehh_ai::ToolResultContentBlock::Image(_) => None,
        })
        .sum()
}

fn collapse_multi_block_tool_result(
    blocks: &[mehh_ai::ToolResultContentBlock],
    text_blocks: usize,
    total_bytes: usize,
) -> Vec<mehh_ai::ToolResultContentBlock> {
    let first_text = blocks.iter().enumerate().find_map(|(i, b)| match b {
        mehh_ai::ToolResultContentBlock::Text(t) if !t.text.is_empty() => {
            Some((i, t.text.as_str()))
        }
        _ => None,
    });
    let last_text = blocks.iter().enumerate().rev().find_map(|(i, b)| match b {
        mehh_ai::ToolResultContentBlock::Text(t) if !t.text.is_empty() => {
            Some((i, t.text.as_str()))
        }
        _ => None,
    });
    let same_block =
        matches!((first_text, last_text), (Some((fi, _)), Some((li, _))) if fi == li);
    // Preserve a trailing MOIM (working checklist) span intact on
    // both ends instead of cutting through it with blind clips.
    let (head_body, head_moim) =
        first_text.map_or(("", None), |(_, s)| split_trailing_moim_span(s));
    let head = clip_utf8_prefix(head_body, 1536);
    let (tail_body, tail_moim) =
        last_text.map_or(("", None), |(_, s)| split_trailing_moim_span(s));
    let tail = clip_utf8_suffix(tail_body, 1024);
    let mut collapsed = format!(
        "{head}\n\n[... pruned {text_blocks} old tool output blocks ({total_bytes} bytes) ...]\n\n{tail}"
    );
    if let Some(moim) = head_moim {
        collapsed.push_str("\n\n");
        collapsed.push_str(moim);
    }
    if !same_block {
        if let Some(moim) = tail_moim {
            collapsed.push_str("\n\n");
            collapsed.push_str(moim);
        }
    }
    let mut next_blocks = Vec::with_capacity(blocks.len());
    next_blocks.push(mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
        text: collapsed,
        text_signature: None,
    }));
    for b in blocks.iter() {
        if matches!(b, mehh_ai::ToolResultContentBlock::Image(_)) {
            next_blocks.push(b.clone());
        }
    }
    next_blocks
}

fn truncate_tool_result_blocks_for_proactive_prune(
    blocks: &mut Vec<mehh_ai::ToolResultContentBlock>,
) -> bool {
    let total_bytes = total_tool_result_text_bytes(blocks);
    if total_bytes <= PROACTIVE_PRUNE_TOOL_RESULT_MIN_BYTES {
        return false;
    }
    let text_blocks = blocks
        .iter()
        .filter(|b| matches!(b, mehh_ai::ToolResultContentBlock::Text(_)))
        .count();
    if text_blocks == 0 {
        return false;
    }

    let mut candidate = blocks.clone();
    if text_blocks == 1 {
        if let Some(mehh_ai::ToolResultContentBlock::Text(t)) = candidate
            .iter_mut()
            .find(|b| matches!(b, mehh_ai::ToolResultContentBlock::Text(_)))
        {
            let (head_bytes, tail_bytes) = if trailing_bounded_moim_span(&t.text).is_some() {
                (1536, 512)
            } else {
                (2048, 1024)
            };
            if let Some(updated) = truncate_text_with_byte_caps(
                &t.text,
                head_bytes,
                tail_bytes,
            ) {
                t.text = updated;
                t.text_signature = None;
            }
        }
    } else {
        let per_block_cap = (4096 / text_blocks).max(256);
        let head_cap = (per_block_cap * 2) / 3;
        let tail_cap = per_block_cap / 3;
        for b in &mut candidate {
            if let mehh_ai::ToolResultContentBlock::Text(t) = b {
                if let Some(updated) = truncate_text_with_byte_caps(
                    &t.text,
                    head_cap,
                    tail_cap,
                ) {
                    t.text = updated;
                    t.text_signature = None;
                }
            }
        }
        if total_tool_result_text_bytes(&candidate) >= PROACTIVE_PRUNE_TOOL_RESULT_MIN_BYTES {
            candidate = collapse_multi_block_tool_result(blocks, text_blocks, total_bytes);
        }
    }

    let new_total = total_tool_result_text_bytes(&candidate);
    if new_total < total_bytes && new_total < PROACTIVE_PRUNE_TOOL_RESULT_MIN_BYTES {
        *blocks = candidate;
        true
    } else {
        false
    }
}

impl AgentSession {
    fn pick_eligible_summarization_candidate(
        &self,
        candidate_model: &Model,
        candidate_provider: &Arc<dyn LlmProvider>,
        candidate_key: Option<&String>,
        estimated_input_tokens: usize,
    ) -> Option<(Model, Arc<dyn LlmProvider>, Option<String>)> {
        let is_same_provider = candidate_model
            .provider
            .eq_ignore_ascii_case(&self.model.provider);
        let key = if self.has_explicit_api_key && is_same_provider {
            self.api_key.clone()
        } else {
            candidate_key
                .cloned()
                .or_else(|| is_same_provider.then(|| self.api_key.clone()).flatten())
        };
        if (key.is_some() || provider_allows_missing_api_key(candidate_model))
            && usize::try_from(candidate_model.context_window).unwrap_or(usize::MAX)
                >= estimated_input_tokens.saturating_add(8192)
        {
            Some((
                candidate_model.clone(),
                Arc::clone(candidate_provider),
                key,
            ))
        } else {
            None
        }
    }

    /// Selects the summarization target (`auxiliary_model -> worker_model -> self.model`) when
    /// configured with valid auth and sufficient context window (`>= estimated_input_tokens + 8192`).
    pub(crate) fn summarization_target(
        &self,
        estimated_input_tokens: usize,
    ) -> (Model, Arc<dyn LlmProvider>, Option<String>) {
        let aux_opt = mehh_ai::read_recover(&self.auxiliary_target).clone();
        if let Some(ref aux) = aux_opt {
            if let Some(chosen) = self.pick_eligible_summarization_candidate(
                &aux.model,
                &aux.provider,
                aux.api_key.as_ref(),
                estimated_input_tokens,
            ) {
                return chosen;
            }
        }
        let lw = mehh_ai::lock_recover(&self.lead_worker);
        if let (Some(worker_model), Some(worker_provider)) =
            (lw.worker_model(), lw.worker_provider())
        {
            if let Some(chosen) = self.pick_eligible_summarization_candidate(
                worker_model,
                worker_provider,
                lw.worker_api_key.as_ref(),
                estimated_input_tokens,
            ) {
                return chosen;
            }
        }
        (
            self.model.clone(),
            Arc::clone(&self.provider),
            self.api_key.clone(),
        )
    }
    /// Returns the total estimated overhead tokens for the system prompt, static tools,
    /// and any dynamically activated `tool_search` tools.
    pub fn effective_overhead_tokens(&self) -> usize {
        let dynamic_guard = mehh_ai::read_recover(&self.dynamic_tools);
        self.cached_prompt_and_tools_tokens.saturating_add(
            crate::compaction::estimate_tool_definitions_tokens(&dynamic_guard),
        )
    }

    /// Returns the context window of the currently active model (Worker when routed, else Lead).
    pub fn active_context_window(&self) -> u64 {
        let active_cw = mehh_ai::lock_recover(&self.lead_worker)
            .active_model()
            .context_window;
        if active_cw > 0 {
            active_cw
        } else {
            self.model.context_window
        }
    }

    fn compaction_flags(&self) -> crate::harness_policy::CompactionFlags {
        self.session_policy.compaction_flags(self.settings.auto_compact)
    }

    fn proactive_compaction_settings(&self) -> Option<crate::compaction::CompactionSettings> {
        if !self.compaction_flags().proactive_compaction {
            return None;
        }
        let budget = crate::compaction::ContextBudget {
            context_window: self.active_context_window(),
            overhead_tokens: self.effective_overhead_tokens(),
            auto_compact_enabled: true,
        };
        let current_tokens = self
            .session
            .estimate_effective_context_tokens(budget.overhead_tokens);
        crate::compaction::proactive_compaction_settings_for_tokens(current_tokens, budget)
    }

    /// Prepares proactive auto-compaction metadata synchronously when threshold is reached.
    pub fn prepare_proactive_compaction(&self) -> Option<crate::compaction::CompactionPreparation> {
        let comp_settings = self.proactive_compaction_settings()?;
        let active_entries = self.session.active_path_entries();
        crate::compaction::prepare_compaction_refs(
            &active_entries,
            comp_settings.keep_recent_tokens,
        )
    }

    fn active_keep_recent_tokens(&self) -> usize {
        crate::compaction::CompactionSettings::for_context_window(
            self.active_context_window(),
            true,
        )
        .keep_recent_tokens
    }

    /// Prepares emergency overflow compaction metadata synchronously (falling back to 1024 recent tokens).
    pub fn prepare_overflow_compaction(&self) -> Option<crate::compaction::CompactionPreparation> {
        if !self.compaction_flags().overflow_recovery {
            return None;
        }
        let keep_recent_tokens = self.active_keep_recent_tokens();
        let active_entries = self.session.active_path_entries();
        crate::compaction::prepare_compaction_refs(&active_entries, keep_recent_tokens)
            .or_else(|| crate::compaction::prepare_compaction_refs(&active_entries, 1024))
    }

    /// Async helper to persist a completed compaction entry into the active session branch
    /// off the UI thread. Returns an optional non-fatal warning if post-compaction working-checklist
    /// persistence failed.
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
        let appended_ids = self.session.execute_prepared_append_async(prepared).await?;
        if let Some(ledger) = self.usage_ledger_snapshot() {
            ledger.record_compaction();
        }
        if let Some(compaction_id) = appended_ids.into_iter().last() {
            mehh_ai::lock_recover(&self.recent_files).mark_compaction_pending(compaction_id);
        }
        let warn = self
            .persist_working_checklist_after_compaction_async()
            .await
            .err()
            .map(|e| format!("Warning: failed to persist working checklist after compaction: {e}"));
        Ok(warn)
    }

    /// Runs proactive auto-compaction before a turn when enabled (default `true`).
    /// First prunes oversized old tool results outside the last 4 projected messages, skipping
    /// LLM compaction when pruning alone lowers effective tokens below the proactive threshold.
    /// Returns a non-fatal warning string if pruning or compaction failed.
    #[must_use]
    pub async fn run_proactive_compaction(&mut self) -> Option<String> {
        self.run_proactive_compaction_inner(true).await
    }

    pub(super) async fn run_proactive_compaction_inner(
        &mut self,
        refresh_key: bool,
    ) -> Option<String> {
        if let Err(e) = self.prune_oversized_old_tool_results_async().await {
            return Some(format!("Warning: proactive tool-result pruning failed: {e}"));
        }
        if let Some(prep) = self.prepare_proactive_compaction() {
            if refresh_key {
                if let Err(e) = self.ensure_api_key(None).await {
                    return Some(format!(
                        "Warning: proactive auto-compaction credential refresh failed: {e}"
                    ));
                }
            }
            if let Err(e) = self.run_prepared_compaction(prep, None).await {
                return Some(format!("Warning: proactive auto-compaction failed: {e}"));
            }
        }
        None
    }

    /// Returns true if `messages` ended due to context overflow and auto-compaction is enabled.
    pub fn is_overflow_turn(&self, messages: &[Message]) -> bool {
        if !self.compaction_flags().overflow_recovery {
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
        ignore_estimate: bool,
    ) -> Vec<(String, crate::session::ContextEditableContent, usize, usize)> {
        if !self.compaction_flags().overflow_recovery {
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
        if !ignore_estimate && current_tokens < budget {
            return Vec::new();
        }
        let active_entries = self.session.active_path_entries();
        let kept_start = crate::session::find_compaction_window(&active_entries)
            .map_or(0, |(_, _, first_kept_pos)| first_kept_pos);
        let edits = crate::session::collect_context_edits(&active_entries);

        // Collect oversized kept ToolResult entries exceeding the per-result byte cap (clamped to
        // [1_024, 4_000] bytes) across kept pre-compaction and post-compaction entries aligned with
        // `build_context_messages()` (`first_kept_pos..`, skipping `0..first_kept_pos`).
        let max_tool_bytes = context_window.clamp(1_024, 4_000);
        let mut pending_edits: Vec<(String, crate::session::ContextEditableContent, usize, usize)> =
            Vec::new();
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
                let raw_bytes = total_tool_result_text_bytes(&blocks);
                if truncate_overflow_blocks(&mut blocks, max_tool_bytes) {
                    let sent_bytes = total_tool_result_text_bytes(&blocks);
                    if sent_bytes < raw_bytes {
                        pending_edits.push((
                            entry.id.clone(),
                            crate::session::ContextEditableContent::ToolResult(blocks),
                            raw_bytes,
                            sent_bytes,
                        ));
                    }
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

    fn adaptive_prune_threshold_reached(&self) -> bool {
        if !self.compaction_flags().adaptive_preturn_pruning {
            return false;
        }
        if self.proactive_compaction_settings().is_some() {
            return true;
        }
        let win = usize::try_from(self.active_context_window()).unwrap_or(usize::MAX);
        if win == 0 {
            return false;
        }
        let pct = match self.session_policy.profile {
            crate::settings::HarnessProfile::Guided => 68,
            crate::settings::HarnessProfile::Auto | crate::settings::HarnessProfile::Minimal => 75,
        };
        let current_tokens = self
            .session
            .estimate_effective_context_tokens(self.effective_overhead_tokens());
        current_tokens.saturating_mul(100) >= win.saturating_mul(pct)
    }

    fn collect_oversized_old_tool_result_edits_unchecked(
        &self,
    ) -> Vec<(String, crate::session::ContextEditableContent, usize, usize)> {
        use std::borrow::Cow;
        use std::collections::HashSet;

        let active_entries = self.session.active_path_entries();
        let edits = crate::session::collect_context_edits(&active_entries);
        let (kept_pre_comp, post_comp): (
            &[&crate::session::SessionEntry],
            &[&crate::session::SessionEntry],
        ) = if let Some((comp_pos, _, first_kept_pos)) =
            crate::session::find_compaction_window(&active_entries)
        {
            (
                &active_entries[first_kept_pos..comp_pos],
                &active_entries[comp_pos + 1..],
            )
        } else {
            (&active_entries[..], &[])
        };

        let mut edited_removed_result_ids: HashSet<&str> = HashSet::new();
        let mut present_call_ids: HashSet<String> = HashSet::new();
        let mut present_result_ids: HashSet<&str> = HashSet::new();

        for &entry in kept_pre_comp.iter().chain(post_comp.iter()) {
            if edits.get(entry.id.as_str()).is_some_and(|rep| rep.is_none()) {
                if let crate::session::SessionEntryKind::Message {
                    message: Message::ToolResult(tr),
                } = &entry.kind
                {
                    edited_removed_result_ids.insert(tr.tool_call_id.as_str());
                }
                continue;
            }
            let replacement = edits.get(entry.id.as_str()).and_then(|r| r.as_ref());
            match &entry.kind {
                crate::session::SessionEntryKind::Message {
                    message: Message::Assistant(a),
                } => match replacement.map(|r| &r.content) {
                    None => {
                        for b in &a.content {
                            if let mehh_ai::AssistantContentBlock::ToolCall(tc) = b {
                                present_call_ids.insert(tc.id.clone());
                            }
                        }
                    }
                    Some(crate::session::ContextEditableContent::Assistant(blocks)) => {
                        for b in blocks {
                            if let mehh_ai::AssistantContentBlock::ToolCall(tc) = b {
                                present_call_ids.insert(tc.id.clone());
                            }
                        }
                    }
                    Some(crate::session::ContextEditableContent::Value(v)) => {
                        if let Ok(blocks) =
                            serde_json::from_value::<Vec<mehh_ai::AssistantContentBlock>>(v.clone())
                        {
                            for b in blocks {
                                if let mehh_ai::AssistantContentBlock::ToolCall(tc) = b {
                                    present_call_ids.insert(tc.id);
                                }
                            }
                        }
                    }
                    Some(_) => {}
                },
                crate::session::SessionEntryKind::Message {
                    message: Message::ToolResult(tr),
                } => {
                    present_result_ids.insert(tr.tool_call_id.as_str());
                }
                _ => {}
            }
        }

        let mut projected_entries: Vec<&crate::session::SessionEntry> =
            Vec::with_capacity(kept_pre_comp.len() + post_comp.len());
        for &entry in kept_pre_comp.iter().chain(post_comp.iter()) {
            if edits.get(entry.id.as_str()).is_some_and(|rep| rep.is_none()) {
                continue;
            }
            match &entry.kind {
                crate::session::SessionEntryKind::Message {
                    message: Message::ToolResult(tr),
                } => {
                    if present_call_ids.contains(tr.tool_call_id.as_str()) {
                        projected_entries.push(entry);
                    }
                }
                crate::session::SessionEntryKind::Message {
                    message: Message::Assistant(a),
                } => {
                    let replacement = edits.get(entry.id.as_str()).and_then(|r| r.as_ref());
                    let effective: Cow<'_, mehh_ai::AssistantMessage> =
                        if let Some(rep) = replacement {
                            let mut cloned = a.clone();
                            cloned.content = rep.content.to_assistant_content();
                            Cow::Owned(cloned)
                        } else {
                            Cow::Borrowed(a)
                        };
                    let keep = if edited_removed_result_ids.is_empty() {
                        true
                    } else {
                        crate::compaction::estimate_assistant_tokens_filtered(
                            effective.as_ref(),
                            |id| {
                                !edited_removed_result_ids.contains(id)
                                    || present_result_ids.contains(id)
                            },
                        )
                        .1
                    };
                    if keep {
                        projected_entries.push(entry);
                    }
                }
                crate::session::SessionEntryKind::Message { .. }
                | crate::session::SessionEntryKind::CustomMessage { .. }
                | crate::session::SessionEntryKind::BranchSummary { .. } => {
                    projected_entries.push(entry);
                }
                _ => {}
            }
        }

        if projected_entries.len() <= PROACTIVE_PRUNE_TAIL_PROTECT_MESSAGES {
            return Vec::new();
        }
        let prune_end = projected_entries.len() - PROACTIVE_PRUNE_TAIL_PROTECT_MESSAGES;

        let mut pending_edits: Vec<(String, crate::session::ContextEditableContent, usize, usize)> =
            Vec::new();
        for &entry in &projected_entries[..prune_end] {
            let crate::session::SessionEntryKind::Message {
                message: Message::ToolResult(tr),
            } = &entry.kind
            else {
                continue;
            };
            let existing_rep = edits.get(entry.id.as_str()).and_then(|rep| rep.as_ref());
            let mut blocks = existing_rep.map_or_else(
                || tr.content.clone(),
                |rep| rep.content.to_tool_result_content(),
            );
            let raw_bytes = total_tool_result_text_bytes(&blocks);
            if truncate_tool_result_blocks_for_proactive_prune(&mut blocks) {
                let sent_bytes = total_tool_result_text_bytes(&blocks);
                pending_edits.push((
                    entry.id.clone(),
                    crate::session::ContextEditableContent::ToolResult(blocks),
                    raw_bytes,
                    sent_bytes,
                ));
            }
        }
        pending_edits
    }

    async fn apply_batched_context_edits_async(
        &mut self,
        pending_edits: Vec<(String, crate::session::ContextEditableContent)>,
    ) -> Result<bool> {
        if pending_edits.is_empty() {
            return Ok(false);
        }
        let prepared = self
            .session
            .prepare_append_entries(Self::into_context_edit_entries(pending_edits))?;
        let _ = self.session.execute_prepared_append_async(prepared).await?;
        Ok(true)
    }

    /// Proactively masks obsolete tool results via `plan_epoch_observation_masking`
    /// and prunes oversized (`> 12 KiB`) old `ToolResult` entries when the adaptive
    /// context threshold (75% Auto/Minimal, 68% Guided, or proactive compaction) is reached.
    /// Restricts scanning to `first_kept_pos..` and is strictly idempotent across existing
    /// `ContextEdit` entries.
    pub async fn prune_oversized_old_tool_results_async(&mut self) -> Result<bool> {
        use std::collections::HashSet;

        if !self.adaptive_prune_threshold_reached() {
            return Ok(false);
        }

        let epoch_edits = {
            let active_entries = self.session.active_path_entries();
            crate::compaction::plan_epoch_observation_masking(&active_entries)
        };
        let oversized_edits = self.collect_oversized_old_tool_result_edits_unchecked();

        let mut combined: Vec<(String, crate::session::ContextEditableContent)> =
            Vec::with_capacity(epoch_edits.len() + oversized_edits.len());
        let mut savings_records: Vec<(usize, usize)> =
            Vec::with_capacity(epoch_edits.len() + oversized_edits.len());
        let mut seen_ids: HashSet<String> = HashSet::with_capacity(epoch_edits.len());

        for ep in epoch_edits {
            seen_ids.insert(ep.target_id.clone());
            savings_records.push((ep.raw_bytes, ep.sent_bytes));
            combined.push((ep.target_id, ep.replacement));
        }
        for (target_id, replacement, raw_bytes, sent_bytes) in oversized_edits {
            if seen_ids.contains(&target_id) {
                continue;
            }
            savings_records.push((raw_bytes, sent_bytes));
            combined.push((target_id, replacement));
        }

        let applied = self.apply_batched_context_edits_async(combined).await?;
        if applied {
            self.record_context_savings_batch(&savings_records);
        }
        Ok(applied)
    }

    pub(super) fn record_context_savings_batch(&self, records: &[(usize, usize)]) {
        if records.is_empty() {
            return;
        }
        let mut savings = mehh_ai::lock_recover(&self.context_savings);
        for &(raw_bytes, sent_bytes) in records {
            savings.record(raw_bytes, sent_bytes);
        }
    }

    /// Truncates oversized `ToolResult` entries still kept after the latest compaction
    /// boundary via a single batched `ContextEdit` append when the active tail exceeds
    /// the context window budget, offloading blocking disk I/O to `tokio::task::spawn_blocking`.
    pub async fn truncate_oversized_kept_tool_results_async(&mut self) -> Result<bool> {
        self.truncate_kept_tool_results(false).await
    }

    pub async fn truncate_kept_after_overflow(&mut self, compacted: bool) -> Result<bool> {
        self.truncate_kept_tool_results(!compacted).await
    }

    async fn truncate_kept_tool_results(&mut self, ignore_estimate: bool) -> Result<bool> {
        let collected = self.collect_oversized_kept_tool_result_edits(ignore_estimate);
        if collected.is_empty() {
            return Ok(false);
        }
        let mut pending_edits = Vec::with_capacity(collected.len());
        let mut savings_records = Vec::with_capacity(collected.len());
        for (target_id, replacement, raw_bytes, sent_bytes) in collected {
            pending_edits.push((target_id, replacement));
            savings_records.push((raw_bytes, sent_bytes));
        }
        let applied = self.apply_batched_context_edits_async(pending_edits).await?;
        if applied {
            self.record_context_savings_batch(&savings_records);
        }
        Ok(applied)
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
        let truncated = self.truncate_kept_after_overflow(compacted).await?;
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

        let keep = self.active_keep_recent_tokens();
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

    pub(super) async fn run_prepared_compaction(
        &mut self,
        prep: crate::compaction::CompactionPreparation,
        custom_instructions: Option<&str>,
    ) -> Result<String> {
        let estimated_input_tokens = crate::compaction::estimated_compaction_input_tokens(&prep);
        let (sum_model, sum_provider, sum_api_key) =
            self.summarization_target(estimated_input_tokens);
        let usage_ledger = self.usage_ledger_snapshot();
        let sum_provider = crate::usage_ledger::maybe_meter_provider(
            sum_provider,
            usage_ledger.as_ref(),
            crate::usage_ledger::CallKind::Compaction,
        );
        let (cancel, mut guard) = ActiveCancelGuard::acquire(
            self.active_cancel.clone(),
            self.active_cancel_gen.clone(),
        );
        let handoff_sections = self.compaction_handoff_options();
        let summary = crate::compaction::compact_with_provider_with_handoff(
            &prep,
            &sum_model,
            sum_provider.as_ref(),
            sum_api_key.as_deref(),
            custom_instructions,
            handoff_sections.as_deref(),
            handoff_sections.is_some(),
            cancel,
        )
        .await?;
        guard.disarm_and_clear();
        if let Some(warn) = self
            .apply_prepared_compaction_async(
                summary.clone(),
                prep.first_kept_entry_id,
                prep.tokens_before,
            )
            .await?
        {
            self.pending_warnings.push(warn);
        }
        Ok(summary)
    }

    /// Validates `target_id` and collects abandoned branch entries when `--summarize` needs an LLM call.
    pub fn prepare_tree_navigation_summary(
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

    /// Completes branching to `target_id` and optionally appends a precomputed `BranchSummary`,
    /// offloading blocking disk persistence to `tokio::task::spawn_blocking`.
    pub async fn apply_tree_navigation_async(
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
            let branch_prep = crate::branch_summarization::prepare_branch_entries(
                &collected.entries,
                usize::MAX,
            );
            if !branch_prep.messages.is_empty() {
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

                let (sum_model, sum_provider, sum_api_key) =
                    self.summarization_target(branch_prep.total_tokens);
                let usage_ledger = self.usage_ledger_snapshot();
                let sum_provider = crate::usage_ledger::maybe_meter_provider(
                    sum_provider,
                    usage_ledger.as_ref(),
                    crate::usage_ledger::CallKind::Compaction,
                );
                let sum = crate::branch_summarization::generate_branch_summary(
                    &collected.entries,
                    &sum_model,
                    sum_provider.as_ref(),
                    sum_api_key.as_deref(),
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

#[cfg(test)]
mod tests {
    use super::{collapse_multi_block_tool_result, truncate_tool_result_blocks_for_proactive_prune};
    use mehh_ai::{TextContent, ToolResultContentBlock};

    fn text_block(text: String) -> ToolResultContentBlock {
        ToolResultContentBlock::Text(TextContent {
            text,
            text_signature: Some("sig".to_string()),
        })
    }

    #[test]
    fn multi_block_collapse_preserves_trailing_moim_span_intact() {
        let moim = "<working_checklist>\n- [ ] keep me\n</working_checklist>";
        // 40 blocks of ~350 bytes: per-block caps (256 B) cannot shrink
        // them (head+tail+notice >= body), so the total stays >= 12 KiB
        // and the collapse fallback runs — its tail clip must not slice
        // through the trailing MOIM span in the last block.
        let mut blocks: Vec<ToolResultContentBlock> =
            (0..39).map(|_| text_block("x".repeat(350))).collect();
        blocks.push(text_block(format!("{}\n\n{moim}", "c".repeat(306))));
        assert!(
            truncate_tool_result_blocks_for_proactive_prune(&mut blocks),
            "oversized multi-block result must be pruned"
        );
        assert_eq!(blocks.len(), 1, "collapse must produce a single text block");
        let collapsed = match &blocks[0] {
            ToolResultContentBlock::Text(t) => &t.text,
            ToolResultContentBlock::Image(_) => panic!("expected collapsed text block"),
        };
        assert!(
            collapsed.ends_with(moim),
            "MOIM span must survive collapse byte-intact at the end: ...{}",
            &collapsed[collapsed.len().saturating_sub(200)..]
        );
        assert_eq!(
            collapsed.matches("<working_checklist>").count(),
            1,
            "MOIM span must appear exactly once"
        );
        if let ToolResultContentBlock::Text(t) = &blocks[0] {
            assert_eq!(
                t.text_signature, None,
                "rewritten text must drop the stale signature"
            );
        }
    }

    #[test]
    fn multi_block_collapse_single_non_empty_block_does_not_duplicate_moim() {
        let moim = "<working_checklist>\n- [ ] keep once\n</working_checklist>";
        let body = "a".repeat(200);
        let single_text = format!("{body}\n\n{moim}");
        let blocks = vec![
            text_block(String::new()),
            text_block(single_text.clone()),
            text_block(String::new()),
        ];
        let collapsed_blocks = collapse_multi_block_tool_result(&blocks, 3, single_text.len());
        assert_eq!(collapsed_blocks.len(), 1);
        let collapsed = match &collapsed_blocks[0] {
            ToolResultContentBlock::Text(t) => &t.text,
            ToolResultContentBlock::Image(_) => panic!("expected collapsed text block"),
        };
        assert_eq!(
            collapsed.matches("<working_checklist>").count(),
            1,
            "single non-empty block MOIM must not be emitted twice: {collapsed}"
        );
        assert!(collapsed.ends_with(moim));
    }
}
