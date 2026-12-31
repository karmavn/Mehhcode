//! Automatic branch summarization for session tree navigation.

use anyhow::Result;
use std::collections::HashSet;
use tokio_util::sync::CancellationToken;

use crate::compaction::{
    collect_read_and_modified_files, estimate_message_tokens, run_summarization_request,
    serialize_conversation, SummarizationRequest,
};
use crate::session::{SessionEntry, SessionEntryKind, SessionManager};
use mehh_ai::{LlmProvider, Message, Model, UserContent, UserMessage};

pub const BRANCH_SUMMARY_PREAMBLE: &str = r#"The user explored a different conversation branch before returning here.
Summary of that exploration:

"#;

pub const BRANCH_SUMMARY_PROMPT: &str = r#"Create a structured summary of this conversation branch for context when returning later.

Use this EXACT format:

## Goal
[What was the user trying to accomplish in this branch?]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned]
- [Or "(none)" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Work that was started but not finished]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [What should happen next to continue this work]

Keep each section concise. Preserve exact file paths, function names, and error messages."#;

#[derive(Debug, Clone, PartialEq)]
pub struct CollectEntriesResult {
    pub entries: Vec<SessionEntry>,
    pub common_ancestor_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BranchPreparation {
    pub messages: Vec<Message>,
    pub read_files: Vec<String>,
    pub modified_files: Vec<String>,
    pub total_tokens: usize,
}

/// Collects entries that should be summarized when navigating from `old_leaf_id` to `target_id`.
pub fn collect_entries_for_branch_summary(
    session: &SessionManager,
    old_leaf_id: Option<&str>,
    target_id: &str,
) -> CollectEntriesResult {
    let old_leaf = match old_leaf_id {
        Some(id) if !id.is_empty() => id,
        _ => {
            return CollectEntriesResult {
                entries: Vec::new(),
                common_ancestor_id: None,
            }
        }
    };

    let mut old_path: Vec<&SessionEntry> = Vec::new();
    let mut curr = Some(old_leaf);
    let mut old_path_set: HashSet<&str> = HashSet::new();

    while let Some(id) = curr {
        if let Some(entry) = session.get_entry(id) {
            if !old_path_set.insert(entry.id.as_str()) {
                break;
            }
            old_path.push(entry);
            curr = entry.parent_id.as_deref();
        } else {
            break;
        }
    }

    let mut target_path: Vec<&SessionEntry> = Vec::new();
    let mut curr_t = Some(target_id);
    let mut target_visited: HashSet<&str> = HashSet::new();
    while let Some(id) = curr_t {
        if let Some(entry) = session.get_entry(id) {
            if !target_visited.insert(entry.id.as_str()) {
                break;
            }
            target_path.push(entry);
            curr_t = entry.parent_id.as_deref();
        } else {
            break;
        }
    }
    target_path.reverse();

    let mut common_ancestor_id: Option<String> = None;
    for entry in target_path.iter().rev() {
        if old_path_set.contains(entry.id.as_str()) {
            common_ancestor_id = Some(entry.id.clone());
            break;
        }
    }

    let mut entries = Vec::new();
    for entry in old_path {
        if Some(entry.id.as_str()) == common_ancestor_id.as_deref() {
            break;
        }
        entries.push(entry.clone());
    }
    entries.reverse();

    CollectEntriesResult {
        entries,
        common_ancestor_id,
    }
}

/// Prepares branch entries into messages, trims to token budget, and extracts read/modified file paths.
pub fn prepare_branch_entries(entries: &[SessionEntry], token_budget: usize) -> BranchPreparation {
    let edits = crate::session::collect_context_edits(entries);

    let mut removed_result_ids: HashSet<String> = HashSet::new();
    let mut removed_call_ids: HashSet<String> = HashSet::new();
    // Pre-scan all entries so `ToolResult`s whose owning `Assistant` entry was
    // elided by `ContextEdit::None` are dropped even if the `Assistant` sits
    // outside the token-budget stop point.
    for entry in entries {
        if edits.get(entry.id.as_str()).is_some_and(|rep| rep.is_none()) {
            if let SessionEntryKind::Message {
                message: Message::Assistant(a),
            } = &entry.kind
            {
                for b in &a.content {
                    if let mehh_ai::AssistantContentBlock::ToolCall(tc) = b {
                        removed_call_ids.insert(tc.id.clone());
                    }
                }
            }
        }
    }
    let mut messages = Vec::new();
    let mut total_tokens = 0;

    let project_msg = |entry: &SessionEntry, removed_result_ids: &mut HashSet<String>| -> Option<Message> {
        crate::session::project_entry_with_edits(entry, &edits, removed_result_ids)
    };

    let push_within_budget = |messages: &mut Vec<Message>,
                              total_tokens: &mut usize,
                              msg: Message,
                              is_summary: bool,
                              allow_last_fallback: bool|
     -> bool {
        let entry_tokens = estimate_message_tokens(&msg);
        let within_budget = total_tokens.saturating_add(entry_tokens) <= token_budget;
        let allow_summary_overrun = is_summary && *total_tokens < (token_budget / 10) * 9;
        let must_keep_latest = allow_last_fallback && messages.is_empty();

        if !within_budget && !allow_summary_overrun && !must_keep_latest {
            return false;
        }
        messages.push(msg);
        *total_tokens = total_tokens.saturating_add(entry_tokens);
        within_budget
    };

    if let Some((comp_pos, summary, start_pos)) = crate::session::find_compaction_window(entries) {
        let comp_entry = &entries[comp_pos];

        let mut stopped = false;
        // 1. Newest entries after compaction first (reversed at the end).
        for entry in entries[comp_pos + 1..].iter().rev() {
            if let Some(msg) = project_msg(entry, &mut removed_result_ids) {
                let is_summary = matches!(entry.kind, SessionEntryKind::BranchSummary { .. });
                if !push_within_budget(&mut messages, &mut total_tokens, msg, is_summary, true) {
                    stopped = true;
                    break;
                }
            }
        }
        // 2. Kept slice [start_pos..comp_pos], deferring last-fallback to the compaction summary.
        if !stopped {
            for entry in entries[start_pos..comp_pos].iter().rev() {
                if let Some(msg) = project_msg(entry, &mut removed_result_ids) {
                    let is_summary = matches!(entry.kind, SessionEntryKind::BranchSummary { .. });
                    if !push_within_budget(&mut messages, &mut total_tokens, msg, is_summary, false) {
                        break;
                    }
                }
            }
        }
        // 3. Compaction summary goes before kept entries (pushed last, reversed first).
        let comp_ts = crate::session::parse_iso8601_or_now(&comp_entry.timestamp);
        let comp_msg = Message::User(UserMessage {
            content: UserContent::Text(format!(
                "The following is a summary of earlier conversation in this branch:\n\n<summary>\n{summary}\n</summary>"
            )),
            timestamp: comp_ts,
        });
        let _ = push_within_budget(&mut messages, &mut total_tokens, comp_msg, true, true);
    } else {
        for entry in entries.iter().rev() {
            if let Some(msg) = project_msg(entry, &mut removed_result_ids) {
                let is_summary = matches!(entry.kind, SessionEntryKind::BranchSummary { .. });
                if !push_within_budget(&mut messages, &mut total_tokens, msg, is_summary, true) {
                    break;
                }
            }
        }
    }
    messages.reverse();

    if !removed_result_ids.is_empty() || !removed_call_ids.is_empty() {
        messages.retain_mut(|msg| match msg {
            Message::ToolResult(tr) => !removed_call_ids.contains(&tr.tool_call_id),
            Message::Assistant(a) if !removed_result_ids.is_empty() => {
                a.content.retain(|block| match block {
                    mehh_ai::AssistantContentBlock::ToolCall(tc) => {
                        !removed_result_ids.contains(&tc.id)
                    }
                    _ => true,
                });
                !a.content.is_empty()
            }
            _ => true,
        });
        total_tokens = messages.iter().map(estimate_message_tokens).sum();
    }

    let (read_files, modified_files) = collect_read_and_modified_files(&messages);

    BranchPreparation {
        messages,
        read_files,
        modified_files,
        total_tokens,
    }
}

/// Generates a structured branch summary using an LLM call.
pub async fn generate_branch_summary(
    entries: &[SessionEntry],
    model: &Model,
    provider: &dyn LlmProvider,
    api_key: Option<&str>,
    custom_instructions: Option<&str>,
    reserve_tokens: Option<usize>,
    cancel: CancellationToken,
) -> Result<String> {
    let context_window = if model.context_window > 0 {
        model.context_window as usize
    } else {
        128_000
    };
    let reserve = reserve_tokens.unwrap_or(16_384);
    let token_budget = context_window.saturating_sub(reserve).max(1024);

    let prep = prepare_branch_entries(entries, token_budget);
    if prep.messages.is_empty() {
        return Ok("No content to summarize".to_string());
    }

    let serialized_conv = serialize_conversation(&prep.messages);
    run_summarization_request(
        SummarizationRequest {
            serialized_conv,
            previous_summary: None,
            prompt_template: BRANCH_SUMMARY_PROMPT,
            wrap_conversation_tag: true,
            custom_instructions,
            custom_instructions_prefix: "\n\nAdditional focus: ",
            verified_task_state: None,
            read_files: &prep.read_files,
            modified_files: &prep.modified_files,
            summary_preamble: Some(BRANCH_SUMMARY_PREAMBLE),
            empty_summary_error: "Branch summarization model returned empty summary",
            error_prefix: "Branch summarization",
            max_tokens: None,
        },
        model,
        provider,
        api_key,
        cancel,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use mehh_ai::{now_ms, ToolCall};

    #[test]
    fn collect_entries_for_branch_summary_stops_at_common_ancestor() {
        let mut session = SessionManager::in_memory(std::env::temp_dir());

        // Root entry m0
        let _m0 = session
            .append_message(Message::User(UserMessage {
                content: UserContent::Text("Root task".to_string()),
                timestamp: now_ms(),
            }))
            .unwrap();

        // Common ancestor m1
        let m1 = session
            .append_message(Message::Assistant(mehh_ai::faux_assistant_message(
                "Working on task",
            )))
            .unwrap();

        // Branch A (old branch): m2 -> m3
        let m2 = session
            .append_message(Message::User(UserMessage {
                content: UserContent::Text("Branch A step 1".to_string()),
                timestamp: now_ms(),
            }))
            .unwrap();
        let m3 = session
            .append_message(Message::Assistant(mehh_ai::faux_assistant_message(
                "Branch A step 2 done",
            )))
            .unwrap();

        // Switch to m1 and create Branch B (target): m4
        session.branch_from(&m1).unwrap();
        let m4 = session
            .append_message(Message::User(UserMessage {
                content: UserContent::Text("Branch B alternative".to_string()),
                timestamp: now_ms(),
            }))
            .unwrap();

        // When navigating from m3 (Branch A leaf) to m4 (Branch B leaf):
        // Common ancestor is m1.
        // Entries to summarize should be m2, m3 (in chronological order).
        let res = collect_entries_for_branch_summary(&session, Some(&m3), &m4);
        assert_eq!(res.common_ancestor_id.as_deref(), Some(m1.as_str()));
        assert_eq!(res.entries.len(), 2);
        assert_eq!(res.entries[0].id, m2);
        assert_eq!(res.entries[1].id, m3);
    }

    #[test]
    fn prepare_branch_entries_trims_to_budget_and_extracts_file_ops() {
        let mut entries = Vec::new();

        // Entry 1: User message
        entries.push(SessionEntry {
            id: "e1".to_string(),
            parent_id: None,
            timestamp: "2026-11-15T10:00:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::User(UserMessage {
                    content: UserContent::Text("Inspect files".to_string()),
                    timestamp: now_ms(),
                }),
            },
        });

