use super::super::*;
use super::{apply_test_request_update};
use mehh_agent::AgentTool;
use mehh_ai::faux_model;
use mehh_ai::StopReason;
use mehh_ai::UserContent;
use mehh_ai::UserMessage;
use crate::SessionEntryKind;

#[test]
fn workflow_handoff_once_after_profile_change() {
    if option_env!("MEHH_BENCH_VARIANT").is_some() { return; }
    let dir = std::env::temp_dir().join(uuid::Uuid::now_v7().to_string());
    let mut session = AgentSession::new_with_trust(
        dir.clone(), faux_model(), Arc::new(mehh_ai::FauxProvider::default()),
        SessionManager::in_memory(&dir), Settings::default(), true,
    );
    session.set_harness_profile_explicit(crate::HarnessProfile::Guided);
    assert!(session.compaction_handoff_options().is_none());
    session.workflow = crate::workflow::Workflow::Code;
    let sections = session.compaction_handoff_options().unwrap();
    assert_eq!(sections.matches("## Verification Status").count(), 1);
    session.set_harness_profile_explicit(crate::HarnessProfile::Minimal);
    assert!(session.compaction_handoff_options().is_none());
}

#[tokio::test]
async fn test_reactive_overflow_auto_compaction_recovers() {
    let dir =
        std::env::temp_dir().join(format!("agent_session_overflow_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();

    let mut sm = SessionManager::in_memory(&dir);
    for i in 0..4 {
        sm.append_message(Message::User(UserMessage {
            content: UserContent::Text(format!("prior prompt {i}: {}", "data ".repeat(800))),
            timestamp: now_ms(),
        }))
        .unwrap();
        sm.append_message(Message::Assistant(mehh_ai::faux_assistant_message(
            format!("prior reply {i}: {}", "reply ".repeat(800)),
        )))
        .unwrap();
    }

    // Responses consumed FIFO:
    // 1) Initial prompt -> context overflow error
    // 2) Compaction summary response
    // 3) Retry prompt -> final success
    let faux = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::AssistantMessage {
            content: vec![mehh_ai::AssistantContentBlock::Text(mehh_ai::TextContent {
                text: String::new(),
                text_signature: None,
            })],
            api: "faux".to_string(),
            provider: "faux".to_string(),
            model: "faux-model".to_string(),
            response_id: None,
            usage: mehh_ai::Usage::default(),
            stop_reason: StopReason::Error,
            error_message: Some("prompt is too long: exceeded context length".to_string()),
            timestamp: now_ms(),
        },
        mehh_ai::faux_assistant_message("## Goal\nCompacted summary."),
        mehh_ai::faux_assistant_message("Recovered after compaction!"),
    ]));

    let mut model = faux_model();
    model.context_window = 200_000;
    let mut session = AgentSession::new(
        dir.clone(),
        model,
        faux,
        sm,
        Settings {
            auto_compact: None, // spec default: enabled (true)
            ..Settings::default()
        },
    );

    let msgs = session.prompt("continue", None).await.unwrap();
    let last = msgs.last().unwrap();
    match last {
        Message::Assistant(a) => {
            assert_eq!(a.stop_reason, StopReason::Stop);
            assert_eq!(a.text_content(), "Recovered after compaction!");
        }
        _ => panic!("expected assistant message"),
    }
    assert!(session
        .session
        .entries()
        .iter()
        .any(|e| { matches!(e.kind, crate::session::SessionEntryKind::Compaction { .. }) }));

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn navigate_tree_with_summarize_generates_and_appends_branch_summary() {
    let temp_dir =
        std::env::temp_dir().join(format!("agent_session_tree_{}", uuid::Uuid::now_v7()));
    let mut session = AgentSession::new(
        temp_dir.clone(),
        faux_model(),
        Arc::new(mehh_ai::FauxProvider::default()),
        SessionManager::in_memory(&temp_dir),
        Settings::default(),
    );

    // Root entry m0
    let m0 = session
        .session_mut()
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("Initial prompt".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    // Branch A entries: m1, m2
    let _m1 = session
        .session_mut()
        .append_message(Message::Assistant(mehh_ai::faux_assistant_message(
            "Working on branch A",
        )))
        .unwrap();
    let m2 = session
        .session_mut()
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("Follow up on branch A".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    // Switch to m0 without summary (creating branch B)
    session.navigate_tree(&m0, false, None).await.unwrap();
    let m3 = session
        .session_mut()
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("Branch B work".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    // Now from m3, navigate to m2 with summarize = true!
    let summary_opt = session.navigate_tree(&m2, true, None).await.unwrap();
    assert!(summary_opt.is_some());

    // Check active branch entries: leaf should now have branch summary
    let active = session.session().active_path_entries();
    let last_entry = active.last().unwrap();
    match &last_entry.kind {
        SessionEntryKind::BranchSummary { from_id, summary } => {
            assert_eq!(from_id, &m3);
            assert!(!summary.is_empty());
        }
        _ => panic!("Expected BranchSummary as newest entry on active branch"),
    }

    let _ = std::fs::remove_dir_all(temp_dir);
}

#[tokio::test]
async fn compact_and_navigate_tree_respect_active_cancel() {
    let dir = crate::TempTestDir::new("cancel_compact_nav");
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    let u1 = session
        .session_mut()
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("u1".into()),
            timestamp: now_ms(),
        }))
        .unwrap();
    let _a1 = session
        .session_mut()
        .append_message(Message::Assistant(mehh_ai::faux_assistant_message("a1")))
        .unwrap();

    let pre_cancel = CancellationToken::new();
    pre_cancel.cancel();
    *session.active_cancel_slot().lock().unwrap() = Some(pre_cancel);
    let err = session
        .compact(None)
        .await
        .expect_err("compact must abort when active_cancel is cancelled");
    assert!(err.to_string().contains("aborted"));
    *session.active_cancel_slot().lock().unwrap() = None;

    // Branch back to u1 and add branch B, then test navigate_tree cancellation
    session.session_mut().branch_from(&u1).unwrap();
    let _u2 = session
        .session_mut()
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("u2".into()),
            timestamp: now_ms(),
        }))
        .unwrap();
    let pre_cancel_nav = CancellationToken::new();
    pre_cancel_nav.cancel();
    *session.active_cancel_slot().lock().unwrap() = Some(pre_cancel_nav);
    let err_nav = session
        .navigate_tree(&u1, true, None)
        .await
        .expect_err("navigate_tree must abort when active_cancel is cancelled");
    assert!(err_nav.to_string().contains("aborted"));
    *session.active_cancel_slot().lock().unwrap() = None;
}

#[tokio::test]
async fn b2_classifier_json_budget() {
    use crate::tool_inspection::{AutoClassifierDecision, AutoModeClassifier, ToolInspectionContext};

    let dir = crate::TempTestDir::new("classifier_json_budget");
    for size in [1199, 1200, 1201] {
        let provider = Arc::new(FauxProvider::with_responses(vec![
            mehh_ai::faux_assistant_message("ALLOW"),
        ]));
        let classifier = LlmAutoModeClassifier::new(
            Arc::new(RwLock::new(Some(AuxiliaryTarget {
                model: faux_model(),
                provider: provider.clone(),
                api_key: None,
            }))),
            Arc::new(RwLock::new(None)),
        );
        let mut args = serde_json::Map::new();
        let base = "tiếng Việt \"quoted\"";
        args.insert("command".into(), serde_json::json!(base));
        let padding = size - serde_json::to_vec(&args).unwrap().len();
        args.insert("command".into(), serde_json::json!(format!("{base}{}", "x".repeat(padding))));
        assert_eq!(serde_json::to_vec(&args).unwrap().len(), size);
        let ctx = ToolInspectionContext {
            tool_call_id: "budget".into(),
            tool_name: "bash".into(),
            args,
            is_read_only: Some(false),
            cwd: dir.path().to_path_buf(),
            origin: None,
        };
        let decision = classifier.classify(&ctx, &[], &CancellationToken::new()).await;
        if size <= 1200 {
            assert!(matches!(decision, AutoClassifierDecision::Allow), "size {size}");
        } else {
            assert!(matches!(decision, AutoClassifierDecision::RequireApproval { .. }), "size {size}");
        }
        let requests = provider.recorded_requests();
        assert_eq!(requests.len(), usize::from(size <= 1200));
        if let Some(request) = requests.first() {
            let Message::User(user) = &request.context.messages[0] else { panic!("expected user prompt") };
            let UserContent::Text(text) = &user.content else { panic!("expected text") };
            assert!(text.ends_with(&serde_json::to_string(&ctx.args).unwrap()));
        }
    }
}

#[test]
fn can_retry_overflow_from_scratch_checks_clean_turn_zero() {
    let u = Message::User(UserMessage {
        content: UserContent::Text("hi".to_string()),
        timestamp: 1,
    });
    let a = Message::Assistant(mehh_ai::faux_assistant_message("err"));
    assert!(can_retry_overflow_from_scratch(&[u.clone(), a.clone()]));
    assert!(!can_retry_overflow_from_scratch(std::slice::from_ref(&a)));
    assert!(!can_retry_overflow_from_scratch(&[
        u.clone(),
        a.clone(),
        u.clone(),
        a.clone(),
    ]));
    assert!(!can_retry_overflow_from_scratch(&[a.clone(), a]));
}

