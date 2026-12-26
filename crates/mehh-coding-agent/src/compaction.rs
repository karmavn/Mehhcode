//! Context compaction and history summarization for long agent sessions.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use mehh_agent::types::tool_to_definition;
use mehh_agent::AgentTool;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use mehh_ai::{
    now_ms, AssistantContentBlock, Context, LlmProvider, Message, Model, StreamOptions,
    UserContent, UserMessage,
};

use crate::session::{ContextEditReplacement, SessionEntry, SessionEntryKind};

/// Default token threshold retained at the tail of the active branch.
pub const DEFAULT_KEEP_RECENT_TOKENS: usize = 20_000;

/// Default headroom reserved before `context_window` to trigger proactive auto-compaction.
pub const DEFAULT_RESERVE_TOKENS: usize = 16_384;

/// Maximum character limit for tool results in serialized conversation transcripts.
pub const TOOL_RESULT_MAX_CHARS: usize = 2000;

/// Maximum character limit per tool-call argument value in serialized conversation transcripts.
pub const TOOL_CALL_ARG_MAX_CHARS: usize = 1000;

/// Maximum total character limit across all argument values of a single tool call in
/// serialized conversation transcripts.
pub const TOOL_CALL_TOTAL_ARGS_MAX_CHARS: usize = 2000;

/// Budget settings controlling proactive and overflow-triggered compaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionSettings {
    pub enabled: bool,
    pub reserve_tokens: usize,
    pub keep_recent_tokens: usize,
}

impl Default for CompactionSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            reserve_tokens: DEFAULT_RESERVE_TOKENS,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
        }
    }
}

impl CompactionSettings {
    /// Scales reserve and keep-recent budgets proportionally for smaller context windows.
    pub fn for_context_window(context_window: u64, enabled: bool) -> Self {
        let cw = usize::try_from(context_window).unwrap_or(usize::MAX);
        if cw == 0 {
            return Self {
                enabled,
                ..Self::default()
            };
        }
        // Floors keep tiny-window budgets usable, but clamp them to a
        // fraction of the window so they can never meet/exceed it (which
        // would make should_auto_compact fire on an empty context).
        let reserve_tokens = DEFAULT_RESERVE_TOKENS.min(cw / 5).max(1024).min(cw / 2);
        let keep_recent_tokens = DEFAULT_KEEP_RECENT_TOKENS
            .min(cw / 4)
            .max(2048)
            .min((cw / 4).saturating_mul(3))
            .min(cw.saturating_sub(reserve_tokens));
        Self {
            enabled,
            reserve_tokens,
            keep_recent_tokens,
        }
    }
}

/// Returns true when auto-compaction is enabled and `context_tokens >= context_window - reserve_tokens`.
pub fn should_auto_compact(
    context_tokens: usize,
    context_window: usize,
    settings: &CompactionSettings,
) -> bool {
    settings.enabled
        && context_window > 0
        && context_tokens >= context_window.saturating_sub(settings.reserve_tokens)
}

/// Estimates total token usage across a slice of conversation messages.
pub fn estimate_context_tokens(messages: &[Message]) -> usize {
    messages.iter().map(estimate_message_tokens).sum()
}

/// Estimates live context usage by anchoring on the most recent non-error,
/// non-aborted assistant message's provider-reported input tokens
/// (`input + cache_read + cache_write`) plus estimated tokens for that
/// assistant message and all subsequent messages. Falls back to
/// `estimate_context_tokens(messages) + overhead_tokens` when no assistant
/// usage has been reported yet.
pub fn effective_context_tokens(messages: &[Message], overhead_tokens: usize) -> usize {
    for (idx, msg) in messages.iter().enumerate().rev() {
        if let Message::Assistant(a) = msg {
            if a.stop_reason.is_terminal_failure() {
                continue;
            }
            let prompt_used = a
                .usage
                .input
                .saturating_add(a.usage.cache_read)
                .saturating_add(a.usage.cache_write);
            if prompt_used > 0 {
                return usize::try_from(prompt_used)
                    .unwrap_or(usize::MAX)
                    .saturating_add(estimate_message_tokens(&messages[idx]))
                    .saturating_add(estimate_context_tokens(&messages[idx + 1..]));
            }
        }
    }
    estimate_context_tokens(messages).saturating_add(overhead_tokens)
}

/// Returns `effective_context_tokens` when no `Compaction` or `ContextEdit` boundary
/// has reshaped the active branch since the last non-error assistant reply; otherwise
/// ignores pre-boundary provider usage (which counted pre-compaction / pre-edit tokens)
/// unless a newer post-boundary assistant reply with usage exists in `active_entries`.
pub fn effective_context_tokens_for_entries(
    active_entries: &[&SessionEntry],
    context_messages: &[Message],
    overhead_tokens: usize,
) -> usize {
    let last_boundary = active_entries.iter().rposition(|e| {
        matches!(
            e.kind,
            SessionEntryKind::Compaction { .. } | SessionEntryKind::ContextEdit { .. }
        )
    });
    let Some(boundary_idx) = last_boundary else {
        return effective_context_tokens(context_messages, overhead_tokens);
    };

    for entry in active_entries[boundary_idx + 1..].iter().rev() {
        if let SessionEntryKind::Message {
            message: Message::Assistant(a),
        } = &entry.kind
        {
            if a.stop_reason.is_terminal_failure() {
                continue;
            }
            let prompt_used = a
                .usage
                .input
                .saturating_add(a.usage.cache_read)
                .saturating_add(a.usage.cache_write);
            if prompt_used > 0 {
                if let Some(msg_idx) = context_messages.iter().rposition(|m| {
                    matches!(
                        m,
                        Message::Assistant(ca)
                            if ca.timestamp == a.timestamp
                                && ca.usage == a.usage
                                && ca.model == a.model
                    )
                }) {
                    return usize::try_from(prompt_used)
                        .unwrap_or(usize::MAX)
                        .saturating_add(estimate_message_tokens(&context_messages[msg_idx]))
                        .saturating_add(estimate_context_tokens(&context_messages[msg_idx + 1..]));
                }
            }
        }
    }

    estimate_context_tokens(context_messages).saturating_add(overhead_tokens)
}

/// Explicit context-budget inputs for proactive compaction so compaction logic
/// does not depend on `AgentSession` or model-routing internals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    pub context_window: u64,
    pub overhead_tokens: usize,
    pub auto_compact_enabled: bool,
}

pub(crate) fn proactive_compaction_settings_for_tokens(
    current_tokens: usize,
    budget: ContextBudget,
) -> Option<CompactionSettings> {
    if !budget.auto_compact_enabled {
        return None;
    }
    let comp_settings = CompactionSettings::for_context_window(budget.context_window, true);
    should_auto_compact(
        current_tokens,
        usize::try_from(budget.context_window).unwrap_or(usize::MAX),
        &comp_settings,
    )
    .then_some(comp_settings)
}

/// Entry-aware proactive compaction threshold check that ignores pre-boundary usage
/// after `Compaction` or `ContextEdit`.
pub fn proactive_compaction_settings_for_entries(
    active_entries: &[&SessionEntry],
    context_messages: &[Message],
    budget: ContextBudget,
) -> Option<CompactionSettings> {
    if !budget.auto_compact_enabled {
        return None;
    }
    let current_tokens =
        effective_context_tokens_for_entries(active_entries, context_messages, budget.overhead_tokens);
    proactive_compaction_settings_for_tokens(current_tokens, budget)
}

/// Pure proactive compaction check using an explicit `ContextBudget`.
pub fn prepare_proactive_compaction_for_budget(
    active_entries: &[&SessionEntry],
    context_messages: &[Message],
    budget: ContextBudget,
) -> Option<CompactionPreparation> {
    let comp_settings =
        proactive_compaction_settings_for_entries(active_entries, context_messages, budget)?;
    prepare_compaction_refs(active_entries, comp_settings.keep_recent_tokens)
}

/// Pure context-overflow check for the latest assistant message against an explicit `context_window`.
pub fn is_overflow_messages(
    messages: &[Message],
    context_window: u64,
    auto_compact_enabled: bool,
) -> bool {
    if !auto_compact_enabled {
        return false;
    }
    messages
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::Assistant(ast) => Some(ast),
            _ => None,
        })
        .is_some_and(|ast| mehh_ai::is_context_overflow(ast, context_window))
}

/// System prompt used for the summarization LLM call.
pub const SUMMARIZATION_SYSTEM_PROMPT: &str = r#"You are a context summarization assistant. Your task is to read a conversation between a user and an AI assistant, then produce a structured summary following the exact format specified.

Do NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary."#;

/// Prompt used when generating a fresh summary.
pub const SUMMARIZATION_PROMPT: &str = r#"The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work.

Use this EXACT format:

## Goal
[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned by user]
- [Or "(none)" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Current work]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Any data, examples, or references needed to continue]
- [Or "(none)" if not applicable]

Keep each section concise. Preserve exact file paths, function names, and error messages."#;

/// Prompt used when updating an existing checkpoint summary.
pub const UPDATE_SUMMARIZATION_PROMPT: &str = r#"The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.

Update the existing structured summary with new information. RULES:
- PRESERVE all existing information from the previous summary
- ADD new progress, decisions, and context from the new messages
- UPDATE the Progress section: move items from "In Progress" to "Done" when completed
- UPDATE "Next Steps" based on what was accomplished
- PRESERVE exact file paths, function names, and error messages
- If something is no longer relevant, you may remove it

Use this EXACT format:

## Goal
[Preserve existing goals, add new ones if the task expanded]

## Constraints & Preferences
- [Preserve existing, add new ones discovered]

## Progress
### Done
- [x] [Include previously done items AND newly completed items]

### In Progress
- [ ] [Current work - update based on progress]

### Blocked
- [Current blockers - remove if resolved]

## Key Decisions
- **[Decision]**: [Brief rationale] (preserve all previous, add new)

## Next Steps
1. [Update based on current state]

## Critical Context
- [Preserve important context, add new if needed]

Keep each section concise. Preserve exact file paths, function names, and error messages."#;

/// Guided fresh-summary prompt with Task 18 state headings (`## Rejected Hypotheses`, `## Verification Status`).
pub const SUMMARIZATION_PROMPT_GUIDED: &str = r#"The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work.

Use this EXACT format:

## Goal
[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned by user]
- [Or "(none)" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Current work]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Any data, examples, or references needed to continue]
- [Or "(none)" if not applicable]

## Rejected Hypotheses
- [Approaches tried repeatedly and rejected, without raw commands or secrets; or "Unknown"]

## Verification Status
- [Distinguish Level 1 toolchain checks vs direct test runs vs unverified edits; use "Unknown" when unverified]

Keep each section concise. Preserve exact file paths, function names, and error messages."#;

/// Guided update-summary prompt with Task 18 state headings.
pub const UPDATE_SUMMARIZATION_PROMPT_GUIDED: &str = r#"The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.

Update the existing structured summary with new information. RULES:
- PRESERVE all existing information from the previous summary
- ADD new progress, decisions, and context from the new messages
- UPDATE the Progress section: move items from "In Progress" to "Done" when completed
- UPDATE "Next Steps" based on what was accomplished
- PRESERVE exact file paths, function names, and error messages
- If something is no longer relevant, you may remove it

Use this EXACT format:

## Goal
[Preserve existing goals, add new ones if the task expanded]

## Constraints & Preferences
- [Preserve existing, add new ones discovered]

## Progress
### Done
- [x] [Include previously done items AND newly completed items]

### In Progress
- [ ] [Current work - update based on progress]

### Blocked
- [Current blockers - remove if resolved]

## Key Decisions
- **[Decision]**: [Brief rationale] (preserve all previous, add new)

## Next Steps
1. [Update based on current state]

## Critical Context
- [Preserve important context, add new if needed]

## Rejected Hypotheses
- [Carry forward and deduplicate rejected hypotheses; or "Unknown"]

## Verification Status
- [Update Level 1 toolchain checks vs direct test runs; use "Unknown" when unverified]

Keep each section concise. Preserve exact file paths, function names, and error messages."#;

pub(crate) fn summarization_prompt_template(
    is_update: bool,
    include_handoff_headings: bool,
) -> &'static str {
    match (is_update, include_handoff_headings) {
        (false, false) => SUMMARIZATION_PROMPT,
        (true, false) => UPDATE_SUMMARIZATION_PROMPT,
        (false, true) => SUMMARIZATION_PROMPT_GUIDED,
        (true, true) => UPDATE_SUMMARIZATION_PROMPT_GUIDED,
    }
}

fn split_compaction_file_trailer(summary: &str) -> (&str, &str) {
    let mut earliest: Option<usize> = None;
    for needle in [
        "\n\n<read-files>\n",
        "\n\n<modified-files>\n",
        "<read-files>\n",
        "<modified-files>\n",
    ] {
        if let Some(pos) = summary.find(needle) {
            earliest = Some(earliest.map_or(pos, |e| e.min(pos)));
        }
    }
    match earliest {
        Some(pos) => (&summary[..pos], &summary[pos..]),
        None => (summary, ""),
    }
}

fn strip_and_collect_handoff_heading(body: &str, heading: &str) -> (String, Vec<String>) {
    let mut kept_lines: Vec<&str> = Vec::new();
    let mut collected: Vec<String> = Vec::new();
    let mut skipping = false;
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed == heading {
            skipping = true;
            continue;
        }
        if skipping {
            if trimmed.starts_with("## ") || trimmed.starts_with("<read-files>") || trimmed.starts_with("<modified-files>") {
                skipping = false;
                kept_lines.push(line);
            } else if !trimmed.is_empty() {
                collected.push(trimmed.to_string());
            }
            continue;
        }
        kept_lines.push(line);
    }
    (kept_lines.join("\n").trim_end().to_string(), collected)
}

fn split_authoritative_handoff_sections(handoff_sections: &str) -> (Vec<String>, Option<String>) {
    let mut rej_items = Vec::new();
    let mut verify_block = String::new();
    let mut cur = "";
    for line in handoff_sections.lines() {
        let trimmed = line.trim();
        if trimmed == "## Rejected Hypotheses" {
            cur = "rej";
            continue;
        }
        if trimmed == "## Verification Status" {
            cur = "ver";
            verify_block.push_str("## Verification Status");
            continue;
        }
        if cur == "rej" {
            if !trimmed.is_empty() {
                rej_items.push(trimmed.to_string());
            }
        } else if cur == "ver" {
            if !verify_block.is_empty() {
                verify_block.push('\n');
            }
            verify_block.push_str(line);
        }
    }
    let verify_opt = (!verify_block.trim().is_empty()).then(|| verify_block.trim_end().to_string());
    (rej_items, verify_opt)
}

fn clean_hypothesis_bullet(raw: &str) -> Option<String> {
    let inner = raw
        .trim()
        .trim_start_matches('-')
        .trim_start_matches('*')
        .trim();
    if matches!(
        inner.to_ascii_lowercase().as_str(),
        "" | "unknown" | "(none)" | "none" | "none recorded" | "n/a"
    ) {
        return None;
    }
    let single_line: String = inner.split_whitespace().collect::<Vec<_>>().join(" ");
    let redacted = mehh_sandbox::redact_secrets(&single_line).0;
    let trimmed = redacted.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut end = trimmed.len().min(320);
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let clipped = trimmed[..end].trim();
    (!clipped.is_empty()).then(|| clipped.to_string())
}

fn ensure_summary_handoff_sections(
    summary: String,
    handoff_sections: Option<&str>,
) -> String {
    let Some(sections) = handoff_sections.map(str::trim).filter(|s| !s.is_empty()) else {
        return summary;
    };
    let (body_raw, trailer) = split_compaction_file_trailer(&summary);
    let (body_no_rej, llm_rej) =
        strip_and_collect_handoff_heading(body_raw, "## Rejected Hypotheses");
    let (body_clean, _llm_ver) =
        strip_and_collect_handoff_heading(&body_no_rej, "## Verification Status");

    let (auth_rej, auth_ver) = split_authoritative_handoff_sections(sections);
    let mut merged_rej: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in auth_rej.into_iter().chain(llm_rej) {
        let Some(clean) = clean_hypothesis_bullet(&raw) else {
            continue;
        };
        if seen.insert(clean.clone()) {
            merged_rej.push(clean);
        }
    }
    if merged_rej.is_empty() {
        merged_rej.push("Unknown".to_string());
    }
    const MAX_SECTION_BYTES: usize = 4096;
    let mut rej_section = "## Rejected Hypotheses".to_string();
    for item in merged_rej {
        let line = format!("\n- {item}");
        if rej_section.len().saturating_add(line.len()) <= MAX_SECTION_BYTES {
            rej_section.push_str(&line);
        } else {
            break;
        }
    }

    let mut out = body_clean;
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(&rej_section);
    if let Some(ver_sec) = auth_ver {
        out.push_str("\n\n");
        out.push_str(&ver_sec);
    }
    if !trailer.is_empty() {
        if trailer.starts_with("\n\n") {
            out.push_str(trailer);
        } else {
            out.push_str("\n\n");
            out.push_str(trailer.trim_start_matches('\n'));
        }
    }
    out
}

struct ByteCountWriter(usize);

