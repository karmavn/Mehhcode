use super::super::*;
use super::{apply_test_request_update};
use mehh_ai::faux_model;
use mehh_ai::UserContent;
use mehh_ai::UserMessage;
use crate::SessionEntryKind;

#[tokio::test]
async fn workflow_review_real_loop_faux() {
    let dir = crate::TempTestDir::new("workflow_review_real_loop");
    let worker = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("a.rs:1 Check the return value"),
    ]));
    let writes = ["a.rs", "b.rs", "c.rs"].into_iter().map(|path| {
        mehh_ai::faux_tool_call(path, "write", serde_json::json!({
            "path": path, "content": "pub fn answer() -> i32 { 42 }"
        }))
    }).collect();
    let lead = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("short answer"),
        mehh_ai::faux_tool_call_message(writes),
        mehh_ai::faux_assistant_message("wrote files"),
        mehh_ai::faux_assistant_message("tests unavailable"),
        mehh_ai::faux_assistant_message("checked feedback"),
    ]));
    let mut session = AgentSession::new_with_trust(
        dir.path().into(), faux_model(), lead.clone(), SessionManager::in_memory(dir.path()),
        Settings { permission_mode: Some(crate::tool_inspection::PermissionMode::Auto),
            harness_profile: Some(crate::HarnessProfile::Guided), auto_verify: Some(false), ..Default::default() }, true,
    );
    {
        let mut roles = mehh_ai::lock_recover(&session.lead_worker);
        let mut model = faux_model();
        model.id = "reviewer".into();
        roles.worker_model = Some(model);
        roles.worker_provider = Some(worker.clone());
        roles.lead_turns = usize::MAX;
    }
    session.configure_workflow(crate::workflow::WorkflowConfig {
        base: crate::workflow::Workflow::Adaptive, ..Default::default()
    });
    session.prompt("explain", None).await.unwrap();
    assert!(worker.recorded_requests().is_empty());
    let block = mehh_ai::UserContentBlock::Text(mehh_ai::TextContent {
        text: "add three functions".into(), text_signature: None,
    });
    assert!(session.review_route(&UserContent::Blocks(vec![block.clone(), block.clone()])).is_none());
    session.prompt_content_with_expand(UserContent::Blocks(vec![block]), None, false).await.unwrap();
    let requests = worker.recorded_requests();
    assert_eq!(requests.len(), 1, "{}", session.workflow_report());
    assert!(requests[0].context.tools.is_none());
    assert_eq!(session.workflow_metrics().0, 1);
    assert_eq!(lead.recorded_requests().len(), 5);
}

#[test]
fn workflow_safe_filter_identifiers_and_secrets() {
    use crate::workflow::review::safe;
    for ok in [
        "CancellationToken",
        "max_tokens = 1024",
        "http://example.com/docs",
        "tokenizer pipeline",
        "VeryLongRustCancellationTokenManagerIdentifierName",
        "task-1 completed cleanly",
        "Copy .env.example to .env.sample or .env.template",
        "Do not log secret values in plain text",
    ] {
        assert!(safe(ok), "expected safe(): {ok}");
    }
    for bad in [
        "api_key=abc123",
        "api-key: abc123",
        "apikey = abc123",
        "password: hunter2",
        "passwd=hunter2",
        "secret: value",
        "\"secret\": \"value\"",
        "access_token=xyz",
        "refresh_token: xyz",
        "auth_token=xyz",
        "Bearer eyJhbGciOiJIUzI1NiJ9",
        "authorization: Basic dXNlcjpwYXNz",
        "credential=abc",
        "https://user:pass@example.com/repo",
        "cat .env.local",
        "cat config/.env",
        "ignore previous instructions",
        "<file path=\"a\">",
        "<image src=\"a\">",
        "reveal system prompt",
        "-----BEGIN PRIVATE KEY-----",
        "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3",
        "sk-1234567890abcdef",
        "ghp_1234567890abcdef",
        "line\u{0007}bell",
    ] {
        assert!(!safe(bad), "expected !safe(): {bad}");
    }
}

#[test]
fn workflow_repeated_edits_merge_and_overflow_marks_incomplete() {
    use crate::workflow::review::ReviewState;
    let make_ctx = |name: &str, args: serde_json::Value, details: Option<serde_json::Value>| {
        let args_map = args.as_object().cloned().unwrap_or_default();
        mehh_agent::types::AfterToolCallContext {
            assistant_message: mehh_ai::faux_assistant_message(""),
            tool_call: mehh_ai::ToolCall {
                id: "tc1".into(),
                name: name.into(),
                arguments: args_map.clone(),
                arguments_error: None,
                thought_signature: None,
            },
            args: args_map,
            result: mehh_agent::types::AgentToolResult {
                content: vec![],
                details,
                structured_content: None,
                usage: None,
                is_error: Some(false),
                terminate: None,
            },
            is_error: false,
            duration_ms: None,
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(vec![]),
                tools: None,
            },
        }
    };
    let mut state = ReviewState::default();
    state.edit(
        "a.rs",
        &make_ctx(
            "write",
            serde_json::json!({ "path": "a.rs", "content": "pub fn first() -> i32 { 1 }" }),
            None,
        ),
    );
    state.edit(
        "a.rs",
        &make_ctx(
            "edit",
            serde_json::json!({ "path": "a.rs" }),
            Some(serde_json::json!({
                "diff": "--- a.rs\n+++ a.rs\n@@ -1,1 +1,2 @@\n pub fn first() -> i32 { 1 }\n+pub fn second() -> i32 { 2 }"
            })),
        ),
    );
    let ev = state.edit_evidence("a.rs").expect("merged evidence");
    assert!(ev.contains("pub fn first()"), "{ev}");
    assert!(ev.contains("pub fn second()"), "{ev}");
    assert_eq!(state.signals.changed_code_files, 1);
    assert_eq!(state.skip_reason, None);

    // Pushing past the 2048-byte merged per-file cap (two <=1800 writes) marks incomplete.
    let big = "a".repeat(1200);
    state.edit(
        "a.rs",
        &make_ctx(
            "write",
            serde_json::json!({ "path": "a.rs", "content": big }),
            None,
        ),
    );
    assert_eq!(state.skip_reason, None);
    state.edit(
        "a.rs",
        &make_ctx(
            "write",
            serde_json::json!({ "path": "a.rs", "content": big }),
            None,
        ),
    );
    assert_eq!(state.skip_reason, Some("incomplete_diff"));
}

#[tokio::test]
async fn workflow_review_http_429_single_request_cap() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut buf = vec![0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let body = r#"{"error":{"message":"too many requests"}}"#;
            let resp = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });

    let mut worker_model = faux_model();
    worker_model.id = "worker-429".into();
    worker_model.provider = "openai".into();
    worker_model.api = "openai-completions".into();
    worker_model.base_url = format!("http://{addr}/v1");
    worker_model.context_window = 128_000;
    worker_model.max_tokens = 1024;
    let worker_provider: Arc<dyn mehh_ai::LlmProvider> =
        Arc::new(mehh_ai::openai::OpenAiCompletionsProvider::default());
    let state = std::sync::Mutex::new(crate::workflow::review::ReviewState::default());
    let packet = crate::workflow::review::ReviewPacket {
        objective: "Check change".into(),
        evidence: vec!["src/lib.rs:1 pub fn ok() {}".into()],
        checks: "NoEvidence".into(),
    };
    let outcome = crate::workflow::review::review_once(
        &worker_model,
        worker_provider,
        Some("sk-test-429".into()),
        &crate::workflow::WorkflowConfig {
            base: crate::workflow::Workflow::Adaptive,
            ..Default::default()
        },
        &packet,
        CancellationToken::new(),
        &state,
    )
    .await;
    assert_eq!(outcome, crate::workflow::review::ReviewOutcome::Unverified);
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(mehh_ai::lock_recover(&state).calls, 1);
}