#[tokio::test]
async fn prompt_content_overflow_after_non_tool_turn_preserves_prefix_via_case_b() {
    let dir = crate::TempTestDir::new("c11_non_tool_overflow");
    let mut sm = SessionManager::in_memory(dir.path());
    for i in 0..3 {
        sm.append_message(Message::User(UserMessage {
            content: UserContent::Text(format!("prior {i}: {}", "word ".repeat(600))),
            timestamp: now_ms(),
        }))
        .unwrap();
        sm.append_message(Message::Assistant(mehh_ai::faux_assistant_message(
            format!("reply {i}: {}", "word ".repeat(600)),
        )))
        .unwrap();
    }

    // Turn 0 succeeds without tool calls; follow-up drains into Turn 1 which overflows;
    // Compaction summarizes history; Case B continuation produces final reply.
    let faux = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("Turn 0 completed without tools"),
        mehh_ai::AssistantMessage {
            content: Vec::new(),
            api: "faux".to_string(),
            provider: "faux".to_string(),
            model: "faux-model".to_string(),
            response_id: None,
            usage: mehh_ai::Usage::default(),
            stop_reason: StopReason::Error,
            error_message: Some("prompt is too long: exceeded context length".to_string()),
            timestamp: now_ms(),
        },
        mehh_ai::faux_assistant_message("## Goal\nCompacted summary."),
        mehh_ai::faux_assistant_message("Continued after follow-up overflow"),
    ]));

    let mut model = faux_model();
    model.context_window = 200_000;
    let mut session = AgentSession::new(
        dir.path().to_path_buf(),
        model,
        faux,
        sm,
        Settings {
            auto_compact: None,
            ..Settings::default()
        },
    );
    session.follow_up("follow-up task");

    let msgs = session.prompt("initial task", None).await.unwrap();
    let texts: Vec<String> = msgs
        .iter()
        .filter_map(|m| match m {
            Message::Assistant(a) => Some(a.text_content()),
            Message::User(u) => Some(u.content.text()),
            _ => None,
        })
        .collect();
    assert!(
        texts.iter().any(|t| t == "Turn 0 completed without tools"),
        "Case B must preserve Turn 0 reply: {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t == "follow-up task"),
        "Case B must preserve drained follow-up message: {texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t == "Continued after follow-up overflow"),
        "Case B continuation must complete: {texts:?}"
    );
}

#[tokio::test]
async fn b3_cancel_case_b() {
    for cancel_preparation in [false, true] {
        let dir = crate::TempTestDir::new("cancel_case_b");
        let mut sm = SessionManager::in_memory(dir.path());
        for i in 0..3 {
            sm.append_message(Message::User(UserMessage {
                content: UserContent::Text(format!("prior {i}: {}", "word ".repeat(600))),
                timestamp: now_ms(),
            })).unwrap();
            sm.append_message(Message::Assistant(mehh_ai::faux_assistant_message("word ".repeat(600)))).unwrap();
        }
        let mut overflow = mehh_ai::faux_assistant_message("");
        overflow.stop_reason = StopReason::Error;
        overflow.error_message = Some("prompt is too long: exceeded context length".into());
        let provider = Arc::new(FauxProvider::with_responses(vec![
            mehh_ai::faux_assistant_message("completed"), overflow,
            mehh_ai::faux_assistant_message("## Goal\nsummary"),
            mehh_ai::faux_assistant_message("unexpected retry"),
        ]));
        let mut model = faux_model();
        model.context_window = 200_000;
        let mut session = AgentSession::new(dir.path().to_path_buf(), model, provider.clone(), sm, Settings::default());
        session.follow_up("follow-up task");
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        let (pre_tx, pre_rx) = tokio::sync::oneshot::channel();
        session.persist_gate = Some((ready_tx, resume_rx));
        session.pre_cancel_tx = Some(pre_tx);
        let slot = session.active_cancel.clone();
        let control = async {
            let pre = pre_rx.await.unwrap();
            ready_rx.await.unwrap();
            let token = mehh_ai::lock_recover(&slot).clone();
            if cancel_preparation {
                pre.cancel();
            } else if let Some(token) = &token {
                token.cancel();
            }
            let _ = resume_tx.send(());
            token
        };
        let (result, token_at_checkpoint) = tokio::time::timeout(
            std::time::Duration::from_secs(2), async {
                tokio::join!(session.prompt("initial task", None), control)
            },
        ).await.unwrap();
        assert!(token_at_checkpoint.is_some(), "cancellation slot disappeared during persist");
        assert!(result.unwrap_err().to_string().to_lowercase().contains("aborted"));
        assert_eq!(provider.recorded_requests().len(), 2, "must not compact or retry");
        assert!(!session.is_active());
    }
}

#[tokio::test]
async fn b3_cancel_case_b_compaction_and_retry() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct GatedProvider {
        inner: FauxProvider,
        calls: AtomicUsize,
        stop_at: usize,
        reached: tokio::sync::mpsc::UnboundedSender<CancellationToken>,
    }
    impl LlmProvider for GatedProvider {
        fn stream(&self, model: &Model, context: &mehh_ai::Context, options: &mehh_ai::StreamOptions, cancel: CancellationToken) -> mehh_ai::AssistantEventStream {
            if self.calls.fetch_add(1, Ordering::SeqCst) == self.stop_at {
                let (sender, stream) = mehh_ai::create_event_stream();
                let _ = self.reached.send(cancel.clone());
                let mut message = mehh_ai::AssistantMessage::empty_for_model(model);
                tokio::spawn(async move {
                    cancel.cancelled().await;
                    message.stop_reason = StopReason::Aborted;
                    message.error_message = Some("Operation aborted".into());
                    let _ = sender.send(mehh_ai::AssistantMessageEvent::Error { reason: StopReason::Aborted, error: message }).await;
                });
                stream
            } else {
                self.inner.stream(model, context, options, cancel)
            }
        }
    }
    #[derive(Debug)]
    struct CountingTool {
        runs: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl AgentTool for CountingTool {
        fn name(&self) -> &str { "side_effect" }
        fn description(&self) -> &str { "counts invocations" }
        fn parameters(&self) -> serde_json::Value { serde_json::json!({ "type": "object" }) }
        async fn execute(
            &self,
            _call_id: &str,
            _params: serde_json::Map<String, serde_json::Value>,
            _cancel: CancellationToken,
            _on_update: Option<mehh_agent::AgentToolUpdateCallback>,
        ) -> Result<mehh_agent::AgentToolResult, String> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Ok(mehh_agent::AgentToolResult::text("executed once"))
        }
    }
    for (case_b, cancel_compaction) in [(true, true), (true, false), (false, false)] {
        let dir = crate::TempTestDir::new("cancel_overflow_stage");
        let mut sm = SessionManager::in_memory(dir.path());
        for i in 0..3 {
            sm.append_message(Message::User(UserMessage { content: UserContent::Text(format!("old {i}: {}", "word ".repeat(600))), timestamp: now_ms() })).unwrap();
            sm.append_message(Message::Assistant(mehh_ai::faux_assistant_message("word ".repeat(600)))).unwrap();
        }
        let inner = FauxProvider::new();
        if case_b {
            let mut call_msg = mehh_ai::faux_assistant_message("running tool");
            call_msg.stop_reason = StopReason::ToolUse;
            call_msg.content.push(mehh_ai::AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
                id: "tc_b3".into(),
                name: "side_effect".into(),
                arguments: Default::default(),
                arguments_error: None,
                thought_signature: None,
            }));
            inner.add_response(call_msg);
            inner.add_response(mehh_ai::faux_assistant_message("completed"));
        }
        let mut overflow = mehh_ai::faux_assistant_message("");
        overflow.stop_reason = StopReason::Error;
        overflow.error_message = Some("prompt is too long: exceeded context length".into());
        inner.add_response(overflow);
        inner.add_response(mehh_ai::faux_assistant_message("## Goal\nsummary"));
        let stop_at = if case_b { 3 } else { 1 } + usize::from(!cancel_compaction);
        let (reached, mut reached_rx) = tokio::sync::mpsc::unbounded_channel();
        let provider = Arc::new(GatedProvider { inner, calls: AtomicUsize::new(0), stop_at, reached });
        let mut model = faux_model();
        model.context_window = 200_000;
        let tool_runs = Arc::new(AtomicUsize::new(0));
        let mut session = AgentSession::new(dir.path().to_path_buf(), model, provider.clone(), sm, Settings::default());
        session.set_tools(vec![Arc::new(CountingTool { runs: tool_runs.clone() })]);
        if case_b { session.follow_up("follow-up task"); }
        let slot = session.active_cancel_slot();
        let control = async {
            let retry_token = reached_rx.recv().await.unwrap();
            let active = mehh_ai::lock_recover(&slot).clone();
            if let Some(token) = &active { token.cancel(); } else { retry_token.cancel(); }
            (active.is_some(), retry_token.is_cancelled())
        };
        let (result, (slot_present, cancelled)) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(session.prompt("initial task", None), control)
        }).await.unwrap();
        assert!(slot_present && cancelled);
        if cancel_compaction { assert!(result.unwrap_err().to_string().to_lowercase().contains("abort")); }
        assert_eq!(provider.calls.load(Ordering::SeqCst), stop_at + 1);
        assert_eq!(tool_runs.load(Ordering::SeqCst), usize::from(case_b), "completed tool must not replay on Case B retry");
        assert!(!session.is_active());
    }
}

