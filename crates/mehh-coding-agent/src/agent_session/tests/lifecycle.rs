use super::super::*;
use super::{MockTool};
use mehh_ai::faux_model;
use mehh_ai::UserContent;
use mehh_ai::UserMessage;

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