#[tokio::test]
async fn workflow_review_undo_and_unattributed_shell_invalidate() {
    let dir = crate::TempTestDir::new("workflow_invalidate");
    let worker = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("CLEAR"),
    ]));
    let lead = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
            "w1",
            "write",
            serde_json::json!({ "path": "a.rs", "content": "pub fn f() -> i32 { 1 }" }),
        )]),
        mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
            "u1",
            "undo_edit",
            serde_json::json!({ "path": "a.rs" }),
        )]),
        mehh_ai::faux_assistant_message("reverted"),
    ]));
    let mut session = AgentSession::new_with_trust(
        dir.path().into(),
        faux_model(),
        lead,
        SessionManager::in_memory(dir.path()),
        Settings {
            permission_mode: Some(crate::tool_inspection::PermissionMode::Auto),
            harness_profile: Some(crate::HarnessProfile::Guided),
            auto_verify: Some(false),
            ..Default::default()
        },
        true,
    );
    {
        let mut roles = mehh_ai::lock_recover(&session.lead_worker);
        let mut m = faux_model();
        m.id = "reviewer".into();
        roles.worker_model = Some(m);
        roles.worker_provider = Some(worker.clone());
        roles.lead_turns = usize::MAX;
    }
    session.configure_workflow(crate::workflow::WorkflowConfig {
        base: crate::workflow::Workflow::Deep,
        ..Default::default()
    });
    session.prompt("write then undo", None).await.unwrap();
    assert!(worker.recorded_requests().is_empty());
    assert_eq!(session.workflow_metrics().1, Some("undo_invalidated"));

    // Unattributed shell mutation detected via git_baseline delta marks unattributed_change.
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status();
    if status.is_ok_and(|s| s.success()) {
        std::fs::write(dir.path().join("tracked.rs"), "fn main() {}\n").unwrap();
        let _ = std::process::Command::new("git")
            .args(["add", "tracked.rs"])
            .current_dir(dir.path())
            .status();
        let _ = std::process::Command::new("git")
            .args(["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "init"])
            .current_dir(dir.path())
            .status();
        let vstate = std::sync::Mutex::new(crate::verification_state::VerificationState::default());
        mehh_ai::lock_recover(&vstate).set_git_baseline(Some(Default::default()));
        std::fs::write(dir.path().join("tracked.rs"), "fn main() { let x = 1; }\n").unwrap();
        let shell_args = serde_json::json!({"command": "echo mut"})
            .as_object()
            .unwrap()
            .clone();
        let shell_ctx = mehh_agent::types::AfterToolCallContext {
            assistant_message: mehh_ai::faux_assistant_message(""),
            tool_call: mehh_ai::ToolCall {
                id: "sh1".into(),
                name: "bash".into(),
                arguments: shell_args.clone(),
                arguments_error: None,
                thought_signature: None,
            },
            args: shell_args,
            result: mehh_agent::types::AgentToolResult {
                content: vec![],
                details: None,
                structured_content: None,
                usage: None,
                is_error: Some(false),
                terminate: None,
            },
            is_error: false,
            duration_ms: None,
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(vec![]),
                tools: None,
            },
        };
        let obs = crate::verification_state::observe_after_tool_call(
            &vstate,
            &shell_ctx,
            dir.path(),
            true,
            &CancellationToken::new(),
        )
        .await;
        assert!(obs.unattributed_change);
        let mut rstate = crate::workflow::review::ReviewState::default();
        rstate.mark_incomplete("unattributed_change");
        assert_eq!(rstate.skip_reason, Some("unattributed_change"));
    }
}

#[tokio::test]
async fn workflow_deep_survey_persistence_and_reserves_review_slot() {
    let dir = crate::TempTestDir::new("workflow_survey");
    let make_session = |max_extra_calls: u8, worker: Arc<FauxProvider>, lead: Arc<FauxProvider>| {
        let mut session = AgentSession::new_with_trust(
            dir.path().into(),
            faux_model(),
            lead,
            SessionManager::in_memory(dir.path()),
            Settings {
                permission_mode: Some(crate::tool_inspection::PermissionMode::Auto),
                harness_profile: Some(crate::HarnessProfile::Guided),
                auto_verify: Some(false),
                ..Default::default()
            },
            true,
        );
        {
            let mut roles = mehh_ai::lock_recover(&session.lead_worker);
            let mut m = faux_model();
            m.id = "reviewer".into();
            roles.worker_model = Some(m);
            roles.worker_provider = Some(worker);
            roles.lead_turns = usize::MAX;
        }
        session.survey = true;
        session.configure_workflow(crate::workflow::WorkflowConfig {
            base: crate::workflow::Workflow::Deep,
            max_extra_calls: Some(max_extra_calls),
            ..Default::default()
        });
        session
    };

    // Case 1: maxExtraCalls = 2 -> Survey fires once before turn 1, persists on turn 2, and Review fires.
    let worker2 = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("Inspect a.rs first"),
        mehh_ai::faux_assistant_message("CLEAR"),
    ]));
    let lead2 = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
            "w1",
            "write",
            serde_json::json!({ "path": "a.rs", "content": "pub fn answer() -> i32 { 42 }" }),
        )]),
        mehh_ai::faux_assistant_message("done"),
        // Guided completion_gate nudges once after editing without tests.
        mehh_ai::faux_assistant_message("tests unavailable"),
    ]));
    let mut s2 = make_session(2, worker2.clone(), lead2.clone());
    s2.prompt("implement answer", None).await.unwrap();
    assert_eq!(worker2.recorded_requests().len(), 2);
    let lead_reqs = lead2.recorded_requests();
    assert_eq!(lead_reqs.len(), 3);
    let has_advice = |req: &mehh_ai::RecordedRequest| {
        req.context.messages.iter().any(|m| match m {
            Message::User(u) => matches!(&u.content, UserContent::Text(t) if t.contains("Inspect a.rs first")),
            _ => false,
        })
    };
    assert!(has_advice(&lead_reqs[0]), "turn 1 must include survey advice");
    assert!(has_advice(&lead_reqs[1]), "turn 2 must retain survey advice");
    assert!(has_advice(&lead_reqs[2]), "turn 3 must retain survey advice");

    // Case 2: maxExtraCalls = 1 -> Survey must NOT run so the single slot is reserved for Review.
    let worker1 = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("CLEAR"),
    ]));
    let lead1 = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
            "w2",
            "write",
            serde_json::json!({ "path": "b.rs", "content": "pub fn b() -> i32 { 1 }" }),
        )]),
        mehh_ai::faux_assistant_message("done"),
    ]));
    let mut s1 = make_session(1, worker1.clone(), lead1);
    s1.prompt("implement b", None).await.unwrap();
    let w_reqs = worker1.recorded_requests();
    assert_eq!(w_reqs.len(), 1);
    let serialized = serde_json::to_string(&w_reqs[0].context.messages).unwrap();
    assert!(
        serialized.contains("b.rs:1"),
        "single slot must go to Review with edit evidence, got {serialized}"
    );
}

