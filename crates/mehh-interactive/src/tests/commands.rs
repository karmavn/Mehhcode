use crate::*;
use super::{ProviderEnvClearGuard, make_test_session, make_test_session_in, make_test_state, temp_dir};
use mehh_coding_agent::session::SessionManager;
use mehh_coding_agent::settings::Settings;

#[test]
fn test_refresh_settings_selector_preserves_cursor() {
    let settings = Settings::default();
    let mut state = make_test_state();
    state.selector = Some(Selector {
        kind: SelectorKind::Settings,
        list: SelectList::new(settings_selector_items(&settings), 8),
        settings_list: Some(build_settings_list(&settings)),
    });
    state.selector.as_mut().unwrap().list.set_filter("the");
    state.selector.as_mut().unwrap().list.selected = 3;

    refresh_settings_selector(&mut state, &settings);

    let sel = state.selector.as_ref().unwrap();
    assert_eq!(sel.list.selected, 3, "list cursor must stay on the toggled row");
    assert_eq!(sel.list.filter, "the", "the active filter must survive a toggle");
    assert_eq!(
        sel.settings_list.as_ref().unwrap().selected,
        3,
        "detail pane must follow the same row"
    );
    assert_eq!(
        sel.settings_list.as_ref().unwrap().filter, "the",
        "detail pane must keep the same filter"
    );
}

#[test]
fn test_render_interactive_frame_hides_empty_queue_counters() {
    let session = make_test_session();
    let state = make_test_state();
    let editor = Editor::new();
    let joined = render_interactive_frame(&state, &editor, &session, 80, 24).join("\n");
    assert!(!joined.contains("steering: 0"));
    assert!(!joined.contains("follow-up: 0"));
}

#[test]
fn test_render_interactive_frame_tool_call_hides_internal_id() {
    let session = make_test_session();
    let mut state = make_test_state();
    state.push_item(TranscriptItem::ToolCall {
        id: "tc_secret_id".to_string(),
        name: "read".to_string(),
        status: "completed".to_string(),
        is_error: false,
        args_summary: String::new(),
        output_preview: Vec::new(),
        diff: None,
        duration_ms: None,
    });
    let editor = Editor::new();
    let plain = mehh_tui::strip_ansi(
        &render_interactive_frame(&state, &editor, &session, 80, 24).join("\n"),
    );
    assert!(plain.contains("read"));
    assert!(!plain.contains("tc_secret_id"));
    assert!(
        !plain.contains("completed"),
        "completed status is redundant noise"
    );
}

#[test]
fn test_render_interactive_frame_anchors_dock_and_footer_to_bottom() {
    let session = make_test_session();
    let mut state = make_test_state();
    for i in 0..3 {
        state.push_item(TranscriptItem::User(format!("question {i}")));
    }
    let editor = Editor::new().with_placeholder("Type a message...");
    let lines = render_interactive_frame(&state, &editor, &session, 80, 24);
    assert_eq!(lines.len(), 24, "frame must fill the terminal exactly");
    assert!(
        lines[23].contains("/help"),
        "footer must sit on the last row"
    );
    assert!(
        lines.iter().any(|l| l.contains("Type a message...")),
        "editor must stay visible even with a short transcript"
    );
}

#[test]
fn test_render_interactive_frame_uses_theme_tokens() {
    let session = make_test_session();
    let mut state = make_test_state();

    let mut theme = Theme::dark();
    theme.accent = "\x1b[38;2;1;2;3m".to_string();
    theme.user_prefix = "\x1b[38;2;4;5;6m".to_string();
    theme.text = "\x1b[38;2;7;8;9m".to_string();
    theme.dim = "\x1b[38;2;10;11;12m".to_string();
    theme.thinking_text = "\x1b[38;2;13;14;15m".to_string();
    theme.tool_success = "\x1b[38;2;16;17;18m".to_string();
    state.theme = theme;

    state.push_item(TranscriptItem::User("Hello there".to_string()));
    state.push_item(TranscriptItem::Assistant {
        thinking: "pondering".to_string(),
        text: "Hi".to_string(),
    });
    state.push_item(TranscriptItem::ToolCall {
        id: "t1".to_string(),
        name: "read".to_string(),
        status: "completed".to_string(),
        is_error: false,
        args_summary: String::new(),
        output_preview: Vec::new(),
        diff: None,
        duration_ms: None,
    });
    state.push_item(TranscriptItem::System("note".to_string()));

    let editor = Editor::new().with_prefix("> ");
    let lines = render_interactive_frame(&state, &editor, &session, 80, 24);
    let joined = lines.join("\n");

    assert!(joined.contains("\x1b[38;2;1;2;3m"), "accent token missing");
    assert!(
        joined.contains("\x1b[38;2;4;5;6m"),
        "user prefix token missing"
    );
    assert!(joined.contains("\x1b[38;2;7;8;9m"), "text token missing");
    assert!(joined.contains("\x1b[38;2;10;11;12m"), "dim token missing");
    assert!(
        joined.contains("\x1b[38;2;13;14;15m"),
        "thinking token missing"
    );
    assert!(
        joined.contains("\x1b[38;2;16;17;18m"),
        "tool success token missing"
    );

    // No hardcoded ANSI from the previous implementation remains.
    assert!(
        !joined.contains("\x1b[1;36m"),
        "hardcoded header accent remains"
    );
    assert!(
        !joined.contains("\x1b[1;32m"),
        "hardcoded user prefix remains"
    );
    assert!(
        !joined.contains("\x1b[2;3m"),
        "hardcoded thinking style remains"
    );
}

#[test]
fn test_render_interactive_frame_uses_markdown_theme() {
    let session = make_test_session();
    let mut state = make_test_state();

    let mut theme = Theme::dark();
    theme.md_heading = "\x1b[38;2;200;100;50m".to_string();
    state.theme = theme;

    state.push_item(TranscriptItem::Assistant {
        thinking: String::new(),
        text: "# Custom Heading".to_string(),
    });

    let editor = Editor::new();
    let lines = render_interactive_frame(&state, &editor, &session, 80, 24);
    let joined = lines.join("\n");
    assert!(
        joined.contains("\x1b[38;2;200;100;50m"),
        "markdown heading token missing"
    );
}

