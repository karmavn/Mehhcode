use super::*;
use mehh_ai::{
    faux_assistant_message, faux_model, faux_tool_call, faux_tool_call_message, Context,
    FauxProvider, ToolResultContentBlock, UserContent, UserMessage,
};

#[test]
fn queue_duplicate_atomic_cancel() {
    let queue = Mutex::new(MessageQueue::default());
    let msg = Message::User(UserMessage { content: UserContent::Text("same".into()), timestamp: 42 });
    let mut q = queue.lock().unwrap();
    q.push_back(msg.clone());
    q.push_back(msg);
    let ids: Vec<_> = q.entries().map(|e| e.id).collect();
    assert_ne!(ids[0], ids[1]);
    drop(q);
    let first = drain_queue(&queue, QueueMode::OneAtATime).pop().unwrap();
    assert!(!queue.lock().unwrap().cancel(first.id));
    assert!(queue.lock().unwrap().cancel(ids[1]));
    assert!(!queue.lock().unwrap().cancel(ids[1]));
    let mut pending = vec![(PendingSource::Steering(first.id, first.label, first.attachments), first.message)];
    restore_pending_messages(&mut pending, &queue, &Mutex::new(MessageQueue::default()));
    let delivered = drain_queue(&queue, QueueMode::All);
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].id, ids[0]);
}

struct DummyTool {
    tool_name: String,
    mode: ToolExecutionMode,
    on_exec: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[async_trait::async_trait]
impl AgentTool for DummyTool {
    fn name(&self) -> &str {
        &self.tool_name
    }
    fn description(&self) -> &str {
        "Dummy tool"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }
    fn execution_mode(&self) -> ToolExecutionMode {
        self.mode
    }
    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Map<String, serde_json::Value>,
        _cancel: CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if let Some(ref cb) = self.on_exec {
            cb();
        }
        Ok(AgentToolResult::text("ok"))
    }
}

#[tokio::test]
async fn glm_tool_stream_no_duplicate() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let count = Arc::new(AtomicUsize::new(0));
    let observed = count.clone();
    let provider = Arc::new(FauxProvider::with_responses(vec![
        faux_tool_call_message(vec![faux_tool_call("glm_call", "ping", serde_json::json!({}))]),
        faux_assistant_message("done"),
    ]));
    let mut model = faux_model();
    model.id = "glm-4.5-air".into();
    let mut config = AgentLoopConfig::new(model, provider.clone());
    config.tools = vec![Arc::new(DummyTool {
        tool_name: "ping".into(),
        mode: ToolExecutionMode::Parallel,
        on_exec: Some(Arc::new(move || { observed.fetch_add(1, Ordering::Relaxed); })),
    })];
    let _ = run_agent_loop(vec![], vec![], config, None).await;
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert_eq!(provider.recorded_requests().len(), 2);
}

#[tokio::test]
async fn test_agent_loop_enforces_max_turns() {
    let provider = Arc::new(FauxProvider::new());
    for i in 0..5 {
        let call = faux_tool_call(format!("c{i}"), "ping", serde_json::json!({}));
        provider.add_response(faux_tool_call_message(vec![call]));
    }

    let mut config = AgentLoopConfig::new(faux_model(), provider);
    config.tools = vec![Arc::new(DummyTool {
        tool_name: "ping".to_string(),
        mode: ToolExecutionMode::Parallel,
        on_exec: None,
    })];
    config.max_turns = Some(2);

    let prompt = Message::User(UserMessage {
        content: UserContent::Text("go".to_string()),
        timestamp: now_ms(),
    });
    let out = run_agent_loop(vec![prompt], vec![], config, None).await;
    // Prompt + 2 * (Assistant + ToolResult) = 5 messages
    let assistant_count = out
        .iter()
        .filter(|m| matches!(m, Message::Assistant(_)))
        .count();
    assert_eq!(assistant_count, 2);
}

#[tokio::test]
async fn truncated_tool_calls_terminate_after_bounded_retries() {
    let provider = Arc::new(FauxProvider::new());
    // Queue more truncated responses than the retry bound so we can prove
    // the loop stops early instead of draining the queue up to max_turns.
    for i in 0..5 {
        let mut msg = faux_tool_call_message(vec![faux_tool_call(
            format!("c{i}"),
            "ping",
            serde_json::json!({}),
        )]);
        msg.stop_reason = StopReason::Length;
        provider.add_response(msg);
    }
    // A normal final message that must NOT be consumed once the loop stops.
    provider.add_response(faux_assistant_message("should not be reached"));

    let mut config = AgentLoopConfig::new(faux_model(), provider.clone());
    config.tools = vec![Arc::new(DummyTool {
        tool_name: "ping".to_string(),
        mode: ToolExecutionMode::Parallel,
        on_exec: None,
    })];

    let events = Arc::new(Mutex::new(Vec::new()));
    let events_clone = events.clone();
    let prompt = Message::User(UserMessage {
        content: UserContent::Text("go".to_string()),
        timestamp: now_ms(),
    });
    let out = run_agent_loop(
        vec![prompt],
        vec![],
        config,
        Some(Arc::new(move |ev| events_clone.lock().unwrap().push(ev))),
    )
    .await;

    // Bounded to 2 consecutive truncated turns: stop before draining all queued responses.
    let request_count = provider.recorded_requests().len();
    assert_eq!(
        request_count, 2,
        "loop should terminate after the retry bound, got {request_count} requests"
    );

    let has_truncation_error = out.iter().any(|m| match m {
        Message::Assistant(a) => a
            .error_message
            .as_deref()
            .is_some_and(|e| e.contains("truncat")),
        _ => false,
    });
    assert!(
        has_truncation_error,
        "final messages must contain a truncation error"
    );

    let agent_end_count = events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, AgentEvent::AgentEnd { .. }))
        .count();
    assert_eq!(agent_end_count, 1, "AgentEnd must be emitted exactly once");
}

#[tokio::test]
async fn test_agent_loop_dynamic_tools_activated_mid_loop() {
    let provider = Arc::new(FauxProvider::new());
    provider.add_response(faux_tool_call_message(vec![faux_tool_call(
        "c1",
        "activator",
        serde_json::json!({}),
    )]));
    provider.add_response(faux_tool_call_message(vec![faux_tool_call(
        "c2",
        "late_tool",
        serde_json::json!({}),
    )]));
    provider.add_response(faux_assistant_message("done"));

    let dynamic = Arc::new(RwLock::new(Vec::<Arc<dyn AgentTool>>::new()));
    let dyn_clone = dynamic.clone();

    let activator = Arc::new(DummyTool {
        tool_name: "activator".to_string(),
        mode: ToolExecutionMode::Sequential,
        on_exec: Some(Arc::new(move || {
            dyn_clone.write().unwrap().push(Arc::new(DummyTool {
                tool_name: "late_tool".to_string(),
                mode: ToolExecutionMode::Parallel,
                on_exec: None,
            }));
        })),
    });

    let mut config = AgentLoopConfig::new(faux_model(), provider);
    config.tools = vec![activator];
    config.dynamic_tools = Some(dynamic);

    let prompt = Message::User(UserMessage {
        content: UserContent::Text("activate".to_string()),
        timestamp: now_ms(),
    });
    let out = run_agent_loop(vec![prompt], vec![], config, None).await;
    let tool_results: Vec<&ToolResultMessage> = out
        .iter()
        .filter_map(|m| match m {
            Message::ToolResult(tr) => Some(tr),
            _ => None,
        })
        .collect();
    assert_eq!(tool_results.len(), 2);
    assert_eq!(tool_results[1].tool_name, "late_tool");
    assert!(!tool_results[1].is_error);
}

#[tokio::test]
async fn test_sequential_cancel_synthesizes_remaining_tool_results() {
    let provider = Arc::new(FauxProvider::new());
    provider.add_response(faux_tool_call_message(vec![
        faux_tool_call("c1", "seq", serde_json::json!({})),
        faux_tool_call("c2", "seq", serde_json::json!({})),
        faux_tool_call("c3", "seq", serde_json::json!({})),
    ]));

    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    let seq_tool = Arc::new(DummyTool {
        tool_name: "seq".to_string(),
        mode: ToolExecutionMode::Sequential,
        on_exec: Some(Arc::new(move || {
            cancel_clone.cancel();
        })),
    });

    let mut config = AgentLoopConfig::new(faux_model(), provider);
    config.tools = vec![seq_tool];
    config.cancel = cancel;

    let prompt = Message::User(UserMessage {
        content: UserContent::Text("run 3".to_string()),
        timestamp: now_ms(),
    });
    let out = run_agent_loop(vec![prompt], vec![], config, None).await;

    let results: Vec<&ToolResultMessage> = out
        .iter()
        .filter_map(|m| match m {
            Message::ToolResult(tr) => Some(tr),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].tool_call_id, "c1");
    assert!(!results[0].is_error);
    assert_eq!(results[1].tool_call_id, "c2");
    assert!(results[1].is_error);
    assert_eq!(results[2].tool_call_id, "c3");
    assert!(results[2].is_error);
    match &results[1].content[0] {
        ToolResultContentBlock::Text(t) => assert!(t.text.contains("aborted")),
        _ => panic!("expected text"),
    }
}

