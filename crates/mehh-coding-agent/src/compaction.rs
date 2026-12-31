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

fn strip_trailing_file_block<'a>(
    text: &'a str,
    open_tag: &str,
    close_tag: &str,
) -> Option<&'a str> {
    let close_suffix = format!("\n{close_tag}");
    let before_close = text.strip_suffix(&close_suffix)?;
    let spaced_open = format!("\n\n{open_tag}\n");
    if let Some(pos) = before_close.rfind(&spaced_open) {
        let body = &before_close[pos + spaced_open.len()..];
        if !body.contains("<read-files>")
            && !body.contains("</read-files>")
            && !body.contains("<modified-files>")
            && !body.contains("</modified-files>")
        {
            return Some(&before_close[..pos]);
        }
        return None;
    }
    let bare_open = format!("{open_tag}\n");
    if let Some(body) = before_close.strip_prefix(&bare_open) {
        if !body.contains("<read-files>")
            && !body.contains("</read-files>")
            && !body.contains("<modified-files>")
            && !body.contains("</modified-files>")
        {
            return Some("");
        }
    }
    None
}

fn split_compaction_file_trailer(summary: &str) -> (&str, &str) {
    // Peel only well-formed appended `<read-files>` / `<modified-files>` trailer
    // blocks from the end so body mentions never truncate the summary.
    let mut split_at = summary.len();
    if let Some(rest) =
        strip_trailing_file_block(&summary[..split_at], "<modified-files>", "</modified-files>")
    {
        split_at = rest.len();
    }
    if let Some(rest) =
        strip_trailing_file_block(&summary[..split_at], "<read-files>", "</read-files>")
    {
        split_at = rest.len();
    }
    (&summary[..split_at], &summary[split_at..])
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
pub fn estimated_compaction_input_tokens(prep: &CompactionPreparation) -> usize {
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

    fn cap_optional_section(
        raw: Option<&str>,
        trim_whitespace: bool,
        max_chars: usize,
        max_bytes: usize,
        tag_chars: usize,
        tag_bytes: usize,
        marker: &str,
    ) -> (Option<String>, usize, usize) {
        let capped = raw
            .map(|s| if trim_whitespace { s.trim() } else { s })
            .filter(|s| !s.is_empty() && max_chars > 0 && max_bytes > 0)
            .map(|s| truncate_head_with_budgets(s, max_chars, max_bytes, marker))
            .filter(|s| !s.is_empty());
        let wrapper_chars = capped.as_ref().map_or(0, |s| tag_chars + s.chars().count());
        let wrapper_bytes = capped.as_ref().map_or(0, |s| tag_bytes + s.len());
        (capped, wrapper_chars, wrapper_bytes)
    }

    let prev_tag = "<previous-summary>\n\n</previous-summary>\n\n";
    let (prev_summary_capped, prev_wrapper_chars, prev_wrapper_bytes) = cap_optional_section(
        req.previous_summary,
        false,
        (available_chars.saturating_mul(2) / 5).saturating_sub(prev_tag.chars().count()),
        (available_bytes.saturating_mul(2) / 5).saturating_sub(prev_tag.len()),
        prev_tag.chars().count(),
        prev_tag.len(),
        PREV_TRUNC_MARKER,
    );

    const MAX_CUSTOM_INSTRUCTIONS_CHARS: usize = 4_000;
    let instr_prefix_chars = req.custom_instructions_prefix.chars().count();
    let instr_prefix_bytes = req.custom_instructions_prefix.len();
    let (instructions_capped, instr_wrapper_chars, instr_wrapper_bytes) = cap_optional_section(
        req.custom_instructions,
        true,
        MAX_CUSTOM_INSTRUCTIONS_CHARS.min((available_chars / 5).saturating_sub(instr_prefix_chars)),
        (MAX_CUSTOM_INSTRUCTIONS_CHARS.saturating_mul(3))
            .min((available_bytes / 5).saturating_sub(instr_prefix_bytes)),
        instr_prefix_chars,
        instr_prefix_bytes,
        INSTR_TRUNC_MARKER,
    );
    let instructions_text = instructions_capped.as_deref();

    const STATE_PREFIX: &str = "\n\n<verified-task-state>\n";
    const STATE_SUFFIX: &str = "\n</verified-task-state>";
    const STATE_TRUNC_MARKER: &str = "\n[... task state truncated]";
    let state_tag_chars = STATE_PREFIX.chars().count() + STATE_SUFFIX.chars().count();
    let state_tag_bytes = STATE_PREFIX.len() + STATE_SUFFIX.len();
    let (state_capped, state_wrapper_chars, state_wrapper_bytes) = cap_optional_section(
        req.verified_task_state,
        true,
        (available_chars / 5).saturating_sub(state_tag_chars),
        (available_bytes / 5).saturating_sub(state_tag_bytes),
        state_tag_chars,
        state_tag_bytes,
        STATE_TRUNC_MARKER,
    );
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
pub async fn compact_with_provider_with_handoff(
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
mod tests;