        // Entry 2: Assistant reading foo.rs and modifying bar.rs
        let mut ast = mehh_ai::faux_assistant_message("Reading and editing");
        ast.content
            .push(mehh_ai::AssistantContentBlock::ToolCall(ToolCall {
                id: "c1".to_string(),
                name: "read".to_string(),
                arguments: [("path".to_string(), serde_json::json!("src/foo.rs"))]
                    .into_iter()
                    .collect(),
                arguments_error: None,
                thought_signature: None,
            }));
        ast.content
            .push(mehh_ai::AssistantContentBlock::ToolCall(ToolCall {
                id: "c2".to_string(),
                name: "edit".to_string(),
                arguments: [("path".to_string(), serde_json::json!("src/bar.rs"))]
                    .into_iter()
                    .collect(),
                arguments_error: None,
                thought_signature: None,
            }));
        entries.push(SessionEntry {
            id: "e2".to_string(),
            parent_id: Some("e1".to_string()),
            timestamp: "2026-11-15T10:01:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::Assistant(ast),
            },
        });
        entries.push(SessionEntry {
            id: "e3".to_string(),
            parent_id: Some("e2".to_string()),
            timestamp: "2026-11-15T10:02:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::ToolResult(mehh_ai::ToolResultMessage {
                    tool_call_id: "c1".to_string(),
                    tool_name: "read".to_string(),
                    content: vec![mehh_ai::ToolResultContentBlock::Text(
                        mehh_ai::TextContent {
                            text: "Contents of src/foo.rs loaded cleanly for inspection.".to_string(),
                            text_signature: None,
                        },
                    )],
                    details: None,
                    is_error: false,
                    duration_ms: None,
                    usage: None,
                    timestamp: now_ms(),
                }),
            },
        });
        entries.push(SessionEntry {
            id: "e4".to_string(),
            parent_id: Some("e3".to_string()),
            timestamp: "2026-11-15T10:03:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::ToolResult(mehh_ai::ToolResultMessage {
                    tool_call_id: "c2".to_string(),
                    tool_name: "edit".to_string(),
                    content: vec![mehh_ai::ToolResultContentBlock::Text(
                        mehh_ai::TextContent {
                            text: "Updated src/bar.rs successfully with requested change.".to_string(),
                            text_signature: None,
                        },
                    )],
                    details: None,
                    is_error: false,
                    duration_ms: None,
                    usage: None,
                    timestamp: now_ms(),
                }),
            },
        });

        let prep = prepare_branch_entries(&entries, 100_000);
        assert_eq!(prep.messages.len(), 4);
        assert_eq!(prep.read_files, vec!["src/foo.rs"]);
        assert_eq!(prep.modified_files, vec!["src/bar.rs"]);
        assert!(prep.total_tokens > 0);

        // Very small budget should trim older entries
        let prep_trimmed = prepare_branch_entries(&entries, 10);
        assert!(prep_trimmed.messages.len() <= 1);
    }

    #[test]
    fn prepare_branch_entries_includes_compaction_and_skips_dropped_file_ops() {
        let mut old_ast = mehh_ai::faux_assistant_message("z".repeat(400));
        old_ast
            .content
            .push(mehh_ai::AssistantContentBlock::ToolCall(ToolCall {
                id: "c_old".to_string(),
                name: "edit".to_string(),
                arguments: [("path".to_string(), serde_json::json!("src/dropped.rs"))]
                    .into_iter()
                    .collect(),
                arguments_error: None,
                thought_signature: None,
            }));

        let entries = vec![
            SessionEntry {
                id: "e1".to_string(),
                parent_id: None,
                timestamp: "2026-11-15T10:00:00.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::Assistant(old_ast),
                },
            },
            SessionEntry {
                id: "c1".to_string(),
                parent_id: Some("e1".to_string()),
                timestamp: "2026-11-15T10:01:00.000Z".to_string(),
                kind: SessionEntryKind::Compaction {
                    summary: "compacted checkpoint".to_string(),
                    first_kept_entry_id: "e1".to_string(),
                    tokens_before: 500,
                },
            },
        ];

        // Budget allows c1 (with overrun allowance) but drops e1:
        // e1's file ops must NOT leak into modified_files, and c1 must be included.
        let prep = prepare_branch_entries(&entries, 50);
        assert_eq!(prep.messages.len(), 1);
        assert!(prep.modified_files.is_empty());
        let conv = serialize_conversation(&prep.messages);
        assert!(conv.contains("compacted checkpoint"));
    }

    #[test]
    fn collect_entries_for_branch_summary_terminates_on_parent_cycle() {
        let dir = std::env::temp_dir().join(format!("mehh_bs_cycle_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cyclic.jsonl");
        {
            let mut s = SessionManager::open_file(&file, &dir).unwrap();
            s.append_message(Message::User(UserMessage {
                content: UserContent::Text("one".to_string()),
                timestamp: now_ms(),
            }))
            .unwrap();
        }
        // Rewrite with cyclic parentId links and reopen.
        let raw = std::fs::read_to_string(&file).unwrap();
        let header_line = raw.lines().next().unwrap();
        let e1 = serde_json::json!({
            "id": "n1",
            "parentId": "n2",
            "timestamp": "2026-11-15T10:00:00.000Z",
            "type": "message",
            "message": Message::User(UserMessage { content: UserContent::Text("a".into()), timestamp: 1 })
        });
        let e2 = serde_json::json!({
            "id": "n2",
            "parentId": "n1",
            "timestamp": "2026-11-15T10:01:00.000Z",
            "type": "message",
            "message": Message::User(UserMessage { content: UserContent::Text("b".into()), timestamp: 2 })
        });
        std::fs::write(&file, format!("{header_line}\n{e1}\n{e2}\n")).unwrap();
        let session = SessionManager::open_existing_file(&file, &dir).unwrap();
        let res = collect_entries_for_branch_summary(&session, Some("n1"), "n2");
        assert!(res.entries.len() <= 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn generate_branch_summary_clamps_small_model_budget_and_handles_oversized_last_entry() {
        let mut model = mehh_ai::faux_model();
        model.context_window = 8192; // <= 16k: previously saturating_sub(16_384) == 0 (unlimited!)

        let old_marker = "OLD_OUT_OF_BUDGET_MARKER";
        let entries = vec![
            SessionEntry {
                id: "e1".to_string(),
                parent_id: None,
                timestamp: "2026-11-15T10:00:00.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::User(UserMessage {
                        content: UserContent::Text(format!("{old_marker} {}", "a".repeat(20_000))),
                        timestamp: now_ms(),
                    }),
                },
            },
            SessionEntry {
                id: "e2".to_string(),
                parent_id: Some("e1".to_string()),
                timestamp: "2026-11-15T10:01:00.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::User(UserMessage {
                        content: UserContent::Text("RECENT_MARKER".to_string()),
                        timestamp: now_ms(),
                    }),
                },
            },
        ];

        let faux = mehh_ai::FauxProvider::with_responses(vec![
            mehh_ai::faux_assistant_message("## Goal\nTrimmed summary"),
        ]);
        let summary = generate_branch_summary(
            &entries,
            &model,
            &faux,
            None,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(summary.contains("Trimmed summary"));
        let req = faux.recorded_requests();
        let prompt = match &req[0].context.messages[0] {
            Message::User(u) => u.content.text(),
            _ => panic!("expected user"),
        };
        assert!(prompt.contains("RECENT_MARKER"));
        assert!(
            !prompt.contains(old_marker),
            "<= 16k model must not treat 0 budget as unlimited: {prompt}"
        );

        // Oversized single last entry must NOT return "No content to summarize"
        let oversized = vec![SessionEntry {
            id: "big".to_string(),
            parent_id: None,
            timestamp: "2026-11-15T10:02:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::User(UserMessage {
                    content: UserContent::Text("x".repeat(40_000)),
                    timestamp: now_ms(),
                }),
            },
        }];
        let faux2 = mehh_ai::FauxProvider::with_responses(vec![
            mehh_ai::faux_assistant_message("## Goal\nOversized handled"),
        ]);
        let sum2 = generate_branch_summary(
            &oversized,
            &model,
            &faux2,
            None,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_ne!(sum2, "No content to summarize");
        assert!(sum2.contains("Oversized handled"));
    }

    #[test]
    fn prepare_branch_entries_applies_context_edits() {
        let entries = vec![
            SessionEntry {
                id: "u1".to_string(),
                parent_id: None,
                timestamp: "2026-11-15T10:00:00.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::User(UserMessage {
                        content: UserContent::Text("secret hidden".to_string()),
                        timestamp: now_ms(),
                    }),
                },
            },
            SessionEntry {
                id: "u2".to_string(),
                parent_id: Some("u1".to_string()),
                timestamp: "2026-11-15T10:01:00.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::User(UserMessage {
                        content: UserContent::Text("original".to_string()),
                        timestamp: now_ms(),
                    }),
                },
            },
            SessionEntry {
                id: "ce1".to_string(),
                parent_id: Some("u2".to_string()),
                timestamp: "2026-11-15T10:02:00.000Z".to_string(),
                kind: SessionEntryKind::ContextEdit {
                    target_id: "u1".to_string(),
                    replacement: None,
                },
            },
            SessionEntry {
                id: "ce2".to_string(),
                parent_id: Some("ce1".to_string()),
                timestamp: "2026-11-15T10:03:00.000Z".to_string(),
                kind: SessionEntryKind::ContextEdit {
                    target_id: "u2".to_string(),
                    replacement: Some(crate::session::ContextEditReplacement {
                        content: crate::session::ContextEditableContent::Text(
                            "edited replacement".to_string(),
                        ),
                    }),
                },
            },
        ];

        let prep = prepare_branch_entries(&entries, 100_000);
        assert_eq!(prep.messages.len(), 1);
        match &prep.messages[0] {
            Message::User(u) => assert_eq!(u.content.text(), "edited replacement"),
            other => panic!("expected user message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn prepare_branch_entries_tracks_apply_patch_modified_files_and_skips_errors() {
        use mehh_agent::AgentTool;
        let dir = crate::TempTestDir::new("branch_apply_patch_files");
        std::fs::write(dir.path().join("branch_old.rs"), "one\n").unwrap();
        let patch_tool = mehh_tools::ApplyPatchTool::new(dir.path().to_path_buf());
        let patch_res = patch_tool
            .execute(
                "ap_br",
                serde_json::json!({
                    "patch": "*** Begin Patch\n*** Update File: branch_old.rs\n*** Move to: branch_new.rs\n@@\n-one\n+two\n*** End Patch\n"
                })
                .as_object()
                .unwrap()
                .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();

        let entries = vec![
            SessionEntry {
                id: "b1".to_string(),
                parent_id: None,
                timestamp: "2026-11-29T00:00:00Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::Assistant(mehh_ai::AssistantMessage {
                        content: vec![
                            mehh_ai::AssistantContentBlock::ToolCall(ToolCall {
                                id: "w_err".to_string(),
                                name: "write".to_string(),
                                arguments: serde_json::json!({ "path": "blocked.rs", "content": "x" })
                                    .as_object()
                                    .unwrap()
                                    .clone(),
                                arguments_error: None,
                                thought_signature: None,
                            }),
                            mehh_ai::AssistantContentBlock::ToolCall(ToolCall {
                                id: "ap_ok".to_string(),
                                name: "apply_patch".to_string(),
                                arguments: serde_json::json!({ "patch": "..." })
                                    .as_object()
                                    .unwrap()
                                    .clone(),
                                arguments_error: None,
                                thought_signature: None,
                            }),
                        ],
                        api: "faux".to_string(),
                        provider: "faux".to_string(),
                        model: "faux".to_string(),
                        response_id: None,
                        usage: mehh_ai::Usage::default(),
                        stop_reason: mehh_ai::StopReason::ToolUse,
                        error_message: None,
                        timestamp: now_ms(),
                    }),
                },
            },
            SessionEntry {
                id: "b2".to_string(),
                parent_id: Some("b1".to_string()),
                timestamp: "2026-11-29T00:00:01Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::ToolResult(mehh_ai::ToolResultMessage {
                        tool_call_id: "w_err".to_string(),
                        tool_name: "write".to_string(),
                        content: Vec::new(),
                        details: None,
                        is_error: true,
                        duration_ms: None,
                        usage: None,
                        timestamp: now_ms(),
                    }),
                },
            },
            SessionEntry {
                id: "b3".to_string(),
                parent_id: Some("b2".to_string()),
                timestamp: "2026-11-29T00:00:02Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::ToolResult(mehh_ai::ToolResultMessage {
                        tool_call_id: "ap_ok".to_string(),
                        tool_name: "apply_patch".to_string(),
                        content: patch_res.content,
                        details: patch_res.details,
                        is_error: false,
                        duration_ms: None,
                        usage: None,
                        timestamp: now_ms(),
                    }),
                },
            },
        ];

        let prep = prepare_branch_entries(&entries, 100_000);
        assert_eq!(
            prep.modified_files,
            vec!["branch_new.rs".to_string(), "branch_old.rs".to_string()]
        );
    }

    #[test]
    fn prepare_branch_entries_stops_at_first_kept_and_orders_compaction_first() {
        let mut pre_compact_ast = mehh_ai::faux_assistant_message("pre-compaction read");
        pre_compact_ast
            .content
            .push(mehh_ai::AssistantContentBlock::ToolCall(ToolCall {
                id: "pre_call".to_string(),
                name: "read".to_string(),
                arguments: [("path".to_string(), serde_json::json!("src/pre_compacted.rs"))]
                    .into_iter()
                    .collect(),
                arguments_error: None,
                thought_signature: None,
            }));

        let entries = vec![
            SessionEntry {
                id: "u0".to_string(),
                parent_id: None,
                timestamp: "2026-11-15T10:00:00.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::User(UserMessage {
                        content: UserContent::Text("PRE_COMPACT_RAW_MARKER".to_string()),
                        timestamp: now_ms(),
                    }),
                },
            },
            SessionEntry {
                id: "a0".to_string(),
                parent_id: Some("u0".to_string()),
                timestamp: "2026-11-15T10:00:30.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::Assistant(pre_compact_ast),
                },
            },
            SessionEntry {
                id: "a1".to_string(),
                parent_id: Some("a0".to_string()),
                timestamp: "2026-11-15T10:01:00.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::User(UserMessage {
                        content: UserContent::Text("KEPT_ENTRY_MARKER".to_string()),
                        timestamp: now_ms(),
                    }),
                },
            },
            SessionEntry {
                id: "c1".to_string(),
                parent_id: Some("a1".to_string()),
                timestamp: "2026-11-15T10:02:00.000Z".to_string(),
                kind: SessionEntryKind::Compaction {
                    summary: "COMPACTION_SUMMARY_MARKER".to_string(),
                    first_kept_entry_id: "a1".to_string(),
                    tokens_before: 500,
                },
            },
            SessionEntry {
                id: "u2".to_string(),
                parent_id: Some("c1".to_string()),
                timestamp: "2026-11-15T10:03:00.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::User(UserMessage {
                        content: UserContent::Text("POST_COMPACT_MARKER".to_string()),
                        timestamp: now_ms(),
                    }),
                },
            },
        ];

        let prep = prepare_branch_entries(&entries, 100_000);
        let texts: Vec<String> = prep
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::User(u) => Some(u.content.text()),
                _ => None,
            })
            .collect();

        assert_eq!(texts.len(), 3, "pre-compaction u0/a0 must not be duplicated: {texts:?}");
        assert!(texts[0].contains("COMPACTION_SUMMARY_MARKER"), "summary must come first: {texts:?}");
        assert_eq!(texts[1], "KEPT_ENTRY_MARKER");
        assert_eq!(texts[2], "POST_COMPACT_MARKER");
        assert!(
            prep.read_files.is_empty(),
            "pre-compaction read_files must not leak: {:?}",
            prep.read_files
        );
    }

    #[tokio::test]
    async fn summarize_branch_errors_on_empty_model_output_and_formats_plain_file_lists() {
        let faux = std::sync::Arc::new(mehh_ai::FauxProvider::new());
        faux.add_response(mehh_ai::faux_assistant_message("   "));
        let model = mehh_ai::faux_model();
        let entries = vec![
            SessionEntry {
                id: "u1".into(),
                parent_id: None,
                timestamp: "2026-01-01T00:00:00.000Z".into(),
                kind: SessionEntryKind::Message {
                    message: Message::User(UserMessage {
                        content: UserContent::Text("hello".into()),
                        timestamp: 1,
                    }),
                },
            },
            SessionEntry {
                id: "a1".into(),
                parent_id: Some("u1".into()),
                timestamp: "2026-01-01T00:00:01.000Z".into(),
                kind: SessionEntryKind::Message {
                    message: Message::Assistant(mehh_ai::faux_tool_call_message(vec![
                        ToolCall {
                            id: "tc_r".into(),
                            name: "read".into(),
                            arguments: serde_json::json!({"path": "src/a.rs"})
                                .as_object()
                                .unwrap()
                                .clone(),
                            arguments_error: None,
                            thought_signature: None,
                        },
                        ToolCall {
                            id: "tc_w".into(),
                            name: "write".into(),
                            arguments: serde_json::json!({"path": "src/b.rs", "content": "x"})
                                .as_object()
                                .unwrap()
                                .clone(),
                            arguments_error: None,
                            thought_signature: None,
                        },
                    ])),
                },
            },
            SessionEntry {
                id: "t1".into(),
                parent_id: Some("a1".into()),
                timestamp: "2026-01-01T00:00:02.000Z".into(),
                kind: SessionEntryKind::Message {
                    message: Message::ToolResult(mehh_ai::ToolResultMessage {
                        tool_call_id: "tc_r".into(),
                        tool_name: "read".into(),
                        content: vec![],
                        details: None,
                        is_error: false,
                        duration_ms: None,
                        usage: None,
                        timestamp: 2,
                    }),
                },
            },
            SessionEntry {
                id: "t2".into(),
                parent_id: Some("t1".into()),
                timestamp: "2026-01-01T00:00:03.000Z".into(),
                kind: SessionEntryKind::Message {
                    message: Message::ToolResult(mehh_ai::ToolResultMessage {
                        tool_call_id: "tc_w".into(),
                        tool_name: "write".into(),
                        content: vec![],
                        details: None,
                        is_error: false,
                        duration_ms: None,
                        usage: None,
                        timestamp: 3,
                    }),
                },
            },
        ];
        let err = generate_branch_summary(
            &entries,
            &model,
            faux.as_ref(),
            None,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("empty branch summary must return error instead of placeholder");
        assert!(err.to_string().to_lowercase().contains("empty"), "got: {err}");

        let faux2 = std::sync::Arc::new(mehh_ai::FauxProvider::new());
        faux2.add_response(mehh_ai::faux_assistant_message("Did X"));
        let summary = generate_branch_summary(
            &entries,
            &model,
            faux2.as_ref(),
            None,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            summary.contains("<read-files>\nsrc/a.rs\n</read-files>"),
            "got: {summary}"
        );
        assert!(
            summary.contains("<modified-files>\nsrc/b.rs\n</modified-files>"),
            "got: {summary}"
        );
    }

    #[tokio::test]
    async fn wave4a_generate_branch_summary_caps_custom_instructions_and_disables_reasoning() {
        let faux = std::sync::Arc::new(mehh_ai::FauxProvider::with_responses(vec![
            mehh_ai::faux_assistant_message("## Branch\nDone."),
        ]));
        let model = mehh_ai::Model {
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
        let entries = vec![SessionEntry {
            id: "u1".to_string(),
            parent_id: None,
            timestamp: "2026-11-15T10:00:00.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::User(UserMessage {
                    content: UserContent::Text("try alternative approach".to_string()),
                    timestamp: 1,
                }),
            },
        }];
        let huge_instructions = "J".repeat(20_000);
        let summary = generate_branch_summary(
            &entries,
            &model,
            faux.as_ref(),
            None,
            Some(&huge_instructions),
            Some(2_048),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(summary.contains("## Branch\nDone."), "got: {summary}");

        let reqs = faux.recorded_requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].options.reasoning,
            Some(mehh_ai::ThinkingLevel::Off),
            "branch summary must explicitly disable thinking when model supports it"
        );
        assert_eq!(
            reqs[0].options.cache_retention,
            Some(mehh_ai::CacheRetention::None),
            "one-shot branch summary must disable prompt cache writes"
        );
        assert_eq!(
            reqs[0].options.max_tokens,
            Some(4_096),
            "branch summary must cap max_tokens to 4096"
        );
        let prompt_len = match &reqs[0].context.messages[0] {
            Message::User(u) => u.content.text().chars().count(),
            _ => panic!("expected user prompt"),
        };
        assert!(
            prompt_len <= 6_000,
            "custom_instructions must be bounded in branch summarization, got {prompt_len} chars"
        );
    }

    #[test]
    fn prepare_branch_entries_preserves_budget_trimmed_tool_result_and_drops_edited_call_result() {
        let mk_ast = |id: &str, parent: Option<&str>, call_id: &str, text: &str| {
            let mut ast = mehh_ai::faux_assistant_message(text);
            ast.content.push(mehh_ai::AssistantContentBlock::ToolCall(ToolCall {
                id: call_id.to_string(),
                name: "read".to_string(),
                arguments: serde_json::Map::new(),
                arguments_error: None,
                thought_signature: None,
            }));
            SessionEntry {
                id: id.to_string(),
                parent_id: parent.map(str::to_string),
                timestamp: "2026-11-15T10:00:00.000Z".to_string(),
                kind: SessionEntryKind::Message {
                    message: Message::Assistant(ast),
                },
            }
        };
        let mk_tr = |id: &str, parent: &str, call_id: &str, text: &str| SessionEntry {
            id: id.to_string(),
            parent_id: Some(parent.to_string()),
            timestamp: "2026-11-15T10:00:01.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::ToolResult(mehh_ai::ToolResultMessage {
                    tool_call_id: call_id.to_string(),
                    tool_name: "read".to_string(),
                    content: vec![mehh_ai::ToolResultContentBlock::Text(
                        mehh_ai::TextContent {
                            text: text.to_string(),
                            text_signature: None,
                        },
                    )],
                    details: None,
                    is_error: false,
                    duration_ms: None,
                    usage: None,
                    timestamp: now_ms(),
                }),
            },
        };

        // ast_trimmed falls outside token budget (~100 tokens), while tr_kept fits inside budget.
        // ast_edited is explicitly hidden via ContextEdit::None, so tr_orphaned_by_edit MUST be removed.
        let entries = vec![
            mk_ast("ast_trimmed", None, "tc_trimmed", &"old ".repeat(200)),
            mk_tr("tr_kept", "ast_trimmed", "tc_trimmed", "kept result"),
            mk_ast("ast_edited", Some("tr_kept"), "tc_edited", "edited ast"),
            mk_tr("tr_orphaned_by_edit", "ast_edited", "tc_edited", "drop me"),
            SessionEntry {
                id: "ce_hide".to_string(),
                parent_id: Some("tr_orphaned_by_edit".to_string()),
                timestamp: "2026-11-15T10:00:02.000Z".to_string(),
                kind: SessionEntryKind::ContextEdit {
                    target_id: "ast_edited".to_string(),
                    replacement: None,
                },
            },
        ];

        let prep = prepare_branch_entries(&entries, 40);
        assert_eq!(prep.messages.len(), 1);
        assert!(matches!(
            &prep.messages[0],
            Message::ToolResult(tr) if tr.tool_call_id == "tc_trimmed"
        ));
    }
}
