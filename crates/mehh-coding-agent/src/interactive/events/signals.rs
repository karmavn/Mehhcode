use super::*;
use super::tasks::{start_continuation_turn, start_overflow_compaction, start_turn};

pub(super) fn format_assistant_stop_notice(msg: &mehh_ai::AssistantMessage) -> String {
    let err_text = msg
        .error_message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(match msg.stop_reason {
            StopReason::Aborted => "Aborted",
            StopReason::Refusal => "Request refused by model safety policy",
            StopReason::ContextExceeded => "Model context window exceeded",
            _ => "Provider stream error",
        });
    match msg.stop_reason {
        StopReason::Aborted => format!("Turn aborted: {err_text}"),
        StopReason::Refusal => format!("Model refused request: {err_text}"),
        StopReason::ContextExceeded => format!("Context limit exceeded: {err_text}"),
        _ => format!("Provider error: {err_text}"),
    }
}

pub(super) fn push_turn_error_once(state: &mut InteractiveState, notice: String) {
    if state.last_turn_error.as_deref() == Some(notice.as_str()) {
        return;
    }
    state.last_turn_error = Some(notice.clone());
    state.push_item(TranscriptItem::System(notice));
}

pub(in crate::interactive) fn format_tool_args_summary(
    tool_name: &str,
    args: &serde_json::Map<String, serde_json::Value>,
) -> String {
    if tool_name == "apply_patch" {
        return match mehh_tools::apply_patch::extract_patch_input(args) {
            Some(raw) => match mehh_tools::apply_patch::parse_patch(raw) {
                Ok(hunks) => {
                    let Some(first) = hunks.first() else {
                        return String::new();
                    };
                    let head = match first {
                        mehh_tools::apply_patch::PatchHunk::AddFile { path, .. }
                        | mehh_tools::apply_patch::PatchHunk::DeleteFile { path } => path.clone(),
                        mehh_tools::apply_patch::PatchHunk::UpdateFile { path, move_to, .. } => {
                            if let Some(dst) = move_to {
                                format!("{path} -> {dst}")
                            } else {
                                path.clone()
                            }
                        }
                    };
                    if hunks.len() > 1 {
                        format!("{head} (+{} more)", hunks.len() - 1)
                    } else {
                        head
                    }
                }
                Err(_) => "<invalid patch>".to_string(),
            },
            None => String::new(),
        };
    }

    if tool_name == "undo_edit" {
        let path_arg = match args.get("path") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) if !s.trim().is_empty() => Some(s.as_str()),
            Some(_) => return "<invalid undo_edit args>".to_string(),
        };
        let scope_is_last_tx = match args.get("scope") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) if s == "file" => Some(false),
            Some(serde_json::Value::String(s)) if s == "last_tx" => Some(true),
            Some(_) => return "<invalid undo_edit args>".to_string(),
        };
        let force = match args.get("force") {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::Bool(b)) => *b,
            Some(_) => return "<invalid undo_edit args>".to_string(),
        };
        return match (path_arg, scope_is_last_tx) {
            (Some(_), Some(true)) | (None, Some(false)) => "<invalid undo_edit args>".to_string(),
            (Some(p), None | Some(false)) => p.to_string(),
            (None, None | Some(true)) => {
                if force {
                    "last_tx --force".to_string()
                } else {
                    "last_tx".to_string()
                }
            }
        };
    }

    if tool_name == "context_prune" {
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("inspect");
        if action == "prune" {
            let count = args
                .get("targets")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len);
            return format!("action=prune ({count} targets)");
        }
        return format!("action={action}");
    }

    if tool_name == "session_search" {
        let mode = args
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("search");
        return match mode {
            "read" => args
                .get("session_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map_or_else(|| "mode=read".to_string(), |id| format!("read {id}")),
            "search_spill" => {
                let sf = args
                    .get("spill_file")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                match (sf.is_empty(), q.is_empty()) {
                    (false, false) => format!("search_spill {sf}: {q}"),
                    (false, true) => format!("search_spill {sf}"),
                    _ => "mode=search_spill".to_string(),
                }
            }
            "search" => args
                .get("query")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map_or_else(|| "mode=search".to_string(), |q| format!("search: {q}")),
            _ => format!("mode={mode}"),
        };
    }

    if tool_name == "memory_skill" {
        let op = args
            .get("operation")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        return match op {
            "save_memory" => {
                let action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("upsert");
                let section = args
                    .get("section")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if section.is_empty() {
                    format!("save_memory {action}")
                } else {
                    format!("save_memory {action} [{section}]")
                }
            }
            "save_skill" => {
                let scope = args
                    .get("scope")
                    .and_then(|v| v.as_str())
                    .unwrap_or("project");
                let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if name.is_empty() {
                    format!("save_skill ({scope})")
                } else {
                    format!("save_skill {scope}:{name}")
                }
            }
            _ => op.to_string(),
        };
    }

    if tool_name == "call_deferred_tool" {
        let target = args
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("");
        if let Some(inner_args) = args.get("arguments").and_then(|v| v.as_object()) {
            let inner_summary = format_tool_args_summary(target, inner_args);
            if !inner_summary.is_empty() && !target.is_empty() {
                return format!("{target} {inner_summary}");
            }
            if !inner_summary.is_empty() {
                return inner_summary;
            }
        }
        return target.to_string();
    }

    if let Some(p) = args.get("path").and_then(|v| v.as_str()) {
        p.to_string()
    } else if let Some(cmd) = args.get("command").and_then(|v| v.as_str()) {
        cmd.chars().take(40).collect::<String>()
    } else if let Some(q) = args
        .get("query")
        .or_else(|| args.get("pattern"))
        .or_else(|| args.get("url"))
        .and_then(|v| v.as_str())
    {
        q.to_string()
    } else {
        String::new()
    }
}

/// Returns the index of the trailing active `TranscriptItem::Assistant` while skipping over
/// interleaved `TranscriptItem::System` notices, but never crossing tool/subagent/user turns.
fn trailing_active_assistant_idx(items: &[TranscriptItem]) -> Option<usize> {
    for (idx, item) in items.iter().enumerate().rev() {
        match item {
            TranscriptItem::Assistant { .. } => return Some(idx),
            TranscriptItem::System(_) => continue,
            TranscriptItem::User(_)
            | TranscriptItem::ToolCall { .. }
            | TranscriptItem::Subagent { .. } => return None,
        }
    }
    None
}