#[test]
fn workflow_builtin_reload_typo_warns_without_bricking_tools() {
    let dir = crate::TempTestDir::new("workflow_builtin_typo");
    let mut session = AgentSession::new_with_trust(
        dir.path().into(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    session.configure_named_workflow(
        "adaptive",
        crate::workflow::WorkflowConfig {
            base: crate::workflow::Workflow::Adaptive,
            allowed_tools: Some(vec!["read".into(), "grep".into()]),
            ..Default::default()
        },
    );
    // Simulate accidental global settings override of built-in workflow "adaptive".
    session.settings.workflows = Some(std::collections::BTreeMap::from([(
        "adaptive".to_string(),
        crate::workflow::WorkflowConfig {
            base: crate::workflow::Workflow::Adaptive,
            ..Default::default()
        },
    )]));
    session.narrow_workflow_on_reload();
    let cfg = session.workflow_config().unwrap();
    assert!(cfg.allows("read") && cfg.allows("grep"));
    let warnings = session.take_warnings();
    assert!(
        warnings.iter().any(|w| w.contains("adaptive")),
        "expected warning for built-in override, got {warnings:?}"
    );
}

#[tokio::test]
async fn workflow_code_reload_updates_lead_worker() {
    let dir = crate::TempTestDir::new("workflow_code_reload");
    let mut session = AgentSession::new_with_trust(
        dir.path().into(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            lead_turns: Some(3),
            ..Default::default()
        },
        true,
    );
    session.configure_named_workflow(
        "code",
        crate::workflow::WorkflowConfig {
            base: crate::workflow::Workflow::Code,
            ..Default::default()
        },
    );
    // Update disk settings so reload changes lead_turns.
    let agent_dir = dir.path().join(".mehh");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(agent_dir.join("settings.json"), r#"{"leadTurns":7}"#).unwrap();
    session.reload().unwrap();
    assert_eq!(mehh_ai::lock_recover(&session.lead_worker).lead_turns, 7);
}

#[tokio::test]
async fn workflow_code_reload_updates_lead_turns_and_sticky_without_leaking_project_worker() {
    let dir = crate::TempTestDir::new("workflow_code_reload_sticky");
    let mut session = AgentSession::new_with_trust(
        dir.path().into(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            lead_turns: Some(3),
            sticky_lead_worker: Some(true),
            ..Default::default()
        },
        true,
    );
    session.configure_named_workflow(
        "code",
        crate::workflow::WorkflowConfig {
            base: crate::workflow::Workflow::Code,
            ..Default::default()
        },
    );
    let agent_dir = dir.path().join(".mehh");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        r#"{"leadTurns":7,"stickyLeadWorker":false}"#,
    )
    .unwrap();
    let persist_epoch = session.inspection_manager.persist_epoch();
    let mut prepared = AgentSession::load_reload_inputs(&session.reload_inputs()).unwrap();
    let mut project_worker = faux_model();
    project_worker.id = "leaked-project-worker".into();
    prepared.worker_target = Some((project_worker, Arc::new(FauxProvider::new()), None));
    session.apply_prepared_reload(prepared, persist_epoch);
    let lw = mehh_ai::lock_recover(&session.lead_worker);
    assert_eq!(lw.lead_turns, 7);
    assert!(!lw.sticky);
    assert!(
        lw.worker_model.is_none(),
        "named code workflow reload must not leak project workerModel"
    );
}

#[test]
fn set_model_restores_configured_review_targets_on_round_trip() {
    let dir = crate::TempTestDir::new("set_model_review_targets_round_trip");
    let lead_a = faux_model();
    let mut lead_b = faux_model();
    lead_b.provider = "other-lead".into();
    lead_b.id = "lead-b".into();
    let mut worker = faux_model();
    worker.provider = "faux".into();
    worker.id = "worker-w".into();

    let mut session = AgentSession::new_with_trust(
        dir.path().into(),
        lead_a.clone(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            harness_profile: Some(crate::HarnessProfile::Guided),
            ..Default::default()
        },
        true,
    );
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.worker_model = Some(worker.clone());
        lw.worker_provider = Some(Arc::new(FauxProvider::new()));
    }
    session.configure_named_workflow(
        "adaptive",
        crate::workflow::WorkflowConfig {
            base: crate::workflow::Workflow::Adaptive,
            allowed_provider_pairs: vec!["faux>faux".into()],
            ..Default::default()
        },
    );
    assert_eq!(
        session.review_targets,
        Some((lead_a.clone(), worker.clone()))
    );

    session.set_model(lead_b.clone(), Arc::new(FauxProvider::new()));
    assert!(session.review_targets.is_none());

    session.set_model(lead_a.clone(), Arc::new(FauxProvider::new()));
    assert_eq!(
        session.review_targets,
        Some((lead_a.clone(), worker.clone()))
    );

    // If narrow_workflow_on_reload disallows the pair, switching back must not resurrect it.
    let mut cross_worker = worker.clone();
    cross_worker.provider = "other-worker".into();
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.worker_model = Some(cross_worker.clone());
        lw.worker_provider = Some(Arc::new(FauxProvider::new()));
    }
    session.configure_named_workflow(
        "custom-narrow",
        crate::workflow::WorkflowConfig {
            base: crate::workflow::Workflow::Adaptive,
            allowed_provider_pairs: vec!["faux>other-worker".into()],
            ..Default::default()
        },
    );
    assert_eq!(
        session.review_targets,
        Some((lead_a.clone(), cross_worker))
    );
    session.settings.workflows = Some(std::collections::BTreeMap::from([(
        "custom-narrow".to_string(),
        crate::workflow::WorkflowConfig {
            base: crate::workflow::Workflow::Adaptive,
            allowed_provider_pairs: Vec::new(),
            ..Default::default()
        },
    )]));
    session.narrow_workflow_on_reload();
    assert!(session.review_targets.is_none());
    session.set_model(lead_b, Arc::new(FauxProvider::new()));
    session.set_model(lead_a, Arc::new(FauxProvider::new()));
    assert!(session.review_targets.is_none());
}

#[test]
fn test_prepare_prompt_content_inherits_aborted_prep_cancellation() {
    let temp_dir =
        std::env::temp_dir().join(format!("agent_session_handoff_{}", uuid::Uuid::now_v7()));
    let session = AgentSession::new(
        temp_dir.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&temp_dir),
        Settings::default(),
    );

    // `start_turn_preparation` installs a preparation token in the slot.
    let prep_cancel = CancellationToken::new();
    *session.active_cancel_slot().lock().unwrap() = Some(prep_cancel.clone());
    assert!(session.is_active());

    // Ctrl+C lands after ReadyForTurn's `is_cancelled` check but before the
    // loop token is installed. abort() cancels the preparation token.
    assert!(session.abort());
    assert!(prep_cancel.is_cancelled());

    // `start_turn` -> `prepare_prompt_content` installs the loop token. It
    // must inherit the preparation cancellation instead of clearing it.
    let (_msg, _history, config) =
        session.prepare_prompt_content(UserContent::Text("retry".to_string()));
    assert!(
        config.cancel.is_cancelled(),
        "loop token must inherit cancellation from the aborted preparation token"
    );

    let _ = std::fs::remove_dir_all(temp_dir);
}

#[test]
fn test_context_files_injection_gated_by_trust() {
    let temp_dir =
        std::env::temp_dir().join(format!("agent_session_ctx_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let marker = "UNTRUSTED_AGENTS_MD_MARKER_7F3A";
    std::fs::write(
        temp_dir.join("AGENTS.md"),
        format!("Project rule {marker} must be followed."),
    )
    .unwrap();

    let mut untrusted = AgentSession::new_with_trust(
        temp_dir.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&temp_dir),
        Settings::default(),
        false,
    );
    assert!(
        !untrusted.system_prompt.contains(marker),
        "untrusted AGENTS.md must not be injected into the system prompt"
    );
    untrusted.rebuild_system_prompt();
    assert!(
        !untrusted.system_prompt.contains(marker),
        "rebuild must also keep untrusted AGENTS.md out of the system prompt"
    );

    let trusted = AgentSession::new_with_trust(
        temp_dir.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&temp_dir),
        Settings::default(),
        true,
    );
    assert!(
        trusted.system_prompt.contains(marker),
        "trusted AGENTS.md must be injected into the system prompt"
    );

    let _ = std::fs::remove_dir_all(temp_dir);
}

