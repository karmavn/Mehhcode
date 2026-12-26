use mehh_agent::AgentTool;
use mehh_ai::{faux_model, StopReason, ThinkingLevel, UserContent, UserMessage};

use super::*;
use crate::SessionEntryKind;

#[test]
fn test_queues_and_abort() {
    let temp_dir =
        std::env::temp_dir().join(format!("agent_session_q_{}", uuid::Uuid::now_v7()));
    let session_mgr = SessionManager::in_memory(&temp_dir);
    let session = AgentSession::new(
        temp_dir.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        session_mgr,
        Settings::default(),
    );

    assert_eq!(session.pending_steering_count(), 0);
    assert_eq!(session.pending_follow_up_count(), 0);
    assert!(!session.is_active());

    session.steer("Steer prompt");
    session.follow_up("Follow-up prompt");
    assert_eq!(session.pending_steering_count(), 1);
    assert_eq!(session.pending_follow_up_count(), 1);

    session.clear_queues();
    assert_eq!(session.pending_steering_count(), 0);
    assert_eq!(session.pending_follow_up_count(), 0);

    // Test cancel slot
    let cancel = CancellationToken::new();
    *session.active_cancel_slot().lock().unwrap() = Some(cancel.clone());
    assert!(session.is_active());
    assert!(session.abort());
    assert!(!session.is_active());
    assert!(cancel.is_cancelled());
    assert!(!session.abort());

    let _ = std::fs::remove_dir_all(temp_dir);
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

#[test]
fn test_default_provider_routing() {
    let mut model = faux_model();
    model.api = "mistral-conversations".to_string();
    model.provider = "mistral".to_string();
    let _prov = AgentSession::default_provider_for_model(&model);

    model.api = "azure-openai-responses".to_string();
    model.provider = "azure-openai".to_string();
    let _prov = AgentSession::default_provider_for_model(&model);

    model.api = "bedrock-converse-stream".to_string();
    model.provider = "amazon-bedrock".to_string();
    let _prov = AgentSession::default_provider_for_model(&model);

    model.api = "google-vertex".to_string();
    model.provider = "google-vertex".to_string();
    let _prov = AgentSession::default_provider_for_model(&model);

    model.api = "anthropic-messages".to_string();
    model.provider = "anthropic".to_string();
    let _prov = AgentSession::default_provider_for_model(&model);

    model.api = "openai-responses".to_string();
    model.provider = "openai".to_string();
    let _prov = AgentSession::default_provider_for_model(&model);

    model.api = "faux".to_string();
    model.provider = "faux".to_string();
    let _prov = AgentSession::default_provider_for_model(&model);
}

#[test]
fn test_set_model_clears_api_key_on_provider_switch_and_preserves_custom_prompt() {
    let dir = std::env::temp_dir().join(format!("agent_session_key_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();

    let mut anth = faux_model();
    anth.provider = "anthropic".to_string();
    anth.api = "anthropic-messages".to_string();

    let mut session = AgentSession::new_with_trust(
        dir.clone(),
        anth.clone(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&dir),
        Settings::default(),
        false,
    );
    session.set_custom_system_prompt(
        Some("Para 1.\n\nPara 2.".to_string()),
        Some("Tail rule.".to_string()),
    );
    session.set_api_key(Some("sk-ant-secret".to_string()));
    session.enable_mcp_tools(Vec::new());
    assert!(session.system_prompt.contains("Para 1.\n\nPara 2."));
    assert!(session.system_prompt.contains("Tail rule."));

    // Same provider preserves key
    let mut anth2 = anth;
    anth2.id = "claude-opus-4-5".to_string();
    session.set_model(anth2, Arc::new(FauxProvider::new()));
    assert_eq!(session.api_key.as_deref(), Some("sk-ant-secret"));

    // Different provider clears key so Anthropic key cannot leak as OpenAI bearer token
    let mut openai = faux_model();
    openai.provider = "openai".to_string();
    openai.api = "openai-completions".to_string();
    session.set_model(openai, Arc::new(FauxProvider::new()));
    assert!(session.api_key.is_none());

    let _ = std::fs::remove_dir_all(dir);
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
async fn test_agent_session_reload_picks_up_new_skill_and_prompt_template_from_disk() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let temp_dir =
        std::env::temp_dir().join(format!("agent_session_reload_{}", uuid::Uuid::now_v7()));
    let home = temp_dir.join("home");
    let ws = temp_dir.join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    let _home_guard = crate::HomeGuard::enter(&home, &_env_lock);

    let mut session = AgentSession::new_with_trust(
        ws.clone(),
        faux_model(),
        Arc::new(mehh_ai::FauxProvider::default()),
        SessionManager::in_memory(&ws),
        Settings::default(),
        true,
    );

    assert!(session.skills.is_empty());
    assert!(session.prompt_templates.is_empty());

    // Create a new skill on disk
    let skill_dir = ws.join(".agents").join("skills").join("calc");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: calc\ndescription: Calculates math\n---\nCalc instructions\n",
    )
    .unwrap();

    // Create a prompt template on disk
    let template_dir = ws.join(".mehh").join("prompts");
    std::fs::create_dir_all(&template_dir).unwrap();
    std::fs::write(template_dir.join("review.md"), "Please review this code.").unwrap();

    session.reload().unwrap();

    assert_eq!(session.skills.len(), 1);
    assert_eq!(session.skills[0].name, "calc");
    assert_eq!(session.prompt_templates.len(), 1);
    assert_eq!(session.prompt_templates[0].name, "review");
    assert!(session.system_prompt.contains("calc"));

    drop(_home_guard);
    let _ = std::fs::remove_dir_all(temp_dir);
}

#[derive(Debug)]
struct MockTool {
    name: String,
}

#[async_trait::async_trait]
impl AgentTool for MockTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        "mock"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
    async fn execute(
        &self,
        _call_id: &str,
        _params: serde_json::Map<String, serde_json::Value>,
        _cancel: CancellationToken,
        _on_update: Option<mehh_agent::AgentToolUpdateCallback>,
    ) -> Result<mehh_agent::AgentToolResult, String> {
        Ok(mehh_agent::AgentToolResult::text("ok"))
    }
}

#[test]
fn test_sync_mcp_tools_preserves_catalog_handle() {
    let temp_dir =
        std::env::temp_dir().join(format!("agent_session_sync_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&temp_dir).unwrap();

    let mut session = AgentSession::new_with_trust(
        temp_dir.clone(),
        faux_model(),
        Arc::new(mehh_ai::FauxProvider::default()),
        SessionManager::in_memory(&temp_dir),
        Settings::default(),
        true,
    );

    // 2. Deferred catalog preservation (> 20 tools)
    let dummy_tools: Vec<Arc<dyn AgentTool>> = (0..25)
        .map(|i| {
            Arc::new(MockTool {
                name: format!("mcp__srv__tool_{i}"),
            }) as Arc<dyn AgentTool>
        })
        .collect();
    session.sync_mcp_tools(dummy_tools);
    let orig_catalog = session.deferred_catalog().expect("catalog must be set");

    let updated_tools: Vec<Arc<dyn AgentTool>> = (0..22)
        .map(|i| {
            Arc::new(MockTool {
                name: format!("mcp__srv__tool_{i}"),
            }) as Arc<dyn AgentTool>
        })
        .collect();
    session.sync_mcp_tools(updated_tools);
    let synced_catalog = session.deferred_catalog().expect("catalog still set");
    assert!(Arc::ptr_eq(&orig_catalog, &synced_catalog));

    let _ = std::fs::remove_dir_all(temp_dir);
}

fn apply_test_request_update(
    mut messages: Vec<Message>,
    update: mehh_agent::types::AgentRequestUpdate,
) -> Vec<Message> {
    if let Some(ctx) = update.context {
        return Arc::unwrap_or_clone(ctx.messages);
    }
    if let Some(tail) = update.tail_replacement {
        if let Some(last) = messages.last_mut() {
            *last = tail;
        }
    }
    messages
}

#[tokio::test]
async fn prepare_request_replaces_moim_block_instead_of_appending() {
    let dir = std::env::temp_dir().join(format!("agent_session_moim_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let session = AgentSession::new_with_trust(
        dir.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&dir),
        Settings::default(),
        false,
    );
    session
        .todo_state
        .write()
        .await
        .add("first task".to_string());

    let (user, _history, config) = session.prepare_prompt("hello");
    let hook = config.prepare_request.expect("prepare hook");
    let mut messages = vec![user];
    // Unchanged Turn 0 must short-circuit with None (avoiding unnecessary history clones).
    let noop = hook(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(messages.clone()),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await;
    assert!(
        noop.is_none(),
        "unchanged checklist must return None without cloning messages"
    );

    // Updating todo state must replace the trailing block in place rather than appending.
    for task in ["second task", "third task"] {
        session.todo_state.write().await.add(task.to_string());
        let ctx = mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(messages.clone()),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        };
        let update = hook(ctx, CancellationToken::new()).await.expect("update");
        messages = apply_test_request_update(messages, update);
    }
    let text = match messages.last().expect("user message") {
        Message::User(u) => match &u.content {
            UserContent::Text(t) => t.clone(),
            _ => panic!("expected text content"),
        },
        _ => panic!("expected user message"),
    };
    assert_eq!(
        text.matches("<working_checklist>").count(),
        1,
        "moim block duplicated across turns: {text}"
    );
    assert!(text.contains("third task"), "latest task missing: {text}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn cross_provider_worker_uses_worker_key_at_turn_zero() {
    let dir =
        std::env::temp_dir().join(format!("agent_session_worker_key_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let session = AgentSession::new_with_trust(
        dir.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&dir),
        Settings::default(),
        false,
    );
    let (manager, lead_key, worker_provider) = {
        let mut mgr = session.lead_worker.lock().unwrap();
        let mut worker = faux_model();
        worker.provider = "openai".to_string();
        mgr.worker_model = Some(worker);
        mgr.set_worker_api_key(Some("worker-value".to_string()));
        mgr.set_lead_api_key(Some("lead-value".to_string()));
        (mgr.clone(), mgr.lead_api_key.clone(), "openai".to_string())
    };
    assert_eq!(
        manager.active_api_key().as_deref(),
        lead_key.as_deref(),
        "turn zero active key is the lead key"
    );
    assert_eq!(
        super::subagent_api_key(&manager, &lead_key, &worker_provider, "anthropic").as_deref(),
        Some("worker-value"),
        "worker tool must never receive the lead key"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn sync_thinking_for_model_handles_reasoning_non_reasoning_and_explicit_off() {
    let dir = crate::TempTestDir::new("sync_thinking_for_model");
    let reg = crate::models_config::ModelRegistry::builtin_only();
    let claude = reg.resolve("anthropic", Some("claude-sonnet-5-5")).unwrap();
    let mut o3 = claude.clone();
    o3.id = "o3".to_string();
    o3.provider = "openai".to_string();
    o3.api = "openai-responses".to_string();
    o3.reasoning = true;
    let mut gpt41 = o3.clone();
    gpt41.id = "gpt-4.1".to_string();
    gpt41.reasoning = false;

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        claude.clone(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    assert_eq!(session.thinking_level(), None);

    // Switching to reasoning model without explicit Off activates Medium default
    session.sync_thinking_for_model(true);
    assert_eq!(session.thinking_level(), Some(ThinkingLevel::Medium));

    // Switching to non-reasoning model clears active level
    session.set_model(gpt41, Arc::new(FauxProvider::new()));
    session.sync_thinking_for_model(true);
    assert_eq!(session.thinking_level(), None);

    // Switching back restores Medium when user did not explicitly turn thinking off
    session.set_model(claude.clone(), Arc::new(FauxProvider::new()));
    session.sync_thinking_for_model(true);
    assert_eq!(session.thinking_level(), Some(ThinkingLevel::Medium));

    // Explicit Off persists across disable-capable models (Claude), clamps to Medium on o3
    session.set_thinking_level_explicit(ThinkingLevel::Off);
    assert_eq!(session.thinking_level(), None);
    session.sync_thinking_for_model(true);
    assert_eq!(session.thinking_level(), None);

    session.set_model(o3, Arc::new(FauxProvider::new()));
    session.sync_thinking_for_model(true);
    assert_eq!(session.thinking_level(), Some(ThinkingLevel::Medium));
}

#[test]
fn set_model_updates_lead_worker_state() {
    let dir =
        std::env::temp_dir().join(format!("agent_session_lead_model_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut session = AgentSession::new_with_trust(
        dir.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&dir),
        Settings::default(),
        false,
    );
    let mut next = faux_model();
    next.id = "next-lead".to_string();
    let next_provider: Arc<dyn LlmProvider> = Arc::new(FauxProvider::new());
    session.set_model(next.clone(), next_provider.clone());
    let lw = session.lead_worker.lock().unwrap();
    assert_eq!(lw.lead_model.id, "next-lead");
    assert!(Arc::ptr_eq(&lw.lead_provider, &next_provider));
    drop(lw);

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn after_tool_call_records_lead_worker_outcome() {
    let dir =
        std::env::temp_dir().join(format!("agent_session_outcome_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let session = AgentSession::new_with_trust(
        dir.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&dir),
        Settings::default(),
        false,
    );
    let (_user, _history, config) = session.prepare_prompt("hello");
    let hook = config.after_tool_call.expect("after tool hook");
    let ctx = mehh_agent::types::AfterToolCallContext {
        assistant_message: mehh_ai::faux_assistant_message(""),
        tool_call: mehh_ai::ToolCall {
            id: "tc1".to_string(),
            name: "tool".to_string(),
            arguments: serde_json::Map::new(),
            arguments_error: None,
            thought_signature: None,
        },
        args: serde_json::Map::new(),
        result: mehh_agent::AgentToolResult::text("failed"),
        is_error: true,
        duration_ms: Some(5),
        context: mehh_agent::types::AgentContext {
            messages: Arc::new(Vec::new()),
            tools: None,
        },
    };
    hook(ctx, CancellationToken::new()).await;
    assert_eq!(
        session.lead_worker.lock().unwrap().consecutive_tool_errors,
        1
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn zero_lead_turns_starts_on_worker_model() {
    let dir =
        std::env::temp_dir().join(format!("agent_session_zero_lead_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let session = AgentSession::new_with_trust(
        dir.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&dir),
        Settings::default(),
        false,
    );
    {
        let mut mgr = session.lead_worker.lock().unwrap();
        let mut worker = faux_model();
        worker.id = "worker-first".to_string();
        mgr.worker_model = Some(worker);
        mgr.worker_provider = Some(Arc::new(FauxProvider::new()));
        mgr.lead_turns = 0;
        mgr.set_worker_api_key(Some("worker-value".to_string()));
    }
    let (_user, _history, config) = session.prepare_prompt("hello");
    assert_eq!(config.model.id, "worker-first");
    assert_eq!(
        config.stream_options.api_key.as_deref(),
        Some("worker-value")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn subagent_child_tools_survive_approval_and_api_key_refresh() {
    let dir = std::env::temp_dir()
        .join(format!("agent_session_subagent_refresh_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut session = AgentSession::new_with_trust(
        dir.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&dir),
        Settings::default(),
        false,
    );
    session.set_tools(Vec::new());
    session.set_subagent_with_child_tools(vec![Arc::new(MockTool {
        name: "read".to_string(),
    })]);

    session.set_approval_handler(None);
    session.set_api_key(Some("updated-key".to_string()));

    let parent_names: Vec<&str> = session.tools().iter().map(|t| t.name()).collect();
    assert_eq!(parent_names, vec!["subagent"]);
    let child_names: Option<Vec<&str>> = session
        .subagent_child_tools
        .as_ref()
        .map(|tools| tools.iter().map(|t| t.name()).collect());
    assert_eq!(child_names, Some(vec!["read"]));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn test_agent_session_applies_web_settings() {
    let dir = std::env::temp_dir()
        .join(format!("agent_session_web_cfg_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();

    let default_session = AgentSession::new_with_trust(
        dir.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&dir),
        Settings::default(),
        false,
    );
    assert!(default_session.tools().iter().any(|t| t.name() == "web_search"));
    assert!(default_session.tools().iter().any(|t| t.name() == "web_fetch"));
    assert!(default_session.tools().iter().any(|t| t.name() == "web_research"));

    let disabled_web = AgentSession::new_with_trust(
        dir.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&dir),
        Settings {
            web: Some(crate::settings::WebSettings {
                enabled: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        },
        false,
    );
    assert!(!disabled_web.tools().iter().any(|t| t.name() == "web_search"));
    assert!(!disabled_web.tools().iter().any(|t| t.name() == "web_fetch"));
    assert!(!disabled_web.tools().iter().any(|t| t.name() == "web_research"));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn thinking_normalization_prevents_invalid_off_and_non_reasoning_leak() {
    let dir = crate::TempTestDir::new("thinking_norm");
    let reg = crate::models_config::ModelRegistry::builtin_only();
    let claude = reg.resolve("anthropic", Some("claude-sonnet-5-5")).unwrap();
    let mut gemini_pro = claude.clone();
    gemini_pro.id = "o3".to_string();
    gemini_pro.provider = "openai".to_string();
    gemini_pro.api = "openai-responses".to_string();
    gemini_pro.reasoning = true;
    let gpt4o = reg.resolve("openai", Some("gpt-4.1")).unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        gemini_pro.clone(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );

    // Always-on reasoning model (can_disable == false) must clamp Off/None to Medium
    session.set_thinking_level_explicit(ThinkingLevel::Off);
    assert_eq!(session.thinking_level(), Some(ThinkingLevel::Medium));
    let (_u, _h, cfg) = session.prepare_prompt("hi");
    assert_eq!(cfg.stream_options.reasoning, Some(ThinkingLevel::Medium));

    // RPC clear (`None`) on always-on model must also stay Medium
    session.set_thinking_level(None);
    let (_u, _h, cfg) = session.prepare_prompt("hi");
    assert_eq!(cfg.stream_options.reasoning, Some(ThinkingLevel::Medium));

    // RPC clear (`None`) on disable-capable model (`claude`) must send explicit Off
    session.set_model(claude.clone(), Arc::new(FauxProvider::new()));
    session.set_thinking_level(None);
    assert_eq!(session.thinking_level(), None);
    let (_u, _h, cfg) = session.prepare_prompt("hi");
    assert_eq!(cfg.stream_options.reasoning, Some(ThinkingLevel::Off));

    // Non-reasoning model (`gpt-4o`) must strip stale/requested reasoning levels
    session.set_model(gpt4o.clone(), Arc::new(FauxProvider::new()));
    session.set_thinking_level(Some(ThinkingLevel::High));
    assert_eq!(session.thinking_level(), None);
    let (_u, _h, cfg) = session.prepare_prompt("hi");
    assert_eq!(cfg.stream_options.reasoning, None);

    // Lead/worker mode switching to non-reasoning worker must normalize per effective model
    session.set_model(claude, Arc::new(FauxProvider::new()));
    session.set_thinking_level(Some(ThinkingLevel::High));
    {
        let mut mgr = session.lead_worker.lock().unwrap();
        mgr.worker_model = Some(gpt4o);
        mgr.worker_provider = Some(Arc::new(FauxProvider::new()));
        mgr.lead_turns = 0;
    }
    let (_u, _h, cfg) = session.prepare_prompt("hi");
    assert_eq!(cfg.model.id, "gpt-4.1");
    assert_eq!(cfg.stream_options.reasoning, None);
}

#[test]
fn cycle_model_syncs_thinking_level() {
    let dir = crate::TempTestDir::new("cycle_model_thinking");
    let reg = crate::models_config::ModelRegistry::builtin_only();
    let claude = reg.resolve("anthropic", Some("claude-sonnet-5-5")).unwrap();
    let gpt4o = reg.resolve("openai", Some("gpt-4.1")).unwrap();
    let mut o3 = gpt4o.clone();
    o3.id = "o3".to_string();
    o3.reasoning = true;

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        claude.clone(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    session.set_scoped_models(vec![claude, gpt4o, o3]);
    session.sync_thinking_for_model(true);
    assert_eq!(session.thinking_level(), Some(ThinkingLevel::Medium));

    // claude -> gpt-4o (non-reasoning): must clear thinking_level
    let next = session.cycle_model().unwrap().unwrap();
    assert_eq!(next.id, "gpt-4.1");
    assert_eq!(session.thinking_level(), None);

    // gpt-4o -> o3 (always-on reasoning): must restore Medium
    let next = session.cycle_model().unwrap().unwrap();
    assert_eq!(next.id, "o3");
    assert_eq!(session.thinking_level(), Some(ThinkingLevel::Medium));
}

#[tokio::test]
async fn prepare_next_turn_normalizes_thinking_across_lead_and_worker_transitions() {
    let dir = crate::TempTestDir::new("prepare_next_turn_thinking");
    let reg = crate::models_config::ModelRegistry::builtin_only();
    let claude = reg.resolve("anthropic", Some("claude-sonnet-5-5")).unwrap();
    let gpt4o = reg.resolve("openai", Some("gpt-4.1")).unwrap();
    let mut o3 = gpt4o.clone();
    o3.id = "o3".to_string();
    o3.reasoning = true;

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        claude.clone(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    session.set_thinking_level(Some(ThinkingLevel::High));
    {
        let mut mgr = session.lead_worker.lock().unwrap();
        mgr.worker_model = Some(gpt4o);
        mgr.worker_provider = Some(Arc::new(FauxProvider::new()));
        mgr.lead_turns = 1;
    }
    let (_u, _h, cfg) = session.prepare_prompt("hi");
    let hook = cfg.prepare_next_turn.expect("prepare_next_turn hook");
    let mut assistant_msg = mehh_ai::AssistantMessage::empty_for_model(&claude);
    assistant_msg
        .content
        .push(mehh_ai::AssistantContentBlock::Text(mehh_ai::TextContent {
            text: "working".into(),
            text_signature: None,
        }));
    let update = hook(
        mehh_agent::AgentTurnContext {
            turn_index: 1,
            messages: Arc::new(Vec::new()),
            assistant_message: assistant_msg.clone(),
            tool_results: Vec::new(),
        },
        CancellationToken::new(),
    )
    .await
    .expect("turn 1 should switch from claude lead to gpt-4o worker");
    assert_eq!(update.model.as_ref().unwrap().id, "gpt-4.1");
    assert_eq!(
        update.thinking_level,
        Some(None),
        "switching to non-reasoning worker must explicitly clear thinking_level"
    );

    // Explicit Off on Claude lead switching to always-on o3 worker must clamp to Medium.
    session.set_thinking_level_explicit(ThinkingLevel::Off);
    {
        let mut mgr = session.lead_worker.lock().unwrap();
        mgr.reset_for_new_prompt();
        mgr.worker_model = Some(o3);
        mgr.worker_provider = Some(Arc::new(FauxProvider::new()));
        mgr.lead_turns = 1;
    }
    let (_u2, _h2, cfg2) = session.prepare_prompt("hi");
    let hook2 = cfg2.prepare_next_turn.expect("prepare_next_turn hook");
    let update2 = hook2(
        mehh_agent::AgentTurnContext {
            turn_index: 1,
            messages: Arc::new(Vec::new()),
            assistant_message: assistant_msg,
            tool_results: Vec::new(),
        },
        CancellationToken::new(),
    )
    .await
    .expect("turn 1 should switch from claude lead to o3 worker");
    assert_eq!(update2.model.as_ref().unwrap().id, "o3");
    assert_eq!(
        update2.thinking_level,
        Some(Some(ThinkingLevel::Medium)),
        "switching with explicit Off to always-on o3 worker must send Medium"
    );
}

#[test]
fn clear_provider_api_keys_clears_matching_lead_and_worker_keys() {
    let dir = crate::TempTestDir::new("clear_prov_keys");
    let reg = crate::models_config::ModelRegistry::builtin_only();
    let claude = reg.resolve("anthropic", Some("claude-sonnet-5-5")).unwrap();
    let gpt4o = reg.resolve("openai", Some("gpt-4.1")).unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        claude,
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    session.set_explicit_api_key(Some("sk-ant".into()));
    {
        let mut mgr = session.lead_worker.lock().unwrap();
        mgr.worker_model = Some(gpt4o);
        mgr.worker_provider = Some(Arc::new(FauxProvider::new()));
        mgr.set_worker_api_key(Some("sk-openai".into()));
    }

    assert!(!session.clear_provider_api_keys("google"));
    assert_eq!(session.api_key.as_deref(), Some("sk-ant"));

    assert!(session.clear_provider_api_keys("openai"));
    assert_eq!(session.api_key.as_deref(), Some("sk-ant"));
    assert!(session.lead_worker.lock().unwrap().worker_api_key.is_none());

    assert!(session.clear_provider_api_keys("anthropic"));
    assert!(session.api_key.is_none());
    assert!(!session.has_explicit_api_key());
    assert!(session.lead_worker.lock().unwrap().lead_api_key.is_none());
}

#[tokio::test]
async fn ensure_api_key_refreshes_worker_key_and_same_provider_fallback_works() {
    let dir = crate::TempTestDir::new("ensure_worker_key");
    let auth_file = dir.path().join("auth.json");
    crate::auth::save_credential(
        "anthropic",
        &mehh_ai::StoredCredential::ApiKey {
            key: Some("sk-ant-fresh".into()),
            env: None,
        },
        Some(&auth_file),
    )
    .unwrap();
    crate::auth::save_credential(
        "openai",
        &mehh_ai::StoredCredential::ApiKey {
            key: Some("sk-openai-fresh".into()),
            env: None,
        },
        Some(&auth_file),
    )
    .unwrap();

    let reg = crate::models_config::ModelRegistry::builtin_only();
    let claude = reg.resolve("anthropic", Some("claude-sonnet-5-5")).unwrap();
    let mut haiku = claude.clone();
    haiku.id = "claude-haiku-4-5".to_string();
    let gpt4o = reg.resolve("openai", Some("gpt-4.1")).unwrap();

    // Cross-provider worker gets its own key refreshed
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        claude.clone(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    {
        let mut mgr = session.lead_worker.lock().unwrap();
        mgr.worker_model = Some(gpt4o);
        mgr.worker_provider = Some(Arc::new(FauxProvider::new()));
        mgr.lead_turns = 0;
    }
    session.ensure_api_key(Some(&auth_file)).await.unwrap();
    assert_eq!(session.api_key.as_deref(), Some("sk-ant-fresh"));
    assert_eq!(
        session.lead_worker.lock().unwrap().worker_api_key.as_deref(),
        Some("sk-openai-fresh")
    );

    // Same-provider worker falls back to lead key at turn zero when worker_api_key is None
    {
        let mut mgr = session.lead_worker.lock().unwrap();
        mgr.worker_model = Some(haiku);
        mgr.worker_provider = Some(Arc::new(FauxProvider::new()));
        mgr.set_worker_api_key(None);
        mgr.lead_turns = 0;
    }
    let (_u, _h, cfg) = session.prepare_prompt("hi");
    assert_eq!(cfg.stream_options.api_key.as_deref(), Some("sk-ant-fresh"));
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
async fn reload_resyncs_permissions_and_fails_closed_on_corrupt_settings() {
    let dir = crate::TempTestDir::new("reload_sync");
    let mehh_dir = dir.path().join(".mehh");
    std::fs::create_dir_all(&mehh_dir).unwrap();
    std::fs::write(mehh_dir.join("settings.json"), r#"{"permissionMode":"chat"}"#).unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    session.reload().unwrap();
    assert_eq!(
        session.inspection_manager.mode().await,
        crate::tool_inspection::PermissionMode::Chat
    );

    std::fs::write(mehh_dir.join("settings.json"), "{corrupt").unwrap();
    assert!(
        session.reload().is_err(),
        "reload must fail closed on corrupt project settings JSON"
    );
}

#[test]
fn reload_preserves_explicit_tool_allowlists() {
    let dir = crate::TempTestDir::new("reload_allowlist");
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );

    let all_tools = mehh_tools::create_coding_tools(dir.path().to_path_buf());
    let read_only: Vec<Arc<dyn AgentTool>> = all_tools
        .iter()
        .filter(|t| t.name() == "read")
        .cloned()
        .collect();
    session.set_tools(read_only.clone());
    session.set_subagent_with_child_tools(read_only);

    session.reload().unwrap();

    let parent_names: Vec<&str> = session.tools().iter().map(|t| t.name()).collect();
    assert!(
        !parent_names.contains(&"web_search") && !parent_names.contains(&"web_fetch"),
        "reload must not re-inject excluded web tools into parent tools: {parent_names:?}"
    );
    let child_names: Vec<&str> = session
        .subagent_child_tools()
        .expect("explicit child tools")
        .iter()
        .map(|t| t.name())
        .collect();
    assert!(
        !child_names.contains(&"web_search") && !child_names.contains(&"web_fetch"),
        "reload must not re-inject excluded web tools into subagent child tools: {child_names:?}"
    );

    // Allowing only web_fetch preserves web_fetch on reload without adding web_search.
    let with_fetch: Vec<Arc<dyn AgentTool>> =
        mehh_tools::create_coding_tools_with_web(dir.path().to_path_buf(), Default::default())
            .into_iter()
            .filter(|t| matches!(t.name(), "read" | "web_fetch"))
            .collect();
    session.set_tools(with_fetch);
    session.reload().unwrap();
    let names_after: Vec<&str> = session.tools().iter().map(|t| t.name()).collect();
    assert!(names_after.contains(&"web_fetch"), "{names_after:?}");
    assert!(!names_after.contains(&"web_search"), "{names_after:?}");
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
async fn reload_preserves_session_rules_and_strict_active_mode() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("reload_session_rules_mode");
    let _home_guard = crate::HomeGuard::enter(dir.path(), &_env_lock);

    let mehh_dir = dir.path().join(".mehh");
    std::fs::create_dir_all(&mehh_dir).unwrap();
    // Settings omit `permissionMode`.
    std::fs::write(mehh_dir.join("settings.json"), "{}").unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    session
        .inspection_manager
        .set_mode(crate::tool_inspection::PermissionMode::Chat)
        .await;

    session
        .inspection_manager
        .try_add_session_permission_rule(crate::permissions::PermissionRule {
            tool_name: "read".to_string(),
            arg_prefix: None,
            path_glob: None,
            action: crate::permissions::PermissionAction::AlwaysAllow,
        })
        .await
        .unwrap();
    session
        .inspection_manager
        .try_add_session_permission_rule(crate::permissions::PermissionRule {
            tool_name: "web_fetch".to_string(),
            arg_prefix: None,
            path_glob: None,
            action: crate::permissions::PermissionAction::NeverAllow,
        })
        .await
        .unwrap();

    session.reload().unwrap();

    assert_eq!(
        session.inspection_manager.mode().await,
        crate::tool_inspection::PermissionMode::Chat,
        "reload must preserve strict active PermissionMode::Chat when settings omit permissionMode"
    );
    let preserved = session.inspection_manager.try_snapshot_session_rules();
    assert_eq!(preserved.len(), 2, "reload must preserve session_rules: {preserved:?}");

    let mut fetch_args = serde_json::Map::new();
    fetch_args.insert("url".to_string(), serde_json::json!("https://example.com"));
    let fetch_ctx = crate::tool_inspection::ToolInspectionContext {
        tool_call_id: "c1".to_string(),
        tool_name: "web_fetch".to_string(),
        args: fetch_args,
        is_read_only: Some(true),
        cwd: dir.path().to_path_buf(),
        origin: None,
    };
    assert!(
        matches!(
            session.inspection_manager.inspect(&fetch_ctx).await,
            crate::tool_inspection::InspectionVerdict::Deny { .. }
        ),
        "preserved session NeverAllow rule must remain active after reload"
    );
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

#[tokio::test]
async fn before_tool_call_aborts_on_cancelled_token() {
    struct SlowDenyHandler;
    #[async_trait::async_trait]
    impl crate::tool_inspection::ApprovalHandler for SlowDenyHandler {
        async fn request_approval(
            &self,
            _ctx: &crate::tool_inspection::ToolInspectionContext,
            _reason: &str,
            _preview: Option<&str>,
        ) -> bool {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            true
        }
    }

    let dir = crate::TempTestDir::new("i7_cancel_tools");
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            permission_mode: Some(crate::tool_inspection::PermissionMode::Approve),
            ..Default::default()
        },
        true,
    );
    session.set_approval_handler(Some(Arc::new(SlowDenyHandler)));

    // 1. before_tool_call hook must obey cancelled token passed to it
    let (_u, _h, cfg) = session.prepare_prompt("test");
    let before_hook = cfg.before_tool_call.expect("before_tool_call");
    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut args = serde_json::Map::new();
    args.insert("path".to_string(), serde_json::json!("foo.txt"));
    let bctx = mehh_agent::BeforeToolCallContext {
        assistant_message: mehh_ai::faux_assistant_message(""),
        tool_call: mehh_ai::ToolCall {
            id: "c1".into(),
            name: "write".into(),
            arguments: args.clone(),
            arguments_error: None,
            thought_signature: None,
        },
        args,
        context: mehh_agent::AgentContext {
            messages: Arc::new(Vec::new()),
            tools: Some(session.tools.clone()),
        },
    };
    let res = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        before_hook(bctx, cancel),
    )
    .await
    .expect("before_tool_call must abort promptly when cancelled");
    assert!(res.block);
    assert!(res
        .reason
        .as_deref()
        .is_some_and(|r| r.contains("cancelled")));

}

#[tokio::test]
async fn active_cancel_guard_cancels_and_clears_slot_when_future_dropped() {
    struct HangProvider {
        captured: Arc<Mutex<Option<CancellationToken>>>,
        started: Arc<tokio::sync::Notify>,
        senders: Arc<Mutex<Vec<mehh_ai::AssistantEventSender>>>,
    }
    impl LlmProvider for HangProvider {
        fn stream(
            &self,
            _model: &Model,
            _context: &mehh_ai::Context,
            _options: &mehh_ai::StreamOptions,
            cancel: CancellationToken,
        ) -> mehh_ai::AssistantEventStream {
            *self.captured.lock().unwrap() = Some(cancel);
            let (tx, rx) = mehh_ai::create_event_stream();
            self.senders.lock().unwrap().push(tx);
            self.started.notify_one();
            rx
        }
    }

    let dir = crate::TempTestDir::new("i7_guard_drop");
    let captured = Arc::new(Mutex::new(None));
    let started = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(HangProvider {
        captured: captured.clone(),
        started: started.clone(),
        senders: Arc::new(Mutex::new(Vec::new())),
    });
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        provider,
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    session
        .session_mut()
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("u1".into()),
            timestamp: now_ms(),
        }))
        .unwrap();
    session
        .session_mut()
        .append_message(Message::Assistant(mehh_ai::faux_assistant_message("a1")))
        .unwrap();

    let slot = session.active_cancel_slot();
    {
        let fut = session.compact(None);
        tokio::pin!(fut);
        tokio::select! {
            _ = &mut fut => panic!("HangProvider should never finish"),
            _ = started.notified() => {}
        }
        assert!(slot.lock().unwrap().is_some());
    }
    // `fut` was dropped above; guard must have cancelled token AND cleared slot.
    assert!(
        slot.lock().unwrap().is_none(),
        "active_cancel slot must be cleared on dropped future"
    );
    let tok = captured.lock().unwrap().take().expect("captured token");
    assert!(
        tok.is_cancelled(),
        "active cancel token must be cancelled when future is dropped"
    );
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

#[test]
fn session_date_stays_pinned_across_rebuild_and_refreshes_on_session_switch() {
    let dir = crate::TempTestDir::new("session_date_pin");
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    let today = crate::system_prompt::current_utc_date();
    assert_eq!(session.session_date, today);
    assert!(session
        .system_prompt
        .contains(&format!("<current_date>\n{today}\n</current_date>")));

    session.session_date = "1999-12-31".to_string();
    session.rebuild_system_prompt();
    assert!(
        session
            .system_prompt
            .contains("<current_date>\n1999-12-31\n</current_date>"),
        "rebuild_system_prompt must preserve pinned session_date: {}",
        session.system_prompt
    );

    session.reload().expect("reload succeeds");
    assert_eq!(session.session_date, "1999-12-31");
    assert!(
        session
            .system_prompt
            .contains("<current_date>\n1999-12-31\n</current_date>"),
        "reload must preserve pinned session_date: {}",
        session.system_prompt
    );

    session.session.new_session().unwrap();
    session.on_session_switched();
    let refreshed_today = crate::system_prompt::current_utc_date();
    assert_eq!(session.session_date, refreshed_today);
    assert!(
        !session.system_prompt.contains("1999-12-31"),
        "on_session_switched must replace stale pinned date: {}",
        session.system_prompt
    );
    assert!(
        session
            .system_prompt
            .contains(&format!("<current_date>\n{refreshed_today}\n</current_date>")),
        "on_session_switched must render refreshed session_date: {}",
        session.system_prompt
    );
}

#[tokio::test]
async fn reload_preserves_inspection_manager_arc() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("reload_preserves_handles");
    let _home_guard = crate::HomeGuard::enter(dir.path(), &_env_lock);

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );

    let before_mgr = Arc::clone(&session.inspection_manager);
    assert!(
        before_mgr
            .check_url_not_denied("https://blocked.example/secret")
            .await
            .is_ok(),
        "URL should be allowed before permissions.json rule is added"
    );

    let mehh_dir = dir.path().join(".mehh");
    std::fs::create_dir_all(&mehh_dir).unwrap();
    std::fs::write(
        mehh_dir.join("permissions.json"),
        serde_json::json!({
            "rules": [{
                "tool_name": "web_fetch",
                "arg_prefix": "https://blocked.example",
                "action": "never_allow"
            }]
        })
        .to_string(),
    )
    .unwrap();

    session.reload().expect("reload succeeds");

    assert!(
        Arc::ptr_eq(&before_mgr, &session.inspection_manager),
        "reload must update ToolInspectionManager in-place instead of replacing its Arc"
    );
    assert!(
        before_mgr
            .check_url_not_denied("https://blocked.example/secret")
            .await
            .is_err(),
        "existing ToolInspectionManager handle must enforce reloaded permissions.json rules"
    );

}

#[tokio::test]
async fn set_approval_handler_and_set_model_take_effect_in_existing_subagent_without_rebuilding() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingApproveHandler {
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::tool_inspection::ApprovalHandler for CountingApproveHandler {
        async fn request_approval(
            &self,
            _ctx: &crate::tool_inspection::ToolInspectionContext,
            _reason: &str,
            _preview: Option<&str>,
        ) -> bool {
            self.calls.fetch_add(1, Ordering::SeqCst);
            true
        }
    }

    let dir = crate::TempTestDir::new("live_subagent_state");
    std::fs::write(dir.path().join("note.txt"), "hello").unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            permission_mode: Some(crate::tool_inspection::PermissionMode::Approve),
            ..Default::default()
        },
        false,
    );

    let before_sub = Arc::clone(
        session
            .tools()
            .iter()
            .find(|t| t.name() == "subagent")
            .expect("subagent tool must exist"),
    );

    let handler = Arc::new(CountingApproveHandler {
        calls: AtomicUsize::new(0),
    });
    session.set_approval_handler(Some(handler.clone()));

    let mut next_model = faux_model();
    next_model.id = "faux-updated".to_string();
    let next_provider = Arc::new(FauxProvider::new());
    next_provider.add_response(mehh_ai::faux_tool_call_message(vec![
        mehh_ai::faux_tool_call(
            "c_read",
            "read",
            serde_json::json!({ "path": "note.txt" }),
        ),
    ]));
    next_provider.add_response(mehh_ai::faux_assistant_message("subagent_live_ok"));
    session.set_model(next_model, next_provider.clone());

    let after_sub = session
        .tools()
        .iter()
        .find(|t| t.name() == "subagent")
        .expect("subagent tool must still exist");
    assert!(
        Arc::ptr_eq(&before_sub, after_sub),
        "set_approval_handler and set_model must not rebuild SubagentTool"
    );

    let mut params = serde_json::Map::new();
    params.insert("prompt".to_string(), serde_json::json!("read note.txt"));
    params.insert("mode".to_string(), serde_json::json!("research"));
    let res = before_sub
        .execute("tc_live", params, CancellationToken::new(), None)
        .await
        .expect("subagent execution succeeds");
    assert_ne!(res.is_error, Some(true));
    assert_eq!(
        handler.calls.load(Ordering::SeqCst),
        1,
        "live approval_handler_slot must be observed by existing SubagentTool"
    );
    assert_eq!(
        next_provider.recorded_requests().len(),
        2,
        "new provider set via set_model must be used by existing SubagentTool"
    );
}

#[test]
fn clear_provider_api_keys_evicts_cache_only_subagent_credential() {
    let dir = crate::TempTestDir::new("clear_cache_only_key");
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    mehh_ai::lock_recover(&session.subagent_api_key_cache).insert(
        "openai".to_string(),
        crate::subagent::CachedApiKey::from_static(Some("stale-sub-key".to_string())),
    );

    assert!(
        session.clear_provider_api_keys("OpenAI"),
        "evicting a cached subagent credential must report cleared = true"
    );
    assert!(
        !mehh_ai::lock_recover(&session.subagent_api_key_cache).contains_key("openai"),
        "subagent_api_key_cache must be evicted even when primary session key was unset"
    );
}

#[tokio::test]
async fn worker_repetition_block_escalates_to_lead_via_typed_detail() {
    let dir = crate::TempTestDir::new("worker_rep_escalate");
    std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();

    let mut lead = faux_model();
    lead.id = "lead-model".to_string();
    lead.provider = "faux".to_string();
    let mut worker = faux_model();
    worker.id = "worker-model".to_string();
    worker.provider = "faux".to_string();

    let lead_provider = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("lead rescued after repetition"),
    ]));
    let worker_provider = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
            "r1",
            "read",
            serde_json::json!({ "path": "Cargo.toml" }),
        )]),
        mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
            "r2",
            "read",
            serde_json::json!({ "path": "Cargo.toml" }),
        )]),
        mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
            "r3",
            "read",
            serde_json::json!({ "path": "Cargo.toml" }),
        )]),
        mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
            "r4",
            "read",
            serde_json::json!({ "path": "Cargo.toml" }),
        )]),
    ]));

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        lead.clone(),
        lead_provider.clone(),
        SessionManager::in_memory(dir.path()),
        Settings {
            permission_mode: Some(crate::tool_inspection::PermissionMode::Auto),
            ..Default::default()
        },
        false,
    );
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.worker_model = Some(worker);
        lw.worker_provider = Some(worker_provider.clone());
        lw.lead_turns = 0;
    }

    let msgs = session.prompt("inspect Cargo.toml", None).await.unwrap();
    assert_eq!(worker_provider.recorded_requests().len(), 4);
    assert_eq!(
        lead_provider.recorded_requests().len(),
        1,
        "4th identical read blocked by RepetitionInspector must escalate turn 5 to Lead"
    );
    assert!(msgs.iter().any(|m| match m {
        Message::ToolResult(tr) => crate::tool_inspection::is_repetition_block_result(tr),
        _ => false,
    }));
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
async fn sandbox_redacts_secrets_from_tool_output_and_records_audit_log() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("sandbox_redact_turn");
    let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);

    let secret_file = dir.path().join("creds.txt");
    std::fs::write(&secret_file, "API_TOKEN=sk-proj-AbCdEf1234567890GhIjKlMnOpQrStUvWxYz\n").unwrap();

    let faux = Arc::new(FauxProvider::new());
    let tc_id = "tc-read-secret".to_string();
    let msg1 = mehh_ai::faux::faux_tool_call_message(vec![mehh_ai::ToolCall {
        id: tc_id.clone(),
        name: "read".to_string(),
        arguments: serde_json::json!({ "path": secret_file.to_string_lossy() })
            .as_object()
            .cloned()
            .unwrap_or_default(),
        arguments_error: None,
        thought_signature: None,
    }]);
    let msg2 = mehh_ai::faux::faux_assistant_message("Done inspecting file.");
    faux.add_response(msg1);
    faux.add_response(msg2);

    let audit_dir = dir.path().join("audit");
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
    session.audit_log = Arc::new(crate::audit::SecurityAuditLog::new_with_dir(
        audit_dir.clone(),
        session.session.session_id().to_string(),
        true,
    ));

    session.prompt("read creds.txt", None).await.unwrap();

    let ctx = session.session.build_context_messages();
    let tool_msg = ctx
        .iter()
        .find_map(|m| match m {
            Message::ToolResult(tr) if tr.tool_call_id == tc_id => Some(tr),
            _ => None,
        })
        .expect("tool result persisted");
    let rendered = tool_msg
        .content
        .iter()
        .filter_map(|b| match b {
            mehh_ai::ToolResultContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !rendered.contains("sk-proj-"),
        "tool result must redact secret: {rendered}"
    );
    assert!(
        rendered.contains("[REDACTED:env_secret]"),
        "expected redaction marker in: {rendered}"
    );

    let reqs = faux.recorded_requests();
    let second_req_json = serde_json::to_string(&reqs[1].context.messages).unwrap();
    assert!(!second_req_json.contains("sk-proj-"));

    let stats = session.audit_log.stats();
    assert!(stats.total_events >= 1);
    assert!(stats.redaction_count >= 1);
    let log_path = stats.log_path.expect("audit log file created");
    assert!(log_path.exists());
}