#[test]
fn test_render_interactive_frame_respects_hide_thinking_block() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    state.push_item(TranscriptItem::Assistant {
        thinking: "secret reasoning".to_string(),
        text: "visible answer".to_string(),
    });

    let editor = Editor::new();
    let visible = render_interactive_frame(&state, &editor, &session, 80, 24).join("\n");
    assert!(visible.contains("Thought for") || visible.contains("Thinking"));
    assert!(visible.contains("visible answer"));

    session.settings.hide_thinking_block = Some(true);
    let hidden = render_interactive_frame(&state, &editor, &session, 80, 24).join("\n");
    assert!(!hidden.contains("Thought for") && !hidden.contains("Thinking"));
    assert!(hidden.contains("visible answer"));
}

#[tokio::test]
async fn settings_command_cycles_and_sets_cache_retention_without_shifting_existing_rows() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    struct CacheEnvGuard(Option<std::ffi::OsString>);
    impl Drop for CacheEnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("MEHH_CACHE_RETENTION", v),
                None => std::env::remove_var("MEHH_CACHE_RETENTION"),
            }
        }
    }
    let _env_guard = CacheEnvGuard(std::env::var_os("MEHH_CACHE_RETENTION"));
    std::env::remove_var("MEHH_CACHE_RETENTION");

    let dir = temp_dir("mehh_settings_cache_retention");
    let settings_file = dir.join("settings.json");

    let mut session = make_test_session();
    let mut state = make_test_state();
    state.settings_file = Some(settings_file.clone());

    assert_eq!(
        handle_slash_command("/settings", &mut session, &mut state, None).await,
        SlashCommandOutcome::Handled
    );
    let sel = state.selector.as_mut().expect("settings selector");
    let sl = sel.settings_list.as_mut().expect("settings_list");
    for _ in 0..5 {
        sl.move_down();
    }
    assert_eq!(
        sl.selected_item().map(|i| i.id.as_str()),
        Some("steering_mode"),
        "existing row indices must stay unchanged before appending cache_retention"
    );
    assert_eq!(
        sl.items.get(7).map(|i| i.id.as_str()),
        Some("cache_retention")
    );

    // Clear selector and test MEHH_CACHE_RETENTION env reflection in /settings & cycling.
    state.selector = None;
    std::env::set_var("MEHH_CACHE_RETENTION", "long");
    let snap = effective_settings_snapshot(&session).await;
    assert_eq!(snap.cache_retention, Some(mehh_ai::CacheRetention::Long));
    assert_eq!(
        build_settings_list(&snap)
            .items
            .get(7)
            .map(|i| i.current_value.as_str()),
        Some("long")
    );
    // Cycling with MEHH_CACHE_RETENTION=long active steps long -> none -> short -> long.
    apply_setting_cycle("cache_retention", &mut session, &mut state).unwrap();
    assert_eq!(
        session.settings.cache_retention,
        Some(mehh_ai::CacheRetention::None)
    );
    std::env::remove_var("MEHH_CACHE_RETENTION");
    session.settings.cache_retention = None;

    apply_setting_cycle("cache_retention", &mut session, &mut state).unwrap();
    assert_eq!(
        session.settings.cache_retention,
        Some(mehh_ai::CacheRetention::Long)
    );
    apply_setting_cycle("cache_retention", &mut session, &mut state).unwrap();
    assert_eq!(
        session.settings.cache_retention,
        Some(mehh_ai::CacheRetention::None)
    );
    apply_setting_cycle("cache_retention", &mut session, &mut state).unwrap();
    assert_eq!(
        session.settings.cache_retention,
        Some(mehh_ai::CacheRetention::Short)
    );

    // Tab autocomplete exposes cache_retention key and marks current value via real editor pipeline.
    let mut editor = Editor::new();
    editor.set_text("/settings ");
    crate::update_autocomplete_with_context(&mut editor, "/settings ", &dir, Some(&session), None);
    let key_ac = editor.autocomplete.as_ref().expect("/settings key popup");
    assert!(key_ac.items.iter().any(|i| i.label == "cache_retention"));

    editor.set_text("/settings cache_retention ");
    crate::update_autocomplete_with_context(
        &mut editor,
        "/settings cache_retention ",
        &dir,
        Some(&session),
        None,
    );
    let val_ac = editor
        .autocomplete
        .as_ref()
        .expect("/settings cache_retention popup");
    assert_eq!(val_ac.items.len(), 3);
    assert!(val_ac.items.iter().any(|i| {
        i.id == "short"
            && i.description
                .as_deref()
                .is_some_and(|d| d.contains("(current)"))
    }));

    assert_eq!(
        handle_slash_command("/settings cache_retention long", &mut session, &mut state, None)
            .await,
        SlashCommandOutcome::Handled
    );
    assert_eq!(
        session.settings.cache_retention,
        Some(mehh_ai::CacheRetention::Long)
    );

    persist_settings(
        &session.settings,
        "cache_retention",
        state.settings_file.as_deref(),
    )
    .unwrap();
    let persisted = SettingsManager::load_file(&settings_file).unwrap();
    assert_eq!(persisted.cache_retention, Some(mehh_ai::CacheRetention::Long));

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn sandbox_command_and_settings_rows_preserve_indices_and_enforce_trust() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("sandbox_tui");
    let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        mehh_ai::faux_model(),
        Arc::new(mehh_ai::FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    let mut state = make_test_state();

    handle_slash_command("/sandbox status", &mut session, &mut state, None).await;
    let status_out = match state.items.last() {
        Some(TranscriptItem::System(s)) => s.clone(),
        other => panic!("expected system status output, got {other:?}"),
    };
    assert!(status_out.contains("Sandbox Status:"));
    assert!(status_out.contains("Policy: workspace_write"));

    handle_slash_command("/sandbox policy read-only", &mut session, &mut state, None).await;
    assert_eq!(
        session.sandbox_config_snapshot().policy,
        mehh_sandbox::SandboxPolicy::ReadOnly
    );
    handle_slash_command("/sandbox allow api.github.com", &mut session, &mut state, None).await;
    assert_eq!(
        session.sandbox_config_snapshot().allowed_domains,
        vec!["api.github.com".to_string()]
    );
    let ro_net_frame = render_interactive_frame(&state, &Editor::new(), &session, 120, 30);
    assert!(
        ro_net_frame
            .iter()
            .any(|l| mehh_tui::strip_ansi(l).contains("[sb:ro+net]")),
        "expected [sb:ro+net] badge when ReadOnly + Allowlist active"
    );
    let deny_plan =
        commands::slash_argument_candidates("/sandbox", " deny api", 17, Some(&session), None)
            .expect("deny autocomplete must suggest active domains");
    assert!(
        deny_plan
            .candidates
            .iter()
            .any(|it| it.id == "api.github.com"),
        "expected api.github.com in /sandbox deny suggestions"
    );
    // Cycling sandbox_policy via Settings overlay must not persist transient session network promotion.
    let saved_settings_path = dir.path().join("settings.json");
    state.settings_file = Some(saved_settings_path.clone());
    events::cycle_active_setting_and_refresh("sandbox_policy", true, &mut session, &mut state)
        .await;
    let persisted = std::fs::read_to_string(&saved_settings_path).unwrap_or_default();
    assert!(
        !persisted.contains("allowlist"),
        "transient /sandbox allow promotion must not leak into saved settings: {persisted}"
    );
    handle_slash_command("/sandbox deny api.github.com", &mut session, &mut state, None).await;
    assert!(session.sandbox_config_snapshot().allowed_domains.is_empty());
    assert_eq!(
        session.sandbox_config_snapshot().network,
        mehh_sandbox::NetworkMode::Off,
        "denying last auto-promoted domain must restore NetworkMode::Off"
    );
    handle_slash_command("/sandbox strict on", &mut session, &mut state, None).await;
    assert!(session.sandbox_config_snapshot().strict);
    handle_slash_command("/sandbox audit", &mut session, &mut state, None).await;
    let audit_out = match state.items.last() {
        Some(TranscriptItem::System(s)) => s.clone(),
        other => panic!("expected audit output, got {other:?}"),
    };
    assert!(audit_out.contains("Security Audit:"));

    // Settings rows: 0..7 unchanged (theme at 3, steering_mode at 5); sandbox at 8..10; wave1..3 perf at 11..14.
    let list = build_settings_list(&session.settings);
    let items = &list.items;
    assert_eq!(items.len(), 15);
    assert_eq!(items[3].id, "theme");
    assert_eq!(items[5].id, "steering_mode");
    assert_eq!(items[8].id, "sandbox_policy");
    assert_eq!(items[9].id, "sandbox_network");
    assert_eq!(items[10].id, "sandbox_strict");
    assert_eq!(items[11].id, "harness_profile");
    assert_eq!(items[12].id, "sticky_lead_worker");
    assert_eq!(items[13].id, "auxiliary_model");
    assert_eq!(items[14].id, "auto_verify");

    // copy_toggle updates only the targeted sandbox subfield while preserving domains/roots.
    let mut target = Settings {
        sandbox: Some(mehh_coding_agent::settings::SandboxSettings {
            policy: Some(mehh_sandbox::SandboxPolicy::ReadOnly),
            allowed_domains: Some(vec!["crates.io".to_string()]),
            writable_roots: Some(vec![dir.path().join("extra")]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let source = Settings {
        sandbox: Some(mehh_coding_agent::settings::SandboxSettings {
            policy: Some(mehh_sandbox::SandboxPolicy::WorkspaceWrite),
            ..Default::default()
        }),
        ..Default::default()
    };
    copy_toggle(&mut target, &source, "sandbox_policy");
    let target_sb = target.sandbox.unwrap();
    assert_eq!(target_sb.policy, Some(mehh_sandbox::SandboxPolicy::WorkspaceWrite));
    assert_eq!(target_sb.allowed_domains, Some(vec!["crates.io".to_string()]));
    assert_eq!(target_sb.writable_roots, Some(vec![dir.path().join("extra")]));

    // Untrusted session refuses relaxing sandbox via /sandbox.
    let mut untrusted = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        mehh_ai::faux_model(),
        Arc::new(mehh_ai::FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    let mut u_state = make_test_state();
    handle_slash_command("/sandbox policy full-access", &mut untrusted, &mut u_state, None).await;
    assert_eq!(
        untrusted.sandbox_config_snapshot().policy,
        mehh_sandbox::SandboxPolicy::ReadOnly
    );
    handle_slash_command("/sandbox net full", &mut untrusted, &mut u_state, None).await;
    assert_eq!(
        untrusted.sandbox_config_snapshot().network,
        mehh_sandbox::NetworkMode::Off
    );

    // ToolExecutionEnd surfaces structured remediationHint within 8-line preview cap.
    apply_agent_event(
        &mut state,
        &AgentEvent::ToolExecutionStart {
            tool_call_id: "tc-sb-1".into(),
            tool_name: "bash".into(),
            args: serde_json::json!({ "command": "curl https://evil.example" })
                .as_object()
                .unwrap()
                .clone(),
        },
    );
    let mut res = mehh_agent::AgentToolResult::text(
        (1..=12).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n"),
    );
    res.is_error = Some(true);
    res.details = Some(serde_json::json!({
        "sandbox": {
            "violation": {
                "kind": "network_blocked",
                "summary": "Outbound host blocked",
                "blockedHosts": ["evil.example"],
                "remediationHint": "Run `/sandbox allow evil.example` to permit temporary access."
            }
        }
    }));
    apply_agent_event(
        &mut state,
        &AgentEvent::ToolExecutionEnd {
            tool_call_id: "tc-sb-1".into(),
            tool_name: "bash".into(),
            result: res,
            is_error: true,
            duration_ms: Some(10),
        },
    );
    let preview = state
        .items
        .iter()
        .rev()
        .find_map(|it| match it {
            TranscriptItem::ToolCall { id, output_preview, .. } if id == "tc-sb-1" => {
                Some(output_preview.clone())
            }
            _ => None,
        })
        .expect("recorded ToolCall item");
    assert!(preview.len() <= 8, "preview must stay capped at 8 lines: {preview:?}");
    assert!(
        preview
            .iter()
            .any(|l| l.contains("/sandbox allow evil.example")),
        "expected remediationHint in output_preview: {preview:?}"
    );
}

#[tokio::test]
async fn sandbox_status_case_insensitive_and_fork_clone_clear_ephemeral_state() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("interactive_fork_clone_sandbox");
    let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        mehh_ai::faux_model(),
        Arc::new(mehh_ai::FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    let mut state = make_test_state();

    handle_slash_command("/sandbox STATUS", &mut session, &mut state, None).await;
    let out = match state.items.last() {
        Some(TranscriptItem::System(s)) => s.clone(),
        other => panic!("expected sandbox status output, got {other:?}"),
    };
    assert!(
        out.contains("Sandbox Status:"),
        "/sandbox STATUS must match case-insensitively: {out}"
    );

    let first_id = session
        .session
        .append_message(mehh_ai::Message::User(mehh_ai::UserMessage {
            content: mehh_ai::UserContent::Text("hi".to_string()),
            timestamp: mehh_ai::now_ms(),
        }))
        .unwrap();
    let target_file = dir.path().join("x.txt");
    std::fs::write(&target_file, b"new").unwrap();
    session.undo_store.push_single_file_tx(
        "x".to_string(),
        target_file.clone(),
        target_file.clone(),
        Some(b"old".to_vec()),
        mehh_ai::sha256_bytes(b"new"),
        "edit x.txt".to_string(),
    );
    session.todo_state.write().await.add("old todo".to_string());
    session.steer("queued steer");

    handle_slash_command(&format!("/fork {first_id}"), &mut session, &mut state, None).await;
    assert!(!session.undo_store.has_transaction(), "/fork must clear undo_store");
    assert!(session.todo_state.read().await.items.is_empty(), "/fork must clear todo_state");
    assert_eq!(session.pending_steering_count(), 0, "/fork must clear steering queue");

    session.undo_store.push_single_file_tx(
        "x".to_string(),
        target_file.clone(),
        target_file,
        Some(b"old".to_vec()),
        mehh_ai::sha256_bytes(b"new"),
        "edit x.txt".to_string(),
    );
    session.todo_state.write().await.add("clone todo".to_string());
    session.follow_up("queued followup");

    handle_slash_command("/clone", &mut session, &mut state, None).await;
    assert!(!session.undo_store.has_transaction(), "/clone must clear undo_store");
    assert!(session.todo_state.read().await.items.is_empty(), "/clone must clear todo_state");
    assert_eq!(session.pending_follow_up_count(), 0, "/clone must clear follow_up queue");
}

#[tokio::test]
async fn slash_model_switches_to_unlisted_future_generation_and_rejects_garbage() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let _env_clear = ProviderEnvClearGuard::clear_all();

    let dir = crate::TempTestDir::new("tui_future_model_switch");
    let home = dir.path().join("home");
    let _home = crate::HomeGuard::enter(&home, &_env_lock);
    let auth_file = dir.path().join("auth.json");
    let models_file = dir.path().join("models.json");
    let disc_file = dir.path().join("discovered-models.json");
    let settings_file = dir.path().join("settings.json");

    for (prov, key) in [("anthropic", "sk-ant-test"), ("openai", "sk-oai-test")] {
        mehh_coding_agent::auth::save_credential(
            prov,
            &mehh_ai::StoredCredential::ApiKey {
                key: Some(key.to_string()),
                env: None,
            },
            Some(&auth_file),
        )
        .unwrap();
    }

    let mut session = make_test_session_in(home.join("ws"));
    let mut state = InteractiveState::new(Vec::new(), &session.settings);
    state.auth_file = Some(auth_file);
    state.models_file = Some(models_file);
    state.discovered_models_file = Some(disc_file);
    state.settings_file = Some(settings_file);

    handle_slash_command(
        "/model claude-mythos-6-1",
        &mut session,
        &mut state,
        None,
    )
    .await;
    assert_eq!(session.model.provider, "anthropic");
    assert_eq!(session.model.id, "claude-mythos-6-1");
    assert_eq!(session.model.context_window, 1_000_000);
    assert_eq!(session.model.max_tokens, 128_000);
    assert!(session.model.reasoning);
    assert_eq!(session.thinking_level(), Some(ThinkingLevel::Medium));

    handle_slash_command(
        "/model openai/gpt-7-astra",
        &mut session,
        &mut state,
        None,
    )
    .await;
    assert_eq!(session.model.provider, "openai");
    assert_eq!(session.model.id, "gpt-7-astra");
    assert_eq!(session.model.context_window, 1_050_000);
    assert_eq!(session.model.max_tokens, 128_000);
    assert!(session.model.reasoning);

    handle_slash_command(
        "/model nonexistent-model-xyz",
        &mut session,
        &mut state,
        None,
    )
    .await;
    assert_eq!(session.model.id, "gpt-7-astra", "garbage model must not switch");
}

#[tokio::test]
async fn m8_5_oauth_login_client_blocks_loopback() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        let _ = listener.accept().await;
    });

    let client = crate::commands::oauth_login_http_client().unwrap();
    let res = client
        .get(format!("http://127.0.0.1:{port}/token"))
        .send()
        .await;
    srv.abort();
    assert!(
        res.is_err(),
        "OAuth login HTTP client must use PublicOnly policy and reject loopback targets"
    );
}

#[test]
fn i8_2_and_m8_3_quoted_at_boundaries_and_case_insensitive_slash_autocomplete() {
    let dir = crate::TempTestDir::new("i8_2_m8_3_complete");
    std::fs::write(dir.path().join("notes.txt"), "paren body").unwrap();
    std::fs::write(dir.path().join("my doc.txt"), "bracket body").unwrap();

    // [I8.2] Paired delimiter boundaries around @tokens match autocomplete and expand cleanly
    let (expanded, _blocks) =
        expand_prompt_with_files(dir.path(), "check (@notes.txt) and [@\"my doc.txt\"]").unwrap();
    assert!(
        expanded.contains("(<file name=\"notes.txt\">\nparen body\n</file>)"),
        "expected (@notes.txt) to expand inside parens: {expanded}"
    );
    assert!(
        expanded.contains("[<file name=\"my doc.txt\">\nbracket body\n</file>]"),
        "expected [@\"my doc.txt\"] to expand inside brackets: {expanded}"
    );

    // [M8.3] Case-insensitive slash command autocomplete (and exact-match closing)
    let mut editor = Editor::new();
    editor.set_text("/THE");
    update_autocomplete_with_cwd(&mut editor, "/THE", dir.path());
    let ac = editor
        .autocomplete
        .as_ref()
        .expect("uppercase /THE prefix must show /theme candidate");
    assert_eq!(ac.items[0].id, "/theme");

    editor.set_text("/THEME");
    update_autocomplete_with_cwd(&mut editor, "/THEME", dir.path());
    assert!(
        editor.autocomplete.is_none(),
        "case-insensitive exact slash command /THEME must close autocomplete so Enter submits"
    );
}

#[test]
fn connect_autocomplete_honors_session_models_file_without_global_fallback() {
    let _env_lock = crate::ENV_MUTEX.blocking_lock();
    let dir = crate::TempTestDir::new("connect_ac_session_models");
    let home = dir.path().join("home");
    let ws = home.join("ws");
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    let _home = crate::HomeGuard::enter(&home, &_env_lock);

    // Put a decoy provider in default ~/.mehh/agent/models.json to prove scoped session.models_file wins.
    let default_agent_dir = home.join(".mehh").join("agent");
    std::fs::create_dir_all(&default_agent_dir).unwrap();
    std::fs::write(
        default_agent_dir.join("models.json"),
        r#"{"providers":{"decoy-global":{"baseUrl":"https://decoy.example/v1","models":[{"id":"d1"}]}}}"#,
    )
    .unwrap();

    let custom_models = dir.path().join("custom_models.json");
    std::fs::write(
        &custom_models,
        r#"{"providers":{"scoped-proxy":{"baseUrl":"https://scoped.example/v1","models":[{"id":"s1"}]}}}"#,
    )
    .unwrap();

    let mut session = make_test_session_in(ws);
    session.set_config_paths(None, Some(custom_models));

    // 1. slash_argument_candidates path (caches.custom_provider_ids == None)
    let plan = commands::slash_argument_candidates("/connect", " ", 9, Some(&session), None)
        .expect("/connect arg autocomplete plan");
    assert!(
        plan.candidates.iter().any(|c| c.id == "scoped-proxy"),
        "expected scoped-proxy from session.models_file: {:?}",
        plan.candidates.iter().map(|c| &c.id).collect::<Vec<_>>()
    );
    assert!(
        plan.candidates.iter().all(|c| c.id != "decoy-global"),
        "must not fall back to default models.json when session.models_file is configured"
    );

    // 2. update_autocomplete_for_state path when state.models_file == None and cache == None
    let mut state = make_test_state();
    state.models_file = None;
    state.cached_custom_provider_ids = None;
    let mut editor = Editor::new();
    editor.set_text("/connect sco");
    update_autocomplete_for_state(&mut editor, &session, &mut state, None);
    assert_eq!(
        state.cached_custom_provider_ids,
        Some(vec!["scoped-proxy".to_string()])
    );
}

#[tokio::test]
async fn startup_mcp_signal_attaches_tools_after_first_frame_and_before_first_turn() {
    use mehh_mcp::jsonrpc::{JsonRpcMessage, JsonRpcResponse};
    use mehh_mcp::transport::{InMemoryTransport, McpTransport};

    let (c_tr, s_tr) = InMemoryTransport::pair();
    tokio::spawn(async move {
        while let Some(Ok(msg)) = s_tr.recv().await {
            if let JsonRpcMessage::Request(req) = msg {
                let result = match req.method.as_str() {
                    "initialize" => serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "startup-srv", "version": "1.0" }
                    }),
                    "tools/list" => serde_json::json!({
                        "tools": [{
                            "name": "ping",
                            "description": "Ping MCP tool",
                            "inputSchema": { "type": "object" }
                        }]
                    }),
                    _ => serde_json::json!({}),
                };
                let _ = s_tr
                    .send(JsonRpcMessage::Response(JsonRpcResponse::success(req.id, result)))
                    .await;
            }
        }
    });

    let client = Arc::new(mehh_mcp::McpClient::connect(Arc::new(c_tr)).await.unwrap());
    let tools = client.list_tools().await.unwrap();
    let mut connected_mgr = McpManager::default();
    connected_mgr.attach_client_for_test("startup-srv", client, tools);

    let dir = crate::TempTestDir::new("startup_mcp_signal");
    let mut session = make_test_session_in(dir.path().to_path_buf());
    session.set_api_key(Some("test-key".to_string()));
    let mut state = make_test_state();
    state.mcp_connecting = true;
    state.pending_startup_prompt =
        Some(("hello mcp".to_string(), "hello mcp".to_string(), true));
    assert!(!session.tools().iter().any(|t| t.name().contains("ping")));

    let mut mcp_slot: Option<McpManager> = None;
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut turn_running = false;
    crate::events::apply_startup_mcp_signal(
        (state.startup_mcp_generation, Ok(connected_mgr)),
        &mut mcp_slot,
        &mut session,
        &mut state,
        &agent_tx,
        &mut turn_running,
    )
    .await;

    assert!(!state.mcp_connecting);
    assert!(mcp_slot.is_some());
    assert!(
        session.tools().iter().any(|t| t.name().contains("ping")),
        "startup MCP tools must attach to session before the queued first turn runs"
    );
    assert!(state.pending_startup_prompt.is_none());
    assert!(turn_running, "queued startup prompt must launch once MCP attaches");
    assert!(state.fg_op_handle.is_some());
    if let Some(h) = state.fg_op_handle.take() {
        h.abort();
    }
    if let Some(mgr) = mcp_slot {
        mgr.close_all().await;
    }
}