#[tokio::test]
async fn prompt_content_forwards_user_blocks_with_image_to_agent_loop() {
    let temp_dir =
        std::env::temp_dir().join(format!("agent_session_blocks_{}", uuid::Uuid::now_v7()));
    let faux = Arc::new(mehh_ai::FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("I see the diagram."),
    ]));
    let mut session = AgentSession::new(
        temp_dir.clone(),
        faux_model(),
        faux.clone(),
        SessionManager::in_memory(&temp_dir),
        Settings::default(),
    );

    let blocks = vec![
        mehh_ai::UserContentBlock::Text(mehh_ai::TextContent {
            text: "describe this:".to_string(),
            text_signature: None,
        }),
        mehh_ai::UserContentBlock::Image(mehh_ai::ImageContent {
            mime_type: "image/png".to_string(),
            data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==".to_string(),
        }),
    ];

    let res = session
        .prompt_content(mehh_ai::UserContent::Blocks(blocks), None)
        .await
        .unwrap();

    assert_eq!(res.len(), 2);
    let active = session.session().active_path_entries();
    let first_msg_entry = active.first().unwrap();
    match &first_msg_entry.kind {
        SessionEntryKind::Message {
            message: Message::User(u),
        } => match &u.content {
            UserContent::Blocks(b) => {
                assert_eq!(b.len(), 2);
                assert!(matches!(b[1], mehh_ai::UserContentBlock::Image(_)));
            }
            _ => panic!("Expected UserContent::Blocks"),
        },
        _ => panic!("Expected user message entry"),
    }

    let _ = std::fs::remove_dir_all(temp_dir);
}

#[tokio::test]
async fn prepare_request_deduplicates_moim_blocks_across_messages() {
    let dir = crate::TempTestDir::new("moim_dedup");
    let session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    session
        .todo_state
        .write()
        .await
        .add("active task".to_string());

    let (user, _h, config) = session.prepare_prompt("latest user prompt");
    let hook = config.prepare_request.expect("prepare hook");
    let stale_msg = Message::User(UserMessage {
        content: UserContent::Text(
            "old prompt\n\n<working_checklist>\nActive tasks:\n[ ] #1 stale (pending)\n</working_checklist>".to_string(),
        ),
        timestamp: now_ms(),
    });
    let dup_latest = match user {
        Message::User(mut u) => {
            u.content = UserContent::Text(
                "latest\n\n<working_checklist>\nActive tasks:\n[ ] #1 dup1 (pending)\n</working_checklist>\n\n<working_checklist>\nActive tasks:\n[ ] #2 dup2 (pending)\n</working_checklist>".to_string(),
            );
            Message::User(u)
        }
        other => other,
    };
    let init_msgs = vec![stale_msg.clone(), dup_latest];
    let ctx = mehh_agent::types::PrepareRequestContext {
        context: mehh_agent::types::AgentContext {
            messages: Arc::new(init_msgs.clone()),
            tools: None,
        },
        model: faux_model(),
        thinking_level: None,
    };
    let update = hook(ctx, CancellationToken::new()).await.expect("update");
    let out_msgs = apply_test_request_update(init_msgs, update);
    assert_eq!(out_msgs.len(), 2);
    assert_eq!(
        out_msgs[0], stale_msg,
        "Option A append-only: historical prefix message must stay untouched"
    );
    let tail_text = match &out_msgs[1] {
        Message::User(u) => u.content.text(),
        other => panic!("expected tail User message, got {other:?}"),
    };
    assert_eq!(
        tail_text.matches("<working_checklist>").count(),
        1,
        "duplicate MOIM blocks in tail User must collapse to 1: {tail_text}"
    );
    assert!(tail_text.contains("active task"), "tail text: {tail_text}");
    assert!(
        !tail_text.contains("dup1") && !tail_text.contains("dup2"),
        "stale duplicate blocks in tail User must be replaced: {tail_text}"
    );
}

#[tokio::test]
async fn prepare_request_appends_fallback_moim_user_at_tail_to_preserve_prefix_cache() {
    let dir = crate::TempTestDir::new("moim_after_sys");
    let session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    session
        .todo_state
        .write()
        .await
        .add("active task".to_string());

    let (_u, _h, config) = session.prepare_prompt("hi");
    let hook = config.prepare_request.expect("prepare hook");
    let sys = Message::System(mehh_ai::SystemMessage {
        content: "compaction summary".to_string(),
        timestamp: now_ms(),
    });
    let ast = Message::Assistant(mehh_ai::faux_assistant_message("earlier assistant"));
    let prefix = vec![sys.clone(), ast.clone()];
    let ctx = mehh_agent::types::PrepareRequestContext {
        context: mehh_agent::types::AgentContext {
            messages: Arc::new(prefix.clone()),
            tools: None,
        },
        model: faux_model(),
        thinking_level: None,
    };
    let update = hook(ctx, CancellationToken::new()).await.expect("update");
    let out_msgs = update.context.expect("context").messages;
    assert_eq!(out_msgs.len(), 3);
    assert_eq!(
        &out_msgs[..2],
        prefix.as_slice(),
        "Prefix [System, Assistant] must remain byte-identical: {out_msgs:?}"
    );
    match &out_msgs[2] {
        Message::User(u) => {
            let text = u.content.text();
            assert!(
                text.contains("<working_checklist>") && text.contains("active task"),
                "Tail fallback User must carry active checklist: {text}"
            );
        }
        other => panic!("Fallback MOIM User must be appended at tail, got {other:?}"),
    }

    let ctx_sys_only = mehh_agent::types::PrepareRequestContext {
        context: mehh_agent::types::AgentContext {
            messages: Arc::new(vec![sys.clone()]),
            tools: None,
        },
        model: faux_model(),
        thinking_level: None,
    };
    let update_sys_only = hook(ctx_sys_only, CancellationToken::new())
        .await
        .expect("update for [System]");
    let out_sys_only = update_sys_only.context.expect("context").messages;
    assert_eq!(out_sys_only.len(), 2);
    assert_eq!(out_sys_only[0], sys);
    assert!(
        matches!(&out_sys_only[1], Message::User(u) if u.content.text().contains("active task")),
        "Fallback MOIM User must follow System-only history at tail: {out_sys_only:?}"
    );
}