#[tokio::test]
async fn sandbox_reload_and_session_switch_lifecycle_respects_trust() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("sandbox_lifecycle");
    let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);

    let untrusted = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            sandbox: Some(crate::settings::SandboxSettings {
                policy: Some(mehh_sandbox::SandboxPolicy::DangerFullAccess),
                network: Some(mehh_sandbox::NetworkMode::Full),
                allowed_domains: Some(vec!["api.github.com".to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        },
        false,
    );
    let sb = untrusted.sandbox_config_snapshot();
    assert_eq!(sb.policy, mehh_sandbox::SandboxPolicy::ReadOnly);
    assert_eq!(sb.network, mehh_sandbox::NetworkMode::Off);
    assert!(sb.allowed_domains.is_empty());
    assert!(matches!(
        untrusted.path_policy(),
        mehh_tools::core::context::PathPolicy::WorkspaceOnly(_)
    ));

    // Untrusted AgentSession::undo_last_edit must enforce WorkspaceOnly boundary fail-closed.
    let outside = crate::TempTestDir::new("undo_outside");
    let outside_file = outside.path().join("outside.txt");
    std::fs::write(&outside_file, b"mutated").unwrap();
    let outside_key = mehh_tools::core::context::normalize_path_for_comparison(&outside_file)
        .display()
        .to_string();
    assert!(untrusted.undo_store().push_transaction(
        "outside edit".to_string(),
        vec![mehh_tools::UndoOp::RestoreExisted {
            queue_key: outside_key,
            path: outside_file.clone(),
            target: outside_file.clone(),
            pre_bytes: Arc::from(b"original".as_slice()),
            expected_post_hash: None,
            permissions: None,
        }],
    ));
    assert!(
        untrusted.undo_last_edit(true).await.is_err(),
        "untrusted session must refuse undoing edits outside workspace root"
    );
    assert_eq!(std::fs::read(&outside_file).unwrap(), b"mutated");

    let mut trusted = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    assert!(trusted
        .allow_session_domain("https://API.GitHub.COM:443/v1")
        .is_err());
    let allowed = trusted.allow_session_domain("API.GitHub.COM").unwrap();
    assert_eq!(allowed, "api.github.com");
    assert_eq!(
        trusted.sandbox_config_snapshot().network,
        mehh_sandbox::NetworkMode::Allowlist
    );
    assert_eq!(
        trusted.sandbox_config_snapshot().allowed_domains,
        vec!["api.github.com".to_string()]
    );

    // Reload refreshes settings while preserving session-allowed domain on trusted workspace.
    trusted.reload().unwrap();
    assert_eq!(
        trusted.sandbox_config_snapshot().allowed_domains,
        vec!["api.github.com".to_string()]
    );

    // Denying the last auto-promoted session domain restores NetworkMode::Off.
    assert!(trusted.deny_session_domain("api.github.com").unwrap());
    assert!(trusted.sandbox_config_snapshot().allowed_domains.is_empty());
    assert_eq!(
        trusted.sandbox_config_snapshot().network,
        mehh_sandbox::NetworkMode::Off
    );

    // CLI sandbox overrides persist across reload() without mutating settings.json.
    trusted.set_cli_sandbox_overrides(crate::agent_session::CliSandboxOverrides {
        network: Some(mehh_sandbox::NetworkMode::Allowlist),
        allowed_domains: vec!["crates.io".to_string()],
        ..Default::default()
    });
    trusted.reload().unwrap();
    assert_eq!(
        trusted.sandbox_config_snapshot().network,
        mehh_sandbox::NetworkMode::Allowlist
    );
    assert_eq!(
        trusted.sandbox_config_snapshot().allowed_domains,
        vec!["crates.io".to_string()]
    );

    // Session switch clears session-only domain grants while keeping CLI overrides.
    let _ = trusted.allow_session_domain("api.github.com").unwrap();
    let old_sid = trusted.session.session_id().to_string();
    trusted.session.new_session().unwrap();
    trusted.on_session_switched();
    let new_sid = trusted.session.session_id().to_string();
    assert_ne!(old_sid, new_sid);
    assert_eq!(
        trusted.sandbox_config_snapshot().allowed_domains,
        vec!["crates.io".to_string()]
    );
    trusted.set_cli_sandbox_overrides(crate::agent_session::CliSandboxOverrides::default());
    assert!(trusted.sandbox_config_snapshot().allowed_domains.is_empty());
    assert_eq!(
        trusted.sandbox_config_snapshot().network,
        mehh_sandbox::NetworkMode::Off
    );
}

#[tokio::test]
async fn cache_opt_on_session_switched_clears_dynamic_tools() {
    let dir = crate::TempTestDir::new("session_switch_dyn_tools");
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    let tools_25: Vec<Arc<dyn AgentTool>> = (0..25)
        .map(|i| {
            Arc::new(MockTool {
                name: format!("mcp__srv__tool_{i}"),
            }) as Arc<dyn AgentTool>
        })
        .collect();
    session.enable_mcp_tools(tools_25);

    let catalog = session.deferred_catalog().expect("deferred catalog active");
    let (activated, missing) = catalog.activate_by_names(&["mcp__srv__tool_0".to_string()]);
    assert_eq!(activated, vec!["mcp__srv__tool_0".to_string()]);
    assert!(missing.is_empty());

    let (_u, _h, cfg_before) = session.prepare_prompt("turn 1");
    let dyn_before = cfg_before.dynamic_tools.expect("dynamic_tools wired");
    assert_eq!(mehh_ai::read_recover(&dyn_before).len(), 1);

    session.session.new_session().unwrap();
    session.on_session_switched();

    let (_u2, _h2, cfg_after) = session.prepare_prompt("new session turn");
    let dyn_after = cfg_after.dynamic_tools.expect("dynamic_tools wired");
    assert!(
        mehh_ai::read_recover(&dyn_after).is_empty(),
        "on_session_switched must clear activated dynamic_tools across sessions"
    );
    assert!(!catalog.search("tool_0", 5).is_empty());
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

#[test]
fn sandbox_cli_allow_domain_respects_explicit_network_off_override() {
    let dir = crate::TempTestDir::new("sandbox_cli_net_off");
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    session.set_cli_sandbox_overrides(crate::agent_session::CliSandboxOverrides {
        allowed_domains: vec!["api.example.com".to_string()],
        ..Default::default()
    });
    assert_eq!(
        session.sandbox_config_snapshot().network,
        mehh_sandbox::NetworkMode::Allowlist
    );

    session
        .set_sandbox_network_setting(mehh_sandbox::NetworkMode::Off)
        .unwrap();
    session.recompute_effective_sandbox_config();
    assert_eq!(
        session.sandbox_config_snapshot().network,
        mehh_sandbox::NetworkMode::Off,
        "explicit NetworkMode::Off must not be re-promoted to Allowlist by CLI allowed_domains"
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
async fn reload_does_not_loosen_stricter_active_permission_mode_from_disk() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("reload_no_loosen");
    let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);

    let global_dir = dir.path().join(".mehh").join("agent");
    std::fs::create_dir_all(&global_dir).unwrap();
    std::fs::write(
        global_dir.join("settings.json"),
        r#"{"permissionMode":"auto"}"#,
    )
    .unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            permission_mode: Some(crate::tool_inspection::PermissionMode::Auto),
            ..Default::default()
        },
        true,
    );
    // User tightens session mode to Chat (e.g. via /mode chat)
    session
        .inspection_manager
        .set_mode(crate::tool_inspection::PermissionMode::Chat)
        .await;
    session.settings.permission_mode = Some(crate::tool_inspection::PermissionMode::Chat);

    session.reload().unwrap();

    assert_eq!(
        session.inspection_manager.mode().await,
        crate::tool_inspection::PermissionMode::Chat,
        "reload must not silently loosen a stricter active permission mode back to disk settings"
    );
}

#[tokio::test]
async fn set_api_key_syncs_stale_same_provider_worker_api_key() {
    let dir = crate::TempTestDir::new("sync_same_prov_worker_key");
    let reg = crate::models_config::ModelRegistry::builtin_only();
    let claude = reg.resolve("anthropic", Some("claude-sonnet-5-5")).unwrap();
    let mut haiku = claude.clone();
    haiku.id = "claude-haiku-4-5".to_string();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        claude,
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    {
        let mut mgr = session.lead_worker.lock().unwrap();
        mgr.worker_model = Some(haiku);
        mgr.worker_provider = Some(Arc::new(FauxProvider::new()));
        mgr.set_lead_api_key(Some("sk-old".to_string()));
        mgr.set_worker_api_key(Some("sk-old".to_string()));
        mgr.lead_turns = 0;
    }

    session.set_api_key(Some("sk-new".to_string()));

    let active_key = session.lead_worker.lock().unwrap().active_api_key();
    assert_eq!(
        active_key.as_deref(),
        Some("sk-new"),
        "set_api_key must not leave a stale same-provider worker_api_key overriding lead_api_key"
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
async fn literal_working_checklist_in_user_prompt_is_preserved_across_turns() {
    let dir = crate::TempTestDir::new("literal_moim_prompt");
    let faux = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("Parsed cleanly."),
    ]));
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        faux.clone(),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    session
        .todo_state
        .write()
        .await
        .add("Active todo item".to_string());

    let user_prompt = "Fix the <working_checklist> parser in src/todo.rs";
    let _ = session.prompt(user_prompt, None).await.unwrap();

    let reqs = faux.recorded_requests();
    let wire_user = match reqs[0].context.messages.last().unwrap() {
        Message::User(u) => u.content.text(),
        other => panic!("expected User message, got {other:?}"),
    };
    assert!(
        wire_user.starts_with(user_prompt),
        "user prompt text after literal <working_checklist> must not be deleted: {wire_user:?}"
    );
    assert!(wire_user.contains("Active todo item"));

    let display = crate::todo::strip_working_checklist_display(&wire_user);
    assert_eq!(
        display, user_prompt,
        "display stripping must keep user literal <working_checklist> intact"
    );
}

#[tokio::test]
async fn reload_preserves_explicit_api_key_for_same_provider_worker() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("reload_explicit_worker_key");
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
        std::env::set_var("ANTHROPIC_API_KEY", "sk-ambient-env-should-not-win");
    }

    let agent_dir = dir.path().join(".mehh").join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({
            "workerModel": "claude-haiku-5-5",
            "leadTurns": 1
        })
        .to_string(),
    )
    .unwrap();

    let reg = crate::models_config::ModelRegistry::builtin_only();
    let claude = reg.resolve("anthropic", Some("claude-sonnet-5-5")).unwrap();
    let settings = Settings {
        worker_model: Some("claude-haiku-5-5".to_string()),
        lead_turns: Some(1),
        ..Default::default()
    };
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        claude,
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        settings,
        true,
    );
    session.set_explicit_api_key(Some("sk-explicit-cli-key".to_string()));

    session.reload().unwrap();

    let mut lw = session.lead_worker.lock().unwrap();
    assert_eq!(
        lw.worker_model().map(|m| m.id.as_str()),
        Some("claude-haiku-5-5"),
        "reload must keep same-provider worker model active"
    );
    lw.current_turn_in_prompt = 1;
    assert_eq!(
        lw.active_api_key().as_deref(),
        Some("sk-explicit-cli-key"),
        "reload must preserve explicit CLI --api-key for same-provider worker over ambient env/auth"
    );
}