#[tokio::test]
async fn slash_autocomplete_includes_loaded_skills_and_prompt_templates() {
    let dir = crate::TempTestDir::new("ac_skills_templates");
    let mut session = make_test_session_in(dir.path().to_path_buf());
    session.skills.push(mehh_coding_agent::skills::Skill {
        name: "audit-security".to_string(),
        description: "Security checklist".to_string(),
        file_path: dir.path().join("audit.md"),
        base_dir: dir.path().to_path_buf(),
        disable_model_invocation: false,
        root_dir: None,
    });
    session.skills.push(mehh_coding_agent::skills::Skill {
        name: "hidden-skill".to_string(),
        description: "Internal only".to_string(),
        file_path: dir.path().join("hidden.md"),
        base_dir: dir.path().to_path_buf(),
        disable_model_invocation: true,
        root_dir: None,
    });
    session.prompt_templates.push(mehh_coding_agent::PromptTemplate {
        name: "review-pr".to_string(),
        description: "Review pull request diff".to_string(),
        argument_hint: None,
        content: "Review".to_string(),
        file_path: dir.path().join("review.md"),
    });

    let all = crate::commands::slash_command_candidates_with_session(Some(&session));
    assert!(all.iter().any(|i| i.id == "/skill:audit-security"));
    assert!(!all.iter().any(|i| i.id == "/skill:hidden-skill"));
    assert!(all.iter().any(|i| i.id == "/review-pr"));

    let mut editor = Editor::new();
    editor.set_text("/audit");
    crate::update_autocomplete_with_context(&mut editor, "/audit", dir.path(), Some(&session), Some("dark"));
    let ac = editor.autocomplete.as_ref().expect("skill autocomplete popup");
    assert!(ac.items.iter().any(|i| i.id == "/skill:audit-security"));

    editor.set_text("/review");
    crate::update_autocomplete_with_context(&mut editor, "/review", dir.path(), Some(&session), Some("dark"));
    let ac2 = editor.autocomplete.as_ref().expect("template autocomplete popup");
    assert!(ac2.items.iter().any(|i| i.id == "/review-pr"));
}

