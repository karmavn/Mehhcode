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

#[test]
fn split_compaction_file_trailer_ignores_body_mentions() {
    let summary = "Body mentions:\n\n<read-files>\nexample.rs\n\nMore body.\n\n<modified-files>\nsrc/real.rs\n</modified-files>";
    let (body, trailer) = super::split_compaction_file_trailer(summary);
    assert_eq!(body, "Body mentions:\n\n<read-files>\nexample.rs\n\nMore body.");
    assert_eq!(trailer, "\n\n<modified-files>\nsrc/real.rs\n</modified-files>");

    let both = "Summary\n\n<read-files>\nsrc/a.rs\n</read-files>\n\n<modified-files>\nsrc/b.rs\n</modified-files>";
    let (body2, trailer2) = super::split_compaction_file_trailer(both);
    assert_eq!(body2, "Summary");
    assert_eq!(
        trailer2,
        "\n\n<read-files>\nsrc/a.rs\n</read-files>\n\n<modified-files>\nsrc/b.rs\n</modified-files>"
    );

    let unclosed = "Summary mentioning\n\n<read-files>\nsrc/a.rs";
    let (body3, trailer3) = super::split_compaction_file_trailer(unclosed);
    assert_eq!(body3, unclosed);
    assert_eq!(trailer3, "");
}