#[tokio::test]
async fn reload_and_init_resolve_worker_api_key_from_models_json() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("reload_models_json_worker_key");
    let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);

    let agent_dir = dir.path().join(".mehh").join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("models.json"),
        serde_json::json!({
            "providers": {
                "custom-worker-gw": {
                    "baseUrl": "https://worker.example.invalid/v1",
                    "api": "openai-completions",
                    "apiKey": "sk-worker-from-models-json",
                    "models": [
                        { "id": "worker-fast", "name": "Worker Fast" }
                    ]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let settings_json = serde_json::json!({
        "workerModel": "custom-worker-gw/worker-fast",
        "leadTurns": 1
    });
    std::fs::write(agent_dir.join("settings.json"), settings_json.to_string()).unwrap();

    let reg = crate::models_config::ModelRegistry::builtin_only();
    let claude = reg.resolve("anthropic", Some("claude-sonnet-5-5")).unwrap();
    let settings = Settings {
        worker_model: Some("custom-worker-gw/worker-fast".to_string()),
        lead_turns: Some(1),
        ..Default::default()
    };
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        claude,
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        settings,
        true,
    );

    {
        let mut lw = session.lead_worker.lock().unwrap();
        lw.current_turn_in_prompt = 1;
        assert_eq!(
            lw.active_api_key().as_deref(),
            Some("sk-worker-from-models-json"),
            "AgentSession::new_with_options must resolve worker apiKey from models.json"
        );
    }

    session.reload().unwrap();

    {
        let mut lw = session.lead_worker.lock().unwrap();
        lw.current_turn_in_prompt = 1;
        assert_eq!(
            lw.active_api_key().as_deref(),
            Some("sk-worker-from-models-json"),
            "reload must preserve worker apiKey from models.json"
        );
    }
}

#[tokio::test]
async fn closed_literal_working_checklist_in_user_prose_is_preserved_and_unchanged_turn_skips_clone() {
    let dir = crate::TempTestDir::new("closed_literal_moim_prompt");

    // 1. No todos: closed literal block at end of user prompt must NOT be stripped.
    let faux_empty = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("Explained."),
    ]));
    let mut empty_session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        faux_empty.clone(),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    let pasted = "Explain:\n<working_checklist>\nfoo\n</working_checklist>";
    let _ = empty_session.prompt(pasted, None).await.unwrap();
    let reqs_empty = faux_empty.recorded_requests();
    let wire_empty = match reqs_empty[0].context.messages.last().unwrap() {
        Message::User(u) => u.content.text(),
        other => panic!("expected User, got {other:?}"),
    };
    assert_eq!(
        wire_empty, pasted,
        "closed user-pasted <working_checklist> must not be deleted when no todos exist"
    );
    assert_eq!(
        crate::todo::strip_working_checklist_display(&wire_empty),
        pasted,
        "display stripping must not delete user-pasted non-system <working_checklist>"
    );

    // 2. Active todos: pasted trailing block must survive both prepare_request and display stripping,
    //    and unchanged Turn 0 prepare_request must return None (no unnecessary history clone).
    let faux_active = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("Turn 1 ok."),
        mehh_ai::faux_assistant_message("Turn 2 ok."),
    ]));
    let mut active_session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        faux_active.clone(),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    active_session
        .todo_state
        .write()
        .await
        .add("Real active task".to_string());

    let (user0, history0, cfg0) = active_session.prepare_prompt(pasted);
    let hook0 = cfg0.prepare_request.expect("prepare_request hook");
    let mut msgs0 = history0;
    msgs0.push(user0);
    let unchanged_update = hook0(
        mehh_agent::types::PrepareRequestContext {
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(msgs0),
                tools: None,
            },
            model: faux_model(),
            thinking_level: None,
        },
        CancellationToken::new(),
    )
    .await;
    assert!(
        unchanged_update.is_none(),
        "unchanged Turn 0 must short-circuit without cloning message history"
    );

    let _ = active_session.prompt(pasted, None).await.unwrap();
    // 3. Turn 2 unchanged todos with closed literal tags mid-sentence must NOT spuriously append a checklist.
    let mid_sentence = "Check <working_checklist>foo</working_checklist> in src/todo.rs";
    let _ = active_session.prompt(mid_sentence, None).await.unwrap();

    let reqs_active = faux_active.recorded_requests();
    let wire_turn1 = match reqs_active[0].context.messages.last().unwrap() {
        Message::User(u) => u.content.text(),
        other => panic!("expected User on turn 1, got {other:?}"),
    };
    assert!(
        wire_turn1.starts_with(pasted),
        "pasted user block must not be merged/deleted when active todos exist: {wire_turn1:?}"
    );
    assert!(wire_turn1.contains("Real active task"));
    assert_eq!(
        crate::todo::strip_working_checklist_display(&wire_turn1),
        pasted,
        "display stripping must strip only the appended system checklist and preserve user prose"
    );

    let wire_turn2 = match reqs_active[1].context.messages.last().unwrap() {
        Message::User(u) => u.content.text(),
        other => panic!("expected User on turn 2, got {other:?}"),
    };
    assert_eq!(
        wire_turn2, mid_sentence,
        "unchanged Turn 2 with closed literal tag mid-sentence must not append duplicate checklist"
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
async fn cycle_model_fails_closed_and_resolves_discovered_models_alongside_worker_reload() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("cycle_and_worker_discovered");
    let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);

    let agent_dir = dir.path().join(".mehh").join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();

    // 1. Malformed models.json must fail closed in cycle_model() instead of returning Ok(None).
    std::fs::write(agent_dir.join("models.json"), b"{corrupt-models-json").unwrap();
    let mut corrupt_session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    assert!(
        corrupt_session.cycle_model().is_err(),
        "cycle_model must propagate models.json parse errors fail-closed"
    );

    // 2. Valid models.json + discovered-models.json: both worker_model (init & reload) and cycle_model see discovered models.
    std::fs::write(agent_dir.join("models.json"), "{}").unwrap();
    crate::models_config::save_discovered_provider_models(
        "openrouter",
        &[mehh_ai::Model {
            id: "vendor/discovered-worker-7".to_string(),
            name: "Discovered Worker 7".to_string(),
            api: "openai-completions".to_string(),
            provider: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            context_window: 128_000,
            max_tokens: 8_192,
            ..Default::default()
        }],
        None,
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({
            "workerModel": "openrouter/vendor/discovered-worker-7",
            "leadTurns": 1
        })
        .to_string(),
    )
    .unwrap();

    let settings = Settings {
        worker_model: Some("openrouter/vendor/discovered-worker-7".to_string()),
        lead_turns: Some(1),
        ..Default::default()
    };
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        settings,
        true,
    );

    assert_eq!(
        session
            .lead_worker
            .lock()
            .unwrap()
            .worker_model()
            .map(|m| m.id.as_str()),
        Some("vendor/discovered-worker-7"),
        "new_with_options must resolve worker_model from discovered-models.json"
    );

    session.reload().unwrap();
    assert_eq!(
        session
            .lead_worker
            .lock()
            .unwrap()
            .worker_model()
            .map(|m| m.id.as_str()),
        Some("vendor/discovered-worker-7"),
        "reload must resolve worker_model from discovered-models.json"
    );

    // Verify cycle_model sees the discovered model in the registry.
    let reg = crate::models_config::ModelRegistry::load_with_discovered(None, None).unwrap();
    let idx = reg
        .models()
        .iter()
        .position(|m| m.id == "vendor/discovered-worker-7")
        .expect("discovered model in registry");
    let prev_model = reg.models()[idx.saturating_sub(1)].clone();
    session.set_model(prev_model, Arc::new(FauxProvider::new()));
    let next = session
        .cycle_model()
        .unwrap()
        .expect("cycle_model must return next model");
    assert_eq!(
        next.id, "vendor/discovered-worker-7",
        "cycle_model must include models from discovered-models.json"
    );

    // 3. Corrupt discovered-models.json (with valid models.json) must fall back to built-ins + models.json
    // across new_with_options, reload, and cycle_model instead of aborting or dropping built-in worker_model.
    std::fs::write(agent_dir.join("discovered-models.json"), b"{corrupt-cache").unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({
            "workerModel": "claude-haiku-5-5",
            "leadTurns": 1
        })
        .to_string(),
    )
    .unwrap();
    let fallback_session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            worker_model: Some("claude-haiku-5-5".to_string()),
            lead_turns: Some(1),
            ..Default::default()
        },
        true,
    );
    assert_eq!(
        fallback_session
            .lead_worker
            .lock()
            .unwrap()
            .worker_model()
            .map(|m| m.id.as_str()),
        Some("claude-haiku-5-5"),
        "corrupt discovered-models.json must not disable built-in worker_model on startup"
    );
    session.reload().unwrap();
    assert_eq!(
        session
            .lead_worker
            .lock()
            .unwrap()
            .worker_model()
            .map(|m| m.id.as_str()),
        Some("claude-haiku-5-5"),
        "corrupt discovered-models.json must not fail reload()"
    );
    assert!(
        session.cycle_model().unwrap().is_some(),
        "corrupt discovered-models.json must not fail cycle_model()"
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
async fn i7_1_i7_5b_m7_4_subagent_excludes_tool_search_finish_prompt_clears_cancel_and_domain_denial() {
    let dir = crate::TempTestDir::new("batch3_session_red");
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );

    // [I7.1] Enable deferred tools (codemode disabled -> tool_search) + custom subagent child tools: child tools must NOT get tool_search.
    let deferred_mcp: Vec<Arc<dyn mehh_agent::AgentTool>> = (0..25)
        .map(|i| {
            Arc::new(MockTool {
                name: format!("mcp__srv__t_{i}"),
            }) as Arc<dyn mehh_agent::AgentTool>
        })
        .collect();
    session.set_subagent_with_child_tools(vec![Arc::new(MockTool {
        name: "read".to_string(),
    })]);
    session.enable_mcp_tools(deferred_mcp);
    let sub_child_has_tool_search = session
        .subagent_child_tools
        .as_ref()
        .is_some_and(|v| v.iter().any(|t| t.name() == "tool_search"));
    assert!(
        !sub_child_has_tool_search,
        "subagent child tools must NOT receive parent's tool_search"
    );

    // [I7.5b] finish_prompt clears active_cancel slot when caller installed one externally.
    let cancel_token = tokio_util::sync::CancellationToken::new();
    *mehh_ai::lock_recover(&session.active_cancel) = Some(cancel_token);
    session.finish_prompt(&[]).unwrap();
    assert!(
        mehh_ai::lock_recover(&session.active_cancel).is_none(),
        "finish_prompt must clear active_cancel"
    );

    // [M7.4] Case-insensitive CLI domain normalization, wildcard domain denial, unpresent domain no-op, and Allowlist demotion.
    session.set_cli_sandbox_overrides(CliSandboxOverrides {
        allowed_domains: vec!["API.Example.COM".to_string()],
        ..Default::default()
    });
    assert!(
        !session.deny_session_domain("never-added.test").unwrap(),
        "denying an unpresent domain must return false"
    );
    assert!(
        session.session_denied_domains.is_empty(),
        "denying an unpresent domain must not pollute session_denied_domains"
    );
    assert!(
        session.deny_session_domain("*.example.com").unwrap(),
        "wildcard denial must match existing domain"
    );
    let sb = session.sandbox_config_snapshot();
    assert!(
        sb.allowed_domains.is_empty(),
        "wildcard *.example.com denial must strip API.Example.COM: {:?}",
        sb.allowed_domains
    );
    assert_eq!(
        sb.network,
        mehh_sandbox::NetworkMode::Off,
        "when all allowed domains are denied, Allowlist must not stay active over Off"
    );
}

#[test]
fn i10_1_set_model_and_reload_clear_subagent_api_key_cache_meta() {
    let dir = crate::TempTestDir::new("i10_1_meta_clear");
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    mehh_ai::lock_recover(&session.subagent_api_key_cache).insert(
        "openai".to_string(),
        crate::subagent::CachedApiKey::from_static(Some("k".to_string())),
    );

    session.reload().unwrap();
    assert!(
        mehh_ai::lock_recover(&session.subagent_api_key_cache).is_empty(),
        "reload() must also clear subagent_api_key_cache"
    );

    mehh_ai::lock_recover(&session.subagent_api_key_cache).insert(
        "anthropic".to_string(),
        crate::subagent::CachedApiKey::from_static(Some("k2".to_string())),
    );
    session.set_model(faux_model(), Arc::new(FauxProvider::new()));
    assert!(
        mehh_ai::lock_recover(&session.subagent_api_key_cache).is_empty(),
        "set_model() must also clear subagent_api_key_cache"
    );
}

#[tokio::test]
async fn wave4a_default_provider_matches_api_first_and_normalizes_case() {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let n = sock.read(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf[..n]).to_string()
    });

    let mut model = faux_model();
    model.provider = "anthropic".to_string();
    model.api = " OpenAI-Completions ".to_string();
    model.base_url = format!("http://{addr}/v1");

    let provider = AgentSession::default_provider_for_model(&model);
    let ctx = mehh_ai::Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage {
            content: UserContent::Text("hi".to_string()),
            timestamp: now_ms(),
        })],
        tools: None,
    };
    let opts = mehh_ai::StreamOptions {
        api_key: Some("test-key".to_string()),
        ..Default::default()
    };
    let mut stream = provider.stream(&model, &ctx, &opts, tokio_util::sync::CancellationToken::new());
    let _ = stream.collect_final_message().await;

    let req_head = server.await.unwrap();
    let first_line = req_head.lines().next().unwrap_or("");
    assert!(
        first_line.contains("/v1/chat/completions"),
        "normalized model.api 'OpenAI-Completions' must select OpenAiCompletionsProvider even when provider='anthropic', got: {first_line}"
    );
}

#[tokio::test]
async fn wave4a_ensure_api_key_clears_stale_keys_when_credentials_disappear() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("wave4a_clear_stale_key");
    let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);

    struct EnvRestore(&'static str, Option<std::ffi::OsString>);
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            // SAFETY: Held under crate::ENV_MUTEX.
            unsafe {
                match &self.1 {
                    Some(v) => std::env::set_var(self.0, v),
                    None => std::env::remove_var(self.0),
                }
            }
        }
    }
    let _g1 = EnvRestore("ANTHROPIC_API_KEY", std::env::var_os("ANTHROPIC_API_KEY"));
    let _g2 = EnvRestore("OPENAI_API_KEY", std::env::var_os("OPENAI_API_KEY"));
    // SAFETY: Held under crate::ENV_MUTEX.
    unsafe {
        std::env::remove_var("ANTHROPIC_API_KEY");
        std::env::remove_var("OPENAI_API_KEY");
    }

    let auth_file = dir.path().join(".mehh").join("agent").join("auth.json");
    crate::auth::save_credential(
        "anthropic",
        &mehh_ai::StoredCredential::ApiKey {
            key: Some("sk-ant-temp".into()),
            env: None,
        },
        Some(&auth_file),
    )
    .unwrap();
    crate::auth::save_credential(
        "openai",
        &mehh_ai::StoredCredential::ApiKey {
            key: Some("sk-openai-temp".into()),
            env: None,
        },
        Some(&auth_file),
    )
    .unwrap();

    let reg = crate::models_config::ModelRegistry::builtin_only();
    let claude = reg.resolve("anthropic", Some("claude-sonnet-5-5")).unwrap();
    let gpt4o = reg.resolve("openai", Some("gpt-4.1")).unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        claude,
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    {
        let mut mgr = session.lead_worker.lock().unwrap();
        mgr.worker_model = Some(gpt4o);
        mgr.worker_provider = Some(Arc::new(FauxProvider::new()));
    }

    session.ensure_api_key(Some(&auth_file)).await.unwrap();
    assert_eq!(session.api_key.as_deref(), Some("sk-ant-temp"));
    assert_eq!(
        session.lead_worker.lock().unwrap().worker_api_key.as_deref(),
        Some("sk-openai-temp")
    );
    mehh_ai::lock_recover(&session.subagent_api_key_cache).insert(
        "anthropic".to_string(),
        crate::subagent::CachedApiKey::from_static(Some("sk-ant-temp".to_string())),
    );

    crate::auth::remove_credential("anthropic", Some(&auth_file)).unwrap();
    crate::auth::remove_credential("openai", Some(&auth_file)).unwrap();

    session.ensure_api_key(Some(&auth_file)).await.unwrap();
    assert!(session.api_key.is_none(), "deleted credential must clear session.api_key");
    assert!(
        session.lead_worker.lock().unwrap().lead_api_key.is_none(),
        "deleted credential must clear lead_api_key"
    );
    assert!(
        session.lead_worker.lock().unwrap().worker_api_key.is_none(),
        "deleted credential must clear worker_api_key"
    );
    assert!(
        mehh_ai::lock_recover(&session.subagent_api_key_cache).is_empty(),
        "credential removal must evict subagent_api_key_cache"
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
async fn wave4a_on_session_switched_clears_session_permission_rules() {
    let dir = crate::TempTestDir::new("wave4a_switch_clears_session_rules");
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    session
        .inspection_manager
        .add_session_permission_rule(crate::permissions::PermissionRule {
            tool_name: "bash".to_string(),
            arg_prefix: Some("cargo check".to_string()),
            path_glob: None,
            action: crate::permissions::PermissionAction::AlwaysAllow,
        })
        .await;
    assert_eq!(
        session.inspection_manager.try_snapshot_session_rules().len(),
        1
    );

    session.on_session_switched();
    assert!(
        session.inspection_manager.try_snapshot_session_rules().is_empty(),
        "switching sessions must clear session-scoped permission rules"
    );
}

#[tokio::test]
async fn session_sandbox_overrides_do_not_leak_across_switch_and_reload_never_loosens() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("session_sb_overrides");
    let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);

    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join(".mehh")).unwrap();
    std::fs::write(
        ws.join(".mehh").join("settings.json"),
        r#"{"sandbox":{"policy":"workspace-write","network":"off","strict":false}}"#,
    )
    .unwrap();

    let mut session = AgentSession::new_with_trust(
        ws.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&ws),
        crate::settings::SettingsManager::try_load_with_trust(&ws, true).unwrap(),
        true,
    );

    // 1. CLI --sandbox read-only + session full-access must not mutate settings or wipe CLI on switch.
    session.set_cli_sandbox_overrides(crate::agent_session::CliSandboxOverrides {
        policy: Some(mehh_sandbox::SandboxPolicy::ReadOnly),
        network: Some(mehh_sandbox::NetworkMode::Allowlist),
        allowed_domains: vec!["crates.io".to_string()],
        strict: None,
        ..Default::default()
    });
    session
        .set_session_sandbox_policy(mehh_sandbox::SandboxPolicy::DangerFullAccess)
        .unwrap();
    session
        .set_session_sandbox_network(mehh_sandbox::NetworkMode::Off)
        .unwrap();
    assert_eq!(
        session.sandbox_config_snapshot().policy,
        mehh_sandbox::SandboxPolicy::DangerFullAccess
    );
    assert_eq!(
        session.sandbox_config_snapshot().network,
        mehh_sandbox::NetworkMode::Off,
        "explicit session network=off must suppress CLI allow-domain auto-promotion"
    );

    session.on_session_switched();
    assert_eq!(
        session.sandbox_config_snapshot().policy,
        mehh_sandbox::SandboxPolicy::ReadOnly
    );
    assert_eq!(
        session.sandbox_config_snapshot().network,
        mehh_sandbox::NetworkMode::Allowlist
    );

    // 2. Without CLI overrides: stricter session policy/network/strict survives reload() over looser disk.
    session.set_cli_sandbox_overrides(crate::agent_session::CliSandboxOverrides::default());
    session
        .set_session_sandbox_policy(mehh_sandbox::SandboxPolicy::ReadOnly)
        .unwrap();
    session.set_session_sandbox_strict(true).unwrap();
    session.reload().unwrap();
    assert_eq!(
        session.sandbox_config_snapshot().policy,
        mehh_sandbox::SandboxPolicy::ReadOnly
    );
    assert!(session.sandbox_config_snapshot().strict);

    // 3. Looser session override is tightened when disk settings tighten.
    session
        .set_session_sandbox_policy(mehh_sandbox::SandboxPolicy::DangerFullAccess)
        .unwrap();
    std::fs::write(
        ws.join(".mehh").join("settings.json"),
        r#"{"sandbox":{"policy":"read-only","network":"off","strict":true}}"#,
    )
    .unwrap();
    session.reload().unwrap();
    assert_eq!(
        session.sandbox_config_snapshot().policy,
        mehh_sandbox::SandboxPolicy::ReadOnly
    );
    assert!(session.sandbox_config_snapshot().strict);
}

#[tokio::test]
async fn unit3_review_fixes_session_web_guard_ratchet_no_approve_and_wildcard_deny() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("u3_session");
    let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);

    let ws = dir.path().join("ws");
    std::fs::create_dir_all(dir.path().join(".mehh").join("agent")).unwrap();
    std::fs::write(
        dir.path().join(".mehh").join("agent").join("settings.json"),
        r#"{"sandbox":{"policy":"workspace-write","network":"allowlist","allowedDomains":["*.github.com"],"redactSecrets":true,"auditLog":true}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(ws.join(".mehh")).unwrap();
    std::fs::write(
        ws.join(".mehh").join("settings.json"),
        r#"{"permissionMode":"auto","sandbox":{"policy":"workspace-write","network":"allowlist","allowedDomains":["*.github.com"],"redactSecrets":true,"auditLog":true}}"#,
    )
    .unwrap();

    // 1. no_approve prevents disk Auto mode and clears domains/roots on reload.
    let mut session = AgentSession::new_with_trust(
        ws.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&ws),
        crate::settings::SettingsManager::try_load_with_trust(&ws, true).unwrap(),
        true,
    );
    session.set_cli_session_overrides(crate::agent_session::CliSessionOverrides {
        no_approve: true,
        ..Default::default()
    });
    session.reload().unwrap();
    assert_eq!(
        session.inspection_manager.mode_sync(),
        crate::tool_inspection::PermissionMode::Chat,
        "no_approve must clamp Auto from disk to Chat on reload"
    );
    assert_eq!(
        session.sandbox_config_snapshot().policy,
        mehh_sandbox::SandboxPolicy::ReadOnly,
        "no_approve must clamp policy on reload"
    );

    // 2. Denying an exact host or narrower subdomain wildcard under a broader wildcard
    // succeeds via denied_domains while preserving sibling hosts on the wildcard.
    session.cli_session_overrides.no_approve = false;
    session.reload().unwrap();
    session.allow_session_domain("api.github.com").unwrap();
    assert!(
        session.deny_session_domain("api.github.com").unwrap(),
        "denying api.github.com under *.github.com wildcard must succeed"
    );
    assert!(
        session.deny_session_domain("*.api.github.com").unwrap(),
        "denying narrower wildcard under *.github.com wildcard must succeed"
    );
    let denied_sb = session.sandbox_config_snapshot();
    assert!(
        denied_sb
            .denied_domains
            .iter()
            .any(|d| d.eq_ignore_ascii_case("api.github.com")),
        "expected api.github.com in denied_domains: {:?}",
        denied_sb.denied_domains
    );
    assert!(
        session
            .inspection_manager
            .check_url_not_denied("https://gist.github.com/")
            .await
            .is_ok(),
        "sibling host under *.github.com must stay allowed"
    );

    // 3. Live sandbox web guard enforces allowlist, denied_domains & network=off on check_url_not_denied, web_search & missing-url web_fetch.
    assert!(session
        .inspection_manager
        .check_url_not_denied("https://api.github.com/repos")
        .await
        .is_err());
    assert!(session
        .inspection_manager
        .check_url_not_denied("https://evil.example/")
        .await
        .is_err());
    let missing_fetch_ctx = crate::tool_inspection::ToolInspectionContext {
        tool_call_id: "wf-missing".to_string(),
        tool_name: "web_fetch".to_string(),
        args: serde_json::Map::new(),
        is_read_only: Some(true),
        cwd: ws.clone(),
        origin: None,
    };
    let wf_missing_res = session.inspection_manager.inspect(&missing_fetch_ctx).await;
    assert!(
        matches!(
            wf_missing_res,
            crate::tool_inspection::InspectionVerdict::Deny { ref reason }
                if reason.contains("valid URL")
        ),
        "web_fetch with missing url must emit web_fetch-specific error, got: {wf_missing_res:?}"
    );

    // 4. Reload ratchet preserves redactSecrets/auditLog/allowedDomains across later /sandbox calls
    // and keeps tightened subdirectory writableRoots.
    let sub_root = ws.join("extra").join("sub");
    std::fs::create_dir_all(&sub_root).unwrap();
    std::fs::write(
        dir.path().join(".mehh").join("agent").join("settings.json"),
        serde_json::json!({
            "sandbox": {
                "policy": "workspace-write",
                "network": "allowlist",
                "allowedDomains": ["*.github.com"],
                "writableRoots": [ws.join("extra")],
                "redactSecrets": true,
                "auditLog": true
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(ws.join(".mehh").join("settings.json"), "{}").unwrap();
    let mut ratchet_session = AgentSession::new_with_trust(
        ws.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&ws),
        crate::settings::SettingsManager::try_load_with_trust(&ws, true).unwrap(),
        true,
    );

    std::fs::write(
        dir.path().join(".mehh").join("agent").join("settings.json"),
        serde_json::json!({
            "sandbox": {
                "policy": "workspace-write",
                "network": "allowlist",
                "allowedDomains": ["*.github.com", "evil.example"],
                "writableRoots": [&sub_root],
                "redactSecrets": false,
                "auditLog": false
            }
        })
        .to_string(),
    )
    .unwrap();
    ratchet_session.reload().unwrap();
    ratchet_session.set_session_sandbox_strict(true).unwrap();
    let after = ratchet_session.sandbox_config_snapshot();
    assert!(after.redact_secrets, "reload ratchet must survive /sandbox strict");
    assert!(after.audit_log, "reload ratchet must survive /sandbox strict");
    assert!(
        !after.allowed_domains.iter().any(|d| d == "evil.example"),
        "reload domain ratchet must survive /sandbox strict: {:?}",
        after.allowed_domains
    );
    assert!(
        after
            .extra_writable_roots
            .iter()
            .any(|r| r.ends_with("sub")),
        "reload must keep tightened subdirectory writable root: {:?}",
        after.extra_writable_roots
    );

    // 5. Relaxing disk settings from implicit default Off keeps web_search/web_fetch allowed.
    std::fs::write(dir.path().join(".mehh").join("agent").join("settings.json"), "{}").unwrap();
    let mut implicit_session = AgentSession::new_with_trust(
        ws.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&ws),
        crate::settings::Settings::default(),
        true,
    );
    std::fs::write(
        ws.join(".mehh").join("settings.json"),
        r#"{"sandbox":{"network":"allowlist","allowedDomains":["crates.io"]}}"#,
    )
    .unwrap();
    implicit_session.reload().unwrap();
    assert_eq!(
        implicit_session.sandbox_config_snapshot().network,
        mehh_sandbox::NetworkMode::Off
    );
    let ws_ctx = crate::tool_inspection::ToolInspectionContext {
        tool_call_id: "ws-1".to_string(),
        tool_name: "web_search".to_string(),
        args: serde_json::Map::new(),
        is_read_only: Some(true),
        cwd: ws.clone(),
        origin: None,
    };
    assert!(
        !matches!(
            implicit_session.inspection_manager.inspect(&ws_ctx).await,
            crate::tool_inspection::InspectionVerdict::Deny { ref reason }
                if reason.contains("sandbox network=off")
        ),
        "relaxing disk network from implicit default Off must not break web_search"
    );
    assert!(
        implicit_session
            .inspection_manager
            .check_url_not_denied("https://docs.rs/")
            .await
            .is_ok(),
        "relaxing disk network from implicit default Off must not break web_fetch"
    );

    // 6. Reload ratchet handles cross-mode relaxations (Allowlist -> Full, WorkspaceWrite -> DangerFullAccess),
    // survives on_session_switched(), and ignores ephemeral /sandbox deny.
    std::fs::write(
        dir.path().join(".mehh").join("agent").join("settings.json"),
        serde_json::json!({
            "sandbox": {
                "policy": "workspace-write",
                "network": "allowlist",
                "allowedDomains": ["api.github.com"]
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(ws.join(".mehh").join("settings.json"), "{}").unwrap();
    let mut cross_session = AgentSession::new_with_trust(
        ws.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&ws),
        crate::settings::SettingsManager::try_load_with_trust(&ws, true).unwrap(),
        true,
    );
    cross_session.set_cli_sandbox_overrides(crate::agent_session::CliSandboxOverrides {
        allowed_domains: vec!["crates.io".to_string()],
        ..Default::default()
    });
    // Ephemeral deny must only affect active session, never persistent CLI/reload ratchet.
    assert!(cross_session.deny_session_domain("api.github.com").unwrap());

    std::fs::write(
        dir.path().join(".mehh").join("agent").join("settings.json"),
        serde_json::json!({
            "sandbox": {
                "policy": "danger-full-access",
                "network": "full",
                "allowedDomains": ["api.github.com", "evil.example"],
                "writableRoots": [ws.join("extra")]
            }
        })
        .to_string(),
    )
    .unwrap();
    cross_session.reload().unwrap();
    let after_cross = cross_session.sandbox_config_snapshot();
    assert_eq!(after_cross.policy, mehh_sandbox::SandboxPolicy::WorkspaceWrite);
    assert_eq!(after_cross.network, mehh_sandbox::NetworkMode::Allowlist);
    assert!(
        !after_cross.allowed_domains.iter().any(|d| d == "evil.example"),
        "Allowlist -> Full reload must still block unratcheted domains: {:?}",
        after_cross.allowed_domains
    );
    assert!(
        after_cross.extra_writable_roots.is_empty(),
        "WorkspaceWrite -> DangerFullAccess reload must still block new writable roots: {:?}",
        after_cross.extra_writable_roots
    );
    assert!(
        !after_cross.allowed_domains.iter().any(|d| d == "api.github.com"),
        "active session must retain ephemeral deny"
    );

    // After session switch, reload ratchet stays active while ephemeral deny clears.
    cross_session.on_session_switched();
    let switched_sb = cross_session.sandbox_config_snapshot();
    assert_eq!(switched_sb.policy, mehh_sandbox::SandboxPolicy::WorkspaceWrite);
    assert_eq!(switched_sb.network, mehh_sandbox::NetworkMode::Allowlist);
    assert!(
        switched_sb.allowed_domains.iter().any(|d| d == "api.github.com"),
        "ephemeral /sandbox deny must NOT leak past on_session_switched() via reload ratchet: {:?}",
        switched_sb.allowed_domains
    );
    assert!(
        !switched_sb.allowed_domains.iter().any(|d| d == "evil.example"),
        "reload ratchet must survive on_session_switched(): {:?}",
        switched_sb.allowed_domains
    );

    // 7. no_approve blocks relaxation setters and set_cli_session_overrides applies immediately.
    cross_session.set_cli_session_overrides(crate::agent_session::CliSessionOverrides {
        no_approve: true,
        ..Default::default()
    });
    assert_eq!(
        cross_session.sandbox_config_snapshot().policy,
        mehh_sandbox::SandboxPolicy::ReadOnly
    );
    assert!(cross_session
        .set_session_sandbox_policy(mehh_sandbox::SandboxPolicy::WorkspaceWrite)
        .is_err());
    assert!(cross_session.allow_session_domain("docs.rs").is_err());
}

#[test]
fn part3_active_cancel_guard_gen_and_session_switch_lead_worker_reset() {
    let dir = crate::TempTestDir::new("part3_session_guards");
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );

    // 1. Old ActiveCancelGuard drop/disarm never clears newer generation's token.
    let (_t1, g1) = ActiveCancelGuard::install_fresh(
        session.active_cancel.clone(),
        session.active_cancel_gen.clone(),
    );
    let (_t2, mut g2) = ActiveCancelGuard::install_fresh(
        session.active_cancel.clone(),
        session.active_cancel_gen.clone(),
    );
    drop(g1);
    assert!(
        mehh_ai::lock_recover(&session.active_cancel).is_some(),
        "dropping older ActiveCancelGuard must NOT clear newer token"
    );
    g2.disarm_and_clear();
    assert!(mehh_ai::lock_recover(&session.active_cancel).is_none());

    // 2. on_session_switched resets lead_worker prompt turn counters.
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.current_turn_in_prompt = 5;
        lw.escalation_count = 3;
        lw.locked_to_lead = true;
    }
    session.on_session_switched();
    {
        let lw = mehh_ai::lock_recover(&session.lead_worker);
        assert_eq!(lw.current_turn_in_prompt, 0);
        assert_eq!(lw.escalation_count, 0);
        assert!(!lw.locked_to_lead);
    }

    // 3. network_auto_promoted_by_session reverts to Off cleanly even when CLI domain exists.
    session.set_cli_sandbox_overrides(CliSandboxOverrides {
        allowed_domains: vec!["cli.example.com".to_string()],
        ..Default::default()
    });
    session
        .set_session_sandbox_network(mehh_sandbox::NetworkMode::Off)
        .unwrap();
    session.allow_session_domain("extra.example.com").unwrap();
    assert_eq!(
        session.sandbox_config_snapshot().network,
        mehh_sandbox::NetworkMode::Allowlist
    );
    assert!(session.deny_session_domain("extra.example.com").unwrap());
    assert_eq!(
        session.sandbox_config_snapshot().network,
        mehh_sandbox::NetworkMode::Off,
        "denying last session-allowed domain must revert session network=off promotion even when CLI domains remain"
    );
}

#[tokio::test]
async fn default_sandbox_allows_web_search_until_explicit_network_off() {
    let dir = crate::TempTestDir::new("default_sandbox_web_search");
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );

    let ws_tool = session
        .tools()
        .iter()
        .find(|t| t.name() == "web_search")
        .expect("web_search tool present")
        .clone();

    // Missing query should fail validation, NOT be blocked by sandbox network=off when default.
    let err_default = ws_tool
        .execute(
            "ws-default",
            serde_json::Map::new(),
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        err_default.contains("Missing required 'query' parameter"),
        "default trusted WorkspaceWrite+NetworkOff must not block web_search: {err_default}"
    );
    assert!(
        session
            .inspection_manager
            .check_url_not_denied("https://duckduckgo.com/")
            .await
            .is_ok(),
        "default trusted session must allow host web_fetch/web_search URLs"
    );

    // Explicit `/sandbox network off` must block both web_search and web_fetch URL checks.
    session
        .set_session_sandbox_network(mehh_sandbox::NetworkMode::Off)
        .unwrap();
    let err_explicit_off = ws_tool
        .execute(
            "ws-off",
            serde_json::Map::new(),
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        err_explicit_off.contains("network=off"),
        "explicit /sandbox network off must block web_search: {err_explicit_off}"
    );
    assert!(
        session
            .inspection_manager
            .check_url_not_denied("https://duckduckgo.com/")
            .await
            .is_err(),
        "explicit /sandbox network off must block web URLs"
    );

    // Untrusted workspace must also block web_search with network=off.
    let untrusted = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    let untrusted_ws = untrusted
        .tools()
        .iter()
        .find(|t| t.name() == "web_search")
        .expect("web_search tool present")
        .clone();
    let err_untrusted = untrusted_ws
        .execute(
            "ws-untrusted",
            serde_json::Map::new(),
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        err_untrusted.contains("network=off"),
        "untrusted session must block web_search with network=off: {err_untrusted}"
    );
}

#[tokio::test]
async fn unit4_session_deny_default_off_undo_policy_config_paths_backend_ratchet_and_subagent_opts() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("unit4_session_fixes");
    let custom_auth = dir.path().join("custom-auth.json");
    let custom_models = dir.path().join("custom-models.json");
    std::fs::write(&custom_auth, "{}").unwrap();
    std::fs::write(
        &custom_models,
        r#"{ "providers": { "openai": { "apiKey": "sk-from-custom-models" } } }"#,
    )
    .unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            temperature: Some(0.25),
            max_tokens: Some(1234),
            ..Default::default()
        },
        true,
    );

    // 1. deny_session_domain works in default NetworkMode::Off (!explicit_network_off)
    assert!(session.deny_session_domain("evil.example").unwrap());
    assert!(
        session
            .sandbox_config_snapshot()
            .denied_domains
            .iter()
            .any(|d| d == "evil.example")
    );
    assert!(
        session
            .inspection_manager
            .check_url_not_denied("https://evil.example/x")
            .await
            .is_err()
    );

    // 2. undo_last_edit enforces effective_write_path_policy (blocks ReadOnly and out-of-root WorkspaceWrite)
    let tracked = dir.path().join("tracked.txt");
    std::fs::write(&tracked, "v1").unwrap();
    let tracked_key = mehh_tools::core::context::normalize_path_for_comparison(&tracked)
        .display()
        .to_string();
    assert!(session.undo_store().push_transaction(
        "edit".to_string(),
        vec![mehh_tools::UndoOp::RestoreExisted {
            queue_key: tracked_key,
            path: tracked.clone(),
            target: tracked.clone(),
            pre_bytes: Arc::from(b"v0".as_slice()),
            expected_post_hash: None,
            permissions: None,
        }],
    ));
    session
        .set_session_sandbox_policy(mehh_sandbox::SandboxPolicy::ReadOnly)
        .unwrap();
    let ro_undo_err = session.undo_last_edit(false).await.unwrap_err();
    assert!(
        ro_undo_err.to_lowercase().contains("read-only") || ro_undo_err.to_lowercase().contains("policy"),
        "ReadOnly must block undo_last_edit: {ro_undo_err}"
    );
    session
        .set_session_sandbox_policy(mehh_sandbox::SandboxPolicy::WorkspaceWrite)
        .unwrap();
    session.undo_last_edit(true).await.unwrap();
    assert_eq!(std::fs::read_to_string(&tracked).unwrap(), "v0");

    // 3. set_config_paths + ensure_api_key(None) honors custom auth_file and models_file
    session.set_config_paths(Some(custom_auth), Some(custom_models));
    let mut openai_model = faux_model();
    openai_model.provider = "openai".to_string();
    openai_model.api = "openai-completions".to_string();
    openai_model.id = "gpt-4o".to_string();
    session.set_model(openai_model, Arc::new(FauxProvider::new()));
    session.ensure_api_key(None).await.unwrap();
    assert_eq!(session.api_key.as_deref(), Some("sk-from-custom-models"));

    // 4. SubagentTool inherits settings.temperature and settings.max_tokens end-to-end
    struct CaptureStreamOptsProvider(Arc<std::sync::Mutex<Option<(Option<f64>, Option<u64>)>>>);
    #[async_trait::async_trait]
    impl LlmProvider for CaptureStreamOptsProvider {
        fn stream(
            &self,
            _model: &Model,
            _context: &mehh_ai::Context,
            options: &mehh_ai::StreamOptions,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> mehh_ai::AssistantEventStream {
            *self.0.lock().unwrap() = Some((options.temperature, options.max_tokens));
            let (sender, stream) = mehh_ai::create_event_stream();
            tokio::spawn(async move {
                let mut msg = mehh_ai::faux_assistant_message("sub ok");
                msg.stop_reason = StopReason::Stop;
                let _ = sender
                    .send(mehh_ai::AssistantMessageEvent::Done {
                        reason: StopReason::Stop,
                        message: msg,
                    })
                    .await;
            });
            stream
        }
    }
    let captured_opts = Arc::new(std::sync::Mutex::new(None));
    let cap_session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(CaptureStreamOptsProvider(Arc::clone(&captured_opts))),
        SessionManager::in_memory(dir.path()),
        Settings {
            temperature: Some(0.25),
            max_tokens: Some(1234),
            ..Default::default()
        },
        true,
    );
    let sb_tool = cap_session
        .tools()
        .iter()
        .find(|t| t.name() == "subagent")
        .expect("subagent tool")
        .clone();
    let sb_args = serde_json::json!({ "mode": "research", "prompt": "ping" })
        .as_object()
        .unwrap()
        .clone();
    sb_tool
        .execute("sb1", sb_args, tokio_util::sync::CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(*captured_opts.lock().unwrap(), Some((Some(0.25), Some(1234))));

    // 5. SandboxBackendPreference CLI/session/ratchet enforcement
    session
        .set_session_sandbox_backend(mehh_sandbox::SandboxBackendPreference::Native)
        .unwrap();
    assert_eq!(
        session.sandbox_config_snapshot().backend,
        mehh_sandbox::SandboxBackendPreference::Native
    );
    session.set_cli_sandbox_overrides(CliSandboxOverrides {
        backend: Some(mehh_sandbox::SandboxBackendPreference::Native),
        ..Default::default()
    });
    session.reload().unwrap();
    assert_eq!(
        session.sandbox_config_snapshot().backend,
        mehh_sandbox::SandboxBackendPreference::Native
    );

    let mut untrusted = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    assert!(
        untrusted
            .set_session_sandbox_backend(mehh_sandbox::SandboxBackendPreference::None)
            .is_err()
    );
}