#[test]
fn is_overflow_turn_uses_worker_context_window_for_worker_model() {
    let dir = crate::TempTestDir::new("i9_worker_overflow");
    let mut lead = faux_model();
    lead.id = "lead-big".to_string();
    lead.provider = "anthropic".to_string();
    lead.context_window = 200_000;

    let mut worker = faux_model();
    worker.id = "worker-small".to_string();
    worker.provider = "openai".to_string();
    worker.context_window = 16_000;

    let session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        lead.clone(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    {
        let mut lw = session.lead_worker.lock().unwrap();
        lw.worker_model = Some(worker.clone());
        lw.worker_provider = Some(Arc::new(FauxProvider::new()));
    }

    let worker_ast = mehh_ai::AssistantMessage {
        content: Vec::new(),
        api: worker.api.clone(),
        provider: worker.provider.clone(),
        model: worker.id.clone(),
        response_id: None,
        usage: mehh_ai::Usage {
            input: 20_000,
            ..Default::default()
        },
        stop_reason: StopReason::Stop,
        error_message: None,
        timestamp: now_ms(),
    };
    assert!(
        session.is_overflow_turn(&[Message::Assistant(worker_ast)]),
        "worker overflow above worker 16k window must be detected even though lead window is 200k"
    );

    let lead_ast = mehh_ai::AssistantMessage {
        content: Vec::new(),
        api: lead.api.clone(),
        provider: lead.provider.clone(),
        model: lead.id.clone(),
        response_id: None,
        usage: mehh_ai::Usage {
            input: 20_000,
            ..Default::default()
        },
        stop_reason: StopReason::Stop,
        error_message: None,
        timestamp: now_ms(),
    };
    assert!(
        !session.is_overflow_turn(&[Message::Assistant(lead_ast)]),
        "lead usage of 20k is well within lead 200k window"
    );
}

#[tokio::test]
async fn prepare_request_reattaches_checklist_after_mid_turn_compaction() {
    let dir = crate::TempTestDir::new("moim_post_compaction");
    let mut sm = SessionManager::in_memory(dir.path());
    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text("initial prompt".to_string()),
        timestamp: now_ms(),
    }))
    .unwrap();
    let ast = Message::Assistant(mehh_ai::faux_tool_call_message(vec![
        mehh_ai::faux_tool_call("r1", "read", serde_json::json!({ "path": "a.txt" })),
    ]));
    let a1_id = sm.append_message(ast).unwrap();
    let tr1 = Message::ToolResult(mehh_ai::ToolResultMessage {
        tool_call_id: "r1".to_string(),
        tool_name: "read".to_string(),
        content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: "file body".to_string(),
            text_signature: None,
        })],
        details: None,
        is_error: false,
        timestamp: now_ms(),
        duration_ms: None,
        usage: None,
    });
    sm.append_message(tr1).unwrap();
    // Compact keeping from the Assistant tool call (`a1_id`): build_context_messages()
    // inserts a synthetic bridge User("Continuing from compacted conversation summary above.").
    sm.append_entry(crate::session::SessionEntryKind::Compaction {
        summary: "summary".to_string(),
        first_kept_entry_id: a1_id,
        tokens_before: 10_000,
    })
    .unwrap();
    let retry_history = sm.build_context_messages();
    assert!(
        retry_history.iter().any(|m| matches!(m, Message::User(_))),
        "real Case B projection must include synthetic bridge User: {retry_history:?}"
    );
    assert!(matches!(retry_history.last(), Some(Message::ToolResult(_))));

    let session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        sm,
        Settings::default(),
        false,
    );
    session
        .todo_state
        .write()
        .await
        .add("Survive compaction".to_string());

    let (_u, _h, config) = session.prepare_prompt("");
    let hook = config.prepare_request.expect("prepare hook");

    let update = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(retry_history.clone()),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await
    .expect("post-compaction continuation must re-attach checklist once despite bridge User");
    let out = apply_test_request_update(retry_history.clone(), update);
    assert_eq!(out.len(), retry_history.len());
    assert_eq!(
        out[..retry_history.len() - 1],
        retry_history[..retry_history.len() - 1],
        "compaction summary and synthetic bridge User must stay untouched"
    );
    let tail_text = match out.last().unwrap() {
        Message::ToolResult(tr) => match &tr.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        },
        other => panic!("expected ToolResult, got {other:?}"),
    };
    assert!(tail_text.contains("<working_checklist>"), "got: {tail_text}");
    assert!(tail_text.contains("Survive compaction"), "got: {tail_text}");

    let mut second_ctx = retry_history;
    *second_ctx.last_mut().unwrap() = Message::ToolResult(mehh_ai::ToolResultMessage {
        tool_call_id: "r2".to_string(),
        tool_name: "read".to_string(),
        content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: "file body 2".to_string(),
            text_signature: None,
        })],
        details: None,
        is_error: false,
        timestamp: now_ms(),
        duration_ms: None,
        usage: None,
    });
    let second = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(second_ctx.clone()),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await;
    if let Some(upd) = second {
        let out_second = apply_test_request_update(second_ctx, upd);
        let text_second = match out_second.last().unwrap() {
            Message::ToolResult(tr) => match &tr.content[0] {
                mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
                _ => panic!("expected text"),
            },
            other => panic!("expected ToolResult, got {other:?}"),
        };
        assert!(
            !text_second.contains("<working_checklist>"),
            "post-compaction re-attach must happen at most once: {text_second}"
        );
    }
}

#[test]
fn cache_opt_worker_context_window_triggers_proactive_compaction() {
    let dir = crate::TempTestDir::new("worker_ctx_window_compact");
    let mut lead = faux_model();
    lead.id = "lead-big".to_string();
    lead.context_window = 200_000;

    let mut worker = faux_model();
    worker.id = "worker-small".to_string();
    worker.context_window = 10_000;

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        lead.clone(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.worker_model = Some(worker);
        lw.worker_provider = Some(Arc::new(FauxProvider::new()));
        lw.lead_turns = 1;
        lw.current_turn_in_prompt = 1;
        assert!(lw.should_use_worker());
    }

    session
        .session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("x".repeat(36_000)),
            timestamp: mehh_ai::now_ms(),
        }))
        .unwrap();
    session
        .session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("keep recent".to_string()),
            timestamp: mehh_ai::now_ms(),
        }))
        .unwrap();

    assert!(
        session.prepare_proactive_compaction().is_some(),
        "proactive compaction must use active Worker's 10k context window instead of Lead's 200k"
    );
}

#[tokio::test]
async fn case_b_overflow_persists_working_checklist_via_context_edit() {
    let dir = crate::TempTestDir::new("case_b_moim_persist");
    let mut sm = SessionManager::in_memory(dir.path());
    for i in 0..3 {
        sm.append_message(Message::User(UserMessage {
            content: UserContent::Text(format!("prior {i}: {}", "word ".repeat(600))),
            timestamp: now_ms(),
        }))
        .unwrap();
        sm.append_message(Message::Assistant(mehh_ai::faux_assistant_message(
            format!("reply {i}: {}", "word ".repeat(600)),
        )))
        .unwrap();
    }

    let faux = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("Turn 0 completed before overflow"),
        mehh_ai::AssistantMessage {
            content: Vec::new(),
            api: "faux".to_string(),
            provider: "faux".to_string(),
            model: "faux-model".to_string(),
            response_id: None,
            usage: mehh_ai::Usage::default(),
            stop_reason: StopReason::Error,
            error_message: Some("prompt is too long: exceeded context length".to_string()),
            timestamp: now_ms(),
        },
        mehh_ai::faux_assistant_message("## Goal\nCompacted summary."),
        mehh_ai::faux_assistant_message("Continued cleanly"),
    ]));

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        faux,
        sm,
        Settings::default(),
        true,
    );
    session
        .todo_state
        .write()
        .await
        .add("Persist across Case B compaction".to_string());
    session.follow_up("follow-up step");

    let _ = session.prompt("start work", None).await.unwrap();
    let persisted_context = session.session.build_context_messages();
    let rendered = serde_json::to_string(&persisted_context).unwrap();
    assert!(
        rendered.contains("Persist across Case B compaction"),
        "Case B overflow compaction must persist active <working_checklist> via ContextEdit: {rendered}"
    );
}

#[tokio::test]
async fn manual_compact_persists_working_checklist_and_missing_first_kept_does_not_edit_old_entry() {
    let dir = crate::TempTestDir::new("manual_compact_moim");
    let mut sm = SessionManager::in_memory(dir.path());
    for i in 0..3 {
        sm.append_message(Message::User(UserMessage {
            content: UserContent::Text(format!("prior {i}: {}", "word ".repeat(600))),
            timestamp: now_ms(),
        }))
        .unwrap();
        sm.append_message(Message::Assistant(mehh_ai::faux_assistant_message(
            format!("reply {i}: {}", "word ".repeat(600)),
        )))
        .unwrap();
    }

    let faux = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("## Goal\nCompacted summary."),
    ]));
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        faux,
        sm,
        Settings::default(),
        true,
    );
    session
        .todo_state
        .write()
        .await
        .add("Survive manual compact".to_string());

    let summary = session.compact(None).await.unwrap();
    assert!(summary.is_some());
    let persisted = serde_json::to_string(&session.session.build_context_messages()).unwrap();
    assert!(
        persisted.contains("Survive manual compact"),
        "manual compact must persist active <working_checklist> into kept branch: {persisted}"
    );

    // If first_kept_entry_id is missing, persist_working_checklist_after_compaction must NOT
    // attach a ContextEdit onto pre-compaction entry 0.
    let mut broken_sm = SessionManager::in_memory(dir.path());
    broken_sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("dropped early msg".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();
    let mut broken_session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        broken_sm,
        Settings::default(),
        true,
    );
    broken_session
        .todo_state
        .write()
        .await
        .add("Must not attach to missing kept id".to_string());
    broken_session
        .apply_prepared_compaction_async("sum".to_string(), "nonexistent-id".to_string(), 100)
        .await
        .unwrap();
    let has_context_edit = broken_session
        .session
        .active_path_entries()
        .iter()
        .any(|e| matches!(e.kind, crate::session::SessionEntryKind::ContextEdit { .. }));
    assert!(
        !has_context_edit,
        "missing first_kept_entry_id must not attach a ContextEdit to pre-compaction entry 0"
    );
}

#[tokio::test]
async fn try_overflow_compaction_refreshes_api_key_before_compacting() {
    use mehh_ai::{AssistantMessageEvent, Context, LlmProvider, StreamOptions};
    use tokio_util::sync::CancellationToken;

    struct KeyCaptureProvider {
        seen_keys: Arc<std::sync::Mutex<Vec<Option<String>>>>,
    }

    impl LlmProvider for KeyCaptureProvider {
        fn stream(
            &self,
            model: &mehh_ai::Model,
            _context: &Context,
            options: &StreamOptions,
            _cancel: CancellationToken,
        ) -> mehh_ai::AssistantEventStream {
            self.seen_keys
                .lock()
                .unwrap()
                .push(options.api_key.clone());
            let (tx, stream) = mehh_ai::create_event_stream();
            let mut msg = mehh_ai::faux_assistant_message("## Goal\nCompacted.");
            msg.model = model.id.clone();
            msg.provider = model.provider.clone();
            msg.api = model.api.clone();
            tokio::spawn(async move {
                let _ = tx
                    .send(AssistantMessageEvent::Done {
                        reason: mehh_ai::StopReason::Stop,
                        message: msg,
                    })
                    .await;
            });
            stream
        }
    }

    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("overflow_refresh_key");
    let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);

    let prev_anth = std::env::var_os("ANTHROPIC_API_KEY");
    struct AnthRestore(Option<std::ffi::OsString>);
    impl Drop for AnthRestore {
        fn drop(&mut self) {
            // SAFETY: Held under crate::ENV_MUTEX.
            unsafe {
                match &self.0 {
                    Some(v) => std::env::set_var("ANTHROPIC_API_KEY", v),
                    None => std::env::remove_var("ANTHROPIC_API_KEY"),
                }
            }
        }
    }
    let _anth_guard = AnthRestore(prev_anth);
    // SAFETY: Held under crate::ENV_MUTEX.
    unsafe {
        std::env::remove_var("ANTHROPIC_API_KEY");
    }

    let auth_path = dir.path().join(".mehh").join("agent").join("auth.json");
    crate::auth::save_credential(
        "anthropic",
        &mehh_ai::oauth::StoredCredential::ApiKey {
            key: Some("sk-refreshed-overflow".to_string()),
            env: None,
        },
        Some(&auth_path),
    )
    .unwrap();

    let mut sm = SessionManager::in_memory(dir.path());
    for i in 0..4 {
        sm.append_message(Message::User(UserMessage {
            content: UserContent::Text(format!("prompt {i}: {}", "word ".repeat(300))),
            timestamp: now_ms(),
        }))
        .unwrap();
        sm.append_message(Message::Assistant(mehh_ai::faux_assistant_message(
            format!("reply {i}: {}", "word ".repeat(300)),
        )))
        .unwrap();
    }

    let reg = crate::models_config::ModelRegistry::builtin_only();
    let claude = reg.resolve("anthropic", Some("claude-sonnet-5-5")).unwrap();
    let seen_keys = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = Arc::new(KeyCaptureProvider {
        seen_keys: seen_keys.clone(),
    });
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        claude,
        provider,
        sm,
        Settings::default(),
        true,
    );
    session.set_api_key(Some("sk-stale-expired".to_string()));

    let compacted = session.try_overflow_compaction().await.unwrap();
    assert!(compacted);
    assert_eq!(
        seen_keys.lock().unwrap().as_slice(),
        &[Some("sk-refreshed-overflow".to_string())],
        "try_overflow_compaction must refresh credentials via ensure_api_key before calling provider"
    );
}