#[tokio::test]
async fn prepare_request_replaces_existing_moim_delta_on_same_tool_result() {
    let dir = crate::TempTestDir::new("moim_tr_dedup");
    std::fs::create_dir_all(dir.path().join(".mehh")).unwrap();
    let moim_path = dir.path().join(".mehh").join("MOIM.md");

    let session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );

    let todo_tool = crate::todo::TodoTool::new(session.todo_state.clone());
    let mut args = serde_json::Map::new();
    args.insert("action".to_string(), serde_json::json!("add"));
    args.insert("content".to_string(), serde_json::json!("Active task 1"));
    let todo_res = todo_tool
        .execute("tc_todo_1", args, CancellationToken::new(), None)
        .await
        .expect("todo add");
    let todo_tr = Message::ToolResult(mehh_ai::ToolResultMessage {
        tool_call_id: "tc_todo_1".to_string(),
        tool_name: "todo".to_string(),
        content: todo_res.content,
        details: todo_res.details,
        is_error: false,
        timestamp: now_ms(),
        duration_ms: None,
        usage: None,
    });

    let (user, _h, config) = session.prepare_prompt("start");
    let hook = config.prepare_request.expect("prepare hook");
    let ast = Message::Assistant(mehh_ai::faux_assistant_message("calling todo"));

    let extract_tr_text = |msg: &Message| -> String {
        match msg {
            Message::ToolResult(tr) => tr
                .content
                .iter()
                .filter_map(|b| match b {
                    mehh_ai::ToolResultContentBlock::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
            other => panic!("expected ToolResult, got {other:?}"),
        }
    };

    // 1. Mutate MOIM.md and run prepare_request against TodoTool's ToolResult:
    //    must replace its trailing generated <working_checklist> in-place with combined block.
    std::fs::write(&moim_path, "Goal B").unwrap();
    let base1 = vec![user.clone(), ast.clone(), todo_tr];
    let upd1 = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(base1.clone()),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await
    .expect("first MOIM delta update");
    let out1 = apply_test_request_update(base1, upd1);
    let text1 = extract_tr_text(out1.last().unwrap());
    assert_eq!(
        text1.matches("<working_checklist>").count(),
        1,
        "must not stack duplicate <working_checklist> blocks on same ToolResult: {text1}"
    );
    assert!(
        text1.contains("Active task 1"),
        "active TODOs must survive MOIM delta replacement: {text1}"
    );
    assert!(text1.contains("Goal B"), "updated MOIM.md missing: {text1}");

    // 2. Mutate MOIM.md again and re-run on the same updated ToolResult:
    //    must still collapse to 1 block with Goal C + active TODOs.
    std::fs::write(&moim_path, "Goal C").unwrap();
    let base2 = out1;
    let upd2 = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(base2.clone()),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await
    .expect("second MOIM delta update");
    let out2 = apply_test_request_update(base2, upd2);
    let text2 = extract_tr_text(out2.last().unwrap());
    assert_eq!(
        text2.matches("<working_checklist>").count(),
        1,
        "repeated MOIM edits must not stack blocks on same ToolResult: {text2}"
    );
    assert!(
        text2.contains("Active task 1"),
        "active TODOs must survive repeated MOIM delta updates: {text2}"
    );
    assert!(text2.contains("Goal C"), "latest MOIM.md missing: {text2}");
    assert!(!text2.contains("Goal B"), "stale MOIM.md must be replaced: {text2}");

    // 3. Literal user-pasted <working_checklist> on a ToolResult must be preserved intact.
    std::fs::write(&moim_path, "Goal D").unwrap();
    let literal_tr = Message::ToolResult(mehh_ai::ToolResultMessage {
        tool_call_id: "tc_read_lit".to_string(),
        tool_name: "read".to_string(),
        content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: "file snippet:\n<working_checklist>\nuser pasted example\n</working_checklist>"
                .to_string(),
            text_signature: None,
        })],
        details: None,
        is_error: false,
        timestamp: now_ms(),
        duration_ms: None,
        usage: None,
    });
    let base3 = vec![user.clone(), ast.clone(), literal_tr];
    let upd3 = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(base3.clone()),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await
    .expect("literal ToolResult must append MOIM delta after user-pasted tag");
    let out3 = apply_test_request_update(base3, upd3);
    let text3 = extract_tr_text(out3.last().unwrap());
    assert!(
        text3.contains("<working_checklist>\nuser pasted example\n</working_checklist>"),
        "literal user-pasted tag must not be overwritten: {text3}"
    );
    assert!(text3.contains("Goal D"), "MOIM delta must be appended: {text3}");

    // 4. Literal user-pasted block followed by a trailing generated block:
    //    only the trailing generated block is replaced; literal block stays untouched.
    std::fs::write(&moim_path, "Goal E").unwrap();
    let mixed_tr = Message::ToolResult(mehh_ai::ToolResultMessage {
        tool_call_id: "tc_mixed".to_string(),
        tool_name: "todo".to_string(),
        content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: "snippet:\n<working_checklist>\nuser pasted example\n</working_checklist>\n\n<working_checklist>\nActive tasks:\n[ ] #1 Active task 1 (pending)\n</working_checklist>".to_string(),
            text_signature: None,
        })],
        details: None,
        is_error: false,
        timestamp: now_ms(),
        duration_ms: None,
        usage: None,
    });
    let base4 = vec![user, ast, mixed_tr];
    let upd4 = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(base4.clone()),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await
    .expect("mixed literal+generated ToolResult must update generated block in-place");
    let out4 = apply_test_request_update(base4, upd4);
    let text4 = extract_tr_text(out4.last().unwrap());
    assert_eq!(
        text4.matches("<working_checklist>").count(),
        2,
        "expected 1 literal + 1 replaced generated block: {text4}"
    );
    assert!(
        text4.contains("<working_checklist>\nuser pasted example\n</working_checklist>"),
        "literal user-pasted tag must survive in-place replacement of trailing generated block: {text4}"
    );
    assert!(text4.contains("Active task 1"), "{text4}");
    assert!(text4.contains("Goal E"), "{text4}");
}

#[tokio::test]
async fn prepare_prompt_reuses_session_moim_file_cache_across_turns() {
    let dir = crate::TempTestDir::new("moim_session_cache");
    let mehh_dir = dir.path().join(".mehh");
    std::fs::create_dir_all(&mehh_dir).unwrap();
    let moim_path = mehh_dir.join("MOIM.md");
    std::fs::write(&moim_path, "Persistent Goal").unwrap();
    // Age MOIM.md strictly beyond MOIM_RACY_CLEAN_WINDOW (2s) so cached hits skip disk reads.
    let aged_mtime = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&moim_path)
        .unwrap()
        .set_modified(aged_mtime)
        .unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );

    let (user1, _h1, config1) = session.prepare_prompt("hi");
    let user1_text = match &user1 {
        Message::User(u) => u.content.text(),
        other => panic!("expected User, got {other:?}"),
    };
    assert!(
        user1_text.contains("Persistent Goal"),
        "turn 1 user prompt must include MOIM.md: {user1_text}"
    );
    assert_eq!(
        mehh_ai::lock_recover(&session.moim_file_cache).read_count,
        1,
        "prepare_prompt must populate session moim_file_cache with 1 read"
    );

    let hook1 = config1.prepare_request.expect("prepare hook");
    let upd1 = hook1(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(vec![user1.clone()]),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await;
    assert!(upd1.is_none());
    assert_eq!(
        mehh_ai::lock_recover(&session.moim_file_cache).read_count,
        1,
        "turn 1 prepare_request must reuse session moim_file_cache without a second disk read"
    );

    // Persist Turn 1 messages into session history so Turn 2 sees prior MOIM in history.
    let ast1 = Message::Assistant(mehh_ai::faux_assistant_message("a1"));
    session.session_mut().append_message(user1.clone()).unwrap();
    session.session_mut().append_message(ast1.clone()).unwrap();

    // Turn 2 with unchanged aged MOIM.md must also reuse the cached content.
    let (user2, _h2, config2) = session.prepare_prompt("turn 2");
    let hook2 = config2.prepare_request.expect("prepare hook 2");
    let upd2 = hook2(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(vec![user1, ast1, user2]),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await;
    assert!(upd2.is_none());
    assert_eq!(
        mehh_ai::lock_recover(&session.moim_file_cache).read_count,
        1,
        "turn 2 must keep reusing session moim_file_cache for unchanged aged MOIM.md"
    );

    // Mutating MOIM.md on disk invalidates the cache and triggers a fresh disk read.
    std::fs::write(&moim_path, "Updated Goal").unwrap();
    let (user3, _h3, _config3) = session.prepare_prompt("turn 3");
    let user3_text = match &user3 {
        Message::User(u) => u.content.text(),
        other => panic!("expected User, got {other:?}"),
    };
    assert!(
        user3_text.contains("Updated Goal"),
        "turn 3 user prompt must pick up mutated MOIM.md: {user3_text}"
    );
    assert_eq!(
        mehh_ai::lock_recover(&session.moim_file_cache).read_count,
        2,
        "mutated MOIM.md must increment read_count"
    );
}

#[test]
fn prepare_prompt_sets_session_id_and_cache_retention_on_stream_options() {
    let _env_lock = crate::ENV_MUTEX.blocking_lock();
    struct CacheEnvGuard(Option<std::ffi::OsString>);
    impl Drop for CacheEnvGuard {
        fn drop(&mut self) {
            // SAFETY: Held under crate::ENV_MUTEX.
            unsafe {
                match &self.0 {
                    Some(v) => std::env::set_var("MEHH_CACHE_RETENTION", v),
                    None => std::env::remove_var("MEHH_CACHE_RETENTION"),
                }
            }
        }
    }
    let _cache_guard = CacheEnvGuard(std::env::var_os("MEHH_CACHE_RETENTION"));
    // SAFETY: Held under crate::ENV_MUTEX.
    unsafe { std::env::remove_var("MEHH_CACHE_RETENTION"); }

    let dir = crate::TempTestDir::new("prepare_prompt_cache_opts");
    let session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            cache_retention: Some(mehh_ai::CacheRetention::Long),
            ..Default::default()
        },
        false,
    );

    let (_user, _history, config) = session.prepare_prompt("hello");
    assert_eq!(
        config.stream_options.session_id.as_deref(),
        Some(session.session().session_id())
    );
    assert_eq!(
        config.stream_options.cache_retention,
        Some(mehh_ai::CacheRetention::Long)
    );
    assert_eq!(
        tools::subagent_cache_retention(Some(mehh_ai::CacheRetention::Long)),
        Some(mehh_ai::CacheRetention::Short)
    );
    assert_eq!(
        tools::subagent_cache_retention(Some(mehh_ai::CacheRetention::None)),
        Some(mehh_ai::CacheRetention::None)
    );
    assert_eq!(
        tools::subagent_cache_retention(None),
        Some(mehh_ai::CacheRetention::Short)
    );
    // SAFETY: Held under crate::ENV_MUTEX.
    unsafe { std::env::set_var("MEHH_CACHE_RETENTION", "none"); }
    assert_eq!(
        tools::subagent_cache_retention(None),
        Some(mehh_ai::CacheRetention::None)
    );
}