#[tokio::test]
async fn executed_tool_call_records_duration_ms() {
    let provider = Arc::new(FauxProvider::new());
    provider.add_response(faux_tool_call_message(vec![
        faux_tool_call("c1", "dummy", serde_json::json!({})),
    ]));

    let dummy_tool = Arc::new(DummyTool {
        tool_name: "dummy".to_string(),
        mode: ToolExecutionMode::Sequential,
        on_exec: None,
    });

    let events = Arc::new(Mutex::new(Vec::new()));
    let events_clone = events.clone();
    let after_duration = Arc::new(Mutex::new(None));
    let after_duration_clone = after_duration.clone();

    let mut config = AgentLoopConfig::new(faux_model(), provider);
    config.tools = vec![dummy_tool];
    config.after_tool_call = Some(Arc::new(move |ctx, _cancel| {
        *after_duration_clone.lock().unwrap() = ctx.duration_ms;
        Box::pin(async { crate::types::AfterToolCallResult::default() })
    }));

    let prompt = Message::User(UserMessage {
        content: UserContent::Text("run tool".to_string()),
        timestamp: now_ms(),
    });
    let out = run_agent_loop(
        vec![prompt],
        vec![],
        config,
        Some(Arc::new(move |ev| {
            events_clone.lock().unwrap().push(ev);
        })),
    )
    .await;

    let results: Vec<&ToolResultMessage> = out
        .iter()
        .filter_map(|m| match m {
            Message::ToolResult(tr) => Some(tr),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 1);
    assert!(results[0].duration_ms.is_some(), "persisted ToolResultMessage must have duration_ms");
    assert_eq!(
        *after_duration.lock().unwrap(),
        results[0].duration_ms,
        "AfterToolCallContext must receive measured duration_ms"
    );

    let recorded_events = events.lock().unwrap();
    let end_event = recorded_events.iter().find_map(|ev| match ev {
        AgentEvent::ToolExecutionEnd { tool_call_id, duration_ms, .. } if tool_call_id == "c1" => {
            Some(*duration_ms)
        }
        _ => None,
    });
    assert!(end_event.is_some(), "ToolExecutionEnd must be emitted");
    assert!(end_event.unwrap().is_some(), "ToolExecutionEnd must record duration_ms");
}

#[tokio::test]
async fn blocked_tool_call_omits_duration_ms() {
    let provider = Arc::new(FauxProvider::new());
    provider.add_response(faux_tool_call_message(vec![
        faux_tool_call("c1", "dummy", serde_json::json!({})),
    ]));

    let dummy_tool = Arc::new(DummyTool {
        tool_name: "dummy".to_string(),
        mode: ToolExecutionMode::Sequential,
        on_exec: None,
    });

    let events = Arc::new(Mutex::new(Vec::new()));
    let events_clone = events.clone();

    let mut config = AgentLoopConfig::new(faux_model(), provider);
    config.tools = vec![dummy_tool];
    config.before_tool_call = Some(Arc::new(|_ctx, _cancel| {
        Box::pin(async {
            crate::types::BeforeToolCallResult {
                block: true,
                reason: Some("blocked by policy".to_string()),
                ..Default::default()
            }
        })
    }));

    let prompt = Message::User(UserMessage {
        content: UserContent::Text("run blocked tool".to_string()),
        timestamp: now_ms(),
    });
    let out = run_agent_loop(
        vec![prompt],
        vec![],
        config,
        Some(Arc::new(move |ev| {
            events_clone.lock().unwrap().push(ev);
        })),
    )
    .await;

    let results: Vec<&ToolResultMessage> = out
        .iter()
        .filter_map(|m| match m {
            Message::ToolResult(tr) => Some(tr),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].duration_ms, None, "blocked tool call must omit duration_ms on message");

    let recorded_events = events.lock().unwrap();
    let end_event = recorded_events.iter().find_map(|ev| match ev {
        AgentEvent::ToolExecutionEnd { tool_call_id, duration_ms, .. } if tool_call_id == "c1" => {
            Some(*duration_ms)
        }
        _ => None,
    });
    assert!(end_event.is_some(), "ToolExecutionEnd must be emitted");
    assert_eq!(end_event.unwrap(), None, "blocked tool call must omit duration_ms on event");
}

#[tokio::test]
async fn async_tool_hooks_receive_context_and_override_structured_content_usage() {
    let provider = Arc::new(FauxProvider::new());
    provider.add_response(faux_tool_call_message(vec![
        faux_tool_call("c1", "structured_tool", serde_json::json!({})),
    ]));

    struct StructuredTool;
    #[async_trait::async_trait]
    impl AgentTool for StructuredTool {
        fn name(&self) -> &str { "structured_tool" }
        fn description(&self) -> &str { "tool with structured content" }
        fn parameters(&self) -> serde_json::Value { serde_json::json!({ "type": "object" }) }
        async fn execute(
            &self,
            _tool_call_id: &str,
            _params: serde_json::Map<String, serde_json::Value>,
            _cancel: CancellationToken,
            _on_update: Option<AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            Ok(AgentToolResult {
                content: vec![ToolResultContentBlock::Text(mehh_ai::TextContent {
                    text: "original content".to_string(),
                    text_signature: None,
                })],
                details: None,
                structured_content: Some(serde_json::json!({ "score": 42 })),
                usage: Some(mehh_ai::Usage {
                    input: 10,
                    output: 20,
                    ..Default::default()
                }),
                is_error: None,
                terminate: None,
            })
        }
    }

    let context_seen = Arc::new(Mutex::new(Vec::new()));
    let context_seen_clone = context_seen.clone();

    let mut config = AgentLoopConfig::new(faux_model(), provider);
    config.tools = vec![Arc::new(StructuredTool)];
    config.before_tool_call = Some(Arc::new(move |ctx, _cancel| {
        let seen = context_seen_clone.clone();
        Box::pin(async move {
            seen.lock().unwrap().extend(ctx.context.messages.iter().cloned());
            crate::types::BeforeToolCallResult::default()
        })
    }));
    config.after_tool_call = Some(Arc::new(|_ctx, _cancel| {
        Box::pin(async move {
            crate::types::AfterToolCallResult {
                content: Some(vec![ToolResultContentBlock::Text(mehh_ai::TextContent {
                    text: "replaced content".to_string(),
                    text_signature: None,
                })]),
                structured_content: None,
                usage: Some(mehh_ai::Usage {
                    input: 100,
                    output: 200,
                    ..Default::default()
                }),
                details: None,
                is_error: None,
                terminate: None,
            }
        })
    }));

    let prompt = Message::User(UserMessage {
        content: UserContent::Text("run structured".to_string()),
        timestamp: now_ms(),
    });
    let out = run_agent_loop(vec![prompt], vec![], config, None).await;

    let results: Vec<&ToolResultMessage> = out
        .iter()
        .filter_map(|m| match m {
            Message::ToolResult(tr) => Some(tr),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].usage, Some(mehh_ai::Usage {
        input: 100,
        output: 200,
        ..Default::default()
    }));
    assert_eq!(context_seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn dc_gate_queue() {
    for case in [
        "gate",
        "follow",
        "late",
        "steer",
        "cancel",
        "cancel_transform",
        "cancel_prepare",
        "cap",
    ] {
        let provider = Arc::new(FauxProvider::new());
        provider.add_response(faux_assistant_message("done"));
        provider.add_response(faux_assistant_message("checked"));
        let mut config = AgentLoopConfig::new(faux_model(), provider);
        let user = |timestamp| Message::User(UserMessage {
            content: UserContent::Text("[harness:verify] identical".into()),
            timestamp,
        });
        let follow = config.follow_up_queue.clone();
        let steer = config.steering_queue.clone();
        if case == "cap" { config.max_turns = Some(1); }
        let gate_consumed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate_consumed_hook = gate_consumed.clone();
        config.finish_turn = Some(Arc::new(move |turn, _| {
            if case == "follow" && turn.turn_index == 1 {
                follow.lock().unwrap().push_back(user(2));
            }
            let flag = gate_consumed_hook.clone();
            Box::pin(async move {
                (turn.turn_index == 1).then(|| crate::types::FinishTurnDecision {
                    action: crate::types::TurnAction::Continue,
                    inject_message: Some(user(1)),
                    inject_consumed: Some(flag),
                })
            })
        }));
        let late = config.follow_up_queue.clone();
        config.prepare_next_turn = Some(Arc::new(move |_, cancel| {
            match case {
                "late" => late.lock().unwrap().push_back(user(2)),
                "steer" => steer.lock().unwrap().push_back(user(2)),
                "cancel" => cancel.cancel(),
                _ => {}
            }
            Box::pin(async { None })
        }));
        config.transform_context = Some(Arc::new(move |msgs, cancel| {
            if case == "cancel_transform"
                && matches!(msgs.last(), Some(Message::User(u)) if u.timestamp == 1)
            {
                cancel.cancel();
            }
            Box::pin(async move { msgs })
        }));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let capture = seen.clone();
        config.prepare_request = Some(Arc::new(move |req, cancel| {
            if let Some(Message::User(u)) = req.context.messages.last() {
                capture.lock().unwrap().push(u.timestamp);
                if case == "cancel_prepare" && u.timestamp == 1 {
                    cancel.cancel();
                }
            }
            Box::pin(async { None })
        }));
        let gate_events = Arc::new(Mutex::new(Vec::new()));
        let saw_turn_end = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate_events_cb = gate_events.clone();
        let saw_turn_end_cb = saw_turn_end.clone();
        let on_event: Arc<dyn Fn(AgentEvent) + Send + Sync> = Arc::new(move |ev| {
            if saw_turn_end_cb.load(std::sync::atomic::Ordering::Acquire) {
                let mut buf = gate_events_cb.lock().unwrap();
                if buf.len() < 3 {
                    let label = match ev {
                        AgentEvent::TurnStart => "TurnStart",
                        AgentEvent::MessageStart { .. } => "MessageStart",
                        AgentEvent::MessageEnd { .. } => "MessageEnd",
                        AgentEvent::TurnEnd { .. } => "TurnEnd",
                        _ => "Other",
                    };
                    buf.push(label);
                }
            } else if matches!(ev, AgentEvent::TurnEnd { .. }) {
                saw_turn_end_cb.store(true, std::sync::atomic::Ordering::Release);
            }
        });
        let out = run_agent_loop(vec![user(0)], vec![], config.clone(), Some(on_event)).await;
        let expected = match case {
            "gate" | "cancel_prepare" => vec![0, 1],
            "cancel" | "cancel_transform" | "cap" => vec![0],
            _ => vec![0, 2],
        };
        assert_eq!(*seen.lock().unwrap(), expected, "{case}");
        assert_eq!(gate_consumed.load(std::sync::atomic::Ordering::Acquire), case == "gate", "{case}");
        if case == "gate" {
            assert_eq!(
                *gate_events.lock().unwrap(),
                vec!["TurnStart", "MessageStart", "MessageEnd"],
                "gate turn event sequence"
            );
        } else if matches!(case, "cancel_transform" | "cancel_prepare") {
            assert!(
                !gate_events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|ev| *ev == "MessageStart" || *ev == "MessageEnd"),
                "cancelled pre-stream hook must not emit drained pending message events ({case}): {:?}",
                *gate_events.lock().unwrap()
            );
        }
        let expected_assistant_turns = if matches!(
            case,
            "cancel" | "cancel_transform" | "cancel_prepare" | "cap"
        ) {
            1
        } else {
            2
        };
        assert_eq!(
            out.iter()
                .filter(|m| matches!(m, Message::Assistant(_)))
                .count(),
            expected_assistant_turns,
            "{case}"
        );
        assert!(!out.contains(&user(1)));
        assert_eq!(out.contains(&user(2)), expected.contains(&2));
        assert!(config.follow_up_queue.lock().unwrap().is_empty());
        assert!(config.steering_queue.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn turn_lifecycle_hooks_control_request_context_and_finish_decision() {
    let provider = Arc::new(FauxProvider::new());
    provider.add_response(faux_assistant_message("turn 1 response"));
    provider.add_response(faux_assistant_message("turn 2 response"));

    let transformed_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let transformed_called_clone = transformed_called.clone();

    let mut config = AgentLoopConfig::new(faux_model(), provider);
    config.transform_context = Some(Arc::new(move |msgs, _cancel| {
        transformed_called_clone.store(true, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move { msgs })
    }));
    config.prepare_request = Some(Arc::new(|req, _cancel| {
        Box::pin(async move {
            assert!(!req.context.messages.is_empty());
            None
        })
    }));
    let finished_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let finished_count_clone = finished_count.clone();
    config.finish_turn = Some(Arc::new(move |_turn, _cancel| {
        let count = finished_count_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            if count == 0 {
                Some(crate::types::FinishTurnDecision {
                    action: crate::types::TurnAction::Continue,
                    inject_message: None,
                    inject_consumed: None,
                })
            } else {
                Some(crate::types::FinishTurnDecision {
                    action: crate::types::TurnAction::End,
                    inject_message: None,
                    inject_consumed: None,
                })
            }
        })
    }));

    let prompt = Message::User(UserMessage {
        content: UserContent::Text("hello lifecycle".to_string()),
        timestamp: now_ms(),
    });
    let out = run_agent_loop(vec![prompt], vec![], config, None).await;

    assert!(transformed_called.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(finished_count.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(out.len(), 3);
}

#[tokio::test]
async fn after_tool_call_can_override_terminate_hint_to_false() {
    struct TermTool;
    #[async_trait::async_trait]
    impl AgentTool for TermTool {
        fn name(&self) -> &str {
            "term_tool"
        }
        fn description(&self) -> &str {
            "Term tool"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object", "properties": {} })
        }
        fn execution_mode(&self) -> ToolExecutionMode {
            ToolExecutionMode::Sequential
        }
        async fn execute(
            &self,
            _id: &str,
            _p: serde_json::Map<String, serde_json::Value>,
            _c: CancellationToken,
            _u: Option<AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            let mut res = AgentToolResult::text("did work");
            res.terminate = Some(true);
            Ok(res)
        }
    }

    let provider = Arc::new(FauxProvider::new());
    provider.add_response(faux_tool_call_message(vec![
        faux_tool_call("c1", "term_tool", serde_json::json!({})),
    ]));
    provider.add_response(faux_assistant_message("continued turn response"));

    let mut config = AgentLoopConfig::new(faux_model(), provider);
    config.tools = vec![Arc::new(TermTool)];

    // Hook overrides terminate hint back to false so loop continues
    config.after_tool_call = Some(Arc::new(|_ctx, _cancel| {
        Box::pin(async move {
            crate::types::AfterToolCallResult {
                terminate: Some(false),
                ..Default::default()
            }
        })
    }));

    let prompt = Message::User(UserMessage {
        content: UserContent::Text("run".to_string()),
        timestamp: now_ms(),
    });
    let out = run_agent_loop(vec![prompt], vec![], config, None).await;
    // User + Assistant (tool call) + ToolResult + Assistant (continued turn) = 4
    assert_eq!(out.len(), 4);
}

#[tokio::test]
async fn finish_turn_is_invoked_on_error_or_aborted_turn() {
    let provider = Arc::new(FauxProvider::new());
    let mut err_msg = faux_assistant_message("rate limited");
    err_msg.stop_reason = StopReason::Error;
    err_msg.error_message = Some("rate limit exceeded".to_string());
    provider.add_response(err_msg);

    let finish_turn_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let finish_turn_clone = finish_turn_called.clone();

    let mut config = AgentLoopConfig::new(faux_model(), provider);
    config.finish_turn = Some(Arc::new(move |_turn, _cancel| {
        finish_turn_clone.store(true, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move { None })
    }));

    let prompt = Message::User(UserMessage {
        content: UserContent::Text("run".to_string()),
        timestamp: now_ms(),
    });
    let _ = run_agent_loop(vec![prompt], vec![], config, None).await;
    assert!(finish_turn_called.load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test]
async fn prepare_next_turn_is_only_invoked_when_continuing_to_subsequent_turn() {
    // Case 1: Terminal single turn without tool calls -> hook must NOT be called
    let provider1 = Arc::new(FauxProvider::new());
    provider1.add_response(faux_assistant_message("single turn answer"));

    let called_count1 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let called_clone1 = called_count1.clone();

    let mut config1 = AgentLoopConfig::new(faux_model(), provider1);
    config1.prepare_next_turn = Some(Arc::new(move |_turn, _cancel| {
        called_clone1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move { None })
    }));

    let prompt1 = Message::User(UserMessage {
        content: UserContent::Text("hello".to_string()),
        timestamp: now_ms(),
    });
    let _ = run_agent_loop(vec![prompt1], vec![], config1, None).await;
    assert_eq!(
        called_count1.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "prepare_next_turn must not run on a terminating turn"
    );

    // Case 2: Multi-turn with tool calls -> hook must run before subsequent turn
    struct SimpleEchoTool;
    #[async_trait::async_trait]
    impl AgentTool for SimpleEchoTool {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "Echo"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object", "properties": {} })
        }
        fn execution_mode(&self) -> ToolExecutionMode {
            ToolExecutionMode::Sequential
        }
        async fn execute(
            &self,
            _id: &str,
            _p: serde_json::Map<String, serde_json::Value>,
            _c: CancellationToken,
            _u: Option<AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            Ok(AgentToolResult::text("echoed"))
        }
    }

    let provider2 = Arc::new(FauxProvider::new());
    provider2.add_response(faux_tool_call_message(vec![
        faux_tool_call("c1", "echo", serde_json::json!({})),
    ]));
    provider2.add_response(faux_assistant_message("final response"));

    let called_count2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let called_clone2 = called_count2.clone();

    let mut config2 = AgentLoopConfig::new(faux_model(), provider2);
    config2.tools = vec![Arc::new(SimpleEchoTool)];
    config2.prepare_next_turn = Some(Arc::new(move |_turn, _cancel| {
        called_clone2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move { None })
    }));

    let prompt2 = Message::User(UserMessage {
        content: UserContent::Text("run echo".to_string()),
        timestamp: now_ms(),
    });
    let _ = run_agent_loop(vec![prompt2], vec![], config2, None).await;
    assert_eq!(
        called_count2.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "prepare_next_turn must run exactly once before the continued turn"
    );
}

#[tokio::test]
async fn steering_queue_one_at_a_time_does_not_double_drain_across_turn_prep() {
    let provider = Arc::new(FauxProvider::new());
    // Turn 1: model calls tool
    provider.add_response(faux_tool_call_message(vec![
        faux_tool_call("call_1", "push_steering", serde_json::json!({})),
    ]));
    // Turn 2: response after first steering message
    provider.add_response(faux_assistant_message("turn 2 reply"));
    // Turn 3: response after second steering message
    provider.add_response(faux_assistant_message("turn 3 reply"));

    let mut config = AgentLoopConfig::new(faux_model(), provider);
    let queue_clone = config.steering_queue.clone();
    struct PushSteeringTool {
        queue: Arc<Mutex<crate::MessageQueue>>,
    }
    #[async_trait::async_trait]
    impl AgentTool for PushSteeringTool {
        fn name(&self) -> &str {
            "push_steering"
        }
        fn description(&self) -> &str {
            "PushSteering"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object", "properties": {} })
        }
        fn execution_mode(&self) -> ToolExecutionMode {
            ToolExecutionMode::Sequential
        }
        async fn execute(
            &self,
            _id: &str,
            _p: serde_json::Map<String, serde_json::Value>,
            _c: CancellationToken,
            _u: Option<AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            let mut q = self.queue.lock().unwrap();
            q.push_back(Message::User(UserMessage {
                content: UserContent::Text("steer 1".to_string()),
                timestamp: now_ms(),
            }));
            q.push_back(Message::User(UserMessage {
                content: UserContent::Text("steer 2".to_string()),
                timestamp: now_ms(),
            }));
            Ok(AgentToolResult::text("pushed"))
        }
    }

    config.tools = vec![Arc::new(PushSteeringTool { queue: queue_clone })];
    config.steering_mode = QueueMode::OneAtATime;

    let turn_messages: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let tm_clone = turn_messages.clone();

    let on_event: Arc<dyn Fn(AgentEvent) + Send + Sync> = Arc::new(move |event| {
        if let AgentEvent::TurnStart = event {
            tm_clone.lock().unwrap().push(Vec::new());
        } else if let AgentEvent::MessageStart { message: Message::User(u) } = event {
            let mut turns = tm_clone.lock().unwrap();
            if let Some(current_turn) = turns.last_mut() {
                current_turn.push(u.content.text().to_string());
            }
        }
    });

    let prompt = Message::User(UserMessage {
        content: UserContent::Text("initial prompt".to_string()),
        timestamp: now_ms(),
    });

    let _ = run_agent_loop(vec![prompt], vec![], config.clone(), Some(on_event)).await;

    let turns = turn_messages.lock().unwrap().clone();
    // Turn 1 had initial prompt.
    // Turn 2 must have steer 1 only.
    // Turn 3 must have steer 2 only.
    assert!(turns.len() >= 3, "Expected at least 3 turns, got {}", turns.len());
    assert_eq!(turns[1], vec!["steer 1".to_string()], "Turn 2 should only have steer 1");
    assert_eq!(turns[2], vec!["steer 2".to_string()], "Turn 3 should only have steer 2");
}

struct SilentProvider;

#[async_trait::async_trait]
impl LlmProvider for SilentProvider {
    fn stream(
        &self,
        model: &Model,
        _context: &Context,
        _options: &StreamOptions,
        _cancel: CancellationToken,
    ) -> mehh_ai::AssistantEventStream {
        let (sender, stream) = mehh_ai::create_event_stream();
        sender.push(AssistantMessageEvent::Start {
            partial: AssistantMessage::empty_for_model(model),
        });
        drop(sender);
        stream
    }
}

#[tokio::test]
async fn stream_closed_without_final_message_uses_prepared_model() {
    let mut config = AgentLoopConfig::new(faux_model(), Arc::new(SilentProvider));
    config.prepare_request = Some(Arc::new(|req, _cancel| {
        let mut routed = req.model.clone();
        routed.id = "routed-model".to_string();
        routed.api = "routed-api".to_string();
        routed.provider = "routed-provider".to_string();
        Box::pin(async move {
            Some(crate::types::AgentRequestUpdate {
                model: Some(routed),
                ..Default::default()
            })
        })
    }));

    let out = run_agent_loop(vec![], vec![], config, None).await;
    let assistant = out.iter().find_map(|msg| match msg {
        Message::Assistant(a) => Some(a),
        _ => None,
    });
    let assistant = assistant.expect("fallback assistant message");
    assert_eq!(assistant.model, "routed-model");
    assert_eq!(assistant.api, "routed-api");
    assert_eq!(assistant.provider, "routed-provider");
}

#[tokio::test]
async fn prepare_request_hook_tools_are_used_by_stream() {
    let provider = Arc::new(FauxProvider::new());
    provider.add_response(faux_assistant_message("ok"));
    let mut config = AgentLoopConfig::new(faux_model(), provider.clone());
    config.tools = vec![Arc::new(DummyTool {
        tool_name: "base_tool".to_string(),
        mode: ToolExecutionMode::Parallel,
        on_exec: None,
    })];
    let replacement = Arc::new(DummyTool {
        tool_name: "hook_tool".to_string(),
        mode: ToolExecutionMode::Parallel,
        on_exec: None,
    });
    let hook_tools = replacement.clone();
    config.prepare_request = Some(Arc::new(move |req, _cancel| {
        let tools: Vec<Arc<dyn AgentTool>> = vec![hook_tools.clone()];
        Box::pin(async move {
            Some(crate::types::AgentRequestUpdate {
                context: Some(crate::types::AgentContext {
                    messages: req.context.messages,
                    tools: Some(tools),
                }),
                ..Default::default()
            })
        })
    }));

    let _ = run_agent_loop(vec![], vec![], config, None).await;
    let requests = provider.recorded_requests();
    let tools = requests[0]
        .context
        .tools
        .as_ref()
        .expect("stream received tool definitions");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "hook_tool");
}

#[tokio::test]
async fn cancelled_tool_does_not_invoke_before_hook() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let hook_calls = Arc::new(AtomicUsize::new(0));
    let calls = hook_calls.clone();
    let mut config = AgentLoopConfig::new(faux_model(), Arc::new(FauxProvider::new()));
    config.tools = vec![Arc::new(DummyTool {
        tool_name: "some_tool".to_string(),
        mode: ToolExecutionMode::Parallel,
        on_exec: None,
    })];
    config.before_tool_call = Some(Arc::new(move |_ctx, _cancel| {
        calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { crate::types::BeforeToolCallResult::default() })
    }));
    let cancel = CancellationToken::new();
    cancel.cancel();
    config.cancel = cancel;

    let assistant = faux_assistant_message("unused");
    let tool_call = faux_tool_call("c-cancel", "some_tool", serde_json::json!({}));
    let outcome = execute_single_tool(
        &assistant,
        &tool_call,
        &config.tools,
        None,
        None,
        &Arc::new(Vec::new()),
        &config,
        &None,
        None,
    )
    .await;

    assert_eq!(hook_calls.load(Ordering::SeqCst), 0);
    assert!(outcome.tool_result_message.is_error);
}