/// Applies agent lifecycle and stream events to update interactive state and transcript.
pub fn apply_agent_event(state: &mut InteractiveState, event: &AgentEvent) {
    match event {
        AgentEvent::AgentStart => {
            state.is_busy = true;
        }
        AgentEvent::AgentEnd { .. } => {
            state.is_busy = false;
            state.status = None;
        }
        AgentEvent::TurnStart => {
            state.is_busy = true;
        }
        AgentEvent::TurnEnd { .. } => {}
        AgentEvent::MessageStart { message } => {
            state.is_busy = true;
            if let Message::Assistant(_) = message {
                if trailing_active_assistant_idx(&state.items).is_none() {
                    state.push_item(TranscriptItem::Assistant {
                        thinking: String::new(),
                        text: String::new(),
                    });
                }
            }
        }
        AgentEvent::MessageUpdate {
            assistant_message_event,
            ..
        } => match assistant_message_event {
            AssistantMessageEvent::TextDelta { delta, .. } => {
                record_thinking_elapsed_if_missing(state);
                if let Some(idx) = trailing_active_assistant_idx(&state.items) {
                    state.mutate_item_text_append(idx, |item| {
                        if let TranscriptItem::Assistant { text, .. } = item {
                            text.push_str(delta);
                            true
                        } else {
                            false
                        }
                    });
                } else {
                    state.push_item(TranscriptItem::Assistant {
                        thinking: String::new(),
                        text: delta.clone(),
                    });
                }
            }
            AssistantMessageEvent::ThinkingDelta { delta, .. } => {
                if let Some(idx) = trailing_active_assistant_idx(&state.items) {
                    if let Some(TranscriptItem::Assistant { thinking, .. }) = state.item_mut(idx) {
                        thinking.push_str(delta);
                    }
                } else {
                    state.push_item(TranscriptItem::Assistant {
                        thinking: delta.clone(),
                        text: String::new(),
                    });
                }
            }
            AssistantMessageEvent::ThinkingEnd { .. } => {
                record_thinking_elapsed_if_missing(state);
            }
            AssistantMessageEvent::Error { error, .. } => {
                let notice = format_assistant_stop_notice(error);
                push_turn_error_once(state, notice);
            }
            _ => {}
        },
        AgentEvent::MessageEnd { message } => {
            state.invalidate_context_tokens();
            if let Message::Assistant(a) = message {
                let turn_in = a
                    .usage
                    .input
                    .saturating_add(a.usage.cache_read)
                    .saturating_add(a.usage.cache_write);
                state.total_input_tokens = state.total_input_tokens.saturating_add(turn_in);
                state.total_cache_read_tokens =
                    state.total_cache_read_tokens.saturating_add(a.usage.cache_read);
                state.total_cache_write_tokens =
                    state.total_cache_write_tokens.saturating_add(a.usage.cache_write);
                state.total_output_tokens =
                    state.total_output_tokens.saturating_add(a.usage.output);
                state.total_cost += a.usage.cost.total;
                if let Some(idx) = trailing_active_assistant_idx(&state.items) {
                    let mut changed = false;
                    if let Some(TranscriptItem::Assistant { text, thinking }) = state.item_mut(idx) {
                        if text.is_empty() {
                            *text = a.text_content();
                            changed = true;
                        }
                        if thinking.is_empty() {
                            *thinking = a
                                .content
                                .iter()
                                .filter_map(|b| match b {
                                    AssistantContentBlock::Thinking(t) => Some(t.thinking.as_str()),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            changed = true;
                        }
                    }
                    let _ = changed;
                }
                if matches!(
                    state.items.last(),
                    Some(TranscriptItem::Assistant { text, thinking })
                        if text.is_empty() && thinking.is_empty()
                ) {
                    state.pop_item();
                }
                if a.stop_reason.is_terminal_failure() {
                    let notice = format_assistant_stop_notice(a);
                    push_turn_error_once(state, notice);
                }
            }
        }
        AgentEvent::ToolExecutionStart {
            tool_call_id,
            tool_name,
            args,
        } => {
            state.status = Some(format!("Executing {tool_name}..."));
            if tool_name == "subagent" {
                let mode = args
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("research")
                    .to_string();
                state.push_item(TranscriptItem::Subagent {
                    id: tool_call_id.clone(),
                    mode,
                    status: "running".to_string(),
                    is_error: false,
                    children: Vec::new(),
                });
                return;
            }
            let args_summary = format_tool_args_summary(tool_name, args);
            state.push_item(TranscriptItem::ToolCall {
                id: tool_call_id.clone(),
                name: tool_name.clone(),
                status: "running".to_string(),
                is_error: false,
                args_summary,
                output_preview: Vec::new(),
                diff: None,
                duration_ms: None,
            });
        }
        AgentEvent::ToolExecutionUpdate {
            tool_call_id,
            partial_result,
            ..
        } => {
            // Structured subagent updates: upsert a child row keyed by child_id,
            // or move the group's status on terminal events.
            if let Some(sub) = partial_result
                .details
                .as_ref()
                .and_then(|d| d.get("subagent"))
            {
                if let (Some(child_id), Some(event_kind)) = (
                    sub.get("child_id").and_then(|v| v.as_str()),
                    sub.get("event_kind").and_then(|v| v.as_str()),
                ) {
                    let detail = sub
                        .get("detail")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if let Some(idx) = state.items.iter().rposition(|item| {
                        matches!(item, TranscriptItem::Subagent { id, .. } if id == tool_call_id)
                    }) {
                        if let Some(TranscriptItem::Subagent { children, .. }) = state.item_mut(idx) {
                            match event_kind {
                                "started" => {
                                    if !children.iter().any(|r| r.child_id == child_id) {
                                        children.push(SubagentChildRow {
                                            child_id: child_id.to_string(),
                                            label: "started".to_string(),
                                            status: "running".to_string(),
                                            detail,
                                        });
                                    }
                                }
                                "blocked" => {
                                    let blocker = detail;
                                    match children.iter_mut().find(|r| r.child_id == child_id) {
                                        Some(row) => {
                                            row.label = "blocked".to_string();
                                            row.status = "blocked".to_string();
                                            row.detail = blocker;
                                        }
                                        None => children.push(SubagentChildRow {
                                            child_id: child_id.to_string(),
                                            label: "blocked".to_string(),
                                            status: "blocked".to_string(),
                                            detail: blocker,
                                        }),
                                    }
                                }
                                "tool_started" => {
                                    match children.iter_mut().find(|r| r.child_id == child_id) {
                                        Some(row) => {
                                            // Replace a placeholder (started) row in place
                                            // rather than appending a duplicate.
                                            row.label = "tool".to_string();
                                            row.status = "running".to_string();
                                            row.detail = detail;
                                        }
                                        None => children.push(SubagentChildRow {
                                            child_id: child_id.to_string(),
                                            label: "tool".to_string(),
                                            status: "running".to_string(),
                                            detail,
                                        }),
                                    }
                                }
                                "tool_finished" => {
                                    // Never insert on tool_finished; update the most recent
                                    // running row for this child_id, if any.
                                    let status_value = if detail.is_empty() {
                                        "completed".to_string()
                                    } else {
                                        detail
                                    };
                                    // Find the last running row for this child.
                                    let mut target_idx: Option<usize> = None;
                                    for (i, r) in children.iter().enumerate() {
                                        if r.child_id == child_id && r.status == "running" {
                                            target_idx = Some(i);
                                        }
                                    }
                                    if let Some(i) = target_idx {
                                        children[i].status = status_value;
                                        children[i].detail = children[i].status.clone();
                                    }
                                }
                                "finished" | "aborted" | "timed_out" => {
                                    // A child reaching a terminal state changes only its own
                                    // row. The card's aggregate status is finalized once, on
                                    // ToolExecutionEnd, so an early failure is not cleared by
                                    // a sibling finishing later.
                                    let (row_status, row_detail) = match event_kind {
                                        "finished" => ("completed", "completed"),
                                        "aborted" => ("failed", "aborted"),
                                        _ => ("failed", "timed_out"),
                                    };
                                    match children.iter_mut().find(|r| r.child_id == child_id) {
                                        Some(row) => {
                                            row.status = row_status.to_string();
                                            row.detail = row_detail.to_string();
                                        }
                                        None => children.push(SubagentChildRow {
                                            child_id: child_id.to_string(),
                                            label: "child".to_string(),
                                            status: row_status.to_string(),
                                            detail: row_detail.to_string(),
                                        }),
                                    }
                                }
                                _ => {}
                            }
                            // Same cap as the generic tool card's output preview.
                            while children.len() > 8 {
                                children.remove(0);
                            }
                        }
                        state.bump_item_revision(idx);
                    }
                }
                // Subagent updates never target a generic tool card; stop here
                // instead of falling through into the ToolCall scan below.
                return;
            }
            if let Some(idx) = state.items.iter().rposition(|item| {
                matches!(item, TranscriptItem::ToolCall { id, .. } if id == tool_call_id)
            }) {
                if let Some(TranscriptItem::ToolCall {
                    status,
                    output_preview,
                    ..
                }) = state.item_mut(idx)
                {
                    *status = "running".to_string();
                    for block in &partial_result.content {
                        if let mehh_ai::ToolResultContentBlock::Text(ref tc) = block {
                            for line in tc
                    .text
                    .lines()
                    .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with("[meter: "))
                {
                                output_preview.push(line.to_string());
                                if output_preview.len() > 8 {
                                    output_preview.remove(0);
                                }
                            }
                        }
                    }
                }
            }
        }
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            tool_name,
            is_error,
            result,
            duration_ms,
            ..
        } => {
            state.status = None;
            if tool_name == "subagent" {
                if let Some(idx) = state.items.iter().rposition(|item| {
                    matches!(item, TranscriptItem::Subagent { id, .. } if id == tool_call_id)
                }) {
                    if let Some(TranscriptItem::Subagent {
                        status,
                        is_error: err,
                        ..
                    }) = state.item_mut(idx)
                    {
                        *status = if *is_error {
                            "failed".to_string()
                        } else {
                            "completed".to_string()
                        };
                        *err = *is_error;
                    }
                }
                return;
            }
            if let Some(idx) = state.items.iter().rposition(|item| {
                matches!(item, TranscriptItem::ToolCall { id, .. } if id == tool_call_id)
            }) {
                if let Some(TranscriptItem::ToolCall {
                    status,
                    is_error: err,
                    diff,
                    output_preview,
                    duration_ms: stored_duration,
                    ..
                }) = state.item_mut(idx)
                {
                    *stored_duration = *duration_ms;
                    *status = if *is_error {
                        "failed".to_string()
                    } else {
                        "completed".to_string()
                    };
                    *err = *is_error;
                    if let Some(d) = result
                        .details
                        .as_ref()
                        .and_then(|m| m.get("diff"))
                        .and_then(|v| v.as_str())
                    {
                        *diff = Some(d.to_string());
                    }
                    if *is_error && output_preview.is_empty() {
                        *output_preview = extract_tool_error_preview_and_hint(
                            &result.content,
                            result.details.as_ref(),
                            *is_error,
                        );
                    } else if let Some(hint) = result
                        .details
                        .as_ref()
                        .and_then(|d| d.get("sandbox"))
                        .and_then(|s| s.get("violation"))
                        .and_then(|v| v.get("remediationHint"))
                        .and_then(|h| h.as_str())
                        .map(str::trim)
                        .filter(|h| !h.is_empty())
                    {
                        if !output_preview.iter().any(|l| l.contains(hint)) {
                            if output_preview.len() >= 8 {
                                output_preview.remove(0);
                            }
                            output_preview.push(hint.to_string());
                        }
                    }
                }
                state.bump_item_revision(idx);
            }
        }
    }
}