#[tokio::test]
async fn steering_and_post_compaction_user_messages_preserve_closed_literal_working_checklist() {
    let dir = crate::TempTestDir::new("steering_post_compact_literal_moim");
    let pasted = "Explain:\n<working_checklist>\nfoo\n</working_checklist>";

    // 1. Untracked steering/follow-up User message with closed literal block:
    //    - when prev_block already carries the current checklist -> no-op (None) and foo preserved
    //    - when todos change -> appends active checklist after foo without overwriting foo
    let session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    session.todo_state.write().await.add("Task 1".to_string());
    let (primary_user, _hist, cfg) = session.prepare_prompt("start");
    let hook = cfg.prepare_request.expect("prepare_request hook");

    let steering_msg = Message::User(UserMessage {
        content: UserContent::Text(pasted.to_string()),
        timestamp: now_ms() + 1,
    });
    let unchanged_steering = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(vec![
                    primary_user.clone(),
                    Message::Assistant(mehh_ai::faux_assistant_message("working")),
                    steering_msg.clone(),
                ]),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await;
    assert!(
        unchanged_steering.is_none(),
        "steering message ending with user prose <working_checklist> must not be overwritten when checklist is unchanged"
    );

    session.todo_state.write().await.add("Task 2".to_string());
    let steering_msgs = vec![
        primary_user,
        Message::Assistant(mehh_ai::faux_assistant_message("working")),
        steering_msg,
    ];
    let updated_steering = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(steering_msgs.clone()),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await
    .expect("expected update when todo list changed");
    let out_steering = apply_test_request_update(steering_msgs, updated_steering);
    let steering_wire = match out_steering.last().unwrap() {
        Message::User(u) => u.content.text(),
        other => panic!("expected User, got {other:?}"),
    };
    assert!(
        steering_wire.starts_with(pasted),
        "steering message user prose <working_checklist> must not be overwritten: {steering_wire:?}"
    );
    assert!(steering_wire.contains("Task 2"), "got: {steering_wire:?}");

    // 2. Post-compaction persist_working_checklist_after_compaction on a kept User message
    //    ending with a pasted closed <working_checklist> must append rather than overwrite.
    let mut sm = SessionManager::in_memory(dir.path());
    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text("old ask".to_string()),
        timestamp: now_ms(),
    }))
    .unwrap();
    let kept_id = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text(pasted.to_string()),
            timestamp: now_ms() + 2,
        }))
        .unwrap();
    sm.append_entry(crate::session::SessionEntryKind::Compaction {
        summary: "summary".to_string(),
        first_kept_entry_id: kept_id,
        tokens_before: 1000,
    })
    .unwrap();

    let mut compact_session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        sm,
        Settings::default(),
        false,
    );
    compact_session
        .todo_state
        .write()
        .await
        .add("Post-compaction task".to_string());
    compact_session
        .persist_working_checklist_after_compaction()
        .unwrap();

    let ctx_msgs = compact_session.session.build_context_messages();
    let kept_user_text = match ctx_msgs.last().unwrap() {
        Message::User(u) => u.content.text(),
        other => panic!("expected kept User message, got {other:?}"),
    };
    assert!(
        kept_user_text.starts_with(pasted),
        "post-compaction persistence must preserve user prose <working_checklist>: {kept_user_text:?}"
    );
    assert!(
        kept_user_text.contains("Post-compaction task"),
        "post-compaction task must be appended: {kept_user_text:?}"
    );
}

#[tokio::test]
async fn steering_tail_does_not_reinject_unchanged_checklist_with_recent_manifest() {
    let dir = crate::TempTestDir::new("steering_checklist_rf_no_dup");
    std::fs::write(dir.path().join("a.rs"), "pub fn a() {}\n").unwrap();
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    session
        .todo_state
        .write()
        .await
        .add("Task 1".to_string());

    // Post-compaction pending recent-files hydration for a.rs.
    session
        .session
        .append_entries([crate::session::SessionEntryKind::Message {
            message: Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 10,
            }),
        }])
        .unwrap();
    let kept_id = session.session.leaf_id().unwrap().to_string();
    session
        .apply_prepared_compaction_async("sum".to_string(), kept_id, 50)
        .await
        .unwrap();
    {
        let path_policy = session.path_policy();
        mehh_ai::lock_recover(&session.recent_files).record_tool_call(
            dir.path(),
            &path_policy,
            "read",
            &serde_json::Map::from_iter([("path".to_string(), serde_json::json!("a.rs"))]),
            None,
        );
    }
    assert!(mehh_ai::lock_recover(&session.recent_files)
        .pending_compaction_id()
        .is_some());

    let (primary_user, _hist, cfg) = session.prepare_prompt("start");
    let hook = cfg.prepare_request.expect("prepare_request hook");

    // Call 1 (primary user tail): checklist + recent manifest injected.
    let msgs1 = vec![primary_user];
    let upd1 = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(msgs1.clone()),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await
    .expect("first call must inject checklist + manifest");
    let applied1 = apply_test_request_update(msgs1, upd1);
    let primary_text = match applied1.last().unwrap() {
        Message::User(u) => u.content.text(),
        other => panic!("expected User, got {other:?}"),
    };
    assert!(primary_text.contains("<working_checklist>"), "{primary_text:?}");
    assert!(primary_text.contains("a.rs"), "{primary_text:?}");

    // Call 2 (untracked steering tail, checklist unchanged, manifest still
    // pending): steering must receive only the manifest, not a second copy
    // of the unchanged checklist.
    let steering = Message::User(UserMessage {
        content: UserContent::Text("focus on a.rs please".to_string()),
        timestamp: now_ms() + 5,
    });
    let msgs2 = vec![applied1.last().unwrap().clone(), steering];
    let upd2 = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(msgs2.clone()),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await;
    let applied2 = apply_test_request_update(msgs2, upd2.unwrap_or_default());
    let steering_text = match applied2.last().unwrap() {
        Message::User(u) => u.content.text(),
        other => panic!("expected User, got {other:?}"),
    };
    assert!(
        steering_text.contains("a.rs"),
        "steering tail must still receive the recent-files manifest: {steering_text:?}"
    );
    assert!(
        !steering_text.contains("<working_checklist>"),
        "unchanged checklist must not be re-injected into steering tail: {steering_text:?}"
    );
}

#[tokio::test]
async fn aborted_proactive_compaction_does_not_record_stale_warning() {
    let dir = crate::TempTestDir::new("aborted_proactive_warn");
    let mut model = faux_model();
    model.context_window = 4_000;

    let mut sm = SessionManager::in_memory(dir.path());
    for i in 0..4 {
        sm.append_message(Message::User(UserMessage {
            content: UserContent::Text(format!("prompt {i}: {}", "word ".repeat(400))),
            timestamp: now_ms(),
        }))
        .unwrap();
        let mut ast = mehh_ai::faux_assistant_message(format!("reply {i}: {}", "word ".repeat(400)));
        ast.usage.input = 3_600;
        ast.usage.total_tokens = 3_800;
        sm.append_message(Message::Assistant(ast)).unwrap();
    }

    struct AbortDuringStreamProvider {
        cancel_slot: Arc<std::sync::Mutex<Option<CancellationToken>>>,
    }
    impl mehh_ai::LlmProvider for AbortDuringStreamProvider {
        fn stream(
            &self,
            model: &mehh_ai::Model,
            _context: &mehh_ai::Context,
            _options: &mehh_ai::StreamOptions,
            _cancel: CancellationToken,
        ) -> mehh_ai::AssistantEventStream {
            if let Some(tok) = self.cancel_slot.lock().unwrap().as_ref() {
                tok.cancel();
            }
            let (tx, stream) = mehh_ai::create_event_stream();
            let mut err = mehh_ai::AssistantMessage::empty_for_model(model);
            err.stop_reason = mehh_ai::StopReason::Aborted;
            err.error_message = Some("Operation aborted".to_string());
            tokio::spawn(async move {
                let _ = tx
                    .send(mehh_ai::AssistantMessageEvent::Error {
                        reason: mehh_ai::StopReason::Aborted,
                        error: err,
                    })
                    .await;
            });
            stream
        }
    }

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model.clone(),
        Arc::new(FauxProvider::new()),
        sm,
        Settings::default(),
        false,
    );
    let cancel_slot = session.active_cancel_slot();
    session.set_model(model, Arc::new(AbortDuringStreamProvider { cancel_slot }));

    let err = session.prompt("hello", None).await.unwrap_err();
    assert!(
        err.to_string().contains("aborted"),
        "expected abort error, got: {err}"
    );
    assert!(
        session.take_warnings().is_empty(),
        "aborted proactive compaction must not leave a stale warning in pending_warnings"
    );
}

