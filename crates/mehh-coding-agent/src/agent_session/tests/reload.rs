use super::super::*;
use mehh_agent::AgentTool;
use mehh_ai::faux_model;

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
            "permissionMode": "auto",
            // Headroom above the 4s default so loaded CI runners do not time out spawning Python.
            "verifyTimeouts": { "python": 15000 }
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
            "permissionMode": "auto",
            "verifyTimeouts": { "python": 15000 }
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