impl std::io::Write for ByteCountWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_serialized_len<T: serde::Serialize + ?Sized>(value: &T) -> usize {
    let mut counter = ByteCountWriter(0);
    if serde_json::to_writer(&mut counter, value).is_ok() {
        counter.0
    } else {
        0
    }
}

pub(crate) fn estimate_chars_tokens(chars: usize) -> usize {
    chars.div_ceil(4)
}

pub(crate) fn estimate_user_content_tokens(content: &mehh_ai::UserContent) -> usize {
    let chars = match content {
        UserContent::Text(t) => t.chars().count(),
        UserContent::Blocks(blocks) => blocks.iter().fold(0usize, |sum, b| {
            sum + match b {
                mehh_ai::UserContentBlock::Text(t) => t.text.chars().count(),
                mehh_ai::UserContentBlock::Image(_) => 4800,
            }
        }),
    };
    estimate_chars_tokens(chars)
}

pub(crate) fn estimate_tool_result_content_tokens(
    content: &[mehh_ai::ToolResultContentBlock],
) -> usize {
    let chars = content.iter().fold(0usize, |sum, b| {
        sum + match b {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.chars().count(),
            mehh_ai::ToolResultContentBlock::Image(_) => 4800,
        }
    });
    // `details` are session metadata only; they are never serialized to the LLM.
    estimate_chars_tokens(chars)
}

pub(crate) fn estimate_assistant_tokens_filtered(
    a: &mehh_ai::AssistantMessage,
    mut keep_tool_call: impl FnMut(&str) -> bool,
) -> (usize, bool) {
    let mut sum = 0usize;
    let mut kept_blocks = 0usize;
    for b in &a.content {
        match b {
            AssistantContentBlock::Text(t) => {
                sum += t.text.chars().count();
                kept_blocks += 1;
            }
            AssistantContentBlock::Thinking(th) => {
                sum += th.thinking.chars().count();
                kept_blocks += 1;
            }
            AssistantContentBlock::ToolCall(tc) => {
                if keep_tool_call(&tc.id) {
                    sum += tc.name.len() + json_serialized_len(&tc.arguments);
                    kept_blocks += 1;
                }
            }
        }
    }
    (estimate_chars_tokens(sum), kept_blocks > 0)
}

/// Estimated token count for a message using the `chars.div_ceil(4)` heuristic.
pub fn estimate_message_tokens(msg: &Message) -> usize {
    match msg {
        Message::System(s) => estimate_chars_tokens(s.content.chars().count()),
        Message::User(u) => estimate_user_content_tokens(&u.content),
        Message::Assistant(a) => estimate_assistant_tokens_filtered(a, |_| true).0,
        Message::ToolResult(tr) => estimate_tool_result_content_tokens(&tr.content),
    }
}

/// Token estimate for tool schemas, which occupy context alongside the conversation.
pub fn estimate_tool_definitions_tokens(tools: &[Arc<dyn AgentTool>]) -> usize {
    tools
        .iter()
        .map(|t| json_serialized_len(&tool_to_definition(t.as_ref())))
        .sum::<usize>()
        .div_ceil(4)
}

/// Prepared compaction payload containing the cut point, messages to summarize,
/// token estimates, and touched file lists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionPreparation {
    pub first_kept_entry_id: String,
    pub messages_to_summarize: Vec<Message>,
    pub tokens_before: u64,
    pub previous_summary: Option<String>,
    pub read_files: Vec<String>,
    pub modified_files: Vec<String>,
}

/// Identifies whether a message is an eligible cut point boundary (User or Assistant, never ToolResult).
fn is_cut_point_message(msg: &Message) -> bool {
    matches!(msg, Message::User(_) | Message::Assistant(_))
}

struct BoundedStringUtf8Writer<'a> {
    out: &'a mut String,
    remaining_chars: usize,
    truncated_chars: usize,
}

impl std::io::Write for BoundedStringUtf8Writer<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let s = std::str::from_utf8(buf)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if self.remaining_chars == 0 {
            self.truncated_chars += s.chars().count();
            return Ok(buf.len());
        }
        let mut iter = s.char_indices();
        if let Some((byte_end, _)) = iter.nth(self.remaining_chars) {
            self.out.push_str(&s[..byte_end]);
            self.remaining_chars = 0;
            self.truncated_chars += 1 + iter.count();
        } else {
            self.out.push_str(s);
            self.remaining_chars -= s.chars().count();
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Formats a conversation into a serialized text transcript for summarization.
pub fn serialize_conversation(messages: &[Message]) -> String {
    let mut out = String::new();
    let push_sep = |out: &mut String| {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
    };

    for msg in messages {
        match msg {
            Message::User(u) => {
                let text = crate::todo::strip_working_checklist_display(&u.content.text());
                if !text.is_empty() {
                    push_sep(&mut out);
                    out.push_str("[User]: ");
                    out.push_str(&text);
                }
            }
            Message::Assistant(a) => {
                let text = a.text_content();
                if !text.is_empty() {
                    push_sep(&mut out);
                    out.push_str("[Assistant]: ");
                    out.push_str(&text);
                }

                let mut tc_idx = 0usize;
                for b in &a.content {
                    if let AssistantContentBlock::ToolCall(tc) = b {
                        if tc_idx == 0 {
                            push_sep(&mut out);
                            out.push_str("[Assistant tool calls]: ");
                        } else {
                            out.push_str("; ");
                        }
                        tc_idx += 1;
                        out.push_str(&tc.name);
                        out.push('(');
                        let mut remaining_total_chars = TOOL_CALL_TOTAL_ARGS_MAX_CHARS;
                        for (arg_idx, (k, v)) in tc.arguments.iter().enumerate() {
                            if remaining_total_chars == 0 {
                                if arg_idx > 0 {
                                    out.push_str(", ");
                                }
                                let skipped = tc.arguments.len() - arg_idx;
                                let noun = if skipped == 1 { "arg" } else { "args" };
                                use std::fmt::Write;
                                let _ = write!(out, "... [{skipped} more {noun} truncated]");
                                break;
                            }
                            if arg_idx > 0 {
                                out.push_str(", ");
                            }
                            out.push_str(k);
                            out.push('=');
                            let arg_budget = TOOL_CALL_ARG_MAX_CHARS.min(remaining_total_chars);
                            let mut writer = BoundedStringUtf8Writer {
                                out: &mut out,
                                remaining_chars: arg_budget,
                                truncated_chars: 0,
                            };
                            let _ = serde_json::to_writer(&mut writer, v);
                            let consumed = arg_budget.saturating_sub(writer.remaining_chars);
                            remaining_total_chars = remaining_total_chars.saturating_sub(consumed);
                            let truncated = writer.truncated_chars;
                            if truncated > 0 {
                                use std::fmt::Write;
                                let _ = write!(out, "... [{truncated} chars truncated]");
                            }
                        }
                        out.push(')');
                    }
                }
            }
            Message::ToolResult(tr) => {
                use std::fmt::Write;
                let mut written_chars = 0usize;
                let mut remaining = 0usize;
                let mut header_written = false;

                for b in &tr.content {
                    let mehh_ai::ToolResultContentBlock::Text(t) = b else {
                        continue;
                    };
                    let cleaned = crate::todo::strip_working_checklist_display(&t.text);
                    if cleaned.is_empty() {
                        continue;
                    }
                    if !header_written {
                        push_sep(&mut out);
                        let tool_name = tr.tool_name.trim();
                        match (tool_name.is_empty(), tr.is_error) {
                            (false, true) => {
                                let _ = write!(out, "[Tool result ({tool_name}, ERROR)]: ");
                            }
                            (false, false) => {
                                let _ = write!(out, "[Tool result ({tool_name})]: ");
                            }
                            (true, true) => out.push_str("[Tool result (ERROR)]: "),
                            (true, false) => out.push_str("[Tool result]: "),
                        }
                        header_written = true;
                    } else if written_chars < TOOL_RESULT_MAX_CHARS {
                        out.push('\n');
                        written_chars += 1;
                    } else {
                        remaining += 1;
                    }

                    if written_chars >= TOOL_RESULT_MAX_CHARS {
                        remaining += cleaned.chars().count();
                        continue;
                    }
                    let budget = TOOL_RESULT_MAX_CHARS - written_chars;
                    let mut char_iter = cleaned.char_indices();
                    if let Some((byte_end, _)) = char_iter.nth(budget) {
                        out.push_str(&cleaned[..byte_end]);
                        written_chars = TOOL_RESULT_MAX_CHARS;
                        remaining += 1 + char_iter.count();
                    } else {
                        out.push_str(&cleaned);
                        written_chars += cleaned.chars().count();
                    }
                }
                if header_written && remaining > 0 {
                    let _ = write!(out, "\n\n[... {remaining} more characters truncated]");
                }
            }
            Message::System(_) => {}
        }
    }

    out
}

fn entry_stats_with_edits(
    entry: &SessionEntry,
    edits: &HashMap<&str, &Option<ContextEditReplacement>>,
) -> (usize, bool, bool, bool) {
    if let Some(edit) = edits.get(entry.id.as_str()) {
        if edit.is_none() {
            return (0, false, false, false);
        }
        if edit.is_some() {
            let mut ignored_removed = HashSet::new();
            if let Some(msg) =
                crate::session::project_entry_with_edits(entry, edits, &mut ignored_removed)
            {
                return (
                    estimate_message_tokens(&msg),
                    is_cut_point_message(&msg),
                    matches!(msg, Message::User(_)),
                    matches!(msg, Message::Assistant(_)),
                );
            }
            return (0, false, false, false);
        }
    }
    match &entry.kind {
        SessionEntryKind::Message { message } => (
            estimate_message_tokens(message),
            is_cut_point_message(message),
            matches!(message, Message::User(_)),
            matches!(message, Message::Assistant(_)),
        ),
        SessionEntryKind::CustomMessage { content, .. } => {
            let chars = match content {
                UserContent::Text(t) => t.chars().count(),
                UserContent::Blocks(blocks) => blocks
                    .iter()
                    .map(|b| match b {
                        mehh_ai::UserContentBlock::Text(t) => t.text.chars().count(),
                        mehh_ai::UserContentBlock::Image(_) => 4800,
                    })
                    .sum(),
            };
            (chars.div_ceil(4), true, true, false)
        }
        SessionEntryKind::BranchSummary { summary, .. } => {
            const PREFIX_CHARS: usize = "The following is a summary of a branch that this conversation came back from:\n\n<summary>\n".len();
            const SUFFIX_CHARS: usize = "\n</summary>".len();
            let tokens = (PREFIX_CHARS + summary.chars().count() + SUFFIX_CHARS).div_ceil(4);
            (tokens, true, true, false)
        }
        _ => (0, false, false, false),
    }
}

/// Evaluates active session entries and prepares a compaction cut point if history exceeds the budget.
pub fn prepare_compaction(
    entries: &[SessionEntry],
    keep_recent_tokens: usize,
) -> Option<CompactionPreparation> {
    prepare_compaction_with(entries, keep_recent_tokens)
}

/// Borrow-based variant of `prepare_compaction` avoiding cloning `Vec<SessionEntry>` from `active_path_entries()`.
pub fn prepare_compaction_refs(
    entries: &[&SessionEntry],
    keep_recent_tokens: usize,
) -> Option<CompactionPreparation> {
    prepare_compaction_with(entries, keep_recent_tokens)
}

fn prepare_compaction_with<E: std::borrow::Borrow<SessionEntry>>(
    entries: &[E],
    keep_recent_tokens: usize,
) -> Option<CompactionPreparation> {
    if entries.is_empty() {
        return None;
    }

    // Locate latest compaction boundary
    let (boundary_start, previous_summary) = match crate::session::find_compaction_window(entries) {
        Some((_, summary, first_kept_pos)) => (first_kept_pos, Some(summary.to_string())),
        None => (0, None),
    };

    if boundary_start >= entries.len() {
        return None;
    }

    // Collect context edits across the active branch so hidden/replaced entries
    // are accurately reflected in token estimates, cut points, and summaries.
    let edits = crate::session::collect_context_edits(entries);

    // Precompute per-entry token counts and message roles in one borrow pass without cloning Messages.
    let tail_len = entries.len() - boundary_start;
    let mut stats: Vec<(usize, bool, bool, bool)> = Vec::with_capacity(tail_len);
    let mut cut_point_candidates = Vec::new();
    let mut tokens_before: usize = previous_summary
        .as_ref()
        .map_or(0, |prev| prev.chars().count().div_ceil(4));

    for (rel_idx, entry) in entries[boundary_start..].iter().enumerate() {
        let st = entry_stats_with_edits(entry.borrow(), &edits);
        tokens_before += st.0;
        if st.1 {
            cut_point_candidates.push(boundary_start + rel_idx);
        }
        stats.push(st);
    }

    if cut_point_candidates.is_empty() {
        return None;
    }

    let first_cut_candidate = cut_point_candidates[0];

    // Walk backwards from the tail, accumulating tokens until >= keep_recent_tokens
    let mut accumulated_tokens = 0;
    let mut cut_index = first_cut_candidate;
    let mut budget_exceeded = false;

    for i in (boundary_start..entries.len()).rev() {
        accumulated_tokens += stats[i - boundary_start].0;
        if accumulated_tokens >= keep_recent_tokens {
            budget_exceeded = true;
            // Snap to the closest candidate at or after index i
            cut_index = cut_point_candidates
                .iter()
                .copied()
                .find(|&c| c >= i)
                .unwrap_or(*cut_point_candidates.last()?);
            break;
        }
    }

    if !budget_exceeded {
        // Explicit `/compact` under token budget: compact earlier messages while
        // keeping the most recent candidate when at least 2 candidates exist.
        if cut_point_candidates.len() <= 1 {
            return None;
        }
        cut_index = *cut_point_candidates.last()?;
    }

    // Check if the cut splits a turn (cut point is Assistant message).
    // Prefer aligning kept history on a User message so post-compaction context
    // starts cleanly; for single-turn tool-loop overflows with no other User turn,
    // keep from the assistant cut point rather than failing compaction.
    let is_assistant_cut = stats[cut_index - boundary_start].3;

    let mut first_kept_index = if is_assistant_cut {
        let mut turn_start = None;
        for i in (boundary_start..=cut_index).rev() {
            if stats[i - boundary_start].2 {
                turn_start = Some(i);
                break;
            }
        }
        let rewound_turn_start = turn_start.filter(|&ts| {
            if ts <= first_cut_candidate {
                return false;
            }
            let rewind_extra_tokens: usize = stats[(ts - boundary_start)..(cut_index - boundary_start)]
                .iter()
                .map(|st| st.0)
                .sum();
            rewind_extra_tokens <= keep_recent_tokens
        });
        if let Some(ts) = rewound_turn_start {
            ts
        } else {
            stats[(cut_index + 1 - boundary_start)..]
                .iter()
                .position(|st| st.2)
                .map(|rel| cut_index + 1 + rel)
                .unwrap_or(cut_index)
        }
    } else {
        cut_index
    };

    if first_kept_index <= first_cut_candidate {
        first_kept_index = cut_point_candidates
            .iter()
            .copied()
            .find(|&c| c > first_cut_candidate)?;
    }

    let mut messages_to_summarize = Vec::new();
    let mut ignored_removed = HashSet::new();
    for entry in &entries[boundary_start..first_kept_index] {
        if let Some(m) = crate::session::project_entry_with_edits(
            entry.borrow(),
            &edits,
            &mut ignored_removed,
        ) {
            messages_to_summarize.push(m);
        }
    }

    crate::session::clean_orphaned_tool_pairs(&mut messages_to_summarize, &ignored_removed);

    if messages_to_summarize.is_empty() {
        return None;
    }

    let first_kept_entry = entries[first_kept_index].borrow();

    let (read_files, modified_files) = collect_read_and_modified_files(&messages_to_summarize);

    Some(CompactionPreparation {
        first_kept_entry_id: first_kept_entry.id.clone(),
        messages_to_summarize,
        tokens_before: tokens_before as u64,
        previous_summary,
        read_files,
        modified_files,
    })
}

/// Estimates input tokens required to summarize `prep` (`messages_to_summarize` + `previous_summary`).
pub(crate) fn estimated_compaction_input_tokens(prep: &CompactionPreparation) -> usize {
    estimate_context_tokens(&prep.messages_to_summarize).saturating_add(
        prep.previous_summary
            .as_deref()
            .map_or(0, |s| estimate_chars_tokens(s.chars().count())),
    )
}

/// Extracts touched file paths (preserving `from` before `path` on moves) from a
/// successful `ToolResultMessage` (`apply_patch` or `undo_edit`).
pub(crate) fn extract_files_from_tool_result_details(
    tr: &mehh_ai::ToolResultMessage,
) -> Vec<String> {
    if tr.is_error {
        return Vec::new();
    }
    let Some(details) = tr.details.as_ref() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let push_norm = |out: &mut Vec<String>, raw: &str| {
        let norm = normalized_file_tracking_key(raw.trim());
        if !norm.is_empty() {
            out.push(norm);
        }
    };
    if let Some(files) = details.get("files").and_then(|v| v.as_array()) {
        for item in files {
            match item {
                serde_json::Value::String(s) => push_norm(&mut out, s),
                serde_json::Value::Object(map) => {
                    if let Some(from) = map.get("from").and_then(|v| v.as_str()) {
                        push_norm(&mut out, from);
                    }
                    if let Some(path) = map.get("path").and_then(|v| v.as_str()) {
                        push_norm(&mut out, path);
                    }
                }
                _ => {}
            }
        }
        return out;
    }
    if let Some(path) = details.get("path").and_then(|v| v.as_str()) {
        push_norm(&mut out, path);
    }
    out
}

/// Normalizes separators and redundant `./` prefixes for deduplication and read/write
/// exclusion across tool-call arguments and `ToolResult` details without folding case.
pub(crate) fn normalized_file_tracking_key(path: &str) -> String {
    let slash = path.replace('\\', "/");
    let unc_prefix = if slash.starts_with("//") { "//" } else { "" };
    let body = slash.strip_prefix("//").unwrap_or(&slash);
    let mut collapsed = String::with_capacity(slash.len());
    collapsed.push_str(unc_prefix);
    let mut prev_slash = false;
    for ch in body.chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
            }
            prev_slash = true;
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }
    let mut rel = collapsed.as_str();
    while let Some(rest) = rel.strip_prefix("./") {
        rel = rest;
    }
    rel.to_string()
}

