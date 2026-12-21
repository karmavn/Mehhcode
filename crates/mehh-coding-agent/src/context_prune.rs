//! Hybrid model-initiated context pruning (`context_prune`) state and tool.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use mehh_ai::{lock_recover, Message, TextContent, ToolResultContentBlock};
use serde_json::json;
use tokio_util::sync::CancellationToken;

const MAX_PRUNE_SUMMARY_CHARS: usize = 400;
const INSPECT_MIN_CHARS_PREFERRED: usize = 200;

/// Compact metadata describing a tool result visible in the active conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrunableToolResultSummary {
    pub tool_call_id: String,
    pub tool_name: String,
    pub size_chars: usize,
    pub size_bytes: usize,
    pub first_line_preview: String,
    pub already_pruned: bool,
}

/// Queued prune operation waiting for immediate in-memory application and/or
/// end-of-turn persistence as a `SessionEntryKind::ContextEdit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingContextPrune {
    pub tool_call_id: String,
    pub summary: String,
    pub original_bytes: usize,
}

/// Session-scoped state shared between [`ContextPruneTool`] and `AgentSession`.
#[derive(Debug, Default)]
pub struct ContextPruneState {
    pub live_tool_results: Vec<PrunableToolResultSummary>,
    pub pending_in_memory: Vec<PendingContextPrune>,
    pub pending_to_persist: Vec<PendingContextPrune>,
    #[cfg(test)]
    pub live_builds: usize,
}

fn clip_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}

pub(crate) fn is_already_pruned_or_masked_text(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("[pruned by context_prune:")
        || trimmed.starts_with("[masked ")
        || trimmed.starts_with("[stale read masked:")
}

pub(crate) fn total_text_bytes(blocks: &[ToolResultContentBlock]) -> usize {
    blocks
        .iter()
        .filter_map(|b| match b {
            ToolResultContentBlock::Text(t) => Some(t.text.len()),
            ToolResultContentBlock::Image(_) => None,
        })
        .sum()
}

/// Extracts trailing system-generated `<working_checklist>...</working_checklist>` blocks
/// from the last non-empty text block so pruning/masking preserves live MOIM checklists.
pub(crate) fn extract_trailing_generated_moim(blocks: &[ToolResultContentBlock]) -> Option<String> {
    for b in blocks.iter().rev() {
        if let ToolResultContentBlock::Text(t) = b {
            if t.text.trim().is_empty() {
                continue;
            }
            let spans = crate::todo::trailing_generated_moim_spans(&t.text);
            if !spans.is_empty() {
                let start = spans[0].0;
                let end = spans[spans.len() - 1].1;
                return Some(t.text[start..end].to_string());
            }
            break;
        }
    }
    None
}

/// Replaces text blocks in a `ToolResult` with `replacement_stub` while preserving all
/// `Image` blocks and any trailing system-generated `<working_checklist>` block.
/// Returns `(updated_blocks, raw_text_bytes, sent_text_bytes)`.
pub(crate) fn replace_tool_result_text_preserving_images_and_moim(
    blocks: &[ToolResultContentBlock],
    replacement_stub: &str,
) -> (Vec<ToolResultContentBlock>, usize, usize) {
    let raw_bytes = total_text_bytes(blocks);
    let moim_suffix = extract_trailing_generated_moim(blocks);

    let mut new_text = replacement_stub.to_string();
    if let Some(moim) = moim_suffix {
        if !new_text.is_empty() {
            new_text.push_str("\n\n");
        }
        new_text.push_str(&moim);
    }
    let sent_bytes = new_text.len();

    let mut updated = Vec::with_capacity(blocks.len());
    updated.push(ToolResultContentBlock::Text(TextContent {
        text: new_text,
        text_signature: None,
    }));
    for block in blocks {
        if matches!(block, ToolResultContentBlock::Image(_)) {
            updated.push(block.clone());
        }
    }
    (updated, raw_bytes, sent_bytes)
}

pub(crate) fn first_line_preview(blocks: &[ToolResultContentBlock], max_chars: usize) -> String {
    for block in blocks {
        if let ToolResultContentBlock::Text(t) = block {
            if let Some(line) = t
                .text
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && !crate::todo::is_generated_checklist_block(l))
            {
                let clean: String = line
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect();
                return clip_chars(&clean, max_chars);
            }
        }
    }
    String::new()
}

pub(crate) fn prune_stub(summary: &str) -> String {
    format!("[pruned by context_prune: {}]", summary.trim())
}