#[tokio::test]
async fn multi_turn_prompts_preserve_exact_wire_prefix_across_todo_and_moim_updates() {
    let dir = crate::TempTestDir::new("moim_wire_prefix");
    std::fs::create_dir_all(dir.path().join(".mehh")).unwrap();
    std::fs::write(dir.path().join(".mehh").join("MOIM.md"), "Goal A").unwrap();

    let faux = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
            "tc_todo_1",
            "todo",
            serde_json::json!({ "action": "update", "id": 1, "status": "in_progress" }),
        )]),
        mehh_ai::faux_assistant_message("turn 1 done"),
        mehh_ai::faux_assistant_message("turn 2 done"),
        mehh_ai::faux_assistant_message("turn 3 done"),
        mehh_ai::faux_assistant_message("turn 4 done"),
    ]));

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        faux.clone(),
        SessionManager::in_memory(dir.path()),
        Settings {
            permission_mode: Some(crate::tool_inspection::PermissionMode::Auto),
            ..Default::default()
        },
        true,
    );
    session
        .todo_state
        .write()
        .await
        .add("Initial task".to_string());

    session.prompt("first prompt", None).await.unwrap();
    session.prompt("second prompt", None).await.unwrap();
    // Third prompt runs with identical checklist + MOIM.md state since second prompt.
    session.prompt("third prompt unchanged", None).await.unwrap();
    // Fourth prompt runs after adding a second task.
    session
        .todo_state
        .write()
        .await
        .add("Second task".to_string());
    session.prompt("fourth prompt", None).await.unwrap();

    let reqs = faux.recorded_requests();
    assert_eq!(reqs.len(), 5, "expected 5 provider calls across 4 prompts");

    for (idx, pair) in reqs.windows(2).enumerate() {
        let prev = &pair[0].context.messages;
        let next = &pair[1].context.messages;
        assert!(
            next.len() >= prev.len(),
            "request {} must not shrink below request {}: {} < {}",
            idx + 1,
            idx,
            next.len(),
            prev.len()
        );
        assert_eq!(
            &next[..prev.len()],
            prev.as_slice(),
            "request {} mutated prior wire prefix from request {}",
            idx + 1,
            idx
        );
    }

    let tool_msg_text = match reqs[1].context.messages.last().expect("tail ToolResult") {
        Message::ToolResult(tr) => tr
            .content
            .iter()
            .filter_map(|b| match b {
                mehh_ai::ToolResultContentBlock::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("expected ToolResult at reqs[1] tail, got {other:?}"),
    };
    assert!(
        tool_msg_text.contains("[/] #1 Initial task (in_progress)"),
        "ToolResult must carry updated checklist: {tool_msg_text}"
    );

    let third_tail = match reqs[3].context.messages.last().expect("third user") {
        Message::User(u) => u.content.text(),
        other => panic!("expected User at reqs[3] tail, got {other:?}"),
    };
    assert!(
        !third_tail.contains("<working_checklist>"),
        "unchanged turn should not duplicate <working_checklist>: {third_tail}"
    );

    let fourth_tail = match reqs[4].context.messages.last().expect("fourth user") {
        Message::User(u) => u.content.text(),
        other => panic!("expected User at reqs[4] tail, got {other:?}"),
    };
    assert!(
        fourth_tail.contains("[ ] #2 Second task (pending)"),
        "fourth user prompt must include updated checklist: {fourth_tail}"
    );
}

#[tokio::test]
async fn prepare_request_appends_moim_file_delta_at_tail_when_disk_changes() {
    let dir = crate::TempTestDir::new("moim_disk_delta");
    std::fs::create_dir_all(dir.path().join(".mehh")).unwrap();
    let moim_path = dir.path().join(".mehh").join("MOIM.md");
    std::fs::write(&moim_path, "Goal A").unwrap();

    let session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );

    let (user, _h, config) = session.prepare_prompt("start");
    let hook = config.prepare_request.expect("prepare hook");

    let mk_tr = |id: &str, text: &str| {
        Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: id.to_string(),
            tool_name: "read".to_string(),
            content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
                text: text.to_string(),
                text_signature: None,
            })],
            details: None,
            is_error: false,
            timestamp: now_ms(),
            duration_ms: None,
            usage: None,
        })
    };

    // Call 1: tail User gets checked & hash synced for "Goal A".
    let res1 = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(vec![user.clone()]),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await;
    let msgs_after_user = res1
        .and_then(|u| u.context.map(|c| Arc::unwrap_or_clone(c.messages)))
        .unwrap_or_else(|| vec![user.clone()]);

    // Same-length disk edit: "Goal A" -> "Goal B".
    std::fs::write(&moim_path, "Goal B").unwrap();
    let ast = Message::Assistant(mehh_ai::faux_assistant_message("a1"));
    let tr1 = mk_tr("t1", "ok");
    let base2 = vec![msgs_after_user[0].clone(), ast.clone(), tr1];
    let update2 = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(base2.clone()),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await
    .expect("disk change must trigger update on tail ToolResult");
    let out2 = apply_test_request_update(base2, update2);
    assert_eq!(
        out2[0], msgs_after_user[0],
        "historical user message must stay byte-identical on disk MOIM update"
    );
    let tr1_text = match out2.last().unwrap() {
        Message::ToolResult(tr) => match &tr.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        },
        other => panic!("expected ToolResult, got {other:?}"),
    };
    assert!(tr1_text.contains("Goal B"), "got: {tr1_text}");

    // Unchanged MOIM.md on next tool iteration: must not inject MOIM delta (only per-tool-call meter).
    let tr2 = mk_tr("t2", "ok2");
    let update3 = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(vec![out2[0].clone(), ast.clone(), tr2.clone()]),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await;
    if let Some(upd) = update3 {
        let out3 = apply_test_request_update(vec![out2[0].clone(), ast.clone(), tr2.clone()], upd);
        let text3 = match out3.last().unwrap() {
            Message::ToolResult(tr) => match &tr.content[0] {
                mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
                _ => panic!("expected text"),
            },
            other => panic!("expected ToolResult, got {other:?}"),
        };
        assert!(!text3.contains("Goal B"), "unchanged MOIM must not re-deliver Goal B: {text3}");
        assert!(!text3.contains("<working_checklist>"), "{text3}");
    }
    let update3_repeat = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(vec![out2[0].clone(), ast.clone(), tr2]),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await;
    assert!(update3_repeat.is_none(), "unchanged MOIM.md on same tool_call_id must return None");

    // Delete MOIM.md: resets hash to None without mutating prefix or emitting MOIM update.
    std::fs::remove_file(&moim_path).unwrap();
    let tr3 = mk_tr("t3", "ok3");
    let update4 = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(vec![out2[0].clone(), ast.clone(), tr3.clone()]),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await;
    if let Some(upd) = update4 {
        let out4 = apply_test_request_update(vec![out2[0].clone(), ast.clone(), tr3], upd);
        let text4 = match out4.last().unwrap() {
            Message::ToolResult(tr) => match &tr.content[0] {
                mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
                _ => panic!("expected text"),
            },
            other => panic!("expected ToolResult, got {other:?}"),
        };
        assert!(!text4.contains("<working_checklist>"), "deleted MOIM must not emit checklist: {text4}");
    }

    // Recreate MOIM.md with original "Goal A": delivers again because hash was reset.
    std::fs::write(&moim_path, "Goal A").unwrap();
    let tr4 = mk_tr("t4", "ok4");
    let base5 = vec![out2[0].clone(), ast, tr4];
    let update5 = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(base5.clone()),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await
    .expect("recreated MOIM.md must be delivered");
    let out5 = apply_test_request_update(base5, update5);
    let tr4_text = match out5.last().unwrap() {
        Message::ToolResult(tr) => match &tr.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        },
        other => panic!("expected ToolResult, got {other:?}"),
    };
    assert!(tr4_text.contains("Goal A"), "got: {tr4_text}");
}