/// Extracts bounded error preview lines + optional `sandbox.violation.remediationHint`.
pub(in crate::interactive) fn extract_tool_error_preview_and_hint(
    content: &[mehh_ai::ToolResultContentBlock],
    details: Option<&serde_json::Value>,
    is_error: bool,
) -> Vec<String> {
    let mut output_preview = Vec::new();
    if is_error {
        'blocks: for block in content {
            if let mehh_ai::ToolResultContentBlock::Text(ref tc) = block {
                for line in tc
                    .text
                    .lines()
                    .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with("[meter: "))
                {
                    if output_preview.len() >= 8 {
                        break 'blocks;
                    }
                    output_preview.push(line.to_string());
                }
            }
        }
    }
    if let Some(hint) = details
        .and_then(|d| d.get("sandbox"))
        .and_then(|s| s.get("violation"))
        .and_then(|v| v.get("remediationHint"))
        .and_then(|h| h.as_str())
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        if !output_preview.iter().any(|l| l.contains(hint)) {
            if output_preview.len() >= 8 {
                output_preview.remove(0);
            }
            output_preview.push(hint.to_string());
        }
    }
    output_preview
}

pub(crate) struct ReadyForTurnPayload {
    pub(crate) op_generation: u64,
    pub(crate) prompt_text: String,
    pub(crate) blocks: Vec<UserContentBlock>,
    pub(crate) provider_name: String,
    pub(crate) new_api_key: crate::agent_session::ApiKeyRefreshOutcome,
    pub(crate) new_worker_api_key: Option<(String, Option<String>)>,
    pub(crate) new_auxiliary_api_key: Option<(String, Option<String>)>,
    pub(crate) compaction: Option<(String, String, u64)>,
    pub(crate) worker_warning: Option<String>,
    pub(crate) warning: Option<String>,
    pub(crate) mcp_refresh_results: Option<crate::mcp_manager::McpFetchedServerTools>,
    pub(crate) cancel: CancellationToken,
}

pub(crate) struct OverflowCompactedPayload {
    pub(crate) original_messages: Vec<Message>,
    pub(crate) prep: Option<(String, u64)>,
    pub(crate) result: Result<String, String>,
    pub(crate) cancelled: bool,
    pub(crate) prefix_persisted: bool,
    pub(crate) refreshed_api_key: Option<(String, Option<String>)>,
    pub(crate) revoked_providers: Vec<String>,
}

pub(crate) struct ManualCompactedPayload {
    pub(crate) op_generation: u64,
    pub(crate) prep: (String, u64),
    pub(crate) result: Result<String, String>,
    pub(crate) cancelled: bool,
    pub(crate) refreshed_api_key: Option<(String, Option<String>)>,
    pub(crate) revoked_providers: Vec<String>,
}

pub(crate) struct TreeNavigatedPayload {
    pub(crate) op_generation: u64,
    pub(crate) entry_id: String,
    pub(crate) old_leaf_id: Option<String>,
    pub(crate) result: Result<String, String>,
    pub(crate) cancelled: bool,
    pub(crate) refreshed_api_key: Option<(String, Option<String>)>,
    pub(crate) revoked_providers: Vec<String>,
}

pub(crate) struct ModelsDiscoveredPayload {
    pub(crate) batch_id: u64,
    pub(crate) provider: String,
    pub(crate) result: Result<(Vec<mehh_ai::Model>, Option<String>), String>,
}