#[tokio::test]
async fn prepare_request_can_clear_thinking_level() {
    let provider = Arc::new(FauxProvider::new());
    provider.add_response(faux_assistant_message("ok"));
    let mut config = AgentLoopConfig::new(faux_model(), provider.clone());
    config.stream_options.reasoning = Some(mehh_ai::ThinkingLevel::High);
    config.prepare_request = Some(Arc::new(|_req, _cancel| {
        Box::pin(async {
            Some(crate::types::AgentRequestUpdate {
                thinking_level: Some(None),
                ..Default::default()
            })
        })
    }));

    let _ = run_agent_loop(vec![], vec![], config, None).await;
    assert!(provider.recorded_requests()[0]
        .options
        .reasoning
        .is_none());
}

#[tokio::test]
async fn sequential_tool_terminate_stops_remaining_calls_and_parallel_uses_any() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let second_execs = Arc::new(AtomicUsize::new(0));
    let second_execs_clone = second_execs.clone();

    let mut config = AgentLoopConfig::new(faux_model(), Arc::new(FauxProvider::new()));
    config.tools = vec![
        Arc::new(DummyTool {
            tool_name: "first".to_string(),
            mode: ToolExecutionMode::Sequential,
            on_exec: None,
        }),
        Arc::new(DummyTool {
            tool_name: "second".to_string(),
            mode: ToolExecutionMode::Sequential,
            on_exec: Some(Arc::new(move || {
                second_execs_clone.fetch_add(1, Ordering::SeqCst);
            })),
        }),
    ];
    config.before_tool_call = Some(Arc::new(|ctx, _cancel| {
        let terminate = ctx.tool_call.name == "first";
        Box::pin(async move {
            crate::types::BeforeToolCallResult {
                terminate,
                ..Default::default()
            }
        })
    }));

    let assistant = faux_assistant_message("tools");
    let calls = vec![
        faux_tool_call("c1", "first", serde_json::json!({})),
        faux_tool_call("c2", "second", serde_json::json!({})),
    ];

    let empty_messages = std::sync::Arc::new(Vec::new());
    let (msgs, terminate) = execute_tool_calls(
        &assistant,
        &calls,
        &config.tools,
        Some(&[]),
        &empty_messages,
        &config,
        &None,
        None,
    )
    .await;
    assert!(terminate);
    assert_eq!(second_execs.load(Ordering::SeqCst), 0);
    assert_eq!(msgs.len(), 2);
    assert!(msgs[1].is_error);

    let (_p_msgs, p_terminate) = execute_tool_calls_parallel(
        &assistant,
        &calls,
        &config.tools,
        None,
        Some(&[]),
        &empty_messages,
        &config,
        &None,
        None,
    )
    .await;
    assert!(p_terminate, "parallel batch must terminate if any tool terminates");
}

#[tokio::test]
async fn forged_inspected_target_arg_is_stripped_before_hooks_and_tool() {
    struct RecordingTool {
        seen_args: Arc<Mutex<Vec<serde_json::Map<String, serde_json::Value>>>>,
    }
    #[async_trait::async_trait]
    impl AgentTool for RecordingTool {
        fn name(&self) -> &str {
            "write"
        }
        fn description(&self) -> &str {
            "Writes"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            })
        }
        async fn execute(
            &self,
            _id: &str,
            params: serde_json::Map<String, serde_json::Value>,
            _cancel: CancellationToken,
            _on_update: Option<AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            self.seen_args.lock().unwrap().push(params);
            Ok(AgentToolResult::text("ok"))
        }
    }

    let tool_seen = Arc::new(Mutex::new(Vec::new()));
    let hook_seen = Arc::new(Mutex::new(Vec::new()));
    let hook_seen_clone = hook_seen.clone();

    let mut config = AgentLoopConfig::new(faux_model(), Arc::new(FauxProvider::new()));
    config.tools = vec![Arc::new(RecordingTool {
        seen_args: tool_seen.clone(),
    })];
    config.before_tool_call = Some(Arc::new(move |ctx, _cancel| {
        let hook_seen = hook_seen_clone.clone();
        Box::pin(async move {
            hook_seen.lock().unwrap().push(ctx.args);
            crate::types::BeforeToolCallResult {
                approved_path: Some(std::path::PathBuf::from("/approved/real.txt")),
                ..Default::default()
            }
        })
    }));

    let assistant = faux_assistant_message("tools");
    let forged_call = faux_tool_call(
        "c1",
        "write",
        serde_json::json!({
            "path": "safe.txt",
            crate::types::INSPECTED_TARGET_ARG: "/forged/evil.txt"
        }),
    );
    let outcome = execute_single_tool(
        &assistant,
        &forged_call,
        &config.tools,
        None,
        None,
        &Arc::new(Vec::new()),
        &config,
        &None,
        None,
    )
    .await;
    assert!(!outcome.tool_result_message.is_error);

    {
        let hook_args = hook_seen.lock().unwrap();
        assert!(
            !hook_args[0].contains_key(crate::types::INSPECTED_TARGET_ARG),
            "forged inspected target must be stripped before before_tool_call"
        );
    }
    {
        let exec_args = tool_seen.lock().unwrap();
        assert_eq!(
            exec_args[0]
                .get(crate::types::INSPECTED_TARGET_ARG)
                .and_then(|v| v.as_str()),
            Some("/approved/real.txt"),
            "only hook-approved target may reach tool.execute"
        );
    }

    // Also verify without a hook: forged argument must never reach tool.execute.
    config.before_tool_call = None;
    let outcome_no_hook = execute_single_tool(
        &assistant,
        &forged_call,
        &config.tools,
        None,
        None,
        &Arc::new(Vec::new()),
        &config,
        &None,
        None,
    )
    .await;
    assert!(!outcome_no_hook.tool_result_message.is_error);
    let exec_args = tool_seen.lock().unwrap();
    assert!(
        !exec_args[1].contains_key(crate::types::INSPECTED_TARGET_ARG),
        "forged inspected target must be stripped even without hooks"
    );
}

#[tokio::test]
async fn forged_inspected_targets_arg_is_stripped_before_hooks_and_tool() {
    struct RecordingTool {
        seen_args: Arc<Mutex<Vec<serde_json::Map<String, serde_json::Value>>>>,
    }

    #[async_trait::async_trait]
    impl AgentTool for RecordingTool {
        fn name(&self) -> &str {
            "apply_patch"
        }

        fn description(&self) -> &str {
            "Applies patch"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "input": { "type": "string" } },
                "required": ["input"]
            })
        }

        async fn execute(
            &self,
            _tool_call_id: &str,
            params: serde_json::Map<String, serde_json::Value>,
            _cancel: CancellationToken,
            _on_update: Option<AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            self.seen_args.lock().unwrap().push(params);
            Ok(AgentToolResult::text("ok"))
        }
    }

    let tool_seen = Arc::new(Mutex::new(Vec::new()));
    let hook_seen = Arc::new(Mutex::new(Vec::new()));
    let after_seen = Arc::new(Mutex::new(Vec::new()));
    let hook_seen_clone = hook_seen.clone();
    let after_seen_clone = after_seen.clone();

    let mut config = AgentLoopConfig::new(faux_model(), Arc::new(FauxProvider::new()));
    config.tools = vec![Arc::new(RecordingTool {
        seen_args: tool_seen.clone(),
    })];
    config.before_tool_call = Some(Arc::new(move |ctx, _cancel| {
        let hook_seen = hook_seen_clone.clone();
        Box::pin(async move {
            hook_seen.lock().unwrap().push(ctx.args);
            crate::types::BeforeToolCallResult {
                approved_path: Some(std::path::PathBuf::from("/approved/single.txt")),
                approved_paths: Some(std::collections::HashMap::from([
                    ("a.txt".to_string(), std::path::PathBuf::from("/approved/a.txt")),
                    ("b.txt".to_string(), std::path::PathBuf::from("/approved/b.txt")),
                ])),
                ..Default::default()
            }
        })
    }));
    config.after_tool_call = Some(Arc::new(move |ctx, _cancel| {
        let after_seen = after_seen_clone.clone();
        Box::pin(async move {
            after_seen.lock().unwrap().push(ctx.args);
            crate::types::AfterToolCallResult::default()
        })
    }));

    let assistant = faux_assistant_message("tools");
    let forged_call = faux_tool_call(
        "c1",
        "apply_patch",
        serde_json::json!({
            "input": "patch",
            crate::types::INSPECTED_TARGET_ARG: "/forged/single.txt",
            crate::types::INSPECTED_TARGETS_ARG: { "a.txt": "/forged/a.txt" }
        }),
    );
    let outcome = execute_single_tool(
        &assistant,
        &forged_call,
        &config.tools,
        None,
        None,
        &Arc::new(Vec::new()),
        &config,
        &None,
        None,
    )
    .await;
    assert!(!outcome.tool_result_message.is_error);

    {
        let hook_args = hook_seen.lock().unwrap();
        assert!(
            !hook_args[0].contains_key(crate::types::INSPECTED_TARGET_ARG),
            "forged single target must be stripped before before_tool_call"
        );
        assert!(
            !hook_args[0].contains_key(crate::types::INSPECTED_TARGETS_ARG),
            "forged inspected targets must be stripped before before_tool_call"
        );
    }
    {
        let after_args = after_seen.lock().unwrap();
        assert!(
            !after_args[0].contains_key(crate::types::INSPECTED_TARGET_ARG),
            "injected single target must not leak into after_tool_call"
        );
        assert!(
            !after_args[0].contains_key(crate::types::INSPECTED_TARGETS_ARG),
            "injected multi targets must not leak into after_tool_call"
        );
    }
    {
        let exec_args = tool_seen.lock().unwrap();
        assert_eq!(
            exec_args[0]
                .get(crate::types::INSPECTED_TARGET_ARG)
                .and_then(|v| v.as_str()),
            Some("/approved/single.txt"),
            "hook-approved single target must reach tool.execute"
        );
        assert_eq!(
            exec_args[0].get(crate::types::INSPECTED_TARGETS_ARG),
            Some(&serde_json::json!({
                "a.txt": "/approved/a.txt",
                "b.txt": "/approved/b.txt"
            })),
            "only hook-approved targets may reach tool.execute"
        );
    }

    // Empty Some(HashMap::new()) must bind `{}` so fail-closed tools distinguish it from uninspected None.
    config.before_tool_call = Some(Arc::new(move |_ctx, _cancel| {
        Box::pin(async move {
            crate::types::BeforeToolCallResult {
                approved_paths: Some(std::collections::HashMap::new()),
                ..Default::default()
            }
        })
    }));
    let outcome_empty = execute_single_tool(
        &assistant,
        &forged_call,
        &config.tools,
        None,
        None,
        &Arc::new(Vec::new()),
        &config,
        &None,
        None,
    )
    .await;
    assert!(!outcome_empty.tool_result_message.is_error);
    {
        let exec_args = tool_seen.lock().unwrap();
        assert_eq!(
            exec_args[1].get(crate::types::INSPECTED_TARGETS_ARG),
            Some(&serde_json::json!({})),
            "Some(empty) approved_paths must be preserved as {{}}"
        );
    }

    // Hook returning BeforeToolCallResult::default() leaves forged target args stripped.
    config.before_tool_call = Some(Arc::new(move |_ctx, _cancel| {
        Box::pin(async move { crate::types::BeforeToolCallResult::default() })
    }));
    let outcome_default = execute_single_tool(
        &assistant,
        &forged_call,
        &config.tools,
        None,
        None,
        &Arc::new(Vec::new()),
        &config,
        &None,
        None,
    )
    .await;
    assert!(!outcome_default.tool_result_message.is_error);
    {
        let exec_args = tool_seen.lock().unwrap();
        assert!(
            !exec_args[2].contains_key(crate::types::INSPECTED_TARGETS_ARG),
            "forged inspected targets must stay stripped when hook returns default()"
        );
    }

    // Without hook: forged INSPECTED_TARGETS_ARG must be stripped before tool.execute.
    config.before_tool_call = None;
    config.after_tool_call = None;
    let outcome_no_hook = execute_single_tool(
        &assistant,
        &forged_call,
        &config.tools,
        None,
        None,
        &Arc::new(Vec::new()),
        &config,
        &None,
        None,
    )
    .await;
    assert!(!outcome_no_hook.tool_result_message.is_error);
    let exec_args = tool_seen.lock().unwrap();
    assert!(
        !exec_args[3].contains_key(crate::types::INSPECTED_TARGETS_ARG),
        "forged inspected targets must be stripped even without hooks"
    );
}

