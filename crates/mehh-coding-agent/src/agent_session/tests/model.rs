use super::super::*;
use super::{MockTool};
use mehh_ai::faux_model;
use mehh_ai::ThinkingLevel;
use mehh_ai::UserContent;
use mehh_ai::UserMessage;

#[test]
fn responses_phase_session_roundtrip() {
    let dir = crate::TempTestDir::new("responses_phase");
    let mut session = SessionManager::in_memory(dir.path());
    let model = mehh_ai::resolve_model("openai", Some("gpt-6.2-sol")).unwrap();
    let mut reply = mehh_ai::faux_assistant_message("checking");
    reply.api = model.api.clone();
    reply.provider = model.provider.clone();
    reply.model = model.id.clone();
    let signature = r#"{"v":1,"id":"msg_1","phase":"commentary"}"#;
    let mehh_ai::AssistantContentBlock::Text(block) = &mut reply.content[0] else { panic!() };
    block.text_signature = Some(signature.into());
    session.append_message(Message::Assistant(reply)).unwrap();
    let path = dir.path().join("phase.jsonl");
    session.export_jsonl(&path).unwrap();
    let reopened = SessionManager::open_existing_file(&path, dir.path()).unwrap();
    let messages = reopened.build_context_messages();
    let Message::Assistant(msg) = &messages[0] else { panic!() };
    let mehh_ai::AssistantContentBlock::Text(text) = &msg.content[0] else { panic!() };
    assert_eq!(text.text_signature.as_deref(), Some(signature));
    let ctx = mehh_ai::Context {
        system_prompt: None,
        tools: None,
        messages,
    };
    let req = mehh_ai::openai_responses::build_openai_responses_request(
        &model,
        &ctx,
        &mehh_ai::StreamOptions::default(),
    );
    assert_eq!(req["input"][0]["phase"], "commentary");
}

#[test]
fn test_default_provider_routing() {
    let mut model = faux_model();
    model.api = "mistral-conversations".to_string();
    model.provider = "mistral".to_string();
    assert_eq!(
        AgentSession::default_provider_for_model(&model).provider_kind(),
        "openai-completions"
    );

    model.api = "azure-openai-responses".to_string();
    model.provider = "azure-openai".to_string();
    assert_eq!(
        AgentSession::default_provider_for_model(&model).provider_kind(),
        "openai-completions"
    );

    model.api = "bedrock-converse-stream".to_string();
    model.provider = "amazon-bedrock".to_string();
    assert_eq!(
        AgentSession::default_provider_for_model(&model).provider_kind(),
        "openai-completions"
    );

    model.api = "google-vertex".to_string();
    model.provider = "google-vertex".to_string();
    assert_eq!(
        AgentSession::default_provider_for_model(&model).provider_kind(),
        "openai-completions"
    );

    model.api = "anthropic-messages".to_string();
    model.provider = "anthropic".to_string();
    assert_eq!(
        AgentSession::default_provider_for_model(&model).provider_kind(),
        "anthropic"
    );

    model.api = "openai-responses".to_string();
    model.provider = "openai".to_string();
    assert_eq!(
        AgentSession::default_provider_for_model(&model).provider_kind(),
        "openai-responses"
    );

    model.api = "faux".to_string();
    model.provider = "faux".to_string();
    assert_eq!(
        AgentSession::default_provider_for_model(&model).provider_kind(),
        "faux"
    );

    // Empty api falls back to provider name dispatch.
    model.api.clear();
    model.provider = "anthropic".to_string();
    assert_eq!(
        AgentSession::default_provider_for_model(&model).provider_kind(),
        "anthropic"
    );
    model.provider = "openai-codex".to_string();
    assert_eq!(
        AgentSession::default_provider_for_model(&model).provider_kind(),
        "openai-responses"
    );
    model.provider = "deepseek".to_string();
    assert_eq!(
        AgentSession::default_provider_for_model(&model).provider_kind(),
        "openai-completions"
    );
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
        super::super::subagent_api_key(&manager, &lead_key, &worker_provider, "anthropic").as_deref(),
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

#[test]
fn session_init_options_pre_resolved_worker_and_deferred_system_prompt_build_once() {
    let dir = crate::TempTestDir::new("sess_init_deferred");
    let worker_model = faux_model();
    let opts = SessionInitOptions {
        workflow: Default::default(),
        disable_shell_jobs: false,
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
    let settings = Settings {
        worker_model: Some("faux/faux-1".to_string()),
        ..Default::default()
    };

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
    let settings = Settings {
        auxiliary_model: Some("anthropic/aux-ant".to_string()),
        ..Default::default()
    };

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

