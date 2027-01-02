use super::super::*;
use super::{HeavyMockMcpTool, MockTool};
use mehh_agent::AgentTool;
use mehh_ai::faux_model;

#[test]
fn workflow_map_schema_prompt_and_execution_agree() {
    if option_env!("MEHH_BENCH_VARIANT").is_some() { return; }
    let dir = std::env::temp_dir().join(uuid::Uuid::now_v7().to_string());
    let mut session = AgentSession::new_with_trust(
        dir.clone(), faux_model(), Arc::new(mehh_ai::FauxProvider::default()),
        SessionManager::in_memory(&dir), Settings::default(), true,
    );
    use crate::HarnessProfile::{Guided, Minimal};
    use crate::workflow::Workflow::{Code, Default};
    for (workflow, profile, query) in [
        (Default, Guided, false),
        (Code, Guided, true),
        (Code, Minimal, false),
        (Code, Guided, true),
        (Default, Guided, false),
    ] {
        session.workflow = workflow;
        session.set_harness_profile_explicit(profile);
        let tool = session.allowed_builtin_tools_pool().into_iter().find(|t| t.name()=="analyze").unwrap();
        assert_eq!(tool.parameters()["properties"]["query"].is_object(), query);
        assert_eq!(session.system_prompt.contains("with `query`"), query && session.tools.iter().any(|t| t.name()=="analyze"));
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

#[test]
fn rotate_spill_registry_refreshes_subagent_shell_tools() {
    let dir = crate::TempTestDir::new("rotate_spill_subagent");
    let mut session = AgentSession::new_with_options(
        dir.path().to_path_buf(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
        SessionInitOptions {
            skip_skills: true,
            skip_prompt_templates: true,
            no_context_files: true,
            ..SessionInitOptions::default()
        },
    );
    let old_bash = session
        .tools()
        .iter()
        .find(|t| t.name() == "bash")
        .expect("bash tool present")
        .clone();
    let custom_sh: Arc<dyn AgentTool> = Arc::new(MockTool {
        name: "sh".to_string(),
    });
    session.set_subagent_with_child_tools(vec![Arc::clone(&old_bash), Arc::clone(&custom_sh)]);
    let builds_before = session.subagent_build_count_for_test();
    session.rotate_spill_registry();
    let children = session
        .subagent_child_tools()
        .expect("subagent_child_tools kept");
    let new_child_bash = children
        .iter()
        .find(|t| t.name() == "bash")
        .expect("bash still in subagent_child_tools");
    assert!(
        children.iter().any(|t| t.name() == "sh"),
        "non-builtin shell tool name must not be wiped during rotate_spill_registry"
    );
    assert!(
        !Arc::ptr_eq(&old_bash, new_child_bash),
        "rotate_spill_registry must replace stale shell tool Arc inside subagent_child_tools"
    );
    assert!(
        session.subagent_build_count_for_test() > builds_before,
        "rotate_spill_registry must rebuild subagent tool"
    );
}