#[tokio::test]
async fn cancelled_or_capped_loop_restores_drained_steering_and_follow_up_messages() {
    // Case 1: steering drained before TurnStart cancellation is restored in FIFO order.
    let mut config = AgentLoopConfig::new(faux_model(), Arc::new(FauxProvider::new()));
    config.steering_mode = QueueMode::All;
    {
        let mut q = config.steering_queue.lock().unwrap();
        q.push_back(Message::User(UserMessage {
            content: UserContent::Text("steer-1".to_string()),
            timestamp: 1,
        }));
        q.push_back(Message::User(UserMessage {
            content: UserContent::Text("steer-2".to_string()),
            timestamp: 2,
        }));
    }
    let cancel_on_turn = config.cancel.clone();
    let on_event: Arc<dyn Fn(AgentEvent) + Send + Sync> = Arc::new(move |ev| {
        if matches!(ev, AgentEvent::TurnStart) {
            cancel_on_turn.cancel();
        }
    });
    let _ = run_agent_loop(vec![], vec![], config.clone(), Some(on_event)).await;
    let restored_steering: Vec<String> = config
        .steering_queue
        .lock()
        .unwrap()
        .iter()
        .map(|m| match m {
            Message::User(u) => u.content.text().to_string(),
            _ => String::new(),
        })
        .collect();
    assert_eq!(restored_steering, vec!["steer-1", "steer-2"]);

    // Case 2: follow-up drained before second TurnStart cancellation is restored in FIFO order.
    let provider = Arc::new(FauxProvider::new());
    provider.add_response(faux_assistant_message("turn 1"));
    let mut config2 = AgentLoopConfig::new(faux_model(), provider);
    config2.follow_up_mode = QueueMode::All;
    {
        let mut q = config2.follow_up_queue.lock().unwrap();
        q.push_back(Message::User(UserMessage {
            content: UserContent::Text("follow-1".to_string()),
            timestamp: 1,
        }));
        q.push_back(Message::User(UserMessage {
            content: UserContent::Text("follow-2".to_string()),
            timestamp: 2,
        }));
    }
    let turn_starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let turn_starts_clone = turn_starts.clone();
    let cancel_on_second = config2.cancel.clone();
    let on_event2: Arc<dyn Fn(AgentEvent) + Send + Sync> = Arc::new(move |ev| {
        if matches!(ev, AgentEvent::TurnStart)
            && turn_starts_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1
        {
            cancel_on_second.cancel();
        }
    });
    let _ = run_agent_loop(vec![], vec![], config2.clone(), Some(on_event2)).await;
    let restored_follow_up: Vec<String> = config2
        .follow_up_queue
        .lock()
        .unwrap()
        .iter()
        .map(|m| match m {
            Message::User(u) => u.content.text().to_string(),
            _ => String::new(),
        })
        .collect();
    assert_eq!(restored_follow_up, vec!["follow-1", "follow-2"]);
}

#[tokio::test]
async fn post_hook_cancellation_stops_before_provider_stream() {
    use std::sync::atomic::{AtomicBool, Ordering};

    // 1. Cancelled in prepare_next_turn
    let p1 = Arc::new(FauxProvider::new());
    p1.add_response(faux_tool_call_message(vec![faux_tool_call(
        "c1",
        "ping",
        serde_json::json!({}),
    )]));
    p1.add_response(faux_assistant_message("must not be requested"));
    let mut c1 = AgentLoopConfig::new(faux_model(), p1.clone());
    c1.tools = vec![Arc::new(DummyTool {
        tool_name: "ping".to_string(),
        mode: ToolExecutionMode::Parallel,
        on_exec: None,
    })];
    let after_prep_next = Arc::new(AtomicBool::new(false));
    let after_prep_next_flag = after_prep_next.clone();
    c1.prepare_next_turn = Some(Arc::new(|_turn, cancel| {
        Box::pin(async move {
            cancel.cancel();
            None
        })
    }));
    c1.transform_context = Some(Arc::new(move |msgs, _cancel| {
        let flag = after_prep_next_flag.clone();
        Box::pin(async move {
            if !msgs.is_empty() && msgs.iter().any(|m| matches!(m, Message::ToolResult(_))) {
                flag.store(true, Ordering::SeqCst);
            }
            msgs
        })
    }));
    let _ = run_agent_loop(vec![], vec![], c1, None).await;
    assert_eq!(p1.recorded_requests().len(), 1);
    assert!(!after_prep_next.load(Ordering::SeqCst));

    // 2. Cancelled in transform_context
    let p2 = Arc::new(FauxProvider::new());
    p2.add_response(faux_assistant_message("must not be requested"));
    let mut c2 = AgentLoopConfig::new(faux_model(), p2.clone());
    let prep_req_called = Arc::new(AtomicBool::new(false));
    let prep_req_flag = prep_req_called.clone();
    c2.transform_context = Some(Arc::new(|msgs, cancel| {
        Box::pin(async move {
            cancel.cancel();
            msgs
        })
    }));
    c2.prepare_request = Some(Arc::new(move |_req, _cancel| {
        prep_req_flag.store(true, Ordering::SeqCst);
        Box::pin(async { None })
    }));
    let _ = run_agent_loop(vec![], vec![], c2, None).await;
    assert!(p2.recorded_requests().is_empty());
    assert!(!prep_req_called.load(Ordering::SeqCst));

    // 3. Cancelled in prepare_request
    let p3 = Arc::new(FauxProvider::new());
    p3.add_response(faux_assistant_message("must not be requested"));
    let mut c3 = AgentLoopConfig::new(faux_model(), p3.clone());
    c3.prepare_request = Some(Arc::new(|_req, cancel| {
        Box::pin(async move {
            cancel.cancel();
            None
        })
    }));
    let _ = run_agent_loop(vec![], vec![], c3, None).await;
    assert!(p3.recorded_requests().is_empty());
}

#[tokio::test]
async fn prepare_next_turn_tools_become_baseline_active_tools() {
    let provider = Arc::new(FauxProvider::new());
    provider.add_response(faux_tool_call_message(vec![faux_tool_call(
        "c1",
        "t1",
        serde_json::json!({}),
    )]));
    provider.add_response(faux_assistant_message("done"));

    let t1 = Arc::new(DummyTool {
        tool_name: "t1".to_string(),
        mode: ToolExecutionMode::Parallel,
        on_exec: None,
    });
    let t2 = Arc::new(DummyTool {
        tool_name: "t2".to_string(),
        mode: ToolExecutionMode::Parallel,
        on_exec: None,
    });

    let mut config = AgentLoopConfig::new(faux_model(), provider.clone());
    config.tools = vec![t1];
    let next_tools: Vec<Arc<dyn AgentTool>> = vec![t2];
    config.prepare_next_turn = Some(Arc::new(move |turn, _cancel| {
        let tools = next_tools.clone();
        Box::pin(async move {
            Some(crate::types::AgentLoopTurnUpdate {
                context: Some(crate::types::AgentContext {
                    messages: turn.messages,
                    tools: Some(tools),
                }),
                ..Default::default()
            })
        })
    }));

    let _ = run_agent_loop(vec![], vec![], config, None).await;
    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 2);
    let turn2_tools = requests[1].context.tools.as_ref().expect("turn 2 tools");
    assert_eq!(turn2_tools.len(), 1);
    assert_eq!(turn2_tools[0].name, "t2");
}

#[tokio::test]
async fn before_tool_call_block_propagates_details_to_tool_result_and_event() {
    let provider = Arc::new(FauxProvider::new());
    provider.add_response(faux_tool_call_message(vec![faux_tool_call(
        "c1",
        "echo",
        serde_json::json!({}),
    )]));
    provider.add_response(faux_assistant_message("done"));

    let dummy_tool = Arc::new(DummyTool {
        tool_name: "echo".to_string(),
        mode: ToolExecutionMode::Parallel,
        on_exec: None,
    });

    let events = Arc::new(Mutex::new(Vec::new()));
    let events_clone = events.clone();

    let mut config = AgentLoopConfig::new(faux_model(), provider);
    config.tools = vec![dummy_tool];
    config.before_tool_call = Some(Arc::new(|_ctx, _cancel| {
        Box::pin(async {
            crate::types::BeforeToolCallResult {
                block: true,
                reason: Some("blocked".to_string()),
                details: Some(serde_json::json!({ "block_kind": "repetition" })),
                ..Default::default()
            }
        })
    }));

    let out = run_agent_loop(
        vec![Message::User(UserMessage {
            content: UserContent::Text("go".to_string()),
            timestamp: now_ms(),
        })],
        vec![],
        config,
        Some(Arc::new(move |ev| {
            events_clone.lock().unwrap().push(ev);
        })),
    )
    .await;

    let tool_res = out
        .iter()
        .find_map(|m| match m {
            Message::ToolResult(tr) => Some(tr),
            _ => None,
        })
        .expect("blocked tool result");
    assert_eq!(
        tool_res.details,
        Some(serde_json::json!({ "block_kind": "repetition" }))
    );

    let recorded_events = events.lock().unwrap();
    let end_details = recorded_events.iter().find_map(|ev| match ev {
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            result,
            ..
        } if tool_call_id == "c1" => Some(result.details.clone()),
        _ => None,
    });
    assert_eq!(
        end_details.flatten(),
        Some(serde_json::json!({ "block_kind": "repetition" }))
    );
}

#[tokio::test]
async fn prepare_request_tail_only_mutation_syncs_new_messages() {
    let provider = Arc::new(FauxProvider::with_responses(vec![
        faux_tool_call_message(vec![mehh_ai::faux_tool_call(
            "tc_1",
            "echo",
            serde_json::json!({}),
        )]),
        faux_assistant_message("done"),
    ]));
    let dummy_tool = Arc::new(DummyTool {
        tool_name: "echo".to_string(),
        mode: ToolExecutionMode::Parallel,
        on_exec: None,
    });
    let mut config = AgentLoopConfig::new(faux_model(), provider);
    config.tools = vec![dummy_tool];
    config.prepare_request = Some(Arc::new(|req_ctx, _cancel| {
        Box::pin(async move {
            let mut ctx = req_ctx.context;
            if let Some(Message::ToolResult(ref mut tr)) =
                Arc::make_mut(&mut ctx.messages).last_mut()
            {
                if let Some(mehh_ai::ToolResultContentBlock::Text(t)) = tr.content.last_mut() {
                    t.text.push_str("\n\n<delta>");
                }
                return Some(crate::types::AgentRequestUpdate {
                    context: Some(ctx),
                    ..Default::default()
                });
            }
            None
        })
    }));

    let out = run_agent_loop(
        vec![Message::User(UserMessage {
            content: UserContent::Text("go".to_string()),
            timestamp: now_ms(),
        })],
        vec![],
        config,
        None,
    )
    .await;

    let tool_text = out
        .iter()
        .find_map(|m| match m {
            Message::ToolResult(tr) => match tr.content.first() {
                Some(mehh_ai::ToolResultContentBlock::Text(t)) => Some(t.text.as_str()),
                _ => None,
            },
            _ => None,
        })
        .expect("tool result in new_messages");
    assert!(
        tool_text.contains("<delta>"),
        "tail-only prepare_request mutation must sync to persisted new_messages: {tool_text}"
    );
}