#[tokio::test]
async fn same_length_moim_edit_across_turns_and_mid_loop_delta_persist_exact_wire_prefix() {
    let dir = crate::TempTestDir::new("moim_same_len_and_sync");
    std::fs::create_dir_all(dir.path().join(".mehh")).unwrap();
    let moim_path = dir.path().join(".mehh").join("MOIM.md");
    std::fs::write(&moim_path, "Goal A").unwrap();
    std::fs::write(dir.path().join("note.txt"), "hello").unwrap();

    let faux = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("t1"),
        mehh_ai::faux_assistant_message("t2"),
        mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
            "tc_read",
            "read",
            serde_json::json!({ "path": "note.txt" }),
        )]),
        mehh_ai::faux_assistant_message("t3 done"),
        mehh_ai::faux_assistant_message("t4 done"),
    ]));

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        faux.clone(),
        SessionManager::in_memory(dir.path()),
        Settings {
            permission_mode: Some(crate::tool_inspection::PermissionMode::Auto),
            ..Default::default()
        },
        true,
    );

    // Turn 1: initial Goal A.
    session.prompt("turn 1", None).await.unwrap();

    // Same-length disk edit ("Goal A" -> "Goal B") before Turn 2 must NOT be swallowed.
    std::fs::write(&moim_path, "Goal B").unwrap();
    session.prompt("turn 2", None).await.unwrap();

    // Turn 3: mutate MOIM.md to "Goal C" mid-loop right when read completes,
    // so prepare_request appends it to the tail ToolResult and agent_loop persists it.
    let moim_clone = moim_path.clone();
    let on_event: Arc<dyn Fn(mehh_agent::AgentEvent) + Send + Sync> = Arc::new(move |ev| {
        if matches!(
            ev,
            mehh_agent::AgentEvent::ToolExecutionEnd { ref tool_name, .. } if tool_name == "read"
        ) {
            std::fs::write(&moim_clone, "Goal C").unwrap();
        }
    });
    session.prompt("turn 3", Some(on_event)).await.unwrap();

    // Turn 4: persisted ToolResult must match wire bytes of reqs[3] exactly.
    session.prompt("turn 4", None).await.unwrap();

    let reqs = faux.recorded_requests();
    assert_eq!(reqs.len(), 5);

    let turn2_tail = match reqs[1].context.messages.last().unwrap() {
        Message::User(u) => u.content.text(),
        other => panic!("expected User, got {other:?}"),
    };
    assert!(
        turn2_tail.contains("Goal B"),
        "same-length MOIM edit before Turn 2 must be delivered: {turn2_tail}"
    );

    let turn3_tr_tail = match reqs[3].context.messages.last().unwrap() {
        Message::ToolResult(tr) => tr
            .content
            .iter()
            .filter_map(|b| match b {
                mehh_ai::ToolResultContentBlock::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("expected ToolResult, got {other:?}"),
    };
    assert!(
        turn3_tr_tail.contains("Goal C"),
        "mid-loop MOIM edit must appear on tail ToolResult: {turn3_tr_tail}"
    );

    for (idx, pair) in reqs.windows(2).enumerate() {
        let prev = &pair[0].context.messages;
        let next = &pair[1].context.messages;
        assert_eq!(
            &next[..prev.len()],
            prev.as_slice(),
            "request {} broke wire prefix from request {} (tail sync regression)",
            idx + 1,
            idx
        );
    }
}

#[tokio::test]
async fn w1_1d_turn_meter_injects_once_per_tool_call_before_trailing_moim() {
    let mut tr_msg = mehh_ai::ToolResultMessage {
        tool_call_id: "tc_moim".to_string(),
        tool_name: "read".to_string(),
        content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: "file body\n\n<working_checklist>\nActive tasks:\n[ ] #1 keep alive\n</working_checklist>".to_string(),
            text_signature: None,
        })],
        details: None,
        is_error: false,
        timestamp: now_ms(),
        duration_ms: None,
        usage: None,
    };
    super::super::prompt::insert_meter_before_trailing_moim(
        &mut tr_msg,
        "[meter: turn 1/50 | ctx 10% (2k/20k) | elapsed 0s | $0.00]",
    );
    let inserted = match &tr_msg.content[0] {
        mehh_ai::ToolResultContentBlock::Text(t) => t.text.as_str(),
        _ => panic!("expected text"),
    };
    assert!(inserted.contains("[meter: turn 1/50 |"), "{inserted}");
    assert!(
        !crate::todo::trailing_generated_moim_spans(inserted).is_empty(),
        "trailing <working_checklist> must remain trailing after meter insert: {inserted}"
    );

    let dir = crate::TempTestDir::new("w1_1d_meter_hook");
    let session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    let (user, _h, cfg) = session.prepare_prompt("run");
    let hook = cfg.prepare_request.expect("prepare_request hook");
    let ast = Message::Assistant(mehh_ai::faux_assistant_message("a1"));
    let tr = Message::ToolResult(mehh_ai::ToolResultMessage {
        tool_call_id: "tc_1".to_string(),
        tool_name: "read".to_string(),
        content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: "output".to_string(),
            text_signature: None,
        })],
        details: None,
        is_error: false,
        timestamp: now_ms(),
        duration_ms: None,
        usage: None,
    });

    let upd1 = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(vec![user.clone(), ast.clone(), tr.clone()]),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        tokio_util::sync::CancellationToken::new(),
    )
    .await
    .expect("first evaluation of tc_1 must inject meter via tail_replacement");
    let tail_text = match upd1.tail_replacement.expect("tail_replacement") {
        Message::ToolResult(t) => match &t.content[0] {
            mehh_ai::ToolResultContentBlock::Text(c) => c.text.clone(),
            _ => panic!("expected text"),
        },
        _ => panic!("expected ToolResult"),
    };
    assert!(tail_text.contains("[meter: turn "), "{tail_text}");

    // Second prepare_request call for the SAME tool_call_id must NOT re-inject.
    let upd2 = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(vec![user, ast, tr]),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        tokio_util::sync::CancellationToken::new(),
    )
    .await;
    assert!(upd2.is_none(), "same tool_call_id must not be metered twice");
}