/// Collects sorted `(read_files, modified_files)` across messages, only including tool calls
/// whose paired `ToolResult` succeeded (`is_error == false`) and reading multi-file
/// `apply_patch` / `undo_edit` paths from successful `ToolResult` details.
pub(crate) fn collect_read_and_modified_files<'a>(
    messages: impl IntoIterator<Item = &'a Message>,
) -> (Vec<String>, Vec<String>) {
    let msgs: Vec<&'a Message> = messages.into_iter().collect();
    let mut succeeded_ids: HashSet<&str> = HashSet::new();
    for msg in &msgs {
        if let Message::ToolResult(tr) = msg {
            if !tr.is_error {
                succeeded_ids.insert(tr.tool_call_id.as_str());
            }
        }
    }

    let mut read_files_map: BTreeMap<String, String> = BTreeMap::new();
    let mut modified_files_map: BTreeMap<String, String> = BTreeMap::new();
    let insert_path = |map: &mut BTreeMap<String, String>, path: &str| {
        if path.is_empty() {
            return;
        }
        let key = normalized_file_tracking_key(path);
        if !key.is_empty() {
            map.entry(key).or_insert_with(|| path.to_string());
        }
    };

    for msg in msgs {
        match msg {
            Message::Assistant(ast) => {
                for b in &ast.content {
                    if let AssistantContentBlock::ToolCall(call) = b {
                        if !succeeded_ids.contains(call.id.as_str()) {
                            continue;
                        }
                        if let Some(path_val) = call.arguments.get("path").and_then(|v| v.as_str()) {
                            match call.name.as_str() {
                                "read" => insert_path(&mut read_files_map, path_val),
                                "write" | "edit" | "undo_edit" => {
                                    insert_path(&mut modified_files_map, path_val);
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            Message::ToolResult(tr)
                if !tr.is_error && matches!(tr.tool_name.as_str(), "apply_patch" | "undo_edit") =>
            {
                for path in extract_files_from_tool_result_details(tr) {
                    insert_path(&mut modified_files_map, &path);
                }
            }
            _ => {}
        }
    }

    let read_files: Vec<String> = read_files_map
        .into_iter()
        .filter(|(k, _)| !modified_files_map.contains_key(k))
        .map(|(_, v)| v)
        .collect();
    let modified_files: Vec<String> = modified_files_map.into_values().collect();
    (read_files, modified_files)
}

/// Shared request parameters for LLM-based compaction and branch summarization.
pub(crate) struct SummarizationRequest<'a> {
    pub serialized_conv: String,
    pub previous_summary: Option<&'a str>,
    pub prompt_template: &'a str,
    pub wrap_conversation_tag: bool,
    pub custom_instructions: Option<&'a str>,
    pub custom_instructions_prefix: &'a str,
    pub verified_task_state: Option<&'a str>,
    pub read_files: &'a [String],
    pub modified_files: &'a [String],
    pub summary_preamble: Option<&'a str>,
    pub empty_summary_error: &'static str,
    pub error_prefix: &'static str,
    pub max_tokens: Option<u64>,
}

/// Executes a bounded, reasoning-disabled, cacheless summarization request against `provider`
/// and formats the response with optional preamble and `<read-files>` / `<modified-files>` blocks.
pub(crate) async fn run_summarization_request(
    req: SummarizationRequest<'_>,
    model: &Model,
    provider: &dyn LlmProvider,
    api_key: Option<&str>,
    cancel: CancellationToken,
) -> Result<String> {
    // A reactive overflow compaction starts from a context that is already too
    // large. Clamp the summarization payload (including previous summary and
    // custom instructions) so the summary request itself cannot overflow.
    const PREV_TRUNC_MARKER: &str = "\n[... previous summary truncated]";
    const INSTR_TRUNC_MARKER: &str = "\n[... custom instructions truncated]";
    const CONV_TRUNC_MARKER: &str = "[... older history truncated for summarization]\n\n";

    fn truncate_head_with_budgets(
        s: &str,
        max_chars: usize,
        max_bytes: usize,
        marker: &str,
    ) -> String {
        if s.chars().count() <= max_chars && s.len() <= max_bytes {
            return s.to_string();
        }
        let marker_chars = marker.chars().count();
        let marker_bytes = marker.len();
        if max_chars <= marker_chars || max_bytes <= marker_bytes {
            return String::new();
        }
        let keep_chars = max_chars - marker_chars;
        let keep_bytes = max_bytes - marker_bytes;
        let mut end = 0usize;
        for (count, (idx, ch)) in s.char_indices().enumerate() {
            let next_end = idx + ch.len_utf8();
            if count >= keep_chars || next_end > keep_bytes {
                break;
            }
            end = next_end;
        }
        format!("{}{marker}", &s[..end])
    }

    let context_window = if model.context_window > 0 {
        usize::try_from(model.context_window).unwrap_or(usize::MAX)
    } else {
        128_000
    };
    let default_output = if model.max_tokens > 0 {
        4096u64.min(model.max_tokens)
    } else {
        1024
    };
    let raw_requested_output = req.max_tokens.filter(|&n| n > 0).unwrap_or(default_output);
    let requested_output = if model.max_tokens > 0 {
        raw_requested_output.min(model.max_tokens)
    } else {
        raw_requested_output
    };
    // Keep room for input on small summary models instead of letting output
    // reservation consume the entire context window.
    let reserved_output_u64 = requested_output.min((context_window / 2).max(1) as u64);
    let reserved_output = reserved_output_u64 as usize;
    let input_budget_tokens = context_window.saturating_sub(reserved_output);
    // Reserve a small chat-template/framing margin and cap both chars and UTF-8 bytes
    // at 3 per token conservatively so CJK/emoji payloads cannot overflow small windows.
    let framing_margin_tokens = (input_budget_tokens / 10).min(64);
    let effective_input_tokens = input_budget_tokens.saturating_sub(framing_margin_tokens);
    let total_budget_chars = effective_input_tokens.saturating_mul(3);
    let total_budget_bytes = effective_input_tokens.saturating_mul(3);

    let conv_wrapper = if req.wrap_conversation_tag {
        "<conversation>\n\n</conversation>"
    } else {
        ""
    };
    let base_overhead_chars = SUMMARIZATION_SYSTEM_PROMPT.chars().count()
        + req.prompt_template.chars().count()
        + 2 // "\n\n" separator before prompt_template
        + conv_wrapper.chars().count();
    let base_overhead_bytes = SUMMARIZATION_SYSTEM_PROMPT.len()
        + req.prompt_template.len()
        + 2
        + conv_wrapper.len();
    if base_overhead_chars > total_budget_chars || base_overhead_bytes > total_budget_bytes {
        return Err(anyhow!(
            "{} summarization prompt exceeds model context budget ({base_overhead_chars} > {total_budget_chars} chars, {base_overhead_bytes} > {total_budget_bytes} bytes after reserving {reserved_output} output tokens for window {context_window})",
            req.error_prefix
        ));
    }
    let available_chars = total_budget_chars - base_overhead_chars;
    let available_bytes = total_budget_bytes - base_overhead_bytes;

    let prev_tag = "<previous-summary>\n\n</previous-summary>\n\n";
    let prev_tag_chars = prev_tag.chars().count();
    let prev_tag_bytes = prev_tag.len();
    let prev_summary_capped: Option<String> = req.previous_summary.and_then(|prev| {
        let max_prev_chars = (available_chars.saturating_mul(2) / 5).saturating_sub(prev_tag_chars);
        let max_prev_bytes = (available_bytes.saturating_mul(2) / 5).saturating_sub(prev_tag_bytes);
        (max_prev_chars > 0 && max_prev_bytes > 0)
            .then(|| truncate_head_with_budgets(prev, max_prev_chars, max_prev_bytes, PREV_TRUNC_MARKER))
            .filter(|s| !s.is_empty())
    });

    const MAX_CUSTOM_INSTRUCTIONS_CHARS: usize = 4_000;
    let instr_prefix_chars = req.custom_instructions_prefix.chars().count();
    let instr_prefix_bytes = req.custom_instructions_prefix.len();
    let max_instr_chars =
        MAX_CUSTOM_INSTRUCTIONS_CHARS.min((available_chars / 5).saturating_sub(instr_prefix_chars));
    let max_instr_bytes = (MAX_CUSTOM_INSTRUCTIONS_CHARS.saturating_mul(3))
        .min((available_bytes / 5).saturating_sub(instr_prefix_bytes));
    let instructions_capped: Option<String> = req
        .custom_instructions
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|_| max_instr_chars > 0 && max_instr_bytes > 0)
        .map(|s| truncate_head_with_budgets(s, max_instr_chars, max_instr_bytes, INSTR_TRUNC_MARKER))
        .filter(|s| !s.is_empty());
    let instructions_text = instructions_capped.as_deref();
    let prev_wrapper_chars = prev_summary_capped
        .as_ref()
        .map_or(0, |s| prev_tag_chars + s.chars().count());
    let prev_wrapper_bytes = prev_summary_capped
        .as_ref()
        .map_or(0, |s| prev_tag_bytes + s.len());
    let instr_wrapper_chars = instructions_text.map_or(0, |s| instr_prefix_chars + s.chars().count());
    let instr_wrapper_bytes = instructions_text.map_or(0, |s| instr_prefix_bytes + s.len());
    const STATE_PREFIX: &str = "\n\n<verified-task-state>\n";
    const STATE_SUFFIX: &str = "\n</verified-task-state>";
    const STATE_TRUNC_MARKER: &str = "\n[... task state truncated]";
    let state_tag_chars = STATE_PREFIX.chars().count() + STATE_SUFFIX.chars().count();
    let state_tag_bytes = STATE_PREFIX.len() + STATE_SUFFIX.len();
    let max_state_chars = (available_chars / 5).saturating_sub(state_tag_chars);
    let max_state_bytes = (available_bytes / 5).saturating_sub(state_tag_bytes);
    let state_capped: Option<String> = req
        .verified_task_state
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|_| max_state_chars > 0 && max_state_bytes > 0)
        .map(|s| truncate_head_with_budgets(s, max_state_chars, max_state_bytes, STATE_TRUNC_MARKER))
        .filter(|s| !s.is_empty());
    let state_wrapper_chars = state_capped
        .as_ref()
        .map_or(0, |s| state_tag_chars + s.chars().count());
    let state_wrapper_bytes = state_capped
        .as_ref()
        .map_or(0, |s| state_tag_bytes + s.len());
    let fixed_chars = base_overhead_chars + prev_wrapper_chars + instr_wrapper_chars + state_wrapper_chars;
    let fixed_bytes = base_overhead_bytes + prev_wrapper_bytes + instr_wrapper_bytes + state_wrapper_bytes;
    let conv_budget_chars = total_budget_chars.saturating_sub(fixed_chars);
    let conv_budget_bytes = total_budget_bytes.saturating_sub(fixed_bytes);

    let mut serialized_conv = req.serialized_conv;
    if serialized_conv.chars().count() > conv_budget_chars
        || serialized_conv.len() > conv_budget_bytes
    {
        let marker_chars = CONV_TRUNC_MARKER.chars().count();
        let marker_bytes = CONV_TRUNC_MARKER.len();
        if conv_budget_chars <= marker_chars || conv_budget_bytes <= marker_bytes {
            return Err(anyhow!(
                "{} summarization conversation budget exhausted ({conv_budget_chars} chars / {conv_budget_bytes} bytes after reserving {reserved_output} output tokens for window {context_window})",
                req.error_prefix
            ));
        }
        // Keep the newest tail and reserve space for the truncation marker
        // before slicing so the final payload stays within both char and byte budgets.
        let keep_chars = conv_budget_chars - marker_chars;
        let keep_bytes = conv_budget_bytes - marker_bytes;
        let mut byte_start = serialized_conv.len();
        for (count, (idx, _ch)) in serialized_conv.char_indices().rev().enumerate() {
            if count >= keep_chars || serialized_conv.len() - idx > keep_bytes {
                break;
            }
            byte_start = idx;
        }
        let newest = &serialized_conv[byte_start..];
        serialized_conv = format!("{CONV_TRUNC_MARKER}{newest}");
    }

    let mut user_prompt = String::new();
    if let Some(prev) = &prev_summary_capped {
        user_prompt.push_str(&format!(
            "<previous-summary>\n{prev}\n</previous-summary>\n\n"
        ));
    }

    if req.wrap_conversation_tag {
        user_prompt.push_str("<conversation>\n");
        user_prompt.push_str(&serialized_conv);
        user_prompt.push_str("\n</conversation>");
    } else {
        user_prompt.push_str(&serialized_conv);
    }
    user_prompt.push_str("\n\n");
    user_prompt.push_str(req.prompt_template);

    if let Some(ci) = instructions_text {
        user_prompt.push_str(req.custom_instructions_prefix);
        user_prompt.push_str(ci);
    }
    if let Some(st) = state_capped.as_deref() {
        user_prompt.push_str(STATE_PREFIX);
        user_prompt.push_str(st);
        user_prompt.push_str(STATE_SUFFIX);
    }

    let context = Context {
        system_prompt: Some(SUMMARIZATION_SYSTEM_PROMPT.to_string()),
        messages: vec![Message::User(UserMessage {
            content: UserContent::Text(user_prompt),
            timestamp: now_ms(),
        })],
        tools: None,
    };

    let options = StreamOptions {
        api_key: api_key.map(str::to_string),
        max_tokens: Some(reserved_output_u64),
        reasoning: mehh_ai::model_thinking_profile(model)
            .can_disable
            .then_some(mehh_ai::ThinkingLevel::Off),
        cache_retention: Some(mehh_ai::CacheRetention::None),
        ..Default::default()
    };

    let mut stream = provider.stream(model, &context, &options, cancel);
    let final_msg = stream.collect_final_message().await?;

    if final_msg.stop_reason.is_terminal_failure() {
        let err = final_msg.error_message.unwrap_or_else(|| {
            format!("{} stopped with {:?}", req.error_prefix, final_msg.stop_reason)
        });
        return Err(anyhow!("{} model stream failed: {err}", req.error_prefix));
    }

    let trimmed = final_msg.text_content().trim().to_string();
    if trimmed.is_empty() {
        return Err(anyhow!("{}", req.empty_summary_error));
    }

    let mut summary = match req.summary_preamble {
        Some(preamble) => format!("{preamble}{trimmed}"),
        None => trimmed,
    };

    if !req.read_files.is_empty() {
        summary.push_str("\n\n<read-files>\n");
        summary.push_str(&req.read_files.join("\n"));
        summary.push_str("\n</read-files>");
    }

    if !req.modified_files.is_empty() {
        summary.push_str("\n\n<modified-files>\n");
        summary.push_str(&req.modified_files.join("\n"));
        summary.push_str("\n</modified-files>");
    }

    Ok(summary)
}

/// Calls an LLM provider to produce a structured summary of the prepared messages,
/// appending `<read-files>` and `<modified-files>` metadata blocks.
pub async fn compact_with_provider(
    prep: &CompactionPreparation,
    model: &Model,
    provider: &dyn LlmProvider,
    api_key: Option<&str>,
    custom_instructions: Option<&str>,
    cancel: CancellationToken,
) -> Result<String> {
    compact_with_provider_with_handoff(
        prep,
        model,
        provider,
        api_key,
        custom_instructions,
        None,
        false,
        cancel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn compact_with_provider_with_handoff(
    prep: &CompactionPreparation,
    model: &Model,
    provider: &dyn LlmProvider,
    api_key: Option<&str>,
    custom_instructions: Option<&str>,
    handoff_sections: Option<&str>,
    include_handoff_headings: bool,
    cancel: CancellationToken,
) -> Result<String> {
    let serialized_conv = serialize_conversation(&prep.messages_to_summarize);
    let prompt_template =
        summarization_prompt_template(prep.previous_summary.is_some(), include_handoff_headings);
    let trimmed_instructions = custom_instructions.map(str::trim).filter(|s| !s.is_empty());
    let trimmed_handoff = handoff_sections.map(str::trim).filter(|s| !s.is_empty());
    let summary = run_summarization_request(
        SummarizationRequest {
            serialized_conv,
            previous_summary: prep.previous_summary.as_deref(),
            prompt_template,
            wrap_conversation_tag: false,
            custom_instructions: trimmed_instructions,
            custom_instructions_prefix: "\n\nCustom Instructions:\n",
            verified_task_state: trimmed_handoff,
            read_files: &prep.read_files,
            modified_files: &prep.modified_files,
            summary_preamble: None,
            empty_summary_error: "Compaction model returned an empty summary",
            error_prefix: "Compaction",
            max_tokens: None,
        },
        model,
        provider,
        api_key,
        cancel,
    )
    .await?;
    if include_handoff_headings {
        Ok(ensure_summary_handoff_sections(summary, handoff_sections))
    } else {
        Ok(summary)
    }
}

pub const EPOCH_MASK_PROTECT_ASSISTANT_TURNS: usize = 4;
pub const EPOCH_MASK_MIN_BULKY_CHARS: usize = 1_500;
pub const EPOCH_MASK_MIN_SAVINGS_TOKENS: usize = 4_000;

/// Single planned `ContextEdit` from epoch observation masking alongside byte telemetry.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedContextEdit {
    pub target_id: String,
    pub replacement: crate::session::ContextEditableContent,
    pub raw_bytes: usize,
    pub sent_bytes: usize,
}

fn normalize_tool_path(p: &str) -> String {
    normalized_file_tracking_key(p.trim())
}

fn extract_paths_for_tool_call(
    tool_name: &str,
    args: &serde_json::Map<String, serde_json::Value>,
) -> Vec<String> {
    match tool_name {
        "read" | "write" | "edit" | "undo_edit" => args
            .get("path")
            .and_then(|v| v.as_str())
            .map(normalize_tool_path)
            .filter(|s| !s.is_empty())
            .into_iter()
            .collect(),
        "apply_patch" => {
            let Some(patch) = args
                .get("patch")
                .or_else(|| args.get("input"))
                .or_else(|| args.get("diff"))
                .and_then(|v| v.as_str())
            else {
                return Vec::new();
            };
            let mut paths = Vec::new();
            for line in patch.lines().map(str::trim) {
                for prefix in [
                    "*** Update File:",
                    "*** Delete File:",
                    "*** Add File:",
                    "*** Move to:",
                ] {
                    if let Some(rest) = line.strip_prefix(prefix) {
                        let norm = normalize_tool_path(rest);
                        if !norm.is_empty() {
                            paths.push(norm);
                        }
                    }
                }
            }
            paths
        }
        _ => Vec::new(),
    }
}

/// Plans cache-aware epoch observation masking edits (Stale-Read Coalescing + Bulky
/// Output Masking) within the active post-compaction window, gated on saving at least
/// `EPOCH_MASK_MIN_SAVINGS_TOKENS` (4,000) tokens.
pub fn plan_epoch_observation_masking(active_entries: &[&SessionEntry]) -> Vec<PlannedContextEdit> {
    let edits = crate::session::collect_context_edits(active_entries);
    let (kept_pre_comp, post_comp): (&[&SessionEntry], &[&SessionEntry]) =
        if let Some((comp_pos, _, first_kept_pos)) =
            crate::session::find_compaction_window(active_entries)
        {
            (
                &active_entries[first_kept_pos..comp_pos],
                &active_entries[comp_pos + 1..],
            )
        } else {
            (active_entries, &[])
        };

    let mut chronological: Vec<&SessionEntry> = Vec::with_capacity(kept_pre_comp.len() + post_comp.len());
    let mut call_meta: HashMap<String, (String, Vec<String>)> = HashMap::new();
    let mut assistant_positions: Vec<usize> = Vec::new();
    let mut latest_success_write_pos: HashMap<String, usize> = HashMap::new();

    for &entry in kept_pre_comp.iter().chain(post_comp.iter()) {
        if edits.get(entry.id.as_str()).is_some_and(|rep| rep.is_none()) {
            continue;
        }
        let chrono_idx = chronological.len();
        chronological.push(entry);

        let replacement = edits.get(entry.id.as_str()).and_then(|r| r.as_ref());
        match &entry.kind {
            SessionEntryKind::Message {
                message: Message::Assistant(ast),
            } => {
                assistant_positions.push(chrono_idx);
                let blocks: Vec<AssistantContentBlock> = if let Some(rep) = replacement {
                    rep.content.to_assistant_content()
                } else {
                    ast.content.clone()
                };
                for block in &blocks {
                    if let AssistantContentBlock::ToolCall(tc) = block {
                        let paths = extract_paths_for_tool_call(&tc.name, &tc.arguments);
                        call_meta.insert(tc.id.clone(), (tc.name.clone(), paths));
                    }
                }
            }
            SessionEntryKind::Message {
                message: Message::ToolResult(tr),
            } if !tr.is_error => {
                // Only successful (non-error) mutations invalidate earlier reads.
                let call_entry = call_meta.get(&tr.tool_call_id);
                let tool_name = call_entry
                    .map(|(n, _)| n.as_str())
                    .unwrap_or(tr.tool_name.as_str());
                if matches!(tool_name, "write" | "edit" | "apply_patch" | "undo_edit") {
                    let detail_paths: Vec<String> =
                        if matches!(tool_name, "apply_patch" | "undo_edit") {
                            extract_files_from_tool_result_details(tr)
                                .into_iter()
                                .map(|p| normalized_file_tracking_key(p.trim()))
                                .filter(|s| !s.is_empty())
                                .collect()
                        } else {
                            Vec::new()
                        };
                    let fallback_paths = call_entry.map(|(_, p)| p.as_slice()).unwrap_or(&[]);
                    let paths: &[String] = if !detail_paths.is_empty() {
                        &detail_paths
                    } else {
                        fallback_paths
                    };
                    for p in paths {
                        latest_success_write_pos.insert(p.clone(), chrono_idx);
                    }
                }
            }
            _ => {}
        }
    }

    let bulky_cutoff_idx = if assistant_positions.len() > EPOCH_MASK_PROTECT_ASSISTANT_TURNS {
        assistant_positions[assistant_positions.len() - EPOCH_MASK_PROTECT_ASSISTANT_TURNS]
    } else {
        0
    };

    let mut planned = Vec::new();
    for (chrono_idx, &entry) in chronological.iter().enumerate() {
        let SessionEntryKind::Message {
            message: Message::ToolResult(tr),
        } = &entry.kind
        else {
            continue;
        };
        let existing_rep = edits.get(entry.id.as_str()).and_then(|rep| rep.as_ref());
        let blocks = existing_rep.map_or_else(
            || tr.content.clone(),
            |rep| rep.content.to_tool_result_content(),
        );
        if blocks.iter().any(|b| match b {
            mehh_ai::ToolResultContentBlock::Text(t) => {
                crate::context_prune::is_already_pruned_or_masked_text(&t.text)
            }
            mehh_ai::ToolResultContentBlock::Image(_) => false,
        }) {
            continue;
        }

        let (tool_name, paths) = call_meta
            .get(&tr.tool_call_id)
            .map(|(n, p)| (n.as_str(), p.as_slice()))
            .unwrap_or((tr.tool_name.as_str(), &[]));

        let stale_path = if tool_name == "read" {
            paths
                .iter()
                .find(|p| latest_success_write_pos.get(*p).is_some_and(|&w| w > chrono_idx))
        } else {
            None
        };

        let stub = if let Some(path) = stale_path {
            format!("[stale read masked: {path} was later modified; re-read if needed]")
        } else if chrono_idx < bulky_cutoff_idx {
            let char_count: usize = blocks
                .iter()
                .filter_map(|b| match b {
                    mehh_ai::ToolResultContentBlock::Text(t) => Some(t.text.chars().count()),
                    mehh_ai::ToolResultContentBlock::Image(_) => None,
                })
                .sum();
            if char_count < EPOCH_MASK_MIN_BULKY_CHARS {
                continue;
            }
            let preview = crate::context_prune::first_line_preview(&blocks, 80);
            if preview.is_empty() {
                format!("[masked {tool_name} output ({char_count} chars)]")
            } else {
                format!("[masked {tool_name} output ({char_count} chars): {preview}]")
            }
        } else {
            continue;
        };

        let (next_blocks, raw_bytes, sent_bytes) =
            crate::context_prune::replace_tool_result_text_preserving_images_and_moim(
                &blocks, &stub,
            );
        if sent_bytes < raw_bytes && next_blocks != blocks {
            planned.push(PlannedContextEdit {
                target_id: entry.id.clone(),
                replacement: crate::session::ContextEditableContent::ToolResult(next_blocks),
                raw_bytes,
                sent_bytes,
            });
        }
    }

    let total_saved_tokens: usize = planned
        .iter()
        .map(|p| p.raw_bytes.saturating_sub(p.sent_bytes) / 4)
        .sum();
    if total_saved_tokens < EPOCH_MASK_MIN_SAVINGS_TOKENS {
        return Vec::new();
    }
    planned
}

#[cfg(test)]
mod tests {
    use super::*;
    use mehh_ai::{
        now_ms, AssistantContentBlock, AssistantMessage, FauxProvider, ModelCost, StopReason,
        TextContent, ToolCall, ToolResultMessage, Usage, UserContent, UserMessage,
    };

    fn make_test_model() -> Model {
        Model {
            id: "faux-test".to_string(),
            name: "Faux Test".to_string(),
            api: "faux".to_string(),
            provider: "faux".to_string(),
            base_url: "http://localhost".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 100_000,
            max_tokens: 4096,
            headers: None,
            ..Default::default()
        }
    }

    #[test]
    fn test_prepare_compaction_cut_point_and_file_ops() {
        let mut entries = Vec::new();

        // 1. User message
        entries.push(SessionEntry {
            id: "e1".to_string(),
            parent_id: None,
            timestamp: "2026-11-12T10:00:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::User(UserMessage {
                    content: UserContent::Text("Initial user prompt".to_string()),
                    timestamp: now_ms(),
                }),
            },
        });

        // 2. Assistant tool call (read foo.rs and write bar.rs)
        let mut read_args = serde_json::Map::new();
        read_args.insert(
            "path".to_string(),
            serde_json::Value::String("src/foo.rs".to_string()),
        );
        let mut write_args = serde_json::Map::new();
        write_args.insert(
            "path".to_string(),
            serde_json::Value::String("src/bar.rs".to_string()),
        );

        entries.push(SessionEntry {
            id: "e2".to_string(),
            parent_id: Some("e1".to_string()),
            timestamp: "2026-11-12T10:01:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: "call_1".to_string(),
                            name: "read".to_string(),
                            arguments: read_args,
                            arguments_error: None,
                            thought_signature: None,
                        }),
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: "call_2".to_string(),
                            name: "write".to_string(),
                            arguments: write_args,
                            arguments_error: None,
                            thought_signature: None,
                        }),
                    ],
                    api: "faux".to_string(),
                    provider: "faux".to_string(),
                    model: "faux-test".to_string(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: now_ms(),
                }),
            },
        });

        // 3. Tool results (must never be chosen as cut point)
        entries.push(SessionEntry {
            id: "e3".to_string(),
            parent_id: Some("e2".to_string()),
            timestamp: "2026-11-12T10:02:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::ToolResult(ToolResultMessage {
                    tool_call_id: "call_1".to_string(),
                    tool_name: "read".to_string(),
                    content: vec![mehh_ai::ToolResultContentBlock::Text(TextContent {
                        text: "Contents of foo.rs".to_string(),
                        text_signature: None,
                    })],
                    details: None,
                    is_error: false,
                    duration_ms: None,
                    usage: None,
                    timestamp: now_ms(),
                }),
            },
        });
        entries.push(SessionEntry {
            id: "e3_w".to_string(),
            parent_id: Some("e3".to_string()),
            timestamp: "2026-11-12T10:02:30.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::ToolResult(ToolResultMessage {
                    tool_call_id: "call_2".to_string(),
                    tool_name: "write".to_string(),
                    content: vec![mehh_ai::ToolResultContentBlock::Text(TextContent {
                        text: "Wrote bar.rs".to_string(),
                        text_signature: None,
                    })],
                    details: None,
                    is_error: false,
                    duration_ms: None,
                    usage: None,
                    timestamp: now_ms(),
                }),
            },
        });

        // 4. User follow-up
        entries.push(SessionEntry {
            id: "e4".to_string(),
            parent_id: Some("e3_w".to_string()),
            timestamp: "2026-11-12T10:03:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::User(UserMessage {
                    content: UserContent::Text("Second turn user question".to_string()),
                    timestamp: now_ms(),
                }),
            },
        });

        // 5. Assistant reply
        entries.push(SessionEntry {
            id: "e5".to_string(),
            parent_id: Some("e4".to_string()),
            timestamp: "2026-11-12T10:04:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::Text(TextContent {
                        text: "Done with the second turn.".to_string(),
                        text_signature: None,
                    })],
                    api: "faux".to_string(),
                    provider: "faux".to_string(),
                    model: "faux-test".to_string(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    timestamp: now_ms(),
                }),
            },
        });

        // Prepare compaction with small keep_recent_tokens so it cuts before e4
        let prep = prepare_compaction(&entries, 10).expect("Should prepare compaction");
        assert_eq!(prep.first_kept_entry_id, "e4");
        assert_eq!(prep.read_files, vec!["src/foo.rs"]);
        assert_eq!(prep.modified_files, vec!["src/bar.rs"]);
        assert!(prep.messages_to_summarize.len() >= 2);
    }

    #[tokio::test]
    async fn compact_with_provider_caps_oversized_history() {
        let mut model = make_test_model();
        model.context_window = 4096;
        let prep = CompactionPreparation {
            first_kept_entry_id: "e2".to_string(),
            messages_to_summarize: vec![Message::User(UserMessage {
                content: UserContent::Text("x".repeat(200_000)),
                timestamp: now_ms(),
            })],
            tokens_before: 50_000,
            previous_summary: None,
            read_files: Vec::new(),
            modified_files: Vec::new(),
        };
        let faux = FauxProvider::new();
        faux.add_response(mehh_ai::faux_assistant_message("## Goal\nSmall summary"));
        compact_with_provider(&prep, &model, &faux, None, None, CancellationToken::new())
            .await
            .unwrap();
        let requests = faux.recorded_requests();
        let request = requests.last().expect("compaction request recorded");
        let text = match &request.context.messages[0] {
            Message::User(u) => match &u.content {
                UserContent::Text(t) => t.clone(),
                _ => panic!("expected text prompt"),
            },
            _ => panic!("expected user prompt"),
        };
        assert!(
            text.len() < 20_000,
            "summarization prompt grew to {} chars",
            text.len()
        );
    }

    #[tokio::test]
    async fn compact_with_provider_keeps_newest_history_when_clamped() {
        let mut model = make_test_model();
        model.context_window = 4096;
        let prep = CompactionPreparation {
            first_kept_entry_id: "e2".to_string(),
            messages_to_summarize: vec![
                Message::User(UserMessage {
                    content: UserContent::Text(format!("OLDEST_MARKER{}", "x".repeat(6_000))),
                    timestamp: now_ms(),
                }),
                Message::User(UserMessage {
                    content: UserContent::Text("NEWEST_MARKER".to_string()),
                    timestamp: now_ms(),
                }),
            ],
            tokens_before: 50_000,
            previous_summary: None,
            read_files: Vec::new(),
            modified_files: Vec::new(),
        };
        let faux = FauxProvider::new();
        faux.add_response(mehh_ai::faux_assistant_message("## Goal\nSmall summary"));
        compact_with_provider(&prep, &model, &faux, None, None, CancellationToken::new())
            .await
            .unwrap();
        let requests = faux.recorded_requests();
        let text = match &requests.last().expect("compaction request recorded").context.messages[0]
        {
            Message::User(u) => match &u.content {
                UserContent::Text(t) => t.clone(),
                _ => panic!("expected text prompt"),
            },
            _ => panic!("expected user prompt"),
        };
        assert!(text.contains("NEWEST_MARKER"), "newest history must be kept");
        assert!(
            !text.contains("OLDEST_MARKER"),
            "oldest history must be dropped when clamping"
        );
        assert!(text.contains("older history truncated for summarization"));
    }

    #[test]
    fn estimate_message_tokens_uses_chars_not_utf8_bytes() {
        let msg = Message::User(UserMessage {
            content: UserContent::Text("é".repeat(400)),
            timestamp: now_ms(),
        });
        assert_eq!(estimate_message_tokens(&msg), 100);
    }

    #[tokio::test]
    async fn test_compact_with_provider_faux() {
        let prep = CompactionPreparation {
            first_kept_entry_id: "entry_123".to_string(),
            messages_to_summarize: vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Build me a parser".to_string()),
                    timestamp: now_ms(),
                }),
                Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::Text(TextContent {
                        text: "I built the parser".to_string(),
                        text_signature: None,
                    })],
                    api: "faux".to_string(),
                    provider: "faux".to_string(),
                    model: "faux-test".to_string(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    timestamp: now_ms(),
                }),
            ],
            tokens_before: 500,
            previous_summary: None,
            read_files: vec!["parser.rs".to_string()],
            modified_files: vec!["main.rs".to_string()],
        };

        let faux = FauxProvider::new();
        faux.add_response(AssistantMessage {
            content: vec![AssistantContentBlock::Text(TextContent {
                text: "## Goal\nBuild a parser.\n\n## Progress\n### Done\n- [x] Parser built"
                    .to_string(),
                text_signature: None,
            })],
            api: "faux".to_string(),
            provider: "faux".to_string(),
            model: "faux-test".to_string(),
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            timestamp: now_ms(),
        });

        let model = make_test_model();
        let cancel = CancellationToken::new();

        let result =
            compact_with_provider(&prep, &model, &faux, None, Some("Keep it brief"), cancel)
                .await
                .unwrap();

        assert!(result.contains("## Goal\nBuild a parser."));
        assert!(result.contains("<read-files>\nparser.rs\n</read-files>"));
        assert!(result.contains("<modified-files>\nmain.rs\n</modified-files>"));
    }

    #[test]
    fn test_compaction_non_ascii_truncation_and_assistant_cut_starts_with_user() {
        // Non-ASCII tool output around byte 2000 must not panic when serialized for compaction.
        let mut big = "a".repeat(TOOL_RESULT_MAX_CHARS - 2);
        big.push_str("\u{4F60}\u{597D}\u{4E16}\u{754C}\u{1F642}extra");
        let serialized =
            serialize_conversation(&[Message::ToolResult(mehh_ai::ToolResultMessage {
                tool_call_id: "c1".to_string(),
                tool_name: "read".to_string(),
                content: vec![mehh_ai::ToolResultContentBlock::Text(
                    mehh_ai::TextContent {
                        text: big,
                        text_signature: None,
                    },
                )],
                details: None,
                is_error: false,
                duration_ms: None,
                usage: None,
                timestamp: now_ms(),
            })]);
        assert!(serialized.contains("more characters truncated"));

        // Cutting on an assistant entry mid-turn must anchor first_kept_entry_id on that turn's User entry.
        let long_text = "word ".repeat(12_000);
        let mk_user = |id: &str, parent: Option<&str>, text: &str| SessionEntry {
            id: id.to_string(),
            parent_id: parent.map(str::to_string),
            timestamp: "2026-11-12T10:00:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::User(UserMessage {
                    content: UserContent::Text(text.to_string()),
                    timestamp: now_ms(),
                }),
            },
        };
        let mk_ast = |id: &str, parent: &str, text: &str| SessionEntry {
            id: id.to_string(),
            parent_id: Some(parent.to_string()),
            timestamp: "2026-11-12T10:01:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::Assistant(mehh_ai::faux_assistant_message(text)),
            },
        };

        let entries = vec![
            mk_user("u1", None, "first turn"),
            mk_ast("a1", "u1", "first reply"),
            mk_user("u2", Some("a1"), "second turn question"),
            mk_ast("a2", "u2", &long_text),
            mk_ast("a3", "a2", &long_text),
        ];

        let prep = prepare_compaction(&entries, DEFAULT_KEEP_RECENT_TOKENS).unwrap();
        assert_eq!(prep.first_kept_entry_id, "u2");
        assert_eq!(prep.messages_to_summarize.len(), 2);
    }

    #[test]
    fn test_compaction_cut_splits_turn_advances_to_next_user_when_turn_start_is_boundary() {
        let mk_user = |id: &str, parent: Option<&str>, text: &str| SessionEntry {
            id: id.to_string(),
            parent_id: parent.map(str::to_string),
            timestamp: "2026-11-12T10:00:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::User(UserMessage {
                    content: UserContent::Text(text.to_string()),
                    timestamp: now_ms(),
                }),
            },
        };
        let mk_ast = |id: &str, parent: &str, text: &str| SessionEntry {
            id: id.to_string(),
            parent_id: Some(parent.to_string()),
            timestamp: "2026-11-12T10:01:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::Assistant(mehh_ai::faux_assistant_message(text)),
            },
        };

        let long_reply = "A".repeat(4000);
        let entries = vec![
            mk_user("u1", None, "initial prompt"),
            mk_ast("a1", "u1", &long_reply),
            mk_user("u2", Some("a1"), "follow-up prompt"),
            mk_ast("a2", "u2", "short reply"),
        ];

        // Budget is small (50 tokens) so walking backwards from a2 reaches a1 and exceeds budget.
        // a1 is an assistant message whose turn_start is u1 (index 0 == boundary_start).
        // It must advance to u2 instead of returning None.
        let prep = prepare_compaction(&entries, 50)
            .expect("Compaction should succeed by advancing to next User turn");
        assert_eq!(prep.first_kept_entry_id, "u2");
        assert_eq!(prep.messages_to_summarize.len(), 2);
    }

    #[test]
    fn second_compaction_preserves_messages_kept_by_first_compaction() {
        let long = "word ".repeat(20_000);
        let mk_user = |id: &str, parent: Option<&str>, text: &str| SessionEntry {
            id: id.to_string(),
            parent_id: parent.map(str::to_string),
            timestamp: "2026-11-12T10:00:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::User(UserMessage {
                    content: UserContent::Text(text.to_string()),
                    timestamp: now_ms(),
                }),
            },
        };
        let mk_ast = |id: &str, parent: &str, text: &str| SessionEntry {
            id: id.to_string(),
            parent_id: Some(parent.to_string()),
            timestamp: "2026-11-12T10:01:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::Assistant(mehh_ai::faux_assistant_message(text)),
            },
        };

        let u2_marker = "KEEP_U2_MARKER";
        let a2_text = format!("KEEP_A2_MARKER {long}");
        let mut entries = vec![
            mk_user("u1", None, "first prompt"),
            mk_ast("a1", "u1", "first reply"),
            mk_user("u2", Some("a1"), u2_marker),
            mk_ast("a2", "u2", &a2_text),
        ];

        let first = prepare_compaction(&entries, DEFAULT_KEEP_RECENT_TOKENS).unwrap();
        assert_eq!(first.first_kept_entry_id, "u2");

        entries.push(SessionEntry {
            id: "c1".to_string(),
            parent_id: Some("a2".to_string()),
            timestamp: "2026-11-12T10:05:00.000Z".to_string(),
            kind: SessionEntryKind::Compaction {
                summary: "summary of first compaction".to_string(),
                first_kept_entry_id: first.first_kept_entry_id.clone(),
                tokens_before: first.tokens_before as u64,
            },
        });
        entries.push(mk_user("u3", Some("c1"), "third prompt"));
        entries.push(mk_ast("a3", "u3", &long));
        entries.push(mk_user("u4", Some("a3"), "fourth prompt"));
        entries.push(mk_ast("a4", "u4", "fourth reply"));

        let second = prepare_compaction(&entries, DEFAULT_KEEP_RECENT_TOKENS).unwrap();
        let summarized = serialize_conversation(&second.messages_to_summarize);
        assert!(summarized.contains(u2_marker), "u2 kept by the first compaction was dropped");
        assert!(summarized.contains("KEEP_A2_MARKER"), "a2 kept by the first compaction was dropped");
        assert_eq!(second.first_kept_entry_id, "u3");
    }

    #[test]
    fn dc_wave3_tiny_window_floors_clamped() {
        for cw in [1u64, 10, 100, 1_000, 4_000] {
            let s = CompactionSettings::for_context_window(cw, true);
            assert!(
                (s.reserve_tokens as u64) < cw || cw <= 1,
                "cw={cw} reserve={}",
                s.reserve_tokens
            );
            assert!(
                (s.keep_recent_tokens as u64) < cw || cw <= 1,
                "cw={cw} keep={}",
                s.keep_recent_tokens
            );
            assert!(
                !should_auto_compact(0, cw as usize, &s),
                "cw={cw} must not auto-compact an empty context"
            );
        }
        let tiny = CompactionSettings::for_context_window(1_000, true);
        assert!(should_auto_compact(1_000, 1_000, &tiny));
    }

    #[test]
    fn test_compaction_settings_and_should_auto_compact() {
        let small = CompactionSettings::for_context_window(8_000, true);
        assert!(small.reserve_tokens <= 1600);
        assert!(small.keep_recent_tokens >= 2048);

        let default_settings = CompactionSettings::default();
        assert!(default_settings.enabled);
        assert!(should_auto_compact(190_000, 200_000, &default_settings));
        assert!(!should_auto_compact(100_000, 200_000, &default_settings));
        assert!(!should_auto_compact(
            190_000,
            200_000,
            &CompactionSettings {
                enabled: false,
                ..default_settings
            }
        ));
    }

    #[test]
    fn prepare_compaction_handles_single_turn_tool_loop_overflow() {
        let mk_user = |id: &str, text: &str| SessionEntry {
            id: id.to_string(),
            parent_id: None,
            timestamp: "2026-11-12T10:00:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::User(UserMessage {
                    content: UserContent::Text(text.to_string()),
                    timestamp: now_ms(),
                }),
            },
        };
        let mk_ast_tc = |id: &str, parent: &str, call_id: &str, text: &str| SessionEntry {
            id: id.to_string(),
            parent_id: Some(parent.to_string()),
            timestamp: "2026-11-12T10:01:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContentBlock::Text(TextContent {
                            text: text.to_string(),
                            text_signature: None,
                        }),
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: call_id.to_string(),
                            name: "read".to_string(),
                            arguments: serde_json::Map::new(),
                            arguments_error: None,
                            thought_signature: None,
                        }),
                    ],
                    api: "faux".to_string(),
                    provider: "faux".to_string(),
                    model: "faux".to_string(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: now_ms(),
                }),
            },
        };
        let mk_tr = |id: &str, parent: &str, text: &str| SessionEntry {
            id: id.to_string(),
            parent_id: Some(parent.to_string()),
            timestamp: "2026-11-12T10:02:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::ToolResult(ToolResultMessage {
                    tool_call_id: format!("call_{id}"),
                    tool_name: "read".to_string(),
                    content: vec![mehh_ai::ToolResultContentBlock::Text(TextContent {
                        text: text.to_string(),
                        text_signature: None,
                    })],
                    details: None,
                    is_error: false,
                    duration_ms: None,
                    usage: None,
                    timestamp: now_ms(),
                }),
            },
        };

        let big = "x".repeat(4000);
        let entries = vec![
            mk_user("u1", "solve single-turn loop"),
            mk_ast_tc("a1", "u1", "call_t1", &big),
            mk_tr("t1", "a1", &big),
            mk_ast_tc("a2", "t1", "call_t2", &big),
            mk_tr("t2", "a2", &big),
            mk_ast_tc("a3", "t2", "call_t3", "recent step"),
            mk_tr("t3", "a3", "recent output"),
        ];

        let prep = prepare_compaction(&entries, 200)
            .expect("single-turn tool-loop overflow must still prepare compaction");
        assert!(prep.first_kept_entry_id == "a2" || prep.first_kept_entry_id == "a3");
        assert!(!prep.messages_to_summarize.is_empty());
        let summarized = serialize_conversation(&prep.messages_to_summarize);
        assert!(summarized.contains("solve single-turn loop"));
    }

    #[test]
    fn prepare_compaction_allows_explicit_compaction_under_token_budget() {
        let entries = vec![
            SessionEntry {
                id: "u1".to_string(),
                parent_id: None,
                timestamp: "2026-11-12T10:00:00.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::User(UserMessage {
                        content: UserContent::Text("hello".to_string()),
                        timestamp: now_ms(),
                    }),
                },
            },
            SessionEntry {
                id: "a1".to_string(),
                parent_id: Some("u1".to_string()),
                timestamp: "2026-11-12T10:01:00.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::Assistant(mehh_ai::faux_assistant_message("hi there")),
                },
            },
        ];

        let prep = prepare_compaction(&entries, DEFAULT_KEEP_RECENT_TOKENS)
            .expect("explicit compaction under budget must prepare when > 1 candidate exists");
        assert_eq!(prep.first_kept_entry_id, "a1");
        assert_eq!(prep.messages_to_summarize.len(), 1);
    }

    #[test]
    fn prepare_compaction_respects_context_edits() {
        let big = "y".repeat(4000);
        let entries = vec![
            SessionEntry {
                id: "u1".to_string(),
                parent_id: None,
                timestamp: "2026-11-12T10:00:00.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::User(UserMessage {
                        content: UserContent::Text("first".to_string()),
                        timestamp: now_ms(),
                    }),
                },
            },
            SessionEntry {
                id: "a1".to_string(),
                parent_id: Some("u1".to_string()),
                timestamp: "2026-11-12T10:01:00.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::Assistant(mehh_ai::faux_assistant_message(&big)),
                },
            },
            SessionEntry {
                id: "u2".to_string(),
                parent_id: Some("a1".to_string()),
                timestamp: "2026-11-12T10:02:00.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::User(UserMessage {
                        content: UserContent::Text("second".to_string()),
                        timestamp: now_ms(),
                    }),
                },
            },
            SessionEntry {
                id: "a2".to_string(),
                parent_id: Some("u2".to_string()),
                timestamp: "2026-11-12T10:03:00.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::Assistant(mehh_ai::faux_assistant_message("done")),
                },
            },
            // Hide a1 and replace u1
            SessionEntry {
                id: "ce1".to_string(),
                parent_id: Some("a2".to_string()),
                timestamp: "2026-11-12T10:04:00.000Z".to_string(),
                kind: SessionEntryKind::ContextEdit {
                    target_id: "a1".to_string(),
                    replacement: None,
                },
            },
            SessionEntry {
                id: "ce2".to_string(),
                parent_id: Some("ce1".to_string()),
                timestamp: "2026-11-12T10:05:00.000Z".to_string(),
                kind: SessionEntryKind::ContextEdit {
                    target_id: "u1".to_string(),
                    replacement: Some(crate::session::ContextEditReplacement {
                        content: crate::session::ContextEditableContent::Text("edited first".to_string()),
                    }),
                },
            },
        ];

        let prep = prepare_compaction(&entries, DEFAULT_KEEP_RECENT_TOKENS).unwrap();
        assert_eq!(prep.first_kept_entry_id, "u2");
        let summarized = serialize_conversation(&prep.messages_to_summarize);
        assert!(summarized.contains("edited first"));
        assert!(!summarized.contains(&big));
        assert!(prep.tokens_before < 200);
    }

    #[tokio::test]
    async fn compact_with_provider_rejects_empty_summary() {
        let prep = CompactionPreparation {
            first_kept_entry_id: "e2".to_string(),
            messages_to_summarize: vec![Message::User(UserMessage {
                content: UserContent::Text("hello".to_string()),
                timestamp: now_ms(),
            })],
            tokens_before: 10,
            previous_summary: None,
            read_files: vec!["foo.rs".to_string()],
            modified_files: Vec::new(),
        };
        let faux = FauxProvider::new();
        faux.add_response(mehh_ai::faux_assistant_message("   \n  "));

        let err = compact_with_provider(
            &prep,
            &make_test_model(),
            &faux,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("empty LLM summary must be rejected");
        assert!(err.to_string().contains("empty summary"));
    }

    #[test]
    fn test_compaction_mid_turn_tool_loop_overflow_does_not_rewind_to_turn_start() {
        let mk_user = |id: &str, parent: Option<&str>, text: &str| SessionEntry {
            id: id.to_string(),
            parent_id: parent.map(str::to_string),
            timestamp: "2026-11-12T10:00:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::User(UserMessage {
                    content: UserContent::Text(text.to_string()),
                    timestamp: now_ms(),
                }),
            },
        };
        let mk_ast = |id: &str, parent: &str, text: &str| SessionEntry {
            id: id.to_string(),
            parent_id: Some(parent.to_string()),
            timestamp: "2026-11-12T10:01:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::Assistant(mehh_ai::faux_assistant_message(text)),
            },
        };
        let mk_ast_tc = |id: &str, parent: &str, call_id: &str, text: &str| SessionEntry {
            id: id.to_string(),
            parent_id: Some(parent.to_string()),
            timestamp: "2026-11-12T10:01:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContentBlock::Text(TextContent {
                            text: text.to_string(),
                            text_signature: None,
                        }),
                        AssistantContentBlock::ToolCall(ToolCall {
                            id: call_id.to_string(),
                            name: "read".to_string(),
                            arguments: serde_json::Map::new(),
                            arguments_error: None,
                            thought_signature: None,
                        }),
                    ],
                    api: "faux".to_string(),
                    provider: "faux".to_string(),
                    model: "faux".to_string(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: now_ms(),
                }),
            },
        };
        let mk_tr = |id: &str, parent: &str, text: &str| SessionEntry {
            id: id.to_string(),
            parent_id: Some(parent.to_string()),
            timestamp: "2026-11-12T10:02:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::ToolResult(ToolResultMessage {
                    tool_call_id: format!("call_{id}"),
                    tool_name: "read".to_string(),
                    content: vec![mehh_ai::ToolResultContentBlock::Text(TextContent {
                        text: text.to_string(),
                        text_signature: None,
                    })],
                    details: None,
                    is_error: false,
                    duration_ms: None,
                    usage: None,
                    timestamp: now_ms(),
                }),
            },
        };

        let big = "x".repeat(4_000); // 1,000 tokens
        let entries = vec![
            mk_user("u1", None, "first turn"),
            mk_ast("a1", "u1", "first reply"),
            mk_user("u2", Some("a1"), "second turn tool loop"),
            mk_ast_tc("a2_1", "u2", "call_t2_1", &format!("EARLY_AST_1 {big}")),
            mk_tr("t2_1", "a2_1", &format!("EARLY_TR_1 {big}")),
            mk_ast_tc("a2_2", "t2_1", "call_t2_2", &big),
            mk_tr("t2_2", "a2_2", &big),
            mk_ast_tc("a2_3", "t2_2", "call_t2_3", &big),
            mk_tr("t2_3", "a2_3", &big),
            mk_ast_tc("a2_4", "t2_3", "call_t2_4", "recent step"),
            mk_tr("t2_4", "a2_4", "recent output"),
        ];

        let keep_recent = 2_500;
        let prep = prepare_compaction(&entries, keep_recent)
            .expect("multi-step mid-turn overflow must prepare compaction");
        assert_ne!(
            prep.first_kept_entry_id, "u2",
            "must not rewind to turn_start u2 when rewind_extra_tokens exceeds keep_recent_tokens"
        );
        let summarized = serialize_conversation(&prep.messages_to_summarize);
        assert!(summarized.contains("second turn tool loop"));
        assert!(summarized.contains("EARLY_AST_1"));
        assert!(summarized.contains("EARLY_TR_1"));

        let first_kept_pos = entries
            .iter()
            .position(|e| e.id == prep.first_kept_entry_id)
            .unwrap();
        let kept_tokens: usize = entries[first_kept_pos..]
            .iter()
            .filter_map(|e| match &e.kind {
                SessionEntryKind::Message { message } => Some(estimate_message_tokens(message)),
                _ => None,
            })
            .sum();
        assert!(
            kept_tokens <= keep_recent + 1_000,
            "kept tokens ({kept_tokens}) should stay bounded near keep_recent ({keep_recent})"
        );
    }

    #[test]
    fn serialize_conversation_preserves_tool_result_header_after_leading_empty_block() {
        let messages = vec![
            Message::User(UserMessage {
                content: mehh_ai::UserContent::Text("hello".to_string()),
                timestamp: now_ms(),
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "c1".to_string(),
                tool_name: "read".to_string(),
                content: vec![
                    mehh_ai::ToolResultContentBlock::Text(TextContent {
                        text: String::new(),
                        text_signature: None,
                    }),
                    mehh_ai::ToolResultContentBlock::Text(TextContent {
                        text: "actual output".to_string(),
                        text_signature: None,
                    }),
                ],
                details: None,
                is_error: false,
                duration_ms: None,
                usage: None,
                timestamp: now_ms(),
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "c2".to_string(),
                tool_name: "read".to_string(),
                content: vec![
                    mehh_ai::ToolResultContentBlock::Text(TextContent {
                        text: String::new(),
                        text_signature: None,
                    }),
                    mehh_ai::ToolResultContentBlock::Text(TextContent {
                        text: "x".repeat(TOOL_RESULT_MAX_CHARS + 50),
                        text_signature: None,
                    }),
                ],
                details: None,
                is_error: false,
                duration_ms: None,
                usage: None,
                timestamp: now_ms(),
            }),
        ];

        let serialized = serialize_conversation(&messages);
        assert!(
            serialized.contains("[User]: hello\n\n[Tool result (read)]: actual output"),
            "missing separator/header after leading empty text block: {serialized}"
        );
        assert!(
            serialized.contains("[... 50 more characters truncated]"),
            "missing truncation notice after leading empty text block: {serialized}"
        );
    }

    #[test]
    fn context_budget_proactive_and_overflow_helpers_work_purely() {
        let m1 = Message::User(UserMessage {
            content: mehh_ai::UserContent::Text("x".repeat(40_000)),
            timestamp: now_ms(),
        });
        let m2 = Message::User(UserMessage {
            content: mehh_ai::UserContent::Text("recent".to_string()),
            timestamp: now_ms(),
        });
        let e1 = SessionEntry {
            id: "e1".to_string(),
            parent_id: None,
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            kind: SessionEntryKind::Message {
                message: m1.clone(),
            },
        };
        let e2 = SessionEntry {
            id: "e2".to_string(),
            parent_id: Some("e1".to_string()),
            timestamp: "2026-01-01T00:00:01Z".to_string(),
            kind: SessionEntryKind::Message {
                message: m2.clone(),
            },
        };
        let entries = vec![&e1, &e2];
        let msgs = vec![m1, m2];

        assert!(prepare_proactive_compaction_for_budget(
            &entries,
            &msgs,
            ContextBudget {
                context_window: 10_000,
                overhead_tokens: 500,
                auto_compact_enabled: false,
            },
        )
        .is_none());

        assert!(prepare_proactive_compaction_for_budget(
            &entries,
            &msgs,
            ContextBudget {
                context_window: 10_000,
                overhead_tokens: 500,
                auto_compact_enabled: true,
            },
        )
        .is_some());

        let ast_over = Message::Assistant(mehh_ai::AssistantMessage {
            content: Vec::new(),
            api: "faux".to_string(),
            provider: "faux".to_string(),
            model: "faux-1".to_string(),
            response_id: None,
            usage: mehh_ai::Usage {
                input: 20_000,
                ..Default::default()
            },
            stop_reason: StopReason::Stop,
            error_message: None,
            timestamp: now_ms(),
        });
        assert!(is_overflow_messages(
            std::slice::from_ref(&ast_over),
            16_000,
            true
        ));
        assert!(!is_overflow_messages(
            std::slice::from_ref(&ast_over),
            16_000,
            false
        ));
        assert!(!is_overflow_messages(&[ast_over], 200_000, true));
    }

    #[tokio::test]
    async fn prepare_compaction_tracks_apply_patch_and_undo_edit_modified_files_and_skips_errors() {
        let dir = crate::TempTestDir::new("compact_patch_undo_files");
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("src_old.rs"), "one\n").unwrap();
        std::fs::write(dir.path().join("sub").join("a.rs"), "orig\n").unwrap();

        let store = Arc::new(mehh_tools::EditUndoStore::new());
        let patch_tool =
            mehh_tools::ApplyPatchTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());
        let undo_tool = mehh_tools::UndoEditTool::new(dir.path().to_path_buf(), store);

        let patch_res = patch_tool
            .execute(
                "ap_cmp",
                serde_json::json!({
                    "patch": "*** Begin Patch\n*** Update File: src_old.rs\n*** Move to: src_new.rs\n@@\n-one\n+two\n*** End Patch\n"
                })
                .as_object()
                .unwrap()
                .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        patch_tool
            .execute(
                "ap_mv",
                serde_json::json!({
                    "patch": "*** Begin Patch\n*** Update File: sub/a.rs\n*** Move to: sub/b.rs\n@@\n-orig\n+moved\n*** End Patch\n"
                })
                .as_object()
                .unwrap()
                .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        let undo_res = undo_tool
            .execute("u_mv", serde_json::Map::new(), CancellationToken::new(), None)
            .await
            .unwrap();

        let entry = |id: &str, parent_id: Option<&str>, message: Message| SessionEntry {
            id: id.to_string(),
            parent_id: parent_id.map(str::to_string),
            timestamp: "2026-11-29T00:00:00Z".to_string(),
            kind: SessionEntryKind::Message { message },
        };
        let tc = |id: &str, name: &str, args: serde_json::Value| {
            AssistantContentBlock::ToolCall(ToolCall {
                id: id.to_string(),
                name: name.to_string(),
                arguments: args.as_object().cloned().unwrap_or_default(),
                arguments_error: None,
                thought_signature: None,
            })
        };
        let tr = |id: &str, name: &str, res: Option<mehh_agent::AgentToolResult>, is_error: bool| {
            let (content, details) = match res {
                Some(r) => (r.content, r.details),
                None => (Vec::new(), None),
            };
            Message::ToolResult(ToolResultMessage {
                tool_call_id: id.to_string(),
                tool_name: name.to_string(),
                content,
                details,
                is_error,
                duration_ms: None,
                usage: None,
                timestamp: now_ms(),
            })
        };

        let entries = vec![
            entry(
                "e1",
                None,
                Message::User(UserMessage {
                    content: UserContent::Text("rename and undo ".repeat(30)),
                    timestamp: now_ms(),
                }),
            ),
            entry(
                "e2",
                Some("e1"),
                Message::Assistant(AssistantMessage {
                    content: vec![
                        tc("r1", "read", serde_json::json!({ "path": "src_old.rs" })),
                        tc("r_dup", "read", serde_json::json!({ "path": r"./sub\a.rs" })),
                        tc("r_fail", "read", serde_json::json!({ "path": "denied_read.rs" })),
                        tc("ap1", "apply_patch", serde_json::json!({ "patch": "..." })),
                        tc("u_mv", "undo_edit", serde_json::json!({})),
                    ],
                    api: "faux".to_string(),
                    provider: "faux".to_string(),
                    model: "faux".to_string(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: now_ms(),
                }),
            ),
            entry("e3", Some("e2"), tr("r_fail", "read", None, true)),
            entry("e3_ok1", Some("e3"), tr("r1", "read", None, false)),
            entry("e3_ok2", Some("e3_ok1"), tr("r_dup", "read", None, false)),
            entry("e4", Some("e3_ok2"), tr("ap1", "apply_patch", Some(patch_res), false)),
            entry("e5", Some("e4"), tr("u_mv", "undo_edit", Some(undo_res), false)),
            entry(
                "e6",
                Some("e5"),
                Message::User(UserMessage {
                    content: UserContent::Text("keep tail".to_string()),
                    timestamp: now_ms(),
                }),
            ),
        ];

        let prep = prepare_compaction(&entries, 10).expect("Should prepare compaction");
        assert_eq!(
            prep.modified_files,
            vec![
                "src_new.rs".to_string(),
                "src_old.rs".to_string(),
                "sub/a.rs".to_string(),
                "sub/b.rs".to_string(),
            ]
        );
        assert!(
            prep.read_files.is_empty(),
            "modified/undone files (even read as './sub\\a.rs') and failed reads must not appear in read_files: {:?}",
            prep.read_files
        );
    }

    #[test]
    fn cache_opt_proactive_compaction_anchors_on_provider_usage() {
        let entry = |id: &str, parent_id: Option<&str>, message: Message| SessionEntry {
            id: id.to_string(),
            parent_id: parent_id.map(str::to_string),
            timestamp: "2026-11-29T00:00:00Z".to_string(),
            kind: SessionEntryKind::Message { message },
        };
        let u1 = Message::User(UserMessage {
            content: UserContent::Text("short".to_string()),
            timestamp: now_ms(),
        });
        let a1 = Message::Assistant(mehh_ai::AssistantMessage {
            content: vec![AssistantContentBlock::Text(mehh_ai::TextContent {
                text: "ok".to_string(),
                text_signature: None,
            })],
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            model: "claude-sonnet-4-5".to_string(),
            response_id: None,
            usage: mehh_ai::Usage {
                input: 5_000,
                output: 100,
                cache_read: 185_000,
                cache_write: 0,
                total_tokens: 190_100,
                cost: mehh_ai::UsageCost::default(),
            },
            stop_reason: StopReason::Stop,
            error_message: None,
            timestamp: now_ms(),
        });
        let u2 = Message::User(UserMessage {
            content: UserContent::Text("follow-up".to_string()),
            timestamp: now_ms(),
        });
        let e1 = entry("e1", None, u1.clone());
        let e2 = entry("e2", Some("e1"), a1.clone());
        let e3 = entry("e3", Some("e2"), u2.clone());
        let entries = vec![&e1, &e2, &e3];
        let msgs = vec![u1, a1, u2];

        let prep = prepare_proactive_compaction_for_budget(
            &entries,
            &msgs,
            ContextBudget {
                context_window: 200_000,
                overhead_tokens: 1_000,
                auto_compact_enabled: true,
            },
        );
        assert!(
            prep.is_some(),
            "provider-reported cache_read+input (190k) exceeds 200k-16k reserve even though chars/4 is tiny"
        );
    }

    #[test]
    fn proactive_compaction_ignores_pre_compaction_usage_after_boundary_and_strips_moim() {
        let u1 = Message::User(UserMessage {
            content: UserContent::Text(
                "initial ask\n\n<working_checklist>\n- [ ] secret task\n</working_checklist>"
                    .to_string(),
            ),
            timestamp: now_ms(),
        });
        let a1 = Message::Assistant(mehh_ai::AssistantMessage {
            content: vec![AssistantContentBlock::Text(mehh_ai::TextContent {
                text: "ok".to_string(),
                text_signature: None,
            })],
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            model: "claude-sonnet-4-5".to_string(),
            response_id: None,
            usage: mehh_ai::Usage {
                input: 5_000,
                output: 100,
                cache_read: 185_000,
                cache_write: 0,
                total_tokens: 190_100,
                cost: mehh_ai::UsageCost::default(),
            },
            stop_reason: StopReason::Stop,
            error_message: None,
            timestamp: now_ms(),
        });
        let tr1 = Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "c1".to_string(),
            tool_name: "read".to_string(),
            content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
                text: "tool body\n\n<working_checklist>\n- [ ] internal checklist\n</working_checklist>"
                    .to_string(),
                text_signature: None,
            })],
            details: None,
            is_error: false,
            timestamp: now_ms(),
            duration_ms: None,
            usage: None,
        });
        let serialized = serialize_conversation(&[u1.clone(), tr1.clone()]);
        assert!(serialized.contains("initial ask"));
        assert!(serialized.contains("tool body"));
        assert!(
            !serialized.contains("<working_checklist>") && !serialized.contains("secret task"),
            "serialize_conversation must strip working_checklist blocks: {serialized}"
        );

        let mut sm = crate::session::SessionManager::in_memory(std::path::Path::new("."));
        sm.append_message(u1).unwrap();
        let kept_id = sm.append_message(a1.clone()).unwrap();
        sm.append_entry(SessionEntryKind::Compaction {
            summary: "short summary".to_string(),
            first_kept_entry_id: kept_id,
            tokens_before: 190_100,
        })
        .unwrap();
        let ctx_after_compact = sm.build_context_messages();
        let entries_compact = sm.active_path_entries();
        let prep_after_compact = prepare_proactive_compaction_for_budget(
            &entries_compact,
            &ctx_after_compact,
            ContextBudget {
                context_window: 200_000,
                overhead_tokens: 1_000,
                auto_compact_enabled: true,
            },
        );
        assert!(
            prep_after_compact.is_none(),
            "post-Compaction proactive check must ignore pre-compaction assistant usage"
        );

        let mut sm_ce = crate::session::SessionManager::in_memory(std::path::Path::new("."));
        let ce_u1_id = sm_ce
            .append_message(Message::User(UserMessage {
                content: UserContent::Text("huge pre-edit ask".to_string()),
                timestamp: now_ms(),
            }))
            .unwrap();
        sm_ce.append_message(a1).unwrap();
        sm_ce.append_context_edit(&ce_u1_id, None).unwrap();
        let ctx_after_ce = sm_ce.build_context_messages();
        let entries_ce = sm_ce.active_path_entries();
        let prep_after_ce = prepare_proactive_compaction_for_budget(
            &entries_ce,
            &ctx_after_ce,
            ContextBudget {
                context_window: 200_000,
                overhead_tokens: 1_000,
                auto_compact_enabled: true,
            },
        );
        assert!(
            prep_after_ce.is_none(),
            "post-ContextEdit proactive check must ignore pre-edit assistant usage"
        );
    }

    #[test]
    fn serialize_conversation_caps_large_tool_call_arguments() {
        let huge_content = "x".repeat(10_000);
        let mut args = serde_json::Map::new();
        args.insert("path".to_string(), serde_json::json!("src/big.rs"));
        args.insert("content".to_string(), serde_json::json!(huge_content));
        let msg = Message::Assistant(AssistantMessage {
            content: vec![AssistantContentBlock::ToolCall(ToolCall {
                id: "tc_big".to_string(),
                name: "write".to_string(),
                arguments: args,
                arguments_error: None,
                thought_signature: None,
            })],
            api: "faux".to_string(),
            provider: "faux".to_string(),
            model: "faux-1".to_string(),
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            error_message: None,
            timestamp: now_ms(),
        });

        let serialized = serialize_conversation(&[msg]);
        assert!(serialized.contains("path=\"src/big.rs\""), "{serialized}");
        assert!(
            serialized.len() < 4_000,
            "large tool-call arguments must be capped in serialized transcript, got {} bytes",
            serialized.len()
        );
        assert!(
            serialized.contains("truncated"),
            "truncated tool-call arguments should include truncation marker: {serialized}"
        );
    }

    #[tokio::test]
    async fn compact_with_provider_and_non_message_boundary_keep_full_budget_and_advance_cut() {
        // Both `u1` and `u2` sum >= 200 tokens, so `cut_index` lands directly on `u1`
        // (`cut_point_candidates[0]`) while `boundary_start` points at `info0`.
        let prep_raw = prepare_compaction(
            &[
                SessionEntry {
                    id: "c0".into(),
                    parent_id: None,
                    timestamp: "2026-01-01T00:00:00.000Z".into(),
                    kind: SessionEntryKind::Compaction {
                        summary: "prev".into(),
                        first_kept_entry_id: "info0".into(),
                        tokens_before: 10,
                    },
                },
                SessionEntry {
                    id: "info0".into(),
                    parent_id: Some("c0".into()),
                    timestamp: "2026-01-01T00:00:01.000Z".into(),
                    kind: SessionEntryKind::SessionInfo {
                        name: Some("tag".into()),
                    },
                },
                SessionEntry {
                    id: "u1".into(),
                    parent_id: Some("info0".into()),
                    timestamp: "2026-01-01T00:00:02.000Z".into(),
                    kind: SessionEntryKind::Message {
                        message: Message::User(UserMessage {
                            content: UserContent::Text(" summarize me ".repeat(50)),
                            timestamp: 1,
                        }),
                    },
                },
                SessionEntry {
                    id: "u2".into(),
                    parent_id: Some("u1".into()),
                    timestamp: "2026-01-01T00:00:03.000Z".into(),
                    kind: SessionEntryKind::Message {
                        message: Message::User(UserMessage {
                            content: UserContent::Text("recent ".repeat(100)),
                            timestamp: 2,
                        }),
                    },
                },
            ],
            250,
        );
        assert!(
            prep_raw.is_some(),
            "prepare_compaction must advance past non-message entry at boundary_start when keep_recent keeps u2"
        );

        let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let cap_clone = captured.clone();
        let faux = std::sync::Arc::new(mehh_ai::FauxProvider::new());
        faux.add_handler(move |_model, ctx, _opts| {
            let txt = ctx
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::User(u) => Some(u.content.text()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            *cap_clone.lock().unwrap() = txt;
            mehh_ai::faux_assistant_message("summary ok")
        });
        let mut zero_cw = mehh_ai::faux_model();
        zero_cw.context_window = 0;
        let big_msg = "KEEP_ME ".repeat(1_500);
        let prep_zero = CompactionPreparation {
            first_kept_entry_id: "u2".into(),
            messages_to_summarize: vec![Message::User(UserMessage {
                content: UserContent::Text(big_msg),
                timestamp: 1,
            })],
            tokens_before: 4000,
            previous_summary: None,
            read_files: vec![],
            modified_files: vec![],
        };
        let _ = compact_with_provider(
            &prep_zero,
            &zero_cw,
            faux.as_ref(),
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let sent = captured.lock().unwrap().clone();
        assert!(
            sent.len() > 8_000,
            "context_window == 0 must default to 128k instead of clamping prompt budget to 4096 bytes, sent {} bytes",
            sent.len()
        );
    }

    #[tokio::test]
    async fn wave4a_compact_with_provider_caps_custom_instructions_and_disables_reasoning() {
        let faux = std::sync::Arc::new(mehh_ai::FauxProvider::with_responses(vec![
            mehh_ai::faux_assistant_message("## Goal\nCompacted."),
        ]));
        let mut model = mehh_ai::Model {
            id: "claude-sonnet-4-5".to_string(),
            name: "Claude Sonnet 4.5".to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            base_url: "https://api.anthropic.com".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: Default::default(),
            context_window: 8_192,
            max_tokens: 4_096,
            headers: None,
            compat: None,
            thinking_level_map: None,
            tier: None,
        };
        model.reasoning = true;
        let prep = CompactionPreparation {
            first_kept_entry_id: "kept1".to_string(),
            messages_to_summarize: vec![Message::User(mehh_ai::UserMessage {
                content: mehh_ai::UserContent::Text("short history".to_string()),
                timestamp: 1,
            })],
            tokens_before: 100,
            previous_summary: None,
            read_files: vec![],
            modified_files: vec![],
        };
        let huge_instructions = "I".repeat(20_000);
        let summary = compact_with_provider(
            &prep,
            &model,
            faux.as_ref(),
            None,
            Some(&huge_instructions),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(summary, "## Goal\nCompacted.");

        let reqs = faux.recorded_requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].options.reasoning,
            Some(mehh_ai::ThinkingLevel::Off),
            "compaction request must explicitly disable thinking when model supports it"
        );
        assert_eq!(
            reqs[0].options.cache_retention,
            Some(mehh_ai::CacheRetention::None),
            "one-shot compaction summary must disable prompt cache writes"
        );
        let prompt_len = match &reqs[0].context.messages[0] {
            Message::User(u) => u.content.text().chars().count(),
            _ => panic!("expected user prompt"),
        };
        assert!(
            prompt_len <= 6_000,
            "custom_instructions must be bounded so prompt stays compact, got {prompt_len} chars"
        );
    }

    #[tokio::test]
    async fn run_summarization_request_forwards_max_tokens_and_prompt_wrappers() {
        let faux = FauxProvider::with_responses(vec![mehh_ai::faux_assistant_message(
            "  Summary body  ",
        )]);
        let model = make_test_model();
        let read_files = vec!["src/read.rs".to_string()];
        let modified_files = vec!["src/mod.rs".to_string()];

        let out = run_summarization_request(
            SummarizationRequest {
                serialized_conv: "[User]: hello".to_string(),
                previous_summary: Some("prior checkpoint"),
                prompt_template: "PROMPT_BODY",
                wrap_conversation_tag: true,
                custom_instructions: Some("  focus on tests  "),
                custom_instructions_prefix: "\n\nAdditional focus: ",
                verified_task_state: None,
                read_files: &read_files,
                modified_files: &modified_files,
                summary_preamble: Some("PREAMBLE:\n"),
                empty_summary_error: "Empty test error",
                error_prefix: "CustomPrefix",
                max_tokens: Some(777),
            },
            &model,
            &faux,
            Some("test-key"),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(
            out,
            "PREAMBLE:\nSummary body\n\n<read-files>\nsrc/read.rs\n</read-files>\n\n<modified-files>\nsrc/mod.rs\n</modified-files>"
        );
        let reqs = faux.recorded_requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].options.max_tokens, Some(777));
        assert_eq!(reqs[0].options.api_key.as_deref(), Some("test-key"));
        let prompt = match &reqs[0].context.messages[0] {
            Message::User(u) => u.content.text(),
            _ => panic!("expected user prompt"),
        };
        assert!(prompt.starts_with("<previous-summary>\nprior checkpoint\n</previous-summary>\n\n<conversation>\n[User]: hello\n</conversation>\n\nPROMPT_BODY\n\nAdditional focus: focus on tests"));

        let zero_faux = FauxProvider::with_responses(vec![mehh_ai::faux_assistant_message(
            "Fallback summary",
        )]);
        run_summarization_request(
            SummarizationRequest {
                serialized_conv: "[User]: hi".to_string(),
                previous_summary: None,
                prompt_template: "PROMPT",
                wrap_conversation_tag: false,
                custom_instructions: None,
                custom_instructions_prefix: "\n\nCustom Instructions:\n",
                verified_task_state: None,
                read_files: &[],
                modified_files: &[],
                summary_preamble: None,
                empty_summary_error: "Empty test error",
                error_prefix: "CustomPrefix",
                max_tokens: Some(0),
            },
            &model,
            &zero_faux,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let zero_reqs = zero_faux.recorded_requests();
        assert_eq!(zero_reqs.len(), 1);
        assert_eq!(
            zero_reqs[0].options.max_tokens,
            Some(4096u64.min(model.max_tokens)),
            "max_tokens: Some(0) must fall back to default_output instead of sending Some(0)"
        );

        let err_faux = FauxProvider::with_responses(vec![AssistantMessage {
            content: Vec::new(),
            api: "faux".to_string(),
            provider: "faux".to_string(),
            model: "faux-test".to_string(),
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::Error,
            error_message: None,
            timestamp: now_ms(),
        }]);
        let err = run_summarization_request(
            SummarizationRequest {
                serialized_conv: "[User]: hi".to_string(),
                previous_summary: None,
                prompt_template: "PROMPT",
                wrap_conversation_tag: false,
                custom_instructions: None,
                custom_instructions_prefix: "\n\nCustom Instructions:\n",
                verified_task_state: None,
                read_files: &[],
                modified_files: &[],
                summary_preamble: None,
                empty_summary_error: "Empty test error",
                error_prefix: "CustomPrefix",
                max_tokens: None,
            },
            &model,
            &err_faux,
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("terminal failure must propagate error_prefix");
        assert!(err
            .to_string()
            .contains("CustomPrefix model stream failed: CustomPrefix stopped with"));
    }

    #[tokio::test]
    async fn run_summarization_request_truncates_multibyte_cjk_by_byte_budget() {
        let mut model = mehh_ai::faux_model();
        model.context_window = 500;
        model.max_tokens = 200;
        let faux = FauxProvider::with_responses(vec![AssistantMessage {
            content: vec![AssistantContentBlock::Text(mehh_ai::TextContent {
                text: "summary ok".to_string(),
                text_signature: None,
            })],
            api: "faux".to_string(),
            provider: "faux".to_string(),
            model: "faux-test".to_string(),
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            timestamp: now_ms(),
        }]);
        // 300 CJK chars = 300 chars (would fit 750-char budget), but 900 UTF-8 bytes (> 750-byte budget).
        let cjk_conv = "中".repeat(300);
        let _ = run_summarization_request(
            SummarizationRequest {
                serialized_conv: cjk_conv,
                previous_summary: None,
                prompt_template: "P",
                wrap_conversation_tag: false,
                custom_instructions: None,
                custom_instructions_prefix: "\nCI:\n",
                verified_task_state: None,
                read_files: &[],
                modified_files: &[],
                summary_preamble: None,
                empty_summary_error: "empty",
                error_prefix: "Test",
                max_tokens: Some(200),
            },
            &model,
            &faux,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("CJK summarization should truncate within byte budget");
        let reqs = faux.recorded_requests();
        assert_eq!(reqs.len(), 1);
        let sent_text = match &reqs[0].context.messages[0] {
            Message::User(u) => u.content.text(),
            _ => panic!("expected user prompt"),
        };
        assert!(
            sent_text.contains("[... older history truncated for summarization]"),
            "multibyte CJK payload must trigger byte-budget truncation: len={} bytes",
            sent_text.len()
        );
    }

    #[test]
    fn serialize_conversation_includes_tool_name_error_marker_and_caps_total_args() {
        let mut big_args = serde_json::Map::new();
        for idx in 0..5 {
            big_args.insert(
                format!("arg{idx}"),
                serde_json::Value::String("z".repeat(800)),
            );
        }
        let messages = vec![
            Message::Assistant(AssistantMessage {
                content: vec![AssistantContentBlock::ToolCall(ToolCall {
                    id: "tc_big".to_string(),
                    name: "write".to_string(),
                    arguments: big_args,
                    arguments_error: None,
                    thought_signature: None,
                })],
                api: "faux".to_string(),
                provider: "faux".to_string(),
                model: "faux-test".to_string(),
                response_id: None,
                usage: Usage::default(),
                stop_reason: StopReason::ToolUse,
                error_message: None,
                timestamp: now_ms(),
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "tc_1".to_string(),
                tool_name: "bash".to_string(),
                content: vec![mehh_ai::ToolResultContentBlock::Text(TextContent {
                    text: "exit code 1".to_string(),
                    text_signature: None,
                })],
                details: None,
                is_error: true,
                duration_ms: None,
                usage: None,
                timestamp: now_ms(),
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "tc_2".to_string(),
                tool_name: "read".to_string(),
                content: vec![mehh_ai::ToolResultContentBlock::Text(TextContent {
                    text: "file body".to_string(),
                    text_signature: None,
                })],
                details: None,
                is_error: false,
                duration_ms: None,
                usage: None,
                timestamp: now_ms(),
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "tc_3".to_string(),
                tool_name: String::new(),
                content: vec![mehh_ai::ToolResultContentBlock::Text(TextContent {
                    text: "unnamed failure".to_string(),
                    text_signature: None,
                })],
                details: None,
                is_error: true,
                duration_ms: None,
                usage: None,
                timestamp: now_ms(),
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "tc_4".to_string(),
                tool_name: String::new(),
                content: vec![mehh_ai::ToolResultContentBlock::Text(TextContent {
                    text: "unnamed ok".to_string(),
                    text_signature: None,
                })],
                details: None,
                is_error: false,
                duration_ms: None,
                usage: None,
                timestamp: now_ms(),
            }),
        ];

        let serialized = serialize_conversation(&messages);
        assert!(
            serialized.contains("[Tool result (bash, ERROR)]: exit code 1"),
            "missing bash error marker: {serialized}"
        );
        assert!(
            serialized.contains("[Tool result (read)]: file body"),
            "missing read tool name marker: {serialized}"
        );
        assert!(
            serialized.contains("[Tool result (ERROR)]: unnamed failure"),
            "missing empty-name error marker: {serialized}"
        );
        assert!(
            serialized.contains("[Tool result]: unnamed ok"),
            "missing empty-name ok marker: {serialized}"
        );

        let tool_call_line = serialized
            .lines()
            .find(|l| l.starts_with("[Assistant tool calls]: "))
            .expect("tool call line must be present");
        let z_count = tool_call_line.chars().filter(|&c| c == 'z').count();
        assert!(
            z_count <= TOOL_CALL_TOTAL_ARGS_MAX_CHARS,
            "total arg payload across 5x800-char args must be capped <= {}, got {z_count}: {tool_call_line}",
            TOOL_CALL_TOTAL_ARGS_MAX_CHARS
        );
        assert!(
            tool_call_line.chars().count() <= TOOL_CALL_TOTAL_ARGS_MAX_CHARS + 150,
            "total tool call line should remain tightly bounded, got {} chars: {tool_call_line}",
            tool_call_line.chars().count()
        );
        assert!(
            tool_call_line.contains("truncated"),
            "capped tool call args must emit truncation notice: {tool_call_line}"
        );
    }

    #[test]
    fn compaction_preparation_deserializes_legacy_json_with_turn_prefix_messages() {
        let legacy_json = serde_json::json!({
            "first_kept_entry_id": "kept_1",
            "messages_to_summarize": [],
            "turn_prefix_messages": [],
            "tokens_before": 1234,
            "previous_summary": null,
            "read_files": ["src/lib.rs"],
            "modified_files": []
        });
        let prep: CompactionPreparation = serde_json::from_value(legacy_json)
            .expect("legacy CompactionPreparation JSON with turn_prefix_messages must deserialize");
        assert_eq!(prep.first_kept_entry_id, "kept_1");
        assert_eq!(prep.tokens_before, 1234);
        assert_eq!(prep.read_files, vec!["src/lib.rs"]);
    }

    #[tokio::test]
    async fn compact_with_provider_sets_bounded_max_tokens() {
        for (model_max, expected_max) in [(16_384u64, 4_096u64), (2_048, 2_048), (256, 256), (0, 1_024)] {
            let mut model = make_test_model();
            model.max_tokens = model_max;
            let prep = CompactionPreparation {
                first_kept_entry_id: "e2".to_string(),
                messages_to_summarize: vec![Message::User(UserMessage {
                    content: UserContent::Text("summarize me".to_string()),
                    timestamp: now_ms(),
                })],
                tokens_before: 100,
                previous_summary: None,
                read_files: Vec::new(),
                modified_files: Vec::new(),
            };
            let faux = FauxProvider::with_responses(vec![mehh_ai::faux_assistant_message(
                "## Goal\nSummary.",
            )]);
            compact_with_provider(&prep, &model, &faux, None, None, CancellationToken::new())
                .await
                .unwrap();
            let reqs = faux.recorded_requests();
            assert_eq!(
                reqs[0].options.max_tokens,
                Some(expected_max),
                "expected bounded max_tokens={expected_max} for model.max_tokens={model_max}"
            );
        }
    }

    #[test]
    fn w2_2b_epoch_masking_stale_read_only_on_non_error_mutation_and_4k_gate() {
        use mehh_ai::{ImageContent, ToolCall, ToolResultMessage};

        let mk_ast_tc = |id: &str, parent: &str, tc_id: &str, name: &str, args: serde_json::Value| {
            let mut ast = mehh_ai::faux_assistant_message("");
            ast.content = vec![AssistantContentBlock::ToolCall(ToolCall {
                id: tc_id.to_string(),
                name: name.to_string(),
                arguments: args.as_object().cloned().unwrap_or_default(),
                arguments_error: None,
                thought_signature: None,
            })];
            SessionEntry {
                id: id.to_string(),
                parent_id: Some(parent.to_string()),
                timestamp: "2026-12-13T10:00:00.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::Assistant(ast),
                },
            }
        };
        let mk_tr_img = |id: &str, parent: &str, tc_id: &str, name: &str, text: &str, err: bool, img: bool| {
            let mut content = vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
                text: text.to_string(),
                text_signature: None,
            })];
            if img {
                content.push(mehh_ai::ToolResultContentBlock::Image(ImageContent {
                    data: "aGVsbG8=".to_string(),
                    mime_type: "image/png".to_string(),
                }));
            }
            SessionEntry {
                id: id.to_string(),
                parent_id: Some(parent.to_string()),
                timestamp: "2026-12-13T10:00:01.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::ToolResult(ToolResultMessage {
                        tool_call_id: tc_id.to_string(),
                        tool_name: name.to_string(),
                        content,
                        details: None,
                        is_error: err,
                        timestamp: now_ms(),
                        duration_ms: None,
                        usage: None,
                    }),
                },
            }
        };

        // Case 1: Only a failed edit follows the read + savings below 4,000 tokens -> no edits planned.
        let mut small_entries = vec![
            SessionEntry {
                id: "u1".into(),
                parent_id: None,
                timestamp: "2026-12-13T10:00:00.000Z".into(),
                kind: SessionEntryKind::Message {
                    message: Message::User(UserMessage {
                        content: UserContent::Text("check".into()),
                        timestamp: now_ms(),
                    }),
                },
            },
            mk_ast_tc("a1", "u1", "c_read_fail", "read", serde_json::json!({ "path": "src/a.rs" })),
            mk_tr_img("t1", "a1", "c_read_fail", "read", &"x".repeat(2000), false, false),
            mk_ast_tc("a2", "t1", "c_edit_err", "edit", serde_json::json!({ "path": "src/a.rs" })),
            mk_tr_img("t2", "a2", "c_edit_err", "edit", "failed", true, false),
        ];
        let refs_small: Vec<&SessionEntry> = small_entries.iter().collect();
        assert!(
            plan_epoch_observation_masking(&refs_small).is_empty(),
            "failed edit + <4k token savings must not trigger masking"
        );

        // Case 2: Large stale read (>= 16,000 bytes -> >= 4,000 tokens) + successful edit, plus 5 turns so t_old_bulky is outside last 4 turns and t_recent_bulky is inside last 4 turns.
        let big_read_text = format!(
            "{}\n\n<working_checklist>\n- [ ] active step\n</working_checklist>",
            "line_a\n".repeat(3000)
        );
        small_entries[2] = mk_tr_img("t1", "a1", "c_read_fail", "read", &big_read_text, false, true);
        // Replace error edit with successful edit on src/a.rs
        small_entries[4] = mk_tr_img("t2", "a2", "c_edit_err", "edit", "ok", false, false);
        small_entries.push(mk_ast_tc("a3", "t2", "c_bash_old", "bash", serde_json::json!({ "command": "ls" })));
        small_entries.push(mk_tr_img("t3", "a3", "c_bash_old", "bash", &"b\n".repeat(1200), false, false));
        small_entries.push(mk_ast_tc("a4", "t3", "c_bash_4", "bash", serde_json::json!({ "command": "pwd" })));
        small_entries.push(mk_tr_img("t4", "a4", "c_bash_4", "bash", &"r\n".repeat(1200), false, false));
        small_entries.push(mk_ast_tc("a5", "t4", "c_bash_5", "bash", serde_json::json!({ "command": "date" })));
        small_entries.push(mk_tr_img("t5", "a5", "c_bash_5", "bash", "ok", false, false));
        small_entries.push(mk_ast_tc("a6", "t5", "c_bash_6", "bash", serde_json::json!({ "command": "id" })));
        small_entries.push(mk_tr_img("t6", "a6", "c_bash_6", "bash", "ok", false, false));
        small_entries.push(mk_ast_tc("a7", "t6", "c_bash_7", "bash", serde_json::json!({ "command": "who" })));
        small_entries.push(mk_tr_img("t7", "a7", "c_bash_7", "bash", "ok", false, false));

        let refs: Vec<&SessionEntry> = small_entries.iter().collect();
        let planned = plan_epoch_observation_masking(&refs);
        let ids: Vec<&str> = planned.iter().map(|p| p.target_id.as_str()).collect();
        assert!(ids.contains(&"t1"), "stale read with >=4k savings must be masked: {ids:?}");
        assert!(ids.contains(&"t3"), "old bulky output before last 4 assistant turns must be masked: {ids:?}");
        assert!(!ids.contains(&"t4"), "recent bulky output within last 4 assistant turns must stay protected: {ids:?}");

        let t1_edit = planned.iter().find(|p| p.target_id == "t1").unwrap();
        let t1_blocks = t1_edit.replacement.to_tool_result_content();
        assert!(matches!(t1_blocks.get(1), Some(mehh_ai::ToolResultContentBlock::Image(_))));
        let mehh_ai::ToolResultContentBlock::Text(t1_txt) = &t1_blocks[0] else {
            panic!("expected text block");
        };
        assert!(t1_txt.text.starts_with("[stale read masked: src/a.rs"));
        assert!(t1_txt.text.contains("<working_checklist>\n- [ ] active step\n</working_checklist>"));

        // Re-running after applying those ContextEdit entries must be idempotent (empty).
        for ep in planned {
            let next_id = format!("ce_{}", ep.target_id);
            let parent_id = small_entries.last().unwrap().id.clone();
            small_entries.push(SessionEntry {
                id: next_id,
                parent_id: Some(parent_id),
                timestamp: "2026-12-13T10:01:00.000Z".into(),
                kind: SessionEntryKind::ContextEdit {
                    target_id: ep.target_id,
                    replacement: Some(crate::session::ContextEditReplacement {
                        content: ep.replacement,
                    }),
                },
            });
        }
        let refs_after: Vec<&SessionEntry> = small_entries.iter().collect();
        assert!(
            plan_epoch_observation_masking(&refs_after).is_empty(),
            "epoch observation masking must be idempotent"
        );
    }

    #[test]
    fn epoch_masking_invalidates_dot_slash_reads_and_undo_edit_last_tx() {
        let mk_ast_tc = |id: &str, parent: &str, call_id: &str, name: &str, args: serde_json::Value| SessionEntry {
            id: id.to_string(),
            parent_id: Some(parent.to_string()),
            timestamp: "2026-12-13T10:00:00.000Z".into(),
            kind: SessionEntryKind::Message {
                message: Message::Assistant(AssistantMessage {
                    content: vec![AssistantContentBlock::ToolCall(ToolCall {
                        id: call_id.to_string(),
                        name: name.to_string(),
                        arguments: args.as_object().cloned().unwrap_or_default(),
                        arguments_error: None,
                        thought_signature: None,
                    })],
                    api: "faux".into(),
                    provider: "faux".into(),
                    model: "faux".into(),
                    response_id: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    error_message: None,
                    timestamp: now_ms(),
                }),
            },
        };
        let mk_tr = |id: &str, parent: &str, call_id: &str, name: &str, text: &str, details: Option<serde_json::Value>| SessionEntry {
            id: id.to_string(),
            parent_id: Some(parent.to_string()),
            timestamp: "2026-12-13T10:00:01.000Z".into(),
            kind: SessionEntryKind::Message {
                message: Message::ToolResult(ToolResultMessage {
                    tool_call_id: call_id.to_string(),
                    tool_name: name.to_string(),
                    content: vec![mehh_ai::ToolResultContentBlock::Text(TextContent {
                        text: text.to_string(),
                        text_signature: None,
                    })],
                    details,
                    is_error: false,
                    duration_ms: None,
                    usage: None,
                    timestamp: now_ms(),
                }),
            },
        };

        let big_read = "line\n".repeat(4000); // > 16KB -> >4k tokens alone
        let entries = vec![
            SessionEntry {
                id: "u1".into(),
                parent_id: None,
                timestamp: "2026-12-13T09:59:00.000Z".into(),
                kind: SessionEntryKind::Message {
                    message: Message::User(UserMessage {
                        content: UserContent::Text("check src/a.rs".into()),
                        timestamp: now_ms(),
                    }),
                },
            },
            mk_ast_tc("a1", "u1", "c_read", "read", serde_json::json!({ "path": "./src/a.rs" })),
            mk_tr("t1", "a1", "c_read", "read", &big_read, None),
            mk_ast_tc("a2", "t1", "c_undo", "undo_edit", serde_json::json!({ "scope": "last_tx" })),
            mk_tr(
                "t2",
                "a2",
                "c_undo",
                "undo_edit",
                "reverted",
                Some(serde_json::json!({ "files": [{ "op": "update", "path": "src/a.rs" }] })),
            ),
            // Keep 4 recent assistant turns after a2 so t1 sits past bulky_cutoff too,
            // wait: keep only 1 more turn so if t1 were NOT stale it stays within last 4 turns!
            mk_ast_tc("a3", "t2", "c_pwd", "bash", serde_json::json!({ "command": "pwd" })),
            mk_tr("t3", "a3", "c_pwd", "bash", "ok", None),
        ];
        let refs: Vec<&SessionEntry> = entries.iter().collect();
        let planned = plan_epoch_observation_masking(&refs);
        let t1_edit = planned
            .iter()
            .find(|p| p.target_id == "t1")
            .expect("stale read('./src/a.rs') invalidated by undo_edit must be masked even within last 4 turns");
        let blocks = t1_edit.replacement.to_tool_result_content();
        let mehh_ai::ToolResultContentBlock::Text(t) = &blocks[0] else {
            panic!("expected text block");
        };
        assert!(
            t.text.starts_with("[stale read masked: src/a.rs"),
            "expected stale read notice for src/a.rs, got: {}",
            t.text
        );
    }

    #[test]
    fn prepare_compaction_cleans_orphaned_tool_calls_hidden_by_context_edit() {
        let mk_tc = |id: &str, name: &str| {
            AssistantContentBlock::ToolCall(ToolCall {
                id: id.to_string(),
                name: name.to_string(),
                arguments: serde_json::json!({ "path": "src/x.rs" })
                    .as_object()
                    .unwrap()
                    .clone(),
                arguments_error: None,
                thought_signature: None,
            })
        };
        let mk_tr = |id: &str, parent: &str, call_id: &str| SessionEntry {
            id: id.to_string(),
            parent_id: Some(parent.to_string()),
            timestamp: "2026-12-13T10:00:01.000Z".into(),
            kind: SessionEntryKind::Message {
                message: Message::ToolResult(ToolResultMessage {
                    tool_call_id: call_id.to_string(),
                    tool_name: "read".into(),
                    content: vec![mehh_ai::ToolResultContentBlock::Text(TextContent {
                        text: "ok".into(),
                        text_signature: None,
                    })],
                    details: None,
                    is_error: false,
                    duration_ms: None,
                    usage: None,
                    timestamp: now_ms(),
                }),
            },
        };

        let entries = vec![
            SessionEntry {
                id: "u1".into(),
                parent_id: None,
                timestamp: "2026-12-13T10:00:00.000Z".into(),
                kind: SessionEntryKind::Message {
                    message: Message::User(UserMessage {
                        content: UserContent::Text("x ".repeat(200)),
                        timestamp: now_ms(),
                    }),
                },
            },
            SessionEntry {
                id: "a1".into(),
                parent_id: Some("u1".into()),
                timestamp: "2026-12-13T10:00:00.500Z".into(),
                kind: SessionEntryKind::Message {
                    message: Message::Assistant(AssistantMessage {
                        content: vec![mk_tc("c_orphan", "read"), mk_tc("c_ok", "read")],
                        api: "faux".into(),
                        provider: "faux".into(),
                        model: "faux".into(),
                        response_id: None,
                        usage: Usage::default(),
                        stop_reason: StopReason::ToolUse,
                        error_message: None,
                        timestamp: now_ms(),
                    }),
                },
            },
            mk_tr("t_orphan", "a1", "c_orphan"),
            mk_tr("t_ok", "t_orphan", "c_ok"),
            SessionEntry {
                id: "ce1".into(),
                parent_id: Some("t_ok".into()),
                timestamp: "2026-12-13T10:00:02.000Z".into(),
                kind: SessionEntryKind::ContextEdit {
                    target_id: "t_orphan".into(),
                    replacement: None,
                },
            },
            SessionEntry {
                id: "u2".into(),
                parent_id: Some("ce1".into()),
                timestamp: "2026-12-13T10:00:03.000Z".into(),
                kind: SessionEntryKind::Message {
                    message: Message::User(UserMessage {
                        content: UserContent::Text("keep tail".into()),
                        timestamp: now_ms(),
                    }),
                },
            },
        ];

        let prep = prepare_compaction(&entries, 10).expect("prep");
        let call_ids: Vec<String> = prep
            .messages_to_summarize
            .iter()
            .filter_map(|m| match m {
                Message::Assistant(a) => Some(
                    a.content
                        .iter()
                        .filter_map(|b| match b {
                            AssistantContentBlock::ToolCall(tc) => Some(tc.id.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .flatten()
            .collect();
        assert!(
            !call_ids.contains(&"c_orphan".to_string()),
            "orphaned ToolCall whose ToolResult was removed by ContextEdit must be stripped: {call_ids:?}"
        );
        assert!(call_ids.contains(&"c_ok".to_string()));
    }

    #[test]
    fn collect_read_and_modified_files_ignores_uncompleted_tool_calls() {
        let mk_tc = |id: &str, name: &str, path: &str| {
            AssistantContentBlock::ToolCall(ToolCall {
                id: id.to_string(),
                name: name.to_string(),
                arguments: serde_json::json!({ "path": path }).as_object().unwrap().clone(),
                arguments_error: None,
                thought_signature: None,
            })
        };
        let msgs = vec![
            Message::Assistant(AssistantMessage {
                content: vec![
                    mk_tc("c_read_ok", "read", "ok.rs"),
                    mk_tc("c_read_orphan", "read", "aborted_read.rs"),
                    mk_tc("c_write_orphan", "write", "aborted_write.rs"),
                    mk_tc("c_edit_err", "edit", "failed_edit.rs"),
                ],
                api: "faux".into(),
                provider: "faux".into(),
                model: "faux".into(),
                response_id: None,
                usage: Usage::default(),
                stop_reason: StopReason::ToolUse,
                error_message: None,
                timestamp: now_ms(),
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "c_read_ok".into(),
                tool_name: "read".into(),
                content: vec![],
                details: None,
                is_error: false,
                duration_ms: None,
                usage: None,
                timestamp: now_ms(),
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "c_edit_err".into(),
                tool_name: "edit".into(),
                content: vec![],
                details: None,
                is_error: true,
                duration_ms: None,
                usage: None,
                timestamp: now_ms(),
            }),
        ];
        let (reads, mods) = collect_read_and_modified_files(&msgs);
        assert_eq!(reads, vec!["ok.rs".to_string()]);
        assert!(mods.is_empty(), "uncompleted/errored mutations must not be recorded: {mods:?}");
    }

    #[test]
    fn compaction_settings_tiny_window_keeps_sum_within_window() {
        for cw in [1u64, 4, 1000, 3000] {
            let s = CompactionSettings::for_context_window(cw, true);
            assert!(
                s.reserve_tokens.saturating_add(s.keep_recent_tokens) <= cw as usize,
                "cw={cw}: reserve={} + keep={} > cw",
                s.reserve_tokens,
                s.keep_recent_tokens
            );
        }
    }

    #[tokio::test]
    async fn dc_compact_with_provider_handoff_preserves_state_under_long_instructions_and_upserts_headings() {
        let model = mehh_ai::faux_standard_model();
        let long_custom = "C".repeat(5_000);
        let handoff = "## Rejected Hypotheses\n- stale endpoint /v1\n\n## Verification Status\n- Level 1 toolchain check: Passed\n- Direct tests: Failed\n- Unverified code edits: Pending";
        // Fake provider returns ONLY one heading plus a stale Verification Status guess and secret.
        let faux = FauxProvider::with_responses(vec![mehh_ai::faux_assistant_message(
            "## Goal\nFix API\n\n## Rejected Hypotheses\n- extra llm hypothesis DATABASE_PASSWORD=supersecret99\n\n## Verification Status\n- Direct tests: Unknown",
        )]);
        let prep = CompactionPreparation {
            first_kept_entry_id: "e1".to_string(),
            messages_to_summarize: vec![Message::User(mehh_ai::UserMessage {
                content: mehh_ai::UserContent::Text("hello".into()),
                timestamp: 1,
            })],
            tokens_before: 100,
            previous_summary: None,
            read_files: vec!["src/lib.rs".to_string()],
            modified_files: vec!["src/main.rs".to_string()],
        };
        let out = compact_with_provider_with_handoff(
            &prep,
            &model,
            &faux,
            None,
            Some(&long_custom),
            Some(handoff),
            true,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let reqs = faux.recorded_requests();
        assert_eq!(reqs.len(), 1);
        let prompt = match &reqs[0].context.messages[0] {
            Message::User(u) => u.content.text(),
            _ => panic!("expected user prompt"),
        };
        assert!(prompt.contains("## Rejected Hypotheses") && prompt.contains("## Verification Status"));
        assert!(
            prompt.contains("<verified-task-state>") && prompt.contains("Direct tests: Failed"),
            "long custom_instructions must not starve <verified-task-state>: {prompt}"
        );
        assert_eq!(out.matches("## Rejected Hypotheses").count(), 1, "{out}");
        assert_eq!(out.matches("## Verification Status").count(), 1, "{out}");
        assert!(out.contains("stale endpoint /v1"), "{out}");
        assert!(out.contains("extra llm hypothesis"), "{out}");
        assert!(!out.contains("supersecret99"), "{out}");
        assert!(out.contains("Direct tests: Failed"), "{out}");
        assert!(!out.contains("Direct tests: Unknown"), "{out}");
        let ver_idx = out.find("## Verification Status").unwrap();
        let read_idx = out.find("<read-files>").unwrap();
        assert!(ver_idx < read_idx, "sections must precede <read-files>/<modified-files>: {out}");
    }
}