#[tokio::test]
async fn wave4a_navigate_tree_skips_summary_and_auth_when_branch_has_only_metadata() {
    let dir = crate::TempTestDir::new("wave4a_tree_meta_only");
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    let root = session
        .session_mut()
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("root".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();
    session
        .session_mut()
        .append_entry(crate::session::SessionEntryKind::Custom {
            custom_type: "meta".to_string(),
            data: Some(serde_json::json!({"note": "only metadata"})),
        })
        .unwrap();

    let summary = session.navigate_tree(&root, true, None).await.unwrap();
    assert!(
        summary.is_none(),
        "metadata-only branch must not generate a synthetic 'No content to summarize' summary, got: {summary:?}"
    );
    assert!(
        !session.session().entries().iter().any(|e| matches!(
            e.kind,
            crate::session::SessionEntryKind::BranchSummary { .. }
        )),
        "metadata-only branch must not persist a BranchSummary entry"
    );
}

#[tokio::test]
async fn wave4a_overflow_compaction_truncates_oversized_kept_tool_result_via_context_edit() {
    let dir = crate::TempTestDir::new("wave4a_overflow_tool_result_edit");
    let mut model = faux_model();
    model.context_window = 4_000;

    let mut sm = SessionManager::in_memory(dir.path());
    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text("check large log".to_string()),
        timestamp: now_ms(),
    }))
    .unwrap();
    let mut ast_msg = mehh_ai::faux_assistant_message("reading file");
    ast_msg.content.push(mehh_ai::AssistantContentBlock::ToolCall(
        mehh_ai::ToolCall {
            id: "call_big".to_string(),
            name: "read".to_string(),
            arguments: [("path".to_string(), serde_json::json!("big.log"))]
                .into_iter()
                .collect(),
            arguments_error: None,
            thought_signature: None,
        },
    ));
    sm.append_message(Message::Assistant(ast_msg)).unwrap();
    sm.append_message(Message::ToolResult(mehh_ai::ToolResultMessage {
        tool_call_id: "call_big".to_string(),
        tool_name: "read".to_string(),
        content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: format!("HEAD_MARKER\n{}\nTAIL_MARKER", "x".repeat(40_000)),
            text_signature: None,
        })],
        details: None,
        is_error: false,
        duration_ms: None,
        usage: None,
        timestamp: now_ms(),
    }))
    .unwrap();

    let faux = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("## Goal\nCompacted summary."),
    ]));
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model,
        faux,
        sm,
        Settings::default(),
        false,
    );

    let compacted = session.try_overflow_compaction().await.unwrap();
    assert!(compacted, "overflow compaction must succeed even on single huge ToolResult");

    let active_entries = session.session().active_path_entries();
    let has_tool_edit = active_entries.iter().any(|e| matches!(
        e.kind,
        crate::session::SessionEntryKind::ContextEdit { replacement: Some(_), .. }
    ));
    assert!(
        has_tool_edit,
        "oversized kept ToolResult exceeding overflow budget must be truncated via ContextEdit"
    );

    let ctx_msgs = session.session().build_context_messages();
    let effective_tokens = crate::compaction::effective_context_tokens_for_entries(
        &active_entries,
        &ctx_msgs,
        0,
    );
    assert!(
        effective_tokens < 4_000,
        "effective tokens after emergency ToolResult ContextEdit truncation must fit context window (<4000), got {effective_tokens}"
    );
}

#[tokio::test]
async fn b4_multi_block_overflow() {
    use mehh_ai::{ImageContent, TextContent, ToolResultContentBlock as Block};
    let dir = crate::TempTestDir::new("multi_block_overflow");
    let checklist = format!("<working_checklist>\n- [ ] {}\n</working_checklist>", "task ".repeat(390));
    let images = ["first", "second"].map(|data| ImageContent {
        data: data.into(), mime_type: "image/png".into(),
    });
    let text = |text: String| Block::Text(TextContent { text, text_signature: None });
    for (case, window, block_count, block_bytes) in [("low", 65_536, 20, 1500), ("high", 4096, 20, 1500), ("single", 65_536, 1, 30_000), ("small", 65_536, 1, 3500), ("padded", 65_536, 1, 30_000), ("small_padded", 65_536, 1, 3500)] {
        let path = dir.path().join(format!("{case}.jsonl"));
        let mut sm = SessionManager::open_file(&path, dir.path()).unwrap();
        // One assistant cut candidate, so overflow cannot summarize older turns.
        let mut assistant = mehh_ai::faux_assistant_message("reading");
        assistant.content.push(mehh_ai::AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
            id: "multi".into(), name: "read".into(), arguments: Default::default(), arguments_error: None, thought_signature: None,
        }));
        sm.append_message(Message::Assistant(assistant)).unwrap();
        let mut blocks = Vec::new();
        for i in 0..block_count {
            let mut body = "é".repeat(block_bytes / 2);
            if i == block_count - 1 {
                body.push_str(&checklist);
                if case.ends_with("padded") {
                    body.push_str(&" ".repeat(100_000));
                }
            }
            blocks.push(text(body));
            if block_count == 20 && i == 0 { blocks.push(Block::Image(images[0].clone())); }
            if block_count == 20 && i == 18 { blocks.push(Block::Image(images[1].clone())); }
        }
        sm.append_message(Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "multi".into(), tool_name: "read".into(), content: blocks.clone(), details: None, is_error: false, duration_ms: None, usage: None, timestamp: now_ms(),
        })).unwrap();
        let mut model = faux_model();
        model.context_window = window;
        let mut session = AgentSession::new_with_trust(dir.path().to_path_buf(), model, Arc::new(FauxProvider::new()), sm, Settings::default(), false);
        if case == "low" { assert!(session.prepare_overflow_compaction().is_none()); }
        assert_eq!(session.try_overflow_compaction().await.unwrap(), case != "small", "{case}");
        let projection = session.session().build_context_messages();
        let Message::ToolResult(result) = projection.last().unwrap() else { panic!("expected ToolResult") };
        let ordinary: String = result.content.iter().filter_map(|b| match b { Block::Text(t) => Some(t.text.as_str()), _ => None }).collect();
        assert!(ordinary.ends_with(&checklist));
        assert!(ordinary.len() - checklist.len() <= 4000);
        assert_eq!(ordinary.matches("during overflow recovery").count(), usize::from(!case.starts_with("small")));
        let actual_images: Vec<_> = result.content.iter().filter_map(|b| match b { Block::Image(i) => Some(i.clone()), _ => None }).collect();
        if block_count == 20 {
            assert_eq!(actual_images, images);
            let first_image = result.content.iter().position(|b| matches!(b, Block::Image(_))).unwrap();
            let last_image = result.content.iter().rposition(|b| matches!(b, Block::Image(_))).unwrap();
            let notice = result.content.iter().position(|b| matches!(b, Block::Text(t) if t.text.contains("during overflow recovery"))).unwrap();
            assert!(0 < first_image && first_image < notice && notice < last_image && last_image < result.content.len() - 1);
        }
        assert!(!session.try_overflow_compaction().await.unwrap(), "second retry: {case}");
        let edits = session.session().active_path_entries().iter().filter(|e| matches!(e.kind, crate::session::SessionEntryKind::ContextEdit { .. })).count();
        assert_eq!(edits, usize::from(case != "small"));
        assert_eq!(SessionManager::open_file(&path, dir.path()).unwrap().build_context_messages(), projection);
    }
}

#[tokio::test]
async fn wave4a_prompt_content_honors_cancel_before_overflow_compaction() {
    use mehh_ai::{AssistantMessageEvent, Context, LlmProvider, StreamOptions};
    use tokio_util::sync::CancellationToken;

    struct CancelAfterFirstCallProvider {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        cancel_slot: Arc<std::sync::Mutex<Option<CancellationToken>>>,
    }

    impl LlmProvider for CancelAfterFirstCallProvider {
        fn stream(
            &self,
            model: &mehh_ai::Model,
            _context: &Context,
            _options: &StreamOptions,
            _cancel: CancellationToken,
        ) -> mehh_ai::AssistantEventStream {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (tx, stream) = mehh_ai::create_event_stream();
            let mut msg = mehh_ai::faux_assistant_message("");
            msg.model = model.id.clone();
            msg.provider = model.provider.clone();
            msg.api = model.api.clone();
            msg.stop_reason = mehh_ai::StopReason::Error;
            msg.error_message = Some("prompt is too long: 200000 tokens > 100000".to_string());
            if n == 0 {
                if let Some(tok) = self.cancel_slot.lock().unwrap().clone() {
                    tok.cancel();
                }
            }
            tokio::spawn(async move {
                let _ = tx
                    .send(AssistantMessageEvent::Done {
                        reason: mehh_ai::StopReason::Error,
                        message: msg,
                    })
                    .await;
            });
            stream
        }
    }

    let dir = crate::TempTestDir::new("wave4a_cancel_before_overflow");
    let mut sm = SessionManager::in_memory(dir.path());
    for i in 0..3 {
        sm.append_message(Message::User(UserMessage {
            content: UserContent::Text(format!("old {i}: {}", "word ".repeat(300))),
            timestamp: now_ms(),
        }))
        .unwrap();
        sm.append_message(Message::Assistant(mehh_ai::faux_assistant_message(
            format!("old reply {i}: {}", "word ".repeat(300)),
        )))
        .unwrap();
    }

    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        sm,
        Settings::default(),
        false,
    );
    let slot = session.active_cancel_slot();
    let prov = Arc::new(CancelAfterFirstCallProvider {
        calls: calls.clone(),
        cancel_slot: slot,
    });
    session.set_model(faux_model(), prov);

    let err = session
        .prompt("trigger overflow", None)
        .await
        .expect_err("cancelled turn before overflow compaction must abort rather than compact/retry");
    assert!(
        err.to_string().to_lowercase().contains("abort"),
        "expected abort error, got: {err}"
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "provider must not be called a second time for compaction once cancelled"
    );
}

