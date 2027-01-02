use anyhow::{Context, Result};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use mehh_agent::{run_agent_loop, AgentEvent, AgentLoopConfig, DEFAULT_MAX_AGENT_TURNS};
use mehh_ai::{now_ms, Message, ThinkingLevel, UserContent, UserMessage};

use super::{
    can_retry_overflow_from_scratch, normalize_thinking_for_model, ActiveCancelGuard, AgentSession,
};

use crate::todo::{
    is_generated_checklist_block, read_bounded_moim, strip_generated_moim_text,
    trailing_closed_moim_span, trailing_generated_moim_spans, CLEARED_CHECKLIST_BLOCK,
};

pub(super) fn extend_prompt_history(history: &mut Vec<Message>, slice: &[Message]) {
    #[cfg(test)]
    let before = history.capacity();
    history.extend_from_slice(slice);
    #[cfg(test)]
    super::bench::record_history_extend(before, history.capacity(), !slice.is_empty());
}

struct TrackedUserTail {
    timestamp: i64,
    base_content: UserContent,
    injected_block: Option<String>,
}

impl TrackedUserTail {
    fn matches_message(&self, u: &UserMessage) -> bool {
        if u.timestamp != self.timestamp {
            return false;
        }
        match (&self.base_content, &u.content, self.injected_block.as_deref()) {
            (UserContent::Text(base), UserContent::Text(cur), None) => cur == base,
            (UserContent::Text(base), UserContent::Text(cur), Some(blk)) => {
                if base.is_empty() {
                    cur == blk
                } else {
                    cur.len() == base.len() + 2 + blk.len()
                        && cur.starts_with(base.as_str())
                        && cur[base.len()..].starts_with("\n\n")
                        && cur.ends_with(blk)
                }
            }
            (UserContent::Blocks(base), UserContent::Blocks(cur), None) => cur == base,
            (UserContent::Blocks(base), UserContent::Blocks(cur), Some(blk)) => {
                cur.len() == base.len() + 1
                    && cur[..base.len()] == base[..]
                    && matches!(
                        cur.last(),
                        Some(mehh_ai::UserContentBlock::Text(t))
                            if t.text.strip_prefix("\n\n") == Some(blk)
                                && t.text_signature.is_none()
                    )
            }
            _ => false,
        }
    }

    fn build_content(&self, block: Option<&str>) -> UserContent {
        let mut content = self.base_content.clone();
        if let Some(blk) = block {
            match content {
                UserContent::Text(ref mut t) => append_moim_text(t, blk),
                UserContent::Blocks(ref mut blocks) => {
                    blocks.push(mehh_ai::UserContentBlock::Text(mehh_ai::TextContent {
                        text: format!("\n\n{blk}"),
                        text_signature: None,
                    }));
                }
            }
        }
        content
    }
}

fn append_moim_text(text: &mut String, block: &str) {
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str(block);
}

fn append_moim_in_user_message(u: &mut UserMessage, block: &str) {
    match u.content {
        UserContent::Text(ref mut t) => append_moim_text(t, block),
        UserContent::Blocks(ref mut blocks) => {
            blocks.push(mehh_ai::UserContentBlock::Text(mehh_ai::TextContent {
                text: format!("\n\n{block}"),
                text_signature: None,
            }));
        }
    }
}

/// Replaces trailing system-generated MOIM block(s) in place, or appends once,
/// without touching literal `<working_checklist>` text or user-pasted blocks.
fn replace_moim_text(text: &mut String, block: &str) {
    let spans = trailing_generated_moim_spans(text);
    if spans.is_empty() {
        append_moim_text(text, block);
        return;
    }
    let first_start = spans[0].0;
    let last_end = spans[spans.len() - 1].1;
    text.replace_range(first_start..last_end, block);
}

/// Strips trailing system-generated MOIM blocks from a `UserMessage`. Returns whether the message changed.
fn strip_generated_moim_from_user_message(u: &mut UserMessage) -> bool {
    match u.content {
        UserContent::Text(ref mut t) => strip_generated_moim_text(t),
        UserContent::Blocks(ref mut blocks) => {
            let mut changed = false;
            blocks.retain_mut(|b| {
                if let mehh_ai::UserContentBlock::Text(t) = b {
                    if strip_generated_moim_text(&mut t.text) {
                        changed = true;
                        return !t.text.trim().is_empty();
                    }
                }
                true
            });
            changed
        }
    }
}

/// Inspects the trailing system-generated MOIM spans of `u`, returning
/// `(total_trailing_span_count, single_trailing_block_text)`.
fn trailing_moim_summary_in_user_message(u: &UserMessage) -> (usize, Option<&str>) {
    match &u.content {
        UserContent::Text(t) => {
            let spans = trailing_generated_moim_spans(t);
            let single = if spans.len() == 1 {
                Some(&t[spans[0].0..spans[0].1])
            } else {
                None
            };
            (spans.len(), single)
        }
        UserContent::Blocks(blocks) => {
            let mut total = 0usize;
            let mut single: Option<&str> = None;
            for b in blocks.iter().rev() {
                if let mehh_ai::UserContentBlock::Text(t) = b {
                    let spans = trailing_generated_moim_spans(&t.text);
                    if !spans.is_empty() {
                        total += spans.len();
                        if total == 1 {
                            single = Some(&t.text[spans[0].0..spans[0].1]);
                        } else {
                            single = None;
                        }
                    }
                    if !t.text.trim().is_empty() {
                        break;
                    }
                } else {
                    break;
                }
            }
            (total, single)
        }
    }
}

fn replace_moim_in_user_message(u: &mut UserMessage, block: &str) {
    match u.content {
        UserContent::Text(ref mut t) => replace_moim_text(t, block),
        UserContent::Blocks(ref mut blocks) => {
            let target_idx = blocks.iter().rposition(|b| match b {
                mehh_ai::UserContentBlock::Text(t) => {
                    !trailing_generated_moim_spans(&t.text).is_empty()
                }
                _ => false,
            });
            if let Some(idx) = target_idx {
                if let Some(mehh_ai::UserContentBlock::Text(t)) = blocks.get_mut(idx) {
                    replace_moim_text(&mut t.text, block);
                }
            } else {
                blocks.push(mehh_ai::UserContentBlock::Text(mehh_ai::TextContent {
                    text: format!("\n\n{block}"),
                    text_signature: None,
                }));
            }
        }
    }
}

fn desired_checklist_block<'a>(
    block_opt: Option<&'a str>,
    prev_block: Option<&str>,
) -> Option<&'a str> {
    match block_opt {
        Some(b) => Some(b),
        None if prev_block.is_some_and(|p| p != CLEARED_CHECKLIST_BLOCK) => {
            Some(CLEARED_CHECKLIST_BLOCK)
        }
        None => None,
    }
}

fn append_text_to_tool_result(tr: &mut mehh_ai::ToolResultMessage, block: &str) {
    if let Some(mehh_ai::ToolResultContentBlock::Text(t)) = tr.content.last_mut() {
        if !t.text.is_empty() {
            t.text.push_str("\n\n");
        }
        t.text.push_str(block);
    } else {
        tr.content.push(mehh_ai::ToolResultContentBlock::Text(
            mehh_ai::TextContent {
                text: block.to_string(),
                text_signature: None,
            },
        ));
    }
}

/// Inserts a `[meter: ...]` telemetry line on `tr` before any trailing system-generated
/// `<working_checklist>...</working_checklist>` block so MOIM detection remains intact.
pub(crate) fn insert_meter_before_trailing_moim(
    tr: &mut mehh_ai::ToolResultMessage,
    meter_line: &str,
) {
    if let Some(mehh_ai::ToolResultContentBlock::Text(t)) = tr
        .content
        .iter_mut()
        .rev()
        .find(|b| matches!(b, mehh_ai::ToolResultContentBlock::Text(_)))
    {
        let spans = trailing_generated_moim_spans(&t.text);
        if let Some((start, _)) = spans.first() {
            t.text.insert_str(*start, &format!("{meter_line}\n\n"));
        } else {
            if !t.text.is_empty() {
                t.text.push('\n');
            }
            t.text.push_str(meter_line);
        }
    } else {
        tr.content.push(mehh_ai::ToolResultContentBlock::Text(
            mehh_ai::TextContent {
                text: meter_line.to_string(),
                text_signature: None,
            },
        ));
    }
}

/// Replaces a trailing system-generated `<working_checklist>` block on `tr` in-place
/// (preserving active TODOs via `combined_block` and leaving literal user-pasted tags
/// untouched), or appends `file_block` when none exists. Returns `true` if `tr` changed.
fn replace_or_append_moim_in_tool_result(
    tr: &mut mehh_ai::ToolResultMessage,
    file_block: &str,
    combined_block: Option<&str>,
) -> bool {
    let target = tr
        .content
        .iter()
        .enumerate()
        .rev()
        .find_map(|(idx, b)| match b {
            mehh_ai::ToolResultContentBlock::Text(t) => {
                let spans = trailing_generated_moim_spans(&t.text);
                if !spans.is_empty() {
                    Some(Some((idx, spans)))
                } else if !t.text.trim().is_empty() {
                    Some(None)
                } else {
                    None
                }
            }
            mehh_ai::ToolResultContentBlock::Image(_) => Some(None),
        })
        .flatten();

    if let Some((idx, spans)) = target {
        let replacement = combined_block.unwrap_or(file_block);
        if let (Some(&(first_start, _)), Some(&(_, last_end))) = (spans.first(), spans.last()) {
            if let Some(mehh_ai::ToolResultContentBlock::Text(t)) = tr.content.get_mut(idx) {
                if spans.len() == 1 && &t.text[first_start..last_end] == replacement {
                    return false;
                }
                t.text.replace_range(first_start..last_end, replacement);
                return true;
            }
        }
    }

    append_text_to_tool_result(tr, file_block);
    true
}

fn is_non_empty_user_content(content: &UserContent) -> bool {
    match content {
        UserContent::Text(t) => !t.is_empty(),
        UserContent::Blocks(blocks) => blocks.iter().any(|b| match b {
            mehh_ai::UserContentBlock::Text(t) => !t.text.is_empty(),
            mehh_ai::UserContentBlock::Image(_) => true,
        }),
    }
}

fn last_working_checklist_in_str(text: &str) -> Option<&str> {
    trailing_closed_moim_span(text)
        .map(|(s, e)| &text[s..e])
        .filter(|b| is_generated_checklist_block(b))
}