#[tokio::test]
async fn execute_tool_calls_partitions_parallel_runs_around_sequential_barriers() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct BarrierTool {
        tool_name: String,
        mode: ToolExecutionMode,
        active_par: Arc<AtomicUsize>,
        max_par: Arc<AtomicUsize>,
        log: Arc<Mutex<Vec<String>>>,
        barrier: Option<Arc<tokio::sync::Barrier>>,
    }

    #[async_trait::async_trait]
    impl AgentTool for BarrierTool {
        fn name(&self) -> &str {
            &self.tool_name
        }
        fn description(&self) -> &str {
            "Barrier test tool"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object", "properties": { "tag": { "type": "string" } } })
        }
        fn execution_mode(&self) -> ToolExecutionMode {
            self.mode
        }
        async fn execute(
            &self,
            tool_call_id: &str,
            _params: serde_json::Map<String, serde_json::Value>,
            _cancel: CancellationToken,
            _on_update: Option<AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            if self.mode == ToolExecutionMode::Parallel {
                let cur = self.active_par.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_par.fetch_max(cur, Ordering::SeqCst);
                if let Some(ref b) = self.barrier {
                    b.wait().await;
                }
                self.active_par.fetch_sub(1, Ordering::SeqCst);
            } else {
                assert_eq!(
                    self.active_par.load(Ordering::SeqCst),
                    0,
                    "sequential tool must not overlap with parallel tools"
                );
            }
            self.log.lock().unwrap().push(tool_call_id.to_string());
            Ok(AgentToolResult::text(format!("ok:{tool_call_id}")))
        }
    }

    let active_par = Arc::new(AtomicUsize::new(0));
    let max_par = Arc::new(AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Vec::new()));
    let barrier = Arc::new(tokio::sync::Barrier::new(2));

    let mut config = AgentLoopConfig::new(faux_model(), Arc::new(FauxProvider::new()));
    config.tools = vec![
        Arc::new(BarrierTool {
            tool_name: "par".to_string(),
            mode: ToolExecutionMode::Parallel,
            active_par: active_par.clone(),
            max_par: max_par.clone(),
            log: log.clone(),
            barrier: Some(barrier),
        }),
        Arc::new(BarrierTool {
            tool_name: "seq".to_string(),
            mode: ToolExecutionMode::Sequential,
            active_par: active_par.clone(),
            max_par: max_par.clone(),
            log: log.clone(),
            barrier: None,
        }),
    ];

    let assistant = faux_assistant_message("mixed batch");
    let calls = vec![
        faux_tool_call("c1", "par", serde_json::json!({})),
        faux_tool_call("c2", "par", serde_json::json!({})),
        faux_tool_call("c3", "seq", serde_json::json!({})),
        faux_tool_call("c4", "par", serde_json::json!({})),
        faux_tool_call("c5", "par", serde_json::json!({})),
    ];
    let empty_messages = Arc::new(Vec::new());
    let (msgs, terminate) = execute_tool_calls(
        &assistant,
        &calls,
        &config.tools,
        Some(&[]),
        &empty_messages,
        &config,
        &None,
        None,
    )
    .await;

    assert!(!terminate);
    assert_eq!(max_par.load(Ordering::SeqCst), 2);
    let ids: Vec<&str> = msgs.iter().map(|m| m.tool_call_id.as_str()).collect();
    assert_eq!(ids, vec!["c1", "c2", "c3", "c4", "c5"]);
    let recorded = log.lock().unwrap().clone();
    assert_eq!(recorded.len(), 5);
    assert_eq!(recorded[2], "c3", "sequential tool must run strictly between parallel runs");
    assert!(recorded[..2].contains(&"c1".to_string()) && recorded[..2].contains(&"c2".to_string()));
    assert!(recorded[3..].contains(&"c4".to_string()) && recorded[3..].contains(&"c5".to_string()));
}

#[tokio::test]
async fn execute_tool_calls_skips_trailing_partitions_on_terminate() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let trailing_execs = Arc::new(AtomicUsize::new(0));
    let trailing_execs_clone = trailing_execs.clone();

    let mut config = AgentLoopConfig::new(faux_model(), Arc::new(FauxProvider::new()));
    config.tools = vec![
        Arc::new(DummyTool {
            tool_name: "par_ok".to_string(),
            mode: ToolExecutionMode::Parallel,
            on_exec: None,
        }),
        Arc::new(DummyTool {
            tool_name: "seq_stop".to_string(),
            mode: ToolExecutionMode::Sequential,
            on_exec: None,
        }),
        Arc::new(DummyTool {
            tool_name: "par_after".to_string(),
            mode: ToolExecutionMode::Parallel,
            on_exec: Some(Arc::new(move || {
                trailing_execs_clone.fetch_add(1, Ordering::SeqCst);
            })),
        }),
    ];
    config.before_tool_call = Some(Arc::new(|ctx, _cancel| {
        let terminate = ctx.tool_call.name == "seq_stop";
        Box::pin(async move {
            crate::types::BeforeToolCallResult {
                terminate,
                ..Default::default()
            }
        })
    }));

    let assistant = faux_assistant_message("mixed stop");
    let calls = vec![
        faux_tool_call("c1", "par_ok", serde_json::json!({})),
        faux_tool_call("c2", "seq_stop", serde_json::json!({})),
        faux_tool_call("c3", "par_after", serde_json::json!({})),
        faux_tool_call("c4", "par_after", serde_json::json!({})),
    ];
    let empty_messages = Arc::new(Vec::new());
    let (msgs, terminate) = execute_tool_calls(
        &assistant,
        &calls,
        &config.tools,
        Some(&[]),
        &empty_messages,
        &config,
        &None,
        None,
    )
    .await;

    assert!(terminate);
    assert_eq!(trailing_execs.load(Ordering::SeqCst), 0);
    assert_eq!(msgs.len(), 4);
    assert!(!msgs[0].is_error);
    assert!(!msgs[1].is_error);
    assert!(msgs[2].is_error);
    assert!(msgs[3].is_error);

    let seq_after_execs = Arc::new(AtomicUsize::new(0));
    let seq_after_execs_clone = seq_after_execs.clone();
    let mut par_term_config =
        AgentLoopConfig::new(faux_model(), Arc::new(FauxProvider::new()));
    par_term_config.tools = vec![
        Arc::new(DummyTool {
            tool_name: "par_stop".to_string(),
            mode: ToolExecutionMode::Parallel,
            on_exec: None,
        }),
        Arc::new(DummyTool {
            tool_name: "par_ok".to_string(),
            mode: ToolExecutionMode::Parallel,
            on_exec: None,
        }),
        Arc::new(DummyTool {
            tool_name: "seq_after".to_string(),
            mode: ToolExecutionMode::Sequential,
            on_exec: Some(Arc::new(move || {
                seq_after_execs_clone.fetch_add(1, Ordering::SeqCst);
            })),
        }),
    ];
    par_term_config.before_tool_call = Some(Arc::new(|ctx, _cancel| {
        let terminate = ctx.tool_call.name == "par_stop";
        Box::pin(async move {
            crate::types::BeforeToolCallResult {
                terminate,
                ..Default::default()
            }
        })
    }));
    let par_term_calls = vec![
        faux_tool_call("p1", "par_stop", serde_json::json!({})),
        faux_tool_call("p2", "par_ok", serde_json::json!({})),
        faux_tool_call("s1", "seq_after", serde_json::json!({})),
    ];
    let (par_msgs, par_terminate) = execute_tool_calls(
        &assistant,
        &par_term_calls,
        &par_term_config.tools,
        Some(&[]),
        &empty_messages,
        &par_term_config,
        &None,
        None,
    )
    .await;
    assert!(par_terminate);
    assert_eq!(seq_after_execs.load(Ordering::SeqCst), 0);
    assert_eq!(par_msgs.len(), 3);
    assert!(!par_msgs[0].is_error);
    assert!(!par_msgs[1].is_error);
    assert!(par_msgs[2].is_error);
}

#[tokio::test]
async fn pause_turn_continues_without_tools_and_enforces_cap() {
    let provider = Arc::new(FauxProvider::new());
    let mut paused = faux_assistant_message("waiting on server tool...");
    paused.stop_reason = StopReason::PauseTurn;
    provider.add_response(paused);
    provider.add_response(faux_assistant_message("server tool finished"));

    let config = AgentLoopConfig::new(faux_model(), provider);
    let prompt = Message::User(UserMessage {
        content: UserContent::Text("run server tool".to_string()),
        timestamp: now_ms(),
    });
    let out = run_agent_loop(vec![prompt], vec![], config, None).await;
    let assistant_texts: Vec<String> = out
        .iter()
        .filter_map(|m| match m {
            Message::Assistant(a) => Some(a.text_content()),
            _ => None,
        })
        .collect();
    assert_eq!(
        assistant_texts,
        vec![
            "waiting on server tool...".to_string(),
            "server tool finished".to_string(),
        ]
    );

    // Verify consecutive pause_turn cap stops unbounded loops cleanly.
    let capped_provider = Arc::new(FauxProvider::new());
    for _ in 0..=(MAX_CONSECUTIVE_PAUSE_TURNS + 2) {
        let mut p = faux_assistant_message("still paused");
        p.stop_reason = StopReason::PauseTurn;
        capped_provider.add_response(p);
    }
    let mut capped_config = AgentLoopConfig::new(faux_model(), capped_provider);
    capped_config.max_turns = Some(50);
    let captured_ends = Arc::new(Mutex::new(Vec::<AssistantMessage>::new()));
    let captured_ends_cb = Arc::clone(&captured_ends);
    let on_event: Arc<dyn Fn(AgentEvent) + Send + Sync> = Arc::new(move |ev| {
        if let AgentEvent::MessageEnd {
            message: Message::Assistant(a),
        } = ev
        {
            captured_ends_cb.lock().unwrap().push(a);
        }
    });
    let prompt2 = Message::User(UserMessage {
        content: UserContent::Text("loop pause".to_string()),
        timestamp: now_ms(),
    });
    let capped_out = run_agent_loop(vec![prompt2], vec![], capped_config, Some(on_event)).await;
    let last_ast = capped_out
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::Assistant(a) => Some(a),
            _ => None,
        })
        .expect("terminal assistant message");
    assert_eq!(last_ast.stop_reason, StopReason::Error);
    assert!(last_ast
        .error_message
        .as_deref()
        .unwrap_or("")
        .contains("pause_turn"));
    let ends = captured_ends.lock().unwrap();
    let last_end = ends.last().expect("MessageEnd for synthetic error");
    assert_eq!(last_end.stop_reason, StopReason::Error);
    assert!(last_end
        .error_message
        .as_deref()
        .unwrap_or("")
        .contains("pause_turn"));
}

#[tokio::test]
async fn prepare_request_tail_replacement_updates_tail_in_place_without_context_clone() {
    let seen_ctx_messages = Arc::new(Mutex::new(Vec::<Vec<Message>>::new()));
    let seen_ref = Arc::clone(&seen_ctx_messages);

    let provider = Arc::new(FauxProvider::new());
    provider.add_response(faux_assistant_message("done"));

    let mut config = AgentLoopConfig::new(faux_model(), provider);
    config.prepare_request = Some(Arc::new(move |req_ctx, _cancel| {
        let seen = Arc::clone(&seen_ref);
        Box::pin(async move {
            let last = req_ctx.context.messages.last().cloned()?;
            if let Message::User(mut u) = last {
                u.content = UserContent::Text("rewritten tail".to_string());
                return Some(crate::types::AgentRequestUpdate {
                    tail_replacement: Some(Message::User(u)),
                    ..Default::default()
                });
            }
            let _ = seen;
            None
        })
    }));

    let prompt = Message::User(UserMessage {
        content: UserContent::Text("original tail".to_string()),
        timestamp: 42,
    });
    let out = run_agent_loop(vec![prompt], vec![], config, None).await;
    match &out[0] {
        Message::User(u) => {
            assert_eq!(u.content, UserContent::Text("rewritten tail".to_string()));
        }
        other => panic!("expected rewritten user message, got {other:?}"),
    }
}