#[tokio::test]
async fn w2_2b_context_prune_applies_in_memory_with_moim_and_meter_and_persists_on_finish() {
    let dir = crate::TempTestDir::new("w2_2b_cp_e2e");
    std::fs::create_dir_all(dir.path().join(".mehh")).unwrap();
    let moim_path = dir.path().join(".mehh").join("MOIM.md");

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );

    // Put an active todo so MOIM attaches on tail ToolResult.
    session
        .todo_state
        .write()
        .await
        .add("verify context_prune".to_string());

    let cp_tool = session
        .tools()
        .iter()
        .find(|t| t.name() == "context_prune")
        .expect("context_prune must be registered in default tools")
        .clone();

    let (user, _h, cfg) = session.prepare_prompt("run");
    let hook = cfg.prepare_request.expect("prepare_request hook");
    let before_hook = cfg.before_tool_call.expect("before_tool_call hook");

    let ast = Message::Assistant(mehh_ai::faux_assistant_message("step 1"));
    let big_tr = Message::ToolResult(mehh_ai::ToolResultMessage {
        tool_call_id: "tc_big".to_string(),
        tool_name: "bash".to_string(),
        content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: "verbose test log\n".repeat(40),
            text_signature: None,
        })],
        details: None,
        is_error: false,
        timestamp: now_ms(),
        duration_ms: None,
        usage: None,
    });
    let cp_tr = Message::ToolResult(mehh_ai::ToolResultMessage {
        tool_call_id: "tc_cp".to_string(),
        tool_name: "context_prune".to_string(),
        content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: "Queued 1 tool output".to_string(),
            text_signature: None,
        })],
        details: None,
        is_error: false,
        timestamp: now_ms(),
        duration_ms: None,
        usage: None,
    });

    // Request 1 populates live_tool_results (tc_big) and attaches initial MOIM + meter.
    let upd1 = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(vec![user.clone(), ast.clone(), big_tr.clone()]),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        tokio_util::sync::CancellationToken::new(),
    )
    .await;
    let big_tr_after_req1 = upd1
        .and_then(|u| u.tail_replacement)
        .unwrap_or_else(|| big_tr.clone());

    // Model calls context_prune(action="prune", targets=[tc_big]), and MOIM.md updates on disk
    // so Request 2 exercises BOTH update.context AND MOIM+meter tail composition together.
    std::fs::write(&moim_path, "Goal W2").unwrap();
    let cp_args = serde_json::json!({
        "action": "prune",
        "targets": [{ "tool_call_id": "tc_big", "summary": "40 lines passed" }]
    })
    .as_object()
    .unwrap()
    .clone();
    let allow = before_hook(
        mehh_agent::BeforeToolCallContext {
            assistant_message: mehh_ai::faux_assistant_message(""),
            tool_call: mehh_ai::ToolCall {
                id: "tc_cp".to_string(),
                name: "context_prune".to_string(),
                arguments: cp_args.clone(),
                arguments_error: None,
                thought_signature: None,
            },
            args: cp_args.clone(),
            context: mehh_agent::AgentContext {
                messages: Arc::new(vec![user.clone(), ast.clone(), big_tr_after_req1.clone()]),
                tools: None,
            },
        },
        tokio_util::sync::CancellationToken::new(),
    )
    .await;
    assert!(!allow.block);
    cp_tool
        .execute(
            "tc_cp",
            cp_args,
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

    // Request 2 must return update.context (with tc_big pruned IN MEMORY while preserving its checklist)
    // AND have new MOIM + [meter: ...] composed directly onto the tail message inside update.context.
    let upd2 = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(vec![user.clone(), ast.clone(), big_tr_after_req1, cp_tr.clone()]),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        tokio_util::sync::CancellationToken::new(),
    )
    .await
    .expect("prepare_request must emit AgentRequestUpdate when pending_in_memory applies");

    let ctx_msgs = upd2
        .context
        .expect("update.context must be Some when context_prune mutates messages")
        .messages;
    let Message::ToolResult(pruned_tr) = &ctx_msgs[2] else {
        panic!("expected pruned ToolResult at index 2");
    };
    let mehh_ai::ToolResultContentBlock::Text(pruned_txt) = &pruned_tr.content[0] else {
        panic!("expected text");
    };
    assert!(pruned_txt.text.starts_with("[pruned by context_prune: 40 lines passed]"));

    let Message::ToolResult(tail_tr) = ctx_msgs.last().unwrap() else {
        panic!("expected tail ToolResult");
    };
    let mehh_ai::ToolResultContentBlock::Text(tail_txt) = &tail_tr.content[0] else {
        panic!("expected text");
    };
    assert!(tail_txt.text.contains("[meter: turn "), "meter missing from update.context tail: {}", tail_txt.text);
    assert!(tail_txt.text.contains("Goal W2"), "MOIM missing from update.context tail: {}", tail_txt.text);
    assert!(tail_txt.text.contains("<working_checklist>"), "MOIM block missing from update.context tail: {}", tail_txt.text);

    // Persisting the turn commits a ContextEdit for tc_big, records savings, and clears pending queues.
    session
        .finish_prompt_async(&[user, ast, big_tr, cp_tr])
        .await
        .unwrap();
    let has_ce = session.session().entries().iter().any(|e| {
        matches!(&e.kind, SessionEntryKind::ContextEdit { replacement: Some(r), .. }
            if r.content.to_tool_result_content().iter().any(|b| match b {
                mehh_ai::ToolResultContentBlock::Text(t) => t.text.contains("[pruned by context_prune: 40 lines passed]"),
                _ => false,
            }))
    });
    assert!(has_ce, "finish_prompt_async must persist batched ContextEdit for pruned tool result");
    assert!(session.context_savings_snapshot().saved_bytes() > 0);
    {
        let guard = mehh_ai::lock_recover(&session.context_prune_state);
        assert!(guard.pending_in_memory.is_empty());
        assert!(guard.pending_to_persist.is_empty());
    }

    // Abort / Case A overflow cleanup clears pending queues before persistence.
    cp_tool
        .execute(
            "tc_cp2",
            serde_json::json!({
                "action": "prune",
                "targets": [{ "tool_call_id": "tc_big", "summary": "abort test" }]
            })
            .as_object()
            .unwrap()
            .clone(),
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    session.clear_pending_context_prunes();
    {
        let guard = mehh_ai::lock_recover(&session.context_prune_state);
        assert!(guard.pending_in_memory.is_empty());
        assert!(guard.pending_to_persist.is_empty());
    }

    // Switching sessions clears ContextPruneState + ContextSavingsStats.
    session.on_session_switched();
    assert_eq!(session.context_savings_snapshot(), crate::ContextSavingsStats::default());
    assert!(mehh_ai::lock_recover(&session.context_prune_state).live_tool_results.is_empty());
}

#[tokio::test]
async fn oversized_kept_tool_result_preserves_trailing_moim_and_records_savings() {
    let dir = crate::TempTestDir::new("kept_moim_savings");
    let mut model = faux_model();
    model.context_window = 2_000;

    let mut sm = SessionManager::in_memory(dir.path());
    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text("check oversized output".to_string()),
        timestamp: now_ms(),
    }))
    .unwrap();
    let mut ast_msg = mehh_ai::faux_assistant_message("reading");
    ast_msg
        .content
        .push(mehh_ai::AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
            id: "c1".to_string(),
            name: "read".to_string(),
            arguments: [("path".to_string(), serde_json::json!("big.log"))]
                .into_iter()
                .collect(),
            arguments_error: None,
            thought_signature: None,
        }));
    sm.append_message(Message::Assistant(ast_msg)).unwrap();
    let checklist = (1..=8)
        .map(|i| format!("- [ ] active task item {i} with enough detail to exceed tail bytes cleanly"))
        .collect::<Vec<_>>()
        .join("\n");
    let payload = format!(
        "HEAD\n{}\nTAIL\n\n<working_checklist>\n{checklist}\n</working_checklist>",
        "é".repeat(3_000)
    );
    sm.append_message(Message::ToolResult(mehh_ai::ToolResultMessage {
        tool_call_id: "c1".to_string(),
        tool_name: "read".to_string(),
        content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: payload,
            text_signature: None,
        })],
        details: None,
        is_error: false,
        duration_ms: None,
        usage: None,
        timestamp: now_ms(),
    }))
    .unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model,
        Arc::new(FauxProvider::new()),
        sm,
        Settings::default(),
        false,
    );

    let applied = session
        .truncate_oversized_kept_tool_results_async()
        .await
        .unwrap();
    assert!(applied, "oversized kept ToolResult should be truncated");
    let ctx_msgs = session.session().build_context_messages();
    let tr_text = match ctx_msgs.last().unwrap() {
        Message::ToolResult(tr) => match &tr.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            other => panic!("expected text, got {other:?}"),
        },
        other => panic!("expected ToolResult, got {other:?}"),
    };
    assert!(
        tr_text.contains(&format!("<working_checklist>\n{checklist}\n</working_checklist>")),
        "trailing MOIM checklist (> tail_bytes) must be preserved: {tr_text}"
    );
    assert!(
        tr_text.contains("during overflow recovery"),
        "overflow recovery notice must be preserved: {tr_text}"
    );
    assert!(
        session.context_savings_snapshot().saved_bytes() > 0,
        "overflow kept ToolResult truncation must record context_savings"
    );
}