#[test]
fn slash_argument_autocomplete_completes_model_ids_and_sandbox_backend() {
    let dir = crate::TempTestDir::new("ac_model_sb");
    let mut session = make_test_session_in(dir.path().to_path_buf());
    session.session.append_message(mehh_ai::Message::User(mehh_ai::UserMessage {
        content: mehh_ai::UserContent::Text("first".to_string()),
        timestamp: mehh_ai::now_ms(),
    }))
    .unwrap();

    let model_plan = crate::commands::slash_argument_candidates(
        "/model",
        " claude",
        13,
        Some(&session),
        Some("dark"),
    )
    .expect("/model arg plan");
    assert!(!model_plan.candidates.is_empty(), "expected catalog models");

    let backend_plan = crate::commands::slash_argument_candidates(
        "/sandbox",
        " backend ",
        17,
        Some(&session),
        Some("dark"),
    )
    .expect("/sandbox backend arg plan");
    let backend_ids: Vec<&str> = backend_plan.candidates.iter().map(|i| i.id.as_str()).collect();
    assert!(backend_ids.contains(&"auto"));
    assert!(backend_ids.contains(&"native"));
    assert!(backend_ids.contains(&"none"));

    let tree_plan = crate::commands::slash_argument_candidates(
        "/tree",
        " ",
        6,
        Some(&session),
        Some("dark"),
    )
    .expect("/tree arg plan");
    assert!(!tree_plan.candidates.is_empty(), "expected active branch entry ids");

    let resume_plan = crate::commands::slash_argument_candidates(
        "/resume",
        " ",
        8,
        Some(&session),
        Some("dark"),
    )
    .expect("/resume arg plan");
    let _ = resume_plan.candidates;
}