#[tokio::test]
async fn persist_working_checklist_after_compaction_async_respects_trust_and_persists_edit() {
    let dir = crate::TempTestDir::new("moim_async_trust");
    std::fs::create_dir_all(dir.path().join(".mehh")).unwrap();
    std::fs::write(dir.path().join(".mehh").join("MOIM.md"), "Secret MOIM Goal").unwrap();

    let session_path = dir.path().join("session.jsonl");
    let mut sm = SessionManager::open_file(&session_path, dir.path()).unwrap();
    let _u1 = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("old prompt".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();
    let u2 = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("kept prompt".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();
    sm.append_entry(SessionEntryKind::Compaction {
        summary: "compacted".to_string(),
        first_kept_entry_id: u2,
        tokens_before: 500,
    })
    .unwrap();

    // Untrusted session must NOT read MOIM.md or persist a ContextEdit when todo_state is empty.
    let mut untrusted = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        sm,
        Settings::default(),
        false,
    );
    untrusted
        .persist_working_checklist_after_compaction_async()
        .await
        .unwrap();
    assert!(
        !untrusted.session().active_context_has_working_checklist(),
        "untrusted session must not read .mehh/MOIM.md"
    );
    let reopened_untrusted = SessionManager::open_file(&session_path, dir.path()).unwrap();
    assert!(
        !reopened_untrusted
            .entries()
            .iter()
            .any(|e| matches!(e.kind, SessionEntryKind::ContextEdit { .. })),
        "untrusted session must not persist a MOIM ContextEdit"
    );

    // Trusted session reads .mehh/MOIM.md via spawn_blocking and persists ContextEdit via async append.
    let mut trusted = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        reopened_untrusted,
        Settings::default(),
        true,
    );
    trusted
        .persist_working_checklist_after_compaction_async()
        .await
        .unwrap();
    assert!(
        trusted.session().active_context_has_working_checklist(),
        "trusted session must attach MOIM checklist after compaction"
    );
    let reopened_trusted = SessionManager::open_file(&session_path, dir.path()).unwrap();
    let ctx_json = serde_json::to_string(&reopened_trusted.build_context_messages()).unwrap();
    assert!(
        ctx_json.contains("Secret MOIM Goal"),
        "persisted MOIM ContextEdit must survive reload: {ctx_json}"
    );
}

#[tokio::test]
async fn summarization_target_prefers_worker_when_context_fits_and_falls_back_when_small_or_unkeyed() {
    let dir = crate::TempTestDir::new("summarization_target_routing");
    let lead_provider = Arc::new(FauxProvider::new());
    let worker_provider = Arc::new(FauxProvider::new());

    let mut lead = faux_model();
    lead.id = "claude-lead".to_string();
    lead.provider = "anthropic".to_string();
    lead.api = "anthropic-messages".to_string();
    lead.base_url = "https://api.anthropic.com".to_string();
    lead.context_window = 200_000;

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        lead.clone(),
        lead_provider.clone(),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    session.set_api_key(Some("sk-ant-lead".to_string()));

    // 1. Keyed worker whose context window fits estimated + 8192 -> routes to Worker.
    let mut worker = faux_model();
    worker.id = "gpt-worker".to_string();
    worker.provider = "openai".to_string();
    worker.api = "openai-responses".to_string();
    worker.base_url = "https://api.openai.com/v1".to_string();
    worker.context_window = 18_192;
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.worker_model = Some(worker.clone());
        lw.worker_provider = Some(worker_provider.clone());
        lw.set_worker_api_key(Some("sk-oai-worker".to_string()));
    }
    let (target_model, _target_prov, target_key) = session.summarization_target(10_000);
    assert_eq!(target_model.id, "gpt-worker");
    assert_eq!(target_key.as_deref(), Some("sk-oai-worker"));

    // 2. Worker context_window < estimated + 8192 -> falls back to Lead.
    let (small_model, _small_prov, small_key) = session.summarization_target(10_001);
    assert_eq!(small_model.id, "claude-lead");
    assert_eq!(small_key.as_deref(), Some("sk-ant-lead"));

    // 3. Different-provider worker with worker_api_key == None -> falls back to Lead, never leaking Lead key.
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.set_worker_api_key(None);
    }
    let (unkeyed_model, _unkeyed_prov, unkeyed_key) = session.summarization_target(100);
    assert_eq!(unkeyed_model.id, "claude-lead");
    assert_eq!(unkeyed_key.as_deref(), Some("sk-ant-lead"));

    // 4a. Keyless local loopback worker (e.g. Ollama on 127.0.0.1) -> routes to Worker.
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        let mut local_worker = worker.clone();
        local_worker.id = "ollama-local".to_string();
        local_worker.provider = "ollama".to_string();
        local_worker.api = "openai-completions".to_string();
        local_worker.base_url = "http://127.0.0.1:11434/v1".to_string();
        lw.worker_model = Some(local_worker);
    }
    let (local_model, _local_prov, local_key) = session.summarization_target(1_000);
    assert_eq!(local_model.id, "ollama-local");
    assert_eq!(local_key, None);

    // 4b. Keyless faux worker -> routes to Worker.
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        let mut faux_worker_model = faux_model();
        faux_worker_model.id = "faux-worker".to_string();
        faux_worker_model.context_window = 32_000;
        lw.worker_model = Some(faux_worker_model);
    }
    let (faux_target, _faux_prov, faux_key) = session.summarization_target(1_000);
    assert_eq!(faux_target.id, "faux-worker");
    assert_eq!(faux_key, None);
}

#[tokio::test]
async fn w1_1d_summarization_target_prefers_auxiliary_over_worker_and_lead_with_key_isolation() {
    let dir = crate::TempTestDir::new("w1_1d_aux_summarization");
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    let ws_mehh = ws.join(".mehh");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    std::fs::create_dir_all(&ws_mehh).unwrap();

    let _env_lock = crate::ENV_MUTEX.lock().await;
    let _home = crate::HomeGuard::enter(&home, &_env_lock);

    let models_file = dir.path().join("models.json");
    let auth_file = dir.path().join("auth.json");
    std::fs::write(
        &models_file,
        serde_json::json!({
            "providers": {
                "openai": {
                    "api": "openai-responses",
                    "apiKey": "sk-aux-openai",
                    "models": [
                        { "id": "aux-mini", "name": "Aux Mini", "contextWindow": 64000, "maxTokens": 4096 },
                        { "id": "worker-nano", "name": "Worker Nano", "contextWindow": 64000, "maxTokens": 4096 }
                    ]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(&auth_file, "{}").unwrap();
    std::fs::write(
        ws_mehh.join("settings.json"),
        r#"{ "auxiliaryModel": "openai/aux-mini", "workerModel": "openai/worker-nano" }"#,
    )
    .unwrap();

    let mut lead = faux_model();
    lead.provider = "anthropic".to_string();
    let mut session = AgentSession::new_with_trust(
        ws,
        lead,
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    session.set_api_key(Some("sk-lead-ant".to_string()));
    session.set_config_paths(Some(auth_file), Some(models_file));

    // Reloading with auxiliary_model & worker_model loads registry and sets precedence.
    session.reload().unwrap();
    let (chosen_model, _prov, chosen_key) = session.summarization_target(1000);
    assert_eq!(chosen_model.id, "aux-mini");
    assert_eq!(chosen_key.as_deref(), Some("sk-aux-openai"));

    // Clearing auxiliary_model falls back to worker_model, then to Lead if tokens exceed worker window.
    session.set_auxiliary_model_setting(None);
    let (worker_chosen, _prov, _) = session.summarization_target(1000);
    assert_eq!(worker_chosen.id, "worker-nano");

    let (lead_fallback, _prov, lead_key) = session.summarization_target(60_000);
    assert_eq!(lead_fallback.id, "faux-1");
    assert_eq!(lead_key.as_deref(), Some("sk-lead-ant"));
}

#[tokio::test]
async fn run_proactive_compaction_refreshes_api_key_when_called_directly() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("proactive_refresh_key");
    let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);
    let auth_file = dir.path().join("auth.json");
    std::fs::write(
        &auth_file,
        serde_json::json!({
            "anthropic": { "type": "api_key", "key": "sk-ant-fresh-proactive" }
        })
        .to_string(),
    )
    .unwrap();

    let mut model = faux_model();
    model.provider = "anthropic".to_string();
    model.api = "anthropic-messages".to_string();
    model.base_url = "https://api.anthropic.com".to_string();
    model.context_window = 200_000;

    let mut sm = SessionManager::in_memory(dir.path());
    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text("w ".repeat(380_000)),
        timestamp: now_ms(),
    }))
    .unwrap();
    sm.append_message(Message::Assistant(mehh_ai::faux_assistant_message("ack")))
        .unwrap();
    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text("recent message".to_string()),
        timestamp: now_ms(),
    }))
    .unwrap();

    let faux = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("## Goal\nProactive summary"),
    ]));
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model,
        faux.clone(),
        sm,
        Settings::default(),
        false,
    );
    session.set_config_paths(Some(auth_file), None);
    session.set_api_key(Some("sk-ant-stale".to_string()));

    let warn = session.run_proactive_compaction().await;
    assert!(warn.is_none(), "unexpected warning: {warn:?}");
    let reqs = faux.recorded_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].options.api_key.as_deref(),
        Some("sk-ant-fresh-proactive"),
        "direct run_proactive_compaction call must refresh API key before summarizing"
    );
    assert_eq!(
        session.api_key.as_deref(),
        Some("sk-ant-fresh-proactive")
    );
}