impl ContextPruneState {
    pub fn clear_all(&mut self) {
        self.live_tool_results.clear();
        self.pending_in_memory.clear();
        self.pending_to_persist.clear();
    }

    pub fn has_pending_in_memory(&self) -> bool {
        !self.pending_in_memory.is_empty()
    }

    pub fn clear_pending_queues(&mut self) {
        self.pending_in_memory.clear();
        self.pending_to_persist.clear();
    }

    /// Atomically clears `pending_in_memory` and drains `pending_to_persist` once
    /// messages have been committed to disk, preventing continuation turns from
    /// re-applying already persisted edits.
    pub fn clear_in_memory_and_take_to_persist(&mut self) -> Vec<PendingContextPrune> {
        self.pending_in_memory.clear();
        std::mem::take(&mut self.pending_to_persist)
    }

    /// Rebuilds `live_tool_results` from the current `AgentContext::messages`.
    pub fn refresh_live_from_messages(&mut self, messages: &[Message]) {
        #[cfg(test)]
        {
            self.live_builds = self.live_builds.saturating_add(1);
        }
        self.live_tool_results.clear();
        for msg in messages {
            let Message::ToolResult(tr) = msg else {
                continue;
            };
            if tr.tool_name == "context_prune" {
                continue;
            }
            let size_chars: usize = tr
                .content
                .iter()
                .filter_map(|b| match b {
                    ToolResultContentBlock::Text(t) => Some(t.text.chars().count()),
                    ToolResultContentBlock::Image(_) => None,
                })
                .sum();
            let size_bytes = total_text_bytes(&tr.content);
            let already_pruned = tr.content.iter().any(|b| match b {
                ToolResultContentBlock::Text(t) => is_already_pruned_or_masked_text(&t.text),
                ToolResultContentBlock::Image(_) => false,
            });
            self.live_tool_results.push(PrunableToolResultSummary {
                tool_call_id: tr.tool_call_id.clone(),
                tool_name: tr.tool_name.clone(),
                size_chars,
                size_bytes,
                first_line_preview: first_line_preview(&tr.content, 100),
                already_pruned,
            });
        }
    }

    /// Applies queued `pending_in_memory` prunes directly onto `messages` in memory.
    /// Returns `(changed, raw_bytes_total, sent_bytes_total)`.
    pub fn apply_pending_in_memory(&self, messages: &mut [Message]) -> (bool, usize, usize) {
        if self.pending_in_memory.is_empty() {
            return (false, 0, 0);
        }
        let mut changed = false;
        let mut total_raw = 0usize;
        let mut total_sent = 0usize;

        for pending in &self.pending_in_memory {
            for msg in messages.iter_mut() {
                let Message::ToolResult(tr) = msg else {
                    continue;
                };
                if tr.tool_call_id != pending.tool_call_id {
                    continue;
                }
                let stub = prune_stub(&pending.summary);
                let already_exact = tr.content.iter().any(|b| match b {
                    ToolResultContentBlock::Text(t) => t.text.starts_with(&stub),
                    ToolResultContentBlock::Image(_) => false,
                });
                if already_exact {
                    continue;
                }
                let (next_blocks, raw, sent) =
                    replace_tool_result_text_preserving_images_and_moim(&tr.content, &stub);
                if next_blocks != tr.content {
                    tr.content = next_blocks;
                    changed = true;
                    total_raw = total_raw.saturating_add(raw);
                    total_sent = total_sent.saturating_add(sent);
                }
            }
        }
        (changed, total_raw, total_sent)
    }

    fn enqueue_prune(&mut self, item: PendingContextPrune) {
        self.pending_in_memory
            .retain(|p| p.tool_call_id != item.tool_call_id);
        self.pending_to_persist
            .retain(|p| p.tool_call_id != item.tool_call_id);
        self.pending_in_memory.push(item.clone());
        self.pending_to_persist.push(item);
    }
}

/// Hybrid tool letting the model inspect bulky in-flight tool outputs and replace
/// obsolete ones with concise summaries (applied immediately and persisted as `ContextEdit`).
#[derive(Debug, Clone)]
pub struct ContextPruneTool {
    state: Arc<Mutex<ContextPruneState>>,
}

impl ContextPruneTool {
    pub fn new(state: Arc<Mutex<ContextPruneState>>) -> Self {
        Self { state }
    }
}

#[async_trait]
impl AgentTool for ContextPruneTool {
    fn name(&self) -> &str {
        "context_prune"
    }