#[tokio::test]
async fn help_and_hotkeys_list_kill_ring_and_newline_bindings() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let outcome = handle_slash_command("/help", &mut session, &mut state, None).await;
    assert_eq!(outcome, SlashCommandOutcome::Handled);
    let Some(TranscriptItem::System(help_out)) = state.items.last() else {
        panic!("expected help system message");
    };
    let hotkeys_out = crate::commands::format_hotkeys(&Keybindings::default_bindings());

    for needle in ["Ctrl+J", "Ctrl+W", "Ctrl+K", "Ctrl+U", "Ctrl+Y", "Alt+P", "Alt+N"] {
        assert!(
            help_out.to_ascii_lowercase().contains(&needle.to_ascii_lowercase()),
            "/help missing binding {needle}: {help_out}"
        );
        assert!(
            hotkeys_out.to_ascii_lowercase().contains(&needle.to_ascii_lowercase()),
            "/hotkeys missing binding {needle}: {hotkeys_out}"
        );
    }
    assert!(help_out.contains("/retry"));
}

#[test]
fn w0_3_untrusted_session_hides_auto_mode_from_settings_and_mode_autocomplete() {
    let settings = Settings::default();
    let sl = crate::commands::build_settings_list_with_themes(&settings, None, false);
    let mode_item = sl.items.iter().find(|i| i.id == "permission_mode").unwrap();
    assert!(
        !mode_item.values.iter().any(|v| v == "auto"),
        "untrusted settings list must hide 'auto' mode: {:?}",
        mode_item.values
    );

    let dir = crate::TempTestDir::new("w0_3_m4_ac");
    let untrusted = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        mehh_ai::faux_model(),
        Arc::new(mehh_ai::FauxProvider::new()),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        false,
    );
    let plan = crate::commands::slash_argument_candidates("/mode", " ", 6, Some(&untrusted), None)
        .expect("/mode autocomplete");
    assert!(
        !plan.candidates.iter().any(|c| c.id == "auto"),
        "/mode autocomplete must hide 'auto' when untrusted"
    );
}