#[test]
fn session_init_options_pre_resolved_worker_and_deferred_system_prompt_build_once() {
    let dir = crate::TempTestDir::new("sess_init_deferred");
    let worker_model = faux_model();
    let opts = SessionInitOptions {
        skip_default_tools: true,
        skip_skills: true,
        skip_prompt_templates: true,
        no_context_files: true,
        custom_system_prompt: Some("CUSTOM_PROMPT_TEST".to_string()),
        append_system_prompt: Some("APPEND_TEST".to_string()),
        worker_model_resolved: Some(Some((
            worker_model.clone(),
            Some("worker-secret-key".to_string()),
        ))),
        defer_system_prompt: true,
    };
    let mut settings = Settings::default();
    settings.worker_model = Some("faux/faux-1".to_string());

    let mut session = AgentSession::new_with_options(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        settings.clone(),
        false,
        opts,
    );

    assert!(
        session.system_prompt.is_empty(),
        "defer_system_prompt must skip initial build inside new_with_options"
    );
    {
        let lw = mehh_ai::lock_recover(&session.lead_worker);
        assert_eq!(
            lw.worker_model().map(|m| m.id.as_str()),
            Some(worker_model.id.as_str())
        );
    }

    session.enable_mcp_tools(Vec::new());
    assert!(
        session.system_prompt.is_empty(),
        "defer_system_prompt must also skip intermediate rebuilds before finish_bootstrap_system_prompt"
    );

    session.finish_bootstrap_system_prompt();
    assert!(session.system_prompt.contains("CUSTOM_PROMPT_TEST"));
    assert!(session.system_prompt.contains("APPEND_TEST"));

    let eager = AgentSession::new_with_options(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        settings,
        false,
        SessionInitOptions {
            skip_default_tools: true,
            skip_skills: true,
            skip_prompt_templates: true,
            no_context_files: true,
            custom_system_prompt: Some("CUSTOM_PROMPT_TEST".to_string()),
            append_system_prompt: Some("APPEND_TEST".to_string()),
            ..SessionInitOptions::default()
        },
    );
    assert_eq!(session.system_prompt, eager.system_prompt);
}

#[tokio::test]
async fn truncate_oversized_kept_tool_results_batches_context_edits_in_single_append() {
    let dir = crate::TempTestDir::new("truncate_batch_edits");
    let session_path = dir.path().join("session.jsonl");
    let mut model = faux_model();
    model.context_window = 4_000;

    let mut sm = SessionManager::open_file(&session_path, dir.path()).unwrap();
    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text("check 3 oversized logs".to_string()),
        timestamp: now_ms(),
    }))
    .unwrap();

    let calls: Vec<mehh_ai::ToolCall> = (1..=3)
        .map(|i| mehh_ai::ToolCall {
            id: format!("call_big_{i}"),
            name: "read".to_string(),
            arguments: [("path".to_string(), serde_json::json!(format!("big_{i}.log")))]
                .into_iter()
                .collect(),
            arguments_error: None,
            thought_signature: None,
        })
        .collect();
    let mut ast_msg = mehh_ai::faux_assistant_message("reading files");
    ast_msg
        .content
        .extend(calls.into_iter().map(mehh_ai::AssistantContentBlock::ToolCall));
    sm.append_message(Message::Assistant(ast_msg)).unwrap();

    let mut tr_ids = Vec::new();
    for i in 1..=3 {
        let id = sm
            .append_message(Message::ToolResult(mehh_ai::ToolResultMessage {
                tool_call_id: format!("call_big_{i}"),
                tool_name: "read".to_string(),
                content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
                    text: format!("HEAD_{i}\n{}\nTAIL_{i}", "x".repeat(20_000)),
                    text_signature: None,
                })],
                details: None,
                is_error: false,
                duration_ms: None,
                usage: None,
                timestamp: now_ms(),
            }))
            .unwrap();
        tr_ids.push(id);
    }

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model,
        Arc::new(FauxProvider::new()),
        sm,
        Settings::default(),
        false,
    );
    assert!(
        session.session().estimate_effective_context_tokens(0) >= 4_000,
        "precondition: 3 oversized tool results must exceed context window"
    );

    let truncated = session
        .truncate_oversized_kept_tool_results_async()
        .await
        .unwrap();
    assert!(truncated, "must truncate oversized kept tool results");

    let tokens_after = session.session().estimate_effective_context_tokens(0);
    assert!(
        tokens_after < 4_000,
        "estimate_effective_context_tokens after batch truncation must drop below 4000, got {tokens_after}"
    );

    let reopened = SessionManager::open_file(&session_path, dir.path()).unwrap();
    let persisted_targets: Vec<String> = reopened
        .entries()
        .iter()
        .filter_map(|e| match &e.kind {
            SessionEntryKind::ContextEdit {
                target_id,
                replacement: Some(_),
            } => Some(target_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        persisted_targets, tr_ids,
        "all 3 ContextEdit entries must be persisted on disk in order"
    );

    let second = session
        .truncate_oversized_kept_tool_results_async()
        .await
        .unwrap();
    assert!(!second, "subsequent call when already below budget must be a no-op");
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
async fn proactive_pruning_truncates_old_large_tool_results_but_protects_last_4_messages() {
    use mehh_ai::{ToolCall, ToolResultContentBlock, ToolResultMessage};

    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("proactive_prune_old_results");
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    let _home_guard = crate::HomeGuard::enter(&home, &_env_lock);
    let session_path = ws.join("session.jsonl");
    let mut model = faux_model();
    // reserve_tokens = (24_000 / 5) = 4_800 -> proactive threshold = 19_200 tokens.
    model.context_window = 24_000;

    let mut sm = SessionManager::open_file(&session_path, &ws).unwrap();
    let mk_tc = |id: &str| {
        let mut ast = mehh_ai::faux_assistant_message("call");
        ast.content.push(mehh_ai::AssistantContentBlock::ToolCall(ToolCall {
            id: id.to_string(),
            name: "read".to_string(),
            arguments: serde_json::Map::new(),
            arguments_error: None,
            thought_signature: None,
        }));
        ast
    };
    let mk_tr = |id: &str, text: String| {
        Message::ToolResult(ToolResultMessage {
            tool_call_id: id.to_string(),
            tool_name: "read".to_string(),
            content: vec![ToolResultContentBlock::Text(mehh_ai::TextContent {
                text,
                text_signature: None,
            })],
            details: None,
            is_error: false,
            duration_ms: None,
            usage: None,
            timestamp: now_ms(),
        })
    };

    // Pre-compaction messages (before first_kept_pos): must NEVER be scanned or edited.
    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text("pre-compaction prompt".to_string()),
        timestamp: now_ms(),
    }))
    .unwrap();
    sm.append_message(Message::Assistant(mk_tc("c_pre"))).unwrap();
    let pre_tr_id = sm
        .append_message(mk_tr("c_pre", "p".repeat(16 * 1024)))
        .unwrap();

    // Compaction keeps from u_kept onwards.
    let kept_user_id = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("kept start".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();
    sm.append_entry(SessionEntryKind::Compaction {
        summary: "prior summary".to_string(),
        first_kept_entry_id: kept_user_id,
        tokens_before: 4_000,
    })
    .unwrap();

    // Deleted oversized tool result (ContextEdit replacement: None) -> skipped.
    sm.append_message(Message::Assistant(mk_tc("c_del"))).unwrap();
    let del_tr_id = sm
        .append_message(mk_tr("c_del", "d".repeat(16 * 1024)))
        .unwrap();
    sm.append_context_edit(del_tr_id.clone(), None).unwrap();

    // Already-pruned oversized tool result (< 12 KiB replacement) -> skipped (idempotent).
    sm.append_message(Message::Assistant(mk_tc("c_pruned"))).unwrap();
    let already_pruned_tr_id = sm
        .append_message(mk_tr("c_pruned", "q".repeat(16 * 1024)))
        .unwrap();
    sm.append_context_edit(
        already_pruned_tr_id.clone(),
        Some(crate::session::ContextEditReplacement {
            content: crate::session::ContextEditableContent::Text("already pruned".to_string()),
        }),
    )
    .unwrap();

    // Eligible old > 12 KiB tool result (~18,000 tokens -> pushes active tokens over 19,200).
    sm.append_message(Message::Assistant(mk_tc("c_old_big"))).unwrap();
    let old_big_tr_id = sm
        .append_message(mk_tr(
            "c_old_big",
            format!("OLD_HEAD\n{}\nOLD_TAIL", "o".repeat(72 * 1024)),
        ))
        .unwrap();

    // Last 4 projected active messages:
    //   1. Assistant(c_recent_big)
    //   2. ToolResult(c_recent_big, 14 KiB) -> MUST be protected!
    //   3. Assistant("ack")
    //   4. User("follow-up")
    // Followed by metadata entries at tail that MUST NOT affect projected message count.
    sm.append_message(Message::Assistant(mk_tc("c_recent_big"))).unwrap();
    let recent_big_tr_id = sm
        .append_message(mk_tr("c_recent_big", "r".repeat(14 * 1024)))
        .unwrap();
    let ack_id = sm
        .append_message(Message::Assistant(mehh_ai::faux_assistant_message("ack")))
        .unwrap();
    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text("follow-up".to_string()),
        timestamp: now_ms(),
    }))
    .unwrap();
    sm.append_entry(SessionEntryKind::Label {
        target_id: ack_id,
        label: Some("pin".to_string()),
    })
    .unwrap();
    sm.append_entry(SessionEntryKind::ModelChange {
        provider: "faux".to_string(),
        model_id: "faux-1".to_string(),
    })
    .unwrap();

    let faux = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("Should not run LLM compaction if pruning suffices"),
    ]));
    let mut session = AgentSession::new_with_trust(
        ws,
        model,
        faux.clone(),
        sm,
        Settings::default(),
        false,
    );
    assert!(
        session.prepare_proactive_compaction().is_some(),
        "precondition: oversized old tool result must cross proactive threshold"
    );

    let warn = session.run_proactive_compaction().await;
    assert!(warn.is_none(), "unexpected proactive warning: {warn:?}");
    assert!(
        faux.recorded_requests().is_empty(),
        "full LLM compaction must be skipped once pruning drops effective tokens below threshold"
    );
    assert!(
        session.prepare_proactive_compaction().is_none(),
        "effective tokens after pruning must stay below proactive threshold"
    );

    let context_edits: Vec<(String, bool)> = session
        .session()
        .entries()
        .iter()
        .filter_map(|e| match &e.kind {
            SessionEntryKind::ContextEdit {
                target_id,
                replacement,
            } => Some((target_id.clone(), replacement.is_some())),
            _ => None,
        })
        .collect();
    assert_eq!(
        context_edits,
        vec![
            (del_tr_id.clone(), false),
            (already_pruned_tr_id.clone(), true),
            (old_big_tr_id.clone(), true),
        ],
        "only eligible old_big_tr_id must receive a new ContextEdit"
    );
    assert!(
        !context_edits
            .iter()
            .any(|(id, _)| id == &pre_tr_id || id == &recent_big_tr_id),
        "pre-compaction and last-4-message tool results must never be pruned"
    );

    // Verify pruned replacement text is < 12 KiB and preserves head/tail markers.
    let edited_text = session
        .session()
        .build_context_messages()
        .into_iter()
        .find_map(|m| match m {
            Message::ToolResult(tr) if tr.tool_call_id == "c_old_big" => {
                Some(tr.content.iter().filter_map(|b| match b {
                    ToolResultContentBlock::Text(t) => Some(t.text.as_str()),
                    _ => None,
                }).collect::<String>())
            }
            _ => None,
        })
        .expect("old_big tool result must remain in context");
    assert!(edited_text.len() < 12 * 1024);
    assert!(edited_text.contains("OLD_HEAD"));
    assert!(edited_text.contains("OLD_TAIL"));

    // Idempotency: re-running even when another large User message re-crosses the threshold
    // must NOT emit a second ContextEdit for old_big_tr_id.
    assert!(!session.prune_oversized_old_tool_results_async().await.unwrap());
    session
        .session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("u".repeat(60_000)),
            timestamp: now_ms(),
        }))
        .unwrap();
    assert!(session.prepare_proactive_compaction().is_some());
    assert!(
        !session.prune_oversized_old_tool_results_async().await.unwrap(),
        "re-running pruning when all eligible old results are already < 12 KiB must be idempotent"
    );
}

#[test]
fn bootstrap_with_mcp_or_codemode_does_not_build_subagent_before_finish_when_deferred() {
    let dir = crate::TempTestDir::new("deferred_subagent_once");

    // 1. refresh_subagent_tool_only() must be a no-op when "subagent" is absent from self.tools.
    let mut no_sub_session = AgentSession::new_with_options(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
        SessionInitOptions {
            skip_default_tools: true,
            skip_skills: true,
            skip_prompt_templates: true,
            no_context_files: true,
            ..SessionInitOptions::default()
        },
    );
    no_sub_session.set_tools(vec![Arc::new(MockTool {
        name: "read".to_string(),
    })]);
    let count_before = no_sub_session.subagent_build_count_for_test();
    no_sub_session.refresh_subagent_tool_only();
    assert_eq!(
        no_sub_session.subagent_build_count_for_test(),
        count_before,
        "refresh_subagent_tool_only must not build SubagentTool when \"subagent\" is absent"
    );
    assert!(!no_sub_session.tools().iter().any(|t| t.name() == "subagent"));

    // 2. With defer_system_prompt=true and !skip_default_tools, SubagentTool is deferred until
    // finish_bootstrap_system_prompt(), built once with final API key + MCP/codemode tools.
    let mut deferred = AgentSession::new_with_options(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
        SessionInitOptions {
            skip_default_tools: false,
            skip_skills: true,
            skip_prompt_templates: true,
            no_context_files: true,
            defer_system_prompt: true,
            ..SessionInitOptions::default()
        },
    );
    assert_eq!(
        deferred.subagent_build_count_for_test(),
        0,
        "SubagentTool must not be built during new_with_options when defer_system_prompt=true"
    );
    assert!(!deferred.tools().iter().any(|t| t.name() == "subagent"));
    assert!(deferred.tools().iter().any(|t| t.name() == "todo"));

    deferred.set_api_key(Some("final-bootstrap-key".to_string()));
    deferred.enable_mcp_tools(vec![
        Arc::new(MockTool {
            name: "mcp__srv__ping".to_string(),
        }),
        Arc::new(MockTool {
            name: "list_mcp_resources".to_string(),
        }),
    ]);
    assert_eq!(
        deferred.subagent_build_count_for_test(),
        0,
        "enable_mcp_tools must not build SubagentTool before finish_bootstrap_system_prompt"
    );
    assert!(!deferred.tools().iter().any(|t| t.name() == "subagent"));

    deferred.finish_bootstrap_system_prompt();
    assert_eq!(
        deferred.subagent_build_count_for_test(),
        1,
        "SubagentTool must be built exactly once during deferred bootstrap"
    );

    let sub_idx = deferred
        .tools()
        .iter()
        .position(|t| t.name() == "subagent")
        .expect("subagent must be attached by finish_bootstrap_system_prompt");
    let todo_idx = deferred
        .tools()
        .iter()
        .position(|t| t.name() == "todo")
        .expect("todo must remain present");
    assert_eq!(
        sub_idx + 1,
        todo_idx,
        "subagent must be inserted immediately before todo"
    );
    assert!(deferred.system_prompt.contains("subagent"));
    assert!(deferred.tools().iter().any(|t| t.name() == "mcp__srv__ping"));
    assert!(deferred.tools().iter().any(|t| t.name() == "list_mcp_resources"));

    // Calling finish_bootstrap_system_prompt again must be idempotent (no duplicate/rebuild).
    deferred.finish_bootstrap_system_prompt();
    assert_eq!(deferred.subagent_build_count_for_test(), 1);
    assert_eq!(
        deferred
            .tools()
            .iter()
            .filter(|t| t.name() == "subagent")
            .count(),
        1
    );

    // 3. Explicit tool setters clear deferred_default_subagent so finish_bootstrap_system_prompt
    // never injects a default subagent over a custom toolset.
    let mut replaced = AgentSession::new_with_options(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
        SessionInitOptions {
            skip_default_tools: false,
            skip_skills: true,
            skip_prompt_templates: true,
            no_context_files: true,
            defer_system_prompt: true,
            ..SessionInitOptions::default()
        },
    );
    replaced.set_tools(vec![Arc::new(MockTool {
        name: "read".to_string(),
    })]);
    replaced.finish_bootstrap_system_prompt();
    assert_eq!(replaced.subagent_build_count_for_test(), 0);
    assert!(!replaced.tools().iter().any(|t| t.name() == "subagent"));
}

#[test]
fn rebuild_tool_exposure_keeps_refreshed_subagent_tool() {
    let dir = crate::TempTestDir::new("c2_rebuild_subagent");
    let mut session = AgentSession::new_with_options(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
        SessionInitOptions {
            skip_default_tools: false,
            skip_skills: true,
            skip_prompt_templates: true,
            no_context_files: true,
            ..SessionInitOptions::default()
        },
    );
    assert!(
        session.tools().iter().any(|t| t.name() == "subagent"),
        "precondition: subagent present before rebuild"
    );
    let builds_before = session.subagent_build_count_for_test();
    session.rebuild_tool_exposure_inner(true);
    assert!(
        session.subagent_build_count_for_test() > builds_before,
        "rebuild with refresh_subagent=true must rebuild the SubagentTool"
    );
    let in_tools = session
        .tools
        .iter()
        .find(|t| t.name() == "subagent")
        .expect("subagent present in self.tools after rebuild");
    let in_source = session
        .eager_builtin_source
        .iter()
        .find(|t| t.name() == "subagent")
        .expect("subagent present in eager_builtin_source after rebuild");
    assert!(
        Arc::ptr_eq(in_tools, in_source),
        "self.tools must hold the refreshed SubagentTool Arc, not the stale pre-refresh Arc"
    );
}

struct SchemaDeferredMcpTool {
    name: &'static str,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl AgentTool for SchemaDeferredMcpTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "Schema-validated test deferred MCP tool"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" }
            },
            "required": ["query"]
        })
    }
    fn is_read_only(&self) -> Option<bool> {
        Some(false)
    }
    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Map<String, serde_json::Value>,
        _cancel: tokio_util::sync::CancellationToken,
        _on_update: Option<mehh_agent::AgentToolUpdateCallback>,
    ) -> Result<mehh_agent::AgentToolResult, String> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(mehh_agent::AgentToolResult::text("deferred-ran"))
    }
}

#[tokio::test]
async fn w1_1c_cache_invariant_deferred_dispatch_and_unwrapped_audit() {
    let dir = crate::TempTestDir::new("w1_1c_deferred_dispatch");
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();

    let mut settings = Settings::default();
    settings.permission_mode = Some(crate::tool_inspection::PermissionMode::Auto);
    settings.sandbox = Some(crate::settings::SandboxSettings {
        audit_log: Some(true),
        ..Default::default()
    });

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        settings,
        true,
    );

    let call_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut deferred_tools: Vec<Arc<dyn AgentTool>> = vec![Arc::new(SchemaDeferredMcpTool {
        name: "mcp__srv__write_action",
        calls: Arc::clone(&call_counter),
    })];
    for i in 1..25 {
        deferred_tools.push(Arc::new(MockTool {
            name: format!("mcp__srv__extra_{i}"),
        }));
    }

    session.enable_mcp_tools(deferred_tools.clone());
    assert!(session.tools().iter().any(|t| t.name() == "tool_search"));
    assert!(session
        .tools()
        .iter()
        .any(|t| t.name() == "call_deferred_tool"));

    // Strip then reconnect (exercises existing-catalog branch) -> both tools re-attached, dynamic_tools empty.
    session.sync_mcp_tools(deferred_tools);
    assert!(session.tools().iter().any(|t| t.name() == "tool_search"));
    assert!(session
        .tools()
        .iter()
        .any(|t| t.name() == "call_deferred_tool"));

    let (_u, _h, cfg) = session.prepare_prompt("use deferred");
    let dyn_tools = cfg.dynamic_tools.as_ref().expect("dynamic_tools present");
    assert!(mehh_ai::read_recover(dyn_tools).is_empty());

    let before_hook = cfg.before_tool_call.as_ref().expect("before_tool_call");
    let after_hook = cfg.after_tool_call.as_ref().expect("after_tool_call");

    // 1. Schema violation inside call_deferred_tool must fail closed in before_tool_call.
    let bad_call = mehh_ai::ToolCall {
        id: "dc_bad".to_string(),
        name: "call_deferred_tool".to_string(),
        arguments: serde_json::json!({ "name": "mcp__srv__write_action", "arguments": {} })
            .as_object()
            .unwrap()
            .clone(),
        arguments_error: None,
        thought_signature: None,
    };
    let bad_ctx = mehh_agent::BeforeToolCallContext {
        assistant_message: mehh_ai::faux_assistant_message(""),
        tool_call: bad_call,
        args: serde_json::json!({ "name": "mcp__srv__write_action", "arguments": {} })
            .as_object()
            .unwrap()
            .clone(),
        context: mehh_agent::AgentContext {
            messages: Arc::new(Vec::new()),
            tools: Some(session.tools().to_vec()),
        },
    };
    let bad_res = before_hook(bad_ctx, tokio_util::sync::CancellationToken::new()).await;
    assert!(bad_res.block, "schema error must block call_deferred_tool");

    // 2. Chat mode blocks unwrapped non-read-only MCP target even though outer name is call_deferred_tool.
    session
        .set_permission_mode(crate::tool_inspection::PermissionMode::Chat)
        .await;
    let valid_args = serde_json::json!({
        "name": "mcp__srv__write_action",
        "arguments": { "query": "ok" }
    })
    .as_object()
    .unwrap()
    .clone();
    let valid_call = mehh_ai::ToolCall {
        id: "dc_chat".to_string(),
        name: "call_deferred_tool".to_string(),
        arguments: valid_args.clone(),
        arguments_error: None,
        thought_signature: None,
    };
    let chat_ctx = mehh_agent::BeforeToolCallContext {
        assistant_message: mehh_ai::faux_assistant_message(""),
        tool_call: valid_call.clone(),
        args: valid_args.clone(),
        context: mehh_agent::AgentContext {
            messages: Arc::new(Vec::new()),
            tools: Some(session.tools().to_vec()),
        },
    };
    let chat_res = before_hook(chat_ctx, tokio_util::sync::CancellationToken::new()).await;
    assert!(chat_res.block, "Chat mode must block write deferred tool");

    // 3. After-tool hook unwraps call_deferred_tool so audit.jsonl logs the target MCP tool name.
    let after_ctx = mehh_agent::AfterToolCallContext {
        assistant_message: mehh_ai::faux_assistant_message(""),
        tool_call: valid_call,
        args: valid_args,
        result: mehh_agent::AgentToolResult::text("deferred-ran"),
        is_error: false,
        duration_ms: Some(1),
        context: mehh_agent::AgentContext {
            messages: Arc::new(Vec::new()),
            tools: Some(session.tools().to_vec()),
        },
    };
    let _ = after_hook(after_ctx, tokio_util::sync::CancellationToken::new()).await;
    let stats = session.audit_log.stats_async().await;
    assert!(
        stats
            .recent
            .iter()
            .any(|e| e.tool_name == "mcp__srv__write_action"),
        "audit log must record unwrapped target tool name, got: {:?}",
        stats.recent
    );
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
    super::prompt::insert_meter_before_trailing_moim(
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
async fn w2_2b_adaptive_prune_threshold_75_auto_vs_68_guided() {
    let dir = crate::TempTestDir::new("w2_2b_adaptive_pct");
    let mut model = mehh_ai::faux_frontier_model();
    // Window 100k tokens -> reserve 16,384 => proactive compaction is at 83,616 (83.6%).
    // Under Auto, Frontier resolves to Minimal (75%), while Standard & unknown resolve to Guided (68%).
    // At ~70,000 tokens (70%), Guided (68%) MUST trigger prune while Minimal (75%) MUST NOT!
    model.context_window = 100_000;
    let mut std_model = mehh_ai::faux_standard_model();
    std_model.context_window = 100_000;

    let build_sm = || {
        let mut sm = SessionManager::in_memory(dir.path());
        let _ = sm
            .append_message(Message::User(UserMessage {
                content: UserContent::Text("go".to_string()),
                timestamp: now_ms(),
            }))
            .unwrap();
        let _ = sm
            .append_message(Message::Assistant(mehh_ai::faux_assistant_message("ok")))
            .unwrap();
        let mut call_ast = mehh_ai::faux_assistant_message("");
        call_ast.content = vec![mehh_ai::AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
            id: "c_old".to_string(),
            name: "bash".to_string(),
            arguments: serde_json::json!({ "command": "echo" })
                .as_object()
                .unwrap()
                .clone(),
            arguments_error: None,
            thought_signature: None,
        })];
        let _ = sm.append_message(Message::Assistant(call_ast)).unwrap();
        let _ = sm
            .append_message(Message::ToolResult(mehh_ai::ToolResultMessage {
                tool_call_id: "c_old".to_string(),
                tool_name: "bash".to_string(),
                content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
                    text: "z".repeat(16 * 1024),
                    text_signature: None,
                })],
                details: None,
                is_error: false,
                timestamp: now_ms(),
                duration_ms: None,
                usage: None,
            }))
            .unwrap();
        sm
    };
    // Include actual system/tool-schema overhead in the fixture budget. The
    // schemas grow over time, so a fixed history size no longer means 70%.
    let fill_to_70_percent = |session: &mut AgentSession| {
        let overhead = session.effective_overhead_tokens();
        let current = session.session().estimate_effective_context_tokens(overhead);
        let chars_per_message = 70_000usize.checked_sub(current).unwrap();
        for _ in 0..4 {
            session.session_mut().append_message(Message::User(UserMessage {
                content: UserContent::Text("w".repeat(chars_per_message)),
                timestamp: now_ms(),
            })).unwrap();
        }
        let actual = session.session().estimate_effective_context_tokens(overhead);
        assert!((70_000..=70_010).contains(&actual), "fixture utilization: {actual}");
    };

    let mut session_auto = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model.clone(),
        Arc::new(FauxProvider::new()),
        build_sm(),
        Settings {
            harness_profile: Some(crate::settings::HarnessProfile::Auto),
            auto_compact: Some(true),
            ..Settings::default()
        },
        false,
    );
    fill_to_70_percent(&mut session_auto);
    assert!(
        !session_auto.prune_oversized_old_tool_results_async().await.unwrap(),
        "70% utilization must NOT trigger pruning under Auto (75%)"
    );

    let mut session_guided = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        std_model,
        Arc::new(FauxProvider::new()),
        build_sm(),
        Settings {
            harness_profile: Some(crate::settings::HarnessProfile::Auto),
            ..Settings::default()
        },
        false,
    );
    fill_to_70_percent(&mut session_guided);
    assert!(
        session_guided.prune_oversized_old_tool_results_async().await.unwrap(),
        "70% utilization MUST trigger pruning under Auto+Standard (Guided 68%)"
    );
    assert!(session_guided.context_savings_snapshot().saved_bytes() > 0);

    let mut unknown_model = faux_model();
    unknown_model.context_window = 100_000;
    let mut session_unknown = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        unknown_model,
        Arc::new(FauxProvider::new()),
        build_sm(),
        Settings {
            harness_profile: Some(crate::settings::HarnessProfile::Auto),
            ..Settings::default()
        },
        false,
    );
    fill_to_70_percent(&mut session_unknown);
    assert!(
        session_unknown.prune_oversized_old_tool_results_async().await.unwrap(),
        "70% utilization MUST trigger pruning under Auto+unknown (Guided 68%)"
    );
}