/// Signal delivered from a running agent turn or background prep/compaction task to the UI loop.
pub(crate) enum AgentSignal {
    ReadyForTurn(Box<ReadyForTurnPayload>),
    PrepFailed {
        op_generation: u64,
        message: String,
        restore_editor_text: Option<String>,
        had_mcp_refresh: bool,
    },
    PrepAborted {
        op_generation: u64,
        had_mcp_refresh: bool,
    },
    OverflowCompacted(Box<OverflowCompactedPayload>),
    ManualCompacted(Box<ManualCompactedPayload>),
    TreeNavigated(Box<TreeNavigatedPayload>),
    Event(Box<AgentEvent>),
    ToolApprovalRequest(Box<PendingApproval>),
    Finished(Vec<Message>),
    Failed(String),
    SystemMessage(String),
    LoginCompleted {
        provider: String,
        result: Result<String, String>,
    },
    ModelsDiscovered(Box<ModelsDiscoveredPayload>),
    McpReconnected {
        generation: u64,
        outcomes: Vec<(String, crate::mcp_manager::McpReconnectTargetResult)>,
    },
    McpReconnectPanicked {
        generation: u64,
    },
    McpSandboxReconnected {
        generation: u64,
        outcomes: Vec<(String, crate::mcp_manager::McpReconnectTargetResult)>,
    },
    McpSandboxReconnectPanicked {
        generation: u64,
        servers: Vec<String>,
    },
    McpStartupConnected {
        generation: u64,
        result: Box<Result<crate::mcp_manager::McpManager, String>>,
    },
    FileCompletionWarmed,
}

/// Applies a signal from the agent task to the session and the interactive state.
///
/// Returns true when the signal ends the turn, so the caller can stop routing
/// user input into the finished turn.
fn apply_finished_ui_cleanup(
    session: &mut AgentSession,
    state: &mut InteractiveState,
    messages: &[Message],
) {
    if let Some(pending) = state.pending_approval.take() {
        let _ = pending.reply_tx.send(false);
    }
    state.approval_first_rendered_at = None;
    if state.selector.as_ref().map(|s| s.kind) == Some(SelectorKind::ToolApproval) {
        state.selector = None;
        state.bump_modal_generation();
    }
    state.is_busy = false;
    state.status = None;
    *mehh_ai::lock_recover(&session.active_cancel_slot()) = None;
    if let Some(Message::Assistant(a)) = messages
        .iter()
        .rev()
        .find(|m| matches!(m, Message::Assistant(_)))
    {
        if a.stop_reason.is_terminal_failure() {
            let notice = format_assistant_stop_notice(a);
            push_turn_error_once(state, notice);
        }
    }
}

async fn finish_turn_signal_async(
    session: &mut AgentSession,
    state: &mut InteractiveState,
    messages: &[Message],
) -> SignalOutcome {
    apply_finished_ui_cleanup(session, state, messages);
    if let Err(e) = session.finish_prompt_async(messages).await {
        state.push_item(TranscriptItem::System(format!(
            "Failed to persist turn: {e}"
        )));
    }
    state.invalidate_context_tokens();
    SignalOutcome::TurnEnded
}

pub(in crate::interactive) fn apply_agent_signal(
    signal: AgentSignal,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) -> bool {
    match signal {
        AgentSignal::ToolApprovalRequest(pending) => {
            // Discard any pending dismissable modal (and revert unconfirmed /theme preview)
            // before showing mandatory approval controls.
            state.close_modal();
            // The reason and full preview live in their own panel; never hide them
            // inside a list row where truncate_to_width would cut the command.
            let allow_color = state.theme.success.clone();
            let deny_color = state.theme.error.clone();
            let mut items = vec![
                SelectItem::new("allow_once", "Allow once (y/Enter)")
                    .with_description("Approve this tool call once")
                    .with_label_color(allow_color.clone()),
            ];
            if super::input::can_auto_scope_approval(
                &pending.tool_name,
                &pending.args,
                &session.cwd,
            ) {
                items.push(
                    SelectItem::new("allow_session", "Allow for session (a)")
                        .with_description("Auto-approve this tool until session ends")
                        .with_label_color(allow_color.clone()),
                );
                items.push(
                    SelectItem::new("always_allow", "Always allow (A)")
                        .with_description(
                            "Persist always-allow rule to ~/.mehh/agent/permissions.json",
                        )
                        .with_label_color(allow_color),
                );
            }
            items.push(
                SelectItem::new("deny", "Deny (n/Esc)")
                    .with_description("Block this tool call")
                    .with_label_color(deny_color),
            );
            state.pending_approval = Some(*pending);
            state.approval_first_rendered_at = None;
            state.selector = Some(Selector {
                kind: SelectorKind::ToolApproval,
                list: SelectList::new(items, 6),
                settings_list: None,
            });
            state.bump_modal_generation();
            false
        }
        AgentSignal::Event(ev) => {
            apply_agent_event(state, &ev);
            if matches!(&*ev, AgentEvent::AgentEnd { .. }) {
                // Stay busy until the finished turn has been persisted.
                state.is_busy = true;
                state.status = None;
            }
            false
        }
        AgentSignal::Finished(messages) => {
            apply_finished_ui_cleanup(session, state, &messages);
            #[cfg(test)]
            if let Err(e) = session.finish_prompt(&messages) {
                state.push_item(TranscriptItem::System(format!(
                    "Failed to persist turn: {e}"
                )));
            }
            #[cfg(not(test))]
            debug_assert!(
                false,
                "AgentSignal::Finished must use finish_turn_signal_async in production"
            );
            // finish_prompt appends the turn's messages to the session. A render
            // between MessageEnd and this point may have cached the old transcript,
            // so invalidate after the mutation, not before it.
            state.invalidate_context_tokens();
            true
        }
        AgentSignal::Failed(message) => {
            session.clear_pending_context_prunes();
            if let Some(pending) = state.pending_approval.take() {
                let _ = pending.reply_tx.send(false);
            }
            state.approval_first_rendered_at = None;
            if state.selector.as_ref().map(|s| s.kind) == Some(SelectorKind::ToolApproval) {
                state.selector = None;
                state.bump_modal_generation();
            }
            state.is_busy = false;
            state.status = None;
            *mehh_ai::lock_recover(&session.active_cancel_slot()) = None;
            state.push_item(TranscriptItem::System(format!(
                "Agent turn failed: {message}"
            )));
            true
        }
        AgentSignal::PrepFailed {
            op_generation,
            message,
            ..
        } => {
            if op_generation != state.active_fg_op_gen {
                return false;
            }
            session.clear_pending_context_prunes();
            if let Some(pending) = state.pending_approval.take() {
                let _ = pending.reply_tx.send(false);
            }
            state.approval_first_rendered_at = None;
            if state.selector.as_ref().map(|s| s.kind) == Some(SelectorKind::ToolApproval) {
                state.selector = None;
                state.bump_modal_generation();
            }
            state.is_busy = false;
            state.status = None;
            *mehh_ai::lock_recover(&session.active_cancel_slot()) = None;
            state.push_item(TranscriptItem::System(message));
            true
        }
        AgentSignal::PrepAborted { op_generation, .. } => {
            if op_generation != state.active_fg_op_gen {
                return false;
            }
            if let Some(pending) = state.pending_approval.take() {
                let _ = pending.reply_tx.send(false);
            }
            state.approval_first_rendered_at = None;
            if state.selector.as_ref().map(|s| s.kind) == Some(SelectorKind::ToolApproval) {
                state.selector = None;
                state.bump_modal_generation();
            }
            state.is_busy = false;
            state.status = None;
            *mehh_ai::lock_recover(&session.active_cancel_slot()) = None;
            state.push_item(TranscriptItem::System("Turn aborted.".to_string()));
            session.clear_pending_context_prunes();
            true
        }
        AgentSignal::SystemMessage(msg) => {
            state.push_item(TranscriptItem::System(msg));
            false
        }
        AgentSignal::ReadyForTurn { .. }
        | AgentSignal::OverflowCompacted { .. }
        | AgentSignal::ManualCompacted { .. }
        | AgentSignal::TreeNavigated { .. }
        | AgentSignal::LoginCompleted { .. }
        | AgentSignal::ModelsDiscovered { .. }
        | AgentSignal::McpReconnected { .. }
        | AgentSignal::McpReconnectPanicked { .. }
        | AgentSignal::McpSandboxReconnected { .. }
        | AgentSignal::McpSandboxReconnectPanicked { .. }
        | AgentSignal::McpStartupConnected { .. }
        | AgentSignal::FileCompletionWarmed => false,
    }
}