#[tokio::test]
async fn w1_1d_meter_filtered_from_error_preview_and_settings_keys_work() {
    let preview = crate::events::extract_tool_error_preview_and_hint(
        &[mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: "error: compilation failed\n[meter: turn 2/50 | ctx 12% (3k/25k) | elapsed 4s | $0.01]\nhelp: check line 10".to_string(),
            text_signature: None,
        })],
        None,
        true,
    );
    assert_eq!(
        preview,
        vec![
            "error: compilation failed".to_string(),
            "help: check line 10".to_string()
        ]
    );

    let tmp = crate::TempTestDir::new("w1_1d_settings_keys");
    std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
    let mut session = make_test_session_in(tmp.path().to_path_buf());
    let mut state = make_test_state();

    let (k1, _) = crate::commands::apply_setting_value("harness_profile", "minimal", &mut session, &mut state)
        .await
        .unwrap();
    assert_eq!(k1, "harness_profile");
    assert_eq!(
        session.settings.harness_profile,
        Some(mehh_coding_agent::settings::HarnessProfile::Minimal)
    );
    assert!(!session.system_prompt.contains("Prefer apply_patch"));

    let _ = crate::commands::apply_setting_cycle_dir("harness_profile", true, &mut session, &mut state).unwrap();
    assert_eq!(
        session.settings.harness_profile,
        Some(mehh_coding_agent::settings::HarnessProfile::Guided)
    );

    let (k2, _) = crate::commands::apply_setting_value("sticky_lead_worker", "off", &mut session, &mut state)
        .await
        .unwrap();
    assert_eq!(k2, "sticky_lead_worker");
    assert_eq!(session.settings.sticky_lead_worker, Some(false));
    assert!(!mehh_ai::lock_recover(&session.lead_worker).sticky);

    let _ = crate::commands::apply_setting_value("auxiliary_model", "none", &mut session, &mut state)
        .await
        .unwrap();
    assert_eq!(session.settings.auxiliary_model, None);
}