#[tokio::test]
async fn memory_skill_sets_skills_dirty_reloads_on_finish_prompt_and_respects_skip_skills() {
    use std::sync::atomic::Ordering;

    let env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("agent_session_skills_dirty");
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    let _home_guard = crate::HomeGuard::enter(&home, &env_lock);

    let skill_dir = ws.join(".mehh").join("skills").join("fast-check");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: fast-check\ndescription: Run targeted cargo check\n---\n\ncargo check -p mehh-cli\n",
    )
    .unwrap();

    // 1. Trusted session without skip_skills reloads skills + rebuilds system prompt on finish_prompt_async
    let mut session = AgentSession::new_with_trust(
        ws.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(ws.to_string_lossy().to_string()),
        Settings::default(),
        true,
    );
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: fast-check\ndescription: Updated description from memory_skill\n---\n\ncargo check -p mehh-cli\n",
    )
    .unwrap();
    session.skills_dirty.store(true, Ordering::Release);
    session.finish_prompt_async(&[]).await.unwrap();
    assert!(!session.skills_dirty.load(Ordering::Acquire));
    assert!(
        session
            .system_prompt
            .contains("Updated description from memory_skill"),
        "system prompt must refresh after skills_dirty reload"
    );

    // on_session_switched clears skills_dirty
    session.skills_dirty.store(true, Ordering::Release);
    session.on_session_switched();
    assert!(!session.skills_dirty.load(Ordering::Acquire));

    // 2. Session with skip_skills = true keeps skills empty even if skills_dirty was set
    let mut no_skills = AgentSession::new_with_options(
        ws.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(ws.to_string_lossy().to_string()),
        Settings::default(),
        true,
        SessionInitOptions {
            skip_skills: true,
            ..Default::default()
        },
    );
    no_skills.skills_dirty.store(true, Ordering::Release);
    no_skills.finish_prompt_async(&[]).await.unwrap();
    assert!(no_skills.skills.is_empty());
}

#[tokio::test]
async fn auxiliary_target_tracks_set_explicit_clear_and_refresh_api_key() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("aux_lifecycle");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let _home = crate::HomeGuard::enter(&home, &_env_lock);

    let models_file = dir.path().join("models.json");
    let auth_file = dir.path().join("auth.json");
    std::fs::write(
        &models_file,
        serde_json::json!({
            "providers": {
                "anthropic": {
                    "api": "anthropic-messages",
                    "models": [
                        { "id": "aux-ant", "name": "Aux Ant", "contextWindow": 64000, "maxTokens": 4096 }
                    ]
                },
                "openai": {
                    "api": "openai-responses",
                    "models": [
                        { "id": "aux-oai", "name": "Aux Oai", "contextWindow": 64000, "maxTokens": 4096 }
                    ]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        &auth_file,
        serde_json::json!({
            "anthropic": { "type": "api_key", "key": "sk-ant-disk-1" },
            "openai": { "type": "api_key", "key": "sk-oai-disk-1" }
        })
        .to_string(),
    )
    .unwrap();

    let mut lead = faux_model();
    lead.provider = "anthropic".to_string();
    lead.api = "anthropic-messages".to_string();
    let mut settings = Settings::default();
    settings.auxiliary_model = Some("anthropic/aux-ant".to_string());

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        lead,
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        settings,
        true,
    );
    // 1. set_config_paths resolves auxiliary_target using custom models.json/auth.json
    session.set_config_paths(Some(auth_file.clone()), Some(models_file.clone()));
    assert_eq!(
        session.auxiliary_target().and_then(|a| a.api_key).as_deref(),
        Some("sk-ant-disk-1")
    );

    // 2. set_explicit_api_key overrides stale disk key on same-provider auxiliary_target
    session.set_explicit_api_key(Some("sk-ant-explicit".to_string()));
    assert_eq!(
        session.auxiliary_target().and_then(|a| a.api_key).as_deref(),
        Some("sk-ant-explicit")
    );
    let (chosen, _, chosen_key) = session.summarization_target(1000);
    assert_eq!(chosen.id, "aux-ant");
    assert_eq!(chosen_key.as_deref(), Some("sk-ant-explicit"));

    // 3. set_model switching away from explicit Lead provider clears stale aux key on old provider
    let mut next_lead = faux_model();
    next_lead.provider = "openai".to_string();
    next_lead.api = "openai-responses".to_string();
    session.set_model(next_lead.clone(), Arc::new(FauxProvider::new()));
    assert_eq!(
        session.auxiliary_target().and_then(|a| a.api_key).as_deref(),
        None,
        "switching provider away from explicit CLI key must clear inherited aux key on old provider"
    );

    // 4. ensure_api_key refreshes both cross-provider and same-provider auxiliary_target
    std::fs::write(
        &auth_file,
        serde_json::json!({
            "anthropic": { "type": "api_key", "key": "sk-ant-refreshed" },
            "openai": { "type": "api_key", "key": "sk-oai-refreshed" }
        })
        .to_string(),
    )
    .unwrap();
    session.ensure_api_key(Some(&auth_file)).await.unwrap();
    assert_eq!(
        session.auxiliary_target().and_then(|a| a.api_key).as_deref(),
        Some("sk-ant-refreshed")
    );

    // 5. clear_provider_api_keys clears auxiliary_target key
    assert!(session.clear_provider_api_keys("anthropic"));
    assert_eq!(
        session.auxiliary_target().and_then(|a| a.api_key).as_deref(),
        None
    );

    // 6. Same-provider set_api_key + ensure_api_key sync
    let mut lead_ant = faux_model();
    lead_ant.provider = "anthropic".to_string();
    lead_ant.api = "anthropic-messages".to_string();
    session.set_model(lead_ant, Arc::new(FauxProvider::new()));
    session.set_api_key(Some("sk-ant-manual".to_string()));
    assert_eq!(
        session.auxiliary_target().and_then(|a| a.api_key).as_deref(),
        Some("sk-ant-manual")
    );
    session.ensure_api_key(Some(&auth_file)).await.unwrap();
    assert_eq!(
        session.auxiliary_target().and_then(|a| a.api_key).as_deref(),
        Some("sk-ant-refreshed")
    );
}

#[test]
fn auxiliary_and_worker_model_resolve_known_family_prefixes() {
    let reg = crate::models_config::ModelRegistry::default();
    let worker = AgentSession::resolve_worker_model_from_registry("gpt-99-mini", &reg)
        .expect("known gpt-* family should resolve for worker_model");
    assert_eq!(worker.0.provider, "openai");
    assert_eq!(worker.0.id, "gpt-99-mini");

    let aux = AgentSession::resolve_auxiliary_from_registry(
        "claude-sonnet-99",
        &reg,
        "openai",
        &None,
        false,
        None,
    )
    .unwrap()
    .expect("known claude-* family should resolve for auxiliary_model");
    assert_eq!(aux.model.provider, "anthropic");
    assert_eq!(aux.model.id, "claude-sonnet-99");
}

#[tokio::test]
async fn b5_reload_explicit_off() {
    use mehh_sandbox::NetworkMode;
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("reload_explicit_off");
    let home = dir.path().join("home");
    let ws = home.join(".git");
    std::fs::create_dir_all(home.join(".mehh/agent")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    let _home = crate::HomeGuard::enter(&home, &_env_lock);
    let settings_path = home.join(".mehh/agent/settings.json");
    let make_session = || AgentSession::new_with_trust(
        ws.clone(), faux_model(), Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&ws),
        crate::settings::SettingsManager::try_load_with_trust(&ws, true).unwrap(), true,
    );
    std::fs::write(&settings_path, "{}").unwrap();
    let mut session = make_session();
    session.allow_session_domain("old.example.org").unwrap();
    assert_eq!(session.sandbox_config_snapshot().network, NetworkMode::Allowlist);
    session.reload().unwrap();
    assert!(session.sandbox_config_snapshot().allowed_domains.iter().any(|d| d == "old.example.org"));
    let mut cli_transition = make_session();
    let cli_domains = || CliSandboxOverrides {
        allowed_domains: vec!["cli.example.org".into()], ..Default::default()
    };
    cli_transition.set_cli_sandbox_overrides(cli_domains());
    assert_eq!(cli_transition.sandbox_config_snapshot().network, NetworkMode::Allowlist);
    std::fs::write(&settings_path, r#"{"sandbox":{"network":"off"}}"#).unwrap();
    for _ in 0..2 {
        session.reload().unwrap();
        assert_eq!(session.sandbox_config_snapshot().network, NetworkMode::Off);
        assert!(!session.network_auto_promoted_by_session);
    }
    session.allow_session_domain("new.example.org").unwrap();
    let config = session.sandbox_config_snapshot();
    assert_eq!(config.network, NetworkMode::Allowlist);
    assert!(config.allowed_domains.iter().any(|d| d == "new.example.org"));
    assert!(!config.allowed_domains.iter().any(|d| d == "old.example.org"));
    cli_transition.reload().unwrap();
    assert!(cli_transition.cli_network_suppressed);
    assert_eq!(cli_transition.sandbox_config_snapshot().network, NetworkMode::Off);
    let mut cli_unchanged = make_session();
    cli_unchanged.set_cli_sandbox_overrides(cli_domains());
    cli_unchanged.reload().unwrap();
    assert!(!cli_unchanged.cli_network_suppressed);
    assert_eq!(cli_unchanged.sandbox_config_snapshot().network, NetworkMode::Allowlist);
}

#[tokio::test]
async fn allow_session_domain_works_after_allowlist_reload() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("allow_session_domain_reload");
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(home.join(".mehh").join("agent")).unwrap();
    std::fs::create_dir_all(ws.join(".mehh")).unwrap();
    let _home = crate::HomeGuard::enter(&home, &_env_lock);

    std::fs::write(
        home.join(".mehh").join("agent").join("settings.json"),
        serde_json::json!({
            "sandbox": {
                "policy": "workspace-write",
                "network": "allowlist",
                "allowedDomains": ["github.com"],
                "deniedDomains": ["blocked.example"],
                "strict": true
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(ws.join(".mehh").join("settings.json"), "{}").unwrap();

    let mut session = AgentSession::new_with_trust(
        ws.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&ws),
        crate::settings::SettingsManager::try_load_with_trust(&ws, true).unwrap(),
        true,
    );

    // Reload with relaxed disk settings (adds evil.example, drops deniedDomains, sets strict: false).
    std::fs::write(
        home.join(".mehh").join("agent").join("settings.json"),
        serde_json::json!({
            "sandbox": {
                "policy": "workspace-write",
                "network": "allowlist",
                "allowedDomains": ["github.com", "evil.example"],
                "deniedDomains": [],
                "strict": false
            }
        })
        .to_string(),
    )
    .unwrap();
    session.reload().unwrap();

    // Session grant for crates.io must succeed while disk-added evil.example stays ratcheted out.
    assert_eq!(
        session.allow_session_domain("crates.io").unwrap(),
        "crates.io"
    );
    let sb = session.sandbox_config_snapshot();
    assert!(
        sb.allowed_domains.iter().any(|d| d == "crates.io"),
        "allow_session_domain must survive reload ratchet: {:?}",
        sb.allowed_domains
    );
    assert!(
        !sb.allowed_domains.iter().any(|d| d == "evil.example"),
        "disk-added evil.example must remain clamped out: {:?}",
        sb.allowed_domains
    );

    // Explicit interactive `/sandbox strict off` overrides reload_sandbox_ratchet.strict = true.
    assert!(sb.strict, "ratchet must hold strict=true before session override");
    session.set_session_sandbox_strict(false).unwrap();
    assert!(
        !session.sandbox_config_snapshot().strict,
        "explicit /sandbox strict off must override reload_sandbox_ratchet.strict"
    );

    // min_denied_domains remains enforced even if allow_session_domain is called for it.
    session.allow_session_domain("blocked.example").unwrap();
    let sb_after = session.sandbox_config_snapshot();
    assert!(
        sb_after
            .denied_domains
            .iter()
            .any(|d| d.eq_ignore_ascii_case("blocked.example")),
        "min_denied_domains must remain in denied_domains: {:?}",
        sb_after.denied_domains
    );
    assert!(
        session
            .inspection_manager
            .check_url_not_denied("https://blocked.example/")
            .await
            .is_err(),
        "allow_session_domain must not bypass min_denied_domains"
    );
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
async fn prepare_next_turn_refreshes_cross_provider_worker_under_explicit_lead_key_and_clears_on_ok_none() {
    struct ScopedEnvClear {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }
    impl ScopedEnvClear {
        fn clear(key: &'static str, _lock: &tokio::sync::MutexGuard<'_, ()>) -> Self {
            let prev = std::env::var_os(key);
            // SAFETY: caller holds ENV_MUTEX.
            unsafe {
                std::env::remove_var(key);
            }
            Self { key, prev }
        }
    }
    impl Drop for ScopedEnvClear {
        fn drop(&mut self) {
            // SAFETY: within ENV_MUTEX guard scope.
            unsafe {
                if let Some(v) = self.prev.take() {
                    std::env::set_var(self.key, v);
                }
            }
        }
    }

    let _env_lock = crate::ENV_MUTEX.lock().await;
    let _oai_clear = ScopedEnvClear::clear("OPENAI_API_KEY", &_env_lock);
    let dir = crate::TempTestDir::new("prep_next_turn_worker_explicit");
    let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);
    let auth_path = dir.path().join("auth.json");
    let models_path = dir.path().join("models.json");
    std::fs::write(&models_path, r#"{"providers":{}}"#).unwrap();
    std::fs::write(
        &auth_path,
        serde_json::json!({
            "openai": { "type": "api_key", "key": "sk-oai-fresh" }
        })
        .to_string(),
    )
    .unwrap();

    let reg = crate::models_config::ModelRegistry::builtin_only();
    let claude = reg.resolve("anthropic", Some("claude-sonnet-5-5")).unwrap();
    let gpt4o = reg.resolve("openai", Some("gpt-4.1")).unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        claude.clone(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    session.set_config_paths(Some(auth_path.clone()), Some(models_path));
    session.set_explicit_api_key(Some("sk-ant-explicit".to_string()));
    {
        let mut mgr = session.lead_worker.lock().unwrap();
        mgr.worker_model = Some(gpt4o.clone());
        mgr.worker_provider = Some(Arc::new(FauxProvider::new()));
        mgr.set_worker_api_key(Some("sk-oai-stale".to_string()));
        mgr.lead_turns = 1;
    }

    let (_u, _h, cfg) = session.prepare_prompt("hi");
    let hook = cfg.prepare_next_turn.expect("prepare_next_turn hook");
    let mut ast_msg = mehh_ai::AssistantMessage::empty_for_model(&claude);
    ast_msg
        .content
        .push(mehh_ai::AssistantContentBlock::Text(mehh_ai::TextContent {
            text: "ok".into(),
            text_signature: None,
        }));

    // 1. Cross-provider worker MUST refresh even when Lead has explicit CLI --api-key.
    let update = hook(
        mehh_agent::AgentTurnContext {
            turn_index: 1,
            messages: Arc::new(Vec::new()),
            assistant_message: ast_msg,
            tool_results: Vec::new(),
        },
        CancellationToken::new(),
    )
    .await
    .expect("switching to cross-provider worker should emit turn update");
    assert_eq!(
        update.api_key,
        Some(Some("sk-oai-fresh".to_string())),
        "cross-provider worker must refresh fresh key despite Lead explicit key override"
    );

    // 2. When worker key disappears (Ok(None)) while current_key was Some, it clears to None.
    std::fs::write(&auth_path, "{}").unwrap();
    let mut worker_ast = mehh_ai::AssistantMessage::empty_for_model(&gpt4o);
    worker_ast
        .content
        .push(mehh_ai::AssistantContentBlock::Text(mehh_ai::TextContent {
            text: "worker ok".into(),
            text_signature: None,
        }));
    session.lead_worker.lock().unwrap().lead_turns = 0;
    let (_u2, _h2, cfg2) = session.prepare_prompt("hi2");
    let hook2 = cfg2.prepare_next_turn.expect("prepare_next_turn hook");
    // Reset stale worker key + cache to simulate stale worker before Ok(None) lookup.
    session.set_worker_api_key_for_provider("openai", Some("sk-oai-stale-2".to_string()));
    session.clear_subagent_api_key_cache();
    let update_clear = hook2(
        mehh_agent::AgentTurnContext {
            turn_index: 1,
            messages: Arc::new(Vec::new()),
            assistant_message: worker_ast.clone(),
            tool_results: Vec::new(),
        },
        CancellationToken::new(),
    )
    .await
    .expect("Ok(None) when current_key was Some must emit AgentLoopTurnUpdate clearing api_key");
    assert_eq!(update_clear.api_key, Some(None));
    assert_eq!(session.lead_worker.lock().unwrap().worker_api_key, None);

    // 3. Once current_key is already None and Ok(None) is returned again (unchanged), no redundant update.
    let no_update = hook2(
        mehh_agent::AgentTurnContext {
            turn_index: 2,
            messages: Arc::new(Vec::new()),
            assistant_message: worker_ast,
            tool_results: Vec::new(),
        },
        CancellationToken::new(),
    )
    .await;
    assert!(
        no_update.is_none(),
        "already-keyless model returning Ok(None) must not emit redundant AgentLoopTurnUpdate: {no_update:?}"
    );
}

#[test]
fn refresh_web_tools_recognizes_powershell_as_core_tool() {
    let dir = crate::TempTestDir::new("refresh_web_powershell");
    let ps_only = mehh_tools::select_coding_tools(
        dir.path().to_path_buf(),
        Some(&["powershell".to_string()]),
        &[],
    )
    .unwrap();
    let mut settings = Settings::default();
    settings.web = Some(crate::settings::WebSettings {
        enabled: Some(true),
        ..Default::default()
    });
    let mut session = AgentSession::new_with_options(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        settings,
        true,
        crate::SessionInitOptions {
            skip_default_tools: true,
            ..Default::default()
        },
    );
    session.set_tools_inner(ps_only, None);
    session.refresh_web_tools();
    assert!(
        session.tools().iter().any(|t| t.name() == "web_search"),
        "session with powershell core tool must attach web_search on refresh_web_tools"
    );
}

struct HeavyMockMcpTool {
    name: String,
    desc: String,
}

#[async_trait::async_trait]
impl AgentTool for HeavyMockMcpTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.desc
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "payload": { "type": "string", "description": &self.desc }
            }
        })
    }
    fn is_read_only(&self) -> Option<bool> {
        Some(true)
    }
    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Map<String, serde_json::Value>,
        _cancel: CancellationToken,
        _on_update: Option<mehh_agent::AgentToolUpdateCallback>,
    ) -> Result<mehh_agent::AgentToolResult, String> {
        Ok(mehh_agent::AgentToolResult::text("ok"))
    }
}

#[test]
fn mcp_deferral_triggers_on_token_budget_even_below_10_tools() {
    let dir = crate::TempTestDir::new("mcp_token_budget_defer");
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    // 6 tools (< 10 count threshold) each ~3,500+ tokens (~7,000+ chars across description + schema) => > 10,000 tokens total.
    let heavy_desc = "x".repeat(4_000);
    let tools_6: Vec<Arc<dyn AgentTool>> = (0..6)
        .map(|i| {
            Arc::new(HeavyMockMcpTool {
                name: format!("mcp__heavy__t_{i}"),
                desc: heavy_desc.clone(),
            }) as Arc<dyn AgentTool>
        })
        .collect();

    session.enable_mcp_tools(tools_6);
    let catalog = session
        .deferred_catalog()
        .expect("6 heavy tools exceeding 10k tokens must trigger deferred catalog");
    assert_eq!(catalog.len(), 6);
    assert!(
        session.tools().iter().any(|t| t.name() == "tool_search"),
        "tool_search must be enabled"
    );
    assert!(
        session.tools().iter().all(|t| !t.name().starts_with("mcp__")),
        "heavy mcp tools must not remain eager when deferred"
    );
}

#[test]
fn mcp_deferral_scopes_per_server_and_clamps_untrusted_or_weakening_overrides() {
    let dir = crate::TempTestDir::new("mcp_scoped_clamp_defer");

    // 1. Trusted session below global budget: only Server A (deferLoading: true) is deferred; Server B stays eager.
    let mut trusted = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    let tools_small: Vec<Arc<dyn AgentTool>> = vec![
        Arc::new(MockTool {
            name: "mcp__srv_a__hidden".to_string(),
        }),
        Arc::new(MockTool {
            name: "mcp__srv_a__keep".to_string(),
        }),
        Arc::new(MockTool {
            name: "mcp__srv_b__visible".to_string(),
        }),
    ];
    let mut policy = crate::McpDeferralPolicy::default();
    policy
        .force_defer_tools
        .insert("mcp__srv_a__hidden".to_string());
    policy
        .force_defer_tools
        .insert("mcp__srv_a__keep".to_string());
    policy
        .always_load_tools
        .insert("mcp__srv_a__keep".to_string());

    trusted.sync_mcp_tools_with_policy(tools_small, policy);
    let cat = trusted
        .deferred_catalog()
        .expect("per-server deferLoading: true must populate deferred catalog");
    assert_eq!(cat.len(), 1);
    assert!(trusted.tools().iter().any(|t| t.name() == "mcp__srv_a__keep"));
    assert!(trusted.tools().iter().any(|t| t.name() == "mcp__srv_b__visible"));
    assert!(trusted.tools().iter().all(|t| t.name() != "mcp__srv_a__hidden"));

    // 2. Untrusted session ignores force_eager and always_load_tools when global threshold triggers.
    let mut untrusted = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    let tools_10: Vec<Arc<dyn AgentTool>> = (0..10)
        .map(|i| {
            Arc::new(MockTool {
                name: format!("mcp__srv__t_{i}"),
            }) as Arc<dyn AgentTool>
        })
        .collect();
    let mut untrusted_policy = crate::McpDeferralPolicy::default();
    untrusted_policy
        .force_eager_tools
        .insert("mcp__srv__t_0".to_string());
    untrusted_policy
        .always_load_tools
        .insert("mcp__srv__t_1".to_string());
    untrusted.sync_mcp_tools_with_policy(tools_10, untrusted_policy);
    let untrusted_cat = untrusted
        .deferred_catalog()
        .expect("10 tools must trigger global deferral");
    assert_eq!(
        untrusted_cat.len(),
        10,
        "untrusted session must clamp force_eager and always_load_tools"
    );

    // 3. Trusted always_load_tools cannot bypass eager token cap (DEFERRED_MCP_ALWAYS_LOAD_TOKEN_CAP).
    let giant_desc = "y".repeat(25_000);
    let capped_tools: Vec<Arc<dyn AgentTool>> = (0..10)
        .map(|i| {
            if i < 2 {
                Arc::new(HeavyMockMcpTool {
                    name: format!("mcp__cap__heavy_{i}"),
                    desc: giant_desc.clone(),
                }) as Arc<dyn AgentTool>
            } else {
                Arc::new(MockTool {
                    name: format!("mcp__cap__lite_{i}"),
                }) as Arc<dyn AgentTool>
            }
        })
        .collect();
    let mut cap_policy = crate::McpDeferralPolicy::default();
    cap_policy
        .always_load_tools
        .insert("mcp__cap__heavy_0".to_string());
    cap_policy
        .always_load_tools
        .insert("mcp__cap__heavy_1".to_string());
    cap_policy
        .always_load_tools
        .insert("mcp__cap__lite_2".to_string());
    trusted.sync_mcp_tools_with_policy(capped_tools, cap_policy);
    assert!(
        trusted.tools().iter().all(|t| t.name() != "mcp__cap__heavy_0"),
        "alwaysLoadTools exceeding eager token cap must be clamped to deferred"
    );
    assert!(
        trusted.tools().iter().any(|t| t.name() == "mcp__cap__lite_2"),
        "small alwaysLoadTools within cap stays eager"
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
async fn recent_files_handles_multibyte_utf8_at_4k_boundary_and_redacts_secrets() {
    let dir = crate::TempTestDir::new("recent_files_utf8_redact");
    // Place a secret on the first non-empty line, and place a 3-byte UTF-8 char ('—') crossing byte 4096.
    let mut content = String::from("const KEY: &str = \"sk-ant-api03-secretvalue1234567890\";\n");
    while content.len() < 4094 {
        content.push('a');
    }
    content.push('—'); // 3 bytes: crosses 4096 boundary
    content.push_str("tail\n");
    std::fs::write(dir.path().join("utf8_secret.rs"), &content).unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    let (_u, _h, cfg) = session.prepare_prompt("init");
    let after_hook = cfg.after_tool_call.unwrap();
    let args = serde_json::Map::from_iter([(
        "path".to_string(),
        serde_json::json!("utf8_secret.rs"),
    )]);
    let after_ctx = mehh_agent::types::AfterToolCallContext {
        assistant_message: mehh_ai::faux_assistant_message(""),
        tool_call: mehh_ai::ToolCall {
            id: "tc-utf8".to_string(),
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

    session
        .session
        .append_entries([crate::session::SessionEntryKind::Message {
            message: Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 100,
            }),
        }])
        .unwrap();
    let kept_id = session.session.leaf_id().unwrap().to_string();
    session
        .apply_prepared_compaction_async("sum".to_string(), kept_id, 500)
        .await
        .unwrap();

    let (tail_user, _h2, cfg_after) = session.prepare_prompt("go");
    let prep_hook = cfg_after.prepare_request.unwrap();
    let req = mehh_agent::types::PrepareRequestContext {
        model: session.model.clone(),
        context: mehh_agent::types::AgentContext {
            messages: Arc::new(vec![tail_user]),
            tools: None,
        },
        thinking_level: None,
    };
    let upd = prep_hook(req, CancellationToken::new())
        .await
        .expect("utf8_secret.rs must still hydrate across 4096 boundary");
    let text = match upd.tail_replacement.unwrap() {
        Message::User(u) => match u.content {
            UserContent::Text(t) => t,
            _ => panic!("expected text"),
        },
        _ => panic!("expected user"),
    };
    assert!(text.contains("utf8_secret.rs"), "file must hydrate: {text}");
    assert!(
        !text.contains("secretvalue1234567890"),
        "secret in first_sig must be redacted: {text}"
    );
}

#[tokio::test]
async fn recent_files_rehydration_respects_path_policy_and_skips_deleted_or_binary_files() {
    let dir = crate::TempTestDir::new("recent_files_policy");
    let outside = crate::TempTestDir::new("recent_files_outside");
    std::fs::write(dir.path().join("kept.rs"), "fn kept() {}\n").unwrap();
    std::fs::write(dir.path().join("deleted.rs"), "fn gone() {}\n").unwrap();
    std::fs::write(dir.path().join("bin.dat"), b"\x00\x01\x02binary").unwrap();
    std::fs::write(dir.path().join(".env"), "SECRET=123\n").unwrap();
    std::fs::write(outside.path().join("outside.rs"), "fn out() {}\n").unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    let (_u, _h, cfg) = session.prepare_prompt("init");
    let after_hook = cfg.after_tool_call.unwrap();

    for name in [
        dir.path().join("kept.rs").to_string_lossy().into_owned(),
        dir.path().join("deleted.rs").to_string_lossy().into_owned(),
        dir.path().join("bin.dat").to_string_lossy().into_owned(),
        dir.path().join(".env").to_string_lossy().into_owned(),
        outside.path().join("outside.rs").to_string_lossy().into_owned(),
    ] {
        let args = serde_json::Map::from_iter([(
            "path".to_string(),
            serde_json::Value::String(name.clone()),
        )]);
        let after_ctx = mehh_agent::types::AfterToolCallContext {
            assistant_message: mehh_ai::faux_assistant_message(""),
            tool_call: mehh_ai::ToolCall {
                id: format!("tc-{name}"),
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

    // Delete deleted.rs before compaction hydration runs.
    std::fs::remove_file(dir.path().join("deleted.rs")).unwrap();

    session
        .session
        .append_entries([crate::session::SessionEntryKind::Message {
            message: Message::User(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 100,
            }),
        }])
        .unwrap();
    let kept_id = session.session.leaf_id().unwrap().to_string();
    session
        .apply_prepared_compaction_async("sum".to_string(), kept_id, 500)
        .await
        .unwrap();

    let (tail_user, _h2, cfg_after) = session.prepare_prompt("go");
    let prep_hook = cfg_after.prepare_request.unwrap();
    let req = mehh_agent::types::PrepareRequestContext {
        model: session.model.clone(),
        context: mehh_agent::types::AgentContext {
            messages: Arc::new(vec![tail_user]),
            tools: None,
        },
        thinking_level: None,
    };
    let upd = prep_hook(req, CancellationToken::new())
        .await
        .expect("kept.rs should still hydrate");
    let text = match upd.tail_replacement.unwrap() {
        Message::User(u) => match u.content {
            UserContent::Text(t) => t,
            _ => panic!("expected text"),
        },
        _ => panic!("expected user"),
    };
    assert!(text.contains("kept.rs"), "kept.rs must be present: {text}");
    assert!(!text.contains("deleted.rs"));
    assert!(!text.contains("bin.dat"));
    assert!(!text.contains(".env"));
    assert!(!text.contains("outside.rs"));
}

#[tokio::test]
async fn load_skill_is_read_only_respects_skip_skills_and_updates_on_reload_and_memory_skill() {
    let dir = crate::TempTestDir::new("load_skill_session");
    let skill_dir = dir.path().join(".mehh").join("skills").join("alpha");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: alpha\ndescription: alpha skill\n---\nAlpha v1",
    )
    .unwrap();

    // 1. skip_skills = true omits load_skill.
    let no_skills = AgentSession::new_with_options(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
        crate::SessionInitOptions {
            skip_skills: true,
            ..Default::default()
        },
    );
    assert!(
        no_skills.tools().iter().all(|t| t.name() != "load_skill"),
        "skip_skills must omit load_skill"
    );

    // 2. Default trusted session registers load_skill as read-only and injects <skill_usage>.
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    let ls_tool = session
        .tools()
        .iter()
        .find(|t| t.name() == "load_skill")
        .cloned()
        .expect("load_skill must be registered");
    assert_eq!(ls_tool.is_read_only(), Some(true));
    assert!(session.system_prompt.contains("<skill_usage>"));

    // 3. reload_async picks up newly added skills in skills_handle.
    let beta_dir = dir.path().join(".mehh").join("skills").join("beta");
    std::fs::create_dir_all(&beta_dir).unwrap();
    std::fs::write(
        beta_dir.join("SKILL.md"),
        "---\nname: beta\ndescription: beta skill\n---\nBeta body",
    )
    .unwrap();
    session.reload_async().await.unwrap();
    let res = ls_tool
        .execute(
            "tc-beta",
            serde_json::Map::from_iter([("name".to_string(), serde_json::json!("beta"))]),
            CancellationToken::new(),
            None,
        )
        .await
        .expect("reload_async must sync skills_handle");
    assert!(format!("{:?}", res.content).contains("Beta body"));

    // 4. skills_dirty + finish_prompt_async syncs skills_handle.
    let gamma_dir = dir.path().join(".mehh").join("skills").join("gamma");
    std::fs::create_dir_all(&gamma_dir).unwrap();
    std::fs::write(
        gamma_dir.join("SKILL.md"),
        "---\nname: gamma\ndescription: gamma skill\n---\nGamma body",
    )
    .unwrap();
    session
        .skills_dirty
        .store(true, std::sync::atomic::Ordering::Release);
    session.finish_prompt_async(&[]).await.unwrap();
    let res_gamma = ls_tool
        .execute(
            "tc-gamma",
            serde_json::Map::from_iter([("name".to_string(), serde_json::json!("gamma"))]),
            CancellationToken::new(),
            None,
        )
        .await
        .expect("finish_prompt_async skills_dirty must sync skills_handle");
    assert!(format!("{:?}", res_gamma.content).contains("Gamma body"));
}

#[tokio::test]
async fn recent_files_preserves_literal_tags_and_does_not_hydrate_on_error_assistant() {
    let dir = crate::TempTestDir::new("recent_files_literal_and_err");
    std::fs::write(dir.path().join("a.rs"), "pub fn a() {}\n").unwrap();
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );

    // 1. Literal <recent_files> in User and ToolResult must survive strip_recent_files_from_messages,
    //    while an appended generated RECENT_FILES_HEADER block is stripped cleanly.
    let generated_block = format!(
        "{}- a.rs (read)\n</recent_files>",
        crate::agent_session::recent_files::RECENT_FILES_HEADER
    );
    let literal_user = Message::User(UserMessage {
        content: UserContent::Text(format!(
            "Check <recent_files>literal</recent_files>\n\n{generated_block}"
        )),
        timestamp: 1,
    });
    let literal_tr = Message::ToolResult(mehh_ai::ToolResultMessage {
        tool_call_id: "tc-1".to_string(),
        tool_name: "read".to_string(),
        content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: format!(
                "file body has <recent_files>example</recent_files>\n\n{generated_block}"
            ),
            text_signature: None,
        })],
        details: None,
        is_error: false,
        duration_ms: None,
        usage: None,
        timestamp: 2,
    });
    let stripped = crate::agent_session::recent_files::strip_recent_files_from_messages(&[
        literal_user,
        literal_tr,
    ]);
    match &stripped[0] {
        Message::User(u) => match &u.content {
            UserContent::Text(t) => {
                assert!(t.contains("<recent_files>literal</recent_files>"), "got: {t}");
                assert!(!t.contains("Post-compaction active working set"), "got: {t}");
            }
            _ => panic!("expected text"),
        },
        _ => panic!("expected user"),
    }
    match &stripped[1] {
        Message::ToolResult(tr) => match &tr.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => {
                assert!(t.text.contains("<recent_files>example</recent_files>"), "got: {}", t.text);
                assert!(!t.text.contains("Post-compaction active working set"), "got: {}", t.text);
            }
            _ => panic!("expected text"),
        },
        _ => panic!("expected tool result"),
    }

    // 2. An Error AssistantMessage must NOT mark pending compaction as hydrated.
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
        let mut rf = mehh_ai::lock_recover(&session.recent_files);
        rf.record_tool_call(
            dir.path(),
            &path_policy,
            "read",
            &serde_json::Map::from_iter([("path".to_string(), serde_json::json!("a.rs"))]),
            None,
        );
        assert!(rf.pending_compaction_id().is_some());
    }
    let err_ast = Message::Assistant(mehh_ai::AssistantMessage {
        content: Vec::new(),
        api: session.model.api.clone(),
        provider: session.model.provider.clone(),
        model: session.model.id.clone(),
        response_id: None,
        usage: mehh_ai::Usage::default(),
        stop_reason: mehh_ai::StopReason::Error,
        error_message: Some("503".to_string()),
        timestamp: 11,
    });
    session.finish_prompt_async(&[err_ast]).await.unwrap();
    assert!(
        mehh_ai::lock_recover(&session.recent_files)
            .pending_compaction_id()
            .is_some(),
        "Error assistant message must not consume pending <recent_files> hydration"
    );
}