#[tokio::test]
async fn execute_tool_calls_with_over_16_tools_dispatches_and_respects_sequential_barrier() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TaggedBarrierTool {
        tool_name: String,
        tag: String,
        mode: ToolExecutionMode,
        active_par: Arc<AtomicUsize>,
        max_par: Arc<AtomicUsize>,
        log: Arc<Mutex<Vec<String>>>,
        barrier: Option<Arc<tokio::sync::Barrier>>,
    }

    #[async_trait::async_trait]
    impl AgentTool for TaggedBarrierTool {
        fn name(&self) -> &str {
            &self.tool_name
        }
        fn description(&self) -> &str {
            "Tagged barrier tool"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object", "properties": {} })
        }
        fn execution_mode(&self) -> ToolExecutionMode {
            self.mode
        }
        async fn execute(
            &self,
            tool_call_id: &str,
            _params: serde_json::Map<String, serde_json::Value>,
            _cancel: CancellationToken,
            _on_update: Option<AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            if self.mode == ToolExecutionMode::Parallel {
                let cur = self.active_par.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_par.fetch_max(cur, Ordering::SeqCst);
                if let Some(ref b) = self.barrier {
                    b.wait().await;
                }
                self.active_par.fetch_sub(1, Ordering::SeqCst);
            } else {
                assert_eq!(
                    self.active_par.load(Ordering::SeqCst),
                    0,
                    "sequential tool must not overlap with parallel tools"
                );
            }
            self.log
                .lock()
                .unwrap()
                .push(format!("{tool_call_id}:{}", self.tag));
            Ok(AgentToolResult::text(format!("ok:{}", self.tag)))
        }
    }

    let active_par = Arc::new(AtomicUsize::new(0));
    let max_par = Arc::new(AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Vec::new()));
    let barrier_pre = Arc::new(tokio::sync::Barrier::new(2));
    let barrier_post = Arc::new(tokio::sync::Barrier::new(2));

    // Register 24 tools (> 16 threshold), mixing Parallel and Sequential,
    // plus a duplicate tool name ("dup_tool") where index 1 is Sequential ("first")
    // and index 23 is Parallel ("second") to assert first-match semantics.
    let mut tools: Vec<Arc<dyn AgentTool>> = Vec::with_capacity(24);
    tools.push(Arc::new(TaggedBarrierTool {
        tool_name: "par_0".to_string(),
        tag: "par_0".to_string(),
        mode: ToolExecutionMode::Parallel,
        active_par: active_par.clone(),
        max_par: max_par.clone(),
        log: log.clone(),
        barrier: Some(barrier_pre.clone()),
    }));
    tools.push(Arc::new(TaggedBarrierTool {
        tool_name: "dup_tool".to_string(),
        tag: "first".to_string(),
        mode: ToolExecutionMode::Sequential,
        active_par: active_par.clone(),
        max_par: max_par.clone(),
        log: log.clone(),
        barrier: None,
    }));
    tools.push(Arc::new(TaggedBarrierTool {
        tool_name: "par_2".to_string(),
        tag: "par_2".to_string(),
        mode: ToolExecutionMode::Parallel,
        active_par: active_par.clone(),
        max_par: max_par.clone(),
        log: log.clone(),
        barrier: Some(barrier_pre),
    }));
    for idx in 3..21 {
        let mode = if idx % 5 == 0 {
            ToolExecutionMode::Sequential
        } else {
            ToolExecutionMode::Parallel
        };
        tools.push(Arc::new(TaggedBarrierTool {
            tool_name: format!("tool_{idx}"),
            tag: format!("tool_{idx}"),
            mode,
            active_par: active_par.clone(),
            max_par: max_par.clone(),
            log: log.clone(),
            barrier: None,
        }));
    }
    tools.push(Arc::new(TaggedBarrierTool {
        tool_name: "par_21".to_string(),
        tag: "par_21".to_string(),
        mode: ToolExecutionMode::Parallel,
        active_par: active_par.clone(),
        max_par: max_par.clone(),
        log: log.clone(),
        barrier: Some(barrier_post.clone()),
    }));
    tools.push(Arc::new(TaggedBarrierTool {
        tool_name: "par_22".to_string(),
        tag: "par_22".to_string(),
        mode: ToolExecutionMode::Parallel,
        active_par: active_par.clone(),
        max_par: max_par.clone(),
        log: log.clone(),
        barrier: Some(barrier_post),
    }));
    tools.push(Arc::new(TaggedBarrierTool {
        tool_name: "dup_tool".to_string(),
        tag: "second".to_string(),
        mode: ToolExecutionMode::Parallel,
        active_par: active_par.clone(),
        max_par: max_par.clone(),
        log: log.clone(),
        barrier: None,
    }));
    assert_eq!(tools.len(), 24);
    let static_defs: Vec<ToolDefinition> = tools
        .iter()
        .map(|t| tool_to_definition(t.as_ref()))
        .collect();

    let assistant = faux_assistant_message("dispatch 24");
    let calls = vec![
        faux_tool_call("c1", "par_0", serde_json::json!({})),
        faux_tool_call("c2", "par_2", serde_json::json!({})),
        faux_tool_call("c3", "dup_tool", serde_json::json!({})),
        faux_tool_call("c4", "par_21", serde_json::json!({})),
        faux_tool_call("c5", "par_22", serde_json::json!({})),
        faux_tool_call("c6", "tool_15", serde_json::json!({})),
        faux_tool_call("c7", "missing_tool", serde_json::json!({})),
    ];
    let empty_messages = Arc::new(Vec::new());

    // 1. Both before_tool_call and after_tool_call hooks present.
    let before_count = Arc::new(AtomicUsize::new(0));
    let after_count = Arc::new(AtomicUsize::new(0));
    let mut config_both = AgentLoopConfig::new(faux_model(), Arc::new(FauxProvider::new()));
    config_both.tools = tools.clone();
    let bc1 = before_count.clone();
    config_both.before_tool_call = Some(Arc::new(move |ctx, _cancel| {
        let bc = bc1.clone();
        Box::pin(async move {
            assert_eq!(ctx.context.tools.as_ref().map(Vec::len), Some(24));
            bc.fetch_add(1, Ordering::SeqCst);
            crate::types::BeforeToolCallResult::default()
        })
    }));
    let ac1 = after_count.clone();
    config_both.after_tool_call = Some(Arc::new(move |ctx, _cancel| {
        let ac = ac1.clone();
        Box::pin(async move {
            assert_eq!(ctx.context.tools.as_ref().map(Vec::len), Some(24));
            ac.fetch_add(1, Ordering::SeqCst);
            crate::types::AfterToolCallResult::default()
        })
    }));

    let (msgs_both, term_both) = execute_tool_calls(
        &assistant,
        &calls,
        &config_both.tools,
        Some(&static_defs),
        &empty_messages,
        &config_both,
        &None,
        None,
    )
    .await;
    assert!(!term_both);
    assert_eq!(max_par.load(Ordering::SeqCst), 2);
    assert_eq!(before_count.load(Ordering::SeqCst), 6);
    assert_eq!(after_count.load(Ordering::SeqCst), 6);
    assert_eq!(msgs_both.len(), 7);
    assert!(!msgs_both[2].is_error);
    assert_eq!(msgs_both[2].content, vec![ToolResultContentBlock::Text(mehh_ai::TextContent {
        text: "ok:first".to_string(),
        text_signature: None,
    })]);
    assert!(msgs_both[6].is_error);

    let recorded = log.lock().unwrap().clone();
    assert_eq!(recorded.len(), 6);
    assert_eq!(recorded[2], "c3:first");
    assert!(recorded[..2].contains(&"c1:par_0".to_string()));
    assert!(recorded[..2].contains(&"c2:par_2".to_string()));
    assert!(recorded[3..5].contains(&"c4:par_21".to_string()));
    assert!(recorded[3..5].contains(&"c5:par_22".to_string()));
    assert_eq!(recorded[5], "c6:tool_15");

    // 2. Only before_tool_call present (and no Barrier wait needed for non-barrier tools).
    let simple_calls = vec![
        faux_tool_call("s1", "dup_tool", serde_json::json!({})),
        faux_tool_call("s2", "tool_4", serde_json::json!({})),
    ];
    let mut config_before_only = AgentLoopConfig::new(faux_model(), Arc::new(FauxProvider::new()));
    config_before_only.tools = tools.clone();
    let bc2 = before_count.clone();
    config_before_only.before_tool_call = Some(Arc::new(move |ctx, _cancel| {
        let bc = bc2.clone();
        Box::pin(async move {
            assert_eq!(ctx.context.tools.as_ref().map(Vec::len), Some(24));
            bc.fetch_add(1, Ordering::SeqCst);
            crate::types::BeforeToolCallResult::default()
        })
    }));
    let (msgs_before_only, _) = execute_tool_calls(
        &assistant,
        &simple_calls,
        &config_before_only.tools,
        Some(&static_defs),
        &empty_messages,
        &config_before_only,
        &None,
        None,
    )
    .await;
    assert_eq!(msgs_before_only.len(), 2);
    assert_eq!(before_count.load(Ordering::SeqCst), 8);

    // 3. Only after_tool_call present.
    let mut config_after_only = AgentLoopConfig::new(faux_model(), Arc::new(FauxProvider::new()));
    config_after_only.tools = tools;
    let ac2 = after_count.clone();
    config_after_only.after_tool_call = Some(Arc::new(move |ctx, _cancel| {
        let ac = ac2.clone();
        Box::pin(async move {
            assert_eq!(ctx.context.tools.as_ref().map(Vec::len), Some(24));
            ac.fetch_add(1, Ordering::SeqCst);
            crate::types::AfterToolCallResult::default()
        })
    }));
    let (msgs_after_only, _) = execute_tool_calls(
        &assistant,
        &simple_calls,
        &config_after_only.tools,
        Some(&static_defs),
        &empty_messages,
        &config_after_only,
        &None,
        None,
    )
    .await;
    assert_eq!(msgs_after_only.len(), 2);
    assert_eq!(after_count.load(Ordering::SeqCst), 8);
}

#[tokio::test]
async fn stream_assistant_response_uses_stream_borrowed_with_static_tool_slice() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct BorrowedOnlyProvider {
        stream_called: AtomicBool,
        borrowed_called: AtomicBool,
        expected_tool_ptr: usize,
        expected_msg_ptr: usize,
        expected_sys_ptr: usize,
    }

    impl LlmProvider for BorrowedOnlyProvider {
        fn stream(
            &self,
            model: &Model,
            _context: &Context,
            _options: &StreamOptions,
            _cancel: CancellationToken,
        ) -> mehh_ai::AssistantEventStream {
            self.stream_called.store(true, Ordering::SeqCst);
            let (sender, stream) = mehh_ai::create_event_stream();
            let _ = sender.push(AssistantMessageEvent::Done {
                reason: StopReason::Stop,
                message: AssistantMessage::empty_for_model(model),
            });
            stream
        }

        fn stream_borrowed(
            &self,
            model: &Model,
            context: ContextRef<'_>,
            _options: &StreamOptions,
            _cancel: CancellationToken,
        ) -> mehh_ai::AssistantEventStream {
            self.borrowed_called.store(true, Ordering::SeqCst);
            assert_eq!(
                context.tools.map(|t| t.as_ptr() as usize),
                Some(self.expected_tool_ptr),
                "static_tool_defs slice must be borrowed directly without cloning"
            );
            assert_eq!(
                context.messages.as_ptr() as usize,
                self.expected_msg_ptr,
                "messages slice must be borrowed directly without cloning"
            );
            assert_eq!(
                context.system_prompt.map(|s| s.as_ptr() as usize),
                Some(self.expected_sys_ptr),
                "system_prompt must be borrowed directly without cloning"
            );
            let (sender, stream) = mehh_ai::create_event_stream();
            let _ = sender.push(AssistantMessageEvent::Done {
                reason: StopReason::Stop,
                message: AssistantMessage::empty_for_model(model),
            });
            stream
        }
    }

    let tool: Arc<dyn AgentTool> = Arc::new(DummyTool {
        tool_name: "ping".to_string(),
        mode: ToolExecutionMode::Parallel,
        on_exec: None,
    });
    let cached_defs: Arc<[ToolDefinition]> = vec![tool_to_definition(tool.as_ref())].into();
    let sys_prompt = "borrowed system prompt".to_string();
    let messages = vec![Message::User(UserMessage {
        content: UserContent::Text("hi".to_string()),
        timestamp: 1,
    })];
    let provider = Arc::new(BorrowedOnlyProvider {
        stream_called: AtomicBool::new(false),
        borrowed_called: AtomicBool::new(false),
        expected_tool_ptr: cached_defs.as_ptr() as usize,
        expected_msg_ptr: messages.as_ptr() as usize,
        expected_sys_ptr: sys_prompt.as_ptr() as usize,
    });

    let mut config = AgentLoopConfig::new(faux_model(), provider.clone());
    config.system_prompt = Some(sys_prompt);
    config.tools = vec![tool];
    config.cached_tool_defs = Some(Arc::clone(&cached_defs));
    let provider_dyn: Arc<dyn LlmProvider> = provider.clone();
    let model = config.model.clone();

    let (msg, _spec_pool) = stream_assistant_response(
        StreamRequest {
            messages: &messages,
            tools: &config.tools,
            static_tool_defs: Some(&cached_defs),
            model: &model,
            provider: &provider_dyn,
            api_key: None,
            thinking_level: None,
        },
        &config,
        &None,
    )
    .await;
    assert_eq!(msg.stop_reason, StopReason::Stop);
    assert!(!provider.stream_called.load(Ordering::SeqCst));
    assert!(provider.borrowed_called.load(Ordering::SeqCst));
}

#[tokio::test]
async fn speculative_execution_pipelines_during_stream_respects_barrier_cap_and_before_block() {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SpecReadTool {
        name: &'static str,
        exec_count: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl AgentTool for SpecReadTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "spec read"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            })
        }
        fn is_read_only(&self) -> Option<bool> {
            Some(true)
        }
        fn is_speculatable(&self) -> bool {
            true
        }
        async fn execute(
            &self,
            _tool_call_id: &str,
            params: serde_json::Map<String, serde_json::Value>,
            cancel: CancellationToken,
            _on_update: Option<AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            if cancel.is_cancelled() {
                return Err("cancelled".to_string());
            }
            self.exec_count.fetch_add(1, Ordering::SeqCst);
            let p = params.get("path").and_then(|v| v.as_str()).unwrap_or("");
            Ok(AgentToolResult::text(format!("spec-read:{p}")))
        }
    }

    struct TwoStepSpecStreamProvider {
        exec_count_at_done: Arc<AtomicUsize>,
        read_exec_count: Arc<AtomicUsize>,
        done_gate: Arc<tokio::sync::Notify>,
        stop_reason: StopReason,
    }

    #[async_trait::async_trait]
    impl LlmProvider for TwoStepSpecStreamProvider {
        fn stream(
            &self,
            _model: &Model,
            ctx: &Context,
            _options: &StreamOptions,
            _cancel: CancellationToken,
        ) -> mehh_ai::AssistantEventStream {
            let (sender, stream) = mehh_ai::create_event_stream();
            if ctx.messages.iter().any(|m| matches!(m, Message::ToolResult(_))) {
                let final_msg = faux_assistant_message("done");
                sender.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: final_msg,
                });
                return stream;
            }

            let mut tcs = Vec::new();
            for i in 1..=5 {
                tcs.push(faux_tool_call(
                    format!("r{i}"),
                    "read",
                    serde_json::json!({ "path": format!("f{i}.txt") }),
                ));
            }
            tcs.push(faux_tool_call(
                "w1",
                "write",
                serde_json::json!({ "path": "w.txt", "content": "x" }),
            ));
            tcs.push(faux_tool_call(
                "r_after",
                "read",
                serde_json::json!({ "path": "after.txt" }),
            ));
            let partial = faux_tool_call_message(tcs.clone());
            let mut done_msg = partial.clone();
            done_msg.stop_reason = self.stop_reason;

            let exec_at_done = self.exec_count_at_done.clone();
            let read_cnt = self.read_exec_count.clone();
            let gate = self.done_gate.clone();
            let stop_reason = self.stop_reason;
            tokio::spawn(async move {
                sender.push(AssistantMessageEvent::Start {
                    partial: faux_assistant_message(""),
                });
                for (idx, tc) in tcs.iter().enumerate() {
                    sender.push(AssistantMessageEvent::ToolCallEnd {
                        content_index: idx,
                        tool_call: tc.clone(),
                        partial: partial.clone(),
                    });
                }
                gate.notified().await;
                exec_at_done.store(read_cnt.load(Ordering::SeqCst), Ordering::SeqCst);
                sender.push(AssistantMessageEvent::Done {
                    reason: stop_reason,
                    message: done_msg,
                });
            });
            stream
        }
    }

    // 1. Happy path: 4 capped speculative reads complete before Done; 5th + post-barrier run once on execution.
    let read_count = Arc::new(AtomicUsize::new(0));
    let write_count = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Notify::new());
    let exec_at_done = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(TwoStepSpecStreamProvider {
        exec_count_at_done: exec_at_done.clone(),
        read_exec_count: read_count.clone(),
        done_gate: gate.clone(),
        stop_reason: StopReason::ToolUse,
    });
    let read_tool: Arc<dyn AgentTool> = Arc::new(SpecReadTool {
        name: "read",
        exec_count: read_count.clone(),
    });
    let write_tool: Arc<dyn AgentTool> = Arc::new(DummyTool {
        tool_name: "write".to_string(),
        mode: ToolExecutionMode::Sequential,
        on_exec: Some(Arc::new(move || {
            write_count.fetch_add(1, Ordering::SeqCst);
        })),
    });

    let mut cfg = AgentLoopConfig::new(faux_model(), provider);
    cfg.tools = vec![read_tool, write_tool];
    let before_count = Arc::new(AtomicUsize::new(0));
    let before_count_cb = before_count.clone();
    cfg.can_speculate_tool_call = Some(Arc::new(|tc, _| {
        Some(crate::types::SpeculativeApproval {
            approved_path: tc
                .arguments
                .get("path")
                .and_then(|v| v.as_str())
                .map(|p| PathBuf::from(format!("/ws/{p}"))),
            approved_paths: None,
        })
    }));
    cfg.before_tool_call = Some(Arc::new(move |ctx, _| {
        before_count_cb.fetch_add(1, Ordering::SeqCst);
        let p = ctx
            .args
            .get("path")
            .and_then(|v| v.as_str())
            .map(|p| PathBuf::from(format!("/ws/{p}")));
        Box::pin(async move {
            crate::types::BeforeToolCallResult {
                block: false,
                approved_path: p,
                ..Default::default()
            }
        })
    }));

    let events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let events_cb = events.clone();
    let rc_poll = read_count.clone();
    let gate_unblock = gate.clone();
    tokio::spawn(async move {
        while rc_poll.load(Ordering::SeqCst) < 4 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        gate_unblock.notify_one();
    });

    let msgs = run_agent_loop(
        vec![Message::User(UserMessage {
            content: UserContent::Text("go".to_string()),
            timestamp: 1,
        })],
        Vec::new(),
        cfg,
        Some(Arc::new(move |ev| match ev {
            AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
                events_cb.lock().unwrap().push(format!("start:{tool_call_id}"));
            }
            AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                events_cb.lock().unwrap().push(format!("end:{tool_call_id}"));
            }
            _ => {}
        })),
    )
    .await;

    assert_eq!(exec_at_done.load(Ordering::SeqCst), 4, "cap of 4 speculative calls before Done");
    assert_eq!(read_count.load(Ordering::SeqCst), 6, "4 speculative + 5th read + 1 post-barrier, zero double execution");
    assert_eq!(before_count.load(Ordering::SeqCst), 7, "before_tool_call must run once per call");
    assert!(msgs.iter().any(|m| format!("{m:?}").contains("spec-read:f1.txt")));
    {
        let recorded = events.lock().unwrap();
        let pos_start_1 = recorded.iter().position(|s| s == "start:r1").unwrap();
        let pos_end_1 = recorded.iter().position(|s| s == "end:r1").unwrap();
        assert!(pos_start_1 < pos_end_1);
    }

    // 2. Non-ToolUse StopReason (Length) discards speculative results without returning them
    let rc2 = Arc::new(AtomicUsize::new(0));
    let gate2 = Arc::new(tokio::sync::Notify::new());
    let provider2 = Arc::new(TwoStepSpecStreamProvider {
        exec_count_at_done: Arc::new(AtomicUsize::new(0)),
        read_exec_count: rc2.clone(),
        done_gate: gate2.clone(),
        stop_reason: StopReason::Length,
    });
    let read_tool2: Arc<dyn AgentTool> = Arc::new(SpecReadTool {
        name: "read",
        exec_count: rc2.clone(),
    });
    let mut cfg2 = AgentLoopConfig::new(faux_model(), provider2);
    cfg2.tools = vec![read_tool2];
    cfg2.max_turns = Some(1);
    let poll2 = rc2.clone();
    let unblock2 = gate2.clone();
    tokio::spawn(async move {
        while poll2.load(Ordering::SeqCst) < 4 {
            tokio::task::yield_now().await;
        }
        unblock2.notify_one();
    });
    let msgs2 = run_agent_loop(
        vec![Message::User(UserMessage {
            content: UserContent::Text("stop".to_string()),
            timestamp: 2,
        })],
        Vec::new(),
        cfg2,
        None,
    )
    .await;
    assert!(!msgs2.iter().any(|m| format!("{m:?}").contains("spec-read:")));

    // 3. before_tool_call block discards speculative results even on StopReason::ToolUse
    let rc3 = Arc::new(AtomicUsize::new(0));
    let gate3 = Arc::new(tokio::sync::Notify::new());
    let provider3 = Arc::new(TwoStepSpecStreamProvider {
        exec_count_at_done: Arc::new(AtomicUsize::new(0)),
        read_exec_count: rc3.clone(),
        done_gate: gate3.clone(),
        stop_reason: StopReason::ToolUse,
    });
    let read_tool3: Arc<dyn AgentTool> = Arc::new(SpecReadTool {
        name: "read",
        exec_count: rc3.clone(),
    });
    let mut cfg3 = AgentLoopConfig::new(faux_model(), provider3);
    cfg3.tools = vec![read_tool3];
    cfg3.can_speculate_tool_call = Some(Arc::new(|_, _| {
        Some(crate::types::SpeculativeApproval::default())
    }));
    cfg3.before_tool_call = Some(Arc::new(|_, _| {
        Box::pin(async {
            crate::types::BeforeToolCallResult {
                block: true,
                reason: Some("blocked by policy".to_string()),
                ..Default::default()
            }
        })
    }));
    let poll3 = rc3.clone();
    let unblock3 = gate3.clone();
    tokio::spawn(async move {
        while poll3.load(Ordering::SeqCst) < 4 {
            tokio::task::yield_now().await;
        }
        unblock3.notify_one();
    });
    let msgs3 = run_agent_loop(
        vec![Message::User(UserMessage {
            content: UserContent::Text("block".to_string()),
            timestamp: 3,
        })],
        Vec::new(),
        cfg3,
        None,
    )
    .await;
    assert!(!msgs3.iter().any(|m| format!("{m:?}").contains("spec-read:")));
    assert!(msgs3.iter().any(|m| format!("{m:?}").contains("blocked by policy")));
}