#[tokio::test]
async fn audit_startup_mcp_reconnect_launches_deferred_prompt_and_preserves_expand_false() {
    // 1. Deferring due to pending reconnect launches once reconnect finishes.
    let dir = crate::TempTestDir::new("startup_mcp_defer");
    let mut session = make_test_session_in(dir.path().to_path_buf());
    session.set_api_key(Some("test-key".to_string()));
    let mut state = make_test_state();
    state.mcp_connecting = true;
    state.pending_startup_prompt =
        Some(("/review literal".to_string(), "//review literal".to_string(), false));

    let mut mcp_slot = Some(McpManager::default());
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut turn_running = false;
    state.queue_mcp_reconnect(crate::state::PendingMcpReconnect::Sandbox { announce: true });

    // Simulated apply_startup_mcp_signal when reload is already queued leaves prompt deferred until reconnect finishes.
    let launched_early = crate::events::maybe_launch_pending_startup_prompt(
        &mut session,
        &mut state,
        &agent_tx,
        &mut turn_running,
    )
    .await;
    assert!(!launched_early);
    assert!(state.pending_startup_prompt.is_some());

    // Simulate reconnect signal clearing state, then calling maybe_launch_pending_startup_prompt.
    state.mcp_connecting = false;
    state.pending_mcp_reconnect = None;
    state.mcp_reconnect_handle = None;
    let launched = crate::events::maybe_launch_pending_startup_prompt(
        &mut session,
        &mut state,
        &agent_tx,
        &mut turn_running,
    )
    .await;
    assert!(launched);
    assert!(turn_running);
    assert!(state.pending_startup_prompt.is_none());
    if let Some(h) = state.fg_op_handle.take() {
        h.abort();
    }
    if let Some(mgr) = mcp_slot.take() {
        mgr.close_all().await;
    }
}

#[tokio::test]
async fn audit_sessions_switcher_autocomplete_discovered_and_settings_validation() {
    let dir = crate::TempTestDir::new("tui_audit_suite");
    let ws = dir.path().join("ws");
    let custom_sess = dir.path().join("custom_sessions");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&custom_sess).unwrap();

    let mut sm = mehh_coding_agent::session::SessionManager::create_file_in_dir(&ws, &custom_sess).unwrap();
    sm.append_message(mehh_ai::Message::User(mehh_ai::UserMessage {
        content: mehh_ai::UserContent::Text("hello custom dir".to_string()),
        timestamp: mehh_ai::now_ms(),
    }))
    .unwrap();
    let custom_id = sm.session_id().to_string();

    let mut session = make_test_session_in(ws.clone());
    session.session = sm;
    let mut state = make_test_state();

    // 1. /sessions switcher and list_session_candidates include --session-dir.
    crate::commands::open_session_switcher(&session, &mut state).await;
    if let Some(sel) = state.selector.as_ref() {
        let joined: String = sel
            .list
            .items
            .iter()
            .map(|i| format!("{}|{}", i.id, i.description.as_deref().unwrap_or("")))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains(&custom_id[..8]), "{joined}");
    } else {
        panic!("expected Resume selector");
    }

    // 2. discovered-models.json appears in both /model and /settings auxiliary_model autocomplete.
    let disc = dir.path().join("discovered-models.json");
    mehh_coding_agent::models_config::save_discovered_provider_models(
        "openai",
        &[mehh_ai::Model {
            id: "discovered-tui-audit-99".to_string(),
            name: "Discovered Audit 99".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            ..Default::default()
        }],
        Some(&disc),
    )
    .unwrap();
    state.discovered_models_file = Some(disc);
    state.models_file = Some(dir.path().join("models.json"));

    let mut editor = Editor::new();
    let text1 = "/model discovered-tui";
    editor.set_text(text1);
    editor.cursor_col = text1.len();
    crate::commands::update_autocomplete_for_state(&mut editor, &session, &mut state, None);
    let ac_models: Vec<String> = editor
        .autocomplete
        .as_ref()
        .expect("model autocomplete popup")
        .items
        .iter()
        .map(|i| i.id.clone())
        .collect();
    assert!(
        ac_models.iter().any(|v| v == "discovered-tui-audit-99"),
        "/model autocomplete missing discovered model: {ac_models:?}"
    );

    let text2 = "/settings auxiliary_model discovered-tui";
    editor.set_text(text2);
    editor.cursor_col = text2.len();
    crate::commands::update_autocomplete_for_state(&mut editor, &session, &mut state, None);
    let ac_aux: Vec<String> = editor
        .autocomplete
        .as_ref()
        .expect("auxiliary_model autocomplete popup")
        .items
        .iter()
        .map(|i| i.id.clone())
        .collect();
    assert!(
        ac_aux.iter().any(|v| v == "discovered-tui-audit-99"),
        "/settings auxiliary_model autocomplete missing discovered model: {ac_aux:?}"
    );

    // 3. Invalid auxiliary_model is rejected fail-closed.
    assert!(
        crate::commands::apply_setting_value(
            "auxiliary_model",
            "bogus-nonexistent-model-xyz",
            &mut session,
            &mut state
        )
        .await
        .is_err()
    );
}