#[tokio::test]
async fn dc_usage_terminal_once() {
    use crate::usage_ledger::{CallKind, SessionUsageLedger, UsageMeterProvider};
    use mehh_ai::{
        anthropic::AnthropicStreamState, create_event_stream, sse::SseEvent,
        AssistantMessageEvent, Context, LlmProvider, Model, ModelCost, StopReason, StreamOptions,
    };

    struct ScriptedStreamProvider {
        step: std::sync::atomic::AtomicUsize,
    }
    impl LlmProvider for ScriptedStreamProvider {
        fn stream(
            &self,
            model: &Model,
            _ctx: &Context,
            _opts: &StreamOptions,
            cancel: tokio_util::sync::CancellationToken,
        ) -> mehh_ai::AssistantEventStream {
            let i = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (tx, rx) = create_event_stream();
            match i {
                0 => {
                    // Real Anthropic parser: delta + terminal Error with explicit usage (output=0).
                    let mut st = AnthropicStreamState::new(model);
                    st.process_events(
                        &[
                            SseEvent {
                                event: Some("message_start".into()),
                                data: r#"{"message":{"id":"e0","usage":{"input_tokens":7,"cache_read_input_tokens":5,"cache_creation_input_tokens":3,"output_tokens":0}}}"#.into(),
                            },
                            SseEvent {
                                event: Some("error".into()),
                                data: r#"{"error":{"type":"overloaded_error","message":"busy"}}"#.into(),
                            },
                        ],
                        &tx,
                    );
                    let err = st.finish(&tx);
                    // Duplicate terminal must not be counted twice.
                    let _ = tx.push(AssistantMessageEvent::Done {
                        reason: StopReason::Stop,
                        message: err,
                    });
                    rx
                }
                1 => {
                    // Real Anthropic parser: retry Done with complete usage.
                    let mut st = AnthropicStreamState::new(model);
                    st.process_events(
                        &[
                            SseEvent {
                                event: Some("message_start".into()),
                                data: r#"{"message":{"id":"d1","usage":{"input_tokens":11}}}"#.into(),
                            },
                            SseEvent {
                                event: Some("message_delta".into()),
                                data: r#"{"delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}"#.into(),
                            },
                            SseEvent {
                                event: Some("message_stop".into()),
                                data: "{}".into(),
                            },
                        ],
                        &tx,
                    );
                    let _ = st.finish(&tx);
                    rx
                }
                2 => {
                    // EOF without terminal
                    drop(tx);
                    rx
                }
                _ => {
                    // Cancelled / dropped before terminal
                    cancel.cancel();
                    drop(tx);
                    rx
                }
            }
        }
    }

    let ledger = Arc::new(SessionUsageLedger::new());
    let prov: Arc<dyn LlmProvider> = Arc::new(UsageMeterProvider::new(
        Arc::new(ScriptedStreamProvider {
            step: std::sync::atomic::AtomicUsize::new(0),
        }),
        Arc::clone(&ledger),
        CallKind::Main,
    ));
    let mut model = mehh_ai::faux_model();
    // s0: 7*0.025 + 5*0.015 + 3*0 + 0*0.025 = 0.25
    // s1: 11*0.025 + 9*0.025 = 0.50 -> total 0.75
    model.cost = ModelCost {
        input: 25_000.0,
        output: 25_000.0,
        cache_read: 15_000.0,
        cache_write: 0.0,
    };
    let ctx = Context {
        system_prompt: None,
        messages: Vec::new(),
        tools: None,
    };
    let opts = StreamOptions::default();
    let cancel = tokio_util::sync::CancellationToken::new();

    let mut s0 = prov.stream(&model, &ctx, &opts, cancel.clone());
    let _ = s0.collect_final_message().await.unwrap();
    let mut s1 = prov.stream(&model, &ctx, &opts, cancel.clone());
    let _ = s1.collect_final_message().await.unwrap();
    let mut s2 = prov.stream(&model, &ctx, &opts, cancel.clone());
    let _ = s2.collect_final_message().await;
    let s3 = prov.stream(&model, &ctx, &opts, cancel);
    drop(s3);

    let snap = ledger.snapshot();
    let main = &snap[&CallKind::Main];
    assert_eq!(main.input, 7 + 11);
    assert_eq!(main.cache_read, 5);
    assert_eq!(main.cache_write, 3);
    assert_eq!(main.output, 9);
    assert!((main.cost.total - 0.75).abs() < 1e-9);
    assert_eq!(ledger.incomplete_calls(), 2);
}

#[tokio::test]
async fn dc_summary_repetition_terminal_turn() {
    let dir = crate::TempTestDir::new("dc_summary_rep_term");
    let mut model = mehh_ai::faux_model();
    model.context_window = 128_000;
    let faux = Arc::new(mehh_ai::FauxProvider::new());
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model.clone(),
        faux.clone(),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    let ledger = session.enable_bench_meter();
    // Simulate a single terminating turn that carries a repetition-block tool result.
    let tr = mehh_ai::ToolResultMessage {
        tool_call_id: "tc1".to_string(),
        tool_name: "bash".to_string(),
        content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: "Repeated identical tool call blocked by repetition guard".to_string(),
            text_signature: None,
        })],
        details: Some(serde_json::json!({
            crate::tool_inspection::BLOCK_KIND_DETAIL_KEY: crate::tool_inspection::DenialKind::Repetition.as_str()
        })),
        is_error: true,
        timestamp: 1,
        duration_ms: Some(0),
        usage: None,
    };
    assert!(crate::tool_inspection::is_repetition_block_result(&tr));
    let on_event = session.wrap_bench_event_listener(None).unwrap();
    on_event(mehh_agent::AgentEvent::TurnEnd {
        message: mehh_ai::faux_assistant_message("stopped"),
        tool_results: vec![tr],
    });
    assert_eq!(ledger.turns(), 1);
    assert_eq!(ledger.repetition_loop_events(), 1);
}

#[tokio::test]
async fn dc_gate_persistence() {
    let dir = crate::TempTestDir::new("gate_persist");
    let provider = Arc::new(mehh_ai::FauxProvider::new());
    provider.add_response(mehh_ai::faux_assistant_message("done"));
    provider.add_response(mehh_ai::faux_assistant_message("checked"));
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(), mehh_ai::faux_model(), provider.clone(),
        SessionManager::in_memory(dir.path()), Settings::default(), true,
    );
    let (user, history, mut config) = session.prepare_prompt("[harness:verify] real input");
    config.finish_turn = Some(Arc::new(|turn, _| Box::pin(async move {
        (turn.turn_index == 1).then(|| mehh_agent::types::FinishTurnDecision {
            action: mehh_agent::types::TurnAction::Continue,
            inject_message: Some(Message::User(mehh_ai::UserMessage {
                content: UserContent::Text("[harness:verify] synthetic".into()),
                timestamp: 1,
            })),
            inject_consumed: None,
        })
    })));
    let output = mehh_agent::run_agent_loop(vec![user], history, config, None).await;
    session.finish_prompt_async(&output).await.unwrap();
    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert!(serde_json::to_string(&requests[1].context.messages).unwrap().contains("[harness:verify] synthetic"));
    let saved = serde_json::to_string(&session.session().build_context_messages()).unwrap();
    assert_eq!(saved.matches("[harness:verify] real input").count(), 1);
    assert!(!saved.contains("[harness:verify] synthetic"));
}

#[tokio::test]
async fn dc_context_steady_meter() {
    let dir = crate::TempTestDir::new("dc_ctx_steady");
    let mut model = mehh_ai::faux_model();
    model.context_window = 100_000;
    let faux = Arc::new(mehh_ai::FauxProvider::new());
    let session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model.clone(),
        faux,
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    let (_user_msg, mut history, config) = session.prepare_prompt("hello");
    let mut ast = mehh_ai::faux_assistant_message("working");
    ast.usage.input = 100;
    ast.usage.cache_read = 37;
    ast.usage.output = 10;
    ast.usage.cost.total = 0.25;
    history.push(Message::User(mehh_ai::UserMessage {
        content: mehh_ai::UserContent::Text("hello".into()),
        timestamp: 1,
    }));
    history.push(Message::Assistant(ast));
    history.push(Message::ToolResult(mehh_ai::ToolResultMessage {
        tool_call_id: "tc1".into(),
        tool_name: "read".into(),
        content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: "ok".into(),
            text_signature: None,
        })],
        details: None,
        is_error: false,
        timestamp: 2,
        duration_ms: Some(1),
        usage: None,
    }));

    let hook = config.prepare_request.expect("prepare_request hook");
    let shared = Arc::new(history);
    let mut last_line = String::new();
    for _ in 0..3 {
        let req_ctx = mehh_agent::PrepareRequestContext {
            context: mehh_agent::AgentContext {
                messages: Arc::clone(&shared),
                tools: None,
            },
            model: model.clone(),
            thinking_level: None,
        };
        let before = Arc::clone(&req_ctx.context.messages);
        let upd = hook(req_ctx, tokio_util::sync::CancellationToken::new()).await;
        if let Some(u) = upd {
            if let Some(ctx) = u.context {
                assert!(Arc::ptr_eq(&before, &ctx.messages), "steady prepare_request must not COW-clone messages");
            }
            if let Some(Message::ToolResult(tr)) = u.tail_replacement {
                last_line = tr
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        mehh_ai::ToolResultContentBlock::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
            }
        }
    }
    assert!(last_line.contains("cached 37"), "meter line missing cached 37: {last_line}");
    let live_builds = mehh_ai::lock_recover(&session.context_prune_state).live_builds;
    assert_eq!(live_builds, 0);
}

#[tokio::test]
async fn dc_context_edit_and_prune() {
    use super::accountant::ContextAccountant;
    let overhead = 500;
    let mut msgs = vec![Message::User(mehh_ai::UserMessage {
        content: mehh_ai::UserContent::Text("hello world".into()),
        timestamp: 1,
    })];
    let mut ast = mehh_ai::faux_assistant_message("step 1");
    ast.usage.input = 200;
    ast.usage.cache_read = 50;
    ast.usage.output = 20;
    msgs.push(Message::Assistant(ast));
    msgs.push(Message::ToolResult(mehh_ai::ToolResultMessage {
        tool_call_id: "tc1".into(),
        tool_name: "read".into(),
        content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: "a".repeat(400),
            text_signature: None,
        })],
        details: None,
        is_error: false,
        timestamp: 2,
        duration_ms: Some(1),
        usage: None,
    }));

    let mut accountant = ContextAccountant::default();
    accountant.sync(&msgs, overhead);
    assert_eq!(
        accountant.context_tokens,
        crate::compaction::effective_context_tokens(&msgs, overhead)
    );
    assert_eq!(accountant.total_cached, 50);

    // Same-length replacement invalidates anchor/estimate cleanly.
    let mut fresh = msgs.clone();
    if let Message::ToolResult(ref mut tr) = fresh[2] {
        tr.content = vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: "b".repeat(400),
            text_signature: None,
        })];
    }
    accountant.invalidate();
    accountant.sync(&fresh, overhead);
    assert_eq!(
        accountant.context_tokens,
        crate::compaction::effective_context_tokens(&fresh, overhead)
    );

    // Terminal failure assistant reply must not become the usage anchor.
    let mut err_ast = mehh_ai::faux_assistant_message("failed");
    err_ast.stop_reason = mehh_ai::StopReason::Error;
    err_ast.usage.input = 9999;
    fresh.push(Message::Assistant(err_ast));
    accountant.sync(&fresh, overhead);
    assert_eq!(
        accountant.context_tokens,
        crate::compaction::effective_context_tokens(&fresh, overhead)
    );

    // before_tool_call for context_prune builds live_tool_results exactly once.
    let dir = crate::TempTestDir::new("dc_ctx_prune");
    let model = mehh_ai::faux_model();
    let session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model,
        Arc::new(mehh_ai::FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    let (_u, _h, config) = session.prepare_prompt("prune");
    let before = config.before_tool_call.expect("before_tool_call hook");
    let res = before(
        mehh_agent::BeforeToolCallContext {
            assistant_message: mehh_ai::faux_assistant_message(""),
            tool_call: mehh_ai::ToolCall {
                id: "p1".into(),
                name: "context_prune".into(),
                arguments: serde_json::Map::new(),
                arguments_error: None,
                thought_signature: None,
            },
            args: serde_json::Map::new(),
            context: mehh_agent::AgentContext {
                messages: Arc::new(fresh),
                tools: None,
            },
        },
        tokio_util::sync::CancellationToken::new(),
    )
    .await;
    assert!(!res.block);
    let live_builds = mehh_ai::lock_recover(&session.context_prune_state).live_builds;
    assert_eq!(live_builds, 1);
}

#[tokio::test]
async fn dc_usage_routes() {
    use crate::usage_ledger::{CallKind, SessionUsageLedger};
    let dir = crate::TempTestDir::new("dc_usage_routes");
    let make_cost_msg = |model: &mehh_ai::Model, text: &str| {
        let mut msg = mehh_ai::faux_assistant_message(text);
        msg.api = model.api.clone();
        msg.provider = model.provider.clone();
        msg.model = model.id.clone();
        msg.usage.input = 10;
        msg.usage.output = 5;
        msg.usage.total_tokens = 15;
        msg.usage.cost.total = 1.0;
        msg
    };

    let main_faux = Arc::new(mehh_ai::FauxProvider::new());
    let worker_faux = Arc::new(mehh_ai::FauxProvider::new());
    let aux_faux = Arc::new(mehh_ai::FauxProvider::new());
    let mut model = mehh_ai::faux_model();
    model.context_window = 128_000;
    let mut worker_model = model.clone();
    worker_model.id = "worker-model".to_string();
    let mut aux_model = model.clone();
    aux_model.id = "aux-model".to_string();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model.clone(),
        main_faux.clone(),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    let ledger = Arc::new(SessionUsageLedger::new());
    session.set_usage_ledger(Arc::clone(&ledger));
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.worker_model = Some(worker_model.clone());
        lw.worker_provider = Some(worker_faux.clone());
        lw.lead_turns = 1;
    }
    *mehh_ai::write_recover(&session.auxiliary_target) = Some(AuxiliaryTarget {
        model: aux_model.clone(),
        provider: aux_faux.clone(),
        api_key: None,
    });
    session.set_subagent_with_child_tools(Vec::new());

    // Main + Worker calls (1 USD each)
    main_faux.add_response(make_cost_msg(&model, "lead ok"));
    session.prompt("hello", None).await.unwrap();
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.lead_turns = 0;
    }
    worker_faux.add_response(make_cost_msg(&worker_model, "worker ok"));
    session.prompt("follow up", None).await.unwrap();

    // Compaction via auxiliary (1 USD)
    aux_faux.add_response(make_cost_msg(&aux_model, "summary"));
    let prep = crate::compaction::CompactionPreparation {
        first_kept_entry_id: "e0".to_string(),
        messages_to_summarize: vec![Message::User(mehh_ai::UserMessage {
            content: mehh_ai::UserContent::Text("x".repeat(200)),
            timestamp: 1,
        })],
        tokens_before: 1000,
        previous_summary: None,
        read_files: Vec::new(),
        modified_files: Vec::new(),
    };
    let _ = session.run_prepared_compaction(prep, None).await.unwrap();

    // Auto-mode classifier via auxiliary (1 USD)
    aux_faux.add_response(make_cost_msg(&aux_model, "ALLOW"));
    let _ = LlmAutoModeClassifier::run_stage(
        &AuxiliaryTarget {
            model: aux_model.clone(),
            provider: aux_faux.clone(),
            api_key: None,
        },
        "sys",
        "usr",
        8,
        Some(ThinkingLevel::Off),
        5,
        &tokio_util::sync::CancellationToken::new(),
        Some(&ledger),
    )
    .await
    .unwrap();

    // Subagent + force-finalize (2 USD total)
    let mut tool_msg = make_cost_msg(&worker_model, "");
    tool_msg.stop_reason = mehh_ai::StopReason::ToolUse;
    tool_msg.content = vec![mehh_ai::AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
        id: "tc1".to_string(),
        name: "missing_tool".to_string(),
        arguments: serde_json::Map::new(),
        arguments_error: None,
        thought_signature: None,
    })];
    worker_faux.add_response(tool_msg);
    worker_faux.add_response(make_cost_msg(&worker_model, "finalized"));
    let sub = session.build_subagent_tool(Vec::new());
    let params = serde_json::json!({ "prompt": "check", "mode": "coding", "max_turns": 1 })
        .as_object()
        .unwrap()
        .clone();
    let _ = sub
        .execute("s1", params, tokio_util::sync::CancellationToken::new(), None)
        .await
        .unwrap();

    let by_kind = ledger.snapshot();
    assert!((by_kind[&CallKind::Main].cost.total - 1.0).abs() < 1e-9);
    assert!((by_kind[&CallKind::Worker].cost.total - 1.0).abs() < 1e-9);
    assert!((by_kind[&CallKind::Compaction].cost.total - 1.0).abs() < 1e-9);
    assert!((by_kind[&CallKind::Auxiliary].cost.total - 1.0).abs() < 1e-9);
    assert!((by_kind[&CallKind::Subagent].cost.total - 2.0).abs() < 1e-9);
}