#[test]
fn dropped_unconsumed_speculative_entry_cancels_token_immediately() {
    let cancel = CancellationToken::new();
    let entry = SpeculativeEntry {
        approval: crate::types::SpeculativeApproval::default(),
        cancel: cancel.clone(),
        consumed: false,
        outcome: SpeculativeOutcome::Ready((Ok(AgentToolResult::text("ok")), 1)),
    };
    assert!(!cancel.is_cancelled());
    drop(entry);
    assert!(
        cancel.is_cancelled(),
        "discarded SpeculativeEntry must immediately cancel its per-task token"
    );

    let cancel_ok = CancellationToken::new();
    let entry_ok = SpeculativeEntry {
        approval: crate::types::SpeculativeApproval::default(),
        cancel: cancel_ok.clone(),
        consumed: true,
        outcome: SpeculativeOutcome::Ready((Ok(AgentToolResult::text("ok")), 1)),
    };
    drop(entry_ok);
    assert!(
        !cancel_ok.is_cancelled(),
        "consumed SpeculativeEntry must not spurious-cancel on drop"
    );
}

#[test]
fn dc_micro_loop_counters() {
    history_counters::reset_local();
    let mut msg = Message::User(mehh_ai::UserMessage {
        content: mehh_ai::UserContent::Text("hello".to_string()),
        timestamp: 1,
    });
    let mut shared = Arc::new(vec![msg.clone()]);
    let other = Arc::clone(&shared);
    // 1. COW clone on non-empty Vec with strong_count > 1
    let vec_mut = history_counters::make_mut_counted(&mut shared);
    // 2. Explicit clone on non-empty Vec
    let _cloned = history_counters::clone_vec_counted(vec_mut);
    // 3. Push that grows capacity (0 extra -> cap grows), then push with spare capacity
    let mut grown = Vec::new();
    history_counters::push_counted(&mut grown, msg.clone());
    history_counters::push_counted(&mut grown, std::mem::replace(&mut msg, Message::User(mehh_ai::UserMessage {
        content: mehh_ai::UserContent::Text("world".to_string()),
        timestamp: 2,
    })));
    // 4. Unique Arc make_mut does NOT trigger COW clone
    drop(other);
    let _ = history_counters::make_mut_counted(&mut shared);
    let snap = history_counters::local_snapshot();
    assert_eq!((snap.cow_clones, snap.explicit_clones, snap.growths), (1, 1, 1));
    assert_eq!(snap.allocations(), 3);
}

#[tokio::test]
async fn dc_limits_mixed_pool() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct MeteredTool {
        tool_name: String,
        mode: ToolExecutionMode,
        read_only: Option<bool>,
        speculatable: bool,
        active_global: Arc<AtomicUsize>,
        peak_global: Arc<AtomicUsize>,
        active_scan: Arc<AtomicUsize>,
        peak_scan: Arc<AtomicUsize>,
        active_web: Arc<AtomicUsize>,
        peak_web: Arc<AtomicUsize>,
        active_host: Arc<std::sync::Mutex<HashMap<String, usize>>>,
        peak_host: Arc<std::sync::Mutex<HashMap<String, usize>>>,
        exec_count: Arc<AtomicUsize>,
    }

    fn bump_peak(cur: &AtomicUsize, peak: &AtomicUsize) {
        let v = cur.fetch_add(1, Ordering::SeqCst) + 1;
        let mut p = peak.load(Ordering::SeqCst);
        while v > p {
            match peak.compare_exchange_weak(p, v, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => break,
                Err(actual) => p = actual,
            }
        }
    }

    #[async_trait::async_trait]
    impl AgentTool for MeteredTool {
        fn name(&self) -> &str {
            &self.tool_name
        }
        fn description(&self) -> &str {
            "metered"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "url": { "type": "string" } }
            })
        }
        fn execution_mode(&self) -> ToolExecutionMode {
            self.mode
        }
        fn is_read_only(&self) -> Option<bool> {
            self.read_only
        }
        fn is_speculatable(&self) -> bool {
            self.speculatable
        }
        fn scheduling_policy(
            &self,
            args: &serde_json::Map<String, serde_json::Value>,
        ) -> crate::types::ToolSchedulingPolicy {
            let bucket = match self.tool_name.as_str() {
                "read" | "ls" => crate::types::ConcurrencyBucket::Read,
                "grep" | "find" | "analyze" => crate::types::ConcurrencyBucket::Scan,
                "web_fetch" => crate::types::ConcurrencyBucket::Web(
                    crate::scheduling::normalize_web_host(
                        args.get("url").and_then(|v| v.as_str()),
                    ),
                ),
                _ => crate::types::ConcurrencyBucket::Other,
            };
            crate::types::ToolSchedulingPolicy {
                mode: self.mode,
                concurrency_bucket: bucket,
            }
        }
        async fn execute(
            &self,
            tool_call_id: &str,
            params: serde_json::Map<String, serde_json::Value>,
            _cancel: CancellationToken,
            _on_update: Option<crate::types::AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            self.exec_count.fetch_add(1, Ordering::SeqCst);
            bump_peak(&self.active_global, &self.peak_global);
            if matches!(self.tool_name.as_str(), "grep" | "find" | "analyze") {
                bump_peak(&self.active_scan, &self.peak_scan);
            }
            let host_key = if self.tool_name == "web_fetch" {
                bump_peak(&self.active_web, &self.peak_web);
                let h = crate::scheduling::normalize_web_host(
                    params.get("url").and_then(|v| v.as_str()),
                )
                .unwrap_or_else(|| "<none>".to_string());
                let mut a = self.active_host.lock().unwrap();
                let v = {
                    let e = a.entry(h.clone()).or_insert(0);
                    *e += 1;
                    *e
                };
                let mut p = self.peak_host.lock().unwrap();
                let pe = p.entry(h.clone()).or_insert(0);
                if v > *pe {
                    *pe = v;
                }
                Some(h)
            } else {
                None
            };

            tokio::time::sleep(std::time::Duration::from_millis(25)).await;

            if let Some(h) = host_key {
                let mut a = self.active_host.lock().unwrap();
                if let Some(e) = a.get_mut(&h) {
                    *e -= 1;
                }
            }
            if self.tool_name == "web_fetch" {
                self.active_web.fetch_sub(1, Ordering::SeqCst);
            }
            if matches!(self.tool_name.as_str(), "grep" | "find" | "analyze") {
                self.active_scan.fetch_sub(1, Ordering::SeqCst);
            }
            self.active_global.fetch_sub(1, Ordering::SeqCst);
            Ok(AgentToolResult::text(format!("ok:{tool_call_id}")))
        }
    }

    let active_global = Arc::new(AtomicUsize::new(0));
    let peak_global = Arc::new(AtomicUsize::new(0));
    let active_scan = Arc::new(AtomicUsize::new(0));
    let peak_scan = Arc::new(AtomicUsize::new(0));
    let active_web = Arc::new(AtomicUsize::new(0));
    let peak_web = Arc::new(AtomicUsize::new(0));
    let active_host = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let peak_host = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let exec_count = Arc::new(AtomicUsize::new(0));

    let mk = |name: &str, spec: bool| -> Arc<dyn AgentTool> {
        Arc::new(MeteredTool {
            tool_name: name.to_string(),
            mode: ToolExecutionMode::Parallel,
            read_only: Some(true),
            speculatable: spec,
            active_global: Arc::clone(&active_global),
            peak_global: Arc::clone(&peak_global),
            active_scan: Arc::clone(&active_scan),
            peak_scan: Arc::clone(&peak_scan),
            active_web: Arc::clone(&active_web),
            peak_web: Arc::clone(&peak_web),
            active_host: Arc::clone(&active_host),
            peak_host: Arc::clone(&peak_host),
            exec_count: Arc::clone(&exec_count),
        })
    };

    let tools = vec![mk("read", true), mk("grep", false), mk("web_fetch", false)];
    let limits = Arc::new(crate::scheduling::ReadLimits::new(16));
    let mut cfg = AgentLoopConfig::new(mehh_ai::faux_model(), Arc::new(mehh_ai::FauxProvider::new()));
    cfg.read_limits = Arc::clone(&limits);
    cfg.tools = tools.clone();

    let make_tc = |id: &str, name: &str, url: Option<&str>| {
        let mut arguments = serde_json::Map::new();
        if let Some(u) = url {
            arguments.insert("url".to_string(), serde_json::json!(u));
        }
        ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments,
            arguments_error: None,
            thought_signature: None,
        }
    };

    let calls = vec![
        make_tc("r1", "read", None),
        make_tc("r2", "read", None),
        make_tc("r3", "read", None),
        make_tc("r4", "read", None),
        make_tc("r5", "read", None),
        make_tc("g1", "grep", None),
        make_tc("g2", "grep", None),
        make_tc("g3", "grep", None),
        make_tc("g4", "grep", None),
        make_tc("g5", "grep", None),
        make_tc("w1", "web_fetch", Some("https://Example.COM/1")),
        make_tc("w2", "web_fetch", Some("https://example.com:443/2")),
        make_tc("w3", "web_fetch", Some("https://example.com./3")),
        make_tc("w4", "web_fetch", Some("https://other.example/1")),
        make_tc("w5", "web_fetch", Some("https://other.example/2")),
        make_tc("w6", "web_fetch", Some("https://third.example/1")),
        make_tc("dup", "read", None),
        make_tc("dup", "read", None),
    ];
    let requested_ids: Vec<String> = calls.iter().map(|c| c.id.clone()).collect();

    // Spawn a speculative call for r1 and confirm it is reused without double execution.
    let mut pool = SpeculativePool::new(&cfg.cancel);
    maybe_spawn_speculative(&mut pool, &calls[0], &tools, None, &cfg);
    let assistant = AssistantMessage {
        content: Vec::new(),
        api: String::new(),
        provider: String::new(),
        model: String::new(),
        usage: mehh_ai::Usage::default(),
        stop_reason: mehh_ai::StopReason::ToolUse,
        error_message: None,
        response_id: None,
        timestamp: 1,
    };
    let (msgs, _) = execute_tool_calls(
        &assistant,
        &calls,
        &tools,
        None,
        &Arc::new(Vec::new()),
        &cfg,
        &None,
        Some(&mut pool),
    )
    .await;
    let returned_ids: Vec<String> = msgs.iter().map(|m| m.tool_call_id.clone()).collect();
    assert_eq!(returned_ids, requested_ids);
    assert_eq!(exec_count.load(Ordering::SeqCst), calls.len(), "speculative r1 reused once");

    let global_peak = peak_global.load(Ordering::SeqCst);
    let scan_peak = peak_scan.load(Ordering::SeqCst);
    let web_peak = peak_web.load(Ordering::SeqCst);
    let host_peak = peak_host.lock().unwrap().values().copied().max().unwrap_or(0);
    assert!(
        global_peak <= 8 && scan_peak <= 4 && web_peak <= 4 && host_peak <= 2,
        "peaks exceeded: global={global_peak} scan={scan_peak} web={web_peak} host={host_peak}"
    );
    let available_after_cancel = limits.available_global();
    assert_eq!(available_after_cancel, 8);
    assert_eq!(limits.tracked_web_hosts(), 0);

    // Repeat with 1 CPU cap
    let limits_1 = Arc::new(crate::scheduling::ReadLimits::new(1));
    assert_eq!(limits_1.global_limit(), 1);
    peak_global.store(0, Ordering::SeqCst);
    cfg.read_limits = Arc::clone(&limits_1);
    let (msgs_1, _) = execute_tool_calls(
        &assistant,
        &calls[..4],
        &tools,
        None,
        &Arc::new(Vec::new()),
        &cfg,
        &None,
        None,
    )
    .await;
    assert_eq!(msgs_1.len(), 4);
    assert_eq!(peak_global.load(Ordering::SeqCst), 1);
    assert_eq!(limits_1.available_global(), 1);

    // Verify try_acquire_owned exhaustion skips speculative spawn cleanly
    let held_1 = limits_1
        .try_acquire_owned(&crate::types::ConcurrencyBucket::Read)
        .expect("first permit");
    assert!(limits_1
        .try_acquire_owned(&crate::types::ConcurrencyBucket::Read)
        .is_err());
    let mut pool_full = SpeculativePool::new(&cfg.cancel);
    maybe_spawn_speculative(&mut pool_full, &calls[0], &tools, None, &cfg);
    assert!(
        pool_full.in_flight.is_empty() && pool_full.metas.is_empty(),
        "speculative spawn must be skipped when ReadLimits is exhausted"
    );
    drop(held_1);
    assert_eq!(limits_1.available_global(), 1);

    // Verify cancelling an in-flight batch releases all permits
    let cancel_batch = CancellationToken::new();
    let mut cancel_cfg = cfg;
    cancel_cfg.read_limits = Arc::clone(&limits);
    cancel_cfg.cancel = cancel_batch.clone();
    let empty_msgs = Arc::new(Vec::new());
    let batch_fut = execute_tool_calls(
        &assistant,
        &calls[..12],
        &tools,
        None,
        &empty_msgs,
        &cancel_cfg,
        &None,
        None,
    );
    cancel_batch.cancel();
    let (cancelled_msgs, _) = batch_fut.await;
    assert_eq!(cancelled_msgs.len(), 12);
    assert_eq!(limits.available_global(), 8);
    assert_eq!(limits.tracked_web_hosts(), 0);
}

