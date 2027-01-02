use mehh_agent::AgentTool;
use mehh_ai::{faux_model, StopReason, ThinkingLevel, UserContent, UserMessage};

use super::*;
use crate::SessionEntryKind;

mod compaction;
mod lifecycle;
mod model;
mod prompt;
mod reload;
mod tools;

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
    type StreamOptions = (Option<f64>, Option<u64>);
    struct CaptureStreamOptsProvider(Arc<std::sync::Mutex<Option<StreamOptions>>>);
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

    // Refusal and ContextExceeded are terminal failures too and must not
    // consume the pending hydration either.
    for reason in [
        mehh_ai::StopReason::Refusal,
        mehh_ai::StopReason::ContextExceeded,
    ] {
        let ast = Message::Assistant(mehh_ai::AssistantMessage {
            content: Vec::new(),
            api: session.model.api.clone(),
            provider: session.model.provider.clone(),
            model: session.model.id.clone(),
            response_id: None,
            usage: mehh_ai::Usage::default(),
            stop_reason: reason,
            error_message: Some("terminal".to_string()),
            timestamp: 12,
        });
        session.finish_prompt_async(&[ast]).await.unwrap();
        assert!(
            mehh_ai::lock_recover(&session.recent_files)
                .pending_compaction_id()
                .is_some(),
            "{reason:?} assistant message must not consume pending <recent_files> hydration"
        );
    }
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
    // s0: 7*0.025 + 5*0.012 + 3*0.005 = 0.25. All used token types have rates.
    // s1: 11*0.025 + 9*0.025 = 0.50 -> total 0.75
    model.cost = ModelCost {
        input: 25_000.0,
        output: 25_000.0,
        cache_read: 12_000.0,
        cache_write: 5_000.0,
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
        // The ledger must price the tokens, ignoring a stale provider estimate.
        msg.usage.cost.total = 99.0;
        msg
    };

    let main_faux = Arc::new(mehh_ai::FauxProvider::new());
    let worker_faux = Arc::new(mehh_ai::FauxProvider::new());
    let aux_faux = Arc::new(mehh_ai::FauxProvider::new());
    let mut model = mehh_ai::faux_model();
    model.context_window = 128_000;
    // 10 input and 5 output tokens cost $1 per call.
    model.cost.input = 50_000.0;
    model.cost.output = 100_000.0;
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
    assert_eq!(ledger.cost_snapshot().unpriced_calls, 0);
    assert!((ledger.cost_snapshot().known_usd - 6.0).abs() < 1e-9);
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
    let settings = Settings {
        auto_mode_classifier: Some(false),
        ..Default::default()
    };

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
            mehh_ai::sha256_hex(b"sess-owner"),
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
            mehh_ai::sha256_hex(b"sess-other"),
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
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let _spill_root = mehh_test_support::EnvVarGuard::set(
        if cfg!(windows) { "LOCALAPPDATA" } else { "XDG_RUNTIME_DIR" },
        dir.path().to_str().unwrap(),
    );
    let flat_dir = mehh_tools::web::output::spill_dir();
    mehh_ai::oauth::create_private_dir_all(&flat_dir).unwrap();
    let forged_flat = flat_dir.join(format!("shell-1-{}.log", uuid::Uuid::new_v4()));
    std::fs::write(&forged_flat, b"forged flat shell spill").unwrap();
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
                format!("tc_{idx}"),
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

#[test]
fn audit_mcp_only_keeps_visible_and_deferred_mcp() {
    let dir = crate::TempTestDir::new("mcp_only");
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(), mehh_ai::faux_model(), Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir.path()), Settings::default(), true,
    );
    session.set_tools_with_filter(Vec::new(), CliToolFilter {
        no_builtin: true, ..Default::default()
    });
    let echo: Arc<dyn AgentTool> = Arc::new(SchemaDeferredMcpTool {
        name: "mcp__srv__echo",
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    });
    session.sync_mcp_tools(vec![echo.clone()]);
    assert_eq!(session.tools().iter().map(|t| t.name()).collect::<Vec<_>>(), ["mcp__srv__echo"]);
    session.sync_mcp_tools_with_policy(vec![echo], McpDeferralPolicy {
        force_defer_servers: ["srv".into()].into_iter().collect(), ..Default::default()
    });
    session.refresh_web_tools();
    assert_eq!(session.deferred_catalog().unwrap().len(), 1);
    assert!(session.tools().iter().all(|t| matches!(t.name(), "tool_search" | "call_deferred_tool")));
}