#[tokio::test]
async fn overflow_retry_streak_allows_bounded_multi_turn_compactions() {
    let dir = crate::TempTestDir::new("prompt_overflow_streak");
    let mut sm = SessionManager::in_memory(dir.path());
    for i in 0..4 {
        sm.append_message(Message::User(UserMessage {
            content: UserContent::Text(format!("prior {i}: {}", "word ".repeat(300))),
            timestamp: now_ms(),
        }))
        .unwrap();
        sm.append_message(Message::Assistant(mehh_ai::faux_assistant_message(
            format!("reply {i}: {}", "word ".repeat(300)),
        )))
        .unwrap();
    }

    let mk_overflow = || mehh_ai::AssistantMessage {
        content: Vec::new(),
        api: "faux".to_string(),
        provider: "faux".to_string(),
        model: "faux-model".to_string(),
        response_id: None,
        usage: mehh_ai::Usage::default(),
        stop_reason: StopReason::Error,
        error_message: Some("prompt is too long: exceeded context length".to_string()),
        timestamp: now_ms(),
    };
    let mut ast_read = mehh_ai::faux_assistant_message("call tool");
    ast_read
        .content
        .push(mehh_ai::AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
            id: "c_big_read".to_string(),
            name: "echo_big".to_string(),
            arguments: serde_json::Map::new(),
            arguments_error: None,
            thought_signature: None,
        }));

    // 1. Two consecutive Case B overflows (2nd is an immediate 1-message continuation overflow),
    //    recovered by compaction #1 + compaction #2 -> succeeds on final response!
    let faux = Arc::new(FauxProvider::with_responses(vec![
        ast_read,
        mehh_ai::faux_assistant_message(format!("after tool step {}", "s".repeat(16_000))),
        mk_overflow(), // overflow #1 -> compacts
        mehh_ai::faux_assistant_message("## Goal\nCompaction 1"),
        mk_overflow(), // overflow #2 immediately on 1-msg continuation -> compacts kept tail
        mehh_ai::faux_assistant_message("## Goal\nCompaction 2"),
        mehh_ai::faux_assistant_message("Final answer after 2 recoveries"),
    ]));

    struct BigOutputTool;
    #[async_trait::async_trait]
    impl mehh_agent::AgentTool for BigOutputTool {
        fn name(&self) -> &str {
            "echo_big"
        }
        fn label(&self) -> &str {
            "Echo Big"
        }
        fn description(&self) -> &str {
            "Returns large output"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        async fn execute(
            &self,
            _id: &str,
            _args: serde_json::Map<String, serde_json::Value>,
            _cancel: CancellationToken,
            _on_update: Option<mehh_agent::AgentToolUpdateCallback>,
        ) -> std::result::Result<mehh_agent::AgentToolResult, String> {
            Ok(mehh_agent::AgentToolResult::text("B".repeat(20_000)))
        }
    }

    let mut model = faux_model();
    model.context_window = 30_000;
    let mut session = AgentSession::new(
        dir.path().to_path_buf(),
        model,
        faux,
        sm,
        Settings {
            auto_compact: None,
            ..Settings::default()
        },
    );
    session.set_tools(vec![Arc::new(BigOutputTool)]);
    session.follow_up(&format!("follow-up {}", "f".repeat(12_000)));

    let msgs = session.prompt("run big", None).await.unwrap();
    let texts: Vec<String> = msgs
        .iter()
        .filter_map(|m| match m {
            Message::Assistant(a) => Some(a.text_content()),
            _ => None,
        })
        .collect();
    assert!(
        texts.iter().any(|t| t == "Final answer after 2 recoveries"),
        "prompt_content must recover from 2 consecutive Case B overflows including 1-message continuation: {texts:?}"
    );
}

#[tokio::test]
async fn overflow_retry_total_cap_stops_progress_then_overflow_loops() {
    let dir = crate::TempTestDir::new("prompt_overflow_total_cap");
    let mut sm = SessionManager::in_memory(dir.path());
    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text(format!("prior: {}", "word ".repeat(300))),
        timestamp: now_ms(),
    }))
    .unwrap();
    sm.append_message(Message::Assistant(mehh_ai::faux_assistant_message(
        format!("prior reply: {}", "word ".repeat(300)),
    )))
    .unwrap();

    let mk_overflow = || mehh_ai::AssistantMessage {
        content: Vec::new(),
        api: "faux".to_string(),
        provider: "faux".to_string(),
        model: "faux-model".to_string(),
        response_id: None,
        usage: mehh_ai::Usage::default(),
        stop_reason: StopReason::Error,
        error_message: Some("prompt is too long: exceeded context length".to_string()),
        timestamp: now_ms(),
    };

    let mut responses = Vec::new();
    for round in 0..8usize {
        let mut ast_step = mehh_ai::faux_assistant_message(format!("progress step {round}"));
        ast_step.stop_reason = StopReason::ToolUse;
        ast_step
            .content
            .push(mehh_ai::AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
                id: format!("tc_loop_{round}"),
                name: "tiny_step".to_string(),
                arguments: serde_json::Map::new(),
                arguments_error: None,
                thought_signature: None,
            }));
        responses.push(ast_step);
        responses.push(mk_overflow());
        responses.push(mehh_ai::faux_assistant_message(format!(
            "## Goal\nCompaction {round}"
        )));
    }
    let faux = Arc::new(FauxProvider::with_responses(responses));

    struct TinyStepTool;
    #[async_trait::async_trait]
    impl mehh_agent::AgentTool for TinyStepTool {
        fn name(&self) -> &str {
            "tiny_step"
        }
        fn label(&self) -> &str {
            "Tiny Step"
        }
        fn description(&self) -> &str {
            "Returns a short acknowledgement"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        async fn execute(
            &self,
            _id: &str,
            _args: serde_json::Map<String, serde_json::Value>,
            _cancel: CancellationToken,
            _on_update: Option<mehh_agent::AgentToolUpdateCallback>,
        ) -> std::result::Result<mehh_agent::AgentToolResult, String> {
            Ok(mehh_agent::AgentToolResult::text("ok"))
        }
    }

    let mut model = faux_model();
    model.context_window = 30_000;
    let mut session = AgentSession::new(
        dir.path().to_path_buf(),
        model,
        faux,
        sm,
        Settings {
            auto_compact: None,
            ..Settings::default()
        },
    );
    session.set_tools(vec![Arc::new(TinyStepTool)]);

    let msgs = session.prompt("run loop", None).await.unwrap();
    let compactions = session
        .session()
        .entries()
        .iter()
        .filter(|e| matches!(e.kind, crate::session::SessionEntryKind::Compaction { .. }))
        .count();
    assert_eq!(
        compactions, 6,
        "progress-then-overflow loop must reset streak past 3 yet stop at MAX_TOTAL_OVERFLOW_RETRIES=6"
    );
    let last_ast = msgs
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::Assistant(a) => Some(a),
            _ => None,
        })
        .expect("trailing overflow assistant message");
    assert_eq!(last_ast.stop_reason, StopReason::Error);
    assert!(
        last_ast
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("prompt is too long"),
        "expected trailing overflow error message, got {:?}",
        last_ast.error_message
    );
}

#[tokio::test]
async fn post_compaction_rehydrates_top_5_recent_files_in_tail_context_only() {
    let dir = crate::TempTestDir::new("recent_files_rehydrate");
    for i in 1..=6 {
        std::fs::write(
            dir.path().join(format!("file_{i}.rs")),
            format!("pub fn f{i}() -> usize {{ {i} }}\n"),
        )
        .unwrap();
    }
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    let orig_sys = session.system_prompt.clone();

    let (_user0, _hist0, cfg) = session.prepare_prompt("init");
    let after_hook = cfg.after_tool_call.expect("after_tool_call hook");

    // Touch 6 files; LRU cap 5 should drop file_1.rs and keep file_2..file_6.
    for i in 1..=6 {
        let path_str = format!("file_{i}.rs");
        let args = serde_json::Map::from_iter([
            ("path".to_string(), serde_json::Value::String(path_str)),
            ("offset".to_string(), serde_json::json!(1)),
            ("limit".to_string(), serde_json::json!(10)),
        ]);
        let after_ctx = mehh_agent::types::AfterToolCallContext {
            assistant_message: mehh_ai::faux_assistant_message(""),
            tool_call: mehh_ai::ToolCall {
                id: format!("tc-{i}"),
                name: "read".to_string(),
                arguments: args.clone(),
                arguments_error: None,
                thought_signature: None,
            },
            args,
            result: mehh_agent::AgentToolResult::text("ok"),
            is_error: false,
            duration_ms: Some(1),
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: None,
            },
        };
        let _ = after_hook(after_ctx, CancellationToken::new()).await;
    }

    // Before compaction, prepare_request does NOT inject <recent_files>.
    let prep_hook_before = cfg.prepare_request.expect("prepare_request hook");
    let user_msg = Message::User(UserMessage {
        content: UserContent::Text("continue".to_string()),
        timestamp: 100,
    });
    let req_before = mehh_agent::types::PrepareRequestContext {
        model: session.model.clone(),
        context: mehh_agent::types::AgentContext {
            messages: Arc::new(vec![user_msg.clone()]),
            tools: None,
        },
        thinking_level: None,
    };
    assert!(
        prep_hook_before(req_before, CancellationToken::new())
            .await
            .is_none(),
        "before compaction, <recent_files> must not be injected"
    );

    // Trigger compaction.
    session
        .session
        .append_entries([crate::session::SessionEntryKind::Message {
            message: user_msg.clone(),
        }])
        .unwrap();
    let first_kept = session.session.leaf_id().unwrap().to_string();
    session
        .apply_prepared_compaction_async("summary".to_string(), first_kept, 1000)
        .await
        .unwrap();

    // Add a working checklist item too so we verify TrackedUserTail composition.
    session
        .todo_state
        .write()
        .await
        .add("verify recent files".to_string());

    let (tail_user, _hist_after, cfg_after) = session.prepare_prompt("next step");
    let prep_hook_after = cfg_after.prepare_request.expect("prepare_request hook");
    assert_eq!(
        session.system_prompt, orig_sys,
        "system_prompt must remain invariant for KV cache"
    );

    let req_after = mehh_agent::types::PrepareRequestContext {
        model: session.model.clone(),
        context: mehh_agent::types::AgentContext {
            messages: Arc::new(vec![tail_user.clone()]),
            tools: None,
        },
        thinking_level: None,
    };
    let upd1 = prep_hook_after(req_after, CancellationToken::new()).await;
    let tail_msg = upd1
        .and_then(|u| u.tail_replacement)
        .unwrap_or(tail_user);
    let tail_text = match &tail_msg {
        Message::User(u) => match &u.content {
            UserContent::Text(t) => t.clone(),
            _ => panic!("expected text content"),
        },
        _ => panic!("expected user message"),
    };
    assert!(tail_text.contains("<recent_files>"), "missing <recent_files>: {tail_text}");
    assert!(tail_text.contains("file_6.rs"));
    assert!(tail_text.contains("file_2.rs"));
    assert!(!tail_text.contains("file_1.rs"), "LRU cap 5 should evict file_1.rs");
    assert!(tail_text.contains("<working_checklist>"), "must compose with working_checklist");

    // Simulate retry on the same turn (tail_msg already has injected blocks): must not duplicate.
    let req_retry = mehh_agent::types::PrepareRequestContext {
        model: session.model.clone(),
        context: mehh_agent::types::AgentContext {
            messages: Arc::new(vec![tail_msg.clone()]),
            tools: None,
        },
        thinking_level: None,
    };
    let upd_retry = prep_hook_after(req_retry, CancellationToken::new()).await;
    assert!(
        upd_retry.is_none(),
        "retry with already-hydrated tail must not duplicate blocks"
    );

    // Persisting tail_msg via finish_prompt_async must strip <recent_files> from JSONL.
    session.finish_prompt_async(&[tail_msg]).await.unwrap();
    let persisted = session.session.active_path_entries();
    for entry in persisted {
        if let crate::session::SessionEntryKind::Message { message } = &entry.kind {
            if let Message::User(u) = message {
                if let UserContent::Text(t) = &u.content {
                    assert!(
                        !t.contains("<recent_files>"),
                        "<recent_files> must never be persisted to session JSONL: {t}"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn dc_compaction_overflow_only() {
    let dir = crate::TempTestDir::new("dc_comp_overflow_only");
    let mut model = mehh_ai::faux_frontier_model();
    model.context_window = 8_000;
    let mut sm = SessionManager::in_memory(dir.path());
    let _ = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("run build".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();
    let mut call_ast = mehh_ai::faux_assistant_message("");
    call_ast.content = vec![mehh_ai::AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
        id: "c_big".to_string(),
        name: "bash".to_string(),
        arguments: serde_json::json!({ "command": "cat big.log" })
            .as_object()
            .unwrap()
            .clone(),
        arguments_error: None,
        thought_signature: None,
    })];
    let _ = sm.append_message(Message::Assistant(call_ast)).unwrap();
    let _ = sm
        .append_message(Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "c_big".to_string(),
            tool_name: "bash".to_string(),
            content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
                text: "x".repeat(32 * 1024),
                text_signature: None,
            })],
            details: None,
            is_error: false,
            timestamp: now_ms(),
            duration_ms: None,
            usage: None,
        }))
        .unwrap();
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model.clone(),
        Arc::new(FauxProvider::new()),
        sm,
        Settings {
            harness_profile: Some(crate::settings::HarnessProfile::Minimal),
            auto_compact: None,
            ..Settings::default()
        },
        true,
    );
    let kept_bytes_before: usize = session
        .session()
        .build_context_messages()
        .iter()
        .map(|m| serde_json::to_string(m).unwrap().len())
        .sum();

    let pre_pruned = session
        .prune_oversized_old_tool_results_async()
        .await
        .unwrap();
    assert!(!pre_pruned);
    assert!(session.prepare_proactive_compaction().is_none());

    let mut overflow_ast = mehh_ai::AssistantMessage::empty_for_model(&model);
    overflow_ast.stop_reason = mehh_ai::StopReason::Error;
    overflow_ast.error_message = Some("prompt is too long: 9000 tokens > 8000 maximum".to_string());
    let overflow_detected = session.is_overflow_turn(&[Message::Assistant(overflow_ast)]);
    assert!(overflow_detected);

    assert!(session.truncate_kept_after_overflow(false).await.unwrap());
    let kept_bytes_after: usize = session
        .session()
        .build_context_messages()
        .iter()
        .map(|m| serde_json::to_string(m).unwrap().len())
        .sum();
    assert!(kept_bytes_after < kept_bytes_before);
}