/// Like [`last_working_checklist_in_str`] but finds a generated checklist
/// anywhere in the text (e.g. when a recent-files manifest was appended
/// after it, so it is no longer trailing).
fn last_working_checklist_anywhere_in_str(text: &str) -> Option<&str> {
    crate::todo::last_closed_moim_span(text)
        .map(|(s, e)| &text[s..e])
        .filter(|b| is_generated_checklist_block(b))
}

fn last_working_checklist_anywhere_in_messages(messages: &[Message]) -> Option<&str> {
    for msg in messages.iter().rev() {
        match msg {
            Message::User(u) => match &u.content {
                UserContent::Text(t) => {
                    if let Some(found) = last_working_checklist_anywhere_in_str(t) {
                        return Some(found);
                    }
                }
                UserContent::Blocks(blocks) => {
                    for b in blocks.iter().rev() {
                        if let mehh_ai::UserContentBlock::Text(t) = b {
                            if let Some(found) = last_working_checklist_anywhere_in_str(&t.text) {
                                return Some(found);
                            }
                        }
                    }
                }
            },
            Message::ToolResult(tr) => {
                for b in tr.content.iter().rev() {
                    if let mehh_ai::ToolResultContentBlock::Text(t) = b {
                        if let Some(found) = last_working_checklist_anywhere_in_str(&t.text) {
                            return Some(found);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

pub(crate) fn last_working_checklist_in_messages(messages: &[Message]) -> Option<&str> {
    for msg in messages.iter().rev() {
        match msg {
            Message::User(u) => match &u.content {
                UserContent::Text(t) => {
                    if let Some(found) = last_working_checklist_in_str(t) {
                        return Some(found);
                    }
                }
                UserContent::Blocks(blocks) => {
                    for b in blocks.iter().rev() {
                        if let mehh_ai::UserContentBlock::Text(t) = b {
                            if let Some(found) = last_working_checklist_in_str(&t.text) {
                                return Some(found);
                            }
                        }
                    }
                }
            },
            Message::ToolResult(tr) => {
                for b in tr.content.iter().rev() {
                    if let mehh_ai::ToolResultContentBlock::Text(t) = b {
                        if let Some(found) = last_working_checklist_in_str(&t.text) {
                            return Some(found);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

pub struct PendingPromptSnapshot {
    verification: Arc<std::sync::Mutex<crate::verification_state::VerificationState>>,
    cwd: std::path::PathBuf,
    trusted: bool,
    gate_enabled: bool,
}

impl PendingPromptSnapshot {
    pub async fn finish(self, cancel: &CancellationToken) {
        if cancel.is_cancelled() {
            // Preserve prior prompt's verification state on cancel (matching `begin_new_external_user_prompt`).
            return;
        }
        let snap = if self.gate_enabled {
            crate::verification_state::VerificationState::snapshot_for_new_prompt(
                &self.cwd,
                self.trusted,
                cancel,
            )
            .await
        } else {
            crate::verification_state::VerificationState::default()
        };
        if !cancel.is_cancelled() {
            mehh_ai::lock_recover(&self.verification).reset_from_prompt_snapshot(snap);
        }
    }
}

impl AgentSession {
    /// Prepares input, history, and agent loop configuration for a prompt turn with arbitrary user content.
    pub fn prepare_prompt_content(
        &self,
        content: UserContent,
    ) -> (Message, Vec<Message>, AgentLoopConfig) {
        self.prepare_prompt_content_with_expand(content, true)
    }

    /// Prepares input, history, and agent loop configuration with explicit control over
    /// whether `/skill:` and `/template` expansion runs on the input text.
    pub fn prepare_prompt_content_with_expand(
        &self,
        content: UserContent,
        expand_input: bool,
    ) -> (Message, Vec<Message>, AgentLoopConfig) {
        use crate::workflow::RouteDecision;
        let review = self.review_route(&content);
        let finish_review = review.clone();
        let after_review = review.clone();
        // NOTE: This prepare path is also reused by overflow retries and continuations,
        // so neither lead_worker nor semantic anti-loop state may reset here — resets
        // live only in begin_new_external_user_prompt / on_new_external_user_prompt.
        {
            let lw = mehh_ai::lock_recover(&self.lead_worker);
            let active_model = lw.active_model();
            let using_worker = lw.should_use_worker();
            drop(lw);
            let initial_turn_policy =
                self.compute_turn_policy_for_role(&active_model, using_worker);
            *mehh_ai::lock_recover(&self.turn_policy) = initial_turn_policy;
        }
        let expanded_content = if !expand_input {
            content
        } else {
            match content {
                UserContent::Text(text) => UserContent::Text(self.expand_input(&text)),
                UserContent::Blocks(blocks) => {
                    let expanded_blocks = blocks
                        .into_iter()
                        .map(|b| match b {
                            mehh_ai::UserContentBlock::Text(t) => {
                                mehh_ai::UserContentBlock::Text(mehh_ai::TextContent {
                                    text: self.expand_input(&t.text),
                                    text_signature: t.text_signature,
                                })
                            }
                            image => image,
                        })
                        .collect();
                    UserContent::Blocks(expanded_blocks)
                }
            }
        };

        let history = self.session.build_context_messages();
        let has_input = is_non_empty_user_content(&expanded_content);

        let user_ts = now_ms();
        let base_user_content = has_input.then(|| expanded_content.clone());
        let mut user_msg = Message::User(UserMessage {
            content: expanded_content,
            timestamp: user_ts,
        });

        let mut initial_moim_file_hash = None;
        let mut initial_injected_block: Option<String> = None;
        if has_input {
            let moim_raw = self
                .trusted
                .then(|| mehh_ai::lock_recover(&self.moim_file_cache).read_cached(&self.cwd))
                .flatten();
            if let Ok(guard) = self.todo_state.try_read() {
                let (current_block, moim_file_opt) =
                    guard.format_blocks_from_moim(moim_raw.as_deref());
                initial_moim_file_hash = moim_file_opt.map(|(_, h)| h);
                let prev_block = last_working_checklist_in_messages(&history);
                if let Some(desired) = desired_checklist_block(current_block.as_deref(), prev_block)
                {
                    if prev_block != Some(desired) {
                        if let Message::User(ref mut u) = user_msg {
                            append_moim_in_user_message(u, desired);
                            initial_injected_block = Some(desired.to_string());
                        }
                    }
                }
            }
        }
        let initial_tracked_tail = base_user_content.map(|base_content| TrackedUserTail {
            timestamp: user_ts,
            base_content,
            injected_block: initial_injected_block,
        });

        let cancel = CancellationToken::new();
        {
            let mut slot = mehh_ai::lock_recover(&self.active_cancel);
            // Idempotent handoff: a cancelled preparation token means Ctrl+C
            // fired before this loop token existed. Carry the cancellation
            // over instead of blindly replacing it and running the turn.
            if slot.as_ref().is_some_and(|prev| prev.is_cancelled()) {
                cancel.cancel();
            }
            self.active_cancel_gen
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            *slot = Some(cancel.clone());
        }

        let mut config = AgentLoopConfig::new(self.model.clone(), self.provider.clone());
        config.steering_queue = self.steering_queue.clone();
        config.follow_up_queue = self.follow_up_queue.clone();
        config.steering_mode = self.settings.steering_mode.unwrap_or_default();
        config.follow_up_mode = self.settings.follow_up_mode.unwrap_or_default();
        config.cancel = cancel;
        config.system_prompt = Some(self.system_prompt.clone());
        config.tools = self.tools.clone();
        config.dynamic_tools = Some(Arc::clone(&self.dynamic_tools));
        config.max_turns = Some(DEFAULT_MAX_AGENT_TURNS);
        config.stream_options.api_key = self.api_key.clone();
        let usage_ledger = self.usage_ledger_snapshot();
        let initial_using_worker = {
            let mgr = mehh_ai::lock_recover(&self.lead_worker);
            if mgr.should_use_worker() {
                config.model = mgr.active_model();
                config.provider = crate::usage_ledger::maybe_meter_provider(
                    mgr.active_provider(),
                    usage_ledger.as_ref(),
                    crate::usage_ledger::CallKind::Worker,
                );
                config.stream_options.api_key = mgr.active_api_key();
                true
            } else {
                config.provider = crate::usage_ledger::maybe_meter_provider(
                    config.provider,
                    usage_ledger.as_ref(),
                    crate::usage_ledger::CallKind::Main,
                );
                false
            }
        };
        let (effective_reasoning, send_explicit_off) = normalize_thinking_for_model(
            &config.model,
            self.thinking_level,
            self.thinking_explicitly_off,
        );
        config.stream_options.reasoning = match effective_reasoning {
            Some(lvl) => Some(lvl),
            None if send_explicit_off => Some(ThinkingLevel::Off),
            None => None,
        };
        config.stream_options.session_id = Some(self.session.session_id().to_string());
        config.stream_options.cache_retention = self.settings.cache_retention;
        if let Some(t) = self.settings.temperature {
            config.stream_options.temperature = Some(t);
        }
        if let Some(m) = self.settings.max_tokens {
            config.stream_options.max_tokens = Some(m);
        }

        let inspection_mgr = self.inspection_manager.clone();
        let approval_slot = self.approval_handler_slot.clone();
        let session_cwd = self.cwd.clone();
        let before_audit = self.audit_log.clone();
        let before_sb = self.sandbox_config.clone();
        let before_deferred_catalog = self.deferred_catalog.clone();
        let before_prune_state = self.context_prune_state.clone();
        let deferred_targets_map: crate::tool_search::DeferredTargetsCache =
            Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let after_deferred_targets = Arc::clone(&deferred_targets_map);

        config.before_tool_call = Some(Arc::new(move |before_ctx, cancel| {
            let inspection_mgr = inspection_mgr.clone();
            let approval_slot = approval_slot.clone();
            let session_cwd = session_cwd.clone();
            let before_audit = before_audit.clone();
            let before_sb = before_sb.clone();
            let before_prune_state = before_prune_state.clone();
            let before_deferred_catalog = before_deferred_catalog.clone();
            let before_deferred_targets = Arc::clone(&deferred_targets_map);

            Box::pin(async move {
                let tool_call_id = before_ctx.tool_call.id.clone();
                let mut deferred_target: Option<(String, serde_json::Map<String, serde_json::Value>)> =
                    None;
                let (tool_name, inspect_args, is_read_only, origin) =
                    if before_ctx.tool_call.name == "call_deferred_tool" {
                        if before_ctx.tool_call.arguments_error.is_some() {
                            let reason = "Blocked malformed call_deferred_tool arguments".to_string();
                            crate::audit::record_blocked_tool_call(
                                Some(&before_audit),
                                Some(&before_sb),
                                &tool_call_id,
                                "call_deferred_tool",
                                &before_ctx.args,
                                "",
                            );
                            return mehh_agent::BeforeToolCallResult {
                                block: true,
                                reason: Some(reason),
                                ..Default::default()
                            };
                        }
                        let unwrapped = match before_deferred_catalog.as_deref() {
                            Some(catalog) => {
                                crate::tool_search::unwrap_deferred_call_target(
                                    catalog,
                                    &before_ctx.args,
                                )
                            }
                            None => Err("No deferred tool catalog is active".to_string()),
                        };
                        match unwrapped {
                            Ok(target) => {
                                let ro = target.tool.is_safe_for_auto_approve(&target.args);
                                deferred_target = Some((target.name.clone(), target.args.clone()));
                                (
                                    target.name,
                                    target.args,
                                    ro,
                                    Some("deferred_call".to_string()),
                                )
                            }
                            Err(reason) => {
                                crate::audit::record_blocked_tool_call(
                                    Some(&before_audit),
                                    Some(&before_sb),
                                    &tool_call_id,
                                    "call_deferred_tool",
                                    &before_ctx.args,
                                    "",
                                );
                                return mehh_agent::BeforeToolCallResult {
                                    block: true,
                                    reason: Some(reason),
                                    ..Default::default()
                                };
                            }
                        }
                    } else {
                        let tool_name = before_ctx.tool_call.name.clone();
                        let is_read_only = before_ctx
                            .context
                            .tools
                            .as_ref()
                            .and_then(|tools| tools.iter().find(|t| t.name() == tool_name))
                            .and_then(|t| t.is_safe_for_auto_approve(&before_ctx.args));
                        (tool_name, before_ctx.args.clone(), is_read_only, None)
                    };

                let inspect_ctx = crate::tool_inspection::ToolInspectionContext {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    args: inspect_args.clone(),
                    is_read_only,
                    cwd: session_cwd,
                    origin,
                };

                let transcript_intents =
                    super::extract_transcript_intents(&before_ctx.context.messages);

                let approval_h = mehh_ai::read_recover(&approval_slot).clone();
                let res = inspection_mgr
                    .inspect_and_authorize_cancellable_with_transcript(
                        &inspect_ctx,
                        approval_h.as_deref(),
                        &cancel,
                        &transcript_intents,
                    )
                    .await;
                if res.block {
                    crate::audit::record_blocked_tool_call(
                        Some(&before_audit),
                        Some(&before_sb),
                        &tool_call_id,
                        &tool_name,
                        &inspect_args,
                        "",
                    );
                } else {
                    if !cancel.is_cancelled() {
                        if let Some(target) = deferred_target {
                            mehh_ai::lock_recover(&before_deferred_targets)
                                .insert(tool_call_id.clone(), target);
                        }
                    }
                    if tool_name == "context_prune" {
                        mehh_ai::lock_recover(&before_prune_state)
                            .refresh_live_from_messages(&before_ctx.context.messages);
                    }
                }
                res
            })
        }));

        let spec_mgr = self.inspection_manager.clone();
        let spec_cwd = self.cwd.clone();
        config.can_speculate_tool_call = Some(Arc::new(move |tc, args| {
            let ctx = crate::tool_inspection::ToolInspectionContext {
                tool_call_id: tc.id.clone(),
                tool_name: tc.name.clone(),
                args: args.clone(),
                // The loop only consults this hook for read-only tools.
                is_read_only: Some(true),
                cwd: spec_cwd.clone(),
                origin: None,
            };
            spec_mgr.inspect_speculative(&ctx)
        }));

        let lead_worker_outcomes = self.lead_worker.clone();
        let after_sb = self.sandbox_config.clone();
        let after_audit = self.audit_log.clone();
        let after_deferred_catalog = self.deferred_catalog.clone();
        let after_savings = self.context_savings.clone();
        let after_turn_policy = Arc::clone(&self.turn_policy);
        let after_trusted = self.trusted;
        let after_no_approve = self.cli_session_overrides.no_approve;
        let after_verify_timeouts = self.settings.verify_timeouts.unwrap_or_default();
        let runtime_from_policy = move |policy: crate::harness_policy::TurnHarnessPolicy| {
            let allow_l1 =
                policy.post_edit_verify == crate::harness_policy::PostEditVerifyLevel::L0L1;
            crate::post_edit_check::AutoVerifyRuntime {
                trusted: after_trusted,
                no_approve: after_no_approve,
                harness_profile: policy.profile,
                auto_verify: Some(allow_l1),
                l1_ceiling: if allow_l1 {
                    crate::harness_policy::L1SubprocessCeiling::Allowed
                } else {
                    crate::harness_policy::L1SubprocessCeiling::DeniedByGlobalPolicy
                },
                verify_timeouts: after_verify_timeouts,
            }
        };
        let after_cwd = self.cwd.clone();
        let after_inspection = self.inspection_manager.clone();
        let after_proxy_pool = self.proxy_pool.clone();
        let after_recent_files = Arc::clone(&self.recent_files);
        let after_path_policy = self.path_policy();
        let after_turn_modified = Arc::new(std::sync::Mutex::new(
            crate::post_edit_check::TurnModifiedFiles::with_catalog(
                after_deferred_catalog.clone(),
            ),
        ));
        let finish_turn_modified = Arc::clone(&after_turn_modified);
        let finish_cwd = after_cwd.clone();
        let finish_turn_policy = Arc::clone(&after_turn_policy);
        let finish_sb = after_sb.clone();
        let finish_inspection = after_inspection.clone();
        let finish_proxy_pool = after_proxy_pool.clone();
        let finish_verify_warnings = Arc::clone(&self.finish_verify_warnings);
        mehh_ai::lock_recover(&self.finish_verify_warnings).clear();
        let code_guidance = self.code_guidance();
        let finish_gate = self.verification.clone();
        let after_gate = self.verification.clone();
        let finish_semantic = Arc::clone(&self.semantic_anti_loop);
        let finish_lead_worker = self.lead_worker.clone();
        config.finish_turn = Some(Arc::new(move |turn_ctx, cancel| {
            let review = finish_review.clone();
            let turn_modified = Arc::clone(&finish_turn_modified);
            let cwd = finish_cwd.clone();
            let sb = finish_sb.clone();
            let insp = finish_inspection.clone();
            let pool = finish_proxy_pool.clone();
            let warnings = Arc::clone(&finish_verify_warnings);
            let policy = *mehh_ai::lock_recover(&finish_turn_policy);
            let finish_auto_verify = runtime_from_policy(policy);
            let gate = finish_gate.clone();
            let semantic = finish_semantic.clone();
            let lead_worker = finish_lead_worker.clone();
            Box::pin(async move {
                // finish_turn is the sole owner of semantic-break outcomes.
                // Record at most once per turn; prepare_next_turn checks this
                // guard and must not record the same turn again.
                let semantic_break = {
                    let mut anti = mehh_ai::lock_recover(&semantic);
                    anti.take_break_pending()
                };
                let mut rescued_to_lead = false;
                if semantic_break
                    && crate::tool_inspection::semantic_nudge_enabled(policy.anti_loop)
                {
                    let mut mgr = mehh_ai::lock_recover(&lead_worker);
                    let was_worker = mgr.should_use_worker();
                    mgr.record_semantic_break_outcome(
                        turn_ctx.turn_index,
                        turn_ctx.assistant_message.stop_reason,
                    );
                    rescued_to_lead = was_worker && !mgr.should_use_worker();
                }
                let (flush_note, l1_passed, l1_status, _) =
                    crate::post_edit_check::flush_pending_level1_with_status(
                        &turn_ctx.assistant_message,
                        &cwd,
                        finish_auto_verify,
                        Some(&sb),
                        Some(&insp),
                        &turn_modified,
                        &cancel,
                        Some(&pool),
                        None,
                    )
                    .await;
                if let Some(note) = flush_note {
                    mehh_ai::lock_recover(&warnings).push(note);
                }
                mehh_ai::lock_recover(&gate).record_l1_status(l1_passed, l1_status);
                if rescued_to_lead && !cancel.is_cancelled() {
                    // Give Lead a fresh semantic window so it does not abort on its first matching failure.
                    mehh_ai::lock_recover(&semantic).reset();
                    return Some(mehh_agent::types::FinishTurnDecision {
                        action: mehh_agent::types::TurnAction::Continue,
                        inject_message: None,
                        inject_consumed: None,
                    });
                }
                if !cancel.is_cancelled() {
                    if crate::verification_state::enabled(policy.completion_gate, code_guidance) {
                        let max_nudges = match policy.completion_gate {
                            crate::harness_policy::CompletionGatePolicy::SoftNudge { max_nudges } => {
                                max_nudges
                            }
                            crate::harness_policy::CompletionGatePolicy::Off => 0,
                        };
                        let nudge = mehh_ai::lock_recover(&gate).finish(&turn_ctx, max_nudges);
                        if nudge.is_some() {
                            return nudge;
                        }
                    }
                    if let Some(route) = review {
                        if turn_ctx.assistant_message.stop_reason == mehh_ai::StopReason::Stop
                            && turn_ctx.tool_results.is_empty()
                            && turn_ctx.assistant_message.tool_calls().is_empty()
                            && turn_ctx.turn_index + 1 < DEFAULT_MAX_AGENT_TURNS
                        {
                            let status = mehh_ai::lock_recover(&gate).check_status();
                            if let Some(text) =
                                route.run(RouteDecision::Review, status, &cancel).await
                            {
                                return Some(mehh_agent::types::FinishTurnDecision {
                                    action: mehh_agent::types::TurnAction::Continue,
                                    inject_message: Some(Message::User(mehh_ai::UserMessage {
                                        content: UserContent::Text(text),
                                        timestamp: mehh_ai::now_ms(),
                                    })),
                                    inject_consumed: Some(Arc::default()),
                                });
                            }
                        }
                    }
                }
                None
            })
        }));
        let after_semantic_handle = Arc::clone(&self.semantic_anti_loop);
        let after_ledger_handle = {
            let slot = self.usage_ledger.read().unwrap_or_else(|e| e.into_inner());
            slot.clone()
        };
        config.after_tool_call = Some(Arc::new(move |after_ctx, cancel| {
            let review = after_review.clone();
            mehh_ai::lock_recover(&lead_worker_outcomes).record_tool_outcome(after_ctx.is_error);
            if let Some(savings) = after_ctx
                .result
                .details
                .as_ref()
                .and_then(|d| d.get("contextSavings"))
            {
                if let (Some(raw), Some(sent)) = (
                    savings.get("rawBytes").and_then(|v| v.as_u64()),
                    savings.get("sentBytes").and_then(|v| v.as_u64()),
                ) {
                    mehh_ai::lock_recover(&after_savings)
                        .record(raw as usize, sent as usize);
                }
            }
            let after_sb = after_sb.clone();
            let after_audit = after_audit.clone();
            let after_deferred_catalog = after_deferred_catalog.clone();
            let after_cwd = after_cwd.clone();
            let after_inspection = after_inspection.clone();
            let after_proxy_pool = after_proxy_pool.clone();
            let after_recent_files = after_recent_files.clone();
            let after_path_policy = after_path_policy.clone();
            let after_turn_modified = after_turn_modified.clone();
            let gate = after_gate.clone();
            let after_turn_policy = Arc::clone(&after_turn_policy);
            let after_semantic = Arc::clone(&after_semantic_handle);
            let after_ledger = after_ledger_handle.clone();
            let after_deferred_targets = Arc::clone(&after_deferred_targets);
            Box::pin(async move {
                let cached_target =
                    mehh_ai::lock_recover(&after_deferred_targets).remove(&after_ctx.tool_call.id);
                let mut unwrapped_ctx_opt = None;
                if after_ctx.tool_call.name == "call_deferred_tool"
                    && after_ctx.tool_call.arguments_error.is_none()
                {
                    if let Some(Ok(target)) = after_deferred_catalog
                        .as_deref()
                        .map(|cat| crate::tool_search::unwrap_deferred_call_target(cat, &after_ctx.args))
                    {
                        let mut cloned = after_ctx.clone();
                        cloned.tool_call.name = target.name;
                        cloned.args = target.args;
                        unwrapped_ctx_opt = Some(cloned);
                    } else if let Some((name, args)) = cached_target {
                        let mut cloned = after_ctx.clone();
                        cloned.tool_call.name = name;
                        cloned.args = args;
                        unwrapped_ctx_opt = Some(cloned);
                    }
                }
                let mut owned_ctx = unwrapped_ctx_opt.unwrap_or(after_ctx);
                let obs = crate::verification_state::observe_after_tool_call(
                    &gate,
                    &owned_ctx,
                    &after_cwd,
                    after_trusted,
                    &cancel,
                )
                .await;
                if let Some(route) = &review {
                    let status = mehh_ai::lock_recover(&gate).check_status();
                    let mut state = mehh_ai::lock_recover(&route.state);
                    state.observe(&owned_ctx, status);
                    if obs.unattributed_change {
                        state.mark_incomplete("unattributed_change");
                    } else if owned_ctx.tool_call.name == "undo_edit"
                        && !owned_ctx.is_error
                        && owned_ctx.result.is_error != Some(true)
                    {
                        state.mark_incomplete("undo_invalidated");
                    }
                }
                let is_edit_tool = matches!(
                    owned_ctx.tool_call.name.as_str(),
                    "edit" | "write" | "apply_patch"
                );
                if !owned_ctx.is_error
                    && owned_ctx.result.is_error != Some(true)
                    && (owned_ctx.tool_call.name == "read" || is_edit_tool)
                {
                    let rf_cwd = after_cwd.clone();
                    let rf_policy = after_path_policy.clone();
                    let rf_tool_name = owned_ctx.tool_call.name.clone();
                    let rf_args = owned_ctx.args.clone();
                    let rf_details = owned_ctx.result.details.clone();
                    match tokio::task::spawn_blocking(move || {
                        super::recent_files::RecentFilesTracker::collect_recent_file_entries_blocking(
                            &rf_cwd,
                            &rf_policy,
                            &rf_tool_name,
                            &rf_args,
                            rf_details.as_ref(),
                        )
                    })
                    .await
                    {
                        Ok(entries) if !entries.is_empty() => {
                            if let Some(route) = &review {
                                let mut state = mehh_ai::lock_recover(&route.state);
                                for entry in &entries {
                                    state.edit(&entry.rel_display, &owned_ctx);
                                }
                            }
                            mehh_ai::lock_recover(&after_recent_files).push_entries(entries);
                        }
                        Ok(_) | Err(_) if is_edit_tool => {
                            if let Some(route) = &review {
                                mehh_ai::lock_recover(&route.state)
                                    .mark_incomplete("missing_edit_evidence");
                            }
                        }
                        Ok(_) | Err(_) => {}
                    }
                }
                let mut attached_verify_content = None;
                if matches!(
                    owned_ctx.tool_call.name.as_str(),
                    "write" | "edit" | "apply_patch"
                ) {
                    let current_policy = *mehh_ai::lock_recover(&after_turn_policy);
                    let after_auto_verify = runtime_from_policy(current_policy);
                    let (verify_note, l1_passed, l1_status, _) =
                        crate::post_edit_check::verify_modified_files_with_status(
                            &owned_ctx,
                            &after_cwd,
                            after_auto_verify,
                            Some(&after_sb),
                            Some(&after_inspection),
                            &after_turn_modified,
                            cancel,
                            Some(&after_proxy_pool),
                            after_deferred_catalog.as_deref(),
                            None,
                        )
                        .await;
                    mehh_ai::lock_recover(&gate).record_l1_status(l1_passed, l1_status);
                    if let Some(note) = verify_note {
                        crate::post_edit_check::append_verification_note_to_content(
                            &mut owned_ctx.result.content,
                            &note,
                        );
                        attached_verify_content = Some(owned_ctx.result.content.clone());
                    }
                }
                let mut outcome = crate::audit::apply_after_tool_security(
                    &owned_ctx,
                    Some(&after_sb),
                    Some(&after_audit),
                    "",
                );
                if outcome.content.is_none() {
                    outcome.content = attached_verify_content;
                }
                // Semantic anti-loop (Task 16): observe passively for every profile;
                // intervene only when `semantic_nudge_enabled` is true.
                {
                    let policy = *mehh_ai::lock_recover(&after_turn_policy);
                    crate::tool_inspection::apply_semantic_anti_loop(
                        &owned_ctx,
                        &mut outcome,
                        &after_semantic,
                        after_ledger.as_deref(),
                        policy.anti_loop,
                    );
                }
                let repeated = mehh_ai::lock_recover(&after_semantic).repeated_failure_hypotheses();
                if !repeated.is_empty() {
                    mehh_ai::lock_recover(&gate).record_rejected_hypotheses(repeated);
                }
                outcome
            })
        }));

        let todo_state = self.todo_state.clone();
        let session_cwd_moim = self.cwd.clone();
        let session_trusted = self.trusted;
        let last_moim_file_hash = Arc::new(std::sync::Mutex::new(initial_moim_file_hash));
        let moim_file_cache = Arc::clone(&self.moim_file_cache);
        let checked_post_compaction = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tracked_user_tail = Arc::new(std::sync::Mutex::new(initial_tracked_tail));
        let prompt_started = std::time::Instant::now();
        let meter_max_turns = config.max_turns.unwrap_or(DEFAULT_MAX_AGENT_TURNS);
        let initial_assistant_count = history
            .iter()
            .filter(|m| matches!(m, Message::Assistant(_)))
            .count();
        let meter_overhead_tokens = self.effective_overhead_tokens();
        // (message count, tool_call_id): providers may reuse ids like
        // "call_0" across turns, so id alone cannot dedupe metering.
        let last_metered_tool_call_id: Arc<std::sync::Mutex<Option<(usize, String)>>> =
            Arc::new(std::sync::Mutex::new(None));
        let prepare_prune_state = self.context_prune_state.clone();
        let prepare_accountant = Arc::new(std::sync::Mutex::new(
            super::accountant::ContextAccountant::default(),
        ));
        let prepare_recent_files = Arc::clone(&self.recent_files);
        let prepare_path_policy = self.path_policy();
        let prepare_sandbox_cfg = Arc::clone(&self.sandbox_config);

        config.prepare_request = Some(Arc::new(move |req_ctx, _cancel| {
            let review = review.clone();
            let todo_state = todo_state.clone();
            let session_cwd = session_cwd_moim.clone();
            let last_moim_file_hash = last_moim_file_hash.clone();
            let moim_file_cache = moim_file_cache.clone();
            let checked_post_compaction = checked_post_compaction.clone();
            let tracked_user_tail = tracked_user_tail.clone();
            let last_metered_tool_call_id = last_metered_tool_call_id.clone();
            let prepare_prune_state = prepare_prune_state.clone();
            let prepare_accountant = prepare_accountant.clone();
            let prepare_recent_files = prepare_recent_files.clone();
            let prepare_path_policy = prepare_path_policy.clone();
            let prepare_sandbox_cfg = prepare_sandbox_cfg.clone();

            Box::pin(async move {
                let moim_cwd = session_cwd.clone();
                let moim_raw = if session_trusted {
                    tokio::task::spawn_blocking(move || {
                        mehh_ai::lock_recover(&moim_file_cache).read_cached(&moim_cwd)
                    })
                    .await
                    .ok()
                    .flatten()
                } else {
                    None
                };
                let (block_opt, moim_file_opt) = {
                    let read = todo_state.read().await;
                    read.format_blocks_from_moim(moim_raw.as_deref())
                };

                let mut ctx = req_ctx.context;
                let has_new_assistant = ctx
                    .messages
                    .iter()
                    .filter(|m| matches!(m, Message::Assistant(_)))
                    .skip(initial_assistant_count)
                    .any(|m| {
                        matches!(
                            m,
                            Message::Assistant(a) if !a.stop_reason.is_terminal_failure()
                        )
                    });
                let survey = if let Some(route) = &review {
                    if !has_new_assistant {
                        let _ = route
                            .run(
                                RouteDecision::Survey,
                                crate::verification_state::CheckStatus::NoEvidence,
                                &_cancel,
                            )
                            .await;
                    }
                    mehh_ai::lock_recover(&route.state).survey_advice.clone()
                } else {
                    None
                };
                let recent_snapshot = {
                    let mut rf_guard = mehh_ai::lock_recover(&prepare_recent_files);
                    if has_new_assistant {
                        if let Some(cid) = rf_guard.pending_compaction_id().map(str::to_string) {
                            rf_guard.mark_hydrated(&cid);
                        }
                        None
                    } else {
                        rf_guard.snapshot_for_hydration()
                    }
                };
                let recent_manifest = if let Some((_cid, entries)) = recent_snapshot {
                    let rf_cwd = session_cwd.clone();
                    let rf_policy = prepare_path_policy.clone();
                    let rf_sb = mehh_ai::read_recover(&prepare_sandbox_cfg).clone();
                    tokio::task::spawn_blocking(move || {
                        super::recent_files::build_manifest_blocking(
                            &rf_cwd,
                            session_trusted,
                            &rf_policy,
                            &rf_sb,
                            &entries,
                        )
                    })
                    .await
                    .ok()
                    .flatten()
                } else {
                    None
                };
                let mut changed = false;
                if let Some(advice) = survey {
                    Arc::make_mut(&mut ctx.messages).push(Message::User(mehh_ai::UserMessage {
                        content: UserContent::Text(advice), timestamp: mehh_ai::now_ms(),
                    }));
                    changed = true;
                }
                let mut prune_applied = false;
                {
                    let prune_guard = mehh_ai::lock_recover(&prepare_prune_state);
                    if prune_guard.has_pending_in_memory() {
                        #[cfg(test)]
                        super::bench::record_session_make_mut(&ctx.messages);
                        let msgs_mut = Arc::make_mut(&mut ctx.messages);
                        if prune_guard.apply_pending_in_memory(msgs_mut).0 {
                            changed = true;
                            prune_applied = true;
                        }
                    }
                }
                let mut tail_replacement: Option<Message> = None;

                match ctx.messages.last() {
                    Some(Message::ToolResult(_)) => {
                        let mut attached_post_compaction = false;
                        if last_working_checklist_in_messages(&ctx.messages).is_none()
                            && !checked_post_compaction
                                .swap(true, std::sync::atomic::Ordering::SeqCst)
                        {
                            *mehh_ai::lock_recover(&last_moim_file_hash) =
                                moim_file_opt.as_ref().map(|(_, h)| *h);
                            if let Some(ref block) = block_opt {
                                if let Some(Message::ToolResult(mut tr)) = ctx.messages.last().cloned()
                                {
                                    append_text_to_tool_result(&mut tr, block);
                                    tail_replacement = Some(Message::ToolResult(tr));
                                    attached_post_compaction = true;
                                }
                            }
                        }

                        if !attached_post_compaction {
                            let mut hash_guard = mehh_ai::lock_recover(&last_moim_file_hash);
                            if let Some((ref file_block, hash)) = moim_file_opt {
                                if *hash_guard != Some(hash) {
                                    *hash_guard = Some(hash);
                                    drop(hash_guard);
                                    if let Some(Message::ToolResult(mut tr)) =
                                        ctx.messages.last().cloned()
                                    {
                                        if replace_or_append_moim_in_tool_result(
                                            &mut tr,
                                            file_block,
                                            block_opt.as_deref(),
                                        ) {
                                            tail_replacement = Some(Message::ToolResult(tr));
                                        }
                                    }
                                }
                            } else {
                                *hash_guard = None;
                            }
                        }
                        if let Some(ref rf_block) = recent_manifest {
                            let mut tail_tr = match tail_replacement.take() {
                                Some(Message::ToolResult(tr)) => Some(tr),
                                other => {
                                    tail_replacement = other;
                                    match ctx.messages.last() {
                                        Some(Message::ToolResult(tr)) => Some(tr.clone()),
                                        _ => None,
                                    }
                                }
                            };
                            if let Some(ref mut tr) = tail_tr {
                                let already_has_rf = tr.content.iter().any(|b| match b {
                                    mehh_ai::ToolResultContentBlock::Text(t) => {
                                        t.text.contains(super::recent_files::RECENT_FILES_HEADER)
                                    }
                                    _ => false,
                                });
                                if !already_has_rf {
                                    append_text_to_tool_result(tr, rf_block);
                                    tail_replacement = Some(Message::ToolResult(tr.clone()));
                                }
                            }
                        }
                    }
                    Some(Message::User(tail_user)) => {
                        *mehh_ai::lock_recover(&last_moim_file_hash) =
                            moim_file_opt.as_ref().map(|(_, h)| *h);
                        let len = ctx.messages.len();
                        let prev_block =
                            last_working_checklist_in_messages(&ctx.messages[..len - 1])
                                .map(str::to_string);
                        let desired =
                            desired_checklist_block(block_opt.as_deref(), prev_block.as_deref());
                        let effective_desired: Option<String> = match (
                            desired.filter(|d| prev_block.as_deref() != Some(*d)),
                            recent_manifest.as_deref(),
                        ) {
                            (Some(d), Some(rf)) => Some(format!("{d}\n\n{rf}")),
                            (Some(d), None) => Some(d.to_string()),
                            (None, Some(rf)) => Some(rf.to_string()),
                            (None, None) => None,
                        };

                        let mut tracked_guard = mehh_ai::lock_recover(&tracked_user_tail);
                        let matches_tracked = tracked_guard
                            .as_ref()
                            .is_some_and(|t| t.matches_message(tail_user));

                        if matches_tracked {
                            let cur_injected = tracked_guard
                                .as_ref()
                                .and_then(|t| t.injected_block.as_deref());
                            let target_injected = effective_desired.as_deref();
                            if cur_injected != target_injected {
                                if let Some(tracked) = tracked_guard.as_mut() {
                                    let next_content = tracked.build_content(target_injected);
                                    tracked.injected_block = target_injected.map(str::to_string);
                                    drop(tracked_guard);
                                    let mut updated_user = tail_user.clone();
                                    updated_user.content = next_content;
                                    tail_replacement = Some(Message::User(updated_user));
                                }
                            }
                        } else {
                            drop(tracked_guard);
                            let (tail_span_count, tail_single_block) =
                                trailing_moim_summary_in_user_message(tail_user);
                            let has_rf_in_tail = match &tail_user.content {
                                UserContent::Text(t) => {
                                    t.contains(super::recent_files::RECENT_FILES_HEADER)
                                }
                                UserContent::Blocks(blocks) => blocks.iter().any(|b| match b {
                                    mehh_ai::UserContentBlock::Text(tc) => tc
                                        .text
                                        .contains(super::recent_files::RECENT_FILES_HEADER),
                                    _ => false,
                                }),
                            };
                            if tail_span_count == 0 {
                                let rf_suffix = recent_manifest
                                    .as_deref()
                                    .filter(|_| !has_rf_in_tail);
                                // Filter an unchanged checklist BEFORE composing
                                // with the recent-files suffix; otherwise
                                // prev_block (bare checklist) never equals the
                                // composed block and it gets re-injected forever.
                                // Also check anywhere-in-history: when a manifest
                                // follows the checklist in the previous message,
                                // trailing extraction misses it entirely.
                                let prev_anywhere =
                                    last_working_checklist_anywhere_in_messages(
                                        &ctx.messages[..len - 1],
                                    );
                                let desired = desired.filter(|d| {
                                    prev_block.as_deref() != Some(*d)
                                        && prev_anywhere.as_deref() != Some(*d)
                                });
                                let effective_desired: Option<String> = match (desired, rf_suffix) {
                                    (Some(d), Some(rf)) => Some(format!("{d}\n\n{rf}")),
                                    (Some(d), None) => Some(d.to_string()),
                                    (None, Some(rf)) => Some(rf.to_string()),
                                    (None, None) => None,
                                };
                                if let Some(ref eff) = effective_desired {
                                    if desired.is_none() || prev_block.as_deref() != Some(eff.as_str()) {
                                        let next_tracked = TrackedUserTail {
                                            timestamp: tail_user.timestamp,
                                            base_content: tail_user.content.clone(),
                                            injected_block: Some(eff.clone()),
                                        };
                                        let mut updated_user = tail_user.clone();
                                        updated_user.content = next_tracked.build_content(Some(eff));
                                        *mehh_ai::lock_recover(&tracked_user_tail) =
                                            Some(next_tracked);
                                        tail_replacement = Some(Message::User(updated_user));
                                    }
                                }
                            } else {
                                let already_exact = match desired {
                                    Some(d) => tail_span_count == 1 && tail_single_block == Some(d),
                                    None => tail_span_count == 0,
                                };
                                if !already_exact {
                                    if let Some(d) = desired {
                                        if tail_span_count > 0 || prev_block.as_deref() != Some(d) {
                                            let mut updated_user = tail_user.clone();
                                            replace_moim_in_user_message(&mut updated_user, d);
                                            tail_replacement = Some(Message::User(updated_user));
                                        }
                                    } else {
                                        let mut updated_user = tail_user.clone();
                                        if strip_generated_moim_from_user_message(&mut updated_user)
                                        {
                                            tail_replacement = Some(Message::User(updated_user));
                                        }
                                    }
                                }
                                if let Some(ref rf_block) = recent_manifest {
                                    if !has_rf_in_tail {
                                        let mut updated_user = match tail_replacement.take() {
                                            Some(Message::User(u)) => u,
                                            _ => tail_user.clone(),
                                        };
                                        append_moim_in_user_message(&mut updated_user, rf_block);
                                        tail_replacement = Some(Message::User(updated_user));
                                    }
                                }
                            }
                        }
                    }
                    _ => {
                        if let Some(ref block) = block_opt {
                            if !ctx.messages.iter().any(|m| matches!(m, Message::User(_))) {
                                *mehh_ai::lock_recover(&last_moim_file_hash) =
                                    moim_file_opt.as_ref().map(|(_, h)| *h);
                                #[cfg(test)]
                                super::bench::record_session_make_mut(&ctx.messages);
                                let messages = Arc::make_mut(&mut ctx.messages);
                                #[cfg(test)]
                                let before = messages.capacity();
                                messages.push(Message::User(UserMessage {
                                    content: UserContent::Text(block.clone()),
                                    timestamp: now_ms(),
                                }));
                                #[cfg(test)]
                                super::bench::record_history_extend(before, messages.capacity(), false);
                                changed = true;
                            }
                        }
                    }
                }

                if prune_applied {
                    mehh_ai::lock_recover(&prepare_accountant).invalidate();
                }
                let tail_tool_call_id = match tail_replacement.as_ref().or_else(|| ctx.messages.last()) {
                    Some(Message::ToolResult(tr)) => Some(tr.tool_call_id.clone()),
                    _ => None,
                };
                if let Some(tc_id) = tail_tool_call_id {
                    let meter_key = (ctx.messages.len(), tc_id);
                    let should_meter = {
                        let mut guard = mehh_ai::lock_recover(&last_metered_tool_call_id);
                        if guard.as_ref() != Some(&meter_key) {
                            *guard = Some(meter_key);
                            true
                        } else {
                            false
                        }
                    };
                    if should_meter {
                        let (turn_num, ctx_tokens, cached, cost) = {
                            let mut acct = mehh_ai::lock_recover(&prepare_accountant);
                            acct.sync(&ctx.messages, meter_overhead_tokens);
                            let turn_num = acct
                                .assistant_turns
                                .saturating_sub(initial_assistant_count)
                                .saturating_add(1);
                            (turn_num, acct.context_tokens, acct.total_cached, acct.total_cost)
                        };
                        let ctx_window = req_ctx.model.context_window.max(1) as usize;
                        let pct = ((ctx_tokens as u128 * 100) / ctx_window as u128).min(999);
                        let used_k = ctx_tokens / 1000;
                        let win_k = ctx_window / 1000;
                        let elapsed_s = prompt_started.elapsed().as_secs();
                        let meter_line = format!(
                            "[meter: turn {turn_num}/{meter_max_turns} | ctx {pct}% ({used_k}k/{win_k}k) | cached {cached} | elapsed {elapsed_s}s | ${cost:.2}]"
                        );
                        let tail_tr = match tail_replacement.take() {
                            Some(Message::ToolResult(tr)) => Some(tr),
                            other => {
                                tail_replacement = other;
                                match ctx.messages.last() {
                                    Some(Message::ToolResult(tr)) => Some(tr.clone()),
                                    _ => None,
                                }
                            }
                        };
                        if let Some(mut tr) = tail_tr {
                            insert_meter_before_trailing_moim(&mut tr, &meter_line);
                            tail_replacement = Some(Message::ToolResult(tr));
                        }
                    }
                }

                if let (Some(ref tail), Some(prev_last)) = (&tail_replacement, ctx.messages.last())
                {
                    mehh_ai::lock_recover(&prepare_accountant).record_replacement(
                        ctx.messages.len() - 1,
                        prev_last,
                        tail,
                        meter_overhead_tokens,
                    );
                }

                if changed {
                    if let Some(tail) = tail_replacement {
                        #[cfg(test)]
                        super::bench::record_session_make_mut(&ctx.messages);
                        let msgs_mut = Arc::make_mut(&mut ctx.messages);
                        if let Some(last) = msgs_mut.last_mut() {
                            *last = tail;
                        } else {
                            #[cfg(test)]
                            let before = msgs_mut.capacity();
                            msgs_mut.push(tail);
                            #[cfg(test)]
                            super::bench::record_history_extend(before, msgs_mut.capacity(), false);
                        }
                    }
                    Some(mehh_agent::AgentRequestUpdate {
                        context: Some(ctx),
                        ..Default::default()
                    })
                } else {
                    tail_replacement.map(|tail| mehh_agent::AgentRequestUpdate {
                        tail_replacement: Some(tail),
                        ..Default::default()
                    })
                }
            })
        }));

        let lead_worker_turn = self.lead_worker.clone();
        let requested_thinking = self.thinking_level;
        let thinking_explicitly_off = self.thinking_explicitly_off;
        let has_explicit_api_key = self.has_explicit_api_key;
        let lead_provider = self.model.provider.clone();
        let turn_auth_file = self.auth_file.clone();
        let turn_models_file = self.models_file.clone();
        let turn_key_cache: crate::subagent::ApiKeyCache =
            Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let turn_key_inflight: crate::subagent::ApiKeyInflightLocks =
            Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let turn_usage_ledger = usage_ledger;
        let turn_policy_handle = Arc::clone(&self.turn_policy);
        let turn_raw_profile = self
            .cli_session_overrides
            .harness_profile
            .or(self.settings.harness_profile)
            .unwrap_or_default();
        let turn_merged_auto_verify = self.settings.auto_verify;
        let turn_global_auth = self.global_l1_authority;
        let last_turn_was_worker =
            Arc::new(std::sync::atomic::AtomicBool::new(initial_using_worker));
        config.prepare_next_turn = Some(Arc::new(move |turn_ctx, _cancel| {
            let lead_worker = lead_worker_turn.clone();
            let lead_provider = lead_provider.clone();
            let turn_auth_file = turn_auth_file.clone();
            let turn_models_file = turn_models_file.clone();
            let turn_key_cache = turn_key_cache.clone();
            let turn_key_inflight = turn_key_inflight.clone();
            let turn_usage_ledger = turn_usage_ledger.clone();
            let turn_policy_handle = Arc::clone(&turn_policy_handle);
            let last_turn_was_worker = Arc::clone(&last_turn_was_worker);
            Box::pin(async move {
                let stop_reason = turn_ctx.assistant_message.stop_reason;
                if stop_reason == mehh_ai::StopReason::PauseTurn {
                    return None;
                }
                let (
                    is_active,
                    next_model,
                    next_provider,
                    current_key,
                    using_worker,
                    switched,
                ) = {
                    let mut mgr = mehh_ai::lock_recover(&lead_worker);
                    let is_empty_assistant = turn_ctx.assistant_message.content.is_empty();
                    let repetition_detected = turn_ctx
                        .tool_results
                        .iter()
                        .any(crate::tool_inspection::is_repetition_block_result);
                    // finish_turn already recorded any semantic-break outcome
                    // for this turn (exactly once). Never record it again here;
                    // only record the ordinary outcome when finish_turn did not.
                    let prev_using_worker =
                        last_turn_was_worker.load(std::sync::atomic::Ordering::Acquire);
                    let already_recorded = mgr.semantic_outcome_recorded(turn_ctx.turn_index);
                    let is_repetition_break = is_empty_assistant || repetition_detected;
                    if !already_recorded {
                        mgr.record_turn_outcome(stop_reason, is_repetition_break);
                    }

                    let active_model = mgr.active_model();
                    let active_provider = mgr.active_provider();
                    let current_key = mgr.active_api_key();
                    let next_using_worker = mgr.should_use_worker();
                    last_turn_was_worker
                        .store(next_using_worker, std::sync::atomic::Ordering::Release);
                    let switched = active_model.id != turn_ctx.assistant_message.model
                        || active_model.provider != turn_ctx.assistant_message.provider
                        || prev_using_worker != next_using_worker;
                    (
                        mgr.is_active(),
                        active_model,
                        active_provider,
                        current_key,
                        next_using_worker,
                        switched,
                    )
                };
                // Refresh turn-scoped policy immediately after selecting active model/role (never hold lock across await).
                {
                    let next_policy = match turn_global_auth.as_ref() {
                        Some(auth) => crate::harness_policy::resolve_turn_policy_for_role(
                            turn_raw_profile,
                            &next_model,
                            turn_merged_auto_verify,
                            auth,
                            using_worker,
                        ),
                        None => {
                            let ceiling = crate::harness_policy::l1_ceiling(
                                turn_raw_profile,
                                turn_merged_auto_verify,
                                next_model.tier,
                                None,
                            );
                            crate::harness_policy::TurnHarnessPolicy::resolve(
                                turn_raw_profile,
                                &next_model,
                                turn_merged_auto_verify,
                                ceiling,
                            )
                        }
                    };
                    *mehh_ai::lock_recover(&turn_policy_handle) = next_policy;
                }

                let skip_explicit =
                    has_explicit_api_key && next_model.provider.eq_ignore_ascii_case(&lead_provider);
                let refreshed_key: Option<Option<String>> = if !skip_explicit
                    && !next_model.provider.eq_ignore_ascii_case("faux")
                    && !next_model.api.eq_ignore_ascii_case("faux")
                {
                    match crate::subagent::SubagentTool::resolve_cached_api_key(
                        &turn_key_cache,
                        &turn_key_inflight,
                        &next_model.provider,
                        turn_auth_file.as_deref(),
                        turn_models_file.as_deref(),
                    )
                    .await
                    {
                        Ok(Some(k)) if current_key.as_deref() != Some(k.as_str()) => {
                            let mut mgr = mehh_ai::lock_recover(&lead_worker);
                            if using_worker {
                                mgr.set_worker_api_key(Some(k.clone()));
                            } else {
                                mgr.set_lead_api_key(Some(k.clone()));
                            }
                            Some(Some(k))
                        }
                        Ok(None) if current_key.is_some() => {
                            let mut mgr = mehh_ai::lock_recover(&lead_worker);
                            if using_worker {
                                mgr.set_worker_api_key(None);
                            } else {
                                mgr.set_lead_api_key(None);
                            }
                            Some(None)
                        }
                        _ => None,
                    }
                } else {
                    None
                };

                if is_active && switched {
                    let next_api_key = refreshed_key.unwrap_or(current_key);
                    let (eff, send_off) = normalize_thinking_for_model(
                        &next_model,
                        requested_thinking,
                        thinking_explicitly_off,
                    );
                    let next_thinking = match eff {
                        Some(lvl) => Some(lvl),
                        None if send_off => Some(ThinkingLevel::Off),
                        None => None,
                    };
                    let metered_next = crate::usage_ledger::maybe_meter_provider(
                        next_provider,
                        turn_usage_ledger.as_ref(),
                        if using_worker {
                            crate::usage_ledger::CallKind::Worker
                        } else {
                            crate::usage_ledger::CallKind::Main
                        },
                    );
                    Some(mehh_agent::AgentLoopTurnUpdate {
                        model: Some(next_model),
                        provider: Some(metered_next),
                        api_key: Some(next_api_key),
                        thinking_level: Some(next_thinking),
                        ..Default::default()
                    })
                } else {
                    refreshed_key.map(|next_api_key| mehh_agent::AgentLoopTurnUpdate {
                        api_key: Some(next_api_key),
                        ..Default::default()
                    })
                }
            })
        }));

        (user_msg, history, config)
    }

    /// Prepares input, history, and agent loop configuration for a prompt turn.
    pub fn prepare_prompt(&self, text: &str) -> (Message, Vec<Message>, AgentLoopConfig) {
        self.prepare_prompt_content(UserContent::Text(text.to_string()))
    }

    fn take_and_build_pending_context_edit_entries(
        &mut self,
    ) -> (Vec<crate::session::SessionEntryKind>, Vec<(usize, usize)>) {
        let pending = {
            let mut guard = mehh_ai::lock_recover(&self.context_prune_state);
            guard.clear_in_memory_and_take_to_persist()
        };
        if pending.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let active_entries = self.session.active_path_entries();
        let edits = crate::session::collect_context_edits(&active_entries);
        let mut out = Vec::with_capacity(pending.len());
        let mut savings_records = Vec::with_capacity(pending.len());

        for item in pending {
            let target = active_entries.iter().rev().find_map(|entry| {
                if edits.get(entry.id.as_str()).is_some_and(|rep| rep.is_none()) {
                    return None;
                }
                if let crate::session::SessionEntryKind::Message {
                    message: Message::ToolResult(tr),
                } = &entry.kind
                {
                    if tr.tool_call_id == item.tool_call_id {
                        let existing_rep = edits.get(entry.id.as_str()).and_then(|rep| rep.as_ref());
                        let current_blocks = existing_rep.map_or_else(
                            || tr.content.clone(),
                            |rep| rep.content.to_tool_result_content(),
                        );
                        return Some((entry.id.clone(), current_blocks));
                    }
                }
                None
            });
            if let Some((target_id, current_blocks)) = target {
                let stub = crate::context_prune::prune_stub(&item.summary);
                let (next_blocks, raw, sent) =
                    crate::context_prune::replace_tool_result_text_preserving_images_and_moim(
                        &current_blocks,
                        &stub,
                    );
                savings_records.push((raw, sent));
                out.push(crate::session::SessionEntryKind::ContextEdit {
                    target_id,
                    replacement: Some(crate::session::ContextEditReplacement {
                        content: crate::session::ContextEditableContent::ToolResult(next_blocks),
                    }),
                });
            }
        }
        (out, savings_records)
    }

    fn has_completed_assistant_message(messages: &[Message]) -> bool {
        messages.iter().any(|m| {
            matches!(
                m,
                Message::Assistant(a) if !a.stop_reason.is_terminal_failure()
            )
        })
    }

    /// Appends new messages from an agent turn to the session manager.
    /// Sync helper used by the interactive SIGINT fallback path (and tests);
    /// the async `finish_prompt_async` is preferred on the main prompt path.
    #[doc(hidden)]
    pub fn finish_prompt(&mut self, new_messages: &[Message]) -> Result<()> {
        *mehh_ai::lock_recover(&self.active_cancel) = None;
        let sanitized_messages =
            super::recent_files::strip_recent_files_from_messages(new_messages);
        if !sanitized_messages.is_empty() {
            self.session.append_entries(
                sanitized_messages
                    .into_iter()
                    .map(|message| crate::session::SessionEntryKind::Message { message }),
            )?;
        }
        let (context_edits, savings_records) = self.take_and_build_pending_context_edit_entries();
        if !context_edits.is_empty() {
            self.session.append_entries(context_edits)?;
            self.record_context_savings_batch(&savings_records);
        }
        if Self::has_completed_assistant_message(new_messages) {
            let mut rf_guard = mehh_ai::lock_recover(&self.recent_files);
            if let Some(cid) = rf_guard.pending_compaction_id().map(str::to_string) {
                rf_guard.mark_hydrated(&cid);
            }
        }
        if self
            .skills_dirty
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            self.reload_skills_after_write();
        }
        Ok(())
    }

    /// Async variant of [`Self::finish_prompt`] that runs blocking disk I/O + `sync_all`
    /// inside `tokio::task::spawn_blocking`.
    pub async fn finish_prompt_async(&mut self, new_messages: &[Message]) -> Result<()> {
        *mehh_ai::lock_recover(&self.active_cancel) = None;
        self.persist_prompt_messages(new_messages).await
    }

    async fn persist_prompt_messages(&mut self, new_messages: &[Message]) -> Result<()> {
        #[cfg(test)]
        if let Some((ready, resume)) = self.persist_gate.take() {
            let _ = ready.send(());
            let _ = resume.await;
        }
        if Self::has_completed_assistant_message(new_messages) {
            let mut rf_guard = mehh_ai::lock_recover(&self.recent_files);
            if let Some(cid) = rf_guard.pending_compaction_id().map(str::to_string) {
                rf_guard.mark_hydrated(&cid);
            }
        }
        let sanitized_messages =
            super::recent_files::strip_recent_files_from_messages(new_messages);
        let prepared = self.session.prepare_append_entries(
            sanitized_messages
                .into_iter()
                .map(|message| crate::session::SessionEntryKind::Message { message }),
        )?;
        if !prepared.entries_is_empty() {
            let _ = self.session.execute_prepared_append_async(prepared).await?;
        }
        let (context_edits, savings_records) = self.take_and_build_pending_context_edit_entries();
        if !context_edits.is_empty() {
            let prepared_edits = self.session.prepare_append_entries(context_edits)?;
            if !prepared_edits.entries_is_empty() {
                let _ = self
                    .session
                    .execute_prepared_append_async(prepared_edits)
                    .await?;
            }
            self.record_context_savings_batch(&savings_records);
        }
        if self
            .skills_dirty
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            if self.cli_session_overrides.skip_skills {
                self.skills = Vec::new();
            } else {
                let cwd = self.cwd.clone();
                let trusted = self.trusted;
                let loaded = tokio::task::spawn_blocking(move || {
                    crate::skills::load_skills_with_trust(&cwd, trusted)
                })
                .await
                .unwrap_or_default();
                self.skills = loaded;
            }
            self.sync_skills_handle();
            self.rebuild_system_prompt();
        }
        Ok(())
    }

    fn plan_post_compaction_working_checklist_edit(
        &self,
        block: &str,
    ) -> Option<(String, crate::session::ContextEditReplacement)> {
        let active = self.session.active_path_entries();
        let (compact_pos, _, first_kept_pos) = crate::session::find_compaction_window(&active)?;
        // `find_compaction_window` falls back to `0` when `first_kept_entry_id` is absent;
        // never attach a ContextEdit to a pre-compaction entry unless entry 0 actually matched.
        if first_kept_pos == 0 {
            if let crate::session::SessionEntryKind::Compaction {
                first_kept_entry_id,
                ..
            } = &active[compact_pos].kind
            {
                if active.first().is_none_or(|e| e.id != *first_kept_entry_id) {
                    return None;
                }
            }
        }

        let edits = crate::session::collect_context_edits(&active);

        for entry in active[first_kept_pos..compact_pos].iter().rev() {
            if edits.get(entry.id.as_str()).is_some_and(|rep| rep.is_none()) {
                continue;
            }
            let existing_rep = edits.get(entry.id.as_str()).and_then(|rep| rep.as_ref());
            if let crate::session::SessionEntryKind::Message { message } = &entry.kind {
                match message {
                    Message::ToolResult(tr) => {
                        let mut updated = tr.clone();
                        if let Some(rep) = existing_rep {
                            updated.content = rep.content.to_tool_result_content();
                        }
                        append_text_to_tool_result(&mut updated, block);
                        return Some((
                            entry.id.clone(),
                            crate::session::ContextEditReplacement {
                                content: crate::session::ContextEditableContent::ToolResult(
                                    updated.content,
                                ),
                            },
                        ));
                    }
                    Message::User(u) => {
                        let mut updated = u.clone();
                        if let Some(rep) = existing_rep {
                            updated.content = rep.content.to_user_content();
                        }
                        replace_moim_in_user_message(&mut updated, block);
                        let content = match updated.content {
                            UserContent::Text(s) => {
                                crate::session::ContextEditableContent::Text(s)
                            }
                            UserContent::Blocks(blocks) => {
                                crate::session::ContextEditableContent::User(blocks)
                            }
                        };
                        return Some((
                            entry.id.clone(),
                            crate::session::ContextEditReplacement { content },
                        ));
                    }
                    _ => {}
                }
            }
        }

        None
    }

    fn persist_working_checklist_after_compaction_with_block(&mut self, block: &str) -> Result<()> {
        if let Some((target_id, replacement)) =
            self.plan_post_compaction_working_checklist_edit(block)
        {
            self.session
                .append_context_edit(target_id, Some(replacement))?;
        }
        Ok(())
    }

    fn needs_post_compaction_working_checklist(&self) -> bool {
        !self.session.active_context_has_working_checklist()
    }

    /// Persists the active `<working_checklist>` via a `ContextEdit` on the latest kept
    /// `ToolResult` or `User` message when a post-compaction history dropped all prior checklists.
    pub fn persist_working_checklist_after_compaction(&mut self) -> Result<()> {
        if !self.needs_post_compaction_working_checklist() {
            return Ok(());
        }
        let moim_raw = self.trusted.then(|| read_bounded_moim(&self.cwd)).flatten();
        let Some(block) = self
            .todo_state
            .try_read()
            .ok()
            .and_then(|g| g.format_blocks_from_moim(moim_raw.as_deref()).0)
        else {
            return Ok(());
        };
        self.persist_working_checklist_after_compaction_with_block(&block)
    }

    /// Async counterpart to `persist_working_checklist_after_compaction` that awaits `todo_state`
    /// and offloads MOIM disk read and `ContextEdit` `sync_all()` persistence to `spawn_blocking`.
    pub async fn persist_working_checklist_after_compaction_async(&mut self) -> Result<()> {
        if !self.needs_post_compaction_working_checklist() {
            return Ok(());
        }
        let moim_raw = if self.trusted {
            let cwd = self.cwd.clone();
            tokio::task::spawn_blocking(move || read_bounded_moim(&cwd))
                .await
                .context("MOIM read task panicked")?
        } else {
            None
        };
        let block = {
            let guard = self.todo_state.read().await;
            guard.format_blocks_from_moim(moim_raw.as_deref()).0
        };
        let Some(block) = block else {
            return Ok(());
        };
        if let Some((target_id, replacement)) =
            self.plan_post_compaction_working_checklist_edit(&block)
        {
            let prepared = self.session.prepare_append_entries(std::iter::once(
                crate::session::SessionEntryKind::ContextEdit {
                    target_id,
                    replacement: Some(replacement),
                },
            ))?;
            let _ = self.session.execute_prepared_append_async(prepared).await?;
        }
        Ok(())
    }

    /// Sends user content through the agent loop, expanding skills or prompt templates,
    /// performing proactive and reactive overflow auto-compaction (when enabled, default true),
    /// and persisting messages to the session.
    pub async fn prompt_content(
        &mut self,
        content: UserContent,
        on_event: Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>,
    ) -> Result<Vec<Message>> {
        self.prompt_content_with_expand(content, on_event, true)
            .await
    }

    pub fn begin_new_external_user_prompt(
        &self,
        cancel: &CancellationToken,
    ) -> Option<PendingPromptSnapshot> {
        if cancel.is_cancelled() {
            return None;
        }
        // Fresh external prompt resets the semantic window (Task 16). Overflow
        let mut review = mehh_ai::lock_recover(&self.review_state);
        let calls = review.calls;
        let pair_disallowed = review.pair_disallowed;
        *review = Default::default();
        review.calls = calls;
        review.pair_disallowed = pair_disallowed;
        review.signals.remaining_calls = self.workflow_config().map_or(0, |cfg| cfg.calls());
        review.signals.has_distinct_worker = self.review_targets.is_some();
        review.signals.requested_survey = self.survey;
        drop(review);
        // retries/continuations never reach this hook, so state survives them.
        mehh_ai::lock_recover(&self.semantic_anti_loop).reset();
        // Refresh initial Lead policy before checking gate_enabled so a prior
        // prompt ending on a Worker (completion_gate = Off) cannot suppress snapshotting.
        let gate_enabled = {
            let mut lw = mehh_ai::lock_recover(&self.lead_worker);
            lw.reset_for_new_prompt();
            let active_model = lw.active_model();
            let using_worker = lw.should_use_worker();
            drop(lw);
            let initial_turn_policy =
                self.compute_turn_policy_for_role(&active_model, using_worker);
            *mehh_ai::lock_recover(&self.turn_policy) = initial_turn_policy;
            crate::verification_state::enabled(initial_turn_policy.completion_gate, self.code_guidance())
        };
        Some(PendingPromptSnapshot {
            verification: Arc::clone(&self.verification),
            cwd: self.cwd.clone(),
            trusted: self.trusted,
            gate_enabled,
        })
    }

    pub(crate) async fn on_new_external_user_prompt(&self, cancel: &CancellationToken) {
        if let Some(pending) = self.begin_new_external_user_prompt(cancel) {
            pending.finish(cancel).await;
        }
    }

    pub(super) fn wrap_bench_event_listener(
        &self,
        on_event: Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>,
    ) -> Option<Arc<dyn Fn(AgentEvent) + Send + Sync>> {
        let Some(ledger) = self.usage_ledger_snapshot() else {
            return on_event;
        };
        let record_turn_end = move |event: &AgentEvent| {
            if let AgentEvent::TurnEnd {
                message,
                tool_results,
            } = event
            {
                let empty_aborted = message.content.is_empty()
                    && message.stop_reason == mehh_ai::StopReason::Aborted
                    && tool_results.is_empty();
                if empty_aborted {
                    return;
                }
                ledger.record_turn();
                let rep_count = tool_results
                    .iter()
                    .filter(|r| crate::tool_inspection::is_repetition_block_result(r))
                    .count() as u64;
                if rep_count > 0 {
                    ledger.record_repetition_loop_events(rep_count);
                }
            }
        };
        match on_event {
            Some(inner) => Some(Arc::new(move |event: AgentEvent| {
                record_turn_end(&event);
                inner(event);
            })),
            None => Some(Arc::new(move |event: AgentEvent| {
                record_turn_end(&event);
            })),
        }
    }

    /// Sends user content through the agent loop with explicit control over whether
    /// `/skill:` and `/template` expansion runs on the input text.
    pub async fn prompt_content_with_expand(
        &mut self,
        content: UserContent,
        on_event: Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>,
        expand_input: bool,
    ) -> Result<Vec<Message>> {
        self.pending_warnings.clear();
        let (pre_cancel, mut cancel_guard) = ActiveCancelGuard::install_fresh(
            self.active_cancel.clone(),
            self.active_cancel_gen.clone(),
        );

        #[cfg(test)]
        if let Some(tx) = self.pre_cancel_tx.take() {
            let _ = tx.send(pre_cancel.clone());
        }
        let auth_res = tokio::select! {
            _ = pre_cancel.cancelled() => anyhow::bail!("Operation aborted"),
            res = self.ensure_api_key(None) => res,
        };
        auth_res?;
        if pre_cancel.is_cancelled() {
            anyhow::bail!("Operation aborted");
        }

        let compaction_warning = self.run_proactive_compaction_inner(false).await;
        if pre_cancel.is_cancelled() {
            anyhow::bail!("Operation aborted");
        }
        if let Some(warning) = compaction_warning {
            self.pending_warnings.push(warning);
        }

        self.on_new_external_user_prompt(&pre_cancel).await;
        if pre_cancel.is_cancelled() {
            anyhow::bail!("Operation aborted");
        }
        const MAX_OVERFLOW_RETRIES: u8 = 3;
        const MAX_TOTAL_OVERFLOW_RETRIES: u8 = 6;
        let mut overflow_streak: u8 = 0;
        let mut total_overflow_retries: u8 = 0;
        let mut combined_prefix: Vec<Message> = Vec::new();
        let on_event = self.wrap_bench_event_listener(on_event);
        let (user_msg, history, config) =
            self.prepare_prompt_content_with_expand(content.clone(), expand_input);
        let mut turn_cancel = config.cancel.clone();
        cancel_guard.set_token(turn_cancel.clone());
        let mut new_messages =
            run_agent_loop(vec![user_msg], history, config, on_event.clone()).await;
        {
            let flushed: Vec<String> =
                std::mem::take(&mut *mehh_ai::lock_recover(&self.finish_verify_warnings));
            self.pending_warnings.extend(flushed);
        }

        while self.is_overflow_turn(&new_messages) {
            if pre_cancel.is_cancelled() || turn_cancel.is_cancelled() {
                self.clear_pending_context_prunes();
                anyhow::bail!("Operation aborted");
            }
            let has_progress_before_overflow = new_messages.len() >= 2
                && new_messages[..new_messages.len() - 1].iter().any(|m| {
                    matches!(
                        m,
                        Message::Assistant(a)
                            if !a.stop_reason.is_terminal_failure() && !a.content.is_empty()
                    )
                });
            if has_progress_before_overflow {
                overflow_streak = 0;
            }
            if overflow_streak >= MAX_OVERFLOW_RETRIES
                || total_overflow_retries >= MAX_TOTAL_OVERFLOW_RETRIES
            {
                break;
            }
            overflow_streak += 1;
            total_overflow_retries += 1;

            if combined_prefix.is_empty() && can_retry_overflow_from_scratch(&new_messages) {
                self.clear_pending_context_prunes();
                // Case A: Clean turn-0 overflow (only initial User + overflow Assistant) -> safe to compact & retry prompt.
                match self.try_overflow_compaction().await {
                    Ok(true) => {
                        if pre_cancel.is_cancelled() || turn_cancel.is_cancelled() {
                            self.clear_pending_context_prunes();
                            anyhow::bail!("Operation aborted");
                        }
                        self.clear_semantic_recorded_turn_for_retry();
                        let (retry_user, retry_history, retry_config) =
                            self.prepare_prompt_content_with_expand(content.clone(), expand_input);
                        let retry_cancel = retry_config.cancel.clone();
                        cancel_guard.set_token(retry_cancel.clone());
                        turn_cancel = retry_cancel;
                        new_messages = run_agent_loop(
                            vec![retry_user],
                            retry_history,
                            retry_config,
                            on_event.clone(),
                        )
                        .await;
                        {
                            let flushed: Vec<String> = std::mem::take(
                                &mut *mehh_ai::lock_recover(&self.finish_verify_warnings),
                            );
                            self.pending_warnings.extend(flushed);
                        }
                        continue;
                    }
                    Ok(false) => break,
                    Err(e) => {
                        // The overflow turn must not be persisted: it is only a
                        // trigger for compaction, and retry deliberately avoids
                        // saving it. Surface the failure instead of swallowing it.
                        if e.to_string().to_lowercase().contains("aborted") {
                            return Err(e);
                        }
                        return Err(e).context("Overflow auto-compaction failed");
                    }
                }
            } else if !new_messages.is_empty()
                && matches!(new_messages.last(), Some(Message::Assistant(_)))
            {
                // Case B: Mid-turn overflow after completed turns, tools, drained queue messages,
                // or immediate 1-message continuation overflow.
                // Persist non-empty completed prefix (everything before the trailing overflow AssistantMessage),
                // compact/truncate the session, and resume with empty prompts so prior turns/tools are never re-executed.
                let prefix = &new_messages[..new_messages.len() - 1];
                if !prefix.is_empty() {
                    self.persist_prompt_messages(prefix).await?;
                    extend_prompt_history(&mut combined_prefix, prefix);
                }
                if pre_cancel.is_cancelled() || turn_cancel.is_cancelled() {
                    self.clear_pending_context_prunes();
                    anyhow::bail!("Operation aborted");
                }
                match self.try_overflow_compaction().await {
                    Ok(true) => {
                        if pre_cancel.is_cancelled() || turn_cancel.is_cancelled() {
                            self.clear_pending_context_prunes();
                            anyhow::bail!("Operation aborted");
                        }
                        self.clear_semantic_recorded_turn_for_retry();
                        let (_, retry_history, retry_config) =
                            self.prepare_prompt_content_with_expand(UserContent::Text(String::new()), false);
                        let retry_cancel = retry_config.cancel.clone();
                        cancel_guard.set_token(retry_cancel.clone());
                        turn_cancel = retry_cancel;
                        new_messages =
                            run_agent_loop(Vec::new(), retry_history, retry_config, on_event.clone())
                                .await;
                        {
                            let flushed: Vec<String> = std::mem::take(
                                &mut *mehh_ai::lock_recover(&self.finish_verify_warnings),
                            );
                            self.pending_warnings.extend(flushed);
                        }
                        continue;
                    }
                    Ok(false) => {
                        cancel_guard.disarm_and_clear();
                        let trailing = &new_messages[new_messages.len() - 1..];
                        self.finish_prompt_async(trailing).await?;
                        extend_prompt_history(&mut combined_prefix, trailing);
                        return Ok(combined_prefix);
                    }
                    Err(e) => {
                        if e.to_string().to_lowercase().contains("aborted") {
                            return Err(e);
                        }
                        return Err(e).context("Overflow auto-compaction failed");
                    }
                }
            } else {
                break;
            }
        }

        cancel_guard.disarm_and_clear();
        self.finish_prompt_async(&new_messages).await?;
        #[cfg(test)]
        let before = combined_prefix.capacity();
        combined_prefix.extend(new_messages);
        #[cfg(test)]
        super::bench::record_history_extend(before, combined_prefix.capacity(), false);
        Ok(combined_prefix)
    }

    /// Sends a user prompt through the agent loop, expanding skills or prompt templates,
    /// performing proactive and reactive overflow auto-compaction (when enabled, default true),
    /// and persisting messages to the session.
    pub async fn prompt(
        &mut self,
        text: &str,
        on_event: Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>,
    ) -> Result<Vec<Message>> {
        self.prompt_content(UserContent::Text(text.to_string()), on_event)
            .await
    }
}