#[test]
fn audit_retry_restores_active_user_prompt_without_reexpansion() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    session.session.append_message(mehh_ai::Message::User(mehh_ai::UserMessage {
        content: mehh_ai::UserContent::Text("/literal @notes".into()),
        timestamp: mehh_ai::now_ms(),
    })).unwrap();
    crate::state::sync_state_from_session(&mut state, &session);
    let (text, _, expand) = crate::events::prepare_retry_submission(&state).unwrap();
    assert_eq!(text, "/literal @notes");
    assert!(!expand);
    session.session.new_session().unwrap();
    crate::state::sync_state_from_session(&mut state, &session);
    assert!(crate::events::prepare_retry_submission(&state).is_err());
}

#[tokio::test]
async fn no_session_disables_session_files_and_picker() {
    let mut session = make_test_session();
    session.set_cli_session_overrides(mehh_coding_agent::CliSessionOverrides {
        no_session: true,
        ..Default::default()
    });
    let mut state = make_test_state();
    for cmd in ["/sessions", "/resume test", "/import test", "/export test"] {
        handle_slash_command(cmd, &mut session, &mut state, None).await;
        assert!(matches!(state.items.last(), Some(TranscriptItem::System(s)) if s.contains("--no-session")));
        assert!(state.selector.is_none());
        assert!(session.session().file_path().is_none());
    }
    crate::commands::open_session_switcher(&session, &mut state).await;
    assert!(state.selector.is_none());
}

#[test]
fn builtin_theme_policy_survives_cache_reset() {
    let mut state = InteractiveState::new_with_theme_policy(Vec::new(), &Settings::default(), true);
    state.invalidate_autocomplete_caches();
    assert_eq!(state.cached_available_themes.as_ref().unwrap().len(), Theme::PRESETS.len());
    assert_eq!(state.try_load_theme("dark").unwrap().name, "dark");
    assert!(state.try_load_theme("custom.json").unwrap_err().contains("--no-themes"));
}

#[tokio::test]
async fn idle_follow_up_redacts_secret_in_confirmation() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let secret = "sk-proj-TestSecretKey1234567890abcdef";
    let cmd = format!("/follow-up use key {secret}");
    let outcome = handle_slash_command(&cmd, &mut session, &mut state, None).await;
    assert_eq!(outcome, SlashCommandOutcome::Handled);
    let msg = state
        .items
        .iter()
        .rev()
        .find_map(|it| match it {
            TranscriptItem::System(s) if s.starts_with("Queued follow-up:") => Some(s.as_str()),
            _ => None,
        })
        .expect("expected idle /follow-up confirmation");
    assert!(msg.contains("[redacted]"), "expected [redacted], got: {msg}");
    assert!(!msg.contains(secret), "raw secret leaked in confirmation: {msg}");
}

#[tokio::test]
async fn autocomplete_async_warm_populates_cache_and_drops_stale_epoch() {
    let dir = temp_dir("autocomplete_async_warm");
    let session = make_test_session_in(dir.clone());
    let mut state = make_test_state();
    state.cached_model_items = None;
    let mut editor = Editor::new();
    editor.set_text("/model ");
    editor.cursor_col = "/model ".len();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    update_autocomplete_for_state(&mut editor, &session, &mut state, Some(&tx));
    assert!(
        state.cached_model_items.is_none(),
        "live UI autocomplete must not populate cache synchronously on miss"
    );
    assert!(state.autocomplete_warming.models);

    let sig = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for AutocompleteCacheWarmed")
        .expect("channel closed");
    let crate::events::AgentSignal::AutocompleteCacheWarmed(res) = sig else {
        panic!("expected AutocompleteCacheWarmed signal");
    };
    assert!(crate::events::apply_autocomplete_warm_result(
        *res, &session, &mut state
    ));
    assert!(!state.autocomplete_warming.models);
    assert!(state.cached_model_items.is_some());

    // Stale epoch result must clear inflight flag without overwriting cache.
    state.invalidate_autocomplete_caches();
    state.autocomplete_warming.models = true;
    let stale = crate::events::AutocompleteWarmResult::Models {
        epoch: state.autocomplete_cache_epoch.wrapping_sub(1),
        models_file: None,
        discovered_models_file: None,
        items: Some(vec![SelectItem::new("stale", "stale")]),
    };
    assert!(!crate::events::apply_autocomplete_warm_result(
        stale, &session, &mut state
    ));
    assert!(!state.autocomplete_warming.models);
    assert!(state.cached_model_items.is_none());
}