    fn description(&self) -> &str {
        "Inspect live tool outputs (`action: \"inspect\"`) and prune obsolete verbose outputs (`action: \"prune\"`, `targets: [{ tool_call_id, summary }]`) while preserving essential conclusions."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["inspect", "prune"],
                    "description": "Whether to list prunable tool outputs ('inspect') or replace selected ones with concise summaries ('prune')."
                },
                "targets": {
                    "type": "array",
                    "description": "Required when action='prune': tool outputs to summarize and compress.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "tool_call_id": {
                                "type": "string",
                                "description": "The tool_call_id reported by action='inspect'."
                            },
                            "summary": {
                                "type": "string",
                                "description": "Concise factual summary replacing the bulky tool output."
                            }
                        },
                        "required": ["tool_call_id", "summary"]
                    }
                }
            },
            "required": ["action"]
        })
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Sequential
    }

    fn is_read_only(&self) -> Option<bool> {
        Some(false)
    }

    fn is_safe_for_auto_approve(
        &self,
        _args: &serde_json::Map<String, serde_json::Value>,
    ) -> Option<bool> {
        Some(true)
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Map<String, serde_json::Value>,
        cancel: CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if cancel.is_cancelled() {
            return Err("Tool execution cancelled".to_string());
        }

        let action = params
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing required parameter 'action' ('inspect' or 'prune')".to_string())?;

        match action {
            "inspect" => {
                let guard = lock_recover(&self.state);
                let mut candidates: Vec<&PrunableToolResultSummary> = guard
                    .live_tool_results
                    .iter()
                    .filter(|s| s.size_chars >= INSPECT_MIN_CHARS_PREFERRED)
                    .collect();
                if candidates.is_empty() {
                    candidates = guard.live_tool_results.iter().collect();
                }
                candidates.sort_by_key(|a| std::cmp::Reverse(a.size_chars));

                if candidates.is_empty() {
                    return Ok(AgentToolResult::text("No live tool outputs available to prune."));
                }

                let mut out = format!("Prunable tool outputs ({}):\n", candidates.len());
                for item in &candidates {
                    let status = if item.already_pruned { " [pruned]" } else { "" };
                    let preview = if item.first_line_preview.is_empty() {
                        String::new()
                    } else {
                        format!(" | {}", item.first_line_preview)
                    };
                    out.push_str(&format!(
                        "- id={} tool={} chars={}{}{}\n",
                        item.tool_call_id, item.tool_name, item.size_chars, status, preview
                    ));
                }
                Ok(AgentToolResult {
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: out,
                        text_signature: None,
                    })],
                    details: Some(json!({ "count": candidates.len() })),
                    ..Default::default()
                })
            }
            "prune" => {
                let targets = params
                    .get("targets")
                    .and_then(|v| v.as_array())
                    .filter(|arr| !arr.is_empty())
                    .ok_or_else(|| {
                        "Parameter 'targets' must be a non-empty array of { tool_call_id, summary }".to_string()
                    })?;

                let mut guard = lock_recover(&self.state);
                let mut staged = Vec::with_capacity(targets.len());
                let mut total_raw_bytes = 0usize;

                for (idx, item) in targets.iter().enumerate() {
                    let obj = item
                        .as_object()
                        .ok_or_else(|| format!("targets[{idx}] must be an object"))?;
                    let tc_id = obj
                        .get("tool_call_id")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| format!("targets[{idx}].tool_call_id must be a non-empty string"))?;
                    let raw_summary = obj
                        .get("summary")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| format!("targets[{idx}].summary must be a non-empty string"))?;

                    let live = guard
                        .live_tool_results
                        .iter()
                        .find(|s| s.tool_call_id == tc_id)
                        .ok_or_else(|| {
                            format!(
                                "Unknown tool_call_id '{tc_id}' in targets[{idx}]. Call context_prune(action=\"inspect\") first."
                            )
                        })?;

                    let clipped_summary = clip_chars(raw_summary, MAX_PRUNE_SUMMARY_CHARS);
                    total_raw_bytes = total_raw_bytes.saturating_add(live.size_bytes);
                    staged.push(PendingContextPrune {
                        tool_call_id: tc_id.to_string(),
                        summary: clipped_summary,
                        original_bytes: live.size_bytes,
                    });
                }

                let queued = staged.len();
                for item in staged {
                    guard.enqueue_prune(item);
                }

                Ok(AgentToolResult {
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: format!(
                            "Queued {queued} tool output(s) (~{total_raw_bytes} bytes) for pruning on next request and session persistence."
                        ),
                        text_signature: None,
                    })],
                    details: Some(json!({
                        "queued": queued,
                        "originalBytes": total_raw_bytes
                    })),
                    ..Default::default()
                })
            }
            other => Err(format!(
                "Invalid action '{other}' for context_prune; expected 'inspect' or 'prune'."
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mehh_ai::{now_ms, ImageContent, ToolResultMessage};

    fn make_tool_result_msg(id: &str, name: &str, text: &str, with_image: bool) -> Message {
        let mut content = vec![ToolResultContentBlock::Text(TextContent {
            text: text.to_string(),
            text_signature: None,
        })];
        if with_image {
            content.push(ToolResultContentBlock::Image(ImageContent {
                data: "iVBOR==".to_string(),
                mime_type: "image/png".to_string(),
            }));
        }
        Message::ToolResult(ToolResultMessage {
            tool_call_id: id.to_string(),
            tool_name: name.to_string(),
            content,
            details: None,
            is_error: false,
            timestamp: now_ms(),
            duration_ms: None,
            usage: None,
        })
    }

    #[tokio::test]
    async fn inspect_and_prune_preserve_images_and_working_checklist() {
        let state = Arc::new(Mutex::new(ContextPruneState::default()));
        let big_output = format!(
            "{}\n\n<working_checklist>\n- [ ] keep this\n</working_checklist>",
            "verbose log line\n".repeat(40)
        );
        let mut msgs = vec![
            make_tool_result_msg("tc1", "bash", &big_output, true),
            make_tool_result_msg("tc2", "read", "short", false),
        ];

        {
            let mut g = lock_recover(&state);
            g.refresh_live_from_messages(&msgs);
            assert_eq!(g.live_tool_results.len(), 2);
        }

        let tool = ContextPruneTool::new(state.clone());
        assert_eq!(tool.is_read_only(), Some(false));
        assert_eq!(tool.is_safe_for_auto_approve(&serde_json::Map::new()), Some(true));

        let inspect_res = tool
            .execute(
                "cp1",
                json!({ "action": "inspect" }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        let inspect_txt = match &inspect_res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!("expected text"),
        };
        assert!(inspect_txt.contains("id=tc1"), "got: {inspect_txt}");

        let prune_res = tool
            .execute(
                "cp2",
                json!({
                    "action": "prune",
                    "targets": [{ "tool_call_id": "tc1", "summary": "cargo test passed cleanly" }]
                })
                .as_object()
                .unwrap()
                .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        assert!(prune_res.details.unwrap()["queued"] == 1);

        let (changed, raw, sent) = lock_recover(&state).apply_pending_in_memory(&mut msgs);
        assert!(changed);
        assert!(raw > sent);

        let Message::ToolResult(tr) = &msgs[0] else {
            panic!("expected ToolResult");
        };
        assert_eq!(tr.content.len(), 2, "Image block must be preserved");
        assert!(matches!(tr.content[1], ToolResultContentBlock::Image(_)));
        let ToolResultContentBlock::Text(t) = &tr.content[0] else {
            panic!("expected text block");
        };
        assert!(t.text.starts_with("[pruned by context_prune: cargo test passed cleanly]"));
        assert!(t.text.contains("<working_checklist>\n- [ ] keep this\n</working_checklist>"));
    }

    #[tokio::test]
    async fn prune_rejects_invalid_batch_atomically_without_partial_mutation() {
        let state = Arc::new(Mutex::new(ContextPruneState::default()));
        let msgs = vec![make_tool_result_msg("tc1", "bash", &"x".repeat(512), false)];
        lock_recover(&state).refresh_live_from_messages(&msgs);

        let tool = ContextPruneTool::new(state.clone());
        let err = tool
            .execute(
                "cp_bad",
                json!({
                    "action": "prune",
                    "targets": [
                        { "tool_call_id": "tc1", "summary": "valid first entry" },
                        { "tool_call_id": "missing_tc", "summary": "invalid second entry" }
                    ]
                })
                .as_object()
                .unwrap()
                .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap_err();
        assert!(err.contains("missing_tc"), "{err}");
        let g = lock_recover(&state);
        assert!(
            g.pending_in_memory.is_empty() && g.pending_to_persist.is_empty(),
            "failed multi-target prune must not partially enqueue earlier valid targets"
        );
    }
}