#[tokio::test]
async fn dc_compaction_summary_budget() {
    let dir = crate::TempTestDir::new("dc_comp_sum_budget");
    let mut model = mehh_ai::faux_frontier_model();
    model.context_window = 1_500;
    model.max_tokens = 256;

    let mut sm = SessionManager::in_memory(dir.path());
    let _ = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("inspect utf8 log".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();
    let _ = sm
        .append_message(Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "c_utf8".to_string(),
            tool_name: "bash".to_string(),
            content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
                text: format!("OLD_HEAD_{}", "é".repeat(5_000)),
                text_signature: None,
            })],
            details: None,
            is_error: false,
            timestamp: now_ms(),
            duration_ms: None,
            usage: None,
        }))
        .unwrap();
    let _ = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("NEWEST_UTF8_TAIL_🎯".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    let summary_provider = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("## Goal\nCompacted."),
    ]));
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model.clone(),
        summary_provider.clone(),
        sm,
        Settings {
            harness_profile: Some(crate::settings::HarnessProfile::Minimal),
            auto_compact: None,
            ..Settings::default()
        },
        true,
    );

    let _ = session
        .prune_oversized_old_tool_results_async()
        .await
        .unwrap();
    let adaptive_edits_before_summary = session
        .session()
        .active_path_entries()
        .iter()
        .filter(|e| matches!(e.kind, crate::session::SessionEntryKind::ContextEdit { .. }))
        .count();
    assert_eq!(adaptive_edits_before_summary, 0);

    let prep = crate::compaction::CompactionPreparation {
        first_kept_entry_id: "kept_tail".to_string(),
        messages_to_summarize: session.session().build_context_messages(),
        tokens_before: 1_500,
        previous_summary: Some("PREV_".repeat(800)),
        read_files: Vec::new(),
        modified_files: Vec::new(),
    };
    let summary_model_window = model.context_window as usize;
    crate::compaction::compact_with_provider(
        &prep,
        &model,
        summary_provider.as_ref(),
        None,
        Some(&"INSTR_".repeat(600)),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    let reqs = summary_provider.recorded_requests();
    assert_eq!(reqs.len(), 1);
    let sys_chars = reqs[0]
        .context
        .system_prompt
        .as_deref()
        .unwrap_or("")
        .chars()
        .count();
    let user_text = match &reqs[0].context.messages[0] {
        Message::User(u) => u.content.text(),
        _ => panic!("expected user prompt"),
    };
    let summary_input_tokens = crate::compaction::estimate_chars_tokens(sys_chars)
        + crate::compaction::estimate_chars_tokens(user_text.chars().count());
    let reserved_output = reqs[0].options.max_tokens.expect("reserved max_tokens") as usize;
    assert!(
        reserved_output <= model.max_tokens as usize,
        "reserved output {reserved_output} exceeded model.max_tokens {}",
        model.max_tokens
    );
    assert!(
        summary_input_tokens + reserved_output <= summary_model_window,
        "summary budget exceeded: {summary_input_tokens} + {reserved_output} > {summary_model_window}"
    );
    let kept_newest_tail = user_text.contains("NEWEST_UTF8_TAIL_🎯");
    assert!(kept_newest_tail, "newest UTF-8 tail must survive clamping");
    assert!(!user_text.contains("OLD_HEAD_"));

    // A summary window too small for even the fixed prompt overhead fails before calling provider.
    let mut tiny_model = model;
    tiny_model.context_window = 300;
    tiny_model.max_tokens = 100;
    let tiny_provider = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("## Goal\nShould not send."),
    ]));
    let err = crate::compaction::compact_with_provider(
        &prep,
        &tiny_model,
        tiny_provider.as_ref(),
        None,
        None,
        CancellationToken::new(),
    )
    .await
    .expect_err("tiny window must fail before sending summarization request");
    assert!(err.to_string().contains("budget"));
    assert!(tiny_provider.recorded_requests().is_empty());
}

#[tokio::test]
async fn dc_semantic_wired_overflow_retry_preserves_lead_worker_and_semantic() {
    let dir = crate::TempTestDir::new("dc_sem_overflow_preserve");
    let lead_model = mehh_ai::faux_standard_model();
    let mut worker_model = mehh_ai::faux_standard_model();
    worker_model.id = "worker-model".to_string();
    let session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        lead_model.clone(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            harness_profile: Some(crate::settings::HarnessProfile::Guided),
            ..Settings::default()
        },
        true,
    );
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.worker_model = Some(worker_model);
        lw.worker_provider = Some(Arc::new(FauxProvider::new()));
        lw.lead_turns = 0;
        lw.current_turn_in_prompt = 3;
        lw.lead_rescue_remaining = 2;
        lw.escalation_count = 1;
        lw.locked_to_lead = true;
        lw.consecutive_tool_errors = 1;
    }
    {
        let mut anti = mehh_ai::lock_recover(&session.semantic_anti_loop);
        for _ in 0..5 {
            anti.observe("bash", "error: boom", true, false);
        }
        assert!(anti.break_pending());
    }
    mehh_ai::lock_recover(&session.verification).l1_passed = Some(false);

    // Overflow retry / continuation path must preserve both LeadWorker and SemanticAntiLoop state.
    let (_user, _hist, _cfg) =
        session.prepare_prompt_content_with_expand(UserContent::Text("retry".to_string()), false);
    {
        let lw = mehh_ai::lock_recover(&session.lead_worker);
        assert_eq!(lw.current_turn_in_prompt, 3);
        assert_eq!(lw.lead_rescue_remaining, 2);
        assert_eq!(lw.escalation_count, 1);
        assert!(lw.locked_to_lead);
        assert_eq!(lw.consecutive_tool_errors, 1);
        assert!(!lw.should_use_worker());
    }
    assert!(mehh_ai::lock_recover(&session.semantic_anti_loop).break_pending());
    assert_eq!(
        *mehh_ai::lock_recover(&session.turn_policy),
        session.compute_turn_policy_for_role(&lead_model, false)
    );

    // Cancelled fresh external prompt must be a no-op on LeadWorker, SemanticAntiLoop, and verification.
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    session.on_new_external_user_prompt(&cancelled).await;
    {
        let lw = mehh_ai::lock_recover(&session.lead_worker);
        assert_eq!(lw.current_turn_in_prompt, 3);
        assert_eq!(lw.lead_rescue_remaining, 2);
        assert_eq!(lw.escalation_count, 1);
        assert!(lw.locked_to_lead);
        assert_eq!(lw.consecutive_tool_errors, 1);
    }
    assert!(mehh_ai::lock_recover(&session.semantic_anti_loop).break_pending());
    assert_eq!(
        mehh_ai::lock_recover(&session.verification).l1_passed,
        Some(false)
    );

    // Uncancelled fresh external prompt resets LeadWorker, SemanticAntiLoop, and verification.
    session
        .on_new_external_user_prompt(&CancellationToken::new())
        .await;
    {
        let lw = mehh_ai::lock_recover(&session.lead_worker);
        assert_eq!(lw.current_turn_in_prompt, 0);
        assert_eq!(lw.lead_rescue_remaining, 0);
        assert_eq!(lw.escalation_count, 0);
        assert!(!lw.locked_to_lead);
        assert_eq!(lw.consecutive_tool_errors, 0);
        assert!(lw.should_use_worker());
    }
    assert!(!mehh_ai::lock_recover(&session.semantic_anti_loop).break_pending());
    assert_eq!(mehh_ai::lock_recover(&session.verification).l1_passed, None);
}