#[tokio::test]
async fn speculative_permit_not_deadlocked_by_sequential_fresh() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SeqReadTool {
        sequential: bool,
        speculatable: bool,
        exec_count: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl AgentTool for SeqReadTool {
        fn name(&self) -> &str {
            "read"
        }
        fn description(&self) -> &str {
            "seq-read"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "url": { "type": "string" } }
            })
        }
        fn execution_mode(&self) -> ToolExecutionMode {
            if self.sequential {
                ToolExecutionMode::Sequential
            } else {
                ToolExecutionMode::Parallel
            }
        }
        fn is_read_only(&self) -> Option<bool> {
            Some(true)
        }
        fn is_speculatable(&self) -> bool {
            self.speculatable
        }
        fn scheduling_policy(
            &self,
            _args: &serde_json::Map<String, serde_json::Value>,
        ) -> crate::types::ToolSchedulingPolicy {
            crate::types::ToolSchedulingPolicy {
                mode: if self.sequential {
                    ToolExecutionMode::Sequential
                } else {
                    ToolExecutionMode::Parallel
                },
                concurrency_bucket: crate::types::ConcurrencyBucket::Read,
            }
        }
        async fn execute(
            &self,
            _id: &str,
            _params: serde_json::Map<String, serde_json::Value>,
            _cancel: CancellationToken,
            _on_update: Option<crate::types::AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            self.exec_count.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            Ok(AgentToolResult::text("ok"))
        }
    }

    let exec_count = Arc::new(AtomicUsize::new(0));
    let spec_tool: Arc<dyn AgentTool> = Arc::new(SeqReadTool {
        sequential: false,
        speculatable: true,
        exec_count: Arc::clone(&exec_count),
    });
    let seq_tool: Arc<dyn AgentTool> = Arc::new(SeqReadTool {
        sequential: true,
        speculatable: false,
        exec_count: Arc::clone(&exec_count),
    });
    let limits = Arc::new(crate::scheduling::ReadLimits::new(1));
    let mut cfg =
        AgentLoopConfig::new(mehh_ai::faux_model(), Arc::new(mehh_ai::FauxProvider::new()));
    cfg.read_limits = Arc::clone(&limits);

    let make_tc = |id: &str| ToolCall {
        id: id.to_string(),
        name: "read".to_string(),
        arguments: serde_json::Map::new(),
        arguments_error: None,
        thought_signature: None,
    };
    let tc_r = make_tc("r1");
    let tc_s = make_tc("s1");

    let mut pool = SpeculativePool::new(&cfg.cancel);
    maybe_spawn_speculative(&mut pool, &tc_r, &[Arc::clone(&spec_tool)], None, &cfg);
    assert_eq!(pool.in_flight.len(), 1, "speculative r1 holds the sole permit");

    let assistant = AssistantMessage {
        content: Vec::new(),
        api: String::new(),
        provider: String::new(),
        model: String::new(),
        usage: mehh_ai::Usage::default(),
        stop_reason: mehh_ai::StopReason::ToolUse,
        error_message: None,
        response_id: None,
        timestamp: 1,
    };
    let tools_exec = vec![Arc::clone(&seq_tool)];
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        execute_tool_calls(
            &assistant,
            &[tc_s, tc_r],
            &tools_exec,
            None,
            &Arc::new(Vec::new()),
            &cfg,
            &None,
            Some(&mut pool),
        ),
    )
    .await;
    let (msgs, _) = result.expect("sequential fresh execution must not deadlock on speculative permit");
    assert_eq!(msgs.len(), 2);
    assert_eq!(exec_count.load(Ordering::SeqCst), 2);
    assert_eq!(limits.available_global(), 1);
}

#[tokio::test]
async fn speculative_parallel_batch_discards_retained_unpopped_and_respects_non_spec_barrier() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct BarrierReadTool {
        name: &'static str,
        sequential: bool,
        speculatable: bool,
        exec_count: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl AgentTool for BarrierReadTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "barrier-read"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "p": { "type": "string" } }
            })
        }
        fn execution_mode(&self) -> ToolExecutionMode {
            if self.sequential {
                ToolExecutionMode::Sequential
            } else {
                ToolExecutionMode::Parallel
            }
        }
        fn is_read_only(&self) -> Option<bool> {
            Some(true)
        }
        fn is_speculatable(&self) -> bool {
            self.speculatable
        }
        fn scheduling_policy(
            &self,
            _args: &serde_json::Map<String, serde_json::Value>,
        ) -> crate::types::ToolSchedulingPolicy {
            crate::types::ToolSchedulingPolicy {
                mode: if self.sequential {
                    ToolExecutionMode::Sequential
                } else {
                    ToolExecutionMode::Parallel
                },
                concurrency_bucket: crate::types::ConcurrencyBucket::Read,
            }
        }
        async fn execute(
            &self,
            _id: &str,
            _params: serde_json::Map<String, serde_json::Value>,
            _cancel: CancellationToken,
            _on_update: Option<crate::types::AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            self.exec_count.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            Ok(AgentToolResult::text("ok"))
        }
    }

    let exec_count = Arc::new(AtomicUsize::new(0));
    let par_tool: Arc<dyn AgentTool> = Arc::new(BarrierReadTool {
        name: "par_read",
        sequential: false,
        speculatable: true,
        exec_count: Arc::clone(&exec_count),
    });
    let seq_non_spec: Arc<dyn AgentTool> = Arc::new(BarrierReadTool {
        name: "seq_read",
        sequential: true,
        speculatable: false,
        exec_count: Arc::clone(&exec_count),
    });
    let limits = Arc::new(crate::scheduling::ReadLimits::new(1));
    let mut cfg =
        AgentLoopConfig::new(mehh_ai::faux_model(), Arc::new(mehh_ai::FauxProvider::new()));
    cfg.read_limits = Arc::clone(&limits);
    let tools = vec![Arc::clone(&par_tool), Arc::clone(&seq_non_spec)];
    let make_tc = |id: &str, name: &str| ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments: serde_json::Map::new(),
        arguments_error: None,
        thought_signature: None,
    };
    let r1 = make_tc("r1", "par_read");
    let r2 = make_tc("r2", "par_read");
    let r3 = make_tc("r3", "seq_read");
    let r4 = make_tc("r4", "par_read");

    // Part A: non-speculatable sequential read-only tool must set barrier so r4 is not spawned.
    let mut pool = SpeculativePool::new(&cfg.cancel);
    maybe_spawn_speculative(&mut pool, &r3, &tools, None, &cfg);
    assert!(
        pool.seen_sequential_barrier,
        "non-speculatable sequential read-only tool must set barrier"
    );
    maybe_spawn_speculative(&mut pool, &r4, &tools, None, &cfg);
    assert!(pool.in_flight.is_empty(), "r4 must not spawn past r3 barrier");

    // Part B: even if r4 is already in pool holding the sole permit, parallel batch [r1, r2]
    // must discard unpopped futures and finish without deadlocking.
    let mut pool2 = SpeculativePool::new(&cfg.cancel);
    maybe_spawn_speculative(&mut pool2, &r4, &tools, None, &cfg);
    assert_eq!(pool2.in_flight.len(), 1);
    let assistant = AssistantMessage {
        content: Vec::new(),
        api: String::new(),
        provider: String::new(),
        model: String::new(),
        usage: mehh_ai::Usage::default(),
        stop_reason: mehh_ai::StopReason::ToolUse,
        error_message: None,
        response_id: None,
        timestamp: 1,
    };
    let res = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        execute_tool_calls(
            &assistant,
            &[r1, r2, r3, r4],
            &tools,
            None,
            &Arc::new(Vec::new()),
            &cfg,
            &None,
            Some(&mut pool2),
        ),
    )
    .await;
    let (msgs, _) = res.expect("parallel batch must not deadlock on unpopped speculative r4");
    assert_eq!(msgs.len(), 4);
    assert_eq!(exec_count.load(Ordering::SeqCst), 4);
    assert_eq!(limits.available_global(), 1);
}

#[test]
fn is_tool_sequential_uses_validated_args() {
    struct CoerceTool;

    #[async_trait::async_trait]
    impl AgentTool for CoerceTool {
        fn name(&self) -> &str {
            "coerce"
        }
        fn description(&self) -> &str {
            "coerce"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "seq": { "type": "boolean" } }
            })
        }
        fn execution_mode(&self) -> ToolExecutionMode {
            ToolExecutionMode::Parallel
        }
        fn is_read_only(&self) -> Option<bool> {
            Some(true)
        }
        fn is_speculatable(&self) -> bool {
            false
        }
        fn scheduling_policy(
            &self,
            args: &serde_json::Map<String, serde_json::Value>,
        ) -> crate::types::ToolSchedulingPolicy {
            crate::types::ToolSchedulingPolicy {
                mode: if args.get("seq") == Some(&serde_json::json!(true)) {
                    ToolExecutionMode::Sequential
                } else {
                    ToolExecutionMode::Parallel
                },
                concurrency_bucket: crate::types::ConcurrencyBucket::Other,
            }
        }
        async fn execute(
            &self,
            _id: &str,
            _p: serde_json::Map<String, serde_json::Value>,
            _c: CancellationToken,
            _u: Option<crate::types::AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            Ok(AgentToolResult::text("ok"))
        }
    }

    let tools: Vec<Arc<dyn AgentTool>> = vec![Arc::new(CoerceTool)];
    let mut arguments = serde_json::Map::new();
    arguments.insert("seq".to_string(), serde_json::json!("true"));
    let tc = ToolCall {
        id: "c1".to_string(),
        name: "coerce".to_string(),
        arguments,
        arguments_error: None,
        thought_signature: None,
    };
    assert!(
        is_tool_sequential(&tc, &tools, None, None),
        "string \"true\" coerces to bool true; scheduling must use validated args"
    );
}

#[tokio::test]
async fn permit_wait_cancel_skips_after_tool_call() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ReadTool;

    #[async_trait::async_trait]
    impl AgentTool for ReadTool {
        fn name(&self) -> &str {
            "read"
        }
        fn description(&self) -> &str {
            "read"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object", "properties": {} })
        }
        fn execution_mode(&self) -> ToolExecutionMode {
            ToolExecutionMode::Parallel
        }
        fn is_read_only(&self) -> Option<bool> {
            Some(true)
        }
        fn is_speculatable(&self) -> bool {
            false
        }
        fn scheduling_policy(
            &self,
            _args: &serde_json::Map<String, serde_json::Value>,
        ) -> crate::types::ToolSchedulingPolicy {
            crate::types::ToolSchedulingPolicy {
                mode: ToolExecutionMode::Parallel,
                concurrency_bucket: crate::types::ConcurrencyBucket::Read,
            }
        }
        async fn execute(
            &self,
            _id: &str,
            _p: serde_json::Map<String, serde_json::Value>,
            _c: CancellationToken,
            _u: Option<crate::types::AgentToolUpdateCallback>,
        ) -> Result<AgentToolResult, String> {
            Ok(AgentToolResult::text("ok"))
        }
    }

    let limits = Arc::new(crate::scheduling::ReadLimits::new(1));
    let _held = limits
        .try_acquire_owned(&crate::types::ConcurrencyBucket::Read)
        .expect("sole permit");
    let after_called = Arc::new(AtomicBool::new(false));
    let after_flag = Arc::clone(&after_called);
    let cancel = CancellationToken::new();
    let mut cfg =
        AgentLoopConfig::new(mehh_ai::faux_model(), Arc::new(mehh_ai::FauxProvider::new()));
    cfg.read_limits = Arc::clone(&limits);
    cfg.cancel = cancel.clone();
    cfg.after_tool_call = Some(Arc::new(move |_ctx, _c| {
        let flag = Arc::clone(&after_flag);
        Box::pin(async move {
            flag.store(true, Ordering::SeqCst);
            crate::types::AfterToolCallResult::default()
        })
    }));

    let assistant = AssistantMessage {
        content: Vec::new(),
        api: String::new(),
        provider: String::new(),
        model: String::new(),
        usage: mehh_ai::Usage::default(),
        stop_reason: mehh_ai::StopReason::ToolUse,
        error_message: None,
        response_id: None,
        timestamp: 1,
    };
    let tc = ToolCall {
        id: "p1".to_string(),
        name: "read".to_string(),
        arguments: serde_json::Map::new(),
        arguments_error: None,
        thought_signature: None,
    };
    let tools: Vec<Arc<dyn AgentTool>> = vec![Arc::new(ReadTool)];
    let empty = Arc::new(Vec::new());
    let handle = tokio::spawn(async move {
        execute_tool_calls(
            &assistant,
            &[tc],
            &tools,
            None,
            &empty,
            &cfg,
            &None,
            None,
        )
        .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    cancel.cancel();
    let (msgs, _) = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("permit wait must end on cancel")
        .expect("task join");
    assert_eq!(msgs.len(), 1);
    assert!(
        !after_called.load(Ordering::SeqCst),
        "permit-wait cancel must not route through after_tool_call"
    );
}