pub(in crate::interactive) fn apply_refreshed_session_key(
    session: &mut AgentSession,
    refreshed_api_key: Option<(String, Option<String>)>,
) {
    if let Some((provider_name, key)) = refreshed_api_key {
        if session.model.provider.eq_ignore_ascii_case(&provider_name) {
            if !session.has_explicit_api_key() {
                if session.api_key != key {
                    session.set_api_key(key);
                } else {
                    session.set_worker_api_key_for_provider(&provider_name, key.clone());
                    session.set_auxiliary_api_key_for_provider(&provider_name, key);
                }
            }
        } else {
            session.set_worker_api_key_for_provider(&provider_name, key.clone());
            session.set_auxiliary_api_key_for_provider(&provider_name, key);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::interactive) enum SignalOutcome {
    Continuing,
    RetryStarted,
    TurnEnded,
    BackgroundEnded,
}

pub(in crate::interactive) async fn handle_agent_signal_async(
    signal: AgentSignal,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) -> SignalOutcome {
    match signal {
        AgentSignal::ReadyForTurn(payload) => {
            let ReadyForTurnPayload {
                op_generation,
                prompt_text,
                blocks,
                provider_name,
                new_api_key,
                new_worker_api_key,
                new_auxiliary_api_key,
                compaction,
                worker_warning,
                warning,
                mcp_refresh_results: _,
                cancel,
            } = *payload;
            if op_generation != state.active_fg_op_gen {
                return SignalOutcome::Continuing;
            }
            if cancel.is_cancelled() {
                *mehh_ai::lock_recover(&session.active_cancel_slot()) = None;
                state.is_busy = false;
                state.status = None;
                state.push_item(TranscriptItem::System("Turn aborted.".to_string()));
                return SignalOutcome::TurnEnded;
            }
            state.last_prompt_content = Some((
                Arc::from(prompt_text.as_str()),
                Arc::from(blocks.as_slice()),
            ));
            if let crate::agent_session::ApiKeyRefreshOutcome::Resolved(next_key) = new_api_key {
                if session.model.provider.eq_ignore_ascii_case(&provider_name) {
                    apply_refreshed_session_key(session, Some((provider_name, next_key)));
                }
            }
            apply_refreshed_session_key(session, new_worker_api_key);
            apply_refreshed_session_key(session, new_auxiliary_api_key);
            if let Some((summary, first_kept_id, tokens_before)) = compaction {
                match session
                    .apply_prepared_compaction_async(summary, first_kept_id, tokens_before)
                    .await
                {
                    Ok(warn) => {
                        state.invalidate_context_tokens();
                        state.bound_items_after_compaction();
                        if let Some(w) = warn {
                            state.push_item(TranscriptItem::System(w));
                        }
                    }
                    Err(e) => {
                        state.push_item(TranscriptItem::System(format!(
                            "Warning: failed to persist proactive auto-compaction: {e}"
                        )));
                    }
                }
            }
            if let Some(ww) = worker_warning {
                state.push_item(TranscriptItem::System(ww));
            }
            if let Some(w) = warning {
                state.push_item(TranscriptItem::System(format!(
                    "Warning: proactive auto-compaction failed: {w}"
                )));
            }
            start_turn(session, state, &prompt_text, blocks, agent_tx);
            SignalOutcome::RetryStarted
        }
        AgentSignal::Finished(messages) => {
            *mehh_ai::lock_recover(&session.active_cancel_slot()) = None;
            if !state.overflow_retried && session.is_overflow_turn(&messages) {
                state.overflow_retried = true;
                if crate::can_retry_overflow_from_scratch(&messages) {
                    session.clear_pending_context_prunes();
                    if let Some(prep) = session.prepare_overflow_compaction() {
                        state.is_busy = true;
                        state.status = Some("Context overflow — compacting history...".to_string());
                        let handle = start_overflow_compaction(
                            session,
                            prep,
                            messages,
                            false,
                            state.auth_file.as_deref(),
                            agent_tx,
                        );
                        state.push_turn_handle(handle);
                        return SignalOutcome::RetryStarted;
                    } else {
                        match session.truncate_oversized_kept_tool_results_async().await {
                            Ok(true) => {
                                state.invalidate_context_tokens();
                                let retry_content = state.last_prompt_content.clone().or_else(|| {
                                    state
                                        .last_prompt_text
                                        .as_deref()
                                        .map(|text| (Arc::from(text), Arc::from([])))
                                });
                                if let Some((retry_text, retry_blocks)) = retry_content {
                                    if let Some(start_idx) = state.turn_start_idx {
                                        state.truncate_items(start_idx);
                                    }
                                    state.last_turn_error = None;
                                    state.push_item(TranscriptItem::System(
                                        "Context overflow detected; truncated oversized tool output and retrying turn..."
                                            .to_string(),
                                    ));
                                    start_turn(session, state, &retry_text, retry_blocks.to_vec(), agent_tx);
                                    return SignalOutcome::RetryStarted;
                                }
                            }
                            Ok(false) => {}
                            Err(e) => {
                                state.push_item(TranscriptItem::System(format!(
                                    "Failed to truncate oversized kept tool results: {e}"
                                )));
                            }
                        }
                    }
                } else if messages.len() >= 2
                    && matches!(messages.last(), Some(Message::Assistant(_)))
                {
                    // Case B: Mid-turn overflow after tools, multiple turns, or drained queued user messages.
                    // Persist completed prefix BEFORE preparing compaction so prior turns
                    // and current-turn tool results/steering are visible to compaction.
                    let prefix = &messages[..messages.len() - 1];
                    match session.finish_prompt_async(prefix).await {
                        Ok(()) => {
                            state.invalidate_context_tokens();
                            if let Some(prep) = session.prepare_overflow_compaction() {
                                state.is_busy = true;
                                state.status = Some(
                                    "Context overflow — compacting history...".to_string(),
                                );
                                let handle = start_overflow_compaction(
                                    session,
                                    prep,
                                    messages,
                                    true,
                                    state.auth_file.as_deref(),
                                    agent_tx,
                                );
                                state.push_turn_handle(handle);
                                return SignalOutcome::RetryStarted;
                            } else {
                                match session.truncate_oversized_kept_tool_results_async().await {
                                    Ok(true) => {
                                        state.invalidate_context_tokens();
                                        state.last_turn_error = None;
                                        state.push_item(TranscriptItem::System(
                                            "Context overflow detected; truncated oversized tool output and continuing turn..."
                                                .to_string(),
                                        ));
                                        start_continuation_turn(session, state, agent_tx);
                                        return SignalOutcome::RetryStarted;
                                    }
                                    Ok(false) => {}
                                    Err(e) => {
                                        state.push_item(TranscriptItem::System(format!(
                                            "Failed to truncate oversized kept tool results: {e}"
                                        )));
                                    }
                                }
                            }
                            let trailing = messages[messages.len() - 1..].to_vec();
                            return finish_turn_signal_async(session, state, &trailing).await;
                        }
                        Err(e) => {
                            state.push_item(TranscriptItem::System(format!(
                                "Failed to persist completed tool prefix: {e}"
                            )));
                        }
                    }
                }
            }
            finish_turn_signal_async(session, state, &messages).await
        }
        AgentSignal::OverflowCompacted(payload) => {
            let OverflowCompactedPayload {
                original_messages,
                prep,
                result,
                cancelled,
                prefix_persisted,
                refreshed_api_key,
                revoked_providers,
            } = *payload;
            for prov in revoked_providers {
                apply_refreshed_session_key(session, Some((prov, None)));
            }
            apply_refreshed_session_key(session, refreshed_api_key);
            *mehh_ai::lock_recover(&session.active_cancel_slot()) = None;
            if !cancelled {
                if prefix_persisted {
                    // Case B: Mid-turn overflow after side-effecting tools already ran.
                    // Completed prefix is already persisted; compact and continue without
                    // re-sending the initial UserMessage or re-executing tools.
                    if let (Ok(summary), Some((first_kept_id, tokens_before))) =
                        (result.as_ref(), prep)
                    {
                        match session
                            .apply_prepared_compaction_async(
                                summary.clone(),
                                first_kept_id,
                                tokens_before,
                            )
                            .await
                        {
                            Ok(warn) => {
                                let _ = session.truncate_oversized_kept_tool_results_async().await;
                                state.invalidate_context_tokens();
                                state.last_turn_error = None;
                                if let Some(w) = warn {
                                    state.push_item(TranscriptItem::System(w));
                                }
                                state.push_item(TranscriptItem::System(
                                    "Context overflow detected; auto-compacted history and continuing turn..."
                                        .to_string(),
                                ));
                                state.bound_items_after_compaction();
                                start_continuation_turn(session, state, agent_tx);
                                return SignalOutcome::RetryStarted;
                            }
                            Err(e) => {
                                state.push_item(TranscriptItem::System(format!(
                                    "Failed to persist overflow auto-compaction: {e}"
                                )));
                            }
                        }
                    } else if let Err(err) = result {
                        state.push_item(TranscriptItem::System(format!(
                            "Overflow auto-compaction failed: {err}"
                        )));
                    }
                } else {
                    // Case A: Turn-0 overflow (no tools ran yet) -> safe to compact & retry prompt.
                    let retry_content = state.last_prompt_content.clone().or_else(|| {
                        state
                            .last_prompt_text
                            .as_deref()
                            .map(|text| (Arc::from(text), Arc::from([])))
                    });
                    if let (
                        Ok(summary),
                        Some((first_kept_id, tokens_before)),
                        Some((retry_text, retry_blocks)),
                    ) = (result.as_ref(), prep, retry_content)
                    {
                        match session
                            .apply_prepared_compaction_async(
                                summary.clone(),
                                first_kept_id,
                                tokens_before,
                            )
                            .await
                        {
                            Ok(warn) => {
                                let _ = session.truncate_oversized_kept_tool_results_async().await;
                                state.invalidate_context_tokens();
                                if let Some(start_idx) = state.turn_start_idx {
                                    state.truncate_items(start_idx);
                                }
                                state.last_turn_error = None;
                                if let Some(w) = warn {
                                    state.push_item(TranscriptItem::System(w));
                                }
                                state.push_item(TranscriptItem::System(
                                    "Context overflow detected; auto-compacted history and retrying turn..."
                                        .to_string(),
                                ));
                                state.bound_items_after_compaction();
                                start_turn(session, state, &retry_text, retry_blocks.to_vec(), agent_tx);
                                return SignalOutcome::RetryStarted;
                            }
                            Err(e) => {
                                state.push_item(TranscriptItem::System(format!(
                                    "Failed to persist overflow auto-compaction: {e}"
                                )));
                            }
                        }
                    } else if let Err(err) = result {
                        state.push_item(TranscriptItem::System(format!(
                            "Overflow auto-compaction failed: {err}"
                        )));
                    }
                }
            } else {
                state.push_item(TranscriptItem::System(
                    "Overflow auto-compaction aborted.".to_string(),
                ));
            }
            let finalize_messages = if prefix_persisted {
                original_messages.last().cloned().into_iter().collect()
            } else {
                original_messages
            };
            finish_turn_signal_async(session, state, &finalize_messages).await
        }
        AgentSignal::ManualCompacted(payload) => {
            let ManualCompactedPayload {
                op_generation,
                prep: (first_kept_id, tokens_before),
                result,
                cancelled,
                refreshed_api_key,
                revoked_providers,
            } = *payload;
            if op_generation != state.active_fg_op_gen {
                return SignalOutcome::Continuing;
            }
            for prov in revoked_providers {
                apply_refreshed_session_key(session, Some((prov, None)));
            }
            apply_refreshed_session_key(session, refreshed_api_key);
            *mehh_ai::lock_recover(&session.active_cancel_slot()) = None;
            state.is_busy = false;
            state.status = None;
            state.invalidate_context_tokens();
            if cancelled {
                state.push_item(TranscriptItem::System("Compaction aborted.".to_string()));
            } else {
                match result {
                    Ok(summary) => {
                        match session
                            .apply_prepared_compaction_async(
                                summary.clone(),
                                first_kept_id,
                                tokens_before,
                            )
                            .await
                        {
                            Ok(warn) => {
                                state.invalidate_context_tokens();
                                if let Some(w) = warn {
                                    state.push_item(TranscriptItem::System(w));
                                }
                                state.push_item(TranscriptItem::System(format!(
                                    "Compaction complete: {summary}"
                                )));
                                state.bound_items_after_compaction();
                            }
                            Err(e) => {
                                state.push_item(TranscriptItem::System(format!(
                                    "Failed to persist compaction: {e}"
                                )));
                            }
                        }
                    }
                    Err(e) => {
                        state.push_item(TranscriptItem::System(format!(
                            "Compaction error: {e}"
                        )));
                    }
                }
            }
            SignalOutcome::BackgroundEnded
        }
        AgentSignal::TreeNavigated(payload) => {
            let TreeNavigatedPayload {
                op_generation,
                entry_id,
                old_leaf_id,
                result,
                cancelled,
                refreshed_api_key,
                revoked_providers,
            } = *payload;
            if op_generation != state.active_fg_op_gen {
                return SignalOutcome::Continuing;
            }
            for prov in revoked_providers {
                apply_refreshed_session_key(session, Some((prov, None)));
            }
            apply_refreshed_session_key(session, refreshed_api_key);
            *mehh_ai::lock_recover(&session.active_cancel_slot()) = None;
            state.is_busy = false;
            state.status = None;
            if cancelled {
                state.push_item(TranscriptItem::System("Branch navigation aborted.".to_string()));
            } else {
                match result {
                    Ok(summary) => {
                        let summary_len = summary.len();
                        match session
                            .apply_tree_navigation_async(&entry_id, old_leaf_id, Some(summary))
                            .await
                        {
                            Ok(()) => {
                                super::super::commands::finish_interactive_session_switch(
                                    session, state,
                                )
                                .await;
                                crate::interactive::state::sync_state_from_session(state, session);
                                state.push_item(TranscriptItem::System(format!(
                                    "Switched to branch at {entry_id} with branch summary ({summary_len})"
                                )));
                            }
                            Err(e) => {
                                state.push_item(TranscriptItem::System(format!(
                                    "Failed to switch branch: {e}"
                                )));
                            }
                        }
                    }
                    Err(e) => {
                        state.push_item(TranscriptItem::System(format!(
                            "Failed to switch branch: {e}"
                        )));
                    }
                }
            }
            SignalOutcome::BackgroundEnded
        }
        AgentSignal::LoginCompleted { provider, result } => {
            match result {
                Ok(msg) => {
                    match refresh_session_api_key(session, &provider, state.auth_file.as_deref())
                        .await
                    {
                        Ok(()) => state.push_item(TranscriptItem::System(msg)),
                        Err(e) => state.push_item(TranscriptItem::System(format!(
                            "{msg} (could not refresh the session key: {e})"
                        ))),
                    }
                    refresh_connected_state(session, state);
                    trigger_model_refresh(&provider, session, state, true, agent_tx).await;
                }
                Err(e) => state.push_item(TranscriptItem::System(format!("Login failed: {e}"))),
            }
            SignalOutcome::Continuing
        }
        AgentSignal::ModelsDiscovered(payload) => {
            let ModelsDiscoveredPayload {
                batch_id,
                provider,
                result,
            } = *payload;
            if batch_id != state.discovery_batch_id {
                return SignalOutcome::Continuing;
            }
            state.discovery_pending = state.discovery_pending.saturating_sub(1);
            if state.discovery_pending == 0 {
                state.discovery_status = None;
                state.discovery_is_background_auto = false;
                state.discovery_handles.clear();
            }

            state.invalidate_autocomplete_caches();
            let (reg, _) = load_interactive_registry(state);
            let (connected, _) = connected_providers_with_session(session, state, &reg);
            state.connected_provider_count = connected
                .iter()
                .filter(|p| !p.provider_id.eq_ignore_ascii_case("faux"))
                .count();
            let active_connected = connected
                .iter()
                .any(|c| c.provider_id.eq_ignore_ascii_case(&session.model.provider));
            let active_has_endpoint = reg.provider_has_explicit_endpoint(&session.model.provider);
            let is_faux = session.model.provider.eq_ignore_ascii_case("faux");
            let needs_auto_switch =
                !is_faux && (!active_connected || (session.api_key.is_none() && !active_has_endpoint));

            match result {
                Ok((models, cache_warn)) => {
                    if let Some(warn) = cache_warn {
                        state.push_item(TranscriptItem::System(warn));
                    }
                    state.push_item(TranscriptItem::System(format!(
                        "Loaded {} model{} for {}.",
                        models.len(),
                        if models.len() == 1 { "" } else { "s" },
                        provider
                    )));
                    if needs_auto_switch && !state.is_busy {
                        if let Some(first) = models.first() {
                            let chosen = reg
                                .resolve(&first.provider, Some(&first.id))
                                .unwrap_or_else(|| {
                                    let mut fallback = first.clone();
                                    if let Some(cfg) = reg.provider_config(&first.provider) {
                                        if let Some(base) = cfg
                                            .base_url
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                        {
                                            fallback.base_url = base.to_string();
                                        }
                                        if let Some(api) = cfg
                                            .api
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                        {
                                            fallback.api = api.to_string();
                                        }
                                        if let Some(ref hdrs) = cfg.headers {
                                            let mut merged =
                                                fallback.headers.take().unwrap_or_default();
                                            for (k, v) in hdrs {
                                                merged.retain(|existing, _| {
                                                    !existing.eq_ignore_ascii_case(k)
                                                });
                                                merged.insert(k.clone(), v.clone());
                                            }
                                            if !merged.is_empty() {
                                                fallback.headers = Some(merged);
                                            }
                                        }
                                    }
                                    fallback
                                });
                            apply_interactive_resolved_model(chosen, &reg, session, state).await;
                        }
                    }
                }
                Err(e) => {
                    state.push_item(TranscriptItem::System(format!(
                        "Could not fetch live models for {provider}: {e} (using built-in catalog)"
                    )));
                    if needs_auto_switch && !state.is_busy {
                        if let Some(fallback) = reg
                            .models_for_connected_providers(&connected)
                            .into_iter()
                            .find(|m| m.provider.eq_ignore_ascii_case(&provider))
                        {
                            let target = format!("{}/{}", fallback.provider, fallback.id);
                            apply_interactive_model_switch(&target, session, state).await;
                        }
                    }
                }
            }

            if state.discovery_pending == 0
                && std::mem::take(&mut state.discovery_open_picker)
                && !state.is_busy
                && state.selector.is_none()
                && !state.has_tool_approval()
            {
                open_model_selector(session, state);
            }
            SignalOutcome::Continuing
        }
        other => {
            if apply_agent_signal(other, session, state) {
                SignalOutcome::TurnEnded
            } else {
                SignalOutcome::Continuing
            }
        }
    }
}

/// Applies every signal that is already queued. Returns true when a turn ended without retry.
#[cfg(test)]
pub(in crate::interactive) fn drain_agent_signals(
    agent_rx: &mut tokio::sync::mpsc::UnboundedReceiver<AgentSignal>,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) -> bool {
    let mut turn_ended = false;
    const MAX_SIGNALS_PER_TICK: usize = 256;
    let mut processed = 0usize;
    while processed < MAX_SIGNALS_PER_TICK {
        let Ok(signal) = agent_rx.try_recv() else {
            break;
        };
        processed += 1;
        if apply_agent_signal(signal, session, state) {
            turn_ended = true;
        }
    }
    turn_ended
}

/// Records frozen thinking elapsed time once thinking ends (or text begins streaming),
/// leaving any previously recorded timestamp untouched.
fn record_thinking_elapsed_if_missing(state: &mut InteractiveState) {
    let Some(started) = *mehh_ai::lock_recover(&state.turn_started_at) else {
        return;
    };
    let last_user_idx = state
        .items
        .iter()
        .rposition(|i| matches!(i, TranscriptItem::User(_)));
    let Some(idx) = state
        .items
        .iter()
        .rposition(|it| matches!(it, TranscriptItem::Assistant { thinking, .. } if !thinking.is_empty()))
        .filter(|&a_idx| {
            last_user_idx.is_none_or(|u_idx| a_idx > u_idx)
                && state.turn_start_idx.is_none_or(|start_idx| a_idx >= start_idx)
        })
    else {
        return;
    };
    let elapsed_ms = std::time::Instant::now()
        .saturating_duration_since(started)
        .as_millis() as u64;
    mehh_ai::lock_recover(&state.thinking_elapsed)
        .entry(idx)
        .or_insert(elapsed_ms);
}

/// Applies a [`SignalOutcome`] transition consistently across both the main event
/// loop and signal draining. Returns `true` when turn running state or timestamps changed.
pub(in crate::interactive) fn apply_signal_outcome(
    outcome: SignalOutcome,
    state: &mut InteractiveState,
    turn_running: &mut bool,
) -> bool {
    match outcome {
        SignalOutcome::TurnEnded => {
            *turn_running = false;
            state.fg_op_handle = None;
            state.fg_prep_had_mcp_refresh = false;
            let finished = std::time::Instant::now();
            *mehh_ai::lock_recover(&state.turn_completed_at) = Some(finished);
            let last_user_idx = state
                .items
                .iter()
                .rposition(|i| matches!(i, TranscriptItem::User(_)));
            if let (Some(started), Some(idx)) = (
                *mehh_ai::lock_recover(&state.turn_started_at),
                state
                    .items
                    .iter()
                    .rposition(|it| matches!(it, TranscriptItem::Assistant { .. }))
                    .filter(|&a_idx| {
                        last_user_idx.is_none_or(|u_idx| a_idx > u_idx)
                            && state.turn_start_idx.is_none_or(|start_idx| a_idx >= start_idx)
                    }),
            ) {
                mehh_ai::lock_recover(&state.thinking_elapsed)
                    .entry(idx)
                    .or_insert_with(|| finished.saturating_duration_since(started).as_millis() as u64);
            }
            true
        }
        SignalOutcome::BackgroundEnded => {
            *turn_running = false;
            state.fg_op_handle = None;
            state.fg_prep_had_mcp_refresh = false;
            *mehh_ai::lock_recover(&state.turn_completed_at) = Some(std::time::Instant::now());
            true
        }
        SignalOutcome::RetryStarted => {
            *turn_running = true;
            *mehh_ai::lock_recover(&state.turn_started_at) = Some(std::time::Instant::now());
            *mehh_ai::lock_recover(&state.turn_completed_at) = None;
            true
        }
        SignalOutcome::Continuing => false,
    }
}

/// Applies every queued signal in interactive mode, handling automatic overflow retries.
/// Returns `Some(is_still_running)` when turn state changed.
#[cfg(test)]
pub(in crate::interactive) async fn drain_agent_signals_async(
    agent_rx: &mut tokio::sync::mpsc::UnboundedReceiver<AgentSignal>,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
    mcp_manager: Option<&mut McpManager>,
) -> Option<bool> {
    drain_agent_signals_report_async(
        agent_rx,
        session,
        state,
        agent_tx,
        mcp_manager,
    )
    .await
    .0
}

pub(in crate::interactive) fn preprocess_prep_signal(
    signal: &mut AgentSignal,
    mcp_manager: Option<&mut McpManager>,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) {
    match signal {
        AgentSignal::ReadyForTurn(payload) => {
            let active_gen = payload.op_generation == state.active_fg_op_gen;
            if active_gen {
                state.fg_op_handle = None;
                state.fg_prep_had_mcp_refresh = false;
            }
            let active_and_live = active_gen && !payload.cancel.is_cancelled();
            if let Some(results) = payload.mcp_refresh_results.take() {
                if let Some(mgr) = mcp_manager {
                    if active_and_live {
                        let report = mgr.apply_fetched_server_tools(results);
                        let changed = report.changed;
                        let tools = mgr.tools().to_vec();
                        super::apply_mcp_refresh_report(
                            report,
                            tools,
                            session,
                            state,
                        );
                        if changed {
                            state.mcp_summaries = mgr.summaries().to_vec();
                        }
                    } else {
                        mgr.mark_tools_dirty();
                    }
                }
            }
        }
        AgentSignal::PrepFailed {
            op_generation,
            restore_editor_text,
            had_mcp_refresh,
            ..
        } => {
            if *had_mcp_refresh {
                if let Some(mgr) = mcp_manager {
                    mgr.mark_tools_dirty();
                }
            }
            if *op_generation == state.active_fg_op_gen {
                state.fg_op_handle = None;
                state.fg_prep_had_mcp_refresh = false;
                if let Some(orig) = restore_editor_text.take() {
                    let expected_user = state.last_prompt_text.clone();
                    let _ = state.pop_last_matching_item(|it| {
                        matches!(it, TranscriptItem::User(u) if Some(u.as_str()) == expected_user.as_deref())
                    });
                    state.pending_restore_editor_text = Some(orig);
                }
            }
        }
        AgentSignal::PrepAborted {
            op_generation,
            had_mcp_refresh,
        } => {
            if *op_generation == state.active_fg_op_gen {
                state.fg_op_handle = None;
                state.fg_prep_had_mcp_refresh = false;
            }
            if *had_mcp_refresh {
                if let Some(mgr) = mcp_manager {
                    mgr.mark_tools_dirty();
                }
            }
        }
        _ => {}
    }
}

/// Applies every queued signal in interactive mode and also reports whether any signal was drained.
pub(in crate::interactive) async fn drain_agent_signals_report_async(
    agent_rx: &mut tokio::sync::mpsc::UnboundedReceiver<AgentSignal>,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
    mut mcp_manager: Option<&mut McpManager>,
) -> (Option<bool>, bool) {
    let mut next_running = None;
    let mut running = false;
    let mut processed_any = false;
    const MAX_SIGNALS_PER_TICK: usize = 256;
    let mut processed = 0usize;
    while processed < MAX_SIGNALS_PER_TICK {
        let Ok(mut signal) = agent_rx.try_recv() else {
            break;
        };
        processed += 1;
        processed_any = true;
        preprocess_prep_signal(
            &mut signal,
            mcp_manager.as_deref_mut(),
            session,
            state,
        );
        if matches!(signal, AgentSignal::FileCompletionWarmed) {
            state.file_completion_warmed = true;
            continue;
        }
        if let AgentSignal::McpStartupConnected { generation, result } = signal {
            state.pending_startup_mcp = Some((generation, *result));
            continue;
        }
        if let AgentSignal::McpReconnected {
            generation,
            outcomes,
        } = signal
        {
            super::tasks::finish_mcp_reconnect_signal(
                generation,
                outcomes,
                mcp_manager.as_deref_mut(),
                session,
                state,
            )
            .await;
            if super::maybe_launch_pending_startup_prompt(session, state, agent_tx, &mut running)
                .await
            {
                next_running = Some(running);
            }
            continue;
        }
        if let AgentSignal::McpReconnectPanicked { generation } = signal {
            super::tasks::finish_mcp_reconnect_panicked_signal(generation, state);
            if super::maybe_launch_pending_startup_prompt(session, state, agent_tx, &mut running)
                .await
            {
                next_running = Some(running);
            }
            continue;
        }
        if let AgentSignal::McpSandboxReconnected {
            generation,
            outcomes,
        } = signal
        {
            super::tasks::finish_mcp_sandbox_reconnect_signal(
                generation,
                outcomes,
                mcp_manager.as_deref_mut(),
                session,
                state,
            )
            .await;
            if super::maybe_launch_pending_startup_prompt(session, state, agent_tx, &mut running)
                .await
            {
                next_running = Some(running);
            }
            continue;
        }
        if let AgentSignal::McpSandboxReconnectPanicked {
            generation,
            servers,
        } = signal
        {
            super::tasks::finish_mcp_sandbox_reconnect_panicked_signal(
                generation,
                servers,
                mcp_manager.as_deref_mut(),
                session,
                state,
            )
            .await;
            if super::maybe_launch_pending_startup_prompt(session, state, agent_tx, &mut running)
                .await
            {
                next_running = Some(running);
            }
            continue;
        }
        let outcome = handle_agent_signal_async(signal, session, state, agent_tx).await;
        if apply_signal_outcome(outcome, state, &mut running) {
            next_running = Some(running);
        }
    }
    (next_running, processed_any)
}