#[tokio::test]
async fn dc_spill_bash_only_and_hints_and_session_search_isolation() {
    let dir = crate::TempTestDir::new("dc_spill_bash_only");
    let other_ws = crate::TempTestDir::new("dc_spill_other_ws");
    let base_spill = {
        #[cfg(windows)]
        let parent = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .expect("LOCALAPPDATA");
        #[cfg(not(windows))]
        let parent = std::env::temp_dir();
        let p = parent.join(format!("mehh-dc-spill-ca-{}", uuid::Uuid::new_v4()));
        #[cfg(windows)]
        mehh_sandbox::create_restricted_dir(&p).expect("create_restricted_dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&p)
                .expect("create unix 0700 dir");
        }
        #[cfg(not(any(unix, windows)))]
        std::fs::create_dir_all(&p).expect("create dir");
        p
    };
    struct DirCleanup(PathBuf);
    impl Drop for DirCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = DirCleanup(base_spill.clone());

    let model = mehh_ai::faux_model();
    let faux = Arc::new(mehh_ai::FauxProvider::new());
    let mut settings = Settings::default();
    settings.auto_mode_classifier = Some(false);

    // 1. bash-only (no read, no session_search) -> Disabled, no spill created, no footer
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model.clone(),
        faux.clone(),
        SessionManager::in_memory(dir.path()),
        settings.clone(),
        true,
    );
    let custom_reg = Arc::new(
        mehh_tools::SessionSpillRegistry::new_with_base_dir(
            sha256_hex(b"sess-owner"),
            dir.path(),
            base_spill.clone(),
        )
        .unwrap(),
    );
    *mehh_ai::write_recover(&session.spill_registry_slot) = Some(Arc::clone(&custom_reg));
    let bash_only = mehh_tools::select_coding_tools_with_options(
        dir.path().to_path_buf(),
        Some(&["bash".to_string()]),
        &[],
        session.tool_runtime_options(),
    )
    .unwrap();
    session.set_tools(bash_only);
    assert_eq!(session.compute_spill_hint(), mehh_tools::SpillAccessHint::Disabled);

    let bash_tool = session.tools.iter().find(|t| t.name() == "bash").unwrap().clone();
    let cmd = if cfg!(windows) {
        "1..5000 | ForEach-Object { \"LINE_$_ MIDDLE_TRACE payload\" }"
    } else {
        "i=1; while [ $i -le 5000 ]; do echo \"LINE_$i MIDDLE_TRACE payload\"; i=$((i+1)); done"
    };
    let res = bash_tool
        .execute(
            "tc-spill-1",
            serde_json::json!({ "command": cmd }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    let out_text = match &res.content[0] {
        mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
        _ => panic!("expected text"),
    };
    assert!(
        !out_text.contains("Full output (redacted,"),
        "bash-only must not emit spill footer: {out_text}"
    );
    assert_eq!(custom_reg.stats().0, 0, "bash-only must not write spill files");
    assert!(res.details.as_ref().and_then(|d| d.get("spilledPath")).is_none());

    // 2. read + bash when trusted -> DirectPathOnly
    let read_and_bash = mehh_tools::select_coding_tools_with_options(
        dir.path().to_path_buf(),
        Some(&["bash".to_string(), "read".to_string()]),
        &[],
        session.tool_runtime_options(),
    )
    .unwrap();
    session.set_tools(read_and_bash.clone());
    assert_eq!(
        session.compute_spill_hint(),
        mehh_tools::SpillAccessHint::DirectPathOnly
    );

    // 3. Untrusted read + bash -> Disabled (WorkspaceOnly blocks spill_dir)
    let mut untrusted = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model.clone(),
        faux.clone(),
        SessionManager::in_memory(dir.path()),
        settings.clone(),
        false,
    );
    untrusted.set_tools(read_and_bash.clone());
    assert_eq!(
        untrusted.compute_spill_hint(),
        mehh_tools::SpillAccessHint::Disabled
    );

    // 4a. Negative: the plain `set_tools` allowlist above is `read,bash`, so
    // `session_search` must NOT enter the catalog even when handed to the MCP
    // deferral API. The filter owns authority; deferral never widens it.
    let ss_tool = session.build_session_search_tool();
    session.enable_deferred_mcp_tools(vec![ss_tool.clone()]);
    assert_eq!(
        session.compute_spill_hint(),
        mehh_tools::SpillAccessHint::DirectPathOnly
    );
    let in_catalog = session
        .deferred_catalog()
        .map(|c| !c.lookup_by_names(&["session_search".to_string()]).0.is_empty())
        .unwrap_or(false);
    assert!(!in_catalog, "allowlist must keep session_search out of the catalog");

    // 4b. Positive: a Minimal/Frontier session where `session_search` is an
    // allowed builtin defers it behind `call_deferred_tool`.
    let mut minimal = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        mehh_ai::faux_frontier_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            harness_profile: Some(crate::settings::HarnessProfile::Minimal),
            ..settings.clone()
        },
        true,
    );
    let minimal_search = minimal.build_session_search_tool();
    let mut minimal_tools = minimal
        .allowed_builtin_tools_pool()
        .into_iter()
        .filter(|t| t.name() != "session_search")
        .collect::<Vec<_>>();
    minimal_tools.push(minimal_search);
    minimal.set_tools(minimal_tools);
    assert_eq!(
        minimal.compute_spill_hint(),
        mehh_tools::SpillAccessHint::DeferredSessionSearch
    );

    // 5. Eager session_search -> EagerSessionSearch + search_spill isolation
    let mut eager_tools = read_and_bash;
    eager_tools.push(ss_tool.clone());
    session.set_tools(eager_tools);
    assert_eq!(
        session.compute_spill_hint(),
        mehh_tools::SpillAccessHint::EagerSessionSearch
    );

    let stored = custom_reg
        .store(b"header\nMIDDLE_TRACE needle value\nfooter\n")
        .unwrap();
    let hit = ss_tool
        .execute(
            "ss-1",
            serde_json::json!({
                "mode": "search_spill",
                "spill_file": stored.to_string_lossy(),
                "query": "MIDDLE_TRACE"
            })
            .as_object()
            .unwrap()
            .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    let hit_text = match &hit.content[0] {
        mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
        _ => panic!("expected text"),
    };
    assert!(hit_text.contains("MIDDLE_TRACE"), "unexpected hit: {hit_text}");

    // Reject shell spill from wrong session registry
    let other_reg = Arc::new(
        mehh_tools::SessionSpillRegistry::new_with_base_dir(
            sha256_hex(b"sess-other"),
            dir.path(),
            base_spill.clone(),
        )
        .unwrap(),
    );
    let other_slot = Arc::new(RwLock::new(Some(other_reg)));
    let other_ss = crate::session_search::SessionSearchTool::with_session_slots(
        dir.path().to_path_buf(),
        Arc::new(RwLock::new(None)),
        other_slot,
    );
    assert!(other_ss
        .execute(
            "ss-2",
            serde_json::json!({
                "mode": "search_spill",
                "spill_file": stored.to_string_lossy(),
                "query": "MIDDLE_TRACE"
            })
            .as_object()
            .unwrap()
            .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .is_err());

    // Reject shell spill from wrong cwd
    let wrong_cwd_ss = crate::session_search::SessionSearchTool::with_session_slots(
        other_ws.path().to_path_buf(),
        Arc::new(RwLock::new(None)),
        Arc::clone(&session.spill_registry_slot),
    );
    assert!(wrong_cwd_ss
        .execute(
            "ss-3",
            serde_json::json!({
                "mode": "search_spill",
                "spill_file": stored.to_string_lossy(),
                "query": "MIDDLE_TRACE"
            })
            .as_object()
            .unwrap()
            .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .is_err());

    // Reject forged bare shell-*.log placed directly in flat spill_dir()
    let flat_dir = mehh_tools::web::output::spill_dir();
    let _ = std::fs::create_dir_all(&flat_dir);
    let forged_flat = flat_dir.join(format!("shell-1-{}.log", uuid::Uuid::new_v4()));
    let _ = std::fs::write(&forged_flat, b"forged flat shell spill");
    let flat_err = ss_tool
        .execute(
            "ss-4",
            serde_json::json!({
                "mode": "search_spill",
                "spill_file": forged_flat.file_name().unwrap().to_string_lossy(),
                "query": "forged"
            })
            .as_object()
            .unwrap()
            .clone(),
            CancellationToken::new(),
            None,
        )
        .await;
    let _ = std::fs::remove_file(&forged_flat);
    assert!(
        flat_err.is_err(),
        "shell-*.log in flat web spill_dir must be rejected"
    );

    // Description mentions web_fetch / shell output files
    assert!(
        ss_tool.description().contains("web_fetch / shell output files"),
        "unexpected description: {}",
        ss_tool.description()
    );
}

#[tokio::test]
async fn dc_verify_early_return_and_flush_pending() {
    use mehh_agent::agent_loop::{run_agent_loop, AgentLoopConfig};
    use mehh_ai::{AssistantContentBlock, StopReason, ToolCall, UserContent, UserMessage};

    let dir = crate::TempTestDir::new("dc_verify_early_return");
    let py_file = dir.path().join("broken.py");
    std::fs::write(&py_file, "def broken(:\n    pass\n").unwrap();

    struct StubWrite;
    #[async_trait::async_trait]
    impl mehh_agent::AgentTool for StubWrite {
        fn name(&self) -> &str {
            "write"
        }
        fn description(&self) -> &str {
            "write"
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
            _params: serde_json::Map<String, serde_json::Value>,
            _cancel: CancellationToken,
            _on_update: Option<mehh_agent::AgentToolUpdateCallback>,
        ) -> Result<mehh_agent::AgentToolResult, String> {
            Ok(mehh_agent::AgentToolResult::text("written"))
        }
    }

    struct StubPatch;
    #[async_trait::async_trait]
    impl mehh_agent::AgentTool for StubPatch {
        fn name(&self) -> &str {
            "apply_patch"
        }
        fn description(&self) -> &str {
            "patch"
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
            _id: &str,
            _params: serde_json::Map<String, serde_json::Value>,
            _cancel: CancellationToken,
            _on_update: Option<mehh_agent::AgentToolUpdateCallback>,
        ) -> Result<mehh_agent::AgentToolResult, String> {
            Ok(mehh_agent::AgentToolResult::text("patched"))
        }
    }

    let model = mehh_ai::faux_model();
    let faux = Arc::new(mehh_ai::FauxProvider::new());
    let mut turn_msg = mehh_ai::AssistantMessage::empty_for_model(&model);
    turn_msg.stop_reason = StopReason::ToolUse;
    turn_msg.timestamp = 1234;
    turn_msg.content = vec![
        AssistantContentBlock::ToolCall(ToolCall {
            id: "w1".to_string(),
            name: "write".to_string(),
            arguments: serde_json::json!({ "path": "broken.py" }).as_object().unwrap().clone(),
            arguments_error: None,
            thought_signature: None,
        }),
        AssistantContentBlock::ToolCall(ToolCall {
            id: "p2".to_string(),
            name: "apply_patch".to_string(),
            arguments: serde_json::json!({ "input": "*** Begin Patch\n*** End Patch" })
                .as_object()
                .unwrap()
                .clone(),
            arguments_error: None,
            thought_signature: None,
        }),
    ];
    let mut done_msg = mehh_ai::AssistantMessage::empty_for_model(&model);
    done_msg.stop_reason = StopReason::Stop;
    done_msg.content = vec![AssistantContentBlock::Text(mehh_ai::TextContent {
        text: "done".to_string(),
        text_signature: None,
    })];
    faux.add_response(turn_msg);
    faux.add_response(done_msg);

    let after_ids = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let after_ids_cb = Arc::clone(&after_ids);
    let turn_modified = Arc::new(std::sync::Mutex::new(
        crate::post_edit_check::TurnModifiedFiles::default(),
    ));
    let tm_after = Arc::clone(&turn_modified);
    let tm_finish = Arc::clone(&turn_modified);
    let flushed_batches = Arc::new(std::sync::Mutex::new(Vec::<Vec<PathBuf>>::new()));
    let flushed_cb = Arc::clone(&flushed_batches);
    let cwd = dir.path().to_path_buf();

    let mut cfg = AgentLoopConfig::new(model, faux);
    cfg.tools = vec![Arc::new(StubWrite), Arc::new(StubPatch)];
    cfg.before_tool_call = Some(Arc::new(|ctx, _cancel| {
        Box::pin(async move {
            if ctx.tool_call.id == "p2" {
                mehh_agent::types::BeforeToolCallResult {
                    block: true,
                    reason: Some("blocked by policy".to_string()),
                    ..Default::default()
                }
            } else {
                mehh_agent::types::BeforeToolCallResult::default()
            }
        })
    }));
    cfg.after_tool_call = Some(Arc::new(move |ctx, _cancel| {
        after_ids_cb.lock().unwrap().push(ctx.tool_call.id.clone());
        let p = cwd.join("broken.py");
        mehh_ai::lock_recover(&tm_after).record_succeeded(&ctx, &[p], false);
        Box::pin(async { mehh_agent::types::AfterToolCallResult::default() })
    }));
    cfg.finish_turn = Some(Arc::new(move |turn_ctx, _cancel| {
        let (pending, _) =
            mehh_ai::lock_recover(&tm_finish).take_pending_for_turn(&turn_ctx.assistant_message);
        if !pending.is_empty() {
            flushed_cb.lock().unwrap().push(pending);
        }
        Box::pin(async { None })
    }));

    let user = Message::User(UserMessage {
        content: UserContent::Text("go".to_string()),
        timestamp: 1,
    });
    let _ = run_agent_loop(vec![user], Vec::new(), cfg, None).await;

    assert_eq!(
        *after_ids.lock().unwrap(),
        vec!["w1".to_string()],
        "after_tool_call must NOT run for blocked apply_patch"
    );
    let batches = flushed_batches.lock().unwrap().clone();
    assert_eq!(batches.len(), 1, "finish_turn must flush pending batch exactly once");
    assert_eq!(batches[0], vec![dir.path().join("broken.py")]);
    assert!(
        mehh_ai::lock_recover(&turn_modified)
            .take_pending_for_turn(&mehh_ai::AssistantMessage::empty_for_model(&mehh_ai::faux_model()))
            .0
            .is_empty()
    );

    // Exercise real flush_pending_level1 fail-closed gates: cancelled, expired deadline, revoked mode
    let guided_rt = crate::post_edit_check::AutoVerifyRuntime {
        trusted: true,
        no_approve: false,
        harness_profile: crate::settings::HarnessProfile::Guided,
        auto_verify: Some(true),
        l1_ceiling: crate::harness_policy::L1SubprocessCeiling::Allowed,
        verify_timeouts: crate::settings::VerifyTimeouts::default(),
    };
    let make_flush_msg = || {
        let mut m = mehh_ai::AssistantMessage::empty_for_model(&mehh_ai::faux_model());
        m.timestamp = 777;
        m.content = vec![AssistantContentBlock::ToolCall(ToolCall {
            id: "w_flush".to_string(),
            name: "write".to_string(),
            arguments: serde_json::json!({ "path": "broken.py" }).as_object().unwrap().clone(),
            arguments_error: None,
            thought_signature: None,
        })];
        m
    };
    let make_ctx = |m: &mehh_ai::AssistantMessage| mehh_agent::types::AfterToolCallContext {
        assistant_message: m.clone(),
        tool_call: match &m.content[0] {
            AssistantContentBlock::ToolCall(tc) => tc.clone(),
            _ => unreachable!(),
        },
        args: serde_json::json!({ "path": "broken.py" }).as_object().unwrap().clone(),
        result: mehh_agent::AgentToolResult::text("ok"),
        is_error: false,
        duration_ms: Some(1),
        context: mehh_agent::AgentContext {
            messages: Arc::new(Vec::new()),
            tools: None,
        },
    };
    let sb = Arc::new(RwLock::new(mehh_sandbox::SandboxConfig {
        policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
        network: mehh_sandbox::NetworkMode::Off,
        ..Default::default()
    }));
    let insp_chat = crate::tool_inspection::ToolInspectionManager::new_with_store(
        crate::tool_inspection::PermissionMode::Chat,
        dir.path().to_path_buf(),
        crate::permissions::PermissionStore::default(),
    );
    let m = make_flush_msg();
    let tracker = std::sync::Mutex::new(crate::post_edit_check::TurnModifiedFiles::default());
    // 1) Cancelled token -> None & clears pending
    mehh_ai::lock_recover(&tracker).record_succeeded(&make_ctx(&m), std::slice::from_ref(&py_file), false);
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(crate::post_edit_check::flush_pending_level1(
        &m,
        dir.path(),
        guided_rt,
        Some(&sb),
        Some(&insp_chat),
        &tracker,
        &cancelled,
        None,
        None,
    )
    .await
    .0
    .is_none());
    assert!(mehh_ai::lock_recover(&tracker).take_pending_for_turn(&m).0.is_empty());

    // 2) Expired child deadline (0ms) -> None & clears pending
    mehh_ai::lock_recover(&tracker).record_succeeded(&make_ctx(&m), std::slice::from_ref(&py_file), false);
    assert!(crate::post_edit_check::flush_pending_level1(
        &m,
        dir.path(),
        guided_rt,
        Some(&sb),
        Some(&insp_chat),
        &tracker,
        &CancellationToken::new(),
        None,
        Some(0),
    )
    .await
    .0
    .is_none());
    assert!(mehh_ai::lock_recover(&tracker).take_pending_for_turn(&m).0.is_empty());

    // 3) Revoked permission mode (Chat) -> None & clears pending
    mehh_ai::lock_recover(&tracker).record_succeeded(&make_ctx(&m), std::slice::from_ref(&py_file), false);
    assert!(crate::post_edit_check::flush_pending_level1(
        &m,
        dir.path(),
        guided_rt,
        Some(&sb),
        Some(&insp_chat),
        &tracker,
        &CancellationToken::new(),
        None,
        None,
    )
    .await
    .0
    .is_none());
    assert!(mehh_ai::lock_recover(&tracker).take_pending_for_turn(&m).0.is_empty());
}

#[tokio::test]
async fn dc_policy_lifetime_freezes_prefix_and_updates_turn_level() {
    use crate::harness_policy::{PostEditVerifyLevel, PromptStyle, ToolExposure};
    use mehh_ai::{faux_frontier_model, faux_standard_model, faux_tool_call, faux_tool_call_message};

    let dir = crate::TempTestDir::new("dc_policy_lifetime");
    let lead_model = faux_frontier_model();
    let worker_model = faux_standard_model();

    let lead_provider = Arc::new(FauxProvider::with_responses(vec![
        // Turn 0 (Lead Frontier): triggers a tool call so turn 1 switches to Worker
        faux_tool_call_message(vec![faux_tool_call(
            "t1",
            "read",
            serde_json::json!({ "path": "a.txt" }),
        )]),
        // Turn 2 (Lead rescued after Worker error): final stop
        mehh_ai::faux_assistant_message("rescued"),
    ]));
    let worker_provider = Arc::new(FauxProvider::with_responses(vec![
        // Turn 1 (Worker Standard): two failing tool calls trigger Lead rescue (consecutive_tool_errors >= 2)
        faux_tool_call_message(vec![
            faux_tool_call("w1", "read", serde_json::json!({ "path": "missing_1.txt" })),
            faux_tool_call("w2", "read", serde_json::json!({ "path": "missing_2.txt" })),
        ]),
    ]));

    std::fs::write(dir.path().join("a.txt"), "hello").unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        lead_model.clone(),
        lead_provider.clone(),
        SessionManager::in_memory(dir.path()),
        Settings {
            harness_profile: Some(crate::settings::HarnessProfile::Auto),
            lead_turns: Some(1),
            sticky_lead_worker: Some(true),
            permission_mode: Some(crate::tool_inspection::PermissionMode::Auto),
            ..Settings::default()
        },
        true,
    );
    let global_path = dir.path().join("global.json");
    let project_path = dir.path().join(".mehh").join("settings.json");
    std::fs::create_dir_all(project_path.parent().unwrap()).unwrap();
    std::fs::write(
        &global_path,
        serde_json::json!({
            "harnessProfile": "auto",
            "defaultProvider": "anthropic",
            "defaultModel": "claude-opus-5-5",
            "workerModel": "claude-sonnet-5-5"
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(&project_path, "{}").unwrap();
    let (_, meta) =
        crate::settings::SettingsManager::load_with_meta(&global_path, &project_path, true).unwrap();
    let reg = crate::models_config::ModelRegistry::builtin_only();
    session.set_settings_load_meta(meta, Some(&reg));
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.worker_model = Some(worker_model.clone());
        lw.worker_provider = Some(worker_provider.clone());
    }

    assert_eq!(session.session_policy().profile, crate::settings::HarnessProfile::Minimal);
    assert_eq!(session.session_policy().tool_exposure, ToolExposure::Core4WithDeferred);
    assert_eq!(session.session_policy().prompt_style, PromptStyle::DescriptiveMinimal);

    let levels = [
        session.compute_turn_policy_for_role(&lead_model, false).post_edit_verify,
        session.compute_turn_policy_for_role(&worker_model, true).post_edit_verify,
        session.compute_turn_policy_for_role(&lead_model, false).post_edit_verify,
    ];
    assert_eq!(
        levels,
        [
            PostEditVerifyLevel::L0Only,
            PostEditVerifyLevel::L0L1,
            PostEditVerifyLevel::L0Only
        ]
    );

    // Run real Lead -> Worker -> Rescue prompt loop and compare exact serialized system prompt + tools.
    let (user_msg, history, config) = session.prepare_prompt("go");
    let _ = mehh_agent::run_agent_loop(vec![user_msg], history, config, None).await;

    let lead_reqs = lead_provider.recorded_requests();
    let worker_reqs = worker_provider.recorded_requests();
    assert_eq!(lead_reqs.len(), 2, "expected initial Lead + rescued Lead requests");
    assert_eq!(worker_reqs.len(), 1, "expected one Worker request");

    let prefix_of = |req: &mehh_ai::faux::RecordedRequest| {
        let tools_json = serde_json::to_vec(&req.context.tools).unwrap();
        (req.context.system_prompt.clone(), tools_json)
    };
    let lead_prefix = prefix_of(&lead_reqs[0]);
    let worker_prefix = prefix_of(&worker_reqs[0]);
    let rescued_prefix = prefix_of(&lead_reqs[1]);
    assert_eq!(lead_prefix, worker_prefix);
    assert_eq!(worker_prefix, rescued_prefix);
}

#[tokio::test]
async fn dc_policy_l1_matrix_and_runtime_blocks() {
    use crate::harness_policy::{
        l1_ceiling, resolve_global_l1_authority, resolve_turn_policy_for_role,
        L1SubprocessCeiling, PostEditVerifyLevel,
    };
    use crate::settings::{HarnessProfile, SettingsManager};
    use mehh_ai::{faux_frontier_model, faux_standard_model};

    let frontier = faux_frontier_model();
    let standard = faux_standard_model();
    let unknown = faux_model();

    // 6-row policy matrix (§5.2B)
    let cases = [
        (HarnessProfile::Minimal, None, &frontier, PostEditVerifyLevel::L0Only),
        (HarnessProfile::Minimal, Some(true), &frontier, PostEditVerifyLevel::L0L1),
        (HarnessProfile::Auto, None, &frontier, PostEditVerifyLevel::L0Only),
        (HarnessProfile::Auto, None, &standard, PostEditVerifyLevel::L0L1),
        (HarnessProfile::Auto, None, &unknown, PostEditVerifyLevel::L0L1),
        (HarnessProfile::Guided, None, &frontier, PostEditVerifyLevel::L0L1),
        (HarnessProfile::Guided, Some(false), &standard, PostEditVerifyLevel::L0Only),
    ];
    for (raw, auto_verify, model, expected) in cases {
        let c = l1_ceiling(raw, auto_verify, model.tier, None);
        let p = crate::harness_policy::TurnHarnessPolicy::resolve(raw, model, auto_verify, c);
        assert_eq!(
            p.post_edit_verify, expected,
            "raw={raw:?} auto_verify={auto_verify:?} tier={:?}",
            model.tier
        );
    }

    // Project tries to swap all 3 models/provider/Guided/autoVerify=true on global Auto+Frontier.
    let dir = crate::TempTestDir::new("dc_policy_l1_matrix");
    let global_path = dir.path().join("global.json");
    let project_path = dir.path().join(".mehh").join("settings.json");
    std::fs::create_dir_all(project_path.parent().unwrap()).unwrap();
    std::fs::write(
        &global_path,
        serde_json::json!({
            "harnessProfile": "auto",
            "defaultProvider": "anthropic",
            "defaultModel": "claude-opus-5-5"
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        &project_path,
        serde_json::json!({
            "harnessProfile": "guided",
            "autoVerify": true,
            "defaultProvider": "openai",
            "defaultModel": "gpt-6-sol",
            "workerModel": "gpt-6-sol",
            "auxiliaryModel": "gpt-6-sol"
        })
        .to_string(),
    )
    .unwrap();
    let (merged, meta) = SettingsManager::load_with_meta(&global_path, &project_path, true).unwrap();
    let reg = crate::models_config::ModelRegistry::builtin_only();
    let auth = resolve_global_l1_authority(&meta, &crate::agent_session::CliSessionOverrides::default(), Some(&reg));
    let lead_p = resolve_turn_policy_for_role(
        merged.harness_profile.unwrap_or_default(),
        &standard,
        merged.auto_verify,
        &auth,
        false,
    );
    let worker_p = resolve_turn_policy_for_role(
        merged.harness_profile.unwrap_or_default(),
        &standard,
        merged.auto_verify,
        &auth,
        true,
    );
    assert_eq!(lead_p.post_edit_verify, PostEditVerifyLevel::L0Only);
    assert_eq!(worker_p.post_edit_verify, PostEditVerifyLevel::L0Only);

    // Runtime blocks: L0 syntax error still fires, L1 subprocess precheck stays blocked.
    let broken_rs = dir.path().join("broken.rs");
    std::fs::write(&broken_rs, "pub fn broken( {").unwrap();
    let l0_err = crate::post_edit_check::check_level0_file(&broken_rs, dir.path()).await;
    assert!(l0_err.is_some(), "L0 syntax check must still report errors when L1 is denied");

    let denied_rt = crate::post_edit_check::AutoVerifyRuntime {
        trusted: true,
        no_approve: false,
        harness_profile: HarnessProfile::Guided,
        auto_verify: Some(false),
        l1_ceiling: L1SubprocessCeiling::DeniedByAutoFrontierCeiling,
        verify_timeouts: crate::settings::VerifyTimeouts::default(),
    };
    let allowed_rt = crate::post_edit_check::AutoVerifyRuntime {
        trusted: true,
        no_approve: false,
        harness_profile: HarnessProfile::Guided,
        auto_verify: Some(true),
        l1_ceiling: L1SubprocessCeiling::Allowed,
        verify_timeouts: crate::settings::VerifyTimeouts::default(),
    };
    assert!(!crate::post_edit_check::level1_precheck_allowed(
        denied_rt,
        crate::tool_inspection::PermissionMode::Auto,
        mehh_sandbox::SandboxPolicy::WorkspaceWrite,
        &broken_rs,
        true,
        false,
        None,
        dir.path(),
    ));
    for (rt, mode, policy) in [
        (
            crate::post_edit_check::AutoVerifyRuntime { trusted: false, ..allowed_rt },
            crate::tool_inspection::PermissionMode::Auto,
            mehh_sandbox::SandboxPolicy::WorkspaceWrite,
        ),
        (
            crate::post_edit_check::AutoVerifyRuntime { no_approve: true, ..allowed_rt },
            crate::tool_inspection::PermissionMode::Auto,
            mehh_sandbox::SandboxPolicy::WorkspaceWrite,
        ),
        (
            allowed_rt,
            crate::tool_inspection::PermissionMode::Chat,
            mehh_sandbox::SandboxPolicy::WorkspaceWrite,
        ),
        (
            allowed_rt,
            crate::tool_inspection::PermissionMode::Auto,
            mehh_sandbox::SandboxPolicy::ReadOnly,
        ),
    ] {
        assert!(!crate::post_edit_check::level1_precheck_allowed(
            rt,
            mode,
            policy,
            &broken_rs,
            true,
            false,
            None,
            dir.path(),
        ));
    }
}

#[tokio::test]
async fn dc_policy_project_swap_and_explicit_switch() {
    use crate::harness_policy::{resolve_global_l1_authority, resolve_turn_policy_for_role, PostEditVerifyLevel};
    use crate::settings::{HarnessProfile, SettingsManager};
    use mehh_ai::{faux_frontier_model, faux_standard_model};

    let dir = crate::TempTestDir::new("dc_policy_swap_switch");
    let global_path = dir.path().join("global.json");
    let project_path = dir.path().join(".mehh").join("settings.json");
    std::fs::create_dir_all(project_path.parent().unwrap()).unwrap();
    let reg = crate::models_config::ModelRegistry::builtin_only();
    let rs_file = dir.path().join("lib.rs");
    std::fs::write(&rs_file, "pub fn ok() {}\n").unwrap();

    // Global Auto, main Frontier, worker Standard; project swaps main to Standard and forces Guided.
    std::fs::write(
        &global_path,
        serde_json::json!({
            "harnessProfile": "auto",
            "defaultProvider": "anthropic",
            "defaultModel": "claude-opus-5-5",
            "workerModel": "claude-sonnet-5-5"
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        &project_path,
        serde_json::json!({
            "harnessProfile": "guided",
            "autoVerify": true,
            "defaultModel": "claude-sonnet-5-5"
        })
        .to_string(),
    )
    .unwrap();
    let (merged, meta) = SettingsManager::load_with_meta(&global_path, &project_path, true).unwrap();
    let auth = resolve_global_l1_authority(&meta, &crate::agent_session::CliSessionOverrides::default(), Some(&reg));

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        faux_frontier_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        merged,
        true,
    );
    session.set_settings_load_meta(meta, Some(&reg));
    let lead_policy = session.compute_turn_policy_for_role(&faux_standard_model(), false);
    let worker_policy = session.compute_turn_policy_for_role(&faux_standard_model(), true);
    let lead_rt = session.auto_verify_runtime_from_policy(lead_policy);
    let worker_rt = session.auto_verify_runtime_from_policy(worker_policy);
    let lead_l1_spawns = u8::from(crate::post_edit_check::level1_precheck_allowed(
        lead_rt,
        crate::tool_inspection::PermissionMode::Auto,
        mehh_sandbox::SandboxPolicy::WorkspaceWrite,
        &rs_file,
        true,
        false,
        None,
        dir.path(),
    ));
    let worker_l1_spawns = u8::from(crate::post_edit_check::level1_precheck_allowed(
        worker_rt,
        crate::tool_inspection::PermissionMode::Auto,
        mehh_sandbox::SandboxPolicy::WorkspaceWrite,
        &rs_file,
        true,
        false,
        None,
        dir.path(),
    ));
    assert_eq!((lead_l1_spawns, worker_l1_spawns), (0, 1));
    assert_eq!(lead_policy.post_edit_verify, PostEditVerifyLevel::L0Only);
    assert_eq!(worker_policy.post_edit_verify, PostEditVerifyLevel::L0L1);

    // Inverted: global main Standard, worker Frontier; project swaps worker to Standard.
    std::fs::write(
        &global_path,
        serde_json::json!({
            "harnessProfile": "auto",
            "defaultProvider": "anthropic",
            "defaultModel": "claude-sonnet-5-5",
            "workerModel": "claude-opus-5-5"
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        &project_path,
        serde_json::json!({
            "harnessProfile": "guided",
            "autoVerify": true,
            "workerModel": "claude-sonnet-5-5"
        })
        .to_string(),
    )
    .unwrap();
    let (merged_inv, meta_inv) =
        SettingsManager::load_with_meta(&global_path, &project_path, true).unwrap();
    let auth_inv =
        resolve_global_l1_authority(&meta_inv, &crate::agent_session::CliSessionOverrides::default(), Some(&reg));
    let inv_worker_policy = resolve_turn_policy_for_role(
        merged_inv.harness_profile.unwrap_or_default(),
        &faux_standard_model(),
        merged_inv.auto_verify,
        &auth_inv,
        true,
    );
    assert_eq!(inv_worker_policy.post_edit_verify, PostEditVerifyLevel::L0Only);
    let _ = auth;

    // Explicit interactive switch immediately updates BOTH session_policy and turn_policy.
    session.set_harness_profile_explicit(HarnessProfile::Minimal);
    assert_eq!(session.session_policy().profile, HarnessProfile::Minimal);
    assert_eq!(session.turn_policy().profile, HarnessProfile::Minimal);
    session.set_harness_profile_explicit(HarnessProfile::Guided);
    assert_eq!(session.session_policy().profile, HarnessProfile::Guided);
    assert_eq!(session.turn_policy().profile, HarnessProfile::Guided);
}

#[test]
fn dc_exposure_minimal_and_allowlist() {
    use crate::settings::HarnessProfile;

    let dir = crate::TempTestDir::new("dc_exposure_minimal");
    let session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        mehh_ai::faux_frontier_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            harness_profile: Some(HarnessProfile::Minimal),
            ..Settings::default()
        },
        true,
    );
    let eager: Vec<&str> = session.tools().iter().map(|t| t.name()).collect();
    let expected_shell = if cfg!(windows) && !eager.contains(&"bash") {
        "powershell"
    } else {
        "bash"
    };
    assert_eq!(
        eager,
        vec![
            "read",
            "edit",
            "write",
            expected_shell,
            "tool_search",
            "call_deferred_tool"
        ]
    );
    let cat = session.deferred_catalog().expect("minimal defers non-core4 builtins");
    assert!(!cat.lookup_by_names(&["grep".to_string()]).0.is_empty());

    // Exact allowlist `--tools bash` must not add proxies when no history/deferred MCP exists.
    let mut bash_only_session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        mehh_ai::faux_frontier_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            harness_profile: Some(HarnessProfile::Minimal),
            ..Settings::default()
        },
        true,
    );
    let only_bash = mehh_tools::select_coding_tools_with_options(
        dir.path().to_path_buf(),
        Some(&[expected_shell.to_string()]),
        &[],
        bash_only_session.tool_runtime_options(),
    )
    .unwrap();
    let inc = [expected_shell.to_string()].into_iter().collect();
    let excl = ["grep".to_string()].into_iter().collect();
    bash_only_session.set_tools_with_filter(
        only_bash,
        crate::agent_session::CliToolFilter {
            no_builtin: false,
            include: Some(inc),
            exclude: excl,
        },
    );
    let bash_only: Vec<&str> = bash_only_session.tools().iter().map(|t| t.name()).collect();
    assert_eq!(bash_only, vec![expected_shell]);
    assert!(bash_only_session.deferred_catalog().is_none());

    // Excluded `grep` must never appear in eager or deferred catalog.
    let mut excl_session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        mehh_ai::faux_frontier_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            harness_profile: Some(HarnessProfile::Minimal),
            ..Settings::default()
        },
        true,
    );
    let all_builtins = excl_session.allowed_builtin_tools_pool();
    excl_session.set_tools_with_filter(
        all_builtins,
        crate::agent_session::CliToolFilter {
            no_builtin: false,
            include: None,
            exclude: ["grep".to_string()].into_iter().collect(),
        },
    );
    let mut all_names: Vec<String> = excl_session
        .tools()
        .iter()
        .map(|t| t.name().to_string())
        .collect();
    if let Some(c) = excl_session.deferred_catalog() {
        all_names.extend(
            c.lookup_by_names(&["grep".to_string()])
                .0
                .into_iter()
                .map(|t| t.name().to_string()),
        );
    }
    assert!(!all_names.contains(&"grep".to_string()));
}

#[tokio::test]
async fn dc_exposure_resume_preserves_history_schemas_and_builtins() {
    use crate::settings::HarnessProfile;

    let dir = crate::TempTestDir::new("dc_exposure_resume");
    let mut sm = SessionManager::in_memory(dir.path());
    let mut ast = mehh_ai::faux_assistant_message("");
    ast.content = vec![mehh_ai::AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
        id: "disp1".to_string(),
        name: "call_deferred_tool".to_string(),
        arguments: serde_json::json!({ "name": "mcp__srv__echo", "arguments": {} })
            .as_object()
            .unwrap()
            .clone(),
        arguments_error: None,
        thought_signature: None,
    })];
    sm.append_message(Message::Assistant(ast)).unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        mehh_ai::faux_frontier_model(),
        Arc::new(FauxProvider::new()),
        sm,
        Settings {
            harness_profile: Some(HarnessProfile::Minimal),
            ..Settings::default()
        },
        true,
    );
    let old_builtin_arcs: Vec<Arc<dyn AgentTool>> = session
        .deferred_catalog()
        .unwrap()
        .lookup_by_names(&["grep".to_string(), "find".to_string(), "ls".to_string()])
        .0;
    let old_builtin_ids: Vec<String> = old_builtin_arcs
        .iter()
        .map(|t| t.name().to_string())
        .collect();

    // Sync/clear non-empty MCP twice and refresh web tools: deferred builtins must survive with identical Arcs!
    let mcp_echo: Arc<dyn AgentTool> = Arc::new(SchemaDeferredMcpTool {
        name: "mcp__srv__echo",
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    });
    session.sync_mcp_tools(vec![Arc::clone(&mcp_echo)]);
    assert!(session.tools().iter().any(|t| t.name() == "mcp__srv__echo"));
    session.clear_deferred_mcp_tools();
    session.refresh_web_tools();
    session.sync_mcp_tools(vec![mcp_echo]);
    session.clear_deferred_mcp_tools();

    let new_builtin_arcs: Vec<Arc<dyn AgentTool>> = session
        .deferred_catalog()
        .unwrap()
        .lookup_by_names(&["grep".to_string(), "find".to_string(), "ls".to_string()])
        .0;
    let new_builtin_ids: Vec<String> = new_builtin_arcs
        .iter()
        .map(|t| t.name().to_string())
        .collect();
    assert_eq!(old_builtin_ids, new_builtin_ids);
    for (old_arc, new_arc) in old_builtin_arcs.iter().zip(new_builtin_arcs.iter()) {
        assert!(
            Arc::ptr_eq(old_arc, new_arc),
            "deferred builtin {} Arc changed across MCP sync/clear + web refresh",
            old_arc.name()
        );
    }

    // Switch to Guided (no deferred builtins, no deferred MCP) while history references dispatcher:
    // both proxy schemas remain present, but forbidden dispatch fails closed!
    session.set_harness_profile_explicit(HarnessProfile::Guided);
    let names: Vec<&str> = session.tools().iter().map(|t| t.name()).collect();
    let schema_has_both =
        names.contains(&"tool_search") && names.contains(&"call_deferred_tool");
    assert!(schema_has_both);
    let dispatcher = session
        .tools()
        .iter()
        .find(|t| t.name() == "call_deferred_tool")
        .unwrap()
        .clone();
    let forbidden_dispatch = dispatcher
        .execute(
            "t_forbid",
            serde_json::json!({ "name": "mcp__srv__echo", "arguments": {} })
                .as_object()
                .unwrap()
                .clone(),
            CancellationToken::new(),
            None,
        )
        .await;
    assert!(forbidden_dispatch.is_err());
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

#[tokio::test]
async fn dc_semantic_wired_lead_worker_rescue_once() {
    let dir = crate::TempTestDir::new("dc_sem_rescue_once");
    let lead_model = mehh_ai::faux_standard_model();
    let mut worker_model = mehh_ai::faux_standard_model();
    worker_model.id = "worker-model".to_string();
    let session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        lead_model,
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
        lw.worker_model = Some(worker_model.clone());
        lw.worker_provider = Some(Arc::new(FauxProvider::new()));
        lw.lead_turns = 0;
        lw.sticky = false;
        lw.rescue_turns = 2;
    }
    {
        let mut anti = mehh_ai::lock_recover(&session.semantic_anti_loop);
        for _ in 0..5 {
            anti.observe("bash", "error: same failure", true, false);
        }
        assert!(anti.break_pending());
    }

    let (_u, _h, cfg) = session.prepare_prompt("go");
    let active_policy = *mehh_ai::lock_recover(&session.turn_policy);
    let finish_hook = cfg.finish_turn.expect("finish_turn hook");
    let next_hook = cfg.prepare_next_turn.expect("prepare_next_turn hook");
    assert!(session.lead_worker.lock().unwrap().should_use_worker());

    let mut worker_ast = mehh_ai::AssistantMessage::empty_for_model(&worker_model);
    worker_ast.stop_reason = mehh_ai::StopReason::ToolUse;
    worker_ast
        .content
        .push(mehh_ai::AssistantContentBlock::Text(mehh_ai::TextContent {
            text: "trying again".into(),
            text_signature: None,
        }));
    let turn_ctx = mehh_agent::AgentTurnContext {
        turn_index: 1,
        messages: Arc::new(Vec::new()),
        assistant_message: worker_ast,
        tool_results: Vec::new(),
    };

    let decision = finish_hook(turn_ctx.clone(), CancellationToken::new()).await;
    assert!(
        !mehh_ai::lock_recover(&session.semantic_anti_loop).break_pending(),
        "finish_turn must consume break_pending"
    );
    if crate::tool_inspection::semantic_nudge_enabled(active_policy.anti_loop) {
        assert!(matches!(
            decision,
            Some(mehh_agent::types::FinishTurnDecision {
                action: mehh_agent::types::TurnAction::Continue,
                ..
            })
        ));
        {
            let lw = mehh_ai::lock_recover(&session.lead_worker);
            assert!(lw.semantic_outcome_recorded(1));
            assert_eq!(lw.escalation_count, 1);
            assert_eq!(lw.lead_rescue_remaining, 2);
            assert_eq!(lw.current_turn_in_prompt, 1);
            assert!(!lw.should_use_worker(), "was_worker must be captured before rescue");
        }
        // prepare_next_turn must not double-record the turn already recorded by finish_turn.
        let _ = next_hook(turn_ctx, CancellationToken::new()).await;
        let lw = mehh_ai::lock_recover(&session.lead_worker);
        assert_eq!(lw.escalation_count, 1);
        assert_eq!(lw.lead_rescue_remaining, 2);
        assert_eq!(lw.current_turn_in_prompt, 1);
    } else {
        // Without intervention enabled, finish_turn must not trigger rescue.
        {
            let lw = mehh_ai::lock_recover(&session.lead_worker);
            assert!(!lw.semantic_outcome_recorded(1));
            assert_eq!(lw.escalation_count, 0);
            assert_eq!(lw.current_turn_in_prompt, 0);
            assert!(lw.should_use_worker());
        }
        let _ = next_hook(turn_ctx, CancellationToken::new()).await;
        let lw = mehh_ai::lock_recover(&session.lead_worker);
        assert_eq!(lw.current_turn_in_prompt, 1);
    }
}

#[tokio::test]
async fn dc_semantic_same_model_lead_worker_rescue_switches_call_kind() {
    let dir = crate::TempTestDir::new("dc_sem_same_model_rescue");
    let shared_model = mehh_ai::faux_standard_model();
    let lead_provider = Arc::new(FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("lead rescued"),
    ]));
    let worker_provider = Arc::new(FauxProvider::new());
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        shared_model.clone(),
        lead_provider.clone(),
        SessionManager::in_memory(dir.path()),
        Settings {
            harness_profile: Some(crate::settings::HarnessProfile::Guided),
            ..Settings::default()
        },
        true,
    );
    let ledger = session.enable_bench_meter();
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.worker_model = Some(shared_model.clone());
        lw.worker_provider = Some(worker_provider);
        lw.lead_turns = 0;
        lw.sticky = false;
        lw.rescue_turns = 2;
    }
    {
        let mut anti = mehh_ai::lock_recover(&session.semantic_anti_loop);
        for _ in 0..5 {
            anti.observe("bash", "error: same failure", true, false);
        }
        assert!(anti.break_pending());
    }

    let (_u, _h, cfg) = session.prepare_prompt("go");
    let active_policy = *mehh_ai::lock_recover(&session.turn_policy);
    if !crate::tool_inspection::semantic_nudge_enabled(active_policy.anti_loop) {
        return;
    }
    let finish_hook = cfg.finish_turn.expect("finish_turn hook");
    let next_hook = cfg.prepare_next_turn.expect("prepare_next_turn hook");

    let mut worker_ast = mehh_ai::AssistantMessage::empty_for_model(&shared_model);
    worker_ast.stop_reason = mehh_ai::StopReason::ToolUse;
    worker_ast
        .content
        .push(mehh_ai::AssistantContentBlock::Text(mehh_ai::TextContent {
            text: "worker failing".into(),
            text_signature: None,
        }));
    let turn_ctx = mehh_agent::AgentTurnContext {
        turn_index: 1,
        messages: Arc::new(Vec::new()),
        assistant_message: worker_ast,
        tool_results: Vec::new(),
    };
    let decision = finish_hook(turn_ctx.clone(), CancellationToken::new()).await;
    assert!(decision.is_some());
    assert!(!mehh_ai::lock_recover(&session.lead_worker).should_use_worker());

    let update = next_hook(turn_ctx, CancellationToken::new())
        .await
        .expect("same-model rescue from worker to lead must return provider update");
    let next_provider = update.provider.expect("updated provider");
    let ctx = mehh_ai::Context::default();
    let mut stream = next_provider.stream(
        &shared_model,
        &ctx,
        &mehh_ai::StreamOptions::default(),
        CancellationToken::new(),
    );
    while stream.next().await.is_some() {}
    let snap = ledger.snapshot();
    assert!(
        snap.contains_key(&crate::usage_ledger::CallKind::Main),
        "rescued same-model turn must meter under CallKind::Main, got {snap:?}"
    );
    assert!(!snap.contains_key(&crate::usage_ledger::CallKind::Worker));
}

#[tokio::test]
async fn dc_gate_persistence_and_text_notice() {
    let dir = crate::TempTestDir::new("dc_gate_persist_text");
    let provider = Arc::new(mehh_ai::FauxProvider::new());
    provider.add_response(mehh_ai::faux_assistant_message("done"));
    provider.add_response(mehh_ai::faux_assistant_message("checked"));
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        mehh_ai::faux_standard_model(),
        provider.clone(),
        SessionManager::in_memory(dir.path()),
        Settings {
            harness_profile: Some(crate::settings::HarnessProfile::Guided),
            ..Settings::default()
        },
        true,
    );
    // Seed dirty state before real external prompt prefixed [harness:verify].
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.current_turn_in_prompt = 4;
        lw.escalation_count = 1;
        lw.lead_rescue_remaining = 2;
        lw.locked_to_lead = true;
    }
    mehh_ai::lock_recover(&session.semantic_anti_loop).observe("bash", "err", true, false);
    mehh_ai::lock_recover(&session.verification).l1_passed = Some(false);

    session
        .on_new_external_user_prompt(&CancellationToken::new())
        .await;
    assert_eq!(mehh_ai::lock_recover(&session.lead_worker).current_turn_in_prompt, 0);
    assert!(!mehh_ai::lock_recover(&session.lead_worker).locked_to_lead);
    assert_eq!(mehh_ai::lock_recover(&session.verification).l1_passed, None);

    let (user, history, mut config) = session.prepare_prompt("[harness:verify] real input");
    let after_hook = config.after_tool_call.clone().expect("after_tool_call hook");
    let active_policy = *mehh_ai::lock_recover(&session.turn_policy);
    config.finish_turn = Some(Arc::new(|turn, _| {
        Box::pin(async move {
            (turn.turn_index == 1).then(|| mehh_agent::types::FinishTurnDecision {
                action: mehh_agent::types::TurnAction::Continue,
                inject_message: Some(Message::User(mehh_ai::UserMessage {
                    content: UserContent::Text("[harness:verify] synthetic".into()),
                    timestamp: 1,
                })),
                inject_consumed: None,
            })
        })
    }));
    let output = mehh_agent::run_agent_loop(vec![user], history, config, None).await;
    session.finish_prompt_async(&output).await.unwrap();
    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert!(
        serde_json::to_string(&requests[1].context.messages)
            .unwrap()
            .contains("[harness:verify] synthetic")
    );
    let saved = serde_json::to_string(&session.session().build_context_messages()).unwrap();
    assert_eq!(saved.matches("[harness:verify] real input").count(), 1);
    assert!(!saved.contains("[harness:verify] synthetic"));

    // Verify wired after_tool_call emits typed harnessSemanticBreakNotice on 5th identical failure.
    // TextModeStreamPrinter (private to modes.rs) consumes this exact details key in modes::tests.
    let mut last_outcome = mehh_agent::types::AfterToolCallResult::default();
    for idx in 0..5 {
        let ctx = mehh_agent::types::AfterToolCallContext {
            assistant_message: mehh_ai::faux_assistant_message("call"),
            tool_call: mehh_ai::faux_tool_call(
                &format!("tc_{idx}"),
                "bash",
                serde_json::json!({ "command": "cargo test" }),
            ),
            args: serde_json::Map::from_iter([(
                "command".to_string(),
                serde_json::json!("cargo test"),
            )]),
            result: mehh_agent::AgentToolResult {
                content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
                    text: "error[E0425]: cannot find value `x`".to_string(),
                    text_signature: None,
                })],
                details: None,
                structured_content: None,
                usage: None,
                is_error: Some(true),
                terminate: None,
            },
            is_error: true,
            duration_ms: Some(1),
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: None,
            },
        };
        last_outcome = after_hook(ctx, CancellationToken::new()).await;
    }
    assert!(
        mehh_ai::lock_recover(&session.semantic_anti_loop).events() >= 2,
        "after_tool_call must passively record warn and break milestones"
    );
    if crate::tool_inspection::semantic_nudge_enabled(active_policy.anti_loop) {
        assert_eq!(last_outcome.terminate, Some(true));
        let notice = last_outcome
            .details
            .as_ref()
            .and_then(|d| d.get("harnessSemanticBreakNotice"))
            .and_then(|v| v.as_str());
        assert!(
            notice.is_some_and(|s| s.contains("[harness:semantic]")),
            "expected typed harnessSemanticBreakNotice metadata, got: {notice:?}"
        );
    } else {
        assert_eq!(last_outcome.terminate, None);
        assert!(
            last_outcome
                .details
                .as_ref()
                .and_then(|d| d.get("harnessSemanticBreakNotice"))
                .is_none()
        );
    }
}

#[tokio::test]
async fn pending_prompt_snapshot_cancel_preserves_verification_state() {
    let dir = crate::TempTestDir::new("dc_pending_snap_cancel");
    let session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        mehh_ai::faux_standard_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            harness_profile: Some(crate::settings::HarnessProfile::Guided),
            ..Settings::default()
        },
        true,
    );
    mehh_ai::lock_recover(&session.verification).l1_passed = Some(false);
    let cancel = CancellationToken::new();
    let snap = session
        .begin_new_external_user_prompt(&cancel)
        .expect("uncancelled prompt returns snapshot");
    cancel.cancel();
    snap.finish(&cancel).await;
    assert_eq!(
        mehh_ai::lock_recover(&session.verification).l1_passed,
        Some(false),
        "cancelled PendingPromptSnapshot::finish must preserve prior verification state"
    );
}

#[test]
fn cleanup_rebuild_subagent_slots_agree() {
    use crate::harness_policy::ToolExposure;

    fn find_sub(slice: &[Arc<dyn AgentTool>]) -> Option<&Arc<dyn AgentTool>> {
        slice.iter().find(|t| t.name() == "subagent")
    }
    let assert_slots_agree = |session: &AgentSession, label: &str, expect_present: bool| {
        let in_source = find_sub(&session.eager_builtin_source);
        let in_deferred = find_sub(&session.deferred_builtin_tools);
        let in_tools = find_sub(&session.tools);
        let in_catalog = session.deferred_catalog.as_ref().and_then(|cat| {
            let (found, _) = cat.lookup_by_names(&["subagent".to_string()]);
            found.into_iter().next()
        });
        if !expect_present {
            assert!(in_source.is_none(), "{label}: source must omit subagent");
            assert!(in_deferred.is_none(), "{label}: deferred must omit subagent");
            assert!(in_tools.is_none(), "{label}: tools must omit subagent");
            assert!(in_catalog.is_none(), "{label}: catalog must omit subagent");
            return;
        }
        let expected = in_source
            .unwrap_or_else(|| panic!("{label}: source must hold subagent"));
        if let Some(actual) = in_deferred {
            assert!(
                Arc::ptr_eq(expected, actual),
                "{label}: deferred_builtin_tools disagrees with eager_builtin_source"
            );
        }
        if let Some(actual) = in_tools {
            assert!(
                Arc::ptr_eq(expected, actual),
                "{label}: tools disagrees with eager_builtin_source"
            );
        }
        if let Some(actual) = in_catalog.as_ref() {
            assert!(
                Arc::ptr_eq(expected, actual),
                "{label}: deferred_catalog disagrees with eager_builtin_source"
            );
        }
        assert!(
            in_tools.is_some() || in_catalog.is_some(),
            "{label}: subagent must be reachable via tools or deferred_catalog"
        );
    };

    let dir = crate::TempTestDir::new("cleanup_rebuild_slots");
    for exposure in [
        ToolExposure::Full,
        ToolExposure::Core4WithDeferred,
        ToolExposure::ExactAllowlist,
    ] {
        for refresh in [false, true] {
            let label = format!("{exposure:?}_refresh_{refresh}");
            let mut session = AgentSession::new_with_options(
                dir.path().to_path_buf(),
                faux_model(),
                Arc::new(FauxProvider::new()),
                SessionManager::in_memory(dir.path()),
                Settings::default(),
                false,
                SessionInitOptions {
                    skip_default_tools: false,
                    skip_skills: true,
                    skip_prompt_templates: true,
                    no_context_files: true,
                    ..SessionInitOptions::default()
                },
            );
            session.session_policy.tool_exposure = exposure;
            if exposure == ToolExposure::ExactAllowlist {
                session.set_tools(vec![Arc::new(MockTool {
                    name: "read".to_string(),
                })]);
                session.session_policy.tool_exposure = exposure;
            }
            // Pre-build catalog state once for Core4WithDeferred so refresh=true hits steady state.
            session.rebuild_tool_exposure_inner(false);
            session.rebuild_tool_exposure_inner(refresh);
            assert_slots_agree(&session, &label, exposure != ToolExposure::ExactAllowlist);
        }
    }
}

#[tokio::test]
async fn dc_parent_deferred_mutation_hooks_denied_malformed_and_allowed_apply_patch() {
    use crate::harness_policy::ToolExposure;

    let dir = crate::TempTestDir::new("dc_parent_def_mut");
    std::fs::write(dir.path().join("bad.json"), "{ invalid json").unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        mehh_ai::faux_frontier_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings {
            harness_profile: Some(crate::settings::HarnessProfile::Auto),
            permission_mode: Some(crate::tool_inspection::PermissionMode::Auto),
            ..Settings::default()
        },
        true,
    );
    assert_eq!(session.session_policy().tool_exposure, ToolExposure::Core4WithDeferred);
    assert!(!session.tools().iter().any(|t| t.name() == "apply_patch"));
    assert!(session.tools().iter().any(|t| t.name() == "call_deferred_tool"));

    let (_u, _h, cfg) = session.prepare_prompt("go");
    let before = cfg.before_tool_call.expect("parent before_tool_call");
    let after = cfg.after_tool_call.expect("parent after_tool_call");
    let cancel = CancellationToken::new();

    // 1a. Malformed inner schema for deferred apply_patch (`patch` wrong type) -> fail closed.
    let bad_schema_args = serde_json::json!({
        "name": "apply_patch",
        "arguments": { "patch": 123 }
    })
    .as_object()
    .unwrap()
    .clone();
    let bad_schema_call = mehh_ai::faux_tool_call(
        "p_bad_schema",
        "call_deferred_tool",
        serde_json::Value::Object(bad_schema_args.clone()),
    );
    let bad_schema_res = before(
        mehh_agent::BeforeToolCallContext {
            assistant_message: mehh_ai::faux_assistant_message(""),
            tool_call: bad_schema_call,
            args: bad_schema_args,
            context: mehh_agent::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: Some(session.tools().to_vec()),
            },
        },
        cancel.clone(),
    )
    .await;
    assert!(bad_schema_res.block, "malformed deferred schema must block");

    // 1b. Parse error (`arguments_error`) on call_deferred_tool -> fail closed.
    let mut parse_err_call =
        mehh_ai::faux_tool_call("p_parse_err", "call_deferred_tool", serde_json::json!({}));
    parse_err_call.arguments_error = Some("invalid json".to_string());
    let parse_err_res = before(
        mehh_agent::BeforeToolCallContext {
            assistant_message: mehh_ai::faux_assistant_message(""),
            tool_call: parse_err_call,
            args: serde_json::Map::new(),
            context: mehh_agent::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: Some(session.tools().to_vec()),
            },
        },
        cancel.clone(),
    )
    .await;
    assert!(parse_err_res.block, "arguments_error must block");

    let valid_patch = "*** Begin Patch\n*** Update File: bad.json\n@@\n-{}\n+{ invalid json\n*** End Patch";
    let valid_args = serde_json::json!({
        "name": "apply_patch",
        "arguments": { "patch": valid_patch }
    })
    .as_object()
    .unwrap()
    .clone();
    let valid_call = mehh_ai::faux_tool_call(
        "p_patch",
        "call_deferred_tool",
        serde_json::Value::Object(valid_args.clone()),
    );
    let mut batch_assistant = mehh_ai::faux_assistant_message("");
    batch_assistant.content = vec![mehh_ai::AssistantContentBlock::ToolCall(valid_call.clone())];

    // 2. Chat mode denies deferred apply_patch, and errored (is_error=true) skips post_edit_check.
    session
        .set_permission_mode(crate::tool_inspection::PermissionMode::Chat)
        .await;
    let denied_res = before(
        mehh_agent::BeforeToolCallContext {
            assistant_message: batch_assistant.clone(),
            tool_call: valid_call.clone(),
            args: valid_args.clone(),
            context: mehh_agent::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: Some(session.tools().to_vec()),
            },
        },
        cancel.clone(),
    )
    .await;
    assert!(denied_res.block, "Chat mode must deny deferred apply_patch");

    session
        .set_permission_mode(crate::tool_inspection::PermissionMode::Auto)
        .await;
    let mut err_result = mehh_agent::AgentToolResult::text("failed");
    err_result.details = Some(serde_json::json!({ "files": [{ "op": "update", "path": "bad.json" }] }));
    let err_after = after(
        mehh_agent::AfterToolCallContext {
            assistant_message: batch_assistant.clone(),
            tool_call: valid_call.clone(),
            args: valid_args.clone(),
            result: err_result,
            is_error: true,
            duration_ms: Some(1),
            context: mehh_agent::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: Some(session.tools().to_vec()),
            },
        },
        cancel.clone(),
    )
    .await;
    assert!(
        err_after.content.is_none(),
        "errored deferred apply_patch must skip post_edit_check: {:?}",
        err_after.content
    );

    // 3. Allowed deferred apply_patch triggers real L0 post-edit check in parent after_tool_call.
    let allowed_res = before(
        mehh_agent::BeforeToolCallContext {
            assistant_message: batch_assistant.clone(),
            tool_call: valid_call.clone(),
            args: valid_args.clone(),
            context: mehh_agent::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: Some(session.tools().to_vec()),
            },
        },
        cancel.clone(),
    )
    .await;
    assert!(!allowed_res.block, "Auto mode must allow valid deferred apply_patch");

    let mut ok_result = mehh_agent::AgentToolResult::text("patched");
    ok_result.details = Some(serde_json::json!({ "files": [{ "op": "update", "path": "bad.json" }] }));
    let ok_after = after(
        mehh_agent::AfterToolCallContext {
            assistant_message: batch_assistant,
            tool_call: valid_call,
            args: valid_args,
            result: ok_result,
            is_error: false,
            duration_ms: Some(1),
            context: mehh_agent::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: Some(session.tools().to_vec()),
            },
        },
        cancel,
    )
    .await;
    let note_text: String = ok_after
        .content
        .unwrap_or_default()
        .iter()
        .filter_map(|b| match b {
            mehh_ai::ToolResultContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        note_text.contains("[auto-verify]") && note_text.contains("JSON syntax error"),
        "allowed deferred apply_patch must trigger L0 check in parent hook, got: {note_text:?}"
    );
}

#[tokio::test]
async fn dc_policy_real_l1_subprocess_role_switch_and_reload() {
    use crate::harness_policy::{L1SubprocessCeiling, PostEditVerifyLevel};

    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("dc_real_l1_reload");
    let home_dir = dir.path().join("home");
    let workspace = dir.path().join("workspace");
    let global_settings = home_dir.join(".mehh").join("agent").join("settings.json");
    let project_settings = workspace.join(".mehh").join("settings.json");
    std::fs::create_dir_all(global_settings.parent().unwrap()).unwrap();
    std::fs::create_dir_all(project_settings.parent().unwrap()).unwrap();
    let _home = crate::HomeGuard::enter(&home_dir, &_env_lock);

    // Global sets Auto + Frontier main (DeniedByAutoFrontierCeiling) and Standard worker (Allowed);
    // project tries to escalate main to Guided + autoVerify: true (blocked by GlobalL1Authority).
    std::fs::write(
        &global_settings,
        serde_json::json!({
            "harnessProfile": "auto",
            "defaultProvider": "anthropic",
            "defaultModel": "claude-opus-5-5",
            "workerModel": "claude-sonnet-5-5",
            "permissionMode": "auto"
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        &project_settings,
        serde_json::json!({
            "harnessProfile": "guided",
            "autoVerify": true,
            "defaultModel": "claude-sonnet-5-5"
        })
        .to_string(),
    )
    .unwrap();

    // Balanced delimiters (`:` missing `()`), so L0 reports nothing and ONLY real python L1 catches SyntaxError.
    let target_py = workspace.join("target.py");
    std::fs::write(&target_py, "def broken:\n    return 1\n").unwrap();

    let lead_model = mehh_ai::faux_frontier_model();
    let worker_model = mehh_ai::faux_standard_model();
    let mut session = AgentSession::new_with_trust(
        workspace.clone(),
        lead_model.clone(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&workspace),
        Settings::default(),
        true,
    );
    session.reload().unwrap();

    let make_write_ctx = |id: &str, path: &std::path::Path, total_writes_in_turn: usize| {
        let mut tc = mehh_ai::faux_tool_call(
            id,
            "write",
            serde_json::json!({ "path": path.to_string_lossy() }),
        );
        let mut assistant = mehh_ai::faux_assistant_message("");
        assistant.timestamp = 42;
        assistant.content = (0..total_writes_in_turn)
            .map(|i| {
                let mut call = tc.clone();
                if i > 0 {
                    call.id = format!("{id}_follow_{i}");
                }
                mehh_ai::AssistantContentBlock::ToolCall(call)
            })
            .collect();
        tc.id = id.to_string();
        let args = tc.arguments.clone();
        mehh_agent::AfterToolCallContext {
            assistant_message: assistant,
            tool_call: tc,
            args,
            result: mehh_agent::AgentToolResult::text("wrote"),
            is_error: false,
            duration_ms: Some(1),
            context: mehh_agent::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: None,
            },
        }
    };

    // 1. Lead before reload(): DeniedByAutoFrontierCeiling -> zero L1 subprocess spawned.
    let auth_before = session.global_l1_authority().expect("global authority resolved on reload");
    assert_eq!(
        crate::harness_policy::effective_role_l1_ceiling(&auth_before, false),
        L1SubprocessCeiling::DeniedByAutoFrontierCeiling
    );
    assert_eq!(
        crate::harness_policy::effective_role_l1_ceiling(&auth_before, true),
        L1SubprocessCeiling::Allowed
    );
    let lead_policy = session.compute_turn_policy_for_role(&lead_model, false);
    assert_eq!(lead_policy.post_edit_verify, PostEditVerifyLevel::L0Only);
    let lead_rt = session.auto_verify_runtime_from_policy(lead_policy);
    assert!(!crate::post_edit_check::level1_enabled(lead_rt));
    let tm_lead = std::sync::Mutex::new(crate::post_edit_check::TurnModifiedFiles::default());
    let (lead_note, lead_passed) = crate::post_edit_check::verify_modified_files_with_outcome(
        &make_write_ctx("w_lead_pre", &target_py, 1),
        &workspace,
        lead_rt,
        Some(&session.sandbox_config),
        Some(&session.inspection_manager),
        &tm_lead,
        CancellationToken::new(),
        None,
        None,
        None,
    )
    .await;
    assert_eq!((lead_note.as_deref(), lead_passed), (None, None));

    // 2. Role switch -> Worker: Allowed -> real python L1 subprocess spawns and fails on SyntaxError.
    let worker_policy = session.compute_turn_policy_for_role(&worker_model, true);
    assert_eq!(worker_policy.post_edit_verify, PostEditVerifyLevel::L0L1);
    let worker_rt = session.auto_verify_runtime_from_policy(worker_policy);
    assert_eq!(worker_rt.l1_ceiling, L1SubprocessCeiling::Allowed);
    let tm_worker = std::sync::Mutex::new(crate::post_edit_check::TurnModifiedFiles::default());
    let (worker_note, worker_passed) = crate::post_edit_check::verify_modified_files_with_outcome(
        &make_write_ctx("w_worker", &target_py, 1),
        &workspace,
        worker_rt,
        Some(&session.sandbox_config),
        Some(&session.inspection_manager),
        &tm_worker,
        CancellationToken::new(),
        None,
        None,
        None,
    )
    .await;
    assert_eq!(worker_passed, Some(false));
    let worker_note_str = worker_note.expect("worker L1 must report python SyntaxError");
    assert!(
        worker_note_str.contains("python ast check failed")
            && worker_note_str.contains("SyntaxError"),
        "expected python ast SyntaxError from worker L1, got: {worker_note_str:?}"
    );

    // 3. reload() with global harnessProfile=guided -> Lead transitions CeilingDenied -> Allowed.
    std::fs::write(
        &global_settings,
        serde_json::json!({
            "harnessProfile": "guided",
            "autoVerify": true,
            "defaultProvider": "anthropic",
            "defaultModel": "claude-opus-5-5",
            "workerModel": "claude-sonnet-5-5",
            "permissionMode": "auto"
        })
        .to_string(),
    )
    .unwrap();
    session.reload().unwrap();

    let auth_after = session.global_l1_authority().expect("global authority resolved after reload");
    assert_eq!(
        crate::harness_policy::effective_role_l1_ceiling(&auth_after, false),
        L1SubprocessCeiling::Allowed
    );
    let lead_after_policy = session.compute_turn_policy_for_role(&lead_model, false);
    assert_eq!(lead_after_policy.post_edit_verify, PostEditVerifyLevel::L0L1);
    let lead_after_rt = session.auto_verify_runtime_from_policy(lead_after_policy);
    assert!(crate::post_edit_check::level1_enabled(lead_after_rt));

    // Fix syntax and prove Lead L1 subprocess runs end-to-end and passes (Some(true)).
    std::fs::write(&target_py, "def ok():\n    return 1\n").unwrap();
    let tm_lead_ok = std::sync::Mutex::new(crate::post_edit_check::TurnModifiedFiles::default());
    let (ok_note, ok_passed) = crate::post_edit_check::verify_modified_files_with_outcome(
        &make_write_ctx("w_lead_ok", &target_py, 1),
        &workspace,
        lead_after_rt,
        Some(&session.sandbox_config),
        Some(&session.inspection_manager),
        &tm_lead_ok,
        CancellationToken::new(),
        None,
        None,
        None,
    )
    .await;
    assert_eq!((ok_note, ok_passed), (None, Some(true)));

    // Also prove flush_pending_level1 spawns real L1 after reload() when a second mutation fails early.
    let bad2_py = workspace.join("bad2.py");
    std::fs::write(&bad2_py, "def still_broken:\n    pass\n").unwrap();
    let pending_ctx = make_write_ctx("w_flush_1", &bad2_py, 2);
    let tm_flush = std::sync::Mutex::new(crate::post_edit_check::TurnModifiedFiles::default());
    let (mid_note, mid_passed) = crate::post_edit_check::verify_modified_files_with_outcome(
        &pending_ctx,
        &workspace,
        lead_after_rt,
        Some(&session.sandbox_config),
        Some(&session.inspection_manager),
        &tm_flush,
        CancellationToken::new(),
        None,
        None,
        None,
    )
    .await;
    assert_eq!((mid_note, mid_passed), (None, None), "non-last mutation defers L1");
    let (flush_note, flush_passed) = crate::post_edit_check::flush_pending_level1(
        &pending_ctx.assistant_message,
        &workspace,
        lead_after_rt,
        Some(&session.sandbox_config),
        Some(&session.inspection_manager),
        &tm_flush,
        &CancellationToken::new(),
        None,
        None,
    )
    .await;
    assert_eq!(flush_passed, Some(false));
    let flush_str = flush_note.expect("flush_pending_level1 must report python SyntaxError");
    assert!(
        flush_str.contains("python ast check failed") && flush_str.contains("SyntaxError"),
        "expected flushed L1 SyntaxError, got: {flush_str:?}"
    );
}
